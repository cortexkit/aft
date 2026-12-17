use std::collections::BTreeSet;

use super::BgTaskRegistry;

// Bound each live index at the iterator, before deduplicating sessions. A
// Location boot must not collect the registry's retained task history.
const MAX_WAKE_TASKS_PER_INDEX: usize = 4096;

impl BgTaskRegistry {
    /// Session IDs that may need a route on this standalone project's bridge.
    pub fn wake_sessions(&self) -> Result<(BTreeSet<String>, bool), String> {
        let mut sessions = BTreeSet::new();
        // Read running tasks first: a task can move from the watchdog index to
        // the completion queue between these reads.
        let running_complete = {
            let running = self
                .inner
                .watchdog_tasks
                .lock()
                .map_err(|e| e.to_string())?;
            collect_sessions(
                running.values().map(|task| task.session_id.as_str()),
                &mut sessions,
            )
        };
        let pending = self.inner.completions.lock().map_err(|e| e.to_string())?;
        let pending_complete = collect_sessions(pending.pending_session_ids(), &mut sessions);
        Ok((sessions, running_complete && pending_complete))
    }
}

fn collect_sessions<'a>(
    mut ids: impl Iterator<Item = &'a str>,
    sessions: &mut BTreeSet<String>,
) -> bool {
    for id in ids.by_ref().take(MAX_WAKE_TASKS_PER_INDEX) {
        if !id.is_empty() {
            sessions.insert(id.to_owned());
        }
    }
    ids.next().is_none()
}
