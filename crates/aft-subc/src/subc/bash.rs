//! Deferred bash orchestration and trust-gated shell helpers for subc route calls.

use crate::bash_background::TaskIdentityAuth;

#[cfg(all(test, unix))]
#[path = "bash_keepalive_tests.rs"]
mod keepalive_wait_tests;
pub(super) mod program_approval;

#[path = "bash_handoff.rs"]
mod retained_handoff;
use retained_handoff::background_handoff_frame;
pub(super) use retained_handoff::{background_handoff_result, person_detach_message};

use super::*;
mod handoff;
use self::handoff::build_detached_frame;
pub(super) fn requests_host(tool: &str, arguments: &Value) -> bool {
    matches!(tool, "bash" | "powershell")
        && arguments
            .get("sandbox")
            .or_else(|| {
                arguments
                    .get("params")
                    .and_then(|params| params.get("sandbox"))
            })
            .and_then(Value::as_str)
            == Some("host")
}

#[derive(Clone)]
pub struct BashWaitCancel {
    pub keepalive: Option<crate::tool_progress::Progress>,
    pub speech_seed: Option<super::speech_startup::Launch>,
    pub run_scope: Option<Arc<super::run_scope::RunScope>>,
    pub scope: Option<subc_protocol::scope::ScopeStamp>,
    pub late_results: bool,
    /// The call-ledger carrier to record this call under when it is not the
    /// spawn principal's own id: a codemode program's call runs with its head
    /// agent's principal, but its ledger rows belong to the run route that sent
    /// it, so `late_results` and `tool.withdraw` on that route find them.
    pub ledger_carrier: Option<String>,
    pub connection: PersistentCancelSignal,
    pub route: PersistentCancelSignal,
    /// Open while the daemon drains this module; a foreground wait that sees it
    /// detaches its command into a background task and answers at once.
    pub drain: drain::ModuleDrainWindow,
}

impl BashWaitCancel {
    async fn cancelled(&self) {
        tokio::select! {
            _ = self.connection.cancelled() => {}
            _ = self.route.cancelled() => {}
        }
    }
}

pub struct RouteBashCancel {
    pub token: PersistentCancelSignal,
    pub active_waits: usize,
}

pub(super) struct BashElicitationPlan {
    pub(super) command: String,
    pub(super) asks: Vec<crate::bash_permissions::PermissionAsk>,
    pub(super) grants: Vec<String>,
}

pub struct BashDeferredCompletion {
    route: RouteChannel,
    corr: u64,
    flags: Flags,
    ver: u8,
    root: ProjectRootId,
    request_id: String,
    pub result: Option<ToolCallResult>,
    pub held_frame: Option<WriterFrame>,
    pub fatal: bool,
    /// True for the completion that removes the held request and decrements its
    /// root and route wait counts. A panic observed after a deadline reply sets
    /// this false because that reply already settled those counts.
    pub settles_hold: bool,
}

#[cfg(any(test, feature = "test-hooks"))]
impl BashDeferredCompletion {
    pub fn response_for_test(&self) -> &Response {
        &self
            .result
            .as_ref()
            .expect("bash completion result")
            .response
    }

    /// The text the caller sees, or `None` for a completion that carries no
    /// result (the call was already answered elsewhere, or cancelled).
    pub fn text_for_test(&self) -> Option<&str> {
        self.result.as_ref().map(|result| result.text.as_str())
    }

    #[cfg(unix)]
    pub fn reply_frame_for_test(
        &self,
        policy: super::wire::ToolResponsePolicy,
    ) -> super::wire::WriterFrame {
        build_tool_response_frame(
            self.ver,
            self.route,
            self.corr,
            self.flags,
            self.result.as_ref().expect("bash completion result"),
            policy,
        )
        .unwrap()
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct BashTranslatedSettings {
    pub background: bool,
    pub pty: bool,
    pub wait: bool,
    pub block_to_completion: bool,
    pub timeout: Option<u64>,
}

pub enum BashSpawnControl {
    Immediate,
    Foreground {
        task_id: String,
        session_id: String,
        project_root: Option<PathBuf>,
        storage_dir: PathBuf,
        deadline: Instant,
        block_to_completion: bool,
        /// Held-call diagnostics retain the requested blocking mode even if
        /// a deadline returns a still-running task to the caller.
        blocking_intent: bool,
        timeout: Option<u64>,
        wait_window_ms: u64,
        detach_on_user_message: bool,
        worker_session: bool,
        /// The configured wait limit bounding a blocking call in any session
        /// (`wait: true` or `block_to_completion`).
        worker_cap_ms: Option<u64>,
        /// Cached before polling so the reply watchdog never needs task locks.
        blocking_handoff_response: Option<Response>,
        /// For a blocking call: the instant its wait hands a remote task back
        /// to the background, and that wait in milliseconds from when the
        /// call arrived (see `remote_block_handback_ms`).
        remote_handback: Option<(Instant, u64)>,
    },
}

pub enum BashPollControl {
    Done,
    HandedOff,
    Promote,
    Wait,
    /// The module loop already answered the call; the poll changed nothing.
    Abandoned,
}

/// Ends a poll job that found its call already answered by the module loop,
/// without touching the task or its wait registration (the loop owns both).
fn abandon_bash_poll(
    request_id: String,
    control_tx: &mut Option<oneshot::Sender<BashPollControl>>,
) -> Response {
    if let Some(tx) = control_tx.take() {
        let _ = tx.send(BashPollControl::Abandoned);
    }
    Response::success(request_id, json!({ "subc_bash_step": "abandoned" }))
}

/// Ends the wait registration a foreground bash call holds for its task.
fn release_wait_registration(
    registry: &crate::bash_background::BgTaskRegistry,
    session_id: &str,
    task_id: &str,
    wait_mode: bool,
) {
    if wait_mode {
        registry.end_wait_mode_session(session_id, task_id);
    } else {
        registry.unregister_foreground_task(session_id, task_id);
    }
}

/// What one wake of a deferred bash wait learned about its task.
pub struct DeferredWaitObservation {
    /// The task reached a terminal state, or is no longer in the registry.
    pub target_finished: bool,
    /// A `wait: true` call's session asked to detach the wait.
    pub detach_pending: bool,
    pub remote_handback_due: bool,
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
pub async fn observe_deferred_bash_wait(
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
        }
    })
    .await
    // A panicked read learned nothing; hand the decision to the executor poll,
    // which reads the task again and answers the call either way.
    .unwrap_or(DeferredWaitObservation {
        target_finished: true,
        detach_pending: false,
        remote_handback_due: false,
    })
}

#[cfg(all(unix, any(test, feature = "test-hooks")))]
pub fn stateful_module_drain_reply_for_test(
    registry: &crate::bash_background::BgTaskRegistry,
    task_id: &str,
    session_id: &str,
    request_id: &str,
    worker_session: bool,
    bash_watch_available: bool,
) -> Response {
    let response = Response::success(
        request_id,
        json!({
            "output": format!("{}{}",
                crate::commands::bash_orchestrate::format_module_drain_detach_message(task_id, worker_session, bash_watch_available),
                crate::commands::bash_orchestrate::kill_deadline_note(registry, task_id, session_id, worker_session)),
            "task_id": task_id,
            "status": "running",
        }),
    );
    crate::commands::bash_orchestrate::with_runon_capture_state(
        registry, task_id, session_id, response,
    )
}

/// Settles a held call off the executor and the module loop's thread, because
/// promotion writes task metadata and stopping a command can wait for its exit.
/// Drain detaches; an explicit Cancel stops a server-completion command.
pub fn detach_held_bash_in_background(target: drain::BashDetachTarget, cancelled: bool) {
    tokio::task::spawn_blocking(move || detach_held_bash_sync(target, cancelled));
}

fn running_hold_route(identity: &RouteIdentity) -> bool {
    identity.call_mode == subc_protocol::call_mode::CallMode::Codemode
        && identity.held_reply
        && identity.tool_result_body
        && (identity.run_owner.is_some()
            || identity
                .scope
                .as_ref()
                .is_some_and(|scope| scope.kind == subc_protocol::scope::ScopeKind::Ephemeral))
}

/// The authenticated bind principals of the runners that host head agents
/// (Thalamus's runners and Broca), whose heads get a `background` launch
/// answered at once (see `submit_deferred_bash`): the runner wakes an idle
/// head when the completion notice arrives. Matched exactly: a harness label
/// or a module name that merely starts the same way never qualifies.
const BACKGROUND_HANDBACK_CARRIERS: [&str; 3] = [
    "reserved:thalamus-harness",
    "reserved:thalamus-pi",
    "reserved:broca",
];

/// Whether `identity` is a head agent's route on a runner that hosts heads:
/// a tool-provider v1 route bound under a head scope by one of
/// [`BACKGROUND_HANDBACK_CARRIERS`]. The route must be first-party, because
/// only first-party routes receive a task's completion notice; a codemode
/// call acting for its owner has its own rule and never qualifies here.
pub fn runner_head_route(identity: &RouteIdentity) -> bool {
    let crate::sandbox_spawn::AuthenticatedPrincipal::RouteBind {
        principal_id: Some(principal),
        ..
    } = &identity.spawn_principal
    else {
        return false;
    };
    identity.role == super::tool_provider::RouteRole::ToolProviderV1
        && matches!(identity.trust, BindTrust::FirstParty)
        && identity.run_owner.is_none()
        && identity
            .scope
            .as_ref()
            .is_some_and(|scope| scope.kind == subc_protocol::scope::ScopeKind::Head)
        && BACKGROUND_HANDBACK_CARRIERS.contains(&principal.as_str())
}

async fn running_hold_frame(
    target: &drain::BashDetachTarget,
    route: RouteChannel,
    corr: u64,
    include_structured: bool,
) -> Result<Option<WriterFrame>, SubcError> {
    use cortexkit_role_tool_provider::result::held_reasons::RUNNING;
    let frame = wire::build_held_frame(
        target.ver,
        route,
        corr,
        target.flags,
        RUNNING,
        Some(json!({"task_id": target.task_id})),
    )?;
    let registry = target.registry.clone();
    let task = target.task_id.clone();
    let body = retained_release_body(&frame, target)?;
    let persisted = tokio::task::spawn_blocking(move || {
        registry.hold_running_call(&task, &body, include_structured)
    })
    .await;
    match persisted {
        Ok(Ok(publish)) => Ok(publish.then(|| WriterFrame::held(frame, RUNNING, false))),
        error => {
            let registry = target.registry.clone();
            let task = target.task_id.clone();
            let session = target.session_id.clone();
            let _ = tokio::task::spawn_blocking(move || registry.kill(&task, &session)).await;
            log::warn!("call ledger running hold failed: {error:?}");
            Err(SubcError::WriterClosed)
        }
    }
}

fn retained_release_body(
    frame: &Frame,
    target: &drain::BashDetachTarget,
) -> Result<Vec<u8>, SubcError> {
    let mut body: serde_json::Value =
        serde_json::from_slice(&frame.body).map_err(SubcError::Json)?;
    body["_aft_release_watch_available"] = json!(target
        .format_context
        .bash_watch_available
        .unwrap_or(target.worker_session));
    serde_json::to_vec(&body).map_err(SubcError::Json)
}

pub fn detach_held_bash_sync(target: drain::BashDetachTarget, cancelled: bool) -> bool {
    let mut stopped = false;
    if cancelled && target.server_completion {
        stopped = target
            .registry
            .kill(&target.task_id, &target.session_id)
            .is_ok_and(|task| {
                let status = task.info.status;
                status.is_terminal() && status != crate::protocol::BgTaskStatus::FateUnknown
            });
    } else if target.run_scoped {
        // A run's carrier can reconnect without ending the run. Leave its
        // process alive until the daemon's scope.describe response confirms the run ended; the
        // command's normal hard timeout still applies while confirmation waits.
    } else if let Err(error) = target.registry.promote(&target.task_id, &target.session_id) {
        // Runs on a shared blocking-pool thread; tag with the task's session.
        crate::log_ctx::with_session(Some(target.session_id.clone()), || {
            crate::slog_warn!(
                "subc attach: bash background handoff failed task_id={:?} session={:?} error={:?}",
                target.task_id,
                target.session_id,
                error
            );
        });
    } else if cancelled {
        // The caller saw only the cancellation; name the still-running task
        // on the session's next bash call.
        target
            .registry
            .note_cancelled_call(&target.task_id, &target.session_id);
    }
    release_wait_registration(
        &target.registry,
        &target.session_id,
        &target.task_id,
        target.wait_mode,
    );
    stopped
}

/// Answers the held bash calls the module loop must answer itself (see
/// [`drain::HeldBashCalls::claim_for_module_loop`]). A drained call gets the
/// same detached response its own wait loop would have sent. A cancelled call
/// gets the usual `cancelled` error and stops its server-completion command;
/// older timed waits instead hand the command to the background for later
/// completion delivery. Returns how many calls were answered.
pub async fn answer_held_bash_calls_from_module_loop(
    tx: &WriterSender,
    routes: &HashMap<RouteChannel, RouteIdentity>,
    metrics: &DispatchPathMetrics,
    drain_due: bool,
) -> Result<usize, SubcError> {
    let claimed = metrics.held_bash_calls.claim_for_module_loop(drain_due);
    let answered = claimed.len();
    for (route, corr, target, reason) in claimed {
        log::info!(
            "subc attach: answered held bash call {} on route {route} corr={corr} from the module loop (reason={reason:?}); task {} {}",
            target.request_id,
            target.task_id,
            held_bash_handoff_action(target.server_completion, target.run_scoped, reason)
        );
        let frame: Option<WriterFrame> = match (reason, routes.get(&route)) {
            (_, None) => None,
            (drain::BashLoopAnswer::Drain, Some(identity))
                if target.server_completion && running_hold_route(identity) =>
            {
                running_hold_frame(
                    &target,
                    route,
                    corr,
                    !matches!(identity.trust, BindTrust::Untrusted),
                )
                .await?
            }
            (drain::BashLoopAnswer::Drain, Some(_)) if target.server_completion => {
                Some(build_detached_frame(&target, route.channel, route.epoch, corr)?.into())
            }
            (drain::BashLoopAnswer::Drain, Some(identity)) => Some(background_handoff_frame(
                &target,
                identity,
                route,
                corr,
                crate::commands::bash_orchestrate::format_module_drain_detach_message(
                    &target.task_id,
                    target.worker_session,
                    target
                        .format_context
                        .bash_watch_available
                        .unwrap_or(target.worker_session),
                ),
            )?),
            (drain::BashLoopAnswer::Cancel, Some(_)) => Some(
                Frame::build_with_version(
                    target.ver,
                    FrameType::Error,
                    target.flags,
                    route.channel,
                    route.epoch,
                    corr,
                    serde_json::to_vec(
                        &ErrorBody::new("cancelled", "request cancelled")
                            .with_detail(json!({"task_id": target.task_id})),
                    )
                    .map_err(SubcError::Json)?,
                )
                .map_err(SubcError::FrameBuild)?
                .into(),
            ),
        };
        let observation = metrics
            .step_order
            .handoff(route, corr)
            .then(|| Arc::clone(&metrics.step_order));
        tokio::task::spawn_blocking(move || {
            if detach_held_bash_sync(target, matches!(reason, drain::BashLoopAnswer::Cancel)) {
                if let Some(step_order) = observation {
                    step_order.stopped_after_handoff(route, corr);
                }
            }
        });
        if let Some(frame) = frame {
            send_reliable_writer_frame(tx, metrics, frame, "held bash answer").await?;
        }
    }
    Ok(answered)
}

pub fn held_bash_handoff_action(
    server_completion: bool,
    run_scoped: bool,
    reason: drain::BashLoopAnswer,
) -> &'static str {
    if matches!(reason, drain::BashLoopAnswer::Cancel) && server_completion {
        "is being stopped because the call was cancelled"
    } else if run_scoped {
        "remains governed by its run scope"
    } else {
        "keeps running in the background"
    }
}

