//! Connection close, fatal teardown, and bounded module-exit cleanup.

use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModuleLoopExit {
    /// The daemon asked us to stop (channel-0 Goodbye). Exit 0 is correct:
    /// the supervisor treats a clean exit as "stopped on request".
    Graceful,
    /// The connection ended without a Goodbye. Indexes still flush, but the
    /// process must exit non-zero so the supervisor restarts it.
    ConnectionLost,
    /// An actor went fatal (worker panic on a mutating job) and the loop tore
    /// the module down. Index flushes are skipped because the state that
    /// panicked cannot be trusted, and the process exits non-zero for the
    /// same reason as `ConnectionLost`.
    SkipSearchFlush,
}

/// Cap on stopping the async runtime once LSP shutdown is done (see the call
/// site in `run_subc_mode_inner`).
pub(super) const EXIT_RUNTIME_SHUTDOWN_WAIT: Duration = Duration::from_millis(100);

/// How long the process may take, after the async runtime has stopped, to
/// flush its durable log, close the native ONNX Runtime gate and exit. Index
/// persistence and LSP teardown precede this tail; together they must fit the
/// two-second drain-to-exit ceiling (`EXIT_BUDGET_AFTER_DRAIN`). Reserving only
/// a short tail leaves most of that ceiling for the independent shutdown work.
pub const EXIT_TAIL_BUDGET: Duration = Duration::from_millis(250);

/// Least time the final durable-log flush gets even when the tail budget is
/// already spent: the lines explaining the exit are worth a short wait.
const EXIT_LOG_FLUSH_FLOOR: Duration = Duration::from_millis(50);

pub(super) static EXIT_STARTED: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
pub(super) static EXIT_TAIL_DEADLINE: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();

/// Time since the module loop ended, for the `subc exit phase=` lines that
/// `main` writes after [`run_subc_mode`] returns. Zero before the exit starts.
pub fn exit_elapsed() -> Duration {
    EXIT_STARTED
        .get()
        .map(Instant::elapsed)
        .unwrap_or(Duration::ZERO)
}

/// What remains of [`EXIT_TAIL_BUDGET`] for a step of the process exit.
/// Zero when the budget is spent; the full budget if the exit tail has not
/// started (a caller outside the subc exit path).
pub fn exit_tail_remaining() -> Duration {
    EXIT_TAIL_DEADLINE
        .get()
        .map(|deadline| deadline.saturating_duration_since(Instant::now()))
        .unwrap_or(EXIT_TAIL_BUDGET)
}

/// How long the final durable-log flush of a subc exit may wait: what is left
/// of the tail budget, but never less than a short floor.
pub fn exit_log_flush_wait() -> Duration {
    exit_tail_remaining().max(EXIT_LOG_FLUSH_FLOOR)
}

/// Maps how the module loop ended onto the process outcome the supervisor
/// reads. Only a daemon-requested stop may exit 0: the supervisor never
/// respawns a clean exit, so every other ending must surface as an error.
pub(super) fn module_loop_exit_result(exit: ModuleLoopExit) -> Result<(), SubcError> {
    match exit {
        ModuleLoopExit::Graceful => Ok(()),
        ModuleLoopExit::ConnectionLost => Err(SubcError::ConnectionLost),
        ModuleLoopExit::SkipSearchFlush => Err(SubcError::ActorFatal),
    }
}

/// Records a fatal panic response in the module log before the teardown it
/// triggers. The panic text otherwise lives only in the error frame sent to
/// the caller, which leaves the crash undiagnosable from the host afterwards.
pub(super) fn note_fatal_panic_response(response: &Response) -> bool {
    let fatal = response_is_fatal_panic(response);
    if fatal {
        tracing::error!(
            request_id = %response.id,
            error = %response
                .data
                .get("message")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("(no message)"),
            "subc request returned a fatal panic response; tearing the module down"
        );
    }
    fatal
}

/// Record phase boundaries for process-level shutdown tests without relying on
/// log timestamps, which are rounded and intended for diagnostics.
#[cfg(debug_assertions)]
pub(super) fn record_exit_phase_event(phase: &str, boundary: &str) {
    use std::io::Write;

    let Some(path) = std::env::var_os("AFT_TEST_EXIT_PHASE_EVENTS") else {
        return;
    };
    if let Ok(mut events) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(events, "{phase}:{boundary}");
    }
}

#[cfg(not(debug_assertions))]
#[inline]
pub(super) fn record_exit_phase_event(_phase: &str, _boundary: &str) {}

/// Longest teardown waits, after the module's last frame and half-close, for
/// the daemon to close its side of the connection.
pub(super) const DAEMON_CLOSE_WAIT: Duration = Duration::from_millis(250);

/// How the daemon connection ended at teardown.
pub(super) struct ConnectionClose {
    /// The writer task's result: every queued frame written and the write
    /// side half-closed, or why not.
    pub(super) writer: Result<(), SubcError>,
    /// True when the daemon closed its side (or the connection failed) before
    /// the socket was dropped, so no unread input was left behind.
    pub(super) input_ended: bool,
}

/// Ends the daemon connection once the module loop is done with it.
///
/// Closing a TCP socket that still holds unread input makes Windows and Linux
/// send a reset instead of FIN. A reset discards whatever the daemon has not
/// yet read on Windows, and on Linux whatever this side has not yet sent, so
/// the last responses and terminal frames would be lost. The order here keeps
/// the close graceful: write every queued frame, half-close the write side so
/// the daemon sees EOF, then keep consuming input until the daemon closes its
/// side, bounded by [`DAEMON_CLOSE_WAIT`]. Every writer sender must already be
/// dropped so the writer task can finish.
pub(super) async fn close_daemon_connection(
    reader_rx: mpsc::Receiver<Result<DecodedFrame, SubcError>>,
    mut reader_task: JoinHandle<()>,
    writer_task: JoinHandle<Result<(), subc_transport::FrameIoError>>,
) -> ConnectionClose {
    // With the receiver gone the reader stops forwarding frames and only
    // discards input (see `spawn_reader_task`).
    drop(reader_rx);
    let writer = finish_writer_task(writer_task).await;
    let input_ended = match tokio::time::timeout(DAEMON_CLOSE_WAIT, &mut reader_task).await {
        Ok(_) => true,
        Err(_) => {
            log::info!(
                "subc attach: daemon kept the connection open {}ms after the module's last frame; closing",
                DAEMON_CLOSE_WAIT.as_millis()
            );
            reader_task.abort();
            let _ = reader_task.await;
            false
        }
    };
    ConnectionClose {
        writer,
        input_ended,
    }
}

pub(super) async fn signal_fatal_teardown(
    tx: &WriterSender,
    route: Option<RouteChannel>,
    ver: u8,
    corr: u64,
    shutdown: &Arc<Notify>,
    metrics: &DispatchPathMetrics,
) {
    if let Some(route) = route {
        if let Ok(frame) = build_goodbye_frame(ver, route.channel, route.epoch, corr) {
            if let Err(error) = send_frame(tx, metrics, frame).await {
                tracing::warn!(
                    route = %route, code = error.code(), error = %error,
                    "subc failed to queue a route Goodbye after a fatal error"
                );
            }
        }
    }
    if let Ok(frame) = build_goodbye_frame(ver, 0, 0, 0) {
        if let Err(error) = send_frame(tx, metrics, frame).await {
            tracing::warn!(code = error.code(), error = %error, "subc failed to queue the control-channel Goodbye after a fatal error");
        }
    }
    shutdown.notify_one();
}
