use super::{
    dispatch_panic_response, panic_payload_message, standalone_log_session,
    wake_standalone_loop_for_deferred_response,
};
use crate::dispatch::{
    attach_command_for_request, run_with_history, standalone_history_inputs, tool_call_name,
    with_standalone_history, Dispatch,
};
use aft::config::Config;
use aft::context::AppContext;
use aft::log_ctx;
use aft::lsp::manager::RustAnalyzerSession;
use aft::protocol::{RawRequest, Response};
use aft::response_finalize::{DispatchOutcome, PendingResponse, PendingResponses};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{mpsc, Arc};
use std::thread;

#[cfg(test)]
thread_local! {
    // Transferred to the next deferred worker on this test thread only.
    pub(super) static DEFERRED_DISPATCH_PROBE: std::cell::RefCell<Option<Box<dyn FnOnce(&AppContext) + Send>>> =
        const { std::cell::RefCell::new(None) };
}

fn standalone_offload_history(
    req: &RawRequest,
    ctx: &AppContext,
    config: &Config,
) -> Option<aft::backup::boundary::HistoryAdmission> {
    let (name, params) = standalone_history_inputs(req);
    aft::commands::history_access::uses_history(name, params)
        .then(|| ctx.admit_local_history(config.harness.as_ref()))
}

pub(super) fn deferred_tool_call_name(req: &RawRequest) -> Option<&str> {
    let name = tool_call_name(req)?;
    let bare_name = name.strip_prefix("aft_").unwrap_or(name);
    (matches!(
        bare_name,
        "search" | "grep" | "inspect" | "read" | "bash" | "powershell"
    ) || aft::commands::lsp_navigation::is_lsp_navigation_command(bare_name))
    .then_some(name)
}

fn is_semantic_search_request(req: &RawRequest) -> bool {
    req.command == "semantic_search" || tool_call_name(req).is_some_and(|name| name == "search")
}

pub(super) fn cancelled_deferred_response(request_id: &str, command: &str) -> Response {
    Response::error(
        request_id,
        "request_cancelled",
        format!("{command} request cancelled because its route closed."),
    )
}

fn handle_dispatch_deferred(
    req: RawRequest,
    ctx: Arc<AppContext>,
    dispatch: Dispatch,
) -> DispatchOutcome {
    let request_id = req.id.clone();
    let shutdown_request_id = request_id.clone();
    let session_id = req.session().to_string();
    let attach_command = attach_command_for_request(&req);
    let shutdown_command = attach_command.clone();
    let cancellation = aft::executor::JobCancellation::new();
    let worker_cancellation = cancellation.clone();
    let worker_log_session = standalone_log_session(&req, &ctx);
    let disconnected_request_id = request_id.clone();
    let (tx, rx) = mpsc::sync_channel(1);
    let admitted_config = ctx.config();
    let history = standalone_offload_history(&req, &ctx, &admitted_config);
    let ask_route = aft::access_policy::capture_ask_route();
    #[cfg(test)]
    let probe = DEFERRED_DISPATCH_PROBE.with(|probe| probe.borrow_mut().take());
    thread::spawn(move || {
        run_with_history(history, || {
            let _ask_route = ask_route.install();
            let _cancellation = aft::executor::install_job_cancellation(worker_cancellation);
            let _config_pin = ctx.pin_config_to(admitted_config);
            #[cfg(test)]
            if let Some(probe) = probe {
                probe(&ctx);
            }
            let command = req.command.clone();
            let id = req.id.clone();
            complete_deferred_dispatch(
                &id,
                &command,
                tx,
                || log_ctx::with_context(worker_log_session, || dispatch(req, &ctx)),
                wake_standalone_loop_for_deferred_response,
            );
        })
    });

    DispatchOutcome::Deferred(
        PendingResponse::polling(
            request_id,
            session_id,
            attach_command,
            Box::new(move |_| match rx.try_recv() {
                Ok(response) => Some(response),
                Err(mpsc::TryRecvError::Empty) => None,
                Err(mpsc::TryRecvError::Disconnected) => Some(Response::error(
                    &disconnected_request_id,
                    "internal_error",
                    "deferred request worker disconnected before producing a response",
                )),
            }),
        )
        .with_cancellation(cancellation)
        .with_shutdown(Box::new(move |_| {
            cancelled_deferred_response(&shutdown_request_id, &shutdown_command)
        })),
    )
}

