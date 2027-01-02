#[path = "repeat_breaker.rs"]
pub mod repeat_breaker;

use serde_json::Value;

use crate::bash_rewrite::notices;
use crate::context::AppContext;
use crate::protocol::Response;

/// Registered runner notice ID for repeated calls with identical output.
pub const IDENTICAL: &str = "aft.repeat_call.identical";
/// Shared diagnosis for identical calls, without per-call values that would defeat loop detection.
pub const IDENTICAL_OBSERVATION: &str = "This call has returned the same output several times in a row; it is not returning anything new.";
/// Registered runner notice ID for repeated calls whose output drifts.
pub const DRIFTING: &str = "aft.repeat_call.drifting";

/// Commands in this closed list are transport or maintenance traffic, not agent-visible tool
/// responses. They skip the status-bar change gate and the background-completion drain, so
/// keep additions explicit: a new transport command left off this list would publish or
/// consume bar and completion state reserved for agent-visible replies.
pub const EXCLUDED_FINALIZATION_COMMANDS: &[&str] = &[
    "configure",
    "ping",
    "version",
    "status",
    "bash_abort_inflight",
    "bash_status",
    "bash_write",
    "bash_promote",
    "bash_wait_detach",
    "bash_regex_match",
    "bash_artifact_owned",
    "outside_grant_covers",
    "bash_owned_tasks",
    "bash_drain_completions",
    "bash_notify",
    "bash_unnotify",
    "bash_ack_completions",
];

#[must_use]
pub fn is_excluded_finalization_command(command: &str) -> bool {
    EXCLUDED_FINALIZATION_COMMANDS.contains(&command)
}

fn cap_response_text(response: &mut Response, ctx: &AppContext, session: &str, tool: &str) {
    if response.data.get("text").is_some_and(Value::is_string) {
        if let Value::String(mut text) = response.data["text"].take() {
            crate::tool_output::cap(ctx, session, tool, response, &mut text);
            response.data["text"] = Value::String(text);
        }
    }
}

pub fn append_repeat_breaker_reminder(
    text: &mut String,
    session_id: &str,
    intervention: &repeat_breaker::RepeatIntervention,
    worker_session: bool,
    bash_watch_available: bool,
) {
    let count = intervention.count;
    // The output signal controls only the diagnosis: stable output says the
    // call returns nothing new, while changing output names common timestamp
    // drift. Both variants point legitimate waiting toward a background watch
    // instead of treating output churn as progress.
    //
    // A delegated worker (subagent) is never told to end its turn: a worker
    // that ends its turn has delivered its result and cannot be woken when the
    // awaited task finishes. It is told to wait on the task instead.
    let escalated = repeat_breaker::escalation_starts_at(count);
    let instruction = repeat_instruction(worker_session, bash_watch_available, escalated);
    let reminder = if intervention.outputs_identical {
        format!("<system-reminder>\n{IDENTICAL_OBSERVATION} {instruction}\n</system-reminder>")
    } else {
        let ordinal = ordinal(count);
        let span_seconds = intervention.span.as_secs();
        format!(
            "<system-reminder>\nThis is the {ordinal} call with the same arguments in {span_seconds}s. The call is being repeated with the same arguments while its output is drifting (for example, because it includes a timestamp). {instruction}\n</system-reminder>"
        )
    };
    notices::append_text(text, &reminder);
    log::info!(
        "repeat_breaker fired session={} tool={} count={} span_ms={}",
        session_id,
        intervention.tool,
        count,
        intervention.span.as_millis()
    );
}

/// Render the repeat-breaker instruction for the caller's available wait tools.
pub fn repeat_instruction(
    worker_session: bool,
    bash_watch_available: bool,
    escalated: bool,
) -> &'static str {
    use aft_base::tool_gate::reply_tool_available;
    let bash_watch_available = bash_watch_available && reply_tool_available("bash_watch");
    if worker_session && !bash_watch_available {
        match (reply_tool_available("bash_status"), reply_tool_available("bash_kill"), escalated) {
            (true, true, _) => {}
            (true, false, true) => return "Stop now: make no further call with these arguments. If you are waiting on a task or CI run, use bash_status on the task ID you already hold to inspect it, instead of repeating this call.",
            (true, false, false) => return "If you are waiting on a task or CI run, use bash_status on the task ID you already hold to inspect it, instead of repeating this call.",
            (false, true, true) => return "Stop now: make no further call with these arguments. If you are waiting on a task or CI run, use bash_kill to stop it, instead of repeating this call.",
            (false, true, false) => return "If you are waiting on a task or CI run, use bash_kill to stop it, instead of repeating this call.",
            (false, false, _) => return "Stop now: make no further call with these arguments.",
        }
    }
    match (worker_session, bash_watch_available, escalated) {
        (false, _, true) => "The turn must end now with no further tool call. If you are waiting on a task or CI run, use a background task with a watch (or the background handle you already hold) and end the turn. If you are already watching, let the watch return before calling again.",
        (false, _, false) => "If you are waiting on a task or CI run, use a background task with a watch (or the background handle you already hold) and end the turn. If you are already watching, let the watch return before calling again.",
        (true, true, true) => "Stop now: make no further call with these arguments. If you are waiting on a task or CI run, wait with a watch on its background task (for example bash_watch on the task ID you already hold) instead of repeating this call. If you are already watching, let the watch return before calling again.",
        (true, true, false) => "If you are waiting on a task or CI run, wait with a watch on its background task (for example bash_watch on the task ID you already hold) instead of repeating this call. If you are already watching, let the watch return before calling again.",
        (true, false, true) => "Stop now: make no further call with these arguments. If you are waiting on a task or CI run, use bash_status on the task ID you already hold to inspect it, or bash_kill to stop it, instead of repeating this call.",
        (true, false, false) => "If you are waiting on a task or CI run, use bash_status on the task ID you already hold to inspect it, or bash_kill to stop it, instead of repeating this call.",
    }
}

fn ordinal(count: u64) -> String {
    let suffix = if (11..=13).contains(&(count % 100)) {
        "th"
    } else {
        match count % 10 {
            1 => "st",
            2 => "nd",
            3 => "rd",
            _ => "th",
        }
    };
    format!("{count}{suffix}")
}

/// Finalize a direct protocol response.
pub fn finalize_response(
    response: &mut Response,
    ctx: &AppContext,
    session_id: &str,
    attach_command: &str,
) {
    finalize_response_with_bg_completions(response, ctx, session_id, attach_command, true);
}

/// Finalization for direct protocol responses (the standalone NDJSON path). A standalone
/// `tool_call` response carries its agent-visible text in `data.text`, so the status bar is
/// appended there; a response without text has nothing the agent reads and gets no bar.
pub fn finalize_response_with_bg_completions(
    response: &mut Response,
    ctx: &AppContext,
    session_id: &str,
    attach_command: &str,
    allow_bg_completions: bool,
) {
    notices::deliver(response, None);
    finalize_prefix(
        response,
        ctx,
        session_id,
        attach_command,
        allow_bg_completions,
    );
    let has_text = response.data.get("text").is_some_and(Value::is_string);
    if let Some(line) = finalize_status(response, ctx, session_id, attach_command, has_text) {
        if let Some(Value::String(text)) = response.data.get_mut("text") {
            append_trailing_line(text, &line);
        }
    }
    cap_response_text(response, ctx, session_id, attach_command);
}

