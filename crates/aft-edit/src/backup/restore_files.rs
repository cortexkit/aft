//! The file changes of an undo. Each one works in the folder that was checked
//! for the path, which stays open while it does (see
//! [`aft_base::held_entry`]).

use std::io;
use std::path::{Path, PathBuf};

use aft_base::held_entry::{EntryKind, HeldEntry};

use super::{
    before_link, before_remove, refuse_storage_path, BackupEntry, BackupEntryKind, RestorePathState,
};

/// Create the folders above `path` that are missing, and add them to
/// `created`, also if a later one can't be created.
pub(super) fn create_folders_above(path: &Path, created: &mut Vec<PathBuf>) -> io::Result<()> {
    HeldEntry::with_folders(path, created).map(|_| ())
}

fn entry_with_folders(path: &Path) -> io::Result<HeldEntry> {
    HeldEntry::with_folders(path, &mut Vec::new())
}

pub(super) fn set_file_mode(path: &Path, mode: Option<u32>) -> io::Result<()> {
    #[cfg(unix)]
    if let Some(mode) = mode {
        return HeldEntry::of(path)?.set_mode(mode & 0o7777);
    }
    #[cfg(not(unix))]
    let _ = (path, mode);
    Ok(())
}

pub(super) fn restore_entry_to_path(path: &Path, entry: &BackupEntry) -> io::Result<()> {
    match entry.kind {
        BackupEntryKind::Content => restore_regular_file(path, &entry.content_bytes()?, entry.mode),
        BackupEntryKind::Symlink => {
            let target = entry.link_target.as_ref().ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "symlink backup entry missing target",
                )
            })?;
            restore_symlink(path, target)
        }
        BackupEntryKind::Tombstone => remove_tombstone_path(path),
        BackupEntryKind::Directory => restore_directory(path, entry.mode),
        BackupEntryKind::HardLink => {
            let source = entry.link_to.as_ref().ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "hard-link backup entry missing link_to",
                )
            })?;
            restore_hard_link(path, source)
        }
    }
}

/// Recreate a directory for a single-path undo. An existing real directory
/// is left as it is; anything else at the path is an error.
fn restore_directory(path: &Path, mode: Option<u32>) -> io::Result<()> {
    let entry = entry_with_folders(path)?;
    match entry.kind()? {
        Some(EntryKind::Folder) => Ok(()),
        Some(_) => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "a file or symlink now stands where the directory was",
        )),
        None => {
            entry.create_folder(None)?;
            set_file_mode(path, mode)
        }
    }
}

/// Recreate `path` as a hard link to `source`, replacing a file or symlink
/// already there. `source` must already be restored.
fn restore_hard_link(path: &Path, source: &Path) -> io::Result<()> {
    refuse_storage_path(source).map_err(io::Error::other)?;
    let entry = entry_with_folders(path)?;
    remove_present(&entry, "path is a directory")?;
    before_link(path)?;
    HeldEntry::of(source)?.hard_link(&entry)
}

pub(super) fn restore_path_state(path: &Path, state: &RestorePathState) -> bool {
    match state {
        RestorePathState::Missing => remove_file_or_symlink_if_present(path).is_ok(),
        RestorePathState::Regular {
            content_bytes,
            mode,
        } => restore_regular_file(path, content_bytes, *mode).is_ok(),
        RestorePathState::Symlink { target } => restore_symlink(path, target).is_ok(),
        RestorePathState::Directory => true,
    }
}

fn restore_regular_file(path: &Path, content_bytes: &[u8], mode: Option<u32>) -> io::Result<()> {
    refuse_storage_path(path).map_err(io::Error::other)?;
    let entry = entry_with_folders(path)?;
    if entry.kind()? == Some(EntryKind::Link) {
        before_remove(path)?;
        entry.remove_file()?;
    }
    let write = crate::edit::case_rename::restore_source(path, content_bytes, mode)?;
    for warning in write.warnings {
        crate::slog_warn!("undo restore {}: {warning}", path.display());
    }
    #[cfg(not(unix))]
    if mode.is_some() {
        crate::durability::sync_file(&entry.open(false, true)?, path)?;
    }
    Ok(())
}

fn restore_symlink(path: &Path, target: &Path) -> io::Result<()> {
    let entry = entry_with_folders(path)?;
    remove_present(&entry, "path is a directory")?;
    before_link(path)?;
    // Only Windows distinguishes links to folders, and there a relative target
    // is looked up from the working folder, as it always was here.
    entry.create_link(target, cfg!(windows) && target.is_dir())
}

pub(super) fn remove_tombstone_path(path: &Path) -> io::Result<()> {
    remove_if_present(path, "tombstone target is a directory")
}

pub(super) fn remove_file_or_symlink_if_present(path: &Path) -> io::Result<()> {
    remove_if_present(path, "path is a directory")
}

fn remove_if_present(path: &Path, folder_error: &str) -> io::Result<()> {
    match HeldEntry::of(path) {
        Ok(entry) => remove_present(&entry, folder_error),
        // The folder is gone, and the file with it.
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn remove_present(entry: &HeldEntry, folder_error: &str) -> io::Result<()> {
    match entry.kind()? {
        None => Ok(()),
        Some(EntryKind::File | EntryKind::Link) => {
            before_remove(entry.shown())?;
            entry.remove_file()
        }
        Some(_) => Err(io::Error::new(io::ErrorKind::IsADirectory, folder_error)),
    }
}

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
