//! A copy of PowerShell 7 that Windows starts like any other program.
//!
//! `winget` installs PowerShell 7 as a Store package. Windows puts all processes
//! of one package into one group, and refuses a process from another sandbox
//! there ("Access is denied"). So while one command runs, or while the person
//! has a PowerShell window open, no sandbox could start the package's own
//! program. A copy outside the package's folder has no such group.

use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, PoisonError};

const FOLDER: &str = "shells";
/// The folder in which Windows keeps the Store packages.
const PACKAGES: &str = "WindowsApps";
/// Ends the name of a folder that is being filled or removed.
const PARTIAL: &str = ".partial";

/// The folder of the package that `program` belongs to, and the program's path
/// in it.
fn package(program: &Path) -> Option<(PathBuf, PathBuf)> {
    let mut parts = program.components();
    let mut folder = PathBuf::new();
    loop {
        let part = parts.next()?;
        folder.push(part);
        if matches!(part, Component::Normal(name) if name.eq_ignore_ascii_case(PACKAGES)) {
            break;
        }
    }
    folder.push(parts.next()?);
    let inside = parts.as_path();
    (!inside.as_os_str().is_empty()).then(|| (folder, inside.to_path_buf()))
}

/// Whether Windows installed `program` as a Store-style package.
pub(crate) fn is_store_program(program: &Path) -> bool {
    package(program).is_some()
}

/// The copy of `program` below AFT's data folder `storage`. The first call for a
/// version of the package copies its whole folder; sandboxed commands can't write
/// to the copy. The folder gets its final name only when it is complete.
pub(crate) fn plain_copy(storage: &Path, program: &Path) -> io::Result<PathBuf> {
    let (package, inside) = package(program)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "not a Store program"))?;
    let name = package.file_name().expect("a package folder has a name");
    let copies = storage.join(FOLDER);
    let copy = copies.join(name);
    let path = copy.join(&inside);
    let size = std::fs::metadata(program)?.len();
    let complete =
        || std::fs::metadata(&path).is_ok_and(|file| file.is_file() && file.len() == size);
    if complete() {
        return Ok(path);
    }
    // Commands that start together wait for one copy.
    static COPYING: Mutex<()> = Mutex::new(());
    let _copying = COPYING.lock().unwrap_or_else(PoisonError::into_inner);
    if complete() {
        return Ok(path);
    }
    remove_others(&copies, None);
    let new = copies.join(partial(name)?);
    let placed = copy_folder(&package, &new).and_then(|()| std::fs::rename(&new, &copy));
    if let Err(error) = placed {
        let _ = std::fs::remove_dir_all(&new);
        // Another AFT process can have placed it in between.
        return if complete() { Ok(path) } else { Err(error) };
    }
    remove_others(&copies, Some(name));
    Ok(path)
}

fn partial(name: &OsStr) -> io::Result<OsString> {
    let mut suffix = [0; 8];
    getrandom::fill(&mut suffix).map_err(io::Error::other)?;
    let mut partial = name.to_owned();
    partial.push(format!(".{:016x}{PARTIAL}", u64::from_ne_bytes(suffix)));
    Ok(partial)
}

fn copy_folder(from: &Path, to: &Path) -> io::Result<()> {
    crate::private_storage::create_dir_all(to)?;
    let mut folders = vec![(from.to_path_buf(), to.to_path_buf())];
    let mut files = Vec::new();
    while let Some((from, to)) = folders.pop() {
        for entry in std::fs::read_dir(from)? {
            let entry = entry?;
            let target = to.join(entry.file_name());
            if entry.file_type()?.is_dir() {
                std::fs::create_dir(&target)?;
                folders.push((entry.path(), target));
            } else {
                files.push((entry.path(), target));
            }
        }
    }
    // PowerShell has more than a thousand files, and a virus scanner looks at each
    // one, so several threads save the first command most of the wait.
    const THREADS: usize = 8;
    std::thread::scope(|scope| {
        files
            .chunks(files.len().div_ceil(THREADS).max(1))
            .map(|files| {
                scope.spawn(|| {
                    files
                        .iter()
                        .try_for_each(|(from, to)| std::fs::copy(from, to).map(drop))
                })
            })
            .collect::<Vec<_>>()
            .into_iter()
            .try_for_each(|thread| {
                thread
                    .join()
                    .unwrap_or_else(|_| Err(io::Error::other("a copying thread stopped")))
            })
    })
}

