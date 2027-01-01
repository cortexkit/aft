use std::io;
use std::path::Path;
use std::sync::Arc;

use aft_base::file_identity::FileIdentity;
use aft_base::held_entry::{EntryKind, HeldEntry};
use aft_base::office_lock::{check_office_lock, OfficeWrite};
use aft_base::settings_approval::{before_link, before_remove};

use super::undo_versions::{changed, io_error, read_file, State, Version};
use super::{refuse_storage_path, AftError, BackupEntry, BackupEntryKind};
use crate::edit::{case_rename, guarded, mutation};

pub(super) enum Value<'a> {
    Missing,
    Bytes(Arc<[u8]>, Option<u32>),
    Symlink(&'a Path),
    HardLink(&'a Path),
    Directory,
}

pub(super) enum Installed {
    Bytes(Arc<[u8]>),
    Symlink(std::path::PathBuf),
    HardLink(FileIdentity),
    Directory,
}

impl Installed {
    pub(super) fn matches(&self, entry: &HeldEntry) -> bool {
        match self {
            Self::Bytes(bytes) => {
                read_file(entry).is_ok_and(|now| now.as_slice() == bytes.as_ref())
            }
            Self::Symlink(target) => entry.read_link().is_ok_and(|now| now == *target),
            Self::HardLink(identity) => Version::read(entry).is_ok_and(|now| {
                now.is_some_and(|now| now.kind == EntryKind::File && now.identity == *identity)
            }),
            Self::Directory => entry
                .kind()
                .is_ok_and(|kind| kind == Some(EntryKind::Folder)),
        }
    }
}

#[derive(Default)]
pub(super) struct Write {
    // Outer None means no mutation; inner None means the name was removed.
    pub(super) after: Option<(Option<Version>, Option<Installed>)>,
    pub(super) link_changes: Vec<(FileIdentity, i64)>,
}

impl Write {
    fn installed(&mut self, entry: &HeldEntry, value: Installed) -> Result<(), AftError> {
        let version = Version::read(entry).ok().flatten();
        self.after = Some((version.clone(), Some(value)));
        if version.is_none() {
            return Err(changed(entry.shown()));
        }
        Ok(())
    }
}

pub(super) fn check_undo_target(path: &Path) -> Result<(), AftError> {
    refuse_storage_path(path)?;
    check_office_lock(path, OfficeWrite::Restore)
}

pub(super) fn restore_entry(
    entry: &HeldEntry,
    backup: &BackupEntry,
    look: &dyn Fn() -> Result<(), AftError>,
    check_ready: &dyn Fn() -> Result<(), AftError>,
    write: &mut Write,
) -> Result<(), AftError> {
    let path = entry.shown();
    let value = match backup.kind {
        BackupEntryKind::Content => Value::Bytes(
            backup
                .content_bytes()
                .map_err(|error| io_error(path, error))?,
            backup.mode,
        ),
        BackupEntryKind::Tombstone => Value::Missing,
        BackupEntryKind::Directory => Value::Directory,
        BackupEntryKind::Symlink => Value::Symlink(
            backup
                .link_target
                .as_deref()
                .ok_or_else(|| io_error(path, "symlink backup entry missing target"))?,
        ),
        BackupEntryKind::HardLink => Value::HardLink(
            backup
                .link_to
                .as_deref()
                .ok_or_else(|| io_error(path, "hard-link backup entry missing link_to"))?,
        ),
    };
    apply(entry, value, look, check_ready, write, false)
}

pub(super) fn put_back(
    entry: &HeldEntry,
    state: &State,
    look: &dyn Fn() -> Result<(), AftError>,
    write: &mut Write,
    unlink_first: bool,
) -> Result<(), AftError> {
    let value = match state {
        State::Missing => Value::Missing,
        State::Regular { bytes, mode } => Value::Bytes(Arc::clone(bytes), *mode),
        State::Symlink { target } => Value::Symlink(target),
        State::Directory | State::Other => return Err(changed(entry.shown())),
    };
    apply(entry, value, look, &|| Ok(()), write, unlink_first)
}

fn apply(
    entry: &HeldEntry,
    value: Value<'_>,
    look: &dyn Fn() -> Result<(), AftError>,
    check_ready: &dyn Fn() -> Result<(), AftError>,
    write: &mut Write,
    unlink_first: bool,
) -> Result<(), AftError> {
    let path = entry.shown();
    let failure = |error| io_error(path, error);
    let unchanged = || {
        look()?;
        check_ready()
    };
    let look = &unchanged;
    mutation::before_check(path);
    look()?;
    let current = Version::read(entry).map_err(failure)?;
    let missing = || {
        check_missing(entry)?;
        check_ready()
    };
    match value {
        Value::Bytes(bytes, mode) => {
            let look = if current
                .as_ref()
                .is_some_and(|now| now.kind == EntryKind::Link)
                || (unlink_first && current.is_some())
            {
                remove(entry, current.as_ref(), look, write, "path is a directory")?;
                &missing as &dyn Fn() -> Result<(), AftError>
            } else {
                look
            };
            let create_only = current.is_none() || write.after.is_some();
            let outcome = guarded::restore_held_if(entry, &bytes, mode, create_only, look)
                .map_err(|error| match error {
                    guarded::ReplaceError::Changed(error) => error,
                    guarded::ReplaceError::Failed(error) => create_error(entry, create_only, error),
                })?;
            write.installed(entry, Installed::Bytes(Arc::clone(&bytes)))?;
            // An in-place write keeps the file's spelling. A case-only move
            // records the backup under its old name, which undo must restore.
            if let Some(actual) = case_rename::previous_spelling(path) {
                let expected = &write.after.as_ref().unwrap().0;
                let check = || {
                    guarded::last_look(path, || {
                        if Version::read(entry).is_ok_and(|now| now == *expected) {
                            Ok(())
                        } else {
                            Err(io::Error::other(changed(path)))
                        }
                    })
                };
                case_rename::rename_if(&actual, path, check).map_err(|error| {
                    if error.get_ref().is_some_and(|error| error.is::<AftError>()) {
                        changed(path)
                    } else {
                        failure(error)
                    }
                })?;
                write.installed(entry, Installed::Bytes(bytes))?;
            }
            for warning in outcome.warnings {
                crate::slog_warn!("undo restore {}: {warning}", path.display());
            }
            #[cfg(not(unix))]
            if mode.is_some() {
                crate::durability::sync_file(&entry.open(false, true).map_err(failure)?, path)
                    .map_err(failure)?;
            }
        }
        Value::Missing => remove(
            entry,
            current.as_ref(),
            look,
            write,
            "tombstone target is a directory",
        )?,
        Value::Symlink(target) => {
            remove(entry, current.as_ref(), look, write, "path is a directory")?;
            before_link(path).map_err(failure)?;
            check_ready()?;
            // Windows distinguishes links to folders. A relative target is
            // looked up from the working folder, as in the original restore.
            entry
                .create_link(target, cfg!(windows) && target.is_dir())
                .map_err(|error| create_error(entry, true, error))?;
            write.installed(entry, Installed::Symlink(target.to_path_buf()))?;
        }
        Value::HardLink(source) => {
            refuse_storage_path(source)?;
            let source = HeldEntry::of(source).map_err(failure)?;
            let version = Version::read(&source)
                .map_err(failure)?
                .ok_or_else(|| failure(io::ErrorKind::NotFound.into()))?;
            remove(entry, current.as_ref(), look, write, "path is a directory")?;
            before_link(path).map_err(failure)?;
            check_ready()?;
            source
                .hard_link(entry)
                .map_err(|error| create_error(entry, true, error))?;
            write.link_changes.push((version.identity, 1));
            write.installed(entry, Installed::HardLink(version.identity))?;
        }
        Value::Directory => {
            guarded::last_look(path, look)?;
            match current.map(|now| now.kind) {
                Some(EntryKind::Folder) => {}
                Some(_) => {
                    return Err(io_error(
                        path,
                        "a file or symlink now stands where the directory was",
                    ))
                }
                None => {
                    entry
                        .create_folder(None)
                        .map_err(|error| create_error(entry, true, error))?;
                    write.installed(entry, Installed::Directory)?;
                }
            }
        }
    }
    Ok(())
}

fn check_missing(entry: &HeldEntry) -> Result<(), AftError> {
    if Version::read(entry).is_ok_and(|version| version.is_none()) {
        Ok(())
    } else {
        Err(changed(entry.shown()))
    }
}

fn create_error(entry: &HeldEntry, create_only: bool, error: io::Error) -> AftError {
    if create_only
        && (error.kind() == io::ErrorKind::AlreadyExists || check_missing(entry).is_err())
    {
        changed(entry.shown())
    } else {
        io_error(entry.shown(), error)
    }
}

fn remove(
    entry: &HeldEntry,
    current: Option<&Version>,
    look: &dyn Fn() -> Result<(), AftError>,
    write: &mut Write,
    folder_error: &str,
) -> Result<(), AftError> {
    let path = entry.shown();
    if current.is_some_and(|now| matches!(now.kind, EntryKind::File | EntryKind::Link)) {
        before_remove(path).map_err(|error| io_error(path, error))?;
    }
    guarded::last_look(path, look)?;
    match current {
        None => Ok(()),
        Some(now) if matches!(now.kind, EntryKind::File | EntryKind::Link) => {
            entry.remove_file().map_err(|error| io_error(path, error))?;
            write.after = Some((None, None));
            write.link_changes.push((now.identity, -1));
            Ok(())
        }
        Some(_) => Err(io_error(path, folder_error)),
    }
}
