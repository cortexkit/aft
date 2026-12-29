//! The file changes of an undo. Each one works in the folder that was checked
//! for the path, which stays open while it does (see
//! [`aft_base::held_entry`]).

use std::io;
use std::path::{Path, PathBuf};

use aft_base::held_entry::HeldEntry;

/// Remove folders that a failed restore created, the deepest first. A folder
/// that somebody else put something into stays, and makes the answer false.
pub(crate) fn rollback_created_dirs(dirs: &[PathBuf]) -> bool {
    let mut dirs = dirs.to_vec();
    dirs.sort_by_key(|dir| std::cmp::Reverse(dir.components().count()));
    dirs.dedup();

    let mut ok = true;
    for dir in dirs {
        match HeldEntry::of(&dir).and_then(|entry| entry.remove_folder()) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(_) => ok = false,
        }
    }
    ok
}

/// The folders from `parent` upwards that do not exist yet.
pub(crate) fn missing_parent_dirs(parent: &Path) -> Vec<PathBuf> {
    parent
        .ancestors()
        .take_while(|dir| !dir.as_os_str().is_empty() && !dir.exists())
        .map(Path::to_path_buf)
        .collect()
}
