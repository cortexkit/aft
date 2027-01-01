use std::collections::{BTreeMap, HashMap, HashSet};

use pdf_oxide::content::operators::{Operator, TextElement};
use pdf_oxide::content::parser::parse_content_stream;
use pdf_oxide::extractors::warnings::WarningCategory;
use pdf_oxide::pipeline::page_reading_order;
use pdf_oxide::PdfDocument;

use super::metadata::{heading_key, Forms, Heading};
use crate::{Locator, PartKind, TextBuilder};

pub(super) enum Error {
    Budget,
    Unreadable,
}

pub(super) struct Page {
    pub lines: Vec<String>,
    pub without_text: bool,
}

pub(super) fn read(
    doc: &PdfDocument,
    index: usize,
    forms: &Forms,
    remaining: &mut u64,
    unreadable: &mut HashSet<usize>,
) -> Result<Page, Error> {
    let data = doc
        .get_page_content_data(index)
        .map_err(|_| Error::Unreadable)?;
    #[cfg(test)]
    assert!(
        !data.starts_with(b"% Synthetic parser panic\n"),
        "synthetic parser panic"
    );
    // This is the cumulative budget for page content AFT requests. The library
    // reads fonts, object streams and other resources behind its own API; its
    // per-stream cap and AFT's process limits cover those allocations instead.
    *remaining = remaining
        .checked_sub(data.len() as u64)
        .ok_or(Error::Budget)?;
    record_unreadable(doc, unreadable);
    if unreadable.remove(&index) {
        return Err(Error::Unreadable);
    }
    let text = doc.extract_text(index);
    record_unreadable(doc, unreadable);
    if unreadable.remove(&index) {
        return Err(Error::Unreadable);
    }
    let mut text = text.map_err(|_| Error::Unreadable)?;
    let decoded = decodable(&text);
    let mut lines = if decoded {
        repair_line_seams(doc, index, &mut text);
        join_lines(&text)
    } else {
        Vec::new()
    };
    lines.extend(forms.missing(doc, index, if decoded { &text } else { "" }));
    let without_text = lines.is_empty() && (has_bad_letters(&text) || shows_something(&data)?);
    Ok(Page {
        lines,
        without_text,
    })
}

fn record_unreadable(doc: &PdfDocument, unreadable: &mut HashSet<usize>) {
    // The parser can return partial bytes for a damaged /Contents array. A
    // missing span can change the drawing state, so do not present the rest
    // as complete. Extraction can read ahead; keep warnings for those pages.
    for warning in doc.take_structured_warnings() {
        if warning.category == WarningCategory::SpecViolation
            && (warning.spec_section == Some("7.8.2")
                && warning.message.starts_with("a /Contents array element ")
                || warning.spec_section == Some("7.3.8.2")
                    && warning
                        .message
                        .contains("'s content stream could not be decoded"))
        {
            unreadable.extend(warning.page);
        }
    }
}

fn repair_line_seams(doc: &PdfDocument, index: usize, text: &mut String) {
    // The text API can fuse a phrase such as "Vor- und Nachteile". Restore
    // its boundary only when the page geometry shows the runs on adjacent
    // lines and the exact joined token is in the text.
    let Ok(spans) = doc.extract_visible_spans(index) else {
        return;
    };
    if !spans
        .iter()
        .any(|span| split_hyphen(span.text.trim_end()).is_some())
    {
        return;
    }
    let Ok(ordered) = page_reading_order(doc, index) else {
        return;
    };
    for pair in ordered.windows(2) {
        let (left, right) = (&pair[0].span, &pair[1].span);
        let em = left.font_size.max(right.font_size).max(1.0);
        let gap = (left.bbox.y - right.bbox.y).abs();
        if !(em * 0.5..=em * 2.5).contains(&gap) || (left.bbox.x - right.bbox.x).abs() > em * 40.0 {
            continue;
        }
        let Some(stem) =
            split_hyphen(left.text.trim_end()).and_then(|line| line.split_whitespace().next_back())
        else {
            continue;
        };
        let stem = stem.trim_start_matches(|ch: char| !ch.is_alphabetic());
        let Some(word) = right.text.split_whitespace().next() else {
            continue;
        };
        let joining = word.trim_end_matches(|ch: char| !ch.is_alphabetic() && !is_mark(ch));
        if stem.is_empty() || !joining.chars().next().is_some_and(char::is_lowercase) {
            continue;
        }
        if joining_word(joining) {
            let restored = format!("{stem}-\n{joining}");
            for hyphen in ["", "-"] {
                if replace_unique_word(text, &format!("{stem}{hyphen}{joining}"), &restored) {
                    break;
                }
            }
        } else {
            // Some pages have their physical line break flattened to a space
            // without closing the hyphen. The positioned runs still show it.
            replace_unique_word(
                text,
                &format!("{stem}- {joining}"),
                &format!("{stem}{joining}"),
            );
        }
    }
}

