//! Terminal display rendering, compression, and output recovery hints.

use super::*;

/// Shown when a remote pipeline exits 0 and the runner sent no status for each
/// of its parts, so a failure before the last command would go unnoticed.
pub(crate) const REMOTE_PIPELINE_NOTE: &str = "note: only the last command's exit code is known; an earlier part of the pipe may have failed.";

/// Append the pipeline-failure note after compression and output capping. The
/// note is intentionally derived from the same scanner used before spawning;
/// the status file only supplies numeric results for those already-known
/// segments.
pub(super) fn append_pipeline_warning(
    cache: &mut TerminalOutputCache,
    metadata: &PersistedTask,
    paths: Option<&TaskPaths>,
) {
    if metadata.exit_code != Some(0) {
        return;
    }
    let Some(paths) = paths else {
        return;
    };
    if metadata.pipeline_segments.len() < 2 {
        return;
    }
    // A remote job's values come from inside the job: they are shown, and
    // nothing may be decided from them. They describe the last pipeline that
    // ran, so only one entry per part of this pipeline matches them to names.
    let status_file = open_task_artifact(paths, TaskArtifact::PipelineStatus).ok();
    let status_file_missing = status_file.is_none();
    let statuses = status_file
        .and_then(|mut file| file.read_all().ok())
        .and_then(|bytes| {
            String::from_utf8_lossy(&bytes)
                .lines()
                .map(|line| line.trim().parse::<i32>().ok())
                .collect::<Option<Vec<_>>>()
        })
        .filter(|statuses| statuses.len() == metadata.pipeline_segments.len());
    let Some(statuses) = statuses else {
        let footer = if metadata.remote.is_some() && !metadata.local_fallback_started {
            REMOTE_PIPELINE_NOTE.to_string()
        } else {
            let shell = metadata.pipeline_status_unavailable.as_deref();
            let Some(shell) = shell.filter(|_| status_file_missing) else {
                return;
            };
            format!(
                "note: pipeline status unavailable under {shell}; an upstream failure may be masked by the final segment's exit code."
            )
        };
        append_note(cache, footer);
        return;
    };
    let Some((failing_index, failing_code)) = statuses
        .iter()
        .enumerate()
        .take(statuses.len().saturating_sub(1))
        .find(|(_, code)| **code != 0)
        .map(|(index, code)| (index, *code))
    else {
        return;
    };
    let Some(final_segment) = metadata.pipeline_segments.last() else {
        return;
    };
    let failing_segment = &metadata.pipeline_segments[failing_index];
    let footer = format!(
        "note: `{}` (segment {} of {}) exited {}; the pipeline's exit code is `{}`'s.",
        failing_segment,
        failing_index + 1,
        metadata.pipeline_segments.len(),
        failing_code,
        final_segment,
    );
    append_note(cache, footer);
}

fn append_note(cache: &mut TerminalOutputCache, note: String) {
    if cache.output_preview.trim().is_empty() {
        cache.output_preview = note;
    } else {
        cache.output_preview = format!("{}\n{note}", cache.output_preview.trim_end());
    }
}

/// Normalize pipes for text rendering without changing their byte-exact artifacts.
/// PTY output bypasses this path because its vt100 renderer owns terminal state.
pub(super) fn normalize_piped_display_output(text: &mut String) {
    if !text.contains('\r') {
        return;
    }

    let mut rendered = String::with_capacity(text.len());
    let mut line = Vec::new();
    let mut column = 0;
    let mut chars = text.chars().peekable();

    while let Some(character) = chars.next() {
        match character {
            '\r' if chars.peek() == Some(&'\n') => {
                chars.next();
                for character in &line {
                    rendered.push(*character);
                }
                rendered.push('\n');
                line.clear();
                column = 0;
            }
            '\r' => column = 0,
            '\n' => {
                for character in &line {
                    rendered.push(*character);
                }
                rendered.push('\n');
                line.clear();
                column = 0;
            }
            character => {
                if column < line.len() {
                    line[column] = character;
                } else {
                    line.resize(column, ' ');
                    line.push(character);
                }
                column += 1;
            }
        }
    }

    for character in &line {
        rendered.push(*character);
    }
    *text = rendered;
}

/// Each non-empty stream's final lines, with ANSI escapes stripped, for
/// [`restore_stream_endings`]. Stdout and stderr are kept apart because the
/// compressor only ever sees them joined.
pub(super) fn stream_endings(streams: [&str; 2]) -> Vec<String> {
    streams
        .into_iter()
        .map(crate::compress::generic::strip_ansi)
        .map(|text| crate::compress::line_cut::ensure_final_lines(&text, ""))
        .filter(|text| !text.is_empty())
        .collect()
}

