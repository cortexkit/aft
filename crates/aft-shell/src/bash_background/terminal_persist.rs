use super::*;

impl BgTaskRegistry {
    /// Retry the terminal write and report whether scratch settlement finished.
    /// The watchdog reuses that result instead of polling scratch a second time.
    pub(crate) fn retry_terminal_persist(&self, task: &BgTask) -> std::io::Result<bool> {
        let scratch_settled = self.cleanup_terminal_task_temp(task)?;
        if !task.terminal_persist_dirty.load(Ordering::SeqCst) {
            return Ok(scratch_settled);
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
        Ok(scratch_settled)
    }
}