fn replace_unique_word(text: &mut String, before: &str, after: &str) -> bool {
    let mut occurrences = text.match_indices(before).filter_map(|(start, _)| {
        let end = start + before.len();
        let word_character = |ch: char| ch.is_alphanumeric() || is_mark(ch);
        (!text[..start].ends_with(word_character) && !text[end..].starts_with(word_character))
            .then_some(start..end)
    });
    // Leave ambiguous repetitions alone rather than rewriting a legitimate
    // occurrence of the same word elsewhere on the page.
    if let Some(range) = occurrences.next() {
        if occurrences.next().is_none() {
            text.replace_range(range, after);
            return true;
        }
    }
    false
}

fn bad_letter(ch: char) -> bool {
    matches!(ch, '\u{fffd}' | '\u{e000}'..='\u{f8ff}' | '\u{f0000}'..='\u{ffffd}' | '\u{100000}'..='\u{10fffd}')
        || ch.is_control()
}

fn has_bad_letters(text: &str) -> bool {
    text.chars().any(|ch| !ch.is_whitespace() && bad_letter(ch))
}

fn decodable(text: &str) -> bool {
    let (mut good, mut bad) = (0, 0);
    for ch in text
        .chars()
        .filter(|ch| !ch.is_whitespace() && *ch != '\u{00ad}')
    {
        if bad_letter(ch) {
            bad += 1;
        } else {
            good += 1;
        }
    }
    good > 0 && good >= bad
}

fn shows_something(bytes: &[u8]) -> Result<bool, Error> {
    let operators = parse_content_stream(bytes).map_err(|_| Error::Unreadable)?;
    let mut stack = Vec::new();
    let (mut white_fill, mut white_stroke) = (false, false);
    Ok(operators.iter().any(|op| match op {
        // A producer can paint a white paper background on a blank page.
        Operator::SaveState => {
            stack.push((white_fill, white_stroke));
            false
        }
        Operator::RestoreState => {
            if let Some(colors) = stack.pop() {
                (white_fill, white_stroke) = colors;
            }
            false
        }
        Operator::SetFillGray { gray } => {
            white_fill = *gray == 1.0;
            false
        }
        Operator::SetStrokeGray { gray } => {
            white_stroke = *gray == 1.0;
            false
        }
        Operator::SetFillRgb { r, g, b } => {
            white_fill = [*r, *g, *b] == [1.0; 3];
            false
        }
        Operator::SetStrokeRgb { r, g, b } => {
            white_stroke = [*r, *g, *b] == [1.0; 3];
            false
        }
        Operator::SetFillCmyk { c, m, y, k } => {
            white_fill = [*c, *m, *y, *k] == [0.0; 4];
            false
        }
        Operator::SetStrokeCmyk { c, m, y, k } => {
            white_stroke = [*c, *m, *y, *k] == [0.0; 4];
            false
        }
        Operator::SetFillColorSpace { .. }
        | Operator::SetFillColor { .. }
        | Operator::SetFillColorN { .. } => {
            white_fill = false;
            false
        }
        Operator::SetStrokeColorSpace { .. }
        | Operator::SetStrokeColor { .. }
        | Operator::SetStrokeColorN { .. } => {
            white_stroke = false;
            false
        }
        // Check the paint instructions, not just whether the page declares an
        // image resource or contains graphics setup commands such as q/Q.
        Operator::Do { .. } | Operator::InlineImage { .. } | Operator::PaintShading { .. } => true,
        Operator::Stroke | Operator::CloseAndStroke => !white_stroke,
        Operator::Fill | Operator::FillEvenOdd => !white_fill,
        Operator::FillStroke
        | Operator::FillStrokeEvenOdd
        | Operator::CloseFillStroke
        | Operator::CloseFillStrokeEvenOdd => !white_fill || !white_stroke,
        op => paints_text(op),
    }))
}

