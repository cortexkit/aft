//! Task registration, lookup, admission, and registry health.

use super::*;
use aft_base::awake_time::AwakeTime;

/// Most of the caller's own slot holders a refusal lists; the rest are counted.
const SLOT_REFUSAL_MAX_ROWS: usize = 8;
/// Characters of each holder's command a refusal shows.
const SLOT_REFUSAL_COMMAND_CHARS: usize = 60;

/// The refusal for a background launch when every slot is taken. `own` holds
/// the caller's own slot holders, oldest first; other sessions' tasks appear
/// only as a count, with no task id and no command text.
pub(in crate::bash_background) fn format_background_slot_refusal(
    own: &[BackgroundSlotHolder],
    other_sessions: usize,
    max: usize,
) -> String {
    let mut message = format!(
        "background bash task limit exceeded: {} running (max {max}) in this project. Tasks holding the slots:",
        own.len() + other_sessions
    );
    for holder in own.iter().take(SLOT_REFUSAL_MAX_ROWS) {
        let flat: String = holder
            .command
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        let mut command: String = flat.chars().take(SLOT_REFUSAL_COMMAND_CHARS).collect();
        if flat.chars().count() > SLOT_REFUSAL_COMMAND_CHARS {
            command.push('…');
        }
        message.push_str(&format!(
            "\n  {}  running {}  {command}",
            holder.task_id,
            format_slot_age(holder.age)
        ));
    }
    if own.len() > SLOT_REFUSAL_MAX_ROWS {
        message.push_str(&format!(
            "\n  … and {} more of yours",
            own.len() - SLOT_REFUSAL_MAX_ROWS
        ));
    }
    if other_sessions > 0 {
        let more = if own.is_empty() { "" } else { " more" };
        message.push_str(&format!(
            "\n  {other_sessions}{more} held by other sessions in this project"
        ));
    }
    let kill = aft_base::tool_gate::reply_hint(
        "bash_kill",
        "stop one of your own tasks with bash_kill (task ids above), or ",
    );
    message.push_str(&format!("\nTo free a slot, {kill}wait for a task to finish, then retry. A command run without background: true still runs now."));
    message
}

fn format_slot_age(age: Duration) -> String {
    let secs = age.as_secs();
    match secs {
        0..=59 => format!("{secs}s"),
        60..=3599 => format!("{}m{:02}s", secs / 60, secs % 60),
        _ => format!("{}h{:02}m", secs / 3600, (secs % 3600) / 60),
    }
}

