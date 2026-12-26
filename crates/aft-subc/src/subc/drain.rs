//! `module.draining` support: the drain window, the registry of held bash
//! calls, and the census of every request the module still holds open.
//!
//! The daemon releases a request's in-flight credit only when the module sends a
//! terminal frame (StreamEnd, Response or Error) for that correlation id on the
//! route. A drain therefore quiesces only when every held request has answered.
//! The census names each kind of held request so a drain that runs to its
//! forced-teardown ceiling shows in the log exactly what held it open.
//!
//! Kinds of held request, and what `module.draining` does with each:
//!
//! - `bg_events`: a held background-event stream subscription. Ended with a
//!   StreamEnd at once; completions stay in the per-session registry.
//! - `bash:<phase>`: a foreground bash call from spawn to its terminal
//!   response (`spawning`, `foreground` wait window, `block` to completion,
//!   `wait` for `wait: true`). Detached into a background task, exactly as a
//!   user-message detach does: the caller gets the task id and the task keeps
//!   running. Never killed. Each call detaches itself on its next poll; one
//!   still held when the backstop comes due (see [`bash_drain_backstop_at`])
//!   is answered by the module loop directly, because that poll runs through
//!   the root's executor actor and can sit queued behind other work there. A
//!   client Cancel for a held bash call is answered the same way, at once.
//! - `permission_ask`: an untrusted bash call waiting on the host's
//!   elicitation answer. Answered at once with the retryable
//!   `module_reloading` error; the command never ran, so a retry is safe.
//! - `deferred:<tool>`: a deferred `inspect` or LSP navigation response still
//!   running off the executor (each may legitimately take up to two minutes).
//!   Answered at once with its own shutdown terminal, or a retryable
//!   `module_reloading` error when it has none. Both are read-only, so the
//!   caller retries on the restarted module.
//! - `tool:<name>`: an ordinary executor tool call. Left to finish: these
//!   complete well inside the drain deadline. A call stays counted until its
//!   response frame is in the writer queue, not merely until it has run.
//! - `route_bind`: a RouteBind awaiting its configure job. Left to finish; it
//!   is already bounded by the route-bind deadline.
//!
//! `control_requests` (the module's own channel-0 requests to the daemon) are
//! reported alongside but are not route-held requests.
//!
//! The census only sees requests the module still tracks. Every path that stops
//! tracking a request other than by answering it (a client Cancel, reclaiming a
//! deleted project root) must itself send the request's terminal frame, or the
//! daemon keeps counting a request this census no longer shows.

use std::collections::BTreeMap;
use std::sync::atomic::AtomicU8;

use super::*;

/// Upper bound on how long one `module.draining` notice keeps the module in
/// drain mode. The daemon's own drain ceiling is 30 s; the cap only guards
/// against a nonsensical deadline leaving drain behaviour switched on for good
/// if the daemon abandons the drain and keeps this module.
pub(super) const MODULE_DRAINING_WINDOW_CAP: Duration = Duration::from_secs(120);

/// Error code for requests answered early because the module is draining. The
/// daemon uses the same code for route opens refused while a module reloads,
/// and subc clients already treat it as retryable.
pub(super) const MODULE_DRAINING_ERROR_CODE: &str = "module_reloading";

pub(super) fn decode_notice(body: &[u8]) -> Option<(subc_protocol::RouteCloseReason, u64)> {
    match serde_json::from_slice::<ModuleControlCommand>(body) {
        Ok(ModuleControlCommand::Draining {
            reason,
            deadline_ms,
        }) => Some((reason, deadline_ms)),
        // This connection does not advertise live-upgrade support.
        Ok(ModuleControlCommand::Upgrading { .. }) => None,
        Err(error) => {
            log::debug!("subc attach: ignoring unrecognized channel-0 push: {error}");
            None
        }
    }
}

/// Converts the daemon's wall-clock drain deadline (Unix milliseconds) into a
/// local monotonic instant, capped by [`MODULE_DRAINING_WINDOW_CAP`]. A deadline
/// already in the past yields `now`, which leaves no drain window open.
pub(super) fn draining_window_end(deadline_ms: u64) -> Instant {
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0);
    let remaining = Duration::from_millis(deadline_ms.saturating_sub(now_ms));
    Instant::now() + remaining.min(MODULE_DRAINING_WINDOW_CAP)
}

/// The window opened by the daemon's `module.draining` notice, shared between
/// the module loop and the detached bash wait tasks.
#[derive(Clone, Default)]
pub struct ModuleDrainWindow {
    until: Arc<StdMutex<Option<Instant>>>,
    begun: Arc<tokio::sync::Notify>,
}

impl ModuleDrainWindow {
    pub(super) fn begin(&self, until: Instant) {
        *self.lock() = Some(until);
        self.begun.notify_waiters();
    }

    /// Ends when the window opens after this future was created.
    pub(super) fn begun(&self) -> tokio::sync::futures::Notified<'_> {
        self.begun.notified()
    }

    /// True while the drain window is open.
    pub(super) fn is_active(&self) -> bool {
        self.lock().is_some_and(|until| Instant::now() < until)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Option<Instant>> {
        self.until
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Where a foreground bash call currently is between its request and its
/// terminal response.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum BashHoldPhase {
    /// The spawn job has not reported back yet.
    Spawning,
    /// Plain foreground call inside its wait window; promoted at the deadline.
    Foreground,
    /// `block_to_completion` without `wait`: waits for the command to exit.
    Block,
    /// `wait: true`: waits for the command to exit or a detach signal.
    Wait,
}

impl BashHoldPhase {
    /// True for the phases that sit in the bash wait loop, which detaches the
    /// call into a background task on its own next poll once the drain window
    /// opens. A call in one of these phases will answer shortly after the
    /// release step without anything else acting on it. A call still spawning
    /// has not reached that loop yet, so it is not counted as detaching.
    fn detaches_on_drain(self) -> bool {
        matches!(self, Self::Foreground | Self::Block | Self::Wait)
    }

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Spawning => "bash:spawning",
            Self::Foreground => "bash:foreground",
            Self::Block => "bash:block",
            Self::Wait => "bash:wait",
        }
    }
}

