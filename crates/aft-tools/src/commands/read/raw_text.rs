//! The selected lines of a text read as they are in the file, for callers that
//! consume the result as data (Pi's code-mode scripts) rather than show it to a
//! model. The text has no line numbers or display clipping. Untagged text uses
//! the read's byte budget; tagged text includes a contiguous, size-bounded
//! prefix of rows published for the tag. Both reuse the read's notices.

use serde_json::Value;

use crate::hashline::{
    scan::{Snapshot, TerminatorKind},
    snapshot::TaggedRendering,
};

use super::{
    read_window, scan_budget_note, Path, RawRequest, Response, MAX_BYTES, MAX_FILE_READ_BYTES,
};

pub(crate) const HASHLINE_MODE: &str = "hashline";

const CHUNK_BYTES: usize = 16 * 1024;
// Count the JSON-escaped bytes so the structured text leaves room for the rest
// of the tool response under the transport limit.
pub(super) const MAX_HASHLINE_JSON_BYTES: usize = 1024 * 1024;

/// Add `raw_text` to a successful text read when the request asked for it.
/// Directory listings, binary files, media and failed reads are left as they
/// are, and so is any read whose file cannot be read again.
pub(super) fn attach(req: &RawRequest, path: &Path, response: &mut Response) {
    attach_with(req, response, |start, last_requested| {
        let mut reader = crate::bounded_io::reader(path, None)?;
        select_lines(
            |buffer| reader.chunk(buffer, CHUNK_BYTES),
            start,
            last_requested,
        )
    });
}

/// [`attach`] for a read that passed its file through `lines`, such as the
/// read of a task's output file.
pub(super) fn attach_lines(req: &RawRequest, lines: LineSelector, response: &mut Response) {
    attach_with(req, response, |_, _| Ok(lines.finish()));
}

/// [`attach`] for the whole text of a file.
#[cfg(test)]
pub(super) fn attach_bytes(req: &RawRequest, bytes: &[u8], response: &mut Response) {
    let mut lines = LineSelector::for_request(req).expect("the request asks for raw text");
    for chunk in bytes.chunks(CHUNK_BYTES) {
        lines.push(chunk).unwrap();
    }
    attach_lines(req, lines, response);
}

pub(super) fn wants_hashline_text(req: &RawRequest) -> bool {
    req.params.get("raw_text").and_then(Value::as_str) == Some(HASHLINE_MODE)
}

/// Return the selected rows with original line endings and the read's existing
/// continuation notice. The tagged renderer has already applied this text's
/// JSON budget before publishing the rows, so this does not select them again.
pub(super) fn from_hashline_capture(
    req: &RawRequest,
    snapshot: &Snapshot,
    rendering: &TaggedRendering,
) -> String {
    let mut bytes = Vec::new();
    for &line in &rendering.rendered_lines {
        let record = &snapshot.records[&line];
        let ending: &[u8] = match record.terminator() {
            TerminatorKind::Lf => b"\n",
            TerminatorKind::CrLf => b"\r\n",
            TerminatorKind::None => b"",
        };
        bytes.extend_from_slice(record.content());
        bytes.extend_from_slice(ending);
    }
    let mut text = String::from_utf8(bytes).expect("tagged read contains valid UTF-8");
    if rendering.raw_text_truncated {
        append_size_cut_note(&mut text, MAX_HASHLINE_JSON_BYTES);
    } else if rendering.elided_range.is_some() {
        // The tagged renderer places its elision notice on the final line.
        let notice = rendering.text.split_inclusive('\n').next_back().unwrap();
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(notice);
    } else if !has_explicit_range(req) {
        if let Some((&first, &last)) = rendering
            .rendered_lines
            .first()
            .zip(rendering.rendered_lines.last())
        {
            if last < snapshot.total_lines {
                append_continuation(&mut text, first, last, snapshot.total_lines);
            }
        }
    }
    text
}

fn wants_raw_text(req: &RawRequest) -> bool {
    req.params.get("raw_text").and_then(Value::as_bool) == Some(true)
        && req.params.get("_hashline_bash_read_kind").is_none()
}

