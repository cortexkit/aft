//! Child reaping, exit-marker finalization, and I/O handle release.

use super::*;
use crate::bash_background::sandbox_refusal::Found;
use crate::local_secret::scrub::PipeDrain;

/// Closes a finished task's pre-opened I/O handles: the pinned session, task,
/// `io` and `control` directories plus the stdout, stderr, exit and
/// sandbox-unavailable files (8 descriptors for a piped task). Returns false
/// while a terminal PTY reader still owns its output file.
///
/// The daemon keeps them only so it can write the exit or kill marker through
/// the original O_EXCL handle while the child may still be running. Once the
/// task is terminal and its child slot is empty, nothing writes through them
/// again: the child wrote its own output through inherited copies, every
/// daemon-side write goes through `TaskIoHandles::write` (which syncs before
/// returning), and all later readers open the task's paths. Holding them any
/// longer only leaks descriptors for as long as the process lives. Both later
/// users of `io_handles` (`reap_child` and the piped kill path) fall back to
/// path-based writes when the handles are gone.
///
/// The handles are taken under the state lock and closed after it is released.
pub(in crate::bash_background) fn release_terminal_io_handles(task: &BgTask) -> bool {
    let (handles, runtime_released) = match task.lock_state() {
        Ok(mut state) if state.metadata.status.is_terminal() => {
            let runtime_released = matches!(
                state.runtime,
                TaskRuntime::Piped(None) | TaskRuntime::Pty(None)
            );
            let handles = runtime_released.then(|| state.io_handles.take()).flatten();
            (handles, runtime_released)
        }
        _ => (None, false),
    };
    drop(handles);
    #[cfg(windows)]
    if runtime_released {
        if let Ok(mut job) = task.local_secret_job.lock() {
            job.take();
            task.local_secret_job_released.notify_all();
        }
    }
    // An adopted process's pidfd or kqueue is useful only until it becomes
    // terminal. History must not keep the exit observer's descriptor alive.
    #[cfg(unix)]
    if runtime_released {
        if let Ok(mut observer) = task.adopted_exit.lock() {
            *observer = Default::default();
        }
    }
    runtime_released && task.terminal_reader_done.load(Ordering::SeqCst)
}

/// Calls [`release_terminal_io_handles`] when dropped, for functions with
/// early returns. It does nothing for a task that is not terminal.
pub(super) struct ReleaseIoHandlesOnExit<'a>(pub(super) &'a BgTask);

impl Drop for ReleaseIoHandlesOnExit<'_> {
    fn drop(&mut self) {
        release_terminal_io_handles(self.0);
    }
}

/// Reap an exited direct child. A marker can precede actual process exit, so
/// leave a live handle for the watchdog rather than waiting under the state
/// lock. Cleanup retains Windows output files until that handle is reaped.
pub(super) fn reap_piped_child(child_slot: &mut Option<Child>) -> bool {
    let Some(child) = child_slot.as_mut() else {
        return false;
    };
    match child.try_wait() {
        Ok(Some(_)) => {
            *child_slot = None;
            true
        }
        Ok(None) => false,
        Err(_) => {
            *child_slot = None;
            false
        }
    }
}

/// [`terminal_metadata_from_marker`] for a task that nobody watched when it
/// ended, for example while AFT was down. The marker's own time tells when that
/// was; the time at which AFT finds it would make the command look longer.
pub(in crate::bash_background) fn terminal_metadata_from_found_marker(
    metadata: PersistedTask,
    paths: &TaskPaths,
    marker: ExitMarker,
    reason: Option<String>,
) -> PersistedTask {
    let now = unix_millis();
    let finished_at = open_task_artifact(paths, TaskArtifact::Exit)
        .and_then(|artifact| artifact.try_clone_file())
        .and_then(|file| file.metadata()?.modified())
        .ok()
        .and_then(|at| at.duration_since(UNIX_EPOCH).ok())
        .map_or(now, |age| age.as_millis().min(u128::from(now)) as u64)
        .max(metadata.started_at);
    let mut terminal = terminal_metadata_from_marker(metadata, marker, reason);
    terminal.finished_at = Some(finished_at);
    terminal.duration_ms = Some(finished_at.saturating_sub(terminal.started_at));
    terminal
}

