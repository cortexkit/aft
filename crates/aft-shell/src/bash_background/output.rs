use aft_base::text_boundary::{ceil_char_boundary, floor_char_boundary, preserve_token_boundaries};

#[cfg(test)]
mod wrapped_output_tests;

pub const FINAL_OUTPUT_CAP_BYTES: usize = 16 * 1024;
// Reserve room for `\nshown N of M lines (cap)` in the status preview.
pub(super) const FINAL_OUTPUT_BODY_CAP_BYTES: usize = FINAL_OUTPUT_CAP_BYTES
    - "\nshown  of  lines (cap)".len()
    - 2 * (usize::MAX.ilog10() as usize + 1);
pub const FINAL_OUTPUT_HEAD_BYTES: usize = 6 * 1024;
pub const FINAL_OUTPUT_TAIL_BYTES: usize = 10 * 1024;

pub const RUNNING_OUTPUT_PREVIEW_BYTES: usize = 8 * 1024;

// Completion previews ride inside reminder/wake messages and in-turn tool
// result appends — they are a glance, not the output channel (full output is
// always recoverable via bash_status / the stdout+stderr file pointers). They
// are sized by exit status:
//  - success: a short tail is all the agent needs ("done, here's the gist");
//    head context is dead weight at ~150 tokens/task.
//  - failure: keep a small head (the command banner / first error) plus a
//    meaningful tail (tracebacks and test summaries land at the end).
// The uniform 4 KiB head+tail this replaced injected ~1K tokens of mostly
// build noise per completed task into reminders.
pub const COMPLETION_SUCCESS_PREVIEW_BYTES: usize = 600;
pub const COMPLETION_SUCCESS_HEAD_BYTES: usize = 0;
pub const COMPLETION_SUCCESS_TAIL_BYTES: usize = 600;
pub const COMPLETION_FAILURE_PREVIEW_BYTES: usize = 2304;
pub const COMPLETION_FAILURE_HEAD_BYTES: usize = 512;
pub use crate::compress::caps::COMPLETION_FAILURE_TAIL_BYTES;

pub const RAW_PASSTHROUGH_CAP_BYTES: usize = 50 * 1024;
pub const RAW_PASSTHROUGH_HEAD_BYTES: usize = 20 * 1024;
pub const RAW_PASSTHROUGH_TAIL_BYTES: usize = 30 * 1024;

pub const STRUCTURED_OUTPUT_CAP_BYTES: usize = 50 * 1024;

pub const COMPRESS_INPUT_CAP_BYTES: usize = 10 * 1024 * 1024;
pub const COMPRESS_INPUT_HEAD_BYTES: usize = 4 * 1024 * 1024;
pub const COMPRESS_INPUT_TAIL_BYTES: usize = 6 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CappedText {
    pub text: String,
    pub truncated: bool,
}

/// Where one run of a capped text came from: copied unchanged from a byte range
/// of the input, or written by the cap itself (a truncation marker, a recovery
/// marker, a summary line, or a separating newline).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CapPiece {
    Input(std::ops::Range<usize>),
    Inserted(String),
}

/// A capped text together with the provenance of every byte in it. Completion
/// previews mask AFT's ticket by its position in the source, so they need to
/// know which input bytes a displayed line was copied from, not just its text.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct PiecedText {
    pub(crate) text: String,
    pub(crate) pieces: Vec<CapPiece>,
}

impl PiecedText {
    pub(crate) fn whole(input: &str) -> Self {
        let mut text = Self::default();
        text.copy(input, 0..input.len());
        text
    }

    pub(crate) fn inserted(text: &str) -> Self {
        let mut pieced = Self::default();
        pieced.insert(text);
        pieced
    }

    pub(crate) fn copy(&mut self, input: &str, range: std::ops::Range<usize>) {
        self.text.push_str(&input[range.clone()]);
        push_piece(&mut self.pieces, CapPiece::Input(range));
    }

    pub(crate) fn insert(&mut self, text: &str) {
        self.text.push_str(text);
        push_piece(&mut self.pieces, CapPiece::Inserted(text.to_string()));
    }

    /// Append another pieced text whose input ranges refer to the same input.
    fn append(&mut self, other: PiecedText) {
        self.text.push_str(&other.text);
        for piece in other.pieces {
            push_piece(&mut self.pieces, piece);
        }
    }

    /// Keep only the first `len` bytes (a char boundary of `text`).
    fn truncate(&mut self, len: usize) {
        self.text.truncate(len);
        let mut kept = 0;
        let mut pieces = Vec::new();
        for piece in std::mem::take(&mut self.pieces) {
            if kept >= len {
                break;
            }
            let room = len - kept;
            let piece = match piece {
                CapPiece::Input(range) if range.len() > room => {
                    CapPiece::Input(range.start..range.start + room)
                }
                CapPiece::Inserted(text) if text.len() > room => {
                    CapPiece::Inserted(text[..room].to_string())
                }
                piece => piece,
            };
            kept += piece_len(&piece);
            pieces.push(piece);
        }
        self.pieces = pieces;
    }

    /// `self` was capped from `inner.text`. Re-express its copied ranges in
    /// terms of `inner`'s own input, so they point at the original bytes.
    pub(crate) fn through(self, inner: &PiecedText) -> PiecedText {
        let mut pieces = Vec::new();
        for piece in self.pieces {
            let range = match piece {
                CapPiece::Input(range) => range,
                inserted => {
                    push_piece(&mut pieces, inserted);
                    continue;
                }
            };
            let mut offset = 0;
            for inner_piece in &inner.pieces {
                let len = piece_len(inner_piece);
                let from = range.start.max(offset);
                let to = range.end.min(offset + len);
                if from < to {
                    let local = from - offset..to - offset;
                    push_piece(
                        &mut pieces,
                        match inner_piece {
                            CapPiece::Input(source) => CapPiece::Input(
                                source.start + local.start..source.start + local.end,
                            ),
                            CapPiece::Inserted(text) => CapPiece::Inserted(text[local].to_string()),
                        },
                    );
                }
                offset += len;
            }
        }
        PiecedText {
            text: self.text,
            pieces,
        }
    }

    fn into_capped(self, truncated: bool) -> CappedText {
        CappedText {
            text: self.text,
            truncated,
        }
    }
}

fn piece_len(piece: &CapPiece) -> usize {
    match piece {
        CapPiece::Input(range) => range.len(),
        CapPiece::Inserted(text) => text.len(),
    }
}

fn push_piece(pieces: &mut Vec<CapPiece>, piece: CapPiece) {
    if piece_len(&piece) == 0 {
        return;
    }
    match (pieces.last_mut(), piece) {
        (Some(CapPiece::Input(last)), CapPiece::Input(range)) if last.end == range.start => {
            last.end = range.end;
        }
        (Some(CapPiece::Inserted(last)), CapPiece::Inserted(text)) => last.push_str(&text),
        (_, piece) => pieces.push(piece),
    }
}

/// Byte offset of `line` inside `input`; `line` must be a subslice of it.
fn offset_in(input: &str, line: &str) -> usize {
    line.as_ptr() as usize - input.as_ptr() as usize
}

pub fn cap_final_output(input: &str) -> CappedText {
    cap_final_output_at_threshold(input, None, &[], false, FINAL_OUTPUT_CAP_BYTES)
}

pub fn cap_final_output_with_marker(input: &str, marker: &str) -> CappedText {
    cap_final_output_at_threshold(input, Some(marker), &[], false, FINAL_OUTPUT_CAP_BYTES)
}

/// A compressed reply must retain the ending of each capture, not just the
/// ending of their concatenation. Reserve those lines before ordinary context.
/// `failed` (a known non-zero exit) also keeps failure lines from the cut
/// middle of the output.
pub(crate) fn cap_final_output_preserving(
    input: &str,
    marker: Option<&str>,
    final_lines: &[String],
    failed: bool,
) -> CappedText {
    cap_final_output_at_threshold(
        input,
        marker,
        final_lines,
        failed,
        FINAL_OUTPUT_BODY_CAP_BYTES,
    )
}

fn cap_final_output_at_threshold(
    input: &str,
    marker: Option<&str>,
    final_lines: &[String],
    failed: bool,
    threshold: usize,
) -> CappedText {
    let (pieced, truncated) = cap_preserving_pieces(
        input,
        threshold,
        FINAL_OUTPUT_HEAD_BYTES,
        FINAL_OUTPUT_TAIL_BYTES.min(threshold - FINAL_OUTPUT_HEAD_BYTES),
        marker,
        final_lines,
        failed,
        None,
    );
    pieced.into_capped(truncated)
}

#[allow(clippy::too_many_arguments)]
fn cap_preserving_pieces(
    input: &str,
    threshold: usize,
    keep_head: usize,
    keep_tail: usize,
    marker: Option<&str>,
    final_lines: &[String],
    rescue_failures: bool,
    completion_exit_ok: Option<bool>,
) -> (PiecedText, bool) {
    let header = super::escape_output::header_len(input.as_bytes());
    if header != 0 && header < threshold {
        // Set the per-launch line aside before the verdict and tail selectors
        // spend the remaining budget. Preserve its source byte range, too.
        let mut rest = PiecedText::default();
        rest.copy(input, header..input.len());
        let (body, truncated) = cap_body_pieces(
            &rest.text,
            threshold - header,
            keep_head.saturating_sub(header),
            keep_tail,
            marker,
            final_lines,
            rescue_failures,
            completion_exit_ok,
        );
        let mut result = PiecedText::whole(&input[..header]);
        result.append(body.through(&rest));
        return (result, truncated);
    }
    cap_body_pieces(
        input,
        threshold,
        keep_head,
        keep_tail,
        marker,
        final_lines,
        rescue_failures,
        completion_exit_ok,
    )
}