pub(super) fn complete_deferred_dispatch(
    id: &str,
    command: &str,
    tx: mpsc::SyncSender<Response>,
    work: impl FnOnce() -> Response,
    wake: impl FnOnce(),
) {
    let _wake = CompletionWake(Some(wake));
    // Disconnect before waking if anything after dispatch unexpectedly unwinds.
    let tx = tx;
    let response = catch_unwind(AssertUnwindSafe(work))
        .unwrap_or_else(|payload| dispatch_panic_response(id, command, payload.as_ref()));
    let _ = tx.send(response);
}

struct CompletionWake<W: FnOnce()>(Option<W>);

impl<W: FnOnce()> Drop for CompletionWake<W> {
    fn drop(&mut self) {
        if let Some(wake) = self.0.take() {
            wake();
        }
    }
}

pub(super) fn cancel_request_target(req: &RawRequest) -> Option<&str> {
    req.params
        .get("id")
        .and_then(serde_json::Value::as_str)
        .or_else(|| {
            req.params
                .get("params")
                .and_then(|params| params.get("id"))
                .and_then(serde_json::Value::as_str)
        })
        .filter(|id| !id.is_empty())
}

pub(super) fn handle_cancel_request(req: &RawRequest, pending: &mut PendingResponses) -> Response {
    let Some(request_id) = cancel_request_target(req) else {
        return Response::error(
            &req.id,
            "invalid_request",
            "cancel_request: missing required string param 'id'",
        );
    };
    Response::success(
        &req.id,
        serde_json::json!({
            "cancelled": pending.cancel_request(request_id),
            "request_id": request_id,
        }),
    )
}

pub(crate) fn dispatch_outcome(
    req: RawRequest,
    ctx: &Arc<AppContext>,
    dispatch: Dispatch,
) -> DispatchOutcome {
    let mut deferred = None;
    let response = with_standalone_history(req, ctx, |req| {
        aft::native_route::with_native_route(req, ctx, |req, _| {
            match dispatch_outcome_on_route(req, ctx, dispatch) {
                DispatchOutcome::Immediate(response) => response,
                DispatchOutcome::Deferred(pending) => {
                    deferred = Some(pending);
                    Response::success("native-deferred", serde_json::json!({}))
                }
            }
        })
    });
    deferred
        .map(DispatchOutcome::Deferred)
        .unwrap_or(DispatchOutcome::Immediate(response))
}

fn dispatch_outcome_on_route(
    req: RawRequest,
    ctx: &Arc<AppContext>,
    dispatch: Dispatch,
) -> DispatchOutcome {
    // Inspect applies the policy inside its independently timed deferred body.
    let name = tool_call_name(&req).unwrap_or(&req.command);
    if !matches!(name, "inspect" | "aft_inspect") {
        if req.worker_session() {
            ctx.note_rust_analyzer_session_on_request_loop(RustAnalyzerSession::Worker);
        } else if aft::tool_gate::gating_name(name, &req.params).is_some()
            || aft::commands::lsp_navigation::is_lsp_navigation_command(name)
        {
            ctx.note_rust_analyzer_session_on_request_loop(RustAnalyzerSession::Head);
        }
    }
    // The request is admitted here: pin the published config so every handler
    // below, and every worker thread a deferred handler starts, uses this
    // snapshot even if a live config reload publishes while it runs.
    let _config_pin = ctx.pin_config();
    // Some requests below are answered without `dispatch`, or hand what is
    // installed here on to their worker thread.
    let _read_deny = ctx.read_deny_guard();
    let _shares = ctx.network_share_guard(&req.id);
    let _own_workspace = ctx.own_workspace_guard();
    let _judged = ctx.judged_request_guard();
    aft::commands::tool_call::register_dispatch(dispatch);
    if is_semantic_search_request(&req)
        || req.command == "grep"
        || deferred_tool_call_name(&req).is_some()
    {
        return handle_dispatch_deferred(req, Arc::clone(ctx), dispatch);
    }
    if req.command == "inspect" {
        return aft::commands::inspect::handle_inspect_deferred(&req, Arc::clone(ctx));
    }
    if aft::commands::lsp_navigation::is_lsp_navigation_command(&req.command) {
        return aft::commands::lsp_navigation::handle_lsp_navigation_deferred(
            &req,
            Arc::clone(ctx),
        );
    }
    if matches!(req.command.as_str(), "bash" | "powershell") {
        // A plain `cat` runs as a read, so the output of a session's first
        // command already has to match the edit tool its host registered.
        if let Err(refusal) = aft::edit_registration::bind(&req, ctx) {
            return DispatchOutcome::Immediate(refusal);
        }
        if ctx.database_runtime_pending(&req.command) {
            return DispatchOutcome::Immediate(AppContext::database_initializing_refusal(&req.id));
        }
        // A top-level bash request is a model's bash call sent straight from a
        // plugin; the tool-call runner and subc reach the bash handler through
        // `dispatch` and observe their own calls, so only this entry observes.
        let repeat = aft::commands::bash_orchestrate::raw_bash_repeat(&req);
        let outcome = if aft::commands::bash_orchestrate::foreground_orchestrate_enabled(&req) {
            // This path skips `dispatch`, but a rewritten command can edit files.
            let spawn_response = {
                let _finish_undo_steps = aft::run_tool_call::FinishUndoSteps(ctx);
                aft::commands::bash::handle(&req, ctx)
            };
            aft::commands::bash_orchestrate::build_bash_outcome_with_wake(
                &req,
                ctx,
                spawn_response,
                wake_standalone_loop_for_deferred_response,
            )
        } else {
            DispatchOutcome::Immediate(dispatch(req, ctx))
        };
        return repeat.observe_outcome(ctx, outcome);
    }
    if req.command == "read" {
        return aft::commands::read::build_read_outcome(req, ctx);
    }
    if offloads_full_validation(&req, ctx) {
        return dispatch_with_offloaded_validation(req, Arc::clone(ctx), dispatch);
    }
    DispatchOutcome::Immediate(dispatch(req, ctx))
}