/// Finalization for a tool result whose agent-visible text is held apart from the response
/// (the subc daemon path). Appends the status bar to `text`, the same line the standalone
/// path appends to `data.text`.
pub fn finalize_tool_response(
    response: &mut Response,
    text: &mut String,
    ctx: &AppContext,
    session_id: &str,
    attach_command: &str,
    allow_bg_completions: bool,
) {
    finalize_tool_response_with_visibility(
        response,
        text,
        ctx,
        session_id,
        attach_command,
        allow_bg_completions,
        true,
    );
}

/// Native plugin calls share tool dispatch with agent calls, but their replies are not
/// shown to the agent. They must leave cancelled-call notices pending for a visible reply.
#[allow(clippy::too_many_arguments)]
/// Finalize a reply using the caller's permitted bash status visibility.
pub fn finalize_tool_response_with_visibility(
    response: &mut Response,
    text: &mut String,
    ctx: &AppContext,
    session_id: &str,
    attach_command: &str,
    allow_bg_completions: bool,
    agent_visible: bool,
) {
    finalize_tool_response_text(
        response,
        text,
        ctx,
        session_id,
        attach_command,
        allow_bg_completions,
        agent_visible,
        true,
    );
}

/// Shell delivery can render the body again after checking whether the runner
/// received the command.
/// Leave it whole until the writer applies the budget to that final rendering.
pub fn finalize_redisplayed_bash_response(
    response: &mut Response,
    text: &mut String,
    ctx: &AppContext,
    session_id: &str,
    allow_bg_completions: bool,
) {
    finalize_tool_response_text(
        response,
        text,
        ctx,
        session_id,
        "bash",
        allow_bg_completions,
        true,
        false,
    );
}

#[allow(clippy::too_many_arguments)]
fn finalize_tool_response_text(
    response: &mut Response,
    text: &mut String,
    ctx: &AppContext,
    session_id: &str,
    attach_command: &str,
    allow_bg_completions: bool,
    agent_visible: bool,
    cap_text: bool,
) {
    finalize_prefix(
        response,
        ctx,
        session_id,
        attach_command,
        allow_bg_completions,
    );
    if agent_visible {
        append_cancelled_call_notices(response, text, ctx, session_id);
    }
    if let Some(line) = finalize_status(response, ctx, session_id, attach_command, true) {
        append_trailing_line(text, &line);
    }
    if cap_text {
        crate::tool_output::cap(ctx, session_id, attach_command, response, text);
    }
}

fn acknowledge_terminal_bash_reply(
    response: &Response,
    ctx: &AppContext,
    session_id: &str,
    command: &str,
) {
    let registry = ctx.bash_background();
    if matches!(command, "bash_status" | "bash_kill") {
        // Status and kill may consume awaited results, but leave ordinary completion notices queued.
        if let Some(task_id) = terminal_bash_task_id(response) {
            registry.ack_awaited_terminal_reply(task_id, session_id);
        }
    } else if let Some(task_id) = inline_terminal_bash_task_id(response, command) {
        if command == "bash_watch" {
            if !registry.ack_awaited_terminal_reply(task_id, session_id) {
                registry.ack_terminal_watch_reply(task_id, session_id);
            }
        } else {
            registry.ack_terminal_result_for_session(task_id, session_id);
        }
    }
}

/// Match the bridge's `observeBackgroundReply`: a terminal `bash` or `powershell`
/// reply with a string `output_preview`, or a terminal `bash_watch` from the
/// task's session, delivers the result inline. A launch without `output_preview`
/// or a `bash_status` poll leaves the completion available for notification.
fn inline_terminal_bash_task_id<'a>(response: &'a Response, command: &str) -> Option<&'a str> {
    let launches_shell = matches!(command, "bash" | "powershell");
    if !(launches_shell || command == "bash_watch") {
        return None;
    }
    // A fast background child can exit before its launch reply is built. That
    // reply has a terminal status but only launch guidance in `output`; only a
    // foreground result includes the command's `output_preview`. Acknowledging
    // launch guidance would discard a queued completion or suppress its later
    // publication, even though the caller has not received the result. A
    // refusal is the whole result, and its reply has no `output_preview`.
    if launches_shell
        && !is_runon_refusal(response)
        && !response
            .data
            .get("output_preview")
            .is_some_and(Value::is_string)
    {
        return None;
    }
    terminal_bash_task_id(response)
}

/// Keep the hint on the reply that delivers the result, not in the saved
/// command output or the status snapshots of the same task.
pub fn append_bash_conflict_hint(
    text: &mut String,
    response: &Response,
    registry: &crate::bash_background::registry::BgTaskRegistry,
    session_id: &str,
    command: &str,
    tool: Option<&str>,
) {
    let Some(tool) = tool else { return };
    if matches!(command, "bash" | "bash_watch")
        && response.data["exit_code"]
            .as_i64()
            .is_some_and(|code| code != 0)
        && inline_terminal_bash_task_id(response, command)
            .is_some_and(|id| registry.take_git_conflict_hint(id, session_id))
    {
        crate::bash_background::conflict_hint::append(text, tool);
    }
}

/// Whether this error reply is itself the refusal of a `runon` task. A task
/// refused after its launch reply was sent does not match: that reply carries
/// no refusal, so the caller still has to be told.
fn is_runon_refusal(response: &Response) -> bool {
    !response.success
        && response.data["code"]
            .as_str()
            .is_some_and(crate::bash_background::registry::RemoteRefusal::is_code)
}

/// The finished task whose result this reply carries: a success with a final
/// status, or the refusal of a `runon` task.
pub fn terminal_bash_task_id(response: &Response) -> Option<&str> {
    if !(response.success || is_runon_refusal(response))
        || !response
            .data
            .get("status")
            .and_then(Value::as_str)
            .is_some_and(|status| {
                matches!(
                    status,
                    "completed" | "failed" | "killed" | "timed_out" | "fate_unknown"
                )
            })
    {
        return None;
    }
    response.data.get("task_id").and_then(Value::as_str)
}

/// An agent-visible reply names tasks the session has not heard about: commands
/// still running after their waiting call was cancelled, and commands stopped
/// by an owner cancellation. The registry supplies the appropriate status for each.
pub(crate) fn append_cancelled_call_notices(
    response: &mut Response,
    text: &mut String,
    ctx: &AppContext,
    session_id: &str,
) {
    // An internal access ask is held for consent and replaced by a later tool reply.
    if response.data.get("code").and_then(Value::as_str)
        == Some(crate::access_policy::ACCESS_ASK_REQUIRED)
        || response.notices.cancelled_calls.is_some()
    {
        return;
    }
    let receipt = ctx
        .bash_background()
        .reserve_cancelled_call_notices(session_id);
    if receipt.lines().next().is_some() {
        for line in receipt.lines() {
            append_trailing_line(text, line);
        }
        response.notices.cancelled_calls = Some(std::sync::Arc::new(receipt));
    }
}

use crate::shell_format::append_trailing_line;

pub enum DispatchOutcome {
    Immediate(Response),
    Deferred(PendingResponse),
}

pub type PendingResponsePoll = Box<dyn FnMut(&AppContext) -> Option<Response> + Send>;
pub type PendingResponseShutdown = Box<dyn FnMut(&AppContext) -> Response + Send>;

#[cfg(test)]
pub(crate) use crate::pending_response::DeferredResponseWake;
pub use crate::pending_response::{
    pending_response_channel, PendingResponseReceiver, PendingResponseSender,
};

