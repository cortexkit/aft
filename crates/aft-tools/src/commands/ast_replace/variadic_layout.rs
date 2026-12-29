use std::cell::OnceCell;
use std::collections::HashMap;
use std::ops::Range;

use ast_grep_core::matcher::{MatcherExt, PatternNode};
use ast_grep_core::meta_var::MetaVariable;
use ast_grep_core::replacer::Replacer;
use ast_grep_core::tree_sitter::{LanguageExt, StrDoc};
use ast_grep_core::{Node, NodeMatch, Pattern};

use crate::edit::LineEnding;

pub(super) struct Layout<'a> {
    probe: Pattern,
    slots: Vec<Slot<'a>>,
}

struct Slot<'a> {
    name: &'a str,
    span: Range<usize>,
    pair: (&'static str, &'static str),
}

impl<'a> Layout<'a> {
    pub(super) fn new(pattern: &str, template: &'a str, compiled: &Pattern) -> Option<Self> {
        if !template.contains("$$$") {
            return None;
        }
        let pattern_slots = delimited_slots(pattern);
        let mut candidates = delimited_slots(template);
        candidates.retain(|name, slot| {
            slot.as_ref()
                .zip(pattern_slots.get(name).and_then(Option::as_ref))
                .is_some_and(|(a, b)| a.pair == b.pair)
        });
        if candidates.is_empty() {
            return None;
        }

        let mut probe = compiled.clone();
        let mut slots = Vec::new();
        widen_captures(&mut probe.node, &mut candidates, &mut slots);
        slots.sort_by_key(|slot| slot.span.start);
        (!slots.is_empty()).then_some(Self { probe, slots })
    }
}

// Text determines adjacency (ASTs omit whitespace). Keep all occurrences in
// the count, even ones that cannot preserve layout on their own.
fn delimited_slots(text: &str) -> HashMap<&str, Option<Slot<'_>>> {
    let mut slots = HashMap::new();
    let bytes = text.as_bytes();
    let mut offset = 0;
    while let Some(dollar) = text[offset..].find('$') {
        let start = offset + dollar;
        let sigils = bytes[start..].iter().take_while(|&&b| b == b'$').count();
        let name_start = start + sigils;
        let name_len = bytes[name_start..]
            .iter()
            .take_while(|b| matches!(b, b'A'..=b'Z' | b'0'..=b'9' | b'_'))
            .count();
        offset = name_start + name_len;
        if name_len == 0 {
            continue;
        }
        let name = &text[name_start..offset];
        let pair = match (start.checked_sub(1).map(|p| bytes[p]), bytes.get(offset)) {
            (Some(b'('), Some(b')')) => Some(("(", ")")),
            (Some(b'['), Some(b']')) => Some(("[", "]")),
            (Some(b'{'), Some(b'}')) => Some(("{", "}")),
            _ => None,
        };
        slots
            .entry(name)
            .and_modify(|slot| *slot = None)
            .or_insert_with(|| {
                pair.filter(|_| sigils == 3).map(|pair| Slot {
                    name,
                    span: start..offset,
                    pair,
                })
            });
    }
    slots
}

fn widen_captures<'a>(
    node: &mut PatternNode,
    candidates: &mut HashMap<&'a str, Option<Slot<'a>>>,
    slots: &mut Vec<Slot<'a>>,
) {
    let PatternNode::Internal { children, .. } = node else {
        return;
    };
    for child in children.iter_mut() {
        widen_captures(child, candidates, slots);
    }
    for i in (0..children.len().saturating_sub(2)).rev() {
        let PatternNode::MetaVar {
            meta_var: MetaVariable::MultiCapture(name),
        } = &children[i + 1]
        else {
            continue;
        };
        let Some(Some(slot)) = candidates.get(name.as_str()) else {
            continue;
        };
        if terminal(&children[i], slot.pair.0) && terminal(&children[i + 2], slot.pair.1) {
            // ast-grep skips a trailing unnamed pattern token after an ellipsis
            // and excludes one node from the end of the capture. Omitting that
            // token in a second match exposes the closing delimiter, even if
            // the original capture was empty. Only the original pattern picks edits.
            slots.push(candidates.remove(name.as_str()).flatten().unwrap());
            children.remove(i + 2);
        }
    }
}