/// Who sends a held bash call's terminal frame. Exactly one side may: the
/// call's own wait task, or the module loop answering for it.
const CLAIM_UNCLAIMED: u8 = 0;
const CLAIM_WAIT_TASK: u8 = 1;
const CLAIM_MODULE_LOOP: u8 = 2;
const CLAIM_DEADLINE: u8 = 3;

/// Decides, exactly once, who answers one held bash call.
///
/// The wait task normally answers its own call after polling the command on the
/// executor. The module loop answers instead when that answer cannot be relied
/// on to arrive in time: a drain whose deadline is near, or a client Cancel
/// (the caller is gone). Whichever side claims first owns the answer and the
/// task's wait registration; the other side must neither send a frame nor touch
/// that registration.
#[derive(Default)]
pub struct BashCallClaim {
    state: AtomicU8,
    cancel_requested: AtomicBool,
    changed: Notify,
}

impl BashCallClaim {
    /// Reserves the answer for deadline handoff. Queued polls must not finalize
    /// a second result after the handoff has observed and answered the call.
    pub(super) fn claim_for_deadline_handoff(&self) -> bool {
        self.state
            .compare_exchange(
                CLAIM_UNCLAIMED,
                CLAIM_DEADLINE,
                Ordering::SeqCst,
                Ordering::SeqCst,
            )
            .is_ok()
    }

    /// Reserves the caller's single terminal response for a ready executor result.
    /// The task-state and registry locks, storage writes and status formatting
    /// have already finished, so a blocked job cannot prevent the deadline reply.
    pub(super) fn try_claim_for_wait_task(&self) -> bool {
        self.state
            .compare_exchange(
                CLAIM_UNCLAIMED,
                CLAIM_WAIT_TASK,
                Ordering::SeqCst,
                Ordering::SeqCst,
            )
            .is_ok()
    }

    /// Claims the call for its wait task. True when the wait task owns the
    /// answer (it just claimed it, or had already); false when the module loop
    /// answered, in which case the wait task must stop without a frame.
    pub(super) fn claim_for_wait_task(&self) -> bool {
        match self.state.compare_exchange(
            CLAIM_UNCLAIMED,
            CLAIM_WAIT_TASK,
            Ordering::SeqCst,
            Ordering::SeqCst,
        ) {
            Ok(_) => true,
            Err(current) => current == CLAIM_WAIT_TASK,
        }
    }

    fn claim_for_module_loop(&self) -> bool {
        let claimed = self
            .state
            .compare_exchange(
                CLAIM_UNCLAIMED,
                CLAIM_MODULE_LOOP,
                Ordering::SeqCst,
                Ordering::SeqCst,
            )
            .is_ok();
        if claimed {
            self.changed.notify_waiters();
        }
        claimed
    }

    pub(super) fn claimed_by_module_loop(&self) -> bool {
        self.state.load(Ordering::SeqCst) == CLAIM_MODULE_LOOP
    }

    pub(super) fn answered_elsewhere(&self) -> bool {
        matches!(
            self.state.load(Ordering::SeqCst),
            CLAIM_MODULE_LOOP | CLAIM_DEADLINE
        )
    }

    pub(super) fn claimed_by_deadline(&self) -> bool {
        self.state.load(Ordering::SeqCst) == CLAIM_DEADLINE
    }

    fn request_cancel(&self) {
        self.cancel_requested.store(true, Ordering::SeqCst);
        self.changed.notify_waiters();
    }

    pub(super) fn cancel_requested(&self) -> bool {
        self.cancel_requested.load(Ordering::SeqCst)
    }

    /// Resolves on cancellation even before there is a task the module loop can detach.
    pub(super) async fn cancelled(&self) {
        self.wait_until(|| self.cancel_requested()).await;
    }

    /// Resolves after the module loop claimed the call. The wait task selects
    /// on this so it stops even while it is parked on an executor poll that
    /// may not run for a long time.
    pub(super) async fn module_loop_claimed(&self) {
        self.wait_until(|| self.claimed_by_module_loop()).await;
    }

    async fn wait_until(&self, ready: impl Fn() -> bool) {
        loop {
            // Create the notification future before checking state so a racing
            // notify_waiters call cannot be lost.
            let notified = self.changed.notified();
            if ready() {
                return;
            }
            notified.await;
        }
    }
}

/// What the module loop needs to answer a held bash call and hand its command
/// to the background without the executor: the call's own wait loop runs every
/// poll through the root's executor actor, and a busy or wedged actor would
/// otherwise keep the call open for as long as it stays busy.
#[derive(Clone)]
pub(super) struct BashDetachTarget {
    pub(super) run_scoped: bool,
    pub(super) task_id: String,
    pub(super) session_id: String,
    /// `wait: true`: the session's wait-mode registration is ended rather than
    /// only the foreground-task registration.
    pub(super) wait_mode: bool,
    /// The caller is a delegated worker; picks the wording of the detach text.
    pub(super) worker_session: bool,
    /// v1 without late_results cannot leave a shell action running after its reply.
    /// Drain and cancellation therefore kill the task instead of promoting it.
    pub(super) server_completion: bool,
    pub(super) late_results: bool,
    pub(super) registry: crate::bash_background::BgTaskRegistry,
    pub(super) reply_cache: crate::bash_background::registry::BashDrainReplyCache,
    pub(super) request_id: String,
    pub(super) ver: u8,
    pub(super) flags: Flags,
    pub(super) format_context: crate::subc_format::FormatContext,
}

