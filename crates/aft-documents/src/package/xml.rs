use std::cell::Cell;
use std::collections::HashMap;
use std::io::{BufRead, Read};
use std::ops::Deref;
use std::rc::Rc;

use quick_xml::escape::resolve_xml_entity;
use quick_xml::events::{BytesStart, Event};
use quick_xml::name::ResolveResult;
use quick_xml::reader::NsReader;

use super::{damaged, Result};
use crate::DocumentError;

const MAX_DEPTH: usize = 128;
const MAX_ATTRIBUTES: usize = 256;
const MAX_BINDINGS: usize = 256;
const MAX_TOKEN: usize = 8 << 20;
pub(super) const TREE_BUDGET: usize = 400 << 20;

pub(crate) struct Tree {
    root: Node,
    remaining: Rc<Cell<usize>>,
    cost: usize,
    positions: Option<Positions>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Span {
    pub start: u32,
    pub open: u32,
    pub close: u32,
    pub end: u32,
}

impl Span {
    pub(crate) fn whole(self) -> std::ops::Range<usize> {
        self.start as usize..self.end as usize
    }
}

pub(crate) struct Positions {
    root: Span,
    children: HashMap<*const Node, Span>,
}

impl Positions {
    pub(crate) fn get(&self, node: &Node) -> Option<Span> {
        self.children.get(&std::ptr::from_ref(node)).copied()
    }
}

impl Tree {
    pub(crate) fn positions(&self) -> Option<&Positions> {
        self.positions.as_ref()
    }

    pub(crate) fn root_span(&self) -> Option<Span> {
        self.positions.as_ref().map(|positions| positions.root)
    }
}

impl Deref for Tree {
    type Target = Node;

