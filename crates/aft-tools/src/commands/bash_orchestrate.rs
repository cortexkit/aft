use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Deserialize;
use serde_json::{json, Value};

use crate::bash_background::registry::remote::{RemotePhase, RemoteProgress};
use crate::bash_background::registry::{BgTaskSnapshot, HardKillDeadline, HardKillSource};
use crate::bash_background::{sandbox_refusal, BashHintNames};
use crate::bash_rewrite::bash_hints::split_reply_tail;
use crate::context::AppContext;
use crate::protocol::BgTaskStatus;
use crate::protocol::{RawRequest, Response};
use crate::response_finalize::{DispatchOutcome, PendingResponse, PendingResponsePoll};
use crate::sandbox_spawn::start_failure;
use aft_base::process_spawn::{NO_FILE_HANDLES, NO_FILE_HANDLES_CODE};

const TEST_FOREGROUND_WAIT_ENV: &str = "AFT_TEST_FOREGROUND_WAIT_MS";
/// Test-only override for `bash.worker_wait_max_ms`, read once per call.
/// Config refuses values under a minute, which integration tests cannot wait
/// out; they start the engine process with this set instead. Never set
/// outside tests.
const TEST_WORKER_WAIT_ENV: &str = "AFT_TEST_WORKER_WAIT_MAX_MS";
const DEFAULT_FOREGROUND_WAIT_TIMEOUT_MS: u64 = 30 * 60 * 1000;
// Leave room for polling and the kill worker to publish its terminal status.
const WORKER_KILL_HANDOFF_MARGIN: Duration = Duration::from_secs(5);

