//! Looking whether a watched project folder still exists, for the watcher
//! threads of a daemon.
//!
//! Every thread used to wake up for this on a timer of its own. The daemon
//! looks at all its project folders anyway, so its threads sleep until an
//! event arrives or the daemon finds their folder missing.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

use super::RawInboxWaker;

struct Watched {
    root: PathBuf,
    requested: Arc<AtomicBool>,
    waker: RawInboxWaker,
}

/// The running filter threads without a timer, by the address of their
/// request flag.
fn watched() -> MutexGuard<'static, HashMap<usize, Watched>> {
    static WATCHED: OnceLock<Mutex<HashMap<usize, Watched>>> = OnceLock::new();
    WATCHED
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

/// Removes the thread when it ends. It holds the flag, so the flag's address
/// cannot be reused meanwhile.
pub(super) struct Registration(Arc<AtomicBool>);

impl Drop for Registration {
    fn drop(&mut self) {
        watched().remove(&(Arc::as_ptr(&self.0) as usize));
    }
}

pub(super) fn register(
    root: PathBuf,
    requested: Arc<AtomicBool>,
    waker: RawInboxWaker,
) -> Registration {
    watched().insert(
        Arc::as_ptr(&requested) as usize,
        Watched {
            root,
            requested: Arc::clone(&requested),
            waker,
        },
    );
    Registration(requested)
}

/// Wakes each watcher thread whose project folder is missing; it looks for
/// itself and stops. `present` says what the caller found out about a folder
/// already, and `None` for one it did not look at. Waits for the file system,
/// so it must not run on the daemon's frame loop.
#[doc(hidden)]
pub fn wake_watchers_of_missing_roots(present: impl Fn(&Path) -> Option<bool>) {
    let roots = watched()
        .values()
        .map(|watched| {
            (
                watched.root.clone(),
                Arc::clone(&watched.requested),
                watched.waker.clone(),
            )
        })
        .collect::<Vec<_>>();
    for (root, requested, waker) in roots {
        if !present(&root).unwrap_or_else(|| root.exists()) {
            requested.store(true, Ordering::Release);
            waker.wake();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::*;
    use super::wake_watchers_of_missing_roots;
    use std::thread::JoinHandle;

    const LONG: Duration = Duration::from_secs(60);

    struct Running {
        root: tempfile::TempDir,
        wakeups: Arc<AtomicU64>,
        dispatched: Receiver<WatcherDispatchEvent>,
        // Keeps the native channel open.
        _raw: RawEventSender,
        thread: JoinHandle<()>,
    }

    fn run() -> Running {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().canonicalize().unwrap();
        let (dispatch, dispatched) = watcher_dispatch_channel();
        let (raw, raw_rx) = raw_event_channel();
        let mut filter = WatcherFilterThread::new(
            WatcherFilterConfig::new(path.clone(), None).with_root_checked_by_daemon(true),
            Arc::default(),
            Arc::default(),
            dispatch,
            Arc::default(),
        );
        // The look every thread takes when it starts.
        assert!(!filter.stop_for_deleted_root(false));
        let wakeups = Arc::clone(&filter.idle_wakeups_for_test);
        let checks = super::register(
            path,
            Arc::clone(&filter.root_check_requested),
            raw_rx.waker(),
        );
        let thread = thread::spawn(move || {
            let _checks = checks;
            filter.run(raw_rx);
        });
        Running {
            root,
            wakeups,
            dispatched,
            _raw: raw,
            thread,
        }
    }

    #[test]
    fn a_thread_checked_by_the_daemon_sleeps_until_its_root_is_missing() {
        let (kept, deleted) = (run(), run());
        let deleted_root = deleted.root.path().canonicalize().unwrap();
        std::fs::remove_dir_all(&deleted_root).unwrap();
        // A caller that did not look at a folder has it looked at here.
        for known in [Some(true), None] {
            wake_watchers_of_missing_roots(|root| {
                if root == deleted_root {
                    known
                } else {
                    Some(true)
                }
            });
            if known.is_some() {
                assert!(deleted.dispatched.is_empty());
                assert_eq!(deleted.wakeups.load(Ordering::Relaxed), 0);
            }
        }
        assert_eq!(
            deleted.dispatched.recv_timeout(LONG).unwrap(),
            WatcherDispatchEvent::RootDeleted
        );
        deleted.thread.join().unwrap();
        assert!(kept.dispatched.is_empty());
        assert_eq!(
            kept.wakeups.load(Ordering::Relaxed),
            0,
            "nothing woke the thread of the folder that is still there"
        );

        // A wrong word from the caller does not end the thread.
        let kept_root = kept.root.path().canonicalize().unwrap();
        wake_watchers_of_missing_roots(|root| Some(root != kept_root));
        let deadline = Instant::now() + LONG;
        while kept.wakeups.load(Ordering::Relaxed) == 0 {
            assert!(Instant::now() < deadline, "the thread was not woken");
            thread::sleep(Duration::from_millis(1));
        }
        assert!(kept.dispatched.is_empty());
        assert!(!kept.thread.is_finished());
    }

    #[test]
    fn only_a_thread_without_the_daemon_has_a_timer() {
        let root = tempfile::tempdir().unwrap();
        for by_daemon in [false, true] {
            let mut filter = WatcherFilterThread::new(
                WatcherFilterConfig::new(root.path().to_path_buf(), None)
                    .with_root_checked_by_daemon(by_daemon),
                Arc::default(),
                Arc::default(),
                watcher_dispatch_channel().0,
                Arc::default(),
            );
            assert!(!filter.stop_for_deleted_root(false));
            let timer = filter.next_recv_timeout() <= ROOT_DELETED_CHECK_INTERVAL;
            assert_eq!(timer, !by_daemon);
        }
    }
}