#[allow(clippy::too_many_arguments)]
fn cap_body_pieces(
    input: &str,
    threshold: usize,
    keep_head: usize,
    keep_tail: usize,
    marker: Option<&str>,
    final_lines: &[String],
    rescue_failures: bool,
    completion_exit_ok: Option<bool>,
) -> (PiecedText, bool) {
    cap_test_verdict(
        input,
        threshold,
        keep_head,
        keep_tail,
        marker,
        final_lines,
        rescue_failures,
        completion_exit_ok,
    )
    .map(|pieced| (pieced, true))
    .unwrap_or_else(|| {
        let threshold =
            threshold + completion_recovery_overhead(marker, completion_exit_ok == Some(true));
        match marker {
            Some(marker) => {
                cap_head_tail_with_marker_pieces(input, threshold, keep_head, keep_tail, marker)
            }
            None => cap_head_tail_pieces(input, threshold, keep_head, keep_tail),
        }
    })
}

fn completion_recovery_overhead(marker: Option<&str>, hint_is_overhead: bool) -> usize {
    // On success or when a test run fails, artifact paths are metadata and
    // must not take bytes away from the test verdicts.
    if hint_is_overhead {
        marker
            .filter(|marker| !marker.is_empty())
            .map_or(0, |marker| marker.len() + 1)
    } else {
        0
    }
}

/// Command output threshold for a completion preview, excluding the recovery
/// hint on success and for failed test runs.
pub fn completion_preview_threshold(exit_ok: bool) -> usize {
    completion_caps(exit_ok).0
}

fn completion_caps(exit_ok: bool) -> (usize, usize, usize) {
    if exit_ok {
        (
            COMPLETION_SUCCESS_PREVIEW_BYTES,
            COMPLETION_SUCCESS_HEAD_BYTES,
            COMPLETION_SUCCESS_TAIL_BYTES,
        )
    } else {
        (
            COMPLETION_FAILURE_PREVIEW_BYTES,
            COMPLETION_FAILURE_HEAD_BYTES,
            COMPLETION_FAILURE_TAIL_BYTES,
        )
    }
}

/// Cap a completion preview by exit status: success keeps a short tail,
/// failure keeps a small head plus a larger tail (see the constants above).
pub fn cap_completion_output(input: &str, exit_ok: bool) -> CappedText {
    cap_completion_output_preserving(input, None, exit_ok, &[])
}

pub fn cap_completion_output_with_marker(input: &str, marker: &str, exit_ok: bool) -> CappedText {
    cap_completion_output_preserving(input, Some(marker), exit_ok, &[])
}

pub(crate) fn cap_completion_output_preserving(
    input: &str,
    marker: Option<&str>,
    exit_ok: bool,
    final_lines: &[String],
) -> CappedText {
    let (pieced, truncated) =
        cap_completion_output_preserving_pieces(input, marker, exit_ok, final_lines);
    pieced.into_capped(truncated)
}

/// [`cap_completion_output_preserving`] that also reports which input bytes
/// each run of the capped text was copied from.
pub(crate) fn cap_completion_output_preserving_pieces(
    input: &str,
    marker: Option<&str>,
    exit_ok: bool,
    final_lines: &[String],
) -> (PiecedText, bool) {
    let (threshold, head, tail) = completion_caps(exit_ok);
    // Completion previews are a short glance; full replies keep failure lines.
    cap_preserving_pieces(
        input,
        threshold,
        head,
        tail,
        marker,
        final_lines,
        false,
        Some(exit_ok),
    )
}

/// Reserve the runner's verdict before spending bytes on ordinary head/tail
/// context. Cargo writes test results to stdout and progress/rerun instructions
/// to stderr; concatenating those streams puts the results in the *middle*.
/// A chronological byte cut can therefore hide every failure in a failed run.
///
/// Keep test verdicts within the byte budget, dropping extra failure details
/// rather than cutting the lines the agent needs to read.
#[allow(clippy::too_many_arguments)]
fn cap_test_verdict(
    input: &str,
    body_threshold: usize,
    keep_head: usize,
    keep_tail: usize,
    marker: Option<&str>,
    final_lines: &[String],
    rescue_failures: bool,
    completion_exit_ok: Option<bool>,
) -> Option<PiecedText> {
    let mut threshold =
        body_threshold + completion_recovery_overhead(marker, completion_exit_ok == Some(true));
    if input.len() + marker.map_or(0, |marker| marker.len() + 1) <= threshold {
        return None;
    }
    let lines: Vec<&str> = input.trim_end().lines().collect();
    let verdict = crate::compress::cargo::test_verdict(&lines);
    let last = lines.len().checked_sub(1)?;
    let completion_preview = completion_exit_ok.is_some();
    let wrapper_failures = if completion_exit_ok.map_or(rescue_failures, |ok| !ok) {
        crate::compress::wrapper_failures::scan(lines.iter().copied())
    } else {
        Vec::new()
    };
    let successful_test = verdict
        .as_ref()
        .is_some_and(|verdict| verdict.leading_failure_end.is_none())
        && completion_exit_ok.unwrap_or(!rescue_failures);
    let failed_test = verdict.is_some() && !completion_exit_ok.unwrap_or(!rescue_failures);
    if failed_test && completion_preview {
        threshold += completion_recovery_overhead(marker, true);
        if let Some(marker) = marker.filter(|marker| !marker.is_empty()) {
            if input.len() <= body_threshold {
                return Some(append_marker_line(input, marker));
            }
        }
    }
    let last_line_overflows = completion_preview && lines[last].len() >= body_threshold;
    if !rescue_failures
        && verdict.is_none()
        && wrapper_failures.is_empty()
        && final_lines.is_empty()
        && (lines[last].len() <= keep_tail || last_line_overflows)
    {
        return None;
    }
    let mut required = vec![false; lines.len()];
    let mut empty = vec![false; lines.len()];
    let mut leading_failure_end = None;
    if let Some(verdict) = &verdict {
        leading_failure_end = verdict.leading_failure_end;
        for &index in &verdict.required {
            required[index] = true;
        }
        for &index in &verdict.empty_results {
            empty[index] = true;
        }
        if let Some(index) = verdict.final_error.filter(|_| failed_test) {
            required[index] = true;
        }
    }
    let mut closing_lines = vec![last];
    for final_line in final_lines {
        let Some(index) = lines
            .iter()
            .rposition(|line| *line == final_line)
            .or_else(|| {
                if successful_test || failed_test {
                    // The terminal cache may already have cut a stream ending.
                    // Match its cut form so the completion cap still protects it.
                    lines.iter().rposition(|line| {
                        crate::compress::line_cut::is_cut_form_of(line, final_line)
                    })
                } else {
                    None
                }
            })
        else {
            continue;
        };
        // Empty test targets already have an equivalent counted summary.
        // Do not turn the last empty target of stdout into a duplicate total.
        // Only the latest occurrence needs protection: a repeated "ok" must
        // not make every earlier "ok" mandatory and defeat the byte budget.
        if !empty[index] && !closing_lines.contains(&index) {
            required[index] = true;
            closing_lines.push(index);
        }
    }
    if let Some(index) = verdict
        .as_ref()
        .and_then(|verdict| verdict.final_error)
        .filter(|index| failed_test && !closing_lines.contains(index))
    {
        closing_lines.push(index);
    }
    // Like the compressor line cut, always retain the command's last line,
    // including a wrapper's verdict after the runner's own summary.
    required[last] = true;
    let mut empty_count = 0;
    let mut required_bytes = 0;
    for (index, is_empty) in empty.iter_mut().enumerate() {
        if required[index] {
            required_bytes += lines[index].len() + 1;
        }
        if *is_empty && !required[index] {
            empty_count += 1;
        } else {
            *is_empty = false;
        }
    }
    let empty_summary = format!("test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out ({empty_count} empty test targets)");
    let empty_bytes = if empty_count > 0 {
        empty_summary.len() + 1
    } else {
        0
    };
    required_bytes += empty_bytes;
    let marker = marker
        .filter(|marker| !marker.is_empty())
        .unwrap_or("[truncated output; full output unavailable]");
    let minimum_body = if successful_test || failed_test {
        (REQUIRED_LINE_MIN_BYTES + 1) * closing_lines.len() + empty_bytes
    } else {
        REQUIRED_LINE_MIN_BYTES
    };
    let marker = if completion_preview {
        marker
    } else {
        let capacity = threshold.saturating_sub(minimum_body + 2);
        let end = floor_char_boundary(marker, capacity.min(marker.len()));
        &marker[preserve_token_boundaries(marker.as_bytes(), 0..end, capacity)]
    };
    let essentials_budget = threshold.saturating_sub(marker.len() + 2);
    let crowded_failure = failed_test && required_bytes - 1 > essentials_budget;
    let mut wrapper_lines = Vec::new();
    // Failures of the script itself move to the top, out of their order, so
    // they get the label of the other rescued lines.
    let label_bytes = crate::compress::PRESERVED_FAILURES_LABEL.len() + 1;
    let chosen = if wrapper_failures.is_empty() {
        ((successful_test || failed_test) && required_bytes - 1 > essentials_budget).then(|| {
            let room = (essentials_budget + 1).saturating_sub(empty_bytes);
            let selection =
                TestLineSelection::reserve_closings(&lines, &required, &closing_lines, room);
            if crowded_failure {
                select_failed_test_lines(&lines, verdict.as_ref().unwrap(), selection)
            } else {
                select_successful_test_lines(&lines, &required, &empty, &closing_lines, selection)
            }
        })
    } else {
        let room = (essentials_budget + 1).saturating_sub(empty_bytes + label_bytes);
        let selection =
            TestLineSelection::reserve_closings(&lines, &required, &closing_lines, room);
        let (selection, selected_lines) = select_wrapper_failures(
            &lines,
            &wrapper_failures,
            verdict.as_ref(),
            &closing_lines,
            selection,
        );
        wrapper_lines = selected_lines;
        Some(if let Some(verdict) = &verdict {
            select_failed_test_lines(&lines, verdict, selection)
        } else {
            selection
        })
    };
    keep_panic_messages(
        &lines,
        &mut required,
        &empty,
        essentials_budget.saturating_sub(required_bytes - 1),
    );
    let mut context = PiecedText::default();
    let mut essentials = Vec::new();
    let mut preferred = Vec::new();
    let mut wrapper_lines = wrapper_lines.into_iter().peekable();
    let mut leading_count = 0;
    let mut context_lines = 0;
    let mut counted_empty = false;
    for (index, line) in lines.iter().enumerate() {
        let line_range = offset_in(input, line)..offset_in(input, line) + line.len();
        let limit = chosen.as_ref().map_or_else(
            || required[index].then_some(line.len()),
            |chosen| chosen.limits[index],
        );
        if limit.is_some() || empty[index] {
            if empty[index] && counted_empty {
                continue;
            }
            if let Some(limit) = limit {
                let entry = (Some(line_range.start), *line, limit);
                if wrapper_lines.next_if_eq(&index).is_some() {
                    preferred.push(entry);
                } else {
                    essentials.push(entry);
                    if leading_failure_end.is_some_and(|end| index <= end) {
                        leading_count += 1;
                    }
                }
            } else {
                essentials.push((None, empty_summary.as_str(), empty_summary.len()));
                counted_empty = true;
            }
        } else if !required[index] && !crowded_failure {
            // A second cut writes the label again above the same lines.
            if *line == crate::compress::PRESERVED_FAILURES_LABEL
                && wrapper_lines.peek() == Some(&(index + 1))
            {
                continue;
            }
            if context_lines > 0 {
                context.insert("\n");
            }
            context_lines += 1;
            context.copy(input, line_range);
        }
    }
    let budget = if completion_preview && chosen.is_none() && !failed_test {
        usize::MAX
    } else {
        essentials_budget
    };
    // Keep the failure block first in the preview, but budget the closing
    // verdicts first so a long failure list cannot crowd out the totals.
    let (leading, essentials) = essentials.split_at(leading_count);
    let line_bytes: usize = preferred.iter().map(|(_, _, limit)| limit + 1).sum();
    let preferred_bytes = if preferred.is_empty() {
        0
    } else {
        line_bytes + label_bytes
    };
    let budget = budget.saturating_sub(preferred_bytes);
    let preferred = cap_leading_required_lines(input, &preferred, line_bytes);
    let leading_reserve = if failed_test {
        // The whole-line selection already budgeted these bytes. Reserving
        // an arbitrary minimum here can cut a line that fit the selection.
        leading.iter().map(|(_, _, limit)| limit + 1).sum()
    } else if !leading.is_empty() && budget > 2 * REQUIRED_LINE_MIN_BYTES {
        REQUIRED_LINE_MIN_BYTES + 1
    } else {
        0
    };
    let essentials = cap_required_lines(input, essentials, budget.saturating_sub(leading_reserve));
    let ending_bytes = essentials.text.len() + usize::from(!essentials.text.is_empty());
    let leading = cap_leading_required_lines(input, leading, budget.saturating_sub(ending_bytes));
    let leading_bytes = leading.text.len() + usize::from(!leading.text.is_empty());
    let available = threshold
        .saturating_sub(leading_bytes + preferred_bytes + essentials.text.len() + marker.len() + 2);
    // Keep the familiar head plus up to twenty final context lines, bounded by
    // the compressor tail window. Mandatory verdict lines do not spend that
    // window, and the actual last command line is already in essentials.
    let mut tail_bytes = 0;
    let mut tail_lines = 0;
    for line in context.text.lines().rev() {
        let bytes = line.len() + 1;
        if tail_lines == crate::compress::line_cut::TAIL_WINDOW_LINES
            || tail_bytes + bytes > keep_tail.min(crate::compress::line_cut::TAIL_WINDOW_BYTES)
        {
            break;
        }
        tail_bytes += bytes;
        tail_lines += 1;
    }
    let cap_context = |reserve: usize| {
        let available = available.saturating_sub(reserve);
        cap_head_tail_with_marker_pieces(
            &context.text,
            available + marker.len() + 1,
            keep_head.min(available),
            tail_bytes.min(available),
            marker,
        )
        .0
    };
    let mut capped = cap_context(0);
    // A failed command's error can sit anywhere in a long output; the head and
    // tail windows above keep neither the middle nor its failure lines. Keep
    // up to RESCUED_FAILURE_LINES of them from the cut. The block's bytes come
    // out of the head budget, which changes what the cut drops, so pick the
    // lines again from the new cut; the third pass reserves the block's
    // largest possible size, so it always fits.
    let mut rescued = PiecedText::default();
    if rescue_failures && available > crate::compress::PRESERVED_FAILURES_LABEL.len() + 2 {
        let mut reserve = 0;
        for attempt in 0..3 {
            rescued = rescued_failure_lines(&context.text, &capped, available);
            let needed = if rescued.text.is_empty() {
                0
            } else {
                rescued.text.len() + 1
            };
            if needed <= reserve {
                break;
            }
            reserve = if attempt == 0 {
                needed
            } else {
                RESCUED_FAILURE_BLOCK_MAX_BYTES
            };
            capped = cap_context(reserve);
        }
    }
    let mut capped = capped.through(&context);
    capped.truncate(capped.text.trim_end().len());
    if !rescued.text.is_empty() || !essentials.text.is_empty() {
        capped.insert("\n");
    }
    if !rescued.text.is_empty() {
        capped.append(rescued.through(&context));
        capped.insert("\n");
    }
    capped.append(essentials);
    let mut output = leading;
    if !preferred.text.is_empty() {
        if !output.text.is_empty() {
            output.insert("\n");
        }
        output.insert(crate::compress::PRESERVED_FAILURES_LABEL);
        output.insert("\n");
        output.append(preferred);
    }
    if !output.text.is_empty() {
        output.insert("\n");
    }
    output.append(capped);
    Some(output)
}

