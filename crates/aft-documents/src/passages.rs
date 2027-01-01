//! Borrowed passages from the same numbered text used by read and grep.

use crate::{DocumentText, Part, PartKind};

const TARGET: usize = 1_400;
const MAX: usize = 2_000;
const MIN_SENTENCE: usize = 1_000;
const UNITS_PER_CHARACTER: usize = 3;

#[derive(Debug)]
pub struct Passage<'a> {
    pub text: &'a str,
    pub first_line: u32,
    pub last_line: u32,
    pub part: Option<&'a Part>,
    /// Outer to inner, without Markdown markers.
    pub headings: Vec<&'a str>,
}

impl<'a> Passage<'a> {
    /// Headings followed by the part label if it is not already a heading.
    pub fn labels(&self) -> impl Iterator<Item = &'a str> + '_ {
        self.headings.iter().copied().chain(
            self.part
                .filter(|part| !matches!(part.kind, PartKind::Header | PartKind::Footer))
                .map(|part| part.label.as_str())
                .filter(|label| !self.headings.contains(label)),
        )
    }
}

/// Corpus totals independent of the query and the document's current name.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct Totals {
    pub passages: usize,
    pub words: usize,
}

pub fn totals(document: &DocumentText) -> Totals {
    let mut totals = Totals::default();
    for_each(document, |passage| {
        totals.passages += 1;
        totals.words += passage
            .text
            .lines()
            .chain(passage.labels())
            .map(crate::fold::word_count)
            .sum::<usize>();
        true
    });
    totals
}

/// Visit passages in source order. The visitor can stop the scan after any
/// passage by returning false. Headings and authored labels are fields unless
/// there is no body to carry them. Standalone headings and table rows stay
/// whole, even if a line exceeds the character ceiling.
pub fn for_each<'a>(document: &'a DocumentText, visit: impl FnMut(Passage<'a>) -> bool) {
    split(&document.text, &document.parts, visit);
}

/// Use the same boundaries and source line numbers for a note that did not
/// need extraction. The supplied text must have LF line endings.
pub fn for_each_note<'a>(text: &'a str, visit: impl FnMut(Passage<'a>) -> bool) {
    split(text, &[], visit);
}

/// A preflight budget, not the serving tokenizer. Dense scripts take more
/// tokens per character; the model still enforces its exact limit.
pub fn estimated_tokens(text: &str) -> usize {
    character_count(text).div_ceil(4 * UNITS_PER_CHARACTER)
}

