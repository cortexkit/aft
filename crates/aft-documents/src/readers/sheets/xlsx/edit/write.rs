use std::collections::{BTreeMap, BTreeSet};

use crate::edit::xml::{escape, Patches};
use crate::package::Span;
use crate::EditRefusal;

use super::super::super::BREAK;
use super::preview::range_text;
use super::proof::Value;
use super::sheet::Sheet;
use super::xml::{insert_content, prefix, set_attr, whole};
use super::{address, Point, Rect, Result, DAMAGED, MAX_COL};

pub(super) fn cell_breaks(old: &str, new: &str) -> Result<String> {
    if !old.contains('\r') {
        return Ok(new.replace(BREAK, "\n"));
    }
    // XML can distinguish a carriage return from a line feed, although the
    // preview prints the same marker for both. Preserve the separators in
    // unchanged text and use ordinary Excel line feeds for new markers.
    let mut breaks = BTreeMap::new();
    let mut display = String::new();
    let mut remaining = old;
    while let Some(at) = remaining.find(['\r', '\n']) {
        display.push_str(&crate::normalize::text(&remaining[..at]));
        let rest = &remaining[at..];
        let len = if rest.starts_with("\r\n") { 2 } else { 1 };
        breaks.insert(display.len(), &rest[..len]);
        display.push_str(BREAK);
        remaining = &rest[len..];
    }
    display.push_str(&crate::normalize::text(remaining));
    let mut result = String::new();
    let append_equal = |result: &mut String, range: std::ops::Range<usize>| {
        let mut start = range.start;
        for (&at, separator) in breaks.range(range.clone()) {
            if at + BREAK.len() <= range.end {
                result.push_str(&display[start..at]);
                result.push_str(separator);
                start = at + BREAK.len();
            }
        }
        result.push_str(&display[start..range.end]);
    };
    let mut start = 0;
    for edit in crate::edit::diff::words(&display, new)? {
        append_equal(&mut result, start..edit.old.start);
        result.push_str(&new[edit.new].replace(BREAK, "\n"));
        start = edit.old.end;
    }
    append_equal(&mut result, start..display.len());
    Ok(result)
}

pub(super) fn escape_text(value: &str) -> Result<String> {
    // XML normalizes physical carriage returns; a character reference keeps
    // the original character when Excel reads the text back.
    Ok(escape(value)?.replace('\r', "&#13;"))
}

pub(super) struct WriteCell {
    pub style: Option<usize>,
    pub value: Value,
    pub formula: String,
    pub rich: Option<String>,
}

impl WriteCell {
    fn kind(&self) -> &'static str {
        match self.value {
            Value::Text(_) => "inlineStr",
            Value::Bool(_) => "b",
            _ => "n",
        }
    }

    fn content(&self, p: &str) -> Result<String> {
        if !self.formula.is_empty() {
            return Ok(format!("<{p}f>{}</{p}f>", escape(&self.formula)?));
        }
        Ok(match &self.value {
            Value::Empty => String::new(),
            Value::Number(value) => format!("<{p}v>{value}</{p}v>"),
            Value::Bool(value) => format!("<{p}v>{}</{p}v>", u8::from(*value)),
            Value::Text(value) => match &self.rich {
                Some(runs) => format!("<{p}is xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\">{runs}</{p}is>"),
                None => format!("<{p}is><{p}t xml:space=\"preserve\">{}</{p}t></{p}is>", escape_text(value)?),
            },
            _ => return Err(EditRefusal::UnsupportedStructure),
        })
    }

    fn element(&self, p: &str, pos: Point) -> Result<String> {
        let address = address(pos);
        let style = self
            .style
            .map_or_else(String::new, |style| format!(" s=\"{style}\""));
        if self.value.blank() && self.formula.is_empty() {
            return Ok(format!("<{p}c r=\"{address}\"{style}/>"));
        }
        Ok(format!(
            "<{p}c r=\"{address}\"{style} t=\"{}\">{}</{p}c>",
            self.kind(),
            self.content(p)?
        ))
    }
}