/// Check if a worker task is close enough to its kill deadline to await terminal status.
pub fn worker_kill_deadline_within_handoff_margin(remaining: Option<Duration>) -> bool {
    remaining.is_some_and(|remaining| remaining <= WORKER_KILL_HANDOFF_MARGIN)
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct BashOrchestrateParams {
    command: String,
    workdir: Option<String>,
    foreground_orchestrate: bool,
    block_to_completion: bool,
    wait: bool,
    background: bool,
    pty: bool,
    timeout: Option<u64>,
    /// The caller also wants the finished task's structured result.
    structured_output: bool,
}

/// Foreground output and terminal diagnostics, including a status fallback when
/// no exit diagnostic can explain a failed or killed task.
pub fn format_foreground_result(snapshot: &BgTaskSnapshot) -> String {
    let reason = snapshot.info.status_reason.as_deref();
    let kill_label = crate::bash_background::registry::scope_end_label(reason)
        .or_else(|| crate::bash_background::registry::person_stop_label(reason));
    let terminal_status = match snapshot.info.status {
        BgTaskStatus::Failed if snapshot.exit_code.is_none_or(|code| code == 0) => Some("failed"),
        BgTaskStatus::Killed if kill_label.is_none() => Some("killed"),
        BgTaskStatus::FateUnknown if !preview_says_outcome_unknown(snapshot) => {
            Some("fate_unknown")
        }
        _ => None,
    };
    let mut rendered = if let Some(status) = terminal_status {
        // Reuse the status tool's wording so a terminal record without captured
        // output or an exit code cannot look like an empty successful command.
        let mut text = crate::subc_format::format_bash_task_status_header(
            &snapshot.info.task_id,
            status,
            snapshot.exit_code,
            snapshot.info.status_reason.as_deref(),
        );
        if !snapshot.output_preview.is_empty() {
            push_line(&mut text, &snapshot.output_preview);
        }
        text
    } else {
        snapshot.output_preview.clone()
    };
    let unknown = snapshot.info.status == BgTaskStatus::FateUnknown;
    if snapshot.info.status == BgTaskStatus::Failed
        || (matches!(
            snapshot.info.status,
            BgTaskStatus::Killed | BgTaskStatus::FateUnknown
        ) && terminal_status.is_some())
    {
        // For an unknown outcome a person's stop has its own words, and the
        // status line already says why a PTY's exit status is missing.
        let reason = kill_label.filter(|_| unknown).or(reason);
        if let Some(reason) = reason.filter(|reason| {
            !reason.is_empty()
                && !(unknown && *reason == crate::bash_background::PTY_EXIT_STATUS_UNKNOWN_REASON)
        }) {
            push_line(&mut rendered, &format!("[{reason}]"));
        }
    }
    if snapshot.output_truncated {
        if let Some(output_path) = snapshot.output_path.as_deref() {
            rendered.push_str(&format!(
                "\n[output truncated; full output at {output_path}]"
            ));
        }
    }
    if snapshot.info.status == BgTaskStatus::Killed {
        if let Some(label) = kill_label {
            rendered.push_str(&format!("\n[killed ({label})]"));
        }
    }
    if snapshot.info.status == BgTaskStatus::TimedOut {
        rendered.push_str("\n[command timed out]");
        // Name the limit that killed it, so AFT's own default limit is not
        // mistaken for the command failing.
        if let Some(reason) = snapshot.info.status_reason.as_deref() {
            rendered.push(' ');
            rendered.push_str(reason);
        }
    }
    if let Some(note) = snapshot.approval_ending_note() {
        push_line(&mut rendered, note);
    }
    if let Some(warning) = snapshot.timeout_cleanup_warning() {
        push_line(&mut rendered, warning);
    }
    if let Some(exit) = snapshot
        .exit_code
        .filter(|exit| *exit != 0 || snapshot.remote_result_warning.is_some())
    {
        rendered.push_str(&format!("\n[exit code: {exit}]"));
    }
    if let Some(warning) = &snapshot.remote_result_warning {
        push_line(&mut rendered, warning);
    }
    rendered
}

/// A remote task's output ends with a sentence about its unknown outcome.
fn preview_says_outcome_unknown(snapshot: &BgTaskSnapshot) -> bool {
    let remote = snapshot.remote_job_id.is_some() || snapshot.remote_inputs_captured.is_some();
    remote && snapshot.output_preview.contains("outcome unknown")
}

pub use crate::shell_format::format_seconds;

/// What happens to a task once it runs in the background, worded for the
/// caller's role and available tools. A primary session is woken by a completion
/// reminder. A delegated worker (`worker_session`) never is: it is directed to
/// `bash_watch` only when its catalog includes that tool.
pub fn format_background_handoff_tail(
    task_id: &str,
    worker_session: bool,
    bash_watch_available: bool,
    hints: BashHintNames,
) -> String {
    let task_arg = hints.task_id;
    let mut text = if worker_session {
        let waiting = if bash_watch_available {
            "wait for it before you report a result"
        } else {
            "check whether it has finished before you report a result"
        };
        format!("{task_id}. It won't wake you when it finishes, so {waiting}")
    } else {
        format!("{task_id}. A completion reminder will be delivered automatically")
    };
    use aft_base::tool_gate::reply_tool_available;
    let status = reply_tool_available("bash_status");
    if status {
        text.push_str(&format!(
            "; use bash_status({{ {task_arg}: \"{task_id}\" }}) to inspect output"
        ));
    }
    if reply_tool_available("bash_kill") {
        let join = if status { " or " } else { "; use " };
        text.push_str(&format!(
            "{join}bash_kill({{ {task_arg}: \"{task_id}\" }}) to terminate"
        ));
    }
    text.push('.');
    text
}

pub(crate) use crate::shell_format::format_wait_limit;

#[cfg(test)]
mod availability_tests {
    use super::*;

    #[test]
    fn reply_availability_names_only_available_bash_companions() {
        let prefix = "task. A completion reminder will be delivered automatically";
        for (hidden, suffix) in [
            (&[][..], "; use bash_status({ taskId: \"task\" }) to inspect output or bash_kill({ taskId: \"task\" }) to terminate"),
            (&["bash_status"][..], "; use bash_kill({ taskId: \"task\" }) to terminate"),
            (&["bash_kill"][..], "; use bash_status({ taskId: \"task\" }) to inspect output"),
            (&["bash_status", "bash_kill"][..], ""),
        ] {
            let _scope = aft_base::tool_gate::ReplyToolAvailability::configured(hidden.iter().map(|name| (*name).into()).collect()).enter();
            assert_eq!(format_background_handoff_tail("task", false, false, BashHintNames::CATALOG), format!("{prefix}{suffix}."));
        }
    }
}

/// The sentence naming a task's own kill deadline, for every reply that hands
/// a task back. It is kept apart from any wait on the task: a worker whose
/// watch "had no limit" took the task's unseen 30-minute default kill for its
/// command failing and re-ran it twice. A worker is also told that its waits
/// move the default kill, so a task it keeps watching is not killed.
pub(crate) fn kill_deadline_sentence(
    deadline: Option<HardKillDeadline>,
    started_at_ms: u64,
    worker_session: bool,
) -> String {
    kill_deadline_sentence_at(deadline, started_at_ms, unix_millis_now(), worker_session)
}

fn kill_deadline_sentence_at(
    deadline: Option<HardKillDeadline>,
    started_at_ms: u64,
    now_ms: u64,
    worker_session: bool,
) -> String {
    let Some(deadline) = deadline else {
        return "This task has no kill deadline.".to_string();
    };
    let limit = format_wait_limit(deadline.limit_ms);
    let deadline_at = started_at_ms.saturating_add(deadline.limit_ms);
    let when = format!(
        "at {}, when it has run {limit}",
        crate::subc_format::format_unix_millis_utc(i64::try_from(deadline_at).unwrap_or(i64::MAX))
    );
    let source = match deadline.source {
        HardKillSource::Timeout => "(the `timeout` you passed)".to_string(),
        HardKillSource::Scope => "(its fixed Linux task scope limit; waits cannot extend this limit)".to_string(),
        HardKillSource::ScopedDefault if worker_session => "(its default background limit; worker waits can extend this deadline, but cannot extend the fixed Linux task scope limit)".to_string(),
        HardKillSource::Default if worker_session => {
            let remaining = if deadline_at <= now_ms {
                "The kill deadline has passed.".to_string()
            } else {
                format!("About {} remain.", format_approximate_remaining(deadline_at - now_ms))
            };
            return format!("AFT kills this task {when} (its current deadline). Keep watching to extend it, or set a longer `timeout` when launching a future command. {remaining}");
        }
        HardKillSource::Default | HardKillSource::ScopedDefault => "(its default background limit) unless you pass a longer `timeout`".to_string(),
    };
    let remaining = if deadline_at <= now_ms {
        "; the kill deadline has passed".to_string()
    } else {
        format!(
            "; about {} remain",
            format_approximate_remaining(deadline_at - now_ms)
        )
    };
    format!("AFT kills this task {when} {source}{remaining}.")
}

fn format_approximate_remaining(ms: u64) -> String {
    if ms >= 60_000 {
        let minutes = ms.saturating_add(30_000) / 60_000;
        format!(
            "{} minute{}",
            minutes.max(1),
            if minutes == 1 { "" } else { "s" }
        )
    } else {
        format_wait_limit(ms)
    }
}

fn unix_millis_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

/// [`kill_deadline_sentence`] for a task in `registry`, on its own line.
pub fn kill_deadline_note(
    registry: &crate::bash_background::BgTaskRegistry,
    task_id: &str,
    session_id: &str,
    worker_session: bool,
) -> String {
    let note = registry.execution_note(task_id, session_id);
    let deadline = note
        .is_none()
        .then(|| registry.hard_kill_deadline_with_start(task_id, session_id))
        .flatten();
    kill_deadline_note_from_parts(note.as_deref(), deadline, worker_session)
}

/// Formats published deadline inputs at reply time so remaining-time wording
/// stays current without reacquiring the task's state lock.
pub fn kill_deadline_note_from_parts(
    execution_note: Option<&str>,
    deadline: Option<(HardKillDeadline, u64)>,
    worker_session: bool,
) -> String {
    if let Some(note) = execution_note {
        // Remote timeouts are enforced from run start, not queue entry; AFT
        // cannot infer their remaining wall-clock time or renew the runner.
        return format!("\n{note}");
    }
    let Some((deadline, started_at_ms)) = deadline else {
        return "\nThis task has no kill deadline.".to_string();
    };
    format!(
        "\n{}",
        kill_deadline_sentence(Some(deadline), started_at_ms, worker_session)
    )
}

#[derive(Clone, Copy)]
pub enum WaitLimitCaller {
    Primary,
    PluginWorker,
    RunnerWorker,
}

impl WaitLimitCaller {
    pub fn new(worker_session: bool, runner_session: bool) -> Self {
        match (worker_session, runner_session) {
            (false, _) => Self::Primary,
            (true, false) => Self::PluginWorker,
            (true, true) => Self::RunnerWorker,
        }
    }

    pub fn is_worker(self) -> bool {
        !matches!(self, Self::Primary)
    }
}

/// Reply to a caller whose blocking call (`wait: true`, or
/// `block_to_completion`) reached the configured wait limit
/// (`bash.worker_wait_max_ms`). The command was moved to the background,
/// not killed: the caller must get control back so it can notice a stuck
/// command, but a long build it still wants must keep running. This names
/// `bash_watch` only when the caller's catalog includes it; otherwise it points
/// the caller at `bash_status` to inspect the task. Runner workers receive
/// completion notices even after their turn; plugin workers should keep waiting.
///
/// `ran_ms` is how long the command has run and `tail` its most recent
/// output, so the caller can judge whether it is stuck.
pub fn format_worker_wait_limit_message(
    task_id: &str,
    limit_ms: u64,
    ran_ms: u64,
    tail: Option<&str>,
    caller: WaitLimitCaller,
    bash_watch_available: bool,
    hints: BashHintNames,
) -> String {
    wait_limit_message(
        task_id,
        limit_ms,
        Some(ran_ms),
        tail,
        caller,
        bash_watch_available,
        hints,
    )
}

/// The same reply for a remote job whose command AFT has not seen start.
pub fn format_not_started_wait_limit_message(
    task_id: &str,
    limit_ms: u64,
    tail: Option<&str>,
    caller: WaitLimitCaller,
    bash_watch_available: bool,
    hints: BashHintNames,
) -> String {
    wait_limit_message(
        task_id,
        limit_ms,
        None,
        tail,
        caller,
        bash_watch_available,
        hints,
    )
}

/// `ran_ms` is `None` when the command has not started.
fn wait_limit_message(
    task_id: &str,
    limit_ms: u64,
    ran_ms: Option<u64>,
    // `None` when the reply was built without reading the task's output (a
    // reply prepared ahead of time so it needs no task lock). Saying "No output
    // yet" there would be a false claim about a command that may have printed.
    tail: Option<&str>,
    caller: WaitLimitCaller,
    bash_watch_available: bool,
    hints: BashHintNames,
) -> String {
    let task_arg = hints.task_id;
    let limit = format_wait_limit(limit_ms);
    use aft_base::tool_gate::reply_tool_available;
    let status = reply_tool_available("bash_status");
    let ran = ran_ms.map_or_else(String::new, |ms| {
        format!(" It has run for {}.", format_seconds(ms))
    });
    // A job still waiting for its machine must not be described as running.
    let opening = match (caller, ran_ms) {
        (WaitLimitCaller::Primary, Some(_)) => {
            format!("The wait ended; the command is still running in the background as {task_id}.")
        }
        (WaitLimitCaller::Primary, None) => {
            format!("The wait ended; the command hasn't started yet, after {limit}. It keeps waiting in the background as {task_id}.")
        }
        (_, Some(_)) => format!("The command is still running after {limit}, so it now runs in the background as {task_id}; it was not killed."),
        (_, None) => format!("The command hasn't started yet, after {limit}; it keeps waiting in the background as {task_id} and was not killed."),
    };
    let output = match tail.map(str::trim_end) {
        None => {
            let hint = status
                .then(|| format!("; use bash_status({{ {task_arg}: \"{task_id}\" }}) to see it"))
                .unwrap_or_default();
            format!("Its output was not read for this reply{hint}.")
        }
        Some("") => "No output yet.".to_string(),
        Some(tail) => format!("Recent output:\n{tail}"),
    };
    let mut next_step = if bash_watch_available && reply_tool_available("bash_watch") {
        let inspection = status
            .then(|| format!(", inspect it with bash_status({{ {task_arg}: \"{task_id}\" }})"))
            .unwrap_or_default();
        format!("Wait for it again to keep waiting (each wait lasts up to {limit}, and while you keep waiting it is not killed for running long){inspection}")
    } else if status && caller.is_worker() {
        format!(
            "Use bash_status({{ {task_arg}: \"{task_id}\" }}) to check whether it has finished or inspect output"
        )
    } else if status {
        format!("Inspect its output with bash_status({{ {task_arg}: \"{task_id}\" }})")
    } else {
        String::new()
    };
    if reply_tool_available("bash_kill") {
        let stop = if next_step.is_empty() {
            "Stop"
        } else {
            ", or stop"
        };
        next_step.push_str(&format!("{stop} it with bash_kill({{ {task_arg}: \"{task_id}\" }}) if it should have finished by now"));
    }
    if !next_step.is_empty() {
        next_step.insert(0, ' ');
        next_step.push('.');
    }
    let no_poll = aft_base::tool_gate::reply_hint("bash_status", " Don't poll bash_status.");
    match caller {
        WaitLimitCaller::RunnerWorker => format!(
            "{opening} Its result reaches you when it ends, even after you end your turn.{ran}{next_step} Don't report a result until it finishes.\n{output}"
        ),
        WaitLimitCaller::PluginWorker => format!(
            "{opening}{ran} It won't wake you when it finishes.{next_step} Don't report a result until it finishes.\n{output}"
        ),
        WaitLimitCaller::Primary => format!(
            "{opening} A completion notice will bring the result.{ran}{no_poll}{next_step} Don't report a result until it finishes.\n{output}"
        ),
    }
}

/// Explain why a foreground command moved to the background and how to follow it.
pub fn format_promotion_message(
    task_id: &str,
    timeout: Option<u64>,
    wait_window_ms: u64,
    worker_session: bool,
    bash_watch_available: bool,
    hints: BashHintNames,
) -> String {
    let waited = timeout
        .map(|timeout| timeout.min(wait_window_ms))
        .unwrap_or(wait_window_ms);
    format!(
        "Foreground bash didn't finish within {} and was promoted to background: {}",
        format_seconds(waited),
        format_background_handoff_tail(task_id, worker_session, bash_watch_available, hints)
    )
}

pub fn format_wait_detach_message(
    task_id: &str,
    worker_session: bool,
    bash_watch_available: bool,
    hints: BashHintNames,
) -> String {
    format!(
        "Foreground bash is running in background as {}\nDetached because a message arrived.",
        format_background_handoff_tail(task_id, worker_session, bash_watch_available, hints)
    )
}

pub fn format_module_drain_detach_message(
    task_id: &str,
    worker_session: bool,
    bash_watch_available: bool,
    hints: BashHintNames,
) -> String {
    format!(
        "Foreground bash is running in background as {}\nDetached because AFT is restarting; the command keeps running.",
        format_background_handoff_tail(task_id, worker_session, bash_watch_available, hints)
    )
}

/// Describe a background launch using the caller's available tools.
pub fn format_background_launch(
    task_id: &str,
    pty: bool,
    worker_session: bool,
    bash_watch_available: bool,
    hints: BashHintNames,
) -> String {
    let task_arg = hints.task_id;
    use aft_base::tool_gate::reply_tool_available;
    let status = reply_tool_available("bash_status");
    if pty {
        let output_mode = hints.output_mode;
        let tail = if worker_session {
            "It won't wake you when it exits."
        } else {
            "A completion reminder fires automatically when the task exits."
        };
        let mut text = format!("PTY task started: {task_id}.");
        let write = reply_tool_available("bash_write");
        if status {
            text.push_str(&format!(" Use bash_status({{ {task_arg}: \"{task_id}\", {output_mode}: \"screen\" }}) to see the visible terminal"));
        }
        if write {
            let join = if status { ", " } else { " Use " };
            text.push_str(&format!(
                "{join}bash_write({{ {task_arg}: \"{task_id}\", input: ... }}) to send keystrokes"
            ));
        }
        if status || write {
            text.push('.');
        }
        return format!("{text} {tail}");
    }
    if worker_session {
        if bash_watch_available {
            return format!(
                "Background task started: {task_id}. It won't wake you when it finishes, so wait for it before you report a result."
            );
        }
        let mut text =
            format!("Background task started: {task_id}. It won't wake you when it finishes");
        if status {
            text.push_str(&format!(", so use bash_status({{ {task_arg}: \"{task_id}\" }}) to check whether it has finished before you report a result"));
        }
        if reply_tool_available("bash_kill") {
            let join = if status { ", or " } else { ". Use " };
            text.push_str(&format!(
                "{join}bash_kill({{ {task_arg}: \"{task_id}\" }}) to stop it"
            ));
        }
        text.push('.');
        return text;
    }
    let no_poll = aft_base::tool_gate::reply_hint("bash_status", "; don't poll bash_status");
    format!("Background task started: {task_id}. A completion reminder will be delivered automatically{no_poll}.")
}

pub fn foreground_orchestrate_enabled(req: &RawRequest) -> bool {
    parse_params(req)
        .map(|params| params.foreground_orchestrate)
        .unwrap_or(false)
}

/// The repeat breaker's capture of a `bash` or `powershell` request that a
/// plugin sent directly over the standalone protocol, as the Pi plugin and the
/// OpenCode plugin in standalone mode do for every model bash call.
///
/// Those plugins show the model the response's `output` field, so this is
/// where the breaker's reminder goes. Only the standalone request loop may
/// build one: the shared tool-call runner and subc reach the same bash handler
/// internally and already observe the call, so observing there too would count
/// every call twice.
pub struct RawBashRepeat(Option<crate::run_tool_call::RepeatObservation>);

/// Captures a top-level `bash`/`powershell` request before it runs. The plugin
/// nests the tool arguments under `params` because `command` would otherwise
/// collide with the request's own `command` field.
pub fn raw_bash_repeat(req: &RawRequest) -> RawBashRepeat {
    let arguments = req.params.get("params").unwrap_or(&req.params);
    RawBashRepeat(crate::run_tool_call::RepeatObservation::for_agent_call(
        req.session(),
        &req.command,
        arguments,
        false,
        req.worker_session(),
        req.worker_session(),
    ))
}

impl RawBashRepeat {
    /// Observes the call once, on whichever response answers it: at once, or
    /// from the deferred foreground wait when the command finishes or is
    /// promoted to the background. A deferred call that never answers (the
    /// connection closes or AFT shuts down) is not observed.
    pub fn observe_outcome(self, ctx: &AppContext, outcome: DispatchOutcome) -> DispatchOutcome {
        let Some(repeat) = self.0 else {
            return outcome;
        };
        match outcome {
            DispatchOutcome::Immediate(mut response) => {
                observe_raw_bash_response(repeat, ctx, &mut response);
                DispatchOutcome::Immediate(response)
            }
            DispatchOutcome::Deferred(mut pending) => {
                let mut inner = pending.poll;
                let mut repeat = Some(repeat);
                pending.poll = Box::new(move |ctx| {
                    let mut response = inner(ctx)?;
                    if let Some(repeat) = repeat.take() {
                        observe_raw_bash_response(repeat, ctx, &mut response);
                    }
                    Some(response)
                });
                DispatchOutcome::Deferred(pending)
            }
        }
    }
}

/// Hashes and extends the text the plugins render: `output` on a result, or
/// `message` on an error, which the plugins raise as the tool's error text.
///
/// A permission ask is not an answer. The plugin asks the user and resends the
/// same request with the grant, still for one model call, so only the resent
/// request's answer is observed.
fn observe_raw_bash_response(
    repeat: crate::run_tool_call::RepeatObservation,
    ctx: &AppContext,
    response: &mut Response,
) {
    crate::bash_rewrite::notices::deliver(response, None);
    let Some(data) = response.data.as_object_mut() else {
        return;
    };
    let field = if response.success {
        "output"
    } else if data.get("code").and_then(Value::as_str)
        == Some(crate::protocol::ERROR_PERMISSION_REQUIRED)
    {
        return;
    } else {
        "message"
    };
    let Some(mut text) = data.get(field).and_then(Value::as_str).map(str::to_string) else {
        return;
    };
    repeat.observe(ctx, response, &mut text);
    response
        .data
        .as_object_mut()
        .unwrap()
        .insert(field.to_string(), Value::String(text));
}

pub fn build_bash_outcome(
    req: &RawRequest,
    ctx: &AppContext,
    spawn_response: Response,
) -> DispatchOutcome {
    let wake = crate::pending_response::deferred_completion_wake();
    build_bash_outcome_with_wake(req, ctx, spawn_response, move || drop(wake))
}

pub fn build_bash_outcome_with_wake(
    req: &RawRequest,
    ctx: &AppContext,
    mut spawn_response: Response,
    wake: impl FnOnce() + Send + 'static,
) -> DispatchOutcome {
    if !spawn_response.success {
        return DispatchOutcome::Immediate(spawn_response);
    }

    let (duplicate_warning, env_keys) = spawn_response
        .data
        .as_object_mut()
        .map(|data| {
            let warning = data
                .remove("_bash_duplicate_warning")
                .and_then(|value| value.as_str().map(str::to_owned));
            let mut keys = data.remove("_bash_env_keys").and_then(|value| {
                let lines = value.get("lines")?.as_array()?;
                Some(
                    lines
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect::<Vec<_>>(),
                )
            });
            if let Some(failure) = data
                .remove("_bash_env_provider_failure")
                .and_then(|value| value.as_str().map(str::to_owned))
            {
                keys.get_or_insert_with(Vec::new).push(failure);
            }
            #[cfg(target_os = "macos")]
            if let Some(notice) = data
                .remove("_bash_search_notice")
                .and_then(|value| value.as_str().map(str::to_owned))
            {
                keys.get_or_insert_with(Vec::new).push(notice);
            }
            (warning, keys)
        })
        .unwrap_or_default();

    let params = parse_params(req).unwrap_or_default();
    let worker_session = req.worker_session();
    let wait_limit_caller = WaitLimitCaller::new(
        worker_session,
        ctx.harness_opt() == Some(crate::harness::Harness::Runner),
    );
    // Direct OpenCode/Pi worker requests use the host plugins' own
    // `bash_watch` tool. Catalog consumers override this on their separate
    // deferred path with the tool present in their resolved preset.
    let bash_watch_available = worker_session;
    let hints = BashHintNames::CATALOG;
    let Some(task_id) = spawn_response
        .data
        .get("task_id")
        .and_then(Value::as_str)
        .map(str::to_owned)
    else {
        return DispatchOutcome::Immediate(spawn_response);
    };
    let mode = spawn_response
        .data
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("pipes");
    let is_pty = mode == "pty" || params.pty;
    if is_pty || params.background {
        // Spawn replies contain identity and state, not display text. Even an
        // already-finished child needs the launch guidance for its task id.
        let mut response = background_launch_response(
            &req.id,
            &task_id,
            is_pty,
            worker_session,
            bash_watch_available,
            hints,
            &kill_deadline_note(
                ctx.bash_background(),
                &task_id,
                req.session(),
                worker_session,
            ),
        );
        response.data["status"] = spawn_response.data["status"].clone();
        append_bash_reply_notices(
            &mut response,
            duplicate_warning.as_deref(),
            env_keys.as_deref(),
        );
        return DispatchOutcome::Immediate(response);
    }

    let request_id = req.id.clone();
    let session_id = req.session().to_string();
    let attach_command = "bash".to_string();
    let detach_on_user_message = params.wait;
    // The polling closure owns registration, including cancellation paths
    // that drop it without ever polling a terminal response.
    let mut wait_registration = Some(ctx.bash_background().foreground_wait_guard(
        &session_id,
        &task_id,
        detach_on_user_message,
    ));
    // Reply headroom shortens the wait, not the command's idle-kill renewal.
    let worker_kill_renew_ms = worker_wait_max_ms(ctx);
    let worker_cap_ms = blocking_wait_cap_ms(
        params.block_to_completion || params.wait,
        worker_kill_renew_ms,
    );
    let wait_window_ms = worker_cap_ms.unwrap_or_else(|| {
        select_foreground_wait_window_ms(
            ctx.config().foreground_wait_window_ms,
            params.timeout,
            params.wait,
        )
    });
    let wait_clock = crate::commands::blocking_wait::ReplyBudget::new(Instant::now(), None);
    let deadline = wait_clock.now() + Duration::from_millis(wait_window_ms);
    // A blocking wait on a remote task ends here even while its job waits in
    // the runner's queue; see `remote_block_handback_ms`.
    let remote_handback = (params.block_to_completion || params.wait).then(|| {
        let waited_ms = remote_block_handback_ms(params.timeout, worker_cap_ms);
        (
            wait_clock.now() + Duration::from_millis(waited_ms),
            waited_ms,
        )
    });
    // A capped blocking wait detaches at its deadline instead of blocking on.
    let block_to_completion =
        (params.block_to_completion || params.wait) && worker_cap_ms.is_none();
    let ordinary_promotion_at = (!block_to_completion).then_some(deadline);
    let door_can_promote = params.block_to_completion || params.wait;
    let door_wait_window = Duration::from_millis(resolve_foreground_wait_window_ms(
        ctx.config().foreground_wait_window_ms,
    ));
    let flush_budget = (ctx.config().bash.changed_files != crate::config::BashChangedFiles::Off)
        .then(|| {
            ctx.bash_background()
                .changed_files_budget(&task_id, (!block_to_completion).then_some(deadline))
        });
    let timeout = params.timeout;
    let storage_dir = crate::bash_background::task_storage_dir(ctx);
    let project_root = ctx.config().project_root.clone();
    let task_id_for_poll = task_id.clone();
    let request_id_for_poll = request_id.clone();
    let session_id_for_poll = session_id.clone();
    let command_for_hint = params.command.clone();
    let workdir_for_hint = params.workdir.clone();
    let shell_tool_for_hint = req.host_tool_names().shell().to_string();
    let structured_output = params.structured_output;
    let mut progress = ctx.request_handles_progress(&req.id).then(|| {
        crate::bash_background::progress::BashProgressPump::new(
            ctx,
            task_id.clone(),
            session_id.clone(),
            request_id.clone(),
        )
    });

    let mut exit_observer =
        ctx.bash_background()
            .observe_foreground_exit(&task_id, &session_id, wake);

    let mut poll: PendingResponsePoll = Box::new(move |ctx| {
        let _keep_exit_observer = &exit_observer;
        let _keep_flush_budget = &flush_budget;
        // All blocking calls have a wait cap, but only delegated workers renew
        // the default hard kill. A primary session keeps its original limit.
        if worker_session && worker_cap_ms.is_some() {
            ctx.bash_background().renew_hard_kill(
                &task_id_for_poll,
                &session_id_for_poll,
                Duration::from_millis(worker_kill_renew_ms),
            );
        }
        // Foreground polls only need task state. Terminal snapshots still
        // return cached output.
        let door_wait = ctx
            .bash_background()
            .program_door_wait(&task_id_for_poll, &session_id_for_poll);
        let response = if let Some(snapshot) = poll_bash_status(
            ctx,
            &task_id_for_poll,
            &session_id_for_poll,
            project_root.as_deref(),
            &storage_dir,
            0,
        ) {
            if snapshot.info.status.is_terminal() {
                Some(finished_reply(
                    &request_id_for_poll,
                    snapshot,
                    ctx.is_daemon_mode(),
                ))
            } else if detach_on_user_message
                && ctx
                    .bash_background()
                    .take_task_wait_mode_detach(&session_id_for_poll, &task_id_for_poll)
            {
                Some(detach_wait_mode_bash(
                    ctx,
                    &task_id_for_poll,
                    &session_id_for_poll,
                    &request_id_for_poll,
                    worker_session,
                    bash_watch_available,
                    hints,
                ))
            } else if let Some(waited_ms) = remote_handback
                .filter(|(at, _)| wait_clock.now() >= *at)
                .map(|(_, waited_ms)| waited_ms)
                .filter(|_| {
                    ctx.bash_background()
                        .is_remote_task(&task_id_for_poll, &session_id_for_poll)
                })
            {
                Some(handback_remote_bash(
                    ctx,
                    &task_id_for_poll,
                    &session_id_for_poll,
                    &request_id_for_poll,
                    waited_ms,
                    worker_session,
                    bash_watch_available,
                    hints,
                ))
            } else {
                let door_deadline = program_door_handback_deadline(
                    door_can_promote,
                    door_wait.as_ref().map(|wait| wait.opened_at),
                    door_wait_window,
                );
                let promotion_at = ordinary_promotion_at.into_iter().chain(door_deadline).min();
                match decide_bash_step(
                    snapshot,
                    promotion_at.unwrap_or(deadline),
                    promotion_at.is_none(),
                    worker_cap_ms.is_some()
                        && worker_kill_deadline_within_handoff_margin(
                            ctx.bash_background()
                                .hard_kill_remaining(&task_id_for_poll, &session_id_for_poll),
                        ),
                    wait_clock.now(),
                    &request_id_for_poll,
                ) {
                    BashStep::Done(response) => Some(response),
                    BashStep::Promote => Some(promote_bash(
                        ctx,
                        &task_id_for_poll,
                        &session_id_for_poll,
                        timeout,
                        if door_deadline.is_some() && door_deadline == promotion_at {
                            door_wait_window.as_millis() as u64
                        } else {
                            wait_window_ms
                        },
                        &request_id_for_poll,
                        wait_limit_caller,
                        bash_watch_available,
                        worker_cap_ms.is_some(),
                        hints,
                    )),
                    BashStep::Wait => None,
                }
            }
        } else {
            Some(task_not_found_response(
                &request_id_for_poll,
                &task_id_for_poll,
            ))
        };
        let response = response.map(|mut response| {
            if let Some(wait) = door_wait {
                append_program_door_wait(&mut response, &wait.line);
            }
            if crate::bash_rewrite::bash_hints::is_terminal_native_reply(&response) {
                if let Some(hint) = crate::bash_rewrite::bash_hints::code_search_nudge(
                    response.data["output"].as_str().unwrap_or_default(),
                    &command_for_hint,
                    project_root.as_deref(),
                    workdir_for_hint.as_deref(),
                    ctx.config().aft_search_registered.then_some("aft_search"),
                    Some("grep"),
                    &shell_tool_for_hint,
                ) {
                    crate::bash_rewrite::bash_hints::append_nudge(&mut response, &hint);
                }
                if structured_output && response.success {
                    attach_structured_output(
                        ctx,
                        &mut response,
                        &task_id_for_poll,
                        &session_id_for_poll,
                    );
                }
            }
            append_bash_reply_notices(
                &mut response,
                duplicate_warning.as_deref(),
                env_keys.as_deref(),
            );
            response
        });

        if response.is_some() {
            wait_registration.take();
            exit_observer.take();
        }
        if let Some(progress) = &mut progress {
            progress.poll(response.is_some(), &mut |frame| ctx.emit_progress(frame));
        }
        response
    });

    if let Some(response) = poll(ctx) {
        return DispatchOutcome::Immediate(response);
    }

    // Exit readiness wakes the transport to run this same poll. Retain its
    // timer for missed wakes and foreground waits that detach before exit.
    DispatchOutcome::Deferred(PendingResponse::polling(
        request_id,
        session_id,
        attach_command,
        poll,
    ))
}

pub fn program_door_handback_deadline(
    blocking: bool,
    opened_at: Option<Instant>,
    window: Duration,
) -> Option<Instant> {
    blocking.then_some(opened_at?).map(|opened| opened + window)
}

pub fn append_program_door_wait(response: &mut Response, line: &str) {
    if response.success && reply_announces_live_task(response) {
        let field = live_output_field(response);
        let mut output = response.data[field].as_str().unwrap_or_default().to_owned();
        if !output.lines().any(|existing| existing == line) {
            push_line(&mut output, line);
            response.data[field] = json!(output);
        }
    }
}

/// Read foreground task state and the requested output preview.
pub fn poll_bash_status(
    ctx: &AppContext,
    task_id: &str,
    session_id: &str,
    project_root: Option<&Path>,
    storage_dir: &Path,
    preview_bytes: usize,
) -> Option<BgTaskSnapshot> {
    ctx.bash_background().status(
        task_id,
        session_id,
        project_root,
        Some(storage_dir),
        preview_bytes,
    )
}

/// The next action for a foreground shell call after polling its task.
pub enum BashStep {
    Done(Response),
    Promote,
    Wait,
}

/// Build the missing-task reply for a foreground shell call.
pub fn task_not_found_response(request_id: &str, task_id: &str) -> Response {
    Response::error(
        request_id,
        "task_not_found",
        crate::commands::bash_status::format_unknown_task_message(task_id),
    )
}

/// Choose whether a foreground shell call has finished, must be promoted, or should keep waiting.
pub fn decide_bash_step(
    snapshot: BgTaskSnapshot,
    deadline: Instant,
    block_to_completion: bool,
    wait_for_kill_terminal: bool,
    now: Instant,
    request_id: &str,
) -> BashStep {
    if snapshot.info.status.is_terminal() {
        BashStep::Done(foreground_result_response(request_id, snapshot))
    } else if !block_to_completion && !wait_for_kill_terminal && now >= deadline {
        BashStep::Promote
    } else {
        BashStep::Wait
    }
}

/// Moves a foreground command to the background at the end of its wait.
/// `capped_worker_wait` marks a blocking call that hit the configured
/// wait limit (`wait_window_ms` is then that limit): it gets its
/// own reply. For delegated workers only, its hard kill is pushed one more
/// limit away so the worker has time to wait again.
#[allow(clippy::too_many_arguments)]
pub fn promote_bash(
    ctx: &AppContext,
    task_id: &str,
    session_id: &str,
    timeout: Option<u64>,
    wait_window_ms: u64,
    request_id: &str,
    wait_limit_caller: WaitLimitCaller,
    bash_watch_available: bool,
    capped_worker_wait: bool,
    hints: BashHintNames,
) -> Response {
    let worker_session = wait_limit_caller.is_worker();
    // The cap can expire between checking the remote and generic deadlines.
    // Use the remote handback even then so the caller still gets the job phase.
    if capped_worker_wait && ctx.bash_background().is_remote_task(task_id, session_id) {
        return handback_remote_bash(
            ctx,
            task_id,
            session_id,
            request_id,
            remote_block_handback_ms(timeout, Some(wait_window_ms)),
            worker_session,
            bash_watch_available,
            hints,
        );
    }
    let response = match ctx.bash_background().promote_typed(task_id, session_id) {
        Ok(_) if capped_worker_wait => {
            if worker_session {
                ctx.bash_background().renew_hard_kill(
                    task_id,
                    session_id,
                    Duration::from_millis(wait_window_ms),
                );
            }
            let snapshot = ctx.bash_background().observed_status(
                task_id,
                session_id,
                crate::bash_background::output::RUNNING_OUTPUT_PREVIEW_BYTES,
            );
            let ran_ms = snapshot
                .as_ref()
                .and_then(|snapshot| snapshot.elapsed_ms.or(snapshot.info.duration_ms))
                .unwrap_or(wait_window_ms);
            let deadline_note =
                kill_deadline_note(ctx.bash_background(), task_id, session_id, worker_session);
            let tail = snapshot
                .as_ref()
                .map(|snapshot| snapshot.output_preview.as_str())
                .unwrap_or_default();
            let not_started = snapshot
                .as_ref()
                .is_some_and(|snapshot| snapshot.remote_not_started);
            let message = wait_limit_message(
                task_id,
                wait_window_ms,
                (!not_started).then_some(ran_ms),
                Some(tail),
                wait_limit_caller,
                bash_watch_available,
                hints,
            );
            Response::success(
                request_id,
                json!({
                    "output": format!("{message}{deadline_note}"),
                    "duration_ms": ran_ms,
                    "task_id": task_id,
                    "status": "running",
                }),
            )
        }
        Ok(_) => promotion_response(
            request_id,
            task_id,
            timeout,
            wait_window_ms,
            worker_session,
            bash_watch_available,
            hints,
            &kill_deadline_note(ctx.bash_background(), task_id, session_id, worker_session),
        ),
        Err(message) if message.is_missing_task() => Response::error(
            request_id,
            "task_not_found",
            crate::commands::bash_status::format_unknown_task_message(task_id),
        ),
        Err(message) => Response::error(request_id, "execution_failed", message.to_string()),
    };
    with_runon_capture_state(ctx.bash_background(), task_id, session_id, response)
}

/// Hand a blocking shell call back as a background task after a user message.
pub fn detach_wait_mode_bash(
    ctx: &AppContext,
    task_id: &str,
    session_id: &str,
    request_id: &str,
    worker_session: bool,
    bash_watch_available: bool,
    hints: BashHintNames,
) -> Response {
    let response = match ctx.bash_background().promote_typed(task_id, session_id) {
        Ok(_) => wait_detach_response(
            request_id,
            task_id,
            worker_session,
            bash_watch_available,
            hints,
            &kill_deadline_note(ctx.bash_background(), task_id, session_id, worker_session),
        ),
        Err(message) if message.is_missing_task() => Response::error(
            request_id,
            "task_not_found",
            crate::commands::bash_status::format_unknown_task_message(task_id),
        ),
        Err(message) => Response::error(request_id, "execution_failed", message.to_string()),
    };
    with_runon_capture_state(ctx.bash_background(), task_id, session_id, response)
}

/// How long a blocking call (`wait: true` or `block_to_completion`) on a
/// remote task waits before it hands the task back.
///
/// A local command's `timeout` starts when it spawns, so its hard kill ends a
/// blocking wait in time. A remote command's `timeout` starts only when the
/// runner starts running it, and AFT keeps no kill clock of its own for it.
/// While the job waits in the runner's queue nothing would end the wait, and
/// the plugin would give up on the call with no reply at all.
///
/// The OpenCode and Pi plugins size their transport deadline
/// (`orchestratedTransportTimeoutMs`) as this same budget plus a margin: the
/// `timeout`, or 30 minutes without one, capped by the configured blocking
/// wait limit for both head and worker sessions. Transports may wait longer,
/// but the remote hand-back never exceeds 30 minutes.
pub fn remote_block_handback_ms(timeout: Option<u64>, blocking_cap_ms: Option<u64>) -> u64 {
    let budget = timeout
        .unwrap_or(DEFAULT_FOREGROUND_WAIT_TIMEOUT_MS)
        .min(DEFAULT_FOREGROUND_WAIT_TIMEOUT_MS);
    blocking_cap_ms.map_or(budget, |cap| budget.min(cap))
}

/// The reply to a blocking call whose remote command did not finish within
/// [`remote_block_handback_ms`]: the task id, the runner's job id and where
/// the job is. The job keeps going; only the call ends.
pub(crate) fn format_remote_handback_message(
    task_id: &str,
    waited_ms: u64,
    progress: Option<&RemoteProgress>,
    worker_session: bool,
    bash_watch_available: bool,
    hints: BashHintNames,
) -> String {
    format!(
        "The remote command did not finish within {}, the longest this call waits, so it now runs in the background as {}\nIt was not killed. {} Its `timeout` counts from when it starts running on ck-motor; a job that waits too long in ck-motor's queue is refused without running.",
        format_wait_limit(waited_ms),
        format_background_handoff_tail(task_id, worker_session, bash_watch_available, hints),
        remote_job_sentence(progress),
    )
}

/// `Remote job: <id>. Phase: <where it is>.` for a build-server task; a task
/// with no progress recorded yet is still submitting.
pub fn remote_job_sentence(progress: Option<&RemoteProgress>) -> String {
    let job = progress
        .and_then(|progress| progress.job_id)
        .map_or_else(|| "not assigned yet".to_string(), |id| id.to_string());
    let phase = progress.map_or(RemotePhase::Submitting, |progress| progress.phase);
    format!("Remote job: {job}. Phase: {}.", phase.describe())
}

/// Moves a blocking call's remote task to the background once the call has
/// waited as long as it may (the budget from [`remote_block_handback_ms`]),
/// and replies with the task's job id and phase.
pub fn handback_remote_bash(
    ctx: &AppContext,
    task_id: &str,
    session_id: &str,
    request_id: &str,
    waited_ms: u64,
    worker_session: bool,
    bash_watch_available: bool,
    hints: BashHintNames,
) -> Response {
    let response = match ctx.bash_background().promote_typed(task_id, session_id) {
        Ok(_) => {
            let progress = ctx.bash_background().remote_progress(task_id, session_id);
            let output = format!(
                "{}{}",
                format_remote_handback_message(
                    task_id,
                    waited_ms,
                    progress.as_ref(),
                    worker_session,
                    bash_watch_available,
                    hints,
                ),
                kill_deadline_note(ctx.bash_background(), task_id, session_id, worker_session),
            );
            let phase = progress
                .as_ref()
                .map_or(RemotePhase::Submitting, |progress| progress.phase);
            let queue_position = match phase {
                RemotePhase::Queued { position } => Some(position),
                _ => None,
            };
            Response::success(
                request_id,
                json!({
                    "output": output,
                    "task_id": task_id,
                    "status": if phase == RemotePhase::Submitting { "starting" } else { "running" },
                    "remote_job_id": progress
                        .as_ref()
                        .and_then(|progress| progress.job_id)
                        .map(|id| id.to_string()),
                    "remote_phase": phase.tag(),
                    "queue_position": queue_position,
                }),
            )
        }
        Err(message) if message.is_missing_task() => Response::error(
            request_id,
            "task_not_found",
            crate::commands::bash_status::format_unknown_task_message(task_id),
        ),
        Err(message) => Response::error(request_id, "execution_failed", message.to_string()),
    };
    with_runon_capture_state(ctx.bash_background(), task_id, session_id, response)
}

/// Shown until the runner accepts a job or says it copied the files (see
/// [`REMOTE_INPUTS_COPIED_NOTE`]). It names itself as the sign to wait for,
/// because no status does: a job can be shown as running, or as waiting for a
/// build host, before any file is copied.
pub const REMOTE_INPUT_CAPTURE_WARNING: &str = "The build server may still need your files. Don't edit them or remove the folder while bash_status shows this line.";
const REMOTE_INPUT_CAPTURE_WARNING_WITHOUT_STATUS: &str =
    "The build server may still need your files. Don't edit them or remove the folder.";

/// Replaces [`REMOTE_INPUT_CAPTURE_WARNING`] once the build server says it has
/// copied the files. A server that never says so keeps the warning.
pub const REMOTE_INPUTS_COPIED_NOTE: &str =
    "The build server has its copy of your files. You can edit them or remove the folder.";

/// What a reply about an unaccepted job says about its files.
pub fn remote_input_advice(copied: bool) -> &'static str {
    if copied {
        REMOTE_INPUTS_COPIED_NOTE
    } else if aft_base::tool_gate::reply_tool_available("bash_status") {
        REMOTE_INPUT_CAPTURE_WARNING
    } else {
        REMOTE_INPUT_CAPTURE_WARNING_WITHOUT_STATUS
    }
}

