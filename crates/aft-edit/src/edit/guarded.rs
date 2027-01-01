//! Replacing files that another program may save at any moment.
//!
//! AFT reads a file, works out its new text and replaces the file later. Its
//! locks only hold back other AFT calls: an editor can save the file at any
//! point in between, and with many files that can take a while. So each file is
//! compared once more right before it is replaced, and again before it is put
//! back. A save in the instant between that look and the replacement is still
//! lost, because no file system replaces a file only if it has not changed.

use std::borrow::Cow;
use std::cell::Cell;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

use super::{mutation, remote_links, write_source_and_log, SourceWriteOutcome, SourceWriteTarget};
use crate::backup::PathFingerprint;
use crate::error::AftError;
use crate::file_identity::{self, FileIdentity};

/// Why a file was not replaced or removed.
#[derive(Debug)]
pub enum ReplaceError {
    /// It is not the version that was read. It was left as it is.
    Changed(AftError),
    Failed(io::Error),
}

impl ReplaceError {
    /// The error code of a reply, which is `failed` unless the file changed.
    pub fn code(&self, failed: &'static str) -> &'static str {
        match self {
            Self::Changed(error) => error.code(),
            Self::Failed(_) => failed,
        }
    }
}

impl fmt::Display for ReplaceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Changed(error @ AftError::NotATextFile { .. }) => error.fmt(f),
            Self::Changed(_) => {
                f.write_str("it changed on disk after this call read it, so it was left as it is")
            }
            Self::Failed(error) => error.fmt(f),
        }
    }
}

/// Replace or create the file at `path` if it is still the version `seen`. The
/// caller holds the file's lock.
pub(crate) fn replace_seen(
    path: &Path,
    content: &[u8],
    seen: &mutation::Version,
) -> Result<SourceWriteOutcome, ReplaceError> {
    write_if(path, content, None, None, || check_seen(path, seen))
}

/// Replace the same version whose bytes the text writer checked before writing.
pub(crate) fn replace_text_seen(
    path: &Path,
    content: &[u8],
    seen: &mutation::Version,
) -> Result<SourceWriteOutcome, ReplaceError> {
    write_if(path, content, None, None, || {
        check_seen_with_content(path, seen)
    })
}

/// Replace a file from a non-text editor after comparing its original version.
/// The caller holds the file's mutation lock and has verified the replacement.
#[doc(hidden)]
pub fn replace_bytes_seen(
    path: &Path,
    content: &[u8],
    seen: &mutation::Version,
    check_ready: impl Fn() -> Result<(), AftError>,
) -> Result<SourceWriteOutcome, ReplaceError> {
    write_if(path, content, None, None, || {
        last_look(path, || seen.check_exact_bytes(path))?;
        check_ready()
    })
}

/// If filesystem metadata cannot reliably show whether the file changed, compare the actual bytes.
#[doc(hidden)]
pub fn check_seen_with_content(path: &Path, seen: &mutation::Version) -> Result<(), AftError> {
    last_look(path, || seen.check(path))
}

/// Compare at the point of mutation, without rereading the file's contents.
/// An in-place append uses this after opening the file, or before creating it.
pub fn check_seen(path: &Path, seen: &mutation::Version) -> Result<(), AftError> {
    last_look(path, || seen.check_without_reading(path))
}

pub(crate) fn last_look<T>(path: &Path, look: impl FnOnce() -> T) -> T {
    mutation::before_last_look(path);
    look()
}

/// Restore bytes and their saved mode only while the rollback still owns the file.
pub(crate) fn restore_if(
    path: &Path,
    content: &[u8],
    mode: Option<u32>,
    look: &dyn Fn() -> Result<(), AftError>,
) -> Result<SourceWriteOutcome, ReplaceError> {
    write_if(path, content, mode, None, || last_look(path, look))
}

/// Compare and restore using the same open parent folder. If the name was
/// missing, publish without replacing even if a file arrives after the check.
pub(crate) fn restore_held_if(
    entry: &aft_base::held_entry::HeldEntry,
    content: &[u8],
    mode: Option<u32>,
    create_only: bool,
    look: impl Fn() -> Result<(), AftError>,
) -> Result<SourceWriteOutcome, ReplaceError> {
    write_if(
        entry.shown(),
        content,
        mode,
        Some((entry, create_only)),
        || last_look(entry.shown(), &look),
    )
}