pub(super) fn patches(
    sheet: &Sheet,
    plan: &BTreeMap<Point, WriteCell>,
    clear: &BTreeSet<Point>,
    tail: Option<(u32, u32)>,
    limit: u64,
) -> Result<Vec<u8>> {
    let mut patches = Patches::default();
    let mut insert = BTreeMap::<u32, BTreeMap<u32, &WriteCell>>::new();
    for (&pos, edit) in plan {
        if let Some(cell) = sheet.cells.get(&pos) {
            set_attr(&mut patches, &sheet.bytes, cell.span, "t", edit.kind())?;
            if let Some(style) = edit.style.filter(|_| cell.style.is_none()) {
                set_attr(
                    &mut patches,
                    &sheet.bytes,
                    cell.span,
                    "s",
                    &style.to_string(),
                )?;
            }
            let p = prefix(&sheet.bytes, cell.span)?;
            insert_content(&mut patches, &sheet.bytes, cell.span, edit.content(p)?)?;
            for value in [cell.v, cell.inline, cell.formula].into_iter().flatten() {
                patches.replace(whole(value), String::new());
            }
        } else {
            insert.entry(pos.0).or_default().insert(pos.1, edit);
        }
    }
    for pos in clear {
        if !plan.contains_key(pos) {
            if let Some(value) = sheet.cells.get(pos).and_then(|cell| cell.v) {
                patches.replace(whole(value), String::new());
            }
        }
    }
    let mut new_rows = BTreeMap::<usize, String>::new();
    for (row, entries) in insert {
        if let Some(existing) = sheet.rows.get(&row) {
            insert_cells(sheet, &mut patches, existing.span, row, &entries)?;
        } else {
            let next = sheet
                .rows
                .range(row..)
                .next()
                .map_or(sheet.data.close, |(_, next)| next.span.start);
            let row_xml = new_row(
                sheet,
                row,
                tail.map(|(previous, _)| previous)
                    .filter(|previous| row > *previous),
                &entries,
            )?;
            new_rows
                .entry(next as usize)
                .or_default()
                .push_str(&row_xml);
        }
    }
    for (at, content) in new_rows {
        if sheet.data.open == sheet.data.close && at == sheet.data.open as usize {
            insert_content(&mut patches, &sheet.bytes, sheet.data, content)?;
        } else {
            patches.replace(at..at, content);
        }
    }
    if plan.keys().any(|pos| !sheet.cells.contains_key(pos)) {
        dimension(sheet, &mut patches, plan)?;
    }
    patches.apply(&sheet.bytes, limit)
}

fn insert_cells(
    sheet: &Sheet,
    patches: &mut Patches,
    row: Span,
    number: u32,
    entries: &BTreeMap<u32, &WriteCell>,
) -> Result<()> {
    let p = prefix(&sheet.bytes, row)?;
    let mut insert = BTreeMap::<usize, String>::new();
    for (&column, edit) in entries {
        let at = sheet
            .cells
            .range((number, column)..=(number, MAX_COL))
            .next()
            .map_or(row.close, |(_, next)| next.span.start);
        insert
            .entry(at as usize)
            .or_default()
            .push_str(&edit.element(p, (number, column))?);
    }
    for (at, content) in insert {
        if row.open == row.close && at == row.open as usize {
            insert_content(patches, &sheet.bytes, row, content)?;
        } else {
            patches.replace(at..at, content);
        }
    }
    Ok(())
}

fn new_row(
    sheet: &Sheet,
    row: u32,
    template: Option<u32>,
    entries: &BTreeMap<u32, &WriteCell>,
) -> Result<String> {
    use std::fmt::Write;

    let p = prefix(&sheet.bytes, sheet.data)?;
    let mut xml = format!("<{p}row r=\"{}\"", row + 1);
    let mut blank_styles = BTreeMap::new();
    if let Some(index) = template {
        let above = sheet.rows.get(&index).ok_or(DAMAGED)?;
        if let Some(style) = above.style {
            let _ = write!(xml, " s=\"{style}\"");
        }
        for (attr, value) in &above.height {
            let _ = write!(xml, " {attr}=\"{}\"", escape(value)?);
        }
        for (&(_, col), cell) in sheet.cells.range((index, 0)..=(index, MAX_COL)) {
            if let Some(style) = cell.style.filter(|_| !entries.contains_key(&col)) {
                blank_styles.insert(col, style);
            }
        }
    }
    xml.push('>');
    for col in blank_styles
        .keys()
        .chain(entries.keys())
        .copied()
        .collect::<BTreeSet<_>>()
    {
        if let Some(edit) = entries.get(&col) {
            xml.push_str(&edit.element(p, (row, col))?);
        } else {
            let style = blank_styles[&col];
            let _ = write!(xml, "<{p}c r=\"{}\" s=\"{style}\"/>", address((row, col)));
        }
    }
    let _ = write!(xml, "</{p}row>");
    Ok(xml)
}

fn dimension(
    sheet: &Sheet,
    patches: &mut Patches,
    plan: &BTreeMap<Point, WriteCell>,
) -> Result<()> {
    let mut points = plan.keys().copied();
    let initial = points.next().ok_or(DAMAGED)?;
    let mut bounds = sheet
        .dimension
        .map_or((initial, initial), |(_, bounds)| bounds);
    for pos in std::iter::once(initial).chain(points) {
        bounds = include(bounds, pos);
    }
    if let Some((span, old)) = sheet.dimension {
        if bounds != old {
            set_attr(
                patches,
                &sheet.bytes,
                span,
                "ref",
                &range_text(bounds.0, bounds.1),
            )?;
        }
    } else {
        for &pos in sheet.cells.keys() {
            bounds = include(bounds, pos);
        }
        let p = prefix(&sheet.bytes, sheet.root)?;
        let at = sheet.sheet_pr.map_or(sheet.root.open, |pr| pr.end) as usize;
        patches.replace(
            at..at,
            format!("<{p}dimension ref=\"{}\"/>", range_text(bounds.0, bounds.1)),
        );
    }
    Ok(())
}

fn include((start, end): Rect, pos: Point) -> Rect {
    (
        (start.0.min(pos.0), start.1.min(pos.1)),
        (end.0.max(pos.0), end.1.max(pos.1)),
    )
}
