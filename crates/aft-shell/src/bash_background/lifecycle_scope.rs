//! Process-lifetime scope tracking, separate from immutable spawn authority.

use super::*;

impl BgTaskRegistry {
    /// Find held task scopes, including published tasks whose process is still
    /// starting. Run away from daemon frame dispatch: acquiring registry locks
    /// and checking whether descendant processes remain alive can block.
    #[doc(hidden)]
    pub fn live_scope_stamps(&self) -> Vec<subc_protocol::scope::ScopeStamp> {
        // Read only the watchdog's tasks and the few unfinished ones it does
        // not own, never the finished history. A launch moves from the second
        // set to the first and a retired unfinished task moves back, and the
        // two locks are never held together. Reading the unwatched set both
        // before and after the watchdog set catches a move in either direction.
        let mut candidates = self.unwatched_tasks();
        candidates.extend(self.running_tasks());
        candidates.extend(self.unwatched_tasks());
        let mut seen = HashSet::new();
        candidates.retain(|task| seen.insert(task.task_id.clone()));
        // Only unix extends the task scopes with secret proxy authorizations.
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut scopes: Vec<_> = candidates
            .into_iter()
            .filter_map(|task| {
                let scope = task
                    .lock_state()
                    .ok()?
                    .metadata
                    .lifecycle_scope()
                    .cloned()?;
                (!task.is_terminal()
                    || self.has_live_task_processes(&task.task_id, &task.session_id))
                .then_some(scope)
            })
            .collect();
        scopes.extend(self.secret_authorization_scope_stamps());
        scopes.extend(self.inner.local_secret_masks.scope_stamps());
        scopes
    }
}