pub(super) fn dispatch_with_pending_admission(
    req: RawRequest,
    ctx: &Arc<AppContext>,
    pending: &mut PendingResponses,
    dispatch: Dispatch,
) -> DispatchOutcome {
    if let Some(response) = duplicate_pending_response(&req, pending) {
        return DispatchOutcome::Immediate(response);
    }
    if req.command == "cancel_request" {
        DispatchOutcome::Immediate(handle_cancel_request(&req, pending))
    } else {
        dispatch_outcome(req, ctx, dispatch)
    }
}

pub(super) fn duplicate_pending_response(
    req: &RawRequest,
    pending: &PendingResponses,
) -> Option<Response> {
    pending
        .contains(&req.id)
        .then(|| duplicate_request_response(&req.id))
}

pub(super) fn duplicate_request_response(id: &str) -> Response {
    Response::error(
        id,
        "duplicate_request_id",
        "request id is already pending on this connection",
    )
}

fn params_request_full_validation(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Object(map) => map.iter().any(|(key, value)| {
            (key == "validate" && value.as_str() == Some("full"))
                || params_request_full_validation(value)
        }),
        serde_json::Value::Array(items) => items.iter().any(params_request_full_validation),
        _ => false,
    }
}

/// True when a request is a file mutation that may block on the project type
/// checker: `validate_on_edit: "full"` in config, or `validate: "full"`
/// anywhere in its params (direct commands carry it at the top level,
/// `tool_call` nests it under `arguments`).
pub(super) fn offloads_full_validation(req: &RawRequest, ctx: &AppContext) -> bool {
    use aft_tools::command_lane_policy::{command_may_run_checker, tool_may_run_checker};
    let mutation = if req.command == "tool_call" {
        tool_call_name(req).is_some_and(tool_may_run_checker)
    } else {
        command_may_run_checker(&req.command)
    };
    mutation
        && (ctx.config().validate_on_edit.as_deref() == Some("full")
            || params_request_full_validation(&req.params))
}

/// Commands the standalone loop still answers while an offloaded edit waits on
/// its type checker. They are cheap and never touch project files, so answering
/// them before the edit's response cannot change what the edit wrote or
/// reports. Every other request is held until the edit's response is written.
pub(super) fn is_served_during_pending_validation(command: &str) -> bool {
    matches!(
        command,
        "status"
            | "ping"
            | "version"
            | "cancel_request"
            | "bash_drain_completions"
            | "bash_ack_completions"
    )
}

enum OffloadedEditEvent {
    ValidationStarted,
    Finished(thread::Result<Response>),
}

