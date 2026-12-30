use super::*;

#[cfg(test)]
#[path = "git_blob_tests.rs"]
mod git_blob_tests;

pub(super) fn append_bash_output_envelope(
    cache: &TerminalOutputCache,
    output: &mut String,
    notice_blob_lines: Option<usize>,
) -> Option<ListEnvelope> {
    use aft_compress::bash_list_surface as bash;

    let total = cache.compression_input_line_count?;
    if let TerminalOutputKind::PlainBlob { shown_lines } = cache.kind {
        let shown = notice_blob_lines.unwrap_or(shown_lines);
        let envelope = bash::build_bash_output_envelope(shown, total)?;
        if !output.is_empty() && !output.ends_with('\n') {
            output.push('\n');
        }
        output.push_str(&bash::envelope_trailer(&envelope));
        Some(envelope)
    } else {
        bash::append_envelope_trailer(output, total)
    }
}

impl BgTaskState {
    pub(super) fn invalidate_terminal_preview(&mut self) {
        self.terminal_output_revision = self.terminal_output_revision.wrapping_add(1);
        self.terminal_output_cache = None;
        self.agent_terminal_preview = None;
        self.terminal_output_cache_bytes = 0;
    }
}

/// A single reader fills a task's cache, but neither the coordination mutex
/// nor the task-state mutex is held during the read.
pub(super) struct TerminalRender<'a>(&'a BgTask);

impl<'a> TerminalRender<'a> {
    pub(super) fn acquire(task: &'a BgTask) -> Self {
        let active = task
            .terminal_render
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut active = task
            .terminal_render_ready
            .wait_while(active, |active| *active)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *active = true;
        Self(task)
    }
}

impl Drop for TerminalRender<'_> {
    fn drop(&mut self) {
        *self
            .0
            .terminal_render
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = false;
        self.0.terminal_render_ready.notify_one();
    }
}

impl BgTaskRegistry {
    pub(super) fn render_terminal_output(
        &self,
        metadata: &PersistedTask,
        buffer: &BgBuffer,
        disk_truncation: DiskTruncation,
        paths: Option<&TaskPaths>,
    ) -> TerminalOutputCache {
        let output_readable = buffer
            .output_path()
            .is_some_and(|path| self.is_session_owned_artifact_path(&metadata.session_id, &path));
        let stderr_readable = buffer
            .stderr_path()
            .map(|path| self.is_session_owned_artifact_path(&metadata.session_id, path))
            .unwrap_or(true);
        let artifact_access = ArtifactRecoveryAccess {
            task_id: metadata.task_id.clone(),
            readable: output_readable && stderr_readable,
            // A cached preview belongs to the task's harness, not to the
            // request that happened to finalize the task.
            hint_names: BashHintNames::for_harness_label(metadata.harness.as_deref().unwrap_or("")),
        };

        if metadata.mode == BgMode::Pty {
            #[cfg(unix)]
            self.finish_db_hint(metadata, buffer);
            return TerminalOutputCache {
                output_preview: String::new(),
                output_truncated: false,
                compression_input_line_count: None,
                kind: TerminalOutputKind::Raw,
                output_path: buffer.output_path().map(|path| path.display().to_string()),
                stderr_path: buffer.stderr_path().map(|path| path.display().to_string()),
                artifact_access,
                recovery: None,
                read_only_note: None,
                git_conflict: false,
            };
        }

        let failed_exit = metadata.exit_code.is_some_and(|code| code != 0);
        let mut rendered = if let Some(structured) = render_structured_output(
            &metadata.command,
            buffer,
            disk_truncation,
            artifact_access.clone(),
        ) {
            #[cfg(unix)]
            self.finish_db_hint(metadata, buffer);
            structured
        } else if !metadata.compressed {
            #[cfg(unix)]
            self.finish_db_hint(metadata, buffer);
            render_raw_passthrough(buffer, disk_truncation, artifact_access, failed_exit)
        } else {
            let (raw, stdout_end) = buffer.read_combined_head_tail_with_boundary(
                COMPRESS_INPUT_CAP_BYTES,
                COMPRESS_INPUT_HEAD_BYTES,
                COMPRESS_INPUT_TAIL_BYTES,
            );
            let git_conflict = failed_exit && super::super::conflict_hint::detected(&raw.text);
            #[cfg(unix)]
            if let Some(job) = self.db_hint_job(&metadata.task_id) {
                job.finish(&raw.text, metadata.exit_code);
            }
            let mut cache = if metadata.exit_code == Some(0) && git_blob::is_show(&metadata.command)
            {
                git_blob::render(buffer, &raw, disk_truncation, artifact_access)
            } else {
                self.render_compressed_sample(
                    metadata,
                    buffer,
                    &raw,
                    stdout_end,
                    disk_truncation,
                    artifact_access,
                )
            };
            raw_render::disclose_read_gaps(&mut cache, &raw.read_gaps);
            cache.git_conflict = git_conflict;
            cache
        };
        if !matches!(rendered.kind, TerminalOutputKind::PlainBlob { .. }) {
            normalize_piped_display_output(&mut rendered.output_preview);
        }
        append_pipeline_warning(&mut rendered, metadata, paths);
        rendered.read_only_note = source_read_only_note_for(metadata, buffer);
        rendered
    }

