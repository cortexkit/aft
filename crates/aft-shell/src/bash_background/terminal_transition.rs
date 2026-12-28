use super::*;

impl BgTaskRegistry {
    #[cfg(target_os = "linux")]
    pub(super) fn settle_project_controls(&self, task: &Arc<BgTask>) {
        // The watchdog, a terminal reader and a kill can all observe exit. None
        // may publish the terminal result until the sole rollback has finished.
        let mut slot = task
            .control_rollback
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if slot.is_none() {
            return;
        }
        let (pgid, scoped, fate_known) = {
            let Ok(state) = task.lock_state() else { return };
            if !state.metadata.status.is_terminal() || state.kill_in_flight {
                return;
            }
            (
                state.metadata.pgid,
                state.metadata.task_scope_runtime_ms.is_some(),
                state.metadata.status != BgTaskStatus::FateUnknown,
            )
        };
        let stopped = fate_known && self.project_control_task_stopped(&task.task_id, pgid, scoped);
        let capture = slot.take().expect("rollback slot checked under lock");
        let note = capture.finish(&task.paths, &task.project_root, stopped);
        let mut db = DeferredDbWrites::new(self, task);
        if let Ok(mut state) = task.lock_state() {
            state.metadata.control_rollback = None;
            task.finish_settings_watch(&mut state.metadata);
            append_rollback_note(&mut state.metadata, note);
            if let Err(error) = self.persist_task_locked(task, &state.metadata, &mut db) {
                crate::slog_warn!(
                    "failed to persist project control rollback for {}: {error}",
                    task.task_id
                );
                return;
            }
        } else {
            return;
        }
        drop(db);
        super::super::control_rollback::DurableCapture::remove_files(&task.paths);
    }

    #[cfg(target_os = "linux")]
    fn project_control_task_stopped(&self, task_id: &str, pgid: Option<i32>, scoped: bool) -> bool {
        pgid.is_some_and(|pgid| {
            live_process_group_members(pgid).is_ok_and(|listing| listing.is_clean())
        }) && (!scoped
            // A command that ended while AFT was down left no registered
            // scope, and usually none at all.
            || self
                .inner
                .task_scopes
                .resolve_handle(task_id, None)
                .is_ok_and(|scope| scope.is_none_or(|scope| !scope.has_members())))
    }

    #[cfg(target_os = "linux")]
    fn settle_replayed_project_controls(
        &self,
        metadata: &mut PersistedTask,
        paths: &TaskPaths,
    ) -> Result<(), String> {
        let Some(saved) = metadata.control_rollback.take() else {
            return Ok(());
        };
        if metadata.pgid.is_some() || metadata.status == BgTaskStatus::FateUnknown {
            let project = canonicalized_path(
                metadata
                    .project_root
                    .as_deref()
                    .unwrap_or(&metadata.workdir),
            );
            let stopped = metadata.status != BgTaskStatus::FateUnknown
                && self.project_control_task_stopped(
                    &metadata.task_id,
                    metadata.pgid,
                    metadata.task_scope_runtime_ms.is_some(),
                );
            use super::super::control_rollback::PendingCapture;
            let note = PendingCapture::Recovered(saved).finish(paths, &project, stopped);
            append_rollback_note(metadata, note);
        }
        self.persist_task(paths, metadata)
            .map_err(|error| error.to_string())?;
        super::super::control_rollback::DurableCapture::remove_files(paths);
        Ok(())
    }

