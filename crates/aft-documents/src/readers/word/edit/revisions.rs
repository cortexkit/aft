use std::collections::{BTreeMap, HashSet};

use quick_xml::{events::Event, name::ResolveResult, NsReader};

use super::{structure, Result, W};
use crate::edit::{
    readback,
    xml::{escape, Patches},
    zip,
};
use crate::package::{Node, Package, Positions, Span, UnreadParts};
use crate::{DocumentText, EditAuthor, EditRefusal, Limits};

pub(super) struct Revisions {
    unavailable: HashSet<i32>,
    authored: HashSet<i32>,
    next: i32,
    author: String,
    date: String,
}

impl Revisions {
    pub(super) fn scan(bytes: &[u8], limits: &Limits, author: EditAuthor<'_>) -> Result<Self> {
        if !author.fits_transport()
            || author.name.trim().is_empty()
            || author.name.contains(['\n', '\r', '\t'])
            || !word_date(author.date)
        {
            return Err(EditRefusal::TrackingAuthor);
        }
        let name = escape(author.name).map_err(|_| EditRefusal::TrackingAuthor)?;
        let mut package = Package::open(bytes, limits)?;
        package.office_main(super::WORD_TYPES, &mut UnreadParts::default())?;
        let names = package.xml_part_names()?;
        let mut unavailable = HashSet::new();
        for name in names {
            let part = package.xml(&name)?;
            unavailable.extend(
                std::iter::once(&*part)
                    .chain(part.descendants())
                    .filter_map(id),
            );
        }
        Ok(Self {
            unavailable,
            authored: HashSet::new(),
            next: 0,
            author: name.into_owned(),
            date: author.date.into(),
        })
    }

    pub(super) fn fragment_id(&mut self) -> Result<i32> {
        while self.unavailable.contains(&self.next) {
            self.next = self.next.checked_add(1).ok_or(EditRefusal::Limit)?;
        }
        self.unavailable.insert(self.next);
        Ok(self.next)
    }

    pub(super) fn mark(
        &mut self,
        names: &Names,
        tag: &str,
        content: Option<&str>,
    ) -> Result<String> {
        let id = self.fragment_id()?;
        self.authored.insert(id);
        let Names { prefix, uri } = names;
        let mut result = format!("<{prefix}:{tag} xmlns:{prefix}=\"{uri}\" {prefix}:id=\"{id}\" {prefix}:author=\"{}\" {prefix}:date=\"{}\"", self.author, self.date);
        if let Some(content) = content {
            result.push_str(&format!(">{content}</{prefix}:{tag}>"));
        } else {
            result.push_str("/>");
        }
        Ok(result)
    }

    pub(super) fn ids(&self) -> &HashSet<i32> {
        &self.authored
    }

    pub(super) fn owns_paragraph_mark(&self, node: &Node) -> bool {
        matches!(node.name.as_str(), "ins" | "del")
            && node.ns == W
            && id(node).is_some_and(|id| self.authored.contains(&id))
            && node.attr(W, "date") == Some(self.date.as_str())
            && quick_xml::escape::unescape(&self.author)
                .is_ok_and(|name| node.attr(W, "author") == Some(name.as_ref()))
    }
}

pub(super) fn read_rejected<'a>(
    bytes: &[u8],
    changed_parts: impl Iterator<Item = &'a str>,
    ids: &HashSet<i32>,
    limits: &Limits,
) -> Result<DocumentText> {
    let mut package = Package::open(bytes, limits)?;
    let mut rejected = BTreeMap::new();
    for entry in changed_parts {
        let source = package.part_bytes(entry)?;
        let xml = std::str::from_utf8(&source).map_err(|_| EditRefusal::ProofRead)?;
        let tree = package.position_part(&source)?;
        let positions = tree.positions().ok_or(EditRefusal::ProofStructure)?;
        let mut patches = Patches::default();
        let part = Rejection {
            xml,
            positions,
            ids,
        };
        part.walk(&tree, &mut patches)?;
        rejected.insert(
            entry.to_owned(),
            patches.apply(&source, limits.unpacked_bytes)?,
        );
    }
    let rejected = zip::replace(bytes, rejected, limits.file_bytes)?;
    readback(super::super::read(&rejected, limits))
}

