use super::*;
use crate::bash_background::buffer::{running_disk_limit_bytes, OUTPUT_LIMIT_REASON};

/// How an owner-directed stop is labelled to the agent: a run or scope end,
/// a cancellation that leaves the scope usable, or the person revoking a
/// folder the command's sandbox allowed.
pub fn scope_end_label(reason: Option<&str>) -> Option<&'static str> {
    match reason {
        Some(SCOPE_REVOKED_REASON | "scope revoked") => Some("scope revoked"),
        Some(RUN_ENDED_REASON) => Some("run ended"),
        Some(OWNER_PAUSED_REASON) => Some("cancelled by owner"),
        Some(folder_grants::FOLDER_ACCESS_REVOKED_REASON) => {
            Some(folder_grants::FOLDER_ACCESS_REVOKED_LABEL)
        }
        _ => None,
    }
}

pub const STOPPED_BY_PERSON_REASON: &str = "stopped_by_person";

/// The desktop's Stop ends a command, not the scope that opened it.
pub fn person_stop_label(reason: Option<&str>) -> Option<&'static str> {
    (reason == Some(STOPPED_BY_PERSON_REASON)).then_some("stopped by the person")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShellStop {
    Stopped,
    AlreadyFinished,
    Pending,
    Unconfirmed,
}

pub(super) fn kill_outcome_reason(reason: Option<&str>, detail: String) -> Option<String> {
    Some(if person_stop_label(reason).is_some() {
        STOPPED_BY_PERSON_REASON.into()
    } else {
        detail
    })
}

fn unconfirmed_local_kill_reason(
    metadata: &mut PersistedTask,
    reason: Option<&str>,
    detail: String,
) -> Option<String> {
    if person_stop_label(reason).is_none() {
        return Some(detail);
    }
    // Keep the stop attribution separate from why termination was not confirmed.
    match metadata.execution_note.as_mut() {
        Some(note) => {
            if !note.is_empty() {
                note.push('\n');
            }
            note.push_str(&detail);
        }
        None => metadata.execution_note = Some(detail),
    }
    Some(STOPPED_BY_PERSON_REASON.into())
}

pub(super) fn mark_piped_kill_unconfirmed(
    metadata: &mut PersistedTask,
    reason: Option<&str>,
    detail: String,
) {
    let reason = unconfirmed_local_kill_reason(metadata, reason, detail);
    // An unconfirmed stop must not schedule the same kill on each poll.
    metadata.mark_terminal(BgTaskStatus::FateUnknown, None, reason);
}

pub(super) fn saved_person_stop_reason(metadata: &PersistedTask) -> Option<String> {
    person_stop_label(metadata.status_reason.as_deref()).map(|_| STOPPED_BY_PERSON_REASON.into())
}

/// Keep the reason for a confirmed stop even when writing its marker fails.
pub(super) fn kill_marker_failure_reason(reason: Option<&str>, error: &str) -> String {
    let failure = format!("the exit marker could not be written: {error}");
    match reason {
        Some(reason) => format!("{reason}; {failure}"),
        None => failure,
    }
}

pub(super) fn terminal_exit_code_for_status(status: &BgTaskStatus) -> Option<i64> {
    match status {
        BgTaskStatus::TimedOut => Some(124),
        BgTaskStatus::Killed => Some(137),
        _ => None,
    }
}

pub(super) fn forced_terminal_exit_code(status: &BgTaskStatus, resource_kill: bool) -> Option<i64> {
    // A failed resource-limit stop is still a known forced termination. Ordinary
    // failures without an observed code must continue to report an unknown code.
    if resource_kill {
        Some(137)
    } else {
        terminal_exit_code_for_status(status)
    }
}

