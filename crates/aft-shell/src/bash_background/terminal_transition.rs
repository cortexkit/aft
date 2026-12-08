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
        let stopped = fate_known
            && pgid.is_some_and(|pgid| {
                live_process_group_members(pgid).is_ok_and(|listing| listing.is_clean())
            })
            && (!scoped
                || self
                    .inner
                    .task_scopes
                    .get(&task.task_id)
                    .is_some_and(|scope| !scope.has_members()));
        let capture = slot.take().expect("rollback slot checked under lock");
        if let Some(note) = capture.finish(stopped) {
            let mut db = DeferredDbWrites::new(self, task);
            if let Ok(mut state) = task.lock_state() {
                let text = state
                    .metadata
                    .execution_note
                    .get_or_insert_with(String::new);
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(&note);
                if let Err(error) = self.persist_task_locked(task, &state.metadata, &mut db) {
                    crate::slog_warn!(
                        "failed to persist project control rollback for {}: {error}",
                        task.task_id
                    );
                }
            }
        }
    }

    pub(super) fn sample_task_process_group(&self, task: &Arc<BgTask>) -> Option<GroupListing> {
        let pgid = task.lock_state().ok().map(|state| state.metadata.pgid)?;
        let sample = match pgid {
            Some(pgid) => {
                #[cfg(test)]
                self.inner
                    .process_group_sample_count
                    .fetch_add(1, Ordering::SeqCst);
                live_process_group_members(pgid)
            }
            None => Err(LiveDescendantsUnavailable::without_group()),
        };
        let mut db = DeferredDbWrites::new(self, task);
        if let Ok(mut state) = task.lock_state() {
            record_group_check(&mut state.metadata, &sample);
            if let Err(error) = self.persist_task_locked(task, &state.metadata, &mut db) {
                crate::slog_warn!(
                    "failed to persist live descendants for {}: {error}",
                    task.task_id
                );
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
