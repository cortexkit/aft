use std::ops::Range;

use quick_xml::{events::Event, Reader};

use super::{Result, RunEdit};
use crate::edit::xml::{escape, Patches};
use crate::package::{RunKind, Span};
use crate::EditRefusal;

pub(super) fn patch_run(xml: &[u8], span: Span, run: RunEdit, patches: &mut Patches) -> Result<()> {
    let start = span.start as usize;
    let open = span.open as usize;
    let close = span.close as usize;
    let end = span.end as usize;
    let opening = std::str::from_utf8(xml.get(start..open).ok_or(EditRefusal::Damaged)?)
        .map_err(|_| EditRefusal::Damaged)?;
    let name = opening
        .strip_prefix('<')
        .and_then(|s| s.split([' ', '\n', '\r', '\t', '/', '>']).next())
        .filter(|name| !name.is_empty())
        .ok_or(EditRefusal::Damaged)?;
    let prefix = name
        .rsplit_once(':')
        .map_or("", |(prefix, _)| &name[..prefix.len() + 1]);
    if run.kind != RunKind::Text {
        let mut reader = Reader::from_str(
            xml.get(start..end)
                .and_then(|s| std::str::from_utf8(s).ok())
                .ok_or(EditRefusal::Damaged)?,
        );
        if let Ok(Event::Start(tag) | Event::Empty(tag)) = reader.read_event() {
            if run.kind == RunKind::Break
                && tag.attributes().any(|a| {
                    a.is_ok_and(|a| {
                        a.key.local_name().as_ref() == b"type"
                            && matches!(a.value.as_ref(), b"page" | b"column")
                    })
                })
            {
                return Err(EditRefusal::SectionBreak);
            }
        }
        let [(_, value)] = run.changes.as_slice() else {
            return Err(EditRefusal::UnsupportedStructure);
        };
        patches.replace(start..end, elements(prefix, value)?);
        return Ok(());
    }
    let raw = std::str::from_utf8(xml.get(open..close).ok_or(EditRefusal::Damaged)?)
        .map_err(|_| EditRefusal::Damaged)?;
    let source = TextSource::parse(raw)?;
    let mut decoded = Patches::default();
    let mut controls = false;
    for (range, value) in run.changes {
        controls |= value.contains('\t') || value.contains("<br>");
        let replacement = inside_text(prefix, name, &value)?;
        source.patch(range.clone(), replacement, open, patches)?;
        decoded.replace(range, value);
    }
    let updated = decoded.apply(
        source.text.as_bytes(),
        crate::Limits::default().text_bytes as u64,
    )?;
    if controls || updated.first() == Some(&b' ') || updated.last() == Some(&b' ') {
        preserve_space(opening, start, patches)?;
    }
    Ok(())
}

pub(super) fn preserve_space(opening: &str, start: usize, patches: &mut Patches) -> Result<()> {
    // The opening tag keeps its spelling, attribute order and quote style.
    let mut reader = Reader::from_str(opening);
    let Event::Start(tag) = reader.read_event().map_err(|_| EditRefusal::Damaged)? else {
        return Err(EditRefusal::Damaged);
    };
    for attr in tag.attributes() {
        let attr = attr.map_err(|_| EditRefusal::Damaged)?;
        if attr.key.as_ref() == b"xml:space" {
            if attr.value.as_ref() != b"preserve" {
                let at = (attr.value.as_ptr() as usize)
                    .checked_sub(opening.as_ptr() as usize)
                    .filter(|at| *at < opening.len())
                    .ok_or(EditRefusal::Damaged)?;
                patches.replace(start + at..start + at + attr.value.len(), "preserve".into());
            }
            return Ok(());
        }
    }
    let at = start + opening.len() - 1;
    patches.replace(at..at, " xml:space=\"preserve\"".into());
    Ok(())
}

/// A new paragraph or a replacement for a control sits inside a run. Keep
/// actual tabs and breaks as Word elements instead of literal XML text.
pub(super) fn elements(prefix: &str, value: &str) -> Result<String> {
    render(
        value,
        |out, plain| {
            if !plain.is_empty() {
                let space = if plain.starts_with(' ') || plain.ends_with(' ') {
                    " xml:space=\"preserve\""
                } else {
                    ""
                };
                out.push_str(&format!("<{prefix}t{space}>{}</{prefix}t>", escape(plain)?));
            }
            Ok(())
        },
        |out, kind| out.push_str(&format!("<{prefix}{kind}/>")),
    )
}