struct TestLineSelection {
    limits: Vec<Option<usize>>,
    room: usize,
}

impl TestLineSelection {
    fn reserve_closings(lines: &[&str], required: &[bool], closing: &[usize], room: usize) -> Self {
        let mut selection = Self {
            limits: vec![None; lines.len()],
            room,
        };
        let fragment_bytes = (room / closing.len())
            .saturating_sub(1)
            .min(2 * REQUIRED_LINE_MIN_BYTES);
        let floor_bytes = |index: usize| lines[index].len().min(fragment_bytes) + 1;
        let mut floor: usize = closing.iter().copied().map(floor_bytes).sum();
        let last_total = |prefix| {
            lines
                .iter()
                .enumerate()
                .rfind(|(index, line)| required[*index] && line.trim_start().starts_with(prefix))
                .map(|(index, _)| index)
        };
        let totals = [last_total("Summary ["), last_total("cargo test total:")];
        let result = totals
            .iter()
            .all(Option::is_none)
            .then(|| last_total("test result:"))
            .flatten();
        // Keep space for the latest aggregate of each kind when a closing
        // line is long enough to compete with it.
        let primary_totals = totals
            .into_iter()
            .flatten()
            .chain(result)
            .filter(|index| !closing.contains(index));
        let aggregate_bytes: usize = primary_totals
            .clone()
            .map(|index| lines[index].len() + 1)
            .sum();
        let mut available = room - aggregate_bytes.min(room.saturating_sub(floor));
        for &index in closing {
            let fragment = floor_bytes(index);
            floor -= fragment;
            let whole = lines[index].len() + 1;
            let bytes = if whole <= available.saturating_sub(floor) {
                whole
            } else {
                fragment
            };
            if let Some(left) = available.checked_sub(bytes) {
                selection.limits[index] = Some(bytes - 1);
                selection.room -= bytes;
                available = left;
            }
        }
        for index in primary_totals {
            selection.keep_whole(index, lines[index]);
        }
        selection
    }

    fn keep_whole(&mut self, index: usize, line: &str) {
        if self.limits[index].is_none() {
            if let Some(left) = self.room.checked_sub(line.len() + 1) {
                self.limits[index] = Some(line.len());
                self.room = left;
            }
        }
    }
}

