use std::borrow::Cow;
use std::collections::BTreeSet;
use std::fmt::Write;

use crate::{DocumentError, DocumentText, Format, GapKind, Limits, Locator, PartKind, TextBuilder};

mod archive;
mod legacy;
mod number;
mod xlsx;

pub(crate) use xlsx::edit;

pub(crate) const MAX_ROWS: usize = 20_000;
pub(crate) const MAX_COLS: usize = 200;
const MAX_CELLS: usize = 2_000_000;
type Point = (u32, u32);

pub fn read(format: Format, bytes: &[u8], limits: &Limits) -> Result<DocumentText, DocumentError> {
    let mut text = TextBuilder::new(limits.text_bytes);
    let mut cells = MAX_CELLS;
    match format {
        Format::Excel => xlsx::read(bytes, limits, &mut text, &mut cells)?,
        Format::OpenSheet => legacy::ods(bytes, limits, &mut text, &mut cells)?,
        Format::OldExcel => legacy::xls(bytes, limits, &mut text, &mut cells)?,
        _ => return Err(DocumentError::NotSupported),
    }
    Ok(text.finish(format, None))
}

fn damaged() -> DocumentError {
    DocumentError::Damaged {
        what: "workbook structure".into(),
    }
}
fn budget(limit: u64) -> DocumentError {
    DocumentError::UnpacksTooLarge { limit }
}

#[derive(Default)]
struct Sheet {
    first: Option<Point>,
    last: Point,
    columns: BTreeSet<u32>,
    rows: Vec<Row>,
    position: Option<Point>,
    represented: bool,
    rows_left_out: u32,
    columns_left_out: BTreeSet<u32>,
    buffered: usize,
    text_cut: bool,
}

struct Row {
    number: u32,
    cells: Vec<(u32, String)>,
}

impl Sheet {
    fn offer(&mut self, pos: Point, cells: &mut usize) -> Result<bool, DocumentError> {
        let (row, column) = pos;
        if self.position.is_some_and(|prev| prev >= pos) {
            return Err(damaged());
        }
        let new_row = self.position.is_none_or(|prev| prev.0 != row);
        if new_row {
            self.represented = false;
        }
        self.position = Some(pos);
        let first = self.first.get_or_insert(pos);
        first.1 = first.1.min(column);
        self.last = (row, self.last.1.max(column));
        if !self.represented && self.rows.len() == MAX_ROWS {
            if new_row {
                self.rows_left_out += 1;
            }
            return Ok(false);
        }
        if !self.columns.contains(&column) && self.columns.len() == MAX_COLS {
            self.columns_left_out.insert(column);
            return Ok(false);
        }
        if *cells == 0 {
            self.text_cut = true;
        }
        if self.text_cut {
            return Ok(false);
        }
        *cells -= 1;
        Ok(true)
    }

    fn value(
        &mut self,
        pos: Point,
        value: &str,
        formula: &str,
        link: Option<&str>,
        comment: Option<&str>,
        limit: usize,
    ) {
        let value = display_breaks(value);
        let added = [&*value, formula, link.unwrap_or(""), comment.unwrap_or("")]
            .into_iter()
            .map(|s| s.len() + s.bytes().filter(|b| matches!(b, b'|' | b'\\')).count())
            .sum::<usize>();
        if self.buffered.saturating_add(added).saturating_add(24) > limit {
            self.text_cut = true;
            return;
        }
        self.buffered += added + 24;
        let cell = cell_text(&value, formula, link, comment);
        self.columns.insert(pos.1);
        if !self.represented {
            self.rows.push(Row {
                number: pos.0,
                cells: Vec::new(),
            });
            self.represented = true;
        }
        if let Some(row) = self.rows.last_mut() {
            row.cells.push((pos.1, cell));
        }
    }