/// Removes the copies of other package versions once `current` is in place, and
/// what an interrupted copy left behind. Windows doesn't rename a folder with a
/// running program in it, so a version in use stays whole until a later call.
fn remove_others(copies: &Path, current: Option<&OsStr>) {
    let Ok(entries) = std::fs::read_dir(copies) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let path = entry.path();
        if Path::new(&name)
            .to_str()
            .is_some_and(|name| name.ends_with(PARTIAL))
        {
            // Another AFT process can be filling it right now.
            const ABANDONED: std::time::Duration = std::time::Duration::from_secs(60 * 60);
            let old = entry
                .metadata()
                .and_then(|folder| folder.modified())
                .is_ok_and(|time| time.elapsed().is_ok_and(|age| age > ABANDONED));
            if old {
                let _ = std::fs::remove_dir_all(path);
            }
        } else if current.is_some_and(|current| current != name) {
            if let Ok(old) = partial(&name).map(|old| copies.join(old)) {
                if std::fs::rename(&path, &old).is_ok() {
                    let _ = std::fs::remove_dir_all(old);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OLD: &str = "Microsoft.PowerShell_7.7.0.0_arm64__8wekyb3d8bbwe";
    const NEW: &str = "Microsoft.PowerShell_7.7.1.0_arm64__8wekyb3d8bbwe";

    fn install(root: &Path, version: &str) -> PathBuf {
        let folder = root.join(PACKAGES).join(version);
        std::fs::create_dir_all(folder.join("Modules/One")).unwrap();
        std::fs::write(folder.join("pwsh.exe"), version).unwrap();
        for file in 0..20 {
            std::fs::write(folder.join(format!("Modules/One/{file}.dll")), [file]).unwrap();
        }
        folder.join("pwsh.exe")
    }

    #[test]
    fn a_store_program_is_copied_once_with_its_folder() {
        let root = tempfile::tempdir().unwrap();
        let storage = root.path().join("aft");
        let program = install(root.path(), NEW);
        let path = plain_copy(&storage, &program).unwrap();
        assert!(!is_store_program(&path));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), NEW);
        let module = path.with_file_name("Modules").join("One/19.dll");
        assert_eq!(std::fs::read(&module).unwrap(), [19]);

        // A complete copy is used as it is.
        std::fs::remove_file(&module).unwrap();
        assert_eq!(plain_copy(&storage, &program).unwrap(), path);
        assert!(!module.exists());
    }

    #[test]
    fn a_new_version_replaces_the_copy_of_the_old_one() {
        let root = tempfile::tempdir().unwrap();
        let storage = root.path().join("aft");
        let old = plain_copy(&storage, &install(root.path(), OLD)).unwrap();
        let new = plain_copy(&storage, &install(root.path(), NEW)).unwrap();
        assert!(!old.exists());
        assert!(new.exists());
        let left = std::fs::read_dir(storage.join(FOLDER)).unwrap().count();
        assert_eq!(left, 1, "no partial folder stays");
    }

    #[test]
    fn a_failed_copy_leaves_no_program_behind() {
        let root = tempfile::tempdir().unwrap();
        let storage = root.path().join("aft");
        let program = install(root.path(), NEW);
        // Something that isn't a folder has the name of the copies' folder.
        std::fs::create_dir_all(&storage).unwrap();
        std::fs::write(storage.join(FOLDER), "").unwrap();
        assert!(plain_copy(&storage, &program).is_err());
        std::fs::remove_file(storage.join(FOLDER)).unwrap();
        assert!(plain_copy(&storage, &program).is_ok());
    }

    #[test]
    fn commands_that_start_together_share_one_copy() {
        let root = tempfile::tempdir().unwrap();
        let storage = root.path().join("aft");
        let program = install(root.path(), NEW);
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    let path = plain_copy(&storage, &program).unwrap();
                    assert_eq!(std::fs::read_to_string(path).unwrap(), NEW);
                });
            }
        });
    }

    #[test]
    fn only_programs_in_a_package_are_store_programs() {
        for (program, store) in [
            ("/x/WindowsApps/P_1/pwsh.exe", true),
            ("/x/windowsapps/P_1/bin/pwsh.exe", true),
            // An alias, not a program in a package.
            ("/x/WindowsApps/pwsh.exe", false),
            ("/x/WindowsApps.old/P_1/pwsh.exe", false),
            ("/x/PowerShell/7/pwsh.exe", false),
        ] {
            assert_eq!(is_store_program(Path::new(program)), store, "{program}");
        }
    }
}
