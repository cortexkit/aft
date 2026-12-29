use aft_index::zero_gaps::{marker, Check, Part};

use super::{
    clip_read_line, ranged_line, render_text_read, CapturedRead, Path, RawRequest, Response,
    LINE_CONTEXT_BYTES, MAX_BYTES, MAX_FILE_READ_BYTES,
};

const CHUNK_BYTES: usize = 16 * 1024;
// Keep enough bytes past the display cutoff to recognize a truncated line,
// even if the retained slice ends with CR or spans a four-byte character.

pub(super) fn count_lines(bytes: &[u8]) -> u32 {
    memchr::memchr_iter(b'\n', bytes).count() as u32
        + u32::from(bytes.last().is_some_and(|&last| last != b'\n'))
}

pub(super) fn read(
    req: &RawRequest,
    path: &Path,
    file_size: u64,
    limit: u32,
    capture: &mut Option<CapturedRead>,
) -> Response {
    scan(req, path, file_size, limit, capture).unwrap_or_else(|error| {
        Response::error(
            &req.id,
            "io_error",
            format!("read: failed to read file: {error}"),
        )
    })
}

fn scan(
    req: &RawRequest,
    path: &Path,
    file_size: u64,
    limit: u32,
    capture: &mut Option<CapturedRead>,
) -> std::io::Result<Response> {
    let mut reader = crate::bounded_io::reader(path, None)?;
    let mut buffer = reader.chunk(Vec::new(), CHUNK_BYTES)?;
    let mut gaps = Check::new(&buffer);
    let mut byte_size = 0;
    let mut newlines = 0;
    let mut final_byte = None;
    let mut prefix = WindowPrefix {
        text: String::new(),
        lines: 0,
        line_start: 0,
        clipped: Vec::new(),
        line_prefix_full: false,
        limit,
    };

    while !buffer.is_empty() {
        byte_size += buffer.len();
        newlines += memchr::memchr_iter(b'\n', &buffer).count() as u32;
        final_byte = buffer.last().copied();
        gaps.push(&buffer, |part| prefix.push_part(part));
        if gaps.pending_at_least(MAX_FILE_READ_BYTES as usize) {
            return Ok(ranged_line::binary(req, file_size.max(byte_size as u64)));
        }
        #[cfg(test)]
        super::UNRANGED_READ_RETENTION.with(|retention| {
            let (_, peak_bytes) = retention.get();
            retention.set((
                prefix.lines as usize,
                peak_bytes.max(prefix.text.capacity() + buffer.capacity()),
            ));
        });
        buffer = reader.chunk(buffer, CHUNK_BYTES)?;
    }
    gaps.finish(|part| prefix.push_part(part));
    let binary = gaps.binary(true);
    let invalid_utf8 = !gaps.valid_utf8(true);

    if binary || invalid_utf8 {
        let message = if binary {
            format!("Binary file ({byte_size} bytes), cannot display as text")
        } else {
            format!("Binary file ({byte_size} bytes), not valid UTF-8")
        };
        return Ok(Response::success(
            &req.id,
            serde_json::json!({
                "binary": true, "complete": true, "byte_size": byte_size, "message": message,
            }),
        ));
    }
    if gaps.saw_gaps() {
        *capture = Some(CapturedRead::ZeroGaps);
    }
    let total = newlines + u32::from(final_byte.is_some_and(|last| last != b'\n'));
    if prefix.text.len() > prefix.line_start {
        prefix.finish_line(false);
    }
    Ok(render_text_read(
        req,
        prefix
            .text
            .split_terminator('\n')
            .enumerate()
            .map(|(i, line)| (line, prefix.clipped.binary_search(&(i as u32)).is_ok())),
        total,
        byte_size,
        1,
        None,
        limit,
        false,
    ))
}

struct WindowPrefix {
    text: String,
    lines: u32,
    line_start: usize,
    clipped: Vec<u32>,
    line_prefix_full: bool,
    limit: u32,
}

impl WindowPrefix {
    fn push_part(&mut self, part: Part<'_>) {
        match part {
            Part::Text(text) => self.push(std::str::from_utf8(text).expect("validated text")),
            Part::Gap(len) => self.push(&marker(len)),
        }
    }

    fn push(&mut self, text: &str) {
        if self.lines >= self.limit || self.line_start > MAX_BYTES {
            return;
        }
        if self.text.capacity() == 0 && !text.is_empty() {
            self.text.reserve_exact(MAX_BYTES + LINE_CONTEXT_BYTES + 1);
        }
        for part in text.split_inclusive('\n') {
            let newline = part.ends_with('\n');
            let line = part.strip_suffix('\n').unwrap_or(part);
            if !self.line_prefix_full {
                let room = LINE_CONTEXT_BYTES - (self.text.len() - self.line_start);
                let end = line.floor_char_boundary(room.min(line.len()));
                self.text.push_str(&line[..end]);
                self.line_prefix_full = end < line.len();
            }
            if newline {
                self.finish_line(true);
                if self.lines >= self.limit || self.line_start > MAX_BYTES {
                    break;
                }
            }
        }
    }

    fn finish_line(&mut self, newline: bool) {
        if newline && self.text[self.line_start..].ends_with('\r') {
            self.text.pop();
        }
        let (shown, clipped) = clip_read_line(&self.text[self.line_start..]);
        if clipped {
            self.clipped.push(self.lines);
            self.text.truncate(self.line_start + shown.len());
        }
        if newline {
            self.text.push('\n');
        }
        self.lines += 1;
        self.line_start = self.text.len();
        self.line_prefix_full = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edit_review_opus_7_streamed_output_matches_full_text_at_chunk_boundaries() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("text.txt");
        let req =
            serde_json::from_value(serde_json::json!({"id":"text", "command":"read"})).unwrap();
        let split_character = "a".repeat(CHUNK_BYTES - 2) + "🦀\r\n";
        let split_crlf = "x".repeat(CHUNK_BYTES - 1) + "\r\n";
        let size_cut = "🦀".repeat(501) + "\r\n";
        for content in [
            String::new(),
            "\r\n\nend\r".to_owned(),
            split_character,
            split_crlf,
            size_cut.repeat(30),
            "x\n".repeat(2050),
        ] {
            std::fs::write(&file, &content).unwrap();
            let response = read(&req, &file, content.len() as u64, 2000, &mut None);
            let reference = render_text_read(
                &req,
                content.lines().map(clip_read_line),
                content.lines().count() as u32,
                content.len(),
                1,
                None,
                2000,
                false,
            );
            assert_eq!(response.data, reference.data);
        }

        let mut invalid = "valid\n".repeat(10_000).into_bytes();
        invalid.extend([0xf0, 0x80]);
        std::fs::write(&file, &invalid).unwrap();
        assert_eq!(
            read(&req, &file, invalid.len() as u64, 2000, &mut None).data,
            serde_json::json!({
                "binary": true, "complete": true, "byte_size": invalid.len(),
                "message": format!("Binary file ({} bytes), not valid UTF-8", invalid.len()),
            })
        );
    }
}