fn paints_text(op: &Operator) -> bool {
    let has_text = |text: &[u8]| text.iter().any(|byte| !byte.is_ascii_whitespace());
    match op {
        Operator::Tj { text } | Operator::Quote { text } | Operator::DoubleQuote { text, .. } => {
            has_text(text)
        }
        Operator::TJ { array } => array
            .iter()
            .any(|entry| matches!(entry, TextElement::String(text) if has_text(text))),
        _ => false,
    }
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub(super) fn has_text_operators(bytes: &[u8]) -> Result<bool, Error> {
    let operators = parse_content_stream(bytes).map_err(|_| Error::Unreadable)?;
    Ok(operators.iter().any(paints_text))
}

fn join_lines(text: &str) -> Vec<String> {
    let text = text.trim_matches(|ch| matches!(ch, '\r' | '\n' | ' ' | '\t'));
    let mut lines = Vec::<String>::new();
    let mut previous: Option<(usize, usize)> = None;
    for source in text.lines() {
        let line = source.replace('\u{00ad}', "");
        let first = line.trim_start();
        if let Some((index, end)) = previous {
            let word_end = first
                .find(|ch: char| !ch.is_alphabetic() && !is_mark(ch))
                .unwrap_or(first.len());
            let word = &first[..word_end];
            if word.chars().next().is_some_and(char::is_lowercase) && !joining_word(word) {
                let token_end = first.find(char::is_whitespace).unwrap_or(first.len());
                let joined = &mut lines[index];
                joined.replace_range(end.., "");
                joined.push_str(&first[..token_end]);
                if token_end == first.len() {
                    previous = join_position(joined, source, index);
                    continue;
                }
                lines.push(first[token_end..].trim_start().to_owned());
            } else {
                lines.push(line);
            }
        } else {
            lines.push(line);
        }
        previous = join_position(lines.last().unwrap(), source, lines.len() - 1);
    }
    lines
}

fn join_position(line: &str, source: &str, index: usize) -> Option<(usize, usize)> {
    let line = line.trim_end();
    let stem = if source.trim_end().ends_with('\u{00ad}') {
        Some(line)
    } else {
        split_hyphen(line)
    }?;
    stem.ends_with(|ch: char| ch.is_alphabetic() || is_mark(ch))
        .then_some((index, stem.len()))
}

fn split_hyphen(line: &str) -> Option<&str> {
    line.strip_suffix(['-', '\u{2010}'])
}

fn is_mark(ch: char) -> bool {
    // Combining marks commonly used in decomposed Latin and Greek words.
    matches!(ch, '\u{0300}'..='\u{036f}' | '\u{1ab0}'..='\u{1aff}' | '\u{1dc0}'..='\u{1dff}')
}

fn joining_word(word: &str) -> bool {
    matches!(
        word,
        "und"
            | "oder"
            | "bzw"
            | "or"
            | "and"
            | "et"
            | "ou"
            | "y"
            | "o"
            | "ve"
            | "veya"
            | "ή"
            | "η\u{301}"
            | "και"
    )
}

#[cfg(test)]
#[test]
fn pdf_removes_soft_hyphens_and_keeps_joining_words_and_punctuation() {
    assert_eq!(
        join_lines("Verwirk-\nlichung, der Idee\nÜber\u{00ad}\ntragung\nbe\u{00ad}kannt\nEin-\noder Ausgang\nδοκι-\nη\u{301} έξοδος"),
        ["Verwirklichung,", "der Idee", "Übertragung", "bekannt", "Ein-", "oder Ausgang", "δοκι-", "η\u{301} έξοδος"],
    );
}

pub(super) fn write(
    lines: Vec<String>,
    headings: Vec<Heading>,
    locator: Locator,
    out: &mut TextBuilder,
) {
    let mut first_match = HashMap::new();
    if !headings.is_empty() {
        let keys: std::collections::HashSet<_> = headings
            .iter()
            .map(|heading| heading.key.as_str())
            .collect();
        for (index, line) in lines.iter().enumerate() {
            let key = heading_key(line);
            if keys.contains(key.as_str()) {
                first_match.entry(key).or_insert(index);
            }
        }
    }
    let mut on_line = BTreeMap::<_, Vec<_>>::new();
    for heading in headings {
        let target = first_match.get(&heading.key);
        on_line
            .entry(target.copied().unwrap_or(0))
            .or_default()
            .push((heading, target.is_some()));
    }
    if lines.is_empty() {
        for (heading, _) in on_line.into_values().flatten() {
            out.heading_on_previous_line(heading.title, heading.level, locator.clone());
        }
        return;
    }
    for (index, line) in lines.into_iter().enumerate() {
        let mut heading_level = None;
        for (heading, matched) in on_line.remove(&index).into_iter().flatten() {
            out.begin(
                PartKind::Heading,
                heading.title,
                None,
                heading.level,
                locator.clone(),
            );
            if matched && heading_level.is_none() {
                heading_level = Some(heading.level);
            }
        }
        let written = if let Some(level) = heading_level {
            out.line(&format!(
                "{} {}",
                "#".repeat(usize::from(level.min(6))),
                line.trim()
            ))
        } else {
            out.line(&line)
        };
        if !written {
            break;
        }
    }
}
