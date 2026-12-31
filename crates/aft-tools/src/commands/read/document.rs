use std::fmt::Write as _;
use std::path::Path;

use aft_documents::{DocumentError, DocumentText, Format, Gap, GapKind, PartKind};
use serde_json::json;

use super::super::document::{self, Input, Mode, Outcome};
use super::{capture, read_window, RawRequest, Response, SniffedMedia};

const PDF_NO_TEXT: &str = "This PDF has no text layer, so it's attached as a file.";

pub(super) fn read(req: &RawRequest, root: &Path, input: Input) -> Response {
    read_with_capture(req, root, input, None)
}

pub(super) fn read_with_capture(
    req: &RawRequest,
    root: &Path,
    input: Input,
    capture_source: Option<(&Path, &mut Option<super::CapturedRead>)>,
) -> Response {
    let size = input.size;
    let format = input.format;
    let fingerprint = capture_source
        .as_ref()
        .map(|_| *blake3::hash(&input.bytes).as_bytes());
    // Keep only the bytes the legacy attachment can actually inline. The
    // original bytes, not a second open of the path, supply that attachment.
    let pdf_bytes = if format == Format::Pdf
        && super::base64_len(size as usize).is_some_and(|len| len <= super::MAX_INLINE_BASE64_BYTES)
    {
        input.bytes.clone()
    } else {
        Vec::new()
    };
    let outcome = input.resolve(root, Mode::Read(document::deadline()));
    if let Some(notice) = (format == Format::Pdf)
        .then(|| pdf_attachment(&outcome))
        .flatten()
    {
        capture::media(SniffedMedia::Pdf, size);
        let mut response = if size > super::MAX_FILE_READ_BYTES {
            super::media_file_too_large_response(&req.id, size)
        } else {
            super::pdf_response(&req.id, size as usize, &pdf_bytes)
        };
        let notice = if notice == PDF_NO_TEXT && response.data.get("attachments").is_none() {
            "This PDF has no text layer.".into()
        } else {
            notice
        };
        let key = if response.success {
            "content"
        } else {
            "message"
        };
        let previous = response.data[key].as_str().unwrap_or_default();
        response.data[key] = format!("{previous}\n{notice}").into();
        response.data["document_notice"] = notice.into();
        return response;
    }
    match outcome.into_text(&req.id, "read") {
        Ok(text) => {
            let response = render(req, &text, size);
            if let (Some((path, capture)), Some(fingerprint)) = (capture_source, fingerprint) {
                *capture = Some(super::CapturedRead::Document {
                    path: path.to_path_buf(),
                    text,
                    fingerprint,
                });
            }
            response
        }
        Err(response) => response,
    }
}

/// Explain why the original file should be attached instead of showing text.
fn pdf_attachment(outcome: &Outcome) -> Option<String> {
    match outcome {
        Outcome::Error(DocumentError::Protected) | Outcome::Pending => None,
        Outcome::Error(error) => Some(error.to_string()),
        Outcome::Text(text) => {
            // Every page has a numbered marker, including truly blank pages
            // that don't produce a PageWithoutText gap. Markers aren't text.
            let mut markers = text
                .parts
                .iter()
                .filter(|part| part.kind == PartKind::Page)
                .map(|part| part.first_line as usize)
                .peekable();
            let has_text = text.text.lines().enumerate().any(|(index, line)| {
                markers.next_if(|number| *number == index + 1).is_none() && !line.trim().is_empty()
            });
            (!has_text).then(|| PDF_NO_TEXT.into())
        }
    }
}

