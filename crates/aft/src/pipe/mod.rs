mod request;
#[cfg(unix)]
mod signals;
mod standalone_database_retry;
mod standalone_input;

#[cfg(test)]
mod core_framing_tests;
#[cfg(test)]
mod deferred_semantic_search_tests;
#[cfg(test)]
mod pending_response_tests;
#[cfg(test)]
mod process_tests;
#[cfg(test)]
mod signal_handler_tests;
#[cfg(test)]
mod watcher_filter_tests;

use crate::dispatch::{tool_call_name, Dispatch};
#[cfg(not(unix))]
use crate::signals::install_signal_handler;
use crate::startup::DURABLE_LOG_EXIT_FLUSH;
use aft::bash_background::BgTaskRegistry;
use aft::config::Config;
use aft::context::{App, AppContext};
use aft::log_ctx;
use aft::protocol::{PushFrame, RawRequest, Response};
use aft::response_finalize::{DispatchOutcome, PendingResponses};
use aft::runtime_registry::RuntimeRegistry;
#[cfg(test)]
pub(crate) use request::dispatch_outcome;
use request::{
    cancel_request_target, dispatch_with_pending_admission, duplicate_pending_response,
    duplicate_request_response, is_served_during_pending_validation,
};
#[cfg(unix)]
use signals::install_signal_handler;
use standalone_database_retry::ParkedDatabaseRetry;
use standalone_input::{
    HeldInput, InputBudget, InputFrame, OversizedLine, MAX_HELD_BYTES, MAX_HELD_ITEMS,
    MAX_LINE_BYTES, MAX_RETAINED_BYTES, MAX_RETAINED_ITEMS,
};
use std::collections::VecDeque;
use std::io::{self, Write};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

/// Cap on a request parse error's text in the log. serde's message is normally
/// a short position report, but a type mismatch quotes the offending value.
const PARSE_ERROR_LOG_BYTES: usize = 200;

