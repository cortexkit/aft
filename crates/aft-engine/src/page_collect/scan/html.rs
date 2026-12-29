use memchr::{memchr, memchr2};

use super::text::{Budget, Text};
use super::{css, Found, RefKind};

pub(super) fn scan(source: &[u8], budget: &Budget<'_>, out: &mut Found) {
    let mut html = Html {
        rest: source,
        budget,
    };
    while html.seek(|bytes| memchr(b'<', bytes)) {
        html.consume(1);
        if html.rest.starts_with(b"!--") {
            html.consume(3);
            while html.seek(|bytes| memchr(b'-', bytes)) {
                if html.rest.starts_with(b"-->") {
                    html.consume(3);
                    break;
                }
                html.consume(1);
            }
        } else if html
            .rest
            .first()
            .is_some_and(|byte| matches!(byte, b'!' | b'/' | b'?'))
        {
            html.consume(1);
            if html.seek(|bytes| memchr2(b'>', b'<', bytes)) && html.rest[0] == b'>' {
                html.consume(1);
            }
        } else if let Some((tag, attrs, self_closed)) = html.tag() {
            attrs.references(tag, budget, out);
            let style = tag.eq_ignore_ascii_case(b"style");
            if !self_closed && style {
                html.rest = css::scan(Text::new(html.rest, budget, false).style(), out).rest();
            } else if !self_closed && tag.eq_ignore_ascii_case(b"script") {
                html.skip_raw_text(tag);
            }
        }
    }
}

struct Html<'a> {
    rest: &'a [u8],
    budget: &'a Budget<'a>,
}

impl<'a> Html<'a> {
    fn consume(&mut self, len: usize) -> &'a [u8] {
        let (prefix, rest) = self.rest.split_at(len);
        self.budget.advance(len);
        self.rest = rest;
        prefix
    }

    fn seek(&mut self, delimiter: impl Fn(&[u8]) -> Option<usize>) -> bool {
        while !self.rest.is_empty() && !self.budget.stopped() {
            let len = self.rest.len().min(Budget::CHUNK);
            if let Some(offset) = delimiter(&self.rest[..len]) {
                self.consume(offset);
                return !self.budget.stopped();
            }
            self.consume(len);
        }
        false
    }

    fn take_while(&mut self, predicate: impl Fn(u8) -> bool) -> &'a [u8] {
        let start = self.rest;
        self.seek(|bytes| bytes.iter().position(|&byte| !predicate(byte)));
        &start[..start.len() - self.rest.len()]
    }

    fn whitespace(&mut self) {
        self.take_while(|byte| byte.is_ascii_whitespace());
    }

    fn tag(&mut self) -> Option<(&'a [u8], Attributes<'a>, bool)> {
        if !self.rest.first()?.is_ascii_alphabetic() {
            return None;
        }
        let tag = self
            .take_while(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b':' | b'_'));
        let mut attrs = Attributes::default();
        loop {
            self.whitespace();
            if self.budget.stopped() {
                return None;
            }
            match self.rest {
                [b'>', ..] => {
                    self.consume(1);
                    return Some((tag, attrs, false));
                }
                [b'/', b'>', ..] => {
                    self.consume(2);
                    return Some((tag, attrs, true));
                }
                // A new tag can follow an unterminated start tag.
                [b'<', ..] => return Some((tag, attrs, false)),
                [] => return None,
                _ => {}
            }
            let name = self.take_while(attr_byte);
            if name.is_empty() {
                self.consume(1);
                continue;
            }
            self.whitespace();
            let value = if self.rest.first() == Some(&b'=') {
                self.consume(1);
                self.whitespace();
                self.value()?
            } else {
                &[]
            };
            attrs.set(name, value);
        }
    }

    fn value(&mut self) -> Option<&'a [u8]> {
        if let Some(&quote @ (b'\'' | b'"')) = self.rest.first() {
            self.consume(1);
            let start = self.rest;
            if !self.seek(|bytes| memchr(quote, bytes)) {
                return None;
            }
            let value = &start[..start.len() - self.rest.len()];
            self.consume(1);
            Some(value)
        } else {
            Some(self.take_while(|byte| attr_byte(byte) || byte == b'/'))
        }
    }

    fn skip_raw_text(&mut self, tag: &[u8]) {
        while self.seek(|bytes| memchr(b'<', bytes)) {
            if closes(self.rest, tag) {
                break;
            }
            self.consume(1);
        }
    }
}

