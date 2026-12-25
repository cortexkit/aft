//! What changed-file reports ask of the project's file watcher.
//!
//! The watcher lives in `aft-index`, which this crate does not depend on. The
//! engine passes the watcher's own functions in, and nothing here answers for
//! it when they are missing.

use std::path::Path;
use std::time::Instant;

/// How the file watcher of one project judges its events.
#[doc(hidden)]
pub trait WatcherRules {
    /// Whether the watcher ignores changes at `path`.
    fn ignores(&self, path: &Path, is_dir: bool) -> bool;

    /// Whether events of this kind can change what a file holds, or whether it exists.
    fn invalidates(&self, kind: &notify::EventKind) -> bool;
}

/// Waits for the file watcher to catch up.
#[doc(hidden)]
pub trait WatcherFlush: std::fmt::Debug + Send + Sync {
    /// True once every change made under `root` before this call is in the
    /// journal, false when `deadline` passes first.
    fn wait(&self, root: &Path, deadline: Instant) -> bool;
}