/// What a kill does after it releases the task's state lock. See
/// [`BgTaskRegistry::kill_with_status_reason`].
pub(super) enum KillSignalPlan {
    /// Nothing to signal; the locked step already settled the task.
    Nothing,
    /// Another kill is signaling this task; wait for its outcome.
    AwaitOtherKill,
    /// The task is already terminal and its process group is evidently still
    /// its own: the leader or a member a check found is still running in it.
    TerminalSurvivors { pgid: i32, live_count: usize },
    /// Signal a piped task's process group and reap its direct child.
    Piped {
        pgid: Option<i32>,
        child_pid: Option<u32>,
        child: Option<Child>,
    },
    /// The task had already exited; close its retired PTY runtime, if any.
    RetirePty(Option<PtyRuntime>),
    /// The shell exited before the stop, but its masked output is still draining.
    DrainPipes(ExitMarker),
    /// A Windows PTY has an exit marker, but its reader must drain before a
    /// natural completion can be published, even when observed by a kill.
    #[cfg(any(windows, test, feature = "test-support"))]
    DrainPty,
    /// Signal a PTY task's process group, then close its pseudoterminal so
    /// the PTY reader reaches end-of-file.
    Pty {
        pid: Option<u32>,
        master: Option<Box<dyn portable_pty::MasterPty + Send>>,
        /// What proves the group, gathered before the leader was hung up.
        evidence: Option<verified_kill::GroupEvidence>,
    },
}

#[derive(Default)]
pub(in crate::bash_background) struct KillStateSave(Option<String>);

impl KillStateSave {
    pub(in crate::bash_background) fn record(
        &mut self,
        task: &BgTask,
        result: std::io::Result<()>,
        terminal: bool,
    ) {
        if let Err(error) = result {
            if terminal {
                task.terminal_persist_dirty.store(true, Ordering::SeqCst);
            }
            crate::slog_warn!("failed to save kill state for {}: {error}", task.task_id);
            self.0.get_or_insert_with(|| {
                format!("The command was stopped, but AFT could not save its state: {error}.")
            });
        }
    }

    pub(in crate::bash_background) fn into_warning(self) -> Option<String> {
        self.0
    }
}

impl BgTaskRegistry {
    pub(in crate::bash_background) fn stop_by_person(&self, task_id: &str) -> Option<ShellStop> {
        if self.compact_task(task_id).is_some() {
            return Some(ShellStop::AlreadyFinished);
        }
        let task = self.task(task_id)?;
        if task.is_terminal() {
            return Some(ShellStop::AlreadyFinished);
        }
        let kill = self.kill_with_reply_intent(
            task_id,
            &task.session_id,
            BgTaskStatus::Killed,
            Some(STOPPED_BY_PERSON_REASON.into()),
            true,
        );
        let status = match kill {
            Ok(snapshot) => snapshot.info.status,
            Err(error) if error.is_missing_task() => return None,
            // A remote cancel can outlast the reply wait, and a local kill can
            // publish its outcome even if a separate cleanup step fails.
            Err(_) => task.lock_state().ok()?.metadata.status.clone(),
        };
        Some(match status {
            BgTaskStatus::Killed => ShellStop::Stopped,
            BgTaskStatus::FateUnknown => ShellStop::Unconfirmed,
            status if status.is_terminal() => ShellStop::AlreadyFinished,
            _ => ShellStop::Pending,
        })
    }

    pub(crate) fn kill_for_scope_revocation(
        &self,
        task_id: &str,
        session_id: &str,
    ) -> Result<BgTaskSnapshot, String> {
        self.kill_with_status_reason(
            task_id,
            session_id,
            BgTaskStatus::Killed,
            Some(SCOPE_REVOKED_REASON.into()),
        )
        .map_err(|error| error.to_string())
    }

    /// Kill a codemode program's task once its run scope is confirmed ended.
    pub(crate) fn kill_for_run_end(
        &self,
        task_id: &str,
        session_id: &str,
    ) -> Result<BgTaskSnapshot, String> {
        self.kill_with_status_reason(
            task_id,
            session_id,
            BgTaskStatus::Killed,
            Some(RUN_ENDED_REASON.into()),
        )
        .map_err(|error| error.to_string())
    }

