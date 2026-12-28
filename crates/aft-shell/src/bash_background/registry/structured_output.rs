//! Structured results of finished tasks for callers that consume them as data.

use super::*;

use super::agent_output::{agent_secret_values, mask_text};
use crate::bash_background::buffer::{StructuredOutput, DISK_LIMIT_BYTES};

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
        let dropped_prefix_bytes = self
            .ensure_terminal_output_cache(&task)
            .and_then(|cache| cache.recovery)
            .map_or(0, |recovery| recovery.disk_truncated_prefix_bytes)
            .max(
                super::agent_output::capture_prefixes(&buffer)
                    .into_iter()
                    .sum(),
            );
        let paths = task.paths.clone();
        let omitted = |output| StructuredOutput {
            output,
            truncated: true,
            full_output_path: None,
            full_output_error: None,
        };
        let secrets = match agent_secret_values(&metadata, Some(&task)) {
            Ok(values) => values,
            Err(error) => return Some(omitted(error.reason.into())),
        };
        let ticket = metadata.completion_ticket_digest.as_deref();
        let project = |raw: &str| {
            mask_text(raw, &secrets, ticket)
                .map(std::borrow::Cow::into_owned)
                .unwrap_or_else(|error| error.reason.into())
        };
        let needs_mask = metadata.mode == BgMode::Pty
            || dropped_prefix_bytes > 0
            || super::completion_preview::capture_reads::capture_needs_full_mask(
                &buffer, &secrets, true, ticket,
            ) != Some(false);
        if needs_mask
            && [StreamKind::Stdout, StreamKind::Stderr]
                .into_iter()
                .any(|stream| buffer.stream_len(stream) > DISK_LIMIT_BYTES)
        {
            let (tail, _) = self.agent_pipe_preview(
                task_id,
                session_id,
                Some(&paths),
                false,
                RUNNING_OUTPUT_PREVIEW_BYTES,
            );
            return Some(omitted(tail));
        }
        buffer
            .structured_output_for_reply(
                STRUCTURED_OUTPUT_MAX_BYTES,
                dropped_prefix_bytes,
                |expected_len, copy| {
                    super::super::persistence::ensure_combined_artifact(&paths, expected_len, copy)
                },
                needs_mask.then_some(&project as &dyn Fn(&str) -> String),
            )
            .ok()
    }
}