fn select_wrapper_failures(
    lines: &[&str],
    failures: &[crate::compress::wrapper_failures::WrapperFailure<'_>],
    cargo: Option<&crate::compress::cargo::TestVerdict>,
    closing: &[usize],
    mut selection: TestLineSelection,
) -> (TestLineSelection, Vec<usize>) {
    // Leave room for an actual runner failure before spending the budget on
    // script failures, then name the other failures before keeping reasons.
    if let Some(first) = cargo.and_then(|verdict| verdict.failure_names.first()) {
        selection.keep_whole(*first, lines[*first]);
    }
    let mut preferred = Vec::new();
    for failure in failures {
        let (index, line) = failure.verdict;
        selection.keep_whole(index, line);
        if selection.limits[index].is_some() && !closing.contains(&index) {
            preferred.push(index);
        }
    }
    for (index, line) in lines.iter().enumerate() {
        if crate::compress::wrapper_failures::is_runner_failure(line) {
            selection.keep_whole(index, line);
            if selection.limits[index].is_some() && !closing.contains(&index) {
                preferred.push(index);
            }
        }
    }
    if let Some(cargo) = cargo {
        for &index in &cargo.failure_names {
            selection.keep_whole(index, lines[index]);
        }
        for &index in &cargo.required {
            if lines[index]
                .trim_start()
                .starts_with("test result: FAILED.")
            {
                selection.keep_whole(index, lines[index]);
            }
        }
    }
    for failure in failures {
        if selection.limits[failure.verdict.0].is_none() {
            continue;
        }
        for &(index, line) in failure.reason.iter().rev().flatten() {
            selection.keep_whole(index, line);
            if selection.limits[index].is_some()
                && !closing.contains(&failure.verdict.0)
                && !closing.contains(&index)
            {
                preferred.push(index);
            }
        }
    }
    preferred.sort_unstable();
    preferred.dedup();
    (selection, preferred)
}

fn select_failed_test_lines(
    lines: &[&str],
    verdict: &crate::compress::cargo::TestVerdict,
    mut selection: TestLineSelection,
) -> TestLineSelection {
    let mut keep_if_fits = |index| selection.keep_whole(index, lines[index]);
    let mut nextest_summary = false;
    for &index in verdict.required.iter().rev() {
        let line = lines[index].trim_start();
        if line.starts_with("Summary [") || line.starts_with("cargo test total:") {
            nextest_summary |= line.starts_with("Summary [");
            keep_if_fits(index);
        }
    }
    // Nextest's captured libtest verdicts each describe only one test;
    // when the overall Summary is present they are not aggregate verdicts.
    if !nextest_summary {
        for &index in &verdict.required {
            if lines[index]
                .trim_start()
                .starts_with("test result: FAILED.")
            {
                keep_if_fits(index);
            }
        }
    }
    if let Some(&first) = verdict.failure_names.first() {
        keep_if_fits(first);
    }
    for &index in &verdict.panic_locations {
        keep_if_fits(index);
    }
    for &index in &verdict.failure_details {
        keep_if_fits(index);
    }
    if let Some(&last) = verdict.failure_names.last() {
        keep_if_fits(last);
    }
    for &index in &verdict.failure_names {
        keep_if_fits(index);
    }
    for &index in verdict.required.iter().rev() {
        keep_if_fits(index);
    }
    selection
}

// Nextest can print an individual libtest verdict for every successful test.
// Test output can also contain expected panics. Spend bytes on the aggregate
// verdicts and command endings before keeping individual test details.
fn select_successful_test_lines(
    lines: &[&str],
    required: &[bool],
    empty: &[bool],
    closing_lines: &[usize],
    mut selection: TestLineSelection,
) -> TestLineSelection {
    for (index, line) in lines.iter().enumerate().rev() {
        let trimmed = line.trim_start();
        if required[index]
            && (trimmed.starts_with("cargo test total:") || trimmed.starts_with("Summary ["))
        {
            selection.keep_whole(index, line);
        }
    }
    let mut keep_if_fits = |index| selection.keep_whole(index, lines[index]);
    // A wrapper may print a second verdict just before its final line.
    for &index in closing_lines {
        if let Some(previous) = lines[..index]
            .iter()
            .rposition(|line| !line.trim().is_empty())
        {
            if !empty[previous] {
                keep_if_fits(previous);
            }
        }
    }
    for index in (0..required.len()).rev().filter(|&index| required[index]) {
        keep_if_fits(index);
    }
    selection
}

// The test verdict already protects each selected panic location. Preserve
// its following message when it fits without evicting required verdict lines.
fn keep_panic_messages(lines: &[&str], required: &mut [bool], empty: &[bool], mut room: usize) {
    for (index, pair) in lines.windows(2).enumerate() {
        if room == 0 {
            break;
        }
        if !required[index] || required[index + 1] || empty[index + 1] {
            continue;
        }
        let location = pair[0].trim();
        let header = location.starts_with("thread '") && location.contains(" panicked at ");
        let split_header = index > 0 && lines[index - 1].trim_end().ends_with("panicked at");
        if location.ends_with(':') && (header || split_header) {
            if let Some(remaining) = room.checked_sub(pair[1].len() + 1) {
                required[index + 1] = true;
                room = remaining;
            }
        }
    }
}

// A cut line needs room for the byte-count marker and some actual output.
const REQUIRED_LINE_MIN_BYTES: usize = 64;

fn cap_leading_required_lines(
    input: &str,
    lines: &[(Option<usize>, &str, usize)],
    budget: usize,
) -> PiecedText {
    let Some((first, rest)) = lines.split_first() else {
        return PiecedText::default();
    };
    // Keep the first failure even when the shared cap must drop older lines.
    // An unusually long first line should leave room for the block's verdict.
    let verdict_reserve = rest.last().map_or(0, |(_, _, limit)| limit + 1);
    let first_budget = budget
        .saturating_sub(verdict_reserve)
        .max(budget.min(REQUIRED_LINE_MIN_BYTES));
    let mut leading = cap_required_lines(input, std::slice::from_ref(first), first_budget);
    let first_bytes = leading.text.len() + usize::from(!leading.text.is_empty());
    let rest = cap_required_lines(input, rest, budget.saturating_sub(first_bytes));
    if !rest.text.is_empty() {
        if !leading.text.is_empty() {
            leading.insert("\n");
        }
        leading.append(rest);
    }
    leading
}

fn cap_required_lines(
    input: &str,
    lines: &[(Option<usize>, &str, usize)],
    budget: usize,
) -> PiecedText {
    let total = lines
        .iter()
        .map(|(_, _, limit)| limit + 1)
        .sum::<usize>()
        .saturating_sub(1);
    let (lines, per_line) = if total <= budget {
        (lines, usize::MAX)
    } else {
        // If even small fragments won't all fit, keep the most recent verdicts
        // and the final line. Give short lines their exact size before sharing
        // the remaining bytes evenly among the long lines.
        let first = lines
            .len()
            .saturating_sub((budget + 1) / (REQUIRED_LINE_MIN_BYTES + 1));
        let lines = &lines[first..];
        let mut lengths: Vec<_> = lines.iter().map(|&(_, _, limit)| limit).collect();
        lengths.sort_unstable();
        let mut room = budget.saturating_sub(lines.len().saturating_sub(1));
        let mut per_line = 0;
        for (index, len) in lengths.into_iter().enumerate() {
            per_line = room / (lines.len() - index);
            if len > per_line {
                break;
            }
            room -= len;
        }
        (lines, per_line)
    };

    let mut output = PiecedText::default();
    for (index, &(start, line, limit)) in lines.iter().enumerate() {
        if index > 0 {
            output.insert("\n");
        }
        let append = |output: &mut PiecedText, range: std::ops::Range<usize>| match start {
            Some(start) => output.copy(input, start + range.start..start + range.end),
            None => output.insert(&line[range]),
        };
        let limit = limit.min(per_line);
        if line.len() <= limit {
            append(&mut output, 0..line.len());
        } else {
            // Keep the cut marker inline so one input line still counts as one
            // displayed line in the bash output.
            let marker_len = "...<truncated  bytes>...".len() + line.len().ilog10() as usize + 1;
            let room = limit.saturating_sub(marker_len);
            let head = floor_char_boundary(line, room / 3);
            let tail = ceil_char_boundary(line, line.len() - (room - head));
            let head = preserve_token_boundaries(line.as_bytes(), 0..head, room).end;
            let tail = preserve_token_boundaries(line.as_bytes(), tail..line.len(), room).start;
            append(&mut output, 0..head);
            output.insert(&format!("...<truncated {} bytes>...", tail - head));
            append(&mut output, tail..line.len());
        }
    }
    output
}

/// Most failure lines a failed command's reply keeps from the cut middle of
/// its output, and the most bytes those lines may take together.
const RESCUED_FAILURE_LINES: usize = 20;
const RESCUED_FAILURE_BYTES: usize = crate::compress::line_cut::TAIL_WINDOW_BYTES;
/// The rescued block at its largest: label, lines and their newlines, plus
/// the newline that joins the block to what follows it.
const RESCUED_FAILURE_BLOCK_MAX_BYTES: usize = crate::compress::PRESERVED_FAILURES_LABEL.len()
    + RESCUED_FAILURE_BYTES
    + RESCUED_FAILURE_LINES
    + 1;

#[cfg(test)]
thread_local! {
    static RESCUE_LINES_EXAMINED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The labelled block of failure lines that `capped` (cut from `context`)
/// dropped, in output order, in `context` coordinates. Empty when none was
/// dropped. Scanning stops at the line limit; a line larger than the bytes
/// left is skipped. A line already shown, or rescued once, is not repeated.
fn rescued_failure_lines(context: &str, capped: &PiecedText, available: usize) -> PiecedText {
    let mut gaps = Vec::new();
    let mut kept_to = 0;
    for piece in &capped.pieces {
        if let CapPiece::Input(range) = piece {
            if range.start > kept_to {
                gaps.push(kept_to..range.start);
            }
            kept_to = kept_to.max(range.end);
        }
    }
    if kept_to < context.len() {
        gaps.push(kept_to..context.len());
    }
    let mut block = PiecedText::default();
    let mut shown: Option<std::collections::HashSet<&str>> = None;
    let mut seen = std::collections::HashSet::new();
    let mut lower = String::new();
    let (mut lines, mut bytes) = (0, 0);
    'gaps: for gap in gaps {
        // Only whole lines: a gap that starts inside a line skips its rest.
        let mut start = gap.start;
        if start > 0 && context.as_bytes()[start - 1] != b'\n' {
            match context[start..gap.end].find('\n') {
                Some(at) => start += at + 1,
                None => continue,
            }
        }
        while start < gap.end {
            let end = context[start..]
                .find('\n')
                .map_or(context.len(), |at| start + at);
            if end > gap.end {
                break;
            }
            #[cfg(test)]
            RESCUE_LINES_EXAMINED.with(|count| count.set(count.get() + 1));
            let line = context[start..end].trim_end_matches('\r');
            let line_start = start;
            start = end + 1;
            let trimmed = line.trim();
            let block_size = if block.text.is_empty() {
                crate::compress::PRESERVED_FAILURES_LABEL.len()
            } else {
                block.text.len()
            };
            if trimmed.is_empty()
                || bytes + line.len() > RESCUED_FAILURE_BYTES
                || block_size + line.len() + 2 > available
                || crate::compress::wrapper_failures::is_passing_line(trimmed)
            {
                continue;
            }
            lower.clear();
            lower.push_str(trimmed);
            lower.make_ascii_lowercase();
            if !crate::compress::line_has_failure_signal_lower(trimmed, &lower) {
                continue;
            }
            let shown = shown.get_or_insert_with(|| capped.text.lines().map(str::trim).collect());
            if shown.contains(trimmed) || !seen.insert(trimmed) {
                continue;
            }
            if block.text.is_empty() {
                block.insert(crate::compress::PRESERVED_FAILURES_LABEL);
            }
            block.insert("\n");
            block.copy(context, line_start..line_start + line.len());
            lines += 1;
            bytes += line.len();
            if lines == RESCUED_FAILURE_LINES {
                break 'gaps;
            }
        }
    }
    block
}

pub fn cap_head_tail(
    input: &str,
    threshold_bytes: usize,
    keep_head: usize,
    keep_tail: usize,
) -> CappedText {
    let (pieced, truncated) = cap_head_tail_pieces(input, threshold_bytes, keep_head, keep_tail);
    pieced.into_capped(truncated)
}

fn cap_head_tail_pieces(
    input: &str,
    threshold_bytes: usize,
    keep_head: usize,
    keep_tail: usize,
) -> (PiecedText, bool) {
    if input.len() <= threshold_bytes {
        return (PiecedText::whole(input), false);
    }

    let mut head_end = floor_char_boundary(input, keep_head.min(input.len()));
    let mut tail_start = ceil_char_boundary(input, input.len().saturating_sub(keep_tail));

    if head_end >= tail_start {
        return (PiecedText::whole(input), false);
    }

    let mut preserve = false;
    loop {
        if preserve {
            head_end =
                preserve_token_boundaries(input.as_bytes(), 0..head_end, threshold_bytes).end;
            tail_start = preserve_token_boundaries(
                input.as_bytes(),
                tail_start..input.len(),
                threshold_bytes,
            )
            .start;
        }
        let truncated_bytes = tail_start - head_end;
        let marker_len = usize::from(head_end > 0 && !input[..head_end].ends_with('\n'))
            + "...<truncated ".len()
            + truncated_bytes.to_string().len()
            + " bytes>...\n".len();
        let max_tail = threshold_bytes.saturating_sub(head_end + marker_len);
        let adjusted_tail_start = ceil_char_boundary(input, input.len().saturating_sub(max_tail));
        if adjusted_tail_start <= tail_start {
            if preserve {
                break;
            }
            // Apply the boundary rule after settling the original byte budget,
            // so the adjustment never buys room to show a longer tail.
            preserve = true;
            continue;
        }
        tail_start = adjusted_tail_start;
        if head_end >= tail_start {
            return (PiecedText::whole(input), false);
        }
    }

    let truncated_bytes = tail_start - head_end;
    let mut output = PiecedText::default();
    output.copy(input, 0..head_end);
    // Only insert a separator newline when there IS a head that doesn't end
    // with one — mirroring marker_prefix_len above. With keep_head == 0 the
    // old `!output.ends_with('\n')` check pushed an unbudgeted leading
    // newline (empty string never ends with '\n'), overshooting the
    // threshold by one byte.
    if head_end > 0 && !output.text.ends_with('\n') {
        output.insert("\n");
    }
    output.insert(&format!("...<truncated {truncated_bytes} bytes>...\n"));
    output.copy(input, tail_start..input.len());

    (output, true)
}

pub fn cap_head_tail_with_marker(
    input: &str,
    threshold_bytes: usize,
    keep_head: usize,
    keep_tail: usize,
    marker: &str,
) -> CappedText {
    let (pieced, truncated) =
        cap_head_tail_with_marker_pieces(input, threshold_bytes, keep_head, keep_tail, marker);
    pieced.into_capped(truncated)
}

fn cap_head_tail_with_marker_pieces(
    input: &str,
    threshold_bytes: usize,
    keep_head: usize,
    keep_tail: usize,
    marker: &str,
) -> (PiecedText, bool) {
    if marker.is_empty() {
        return cap_head_tail_pieces(input, threshold_bytes, keep_head, keep_tail);
    }
    if input.len() <= threshold_bytes {
        let with_marker = append_marker_line(input, marker);
        if with_marker.text.len() <= threshold_bytes {
            return (with_marker, true);
        }
    }

    let mut head_budget = keep_head.min(input.len());
    let mut tail_budget = keep_tail.min(input.len());
    let mut seen_budgets = Vec::new();

    for _ in 0..8 {
        let head_end = floor_char_boundary(input, head_budget);
        let marker_prefix_len = if head_end == 0 || input[..head_end].ends_with('\n') {
            0
        } else {
            1
        };
        let marker_len = marker_prefix_len + marker.len() + 1;
        let available = threshold_bytes.saturating_sub(marker_len);
        let next_head = keep_head.min(available).min(input.len());
        let next_tail = keep_tail
            .min(available.saturating_sub(next_head))
            .min(input.len().saturating_sub(next_head));

        if next_head == head_budget && next_tail == tail_budget {
            break;
        }
        if seen_budgets.contains(&(next_head, next_tail)) {
            if next_head.saturating_add(next_tail) < head_budget.saturating_add(tail_budget) {
                head_budget = next_head;
                tail_budget = next_tail;
            }
            break;
        }
        seen_budgets.push((head_budget, tail_budget));
        head_budget = next_head;
        tail_budget = next_tail;
    }

    let head_end = floor_char_boundary(input, head_budget);
    let tail_start = ceil_char_boundary(input, input.len().saturating_sub(tail_budget));
    let tail_start = if head_end >= tail_start {
        input.len()
    } else {
        tail_start
    };
    let (head_end, tail_start) = snap_cut_to_lines(
        input,
        head_end,
        tail_start,
        threshold_bytes.saturating_sub(marker.len() + 1),
    );

    (
        marker_capped_output(input, head_end, tail_start, marker, threshold_bytes),
        true,
    )
}

/// Move a head/tail byte cut onto line boundaries.
///
/// The bash `shown N of M lines` trailer counts the lines around the cut, so a
/// cut through the middle of a line would show a fragment and count it as a
/// line. The head therefore ends after its last complete line and the tail
/// starts at its first complete line; both moves only shrink the kept text.
/// One exception: when the byte cut lands inside the final line, the tail is
/// widened to that whole line (the verdict of most commands) and the head gives
/// up bytes to pay for it, as long as the final line fits `budget` (the bytes
/// available for head plus tail). A final line larger than that is still cut.
fn snap_cut_to_lines(
    input: &str,
    head_end: usize,
    tail_start: usize,
    budget: usize,
) -> (usize, usize) {
    let line_start_at_or_before = |index: usize| input[..index].rfind('\n').map_or(0, |at| at + 1);
    let bytes = input.as_bytes();
    let mut head = if head_end == 0 || bytes[head_end - 1] == b'\n' {
        head_end
    } else {
        line_start_at_or_before(head_end)
    };
    if tail_start >= input.len() {
        return (head, tail_start);
    }

    let content_end = input.trim_end_matches(['\n', '\r']).len();
    let final_line_start = line_start_at_or_before(content_end);
    let mut tail = tail_start;
    if tail_start > 0 && bytes[tail_start - 1] != b'\n' {
        if tail_start <= final_line_start {
            tail = input[tail_start..]
                .find('\n')
                .map_or(tail_start, |at| tail_start + at + 1);
        } else if input.len() - final_line_start <= budget {
            tail = final_line_start;
            let head_budget = budget - (input.len() - final_line_start);
            if head > head_budget {
                head = line_start_at_or_before(floor_char_boundary(input, head_budget));
            }
        }
    }
    (head.min(tail), tail)
}

fn append_marker_line(input: &str, marker: &str) -> PiecedText {
    if input.is_empty() {
        return PiecedText::inserted(marker);
    }
    let mut output = PiecedText::default();
    output.copy(input, 0..input.trim_end().len());
    output.insert("\n");
    output.insert(marker);
    output
}

fn marker_capped_output(
    input: &str,
    head_end: usize,
    tail_start: usize,
    marker: &str,
    threshold_bytes: usize,
) -> PiecedText {
    let separator_len = usize::from(head_end > 0 && !input[..head_end].ends_with('\n'));
    let marker_line_len = marker.len().saturating_add(1);
    let tail_bytes = |start| input.len() - start + usize::from(start < input.len());
    let head_and_marker = head_end + separator_len + marker.len();
    // Choose the original byte window first; moving its edges must not let
    // this reply select a larger head or tail instead of the original cut.
    if head_and_marker + tail_bytes(tail_start) <= threshold_bytes {
        return marker_output(input, head_end, tail_start, marker, threshold_bytes);
    }

    let tail_budget = threshold_bytes.saturating_sub(head_end + separator_len + marker_line_len);
    let adjusted_tail_start = ceil_char_boundary(input, input.len().saturating_sub(tail_budget));
    let tail_start = tail_start.max(adjusted_tail_start);
    if head_and_marker + tail_bytes(tail_start) <= threshold_bytes {
        return marker_output(input, head_end, tail_start, marker, threshold_bytes);
    }

    // If the marker itself still fits, prefer preserving it and trimming all head
    // content before resorting to a marker-only hard cap.
    let tail_budget = threshold_bytes.saturating_sub(marker_line_len);
    let adjusted_tail_start = ceil_char_boundary(input, input.len().saturating_sub(tail_budget));
    if marker.len() + tail_bytes(adjusted_tail_start) <= threshold_bytes {
        return marker_output(input, 0, adjusted_tail_start, marker, threshold_bytes);
    }

    let end = floor_char_boundary(marker, threshold_bytes.min(marker.len()));
    let end = preserve_token_boundaries(marker.as_bytes(), 0..end, threshold_bytes).end;
    PiecedText::inserted(&marker[..end])
}

fn marker_output(
    input: &str,
    head_end: usize,
    tail_start: usize,
    marker: &str,
    capacity: usize,
) -> PiecedText {
    let head_end = preserve_token_boundaries(input.as_bytes(), 0..head_end, capacity).end;
    let tail_start =
        preserve_token_boundaries(input.as_bytes(), tail_start..input.len(), capacity).start;
    let mut output = PiecedText::default();
    output.copy(input, 0..head_end);
    if head_end > 0 && !output.text.ends_with('\n') {
        output.insert("\n");
    }
    output.insert(marker);
    if tail_start < input.len() {
        output.insert("\n");
        output.copy(input, tail_start..input.len());
    }
    output
}

pub fn quote_path(path: &str) -> String {
    // The path is shown to the agent as `read "<path>"` for the AFT read tool
    // (and, for the Unix-only `tail -n +N` form, a shell hint). The read tool
    // consumes the path literally, so we must NOT backslash-double: on Windows
    // `C:\Users\foo` would become `C:\\Users\\foo` and the agent would copy a
    // corrupted path. Only escape an embedded `"` so the surrounding quotes
    // can't be broken (paths containing `"` are illegal on Windows and rare on
    // Unix). Realistic Unix paths have no backslashes, so this is a no-op there.
    let escaped = path.replace('"', "\\\"");
    format!("\"{escaped}\"")
}

pub fn json_output_pointer(total_bytes: u64, path: &str) -> String {
    let kb = total_bytes.div_ceil(1024);
    let read = aft_base::tool_gate::reply_hint("read", "read ");
    format!(
        "[JSON output {kb} KB; full output: {read}{}]",
        quote_path(path)
    )
}

pub fn retained_json_output_pointer(
    total_bytes: u64,
    path: &str,
    truncated_prefix_bytes: u64,
) -> String {
    let kb = total_bytes.div_ceil(1024);
    let read = aft_base::tool_gate::reply_hint("read", "read ");
    format!(
        "[JSON output {kb} KB; truncated {truncated_prefix_bytes} bytes from saved output prefix; retained output: {read}{}]",
        quote_path(path)
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn token_boundaries_protect_bash_middle_and_completion_previews() {
        use super::*;

        let token = "Az-012345_6789+/=BCDef";
        let input = format!(
            "head {}{token}{}{token}{} tail",
            " ".repeat(49),
            " ".repeat(200),
            " ".repeat(48)
        );
        let middle = cap_head_tail(&input, 160, 64, 64);
        assert!(middle.text.starts_with("head "));
        assert!(middle.text.ends_with(" tail"));

        let (threshold, _, tail) = completion_caps(true);
        let input = format!(
            "{} {token}{} end",
            " ".repeat(threshold + 1),
            " ".repeat(tail - 14)
        );
        let marker = "[truncated output; full output unavailable]";
        let preview = cap_completion_output_with_marker(&input, marker, true);
        assert!(preview.text.ends_with(" end"));
        assert!(preview.text.contains(marker));
        assert!(preview.text.len() <= threshold + marker.len() + 1);
        assert!(middle.text.contains("<truncated "));

        for shown in [middle.text, preview.text] {
            for piece in token.as_bytes().windows(8) {
                assert!(!shown.as_bytes().windows(8).any(|bytes| bytes == piece));
            }
        }
    }

    use super::*;

    #[test]
    fn final_preview_reserves_space_for_list_trailer() {
        let input = "0123456789abcde\n".repeat(FINAL_OUTPUT_CAP_BYTES / 16);
        let preview = cap_final_output_preserving(&input, None, &[], false);
        assert!(preview.truncated);
        assert!(preview.text.len() <= FINAL_OUTPUT_BODY_CAP_BYTES);
    }

    #[test]
    fn capped_pieces_rebuild_the_capped_text_from_input_ranges() {
        let cargo = format!(
            "{}running 3 tests\ntest a ... ok\ntest b ... FAILED\n\nfailures:\n    b\n\ntest result: FAILED. 2 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out\n\n     Running unittests src/empty.rs\n\nrunning 0 tests\n\ntest result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n\nerror: test failed\n",
            "   Compiling crate v0.1.0\n".repeat(200)
        );
        let inputs = [
            "short\n".to_string(),
            format!("{}\n", "x".repeat(10_000)),
            format!("{}tail line\n", "line of output\n".repeat(500)),
            format!("{}final\r\n", "crlf line\r\n".repeat(400)),
            format!("{}\n\n\n{}", "a".repeat(700), "b".repeat(3000)),
            cargo,
        ];
        for input in &inputs {
            let last = input.trim_end().lines().last().unwrap().to_string();
            for exit_ok in [true, false] {
                for marker in [None, Some("[full output: read /tmp/stdout]")] {
                    for final_lines in [Vec::new(), vec![last.clone()]] {
                        let (pieced, truncated) = cap_completion_output_preserving_pieces(
                            input,
                            marker,
                            exit_ok,
                            &final_lines,
                        );
                        let rebuilt: String = pieced
                            .pieces
                            .iter()
                            .map(|piece| match piece {
                                CapPiece::Input(range) => &input[range.clone()],
                                CapPiece::Inserted(text) => text.as_str(),
                            })
                            .collect();
                        assert_eq!(rebuilt, pieced.text);
                        assert!(truncated || pieced.text == *input);
                    }
                }
            }
        }
    }

    /// A failed command keeps at most twenty failure lines from the cut
    /// middle, the first ones in output order, inside the reply cap. The scan
    /// stops at the twentieth: lines after it are never examined.
    #[test]
    fn failed_reply_cap_keeps_the_first_twenty_middle_failure_lines() {
        let mut input = "head line\n".repeat(1_000);
        for index in 0..30 {
            input.push_str(&format!("error: middle failure {index}\n"));
        }
        input.push_str(&"middle line\n".repeat(50_000));
        input.push_str(&"tail line\n".repeat(100));
        input.push_str("final verdict\n");
        let final_lines = vec!["final verdict".to_string()];
        let marker = "[cut]";

        let succeeded = cap_final_output_preserving(&input, Some(marker), &final_lines, false);
        assert!(!succeeded.text.contains("middle failure"));
        assert!(!succeeded
            .text
            .contains(crate::compress::PRESERVED_FAILURES_LABEL));

        RESCUE_LINES_EXAMINED.with(|count| count.set(0));
        let failed = cap_final_output_preserving(&input, Some(marker), &final_lines, true);
        let examined = RESCUE_LINES_EXAMINED.with(std::cell::Cell::get);
        assert!(
            failed.text.len() <= FINAL_OUTPUT_CAP_BYTES,
            "{}",
            failed.text.len()
        );
        let (_, rescued) = failed
            .text
            .split_once(&format!("{}\n", crate::compress::PRESERVED_FAILURES_LABEL))
            .expect("label");
        let expected: Vec<String> = (0..20)
            .map(|index| format!("error: middle failure {index}"))
            .chain(["final verdict".to_string()])
            .collect();
        assert_eq!(rescued.lines().collect::<Vec<_>>(), expected);
        // The head keeps most of the 1,000 head lines, so the scan starts in
        // the head's tail and ends at the twentieth failure line; it never
        // reaches the 50,000 middle lines. Three passes at most.
        assert!(examined < 3 * 1_100, "{examined} lines examined");
    }

    #[test]
    fn retained_json_pointer_does_not_claim_full_output() {
        let pointer = retained_json_output_pointer(2048, "/tmp/stdout", 4096);

        assert!(pointer.contains("truncated 4096 bytes from saved output prefix"));
        assert!(pointer.contains(r#"retained output: read "/tmp/stdout""#));
        assert!(!pointer.contains("full output"));
    }

    #[test]
    fn quote_path_preserves_windows_backslashes() {
        // The recovery marker shows the agent `read "<path>"` for the AFT read
        // tool, which consumes the path literally. A Windows path must survive
        // verbatim (no backslash doubling), otherwise the agent copies a broken
        // path. Regression for the cross-platform CI failure.
        assert_eq!(
            quote_path(r"C:\Users\foo\stdout"),
            r#""C:\Users\foo\stdout""#
        );
        assert_eq!(quote_path(r"C:\a\b"), r#""C:\a\b""#);
        assert_eq!(quote_path("/tmp/out"), r#""/tmp/out""#);
        // An embedded double-quote is still escaped so the wrapping can't break.
        assert_eq!(quote_path(r#"a"b"#), r#""a\"b""#);
    }

    #[test]
    fn head_tail_cap_respects_utf8_boundaries() {
        let input = format!("{}{}", "🦀".repeat(4_000), "tail");
        let capped = cap_head_tail(&input, 128, 64, 64);
        assert!(capped.truncated);
        assert!(capped.text.is_char_boundary(capped.text.len()));
        assert!(capped.text.contains("...<truncated "));
        assert!(capped.text.len() <= 128);
        assert!(capped.text.ends_with("tail"));
    }

    #[test]
    fn marker_cap_respects_newline_boundary_oscillation() {
        let capped = cap_head_tail_with_marker("01234567\nabcdef", 20, 15, 0, "123456789");

        assert!(capped.truncated);
        assert!(capped.text.len() <= 20, "{}", capped.text.len());
        assert!(capped.text.is_char_boundary(capped.text.len()));
        assert!(!capped.text.starts_with('\n'));
    }

    #[test]
    fn marker_cap_respects_tiny_threshold_and_long_marker() {
        let capped = cap_head_tail_with_marker("abcdef", 5, 0, 0, "[very long recovery marker]");

        assert!(capped.truncated);
        assert!(capped.text.len() <= 5, "{}", capped.text.len());
        assert!(capped.text.is_char_boundary(capped.text.len()));
        assert!(!capped.text.starts_with('\n'));
    }

    #[test]
    fn marker_cap_accounts_for_marker_when_body_is_under_threshold() {
        let capped = cap_head_tail_with_marker("0123456789", 10, 10, 0, "[x]");

        assert!(capped.truncated);
        assert!(capped.text.len() <= 10, "{}", capped.text.len());
        assert!(capped.text.contains("[x]"));
    }

    #[test]
    fn marker_cap_cuts_on_line_boundaries() {
        let input: String = (1..=2_000).map(|index| format!("{index}\n")).collect();
        let capped = cap_head_tail_with_marker(&input, 1_000, 300, 600, "[cut]");
        assert!(capped.text.len() <= 1_000, "{}", capped.text.len());
        let (head, tail) = capped.text.split_once("[cut]\n").expect("marker line");
        assert!(head.ends_with('\n'), "head ends on a whole line: {head:?}");
        let numbers = |text: &str| -> Vec<usize> {
            text.lines()
                .map(|line| line.parse().expect("whole number line"))
                .collect()
        };
        let head = numbers(head);
        let tail = numbers(tail);
        assert_eq!(head[0], 1);
        assert!(head.windows(2).all(|pair| pair[1] == pair[0] + 1));
        assert!(tail.windows(2).all(|pair| pair[1] == pair[0] + 1));
        assert_eq!(tail.last(), Some(&2_000));
    }

    #[test]
    fn marker_cap_keeps_an_oversized_final_line_whole_when_it_fits() {
        let verdict = format!("VERDICT {}", "v".repeat(700));
        let input = format!("{}{verdict}\n", "noise line\n".repeat(200));
        let capped = cap_head_tail_with_marker(&input, 1_000, 300, 600, "[cut]");
        assert!(capped.text.len() <= 1_000, "{}", capped.text.len());
        assert!(
            capped.text.ends_with(&format!("[cut]\n{verdict}\n")),
            "{}",
            capped.text
        );
        assert!(capped.text.starts_with("noise line\n"));
    }

    #[test]
    fn completion_cap_success_is_tail_only_and_small() {
        // A successful task's reminder preview keeps a short tail — no head.
        // Regression: the uniform 4 KiB head+tail cap flooded completion
        // reminders with build noise (~1K tokens per task).
        let input = format!("HEAD-NOISE\n{}\nFINAL SUMMARY LINE", "x".repeat(8_000));
        let capped = cap_completion_output(&input, true);
        assert!(capped.truncated);
        assert!(
            capped.text.len() <= COMPLETION_SUCCESS_PREVIEW_BYTES,
            "{}",
            capped.text.len()
        );
        assert!(capped.text.ends_with("FINAL SUMMARY LINE"));
        assert!(!capped.text.contains("HEAD-NOISE"));
    }

    #[test]
    fn completion_cap_failure_keeps_head_and_larger_tail() {
        // A failed task keeps a small head (command banner / first error) and
        // a meaningful tail (tracebacks land at the end).
        let input = format!(
            "FIRST-ERROR-CONTEXT\n{}\nTraceback: ModuleNotFoundError",
            "y".repeat(8_000)
        );
        let capped = cap_completion_output(&input, false);
        assert!(capped.truncated);
        assert!(
            capped.text.len() <= COMPLETION_FAILURE_PREVIEW_BYTES,
            "{}",
            capped.text.len()
        );
        assert!(capped.text.starts_with("FIRST-ERROR-CONTEXT"));
        assert!(capped.text.ends_with("Traceback: ModuleNotFoundError"));
        // Failure budget is larger than success budget but far below the old 4 KiB.
        const {
            assert!(COMPLETION_FAILURE_PREVIEW_BYTES > COMPLETION_SUCCESS_PREVIEW_BYTES);
            assert!(COMPLETION_FAILURE_PREVIEW_BYTES < 4 * 1024);
        }
    }

    /// One long ordinary line (no test verdict) must not make the whole line
    /// mandatory in a completion preview: the preview keeps a marked fragment
    /// within its budget, and the marker points at the full output.
    #[test]
    fn completion_cap_bounds_a_single_long_ordinary_line() {
        let marker = "[truncated output; full output: read /tmp/task/stdout]";
        for (exit_ok, budget) in [
            (true, COMPLETION_SUCCESS_PREVIEW_BYTES),
            (false, COMPLETION_FAILURE_PREVIEW_BYTES),
        ] {
            for input in [
                "z".repeat(48 * 1024),
                format!("first\n{}", "z".repeat(48 * 1024)),
            ] {
                let capped = cap_completion_output_with_marker(&input, marker, exit_ok);
                assert!(capped.truncated);
                assert!(capped.text.contains(marker), "{}", capped.text);
                assert!(
                    capped.text.len() <= budget + marker.len() + 2,
                    "exit_ok={exit_ok}: {} bytes",
                    capped.text.len()
                );
                let unmarked = cap_completion_output(&input, exit_ok);
                assert!(unmarked.truncated);
                assert!(
                    unmarked.text.len() <= budget + 128,
                    "{} bytes",
                    unmarked.text.len()
                );
            }
        }
    }

    #[test]
    fn completion_cap_passes_short_output_through_untouched() {
        let input = "ok: 12 tests passed";
        for exit_ok in [true, false] {
            let capped = cap_completion_output(input, exit_ok);
            assert!(!capped.truncated);
            assert_eq!(capped.text, input);
        }
    }

    #[test]
    fn cargo_verdict_caps_do_not_change_other_command_output() {
        let input = format!("{}last line\n", "ordinary output\n".repeat(4000));
        let marker = "[truncated output; full output unavailable]";
        assert_eq!(
            cap_final_output(&input),
            cap_head_tail(
                &input,
                FINAL_OUTPUT_CAP_BYTES,
                FINAL_OUTPUT_HEAD_BYTES,
                FINAL_OUTPUT_TAIL_BYTES
            )
        );
        assert_eq!(
            cap_final_output_with_marker(&input, marker),
            cap_head_tail_with_marker(
                &input,
                FINAL_OUTPUT_CAP_BYTES,
                FINAL_OUTPUT_HEAD_BYTES,
                FINAL_OUTPUT_TAIL_BYTES,
                marker
            )
        );
        for exit_ok in [true, false] {
            let (threshold, head, tail) = completion_caps(exit_ok);
            assert_eq!(
                cap_completion_output(&input, exit_ok),
                cap_head_tail(&input, threshold, head, tail)
            );
            let marked_budget = if exit_ok {
                threshold + marker.len() + 1
            } else {
                threshold
            };
            assert_eq!(
                cap_completion_output_with_marker(&input, marker, exit_ok),
                cap_head_tail_with_marker(&input, marked_budget, head, tail, marker)
            );
        }
    }

    #[test]
    fn cargo_prologue_keeps_rune_region_warnings_in_final_preview() {
        use crate::compress::{compress_with_registry_exit_code, toml_filter::FilterRegistry};

        // The redacted capture keeps the original warning sizes and order. The
        // compiler warnings need to be folded before the byte cap: each region
        // line is too wide for the cap's context tail on its own.
        let stdout = include_str!("../../fixtures/bash/rune-cargo-prologue/stdout.txt");
        let stderr = include_str!("../../fixtures/bash/rune-cargo-prologue/stderr.txt");
        let input = format!("{stdout}{stderr}");
        let final_lines = [stdout, stderr].map(|stream| {
            stream
                .lines()
                .rfind(|line| !line.trim().is_empty())
                .unwrap()
                .to_string()
        });
        let raw = cap_final_output_preserving(&input, None, &final_lines, true);
        assert!(raw.truncated);
        let compressed = compress_with_registry_exit_code(
            "set -eo pipefail\nRUNE_ALLOW_NO_GPU=1 cargo test -p rune --example shared_row_ids --features rune/test-gpu-noop -- --nocapture",
            &input,
            Some(101),
            &FilterRegistry::default(),
        );
        let preview = cap_final_output_preserving(&compressed.text, None, &final_lines, true);
        for region in ["left", "right"] {
            let prefix = format!(r#"rune: region "{region}" "#);
            let line = stderr
                .lines()
                .find(|line| line.starts_with(&prefix))
                .unwrap();
            assert!(
                !raw.text.lines().any(|visible| visible == line),
                "uncut {region} warning in the raw preview"
            );
            assert!(
                preview.text.lines().any(|visible| visible == line),
                "lost the complete {region} region warning"
            );
        }
    }

    #[test]
    fn cargo_show_output_failure_leads_capped_bash_previews() {
        use crate::compress::{compress_with_registry_exit_code, toml_filter::FilterRegistry};

        let input = include_str!("../../../aft-compress/tests/fixtures/cargo_test_show_output.txt")
            .replace("{SUCCESS_OUTPUT}", &"family inventory row\n".repeat(1200))
            .replace(
                "{EVENTS}",
                &"LogEvent { outcome: interrupted }, ".repeat(60),
            );
        let compressed = compress_with_registry_exit_code(
            "cargo test --no-fail-fast -- --show-output",
            &input,
            Some(101),
            &FilterRegistry::default(),
        );

        for preview in [
            cap_final_output_preserving(&compressed.text, None, &[], true),
            cap_completion_output(&compressed.text, false),
        ] {
            assert!(preview.truncated);
            assert!(preview.text.starts_with("---- store_actor::"));
            assert!(preview.text.contains("startup_shapes.rs:83:9:"));
            assert!(preview
                .text
                .contains("expected one warm-pass summary, got ["));
            assert!(preview.text.contains("\nfailures:\n    store_actor::"));
            let first_verdict = preview
                .text
                .lines()
                .find(|line| line.starts_with("test result:"));
            assert!(first_verdict
                .unwrap()
                .starts_with("test result: FAILED. 1448 passed; 1 failed;"));
            assert!(preview
                .text
                .ends_with("lib/bin executed=1814 ignored=13 excluded=0 binaries=3"));
        }
    }

    #[test]
    fn cargo_grouped_panic_reason_survives_notice_cap_with_long_failure_list() {
        use crate::compress::{compress_with_registry_exit_code, toml_filter::FilterRegistry};

        let capture =
            include_str!("../../../aft-compress/tests/fixtures/cargo_test_ckdesk_dacl.txt");
        let other_names: String = (0..34)
            .map(|index| {
                format!(
                    "    ungrouped::{}case_{index}\n",
                    "long_module_name::".repeat(7)
                )
            })
            .collect();
        let input = capture.replace("\ntest result:", &format!("\n{other_names}test result:"));
        let compressed = compress_with_registry_exit_code(
            "cargo test --quiet",
            &input,
            Some(101),
            &FilterRegistry::default(),
        );
        let marker = "[full output: read task/stdout]";
        let preview = cap_completion_output_with_marker(&compressed.text, marker, false);
        assert!(preview.truncated);
        assert_eq!(preview.text.matches(" stdout ----").count(), 1);
        assert!(preview
            .text
            .contains("DACL grants access to another user or group"));
        assert!(preview.text.contains("Same cause in 11 more tests: "));
        assert!(preview
            .text
            .contains("and 9 more. The task's raw output lists all of them."));
        assert!(preview
            .text
            .contains("shared_budget_race_hover_hold_and_repeat_do_not_approve_an_extra_write"));
        assert!(preview.text.lines().any(|line| line == marker));
        assert!(preview.text.len() - marker.len() - 1 <= COMPLETION_FAILURE_PREVIEW_BYTES);
        assert!(!preview.text.contains("...<truncated "));
        assert!(preview
            .text
            .contains("test result: FAILED. 2 passed; 46 failed; 2 ignored;"));
        assert!(preview.text.ends_with(
            "error: test failed, to rerun pass `-p alfonso-desktop --bin alfonso-desktop`"
        ));
    }

    #[test]
    fn long_leading_cargo_failure_list_keeps_final_verdict_and_totals() {
        // The Cargo compressor moves the failure list and its own verdict
        // ahead of the successful binaries, aggregate total and wrapper verdict.
        let first =
            "    suite::first_binary::long_module_name::nested_module::first_reported_failure";
        let total = "cargo test total: 1 passed, 350 failed, 0 ignored across 2 binaries";
        let wrapper = "gate verdict: FAILED";
        let mut input = format!("failures:\n{first}\n");
        for index in 1..350 {
            input.push_str(&format!(
                "    suite::first_binary::{}case_{index}\n",
                "long_module_name::".repeat(12)
            ));
        }
        input.push_str(&format!(
            "test result: FAILED. 0 passed; 350 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n\
             test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n\
             {total}\n{wrapper}\n"
        ));

        let final_preview = cap_final_output_preserving(&input, None, &[], true);
        assert!(final_preview.text.len() <= FINAL_OUTPUT_BODY_CAP_BYTES);
        let completion_preview = cap_completion_output(&input, false);
        assert!(completion_preview.text.len() <= COMPLETION_FAILURE_PREVIEW_BYTES);
        for preview in [final_preview, completion_preview] {
            assert!(preview.truncated);
            assert!(!preview.text.contains("...<truncated "));
            assert!(preview.text.ends_with(&format!("{total}\n{wrapper}")));
            assert_eq!(preview.text.lines().next(), Some(first));
        }
    }

    #[test]
    fn cargo_verdict_selects_whole_names_and_locations_within_failure_cap() {
        let mut input = String::new();
        for index in 0..300 {
            input.push_str(&format!("test long_module_name::case_{index} ... FAILED\nthread 'case_{index}' panicked at src/lib.rs:{index}:1:\n{}", "backtrace\n".repeat(20)));
        }
        input.push_str("test result: FAILED. 0 passed; 300 failed\nwrapper verdict\n");
        let capped = cap_completion_output(&input, false);
        assert!(capped.truncated);
        assert!(capped.text.len() <= COMPLETION_FAILURE_PREVIEW_BYTES);
        assert!(!capped.text.contains("...<truncated "));
        assert!(capped
            .text
            .contains("test long_module_name::case_0 ... FAILED"));
        assert!(capped.text.matches(" ... FAILED").count() < 300);
        assert!(capped
            .text
            .contains("test result: FAILED. 0 passed; 300 failed"));
        assert!(capped.text.ends_with("wrapper verdict"));
        assert!(capped.text.matches("panicked at").count() >= 2);
    }

    #[test]
    fn failed_previews_keep_panic_message_with_location() {
        let panic = "thread 'example' panicked at src/lib.rs:560:5:\nmove 1: row moved 80 points, expected 60";
        let noise = "ordinary progress\n".repeat(2_000);
        let input = format!(
            "{noise}test example ... FAILED\n{panic}\n{noise}\
             test result: FAILED. 0 passed; 1 failed\nwrapper verdict\n"
        );

        for (preview, budget) in [
            (
                cap_completion_output(&input, false),
                COMPLETION_FAILURE_PREVIEW_BYTES,
            ),
            (
                cap_final_output_preserving(&input, None, &[], true),
                FINAL_OUTPUT_BODY_CAP_BYTES,
            ),
        ] {
            assert!(preview.truncated);
            assert!(preview.text.contains(panic), "{}", preview.text);
            assert!(preview.text.len() <= budget);
        }
    }

    #[test]
    fn failed_test_preview_does_not_spend_its_body_budget_on_recovery_paths() {
        let short_hint = "[full output: read task/stdout]";
        let deep_path = "long-directory/".repeat(200);
        let long_hint =
            format!("[full output: read \"{deep_path}stdout\" and read \"{deep_path}stderr\"]");
        let summary = "     Summary [ 20.000s] 101 tests run: 1 passed, 100 failed, 0 skipped";
        let mut input = (0..100)
            .map(|case| format!("test long_module_name::case_{case} ... FAILED\n"))
            .collect::<String>();
        input.push_str(&format!("{summary}\nerror: test run failed\n"));
        let short = cap_completion_output_with_marker(&input, short_hint, false);
        let long = cap_completion_output_with_marker(&input, &long_hint, false);
        assert!(long.truncated);
        assert!(long.text.lines().any(|line| line == long_hint));
        assert!(long.text.len() - long_hint.len() - 1 <= COMPLETION_FAILURE_PREVIEW_BYTES);
        assert_eq!(long.text.replace(&long_hint, short_hint), short.text);
        assert!(long
            .text
            .ends_with(&format!("{summary}\nerror: test run failed")));
    }

    #[test]
    fn failed_test_preview_keeps_an_oversized_closing_line_as_a_fragment() {
        let summary = "     Summary [ 20.000s] 101 tests run: 1 passed, 100 failed, 0 skipped";
        let wrapper = format!("wrapper verdict: {} failed", "🦀".repeat(800));
        let failures = (0..100)
            .map(|case| format!("        FAIL [   0.001s] fixture::tests case_{case}\n"))
            .collect::<String>();
        for (input, closing) in [
            (
                format!("{failures}{summary}\nerror: test run failed\n{wrapper}\n"),
                &[][..],
            ),
            (
                format!("{wrapper}\n{failures}{summary}\nerror: test run failed\n"),
                std::slice::from_ref(&wrapper),
            ),
        ] {
            let capped = cap_completion_output_preserving(&input, None, false, closing);
            assert!(capped.truncated);
            assert!(capped.text.len() <= COMPLETION_FAILURE_PREVIEW_BYTES);
            assert!(
                capped.text.lines().any(|line| {
                    line.starts_with("wrapper verdict: ")
                        && line.contains("...<truncated ")
                        && line.ends_with(" failed")
                }),
                "{}",
                capped.text
            );
            for line in [
                summary,
                "error: test run failed",
                "        FAIL [   0.001s] fixture::tests case_0",
            ] {
                assert!(
                    capped.text.lines().any(|shown| shown == line),
                    "{}",
                    capped.text
                );
            }
        }
    }

    #[test]
    fn failed_test_preview_keeps_a_closing_fragment_from_the_terminal_cache() {
        let stdout = format!(
            "stdout verdict: {} stdout-end",
            "🦀".repeat(FINAL_OUTPUT_CAP_BYTES)
        );
        let summary = "     Summary [ 20.000s] 101 tests run: 1 passed, 100 failed, 0 skipped";
        let failures = (0..100)
            .map(|case| format!("        FAIL [   0.001s] fixture::tests case_{case}\n"))
            .collect::<String>();
        let input = format!("{stdout}\n{failures}{summary}\nerror: test run failed\n");
        let closing = std::slice::from_ref(&stdout);
        let cached = cap_final_output_preserving(&input, None, closing, true);
        let fragment = cached
            .text
            .lines()
            .find(|line| line.starts_with("stdout verdict: "))
            .unwrap();
        assert!(fragment.contains("...<truncated ") && fragment.ends_with(" stdout-end"));
        let capped = cap_completion_output_preserving(&cached.text, None, false, closing);
        assert!(capped.text.len() <= COMPLETION_FAILURE_PREVIEW_BYTES);
        assert!(capped.text.lines().any(|line| line == fragment));
        assert!(capped.text.lines().any(|line| line == summary));
    }

    #[test]
    fn successful_test_preview_keeps_both_closing_lines_before_aggregate_rows() {
        let stdout = format!("stdout verdict: {} stdout-end", "🦀".repeat(800));
        let stderr = format!("stderr verdict: {} stderr-end", "é".repeat(1600));
        let summaries = (0..12)
            .map(|count| {
                format!("     Summary [   0.001s] {count} tests run: {count} passed, 0 skipped\n")
            })
            .collect::<String>();
        let input = format!("{stdout}\n{summaries}{stderr}\n");
        let capped = cap_completion_output_preserving(&input, None, true, &[stdout, stderr]);
        assert!(capped.truncated);
        assert!(capped.text.len() <= COMPLETION_SUCCESS_PREVIEW_BYTES);
        for (start, end) in [
            ("stdout verdict: ", " stdout-end"),
            ("stderr verdict: ", " stderr-end"),
        ] {
            assert!(
                capped.text.lines().any(|line| {
                    line.starts_with(start)
                        && line.contains("...<truncated ")
                        && line.ends_with(end)
                }),
                "{}",
                capped.text
            );
        }
        assert!(
            capped
                .text
                .lines()
                .any(|line| line == summaries.lines().last().unwrap()),
            "{}",
            capped.text
        );
    }
}
