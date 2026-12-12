//! Structured results of finished tasks for callers that consume them as data.

use super::*;

use crate::bash_background::buffer::StructuredOutput;

/// The longest `output` a structured result carries, matching Pi's own shell
/// tool; callers decide how much of it reaches a model.
const STRUCTURED_OUTPUT_MAX_BYTES: usize = 1024 * 1024;

impl BgTaskRegistry {
    /// The finished task's combined output for a structured result, or `None`
    /// while it still runs or when its captures cannot be read.
    pub fn structured_output(&self, task_id: &str, session_id: &str) -> Option<StructuredOutput> {
        let task = self.task_for_session(task_id, session_id)?;
        let buffer = {
            let state = task.lock_state().ok()?;
            if !state.metadata.status.is_terminal() {
                return None;
            }
            state.buffer.clone()
        };
        // The terminal render records how much of each capture the disk cap
        // removed; a capture it never cut has no recovery record.
        let dropped_prefix_bytes = self
            .ensure_terminal_output_cache(&task)
            .and_then(|cache| cache.recovery)
            .map_or(0, |recovery| recovery.disk_truncated_prefix_bytes);
        let paths = task.paths.clone();
        buffer
            .structured_output(
                STRUCTURED_OUTPUT_MAX_BYTES,
                dropped_prefix_bytes,
                |expected_len, copy| {
                    super::super::persistence::ensure_combined_artifact(&paths, expected_len, copy)
                },
            )
            .ok()
    }
}
