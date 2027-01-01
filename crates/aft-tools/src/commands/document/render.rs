use std::borrow::Cow;
use std::collections::HashSet;
use std::path::Path;

use aft_documents::{DocumentText, Format, Gap, GapKind, Locator, Part, PartKind, PartSource};
use serde::Serialize;
use serde_json::json;

use super::{cells, Outcome};
use crate::protocol::Response;

pub(in crate::commands) fn format_name(format: Format) -> &'static str {
    match format {
        Format::Word => "Word",
        Format::Excel | Format::OldExcel => "Excel",
        Format::OpenSheet => "OpenDocument spreadsheet",
        Format::OpenText => "OpenDocument text",
        Format::OpenPresentation => "OpenDocument presentation",
        Format::PowerPoint => "PowerPoint",
        Format::Epub => "EPUB",
        Format::Email => "Email",
        Format::Mailbox => "Mailbox",
        Format::Pdf => "PDF",
        Format::Jpeg | Format::Png | Format::Webp | Format::Tiff => "Picture",
        #[cfg(target_os = "macos")]
        Format::Heic => "Picture",
        Format::Unsupported(_) => "Unsupported document",
    }
}

fn main_part(format: Format) -> (PartKind, &'static str) {
    match format {
        Format::Word | Format::OpenText => (PartKind::Heading, "heading"),
        Format::Excel | Format::OldExcel | Format::OpenSheet => (PartKind::Sheet, "sheet"),
        Format::PowerPoint | Format::OpenPresentation => (PartKind::Slide, "slide"),
        Format::Epub => (PartKind::Chapter, "chapter"),
        Format::Email | Format::Mailbox => (PartKind::Message, "message"),
        Format::Pdf | Format::Jpeg | Format::Png | Format::Webp | Format::Tiff => {
            (PartKind::Page, "page")
        }
        #[cfg(target_os = "macos")]
        Format::Heic => (PartKind::Page, "page"),
        Format::Unsupported(_) => (PartKind::Heading, "heading"),
    }
}

#[derive(Clone, Debug, Serialize)]
pub(in crate::commands) struct Summary {
    pub format: Format,
    pub title: Option<String>,
    pub parts: Option<usize>,
}

impl Summary {
    pub fn from_outcome(format: Format, outcome: Outcome) -> Self {
        match outcome {
            Outcome::Text(doc) => Self::of(&doc),
            _ => Self {
                format,
                title: None,
                parts: None,
            },
        }
    }

    fn of(doc: &DocumentText) -> Self {
        let (kind, _) = main_part(doc.format);
        Self {
            format: doc.format,
            title: doc
                .title
                .as_deref()
                .map(|title| bounded_label(title, 256).replace(['\n', '\r'], " ")),
            parts: Some(doc.parts.iter().filter(|part| part.kind == kind).count()),
        }
    }

    pub fn label(&self) -> String {
        let format = format_name(self.format);
        let (_, noun) = main_part(self.format);
        let Some(count) = self.parts else {
            return format.to_owned();
        };
        let plural = if count == 1 { "" } else { "s" };
        format!("{format}, {count} {noun}{plural}")
    }
}

pub(in crate::commands) fn count_label(doc: &DocumentText) -> String {
    Summary::of(doc).label()
}

pub(in crate::commands) fn bounded_label(text: &str, bytes: usize) -> Cow<'_, str> {
    if text.len() <= bytes {
        Cow::Borrowed(text)
    } else {
        Cow::Owned(format!(
            "{}…",
            &text[..text.floor_char_boundary(bytes.saturating_sub(3))]
        ))
    }
}

/// What a person sees in the document and the text doesn't have, as a line of its
/// own, or nothing.
pub(in crate::commands) fn gaps_line(gaps: &[Gap]) -> String {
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
        .map(|name| bounded_label(name, 128).replace(['\n', '\r'], " "));
    if gap.kind == GapKind::PageWithoutText {
        return place.map_or_else(
            || format!("{} pages have no text layer", gap.count),
            |name| format!("{name} has no text layer"),
        );
    }
    if gap.kind == GapKind::ScanUnreadable {
        return place.map_or_else(
            || format!("AFT couldn't read {} scanned pages", gap.count),
            |name| format!("AFT couldn't read the scan on {name}"),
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
        GapKind::ColumnsLeftOut => ("column left out", "columns left out"),
        GapKind::UnreadPart => ("unread part", "unread parts"),
        GapKind::PageWithoutText | GapKind::ScanUnreadable | GapKind::TextCut => unreachable!(),
    };
    let name = if gap.count == 1 { singular } else { plural };
    match place {
        Some(place) => format!("{} {name} on {place}", gap.count),
        None => format!("{} {name}", gap.count),
    }
}

/// A heading includes its subheadings, and a page includes any bookmarks
/// placed in it. A new page, sheet, slide, chapter or message ends either.
pub(in crate::commands) fn part_end(doc: &DocumentText, index: usize, total: usize) -> usize {
    let part = &doc.parts[index];
    doc.parts[index + 1..]
        .iter()
        .find(|next| {
            next.kind != PartKind::Heading
                || (part.kind == PartKind::Heading && next.level <= part.level)
        })
        .map_or(total, |next| {
            total.min(next.first_line.saturating_sub(1) as usize)
        })
}

pub(super) fn marker_detail<'a>(part: &Part, line: &'a str) -> Option<&'a str> {
    let line = line.strip_prefix("── ")?.strip_suffix(" ──")?;
    let line = if part.kind == PartKind::Sheet {
        line.strip_prefix("sheet ")?
    } else {
        line
    };
    line.strip_prefix(&part.label)?.strip_prefix(": ")
}