    fn deref(&self) -> &Node {
        &self.root
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        self.remaining.set(self.remaining.get() + self.cost);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Ns {
    None,
    Other,
    PackageRels,
    ContentTypes,
    Core,
    Rel,
    Dc,
    Word,
    Word2010,
    Math,
    Sheet,
    Presentation,
    Drawing,
    Chart,
    Mc,
    Vml,
    Container,
    Opf,
    Epub,
    Ncx,
    Html,
    Svg,
    Enc,
    OdfOffice,
    OdfText,
    OdfTable,
    OdfDraw,
    OdfStyle,
    OdfPresentation,
    OdfManifest,
    OdfSvg,
    XLink,
    Xml,
}

impl Ns {
    fn resolve(value: ResolveResult<'_>) -> Result<Self> {
        let binding = match value {
            ResolveResult::Unbound => return Ok(Self::None),
            ResolveResult::Unknown(_) => return Err(damaged("undeclared XML namespace")),
            ResolveResult::Bound(binding) => binding,
        };
        Ok(match binding.as_ref() {
            b"http://schemas.openxmlformats.org/package/2006/relationships" => Self::PackageRels,
            b"http://schemas.openxmlformats.org/package/2006/content-types" => Self::ContentTypes,
            b"http://schemas.openxmlformats.org/package/2006/metadata/core-properties" => {
                Self::Core
            }
            b"http://schemas.openxmlformats.org/officeDocument/2006/relationships"
            | b"http://purl.oclc.org/ooxml/officeDocument/relationships" => Self::Rel,
            b"http://purl.org/dc/elements/1.1/" => Self::Dc,
            b"http://schemas.openxmlformats.org/wordprocessingml/2006/main"
            | b"http://purl.oclc.org/ooxml/wordprocessingml/main" => Self::Word,
            b"http://schemas.microsoft.com/office/word/2010/wordml" => Self::Word2010,
            b"http://schemas.openxmlformats.org/officeDocument/2006/math"
            | b"http://purl.oclc.org/ooxml/officeDocument/math" => Self::Math,
            b"http://schemas.openxmlformats.org/spreadsheetml/2006/main"
            | b"http://purl.oclc.org/ooxml/spreadsheetml/main" => Self::Sheet,
            b"http://schemas.openxmlformats.org/presentationml/2006/main"
            | b"http://purl.oclc.org/ooxml/presentationml/main" => Self::Presentation,
            b"http://schemas.openxmlformats.org/drawingml/2006/main"
            | b"http://purl.oclc.org/ooxml/drawingml/main" => Self::Drawing,
            b"http://schemas.openxmlformats.org/drawingml/2006/chart"
            | b"http://purl.oclc.org/ooxml/drawingml/chart" => Self::Chart,
            b"http://schemas.openxmlformats.org/markup-compatibility/2006" => Self::Mc,
            b"urn:schemas-microsoft-com:vml" => Self::Vml,
            b"urn:oasis:names:tc:opendocument:xmlns:container" => Self::Container,
            b"http://www.idpf.org/2007/opf" => Self::Opf,
            b"http://www.idpf.org/2007/ops" => Self::Epub,
            b"http://www.daisy.org/z3986/2005/ncx/" => Self::Ncx,
            b"http://www.w3.org/1999/xhtml" => Self::Html,
            b"http://www.w3.org/2000/svg" => Self::Svg,
            b"http://www.w3.org/2001/04/xmlenc#" => Self::Enc,
            b"urn:oasis:names:tc:opendocument:xmlns:office:1.0" => Self::OdfOffice,
            b"urn:oasis:names:tc:opendocument:xmlns:text:1.0" => Self::OdfText,
            b"urn:oasis:names:tc:opendocument:xmlns:table:1.0" => Self::OdfTable,
            b"urn:oasis:names:tc:opendocument:xmlns:drawing:1.0" => Self::OdfDraw,
            b"urn:oasis:names:tc:opendocument:xmlns:style:1.0" => Self::OdfStyle,
            b"urn:oasis:names:tc:opendocument:xmlns:presentation:1.0" => Self::OdfPresentation,
            b"urn:oasis:names:tc:opendocument:xmlns:manifest:1.0" => Self::OdfManifest,
            b"urn:oasis:names:tc:opendocument:xmlns:svg-compatible:1.0" => Self::OdfSvg,
            b"http://www.w3.org/1999/xlink" => Self::XLink,
            b"http://www.w3.org/XML/1998/namespace" => Self::Xml,
            _ => Self::Other,
        })
    }
}

pub(crate) struct Node {
    pub(crate) ns: Ns,
    pub(crate) name: String,
    pub(crate) content: Vec<Content>,
    attrs: Vec<(Ns, String, String)>,
    bindings: usize,
}

pub(crate) enum Content {
    Element(Node),
    Text(String),
}

impl Node {
    pub(crate) fn same_properties(&self, other: &Self) -> bool {
        self.ns == other.ns
            && self.name == other.name
            && self.attrs.len() == other.attrs.len()
            && self
                .attrs
                .iter()
                .all(|(ns, key, value)| other.attr(*ns, key) == Some(value))
            && self
                .content
                .iter()
                .filter_map(property_text)
                .eq(other.content.iter().filter_map(property_text))
            && self.elements().count() == other.elements().count()
            && self
                .elements()
                .zip(other.elements())
                .all(|(a, b)| a.same_properties(b))
    }

    pub(crate) fn is(&self, ns: Ns, name: &str) -> bool {
        self.ns == ns && self.name == name
    }

    pub(crate) fn attr(&self, ns: Ns, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(space, local, _)| *space == ns && local == name)
            .map(|(_, _, value)| value.as_str())
    }

    pub(crate) fn required(&self, ns: Ns, name: &str) -> Result<&str> {
        self.attr(ns, name)
            .ok_or_else(|| damaged("required XML attribute is missing"))
    }

    pub(crate) fn elements(&self) -> impl Iterator<Item = &Node> {
        self.content.iter().filter_map(element)
    }

    pub(crate) fn children<'a>(&'a self, ns: Ns, name: &'a str) -> impl Iterator<Item = &'a Node> {
        self.elements().filter(move |node| node.is(ns, name))
    }

    pub(crate) fn child(&self, ns: Ns, name: &str) -> Option<&Node> {
        self.elements().find(|node| node.is(ns, name))
    }

    pub(crate) fn descendants(&self) -> impl Iterator<Item = &Node> {
        let mut stack = vec![self.content.iter()];
        std::iter::from_fn(move || loop {
            if let Some(node) = stack.last_mut()?.find_map(element) {
                stack.push(node.content.iter());
                return Some(node);
            }
            stack.pop();
        })
    }

    pub(crate) fn descendant(&self, ns: Ns, name: &str) -> Option<&Node> {
        self.descendants().find(|node| node.is(ns, name))
    }

    pub(crate) fn text(&self) -> String {
        let mut text = String::new();
        self.append_text(&mut text);
        text
    }

    fn append_text(&self, text: &mut String) {
        for item in &self.content {
            match item {
                Content::Element(child) => child.append_text(text),
                Content::Text(value) => text.push_str(value),
            }
        }
    }
}

fn property_text(content: &Content) -> Option<&str> {
    match content {
        Content::Text(text) if !text.trim().is_empty() => Some(text),
        _ => None,
    }
}

fn element(item: &Content) -> Option<&Node> {
    match item {
        Content::Element(node) => Some(node),
        Content::Text(_) => None,
    }
}

pub(super) fn parse(input: impl BufRead, remaining: &Rc<Cell<usize>>) -> Result<Tree> {
    parse_inner::<false>(input, remaining)
}

pub(super) fn parse_positioned(input: impl BufRead, remaining: &Rc<Cell<usize>>) -> Result<Tree> {
    parse_inner::<true>(input, remaining)
}

fn parse_inner<const POSITIONED: bool>(
    input: impl BufRead,
    remaining: &Rc<Cell<usize>>,
) -> Result<Tree> {
    let mut reader = NsReader::from_reader(TokenInput {
        input,
        remaining: MAX_TOKEN,
    });
    let mut buf = Vec::new();
    let mut stack = Vec::new();
    let mut root = None;
    let mut budget = remaining.get();
    let mut bindings = 0;
    let mut doctype = false;
    let mut spans = Vec::new();
    let mut active = Vec::new();
    loop {
        buf.clear();
        reader.get_mut().remaining = MAX_TOKEN;
        let before = if POSITIONED {
            reader.buffer_position() as u32
        } else {
            0
        };
        let event = reader.read_event_into(&mut buf);
        let after = if POSITIONED {
            reader.buffer_position() as u32
        } else {
            0
        };
        if reader.get_ref().remaining == 0 && event.is_err() {
            return Err(xml_limit("XML token"));
        }
        match event.map_err(|_| damaged("invalid XML"))? {
            Event::Start(start) => {
                if stack.len() == MAX_DEPTH {
                    return Err(xml_limit("XML nesting"));
                }
                let node = node(&reader, &start, &mut budget, MAX_BINDINGS - bindings)?;
                if POSITIONED {
                    charge(&mut budget, 6 * std::mem::size_of::<Span>())?;
                    active.push(spans.len());
                    spans.push(Span {
                        start: before,
                        open: after,
                        close: after,
                        end: after,
                    });
                }
                bindings += node.bindings;
                stack.push(node);
            }
            Event::Empty(start) => {
                if stack.len() == MAX_DEPTH {
                    return Err(xml_limit("XML nesting"));
                }
                let node = node(&reader, &start, &mut budget, MAX_BINDINGS - bindings)?;
                if POSITIONED {
                    charge(&mut budget, 6 * std::mem::size_of::<Span>())?;
                    spans.push(Span {
                        start: before,
                        open: after,
                        close: after,
                        end: after,
                    });
                }
                attach(node, &mut stack, &mut root)?;
            }
            Event::End(_) => {
                let node = stack
                    .pop()
                    .ok_or_else(|| damaged("unexpected XML end tag"))?;
                bindings -= node.bindings;
                if POSITIONED {
                    let span = &mut spans[active
                        .pop()
                        .ok_or_else(|| damaged("unexpected XML end tag"))?];
                    span.close = before;
                    span.end = after;
                }
                attach(node, &mut stack, &mut root)?;
            }
            Event::Text(text) => {
                let value = text
                    .xml_content()
                    .map_err(|_| damaged("invalid XML text encoding"))?;
                add_text(&value, &mut stack, &mut budget)?;
            }
            Event::CData(text) => {
                let value = text
                    .xml_content()
                    .map_err(|_| damaged("invalid XML text encoding"))?;
                add_text(&value, &mut stack, &mut budget)?;
            }
            Event::GeneralRef(reference) => {
                let name = reference
                    .decode()
                    .map_err(|_| damaged("invalid XML reference"))?;
                let mut numeric = [0; 4];
                let value = match reference
                    .resolve_char_ref()
                    .map_err(|_| damaged("invalid XML character reference"))?
                {
                    Some(ch) => ch.encode_utf8(&mut numeric),
                    None => match resolve_xml_entity(&name) {
                        Some(value) => value,
                        // Keep the surrounding text without expanding either
                        // declarations from the document type definition.
                        None if doctype => continue,
                        None => return Err(damaged("unknown XML entity")),
                    },
                };
                add_text(value, &mut stack, &mut budget)?;
            }
            Event::Eof if stack.is_empty() => {
                let root = root.ok_or_else(|| damaged("XML has no root element"))?;
                // Child elements don't move when the tree is returned. Keep
                // the root's byte range separately because its address changes.
                let positions = POSITIONED.then(|| Positions {
                    root: spans[0],
                    children: root
                        .descendants()
                        .map(std::ptr::from_ref)
                        .zip(spans.into_iter().skip(1))
                        .collect(),
                });
                let cost = remaining.replace(budget) - budget;
                return Ok(Tree {
                    root,
                    remaining: Rc::clone(remaining),
                    cost,
                    positions,
                });
            }
            Event::Eof => return Err(damaged("incomplete XML")),
            Event::DocType(_) if !POSITIONED && stack.is_empty() && root.is_none() && !doctype => {
                doctype = true
            }
            Event::DocType(_) => return Err(damaged("misplaced XML doctype")),
            _ => {}
        }
    }
}

fn node(
    reader: &NsReader<impl BufRead>,
    start: &BytesStart<'_>,
    budget: &mut usize,
    available_bindings: usize,
) -> Result<Node> {
    // Bound the uniqueness and namespace lookups before doing either of them.
    let mut bindings = 0;
    let mut attributes = 0;
    for (index, attr) in start.attributes().with_checks(false).enumerate() {
        if index >= MAX_ATTRIBUTES {
            return Err(xml_limit("XML attributes"));
        }
        let attr = attr.map_err(|_| damaged("invalid XML attribute"))?;
        if attr.key.as_namespace_binding().is_some() {
            bindings += 1;
            if bindings > available_bindings {
                return Err(xml_limit("XML namespace bindings"));
            }
            charge(budget, attr.key.as_ref().len() + attr.value.len())?;
        } else {
            attributes += 1;
        }
    }
    let (space, name) = reader.resolver().resolve_element(start.name());
    let name = std::str::from_utf8(name.as_ref()).map_err(|_| damaged("invalid XML name"))?;
    charge(budget, 2 * std::mem::size_of::<Content>() + name.len())?;
    let mut node = Node {
        ns: Ns::resolve(space)?,
        name: name.into(),
        attrs: Vec::with_capacity(attributes),
        content: Vec::new(),
        bindings,
    };
    for attr in start.attributes() {
        let attr = attr.map_err(|_| damaged("invalid XML attribute"))?;
        if attr.key.as_namespace_binding().is_some() {
            continue;
        }
        let (space, name) = reader.resolver().resolve_attribute(attr.key);
        let name = std::str::from_utf8(name.as_ref())
            .map_err(|_| damaged("invalid XML attribute name"))?;
        charge(
            budget,
            std::mem::size_of::<(Ns, String, String)>() + name.len() + attr.value.len(),
        )?;
        let value = attr
            .decode_and_unescape_value_with(reader.decoder(), resolve_xml_entity)
            .map_err(|_| damaged("invalid XML attribute entity or encoding"))?;
        node.attrs
            .push((Ns::resolve(space)?, name.into(), value.into_owned()));
    }
    Ok(node)
}

fn attach(node: Node, stack: &mut [Node], root: &mut Option<Node>) -> Result<()> {
    if let Some(parent) = stack.last_mut() {
        push_content(parent, Content::Element(node));
    } else if root.replace(node).is_some() {
        return Err(damaged("XML has more than one root element"));
    }
    Ok(())
}

fn add_text(value: &str, stack: &mut [Node], budget: &mut usize) -> Result<()> {
    if let Some(parent) = stack.last_mut() {
        if let Some(Content::Text(last)) = parent.content.last_mut() {
            charge(budget, 2 * value.len())?;
            last.push_str(value);
        } else if !value.is_empty() {
            charge(budget, 2 * std::mem::size_of::<Content>() + 2 * value.len())?;
            push_content(parent, Content::Text(value.into()));
        }
    } else if !value.trim().is_empty() {
        return Err(damaged("XML text outside its root"));
    }
    Ok(())
}

fn charge(budget: &mut usize, bytes: usize) -> Result<()> {
    *budget = budget
        .checked_sub(bytes)
        .ok_or_else(|| xml_limit("XML tree"))?;
    Ok(())
}

fn push_content(node: &mut Node, item: Content) {
    // Most elements have one child. Reserve that slot rather than Vec's
    // default four so the tree budget need only cover at most double capacity.
    if node.content.capacity() == 0 {
        node.content.reserve_exact(1);
    }
    node.content.push(item);
}

fn xml_limit(what: &str) -> DocumentError {
    DocumentError::ReaderEnded {
        what: format!("{what} limit reached"),
    }
}

// A single malformed tag, text node or declaration must not grow the parser's
// scratch buffer to the entire unpacked size of the document.
struct TokenInput<R> {
    input: R,
    remaining: usize,
}

impl<R: BufRead> BufRead for TokenInput<R> {
    fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
        let buf = self.input.fill_buf()?;
        if self.remaining == 0 && !buf.is_empty() {
            return Err(std::io::Error::other("XML token limit"));
        }
        Ok(&buf[..buf.len().min(self.remaining)])
    }

