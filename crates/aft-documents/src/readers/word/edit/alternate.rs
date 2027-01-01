use std::collections::{BTreeMap, HashMap};

use super::{content, Plan, Result};
use crate::edit::xml::Patches;
use crate::package::{Line, Node, Ns, Origin, Positions, Relationships, Span, UnreadParts};
use crate::readers::word::{
    inline::{Counts, Inline, References},
    Block, PlacedLine, W,
};
use crate::EditRefusal;

pub(super) struct Target<'a> {
    pub old: &'a str,
    pub new: &'a str,
}

pub(super) struct Proof {
    area: usize,
    words: Vec<String>,
}

/// Mirror a change only when every branch presents the same simple paragraphs.
/// Each branch is aligned separately, so a word split differently across its
/// runs still inherits the formatting of its own first replaced character.
pub(super) fn mirror(
    root: &Node,
    positions: &Positions,
    xml: &[u8],
    edits: &BTreeMap<usize, HashMap<Span, &Target<'_>>>,
    limit: usize,
    patches: &mut Patches,
) -> Result<Vec<Proof>> {
    let mut proofs = Vec::new();
    for (area_id, area) in areas(root).enumerate() {
        let Some(changes) = edits.get(&area_id) else {
            continue;
        };
        let mut branches = paragraphs(area)?;
        let primary = branches.next().ok_or(EditRefusal::AlternateContent)?;
        let expected = primary
            .iter()
            .map(|p| word_line(p, positions, limit).map(|p| p.0))
            .collect::<Result<Vec<_>>>()?;
        let mut updated = expected.clone();
        let mut targets = Vec::new();
        for (index, node) in primary.iter().enumerate() {
            let span = positions.get(node).ok_or(EditRefusal::ProofStructure)?;
            if let Some(target) = changes.get(&span) {
                if expected[index] != target.old {
                    return Err(EditRefusal::AlternateContent);
                }
                updated[index] = target.new.to_owned();
                targets.push((index, *target));
            }
        }
        if targets.len() != changes.len() {
            return Err(EditRefusal::AlternateContent);
        }
        for branch in branches {
            if branch.len() != expected.len() {
                return Err(EditRefusal::AlternateContent);
            }
            for (index, node) in branch.iter().enumerate() {
                let (old, line) = word_line(node, positions, limit)?;
                if old != expected[index] {
                    return Err(EditRefusal::AlternateContent);
                }
                if let Some((_, target)) = targets.iter().find(|(i, _)| *i == index) {
                    let mut mirror = Plan::default();
                    mirror
                        .line(&line, &old, 0..old.len(), target.new, false)
                        .map_err(|_| EditRefusal::AlternateContent)?;
                    for part in mirror.0.into_values() {
                        for (span, run) in part.runs {
                            content::patch_run(xml, span, run, patches)?;
                        }
                    }
                }
            }
        }
        proofs.push(Proof {
            area: area_id,
            words: updated,
        });
    }
    if proofs.len() != edits.len() {
        return Err(EditRefusal::ProofStructure);
    }
    Ok(proofs)
}

pub(super) fn verify(
    tree: &Node,
    positions: &Positions,
    proofs: &[Proof],
    limit: usize,
) -> Result<()> {
    let mut pending = proofs.iter().peekable();
    for (id, area) in areas(tree).enumerate() {
        if !pending.peek().is_some_and(|proof| proof.area == id) {
            continue;
        }
        let proof = pending.next().ok_or(EditRefusal::ProofStructure)?;
        for branch in paragraphs(area).map_err(|_| EditRefusal::ProofStructure)? {
            if branch.len() != proof.words.len() {
                return Err(EditRefusal::ProofStructure);
            }
            for (node, expected) in branch.iter().zip(&proof.words) {
                let (shown, _) =
                    word_line(node, positions, limit).map_err(|_| EditRefusal::ProofStructure)?;
                if &shown != expected {
                    return Err(EditRefusal::ProofText);
                }
            }
        }
    }
    if pending.next().is_some() {
        return Err(EditRefusal::ProofStructure);
    }
    Ok(())
}

pub(super) fn areas(root: &Node) -> impl Iterator<Item = &Node> {
    root.descendants()
        .filter(|node| node.is(Ns::Mc, "AlternateContent"))
}

fn paragraphs(area: &Node) -> Result<impl Iterator<Item = Vec<&Node>>> {
    let chosen = crate::readers::word::branch(area).ok_or(EditRefusal::AlternateContent)?;
    let rest = area
        .elements()
        .filter(move |node| !std::ptr::eq(*node, chosen));
    let branches: Vec<_> = std::iter::once(chosen).chain(rest).collect();
    for branch in &branches {
        if (!branch.is(Ns::Mc, "Choice") && !branch.is(Ns::Mc, "Fallback"))
            || branch.descendants().any(|node| {
                node.is(W, "tbl")
                    || node.is(W, "sdt")
                    || node.is(W, "fldChar")
                    || node.is(W, "fldSimple")
                    || node.is(Ns::Mc, "AlternateContent")
            })
        {
            return Err(EditRefusal::AlternateContent);
        }
    }
    Ok(branches.into_iter().map(|branch| {
        branch
            .descendants()
            .filter(|node| node.is(W, "p"))
            .collect()
    }))
}

fn word_line(node: &Node, positions: &Positions, limit: usize) -> Result<(String, PlacedLine)> {
    let rels = Relationships::default();
    let mut counts = Counts::default();
    let mut unread = UnreadParts::default();
    let mut refs = References::new(None, None, None, &mut unread)?;
    if node.descendants().any(|child| {
        child.ns == W
            && matches!(
                child.name.as_str(),
                "p" | "hyperlink"
                    | "drawing"
                    | "pict"
                    | "object"
                    | "commentReference"
                    | "commentRangeEnd"
                    | "footnoteReference"
                    | "endnoteReference"
                    | "del"
                    | "moveFrom"
            )
    }) {
        return Err(EditRefusal::AlternateContent);
    }
    let mut line = Line::positioned(limit, true);
    Inline::new(&rels, &mut refs, &mut counts, &mut unread, false, limit)
        .with_positions(Some(positions))
        .children(node, &mut line)?;
    if line.is_cut() {
        return Err(EditRefusal::Limit);
    }
    let visible = crate::normalize::text(line.text()).into_owned();
    let line = PlacedLine {
        entry: "".into(),
        span: positions.get(node),
        joined: Vec::new(),
        block: Block::Paragraph,
        pieces: line.into_pieces(),
    };
    if line
        .pieces
        .iter()
        .any(|piece| !matches!(piece.origin, Origin::Run { blocked: None, .. }))
    {
        return Err(EditRefusal::AlternateContent);
    }
    Ok((visible, line))
}
