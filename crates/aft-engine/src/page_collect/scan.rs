//! Find references in HTML and CSS without keeping a parse tree. The
//! tokenizers borrow the input, copy only retained URLs, and share a deadline
//! even when one token spans most of the file.
//!
//! The bundle follows `src`, `srcset`, video `poster`, and stylesheet or
//! icon links, plus CSS URLs and imports in inline and linked stylesheets.

mod css;
mod html;
mod text;

use std::time::Instant;

use text::{Budget, Text};

/// What a referenced file will be used as.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RefKind {
    /// A stylesheet: its own references are collected too.
    Stylesheet,
    /// Any other file (image, script, font, icon, ...). It is not parsed.
    Plain,
}

/// One reference as written in the referring file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Reference {
    pub raw: String,
    pub kind: RefKind,
}

/// Most references taken from one file. A file naming more than this has
/// the rest counted, not kept; the bundle's file-count limit is far lower.
pub(crate) const MAX_REFERENCES_PER_FILE: usize = 4096;

#[derive(Debug, Default)]
pub(crate) struct Scan {
    pub references: Vec<Reference>,
    /// References counted but not kept, because of the count or byte limit.
    pub dropped: usize,
    /// The first `<base href>` applies even to earlier references.
    pub base: Option<String>,
    pub stopped: bool,
}

struct Found {
    scan: Scan,
    text_left: usize,
}

impl Found {
    fn new(source_len: usize) -> Self {
        Self {
            scan: Scan::default(),
            text_left: source_len,
        }
    }

    fn push(
        &mut self,
        value: impl Iterator<Item = u8> + Clone,
        kind: RefKind,
        trim: bool,
        budget: &Budget<'_>,
    ) {
        if is_data_url(value.clone())
            || budget.stopped()
            || (trim && value.clone().next().is_none())
        {
            return;
        }
        if self.scan.references.len() < MAX_REFERENCES_PER_FILE {
            if let Some(mut raw) = copy_value(value, self.text_left, budget) {
                if trim {
                    let start = raw.len() - raw.trim_start().len();
                    raw.truncate(start + raw[start..].trim_end().len());
                    raw.drain(..start);
                    if raw.is_empty() {
                        return;
                    }
                }
                self.text_left = self.text_left.saturating_sub(raw.capacity());
                self.scan.references.push(Reference { raw, kind });
                return;
            }
        }
        if !budget.stopped() {
            self.scan.dropped += 1;
        }
    }

    fn set_base(&mut self, value: Text<'_>, budget: &Budget<'_>) {
        if is_data_url(value) {
            // Only the scheme is needed to classify this base as non-file.
            self.scan.base = Some("data:".into());
        } else if let Some(raw) = copy_value(value, self.text_left, budget) {
            self.text_left -= raw.capacity();
            self.scan.base = Some(raw);
        } else if !budget.stopped() {
            // A base that cannot be kept must not silently resolve relative
            // references against the page's folder instead.
            self.scan.base = Some("\0/".into());
        }
    }

    fn finish(mut self, budget: &Budget<'_>) -> Scan {
        self.scan.stopped = budget.stopped();
        self.scan
    }
}

/// Browser URL parsing strips leading C0 controls and spaces, and removes
/// tabs and newlines anywhere. Inspect only the scheme, not the payload.
pub(super) fn is_data_url(bytes: impl Iterator<Item = u8>) -> bool {
    let mut scheme = bytes
        .skip_while(|&byte| byte <= b' ')
        .filter(|&byte| !matches!(byte, b'\t' | b'\r' | b'\n'));
    b"data:".iter().all(|wanted| {
        scheme
            .next()
            .is_some_and(|byte| byte.eq_ignore_ascii_case(wanted))
    })
}