/// Serve the standalone NDJSON protocol on the process's stdin and stdout.
/// The caller performs process-wide startup before handing over the dispatcher.
pub(crate) fn run(dispatch: Dispatch) {
    let app = App::default_shared();
    let ctx = Arc::new(AppContext::from_app(Arc::clone(&app), Config::default()));
    aft::config_live::reload_file_history(
        &ctx,
        aft::subc_config::startup_cortexkit_user_config_path(),
    );
    // Same catalog as in subc mode, written before the first request.
    aft_engine::engram_catalog::refresh_catalog(&ctx.storage_dir());
    ctx.set_daemonless_query_mode(true);
    ctx.defer_database_retry_at_transport();
    let registry = RuntimeRegistry::standalone(app, ctx);
    // Signal shutdown must detach jobs from every runtime in the registry.
    {
        let bg_registries = signal_bg_registries(&registry);
        let lsp_children = registry.app().lsp_child_registry();
        install_signal_handler(bg_registries, lsp_children);
    }

    // Each actor's compressor captures its own filter registry and flag.
    for runtime in registry.iter() {
        install_bash_compressor(runtime);
    }

    // All runtimes share stdout so responses and push frames never interleave.
    let stdout_writer = registry.current().stdout_writer();
    let shutdown_requested = Arc::new(AtomicBool::new(false));
    let shutdown_from_push = Arc::clone(&shutdown_requested);
    registry
        .current()
        .set_progress_sender(Some(Arc::new(Box::new(move |frame: PushFrame| {
            let Ok(mut writer) = stdout_writer.lock() else {
                tracing::error!("stdout push frame lock poisoned; shutting down bridge");
                shutdown_from_push.store(true, Ordering::SeqCst);
                return;
            };
            write_push_frame_or_request_shutdown(&mut *writer, &frame, &shutdown_from_push);
        }))));

    // Stdin is read by a dedicated thread that forwards lines through a
    // channel. The main thread does recv_timeout so it wakes periodically
    // even when no agent traffic is arriving — that periodic wake runs
    // the drain_* functions so background-build channel events (e.g.
    // SemanticIndexEvent::Ready) get processed and their status_changed
    // push frames emitted. Without the wake, the sidebar can stay stuck
    // on "loading" indefinitely until the next request happens to arrive.
    //
    // A deferred request's worker also wakes this loop through
    // `deferred_wake_rx` once its response is ready, so the response is written
    // straight away. The pending poll interval below is only a fallback for
    // deferred responses whose producers do not send that wake.
    const DRAIN_INTERVAL: Duration = Duration::from_millis(250);
    let pending_poll_interval = standalone_pending_poll_interval();
    let mut pending = PendingResponses::default();
    let mut database_retry: Option<ParkedDatabaseRetry> = None;
    let mut configure_maintenance = aft::runtime_drain::StandaloneConfigureMaintenance::default();
    let mut queued_lines = VecDeque::new();
    let input_budget = InputBudget::new(MAX_RETAINED_BYTES, MAX_RETAINED_ITEMS);
    let reader_budget = Arc::clone(&input_budget);
    let (line_tx, line_rx) = crossbeam_channel::bounded::<InputFrame>(MAX_RETAINED_ITEMS);
    let (deferred_wake_tx, deferred_wake_rx) = crossbeam_channel::bounded::<()>(1);
    // Holding a sender here keeps the wake channel connected for the whole
    // loop even if the process-wide slot was already taken, so waiting on it
    // can never spin on a disconnected receiver.
    let _deferred_wake_keepalive = deferred_wake_tx.clone();
    let _ = DEFERRED_RESPONSE_WAKER.set(deferred_wake_tx);
    let mut graceful_stdin_shutdown = false;
    // While an edit waits on its type checker (see
    // `dispatch_with_offloaded_validation`), `validation_gate` holds that
    // edit's request id. Only `is_served_during_pending_validation` commands
    // are answered meanwhile; everything else is parked in `held_lines`, in
    // arrival order, and replayed ahead of newer input once the edit's response
    // has been written. This keeps file mutations strictly serialized: a second
    // edit of the same file cannot start until the first one has finished.
    let mut validation_gate: Option<String> = None;
    let mut held_lines = HeldInput::new(MAX_HELD_BYTES, MAX_HELD_ITEMS);
    const VALIDATION_GATE_POLL_INTERVAL: Duration = DRAIN_INTERVAL;
    thread::spawn(move || {
        let stdin = io::stdin();
        let mut reader = stdin.lock();
        loop {
            let (result, fatal) =
                match standalone_input::read_bounded_line(&mut reader, MAX_LINE_BYTES) {
                    Ok(Some(line)) => (line.result, false),
                    Ok(None) => break,
                    Err(error) => (Err(error), true),
                };
            let Some(frame) = reader_budget.admit(result) else {
                break;
            };
            if line_tx.send(frame).is_err() || fatal {
                break;
            }
        }
    });

    #[cfg(debug_assertions)]
    if let Some(count) = std::env::var("AFT_TEST_STANDALONE_INITIAL_REQUEST_COUNT")
        .ok()
        .and_then(|raw| raw.parse::<usize>().ok())
    {
        // Queue the fixture's entire initial burst before configure can start
        // maintenance, rather than guessing when the stdin reader is scheduled.
        for _ in 0..count {
            match line_rx.recv() {
                Ok(line) => queued_lines.push_back(line),
                Err(_) => break,
            }
        }
    }

    loop {
        if shutdown_requested.load(Ordering::SeqCst) {
            break;
        }

        if validation_gate
            .as_deref()
            .is_some_and(|request_id| !pending.contains(request_id))
        {
            validation_gate = None;
            while let Some(line) = held_lines.pop_back() {
                queued_lines.push_front(line);
            }
        }
        let gated = validation_gate.is_some();

        let configure_pending = configure_maintenance.has_pending(registry.current());
        let recv_timeout = if gated {
            VALIDATION_GATE_POLL_INTERVAL
        } else if configure_pending {
            Duration::from_millis(100)
        } else if pending.is_empty() {
            DRAIN_INTERVAL
        } else {
            pending_poll_interval
        };
        let mut retry_epoch = None;
        let line_frame = if !gated
            && database_retry
                .as_ref()
                .is_some_and(|retry| retry.ready(registry.current()))
        {
            let retry = database_retry.take().unwrap();
            retry_epoch = Some(retry.epoch);
            retry.frame
        } else if let Some(result) = queued_lines.pop_front() {
            result
        } else {
            match wait_for_loop_input(&line_rx, &deferred_wake_rx, recv_timeout) {
                LoopInput::Line(result) => result,
                LoopInput::DeferredResponseReady => {
                    // A deferred worker finished: write its response now
                    // instead of at the next poll. Runtime drains keep their
                    // own schedule (the timeout branches below).
                    if let Err(e) = write_ready_pending(registry.current(), &mut pending) {
                        tracing::error!(code = ?e.kind(), error = %e, "writing to stdout failed");
                        break;
                    }
                    continue;
                }
                LoopInput::Timeout if gated => {
                    // Runtime drains stay paused while the edit finishes,
                    // exactly as they were while an edit ran inline; only the
                    // edit's own deferred response is polled.
                    if let Err(e) = write_ready_pending(registry.current(), &mut pending) {
                        tracing::error!(code = ?e.kind(), error = %e, "writing to stdout failed");
                        break;
                    }
                    continue;
                }
                LoopInput::Disconnected if gated => {
                    // Stdin closed with requests still held behind the edit:
                    // finish the edit and replay them before shutting down.
                    let _ = deferred_wake_rx.recv_timeout(VALIDATION_GATE_POLL_INTERVAL);
                    if let Err(e) = write_ready_pending(registry.current(), &mut pending) {
                        tracing::error!(code = ?e.kind(), error = %e, "writing to stdout failed");
                        break;
                    }
                    continue;
                }
                LoopInput::Timeout => {
                    // Periodic drain so push frames flow even without requests.
                    // The request-critical configure prefix runs before a cooperative
                    // suffix step; storage-wide sweeps run on separate threads.
                    let mut collect_queued = || collect_queued_lines(&line_rx, &mut queued_lines);
                    if let Err(e) = drain_runtime_events_and_write_pending_cooperatively(
                        &registry,
                        &mut pending,
                        &mut configure_maintenance,
                        &mut collect_queued,
                    ) {
                        tracing::error!(code = ?e.kind(), error = %e, "writing to stdout failed");
                        break;
                    }
                    #[cfg(any(target_os = "macos", target_os = "linux"))]
                    {
                        let now = std::time::Instant::now();
                        let _ = aft::memory::spawn_allocator_slack_relief_if_due(now);
                    }
                    if shutdown_requested.load(Ordering::SeqCst) {
                        break;
                    }
                    continue;
                }
                LoopInput::Disconnected => {
                    // Report why the bridge is exiting before logging the
                    // individual shutdown phases below.
                    tracing::info!("stdin closed, shutting down");
                    graceful_stdin_shutdown = true;
                    break;
                }
            }
        };

        let line = match &line_frame.result {
            Ok(l) => l,
            Err(e) => {
                if let Some(response) = recoverable_stdin_error(e) {
                    if let Err(error) = write_response(registry.current(), &response) {
                        tracing::error!(code = ?error.kind(), error = %error, "writing to stdout failed");
                        break;
                    }
                    continue;
                }
                tracing::error!(code = ?e.kind(), error = %e, "reading from stdin failed");
                break;
            }
        };

        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let mut shutdown_after_response = false;
        let mut progress_request_id = None;
        let response = match parse_transport_request(trimmed) {
            Ok((req, handles_progress)) => {
                if database_retry
                    .as_ref()
                    .is_some_and(|retry| retry.id == req.id)
                {
                    Some(duplicate_request_response(&req.id))
                } else if let Some(response) = duplicate_pending_response(&req, &pending) {
                    Some(response)
                } else if retry_epoch
                    .is_some_and(|epoch| epoch != registry.current().database_open_epoch())
                {
                    Some(AppContext::database_initializing_refusal(&req.id))
                } else if req.command == "cancel_request"
                    && database_retry
                        .as_ref()
                        .is_some_and(|retry| cancel_request_target(&req) == Some(retry.id.as_str()))
                {
                    let terminal = database_retry.take().unwrap().cancelled();
                    if let Err(error) = write_response(registry.current(), &terminal) {
                        tracing::error!(code = ?error.kind(), error = %error, "writing to stdout failed");
                        break;
                    }
                    Some(Response::success(
                        &req.id,
                        serde_json::json!({
                            "cancelled": true,
                            "request_id": terminal.id,
                        }),
                    ))
                } else {
                    if gated && !is_served_during_pending_validation(&req.command) {
                        if let Err(_refused) = held_lines.push(line_frame) {
                            if let Err(error) = write_response(
                                registry.current(),
                                &input_queue_full_response(&req.id),
                            ) {
                                tracing::error!(code = ?error.kind(), error = %error, "writing to stdout failed");
                                break;
                            }
                        }
                        continue;
                    }
                    if !gated {
                        // The first request after each configure waits for the request-critical
                        // prefix. The remaining project-runtime and indexing work stays
                        // cooperative, so even ping runs before another suffix unit.
                        configure_maintenance.drain_prefix(registry.current());
                        if configure_maintenance.has_pending(registry.current()) {
                            aft::runtime_drain::note_configure_maintenance_yield(
                                queued_lines.len() + 1,
                            );
                        }
                        // Install any completed search index before applying watcher changes.
                        // These bounded, non-blocking drains let each request use the freshest
                        // available index without waiting for configure maintenance.
                        aft::logging::note_drain_slice();
                        drain_non_configure_runtime_events(&registry);
                    }
                    let request_id = req.id.clone();
                    let session_id = req.session().to_string();
                    let command = req.command.clone();
                    let attach_command = attach_command_for_request(&req);
                    // Standalone requests share one selected runtime. The envelope
                    // has no separate root selector, so do not infer a runtime from
                    // a file path inside an individual tool's arguments.
                    let runtime = registry.current();
                    let log_session = standalone_log_session(&req, runtime);
                    if retry_epoch.is_none()
                        && database_retry.is_none()
                        && runtime.claim_database_runtime_retry(
                            tool_call_name(&req).unwrap_or(&req.command),
                        )
                    {
                        database_retry =
                            Some(ParkedDatabaseRetry::start(&req, line_frame, runtime));
                        continue;
                    }
                    if handles_progress {
                        runtime.record_request_handles_progress(&request_id);
                    }
                    progress_request_id = Some(request_id.clone());
                    runtime.note_request();
                    // Keep the request's configuration snapshot pinned through
                    // standalone response finalization.
                    let _request_pin = runtime.pin_config();
                    let dispatch_result = catch_unwind(AssertUnwindSafe(|| {
                        log_ctx::with_context(log_session, || {
                            dispatch_with_pending_admission(req, runtime, &mut pending, dispatch)
                        })
                    }));
                    match dispatch_result {
                        Ok(DispatchOutcome::Immediate(mut response)) => {
                            aft::response_finalize::finalize_response(
                                &mut response,
                                runtime,
                                &session_id,
                                &attach_command,
                            );
                            Some(response)
                        }
                        Ok(DispatchOutcome::Deferred(pending_response)) => {
                            let gates_on_validation = pending_response.holds_validation_barrier();
                            match pending
                                .register(pending_response.with_admitted_config(runtime.config()))
                            {
                                Ok(()) => {
                                    if gates_on_validation {
                                        validation_gate = Some(request_id.clone());
                                    }
                                    None
                                }
                                Err(rejected) => {
                                    if let Some(cancellation) = rejected.cancellation {
                                        cancellation.request_cancel();
                                    }
                                    Some(duplicate_request_response(&request_id))
                                }
                            }
                        }
                        Err(payload) => {
                            shutdown_after_response = true;
                            Some(dispatch_panic_response(
                                request_id,
                                &command,
                                payload.as_ref(),
                            ))
                        }
                    }
                }
            }
            Err(e) => {
                // Never log the raw line: a malformed request can still carry
                // bash command text, file contents for write/edit, or search
                // queries. Length and a short hash are enough to correlate it
                // with a copy the client kept. The parser error itself is
                // bounded because serde can quote a mistyped value in it.
                let error_text = aft::log_redact::aft_redactor(&e.to_string()).into_owned();
                tracing::error!(
                    code = "parse_error",
                    error = %aft::log_redact::truncate_for_log(&error_text, PARSE_ERROR_LOG_BYTES),
                    input_summary = %aft::log_redact::unlogged_input_summary(trimmed),
                    "bridge refused a malformed request"
                );
                Some(Response::error(
                    parse_error_request_id(trimmed),
                    "parse_error",
                    format!("failed to parse request: {}", e),
                ))
            }
        };

        if let Some(response) = response {
            let result = write_response(registry.current(), &response);
            if let Some(request_id) = progress_request_id {
                registry
                    .current()
                    .clear_request_handles_progress(&request_id);
            }
            if let Err(e) = result {
                tracing::error!(code = ?e.kind(), error = %e, "writing to stdout failed");
                break;
            }
        }
        let gated = validation_gate.is_some();
        if !gated {
            drain_configure_warning_events_for_registry(&registry);
        }
        if let Err(e) = write_ready_pending(registry.current(), &mut pending) {
            tracing::error!(code = ?e.kind(), error = %e, "writing to stdout failed");
            break;
        }
        if shutdown_after_response || shutdown_requested.load(Ordering::SeqCst) {
            break;
        }
        if gated {
            // Background work resumes once the edit's response is written.
            continue;
        }

        // One suffix unit per served request, whether or not more requests are
        // queued. Yielding only on idle gaps starves the suffix under a steady
        // request stream: an agent polling right after configure never left
        // the 100 ms silence the idle branch waits for, so the project watcher
        // (a suffix unit) never started and ignore-rule changes went unseen.
        // Units are bounded by construction, and the cost lands after the
        // response is written, so the served request's latency is unchanged.
        if configure_maintenance.has_pending(registry.current()) {
            configure_maintenance.drain_one(registry.current());
        }
        let queued = collect_queued_lines(&line_rx, &mut queued_lines);
        if queued > 0 {
            if configure_maintenance.has_pending(registry.current()) {
                aft::runtime_drain::note_configure_maintenance_yield(queued);
            }
        } else {
            drain_non_configure_runtime_events(&registry);
        }
    }

    input_budget.close();
    let shutdown_started = Instant::now();
    aft_engine::shutdown_lsp_install_processes_at_exit();
    aft::slog_info!(
        "shutdown phase=begin graceful_stdin={}",
        graceful_stdin_shutdown
    );
    if let Some(retry) = database_retry {
        if let Err(error) = write_response(registry.current(), &retry.cancelled()) {
            tracing::error!(code = ?error.kind(), error = %error, "writing a shutdown response to stdout failed");
        }
    }
    pending.drain_on_shutdown_delivering(registry.current(), |mut resolved| {
        aft::response_finalize::finalize_response(
            &mut resolved.response,
            registry.current(),
            &resolved.session_id,
            &resolved.attach_command,
        );
        if let Err(error) = write_response(registry.current(), &resolved.response) {
            tracing::error!(code = ?error.kind(), error = %error, "writing a shutdown response to stdout failed");
        }
        registry
            .current()
            .clear_request_handles_progress(&resolved.response.id);
    });
    aft::slog_info!("shutdown phase=pending_responses_drained");
    aft::slog_info!("shutdown phase=runtime_cleanup_start");
    let mut clients = Vec::new();
    for runtime in registry.iter() {
        runtime.provisional_identity_retry().shutdown();
        clients.extend(runtime.lsp().take_all_clients());
        runtime.bash_background().detach();
    }
    aft::lsp::manager::LspManager::shutdown_at_process_exit(
        clients,
        registry.app().lsp_child_registry(),
    );
    aft::slog_info!("shutdown phase=runtime_cleanup_done");
    aft::slog_info!(
        "shutdown phase=complete elapsed_ms={}",
        shutdown_started.elapsed().as_millis()
    );
    aft::logging::flush_durable_log(DURABLE_LOG_EXIT_FLUSH);
    // A detached semantic worker may still be inside ONNX Runtime (creating its
    // environment, loading the model, or embedding). Returning from main would
    // run ORT's C++ static destructors underneath it and crash at exit, so wait
    // for that native work to finish, or skip native teardown if it will not.
    aft::ort_lifecycle::quiesce_before_return(0);
}

