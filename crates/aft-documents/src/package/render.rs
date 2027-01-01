use std::ops::Range;

use crate::{EditRefusal, TextBuilder};

use super::Span;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum RunKind {
    Text,
    Tab,
    Break,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) enum Origin {
    Run {
        span: Span,
        offset: usize,
        len: usize,
        kind: RunKind,
        blocked: Option<EditRefusal>,
    },
    Mark(EditRefusal),
    List {
        id: u32,
        level: u8,
        numbered: bool,
    },
    Note {
        footnote: bool,
        id: String,
        prefix: bool,
    },
}

#[derive(Clone, Debug)]
pub(crate) struct Piece {
    pub display: Range<usize>,
    pub origin: Origin,
}

/// A pending line, including any expansion from Markdown markup or repeated
/// references. It may be discarded, but must never outgrow the output limit.
pub(crate) struct Line {
    text: String,
    limit: usize,
    cut: bool,
    pieces: Option<Vec<Piece>>,
}

impl Line {
    pub(crate) fn new(limit: usize) -> Self {
        Self {
            text: String::new(),
            limit,
            cut: false,
            pieces: None,
        }
    }

    pub(crate) fn positioned(limit: usize, record: bool) -> Self {
        Self {
            pieces: record.then(Vec::new),
            ..Self::new(limit)
        }
    }

    pub(crate) fn recording(&self) -> bool {
        self.pieces.is_some()
    }

    pub(crate) fn mark_from(&mut self, start: usize, origin: Origin) {
        if let Some(pieces) = &mut self.pieces {
            if start != self.text.len() {
                while pieces
                    .last()
                    .is_some_and(|piece| piece.display.start >= start)
                {
                    pieces.pop();
                }
                pieces.push(Piece {
                    display: start..self.text.len(),
                    origin,
                });
            }
        }
    }

    pub(crate) fn into_pieces(self) -> Vec<Piece> {
        let Some(pieces) = self.pieces else {
            return Vec::new();
        };
        let mut normalized = crate::normalize::text(&self.text);
        if normalized.contains(['\n', '\r']) {
            normalized = normalized.replace(['\n', '\r'], " ").into();
        }
        if normalized == self.text {
            return pieces;
        }
        remap(&self.text, &normalized, &pieces)
    }

    pub(crate) fn push(&mut self, text: &str) {
        self.push_mark(text, EditRefusal::GeneratedText);
    }

    pub(crate) fn push_mark(&mut self, text: &str, reason: EditRefusal) {
        self.push_origin(text, Origin::Mark(reason));
    }

    pub(crate) fn push_origin(&mut self, text: &str, origin: Origin) {
        if !self.cut && text.len() <= self.limit - self.text.len() {
            let start = self.text.len();
            self.text.push_str(text);
            if let Some(pieces) = &mut self.pieces {
                if !text.is_empty() {
                    pieces.push(Piece {
                        display: start..self.text.len(),
                        origin,
                    });
                }
            }
        } else {
            self.cut = true;
        }
    }

    pub(crate) fn character(&mut self, ch: char) {
        self.push(ch.encode_utf8(&mut [0; 4]));
    }

    pub(crate) fn cell(&mut self, text: &str) {
        for ch in text.chars() {
            if self.cut {
                break;
            }
            match ch {
                '|' => self.push("\\|"),
                '\n' | '\r' => self.push("<br>"),
                _ => self.character(ch),
            }
        }
    }

    pub(crate) fn text(&self) -> &str {
        &self.text
    }

    pub(crate) fn is_cut(&self) -> bool {
        self.cut
    }

    pub(crate) fn remaining(&self) -> usize {
        self.limit - self.text.len()
    }

    pub(crate) fn append(&mut self, other: &Self) {
        if self.recording() && other.recording() {
            self.append_slice(other, 0..other.text.len());
        } else {
            self.push(other.text());
        }
        self.cut |= other.cut;
    }

