//! What a root's watcher has heard, so that a reader can tell when its
//! events alone prove an index current.
//!
//! The watcher filter notes here what it is about to report, on its own
//! thread, before it goes on to the next event. A reader therefore needs not
//! wait for the watcher drain, which runs only when the daemon has a worker
//! free for it.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

/// Paths kept one by one before a whole comparison is asked for instead.
const HEARD_LIMIT: usize = 1024;

/// Told, on the filter's thread, that a cookie arrived, with the count of
/// [`WatcherCounters::reporting_breaks`](super::counters::WatcherCounters::reporting_breaks)
/// at that moment.
type CookieWaiter = Box<dyn FnOnce(Option<u64>) + Send>;

#[derive(Default)]
pub(crate) struct Reporting {
    /// Counts the moments after which only a whole comparison with the disk
    /// finds every change: a watcher started, events were lost, the ignore
    /// rules or the watched folders changed, or too many paths were heard.
    breaks: AtomicU64,
    /// Some folder of the root is not watched.
    incomplete: AtomicBool,
    /// The changed paths heard since a reader last took them.
    heard: Mutex<BTreeSet<PathBuf>>,
    /// The same paths for a reader that watches what arrives for a while.
    /// Outer `None`: nobody does. Inner `None`: there were too many.
    collected: Mutex<Option<Option<BTreeSet<PathBuf>>>>,
    cookies: Mutex<BTreeMap<PathBuf, CookieWaiter>>,
}

impl std::fmt::Debug for Reporting {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Reporting")
            .field("breaks", &self.breaks)
            .field("incomplete", &self.incomplete)
            .finish_non_exhaustive()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl super::counters::WatcherCounters {
    /// Changes whenever events alone stopped proving an index current. Two
    /// equal readings with a whole comparison after the first mean that
    /// [`Self::take_heard`] holds every change the watcher heard of since.
    /// `None` while some folder is not watched.
    #[doc(hidden)]
    #[must_use]
    pub fn reporting_breaks(&self) -> Option<u64> {
        (!self.reporting.incomplete.load(Ordering::Acquire))
            .then(|| self.reporting.breaks.load(Ordering::Acquire))
    }

    /// The generation of the ignore rules by which the backend chose the
    /// folders it watches.
    #[doc(hidden)]
    #[must_use]
    pub fn watched_rules(&self) -> u64 {
        self.backend_exclusions().matcher_generation
    }

    pub(crate) fn note_reporting_break(&self) {
        self.reporting.breaks.fetch_add(1, Ordering::AcqRel);
    }

    #[cfg(any(target_os = "linux", test))]
    pub(crate) fn set_reporting_incomplete(&self, incomplete: bool) {
        self.reporting
            .incomplete
            .store(incomplete, Ordering::Release);
    }

    pub(crate) fn note_heard(&self, paths: &[PathBuf]) {
        if let Some(collected) = lock(&self.reporting.collected).as_mut() {
            if let Some(held) = collected {
                held.extend(paths.iter().cloned());
                if held.len() > HEARD_LIMIT {
                    *collected = None;
                }
            }
        }
        let mut heard = lock(&self.reporting.heard);
        heard.extend(paths.iter().cloned());
        if heard.len() > HEARD_LIMIT {
            heard.clear();
            // Under the lock, so that whoever takes the shortened set after
            // this finds the break too.
            self.note_reporting_break();
        }
    }

    /// Hands over the paths heard since the last call. A caller that cannot
    /// check them must compare every file, because nobody is told of them
    /// again.
    pub(crate) fn take_heard(&self) -> BTreeSet<PathBuf> {
        std::mem::take(&mut lock(&self.reporting.heard))
    }

    /// Starts collecting the paths heard from now on, whoever takes them
    /// meanwhile.
    pub(crate) fn start_collecting(&self) {
        *lock(&self.reporting.collected) = Some(Some(BTreeSet::new()));
    }

    /// Ends what [`Self::start_collecting`] started. `None` when there were
    /// too many paths to keep.
    pub(crate) fn stop_collecting(&self) -> Option<BTreeSet<PathBuf>> {
        lock(&self.reporting.collected).take().flatten()
    }

    /// Has `waiter` called when the watcher reports the cookie file at
    /// `path`. Every change the system reported before it is noted by then.
    pub(crate) fn expect_cookie(&self, path: PathBuf, waiter: CookieWaiter) {
        lock(&self.reporting.cookies).insert(path, waiter);
    }

    pub(crate) fn forget_cookie(&self, path: &Path) {
        // The waiter is dropped after the lock is let go.
        let waiter = lock(&self.reporting.cookies).remove(path);
        drop(waiter);
    }

    /// Tells whoever waits for the cookie at `path`. Returns whether anyone
    /// did.
    pub(crate) fn cookie_arrived(&self, path: &Path) -> bool {
        let waiter = lock(&self.reporting.cookies).remove(path);
        let expected = waiter.is_some();
        if let Some(waiter) = waiter {
            waiter(self.reporting_breaks());
        }
        expected
    }
}
