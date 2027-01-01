use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::rc::Rc;

use calamine::{DataRef, XlsxFormulaMetadata};

use crate::EditRefusal;

use super::super::{display_style, metadata, open_book};
use super::book::Book;
use super::{number, Point, Result, DAMAGED};

#[derive(Clone, Debug, Default, PartialEq)]
pub(super) enum Value {
    #[default]
    Empty,
    Number(f64),
    Text(String),
    Bool(bool),
    Error(String),
    IsoDate(String),
    IsoDuration(String),
}

impl Value {
    pub fn from_reader(value: &DataRef<'_>) -> Self {
        match value {
            DataRef::Empty => Self::Empty,
            DataRef::Int(value) => Self::Number(*value as f64),
            DataRef::Float(value) => Self::Number(*value),
            DataRef::DateTime(value) => Self::Number(value.as_f64()),
            DataRef::Bool(value) => Self::Bool(*value),
            DataRef::SharedString(value) => Self::Text((*value).into()),
            DataRef::String(value) => Self::Text(value.clone()),
            DataRef::Error(value) => Self::Error(value.to_string()),
            DataRef::DateTimeIso(value) => Self::IsoDate(value.clone()),
            DataRef::DurationIso(value) => Self::IsoDuration(value.clone()),
        }
    }

    pub fn display(&self, style: Option<&str>, epoch: bool) -> String {
        match self {
            Self::Number(value) => {
                number::display(&DataRef::Float(*value), style, epoch).into_owned()
            }
            Self::Empty => String::new(),
            Self::Bool(true) => "TRUE".into(),
            Self::Bool(false) => "FALSE".into(),
            Self::Text(value)
            | Self::Error(value)
            | Self::IsoDate(value)
            | Self::IsoDuration(value) => value.clone(),
        }
    }

    pub fn blank(&self) -> bool {
        matches!(self, Self::Empty)
            || matches!(self, Self::Text(text) | Self::IsoDate(text) | Self::IsoDuration(text) if text.is_empty())
    }
}

#[derive(Default)]
pub(super) struct Witness {
    pub value: Value,
    pub formula: String,
    pub shown_value: String,
}

pub(super) struct Snapshot {
    pub cells: BTreeMap<Point, Witness>,
    pub notes: BTreeMap<Point, metadata::CellNote>,
    formats: Rc<[Option<String>]>,
}

impl Snapshot {
    pub fn format(&self, style: usize) -> Option<&str> {
        self.formats.get(style).and_then(|code| code.as_deref())
    }

    pub fn set(&mut self, pos: Point, value: Value, formula: String) {
        if value.blank() && formula.is_empty() {
            self.cells.remove(&pos);
        } else {
            self.cells.insert(
                pos,
                Witness {
                    value,
                    formula,
                    shown_value: String::new(),
                },
            );
        }
    }

    pub fn compare(&self, actual: &Self) -> Result<()> {
        if self.cells.len() != actual.cells.len()
            || self
                .cells
                .iter()
                .zip(&actual.cells)
                .any(|((pos, expected), (read_at, actual))| {
                    pos != read_at
                        || expected.value != actual.value
                        || expected.formula != actual.formula
                })
        {
            return Err(EditRefusal::ProofStructure);
        }
        Ok(())
    }
}

pub(super) fn read(bytes: &[u8], book: &Book, decorations: bool) -> Result<Vec<Snapshot>> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        read_inner(bytes, book, decorations)
    }))
    .map_err(|_| DAMAGED)?
}

/// A row or cell that wasn't written is the same XML, not simply the same
/// value. A formula cache is the sole exception, and only its <v> may go.
pub(super) fn prove_elements(
    bytes: &[u8],
    book: &Book,
    plans: &[BTreeMap<Point, super::WriteCell>],
    clear: &[std::collections::BTreeSet<Point>],
    limits: &crate::Limits,
) -> Result<()> {
    use super::{sheet::Sheet, MAX_COL};
    use crate::edit::xml::Patches;

    let mut package = crate::package::Package::open(bytes, limits)?;
    for (index, tab) in book.tabs.iter().enumerate() {
        let Some(old) = &tab.sheet else { continue };
        let plan = &plans[index];
        let clear = &clear[index];
        if plan.is_empty() && clear.is_empty() {
            continue;
        }
        let actual = Sheet::read(&mut package, &old.path).map_err(|_| EditRefusal::ProofRead)?;
        for (&number, row) in &old.rows {
            let rerendered = actual
                .rows
                .get(&number)
                .ok_or(EditRefusal::ProofStructure)?;
            let columns = (number, 0)..=(number, MAX_COL);
            if plan.range(columns.clone()).next().is_none() {
                let mut patches = Patches::default();
                for pos in clear.range(columns.clone()) {
                    if let Some(value) = old.cells.get(pos).and_then(|cell| cell.v) {
                        patches.replace(value.whole(), String::new());
                    }
                }
                if !patches.prove_reversible_region(
                    &old.bytes,
                    row.span.whole(),
                    &actual.bytes[rerendered.span.whole()],
                )? {
                    return Err(EditRefusal::ProofStructure);
                }
            } else {
                for (&pos, cell) in old.cells.range(columns.clone()) {
                    if plan.contains_key(&pos) {
                        continue;
                    }
                    let reread = actual.cells.get(&pos).ok_or(EditRefusal::ProofStructure)?;
                    let mut patches = Patches::default();
                    if let Some(value) = cell.v.filter(|_| clear.contains(&pos)) {
                        patches.replace(value.whole(), String::new());
                    }
                    if !patches.prove_reversible_region(
                        &old.bytes,
                        cell.span.whole(),
                        &actual.bytes[reread.span.whole()],
                    )? {
                        return Err(EditRefusal::ProofStructure);
                    }
                }
                if actual
                    .cells
                    .range(columns)
                    .any(|(pos, _)| !old.cells.contains_key(pos) && !plan.contains_key(pos))
                {
                    return Err(EditRefusal::ProofStructure);
                }
            }
        }
        if actual.rows.keys().any(|&row| {
            !old.rows.contains_key(&row) && plan.range((row, 0)..=(row, MAX_COL)).next().is_none()
        }) {
            return Err(EditRefusal::ProofStructure);
        }
    }
    Ok(())
}

