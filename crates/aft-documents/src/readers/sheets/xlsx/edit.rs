//! Carry a sheet preview edit back to cells, without reserializing the workbook.

mod book;
mod formula;
mod preview;
mod proof;
mod references;
mod rich;
mod sheet;
#[cfg(test)]
mod tests;
mod write;
mod xml;

use std::collections::{BTreeMap, BTreeSet};

use crate::edit::{check_text, readback, zip};
use crate::package::Package;
use crate::{EditNote, EditRefusal, EditRequest, EditedDocument, Format, GapKind, Limits};

use super::super::{address, number, Point};
use book::{Book, Total};
use proof::{Snapshot, Value};
use references::CellId;
use sheet::Sheet;
use write::WriteCell;

type Result<T> = std::result::Result<T, EditRefusal>;
type Rect = (Point, Point);
const DAMAGED: EditRefusal = EditRefusal::Damaged;
const MAX_ROW: u32 = 1_048_575;
const MAX_COL: u32 = 16_383;

pub(crate) fn run(
    bytes: Vec<u8>,
    request: EditRequest<'_>,
    limits: &Limits,
) -> Result<EditedDocument> {
    let mut package = Package::open(&bytes, limits)?;
    package.ensure_unsigned()?;
    let old_text = super::super::read(Format::Excel, &bytes, limits)?;
    check_text(&old_text)?;
    if old_text.text != request.old {
        return Err(EditRefusal::StaleText);
    }
    if request.old == request.new {
        return Ok(EditedDocument {
            bytes,
            text: old_text,
            notes: Vec::new(),
        });
    }
    if old_text
        .gaps
        .iter()
        .any(|gap| matches!(gap.kind, GapKind::RowsLeftOut | GapKind::ColumnsLeftOut))
    {
        return Err(EditRefusal::OutsideSheetPreview);
    }
    if let Some(changes) = request.changes {
        crate::edit::diff::kept_lines(
            &request.old.split_terminator('\n').collect::<Vec<_>>(),
            &request.new.split_terminator('\n').collect::<Vec<_>>(),
            changes,
        )?;
    }
    let changes = preview::grids(&old_text, request.old, request.new)?;
    let book = Book::read(&mut package)?;
    if book.tabs.len() != changes.len()
        || book
            .tabs
            .iter()
            .zip(&changes)
            .any(|(tab, (name, _))| tab.name != *name)
    {
        return Err(DAMAGED);
    }
    let mut old = proof::read(&bytes, &book, true)?;
    let mut plans = Vec::new();
    let tails = changes
        .iter()
        .zip(&book.tabs)
        .map(|((_, edits), tab)| {
            if edits.is_empty() {
                return Ok(None);
            }
            append_tail(
                tab.sheet.as_ref().ok_or(EditRefusal::OutsideSheetPreview)?,
                edits,
            )
        })
        .collect::<Result<Vec<_>>>()?;
    let validator = formula::Validator::new(&book, &tails);
    let mut changed = BTreeSet::new();
    let mut grown_ranges = Vec::new();
    let mut formulas_changed = false;
    let mut new_formulas = 0;
    let mut notes = Vec::new();
    let mut expected = Vec::new();
    let mut replacements = BTreeMap::new();
    let mut checks_left = 4_000_000usize;
    let need = book
        .tabs
        .iter()
        .zip(&changes)
        .flat_map(|(tab, (_, edits))| {
            edits
                .iter()
                .filter_map(|edit| tab.sheet.as_ref()?.cells.get(&edit.pos)?.string)
        })
        .collect();
    let shared = rich::shared(&mut package, &book.strings, &need)?;
    let change_count: usize = changes.iter().map(|(_, edits)| edits.len()).sum();
    for (sheet_id, ((name, edits), tab)) in changes.into_iter().zip(&book.tabs).enumerate() {
        let mut plan = BTreeMap::<Point, WriteCell>::new();
        let mut shown = BTreeMap::new();
        let tail = tails[sheet_id];
        let snapshot = &old[sheet_id];
        if !edits.is_empty() {
            let sheet = tab.sheet.as_ref().ok_or(EditRefusal::OutsideSheetPreview)?;
            let checks = 1 + sheet.special.len() + sheet.merges.len() + sheet.tables.len() * 2;
            checks_left = checks_left
                .checked_sub(edits.len().saturating_mul(checks))
                .ok_or(EditRefusal::Limit)?;
            let mut labels = BTreeMap::<usize, BTreeMap<usize, String>>::new();
            for change in edits {
                let pos = change.pos;
                let previous = snapshot.cells.get(&pos);
                let prior = if change.append {
                    let above = (pos.0.checked_sub(1).ok_or(DAMAGED)?, pos.1);
                    plan.get(&above).map_or_else(
                        || {
                            snapshot
                                .cells
                                .get(&above)
                                .and_then(|cell| cell.formula.is_empty().then_some(&cell.value))
                        },
                        |cell| cell.formula.is_empty().then_some(&cell.value),
                    )
                } else {
                    previous.and_then(|cell| cell.formula.is_empty().then_some(&cell.value))
                };
                let edit = prepare(
                    &validator,
                    (sheet_id, sheet),
                    snapshot,
                    &change,
                    &shared,
                    prior,
                )?;
                for (index, table) in sheet.tables.iter().enumerate() {
                    if contains(table.rect, pos)
                        && pos.0 > table.rect.1 .0.saturating_sub(table.total)
                    {
                        let col = (pos.1 - table.rect.0 .1) as usize;
                        match table.totals[col] {
                            Total::None => {}
                            Total::Label if matches!(edit.value, Value::Text(_)) => {
                                let Value::Text(label) = &edit.value else {
                                    unreachable!()
                                };
                                labels.entry(index).or_default().insert(col, label.clone());
                            }
                            Total::Label | Total::Formula => {
                                return Err(EditRefusal::SheetTableTotalFormula)
                            }
                        }
                    }
                }
                let formula_before = previous.map_or("", |cell| cell.formula.as_str());
                let had_formula = sheet.formulas.contains_key(&pos);
                let has_formula = !edit.formula.is_empty();
                if had_formula != has_formula || had_formula && edit.formula != formula_before {
                    formulas_changed = true;
                }
                new_formulas += usize::from(has_formula);
                let display = edit
                    .value
                    .display(snapshot.format(edit.style.unwrap_or_default()), book.epoch);
                let preview = proof::shown(&display, &edit.formula, snapshot.notes.get(&pos));
                if notes.len() < 10 {
                    notes.push(EditNote::CellChanged {
                        cell: format!("{name}!{}", address(pos)),
                        old: excerpt(&change.old),
                        new: excerpt(&preview),
                        stored: stored(&edit),
                    });
                }
                changed.insert((sheet_id, pos));
                shown.insert(pos, preview);
                plan.insert(pos, edit);
            }
            for (index, table) in sheet.tables.iter().enumerate() {
                let grow =
                    tail.and_then(|(before, after)| (table.rect.1 .0 == before).then_some(after));
                let labels = labels.remove(&index).unwrap_or_default();
                if let Some(after) = grow {
                    // Range growth can change a result even when the new row
                    // has no value in the referenced column.
                    for (start, end) in std::iter::once(table.rect).chain(table.filter) {
                        if end.0 < after {
                            grown_ranges.push((sheet_id, ((end.0 + 1, start.1), (after, end.1))));
                        }
                    }
                }
                if (grow.is_some() || !labels.is_empty())
                    && replacements
                        .insert(
                            table.path.clone(),
                            table.rewrite(&mut package, grow, &labels, limits.unpacked_bytes)?,
                        )
                        .is_some()
                {
                    return Err(DAMAGED);
                }
            }
        }
        plans.push(plan);
        expected.push(shown);
    }
    if changed.is_empty() {
        return Err(EditRefusal::GeneratedText);
    }

    let affected = references::affected(&book, &changed, &grown_ranges, &tails)?;
    let recalc = affected.len() + new_formulas;
    let mut clear = vec![BTreeSet::new(); book.tabs.len()];
    affected_cells(&book, affected, &mut clear)?;
    for (index, tab) in book.tabs.iter().enumerate() {
        let Some(sheet) = &tab.sheet else { continue };
        let plan = &plans[index];
        let clear = &clear[index];
        if plan.is_empty() && clear.is_empty() {
            continue;
        }
        let witness = &mut old[index];
        for &pos in clear {
            if !plan.contains_key(&pos) {
                let formula = witness
                    .cells
                    .get(&pos)
                    .map_or_else(String::new, |cell| cell.formula.clone());
                let shown = proof::shown("", &formula, witness.notes.get(&pos));
                expected[index].insert(pos, shown);
                witness.set(pos, Value::Empty, formula);
            }
        }
        for (&pos, edit) in plan {
            witness.set(pos, edit.value.clone(), edit.formula.clone());
        }
        replacements.insert(
            sheet.path.clone(),
            write::patches(sheet, plan, clear, tails[index], limits.unpacked_bytes)?,
        );
    }
    if recalc > 0 || formulas_changed {
        book.calc_on_open(&mut replacements, limits)?;
    }
    let remove = if formulas_changed {
        book.remove_chain(&mut package, &mut replacements, limits)?
    } else {
        BTreeSet::new()
    };
    let bytes = zip::replace_and_remove(&bytes, replacements, remove, limits.file_bytes)?;
    let text = readback(super::super::read(Format::Excel, &bytes, limits))?;
    proof::prove_elements(&bytes, &book, &plans, &clear, limits)?;
    let reread = proof::read(&bytes, &book, false).map_err(|_| EditRefusal::ProofRead)?;
    for (expected, actual) in old.iter().zip(reread) {
        expected.compare(&actual)?;
    }
    preview::prove(&old_text, &text, &expected)?;
    let note_limit = 10 - usize::from(recalc != 0);
    if change_count > note_limit {
        notes.truncate(note_limit - 1);
        notes.push(EditNote::MoreCellsChanged {
            count: change_count - (note_limit - 1),
        });
    }
    if recalc > 0 {
        notes.push(EditNote::FormulasRecalculated { count: recalc });
    }
    Ok(EditedDocument { bytes, text, notes })
}