/// Deferred responses must choose a readiness mechanism: a wake-bound channel,
/// or periodic polling for state/deadline-based producers. A raw struct literal
/// cannot silently opt out of both mechanisms.
///
/// ```compile_fail
/// use aft_tools::response_finalize::PendingResponse;
/// let _pending = PendingResponse {
///     request_id: "unwoken".into(),
///     session_id: "session".into(),
///     attach_command: "read".into(),
///     poll: Box::new(|_| None),
///     cancellation: None,
///     on_shutdown: None,
///     poll_interval: None,
/// };
/// ```
pub struct PendingResponse {
    pub request_id: String,
    pub session_id: String,
    pub attach_command: String,
    pub poll: PendingResponsePoll,
    /// Cancellation shared with work that continued after its executor setup
    /// job returned. Registry replacement and transport shutdown signal it
    /// before removing the pending entry.
    pub cancellation: Option<crate::executor::JobCancellation>,
    /// Optional terminal response emitted before this entry is removed during
    /// shutdown. Long-running inspect uses this to avoid silently dropping its
    /// only agent-visible terminal frame.
    pub on_shutdown: Option<PendingResponseShutdown>,
    poll_interval: Option<std::time::Duration>,
    admitted_config: Option<std::sync::Arc<crate::config::Config>>,
    holds_validation_barrier: bool,
}

impl PendingResponse {
    /// For state-based waits that can resolve on a deadline without any producer
    /// sending a value. The transport must retain this timer even when idle.
    pub fn polling(
        request_id: String,
        session_id: String,
        attach_command: String,
        poll: PendingResponsePoll,
    ) -> Self {
        Self {
            request_id,
            session_id,
            attach_command,
            poll,
            cancellation: None,
            on_shutdown: None,
            poll_interval: Some(std::time::Duration::from_millis(100)),
            admitted_config: None,
            holds_validation_barrier: false,
        }
    }

    /// Channel-backed producers cannot forget the completion wake: only the
    /// receiver paired with a wake-bound sender can select completion-only polling.
    pub fn from_receiver<T: Send + 'static>(
        request_id: String,
        session_id: String,
        attach_command: String,
        receiver: PendingResponseReceiver<T>,
        mut poll: impl FnMut(&AppContext, Result<T, std::sync::mpsc::TryRecvError>) -> Option<Response>
            + Send
            + 'static,
    ) -> Self {
        // Standalone callers and callers without an admitted connection scope
        // cannot publish this wake. Fail safe with a timer rather than trusting
        // a channel whose sender has no transport to notify.
        let poll_interval =
            (!receiver.wake_installed).then_some(std::time::Duration::from_millis(100));
        Self {
            request_id,
            session_id,
            attach_command,
            poll: Box::new(move |ctx| poll(ctx, receiver.try_recv())),
            cancellation: None,
            on_shutdown: None,
            poll_interval,
            admitted_config: None,
            holds_validation_barrier: false,
        }
    }

    pub fn with_cancellation(mut self, cancellation: crate::executor::JobCancellation) -> Self {
        self.cancellation = Some(cancellation);
        self
    }

    /// Retain the admission snapshot for response polling and finalization.
    pub fn with_admitted_config(mut self, config: std::sync::Arc<crate::config::Config>) -> Self {
        self.admitted_config = Some(config);
        self
    }

    pub fn with_shutdown(mut self, on_shutdown: PendingResponseShutdown) -> Self {
        self.on_shutdown = Some(on_shutdown);
        self
    }

    /// Keep later standalone writes queued until this edit's checker finishes.
    pub fn with_validation_barrier(mut self) -> Self {
        self.holds_validation_barrier = true;
        self
    }

    pub fn holds_validation_barrier(&self) -> bool {
        self.holds_validation_barrier
    }

    /// A channel-backed request may also need an independent overall deadline.
    pub fn with_poll_interval(mut self, interval: std::time::Duration) -> Self {
        assert!(
            !interval.is_zero(),
            "pending response poll interval must be positive"
        );
        self.poll_interval = Some(interval);
        self
    }

    pub fn poll_interval(&self) -> Option<std::time::Duration> {
        self.poll_interval
    }
}

pub struct ResolvedPending {
    pub response: Response,
    pub session_id: String,
    pub attach_command: String,
}

#[derive(Default)]
pub struct PendingResponses {
    entries: Vec<PendingResponse>,
}

impl PendingResponses {
    /// IDs are unique across sessions while pending on one standalone connection.
    /// Rejected work stays owned by the caller; the original slot is untouched.
    pub fn register(&mut self, pending: PendingResponse) -> Result<(), Box<PendingResponse>> {
        if self.contains(&pending.request_id) {
            return Err(Box::new(pending));
        }
        self.entries.push(pending);
        Ok(())
    }

    /// Signal cooperative cancellation without removing the response slot.
    /// The worker owns the terminal response and resolves it through `poll_ready`.
    pub fn cancel_request(&mut self, request_id: &str) -> bool {
        let Some(entry) = self
            .entries
            .iter()
            .find(|entry| entry.request_id == request_id)
        else {
            return false;
        };
        let Some(cancellation) = &entry.cancellation else {
            return false;
        };
        cancellation.request_cancel();
        true
    }

    pub fn poll_ready(&mut self, ctx: &AppContext) -> Vec<ResolvedPending> {
        let mut ready = Vec::new();
        let mut waiting = Vec::with_capacity(self.entries.len());

        for mut pending in self.entries.drain(..) {
            if let Some(response) = (pending.poll)(ctx) {
                ready.push(ResolvedPending {
                    response,
                    session_id: pending.session_id,
                    attach_command: pending.attach_command,
                });
            } else {
                waiting.push(pending);
            }
        }

        self.entries = waiting;
        ready
    }

