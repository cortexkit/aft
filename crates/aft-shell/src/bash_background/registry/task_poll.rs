//! The watchdog's per-task liveness and exit-marker poll.
use super::*;

impl BgTaskRegistry {
    pub(crate) fn poll_task(&self, task: &Arc<BgTask>) -> Result<(), String> {
        if self.inner.local_secret_masks.output_withheld(&task.task_id) {
            if let Ok(mut state) = task.lock_state() {
                state.metadata.output_withheld = true;
            }
        }
        // Terminal tasks can stay in the watchdog index until their surviving
        // process group has exited and their scratch directory (the command's
        // own temporary directory) is cleaned up. Only cleanup needs retrying;
        // reading their written marker again cannot change the observed outcome.
        if task.is_terminal() {
            super::super::watchdog::record_terminal_marker_skip();
            return Ok(());
        }
        if let Some(reason) = self.memory_limit_exceeded(task) {
            super::super::watchdog::schedule_memory_kill(self, task, reason);
            return Ok(());
        }
        if task
            .lock_state()
            .is_ok_and(|s| s.metadata.remote.is_some() && !s.metadata.local_fallback_started)
        {
            return Ok(());
        }
        if let Ok(state) = task.lock_state() {
            // A PTY kill in flight decides the outcome (it may not be
            // confirmed); finalization waits for it.
            if cfg!(unix)
                && state.kill_in_flight
                && matches!(state.runtime, TaskRuntime::Pty(_))
                && !verified_kill::polling_as_kill()
            {
                return Ok(());
            }
            if let TaskRuntime::Pty(Some(pty)) = &state.runtime {
                // The Windows wrapper can write the marker before the child
                // actually exits. Only the waiter makes it safe to close the
                // pseudoconsole; finalization then waits for output capture.
                if !pty.exit_observed.load(Ordering::SeqCst) {
                    return Ok(());
                }
            }
        }
        #[cfg(unix)]
        {
            // A live child handle is authoritative. Reap it before reading the
            // exit marker, so a long-running command is not finalized (its
            // output files read and closed) while its child still runs.
            let live_child = task
                .lock_state()
                .is_ok_and(|state| matches!(state.runtime, TaskRuntime::Piped(Some(_))));
            if live_child {
                self.reap_child(task);
            }
            let state = task
                .lock_state()
                .map_err(|_| "background task lock poisoned")?;
            match &state.runtime {
                TaskRuntime::Piped(Some(_)) => return Ok(()),
                TaskRuntime::Piped(None)
                    if !state.child_exit_observed
                        && !state.metadata.status.is_terminal()
                        && !state.kill_in_flight =>
                {
                    if !task
                        .adopted_exit
                        .lock()
                        .map_err(|_| "exit observer lock poisoned")?
                        .marker_due(state.metadata.child_pid, Instant::now())
                    {
                        return Ok(());
                    }
                }
                _ => {}
            }
        }
        let polled = match task.exit_marker_probe.lock() {
            Ok(mut probe) => super::super::persistence::poll_exit_marker(&task.paths, &mut probe),
            Err(_) => super::super::persistence::read_exit_marker_with_reason(
                &task.paths,
                super::super::watchdog::MarkerReadReason::PoisonedProbe,
            ),
        };
        // A PTY's waiter can reap the process even when a full disk prevents
        // it from writing its exit marker; its observed outcome then stands.
        let observed = (!matches!(polled, Ok(Some(_)))).then(|| Self::pty_waiter_exit(task));
        let marker = match (polled, observed.flatten()) {
            (Ok(Some(marker)), _) | (_, Some(marker)) => marker,
            (Ok(None), None) => {
                #[cfg(unix)]
                self.reap_adopted_child(task);
                return Ok(());
            }
            (Err(error), None) => {
                #[cfg(unix)]
                self.reap_adopted_child(task);
                return Err(format!("failed to read exit marker: {error}"));
            }
        };
        self.finalize_from_marker(task, marker, None)
    }
}
