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

use super::{mutation, write_source_and_log, SourceWriteOutcome, SourceWriteTarget};
use crate::backup::PathFingerprint;
use crate::error::AftError;
use crate::file_identity::{self, FileIdentity};

/// Why a file was not replaced.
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
    write_if(path, content, || {
        mutation::before_last_look(path);
        seen.check_without_reading(path)
    })
}

/// Write `content` to `path` if `look`, the last thing before the new content
/// takes effect, finds the expected file.
fn write_if(
    path: &Path,
    content: &[u8],
    look: impl Fn() -> Result<(), AftError>,
) -> Result<SourceWriteOutcome, ReplaceError> {
    let changed = Cell::new(None);
    let still_expected = || {
        look().map_err(|error| {
            changed.set(Some(error));
            io::Error::other("the file changed")
        })
    };
    let target = SourceWriteTarget::ReplaceIf(&still_expected);
    let written = write_source_and_log(path, content, None, target);
    match changed.take() {
        Some(error) => Err(ReplaceError::Changed(error)),
        None => written.map_err(ReplaceError::Failed),
    }
}

const NOT_OURS: &str = "it no longer holds what AFT wrote, so it was left as it is";

/// A replaced file, and what it takes to put it back.
struct Replaced<'a> {
    path: PathBuf,
    original: Cow<'a, [u8]>,
    installed: PathFingerprint,
}

impl Replaced<'_> {
    fn restore(&self) -> io::Result<()> {
        // A failed write can leave the old text in place, and two names can
        // lead to the same file.
        if mutation::read_regular(&self.path).is_ok_and(|now| *now == *self.original) {
            return Ok(());
        }
        let still_ours = || {
            if holds(&self.path, &self.installed) {
                Ok(())
            } else {
                Err(io::Error::other(NOT_OURS))
            }
        };
        let target = SourceWriteTarget::ReplaceIf(&still_ours);
        let written = write_source_and_log(&self.path, &self.original, None, target)?;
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

/// The files that one operation has replaced so far.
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
        let written = write_if(path, content, || {
            mutation::before_check(path);
            seen.check(path).or_else(|error| {
                if self.wrote_through_another_name(path) {
                    Ok(())
                } else {
                    Err(error)
                }
            })
        });
        if matches!(written, Err(ReplaceError::Changed(_))) {
            return written;
        }
        // A write that failed can have left the new content there as well.
        self.0.push(Replaced {
            path: path.to_path_buf(),
            original: original.into(),
            installed: PathFingerprint::of_bytes(content),
        });
        written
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

    /// Put back every file that still holds what the operation wrote, the last
    /// one first, and call `restored` with its path and content. Returns the
    /// files that were not put back, each with the reason. The caller holds
    /// the files' locks.
    pub fn restore(self, mut restored: impl FnMut(&Path, &[u8])) -> Vec<(PathBuf, String)> {
        let mut left = Vec::new();
        for file in self.0.into_iter().rev() {
            match file.restore() {
                Ok(()) => restored(&file.path, &file.original),
                Err(error) => left.push((file.path, error.to_string())),
            }
        }
        left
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