/// Answers a held bash call that `tool.yield` handed back (see
/// [`drain::HeldBashCalls::claim_for_yield`]). The reply names the task the
/// command now runs as, in the words a foreground wait gets when a user
/// message detaches it. The command is promoted, never killed: it keeps
/// running as an ordinary background task, and its completion reaches the
/// launching session as a notice like any background task's.
pub async fn answer_yielded_bash_call(
    tx: &WriterSender,
    identity: &RouteIdentity,
    metrics: &DispatchPathMetrics,
    route: RouteChannel,
    corr: u64,
    target: drain::BashDetachTarget,
    restart: bool,
) -> Result<(), SubcError> {
    if restart {
        let detail = Some(json!({"task_id": target.task_id}));
        let frame =
            super::call_yield::restart_held_frame(target.ver, route, corr, target.flags, detail)?;
        // The conformance kit expects a first reply that did not answer a
        // yield. Its synthetic restart trigger still uses the real task and
        // ledger hold, but emits the ordinary running-held first reply.
        #[cfg(feature = "test-hooks")]
        let frame = if runner_head_route(identity)
            && std::env::var_os("AFT_TEST_CONFORMANCE_BASH_WAIT_READY").is_some_and(|dir| {
                PathBuf::from(dir)
                    .join(format!(
                        "{}-{}-{corr}.held-release",
                        route.channel, route.epoch
                    ))
                    .is_file()
            }) {
            WriterFrame::held(
                wire::build_held_frame(
                    target.ver,
                    route,
                    corr,
                    target.flags,
                    "running",
                    Some(json!({"task_id": target.task_id})),
                )?,
                "running",
                false,
            )
        } else {
            frame
        };
        let registry = target.registry.clone();
        let task = target.task_id.clone();
        let body = retained_release_body(&frame, &target)?;
        let structured = !matches!(identity.trust, BindTrust::Untrusted);
        let persisted = tokio::task::spawn_blocking(move || {
            registry.hold_running_call(&task, &body, structured)
        })
        .await;
        let frame = match persisted {
            Ok(Ok(_)) => {
                // A person's message may later release this hold through the
                // ledger; keep what its live handoff reply is built from.
                metrics
                    .held_bash_calls
                    .remember_restart_hold(target.clone());
                frame
            }
            error => {
                log::warn!("runner restart hold failed: {error:?}");
                let registry = target.registry.clone();
                let task = target.task_id.clone();
                let session = target.session_id.clone();
                let unknown = tokio::task::spawn_blocking(move || {
                    registry.unknown_bash_result_for_task(&task, &session)
                })
                .await
                .unwrap_or_else(|_| {
                    crate::db::call_ledger::unknown_bash_result(&target.task_id, None, "")
                });
                Frame::build_with_version(
                    target.ver,
                    unknown.ty,
                    target.flags,
                    route.channel,
                    route.epoch,
                    corr,
                    unknown.body,
                )
                .map_err(SubcError::FrameBuild)?
                .into()
            }
        };
        // Keep the task foreground to avoid a session notice that would
        // duplicate the result delivered through the call ledger.
        release_wait_registration(
            &target.registry,
            &target.session_id,
            &target.task_id,
            target.wait_mode,
        );
        return send_reliable_writer_frame(tx, metrics, frame, "yielded bash hold").await;
    }
    let frame = background_handoff_frame(
        &target,
        identity,
        route,
        corr,
        person_detach_message(&target),
    )?;
    log::info!(
        "subc attach: handed back bash call {} on route {route} corr={corr} for tool.yield; task {} keeps running in the background",
        target.request_id,
        target.task_id,
    );
    metrics.step_order.handoff(route, corr);
    detach_held_bash_in_background(target, false);
    send_reliable_writer_frame(tx, metrics, frame, "yielded bash answer").await
}

fn bash_settings_from_translated(args: &serde_json::Map<String, Value>) -> BashTranslatedSettings {
    BashTranslatedSettings {
        background: args
            .get("background")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        pty: args.get("pty").and_then(Value::as_bool).unwrap_or(false),
        wait: args.get("wait").and_then(Value::as_bool).unwrap_or(false),
        block_to_completion: args
            .get("block_to_completion")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        timeout: args.get("timeout").and_then(Value::as_u64),
    }
}

pub(super) fn provider_shell_selector(name: &str, args: &mut serde_json::Map<String, Value>) {
    // The public selector distinguishes PowerShell from the default bash;
    // `shell: "bash"` is not part of the bash tool's argument grammar.
    if name == "powershell" {
        args.insert("shell".into(), json!("powershell"));
    } else {
        args.remove("shell");
    }
}

pub(super) fn prepare_bash_elicitation_plan(
    arguments: &Value,
    project_root: &Path,
) -> Result<BashElicitationPlan, crate::subc_translate::TranslateError> {
    let translated = crate::subc_translate::subc_translate("bash", arguments, project_root)?;
    let command = translated
        .args
        .get("command")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let workdir = translated
        .args
        .get("workdir")
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .unwrap_or_else(|| project_root.to_path_buf());
    // PowerShell is not POSIX shell. Its AST must never be fed to the bash
    // scanner, so untrusted routes require a conservative exact-command ask.
    let asks = if translated.args.get("shell").and_then(Value::as_str) == Some("powershell") {
        vec![crate::bash_permissions::PermissionAsk {
            kind: crate::bash_permissions::PermissionKind::Bash,
            patterns: vec![command.clone()],
            always: Vec::new(),
            reason: None,
            unreadable: false,
            targets: Vec::new(),
        }]
    } else {
        crate::bash_permissions::scan::scan_with_project_root(&command, project_root, &workdir)
    };
    let grants = permission_grants_for_retry(&asks);
    Ok(BashElicitationPlan {
        command,
        asks,
        grants,
    })
}

pub(super) fn permission_grants_for_retry(
    asks: &[crate::bash_permissions::PermissionAsk],
) -> Vec<String> {
    asks.iter()
        .flat_map(|ask| {
            if ask.always.is_empty() {
                ask.patterns.iter()
            } else {
                ask.always.iter()
            }
        })
        .cloned()
        .collect()
}

pub(super) fn finalized_bash_result(
    mut response: Response,
    ctx: &AppContext,
    session_id: &str,
    format_context: &crate::subc_format::FormatContext,
    allow_bg_completions: bool,
    repeat: Option<crate::run_tool_call::RepeatObservation>,
) -> ToolCallResult {
    response.notices.route = format_context.runner_notice.clone().map(|route| route as _);
    crate::subc::runner_notices::notice_templates::deliver(&mut response, None);
    if let Some(hint) = &format_context.bash_code_search_hint {
        let root = ctx.config().project_root.clone().unwrap_or_default();
        hint.deliver(&mut response, &root);
    }
    // The bash formatter never renders `bg_completions`, so formatting before finalization
    // yields the same text and lets the finalizer append the status bar to it.
    let mut text =
        crate::subc_format::format_response_with_context("bash", &response, format_context);
    // Observe before finalizing: the status bar the finalizer appends carries
    // moving counts that would make identical results hash differently.
    if let Some(repeat) = repeat {
        repeat.observe(ctx, &mut response, &mut text);
    }
    crate::response_finalize::finalize_redisplayed_bash_response(
        &mut response,
        &mut text,
        ctx,
        session_id,
        allow_bg_completions,
    );
    ctx.bash_background().capture_display_reply(&response.data);
    ToolCallResult { text, response }
}

pub fn bash_result_from_response(
    mut response: Response,
    format_context: &crate::subc_format::FormatContext,
) -> ToolCallResult {
    response.notices.route = format_context.runner_notice.clone().map(|route| route as _);
    crate::subc::runner_notices::notice_templates::deliver(&mut response, None);
    let mut text =
        crate::subc_format::format_response_with_context("bash", &response, format_context);
    if response.data["output"]
        .as_str()
        .is_some_and(|output| output.ends_with(REMOTE_INPUT_CAPTURE_WARNING))
        && !text.contains(REMOTE_INPUT_CAPTURE_WARNING)
    {
        text.push_str(&format!("\n{REMOTE_INPUT_CAPTURE_WARNING}"));
    }
    ToolCallResult { text, response }
}

pub fn observe_completed_bash_result(
    mut result: ToolCallResult,
    ctx: &AppContext,
    format_context: &crate::subc_format::FormatContext,
    repeat: Option<crate::run_tool_call::RepeatObservation>,
) -> ToolCallResult {
    // Only the reply selected for delivery records the call in the repeat breaker.
    // Hash its bare command output, then restore the status bar and warning text
    // that the executor already appended, so changing counts do not change the hash.
    let mut text =
        crate::subc_format::format_response_with_context("bash", &result.response, format_context);
    let suffix = result
        .text
        .strip_prefix(&text)
        .unwrap_or_default()
        .to_owned();
    if let Some(repeat) = repeat {
        repeat.observe(ctx, &mut result.response, &mut text);
    }
    text.push_str(&suffix);
    result.text = text;
    result
}

fn bash_background_launch_response(
    request_id: &str,
    task_id: &str,
    is_pty: bool,
    worker_session: bool,
    bash_watch_available: bool,
    deadline_note: &str,
) -> Response {
    Response::success(
        request_id,
        json!({
            "output": format!(
                "{}{deadline_note}",
                crate::commands::bash_orchestrate::format_background_launch(
                    task_id,
                    is_pty,
                    worker_session,
                    bash_watch_available,
                )
            ),
            "task_id": task_id,
            "status": "running",
            "mode": if is_pty { "pty" } else { "pipes" },
        }),
    )
}

// Large worktrees and busy runners can take time to capture inputs. Bound the
// acknowledgement wait at one minute, charged from receipt against any shorter
// command timeout rather than appended to the caller's existing budget.
const REMOTE_INPUT_CAPTURE_WAIT: Duration = Duration::from_secs(60);
use crate::commands::bash_orchestrate::{with_capture_warning, REMOTE_INPUT_CAPTURE_WARNING};

/// The message of the `detached` error that a call the server completes
/// (a tool-provider v1 route) gets when AFT restarts while the call is held.
/// The runner shows the agent only that error's code and message, not its
/// structured detail, so the message itself must name the task, and for a
/// build-server task its job, or the caller has no ID to pass to
/// bash_watch, bash_status or bash_kill.
pub(crate) fn format_detached_call_message(
    task_id: &str,
    remote: Option<&crate::bash_background::registry::remote::RemoteProgress>,
    inputs_uncaptured: bool,
    worker_session: bool,
    bash_watch_available: bool,
) -> String {
    let remote = remote
        .map(|progress| {
            format!(
                " {}",
                crate::commands::bash_orchestrate::remote_job_sentence(Some(progress))
            )
        })
        .unwrap_or_default();
    let capture = if inputs_uncaptured {
        format!("\n{REMOTE_INPUT_CAPTURE_WARNING}")
    } else {
        String::new()
    };
    format!(
        "call detached; command still running in the background as {}\nDetached because AFT is restarting.{remote}{capture}",
        crate::commands::bash_orchestrate::format_background_handoff_tail(task_id, worker_session, bash_watch_available),
    )
}

