use std::collections::{BTreeMap, BTreeSet};

use crate::{DocumentText, EditRefusal, Locator};

use super::{address, column, point, Point, Result, MAX_ROW};

#[derive(Default)]
pub(super) struct Grid<'a> {
    pub columns: Vec<u32>,
    pub rows: BTreeMap<u32, Vec<String>>,
    heading: &'a str,
    header: Option<&'a str>,
    divider: Option<&'a str>,
}

pub(super) struct Change {
    pub pos: Point,
    pub old: String,
    pub new: String,
    pub append: bool,
}

pub(super) fn grids<'a>(
    text: &DocumentText,
    old: &'a str,
    new: &'a str,
) -> Result<Vec<(String, Vec<Change>)>> {
    let old_lines: Vec<_> = old.split_terminator('\n').collect();
    let mut new_lines = new.split_terminator('\n').peekable();
    let mut output = Vec::new();
    for (index, part) in text.parts.iter().enumerate() {
        let Locator::Sheet { name, .. } = &part.locator else {
            return Err(EditRefusal::Damaged);
        };
        let start = part.first_line as usize - 1;
        let end = text
            .parts
            .get(index + 1)
            .map_or(old_lines.len(), |next| next.first_line as usize - 2);
        let before = Grid::read(old_lines[start..end].iter().copied())?;
        if index != 0 && new_lines.next() != Some("") {
            return Err(EditRefusal::GeneratedText);
        }
        let mut lines = Vec::new();
        while let Some(&next) = new_lines.peek() {
            if next.is_empty() {
                break;
            }
            lines.push(next);
            new_lines.next();
        }
        if lines.first() != Some(&before.heading) {
            return Err(EditRefusal::GeneratedText);
        }
        if lines.get(1).copied() != before.header {
            return Err(EditRefusal::OutsideSheetPreview);
        }
        if lines.get(2).copied() != before.divider {
            return Err(EditRefusal::GeneratedText);
        }
        let after = Grid::read(lines.into_iter())?;
        let mut added = before.rows.last_key_value().map(|(row, _)| row + 1);
        let mut changes = Vec::new();
        if !before.rows.keys().all(|row| after.rows.contains_key(row)) {
            return Err(EditRefusal::SheetRows);
        }
        for (&row, values) in &after.rows {
            let previous = before.rows.get(&row);
            if previous.is_none() {
                if added != Some(row) {
                    return Err(
                        if before
                            .rows
                            .last_key_value()
                            .is_some_and(|(last, _)| *last > row)
                        {
                            EditRefusal::SheetRows
                        } else {
                            EditRefusal::OutsideSheetPreview
                        },
                    );
                }
                if values.iter().all(String::is_empty) {
                    return Err(EditRefusal::SheetRows);
                }
                added = Some(row + 1);
            }
            for (index, value) in values.iter().enumerate() {
                let old = previous.map_or("", |values| &values[index]);
                if old != value {
                    changes.push(Change {
                        pos: (row, before.columns[index]),
                        old: old.into(),
                        new: value.clone(),
                        append: previous.is_none(),
                    });
                }
            }
        }
        output.push((name.clone(), changes));
    }
    if new_lines.next().is_some() {
        return Err(EditRefusal::OutsideSheetPreview);
    }
    Ok(output)
}

impl<'a> Grid<'a> {
    fn read(mut lines: impl Iterator<Item = &'a str>) -> Result<Self> {
        let heading = lines.next().ok_or(EditRefusal::GeneratedText)?;
        let Some(header) = lines.next() else {
            return Ok(Self {
                heading,
                ..Self::default()
            });
        };
        let divider = lines.next().ok_or(EditRefusal::GeneratedText)?;
        let header_cells = split(header)?;
        let (row, columns) = header_cells
            .split_first()
            .ok_or(EditRefusal::GeneratedText)?;
        if row != "Row" || columns.is_empty() {
            return Err(EditRefusal::OutsideSheetPreview);
        }
        let columns = columns
            .iter()
            .map(|name| column(name).ok_or(EditRefusal::OutsideSheetPreview))
            .collect::<Result<Vec<_>>>()?;
        let mut rows = BTreeMap::new();
        for line in lines {
            let mut cells = split(line)?.into_iter();
            let row = cells
                .next()
                .and_then(|row| row.parse::<u32>().ok())
                .and_then(|row| row.checked_sub(1))
                .filter(|&row| row <= MAX_ROW)
                .ok_or(EditRefusal::OutsideSheetPreview)?;
            if cells.len() != columns.len() {
                return Err(EditRefusal::OutsideSheetPreview);
            }
            if rows.last_key_value().is_some_and(|(&last, _)| row <= last) {
                return Err(EditRefusal::SheetRows);
            }
            rows.insert(row, cells.collect());
        }
        Ok(Self {
            columns,
            rows,
            heading,
            header: Some(header),
            divider: Some(divider),
        })
    }
}

