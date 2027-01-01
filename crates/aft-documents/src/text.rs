use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::Format;

/// The text of one document, with the places of its parts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocumentText {
    pub format: Format,
    pub title: Option<String>,
    /// UTF-8 with `\n` line ends, and Markdown for headings, lists and tables. The
    /// tools count its lines from 1.
    pub text: String,
    /// In the order of the text. A part ends where the next one begins.
    pub parts: Vec<Part>,
    pub gaps: Vec<Gap>,
    /// Longest side of a picture, or of its largest TIFF page, from its header.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub picture_long_side: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Part {
    /// 1 for the first line of the text.
    pub first_line: u32,
    pub kind: PartKind,
    /// What a person calls it: "page 4", "Budget", a heading's words.
    pub label: String,
    /// 1 for the highest. Parts without a hierarchy have 1.
    pub level: u8,
    pub locator: Locator,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<PartSource>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    authored_marker: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PartSource {
    Scan,
}

impl Part {
    pub fn search_place(&self) -> String {
        if self.source == Some(PartSource::Scan) && self.label != "photo" {
            format!("{}, scan", self.label)
        } else {
            self.label.clone()
        }
    }

    /// The authored name inside a part marker, not its generated framing or
    /// detail. Chapter labels copied from a body heading don't need a second hit.
    pub fn marker_label<'a>(&self, line: &'a str) -> Option<&'a str> {
        let prefix = match self.kind {
            PartKind::Sheet => "── sheet ",
            PartKind::Chapter if self.authored_marker => "── ",
            _ => return None,
        };
        if self.label.is_empty() {
            return None;
        }
        let label = line.strip_prefix(prefix)?.get(..self.label.len())?;
        (label == self.label
            || (self.label.contains(['\n', '\r'])
                && label == self.label.replace(['\n', '\r'], " ")))
        .then_some(label)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PartKind {
    Page,
    Heading,
    Sheet,
    Slide,
    Chapter,
    Message,
    Header,
    Footer,
}

/// The place in the file's own terms. Editing a document starts from it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "in", rename_all = "snake_case")]
pub enum Locator {
    Page {
        /// Counted from 1, whatever the page calls itself.
        number: u32,
    },
    /// The `index`th paragraph, from 0, of an entry such as `word/document.xml`.
    Paragraph {
        entry: String,
        index: u32,
    },
    /// The XML entry for a Word header or footer.
    WordPart {
        entry: String,
    },
    /// The first row and column of the sheet's used range, from 1.
    Sheet {
        name: String,
        first_row: u32,
        first_column: u32,
    },
    Slide {
        number: u32,
        entry: String,
    },
    Chapter {
        entry: String,
    },
    /// Where the message begins in the file.
    Message {
        offset: u64,
    },
}

/// Something of the document that isn't in the text.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Gap {
    pub kind: GapKind,
    /// The label of the part it's in, if it has one.
    pub place: Option<String>,
    pub count: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GapKind {
    Picture,
    Chart,
    Animation,
    EmbeddedObject,
    /// Words that tracked changes have deleted.
    DeletedText,
    /// A page that shows something but has no text to take.
    PageWithoutText,
    /// There is ink on the page, but the recogniser couldn't read its text.
    ScanUnreadable,
    /// An email's attachment. Its name and size are in the text.
    Attachment,
    /// Rows that a very long sheet has beyond the ones in the text.
    RowsLeftOut,
    /// Columns that a very wide sheet has beyond the ones in the text.
    ColumnsLeftOut,
    /// A named file or section could not be read; the rest is still present.
    UnreadPart,
    /// The text reached its limit here.
    TextCut,
}

impl GapKind {
    /// Whether words that a person sees in the document are missing here, so
    /// that a search can't find them. A picture or a deleted word isn't that.
    pub fn leaves_out_words(self) -> bool {
        match self {
            Self::PageWithoutText
            | Self::ScanUnreadable
            | Self::RowsLeftOut
            | Self::ColumnsLeftOut
            | Self::UnreadPart
            | Self::TextCut => true,
            Self::Picture
            | Self::Chart
            | Self::Animation
            | Self::EmbeddedObject
            | Self::DeletedText
            | Self::Attachment => false,
        }
    }
}

