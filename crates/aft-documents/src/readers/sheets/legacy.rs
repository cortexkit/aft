use std::{collections::BTreeMap, io::Cursor, sync::Arc};

use calamine::{
    Data, DataRef, Dimensions, Ods, OdsError, Range, Reader, SheetType, SheetVisible, Xls,
    XlsError, XlsOptions,
};
use sheet_xml::events::Event;

use super::{
    archive, budget, damaged, number, DocumentError, GapKind, Limits, Point, Sheet, TextBuilder,
    MAX_CELLS,
};

mod biff;
mod ods_visual;

#[derive(Default)]
struct VisualSheet {
    notes: BTreeMap<Point, Arc<VisualCell>>,
    merges: Vec<Dimensions>,
    charts: u32,
    pictures: u32,
}

#[derive(Default)]
struct VisualCell {
    format: Option<Arc<str>>,
    display: Option<String>,
    link: Option<String>,
    comment: Option<String>,
}

impl VisualSheet {
    fn gaps(&self, name: &str, text: &mut TextBuilder) {
        if self.charts != 0 {
            text.gap(GapKind::Chart, Some(name.into()), self.charts);
        }
        if self.pictures != 0 {
            text.gap(GapKind::Picture, Some(name.into()), self.pictures);
        }
    }
}

pub(super) fn ods(
    bytes: &[u8],
    limits: &Limits,
    text: &mut TextBuilder,
    cells: &mut usize,
) -> Result<(), DocumentError> {
    let (mut zip, unread) = archive::inspect(bytes, limits.unpacked_bytes)?;
    if unread.contains("content.xml") || unread.contains("mimetype") {
        return Err(damaged());
    }
    preflight_ods(&mut zip, limits.unpacked_bytes)?;
    let manifest = "META-INF/manifest.xml";
    let missing_manifest = unread.contains(manifest) || zip.index_for_name(manifest).is_none();
    let mut visuals = ods_visual::read(&mut zip, limits, missing_manifest)?;
    let repaired = if missing_manifest {
        let markup = r#"<manifest:manifest xmlns:manifest="urn:oasis:names:tc:opendocument:xmlns:manifest:1.0"/>"#;
        Some(archive::rewrite(
            &mut zip,
            &unread,
            &[(manifest.into(), markup.into())],
            limits.file_bytes.saturating_add(8 << 20),
        )?)
    } else {
        None
    };
    let mut book =
        std::panic::catch_unwind(|| Ods::new(Cursor::new(repaired.as_deref().unwrap_or(bytes))))
            .map_err(|_| damaged())?
            .map_err(|error| match error {
                OdsError::Password => DocumentError::Protected,
                OdsError::CellLimitExceeded { .. } => budget(limits.unpacked_bytes),
                _ => damaged(),
            })?;
    for tab in book.sheets_metadata().to_vec() {
        if text.is_full() {
            break;
        }
        let values = book.worksheet_range(&tab.name).map_err(|_| damaged())?;
        let formulas = book.worksheet_formula(&tab.name).map_err(|_| damaged())?;
        let visual = visuals.remove(&tab.name).unwrap_or_default();
        visual.gaps(&tab.name, text);
        raster(&values, &formulas, visual, false, text, cells)?.finish(
            &tab.name,
            tab.visible != SheetVisible::Visible,
            text,
        );
    }
    for path in &unread {
        text.gap(GapKind::UnreadPart, Some(path.clone()), 1);
    }
    if missing_manifest && !unread.contains(manifest) {
        text.gap(GapKind::UnreadPart, Some(manifest.into()), 1);
    }
    Ok(())
}