pub(in crate::commands) fn outline(
    doc: &DocumentText,
    file: &str,
    path: &Path,
    local_scans: bool,
) -> serde_json::Value {
    let summary = Summary::of(doc);
    let mut title = summary.label();
    if let Some(name) = &summary.title {
        title.push_str(&format!(" · {name}"));
    }
    let mut text = format!("{file}  {title}");
    let mut shown = Vec::new();
    let total = doc.text.lines().count();
    let mut lines = doc.text.lines().enumerate().peekable();
    let pending: HashSet<_> = if local_scans {
        doc.scan_candidates()
            .map(|candidate| candidate.label)
            .collect()
    } else {
        HashSet::new()
    };
    for (index, part) in doc.parts.iter().enumerate() {
        let start = part.first_line as usize;
        let end = part_end(doc, index, total);
        if start > end {
            continue;
        }
        while lines.peek().is_some_and(|(offset, _)| offset + 1 < start) {
            lines.next();
        }
        let detail = lines.peek().and_then(|(_, line)| marker_detail(part, line));
        let header_line = (part.kind == PartKind::Sheet)
            .then(|| {
                let mut next = lines.clone();
                next.next();
                next.peek()
                    .filter(|(_, row)| cells::is_header(row))
                    .map(|(index, _)| index + 1)
            })
            .flatten();
        let indent = "  ".repeat(usize::from(part.level.max(1)));
        let label = bounded_label(&part.label, 256);
        let detail_text = detail
            .map(|detail| format!("  {}", bounded_label(detail, 256)))
            .unwrap_or_default();
        let header_text = header_line
            .map(|header| format!(" · header line {header}"))
            .unwrap_or_default();
        let scan = if part.source == Some(PartSource::Scan) {
            " (scan)"
        } else if part.kind == PartKind::Page && pending.contains(part.label.as_str()) {
            " (scan not read)"
        } else {
            ""
        };
        let row = format!("\n{indent}{label}{scan}{detail_text}  lines {start}-{end}{header_text}");
        if text.len() + row.len() > crate::tool_output::LIST_BODY_BYTES
            || shown.len() == crate::tool_output::LIST_BODY_LINES
        {
            break;
        }
        text.push_str(&row);
        let mut row = json!({"label":part.label,"kind":part.kind,"level":part.level,"first_line":start,"end_line":end,"detail":detail,"header_line":header_line});
        if let Some(source) = part.source {
            row["source"] = json!(source);
        }
        shown.push(row);
    }
    let complete = shown.len() == doc.parts.len();
    if !complete {
        text.push_str(&format!(
            "\n(Showing {} of {} parts.)",
            shown.len(),
            doc.parts.len()
        ));
    }
    text.push_str(&gaps_line(&doc.gaps));
    json!({
        "text":text, "kind":"document", "format":doc.format, "title":doc.title,
        "parts":shown, "gaps":doc.gaps, "complete":complete, "content_files":[path],
    })
}

fn labels_match(part: &Part, selector: &str) -> bool {
    let selector = selector.trim_start_matches('#').trim();
    part.label == selector
        || part.label.eq_ignore_ascii_case(selector)
        || match &part.locator {
            Locator::Page { number } if part.kind == PartKind::Page => {
                selector.parse::<u32>() == Ok(*number)
                    || numbered(selector, "page ") == Some(*number)
            }
            Locator::Slide { number, .. } => numbered(selector, "slide ") == Some(*number),
            Locator::Sheet { name, .. } => name.eq_ignore_ascii_case(selector),
            _ => false,
        }
}

fn numbered(selector: &str, prefix: &str) -> Option<u32> {
    selector
        .to_ascii_lowercase()
        .strip_prefix(prefix)?
        .trim()
        .parse()
        .ok()
}

