use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::bash_rewrite::notices::{self, Notice, Target};
use crate::context::AppContext;
use crate::logging::ToolCallCaller;
use crate::protocol::{RawRequest, Response};
use crate::subc_translate::clear_meaning;

#[cfg(test)]
mod backup_bookkeeping_tests;
#[cfg(test)]
mod concurrent_change_tests;
#[cfg(test)]
mod outline_wait_probe;
#[cfg(test)]
mod pipeline_path_tests;
#[cfg(test)]
mod repeat_observation_tests;
use crate::clock::ThreadCpuSample;
#[allow(unused_imports)]
pub(crate) use crate::tool_progress as progress;

pub type DispatchFn<'a> = dyn Fn(RawRequest, &AppContext) -> Response + 'a;

/// Commands that never create mutation backups or undo post-state records.
/// Cache/index maintenance by a reader does not make it a file mutation.
/// Keep unknown commands on the bookkeeping path, including every edit,
/// safety operation and shell command. The standalone tool-call envelope
/// has the same property as its named tool; its arguments cannot change it.
pub fn is_read_only_request(request: &RawRequest) -> bool {
    let command = if request.command == "tool_call" {
        let Some(name) = request.params.get("name").and_then(Value::as_str) else {
            return false;
        };
        name
    } else {
        &request.command
    };
    crate::command_lane_policy::is_read_only_command(
        command.strip_prefix("aft_").unwrap_or(command),
    )
}

/// Records, when dropped, what the mutations of the request on this thread
/// installed, so a later undo can tell AFT's own result from a change made
/// outside AFT. Hold it around every handler that can write files. A handler
/// that panics finishes its undo steps too, rather than leaving them open for
/// some later request.
pub struct FinishUndoSteps<'a>(pub &'a AppContext);

impl Drop for FinishUndoSteps<'_> {
    fn drop(&mut self) {
        self.0.backup().lock().finish_undo_steps();
        self.0.complete_history_cache_release();
    }
}

/// Finalizes a formatted tool result. It receives the agent-visible text so the finalizer can
/// append trailing lines (the AFT status bar) that every transport then delivers unchanged.
pub type FinalizeFn<'a> = dyn Fn(&mut Response, &mut String) + 'a;
/// Also receives whether the normalized call is an agent-visible (non-preview) call.
pub type AgentFinalizeFn<'a> = dyn Fn(&mut Response, &mut String, bool) + 'a;

