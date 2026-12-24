//! The `gh` that an agent's shell finds on Windows: AFT's own program under the
//! name `gh.exe`.
//!
//! Only a program gets its arguments exactly as the shell gave them. For a
//! `.cmd` file `cmd.exe` reads them a second time, and a comment with quotes,
//! `%`, `^`, `&` or line breaks would be posted damaged.
//!
//! While the folder is in front of the `PATH`, it always holds a `gh.exe`.
//! Without one, a shell or a program that starts `gh` itself would run the
//! person's own. So the file is only ever replaced in one step, and when no
//! program could be verified, a mark beside it makes it refuse. A script could
//! not refuse for all of them: many programs look for `gh.exe` only.

use std::collections::HashSet;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;

use crate::file_identity::{self, FileIdentity};
use crate::gh_shim_paths::{WINDOWS_GH_EXE, WINDOWS_GH_REFUSES};
use crate::pinned_executable::link_or_copy;

/// What earlier versions put here. Git Bash prefers the second to `gh.exe`.
const OLD_SCRIPTS: [&str; 2] = ["gh.cmd", "gh"];
const LOCK: &str = ".gh.lock";
/// A new `gh.exe` before it gets its name.
const TEMPORARY: &str = ".gh-new-";

/// The installed program, unless it is there only to refuse.
pub(super) fn verified_program(shims_dir: &Path) -> Option<PathBuf> {
    (!exists(&shims_dir.join(WINDOWS_GH_REFUSES))).then(|| shims_dir.join(WINDOWS_GH_EXE))
}

/// Make `gh` in this folder the given AFT program, which was verified.
pub(super) fn install(shims_dir: &Path, binary: &Path) -> Result<(), String> {
    create(shims_dir)?;
    let entry = shims_dir.join(WINDOWS_GH_EXE);
    let refuses = shims_dir.join(WINDOWS_GH_REFUSES);
    if is_program(&entry, binary) && !exists(&refuses) && !has_script(shims_dir) {
        return Ok(());
    }
    let _lock = lock(shims_dir)?;
    replace(shims_dir, &entry, binary)?;
    remove(&refuses)?;
    remove_scripts(shims_dir)
}

/// Make `gh` in this folder refuse every command. `own` is the program of this
/// process, which reads the mark. If it can't start either, the command fails.
pub(super) fn refuse(shims_dir: &Path, own: &Path) -> Result<(), String> {
    create(shims_dir)?;
    let _lock = lock(shims_dir)?;
    super::install_managed_file(&shims_dir.join(WINDOWS_GH_REFUSES), b"", false)?;
    replace(shims_dir, &shims_dir.join(WINDOWS_GH_EXE), own)?;
    remove_scripts(shims_dir)
}

fn create(shims_dir: &Path) -> Result<(), String> {
    crate::private_storage::create_dir_all(shims_dir).map_err(|error| {
        format!(
            "failed to create gh shim directory {}: {error}",
            shims_dir.display()
        )
    })
}

/// Two AFT processes can prepare one folder at the same time.
fn lock(shims_dir: &Path) -> Result<crate::fs_lock::AdvisoryLockGuard, String> {
    let open = || -> io::Result<fs::File> {
        let file = crate::private_storage::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(shims_dir.join(LOCK))?;
        file.lock()?;
        Ok(file)
    };
    open()
        .map(crate::fs_lock::AdvisoryLockGuard::from_locked_file)
        .map_err(|error| format!("failed to lock the gh shim directory: {error}"))
}

fn exists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

fn has_script(shims_dir: &Path) -> bool {
    OLD_SCRIPTS.iter().any(|name| exists(&shims_dir.join(name)))
}

fn remove_scripts(shims_dir: &Path) -> Result<(), String> {
    for name in OLD_SCRIPTS {
        remove(&shims_dir.join(name))?;
    }
    Ok(())
}

/// Put `binary` at `entry` in one step. The caller holds the lock.
fn replace(shims_dir: &Path, entry: &Path, binary: &Path) -> Result<(), String> {
    remove_temporary(shims_dir);
    if is_program(entry, binary) {
        return Ok(());
    }
    if entry.is_dir() {
        return Err(format!(
            "cannot replace gh shim entry because it is a directory: {}",
            entry.display()
        ));
    }
    static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let new = shims_dir.join(format!(
        "{TEMPORARY}{}-{}.exe",
        std::process::id(),
        SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let installed = link_or_copy(binary, &new).and_then(|()| fs::rename(&new, entry));
    let _ = fs::remove_file(&new);
    match installed {
        Ok(()) => Ok(()),
        // Windows does not replace a program while a command runs it. It is an
        // AFT program too, of the version before an update, so it stays until a
        // later start of a shell finds it idle.
        Err(error) if entry.is_file() => {
            log::debug!("kept the gh shim {}: {error}", entry.display());
            Ok(())
        }
        Err(error) => Err(format!(
            "failed to install gh shim {} from {}: {error}",
            entry.display(),
            binary.display()
        )),
    }
}

fn remove(path: &Path) -> Result<(), String> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(format!(
            "failed to remove the old gh shim file {}: {error}",
            path.display()
        )),
        _ => Ok(()),
    }
}

/// Files that a process left behind when it was killed.
fn remove_temporary(shims_dir: &Path) {
    for file in fs::read_dir(shims_dir).into_iter().flatten().flatten() {
        if file.file_name().to_string_lossy().starts_with(TEMPORARY) {
            let _ = fs::remove_file(file.path());
        }
    }
}

/// Whether `entry` is this program: another name of the file, or a whole copy.
fn is_program(entry: &Path, binary: &Path) -> bool {
    let (Some(entry_stamp), Some(binary_stamp)) = (Stamp::read(entry), Stamp::read(binary)) else {
        return false;
    };
    if entry_stamp.identity != FileIdentity::Unavailable
        && entry_stamp.identity == binary_stamp.identity
    {
        return true;
    }
    if entry_stamp.size != binary_stamp.size {
        return false;
    }
    // The program is large, so one pair of files is compared only once.
    static EQUAL: OnceLock<Mutex<HashSet<(Stamp, Stamp)>>> = OnceLock::new();
    let equal = || {
        EQUAL
            .get_or_init(Mutex::default)
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    };
    let pair = (entry_stamp, binary_stamp);
    if equal().contains(&pair) {
        return true;
    }
    let same = same_bytes(entry, binary).unwrap_or(false);
    if same {
        equal().insert(pair);
    }
    same
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct Stamp {
    identity: FileIdentity,
    size: u64,
    modified: Option<SystemTime>,
}

impl Stamp {
    fn read(path: &Path) -> Option<Self> {
        let (metadata, identity) = file_identity::symlink_metadata(path).ok()?;
        metadata.is_file().then(|| Self {
            identity,
            size: metadata.len(),
            modified: metadata.modified().ok(),
        })
    }
}

fn same_bytes(left: &Path, right: &Path) -> io::Result<bool> {
    let mut left = io::BufReader::with_capacity(1 << 20, fs::File::open(left)?);
    let mut right = io::BufReader::with_capacity(1 << 20, fs::File::open(right)?);
    let (mut a, mut b) = (vec![0; 1 << 16], vec![0; 1 << 16]);
    loop {
        let count = left.read(&mut a)?;
        if count == 0 {
            return Ok(right.read(&mut b)? == 0);
        }
        right.read_exact(&mut b[..count])?;
        if a[..count] != b[..count] {
            return Ok(false);
        }
    }
}

#[cfg(test)]
#[path = "windows_gh_entry_tests.rs"]
mod tests;
