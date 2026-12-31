use std::collections::{BTreeMap, BTreeSet};

use crate::edit::xml::escape;
use crate::package::{Node, Ns, Package, Tree};
use crate::EditRefusal;

use super::xml::{one, qname, raw, span, whole};
use super::{Result, DAMAGED};

pub(super) struct Rich {
    runs: Vec<(String, String)>,
    complex: bool,
}

impl Rich {
    pub fn parse(tree: &Tree, node: &Node, bytes: &[u8]) -> Result<Option<Self>> {
        let mut rich = Self {
            runs: Vec::new(),
            complex: false,
        };
        for child in node.elements() {
            if child.is(Ns::Sheet, "r") {
                let Some(text) = one(child, "t")? else {
                    return Err(DAMAGED);
                };
                let mut properties = "";
                if let Some(style) = one(child, "rPr")? {
                    // This style is copied under an explicit SpreadsheetML
                    // namespace. Only simple, portable run properties fit there.
                    let position = span(tree, style)?;
                    if simple_style(tree, style, bytes)? {
                        properties = raw(bytes, whole(position))?;
                    } else {
                        rich.complex = true;
                    }
                }
                rich.complex |= child
                    .elements()
                    .any(|entry| !entry.is(Ns::Sheet, "rPr") && !entry.is(Ns::Sheet, "t"))
                    || text.elements().next().is_some();
                rich.runs.push((text.text(), properties.to_owned()));
            } else if !child.is(Ns::Sheet, "t") {
                rich.complex = true;
            }
        }
        Ok((rich.complex || !rich.runs.is_empty()).then_some(rich))
    }

    pub fn rewrite(&self, old: &str, new: &str) -> Result<Option<String>> {
        let (left, right) = unchanged(old, new);
        if left == 0 && right == 0 {
            return Ok(None);
        }
        if self.complex
            || self
                .runs
                .iter()
                .map(|(text, _)| text.as_str())
                .collect::<String>()
                != old
        {
            return Err(EditRefusal::RichCell);
        }
        let end = old.len() - right;
        let replacement = &new[left..new.len() - right];
        let mut offset = 0;
        let mut rewritten = false;
        let mut result = String::new();
        for (text, properties) in &self.runs {
            let next = offset + text.len();
            let content = if !rewritten && offset <= left && end <= next {
                rewritten = true;
                format!(
                    "{}{replacement}{}",
                    &text[..left - offset],
                    &text[end - offset..]
                )
            } else {
                text.clone()
            };
            if !content.is_empty() {
                result.push_str(&format!(
                    "<r>{properties}<t xml:space=\"preserve\">{}</t></r>",
                    escape(&content)?
                ));
            }
            offset = next;
        }
        if !rewritten {
            return Err(EditRefusal::RichCell);
        }
        Ok(Some(result))
    }
}

fn simple_style(tree: &Tree, node: &Node, bytes: &[u8]) -> Result<bool> {
    let style = raw(bytes, whole(span(tree, node)?))?;
    if qname(bytes, span(tree, node)?)? != "rPr" || style.contains("xmlns") {
        return Ok(false);
    }
    for property in node.elements() {
        if property.ns != Ns::Sheet
            || qname(bytes, span(tree, property)?)? != property.name
            || property.elements().next().is_some()
        {
            return Ok(false);
        }
    }
    Ok(true)
}

fn unchanged(old: &str, new: &str) -> (usize, usize) {
    let left = old
        .chars()
        .zip(new.chars())
        .take_while(|(a, b)| a == b)
        .map(|(ch, _)| ch.len_utf8())
        .sum();
    let right = old[left..]
        .chars()
        .rev()
        .zip(new[left..].chars().rev())
        .take_while(|(a, b)| a == b)
        .map(|(ch, _)| ch.len_utf8())
        .sum();
    (left, right)
}

pub(super) fn shared(
    package: &mut Package<'_>,
    path: &str,
    need: &BTreeSet<usize>,
) -> Result<BTreeMap<usize, Rich>> {
    let mut result = BTreeMap::new();
    if need.is_empty() {
        return Ok(result);
    }
    let bytes = package.part_bytes(path)?;
    let tree = package.position_part(&bytes)?;
    if !tree.is(Ns::Sheet, "sst") {
        return Err(DAMAGED);
    }
    for (index, node) in tree.children(Ns::Sheet, "si").enumerate() {
        if need.contains(&index) {
            if let Some(rich) = Rich::parse(&tree, node, &bytes)? {
                result.insert(index, rich);
            }
        }
    }
    Ok(result)
}
