use std::collections::HashSet;
use std::fmt::Write as _;
use std::path::Path;

use aft_documents::{DocumentError, DocumentText, Format, GapKind, PartKind};
use serde_json::json;

use super::super::document::{self, scans, Input, Outcome};
use super::{capture, read_window, RawRequest, ReadWindow, Response, SniffedMedia};

const PDF_NO_TEXT: &str = "This PDF has no text layer, so it's attached as a file.";
const PAGES_WITHOUT_TEXT: &str =
    "The lines asked for are pages without a text layer, so the PDF is attached as a file.";
const SCANS_UNREADABLE: &str =
    "AFT couldn't read the scanned pages asked for, so the PDF is attached as a file.";

pub(super) fn read_with_capture(
    req: &RawRequest,
    root: &Path,
    model_storage: &Path,
    input: Input,
    recognize_scans: bool,
    page_engine: Option<std::path::PathBuf>,
    capture_source: Option<(&Path, &mut Option<super::CapturedRead>)>,
) -> Response {
    let size = input.size;
    let format = input.format;
    let local_scans = recognize_scans && aft_documents::SCANS_SUPPORTED;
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
    let (outcome, scan_notice) = scans::with_budget(|| {
        input.resolve_open(
            root,
            model_storage,
            document::deadline(),
            local_scans,
            req.session(),
            page_engine,
            |doc, _| {
                let Ok(window) = read_window(req) else {
                    return Vec::new();
                };
                let first = u64::from(window.start);
                let last = window.end.unwrap_or(first + u64::from(window.limit) - 1);
                if first > last {
                    return Vec::new();
                }
                doc.scan_open_candidates()
                    .filter(|page| {
                        u64::from(page.first_line) <= last && u64::from(page.last_line) >= first
                    })
                    .map(|page| page.number)
                    .collect()
            },
        )
    });
    if let Some(notice) = (format == Format::Pdf)
        .then(|| {
            let window = read_window(req).ok();
            pdf_attachment(&outcome, window.as_ref(), local_scans, &scan_notice)
        })
        .flatten()
    {
        let damaged = matches!(outcome, Outcome::Error(DocumentError::Damaged { .. }));
        capture::media(SniffedMedia::Pdf, size);
        let mut response = if size > super::MAX_FILE_READ_BYTES {
            super::media_file_too_large_response(&req.id, size)
        } else {
            super::pdf_response(&req.id, size as usize, &pdf_bytes)
        };
        let notice = match notice.as_str() {
            _ if response.data.get("attachments").is_some() => notice,
            PDF_NO_TEXT => "This PDF has no text layer.".into(),
            SCANS_UNREADABLE => "AFT couldn't read the scanned pages asked for.".into(),
            _ => notice,
        };
        let notice = match scan_notice.unavailable_message() {
            Some(reason) => format!("{notice} {reason}"),
            None => notice,
        };
        let key = if response.success {
            "content"
        } else {
            "message"
        };
        if damaged {
            if response.data.get("attachments").is_none() {
                return Response::error(&req.id, "document_unreadable", notice);
            }
            response.data["document_damaged"] = true.into();
        }
        let previous = response.data[key].as_str().unwrap_or_default();
        response.data[key] = format!("{previous}\n{notice}").into();
        scan_notice.append_model(&mut response.data, key);
        response.data["document_notice"] = notice.into();
        return response;
    }
    match outcome.into_text(&req.id, "read") {
        Ok(text) => {
            let mut scan_fields = json!({});
            scan_notice.append(&mut scan_fields, "content", &text);
            let mut scan_fields = scan_fields
                .as_object_mut()
                .map(std::mem::take)
                .unwrap_or_default();
            let note = scan_fields.remove("content");
            let note = note.as_ref().and_then(serde_json::Value::as_str);
            let mut answer = render(
                req,
                &text,
                size,
                local_scans,
                &scan_notice,
                note.map_or(0, str::len),
            );
            if answer.success {
                if let Some(note) = note {
                    scans::append(&mut answer.data, "content", note);
                }
                if let Some(fields) = answer.data.as_object_mut() {
                    fields.extend(scan_fields);
                }
            }
            if let (Some((path, capture)), Some(fingerprint)) = (capture_source, fingerprint) {
                *capture = Some(super::CapturedRead::Document {
                    path: path.to_path_buf(),
                    text,
                    fingerprint,
                });
            }
            answer
        }
        Err(response) => response,
    }
}

