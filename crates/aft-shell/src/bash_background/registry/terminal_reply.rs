//! Redact terminal replies without changing the app's capture or terminal cache.

use super::agent_output::{capture_prefixes, mask_text_bounded_ticket};
use super::completion_preview::{TRUNCATED_PREVIEW_WITHHELD, WATCH_PREVIEW_LINE_CAP_BYTES};
use super::*;
use crate::log_redact::SecretValues;
use std::cell::Cell;
use std::ops::Range;

impl BgTaskRegistry {
    pub(super) fn project_terminal_reply(
        &self,
        metadata: &PersistedTask,
        cache: &TerminalOutputCache,
        paths: &TaskPaths,
        buffer: &BgBuffer,
        secrets: &SecretValues,
    ) -> (String, bool) {
        let ticket = metadata.completion_ticket_digest.as_deref();
        let mask = |text: &str| {
            mask_text_bounded_ticket(text, secrets, ticket).map(std::borrow::Cow::into_owned)
        };
        if cache.kind == TerminalOutputKind::Structured {
            return mask(&cache.output_preview)
                .map(|text| (text, cache.output_truncated))
                .unwrap_or_else(|error| (error.reason.into(), true));
        }
        let plain_blob = matches!(cache.kind, TerminalOutputKind::PlainBlob { .. });
        let removed = capture_prefixes(buffer);
        // Older task files do not record removed prefixes on disk. Keep the
        // cache's per-stream counts so cutting stdout cannot hide intact stderr.
        let mut disk = cache
            .recovery
            .as_ref()
            .map(|r| r.disk_truncation)
            .unwrap_or_default();
        disk.stdout_prefix_bytes = removed[0].max(disk.stdout_prefix_bytes);
        disk.stderr_prefix_bytes = removed[1].max(disk.stderr_prefix_bytes);
        let budget = match cache.kind {
            TerminalOutputKind::Compressed | TerminalOutputKind::PlainBlob { .. } => (
                COMPRESS_INPUT_CAP_BYTES,
                COMPRESS_INPUT_HEAD_BYTES,
                COMPRESS_INPUT_TAIL_BYTES,
            ),
            _ => (
                RAW_PASSTHROUGH_CAP_BYTES,
                RAW_PASSTHROUGH_HEAD_BYTES,
                RAW_PASSTHROUGH_TAIL_BYTES,
            ),
        };
        // Inspect only the source pieces the renderer sampled, plus the
        // credential halo. A clean sample reuses the already rendered preview.
        let changed = Cell::new(false);
        let (mut raw, mut stdout_end) =
            buffer.project_pipe_head_tail(budget, &|stream, file, len, range| {
                let cut = match stream {
                    StreamKind::Stdout => disk.stdout_prefix_bytes > 0,
                    StreamKind::Stderr => disk.stderr_prefix_bytes > 0,
                };
                let (text, piece_changed) =
                    project_capture_piece(file, len, range, cut, plain_blob, secrets, ticket);
                changed.set(changed.get() || piece_changed);
                text
            });
        if secrets.has_multiline_value() {
            let mut boundary = stdout_end..stdout_end;
            if let std::borrow::Cow::Owned(text) =
                secrets.redact_stream_range(&raw.text, &mut boundary)
            {
                stdout_end = boundary.start;
                raw.text = text;
                changed.set(true);
            }
        }
        if !changed.get() && raw.read_gaps.is_empty() {
            return mask(&cache.output_preview)
                .map(|text| (text, cache.output_truncated))
                .unwrap_or_else(|error| (error.reason.into(), true));
        }
        let gaps = std::mem::take(&mut raw.read_gaps);
        let mut rendered = match cache.kind {
            TerminalOutputKind::Compressed => self.render_compressed_sample(
                metadata,
                buffer,
                &raw,
                stdout_end,
                disk,
                cache.artifact_access.clone(),
            ),
            TerminalOutputKind::PlainBlob { .. } => {
                let mut rendered = cache.clone();
                if let Some(recovery) = &mut rendered.recovery {
                    let (preview, truncated, shown_lines) =
                        git_blob::cap_git_blob_prefix(&raw.text, recovery);
                    rendered.output_preview = preview;
                    rendered.output_truncated |= truncated;
                    rendered.kind = TerminalOutputKind::PlainBlob { shown_lines };
                }
                rendered
            }
            _ => raw_render::render_raw_read(raw, buffer, disk, cache.artifact_access.clone()),
        };
        raw_render::disclose_read_gaps(&mut rendered, &gaps);
        if !plain_blob {
            normalize_piped_display_output(&mut rendered.output_preview);
        }
        append_pipeline_warning(&mut rendered, metadata, Some(paths));
        mask(&rendered.output_preview)
            .map(|text| (text, rendered.output_truncated || cache.output_truncated))
            .unwrap_or_else(|error| (error.reason.into(), true))
    }
}

pub(super) fn project_capture_piece(
    file: &mut super::super::persistence::ValidatedArtifact,
    len: u64,
    range: Range<u64>,
    cut: bool,
    plain_blob: bool,
    secrets: &SecretValues,
    ticket: Option<&str>,
) -> (String, bool) {
    read_masked_piece(file, len, range, cut, plain_blob, secrets, ticket)
        .unwrap_or_else(|| (TRUNCATED_PREVIEW_WITHHELD.to_owned(), true))
}

fn read_masked_piece(
    file: &mut super::super::persistence::ValidatedArtifact,
    len: u64,
    mut range: Range<u64>,
    cut: bool,
    plain_blob: bool,
    secrets: &SecretValues,
    ticket: Option<&str>,
) -> Option<(String, bool)> {
    // The sample uses the same credential-length bound as status pages.
    const HALO: u64 = WATCH_PREVIEW_LINE_CAP_BYTES as u64;
    if range.is_empty() {
        return Some((String::new(), false));
    }
    if secrets.longest_value_len() > HALO as usize {
        return None;
    }
    let skipped = if cut && range.start < HALO {
        let prefix = file.read_range(0, len.min(HALO)).ok()?;
        let skip = prefix
            .iter()
            .position(|&b| b == b'\n')
            .map_or(prefix.len(), |i| i + 1) as u64;
        let skipped = skip.min(range.end).saturating_sub(range.start);
        range.start += skipped;
        skipped
    } else {
        0
    };
    let start = range.start.saturating_sub(HALO);
    let end = (range.end + HALO).min(len);
    let bytes = file.read_range(start, end - start).ok()?;
    if bytes.len() as u64 != end - start {
        return None;
    }
    let source_range = (range.start - start) as usize..(range.end - start) as usize;
    let raw = String::from_utf8_lossy(&bytes[source_range.clone()]);
    let mut output = BgTaskRegistry::mask_sample_window(
        &bytes,
        source_range,
        start == 0 && !cut,
        end == len,
        secrets,
        ticket,
    )?;
    let mut changed = skipped > 0 || raw != output;
    if !plain_blob && output.contains('\r') {
        normalize_piped_display_output(&mut output);
        let masked = mask_text_bounded_ticket(&output, secrets, ticket).ok()?;
        changed |= matches!(&masked, std::borrow::Cow::Owned(_));
        output = masked.into_owned();
    }
    if skipped > 0 {
        output.insert_str(0, &format!("...<truncated {skipped} bytes>...\n"));
    }
    Some((output, changed))
}