    /// Kill a running call's task because its caller withdrew the call
    /// (`tool.withdraw`). The task is named by the call ledger row, so it is
    /// found by id alone; its status reason is [`WITHDRAWN_REASON`].
    pub fn kill_withdrawn(
        &self,
        task_id: &str,
        person_stopped: bool,
    ) -> Result<BgTaskSnapshot, String> {
        let session_id = self
            .registered_task_session(task_id)
            .ok_or_else(|| format!("background task not found: {task_id}"))?;
        if person_stopped {
            self.note_person_stop(task_id);
        }
        self.kill_with_status_reason(
            task_id,
            &session_id,
            BgTaskStatus::Killed,
            Some(WITHDRAWN_REASON.into()),
        )
        .map_err(|error| error.to_string())
    }

    pub fn kill(&self, task_id: &str, session_id: &str) -> Result<BgTaskSnapshot, String> {
        self.kill_typed(task_id, session_id)
            .map_err(|error| error.to_string())
    }

    pub fn kill_typed(
        &self,
        task_id: &str,
        session_id: &str,
    ) -> Result<BgTaskSnapshot, RegistryError> {
        self.kill_with_status_reason(task_id, session_id, BgTaskStatus::Killed, None)
    }

    /// The outcome a PTY's waiter observed, once it has reaped the process:
    /// a kill's outcome is decided, and otherwise the waiter's exit status
    /// stands in for an exit marker it could not save (a full disk, say).
    pub(super) fn pty_waiter_exit(task: &BgTask) -> Option<ExitMarker> {
        let state = task.lock_state().ok()?;
        let TaskRuntime::Pty(Some(pty)) = &state.runtime else {
            return None;
        };
        if !pty.exit_observed.load(Ordering::SeqCst) {
            return None;
        }
        if pty.was_killed.load(Ordering::SeqCst) {
            return Some(ExitMarker::Killed);
        }
        pty.coordinator.observed_exit.get().cloned()
    }