/// Why the module loop answered a held bash call itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum BashLoopAnswer {
    /// The drain deadline is near and the call had not detached on its own.
    Drain,
    /// The client cancelled the call.
    Cancel,
}

struct HeldBashCall {
    since: Instant,
    phase: BashHoldPhase,
    claim: Arc<BashCallClaim>,
    /// Set once the call reaches its foreground wait; until then the module
    /// loop cannot detach the command because it does not exist yet.
    detach: Option<BashDetachTarget>,
    _progress: Option<RequestProgress>,
    keepalive_key: Option<usize>,
    startup: Option<BashStartup>,
}

#[derive(Clone)]
pub(super) struct BashStartup {
    pub(super) session: cortexkit_role_tool_provider::stop_session::SessionKey,
    pub(super) root: ProjectRootId,
    // A call waiting for its actor context has a cancellation token but no receipt yet.
    pub(super) receipt: Option<Arc<crate::bash_background::SpawnReceipt>>,
    pub(super) cancel: JobCancellation,
}

struct RequestProgress {
    context: std::sync::Weak<crate::context::AppContext>,
    request_id: String,
}

impl Drop for RequestProgress {
    fn drop(&mut self) {
        if let Some(context) = self.context.upgrade() {
            context.clear_request_handles_progress(&self.request_id);
        }
    }
}

pub(super) struct ProgressLifetimeGuard(Arc<DispatchPathMetrics>);

impl ProgressLifetimeGuard {
    pub(super) fn new(metrics: Arc<DispatchPathMetrics>) -> Self {
        Self(metrics)
    }
}

impl Drop for ProgressLifetimeGuard {
    fn drop(&mut self) {
        self.0.held_bash_calls.clear_all_progress();
    }
}

/// Every bash call whose route request has not yet received a terminal frame.
/// Entries are added when the call is submitted and removed when its completion
/// reaches the module loop, or when the module loop answers the call itself.
#[derive(Default)]
pub struct HeldBashCalls {
    calls: StdMutex<HashMap<(RouteChannel, u64), HeldBashCall>>,
    approvals: StdMutex<HashMap<(RouteChannel, u64), std::sync::Weak<ProgramBashApproval>>>,
    /// Calls held across a runner restart, by task ID. A person's message can
    /// release one later, and its late entry must be the reply a live handoff
    /// of the same call would have sent.
    restart_holds: StdMutex<HashMap<String, BashDetachTarget>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ApprovalPhase {
    Waiting,
    Starting,
    Stopped { terminal_owned: bool },
    ReplyClaimed,
}

pub(super) struct ProgramBashApproval {
    session: Option<cortexkit_role_tool_provider::stop_session::SessionKey>,
    request: RequestFrameMeta,
    phase: StdMutex<ApprovalPhase>,
    pub(super) claim: Arc<BashCallClaim>,
}

impl ProgramBashApproval {
    /// Keep a stop from slipping between approval and startup registration.
    pub(super) fn launch<T>(&self, submit: impl FnOnce() -> T) -> Option<T> {
        let mut phase = self.phase.lock().unwrap();
        if matches!(
            *phase,
            ApprovalPhase::Stopped { .. } | ApprovalPhase::ReplyClaimed
        ) {
            return None;
        }
        *phase = ApprovalPhase::Starting;
        Some(submit())
    }

    pub(super) fn wait_for_permission(&self) -> Result<(), bool> {
        let mut phase = self.phase.lock().unwrap();
        if let ApprovalPhase::Stopped { terminal_owned } = *phase {
            return Err(terminal_owned);
        }
        if *phase == ApprovalPhase::ReplyClaimed {
            return Err(true);
        }
        *phase = ApprovalPhase::Waiting;
        Ok(())
    }

    pub(super) fn stop_owns_terminal(&self) -> bool {
        matches!(
            *self.phase.lock().unwrap(),
            ApprovalPhase::Stopped {
                terminal_owned: true
            }
        )
    }

    /// Reserve the original reply before enqueue can suspend the approval task.
    pub(super) fn claim_terminal(&self) -> bool {
        let mut phase = self.phase.lock().unwrap();
        if matches!(
            *phase,
            ApprovalPhase::Stopped {
                terminal_owned: true
            } | ApprovalPhase::ReplyClaimed
        ) {
            return false;
        }
        *phase = ApprovalPhase::ReplyClaimed;
        true
    }
}

impl HeldBashCalls {
    /// Keeps the detach target of a call that a runner restart left held.
    /// Entries for tasks that have since finished are dropped here: their
    /// holds end with the real result and can no longer be released.
    pub(super) fn remember_restart_hold(&self, target: BashDetachTarget) {
        let mut holds = self
            .restart_holds
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        holds.retain(|_, held| held.reply_cache.snapshot().completion_finished_at.is_none());
        holds.insert(target.task_id.clone(), target);
    }

    /// The detach target kept for the restart-held call running `task_id`.
    pub(super) fn restart_hold(&self, task_id: &str) -> Option<BashDetachTarget> {
        self.restart_holds
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(task_id)
            .cloned()
    }

    pub(super) fn forget_restart_hold(&self, task_id: &str) {
        self.restart_holds
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(task_id);
    }

