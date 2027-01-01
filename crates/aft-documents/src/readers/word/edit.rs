mod alternate;
mod content;
mod identity;
mod proof;
mod revisions;
mod structure;
#[cfg(test)]
mod tests;
mod tracked_blocks;
mod tracked_runs;

use std::collections::{BTreeMap, HashMap};
use std::ops::Range;

use super::{read_inner, read_related, styles::Styles, Block, PlacedLine, Places, W, WORD_TYPES};
use crate::edit::{check_text, diff, xml::Patches, zip};
use crate::package::{Origin, Package, RunKind, Span, UnreadParts};
use crate::{EditRefusal, EditRequest, EditedDocument, Limits};

use proof::Expected;
use revisions::{Names, Revisions};
use structure::{Action, BlockEdit};

type Result<T> = std::result::Result<T, EditRefusal>;

pub(crate) fn edit(
    bytes: Vec<u8>,
    request: EditRequest<'_>,
    limits: &Limits,
) -> Result<EditedDocument> {
    let author = if guard(&bytes, limits)? {
        Some(request.author.ok_or(EditRefusal::TrackingOn)?)
    } else {
        None
    };
    let mut places = Places::default();
    let old = read_inner(&bytes, limits, Some(&mut places))?;
    check_text(&old)?;
    if old.text != request.old {
        return Err(EditRefusal::StaleText);
    }
    if request.old == request.new {
        return Ok(EditedDocument {
            bytes,
            text: old,
            notes: Vec::new(),
        });
    }
    let old_lines: Vec<_> = request.old.split_terminator('\n').collect();
    let new_lines: Vec<_> = request.new.split_terminator('\n').collect();
    let kept = request
        .changes
        .map(|ranges| diff::kept_lines(&old_lines, &new_lines, ranges))
        .transpose()?;
    let (plan, expected) = Plan::build(
        &old_lines,
        &new_lines,
        &places,
        author.is_some(),
        request.changes,
    )?;
    if kept.is_none() {
        identity::refuse_ambiguous_removal(
            &bytes, limits, &old_lines, &new_lines, &places, &expected,
        )?;
    }
    let mut revisions = author
        .map(|author| Revisions::scan(&bytes, limits, author))
        .transpose()?;
    let parts = plan.parts(&bytes, limits, revisions.as_mut())?;
    let changed: Vec<_> = parts.keys().cloned().collect();
    let original = bytes;
    let bytes = zip::replace(&original, parts, limits.file_bytes)?;
    let mut actual = Places::default();
    let text = crate::edit::readback(read_inner(&bytes, limits, Some(&mut actual)))?;
    let rendered: Vec<_> = text.text.split_terminator('\n').collect();
    if request.new.ends_with('\n') != text.text.ends_with('\n') {
        return Err(EditRefusal::ProofText);
    }
    let notes = proof::compare(
        &new_lines, &rendered, &expected, &old_lines, &places, &actual,
    )?;
    if let Some(kept) = kept {
        identity::prove_kept(
            (&original, &bytes),
            &changed,
            limits,
            (&places, &actual),
            &kept,
            revisions.as_ref(),
        )?;
    }
    if let Some(revisions) = revisions {
        revisions::prove_rejected(&bytes, &changed, revisions.ids(), request.old, limits)?;
    }
    Ok(EditedDocument { bytes, text, notes })
}

fn guard(bytes: &[u8], limits: &Limits) -> Result<bool> {
    let mut package = Package::open(bytes, limits)?;
    package.ensure_unsigned()?;
    let (main, _) = package.office_main(WORD_TYPES, &mut UnreadParts::default())?;
    let rels = package.relationships(&main)?;
    let settings = rels.one("settings")?.or_else(|| {
        package
            .has("word/settings.xml")
            .then_some("word/settings.xml")
    });
    if let Some(settings) = settings {
        let settings = package.xml(settings)?;
        if !settings.is(W, "settings") {
            return Err(EditRefusal::Damaged);
        }
        if settings
            .descendants()
            .any(|node| node.is(W, "documentProtection") && on(node.attr(W, "enforcement"), false))
        {
            return Err(EditRefusal::Protected);
        }
        return Ok(settings
            .descendants()
            .any(|node| node.is(W, "trackRevisions") && on(node.attr(W, "val"), true)));
    }
    Ok(false)
}

fn on(value: Option<&str>, default: bool) -> bool {
    value.map_or(default, |value| !matches!(value, "false" | "0" | "off"))
}

#[derive(Default)]
struct Plan<'a>(BTreeMap<&'a str, PartPlan<'a>>, bool);

#[derive(Default)]
struct PartPlan<'a> {
    runs: HashMap<Span, RunEdit>,
    blocks: Vec<BlockEdit<'a>>,
    paragraphs: HashMap<Span, alternate::Target<'a>>,
}