    /// Resolve each ready response within its admission pin. Unvisited entries
    /// stay registered if delivery fails, rather than being lost with a batch.
    pub fn poll_ready_with<E>(
        &mut self,
        ctx: &AppContext,
        mut deliver: impl FnMut(ResolvedPending) -> Result<(), E>,
    ) -> Result<usize, E> {
        let mut delivered = 0;
        let mut index = 0;
        while index < self.entries.len() {
            let entry = &mut self.entries[index];
            let _pin = entry
                .admitted_config
                .as_ref()
                .map(|config| ctx.pin_config_to(std::sync::Arc::clone(config)));
            if let Some(response) = (entry.poll)(ctx) {
                let pending = self.entries.remove(index);
                deliver(ResolvedPending {
                    response,
                    session_id: pending.session_id,
                    attach_command: pending.attach_command,
                })?;
                delivered += 1;
            } else {
                index += 1;
            }
        }
        Ok(delivered)
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// True while a response for `request_id` is still registered (not yet
    /// resolved by `poll_ready` or drained at shutdown).
    pub fn contains(&self, request_id: &str) -> bool {
        self.entries
            .iter()
            .any(|entry| entry.request_id == request_id)
    }

    /// Cancellation-only cleanup after the transport is no longer writable.
    /// Use `drain_on_shutdown_delivering` to account for terminal replies.
    pub fn drain_on_shutdown(&mut self) {
        for pending in self.entries.drain(..) {
            if let Some(cancellation) = &pending.cancellation {
                cancellation.request_cancel();
            }
        }
    }

    /// Resolve every shutdown entry, using a fallback cancellation reply
    /// when a producer has not supplied its own shutdown terminal.
    pub fn drain_on_shutdown_with(&mut self, ctx: &AppContext) -> Vec<ResolvedPending> {
        let mut resolved = Vec::new();
        self.drain_on_shutdown_delivering(ctx, |response| resolved.push(response));
        resolved
    }

    /// Deliver shutdown terminals while the request's admission snapshot is pinned.
    pub fn drain_on_shutdown_delivering(
        &mut self,
        ctx: &AppContext,
        mut deliver: impl FnMut(ResolvedPending),
    ) {
        for mut pending in self.entries.drain(..) {
            let _pin = pending
                .admitted_config
                .as_ref()
                .map(|config| ctx.pin_config_to(std::sync::Arc::clone(config)));
            if let Some(cancellation) = &pending.cancellation {
                cancellation.request_cancel();
            }
            let response = if let Some(shutdown) = pending.on_shutdown.as_mut() {
                shutdown(ctx)
            } else {
                Response::error(
                    &pending.request_id,
                    "request_cancelled",
                    "request cancelled because the connection is shutting down",
                )
            };
            deliver(ResolvedPending {
                response,
                session_id: pending.session_id,
                attach_command: pending.attach_command,
            });
        }
    }
}

pub fn attach_bg_completions(
    response: &mut Response,
    ctx: &AppContext,
    session_id: &str,
    command: &str,
) {
    if matches!(
        command,
        "configure"
            | "bash_abort_inflight"
            | "bash_status"
            | "bash_write"
            | "bash_promote"
            | "bash_wait_detach"
            | "bash_regex_match"
            | "bash_artifact_owned"
            | "outside_grant_covers"
            | "bash_owned_tasks"
            | "bash_drain_completions"
            | "bash_notify"
            | "bash_unnotify"
            | "bash_ack_completions"
    ) {
        return;
    }
    if !ctx
        .bash_background()
        .has_completions_for_session(Some(session_id))
    {
        return;
    }
    let completions = ctx
        .bash_background()
        .drain_completions_for_session(Some(session_id));
    if completions.is_empty() {
        return;
    }
    let value = serde_json::json!(completions);
    match response.data.as_object_mut() {
        Some(data) => {
            data.insert("bg_completions".to_string(), value);
        }
        None => {
            response.data = serde_json::json!({ "bg_completions": value });
        }
    }
}

/// Renders the agent-facing bar from the omission-preserving values. A category with no
/// trustworthy value yet shows `?` (as the OpenCode footer does) rather than a clean `0`.
/// The bar has no dead-code, unused-export or duplicate counts: those analyses run only
/// when an agent calls `aft_inspect`, so a background count would be stale after any edit.
fn agent_status_bar(values: &crate::context::StatusBarCountValues) -> String {
    let count = |value: Option<usize>, category: &str| -> String {
        if values.disabled_categories.contains(&category) {
            "○".to_string()
        } else {
            value.map_or_else(|| "?".to_string(), |value| value.to_string())
        }
    };
    format!(
        "[AFT E{} W{} | T{}]",
        count(values.errors, "diagnostics"),
        count(values.warnings, "diagnostics"),
        count(values.todos, "todos")
    )
}

fn finalize_status(
    response: &mut Response,
    ctx: &AppContext,
    session_id: &str,
    attach_command: &str,
    has_text: bool,
) -> Option<String> {
    // Cross-root indexed searches suppress status. Remove the private marker so it cannot
    // appear in a response envelope.
    if response
        .data
        .as_object_mut()
        .and_then(|data| data.remove("_aft_suppress_status_bar"))
        .is_some()
    {
        return None;
    }

    let append_bar = has_text && !is_excluded_finalization_command(attach_command);
    let update_runner = aft_base::runner_status_state::has_bound_session(session_id);
    if !append_bar && !update_runner {
        return None;
    }
    // Sample once for both the tool result and the runner's bus status. If the
    // counts are busy, leave the last status and the change gate untouched.
    let values = ctx.try_status_bar_count_values()?;
    if update_runner {
        update_runner_status(session_id, &values);
    }
    if append_bar {
        status_bar_line(ctx, session_id, &values)
    } else {
        None
    }
}

fn update_runner_status(session_id: &str, values: &crate::context::StatusBarCountValues) {
    // Runner status uses an empty segment when the counts are incomplete.
    let text = values
        .legacy_projection()
        .map(|counts| {
            format!(
                "AFT E{} W{} | T{}",
                counts.errors, counts.warnings, counts.todos
            )
        })
        .unwrap_or_default();
    aft_base::runner_status_state::publish(session_id, &text);
}

/// The status-bar line to append to agent-visible text, if any. Emitted only when the values
/// changed since the last bar the agent was shown, so an unchanged bar costs no tokens and
/// keeps prompt caches stable.
fn status_bar_line(
    ctx: &AppContext,
    session_id: &str,
    values: &crate::context::StatusBarCountValues,
) -> Option<String> {
    let nothing_known = [values.errors, values.warnings, values.todos]
        .iter()
        .all(Option::is_none);
    // The bar renders only E/W/T values and whether diagnostics or TODOs are disabled. Gate on those
    // same fields so internal diagnostic state changes cannot re-emit identical text.
    let gate_values = crate::context::StatusBarCountValues {
        disabled_categories: values
            .disabled_categories
            .iter()
            .copied()
            .filter(|category| matches!(*category, "diagnostics" | "todos"))
            .collect(),
        errors: values.errors,
        warnings: values.warnings,
        todos: values.todos,
        ..Default::default()
    };
    if nothing_known || !ctx.should_emit_status_bar_for_session(session_id, &gate_values) {
        return None;
    }
    Some(agent_status_bar(&gate_values))
}

fn finalize_prefix(
    response: &mut Response,
    ctx: &AppContext,
    session_id: &str,
    attach_command: &str,
    allow_bg_completions: bool,
) {
    acknowledge_terminal_bash_reply(response, ctx, session_id, attach_command);
    drop(std::mem::take(&mut response.notices.terminal_watch));
    // Dispatch attaches these before tool text is rendered. Direct protocol
    // callers also need them; attachment is idempotent for the pinned outcome.
    if allow_bg_completions {
        attach_bg_completions(response, ctx, session_id, attach_command);
    }
}

/// The exclusive serialized size limit for a tool result.
pub const MAX_RESULT_BYTES: usize = cortexkit_role_tool_provider::result::MAX_RESULT_BYTES;
pub(crate) const TOO_LARGE_SENTENCE: &str =
    "reply too large to send ({size} MiB, limit 3 MiB); {action}";

/// Create the standard reply for a tool result that exceeds the wire limit.
pub fn too_large(id: &str, size: usize, action: &str) -> Response {
    let message = TOO_LARGE_SENTENCE
        .replace("{size}", &format!("{:.2}", size as f64 / (1024.0 * 1024.0)))
        .replace("{action}", action);
    Response::error(id, "response_too_large", message)
}

const PDF_RENDER_RECOVERY: &str =
    "Render its pages to images (for example with pdftoppm or PDFKit) and read those.";

/// Explain that a route with text and image content blocks cannot deliver a PDF.
pub fn pdf_not_shown(id: &str, byte_size: usize) -> Response {
    Response::success(
        id,
        serde_json::json!({
            "attachments": [],
            "content": format!("PDF not shown: this chat can't receive PDF attachments. {PDF_RENDER_RECOVERY}"),
            "complete": false,
            "byte_size": byte_size,
        }),
    )
}

pub fn pdf_too_large_message(byte_size: usize) -> String {
    format!(
        "PDF not shown: it is too large to send ({:.1} MiB, limit 3 MiB). {PDF_RENDER_RECOVERY}",
        byte_size as f64 / (1024.0 * 1024.0)
    )
}

/// Refuse an oversized PDF with recovery that works for a document rather than text.
pub fn pdf_too_large(id: &str, byte_size: usize) -> Response {
    Response::error(id, "response_too_large", pdf_too_large_message(byte_size))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::{
        agent_status_bar, finalize_response_with_bg_completions, finalize_tool_response,
        update_runner_status, PendingResponse, PendingResponses,
    };
    use crate::config::Config;
    use crate::context::{AppContext, StatusBarCountValues};
    use crate::harness::Harness;
    use crate::parser::TreeSitterProvider;
    use crate::protocol::Response;

    #[test]
    fn identical_replies_stay_byte_identical_after_escalation() {
        use crate::run_tool_call::RepeatObservation;
        use serde_json::json;
        use std::time::{Duration, Instant};

        let ctx = standalone_ctx();
        let args = json!({"path":"fixture"});
        let start = Instant::now();
        let reply = |index: u64| {
            let mut text = "unchanged file contents".to_owned();
            let mut response = Response::success("read", json!({"text": text}));
            RepeatObservation::for_agent_call("repeat", "read", &args, false, true, true)
                .unwrap()
                .observe_at(
                    &ctx,
                    &mut response,
                    &mut text,
                    start + Duration::from_secs(index * 16),
                );
            text
        };

        let replies: Vec<_> = (0..8).map(reply).collect();
        assert_eq!(replies[1], "unchanged file contents");
        assert!(!replies[4].contains("Stop now"));
        assert!(replies[5].contains("Stop now: make no further call with these arguments."));
        assert_eq!(replies[6], replies[7]);
        assert_eq!(replies[5], replies[6]);
        assert!(replies[2].contains("This call has returned the same output several times in a row; it is not returning anything new."));
    }

    #[test]
    fn powershell_terminal_reply_is_acknowledged_only_with_inline_output() {
        use super::inline_terminal_bash_task_id;

        let mut reply = Response::success(
            "shell",
            serde_json::json!({"task_id": "task", "status": "completed", "output": "guidance"}),
        );
        assert_eq!(inline_terminal_bash_task_id(&reply, "powershell"), None);
        reply.data["output_preview"] = serde_json::json!("");
        assert_eq!(
            inline_terminal_bash_task_id(&reply, "powershell"),
            Some("task")
        );
        reply.data["status"] = serde_json::json!("running");
        assert_eq!(inline_terminal_bash_task_id(&reply, "powershell"), None);
    }

    #[test]
    fn duplicate_registration_preserves_original_response_and_cancellation() {
        let ctx = standalone_ctx();
        let original_cancel = crate::executor::JobCancellation::new();
        let mut pending = PendingResponses::default();
        pending
            .register(
                PendingResponse::polling(
                    "same".into(),
                    "first".into(),
                    "read".into(),
                    Box::new(|_| {
                        Some(Response::success(
                            "same",
                            serde_json::json!({"owner":"original"}),
                        ))
                    }),
                )
                .with_cancellation(original_cancel.clone()),
            )
            .unwrap_or_else(|_| panic!("pending request id must be unique"));
        assert!(pending
            .register(PendingResponse::polling(
                "same".into(),
                "second".into(),
                "read".into(),
                Box::new(|_| Some(Response::success(
                    "same",
                    serde_json::json!({"owner":"replacement"})
                )))
            ))
            .is_err());
        assert!(
            !original_cancel.cancel_requested_before_commit(),
            "duplicate must not cancel the original work"
        );
        let ready = pending.poll_ready(&ctx);
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].response.data["owner"], "original");
    }

    #[test]
    fn shutdown_without_callback_has_one_correlated_terminal_and_cancels_first() {
        let ctx = standalone_ctx();
        let cancellation = crate::executor::JobCancellation::new();
        let mut pending = PendingResponses::default();
        pending
            .register(
                PendingResponse::polling(
                    "fallback".into(),
                    "session".into(),
                    "read".into(),
                    Box::new(|_| None),
                )
                .with_cancellation(cancellation.clone())
                .with_admitted_config(ctx.config()),
            )
            .unwrap_or_else(|_| panic!("pending request id must be unique"));
        ctx.update_config(|config| {
            config.file_access.outside_project = aft_base::config::OutsideProject::Refuse
        });
        let mut delivered = Vec::new();
        pending.drain_on_shutdown_delivering(&ctx, |resolved| {
            assert!(cancellation.cancel_requested_before_commit());
            assert!(
                ctx.config().file_access.outside_project
                    == aft_base::config::OutsideProject::AskToChange,
                "shutdown finalization must retain admission config"
            );
            delivered.push(resolved);
        });
        assert_eq!(delivered.len(), 1);
        assert_eq!(delivered[0].response.id, "fallback");
        assert_eq!(delivered[0].response.data["code"], "request_cancelled");
        assert!(pending.is_empty());
        pending.drain_on_shutdown_delivering(&ctx, |_| panic!("terminal delivered twice"));
    }

    #[test]
    fn pending_response_channel_without_connection_scope_retains_timer() {
        let (_sender, receiver) = super::pending_response_channel::<Response>();
        let pending = PendingResponse::from_receiver(
            "unscoped".into(),
            "session".into(),
            "read".into(),
            receiver,
            |_, completion| completion.ok(),
        );
        assert_eq!(
            pending.poll_interval(),
            Some(std::time::Duration::from_millis(100))
        );
        let wake = super::DeferredResponseWake::default();
        let (_sender, receiver) = {
            let _scope = wake.install();
            super::pending_response_channel::<Response>()
        };
        let pending = PendingResponse::from_receiver(
            "scoped".into(),
            "session".into(),
            "read".into(),
            receiver,
            |_, completion| completion.ok(),
        );
        assert!(
            pending.poll_interval().is_none(),
            "admitted channel producers stay completion-only"
        );
    }

    #[tokio::test]
    async fn pending_response_channel_wakes_after_producer_disconnect() {
        let wake = super::DeferredResponseWake::default();
        let (sender, receiver) = {
            let _scope = wake.install();
            super::pending_response_channel::<Response>()
        };
        std::thread::spawn(move || drop(sender));
        tokio::time::timeout(std::time::Duration::from_secs(30), wake.notified())
            .await
            .expect("disconnected producer wake");
        assert_eq!(wake.generation(), 1);
        assert!(matches!(
            receiver.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Disconnected)
        ));
    }

    #[test]
    fn agent_bar_marks_missing_categories_instead_of_zeroing_them() {
        let values = StatusBarCountValues {
            errors: None,
            warnings: Some(0),
            todos: None,
            disabled_categories: Vec::new(),
            ..Default::default()
        };
        assert_eq!(agent_status_bar(&values), "[AFT E? W0 | T?]");
    }

    /// The whole-repository analyses run only inside `aft_inspect`, so the bar
    /// carries no dead-code, unused-export or duplicate segment and no `~`
    /// staleness marker for them, even when a category is switched off.
    #[test]
    fn agent_bar_has_no_whole_repository_segment() {
        let values = StatusBarCountValues {
            errors: Some(1),
            warnings: Some(2),
            todos: Some(3),
            disabled_categories: vec!["dead_code", "duplicates"],
            ..Default::default()
        };
        assert_eq!(agent_status_bar(&values), "[AFT E1 W2 | T3]");
    }

    fn standalone_ctx() -> AppContext {
        let ctx = crate::test_context(
            Box::new(TreeSitterProvider::new()),
            Config {
                project_root: Some(PathBuf::from("/tmp/project")),
                ..Config::default()
            },
        );
        ctx.set_harness(Harness::Opencode);
        ctx
    }

    #[test]
    fn bar_is_appended_to_text_only_on_change_and_never_to_textless_responses() {
        let ctx = standalone_ctx();
        ctx.update_status_bar_todos(Some(4));

        let mut textless = Response::success("plumbing", serde_json::json!({}));
        finalize_response_with_bg_completions(&mut textless, &ctx, "s", "read", false);
        assert_eq!(
            textless.data,
            serde_json::json!({}),
            "no text, no bar, no sidecar"
        );

        let mut first = String::from("file contents");
        let mut response = Response::success("first", serde_json::json!({}));
        finalize_tool_response(&mut response, &mut first, &ctx, "s", "read", false);
        assert_eq!(first, "file contents\n\n[AFT E? W? | T4]");

        let mut unchanged = String::from("file contents");
        finalize_tool_response(&mut response, &mut unchanged, &ctx, "s", "read", false);
        assert_eq!(unchanged, "file contents");

        let mut excluded = String::from("drained");
        ctx.update_status_bar_todos(Some(9));
        finalize_tool_response(
            &mut response,
            &mut excluded,
            &ctx,
            "s",
            "bash_drain_completions",
            false,
        );
        assert_eq!(excluded, "drained", "plumbing never consumes the change");

        let mut standalone =
            Response::success("standalone", serde_json::json!({ "text": "listing\n" }));
        finalize_response_with_bg_completions(&mut standalone, &ctx, "s", "glob", false);
        assert_eq!(standalone.data["text"], "listing\n\n[AFT E? W? | T9]");
    }

    #[test]
    fn readiness_only_change_does_not_repeat_identical_bar() {
        let ctx = standalone_ctx();
        let held_walk = ctx.hold_project_applicability_walks_for_test();
        ctx.set_config(ctx.config().as_ref().clone());
        assert!(ctx.project_applicability_walk_running());
        ctx.update_status_bar_todos(Some(21));
        let before = ctx.status_bar_count_values();
        assert_eq!(
            before.diagnostics_reason,
            Some("applicability_walk_running")
        );

        let mut first = String::from("file contents");
        let mut response = Response::success("first", serde_json::json!({}));
        finalize_tool_response(&mut response, &mut first, &ctx, "s", "read", false);
        assert_eq!(first, "file contents\n\n[AFT E? W? | T21]");

        drop(held_walk);
        assert!(ctx.wait_for_project_applicability(std::time::Duration::from_secs(30)));
        let after = ctx.status_bar_count_values();
        assert_ne!(before, after, "the readiness transition must occur");
        assert_eq!(
            agent_status_bar(&before),
            agent_status_bar(&after),
            "this transition changes metadata, not the rendered counts"
        );

        let mut unchanged = String::from("file contents");
        finalize_tool_response(&mut response, &mut unchanged, &ctx, "s", "read", false);
        assert_eq!(
            unchanged, "file contents",
            "readiness metadata must not re-arm an identical bar: before={before:?}, after={after:?}"
        );
    }

    #[test]
    fn status_bar_deduplicates_per_session() {
        let ctx = standalone_ctx();
        ctx.update_status_bar_todos(Some(4));
        for session in ["first", "second"] {
            let mut response = Response::success("bar", serde_json::json!({}));
            let mut text = "contents".to_string();
            finalize_tool_response(&mut response, &mut text, &ctx, session, "read", false);
            assert!(text.contains("[AFT"), "first bar for {session}");
            let mut repeat = "contents".to_string();
            finalize_tool_response(&mut response, &mut repeat, &ctx, session, "read", false);
            assert_eq!(repeat, "contents");
        }
    }

    #[test]
    fn runner_status_and_agent_bar_share_one_count_sample() {
        use aft_base::runner_status_state::{route_bound, route_unbound, segment_for_test};
        const SESSION: &str = "response-finalize:runner-counts";
        route_bound(1, SESSION);
        let ctx = standalone_ctx();
        ctx.update_status_bar_todos(Some(4));
        aft_engine::test_bridge::display_data::context::STATUS_COUNT_PROBES
            .with(|count| count.set(0));
        let mut response = Response::success("counts", serde_json::json!({}));
        let mut text = "contents".to_string();
        finalize_tool_response(&mut response, &mut text, &ctx, SESSION, "read", false);
        let segment = segment_for_test(SESSION).expect("runner status segment");
        route_unbound(1, SESSION);
        assert_eq!(text, "contents\n\n[AFT E? W? | T4]");
        assert_eq!(
            segment.text, "",
            "runner KV uses an empty segment for partial counts"
        );
        assert_eq!(
            aft_engine::test_bridge::display_data::context::STATUS_COUNT_PROBES
                .with(|count| count.get()),
            1
        );
    }

    #[test]
    fn cross_root_marker_suppresses_the_bar_and_is_stripped() {
        let ctx = standalone_ctx();
        ctx.update_status_bar_todos(Some(4));
        let mut response = Response::success(
            "search",
            serde_json::json!({ "text": "hits", "_aft_suppress_status_bar": true }),
        );
        finalize_response_with_bg_completions(&mut response, &ctx, "s", "aft_search", false);
        assert_eq!(response.data, serde_json::json!({ "text": "hits" }));
    }

    #[test]
    fn runner_status_segment_bytes_are_self_labeled() {
        use aft_base::runner_status_state::{route_bound, route_unbound, segment_for_test};
        const SESSION: &str = "response-finalize:runner-segment";
        route_bound(1, SESSION);
        update_runner_status(
            SESSION,
            &StatusBarCountValues {
                errors: Some(2),
                warnings: Some(5),
                todos: Some(8),
                ..Default::default()
            },
        );
        let segment = segment_for_test(SESSION).expect("runner status segment");
        route_unbound(1, SESSION);
        assert_eq!(segment.text, "AFT E2 W5 | T8");
    }

    #[test]
    fn shutdown_delivery_emits_terminal_before_removing_entry() {
        let ctx = crate::test_context(Box::new(TreeSitterProvider::new()), Config::default());
        let mut pending = PendingResponses::default();
        pending
            .register(
                PendingResponse::polling(
                    "inspect-shutdown".to_string(),
                    String::new(),
                    String::new(),
                    Box::new(|_| None),
                )
                .with_shutdown(Box::new(|_| {
                    Response::error("inspect-shutdown", "daemon_shutdown", "shutdown")
                })),
            )
            .unwrap_or_else(|_| panic!("pending request id must be unique"));

        let resolved = pending.drain_on_shutdown_with(&ctx);
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].response.id, "inspect-shutdown");
        assert!(pending.is_empty());
    }
}