/// Put back any stream's final line that compression dropped or cut, and
/// return those final lines so the later byte caps keep them. Summary
/// extractors may see stderr's final "Finished" line and conclude the tail is
/// intact even though stdout's verdict vanished.
pub(super) fn restore_stream_endings(
    compressed: &mut CompressionResult,
    endings: &[String],
) -> Vec<String> {
    for ending in endings {
        let last = ending.lines().last().unwrap();
        // A compressor may drop the indentation of a line that it keeps.
        let shown = |line: &str| line.trim() == last.trim_start();
        if compressed.text.lines().any(shown) {
            continue;
        }
        let cut_form = compressed
            .text
            .lines()
            .rfind(|line| crate::compress::line_cut::is_cut_form_of(line.trim_end(), last));
        if let Some(line) = cut_form {
            // Appending the whole line would show it twice.
            let start = line.as_ptr() as usize - compressed.text.as_ptr() as usize;
            let range = start..start + line.len();
            compressed.text.replace_range(range, last);
            compressed.cut_lines = compressed.cut_lines.saturating_sub(1);
        } else {
            compressed.text =
                crate::compress::line_cut::ensure_final_lines(ending, &compressed.text);
        }
    }
    endings
        .iter()
        .map(|ending| ending.lines().last().unwrap().to_string())
        .collect()
}

pub(super) fn render_compressed_with_recovery(
    buffer: &BgBuffer,
    mut compressed: CompressionResult,
    final_lines: Vec<String>,
    input_truncated: bool,
    disk_truncation: DiskTruncation,
    artifact_access: ArtifactRecoveryAccess,
    failed_exit: bool,
) -> TerminalOutputCache {
    // Preserve a single canonical trailing newline. A bare `.trim_end()` strips
    // the legitimate final newline that `echo` and most commands emit, so
    // agent-facing output diverged from native bash ("hello" vs "hello\n") and
    // broke the no-JSON-envelope contract. Collapse excess trailing blank lines
    // to one, but keep that one when the content had a trailing newline.
    //
    // A `...<truncated N bytes>...` line stays where the compressor or the
    // capture was cut. Without it the lines on both sides read as neighbours,
    // so a diff's changes appear under another file's header.
    let compression_input_line_count = compressed.input_line_count;
    let had_trailing_newline = compressed.text.ends_with('\n');
    let mut text = compressed.text.trim_end().to_string();
    if had_trailing_newline && !text.is_empty() {
        text.push('\n');
    }
    compressed.text = text;

    let output_path = buffer.output_path().map(|path| path.display().to_string());
    let stderr_path = buffer.stderr_path().map(|path| path.display().to_string());
    let include_stderr_path = buffer.stream_len(StreamKind::Stderr) > 0;
    let mut recovery = RecoveryContext {
        final_lines,
        dropped_by_class: compressed.dropped_by_class,
        had_inner_drop: compressed.had_inner_drop || compressed.cut_lines > 0,
        offset_hint_eligible: compressed.offset_hint_eligible,
        offset_start_line: compressed.offset_start_line,
        byte_truncated: input_truncated,
        disk_truncated_prefix_bytes: disk_truncation.total_prefix_bytes(),
        output_path: output_path.clone(),
        stderr_path: stderr_path.clone(),
        include_stderr_path,
        artifact_access: artifact_access.clone(),
        failed_exit,
    };

    let (output_preview, output_truncated) =
        render_body_with_recovery_marker(&compressed.text, &mut recovery);
    TerminalOutputCache {
        output_preview,
        output_truncated,
        compression_input_line_count: Some(compression_input_line_count),
        kind: TerminalOutputKind::Compressed,
        output_path,
        stderr_path,
        artifact_access,
        recovery: Some(recovery),
        read_only_note: None,
    }
}

pub(super) fn render_body_with_recovery_marker(
    body: &str,
    recovery: &mut RecoveryContext,
) -> (String, bool) {
    let final_lines = recovery.final_lines.clone();
    let failed = recovery.failed_exit;
    render_body_with_recovery_marker_at_cap(
        body,
        recovery,
        FINAL_OUTPUT_BODY_CAP_BYTES,
        |input| {
            super::super::output::cap_final_output_preserving(input, None, &final_lines, failed)
        },
        |input, marker| {
            super::super::output::cap_final_output_preserving(
                input,
                Some(marker),
                &final_lines,
                failed,
            )
        },
    )
}