/// Run a file mutation on a worker thread, but keep the request loop blocked
/// on it until its write, format and syntax check are done. Once the edit
/// reaches the external type checker, return a deferred response so the loop
/// can answer `status` and bash completion polls while the checker runs.
///
/// A mutation that never reaches the checker step (preview, request error,
/// or `validate: "off"` overriding the config) completes before this function returns and
/// is answered immediately, exactly like the inline path. A panic before the
/// checker is re-raised on the loop thread so the existing dispatch-panic
/// shutdown applies unchanged.
pub(super) fn dispatch_with_offloaded_validation(
    req: RawRequest,
    ctx: Arc<AppContext>,
    dispatch: Dispatch,
) -> DispatchOutcome {
    let request_id = req.id.clone();
    let session_id = req.session().to_string();
    let attach_command = attach_command_for_request(&req);
    let worker_log_session = standalone_log_session(&req, &ctx);
    let (tx, rx) = mpsc::channel::<OffloadedEditEvent>();
    let started_tx = tx.clone();
    let admitted_config = ctx.config();
    let history = standalone_offload_history(&req, &ctx, &admitted_config);
    let ask_route = aft::access_policy::capture_ask_route();
    thread::spawn(move || {
        run_with_history(history, || {
            let _ask_route = ask_route.install();
            let _wake = CompletionWake(Some(wake_standalone_loop_for_deferred_response));
            let tx = tx;
            let _config_pin = ctx.pin_config_to(admitted_config);
            let result = catch_unwind(AssertUnwindSafe(|| {
                aft::edit::with_full_validation_start_hook(
                    Box::new(move || {
                        let _ = started_tx.send(OffloadedEditEvent::ValidationStarted);
                    }),
                    || log_ctx::with_context(worker_log_session, || dispatch(req, &ctx)),
                )
            }));
            let _ = tx.send(OffloadedEditEvent::Finished(result));
        })
    });

    match rx.recv() {
        Ok(OffloadedEditEvent::Finished(Ok(response))) => DispatchOutcome::Immediate(response),
        Ok(OffloadedEditEvent::Finished(Err(payload))) => std::panic::resume_unwind(payload),
        Ok(OffloadedEditEvent::ValidationStarted) => {
            offloaded_validation_pending(request_id, session_id, attach_command, rx)
        }
        Err(mpsc::RecvError) => {
            DispatchOutcome::Immediate(offloaded_edit_disconnected(&request_id))
        }
    }
}

fn offloaded_edit_disconnected(request_id: &str) -> Response {
    Response::error(
        request_id,
        "internal_error",
        "edit worker disconnected before producing a response",
    )
}

fn offloaded_edit_response(
    request_id: &str,
    command: &str,
    event: Result<OffloadedEditEvent, mpsc::RecvError>,
) -> Option<Response> {
    match event {
        Ok(OffloadedEditEvent::Finished(Ok(response))) => Some(response),
        Ok(OffloadedEditEvent::Finished(Err(payload))) => {
            let message = panic_payload_message(payload.as_ref());
            aft::slog_error!(
                "command '{}' panicked during validation: {}",
                command,
                message
            );
            Some(Response::error(
                request_id,
                "internal_error",
                format!("command '{command}' panicked: {message}"),
            ))
        }
        // The start hook is one-shot, so a second start event cannot arrive.
        Ok(OffloadedEditEvent::ValidationStarted) => None,
        Err(mpsc::RecvError) => Some(offloaded_edit_disconnected(request_id)),
    }
}

fn offloaded_validation_pending(
    request_id: String,
    session_id: String,
    attach_command: String,
    rx: mpsc::Receiver<OffloadedEditEvent>,
) -> DispatchOutcome {
    let rx = Arc::new(std::sync::Mutex::new(rx));
    let poll_rx = Arc::clone(&rx);
    let poll_request_id = request_id.clone();
    let poll_command = attach_command.clone();
    let shutdown_request_id = request_id.clone();
    let shutdown_command = attach_command.clone();
    DispatchOutcome::Deferred(
        PendingResponse::polling(
        request_id,
        session_id,
        attach_command,
        Box::new(move |_| {
            let rx = poll_rx
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match rx.try_recv() {
                Ok(event) => offloaded_edit_response(&poll_request_id, &poll_command, Ok(event)),
                Err(mpsc::TryRecvError::Empty) => None,
                Err(mpsc::TryRecvError::Disconnected) => {
                    offloaded_edit_response(&poll_request_id, &poll_command, Err(mpsc::RecvError))
                }
            }
        }),
    )
        .with_validation_barrier()
        // The file is already written; cancelling the checker would only hide
        // its result, so the edit is not cancellable once deferred.
        // At shutdown, wait for the checker (bounded by
        // `type_checker_timeout_secs`) so the client still receives the real
        // edit result instead of a cancellation for a write that happened.
        .with_shutdown(Box::new(move |_| {
            let rx = rx.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            loop {
                if let Some(response) =
                    offloaded_edit_response(&shutdown_request_id, &shutdown_command, rx.recv())
                {
                    return response;
                }
            }
        })),
    )
}