pub const WATCHER_PENDING_NOTICE: &str = "Watcher changes pending: indexed or cached results may omit unapplied file changes. Retry after maintenance catches up; a missing result is not evidence of absence.";
pub(crate) const WATCHER_UNAVAILABLE_NOTICE: &str =
    "AFT can't watch this folder right now, so changes made outside AFT may be missing here.";

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum WatcherQueryGap {
    Pending,
    Unavailable,
}

impl WatcherQueryGap {
    fn capture(ctx: &AppContext, pending: bool) -> Option<Self> {
        if ctx.watcher_unavailable_for_query() {
            Some(Self::Unavailable)
        } else {
            pending.then_some(Self::Pending)
        }
    }

    fn details(self) -> (&'static str, &'static str, &'static str) {
        match self {
            Self::Pending => (
                "watcher_pending",
                "file changes not yet applied to indexed or cached producers",
                WATCHER_PENDING_NOTICE,
            ),
            Self::Unavailable => (
                "watcher_unavailable",
                "file watcher unavailable for the project",
                WATCHER_UNAVAILABLE_NOTICE,
            ),
        }
    }
}

/// Capture before execution: finishing maintenance cannot make an already
/// computed index-backed answer fresh retroactively. Live disk reads are exempt,
/// and so are `outline` and `zoom`: they parse the file on disk, and the symbol
/// cache they consult is checked against each file's current mtime and size.
pub fn watcher_query_gap(ctx: &AppContext, command: &str) -> Option<WatcherQueryGap> {
    if !is_watcher_query_command(command) {
        return None;
    }
    WatcherQueryGap::capture(ctx, ctx.watcher_query_has_pending_changes())
}