    /// Starts tracking a call and returns the claim its wait task must honour.
    pub(super) fn insert(&self, route: RouteChannel, corr: u64) -> Arc<BashCallClaim> {
        let claim = Arc::new(BashCallClaim::default());
        self.insert_claim(route, corr, claim.clone());
        claim
    }

    pub(super) fn insert_claim(&self, route: RouteChannel, corr: u64, claim: Arc<BashCallClaim>) {
        self.lock().insert(
            (route, corr),
            HeldBashCall {
                since: Instant::now(),
                phase: BashHoldPhase::Spawning,
                claim,
                detach: None,
                _progress: None,
                keepalive_key: None,
                startup: None,
            },
        );
    }

    pub(super) fn register_approval(
        &self,
        route: RouteChannel,
        corr: u64,
        session: Option<cortexkit_role_tool_provider::stop_session::SessionKey>,
        request: RequestFrameMeta,
    ) -> Arc<ProgramBashApproval> {
        let approval = Arc::new(ProgramBashApproval {
            session,
            request,
            phase: StdMutex::new(ApprovalPhase::Waiting),
            claim: Arc::new(BashCallClaim::default()),
        });
        let mut approvals = self.approvals.lock().unwrap();
        approvals.retain(|_, pending| pending.strong_count() > 0);
        approvals.insert((route, corr), Arc::downgrade(&approval));
        approval
    }

    pub fn stop_approvals(
        &self,
        session: &cortexkit_role_tool_provider::stop_session::SessionKey,
    ) -> Vec<(RouteChannel, u64, RequestFrameMeta)> {
        let approvals: Vec<_> = self
            .approvals
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(&key, approval)| {
                let approval = approval.upgrade()?;
                (approval.session.as_ref() == Some(session)).then_some((key, approval))
            })
            .collect();
        approvals
            .into_iter()
            .filter_map(|((route, corr), approval)| {
                let mut phase = approval.phase.lock().unwrap();
                if matches!(
                    *phase,
                    ApprovalPhase::Stopped { .. } | ApprovalPhase::ReplyClaimed
                ) {
                    return None;
                }
                let awaiting = *phase == ApprovalPhase::Waiting;
                *phase = ApprovalPhase::Stopped {
                    terminal_owned: awaiting,
                };
                approval.claim.request_cancel();
                awaiting.then_some((route, corr, approval.request))
            })
            .collect()
    }

    pub(super) fn record_startup(&self, route: RouteChannel, corr: u64, startup: BashStartup) {
        if let Some(call) = self.lock().get_mut(&(route, corr)) {
            call.startup = Some(startup);
        }
    }

    pub(super) fn stop_startups(
        &self,
        session: &cortexkit_role_tool_provider::stop_session::SessionKey,
        executor: &Executor,
    ) -> Vec<(
        RouteChannel,
        u64,
        crate::bash_background::registry::SessionStopOutcome,
    )> {
        use crate::bash_background::registry::SessionStopOutcome;
        use crate::bash_background::StartupOutcome;
        let starting: Vec<_> = self
            .lock()
            .iter()
            .filter_map(|(&(route, corr), call)| {
                let startup = call.startup.as_ref()?;
                if &startup.session != session || call.detach.is_some() {
                    return None;
                }
                let stopped_before_admission = startup.receipt.is_none().then(|| {
                    // Set the token before admission can install its receipt.
                    // No executor job exists yet, so do not take its lock.
                    if startup.cancel.cancel_already_requested() {
                        SessionStopOutcome::AlreadyFinished
                    } else {
                        startup.cancel.request_cancel();
                        call.claim.request_cancel();
                        SessionStopOutcome::Stopped
                    }
                });
                Some((route, corr, startup.clone(), stopped_before_admission))
            })
            .collect();
        starting
            .into_iter()
            .filter_map(|(route, corr, startup, stopped_before_admission)| {
                if let Some(stopped) = stopped_before_admission {
                    return Some((route, corr, stopped));
                }
                let receipt = startup.receipt?;
                // Expiring the existing startup receipt prevents a queued shell
                // from publishing a task after the registry scan. A committed task
                // instead belongs to the registry's process-kill path.
                let stopped = match receipt.expire_with_claim() {
                    (StartupOutcome::Task(_), _) => return None,
                    (StartupOutcome::Refused, true) => SessionStopOutcome::Stopped,
                    (StartupOutcome::Refused, false) => SessionStopOutcome::AlreadyFinished,
                    (StartupOutcome::Inline, _) => SessionStopOutcome::Unconfirmed,
                };
                if stopped != SessionStopOutcome::AlreadyFinished {
                    executor.cancel_job(&startup.root, &startup.cancel);
                }
                Some((route, corr, stopped))
            })
            .collect()
    }

    pub(super) fn record_keepalive(
        &self,
        route: RouteChannel,
        corr: u64,
        progress: &crate::tool_progress::Progress,
    ) {
        if let Some(call) = self.lock().get_mut(&(route, corr)) {
            call.keepalive_key = Some(progress.key());
        }
    }

    pub(super) fn try_keepalive(
        &self,
        route: RouteChannel,
        corr: u64,
        key: usize,
        send: impl FnOnce() -> bool,
    ) -> bool {
        let Ok(calls) = self.calls.try_lock() else {
            return false;
        };
        // Serialize with cancellation and the module loop reserving the call's
        // only final reply. The key prevents an old wait renewing a reused id.
        calls.get(&(route, corr)).is_some_and(|call| {
            call.keepalive_key == Some(key)
                && !call.claim.cancel_requested()
                && call.claim.state.load(Ordering::SeqCst) == CLAIM_UNCLAIMED
                && send()
        })
    }

