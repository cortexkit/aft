use super::*;

/// When a result found after a command's end reaches its saved record.
///
/// The end itself is saved at once. What AFT learns within the next
/// milliseconds is collected: `finish_terminal_transition` saves the check of
/// the process group, the delete time of the scratch folder and the preview of
/// the output together. Until then `terminal_persist_dirty` says that the task
/// in memory is ahead of its record. If AFT stops in between, recovery finds a
/// finished task without these results and works them out again.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SaveResult {
    Now,
    WithFinish,
}

impl BgTaskRegistry {
    /// Retry the terminal write and report whether scratch settlement finished.
    /// The watchdog reuses that result instead of polling scratch a second time.
    pub(crate) fn retry_terminal_persist(&self, task: &BgTask) -> std::io::Result<bool> {
        let scratch_settled = self.cleanup_terminal_task_temp(task)?;
        self.save_owed_terminal_state(task)?;
        Ok(scratch_settled)
    }

    /// Save a finished task whose record is behind the task in memory.
    pub(super) fn save_owed_terminal_state(&self, task: &BgTask) -> std::io::Result<()> {
        if !task.terminal_persist_dirty.load(Ordering::SeqCst) {
            return Ok(());
        }
        #[cfg(test)]
        TERMINAL_PERSIST_AFTER_DIRTY_CHECK.with(|slot| {
            if let Some(hook) = slot.borrow_mut().take() {
                hook();
            }
        });
        let mut db = DeferredDbWrites::new(self, task);
        let state = task
            .lock_state()
            .unwrap_or_else(|poison| poison.into_inner());
        // Another retry or scratch-cleanup write may have succeeded after
        // the fast check above. Dirty state is changed under this same lock.
        if task.terminal_persist_dirty.load(Ordering::SeqCst) && state.metadata.is_terminal() {
            self.persist_task_locked(task, &state.metadata, &mut db)?;
            task.terminal_persist_dirty.store(false, Ordering::SeqCst);
        }
        Ok(())
    }

    /// Save `metadata`, which the caller changed under the task's state lock,
    /// now or with the results collected after the command's end.
    pub(super) fn save_result_locked(
        &self,
        task: &BgTask,
        metadata: &PersistedTask,
        when: SaveResult,
        db: &mut DeferredDbWrites<'_>,
    ) -> std::io::Result<()> {
        if when == SaveResult::WithFinish {
            task.drain_reply
                .publish_metadata(metadata, task.hard_kill_renewable);
            task.terminal_persist_dirty.store(true, Ordering::SeqCst);
            return Ok(());
        }
        let saved = self.persist_task_locked(task, metadata, db);
        task.terminal_persist_dirty
            .store(saved.is_err(), Ordering::SeqCst);
        saved
    }
}
