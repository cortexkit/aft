use super::completion_preview::{
    UnavailablePreview, TRUNCATED_PREVIEW_WITHHELD, WATCH_PREVIEW_SOURCE_BYTES,
};
use super::*;
use crate::bash_background::buffer;
use crate::bash_background::capture_cut::sample_with_cut;
use crate::bash_background::persistence::ValidatedArtifact;
use crate::bash_background::TaskIdentity;
use crate::log_redact::{open_json_secret_value_start, unfinished_key_word_at_end, SecretValues};

impl BgTaskRegistry {
    /// Read a bounded tail and the count of earlier bytes omitted. Callers must
    /// authorize the task first. Bytes preceding the tail help identify secrets
    /// cut by its start but are not returned.
    pub fn masked_pipe_tail(
        &self,
        task_id: &str,
        session_id: &str,
        observed_paths: Option<&TaskPaths>,
        capture_is_live: bool,
    ) -> Result<(String, u64), &'static str> {
        self.pipe_tail(task_id, session_id, observed_paths, capture_is_live)
            .map_err(|error| error.reason)
    }

    fn pipe_tail(
        &self,
        task_id: &str,
        session_id: &str,
        observed_paths: Option<&TaskPaths>,
        capture_is_live: bool,
    ) -> Result<(String, u64), UnavailablePreview> {
        let unavailable = || UnavailablePreview::context(TRUNCATED_PREVIEW_WITHHELD);
        let task = self.task_for_session(task_id, session_id);
        let paths = match (&task, observed_paths) {
            (Some(task), observed) if observed.is_none_or(|paths| paths.dir == task.paths.dir) => {
                &task.paths
            }
            (None, Some(paths)) => paths,
            _ => return Err(unavailable()),
        };
        let sample = |artifact| sample_with_cut(paths, artifact).map_err(|_| unavailable());
        let (stdout, stdout_len, stdout_cut) = sample(TaskArtifact::Stdout)?;
        let (stderr, stderr_len, stderr_cut) = sample(TaskArtifact::Stderr)?;
        if stdout_len == 0 && stderr_len == 0 {
            return Ok((String::new(), 0));
        }
        let separator = usize::from(stdout_len != 0 && stderr_len != 0);
        let (stdout_budget, stderr_budget) = buffer::split_stream_budget(
            stdout_len,
            stderr_len,
            RUNNING_OUTPUT_PREVIEW_BYTES - separator,
        );
        let stdout = TailWindow::read(stdout, stdout_len, stdout_cut, stdout_budget)?;
        let stderr = TailWindow::read(stderr, stderr_len, stderr_cut, stderr_budget)?;

        // Capture reads above hold neither the task state nor its secrets.
        let (safe_after_restart, digest) = if let Some(task) = &task {
            let state = task.lock_state().map_err(|_| unavailable())?;
            (
                state.metadata.has_safe_completion_redaction_after_restart(),
                state.metadata.completion_ticket_digest.clone(),
            )
        } else {
            let resolved =
                resolve_task_layout(&paths.session_dir, task_id).map_err(|_| unavailable())?;
            let metadata = read_task_at(&resolved).map_err(|_| unavailable())?;
            if metadata.session_id != session_id
                || metadata.task_id != task_id
                || !TaskIdentity::allows_current(metadata.launching_identity.as_ref())
            {
                return Err(unavailable());
            }
            (
                metadata.has_safe_completion_redaction_after_restart(),
                metadata.completion_ticket_digest,
            )
        };
        let live_values = task
            .as_ref()
            .and_then(|task| task.completion_secrets.lock().ok());
        let empty_values = SecretValues::default();
        let values = live_values
            .as_deref()
            .and_then(Option::as_ref)
            .or_else(|| safe_after_restart.then_some(&empty_values))
            .ok_or_else(UnavailablePreview::restart)?;
        let (stdout, stdout_omitted) = stdout.render(values, digest.as_deref(), capture_is_live)?;
        let (stderr, stderr_omitted) = stderr.render(values, digest.as_deref(), capture_is_live)?;
        Ok((
            buffer::combine_streams(&stdout, &stderr),
            stdout_omitted.saturating_add(stderr_omitted),
        ))
    }
}

struct TailWindow {
    bytes: Vec<u8>,
    source_start: u64,
    budget: usize,
}

impl TailWindow {
    fn read(
        mut file: ValidatedArtifact,
        len: u64,
        removed: u64,
        budget: usize,
    ) -> Result<Self, UnavailablePreview> {
        let unavailable = || UnavailablePreview::context(TRUNCATED_PREVIEW_WITHHELD);
        let source_start = len.saturating_sub(WATCH_PREVIEW_SOURCE_BYTES as u64);
        let bytes = file
            .read_range(source_start, len - source_start)
            .map_err(|_| unavailable())?;
        if bytes.len() as u64 != len - source_start {
            return Err(unavailable());
        }
        Ok(Self {
            bytes,
            source_start: removed.saturating_add(source_start),
            budget,
        })
    }

