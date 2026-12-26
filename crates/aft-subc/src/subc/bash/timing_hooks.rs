use super::*;

// These gates belong to one call, not the process: parallel tests cannot move
// another startup's clock or release its deadline.
#[derive(Default)]
pub(in crate::subc) struct BashTestDeadline {
    pub(in crate::subc) armed: tokio::sync::Notify,
    pub(in crate::subc) fire: tokio::sync::Notify,
}

impl BashTestDeadline {
    pub(super) async fn wait(&self) {
        self.armed.notify_one();
        self.fire.notified().await;
    }
}

pub(in crate::subc) struct BashTimingForTest {
    pub(super) commit_time: Instant,
    pub(super) capture_wait: Option<Duration>,
    pub(in crate::subc) capture_registered: tokio::sync::Notify,
    pub(super) startup: BashTestDeadline,
    pub(super) inline_settle: BashTestDeadline,
    pub(in crate::subc) reply: BashTestDeadline,
    pub(super) reply_uses_clock: bool,
    #[cfg(test)]
    pub(in crate::subc) deadline_detached: tokio::sync::Notify,
    #[cfg(any(test, unix))]
    pub(super) committed: tokio::sync::Notify,
    #[cfg(any(test, unix))]
    pub(super) task_id: std::sync::Mutex<Option<String>>,
    #[cfg(test)]
    pub(super) admission: (std::sync::Mutex<bool>, std::sync::Condvar),
    #[cfg(any(test, unix))]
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

pub(in crate::subc) fn with_bash_timing_for_test<T>(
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
    pub(in crate::subc) fn new(commit_time: Instant) -> Arc<Self> {
        Arc::new(Self {
            commit_time,
            capture_wait: None,
            capture_registered: tokio::sync::Notify::new(),
            startup: BashTestDeadline::default(),
            inline_settle: BashTestDeadline::default(),
            reply: BashTestDeadline::default(),
            reply_uses_clock: false,
            #[cfg(test)]
            deadline_detached: tokio::sync::Notify::new(),
            #[cfg(any(test, unix))]
            committed: tokio::sync::Notify::new(),
            #[cfg(any(test, unix))]
            task_id: Default::default(),
            #[cfg(test)]
            admission: Default::default(),
            #[cfg(any(test, unix))]
            result: Default::default(),
            #[cfg(test)]
            dispatch: None,
            #[cfg(test)]
            checkpoint: tokio::sync::Notify::new(),
            #[cfg(test)]
            finished: tokio::sync::Notify::new(),
        })
    }

    pub(super) fn release(gate: &(std::sync::Mutex<bool>, std::sync::Condvar)) {
        *gate.0.lock().unwrap() = true;
        gate.1.notify_all();
    }

    pub(super) fn wait(gate: &(std::sync::Mutex<bool>, std::sync::Condvar), label: &str) {
        let (open, _) = gate
            .1
            .wait_timeout_while(gate.0.lock().unwrap(), Duration::from_secs(30), |open| {
                !*open
            })
            .unwrap();
        assert!(*open, "{label} gate was not released");
    }
}