    fn finish(self, name: &str, hidden: bool, text: &mut TextBuilder) {
        let first = self.first.unwrap_or((0, 0));
        let a = address(first);
        let b = address(self.last);
        let mut detail = if a == b { a } else { format!("{a}:{b}") };
        if hidden {
            detail.push_str(", hidden");
        }
        if self.rows_left_out > 0 {
            if self.rows.len() == MAX_ROWS {
                let _ = write!(detail, ", first {MAX_ROWS} rows");
            }
            text.gap(GapKind::RowsLeftOut, Some(name.into()), self.rows_left_out);
        }
        if !self.columns_left_out.is_empty() {
            text.gap(
                GapKind::ColumnsLeftOut,
                Some(name.into()),
                self.columns_left_out.len() as u32,
            );
        }
        text.begin(
            PartKind::Sheet,
            name,
            Some(&detail),
            1,
            Locator::Sheet {
                name: name.into(),
                first_row: first.0 + 1,
                first_column: first.1 + 1,
            },
        );
        if !self.columns.is_empty() {
            let mut line = String::from("| Row |");
            for col in &self.columns {
                let _ = write!(line, " {} |", column_name(*col));
            }
            text.line(&line);
            let _ = text.line(&format!("| --- |{}", " --- |".repeat(self.columns.len())));
            for row in self.rows {
                if text.is_full() {
                    break;
                }
                line.clear();
                let _ = write!(line, "| {} |", row.number + 1);
                let mut values = row.cells.into_iter().peekable();
                for col in &self.columns {
                    if let Some((_, value)) = values.next_if(|(c, _)| c == col) {
                        if line.len().saturating_add(value.len()).saturating_add(3)
                            >= text.remaining()
                        {
                            text.cut();
                            break;
                        }
                        let _ = write!(line, " {value} |");
                    } else {
                        line.push_str("  |");
                    }
                }
                text.line(&line);
            }
        }
        if self.text_cut {
            text.cut();
        }
    }
}

const BREAK: &str = "<br>";

fn display_breaks(value: &str) -> Cow<'_, str> {
    if value.contains(['\r', '\n']) {
        Cow::Owned(value.replace("\r\n", BREAK).replace(['\r', '\n'], BREAK))
    } else {
        Cow::Borrowed(value)
    }
}

pub(crate) fn edit_preview_refusal(text: &DocumentText) -> Option<crate::EditRefusal> {
    use crate::EditRefusal;
    if text.format != Format::Excel {
        return None;
    }
    for (kind, refusal) in [
        (GapKind::RowsLeftOut, EditRefusal::SheetPreviewRows),
        (GapKind::ColumnsLeftOut, EditRefusal::SheetPreviewColumns),
        (GapKind::TextCut, EditRefusal::Limit),
        (GapKind::UnreadPart, EditRefusal::Damaged),
    ] {
        if text.gaps.iter().any(|gap| gap.kind == kind) {
            return Some(refusal);
        }
    }
    None
}

fn cell_text(value: &str, formula: &str, link: Option<&str>, comment: Option<&str>) -> String {
    let mut cell = String::new();
    escape_cell(&display_breaks(value), &mut cell);
    if !formula.is_empty() {
        if !value.is_empty() {
            cell.push_str(" (");
        }
        cell.push('=');
        escape_cell(
            formula
                .strip_prefix("of:=")
                .or_else(|| formula.strip_prefix('='))
                .unwrap_or(formula),
            &mut cell,
        );
        if !value.is_empty() {
            cell.push(')');
        }
    }
    if let Some(address) = link.filter(|address| *address != value) {
        if !cell.is_empty() {
            cell.push_str(" (");
        }
        escape_cell(address, &mut cell);
        if !value.is_empty() || !formula.is_empty() {
            cell.push(')');
        }
    }
    if let Some(comment) = comment {
        if !cell.is_empty() {
            cell.push(' ');
        }
        cell.push_str("[Comment: ");
        escape_cell(comment, &mut cell);
        cell.push(']');
    }
    cell
}

pub(crate) fn escape_cell(value: &str, cell: &mut String) {
    for ch in value.chars() {
        if matches!(ch, '|' | '\\') {
            cell.push('\\');
        }
        cell.push(if matches!(ch, '\r' | '\n') { ' ' } else { ch });
    }
}

fn address((row, col): Point) -> String {
    format!("{}{}", column_name(col), row + 1)
}

fn column_name(mut col: u32) -> String {
    let mut out = Vec::new();
    loop {
        out.push(char::from(b'A' + (col % 26) as u8));
        if col < 26 {
            break;
        }
        col = col / 26 - 1;
    }
    out.into_iter().rev().collect()
}