/// Explain why the original file should be attached instead of showing text:
/// it has none, or the lines asked for are only scanned pages. A PDF that also
/// has text isn't attached otherwise, because a model pays for every page.
/// Where AFT reads scans itself, only a page that it tried and couldn't read
/// counts: one it hasn't read yet is named, and the next call has its text.
fn pdf_attachment(
    outcome: &Outcome,
    window: Option<&ReadWindow>,
    local_scans: bool,
    scan_notice: &scans::Notice,
) -> Option<String> {
    let text = match outcome {
        Outcome::Error(DocumentError::Protected) | Outcome::Pending => return None,
        Outcome::Error(error) => return Some(error.to_string()),
        Outcome::Text(text) => text,
    };
    // Every page has a numbered marker, including truly blank pages that don't
    // produce a PageWithoutText gap. Markers aren't text.
    let mut markers = text
        .parts
        .iter()
        .filter(|part| part.kind == PartKind::Page)
        .map(|part| part.first_line as usize)
        .peekable();
    let written: Vec<usize> = text
        .text
        .lines()
        .enumerate()
        .filter(|(index, line)| {
            markers.next_if(|number| *number == index + 1).is_none() && !line.trim().is_empty()
        })
        .map(|(index, _)| index + 1)
        .collect();
    if scan_notice.waits() {
        return None;
    }
    let mut unread = scanned_pages(text, local_scans).peekable();
    if written.is_empty() {
        return if unread.peek().is_some() && local_scans {
            Some(SCANS_UNREADABLE.into())
        } else if local_scans && text.scan_candidates().next().is_some() {
            // The pages asked for are blank, and the others can still be read.
            None
        } else {
            Some(PDF_NO_TEXT.into())
        };
    }
    let window = window?;
    let end = window
        .end
        .unwrap_or(window.start as u64 + window.limit as u64 - 1) as usize;
    let (start, end) = scan_notice.range(window.start as usize, end);
    let shows = |line: usize| (start..=end).contains(&line);
    (unread.any(shows) && !written.into_iter().any(shows)).then(|| {
        if local_scans {
            SCANS_UNREADABLE
        } else {
            PAGES_WITHOUT_TEXT
        }
        .into()
    })
}

/// The marker lines of the pages that show something but whose text AFT
/// doesn't have: with `local_scans`, after it tried to read them.
fn scanned_pages(doc: &DocumentText, local_scans: bool) -> impl Iterator<Item = usize> + '_ {
    let kind = if local_scans {
        GapKind::ScanUnreadable
    } else {
        GapKind::PageWithoutText
    };
    let without_text: HashSet<&str> = doc
        .gaps
        .iter()
        .filter(|gap| gap.kind == kind)
        .filter_map(|gap| gap.place.as_deref())
        .collect();
    doc.parts
        .iter()
        .filter(move |part| {
            part.kind == PartKind::Page && without_text.contains(part.label.as_str())
        })
        .map(|part| part.first_line as usize)
}

fn render(
    req: &RawRequest,
    doc: &DocumentText,
    byte_size: u64,
    local_scans: bool,
    scan_notice: &scans::Notice,
    scan_note_bytes: usize,
) -> Response {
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
    let (start, end) = scan_notice.range(start, (requested_end as usize).min(total));
    let end = end.min(total);
    let width = end.to_string().len();
    let mut note = document::gaps_line(&doc.gaps);
    let attachable = super::base64_len(byte_size as usize)
        .is_some_and(|len| len <= super::MAX_INLINE_BASE64_BYTES);
    if let Some(line) = scanned_pages(doc, local_scans)
        .next()
        .filter(|_| attachable)
    {
        let _ = write!(
            note,
            "\n(To see such a page, read only its line, for example startLine {line} and \
             endLine {line}. The PDF is then attached.)"
        );
    }
    let heading = document::count_label(doc);
    // Reserve room for the footer, including its paging hint, rather than
    // letting the final reply cut rows after we have reported their range.
    let text_bytes =
        super::MAX_BYTES.saturating_sub(heading.len() + note.len() + scan_note_bytes + 192);
    let text_lines = crate::tool_output::LINE_LIMIT - 3;
    let mut content = String::new();
    let (mut shown, mut byte_cut, mut clipped) = (0, false, Vec::new());
    let scan_warning_line = scans::first_source_line(doc, start, end);
    for (number, line) in (start..=end).zip(doc.text.lines().skip(start - 1)) {
        let line = document::bounded_label(line, super::MAX_LINE_LENGTH);
        let row = format!("{number:>width$}: {line}\n");
        let warning = scan_warning_line == Some(number);
        let warning_bytes = if warning {
            aft_documents::SCAN_TEXT_WARNING.len() + 1
        } else {
            0
        };
        if content.len() + row.len() + warning_bytes > text_bytes {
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
        if warning {
            let _ = writeln!(content, "{}", aft_documents::SCAN_TEXT_WARNING);
        }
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
    let mut parts: Vec<_> = doc.parts[first_part..after_part.max(first_part)]
        .iter()
        .map(part_row)
        .collect();
    if scan_warning_line.is_some_and(|number| number <= actual_end) {
        // A continuation starting within OCR text should name its origin even
        // when the page's marker isn't part of the window.
        if let Some(page) = doc.parts[..first_part]
            .iter()
            .rfind(|p| p.kind == PartKind::Page)
        {
            if page.source == Some(aft_documents::PartSource::Scan)
                && !doc.parts[first_part..after_part.max(first_part)]
                    .iter()
                    .any(|p| p.kind == PartKind::Page && p.first_line as usize == start)
            {
                parts.insert(0, part_row(page));
            }
        }
    }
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

fn part_row(part: &aft_documents::Part) -> serde_json::Value {
    let mut row = json!({"label":part.label, "kind":part.kind, "first_line":part.first_line});
    if let Some(source) = part.source {
        row["source"] = json!(source);
    }
    row
}

#[cfg(test)]
mod tests;