    /// Wait, at most the termination grace period, for a killed PTY's leader
    /// to be seen exiting. A kill whose outcome is unknown (`unconfirmed`)
    /// may leave the leader running, and then no exit is ever observed: its
    /// unknown outcome is published here so the task never stays `killing`.
    /// Returns whether this call published it.
    #[cfg(unix)]
    pub(super) fn settle_pty_kill(
        &self,
        task: &Arc<BgTask>,
        unconfirmed: bool,
        saves: &mut KillStateSave,
    ) -> Result<bool, String> {
        let exited = |state: &BgTaskState| {
            state.metadata.status.is_terminal()
                || match &state.runtime {
                    TaskRuntime::Pty(Some(pty)) => pty.exit_observed.load(Ordering::SeqCst),
                    _ => true,
                }
        };
        let deadline = Instant::now() + super::super::process::TERMINATE_GRACE;
        loop {
            let state = task
                .lock_state()
                .map_err(|_| "background task lock poisoned".to_string())?;
            if exited(&state) {
                return Ok(false);
            }
            drop(state);
            if Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        if !unconfirmed {
            return Ok(false);
        }
        let mut db = DeferredDbWrites::new(self, task);
        let mut state = task
            .lock_state()
            .map_err(|_| "background task lock poisoned".to_string())?;
        if exited(&state) {
            return Ok(false);
        }
        let status = state
            .pending_terminal_override
            .take()
            .unwrap_or(BgTaskStatus::FateUnknown);
        let reason = state.metadata.status_reason.clone();
        state.metadata.mark_terminal(status, None, reason);
        task.mark_terminal_now(&mut state.metadata);
        // The runtime is dropped after the lock is released.
        let retired = match &mut state.runtime {
            TaskRuntime::Pty(runtime) => runtime.take(),
            TaskRuntime::Piped(_) => None,
        };
        state.detached = true;
        saves.record(
            task,
            self.persist_task_locked(task, &state.metadata, &mut db),
            true,
        );
        drop(state);
        drop(retired);
        Ok(true)
    }

    pub(in crate::bash_background) fn output_limit_exceeded(&self, task: &BgTask) -> bool {
        let Ok(mut state) = task.lock_state() else {
            return false;
        };
        if state.metadata.status != BgTaskStatus::Running || state.metadata.remote.is_some() {
            return false;
        }
        let limit = running_disk_limit_bytes(&task.paths.session_dir);
        if state.buffer.running_disk_bytes() <= limit {
            return false;
        }
        state.pending_terminal_override = Some(BgTaskStatus::Failed);
        state.metadata.status_reason = Some(OUTPUT_LIMIT_REASON.into());
        true
    }

    pub(in crate::bash_background) fn kill_for_output(&self, task: &BgTask) {
        let _ = self.kill_with_status_reason(
            &task.task_id,
            &task.session_id,
            BgTaskStatus::Failed,
            Some(OUTPUT_LIMIT_REASON.into()),
        );
    }

    /// Re-take the state lock after a PTY kill's signal and close the master.
    /// `unconfirmed` is why the kill's outcome is unknown, when it is; the
    /// task then ends fate unknown with that reason. Returns whether this call
    /// published the terminal state.
    pub(super) fn finish_pty_kill(
        &self,
        task: &Arc<BgTask>,
        terminal_status: BgTaskStatus,
        reason: Option<String>,
        resource_kill: bool,
        unconfirmed: Option<String>,
        #[cfg_attr(not(windows), allow(unused_variables))] saves: &mut KillStateSave,
    ) -> Result<bool, String> {
        #[cfg_attr(not(windows), allow(unused_mut, unused_variables))]
        let mut db = DeferredDbWrites::new(self, task);
        let mut state = task
            .lock_state()
            .map_err(|_| "background task lock poisoned".to_string())?;
        // On Unix the kill keeps `kill_in_flight` until it has published its
        // outcome (see `KillInFlight`); ConPTY's outcome is published here.
        #[cfg(windows)]
        {
            state.kill_in_flight = false;
            task.kill_settled.notify_all();
        }
        // The waiter's exit marker is published after this, with this outcome.
        #[cfg(not(windows))]
        if let Some(unconfirmed) = unconfirmed.clone() {
            if !state.metadata.status.is_terminal() {
                state.pending_terminal_override = Some(BgTaskStatus::FateUnknown);
                let reason = state.metadata.status_reason.take();
                state.metadata.status_reason = unconfirmed_local_kill_reason(
                    &mut state.metadata,
                    reason.as_deref(),
                    unconfirmed,
                );
            }
        }

        // On Unix the PTY waiter writes the exit marker and the watchdog
        // publishes the terminal state from it. Windows ConPTY gives no such
        // signal, so the kill publishes it here.
        #[cfg(windows)]
        if !state.metadata.status.is_terminal() {
            let resource_reason = pending_resource_stop_reason(&state);
            let resource_kill = resource_kill || resource_reason.is_some();
            let reason = resource_reason.or(reason);
            let default_status = if terminal_status == BgTaskStatus::TimedOut {
                BgTaskStatus::TimedOut
            } else {
                BgTaskStatus::Killed
            };
            let target_status = state
                .pending_terminal_override
                .take()
                .unwrap_or(default_status);
            let (target_status, reason) = match unconfirmed {
                Some(unconfirmed) => (
                    BgTaskStatus::FateUnknown,
                    unconfirmed_local_kill_reason(
                        &mut state.metadata,
                        reason.as_deref(),
                        unconfirmed,
                    ),
                ),
                None => (target_status, reason),
            };
            if !task.paths.exit.exists() {
                saves.record(task, write_kill_marker_if_absent(&task.paths), false);
            }

            let exit_code = forced_terminal_exit_code(&target_status, resource_kill);
            state
                .metadata
                .mark_terminal(target_status, exit_code, reason.clone());

            state.pending_terminal_override = None;
            task.mark_terminal_now(&mut state.metadata);
            if let TaskRuntime::Pty(runtime) = &mut state.runtime {
                *runtime = None;
            }
            state.detached = true;
            saves.record(
                task,
                self.persist_task_locked(task, &state.metadata, &mut db),
                true,
            );
            return Ok(true);
        }
        #[cfg(not(windows))]
        let _ = (terminal_status, reason, resource_kill);
        Ok(false)
    }
}