pub(super) fn render_raw_body_with_recovery_marker(
    body: &str,
    recovery: &mut RecoveryContext,
) -> (String, bool) {
    render_body_with_recovery_marker_at_cap(
        body,
        recovery,
        RAW_PASSTHROUGH_CAP_BYTES,
        |input| {
            super::super::output::cap_head_tail(
                input,
                RAW_PASSTHROUGH_CAP_BYTES,
                RAW_PASSTHROUGH_HEAD_BYTES,
                RAW_PASSTHROUGH_TAIL_BYTES,
            )
        },
        |input, marker| {
            super::super::output::cap_head_tail_with_marker(
                input,
                RAW_PASSTHROUGH_CAP_BYTES,
                RAW_PASSTHROUGH_HEAD_BYTES,
                RAW_PASSTHROUGH_TAIL_BYTES,
                marker,
            )
        },
    )
}

fn render_body_with_recovery_marker_at_cap<F, G>(
    body: &str,
    recovery: &mut RecoveryContext,
    cap_bytes: usize,
    cap_plain: F,
    cap_with_marker: G,
) -> (String, bool)
where
    F: Fn(&str) -> super::super::output::CappedText,
    G: Fn(&str, &str) -> super::super::output::CappedText,
{
    let needs_marker = recovery.has_visible_drop();
    if body.len() > cap_bytes {
        recovery.byte_truncated = true;
        if let Some(marker) = recovery_marker(recovery) {
            let capped = cap_with_marker(body, &marker);
            return (capped.text, true);
        }
        let capped = cap_plain(body);
        return (capped.text, capped.truncated || needs_marker);
    }

    if !needs_marker {
        return (body.to_string(), false);
    }

    let Some(marker) = recovery_marker(recovery) else {
        return (body.to_string(), true);
    };
    let with_marker = append_recovery_marker(body, &marker);
    if with_marker.len() <= cap_bytes {
        return (with_marker, true);
    }

    recovery.byte_truncated = true;
    let marker = recovery_marker(recovery).unwrap_or(marker);
    let capped = cap_with_marker(body, &marker);
    (capped.text, true)
}

pub(super) fn append_recovery_marker(body: &str, marker: &str) -> String {
    if body.is_empty() {
        return marker.to_string();
    }
    let mut output = body.trim_end().to_string();
    output.push('\n');
    output.push_str(marker);
    output
}

/// The cache without its recovery marker lines, remembering where each kept
/// line sits in the cache. The text equals joining the kept lines with `\n`.
fn strip_recovery_marker_line_pieces(input: &str) -> super::super::output::PiecedText {
    let mut body = super::super::output::PiecedText::default();
    let mut kept = 0;
    for line in input.lines() {
        if is_recovery_marker(line.trim()) {
            continue;
        }
        if kept > 0 {
            body.insert("\n");
        }
        kept += 1;
        let start = line.as_ptr() as usize - input.as_ptr() as usize;
        body.copy(input, start..start + line.len());
    }
    body
}

/// The completion preview of `cache`, with the cache byte range every copied
/// run came from. Ticket masking checks a displayed line at that position.
pub(super) fn completion_preview_pieces_for_cache(
    cache: &TerminalOutputCache,
    exit_code: Option<i64>,
) -> (super::super::output::PiecedText, bool) {
    use super::super::output::PiecedText;
    // Reminder previews are sized by exit status: success gets a short tail,
    // failure keeps head+tail context (see output.rs completion caps).
    let exit_ok = exit_code == Some(0);
    let threshold = completion_preview_threshold(exit_ok);
    if cache.kind == TerminalOutputKind::Structured && cache.output_preview.len() > threshold {
        if let Some(path) = cache.output_path.as_deref() {
            return (
                PiecedText::inserted(&structured_output_pointer(
                    cache.output_preview.len() as u64,
                    path,
                    0,
                    &cache.artifact_access,
                )),
                true,
            );
        }
        return (
            PiecedText::whole(&cache.output_preview),
            cache.output_truncated,
        );
    }

    if let Some(recovery) = cache.recovery.as_ref() {
        if cache.output_preview.len() <= threshold {
            return (
                PiecedText::whole(&cache.output_preview),
                cache.output_truncated,
            );
        }
        // Without a cut there is no marker, only output that may look like one.
        let body = if recovery.has_visible_drop() {
            strip_recovery_marker_line_pieces(&cache.output_preview)
        } else {
            PiecedText::whole(&cache.output_preview)
        };
        let mut completion_recovery = recovery.clone();
        completion_recovery.byte_truncated = true;
        if let Some(marker) = recovery_marker(&completion_recovery) {
            let (capped, _) = super::super::output::cap_completion_output_preserving_pieces(
                &body.text,
                Some(&marker),
                exit_ok,
                &recovery.final_lines,
            );
            return (capped.through(&body), true);
        }
    }

    let (capped, truncated) = super::super::output::cap_completion_output_preserving_pieces(
        &cache.output_preview,
        None,
        exit_ok,
        &[],
    );
    (capped, cache.output_truncated || truncated)
}