/// Commands whose answers come from indexed or cached producers that the
/// watcher keeps current.
fn is_watcher_query_command(command: &str) -> bool {
    matches!(
        command,
        "grep"
            | "glob"
            | "search"
            | "semantic_search"
            | "inspect"
            | "callgraph"
            | "callers"
            | "call_tree"
            | "impact"
            | "trace_to"
            | "trace_to_symbol"
            | "trace_data"
    )
}

/// Commands answered from the call graph.
fn is_callgraph_command(command: &str) -> bool {
    matches!(
        command,
        "callgraph"
            | "callers"
            | "call_tree"
            | "impact"
            | "trace_to"
            | "trace_to_symbol"
            | "trace_data"
    )
}

/// Two values captured together before a command runs, because a refresh that
/// lands while the answer is computed does not make that answer current:
/// whether the watcher has a gap (as [`watcher_query_gap`] reports),
/// and the files the call graph has not applied yet (`None` for
/// commands not answered from the call graph and when nothing is pending).
///
/// One pass reads each stage a changed file travels (the watcher thread's
/// flush window, then the dispatch channel and drain, then the refresh
/// worker) before the stage it moves to next; see
/// `AppContext::pending_changes_for_query`. Computing the two values
/// separately would read the dispatch channel first and the flush window
/// second. A flush between those reads moves the file out of the flush
/// window into the channel after the channel was read, so neither read would
/// see it.
pub fn query_pending(
    ctx: &AppContext,
    command: &str,
) -> (
    Option<WatcherQueryGap>,
    Option<crate::context::CallgraphUnappliedChanges>,
) {
    let watcher_command = is_watcher_query_command(command);
    let callgraph_command = is_callgraph_command(command);
    if !watcher_command && !callgraph_command {
        return (None, None);
    }
    let pending = ctx.pending_changes_for_query(callgraph_command);
    (
        if watcher_command {
            WatcherQueryGap::capture(ctx, pending.watcher)
        } else {
            None
        },
        Some(pending.callgraph).filter(|changes| callgraph_command && !changes.is_empty()),
    )
}