/// Remove the file or link at `path` if it is still the version `seen`, for
/// example the source of a finished move. The caller holds the file's lock.
pub fn remove_seen(path: &Path, seen: &mutation::Version) -> Result<(), ReplaceError> {
    let changed = Cell::new(None);
    let still_seen = || {
        mutation::before_check(path);
        mutation::before_last_look(path);
        match seen.check(path) {
            // Removing a file that is gone reports that by itself.
            Err(error) if std::fs::symlink_metadata(path).is_ok() => {
                changed.set(Some(error));
                Err(io::Error::other("the file changed"))
            }
            _ => Ok(()),
        }
    };
    let removed = remote_links::unlink_if(path, still_seen);
    match changed.take() {
        Some(error) => Err(ReplaceError::Changed(error)),
        None => removed.map_err(ReplaceError::Failed),
    }
}

/// Write `content` to `path` if `look`, the last thing before the new content
/// takes effect, finds the expected file.
fn write_if(
    path: &Path,
    content: &[u8],
    mode: Option<u32>,
    held: Option<(&aft_base::held_entry::HeldEntry, bool)>,
    look: impl Fn() -> Result<(), AftError>,
) -> Result<SourceWriteOutcome, ReplaceError> {
    let changed = Cell::new(None);
    let still_expected = || {
        look().map_err(|error| {
            changed.set(Some(error));
            io::Error::other("the file changed")
        })
    };
    let target = match held {
        Some((entry, create_only)) => SourceWriteTarget::RestoreIf {
            entry,
            create_only,
            check: &still_expected,
        },
        None => SourceWriteTarget::ReplaceIf(&still_expected),
    };
    let written = write_source_and_log(path, content, mode, target);
    match changed.take() {
        Some(error) => Err(ReplaceError::Changed(error)),
        None => written.map_err(ReplaceError::Failed),
    }
}

/// Why a rollback left a file that was changed after the operation wrote it.
pub const NOT_OURS: &str = "it no longer holds what AFT wrote, so it was left as it is";

/// A written file, and what it takes to put back what was there before.
struct Replaced<'a> {
    path: PathBuf,
    /// `None` if the operation created the file.
    original: Option<Cow<'a, [u8]>>,
    installed: PathFingerprint,
}

impl Replaced<'_> {
    /// Whether the path holds what it held before the operation. A failed write
    /// can leave the old text in place, and two names can lead to one file.
    fn is_back(&self) -> bool {
        let now = mutation::read_regular(&self.path);
        match &self.original {
            Some(original) => now.is_ok_and(|now| *now == **original),
            None => now.is_err_and(|error| error.kind() == io::ErrorKind::NotFound),
        }
    }

    fn restore(&self) -> io::Result<()> {
        if self.is_back() {
            return Ok(());
        }
        let still_ours = || {
            mutation::before_last_look(&self.path);
            if holds(&self.path, &self.installed) {
                Ok(())
            } else {
                Err(io::Error::other(NOT_OURS))
            }
        };
        let Some(original) = &self.original else {
            return remote_links::unlink_if(&self.path, still_ours);
        };
        let target = SourceWriteTarget::ReplaceIf(&still_ours);
        let written = write_source_and_log(&self.path, original, None, target)?;
        for warning in written.warnings {
            crate::slog_warn!("rollback of {}: {warning}", self.path.display());
        }
        Ok(())
    }
}

/// The same comparison that undo makes: by content and not by the file's
/// identity, because an editor that saves unchanged text can put a new file
/// there, and putting back the old text then loses nothing.
fn holds(path: &Path, content: &PathFingerprint) -> bool {
    mutation::read_regular(path).is_ok_and(|now| PathFingerprint::of_bytes(&now) == *content)
}

/// The files that one operation has replaced or created so far.
#[derive(Default)]
pub struct ReplacedFiles<'a>(Vec<Replaced<'a>>);

impl<'a> ReplacedFiles<'a> {
    /// Replace the file at `path`, which held `original`, with `content` if it
    /// is still the version `seen`. The caller holds the file's lock.
    pub fn replace(
        &mut self,
        path: &Path,
        original: impl Into<Cow<'a, [u8]>>,
        content: &[u8],
        seen: &mutation::Version,
    ) -> Result<SourceWriteOutcome, ReplaceError> {
        let written = write_if(path, content, None, None, || {
            mutation::before_check(path);
            match seen.check(path) {
                Ok(()) => seen.require_text(path),
                Err(error) => {
                    if self.wrote_through_another_name(path) {
                        mutation::Version::read(path).require_text(path)
                    } else {
                        Err(error)
                    }
                }
            }
        });
        if matches!(written, Err(ReplaceError::Changed(_))) {
            return written;
        }
        // A write that failed can have left the new content there as well.
        self.note(path, Some(original.into()), content);
        written
    }

