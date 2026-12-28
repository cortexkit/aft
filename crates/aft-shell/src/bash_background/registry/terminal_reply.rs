//! Redact terminal replies without changing the app's capture or terminal cache.

use super::agent_output::{capture_prefixes, mask_text_bounded_ticket};
use super::completion_preview::{
    capture_reads, TRUNCATED_PREVIEW_WITHHELD, WATCH_PREVIEW_LINE_CAP_BYTES,
};
use super::*;
use crate::log_redact::SecretValues;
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
        let recorded_cut = cache
            .recovery
            .as_ref()
            .map_or(0, |r| r.disk_truncated_prefix_bytes);
        let disk = DiskTruncation {
            stdout_prefix_bytes: removed[0],
            stderr_prefix_bytes: removed[1],
            combined_prefix_bytes: if removed == [0, 0] { recorded_cut } else { 0 },
        };
        if removed == [0, 0]
            && recorded_cut == 0
            && capture_reads::terminal_capture_needs_mask(buffer, secrets, plain_blob, ticket)
                == Some(false)
        {
            return mask(&cache.output_preview)
                .map(|text| (text, cache.output_truncated))
                .unwrap_or_else(|error| (error.reason.into(), true));
        }

        let budget = match cache.kind {
            TerminalOutputKind::Compressed => (
                COMPRESS_INPUT_CAP_BYTES,
                COMPRESS_INPUT_HEAD_BYTES,
                COMPRESS_INPUT_TAIL_BYTES,
            ),
            TerminalOutputKind::PlainBlob { .. } => {
                (FINAL_OUTPUT_BODY_CAP_BYTES, FINAL_OUTPUT_BODY_CAP_BYTES, 0)
            }
            _ => (
                RAW_PASSTHROUGH_CAP_BYTES,
                RAW_PASSTHROUGH_HEAD_BYTES,
                RAW_PASSTHROUGH_TAIL_BYTES,
            ),
        };
        let (mut raw, stdout_end) =
            buffer.project_pipe_head_tail(budget, &|stream, file, len, range| {
                let index = usize::from(matches!(stream, StreamKind::Stderr));
                let cut = removed[index] > 0 || (removed == [0, 0] && recorded_cut > 0);
                read_masked_piece(file, len, range, cut, plain_blob, secrets, ticket)
                    .unwrap_or_else(|| TRUNCATED_PREVIEW_WITHHELD.to_owned())
            });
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

fn read_masked_piece(
    file: &mut super::super::persistence::ValidatedArtifact,
    len: u64,
    mut range: Range<u64>,
    cut: bool,
    plain_blob: bool,
    secrets: &SecretValues,
    ticket: Option<&str>,
) -> Option<String> {
    const HALO: u64 = WATCH_PREVIEW_LINE_CAP_BYTES as u64;
    if range.is_empty() {
        return Some(String::new());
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
    // A JSON field or private key can start further back than the local halo.
    // The shell projection uses the same prefix check before releasing a range.
    let prior = capture_reads::prior_format_markers(file, start)?;
    let source_range = (range.start - start) as usize..(range.end - start) as usize;
    let mut output = if range.start == 0 && range.end == len {
        mask_text_bounded_ticket(&String::from_utf8_lossy(&bytes), secrets, ticket)
            .ok()?
            .into_owned()
    } else {
        BgTaskRegistry::shell_mask_window_with_values(
            &bytes,
            source_range,
            start == 0,
            end == len,
            true,
            prior,
            secrets,
            ticket,
        )?
    };
    if !plain_blob && output.contains('\r') {
        normalize_piped_display_output(&mut output);
        output = mask_text_bounded_ticket(&output, secrets, ticket)
            .ok()?
            .into_owned();
    }
    if skipped > 0 {
        output.insert_str(0, &format!("...<truncated {skipped} bytes>...\n"));
    }
    Some(output)
}
