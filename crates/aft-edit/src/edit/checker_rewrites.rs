//! Tells the index about edited files that a type checker changed.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// What changes when a file is rewritten or replaced.
#[derive(PartialEq, Eq)]
struct Stamp {
    len: u64,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    inode_and_change: (u64, i64, i64),
}

impl Stamp {
    /// `None` for a file that is gone or cannot be read.
    fn of(path: &Path) -> Option<Self> {
        let metadata = std::fs::metadata(path).ok()?;
        Some(Self {
            len: metadata.len(),
            modified: metadata.modified().ok(),
            #[cfg(unix)]
            inode_and_change: {
                use std::os::unix::fs::MetadataExt as _;
                (metadata.ino(), metadata.ctime(), metadata.ctime_nsec())
            },
        })
    }
}

/// Runs `check` over the edited files `paths`. A command reports its files as
/// soon as it wrote them, so that others need not wait for the checker. But a
/// checker runs project code, such as a Cargo build script, that can write to
/// those files again, and without a file watcher nothing else would report it.
/// Only files that changed meanwhile are reported once more.
pub(super) fn reporting<T>(paths: &[PathBuf], check: impl FnOnce() -> T) -> T {
    let before = paths.iter().map(|path| Stamp::of(path)).collect::<Vec<_>>();
    let checked = check();
    let rewritten = paths
        .iter()
        .zip(before)
        .filter(|(path, before)| Stamp::of(path) != *before)
        .map(|(path, _)| path.as_path())
        .collect::<Vec<_>>();
    if !rewritten.is_empty() {
        // Dropping the guard reports the bytes now on disk.
        drop(crate::write_intent::record_paths(rewritten));
    }
    checked
}