    /// Reserve the conflict hint for a terminal reply to the task's owner.
    /// The cached decision comes from the capture, not its shortened preview.
    pub fn take_git_conflict_hint(&self, task_id: &str, session_id: &str) -> bool {
        let Some(task) = self.task_for_session(task_id, session_id) else {
            return false;
        };
        if !self
            .ensure_terminal_output_cache(&task)
            .is_some_and(|cache| cache.git_conflict)
        {
            return false;
        }
        task.terminal_notification
            .lock()
            .is_ok_and(|mut notice| !std::mem::replace(&mut notice.conflict_hint_shown, true))
    }

    pub(super) fn render_compressed_sample(
        &self,
        metadata: &PersistedTask,
        buffer: &BgBuffer,
        raw: &super::super::buffer::BoundedRead,
        stdout_end: usize,
        disk_truncation: DiskTruncation,
        artifact_access: ArtifactRecoveryAccess,
    ) -> TerminalOutputCache {
        // Keep the launch notice outside the compressor: it is not tool
        // output and some filters replace or reorder the entire stream.
        let header_len =
            super::super::escape_output::header_len(&raw.text.as_bytes()[..stdout_end]);
        let (header, body) = raw.text.split_at(header_len);
        let endings = stream_endings([&raw.text[header_len..stdout_end], &raw.text[stdout_end..]]);
        let mut compressed =
            self.compress_output(&metadata.command, body.to_owned(), metadata.exit_code);
        // Restore the last lines from stdout and stderr before capping the preview.
        let final_lines = restore_stream_endings(&mut compressed, &endings);
        compressed.text.insert_str(0, header);
        compressed.input_line_count += usize::from(header_len > 0);
        if header_len > 0 {
            compressed.offset_start_line = compressed.offset_start_line.map(|line| line + 1);
        }
        render_compressed_with_recovery(
            buffer,
            compressed,
            final_lines,
            raw.truncated,
            disk_truncation,
            artifact_access,
            matches!(metadata.exit_code, Some(code) if code != 0),
        )
    }

    pub(super) fn ensure_terminal_output_cache(
        &self,
        task: &Arc<BgTask>,
    ) -> Option<TerminalOutputCache> {
        let _render = TerminalRender::acquire(task);
        // A restricted reply bypasses the shared cache: its preview may omit
        // instructions other callers can use, or need to omit cached instructions.
        let use_cache = super::recovery_hints::use_shared_recovery_preview();
        let (metadata, mut buffer, revision) = {
            let state = task.lock_state().ok()?;
            if !state.metadata.status.is_terminal() || state.metadata.mode == BgMode::Pty {
                return None;
            }
            if let Some(cache) = state.terminal_output_cache.clone().filter(|_| use_cache) {
                return Some(cache);
            }
            (
                state.metadata.clone(),
                state.buffer.clone(),
                state.terminal_output_revision,
            )
        };

        // A locally ended remote job may still be writing at its original offsets.
        let awaiting_proof = remote::awaiting_terminal_proof(&metadata);
        let disk_truncation = if awaiting_proof {
            DiskTruncation::default()
        } else {
            buffer.enforce_terminal_cap()
        };
        let cache =
            self.render_terminal_output(&metadata, &buffer, disk_truncation, Some(&task.paths));
        if !use_cache {
            return Some(cache);
        }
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
