//! Terminal state transitions and process drain after the leader exits.

use super::*;

impl BgTaskRegistry {
    /// Check the process group of a task whose terminal state was published by
    /// someone else while this kill was in flight. That publisher saw the kill
    /// still running and skipped the check, which would leave the task without
    /// a list of what survived the kill. Does nothing once a check has started.
    pub(super) fn check_group_after_kill(&self, task: &Arc<BgTask>) {
        let due = task.lock_state().ok().is_some_and(|mut state| {
            let due = state.metadata.status.is_terminal()
                && !state.kill_in_flight
                && !state.descendant_sampling_started
                && (state.metadata.mode == BgMode::Pipes || state.metadata.group_kill_sent);
            if due {
                state.descendant_sampling_started = true;
                state.descendant_sample_pending = true;
            }
            due
        });
        if due {
            #[cfg(test)]
            wait_on_group_sample_gate_for_test(&task.task_id);
            let _ = self.sample_task_process_group(task);
        }
    }

    /// Wait, without holding the task's state lock, for a kill that another
    /// caller has in flight, so this caller also answers with the outcome.
    /// Bounded by the longest a kill should take; past that the caller
    /// answers with whatever state the task is in.
    pub(super) fn await_kill_in_flight(&self, task: &Arc<BgTask>) {
        let _ = task.wait_for_kill_settled(KILL_IN_FLIGHT_WAIT);
    }

    /// Start the normal-exit ConPTY close independently of terminal publication.
    /// Closing can block while conhost flushes, so retain the reader's state and
    /// let subsequent polls (or its completion wake) observe EOF or the deadline.
    #[cfg(any(windows, test, feature = "test-support"))]
    fn poll_windows_pty_output_drain(
        &self,
        task: &Arc<BgTask>,
    ) -> Result<PtyOutputDrainPoll, String> {
        let (master, outcome) = {
            let mut state = task
                .lock_state()
                .map_err(|_| "background task lock poisoned".to_string())?;
            if state.metadata.status.is_terminal() {
                return Ok(PtyOutputDrainPoll::Ready);
            }
            let TaskRuntime::Pty(Some(pty)) = &mut state.runtime else {
                return Ok(PtyOutputDrainPoll::Ready);
            };
            if pty.was_killed.load(Ordering::SeqCst) {
                return Ok(PtyOutputDrainPoll::Ready);
            }
            let Some(drain) = &mut pty.output_drain else {
                return Ok(PtyOutputDrainPoll::Ready);
            };
            if !pty.exit_observed.load(Ordering::SeqCst) {
                return Ok(PtyOutputDrainPoll::Pending);
            }
            let deadline = *drain
                .deadline
                .get_or_insert_with(|| Instant::now() + PTY_OUTPUT_DRAIN_TIMEOUT);
            let outcome = if pty.reader_done.load(Ordering::SeqCst) {
                if pty.reader_eof.load(Ordering::SeqCst) {
                    PtyOutputDrainPoll::Ready
                } else {
                    PtyOutputDrainPoll::Incomplete(pty_capture::CAPTURE_FAILED)
                }
            } else if Instant::now() >= deadline {
                PtyOutputDrainPoll::Incomplete(pty_capture::DRAIN_EXPIRED)
            } else {
                PtyOutputDrainPoll::Pending
            };
            (pty.master.take(), outcome)
        };
        close_pty_master_off_thread(master);
        Ok(outcome)
    }

