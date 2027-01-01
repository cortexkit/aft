use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};

use aft_base::file_identity::FileIdentity;
use aft_base::held_entry::{EntryKind, HeldEntry};
use aft_base::office_lock::{check_office_lock, OfficeWrite};

use super::undo_versions::{changed, io_error, read_file, Capture, State, Version};
use super::undo_write::{put_back, restore_entry, Installed, Write};
use super::{AftError, BackupEntry, BackupEntryKind};
use crate::edit::{guarded, mutation};

pub(super) type Target = (PathBuf, BackupEntry, Capture);

pub(super) fn check_linked_contents(
    targets: &[Target],
) -> Result<HashMap<FileIdentity, Vec<&Path>>, AftError> {
    let mut groups = HashMap::<_, Vec<_>>::new();
    for (path, backup, before) in targets {
        if let Some(version) = &before.version {
            if version.kind == EntryKind::File && version.identity != FileIdentity::Unavailable {
                groups
                    .entry(version.identity)
                    .or_default()
                    .push((path, backup));
            }
        }
    }
    let mut linked_targets = HashMap::new();
    for (identity, group) in groups.into_iter().filter(|(_, group)| group.len() > 1) {
        let bytes = |path: &Path, backup: &BackupEntry| {
            backup
                .content_bytes()
                .map_err(|error| io_error(path, error))
        };
        let (first_path, first) = group[0];
        let first_bytes = bytes(first_path, first)?;
        for (path, backup) in &group[1..] {
            if first.mode != backup.mode || first_bytes != bytes(path, backup)? {
                return Err(AftError::FileChangedSinceRead {
                    path: group
                        .iter()
                        .map(|(path, _)| path.display().to_string())
                        .collect::<Vec<_>>()
                        .join(", "),
                });
            }
        }
        linked_targets.insert(
            identity,
            group.into_iter().map(|(path, _)| path.as_path()).collect(),
        );
    }
    Ok(linked_targets)
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Links {
    delta: i64,
    changes: usize,
}

struct Written<'a> {
    path: PathBuf,
    before: &'a Capture,
    after: Option<Version>,
    installed: Option<Installed>,
    links: Links,
}

#[derive(Default)]
pub(super) struct UndoTransaction<'a> {
    written: Vec<Written<'a>>,
    altered_links: HashMap<FileIdentity, Links>,
    // When two backups restore the same bytes and mode to one inode, the
    // first write restores both names. Remember its version for the next check.
    written_inodes: HashMap<FileIdentity, usize>,
    linked_targets: HashMap<FileIdentity, Vec<&'a Path>>,
    created_dirs: Vec<(PathBuf, Option<Version>)>,
}

impl<'a> UndoTransaction<'a> {
    pub(super) fn with_linked_targets(
        linked_targets: HashMap<FileIdentity, Vec<&'a Path>>,
    ) -> Self {
        Self {
            linked_targets,
            ..Self::default()
        }
    }

    fn links(&self, version: Option<&Version>) -> Links {
        version
            .and_then(|version| self.altered_links.get(&version.identity))
            .copied()
            .unwrap_or_default()
    }

    fn note_links(&mut self, write: &Write) {
        for &(identity, delta) in &write.link_changes {
            if identity != FileIdentity::Unavailable {
                let notes = self.altered_links.entry(identity).or_default();
                notes.delta += delta;
                notes.changes += 1;
            }
        }
    }

    fn check(
        &self,
        entry: &HeldEntry,
        seen: Option<&Version>,
        baseline: Links,
        matches_content: impl FnOnce() -> bool,
    ) -> Result<(), AftError> {
        let conflict = || changed(entry.shown());
        let now = Version::read(entry).map_err(|_| conflict())?;
        match (seen, now.as_ref()) {
            (None, None) => return Ok(()),
            (Some(seen), Some(now)) => {
                let links = self.links(Some(seen));
                if seen.same_directory(now) {
                    return Ok(());
                }
                if seen == now && cfg!(unix) {
                    return Ok(());
                }
                if (seen == now
                    || (links != baseline
                        && seen.same_after_link_change(now, links.delta - baseline.delta)))
                    && matches_content()
                    && Version::read(entry).is_ok_and(|again| again.as_ref() == Some(now))
                {
                    return Ok(());
                }
            }
            _ => {}
        }
        Err(conflict())
    }

