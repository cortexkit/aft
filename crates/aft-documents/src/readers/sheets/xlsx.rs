use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap, HashMap};
use std::io::Cursor;

use calamine::{
    DataRef, Dimensions, Reader, SheetType, SheetVisible, Xlsx, XlsxError, XlsxFormulaMetadata,
};
use quick_xml::events::Event;

use super::{archive, damaged, number, DocumentError, GapKind, Limits, Point, Sheet, TextBuilder};

mod metadata;

pub(super) fn read(
    bytes: &[u8],
    limits: &Limits,
    text: &mut TextBuilder,
    cells: &mut usize,
) -> Result<(), DocumentError> {
    let mut zip = archive::open(bytes, limits.unpacked_bytes)?;
    let sheets = metadata::sheets(&mut zip)?;
    // Archive and markup are bounded before handing the input to calamine. A
    // malformed cell still must not turn a library panic into a lost document.
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        read_book(bytes, &mut zip, &sheets, text, cells)
    }))
    .map_err(|_| damaged())?
}

fn read_book(
    bytes: &[u8],
    zip: &mut archive::Archive<'_>,
    paths: &HashMap<String, String>,
    text: &mut TextBuilder,
    cells: &mut usize,
) -> Result<(), DocumentError> {
    let mut book = Xlsx::new(Cursor::new(bytes)).map_err(|error| match error {
        XlsxError::Password => DocumentError::Protected,
        _ => damaged(),
    })?;
    let epoch = book.has_1904_epoch();
    for tab in book.sheets_metadata().to_vec() {
        if text.is_full() {
            break;
        }
        let path = paths.get(&tab.name).ok_or_else(damaged)?;
        let meta = metadata::sheet(zip, path)?;
        if meta.pictures > 0 {
            text.gap(GapKind::Picture, Some(tab.name.clone()), meta.pictures);
        }
        let charts = meta.charts.max(u32::from(tab.typ == SheetType::ChartSheet));
        if charts > 0 {
            text.gap(GapKind::Chart, Some(tab.name.clone()), charts);
        }
        let sheet = if tab.typ == SheetType::WorkSheet {
            let mut reader = book
                .worksheet_cells_reader(&tab.name)
                .map_err(|_| damaged())?;
            let style_codes: Vec<_> = reader
                .styles()
                .iter()
                .map(|style| {
                    style
                        .number_format
                        .as_ref()
                        .and_then(|fmt| {
                            if fmt.format_code.eq_ignore_ascii_case("general") {
                                fmt.format_id.and_then(number::builtin)
                            } else {
                                Some(fmt.format_code.as_str())
                            }
                        })
                        .map(str::to_owned)
                })
                .collect();
            let mut style_xml = archive::xml(zip, path)?.ok_or_else(damaged)?;
            let mut style_buf = Vec::new();
            let mut merges = Merges::new(meta.merges);
            let mut decorations = meta.cells.into_iter().peekable();
            let mut anchors = HashMap::<usize, (Point, String)>::new();
            let mut sheet = Sheet::default();
            while let Some(cell) = reader
                .next_cell_with_formula_metadata()
                .map_err(|_| damaged())?
            {
                let style = next_style(&mut style_xml, &mut style_buf)?;
                validate(cell.pos)?;
                while let Some((pos, note)) = decorations.next_if(|(pos, _)| pos < &cell.pos) {
                    add_note(&mut sheet, &mut merges, pos, note, cells, text.remaining())?;
                }
                let decoration = decorations
                    .next_if(|(pos, _)| pos == &cell.pos)
                    .map(|(_, note)| note);
                if empty(&cell.value) && cell.formula.is_none() && decoration.is_none() {
                    continue;
                }
                let kept = !merges.covered(cell.pos) && sheet.offer(cell.pos, cells)?;
                let mut formula = String::new();
                match cell.formula {
                    Some(XlsxFormulaMetadata::Normal { formula: value }) if kept => formula = value,
                    Some(XlsxFormulaMetadata::Shared {
                        shared_index,
                        formula: value,
                        ..
                    }) => {
                        if kept {
                            formula.clone_from(&value);
                        }
                        anchors.insert(shared_index, (cell.pos, value));
                    }
                    Some(XlsxFormulaMetadata::SharedDerived { shared_index }) if kept => {
                        if let Some((origin, source)) = anchors.get(&shared_index) {
                            formula = calamine::expand_shared_formula(source, *origin, cell.pos)
                                .map_err(|_| damaged())?;
                        }
                    }
                    _ => {}
                }
                if !kept {
                    continue;
                }
                let value = number::display(
                    &cell.value,
                    style_codes.get(style).and_then(|code| code.as_deref()),
                    epoch,
                );
                let (address, display, comment) =
                    decoration.as_ref().map_or((None, None, None), |note| {
                        (
                            note.link.as_deref(),
                            note.display.as_deref(),
                            note.comment.as_deref(),
                        )
                    });
                sheet.value(
                    cell.pos,
                    if value.is_empty() {
                        display.unwrap_or("")
                    } else {
                        &value
                    },
                    &formula,
                    address,
                    comment,
                    text.remaining(),
                );
            }
            for (pos, note) in decorations {
                add_note(&mut sheet, &mut merges, pos, note, cells, text.remaining())?;
            }
            sheet
        } else {
            Sheet::default()
        };
        sheet.finish(&tab.name, tab.visible != SheetVisible::Visible, text);
    }
    Ok(())
}

