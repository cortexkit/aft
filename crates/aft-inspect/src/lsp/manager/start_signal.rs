use super::*;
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
        if !self.cancelled.load(Ordering::Acquire) {
            *completion = Some(result);
        }
        drop(completion);
        self.finish();
    }

    pub(super) fn cancel(&self) {
        self.cancel_before(None);
    }

    pub(super) fn cancel_before(&self, initialize_cutoff: Option<Instant>) {
        let _replay = self.replay_gate.lock();
        if let Some(cancellation) = &self.initialize_cancellation {
            cancellation.cancel(initialize_cutoff);
        }
        self.cancelled.store(true, Ordering::Release);
        *self.outcome.lock() = Some(ServerAttemptResult::ProjectClosed);
        let completed = self.completion.lock().take();
        if let (Some(_), Some(Ok(client))) = (&self.initialize_cancellation, completed) {
            // Startup may have returned a ready proxy before the manager takes
            // ownership. Reap it off-lock just like an installed client.
            std::thread::spawn(move || drop(client));
        }
        self.finish();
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
