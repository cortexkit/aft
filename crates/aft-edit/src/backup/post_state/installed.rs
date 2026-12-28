//! What AFT itself put at the paths of the undo steps that are still open.
//!
//! An undo step ends by recording what AFT left at its path, so that a later
//! undo can tell that from someone else's save. An editor can save the file
//! before the request ends, so reading the path at that point could take the
//! editor's save for AFT's content. The writers note what they install instead.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError, Weak};

use crate::backup::boundary::{current_history_admission, HistoryGeneration};
use crate::backup::{canonicalize_key, PathFingerprint};

/// One undo step whose mutation has not finished.
#[derive(Debug)]
pub(in crate::backup) struct OpenStep {
    generation: HistoryGeneration,
    /// What the path held when the step was saved.
    before: PathFingerprint,
    /// The last content AFT installed since then.
    installed: Mutex<Option<PathFingerprint>>,
}

impl OpenStep {
    pub(super) fn before(&self) -> &PathFingerprint {
        &self.before
    }

    pub(super) fn installed(&self) -> Option<PathFingerprint> {
        self.installed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn install(&self, content: PathFingerprint) {
        *self
            .installed
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(content);
    }
}

thread_local! {
    /// A request saves its steps and writes on one thread. An entry is dead
    /// once its step finished or was discarded.
    static OPEN: RefCell<Vec<(PathBuf, Weak<OpenStep>)>> = const { RefCell::new(Vec::new()) };
}

/// Note what this thread writes at `key` until the returned step is dropped.
pub(super) fn open(
    key: &Path,
    before: PathFingerprint,
    generation: HistoryGeneration,
) -> Arc<OpenStep> {
    let step = Arc::new(OpenStep {
        generation,
        before,
        installed: Mutex::new(None),
    });
    OPEN.with_borrow_mut(|open| {
        open.retain(|(_, step)| step.strong_count() > 0);
        open.push((key.to_path_buf(), Arc::downgrade(&step)));
    });
    step
}

/// The open step for `path`. Without any open step, `path` is not looked at.
fn step_at(path: &Path) -> Option<Arc<OpenStep>> {
    let generation = match current_history_admission() {
        Some(admission) => Some(admission.require_generation().ok()?),
        None => None,
    };
    OPEN.with_borrow(|open| {
        if !open.iter().any(|(_, step)| step.strong_count() > 0) {
            return None;
        }
        let key = canonicalize_key(path);
        open.iter()
            .rev()
            .filter(|(open_key, _)| *open_key == key)
            .filter_map(|(_, step)| step.upgrade())
            .find(|step| generation.is_none_or(|generation| step.generation == generation))
    })
}

/// AFT replaced or created the file at `path` with `bytes`.
pub(crate) fn wrote(path: &Path, bytes: &[u8]) {
    if let Some(step) = step_at(path) {
        // A write through a symlink leaves the link itself as it was.
        if !matches!(step.before, PathFingerprint::Symlink(_)) {
            step.install(PathFingerprint::of_bytes(bytes));
        }
    }
}

/// AFT appended `addition` to the file at `path`, which held `before`, or
/// didn't exist. If that isn't what the step saved, someone else changed the
/// file in between, and the result is not AFT's content alone.
pub fn appended(path: &Path, before: Option<&[u8]>, addition: &[u8]) {
    let Some(step) = step_at(path) else {
        return;
    };
    let found = before.map_or(PathFingerprint::Absent, PathFingerprint::of_bytes);
    if step.installed().as_ref().unwrap_or(&step.before) == &found {
        step.install(PathFingerprint::of_bytes(
            &[before.unwrap_or_default(), addition].concat(),
        ));
    }
}

/// AFT moved the file at `source` to `destination` as it was. The destination
/// then holds what the source's step saved. A save that reached the source
/// after that step moved along with it, and is not AFT's content.
pub fn moved(source: &Path, destination: &Path) {
    if let (Some(from), Some(to)) = (step_at(source), step_at(destination)) {
        to.install(from.installed().unwrap_or_else(|| from.before.clone()));
    }
}

/// The key of the step that is open for `path`, for [`follow_rename`].
pub(crate) fn open_key(path: &Path) -> Option<PathBuf> {
    step_at(path).map(|_| canonicalize_key(path))
}

/// Only the case of a file's name changed. Its step stays under the old name
/// `key`, so writes to `renamed` belong to that step.
pub(crate) fn follow_rename(key: &Path, renamed: &Path) {
    let renamed = canonicalize_key(renamed);
    OPEN.with_borrow_mut(|open| {
        for (open_key, _) in open.iter_mut().filter(|(open_key, _)| open_key == key) {
            open_key.clone_from(&renamed);
        }
    });
}