    pub(crate) fn append_slice(&mut self, other: &Self, slice: Range<usize>) {
        if let Some(pieces) = &other.pieces {
            let first = pieces.partition_point(|piece| piece.display.end <= slice.start);
            for piece in &pieces[first..] {
                if piece.display.start >= slice.end {
                    break;
                }
                let part = piece.display.start.max(slice.start)..piece.display.end.min(slice.end);
                if part.start < part.end {
                    self.push_origin(&other.text[part.clone()], piece.clipped(part));
                }
            }
        } else {
            self.push(&other.text[slice]);
        }
    }

    pub(crate) fn escape_into(
        &mut self,
        other: &Self,
        escape: impl Fn(char) -> Option<&'static str>,
    ) {
        let mut start = 0;
        for (at, ch) in other.text.char_indices() {
            if let Some(encoded) = escape(ch) {
                self.append_slice(other, start..at);
                start = at + ch.len_utf8();
                self.push_origin(encoded, other.origin(at..start));
            }
        }
        self.append_slice(other, start..other.text.len());
    }

    fn origin(&self, range: Range<usize>) -> Origin {
        self.pieces
            .as_ref()
            .and_then(|pieces| {
                let at = pieces.partition_point(|piece| piece.display.end <= range.start);
                pieces.get(at).map(|piece| piece.clipped(range))
            })
            .unwrap_or(Origin::Mark(EditRefusal::GeneratedText))
    }

    pub(crate) fn push_cell(&mut self, other: &Self) {
        if self.recording() {
            self.escape_into(other, |ch| match ch {
                '|' => Some("\\|"),
                '\n' | '\r' => Some("<br>"),
                _ => None,
            });
        } else {
            self.cell(other.text());
        }
        self.cut |= other.cut;
    }

    pub(crate) fn emit(&self, out: &mut TextBuilder) -> bool {
        self.emit_piece(self.text(), out)
    }

    pub(crate) fn emit_piece(&self, text: &str, out: &mut TextBuilder) -> bool {
        if self.cut {
            out.cut();
            false
        } else {
            out.line(text)
        }
    }
}

fn remap(raw: &str, shown: &str, pieces: &[Piece]) -> Vec<Piece> {
    let restricted = Origin::Mark(EditRefusal::UnsupportedStructure);
    let Ok(changes) = crate::edit::diff::words(raw, shown) else {
        return vec![Piece {
            display: 0..shown.len(),
            origin: restricted,
        }];
    };
    let mut mapped = Vec::new();
    let (mut original, mut display) = (0, 0);
    for edit in changes
        .into_iter()
        .chain(std::iter::once(crate::edit::diff::Hunk {
            old: raw.len()..raw.len(),
            new: shown.len()..shown.len(),
        }))
    {
        let first = pieces.partition_point(|piece| piece.display.end <= original);
        for piece in &pieces[first..] {
            if piece.display.start >= edit.old.start {
                break;
            }
            let range = piece.display.start.max(original)..piece.display.end.min(edit.old.start);
            let origin = piece.clipped(range.clone());
            mapped.push(Piece {
                display: display + range.start - original..display + range.end - original,
                origin,
            });
        }
        // A composed character can cover more than one original run. Preserve
        // that cluster rather than guessing which of the runs should change.
        if !edit.new.is_empty() {
            mapped.push(Piece {
                display: edit.new.clone(),
                origin: restricted.clone(),
            });
        }
        (original, display) = (edit.old.end, edit.new.end);
    }
    mapped
}

impl Piece {
    pub(crate) fn clipped(&self, range: Range<usize>) -> Origin {
        match self.origin {
            Origin::Run {
                span,
                offset,
                len,
                kind,
                ref blocked,
            } if self.display.len() == len => Origin::Run {
                span,
                offset: offset + range.start - self.display.start,
                len: range.len(),
                kind,
                blocked: blocked.clone(),
            },
            _ => self.origin.clone(),
        }
    }
}