/// Hands a still-running foreground command to the background because the
/// module is about to restart. Same promotion as a user-message detach, so the
/// task keeps running, is persisted, and delivers its completion later.
pub(crate) fn detach_bash_for_module_drain(
    ctx: &AppContext,
    task_id: &str,
    session_id: &str,
    request_id: &str,
    worker_session: bool,
    bash_watch_available: bool,
) -> Response {
    let response = match ctx.bash_background().promote_typed(task_id, session_id) {
        Ok(_) => {
            let snapshot = ctx
                .bash_background()
                .observed_status(task_id, session_id, 0);
            let output_path = snapshot
                .as_ref()
                .and_then(|task| task.output_path.as_deref());
            let stderr_path = snapshot
                .as_ref()
                .and_then(|task| task.stderr_path.as_deref());
            crate::slog_info!("bash drain detach persisted: task_id={task_id} output={output_path:?} stderr={stderr_path:?}");
            Response::success(
                request_id,
                json!({
                    "output": format!(
                        "{}{}\nOutput: {}",
                        crate::commands::bash_orchestrate::format_module_drain_detach_message(
                            task_id,
                            worker_session,
                            bash_watch_available,
                        ),
                        crate::commands::bash_orchestrate::kill_deadline_note(ctx.bash_background(), task_id, session_id, worker_session),
                        output_path.unwrap_or("unavailable")
                    ),
                    "task_id": task_id,
                    "status": "running",
                    "output_path": output_path,
                    "stderr_path": stderr_path,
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
    crate::commands::bash_orchestrate::with_runon_capture_state(
        ctx.bash_background(),
        task_id,
        session_id,
        response,
    )
}

async fn warn_if_runon_capture_missing(
    registry: crate::bash_background::BgTaskRegistry,
    task_id: String,
    session: String,
    response: Response,
) -> Response {
    let fallback = copy_response(&response);
    tokio::task::spawn_blocking(move || {
        crate::commands::bash_orchestrate::with_runon_capture_state(
            &registry, &task_id, &session, response,
        )
    })
    .await
    .unwrap_or(fallback)
}

pub fn copy_response(response: &Response) -> Response {
    Response {
        id: response.id.clone(),
        success: response.success,
        data: response.data.clone(),
        notices: response.notices.clone(),
    }
}

/// Chooses a launch reply from state observed after dispatch returns. An accepted
/// background task gets a fresh task-handle response instead of reusing an older
/// `starting` response; foreground calls keep their normal wait path.
pub fn settled_runon_launch_reply(
    registry: &crate::bash_background::BgTaskRegistry,
    task_id: &str,
    session: &str,
    response: &Response,
    background_runon: bool,
) -> Option<Response> {
    if registry.runon_inputs_captured(task_id, session) == Some(true) {
        if let Some(snapshot) = registry
            .observed_status(
                task_id,
                session,
                crate::bash_background::output::RUNNING_OUTPUT_PREVIEW_BYTES,
            )
            .filter(|snapshot| snapshot.remote_refusal.is_some())
        {
            let now = Instant::now();
            return match crate::commands::bash_orchestrate::decide_bash_step(
                snapshot,
                now,
                false,
                false,
                now,
                &response.id,
            ) {
                crate::commands::bash_orchestrate::BashStep::Done(reply) => Some(reply),
                _ => None,
            };
        }
        return background_runon.then(|| {
            accepted_runon_launch_reply(registry.remote_progress(task_id, session), response)
        });
    }
    // Without Accepted, a task that already ended (refused, failed, outcome
    // unknown, killed) reports that saved outcome; only a live task says
    // `starting`.
    Some(crate::commands::bash_orchestrate::runon_uncaptured_reply(
        registry, task_id, session, response,
    ))
}

pub fn accepted_runon_launch_reply(
    progress: Option<crate::bash_background::registry::remote::RemoteProgress>,
    response: &Response,
) -> Response {
    let mut reply = copy_response(response);
    let admission_note = reply.data["remote_admission_note"]
        .as_str()
        .map(str::to_owned);
    if let Some(data) = reply.data.as_object_mut() {
        data.remove("remote_admission_note");
        data.remove("remote_phase_note");
    }
    reply.data["status"] = json!("running");
    if let Some(progress) = progress {
        let phase = progress.phase.tag();
        reply.data["phase"] = json!(phase);
        reply.data["remote_phase"] = json!(phase);
        reply.data["remote_job_id"] = progress
            .job_id
            .map(|job_id| json!(job_id.to_string()))
            .unwrap_or(Value::Null);
    }
    let output_field =
        if reply.data.get("output").is_none() && reply.data.get("output_preview").is_some() {
            "output_preview"
        } else {
            "output"
        };
    if let Some(output) = reply.data[output_field].as_str() {
        let mut output = output.to_owned();
        for warning in [
            crate::commands::bash_orchestrate::REMOTE_INPUT_CAPTURE_WARNING,
            admission_note.as_deref().unwrap_or(""),
            REMOTE_ADMISSION_PENDING_NOTE,
        ] {
            if let Some(prefix) = output.strip_suffix(warning) {
                output = prefix.trim_end_matches('\n').to_owned();
            }
        }
        reply.data[output_field] = json!(output);
    }
    reply
}

/// A deadline cannot wait for the blocking pool or task/artifact locks. Remote
/// commits publish this small in-memory projection before releasing task state,
/// so a delayed read never turns a saved Accepted or refusal into `starting`.
pub fn cached_runon_launch_reply(
    registry: &crate::bash_background::BgTaskRegistry,
    task_id: &str,
    session: &str,
    response: &Response,
    background_runon: bool,
) -> Option<Response> {
    if let Some(launch) = registry.runon_launch_state(task_id, session) {
        if let Some(terminal) = launch.terminal {
            let now = Instant::now();
            if let crate::commands::bash_orchestrate::BashStep::Done(reply) =
                crate::commands::bash_orchestrate::decide_bash_step(
                    terminal,
                    now,
                    false,
                    false,
                    now,
                    &response.id,
                )
            {
                return Some(reply);
            }
        }
        if launch.accepted {
            return background_runon
                .then(|| accepted_runon_launch_reply(Some(launch.progress), response));
        }
        if let Some(note) = launch.admission_note {
            let mut reply = copy_response(response);
            reply.data["remote_admission_note"] = json!(note);
            return Some(with_capture_warning(&reply));
        }
    }
    Some(with_capture_warning(response))
}

/// The launch reply when a deadline or module drain ends the capture wait.
/// Read the published launch state without waiting for task locks or the
/// blocking pool: accepted foreground calls keep their normal wait path,
/// accepted background calls get a refreshed task handle, and saved refusals
/// remain errors.
async fn unsettled_runon_launch_reply(
    registry: crate::bash_background::BgTaskRegistry,
    task_id: String,
    session: String,
    response: &Response,
    background_runon: bool,
) -> Option<Response> {
    cached_runon_launch_reply(&registry, &task_id, &session, response, background_runon)
}

/// The least time one capture-state read gets, even when the capture deadline
/// has already passed before the read starts (a slow dispatch can use up the
/// whole budget). Without it the first read after a late start always lost the
/// race against an expired deadline and answered with the capture warning for
/// a job the runner had already accepted. A read still stuck after this long
/// is treated as unreadable.
const RUNON_CAPTURE_READ_GRACE: Duration = Duration::from_secs(1);

/// Added to the promotion reply of a foreground `runon` call whose window
/// closed before the runner accepted the job.
pub const REMOTE_ADMISSION_PENDING_NOTE: &str = "The remote job is queued for remote admission: the runner has not accepted it yet. It was not killed and keeps going, and its completion arrives on this task, so do not rerun the command.";

/// The reply for a runon task handed to the background before the runner has
/// accepted it. Foreground calls reach this at the end of their wait window;
/// explicit background calls reach it as soon as the task is registered and
/// keep background launch wording rather than claiming a foreground wait. Both
/// show the latest admission progress, or the admission-pending note if none
/// arrived. Every other reply passes through unchanged:
/// a finished or refused task, an accepted job, or a reply returned early because
/// AFT is restarting.
pub fn foreground_runon_reply(
    response: Response,
    window_end: Option<Instant>,
    background_runon: bool,
    cancel: &BashWaitCancel,
    timeout: Option<u64>,
    window_ms: u64,
    worker_session: bool,
    bash_watch_available: bool,
) -> Response {
    if (!background_runon && window_end.is_none())
        || (!background_runon && window_end.is_some_and(|window_end| Instant::now() < window_end))
        || cancel.drain.is_active()
        || !response.success
        || response.data["status"] != "starting"
    {
        return response;
    }
    let Some(task_id) = response.data["task_id"].as_str() else {
        return response;
    };
    let guidance = if background_runon {
        crate::commands::bash_orchestrate::format_background_launch(
            task_id,
            false,
            worker_session,
            bash_watch_available,
        )
    } else {
        crate::commands::bash_orchestrate::format_promotion_message(
            task_id,
            timeout,
            window_ms,
            worker_session,
            bash_watch_available,
        )
    };
    let admission_note = response.data["remote_admission_note"]
        .as_str()
        .unwrap_or(REMOTE_ADMISSION_PENDING_NOTE);
    let reply = Response::success(
        &response.id,
        json!({
            "output": format!("{guidance}\n{admission_note}"),
            "remote_admission_note": response.data["remote_admission_note"],
            "task_id": task_id,
            "status": "starting",
            "remote_phase": crate::bash_background::registry::remote::RemotePhase::Submitting.tag(),
            "remote_job_id": Value::Null,
        }),
    );
    with_capture_warning(&reply)
}

#[allow(clippy::too_many_arguments)]
pub async fn await_runon_launch_reply(
    registry: crate::bash_background::BgTaskRegistry,
    session: &str,
    response: &Response,
    deadline: Option<Instant>,
    cancel: &BashWaitCancel,
    claim: &drain::BashCallClaim,
    server_completion: bool,
    reply_deadline: Option<Instant>,
    background_runon: bool,
    reply_budget: crate::blocking_wait::ReplyBudget,
) -> Option<Response> {
    let deadline = deadline?;
    let task_id = response.data.get("task_id")?.as_str()?.to_owned();
    let capture = async {
        if background_runon {
            return cached_runon_launch_reply(&registry, &task_id, session, response, true);
        }
        loop {
            let observed_registry = registry.clone();
            let observed_task = task_id.clone();
            let observed_session = session.to_owned();
            let launch = copy_response(response);
            // Task-state and artifact access can block on disk or mutexes. Keep it
            // off the frame runtime and release every lock before polling again.
            // Wait for the worker to settle before reading a terminal state, so a
            // refusal is rendered from what the worker finished recording.
            let observation = tokio::task::spawn_blocking(move || {
                (observed_registry.runon_launch_pending(&observed_task, &observed_session)
                    != Some(true))
                .then(|| {
                    settled_runon_launch_reply(
                        &observed_registry,
                        &observed_task,
                        &observed_session,
                        &launch,
                        background_runon,
                    )
                })
            });
            let read_deadline = if background_runon {
                reply_budget.now() + Duration::from_millis(100)
            } else {
                deadline.max(reply_budget.now() + RUNON_CAPTURE_READ_GRACE)
            };
            match reply_budget.timeout_at(read_deadline, observation).await {
                Ok(Ok(Some(reply))) => return reply,
                Ok(Ok(None)) if background_runon => {
                    return Some(with_capture_warning(response));
                }
                Ok(Ok(None)) if reply_budget.now() < deadline => {
                    // tool-provider CONTRACT.md §4.4: a completed pending-state
                    // read proves the local supervisor of the remote job is live.
                    if let Some(progress) = &cancel.keepalive {
                        progress.report();
                    }
                    reply_budget
                        .sleep_until((reply_budget.now() + Duration::from_millis(20)).min(deadline))
                        .await;
                }
                // The state read itself overran the deadline and its grace;
                // reading it again could block the reply just as long.
                Err(_) => {
                    return cached_runon_launch_reply(
                        &registry,
                        &task_id,
                        session,
                        response,
                        background_runon,
                    )
                }
                _ => {
                    return unsettled_runon_launch_reply(
                        registry.clone(),
                        task_id.clone(),
                        session.to_owned(),
                        response,
                        background_runon,
                    )
                    .await;
                }
            }
        }
    };
    tokio::select! {
        biased;
        _ = claim.module_loop_claimed() => None,
        _ = cancel.cancelled() => None,
        _ = async { reply_budget.sleep_until(reply_deadline.unwrap()).await }, if reply_deadline.is_some() => cached_runon_launch_reply(&registry, &task_id, session, response, background_runon),
        _ = async {
            while !cancel.drain.is_active() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }, if !server_completion => unsettled_runon_launch_reply(
            registry.clone(),
            task_id.clone(),
            session.to_owned(),
            response,
            background_runon,
        )
        .await,
        reply = capture => reply,
    }
}

fn finish_bash_spawn_immediate(
    response: Response,
    ctx: &AppContext,
    session_id: &str,
    format_context: &crate::subc_format::FormatContext,
    text_tx: &mut Option<oneshot::Sender<String>>,
    control_tx: &mut Option<oneshot::Sender<BashSpawnControl>>,
    allow_bg_completions: bool,
    repeat: &mut Option<crate::run_tool_call::RepeatObservation>,
) -> Response {
    let result = finalized_bash_result(
        response,
        ctx,
        session_id,
        format_context,
        allow_bg_completions,
        repeat.take(),
    );
    let ToolCallResult { text, response } = result;
    if let Some(tx) = text_tx.take() {
        let _ = tx.send(text);
    }
    if let Some(tx) = control_tx.take() {
        let _ = tx.send(BashSpawnControl::Immediate);
    }
    response
}

fn finish_bash_poll_done(
    response: Response,
    ctx: &AppContext,
    session_id: &str,
    format_context: &crate::subc_format::FormatContext,
    text_tx: &mut Option<oneshot::Sender<String>>,
    control_tx: &mut Option<oneshot::Sender<BashPollControl>>,
    terminal: bool,
) -> Response {
    let result = finalized_bash_result(response, ctx, session_id, format_context, terminal, None);
    let ToolCallResult { text, response } = result;
    if let Some(tx) = text_tx.take() {
        let _ = tx.send(text);
    }
    if let Some(tx) = control_tx.take() {
        let control = if terminal {
            BashPollControl::Done
        } else {
            BashPollControl::HandedOff
        };
        let _ = tx.send(control);
    }
    response
}

/// Preserve the unavailable refusal for worker programs and run routes that
/// cannot receive held replies. Capable agent programs use Cingulate instead.
pub fn refuse_run_permission_ask(response: Response, unavailable: bool) -> Response {
    if !unavailable
        || response.success
        || response.data.get("code").and_then(Value::as_str)
            != Some(crate::protocol::ERROR_PERMISSION_REQUIRED)
    {
        return response;
    }
    Response::error_with_data(
        &response.id,
        crate::access_policy::PERMISSION_ASK_UNAVAILABLE,
        "this shell command needs permission, and a codemode program can't ask for it",
        json!({
            "permission": "bash",
            "resource": response.data.get("asks").cloned().unwrap_or(Value::Null),
        }),
    )
}

#[allow(clippy::too_many_arguments)]
pub fn submit_deferred_bash(
    handles_progress: bool,
    executor: &Arc<Executor>,
    completion_tx: &mpsc::Sender<BashDeferredCompletion>,
    poll_touch_tx: &mpsc::Sender<ProjectRootId>,
    metrics: &Arc<DispatchPathMetrics>,
    dispatch: DispatchFn,
    root: ProjectRootId,
    project_root: PathBuf,
    session_id: String,
    request_id: String,
    route: RouteChannel,
    corr: u64,
    flags: Flags,
    ver: u8,
    arguments: Value,
    mut format_context: crate::subc_format::FormatContext,
    cancel: BashWaitCancel,
    bind_trust: BindTrust,
    spawn_principal: crate::sandbox_spawn::AuthenticatedPrincipal,
    edit_slot_survives: Option<bool>,
    call_key: Option<String>,
    // The v1 `bash` schema pin the call carried, if any. It is installed
    // around the dispatch (see `with_schema_pin`) so the spawned task
    // records it; a pinless call leaves no view record.
    schema_pin: Option<String>,
    permissions_granted: Option<Vec<String>>,
    repeat: Option<crate::run_tool_call::RepeatObservation>,
    worker_session: bool,
    worker_preset: bool,
    worker_jail: bool,
    server_completion: bool,
    remote_source: super::remote_policy::RemoteSource,
    reply_budget: impl Into<crate::blocking_wait::ReplyBudget>,
) {
    let reply_budget = reply_budget.into();
    metrics.set_bash_unanswered_deadline(route, corr, reply_budget.deadline);
    let escape = super::consent::sandbox_escape::argument(&arguments).is_some();
    let program =
        super::secret_consent::current_identity().filter(|identity| {
            (escape
                && super::consent::sandbox_escape::preflight_response(
                    executor,
                    identity,
                    &request_id,
                    &arguments,
                )
                .is_none())
                || (identity.run_owner.as_ref().is_some_and(|owner| {
                    matches!(owner.kind, super::codemode::RunKind::Agent { .. })
                }) && matches!(
                    super::access_grants::ask_route(identity),
                    crate::access_policy::AskRoute::Consent { .. }
                ))
        });
    if let Some(identity) = program.filter(|_| permissions_granted.is_none()) {
        program_approval::submit(
            identity,
            handles_progress,
            executor,
            completion_tx,
            poll_touch_tx,
            metrics,
            dispatch,
            root,
            project_root,
            session_id,
            request_id,
            route,
            corr,
            flags,
            ver,
            arguments,
            format_context,
            cancel,
            bind_trust,
            spawn_principal,
            edit_slot_survives,
            call_key,
            schema_pin,
            repeat,
            worker_session,
            worker_preset,
            worker_jail,
            server_completion,
            remote_source,
            reply_budget,
        );
        return;
    }
    let received_at = reply_budget.received_at;
    // Granted permissions resume a call after a prompt, which may outlast the
    // startup allowance. Start admission now, but keep the caller's reply clock.
    let startup_started_at = if permissions_granted.is_some() {
        reply_budget.now()
    } else {
        received_at
    };
    #[cfg(any(test, feature = "test-hooks"))]
    let timing_for_test = BASH_TIMING_FOR_TEST.with(|slot| slot.borrow().clone());
    #[cfg(any(test, feature = "test-hooks"))]
    let spawn_timing_for_test = timing_for_test.clone();
    let run_scope = cancel.run_scope.clone();
    let scope_stamp = cancel.scope.clone();
    let speech_seed = cancel.speech_seed.clone();
    let secret_identity = super::secret_consent::current_identity();
    let program_held = secret_identity.as_ref().is_some_and(running_hold_route);
    let task_identity = secret_identity
        .as_ref()
        .and_then(|identity| identity.run_owner.as_ref())
        .and_then(|owner| owner.task_identity.clone())
        .or_else(|| crate::bash_background::TaskIdentity::from_principal(&spawn_principal));
    let program_call = secret_identity
        .as_ref()
        .is_some_and(|identity| identity.run_owner.is_some());
    // The scope of the route a codemode call acts for: the head agent's for an
    // agent run, the worker's own for a worker run. A background command the
    // program starts is recorded under it (see `task_scope` below).
    let program_owner_scope = secret_identity
        .as_ref()
        .and_then(|identity| identity.run_owner.as_ref())
        .and_then(|owner| owner.owner_route.scope.clone());
    let program_approval = program_call
        && permissions_granted
            .as_ref()
            .is_some_and(|permissions| !permissions.is_empty());
    let secret_scopes = secret_identity
        .as_ref()
        .map(super::secret_consent::call_scopes);
    let run_scoped = run_scope.is_some();
    // Local startup must answer early enough for its reply to be queued and
    // relayed before the client's deadline. OpenCode and Pi extend their reply
    // deadlines for runon calls to allow input capture after task registration.
    let grant_scope = crate::access_policy::current_scope();
    let grant_denial = crate::access_policy::scope_grants_denial();
    let ask_route = crate::access_policy::current_ask_route();
    let ask_unavailable =
        run_scoped && matches!(ask_route, crate::access_policy::AskRoute::Unavailable);
    // The attested scope decides confinement independently of consent routing:
    // heads and workers both ask, but only worker shells require the jail.
    let spawn_ctx = match executor.try_actor_context(&root) {
        Some(Some(ctx)) => ctx,
        state => {
            let code = if state.is_none() {
                "executor_busy"
            } else {
                "actor_not_registered"
            };
            let response = Response::error(
                &request_id,
                code,
                "bash refused before startup: executor admission state is unavailable",
            );
            let result = bash_result_from_response(response, &format_context);
            let completion_tx = completion_tx.clone();
            let metrics = metrics.clone();
            tokio::spawn(async move {
                send_bash_deferred_completion(
                    &completion_tx,
                    &metrics,
                    route,
                    corr,
                    flags,
                    ver,
                    root,
                    request_id,
                    Some(result),
                    false,
                )
                .await;
            });
            return;
        }
    };
    // Reuse the admitted context so a hint cannot wait on the scheduler lock
    // and prevent a busy executor from returning its refusal promptly.
    let disabled = secret_identity
        .as_ref()
        .map(|identity| identity.disabled_tools.as_slice())
        .unwrap_or_default();
    let search_registered = server_completion || spawn_ctx.config().aft_search_registered;
    format_context.bash_code_search_hint = arguments
        .get("command")
        .and_then(Value::as_str)
        .filter(|_| {
            arguments.get("background").and_then(Value::as_bool) != Some(true)
                && arguments.get("pty").and_then(Value::as_bool) != Some(true)
        })
        .map(|command| {
            crate::subc_format::BashCodeSearchHint::new(
                command.into(),
                arguments
                    .get("workdir")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                (search_registered && crate::tool_gate::catalog_keeps("search", disabled)).then(
                    || {
                        if worker_preset {
                            "search"
                        } else {
                            "aft_search"
                        }
                        .into()
                    },
                ),
                crate::tool_gate::catalog_keeps("grep", disabled).then(|| "grep".into()),
                format_context
                    .host_tool_names
                    .as_ref()
                    .map_or("bash", |names| names.shell())
                    .into(),
                format_context.runner_notice.clone(),
            )
        });
    let server_completion = server_completion || run_scoped;
    if matches!(ask_route, crate::access_policy::AskRoute::Plugin { .. }) {
        spawn_ctx.mark_standalone_plugin_host();
    }
    // Capture unavailable grants on the executor, where database reads belong,
    // and annotate only the reply being delivered, not each foreground poll.
    let notice_snapshot = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let snapshot_for_reply = notice_snapshot.clone();
    let notice_state = spawn_ctx.launch_grant_state.clone();
    let notice_key = match &ask_route {
        crate::access_policy::AskRoute::Consent { launch, .. } => launch.clone(),
        _ => None,
    };
    let annotated_completion_tx = notice_key.map(|key| {
        let (tx, mut annotated_completion_rx) = mpsc::channel::<BashDeferredCompletion>(1);
        let completion_forward = completion_tx.clone();
        let completion_metrics = metrics.clone();
        tokio::spawn(async move {
            while let Some(mut done) = annotated_completion_rx.recv().await {
                decrement_counted_channel(&completion_metrics.bash_deferred_queued);
                if let Some(result) = done.result.as_mut() {
                    let notices = notice_state.notices(&key, &snapshot_for_reply.lock());
                    crate::context::launch_grants::annotate_shell_reply(
                        &mut result.text,
                        &mut result.response,
                        &notices,
                    );
                }
                let _ = send_counted_channel(
                    &completion_forward,
                    &completion_metrics.bash_deferred_queued,
                    done,
                )
                .await;
            }
        });
        tx
    });
    let completion_tx = annotated_completion_tx.as_ref().unwrap_or(completion_tx);
    let raw_args = arguments
        .get("params")
        .filter(|params| params.is_object())
        .unwrap_or(&arguments);
    let awaited = super::awaited_work::Candidate::for_call(
        program_owner_scope.as_ref().or(scope_stamp.as_ref()),
        &session_id,
        raw_args,
    );
    let blocking_intent = ["wait", "block_to_completion"].iter().any(|key| {
        raw_args
            .get(*key)
            .and_then(crate::subc_translate::model_boolean)
            == Some(true)
    });
    // A PTY launch always hands back its task id so the caller can drive the
    // interactive command with bash_write/bash_status.
    // Other server-owned calls own their command until it ends, except a
    // `background` launch by a top-level (head) agent on a runner that hosts
    // heads, where completion reaches the session later as a notice. Handed-back
    // tasks are ordinary background tasks: a cancel or route close before
    // the reply hands them off instead of killing them, and a slow startup
    // hands back the task id.
    let hands_back_launch = server_completion
        && (raw_args
            .get("pty")
            .and_then(crate::subc_translate::model_boolean)
            == Some(true)
            || (!run_scoped
                && !worker_session
                && !worker_preset
                && !worker_jail
                && secret_identity.as_ref().is_some_and(|identity| {
                    identity.session == session_id && runner_head_route(identity)
                })
                && raw_args
                    .get("background")
                    .and_then(crate::subc_translate::model_boolean)
                    == Some(true)));
    let owns_command = server_completion && !hands_back_launch;
    let capture_wait_mode = raw_args
        .get("wait")
        .and_then(crate::subc_translate::model_boolean)
        == Some(true)
        && !server_completion;
    let worker_wait_max_ms = crate::commands::bash_orchestrate::worker_wait_max_ms(&spawn_ctx);
    let blocking_cap_ms = crate::commands::bash_orchestrate::blocking_wait_cap_ms(
        blocking_intent,
        worker_wait_max_ms,
    )
    .map(|cap| {
        cap.min(
            reply_budget
                .deadline
                .saturating_duration_since(received_at)
                .as_millis() as u64,
        )
    });
    let capture_deadline = raw_args
        .get("runon")
        .filter(|value| !value.is_null())
        .map(|_| {
            received_at
                + raw_args
                    .get("timeout")
                    .and_then(Value::as_u64)
                    .map(Duration::from_millis)
                    .unwrap_or(REMOTE_INPUT_CAPTURE_WAIT)
                    .min(REMOTE_INPUT_CAPTURE_WAIT)
                    .min(
                        blocking_cap_ms
                            .map(Duration::from_millis)
                            .unwrap_or(REMOTE_INPUT_CAPTURE_WAIT),
                    )
        });
    #[cfg(any(test, feature = "test-hooks"))]
    let capture_deadline = capture_deadline.map(|deadline| {
        timing_for_test
            .as_ref()
            .and_then(|timing| timing.capture_wait)
            .map_or(deadline, |wait| received_at + wait)
    });
    let capture_deadline = capture_deadline.map(|deadline| reply_budget.cap(deadline));
    // The short foreground window belongs only to nonblocking calls. A blocking
    // call keeps the existing 15 s startup admission budget, then waits for a
    // committed command until its blocking cap, even if startup bookkeeping is slow.
    let startup_window = if server_completion {
        20_000
    } else if blocking_intent {
        15_000.min(blocking_cap_ms.expect("blocking wait cap"))
    } else {
        crate::commands::bash_orchestrate::resolve_foreground_wait_window_ms(
            spawn_ctx.config().foreground_wait_window_ms,
        )
    }
    .min(20_000);
    // A nonblocking foreground `runon` call answers within the same foreground
    // window as a local command, counted from when the call arrived, never
    // from when the runner accepts the job. The runner can take far longer than
    // the window to accept a job when it is busy, and the host plugins give an
    // ordinary foreground call only the window plus a short margin before they
    // give up. A caller that gives up gets no task id, cannot tell whether the
    // job ran, and may run it a second time. So the wait for the runner's
    // acceptance ends at the window, and a job still unaccepted by then is
    // handed to the background with its task id (`foreground_runon_reply`).
    let background_runon = capture_deadline.is_some()
        && raw_args
            .get("background")
            .and_then(crate::subc_translate::model_boolean)
            == Some(true);
    let foreground_runon = capture_deadline.is_some()
        && !blocking_intent
        && !server_completion
        && !["background", "pty"].iter().any(|key| {
            raw_args
                .get(*key)
                .and_then(crate::subc_translate::model_boolean)
                == Some(true)
        });
    let foreground_runon_deadline = foreground_runon
        .then(|| reply_budget.cap(received_at + Duration::from_millis(startup_window)));
    let capture_deadline = capture_deadline
        .map(|deadline| foreground_runon_deadline.map_or(deadline, |window| deadline.min(window)));
    // The capture wait's state reads get a short grace past the window (see
    // `RUNON_CAPTURE_READ_GRACE`); a read still blocked then must not hold a
    // foreground reply any longer.
    let capture_reply_deadline = foreground_runon_deadline
        .map_or(reply_budget.deadline, |window| {
            reply_budget.cap(window + RUNON_CAPTURE_READ_GRACE)
        });
    let foreground_runon_timeout = raw_args.get("timeout").and_then(Value::as_u64);
    let startup_deadline =
        reply_budget.cap(startup_started_at + Duration::from_millis(startup_window));
    let receipt = Arc::new(
        crate::bash_background::SpawnReceipt::new_with_start_time(
            startup_deadline,
            startup_started_at,
        )
        .with_reply_clock(reply_budget),
    );
    let changed_files_budget = (spawn_ctx.config().bash.changed_files
        != crate::config::BashChangedFiles::Off
        && (server_completion
            || !["background", "pty"].iter().any(|key| {
                raw_args
                    .get(*key)
                    .and_then(crate::subc_translate::model_boolean)
                    == Some(true)
            })))
    .then(|| crate::bash_changed_files::BudgetGuard::new(reply_budget.deadline));
    if let Some(budget) = &changed_files_budget {
        receipt.bind_changed_files_deadline(budget.shared());
    }
    // Bind before dispatch so even a command that exits inside spawn sees the
    // caller's deadline. Clear on the reply channel, including startup handoffs
    // whose executor job can still be finishing after the caller has its task id.
    let changed_files_completion_tx = changed_files_budget.map(|budget| {
        let (tx, mut rx) = mpsc::channel::<BashDeferredCompletion>(1);
        let forward = completion_tx.clone();
        let budget_metrics = metrics.clone();
        tokio::spawn(async move {
            while let Some(done) = rx.recv().await {
                decrement_counted_channel(&budget_metrics.bash_deferred_queued);
                budget.clear();
                let _ = send_counted_channel(&forward, &budget_metrics.bash_deferred_queued, done)
                    .await;
            }
        });
        tx
    });
    let completion_tx = changed_files_completion_tx
        .as_ref()
        .unwrap_or(completion_tx);
    let receipt_for_spawn = Arc::clone(&receipt);
    let admitted = Arc::new(AtomicBool::new(false));
    let admitted_for_spawn = Arc::clone(&admitted);
    let claim = metrics.held_bash_calls.insert(route, corr);
    // Approval resumes a program whose held first reply already ended the
    // original REQUEST (tool-provider CONTRACT.md §4.4).
    if let Some(progress) = cancel.keepalive.as_ref().filter(|_| !program_approval) {
        metrics
            .held_bash_calls
            .record_keepalive(route, corr, progress);
    }
    if handles_progress {
        metrics
            .held_bash_calls
            .record_progress(route, corr, &spawn_ctx, &request_id);
    }
    let (spawn_control_tx, spawn_control_rx) = oneshot::channel::<BashSpawnControl>();
    let (spawn_text_tx, spawn_text_rx) = oneshot::channel::<String>();
    let root_for_spawn = root.clone();
    let request_id_for_spawn = request_id.clone();
    let session_for_spawn = session_id.clone();
    let project_root_for_spawn = project_root.clone();
    // A runner head's rewritten `cat`/`head`/`tail` mints hashline tags like
    // its `read`, so it installs the binding its catalog's recorded edit mode
    // calls for (see `run_tool_call::resolve_head_edit_mode`). A worker's
    // bash call never reads a head catalog's mode.
    let head_catalog_key = super::secret_consent::current_identity()
        .filter(|identity| !worker_session && identity.session == session_id)
        .and_then(|identity| super::tool_provider::head_catalog_key(&identity));
    let format_context_for_spawn = format_context.clone();
    // A call that returns its result ends in exactly one of three places: the
    // spawn job answers it at once (a rewritten command, an error, or a
    // background launch), a poll job answers it when the foreground wait
    // finishes, or the promote job answers it when the wait window closes. Each
    // gets its own copy; only the one that answers observes the call. A held
    // call the module loop answers instead (drain or cancel) carries no result
    // and is not observed.
    let mut repeat_for_spawn = repeat.clone();
    let ledger_carrier = cancel
        .ledger_carrier
        .clone()
        .unwrap_or_else(|| super::tool_provider::ledger_carrier(&spawn_principal));
    let ledger_key =
        call_key
            .as_ref()
            .filter(|_| server_completion)
            .map(|key| crate::db::call_ledger::Key {
                carrier: ledger_carrier.clone(),
                call_key: key.clone(),
            });
    // A task records the same requester as its call's ledger row.
    let task_requester = cancel.ledger_carrier.clone();
    let submit_executor = executor.clone();
    let spawn_cancel = JobCancellation::new();
    if let Some(session) = super::stop_session::key_for_principal(&spawn_principal) {
        metrics.held_bash_calls.record_startup(
            route,
            corr,
            drain::BashStartup {
                session,
                root: root.clone(),
                receipt: receipt.clone(),
                cancel: spawn_cancel.clone(),
            },
        );
    }
    let submit_cancel = spawn_cancel.clone();
    let submit_request_id = request_id.clone();
    let awaited_for_spawn = awaited.clone();
    let identity_for_reply = task_identity.clone();
    let step_metrics =
        super::step_order::shell_starts_in_background(raw_args).then(|| Arc::clone(metrics));
    // Even submission can wait for a scheduler lock. The reply timer below
    // lives on the frame runtime; submission and every spawn syscall do not.
    let spawn_submission = tokio::task::spawn_blocking(move || {
        submit_executor.submit_tool_call_with_cancellation_async(
            root_for_spawn,
            Lane::Mutating,
            submit_request_id,
            "bash",
            Box::new(move |ctx| {
                let _task_identity = crate::bash_background::task_identity_scope(
                    task_identity,
                );
                let _progress = crate::context::progress_origin_guard(
                    &request_id_for_spawn, route.channel, route.epoch, corr,
                );
                log_ctx::with_session(Some(session_for_spawn.clone()), || {
                    admitted_for_spawn.store(true, Ordering::Relaxed);
                    receipt_for_spawn.enter_startup_step(
                        crate::bash_background::BashStartupStep::Setup,
                    );
                    if receipt_for_spawn.refused() {
                        return Response::error(
                            &request_id_for_spawn,
                            "bash_start_deadline",
                            "bash startup deadline expired while queued for executor admission",
                        );
                    }
                    let mut spawn_text_tx = Some(spawn_text_tx);
                    let mut spawn_control_tx = Some(spawn_control_tx);

                    if matches!(bind_trust, BindTrust::Untrusted) && permissions_granted.is_none() {
                        let response = bash_denied_untrusted_response(request_id_for_spawn.clone());
                        return finish_bash_spawn_immediate(
                            response,
                            ctx,
                            &session_for_spawn,
                            &format_context_for_spawn,
                            &mut spawn_text_tx,
                            &mut spawn_control_tx,
                            false,
                            &mut repeat_for_spawn,
                        );
                    }

                    // Native bash skips the normal tool-call registration flow, so update the
                    // registration before rewriting. Rewritten reads then match ordinary reads.
                    if edit_slot_survives.is_some() {
                        crate::run_tool_call::ensure_hashline_registration(
                            ctx,
                            &project_root_for_spawn,
                            &session_for_spawn,
                            edit_slot_survives,
                            false,
                        );
                    }
                    if let Some(key) = &head_catalog_key {
                        crate::run_tool_call::resolve_head_edit_mode(
                            ctx,
                            &project_root_for_spawn,
                            &session_for_spawn,
                            key,
                        );
                    }

                    let mut translated = match crate::subc_translate::subc_translate_owned(
                        "bash",
                        arguments,
                        &project_root_for_spawn,
                    ) {
                        Ok(translated) => translated,
                        Err(error) => {
                            let response = Response::error(
                                request_id_for_spawn.clone(),
                                error.code,
                                error.message,
                            );
                            return finish_bash_spawn_immediate(
                                response,
                                ctx,
                                &session_for_spawn,
                                &format_context_for_spawn,
                                &mut spawn_text_tx,
                                &mut spawn_control_tx,
                                true,
                                &mut repeat_for_spawn,
                            );
                        }
                    };
                    if let Some(grants) = permissions_granted {
                        // Re-entering a trusted program's preflight does not
                        // enable the Bash permission scanner when the same
                        // command issued directly would not use that scanner.
                        if !program_call || matches!(bind_trust, BindTrust::Untrusted) {
                            translated.args.insert("permissions_requested".to_string(), Value::Bool(true));
                        }
                        translated.args.insert(
                            "permissions_granted".to_string(),
                            Value::Array(grants.into_iter().map(Value::String).collect()),
                        );
                    }
                    // `worker_session` comes from the plugin-set field of the subc
                    // call body, never from the agent's arguments: an agent must not be able to claim it is a
                    // worker to lift the default hard kill on its command.
                    translated
                        .args
                        .remove(crate::protocol::WORKER_SESSION_FIELD);
                    if worker_session {
                        translated.args.insert(
                            crate::protocol::WORKER_SESSION_FIELD.to_string(),
                            Value::Bool(true),
                        );
                    }
                    // Likewise the caller's tool names, taken from the call body
                    // (kept on the call's format context), never from the arguments.
                    translated
                        .args
                        .remove(crate::host_tool_names::HOST_TOOL_NAMES_FIELD);
                    if let Some(names) = &format_context_for_spawn.host_tool_names {
                        translated.args.insert(
                            crate::host_tool_names::HOST_TOOL_NAMES_FIELD.to_string(),
                            serde_json::json!(names),
                        );
                    }
                    if let Some(scope) = &run_scope {
                        if let Err(error) = scope.cached_budget().and_then(|budget| budget.constrain_bash(&mut translated.args)) {
                            return finish_bash_spawn_immediate(
                                Response::error(&request_id_for_spawn, &error.code, error.message),
                                ctx, &session_for_spawn, &format_context_for_spawn,
                                &mut spawn_text_tx, &mut spawn_control_tx, true, &mut repeat_for_spawn,
                            );
                        }
                    }
                    let settings = bash_settings_from_translated(&translated.args);
                    // The scope a command is recorded under decides which scope's
                    // confirmed end stops it. A codemode program usually returns
                    // right after starting a background command, and its run
                    // scope ends with it, so a background command belongs to the
                    // agent the program ran for: the owner route's scope, whose
                    // own end still stops it. A foreground command stays under
                    // the run, which is waiting for it.
                    let task_scope = match &program_owner_scope {
                        Some(owner_scope) if settings.background => Some(owner_scope.clone()),
                        _ => scope_stamp.clone(),
                    };
                    let runon_requested = translated.args.contains_key("runon");
                    let raw_req = RawRequest { id: request_id_for_spawn.clone(),
                    command: "bash".to_string(),
                    lsp_hints: None,
                    session_id: Some(session_for_spawn.clone()),
                    params: Value::Object(translated.args), };
                    if program_call {
                        if let Err(response) = super::tool_provider::check_program_scope(ctx, &request_id_for_spawn, secret_identity.as_ref().expect("program call has an authenticated identity")) {
                            return finish_bash_spawn_immediate(response, ctx, &session_for_spawn,
                                &format_context_for_spawn, &mut spawn_text_tx, &mut spawn_control_tx, true, &mut repeat_for_spawn);
                        }
                    }
                    if program_approval {
                        if let Some(key) = &ledger_key {
                            if let Err(response) = super::tool_provider::begin_approved_call(ctx, key, &request_id_for_spawn, secret_identity.as_ref().expect("program approval has an authenticated identity")) {
                                return finish_bash_spawn_immediate(response, ctx, &session_for_spawn,
                                    &format_context_for_spawn, &mut spawn_text_tx, &mut spawn_control_tx, true, &mut repeat_for_spawn);
                            }
                        }
                    }
                    let _display = super::rich_ui::display::enter(ledger_key.as_ref());
                    let (response, storage_dir) =
                        crate::sandbox_spawn::with_authenticated_principal(spawn_principal, || {
                            let _awaited = awaited_for_spawn.as_ref().map(|item| item.prepare(ctx.bash_background()));
                            // Declared first so its test-only drop check runs after
                            // both guards restore this exact executor thread.
                            #[cfg(any(test, feature = "test-hooks"))]
                            let _secret_restored = super::secret_consent::SecretContextRestoreCheck::new();
                            let _secret_identity = super::secret_consent::SecretIdentityGuard::install_optional(secret_identity);
                            let _secret_scopes = super::secret_consent::SecretScopeGuard::install(secret_scopes);
                            let _grant_scope = crate::access_policy::scope_guard(grant_scope);
                            let _grants = crate::access_policy::scope_grants_guard(grant_denial);
                            let _ask_route = crate::access_policy::ask_route_guard(Some(ask_route));
                            crate::sandbox_spawn::with_worker_jail(worker_jail, || {
                            crate::bash_background::with_call_key(call_key, || {
                                crate::bash_background::registry::with_ledger_spawn(
                                    ledger_key.clone(),
                                    || {
                                        (
                                            crate::bash_background::with_spawn_receipt(
                                                Arc::clone(&receipt_for_spawn),
                                                || {
                                                    crate::bash_background::with_worker_preset(
                                                        worker_preset,
                                                        || crate::bash_background::with_remote_policy(
                                                            super::remote_policy::lookup(
                                                                ctx,
                                                                &remote_source,
                                                            ),
                                                         || {
                                                              crate::bash_background::registry::with_scope_spawn(task_scope.clone(), || super::speech_startup::with_launch(speech_seed.clone(),&ctx.storage_dir(),Some(startup_deadline),|| {
                                                                  let run_dispatch = || {
                                                                      crate::bash_rewrite::with_rewrites_off(run_scoped, || {
                                                                           crate::bash_background::with_call_requester(task_requester, || {
                                                                               match ctx.unrestored_launch_grants(&raw_req.id) {
                                                                                   Ok(grants) => { *notice_snapshot.lock() = grants; dispatch(raw_req, ctx) }
                                                                                   Err(response) => response,
                                                                               }
                                                                           })
                                                                      })
                                                                  };
                                                                  #[cfg(not(any(test, feature = "test-hooks")))]
                                                                  let response = crate::bash_background::with_schema_pin(schema_pin, run_dispatch);
                                                                  #[cfg(any(test, feature = "test-hooks"))]
                                                                  let response = with_bash_timing_for_test(spawn_timing_for_test.clone(), || crate::bash_background::with_schema_pin(schema_pin, run_dispatch));
                                                                   let response = refuse_run_permission_ask(response, ask_unavailable);
                                                                   if runon_requested {
                                                                       log_runon_refusal(route, &session_for_spawn, &response);
                                                                   }
                                                                  // Registration and revocation can race across actors.
                                                                  // Recheck after dispatch so neither ordering loses the task.
                                                                  if let Some(scope) = &task_scope {
                                                                      ctx.bash_background().kill_scope_if_revoked(scope);
                                                                  }
                                                                  response
                                                              }))
                                                         },
                                                        ),
                                                    )
                                                },
                                            ),
                                            crate::bash_background::task_storage_dir(ctx),
                                        )
                                    },
                                )
                            })
                            })
                        });
                     if response.success && response.data["task_id"].is_string() {
                         if let Some(metrics) = &step_metrics {
                             metrics.step_order.shell_started(route, corr);
                         }
                     }
                     if let (Some(key), Some(db)) = (&ledger_key, ctx.db()) {
                        if let Ok(conn) = db.lock() {
                            if let Err(error) =
                                crate::db::call_ledger::note_native_outcome(&conn, key, &response)
                            {
                                log::warn!("call ledger shell outcome recording failed: {error}");
                            }
                        }
                    }
                    if !response.success {
                        return finish_bash_spawn_immediate(
                            response,
                            ctx,
                            &session_for_spawn,
                            &format_context_for_spawn,
                            &mut spawn_text_tx,
                            &mut spawn_control_tx,
                            true,
                            &mut repeat_for_spawn,
                        );
                    }

                    let Some(task_id) = response
                        .data
                        .get("task_id")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                    else {
                        return finish_bash_spawn_immediate(
                            response,
                            ctx,
                            &session_for_spawn,
                            &format_context_for_spawn,
                            &mut spawn_text_tx,
                            &mut spawn_control_tx,
                            true,
                            &mut repeat_for_spawn,
                        );
                    };
                    let mode = response
                        .data
                        .get("mode")
                        .and_then(Value::as_str)
                        .unwrap_or("pipes");
                    let is_pty = mode == "pty" || settings.pty;
                    // A codemode program's background launch answers at once like
                    // a classic one; its task belongs to the program's owner
                    // (see `task_scope`), not to the run.
                    let launch_answers_now = !server_completion
                        || (run_scoped && settings.background)
                        || hands_back_launch;
                    if launch_answers_now && (is_pty || settings.background) {
                        // A terminal spawn reply still has no display text;
                        // format the launch guidance before answering the host.
                        let mut launch_response = bash_background_launch_response(
                            &request_id_for_spawn,
                            &task_id,
                            is_pty,
                            worker_session,
                            format_context_for_spawn
                                .bash_watch_available
                                .unwrap_or(worker_session),
                            &crate::commands::bash_orchestrate::kill_deadline_note(
                                ctx.bash_background(),
                                &task_id,
                                &session_for_spawn,
                                worker_session,
                            ),
                        );
                        launch_response.data["status"] = response.data["status"].clone();
                        return finish_bash_spawn_immediate(
                            launch_response,
                            ctx,
                            &session_for_spawn,
                            &format_context_for_spawn,
                            &mut spawn_text_tx,
                            &mut spawn_control_tx,
                            true,
                            &mut repeat_for_spawn,
                        );
                    }

                    // The blocking wait cap limits every caller's reply wait,
                    // regardless of the route's cancellation policy. Reaching
                    // that cap hands back a task id without killing the command;
                    // the command's own timeout still governs its lifetime.
                    let worker_cap_ms = if run_scoped { None } else { blocking_cap_ms };
                    let wait_window_ms = worker_cap_ms.unwrap_or_else(|| {
                        crate::commands::bash_orchestrate::select_foreground_wait_window_ms(
                            ctx.config().foreground_wait_window_ms,
                            settings.timeout,
                            settings.wait,
                        )
                    });
                    let wait_window_ms =
                        if settings.wait || settings.block_to_completion || server_completion {
                            wait_window_ms
                        } else {
                            // Shorten only the execution wait in promotion probes;
                            // the generic foreground override also fences startup.
                            #[cfg(any(test, feature = "test-hooks", feature = "test-timing-hooks"))]
                            let wait_window_ms =
                                std::env::var("AFT_TEST_SUBC_BASH_PROMOTION_WAIT_MS")
                                    .ok()
                                    .and_then(|value| value.parse::<u64>().ok())
                                    .unwrap_or(wait_window_ms);
                            wait_window_ms.min(20_000)
                        };
                    let deadline = reply_budget.cap(received_at + Duration::from_millis(wait_window_ms));
                    receipt_for_spawn.limit_changed_files_deadline(deadline);
                    // Server-owned calls use the outer transport timer rather
                    // than this ordinary remote-job handback timer.
                    let remote_handback = ((settings.block_to_completion || settings.wait)
                        && !server_completion)
                        .then(|| {
                            let waited_ms =
                                crate::commands::bash_orchestrate::remote_block_handback_ms(
                                    settings.timeout,
                                    worker_cap_ms,
                                );
                            (reply_budget.cap(received_at + Duration::from_millis(waited_ms)), waited_ms)
                        });
                    let project_root = ctx.config().project_root.clone();
                    // Register the session as detachable exactly like the
                    // standalone path (bash_orchestrate) does: without this, a
                    // bash_wait_detach signal finds no active wait and wait:true
                    // blocks through user messages.
                    let detach_on_user_message = settings.wait && !server_completion;
                    ctx.bash_background()
                        .register_foreground_task(&session_for_spawn, &task_id);
                    if detach_on_user_message {
                        ctx.bash_background()
                            .begin_wait_mode_session(&session_for_spawn, &task_id);
                    }
                    // The watchdog can beat a queued poll or promotion. Prepare
                    // the same blocking-wait guidance while task state is still
                    // available, rather than reading it on the deadline path.
                    let blocking_handoff_response = worker_cap_ms.map(|cap| {
                        blocking_cap_handoff_response(
                            ctx.bash_background(),
                            &task_id,
                            &session_for_spawn,
                            &request_id_for_spawn,
                            cap,
                            worker_session,
                            format_context_for_spawn
                                .bash_watch_available
                                .unwrap_or(worker_session),
                        )
                    });
                    if let Some(tx) = spawn_control_tx.take() {
                        let _ = tx.send(BashSpawnControl::Foreground {
                            task_id,
                            session_id: session_for_spawn.clone(),
                            project_root,
                            storage_dir,
                            deadline,
                            // A capped blocking wait detaches at its deadline.
                            block_to_completion: (settings.block_to_completion || settings.wait)
                                && worker_cap_ms.is_none(),
                            blocking_intent: settings.block_to_completion || settings.wait,
                            timeout: settings.timeout,
                            wait_window_ms,
                            detach_on_user_message,
                            worker_session,
                            worker_cap_ms,
                            blocking_handoff_response,
                            remote_handback,
                        });
                    }
                    response
                })
            }),
            submit_cancel,
        )
    });

    let executor = Arc::clone(executor);
    let completion_tx = completion_tx.clone();
    let poll_touch_tx = poll_touch_tx.clone();
    let task_metrics = Arc::clone(metrics);
    let root_for_task = root.clone();
    tokio::spawn(async move {
        let _response_task = ResponseTaskGuard::new(&task_metrics);
        // A task exists before the runner copies inputs. Publish its detach
        // target now so cancellation and module replacement can return its ID.
        let register_capture_target = |response: &Response| {
            let task_id = response.data.get("task_id")?.as_str()?.to_owned();
            let target = drain::BashDetachTarget {
                reply_cache: spawn_ctx
                    .bash_background()
                    .drain_reply_cache(&task_id, &session_id),
                run_scoped,
                task_id,
                session_id: session_id.clone(),
                wait_mode: capture_wait_mode,
                worker_session,
                server_completion: owns_command,
                late_results: cancel.late_results,
                registry: spawn_ctx.bash_background().clone(),
                request_id: request_id.clone(),
                ver,
                flags,
                format_context: format_context.clone(),
            };
            task_metrics
                .held_bash_calls
                .set_detach_target(route, corr, target.clone());
            let capture_phase = if capture_wait_mode {
                drain::BashHoldPhase::Wait
            } else if blocking_intent {
                drain::BashHoldPhase::Block
            } else {
                drain::BashHoldPhase::Foreground
            };
            task_metrics
                .held_bash_calls
                .set_phase(route, corr, capture_phase);
            if let Ok(guard) = task_metrics.lifecycle_probe.lock() {
                if let Some(probe) = guard.as_ref() {
                    probe.bash_foreground_wait(route, corr, capture_phase.label());
                }
            }
            #[cfg(any(test, feature = "test-hooks"))]
            if let Some(timing) = &timing_for_test {
                timing.capture_registered.notify_one();
            }
            Some(target)
        };
        let mut capture_target = None;
        let spawn_request_id = request_id.clone();
        let spawn_future = async move {
            match spawn_submission.await {
                Ok(rx) => await_executor_response(rx, spawn_request_id.clone()).await,
                Err(error) => Response::error(
                    &spawn_request_id,
                    "execution_failed",
                    format!("bash submission worker failed: {error}"),
                ),
            }
        };
        tokio::pin!(spawn_future);
        let mut answered_startup = false;
        let spawn_response = tokio::select! {
            biased;
            response = &mut spawn_future => response,
            _ = async {
                #[cfg(any(test, feature = "test-hooks"))]
                if let Some(timing) = &timing_for_test {
                    return timing.startup.wait().await;
                }
                #[cfg(feature = "test-timing-hooks")]
                match receipt.startup_clock_for_test() {
                    // Execution-handoff fixtures test commands that have started.
                    // Let control/output files, process creation and task records
                    // finish first; a startup refusal tests a different outcome.
                    Some(crate::bash_background::StartupClockForTest::Frozen) => {
                        return std::future::pending::<()>().await;
                    }
                    Some(crate::bash_background::StartupClockForTest::Expired) => return,
                    None => {},
                }
                reply_budget.sleep_until(startup_deadline).await;
            } => {
                // Settling the receipt is the one synchronization point with
                // the startup job: it takes the receipt lock that every commit
                // takes, so the outcome read here is final (see `SpawnReceipt`).
                let outcome = receipt.expire();
                if outcome == crate::bash_background::StartupOutcome::Refused {
                    spawn_cancel.request_cancel();
                }
                // An in-process rewrite has no task id to hand off, so its
                // reply is the only way to learn what it did. It is normally a
                // file read or a small edit; give it a short bounded wait.
                let settled = if outcome == crate::bash_background::StartupOutcome::Inline {
                    #[cfg(any(test, feature = "test-hooks"))]
                    if let Some(timing) = &timing_for_test {
                        tokio::select! {
                            biased;
                            response = &mut spawn_future => Some(response),
                            _ = timing.inline_settle.wait() => None,
                        }
                    } else {
                        reply_budget.timeout_at(reply_budget.cap(reply_budget.now() + INLINE_STARTUP_SETTLE), &mut spawn_future).await.ok()
                    }
                    #[cfg(not(any(test, feature = "test-hooks")))]
                    reply_budget.timeout_at(reply_budget.cap(reply_budget.now() + INLINE_STARTUP_SETTLE), &mut spawn_future).await.ok()
                } else if !owns_command && matches!(outcome, crate::bash_background::StartupOutcome::Task(_)) && blocking_cap_ms.is_some() {
                    let wait_deadline = reply_budget.cap(received_at + Duration::from_millis(blocking_cap_ms.unwrap()));
                    reply_budget.timeout_at(wait_deadline, &mut spawn_future).await.ok()
                } else {
                    None
                };
                match settled {
                    Some(response) => response,
                    None => {
                        let startup_steps = receipt.startup_step_snapshot();
                        let response = startup_deadline_response(&request_id, &outcome, startup_window, blocking_cap_ms, owns_command, worker_session, format_context.bash_watch_available.unwrap_or(worker_session), &executor, &root_for_task, &spawn_cancel, admitted.load(Ordering::Relaxed), startup_steps.current());
                        capture_target = register_capture_target(&response);
                        let response = if blocking_intent && capture_deadline.is_some() {
                            if let Some(task_id) = response.data["task_id"].as_str().map(str::to_owned) {
                                reply_budget.timeout_at(reply_budget.deadline, warn_if_runon_capture_missing(spawn_ctx.bash_background().clone(), task_id, session_id.clone(), copy_response(&response))).await.unwrap_or_else(|_| with_capture_warning(&response))
                            } else { response }
                        } else {
                            let reply = await_runon_launch_reply(spawn_ctx.bash_background().clone(), &session_id, &response, capture_deadline, &cancel, &claim, owns_command, Some(capture_reply_deadline), background_runon, reply_budget).await.unwrap_or(response);
                            foreground_runon_reply(reply, foreground_runon_deadline.map(|at| reply_budget.io_deadline(at)), background_runon, &cancel, foreground_runon_timeout, startup_window, worker_session, format_context.bash_watch_available.unwrap_or(worker_session))
                        };
                        // This task runs on the shared subc runtime outside any session scope.
                        crate::log_ctx::with_session(Some(session_id.to_string()), || {
                            crate::slog_warn!("bash startup reply deadline channel={} corr={corr} elapsed_ms={} admitted={} code={} steps={}", route.channel, received_at.elapsed().as_millis(), admitted.load(Ordering::Relaxed), response.data.get("code").and_then(Value::as_str).unwrap_or("promoted"), startup_steps.format_steps());
                        });
                        let result = (!cancel.connection.is_cancelled() && !cancel.route.is_cancelled() && claim.try_claim_for_wait_task()).then(|| bash_result_from_response(response, &format_context));
                        send_bash_deferred_completion(&completion_tx, &task_metrics, route, corr, flags, ver, root_for_task.clone(), request_id.clone(), result, false).await;
                        answered_startup = true;
                        (&mut spawn_future).await
                    }
                }
            }
        };
        let spawn_control = spawn_control_rx.await;
        if let Some(candidate) = awaited {
            let key = spawn_response.data["task_id"]
                .as_str()
                .filter(|_| spawn_response.success);
            let caller_waits = !answered_startup
                && !claim.claimed_by_module_loop()
                && !cancel.connection.is_cancelled()
                && !cancel.route.is_cancelled();
            if let Some(key) = key {
                if candidate
                    .open(spawn_ctx.bash_background(), key, caller_waits)
                    .await
                {
                    let response = match &spawn_control {
                        Ok(BashSpawnControl::Foreground {
                            detach_on_user_message,
                            ..
                        }) => {
                            let key = key.to_owned();
                            let session = session_id.clone();
                            let ctx = spawn_ctx.clone();
                            let request = request_id.clone();
                            let format = format_context.clone();
                            let wait_mode = *detach_on_user_message;
                            let status = spawn_response.data["status"].clone();
                            let remote = background_runon;
                            tokio::task::spawn_blocking(move || {
                                let _identity =
                                    crate::bash_background::task_identity_scope(identity_for_reply);
                                release_wait_registration(
                                    ctx.bash_background(),
                                    &session,
                                    &key,
                                    wait_mode,
                                );
                                let note = crate::commands::bash_orchestrate::kill_deadline_note(
                                    ctx.bash_background(),
                                    &key,
                                    &session,
                                    worker_session,
                                );
                                let mut launch = bash_background_launch_response(
                                    &request,
                                    &key,
                                    false,
                                    worker_session,
                                    format.bash_watch_available.unwrap_or(worker_session),
                                    &note,
                                );
                                launch.data["status"] = status;
                                let launch = if remote {
                                    with_capture_warning(&launch)
                                } else {
                                    launch
                                };
                                finalized_bash_result(launch, &ctx, &session, &format, true, repeat)
                            })
                            .await
                            .ok()
                        }
                        _ => {
                            let text = spawn_text_rx.await.unwrap_or_else(|_| {
                                crate::subc_format::format_response_with_context(
                                    "bash",
                                    &spawn_response,
                                    &format_context,
                                )
                            });
                            Some(ToolCallResult {
                                text,
                                response: spawn_response,
                            })
                        }
                    };
                    send_bash_deferred_completion(
                        &completion_tx,
                        &task_metrics,
                        route,
                        corr,
                        flags,
                        ver,
                        root_for_task,
                        request_id,
                        claim
                            .try_claim_for_wait_task()
                            .then_some(response)
                            .flatten(),
                        false,
                    )
                    .await;
                    return;
                }
            }
        }
        let blocking_wait = matches!(
            &spawn_control,
            Ok(BashSpawnControl::Foreground {
                blocking_intent: true,
                ..
            })
        );
        if !answered_startup && !blocking_wait && capture_deadline.is_some() {
            capture_target = register_capture_target(&spawn_response);
            if let Some(response) = await_runon_launch_reply(
                spawn_ctx.bash_background().clone(),
                &session_id,
                &spawn_response,
                capture_deadline,
                &cancel,
                &claim,
                owns_command,
                Some(capture_reply_deadline),
                background_runon,
                reply_budget,
            )
            .await
            {
                let response = foreground_runon_reply(
                    response,
                    foreground_runon_deadline.map(|at| reply_budget.io_deadline(at)),
                    background_runon,
                    &cancel,
                    foreground_runon_timeout,
                    startup_window,
                    worker_session,
                    format_context
                        .bash_watch_available
                        .unwrap_or(worker_session),
                );
                send_bash_deferred_completion(
                    &completion_tx,
                    &task_metrics,
                    route,
                    corr,
                    flags,
                    ver,
                    root_for_task.clone(),
                    request_id.clone(),
                    claim
                        .try_claim_for_wait_task()
                        .then(|| bash_result_from_response(response, &format_context)),
                    false,
                )
                .await;
                answered_startup = true;
            }
        }
        if !answered_startup
            && (claim.claimed_by_module_loop()
                || capture_target.is_some()
                    && (cancel.connection.is_cancelled() || cancel.route.is_cancelled()))
        {
            if claim.try_claim_for_wait_task() {
                if let Some(target) = capture_target.take() {
                    let _ =
                        tokio::task::spawn_blocking(move || detach_held_bash_sync(target, true))
                            .await;
                }
            }
            send_bash_deferred_completion(
                &completion_tx,
                &task_metrics,
                route,
                corr,
                flags,
                ver,
                root_for_task.clone(),
                request_id.clone(),
                None,
                false,
            )
            .await;
            return;
        }
        if answered_startup {
            // A slow startup may settle after its caller has already received
            // the task id. Promotion/persistence must not hold that reply open.
            if !claim.claimed_by_module_loop() {
                if let Ok(BashSpawnControl::Foreground {
                    task_id,
                    session_id,
                    detach_on_user_message,
                    ..
                }) = spawn_control
                {
                    let target = drain::BashDetachTarget {
                        reply_cache: spawn_ctx
                            .bash_background()
                            .drain_reply_cache(&task_id, &session_id),
                        run_scoped,
                        task_id,
                        session_id,
                        wait_mode: detach_on_user_message,
                        worker_session,
                        server_completion,
                        late_results: cancel.late_results,
                        registry: spawn_ctx.bash_background().clone(),
                        request_id,
                        ver,
                        flags,
                        format_context,
                    };
                    if blocking_cap_ms.is_some() && worker_session && !server_completion {
                        // Keep a delegated worker's implicit command timeout at least
                        // one wait interval away; an explicit timeout is never extended.
                        tokio::task::spawn_blocking(move || {
                            target.registry.renew_hard_kill(
                                &target.task_id,
                                &target.session_id,
                                Duration::from_millis(worker_wait_max_ms),
                            );
                            detach_held_bash_sync(target, false);
                        });
                    } else {
                        detach_held_bash_in_background(target, false);
                    }
                }
            }
            return;
        }
        match spawn_control {
            Ok(BashSpawnControl::Immediate) => {
                let text = spawn_text_rx.await.unwrap_or_else(|_| {
                    crate::subc_format::format_response_with_context(
                        "bash",
                        &spawn_response,
                        &format_context,
                    )
                });
                let result = ToolCallResult {
                    text,
                    response: spawn_response,
                };
                let fatal = response_is_fatal_panic(&result.response);
                send_bash_deferred_completion(
                    &completion_tx,
                    &task_metrics,
                    route,
                    corr,
                    flags,
                    ver,
                    root_for_task,
                    request_id,
                    claim.try_claim_for_wait_task().then_some(result),
                    fatal,
                )
                .await;
            }
            Ok(BashSpawnControl::Foreground {
                task_id,
                session_id,
                project_root,
                storage_dir,
                deadline,
                block_to_completion,
                blocking_intent,
                timeout,
                wait_window_ms,
                detach_on_user_message,
                worker_session,
                worker_cap_ms,
                blocking_handoff_response,
                remote_handback,
            }) => {
                let phase = if detach_on_user_message {
                    drain::BashHoldPhase::Wait
                } else if blocking_intent {
                    drain::BashHoldPhase::Block
                } else {
                    drain::BashHoldPhase::Foreground
                };
                task_metrics.held_bash_calls.set_phase(route, corr, phase);
                let _deferred_wait = DeferredBashWaitGuard::new(&task_metrics);
                let deadline_target = drain::BashDetachTarget {
                    reply_cache: spawn_ctx
                        .bash_background()
                        .drain_reply_cache(&task_id, &session_id),
                    run_scoped,
                    task_id: task_id.clone(),
                    session_id: session_id.clone(),
                    wait_mode: detach_on_user_message,
                    worker_session,
                    server_completion,
                    late_results: cancel.late_results,
                    registry: spawn_ctx.bash_background().clone(),
                    request_id: request_id.clone(),
                    ver,
                    flags,
                    format_context: format_context.clone(),
                };
                let repeat_for_deadline = repeat.clone();
                let wait_future = run_deferred_bash_wait(
                    executor,
                    completion_tx.clone(),
                    poll_touch_tx,
                    task_metrics.clone(),
                    route,
                    corr,
                    flags,
                    ver,
                    root_for_task.clone(),
                    request_id.clone(),
                    task_id,
                    session_id,
                    project_root,
                    storage_dir,
                    deadline,
                    block_to_completion,
                    timeout,
                    wait_window_ms,
                    detach_on_user_message,
                    worker_session,
                    worker_cap_ms,
                    remote_handback,
                    format_context,
                    cancel,
                    claim.clone(),
                    repeat,
                    server_completion,
                    reply_budget,
                );
                // Continue awaiting the executor result after sending the caller
                // a background task id: a later panic must still stop the module.
                // Dropping a JoinHandle leaves that observer running, unlike
                // dropping the future itself. Reserve the reply only once ready.
                let mut wait_task = tokio::spawn(wait_future);
                let reply_deadline = if server_completion {
                    reply_budget.deadline
                } else {
                    reply_budget.cap(deadline + PENDING_POLL_INTERVAL * 2)
                };
                tokio::select! {
                    biased;
                    _ = &mut wait_task => {}
                    _ = async {
                        #[cfg(any(test, feature = "test-hooks"))]
                        if let Some(timing) = &timing_for_test {
                            timing.reply.wait().await;
                            if !timing.reply_uses_clock {
                                return;
                            }
                        }
                        wait_for_bash_reply_deadline(reply_deadline, reply_budget).await;
                    } => {
                        if claim.claim_for_deadline_handoff() {
                            task_metrics.step_order.handoff(route, corr);
                            if program_held {
                                let held_frame = match running_hold_frame(&deadline_target, route, corr, !matches!(bind_trust, BindTrust::Untrusted)).await {
                                    Ok(frame) => frame,
                                    Err(error) => {
                                        log::warn!("running hold could not be persisted: {error}");
                                        let result = bash_result_from_response(Response::error(&request_id, "database_unavailable", "Call ledger is unavailable"), &deadline_target.format_context);
                                        send_bash_deferred_completion(&completion_tx, &task_metrics, route, corr, flags, ver, root_for_task, request_id, Some(result), false).await;
                                        return;
                                    }
                                };
                                detach_held_bash_in_background(deadline_target, false);
                                let _ = send_counted_channel(&completion_tx, &task_metrics.bash_deferred_queued, BashDeferredCompletion {
                                    route, corr, flags, ver, root: root_for_task, request_id,
                                    result: None, held_frame, fatal: false, settles_hold: true,
                                }).await;
                                return;
                            }
                            let response = blocking_handoff_response.unwrap_or_else(|| deadline_handoff_response(&request_id, &deadline_target.task_id, wait_window_ms, worker_session, deadline_target.format_context.bash_watch_available.unwrap_or(worker_session)));
                            // Status-bar formatting can wait on diagnostic-cache or
                            // fleet-reader mutexes, so omit it from the deadline reply.
                            // Recording repeated calls only updates in-memory state.
                            let mut result = bash_result_from_response(response, &deadline_target.format_context);
                            if let Some(repeat) = repeat_for_deadline {
                                repeat.observe(&spawn_ctx, &mut result.response, &mut result.text);
                            }
                            detach_held_bash_in_background(deadline_target, false);
                            send_bash_deferred_completion(&completion_tx, &task_metrics, route, corr, flags, ver, root_for_task, request_id, Some(result), false).await;
                        }
                    }
                }
            }
            Err(_) => {
                let result = bash_result_from_response(spawn_response, &format_context);
                let fatal = response_is_fatal_panic(&result.response);
                send_bash_deferred_completion(
                    &completion_tx,
                    &task_metrics,
                    route,
                    corr,
                    flags,
                    ver,
                    root_for_task,
                    request_id,
                    Some(result),
                    fatal,
                )
                .await;
            }
        }
    });
}

pub fn log_runon_refusal(route: RouteChannel, session: &str, response: &Response) {
    if response.success {
        return;
    }
    let code = response.data["code"].as_str().unwrap_or("unknown");
    let classification = if crate::exec_remote::read_policy_unavailable(response) {
        "unavailable"
    } else {
        "refused"
    };
    let ask_route = match crate::access_policy::current_ask_route() {
        crate::access_policy::AskRoute::Lowered => "lowered",
        crate::access_policy::AskRoute::Plugin { .. } => "plugin",
        crate::access_policy::AskRoute::Elicitation { .. } => "elicitation",
        crate::access_policy::AskRoute::Deny => "deny",
        crate::access_policy::AskRoute::Consent { .. } => "consent",
        crate::access_policy::AskRoute::Unavailable => "unavailable",
        crate::access_policy::AskRoute::Fork { .. } => "fork",
    };
    crate::slog_info!(
        "runon refused: session={:?} route={} request={:?} grant_scope={:?} grant_denial={:?} ask_route={} classification={} code={} reason={:?}",
        session,
        route,
        response.id,
        crate::access_policy::current_scope(),
        crate::access_policy::scope_grants_denial(),
        ask_route,
        classification,
        code,
        response.data["message"].as_str().unwrap_or("unknown"),
    );
}

pub async fn wait_for_bash_reply_deadline(
    deadline: Instant,
    reply_budget: crate::blocking_wait::ReplyBudget,
) {
    // Fixtures that test a reply produced by the wait task itself, such as a
    // failed promotion, hold this timer. Otherwise a slow runner lets the
    // deadline handoff answer first with its "still running" reply. While held,
    // the wait task's own reply is the only one, and finishing it ends the
    // select that awaits this timer.
    #[cfg(any(test, feature = "test-hooks", feature = "test-timing-hooks"))]
    if std::env::var("AFT_TEST_SUBC_BASH_REPLY_TIMER").as_deref() == Ok("held") {
        return std::future::pending::<()>().await;
    }
    #[cfg(any(test, feature = "test-hooks", feature = "test-timing-hooks"))]
    let promotion_gate =
        std::env::var_os("AFT_TEST_SUBC_BASH_PROMOTE_GATE_DIR").map(std::path::PathBuf::from);
    #[cfg(any(test, feature = "test-hooks", feature = "test-timing-hooks"))]
    if promotion_gate.is_some() {
        assert!(
            deadline < reply_budget.deadline,
            "started promotion selected reply deadline {deadline:?}, not before the transport budget's deadline {:?}",
            reply_budget.deadline,
        );
    }
    reply_budget.sleep_until(deadline).await;
    // The fixture tests a promotion after its executor job has started.
    #[cfg(any(test, feature = "test-hooks", feature = "test-timing-hooks"))]
    if let Some(dir) = promotion_gate {
        let started = dir.join("started");
        while !started.exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

/// The reply a subc foreground wait hands back when the blocking cap fires
/// first: the command keeps running in the background under its task id. It is
/// built up front so the deadline path needs no task lock; the wait-limit
/// text is built without reading output so the reply says the output was not
/// read instead of claiming there is none. Worded per role like the other
/// hand-offs: a delegated worker (`worker_session`) is told the task won't
/// wake it, a primary session is promised the automatic completion reminder.
pub fn blocking_cap_handoff_response(
    registry: &crate::bash_background::BgTaskRegistry,
    task_id: &str,
    session_id: &str,
    request_id: &str,
    cap: u64,
    worker_session: bool,
    bash_watch_available: bool,
) -> Response {
    let kill_note = crate::commands::bash_orchestrate::kill_deadline_note(
        registry,
        task_id,
        session_id,
        worker_session,
    );
    Response::success(
        request_id,
        json!({
            "output": format!(
                "{}\nKill deadline recorded at launch (worker waits may extend the default):{kill_note}",
                crate::commands::bash_orchestrate::format_worker_wait_limit_message(
                    task_id, cap, cap, None, worker_session, bash_watch_available,
                ),
            ),
            "duration_ms": cap,
            "task_id": task_id,
            "status": "running",
        }),
    )
}

fn deadline_handoff_response(
    request_id: &str,
    task_id: &str,
    wait_window_ms: u64,
    worker_session: bool,
    bash_watch_available: bool,
) -> Response {
    Response::success(
        request_id,
        json!({
            "output": crate::commands::bash_orchestrate::format_promotion_message(task_id, None, wait_window_ms, worker_session, bash_watch_available),
            "task_id": task_id, "status": "running",
        }),
    )
}

/// How long the startup reply deadline waits for an in-process bash rewrite
/// that committed before the deadline. The startup budget is at most 20 s
/// under the 25 s client transport class, so this keeps the reply inside it.
const INLINE_STARTUP_SETTLE: Duration = Duration::from_millis(1500);

/// The reply a bash call gets when its startup reply budget expires, built
/// from the receipt's final state. Every branch answers definitely whether the
/// command runs: refused means it was not started and never will be; a
/// committed task is handed off by id; anything else is a typed
/// outcome-unknown error that says how to find out.
#[allow(clippy::too_many_arguments)]
pub fn startup_deadline_response(
    request_id: &str,
    outcome: &crate::bash_background::StartupOutcome,
    startup_window: u64,
    blocking_cap_ms: Option<u64>,
    server_completion: bool,
    worker_session: bool,
    bash_watch_available: bool,
    executor: &Executor,
    root: &ProjectRootId,
    cancellation: &JobCancellation,
    admitted: bool,
    slow_step: crate::bash_background::BashStartupStep,
) -> Response {
    use crate::bash_background::StartupOutcome;
    match outcome {
        StartupOutcome::Task(task_id) if !server_completion && blocking_cap_ms.is_some() => {
            let cap = blocking_cap_ms.unwrap();
            Response::success(request_id, json!({
                "output": crate::commands::bash_orchestrate::format_worker_wait_limit_message(
                    task_id, cap, cap, None, worker_session, bash_watch_available,
                ),
                "duration_ms": cap,
                "task_id": task_id,
                "status": "running",
            }))
        }
        StartupOutcome::Task(task_id) if !server_completion => deadline_handoff_response(
            request_id,
            task_id,
            startup_window,
            worker_session,
            bash_watch_available,
        ),
        // A server-owned call is never handed off: once this reply goes out,
        // its local task is killed (a remote one keeps running). Either way
        // the command did start, so the caller must not treat it as not run.
        StartupOutcome::Task(task_id) => Response::error_with_data(
            request_id,
            "outcome_unknown_startup_deadline",
            format!(
                "bash startup exceeded its reply budget after the command started as task {task_id}; a server-owned call cannot be handed off, so a local task is stopped and may have run partly. Inspect it with bash_status {task_id}; never rerun the command automatically"
            ),
            json!({ "task_id": task_id }),
        ),
        StartupOutcome::Inline => Response::error(
            request_id,
            "outcome_unknown_startup_deadline",
            format!(
                "bash startup exceeded its reply budget while the command was running in-process as a rewrite (a file read, search or edit) and it did not finish within {} ms; it may have run, and it has no task id. Check the files it touches before rerunning it",
                INLINE_STARTUP_SETTLE.as_millis()
            ),
        ),
        StartupOutcome::Refused => startup_refusal_response(
            request_id,
            executor,
            root,
            cancellation,
            admitted,
            slow_step,
        ),
    }
}

/// Only called once the receipt is refused: process creation and in-process
/// rewrites both commit through that receipt, and a refused receipt never
/// commits, so every reason here can say the command was not started.
fn startup_refusal_response(
    request_id: &str,
    executor: &Executor,
    root: &ProjectRootId,
    cancellation: &JobCancellation,
    admitted: bool,
    slow_step: crate::bash_background::BashStartupStep,
) -> Response {
    if admitted {
        return Response::error(request_id, "bash_start_deadline", format!(
            "bash startup reply budget expired during {} before process creation committed; process creation is now refused, so the command was not started and will not start",
            slow_step.description()
        ));
    }
    if let Some(writer) = executor
        .try_root_job_snapshots(root, Some(cancellation))
        .and_then(|jobs| jobs.into_iter().find(|job| job.lane == Lane::Mutating))
    {
        // The scheduler reserves the lane before the worker takes the epoch
        // gate and enters the startup callback. That occupant can be this call,
        // not a different job blocking it. Request IDs alone are not identity.
        let message = if writer.is_current {
            format!("bash startup deadline: queued for executor admission or scheduler lock; slow startup step: {}; command was not started", slow_step.description())
        } else {
            format!("bash startup deadline: queued behind root Mutating job {} ({}); slow startup step: {}; command was not started", writer.request_id, writer.command, slow_step.description())
        };
        crate::slog_warn!(
            "bash startup admission: request_id={request_id} occupant_request_id={} lane={:?} job_id={} age_ms={} execution_started={} own_job={}",
            writer.request_id, writer.lane, writer.job_id, writer.started_age_ms,
            writer.execution_started, writer.is_current,
        );
        return Response::error_with_data(
            request_id,
            "bash_start_deadline",
            message,
            json!({
                "detail": {
                    "job_id": writer.job_id,
                    "age_ms": writer.started_age_ms,
                    "execution_started": writer.execution_started,
                    "own_job": writer.is_current,
                }
            }),
        );
    }
    if executor
        .try_dispatch_liveness_snapshot()
        .is_some_and(|snapshot| {
            snapshot.running.interactive + snapshot.running.maintenance >= executor.pool_size()
        })
    {
        return Response::error(request_id, "bash_start_deadline", format!("bash startup deadline: executor workers saturated; slow startup step: {}; command was not started", slow_step.description()));
    }
    Response::error(request_id, "bash_start_deadline", format!("bash startup deadline: queued for executor admission or scheduler lock; slow startup step: {}; command was not started", slow_step.description()))
}

#[allow(clippy::too_many_arguments)]
pub async fn run_deferred_bash_wait(
    executor: Arc<Executor>,
    completion_tx: mpsc::Sender<BashDeferredCompletion>,
    poll_touch_tx: mpsc::Sender<ProjectRootId>,
    metrics: Arc<DispatchPathMetrics>,
    route: RouteChannel,
    corr: u64,
    flags: Flags,
    ver: u8,
    root: ProjectRootId,
    request_id: String,
    task_id: String,
    session_id: String,
    project_root: Option<PathBuf>,
    storage_dir: PathBuf,
    deadline: Instant,
    block_to_completion: bool,
    timeout: Option<u64>,
    wait_window_ms: u64,
    detach_on_user_message: bool,
    worker_session: bool,
    worker_cap_ms: Option<u64>,
    remote_handback: Option<(Instant, u64)>,
    format_context: crate::subc_format::FormatContext,
    cancel: BashWaitCancel,
    claim: Arc<drain::BashCallClaim>,
    repeat: Option<crate::run_tool_call::RepeatObservation>,
    server_completion: bool,
    reply_budget: crate::blocking_wait::ReplyBudget,
) {
    let run_scoped = cancel.run_scope.is_some();
    let Some(wait_ctx) = executor.actor_context(&root) else {
        if claim.claimed_by_deadline() {
            return;
        }
        send_bash_deferred_completion(
            &completion_tx,
            &metrics,
            route,
            corr,
            flags,
            ver,
            root,
            request_id,
            None,
            false,
        )
        .await;
        return;
    };
    let registry = wait_ctx.bash_background().clone();
    // Arming takes the task-state lock, so keep it off the loop that processes
    // protocol frames, just like status reads. The one-shot retains an exit
    // that precedes our first select.
    let (exit_tx, exit_rx) = oneshot::channel();
    let observer_registry = registry.clone();
    let observer_task = task_id.clone();
    let observer_session = session_id.clone();
    let (exit_observer, mut initial_observation) = tokio::task::spawn_blocking(move || {
        let local_task = !observer_registry.is_remote_task(&observer_task, &observer_session);
        let observer = observer_registry.observe_foreground_exit(
            &observer_task,
            &observer_session,
            move || {
                let _ = exit_tx.send(());
            },
        );
        (observer, local_task)
    })
    .await
    .unwrap_or((None, false));
    let mut exit_rx = exit_observer.as_ref().map(|_| exit_rx);
    // Check local tasks once after arming, closing the gap between the spawn's
    // initial status read and installing the observer (including arm failures).
    // Remote tasks retain their existing observation cadence.
    let mut progress = wait_ctx.request_handles_progress(&request_id).then(|| {
        crate::bash_background::progress::BashProgressPump::new(
            &wait_ctx,
            task_id.clone(),
            session_id.clone(),
            request_id.clone(),
        )
    });
    // From here the module loop can answer this call and detach its command
    // without this task, should the executor polls below stall.
    metrics.held_bash_calls.set_detach_target(
        route,
        corr,
        drain::BashDetachTarget {
            reply_cache: registry.drain_reply_cache(&task_id, &session_id),
            run_scoped,
            task_id: task_id.clone(),
            session_id: session_id.clone(),
            wait_mode: detach_on_user_message,
            worker_session,
            server_completion,
            late_results: cancel.late_results,
            registry: registry.clone(),
            request_id: request_id.clone(),
            ver,
            flags,
            format_context: format_context.clone(),
        },
    );
    // The phase was set when the spawn reported its foreground control (from
    // `blocking_intent`, not the capped `block_to_completion` flag this wait
    // receives); the detach target above is what moves the census off
    // `bash:spawning`. Publish the stored phase together with the detach so a
    // test waiting on this event sees exactly what a drain census taken next
    // would report for this call.
    if let Some(foreground_phase) = metrics.held_bash_calls.phase(route, corr) {
        #[cfg(feature = "test-hooks")]
        if let Some(dir) = std::env::var_os("AFT_TEST_CONFORMANCE_BASH_WAIT_READY") {
            let marker =
                PathBuf::from(dir).join(format!("{}-{}-{corr}", route.channel, route.epoch));
            if let Err(error) = std::fs::write(&marker, b"ready") {
                log::warn!(
                    "cannot write bash wait marker {}: {error}",
                    marker.display()
                );
            }
        }
        if let Ok(guard) = metrics.lifecycle_probe.lock() {
            if let Some(probe) = guard.as_ref() {
                probe.bash_foreground_wait(route, corr, foreground_phase.label());
                probe.bash_command_wait_ready(route, corr);
            }
        }
    }
    #[cfg(all(unix, feature = "test-hooks"))]
    let mut first_read_reported = false;
    loop {
        tokio::select! {
            _ = claim.module_loop_claimed() => {
                // The module loop sent the terminal frame and owns the task's
                // registration; this completion only settles the accounting.
                send_bash_deferred_completion(
                    &completion_tx,
                    &metrics,
                    route,
                    corr,
                    flags,
                    ver,
                    root,
                    request_id,
                    None,
                    false,
                )
                .await;
                break;
            }
            _ = cancel.cancelled() => {
                if claim.claimed_by_deadline() {
                    break;
                }
                if claim.claim_for_wait_task() {
                    // Registry locks stay off the frame loop's thread.
                    let registry = registry.clone();
                    let session_id = session_id.clone();
                    let task_id = task_id.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        if !run_scoped {
                            // The command keeps running as a task. Promote it so
                            // its completion is queued for the session like any
                            // background task's (a foreground task's completion
                            // is otherwise marked delivered the moment it ends,
                            // so a session that reconnects never got it), and
                            // tell the session about it on its next bash call.
                            if registry.promote(&task_id, &session_id).is_ok() {
                                registry.note_cancelled_call(&task_id, &session_id);
                            }
                        }
                        release_wait_registration(
                            &registry,
                            &session_id,
                            &task_id,
                            detach_on_user_message,
                        );
                    })
                    .await;
                }
                send_bash_deferred_completion(
                    &completion_tx,
                    &metrics,
                    route,
                    corr,
                    flags,
                    ver,
                    root,
                    request_id,
                    None,
                    false,
                )
                .await;
                break;
            }
            observation = async {
                if !initial_observation {
                    tokio::select! {
                        _ = async {
                            match &mut exit_rx {
                                Some(rx) => { let _ = rx.await; }
                                None => std::future::pending::<()>().await,
                            }
                        } => { exit_rx = None; }
                        _ = registry.terminal_transition_notified() => {}
                        _ = tokio::time::sleep(foreground_bash_poll_interval()) => {}
                    }
                }
                initial_observation = false;
                observe_deferred_bash_wait(
                    registry.clone(),
                    task_id.clone(),
                    session_id.clone(),
                    detach_on_user_message,
                    worker_session,
                    worker_cap_ms.map(|_| Duration::from_millis(crate::commands::bash_orchestrate::worker_wait_max_ms(&wait_ctx))),
                    remote_handback.map(|(at, _)| reply_budget.io_deadline(at)),
                )
                .await
            } => {
                let DeferredWaitObservation { target_finished, detach_pending, remote_handback_due } = observation;
                #[cfg(all(unix, feature = "test-hooks"))]
                if !target_finished && exit_observer.is_some() && exit_rx.is_none() {
                    if let Some(dir) = std::env::var_os("AFT_TEST_BASH_EARLY_EXIT_DIR") {
                        let _ = std::fs::write(PathBuf::from(dir).join("not-reapable"), b"");
                    }
                }
                // A local task's first status read follows the observer arm.
                // When a test hook refused that arm, report whether this read
                // still found the child running: the test releases the child
                // only then, so the read cannot already see the exit.
                #[cfg(all(unix, feature = "test-hooks"))]
                if !first_read_reported {
                    first_read_reported = true;
                    if !target_finished {
                        if let Some(dir) = std::env::var_os("AFT_TEST_BASH_EXIT_ARM_REFUSED_DIR") {
                            let _ = std::fs::write(PathBuf::from(dir).join("running-after-refused-arm"), b"");
                        }
                    }
                }
                if !target_finished {
                    // tool-provider CONTRACT.md §4.4: supervising a child is
                    // work even when it is silent. Report only after the state
                    // read returns, never from a timer beside a stalled wait.
                    if let Some(progress) = &cancel.keepalive {
                        progress.report();
                    }
                }
                let promotion_due = !block_to_completion && reply_budget.now() >= deadline;
                // While the module drains, every foreground wait (wait:true,
                // block_to_completion, or a plain wait window) is detached into
                // a background task so its request can answer before the drain
                // deadline. The command keeps running and its completion is
                // delivered like any promoted task's.
                let drain_detach_due = cancel.drain.is_active() && !server_completion;
                if let Some(progress) = &mut progress {
                    let _origin = crate::context::progress_origin_guard(&request_id, route.channel, route.epoch, corr);
                    progress.poll(target_finished || detach_pending || promotion_due || drain_detach_due || remote_handback_due, &mut |frame| wait_ctx.emit_progress(frame));
                }
                if !target_finished
                    && !detach_pending
                    && !promotion_due
                    && !drain_detach_due
                    && !remote_handback_due
                {
                    continue;
                }
                let (poll_control_tx, poll_control_rx) = oneshot::channel::<BashPollControl>();
                let (poll_text_tx, poll_text_rx) = oneshot::channel::<String>();
                let root_for_poll = root.clone();
                let request_id_for_poll = request_id.clone();
                let task_id_for_poll = task_id.clone();
                let session_for_poll = session_id.clone();
                let storage_for_poll = storage_dir.clone();
                let project_root_for_poll = project_root.clone();
                let format_context_for_poll = format_context.clone();
                let claim_for_poll = Arc::clone(&claim);

                let poll_rx = executor.submit_async(
                    root_for_poll,
                    Lane::PureRead,
                    request_id.clone(),
                    Box::new(move |ctx| {
                        log_ctx::with_session(Some(session_for_poll.clone()), || {
                            let mut poll_text_tx = Some(poll_text_tx);
                            let mut poll_control_tx = Some(poll_control_tx);

                            // Foreground polls only need task state. Terminal snapshots still
                            // return cached output.
                            let Some(snapshot) = crate::commands::bash_orchestrate::poll_bash_status(
                                ctx,
                                &task_id_for_poll,
                                &session_for_poll,
                                project_root_for_poll.as_deref(),
                                &storage_for_poll,
                                0,
                            ) else {
                                if claim_for_poll.answered_elsewhere() {
                                    return abandon_bash_poll(request_id_for_poll, &mut poll_control_tx);
                                }
                                if detach_on_user_message {
                                    ctx.bash_background().end_wait_mode_session(
                                        &session_for_poll,
                                        &task_id_for_poll,
                                    );
                                } else {
                                    ctx.bash_background().unregister_foreground_task(
                                        &session_for_poll,
                                        &task_id_for_poll,
                                    );
                                }
                                return finish_bash_poll_done(
                                    crate::commands::bash_orchestrate::task_not_found_response(
                                        &request_id_for_poll,
                                        &task_id_for_poll,
                                    ),
                                    ctx,
                                    &session_for_poll,
                                    &format_context_for_poll,
                                    &mut poll_text_tx,
                                    &mut poll_control_tx,
                                    true,

                                );
                            };

                            if drain_detach_due && !snapshot.info.status.is_terminal() {
                                if claim_for_poll.answered_elsewhere() {
                                    return abandon_bash_poll(request_id_for_poll, &mut poll_control_tx);
                                }
                                let response =
                                    detach_bash_for_module_drain(
                                        ctx,
                                        &task_id_for_poll,
                                        &session_for_poll,
                                        &request_id_for_poll,
                                        worker_session,
                                        format_context_for_poll
                                            .bash_watch_available
                                            .unwrap_or(worker_session),
                                    );
                                if detach_on_user_message {
                                    ctx.bash_background().end_wait_mode_session(
                                        &session_for_poll,
                                        &task_id_for_poll,
                                    );
                                } else {
                                    ctx.bash_background().unregister_foreground_task(
                                        &session_for_poll,
                                        &task_id_for_poll,
                                    );
                                }
                                return finish_bash_poll_done(
                                    response,
                                    ctx,
                                    &session_for_poll,
                                    &format_context_for_poll,
                                    &mut poll_text_tx,
                                    &mut poll_control_tx,
                                    false,

                                );
                            }
                            if detach_on_user_message
                                && !snapshot.info.status.is_terminal()
                                && ctx
                                    .bash_background()
                                    .take_task_wait_mode_detach(&session_for_poll, &task_id_for_poll)
                            {
                                if claim_for_poll.answered_elsewhere() {
                                    return abandon_bash_poll(request_id_for_poll, &mut poll_control_tx);
                                }
                                let response = crate::commands::bash_orchestrate::detach_wait_mode_bash(
                                    ctx,
                                    &task_id_for_poll,
                                    &session_for_poll,
                                    &request_id_for_poll,
                                    worker_session,
                                    format_context_for_poll
                                        .bash_watch_available
                                        .unwrap_or(worker_session),
                                );
                                ctx.bash_background().end_wait_mode_session(
                                    &session_for_poll,
                                    &task_id_for_poll,
                                );
                                return finish_bash_poll_done(
                                    response,
                                    ctx,
                                    &session_for_poll,
                                    &format_context_for_poll,
                                    &mut poll_text_tx,
                                    &mut poll_control_tx,
                                    false,

                                );
                            }
                            if remote_handback_due && !snapshot.info.status.is_terminal() {
                                // Reserve the reply only after hand-back formatting finishes,
                                // through the same delivery path as other ready results.
                                if claim_for_poll.answered_elsewhere() {
                                    return abandon_bash_poll(request_id_for_poll, &mut poll_control_tx);
                                }
                                let response = crate::commands::bash_orchestrate::handback_remote_bash(
                                    ctx,
                                    &task_id_for_poll,
                                    &session_for_poll,
                                    &request_id_for_poll,
                                    remote_handback.map_or(0, |(_, waited_ms)| waited_ms),
                                    worker_session,
                                    format_context_for_poll
                                        .bash_watch_available
                                        .unwrap_or(worker_session),
                                );
                                if detach_on_user_message {
                                    ctx.bash_background().end_wait_mode_session(
                                        &session_for_poll,
                                        &task_id_for_poll,
                                    );
                                } else {
                                    ctx.bash_background().unregister_foreground_task(
                                        &session_for_poll,
                                        &task_id_for_poll,
                                    );
                                }
                                return finish_bash_poll_done(
                                    response,
                                    ctx,
                                    &session_for_poll,
                                    &format_context_for_poll,
                                    &mut poll_text_tx,
                                    &mut poll_control_tx,
                                    false,
                                );
                            }
                            match crate::commands::bash_orchestrate::decide_bash_step(
                                snapshot,
                                deadline,
                                block_to_completion,
                                worker_cap_ms.is_some()
                                    && crate::commands::bash_orchestrate::worker_kill_deadline_within_handoff_margin(
                                        ctx.bash_background().hard_kill_remaining(
                                            &task_id_for_poll,
                                            &session_for_poll,
                                        ),
                                    ),
                                reply_budget.now(),
                                &request_id_for_poll,
                            ) {
                                crate::commands::bash_orchestrate::BashStep::Done(response) => {
                                    if claim_for_poll.answered_elsewhere() {
                                        return abandon_bash_poll(request_id_for_poll, &mut poll_control_tx);
                                    }
                                    if detach_on_user_message {
                                        ctx.bash_background().end_wait_mode_session(
                                            &session_for_poll,
                                            &task_id_for_poll,
                                        );
                                    } else {
                                        ctx.bash_background().unregister_foreground_task(
                                            &session_for_poll,
                                            &task_id_for_poll,
                                        );
                                    }
                                    finish_bash_poll_done(
                                        response,
                                        ctx,
                                        &session_for_poll,
                                        &format_context_for_poll,
                                        &mut poll_text_tx,
                                        &mut poll_control_tx,
                                        true,

                                    )
                                }
                                crate::commands::bash_orchestrate::BashStep::Promote => {
                                    // Moving the command to background may write task
                                    // metadata. Do not reserve the reply until that work
                                    // and status formatting finish; the timer can answer meanwhile.
                                    if let Some(tx) = poll_control_tx.take() {
                                        let _ = tx.send(BashPollControl::Promote);
                                    }
                                    Response::success(
                                        request_id_for_poll,
                                        json!({ "subc_bash_step": "promote" }),
                                    )
                                }
                                crate::commands::bash_orchestrate::BashStep::Wait => {
                                    if let Some(tx) = poll_control_tx.take() {
                                        let _ = tx.send(BashPollControl::Wait);
                                    }
                                    Response::success(
                                        request_id_for_poll,
                                        json!({ "subc_bash_step": "wait" }),
                                    )
                                }
                            }
                        })
                    }),
                );
                // The poll may sit queued behind other work on the root's actor;
                // if the module loop answers the call meanwhile, stop waiting.
                let poll_response = tokio::select! {
                    response = await_executor_response(poll_rx, request_id.clone()) => response,
                    _ = claim.module_loop_claimed() => {
                        send_bash_deferred_completion(
                            &completion_tx,
                            &metrics,
                            route,
                            corr,
                            flags,
                            ver,
                            root,
                            request_id,
                            None,
                            false,
                        )
                        .await;
                        break;
                    }
                };
                let _ = send_counted_channel(
                    &poll_touch_tx,
                    &metrics.bash_poll_touch_queued,
                    root.clone(),
                )
                .await;
                match poll_control_rx.await.unwrap_or(BashPollControl::Done) {
                    control @ (BashPollControl::Done | BashPollControl::HandedOff) => {
                        if matches!(control, BashPollControl::HandedOff) {
                            metrics.step_order.handoff(route, corr);
                        }
                        let text = poll_text_rx.await.unwrap_or_else(|_| {
                            crate::subc_format::format_response_with_context(
                                "bash",
                                &poll_response,
                                &format_context,
                            )
                        });
                        let result = ToolCallResult {
                            text,
                            response: poll_response,
                        };
                        send_ready_bash_result(
                            &completion_tx,
                            &metrics,
                            route,
                            corr,
                            flags,
                            ver,
                            root,
                            request_id,
                            result,
                            &wait_ctx,
                            &format_context,
                            repeat.clone(),
                            &claim,
                            &task_id,
                            &session_id,
                        )
                        .await;
                        break;
                    }
                    BashPollControl::Abandoned => {
                        if claim.claimed_by_deadline() {
                            break;
                        }
                        send_bash_deferred_completion(
                            &completion_tx,
                            &metrics,
                            route,
                            corr,
                            flags,
                            ver,
                            root,
                            request_id,
                            None,
                            false,
                        )
                        .await;
                        break;
                    }
                    BashPollControl::Promote => {
                        metrics.step_order.handoff(route, corr);
                        let result = submit_bash_promote(
                            &executor,
                            root.clone(),
                            request_id.clone(),
                            task_id.clone(),
                            session_id.clone(),
                            timeout,
                            wait_window_ms,
                            worker_session,
                            worker_cap_ms.is_some(),
                            format_context.clone(),
                            detach_on_user_message,
                        )
                        .await;
                        send_ready_bash_result(
                            &completion_tx,
                            &metrics,
                            route,
                            corr,
                            flags,
                            ver,
                            root,
                            request_id,
                            result,
                            &wait_ctx,
                            &format_context,
                            repeat.clone(),
                            &claim,
                            &task_id,
                            &session_id,
                        )
                        .await;
                        break;
                    }
                    BashPollControl::Wait => {}
                }
            }
        }
    }
}

fn foreground_bash_poll_interval() -> Duration {
    #[cfg(feature = "test-hooks")]
    if let Some(millis) = std::env::var("AFT_TEST_BASH_EXIT_POLL_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
    {
        return Duration::from_millis(millis.max(1));
    }
    PENDING_POLL_INTERVAL
}

async fn submit_bash_promote(
    executor: &Arc<Executor>,
    root: ProjectRootId,
    request_id: String,
    task_id: String,
    session_id: String,
    timeout: Option<u64>,
    wait_window_ms: u64,
    worker_session: bool,
    capped_worker_wait: bool,
    format_context: crate::subc_format::FormatContext,
    detach_on_user_message: bool,
) -> ToolCallResult {
    let (text_tx, text_rx) = oneshot::channel::<String>();
    let request_id_for_promote = request_id.clone();
    let task_id_for_promote = task_id.clone();
    let session_for_promote = session_id.clone();
    let format_context_for_promote = format_context.clone();
    let promote_rx = executor.submit_async(
        root,
        Lane::Mutating,
        request_id.clone(),
        Box::new(move |ctx| {
            release_wait_registration(
                ctx.bash_background(),
                &session_for_promote,
                &task_id_for_promote,
                detach_on_user_message,
            );
            log_ctx::with_session(Some(session_for_promote.clone()), || {
                #[cfg(any(test, feature = "test-hooks", feature = "test-timing-hooks"))]
                if let Some(dir) = std::env::var_os("AFT_TEST_SUBC_BASH_PROMOTE_GATE_DIR") {
                    let dir = std::path::PathBuf::from(dir);
                    std::fs::write(dir.join("started"), b"started")
                        .expect("write promotion start marker");
                    let release = dir.join("release");
                    // The fake daemon releases the job only after checking the reply.
                    while !release.exists() && dir.is_dir() {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                }
                #[cfg(any(test, feature = "test-hooks", feature = "test-timing-hooks"))]
                if let Some(delay) = std::env::var("AFT_TEST_SUBC_BASH_PROMOTE_DELAY_MS")
                    .ok()
                    .and_then(|value| value.parse::<u64>().ok())
                {
                    std::thread::sleep(Duration::from_millis(delay));
                }
                #[cfg(any(test, feature = "test-hooks", feature = "test-timing-hooks"))]
                let forced = std::env::var_os("AFT_TEST_FORCE_SUBC_BASH_PROMOTE_ERROR");
                #[cfg(not(any(test, feature = "test-hooks", feature = "test-timing-hooks")))]
                let forced: Option<std::ffi::OsString> = None;
                let response = if let Some(value) = forced {
                    if value.to_string_lossy() == "panic" {
                        panic!("forced subc bash promote panic");
                    }
                    Response::error(
                        &request_id_for_promote,
                        "execution_failed",
                        "forced subc bash promote failure",
                    )
                } else {
                    crate::commands::bash_orchestrate::promote_bash(
                        ctx,
                        &task_id_for_promote,
                        &session_for_promote,
                        timeout,
                        wait_window_ms,
                        &request_id_for_promote,
                        worker_session,
                        format_context_for_promote
                            .bash_watch_available
                            .unwrap_or(worker_session),
                        capped_worker_wait,
                    )
                };
                let result = finalized_bash_result(
                    response,
                    ctx,
                    &session_for_promote,
                    &format_context_for_promote,
                    false,
                    None,
                );
                let ToolCallResult { text, response } = result;
                let _ = text_tx.send(text);
                response
            })
        }),
    );
    let response = await_executor_response(promote_rx, request_id).await;
    let text = text_rx.await.unwrap_or_else(|_| {
        crate::subc_format::format_response_with_context("bash", &response, &format_context)
    });
    ToolCallResult { text, response }
}

/// Rechecks a finalized reply against the task's saved input-capture state
/// just before it is sent. A live-task reply for a task whose runner never sent
/// Accepted gets the capture warning; if that task has since finished, the
/// reply is replaced by its saved outcome (see [`carry_finalization`]).
pub async fn recheck_runon_capture(
    result: ToolCallResult,
    ctx: &AppContext,
    task_id: &str,
    session_id: &str,
    format_context: &crate::subc_format::FormatContext,
) -> ToolCallResult {
    let announced_live =
        crate::commands::bash_orchestrate::reply_announces_live_task(&result.response);
    let replacement = warn_if_runon_capture_missing(
        ctx.bash_background().clone(),
        task_id.to_owned(),
        session_id.to_owned(),
        copy_response(&result.response),
    )
    .await;
    if announced_live && !crate::commands::bash_orchestrate::reply_announces_live_task(&replacement)
    {
        return carry_finalization(result, replacement, ctx, session_id, format_context).await;
    }
    let mut result = ToolCallResult {
        text: result.text,
        response: replacement,
    };
    if result.response.data["output"]
        .as_str()
        .is_some_and(|text| text.ends_with(REMOTE_INPUT_CAPTURE_WARNING))
        && !result.text.contains(REMOTE_INPUT_CAPTURE_WARNING)
    {
        result
            .text
            .push_str(&format!("\n{REMOTE_INPUT_CAPTURE_WARNING}"));
    }
    result
}

/// Builds the reply for a task that finished before its runner confirmed input
/// capture, replacing a live-task reply that was already finalized.
///
/// Finalization is not run again: it consumed one-shot items into the earlier
/// reply (background completions drained for the session, cancelled-call
/// notices) and appended the status bar, so a second pass would lose them.
/// Instead, everything the finalizer added after the formatted body, and the
/// completions and gaps it attached to the response, move onto the replacement.
/// The formatted body stays a prefix of the text, which the repeat breaker in
/// `observe_completed_bash_result` relies on. A finished result is acknowledged
/// for the session, as finalization does for a finished reply, so the same
/// outcome is not delivered again as a background completion.
async fn carry_finalization(
    previous: ToolCallResult,
    replacement: Response,
    ctx: &AppContext,
    session_id: &str,
    format_context: &crate::subc_format::FormatContext,
) -> ToolCallResult {
    let previous_body = crate::subc_format::format_response_with_context(
        "bash",
        &previous.response,
        format_context,
    );
    let additions = previous
        .text
        .strip_prefix(&previous_body)
        .unwrap_or_default()
        .trim_start_matches('\n');
    let mut response = replacement;
    if let Some(completions) = previous.response.data.get("bg_completions") {
        response.data["bg_completions"] = completions.clone();
    }
    if previous.response.data.get("complete") == Some(&json!(false)) {
        response.data["complete"] = json!(false);
    }
    if let Some(previous_gaps) = previous.response.data["gaps"].as_array() {
        if !response.data["gaps"].is_array() {
            response.data["gaps"] = json!([]);
        }
        if let Some(gaps) = response.data["gaps"].as_array_mut() {
            for gap in previous_gaps {
                if !gaps.contains(gap) {
                    gaps.push(gap.clone());
                }
            }
        }
    }
    let mut text =
        crate::subc_format::format_response_with_context("bash", &response, format_context);
    if !additions.is_empty() {
        if !text.is_empty() {
            text.push_str(if text.ends_with('\n') { "\n" } else { "\n\n" });
        }
        text.push_str(additions);
    }
    let finished = response.success
        && matches!(
            response.data["status"].as_str(),
            Some("completed" | "failed" | "killed" | "timed_out" | "fate_unknown")
        );
    if let Some(task_id) = response.data["task_id"].as_str().filter(|_| finished) {
        let registry = ctx.bash_background().clone();
        let task_id = task_id.to_owned();
        let session_id = session_id.to_owned();
        let _ = tokio::task::spawn_blocking(move || {
            registry.ack_terminal_result_for_session(&task_id, &session_id)
        })
        .await;
    }
    ToolCallResult { text, response }
}

#[allow(clippy::too_many_arguments)]
pub async fn send_ready_bash_result(
    completion_tx: &mpsc::Sender<BashDeferredCompletion>,
    metrics: &DispatchPathMetrics,
    route: RouteChannel,
    corr: u64,
    flags: Flags,
    ver: u8,
    root: ProjectRootId,
    request_id: String,
    result: ToolCallResult,
    ctx: &AppContext,
    format_context: &crate::subc_format::FormatContext,
    repeat: Option<crate::run_tool_call::RepeatObservation>,
    claim: &drain::BashCallClaim,
    task_id: &str,
    session_id: &str,
) {
    // Capture is not a second blocking-call deadline. Inspect it only when the
    // normal wait is ready to answer, and preserve that answer with a warning.
    let result = recheck_runon_capture(result, ctx, task_id, session_id, format_context).await;
    let fatal = response_is_fatal_panic(&result.response);
    if claim.try_claim_for_wait_task() {
        let result = observe_completed_bash_result(result, ctx, format_context, repeat);
        send_bash_deferred_completion(
            completion_tx,
            metrics,
            route,
            corr,
            flags,
            ver,
            root,
            request_id,
            Some(result),
            fatal,
        )
        .await;
    } else if claim.claimed_by_deadline() && !result.response.success && !fatal {
        // The deadline reply already exposed the task id. Keep a discarded
        // nonfatal executor error visible without answering the request again.
        let error = result
            .response
            .data
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or(&result.text);
        // Runs on the shared subc runtime; tag with the task's session.
        crate::log_ctx::with_session(Some(session_id.to_string()), || {
            crate::slog_warn!(
                "subc attach: late bash result discarded after handoff task_id={task_id:?} session={session_id:?} error={error:?}"
            );
        });
    } else if claim.claimed_by_module_loop() {
        send_bash_deferred_completion(
            completion_tx,
            metrics,
            route,
            corr,
            flags,
            ver,
            root,
            request_id,
            None,
            fatal,
        )
        .await;
    } else if claim.claimed_by_deadline() && fatal {
        // The deadline already sent a task id and decremented this request's
        // root and route wait counts. A later executor panic must restart the
        // module without sending another tool response or decrementing again.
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
                result: None,
                fatal: true,
                settles_hold: false,
                held_frame: None,
            },
        )
        .await;
    }
}

#[allow(clippy::too_many_arguments)]
async fn send_bash_deferred_completion(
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
        },
    )
    .await;
}

pub async fn handle_bash_deferred_completion(
    tx: &WriterSender,
    done: BashDeferredCompletion,
    routes: &HashMap<RouteChannel, RouteIdentity>,
    live_roots: &mut HashMap<ProjectRootId, RootMeta>,
    route_bash_cancels: &mut HashMap<RouteChannel, RouteBashCancel>,
    shutdown: &Arc<Notify>,
    metrics: &DispatchPathMetrics,
) -> Result<(), SubcError> {
    let route_id = done.route;
    let held_frame = done.held_frame;
    // A nonterminal completion with no result or fatal error is the program's
    // permission hold. Its final result will settle the same ledger attachment.
    if held_frame.is_none() && !done.settles_hold && !done.fatal && done.result.is_none() {
        let frame = super::consent::held_frame(done.ver, done.route, done.corr, done.flags)?;
        return send_reliable_writer_frame(tx, metrics, frame, "permission hold").await;
    }
    if done.settles_hold {
        super::stop_session::retire_bash_hold(
            done.route,
            done.corr,
            &done.root,
            live_roots,
            route_bash_cancels,
            metrics,
        );
    }

    if let Some(frame) = held_frame {
        // Task-backed holds are already durable before entering this channel.
        return send_reliable_writer_frame(tx, metrics, frame, "running hold").await;
    }
    if let Some(result) = done.result {
        if let Some(identity) = routes.get(&route_id) {
            let frame = build_tool_response_frame(
                done.ver,
                done.route,
                done.corr,
                done.flags,
                &result,
                identity.reply_policy(),
            )?;
            send_reliable_writer_frame(tx, metrics, frame, "deferred bash response").await?;
        } else {
            metrics.drop_shell_reply(done.route, done.corr, "unbound");
            log::debug!(
                "subc attach: dropping deferred bash response {} for unbound route {}",
                done.request_id,
                done.route
            );
        }
    } else {
        metrics.drop_shell_reply(done.route, done.corr, "cancelled");
        log::debug!(
            "subc attach: deferred bash wait {} cancelled before delivery on route {}",
            done.request_id,
            done.route
        );
    }

    if done.fatal {
        signal_fatal_teardown(tx, Some(done.route), done.ver, done.corr, shutdown, metrics).await;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn bash_denied_untrusted_completion(
    route: RouteChannel,
    corr: u64,
    flags: Flags,
    ver: u8,
    root: ProjectRootId,
    request_id: String,
    format_context: crate::subc_format::FormatContext,
) -> BashDeferredCompletion {
    let response = bash_denied_untrusted_response(request_id.clone());
    BashDeferredCompletion {
        route,
        corr,
        flags,
        ver,
        root,
        request_id,
        result: Some(bash_result_from_response(response, &format_context)),
        fatal: false,
        settles_hold: true,
        held_frame: None,
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn bash_authorization_failed_completion(
    route: RouteChannel,
    corr: u64,
    flags: Flags,
    ver: u8,
    root: ProjectRootId,
    request_id: String,
    format_context: crate::subc_format::FormatContext,
) -> BashDeferredCompletion {
    let response = Response::error(
        &request_id,
        "database_unavailable",
        super::tool_provider::AUTHORIZATION_FAILURE_MESSAGE,
    );
    BashDeferredCompletion {
        route,
        corr,
        flags,
        ver,
        root,
        request_id,
        result: Some(bash_result_from_response(response, &format_context)),
        fatal: false,
        settles_hold: true,
        held_frame: None,
    }
}

/// Terminal for a bash call answered early because the module is draining. The
/// command never ran, so the retryable error is safe to retry.
#[allow(clippy::too_many_arguments)]
pub(super) fn bash_module_draining_completion(
    route: RouteChannel,
    corr: u64,
    flags: Flags,
    ver: u8,
    root: ProjectRootId,
    request_id: String,
    format_context: crate::subc_format::FormatContext,
) -> BashDeferredCompletion {
    let response = drain::module_draining_response(&request_id, "bash");
    BashDeferredCompletion {
        route,
        corr,
        flags,
        ver,
        root,
        request_id,
        result: Some(bash_result_from_response(response, &format_context)),
        fatal: false,
        settles_hold: true,
        held_frame: None,
    }
}

/// Decrements the root's and the route's active bash wait counts that a held
/// bash call took when it filed its permission question, without answering
/// the call: `tool.withdraw` settled it, and the caller sends its
/// `not_started` terminal frame.
pub(super) fn bash_withdrawn_completion(
    route: RouteChannel,
    corr: u64,
    flags: Flags,
    ver: u8,
    root: ProjectRootId,
    request_id: String,
) -> BashDeferredCompletion {
    BashDeferredCompletion {
        route,
        corr,
        flags,
        ver,
        root,
        request_id,
        result: None,
        fatal: false,
        settles_hold: true,
        held_frame: None,
    }
}

pub(super) fn bash_denied_untrusted_response(request_id: impl Into<String>) -> Response {
    Response::error(
        request_id.into(),
        "bash_denied_untrusted",
        "remote/MCP-facade binds cannot run shell commands",
    )
}

#[cfg(any(test, feature = "test-hooks"))]
pub(super) mod timing_hooks;
#[cfg(any(test, feature = "test-hooks"))]
use timing_hooks::*;

#[cfg(any(test, feature = "test-hooks"))]
pub(super) mod wait_fixture;

#[cfg(all(test, unix))]
pub(super) async fn assert_deferred_wait_entrypoint_for_test(
    command: &str,
    release: &std::path::Path,
) {
    wait_fixture::assert_deferred_wait_entrypoint(
        crate::subc::test_support::test_ctx(),
        command,
        Some(release),
    )
    .await;
}