/// Above this many files of one kind, a call-graph answer reports how many
/// files are pending in a single gap instead of one gap per file, so a branch
/// switch that touches thousands of files does not bury the answer.
const NAMED_PENDING_FILE_LIMIT: usize = 20;

const VIEW_PENDING_REASON: &str = "callgraph changes not yet installed";
const STORE_PENDING_REASON: &str = "file changes not yet applied to the call graph";

/// Mark a successful call-graph answer as incomplete while edits it may not
/// reflect are still being applied, naming the files. Views report through
/// the same `view_pending` gap the per-checkout query wait uses.
pub fn attach_callgraph_pending_gaps(
    response: &mut Response,
    pending: Option<&crate::context::CallgraphUnappliedChanges>,
) {
    attach_admitted_callgraph_pending_gaps(response, pending, &|_| true);
}

/// [`attach_callgraph_pending_gaps`] for a request's answer: a pending file
/// the request may not read is neither named nor counted. A group with more
/// readable files than can be named is reported by its kind alone.
pub fn attach_request_callgraph_pending_gaps(
    response: &mut Response,
    pending: Option<&crate::context::CallgraphUnappliedChanges>,
    ctx: &AppContext,
    req_id: &str,
    session: &str,
) {
    attach_admitted_callgraph_pending_gaps(response, pending, &|path| {
        crate::commands::data_callgraph::pending_path_admits(ctx, req_id, session, path)
    });
}

fn attach_admitted_callgraph_pending_gaps(
    response: &mut Response,
    pending: Option<&crate::context::CallgraphUnappliedChanges>,
    admits: &dyn Fn(&str) -> bool,
) {
    let Some(pending) = pending else {
        return;
    };
    if !response.success || response.notices.side_copy_callgraph {
        return;
    }
    let mut pending = pending.clone();
    // Filter before choosing names or the kind alone, so that choice depends
    // only on files the request may read. Stop once the group is too large
    // to name: the rest is not needed.
    for paths in [&mut pending.view_paths, &mut pending.store_paths] {
        let mut kept = std::collections::BTreeSet::new();
        for path in std::mem::take(paths) {
            if admits(&path) {
                kept.insert(path);
                if kept.len() > NAMED_PENDING_FILE_LIMIT {
                    break;
                }
            }
        }
        *paths = kept;
    }
    if pending.is_empty() {
        return;
    }
    let Some(data) = response.data.as_object_mut() else {
        return;
    };
    data.insert("complete".into(), Value::Bool(false));
    let mut added = Vec::new();
    for (kind, reason, paths) in [
        ("view_pending", VIEW_PENDING_REASON, &pending.view_paths),
        (
            "callgraph_pending",
            STORE_PENDING_REASON,
            &pending.store_paths,
        ),
    ] {
        if paths.len() > NAMED_PENDING_FILE_LIMIT {
            // No size: the group may hold files the request may not read,
            // and its size, watched across answers, would show how many of
            // those changed and when.
            added.push(serde_json::json!({"kind": kind, "reason": reason}));
        } else {
            added.extend(
                paths
                    .iter()
                    .map(|path| serde_json::json!({"kind": kind, "path": path, "reason": reason})),
            );
        }
    }
    if pending.whole_checkout {
        added.push(serde_json::json!({
            "kind": "view_pending",
            "reason": "checkout changes not yet installed in the call graph",
        }));
    }
    if pending.whole_store {
        added.push(serde_json::json!({
            "kind": "callgraph_pending",
            "reason": STORE_PENDING_REASON,
        }));
    }
    let gaps = data
        .entry("gaps")
        .or_insert_with(|| Value::Array(Vec::new()));
    if let Some(gaps) = gaps.as_array_mut() {
        for gap in added {
            if !gaps.contains(&gap) {
                gaps.push(gap);
            }
        }
    }
}

/// The line a rendered call-graph answer carries while edits are pending,
/// built from the gaps [`attach_callgraph_pending_gaps`] and the per-checkout
/// query wait attach.
pub(crate) fn append_callgraph_pending_notice(text: &mut String, response: &Response) {
    if let Some(notice) = callgraph_pending_notice(response) {
        if !text.contains(&notice) {
            append_trailing_line(text, &notice);
        }
    }
}

fn callgraph_pending_notice(response: &Response) -> Option<String> {
    let gaps = response.data.get("gaps")?.as_array()?;
    let mut named = Vec::new();
    let mut counted = 0u64;
    let mut whole_checkout = false;
    for gap in gaps {
        if !matches!(
            gap.get("kind").and_then(Value::as_str),
            Some("view_pending" | "callgraph_pending")
        ) {
            continue;
        }
        if let Some(path) = gap.get("path").and_then(Value::as_str) {
            if !named.contains(&path) {
                named.push(path);
            }
        } else if let Some(files) = gap.get("files").and_then(Value::as_u64) {
            counted += files;
        } else {
            whole_checkout = true;
        }
    }
    let subject = if whole_checkout {
        "this checkout".to_string()
    } else if counted > 0 || named.len() > 3 {
        format!("{} files", counted + named.len() as u64)
    } else if named.is_empty() {
        return None;
    } else {
        named.join(", ")
    };
    Some(format!(
        "Call graph update pending for {subject}: this answer may show calls from before those edits. Retry shortly for the updated graph."
    ))
}

/// [`attach_watcher_gap`] for the recorded replies, which only know changes
/// that wait.
#[cfg(any(test, feature = "test-support"))]
pub fn attach_watcher_query_gap(response: &mut Response, pending: bool) {
    attach_watcher_gap(response, pending.then_some(WatcherQueryGap::Pending));
}

