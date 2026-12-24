//! The folder's rules hold on every system, so most tests run everywhere.
//! Windows adds the running program that can't be replaced.

use super::*;

struct Folder(tempfile::TempDir);

impl Folder {
    fn new() -> Self {
        Self(tempfile::tempdir().unwrap())
    }

    fn shims(&self) -> PathBuf {
        self.0.path().join("shims")
    }

    fn entry(&self) -> PathBuf {
        self.shims().join(WINDOWS_GH_EXE)
    }

    fn write(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let path = self.0.path().join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, bytes).unwrap();
        path
    }

    /// What the folder holds besides the lock.
    fn names(&self) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(self.shims())
            .unwrap()
            .map(|file| file.unwrap().file_name().into_string().unwrap())
            .filter(|name| name != LOCK)
            .collect();
        names.sort();
        names
    }

    fn gh(&self) -> Vec<u8> {
        fs::read(self.entry()).unwrap()
    }
}

fn identity(path: &Path) -> FileIdentity {
    file_identity::metadata(path).unwrap().1
}

#[test]
fn gh_is_another_name_of_the_program_and_old_files_go() {
    let folder = Folder::new();
    let aft = folder.write("bin/aft.exe", b"program");
    folder.write("shims/gh.cmd", b"@\"aft.exe\" gh-shim %*\r\n");
    folder.write("shims/gh", b"#!/bin/sh\n");
    folder.write("shims/.gh-new-1-1.exe", b"half a prog");
    for _ in 0..2 {
        install(&folder.shims(), &aft).unwrap();
        assert_eq!(folder.names(), ["gh.exe"]);
        assert_eq!(identity(&folder.entry()), identity(&aft));
    }
}

#[test]
fn a_missing_damaged_or_older_program_is_replaced() {
    let folder = Folder::new();
    let aft = folder.write("bin/aft.exe", b"program");
    install(&folder.shims(), &aft).unwrap();

    fs::remove_file(folder.entry()).unwrap();
    install(&folder.shims(), &aft).unwrap();
    assert_eq!(folder.gh(), b"program");

    for damaged in [&b"prog"[..], b"PROGRAM"] {
        fs::remove_file(folder.entry()).unwrap();
        fs::write(folder.entry(), damaged).unwrap();
        install(&folder.shims(), &aft).unwrap();
        assert_eq!(folder.gh(), b"program");
    }

    let update = folder.write("bin/update.exe", b"newer program");
    fs::rename(&aft, folder.0.path().join("bin/aft.old.exe")).unwrap();
    fs::rename(update, &aft).unwrap();
    install(&folder.shims(), &aft).unwrap();
    assert_eq!(folder.gh(), b"newer program");
    assert_eq!(folder.names(), ["gh.exe"]);
}

/// On another drive the program is copied. The copy stays while it is whole.
#[test]
fn a_whole_copy_counts_as_the_program() {
    let folder = Folder::new();
    let aft = folder.write("bin/aft.exe", b"program");
    let copy = folder.write("shims/gh.exe", b"program");
    let before = identity(&copy);
    install(&folder.shims(), &aft).unwrap();
    assert_eq!(identity(&copy), before);

    fs::write(&copy, b"PROGRAM").unwrap();
    // Both writes can fall into one tick of the filesystem's clock.
    let later = SystemTime::now() + std::time::Duration::from_secs(10);
    let file = fs::File::options().write(true).open(&copy).unwrap();
    file.set_modified(later).unwrap();
    drop(file);
    install(&folder.shims(), &aft).unwrap();
    assert_eq!(folder.gh(), b"program");
}

