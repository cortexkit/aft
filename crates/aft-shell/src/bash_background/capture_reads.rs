//! Bounded reads of a task's output capture for the tool display's detail and
//! for completion-notice previews.
//!
//! Both used to read every stream whole (up to the 100 MiB disk cap) so that
//! masking ran over contiguous text. The readers here keep masking exactly as
//! strong while holding only part of the capture in memory. They rely on how
//! the masker matches (see the notes above `json_secret_field_spans` in
//! `log_redact.rs`): a match of every format pattern, and of every exact value
//! without a newline, lies within one line. Only a JSON secret field, a
//! private-key block and an exact value that contains a newline can cross a
//! newline, so each reader cuts at newlines and checks those three at its cuts.

use std::borrow::Cow;

use aft_base::text_boundary::{ceil_char_boundary, floor_char_boundary};

use crate::bash_background::buffer::{BgBuffer, StreamKind, DISK_LIMIT_BYTES};
use crate::bash_background::persistence::{BgMode, ValidatedArtifact};
use crate::log_redact::SecretValues;

/// Bytes read past the display detail's limit to finish the line that crosses it.
const LINE_FINISH_BYTES: u64 = 1024 * 1024;
const DISPLAY_END_BYTES: usize = 64 * 1024;

#[cfg(any(test, feature = "test-support"))]
pub const DISPLAY_LINE_FINISH_BYTES: u64 = LINE_FINISH_BYTES;

/// Bytes read per step while scanning a capture for credentials.
const SCAN_CHUNK_BYTES: u64 = 1024 * 1024;

/// A line longer than this is not split into windows: the caller falls back to
/// reading the whole capture, as it did before these readers existed.
const MAX_WINDOW_LINE_BYTES: usize = 8 * 1024 * 1024;

#[cfg(test)]
thread_local! {
    static SCAN_CHUNK_FOR_TEST: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

fn scan_chunk_bytes() -> u64 {
    #[cfg(test)]
    if let Some(bytes) = SCAN_CHUNK_FOR_TEST.with(std::cell::Cell::get) {
        return bytes;
    }
    SCAN_CHUNK_BYTES
}

/// Scan in `bytes`-sized steps on this thread, to put chunk edges inside test
/// output.
#[cfg(test)]
pub(crate) fn set_scan_chunk_for_test(bytes: Option<u64>) {
    SCAN_CHUNK_FOR_TEST.with(|cell| cell.set(bytes));
}

#[derive(Default)]
pub(crate) struct DisplayStream {
    pub start: String,
    pub end: Option<String>,
    pub start_unavailable: bool,
    pub omitted_bytes: u64,
    pub omitted_lines: u64,
    end_capture_bytes: u64,
}

pub(crate) struct MaskedDisplay {
    pub stdout: DisplayStream,
    pub stderr: DisplayStream,
    pub tail: Option<serde_json::Value>,
}

/// Read and mask a task's output for its display detail. The capture is read
/// before the task's secrets are locked for masking, so no file read holds
/// that lock. `None` when no masking is known to be safe for the task (after a
/// restart that lost its secrets) or the capture could not be read.
pub(crate) fn masked_display_streams(
    task: &super::super::BgTask,
    metadata: &crate::bash_background::persistence::PersistedTask,
    buffer: &BgBuffer,
) -> Option<MaskedDisplay> {
    let safe = |masker: Option<&SecretValues>| {
        masker.is_some() || metadata.has_safe_completion_redaction_after_restart()
    };
    let multiline_secrets = {
        let secrets = task.completion_secrets.lock().ok();
        let masker = secrets.as_deref().and_then(Option::as_ref);
        if !safe(masker) {
            return None;
        }
        masker.is_some_and(SecretValues::has_multiline_value)
    };
    let limit = crate::bash_background::frames::bash_detail_byte_limit();
    let stdout = read_display_stream(buffer, StreamKind::Stdout, limit, multiline_secrets)?;
    let stderr = if metadata.mode == BgMode::Pty {
        // The pseudoterminal capture is one stream; both kinds name it.
        DisplayStream::default()
    } else {
        read_display_stream(buffer, StreamKind::Stderr, limit, multiline_secrets)?
    };
    let secrets = task.completion_secrets.lock().ok();
    let masker = secrets.as_deref().and_then(Option::as_ref);
    // The secrets can only have been dropped since the first check; a value
    // with a newline the read did not plan for withholds the output.
    if !safe(masker)
        || (!multiline_secrets && masker.is_some_and(SecretValues::has_multiline_value))
    {
        return None;
    }
    let digest = metadata.completion_ticket_digest.as_deref();
    let mask = |text: &str| {
        let masked = mask_display_text(text, masker);
        crate::log_redact::redact_ticket_digest(&masked, digest)
            .ok()
            .map(Cow::into_owned)
    };
    let stdout = mask_display_stream(stdout, masker, digest)?;
    let stderr = mask_display_stream(stderr, masker, digest)?;
    // A bounded detail prefix is not the end of the output.
    let tail = (stdout.omitted_bytes == 0 && stderr.omitted_bytes == 0)
        .then(|| {
            crate::bash_background::frames::bash_tail(metadata, &stdout.start, &stderr.start, &mask)
        })
        .flatten();
    Some(MaskedDisplay {
        stdout,
        stderr,
        tail,
    })
}

fn mask_display_text<'a>(text: &'a str, masker: Option<&SecretValues>) -> Cow<'a, str> {
    masker.map_or_else(
        || crate::log_redact::aft_redactor(text),
        |masker| masker.redact(text),
    )
}