#[cfg(test)]
thread_local! {
    /// Task-state locks taken through [`BgTask::lock_state`] on this thread.
    pub(super) static TASK_STATE_LOCKS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

impl BgTask {
    /// Unwinding does not make a process terminal. Recover the same state used
    /// by snapshots so timeout, marker and reap paths can settle the task.
    pub(crate) fn lock_state(
        &self,
    ) -> std::sync::LockResult<std::sync::MutexGuard<'_, BgTaskState>> {
        #[cfg(test)]
        TASK_STATE_LOCKS.with(|locks| locks.set(locks.get() + 1));
        #[cfg(any(test, feature = "test-support"))]
        TASK_STATE_LOCKS_FORBIDDEN.with(|flag| {
            assert!(
                !flag.get(),
                "task state lock attempted on the frame-loop thread for {}",
                self.task_id
            );
        });
        match self.state.lock() {
            Ok(state) => Ok(state),
            Err(poison) => {
                let state = poison.into_inner();
                self.state.clear_poison();
                crate::slog_warn!(
                    "recovering poisoned background task state for {}",
                    self.task_id
                );
                Ok(state)
            }
        }
    }
    pub(crate) fn elapsed_for_metadata(&self, metadata: &PersistedTask) -> Duration {
        if metadata.local_fallback_started {
            // The refused job's queue wait is not part of the local command's
            // run budget. Its durable start also works after a second restart.
            Duration::from_millis(unix_millis().saturating_sub(metadata.started_at))
        } else {
            self.started.elapsed()
        }
    }
    /// How much of its time limit the command has used. Unlike
    /// [`Self::elapsed_for_metadata`], this leaves out time in which the
    /// computer slept.
    pub(crate) fn time_used(&self, metadata: &PersistedTask) -> Duration {
        if let Some(used) = metadata.program_door_paused_ms {
            return Duration::from_millis(used);
        }
        metadata.time_used.as_ref().map_or_else(
            || self.elapsed_for_metadata(metadata),
            |time| time.elapsed(),
        )
    }
    pub(super) fn snapshot(&self, preview_bytes: usize) -> BgTaskSnapshot {
        self.snapshot_with_display(preview_bytes, true)
    }

    pub(super) fn snapshot_with_display(
        &self,
        preview_bytes: usize,
        include_display_text: bool,
    ) -> BgTaskSnapshot {
        let state = self
            .lock_state()
            .unwrap_or_else(|poison| poison.into_inner());
        self.snapshot_locked_with_display(&state, preview_bytes, include_display_text)
    }

    pub(super) fn publish_runon_launch_state(&self, state: &BgTaskState) {
        let Some(remote) = state.metadata.remote.as_ref().filter(|r| r.explicit_runon) else {
            return;
        };
        let launch = CachedRunonLaunchState {
            accepted: remote.accepted,
            inputs_copied: remote.inputs_copied(),
            progress: remote::RemoteProgress::of(remote),
            admission_progress: remote::awaits_start(&state.metadata)
                .then(|| state.remote_admission_progress.clone())
                .flatten(),
            not_started: remote::command_not_started(&state.metadata),
            // Before Accepted there is no command output; an accepted refusal
            // also never started. Accepted results keep the launch task handle.
            terminal: (state.metadata.is_terminal()
                && (!remote.accepted || remote::remote_refusal(&state.metadata).is_some()))
            .then(|| {
                let mut snapshot = self.snapshot_locked(state, 0);
                // Deadline and drain replies use this projection without reading
                // task state again. Publish the diagnostics with the status,
                // even before the terminal output cache has been rendered.
                if let Some(note) = rendered_execution_note(&state.metadata) {
                    snapshot.output_preview = format!("{note}\n{}", snapshot.output_preview);
                }
                append_remote_report(&mut snapshot.output_preview, &state.metadata);
                snapshot
            }),
        };
        *self.runon_launch_state.lock().unwrap() = Some(launch);
    }

    pub(super) fn snapshot_locked(
        &self,
        state: &BgTaskState,
        preview_bytes: usize,
    ) -> BgTaskSnapshot {
        self.snapshot_locked_with_display(state, preview_bytes, true)
    }

    fn snapshot_locked_with_display(
        &self,
        state: &BgTaskState,
        preview_bytes: usize,
        include_display_text: bool,
    ) -> BgTaskSnapshot {
        let metadata = &state.metadata;
        let duration_ms = metadata.duration_ms.or_else(|| {
            metadata
                .status
                .is_terminal()
                .then(|| self.elapsed_for_metadata(metadata).as_millis() as u64)
        });
        let (output_preview, output_truncated) = self.poll_output_preview(state, preview_bytes);
        let (display_command, description) = if include_display_text {
            self.cached_display_text(state)
        } else {
            (None, None)
        };
        BgTaskSnapshot {
            #[cfg(unix)]
            program_door_result_note: metadata
                .is_terminal()
                .then(|| super::program_starts::rendered_door_results(metadata, Some(&self.paths)))
                .flatten(),
            #[cfg(not(unix))]
            program_door_result_note: None,
            execution_mode: metadata.execution_mode.clone(),
            sudo_refusal: metadata.sudo_refusal.clone(),
            app_launch_blocked: metadata.app_launch_blocked,
            escape_advice: crate::bash_background::closed_login::EscapeAdvice::for_task(metadata),
            missed_login: metadata.missed_login.clone(),
            saved_key_write_refused: metadata.sandbox_saved_key_raised
                && metadata.saved_key_write_refused,
            secret_restart_notice_at: metadata.secret_restart_notice_at(),
            macos_exec_refusal: metadata.macos_exec_refusal,
            windows_msys_refusal: metadata.windows_msys_refusal,
            linux_namespace_refusal: metadata.linux_namespace_refusal.clone(),
            settings_protection_notice: metadata.settings_protection_notice,
            changed_files: None,
            info: BgTaskInfo {
                task_id: self.task_id.clone(),
                status: if !metadata.is_terminal()
                    && metadata.child_pid.is_none()
                    && metadata.remote.as_ref().is_some_and(|r| {
                        remote::RemotePhase::of(r) == remote::RemotePhase::Submitting
                    }) {
                    BgTaskStatus::Starting
                } else {
                    metadata.status.clone()
                },
                command: metadata.command.clone(),
                mode: metadata.mode.clone(),
                started_at: metadata.started_at,
                duration_ms,
                status_reason: metadata.status_reason.clone(),
            },
            display_command,
            description,
            finished_at: metadata.finished_at,
            exit_code: metadata.exit_code,
            timeout_cleanup: metadata.timeout_cleanup,
            timeout_waiting_on_local_approval: metadata.timeout_waiting_on_local_approval,
            ssh_disconnect_after_question: metadata.ssh_disconnect_after_question,
            exit_marker_unavailable: metadata.exit_marker_unavailable.clone(),
            child_pid: metadata.child_pid,
            workdir: metadata.workdir.display().to_string(),
            output_preview,
            bash_output_list_envelope: None,
            output_truncated,
            output_incomplete: metadata.output_incomplete,
            output_path: state
                .buffer
                .output_path()
                .map(|path| path.display().to_string()),
            stderr_path: state
                .buffer
                .stderr_path()
                .map(|path| path.display().to_string()),
            pty_rows: (metadata.mode == BgMode::Pty).then_some(metadata.pty_rows.unwrap_or(24)),
            pty_cols: (metadata.mode == BgMode::Pty).then_some(metadata.pty_cols.unwrap_or(80)),
            pty_screen: None,
            scanner_report: metadata.scanner_report.clone(),
            sandbox_native: metadata.sandbox_native,
            sandbox_unavailable: metadata.sandbox_native && self.sandbox_marker_present(),
            remote_refusal: remote::remote_refusal(metadata),
            remote_oom_kill: remote::remote_oom_kill(metadata),
            remote_result_warning: remote::remote_result_warning(metadata),
            remote_inputs_captured: metadata
                .remote
                .as_ref()
                .filter(|r| r.explicit_runon)
                .map(|r| r.accepted),
            remote_inputs_copied: metadata.remote.as_ref().is_some_and(|r| r.inputs_copied()),
            phase: metadata
                .remote
                .as_ref()
                .filter(|_| metadata.child_pid.is_none())
                .filter(|_| !metadata.is_terminal())
                .map(|remote| remote::RemotePhase::of(remote).tag()),
            live_descendants: metadata.live_descendants.clone(),
            live_descendants_omitted: metadata.live_descendants_omitted,
            live_descendants_unavailable: live_descendants_unavailable(metadata),
            live_descendants_summary: live_descendants_summary(metadata),
            kill_signaled: false,
            kill_reached: 0,
            kill_state_warning: None,
            remote_cancel: None,
            stop_evidence: None,
            hard_kill: if metadata.remote.is_none() {
                HardKillDeadline::reported(metadata, self.hard_kill_renewable)
            } else {
                None
            },
            elapsed_ms: (!metadata.status.is_terminal())
                .then(|| self.elapsed_for_metadata(metadata).as_millis() as u64),
            remote_job_id: remote_job_id(metadata),
            remote_phase_note: metadata.remote.as_ref().and_then(|_| {
                let now_ms = remote::admission_now_ms(Some(&self.project_root));
                state
                    .remote_admission_progress
                    .as_ref()
                    .filter(|_| remote::awaits_start(metadata))
                    .map(|progress| progress.render(now_ms))
                    .or_else(|| remote::remote_phase_note(metadata, now_ms))
            }),
            remote_not_started: remote::command_not_started(metadata),
        }
    }

    pub(crate) fn is_running(&self) -> bool {
        self.lock_state()
            .map(|state| Self::state_is_running(&state))
            .unwrap_or(false)
    }

    /// [`Self::is_running`] without waiting for the state lock. A contended
    /// task counts as running: its holder may be publishing a transition, and
    /// no terminal state has been observed yet.
    fn try_is_running(&self) -> bool {
        match self.state.try_lock() {
            Ok(state) => Self::state_is_running(&state),
            Err(std::sync::TryLockError::WouldBlock) => true,
            Err(std::sync::TryLockError::Poisoned(poison)) => {
                Self::state_is_running(&poison.into_inner())
            }
        }
    }

    pub(super) fn state_needs_root_reclaim(state: &BgTaskState) -> bool {
        !state.metadata.status.is_terminal()
            || (cfg!(unix)
                && !state.root_reclaim_group_unowned
                && state.metadata.pgid.is_some()
                && (state
                    .metadata
                    .live_descendants
                    .as_ref()
                    .is_none_or(|members| !members.is_empty())
                    || state.metadata.live_descendants_omitted > 0))
    }

    fn state_is_running(state: &BgTaskState) -> bool {
        state.metadata.status == BgTaskStatus::Running
            || (state.metadata.mode == BgMode::Pty
                && state.metadata.status == BgTaskStatus::Killing)
    }

    pub(crate) fn is_terminal(&self) -> bool {
        self.lock_state()
            .map(|state| state.metadata.status.is_terminal())
            .unwrap_or(false)
    }

    /// Whether a kill has released the state lock to signal and reap this
    /// task and has not published its outcome yet.
    pub(crate) fn kill_in_flight(&self) -> bool {
        self.lock_state()
            .map(|state| state.kill_in_flight)
            .unwrap_or(false)
    }

    /// Wait, without holding `state`, until a kill on this task has settled
    /// or the task is terminal, for at most `bound`. Returns at once when no
    /// kill is under way. A piped kill settles when it publishes its outcome.
    /// A PTY kill only signals: the PTY's waiter writes the exit marker and
    /// the watchdog publishes the terminal state from it, so a PTY task
    /// stays `killing` until then and is waited out the same way.
    /// Returns whether it waited.
    pub(super) fn wait_for_kill_settled(&self, bound: Duration) -> bool {
        let Ok(state) = self.lock_state() else {
            return false;
        };
        let unsettled = |state: &mut BgTaskState| {
            !state.metadata.status.is_terminal()
                && (state.kill_in_flight
                    || (state.metadata.mode == BgMode::Pty
                        && state.metadata.status == BgTaskStatus::Killing))
        };
        let mut state = state;
        if !unsettled(&mut state) {
            return false;
        }
        let _ = self
            .kill_settled
            .wait_timeout_while(state, bound, unsettled);
        true
    }

    pub(super) fn finish_local_capture_command(&self) {
        if let Some(command) = self.local_capture_command.get() {
            command.finish();
        }
    }

    pub(super) fn promote_local_capture_command(&self) {
        if let Some(command) = self.local_capture_command.get() {
            command.promote();
        }
    }
}