#[cfg(test)]
thread_local! {
    /// Every string a prepare asked the edit translator to classify as a glob
    /// or a file, recorded for the tests that pin how much filesystem
    /// validation a prepare does.
    static EDIT_TARGET_PROBES: std::cell::RefCell<Vec<String>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

#[cfg(test)]
fn record_edit_target_probe(resolved: &str) {
    EDIT_TARGET_PROBES.with(|probes| probes.borrow_mut().push(resolved.to_string()));
}

#[cfg(test)]
pub(crate) fn take_edit_target_probes_for_test() -> Vec<String> {
    EDIT_TARGET_PROBES.with(|probes| std::mem::take(&mut *probes.borrow_mut()))
}

/// Wall and optional thread-CPU timestamps for one subc tool call. Synchronous
/// boundaries read thread CPU on Linux/macOS; Windows lacks a sufficiently fine
/// clock and reports unknown CPU. Sampling does not perform file I/O.
///
/// Causal wait state is harvested on the executor worker at `mark_execute_done`
/// because `PhaseTrace::new` and `finish` run on different threads than execute.
#[derive(Debug)]
pub struct PhaseTrace {
    frame_decoded: Instant,
    frame_decoded_unix_ms: u64,
    caller: Option<ToolCallCaller>,
    arrival_order: u64,
    stop_owner: Option<cortexkit_role_tool_provider::stop_session::SessionKey>,
    launch_restore_wait: std::time::Duration,
    step_wait: Duration,
    dispatch_polled: bool,
    pre_dispatch_wait: Option<(&'static str, Instant)>,
    pre_dispatch_attributed: Duration,
    pre_dispatch_stages: Vec<(&'static str, Duration)>,
    executor_submitted: Option<Instant>,
    job_admitted: Option<Instant>,
    queue_observation: Option<crate::executor::QueueObservation>,
    setup_done: Option<Instant>,
    translate_done: Option<Instant>,
    execute_done: Option<Instant>,
    format_done: Option<Instant>,
    finalize_done: Option<Instant>,
    cpu: PhaseCpuTrace,
    waiting_on: WaitingOn,
    waiting_on_build_id: Option<String>,
    wait_ms: u64,
    intentional_wait: bool,
    arg_shape: Option<String>,
    edit_phases: Option<String>,
    deferred_search_waits: Option<std::sync::Arc<std::sync::Mutex<Option<String>>>>,
}

#[derive(Debug, Clone, Copy)]
pub struct ToolCallEgressTiming {
    pub enqueued: Instant,
    pub dequeued: Instant,
    pub write_started: Instant,
    pub write_finished: Instant,
    pub frame_bytes: usize,
    pub queue_depth: usize,
    pub writer_active_at_enqueue: bool,
    pub writer_queue_was_full: bool,
    pub reserve_timeouts: u32,
    pub prepare_cpu: Option<Duration>,
}

#[derive(Debug, Default)]
struct PhaseCpuTrace {
    job_admitted: Option<ThreadCpuSample>,
    setup_done: Option<ThreadCpuSample>,
    translate_done: Option<ThreadCpuSample>,
    execute_done: Option<ThreadCpuSample>,
    format_done: Option<ThreadCpuSample>,
    finalize_done: Option<ThreadCpuSample>,
    execute_suspended: bool,
}

pub(crate) use aft_engine::read_trace;

pub use crate::tool_progress::{ToolCallPhaseCpu, ToolCallPhaseDurations, WaitingOn};

impl PhaseTrace {
    pub fn caller_or(&self, fallback: ToolCallCaller) -> ToolCallCaller {
        self.caller.unwrap_or(fallback)
    }

    pub fn with_arrival_order(mut self, order: u64) -> Self {
        self.arrival_order = order;
        self
    }

    pub fn arrival_order(&self) -> u64 {
        self.arrival_order
    }

    pub fn set_stop_owner(
        &mut self,
        owner: Option<cortexkit_role_tool_provider::stop_session::SessionKey>,
    ) {
        self.stop_owner = owner;
    }

    pub fn stop_owner(&self) -> Option<&cortexkit_role_tool_provider::stop_session::SessionKey> {
        self.stop_owner.as_ref()
    }

    /// Return the time the tool call was received.
    pub fn received_at(&self) -> Instant {
        self.frame_decoded
    }

    /// The Unix clock sample paired with the monotonic receipt time.
    pub fn received_at_unix_ms(&self) -> u64 {
        self.frame_decoded_unix_ms
    }

    /// Return the time spent waiting for a launch restore.
    pub fn launch_restore_wait(&self) -> std::time::Duration {
        self.launch_restore_wait
    }

    /// Record time spent waiting for a launch restore.
    pub fn note_launch_restore_wait(&mut self, elapsed: std::time::Duration) {
        self.launch_restore_wait = elapsed;
    }

    /// Time spent waiting for earlier calls of the model step, for calls that
    /// may wait longer than the ordinary step deadline.
    pub fn step_wait(&self) -> Duration {
        self.step_wait
    }

    /// Set aside the step wait so it does not spend the later admission budgets.
    pub fn note_step_wait(&mut self, elapsed: Duration) {
        self.step_wait = elapsed;
    }

    /// Where the short budgets of the call's later admission waits start:
    /// receipt, moved forward by `step_wait`. A call may be held for longer
    /// than those budgets, and must not find them spent when it goes on.
    pub fn wait_budget_start(&self) -> Instant {
        self.frame_decoded + self.step_wait
    }

    pub fn new(frame_decoded: Instant) -> Self {
        Self::new_with_receipt_clock(
            frame_decoded,
            crate::bash_background::persistence::unix_millis(),
        )
    }

    /// Construct a trace from an explicit pair of receipt clock samples.
    pub fn new_with_receipt_clock(frame_decoded: Instant, frame_decoded_unix_ms: u64) -> Self {
        Self {
            frame_decoded,
            frame_decoded_unix_ms,
            caller: None,
            arrival_order: 0,
            stop_owner: None,
            launch_restore_wait: std::time::Duration::ZERO,
            step_wait: Duration::ZERO,
            dispatch_polled: false,
            pre_dispatch_wait: None,
            pre_dispatch_attributed: Duration::ZERO,
            pre_dispatch_stages: Vec::new(),
            executor_submitted: None,
            job_admitted: None,
            queue_observation: None,
            setup_done: None,
            translate_done: None,
            execute_done: None,
            format_done: None,
            finalize_done: None,
            cpu: PhaseCpuTrace::default(),
            waiting_on: WaitingOn::None,
            waiting_on_build_id: None,
            wait_ms: 0,
            intentional_wait: false,
            arg_shape: None,
            edit_phases: None,
            deferred_search_waits: None,
        }
    }

    /// Mark when the shared ingress loop first handles the frame or resumes it
    /// after a deferred admission stage.
    pub fn mark_dispatch_poll(&mut self) {
        if !self.dispatch_polled {
            self.dispatch_polled = true;
            self.note_pre_dispatch_wait("ingress", self.frame_decoded.elapsed());
        }
        self.finish_pre_dispatch_wait();
    }

    pub fn begin_pre_dispatch_wait(&mut self, stage: &'static str) {
        self.finish_pre_dispatch_wait();
        self.pre_dispatch_wait = Some((stage, Instant::now()));
    }

    fn finish_pre_dispatch_wait(&mut self) {
        if let Some((stage, started)) = self.pre_dispatch_wait.take() {
            self.note_pre_dispatch_wait(stage, started.elapsed());
        }
    }

    fn note_pre_dispatch_wait(&mut self, stage: &'static str, elapsed: Duration) {
        self.pre_dispatch_attributed += elapsed;
        self.note_pre_dispatch_stage(stage, elapsed);
    }

    pub fn note_pre_dispatch_stage(&mut self, stage: &'static str, elapsed: Duration) {
        // Avoid allocating on the common path for a sub-millisecond stage.
        if elapsed < Duration::from_millis(1) {
            return;
        }
        if let Some((_, total)) = self
            .pre_dispatch_stages
            .iter_mut()
            .find(|(name, _)| *name == stage)
        {
            *total += elapsed;
        } else {
            self.pre_dispatch_stages.push((stage, elapsed));
        }
    }

    pub fn mark_executor_submitted(&mut self) {
        self.finish_pre_dispatch_wait();
        self.executor_submitted = Some(Instant::now());
    }

    pub fn mark_job_admitted(&mut self) {
        crate::logging::reset_tool_call_wait();
        crate::logging::reset_edit_phase_times();
        let now = Instant::now();
        self.cpu.job_admitted = ThreadCpuSample::now();
        self.job_admitted = Some(now);
        self.queue_observation = crate::executor::current_queue_observation();
        if let Some(submitted) = self.executor_submitted {
            crate::logging::note_tool_call_queue_ms(
                now.duration_since(submitted)
                    .as_millis()
                    .min(u64::MAX as u128) as u64,
            );
        }
    }

    /// The call reached argument translation; everything since admission was
    /// call-policy setup.
    fn mark_setup_done(&mut self) {
        self.setup_done = Some(Instant::now());
        self.cpu.setup_done = ThreadCpuSample::now();
    }

    fn mark_translate_done(&mut self) {
        self.translate_done = Some(Instant::now());
        self.cpu.translate_done = ThreadCpuSample::now();
    }

    /// Mark the end of synchronous tool execution.
    pub fn mark_execute_done(&mut self) {
        self.execute_done = Some(Instant::now());
        self.cpu.execute_done = ThreadCpuSample::now();
        let (waiting_on, waiting_on_build_id, wait_ms) = crate::logging::take_tool_call_wait();
        self.waiting_on = waiting_on;
        self.waiting_on_build_id = waiting_on_build_id;
        self.wait_ms = wait_ms;
        self.edit_phases = crate::logging::take_edit_phase_times();
    }

    /// Record completion of execution after the deferred wait.
    pub fn mark_execute_done_after_await(&mut self) {
        // Matching endpoint thread IDs cannot detect a hop away and back, nor
        // CPU consumed by unrelated tasks while a deferred response was pending.
        self.cpu.execute_suspended = true;
        self.mark_execute_done();
        if let Some(fields) = self.deferred_search_waits.take() {
            if let Some(fields) = fields
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
            {
                let shape = self.arg_shape.get_or_insert_with(String::new);
                shape.push(' ');
                shape.push_str(&fields);
            }
        }
    }

    /// The cold-search worker records named waits on its own thread; the
    /// terminal response harvests them for the usual slow-call fields.
    /// Capture timing fields for a deferred search waiting for its first index.
    pub fn deferred_search_wait_fields(
        &mut self,
    ) -> std::sync::Arc<std::sync::Mutex<Option<String>>> {
        let fields = std::sync::Arc::new(std::sync::Mutex::new(None));
        self.deferred_search_waits = Some(std::sync::Arc::clone(&fields));
        fields
    }

    /// Record the argument shape the slow-call line reports for this call.
    /// Record the argument shape without retaining the argument values.
    pub fn note_arg_shape(&mut self, shape: String) {
        self.arg_shape = Some(shape);
    }

    /// Record the completion and timing of provider-side reads.
    pub fn mark_provider_read_done(&mut self) {
        // Provider reads have no tool translation, formatting, or finalization
        // phases; keep their executor wait and operation time in the shared trace.
        self.setup_done = self.job_admitted;
        self.cpu.setup_done = self.cpu.job_admitted;
        self.translate_done = self.job_admitted;
        self.cpu.translate_done = self.cpu.job_admitted;
        self.mark_execute_done();
        self.format_done = self.execute_done;
        self.finalize_done = self.execute_done;
        self.cpu.format_done = self.cpu.execute_done;
        self.cpu.finalize_done = self.cpu.execute_done;
    }

    fn mark_format_done(&mut self) {
        self.format_done = Some(Instant::now());
        self.cpu.format_done = ThreadCpuSample::now();
    }

    fn mark_finalize_done(&mut self) {
        self.finalize_done = Some(Instant::now());
        self.cpu.finalize_done = ThreadCpuSample::now();
    }

    pub fn finish(self, egress: ToolCallEgressTiming) -> Option<ToolCallPhaseDurations> {
        let executor_submitted = self.executor_submitted?;
        let job_admitted = self.job_admitted?;
        let translate_done = self.translate_done?;
        let execute_done = self.execute_done?;
        let format_done = self.format_done?;
        let finalize_done = self.finalize_done?;
        let pre_dispatch = executor_submitted.duration_since(self.frame_decoded);
        // A call refused before argument translation started has no setup
        // mark; all of its pre-dispatch time then counts as translate.
        let (setup_done, cpu_setup_done) = match self.setup_done {
            Some(setup_done) => (setup_done, self.cpu.setup_done),
            None => (job_admitted, self.cpu.job_admitted),
        };
        Some(ToolCallPhaseDurations {
            cpu: ToolCallPhaseCpu {
                setup: ThreadCpuSample::elapsed(self.cpu.job_admitted, cpu_setup_done),
                translate: ThreadCpuSample::elapsed(cpu_setup_done, self.cpu.translate_done),
                execute: if self.cpu.execute_suspended {
                    None
                } else {
                    ThreadCpuSample::elapsed(self.cpu.translate_done, self.cpu.execute_done)
                },
                format: ThreadCpuSample::elapsed(self.cpu.execute_done, self.cpu.format_done),
                finalize: ThreadCpuSample::elapsed(self.cpu.format_done, self.cpu.finalize_done),
                egress_prepare: egress.prepare_cpu,
            },
            pre_dispatch,
            pre_dispatch_other: pre_dispatch.saturating_sub(self.pre_dispatch_attributed),
            pre_dispatch_stages: self.pre_dispatch_stages,
            queue: job_admitted.duration_since(executor_submitted),
            queue_observation: self.queue_observation,
            setup: setup_done.duration_since(job_admitted),
            translate: translate_done.saturating_duration_since(setup_done),
            execute: execute_done.duration_since(translate_done),
            format: format_done.duration_since(execute_done),
            finalize: finalize_done.duration_since(format_done),
            egress_enqueue: egress.enqueued.duration_since(finalize_done),
            egress_queue: egress.dequeued.duration_since(egress.enqueued),
            egress_prepare: egress.write_started.duration_since(egress.dequeued),
            egress_write: egress.write_finished.duration_since(egress.write_started),
            egress: egress.write_finished.duration_since(finalize_done),
            frame_bytes: egress.frame_bytes,
            writer_queue_depth: egress.queue_depth,
            writer_active_at_enqueue: egress.writer_active_at_enqueue,
            writer_queue_was_full: egress.writer_queue_was_full,
            writer_reserve_timeouts: egress.reserve_timeouts,
            total: egress.write_finished.duration_since(self.frame_decoded),
            waiting_on: self.waiting_on,
            waiting_on_build_id: self.waiting_on_build_id,
            wait_ms: self.wait_ms,
            intentional_wait: self.intentional_wait,
            arg_shape: self.arg_shape,
            edit_phases: self.edit_phases,
        })
    }
}

pub use crate::tool_call_result::ToolCallResult;

/// Reserve a discriminated seam so bash/PTY/streaming (P3) doesn't force a signature rewrite.
/// Only `Unary` is constructed today. Do NOT build `Stream`.
#[derive(Debug)]
pub enum ToolCallOutcome {
    Unary(ToolCallResult),
}

/// Server-owned settings for a single `tool_call` request.
/// These fields cannot be supplied through the agent's arguments object.
///
/// `Default` gives every setting its off or empty value. Tests that pin a
/// call's reply, such as the tool-call parity test, name only the settings
/// they depend on and take the rest from it, so adding a setting does not
/// change them.
#[derive(Debug, Clone, Default)]
pub struct ToolCallContext {
    pub project_root: PathBuf,
    pub session_id: Option<String>,
    pub request_id: String,
    pub diagnostics_on_edit: bool,
    pub preview: bool,
    /// Plugin-computed registration fact carried by transports whose bind
    /// protocol cannot include configure-time process state.
    pub edit_slot_survives: Option<bool>,
    /// Whether configure's immediate registration-downgrade warning was discarded
    /// by this transport and must be reported on the first tool call instead.
    pub report_registration_downgrade: bool,
    /// A v1 route serves the standard edit schema without changing plugin bindings.
    pub standard_edit_grammar: bool,
    /// For a runner head's call, the key its head catalog recorded its edit
    /// mode under in aft.db (see [`resolve_head_edit_mode`]). That recorded
    /// mode, not `standard_edit_grammar`, decides how its `edit` and `read`
    /// calls are decoded. `None` for every other caller.
    pub head_catalog_key: Option<crate::db::remote_exec::PolicyKey>,
    /// The session's `disabled_tools` as resolved when it connected. A subc
    /// route carries its own bind-time list because routes with different
    /// harnesses can share one root context; `None` uses the configure
    /// snapshot in the root's config.
    pub disabled_tools: Option<std::sync::Arc<Vec<String>>>,
    /// The caller is a delegated worker session (see
    /// [`RawRequest::worker_session`]). It decides how the repeat breaker and
    /// bash hand-off texts are worded, and it lets a worker's `wait: true`
    /// bash call run without the default hard kill.
    pub worker_session: bool,
    /// The caller's names for AFT's command and patch tools, from its request
    /// envelope (see [`RawRequest::host_tool_names`]); `None` when the caller
    /// sent none, which leaves the default names.
    pub host_tool_names: Option<crate::host_tool_names::HostToolNames>,
}

/// Register the session's hashline binding before using the head edit surface.
pub fn ensure_hashline_registration(
    app_ctx: &AppContext,
    project_root: &std::path::Path,
    session: &str,
    edit_slot_survives: Option<bool>,
    report_registration_downgrade: bool,
) -> bool {
    let binding_root = app_ctx
        .canonical_cache_root_opt()
        .unwrap_or_else(|| project_root.to_path_buf());
    let edit_slot_survives = match edit_slot_survives {
        Some(value) => value,
        None if app_ctx.harness_opt().is_some_and(|harness| {
            matches!(
                harness,
                crate::harness::Harness::Opencode | crate::harness::Harness::Pi
            )
        }) && app_ctx
            .hashline_bindings()
            .peek(&binding_root, session)
            .is_none() =>
        {
            false
        }
        None => return false,
    };
    // The read slot is resolved from config on this side of the boundary rather
    // than carried, so the plugin and the core answer "can this session mint a
    // tag?" from the same rule instead of two drifting ones.
    let config = app_ctx.config();
    let registration = app_ctx.hashline_bindings().register(
        &binding_root,
        session.to_string(),
        crate::hashline::integration::RegistrationRequest {
            configured_enabled: config.hashline_enabled,
            edit_slot_survives,
            read_slot_survives: config.read_slot_survives(),
        },
    );
    report_registration_downgrade
        && registration.downgrade.is_some()
        && !registration.stores_preserved
}

/// The root a session's hashline binding is registered and captured under.
/// Resolve the project root used for a session's hashline binding.
pub fn hashline_binding_root(app_ctx: &AppContext, project_root: &std::path::Path) -> PathBuf {
    app_ctx
        .canonical_cache_root_opt()
        .unwrap_or_else(|| project_root.to_path_buf())
}

/// Whether a runner head's call is decoded with the hashline `edit` grammar:
/// the edit mode its catalog recorded under `key` (see
/// `db::catalog_edit_modes`).
///
/// The head keeps that catalog across AFT restarts, route closes and rebinds,
/// which all drop the session's in-memory hashline binding, so a hashline
/// answer installs the binding again before the call captures it; its `read`
/// then mints tags as it did before. No record, an unreadable one or no
/// database means the standard grammar, as for a head whose catalog was
/// served before edit modes were recorded.
/// Resolve the requested head edit mode to the surface the runtime can use.
pub fn resolve_head_edit_mode(
    app_ctx: &AppContext,
    project_root: &std::path::Path,
    session: &str,
    key: &crate::db::remote_exec::PolicyKey,
) -> bool {
    let Some(db) = app_ctx.db() else {
        return false;
    };
    let recorded = match db.lock() {
        Ok(conn) => crate::db::catalog_edit_modes::lookup(&conn, key),
        Err(_) => return false,
    };
    let hashline = match recorded {
        Ok(mode) => mode == Some(true),
        Err(error) => {
            log::warn!("runner head edit mode unreadable for session {session}: {error}");
            false
        }
    };
    if hashline {
        let root = hashline_binding_root(app_ctx, project_root);
        let bindings = app_ctx.hashline_bindings();
        if !bindings
            .peek(&root, session)
            .is_some_and(|binding| binding.effective())
        {
            bindings.register(
                &root,
                session.to_string(),
                crate::hashline::integration::RegistrationRequest {
                    configured_enabled: true,
                    edit_slot_survives: true,
                    read_slot_survives: true,
                },
            );
        }
    }
    hashline
}

fn attach_hashline_downgrade(response: &mut Response) {
    let warning = crate::commands::configure::hashline_downgrade_warning();
    if let Some(data) = response.data.as_object_mut() {
        match data.get_mut("warnings").and_then(Value::as_array_mut) {
            Some(warnings) => warnings.push(warning),
            None => {
                data.insert("warnings".to_string(), json!([warning]));
            }
        }
    }
}

fn append_hashline_downgrade_text(text: &mut String) {
    text.push_str("\n\n");
    text.push_str(crate::commands::configure::HASHLINE_DOWNGRADE_MESSAGE);
}

/// Tell the caller of a finished call that the project's hashline edit setting
/// is not in effect for its session.
pub(crate) fn report_hashline_downgrade(result: &mut ToolCallResult) {
    attach_hashline_downgrade(&mut result.response);
    append_hashline_downgrade_text(&mut result.text);
}

/// A translated request and whether its requested edit surface was downgraded.
pub struct PreparedToolCall {
    request: RawRequest,
    surface_downgraded: bool,
    reply: PreparedReply,
}

pub struct PreparedReply {
    pub format_context: crate::subc_format::FormatContext,
    agent_visible: bool,
    repeat: Option<RepeatObservation>,
}

impl PreparedToolCall {
    /// Borrow the translated request for preflight without dispatching the tool.
    pub fn request(&self) -> &RawRequest {
        &self.request
    }

    /// Consume the prepared call for dispatch, keeping its downgrade flag for formatting.
    pub fn into_parts(self) -> (RawRequest, bool, PreparedReply) {
        (self.request, self.surface_downgraded, self.reply)
    }
}

/// Translate and prepare a tool call before dispatch.
pub fn prepare_tool_call(
    bare_name: &str,
    args: Value,
    format_context: &crate::subc_format::FormatContext,
    ctx: &ToolCallContext,
    app_ctx: &AppContext,
    phase_trace: Option<&mut PhaseTrace>,
) -> Result<PreparedToolCall, ToolCallResult> {
    prepare_tool_call_inner(
        bare_name,
        args,
        format_context,
        ctx,
        app_ctx,
        phase_trace,
        None,
    )
}

fn prepare_tool_call_inner(
    bare_name: &str,
    args: Value,
    format_context: &crate::subc_format::FormatContext,
    ctx: &ToolCallContext,
    app_ctx: &AppContext,
    mut phase_trace: Option<&mut PhaseTrace>,
    mut repeat: Option<&mut Option<RepeatObservation>>,
) -> Result<PreparedToolCall, ToolCallResult> {
    let _names = format_context.reply_tool_names.enter();
    let _availability = enter_reply_availability(format_context, ctx, app_ctx);
    app_ctx.note_request();
    if let Some(trace) = phase_trace.as_mut() {
        trace.mark_setup_done();
    }
    let runner_context;
    let ctx = if ctx.host_tool_names.is_none()
        && (bare_name == "patch" || (bare_name == "edit" && ctx.standard_edit_grammar))
    {
        runner_context = ToolCallContext {
            host_tool_names: Some(crate::host_tool_names::HostToolNames::runner()),
            ..ctx.clone()
        };
        &runner_context
    } else {
        ctx
    };
    let public_name = match bare_name {
        "apply_patch"
            if ctx
                .host_tool_names
                .as_ref()
                .is_some_and(|names| names.patch() == "patch") =>
        {
            "patch"
        }
        _ => bare_name,
    };
    let capture_repeat = |slot: &mut Option<&mut Option<RepeatObservation>>, arguments: &Value| {
        if let Some(slot) = slot.as_deref_mut() {
            *slot = RepeatObservation::for_agent_call(
                ctx.session_id
                    .as_deref()
                    .unwrap_or(crate::protocol::DEFAULT_SESSION_ID),
                bare_name,
                arguments,
                ctx.preview,
                ctx.worker_session,
                format_context
                    .bash_watch_available
                    .unwrap_or(ctx.worker_session),
            );
        }
    };
    if let Some(admission) = crate::backup::boundary::current_history_admission() {
        if let Some(response) =
            crate::commands::history_access::refusal(admission, bare_name, &args, &ctx.request_id)
        {
            return Err(refusal_result(
                bare_name,
                format_context,
                response,
                false,
                phase_trace,
            ));
        }
    }
    // Refuse disabled calls before hashline registration or translation. The
    // only ambiguous case is a native-looking task call with a padded taskId;
    // recheck that classification after normalizing the keys below.
    let refuse_disabled = |arguments: &Value| match ctx.disabled_tools.as_deref() {
        Some(disabled) => {
            crate::tool_gate::refusal(&ctx.request_id, public_name, arguments, disabled)
        }
        None => crate::tool_gate::refusal(
            &ctx.request_id,
            public_name,
            arguments,
            &app_ctx.config().disabled_tools,
        ),
    };
    let refusal = refuse_disabled(&args);
    if let Some(response) = refusal {
        capture_repeat(&mut repeat, &args);
        return Err(refusal_result(
            bare_name,
            format_context,
            response,
            false,
            phase_trace,
        ));
    }
    if let Some(response) = app_ctx.database_runtime_refusal(&ctx.request_id, bare_name) {
        capture_repeat(&mut repeat, &args);
        return Err(refusal_result(
            bare_name,
            format_context,
            response,
            false,
            phase_trace,
        ));
    }
    if !args.is_object() {
        capture_repeat(&mut repeat, &args);
        return Err(refusal_result(
            bare_name,
            format_context,
            Response::error(
                &ctx.request_id,
                "invalid_request",
                "tool arguments must be an object",
            ),
            false,
            phase_trace,
        ));
    }
    // Inspect must not wait for the manager before its deferred deadline is armed.
    if ctx.worker_session && bare_name != "inspect" {
        app_ctx.disable_rust_cargo_for_worker();
    }
    let mut sanitized_args = strip_agent_preview_arg_owned(args);
    // The translation looks at some paths to tell a folder from a file.
    let _shares = app_ctx.network_share_guard(&ctx.request_id);
    let binding_root = hashline_binding_root(app_ctx, &ctx.project_root);
    let session = ctx
        .session_id
        .as_deref()
        .unwrap_or(crate::protocol::DEFAULT_SESSION_ID);
    // Only `edit` (its grammar) and `read` (its tags) depend on a runner
    // head's recorded edit mode, so no other call reads aft.db for it.
    let standard_edit_grammar = match ctx.head_catalog_key.as_ref() {
        Some(key) if matches!(bare_name, "edit" | "read") => {
            !resolve_head_edit_mode(app_ctx, &ctx.project_root, session, key)
        }
        _ => ctx.standard_edit_grammar,
    };
    let surface_downgraded = !standard_edit_grammar
        && ensure_hashline_registration(
            app_ctx,
            &ctx.project_root,
            session,
            ctx.edit_slot_survives,
            ctx.report_registration_downgrade,
        );
    let binding_guard = app_ctx.hashline_bindings().capture(binding_root, session);
    let translate_context = crate::subc_translate::TranslateContext {
        diagnostics_on_edit: ctx.diagnostics_on_edit,
        preview: ctx.preview,
        effective_hashline: !standard_edit_grammar
            && crate::hashline::integration::effective_for_capture(binding_guard.as_ref()),
    };
    let translated_bare_name = match public_name {
        // The public tool is registered as `aft_inspect`, while hoisted plugin
        // callers normally send the translator's bare `inspect` spelling.
        "aft_inspect" => "inspect",
        _ => public_name,
    };
    let translated_tool = crate::subc_translate::supports_tool(translated_bare_name);
    let was_plumbing = crate::host_tool_names::is_native_plumbing_call(bare_name, &sanitized_args);
    if translated_tool {
        let normalized = crate::subc_translate::normalize_tool_arguments(
            translated_bare_name,
            &mut sanitized_args,
            translate_context.effective_hashline,
        );
        capture_repeat(&mut repeat, &sanitized_args);
        if let Err(error) = normalized {
            return Err(refusal_result(
                bare_name,
                format_context,
                Response::error(&ctx.request_id, error.code, error.message),
                surface_downgraded,
                phase_trace,
            ));
        }
    } else {
        capture_repeat(&mut repeat, &sanitized_args);
    }
    let plumbing = crate::host_tool_names::is_native_plumbing_call(bare_name, &sanitized_args);
    // A padded catalog taskId is an agent call, not exempt native polling.
    if was_plumbing && !plumbing {
        if let Some(response) = refuse_disabled(&sanitized_args) {
            return Err(refusal_result(
                bare_name,
                format_context,
                response,
                surface_downgraded,
                phase_trace,
            ));
        }
    }
    let mut ignored = Vec::new();
    if translated_tool
        && !plumbing
        && clear_meaning::call_only_reads(translated_bare_name, &sanitized_args)
    {
        if let Some(arguments) = sanitized_args.as_object_mut() {
            ignored = clear_meaning::drop_unknown_arguments(arguments, |name| {
                clear_meaning::command_takes(translated_bare_name, name)
            });
        }
    }
    let mut normalized_format = format_context.with_normalized_arguments(
        translated_bare_name,
        &sanitized_args,
        &ctx.project_root,
    );
    normalized_format.argument_notes.ignored.extend(ignored);
    if let Some(trace) = phase_trace.as_mut() {
        trace.caller = Some(if plumbing {
            ToolCallCaller::Plumbing
        } else {
            ToolCallCaller::Agent
        });
    }
    let (command, translated_args) = if translated_tool {
        // An edit target spelled with glob characters may still be an
        // existing file (`app/[id]/page.tsx`). Classify it with the same
        // validation and request id the dispatched command will use.
        let request_id = ctx.request_id.as_str();
        let edit_target_is_glob = |resolved: &str| {
            #[cfg(test)]
            record_edit_target_probe(resolved);
            crate::commands::edit_match::classify_edit_target(resolved, app_ctx, request_id)
                .is_refused_as_pattern(resolved)
        };
        match crate::subc_translate::translate_normalized_arguments(
            translated_bare_name,
            sanitized_args,
            ctx.project_root.as_path(),
            translate_context,
            &edit_target_is_glob,
        ) {
            Ok(translated) => (translated.command, translated.args),
            Err(err) => {
                let response = Response::error(ctx.request_id.clone(), err.code, err.message);
                return Err(refusal_result(
                    bare_name,
                    &normalized_format,
                    response,
                    surface_downgraded,
                    phase_trace,
                ));
            }
        }
    } else {
        let map = match sanitized_args {
            Value::Object(map) => map,
            _ => serde_json::Map::new(),
        };
        (bare_name.to_string(), map)
    };

    let request = match raw_request_from_translated(command, translated_args, ctx) {
        Ok(req) => req,
        Err(error) => {
            let response = Response::error(
                ctx.request_id.clone(),
                "invalid_request",
                format!("failed to build request from tool call: {error}"),
            );
            return Err(refusal_result(
                bare_name,
                &normalized_format,
                response,
                surface_downgraded,
                phase_trace,
            ));
        }
    };
    if let Some(trace) = phase_trace.as_mut() {
        trace.intentional_wait = tool_call_intentionally_waits(&request);
        trace.mark_translate_done();
    }

    Ok(PreparedToolCall {
        request,
        surface_downgraded,
        reply: PreparedReply {
            format_context: normalized_format,
            agent_visible: !ctx.preview && !plumbing,
            repeat: repeat.and_then(Option::take),
        },
    })
}

/// Render a dispatched tool reply and run its optional finalizer.
pub fn finish_tool_call_response(
    bare_name: &str,
    format_context: &crate::subc_format::FormatContext,
    mut response: Response,
    surface_downgraded: bool,
    finalizer: Option<&FinalizeFn<'_>>,
    mut phase_trace: Option<&mut PhaseTrace>,
) -> ToolCallResult {
    response.notices.route = format_context.runner_notice.clone().map(|route| route as _);
    response.notices.reply_availability = format_context
        .reply_availability
        .clone()
        .or_else(aft_base::tool_gate::ReplyToolAvailability::current);
    notices::deliver(&mut response, None);
    if surface_downgraded {
        attach_hashline_downgrade(&mut response);
    }
    let mut text =
        crate::subc_format::format_response_with_context(bare_name, &response, format_context);
    crate::subc_format::prepend_argument_notes(bare_name, &response, format_context, &mut text);
    crate::concurrent_change::prepend_note(&response, &mut text);
    if surface_downgraded {
        append_hashline_downgrade_text(&mut text);
    }
    if let Some(trace) = phase_trace.as_mut() {
        trace.mark_format_done();
    }
    if let Some(finalizer) = finalizer {
        finalizer(&mut response, &mut text);
    }
    if let Some(trace) = phase_trace.as_mut() {
        trace.mark_finalize_done();
    }
    ToolCallResult { text, response }
}

/// One agent tool call as the repeat breaker sees it, captured from the call's
/// arguments before execution consumes them.
///
/// Every path that answers a direct agent tool call must observe it exactly once,
/// through this type. The shared runner does so for most tools; subc answers
/// `bash` and `powershell` on its own deferred path and observes there, and the
/// standalone request loop observes the top-level `bash`/`powershell` requests
/// plugins send directly (`bash_orchestrate::RawBashRepeat`). A
/// path that skips observation leaves the breaker blind to that tool: a model
/// can then repeat one bash command indefinitely without being steered.
#[derive(Debug, Clone)]
pub struct RepeatObservation {
    session_id: String,
    call: crate::response_finalize::repeat_breaker::RepeatCall,
    /// Picks the reminder's wording: a delegated worker is never told to end
    /// its turn.
    worker_session: bool,
    /// Prevents reminders from naming a wait tool absent from the caller's catalog.
    bash_watch_available: bool,
    inline: bool,
}

impl RepeatObservation {
    /// Returns `None` for calls the breaker must not count.
    ///
    /// Plumbing calls are the plugin's, not the model's: after every agent tool
    /// call the plugin drains completions (`bash_drain_completions`) under the
    /// same session, so counting them would reset the run on every agent call
    /// and the breaker could never see two agent calls in a row. The first live
    /// probe found exactly that: five identical bash calls over 78 s, no steer.
    ///
    /// A preview is the read-only first half of a hoisted mutation (`write`,
    /// `edit`, `apply_patch`). Only the apply can change the workspace and reset
    /// read observations; previewing or declining permission must not reset them.
    ///
    /// The key is taken from the agent arguments before translation to a native
    /// command. A bash command rewritten into another tool still keys as `bash`
    /// with its `command` and `workdir`, because that is what the model repeats.
    ///
    /// `worker_session` is the caller's role (see `RawRequest::worker_session`).
    pub fn for_agent_call(
        session_id: &str,
        tool: &str,
        args: &Value,
        preview: bool,
        worker_session: bool,
        bash_watch_available: bool,
    ) -> Option<Self> {
        if crate::host_tool_names::is_native_plumbing_call(tool, args) || preview {
            return None;
        }
        Some(Self {
            session_id: session_id.to_string(),
            call: crate::response_finalize::repeat_breaker::RepeatCall::new(tool, args),
            worker_session,
            bash_watch_available,
            inline: false,
        })
    }

    /// A refusal is an answer, but it does not change anything the agent read.
    pub fn for_refused_call(
        session_id: &str,
        tool: &str,
        args: &Value,
        preview: bool,
        worker_session: bool,
        bash_watch_available: bool,
    ) -> Option<Self> {
        if crate::host_tool_names::is_native_plumbing_call(tool, args) || preview {
            return None;
        }
        Some(Self {
            session_id: session_id.to_string(),
            call: crate::response_finalize::repeat_breaker::RepeatCall::refused(tool, args),
            worker_session,
            bash_watch_available,
            inline: false,
        })
    }

    /// Personal sessions receive the repeat reminder in the tool reply, not as a separate notice.
    pub fn with_inline_delivery(mut self, inline: bool) -> Self {
        self.inline = inline;
        self
    }

    /// A shell question holds the original observation. The shell's key is
    /// unchanged by a refusal, but it must no longer reset workspace reads.
    pub fn observe_shell_refusal(
        mut self,
        app_ctx: &AppContext,
        response: &mut Response,
        text: &mut String,
    ) {
        self.call.mark_shell_refused();
        self.observe(app_ctx, response, text);
    }

    /// Records the call and delivers a reminder when the call is a repeat
    /// worth steering.
    ///
    /// `text` must be the rendered tool text before the status bar, alerts, and
    /// trailers are attached. Those decorations carry moving counts, so hashing
    /// afterward would make identical results appear different forever and
    /// silently prevent the breaker from firing.
    pub fn observe(self, app_ctx: &AppContext, response: &mut Response, text: &mut String) {
        self.observe_at(app_ctx, response, text, Instant::now());
    }

    /// Compare the stable text captured before the status bar and trailers,
    /// then deliver a reminder in the reply that will actually reach the agent.
    pub fn observe_final_reply(
        self,
        app_ctx: &AppContext,
        response: &mut Response,
        stable_text: &str,
        text: &mut String,
    ) {
        self.observe_output(app_ctx, response, Some(stable_text), text, Instant::now());
    }

    pub(crate) fn observe_at(
        self,
        app_ctx: &AppContext,
        response: &mut Response,
        text: &mut String,
        now: Instant,
    ) {
        self.observe_output(app_ctx, response, None, text, now);
    }

    fn observe_output(
        self,
        app_ctx: &AppContext,
        response: &mut Response,
        stable_text: Option<&str>,
        text: &mut String,
        now: Instant,
    ) {
        if self.call.reports_file_changes(&response.data) {
            app_ctx.repeat_breaker().clear_session(&self.session_id);
            return;
        }
        let output = if self.call.is_reset_only() {
            Default::default()
        } else {
            crate::response_finalize::repeat_breaker::output_fingerprint(
                stable_text.unwrap_or(text),
                &response.data,
            )
        };
        if let Some(intervention) =
            app_ctx
                .repeat_breaker()
                .observe_output_at(&self.session_id, &self.call, output, now)
        {
            let mut standalone = String::new();
            crate::response_finalize::append_repeat_breaker_reminder(
                &mut standalone,
                &self.session_id,
                &intervention,
                self.worker_session,
                self.bash_watch_available,
            );
            if self.inline {
                notices::append_text(text, &standalone);
                return;
            }
            let instruction = crate::response_finalize::repeat_instruction(
                self.worker_session,
                self.bash_watch_available,
                crate::response_finalize::repeat_breaker::escalation_starts_at(intervention.count),
            );
            let (template, slots) = if intervention.outputs_identical {
                (
                    crate::response_finalize::IDENTICAL,
                    serde_json::json!({"instruction": instruction}),
                )
            } else {
                (
                    crate::response_finalize::DRIFTING,
                    serde_json::json!({"count": intervention.count, "span": intervention.span.as_secs(), "instruction": instruction}),
                )
            };
            response.notices.items.push(Notice::template(
                template,
                slots,
                standalone,
                Target::Text,
            ));
            notices::deliver(response, Some(text));
        }
    }
}

pub fn run_tool_call(
    bare_name: &str,
    args: Value,
    format_context: &crate::subc_format::FormatContext,
    ctx: &ToolCallContext,
    app_ctx: &AppContext,
    dispatch: &DispatchFn<'_>,
    finalizer: Option<&FinalizeFn<'_>>,
    phase_trace: Option<&mut PhaseTrace>,
) -> ToolCallOutcome {
    let finalize = |response: &mut Response, text: &mut String, _| {
        if let Some(finalizer) = finalizer {
            finalizer(response, text);
        }
    };
    run_tool_call_with_reply_visibility(
        bare_name,
        args,
        format_context,
        ctx,
        app_ctx,
        dispatch,
        finalizer.map(|_| &finalize as &AgentFinalizeFn<'_>),
        phase_trace,
        false,
        RepeatDelivery::Routed,
    )
}

/// `from_program` comes from the authenticated run owner, not the tool arguments.
pub fn run_tool_call_with_reply_visibility(
    bare_name: &str,
    args: Value,
    format_context: &crate::subc_format::FormatContext,
    ctx: &ToolCallContext,
    app_ctx: &AppContext,
    dispatch: &DispatchFn<'_>,
    finalizer: Option<&AgentFinalizeFn<'_>>,
    phase_trace: Option<&mut PhaseTrace>,
    from_program: bool,
    repeat_delivery: RepeatDelivery,
) -> ToolCallOutcome {
    run_tool_call_with_origin(
        bare_name,
        args,
        format_context,
        ctx,
        app_ctx,
        dispatch,
        finalizer,
        phase_trace,
        if from_program {
            CallOrigin::Program
        } else {
            CallOrigin::Agent(repeat_delivery)
        },
    )
}

#[doc(hidden)]
pub fn run_carrier_tool_call(
    bare_name: &str,
    args: Value,
    format_context: &crate::subc_format::FormatContext,
    ctx: &ToolCallContext,
    app_ctx: &AppContext,
    dispatch: &DispatchFn<'_>,
) -> ToolCallOutcome {
    run_tool_call_with_origin(
        bare_name,
        args,
        format_context,
        ctx,
        app_ctx,
        dispatch,
        None,
        None,
        CallOrigin::Carrier,
    )
}

pub enum RepeatDelivery {
    /// Use the notice route if there is one, otherwise append to the reply.
    Routed,
    /// Append to the reply without sending a separate notice.
    Inline,
    /// The host checks the result before it becomes visible to the agent.
    Held,
}

enum CallOrigin {
    Agent(RepeatDelivery),
    // The host sees the model call the program. Its internal calls are not
    // model decisions and must not affect the calling agent's repeat history.
    Program,
    Carrier,
}

fn enter_reply_availability(
    format_context: &crate::subc_format::FormatContext,
    ctx: &ToolCallContext,
    app_ctx: &AppContext,
) -> aft_base::tool_gate::ReplyToolAvailabilityScope {
    use aft_base::tool_gate::ReplyToolAvailability;
    format_context
        .reply_availability
        .clone()
        .or_else(ReplyToolAvailability::current)
        .unwrap_or_else(|| {
            let disabled = ctx
                .disabled_tools
                .clone()
                .unwrap_or_else(|| std::sync::Arc::new(app_ctx.config().disabled_tools.clone()));
            ReplyToolAvailability::new(disabled, Vec::new())
        })
        .enter()
}

fn run_tool_call_with_origin(
    bare_name: &str,
    args: Value,
    format_context: &crate::subc_format::FormatContext,
    ctx: &ToolCallContext,
    app_ctx: &AppContext,
    dispatch: &DispatchFn<'_>,
    finalizer: Option<&AgentFinalizeFn<'_>>,
    mut phase_trace: Option<&mut PhaseTrace>,
    origin: CallOrigin,
) -> ToolCallOutcome {
    let _names = format_context.reply_tool_names.enter();
    // The allocation tracer attributes what the call allocates, including
    // pool work that carries the label, to the tool.
    let _alloc_label = crate::alloc_trace::scope(
        crate::alloc_trace::Label::tool(bare_name),
        Some(&ctx.project_root),
    );
    let _io = crate::bounded_io::enter_if_absent(Duration::from_secs(25));
    // The preflight below and the dispatched command share one config
    // snapshot, even if a live config reload publishes in between.
    let _config_pin = app_ctx.pin_config();
    let _availability = enter_reply_availability(format_context, ctx, app_ctx);
    let _shares = app_ctx.network_share_guard(&ctx.request_id);
    let mut write_scope = None;
    let mut repeat = None;
    // Only a dispatched call is finalized; a translation or request-shape refusal never was.
    let mut finalize_after_breaker = None;
    let mut glob_summary = None;
    let mut result = match prepare_tool_call_inner(
        bare_name,
        args,
        format_context,
        ctx,
        app_ctx,
        phase_trace.as_deref_mut(),
        matches!(
            origin,
            CallOrigin::Agent(RepeatDelivery::Routed | RepeatDelivery::Inline)
        )
        .then_some(&mut repeat),
    ) {
        Err(result) => result,
        Ok(prepared) => {
            let writer = (!ctx.preview)
                .then(|| crate::concurrent_change::new_writer(&prepared.request, app_ctx))
                .flatten();
            write_scope = Some(crate::concurrent_change::WriteScope::enter(writer));
            let read = crate::concurrent_change::begin_read(&prepared.request, app_ctx);
            // Only the shape of the arguments is kept, never their content.
            let arg_shape = phase_trace
                .is_some()
                .then(|| tool_call_arg_shape(&prepared.request));
            let read_shape = phase_trace
                .is_some()
                .then(|| read_trace::Scope::begin(&prepared.request))
                .flatten();
            let reports_outcome = is_edit_command(&prepared.request.command);
            let reports_search_plan = prepared.request.command == "semantic_search";
            // Named search waits ride on the slow-call line beside the plan
            // summary, so they are collected only when that line can exist.
            let search_waits = (reports_search_plan && phase_trace.is_some())
                .then(crate::commands::semantic_search::waits::begin);
            // Glob's filesystem walk runs on a bounded-I/O helper. Its discovery
            // summary comes back to this thread for the same content-free fields.
            let glob_phases = (prepared.request.command == "glob" && phase_trace.is_some())
                .then(crate::commands::glob::begin_phase_trace);
            // Read-only outline can wait on bookkeeping outside its handler.
            // Keep these clocks on the diagnostic path, not in response text.
            let outline_started =
                (prepared.request.command == "outline" && phase_trace.is_some()).then(Instant::now);
            let (watcher_gap, callgraph_pending) =
                crate::response_finalize::query_pending(app_ctx, &prepared.request.command);
            let requester = callgraph_pending.as_ref().map(|_| {
                (
                    prepared.request.id.clone(),
                    prepared.request.session().to_owned(),
                )
            });
            // URL fetch times ride on the slow-call line of the commands that
            // can fetch a web page, so they are collected only when that line
            // can exist.
            let url_fetch_times = (phase_trace.is_some()
                && fetches_urls(&prepared.request.command))
            .then(crate::url_fetch::timing::begin);
            let outline_handler_started = outline_started.map(|_| Instant::now());
            let is_inspect = prepared.request.command == "inspect";
            let mut response = if is_inspect {
                let mut response =
                    crate::commands::inspect::handle_inspect_tool_call(&prepared.request, app_ctx);
                crate::commands::inspect::attach_tool_call_watcher_gap(
                    &prepared.request,
                    &mut response,
                    watcher_gap,
                );
                response
            } else {
                dispatch(prepared.request, app_ctx)
            };
            // Remove a refusal from readers still active; a reply already sent
            // during the handler's checks cannot be changed. Keep real writes
            // published through the finalizer because formatting may edit the file.
            if let Some(scope) = &write_scope {
                scope.handler_result(&response);
            }
            let outline_handler = outline_handler_started.map(|at| at.elapsed());
            let outline_after_started = outline_started.map(|_| Instant::now());
            let search_waits = search_waits.and_then(|scope| scope.finish());
            glob_summary = glob_phases.and_then(|scope| scope.finish());
            response = crate::bounded_io::finish_response(response);
            if !is_inspect {
                crate::response_finalize::attach_watcher_gap(&mut response, watcher_gap);
            }
            if let Some((req_id, session)) = &requester {
                crate::response_finalize::attach_request_callgraph_pending_gaps(
                    &mut response,
                    callgraph_pending.as_ref(),
                    app_ctx,
                    req_id,
                    session,
                );
            }
            if let Some(read) = read {
                read.finish(&mut response);
            }
            let outline_after = outline_after_started.map(|at| at.elapsed());
            let url_fetch_times = url_fetch_times.and_then(|scope| scope.finish());
            if let Some(trace) = phase_trace.as_mut() {
                trace.mark_execute_done();
                if let Some(mut shape) = arg_shape {
                    if reports_search_plan {
                        shape.push(' ');
                        shape.push_str(&search_plan_summary(&response));
                        if let Some(waits) = search_waits {
                            shape.push(' ');
                            shape.push_str(&waits.render());
                        }
                    }
                    if reports_outcome {
                        shape.push_str(" outcome=");
                        shape.push_str(&response_outcome(&response));
                    }
                    if let Some(times) = url_fetch_times {
                        shape.push(' ');
                        shape.push_str(&times.render());
                    }
                    if let Some(handler) = outline_handler {
                        shape.push_str(&format!(
                            " outline_handler_ms={:.3} outline_after_ms={:.3}",
                            handler.as_secs_f64() * 1000.0,
                            outline_after.unwrap_or_default().as_secs_f64() * 1000.0,
                        ));
                    }
                    if let Some(read_shape) = read_shape {
                        read_shape.append(&mut shape);
                    }
                    trace.note_arg_shape(shape);
                }
            }
            finalize_after_breaker = Some(prepared.reply.agent_visible);
            repeat = prepared.reply.repeat;
            finish_tool_call_response(
                bare_name,
                &prepared.reply.format_context,
                response,
                prepared.surface_downgraded,
                None,
                phase_trace.as_deref_mut(),
            )
        }
    };

    // A permission question handled through the service isn't an answer.
    // A delete that already removed files has a partial result instead.
    let service_question = matches!(
        crate::access_policy::current_ask_route(),
        crate::access_policy::AskRoute::Consent { .. }
            | crate::access_policy::AskRoute::Elicitation { .. }
    ) && result.response.data["code"]
        == crate::access_policy::ACCESS_ASK_REQUIRED
        && result.response.data["deleted"]
            .as_array()
            .is_none_or(Vec::is_empty);
    if let Some(repeat) = repeat.filter(|_| !service_question) {
        repeat
            .with_inline_delivery(matches!(origin, CallOrigin::Agent(RepeatDelivery::Inline)))
            .observe(app_ctx, &mut result.response, &mut result.text);
    }
    // Finalize after hashing: the status bar the finalizer may append carries moving counts.
    if let Some(agent_visible) = finalize_after_breaker {
        if let Some(finalizer) = finalizer {
            finalizer(&mut result.response, &mut result.text, agent_visible);
            if let Some(trace) = phase_trace.as_mut() {
                trace.mark_finalize_done();
            }
        }
    }

    if let (Some(trace), Some(summary)) = (phase_trace.as_mut(), glob_summary) {
        let complete = result.response.data["complete"].as_bool().unwrap_or(false);
        let shape = trace.arg_shape.get_or_insert_with(String::new);
        shape.push(' ');
        shape.push_str(&summary.render(complete));
    }

    drop(write_scope);
    if aft_base::settings_notes::finish_tool() {
        if !result.text.is_empty() && !result.text.ends_with('\n') {
            result.text.push('\n');
        }
        result
            .text
            .push_str(aft_base::settings_notes::PROTECTION_NOTICE);
    }
    ToolCallOutcome::Unary(result)
}

fn tool_call_intentionally_waits(request: &RawRequest) -> bool {
    match request.command.as_str() {
        "bash_watch" => true,
        "bash" | "powershell" => ["wait", "block_to_completion"]
            .iter()
            .any(|key| request.params.get(*key).and_then(Value::as_bool) == Some(true)),
        _ => false,
    }
}

/// Commands that can fetch a web page, whose slow-call line also reports
/// where the fetch's time went.
fn fetches_urls(command: &str) -> bool {
    matches!(command, "outline" | "zoom")
}

/// Commands that change files, whose slow-call line also reports the outcome.
fn is_edit_command(command: &str) -> bool {
    matches!(
        command,
        "edit_match" | "batch" | "edit_symbol" | "write" | "apply_patch" | "append"
    )
}

fn search_plan_summary(response: &Response) -> String {
    use crate::commands::semantic_search::plan_table::{SearchLaneKind, SearchShape};
    // Log only parsed shape and selected_lanes labels from the search plan,
    // never its input or other fields that may contain query text.
    let labels = (|| {
        let plan = response.data.get("structuredContent")?.get("plan")?;
        let shape = SearchShape::from_str(plan.get("shape")?.as_str()?)?;
        let lanes = plan
            .get("selected_lanes")?
            .as_array()?
            .iter()
            .map(|lane| SearchLaneKind::from_str(lane.as_str()?).map(|lane| lane.as_str()))
            .collect::<Option<Vec<_>>>()?;
        Some(format!(
            "shape={} lanes={}",
            shape.as_str(),
            lanes.join(",")
        ))
    })();
    labels.unwrap_or_else(|| "shape=unavailable lanes=unavailable".to_string())
}

/// `ok`, or the response's error code reduced to a plain token.
fn response_outcome(response: &Response) -> String {
    if response.success {
        return "ok".to_string();
    }
    let code = response.data["code"].as_str().unwrap_or("error");
    code.chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .collect()
}

/// The kind of one target string: `url host=<host>`, `issue`, `pr`, or
/// `file`. Only a URL's host is kept; paths, URL paths and queries are not.
fn target_kind(target: &str) -> String {
    if crate::url_fetch::is_http_url(target) {
        let host = url::Url::parse(target)
            .ok()
            .and_then(|url| url.host_str().map(str::to_string))
            .map(|host| {
                host.chars()
                    .filter(|ch| {
                        ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | ':' | '[' | ']')
                    })
                    .collect::<String>()
            })
            .filter(|host| !host.is_empty())
            .unwrap_or_else(|| "-".to_string());
        return format!("url host={host}");
    }
    if target.starts_with("issue://") {
        return "issue".to_string();
    }
    if target.starts_with("pr://") {
        return "pr".to_string();
    }
    "file".to_string()
}

/// A content-free summary of a translated request for the slow-call line:
/// the command, the target kind (`file`, `files[n]`, `directory`,
/// `targets[n]`, `url host=...`, `issue`, `pr`) and, for edits, the byte
/// sizes of the match and replacement text. Paths, file contents and edit
/// text are never included, so the line can name what made a call slow
/// without exposing what it touched.
/// Summarize a tool request's shape for tracing without logging its values.
pub fn tool_call_arg_shape(request: &RawRequest) -> String {
    let params = &request.params;
    let text_len = |value: &Value| value.as_str().map_or(0, str::len);
    let mut fields = vec![format!("cmd={}", request.command)];
    if let Some(files) = params.get("files").and_then(Value::as_array) {
        fields.push(format!("target=files[{}]", files.len()));
    } else if let Some(targets) = params.get("targets").and_then(Value::as_array) {
        match targets.as_slice() {
            [only] => {
                if let Some(file) = only.get("file").and_then(Value::as_str) {
                    fields.push(format!("target={}", target_kind(file)));
                }
            }
            _ => fields.push(format!("target=targets[{}]", targets.len())),
        }
    } else if params.get("directory").is_some_and(Value::is_string) {
        fields.push("target=directory".to_string());
    } else if let Some(file) = ["file", "target", "url", "path"]
        .iter()
        .find_map(|key| params.get(*key).and_then(Value::as_str))
    {
        fields.push(format!("target={}", target_kind(file)));
    }
    if let Some(edits) = params.get("edits").and_then(Value::as_array) {
        let sum = |key: &str| {
            edits
                .iter()
                .map(|edit| edit.get(key).map_or(0, text_len))
                .sum::<usize>()
        };
        fields.push(format!("edits={}", edits.len()));
        fields.push(format!("match_bytes={}", sum("match")));
        fields.push(format!("replacement_bytes={}", sum("replacement")));
    }
    for (key, label) in [
        ("match", "match_bytes"),
        ("replacement", "replacement_bytes"),
        ("content", "content_bytes"),
        ("patch_text", "patch_bytes"),
    ] {
        if let Some(value) = params.get(key).filter(|value| value.is_string()) {
            fields.push(format!("{label}={}", text_len(value)));
        }
    }
    fields.join(" ")
}

fn raw_request_from_translated(
    command: String,
    mut params: serde_json::Map<String, Value>,
    ctx: &ToolCallContext,
) -> Result<RawRequest, &'static str> {
    if params.contains_key("method") {
        return Err("argument `method` is reserved");
    }

    if ctx.preview {
        params.insert("preview".to_string(), json!(true));
    }

    params.remove("id");
    if command != "bash" {
        params.remove("command");
    }
    params.remove("session_id");
    // The caller's role comes from the request envelope, never from the
    // agent's arguments: an agent must not be able to claim it is a worker
    // to lift the default hard kill on its commands.
    params.remove(crate::protocol::WORKER_SESSION_FIELD);
    if ctx.worker_session {
        params.insert(
            crate::protocol::WORKER_SESSION_FIELD.to_string(),
            json!(true),
        );
    }
    // Likewise the caller's tool names, which only change how reply text is
    // worded: from the envelope, never from the agent's arguments.
    params.remove(crate::host_tool_names::HOST_TOOL_NAMES_FIELD);
    if let Some(names) = &ctx.host_tool_names {
        params.insert(
            crate::host_tool_names::HOST_TOOL_NAMES_FIELD.to_string(),
            json!(names),
        );
    }
    let lsp_hints = params.remove("lsp_hints").filter(|value| !value.is_null());

    Ok(RawRequest {
        id: ctx.request_id.clone(),
        command,
        lsp_hints,
        session_id: ctx.session_id.clone(),
        params: Value::Object(params),
    })
}

/// Remove the agent-only preview argument before request translation.
pub fn strip_agent_preview_arg_owned(mut args: Value) -> Value {
    if let Some(map) = args.as_object_mut() {
        map.remove("preview");
    }
    args
}

fn refusal_result(
    bare_name: &str,
    format_context: &crate::subc_format::FormatContext,
    response: Response,
    surface_downgraded: bool,
    mut phase_trace: Option<&mut PhaseTrace>,
) -> ToolCallResult {
    if let Some(trace) = phase_trace.as_mut() {
        trace.mark_translate_done();
        trace.mark_execute_done();
    }
    finish_tool_call_response(
        bare_name,
        format_context,
        response,
        surface_downgraded,
        None,
        phase_trace,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn synchronous_inspect_updates_status_for_pending_file_changes() {
        let temp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap();
        let file = root.join("note.rs");
        std::fs::write(&file, "// TODO: edit the note\n").unwrap();
        let mut config = crate::config::Config {
            project_root: Some(root.clone()),
            storage_dir: Some(root.join("storage")),
            ..Default::default()
        };
        // Isolate watcher freshness from whether the TODO scanner has warmed up.
        config.inspect.categories.todos = false;
        let ctx = crate::test_context(Box::new(crate::parser::TreeSitterProvider::new()), config);
        ctx.set_harness(crate::harness::Harness::Opencode);
        let (_event_tx, event_rx) = crate::watcher_filter::watcher_dispatch_channel();
        let live = install_synthetic_live_watcher(&ctx, event_rx);
        let inspect = |request_id: &str| {
            let args = json!({"scope":"note.rs", "sections":["todos"]});
            let tool_ctx = ToolCallContext {
                project_root: root.clone(),
                request_id: request_id.into(),
                ..Default::default()
            };
            let ToolCallOutcome::Unary(result) = run_tool_call(
                "inspect",
                args.clone(),
                &crate::subc_format::FormatContext::from_tool_call("inspect", &args, &root),
                &tool_ctx,
                &ctx,
                &|_, _| panic!("expected the synchronous inspect handler"),
                None,
                None,
            );
            assert!(result.response.success, "{:?}", result.response);
            result
        };
        let fresh = inspect("watcher-current");
        assert_eq!(fresh.text.lines().next(), Some("FRESH"), "{}", fresh.text);

        let counters = ctx.watcher_counters();
        let _arrival = counters.directory_arrival_guard();
        assert!(ctx.watcher_query_has_pending_changes());
        let pending = inspect("watcher-pending");
        let gap = "Files: recent file changes aren't applied yet, so results may miss them. Retry.";
        assert_eq!(pending.response.data["complete"], false);
        assert_eq!(pending.response.data["inspect_terminal"], "partial");
        assert_eq!(
            pending.text.lines().next(),
            Some(format!("PARTIAL: {gap}").as_str()),
            "{}",
            pending.text
        );
        let (_, gaps) = pending.text.split_once("\nNot checked:\n").unwrap();
        assert!(
            gaps.lines().any(|line| line == format!("- {gap}")),
            "{}",
            pending.text
        );

        drop(_arrival);
        drop(live);
        ctx.stop_watcher_runtime();
        let unwatched = inspect("watcher-unavailable");
        let notice = crate::response_finalize::WATCHER_UNAVAILABLE_NOTICE;
        assert_eq!(
            unwatched.response.data["gaps"][0]["kind"],
            "watcher_unavailable"
        );
        assert_eq!(unwatched.response.data["inspect_terminal"], "partial");
        assert_eq!(
            unwatched.text.lines().next(),
            Some(format!("PARTIAL: {notice}").as_str())
        );
    }

    fn install_synthetic_live_watcher(
        ctx: &AppContext,
        rx: crossbeam_channel::Receiver<crate::watcher_filter::WatcherDispatchEvent>,
    ) -> std::sync::mpsc::Sender<()> {
        let (live, release) = std::sync::mpsc::channel::<()>();
        let join = std::thread::spawn(move || {
            let _ = release.recv();
        });
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        ctx.install_watcher_runtime(
            rx,
            crate::watcher_filter::WatcherThreadHandle::new(stop, join),
        );
        live
    }

    /// Between the first lost event and the recovery that follows the burst,
    /// answers from the index say that they may miss changes.
    #[test]
    fn searches_during_a_burst_of_lost_events_are_not_complete() {
        use crate::response_finalize::WATCHER_PENDING_NOTICE;

        let temp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap();
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                project_root: Some(root.clone()),
                ..Default::default()
            },
        );
        ctx.set_harness(crate::harness::Harness::Opencode);
        // Keep a live synthetic watcher installed so this checks loss recovery,
        // not the separate case of a project that has no watcher at all.
        let (_event_tx, event_rx) = crate::watcher_filter::watcher_dispatch_channel();
        let _live = install_synthetic_live_watcher(&ctx, event_rx);
        let ask = |tool: &str| {
            let args = json!({"pattern": "needle", "query": "needle"});
            let tool_ctx = ToolCallContext {
                project_root: root.clone(),
                request_id: format!("burst-{tool}"),
                ..Default::default()
            };
            let ToolCallOutcome::Unary(result) = run_tool_call(
                tool,
                args.clone(),
                &crate::subc_format::FormatContext::from_tool_call(tool, &args, &root),
                &tool_ctx,
                &ctx,
                // The handler found nothing and takes that for complete.
                &|request, _| {
                    Response::success(request.id, json!({"text": "nothing", "complete": true}))
                },
                None,
                None,
            );
            assert!(result.response.success, "{:?}", result.response);
            (
                result.response.data["complete"] == true,
                result.text.contains(WATCHER_PENDING_NOTICE),
            )
        };
        let counters = ctx.watcher_counters();
        for tool in ["grep", "glob", "search"] {
            assert_eq!(ask(tool), (true, false), "{tool}");
            counters.begin_loss_burst();
            assert_eq!(ask(tool), (false, true), "{tool}");
            counters.end_loss_burst(true);
            assert_eq!(ask(tool), (true, false), "{tool}");
        }
    }

    #[test]
    fn refusal_delivers_pending_notice_without_rewording() {
        use aft_base::pending_notices::{Notice, Target};

        let mut response = Response::error_with_data(
            "refused",
            "invalid_request",
            "Request refused.",
            json!({"text": "details"}),
        );
        response.notices.items.push(Notice::template(
            "test.notice",
            json!({}),
            "pending notice".into(),
            Target::Text,
        ));
        let result = refusal_result("read", &Default::default(), response, false, None);
        assert_eq!(result.text, "Request refused.");
        assert_eq!(result.response.data["text"], "details\n\npending notice");
        assert!(result.response.notices.items.is_empty());
    }

    fn finish_cpu_phase(mut trace: PhaseTrace) -> ToolCallPhaseDurations {
        trace.mark_execute_done();
        trace.mark_format_done();
        trace.mark_finalize_done();
        let now = Instant::now();
        trace
            .finish(ToolCallEgressTiming {
                enqueued: now,
                dequeued: now,
                write_started: now,
                write_finished: now,
                frame_bytes: 0,
                queue_depth: 0,
                writer_active_at_enqueue: false,
                writer_queue_was_full: false,
                reserve_timeouts: 0,
                prepare_cpu: None,
            })
            .unwrap()
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn cpu_phase_busy_loop_is_close_to_wall_time() {
        const TARGET_CPU: Duration = Duration::from_millis(10);
        const MAX_ITERATIONS: u32 = 1_000_000;
        let mut trace = PhaseTrace::new(Instant::now());
        trace.mark_executor_submitted();
        trace.mark_job_admitted();
        let start = ThreadCpuSample::now().expect("thread CPU clock is available");
        let mut value = 1u64;
        let mut elapsed = Duration::ZERO;
        // Stop on CPU progress, not wall time, so descheduling cannot reduce
        // the measured work. The iteration cap also bounds a stalled clock.
        for _ in 0..MAX_ITERATIONS {
            value = std::hint::black_box(value.wrapping_mul(3).wrapping_add(1));
            elapsed = ThreadCpuSample::elapsed(Some(start), ThreadCpuSample::now())
                .expect("thread CPU clock became unavailable or moved backwards");
            if elapsed >= TARGET_CPU {
                break;
            }
        }
        assert!(
            elapsed >= TARGET_CPU,
            "thread CPU clock failed to advance by {TARGET_CPU:?} within {MAX_ITERATIONS} iterations: elapsed={elapsed:?}"
        );
        trace.mark_translate_done();
        let phases = finish_cpu_phase(trace);
        let cpu = phases.cpu.translate.expect("thread CPU clock is available");
        assert!(
            cpu >= TARGET_CPU,
            "recorded translate CPU {cpu:?} is below {TARGET_CPU:?}"
        );
        assert!(
            cpu <= phases.translate + Duration::from_millis(2),
            "CPU {cpu:?} exceeds wall {:?}",
            phases.translate
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn cpu_phase_sleep_excludes_wait_time() {
        let mut trace = PhaseTrace::new(Instant::now());
        trace.mark_executor_submitted();
        trace.mark_job_admitted();
        std::thread::sleep(Duration::from_millis(80));
        trace.mark_translate_done();
        let phases = finish_cpu_phase(trace);
        let cpu = phases.cpu.translate.expect("thread CPU clock is available");
        assert!(
            cpu < phases.translate / 4,
            "sleep charged as CPU: wall={:?} cpu={cpu:?}",
            phases.translate
        );
    }

    #[test]
    fn cpu_phase_thread_handoff_is_unknown() {
        let mut trace = PhaseTrace::new(Instant::now());
        trace.mark_executor_submitted();
        trace.mark_job_admitted();
        let phases = std::thread::spawn(move || {
            trace.mark_translate_done();
            finish_cpu_phase(trace)
        })
        .join()
        .unwrap();
        assert_eq!(phases.cpu.translate, None);
        assert_eq!(
            phases.cpu.execute.is_some(),
            cfg!(any(target_os = "linux", target_os = "macos"))
        );
    }

    #[test]
    fn cpu_phase_await_is_unknown_even_on_same_thread() {
        let mut trace = PhaseTrace::new(Instant::now());
        trace.mark_executor_submitted();
        trace.mark_job_admitted();
        trace.mark_translate_done();
        trace.mark_execute_done_after_await();
        let phases = finish_cpu_phase(trace);
        assert_eq!(phases.cpu.execute, None);
        assert_eq!(
            phases.cpu.format.is_some(),
            cfg!(any(target_os = "linux", target_os = "macos"))
        );
    }

    #[cfg(windows)]
    #[test]
    fn cpu_phase_windows_slow_line_reports_unknown() {
        let mut trace = PhaseTrace::new(Instant::now());
        trace.mark_executor_submitted();
        trace.mark_job_admitted();
        trace.mark_translate_done();
        let mut phases = finish_cpu_phase(trace);
        phases.total = crate::logging::SLOW_TOOL_CALL_THRESHOLD + Duration::from_millis(1);
        let _ = crate::logging::take_slow_tool_call_logs_for_test();
        crate::logging::note_tool_call_trace(
            "read",
            "windows-cpu",
            std::path::Path::new("/repo"),
            (1, 1),
            1,
            phases,
            crate::logging::ToolCallCaller::Agent,
        );
        let lines = crate::logging::take_slow_tool_call_logs_for_test();
        assert_eq!(lines.len(), 1, "{lines:?}");
        for phase in [
            "queue",
            "translate",
            "exec",
            "format",
            "finalize",
            "egress",
            "egress_enqueue",
            "egress_queue",
            "egress_prepare",
            "egress_write",
        ] {
            let field = lines[0]
                .split_whitespace()
                .find(|field| field.starts_with(&format!("{phase}=")))
                .unwrap();
            assert!(
                field.ends_with("ms/cpu=?"),
                "Windows CPU must be unknown: {field}"
            );
        }
    }

    /// Run one agent `edit` call through `run_tool_call` with a phase trace,
    /// as the subc transport does, and return the slow-call line it would log.
    fn slow_edit_line(ctx: &AppContext, root: &std::path::Path, args: Value) -> String {
        slow_tool_line(
            ctx,
            root,
            "edit",
            args,
            &|request, ctx| match request.command.as_str() {
                "edit_match" => crate::commands::edit_match::handle_edit_match(&request, ctx),
                "batch" => crate::commands::batch::handle_batch(&request, ctx),
                other => panic!("unexpected dispatch of {other}"),
            },
        )
    }

    fn slow_tool_line(
        ctx: &AppContext,
        root: &std::path::Path,
        name: &str,
        args: Value,
        dispatch: &DispatchFn<'_>,
    ) -> String {
        slow_tool_line_and_response(ctx, root, name, args, dispatch).0
    }

    fn slow_tool_line_and_response(
        ctx: &AppContext,
        root: &std::path::Path,
        name: &str,
        args: Value,
        dispatch: &DispatchFn<'_>,
    ) -> (String, Response) {
        let format = crate::subc_format::FormatContext::from_tool_call(name, &args, root);
        let tool_ctx = ToolCallContext {
            project_root: root.to_path_buf(),
            session_id: Some("slow-shape".into()),
            request_id: "slow-shape".into(),
            diagnostics_on_edit: false,
            preview: false,
            edit_slot_survives: None,
            report_registration_downgrade: false,
            standard_edit_grammar: true,
            head_catalog_key: None,
            disabled_tools: None,
            worker_session: false,
            host_tool_names: None,
        };
        let mut trace = PhaseTrace::new(Instant::now());
        trace.mark_executor_submitted();
        trace.mark_job_admitted();
        let ToolCallOutcome::Unary(result) = run_tool_call(
            name,
            args,
            &format,
            &tool_ctx,
            ctx,
            dispatch,
            Some(&|_response: &mut Response, _text: &mut String| {}),
            Some(&mut trace),
        );
        let now = Instant::now();
        let mut phases = trace
            .finish(ToolCallEgressTiming {
                enqueued: now,
                dequeued: now,
                write_started: now,
                write_finished: now,
                frame_bytes: 1,
                queue_depth: 0,
                writer_active_at_enqueue: false,
                writer_queue_was_full: false,
                reserve_timeouts: 0,
                prepare_cpu: None,
            })
            .expect("every phase was marked");
        phases.total = crate::logging::SLOW_TOOL_CALL_THRESHOLD + Duration::from_millis(1);
        let _ = crate::logging::take_slow_tool_call_logs_for_test();
        crate::logging::note_tool_call_trace(
            name,
            "slow-shape",
            std::path::Path::new("/repo"),
            (1, 1),
            1,
            phases,
            crate::logging::ToolCallCaller::Agent,
        );
        let mut lines = crate::logging::take_slow_tool_call_logs_for_test();
        assert_eq!(lines.len(), 1, "{lines:?}");
        (lines.remove(0), result.response)
    }

    #[test]
    fn slow_read_lines_report_counts_and_authorized_sizes_without_content() {
        let temp = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let root = crate::path_identity::canonicalize_normalized(temp.path());
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                project_root: Some(root.clone()),
                storage_dir: Some(storage.path().to_path_buf()),
                ..Default::default()
            },
        );
        let file = "PRIVATE_TARGET.ts";
        let source = "function hiddenAlpha() { return 'SECRET_BODY'; }\nfunction hiddenBeta() {}\n";
        std::fs::write(root.join(file), source).unwrap();
        for (tool, args, symbols, callgraph) in [
            (
                "zoom",
                json!({"batch": [{"target": file, "symbols": "hiddenAlpha, hiddenBeta"}], "callgraph": true}),
                2,
                true,
            ),
            ("outline", json!({"target": file}), 0, false),
            ("read", json!({"path": file}), 0, false),
        ] {
            let line = slow_tool_line(&ctx, &root, tool, args, &|req, ctx| {
                let response = match req.command.as_str() {
                    "zoom" => crate::commands::zoom::handle_zoom(&req, ctx),
                    "outline" => crate::commands::outline::handle_outline(&req, ctx),
                    "read" => crate::commands::read::handle_read(&req, ctx),
                    command => panic!("unexpected dispatch of {command}"),
                };
                assert!(response.success, "{:?}", response.data);
                response
            });
            assert!(line.contains(&format!(" cmd={tool} target=file")), "{line}");
            assert!(
                line.contains(&format!(
                    " symbols={symbols} callgraph={callgraph} file_bytes={}",
                    source.len()
                )),
                "{line}"
            );
            for private in [file, "hiddenAlpha", "hiddenBeta", "SECRET_BODY"] {
                assert!(!line.contains(private), "{private} leaked into {line}");
            }
        }
    }

    #[test]
    fn slow_read_line_distinguishes_root_capacity_from_active_writer() {
        use crate::executor::{Executor, ExecutorConfig, Lane};

        for (occupied, blocker) in [
            (Lane::PureRead, "root_capacity"),
            (Lane::Mutating, "writer"),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let storage = tempfile::tempdir().unwrap();
            let root = crate::path_identity::canonicalize_normalized(temp.path());
            let root_id = crate::path_identity::ProjectRootId::from_path(&root).unwrap();
            let ctx = std::sync::Arc::new(crate::test_context(
                Box::new(crate::parser::TreeSitterProvider::new()),
                crate::config::Config {
                    project_root: Some(root.clone()),
                    storage_dir: Some(storage.path().to_path_buf()),
                    ..Default::default()
                },
            ));
            let ex = Executor::with_config(ExecutorConfig {
                pool_size: 2,
                actor_cap: 1,
                read_cap: 1,
                ..Default::default()
            });
            assert!(ex.register_actor(root_id.clone(), ctx));

            let limit = Duration::from_secs(5);
            let (entered_tx, entered_rx) = crossbeam_channel::bounded(1);
            let (release_tx, release_rx) = crossbeam_channel::bounded(1);
            let (_holder, _) = ex.submit_cancellable_async(
                root_id.clone(),
                occupied,
                "holder".into(),
                Box::new(move |_| {
                    entered_tx.send(()).unwrap();
                    let _ = release_rx.recv_timeout(limit);
                    Response::success("holder", json!({}))
                }),
            );
            entered_rx.recv_timeout(limit).expect("holder started");
            let (line_tx, line_rx) = crossbeam_channel::bounded(1);
            let (_reader, _) = ex.submit_cancellable_async(
                root_id,
                Lane::PureRead,
                "waiting-outline".into(),
                Box::new(move |ctx| {
                    let line = slow_tool_line(
                        ctx,
                        &root,
                        "outline",
                        json!({"target":"missing.ts"}),
                        &|req, ctx| crate::commands::outline::handle_outline(&req, ctx),
                    );
                    line_tx.send(line).unwrap();
                    Response::success("waiting-outline", json!({}))
                }),
            );

            // The census publishes its queued count after the scheduler has
            // tried admission, so there is no timing guess before release.
            let deadline = Instant::now() + limit;
            while !ex
                .try_dispatch_liveness_snapshot()
                .is_some_and(|s| s.interactive.queued == 1)
            {
                assert!(Instant::now() < deadline, "reader never queued");
                std::thread::sleep(Duration::from_millis(1));
            }
            release_tx.send(()).unwrap();
            let line = line_rx.recv_timeout(limit).expect("outline completed");
            assert!(
                line.contains(&format!(
                    " queue_lane=pure_read queue_waited_on={blocker} queue_epoch_ms="
                )),
                "{line}"
            );
            assert!(line.contains(" file_bytes=- "), "{line}");
        }
    }

    #[test]
    fn slow_search_summary_rejects_content_bearing_plan_labels() {
        for plan in [
            serde_json::json!({"shape": "identifier SECRET_QUERY", "selected_lanes": ["exact"]}),
            serde_json::json!({"shape": "identifier", "selected_lanes": ["exact", "SECRET_QUERY"]}),
            serde_json::json!({"shape": "identifier", "selected_lanes": [7]}),
        ] {
            let response = Response::success(
                "private",
                serde_json::json!({
                    "structuredContent": {"plan": plan},
                }),
            );
            assert_eq!(
                search_plan_summary(&response),
                "shape=unavailable lanes=unavailable"
            );
        }
        let response = Response::success(
            "private",
            serde_json::json!({
                "structuredContent": {"plan": {
                    "shape": "identifier", "selected_lanes": ["exact", "lexical", "semantic"],
                    "lanes_run": ["lexical"], "exact_input": "SECRET_QUERY", "variants": ["SECRET_VARIANT"],
                }},
            }),
        );
        assert_eq!(
            search_plan_summary(&response),
            "shape=identifier lanes=exact,lexical,semantic"
        );
    }

    /// A slow search's line names the waits the search thread spent, by kind,
    /// and the thread's CPU time, beside the plan summary and before `root=`.
    #[test]
    fn slow_search_line_carries_named_waits_and_search_cpu() {
        use crate::commands::semantic_search::waits::{self, SearchWait};

        let temp = tempfile::tempdir().unwrap();
        let root = crate::path_identity::canonicalize_normalized(temp.path());
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                project_root: Some(root.clone()),
                ..Default::default()
            },
        );
        let line = slow_tool_line(
            &ctx,
            &root,
            "search",
            json!({"query": "SECRET_QUERY"}),
            &|request, _ctx| {
                assert_eq!(request.command, "semantic_search");
                {
                    let _lock = waits::time(SearchWait::ModelLock);
                }
                {
                    let _embed = waits::time(SearchWait::Embed);
                    std::thread::sleep(Duration::from_millis(3));
                }
                Response::success(
                    &request.id,
                    json!({"structuredContent": {"plan": {
                        "shape": "identifier", "selected_lanes": ["exact"],
                    }}}),
                )
            },
        );
        let waits_field = line
            .split_whitespace()
            .find(|field| field.starts_with("waits="))
            .unwrap_or_else(|| panic!("no waits field: {line}"));
        assert!(waits_field.starts_with("waits=model_lock:"), "{line}");
        let embed = waits_field
            .split(',')
            .find_map(|wait| wait.strip_prefix("embed:"))
            .unwrap_or_else(|| panic!("no embed wait: {line}"));
        let (embed_ms, count) = embed.split_once('/').unwrap();
        assert!(embed_ms.parse::<f64>().unwrap() >= 3.0, "{line}");
        assert_eq!(count, "1");
        assert!(line.contains(" search_cpu="), "{line}");
        assert!(
            line.contains("shape=identifier lanes=exact waits="),
            "{line}"
        );
        assert!(!line.contains("SECRET_QUERY"), "{line}");
        assert!(line.ends_with(" root=/repo"), "{line}");
    }

    /// A slow glob's line attributes helper-thread filesystem time without
    /// retaining the requested pattern or any searched path.
    #[test]
    fn slow_glob_line_carries_walk_phases_and_deadline() {
        let temp = tempfile::tempdir().unwrap();
        let root = crate::path_identity::canonicalize_normalized(temp.path());
        std::fs::write(root.join("SECRET_GLOB_PATTERN.rs"), "match").unwrap();
        std::fs::write(root.join("other.rs"), "other").unwrap();
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                project_root: Some(root.clone()),
                ..Default::default()
            },
        );
        // The match takes 250 ms to examine, and the walk's time budget runs
        // out right after it. A short wall-clock budget would also start before
        // the walk itself, so a slow runner could spend it before the match.
        let line = aft_engine::test_bridge::search_misc::grep_executor::with_fallback_walk_deadline_after_matches_for_test(
            1,
            || {
                aft_engine::test_bridge::search_misc::grep_executor::with_fallback_walk_entry_delay_for_test(
                    Duration::from_millis(250),
                    || {
                        slow_tool_line(
                            &ctx,
                            &root,
                            "glob",
                            json!({"pattern": "SECRET_GLOB_PATTERN.rs"}),
                            &|request, ctx| crate::commands::glob::handle_glob(&request, ctx),
                        )
                    },
                )
            },
        );
        let field = |name: &str| {
            line.split_whitespace()
                .find_map(|field| field.strip_prefix(name))
                .unwrap_or_else(|| panic!("missing {name} in {line}"))
        };
        assert_eq!(field("source="), "walk", "{line}");
        assert!(field("walk_ms=").parse::<f64>().unwrap() >= 100.0, "{line}");
        assert!(
            field("index_wait_ms=").parse::<f64>().unwrap() >= 0.0,
            "{line}"
        );
        assert!(
            field("entries_examined=").parse::<usize>().unwrap() > 0,
            "{line}"
        );
        assert_eq!(field("matched="), "1", "{line}");
        assert_eq!(field("truncated="), "true", "{line}");
        assert_eq!(field("deadline_hit="), "true", "{line}");
        assert!(!line.contains("SECRET_GLOB_PATTERN"), "{line}");
        assert!(line.ends_with(" root=/repo"), "{line}");
    }

    #[test]
    fn slow_glob_line_reports_watcher_gap_as_truncated() {
        let temp = tempfile::tempdir().unwrap();
        let root = crate::path_identity::canonicalize_normalized(temp.path());
        let file = root.join("example.rs");
        std::fs::write(&file, "content").unwrap();
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                project_root: Some(root.clone()),
                ..Default::default()
            },
        );
        let (tx, rx) = crate::watcher_filter::watcher_dispatch_channel();
        let _live = install_synthetic_live_watcher(&ctx, rx);
        tx.send(crate::watcher_filter::WatcherDispatchEvent::Paths(vec![
            file,
        ]))
        .unwrap();
        assert!(ctx.watcher_query_has_pending_changes());
        // A walk reads the folder itself, so it misses no change. An answer from
        // the index can.
        for from_disk in [true, false] {
            let (line, response) = slow_tool_line_and_response(
                &ctx,
                &root,
                "glob",
                json!({"pattern": "*.rs"}),
                &|request, ctx| {
                    let mut response = crate::commands::glob::handle_glob(&request, ctx);
                    assert_eq!(response.data["complete"], true, "{:?}", response.data);
                    assert!(response.notices.read_from_disk);
                    response.notices.read_from_disk = from_disk;
                    response
                },
            );
            assert_eq!(response.data["complete"], from_disk, "{:?}", response.data);
            assert!(
                line.contains(&format!(" truncated={} ", !from_disk)),
                "{line}"
            );
            if !from_disk {
                assert_eq!(response.data["gaps"][0]["kind"], "watcher_pending");
            }
        }
    }

    /// A slow URL outline's line says where the fetch's time went (here the
    /// server's wait before its headers), beside the target kind, and never
    /// names the URL's path.
    #[test]
    fn slow_url_outline_line_carries_url_fetch_times_without_the_url_path() {
        use std::io::{Read as _, Write as _};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let mut head = Vec::new();
                let mut buffer = [0u8; 1024];
                while !head.windows(4).any(|window| window == b"\r\n\r\n") {
                    match stream.read(&mut buffer) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => head.extend_from_slice(&buffer[..n]),
                    }
                }
                std::thread::sleep(Duration::from_millis(300));
                let body = b"# Guide\n\n## Install\n";
                let _ = stream.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: text/markdown\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                        body.len()
                    )
                    .as_bytes(),
                );
                let _ = stream.write_all(body);
            }
        });
        let temp = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let root = crate::path_identity::canonicalize_normalized(temp.path());
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                project_root: Some(root.clone()),
                storage_dir: Some(storage.path().to_path_buf()),
                url_fetch_allow_private: true,
                ..Default::default()
            },
        );
        let line = slow_tool_line(
            &ctx,
            &root,
            "outline",
            json!({"target": format!("http://127.0.0.1:{port}/SECRET_DOC.md")}),
            &|request, ctx| {
                assert_eq!(request.command, "outline");
                let response = crate::commands::outline::handle_outline(&request, ctx);
                assert!(response.success, "{:?}", response.data);
                response
            },
        );
        assert!(
            line.contains(" cmd=outline target=url host=127.0.0.1 url_fetch="),
            "{line}"
        );
        let field = line
            .split_whitespace()
            .find_map(|field| field.strip_prefix("url_fetch="))
            .unwrap_or_else(|| panic!("no url_fetch field: {line}"));
        let value = |key: &str| {
            field
                .split(',')
                .find_map(|pair| pair.strip_prefix(key)?.strip_prefix(':'))
                .unwrap_or_else(|| panic!("no {key} in {line}"))
        };
        assert_eq!(value("fetches"), "1", "{line}");
        assert_eq!(value("cache_hits"), "0", "{line}");
        assert!(
            value("first_byte").parse::<f64>().unwrap() >= 300.0,
            "{line}"
        );
        assert!(!line.contains("SECRET_DOC"), "{line}");
        assert!(line.ends_with(" root=/repo"), "{line}");
    }

    /// A plain edit target is a file from its spelling, so a prepare never
    /// spends a filesystem validation (canonicalising every ancestor, asking
    /// the storage floor) on it; that validation belongs to the handler. The
    /// call runs through `run_tool_call`, so this sees the probe the translator
    /// is really handed, and a plain target records none.
    #[test]
    fn plain_edit_target_never_reaches_path_validation_during_prepare() {
        let temp = tempfile::tempdir().unwrap();
        let root = crate::path_identity::canonicalize_normalized(temp.path());
        let file = root.join("plain-target.ts");
        assert!(
            !crate::commands::edit_match::is_glob_pattern(&file.display().to_string()),
            "test path {file:?} has glob characters"
        );
        // Line-range items make this a multi-item batch, the one edit shape
        // that consults the probe; their content defines the new file, so the
        // prepare succeeds without the handler being able to find old text.
        let items: Vec<Value> = (0..10)
            .map(|index| {
                json!({
                    "startLine": index * 3 + 1,
                    "endLine": index * 3 + 1,
                    "content": format!("const value_{index} = 2;\n"),
                })
            })
            .collect();
        let _ = take_edit_target_probes_for_test();

        let _ = slow_edit_line(
            &crate::test_context(
                Box::new(crate::parser::TreeSitterProvider::new()),
                crate::config::Config {
                    project_root: Some(root.clone()),
                    ..Default::default()
                },
            ),
            &root,
            json!({ "path": file, "edits": items }),
        );

        let probes = take_edit_target_probes_for_test();
        for probe in &probes {
            assert!(
                crate::commands::edit_match::is_glob_pattern(probe),
                "a target without glob characters reached path validation: {probe}"
            );
        }
    }

    /// The slow-call line names what an edit was asked to do (target kind,
    /// match and replacement sizes, outcome) and how long each pipeline step
    /// took, and never carries the edit text or the file's path.
    #[test]
    fn slow_edit_line_carries_argument_shape_and_phase_times_but_never_text() {
        let temp = tempfile::tempdir().unwrap();
        // Not plain canonicalize: on Windows that returns a verbatim
        // `\\?\C:\...` path, whose `?` makes the edit translator treat the
        // target as a possible glob and route the call to `edit_match`
        // instead of `batch`, which this test pins.
        let root = crate::path_identity::canonicalize_normalized(temp.path());
        let file = root.join("private-name.ts");
        assert!(
            !crate::commands::edit_match::is_glob_pattern(&file.display().to_string()),
            "test path {file:?} has glob characters"
        );
        std::fs::write(&file, "const value = 1;\n").unwrap();
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                project_root: Some(root.clone()),
                ..Default::default()
            },
        );
        let missing = "SECRET-MATCH-0123456789";
        let replacement = "SECRET-REPLACEMENT-abcdefghij";
        let failed = slow_edit_line(
            &ctx,
            &root,
            serde_json::json!({"path": file, "oldString": missing, "newString": replacement}),
        );
        let expected = format!(
            " wait_ms=0 cmd=batch target=file edits=1 match_bytes={} replacement_bytes={} outcome=batch_edit_failed epoch=1 pre_dispatch_ms=",
            missing.len(),
            replacement.len()
        );
        assert!(
            failed.contains(&expected) && failed.ends_with(" root=/repo"),
            "expected {expected:?} and a trailing root=/repo\nin full slow-call line {failed:?}"
        );

        let applied = slow_edit_line(
            &ctx,
            &root,
            serde_json::json!({"path": file, "oldString": "value = 1", "newString": "SECRET-NEW = 2"}),
        );
        let expected = " cmd=batch target=file edits=1 match_bytes=9 replacement_bytes=14 outcome=ok edit_phases=backup:";
        assert!(
            applied.contains(expected),
            "expected {expected:?}\nin full slow-call line {applied:?}"
        );
        for phase in [
            "write:",
            ",format:",
            ",syntax:",
            ",validate:",
            ",diff:",
            ",lsp:",
        ] {
            assert!(applied.contains(phase), "missing {phase} in {applied}");
        }
        for line in [&failed, &applied] {
            for phase in [
                "queue",
                "translate",
                "exec",
                "format",
                "finalize",
                "egress",
                "egress_enqueue",
                "egress_queue",
                "egress_prepare",
                "egress_write",
            ] {
                let field = line
                    .split_whitespace()
                    .find(|field| field.starts_with(&format!("{phase}=")))
                    .unwrap();
                assert!(field.contains("ms/cpu="), "missing wall/CPU pair: {field}");
            }
            for secret in [missing, replacement, "SECRET", "private-name", "value = 1"] {
                assert!(!line.contains(secret), "{secret:?} leaked into {line}");
            }
        }
    }

    #[test]
    fn arg_shape_names_target_kinds_without_paths_or_url_paths() {
        let shape = |command: &str, params: Value| {
            let mut request = params;
            request["id"] = serde_json::json!("shape");
            request["command"] = serde_json::json!(command);
            let request: RawRequest = serde_json::from_value(request).unwrap();
            tool_call_arg_shape(&request)
        };
        assert_eq!(
            shape("outline", serde_json::json!({"files": ["/a", "/b", "/c"]})),
            "cmd=outline target=files[3]"
        );
        assert_eq!(
            shape(
                "outline",
                serde_json::json!({"directory": "/home/me/secret"})
            ),
            "cmd=outline target=directory"
        );
        assert_eq!(
            shape(
                "outline",
                serde_json::json!({"file": "https://user:pw@docs.example.com/private/path?token=abc"})
            ),
            "cmd=outline target=url host=docs.example.com"
        );
        assert_eq!(
            shape("outline", serde_json::json!({"file": "issue://42"})),
            "cmd=outline target=issue"
        );
        assert_eq!(
            shape("zoom", serde_json::json!({"targets": [{"file": "pr://7"}]})),
            "cmd=zoom target=pr"
        );
        assert_eq!(
            shape(
                "apply_patch",
                serde_json::json!({"patch_text": "*** Begin Patch"})
            ),
            "cmd=apply_patch patch_bytes=15"
        );
        assert_eq!(
            shape(
                "batch",
                serde_json::json!({"file": "/x.ts", "edits": [
                    {"match": "ab", "replacement": "cde"},
                    {"match": "f", "replacement": ""}
                ]})
            ),
            "cmd=batch target=file edits=2 match_bytes=3 replacement_bytes=3"
        );
    }

    #[test]
    fn repeat_observation_distinguishes_agent_task_status_from_native_plumbing() {
        assert!(RepeatObservation::for_agent_call(
            "session",
            "bash_status",
            &serde_json::json!({ "taskId": "task-1" }),
            false,
            false,
            false,
        )
        .is_some());
        assert!(RepeatObservation::for_agent_call(
            "session",
            "bash_status",
            &serde_json::json!({ "task_id": "task-1" }),
            false,
            false,
            false,
        )
        .is_none());
    }

    #[test]
    fn first_text_index_wait_fields_cross_the_continuation_boundary() {
        let mut trace = PhaseTrace::new(Instant::now());
        trace.note_arg_shape("query:string".into());
        let fields = trace.deferred_search_wait_fields();
        std::thread::spawn(move || {
            *fields.lock().unwrap() = Some("wait_readiness_ms=42".into());
        })
        .join()
        .unwrap();
        trace.mark_execute_done_after_await();
        assert_eq!(
            trace.arg_shape.as_deref(),
            Some("query:string wait_readiness_ms=42")
        );
    }

    #[test]
    fn phase_trace_reports_execution_and_writer_egress_subphases() {
        let t0 = Instant::now();
        let trace = PhaseTrace {
            executor_submitted: Some(t0 + Duration::from_millis(1)),
            job_admitted: Some(t0 + Duration::from_millis(3)),
            translate_done: Some(t0 + Duration::from_millis(6)),
            execute_done: Some(t0 + Duration::from_millis(10)),
            format_done: Some(t0 + Duration::from_millis(15)),
            finalize_done: Some(t0 + Duration::from_millis(21)),
            ..PhaseTrace::new(t0)
        };

        let phases = trace
            .finish(ToolCallEgressTiming {
                enqueued: t0 + Duration::from_millis(28),
                dequeued: t0 + Duration::from_millis(35),
                write_started: t0 + Duration::from_millis(37),
                write_finished: t0 + Duration::from_millis(48),
                frame_bytes: 262_144,
                queue_depth: 17,
                writer_active_at_enqueue: true,
                writer_queue_was_full: true,
                reserve_timeouts: 2,
                prepare_cpu: Some(Duration::from_micros(10)),
            })
            .unwrap();

        assert_eq!(phases.pre_dispatch, Duration::from_millis(1));
        assert_eq!(phases.pre_dispatch_other, Duration::from_millis(1));
        assert_eq!(phases.queue, Duration::from_millis(2));
        assert_eq!(phases.setup, Duration::ZERO);
        assert_eq!(phases.translate, Duration::from_millis(3));
        assert_eq!(phases.execute, Duration::from_millis(4));
        assert_eq!(phases.format, Duration::from_millis(5));
        assert_eq!(phases.finalize, Duration::from_millis(6));
        assert_eq!(phases.egress_enqueue, Duration::from_millis(7));
        assert_eq!(phases.egress_queue, Duration::from_millis(7));
        assert_eq!(phases.egress_prepare, Duration::from_millis(2));
        assert_eq!(phases.cpu.egress_prepare, Some(Duration::from_micros(10)));
        assert_eq!(phases.egress_write, Duration::from_millis(11));
        assert_eq!(phases.egress, Duration::from_millis(27));
        assert_eq!(phases.frame_bytes, 262_144);
        assert_eq!(phases.writer_queue_depth, 17);
        assert!(phases.writer_active_at_enqueue);
        assert!(phases.writer_queue_was_full);
        assert_eq!(phases.writer_reserve_timeouts, 2);
        assert_eq!(phases.total, Duration::from_millis(48));
    }

    /// Call-policy work between executor admission and argument translation
    /// is its own `setup` phase. It used to be reported as `translate`, which
    /// sent a slow worker policy build looking like slow argument translation.
    #[test]
    fn phase_trace_reports_call_policy_setup_apart_from_translation() {
        let mut trace = PhaseTrace::new(Instant::now());
        trace.mark_executor_submitted();
        trace.mark_job_admitted();
        std::thread::sleep(Duration::from_millis(30));
        trace.mark_setup_done();
        trace.mark_translate_done();
        let phases = finish_cpu_phase(trace);
        assert!(phases.setup >= Duration::from_millis(30), "{phases:?}");
        assert!(phases.translate < Duration::from_millis(30), "{phases:?}");
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        assert!(
            phases.cpu.setup.is_some() && phases.cpu.translate.is_some(),
            "{:?}",
            phases.cpu
        );
    }

    #[test]
    fn phase_trace_carries_wait_harvested_on_worker_to_finish_on_other_thread() {
        let mut trace = PhaseTrace::new(Instant::now());
        trace.mark_executor_submitted();
        let worker = std::thread::spawn(move || {
            trace.mark_job_admitted();
            crate::logging::note_tool_call_wait(WaitingOn::Limiter, Some("b-1-1"), 42);
            trace.mark_translate_done();
            trace.mark_execute_done();
            trace.mark_format_done();
            trace.mark_finalize_done();
            trace
        });
        let trace = worker.join().expect("worker");
        let phases = std::thread::spawn(move || {
            let now = Instant::now();
            trace.finish(ToolCallEgressTiming {
                enqueued: now,
                dequeued: now,
                write_started: now,
                write_finished: now,
                frame_bytes: 0,
                queue_depth: 0,
                writer_active_at_enqueue: false,
                writer_queue_was_full: false,
                reserve_timeouts: 0,
                prepare_cpu: None,
            })
        })
        .join()
        .expect("writer")
        .expect("complete phase trace");
        assert_eq!(phases.waiting_on, WaitingOn::Limiter);
        assert_eq!(phases.waiting_on_build_id.as_deref(), Some("b-1-1"));
        assert_eq!(phases.wait_ms, 42);
        assert_eq!(
            phases.cpu.translate.is_some(),
            cfg!(any(target_os = "linux", target_os = "macos"))
        );
        assert_eq!(
            phases.cpu.execute.is_some(),
            cfg!(any(target_os = "linux", target_os = "macos"))
        );
    }

    mod raw_request_construction {
        use std::hint::black_box;

        use super::*;
        use crate::test_allocations::count as count_allocations;

        fn context(preview: bool) -> ToolCallContext {
            ToolCallContext {
                project_root: PathBuf::from("/workspace"),
                session_id: Some("session-realistic".to_string()),
                request_id: "subc-7-42".to_string(),
                diagnostics_on_edit: true,
                preview,
                edit_slot_survives: None,
                report_registration_downgrade: false,
                standard_edit_grammar: false,
                head_catalog_key: None,
                disabled_tools: None,
                worker_session: false,
                host_tool_names: None,
            }
        }

        #[test]
        fn intentional_wait_is_classified_before_deferred_execution() {
            let app = crate::test_context(
                Box::new(crate::parser::TreeSitterProvider::new()),
                crate::config::Config::default(),
            );
            let mut ctx = context(false);
            ctx.standard_edit_grammar = true;
            for (name, args, expected) in [
                ("bash_watch", json!({"taskId": "task-test"}), true),
                ("bash", json!({"command": "echo ready", "wait": true}), true),
                (
                    "bash",
                    json!({"command": "echo ready", "wait": "true"}),
                    true,
                ),
                (
                    "bash",
                    json!({"command": "echo ready", "block_to_completion": true}),
                    true,
                ),
                (
                    "powershell",
                    json!({"command": "echo ready", "wait": true}),
                    true,
                ),
                (
                    "bash",
                    json!({"command": "echo ready", "wait": false}),
                    false,
                ),
                ("bash", json!({"command": "echo ready"}), false),
                (
                    "bash",
                    json!({"command": "echo ready", "background": true}),
                    false,
                ),
                ("bash_status", json!({"taskId": "task-test"}), false),
                ("read", json!({"path": "example.rs", "wait": true}), false),
            ] {
                let mut trace = PhaseTrace::new(Instant::now());
                trace.mark_executor_submitted();
                trace.mark_job_admitted();
                let prepared = prepare_tool_call(
                    name,
                    args,
                    &crate::subc_format::FormatContext::default(),
                    &ctx,
                    &app,
                    Some(&mut trace),
                )
                .unwrap_or_else(|result| panic!("{name}: {:?}", result.response));
                assert_eq!(
                    trace.intentional_wait, expected,
                    "{name}: {:?}",
                    prepared.request
                );
                let phases = finish_cpu_phase(trace);
                assert_eq!(phases.intentional_wait, expected, "{name}");
            }
        }

        #[test]
        fn host_tool_names_come_from_the_envelope_never_from_the_arguments() {
            let mut params = serde_json::Map::new();
            params.insert("command".into(), json!("ls"));
            // An agent that writes the field into its arguments gets it removed.
            params.insert(
                crate::host_tool_names::HOST_TOOL_NAMES_FIELD.into(),
                json!({"bash": "agent-chosen"}),
            );
            let plain = raw_request_from_translated("bash".into(), params.clone(), &context(false))
                .expect("request");
            assert!(plain.sent_host_tool_names().is_none(), "{:?}", plain.params);

            let mut with_names = context(false);
            with_names.host_tool_names = Some(crate::host_tool_names::HostToolNames {
                bash: "shell".into(),
                apply_patch: "patch".into(),
            });
            let named =
                raw_request_from_translated("bash".into(), params, &with_names).expect("request");
            assert_eq!(named.host_tool_names().shell(), "shell");
            assert_eq!(named.host_tool_names().patch(), "patch");
        }

        #[test]
        fn database_refusal_closes_every_trace_phase() {
            let app = crate::test_context(
                Box::new(crate::parser::TreeSitterProvider::new()),
                crate::config::Config::default(),
            );
            app.mark_database_runtime_initializing_for_test();
            let mut trace = PhaseTrace::new(Instant::now());
            trace.mark_executor_submitted();
            trace.mark_job_admitted();
            let result = prepare_tool_call(
                "write",
                json!({}),
                &crate::subc_format::FormatContext::default(),
                &context(false),
                &app,
                Some(&mut trace),
            );
            let result = match result {
                Err(result) => result,
                Ok(_) => panic!("database gate must refuse"),
            };
            assert_eq!(result.response.data["code"], "database_initializing");
            let now = Instant::now();
            assert!(
                trace
                    .finish(ToolCallEgressTiming {
                        enqueued: now,
                        dequeued: now,
                        write_started: now,
                        write_finished: now,
                        frame_bytes: 0,
                        queue_depth: 0,
                        writer_active_at_enqueue: false,
                        writer_queue_was_full: false,
                        reserve_timeouts: 0,
                        prepare_cpu: None,
                    })
                    .is_some(),
                "database refusal must retain timing telemetry"
            );
        }

        #[test]
        fn non_object_tool_args_are_rejected_before_dispatch() {
            let app = crate::test_context(
                Box::new(crate::parser::TreeSitterProvider::new()),
                crate::config::Config::default(),
            );
            for args in [Value::Null, json!([1]), json!("text"), json!(5)] {
                let result = prepare_tool_call(
                    "ping",
                    args,
                    &crate::subc_format::FormatContext::default(),
                    &context(false),
                    &app,
                    None,
                );
                let result = match result {
                    Err(result) => result,
                    Ok(_) => panic!("non-object arguments must not dispatch"),
                };
                assert_eq!(result.response.data["code"], "invalid_request");
            }
        }

        fn object(value: Value) -> serde_json::Map<String, Value> {
            value.as_object().cloned().expect("test input is an object")
        }

        fn legacy_raw_request(
            command: String,
            mut params: serde_json::Map<String, Value>,
            ctx: &ToolCallContext,
        ) -> Result<RawRequest, String> {
            if ctx.preview {
                params.insert("preview".to_string(), json!(true));
            }
            params.insert("id".to_string(), json!(ctx.request_id.clone()));
            params.insert("command".to_string(), json!(command));
            params.insert("session_id".to_string(), json!(ctx.session_id.clone()));
            serde_json::from_value(Value::Object(params)).map_err(|error| error.to_string())
        }

        fn dispatch_result_bytes(request: RawRequest) -> Vec<u8> {
            let response = Response::success(
                request.id.clone(),
                json!({
                    "received_command": request.command,
                    "received_lsp_hints": request.lsp_hints,
                    "received_session_id": request.session_id,
                    "received_params": request.params,
                }),
            );
            serde_json::to_vec(&response).expect("serialize recording dispatch response")
        }

        #[test]
        fn worker_role_comes_from_the_context_never_the_agent_arguments() {
            let spoofed = object(json!({ "command": "make", "worker_session": true }));
            let primary =
                raw_request_from_translated("bash".to_string(), spoofed.clone(), &context(false))
                    .unwrap();
            assert!(
                !primary.worker_session(),
                "an agent argument must not set the role"
            );

            let mut worker_ctx = context(false);
            worker_ctx.worker_session = true;
            let worker = raw_request_from_translated(
                "bash".to_string(),
                object(json!({ "command": "make" })),
                &worker_ctx,
            )
            .unwrap();
            assert!(worker.worker_session());
        }

        #[test]
        fn direct_raw_request_construction_avoids_flatten_rematerialization() {
            let direct_params = object(json!({
                "file": "/workspace/src/main.rs",
                "start_line": 150,
                "end_line": 229,
            }));
            let legacy_params = direct_params.clone();
            let ctx = context(false);
            let direct_command = "read".to_string();
            let legacy_command = direct_command.clone();

            let (direct, direct_allocations) = count_allocations(|| {
                raw_request_from_translated(direct_command, direct_params, &ctx)
                    .expect("direct request")
            });
            let (legacy, legacy_allocations) = count_allocations(|| {
                legacy_raw_request(legacy_command, legacy_params, &ctx).expect("legacy request")
            });
            black_box((&direct, &legacy));

            assert_eq!(direct_allocations, 2);
            assert!(
                legacy_allocations >= 20,
                "legacy flatten path unexpectedly used only {legacy_allocations} allocations"
            );
            assert!(
                legacy_allocations >= direct_allocations + 18,
                "direct={direct_allocations}, legacy={legacy_allocations}"
            );
        }

        #[test]
        fn direct_raw_request_matches_legacy_dispatch_bytes() {
            let edits = (0..100)
                .map(|index| {
                    json!({
                        "match": format!("old declaration {index}"),
                        "replacement": format!("new declaration {index}"),
                        "replace_all": false,
                    })
                })
                .collect::<Vec<_>>();
            let cases = [
                (
                    "read",
                    "read",
                    object(json!({
                        "file": "/workspace/src/main.rs",
                        "start_line": 1,
                        "end_line": 80,
                    })),
                    false,
                ),
                (
                    "write",
                    "write",
                    object(json!({
                        "file": "/workspace/src/new.rs",
                        "content": "fn created() {}\n",
                        "create_dirs": true,
                    })),
                    false,
                ),
                (
                    "batch-edit-100",
                    "batch",
                    object(json!({
                        "file": "/workspace/src/large.rs",
                        "edits": edits,
                    })),
                    false,
                ),
                (
                    "preview",
                    "read",
                    object(json!({"file": "/workspace/src/main.rs"})),
                    true,
                ),
                (
                    "lsp-hints",
                    "move_symbol",
                    object(json!({
                        "file": "/workspace/src/main.rs",
                        "symbol": "run",
                        "destination": "/workspace/src/moved.rs",
                        "lsp_hints": {
                            "symbols": [{
                                "name": "run",
                                "file": "/workspace/src/main.rs",
                                "line": 12,
                                "kind": "function",
                            }],
                        },
                    })),
                    false,
                ),
                (
                    "null-lsp-hints",
                    "move_symbol",
                    object(json!({
                        "file": "/workspace/src/main.rs",
                        "symbol": "run",
                        "destination": "/workspace/src/moved.rs",
                        "lsp_hints": null,
                    })),
                    false,
                ),
            ];

            for (label, command, params, preview) in cases {
                let ctx = context(preview);
                let direct = raw_request_from_translated(command.to_string(), params.clone(), &ctx)
                    .expect("direct request");
                let legacy =
                    legacy_raw_request(command.to_string(), params, &ctx).expect("legacy request");

                assert_eq!(
                    dispatch_result_bytes(direct),
                    dispatch_result_bytes(legacy),
                    "recording dispatch response differed for {label}"
                );
            }
        }

        #[test]
        fn reserved_method_diagnostic_names_supplied_argument_and_preserves_error_code() {
            let app = crate::test_context(
                Box::new(crate::parser::TreeSitterProvider::new()),
                crate::config::Config::default(),
            );
            let result = prepare_tool_call(
                "ping",
                json!({"method": "agent-supplied-command"}),
                &crate::subc_format::FormatContext::default(),
                &context(false),
                &app,
                None,
            );
            let Err(result) = result else {
                panic!("reserved argument must not dispatch")
            };
            assert_eq!(result.response.data["code"], "invalid_request");
            assert_eq!(
                result.response.data["message"],
                "failed to build request from tool call: argument `method` is reserved"
            );
        }

        #[test]
        fn direct_raw_request_preserves_method_alias_rejection() {
            let params = object(json!({"method": "agent-supplied-command"}));
            let ctx = context(false);
            let direct_error =
                raw_request_from_translated("read".to_string(), params.clone(), &ctx)
                    .expect_err("method alias must conflict with server-owned command");
            let legacy_error = legacy_raw_request("read".to_string(), params, &ctx)
                .expect_err("legacy path rejects the duplicate alias");

            assert_eq!(direct_error, "argument `method` is reserved");
            assert_eq!(legacy_error, "duplicate field `command`");
        }

        #[test]
        fn direct_raw_request_preserves_bash_command_param() {
            let params = object(json!({
                "command": "echo standalone-tool-call-ok",
                "background": false,
            }));
            let ctx = context(false);
            let request = raw_request_from_translated("bash".to_string(), params, &ctx)
                .expect("bash request");

            assert_eq!(request.command, "bash");
            assert_eq!(
                request.params.get("command").and_then(Value::as_str),
                Some("echo standalone-tool-call-ok")
            );
        }

        #[test]
        fn direct_raw_request_still_strips_command_param_for_non_bash_tools() {
            let params = object(json!({"command": "agent-supplied-command"}));
            let ctx = context(false);
            let request = raw_request_from_translated("read".to_string(), params, &ctx)
                .expect("read request");

            assert_eq!(request.command, "read");
            assert!(request.params.get("command").is_none());
        }

        #[cfg(test)]
        use aft_engine::test_bridge::display_data::AppContextTestExt as _;
    }
}
