use super::*;
use crate::lsp::registry::TeardownMode;
use std::sync::atomic::{AtomicBool, Ordering};

/// Completion flag for a server start running without the manager lock. A
/// second start of the same server waits on it instead of spawning a twin.
#[derive(Default)]
pub(super) struct StartSignal {
    pub(super) finished: std::sync::Mutex<bool>,
    changed: std::sync::Condvar,
    pub(super) completion: parking_lot::Mutex<Option<Result<LspClient, SpawnFailure>>>,
    pub(super) outcome: parking_lot::Mutex<Option<ServerAttemptResult>>,
    pub(super) replay_completion: parking_lot::Mutex<Option<StartupReplayResult>>,
    pub(super) replay_gate: parking_lot::Mutex<()>,
    pub(super) cancelled: AtomicBool,
    pub(super) fallback_instance: parking_lot::Mutex<Option<ServerInstanceId>>,
    pub(super) request_deadline_exceeded: AtomicBool,
    pub(super) initialize_cancellation: Option<Arc<InitializeCancellation>>,
    #[cfg(test)]
    pub(super) replay_hook: parking_lot::Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

impl StartSignal {
    pub(super) fn new(teardown: TeardownMode) -> Self {
        Self {
            initialize_cancellation: (teardown == TeardownMode::DisconnectOnly).then(Arc::default),
            ..Self::default()
        }
    }

    pub(super) fn complete(&self, result: Result<LspClient, SpawnFailure>) {
        let mut completion = self.completion.lock();
        let discarded = if self.cancelled.load(Ordering::Acquire) {
            Some(result)
        } else {
            *completion = Some(result);
            None
        };
        drop(completion);
        if let Some(Err(failure)) = discarded.as_ref() {
            Self::log_cancelled_failure(failure);
        }
        self.finish();
    }

    pub(super) fn cancel(&self) {
        self.cancel_before(None);
    }

    pub(super) fn cancel_before(&self, initialize_cutoff: Option<Instant>) {
        self.cancel_with_client(initialize_cutoff, |client| {
            if let Some(client) = client {
                if self.initialize_cancellation.is_some() {
                    // A ready proxy may finish before the manager takes ownership.
                    std::thread::spawn(move || drop(client));
                } else {
                    drop(client);
                }
            }
        });
    }

    pub(super) fn cancel_and_take_client(&self) -> Option<LspClient> {
        self.cancel_with_client(None, std::convert::identity)
    }

    fn cancel_with_client<T>(
        &self,
        initialize_cutoff: Option<Instant>,
        handle_client: impl FnOnce(Option<LspClient>) -> T,
    ) -> T {
        let _replay = self.replay_gate.lock();
        if let Some(cancellation) = &self.initialize_cancellation {
            cancellation.cancel(initialize_cutoff);
        }
        self.cancelled.store(true, Ordering::Release);
        *self.outcome.lock() = Some(ServerAttemptResult::ProjectClosed);
        let completed = self.completion.lock().take();
        if let Some(Err(failure)) = completed.as_ref() {
            Self::log_cancelled_failure(failure);
        }
        let result = handle_client(completed.and_then(Result::ok));
        self.finish();
        result
    }

    fn log_cancelled_failure(failure: &SpawnFailure) {
        // The manager will not publish a cancelled start. Preserve any stderr
        // already captured from a server that failed its initialize handshake.
        if let SpawnFailure::Initialize { report, .. } = failure {
            slog_info!(
                "{}",
                report.log_line("startup cancelled before publication")
            );
        }
    }

    pub(super) fn finish(&self) {
        *self
            .finished
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
        self.changed.notify_all();
    }

    /// Wait for the start to finish. False when `deadline` passed first.
    pub(super) fn wait_until(&self, deadline: Instant) -> bool {
        let mut finished = self
            .finished
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        loop {
            if *finished {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            finished = self
                .changed
                .wait_timeout(finished, deadline - now)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancelled_start_preserves_failed_initialize_stderr() {
        const MARKER: &str = "fixture server could not initialize";
        for cancel_first in [false, true] {
            let signal = StartSignal::default();
            let failure = Err(SpawnFailure::Initialize {
                instance: ServerInstanceId::next(),
                error: LspError::ServerNotReady("initialize disconnected".into()),
                report: Box::new(ServerExitReport {
                    kind: ServerKind::TypeScript(None),
                    root: PathBuf::from("project"),
                    pid: 123,
                    phase: ServerPhase::Initialize,
                    status: None,
                    killed_by_aft: false,
                    elapsed: Duration::ZERO,
                    command: "typescript-language-server --stdio".into(),
                    stderr_tail: MARKER.into(),
                }),
                durability: FailureDurability::Transient,
            });
            let (_, logs) = crate::logging::capture_log_lines(|| {
                if cancel_first {
                    signal.cancel();
                    signal.complete(failure);
                } else {
                    signal.complete(failure);
                    signal.cancel();
                }
            });
            assert!(signal.completion.lock().is_none());
            assert_eq!(
                logs.iter().filter(|line| line.contains(MARKER)).count(),
                1,
                "failed start report must be logged once (cancel_first={cancel_first}): {logs:?}"
            );
        }
    }
}