fn split(line: &str) -> Result<Vec<String>> {
    let line = line
        .strip_prefix('|')
        .filter(|line| line.ends_with('|'))
        .ok_or(EditRefusal::GeneratedText)?;
    let mut cells = Vec::new();
    let mut cell = String::new();
    let mut chars = line.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' => match chars.next() {
                Some(escaped @ ('|' | '\\')) => cell.push(escaped),
                _ => return Err(EditRefusal::GeneratedText),
            },
            '|' => {
                // The table renderer puts one padding space on either side.
                let value = cell
                    .strip_prefix(' ')
                    .and_then(|cell| cell.strip_suffix(' '))
                    .unwrap_or(&cell);
                cells.push(value.to_owned());
                cell.clear();
            }
            _ => cell.push(ch),
        }
    }
    if !cell.is_empty() {
        return Err(EditRefusal::GeneratedText);
    }
    Ok(cells)
}

pub(super) fn prove(
    before: &DocumentText,
    after: &DocumentText,
    expected: &[BTreeMap<Point, String>],
) -> Result<()> {
    if before.gaps != after.gaps
        || before.parts.len() != after.parts.len()
        || expected.len() != before.parts.len()
    {
        return Err(EditRefusal::ProofStructure);
    }
    let before_lines: Vec<_> = before.text.split_terminator('\n').collect();
    let after_lines: Vec<_> = after.text.split_terminator('\n').collect();
    for (index, ((old, new), expected)) in before
        .parts
        .iter()
        .zip(&after.parts)
        .zip(expected)
        .enumerate()
    {
        if old.label != new.label || old.kind != new.kind {
            return Err(EditRefusal::ProofStructure);
        }
        let old_grid = part_grid(before, &before_lines, index)?;
        let new_grid = part_grid(after, &after_lines, index)?;
        let columns = old_grid
            .columns
            .iter()
            .chain(&new_grid.columns)
            .copied()
            .collect::<BTreeSet<_>>();
        for row in old_grid
            .rows
            .keys()
            .chain(new_grid.rows.keys())
            .copied()
            .collect::<BTreeSet<_>>()
        {
            for &col in &columns {
                let pos = (row, col);
                let wanted = expected
                    .get(&pos)
                    .map_or_else(|| old_grid.at(pos), String::as_str);
                if wanted != new_grid.at(pos) {
                    return Err(EditRefusal::ProofText);
                }
            }
        }
        if expected
            .iter()
            .any(|(&pos, wanted)| new_grid.at(pos) != wanted)
        {
            return Err(EditRefusal::ProofText);
        }
    }
    Ok(())
}

fn part_grid<'a>(text: &DocumentText, lines: &[&'a str], index: usize) -> Result<Grid<'a>> {
    let start = text.parts[index].first_line as usize - 1;
    let end = text
        .parts
        .get(index + 1)
        .map_or(lines.len(), |part| part.first_line as usize - 2);
    Grid::read(lines[start..end].iter().copied())
}

impl Grid<'_> {
    fn at(&self, (row, col): Point) -> &str {
        self.rows
            .get(&row)
            .and_then(|row| {
                self.columns
                    .binary_search(&col)
                    .ok()
                    .map(|column| row[column].as_str())
            })
            .unwrap_or("")
    }
}

pub(super) fn range_text(start: Point, end: Point) -> String {
    if start == end {
        address(start)
    } else {
        format!("{}:{}", address(start), address(end))
    }
}

pub(super) fn range(value: &str) -> Option<(Point, Point)> {
    let (begin, end) = value.split_once(':').unwrap_or((value, value));
    let (begin, end) = (point(begin)?, point(end)?);
    (begin.0 <= end.0 && begin.1 <= end.1).then_some((begin, end))
}