fn render(req: &RawRequest, doc: &DocumentText, byte_size: u64) -> Response {
    let window = match read_window(req) {
        Ok(window) => window,
        Err(response) => return response,
    };
    let start = window.start as usize;
    if let Some(end) = window.end.filter(|end| *end < start as u64) {
        return super::inverted_range_error(&req.id, start as u64, end);
    }
    let total = doc.text.lines().count();
    if total > 0 && start > total {
        return super::start_past_end_error(&req.id, start as u64, total as u32);
    }
    let requested_end = window
        .end
        .unwrap_or(window.start as u64 + window.limit as u64 - 1);
    let end = (requested_end as usize).min(total);
    let width = end.to_string().len();
    let note = gaps_line(&doc.gaps);
    let heading = document::count_label(doc);
    // Reserve room for the footer, including its paging hint, rather than
    // letting the final reply cut rows after we have reported their range.
    let text_bytes = super::MAX_BYTES.saturating_sub(heading.len() + note.len() + 192);
    let text_lines = crate::tool_output::LINE_LIMIT - 3;
    let mut content = String::new();
    let (mut shown, mut byte_cut, mut clipped) = (0, false, Vec::new());
    for (number, line) in (start..=end).zip(doc.text.lines().skip(start - 1)) {
        let line = document::bounded_label(line, super::MAX_LINE_LENGTH);
        let row = format!("{number:>width$}: {line}\n");
        if content.len() + row.len() > text_bytes {
            byte_cut = true;
            break;
        }
        if shown == text_lines {
            break;
        }
        if matches!(line, std::borrow::Cow::Owned(_)) {
            clipped.push(number);
        }
        content.push_str(&row);
        shown += 1;
    }
    let actual_end = start + shown - 1;
    let cut = actual_end < end;
    let truncated =
        cut || (!super::has_requested_range(req) && actual_end < total) || !clipped.is_empty();
    capture::streamed_text(&clipped, byte_cut, cut && !byte_cut);
    let _ = write!(content, "({heading}, {total} lines of text");
    if shown > 0 && (start != 1 || actual_end != total) {
        let _ = write!(content, " · lines {start}-{actual_end} shown");
    }
    if actual_end < total {
        let _ = write!(content, " · next: startLine {}", actual_end + 1);
    }
    content.push(')');
    content.push_str(&note);
    let first_part = doc
        .parts
        .partition_point(|part| (part.first_line as usize) < start);
    let after_part = doc
        .parts
        .partition_point(|part| part.first_line as usize <= actual_end);
    let parts: Vec<_> = doc.parts[first_part..after_part.max(first_part)]
        .iter()
        .map(|part| json!({"label":part.label, "kind":part.kind, "first_line":part.first_line}))
        .collect();
    Response::success(
        &req.id,
        json!({
            "kind": "document", "format": doc.format, "title": doc.title, "parts": parts, "gaps": doc.gaps,
            "content": content, "total_lines": total, "lines_read": shown, "start_line": start,
            "end_line": actual_end, "truncated": truncated, "complete": !truncated, "byte_size": byte_size,
            "read_output_frozen": true,
        }),
    )
}

fn gaps_line(gaps: &[Gap]) -> String {
    let (shown, omitted) = gaps.split_at(gaps.len().min(5));
    if shown.is_empty() {
        return String::new();
    }
    let mut phrases: Vec<_> = shown.iter().map(gap_phrase).collect();
    if !omitted.is_empty() {
        phrases.push(format!("and {} more", omitted.len()));
    }
    format!("\n(Not in the text: {}.)", phrases.join("; "))
}

fn gap_phrase(gap: &Gap) -> String {
    let place = gap
        .place
        .as_deref()
        .map(|name| document::bounded_label(name, 128).replace(['\n', '\r'], " "));
    if gap.kind == GapKind::PageWithoutText {
        return place.map_or_else(
            || format!("{} pages have no text layer", gap.count),
            |name| format!("{name} has no text layer"),
        );
    }
    if gap.kind == GapKind::TextCut {
        return place.map_or_else(
            || "the text reached its limit".into(),
            |name| format!("the text reached its limit at {name}"),
        );
    }
    let (singular, plural) = match gap.kind {
        GapKind::Picture => ("picture", "pictures"),
        GapKind::Animation => ("animation", "animations"),
        GapKind::Chart => ("chart", "charts"),
        GapKind::EmbeddedObject => ("embedded object", "embedded objects"),
        GapKind::DeletedText => ("tracked deletion", "tracked deletions"),
        GapKind::Attachment => ("attachment", "attachments"),
        GapKind::RowsLeftOut => ("row left out", "rows left out"),
        GapKind::UnreadPart => ("unread part", "unread parts"),
        GapKind::PageWithoutText | GapKind::TextCut => unreachable!(),
    };
    let name = if gap.count == 1 { singular } else { plural };
    match place {
        Some(place) => format!("{} {name} on {place}", gap.count),
        None => format!("{} {name}", gap.count),
    }
}

#[cfg(test)]
mod tests;
