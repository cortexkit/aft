//! Structured results of finished tasks for callers that consume them as data.

use super::*;

use super::agent_output::{agent_secret_values, mask_text_bounded_ticket};
use super::terminal_reply::project_capture_piece;
use crate::bash_background::buffer::StructuredOutput;

/// The longest `output` a structured result carries, matching Pi's own shell
/// tool; callers decide how much of it reaches a model.
const STRUCTURED_OUTPUT_MAX_BYTES: usize = 1024 * 1024;

impl BgTaskRegistry {
    /// The finished task's combined output for a structured result, or `None`
    /// while it still runs or when its captures cannot be read.
    pub fn structured_output(&self, task_id: &str, session_id: &str) -> Option<StructuredOutput> {
        let task = self.task_for_session(task_id, session_id)?;
        let (buffer, metadata) = {
            let state = task.lock_state().ok()?;
            if !state.metadata.status.is_terminal() {
                return None;
            }
            (state.buffer.clone(), state.metadata.clone())
        };
        // The terminal render records how much of each capture the disk cap
        // removed.
        let mut disk = self
            .ensure_terminal_output_cache(&task)
            .and_then(|cache| cache.recovery)
            .map(|recovery| recovery.disk_truncation)
            .unwrap_or_default();
        let removed = super::agent_output::capture_prefixes(&buffer);
        if metadata.mode == BgMode::Pty {
            disk.combined_prefix_bytes = removed[0].max(disk.combined_prefix_bytes);
        } else {
            disk.stdout_prefix_bytes = removed[0].max(disk.stdout_prefix_bytes);
            disk.stderr_prefix_bytes = removed[1].max(disk.stderr_prefix_bytes);
        }
        let paths = task.paths.clone();
        let omitted = |output| StructuredOutput {
            output,
            truncated: true,
            full_output_path: None,
            full_output_error: None,
        };
        let secrets = match agent_secret_values(self, &metadata, Some(&task)) {
            Ok(values) => values,
            Err(error) => return Some(omitted(error.reason.into())),
        };
        let ticket = metadata.completion_ticket_digest.as_deref();
        let mut result = buffer
            .structured_output_for_reply(
                STRUCTURED_OUTPUT_MAX_BYTES,
                disk,
                |expected_len, copy| {
                    super::super::persistence::ensure_combined_artifact(&paths, expected_len, copy)
                },
                Some(&|file, len, range, cut| {
                    project_capture_piece(file, len, range, cut, true, &secrets, ticket).0
                }),
            )
            .ok()?;
        // The inserted separator can join a multiline value that did not
        // exist in either stream by itself.
        if secrets.has_multiline_value() {
            result.output = mask_text_bounded_ticket(&result.output, &secrets, ticket)
                .map(std::borrow::Cow::into_owned)
                .unwrap_or_else(|error| error.reason.into());
        }
        Some(result)
    }
}