impl BgTaskRegistry {
    #[cfg(feature = "test-support")]
    pub(crate) fn task_registration_identity_for_test(&self, task_id: &str) -> Option<usize> {
        self.task(task_id).map(|task| Arc::as_ptr(&task) as usize)
    }

    pub fn task_registration_exists(&self, task_id: &str) -> bool {
        self.holds_registered_task(task_id)
    }

    /// Counts and work ages only: no snapshots, output reads, process probes or database access.
    pub fn try_route_census(&self) -> Option<Vec<RouteCensusTask>> {
        let tasks = self.inner.tasks.try_lock().ok()?;
        let watches = self.inner.watch_registry.try_lock().ok()?;
        let now_ms = unix_millis();
        let mut rows = Vec::with_capacity(tasks.total());
        for task in tasks.values() {
            let state = task.state.try_lock().ok()?;
            let metadata = &state.metadata;
            let running = !metadata.status.is_terminal();
            let age_ms = if running {
                0
            } else {
                now_ms.saturating_sub(metadata.finished_at.unwrap_or(metadata.started_at))
            };
            rows.push(RouteCensusTask {
                harness: metadata.harness.clone(),
                session_id: task.session_id.clone(),
                scope: metadata.scope.clone(),
                running,
                active_watches: watches.active_count(&task.task_id),
                last_work_age_ms: age_ms,
            });
        }
        for entry in tasks.compacted() {
            rows.push(RouteCensusTask {
                harness: entry.origin.harness.clone(),
                session_id: entry.origin.session_id.clone(),
                scope: entry.origin.scope.clone(),
                running: false,
                active_watches: watches.active_count(&entry.task_id),
                last_work_age_ms: now_ms
                    .saturating_sub(entry.finished_at.unwrap_or(entry.started_at)),
            });
        }
        Some(rows)
    }

    pub(crate) fn running_tasks(&self) -> Vec<Arc<BgTask>> {
        self.inner
            .watchdog_tasks
            .lock()
            .map(|tasks| tasks.values().cloned().collect())
            .unwrap_or_default()
    }

    /// Find one active task that has the same command and canonical execution
    /// context. The scan stays in the in-memory watchdog index and checks a
    /// fixed number of candidates, so task history cannot slow a spawn.
    pub fn find_running_duplicate(
        &self,
        session_id: &str,
        command: &str,
        project_root: &Path,
        workdir: &Path,
    ) -> Option<DuplicateRunningTask> {
        let candidates = match self.inner.watchdog_tasks.try_lock() {
            Ok(tasks) => tasks
                .values()
                .take(MAX_DUPLICATE_COMMAND_TASKS_TO_CHECK)
                .cloned()
                .collect::<Vec<_>>(),
            Err(std::sync::TryLockError::Poisoned(poison)) => poison
                .into_inner()
                .values()
                .take(MAX_DUPLICATE_COMMAND_TASKS_TO_CHECK)
                .cloned()
                .collect::<Vec<_>>(),
            Err(std::sync::TryLockError::WouldBlock) => return None,
        };
        let root = canonicalized_path(project_root);
        let cwd = canonicalized_path(workdir);
        candidates
            .into_iter()
            .filter_map(|task| {
                let state = match task.state.try_lock() {
                    Ok(state) => state,
                    Err(std::sync::TryLockError::Poisoned(poison)) => poison.into_inner(),
                    Err(std::sync::TryLockError::WouldBlock) => return None,
                };
                let metadata = &state.metadata;
                if metadata.is_terminal()
                    || metadata.command.trim() != command.trim()
                    || canonicalized_path(&metadata.workdir) != cwd
                    || metadata
                        .project_root
                        .as_deref()
                        .map(canonicalized_path)
                        .as_ref()
                        != Some(&root)
                {
                    return None;
                }
                Some(DuplicateRunningTask {
                    task_id: task.task_id.clone(),
                    age: task.started.elapsed(),
                    same_session: task.session_id == session_id,
                })
            })
            .min_by_key(|task| task.age)
    }