fn mask_display_stream(
    mut stream: DisplayStream,
    masker: Option<&SecretValues>,
    digest: Option<&str>,
) -> Option<DisplayStream> {
    use crate::log_redact::{
        redact_ticket_digest, ticket_digest_windows, TICKET_REDACTION_BYTES,
        TICKET_REDACTION_WINDOWS,
    };
    if stream.start_unavailable {
        return Some(stream);
    }
    let start = mask_display_text(&stream.start, masker);
    let masked_start = redact_ticket_digest(&start, digest).ok()?.into_owned();
    if let Some(raw_end) = stream.end.take() {
        let end = mask_display_text(&raw_end, masker);
        // Keep one ticket masking budget for both ends of a stream. Splitting
        // the display must not let more ticket candidates through the guard.
        let masked_end = (digest.is_none()
            || (start.len() + end.len() <= TICKET_REDACTION_BYTES
                && ticket_digest_windows(&start) + ticket_digest_windows(&end)
                    <= TICKET_REDACTION_WINDOWS))
            .then(|| redact_ticket_digest(&end, digest).ok())
            .flatten();
        if let Some(end) = masked_end {
            let cut = display_end_start(&end);
            stream.omitted_bytes += cut as u64;
            stream.omitted_lines += count_newlines(end[..cut].as_bytes());
            stream.end = Some(end[cut..].to_owned());
        } else {
            stream.omitted_bytes += stream.end_capture_bytes;
            stream.omitted_lines += count_newlines(raw_end.as_bytes());
        }
    }
    stream.start = masked_start;
    if stream.omitted_bytes == 0 {
        // The two read windows can meet. Don't add an end member when no
        // output was omitted.
        if let Some(end) = stream.end.take() {
            stream.start.push_str(&end);
        }
    }
    Some(stream)
}

fn display_end_start(text: &str) -> usize {
    let mut start = text.len().saturating_sub(DISPLAY_END_BYTES);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    if start > 0 && text.as_bytes()[start - 1] != b'\n' {
        let window = &text[start..];
        if let Some(i) = window.strip_suffix('\n').unwrap_or(window).find('\n') {
            start += i + 1;
        }
    }
    start
}

