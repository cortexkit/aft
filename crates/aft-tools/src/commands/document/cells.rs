//! Select cells from the extractor's Markdown table, never from the workbook.

use std::fmt::Write as _;
use std::path::Path;

use aft_documents::{DocumentText, GapKind, Part};
use serde_json::json;

use crate::protocol::Response;

fn fields(line: &str) -> Option<Vec<&str>> {
    let line = line.trim().strip_prefix('|')?;
    let mut fields = Vec::new();
    let (mut start, mut escaped) = (0, false);
    for (index, byte) in line.bytes().enumerate() {
        match byte {
            b'|' if !escaped => {
                fields.push(line[start..index].trim());
                start = index + 1;
            }
            _ => {}
        }
        escaped = byte == b'\\' && !escaped;
    }
    (!fields.is_empty() && start == line.len()).then_some(fields)
}

fn column(letters: &str) -> Option<u32> {
    let mut result = 0u32;
    for letter in letters.bytes().map(|b| b.to_ascii_uppercase()) {
        if !letter.is_ascii_uppercase() {
            return None;
        }
        result = result
            .checked_mul(26)?
            .checked_add(u32::from(letter - b'A' + 1))?;
    }
    (result != 0).then_some(result)
}

fn letters(mut column: u32) -> String {
    let mut result = Vec::new();
    while column > 0 {
        column -= 1;
        result.push(char::from(b'A' + (column % 26) as u8));
        column /= 26;
    }
    result.into_iter().rev().collect()
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Cell {
    col: u32,
    row: u32,
}

impl Cell {
    fn parse(name: &str) -> Option<Self> {
        let boundary = name.find(|c: char| !c.is_ascii_alphabetic())?;
        let (col, row) = name.split_at(boundary);
        Some(Self {
            col: column(col)?,
            row: row_number(row)?,
        })
    }
}

fn row_number(row: &str) -> Option<u32> {
    if !row.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    row.parse().ok().filter(|row| *row > 0)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Range {
    first: Cell,
    last: Cell,
}

impl Range {
    fn parse(input: &str) -> Option<Self> {
        let input = input.trim();
        let (first, last) = input.split_once(':').unwrap_or((input, input));
        let (first, last) = (Cell::parse(first)?, Cell::parse(last)?);
        (first.col <= last.col && first.row <= last.row).then_some(Self { first, last })
    }
}

impl std::fmt::Display for Range {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(out, "{}{}", letters(self.first.col), self.first.row)?;
        if self.first != self.last {
            write!(out, ":{}{}", letters(self.last.col), self.last.row)?;
        }
        Ok(())
    }
}

fn columns(line: &str) -> Option<Vec<u32>> {
    let fields = fields(line)?;
    if fields[0] != "Row" {
        return None;
    }
    let columns: Vec<_> = fields[1..]
        .iter()
        .map(|name| column(name))
        .collect::<Option<_>>()?;
    (!columns.is_empty() && columns.windows(2).all(|pair| pair[0] < pair[1])).then_some(columns)
}

pub(super) fn is_header(line: &str) -> bool {
    columns(line).is_some()
}

/// Point a changed row at the cells that changed, using the same displayed
/// column labels as the cell selector.
pub(in crate::commands) fn edit_place(
    doc: &DocumentText,
    other: &DocumentText,
    line: u32,
) -> Option<String> {
    let part = doc.part_at(line)?;
    let aft_documents::Locator::Sheet { name, .. } = &part.locator else {
        return None;
    };
    let new_fields = fields(doc.text.lines().nth(line.checked_sub(1)? as usize)?)?;
    let row = row_number(new_fields[0])?;
    let shown_columns = doc
        .text
        .lines()
        .skip(part.first_line as usize)
        .find_map(columns)?;
    if new_fields.len() != shown_columns.len() + 1 {
        return None;
    }
    let other_row = other.parts.iter().find(|part| {
        matches!(&part.locator, aft_documents::Locator::Sheet { name: sheet, .. } if sheet == name)
    }).and_then(|part| {
        let mut lines = other.text.lines().skip(part.first_line as usize);
        let other_columns = lines.find_map(columns)?;
        if other_columns != shown_columns {
            return None;
        }
        lines.next(); // The table rule is not a data row.
        lines.map_while(fields)
            .find(|fields| row_number(fields[0]) == Some(row))
    });
    let mut changed = shown_columns
        .iter()
        .zip(&new_fields[1..])
        .enumerate()
        .filter_map(|(index, (col, value))| {
            let previous = other_row
                .as_ref()
                .and_then(|fields| fields.get(index + 1))
                .copied()
                .unwrap_or_default();
            (*value != previous).then_some(*col)
        });
    let first = changed.next()?;
    let place = format!("{name}!{}{row}", letters(first));
    Some(match changed.last() {
        Some(last) => format!("{place}:{}{row}", letters(last)),
        None => place,
    })
}

struct Table<'a> {
    columns: Vec<u32>,
    header_line: usize,
    data: &'a str,
}