impl DocumentText {
    pub fn leaves_out_words(&self) -> bool {
        self.gaps.iter().any(|gap| gap.kind.leaves_out_words())
    }
}

/// Collects a document's text line by line and keeps the count of its lines.
pub struct TextBuilder {
    text: String,
    lines: u32,
    limit: usize,
    parts: Vec<Part>,
    gaps: Vec<Gap>,
    gap_indices: HashMap<(GapKind, Option<String>), usize>,
    full: bool,
}

impl TextBuilder {
    pub fn new(limit: usize) -> Self {
        Self {
            text: String::new(),
            lines: 0,
            limit,
            parts: Vec::new(),
            gaps: Vec::new(),
            gap_indices: HashMap::new(),
            full: false,
        }
    }

    /// Begin a new part. Every part but a heading gets a line of its own that names
    /// it, such as `── page 4 ──`; `detail` follows the label there. A heading's
    /// line is written by the reader, as Markdown.
    pub fn begin(
        &mut self,
        kind: PartKind,
        label: impl Into<String>,
        detail: Option<&str>,
        level: u8,
        locator: Locator,
    ) {
        if self.full {
            return;
        }
        let label = crate::normalize::text(&label.into()).into_owned();
        if kind != PartKind::Heading {
            self.space();
        }
        self.parts.push(Part {
            first_line: self.lines + 1,
            kind,
            label: label.clone(),
            level,
            locator,
            source: None,
            authored_marker: false,
        });
        if kind != PartKind::Heading {
            let shown = if kind == PartKind::Sheet {
                format!("sheet {label}")
            } else {
                label
            };
            match detail {
                Some(detail) => self.line(&format!("── {shown}: {detail} ──")),
                None => self.line(&format!("── {shown} ──")),
            };
        }
    }

    pub(crate) fn mark_chapter_label_searchable(&mut self) {
        if let Some(part) = self
            .parts
            .last_mut()
            .filter(|part| part.kind == PartKind::Chapter)
        {
            part.authored_marker = true;
        }
    }

    /// Add one line. Line ends inside `line` become spaces, so that a paragraph,
    /// a cell or a heading always is one line. Returns false once the text is full.
    pub fn line(&mut self, line: &str) -> bool {
        if self.full {
            return false;
        }
        let line = crate::normalize::text(line);
        if self.text.len() + line.len() + 1 > self.limit {
            self.cut();
            return false;
        }
        for (index, piece) in line.split(['\n', '\r']).enumerate() {
            if index > 0 {
                self.text.push(' ');
            }
            self.text.push_str(piece);
        }
        self.text.push('\n');
        self.lines += 1;
        true
    }

    /// An empty line, unless the text begins here or the last line is empty already.
    pub fn space(&mut self) {
        if !self.text.is_empty() && !self.text.ends_with("\n\n") {
            self.line("");
        }
    }

    pub fn gap(&mut self, kind: GapKind, place: Option<String>, count: u32) {
        // A book or presentation may have gaps in many different parts. Keep
        // first-observed order without searching all prior parts for each gap.
        use std::collections::hash_map::Entry;
        let place = place.map(|place| crate::normalize::text(&place).into_owned());
        match self.gap_indices.entry((kind, place)) {
            Entry::Occupied(index) => self.gaps[*index.get()].count += count,
            Entry::Vacant(index) => {
                self.gaps.push(Gap {
                    kind,
                    place: index.key().1.clone(),
                    count,
                });
                index.insert(self.gaps.len() - 1);
            }
        }
    }

    /// Locate a heading on a page's label line when the page has no text lines.
    pub(crate) fn heading_on_previous_line(&mut self, label: String, level: u8, locator: Locator) {
        if !self.full && self.lines != 0 {
            self.parts.push(Part {
                first_line: self.lines,
                kind: PartKind::Heading,
                label,
                level,
                locator,
                source: None,
                authored_marker: false,
            });
        }
    }

    pub fn is_full(&self) -> bool {
        self.full
    }

    pub(crate) fn line_index(&self) -> usize {
        self.lines as usize
    }

    pub(crate) fn remaining(&self) -> usize {
        self.limit - self.text.len()
    }

