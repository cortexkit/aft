//! Translate work milestones into the opt-in, invisible call keepalive PUSH.
use super::*;
use crate::tool_progress::Progress;

pub(super) fn channel(
    tx: &WriterSender,
    metrics: &Arc<DispatchPathMetrics>,
    active: &ActiveToolCalls,
    frame: &Frame,
    enabled: bool,
) -> Option<Progress> {
    if !enabled {
        return None;
    }
    let tx = tx.clone();
    let metrics = metrics.clone();
    let active = Arc::downgrade(active);
    let route = route_key(frame.header.channel, frame.header.epoch);
    let corr = frame.header.corr;
    let flags = frame.header.flags;
    let send = move |key| {
        let Some(active) = active.upgrade() else {
            return false;
        };
        let Ok(calls) = active.try_lock() else {
            return false;
        };
        let active_call = calls
            .get(&(route, corr))
            .is_some_and(|call| !call.answering && call.cancellation.has_progress_channel(key));
        // Queue under the same lock as terminal claiming, so a milestone can
        // never enqueue a PUSH after the call's terminal frame.
        let Ok(frame) = Frame::build(
            FrameType::Push,
            flags,
            route.channel,
            route.epoch,
            corr,
            cortexkit_role_tool_provider::keepalive_body().to_vec(),
        ) else {
            return false;
        };
        let send = || {
            matches!(
                wire::try_enqueue_writer_frame(&tx, &metrics, frame),
                wire::WriterEnqueueOutcome::Enqueued
            )
        };
        if active_call {
            send()
        } else {
            drop(calls);
            metrics
                .held_bash_calls
                .try_keepalive(route, corr, key, send)
        }
    };
    #[cfg(any(test, feature = "test-hooks"))]
    if let Some(clock) = CLOCKS.lock().unwrap().get(&corr).cloned() {
        let origin = Instant::now();
        return Some(Progress::with_clock(
            move || origin + Duration::from_millis(clock.load(Ordering::SeqCst)),
            send,
        ));
    }
    Some(Progress::new(send))
}

#[cfg(test)]
#[path = "keepalive_tests.rs"]
mod tests;

#[cfg(any(test, feature = "test-hooks"))]
static CLOCKS: LazyLock<StdMutex<HashMap<u64, Arc<AtomicU64>>>> = LazyLock::new(Default::default);
#[cfg(any(test, all(feature = "test-hooks", unix)))]
static NEXT: AtomicU64 = AtomicU64::new(800_000);

#[cfg(all(any(test, feature = "test-hooks"), unix))]
pub struct TestClock {
    pub corr: u64,
    pub now: Arc<AtomicU64>,
}

#[cfg(all(any(test, feature = "test-hooks"), unix))]
impl TestClock {
    pub fn new() -> Self {
        let corr = NEXT.fetch_add(1, Ordering::SeqCst);
        let now = Arc::new(AtomicU64::new(0));
        CLOCKS.lock().unwrap().insert(corr, now.clone());
        Self { corr, now }
    }
}

#[cfg(all(any(test, feature = "test-hooks"), unix))]
impl Drop for TestClock {
    fn drop(&mut self) {
        CLOCKS.lock().unwrap().remove(&self.corr);
    }
}

pub(super) fn job(
    progress: Option<Progress>,
    job: crate::context::ExecutorJob,
) -> crate::context::ExecutorJob {
    Box::new(move |ctx| {
        if let (Some(progress), Some(token)) =
            (progress, crate::executor::current_job_cancellation())
        {
            token.set_progress(progress);
        }
        job(ctx)
    })
}