/// Answer from the current view before asking for a quiet comparison. The
/// comparison is not part of this answer, even if it finishes quickly.
#[doc(hidden)]
pub fn finish_watcher_query(
    ctx: &AppContext,
    generation: u64,
    response: &mut Response,
    gap: Option<WatcherQueryGap>,
) {
    attach_watcher_gap(response, gap);
    if gap == Some(WatcherQueryGap::Unavailable) && watcher_gap_applies(response) {
        ctx.compare_unwatched_after_query(generation);
    }
}

fn watcher_gap_applies(response: &Response) -> bool {
    response.success
        && !response.notices.side_copy_callgraph
        && !response.notices.read_from_disk
        && response.data.is_object()
}

pub fn attach_watcher_gap(response: &mut Response, gap: Option<WatcherQueryGap>) {
    let Some(gap) = gap else { return };
    if !watcher_gap_applies(response) {
        return;
    }
    if let Some(data) = response.data.as_object_mut() {
        data.insert("complete".into(), Value::Bool(false));
        let (kind, reason, notice) = gap.details();
        let gap = serde_json::json!({"kind":kind, "reason":reason});
        let gaps = data
            .entry("gaps")
            .or_insert_with(|| Value::Array(Vec::new()));
        if let Some(gaps) = gaps.as_array_mut() {
            if !gaps.contains(&gap) {
                gaps.push(gap);
            }
        }
        if let Some(Value::String(text)) = data.get_mut("text") {
            if !text.contains(notice) {
                append_trailing_line(text, notice);
            }
        }
    }
}

pub(crate) fn append_watcher_query_notice(text: &mut String, response: &Response) {
    let Some(gaps) = response.data.get("gaps").and_then(Value::as_array) else {
        return;
    };
    for gap in [WatcherQueryGap::Pending, WatcherQueryGap::Unavailable] {
        let (kind, _, notice) = gap.details();
        if gaps.iter().any(|gap| gap["kind"] == kind) && !text.contains(notice) {
            append_trailing_line(text, notice);
        }
    }
}

#[cfg(test)]
mod callgraph_pending_tests {
    use super::*;
    use crate::context::CallgraphUnappliedChanges;

    fn pending(view: &[&str], store: &[&str], whole_checkout: bool) -> CallgraphUnappliedChanges {
        CallgraphUnappliedChanges {
            store_paths: store.iter().map(|path| path.to_string()).collect(),
            view_paths: view.iter().map(|path| path.to_string()).collect(),
            whole_checkout,
            whole_store: false,
        }
    }

    fn rendered(response: &Response) -> String {
        let mut text = String::from("tree");
        append_callgraph_pending_notice(&mut text, response);
        text
    }

    #[test]
    fn pending_files_are_named_and_mark_the_answer_incomplete() {
        let mut response = Response::success("cg", serde_json::json!({"children": []}));
        attach_callgraph_pending_gaps(
            &mut response,
            Some(&pending(&["src/view.rs"], &["src/store.rs"], false)),
        );
        assert_eq!(response.data["complete"], false);
        assert_eq!(
            response.data["gaps"],
            serde_json::json!([
                {"kind": "view_pending", "path": "src/view.rs", "reason": VIEW_PENDING_REASON},
                {"kind": "callgraph_pending", "path": "src/store.rs", "reason": STORE_PENDING_REASON},
            ])
        );
        assert!(rendered(&response).ends_with(
            "Call graph update pending for src/view.rs, src/store.rs: this answer may show calls from before those edits. Retry shortly for the updated graph."
        ));
    }

    #[test]
    fn many_pending_files_are_reported_in_one_gap_without_a_count() {
        let paths = (0..=NAMED_PENDING_FILE_LIMIT)
            .map(|index| format!("src/file{index}.rs"))
            .collect::<Vec<_>>();
        let paths = paths.iter().map(String::as_str).collect::<Vec<_>>();
        let mut response = Response::success("cg", serde_json::json!({}));
        attach_callgraph_pending_gaps(&mut response, Some(&pending(&paths, &[], false)));
        assert_eq!(
            response.data["gaps"],
            serde_json::json!([{"kind": "view_pending", "reason": VIEW_PENDING_REASON}])
        );
        assert!(rendered(&response).contains("pending for this checkout:"));
    }

    fn files(count: usize) -> Vec<String> {
        (0..count)
            .map(|index| format!("src/file{index}.rs"))
            .collect()
    }

    /// The gaps a request gets for `readable` pending files plus `denied`
    /// ones it may not read.
    fn request_gaps(readable: &[String], denied: usize) -> Response {
        let denied = (0..denied)
            .map(|index| format!("src/denied{index}.rs"))
            .collect::<Vec<_>>();
        let paths = readable
            .iter()
            .chain(&denied)
            .map(String::as_str)
            .collect::<Vec<_>>();
        let mut response = Response::success("cg", serde_json::json!({}));
        attach_admitted_callgraph_pending_gaps(
            &mut response,
            Some(&pending(&[], &paths, false)),
            &|path| !path.starts_with("src/denied"),
        );
        response
    }

    #[test]
    fn a_request_names_twenty_readable_pending_files_whatever_denied_files_are_pending() {
        // Whether the group is named or reported by kind must not depend on
        // how many denied files are pending.
        let readable = files(NAMED_PENDING_FILE_LIMIT);
        let alone = request_gaps(&readable, 0);
        assert_eq!(
            alone.data["gaps"].as_array().map(Vec::len),
            Some(NAMED_PENDING_FILE_LIMIT)
        );
        for denied in [1, NAMED_PENDING_FILE_LIMIT + 5] {
            assert_eq!(
                request_gaps(&readable, denied).data,
                alone.data,
                "{denied} denied"
            );
        }
    }

    #[test]
    fn a_request_with_only_denied_pending_files_adds_no_gap() {
        let response = request_gaps(&[], NAMED_PENDING_FILE_LIMIT + 1);
        assert_eq!(response.data, serde_json::json!({}));
    }

    #[test]
    fn a_request_reports_a_large_readable_pending_group_by_its_kind() {
        let response = request_gaps(&files(NAMED_PENDING_FILE_LIMIT + 1), 1);
        assert_eq!(response.data["complete"], false);
        assert_eq!(
            response.data["gaps"],
            serde_json::json!([{"kind": "callgraph_pending", "reason": STORE_PENDING_REASON}])
        );
        assert!(rendered(&response).contains("pending for this checkout:"));
    }

    #[test]
    fn a_whole_checkout_publication_is_reported_without_a_path() {
        let mut response = Response::success("cg", serde_json::json!({}));
        attach_callgraph_pending_gaps(&mut response, Some(&pending(&[], &[], true)));
        assert_eq!(response.data["complete"], false);
        assert!(response.data["gaps"][0].get("path").is_none());
        assert!(rendered(&response).contains("pending for this checkout:"));
    }

    #[test]
    fn nothing_pending_or_a_failed_answer_is_left_alone() {
        let mut response = Response::success("cg", serde_json::json!({"children": []}));
        attach_callgraph_pending_gaps(&mut response, None);
        assert_eq!(response.data, serde_json::json!({"children": []}));
        assert_eq!(rendered(&response), "tree");

        let mut failed = Response::error("cg", "symbol_not_found", "missing");
        let before = failed.data.clone();
        attach_callgraph_pending_gaps(&mut failed, Some(&pending(&["a.rs"], &[], false)));
        assert_eq!(failed.data, before);
    }
}

#[cfg(test)]
mod context_tests;

#[cfg(test)]
mod repeat_state_tests;

#[cfg(test)]
#[path = "response_finalize/terminal_watch_ack_tests.rs"]
mod terminal_watch_ack_tests;