    /// Whether any task is still under watch, without waiting: `None` when
    /// the watch map is locked by another thread right now.
    /// Whether the registry still holds any task record, running or
    /// finished. A finished task's output can be compressed again later (a
    /// render that has to be redone, or a completion re-masked for changed
    /// secrets), so its root keeps what that compression needs.
    #[doc(hidden)]
    pub fn has_task_records(&self) -> bool {
        self.inner
            .tasks
            .lock()
            .map(|tasks| tasks.total() > 0)
            .unwrap_or(true)
    }

    /// [`Self::has_task_records`] without waiting: `None` when the task map
    /// is locked.
    #[doc(hidden)]
    pub fn try_has_task_records(&self) -> Option<bool> {
        match self.inner.tasks.try_lock() {
            Ok(tasks) => Some(tasks.total() > 0),
            Err(std::sync::TryLockError::WouldBlock) => None,
            Err(std::sync::TryLockError::Poisoned(_)) => Some(true),
        }
    }

    /// Drop a task's in-memory record, as the delivered-task cleanup does
    /// once the task's retention ends.
    #[cfg(feature = "test-support")]
    pub(crate) fn forget_task_record_for_test(&self, task_id: &str) {
        if let Ok(mut tasks) = self.inner.tasks.lock() {
            tasks.remove(task_id);
        }
    }

    pub(crate) fn try_has_running_tasks(&self) -> Option<bool> {
        match self.inner.watchdog_tasks.try_lock() {
            Ok(tasks) => Some(!tasks.is_empty()),
            Err(std::sync::TryLockError::WouldBlock) => None,
            Err(std::sync::TryLockError::Poisoned(_)) => Some(false),
        }
    }

    /// Non-waiting counterpart of [`Self::kill_running_tasks_for_root`]. Terminal
    /// records awaiting delivery or scratch cleanup do not keep artifacts live;
    /// `metadata.live_descendants` and `live_descendants_omitted` still do. A
    /// terminal group with no sample also waits for the kill worker to sample
    /// it; terminal status can be visible before descendant sampling finishes.
    /// The kill worker checks saved process identities before refreshing those
    /// samples, releasing groups no longer owned by the task. A cached routing
    /// identity avoids filesystem calls or process enumeration on the frame loop.
    pub fn try_has_reclaimable_tasks_for_root(
        &self,
        project_root: &crate::path_identity::ProjectRootId,
    ) -> Option<bool> {
        let tasks = self.inner.tasks.try_lock().ok()?;
        // A task whose processes could still be alive is never compacted.
        for task in tasks.values().filter(|task| {
            reclaim_root_paths_match(&task.project_root, project_root.as_path(), cfg!(windows))
        }) {
            let state = task.state.try_lock().ok()?;
            if BgTask::state_needs_root_reclaim(&state) {
                return Some(true);
            }
        }
        Some(false)
    }