#[cfg(test)]
fn drain_runtime_events(registry: &RuntimeRegistry) {
    for runtime in registry.iter() {
        aft::runtime_drain::drain_deferred_configure_maintenance(runtime);
        aft::runtime_drain::drain_configure_warning_events(runtime);
        aft::config_live::drain_config_reload(runtime);
        aft::runtime_drain::drain_inspect_events(runtime);
        aft::runtime_drain::drain_watcher_events(runtime);
        aft::runtime_drain::drain_lsp_events(runtime);
        aft::runtime_drain::shutdown_idle_lsp(runtime);
    }
    aft::logging::perf_tick::<AppContext>(None);
}

fn drain_runtime_events_cooperatively(
    registry: &RuntimeRegistry,
    configure: &mut aft::runtime_drain::StandaloneConfigureMaintenance,
    queued_requests: &mut impl FnMut() -> usize,
) {
    // Standalone mode keeps this progress state with its runtime so deferred
    // configure work resumes at the next step.
    let runtime = registry.current();
    if configure.has_pending(runtime) {
        configure.drain_prefix(runtime);
        let has_more = configure.has_pending(runtime) && configure.drain_one(runtime);
        let queued = queued_requests();
        if queued > 0 && has_more {
            aft::runtime_drain::note_configure_maintenance_yield(queued);
        }
        if has_more || queued > 0 {
            return;
        }
    }

    drain_non_configure_runtime_events(registry);
}