    pub(super) fn restore(
        &mut self,
        path: &Path,
        backup: &BackupEntry,
        before: &'a Capture,
    ) -> Result<(), AftError> {
        let mut dirs = Vec::new();
        let entry = if backup.kind == BackupEntryKind::Tombstone {
            HeldEntry::of(path)
        } else {
            HeldEntry::with_folders(path, &mut dirs)
        };
        self.created_dirs.extend(dirs.into_iter().map(|path| {
            let version = Version::at_path(&path).ok().flatten();
            (path, version)
        }));
        let entry = match entry {
            Ok(entry) => entry,
            Err(error)
                if error.kind() == io::ErrorKind::NotFound
                    && backup.kind == BackupEntryKind::Tombstone =>
            {
                mutation::before_check(path);
                return guarded::last_look(path, || {
                    if before.version.is_none()
                        && Version::at_path(path).is_ok_and(|now| now.is_none())
                    {
                        Ok(())
                    } else {
                        Err(changed(path))
                    }
                });
            }
            Err(error) => return Err(io_error(path, error)),
        };
        let through_alias = before.version.as_ref().and_then(|seen| {
            self.written_inodes
                .get(&seen.identity)
                .map(|&index| &self.written[index])
        });
        let look = || {
            if let Some(written) = through_alias {
                self.check_installed(&entry, written)
            } else {
                self.check(
                    &entry,
                    before.version.as_ref(),
                    Links::default(),
                    || match &before.state {
                        State::Regular { bytes, .. } => {
                            read_file(&entry).is_ok_and(|now| now.as_slice() == bytes.as_ref())
                        }
                        State::Symlink { target } => {
                            entry.read_link().is_ok_and(|now| now == *target)
                        }
                        _ => true,
                    },
                )
            }
        };
        if through_alias.is_some() && backup.kind == BackupEntryKind::Content {
            mutation::before_check(path);
            return guarded::last_look(path, look);
        }

        let check_ready = || {
            check_office_lock(path, OfficeWrite::Restore)?;
            // An in-place write to a hard link also changes its other names.
            if let Some(paths) = before
                .version
                .as_ref()
                .and_then(|seen| self.linked_targets.get(&seen.identity))
            {
                for other in paths.iter().copied().filter(|other| *other != path) {
                    check_office_lock(other, OfficeWrite::Restore)?;
                }
            }
            Ok(())
        };
        let mut write = Write::default();
        let outcome = restore_entry(&entry, backup, &look, &check_ready, &mut write);
        self.note_links(&write);
        if let Some((after, installed)) = write.after {
            let links = self.links(after.as_ref());
            if backup.kind == BackupEntryKind::Content && outcome.is_ok() {
                if let (Some(before), Some(after)) = (&before.version, &after) {
                    if before.identity != FileIdentity::Unavailable
                        && before.identity == after.identity
                    {
                        self.written_inodes
                            .insert(after.identity, self.written.len());
                    }
                }
            }
            self.written.push(Written {
                path: entry.shown().to_path_buf(),
                before,
                after,
                installed,
                links,
            });
        }
        outcome
    }

    fn check_installed(&self, entry: &HeldEntry, written: &Written<'_>) -> Result<(), AftError> {
        // Compare both the stamp and what undo installed: another save might
        // have landed before the stamp could be observed after the write.
        if let Some(value) = &written.installed {
            if written.after.is_none() || !value.matches(entry) {
                return Err(changed(entry.shown()));
            }
        }
        self.check(entry, written.after.as_ref(), written.links, || {
            written
                .installed
                .as_ref()
                .is_none_or(|value| value.matches(entry))
        })
    }

    pub(super) fn set_directory_mode(
        &mut self,
        path: &Path,
        mode: Option<u32>,
    ) -> Result<(), AftError> {
        #[cfg(unix)]
        if let Some(mode) = mode {
            if let Some(index) = self.written.iter().position(|written| written.path == path) {
                let entry = HeldEntry::of(path).map_err(|error| io_error(path, error))?;
                guarded::last_look(path, || self.check_installed(&entry, &self.written[index]))?;
                entry
                    .set_mode(mode & 0o7777)
                    .map_err(|error| io_error(path, error))?;
                self.written[index].after = Version::read(&entry).ok().flatten();
            }
        }
        #[cfg(not(unix))]
        let _ = (path, mode);
        Ok(())
    }

    fn rollback(mut self) -> bool {
        let mut ok = true;
        while let Some(written) = self.written.pop() {
            let Ok(entry) = HeldEntry::of(&written.path) else {
                ok = false;
                continue;
            };
            let entry = &entry;
            let path = entry.shown();
            let look = || self.check_installed(entry, &written);
            if matches!(written.installed, Some(Installed::Directory)) {
                mutation::before_check(path);
                ok &= guarded::last_look(path, look).is_ok() && entry.remove_folder().is_ok();
                continue;
            }
            let mut write = Write::default();
            let unlink_first = matches!(written.installed, Some(Installed::HardLink(_)));
            ok &= put_back(
                entry,
                &written.before.state,
                &look,
                &mut write,
                unlink_first,
            )
            .is_ok();
            self.note_links(&write);
        }
        for (path, seen) in self.created_dirs.into_iter().rev() {
            let removed = HeldEntry::of(&path).and_then(|entry| {
                guarded::last_look(&path, || match Version::read(&entry)? {
                    None => Ok(()),
                    Some(now) if seen.as_ref().is_some_and(|seen| seen.same_directory(&now)) => {
                        entry.remove_folder()
                    }
                    _ => Err(io::Error::other(guarded::NOT_OURS)),
                })
            });
            ok &= removed.is_ok()
                || removed.is_err_and(|error| error.kind() == io::ErrorKind::NotFound);
        }
        ok
    }

    pub(super) fn abort(self, path: &Path, error: AftError, operation: bool) -> AftError {
        let touched = !self.written.is_empty() || !self.created_dirs.is_empty();
        let ok = self.rollback();
        let error = match error {
            AftError::FileChangedSinceRead { path } if touched => {
                return AftError::UndoConflict {
                    path,
                    rollback_succeeded: ok,
                };
            }
            error @ AftError::FileChangedSinceRead { .. } => return error,
            error => error,
        };
        if ok && !operation {
            return error;
        }
        io_error(
            path,
            format!(
            "{error}; restore_last_operation aborted; partial_rollback: {}; rollback_succeeded: {}",
            !ok, ok
        ),
        )
    }
}