/// A stream that fits in `limit` plus [`LINE_FINISH_BYTES`] is read whole.
/// Longer captures keep whole-line windows for masking. If a middle window
/// cannot prove the suffix starts outside a secret, only the prefix is used.
fn read_display_stream(
    buffer: &BgBuffer,
    stream: StreamKind,
    limit: u64,
    multiline_secrets: bool,
) -> Option<DisplayStream> {
    let (mut capture, len, removed_prefix) = buffer.sample_for_display(stream).ok()?;
    // A terminal status reader can cap the file while the display is queued.
    // Without the discarded head we cannot tell whether the retained text
    // starts inside a secret. Keep one handle for every window so a cap that
    // lands during rendering cannot mix the old offsets with the new file.
    if removed_prefix != 0 || len > DISK_LIMIT_BYTES {
        return None;
    }
    let wanted = limit.saturating_add(LINE_FINISH_BYTES);
    let mut read = |start, count| {
        let bytes = capture.read_range(start, count).ok()?;
        (bytes.len() as u64 == count).then_some(bytes)
    };
    if len <= wanted {
        return Some(DisplayStream {
            start: String::from_utf8_lossy(&read(0, len)?).into_owned(),
            ..DisplayStream::default()
        });
    }
    let withhold = |read: &mut _| {
        Some(DisplayStream {
            start_unavailable: true,
            omitted_bytes: len,
            omitted_lines: scan_display_middle(0, len, false, read)?.0,
            ..DisplayStream::default()
        })
    };
    if multiline_secrets {
        return withhold(&mut read);
    }
    let bytes = read(0, wanted)?;
    let limit = limit as usize;
    let cut = match bytes[limit.min(bytes.len())..]
        .iter()
        .position(|byte| *byte == b'\n')
    {
        Some(offset) => limit + offset + 1,
        None => bytes[..limit.min(bytes.len())]
            .iter()
            .rposition(|byte| *byte == b'\n')
            .map_or(0, |offset| offset + 1),
    };
    let start = String::from_utf8_lossy(&bytes[..cut]).into_owned();
    if json_secret_crosses_boundary(&start) {
        return withhold(&mut read);
    }
    let cut = cut as u64;
    let end_window = len
        .saturating_sub(DISPLAY_END_BYTES as u64 + LINE_FINISH_BYTES)
        .max(cut);
    let end_bytes = read(end_window, len - end_window)?;
    let end_line = display_end_window_start(&end_bytes, end_window == cut);
    let end_start = end_line.map_or(len, |line| end_window + line as u64);
    let check_safety = end_line.is_some() && !crate::log_redact::has_private_key_marker(&start);
    let (mut omitted_lines, safe_end) =
        scan_display_middle(cut, end_start, check_safety, &mut read)?;
    let end = if safe_end {
        end_line.map(|i| String::from_utf8_lossy(&end_bytes[i..]).into_owned())
    } else {
        None
    };
    let mut omitted_bytes = end_start - cut;
    if end.is_none() {
        omitted_bytes = len - cut;
        if let Some(line) = end_line {
            omitted_lines += count_newlines(&end_bytes[line..]);
        }
    }
    Some(DisplayStream {
        start,
        end,
        omitted_bytes,
        omitted_lines,
        end_capture_bytes: len - end_start,
        ..DisplayStream::default()
    })
}

fn display_end_window_start(bytes: &[u8], starts_on_line: bool) -> Option<usize> {
    let wanted = bytes.len().saturating_sub(DISPLAY_END_BYTES);
    if wanted == 0 && starts_on_line {
        return Some(0);
    }
    // Normally the last 64 KiB has a line start. If it doesn't, look back
    // within the seek window so the masker can see the entire last line.
    let through = bytes.len().saturating_sub(1);
    let from = wanted.saturating_sub(1);
    bytes[from..through]
        .iter()
        .position(|&b| b == b'\n')
        .map(|i| from + i + 1)
        .or_else(|| {
            bytes[..from]
                .iter()
                .rposition(|&b| b == b'\n')
                .map(|i| i + 1)
        })
        .or_else(|| starts_on_line.then_some(0))
}

fn count_newlines(bytes: &[u8]) -> u64 {
    bytes.iter().filter(|&&byte| byte == b'\n').count() as u64
}

fn json_secret_crosses_boundary(text: &str) -> bool {
    crate::log_redact::json_secret_value_open_at_end(text, text.len())
        || crate::log_redact::json_secret_label_open_at_end(text)
}

fn scan_display_middle(
    mut start: u64,
    end: u64,
    mut safe: bool,
    read: &mut impl FnMut(u64, u64) -> Option<Vec<u8>>,
) -> Option<(u64, bool)> {
    let mut lines = 0;
    let mut pending = Vec::new();
    while start < end {
        let bytes = read(start, scan_chunk_bytes().min(end - start))?;
        start += bytes.len() as u64;
        lines += count_newlines(&bytes);
        if !safe {
            continue;
        }
        pending.extend_from_slice(&bytes);
        if let Some(last) = pending.iter().rposition(|&b| b == b'\n') {
            let text = String::from_utf8_lossy(&pending[..=last]);
            // These are the format patterns that can begin in the middle
            // and continue into the end window. An ambiguous boundary makes
            // the end ineligible; none of the middle is rendered or masked.
            safe = !crate::log_redact::has_private_key_marker(&text)
                && !json_secret_crosses_boundary(&text);
            pending.drain(..=last);
        }
        if !safe || pending.len() > MAX_WINDOW_LINE_BYTES {
            safe = false;
            pending.clear();
        }
    }
    Some((lines, safe && pending.is_empty()))
}