fn add_note(
    sheet: &mut Sheet,
    merges: &mut Merges,
    pos: Point,
    note: metadata::CellNote,
    cells: &mut usize,
    limit: usize,
) -> Result<(), DocumentError> {
    if !merges.covered(pos) && sheet.offer(pos, cells)? {
        sheet.value(
            pos,
            note.display.as_deref().unwrap_or(""),
            "",
            note.link.as_deref(),
            note.comment.as_deref(),
            limit,
        );
    }
    Ok(())
}

fn next_style(xml: &mut archive::Xml<'_, '_>, buf: &mut Vec<u8>) -> Result<usize, DocumentError> {
    loop {
        match archive::next(xml, buf)? {
            Event::Start(tag) if tag.local_name().as_ref() == "c" => {
                return archive::attr(&tag, "s")?
                    .map_or(Ok(0), |index| index.parse().map_err(|_| damaged()));
            }
            Event::Eof => return Err(damaged()),
            _ => {}
        }
    }
}

fn validate((row, col): Point) -> Result<Point, DocumentError> {
    if row < 1_048_576 && col < 16_384 {
        Ok((row, col))
    } else {
        Err(damaged())
    }
}

fn empty(value: &DataRef<'_>) -> bool {
    match value {
        DataRef::Empty => true,
        DataRef::SharedString(value) => value.is_empty(),
        DataRef::String(value) | DataRef::DateTimeIso(value) | DataRef::DurationIso(value) => {
            value.is_empty()
        }
        _ => false,
    }
}

pub(super) struct Merges {
    next: std::iter::Peekable<std::vec::IntoIter<Dimensions>>,
    by_column: BTreeMap<u32, Dimensions>,
    by_end: BinaryHeap<Reverse<(u32, u32)>>,
}

impl Merges {
    pub(super) fn new(mut ranges: Vec<Dimensions>) -> Self {
        ranges.sort_unstable_by_key(|range| range.start);
        Self {
            next: ranges.into_iter().peekable(),
            by_column: BTreeMap::new(),
            by_end: BinaryHeap::new(),
        }
    }

    pub(super) fn covered(&mut self, pos: Point) -> bool {
        // Merges on a valid sheet don't overlap. Index only the ranges that
        // cross the current row, so neither large rectangles nor many merges
        // require an entry for each individual cell.
        while let Some(Reverse((end, col))) = self.by_end.peek().copied() {
            if end >= pos.0 {
                break;
            }
            self.by_end.pop();
            if self
                .by_column
                .get(&col)
                .is_some_and(|range| range.end.0 == end)
            {
                self.by_column.remove(&col);
            }
        }
        while let Some(range) = self.next.next_if(|range| range.start.0 <= pos.0) {
            if pos.0 <= range.end.0 {
                self.by_end.push(Reverse((range.end.0, range.start.1)));
                self.by_column.insert(range.start.1, range);
            }
        }
        self.by_column
            .range(..=pos.1)
            .next_back()
            .is_some_and(|(_, range)| pos != range.start && pos.1 <= range.end.1)
    }
}