    /// The held call retains the opt-in to receive progress updates until answered or abandoned.
    pub(super) fn record_progress(
        &self,
        route: RouteChannel,
        corr: u64,
        context: &Arc<crate::context::AppContext>,
        request_id: &str,
    ) {
        if let Some(call) = self.lock().get_mut(&(route, corr)) {
            call._progress = Some(RequestProgress {
                context: Arc::downgrade(context),
                request_id: request_id.to_owned(),
            });
            context.record_request_handles_progress(request_id);
        }
    }

    pub(super) fn set_phase(&self, route: RouteChannel, corr: u64, phase: BashHoldPhase) {
        if let Some(call) = self.lock().get_mut(&(route, corr)) {
            call.phase = phase;
        }
    }

    pub(super) fn set_detach_target(
        &self,
        route: RouteChannel,
        corr: u64,
        target: BashDetachTarget,
    ) {
        if let Some(call) = self.lock().get_mut(&(route, corr)) {
            call.detach = Some(target);
        }
    }

    /// The phase a held call was last set to, if it is still tracked. The
    /// foreground-wait event reports this same phase so a test waiting on the
    /// event sees exactly what a drain census taken next would report.
    pub(super) fn phase(&self, route: RouteChannel, corr: u64) -> Option<BashHoldPhase> {
        self.lock().get(&(route, corr)).map(|call| call.phase)
    }

    pub(super) fn remove(&self, route: RouteChannel, corr: u64) {
        self.lock().remove(&(route, corr));
    }

    /// Records a client Cancel for a held call. Returns false when no bash
    /// call is held under that id.
    pub(super) fn request_cancel(&self, route: RouteChannel, corr: u64) -> bool {
        // A call that needs the person's approval is tracked under a new claim
        // for each of its stages. Tell the approval as well, so that no stage
        // misses the cancel: neither the card nor a start that still queues.
        let approval = self
            .approvals
            .lock()
            .unwrap()
            .get(&(route, corr))
            .and_then(std::sync::Weak::upgrade);
        if let Some(approval) = approval {
            approval.claim.request_cancel();
        }
        match self.lock().get_mut(&(route, corr)) {
            Some(call) => {
                call._progress.take();
                call.keepalive_key.take();
                call.claim.request_cancel();
                true
            }
            None => false,
        }
    }

    pub(super) fn clear_progress_for_route(&self, route: RouteChannel) {
        for (&(held_route, _), call) in self.lock().iter_mut() {
            if held_route == route {
                call._progress.take();
                call.keepalive_key.take();
            }
        }
    }

    pub(super) fn clear_all_progress(&self) {
        for call in self.lock().values_mut() {
            call._progress.take();
            call.keepalive_key.take();
        }
    }

    /// Claims, for the module loop, every held call it should answer now: each
    /// call whose client cancelled it, and, when `drain_due`, each call in a
    /// phase that detaches on drain. Only calls that already reached their
    /// foreground wait qualify. Claimed calls stop being tracked here; the
    /// caller owes each one its terminal frame.
    pub(super) fn claim_for_module_loop(
        &self,
        drain_due: bool,
    ) -> Vec<(RouteChannel, u64, BashDetachTarget, BashLoopAnswer)> {
        let mut calls = self.lock();
        let mut claimed = Vec::new();
        for (&(route, corr), call) in calls.iter() {
            let Some(target) = call.detach.as_ref() else {
                continue;
            };
            let reason = if call.claim.cancel_requested() {
                BashLoopAnswer::Cancel
            } else if drain_due && call.phase.detaches_on_drain() {
                BashLoopAnswer::Drain
            } else {
                continue;
            };
            if call.claim.claim_for_module_loop() {
                claimed.push((route, corr, target.clone(), reason));
            }
        }
        for (route, corr, _, _) in &claimed {
            calls.remove(&(*route, *corr));
        }
        claimed
    }

    /// Claims, for a `tool.yield`, the held call answering `corr` on `route`,
    /// and stops tracking it. The caller owes the call its terminal frame and
    /// must hand its command to the background, never kill it. Refused when
    /// the call is not sitting in its foreground wait (still starting its
    /// command, or its own wait task already answering), or when it belongs
    /// to a delegated worker or a codemode run for a person-message handoff.
    pub(super) fn claim_for_yield(
        &self,
        route: RouteChannel,
        corr: u64,
        restart: bool,
    ) -> Result<BashDetachTarget, super::call_yield::NotYieldable> {
        use super::call_yield::NotYieldable;
        let mut calls = self.lock();
        let Some(call) = calls.get(&(route, corr)) else {
            return Err(NotYieldable::NotWaiting);
        };
        let Some(target) = call.detach.as_ref() else {
            return Err(NotYieldable::NotWaiting);
        };
        if !restart && (target.worker_session || target.run_scoped) {
            return Err(NotYieldable::Scope);
        }
        if !call.phase.detaches_on_drain()
            || call.claim.cancel_requested()
            || !call.claim.claim_for_module_loop()
        {
            return Err(NotYieldable::NotWaiting);
        }
        let target = target.clone();
        calls.remove(&(route, corr));
        Ok(target)
    }