/// Refusing needs a `gh.exe` too, for programs that look for nothing else.
#[test]
fn without_a_verified_program_gh_refuses_until_there_is_one() {
    let folder = Folder::new();
    let aft = folder.write("bin/aft.exe", b"program");
    let own = folder.write("bin/own.exe", b"own program");
    folder.write("shims/gh.cmd", b"old");
    for damaged in [None, Some(b"damaged")] {
        if let Some(bytes) = damaged {
            fs::remove_file(folder.entry()).unwrap();
            fs::write(folder.entry(), bytes).unwrap();
        }
        refuse(&folder.shims(), &own).unwrap();
        assert_eq!(folder.names(), ["gh.exe", "gh.refuses"]);
        assert_eq!(folder.gh(), b"own program");
        assert_eq!(verified_program(&folder.shims()), None);
    }
    install(&folder.shims(), &aft).unwrap();
    assert_eq!(folder.names(), ["gh.exe"]);
    assert_eq!(folder.gh(), b"program");
    assert_eq!(verified_program(&folder.shims()), Some(folder.entry()));
}

#[test]
fn a_program_that_cannot_be_installed_is_an_error() {
    let folder = Folder::new();
    let missing = folder.0.path().join("missing.exe");
    assert!(install(&folder.shims(), &missing).is_err());
    let aft = folder.write("bin/aft.exe", b"program");
    fs::create_dir(folder.entry()).unwrap();
    assert!(install(&folder.shims(), &aft).is_err());
}

/// Two AFT versions take turns. At no moment may a shell find no `gh` here,
/// because it would then run the person's own.
#[test]
fn processes_at_the_same_time_never_leave_the_folder_without_gh() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let folder = Folder::new();
    let versions = [
        folder.write("one/aft.exe", b"program one"),
        folder.write("two/aft.exe", b"the second program"),
    ];
    let (shims, entry) = (folder.shims(), folder.entry());
    install(&shims, &versions[0]).unwrap();
    let done = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let looks = scope.spawn(|| {
            let mut looks = 0;
            while !done.load(Ordering::Relaxed) {
                match fs::symlink_metadata(&entry) {
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {
                        panic!("a shell would find the person's gh")
                    }
                    _ => looks += 1,
                }
            }
            looks
        });
        let writers: Vec<_> = (0..4)
            .map(|writer| {
                let (shims, versions) = (&shims, &versions);
                scope.spawn(move || {
                    for turn in 0..40 {
                        install(shims, &versions[(writer + turn) % 2]).unwrap();
                    }
                })
            })
            .collect();
        let writers: Vec<_> = writers.into_iter().map(|writer| writer.join()).collect();
        done.store(true, Ordering::Relaxed);
        assert!(looks.join().unwrap() > 0);
        assert!(writers.iter().all(Result::is_ok), "{writers:?}");
    });
    assert_eq!(folder.names(), ["gh.exe"]);
    assert!([&b"program one"[..], b"the second program"].contains(&folder.gh().as_slice()));
}

/// AFT is updated while a command waits for input. The command goes on, and the
/// shells that start after it get the new version.
#[cfg(windows)]
#[test]
fn a_running_program_goes_on_through_an_update_and_the_next_shell_gets_the_new_one() {
    use std::io::Write as _;
    use std::process::{Command, Stdio};
    let system = PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32");
    let folder = Folder::new();
    let aft = folder.0.path().join("bin/aft.exe");
    fs::create_dir(aft.parent().unwrap()).unwrap();
    fs::copy(system.join("sort.exe"), &aft).unwrap();
    install(&folder.shims(), &aft).unwrap();
    let mut waiting = Command::new(folder.entry())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();

    // An update can't write into the running program, only rename it.
    assert!(fs::write(&aft, b"new").is_err());
    fs::rename(&aft, aft.with_file_name("aft.old.exe")).unwrap();
    fs::copy(system.join("where.exe"), &aft).unwrap();
    install(&folder.shims(), &aft).unwrap();
    assert!(folder.entry().is_file());
    refuse(&folder.shims(), &aft).unwrap();
    assert_eq!(verified_program(&folder.shims()), None);
    install(&folder.shims(), &aft).unwrap();

    waiting
        .stdin
        .take()
        .unwrap()
        .write_all(b"b\r\na\r\n")
        .unwrap();
    let output = waiting.wait_with_output().unwrap();
    assert!(output.status.success());
    assert_eq!(output.stdout, b"a\r\nb\r\n");
    install(&folder.shims(), &aft).unwrap();
    assert_eq!(folder.gh(), fs::read(&aft).unwrap());
    assert_eq!(folder.names(), ["gh.exe"]);
}
