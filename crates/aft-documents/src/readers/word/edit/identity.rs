use std::collections::{BTreeMap, HashMap};

use super::{proof::Expected, revisions::Revisions, tracked_blocks, Result};
use crate::edit::xml::Patches;
use crate::package::{Node, Package, Span, Tree};
use crate::readers::word::{paragraphs, PlacedLine, Places, W};
use crate::{EditRefusal, Limits};

fn spans(line: &PlacedLine) -> impl Iterator<Item = Span> + '_ {
    line.span.into_iter().chain(line.joined.iter().copied())
}

/// A caller without coordinates cannot choose between equal text with different
/// markup. Only compare candidates that could fit between the same neighbors.
pub(super) fn refuse_ambiguous_removal(
    bytes: &[u8],
    limits: &Limits,
    old: &[&str],
    new: &[&str],
    places: &Places,
    expected: &[Expected<'_>],
) -> Result<()> {
    let pairs: Vec<_> = expected
        .iter()
        .enumerate()
        .filter_map(|(j, expected)| match expected {
            Expected::Existing(i) => Some((*i, j)),
            _ => None,
        })
        .collect();
    if pairs.len() == old.len() {
        return Ok(());
    }
    let mut package = Package::open(bytes, limits)?;
    let mut parts = HashMap::new();
    for (index, &(i, j)) in pairs.iter().enumerate() {
        if old[i] != new[j] {
            continue;
        }
        let start = index.checked_sub(1).map_or(0, |prev| pairs[prev].0 + 1);
        let end = pairs.get(index + 1).map_or(old.len(), |pair| pair.0);
        for other in start..end {
            if other == i || old[other] != old[i] {
                continue;
            }
            let a = places.lines.get(&i);
            let b = places.lines.get(&other);
            let (Some(a), Some(b)) = (a, b) else { continue };
            if a.entry != b.entry || a.block != b.block {
                return Err(EditRefusal::AmbiguousLineRemoval);
            }
            let bytes = match parts.entry(a.entry.as_ref()) {
                std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert(package.part_bytes(&a.entry)?)
                }
            };
            if !spans(a)
                .map(|span| bytes.get(span.whole()))
                .eq(spans(b).map(|span| bytes.get(span.whole())))
            {
                return Err(EditRefusal::AmbiguousLineRemoval);
            }
        }
    }
    Ok(())
}

pub(super) fn prove_kept(
    (before, after): (&[u8], &[u8]),
    changed: &[String],
    limits: &Limits,
    (old, new): (&Places, &Places),
    kept: &[(usize, usize)],
    tracking: Option<&Revisions>,
) -> Result<()> {
    let mut entries = BTreeMap::<&str, Vec<_>>::new();
    for &(i, j) in kept {
        match (old.lines.get(&i), new.lines.get(&j)) {
            (None, None) => {}
            (Some(a), Some(b)) if a.entry == b.entry && a.block == b.block => {
                entries.entry(&a.entry).or_default().push((a, b));
            }
            _ => return Err(EditRefusal::ProofStructure),
        }
    }
    let mut before = Package::open(before, limits)?;
    let mut after = Package::open(after, limits)?;
    for entry in changed {
        let Some(pairs) = entries.remove(entry.as_str()) else {
            continue;
        };
        let before_xml = before.part_bytes(entry)?;
        let after_xml = after.part_bytes(entry)?;
        let before_tree = tracking
            .map(|_| before.position_part(&before_xml))
            .transpose()?;
        let after_tree = tracking
            .map(|_| after.position_part(&after_xml))
            .transpose()?;
        let before_nodes = before_tree.as_ref().map(paragraphs_by_span);
        let after_nodes = after_tree.as_ref().map(paragraphs_by_span);
        for (a, b) in pairs {
            let mut candidates = spans(b);
            for original in spans(a) {
                let expected = before_xml
                    .get(original.whole())
                    .ok_or(EditRefusal::ProofStructure)?;
                let mut found = false;
                for actual in candidates.by_ref() {
                    let actual_xml = after_xml
                        .get(actual.whole())
                        .ok_or(EditRefusal::ProofStructure)?;
                    if expected == actual_xml {
                        found = true;
                        break;
                    }
                    let Some(tracking) = tracking else { break };
                    if let Some((old_node, new_node)) = before_nodes
                        .as_ref()
                        .and_then(|nodes| nodes.get(&original))
                        .zip(after_nodes.as_ref().and_then(|nodes| nodes.get(&actual)))
                    {
                        if only_paragraph_mark(
                            &before_xml,
                            &after_xml,
                            before_tree.as_ref().ok_or(EditRefusal::ProofStructure)?,
                            after_tree.as_ref().ok_or(EditRefusal::ProofStructure)?,
                            old_node,
                            new_node,
                            original,
                            actual,
                            tracking,
                        )? {
                            found = true;
                            break;
                        }
                    }
                }
                if !found {
                    return Err(EditRefusal::ProofStructure);
                }
            }
            if tracking.is_none() && candidates.next().is_some() {
                return Err(EditRefusal::ProofStructure);
            }
        }
    }
    Ok(())
}

fn paragraphs_by_span(tree: &Tree) -> HashMap<Span, &Node> {
    tree.descendants()
        .filter(|node| node.is(W, "p"))
        .filter_map(|node| tree.positions()?.get(node).map(|span| (span, node)))
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn only_paragraph_mark(
    before: &[u8],
    after: &[u8],
    old_tree: &Tree,
    new_tree: &Tree,
    old_node: &Node,
    new_node: &Node,
    old_span: Span,
    new_span: Span,
    tracking: &Revisions,
) -> Result<bool> {
    let Some(mark) = paragraphs::mark(new_node).filter(|mark| tracking.owns_paragraph_mark(mark))
    else {
        return Ok(false);
    };
    let old_positions = old_tree.positions().ok_or(EditRefusal::ProofStructure)?;
    let new_positions = new_tree.positions().ok_or(EditRefusal::ProofStructure)?;
    let mark_span = new_positions.get(mark).ok_or(EditRefusal::ProofStructure)?;
    let old_xml = std::str::from_utf8(before).map_err(|_| EditRefusal::ProofStructure)?;
    let new_xml = std::str::from_utf8(after).map_err(|_| EditRefusal::ProofStructure)?;
    let mark_xml = new_xml
        .get(mark_span.whole())
        .ok_or(EditRefusal::ProofStructure)?;
    let mut expected = Patches::default();
    tracked_blocks::paragraph_mark(old_xml, old_positions, old_node, mark_xml, &mut expected)?;
    if !expected.prove_reversible_region(before, old_span.whole(), &after[new_span.whole()])? {
        return Ok(false);
    }

    // The rejection reader represents a rejected insertion by a deleted mark
    // (so the pieces are joined), and drops an accepted deleted mark. Undo
    // that temporary representation as well as any wrappers added for it.
    let rejected =
        super::revisions::reject_neighbor(new_xml, new_positions, new_node, tracking.ids())?;
    let rejected_mark = if mark.is(W, "ins") {
        let prefix = super::structure::prefix(new_xml, new_positions, mark)?;
        super::revisions::renamed(new_xml, mark_span, prefix, "ins", "del")?
    } else {
        String::new()
    };
    let mut expected_rejected = Patches::default();
    tracked_blocks::paragraph_mark(
        old_xml,
        old_positions,
        old_node,
        &rejected_mark,
        &mut expected_rejected,
    )?;
    expected_rejected.prove_reversible_region(before, old_span.whole(), &rejected)
}
