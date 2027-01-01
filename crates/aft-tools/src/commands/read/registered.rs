//! Reads of a task's output file and of a saved tool result, through the file
//! handle that passed the owner check.
//!
//! The reply names the exact line count and refuses text that is not UTF-8
//! anywhere in the file, so a read looks at every byte. It passes over them in
//! chunks and keeps only the lines that the reply can show.

use std::io::{self, Read};
use std::path::Path;

use aft_index::zero_gaps::{marker, Check, Part};

use super::{
    append_clipped_line_notice, capture, handle_image_media, handle_pdf_media, has_requested_range,
    inverted_range_error, media_file_too_large_response, ranged_line, raw_text, read_window,
    sniff_media, start_past_end_error, CapturedRead, RawRequest, ReadWindow, Response,
    SniffedMedia, LINE_CONTEXT_BYTES, MAX_BYTES, MAX_FILE_READ_BYTES, MAX_LINE_LENGTH,
    MEDIA_MAGIC_BYTES,
};

const CHUNK_BYTES: usize = 64 * 1024;
/// The least a shown line adds to its text: one digit, a colon, a space and
/// the line ending.
const LINE_FRAME_BYTES: usize = 4;

#[cfg(test)]
thread_local! {
    /// The most lines and the most bytes the last read on this thread held.
    static RETAINED: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0, 0)) };
}

#[cfg(test)]
pub(super) fn read(req: &RawRequest, file: impl Read) -> io::Result<Response> {
    read_with_capture(req, file, None, &mut None, None)
}

pub(super) fn read_with_capture(
    req: &RawRequest,
    mut file: impl Read,
    file_size: Option<u64>,
    captured_source: &mut Option<CapturedRead>,
    document: Option<(&Path, &crate::context::AppContext)>,
) -> io::Result<Response> {
    let mut buffer = vec![0; CHUNK_BYTES];
    let mut filled = fill(&mut file, &mut buffer)?;
    if let Some((path, ctx)) = document {
        if let Some(input) = crate::commands::document::Input::prepare_if(
            path,
            &buffer[..filled],
            &mut file,
            file_size,
            |format| !format.is_picture(),
        )? {
            crate::run_tool_call::read_trace::note_file(input.size);
            let config = ctx.config();
            let root = crate::root_cache::cache_root(&config);
            return Ok(super::document::read_with_capture(
                req,
                &root,
                &ctx.storage_dir(),
                input,
                config.documents_scans,
                ctx.app().subc_connection_file(),
                None,
            ));
        }
        if let Some(input) = crate::commands::document::Input::prepare_unsupported(
            path,
            &buffer[..filled],
            &mut file,
            file_size,
        )? {
            let size = input.size;
            return Ok(input
                .conversion_response(&crate::root_cache::cache_root(&ctx.config()), &req.id)
                .unwrap_or_else(|| ranged_line::binary(req, size)));
        }
    }
    if let Some(media) = sniff_media(&buffer[..filled.min(MEDIA_MAGIC_BYTES)]) {
        return read_media(req, media, file, buffer, filled, document);
    }
    let photo = document.and_then(|(path, ctx)| {
        (ctx.config().documents_scans
            && file_size.is_none_or(|size| size <= aft_documents::PICTURE_FILE_BYTES))
        .then(|| super::picture::format(path, &buffer[..filled]))
        .flatten()
        .map(|format| (format, ctx))
    });
    let mut photo_bytes = photo.map(|_| Vec::new());
    let selection = match read_window(req) {
        Ok(selection) => selection,
        Err(response) => return Ok(response),
    };
    let mut window = Window::new(selection.first(), selection.last_requested());
    let mut raw = raw_text::LineSelector::for_request(req);
    let mut gaps = Check::new(&buffer[..filled]);
    let mut byte_size = 0;
    while filled > 0 {
        byte_size += filled;
        if byte_size as u64 > aft_documents::PICTURE_FILE_BYTES {
            photo_bytes = None;
        } else if let Some(bytes) = &mut photo_bytes {
            bytes.extend_from_slice(&buffer[..filled]);
        }
        gaps.push(&buffer[..filled], |part| push(&mut window, part));
        if gaps.saw_gaps()
            || raw
                .as_mut()
                .is_some_and(|raw| raw.push(&buffer[..filled]).is_err())
        {
            raw = None;
        }
        if let Some(size) = file_size
            .filter(|_| !gaps.legacy_text() && gaps.pending_at_least(MAX_FILE_READ_BYTES as usize))
        {
            crate::run_tool_call::read_trace::note_file(size);
            return Ok(ranged_line::binary(req, size.max(byte_size as u64)));
        }
        #[cfg(test)]
        RETAINED.with(|retained| {
            let (_, peak) = retained.get();
            retained.set((
                window.lines.len(),
                peak.max(buffer.capacity() + window.heap_bytes()),
            ));
        });
        filled = fill(&mut file, &mut buffer)?;
    }
    gaps.finish(|part| push(&mut window, part));
    crate::run_tool_call::read_trace::note_file(byte_size as u64);

    let binary = gaps.binary(true);
    let invalid_utf8 = !gaps.valid_utf8(true);
    if binary || invalid_utf8 {
        let message = if binary {
            format!("Binary file ({byte_size} bytes), cannot display as text")
        } else {
            format!("Binary file ({byte_size} bytes), not valid UTF-8")
        };
        let response = Response::success(
            &req.id,
            serde_json::json!({
                "binary": true,
                "complete": true,
                "byte_size": byte_size,
                "message": message,
            }),
        );
        return Ok(match photo.zip(photo_bytes) {
            Some(((format, ctx), bytes)) => {
                super::picture::start(ctx, format, &bytes, None).finish(req, response)
            }
            None => response,
        });
    }
    if gaps.saw_gaps() {
        *captured_source = Some(CapturedRead::ZeroGaps);
    }
    window.end_of_file();
    let mut response = render(req, &selection, &window, byte_size);
    if let Some(raw) = raw {
        raw_text::attach_lines(req, raw, &mut response);
    }
    Ok(match photo.zip(photo_bytes) {
        Some(((format, ctx), bytes)) => {
            super::picture::start(ctx, format, &bytes, None).finish(req, response)
        }
        None => response,
    })
}