    /// Hand a published task to the watchdog. The unwatched mark goes only
    /// after the insertion, so at every moment one of the two sets lists the
    /// task. The two locks are never held together.
    pub(crate) fn enter_watchdog(&self, task: &Arc<BgTask>) -> Result<(), &'static str> {
        self.inner
            .watchdog_tasks
            .lock()
            .map_err(|_| "background watchdog lock poisoned")?
            .insert(task.task_id.clone(), Arc::clone(task));
        self.forget_unwatched_task(&task.task_id);
        Ok(())
    }

    fn forget_unwatched_task(&self, task_id: &str) {
        if let Ok(mut tasks) = self.inner.tasks.lock() {
            tasks.clear_unwatched(task_id);
        }
    }

    /// Tasks scope discovery must consider besides the watchdog's own. A task
    /// that finished without reaching the watchdog is dropped from the set
    /// here, because a finished task never runs again.
    pub(in crate::bash_background) fn unwatched_tasks(&self) -> Vec<Arc<BgTask>> {
        let tasks: Vec<_> = self
            .inner
            .tasks
            .lock()
            .map(|tasks| tasks.unwatched().cloned().collect())
            .unwrap_or_default();
        tasks
            .into_iter()
            .filter(|task| {
                let finished = task.is_terminal();
                if finished {
                    self.forget_unwatched_task(&task.task_id);
                }
                !finished
            })
            .collect()
    }

    pub(crate) fn retire_watchdog_task(&self, task_id: &str) {
        // Mark an unfinished task before the watchdog lets go of it, so scope
        // discovery can still find it.
        if let Ok(mut tasks) = self.inner.tasks.lock() {
            tasks.mark_unwatched(task_id);
        }
        if let Ok(mut tasks) = self.inner.watchdog_tasks.lock() {
            if let Some(task) = tasks.remove(task_id) {
                super::super::hard_kill_timer::cancel(self, &task);
                aft_base::scope_watch_events::changed(aft_base::scope_watch_events::Source::Shell);
            }
        }
    }

    pub(crate) fn insert_rehydrated_task(
        &self,
        metadata: PersistedTask,
        paths: TaskPaths,
        detached: bool,
    ) -> Result<(), String> {
        let canonical_project_root = canonicalized_path(
            metadata
                .project_root
                .as_deref()
                .unwrap_or(&metadata.workdir),
        );
        self.insert_rehydrated_task_with_root(metadata, paths, detached, canonical_project_root)
    }

    /// Admission and remote-claim holders pass the root resolved before locking.
    /// Rehydrating a failed spawn must not repeat root filesystem I/O under them.
    pub(super) fn insert_rehydrated_task_with_root(
        &self,
        metadata: PersistedTask,
        paths: TaskPaths,
        detached: bool,
        canonical_project_root: PathBuf,
    ) -> Result<(), String> {
        self.insert_registered_task(
            metadata,
            paths,
            detached,
            None,
            canonical_project_root,
            None,
        )
    }

    pub(super) fn insert_registered_task(
        &self,
        mut metadata: PersistedTask,
        paths: TaskPaths,
        detached: bool,
        changed_files: Option<Arc<crate::bash_changed_files::Capture>>,
        canonical_project_root: PathBuf,
        launch_reply: Option<super::launch_reply::LaunchKind>,
    ) -> Result<(), String> {
        let task_id = metadata.task_id.clone();
        let session_id = metadata.session_id.clone();
        let started = started_instant_from_unix_millis(metadata.started_at);
        let time_used = match (
            metadata.program_door_paused_ms.take(),
            metadata.time_used.take(),
        ) {
            // The new process cannot resume the card or authorize its waiting client.
            (Some(used), _) => AwakeTime::with_used(Duration::from_millis(used)),
            (None, Some(time)) => time.resumed(),
            // An older AFT saved only the start.
            (None, None) => AwakeTime::with_used(started.elapsed()),
        };
        let renewable = metadata.default_hard_kill;
        // A worker may have been waiting on this task when AFT stopped, and
        // its last renewal may have reached the record up to a minute late,
        // or the downtime itself may have outlasted the recorded limit. Grant
        // one worker wait window from now, so a watched build is not killed
        // the moment AFT comes back; the worker's next wait renews it again,
        // and if none comes the task is killed one window later. A caller's
        // explicit `timeout` is never extended.
        if renewable && !metadata.status.is_terminal() {
            if let Some(limit) = metadata.timeout_ms {
                let window = self.inner.worker_wait_window_ms.load(Ordering::Relaxed);
                let granted = (time_used.elapsed().as_millis() as u64).saturating_add(window);
                metadata.timeout_ms = Some(limit.max(granted));
            }
        }
        metadata.time_used = (!metadata.status.is_terminal()).then_some(time_used);
        if metadata.cancelled_call_unannounced {
            self.index_cancelled_call(&session_id, &task_id);
        }
        let recovered_terminal = metadata.status.is_terminal().then(|| metadata.clone());
        #[cfg(any(test, feature = "test-support"))]
        wait_on_rehydrated_registration_gate_for_test(&task_id);
        let mut task = self.build_rehydrated_task(
            metadata,
            paths.clone(),
            detached,
            changed_files,
            canonical_project_root,
        );
        self.record_live_delivery_session(&task.session_id);
        self.remember_session_harness(&task);
        // A watch's single-record recovery can race configure replay. Keep the
        // first registered task and its runtime instead of replacing its state
        // with another disk snapshot (or orphaning an authoritative child).
        let task = {
            let mut tasks = self
                .inner
                .tasks
                .lock()
                .map_err(|_| "background task registry lock poisoned".to_string())?;
            if tasks.holds(&task_id) {
                return Ok(());
            }
            // Only the registration winner may initialize the shared reply.
            // Its state is still exclusively owned, so publication cannot
            // wait on task state or overwrite a newer registered writer.
            let state = task
                .state
                .get_mut()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            task.drain_reply
                .publish_metadata(&state.metadata, renewable);
            let task = Arc::new(task);
            // A task can publish a completion as soon as it is visible to the watchdog.
            if let Some(kind) = launch_reply {
                super::super::CURRENT_SPAWN_RECEIPT.with(|slot| {
                    if let Some(reply) =
                        slot.borrow().as_ref().and_then(|r| r.launch_reply.as_ref())
                    {
                        reply.hold(self, Arc::clone(&task), kind);
                    }
                });
            }
            tasks.insert(task_id.clone(), Arc::clone(&task));
            task
        };
        aft_base::scope_watch_events::changed(aft_base::scope_watch_events::Source::Shell);
        self.inner
            .cleanup_queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push_back(task_id.clone());
        if task.is_running() || !self.cleanup_terminal_task_temp(&task).unwrap_or(false) {
            self.enter_watchdog(&task)?;
            super::super::hard_kill_timer::arm(self, &task);
        }
        // Re-arm durable pattern watches after the task is addressable again so
        // gap matches (bytes written while the bridge was down) are scanned and
        // pending undelivered matches are re-pushed.
        self.rearm_persisted_watches(&task);
        if let Some(metadata) = recovered_terminal {
            self.publish_uncaptured_drain_terminal(&task, &metadata);
            if let Some(harness) = metadata
                .harness
                .as_deref()
                .or_else(|| task.db_harness.as_deref())
            {
                if let Ok(row) = metadata.to_bash_task_row(harness, &paths) {
                    self.settle_recovered_call(&metadata, &paths, row);
                }
            }
        }
        Ok(())
    }

    /// The in-memory task for a saved record. The caller registers it.
    pub(super) fn build_rehydrated_task(
        &self,
        metadata: PersistedTask,
        paths: TaskPaths,
        detached: bool,
        changed_files: Option<Arc<crate::bash_changed_files::Capture>>,
        canonical_project_root: PathBuf,
    ) -> BgTask {
        let task_id = metadata.task_id.clone();
        let session_id = metadata.session_id.clone();
        let started = started_instant_from_unix_millis(metadata.started_at);
        let renewable = metadata.default_hard_kill;
        let persisted_hard_kill_ms = metadata.timeout_ms.unwrap_or(0);
        let suppress_replayed_running_reminder = metadata.status == BgTaskStatus::Running;
        let mode = metadata.mode.clone();
        let terminal_already_delivered =
            metadata.status.is_terminal() && metadata.completion_delivered;
        BgTask {
            #[cfg(windows)]
            local_secret_job: Mutex::new(None),
            #[cfg(windows)]
            local_secret_job_released: std::sync::Condvar::new(),
            local_secret_listeners: Mutex::new(Some(Vec::new())),
            #[cfg(windows)]
            windows_job: scope_spawn::reopen_windows_job_on_replay(&metadata),
            start_view: Mutex::new(None),
            #[cfg(unix)]
            provider_preflight: Mutex::new(None),
            changed_files,
            settings_watch: None,
            #[cfg(target_os = "linux")]
            control_rollback: Mutex::new(
                metadata
                    .control_rollback
                    .clone()
                    .map(super::super::control_rollback::PendingCapture::Recovered),
            ),
            completion_secrets: Mutex::new(None),
            launched_here: AtomicBool::new(false),
            db_write_order: DbWriteOrder::for_task(&session_id, &task_id),
            shell_output: Default::default(),
            db_harness: metadata.harness.clone(),
            launching_identity: metadata.launching_identity.clone(),
            scope_key: metadata
                .lifecycle_scope()
                .map(task_records::ScopeKey::from_stamp),
            task_id: task_id.clone(),
            session_id,
            artifact_root: canonical_artifact_root(&paths),
            project_root: canonical_project_root,
            started,
            recorded_started_at: metadata.started_at,
            terminal_reader_done: Arc::new(AtomicBool::new(true)),
            // A task reloaded after a restart has no caller waiting on it any
            // more, so it runs as a background task and holds a slot. A remote
            // launch, which registers through here too, sets its own.
            holds_background_slot: AtomicBool::new(true),
            hard_kill_renewable: renewable,
            drain_reply: self.drain_reply_slot(&metadata.task_id, &metadata.session_id),
            persisted_hard_kill_ms: AtomicU64::new(persisted_hard_kill_ms),
            last_reminder_at: Mutex::new(suppress_replayed_running_reminder.then(Instant::now)),
            terminal_at: Mutex::new(metadata.finished_at.map(started_instant_from_unix_millis)),
            terminal_published: AtomicBool::new(metadata.is_terminal()),
            terminal_image_cleaned: AtomicBool::new(false),
            terminal_notification: Mutex::new(TerminalNotification {
                routed: terminal_already_delivered,
                ..TerminalNotification::default()
            }),
            terminal_notification_sent: Default::default(),
            notice_registry: Mutex::new(None),
            exit_marker_probe: Mutex::new(Default::default()),
            poll_artifacts: Default::default(),
            #[cfg(unix)]
            adopted_exit: Mutex::new(Default::default()),
            terminal_persist_dirty: AtomicBool::new(false),
            timeout_kill_queued: AtomicBool::new(false),
            kill_settled: std::sync::Condvar::new(),
            descendant_sample_saved: std::sync::Condvar::new(),
            remote_cancel_notify: tokio::sync::Notify::new(),
            remote_control: remote::stream_wait::ControlChanges::for_status(&metadata.status),
            person_stopped: Default::default(),
            local_capture_command: Default::default(),
            runon_copy_overlaps: Mutex::default(),
            staged_probe: Mutex::default(),
            earlier_step_calls: Default::default(),
            remote_launch_ready: AtomicBool::new(false),
            runon_launch_state: Mutex::new(None),
            remote_worker_running: AtomicBool::new(false),
            terminal_render: Mutex::new(false),
            terminal_render_ready: Default::default(),
            state: Mutex::new(BgTaskState {
                remote_admission_progress: None,
                temp_cleanup: None,
                temp_cleanup_retry: Default::default(),
                removed_temp_dir: None,
                scratch_released: false,
                awaited_runtime: awaited_work::Runtime::spawning(&metadata),
                metadata,
                runtime: if mode == BgMode::Pty {
                    TaskRuntime::Pty(None)
                } else {
                    TaskRuntime::Piped(None)
                },
                io_handles: None,
                detached,
                // Replay path: we never observed the child handle's exit
                // in this process (the previous AFT process did, but its
                // observation didn't survive restart). Leave this false so
                // the second-pass reap falls through to the
                // `is_process_alive(child_pid)` probe rather than declaring
                // failure based on stale evidence.
                child_exit_observed: false,
                descendant_sampling_started: false,
                descendant_sample_pending: false,
                launcher_stays: false,
                launch_failure_written: false,
                root_reclaim_group_unowned: false,
                kill_in_flight: false,
                program_door_wait: None,
                buffer: BgBuffer::registered(&paths, mode),
                display_text_cache: Default::default(),
                terminal_output_cache: None,
                agent_terminal_preview: None,
                terminal_output_revision: 0,
                terminal_output_cache_bytes: 0,
                pending_terminal_override: None,
            }),
            paths,
        }
    }

    /// The registered task's full record. For a finished task held as a compact
    /// entry this reads its saved files, so callers must not hold a
    /// registry-wide lock, and code that only asks whether a task exists or has
    /// finished uses `holds_registered_task` or `compact_task` instead.
    pub(crate) fn task(&self, task_id: &str) -> Option<Arc<BgTask>> {
        validate_task_id(task_id).ok()?;
        match self.registered_task(task_id)? {
            compact_tasks::Registered::Full(task) => Some(task),
            compact_tasks::Registered::Compact(entry) => self.load_compact_task(&entry),
        }
    }

    /// Whether this registry holds the task. Each project root has its own
    /// registry, and a codemode program's shell calls run on its head's root,
    /// so a withdraw arriving on the program's own root uses this to find the
    /// registry that can kill the task.
    pub fn holds_task(&self, task_id: &str) -> bool {
        self.holds_registered_task(task_id)
    }

    /// Check tracked work without recovering task records or reading output.
    /// A terminal shell can leave descendants alive, so refresh a surviving or
    /// unknown process-group sample before treating the whole task as finished.
    /// Run this outside the SUBC connection's frame-reading loop: state locks and process-group sampling can wait.
    pub(crate) fn has_live_task_processes(&self, task_id: &str, session_id: &str) -> bool {
        let Some(task) = self.task_for_session(task_id, session_id) else {
            return false;
        };
        let needs_sample = {
            let state = task
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !state.metadata.status.is_terminal() {
                return true;
            }
            state.metadata.mode == BgMode::Pipes
                && state.metadata.pgid.is_some()
                && (state
                    .metadata
                    .live_descendants
                    .as_ref()
                    .is_none_or(|members| !members.is_empty())
                    || state.metadata.live_descendants_omitted > 0)
        };
        needs_sample
            && self
                .sample_task_process_group(&task)
                .is_none_or(|listing| !listing.is_clean())
    }

    /// True when the task has reached a terminal state or is no longer in the
    /// registry at all.
    pub(crate) fn is_task_terminal(&self, task_id: &str) -> bool {
        self.compact_task(task_id).is_some()
            || self.task(task_id).is_none_or(|task| task.is_terminal())
    }

    /// The task a requester started under `call_key`: the `(requester,
    /// call_key)` pair a consumer uses to recognise its own call. A call that
    /// came without a key is found under its task id, which stands in for it.
    #[cfg(feature = "test-support")]
    pub fn task_id_for_call_key(&self, requester: &str, call_key: &str) -> Option<String> {
        let compacted = self.compact_tasks_where(|entry| {
            entry
                .call_key
                .as_ref()
                .is_some_and(|recorded| recorded.requester == requester && recorded.key == call_key)
        });
        if let Some(entry) = compacted.first() {
            return Some(entry.task_id.clone());
        }
        self.task_arcs().into_iter().find_map(|task| {
            let state = task.lock_state().ok()?;
            let recorded = state.metadata.call_key.as_ref()?;
            (recorded.requester == requester && recorded.key == call_key)
                .then(|| task.task_id.clone())
        })
    }

    /// The requester and call key recorded on a task.
    pub fn task_call_key(&self, task_id: &str) -> Option<super::super::TaskCallKey> {
        if let Some(entry) = self.compact_task(task_id) {
            return entry.call_key.as_deref().cloned();
        }
        let task = self.task(task_id)?;
        let state = task.lock_state().ok()?;
        state.metadata.call_key.clone()
    }

    pub(super) fn task_for_session(&self, task_id: &str, session_id: &str) -> Option<Arc<BgTask>> {
        validate_task_id(task_id).ok()?;
        match self.registered_task(task_id)? {
            compact_tasks::Registered::Full(task) => Some(task),
            // Decide from the entry, so another session's request reads nothing.
            compact_tasks::Registered::Compact(entry) if entry.visible_to(self, session_id) => {
                self.load_compact_task(&entry)
            }
            compact_tasks::Registered::Compact(_) => None,
        }
        .filter(|task| {
            task.session_id == session_id
                && super::super::TaskIdentity::allows_current(
                    self.task_effective_owner(task).as_ref(),
                )
        })
    }

    pub(super) fn task_launching_identity(
        &self,
        session_id: &str,
        task_id: &str,
    ) -> Option<super::super::TaskIdentity> {
        self.task_launching_identity_in_harness(session_id, task_id, None)
    }

    pub(super) fn task_launching_identity_in_harness(
        &self,
        session_id: &str,
        task_id: &str,
        harness_override: Option<&str>,
    ) -> Option<super::super::TaskIdentity> {
        self.task_launching_identity_record(session_id, task_id, harness_override)
            .flatten()
    }

    pub(super) fn task_launching_identity_record(
        &self,
        session_id: &str,
        task_id: &str,
        harness_override: Option<&str>,
    ) -> Option<Option<super::super::TaskIdentity>> {
        match self.registered_task(task_id) {
            Some(compact_tasks::Registered::Full(task)) => {
                return (task.session_id == session_id).then(|| self.task_effective_owner(&task));
            }
            Some(compact_tasks::Registered::Compact(entry)) => {
                return (entry.origin.session_id == session_id)
                    .then(|| entry.effective_owner(self));
            }
            None => {}
        }
        let (harness, pool) = self.db_harness_and_pool_for_task_id(session_id, task_id)?;
        let harness = harness_override.unwrap_or(&harness);
        let conn = pool.lock().ok()?;
        let row = crate::db::bash_tasks::get_bash_task(&conn, &harness, session_id, task_id)
            .ok()
            .flatten()?;
        serde_json::from_str::<PersistedTask>(&row.metadata)
            .ok()
            .map(|mut task| {
                task.harness.get_or_insert(harness.to_owned());
                self.metadata_effective_owner(&task)
            })
    }

    pub(super) fn task_identity_allows_current(&self, session_id: &str, task_id: &str) -> bool {
        match self.task_launching_identity_record(session_id, task_id, None) {
            Some(owner) => super::super::TaskIdentity::allows_current(owner.as_ref()),
            None => super::super::TaskIdentity::current().is_none(),
        }
    }

    /// Test access to a task's shared state, so a test can hold its state
    /// mutex the way the watchdog does while it persists the task.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn task_for_test(&self, task_id: &str) -> Option<Arc<BgTask>> {
        self.task(task_id)
    }

    /// Health counts without waiting on any registry lock: `None` when the
    /// task map or completion queue is contended. Per-task state is read with
    /// a try-lock too, because a kill holds a task's state lock while it
    /// signals and reaps the process group, which can take seconds. The health
    /// rollup calls this while it is building a root summary, and waiting here
    /// once kept that rollup, and the frame loop behind it, stalled for the
    /// whole kill.
    pub fn try_health_counts(&self) -> Option<BgTaskHealthCounts> {
        let running = self
            .inner
            .tasks
            .try_lock()
            .ok()
            .map(|tasks| tasks.values().filter(|task| task.try_is_running()).count())?;
        let pending_completions = self.inner.completions.try_lock().ok().map(|q| q.len())?;
        let retained_scratch = self.try_retained_scratch_health()?;
        let project_replay_failures = self
            .inner
            .project_replay_scan
            .try_lock()
            .ok()?
            .as_ref()
            .map(|cursor| {
                let now = Instant::now();
                let mut failures: Vec<_> = cursor
                    .failures
                    .iter()
                    .map(|(session_id, failure)| ProjectReplayFailureHealth {
                        session_dir: session_tasks_dir(&cursor.storage_dir, session_id),
                        reason: failure.reason,
                        error: failure.error.clone(),
                        attempts: failure.attempts,
                        retry_after_ms: failure.retry_at.saturating_duration_since(now).as_millis()
                            as u64,
                    })
                    .collect();
                failures.sort_by(|a, b| a.session_dir.cmp(&b.session_dir));
                failures
            })
            .unwrap_or_default();
        Some(BgTaskHealthCounts {
            project_replay_failures,
            retained_scratch,
            running,
            pending_completions,
            retired_undelivered_completions: self
                .inner
                .retired_undelivered_completions
                .load(Ordering::Relaxed),
        })
    }

    /// Estimate resident bash output caches without reading disk-backed task
    /// streams. Spill files are deliberately excluded because they do not
    /// occupy the daemon heap.
    pub fn estimated_memory(&self) -> crate::memory::MemoryEstimate {
        let mut sessions = HashSet::new();
        let (tasks, task_count) = match self.inner.tasks.try_lock() {
            Ok(tasks) => {
                sessions.extend(
                    tasks
                        .compacted()
                        .map(|entry| entry.origin.session_id.clone()),
                );
                (tasks.values().cloned().collect::<Vec<_>>(), tasks.total())
            }
            Err(_) => return crate::memory::MemoryEstimate::busy(),
        };
        let mut bytes = 0u64;
        let mut terminal_output_caches = 0usize;
        for task in &tasks {
            sessions.insert(task.session_id.clone());
            let state = match task.state.try_lock() {
                Ok(state) => state,
                Err(_) => return crate::memory::MemoryEstimate::busy(),
            };
            if state.terminal_output_cache.is_some() {
                terminal_output_caches = terminal_output_caches.saturating_add(1);
                bytes = bytes.saturating_add(state.terminal_output_cache_bytes);
            }
        }
        let completion_count = match self.inner.completions.try_lock() {
            Ok(completions) => {
                for completion in completions.iter() {
                    sessions.insert(completion.session_id.clone());
                    bytes = bytes.saturating_add(completion_estimated_bytes(completion));
                }
                completions.len()
            }
            Err(_) => return crate::memory::MemoryEstimate::busy(),
        };

        let (replay_memo_entries, replay_memo_bytes) =
            match self.inner.project_replay_memo.try_lock() {
                Ok(memo) => memo.memory(),
                Err(_) => return crate::memory::MemoryEstimate::busy(),
            };
        crate::memory::MemoryEstimate::estimated(bytes.saturating_add(replay_memo_bytes))
            .count("tasks", task_count)
            .count("sessions", sessions.len())
            .count("terminal_output_caches", terminal_output_caches)
            .count("completion_caches", completion_count)
            .count("replay_memo_directories", replay_memo_entries)
            .count_u64("replay_memo_bytes", replay_memo_bytes)
            .count_u64("output_ring_bytes", 0)
    }

    /// Serialize background admission until the new task is registered.
    pub(crate) fn background_admission_guard(
        &self,
        slot: super::super::TaskSlot,
    ) -> Option<std::sync::MutexGuard<'_, ()>> {
        // Hold admission through insertion, so concurrent launches cannot
        // both observe the same free slot. Foreground launches do not queue.
        matches!(slot, super::super::TaskSlot::Background { .. }).then(|| {
            self.inner
                .background_admission
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
        })
    }

    /// Checks whether a launch may start: a foreground command always may; a
    /// background launch may while fewer than `max` tasks hold background
    /// slots in this registry (one project root, all sessions). The refusal
    /// lists the caller's own slot holders and how to free one, so the agent
    /// can act on it without another call. The typed refusal maps to
    /// `background_task_limit_exceeded` without inspecting diagnostic text.
    #[cfg(test)]
    pub(crate) fn check_background_slot(
        &self,
        slot: super::super::TaskSlot,
        session_id: &str,
    ) -> Result<(), String> {
        self.check_background_slot_typed(slot, session_id)
            .map_err(|error| error.to_string())
    }

    pub(crate) fn check_background_slot_typed(
        &self,
        slot: super::super::TaskSlot,
        session_id: &str,
    ) -> Result<(), RegistryError> {
        let super::super::TaskSlot::Background { max } = slot else {
            return Ok(());
        };
        let mut holders = self.background_slot_holders(session_id);
        if holders.own.len() + holders.other_sessions < max {
            return Ok(());
        }
        // Oldest first, since rows beyond the listing limit are only counted.
        holders
            .own
            .sort_by_key(|holder| std::cmp::Reverse(holder.age));
        Err(RegistryError::TaskLimit(format_background_slot_refusal(
            &holders.own,
            holders.other_sessions,
            max,
        )))
    }

    /// Running tasks that hold a background slot, split into the caller's own
    /// (listed in a refusal) and a count of other sessions' (never described:
    /// a session, possibly an untrusted bind, must not observe another
    /// session's commands, and cannot kill its tasks anyway). A foreground
    /// command its caller is still waiting on holds no slot.
    pub(super) fn background_slot_holders(&self, session_id: &str) -> SlotHolders {
        let mut holders = SlotHolders {
            own: Vec::new(),
            other_sessions: 0,
        };
        for task in self.task_arcs() {
            if !task.holds_background_slot.load(Ordering::SeqCst) {
                continue;
            }
            let Ok(state) = task.lock_state() else {
                continue;
            };
            if !BgTask::state_is_running(&state) {
                continue;
            }
            if task.session_id == session_id {
                holders.own.push(BackgroundSlotHolder {
                    task_id: task.task_id.clone(),
                    command: state.metadata.command.clone(),
                    age: task.started.elapsed(),
                });
            } else {
                holders.other_sessions += 1;
            }
        }
        holders
    }

    /// The full records. Finished tasks held as compact entries are not among
    /// them; a caller that also needs those asks `compact_tasks_where`.
    pub(super) fn task_arcs(&self) -> Vec<Arc<BgTask>> {
        self.inner
            .tasks
            .lock()
            .map(|tasks| tasks.values().cloned().collect())
            .unwrap_or_default()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn pause_watchdog_registration_for_test(
        &self,
    ) -> (tokio::sync::oneshot::Receiver<String>, impl Drop) {
        struct Release(std::sync::mpsc::Sender<()>);
        impl Drop for Release {
            fn drop(&mut self) {
                let _ = self.0.send(());
            }
        }
        let (arrived, arrival) = tokio::sync::oneshot::channel();
        let (release, released) = std::sync::mpsc::channel();
        let previous = self
            .inner
            .before_watchdog_registration
            .lock()
            .unwrap()
            .replace((arrived, released));
        assert!(
            previous.is_none(),
            "watchdog registration is already paused"
        );
        (arrival, Release(release))
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(super) fn wait_before_watchdog_registration_for_test(&self, task_id: &str) {
        let gate = self
            .inner
            .before_watchdog_registration
            .lock()
            .unwrap()
            .take();
        if let Some((arrived, release)) = gate {
            let _ = arrived.send(task_id.to_string());
            release
                .recv_timeout(Duration::from_secs(30))
                .expect("watchdog registration test controller");
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(super) fn wait_before_bootstrap_release_for_test(&self, task_id: &str) {
        let gate = self.inner.before_bootstrap_release.lock().unwrap().take();
        if let Some((arrived, release)) = gate {
            arrived.send(task_id.to_string()).unwrap();
            release
                .recv_timeout(Duration::from_secs(30))
                .expect("bootstrap release test controller");
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn task_json_path(&self, task_id: &str, session_id: &str) -> Option<PathBuf> {
        self.task_for_session(task_id, session_id)
            .map(|task| task.paths.json.clone())
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn task_exit_path(&self, task_id: &str, session_id: &str) -> Option<PathBuf> {
        self.task_for_session(task_id, session_id)
            .map(|task| task.paths.exit.clone())
    }
}
