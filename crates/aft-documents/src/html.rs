use std::cell::RefCell;

use html5ever::tokenizer::{
    states::RawKind, BufferQueue, Tag, TagKind, Token, TokenSink, TokenSinkResult, Tokenizer,
};

use crate::{GapKind, TextBuilder};

/// Extract visible text without a DOM, fetching nothing and keeping at most one
/// output line in flight even when the input has very deep element nesting.
pub(crate) fn to_markdown(input: &str, text: &mut TextBuilder, place: Option<&str>) {
    let tokens = Tokenizer::new(
        Sink(RefCell::new(Markdown {
            text,
            place,
            line: String::new(),
            whitespace: false,
            suppressed: None,
            link: None,
            row: None,
            table_header: false,
            cell: false,
        })),
        Default::default(),
    );
    let queue = BufferQueue::default();
    let mut rest = input;
    while !rest.is_empty() && !tokens.sink.0.borrow().text.is_full() {
        let end = rest.floor_char_boundary(rest.len().min(8192));
        let (chunk, next) = rest.split_at(end);
        queue.push_back(chunk.into());
        let _ = tokens.feed(&queue);
        rest = next;
    }
    if !tokens.sink.0.borrow().text.is_full() {
        tokens.end();
        tokens.sink.0.borrow_mut().flush();
    }
}

struct Sink<'a>(RefCell<Markdown<'a>>);

/// Elements that begin and end a line of their own.
fn is_block(name: &str) -> bool {
    matches!(
        name,
        "br" | "p"
            | "div"
            | "blockquote"
            | "section"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "dl"
            | "dt"
            | "dd"
            | "figure"
            | "figcaption"
            | "address"
    )
}

impl TokenSink for Sink<'_> {
    type Handle = ();

    fn process_token(&self, token: Token, _: u64) -> TokenSinkResult<()> {
        let mut out = self.0.borrow_mut();
        if out.text.is_full() {
            return TokenSinkResult::Continue;
        }
        if let Some(hidden) = out.suppressed {
            if matches!(token, Token::TagToken(ref tag) if tag.kind == TagKind::EndTag && &*tag.name == hidden)
            {
                out.suppressed = None;
            }
        } else {
            match token {
                Token::CharacterTokens(chars) => out.words(&chars),
                Token::TagToken(tag) => return out.tag(tag),
                _ => {}
            }
        }
        TokenSinkResult::Continue
    }
}

struct Markdown<'a> {
    text: &'a mut TextBuilder,
    place: Option<&'a str>,
    line: String,
    whitespace: bool,
    suppressed: Option<&'static str>,
    link: Option<(String, usize)>,
    row: Option<usize>,
    table_header: bool,
    cell: bool,
}

impl Markdown<'_> {
    fn tag(&mut self, tag: Tag) -> TokenSinkResult<()> {
        let start = tag.kind == TagKind::StartTag;
        match (&*tag.name, start) {
            ("script", true) => {
                self.suppressed = Some("script");
                return TokenSinkResult::RawData(RawKind::ScriptData);
            }
            ("style", true) => {
                self.suppressed = Some("style");
                return TokenSinkResult::RawData(RawKind::Rawtext);
            }
            ("img", true) => self
                .text
                .gap(GapKind::Picture, self.place.map(str::to_owned), 1),
            ("a", true) => {
                self.end_link();
                if let Some(href) = tag.attrs.iter().find(|attr| &*attr.name.local == "href") {
                    if href.value.len() < self.text.remaining() {
                        self.link = Some((href.value.to_string(), self.line.len()));
                    } else {
                        self.text.cut();
                    }
                }
            }
            ("a", false) => self.end_link(),
            ("table", _) => {
                self.end_row();
                self.flush();
                self.table_header = false;
            }
            ("tr", true) => {
                self.end_row();
                self.flush();
                self.row = Some(0);
                self.push("|");
            }
            ("tr", false) => self.end_row(),
            ("td" | "th", true) if self.row.is_some() => {
                self.end_cell();
                self.push(" ");
                self.cell = true;
            }
            ("td" | "th", false) => self.end_cell(),
            // A cell stays on one line, but the words of two blocks in it don't
            // run together.
            (name, _) if self.cell && (is_block(name) || name == "li") => self.whitespace = true,
            (name, _) if is_block(name) => {
                self.flush();
                if start && tag.name.starts_with('h') {
                    for _ in 0..tag.name.as_bytes()[1] - b'0' {
                        self.push("#");
                    }
                    self.push(" ");
                }
            }
            ("li", _) if !self.cell => {
                self.flush();
                if start {
                    self.push("- ");
                }
            }
            _ => {}
        }
        TokenSinkResult::Continue
    }

    fn push(&mut self, fragment: &str) {
        if self.line.len().saturating_add(fragment.len()) < self.text.remaining() {
            self.line.push_str(fragment);
        } else {
            self.text.cut();
        }
    }

    fn words(&mut self, chars: &str) {
        if self.row.is_some() && !self.cell {
            return;
        }
        for ch in chars.chars() {
            if ch.is_whitespace() {
                self.whitespace = true;
                continue;
            }
            if self.whitespace && !self.line.is_empty() && !self.line.ends_with(' ') {
                self.push(" ");
            }
            self.whitespace = false;
            if self.cell && matches!(ch, '|' | '\\') {
                self.push("\\");
            }
            self.push(ch.encode_utf8(&mut [0; 4]));
            if self.text.is_full() {
                break;
            }
        }
    }

    fn end_link(&mut self) {
        if let Some((href, start)) = self.link.take() {
            if !href.is_empty() && self.line.get(start..).unwrap_or("").trim() != href {
                self.push(" (");
                self.words(&href);
                self.push(")");
            }
        }
    }

    fn end_cell(&mut self) {
        if self.cell {
            self.end_link();
            self.push(" |");
            self.cell = false;
            self.whitespace = false;
            if let Some(columns) = &mut self.row {
                *columns += 1;
            }
        }
    }

    fn end_row(&mut self) {
        self.end_cell();
        if let Some(columns) = self.row.take() {
            self.flush();
            if !self.table_header && columns > 0 {
                self.table_header = true;
                self.push("|");
                for _ in 0..columns {
                    self.push(" --- |");
                }
                self.flush();
            }
        }
    }

    fn flush(&mut self) {
        self.end_link();
        if !self.line.trim().is_empty() {
            self.text.line(self.line.trim_end());
        }
        self.whitespace = false;
        self.line.clear();
    }
}