pub(super) fn is_gh_structured_command(command: &str) -> bool {
    let Some(normalized) = crate::compress::plain_command_for_structured_output(command) else {
        return false;
    };
    let tokens = shell_words_for_flags(&normalized);
    let Some(head) = tokens.first() else {
        return false;
    };
    let head_name = Path::new(head)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(head);
    if !(head_name == "gh" || head_name.eq_ignore_ascii_case("gh.exe")) {
        return false;
    }
    tokens.iter().any(|token| {
        matches!(token.as_str(), "--json" | "--jq" | "--template")
            || token.starts_with("--json=")
            || token.starts_with("--jq=")
            || token.starts_with("--template=")
    })
}

fn shell_words_for_flags(command: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;

    for ch in command.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            continue;
        }
        if ch == '\\' && !in_single {
            escaped = true;
            continue;
        }
        if ch == '\'' && !in_double {
            in_single = !in_single;
            continue;
        }
        if ch == '"' && !in_single {
            in_double = !in_double;
            continue;
        }
        if ch.is_whitespace() && !in_single && !in_double {
            if !current.is_empty() {
                words.push(std::mem::take(&mut current));
            }
            continue;
        }
        if matches!(ch, ';' | '&' | '|') && !in_single && !in_double {
            if !current.is_empty() {
                words.push(std::mem::take(&mut current));
            }
            continue;
        }
        current.push(ch);
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
}

pub(super) fn is_structured_body(body: &str) -> bool {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return false;
    }
    if serde_json::from_str::<serde_json::Value>(trimmed).is_ok() {
        return true;
    }

    let mut saw_line = false;
    for line in trimmed
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
    {
        saw_line = true;
        if serde_json::from_str::<serde_json::Value>(line).is_err() {
            return false;
        }
    }
    saw_line
}

pub(super) fn stream_starts_like_json(buffer: &BgBuffer, stream: StreamKind) -> bool {
    buffer
        .read_stream_bounded(stream, 512)
        .text
        .chars()
        .find(|ch| !ch.is_whitespace())
        .is_some_and(|ch| matches!(ch, '{' | '[' | '"' | '-' | '0'..='9' | 't' | 'f' | 'n'))
}

impl BgTaskRegistry {
    #[cfg(unix)]
    pub(crate) fn set_db_schema_hints(&self, enabled: bool) {
        self.inner.db_schema_hints.store(enabled, Ordering::Relaxed);
    }

    #[cfg(unix)]
    pub(super) fn db_hint_job(&self, task_id: &str) -> Option<Arc<crate::bash_db_hints::HintJob>> {
        self.inner
            .db_hint_jobs
            .lock()
            .ok()?
            .get(task_id)
            .map(|(_, job)| Arc::clone(job))
    }

    pub fn append_db_hint(&self, task_id: &str, text: &mut String) {
        #[cfg(unix)]
        if let Some(job) = self.db_hint_job(task_id) {
            if let Some(hint) = job.hint() {
                crate::shell_format::append_db_schema_hint(text, hint);
            }
        }
        #[cfg(not(unix))]
        let _ = (task_id, text);
    }

    #[cfg(unix)]
    pub(super) fn finish_db_hint(&self, metadata: &PersistedTask, buffer: &BgBuffer) {
        if let Some(job) = self.db_hint_job(&metadata.task_id) {
            job.finish_with_output(
                || {
                    buffer
                        .read_combined_head_tail(
                            COMPRESS_INPUT_CAP_BYTES,
                            COMPRESS_INPUT_HEAD_BYTES,
                            COMPRESS_INPUT_TAIL_BYTES,
                        )
                        .text
                },
                metadata.exit_code,
            );
        }
    }

