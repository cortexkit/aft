use std::ops::Range;

use crate::edit::xml::{escape, Patches};
use crate::package::{Node, Ns, Span, Tree};

use super::{Result, DAMAGED};

pub(super) fn span(tree: &Tree, node: &Node) -> Result<Span> {
    if std::ptr::eq(&**tree, node) {
        return tree.root_span().ok_or(DAMAGED);
    }
    tree.positions()
        .and_then(|positions| positions.get(node))
        .ok_or(DAMAGED)
}

pub(super) fn whole(span: Span) -> Range<usize> {
    span.start as usize..span.end as usize
}

pub(super) fn raw(bytes: &[u8], range: Range<usize>) -> Result<&str> {
    std::str::from_utf8(bytes.get(range).ok_or(DAMAGED)?).map_err(|_| DAMAGED)
}

pub(super) fn qname(bytes: &[u8], span: Span) -> Result<&str> {
    raw(bytes, span.start as usize + 1..span.open as usize)?
        .split([' ', '\n', '\r', '\t', '/', '>'])
        .next()
        .filter(|name| !name.is_empty())
        .ok_or(DAMAGED)
}

pub(super) fn prefix(bytes: &[u8], span: Span) -> Result<&str> {
    let name = qname(bytes, span)?;
    Ok(name.rfind(':').map_or("", |at| &name[..=at]))
}

pub(super) fn attr<'a>(node: &'a Node, name: &str) -> Option<&'a str> {
    node.attr(Ns::None, name)
}

pub(super) fn flag(node: &Node, name: &str) -> bool {
    matches!(attr(node, name), Some("1" | "true"))
}

pub(super) fn one<'a>(node: &'a Node, name: &'a str) -> Result<Option<&'a Node>> {
    let mut children = node.children(Ns::Sheet, name);
    let element = children.next();
    if children.next().is_some() {
        return Err(DAMAGED);
    }
    Ok(element)
}

pub(super) fn set_attr(
    patches: &mut Patches,
    bytes: &[u8],
    span: Span,
    key: &str,
    value: &str,
) -> Result<()> {
    let start = span.start as usize;
    let opening = raw(bytes, start..span.open as usize)?;
    let name = qname(bytes, span)?;
    let mut at = 1 + name.len();
    let value = escape(value)?;
    loop {
        let next = opening[at..].trim_start_matches([' ', '\n', '\r', '\t']);
        at = opening.len() - next.len();
        if next.starts_with(['/', '>']) {
            patches.replace(start + at..start + at, format!(" {key}=\"{value}\""));
            return Ok(());
        }
        let end = next.find([' ', '\n', '\r', '\t', '=']).ok_or(DAMAGED)?;
        let current = &next[..end];
        let rhs = next[end..]
            .trim_start()
            .strip_prefix('=')
            .ok_or(DAMAGED)?
            .trim_start();
        let quote = rhs
            .chars()
            .next()
            .filter(|ch| matches!(ch, '\'' | '"'))
            .ok_or(DAMAGED)?;
        let body = &rhs[1..];
        let value_at = opening.len() - body.len();
        let value_end = value_at + body.find(quote).ok_or(DAMAGED)?;
        if current == key {
            if opening[value_at..value_end] != value {
                patches.replace(start + value_at..start + value_end, value.into_owned());
            }
            return Ok(());
        }
        at = value_end + 1;
    }
}

pub(super) fn insert_content(
    patches: &mut Patches,
    bytes: &[u8],
    node: Span,
    content: String,
) -> Result<()> {
    if content.is_empty() {
        return Ok(());
    }
    let open = node.open as usize;
    if bytes.get(open.saturating_sub(2)..open) == Some(b"/>") {
        let name = qname(bytes, node)?;
        patches.replace(open - 2..open, format!(">{content}</{name}>"));
    } else {
        patches.replace(open..open, content);
    }
    Ok(())
}