fn attach_with(
    req: &RawRequest,
    response: &mut Response,
    select: impl FnOnce(usize, usize) -> std::io::Result<Selection>,
) {
    if !wants_raw_text(req) || !response.success {
        return;
    }
    let data = &response.data;
    if data.get("content").and_then(Value::as_str).is_none()
        || data.get("binary").and_then(Value::as_bool) == Some(true)
        || data.get("attachments").is_some()
        || data.get("entries").is_some()
        // The read already spent its whole input ceiling; scanning again would too.
        || data
            .get("scan_bytes_examined")
            .and_then(Value::as_u64)
            .is_some_and(|scanned| scanned >= MAX_FILE_READ_BYTES)
    {
        return;
    }
    let known_total = data
        .get("total_lines")
        .and_then(Value::as_u64)
        .map(|total| total as usize);
    if let Some(text) = selected_text(req, known_total, select) {
        if let Some(object) = response.data.as_object_mut() {
            object.insert("raw_text".to_string(), Value::String(text));
        }
    }
}

fn selected_text(
    req: &RawRequest,
    known_total: Option<usize>,
    select: impl FnOnce(usize, usize) -> std::io::Result<Selection>,
) -> Option<String> {
    let (start, last_requested) = requested_lines(req)?;
    let selection = select(start, last_requested).ok()?;
    Some(render(
        &selection,
        start,
        last_requested,
        known_total,
        has_explicit_range(req),
    ))
}

/// The first and the last line that the request asks for.
fn requested_lines(req: &RawRequest) -> Option<(usize, usize)> {
    let window = read_window(req).ok()?;
    let start = window.start as usize;
    let last_requested = window.end.map(|end| end as usize).unwrap_or_else(|| {
        start
            .saturating_add(window.limit as usize)
            .saturating_sub(1)
    });
    Some((start, last_requested))
}

fn has_explicit_range(req: &RawRequest) -> bool {
    ["start_line", "end_line", "limit"]
        .into_iter()
        .any(|field| req.params.get(field).is_some())
}

/// The selected lines and where the selection ended.
struct Selection {
    bytes: Vec<u8>,
    /// The last line whose bytes are in `bytes`, or `start - 1` when none are.
    last_line: usize,
    /// The first selected line alone exceeded the budget and was cut.
    cut_line: bool,
    /// Lines the file holds, when the scan reached its end inside the window.
    total_lines: Option<usize>,
    /// The last line the scan looked at.
    examined_lines: usize,
    /// Bytes read from the start of the file to where the scan stopped.
    scanned_bytes: usize,
}

/// Read whole lines `start..=last_requested` within the byte budget from the
/// chunks `next_chunk` returns (an empty chunk ends the input). The scan stops
/// at the end of the window or of the budget, never later, and gives up past
/// the reader's input ceiling.
fn select_lines(
    mut next_chunk: impl FnMut(Vec<u8>) -> std::io::Result<Vec<u8>>,
    start: usize,
    last_requested: usize,
) -> std::io::Result<Selection> {
    let mut lines = LineSelector::new(start, last_requested);
    let mut buffer = Vec::new();
    loop {
        buffer = next_chunk(buffer)?;
        if buffer.is_empty() || !lines.push(&buffer)? {
            return Ok(lines.finish());
        }
    }
}

/// Collects whole lines `start..=last_requested` within the byte budget from
/// the chunks of a file.
pub(super) struct LineSelector {
    selection: Selection,
    start: usize,
    last_requested: usize,
    /// 1-based number of the line the next byte belongs to.
    line: usize,
    line_bytes: Vec<u8>,
    line_has_bytes: bool,
    /// The window or the budget has ended.
    done: bool,
}

impl LineSelector {
    /// `None` when the request does not ask for raw text.
    pub(super) fn for_request(req: &RawRequest) -> Option<Self> {
        if !wants_raw_text(req) {
            return None;
        }
        let (start, last_requested) = requested_lines(req)?;
        Some(Self::new(start, last_requested))
    }

    fn new(start: usize, last_requested: usize) -> Self {
        Self {
            selection: Selection {
                bytes: Vec::new(),
                last_line: start.saturating_sub(1),
                cut_line: false,
                total_lines: None,
                examined_lines: 0,
                scanned_bytes: 0,
            },
            start,
            last_requested,
            line: 1,
            line_bytes: Vec::new(),
            line_has_bytes: false,
            done: false,
        }
    }