impl<'a> Table<'a> {
    fn parse(text: &'a str, first_line: usize) -> Option<Self> {
        let mut lines = text.split_inclusive('\n').enumerate();
        let mut offset = 0;
        let (header_line, columns) = loop {
            let (index, line) = lines.next()?;
            offset += line.len();
            if line.trim_start().starts_with('|') {
                break (first_line + index, columns(line)?);
            }
        };
        let (_, separator) = lines.next()?;
        let rule = fields(separator)?;
        if rule.len() != columns.len() + 1
            || !rule.iter().all(|field| {
                let dashes = field.trim_matches(':');
                dashes.len() >= 3 && dashes.bytes().all(|byte| byte == b'-')
            })
        {
            return None;
        }
        offset += separator.len();
        Some(Self {
            columns,
            header_line,
            data: &text[offset..],
        })
    }

    fn select(&self, requested: Range) -> Option<Selection> {
        let first_column = self
            .columns
            .partition_point(|col| *col < requested.first.col);
        let after_column = self
            .columns
            .partition_point(|col| *col <= requested.last.col);
        let columns = &self.columns[first_column..after_column];
        let mut output = String::new();
        let mut full = false;
        if !columns.is_empty() {
            push_row(&mut output, "Row", columns.iter().copied().map(letters));
            push_row(&mut output, "---", columns.iter().map(|_| "---"));
        }
        let (mut table_first_row, mut table_last_row) = (None, 0);
        let mut table_rows = 0;
        let (mut shown_first, mut shown_last) = (None, 0);
        let (mut first_line, mut last_line, mut shown_rows) = (0, 0, 0);
        for (index, line) in self.data.lines().enumerate() {
            if !line.trim_start().starts_with('|') {
                break;
            }
            let body = fields(line)?;
            if body.len() != self.columns.len() + 1 {
                return None;
            }
            let row = row_number(body[0])?;
            if table_last_row >= row {
                return None;
            }
            table_first_row.get_or_insert(row);
            table_last_row = row;
            table_rows += 1;
            if full
                || columns.is_empty()
                || !(requested.first.row..=requested.last.row).contains(&row)
            {
                continue;
            }
            let cells = &body[1 + first_column..1 + after_column];
            if cells.iter().all(|cell| cell.is_empty()) {
                continue;
            }
            let mut display = String::new();
            push_row(&mut display, body[0], cells.iter().copied());
            if output.len() + display.len() > crate::tool_output::LIST_BODY_BYTES
                || shown_rows == crate::tool_output::LIST_BODY_LINES
            {
                full = true;
                continue;
            }
            shown_rows += 1;
            let line = self.header_line + 2 + index;
            if shown_first.get_or_insert(row) == &row {
                first_line = line;
            }
            shown_last = row;
            last_line = line;
            output.push_str(&display);
        }
        let used = Range {
            first: Cell {
                col: self.columns[0],
                row: table_first_row?,
            },
            last: Cell {
                col: *self.columns.last()?,
                row: table_last_row,
            },
        };
        let shown = shown_first.map(|row| Range {
            first: Cell {
                col: columns[0],
                row,
            },
            last: Cell {
                col: *columns.last().unwrap(),
                row: shown_last,
            },
        });
        Some(Selection {
            used,
            table_rows,
            shown,
            first_line,
            last_line,
            output,
            full,
        })
    }
}

fn push_row(out: &mut String, row: &str, values: impl IntoIterator<Item = impl AsRef<str>>) {
    let _ = write!(out, "| {row} |");
    for value in values {
        let _ = write!(out, " {} |", value.as_ref());
    }
    out.push('\n');
}

struct Selection {
    used: Range,
    table_rows: u32,
    shown: Option<Range>,
    first_line: usize,
    last_line: usize,
    output: String,
    full: bool,
}

