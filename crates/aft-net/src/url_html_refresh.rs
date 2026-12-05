use std::rc::Rc;

use markup5ever_rcdom::{Node, NodeData};
use url::Url;

/// Inspect the same HTML tree used for Markdown conversion, before the
/// converter discards the head. Text that only looks like a tag is inert.
pub(super) fn find_target(root: &Rc<Node>, base: &Url) -> Option<Url> {
    let mut pending = vec![Rc::clone(root)];
    while let Some(node) = pending.pop() {
        if let NodeData::Element { name, attrs, .. } = &node.data {
            if name.ns.as_ref() == "http://www.w3.org/1999/xhtml" && name.local.as_ref() == "meta" {
                let attrs = attrs.borrow();
                if attrs.iter().any(|attr| {
                    attr.name.local.as_ref() == "http-equiv"
                        && attr.value.trim().eq_ignore_ascii_case("refresh")
                }) {
                    if let Some(target) = attrs
                        .iter()
                        .find(|attr| attr.name.local.as_ref() == "content")
                        .and_then(|attr| refresh_target(&attr.value, base))
                    {
                        return Some(target);
                    }
                }
            }
        }
        pending.extend(node.children.borrow().iter().rev().cloned());
    }
    None
}

fn refresh_target(content: &str, base: &Url) -> Option<Url> {
    let content = content.trim_start();
    let separator = content.find(|ch: char| matches!(ch, ';' | ',') || ch.is_ascii_whitespace())?;
    let (delay, target) = content.split_at(separator);
    let (whole, fractional) = delay.split_once('.').unwrap_or((delay, ""));
    if whole.is_empty()
        || !whole
            .bytes()
            .chain(fractional.bytes())
            .all(|byte| byte == b'0')
    {
        return None;
    }

    let target = target.trim();
    let target = target
        .strip_prefix([';', ','])
        .unwrap_or(target)
        .trim_start();
    let target = match target.split_once('=') {
        Some((name, value)) if name.trim().eq_ignore_ascii_case("url") => value.trim(),
        _ => target,
    };
    let target = if target.starts_with('"') || target.starts_with('\'') {
        let quote = target.chars().next()?;
        target.strip_prefix(quote)?.strip_suffix(quote)?.trim()
    } else {
        target
    };
    if target.is_empty() || target.chars().any(|ch| ch.is_ascii_control()) {
        return None;
    }
    let next = base.join(target).ok()?;
    (matches!(next.scheme(), "http" | "https") && next.origin() == base.origin()).then_some(next)
}