fn pages(doc: &DocumentText, selector: &str, total: usize) -> Option<(usize, usize)> {
    let lower = selector.to_ascii_lowercase();
    let (a, b) = lower.strip_prefix("pages ")?.split_once('-')?;
    let first = a.trim().parse::<u32>().ok()?;
    let last = b.trim().parse::<u32>().ok()?;
    let page = |n| {
        doc.parts.iter().position(|part| {
            part.kind == PartKind::Page && part.locator == Locator::Page { number: n }
        })
    };
    let start = doc.parts.get(page(first)?)?.first_line as usize;
    let end = part_end(doc, page(last)?, total);
    (first <= last && start <= end).then_some((start, end))
}

pub(in crate::commands) fn zoom(
    id: &str,
    doc: &DocumentText,
    path: &Path,
    selector: &str,
) -> Response {
    let total = doc.text.lines().count();
    if let Some((sheet, range)) = selector.rsplit_once('!') {
        if let Some((index, part)) = doc
            .parts
            .iter()
            .enumerate()
            .find(|(_, part)| part.kind == PartKind::Sheet && labels_match(part, sheet))
        {
            return cells::zoom(id, doc, path, part, part_end(doc, index, total), range);
        }
    }
    let Some((label, start, end)) = zoom_range(doc, selector, total) else {
        let labels: Vec<_> = doc
            .parts
            .iter()
            .map(|p| bounded_label(&p.label, 100).into_owned())
            .collect();
        let query = selector
            .rsplit_once('!')
            .map_or(selector, |(sheet, _)| sheet);
        let nearest =
            super::super::zoom::suggest_close_symbols(&bounded_label(query, 100), &labels, 5);
        let hint = if nearest.is_empty() {
            String::new()
        } else {
            format!(" — nearest: [{}]", nearest.join(", "))
        };
        return Response::error(
            id,
            "symbol_not_found",
            format!("Document part '{selector}' not found{hint}"),
        );
    };
    zoom_lines(id, doc, path, label, start, end)
}

pub(in crate::commands) fn zoom_range<'a>(
    doc: &'a DocumentText,
    selector: &'a str,
    total: usize,
) -> Option<(&'a str, usize, usize)> {
    doc.parts
        .iter()
        .enumerate()
        .find(|(_, part)| labels_match(part, selector))
        .map(|(index, part)| {
            (
                part.label.as_str(),
                part.first_line as usize,
                part_end(doc, index, total),
            )
        })
        .or_else(|| pages(doc, selector, total).map(|(start, end)| (selector, start, end)))
        .filter(|(_, start, end)| *start <= *end)
}

pub(in crate::commands) fn zoom_lines(
    id: &str,
    doc: &DocumentText,
    path: &Path,
    label: &str,
    start: usize,
    end: usize,
) -> Response {
    let mut content = String::new();
    let mut shown_end = start.saturating_sub(1);
    let gutter = end.to_string().len() + 2;
    for (number, line) in (start..=end).zip(doc.text.lines().skip(start.saturating_sub(1))) {
        let line = bounded_label(line, 2000);
        if content.len() + line.len() + (number - start + 1) * gutter
            > crate::tool_output::LIST_BODY_BYTES
            || number - start == crate::tool_output::LIST_BODY_LINES
        {
            break;
        }
        content.push_str(&line);
        content.push('\n');
        shown_end = number;
    }
    let mut response = Response::success(
        id,
        json!({
            "kind":"document", "format":doc.format, "name":label, "content":content,
            "range":{"start_line":start,"end_line":shown_end},
            "content_files":[path], "complete":shown_end == end,
        }),
    );
    if let Some(line) = super::scans::first_source_line(doc, start, shown_end) {
        response.data["source"] = json!(PartSource::Scan);
        response.data["document_scan_warning_line"] = json!(line);
    }
    let mut notices = Vec::new();
    if shown_end < end {
        notices.push(format!("Showing only lines {start}-{shown_end} of {start}-{end}. Use read with startLine {} to continue.", shown_end + 1));
    }
    // Only what is missing in the part that was asked for.
    let places: HashSet<&str> = doc
        .parts
        .iter()
        .filter(|part| (start..=end).contains(&(part.first_line as usize)))
        .map(|part| part.label.as_str())
        .collect();
    let gaps: Vec<_> = doc
        .gaps
        .iter()
        .filter(|gap| {
            gap.place
                .as_deref()
                .is_some_and(|place| places.contains(place))
        })
        .cloned()
        .collect();
    if !gaps.is_empty() {
        notices.push(gaps_line(&gaps).trim_start().to_owned());
        response.data["gaps"] = json!(gaps);
    }
    if !notices.is_empty() {
        response.data["document_notice"] = notices.join("\n").into();
    }
    response
}