fn split<'a>(text: &'a str, parts: &'a [Part], mut visit: impl FnMut(Passage<'a>) -> bool) {
    let mut parts = parts.iter().peekable();
    let mut physical = None;
    let mut heading_part = None;
    let mut headings = Vec::<(usize, &str)>::new();
    let mut pending = None;
    let mut alone = None;
    let mut empty_part = None;
    let mut offset = 0;
    for (index, line) in text.split_inclusive('\n').enumerate() {
        let start = offset;
        offset += line.len();
        let line = line.strip_suffix('\n').unwrap_or(line);
        let number = index as u32 + 1;
        let mut synthetic_label = false;
        let mut named_heading = false;
        let md_heading = markdown_heading(line);
        let boundary = md_heading.is_some() || parts.peek().is_some_and(|p| p.first_line == number);
        if boundary {
            if !flush(
                text,
                &mut pending,
                physical.or(heading_part),
                &headings,
                &mut visit,
            ) || !flush(
                text,
                &mut alone,
                physical.or(heading_part),
                // Only the heading on this line gets its own hit; an outer
                // heading isn't a second match on an empty inner heading.
                &[],
                &mut visit,
            ) {
                return;
            }
        }
        while let Some(part) = parts.next_if(|p| p.first_line == number) {
            if part.kind == PartKind::Heading {
                push_heading(&mut headings, usize::from(part.level), &part.label);
                heading_part = Some(part);
                named_heading = true;
            } else {
                if !flush(text, &mut empty_part, physical, &[], &mut visit) {
                    return;
                }
                // PDF bookmarks span physical pages; headings written within a
                // sheet, slide or other part belong only to that part.
                if part.kind != PartKind::Page {
                    headings.clear();
                    heading_part = None;
                }
                physical = Some(part);
                synthetic_label = true;
            }
        }
        if synthetic_label {
            empty_part = physical
                .and_then(|part| part.marker_label(line))
                .map(|label| {
                    let at = start + (label.as_ptr() as usize - line.as_ptr() as usize);
                    Span::single(at, label, number, character_count(label))
                });
            continue;
        }
        if !line.trim().is_empty() {
            empty_part = None;
        }
        if let Some((level, label)) = md_heading {
            if !named_heading {
                push_heading(&mut headings, level, label);
            }
            if !label.is_empty() {
                alone = Some(Span::single(start, line, number, character_count(line)));
            }
            continue;
        }
        if named_heading {
            continue;
        }
        let part = physical.or(heading_part);
        if line.trim().is_empty() {
            if pending
                .as_ref()
                .is_some_and(|span: &Span| span.chars >= MIN_SENTENCE * UNITS_PER_CHARACTER)
                && !flush(text, &mut pending, part, &headings, &mut visit)
            {
                return;
            }
            continue;
        }
        alone = None;
        let chars = character_count(line);
        if pending.as_ref().is_some_and(|span| {
            let joined = span.chars + (start - span.end) * UNITS_PER_CHARACTER + chars;
            joined > MAX * UNITS_PER_CHARACTER
                || (span.chars >= TARGET * UNITS_PER_CHARACTER && chars > 0)
        }) && !flush(text, &mut pending, part, &headings, &mut visit)
        {
            return;
        }
        if chars > MAX * UNITS_PER_CHARACTER && !line.trim_start().starts_with('|') {
            let mut rest = line;
            while !rest.is_empty() {
                let end = prose_cut(rest);
                if !visit(make_passage(&rest[..end], number, number, part, &headings)) {
                    return;
                }
                rest = rest[end..].trim_start();
            }
        } else if let Some(span) = &mut pending {
            span.chars += (start - span.end) * UNITS_PER_CHARACTER + chars;
            span.end = start + line.len();
            span.last = number;
        } else {
            pending = Some(Span::single(start, line, number, chars));
        }
    }
    let part = physical.or(heading_part);
    if flush(text, &mut pending, part, &headings, &mut visit)
        && flush(text, &mut alone, part, &[], &mut visit)
    {
        flush(text, &mut empty_part, physical, &[], &mut visit);
    }
}

struct Span {
    start: usize,
    end: usize,
    first: u32,
    last: u32,
    chars: usize,
}

impl Span {
    fn single(start: usize, line: &str, number: u32, chars: usize) -> Self {
        Self {
            start,
            end: start + line.len(),
            first: number,
            last: number,
            chars,
        }
    }
}

