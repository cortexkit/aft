use std::collections::{HashMap, HashSet};
use std::time::Instant;

use pdf_oxide::extractors::forms::{field_flags, FieldType, FieldValue, FormExtractor};
use pdf_oxide::extractors::page_labels::{PageLabelExtractor, PageLabelRange};
use pdf_oxide::object::{Object, ObjectRef};
use pdf_oxide::outline::{Destination, OutlineItem};
use pdf_oxide::PdfDocument;

const MAX_BOOKMARKS: usize = 4_096;

#[derive(Default)]
pub(super) struct Labels {
    ranges: Vec<PageLabelRange>,
    current: usize,
}

impl Labels {
    pub(super) fn read(doc: &PdfDocument) -> Self {
        let mut ranges = PageLabelExtractor::extract(doc).unwrap_or_default();
        ranges.sort_by_key(|range| range.start_page);
        Self { ranges, current: 0 }
    }

    pub(super) fn get(&mut self, index: usize) -> String {
        while self
            .ranges
            .get(self.current)
            .is_some_and(|range| range.start_page <= index)
        {
            self.current += 1;
        }
        let number = (index + 1).to_string();
        let label = self
            .current
            .checked_sub(1)
            .map(|pos| self.ranges[pos].format_label(index));
        match label.as_deref().map(str::trim) {
            Some(label) if !label.is_empty() && label != number => {
                format!("page {number} ({})", single_line(label))
            }
            _ => format!("page {number}"),
        }
    }
}

pub(super) struct Heading {
    pub title: String,
    pub key: String,
    pub level: u8,
}

pub(super) fn heading_key(line: &str) -> String {
    line.chars()
        .filter(|ch| !ch.is_whitespace() && *ch != '\u{00ad}')
        .flat_map(char::to_lowercase)
        .collect()
}

pub(super) fn headings(
    doc: &PdfDocument,
    count: u32,
    deadline: Instant,
) -> HashMap<usize, Vec<Heading>> {
    let outline = doc.get_outline().ok().flatten().unwrap_or_default();
    let mut by_page = HashMap::new();
    let mut stack = vec![(1u8, outline.iter())];
    // Bound the number of headings placed in the answer, including outlines
    // with invalid destinations that would otherwise fill the time budget.
    for _ in 0..MAX_BOOKMARKS {
        if Instant::now() >= deadline {
            break;
        }
        let Some((level, item)) = next_heading(&mut stack) else {
            break;
        };
        let page = match &item.dest {
            Some(Destination::PageIndex(page)) => Some(*page),
            Some(Destination::Named(name)) => doc.resolve_named_destination(name).ok().flatten(),
            None => None,
        };
        let title = single_line(&item.title);
        if let Some(page) = page.filter(|&page| page < count as usize && !title.is_empty()) {
            by_page.entry(page).or_insert_with(Vec::new).push(Heading {
                key: heading_key(&title),
                title,
                level,
            });
        }
    }
    by_page
}

fn next_heading<'a>(
    stack: &mut Vec<(u8, std::slice::Iter<'a, OutlineItem>)>,
) -> Option<(u8, &'a OutlineItem)> {
    while let Some((level, siblings)) = stack.last_mut() {
        if let Some(item) = siblings.next() {
            let level = *level;
            stack.push((level.saturating_add(1), item.children.iter()));
            return Some((level, item));
        }
        stack.pop();
    }
    None
}

pub(super) fn title(doc: &PdfDocument) -> Option<String> {
    let info = doc.effective_metadata().ok()?;
    let title = single_line(&info.title?);
    let lower = title.to_lowercase();
    let file_name = lower.rsplit_once('.').is_some_and(|(_, ext)| {
        matches!(
            ext,
            "pdf"
                | "doc"
                | "docx"
                | "docm"
                | "ppt"
                | "pptx"
                | "xls"
                | "xlsx"
                | "odt"
                | "odp"
                | "ods"
                | "tex"
        )
    });
    (!title.is_empty() && !file_name).then_some(title)
}

