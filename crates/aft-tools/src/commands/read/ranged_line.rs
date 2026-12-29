use std::io::{self, BufRead};

use aft_index::zero_gaps::{marker, Check, Part};

use super::{RawRequest, Response, LINE_CONTEXT_BYTES};

/// Consume the next line (or its suffix), retaining up to a line's worth of
/// display context when selected. The scan budget counts physical bytes, not
/// the marks standing in for them.
pub(super) fn read(
    reader: &mut impl BufRead,
    gaps: &mut Check,
    budget: usize,
    mut display: Option<&mut Vec<u8>>,
) -> io::Result<(usize, bool)> {
    let mut consumed = 0;
    while consumed < budget {
        let buffer = reader.fill_buf()?;
        if buffer.is_empty() {
            gaps.finish(|part| push(&mut display, part));
            return Ok((consumed, true));
        }
        let room = display.as_ref().map_or(usize::MAX, |bytes| {
            if gaps.has_pending_run() {
                usize::MAX
            } else {
                LINE_CONTEXT_BYTES - bytes.len()
            }
        });
        let available = &buffer[..buffer.len().min(budget - consumed).min(room)];
        let newline = memchr::memchr(b'\n', available);
        let count = newline.map_or(available.len(), |index| index + 1);
        gaps.push(&available[..count], |part| push(&mut display, part));
        reader.consume(count);
        consumed += count;
        if newline.is_some() {
            return Ok((consumed, true));
        }
        // A pending run isn't display text yet. If it crosses the clipping
        // point, keep scanning it within the input budget to learn its length.
        if display
            .as_ref()
            .is_some_and(|bytes| bytes.len() >= LINE_CONTEXT_BYTES)
            && !gaps.has_pending_run()
        {
            return Ok((consumed, false));
        }
    }
    Ok((consumed, false))
}

fn push(display: &mut Option<&mut Vec<u8>>, part: Part<'_>) {
    if let Some(bytes) = display {
        match part {
            Part::Text(text) => bytes.extend_from_slice(text),
            Part::Gap(len) => bytes.extend_from_slice(marker(len).as_bytes()),
        }
    }
}

pub(super) fn binary(req: &RawRequest, byte_size: u64) -> Response {
    Response::success(
        &req.id,
        serde_json::json!({
            "binary": true,
            "complete": true,
            "byte_size": byte_size,
            "message": format!("Binary file ({byte_size} bytes), cannot display as text"),
        }),
    )
}