    pub(super) fn enqueue_replay_completion_if_needed(
        &self,
        metadata: &mut PersistedTask,
        paths: &TaskPaths,
        binding_session_id: &str,
    ) -> Result<(), String> {
        #[cfg(target_os = "linux")]
        if metadata.status.is_terminal() {
            self.settle_replayed_project_controls(metadata, paths)?;
        }
        if metadata.status.is_terminal()
            && !metadata.completion_delivered
            && metadata.launching_identity.is_none()
            && self.should_retire_foreign_completion(&metadata.session_id, binding_session_id)
        {
            metadata.completion_delivered = true;
            self.persist_task(paths, metadata).map_err(|error| {
                format!(
                    "failed to retire orphaned background completion {}: {error}",
                    metadata.task_id
                )
            })?;
            let _ = self.remove_pending_completion(&metadata.task_id);
            self.ack_persisted_watches_for_task(&metadata.session_id, &metadata.task_id, true);
            crate::slog_info!(
                "retired orphaned background completion: task_id={} originating_session={}",
                metadata.task_id,
                metadata.session_id
            );
            return Ok(());
        }

        self.enqueue_completion_if_needed(metadata, Some(paths), false);
        Ok(())
    }

    pub(super) fn sample_task_process_group(&self, task: &Arc<BgTask>) -> Option<GroupListing> {
        self.check_task_process_group(task, SaveResult::Now)
    }

    /// Check a task's process group and keep the result. A process that
    /// outlived its command is saved at once whatever `when` says: the finish
    /// first gives it a grace period, and if AFT stopped meanwhile, only the
    /// record would tell which processes still belong to the task.
    pub(super) fn check_task_process_group(
        &self,
        task: &Arc<BgTask>,
        when: SaveResult,
    ) -> Option<GroupListing> {
        let (pgid, launcher_stays) = task.lock_state().ok().map(|mut state| {
            // The report goes with the task's handles, before the last check.
            let reported = state.io_handles.as_ref().map(TaskIoHandles::enforced);
            state.launcher_stays |= reported.is_some_and(|enforced| enforced.makes_connections);
            (state.metadata.pgid, state.launcher_stays)
        })?;
        let sample = match pgid {
            Some(pgid) => {
                #[cfg(test)]
                self.inner
                    .process_group_sample_count
                    .fetch_add(1, Ordering::SeqCst);
                if launcher_stays {
                    live_command_members(pgid)
                } else {
                    live_process_group_members(pgid)
                }
            }
            None => Err(LiveDescendantsUnavailable::without_group()),
        };
        let mut db = DeferredDbWrites::new(self, task);
        if let Ok(mut state) = task.lock_state() {
            let changed = record_group_check(&mut state.metadata, &sample);
            // Each scope census checks a finished command that left a process
            // running, so a check that found nothing new writes nothing. A
            // result whose write failed is still owed and is written again.
            if changed || task.terminal_persist_dirty.load(Ordering::SeqCst) {
                let survivors = sample
                    .as_ref()
                    .is_ok_and(|listing| !listing.shows_no_survivor());
                let when = if survivors { SaveResult::Now } else { when };
                if let Err(error) = self.save_result_locked(task, &state.metadata, when, &mut db) {
                    crate::slog_warn!(
                        "failed to persist live descendants for {}: {error}",
                        task.task_id
                    );
                }
            }
            state.descendant_sample_pending = false;
        }
        task.descendant_sample_saved.notify_all();
        sample.ok()
    }

    pub(super) fn publish_uncaptured_drain_terminal(
        &self,
        task: &Arc<BgTask>,
        metadata: &PersistedTask,
    ) {
        if metadata
            .remote
            .as_ref()
            .is_some_and(|remote| remote.explicit_runon && !remote.accepted)
        {
            // Publish the terminal diagnostics, hints and bounded-output metadata
            // in the snapshot. The caller renders the reply without taking
            // task-state locks.
            let snapshot = self.snapshot_with_terminal_cache(
                task,
                super::super::output::RUNNING_OUTPUT_PREVIEW_BYTES,
            );
            let reply = Arc::new(snapshot);
            task.drain_reply
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .uncaptured_terminal = Some(reply);
        }
    }
}

#[cfg(target_os = "linux")]
fn append_rollback_note(metadata: &mut PersistedTask, note: Option<String>) {
    if let Some(note) = note {
        let text = metadata.execution_note.get_or_insert_with(String::new);
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&note);
    }
}