pub(super) fn closes(bytes: &[u8], tag: &[u8]) -> bool {
    bytes.strip_prefix(b"</").is_some_and(|close| {
        close
            .get(..tag.len())
            .is_some_and(|name| name.eq_ignore_ascii_case(tag))
            && close
                .get(tag.len())
                .is_some_and(|byte| byte.is_ascii_whitespace() || matches!(byte, b'>' | b'/'))
    })
}

fn attr_byte(byte: u8) -> bool {
    !byte.is_ascii_whitespace() && !matches!(byte, b'<' | b'>' | b'\'' | b'"' | b'=' | b'/' | b'`')
}

#[derive(Default)]
struct Attributes<'a> {
    src: Option<&'a [u8]>,
    srcset: Option<&'a [u8]>,
    poster: Option<&'a [u8]>,
    href: Option<&'a [u8]>,
    rel: Option<&'a [u8]>,
    style: Option<&'a [u8]>,
}

impl<'a> Attributes<'a> {
    fn set(&mut self, name: &[u8], value: &'a [u8]) {
        for (attr, slot) in [
            (b"src".as_slice(), &mut self.src),
            (b"srcset", &mut self.srcset),
            (b"poster", &mut self.poster),
            (b"href", &mut self.href),
            (b"rel", &mut self.rel),
            (b"style", &mut self.style),
        ] {
            if name.eq_ignore_ascii_case(attr) {
                slot.get_or_insert(value);
                break;
            }
        }
    }

    fn references(self, tag: &[u8], budget: &Budget<'_>, out: &mut Found) {
        let text = |value| Text::new(value, budget, true);
        if let Some(src) = self.src {
            out.push(text(src), RefKind::Plain, false, budget);
        }
        if let Some(srcset) = self.srcset {
            srcset_into(text(srcset), out, budget);
        }
        if tag.eq_ignore_ascii_case(b"video") {
            if let Some(poster) = self.poster {
                out.push(text(poster), RefKind::Plain, false, budget);
            }
        }
        if let Some(href) = self.href {
            if tag.eq_ignore_ascii_case(b"base") && out.scan.base.is_none() {
                out.set_base(text(href), budget);
            }
            if tag.eq_ignore_ascii_case(b"link") {
                if let Some(kind) = self.rel.and_then(|rel| link_kind(text(rel))) {
                    out.push(text(href), kind, false, budget);
                }
            }
        }
        if let Some(style) = self.style {
            css::scan(text(style), out);
        }
    }
}

fn link_kind(mut rel: Text<'_>) -> Option<RefKind> {
    let mut icon = false;
    while rel.peek(0).is_some() {
        rel.consume_while(|byte| byte.is_ascii_whitespace());
        let start = rel;
        rel.consume_while(|byte| !byte.is_ascii_whitespace());
        let word = start.through(rel).map(|byte| byte.to_ascii_lowercase());
        if word.clone().eq(b"stylesheet".iter().copied()) {
            return Some(RefKind::Stylesheet);
        }
        icon |= word.eq(b"icon".iter().copied());
    }
    icon.then_some(RefKind::Plain)
}

/// A srcset URL runs to whitespace, not to the comma inside a data URL.
/// Trailing commas end it; otherwise descriptors run to the next comma
/// outside parentheses.
pub(super) fn srcset_into(mut text: Text<'_>, out: &mut Found, budget: &Budget<'_>) {
    while text.peek(0).is_some() {
        text.consume_while(|byte| byte.is_ascii_whitespace() || byte == b',');
        let start = text;
        let mut end = text;
        let mut trailing_comma = false;
        while let Some(byte) = text.peek(0).filter(|byte| !byte.is_ascii_whitespace()) {
            text.next();
            trailing_comma = byte == b',';
            if !trailing_comma {
                end = text;
            }
        }
        let url = start.through(end);
        if url.peek(0).is_some() {
            out.push(url, RefKind::Plain, false, budget);
        }
        if !trailing_comma {
            let mut depth = 0usize;
            for byte in text.by_ref() {
                match byte {
                    b'(' => depth += 1,
                    b')' => depth = depth.saturating_sub(1),
                    b',' if depth == 0 => break,
                    _ => {}
                }
            }
        }
    }
}