    /// The version that `path` must still be, if it was read as `seen`. That is
    /// the current one if this operation itself has written the same file
    /// through a hard link or a symlink since.
    pub fn expected_version(&self, path: &Path, seen: &mutation::Version) -> mutation::Version {
        if seen.check(path).is_ok() {
            return seen.clone();
        }
        let current = mutation::Version::read(path);
        if self.wrote_through_another_name(path) {
            current
        } else {
            seen.clone()
        }
    }

    /// Note a file that the caller wrote by other means: it held `original`, or
    /// didn't exist, and now holds `installed`.
    pub fn note(&mut self, path: &Path, original: Option<Cow<'a, [u8]>>, installed: &[u8]) {
        self.0.push(Replaced {
            path: path.to_path_buf(),
            original,
            installed: PathFingerprint::of_bytes(installed),
        });
    }

    /// Whether `path` changed only because this operation wrote the same file
    /// through a hard link or a symlink.
    fn wrote_through_another_name(&self, path: &Path) -> bool {
        let identity = |path: &Path| {
            file_identity::metadata(path)
                .ok()
                .map(|(_, identity)| identity)
                .filter(|identity| *identity != FileIdentity::Unavailable)
        };
        let Some(file) = identity(path) else {
            return false;
        };
        self.0
            .iter()
            .any(|other| identity(&other.path) == Some(file) && holds(path, &other.installed))
    }

    /// Note that the caller changed the file at `path` once more, for example to
    /// the formatter's result, and that it now holds `installed`.
    pub fn now_holds(&mut self, path: &Path, installed: &[u8]) {
        if let Some(file) = self.0.iter_mut().rfind(|file| file.path == path) {
            file.installed = PathFingerprint::of_bytes(installed);
        }
    }

    /// Put back every file that still holds what the operation wrote, the last
    /// one first, and call `restored` with its path and content. A file that the
    /// operation created is removed instead. Returns the files that were left,
    /// each with the reason. The caller holds the files' locks.
    pub fn restore(self, mut restored: impl FnMut(&Path, &[u8])) -> Vec<(PathBuf, String)> {
        let mut left = Vec::new();
        for file in self.0.into_iter().rev() {
            match file.restore() {
                Ok(()) => {
                    if let Some(original) = &file.original {
                        restored(&file.path, original);
                    }
                }
                Err(error) => left.push((file, error.to_string())),
            }
        }
        // Another name of a file that was left can have put it back since.
        left.retain(|(file, _)| !file.is_back());
        left.into_iter()
            .map(|(file, reason)| (file.path, reason))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn files(names: &[&str]) -> (tempfile::TempDir, Vec<PathBuf>) {
        let dir = tempfile::tempdir().unwrap();
        let paths: Vec<_> = names.iter().map(|name| dir.path().join(name)).collect();
        for path in &paths {
            fs::write(path, "old").unwrap();
        }
        (dir, paths)
    }

    fn seen(path: &Path) -> mutation::Version {
        mutation::Version::read(path)
    }

    fn save_right_before_the_check(path: &Path) {
        let saved = path.to_path_buf();
        mutation::set_before_check(
            path,
            Some(std::sync::Arc::new(move || {
                fs::write(&saved, "saved elsewhere").unwrap();
            })),
        );
    }

    #[test]
    fn a_save_right_before_the_replacement_is_kept() {
        let (dir, paths) = files(&["a.txt", "b.txt"]);
        // With a second link the file is rewritten in place.
        fs::hard_link(&paths[1], dir.path().join("b-link.txt")).unwrap();
        for path in &paths {
            let version = seen(path);
            save_right_before_the_check(path);
            let mut replaced = ReplacedFiles::default();
            let result = replaced.replace(path, &b"old"[..], b"new", &version);
            mutation::set_before_check(path, None);
            assert!(matches!(result, Err(ReplaceError::Changed(_))));
            // A rollback has nothing to do with this file.
            assert!(replaced.restore(|_, _| panic!("restored")).is_empty());
            assert_eq!(fs::read_to_string(path).unwrap(), "saved elsewhere");
        }
        // No temporary file and no recovery copy stay behind.
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 3);
    }