pub(super) fn terminal_metadata_from_marker(
    mut metadata: PersistedTask,
    marker: ExitMarker,
    reason: Option<String>,
) -> PersistedTask {
    // On replay there is no in-memory override. The saved Killing row says
    // that the timeout was already decided before the helpers closed.
    if metadata.has_committed_helper_timeout() {
        let reason = reason.or_else(|| metadata.status_reason.clone());
        let status = BgTaskStatus::TimedOut;
        metadata.mark_terminal(
            status.clone(),
            terminal_exit_code_for_status(&status),
            reason,
        );
        return metadata;
    }
    match marker {
        ExitMarker::Code(code) => {
            #[cfg(unix)]
            if metadata.mode == BgMode::Pipes
                && i64::from(code) == i64::from(super::super::process::BOOTSTRAP_ABORTED_MARKER)
            {
                metadata.mark_terminal(
                    BgTaskStatus::Failed,
                    None,
                    Some("spawn aborted".to_string()),
                );
                return metadata;
            }
            let status = if code == 0 {
                BgTaskStatus::Completed
            } else {
                BgTaskStatus::Failed
            };
            metadata.mark_terminal(status, Some(i64::from(code)), reason);
        }
        ExitMarker::Killed => metadata.mark_terminal(
            BgTaskStatus::Killed,
            terminal_exit_code_for_status(&BgTaskStatus::Killed),
            reason.or_else(|| kill_state::saved_person_stop_reason(&metadata)),
        ),
        ExitMarker::Unknown => metadata.mark_terminal(
            BgTaskStatus::FateUnknown,
            None,
            Some(super::super::PTY_EXIT_STATUS_UNKNOWN_REASON.to_owned()),
        ),
    }
    metadata
}

impl BgTaskRegistry {
    pub(crate) fn reap_child(&self, task: &Arc<BgTask>) {
        if task.lock_state().is_ok_and(|s| s.metadata.remote.is_some()) {
            return;
        }
        let mut needs_completion = false;
        {
            let mut db = DeferredDbWrites::new(self, task);
            let Ok(mut state) = task.lock_state() else {
                return;
            };
            match &mut state.runtime {
                TaskRuntime::Piped(child_slot) => {
                    if let Some(child) = child_slot.as_mut() {
                        #[cfg(any(test, feature = "test-support"))]
                        self.inner.child_polls.fetch_add(1, Ordering::Relaxed);
                        if let Ok(Some(status)) = child.try_wait() {
                            #[cfg(unix)]
                            let std::task::Poll::Ready(sudo_refusal) =
                                crate::local_secret::sudo::poll_capture_drain(child.id())
                            else {
                                return;
                            };
                            *child_slot = None;
                            #[cfg(unix)]
                            if let Some(refusal) = sudo_refusal {
                                state.metadata.sudo_refusal = Some(refusal);
                                if let Err(error) =
                                    self.persist_task_locked(task, &state.metadata, &mut db)
                                {
                                    task.terminal_persist_dirty.store(true, Ordering::SeqCst);
                                    crate::slog_warn!(
                                        "sudo refusal checkpoint failed task_id={}: {error}",
                                        task.task_id
                                    );
                                }
                            }
                            state.detached = true;
                            state.child_exit_observed = true;
                            if let Some(handles) = state.io_handles.as_mut() {
                                if handles.artifact_len(TaskArtifact::Exit).unwrap_or(1) == 0 {
                                    let marker = status
                                        .code()
                                        .unwrap_or_else(|| {
                                            #[cfg(unix)]
                                            {
                                                use std::os::unix::process::ExitStatusExt;
                                                // Match shell-written markers when the wrapper
                                                // itself died before it could record its status.
                                                status
                                                    .signal()
                                                    .map(|signal| 128 + signal)
                                                    .unwrap_or(1)
                                            }
                                            #[cfg(not(unix))]
                                            {
                                                1
                                            }
                                        })
                                        .to_string();
                                    let _ = handles.write(TaskArtifact::Exit, marker.as_bytes());
                                }
                            }
                        }
                    } else if state.detached {
                        #[cfg(unix)]
                        if !state.child_exit_observed {
                            return;
                        }
                        {
                            let child_known_dead = state.child_exit_observed
                                || adopted_identity::child_gone(&state.metadata);
                            if child_known_dead {
                                needs_completion = self
                                    .fail_without_exit_marker_if_needed(task, &mut state, &mut db);
                            }
                        }
                    }
                }
                TaskRuntime::Pty(Some(pty)) => {
                    if pty.exit_observed.load(Ordering::SeqCst) {
                        drop(state);
                        let _ = self.poll_task(task);
                        return;
                    }
                }
                TaskRuntime::Pty(None) => {}
            }
        }
        if needs_completion {
            let _ = self.post_terminal_transition(task, true);
        }
    }