pub(super) fn xls(
    bytes: &[u8],
    limits: &Limits,
    text: &mut TextBuilder,
    cells: &mut usize,
) -> Result<(), DocumentError> {
    if crate::format::bare_biff(bytes) {
        return Err(DocumentError::NotSupported);
    }
    let mut compound = cfb::CompoundFile::open(Cursor::new(bytes)).map_err(|_| damaged())?;
    let workbook = compound
        .entry("/Workbook")
        .or_else(|_| compound.entry("/Book"))
        .map_err(|_| damaged())?;
    if workbook.len() > bytes.len() as u64 {
        return Err(damaged());
    }
    if workbook.len() > limits.unpacked_bytes {
        return Err(budget(limits.unpacked_bytes));
    }
    let mut visuals = biff::read(&mut compound, limits)?.into_iter();
    drop(compound);
    let mut options = XlsOptions::default();
    options.max_cells = dense_cap(limits.unpacked_bytes);
    let mut book = std::panic::catch_unwind(|| Xls::new_with_options(Cursor::new(bytes), options))
        .map_err(|_| damaged())?
        .map_err(|error| match error {
            XlsError::Password => DocumentError::Protected,
            XlsError::CellLimitExceeded { .. } => budget(limits.unpacked_bytes),
            _ => damaged(),
        })?;
    let epoch = book.has_1904_epoch();
    for tab in book.sheets_metadata().to_vec() {
        if text.is_full() {
            break;
        }
        let mut visual = visuals.next().unwrap_or_default();
        visual.gaps(&tab.name, text);
        let sheet = if tab.typ == SheetType::ChartSheet {
            text.gap(GapKind::Chart, Some(tab.name.clone()), 1);
            Sheet::default()
        } else {
            let values = book.worksheet_range(&tab.name).map_err(|_| damaged())?;
            let formulas = book.worksheet_formula(&tab.name).map_err(|_| damaged())?;
            visual.merges = book
                .merge_cells_by_sheet_name(&tab.name)
                .map_err(|_| damaged())?;
            raster(&values, &formulas, visual, epoch, text, cells)?
        };
        sheet.finish(&tab.name, tab.visible != SheetVisible::Visible, text);
    }
    Ok(())
}

fn dense_cap(limit: u64) -> usize {
    // Both ranges and their returned copies use storage even for blank cells.
    let bytes_per_cell = (std::mem::size_of::<Data>() + std::mem::size_of::<String>()) * 2;
    (limit / bytes_per_cell as u64).min(MAX_CELLS as u64) as usize
}

fn positioned<T: calamine::CellType>(range: &Range<T>) -> impl Iterator<Item = (Point, &T)> {
    let origin = range.start().unwrap_or((0, 0));
    range
        .used_cells()
        .map(move |(r, c, data)| ((origin.0 + r as u32, origin.1 + c as u32), data))
}

fn raster(
    values: &Range<Data>,
    formulas: &Range<String>,
    visual: VisualSheet,
    epoch: bool,
    text: &TextBuilder,
    cells: &mut usize,
) -> Result<Sheet, DocumentError> {
    let mut values = positioned(values).peekable();
    let mut formulas = positioned(formulas).peekable();
    let mut sheet = Sheet::default();
    let mut merges = super::xlsx::Merges::new(visual.merges);
    let mut notes = visual.notes.into_iter().peekable();
    loop {
        let value_pos = values.peek().map(|(pos, _)| *pos);
        let formula_pos = formulas.peek().map(|(pos, _)| *pos);
        let note_pos = notes.peek().map(|(pos, _)| *pos);
        let Some(pos) = value_pos
            .into_iter()
            .chain(formula_pos)
            .chain(note_pos)
            .min()
        else {
            break;
        };
        let value = values.next_if(|(p, _)| p == &pos).map(|(_, v)| v);
        let formula = formulas
            .next_if(|(p, _)| p == &pos)
            .map_or("", |(_, f)| f.as_str());
        let note = notes.next_if(|(p, _)| p == &pos).map(|(_, note)| note);
        if merges.covered(pos) || !sheet.offer(pos, cells)? {
            continue;
        }
        let value = match value {
            Some(Data::Int(v)) => DataRef::Int(*v),
            Some(Data::Float(v)) => DataRef::Float(*v),
            Some(Data::String(v) | Data::DateTimeIso(v) | Data::DurationIso(v)) => {
                DataRef::SharedString(v)
            }
            Some(Data::Bool(v)) => DataRef::Bool(*v),
            Some(Data::Error(v)) => DataRef::Error(v.clone()),
            Some(Data::DateTime(v)) => DataRef::DateTime(*v),
            _ => DataRef::Empty,
        };
        let (style, displayed, link, comment) =
            note.as_ref().map_or((None, None, None, None), |note| {
                (
                    note.format.as_deref(),
                    note.display.as_deref(),
                    note.link.as_deref(),
                    note.comment.as_deref(),
                )
            });
        let value = match displayed {
            Some(value) => value.into(),
            None => number::display(&value, style, epoch),
        };
        sheet.value(pos, &value, formula, link, comment, text.remaining());
    }
    Ok(sheet)
}