fn read_inner(bytes: &[u8], book: &Book, decorations: bool) -> Result<Vec<Snapshot>> {
    let mut workbook = open_book(bytes)?;
    let mut zip = decorations
        .then(|| zip::ZipArchive::new(std::io::Cursor::new(bytes)))
        .transpose()
        .map_err(|_| DAMAGED)?;
    let mut output = Vec::new();
    let mut formats = None::<Rc<[Option<String>]>>;
    let mut budget = super::super::super::MAX_CELLS;
    let mut strings = 0usize;
    for tab in &book.tabs {
        let mut snapshot = Snapshot {
            cells: BTreeMap::new(),
            notes: BTreeMap::new(),
            formats: Rc::from(Vec::new()),
        };
        if let Some(sheet) = &tab.sheet {
            if let Some(zip) = &mut zip {
                let mut unread = BTreeSet::new();
                snapshot.notes = metadata::sheet(zip, &sheet.path, &mut unread)?.cells;
                if !unread.is_empty() {
                    return Err(DAMAGED);
                }
            }
            let mut reader = workbook
                .worksheet_cells_reader(&tab.name)
                .map_err(|_| DAMAGED)?;
            if decorations {
                snapshot.formats = Rc::clone(formats.get_or_insert_with(|| {
                    reader
                        .styles()
                        .iter()
                        .map(|style| {
                            style
                                .number_format
                                .as_ref()
                                .and_then(|number| {
                                    display_style(number.format_id, &number.format_code)
                                })
                                .map(str::to_owned)
                        })
                        .collect::<Vec<_>>()
                        .into()
                }));
            }
            let mut anchors = HashMap::new();
            while let Some(cell) = reader
                .next_cell_with_formula_metadata()
                .map_err(|_| DAMAGED)?
            {
                let pos = cell.pos;
                let value = Value::from_reader(&cell.value);
                let formula = match cell.formula {
                    Some(XlsxFormulaMetadata::Normal { formula }) => formula,
                    Some(XlsxFormulaMetadata::Shared {
                        shared_index,
                        formula,
                        ..
                    }) => {
                        if anchors
                            .insert(shared_index, (pos, formula.clone()))
                            .is_some()
                        {
                            return Err(DAMAGED);
                        }
                        formula
                    }
                    Some(XlsxFormulaMetadata::SharedDerived { shared_index }) => {
                        let (origin, formula) = anchors.get(&shared_index).ok_or(DAMAGED)?;
                        calamine::expand_shared_formula(formula, *origin, pos)
                            .map_err(|_| DAMAGED)?
                    }
                    None => String::new(),
                    Some(_) => return Err(EditRefusal::UnsupportedStructure),
                };
                if value.blank() && formula.is_empty() {
                    continue;
                }
                let style = sheet
                    .cells
                    .get(&pos)
                    .and_then(|cell| cell.style)
                    .unwrap_or_default();
                let shown_value = if decorations {
                    number::display(&cell.value, snapshot.format(style), book.epoch).into_owned()
                } else {
                    String::new()
                };
                budget = budget.checked_sub(1).ok_or(EditRefusal::Limit)?;
                strings = strings.saturating_add(
                    shown_value.len()
                        + formula.len()
                        + match &value {
                            Value::Text(value)
                            | Value::Error(value)
                            | Value::IsoDate(value)
                            | Value::IsoDuration(value) => value.len(),
                            _ => 0,
                        },
                );
                if strings > 48 << 20 {
                    return Err(EditRefusal::Limit);
                }
                let witness = Witness {
                    value,
                    formula,
                    shown_value,
                };
                if snapshot.cells.insert(pos, witness).is_some() {
                    return Err(DAMAGED);
                }
            }
        }
        output.push(snapshot);
    }
    Ok(output)
}

pub(super) fn shown(value: &str, formula: &str, note: Option<&metadata::CellNote>) -> String {
    let (link, display, comment) = note.map_or((None, None, None), |note| {
        (
            note.link.as_deref(),
            note.display.as_deref(),
            note.comment.as_deref(),
        )
    });
    let value = if value.is_empty() {
        display.unwrap_or("")
    } else {
        value
    };
    let escaped = super::super::super::cell_text(value, formula, link, comment);
    let normalized = crate::normalize::text(&escaped);
    let mut chars = normalized.chars();
    let mut result = String::new();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            result.push(chars.next().unwrap_or(ch));
        } else {
            result.push(ch);
        }
    }
    result
}