    pub fn speech_database_path(&self) -> Option<PathBuf> {
        self.inner
            .speech_db_path
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    pub fn queued_bot_writes(&self, session: &str, task: &str) -> Option<u64> {
        let mut paths = std::collections::BTreeSet::new();
        if let Some(path) = self.speech_database_path() {
            paths.insert(path);
        } else {
            for speech in crate::gh_shim_ticket::speech_for_task(session, task) {
                paths.insert(speech.database_path().to_path_buf());
            }
        }
        let mut queued = 0_u64;
        for path in paths {
            queued = queued.saturating_add(
                crate::gh_shim_speech::store::Store::new(path)
                    .pending_legacy_for_identity(session, task)
                    .ok()?,
            );
        }
        Some(queued)
    }

    /// Install the output-compression callback. Called by `main.rs` after
    /// the context is constructed so that snapshot/completion paths can
    /// invoke `compress::compress_with_registry` without holding a context
    /// reference. When called multiple times, the latest installation wins.
    pub fn set_compressor<F>(&self, compressor: F)
    where
        F: Fn(&str, String) -> CompressionResult + Send + Sync + 'static,
    {
        self.set_compressor_with_exit_code(move |command, output, _exit_code| {
            compressor(command, output)
        });
    }

    pub fn set_compressor_with_exit_code<F>(&self, compressor: F)
    where
        F: Fn(&str, String, Option<i64>) -> CompressionResult + Send + Sync + 'static,
    {
        if let Ok(mut slot) = self.inner.compressor.lock() {
            *slot = Some(Arc::new(compressor));
        }
    }

    /// Apply the installed compressor (if any) to `output`. Returns `output`
    /// untouched when no compressor is installed.
    pub(crate) fn compress_output(
        &self,
        command: &str,
        output: String,
        exit_code: Option<i64>,
    ) -> CompressionResult {
        // Select the callback at invocation, then release the configuration lock.
        // Reconfiguration cannot replace a callback already rendering a task.
        let compressor = self
            .inner
            .compressor
            .lock()
            .ok()
            .and_then(|slot| slot.clone());
        match compressor {
            Some(compressor) => compressor(command, output, exit_code),
            None => CompressionResult::new(output),
        }
    }

    pub(super) fn snapshot_with_terminal_cache(
        &self,
        task: &Arc<BgTask>,
        preview_bytes: usize,
    ) -> BgTaskSnapshot {
        self.snapshot_with_terminal_cache_using(task, Some(preview_bytes), || task.snapshot(0))
    }

    pub(super) fn snapshot_with_terminal_cache_using(
        &self,
        task: &Arc<BgTask>,
        agent_preview_bytes: Option<usize>,
        snapshot: impl FnOnce() -> BgTaskSnapshot,
    ) -> BgTaskSnapshot {
        #[cfg(target_os = "linux")]
        self.settle_project_controls(task);
        #[cfg(any(test, feature = "test-support"))]
        self.inner.snapshots_built.fetch_add(1, Ordering::Relaxed);
        let mut snapshot = snapshot();
        if let Some(preview_bytes) = agent_preview_bytes {
            self.agent_snapshot_output(task, &mut snapshot, preview_bytes);
        } else {
            self.maybe_compress_snapshot(task, &mut snapshot, false);
        }
        if snapshot.info.status.is_terminal() {
            snapshot.changed_files = self.changed_files_report(&task.task_id);
        }
        // Read these before the saved ones: a proxy leaves the registry only after
        // its lines were saved, so one of the two reads always finds them.
        let mut secret_lines = self.live_secret_lines(&task.task_id).unwrap_or_default();
        if let Ok(state) = task.lock_state() {
            secret_lines.add_saved(&state.metadata);
            if let Some(note) = rendered_execution_note(&state.metadata) {
                snapshot.output_preview = format!("{note}\n{}", snapshot.output_preview);
            }
            append_remote_report(&mut snapshot.output_preview, &state.metadata);
        }
        if let Some(runtime) = self
            .inner
            .secret_proxies
            .lock()
            .ok()
            .and_then(|proxies| proxies.get(&task.task_id).cloned())
        {
            let runtime = runtime
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // Progress of a command with secret placeholders. The lines of ssh and
            // Git are results and stay with the task.
            let progress = if runtime.is_local() {
                Vec::new()
            } else {
                runtime.approval_status()
            };
            for line in progress {
                if !snapshot.output_preview.is_empty() {
                    snapshot.output_preview.push('\n');
                }
                snapshot.output_preview.push_str(&line);
            }
        }
        secret_lines.append(&mut snapshot);
        snapshot
    }

    pub fn execution_note(&self, task_id: &str, session: &str) -> Option<String> {
        let task = self.task_for_session(task_id, session)?;
        let state = task.lock_state().ok()?;
        rendered_execution_note(&state.metadata)
    }
}