    /// Take the next bytes of the file. Returns whether more are wanted.
    pub(super) fn push(&mut self, chunk: &[u8]) -> std::io::Result<bool> {
        if self.done {
            return Ok(false);
        }
        let mut rest = chunk;
        while !rest.is_empty() {
            let newline = memchr::memchr(b'\n', rest);
            let end = newline.map_or(rest.len(), |index| index + 1);
            let (part, tail) = rest.split_at(end);
            rest = tail;
            self.line_has_bytes = true;
            self.selection.scanned_bytes += part.len();
            if self.selection.scanned_bytes as u64 > MAX_FILE_READ_BYTES {
                return Err(std::io::Error::other(
                    "raw text scan passed the read ceiling",
                ));
            }
            if self.line >= self.start {
                if memchr::memchr(0, part).is_some() {
                    // This projection may read past the clipped display line.
                    // Don't return zero bytes or claim a display mark is raw text.
                    return Err(std::io::Error::other("raw text contains zero bytes"));
                }
                self.line_bytes.extend_from_slice(part);
                // A line longer than the whole budget cannot fit; decide now
                // rather than read the rest of it.
                if newline.is_some() || self.line_bytes.len() > MAX_BYTES {
                    self.selection.examined_lines = self.line;
                    if !take_line(&mut self.selection, &mut self.line_bytes, self.line) {
                        self.done = true;
                        return Ok(false);
                    }
                }
            }
            if newline.is_none() {
                continue;
            }
            self.line += 1;
            self.line_has_bytes = false;
            if self.line > self.last_requested {
                self.done = true;
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// The selection, once the file has ended or no more bytes are wanted.
    fn finish(mut self) -> Selection {
        if self.done {
            return self.selection;
        }
        // A final line without a newline still counts as a line.
        if self.line_has_bytes {
            if self.line >= self.start {
                self.selection.examined_lines = self.line;
                take_line(&mut self.selection, &mut self.line_bytes, self.line);
            }
            self.line += 1;
        }
        self.selection.total_lines = Some(self.line - 1);
        self.selection
    }
}

/// Move one finished line into the selection. Returns whether to keep
/// collecting: false once the budget is spent.
fn take_line(selection: &mut Selection, line_bytes: &mut Vec<u8>, line: usize) -> bool {
    if selection.bytes.len() + line_bytes.len() <= MAX_BYTES {
        selection.bytes.append(line_bytes);
        selection.last_line = line;
        return true;
    }
    if selection.bytes.is_empty() {
        line_bytes.truncate(MAX_BYTES);
        selection.bytes.append(line_bytes);
        selection.last_line = line;
        selection.cut_line = true;
    }
    line_bytes.clear();
    false
}

fn render(
    selection: &Selection,
    start: usize,
    last_requested: usize,
    known_total: Option<usize>,
    has_explicit_range: bool,
) -> String {
    let mut text = String::from_utf8_lossy(&selection.bytes).into_owned();
    if selection.cut_line {
        // A cut can split a multi-byte character; the lossy decode above
        // turns that remainder into a replacement character.
        append_size_cut_note(&mut text, MAX_BYTES);
        return text;
    }
    let last = selection.last_line;
    let Some(total) = known_total.or(selection.total_lines) else {
        // More lines follow the window and were not counted. When the budget
        // stopped the selection inside the window, end with the note the
        // ranged reader writes when its own budget stops it.
        if last < last_requested && last >= start {
            text.push('\n');
            text.push_str(&scan_budget_note(
                last + 1 - start,
                selection.examined_lines,
                selection.scanned_bytes,
            ));
        }
        return text;
    };
    let stopped_early = last < last_requested.min(total);
    let file_continues = !has_explicit_range && last < total;
    if (stopped_early || file_continues) && last >= start {
        append_continuation(&mut text, start, last, total);
    }
    text
}

fn append_size_cut_note(text: &mut String, limit: usize) {
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(&format!(
        "... (output truncated at {}KB, use startLine/endLine to read sections)",
        limit / 1024
    ));
}

fn append_continuation(text: &mut String, start: usize, last: usize, total: usize) {
    text.push_str(&format!(
        "\n(Showing lines {start}-{last} of {total}. Use startLine/endLine or offset/limit to read other sections.)"
    ));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(extra: Value) -> RawRequest {
        let mut params = serde_json::json!({"raw_text": true});
        for (key, value) in extra.as_object().unwrap() {
            params[key] = value.clone();
        }
        RawRequest {
            id: "raw".to_string(),
            command: "read".to_string(),
            lsp_hints: None,
            session_id: None,
            params,
        }
    }

    /// Raw text for a read whose reply names the file's length, as the
    /// whole-file and default-window readers' replies do.
    fn rendered(path: &Path, extra: Value) -> Option<String> {
        let req = request(extra);
        let total = super::super::unranged::count_lines(&std::fs::read(path).unwrap());
        let mut response = Response::success(
            "raw",
            serde_json::json!({"content": "1: x\n", "total_lines": total}),
        );
        attach(&req, path, &mut response);
        response.data["raw_text"].as_str().map(str::to_owned)
    }

    fn read_command(file: &Path, extra: Value) -> Response {
        let ctx = crate::test_context(
            crate::context::default_language_provider_factory(),
            crate::config::Config {
                project_root: Some(file.parent().unwrap().to_path_buf()),
                ..Default::default()
            },
        );
        let mut req = request(extra);
        req.params["file"] = Value::String(file.to_string_lossy().into_owned());
        super::super::handle_read(&req, &ctx)
    }

    #[test]
    fn ranged_raw_text_with_an_unknown_total_ends_with_the_model_reads_budget_note() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("log.txt");
        let line = "y".repeat(99);
        std::fs::write(&file, format!("{line}\n").repeat(3_000)).unwrap();
        let response = read_command(
            &file,
            serde_json::json!({"start_line": 1, "end_line": 2000}),
        );
        assert!(response.success, "{response:?}");
        // More lines follow the range, so the reply does not count them.
        assert!(response.data.get("total_lines").is_none(), "{response:?}");
        let content = response.data["content"].as_str().unwrap();
        let raw = response.data["raw_text"].as_str().unwrap();
        assert!(raw.starts_with(&format!("{line}\n")));
        // Both texts end with a line from the same template, each with its own counts.
        let shown = MAX_BYTES / 100;
        let note = scan_budget_note(shown, shown + 1, (shown + 1) * 100);
        assert!(
            raw.ends_with(&format!("{line}\n\n{note}")),
            "{}",
            &raw[raw.len() - 300..]
        );
        let model_note = content.lines().last().unwrap();
        fn template(text: &str) -> Vec<&str> {
            text.split(|c: char| c.is_ascii_digit())
                .filter(|part| !part.is_empty())
                .collect()
        }
        assert_eq!(template(model_note), template(note.trim_end()));
    }

    #[test]
    fn raw_text_never_reads_past_the_selected_window() {
        // An endless source: reading it to the end would never finish.
        let mut chunks = 0usize;
        let selection = select_lines(
            |mut buffer| {
                chunks += 1;
                assert!(chunks < 64, "the scan kept reading past the window");
                buffer.clear();
                buffer.extend_from_slice(&b"0123456789\n".repeat(CHUNK_BYTES / 11));
                Ok(buffer)
            },
            1,
            1,
        )
        .unwrap();
        assert_eq!(selection.bytes, b"0123456789\n");
        assert_eq!(chunks, 1);
        assert_eq!(selection.total_lines, None);

        // A budget stop inside a long window stops just as early.
        let mut chunks = 0usize;
        let selection = select_lines(
            |mut buffer| {
                chunks += 1;
                assert!(chunks < 64, "the scan kept reading past the budget");
                buffer.clear();
                buffer.extend_from_slice(&b"0123456789\n".repeat(CHUNK_BYTES / 11));
                Ok(buffer)
            },
            1,
            usize::MAX,
        )
        .unwrap();
        assert!(selection.bytes.len() <= MAX_BYTES);
        assert!(chunks <= MAX_BYTES / CHUNK_BYTES + 2, "{chunks} chunks");
    }

    #[test]
    fn raw_text_keeps_long_lines_whole_without_line_numbers() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("long.txt");
        let long = "x".repeat(2_100);
        std::fs::write(&file, format!("{long}\nEND_MARKER\n")).unwrap();
        assert_eq!(
            rendered(&file, serde_json::json!({})).unwrap(),
            format!("{long}\nEND_MARKER\n")
        );
    }

    #[test]
    fn raw_text_selects_the_requested_window() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("lines.txt");
        std::fs::write(&file, "a\nb\nc\nd").unwrap();
        let text = rendered(&file, serde_json::json!({"start_line": 2, "end_line": 3}));
        assert_eq!(text.unwrap(), "b\nc\n");
        let text = rendered(&file, serde_json::json!({"start_line": 3}));
        assert_eq!(text.unwrap(), "c\nd");
    }

