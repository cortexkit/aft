//! Foreground binds, daemon retries and standing roots share two Git walkers.

use super::{root_commit_probe_cancelled, RootCommitProbe};
use parking_lot::{Condvar, Mutex};
use std::time::{Duration, Instant};

static ACTIVE: Mutex<usize> = Mutex::new(0);
static AVAILABLE: Condvar = Condvar::new();

pub(super) struct Permit;

impl Drop for Permit {
    fn drop(&mut self) {
        *ACTIVE.lock() -= 1;
        AVAILABLE.notify_one();
    }
}

pub(super) fn acquire(deadline: Option<Instant>) -> Result<Permit, RootCommitProbe> {
    // Releasing a slot wakes a waiter immediately. Cancellation doesn't signal
    // this condvar, so check it at the same cadence as Git child supervision.
    const POLL: Duration = Duration::from_millis(20);
    loop {
        // The cancellation checkpoint can itself do filesystem work.
        if root_commit_probe_cancelled() {
            return Err(RootCommitProbe::Transient("Git probe cancelled".into()));
        }
        let mut active = ACTIVE.lock();
        let wait = deadline.map_or(POLL, |end| {
            end.saturating_duration_since(Instant::now()).min(POLL)
        });
        if wait.is_zero() {
            return Err(RootCommitProbe::TimedOut);
        }
        if *active < 2 {
            *active += 1;
            return Ok(Permit);
        }
        AVAILABLE.wait_for(&mut active, wait);
        drop(active);
        #[cfg(test)]
        if let Some(on_wait) = ON_WAIT.take() {
            on_wait();
        }
    }
}

#[cfg(test)]
thread_local! {
    static ON_WAIT: std::cell::Cell<Option<Box<dyn FnOnce()>>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
mod tests {
    use super::super::{bind_git, git_root_commit_once_real, ArtifactCacheKeyTimings};
    use super::*;

    fn slot() -> Permit {
        acquire(Some(Instant::now() + Duration::from_secs(30)))
            .ok()
            .expect("two history walks must fit")
    }

    #[test]
    fn third_walk_observes_deadline_and_cancellation_without_starting_git() {
        let _env = crate::test_env::hermetic_git_env_guard();
        let (_first, _second) = (slot(), slot());
        let end = Instant::now() + Duration::from_millis(20);
        assert!(matches!(acquire(Some(end)), Err(RootCommitProbe::TimedOut)));

        // Another thread shares both slots. Cancel only after it actually waits.
        std::thread::spawn(|| {
            let token = crate::executor::JobCancellation::new();
            let _guard = crate::executor::install_job_cancellation(token.clone());
            ON_WAIT.set(Some(Box::new(move || token.request_cancel())));
            let dir = tempfile::tempdir().unwrap();
            let mut timings = ArtifactCacheKeyTimings::default();
            let result =
                bind_git::foreground(|| git_root_commit_once_real(dir.path(), &mut timings));
            assert!(root_commit_probe_cancelled());
            assert!(matches!(result, RootCommitProbe::Transient(_)));
            assert_eq!((timings.root_walks, timings.git_spawns), (0, 0));
        })
        .join()
        .unwrap();
    }

    #[test]
    fn queued_worktree_rechecks_published_history_and_warm_hits_skip_the_queue() {
        let _env = crate::test_env::hermetic_git_env_guard();
        let dir = tempfile::tempdir().unwrap();
        let repo = crate::git_probe::init_repo_with_nested_worktree_for_test(dir.path(), "history");
        let root = repo.root;
        let (_first, second) = (slot(), slot());
        // Publish from another worktree after the miss, before the waiter can
        // take the released permit. No sleeps or assumptions about Git speed.
        ON_WAIT.set(Some(Box::new(move || {
            drop(second);
            std::thread::spawn(move || {
                let mut timings = ArtifactCacheKeyTimings::default();
                let result = git_root_commit_once_real(&root, &mut timings);
                assert!(matches!(result, RootCommitProbe::Commit(_)));
                assert_eq!((timings.root_walks, timings.git_spawns), (1, 1));
            })
            .join()
            .unwrap();
        })));
        let verify_head_only = || {
            let mut timings = ArtifactCacheKeyTimings::default();
            let result =
                bind_git::foreground(|| git_root_commit_once_real(&repo.worktree, &mut timings));
            assert!(matches!(result, RootCommitProbe::Commit(_)));
            assert_eq!((timings.root_walks, timings.git_spawns), (0, 1));
        };
        verify_head_only();
        let _second = slot();
        verify_head_only();
    }
}