    #[test]
    fn a_single_write_keeps_a_save_made_right_before_it() {
        let (dir, paths) = files(&["a.txt", "b.txt"]);
        // With a second link the file is rewritten in place.
        fs::hard_link(&paths[1], dir.path().join("b-link.txt")).unwrap();
        let created = dir.path().join("created.txt");
        let absent = mutation::Version::missing(&created);
        let versions = [
            (&paths[0], seen(&paths[0])),
            (&paths[1], seen(&paths[1])),
            (&created, absent),
        ];
        for (path, version) in versions {
            let saved = path.to_path_buf();
            let save = std::sync::Arc::new(move || fs::write(&saved, "saved elsewhere").unwrap());
            mutation::set_before_last_look(path, Some(save));
            let result = replace_seen(path, b"new", &version);
            mutation::set_before_last_look(path, None);
            assert!(matches!(result, Err(ReplaceError::Changed(_))));
            assert_eq!(fs::read_to_string(path).unwrap(), "saved elsewhere");
            replace_seen(path, b"new", &seen(path)).unwrap();
            assert_eq!(fs::read_to_string(path).unwrap(), "new");
        }
        // No temporary file and no recovery copy stay behind.
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 4);
    }

    #[test]
    fn a_rollback_keeps_later_saves_and_restores_the_rest() {
        let (_dir, paths) = files(&["a.txt", "b.txt", "c.txt"]);
        let mut replaced = ReplacedFiles::default();
        for path in &paths {
            replaced
                .replace(path, &b"old"[..], b"new", &seen(path))
                .unwrap();
        }
        fs::write(&paths[1], "saved elsewhere").unwrap();
        let mut restored = Vec::new();
        let left = replaced.restore(|path, _| restored.push(path.to_path_buf()));
        assert_eq!(restored, [paths[2].clone(), paths[0].clone()]);
        assert_eq!(left, [(paths[1].clone(), NOT_OURS.to_string())]);
        for (path, text) in paths.iter().zip(["old", "saved elsewhere", "old"]) {
            assert_eq!(fs::read_to_string(path).unwrap(), text);
        }
    }

    #[test]
    fn a_rollback_goes_on_after_a_file_it_cannot_put_back() {
        let (_dir, paths) = files(&["a.txt", "b.txt"]);
        let mut replaced = ReplacedFiles::default();
        for path in &paths {
            replaced
                .replace(path, &b"old"[..], b"new", &seen(path))
                .unwrap();
        }
        fs::remove_file(&paths[1]).unwrap();
        fs::create_dir(&paths[1]).unwrap();
        let left = replaced.restore(|_, _| {});
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].0, paths[1]);
        assert_eq!(fs::read_to_string(&paths[0]).unwrap(), "old");
    }

    #[test]
    fn a_rollback_removes_a_created_file_unless_it_was_saved() {
        let (dir, paths) = files(&["a.txt", "b.txt"]);
        let mut replaced = ReplacedFiles::default();
        for path in &paths {
            replaced.note(path, None, b"old");
        }
        replaced.note(&dir.path().join("gone.txt"), None, b"old");
        fs::write(&paths[1], "saved elsewhere").unwrap();
        let left = replaced.restore(|_, _| panic!("nothing was there before"));
        assert_eq!(left, [(paths[1].clone(), NOT_OURS.to_string())]);
        assert!(!paths[0].exists());
        assert_eq!(fs::read_to_string(&paths[1]).unwrap(), "saved elsewhere");
    }

    #[test]
    fn two_names_of_one_file_are_not_taken_for_someone_elses_save() {
        let (dir, mut paths) = files(&["a.txt"]);
        paths.push(dir.path().join("b.txt"));
        fs::hard_link(&paths[0], &paths[1]).unwrap();
        let versions = [seen(&paths[0]), seen(&paths[1])];
        let mut replaced = ReplacedFiles::default();
        for (path, version) in paths.iter().zip(&versions) {
            replaced
                .replace(path, &b"old"[..], b"new", version)
                .unwrap();
        }
        assert_eq!(fs::read_to_string(&paths[1]).unwrap(), "new");
        assert!(replaced.restore(|_, _| {}).is_empty());
        assert_eq!(fs::read_to_string(&paths[0]).unwrap(), "old");
    }
}