/// The advice about the job's files that this reply's output ends with.
fn ending_input_advice(response: &Response) -> Option<&'static str> {
    let output = ["output", "output_preview"]
        .iter()
        .find_map(|field| response.data[*field].as_str())?;
    [
        REMOTE_INPUTS_COPIED_NOTE,
        REMOTE_INPUT_CAPTURE_WARNING,
        REMOTE_INPUT_CAPTURE_WARNING_WITHOUT_STATUS,
    ]
    .into_iter()
    .find(|advice| output.ends_with(advice))
}

/// The field of a live task's reply that holds the text shown to the caller.
fn live_output_field(response: &Response) -> &'static str {
    if response.data.get("output").is_none() && response.data.get("output_preview").is_some() {
        "output_preview"
    } else {
        "output"
    }
}

/// Give rendered text the advice its reply ends with, replacing older advice
/// that the text was rendered with.
pub fn sync_input_advice(text: &mut String, response: &Response) {
    let Some(advice) = ending_input_advice(response) else {
        return;
    };
    if text.contains(advice) {
        return;
    }
    let older = [
        REMOTE_INPUTS_COPIED_NOTE,
        REMOTE_INPUT_CAPTURE_WARNING,
        REMOTE_INPUT_CAPTURE_WARNING_WITHOUT_STATUS,
    ]
    .into_iter()
    .find(|older| text.contains(older));
    if let Some(older) = older {
        *text = text.replace(older, advice);
    } else {
        text.push('\n');
        text.push_str(advice);
    }
}

