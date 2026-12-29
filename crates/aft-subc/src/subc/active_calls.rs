//! The active tool-call registry and cancellation on route or module exit.

use super::*;

pub(super) struct ToolCallCompletion {
    pub(super) text: String,
    pub(super) repeat_text: Option<String>,
    pub(super) phase_trace: PhaseTrace,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RouteDetachPolicy {
    RetainForReplay,
    CancelOnDetach,
    ReplyCustody,
    /// The question's own task settles the refusal when the route ends.
    PersonalPending,
    /// The host approved this file call; a vanished route cannot take back
    /// the decision, and the keyed result must still settle.
    PersonalApproved,
}

/// The version and flags of a route request, which the module echoes on the
/// terminal frame that answers it. Kept with each tracked request so the module
/// can still answer it when the request ends somewhere other than its own
/// response path (a client Cancel, or reclaiming the request's project root).
#[derive(Clone, Copy, Debug)]
pub struct RequestFrameMeta {
    pub ver: u8,
    pub flags: Flags,
    pub deadline: Option<queued_call::Deadline>,
}

#[derive(Clone)]
pub struct ActiveToolCall {
    pub root_id: ProjectRootId,
    pub stop_key: Option<cortexkit_role_tool_provider::stop_session::SessionKey>,
    pub cancellation: JobCancellation,
    pub detach_policy: RouteDetachPolicy,
    /// Tool name and submission time, reported by the drain census.
    pub tool: String,
    pub started_at: Instant,
    pub request: RequestFrameMeta,
    /// Set once the call's own response task has claimed the right to answer
    /// it. The entry stays in the map until that response has been handed to
    /// the writer, so the drain census keeps counting the call until then;
    /// a Cancel that arrives in between leaves the answer to that task.
    pub answering: bool,
}

pub type ActiveToolCalls = Arc<StdMutex<HashMap<(RouteChannel, u64), ActiveToolCall>>>;

#[derive(Clone, Debug)]
pub struct PersistentCancelSignal {
    pub(super) inner: Arc<PersistentCancelInner>,
}

#[derive(Debug)]
pub(super) struct PersistentCancelInner {
    pub(super) cancelled: AtomicBool,
    pub(super) notify: Notify,
}

impl PersistentCancelSignal {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(PersistentCancelInner {
                cancelled: AtomicBool::new(false),
                notify: Notify::new(),
            }),
        }
    }

    pub fn cancel(&self) {
        self.cancel_once();
    }

    pub(super) fn is_cancelled(&self) -> bool {
        self.inner.cancelled.load(Ordering::SeqCst)
    }

    pub(super) async fn cancelled(&self) {
        // `enable()` REGISTERS this waiter before we read the flag, closing the
        // lost-wakeup window: `notify_waiters()` only wakes already-registered
        // waiters and stores no permit, so without enable() a `cancel()` firing
        // between the flag read and `.await` would be missed and the future
        // would park forever (cancel() fires only once). With enable(), a cancel
        // racing the flag read still wakes the registered waiter. The loop is a
        // belt-and-suspenders re-check on spurious wakeups.
        loop {
            let notified = self.inner.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.is_cancelled() {
                return;
            }
            notified.await;
        }
    }
}

pub(super) fn submit_active_tool_call(
    executor: &Executor,
    active: &ActiveToolCalls,
    route: RouteChannel,
    corr: u64,
    stop_key: Option<cortexkit_role_tool_provider::stop_session::SessionKey>,
    root_id: ProjectRootId,
    lane: Lane,
    request_id: String,
    detach_policy: RouteDetachPolicy,
    tool: &str,
    request: RequestFrameMeta,
    job: crate::context::ExecutorJob,
) -> oneshot::Receiver<Response> {
    let job = queued_call::guard(request.deadline, tool, request_id.clone(), job);
    let job = push::routed_progress_job(route, corr, &request_id, job);
    let cancellation = JobCancellation::new();
    let mut calls = active
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    calls.insert(
        (route, corr),
        ActiveToolCall {
            root_id: root_id.clone(),
            stop_key,
            cancellation: cancellation.clone(),
            detach_policy,
            tool: tool.to_string(),
            started_at: Instant::now(),
            request,
            answering: false,
        },
    );
    executor.submit_tool_call_with_cancellation_async(
        root_id,
        lane,
        request_id,
        tool,
        job,
        cancellation,
    )
}