fn append_tail(sheet: &Sheet, edits: &[preview::Change]) -> Result<Option<(u32, u32)>> {
    let Some(first) = edits.iter().find(|edit| edit.append).map(|edit| edit.pos.0) else {
        return Ok(None);
    };
    let previous = first
        .checked_sub(1)
        .ok_or(EditRefusal::OutsideSheetPreview)?;
    let last = edits.last().ok_or(DAMAGED)?.pos.0;
    if sheet.tables.iter().any(|table| {
        table.total > 0 && table.rect.1 .0 >= previous && table.rect.1 .0 - table.total <= last
    }) {
        return Err(EditRefusal::SheetTableTotal);
    }
    if sheet.rows.last_key_value().map(|(row, _)| *row) != Some(previous) {
        return Err(EditRefusal::OutsideSheetPreview);
    }
    if sheet.protected && sheet.tables.iter().any(|table| table.rect.1 .0 == previous) {
        return Err(EditRefusal::LockedCell);
    }
    Ok(Some((previous, last)))
}

fn prepare(
    validator: &formula::Validator<'_>,
    (sheet_id, sheet): (usize, &Sheet),
    snapshot: &Snapshot,
    change: &preview::Change,
    shared: &BTreeMap<usize, rich::Rich>,
    prior: Option<&Value>,
) -> Result<WriteCell> {
    let book = validator.book;
    let pos = change.pos;
    let from = if change.append {
        validator.tails[sheet_id].ok_or(DAMAGED)?.0
    } else {
        pos.0
    };
    let style_id = sheet.style(pos, from);
    let style = book
        .styles
        .get(style_id.unwrap_or_default())
        .ok_or(DAMAGED)?;
    sheet.editable(pos, style.unlocked)?;
    let previous = snapshot.cells.get(&pos);
    let old_text = previous
        .and_then(|cell| match &cell.value {
            Value::Text(value) => Some(value.as_str()),
            _ => None,
        })
        .unwrap_or_default();
    if old_text.contains(super::super::BREAK) {
        return Err(EditRefusal::LiteralCellBreak);
    }
    let old_formula = previous.map_or("", |cell| cell.formula.as_str());
    let old_value = previous.map_or("", |cell| cell.shown_value.as_str());
    let note = snapshot.notes.get(&pos);
    if proof::shown(old_value, old_formula, note) != change.old {
        return Err(EditRefusal::ProofStructure);
    }
    let bare = proof::shown(old_value, old_formula, None);
    let mut input = change.new.as_str();
    if let Some(suffix) = change
        .old
        .strip_prefix(&bare)
        .filter(|suffix| !suffix.is_empty())
    {
        input = input.strip_suffix(suffix).ok_or_else(|| {
            if note.is_some_and(|note| note.comment.is_some()) {
                EditRefusal::Comment
            } else {
                EditRefusal::LinkAddress
            }
        })?;
        if bare.is_empty() {
            input = input.strip_suffix(' ').unwrap_or(input);
        }
    }
    if !old_formula.is_empty() && !old_value.is_empty() && !input.starts_with('=') {
        if let Some((cached, formula)) = input.rsplit_once(" (=") {
            let cached_old = proof::shown(old_value, "", None);
            if cached != cached_old || !formula.ends_with(')') {
                return Err(EditRefusal::GeneratedText);
            }
            input = &input[cached.len() + 2..input.len() - 1];
        }
    }
    if input.encode_utf16().count() > 32767 {
        return Err(EditRefusal::Limit);
    }
    let mut formula = String::new();
    let value = match input {
        "" => Value::Empty,
        "TRUE" => Value::Bool(true),
        "FALSE" => Value::Bool(false),
        text if text.starts_with('=') => {
            formula = validator.store(text, (sheet_id, pos))?;
            Value::Empty
        }
        text if text.contains(super::super::BREAK) => {
            Value::Text(write::cell_breaks(old_text, text)?)
        }
        text => match number::input::parse(
            text,
            snapshot.format(style_id.unwrap_or_default()),
            book.epoch,
            matches!(prior, Some(Value::Number(_))),
            match prior {
                Some(Value::Text(text)) => Some(text.as_str()),
                _ => None,
            },
        )? {
            Some(value) => Value::Number(value),
            None => Value::Text(text.into()),
        },
    };
    let mut rich = None;
    if let (Value::Text(new), Some(Value::Text(old)), Some(cell)) = (
        &value,
        previous.map(|cell| &cell.value),
        sheet.cells.get(&pos),
    ) {
        if let Some(existing) = cell
            .rich
            .as_ref()
            .or_else(|| cell.string.and_then(|index| shared.get(&index)))
        {
            rich = existing.rewrite(old, new)?;
            // Copied run properties use the transitional namespace. Don't
            // introduce mixed SpreadsheetML namespaces into a strict workbook.
            let strict = b"http://purl.oclc.org/ooxml/spreadsheetml/main";
            if rich.is_some()
                && sheet
                    .bytes
                    .windows(strict.len())
                    .any(|bytes| bytes == strict)
            {
                return Err(EditRefusal::RichCell);
            }
        }
    }
    let style_id = if matches!(&value, Value::Text(text) if text.contains(['\n', '\r']))
        && style_id.is_none()
    {
        // Reuse a wrapped style already present in the row, without replacing
        // an existing explicit style or creating a new workbook style.
        sheet
            .cells
            .range((from, 0)..=(from, MAX_COL))
            .filter_map(|(_, cell)| cell.style)
            .find(|&id| {
                book.styles
                    .get(id)
                    .is_some_and(|style| style.wrap && (!sheet.protected || style.unlocked))
            })
    } else {
        style_id
    };
    Ok(WriteCell {
        style: style_id,
        value,
        formula,
        rich,
    })
}