fn inside_text(prefix: &str, name: &str, value: &str) -> Result<String> {
    render(
        value,
        |out, plain| {
            out.push_str(&escape(plain)?);
            Ok(())
        },
        |out, kind| {
            out.push_str(&format!(
                "</{name}><{prefix}{kind}/><{name} xml:space=\"preserve\">"
            ));
        },
    )
}

fn render(
    value: &str,
    plain: impl Fn(&mut String, &str) -> Result<()>,
    control: impl Fn(&mut String, &str),
) -> Result<String> {
    let mut out = String::new();
    let mut start = 0;
    while let Some(offset) = value[start..].find(['\t', '<']) {
        let at = start + offset;
        let tail = &value[at..];
        let (kind, len) = if tail.starts_with('\t') {
            ("tab", 1)
        } else if tail.starts_with("<br>") {
            ("br", 4)
        } else {
            plain(&mut out, &value[start..at + 1])?;
            start = at + 1;
            continue;
        };
        plain(&mut out, &value[start..at])?;
        control(&mut out, kind);
        start = at + len;
    }
    plain(&mut out, &value[start..])?;
    Ok(out)
}

pub(super) struct TextSource {
    pub text: String,
    segments: Vec<Segment>,
    end: usize,
}

struct Segment {
    decoded: Range<usize>,
    raw: Range<usize>,
    linear: bool,
}

impl TextSource {
    pub(super) fn parse(raw: &str) -> Result<Self> {
        let mut reader = Reader::from_str(raw);
        let mut text = String::new();
        let mut segments = Vec::new();
        loop {
            let start = reader.buffer_position() as usize;
            let event = reader.read_event().map_err(|_| EditRefusal::Damaged)?;
            let end = reader.buffer_position() as usize;
            let before = text.len();
            let linear = match event {
                Event::Text(value) => {
                    let value = value.xml_content().map_err(|_| EditRefusal::Damaged)?;
                    if value.as_ref() != &raw[start..end] {
                        return Err(EditRefusal::UnsupportedStructure);
                    }
                    text.push_str(&value);
                    true
                }
                Event::GeneralRef(reference) => {
                    if let Some(ch) = reference
                        .resolve_char_ref()
                        .map_err(|_| EditRefusal::Damaged)?
                    {
                        text.push(ch);
                    } else {
                        let name = reference.decode().map_err(|_| EditRefusal::Damaged)?;
                        text.push_str(
                            quick_xml::escape::resolve_xml_entity(&name)
                                .ok_or(EditRefusal::Damaged)?,
                        );
                    }
                    false
                }
                Event::Comment(_) | Event::PI(_) => continue,
                Event::Eof => break,
                // CDATA and child elements require different escaping rules.
                _ => return Err(EditRefusal::UnsupportedStructure),
            };
            if before != text.len() {
                segments.push(Segment {
                    decoded: before..text.len(),
                    raw: start..end,
                    linear,
                });
            }
        }
        Ok(Self {
            text,
            segments,
            end: raw.len(),
        })
    }

    pub(super) fn boundary(&self, at: usize) -> Result<usize> {
        if !self.text.is_char_boundary(at) {
            return Err(EditRefusal::ProofStructure);
        }
        let next = self.segments.partition_point(|seg| seg.decoded.end <= at);
        self.segments
            .get(next)
            .map_or(Ok(self.end), |seg| seg.offset(at))
    }

    fn patch(
        &self,
        range: Range<usize>,
        replacement: String,
        at: usize,
        patches: &mut Patches,
    ) -> Result<()> {
        if self.text.get(range.clone()).is_none() {
            return Err(EditRefusal::ProofStructure);
        }
        let first = self
            .segments
            .partition_point(|seg| seg.decoded.end <= range.start);
        if range.is_empty() {
            let offset = self
                .segments
                .get(first)
                .map_or(Ok(self.end), |seg| seg.offset(range.start))?;
            patches.replace(at + offset..at + offset, replacement);
        } else {
            let mut replacement = Some(replacement);
            for seg in &self.segments[first..] {
                if seg.decoded.start >= range.end {
                    break;
                }
                let start = seg.offset(range.start.max(seg.decoded.start))?;
                let end = seg.offset(range.end.min(seg.decoded.end))?;
                patches.replace(at + start..at + end, replacement.take().unwrap_or_default());
            }
        }
        Ok(())
    }
}

impl Segment {
    fn offset(&self, at: usize) -> Result<usize> {
        if self.linear {
            Ok(self.raw.start + at - self.decoded.start)
        } else if at == self.decoded.start {
            Ok(self.raw.start)
        } else if at == self.decoded.end {
            Ok(self.raw.end)
        } else {
            Err(EditRefusal::ProofStructure)
        }
    }
}
