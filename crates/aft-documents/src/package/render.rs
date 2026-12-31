use crate::TextBuilder;

/// A pending line, including any expansion from Markdown markup or repeated
/// references. It may be discarded, but must never outgrow the output limit.
pub(crate) struct Line {
    text: String,
    limit: usize,
    cut: bool,
}

impl Line {
    pub(crate) fn new(limit: usize) -> Self {
        Self {
            text: String::new(),
            limit,
            cut: false,
        }
    }

    pub(crate) fn push(&mut self, text: &str) {
        if !self.cut && text.len() <= self.limit - self.text.len() {
            self.text.push_str(text);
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
        self.push(other.text());
        self.cut |= other.cut;
    }

    pub(crate) fn push_cell(&mut self, other: &Self) {
        self.cell(other.text());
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
