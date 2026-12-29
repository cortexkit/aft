//! What wakes a remote job's output loop besides its stream.
//!
//! A quiet job can stay open for hours, so the loop sleeps until a record
//! arrives or the task's cancel or stop state changes.
//!
//! These changes signal [`ControlChanges`]:
//! - a kill, a session or scope stop, and a cancel requested before the runner
//!   accepted the job (`reserve_remote_cancel`);
//! - an owner's pause (`record_owner_pause_intent`), and settling the runner
//!   cancel that pause owed;
//! - the task ending for any reason (`BgTask::mark_terminal_now`).
//!
//! Three changes need no signal. The loop's own stream reads record job ids,
//! acceptance and the output limit's cancel, and the loop checks the state
//! after every read. Recovery and retries run inside the loop. Detaching the
//! registry drops the whole worker future through `remote_detached`.

use super::*;
use tokio::sync::watch;

/// What the registry knows about the command's end, independent of reply delivery.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub enum CommandEnd {
    #[default]
    Pending,
    Finished,
    Unconfirmed,
}

impl CommandEnd {
    fn of(status: &BgTaskStatus) -> Self {
        match status {
            BgTaskStatus::FateUnknown => Self::Unconfirmed,
            status if status.is_terminal() => Self::Finished,
            _ => Self::Pending,
        }
    }
}

/// Upper bound on how long the loop sleeps without looking at the task, in
/// case some path changes its state without signalling.
const SAFETY_RECHECK: Duration = Duration::from_secs(1);

/// Signals that a task's cancel, stop or terminal state changed. The output
/// loop only needs the wake; waiting step calls also need the terminal value.
#[derive(Default)]
pub(in crate::bash_background::registry) struct ControlChanges(watch::Sender<CommandEnd>);

impl ControlChanges {
    pub(in crate::bash_background::registry) fn for_status(status: &BgTaskStatus) -> Self {
        Self(watch::Sender::new(CommandEnd::of(status)))
    }

    pub(in crate::bash_background::registry) fn signal(&self) {
        self.0.send_modify(|_| {});
    }

    pub(in crate::bash_background::registry) fn command_ended(&self, status: &BgTaskStatus) {
        self.0.send_replace(CommandEnd::of(status));
    }

    pub(in crate::bash_background::registry) fn subscribe(&self) -> watch::Receiver<CommandEnd> {
        self.0.subscribe()
    }
}

/// The output loop's side of [`ControlChanges`].
pub(super) struct ControlWait(watch::Receiver<CommandEnd>);

impl ControlWait {
    pub(super) fn new(changes: &ControlChanges) -> Self {
        Self(changes.0.subscribe())
    }

    /// Call right before reading the task's state: a change made after this
    /// call ends the next [`Self::changed`], even if the read missed it.
    pub(super) async fn begin_check(&mut self, _root: &Path) {
        self.0.borrow_and_update();
        #[cfg(test)]
        seams::draining_gate(_root, seams::DrainingGate::StreamBeforeCheck).await;
    }

    /// Wait for a change since [`Self::begin_check`], for `deadline` (when a
    /// requested cancel stops waiting for a job id), or for the safety recheck.
    pub(super) async fn changed(&mut self, root: &Path, deadline: Option<tokio::time::Instant>) {
        #[cfg(test)]
        seams::draining_gate(root, seams::DrainingGate::StreamBeforeWait).await;
        let deadline = async {
            match deadline {
                Some(deadline) => tokio::time::sleep_until(deadline).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            _ = self.0.changed() => {}
            () = deadline => {}
            () = safety_recheck(root) => {}
        }
    }
}

async fn safety_recheck(_root: &Path) {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(clock) = seams::reattach_clock(_root) {
        let mut ticks = clock.ticks.subscribe();
        let due = clock.now().saturating_add(SAFETY_RECHECK);
        #[cfg(test)]
        clock.stream_waits.send_modify(|waits| *waits += 1);
        let _ = ticks.wait_for(|now| *now >= due).await;
        return;
    }
    tokio::time::sleep(SAFETY_RECHECK).await;
}

impl BgTaskRegistry {
    /// Whether the job should be cancelled, or `None` when its worker should
    /// stop.
    pub(super) fn stream_cancel_requested(
        &self,
        task: &Arc<BgTask>,
    ) -> Result<Option<bool>, String> {
        if self.remote_worker_should_stop(task)? {
            return Ok(None);
        }
        let state = task.state.lock().map_err(|_| "task lock poisoned")?;
        let remote = state.metadata.remote.as_ref();
        Ok(Some(remote.is_some_and(|remote| remote.cancel_requested)))
    }
}

#[cfg(test)]
#[path = "stream_wait_tests.rs"]
mod tests;
