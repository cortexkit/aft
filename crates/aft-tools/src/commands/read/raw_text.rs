//! The selected lines of a text read as they are in the file, for callers that
//! consume the result as data (Pi's code-mode scripts) rather than show it to a
//! model. Unlike the rendered `content`, the text has no line numbers and no
//! per-line clipping; it keeps the same total byte budget and ends with the
//! read's existing continuation note when it stops before the selected window
//! ends.

use serde_json::Value;

use super::{read_window, Path, RawRequest, Response, MAX_BYTES};

const CHUNK_BYTES: usize = 16 * 1024;
/// Existing read wording, used when the first selected line alone is larger
/// than the byte budget and is therefore cut.
const SIZE_CUT_NOTE: &str =
    "... (output truncated at 50KB, use startLine/endLine to read sections)";

/// Add `raw_text` to a successful text read when the request asked for it.
/// Directory listings, binary files, media and failed reads are left as they
/// are, and so is any read whose file cannot be read again.
pub(super) fn attach(req: &RawRequest, path: &Path, response: &mut Response) {
    attach_with(req, response, |start, last_requested, count_all| {
        let mut reader = crate::bounded_io::reader(path, None)?;
        select_lines(
            |buffer| reader.chunk(buffer, CHUNK_BYTES),
            start,
            last_requested,
            count_all,
        )
    });
}

/// [`attach`] for a read answered from bytes already in memory, such as a
/// task's output file.
pub(super) fn attach_bytes(req: &RawRequest, bytes: &[u8], response: &mut Response) {
    attach_with(req, response, |start, last_requested, count_all| {
        let mut chunks = bytes.chunks(CHUNK_BYTES);
        select_lines(
            |mut buffer| {
                buffer.clear();
                buffer.extend_from_slice(chunks.next().unwrap_or_default());
                Ok(buffer)
            },
            start,
            last_requested,
            count_all,
        )
    });
}

fn attach_with(
    req: &RawRequest,
    response: &mut Response,
    select: impl FnOnce(usize, usize, bool) -> std::io::Result<Selection>,
) {
    if req.params.get("raw_text").and_then(Value::as_bool) != Some(true)
        || req.params.get("_hashline_bash_read_kind").is_some()
        || !response.success
    {
        return;
    }
    let data = &response.data;
    if data.get("content").and_then(Value::as_str).is_none()
        || data.get("binary").and_then(Value::as_bool) == Some(true)
        || data.get("attachments").is_some()
        || data.get("entries").is_some()
    {
        return;
    }
    let known_total = data
        .get("total_lines")
        .and_then(Value::as_u64)
        .map(|total| total as usize);
    let Ok(window) = read_window(req) else {
        return;
    };
    let has_explicit_range = ["start_line", "end_line", "limit"]
        .into_iter()
        .any(|field| req.params.get(field).is_some());
    let start = window.start as usize;
    let last_requested = window.end.map(|end| end as usize).unwrap_or_else(|| {
        start
            .saturating_add(window.limit as usize)
            .saturating_sub(1)
    });
    let Ok(selection) = select(start, last_requested, known_total.is_none()) else {
        return;
    };
    let text = render(
        &selection,
        start,
        last_requested,
        known_total,
        has_explicit_range,
    );
    if let Some(object) = response.data.as_object_mut() {
        object.insert("raw_text".to_string(), Value::String(text));
    }
}

/// The selected lines and where the selection ended.
struct Selection {
    bytes: Vec<u8>,
    /// The last line whose bytes are in `bytes`, or `start - 1` when none are.
    last_line: usize,
    /// The first selected line alone exceeded the budget and was cut.
    cut_line: bool,
    /// Lines the file holds, when the scan reached its end.
    total_lines: Option<usize>,
}

/// Read whole lines `start..=last_requested` within the byte budget from the
/// chunks `next_chunk` returns (an empty chunk ends the input). When
/// `count_all` is set, keep counting lines to the end after the selection
/// stops, so the continuation note can name the file's length.
fn select_lines(
    mut next_chunk: impl FnMut(Vec<u8>) -> std::io::Result<Vec<u8>>,
    start: usize,
    last_requested: usize,
    count_all: bool,
) -> std::io::Result<Selection> {
    let mut selection = Selection {
        bytes: Vec::new(),
        last_line: start.saturating_sub(1),
        cut_line: false,
        total_lines: None,
    };
    // 1-based number of the line the next byte belongs to.
    let mut line = 1usize;
    let mut line_bytes: Vec<u8> = Vec::new();
    let mut line_has_bytes = false;
    let mut collecting = true;
    let mut buffer = Vec::new();
    loop {
        buffer = next_chunk(buffer)?;
        if buffer.is_empty() {
            break;
        }
        let mut rest = &buffer[..];
        while !rest.is_empty() {
            let newline = memchr::memchr(b'\n', rest);
            let end = newline.map_or(rest.len(), |index| index + 1);
            let (part, tail) = rest.split_at(end);
            rest = tail;
            line_has_bytes = true;
            if collecting && line >= start && line <= last_requested {
                // Hold at most one byte past the budget: enough to know the
                // line does not fit without buffering an arbitrarily long one.
                let room = (MAX_BYTES + 1).saturating_sub(line_bytes.len());
                line_bytes.extend_from_slice(&part[..part.len().min(room)]);
            }
            if newline.is_none() {
                continue;
            }
            if collecting && line >= start && line <= last_requested {
                collecting = take_line(&mut selection, &mut line_bytes, line);
            }
            line += 1;
            line_has_bytes = false;
            if collecting && line > last_requested {
                collecting = false;
            }
            if !collecting && !count_all {
                return Ok(selection);
            }
        }
    }
    // A final line without a newline still counts as a line.
    if line_has_bytes {
        if collecting && line >= start && line <= last_requested {
            take_line(&mut selection, &mut line_bytes, line);
        }
        line += 1;
    }
    selection.total_lines = Some(line - 1);
    Ok(selection)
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
        if !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(SIZE_CUT_NOTE);
        return text;
    }
    let Some(total) = known_total.or(selection.total_lines) else {
        return text;
    };
    let last = selection.last_line;
    let stopped_early = last < last_requested.min(total);
    let file_continues = !has_explicit_range && last < total;
    if (stopped_early || file_continues) && last >= start {
        text.push_str(&format!(
            "\n(Showing lines {start}-{last} of {total}. Use startLine/endLine or offset/limit to read other sections.)"
        ));
    }
    text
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

    fn rendered(path: &Path, extra: Value) -> Option<String> {
        let req = request(extra);
        let mut response = Response::success("raw", serde_json::json!({"content": "1: x\n"}));
        attach(&req, path, &mut response);
        response.data["raw_text"].as_str().map(str::to_owned)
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
        assert!(text.ends_with(SIZE_CUT_NOTE));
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