fn single_line(text: &str) -> String {
    let mut line = String::new();
    for word in text.split_whitespace() {
        if word.chars().all(|ch| ch == '\u{00ad}') {
            continue;
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line.extend(word.chars().filter(|ch| *ch != '\u{00ad}'));
    }
    line
}

#[derive(Default)]
pub(super) struct Forms(HashMap<ObjectRef, (String, String)>);

impl Forms {
    pub(super) fn read(doc: &PdfDocument) -> Self {
        let fields = FormExtractor::extract_fields(doc).unwrap_or_default();
        Self(
            fields
                .into_iter()
                .filter_map(|field| {
                    let reference = field.object_ref?;
                    let name = field
                        .tooltip
                        .as_deref()
                        .filter(|title| !title.trim().is_empty())
                        .unwrap_or(&field.full_name);
                    let name = single_line(name);
                    let value = match field.value {
                        FieldValue::Boolean(true) => "[x]".into(),
                        FieldValue::Name(state) if field.field_type == FieldType::Button => {
                            if state == "Off" {
                                return None;
                            }
                            // Radio buttons have an exported selection; a check box
                            // may also have a nonstandard checked name rather than Yes.
                            if field.flags.unwrap_or_default() & field_flags::RADIO != 0 {
                                state
                            } else {
                                "[x]".into()
                            }
                        }
                        FieldValue::Text(value) | FieldValue::Name(value) => value,
                        FieldValue::Array(values) => values.join(", "),
                        FieldValue::Boolean(false) | FieldValue::None => return None,
                    };
                    let value = single_line(&value);
                    (!name.is_empty() && !value.is_empty()).then_some((reference, (name, value)))
                })
                .collect(),
        )
    }

    pub(super) fn missing(&self, doc: &PdfDocument, page: usize, text: &str) -> Vec<String> {
        if self.0.is_empty() {
            return Vec::new();
        }
        let Some(annotations) = doc
            .get_page(page)
            .ok()
            .and_then(|object| doc.resolve_object(object.as_dict()?.get("Annots")?).ok())
        else {
            return Vec::new();
        };
        let Some(annotations) = annotations.as_array() else {
            return Vec::new();
        };
        let mut seen = HashSet::new();
        let mut lines = Vec::new();
        let text = single_line(text);
        for annotation in annotations {
            if let Some((reference, (name, value))) = self.widget_field(doc, annotation) {
                if seen.insert(reference) && !value_is_present(&text, name, value) {
                    lines.push(format!("{name}: {value}"));
                }
            }
        }
        lines
    }

    fn widget_field(
        &self,
        doc: &PdfDocument,
        object: &Object,
    ) -> Option<(ObjectRef, &(String, String))> {
        let mut reference = object.as_reference();
        let widget = doc.resolve_object(object).ok()?;
        let mut dict = widget.as_dict()?;
        if dict.get("Subtype").and_then(Object::as_name) != Some("Widget") {
            return None;
        }
        let mut parent;
        // A widget can be a merged field or can inherit its field from /Parent.
        for _ in 0..64 {
            if let Some(reference) = reference {
                if let Some(field) = self.0.get(&reference) {
                    return Some((reference, field));
                }
            }
            let value = dict.get("Parent")?;
            reference = value.as_reference();
            parent = doc.resolve_object(value).ok()?;
            dict = parent.as_dict()?;
        }
        None
    }
}

fn value_is_present(text: &str, name: &str, value: &str) -> bool {
    // One checked widget's mark is not evidence that a different widget's
    // value was read. Look for its label beside the mark instead.
    if value == "[x]" {
        return text.contains(&format!("{name} [x]"))
            || text.contains(&format!("[x] {name}"))
            || text.contains(&format!("{name}: [x]"));
    }
    text.match_indices(value).any(|(start, _)| {
        let end = start + value.len();
        !text[..start]
            .chars()
            .next_back()
            .is_some_and(char::is_alphanumeric)
            && !text[end..]
                .chars()
                .next()
                .is_some_and(char::is_alphanumeric)
    })
}
