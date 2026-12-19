//! Terminal display work that cannot run on the shared exit watchdog.

use super::*;
use std::sync::OnceLock;

#[cfg(test)]
#[path = "display_finish_tests.rs"]
pub(super) mod tests;

struct Job {
    registry: BgTaskRegistry,
    task: Arc<BgTask>,
    emit_frame: bool,
    token_policy: CompletionTokenPolicy,
}

impl Job {
    fn finish(self) {
        if let Err(error) =
            self.registry
                .finish_and_signal_terminal(&self.task, self.emit_frame, self.token_policy)
        {
            crate::slog_warn!(
                "failed to finish background task {} after queueing its display: {error}",
                self.task.task_id
            );
        }
    }
}

struct Queue {
    send: crossbeam_channel::Sender<Job>,
    // Keep the receiver until the worker starts, so a failed thread launch can
    // be retried without losing jobs or rendering inline on the watchdog.
    receiver_to_start: Mutex<Option<crossbeam_channel::Receiver<Job>>>,
}

static QUEUE: OnceLock<Queue> = OnceLock::new();

impl Queue {
    fn new() -> Self {
        // One worker bounds concurrent scans and their memory. The backlog
        // holds only a job per exit, not the capture bytes. Enqueueing must
        // never wait for the worker or drop a task when the worker is busy.
        let (send, receive) = crossbeam_channel::unbounded();
        Self {
            send,
            receiver_to_start: Mutex::new(Some(receive)),
        }
    }

    fn start_if_needed(&self) {
        if self.send.is_empty() {
            return;
        }
        let mut pending = self
            .receiver_to_start
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let Some(receive) = pending.as_ref().cloned() else {
            return;
        };
        match std::thread::Builder::new()
            .name("aft-bash-display".into())
            .spawn(move || {
                for job in receive {
                    // A publication callback must not kill the worker and
                    // strand every task waiting behind it.
                    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| job.finish()))
                        .is_err()
                    {
                        crate::slog_warn!("bash terminal display worker panicked");
                    }
                }
            }) {
            Ok(_) => *pending = None,
            Err(error) => {
                crate::slog_warn!("failed to start bash terminal display worker: {error}")
            }
        }
    }
}

impl BgTaskRegistry {
    pub(crate) fn retry_watchdog_display_worker(&self) {
        if let Some(queue) = QUEUE.get() {
            queue.start_if_needed();
        }
    }

    pub(super) fn defer_watchdog_display(
        &self,
        task: &Arc<BgTask>,
        emit_frame: bool,
        token_policy: CompletionTokenPolicy,
    ) -> bool {
        if super::super::watchdog::current_pass().is_none()
            || !task.lock_state().is_ok_and(|state| {
                state
                    .metadata
                    .display
                    .as_ref()
                    .is_some_and(|display| !display.attempted)
            })
        {
            return false;
        }

        // Keep the display and notice in the same continuation so the notice
        // cannot outrun the display. Direct foreground and reply capture do
        // not use this queue.
        let job = Job {
            registry: self.clone(),
            task: task.clone(),
            emit_frame,
            token_policy,
        };
        let queue = QUEUE.get_or_init(Queue::new);
        queue.send.send(job).unwrap_or_else(|_| {
            unreachable!("terminal display queue keeps its receiver until the worker starts")
        });
        queue.start_if_needed();
        true
    }
}