/// A task's pipe capture as the completion preview masks it: stdout, a newline
/// when both streams have output, then stderr, as `combine_streams` joins them.
pub(super) struct Combined {
    stdout_file: ValidatedArtifact,
    stderr_file: ValidatedArtifact,
    stdout: u64,
    stderr: u64,
    pub(super) removed: [u64; 2],
}

impl Combined {
    /// Validate and pin the capture files once for all scan windows.
    pub(super) fn open(buffer: &BgBuffer) -> Option<Self> {
        let (stdout_file, stdout, stdout_removed) =
            buffer.sample_for_display(StreamKind::Stdout).ok()?;
        let (stderr_file, stderr, stderr_removed) =
            buffer.sample_for_display(StreamKind::Stderr).ok()?;
        Some(Self {
            stdout_file,
            stderr_file,
            stdout,
            stderr,
            removed: [stdout_removed, stderr_removed],
        })
    }

    fn within_disk_cap(&self) -> bool {
        self.stdout <= DISK_LIMIT_BYTES && self.stderr <= DISK_LIMIT_BYTES
    }

    fn separator(&self) -> u64 {
        u64::from(self.stdout > 0 && self.stderr > 0)
    }

    fn len(&self) -> u64 {
        self.stdout + self.separator() + self.stderr
    }

    fn read(&mut self, start: u64, len: u64) -> Option<Vec<u8>> {
        let end = start.saturating_add(len).min(self.len());
        let mut bytes = if start < self.stdout {
            let to = end.min(self.stdout);
            self.stdout_file.read_range(start, to - start).ok()?
        } else {
            Vec::new()
        };
        if self.separator() == 1 && start <= self.stdout && self.stdout < end {
            bytes.push(b'\n');
        }
        let stderr_start = self.stdout + self.separator();
        if end > stderr_start {
            let from = start.max(stderr_start);
            bytes.extend(
                self.stderr_file
                    .read_range(from - stderr_start, end - from)
                    .ok()?,
            );
        }
        // A capture that shrank since it was measured cannot be scanned in
        // step with its offsets.
        (bytes.len() as u64 == end.saturating_sub(start)).then_some(bytes)
    }
}

/// Decode whole lines as the terminal cache does. Display normalization
/// keeps no state across a newline, and plain file text skips it entirely.
fn window_text(bytes: &[u8], plain_blob: bool) -> String {
    let mut text = String::from_utf8_lossy(bytes).into_owned();
    if !plain_blob {
        super::super::normalize_piped_display_output(&mut text);
    }
    text
}

/// Whether masking a window of whole lines changes it, or a credential that
/// crosses a newline may cross the window's edge.
fn window_needs_mask(text: &str, secrets: &SecretValues, ticket: Option<&str>) -> bool {
    matches!(secrets.redact_output(text), Cow::Owned(_))
        || !matches!(
            crate::log_redact::redact_ticket_digest(text, ticket),
            Ok(Cow::Borrowed(_))
        )
        || crate::log_redact::has_private_key_marker(text)
        || crate::log_redact::json_secret_value_open_at_end(text, text.len())
        || crate::log_redact::json_secret_label_open_at_end(text)
}

/// Whether masking the whole displayed capture with `secrets` could change it,
/// read one window of whole lines at a time. A window ends after a newline, so
/// a match that cannot contain a newline lies inside one window. A match that
/// can (a JSON secret field, a private-key block) is caught whenever it touches
/// a window's end, and a secret value containing a newline answers yes without
/// reading. A line over [`MAX_WINDOW_LINE_BYTES`] also answers yes, so the
/// caller masks the whole capture as before.
///
/// `None` when the capture is unreadable or over the disk cap.
pub(crate) fn capture_needs_full_mask(
    buffer: &BgBuffer,
    secrets: &SecretValues,
    plain_blob: bool,
    ticket: Option<&str>,
) -> Option<bool> {
    let mut capture = Combined::open(buffer)?;
    sampled_capture_needs_full_mask(&mut capture, secrets, plain_blob, ticket)
}

