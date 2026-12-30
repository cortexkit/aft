use super::agent_output::agent_secret_values;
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
        self.pipe_tail(
            task_id,
            session_id,
            observed_paths,
            capture_is_live,
            RUNNING_OUTPUT_PREVIEW_BYTES,
        )
        .map_err(|error| error.reason)
    }

    pub(super) fn pipe_tail(
        &self,
        task_id: &str,
        session_id: &str,
        observed_paths: Option<&TaskPaths>,
        capture_is_live: bool,
        preview_bytes: usize,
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
        #[cfg(test)]
        buffer::bump_tail_read_count_for_path(&paths.stdout);
        let stdout = sample_with_cut(paths, TaskArtifact::Stdout);
        let stderr = sample_with_cut(paths, TaskArtifact::Stderr);
        let stdout_len = stdout.as_ref().map_or(0, |(_, len, _)| *len);
        let stderr_len = stderr.as_ref().map_or(0, |(_, len, _)| *len);
        if stdout.is_ok() && stderr.is_ok() && stdout_len == 0 && stderr_len == 0 {
            return Ok((String::new(), 0));
        }
        let separator = usize::from(stdout_len != 0 && stderr_len != 0);
        let (stdout_budget, stderr_budget) = buffer::split_stream_budget(
            stdout_len,
            stderr_len,
            preview_bytes.saturating_sub(separator),
        );
        let metadata = if let Some(task) = &task {
            let state = task.lock_state().map_err(|_| unavailable())?;
            state.metadata.clone()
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
            metadata
        };
        let values = agent_secret_values(self, &metadata, task.as_deref())?;
        let digest = metadata.completion_ticket_digest.as_deref();
        let mut gaps = Vec::new();
        let mut render = |sample: std::io::Result<_>,
                          budget: usize,
                          label,
                          preserve_header|
         -> Result<_, UnavailablePreview> {
            let (mut file, len, cut): (ValidatedArtifact, u64, u64) = match sample {
                Ok(sample) => sample,
                Err(error) => {
                    gaps.push(buffer::read_gap(label, &error));
                    return Ok((String::new(), 0));
                }
            };
            let header = if preserve_header && cut == 0 && len > budget as u64 {
                use super::super::escape_output::{header_len, MAX_HEADER_BYTES};
                let bytes = file
                    .read_range(0, len.min(MAX_HEADER_BYTES))
                    .unwrap_or_default();
                String::from_utf8_lossy(&bytes[..header_len(&bytes)]).into_owned()
            } else {
                String::new()
            };
            let window = match TailWindow::read(file, len, cut, budget.saturating_sub(header.len()))
            {
                Ok(window) => window,
                Err(error) => {
                    gaps.push(buffer::read_gap(label, &error));
                    return Ok((String::new(), 0));
                }
            };
            let (mut text, mut omitted) = window.render(&values, digest, capture_is_live)?;
            if !header.is_empty() && omitted >= header.len() as u64 {
                let masked = super::agent_output::mask_text(&header, &values, digest)?;
                text.insert_str(0, &masked);
                omitted -= header.len() as u64;
            }
            Ok((text, omitted))
        };
        let (stdout, stdout_omitted) = render(stdout, stdout_budget, "stdout", true)?;
        let (stderr, stderr_omitted) = render(stderr, stderr_budget, "stderr", false)?;
        let mut text = buffer::combine_streams(&stdout, &stderr);
        buffer::push_read_gaps(&mut text, &gaps);
        Ok((text, stdout_omitted.saturating_add(stderr_omitted)))
    }
}

struct TailWindow {
    bytes: Vec<u8>,
    source_start: u64,
    budget: usize,
    cut: u64,
}