    fn snapshot(&self) -> Vec<(Instant, BashHoldPhase)> {
        self.lock()
            .values()
            .map(|call| (call.since, call.phase))
            .collect()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<(RouteChannel, u64), HeldBashCall>> {
        self.calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct HeldKind {
    count: usize,
    oldest: Option<Duration>,
    /// Requests of this kind release themselves asynchronously once the drain
    /// window is open (see [`BashHoldPhase::detaches_on_drain`]).
    detaching: bool,
}

/// Count of held requests by kind, with the oldest age per kind where the
/// module records when the request started.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct HeldRequestCensus {
    kinds: BTreeMap<String, HeldKind>,
    control_requests: usize,
}

impl HeldRequestCensus {
    fn add(&mut self, kind: impl Into<String>, age: Option<Duration>) {
        self.add_kind(kind, age, false);
    }

    fn add_kind(&mut self, kind: impl Into<String>, age: Option<Duration>, detaching: bool) {
        let entry = self.kinds.entry(kind.into()).or_default();
        entry.count += 1;
        entry.detaching = detaching;
        entry.oldest = match (entry.oldest, age) {
            (Some(current), Some(age)) => Some(current.max(age)),
            (current, age) => current.or(age),
        };
    }

    /// Number of route-held requests (excludes the module's own control requests).
    pub(super) fn total(&self) -> usize {
        self.kinds.values().map(|kind| kind.count).sum()
    }

    /// `(kind, count)` pairs in kind order.
    pub(super) fn counts(&self) -> Vec<(String, usize)> {
        self.kinds
            .iter()
            .map(|(kind, held)| (kind.clone(), held.count))
            .collect()
    }

    pub(super) fn oldest(&self) -> Option<Duration> {
        self.kinds.values().filter_map(|kind| kind.oldest).max()
    }

    /// Route-held requests that will release themselves without further action
    /// now that the drain window is open.
    pub(super) fn detaching(&self) -> usize {
        self.kinds
            .values()
            .filter(|kind| kind.detaching)
            .map(|kind| kind.count)
            .sum()
    }

    /// The `held` figure the line for `phase` reports. On the `released` line
    /// the self-releasing requests are reported as `detaching` instead, so
    /// `held` there counts only requests nothing is about to answer. The other
    /// phases report every route-held request: before the release step nothing
    /// is detaching yet, and a bash wait still held at the deadline is stuck.
    pub(super) fn held(&self, phase: &str) -> usize {
        if phase == DRAIN_PHASE_RELEASED {
            self.total() - self.detaching()
        } else {
            self.total()
        }
    }

    /// The single log line for this census, e.g.
    /// `subc attach: drain census phase=start held=3 oldest=12.3s kinds=[bash:wait=1 (12.3s), bg_events=2] control_requests=0`.
    /// The `released` line adds `detaching=<n>` after `held` (see [`Self::held`]).
    pub(super) fn line(&self, phase: &str) -> String {
        let kinds = self
            .kinds
            .iter()
            .map(|(kind, held)| match held.oldest {
                Some(age) => format!("{kind}={} ({})", held.count, format_age(age)),
                None => format!("{kind}={}", held.count),
            })
            .collect::<Vec<_>>()
            .join(", ");
        let oldest = self
            .oldest()
            .map(format_age)
            .unwrap_or_else(|| "-".to_string());
        let detaching = if phase == DRAIN_PHASE_RELEASED {
            format!(" detaching={}", self.detaching())
        } else {
            String::new()
        };
        format!(
            "subc attach: drain census phase={phase} held={}{detaching} oldest={oldest} kinds=[{kinds}] control_requests={}",
            self.held(phase),
            self.control_requests
        )
    }
}

fn format_age(age: Duration) -> String {
    format!("{:.1}s", age.as_secs_f64())
}

/// Collects every request the module still holds open on any route.
///
/// A deferred `inspect` or navigation call sits in both `active_tool_calls` and
/// `pending_responses` until it answers; it is counted once, as `deferred:*`.
#[allow(clippy::too_many_arguments)]
pub(super) fn held_request_census(
    active_tool_calls: &ActiveToolCalls,
    pending_responses: &PendingSubcResponses,
    metrics: &DispatchPathMetrics,
    pending_bash_asks: &HashMap<ReverseCorrKey, PendingBashAsk>,
    bg_subs: &HashMap<RouteChannel, BgSub>,
    pending_binds: &HashMap<RouteChannel, PendingBind>,
    control_requests: usize,
    database_waits: &persistence::DatabaseWaits,
    ledger_edge: &tool_provider::LedgerEdge,
) -> HeldRequestCensus {
    let now = Instant::now();
    let age = |since: Instant| Some(now.saturating_duration_since(since));
    let mut census = HeldRequestCensus {
        control_requests,
        ..HeldRequestCensus::default()
    };
    for since in database_waits.held_since() {
        census.add("database_admission", age(since));
    }
    for since in ledger_edge.held_since() {
        census.add("ledger_admission", age(since));
    }
    let mut deferred_keys = HashSet::new();
    for entry in &pending_responses.entries {
        deferred_keys.insert((entry.route, entry.corr));
        census.add(
            format!("deferred:{}", entry.bare_name),
            age(entry.held_since),
        );
    }
    {
        let calls = active_tool_calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (key, call) in calls.iter() {
            if !deferred_keys.contains(key) {
                census.add(format!("tool:{}", call.tool), age(call.started_at));
            }
        }
    }
    for (since, phase) in metrics.held_bash_calls.snapshot() {
        census.add_kind(phase.label(), age(since), phase.detaches_on_drain());
    }
    for since in pending_responses.replies.shell_replies_since() {
        census.add("tool:bash", age(since));
    }
    for ask in pending_bash_asks.values() {
        census.add("permission_ask", age(ask.asked_at));
    }
    for _ in bg_subs.values() {
        census.add("bg_events", None);
    }
    for bind in pending_binds.values() {
        census.add("route_bind", age(bind.started_at));
    }
    census
}

/// Logs one census line and hands the same census to the test probe.
pub(super) fn report_drain_census(
    phase: &str,
    census: &HeldRequestCensus,
    lifecycle_probe: Option<&SubcTestLifecycleProbe>,
) {
    emit_drain_census(phase, census, census.line(phase), lifecycle_probe);
}

/// Logs the `connection-end` census. `quiesced_before_close` says whether a
/// drain tick saw nothing held before the connection ended; without it a
/// `held=0` here cannot tell a drain that quiesced from requests that were
/// still open when the daemon closed the connection and were dropped with it.
pub(super) fn report_connection_end_census(
    census: &HeldRequestCensus,
    quiesced_before_close: bool,
    lifecycle_probe: Option<&SubcTestLifecycleProbe>,
) {
    let line = connection_end_line(census, quiesced_before_close);
    emit_drain_census(DRAIN_PHASE_CONNECTION_END, census, line, lifecycle_probe);
}

fn connection_end_line(census: &HeldRequestCensus, quiesced_before_close: bool) -> String {
    format!(
        "{} quiesced_before_close={quiesced_before_close}",
        census.line(DRAIN_PHASE_CONNECTION_END)
    )
}

fn emit_drain_census(
    phase: &str,
    census: &HeldRequestCensus,
    line: String,
    lifecycle_probe: Option<&SubcTestLifecycleProbe>,
) {
    if phase == DRAIN_PHASE_DEADLINE && census.total() > 0 {
        log::warn!("{line}");
    } else {
        log::info!("{line}");
    }
    if let Some(probe) = lifecycle_probe {
        probe.drain_census(phase, census, &line);
    }
}

/// Census phases, in the order they can appear for one drain.
/// `start`: on the `module.draining` notice, before anything is released.
pub(super) const DRAIN_PHASE_START: &str = "start";
/// `released`: right after the notice's release actions ran. Bash waits are
/// still held at that instant but detach on their own next poll; the line
/// reports them as `detaching` rather than `held`.
pub(super) const DRAIN_PHASE_RELEASED: &str = "released";
/// `quiesced`: the first drain tick that finds nothing held.
pub(super) const DRAIN_PHASE_QUIESCED: &str = "quiesced";
/// `deadline`: the drain deadline passed with the connection still up.
pub(super) const DRAIN_PHASE_DEADLINE: &str = "deadline";
/// `connection-end`: the daemon connection ended during or after a drain. The
/// line says whether `quiesced` was observed before the close.
pub(super) const DRAIN_PHASE_CONNECTION_END: &str = "connection-end";

/// Which one-time census lines one drain has already written.
pub(super) struct DrainProgress {
    pub(super) until: Instant,
    pub(super) quiesced_reported: bool,
    pub(super) deadline_reported: bool,
    /// From this instant the module loop answers every held bash call that has
    /// not detached on its own (see [`bash_drain_backstop_at`]).
    pub(super) bash_backstop_at: Instant,
}

/// Longest a drain waits for held bash calls to detach on their own before the
/// module loop answers them itself. A call normally detaches on its next
/// 100 ms poll, but that poll runs through the root's executor actor, and a
/// busy actor can hold it past the whole drain deadline.
pub(super) const BASH_DRAIN_BACKSTOP_MAX: Duration = Duration::from_millis(500);

/// When the module loop starts answering held bash calls for a drain that began
/// at `now` and ends at `until`: [`BASH_DRAIN_BACKSTOP_MAX`] after the notice,
/// or a quarter of the way to the deadline when the drain is shorter, so the
/// answers still land well inside it.
pub(super) fn bash_drain_backstop_at(now: Instant, until: Instant) -> Instant {
    let window = until.saturating_duration_since(now);
    now + BASH_DRAIN_BACKSTOP_MAX.min(window / 4)
}

/// Response for a request answered early because the module is draining.
pub(super) fn module_draining_response(request_id: &str, what: &str) -> Response {
    Response::error_with_data(
        request_id,
        MODULE_DRAINING_ERROR_CODE,
        format!("{what} was not completed because AFT is restarting; retry the call"),
        json!({ "retryable": true }),
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn call_keepalive_bash_stops_at_cancel_reply_claim_and_id_reuse() {
        use crate::tool_progress::Progress;
        let calls = super::HeldBashCalls::default();
        let route = super::RouteChannel {
            channel: 7,
            epoch: 3,
        };
        let old = Progress::new(|_| true);
        let claim = calls.insert(route, 1);
        calls.record_keepalive(route, 1, &old);
        assert!(calls.try_keepalive(route, 1, old.key(), || true));
        assert!(claim.try_claim_for_wait_task());
        assert!(!calls.try_keepalive(route, 1, old.key(), || panic!("push after reply claim")));
        let new = Progress::new(|_| true);
        calls.insert(route, 1);
        calls.record_keepalive(route, 1, &new);
        assert!(!calls.try_keepalive(route, 1, old.key(), || panic!("stale channel")));
        assert!(calls.try_keepalive(route, 1, new.key(), || true));
        assert!(calls.request_cancel(route, 1));
        assert!(!calls.try_keepalive(route, 1, new.key(), || panic!("push after cancel")));
    }

    use super::*;

    #[test]
    fn pending_bash_admission_can_be_stopped() {
        use cortexkit_role_tool_provider::stop_session::SessionKey;
        let (_dir, root) = super::super::test_support::test_root("pending-bash-admission");
        let session = SessionKey::new("direct", "runner", "session");
        let calls = HeldBashCalls::default();
        let route = RouteChannel {
            channel: 1,
            epoch: 1,
        };
        let cancel = JobCancellation::new();
        let claim = calls.insert(route, 2);
        calls.record_startup(
            route,
            2,
            BashStartup {
                session: session.clone(),
                root,
                receipt: None,
                cancel: cancel.clone(),
            },
        );
        let stopped = calls.stop_startups(&session, &Executor::new());
        assert!(
            matches!(stopped.as_slice(), [(key, 2, crate::bash_background::registry::SessionStopOutcome::Stopped)] if *key == route)
        );
        assert!(cancel.cancel_requested_before_commit());
        assert!(claim.cancel_requested());
    }

    #[test]
    fn deadline_handoff_cannot_be_reclaimed_by_poll_or_promotion() {
        let claim = BashCallClaim::default();
        assert!(claim.claim_for_deadline_handoff());
        assert!(
            !claim.claim_for_wait_task(),
            "a late poll must not finalize again"
        );
        assert!(
            !claim.try_claim_for_wait_task(),
            "a completed promotion must not answer again"
        );
        assert!(
            !claim.claim_for_module_loop(),
            "drain must not answer again"
        );
        assert!(
            !claim.claim_for_deadline_handoff(),
            "handoff must answer once"
        );

        let claimed_promotion = BashCallClaim::default();
        assert!(claimed_promotion.try_claim_for_wait_task());
        assert!(!claimed_promotion.claim_for_deadline_handoff());
        assert!(claimed_promotion.claim_for_wait_task());
    }

    #[test]
    fn census_line_lists_counts_and_oldest_age_per_kind() {
        let mut census = HeldRequestCensus {
            control_requests: 1,
            ..HeldRequestCensus::default()
        };
        census.add("bash:wait", Some(Duration::from_millis(12_300)));
        census.add("bash:wait", Some(Duration::from_millis(400)));
        census.add("bg_events", None);
        census.add("tool:grep", Some(Duration::from_millis(100)));

        assert_eq!(census.total(), 4);
        assert_eq!(
            census.counts(),
            vec![
                ("bash:wait".to_string(), 2),
                ("bg_events".to_string(), 1),
                ("tool:grep".to_string(), 1),
            ]
        );
        assert_eq!(census.oldest(), Some(Duration::from_millis(12_300)));
        assert_eq!(
            census.line("start"),
            "subc attach: drain census phase=start held=4 oldest=12.3s kinds=[bash:wait=2 (12.3s), bg_events=1, tool:grep=1 (0.1s)] control_requests=1"
        );
    }

    #[test]
    fn released_line_reports_self_detaching_bash_waits_apart_from_held() {
        let mut census = HeldRequestCensus::default();
        census.add_kind(
            BashHoldPhase::Foreground.label(),
            Some(Duration::from_millis(1_500)),
            BashHoldPhase::Foreground.detaches_on_drain(),
        );
        census.add_kind(
            BashHoldPhase::Wait.label(),
            Some(Duration::from_millis(45_200)),
            BashHoldPhase::Wait.detaches_on_drain(),
        );
        census.add_kind(
            BashHoldPhase::Spawning.label(),
            Some(Duration::from_millis(200)),
            BashHoldPhase::Spawning.detaches_on_drain(),
        );
        census.add("tool:grep", Some(Duration::from_millis(100)));

        assert_eq!(census.total(), 4);
        assert_eq!(census.detaching(), 2);
        assert_eq!(census.held(DRAIN_PHASE_RELEASED), 2);
        assert_eq!(
            census.line(DRAIN_PHASE_RELEASED),
            "subc attach: drain census phase=released held=2 detaching=2 oldest=45.2s kinds=[bash:foreground=1 (1.5s), bash:spawning=1 (0.2s), bash:wait=1 (45.2s), tool:grep=1 (0.1s)] control_requests=0"
        );
        // Before the release step and at the deadline every held request counts.
        assert_eq!(census.held(DRAIN_PHASE_START), 4);
        assert!(!census.line(DRAIN_PHASE_DEADLINE).contains("detaching="));
    }

    #[test]
    fn connection_end_line_states_whether_quiescence_was_seen() {
        let census = HeldRequestCensus::default();
        assert_eq!(
            connection_end_line(&census, true),
            "subc attach: drain census phase=connection-end held=0 oldest=- kinds=[] control_requests=0 quiesced_before_close=true"
        );
        assert!(connection_end_line(&census, false).ends_with(" quiesced_before_close=false"));
    }

    #[test]
    fn empty_census_reads_as_quiesced() {
        let census = HeldRequestCensus::default();
        assert_eq!(census.total(), 0);
        assert_eq!(
            census.line("quiesced"),
            "subc attach: drain census phase=quiesced held=0 oldest=- kinds=[] control_requests=0"
        );
    }

    #[test]
    fn drain_window_is_active_only_until_its_end() {
        let window = ModuleDrainWindow::default();
        assert!(!window.is_active());
        window.begin(Instant::now() + Duration::from_secs(5));
        assert!(window.is_active());
        window.begin(Instant::now());
        assert!(!window.is_active());
    }

    #[test]
    fn held_bash_calls_track_phase_until_removed() {
        let calls = HeldBashCalls::default();
        let route = RouteChannel {
            channel: 3,
            epoch: 1,
        };
        calls.insert(route, 7);
        calls.set_phase(route, 7, BashHoldPhase::Wait);
        let snapshot = calls.snapshot();
        assert_eq!(snapshot.len(), 1);
        assert_eq!(snapshot[0].1, BashHoldPhase::Wait);
        calls.remove(route, 7);
        assert!(calls.snapshot().is_empty());
    }
}
