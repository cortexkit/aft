//! Conservative liveness and path checks for interrupted storage writers.

use crate::walk_boundary::DeviceBoundary;
use std::fs;
use std::io;
use std::path::Path;
use std::time::SystemTime;

pub use aft_base::interrupted_storage::*;

pub fn schedule_sweeps(storage: &Path) {
    use std::collections::HashSet;
    use std::path::PathBuf;
    use std::sync::{Mutex, OnceLock};

    static SCHEDULED: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();
    let scheduled = SCHEDULED.get_or_init(Default::default);
    let storage = storage.to_path_buf();
    let Ok(mut roots) = scheduled.lock() else {
        return;
    };
    if !roots.insert(storage.clone()) {
        return;
    }
    let worker_root = storage.clone();
    if std::thread::Builder::new()
        .name("aft-interrupted-storage".into())
        .spawn(move || {
            sweep_semantic_temps(&worker_root, SystemTime::now());
            crate::lsp::sweep_typescript_temps(&worker_root);
            #[cfg(unix)]
            aft_shell::sandbox_spawn::sweep_server_folders(&worker_root);
        })
        .is_err()
    {
        roots.remove(&storage);
    }
}

fn sweep_semantic_temps(storage: &Path, now: SystemTime) {
    let Some(boundary) = storage_child_dir(storage, "semantic") else {
        return;
    };
    let Ok(projects) = fs::read_dir(storage.join("semantic")) else {
        return;
    };
    for project in projects.flatten() {
        if !project
            .file_name()
            .to_str()
            .is_some_and(|key| hex_name(key, 16))
        {
            continue;
        }
        let dir = project.path();
        if !owned_metadata(&dir).is_ok_and(|meta| meta.is_dir())
            || !boundary.should_descend(&dir).unwrap_or(false)
        {
            continue;
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        let mut lock = None;
        for entry in entries.flatten() {
            let path = entry.path();
            if !stale_semantic_temp(&path, &boundary, now) {
                continue;
            }
            // The old writer holds this lease through the final rename. Take
            // it before unlinking, and recheck the candidate after acquisition.
            if lock.is_none() {
                let lock_path = dir.join("semantic.persist.lock");
                match owned_metadata(&lock_path) {
                    Ok(meta)
                        if meta.is_file()
                            && boundary.should_descend(&lock_path).unwrap_or(false) => {}
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    _ => break,
                }
                let Ok(guard) = crate::fs_lock::try_acquire_once(&lock_path) else {
                    break;
                };
                lock = Some(guard);
            }
            if stale_semantic_temp(&path, &boundary, now) {
                let _ = fs::remove_file(path);
            }
        }
    }
}

fn stale_semantic_temp(path: &Path, boundary: &DeviceBoundary, now: SystemTime) -> bool {
    let Some((pid, stamp)) = path
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_prefix("semantic.bin.tmp."))
        .and_then(|name| name.split_once('.'))
    else {
        return false;
    };
    let Some(pid) = (pid.bytes().all(|byte| byte.is_ascii_digit()))
        .then(|| pid.parse::<u32>().ok())
        .flatten()
        .filter(|pid| *pid > 0)
    else {
        return false;
    };
    if !stamp.bytes().all(|byte| byte.is_ascii_digit()) || stamp.parse::<u128>().is_err() {
        return false;
    }
    owned_metadata(path).is_ok_and(|meta| {
        meta.is_file()
            && meta
                .modified()
                .is_ok_and(|modified| old_enough(modified, now, ONE_HOUR))
    }) && boundary.should_descend(path).unwrap_or(false)
        && !crate::fs_lock::process_alive(pid)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn interrupted_run_cleanup_sweeps_only_old_unlocked_semantic_temps() {
        let storage = tempfile::tempdir().unwrap();
        let dir = storage.path().join("semantic/1234567890abcdef");
        fs::create_dir_all(&dir).unwrap();
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .spawn()
            .unwrap();
        let dead = child.id();
        child.wait().unwrap();
        let now = SystemTime::now();
        let old = filetime::FileTime::from_system_time(now - ONE_HOUR - Duration::from_secs(5));
        let write = |name: &str, aged: bool| {
            let path = dir.join(name);
            fs::write(&path, b"fixture").unwrap();
            if aged {
                filetime::set_file_mtime(&path, old).unwrap();
            }
            path
        };
        let stale = write(&format!("semantic.bin.tmp.{dead}.1"), true);
        let fresh = write(&format!("semantic.bin.tmp.{dead}.2"), false);
        let live = write(&format!("semantic.bin.tmp.{}.3", std::process::id()), true);
        let malformed = write(&format!("semantic.bin.tmp.{dead}.4.bak"), true);
        let snapshot = write("semantic.bin", true);
        let link = dir.join(format!("semantic.bin.tmp.{dead}.5"));
        std::os::unix::fs::symlink(&snapshot, &link).unwrap();

        let lock = crate::fs_lock::try_acquire_once(&dir.join("semantic.persist.lock")).unwrap();
        sweep_semantic_temps(storage.path(), now);
        assert!(stale.exists(), "the persistence lease still holds");
        drop(lock);
        sweep_semantic_temps(storage.path(), now);
        assert!(!stale.exists());
        for path in [fresh, live, malformed, snapshot, link] {
            assert!(path.exists(), "{} was swept", path.display());
        }
    }
}