fn push(window: &mut Window, part: Part<'_>) {
    match part {
        Part::Text(text) => window.push(text),
        Part::Gap(len) => window.push(marker(len).as_bytes()),
    }
}

/// Read until `buffer` is full or the file ends.
fn fill(file: &mut impl Read, buffer: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0;
    while filled < buffer.len() {
        match file.read(&mut buffer[filled..]) {
            Ok(0) => break,
            Ok(read) => filled += read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(filled)
}

/// Load an image or a PDF whole, unless it is too large to process.
fn read_media(
    req: &RawRequest,
    media: SniffedMedia,
    mut file: impl Read,
    mut buffer: Vec<u8>,
    mut filled: usize,
    document: Option<(&Path, &crate::context::AppContext)>,
) -> io::Result<Response> {
    let mut bytes = Vec::new();
    let mut byte_size = 0u64;
    while filled > 0 {
        byte_size += filled as u64;
        if byte_size > MAX_FILE_READ_BYTES {
            // Only the size is still needed.
            bytes = Vec::new();
        } else {
            bytes.extend_from_slice(&buffer[..filled]);
        }
        filled = fill(&mut file, &mut buffer)?;
    }
    crate::run_tool_call::read_trace::note_file(byte_size);
    capture::media(media, byte_size);
    if byte_size > MAX_FILE_READ_BYTES {
        return Ok(media_file_too_large_response(&req.id, byte_size));
    }
    Ok(match media {
        SniffedMedia::Pdf => handle_pdf_media(&req.id, bytes),
        SniffedMedia::Image(kind) => match document {
            Some((path, ctx)) => {
                let format = super::picture::format(path, &bytes);
                super::picture::media(ctx, req, bytes, kind, format, None)
            }
            None => handle_image_media(&req.id, bytes, kind),
        },
    })
}

impl ReadWindow {
    /// Lines before the selection.
    fn first(&self) -> usize {
        self.start.saturating_sub(1) as usize
    }

    fn last_requested(&self) -> usize {
        self.end
            .unwrap_or_else(|| u64::from(self.start.saturating_add(self.limit - 1)))
            as usize
    }
}

/// A line of the selection, as a range of [`Window::text`].
struct KeptLine {
    start: usize,
    end: usize,
    clipped: bool,
}

/// Counts the lines of a file and keeps those of the selection, up to the first
/// one that no longer fits in the reply.
struct Window {
    first: usize,
    end: usize,
    text: Vec<u8>,
    lines: Vec<KeptLine>,
    /// A lower bound of the bytes that the kept lines take in the reply.
    shown_bytes: usize,
    finished_lines: usize,
    /// Bytes follow the last line ending.
    unfinished_line: bool,
    line_start: usize,
    line_bytes: usize,
    ends_with_cr: bool,
}

impl Window {
    fn new(first: usize, end: usize) -> Self {
        Self {
            first,
            end,
            text: Vec::new(),
            lines: Vec::new(),
            shown_bytes: 0,
            finished_lines: 0,
            unfinished_line: false,
            line_start: 0,
            line_bytes: 0,
            ends_with_cr: false,
        }
    }

    /// Whether the line being read can still be shown.
    fn is_open(&self) -> bool {
        self.finished_lines < self.end && self.shown_bytes <= MAX_BYTES
    }

    fn push(&mut self, mut bytes: &[u8]) {
        while self.is_open() && !bytes.is_empty() {
            let newline = memchr::memchr(b'\n', bytes);
            let content = &bytes[..newline.unwrap_or(bytes.len())];
            if self.finished_lines >= self.first {
                self.push_content(content);
            }
            self.unfinished_line = newline.is_none();
            let Some(newline) = newline else {
                return;
            };
            bytes = &bytes[newline + 1..];
            if self.finished_lines >= self.first {
                self.line_bytes -= usize::from(self.ends_with_cr);
                self.keep_line();
            }
            self.finished_lines += 1;
        }
        if let Some(last) = bytes.last() {
            self.finished_lines += memchr::memchr_iter(b'\n', bytes).count();
            self.unfinished_line = *last != b'\n';
        }
    }

    fn push_content(&mut self, content: &[u8]) {
        let room = LINE_CONTEXT_BYTES - (self.text.len() - self.line_start);
        self.text
            .extend_from_slice(&content[..room.min(content.len())]);
        self.line_bytes += content.len();
        if let Some(last) = content.last() {
            self.ends_with_cr = *last == b'\r';
        }
    }

    fn keep_line(&mut self) {
        let clipped = self.line_bytes > MAX_LINE_LENGTH;
        let mut end = self.line_start + self.line_bytes.min(MAX_LINE_LENGTH);
        // Never cut a character in two: leave out its first bytes too.
        while clipped && end > self.line_start && self.text[end] & 0xc0 == 0x80 {
            end -= 1;
        }
        if clipped {
            end = self.line_start
                + aft_base::text_boundary::preserve_token_boundaries(
                    &self.text[self.line_start..],
                    0..end - self.line_start,
                    MAX_LINE_LENGTH,
                )
                .end;
        }
        self.shown_bytes += end - self.line_start + LINE_FRAME_BYTES;
        self.lines.push(KeptLine {
            start: self.line_start,
            end,
            clipped,
        });
        self.text.truncate(end);
        self.line_start = end;
        self.line_bytes = 0;
        self.ends_with_cr = false;
    }

    /// A last line without a line ending counts as a line. A carriage return at
    /// its end belongs to it.
    fn end_of_file(&mut self) {
        if !self.unfinished_line {
            return;
        }
        if self.is_open() && self.finished_lines >= self.first {
            self.keep_line();
        }
        self.finished_lines += 1;
        self.unfinished_line = false;
    }

    #[cfg(test)]
    fn heap_bytes(&self) -> usize {
        self.text.capacity() + self.lines.capacity() * size_of::<KeptLine>()
    }
}

/// The reply for a text file that `window` has read to its end.
fn render(req: &RawRequest, selection: &ReadWindow, window: &Window, byte_size: usize) -> Response {
    let total = window.finished_lines;
    let total_lines = total as u32;
    let start_line = selection.start;
    if let Some(end_line) = selection.end {
        if u64::from(start_line) > end_line {
            return inverted_range_error(&req.id, u64::from(start_line), end_line);
        }
    }
    if start_line > total_lines && total_lines > 0 {
        return start_past_end_error(&req.id, u64::from(start_line), total_lines);
    }
    let start = selection.first().min(total);
    let end = selection.last_requested().min(total).max(start);
    if start >= total {
        return Response::success(
            &req.id,
            serde_json::json!({
                "content": "",
                "complete": true,
                "total_lines": total_lines,
                "lines_read": 0,
                "start_line": start_line,
                "end_line": start_line,
                "truncated": false,
                "byte_size": byte_size,
            }),
        );
    }
    let mut output = String::new();
    let mut output_bytes = 0usize;
    let mut lines_read = 0u32;
    let mut truncated_by_size = false;
    let mut clipped_lines = Vec::new();
    let mut read_output_tail = None;
    let width = end.to_string().len();
    for (offset, line) in window.lines.iter().enumerate() {
        let line_number = start + offset + 1;
        let text =
            std::str::from_utf8(&window.text[line.start..line.end]).expect("the file is UTF-8");
        let cut = if line.clipped { "... (truncated)" } else { "" };
        let display = format!("{line_number:>width$}: {text}{cut}\n");
        output_bytes = output_bytes.saturating_add(display.len());
        if output_bytes > MAX_BYTES {
            truncated_by_size = true;
            read_output_tail = Some(output.len());
            output.push_str(&format!(
                "... (output truncated at {}KB, use startLine/endLine to read sections)\n",
                MAX_BYTES / 1024
            ));
            break;
        }
        if line.clipped {
            clipped_lines.push(line_number);
        }
        output.push_str(&display);
        lines_read = lines_read.saturating_add(1);
    }
    let actual_end = start_line + lines_read - u32::from(lines_read > 0);
    capture::text(&clipped_lines, truncated_by_size);
    let missing_lines = truncated_by_size || (!has_requested_range(req) && end < total);
    append_clipped_line_notice(
        &mut output,
        &mut read_output_tail,
        &clipped_lines,
        (!missing_lines).then_some(lines_read),
    );
    let truncated = missing_lines || !clipped_lines.is_empty();
    Response::success(
        &req.id,
        serde_json::json!({
            "content": output,
            "complete": !truncated,
            "total_lines": total_lines,
            "lines_read": lines_read,
            "start_line": start_line,
            "end_line": actual_end,
            "truncated": truncated,
            "read_output_tail": read_output_tail,
            "byte_size": byte_size,
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn request(params: Value) -> RawRequest {
        // On the wire the parameters stand beside "command", so a request built
        // from JSON would take a nested "params" for one more parameter.
        RawRequest {
            id: "output".to_string(),
            command: "read".to_string(),
            lsp_hints: None,
            session_id: None,
            params,
        }
    }

    /// The reply data for a text file, from the whole text and a list of all
    /// its lines, or the error message for a selection it can't serve.
    fn expected(params: &Value, text: &str) -> Result<Value, String> {
        let number = |field: &str| params.get(field).and_then(Value::as_u64);
        let lines: Vec<&str> = text.lines().collect();
        let start = number("start_line").unwrap_or(1).max(1) as usize;
        let ranged = ["start_line", "end_line", "limit"]
            .iter()
            .any(|field| number(field).is_some());
        if number("end_line").is_some_and(|end| (end as usize) < start) {
            return Err(super::super::inverted_range_message(
                "startLine",
                start as u64,
                number("end_line").unwrap(),
            ));
        }
        if start > lines.len() && !lines.is_empty() {
            return Err(format!(
                "invalid_range: startLine {start} is past the end of the file ({0} lines); no lines selected. Use a start line between 1 and {0}.",
                lines.len()
            ));
        }
        if lines.is_empty() {
            return Ok(serde_json::json!({
                "content": "", "complete": true, "total_lines": 0, "lines_read": 0,
                "start_line": start, "end_line": start, "truncated": false, "byte_size": 0,
            }));
        }
        let limit = number("limit").unwrap_or(2000) as usize;
        let end = number("end_line")
            .map_or(start + limit - 1, |end| end as usize)
            .min(lines.len());
        let width = end.to_string().len();
        let mut content = String::new();
        let mut clipped = Vec::new();
        let mut tail = None;
        let mut read = 0;
        let mut cut = false;
        for (offset, line) in lines[start - 1..end].iter().enumerate() {
            let number = start + offset;
            let row = if line.len() > 2000 {
                let shown = &line[..line.floor_char_boundary(2000)];
                format!("{number:>width$}: {shown}... (truncated)\n")
            } else {
                format!("{number:>width$}: {line}\n")
            };
            if content.len() + row.len() > 50 * 1024 {
                cut = true;
                tail = Some(content.len());
                content.push_str(
                    "... (output truncated at 50KB, use startLine/endLine to read sections)\n",
                );
                break;
            }
            if line.len() > 2000 {
                clipped.push(number);
            }
            content.push_str(&row);
            read += 1;
        }
        let missing = cut || !ranged && end < lines.len();
        append_clipped_line_notice(
            &mut content,
            &mut tail,
            &clipped,
            (!missing).then_some(read),
        );
        let truncated = missing || !clipped.is_empty();
        Ok(serde_json::json!({
            "content": content, "complete": !truncated, "total_lines": lines.len(),
            "lines_read": read, "start_line": start,
            "end_line": start as u32 + read - u32::from(read > 0),
            "truncated": truncated, "read_output_tail": tail, "byte_size": text.len(),
        }))
    }

    #[test]
    fn registered_read_answers_as_a_read_of_the_whole_text() {
        let texts = [
            String::new(),
            "\n".to_owned(),
            "one".to_owned(),
            "one\ntwo\n".to_owned(),
            "\r\n\none\r\ntwo\rthree\r".to_owned(),
            // A character and a line ending that two chunks share.
            format!("{}🦀\r\nafter\n", "a".repeat(CHUNK_BYTES - 2)),
            format!("{}\r\nafter", "x".repeat(CHUNK_BYTES - 1)),
            format!("{}\r\r\nafter", "x".repeat(CHUNK_BYTES - 1)),
            // Lines around the display cutoff.
            format!(
                "{0}\r\n{0}y\r\n{1}🦀\n{1}🦀🦀",
                "x".repeat(2000),
                "z".repeat(1998)
            ),
            // More rows than the reply holds, short and long.
            "a\n".repeat(60_000),
            "\n".repeat(60_000),
            format!("{}\r\n", "🦀".repeat(501)).repeat(60),
            format!("{}\n", "w".repeat(1023)).repeat(200),
        ];
        let selections = [
            serde_json::json!({}),
            serde_json::json!({"start_line": 1, "end_line": 2}),
            serde_json::json!({"start_line": 2}),
            serde_json::json!({"start_line": 2, "limit": 2}),
            serde_json::json!({"limit": 1}),
            serde_json::json!({"end_line": 1}),
            serde_json::json!({"start_line": 1, "end_line": 1_000_000}),
            serde_json::json!({"start_line": 9_999, "end_line": 10_001}),
            serde_json::json!({"start_line": 59_999, "end_line": 70_000}),
            serde_json::json!({"start_line": 3, "end_line": 2}),
        ];
        for (index, text) in texts.iter().enumerate() {
            for params in &selections {
                let case = format!("text {index}, {params}");
                let mut asked = params.clone();
                asked["raw_text"] = Value::Bool(true);
                let req = request(asked);
                let mut response = read(&req, text.as_bytes()).unwrap();
                let raw = response
                    .data
                    .as_object_mut()
                    .and_then(|data| data.remove("raw_text"));
                match expected(params, text) {
                    Ok(data) => {
                        assert_eq!(response.data, data, "{case}");
                        let mut whole = Response::success("output", data);
                        raw_text::attach_bytes(&req, text.as_bytes(), &mut whole);
                        assert_eq!(raw.as_ref(), whole.data.get("raw_text"), "{case}");
                        assert!(raw.is_some(), "{case}");
                    }
                    Err(message) => {
                        assert!(!response.success, "{case}");
                        assert_eq!(response.data["code"], "invalid_range", "{case}");
                        assert_eq!(response.data["message"], message, "{case}");
                        assert_eq!(raw, None, "{case}");
                    }
                }
            }
        }
    }

    #[test]
    fn registered_read_checks_text_after_the_selected_lines() {
        let req = request(serde_json::json!({"start_line": 1, "end_line": 1}));
        let text = "valid\n".repeat(30_000).into_bytes();
        // A wrong byte, and a character that the file ends in the middle of.
        for ending in [&[0xff, b'\n'][..], &[0xf0, 0x9f][..]] {
            let bytes = [&text[..], ending].concat();
            assert_eq!(
                read(&req, &bytes[..]).unwrap().data,
                serde_json::json!({
                    "binary": true, "complete": true, "byte_size": bytes.len(),
                    "message": format!("Binary file ({} bytes), not valid UTF-8", bytes.len()),
                })
            );
        }
        let bytes = [&[b'a', 0][..], &text].concat();
        assert_eq!(
            read(&req, &bytes[..]).unwrap().data["message"],
            format!(
                "Binary file ({} bytes), cannot display as text",
                bytes.len()
            )
        );
    }

    #[test]
    fn registered_read_keeps_only_the_lines_it_shows() {
        let text = "a\n".repeat(2_000_000);
        let retained = |params: Value| {
            RETAINED.with(|retained| retained.set((0, 0)));
            let response = read(&request(params), text.as_bytes()).unwrap();
            assert_eq!(response.data["total_lines"], 2_000_000);
            let (lines, bytes) = RETAINED.with(std::cell::Cell::get);
            assert!(bytes < 1024 * 1024, "{bytes} bytes held");
            (lines, response.data["lines_read"].as_u64().unwrap())
        };
        assert_eq!(
            retained(serde_json::json!({"start_line": 1, "end_line": 2})),
            (2, 2)
        );
        assert_eq!(
            retained(serde_json::json!({"start_line": 1_999_999, "end_line": 2_000_000})),
            (2, 2)
        );
        // A selection of everything stops where the reply is full.
        let (lines, shown) = retained(serde_json::json!({"start_line": 1, "end_line": 2_000_000}));
        assert!(lines <= MAX_BYTES / LINE_FRAME_BYTES, "{lines} lines held");
        assert!((1..lines as u64).contains(&shown), "{shown} of {lines}");
    }

    #[test]
    fn registered_read_reports_a_failed_read() {
        struct Failing;
        impl Read for Failing {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::other("device is gone"))
            }
        }
        let error = read(
            &request(serde_json::json!({})),
            "first\n".as_bytes().chain(Failing),
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "device is gone");
    }

    #[test]
    fn registered_read_measures_an_image_that_is_too_large() {
        let size = MAX_FILE_READ_BYTES + 5;
        let mut image = vec![0; size as usize];
        image[..6].copy_from_slice(b"GIF89a");
        let response = read(&request(serde_json::json!({})), &image[..]).unwrap();
        assert_eq!(
            response.data,
            media_file_too_large_response("output", size).data
        );
    }
}