    /// Only invoked after an adopted task's scheduled marker probe. Keeping
    /// this out of the unconditional reap pass avoids a PID probe every tick.
    #[cfg(unix)]
    pub(super) fn reap_adopted_child(&self, task: &Arc<BgTask>) {
        let mut db = DeferredDbWrites::new(self, task);
        let Ok(mut state) = task.lock_state() else {
            return;
        };
        if state.detached
            && matches!(state.runtime, TaskRuntime::Piped(None))
            && (state.child_exit_observed || adopted_identity::child_gone(&state.metadata))
        {
            let completed = self.fail_without_exit_marker_if_needed(task, &mut state, &mut db);
            drop(state);
            drop(db);
            if completed {
                let _ = self.post_terminal_transition(task, true);
            }
        }
    }

    fn fail_without_exit_marker_if_needed(
        &self,
        task: &Arc<BgTask>,
        state: &mut BgTaskState,
        db: &mut DeferredDbWrites<'_>,
    ) -> bool {
        if state.metadata.status.is_terminal() {
            return false;
        }
        // A kill in flight owns the terminal transition: the process it is
        // signaling dies without an exit marker by design, and the kill
        // publishes the outcome once its reap finishes. That holds for a kill
        // another registry in this process runs on the same saved command;
        // this task reads the kill's marker on a later poll.
        if state.kill_in_flight || task.db_write_order.kill_in_flight() {
            return false;
        }
        if matches!(read_exit_marker(&task.paths), Ok(Some(_))) {
            return false;
        }
        #[cfg(unix)]
        if state.metadata.detached_output {
            let (drain, withheld) = super::super::detached_output::poll(
                &self.inner.local_secret_masks,
                &task.paths,
                super::super::process::TERMINATE_GRACE,
            );
            if drain == PipeDrain::Pending {
                return false;
            }
            state.metadata.output_incomplete |= drain.gap().is_some();
            state.metadata.output_withheld |= withheld;
        }
        let child_exit_observed = state.child_exit_observed;
        let memory_reason = pending_resource_stop_reason(state);
        let helper_timeout = state.metadata.has_committed_helper_timeout();
        let waiting_on_approval = state.metadata.timeout_waiting_on_local_approval;
        let timeout_reason = state.metadata.status_reason.clone();
        let output_incomplete = state.metadata.output_incomplete;
        let output_withheld = state.metadata.output_withheld;
        let updated = self.update_task_metadata_locked(task, &state.metadata, db, |metadata| {
            metadata.output_incomplete |= output_incomplete;
            metadata.output_withheld |= output_withheld;
            if let Some(reason) = &memory_reason {
                metadata.mark_terminal(BgTaskStatus::Failed, Some(137), Some(reason.clone()));
                super::super::persistence::persist_terminal_exit(&task.paths, metadata);
                return;
            }
            if helper_timeout {
                metadata.timeout_waiting_on_local_approval |= waiting_on_approval;
                metadata.mark_terminal(BgTaskStatus::TimedOut, Some(124), timeout_reason);
                super::super::persistence::persist_terminal_exit(&task.paths, metadata);
                return;
            }
            let (status, reason) = if child_exit_observed {
                (
                    BgTaskStatus::Failed,
                    "process exited without exit marker".to_string(),
                )
            } else {
                (
                    BgTaskStatus::FateUnknown,
                    restart_fate_unknown_reason(metadata, &task.paths),
                )
            };
            metadata.mark_terminal(status, None, Some(reason));
            super::super::persistence::persist_terminal_exit(&task.paths, metadata);
        });
        if let Ok(metadata) = updated {
            state.pending_terminal_override = None;
            state.metadata = metadata;
            task.mark_terminal_now(&mut state.metadata);
            return true;
        }
        false
    }