fn drain_non_configure_runtime_events(registry: &RuntimeRegistry) {
    let runtime = registry.current();
    aft::runtime_drain::follow_configure_with_data_layer(runtime);
    // Advance build channels before watcher deltas, then diagnostics.
    aft::runtime_drain::drain_configure_warning_events(runtime);
    aft::config_live::drain_config_reload(runtime);
    aft::runtime_drain::drain_inspect_events(runtime);
    aft::runtime_drain::drain_watcher_events(runtime);
    aft::runtime_drain::drain_on_demand_callgraph_build(runtime);
    aft::runtime_drain::drain_lsp_events(runtime);
    aft::runtime_drain::shutdown_idle_lsp(runtime);
    aft::logging::perf_tick::<AppContext>(None);
    aft::runtime_drain::spawn_standalone_log_maintenance();
    let maintenance_db = runtime.database_for_background_observation();
    aft::db::write_ledger::maybe_spawn_fold(maintenance_db.clone());
    aft::stale_storage::maybe_spawn(maintenance_db.clone(), || Some(vec![runtime.config()]));
    aft::bash_background::persistence::retention::maybe_spawn_retention(maintenance_db, || {
        Some(signal_bg_registries(registry))
    });
}

/// Default interval at which the standalone loop polls deferred responses that
/// did not wake it.
const PENDING_POLL_INTERVAL: Duration = Duration::from_millis(100);