/// Add a status reply's advice about the job's files to its rendered text.
pub(crate) fn append_input_advice(text: &mut String, data: &serde_json::Value) {
    let advice = data["remote_input_advice"].as_str();
    if let Some(advice) = advice.filter(|advice| !text.contains(advice)) {
        text.push_str(&format!("\n{advice}"));
    }
}

/// Add the advice about the job's files, keeping the copied note if this reply
/// already has it.
pub fn with_capture_warning(response: &Response) -> Response {
    let copied = ending_input_advice(response) == Some(REMOTE_INPUTS_COPIED_NOTE);
    with_input_advice(response, copied)
}

/// Keep launch, detach and recovered status replies consistent until the runner's
/// Accepted stream record confirms input capture. The warning tells the caller
/// what to wait for, which makes sense only for a task still in flight; a reply
/// that already carries a finished status is returned as is.
/// A live reply always names the phase, even when the reply it wraps carries
/// no phase of its own (the worker-limit and drain-detach replies only carry
/// `status`), so an agent waiting on acceptance never sees a phaseless task.
pub fn with_input_advice(response: &Response, copied: bool) -> Response {
    let mut response = Response {
        id: response.id.clone(),
        success: response.success,
        data: response.data.clone(),
        notices: response.notices.clone(),
    };
    if !reply_announces_live_task(&response) {
        return response;
    }
    // An attach can report queueing or execution without replaying Accepted.
    // Keep that evidence instead of relabelling the job as input capture.
    if response.data["phase"]
        .as_str()
        .is_none_or(|phase| phase == "submitting")
    {
        response.data["status"] = json!("starting");
        response.data["phase"] = json!("submitting");
        response.data["remote_phase"] = json!("submitting");
    }
    let field = live_output_field(&response);
    let mut output = response.data[field].as_str().unwrap_or("").to_owned();
    if let Some(prefix) = output
        .strip_suffix(REMOTE_INPUT_CAPTURE_WARNING)
        .or_else(|| output.strip_suffix(REMOTE_INPUT_CAPTURE_WARNING_WITHOUT_STATUS))
        .or_else(|| output.strip_suffix(REMOTE_INPUTS_COPIED_NOTE))
    {
        output = prefix.trim_end_matches('\n').to_owned();
    }
    if let Some(note) = response.data["remote_admission_note"].as_str() {
        if !output.contains(note) {
            output.push('\n');
            output.push_str(note);
        }
    }
    output.push('\n');
    output.push_str(remote_input_advice(copied));
    response.data[field] = json!(output);
    response
}

/// The reply for an explicit `runon` task whose runner has not confirmed input
/// capture. A reply that would announce a live task (status `running` or
/// `starting`, or no status at all) is checked against the task's saved state first: a task that already ended
/// (refused, failed, outcome unknown, killed or completed) before `Accepted`
/// shows that saved outcome, rendered as a finished command's reply with its
/// advice and without the capture warning, so the caller is never told to wait
/// for an acceptance that will not come. A task still in
/// flight gets the `starting` reply with the capture warning.
pub fn runon_uncaptured_reply(
    registry: &crate::bash_background::BgTaskRegistry,
    task_id: &str,
    session: &str,
    response: &Response,
) -> Response {
    if reply_announces_live_task(response) {
        if let Some(snapshot) = registry
            .observed_status(
                task_id,
                session,
                crate::bash_background::output::RUNNING_OUTPUT_PREVIEW_BYTES,
            )
            .filter(|snapshot| snapshot.info.status.is_terminal())
        {
            return foreground_result_response(&response.id, snapshot);
        }
    }
    let mut response = Response {
        id: response.id.clone(),
        success: response.success,
        data: response.data.clone(),
        notices: response.notices.clone(),
    };
    if let Some(note) = registry
        .runon_launch_state(task_id, session)
        .and_then(|launch| launch.admission_note)
    {
        response.data["remote_admission_note"] = json!(note);
    }
    with_input_advice(&response, registry.runon_inputs_copied(task_id, session))
}

/// Whether this reply describes a task still in flight (`running`, `starting`,
/// or no status at all), which `with_capture_warning` presents as `starting`.
pub fn reply_announces_live_task(response: &Response) -> bool {
    matches!(
        response.data["status"].as_str(),
        None | Some("running" | "starting")
    )
}

/// Add the line that says what an accepted job waits for before its command
/// starts. A finished task's reply and an error stay as they are.
pub fn with_waiting_line(mut response: Response, line: Option<String>) -> Response {
    let Some(line) = line.filter(|_| response.success && reply_announces_live_task(&response))
    else {
        return response;
    };
    let field = live_output_field(&response);
    let mut output = response.data[field].as_str().unwrap_or("").to_owned();
    if !output.contains(&line) {
        if !output.is_empty() {
            output.push('\n');
        }
        output.push_str(&line);
        response.data[field] = json!(output);
    }
    response.data["remote_admission_note"] = json!(line);
    response
}

/// Annotate a live remote task reply with its input-capture state, or with what
/// the job waits for once the runner has accepted it.
pub fn with_runon_capture_state(
    registry: &crate::bash_background::BgTaskRegistry,
    task_id: &str,
    session: &str,
    response: Response,
) -> Response {
    if registry.runon_inputs_captured(task_id, session) == Some(false) {
        runon_uncaptured_reply(registry, task_id, session, &response)
    } else {
        let line = registry
            .runon_launch_state(task_id, session)
            .and_then(|launch| launch.admission_note);
        with_folder_wait_line(
            registry,
            task_id,
            session,
            with_waiting_line(response, line),
        )
    }
}

/// Add the line about a folder that macOS hasn't opened for the command yet.
fn with_folder_wait_line(
    registry: &crate::bash_background::BgTaskRegistry,
    task_id: &str,
    session: &str,
    mut response: Response,
) -> Response {
    if !response.success || !reply_announces_live_task(&response) {
        return response;
    }
    if let Some(line) = registry.take_folder_wait_line(task_id, session) {
        let field = live_output_field(&response);
        let mut output = response.data[field].as_str().unwrap_or("").to_owned();
        push_line(&mut output, &line);
        response.data[field] = json!(output);
    }
    response
}

/// A finished task's reply. It never carries the input-capture warning: that
/// warning asks the caller to wait for an acceptance that a finished task will
/// not get, even when the runner never confirmed capture.
pub fn foreground_result_response(request_id: &str, snapshot: BgTaskSnapshot) -> Response {
    finished_reply(request_id, snapshot, true)
}

/// [`foreground_result_response`] for a caller that may run without the
/// CortexKit service, which `service` says.
fn finished_reply(request_id: &str, snapshot: BgTaskSnapshot, service: bool) -> Response {
    let task_line = foreground_task_line(&snapshot);
    let (mut output, foreground_envelope) =
        if let Some(envelope) = snapshot.bash_output_list_envelope.as_ref() {
            let trailer = crate::list_surfaces::bash::envelope_trailer(envelope);
            let mut foreground_snapshot = snapshot.clone();
            foreground_snapshot.output_preview = foreground_snapshot
                .output_preview
                .strip_suffix(&trailer)
                .unwrap_or(&foreground_snapshot.output_preview)
                .trim_end_matches('\n')
                .to_string();
            // The envelope replaces the legacy output-path truncation clause. Exit and
            // timeout diagnostics still render before the final canonical trailer.
            foreground_snapshot.output_truncated = false;
            let mut output = format_foreground_result(&foreground_snapshot);
            if let Some(refusal) = &snapshot.sudo_refusal {
                refusal.append_notice(&mut output, None);
            }
            sandbox_refusal::append_notices(
                &mut output,
                snapshot.app_launch_blocked,
                snapshot.escape_advice,
                snapshot.missed_login.as_ref(),
                snapshot.saved_key_write_refused,
                snapshot.macos_exec_refusal,
                snapshot.windows_msys_refusal,
                snapshot.linux_namespace_refusal.as_ref(),
                snapshot.secret_restart_notice_at,
                None,
            );
            push_line(&mut output, &task_line);
            // Formatting may add exit diagnostics, which are not command output lines.
            if !output.is_empty() && !output.ends_with('\n') {
                output.push('\n');
            }
            output.push_str(&trailer);
            (output, Some(envelope.clone()))
        } else {
            let mut output = format_foreground_result(&snapshot);
            if let Some(refusal) = &snapshot.sudo_refusal {
                refusal.append_notice(&mut output, None);
            }
            sandbox_refusal::append_notices(
                &mut output,
                snapshot.app_launch_blocked,
                snapshot.escape_advice,
                snapshot.missed_login.as_ref(),
                snapshot.saved_key_write_refused,
                snapshot.macos_exec_refusal,
                snapshot.windows_msys_refusal,
                snapshot.linux_namespace_refusal.as_ref(),
                snapshot.secret_restart_notice_at,
                None,
            );
            push_line(&mut output, &task_line);
            (output, None)
        };
    if let Some(note) = snapshot.program_door_result_note.as_deref() {
        let trailer = foreground_envelope
            .as_ref()
            .map(crate::list_surfaces::bash::envelope_trailer);
        crate::local_secret::refusal::append_ending_line(&mut output, note, trailer.as_deref());
    }
    if snapshot.settings_protection_notice {
        let trailer = foreground_envelope
            .as_ref()
            .map(crate::list_surfaces::bash::envelope_trailer);
        crate::local_secret::refusal::append_ending_line(
            &mut output,
            aft_base::settings_notes::PROTECTION_NOTICE,
            trailer.as_deref(),
        );
    }
    if let Some(report) = &snapshot.changed_files {
        push_line(&mut output, &report.text);
    }
    if let Some(refusal) = &snapshot.remote_refusal {
        return Response::error_with_data(
            request_id,
            refusal.code,
            &refusal.message,
            refusal.reply_data(json!({
                "task_id": snapshot.info.task_id,
                "status": snapshot.info.status,
                "exit_code": snapshot.exit_code,
                "output": output,
            })),
        );
    }
    // A build-server run that fell back to this computer has no refusal of its
    // own. Its reason is all that says why it didn't start.
    if snapshot.info.status_reason.as_deref() == Some(NO_FILE_HANDLES) {
        return Response::error_with_data(
            request_id,
            NO_FILE_HANDLES_CODE,
            NO_FILE_HANDLES,
            json!({
                "task_id": snapshot.info.task_id,
                "status": snapshot.info.status,
                "exit_code": snapshot.exit_code,
                "output": output,
                "retryable": true,
            }),
        );
    }
    if snapshot.sandbox_native
        && snapshot.sandbox_unavailable
        && snapshot.exit_code
            == Some(i64::from(
                crate::sandbox_spawn::SANDBOX_UNAVAILABLE_EXIT_CODE,
            ))
    {
        // The launcher prints its reason into the command's output, and the
        // reply drops everything but the message.
        crate::slog_warn!(
            "native sandbox failed before command execution: task={} {}",
            snapshot.info.task_id,
            start_failure::refusal_line(&output).unwrap_or("no reason in the output")
        );
        let message = start_failure::message(&output, service);
        return Response::error_with_data(
            request_id,
            "sandbox_unavailable",
            &message,
            json!({
                "task_id": snapshot.info.task_id,
                "exit_code": snapshot.exit_code,
                "output": output,
            }),
        );
    }
    let timed_out = snapshot.info.status == BgTaskStatus::TimedOut;
    let mut data = json!({
        "output": output,
        "task_id": snapshot.info.task_id,
        "status": snapshot.info.status,
        "mode": snapshot.info.mode,
        "exit_code": snapshot.exit_code,
        "output_preview": snapshot.output_preview,
        "output_truncated": snapshot.output_truncated,
        "truncated": snapshot.output_truncated,
        "output_path": snapshot.output_path,
        "timed_out": timed_out,
        "duration_ms": snapshot.info.duration_ms,
    });
    crate::list_surfaces::bash::attach_bash_output_envelope(
        data.as_object_mut()
            .expect("foreground bash data is an object"),
        &foreground_envelope,
    );
    if let Some(report) = &snapshot.changed_files {
        data["_bash_changed_files"] = json!(report);
    }
    if let Some(job_id) = &snapshot.remote_job_id {
        data["remote_job_id"] = json!(job_id);
    }
    if let Some(oom) = &snapshot.remote_oom_kill {
        data["remote_oom_kill"] = json!(oom);
    }
    if let Some(warning) = &snapshot.remote_result_warning {
        data["remote_result_warning"] = json!(warning);
    }
    if let Some(refusal) = &snapshot.sudo_refusal {
        data["sudo_refusal"] = json!(refusal);
    }
    if let Some(mode) = &snapshot.execution_mode {
        data["execution_mode"] = json!(mode);
    }
    Response::success(request_id, data)
}

/// The line naming the task (and its build-server job, for a `runon` task) at
/// the end of a reply for a command that finished within the call, so the
/// caller can still find the task with bash_status. It follows the bracketed
/// diagnostics `format_foreground_result` adds, and comes before any
/// list-envelope trailer, which must stay last.
/// Add `structured_output` to a finished task's reply for callers that consume
/// the result as data: the combined output up to 1 MiB, whether it was cut, and
/// the file holding all of it (or why none can be named). Left out when the
/// task's captures cannot be read.
pub fn attach_structured_output(
    ctx: &AppContext,
    response: &mut Response,
    task_id: &str,
    session_id: &str,
) {
    let Some(structured) = ctx.bash_background().structured_output(task_id, session_id) else {
        return;
    };
    set_structured_output(response, structured);
}

/// Capture the output prefix for Pi scripts. The service sends it separately
/// from model text and leaves it out of the stored reply.
pub fn attach_pi_structured_output(
    ctx: &AppContext,
    response: &mut Response,
    task_id: &str,
    session_id: &str,
) {
    if let Some(structured) = ctx
        .bash_background()
        .structured_output_for_service(task_id, session_id)
    {
        set_structured_output(response, structured);
    }
}