fn affected_cells(
    book: &Book,
    affected: BTreeSet<CellId>,
    clear: &mut [BTreeSet<Point>],
) -> Result<()> {
    let mut fuel = 2_000_000usize;
    for (index, pos) in affected {
        let sheet = book.tabs[index].sheet.as_ref().ok_or(DAMAGED)?;
        let output = sheet.formulas.get(&pos).ok_or(DAMAGED)?.output;
        clear[index].insert(pos);
        if output.0 != output.1 {
            for (&member, _) in sheet.cells.range(output.0..=output.1) {
                fuel = fuel.checked_sub(1).ok_or(EditRefusal::Limit)?;
                if contains(output, member) {
                    clear[index].insert(member);
                }
            }
        }
    }
    Ok(())
}

fn stored(edit: &WriteCell) -> String {
    if !edit.formula.is_empty() {
        return "formula".into();
    }
    match &edit.value {
        Value::Text(_) => "text".into(),
        Value::Empty => "cleared".into(),
        Value::Number(number) => format!("number {number}"),
        Value::Bool(value) => if *value { "TRUE" } else { "FALSE" }.into(),
        _ => "value".into(),
    }
}

fn excerpt(value: &str) -> String {
    let mut chars = value.chars();
    let mut part: String = chars.by_ref().take(120).collect();
    if chars.next().is_some() {
        part.push('…');
    }
    part
}

fn contains(rect: Rect, pos: Point) -> bool {
    (rect.0 .0..=rect.1 .0).contains(&pos.0) && (rect.0 .1..=rect.1 .1).contains(&pos.1)
}

fn overlaps(a: Rect, b: Rect) -> bool {
    a.0 .0 <= b.1 .0 && b.0 .0 <= a.1 .0 && a.0 .1 <= b.1 .1 && b.0 .1 <= a.1 .1
}

fn point(value: &str) -> Option<Point> {
    super::metadata::point(value).ok()
}

fn column(value: &str) -> Option<u32> {
    let number = value.bytes().try_fold(0u32, |index, byte| {
        byte.is_ascii_alphabetic().then_some(())?;
        index
            .checked_mul(26)?
            .checked_add(u32::from(byte.to_ascii_uppercase() - b'A' + 1))
    })?;
    number.checked_sub(1).filter(|&value| value <= MAX_COL)
}