fn standalone_pending_poll_interval() -> Duration {
    // Test seam: stretching the fallback poll lets a test prove that a deferred
    // response is written because its worker woke the loop, not because the
    // poll came round.
    std::env::var("AFT_TEST_PENDING_POLL_INTERVAL_MS")
        .ok()
        .and_then(|raw| raw.parse::<u64>().ok())
        .map(Duration::from_millis)
        .unwrap_or(PENDING_POLL_INTERVAL)
}

/// Wakes the standalone loop when a deferred worker has its response ready.
/// When the loop is not running, waking is a no-op.
static DEFERRED_RESPONSE_WAKER: std::sync::OnceLock<crossbeam_channel::Sender<()>> =
    std::sync::OnceLock::new();

fn wake_standalone_loop_for_deferred_response() {
    if let Some(waker) = DEFERRED_RESPONSE_WAKER.get() {
        // A full slot already holds an unread wake, and one wake makes the
        // loop poll every pending response, so dropping this one loses nothing.
        let _ = waker.try_send(());
    }
}

/// What the standalone loop woke up for.
enum LoopInput {
    /// A line read from stdin.
    Line(InputFrame),
    /// A deferred worker finished and its response can be written.
    DeferredResponseReady,
    /// Nothing arrived within the wait; time for periodic work.
    Timeout,
    /// Stdin closed and every line it produced has been received.
    Disconnected,
}

