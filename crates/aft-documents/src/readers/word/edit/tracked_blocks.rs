use std::collections::{HashMap, HashSet};

use super::{
    revisions::{self, Names, Revisions},
    structure::{self, Action, BlockEdit, Location, ParagraphMark, Tracking},
    Block, Result, W,
};
use crate::edit::xml::Patches;
use crate::package::{Node, Positions, Span};
use crate::readers::word::{inline, paragraphs, styles::Styles};
use crate::EditRefusal;

#[allow(clippy::too_many_arguments)]
pub(super) fn patch(
    xml: &str,
    positions: &Positions,
    locations: &HashMap<Span, Location<'_>>,
    edits: Vec<BlockEdit<'_>>,
    styles: &Styles,
    names: &Names,
    revisions: &mut Revisions,
    patches: &mut Patches,
) -> Result<()> {
    let mut removed = HashSet::new();
    let mut trailing_inserts = HashMap::new();
    let mut parents = HashMap::new();
    for edit in &edits {
        let location = locations
            .get(&edit.span)
            .ok_or(EditRefusal::ProofStructure)?;
        if let Some(reason) = &location.restriction {
            return Err(reason.clone());
        }
        if location.moved || location.insertion.is_some() {
            return Err(EditRefusal::UnsupportedStructure);
        }
        if edit.block == Block::Paragraph {
            if !location.node.is(W, "p") {
                return Err(EditRefusal::UnsupportedStructure);
            }
            parents.insert(std::ptr::from_ref(location.parent), location.parent);
            match edit.action {
                Action::Remove => {
                    structure::removable(location.node)?;
                    removed.insert(edit.span);
                }
                Action::Insert { after: true, .. } => {
                    *trailing_inserts.entry(edit.span).or_insert(0_u32) += 1
                }
                _ => {}
            }
        }
    }
    let mut delete_marks = removed.clone();
    let mut tails = HashSet::new();
    for parent in parents.into_values() {
        let mut segment = Vec::new();
        for node in parent.elements() {
            if node.is(W, "p") {
                segment.push((span(positions, node)?, node));
            } else {
                terminal(&segment, &removed, &mut delete_marks, &mut tails)?;
                segment.clear();
            }
        }
        terminal(&segment, &removed, &mut delete_marks, &mut tails)?;
    }
    let mut marks: Vec<_> = trailing_inserts
        .keys()
        .copied()
        .filter(|span| tails.contains(span))
        .collect();
    marks.sort_by_key(|span| span.start);
    trailing_inserts.retain(|span, _| tails.contains(span));
    for at in marks {
        let node = locations.get(&at).ok_or(EditRefusal::ProofStructure)?.node;
        if delete_marks.contains(&at) || paragraphs::mark(node).is_some() {
            return Err(EditRefusal::TrackedLastInsert);
        }
        let mark = revisions.mark(names, "ins", None)?;
        paragraph_mark(xml, positions, node, &mark, patches)?;
    }

    for edit in edits {
        let location = locations
            .get(&edit.span)
            .ok_or(EditRefusal::ProofStructure)?;
        if matches!(
            (edit.block, &edit.action),
            (Block::Paragraph, Action::Remove)
        ) {
            if location.parent.ns != W
                || !matches!(location.parent.name.as_str(), "body" | "hdr" | "ftr")
            {
                return Err(EditRefusal::UnsupportedStructure);
            }
            delete_words(xml, positions, location.node, names, revisions, patches)?;
            continue;
        }
        let mut paragraph_mark = ParagraphMark::Insert;
        if matches!(edit.action, Action::Insert { after: true, .. }) {
            if let Some(count) = trailing_inserts.get_mut(&edit.span) {
                *count -= 1;
                if *count == 0 {
                    paragraph_mark = ParagraphMark::Inherited;
                }
            }
        }
        structure::patch(
            xml,
            positions,
            location,
            edit,
            styles,
            patches,
            Some(Tracking {
                names,
                revisions,
                paragraph_mark,
            }),
        )?;
    }

    let mut delete_marks: Vec<_> = delete_marks.into_iter().collect();
    delete_marks.sort_by_key(|span| span.start);
    for (_, node) in paragraph_nodes(&delete_marks, locations, positions)? {
        let mark = revisions.mark(names, "del", None)?;
        paragraph_mark(xml, positions, node, &mark, patches)?;
    }
    Ok(())
}

fn terminal(
    segment: &[(Span, &Node)],
    removed: &HashSet<Span>,
    delete_marks: &mut HashSet<Span>,
    tails: &mut HashSet<Span>,
) -> Result<()> {
    let Some(&(last, node)) = segment.last() else {
        return Ok(());
    };
    tails.insert(last);
    if removed.contains(&last) {
        // Removing the final paragraph removes the break before it; Word
        // cannot join the last mark to a paragraph that is not there.
        let Some((previous, previous_node)) = segment
            .iter()
            .rev()
            .find(|(span, _)| !removed.contains(span))
        else {
            // A story can lose all its text, but Word still needs its last
            // mark. Keep it as an empty paragraph after the words are deleted.
            delete_marks.remove(&last);
            return Ok(());
        };
        let a = previous_node.child(W, "pPr");
        let b = node.child(W, "pPr");
        let styles_match = match (a, b) {
            (Some(a), Some(b)) => a.same_properties(b),
            (Some(props), None) | (None, Some(props)) => props.elements().next().is_none(),
            (None, None) => true,
        };
        if !styles_match
            || paragraphs::mark(previous_node).is_some()
            || a.is_some_and(|props| {
                props.child(W, "pPrChange").is_some() || props.child(W, "sectPr").is_some()
            })
        {
            return Err(EditRefusal::TrackedLastRemove);
        }
        delete_marks.remove(&last);
        delete_marks.insert(*previous);
    }
    Ok(())
}