fn set_structured_output(
    response: &mut Response,
    structured: crate::bash_background::buffer::StructuredOutput,
) {
    let mut value = json!({
        "output": structured.output,
        "truncated": structured.truncated,
    });
    if let Some(path) = structured.full_output_path {
        value["full_output_path"] = json!(path);
    }
    if let Some(error) = structured.full_output_error {
        value["full_output_error"] = json!(error);
    }
    response.data["structured_output"] = value;
}

pub(crate) fn foreground_task_line(snapshot: &BgTaskSnapshot) -> String {
    match &snapshot.remote_job_id {
        Some(job_id) => format!("[task {} (job {job_id})]", snapshot.info.task_id),
        None => format!("[task {}]", snapshot.info.task_id),
    }
}

/// Appends `line` to `output` on a line of its own.
fn push_line(output: &mut String, line: &str) {
    if !output.is_empty() && !output.ends_with('\n') {
        output.push('\n');
    }
    output.push_str(line);
}

fn append_bash_reply_notices(
    response: &mut Response,
    duplicate_warning: Option<&str>,
    env_keys: Option<&[String]>,
) {
    if !response.success {
        return;
    }
    let Some(output) = response
        .data
        .get_mut("output")
        .and_then(|value| value.as_str().map(str::to_owned))
    else {
        return;
    };
    let mut notices = Vec::new();
    if let Some(warning) = duplicate_warning {
        notices.push(warning.to_string());
    }
    if let Some(lines) = env_keys.filter(|lines| !lines.is_empty()) {
        // Each configured-environment line already reads as a sentence and
        // never contains a value.
        notices.extend(lines.iter().cloned());
    }
    if notices.is_empty() {
        return;
    }
    // The reply ends with the `[task <id>]` line and, when the output was cut,
    // the `shown N of M lines (cap)` trailer, which must stay the last line.
    // Notices go above both.
    let trailer = response
        .data
        .get(crate::list_surfaces::bash::WIRE_KEY)
        .and_then(|value| {
            serde_json::from_value::<crate::list_envelope::ListEnvelope>(value.clone()).ok()
        })
        .map(|envelope| crate::list_surfaces::bash::envelope_trailer(&envelope));
    let (body, tail) = split_reply_tail(&output, trailer.as_deref());
    let mut combined = body.trim_end_matches('\n').to_string();
    for notice in notices {
        push_line(&mut combined, &notice);
    }
    if !tail.is_empty() {
        push_line(&mut combined, tail);
    }
    if let Some(data) = response.data.as_object_mut() {
        data.insert("output".to_string(), Value::String(combined));
    }
}

fn background_launch_response(
    request_id: &str,
    task_id: &str,
    is_pty: bool,
    worker_session: bool,
    bash_watch_available: bool,
    hints: BashHintNames,
    deadline_note: &str,
) -> Response {
    Response::success(
        request_id,
        json!({
            "output": format!("{}{deadline_note}", format_background_launch(task_id, is_pty, worker_session, bash_watch_available, hints)),
            "task_id": task_id,
            "status": "running",
            "mode": if is_pty { "pty" } else { "pipes" },
        }),
    )
}

fn promotion_response(
    request_id: &str,
    task_id: &str,
    timeout: Option<u64>,
    wait_window_ms: u64,
    worker_session: bool,
    bash_watch_available: bool,
    hints: BashHintNames,
    deadline_note: &str,
) -> Response {
    Response::success(
        request_id,
        json!({
            "output": format!(
                "{}{deadline_note}",
                format_promotion_message(
                    task_id,
                    timeout,
                    wait_window_ms,
                    worker_session,
                    bash_watch_available,
                    hints,
                )
            ),
            "task_id": task_id,
            "status": "running",
        }),
    )
}

fn wait_detach_response(
    request_id: &str,
    task_id: &str,
    worker_session: bool,
    bash_watch_available: bool,
    hints: BashHintNames,
    deadline_note: &str,
) -> Response {
    Response::success(
        request_id,
        json!({
            "output": format!("{}{deadline_note}", format_wait_detach_message(task_id, worker_session, bash_watch_available, hints)),
            "task_id": task_id,
            "status": "running",
        }),
    )
}

fn parse_params(req: &RawRequest) -> Option<BashOrchestrateParams> {
    let raw_params = req
        .params
        .get("params")
        .cloned()
        .unwrap_or_else(|| req.params.clone());
    serde_json::from_value::<BashOrchestrateParams>(raw_params).ok()
}

/// Resolve the foreground wait window, including the test override.
pub fn resolve_foreground_wait_window_ms(configured: u64) -> u64 {
    std::env::var(TEST_FOREGROUND_WAIT_ENV)
        .ok()
        .and_then(|raw| raw.parse::<u64>().ok())
        .unwrap_or(configured)
}

/// The worker wait limit in force: `bash.worker_wait_max_ms`, or the test
/// override (see `TEST_WORKER_WAIT_ENV`).
pub fn worker_wait_max_ms(ctx: &AppContext) -> u64 {
    std::env::var(TEST_WORKER_WAIT_ENV)
        .ok()
        .and_then(|raw| raw.parse::<u64>().ok())
        .unwrap_or_else(|| ctx.config().bash.worker_wait_max_ms)
}

/// Every session's blocking bash call (`wait: true` or `block_to_completion`)
/// is bounded by `bash.worker_wait_max_ms` and the transport-safe fallback cap.
/// Ordinary foreground calls use the
/// shorter foreground window. The cap returns control without changing an
/// explicit command timeout, which still governs the process's lifetime.
pub fn blocking_wait_cap_ms(blocking: bool, limit_ms: u64) -> Option<u64> {
    blocking.then(|| crate::commands::blocking_wait::clamp_worker_wait_ms(limit_ms))
}