    pub(crate) fn cut(&mut self) {
        if !self.full {
            self.full = true;
            let place = self.parts.last().map(|part| part.label.clone());
            self.gap(GapKind::TextCut, place, 1);
        }
    }

    pub fn finish(mut self, format: Format, title: Option<String>) -> DocumentText {
        while self.text.ends_with("\n\n") {
            self.text.pop();
        }
        DocumentText {
            picture_long_side: None,
            format,
            title: title
                .map(|title| crate::normalize::text(&title).into_owned())
                .filter(|title| !title.trim().is_empty()),
            text: self.text,
            parts: self.parts,
            gaps: self.gaps,
        }
    }
}

impl DocumentText {
    /// The part that a line stands in, the lowest one if parts are nested.
    pub fn part_at(&self, line: u32) -> Option<&Part> {
        let after = self.parts.partition_point(|part| part.first_line <= line);
        after.checked_sub(1).map(|index| &self.parts[index])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(number: u32) -> Locator {
        Locator::Page { number }
    }

    #[test]
    fn document_text_normalizes_words_and_labels_without_breaking_joined_scripts() {
        let mut builder = TextBuilder::new(1_000);
        builder.begin(PartKind::Page, "Fu\u{308}r", None, 1, page(1));
        builder.line("re\u{ad}\u{200b}new a\u{2060}bc fu\u{308}r a\u{200d}b");
        builder.line("می\u{200c}خواهم क्\u{200d}ष 👩\u{200d}💻");
        let text = builder.finish(Format::Pdf, None);
        assert_eq!(text.parts[0].label, "Für");
        assert_eq!(
            text.text,
            "── Für ──\nrenew abc für ab\nمی\u{200c}خواهم क्\u{200d}ष 👩\u{200d}💻\n"
        );
    }

    #[test]
    fn parts_begin_at_their_line() {
        let mut text = TextBuilder::new(1000);
        text.begin(PartKind::Page, "page 1", None, 1, page(1));
        text.line("one\ntwo");
        text.begin(PartKind::Page, "page 2", Some("Terms"), 1, page(2));
        text.line("three");
        text.space();
        text.space();
        let text = text.finish(Format::Pdf, Some(" ".into()));
        assert_eq!(
            text.text,
            "── page 1 ──\none two\n\n── page 2: Terms ──\nthree\n"
        );
        assert_eq!(text.title, None);
        let label = |line| text.part_at(line).map(|part| part.label.as_str());
        assert_eq!(label(1), Some("page 1"));
        assert_eq!(label(3), Some("page 1"));
        assert_eq!(label(4), Some("page 2"));
        assert_eq!(label(0), None);
    }

    #[test]
    fn a_full_text_stops_and_names_the_place_once() {
        let heading = |index| Locator::Paragraph {
            entry: "word/document.xml".into(),
            index,
        };
        let mut text = TextBuilder::new(8);
        text.begin(PartKind::Heading, "1234", None, 1, heading(0));
        assert!(text.line("1234"));
        assert!(!text.line("5678"));
        text.begin(PartKind::Heading, "x", None, 1, heading(1));
        assert!(!text.line("x"));
        let text = text.finish(Format::Word, None);
        assert_eq!(text.text, "1234\n");
        assert_eq!(text.parts.len(), 1);
        assert_eq!(
            text.gaps,
            [Gap {
                kind: GapKind::TextCut,
                place: Some("1234".into()),
                count: 1
            }]
        );
    }

    #[test]
    fn a_document_text_survives_the_way_between_processes() {
        let mut text = TextBuilder::new(1000);
        text.begin(
            PartKind::Sheet,
            "Budget",
            Some("A2:B2"),
            1,
            Locator::Sheet {
                name: "Budget".into(),
                first_row: 2,
                first_column: 1,
            },
        );
        text.line("| A | B |");
        text.gap(GapKind::Chart, Some("Budget".into()), 1);
        text.gap(GapKind::Chart, Some("Budget".into()), 2);
        let text = text.finish(Format::Excel, None);
        assert_eq!(text.gaps[0].count, 3);
        assert!(text.text.starts_with("── sheet Budget: A2:B2 ──\n"));
        let json = serde_json::to_string(&text).unwrap();
        assert_eq!(serde_json::from_str::<DocumentText>(&json).unwrap(), text);
    }
}