fn paragraph_nodes<'a>(
    wanted: &[Span],
    locations: &HashMap<Span, Location<'a>>,
    positions: &Positions,
) -> Result<Vec<(Span, &'a Node)>> {
    let parents: HashMap<_, _> = locations
        .values()
        .filter(|loc| loc.node.is(W, "p"))
        .map(|loc| (std::ptr::from_ref(loc.parent), loc.parent))
        .collect();
    let mut paragraphs = HashMap::new();
    for parent in parents.into_values() {
        for node in parent.children(W, "p") {
            paragraphs.insert(span(positions, node)?, node);
        }
    }
    wanted
        .iter()
        .map(|span| {
            paragraphs
                .get(span)
                .map(|node| (*span, *node))
                .ok_or(EditRefusal::ProofStructure)
        })
        .collect()
}

fn span(positions: &Positions, node: &Node) -> Result<Span> {
    positions.get(node).ok_or(EditRefusal::Damaged)
}

pub(super) fn paragraph_mark(
    xml: &str,
    positions: &Positions,
    node: &Node,
    mark: &str,
    patches: &mut Patches,
) -> Result<()> {
    if paragraphs::mark(node).is_some() {
        return Err(EditRefusal::UnsupportedStructure);
    }
    if let Some(props) = node.child(W, "pPr") {
        if let Some(run_props) = props.child(W, "rPr") {
            // The standard wants the mark before every other property.
            let before = run_props.elements().next();
            insert_child(xml, positions, run_props, before, mark, patches)?;
        } else {
            let prefix = structure::prefix(xml, positions, props)?;
            let before = props
                .elements()
                .find(|child| child.is(W, "sectPr") || child.is(W, "pPrChange"));
            let added = format!("<{prefix}rPr>{mark}</{prefix}rPr>");
            insert_child(xml, positions, props, before, &added, patches)?;
        }
    } else {
        let prefix = structure::prefix(xml, positions, node)?;
        let added = format!("<{prefix}pPr><{prefix}rPr>{mark}</{prefix}rPr></{prefix}pPr>");
        insert_child(
            xml,
            positions,
            node,
            node.elements().next(),
            &added,
            patches,
        )?;
    }
    Ok(())
}

fn insert_child(
    xml: &str,
    positions: &Positions,
    node: &Node,
    before: Option<&Node>,
    value: &str,
    patches: &mut Patches,
) -> Result<()> {
    let range = span(positions, node)?;
    if range.close == range.end {
        let end = range.end as usize;
        let prefix = structure::prefix(xml, positions, node)?;
        patches.replace(end - 2..end, format!(">{value}</{prefix}{}>", node.name));
    } else {
        let at = before
            .map(|node| span(positions, node).map(|child| child.start))
            .transpose()?
            .unwrap_or(range.close) as usize;
        patches.replace(at..at, value.to_owned());
    }
    Ok(())
}

fn delete_words(
    xml: &str,
    positions: &Positions,
    paragraph: &Node,
    names: &Names,
    revisions: &mut Revisions,
    patches: &mut Patches,
) -> Result<()> {
    let mut equations: Vec<Span> = Vec::new();
    for math in paragraph.descendants().filter(|node| inline::math(node)) {
        let range = span(positions, math)?;
        if equations
            .last()
            .is_some_and(|parent| range.start < parent.end)
        {
            continue;
        }
        // Office Math is a single visible unit, so track a paragraph's
        // equation as a deletion without changing its mathematical runs.
        let source = xml.get(range.whole()).ok_or(EditRefusal::Damaged)?;
        patches.replace(range.whole(), revisions.mark(names, "del", Some(source))?);
        equations.push(range);
    }
    for run in paragraph.descendants().filter(|node| node.is(W, "r")) {
        let range = span(positions, run)?;
        let next = equations.partition_point(|math| math.start <= range.start);
        if next > 0 && equations[next - 1].end >= range.end {
            continue;
        }
        let mut words = Patches::default();
        for text in run.children(W, "t") {
            let span = span(positions, text)?;
            let prefix = structure::prefix(xml, positions, text)?;
            let deleted = revisions::renamed(xml, span, prefix, "t", "delText")?;
            words.replace(
                (span.start - range.start) as usize..(span.end - range.start) as usize,
                deleted,
            );
        }
        let source = xml.get(range.whole()).ok_or(EditRefusal::Damaged)?;
        let deleted = words.apply(source.as_bytes(), u64::MAX)?;
        let deleted = std::str::from_utf8(&deleted).map_err(|_| EditRefusal::Damaged)?;
        patches.replace(range.whole(), revisions.mark(names, "del", Some(deleted))?);
    }
    Ok(())
}
