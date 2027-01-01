//! What a maintenance pass over a family needs to know: when each checkout
//! was last used, and whether anything on disk is no longer named.
//!
//! No other file of a family says that a checkout is used: a lease is
//! removed with its reader and names no checkout, and a state is written
//! only when files change. So each use sets the modification time of the
//! empty file `used/<checkout>`, at most once in [`MARK_EVERY`].

use std::fs::{self, OpenOptions};
use std::io;
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use super::{
    Family, FamilyError, Layout, MANIFEST_PREFIX, Manifest, STATE_PREFIX, StateRef, numbered_desc,
};
use crate::ids::{CheckoutId, Digest128, SegmentId};

/// How old a checkout's mark gets before a use renews it.
pub const MARK_EVERY: Duration = Duration::from_secs(60 * 60);

impl Layout {
    pub(super) fn used_dir(&self) -> PathBuf {
        self.dir.join("used")
    }

    fn used(&self, checkout: CheckoutId) -> PathBuf {
        self.used_dir().join(checkout.to_string())
    }
}

impl Family {
    /// Whether another process removed the family's folder since this one
    /// opened it. A folder that is missing together with the one holding it
    /// is on a volume that is not connected, not removed.
    pub(super) fn is_removed(&self) -> bool {
        matches!(
            fs::symlink_metadata(&self.layout.dir),
            Err(error) if error.kind() == io::ErrorKind::NotFound
        ) && self
            .layout
            .dir
            .parent()
            .is_some_and(std::path::Path::is_dir)
    }

    /// Whether the newest generation has a state for `checkout`; `false`
    /// when it cannot be read.
    #[must_use]
    pub fn has_publication(&self, checkout: CheckoutId) -> bool {
        self.newest_manifest()
            .is_ok_and(|(manifest, _)| manifest.checkout(checkout).is_some())
    }

    /// Records that `checkout` is used at `now`, unless its mark is younger
    /// than [`MARK_EVERY`]. Returns the time the mark now names: `now`, or
    /// that of the younger mark. A mark from the future, left by a clock
    /// that was set back since, is replaced.
    ///
    /// # Errors
    ///
    /// When the mark cannot be written.
    pub fn note_used(&self, checkout: CheckoutId, now: SystemTime) -> io::Result<SystemTime> {
        let path = self.layout.used(checkout);
        if let Ok(at) = fs::metadata(&path).and_then(|mark| mark.modified()) {
            if now.duration_since(at).is_ok_and(|age| age < MARK_EVERY) {
                return Ok(at);
            }
        }
        let mut options = OpenOptions::new();
        options.write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mark = match options.open(&path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                match fs::create_dir(self.layout.used_dir()) {
                    Err(error) if error.kind() != io::ErrorKind::AlreadyExists => {
                        return Err(error);
                    }
                    _ => {}
                }
                options.open(&path)?
            }
            opened => opened?,
        };
        mark.set_modified(now)?;
        Ok(now)
    }

    /// Whether `checkout` has a mark, of any age.
    #[must_use]
    pub fn is_marked(&self, checkout: CheckoutId) -> bool {
        self.layout.used(checkout).is_file()
    }

    /// When the checkout of `state` was last used: the later of its mark and
    /// its last publication, which counts for a build that writes no marks.
    /// `None` without a mark, when nothing says how long it has been unused.
    #[must_use]
    pub fn last_used(&self, state: &StateRef) -> Option<SystemTime> {
        let marked = fs::metadata(self.layout.used(state.checkout))
            .ok()?
            .modified()
            .ok()?;
        let published = self.published_at(state);
        Some(published.map_or(marked, |published| published.max(marked)))
    }

    /// When `state` was written; `None` when its file is gone.
    #[must_use]
    pub fn published_at(&self, state: &StateRef) -> Option<SystemTime> {
        fs::metadata(self.layout.state(state.checkout, state.number))
            .ok()?
            .modified()
            .ok()
    }

    /// Removes the mark of a checkout that left the family.
    pub fn forget_used(&self, checkout: CheckoutId) {
        let _ = crate::fs::remove_file(&self.layout.used(checkout));
    }

    /// Removes the marks of checkouts `newest` does not name that are older
    /// than `age` at `now`, such as those a publication retired. A younger
    /// one may belong to a checkout whose first build is still running.
    pub fn forget_unnamed_used(&self, newest: &Manifest, age: Duration, now: SystemTime) {
        let Ok(marks) = fs::read_dir(self.layout.used_dir()) else {
            return;
        };
        for mark in marks.flatten() {
            let Some(checkout) = mark
                .file_name()
                .to_str()
                .and_then(Digest128::from_hex)
                .map(CheckoutId::from_digest)
            else {
                continue;
            };
            let old = mark
                .metadata()
                .and_then(|metadata| metadata.modified())
                .is_ok_and(|at| now.duration_since(at).is_ok_and(|since| since > age));
            if old && newest.checkout(checkout).is_none() {
                self.forget_used(checkout);
            }
        }
    }

    /// Whether the folder holds a manifest, segment or state besides `newest`,
    /// the family's newest generation, or files from an unfinished write.
    /// A reclamation removes them unless a reader still needs them. A publication reclaims
    /// before the readers of the generation it replaced have moved on, so
    /// what they needed stays until something reclaims again.
    ///
    /// # Errors
    ///
    /// When the family's folders cannot be listed.
    pub fn holds_older_generations(&self, newest: &Manifest) -> Result<bool, FamilyError> {
        if numbered_desc(&self.layout.dir, MANIFEST_PREFIX)?.len() > 1 {
            return Ok(true);
        }
        if !super::names_with_suffix(&self.layout.tmp_dir(), ".seg")?.is_empty() {
            return Ok(true);
        }
        let segments = self.layout.segments_dir();
        if super::names_with_suffix(&segments, ".seg")?
            .iter()
            .any(|(name, _)| {
                super::canonical_number(name)
                    .is_some_and(|id| newest.segment(SegmentId::new(id)).is_none())
            })
        {
            return Ok(true);
        }
        // A state-only publication can leave no stray segment after a crash.
        // This walk only asks for reclamation; the writer and leases decide
        // which states may actually be removed.
        let checkouts = self.layout.checkouts_dir();
        for dir in fs::read_dir(&checkouts).map_err(FamilyError::io(&checkouts))? {
            let dir = dir.map_err(FamilyError::io(&checkouts))?.path();
            let Some(checkout) = super::writer::checkout_id_of(&dir) else {
                continue;
            };
            let named = newest.checkout(checkout).map(|state| state.number);
            for entry in fs::read_dir(&dir).map_err(FamilyError::io(&dir))? {
                let entry = entry.map_err(FamilyError::io(&dir))?;
                let name = entry.file_name();
                let number = name
                    .to_str()
                    .and_then(|name| name.strip_prefix(STATE_PREFIX))
                    .and_then(super::canonical_number);
                if number.is_some() && number != named {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests;