/// Run a tracked call's job again (after a consent answer) as that call's
/// active job, so a Cancel or teardown that targets the call cancels this run.
/// When the call stopped being tracked in the meantime (it was cancelled), the
/// new job is cancelled at once.
#[allow(clippy::too_many_arguments)]
pub(super) fn resubmit_active_tool_call(
    executor: &Executor,
    active: &ActiveToolCalls,
    route: RouteChannel,
    corr: u64,
    root_id: ProjectRootId,
    lane: Lane,
    request_id: String,
    tool: &str,
    job: crate::context::ExecutorJob,
) -> oneshot::Receiver<Response> {
    let mut calls = active
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(call) = calls.get_mut(&(route, corr)).filter(|call| !call.answering) else {
        let (tx, rx) = oneshot::channel();
        let _ = tx.send(Response::error(
            request_id,
            "route_released",
            "call ended before resubmission",
        ));
        return rx;
    };
    let job = queued_call::guard(call.request.deadline, tool, request_id.clone(), job);
    let job = push::routed_progress_job(route, corr, &request_id, job);
    let (rx, cancellation) =
        executor.submit_tool_call_cancellable_async(root_id.clone(), lane, request_id, tool, job);
    call.cancellation = cancellation;
    call.root_id = root_id;
    rx
}

/// Claims the right to answer a tracked call from its response task. Returns
/// false when the call is no longer tracked (a Cancel or route teardown already
/// ended it) or another path already claimed it. The entry stays in the map
/// until [`finish_active_tool_call`] runs after the response frame is queued.
pub(super) fn claim_active_tool_call(
    active: &ActiveToolCalls,
    route: RouteChannel,
    corr: u64,
) -> bool {
    let mut calls = active
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    match calls.get_mut(&(route, corr)) {
        Some(call) if !call.answering => {
            call.answering = true;
            true
        }
        _ => false,
    }
}

pub(super) fn finish_active_tool_call(
    active: &ActiveToolCalls,
    route: RouteChannel,
    corr: u64,
) -> bool {
    active
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(&(route, corr))
        .is_some()
}

pub fn active_tool_call_is_registered(
    active: &ActiveToolCalls,
    route: RouteChannel,
    corr: u64,
) -> bool {
    active
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .contains_key(&(route, corr))
}