    fn consume(&mut self, amount: usize) {
        self.input.consume(amount);
        self.remaining -= amount;
    }
}

impl<R: BufRead> Read for TokenInput<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let ready = self.fill_buf()?;
        let size = ready.len().min(buf.len());
        buf[..size].copy_from_slice(&ready[..size]);
        self.consume(size);
        Ok(size)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn positioned_root_has_its_own_byte_range() {
        let xml = b"<!--lead--><root><child/></root>".as_slice();
        let remaining = Rc::new(Cell::new(TREE_BUDGET));
        let tree = parse_positioned(xml, &remaining).unwrap();
        let span = tree.root_span().unwrap();
        assert_eq!(&xml[span.start as usize..span.open as usize], b"<root>");
        assert_eq!(&xml[span.close as usize..span.end as usize], b"</root>");
        let child = tree.elements().next().unwrap();
        let span = tree.positions().unwrap().get(child).unwrap();
        assert_eq!(&xml[span.start as usize..span.end as usize], b"<child/>");
    }

    #[test]
    fn package_xml_budget_covers_all_live_trees() {
        let xml = b"<root><child>value</child></root>".as_slice();
        let remaining = Rc::new(Cell::new(TREE_BUDGET));
        let first = parse(xml, &remaining).unwrap();
        let cost = TREE_BUDGET - remaining.get();
        assert!(cost > 0);
        drop(first);
        assert_eq!(remaining.get(), TREE_BUDGET);

        let remaining = Rc::new(Cell::new(cost));
        let first = parse(xml, &remaining).unwrap();
        assert!(matches!(
            parse(xml, &remaining),
            Err(DocumentError::ReaderEnded { .. })
        ));
        drop(first);
        assert!(parse(xml, &remaining).is_ok());
    }
}