#[derive(Debug)]
struct RunEdit {
    kind: RunKind,
    changes: Vec<(Range<usize>, String)>,
}

impl<'a> Plan<'a> {
    fn build(
        old: &[&'a str],
        new: &[&'a str],
        places: &'a Places,
        tracked: bool,
        changes: Option<&[aft_base::line_changes::LineChange]>,
    ) -> Result<(Self, Vec<Expected<'a>>)> {
        let mut plan = Self(BTreeMap::new(), tracked);
        let edits = proof::alignment(old, new, places, changes)?;
        let structural = edits.iter().any(|hunk| hunk.old.len() != hunk.new.len());
        let mut expected = Vec::with_capacity(new.len());
        let (mut a, mut b) = (0, 0);
        for edit in edits.into_iter().chain(std::iter::once(diff::Hunk {
            old: old.len()..old.len(),
            new: new.len()..new.len(),
        })) {
            let paired = edit.old.len().min(edit.new.len());
            for (i, j) in (a..edit.old.start + paired).zip(b..edit.new.start + paired) {
                plan.pair(places.lines.get(&i), old[i], new[j], structural)?;
                expected.push(Expected::Existing(i));
            }
            let first_removed = edit.old.start + paired;
            for (relative, text) in old[first_removed..edit.old.end].iter().enumerate() {
                let line = places
                    .lines
                    .get(&(first_removed + relative))
                    .ok_or_else(|| unplaced(text))?;
                plan.block(line, Action::Remove)?;
            }
            for &display in &new[edit.new.start + paired..edit.new.end] {
                let (index, line, after) = anchor(places, old, edit.old.end, display)?;
                let mut list = None;
                if let Some((range, origin @ Origin::List { numbered, .. })) =
                    proof::list_mark(line)
                {
                    if let Some(mark) =
                        proof::matching_prefix(display, &old[index][range], *numbered)
                    {
                        list = Some((mark, origin));
                    } else if proof::number_prefix(display).is_some() {
                        return Err(EditRefusal::ListMark);
                    }
                }
                plan.block(
                    line,
                    Action::Insert {
                        after,
                        display,
                        list: list.map(|(mark, _)| mark),
                    },
                )?;
                expected.push(Expected::Inserted {
                    list: list.map(|(_, origin)| origin),
                });
            }
            (a, b) = (edit.old.end, edit.new.end);
        }
        Ok((plan, expected))
    }

    fn block(&mut self, line: &'a PlacedLine, action: Action<'a>) -> Result<()> {
        let span = line.span.ok_or(EditRefusal::UnsupportedStructure)?;
        self.0
            .entry(&line.entry)
            .or_default()
            .blocks
            .push(BlockEdit {
                span,
                block: line.block,
                action,
            });
        Ok(())
    }

    fn pair(
        &mut self,
        line: Option<&'a PlacedLine>,
        old: &'a str,
        new: &'a str,
        structural: bool,
    ) -> Result<()> {
        if old == new {
            return Ok(());
        }
        let line = line.ok_or_else(|| unplaced(old))?;
        if line.block == Block::Row {
            let before = structure::cell_ranges(old)?;
            let after = structure::cell_ranges(new)?;
            if before.len() != after.len() {
                return Err(EditRefusal::TableColumns);
            }
            for (column, (a, b)) in before.into_iter().zip(after).enumerate() {
                if old[a.clone()] == new[b.clone()] {
                    continue;
                }
                if a.is_empty() {
                    self.block(
                        line,
                        Action::FillCell {
                            column,
                            value: &new[b],
                        },
                    )?;
                } else {
                    self.line(line, old, a, &new[b], true)?;
                }
            }
            return Ok(());
        }
        if let Some((range, Origin::List { numbered, .. })) = proof::list_mark(line) {
            let (_, heading) = structure::heading(new);
            let at = heading.map_or(0, |h| h as usize + 2);
            if new[..at] != old[..range.start] {
                return Err(EditRefusal::HeadingMark);
            }
            let mark = proof::matching_prefix(new, &old[range.clone()], *numbered)
                .ok_or(EditRefusal::ListMark)?;
            let tail = &new[at + mark.len()..];
            if tail == &old[range.end..] && !structural {
                return Err(EditRefusal::ListMark);
            }
            return self.line(line, old, range.end..old.len(), tail, false);
        }
        if line.block == Block::Paragraph {
            if let Some(span) = line.span {
                self.0
                    .entry(&line.entry)
                    .or_default()
                    .paragraphs
                    .insert(span, alternate::Target { old, new });
            }
        }
        self.line(line, old, 0..old.len(), new, false)
    }

    fn line(
        &mut self,
        line: &'a PlacedLine,
        old: &str,
        range: Range<usize>,
        new: &str,
        cell: bool,
    ) -> Result<()> {
        for change in diff::words(&old[range.clone()], new)? {
            let change_at = range.start + change.old.start..range.start + change.old.end;
            let replacement = &new[change.new];
            let replacement = if cell && replacement.contains("\\|") {
                std::borrow::Cow::Owned(replacement.replace("\\|", "|"))
            } else {
                std::borrow::Cow::Borrowed(replacement)
            };
            let mut first = true;
            if change_at.is_empty() {
                self.insert(line, change_at.start, &replacement)?;
                continue;
            }
            let index = line
                .pieces
                .partition_point(|piece| piece.display.end <= change_at.start);
            for piece in &line.pieces[index..] {
                if piece.display.start >= change_at.end {
                    break;
                }
                let clip =
                    change_at.start.max(piece.display.start)..change_at.end.min(piece.display.end);
                let origin = piece.clipped(clip.clone());
                // A Markdown escape or a displayed break is one source
                // character, not independently editable display bytes.
                if let Origin::Run { len, kind, .. } = piece.origin {
                    if (kind != RunKind::Text || len != piece.display.len())
                        && clip != piece.display
                    {
                        return Err(EditRefusal::GeneratedText);
                    }
                }
                self.in_run(&line.entry, origin, if first { &replacement } else { "" })?;
                first = false;
            }
            if first {
                return Err(EditRefusal::UnsupportedStructure);
            }
        }
        Ok(())
    }

    fn insert(&mut self, line: &'a super::PlacedLine, at: usize, replacement: &str) -> Result<()> {
        let after = line.pieces.partition_point(|piece| piece.display.end < at);
        let left = line
            .pieces
            .get(after)
            .filter(|piece| piece.display.start < at);
        let right = line
            .pieces
            .get(after)
            .filter(|piece| piece.display.start == at)
            .or_else(|| {
                line.pieces
                    .get(after + 1)
                    .filter(|piece| piece.display.start == at)
            });
        for piece in left.into_iter().chain(right) {
            if let Origin::Run { kind, .. } = piece.origin {
                if kind != RunKind::Text
                    && (!self.1 || (piece.display.start != at && piece.display.end != at))
                {
                    continue;
                }
                if piece.display.start < at && at < piece.display.end {
                    if let Origin::Run { len, .. } = piece.origin {
                        if len != piece.display.len() {
                            return Err(EditRefusal::GeneratedText);
                        }
                    }
                }
                let origin = match piece.origin {
                    Origin::Run {
                        span,
                        offset,
                        len,
                        kind,
                        ref blocked,
                    } => {
                        let relative = if at == piece.display.end {
                            len
                        } else {
                            at - piece.display.start
                        };
                        Origin::Run {
                            span,
                            offset: offset + relative,
                            len: 0,
                            kind,
                            blocked: blocked.clone(),
                        }
                    }
                    _ => unreachable!(),
                };
                return self.in_run(&line.entry, origin, replacement);
            }
        }
        Err(left
            .or(right)
            .map_or(EditRefusal::UnsupportedStructure, |piece| {
                reason(&piece.origin)
            }))
    }

    fn in_run(&mut self, entry: &'a str, origin: Origin, value: &str) -> Result<()> {
        let Origin::Run {
            span,
            offset,
            len,
            kind,
            blocked,
        } = origin
        else {
            return Err(reason(&origin));
        };
        if let Some(reason) = blocked {
            return Err(reason);
        }
        self.0
            .entry(entry)
            .or_default()
            .runs
            .entry(span)
            .or_insert_with(|| RunEdit {
                kind,
                changes: Vec::new(),
            })
            .changes
            .push((offset..offset + len, value.to_owned()));
        Ok(())
    }

    fn parts(
        self,
        bytes: &[u8],
        limits: &Limits,
        mut revisions: Option<&mut Revisions>,
    ) -> Result<BTreeMap<String, Vec<u8>>> {
        let mut package = Package::open(bytes, limits)?;
        let mut unread = UnreadParts::default();
        let (main, _) = package.office_main(WORD_TYPES, &mut unread)?;
        let rels = package.relationships(&main)?;
        let styles = read_related(&mut package, &rels, &mut unread, "styles", Styles::read)?
            .unwrap_or_default();
        self.0
            .into_iter()
            .map(|(entry, part)| {
                let xml = package.part_bytes(entry)?;
                let source = std::str::from_utf8(&xml).map_err(|_| EditRefusal::Damaged)?;
                let tree = package.position_part(&xml)?;
                let positions = tree.positions().ok_or(EditRefusal::ProofStructure)?;
                let wanted = part
                    .runs
                    .keys()
                    .copied()
                    .chain(part.blocks.iter().map(|edit| edit.span))
                    .collect();
                let locations = structure::locations(&tree, positions, &wanted);
                structure::keeps_a_paragraph(&tree, &part.blocks)?;
                let mut patches = Patches::default();
                if let Some(revisions) = revisions.as_deref_mut() {
                    let names = Names::read(source)?;
                    tracked_runs::patch(
                        source,
                        positions,
                        &locations,
                        part.runs,
                        &names,
                        revisions,
                        limits.unpacked_bytes,
                        &mut patches,
                    )?;
                    tracked_blocks::patch(
                        source,
                        positions,
                        &locations,
                        part.blocks,
                        &styles,
                        &names,
                        revisions,
                        &mut patches,
                    )?;
                    return Ok((
                        entry.to_owned(),
                        patches.apply(&xml, limits.unpacked_bytes)?,
                    ));
                }
                let mut mirrors: BTreeMap<_, HashMap<_, _>> = BTreeMap::new();
                let mut area_ids = None;
                for (span, run) in part.runs {
                    let location = locations.get(&span).ok_or(EditRefusal::ProofStructure)?;
                    match &location.restriction {
                        Some(EditRefusal::AlternateContent) => {
                            let area = location.alternate.ok_or(EditRefusal::AlternateContent)?;
                            let par = location.paragraph.ok_or(EditRefusal::AlternateContent)?;
                            let target = part
                                .paragraphs
                                .get(&par)
                                .ok_or(EditRefusal::AlternateContent)?;
                            let ids = area_ids.get_or_insert_with(|| {
                                alternate::areas(&tree)
                                    .enumerate()
                                    .filter_map(|(id, area)| {
                                        positions.get(area).map(|span| (span, id))
                                    })
                                    .collect::<HashMap<_, _>>()
                            });
                            let id = ids.get(&area).ok_or(EditRefusal::ProofStructure)?;
                            mirrors.entry(*id).or_default().insert(par, target);
                        }
                        Some(reason) => return Err(reason.clone()),
                        None => {}
                    }
                    content::patch_run(&xml, span, run, &mut patches)?;
                }
                for edit in part.blocks {
                    let location = locations
                        .get(&edit.span)
                        .ok_or(EditRefusal::ProofStructure)?;
                    structure::patch(
                        source,
                        positions,
                        location,
                        edit,
                        &styles,
                        &mut patches,
                        None,
                    )?;
                }
                let proofs = if mirrors.is_empty() {
                    Vec::new()
                } else {
                    alternate::mirror(
                        &tree,
                        positions,
                        &xml,
                        &mirrors,
                        limits.text_bytes,
                        &mut patches,
                    )?
                };
                drop(tree);
                let output = patches.apply(&xml, limits.unpacked_bytes)?;
                if !proofs.is_empty() {
                    let proof = package
                        .position_part(&output)
                        .map_err(|_| EditRefusal::ProofRead)?;
                    let positions = proof.positions().ok_or(EditRefusal::ProofStructure)?;
                    alternate::verify(&proof, positions, &proofs, limits.text_bytes)?;
                }
                Ok((entry.to_owned(), output))
            })
            .collect()
    }
}

fn unplaced(line: &str) -> EditRefusal {
    if line.starts_with('|') {
        EditRefusal::TableColumns
    } else {
        EditRefusal::GeneratedText
    }
}

fn anchor<'a>(
    places: &'a Places,
    old: &[&str],
    at: usize,
    display: &str,
) -> Result<(usize, &'a PlacedLine, bool)> {
    let previous = at
        .checked_sub(1)
        .and_then(|i| places.lines.get(&i).map(|p| (i, p, true)));
    let next = places.lines.get(&at).map(|p| (at, p, false));
    if display.starts_with('|') {
        let preceding_row = previous.or_else(|| {
            // The first row is followed by a separator made by the reader.
            if at > 1 && old[at - 1].starts_with("| --- |") {
                places.lines.get(&(at - 2)).map(|p| (at - 2, p, true))
            } else {
                None
            }
        });
        if let Some(location @ (_, line, _)) = preceding_row {
            if line.block == Block::Row {
                return Ok(location);
            }
        }
        // As a paragraph it would read back as asked, but in Word it would be a
        // line of text with bars.
        return Err(EditRefusal::NewTable);
    }
    previous
        .filter(|(_, line, _)| line.block == Block::Paragraph)
        .or_else(|| next.filter(|(_, line, _)| line.block == Block::Paragraph))
        .ok_or(EditRefusal::UnsupportedStructure)
}

fn reason(origin: &Origin) -> EditRefusal {
    match origin {
        Origin::Run { blocked, .. } => blocked.clone().unwrap_or(EditRefusal::UnsupportedStructure),
        Origin::Mark(reason) => reason.clone(),
        Origin::List { .. } => EditRefusal::ListMark,
        Origin::Note { .. } => EditRefusal::NoteMark,
    }
}