pub(super) fn sampled_capture_needs_full_mask(
    capture: &mut Combined,
    secrets: &SecretValues,
    plain_blob: bool,
    ticket: Option<&str>,
) -> Option<bool> {
    if !capture.within_disk_cap() {
        return None;
    }
    if secrets.has_multiline_value() {
        return Some(true);
    }
    let mut offset = 0;
    let mut pending: Vec<u8> = Vec::new();
    while offset < capture.len() {
        let block = capture.read(offset, scan_chunk_bytes())?;
        offset += block.len() as u64;
        if pending.is_empty() {
            pending = block;
        } else {
            pending.extend_from_slice(&block);
        }
        let end = if offset >= capture.len() {
            pending.len()
        } else {
            match pending.iter().rposition(|byte| *byte == b'\n') {
                Some(newline) => newline + 1,
                None if pending.len() > MAX_WINDOW_LINE_BYTES => return Some(true),
                None => continue,
            }
        };
        let bytes = &pending[..end];
        if window_needs_mask(&String::from_utf8_lossy(bytes), secrets, ticket)
            || (!plain_blob
                && bytes.contains(&b'\r')
                && window_needs_mask(&window_text(bytes, false), secrets, ticket))
        {
            return Some(true);
        }
        pending.drain(..end);
    }
    Some(false)
}

/// A terminal reply can re-render bounded input. Scan even past the disk cap
/// without making an oversized line a reason to allocate the entire capture.
pub(in super::super) fn terminal_capture_needs_mask(
    buffer: &BgBuffer,
    secrets: &SecretValues,
    plain_blob: bool,
    ticket: Option<&str>,
) -> Option<bool> {
    use super::WATCH_PREVIEW_LINE_CAP_BYTES as HALO;
    if secrets.has_multiline_value() || secrets.longest_value_len() > HALO {
        return Some(true);
    }
    let needs_mask = |text: &str| {
        use super::super::agent_output::mask_text_bounded_ticket;
        !matches!(
            mask_text_bounded_ticket(text, secrets, ticket),
            Ok(Cow::Borrowed(_))
        ) || crate::log_redact::has_private_key_marker(text)
            || json_secret_crosses_boundary(text)
    };
    // Keep streams apart: the output budget can cut either stream, and the
    // synthesized separator is not part of either credential context.
    for stream in [StreamKind::Stdout, StreamKind::Stderr] {
        let (mut file, len, removed) = buffer.sample_for_display(stream).ok()?;
        if removed > 0 {
            // The first retained line might only contain the end of a secret.
            // The bounded renderer omits that prefix before giving it to the compressor.
            return Some(true);
        }
        let step = scan_chunk_bytes().max(2 * HALO as u64);
        let mut start = 0;
        while start < len {
            let end = (start + step).min(len);
            let bytes = file.read_range(start, end - start).ok()?;
            if bytes.len() as u64 != end - start {
                return None;
            }
            let text = String::from_utf8_lossy(&bytes);
            if needs_mask(&text)
                || (!plain_blob
                    && bytes.contains(&b'\r')
                    && needs_mask(&window_text(&bytes, false)))
            {
                return Some(true);
            }
            if end == len {
                break;
            }
            start = end - HALO as u64;
        }
    }
    Some(false)
}

pub(in super::super) fn prior_format_markers(
    file: &mut ValidatedArtifact,
    len: u64,
) -> Option<(bool, bool)> {
    let mut quotes = false;
    let mut key = false;
    let mut start = 0;
    let overlap = crate::log_redact::shells_format_scan_overlap() as u64;
    while start < len {
        let end = (start + SCAN_CHUNK_BYTES).min(len);
        let bytes = file.read_range(start, end - start).ok()?;
        if bytes.len() as u64 != end - start {
            return None;
        }
        if (!quotes && bytes.contains(&b'"')) || (!key && bytes.contains(&b'-')) {
            let text = String::from_utf8_lossy(&bytes);
            quotes |= json_secret_crosses_boundary(&text);
            key |= crate::log_redact::has_private_key_marker(&text);
        }
        if end == len || (quotes && key) {
            break;
        }
        start = end - overlap;
    }
    Some((quotes, key))
}

