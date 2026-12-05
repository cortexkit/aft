use super::*;

// These gates belong to one call, not the process: parallel tests cannot move
// another startup's clock or release its deadline.
#[derive(Default)]
pub struct BashTestDeadline {
    pub armed: tokio::sync::Notify,
    pub fire: tokio::sync::Notify,
}

impl BashTestDeadline {
    pub async fn wait(&self) {
        self.armed.notify_one();
        self.fire.notified().await;
    }
}

pub struct BashTimingForTest {
    pub commit_time: Instant,
    pub capture_wait: Option<Duration>,
    pub capture_registered: tokio::sync::Notify,
    pub startup: BashTestDeadline,
    pub inline_settle: BashTestDeadline,
    pub reply: BashTestDeadline,
    pub reply_uses_clock: bool,
    #[cfg(any(test, feature = "test-hooks"))]
    pub committed: tokio::sync::Notify,
    #[cfg(any(test, feature = "test-hooks"))]
    pub task_id: std::sync::Mutex<Option<String>>,
    #[cfg(any(test, feature = "test-hooks"))]
    pub admission: (std::sync::Mutex<bool>, std::sync::Condvar),
    #[cfg(any(test, feature = "test-hooks"))]
    pub result: (std::sync::Mutex<bool>, std::sync::Condvar),
    #[cfg(any(test, feature = "test-hooks"))]
    pub dispatch: Option<DispatchFn>,
    #[cfg(any(test, feature = "test-hooks"))]
    pub checkpoint: tokio::sync::Notify,
    #[cfg(any(test, feature = "test-hooks"))]
    pub finished: tokio::sync::Notify,
}

thread_local! {
    pub static BASH_TIMING_FOR_TEST: std::cell::RefCell<Option<Arc<BashTimingForTest>>> = const { std::cell::RefCell::new(None) };
}

pub fn with_bash_timing_for_test<T>(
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
    #[cfg(feature = "test-hooks")]
    pub fn new(commit_time: Instant) -> Arc<Self> {
        Arc::new(Self {
            commit_time,
            capture_wait: None,
            capture_registered: tokio::sync::Notify::new(),
            startup: BashTestDeadline::default(),
            inline_settle: BashTestDeadline::default(),
            reply: BashTestDeadline::default(),
            reply_uses_clock: false,
            #[cfg(any(test, feature = "test-hooks"))]
            committed: tokio::sync::Notify::new(),
            #[cfg(any(test, feature = "test-hooks"))]
            task_id: Default::default(),
            #[cfg(any(test, feature = "test-hooks"))]
            admission: Default::default(),
            #[cfg(any(test, feature = "test-hooks"))]
            result: Default::default(),
            #[cfg(any(test, feature = "test-hooks"))]
            dispatch: None,
            #[cfg(any(test, feature = "test-hooks"))]
            checkpoint: tokio::sync::Notify::new(),
            #[cfg(any(test, feature = "test-hooks"))]
            finished: tokio::sync::Notify::new(),
        })
    }
}
