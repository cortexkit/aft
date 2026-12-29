//! How a held `bash` call sleeps beside its command, and what ends that sleep.

use super::*;
use std::pin::Pin;
use tokio::sync::futures::Notified;

#[cfg(all(test, unix))]
#[path = "held_wait_tests.rs"]
mod wake_tests;

pub(super) fn finish_bash_poll_done(
    response: Response,
    ctx: &AppContext,
    session_id: &str,
    format_context: &crate::subc_format::FormatContext,
    text_tx: &mut Option<oneshot::Sender<String>>,
    control_tx: &mut Option<oneshot::Sender<BashPollControl>>,
    allow_bg_completions: bool,
    control: BashPollControl,
) -> Response {
    let terminal = matches!(control, BashPollControl::Done);
    let result = finalized_bash_result(
        response,
        ctx,
        session_id,
        format_context,
        terminal && allow_bg_completions,
        None,
    );
    let ToolCallResult { text, response } = result;
    if let Some(tx) = text_tx.take() {
        let _ = tx.send(text);
    }
    if let Some(tx) = control_tx.take() {
        let _ = tx.send(control);
    }
    response
}

/// A task or its card changed, a message asked the call to let go, or the
/// daemon began to drain.
///
/// They count from the creation of this value. Create it before looking at the
/// task, and a change during the look ends the next wait at once.
pub(super) struct Announcements<'a> {
    task: Pin<Box<Notified<'a>>>,
    drain: Pin<Box<Notified<'a>>>,
}

impl<'a> Announcements<'a> {
    pub(super) fn new(
        registry: &'a crate::bash_background::BgTaskRegistry,
        drain: &'a drain::ModuleDrainWindow,
    ) -> Self {
        Self {
            task: Box::pin(registry.terminal_transition_notified()),
            drain: Box::pin(drain.begun()),
        }
    }
}

/// Sleep until the command's process exits, a change is announced, one of the
/// known times comes, or `round` has passed. A known time that has passed
/// already was acted on in the look before this wait, so it doesn't end it.
pub(super) async fn until_something_may_have_changed(
    exit: &mut Option<oneshot::Receiver<()>>,
    announced: &mut Announcements<'_>,
    promotion_at: Option<Instant>,
    remote_handback_at: Option<Instant>,
    reply_budget: &crate::blocking_wait::ReplyBudget,
    round: Duration,
) {
    let known_time = async {
        let next = [promotion_at, remote_handback_at]
            .into_iter()
            .flatten()
            .map(|at| at.saturating_duration_since(reply_budget.now()))
            .filter(|remaining| !remaining.is_zero())
            .min();
        match next {
            // The runtime's timer stands still while the computer sleeps. The
            // next round then finds that the time has passed.
            Some(remaining) => tokio::time::sleep(remaining).await,
            None => std::future::pending().await,
        }
    };
    tokio::select! {
        _ = async {
            match exit {
                Some(exit) => { let _ = exit.await; }
                None => std::future::pending::<()>().await,
            }
        } => { *exit = None; }
        _ = &mut announced.task => {}
        _ = &mut announced.drain => {}
        _ = known_time => {}
        _ = tokio::time::sleep(round) => {}
    }
}

/// What one wake of a deferred bash wait learned about its task.
pub(super) struct DeferredWaitObservation {
    /// The task reached a terminal state, or is no longer in the registry.
    pub(super) target_finished: bool,
    /// A `wait: true` call's session asked to detach the wait.
    pub(super) detach_pending: bool,
    pub(super) remote_handback_due: bool,
    pub(super) runs_on_build_server: bool,
    pub(super) door_opened_at: Option<Instant>,
}

/// Reads a deferred bash wait's task state on the blocking pool.
///
/// The wait loop runs on the subc frame loop's single-threaded runtime. The
/// registry poll takes the task's state mutex, which other threads can hold
/// while persisting JSON or spawning a local fallback. Doing that inline stops
/// the frame loop, so no route's frames are read or written until the lock frees.
/// Here the frame loop only awaits, including when classifying a remote task.
///
/// For a delegated worker's capped blocking wait, `renew_window` keeps the
/// task's default hard kill at least that far away. Primary sessions also have
/// a wait cap, but retain their original hard-kill limit.
pub(super) async fn observe_deferred_bash_wait(
    registry: crate::bash_background::BgTaskRegistry,
    task_id: String,
    session_id: String,
    wait_mode: bool,
    worker_session: bool,
    renew_window: Option<Duration>,
    remote_handback_at: Option<Instant>,
) -> DeferredWaitObservation {
    tokio::task::spawn_blocking(move || {
        if let Some(window) = renew_window.filter(|_| worker_session) {
            registry.renew_hard_kill(&task_id, &session_id, window);
        }
        // Only the finished/running answer matters here; the executor poll
        // that answers the call builds the full snapshot once.
        let target_finished = registry.wait_target_finished(&task_id, &session_id);
        let detach_pending = wait_mode && registry.wait_mode_detach_pending(&session_id);
        let remote_handback_due = remote_handback_at.is_some_and(|at| Instant::now() >= at)
            && registry.is_remote_task(&task_id, &session_id);
        DeferredWaitObservation {
            target_finished,
            detach_pending,
            remote_handback_due,
            runs_on_build_server: registry.runs_on_build_server(&task_id, &session_id),
            door_opened_at: registry.program_door_wait(&task_id, &session_id).map(|wait| wait.opened_at),
        }
    })
    .await
    // A panicked read learned nothing; hand the decision to the executor poll,
    // which reads the task again and answers the call either way.
    .unwrap_or(DeferredWaitObservation {
        target_finished: true,
        detach_pending: false,
        remote_handback_due: false,
        runs_on_build_server: false,
        door_opened_at: None,
    })
}

/// How long a held call sleeps when everything that can end its wait announces
/// itself, in case one of those announcements is missing.
const HELD_CALL_SAFETY_ROUND: Duration = Duration::from_secs(1);

/// The longest a held call waits before it looks at its task again.
/// `renew_window` is how far each look moves a worker's time limit, so looks
/// must come well within it.
pub(super) fn foreground_bash_poll_interval(
    _root: &ProjectRootId,
    end_is_announced: bool,
    renew_window: Option<Duration>,
) -> Duration {
    #[cfg(all(test, unix))]
    if wake_tests::without_rounds(_root) && end_is_announced {
        return Duration::from_secs(24 * 60 * 60);
    }
    #[cfg(feature = "test-hooks")]
    if let Some(millis) = std::env::var("AFT_TEST_BASH_EXIT_POLL_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
    {
        return Duration::from_millis(millis.max(1));
    }
    if !end_is_announced {
        return PENDING_POLL_INTERVAL;
    }
    renew_window
        .map_or(HELD_CALL_SAFETY_ROUND, |window| {
            HELD_CALL_SAFETY_ROUND.min(window / 3)
        })
        .max(PENDING_POLL_INTERVAL)
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn send_bash_deferred_completion(
    completion_tx: &mpsc::Sender<BashDeferredCompletion>,
    metrics: &DispatchPathMetrics,
    route: RouteChannel,
    corr: u64,
    flags: Flags,
    ver: u8,
    root: ProjectRootId,
    request_id: String,
    result: Option<ToolCallResult>,
    fatal: bool,
) {
    let _ = send_counted_channel(
        completion_tx,
        &metrics.bash_deferred_queued,
        BashDeferredCompletion {
            route,
            corr,
            flags,
            ver,
            root,
            request_id,
            result,
            fatal,
            settles_hold: true,
            held_frame: None,
            display_handoff: None,
        },
    )
    .await;
}