/// The start and end of the capture in the same display form as the cache.
pub(crate) enum RawEdges {
    /// The whole capture, which was short enough to keep.
    Whole(String),
    /// At least `width` bytes from each end, each a whole run of lines with
    /// more of the capture beyond it.
    Ends { head: String, tail: String },
}

/// Read only the first and last `width`-plus bytes of the displayed capture.
/// `None` when a line over [`MAX_WINDOW_LINE_BYTES`] is in the way or the
/// capture is unreadable; the caller then reads it whole.
pub(crate) fn read_raw_edges(
    buffer: &BgBuffer,
    width: usize,
    plain_blob: bool,
) -> Option<RawEdges> {
    // A char is at most four bytes, so a slice cut at `width` on a char
    // boundary from text this long always leaves text beyond the cut.
    let enough = width + 4;
    let mut capture = Combined::open(buffer)?;
    if !capture.within_disk_cap() {
        return None;
    }
    let chunk = scan_chunk_bytes();
    let mut head = String::new();
    let mut offset = 0;
    let mut pending: Vec<u8> = Vec::new();
    while head.len() <= enough {
        if offset >= capture.len() {
            head.push_str(&window_text(&pending, plain_blob));
            return Some(RawEdges::Whole(head));
        }
        let block = capture.read(offset, chunk)?;
        offset += block.len() as u64;
        pending.extend_from_slice(&block);
        if offset < capture.len() {
            let Some(newline) = pending.iter().rposition(|byte| *byte == b'\n') else {
                if pending.len() > MAX_WINDOW_LINE_BYTES {
                    return None;
                }
                continue;
            };
            head.push_str(&window_text(&pending[..=newline], plain_blob));
            pending.drain(..=newline);
        }
    }
    let (mut tail, complete) =
        read_display_tail(capture.len(), enough, plain_blob, |start, len| {
            capture.read(start, len)
        })?;
    if complete {
        return Some(RawEdges::Whole(tail));
    }
    let head_end = ceil_char_boundary(&head, width);
    head.truncate(head_end);
    let tail_start = floor_char_boundary(&tail, tail.len().saturating_sub(width));
    tail.drain(..tail_start);
    Some(RawEdges::Ends { head, tail })
}

/// Read a normalized stream ending along with enough preceding bytes to mask
/// a ticket that crosses the start of the displayed range.
pub(super) fn read_notice_stream_end(
    buffer: &BgBuffer,
    stream: StreamKind,
    width: usize,
) -> Option<String> {
    let len = buffer.stream_len_checked(stream).ok()?;
    if len > DISK_LIMIT_BYTES {
        return None;
    }
    let (mut tail, _) = read_display_tail(len, width, false, |start, len| {
        let bytes = buffer.read_stream_bytes(stream, start, len).ok()?;
        (bytes.len() as u64 == len).then_some(bytes)
    })?;
    let start = floor_char_boundary(&tail, tail.len().saturating_sub(width));
    tail.drain(..start);
    Some(tail)
}

/// Read backwards to a newline before decoding so any normalization has the
/// same effect as it does in the whole capture.
fn read_display_tail(
    mut cursor: u64,
    width: usize,
    plain_blob: bool,
    mut read: impl FnMut(u64, u64) -> Option<Vec<u8>>,
) -> Option<(String, bool)> {
    let chunk = scan_chunk_bytes();
    let mut tail = String::new();
    let mut pending: Vec<u8> = Vec::new();
    while tail.len() <= width {
        let start = cursor.saturating_sub(chunk);
        let mut block = read(start, cursor - start)?;
        block.extend_from_slice(&pending);
        pending = block;
        cursor = start;
        let line_start = if cursor == 0 {
            0
        } else {
            match pending.iter().position(|byte| *byte == b'\n') {
                Some(newline) => newline + 1,
                None if pending.len() > MAX_WINDOW_LINE_BYTES => return None,
                None => continue,
            }
        };
        let lines = pending.split_off(line_start);
        tail.insert_str(0, &window_text(&lines, plain_blob));
        if cursor == 0 {
            return Some((tail, true));
        }
    }
    Some((tail, false))
}

#[cfg(test)]
#[path = "capture_reads_tests.rs"]
pub(crate) mod tests;