/// Stops tracking every call on a route whose project root is being reclaimed,
/// cancels their jobs, and returns the corr and frame metadata of each call
/// whose terminal frame the caller now owes. Calls whose response task already
/// claimed them are dropped from tracking but answered by that task.
pub(super) fn abandon_route_tool_calls_for_reclaim(
    active: &ActiveToolCalls,
    executor: &Executor,
    route: RouteChannel,
) -> Vec<(u64, RequestFrameMeta)> {
    let removed = {
        let mut calls = active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let keys = calls
            .keys()
            .filter(|(call_route, _)| *call_route == route)
            .copied()
            .collect::<Vec<_>>();
        keys.into_iter()
            .filter_map(|key| calls.remove(&key).map(|call| (key.1, call)))
            .collect::<Vec<_>>()
    };
    let mut owed = Vec::new();
    for (corr, call) in removed {
        let outcome = executor.cancel_job(&call.root_id, &call.cancellation);
        log::debug!(
            "subc attach: cancelled active tool call route={route} corr={corr} reason=root reclaim outcome={outcome:?}"
        );
        if !call.answering {
            owed.push((corr, call.request));
        }
    }
    owed
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RouteWorkDisposition {
    RetainForReplay,
    RetainStartedForReplay,
    Abandon,
}

pub(super) fn apply_route_work_disposition(
    active: &ActiveToolCalls,
    executor: &Executor,
    route: RouteChannel,
    disposition: RouteWorkDisposition,
    reason: &str,
) -> usize {
    if disposition != RouteWorkDisposition::Abandon {
        let route_calls = active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter(|((call_route, _), _)| *call_route == route)
            .map(|(key, call)| (*key, call.clone()))
            .collect::<Vec<_>>();
        let mut retained = 0usize;
        let mut cancelled_before_execution = 0usize;
        let mut cancelled_terminal = 0usize;

        for (key, call) in route_calls {
            let remove = match (call.detach_policy, disposition) {
                (
                    RouteDetachPolicy::ReplyCustody
                    | RouteDetachPolicy::PersonalPending
                    | RouteDetachPolicy::PersonalApproved,
                    _,
                ) => {
                    retained += 1;
                    false
                }
                (RouteDetachPolicy::RetainForReplay, RouteWorkDisposition::RetainForReplay) => {
                    retained += 1;
                    false
                }
                (
                    RouteDetachPolicy::RetainForReplay,
                    RouteWorkDisposition::RetainStartedForReplay,
                ) => {
                    match executor.cancel_job_before_execution(&call.root_id, &call.cancellation) {
                        PreExecutionCancelOutcome::AlreadyStarted => {
                            retained += 1;
                            false
                        }
                        PreExecutionCancelOutcome::QueuedRemoved
                        | PreExecutionCancelOutcome::DispatchedCancelled => {
                            cancelled_before_execution += 1;
                            true
                        }
                    }
                }
                (RouteDetachPolicy::CancelOnDetach, _) => {
                    executor.cancel_job(&call.root_id, &call.cancellation);
                    cancelled_terminal += 1;
                    true
                }
                (_, RouteWorkDisposition::Abandon) => unreachable!("handled below"),
            };
            if remove {
                active
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(&key);
            }
        }
        log::debug!(
            "subc attach: retained {retained} replayable tool call(s), cancelled {cancelled_before_execution} replayable call(s) before execution, and cancelled {cancelled_terminal} teardown-terminal call(s) route={route} reason={reason}"
        );
        return retained;
    }

    let cancelled = {
        let mut calls = active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut cancelled = Vec::new();
        calls.retain(|(call_route, _), call| {
            if *call_route == route {
                cancelled.push(call.clone());
                false
            } else {
                true
            }
        });
        cancelled
    };
    for call in &cancelled {
        let outcome = executor.cancel_job(&call.root_id, &call.cancellation);
        log::debug!(
            "subc attach: cancelled active tool call route={route} reason={reason} outcome={outcome:?}"
        );
    }
    cancelled.len()
}

pub fn cancel_all_active_tool_calls(
    active: &ActiveToolCalls,
    executor: &Executor,
    reason: &str,
) -> usize {
    let cancelled = {
        let mut calls = active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut cancelled = Vec::new();
        calls.retain(|_, call| {
            if matches!(
                call.detach_policy,
                RouteDetachPolicy::PersonalPending | RouteDetachPolicy::PersonalApproved
            ) {
                return true;
            }
            cancelled.push(call.clone());
            false
        });
        cancelled
    };
    for call in &cancelled {
        let outcome = executor.cancel_job(&call.root_id, &call.cancellation);
        log::debug!("subc attach: cancelled active tool call reason={reason} outcome={outcome:?}");
    }
    cancelled.len()
}

pub(super) async fn await_executor_response(
    rx: oneshot::Receiver<Response>,
    request_id: String,
) -> Response {
    rx.await
        .unwrap_or_else(|_| Response::error(request_id, "internal_error", "executor dropped"))
}