fn copy_value(
    bytes: impl Iterator<Item = u8> + Clone,
    limit: usize,
    budget: &Budget<'_>,
) -> Option<String> {
    // Measure before allocating so a buffer never overshoots its budget by
    // geometric growth. Invalid UTF-8 is only expanded for short values.
    let len = match bytes.size_hint().1 {
        Some(upper) if upper <= limit => upper,
        _ => {
            let mut len = 0;
            for _ in bytes.clone() {
                if len == limit {
                    return None;
                }
                len += 1;
            }
            len
        }
    };
    if budget.stopped() {
        return None;
    }
    let mut value = Vec::with_capacity(len);
    value.extend(bytes);
    if budget.stopped() {
        return None;
    }
    #[cfg(test)]
    reference_bytes_copied::add(value.len());
    match String::from_utf8(value) {
        Ok(raw) => Some(raw),
        Err(error) if len <= super::MAX_ENCODED_PATH_BYTES => {
            let raw = String::from_utf8_lossy(error.as_bytes());
            (raw.len() <= limit).then(|| raw.into_owned().into_boxed_str().into_string())
        }
        Err(_) => None,
    }
}

type Deadline<'a> = Option<(Instant, &'a dyn Fn() -> Instant)>;

pub(super) fn scan_html(source: &[u8], deadline: Deadline<'_>) -> Scan {
    let budget = Budget::new(deadline);
    let mut out = Found::new(source.len());
    html::scan(source, &budget, &mut out);
    out.finish(&budget)
}

pub(super) fn scan_css(source: &[u8], deadline: Deadline<'_>) -> Scan {
    let budget = Budget::new(deadline);
    let mut out = Found::new(source.len());
    css::scan(Text::new(source, &budget, false), &mut out);
    out.finish(&budget)
}

#[cfg(test)]
pub(crate) fn html_references(source: &[u8]) -> Scan {
    scan_html(source, None)
}

#[cfg(test)]
pub(crate) fn css_references(source: &[u8]) -> (Vec<Reference>, usize) {
    let scan = scan_css(source, None);
    (scan.references, scan.dropped)
}

#[cfg(test)]
pub(crate) fn srcset_urls(value: &str) -> Vec<String> {
    let budget = Budget::new(None);
    let mut out = Found::new(value.len());
    html::srcset_into(
        Text::new(value.as_bytes(), &budget, false),
        &mut out,
        &budget,
    );
    out.scan
        .references
        .into_iter()
        .map(|reference| reference.raw)
        .collect()
}

/// Decode the HTML character references that commonly occur in URLs.
/// Searching only this small window keeps repeated `&` linear in the input.
fn decode_entity(value: &[u8]) -> Option<(char, usize)> {
    const ENTITY_WINDOW: usize = 11;
    let window = &value[..value.len().min(ENTITY_WINDOW)];
    #[cfg(test)]
    entity_bytes_examined::add(window.len());
    let end = window.iter().position(|byte| *byte == b';')?;
    let body = &window[1..end];
    let character = match body {
        b"amp" => '&',
        b"lt" => '<',
        b"gt" => '>',
        b"quot" => '"',
        b"apos" => '\'',
        _ => {
            let number = std::str::from_utf8(body.strip_prefix(b"#")?).ok()?;
            let code = match number.strip_prefix(['x', 'X']) {
                Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                None => number.parse::<u32>().ok()?,
            };
            char::from_u32(code).filter(|character| *character != '\0')?
        }
    };
    Some((character, end + 1))
}

#[cfg(test)]
pub(crate) fn decode_entities(value: &str) -> String {
    let budget = Budget::new(None);
    String::from_utf8(Text::new(value.as_bytes(), &budget, true).collect()).unwrap()
}

#[cfg(test)]
macro_rules! byte_counter {
    ($name:ident, $description:literal) => {
        pub(crate) mod $name {
            use std::cell::Cell;

            thread_local! {
                static COUNT: Cell<usize> = const { Cell::new(0) };
                static CAP: Cell<usize> = const { Cell::new(usize::MAX) };
            }

            pub(super) fn add(bytes: usize) {
                let total = COUNT.with(|count| {
                    let total = count.get().saturating_add(bytes);
                    count.set(total);
                    total
                });
                assert!(
                    total <= CAP.with(Cell::get),
                    "{}: {total} bytes exceeded the test cap",
                    $description
                );
            }

            pub(crate) fn reset(cap: usize) {
                COUNT.with(|count| count.set(0));
                CAP.with(|limit| limit.set(cap));
            }

            pub(crate) fn get() -> usize {
                COUNT.with(Cell::get)
            }
        }
    };
}

#[cfg(test)]
byte_counter!(entity_bytes_examined, "HTML entity lookup");
#[cfg(test)]
byte_counter!(reference_bytes_copied, "Reference text copied");