impl TailWindow {
    fn read(
        mut file: ValidatedArtifact,
        len: u64,
        removed: u64,
        budget: usize,
    ) -> std::io::Result<Self> {
        let source_start = len.saturating_sub(WATCH_PREVIEW_SOURCE_BYTES as u64);
        let bytes = file.read_range(source_start, len - source_start)?;
        if bytes.len() as u64 != len - source_start {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        Ok(Self {
            bytes,
            source_start: removed.saturating_add(source_start),
            budget,
            cut: removed,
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
        let whole_start = if self.cut != 0 && self.source_start == self.cut {
            let cap = end.min(super::completion_preview::WATCH_PREVIEW_LINE_CAP_BYTES);
            self.bytes[..cap]
                .iter()
                .position(|byte| *byte == b'\n')
                .map_or(cap, |index| index + 1)
        } else if self.source_start > self.cut {
            // The bounded tail has no earlier context for its first line.
            self.bytes[..end]
                .iter()
                .position(|byte| *byte == b'\n')
                .map_or(end, |index| index + 1)
        } else {
            0
        };
        let raw = &self.bytes[..end];
        let mut start = tail_start(raw, self.budget, self.source_start == 0).max(whole_start);
        let render = |start| {
            if start == end {
                return Ok(String::new());
            }
            BgTaskRegistry::mask_bounded_preview(
                &self.bytes,
                start..end,
                (self.source_start == self.cut, true),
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

/// Where a growing capture stops being safe to show: the start of the line that
/// ends in an unfinished credential, or the capture's end.
pub(super) fn ready_end(bytes: &[u8], values: &SecretValues) -> usize {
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
/// rule looks for. Up to five digits after the colon are a port, and `[` starts
/// an IPv6 address.
fn unfinished_url_password_at_end(text: &str) -> bool {
    let word = text.rsplit(char::is_whitespace).next().unwrap_or_default();
    let Some((_, authority)) = word.rsplit_once("://") else {
        return false;
    };
    if authority.starts_with('[') {
        return false;
    }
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
    fn running_raw_preview_waits_for_a_service_key_to_finish() {
        for token in [
            format!("npm_{}", "A1b2".repeat(9)),
            format!("whsec_{}==", "Ab+/".repeat(6)),
        ] {
            let registry = BgTaskRegistry::default();
            let root = tempfile::tempdir().unwrap();
            let (id, task) = insert_terminal_piped_task(&registry, &root, "cmd", "", "", false);
            let read = |len| {
                fs::write(&task.paths.stdout, format!("ready\n{}", &token[..len])).unwrap();
                registry
                    .masked_pipe_tail(&id, "session", None, true)
                    .unwrap()
                    .0
            };
            assert_eq!(read(token.len() / 2), "ready\n");
            assert_eq!(
                read(token.len()),
                format!("ready\n{}", crate::log_redact::SECRET_PLACEHOLDER)
            );
        }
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
    fn ready_end_holds_long_numeric_url_passwords_but_keeps_ports() {
        let values = SecretValues::default();
        let password = b"ready\nhttps://user:123456";
        let port = b"ready\nhttp://localhost:65535";
        assert_eq!(ready_end(password, &values), b"ready\n".len());
        assert_eq!(ready_end(port, &values), port.len());
    }

    #[test]
    fn ready_end_keeps_bracketed_ipv6_authorities() {
        let values = SecretValues::default();
        for complete in [
            b"ready\nhttp://[::1]:8080".as_slice(),
            b"ready\nhttps://user:pass@[::1]".as_slice(),
        ] {
            assert_eq!(ready_end(complete, &values), complete.len());
        }
        assert_eq!(
            ready_end(b"ready\nhttps://user:secret", &values),
            b"ready\n".len()
        );
    }

    #[test]
    fn tail_omission_counts_raw_invalid_utf8_bytes() {
        let bytes = vec![0x80; RUNNING_OUTPUT_PREVIEW_BYTES];
        let (text, omitted) = TailWindow {
            bytes,
            source_start: 0,
            budget: RUNNING_OUTPUT_PREVIEW_BYTES,
            cut: 0,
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
