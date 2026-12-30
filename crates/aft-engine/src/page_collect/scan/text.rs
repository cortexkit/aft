use std::cell::Cell;
use std::time::Instant;

use super::decode_entity;

/// Share one deadline across the markup and every tokenizer it calls. Poll
/// by bytes of work, not by tokens: a single string can fill the page.
pub(super) struct Budget<'a> {
    deadline: Option<(Instant, &'a dyn Fn() -> Instant)>,
    left: Cell<usize>,
    stopped: Cell<bool>,
}

impl<'a> Budget<'a> {
    pub(super) const CHUNK: usize = 4096;

    pub(super) fn new(deadline: Option<(Instant, &'a dyn Fn() -> Instant)>) -> Self {
        Self {
            deadline,
            left: Cell::new(Self::CHUNK),
            stopped: Cell::new(deadline.is_some_and(|(at, now)| now() >= at)),
        }
    }

    pub(super) fn stopped(&self) -> bool {
        self.stopped.get()
    }

    pub(super) fn advance(&self, bytes: usize) {
        if !self.stopped() {
            let left = self.left.get();
            if bytes >= left {
                self.left.set(Self::CHUNK);
                self.stopped
                    .set(self.deadline.is_some_and(|(at, now)| now() >= at));
            } else {
                self.left.set(left - bytes);
            }
        }
    }
}

/// A cursor over raw bytes or an HTML attribute's decoded bytes. Expanding
/// an entity uses four bytes of scratch, even inside CSS or a srcset URL.
#[derive(Clone, Copy)]
pub(super) struct Text<'a> {
    rest: &'a [u8],
    budget: &'a Budget<'a>,
    entities: bool,
    decoded: [u8; 4],
    pending: usize,
    written: usize,
    end: Option<(usize, usize)>,
    style: bool,
}

impl<'a> Text<'a> {
    pub(super) fn new(rest: &'a [u8], budget: &'a Budget<'a>, entities: bool) -> Self {
        Self {
            rest,
            budget,
            entities,
            decoded: [0; 4],
            pending: 0,
            written: 0,
            end: None,
            style: false,
        }
    }

    pub(super) fn peek(self, offset: usize) -> Option<u8> {
        if self.budget.stopped() {
            return None;
        }
        if !self.entities && self.end.is_none() && !self.style {
            return self.rest.get(offset).copied();
        }
        let mut copy = self;
        for _ in 0..offset {
            copy.pop()?;
        }
        copy.pop()
    }

    fn pop(&mut self) -> Option<u8> {
        if self.end == Some((self.rest.len(), self.pending))
            || (self.style && super::html::closes(self.rest, b"style"))
        {
            return None;
        }
        if self.pending == 0 {
            let (&byte, rest) = self.rest.split_first()?;
            if self.entities && byte == b'&' {
                if let Some((character, length)) = decode_entity(self.rest) {
                    self.rest = &self.rest[length..];
                    self.written = character.encode_utf8(&mut self.decoded).len();
                    self.pending = self.written;
                }
            }
            if self.pending == 0 {
                self.rest = rest;
                return Some(byte);
            }
        }
        let byte = self.decoded[self.written - self.pending];
        self.pending -= 1;
        Some(byte)
    }

    pub(super) fn through(mut self, end: Self) -> Self {
        self.end = Some((end.rest.len(), end.pending));
        self
    }

    pub(super) fn style(mut self) -> Self {
        self.style = true;
        self
    }

    pub(super) fn rest(self) -> &'a [u8] {
        self.rest
    }

    pub(super) fn budget(self) -> &'a Budget<'a> {
        self.budget
    }

    pub(super) fn consume_while(&mut self, predicate: impl Fn(u8) -> bool) {
        while self.peek(0).is_some_and(&predicate) {
            self.next();
        }
    }
}

impl Iterator for Text<'_> {
    type Item = u8;

    fn next(&mut self) -> Option<u8> {
        if self.budget.stopped() {
            return None;
        }
        let before = self.rest.len();
        let byte = self.pop()?;
        self.budget.advance((before - self.rest.len()).max(1));
        Some(byte)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let end = self.end.map_or(0, |(rest, _)| rest);
        // An HTML entity always occupies at least as many source bytes as
        // its UTF-8 decoding. Pending bytes have already used their source.
        (0, Some(self.rest.len() - end + self.pending))
    }
}