pub(super) fn prove_rejected(
    bytes: &[u8],
    changed: &[String],
    ids: &HashSet<i32>,
    original: &str,
    limits: &Limits,
) -> Result<()> {
    let text = read_rejected(bytes, changed.iter().map(String::as_str), ids, limits)?;
    crate::edit::prove_exact(original, &text.text)
}

/// Use the same rejection rules on a neighbor that shares a tracked paragraph
/// boundary with the change. The caller checks the resulting element's bytes.
pub(super) fn reject_neighbor(
    xml: &str,
    positions: &Positions,
    node: &Node,
    ids: &HashSet<i32>,
) -> Result<Vec<u8>> {
    let mut patches = Patches::default();
    let part = Rejection {
        xml,
        positions,
        ids,
    };
    part.walk(node, &mut patches)?;
    patches.project(xml.as_bytes(), part.span(node)?.whole())
}

fn id(node: &Node) -> Option<i32> {
    node.attr(W, "id")?.trim().parse().ok()
}

fn word_date(date: &str) -> bool {
    let bytes = date.as_bytes();
    if !matches!(
        bytes,
        [
            _,
            _,
            _,
            _,
            b'-',
            _,
            _,
            b'-',
            _,
            _,
            b'T',
            _,
            _,
            b':',
            _,
            _,
            b':',
            _,
            _,
            b'Z'
        ]
    ) {
        return false;
    }
    let number = |a, b| {
        date.get(a..b)
            .filter(|s| s.bytes().all(|b| b.is_ascii_digit()))?
            .parse::<u16>()
            .ok()
    };
    let Some((year, month, day)) = number(0, 4)
        .zip(number(5, 7))
        .zip(number(8, 10))
        .map(|((year, month), day)| (year, month, day))
    else {
        return false;
    };
    let days = match month {
        2 if year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400)) => {
            29
        }
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        _ => return false,
    };
    year != 0
        && (1..=days).contains(&day)
        && number(11, 13).is_some_and(|hour| hour < 24)
        && number(14, 16).is_some_and(|minute| minute < 60)
        && number(17, 19).is_some_and(|second| second < 60)
}

pub(super) struct Names {
    prefix: String,
    uri: &'static str,
}

impl Names {
    pub(super) fn read(xml: &str) -> Result<Self> {
        const TRANSITIONAL: &str = "http://schemas.openxmlformats.org/wordprocessingml/2006/main";
        const STRICT: &str = "http://purl.oclc.org/ooxml/wordprocessingml/main";
        let mut reader = NsReader::from_str(xml);
        let uri = loop {
            match reader.read_event().map_err(|_| EditRefusal::Damaged)? {
                Event::Start(tag) => {
                    let (ResolveResult::Bound(ns), _) =
                        reader.resolver().resolve_element(tag.name())
                    else {
                        return Err(EditRefusal::Damaged);
                    };
                    break if ns.as_ref() == STRICT.as_bytes() {
                        STRICT
                    } else if ns.as_ref() == TRANSITIONAL.as_bytes() {
                        TRANSITIONAL
                    } else {
                        return Err(EditRefusal::Damaged);
                    };
                }
                Event::Eof => return Err(EditRefusal::Damaged),
                _ => {}
            }
        };
        // Never shadow a prefix that unchanged descendant markup might use.
        let prefix = std::iter::once("aftrev".to_owned())
            .chain((0..).map(|id| format!("aftrev{id}")))
            .find(|prefix| !xml.contains(&format!("{prefix}:")))
            .ok_or(EditRefusal::Limit)?;
        Ok(Self { prefix, uri })
    }
}

struct Rejection<'a> {
    xml: &'a str,
    positions: &'a Positions,
    ids: &'a HashSet<i32>,
}

