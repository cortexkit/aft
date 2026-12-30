//! Structured results of finished tasks for callers that consume them as data.

use super::*;

use super::agent_output::{agent_secret_values, mask_text_bounded_ticket};
use super::terminal_reply::project_capture_piece;
use crate::bash_background::buffer::StructuredOutput;

/// The longest `output` a structured result carries, matching Pi's own shell
/// tool; callers decide how much of it reaches a model.
const STRUCTURED_OUTPUT_MAX_BYTES: usize = 1024 * 1024;
// Leave space for the result fields around the output string, including the
// path to the full output. The Pi projection checks the exact object size.
const SERVICE_OUTPUT_JSON_BYTES: usize = STRUCTURED_OUTPUT_MAX_BYTES - 8 * 1024;

impl BgTaskRegistry {
    /// The finished task's combined output for a structured result, or `None`
    /// while it still runs or when its captures cannot be read.
    pub fn structured_output(&self, task_id: &str, session_id: &str) -> Option<StructuredOutput> {
        self.capture_structured_output(task_id, session_id, false)
    }

    /// The service keeps a bounded prefix rather than the plugin's head and tail.
    pub fn structured_output_for_service(
        &self,
        task_id: &str,
        session_id: &str,
    ) -> Option<StructuredOutput> {
        self.capture_structured_output(task_id, session_id, true)
    }

    fn capture_structured_output(
        &self,
        task_id: &str,
        session_id: &str,
        service: bool,
    ) -> Option<StructuredOutput> {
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
        let mask_joined = |output: String| {
            // The inserted separator can join a multiline value that did not
            // exist in either stream by itself.
            if secrets.has_multiline_value() {
                mask_text_bounded_ticket(&output, &secrets, ticket)
                    .map(std::borrow::Cow::into_owned)
                    .unwrap_or_else(|error| error.reason.into())
            } else {
                output
            }
        };
        let mut result = buffer
            .structured_output_for_reply(
                if service {
                    SERVICE_OUTPUT_JSON_BYTES
                } else {
                    STRUCTURED_OUTPUT_MAX_BYTES
                },
                disk,
                |expected_len, copy| {
                    super::super::persistence::ensure_combined_artifact(&paths, expected_len, copy)
                },
                Some(&|file, len, range, cut| {
                    project_capture_piece(file, len, range, cut, true, &secrets, ticket).0
                }),
                service.then_some((
                    secrets.longest_value_len(),
                    &mask_joined as &dyn Fn(String) -> String,
                )),
            )
            .ok()?;
        if !service && secrets.has_multiline_value() {
            result.output = mask_joined(result.output);
        }
        Some(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn structured_service_prefix_masks_captured_credentials() {
        let dir = tempfile::tempdir().unwrap();
        let registry = BgTaskRegistry::default();
        let secret = "fixture-private-api-value";
        let output = format!("chosen={secret}\n{}\n", "x".repeat(1_100_000));
        let (_, task) = super::super::super::test_support::insert_terminal_piped_task(
            &registry,
            &dir,
            "printf result",
            &output,
            "",
            false,
        );
        *task.completion_secrets.lock().unwrap() =
            Some(crate::log_redact::SecretValues::from_environment([(
                std::ffi::OsStr::new("API_TOKEN"),
                std::ffi::OsStr::new(secret),
            )]));
        let result = registry
            .structured_output_for_service(task.task_id(), task.session_id())
            .unwrap();
        assert_eq!(result.output, "chosen=<REDACTED_SECRET>\n");
        assert!(result.truncated);
        assert!(
            std::path::Path::new(result.full_output_path.as_deref().unwrap())
                .metadata()
                .unwrap()
                .len()
                > 1024 * 1024
        );
    }

    #[test]
    fn structured_service_masks_a_credential_across_streams_before_cutting() {
        let dir = tempfile::tempdir().unwrap();
        let registry = BgTaskRegistry::default();
        let first = "fixture-private-first-half";
        let second = "fixture-private-second-half";
        let secret = format!("{first}\n{second}");
        let stdout = format!(
            "{}{first}",
            "x".repeat(SERVICE_OUTPUT_JSON_BYTES - first.len() - 3)
        );
        let stderr = format!("{second}\n{}", "y".repeat(9000));
        let (_, task) = super::super::super::test_support::insert_terminal_piped_task(
            &registry,
            &dir,
            "printf result",
            &stdout,
            &stderr,
            false,
        );
        *task.completion_secrets.lock().unwrap() =
            Some(crate::log_redact::SecretValues::from_environment([(
                std::ffi::OsStr::new("API_TOKEN"),
                std::ffi::OsStr::new(&secret),
            )]));
        let result = registry
            .structured_output_for_service(task.task_id(), task.session_id())
            .unwrap();
        assert!(result.truncated);
        assert!(result.output.starts_with("xxxx"));
        assert!(!result.output.contains("fixture-private"));
    }
}