fn flush<'a>(
    text: &'a str,
    pending: &mut Option<Span>,
    part: Option<&'a Part>,
    headings: &[(usize, &'a str)],
    visit: &mut impl FnMut(Passage<'a>) -> bool,
) -> bool {
    pending.take().is_none_or(|span| {
        visit(make_passage(
            &text[span.start..span.end],
            span.first,
            span.last,
            part,
            headings,
        ))
    })
}

fn make_passage<'a>(
    text: &'a str,
    first_line: u32,
    last_line: u32,
    part: Option<&'a Part>,
    headings: &[(usize, &'a str)],
) -> Passage<'a> {
    Passage {
        text,
        first_line,
        last_line,
        part,
        headings: headings.iter().map(|(_, label)| *label).collect(),
    }
}

fn character_count(text: &str) -> usize {
    if text.is_ascii() {
        return text.len() * UNITS_PER_CHARACTER;
    }
    text.chars().map(character_weight).sum()
}

fn character_weight(ch: char) -> usize {
    // At about 1.5 characters per token, Han and kana take eight units;
    // twelve units are a token and ordinary characters take three.
    if !ch.is_ascii() && crate::fold::east_asian(ch) {
        8
    } else {
        UNITS_PER_CHARACTER
    }
}

fn prose_cut(line: &str) -> usize {
    let mut space = None;
    let mut sentence = None;
    let mut previous = ' ';
    let mut count = 0;
    for (offset, ch) in line.char_indices() {
        let next = count + character_weight(ch);
        if next > MAX * UNITS_PER_CHARACTER {
            return sentence.or(space).unwrap_or(offset);
        }
        if ch.is_whitespace() && offset > 0 {
            space = Some(offset);
            if count >= MIN_SENTENCE * UNITS_PER_CHARACTER
                && matches!(previous, '.' | '!' | '?' | '。' | '！' | '？')
            {
                sentence = Some(offset);
            }
        }
        previous = ch;
        count = next;
    }
    line.len()
}

fn push_heading<'a>(headings: &mut Vec<(usize, &'a str)>, level: usize, label: &'a str) {
    while headings
        .last()
        .is_some_and(|(previous, _)| *previous >= level)
    {
        headings.pop();
    }
    headings.push((level, label));
}

fn markdown_heading(line: &str) -> Option<(usize, &str)> {
    let line = line.trim_start();
    let name = line.trim_start_matches('#');
    let level = line.len() - name.len();
    ((1..=6).contains(&level) && name.starts_with(' ')).then_some((level, name.trim()))
}

#[cfg(test)]
mod tests {
    #[test]
    fn document_passages_split_dense_text_without_losing_source_lines() {
        let text = "租".repeat(1600);
        let mut found = String::new();
        super::for_each_note(&text, |passage| {
            assert!(super::estimated_tokens(passage.text) < 512);
            assert_eq!(passage.first_line, 1);
            found.push_str(passage.text);
            true
        });
        assert_eq!(found, text);
    }
    use super::*;
    use crate::{Format, Locator, TextBuilder};

    #[test]
    fn passages_keep_source_lines_and_part_boundaries() {
        let mut builder = TextBuilder::new(1 << 20);
        builder.begin(
            PartKind::Page,
            "page 1",
            None,
            1,
            Locator::Page { number: 1 },
        );
        builder.line("# Contract");
        builder.line("The tenant");
        builder.line("pays the deposit.");
        builder.begin(
            PartKind::Page,
            "page 2",
            None,
            1,
            Locator::Page { number: 2 },
        );
        builder.line("| 1 | Rows are intact |");
        let document = builder.finish(Format::Pdf, None);
        let mut passages = Vec::new();
        for_each(&document, |passage| {
            passages.push(passage);
            true
        });
        assert_eq!(passages.len(), 2);
        assert_eq!((passages[0].first_line, passages[0].last_line), (3, 4));
        assert_eq!(passages[0].headings, ["Contract"]);
        assert_eq!(passages[0].text, "The tenant\npays the deposit.");
        assert_eq!(passages[1].part.unwrap().label, "page 2");
        assert_eq!(passages[1].text, "| 1 | Rows are intact |");
    }

    #[test]
    fn overlong_prose_prefers_sentence_ends_but_table_rows_stay_whole() {
        let start = format!("{} τέλος.", "δοκιμή ".repeat(155));
        let prose = format!("{start} {}", "λέξη ".repeat(250));
        let row = format!("| 4 | {prose} |");
        let mut builder = TextBuilder::new(1 << 20);
        builder.line(&prose);
        builder.line(&row);
        let document = builder.finish(Format::Word, None);
        let mut passages = Vec::new();
        for_each(&document, |passage| {
            passages.push(passage);
            true
        });
        assert_eq!(passages[0].text, start);
        assert_eq!(passages[1].first_line, 1);
        assert!(passages[1].text.chars().count() <= MAX);
        assert_eq!(passages[2].first_line, 2);
        assert_eq!(passages[2].text, row);
    }
}