    fn render(
        self,
        values: &SecretValues,
        digest: Option<&str>,
        capture_is_live: bool,
    ) -> Result<(String, u64), UnavailablePreview> {
        if self.bytes.is_empty() {
            return Ok((String::new(), 0));
        }
        let end = if capture_is_live {
            ready_end(&self.bytes, values)
        } else {
            self.bytes.len()
        };
        if end == 0 {
            return Ok((String::new(), 0));
        }
        let raw = &self.bytes[..end];
        let mut start = tail_start(raw, self.budget, self.source_start == 0);
        let render = |start| {
            if start == end {
                return Ok(String::new());
            }
            BgTaskRegistry::mask_bounded_preview(
                &self.bytes,
                start..end,
                (self.source_start == 0, true),
                values,
                digest,
                WATCH_PREVIEW_SOURCE_BYTES,
            )
            .map(|(text, _)| text)
        };
        let mut text = render(start)?;
        if text.len() > self.budget {
            // Find the extra cut in raw coordinates. Replacement characters and
            // placeholders can be longer than the bytes that produced them.
            let (mut low, mut high) = (start + 1, end);
            while low < high {
                let middle = low + (high - low) / 2;
                let candidate = tail_start(raw, end - middle, true);
                if render(candidate)?.len() <= self.budget {
                    high = middle;
                } else {
                    low = middle + 1;
                }
            }
            start = tail_start(raw, end - high, true);
            text = render(start)?;
        }
        Ok((text, self.source_start.saturating_add(start as u64)))
    }
}

fn ready_end(bytes: &[u8], values: &SecretValues) -> usize {
    let text = String::from_utf8_lossy(bytes);
    let open_json = open_json_secret_value_start(&text, text.len()).map(|start| {
        // Offsets from a lossy decode don't necessarily map to the capture.
        if matches!(text, std::borrow::Cow::Borrowed(_)) {
            start
        } else {
            0
        }
    });
    let unfinished_start = values
        .unfinished_value_start(bytes)
        .into_iter()
        .chain(open_json)
        .chain(unfinished_key_word_at_end(&text).then_some(bytes.len()))
        .chain(unfinished_url_password_at_end(&text).then_some(bytes.len()))
        .min();
    unfinished_start.map_or(bytes.len(), |start| {
        bytes[..start]
            .iter()
            .rposition(|&byte| byte == b'\n')
            .map_or(0, |newline| newline + 1)
    })
}

/// An address that ends inside its password, before the `@` that the masking
/// rule looks for. Up to five digits after the colon are a port.
fn unfinished_url_password_at_end(text: &str) -> bool {
    let word = text.rsplit(char::is_whitespace).next().unwrap_or_default();
    let Some((_, authority)) = word.rsplit_once("://") else {
        return false;
    };
    let Some((user, password)) = authority.split_once(':') else {
        return false;
    };
    !user.is_empty()
        && !password.is_empty()
        && !authority.contains(['@', '/', '?', '#'])
        && !(password.len() <= 5 && password.bytes().all(|byte| byte.is_ascii_digit()))
}

