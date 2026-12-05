use super::*;

// These gates belong to one call, not the process: parallel tests cannot move
// another startup's clock or release its deadline.
#[derive(Default)]
pub(super) struct BashTestDeadline {
    pub(super) armed: tokio::sync::Notify,
    pub(super) fire: tokio::sync::Notify,
}

impl BashTestDeadline {
    pub(super) async fn wait(&self) {
        self.armed.notify_one();
        self.fire.notified().await;
    }
}

pub(super) struct BashTimingForTest {
    pub(super) commit_time: Instant,
    pub(super) capture_wait: Option<Duration>,
    pub(super) capture_registered: tokio::sync::Notify,
    pub(super) startup: BashTestDeadline,
    pub(super) inline_settle: BashTestDeadline,
    pub(super) reply: BashTestDeadline,
    pub(super) reply_uses_clock: bool,
    #[cfg(test)]
    pub(super) committed: tokio::sync::Notify,
    #[cfg(test)]
    pub(super) task_id: std::sync::Mutex<Option<String>>,
    #[cfg(test)]
    pub(super) admission: (std::sync::Mutex<bool>, std::sync::Condvar),
    #[cfg(test)]
    pub(super) result: (std::sync::Mutex<bool>, std::sync::Condvar),
    #[cfg(test)]
    pub(super) dispatch: Option<DispatchFn>,
    #[cfg(test)]
    pub(super) checkpoint: tokio::sync::Notify,
    #[cfg(test)]
    pub(super) finished: tokio::sync::Notify,
}

thread_local! {
    pub(super) static BASH_TIMING_FOR_TEST: std::cell::RefCell<Option<Arc<BashTimingForTest>>> = const { std::cell::RefCell::new(None) };
}

pub(super) fn with_bash_timing_for_test<T>(
    timing: Option<Arc<BashTimingForTest>>,
    run: impl FnOnce() -> T,
) -> T {
    struct Restore(Option<Arc<BashTimingForTest>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            BASH_TIMING_FOR_TEST.with(|slot| *slot.borrow_mut() = self.0.take());
        }
    }
    let commit_time = timing.as_ref().map(|timing| timing.commit_time);
    let _restore = Restore(BASH_TIMING_FOR_TEST.with(|slot| slot.replace(timing)));
    match commit_time {
        Some(now) => {
            aft_engine::test_bridge::bash_remote::with_spawn_commit_time_for_test(now, run)
        }
        None => run(),
    }
}

impl BashTimingForTest {
    pub(super) fn new(commit_time: Instant) -> Arc<Self> {
        Arc::new(Self {
            commit_time,
            capture_wait: None,
            capture_registered: tokio::sync::Notify::new(),
            startup: BashTestDeadline::default(),
            inline_settle: BashTestDeadline::default(),
            reply: BashTestDeadline::default(),
            reply_uses_clock: false,
            #[cfg(test)]
            committed: tokio::sync::Notify::new(),
            #[cfg(test)]
            task_id: Default::default(),
            #[cfg(test)]
            admission: Default::default(),
            #[cfg(test)]
            result: Default::default(),
            #[cfg(test)]
            dispatch: None,
            #[cfg(test)]
            checkpoint: tokio::sync::Notify::new(),
            #[cfg(test)]
            finished: tokio::sync::Notify::new(),
        })
    }
}