    #[test]
    fn raw_text_ends_with_the_continuation_note_when_the_budget_stops_it() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("big.txt");
        let line = "y".repeat(99);
        std::fs::write(&file, format!("{line}\n").repeat(1_000)).unwrap();
        let text = rendered(&file, serde_json::json!({})).unwrap();
        let shown = MAX_BYTES / 100;
        assert!(text.len() <= MAX_BYTES + 200);
        assert!(text.ends_with(&format!(
            "\n(Showing lines 1-{shown} of 1000. Use startLine/endLine or offset/limit to read other sections.)"
        )));
        // An explicit range that the budget cuts short also says where it stopped.
        let text = rendered(
            &file,
            serde_json::json!({"start_line": 1, "end_line": 1000}),
        )
        .unwrap();
        assert!(text.contains(&format!("(Showing lines 1-{shown} of 1000.")));
        // A range the budget covers needs no note.
        let text = rendered(&file, serde_json::json!({"start_line": 5, "end_line": 6})).unwrap();
        assert_eq!(text, format!("{line}\n{line}\n"));
    }

    #[test]
    fn raw_text_names_the_default_window_end_on_a_long_file() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("many.txt");
        std::fs::write(&file, "z\n".repeat(2_500)).unwrap();
        let text = rendered(&file, serde_json::json!({})).unwrap();
        assert!(text.starts_with("z\nz\n"));
        assert!(text.ends_with("\n(Showing lines 1-2000 of 2500. Use startLine/endLine or offset/limit to read other sections.)"));
    }

    #[test]
    fn raw_text_cuts_a_single_line_larger_than_the_budget() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("huge.txt");
        std::fs::write(&file, "q".repeat(MAX_BYTES * 2)).unwrap();
        let text = rendered(&file, serde_json::json!({})).unwrap();
        assert!(text.starts_with(&"q".repeat(MAX_BYTES)));
        assert!(text
            .ends_with("\n... (output truncated at 50KB, use startLine/endLine to read sections)"));
    }

    #[test]
    fn read_command_carries_raw_text_beside_the_numbered_content() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("data.json");
        let long = "x".repeat(2_100);
        let body = format!("{{\"long\": \"{long}\"}}\nEND_MARKER\n");
        std::fs::write(&file, &body).unwrap();
        let ctx = crate::test_context(
            crate::context::default_language_provider_factory(),
            crate::config::Config {
                project_root: Some(root.path().to_path_buf()),
                ..Default::default()
            },
        );
        let mut req = request(serde_json::json!({}));
        req.params["file"] = Value::String(file.to_string_lossy().into_owned());
        let response = super::super::handle_read(&req, &ctx);
        assert!(response.success, "{response:?}");
        assert_eq!(response.data["raw_text"], body.as_str());
        // The rendered content keeps its numbered, clipped form.
        let content = response.data["content"].as_str().unwrap();
        assert!(content.starts_with("1: "));
        assert!(content.contains("... (truncated)"));

        req.params.as_object_mut().unwrap().remove("raw_text");
        let response = super::super::handle_read(&req, &ctx);
        assert!(response.data.get("raw_text").is_none());
    }

    #[test]
    fn raw_text_from_bytes_in_memory_matches_the_file_reader() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("lines.txt");
        let body = format!("{}\nshort\n", "w".repeat(3_000));
        std::fs::write(&file, &body).unwrap();
        let req = request(serde_json::json!({"start_line": 1, "end_line": 2}));
        let mut from_bytes = Response::success(
            "raw",
            serde_json::json!({"content": "1: w\n", "total_lines": 2}),
        );
        attach_bytes(&req, body.as_bytes(), &mut from_bytes);
        assert_eq!(from_bytes.data["raw_text"], body.as_str());
        assert_eq!(
            rendered(&file, serde_json::json!({"start_line": 1, "end_line": 2})).unwrap(),
            body
        );
    }

    #[test]
    fn raw_text_is_only_added_on_request() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("plain.txt");
        std::fs::write(&file, "plain\n").unwrap();
        let mut req = request(serde_json::json!({}));
        req.params["raw_text"] = Value::Bool(false);
        let mut response = Response::success("raw", serde_json::json!({"content": "1: plain\n"}));
        attach(&req, &file, &mut response);
        assert!(response.data.get("raw_text").is_none());
    }
}