fn wait_for_loop_input(
    line_rx: &crossbeam_channel::Receiver<InputFrame>,
    deferred_wake_rx: &crossbeam_channel::Receiver<()>,
    timeout: Duration,
) -> LoopInput {
    crossbeam_channel::select! {
        recv(line_rx) -> line => match line {
            Ok(line) => LoopInput::Line(line),
            Err(_) => LoopInput::Disconnected,
        },
        recv(deferred_wake_rx) -> _ => LoopInput::DeferredResponseReady,
        default(timeout) => LoopInput::Timeout,
    }
}

fn collect_queued_lines(
    line_rx: &crossbeam_channel::Receiver<InputFrame>,
    queued_lines: &mut VecDeque<InputFrame>,
) -> usize {
    while let Ok(line) = line_rx.try_recv() {
        queued_lines.push_back(line);
    }
    queued_lines.len()
}

fn drain_runtime_events_and_write_pending_cooperatively(
    registry: &RuntimeRegistry,
    pending: &mut PendingResponses,
    configure: &mut aft::runtime_drain::StandaloneConfigureMaintenance,
    queued_requests: &mut impl FnMut() -> usize,
) -> io::Result<usize> {
    let ctx = registry.current();
    let mut written = write_ready_pending(ctx, pending)?;
    drain_runtime_events_cooperatively(registry, configure, queued_requests);
    written += write_ready_pending(ctx, pending)?;
    Ok(written)
}

