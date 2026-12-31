use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap};
use std::io::Cursor;

use calamine::{DataRef, Dimensions, Reader, Xlsx, XlsxError, XlsxFormulaMetadata};
use sheet_xml::events::Event;

use super::{
    archive, damaged, number, DocumentError, GapKind, Limits, Locator, PartKind, Point, Sheet,
    TextBuilder,
};

pub(crate) mod edit;
mod metadata;

pub(super) fn read(
    bytes: &[u8],
    limits: &Limits,
    text: &mut TextBuilder,
    cells: &mut usize,
) -> Result<(), DocumentError> {
    let (mut zip, mut unread) = archive::inspect(bytes, limits.unpacked_bytes)?;
    let info = metadata::sheets(&mut zip, &mut unread)?;
    if !unread.iter().any(|path| {
        path.eq_ignore_ascii_case(&info.styles) || path.eq_ignore_ascii_case(&info.strings)
    }) {
        match open_book(bytes) {
            Ok(book) => return render(book, &mut zip, &info, unread, text, cells),
            Err(DocumentError::Protected) => return Err(DocumentError::Protected),
            Err(_) => {}
        }
    }
    // Calamine loads styles and shared strings eagerly. If a side part fails,
    // give it the original compressed cells and only the usable metadata.
    let replacements = info.replacement(&unread);
    let bound = limits.file_bytes.saturating_add(8 << 20);
    for remove in [0, 1, 2, 3] {
        let mut skip = unread.clone();
        for (flag, name) in [(1, &info.styles), (2, &info.strings)] {
            if remove & flag != 0 && archive::entry_index(&zip, name).is_some() {
                skip.insert(name.clone());
            }
        }
        if remove != 0 && skip == unread {
            continue;
        }
        let view = archive::rewrite(&mut zip, &skip, &replacements, bound)?;
        if let Ok(book) = open_book(&view) {
            return render(book, &mut zip, &info, skip, text, cells);
        }
    }
    Err(damaged())
}

fn open_book(bytes: &[u8]) -> Result<Xlsx<Cursor<&[u8]>>, DocumentError> {
    std::panic::catch_unwind(|| Xlsx::new(Cursor::new(bytes)))
        .map_err(|_| damaged())?
        .map_err(|error| match error {
            XlsxError::Password => DocumentError::Protected,
            _ => damaged(),
        })
}

fn render(
    mut book: Xlsx<Cursor<&[u8]>>,
    zip: &mut archive::Archive<'_>,
    info: &metadata::Book,
    mut unread: BTreeSet<String>,
    text: &mut TextBuilder,
    cells: &mut usize,
) -> Result<(), DocumentError> {
    for tab in &info.tabs {
        if text.is_full() {
            break;
        }
        let Some(path) = tab.path.as_ref().filter(|path| !unread.contains(*path)) else {
            unread.insert(tab.path.clone().unwrap_or_else(|| tab.name.clone()));
            unread_tab(tab, text);
            continue;
        };
        let Ok(meta) = metadata::sheet(zip, path, &mut unread) else {
            unread.insert(path.clone());
            unread_tab(tab, text);
            continue;
        };
        if meta.pictures > 0 {
            text.gap(GapKind::Picture, Some(tab.name.clone()), meta.pictures);
        }
        let charts = meta.charts.max(u32::from(tab.chart));
        if charts > 0 {
            text.gap(GapKind::Chart, Some(tab.name.clone()), charts);
        }
        if tab.chart {
            Sheet::default().finish(&tab.name, tab.hidden, text);
            continue;
        }
        let allowed = *cells;
        // A malformed cell must not turn a library panic into losing both the
        // current sheet and the other tabs. Commit budget only on success.
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            sheet(
                &mut book,
                zip,
                tab,
                path,
                meta,
                info,
                &mut unread,
                text.remaining(),
                cells,
            )
        }));
        if let Ok(Ok(sheet)) = result {
            sheet.finish(&tab.name, tab.hidden, text);
        } else {
            *cells = allowed;
            unread.insert(path.clone());
            unread_tab(tab, text);
        }
    }
    for path in unread {
        text.gap(GapKind::UnreadPart, Some(path), 1);
    }
    Ok(())
}

fn unread_tab(tab: &metadata::Tab, text: &mut TextBuilder) {
    let detail = if tab.hidden {
        "unreadable, hidden"
    } else {
        "unreadable"
    };
    text.begin(
        PartKind::Sheet,
        &tab.name,
        Some(detail),
        1,
        Locator::Sheet {
            name: tab.name.clone(),
            first_row: 1,
            first_column: 1,
        },
    );
}

fn sheet(
    book: &mut Xlsx<Cursor<&[u8]>>,
    zip: &mut archive::Archive<'_>,
    tab: &metadata::Tab,
    path: &str,
    meta: metadata::Metadata,
    info: &metadata::Book,
    unread: &mut BTreeSet<String>,
    limit: usize,
    cells: &mut usize,
) -> Result<Sheet, DocumentError> {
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
    loop {
        let cell = match reader.next_cell_with_formula_metadata() {
            Ok(Some(cell)) => cell,
            Ok(None) => break,
            // These errors consume a row or cell start tag. Later cells still
            // have their own addresses, so they don't depend on the bad one.
            Err(
                XlsxError::Alphanumeric(_)
                | XlsxError::NumericColumn(_)
                | XlsxError::RangeWithoutColumnComponent
                | XlsxError::RangeWithoutRowComponent
                | XlsxError::ColumnNumberOverflow
                | XlsxError::RowNumberOverflow,
            ) => {
                unread.insert(path.into());
                continue;
            }
            Err(_) => {
                unread.insert(path.into());
                break;
            }
        };
        if validate(cell.pos).is_err() {
            unread.insert(path.into());
            continue;
        }
        let style = next_style(&mut style_xml, &mut style_buf, cell.pos)?;
        if style != 0 && style >= style_codes.len() {
            unread.insert(info.styles.clone());
        }
        while let Some((pos, note)) = decorations.next_if(|(pos, _)| pos < &cell.pos) {
            add_note(&mut sheet, &mut merges, pos, note, cells, limit)?;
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
            info.epoch,
        );
        let (address, display, comment) = decoration.as_ref().map_or((None, None, None), |note| {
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
            limit,
        );
    }
    for (pos, note) in decorations {
        add_note(&mut sheet, &mut merges, pos, note, cells, limit)?;
    }
    Ok(sheet)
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

fn next_style(
    xml: &mut archive::Xml<'_, '_>,
    buf: &mut Vec<u8>,
    pos: Point,
) -> Result<usize, DocumentError> {
    loop {
        match archive::next(xml, buf)? {
            Event::Start(tag) if tag.local_name().as_ref() == "c" => {
                if archive::attr(&tag, "r")?
                    .is_some_and(|reference| metadata::point(&reference).ok() != Some(pos))
                {
                    continue;
                }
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
