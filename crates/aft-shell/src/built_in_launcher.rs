//! Unpacks the Windows sandbox launcher that release builds carry in
//! themselves. CortexKit installs one program per module, so a second one
//! beside AFT's would be missing there.

use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, SystemTime};

const FOLDER: &str = "windows-sandbox";
const PROGRAM: &str = "aft-mxc-launch.exe";
/// Another AFT version that is still in use unpacks its launcher again, so an
/// old folder only costs space.
const KEEP: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// The path of `program`, unpacked below AFT's data folder `storage`. Sandboxed
/// commands can't write there. A folder per content keeps two AFT versions
/// apart: Windows can't replace a program that is running. The file is compared
/// with `program` on every call, so a damaged one never runs.
pub(crate) fn unpack(storage: &Path, program: &[u8]) -> io::Result<PathBuf> {
    let versions = storage.join(FOLDER);
    let folder = versions.join(&blake3::hash(program).to_hex()[..32]);
    let path = folder.join(PROGRAM);
    if holds(&path, program) {
        return Ok(path);
    }
    // Windows has no file at `path` for a moment while it's replaced. So starts
    // at the same time wait for the first one instead of placing it once more.
    static PLACING: Mutex<()> = Mutex::new(());
    let _placing = PLACING.lock().unwrap_or_else(PoisonError::into_inner);
    if holds(&path, program) {
        return Ok(path);
    }
    crate::private_storage::create_dir_all(&folder)?;
    let mut suffix = [0; 8];
    getrandom::fill(&mut suffix).map_err(io::Error::other)?;
    let new = folder.join(format!("{:016x}.new", u64::from_ne_bytes(suffix)));
    let placed = crate::private_storage::write_executable(&new, program)
        .and_then(|()| std::fs::rename(&new, &path));
    if let Err(error) = placed {
        let _ = std::fs::remove_file(&new);
        // Another process can have placed and started it in between.
        if !holds(&path, program) {
            return Err(error);
        }
    }
    remove_old(&versions, &folder);
    Ok(path)
}

fn holds(path: &Path, program: &[u8]) -> bool {
    let Ok(metadata) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if !metadata.is_file() || metadata.len() != program.len() as u64 {
        return false;
    }
    let mut bytes = Vec::with_capacity(program.len());
    std::fs::File::open(path)
        .and_then(|file| file.take(program.len() as u64 + 1).read_to_end(&mut bytes))
        .is_ok()
        && bytes == program
}

/// Removes the folders of launchers that no AFT has placed for a while.
fn remove_old(versions: &Path, current: &Path) {
    let Ok(entries) = std::fs::read_dir(versions) else {
        return;
    };
    for entry in entries.flatten() {
        let old = entry.metadata().is_ok_and(|metadata| {
            metadata.is_dir()
                && metadata
                    .modified()
                    .ok()
                    .and_then(|time| SystemTime::now().duration_since(time).ok())
                    .is_some_and(|age| age > KEEP)
        });
        if old && entry.path() != current {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_launcher_is_unpacked_once_and_repaired_when_it_differs() {
        let storage = tempfile::tempdir().unwrap();
        let path = unpack(storage.path(), b"launcher one").unwrap();
        assert_eq!(path.file_name().unwrap(), PROGRAM);
        assert_eq!(std::fs::read(&path).unwrap(), b"launcher one");
        let placed = std::fs::metadata(&path).unwrap().modified().unwrap();
        assert_eq!(unpack(storage.path(), b"launcher one").unwrap(), path);
        assert_eq!(
            std::fs::metadata(&path).unwrap().modified().unwrap(),
            placed
        );

        // Half written, and another content of the same length.
        for damaged in [&b"launch"[..], b"launcher 1ne"] {
            std::fs::write(&path, damaged).unwrap();
            assert_eq!(unpack(storage.path(), b"launcher one").unwrap(), path);
            assert_eq!(std::fs::read(&path).unwrap(), b"launcher one");
        }
        let files = std::fs::read_dir(path.parent().unwrap()).unwrap().count();
        assert_eq!(files, 1, "no temporary file stays");
    }

    #[test]
    fn two_versions_keep_their_own_launcher() {
        let storage = tempfile::tempdir().unwrap();
        let one = unpack(storage.path(), b"one").unwrap();
        let two = unpack(storage.path(), b"two").unwrap();
        assert_ne!(one, two);
        assert_eq!(std::fs::read(one).unwrap(), b"one");
        assert_eq!(std::fs::read(two).unwrap(), b"two");
    }

    #[test]
    fn starts_at_the_same_time_all_get_a_whole_launcher() {
        let storage = tempfile::tempdir().unwrap();
        let program = vec![7; 1 << 20];
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    let path = unpack(storage.path(), &program).unwrap();
                    assert!(holds(&path, &program));
                });
            }
        });
    }
}