#[derive(Default)]
struct OdsExtent {
    rows: u64,
    cols: u64,
    first_row: Option<u64>,
    last_row: u64,
    left: u64,
    right: u64,
    row_repeats: u64,
    pending_blanks: u64,
    string_bytes: u64,
    repeated_bytes: u64,
    populated: bool,
}

fn preflight_ods(zip: &mut archive::Archive<'_>, limit: u64) -> Result<(), DocumentError> {
    let mut xml = archive::xml(zip, "content.xml")?.ok_or_else(damaged)?;
    let mut buf = Vec::new();
    let mut extent = OdsExtent::default();
    let mut dense = 0u64;
    let mut staging = 0u64;
    let mut cloned = 0u64;
    loop {
        match archive::next(&mut xml, &mut buf)? {
            Event::Start(tag) => match tag.name().as_ref() {
                "table:table" => {
                    extent = OdsExtent {
                        left: u64::MAX,
                        ..Default::default()
                    }
                }
                "table:table-row" => {
                    extent.row_repeats =
                        repeat(&tag, "table:number-rows-repeated")?.min(1_048_576 - extent.rows);
                    extent.cols = 0;
                    extent.pending_blanks = 0;
                    extent.populated = false;
                    extent.string_bytes = 0;
                }
                "table:table-cell" | "table:covered-table-cell" => {
                    // Calamine stages pending blank cells only when another cell
                    // follows. A trailing repeated blank run is never allocated.
                    extent.cols += extent.pending_blanks;
                    staging += extent.pending_blanks;
                    extent.pending_blanks = 0;
                    let repeats = repeat(&tag, "table:number-columns-repeated")?
                        .min(16_384u64.saturating_sub(extent.cols));
                    let at = xml.buffer_position();
                    let has_value = [
                        "office:value",
                        "office:string-value",
                        "office:date-value",
                        "office:time-value",
                        "office:boolean-value",
                        "table:formula",
                    ]
                    .into_iter()
                    .any(|key| tag.try_get_attribute(key).ok().flatten().is_some());
                    let string =
                        archive::attr(&tag, "office:value-type")?.as_deref() == Some("string");
                    let tag_bytes = tag.len() as u64;
                    let name = tag.name().as_ref().to_owned();
                    let mut nonempty = has_value;
                    loop {
                        match archive::next(&mut xml, &mut buf)? {
                            Event::Text(text) if string => nonempty |= !text.as_ref().is_empty(),
                            Event::GeneralRef(_) if string => nonempty = true,
                            Event::End(tag) if tag.name().as_ref() == name => break,
                            Event::Eof => return Err(damaged()),
                            _ => {}
                        }
                    }
                    if nonempty && repeats != 0 {
                        extent.left = extent.left.min(extent.cols);
                        extent.cols += repeats;
                        staging += repeats;
                        extent.right = extent.right.max(extent.cols);
                        extent.populated = true;
                        extent.string_bytes =
                            extent.string_bytes.saturating_add(repeats.saturating_mul(
                                tag_bytes.saturating_add(xml.buffer_position() - at),
                            ));
                    } else {
                        extent.pending_blanks = repeats;
                    }
                    if staging > dense_cap(limit) as u64 || extent.string_bytes > limit {
                        return Err(budget(limit));
                    }
                }
                _ => {}
            },
            Event::End(tag) => match tag.name().as_ref() {
                "table:table-row" => {
                    if extent.populated && extent.row_repeats > 0 {
                        extent.first_row.get_or_insert(extent.rows);
                        extent.last_row = extent.rows + extent.row_repeats;
                        extent.repeated_bytes = extent
                            .repeated_bytes
                            .saturating_add(extent.string_bytes.saturating_mul(extent.row_repeats));
                        if extent.repeated_bytes > limit {
                            return Err(budget(limit));
                        }
                    }
                    extent.rows += extent.row_repeats;
                }
                "table:table" => {
                    if let Some(first) = extent.first_row {
                        dense += (extent.last_row - first) * (extent.right - extent.left);
                        cloned = cloned.saturating_add(extent.repeated_bytes);
                        if dense > dense_cap(limit) as u64 || cloned > limit {
                            return Err(budget(limit));
                        }
                    }
                }
                _ => {}
            },
            Event::Eof => return Ok(()),
            _ => {}
        }
    }
}

fn repeat(tag: &sheet_xml::events::BytesStart<'_>, attr: &str) -> Result<u64, DocumentError> {
    archive::attr(tag, attr)?.map_or(Ok(1), |value| value.parse().map_err(|_| damaged()))
}