pub(super) fn zoom(
    id: &str,
    doc: &DocumentText,
    path: &Path,
    sheet: &Part,
    end: usize,
    range: &str,
) -> Response {
    let Some(requested) = Range::parse(range) else {
        return Response::error(
            id,
            "invalid_range",
            format!("Invalid cell range '{range}'. Use A1 or A1:D20."),
        );
    };
    let first = sheet.first_line as usize;
    let mut lines = doc.text.split_inclusive('\n');
    let offset = lines
        .by_ref()
        .take(first.saturating_sub(1))
        .map(str::len)
        .sum::<usize>();
    let length = lines
        .take(end.saturating_sub(first) + 1)
        .map(str::len)
        .sum::<usize>();
    let body = &doc.text[offset..offset + length];
    let sheet_range = body
        .lines()
        .next()
        .and_then(|line| super::render::marker_detail(sheet, line))
        .and_then(|detail| Range::parse(detail.split(',').next()?.trim()));
    let was_cut = doc.gaps.iter().any(|gap| {
        matches!(
            gap.kind,
            GapKind::RowsLeftOut | GapKind::ColumnsLeftOut | GapKind::TextCut
        ) && gap.place.as_deref() == Some(sheet.label.as_str())
    });
    let selection = Table::parse(body, first).and_then(|table| table.select(requested));
    let Some(selection) = selection else {
        return Response::error(
            id,
            "symbol_not_found",
            format!("No extracted cell table for sheet '{}'.", sheet.label),
        );
    };
    let Some(shown) = selection.shown else {
        let why = if selection.full {
            "The requested row is too wide for this reply. Use fewer columns.".into()
        } else {
            let width = if was_cut {
                format!(
                    "The extracted text ends at row {}.",
                    selection.used.last.row
                )
            } else {
                format!("The sheet uses {}.", sheet_range.unwrap_or(selection.used))
            };
            format!("No cells with content in {}!{range}. {width}", sheet.label)
        };
        return Response::error(id, "symbol_not_found", why);
    };
    let mut response = Response::success(
        id,
        json!({
            "kind":"document_cells", "name":format!("{}!{shown}",sheet.label), "content":selection.output,
            "content_files":[path], "format":doc.format,
            "range":{"start_line":selection.first_line,"end_line":selection.last_line},
            "complete": shown == requested && !selection.full,
        }),
    );
    if shown != requested || selection.full {
        let why = if selection.full {
            "The reply reached its limit. Use a smaller cell range.".into()
        } else if was_cut {
            let last = selection.used.last.row;
            if let Some(end) = sheet_range
                .map(|range| range.last.row)
                .filter(|end| *end > last && requested.last.row > last)
            {
                let kept = if selection.table_rows == last {
                    format!("the first {last} rows")
                } else {
                    format!("rows with text through row {last}")
                };
                format!("The sheet goes on to row {end}, but AFT keeps {kept}.")
            } else {
                format!("The extracted text ends at row {last}.")
            }
        } else if sheet_range.unwrap_or(selection.used) == shown {
            "The sheet has no cells beyond that.".into()
        } else {
            "Only cells with content are shown.".into()
        };
        response.data["document_notice"] = format!("Shown: {shown}. {why}").into();
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn document_cell_table_preserves_escaped_pipes_and_backslashes() {
        let text = "── sheet Budget: A11:C12 ──\n| Row | A | B | C |\n| --- | --- | --- | --- |\n| 11 | a | b | c |\n| 12 | ends\\\\ | pipes\\|stay | outside |\n";
        let table = Table::parse(text, 4).unwrap();
        let selected = table.select(Range::parse("A12:B12").unwrap()).unwrap();
        assert_eq!(selected.shown.unwrap().to_string(), "A12:B12");
        assert_eq!(
            selected.output,
            "| Row | A | B |\n| --- | --- | --- |\n| 12 | ends\\\\ | pipes\\|stay |\n"
        );
        assert_eq!(selected.first_line, 8);
    }

    #[test]
    fn document_cell_table_rejects_bad_columns_rows_and_dangling_pipes() {
        assert!(columns("| Row | C | A |").is_none());
        assert!(fields("| A | B \\|").is_none());
        let repeated = "| Row | AA |\n| --- | --- |\n| 1 | alpha |\n| 1 | beta |\n";
        let table = Table::parse(repeated, 1).unwrap();
        assert!(table.select(Range::parse("AA1").unwrap()).is_none());
        assert!(Range::parse("AA20:AZ1").is_none());
        assert!(Range::parse("A+1").is_none());
    }

    #[test]
    fn document_cell_table_preserves_sparse_rows_and_columns() {
        let table = Table::parse(
            "| Row | A | C |\n| --- | --- | --- |\n| 2 | α | 20 |\n| 8 | β | 60 |\n",
            1,
        )
        .unwrap();
        let result = table.select(Range::parse("A1:C9").unwrap()).unwrap();
        assert_eq!(
            result.output,
            "| Row | A | C |\n| --- | --- | --- |\n| 2 | α | 20 |\n| 8 | β | 60 |\n"
        );
        assert!(table
            .select(Range::parse("B2").unwrap())
            .unwrap()
            .shown
            .is_none());
    }
}