    /// True for a PTY task whose child has exited (its waiter wrote the exit
    /// marker) before its completion wake was sent, which happens once the
    /// PTY reader has drained the output as well. The watchdog uses this to
    /// leave such a task to that wake instead of finalizing it on a periodic
    /// tick.
    ///
    /// Always false on Windows: a ConPTY reader reaches end-of-file only after
    /// the pseudoconsole is closed, which finalizing the task does, so there
    /// the wake cannot come first. Also false for a killed task, whose
    /// outcome is already decided and must not wait on output.
    pub(crate) fn pty_exit_awaiting_reader(&self, task: &BgTask) -> bool {
        if cfg!(windows) {
            return false;
        }
        task.lock_state().is_ok_and(|state| match &state.runtime {
            TaskRuntime::Pty(Some(pty)) => {
                state.metadata.status != BgTaskStatus::Killing
                    && !pty.was_killed.load(Ordering::SeqCst)
                    && pty.exit_observed.load(Ordering::SeqCst)
                    && !pty.coordinator.woken.load(Ordering::SeqCst)
            }
            _ => false,
        })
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

    pub(super) fn poll_task_pipe_drain(&self, task: &BgTask) -> (PipeDrain, bool) {
        let grace = super::super::process::TERMINATE_GRACE;
        #[cfg(unix)]
        if task
            .lock_state()
            .is_ok_and(|state| state.metadata.detached_output)
        {
            return super::super::detached_output::poll(
                &self.inner.local_secret_masks,
                &task.paths,
                grace,
            );
        }
        (
            self.inner
                .local_secret_masks
                .poll_pipe_drain(&task.task_id, grace),
            false,
        )
    }

    pub(super) fn finish_task_pipe_drain(&self, task: &BgTask) -> (PipeDrain, bool) {
        loop {
            let outcome = self.poll_task_pipe_drain(task);
            if outcome.0 != PipeDrain::Pending {
                return outcome;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    pub(super) fn finalize_from_marker(
        &self,
        task: &Arc<BgTask>,
        marker: ExitMarker,
        reason: Option<String>,
    ) -> Result<(), String> {
        // A marker only proves the leader exited. Its pipes may still carry
        // teardown output, and the final scrubber tail belongs in the reply.
        let (drain, output_withheld) = self.poll_task_pipe_drain(task);
        let pipe_gap = match drain {
            PipeDrain::Pending => return Ok(()),
            drained => drained.gap(),
        };
        #[cfg(any(windows, test, feature = "test-support"))]
        let output_incomplete = match self.poll_windows_pty_output_drain(task)? {
            PtyOutputDrainPoll::Pending => return Ok(()),
            PtyOutputDrainPoll::Ready => self.pty_capture_gap(task),
            PtyOutputDrainPoll::Incomplete(reason) => Some(reason),
        };
        #[cfg(not(any(windows, test, feature = "test-support")))]
        let output_incomplete = self.pty_capture_gap(task);
        let output_incomplete = pipe_gap.or(output_incomplete);
        let ssh_disconnect_after_question = matches!(marker, ExitMarker::Code(code) if code != 0)
            && output_incomplete.is_none()
            && self.ssh_disconnect_reported(&task.task_id);
        // The PTY runtime leaves the task under the lock and is dropped after
        // it is released: dropping it closes the pseudoterminal, which on
        // Windows can wait for conhost, and that must not hold the state lock.
        let mut retired_pty_runtime = None;
        // Read the output before taking the lock for the transition.
        let found = match marker {
            ExitMarker::Code(code) => task
                .lock_state()
                .ok()
                .filter(|state| {
                    code != 0
                        || state.metadata.closed_logins.is_some()
                        || state.metadata.sandbox_saved_key_raised
                })
                .map(|state| {
                    let enforced = state.io_handles.as_ref().map(TaskIoHandles::enforced);
                    (state.metadata.clone(), state.buffer.clone(), enforced)
                })
                .map(|(mut metadata, buffer, enforced)| {
                    let enforced = enforced.unwrap_or_default();
                    metadata.output_withheld |= output_withheld;
                    Found::search(&metadata, Some(code.into()), &buffer, &enforced)
                })
                .unwrap_or_default(),
            _ => Found::default(),
        };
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
            // A committed macOS piped stop that still has to end or check
            // processes outside the group publishes its cleanup result with the
            // exit status. It marks that by saving a provisional result when it
            // commits. Until then, a natural exit wins.
            #[cfg(target_os = "macos")]
            if state.kill_in_flight
                && state.metadata.mode == BgMode::Pipes
                && state.metadata.timeout_cleanup.is_some()
            {
                return Ok(());
            }

            let memory_reason = pending_resource_stop_reason(&state);
            let pending_override = state.pending_terminal_override.take();
            let is_pty = state.metadata.mode == BgMode::Pty;
            let helper_timeout = state.metadata.has_committed_helper_timeout();
            let waiting_on_approval = state.metadata.timeout_waiting_on_local_approval;
            let committed_piped_override = if is_pty {
                None
            } else {
                pending_override
                    .clone()
                    .or_else(|| helper_timeout.then_some(BgTaskStatus::TimedOut))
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
                (Some(reason), Some(incomplete)) => {
                    kill_outcome_reason(Some(&reason), format!("{reason}; {incomplete}"))
                }
                (None, Some(incomplete)) => Some(incomplete.to_owned()),
                (reason, None) => reason,
            };
            let sudo_refusal = state.metadata.sudo_refusal.clone();
            // Only an exit that a stop caused keeps what the stop could verify.
            let stop_owns_exit = memory_reason.is_some()
                || committed_piped_override.is_some()
                || (is_pty && marker == ExitMarker::Killed);
            let cleanup = state.metadata.timeout_cleanup.filter(|_| stop_owns_exit);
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
                    metadata.timeout_waiting_on_local_approval |= waiting_on_approval;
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
                    let mut metadata = terminal_metadata_from_marker(
                        metadata.clone(),
                        marker.clone(),
                        reason.clone(),
                    );
                    found.save(&mut metadata);
                    metadata.ssh_disconnect_after_question = ssh_disconnect_after_question
                        && metadata.status == BgTaskStatus::Failed
                        && metadata.exit_code.is_some()
                        && metadata.mode == BgMode::Pipes
                        && metadata.remote.is_none()
                        && !metadata.output_incomplete
                        && !metadata.output_withheld;
                    metadata
                };
                // Capture uncertainty must not turn a successful command
                // into a failure: retrying it could repeat side effects.
                new_metadata.output_incomplete |= output_incomplete.is_some();
                new_metadata.output_withheld |= output_withheld;
                new_metadata.timeout_cleanup = cleanup;
                *metadata = new_metadata;
            };
            let mut observed = state.metadata.clone();
            transition(&mut observed);
            state.metadata = match self.update_task_metadata_locked(
                task,
                &state.metadata,
                &mut db,
                transition,
            ) {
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
            task.mark_terminal_now(&mut state.metadata);
            // A reader waiting out an in-flight kill can answer now.
            task.kill_settled.notify_all();
            match &mut state.runtime {
                // Reap the exited child instead of dropping it and leaving a
                // zombie. If it is still exiting, the watchdog will reap it.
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