    pub(super) fn finalize_from_marker(
        &self,
        task: &Arc<BgTask>,
        marker: ExitMarker,
        reason: Option<String>,
    ) -> Result<(), String> {
        // A marker only proves the leader exited. Its pipes may still carry
        // teardown output, and the final scrubber tail belongs in the reply.
        if !self.inner.local_secret_masks.pipes_done(&task.task_id) {
            return Ok(());
        }
        #[cfg(any(windows, test, feature = "test-support"))]
        let output_incomplete = match self.poll_windows_pty_output_drain(task)? {
            PtyOutputDrainPoll::Pending => return Ok(()),
            PtyOutputDrainPoll::Ready => self.pty_capture_gap(task),
            PtyOutputDrainPoll::Incomplete(reason) => Some(reason),
        };
        #[cfg(not(any(windows, test, feature = "test-support")))]
        let output_incomplete = self.pty_capture_gap(task);
        // The PTY runtime leaves the task under the lock and is dropped after
        // it is released: dropping it closes the pseudoterminal, which on
        // Windows can wait for conhost, and that must not hold the state lock.
        let mut retired_pty_runtime = None;
        {
            // The aft.db mirror of the terminal row is written when this
            // scope ends, after the state lock is released: the aft.db mutex
            // is shared process-wide, and waiting on it here kept every
            // reader of this task's state (the subc frame loop included)
            // blocked behind unrelated database work.
            let mut db = DeferredDbWrites::new(self, task);
            let mut state = task
                .lock_state()
                .map_err(|_| "background task lock poisoned".to_string())?;
            if state.metadata.status.is_terminal() {
                state.pending_terminal_override = None;
                return Ok(());
            }

            let memory_reason = pending_resource_stop_reason(&state);
            let pending_override = state.pending_terminal_override.take();
            let is_pty = state.metadata.mode == BgMode::Pty;
            let committed_piped_override = if is_pty {
                None
            } else {
                pending_override.clone()
            };
            // Before a piped kill commits, numeric markers remain natural exits.
            // A known resource-limit breach or committed signal outcome takes precedence
            // over later numeric waiter reports.
            let inherited_reason = if state.metadata.status == BgTaskStatus::Killing
                && matches!(marker, ExitMarker::Code(_))
                && memory_reason.is_none()
                && committed_piped_override.is_none()
            {
                None
            } else {
                state.metadata.status_reason.clone()
            };
            let reason = memory_reason.clone().or(reason).or(inherited_reason);
            let reason = match (reason, output_incomplete) {
                (Some(reason), Some(incomplete)) => Some(format!("{reason}; {incomplete}")),
                (None, Some(incomplete)) => Some(incomplete.to_owned()),
                (reason, None) => reason,
            };
            let sudo_refusal = state.metadata.sudo_refusal.clone();
            let transition = |metadata: &mut PersistedTask| {
                // This update reloads the durable record. Preserve the stderr
                // reader's sudo outcome even if its earlier checkpoint failed.
                if sudo_refusal.is_some() {
                    metadata.sudo_refusal = sudo_refusal.clone();
                }
                let mut new_metadata = if memory_reason.is_some() {
                    let mut metadata = metadata.clone();
                    metadata.mark_terminal(BgTaskStatus::Failed, Some(137), reason.clone());
                    metadata
                } else if let Some(target_status) = committed_piped_override.clone() {
                    let mut metadata = metadata.clone();
                    let exit_code = terminal_exit_code_for_status(&target_status);
                    metadata.mark_terminal(target_status, exit_code, reason.clone());
                    metadata
                } else if is_pty && marker == ExitMarker::Killed {
                    let mut metadata = metadata.clone();
                    let target_status = pending_override.clone().unwrap_or(BgTaskStatus::Killed);
                    let exit_code = terminal_exit_code_for_status(&target_status);
                    metadata.mark_terminal(target_status, exit_code, reason.clone());
                    metadata
                } else {
                    terminal_metadata_from_marker(metadata.clone(), marker.clone(), reason.clone())
                };
                // Capture uncertainty must not turn a successful command
                // into a failure: retrying it could repeat side effects.
                new_metadata.output_incomplete |= output_incomplete.is_some();
                *metadata = new_metadata;
            };
            let mut observed = state.metadata.clone();
            transition(&mut observed);
            state.metadata = match self.update_task_metadata_locked(task, &mut db, transition) {
                Ok(updated) => updated,
                Err(error) => {
                    // The exit marker is authoritative even when storage is
                    // unavailable. Keep a retryable write, not a running slot.
                    task.terminal_persist_dirty.store(true, Ordering::SeqCst);
                    crate::slog_warn!(
                        "failed to persist terminal state for {}: {error}",
                        task.task_id
                    );
                    observed
                }
            };
            task.mark_terminal_now();
            // A reader waiting out an in-flight kill can answer now.
            task.kill_settled.notify_all();
            match &mut state.runtime {
                // Reap the exited direct child instead of dropping it, so it
                // does not linger as a `<defunct>` zombie (issue #91). The
                // wrapper writes the exit marker as its final act, so the
                // child is already exiting and `wait()` returns immediately.
                TaskRuntime::Piped(child_slot) => {
                    if reap_piped_child(child_slot) {
                        state.child_exit_observed = true;
                    }
                }
                TaskRuntime::Pty(runtime) => retired_pty_runtime = runtime.take(),
            }
            state.detached = true;
        }
        if let Some(mut runtime) = retired_pty_runtime {
            close_pty_master(runtime.master.take());
            drop(runtime);
        }
        // One final scan runs before terminal notification routing so bytes
        // printed immediately before exit can win over the exit safety net.
        self.scan_watches_then_post_terminal(task)
    }
}