fn tail_start(bytes: &[u8], budget: usize, starts_capture: bool) -> usize {
    let mut start = bytes.len().saturating_sub(budget);
    if start == 0 && starts_capture {
        return start;
    }
    if bytes.get(start).is_some_and(|byte| byte & 0xc0 == 0x80) {
        let lead = (start.saturating_sub(3)..start)
            .rev()
            .find(|&at| bytes[at] & 0xc0 != 0x80);
        if let Some(lead) = lead {
            let width = bytes[lead].leading_ones() as usize;
            if (2..=4).contains(&width)
                && lead + width > start
                && bytes
                    .get(lead..lead + width)
                    .is_some_and(|ch| std::str::from_utf8(ch).is_ok())
            {
                start = lead + width;
            }
        }
    }
    if start == 0 || bytes[start - 1] != b'\n' {
        let tail = &bytes[start..];
        if let Some(offset) = tail
            .strip_suffix(b"\n")
            .unwrap_or(tail)
            .iter()
            .position(|&byte| byte == b'\n')
        {
            start += offset + 1;
        }
    }
    start
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bash_background::registry::test_support::insert_terminal_piped_task;
    use std::ffi::OsStr;

    #[test]
    fn running_raw_preview_masks_an_environment_value_across_the_start() {
        let registry = BgTaskRegistry::default();
        let root = tempfile::tempdir().unwrap();
        let value = "synthetic-secret-start-and-boundary-value";
        let output = format!(
            "{value}{} latest\n",
            "!".repeat(RUNNING_OUTPUT_PREVIEW_BYTES - 32)
        );
        // The byte budget starts inside the value, with no later line start.
        assert_eq!(
            output.len() - RUNNING_OUTPUT_PREVIEW_BYTES,
            value.len() - 24
        );
        let (id, task) = insert_terminal_piped_task(&registry, &root, "cmd", &output, "", false);
        *task.completion_secrets.lock().unwrap() = Some(SecretValues::from_environment([(
            OsStr::new("EXAMPLE_TOKEN"),
            OsStr::new(value),
        )]));
        let (text, omitted) = registry
            .masked_pipe_tail(&id, "session", None, true)
            .unwrap();
        assert_eq!(omitted, (value.len() - 24) as u64);
        assert!(text.starts_with(crate::log_redact::SECRET_PLACEHOLDER));
        assert!(!text.contains(&value[value.len() - 24..]));
        assert!(text.ends_with(" latest\n"));
        assert!(text.len() <= RUNNING_OUTPUT_PREVIEW_BYTES);
    }

    #[test]
    fn running_raw_preview_aligns_a_multibyte_cut_and_prefers_line_starts() {
        let registry = BgTaskRegistry::default();
        let root = tempfile::tempdir().unwrap();
        let suffix = "!".repeat(RUNNING_OUTPUT_PREVIEW_BYTES - 1);
        let output = format!("oldé{suffix}");
        let (id, task) = insert_terminal_piped_task(&registry, &root, "cmd", &output, "", false);
        let read = || {
            registry
                .masked_pipe_tail(&id, "session", None, true)
                .unwrap()
        };
        assert_eq!(read(), (suffix, 5));

        let older = "earlier line\n".repeat(16_384);
        fs::write(&task.paths.stdout, format!("{older}last complete line\n")).unwrap();
        let (text, omitted) = read();
        assert!(omitted > 8192);
        assert!(text.starts_with("earlier line\n"));
        assert!(text.ends_with("last complete line\n"));
        assert!(text.len() <= RUNNING_OUTPUT_PREVIEW_BYTES);
    }

    #[test]
    fn running_raw_preview_waits_for_a_partial_known_value() {
        let values = SecretValues::from_environment([(
            OsStr::new("EXAMPLE_TOKEN"),
            OsStr::new("synthetic-secret-value"),
        )]);
        assert_eq!(ready_end(b"ready\nsource synthet", &values), 6);
        assert_eq!(ready_end(b"source synthet", &values), 0);
        assert_eq!(ready_end(b"ready\nsource syn", &values), 16);
        assert_eq!(
            ready_end(b"ready\nsource synthetic-secret-value", &values),
            35
        );
    }

    #[test]
    fn running_raw_preview_waits_for_a_short_key_shaped_word() {
        assert_eq!(
            ready_end(
                b"ready\ncredential= ghp_synthetic",
                &SecretValues::default()
            ),
            6
        );
    }

    #[test]
    fn running_raw_preview_waits_for_an_open_json_secret() {
        assert_eq!(
            ready_end(
                b"ready\n{\"password\": \"synthetic",
                &SecretValues::default()
            ),
            6
        );
    }

    #[test]
    fn running_raw_preview_holds_an_unfinished_url_password_until_the_host_arrives() {
        use std::io::Write as _;
        let registry = BgTaskRegistry::default();
        let root = tempfile::tempdir().unwrap();
        let output = "ready\nhttps://user:synthetic-password";
        let (id, task) = insert_terminal_piped_task(&registry, &root, "cmd", output, "", false);
        let render = || {
            registry
                .masked_pipe_tail(&id, "session", None, true)
                .unwrap()
                .0
        };
        assert_eq!(render(), "ready\n");
        fs::OpenOptions::new()
            .append(true)
            .open(&task.paths.stdout)
            .unwrap()
            .write_all(b"@example.invalid\nhttp://localhost:8080")
            .unwrap();
        let text = render();
        assert!(text.contains("https://***@example.invalid"), "{text:?}");
        assert!(text.ends_with("http://localhost:8080"), "{text:?}");
        assert!(!text.contains("synthetic-password"), "{text:?}");
    }

    #[test]
    fn running_raw_preview_tells_a_port_from_a_password_of_digits() {
        let values = SecretValues::default();
        let port = b"ready\nhttp://localhost:65535";
        assert_eq!(ready_end(port, &values), port.len());
        assert_eq!(ready_end(b"ready\nhttps://user:123456", &values), 6);
    }

    #[test]
    fn tail_omission_counts_raw_invalid_utf8_bytes() {
        let bytes = vec![0x80; RUNNING_OUTPUT_PREVIEW_BYTES];
        let (text, omitted) = TailWindow {
            bytes,
            source_start: 0,
            budget: RUNNING_OUTPUT_PREVIEW_BYTES,
        }
        .render(&SecretValues::default(), None, false)
        .unwrap();
        let shown = RUNNING_OUTPUT_PREVIEW_BYTES / '\u{fffd}'.len_utf8();
        assert_eq!(text, "\u{fffd}".repeat(shown));
        assert_eq!(omitted, (RUNNING_OUTPUT_PREVIEW_BYTES - shown) as u64);
    }

    #[test]
    fn running_raw_preview_keeps_unterminated_progress() {
        let progress = b"ready\nCompiling foo";
        assert_eq!(
            ready_end(progress, &SecretValues::default()),
            progress.len()
        );
    }
}