fn write_ready_pending(ctx: &AppContext, pending: &mut PendingResponses) -> io::Result<usize> {
    finalize_ready_pending(ctx, pending, |response| write_response(ctx, response))
}

#[cfg(test)]
fn drain_runtime_events_and_write_pending_to_writer(
    registry: &RuntimeRegistry,
    pending: &mut PendingResponses,
    writer: &mut impl Write,
) -> io::Result<usize> {
    let ctx = registry.current();
    let mut written = write_ready_pending_to_writer(ctx, pending, writer)?;
    drain_runtime_events(registry);
    written += write_ready_pending_to_writer(ctx, pending, writer)?;
    Ok(written)
}

#[cfg(test)]
fn write_ready_pending_to_writer(
    ctx: &AppContext,
    pending: &mut PendingResponses,
    writer: &mut impl Write,
) -> io::Result<usize> {
    finalize_ready_pending(ctx, pending, |response| {
        write_response_to_writer(writer, response)
    })
}

fn finalize_ready_pending(
    ctx: &AppContext,
    pending: &mut PendingResponses,
    mut write: impl FnMut(&Response) -> io::Result<()>,
) -> io::Result<usize> {
    pending.poll_ready_with(ctx, |mut resolved| {
        aft::response_finalize::finalize_response(
            &mut resolved.response,
            ctx,
            &resolved.session_id,
            &resolved.attach_command,
        );
        let result = write(&resolved.response);
        ctx.clear_request_handles_progress(&resolved.response.id);
        result
    })
}

fn drain_configure_warning_events_for_registry(registry: &RuntimeRegistry) {
    for runtime in registry.iter() {
        aft::runtime_drain::drain_configure_warning_events(runtime);
    }
}

fn signal_bg_registries(registry: &RuntimeRegistry) -> Vec<BgTaskRegistry> {
    registry
        .iter()
        .map(|runtime| runtime.bash_background().clone())
        .collect()
}

fn install_bash_compressor(runtime: &AppContext) {
    // Install bash output-compression closure on the BgTaskRegistry. The
    // closure captures the shared filter-registry handle and the shared
    // compress-flag (atomic) so the watchdog thread can compress without
    // touching the rest of AppContext. The flag is updated from `configure`
    // when `experimental.bash.compress` changes; the filter registry is
    // updated when `reset_filter_registry` is called.
    let filter_registry_handle = runtime.shared_filter_registry();
    let compress_flag = runtime.bash_compress_flag();
    runtime.bash_background().set_compressor_with_exit_code(
        move |command: &str, output: String, exit_code: Option<i64>| {
            if !compress_flag.load(std::sync::atomic::Ordering::Relaxed) {
                return aft_compress::compress::CompressionResult::new(output);
            }
            let registry_guard = match filter_registry_handle.read() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            aft_compress::compress::compress_with_registry_exit_code(
                command,
                &output,
                exit_code,
                &registry_guard,
            )
        },
    );
}

fn write_push_frame_or_request_shutdown(
    writer: &mut impl Write,
    frame: &PushFrame,
    shutdown_requested: &AtomicBool,
) {
    if let Err(error) = write_push_frame(writer, frame) {
        tracing::error!(
            code = ?error.kind(),
            error = %error,
            "writing a push frame failed; shutting down the bridge"
        );
        shutdown_requested.store(true, Ordering::SeqCst);
    }
}

