//! In-band views delivery acknowledgments, distinct from command-report flushes.
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

pub(crate) use crate::watcher_markers::is_cookie_path;

use super::counters::WatcherCounters;

/// Where a cookie for `root`'s watcher goes: Git's folder when the backend
/// confirmed that it watches it, so that nothing appears among the project's
/// files, and the root otherwise.
pub(crate) fn folder(counters: &WatcherCounters, root: &Path) -> PathBuf {
    counters
        .bash_flush
        .marker_directory()
        .unwrap_or_else(|| root.to_path_buf())
}

/// A path for a new cookie of `root`'s watcher. The filter removes the folder
/// once it reports it as `WatcherDispatchEvent::CookieObserved`, after every
/// change the operating system reported before it.
pub(crate) fn new_path(counters: &WatcherCounters, root: &Path) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    folder(counters, root).join(format!(
        ".aft-cookie-{}-bind-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ))
}