fn terminal(node: &PatternNode, delimiter: &str) -> bool {
    matches!(node, PatternNode::Terminal { text, is_named: false, .. } if text == delimiter)
}

pub(super) struct Rewrite<'a> {
    template: &'a str,
    layout: Option<&'a Layout<'a>>,
    source: &'a str,
    line_ending: OnceCell<LineEnding>,
}

impl<L: LanguageExt> Replacer<StrDoc<L>> for Rewrite<'_> {
    fn generate_replacement(&self, matched: &NodeMatch<'_, StrDoc<L>>) -> Vec<u8> {
        if let Some(layout) = self.layout {
            if let Some(probed) = layout.probe.match_node(matched.get_node().clone()) {
                if let Some(result) = self.copy_layout(matched, &probed, &layout.slots) {
                    return result.into_bytes();
                }
            }
        }
        let mut result = self.template.generate_replacement(matched);
        normalize(&mut result, self.line_ending());
        result
    }
}

impl<'a> Rewrite<'a> {
    pub(super) fn new(template: &'a str, layout: Option<&'a Layout<'a>>, source: &'a str) -> Self {
        Self {
            template,
            layout,
            source,
            line_ending: OnceCell::new(),
        }
    }

    fn line_ending(&self) -> LineEnding {
        *self
            .line_ending
            .get_or_init(|| LineEnding::dominant(self.source))
    }

    fn copy_layout<L: LanguageExt>(
        &self,
        matched: &NodeMatch<'_, StrDoc<L>>,
        probed: &NodeMatch<'_, StrDoc<L>>,
        slots: &[Slot<'_>],
    ) -> Option<String> {
        // Give the normal fixer a single-line marker. Inserting the source
        // slice afterwards keeps it out of both reindentation and newline
        // normalization, without interfering with other metavariables.
        let mut template = String::new();
        let mut replacements = Vec::new();
        let mut offset = 0;
        for slot in slots {
            let Some(interior) = source_interior(matched, probed, slot) else {
                continue;
            };
            let marker = format!("\0AFT{}\0", replacements.len());
            template.push_str(&self.template[offset..slot.span.start]);
            template.push_str(&marker);
            replacements.push((marker, self.source.get(interior)?));
            offset = slot.span.end;
        }
        if replacements.is_empty() {
            return None;
        }
        template.push_str(&self.template[offset..]);
        let generated = String::from_utf8(template.as_str().generate_replacement(matched)).ok()?;
        let generated = self.line_ending().normalize(&generated);

        let mut result = String::new();
        let mut remaining = generated.as_ref();
        for (marker, source) in replacements {
            // A literal marker in a template or another capture is not ours.
            let mut offsets = generated.match_indices(&marker);
            offsets.next()?;
            if offsets.next().is_some() {
                return None;
            }
            let (before, after) = remaining.split_once(&marker)?;
            result.push_str(before);
            result.push_str(source);
            remaining = after;
        }
        result.push_str(remaining);
        Some(result)
    }
}

fn source_interior<L: LanguageExt>(
    matched: &NodeMatch<'_, StrDoc<L>>,
    probed: &NodeMatch<'_, StrDoc<L>>,
    slot: &Slot<'_>,
) -> Option<Range<usize>> {
    let captured = matched.get_env().get_multiple_matches(slot.name);
    let widened = probed.get_env().get_multiple_matches(slot.name);
    let (close, prefix) = widened.split_last()?;
    if prefix.len() != captured.len()
        || !prefix
            .iter()
            .zip(&captured)
            .all(|(a, b)| a.node_id() == b.node_id())
    {
        return None;
    }
    let open = widened.first()?.prev()?;
    if source_delimiter(&open, slot.pair.0) && source_delimiter(close, slot.pair.1) {
        Some(open.range().end..close.range().start)
    } else {
        None
    }
}

fn source_delimiter<L: LanguageExt>(node: &Node<'_, StrDoc<L>>, delimiter: &str) -> bool {
    !node.is_named() && node.kind() == delimiter && node.text() == delimiter
}

pub(super) fn normalize(bytes: &mut Vec<u8>, line_ending: LineEnding) {
    if let Ok(text) = std::str::from_utf8(bytes) {
        if let std::borrow::Cow::Owned(text) = line_ending.normalize(text) {
            *bytes = text.into_bytes();
        }
    }
}