fn dispatch_panic_response(
    request_id: impl Into<String>,
    command: &str,
    payload: &(dyn std::any::Any + Send),
) -> Response {
    let panic_message = panic_payload_message(payload);
    tracing::error!(
        command = command,
        error = %panic_message,
        "bridge command panicked; shutting down the bridge"
    );
    Response::error(
        request_id,
        "internal_error",
        format!("command '{command}' panicked: {panic_message}"),
    )
}

fn panic_payload_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(message) = payload.downcast_ref::<&'static str>() {
        (*message).to_string()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "unknown panic payload".to_string()
    }
}

fn attach_command_for_request(req: &RawRequest) -> String {
    if req.command == "tool_call" {
        req.params
            .get("name")
            .and_then(|value| value.as_str())
            .unwrap_or("tool_call")
            .to_string()
    } else {
        req.command.clone()
    }
}

fn standalone_log_session(req: &RawRequest, ctx: &AppContext) -> Option<log_ctx::SessionContext> {
    let session = req.session_id.clone()?;
    // A standalone client configures its own harness; tool arguments are not
    // an identity source, and requests before configure may not have one.
    let harness = if req.command == "configure" {
        req.params
            .get("harness")
            .and_then(serde_json::Value::as_str)
            .and_then(|label| label.parse::<aft_base::harness::Harness>().ok())
    } else {
        ctx.config().harness.clone()
    };
    let issuer = harness.map(|harness| harness.wire_label());
    Some(log_ctx::SessionContext::new(session, issuer.as_deref()))
}

fn write_response(ctx: &AppContext, response: &Response) -> io::Result<()> {
    let stdout_writer = ctx.stdout_writer();
    let mut writer = stdout_writer
        .lock()
        .map_err(|_| io::Error::other("stdout writer lock poisoned"))?;
    write_response_to_writer(&mut *writer, response)
}

fn write_response_to_writer(writer: &mut impl Write, response: &Response) -> io::Result<()> {
    // A serialization failure must not leave a prefix before the next NDJSON frame.
    let bytes = serde_json::to_vec(response)?;
    writer.write_all(&bytes)?;
    writer.write_all(b"\n")?;
    writer.flush()?;
    if let Some(text) = response
        .data
        .get("text")
        .and_then(serde_json::Value::as_str)
    {
        response.notices.acknowledge_written_text(text);
    }
    Ok(())
}

fn parse_transport_request(line: &str) -> serde_json::Result<(RawRequest, bool)> {
    let mut raw: serde_json::Value = serde_json::from_str(line)?;
    let handles_progress = raw
        .as_object_mut()
        .and_then(|body| body.remove("handles_progress"))
        .map(serde_json::from_value::<bool>)
        .transpose()?
        .unwrap_or(false);
    serde_json::from_value(raw).map(|req| (req, handles_progress))
}

fn parse_error_request_id(line: &str) -> String {
    serde_json::from_str::<serde_json::Value>(line)
        .ok()
        .and_then(|value| value.get("id")?.as_str().map(str::to_owned))
        .unwrap_or_else(|| "_parse_error".to_string())
}

fn recoverable_stdin_error(error: &io::Error) -> Option<Response> {
    if let Some(oversized) = error
        .get_ref()
        .and_then(|cause| cause.downcast_ref::<OversizedLine>())
    {
        return Some(Response::error(
            "_parse_error",
            "request_too_large",
            oversized.to_string(),
        ));
    }
    // The bounded reader drains the invalid line before admitting the next frame.
    (error.kind() == io::ErrorKind::InvalidData)
        .then(|| Response::error("_parse_error", "parse_error", "request is not valid UTF-8"))
}

fn input_queue_full_response(id: &str) -> Response {
    Response::error(
        id,
        "request_queue_full",
        "request queue is full while validation is pending; retry after the current edit finishes",
    )
}

fn write_push_frame(writer: &mut impl Write, frame: &PushFrame) -> io::Result<()> {
    serde_json::to_writer(&mut *writer, frame)?;
    writer.write_all(b"\n")?;
    writer.flush()?;
    Ok(())
}
