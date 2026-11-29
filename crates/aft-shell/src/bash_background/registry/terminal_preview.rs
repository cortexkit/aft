use super::*;

#[cfg(unix)]
impl BgTaskState {
    pub(super) fn invalidate_terminal_preview(&mut self) {
        self.terminal_output_revision = self.terminal_output_revision.wrapping_add(1);
        self.terminal_output_cache = None;
        self.terminal_output_cache_bytes = 0;
    }
}

impl BgTaskRegistry {
    pub(super) fn ensure_terminal_output_cache(
        &self,
        task: &Arc<BgTask>,
    ) -> Option<TerminalOutputCache> {
        // A failed/panicked fill leaves the cache empty and must be retryable.
        let _render = task
            .terminal_render
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let (metadata, mut buffer, revision) = {
            let state = task.lock_state().ok()?;
            if !state.metadata.status.is_terminal() || state.metadata.mode == BgMode::Pty {
                return None;
            }
            if let Some(cache) = state.terminal_output_cache.clone() {
                return Some(cache);
            }
            (
                state.metadata.clone(),
                state.buffer.clone(),
                state.terminal_output_revision,
            )
        };

        // A locally ended remote job may still be writing at its original offsets.
        #[cfg(unix)]
        let awaiting_proof = remote::awaiting_terminal_proof(&metadata);
        #[cfg(not(unix))]
        let awaiting_proof = false;
        let disk_truncation = if awaiting_proof {
            DiskTruncation::default()
        } else {
            buffer.enforce_terminal_cap()
        };
        let cache =
            self.render_terminal_output(&metadata, &buffer, disk_truncation, Some(&task.paths));
        let mut state = task.lock_state().ok()?;
        if !state.metadata.status.is_terminal() || state.metadata.mode == BgMode::Pty {
            return None;
        }
        if let Some(existing) = state.terminal_output_cache.clone() {
            return Some(existing);
        }
        // The render runs outside the task state lock. A late write or final
        // outcome must not let an in-flight reader republish a stale cache.
        if state.terminal_output_revision == revision {
            state.terminal_output_cache_bytes = terminal_output_cache_estimated_bytes(&cache);
            state.terminal_output_cache = Some(cache.clone());
        }
        Some(cache)
    }
}