impl Rejection<'_> {
    fn own(&self, node: &Node) -> bool {
        id(node).is_some_and(|id| self.ids.contains(&id))
    }

    fn walk(&self, parent: &Node, patches: &mut Patches) -> Result<()> {
        for node in parent.elements() {
            if node.is(W, "tr")
                && node
                    .child(W, "trPr")
                    .and_then(|props| props.child(W, "ins"))
                    .is_some_and(|mark| self.own(mark))
            {
                patches.replace(self.span(node)?.whole(), String::new());
            } else if node.is(W, "ins") && self.own(node) {
                let span = self.span(node)?;
                if parent.is(W, "rPr") {
                    // Rejecting an inserted break removes that break. Let the
                    // accepted-view reader do the same join as for a deletion.
                    patches.replace(span.whole(), self.renamed(node, "del")?);
                } else {
                    patches.replace(span.whole(), String::new());
                }
            } else if node.is(W, "del") && self.own(node) {
                let span = self.span(node)?;
                patches.replace(span.start as usize..span.open as usize, String::new());
                if !parent.is(W, "rPr") {
                    patches.replace(span.close as usize..span.end as usize, String::new());
                    for text in node.descendants().filter(|n| n.is(W, "delText")) {
                        patches.replace(self.span(text)?.whole(), self.renamed(text, "t")?);
                    }
                }
            } else {
                self.walk(node, patches)?;
            }
        }
        Ok(())
    }

    fn span(&self, node: &Node) -> Result<Span> {
        self.positions.get(node).ok_or(EditRefusal::ProofStructure)
    }

    fn renamed(&self, node: &Node, to: &str) -> Result<String> {
        renamed(
            self.xml,
            self.span(node)?,
            structure::prefix(self.xml, self.positions, node)?,
            &node.name,
            to,
        )
    }
}

pub(super) fn renamed(xml: &str, span: Span, prefix: &str, from: &str, to: &str) -> Result<String> {
    let Span {
        start,
        open,
        close,
        end,
    } = span;
    let start = start as usize + 1 + prefix.len();
    let tail = xml
        .get(start + from.len()..open as usize)
        .ok_or(EditRefusal::Damaged)?;
    let mut renamed = format!("<{prefix}{to}{tail}");
    if close != end {
        let content = xml
            .get(open as usize..close as usize)
            .ok_or(EditRefusal::Damaged)?;
        renamed.push_str(content);
        let close = close as usize + 2 + prefix.len() + from.len();
        let tail = xml.get(close..end as usize).ok_or(EditRefusal::Damaged)?;
        renamed.push_str(&format!("</{prefix}{to}{tail}"));
    }
    Ok(renamed)
}

pub(super) fn retag_id(opening: &str, node: &Node, replacement: i32) -> Result<String> {
    let original = node.attr(W, "id").ok_or(EditRefusal::Damaged)?;
    let mut reader = quick_xml::Reader::from_str(opening);
    let (Event::Start(tag) | Event::Empty(tag)) =
        reader.read_event().map_err(|_| EditRefusal::Damaged)?
    else {
        return Err(EditRefusal::Damaged);
    };
    let mut match_at = None;
    for attr in tag.attributes() {
        let attr = attr.map_err(|_| EditRefusal::Damaged)?;
        if attr.key.local_name().as_ref() == b"id"
            && attr
                .decode_and_unescape_value(reader.decoder())
                .is_ok_and(|value| value == original)
        {
            let at = (attr.value.as_ptr() as usize)
                .checked_sub(opening.as_ptr() as usize)
                .filter(|&at| at.saturating_add(attr.value.len()) <= opening.len())
                .ok_or(EditRefusal::Damaged)?;
            if match_at.replace(at..at + attr.value.len()).is_some() {
                return Err(EditRefusal::UnsupportedStructure);
            }
        }
    }
    let mut result = opening.to_owned();
    result.replace_range(
        match_at.ok_or(EditRefusal::Damaged)?,
        &replacement.to_string(),
    );
    Ok(result)
}