/// Choose the foreground wait window for the caller's wait mode.
pub fn select_foreground_wait_window_ms(configured: u64, timeout: Option<u64>, wait: bool) -> u64 {
    if wait {
        timeout.unwrap_or(DEFAULT_FOREGROUND_WAIT_TIMEOUT_MS)
    } else {
        resolve_foreground_wait_window_ms(configured)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bash_background::persistence::BgMode;
    use crate::bash_background::registry::BgTaskSnapshot;
    use crate::bash_background::BgTaskInfo;

    const CATALOG: BashHintNames = BashHintNames::CATALOG;

    #[test]
    fn bash_hint_names_in_pty_launch_follow_the_configured_harness() {
        use crate::harness::Harness;

        let project = tempfile::tempdir().unwrap();
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                project_root: Some(project.path().into()),
                storage_dir: Some(project.path().into()),
                ..Default::default()
            },
        );
        let req: RawRequest = serde_json::from_value(json!({
            "id": "pty-launch", "command": "bash", "params": {"pty": true}
        }))
        .unwrap();
        for (harness, task_arg, mode_arg) in [
            (Harness::Pi, "taskId", "outputMode"),
            (Harness::Opencode, "taskId", "outputMode"),
            (Harness::Runner, "taskId", "outputMode"),
        ] {
            ctx.set_harness(harness);
            let spawn = Response::success(
                &req.id,
                json!({
                    "task_id": "bash-1", "status": "running", "mode": "pty"
                }),
            );
            let DispatchOutcome::Immediate(reply) = build_bash_outcome(&req, &ctx, spawn) else {
                panic!("a PTY launch must reply immediately");
            };
            assert_eq!(reply.data["output"], format!(
                "PTY task started: bash-1. Use bash_status({{ {task_arg}: \"bash-1\", {mode_arg}: \"screen\" }}) to see the visible terminal, bash_write({{ {task_arg}: \"bash-1\", input: ... }}) to send keystrokes. A completion reminder fires automatically when the task exits.\nThis task has no kill deadline."
            ));
        }
    }

    #[cfg(unix)]
    #[test]
    fn quick_terminal_spawn_replies_are_complete() {
        for (background, pty) in [(true, false), (false, true), (false, false)] {
            let project = tempfile::tempdir().unwrap();
            let storage = tempfile::tempdir().unwrap();
            let mut config = crate::config::Config {
                project_root: Some(project.path().into()),
                storage_dir: Some(storage.path().into()),
                ..crate::config::Config::default()
            };
            config.sandbox.profile.head = crate::config::SandboxMode::Off;
            let ctx =
                crate::test_context(Box::new(crate::parser::TreeSitterProvider::new()), config);
            let request: RawRequest = serde_json::from_value(json!({
                "id": "quick-terminal",
                "command": "bash",
                "session_id": "quick-terminal-session",
                "params": {"command": "printf 'quick-output\\n'; exit 7", "background": background, "pty": pty},
            })).unwrap();
            let spawn = crate::tools_test_support::completed_spawn_for_test(request.clone(), &ctx);
            assert_eq!(spawn.data["status"], "failed");
            let task_id = spawn.data["task_id"].as_str().unwrap().to_string();
            let response = match build_bash_outcome(&request, &ctx, spawn) {
                DispatchOutcome::Immediate(response) => response,
                DispatchOutcome::Deferred(_) => panic!("completed task must answer immediately"),
            };
            let text = response.data["output"].as_str().unwrap_or_default();
            assert_eq!(response.data["status"], "failed");
            assert!(
                text.contains(&task_id),
                "reply must name its task: {response:?}"
            );
            if background || pty {
                assert!(
                    text.contains(&format_background_launch(
                        &task_id, pty, false, false, CATALOG
                    )),
                    "launch must include task guidance: {text}"
                );
            } else {
                assert!(text.contains("quick-output"), "{text}");
                assert!(text.contains("[exit code: 7]"), "{text}");
                assert_eq!(response.data["exit_code"], 7);
            }
        }
    }

    #[test]
    fn background_spawn_notices_preserve_terminal_status_and_guidance() {
        let project = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                project_root: Some(project.path().into()),
                storage_dir: Some(storage.path().into()),
                ..crate::config::Config::default()
            },
        );
        for pty in [false, true] {
            let request: RawRequest = serde_json::from_value(json!({
                "id": "terminal-with-notices",
                "command": "bash",
                "params": {"command": "exit 7", "background": true, "pty": pty},
            }))
            .unwrap();
            let spawn = Response::success(
                &request.id,
                json!({
                    "task_id": "finished-task",
                    "status": "failed",
                    "mode": if pty { "pty" } else { "pipes" },
                    "_bash_duplicate_warning": "Duplicate running command: earlier-task",
                    "_bash_env_keys": {"lines": [
                        "Applied these environment variables; values are hidden: BUILD_LABEL (user)."
                    ]},
                }),
            );
            let response = match build_bash_outcome(&request, &ctx, spawn) {
                DispatchOutcome::Immediate(response) => response,
                DispatchOutcome::Deferred(_) => panic!("background launch must answer immediately"),
            };
            assert_eq!(response.data["status"], "failed");
            let output = response.data["output"].as_str().unwrap();
            assert!(
                output.contains(&format_background_launch(
                    "finished-task",
                    pty,
                    false,
                    false,
                    CATALOG,
                )),
                "{output}"
            );
            assert!(
                output.contains("Duplicate running command: earlier-task"),
                "{output}"
            );
            assert!(
                output.contains(
                    "Applied these environment variables; values are hidden: BUILD_LABEL (user)."
                ),
                "{output}"
            );
            assert!(response.data.get("_bash_duplicate_warning").is_none());
            assert!(response.data.get("_bash_env_keys").is_none());
        }
    }

    #[test]
    fn foreground_person_stop_names_the_person_before_the_exit_code() {
        let mut task = snapshot("output", false, None, BgTaskStatus::Killed, Some(137));
        task.info.status_reason = Some("stopped_by_person".into());
        assert_eq!(
            format_foreground_result(&task),
            "output\n[killed (stopped by the person)]\n[exit code: 137]"
        );
    }

    #[test]
    fn foreground_scope_revocation_preserves_old_and_new_reason_text() {
        for reason in [
            "scope revoked",
            crate::bash_background::registry::SCOPE_REVOKED_REASON,
        ] {
            let mut task = snapshot("output", false, None, BgTaskStatus::Killed, Some(137));
            task.info.status_reason = Some(reason.into());
            assert_eq!(
                format_foreground_result(&task),
                "output\n[killed (scope revoked)]\n[exit code: 137]"
            );
        }
    }

    #[test]
    fn bash_changed_files_foreground_block_follows_output_and_is_namespaced() {
        let mut task = snapshot(
            "command output",
            false,
            None,
            BgTaskStatus::Completed,
            Some(0),
        );
        task.changed_files = Some(crate::protocol::Report {
            text: "Files changed while the command ran (changes by other processes may be included):\n  added new.txt".into(),
            files: vec![],
            incomplete: vec![],
            changed_files_list_envelope: crate::list_surfaces::bash::build_changed_files_envelope(1, 1, false, false),
        });
        let response = foreground_result_response("request", task);
        let text = response.data["output"].as_str().unwrap();
        assert!(text.starts_with("command output"));
        assert!(text.ends_with("  added new.txt"));
        assert_eq!(text.matches("Files changed while").count(), 1);
        assert!(response.data["_bash_changed_files"].is_object());
    }

    #[test]
    fn linux_namespace_refusal_appears_in_the_direct_reply_and_status() {
        const DIAGNOSTIC: &str = "unshare: unshare failed: No space left on device";
        const NOTICE: &str = "The sandbox doesn't let a command create its own user namespace, which container builds need. Ask to run this command outside the sandbox.";
        let mut task = snapshot(DIAGNOSTIC, false, None, BgTaskStatus::Failed, Some(1));
        task.linux_namespace_refusal = serde_json::from_value(json!({ "can_ask": true })).unwrap();
        let reply = foreground_result_response("request", task.clone());
        assert_eq!(
            reply.data["output"],
            format!("{DIAGNOSTIC}\n[exit code: 1]\n{NOTICE}\n[task bash-test]")
        );
        crate::commands::bash_status::append_ending_notices(&mut task);
        assert_eq!(task.output_preview, format!("{DIAGNOSTIC}\n{NOTICE}"));
        assert!(serde_json::to_value(task)
            .unwrap()
            .get("linux_namespace_refusal")
            .is_none());
    }

    #[test]
    fn windows_msys_refusal_appears_below_output_in_the_direct_reply_and_status() {
        const CRASH: &str = r"git.exe: *** fatal error - NtCreateDirectoryObject(\BaseNamedObjects\msys-2.0S5-example): 0xC0000022";
        const NOTICE: &str = "Git hooks and Git Bash can't start in the sandbox with this Git for Windows. They work from version 2.98.0 on. Ask to run this command outside the sandbox.";
        for with_envelope in [false, true] {
            let mut task = snapshot(CRASH, false, None, BgTaskStatus::Failed, Some(1));
            task.windows_msys_refusal = serde_json::from_value(json!({ "can_ask": true })).unwrap();
            let trailer = if with_envelope {
                let envelope = crate::list_surfaces::bash::build_bash_output_envelope(1, 2)
                    .expect("one of two lines is a cut");
                let trailer = format!(
                    "\n{}",
                    crate::list_surfaces::bash::envelope_trailer(&envelope)
                );
                task.output_preview.push_str(&trailer);
                task.bash_output_list_envelope = Some(envelope);
                trailer
            } else {
                String::new()
            };

            let reply = foreground_result_response("request", task.clone());
            assert_eq!(
                reply.data["output"],
                format!("{CRASH}\n[exit code: 1]\n{NOTICE}\n[task bash-test]{trailer}")
            );
            assert_eq!(reply.data["output_preview"], format!("{CRASH}{trailer}"));
            crate::commands::bash_status::append_ending_notices(&mut task);
            assert_eq!(task.output_preview, format!("{CRASH}\n{NOTICE}{trailer}"));
            let status = serde_json::to_value(task).unwrap();
            assert!(status.get("windows_msys_refusal").is_none());
        }
    }

    fn snapshot(
        output_preview: &str,
        output_truncated: bool,
        output_path: Option<&str>,
        status: BgTaskStatus,
        exit_code: Option<i64>,
    ) -> BgTaskSnapshot {
        BgTaskSnapshot {
            program_door_result_note: None,
            execution_mode: None,
            sudo_refusal: None,
            app_launch_blocked: false,
            escape_advice: Default::default(),
            missed_login: None,
            saved_key_write_refused: false,
            secret_restart_notice_at: None,
            macos_exec_refusal: None,
            windows_msys_refusal: None,
            linux_namespace_refusal: None,
            settings_protection_notice: false,
            changed_files: None,
            exit_marker_unavailable: None,
            info: BgTaskInfo {
                task_id: "bash-test".to_string(),
                status,
                command: "echo test".to_string(),
                mode: BgMode::Pipes,
                started_at: 0,
                duration_ms: Some(1),
                status_reason: None,
            },
            display_command: None,
            description: None,
            finished_at: None,
            exit_code,
            timeout_cleanup: None,
            timeout_waiting_on_local_approval: false,
            ssh_disconnect_after_question: false,
            child_pid: None,
            workdir: "/tmp".to_string(),
            output_preview: output_preview.to_string(),
            bash_output_list_envelope: None,
            output_truncated,
            output_incomplete: false,
            output_path: output_path.map(str::to_string),
            stderr_path: None,
            pty_rows: None,
            pty_cols: None,
            pty_screen: None,
            scanner_report: Vec::new(),
            sandbox_native: false,
            sandbox_unavailable: false,
            remote_refusal: None,
            remote_oom_kill: None,
            remote_result_warning: None,
            remote_inputs_captured: None,
            remote_inputs_copied: false,
            phase: None,
            live_descendants: Some(Vec::new()),
            live_descendants_omitted: 0,
            live_descendants_unavailable: None,
            live_descendants_summary: None,
            kill_signaled: false,
            kill_reached: 0,
            kill_state_warning: None,
            remote_cancel: None,
            stop_evidence: None,
            hard_kill: None,
            elapsed_ms: None,
            remote_job_id: None,
            remote_phase_note: None,
            remote_not_started: false,
        }
    }

    #[test]
    fn a_stop_that_could_not_be_confirmed_says_so_in_the_commands_own_answer() {
        const LINE: &str =
            "AFT could not confirm that all child processes stopped; some may still be running.";
        for (status, exit, expected) in [
            (BgTaskStatus::Killed, 137, Some(LINE.to_string())),
            (BgTaskStatus::Failed, 137, Some(LINE.to_string())),
            (
                BgTaskStatus::TimedOut,
                124,
                Some(format!("The command timed out. {LINE}")),
            ),
            (BgTaskStatus::Completed, 0, None),
        ] {
            let mut task = snapshot("output", false, None, status, Some(exit));
            task.timeout_cleanup = Some(crate::bash_background::process::TimeoutCleanup {
                incomplete: true,
                observed_survivors: 0,
            });
            let response = foreground_result_response("stop", task);
            let output = response.data["output"].as_str().unwrap();
            let lines = output.lines().filter(|line| line.contains(LINE));
            assert_eq!(
                lines.collect::<Vec<_>>(),
                expected.iter().map(String::as_str).collect::<Vec<_>>(),
                "{output}"
            );
        }
    }

    #[test]
    fn sudo_refusal_renders_once_in_foreground_and_status_outside_command_output() {
        use crate::local_secret::refusal::SudoRefusal;
        let mut snapshot = snapshot("command output", false, None, BgTaskStatus::Failed, Some(1));
        snapshot.sudo_refusal = Some(SudoRefusal::PasswordRejected);
        snapshot.execution_mode = Some("host_sudo".into());
        let line = SudoRefusal::PasswordRejected.refusal().render();
        assert!(!snapshot.output_preview.contains(&line));
        let foreground = foreground_result_response("sudo", snapshot.clone());
        let output = foreground.data["output"].as_str().unwrap();
        assert_eq!(output.matches(&line).count(), 1);
        assert!(output.contains(&format!("{line}\n[task bash-test]")));
        crate::commands::bash_status::append_ending_notices(&mut snapshot);
        assert_eq!(snapshot.output_preview.matches(&line).count(), 1);
    }

    #[test]
    fn ssh_disconnect_note_is_only_added_to_failed_results_with_evidence() {
        const NOTE: &str = "SSH reported a lost connection after the sign-in question. Check what ran before trying again.";
        const OUTPUT: &str = "client_loop: send disconnect: Broken pipe";
        for (status, exit, evidence, count) in [
            (BgTaskStatus::Failed, 17, true, 1),
            (BgTaskStatus::Failed, 255, false, 0),
            (BgTaskStatus::Completed, 0, true, 0),
            (BgTaskStatus::TimedOut, 124, true, 0),
        ] {
            let waiting = status == BgTaskStatus::TimedOut;
            let mut snapshot = snapshot(OUTPUT, false, None, status, Some(exit));
            snapshot.ssh_disconnect_after_question = evidence;
            snapshot.timeout_waiting_on_local_approval = waiting;
            let foreground = foreground_result_response("ssh", snapshot.clone());
            let text = foreground.data["output"].as_str().unwrap();
            assert_eq!(
                text.lines().filter(|line| *line == NOTE).count(),
                count,
                "{text}"
            );
            crate::commands::bash_status::append_ending_notices(&mut snapshot);
            let preview = &snapshot.output_preview;
            assert_eq!(
                preview.lines().filter(|line| *line == NOTE).count(),
                count,
                "{preview}"
            );
        }
    }

    #[test]
    fn app_launch_notice_renders_once_in_foreground_and_status_below_the_output() {
        use crate::bash_background::closed_login::EscapeAdvice;
        const BASE: &str = "AFT's sandbox blocks opening apps, files and links from this shell.";
        const NOTICE: &str = "AFT's sandbox blocks opening apps, files and links from this shell. If you need it, run the command again with escape_sandbox.";
        for (offered, expected) in [
            (true, NOTICE.to_owned()),
            (
                false,
                format!("{BASE} If you need it, ask the person to run the command."),
            ),
        ] {
            let mut snapshot =
                snapshot("command output", false, None, BgTaskStatus::Failed, Some(1));
            let plain = foreground_result_response("plain", snapshot.clone());
            assert!(!plain.data["output"].as_str().unwrap().contains(BASE));
            snapshot.app_launch_blocked = true;
            snapshot.escape_advice = EscapeAdvice::from_schema(true, Some(offered));
            let foreground = foreground_result_response("blocked", snapshot.clone());
            let output = foreground.data["output"].as_str().unwrap();
            assert_eq!(output.matches(BASE).count(), 1);
            assert!(
                output.contains(&format!("{expected}\n[task bash-test]")),
                "{output}"
            );
            crate::commands::bash_status::append_ending_notices(&mut snapshot);
            assert_eq!(
                snapshot.output_preview,
                format!("command output\n{expected}")
            );
        }
    }

    #[test]
    fn secret_restart_notice_is_below_output_and_before_the_list_trailer() {
        const NOTICE: &str = "AFT restarted at 22:10 UTC while this command ran. Its saved keys and sign-ins stopped working then; run it again if it still needed them.";
        let envelope = crate::list_surfaces::bash::build_bash_output_envelope(1, 2).unwrap();
        let trailer = crate::list_surfaces::bash::envelope_trailer(&envelope);
        let preview = format!("command output\n{trailer}");
        let at = (24 * 60 + 22 * 60 + 10) * 60_000 + 59_999;

        let mut running = snapshot(&preview, false, None, BgTaskStatus::Running, None);
        running.secret_restart_notice_at = Some(at);
        running.bash_output_list_envelope = Some(envelope.clone());
        crate::commands::bash_status::append_ending_notices(&mut running);
        assert_eq!(
            running.output_preview,
            format!("command output\n{NOTICE}\n{trailer}")
        );

        let mut finished = snapshot(&preview, false, None, BgTaskStatus::Completed, Some(0));
        finished.secret_restart_notice_at = Some(at);
        finished.bash_output_list_envelope = Some(envelope);
        let reply = foreground_result_response("request", finished);
        assert_eq!(
            reply.data["output"],
            format!("command output\n{NOTICE}\n[task bash-test]\n{trailer}")
        );
        assert_eq!(reply.data["output_preview"], preview);
    }

    #[test]
    fn saved_key_write_notice_renders_once_in_foreground_and_status() {
        const LINE: &str = "This command ran in the closed sandbox, because its text names a saved key ({{ck-secret:…}}). There it can't read saved logins, and it can write only in the project, $TMPDIR and other allowed places.";
        let mut snapshot = snapshot("command output", false, None, BgTaskStatus::Failed, Some(1));
        snapshot.saved_key_write_refused = true;
        let foreground = foreground_result_response("refused", snapshot.clone());
        let output = foreground.data["output"].as_str().unwrap();
        assert_eq!(output.matches(LINE).count(), 1);
        assert!(output.contains(&format!("{LINE}\n[task bash-test]")));
        crate::commands::bash_status::append_ending_notices(&mut snapshot);
        assert_eq!(snapshot.output_preview, format!("command output\n{LINE}"));
    }

    #[test]
    fn closed_login_notice_renders_once_in_foreground_and_status_below_the_output() {
        use crate::bash_background::closed_login::{EscapeAdvice, MissedLogin, NOTICE, WAY_OUT};
        assert_eq!(NOTICE, "AFT's sandbox keeps the person's saved logins closed to this shell, so `{program}` finds none, even if they are logged in.");
        assert_eq!(
            WAY_OUT,
            "If you need that login, run the command again with escape_sandbox."
        );
        let program = aft_db::login_files::LoginProgram::Gh;
        let closed = "AFT's sandbox keeps the person's saved logins closed to this shell, so `gh` finds none, even if they are logged in.";
        for can_ask in [true, false] {
            let missed = MissedLogin::Program {
                program,
                escape_advice: EscapeAdvice::from_schema(can_ask, Some(can_ask)),
            };
            let line = if can_ask {
                format!("{closed} {WAY_OUT}")
            } else {
                closed.to_owned()
            };
            let mut snapshot =
                snapshot("command output", false, None, BgTaskStatus::Failed, Some(4));
            snapshot.missed_login = Some(missed);
            let foreground = foreground_result_response("closed", snapshot.clone());
            let output = foreground.data["output"].as_str().unwrap();
            assert_eq!(output.matches(closed).count(), 1, "{output}");
            assert!(
                output.contains(&format!("{line}\n[task bash-test]")),
                "{output}"
            );
            crate::commands::bash_status::append_ending_notices(&mut snapshot);
            assert_eq!(snapshot.output_preview, format!("command output\n{line}"));
        }
    }

    #[test]
    fn closed_login_place_renders_after_success_in_foreground_and_status() {
        use crate::bash_background::closed_login::MissedLogin;
        let line = "AFT's sandbox keeps ~/.ssh closed to this shell, so its files look as if they weren't there.";
        let mut snapshot = snapshot("listing", false, None, BgTaskStatus::Completed, Some(0));
        snapshot.missed_login = Some(MissedLogin::Place {
            place: "~/.ssh".into(),
            escape_advice: Default::default(),
        });
        let foreground = foreground_result_response("closed", snapshot.clone());
        let output = foreground.data["output"].as_str().unwrap();
        assert_eq!(output.matches(line).count(), 1, "{output}");
        assert!(
            output.contains(&format!("listing\n{line}\n[task bash-test]")),
            "{output}"
        );
        crate::commands::bash_status::append_ending_notices(&mut snapshot);
        assert_eq!(snapshot.output_preview, format!("listing\n{line}"));
    }

    #[test]
    fn program_floor_hint_replaces_the_old_line_in_foreground_and_status() {
        use crate::bash_background::closed_login::{EscapeAdvice, MissedLogin};
        let line = "The login of `vercel` is closed to commands in the sandbox. Start `vercel` by its name, without a path: the person is asked, and only it runs outside.";
        let mut snapshot = snapshot("command output", false, None, BgTaskStatus::Failed, Some(1));
        snapshot.missed_login = Some(MissedLogin::ProgramFloor {
            floor_program: "vercel".into(),
            socket: false,
            by_name: true,
            escape_advice: EscapeAdvice::from_schema(true, Some(true)),
        });
        let foreground = foreground_result_response("closed", snapshot.clone());
        assert_eq!(
            foreground.data["output"],
            format!("command output\n[exit code: 1]\n{line}\n[task bash-test]")
        );
        crate::commands::bash_status::append_ending_notices(&mut snapshot);
        assert_eq!(snapshot.output_preview, format!("command output\n{line}"));
    }

    #[test]
    fn capture_warning_names_submitting_phase_without_a_prior_phase() {
        // The worker-limit and drain-detach replies wrapped for an unaccepted
        // runon task carry `status` but no phase of their own. The capture
        // reply built from them must still name the phase, so an agent that
        // timed out waiting for acceptance never sees a phaseless task.
        let base = Response::success(
            "uncaptured",
            json!({"task_id": "task", "status": "running", "output": "launch"}),
        );
        let reply = with_capture_warning(&base);
        assert_eq!(reply.data["status"], "starting", "{reply:?}");
        assert_eq!(reply.data["phase"], "submitting", "{reply:?}");
        assert_eq!(reply.data["remote_phase"], "submitting", "{reply:?}");
        assert!(reply.data["output"]
            .as_str()
            .unwrap()
            .ends_with(REMOTE_INPUT_CAPTURE_WARNING));
    }

    #[test]
    fn copied_inputs_replace_the_capture_warning_in_replies_and_rendered_text() {
        let base = Response::success(
            "copied",
            json!({"task_id": "task", "status": "running", "output": "launch"}),
        );
        let waiting = with_capture_warning(&base);
        let mut text = waiting.data["output"].as_str().unwrap().to_owned();
        let copied = with_input_advice(&waiting, true);
        let expected = "launch\nThe build server has its copy of your files. You can edit them or remove the folder.";
        assert_eq!(copied.data["output"], expected);
        // A later wrapper that doesn't know the state keeps the note.
        assert_eq!(with_capture_warning(&copied).data["output"], expected);
        sync_input_advice(&mut text, &copied);
        assert_eq!(text, expected);
        sync_input_advice(&mut text, &copied);
        assert_eq!(text, expected, "the note is added once");
        assert!(copied.data.get("remote_inputs_copied").is_none());
    }

    #[test]
    fn runon_foreground_refusal_is_a_structured_error_not_a_command_failure() {
        let mut refused = snapshot("", false, None, BgTaskStatus::Failed, None);
        refused.remote_refusal = Some(crate::bash_background::registry::RemoteRefusal {
            code: "remote_unavailable",
            message: "runon refused: remote refused: unreachable; command was not run; retry, or omit runon to run locally".into(),
        });
        let response = foreground_result_response("refused", refused);
        assert!(!response.success, "{response:?}");
        assert_eq!(response.data["code"], "remote_unavailable");
        assert_eq!(response.data["task_id"], "bash-test");
        assert!(response.data["message"]
            .as_str()
            .unwrap()
            .contains("remote refused: unreachable"));

        assert!(response.data.get("retryable").is_none());

        let mut no_handles = snapshot("", false, None, BgTaskStatus::Failed, None);
        no_handles.remote_refusal = Some(crate::bash_background::registry::RemoteRefusal {
            code: NO_FILE_HANDLES_CODE,
            message: NO_FILE_HANDLES.into(),
        });
        let mut fallback = snapshot("", false, None, BgTaskStatus::FateUnknown, None);
        fallback.info.status_reason = Some(NO_FILE_HANDLES.into());
        for snapshot in [no_handles, fallback] {
            let response = foreground_result_response("no-handles", snapshot);
            assert_eq!(response.data["code"], "spawn_no_file_handles");
            assert_eq!(response.data["message"], NO_FILE_HANDLES);
            assert_eq!(response.data["retryable"], true);
        }

        let failed = snapshot("command failed", false, None, BgTaskStatus::Failed, Some(1));
        let response = foreground_result_response("failed", failed);
        assert!(
            response.success,
            "ordinary command exit is not a remote refusal: {response:?}"
        );
        assert_eq!(response.data["exit_code"], 1);
    }

    /// Without a status line, a command AFT lost track of reads like a success.
    #[test]
    fn foreground_reply_says_when_the_outcome_is_unknown() {
        let unknown = |preview: &str, reason: &str| {
            let mut snapshot = snapshot(preview, false, None, BgTaskStatus::FateUnknown, None);
            snapshot.info.status_reason = Some(reason.into());
            snapshot
        };
        assert_eq!(
            format_foreground_result(&unknown("partial", "the stop could not be confirmed")),
            "Task bash-test: fate_unknown\npartial\n[the stop could not be confirmed]"
        );
        assert_eq!(
            format_foreground_result(&unknown(
                "",
                crate::bash_background::PTY_EXIT_STATUS_UNKNOWN_REASON
            )),
            "Task bash-test: exit status unknown (AFT could not read how it ended)"
        );
        let label = crate::bash_background::registry::person_stop_label(Some(
            crate::bash_background::registry::STOPPED_BY_PERSON_REASON,
        ))
        .unwrap();
        assert_eq!(
            format_foreground_result(&unknown(
                "",
                crate::bash_background::registry::STOPPED_BY_PERSON_REASON
            )),
            format!("Task bash-test: fate_unknown\n[{label}]")
        );
        // A remote task's output already ends with its own sentence.
        let sentence = "remote outcome unknown; not resubmitted: connection lost";
        let mut remote = unknown(sentence, sentence);
        remote.remote_inputs_captured = Some(false);
        assert_eq!(format_foreground_result(&remote), sentence);
    }

    #[test]
    fn native_launcher_exit_78_is_a_structured_sandbox_error() {
        let mut snapshot = snapshot(
            "sandbox_unavailable: backend failed",
            false,
            None,
            BgTaskStatus::Failed,
            Some(i64::from(
                crate::sandbox_spawn::SANDBOX_UNAVAILABLE_EXIT_CODE,
            )),
        );
        snapshot.sandbox_native = true;
        snapshot.sandbox_unavailable = true;

        let response = foreground_result_response("sandbox-failed", snapshot);
        assert!(!response.success);
        assert_eq!(
            response
                .data
                .get("code")
                .and_then(serde_json::Value::as_str),
            Some("sandbox_unavailable")
        );
        #[cfg(windows)]
        let expected = "AFT couldn't start the Windows sandbox, so the command didn't run.";
        #[cfg(not(windows))]
        let expected = "The command didn't run, because its sandbox couldn't start: backend failed. Ask the person to run `ck doctor`.";
        assert_eq!(response.data["message"].as_str(), Some(expected));
    }

    #[test]
    fn native_command_exit_78_is_not_misreported_as_launcher_failure() {
        let mut snapshot = snapshot(
            "command selected exit 78",
            false,
            None,
            BgTaskStatus::Failed,
            Some(i64::from(
                crate::sandbox_spawn::SANDBOX_UNAVAILABLE_EXIT_CODE,
            )),
        );
        snapshot.sandbox_native = true;

        let response = foreground_result_response("command-exit-78", snapshot);
        assert!(response.success);
        assert_eq!(
            response
                .data
                .get("exit_code")
                .and_then(serde_json::Value::as_i64),
            Some(i64::from(
                crate::sandbox_spawn::SANDBOX_UNAVAILABLE_EXIT_CODE
            ))
        );
    }

    #[test]
    fn inline_completion_names_its_task_and_remote_job() {
        let local = snapshot("hello\n", false, None, BgTaskStatus::Completed, Some(0));
        let response = foreground_result_response("local", local);
        assert_eq!(response.data["output"], "hello\n[task bash-test]");
        assert!(response.data.get("remote_job_id").is_none(), "{response:?}");

        let mut failed = snapshot("boom", false, None, BgTaskStatus::Failed, Some(2));
        failed.remote_job_id = Some("0192a64a-1234-7000-8000-000000000001".into());
        let response = foreground_result_response("remote", failed);
        assert_eq!(
            response.data["output"],
            "boom\n[exit code: 2]\n[task bash-test (job 0192a64a-1234-7000-8000-000000000001)]"
        );
        assert_eq!(
            response.data["remote_job_id"],
            "0192a64a-1234-7000-8000-000000000001"
        );
    }

    #[test]
    fn decide_bash_step_returns_done_for_terminal_snapshot_even_at_deadline() {
        let snapshot = snapshot("done", false, None, BgTaskStatus::Completed, Some(0));
        let now = Instant::now();

        match decide_bash_step(snapshot, now, false, false, now, "req-terminal") {
            BashStep::Done(response) => {
                assert_eq!(response.id, "req-terminal");
                assert!(response.success);
                assert_eq!(response.data["status"], json!("completed"));
                assert_eq!(response.data["output"], json!("done\n[task bash-test]"));
            }
            BashStep::Promote => panic!("terminal snapshot should not promote"),
            BashStep::Wait => panic!("terminal snapshot should not wait"),
        }
    }

    #[test]
    fn decide_bash_step_promotes_at_deadline_when_not_blocking() {
        let snapshot = snapshot("running", false, None, BgTaskStatus::Running, None);
        let now = Instant::now();

        match decide_bash_step(snapshot, now, false, false, now, "req-promote") {
            BashStep::Promote => {}
            BashStep::Done(_) => panic!("running snapshot should not finish"),
            BashStep::Wait => panic!("deadline should promote when not blocking"),
        }
    }

    #[test]
    fn caller_wait_promotes_at_resume_without_changing_the_command_clock() {
        use std::sync::atomic::{AtomicU64, Ordering};
        let suspend = Box::leak(Box::new(AtomicU64::new(0)));
        let now = Instant::now();
        let clock =
            crate::commands::blocking_wait::ReplyBudget::new(now, None).with_suspend_clock(suspend);
        let deadline = now + Duration::from_secs(270);
        suspend.store(2_000_000, Ordering::SeqCst);
        let running = snapshot("running", false, None, BgTaskStatus::Running, None);
        assert!(matches!(
            decide_bash_step(running, deadline, false, false, clock.now(), "resume"),
            BashStep::Promote
        ));
        assert!(Instant::now() < deadline);
    }

    #[test]
    fn decide_bash_step_waits_before_deadline() {
        let snapshot = snapshot("running", false, None, BgTaskStatus::Running, None);
        let now = Instant::now();

        match decide_bash_step(
            snapshot,
            now + Duration::from_millis(1),
            false,
            false,
            now,
            "req-wait",
        ) {
            BashStep::Wait => {}
            BashStep::Done(_) => panic!("running snapshot should not finish"),
            BashStep::Promote => panic!("snapshot should wait before the deadline"),
        }
    }

    #[test]
    fn decide_bash_step_never_promotes_when_blocking_to_completion() {
        let snapshot = snapshot("running", false, None, BgTaskStatus::Running, None);
        let now = Instant::now();

        match decide_bash_step(snapshot, now, true, false, now, "req-block") {
            BashStep::Wait => {}
            BashStep::Done(_) => panic!("running snapshot should not finish"),
            BashStep::Promote => panic!("block_to_completion should suppress promotion"),
        }
    }

    #[test]
    fn program_door_queue_gives_each_foreground_card_its_own_wait_window() {
        use crate::bash_background::registry::ProgramDoorWait;
        let started = Instant::now();
        let window = Duration::from_secs(8);
        let first = ProgramDoorWait {
            opened_at: started + Duration::from_secs(10),
            line: "Waiting for the person to allow `vercel one`.".into(),
        };
        let second = ProgramDoorWait {
            opened_at: started + Duration::from_secs(15),
            line: "Waiting for the person to allow `vercel two`.".into(),
        };
        let step = |wait: Option<&ProgramDoorWait>, now| {
            let deadline =
                program_door_handback_deadline(true, wait.map(|card| card.opened_at), window);
            decide_bash_step(
                snapshot("running", false, None, BgTaskStatus::Running, None),
                deadline.unwrap_or(started + window),
                deadline.is_none(),
                false,
                now,
                "door-wait",
            )
        };
        assert!(matches!(
            step(Some(&first), started + Duration::from_secs(14)),
            BashStep::Wait
        ));
        assert!(matches!(
            step(None, started + Duration::from_secs(14)),
            BashStep::Wait
        ));
        assert!(matches!(
            step(Some(&first), started + Duration::from_secs(18)),
            BashStep::Promote
        ));
        assert!(matches!(
            step(Some(&second), started + Duration::from_secs(18)),
            BashStep::Wait
        ));
        assert!(matches!(
            step(Some(&second), started + Duration::from_secs(23)),
            BashStep::Promote
        ));
        assert!(program_door_handback_deadline(false, Some(first.opened_at), window).is_none());
        let mut reply = Response::success(
            "door-wait",
            json!({"task_id": "bash-door", "status": "running", "output": "background"}),
        );
        append_program_door_wait(&mut reply, &second.line);
        assert_eq!(
            reply.data["output"],
            "background\nWaiting for the person to allow `vercel two`."
        );
    }

    #[test]
    fn select_foreground_wait_window_uses_timeout_budget_for_wait_true() {
        assert_eq!(
            select_foreground_wait_window_ms(8_000, Some(250), true),
            250
        );
        assert_eq!(
            select_foreground_wait_window_ms(8_000, None, true),
            DEFAULT_FOREGROUND_WAIT_TIMEOUT_MS
        );
    }

    /// Blocking calls are capped independently of role; ordinary foreground
    /// calls still use the shorter promotion window.
    #[test]
    fn blocking_wait_cap_applies_to_every_blocking_call() {
        assert_eq!(blocking_wait_cap_ms(true, 90_000), Some(90_000));
        assert_eq!(blocking_wait_cap_ms(false, 90_000), None);
    }

    #[test]
    fn remote_handback_budget_obeys_configured_all_session_cap() {
        let cap = blocking_wait_cap_ms(true, 250);
        assert_eq!(remote_block_handback_ms(Some(5_000), cap), 250);
        assert_eq!(remote_block_handback_ms(None, cap), 250);
        assert_eq!(remote_block_handback_ms(Some(100), cap), 100);
        assert_eq!(remote_block_handback_ms(Some(5_000), None), 5_000);
        assert_eq!(remote_block_handback_ms(None, None), 1_800_000);
        assert_eq!(
            remote_block_handback_ms(Some(9_000_000), Some(7_200_000)),
            1_800_000
        );
    }

    #[test]
    fn worker_wait_cap_waits_for_timeout_when_kill_deadline_is_at_the_cap() {
        assert!(worker_kill_deadline_within_handoff_margin(Some(
            Duration::ZERO
        )));
    }

    #[test]
    fn worker_wait_cap_hands_off_when_timeout_is_beyond_the_margin() {
        let remaining = Some(WORKER_KILL_HANDOFF_MARGIN + Duration::from_millis(1));
        assert!(!worker_kill_deadline_within_handoff_margin(remaining));
        let running = snapshot("still running", false, None, BgTaskStatus::Running, None);
        let now = Instant::now();
        match decide_bash_step(
            running,
            now,
            false,
            worker_kill_deadline_within_handoff_margin(remaining),
            now,
            "req-handoff",
        ) {
            BashStep::Promote => {}
            BashStep::Done(_) => panic!("running task should not finish"),
            BashStep::Wait => panic!("deadline beyond the margin should hand off"),
        }
    }

    #[test]
    fn worker_wait_cap_returns_timeout_terminal_instead_of_handoff() {
        let now = Instant::now();
        let running = snapshot("still running", false, None, BgTaskStatus::Running, None);
        match decide_bash_step(
            running,
            now,
            false,
            worker_kill_deadline_within_handoff_margin(Some(Duration::ZERO)),
            now,
            "req-timeout-terminal",
        ) {
            BashStep::Wait => {}
            BashStep::Done(_) => panic!("running task must wait for its timeout terminal"),
            BashStep::Promote => panic!("nearby kill deadline must not hand off"),
        }

        let timed_out = snapshot("timed out", false, None, BgTaskStatus::TimedOut, Some(124));
        match decide_bash_step(
            timed_out,
            now,
            false,
            worker_kill_deadline_within_handoff_margin(Some(Duration::ZERO)),
            now,
            "req-timeout-terminal",
        ) {
            BashStep::Done(response) => {
                let output = response.data["output"].as_str().unwrap();
                assert_eq!(response.data["status"], json!("timed_out"));
                assert_eq!(response.data["exit_code"], json!(124));
                assert!(output.contains("timed out"), "{output}");
                assert!(!output.contains("worker wait limit"), "{output}");
            }
            BashStep::Promote => panic!("timed-out task must not hand off"),
            BashStep::Wait => panic!("terminal snapshot must return immediately"),
        }
    }

    /// The reply names the configured limit, says the command was not killed,
    /// and offers the way to stop it.
    #[test]
    fn worker_wait_limit_message_names_the_configured_limit() {
        let text = format_worker_wait_limit_message(
            "bash-cap",
            5_400_000,
            5_401_000,
            Some("line 1\nline 2\n"),
            WaitLimitCaller::RunnerWorker,
            true,
            CATALOG,
        );
        assert!(text.contains("It has run for 5401s"), "{text}");
        assert!(text.ends_with("Recent output:\nline 1\nline 2"), "{text}");
        assert!(format_worker_wait_limit_message(
            "bash-cap",
            60_000,
            60_000,
            Some(""),
            WaitLimitCaller::RunnerWorker,
            true,
            CATALOG,
        )
        .ends_with("No output yet."));
        let unread = format_worker_wait_limit_message(
            "bash-cap",
            60_000,
            60_000,
            None,
            WaitLimitCaller::RunnerWorker,
            true,
            CATALOG,
        );
        assert!(
            unread.ends_with(
                "Its output was not read for this reply; use bash_status({ taskId: \"bash-cap\" }) to see it."
            ),
            "{unread}"
        );
        assert!(!unread.contains("No output yet"), "{unread}");
        assert!(text.contains("still running after 90 minutes"), "{text}");
        assert!(!text.contains("bash.worker_wait_max_ms"), "{text}");
        assert!(text.contains("it was not killed"), "{text}");
        assert!(
            text.contains("Its result reaches you when it ends, even after you end your turn."),
            "{text}"
        );
        assert!(
            text.contains("bash_kill({ taskId: \"bash-cap\" })"),
            "{text}"
        );
        assert!(text.contains("Wait for it again to keep waiting"), "{text}");
        assert!(!text.contains("completion reminder"), "{text}");
        assert_eq!(format_wait_limit(1_800_000), "30 minutes");
        assert_eq!(format_wait_limit(60_000), "1 minute");
        assert_eq!(format_wait_limit(1_500), "1.5s");
    }

    /// A main session is woken by a completion reminder, so its wait-limit
    /// reply must promise one instead of saying the task won't wake it.
    #[test]
    fn main_session_wait_limit_reply_promises_completion_reminder() {
        let text = format_worker_wait_limit_message(
            "bash-main",
            120_000,
            120_100,
            Some(""),
            WaitLimitCaller::Primary,
            false,
            CATALOG,
        );
        assert!(
            !text.contains("won't wake you"),
            "main-session reply must not say the task won't wake it: {text}"
        );
        assert!(
            text.contains("A completion notice will bring the result."),
            "main-session reply must promise the reminder: {text}"
        );
        assert!(
            !text.contains("the worker wait limit"),
            "main-session reply must not name the worker wait limit: {text}"
        );
        assert!(
            text.contains("Inspect its output with bash_status({ taskId: \"bash-main\" })"),
            "main-session reply points at output inspection, not a finish check: {text}"
        );
    }

    /// Keep the elapsed time and task controls when passing the worker
    /// a still-running command.
    #[test]
    fn worker_wait_limit_message_preserves_task_controls_and_elapsed_time() {
        assert_eq!(
            format_worker_wait_limit_message(
                "bash-cap",
                5_400_000,
                5_401_000,
                Some("line 1\nline 2\n"),
                WaitLimitCaller::RunnerWorker,
                true,
                CATALOG,
            ),
            "The command is still running after 90 minutes, so it now runs in the background as bash-cap; it was not killed. Its result reaches you when it ends, even after you end your turn. It has run for 5401s. Wait for it again to keep waiting (each wait lasts up to 90 minutes, and while you keep waiting it is not killed for running long), inspect it with bash_status({ taskId: \"bash-cap\" }), or stop it with bash_kill({ taskId: \"bash-cap\" }) if it should have finished by now. Don't report a result until it finishes.\nRecent output:\nline 1\nline 2"
        );
        assert_eq!(
            format_worker_wait_limit_message(
                "bash-1",
                60_000,
                60_000,
                Some(""),
                WaitLimitCaller::PluginWorker,
                false,
                CATALOG,
            ),
            "The command is still running after 1 minute, so it now runs in the background as bash-1; it was not killed. It has run for 60s. It won't wake you when it finishes. Use bash_status({ taskId: \"bash-1\" }) to check whether it has finished or inspect output, or stop it with bash_kill({ taskId: \"bash-1\" }) if it should have finished by now. Don't report a result until it finishes.\nNo output yet."
        );
    }

    /// Both main-session forms promise the completion reminder; the watch
    /// form keeps its keep-waiting step and the no-watch form points at
    /// output inspection.
    #[test]
    fn main_session_wait_limit_message_both_forms() {
        assert_eq!(
            format_worker_wait_limit_message(
                "bash-main",
                120_000,
                120_100,
                Some("line 1"),
                WaitLimitCaller::Primary,
                true,
                CATALOG,
            ),
            "The wait ended; the command is still running in the background as bash-main. A completion notice will bring the result. It has run for 120.1s. Don't poll bash_status. Wait for it again to keep waiting (each wait lasts up to 2 minutes, and while you keep waiting it is not killed for running long), inspect it with bash_status({ taskId: \"bash-main\" }), or stop it with bash_kill({ taskId: \"bash-main\" }) if it should have finished by now. Don't report a result until it finishes.\nRecent output:\nline 1"
        );
        assert_eq!(
            format_worker_wait_limit_message("bash-main", 120_000, 120_100, None, WaitLimitCaller::Primary, false, CATALOG),
            "The wait ended; the command is still running in the background as bash-main. A completion notice will bring the result. It has run for 120.1s. Don't poll bash_status. Inspect its output with bash_status({ taskId: \"bash-main\" }), or stop it with bash_kill({ taskId: \"bash-main\" }) if it should have finished by now. Don't report a result until it finishes.\nIts output was not read for this reply; use bash_status({ taskId: \"bash-main\" }) to see it."
        );
    }

    #[test]
    fn kill_deadline_message_uses_command_start_and_names_its_source() {
        let started_at_ms = 1_700_000_000_000;
        let now_ms = started_at_ms + 18 * 60_000;
        let deadline_at =
            crate::subc_format::format_unix_millis_utc((started_at_ms + 30 * 60_000) as i64);
        let default_text = kill_deadline_sentence_at(
            Some(HardKillDeadline {
                limit_ms: 30 * 60_000,
                source: HardKillSource::Default,
            }),
            started_at_ms,
            now_ms,
            false,
        );
        assert!(
            default_text.contains(&format!("at {deadline_at}, when it has run 30 minutes")),
            "{default_text}"
        );
        assert!(
            default_text.contains("its default background limit"),
            "{default_text}"
        );
        assert!(
            default_text.contains("about 12 minutes remain"),
            "{default_text}"
        );

        let explicit_text = kill_deadline_sentence_at(
            Some(HardKillDeadline {
                limit_ms: 30 * 60_000,
                source: HardKillSource::Timeout,
            }),
            started_at_ms,
            now_ms,
            false,
        );
        assert!(
            explicit_text.contains("(the `timeout` you passed)"),
            "{explicit_text}"
        );
        assert!(
            !explicit_text.contains("default background limit"),
            "{explicit_text}"
        );
        assert!(
            explicit_text.contains("about 12 minutes remain"),
            "{explicit_text}"
        );
    }

    #[test]
    fn kill_deadline_sentence_matches_the_typescript_shared_fixture() {
        #[derive(Deserialize)]
        struct Fixture {
            cases: Vec<Case>,
        }
        #[derive(Deserialize)]
        struct Case {
            name: String,
            started_at_ms: u64,
            now_ms: u64,
            limit_ms: u64,
            source: String,
            role: String,
            expected: String,
        }

        let fixture: Fixture = serde_json::from_str(include_str!(
            "../../../../spec/fixtures/bash-kill-deadline-parity.json"
        ))
        .expect("shared kill-deadline fixture parses");
        for case in fixture.cases {
            let source = match case.source.as_str() {
                "default" => HardKillSource::Default,
                "timeout" => HardKillSource::Timeout,
                "scope" => HardKillSource::Scope,
                "scoped_default" => HardKillSource::ScopedDefault,
                other => panic!("unknown hard-kill source: {other}"),
            };
            let actual = kill_deadline_sentence_at(
                Some(HardKillDeadline {
                    limit_ms: case.limit_ms,
                    source,
                }),
                case.started_at_ms,
                case.now_ms,
                case.role == "worker",
            );
            assert_eq!(actual, case.expected, "{}", case.name);
        }
    }

    /// The `shown N of M lines (cap)` trailer must stay the reply's last line,
    /// and the `[task <id>]` line stays directly above it, so notices added
    /// after the reply is built go above both.
    #[test]
    fn reply_notices_go_above_the_task_line_and_the_truncation_trailer() {
        let mut task = snapshot("", false, None, BgTaskStatus::Completed, Some(0));
        let envelope = crate::list_surfaces::bash::build_bash_output_envelope(2, 10)
            .expect("two of ten lines is a cut");
        let trailer = crate::list_surfaces::bash::envelope_trailer(&envelope);
        task.output_preview = format!("line 1\nline 2\n{trailer}");
        task.bash_output_list_envelope = Some(envelope);
        let mut response = foreground_result_response("req", task);
        let keys = [
            "Applied these environment variables; values are hidden: API_KEY (user).".to_string(),
        ];

        append_bash_reply_notices(
            &mut response,
            Some("Same command as the previous call."),
            Some(&keys),
        );

        let output = response.data["output"].as_str().expect("output text");
        assert_eq!(
            output,
            format!(
                "line 1\nline 2\nSame command as the previous call.\n\
                 Applied these environment variables; values are hidden: API_KEY (user).\n\
                 [task bash-test]\n{trailer}"
            )
        );
    }

    #[test]
    fn reply_notices_go_above_the_task_line_without_a_trailer() {
        let task = snapshot("done", false, None, BgTaskStatus::Completed, Some(0));
        let mut response = foreground_result_response("req", task);

        append_bash_reply_notices(&mut response, Some("Same command."), None);

        assert_eq!(
            response.data["output"].as_str(),
            Some("done\nSame command.\n[task bash-test]")
        );
    }

    #[test]
    fn foreground_result_format_matches_typescript_order() {
        let snapshot = snapshot(
            "hello",
            true,
            Some("/tmp/aft-output.txt"),
            BgTaskStatus::TimedOut,
            Some(124),
        );

        assert_eq!(
            format_foreground_result(&snapshot),
            "hello\n[output truncated; full output at /tmp/aft-output.txt]\n[command timed out]\n[exit code: 124]"
        );
    }

    #[test]
    fn format_seconds_strips_integer_decimal_and_keeps_tenths() {
        assert_eq!(format_seconds(8_000), "8s");
        assert_eq!(format_seconds(5_500), "5.5s");
        assert_eq!(format_seconds(14_999), "15s");
    }

    #[test]
    fn promotion_message_matches_opencode_copy() {
        assert_eq!(
            format_promotion_message("bash-123", Some(5_500), 8_000, false, false, CATALOG),
            "Foreground bash didn't finish within 5.5s and was promoted to background: bash-123. A completion reminder will be delivered automatically; use bash_status({ taskId: \"bash-123\" }) to inspect output or bash_kill({ taskId: \"bash-123\" }) to terminate."
        );
    }

    #[test]
    fn wait_detach_message_mentions_user_message() {
        assert_eq!(
            format_wait_detach_message("bash-123", false, false, CATALOG),
            "Foreground bash is running in background as bash-123. A completion reminder will be delivered automatically; use bash_status({ taskId: \"bash-123\" }) to inspect output or bash_kill({ taskId: \"bash-123\" }) to terminate.\nDetached because a message arrived."
        );
    }

    #[test]
    fn background_launch_messages_match_opencode_copy() {
        assert_eq!(
            format_background_launch("bash-bg", false, false, false, CATALOG),
            "Background task started: bash-bg. A completion reminder will be delivered automatically; don't poll bash_status."
        );
        assert_eq!(
            format_background_launch("bash-pty", true, false, false, CATALOG),
            "PTY task started: bash-pty. Use bash_status({ taskId: \"bash-pty\", outputMode: \"screen\" }) to see the visible terminal, bash_write({ taskId: \"bash-pty\", input: ... }) to send keystrokes. A completion reminder fires automatically when the task exits."
        );
    }

    /// A delegated worker is never woken by a completion reminder, so no
    /// hand-off text it can receive may promise one; a primary's text is
    /// unchanged.
    #[test]
    fn hand_off_texts_are_worded_per_role() {
        let worker = [
            format_background_launch("bash-bg", false, true, true, CATALOG),
            format_background_launch("bash-pty", true, true, true, CATALOG),
            format_promotion_message("bash-123", None, 8_000, true, true, CATALOG),
            format_wait_detach_message("bash-123", true, true, CATALOG),
            format_module_drain_detach_message("bash-123", true, true, CATALOG),
        ];
        for text in &worker {
            assert!(!text.contains("completion reminder"), "{text}");
            assert!(!text.contains("end the turn"), "{text}");
            assert!(text.contains("won't wake you"), "{text}");
        }
        let primary = [
            format_background_launch("bash-bg", false, false, false, CATALOG),
            format_background_launch("bash-pty", true, false, false, CATALOG),
            format_promotion_message("bash-123", None, 8_000, false, false, CATALOG),
            format_wait_detach_message("bash-123", false, false, CATALOG),
            format_module_drain_detach_message("bash-123", false, false, CATALOG),
        ];
        for text in &primary {
            assert!(text.contains("completion reminder"), "{text}");
        }
    }

    #[test]
    fn wait_limit_reply_for_a_job_that_has_not_started_changes_only_what_says_it_runs() {
        for (caller, started, not_started) in [
            (
                WaitLimitCaller::RunnerWorker,
                "The command is still running after 10 minutes, so it now runs in the background as bash-1; it was not killed.",
                "The command hasn't started yet, after 10 minutes; it keeps waiting in the background as bash-1 and was not killed.",
            ),
            (
                WaitLimitCaller::PluginWorker,
                "The command is still running after 10 minutes, so it now runs in the background as bash-1; it was not killed.",
                "The command hasn't started yet, after 10 minutes; it keeps waiting in the background as bash-1 and was not killed.",
            ),
            (
                WaitLimitCaller::Primary,
                "The wait ended; the command is still running in the background as bash-1. A completion notice will bring the result.",
                "The wait ended; the command hasn't started yet, after 10 minutes. It keeps waiting in the background as bash-1. A completion notice will bring the result.",
            ),
        ] {
            let running = format_worker_wait_limit_message(
                "bash-1", 600_000, 600_000, Some(""), caller, true, CATALOG,
            );
            let waiting = format_not_started_wait_limit_message(
                "bash-1", 600_000, Some(""), caller, true, CATALOG,
            );
            assert!(waiting.starts_with(not_started), "{waiting}");
            assert!(running.contains(" It has run for 600s."), "{running}");
            assert_eq!(
                waiting,
                running
                    .replace(started, not_started)
                    .replace(" It has run for 600s.", "")
            );
        }
    }

    #[test]
    fn worker_handoffs_name_bash_watch_only_when_the_catalog_serves_it() {
        let without_watch = [
            format_background_launch("bash-1", false, true, false, CATALOG),
            format_promotion_message("bash-1", None, 15_000, true, false, CATALOG),
            format_wait_detach_message("bash-1", true, false, CATALOG),
            format_module_drain_detach_message("bash-1", true, false, CATALOG),
            format_worker_wait_limit_message(
                "bash-1",
                1_800_000,
                1_800_000,
                Some(""),
                WaitLimitCaller::PluginWorker,
                false,
                CATALOG,
            ),
        ];
        for text in &without_watch {
            assert!(!text.contains("bash_watch"), "{text}");
            assert!(
                text.contains("bash_status({ taskId: \"bash-1\" })"),
                "{text}"
            );
            assert!(text.contains("bash_kill({ taskId: \"bash-1\" })"), "{text}");
        }

        assert!(
            without_watch[0].contains("use bash_status"),
            "{}",
            without_watch[0]
        );
        for text in &without_watch[1..4] {
            assert!(
                text.contains("check whether it has finished before you report a result"),
                "{text}"
            );
        }
        assert!(
            without_watch[4].contains("Use bash_status"),
            "{}",
            without_watch[4]
        );

        let with_watch = [
            format_background_launch("bash-1", false, true, true, CATALOG),
            format_promotion_message("bash-1", None, 15_000, true, true, CATALOG),
            format_wait_detach_message("bash-1", true, true, CATALOG),
            format_module_drain_detach_message("bash-1", true, true, CATALOG),
            format_worker_wait_limit_message(
                "bash-1",
                1_800_000,
                1_800_000,
                Some(""),
                WaitLimitCaller::PluginWorker,
                true,
                CATALOG,
            ),
        ];
        for text in &with_watch {
            assert!(!text.contains("completion reminder"), "{text}");
        }
        assert_eq!(
            with_watch[0],
            "Background task started: bash-1. It won't wake you when it finishes, so wait for it before you report a result."
        );
        assert!(
            with_watch[2].starts_with(
                "Foreground bash is running in background as bash-1. It won't wake you when it finishes, so wait for it before you report a result; use bash_status"
            ),
            "{}",
            with_watch[2]
        );
        assert!(
            with_watch[2].ends_with("Detached because a message arrived."),
            "{}",
            with_watch[2]
        );
        assert!(
            with_watch[4].contains("Wait for it again to keep waiting"),
            "worker wait-cap wording changed: {}",
            with_watch[4]
        );
    }
}
