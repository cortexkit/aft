use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use calamine::Dimensions;
use sheet_xml::{events::Event, XmlVersion};

use super::{
    archive, budget, damaged, dense_cap, repeat, DocumentError, Limits, VisualCell, VisualSheet,
};

pub(super) fn read(
    zip: &mut archive::Archive<'_>,
    limits: &Limits,
    missing_manifest: bool,
) -> Result<HashMap<String, VisualSheet>, DocumentError> {
    let chart_targets = if missing_manifest {
        HashSet::new()
    } else {
        charts(zip)?
    };
    let mut xml = archive::xml(zip, "content.xml")?.ok_or_else(damaged)?;
    let mut buf = Vec::new();
    let mut out = HashMap::new();
    let mut sheet = None;
    let mut row = 0;
    let mut col = 0;
    let mut rows = 0;
    let mut entries = 0u64;
    let mut payload = 0u64;
    loop {
        match archive::next(&mut xml, &mut buf)? {
            Event::Start(tag) => match tag.name().as_ref() {
                "table:table" => {
                    let name = archive::attr(&tag, "table:name")?.ok_or_else(damaged)?;
                    sheet = Some((name, VisualSheet::default()));
                    row = 0;
                }
                "table:table-row" if sheet.is_some() => {
                    rows = repeat(&tag, "table:number-rows-repeated")?.min(1_048_576 - row);
                    col = 0;
                }
                "table:table-cell" | "table:covered-table-cell" if sheet.is_some() => {
                    let (_, visual) = sheet.as_mut().ok_or_else(damaged)?;
                    let covered = tag.name().as_ref() == "table:covered-table-cell";
                    let cols = repeat(&tag, "table:number-columns-repeated")?.min(16_384 - col);
                    let row_span = repeat(&tag, "table:number-rows-spanned")?.min(1_048_576 - row);
                    let col_span = repeat(&tag, "table:number-columns-spanned")?.min(16_384 - col);
                    if !covered && rows != 0 && cols != 0 && (row_span > 1 || col_span > 1) {
                        visual.merges.push(Dimensions::new(
                            (row as u32, col as u32),
                            (
                                (row + row_span.max(1) - 1) as u32,
                                (col + col_span.max(1) - 1) as u32,
                            ),
                        ));
                    }
                    let note = cell(
                        &mut xml,
                        &mut buf,
                        visual,
                        &chart_targets,
                        limits.unpacked_bytes,
                    )?;
                    if !covered
                        && (note.display.is_some() || note.link.is_some() || note.comment.is_some())
                    {
                        payload = payload.saturating_add(
                            [&note.display, &note.link, &note.comment]
                                .into_iter()
                                .flatten()
                                .map(|s| s.len() as u64)
                                .sum(),
                        );
                        entries += rows * cols;
                        if entries > dense_cap(limits.unpacked_bytes) as u64
                            || payload > limits.unpacked_bytes
                        {
                            return Err(budget(limits.unpacked_bytes));
                        }
                        let note = Arc::new(note);
                        for r in row..row + rows {
                            for c in col..col + cols {
                                visual.notes.insert((r as u32, c as u32), Arc::clone(&note));
                            }
                        }
                    }
                    col += cols;
                }
                _ => {
                    if let Some((_, visual)) = &mut sheet {
                        drawing(&tag, visual, &chart_targets)?;
                    }
                }
            },
            Event::End(tag) => match tag.name().as_ref() {
                "table:table-row" if sheet.is_some() => row += rows,
                "table:table" => {
                    if let Some((name, visual)) = sheet.take() {
                        out.insert(name, visual);
                    }
                }
                _ => {}
            },
            Event::Eof => return Ok(out),
            _ => {}
        }
    }
}

fn cell(
    xml: &mut archive::Xml<'_, '_>,
    buf: &mut Vec<u8>,
    visual: &mut VisualSheet,
    chart_targets: &HashSet<String>,
    limit: u64,
) -> Result<VisualCell, DocumentError> {
    let mut depth = 1u32;
    let mut paragraph = None;
    let mut annotation = false;
    let mut display = String::new();
    let mut comment = String::new();
    let mut link = None;
    let mut paragraphs = 0;
    while depth != 0 {
        match archive::next(xml, buf)? {
            Event::Start(tag) => {
                depth += 1;
                drawing(&tag, visual, chart_targets)?;
                match tag.name().as_ref() {
                    "office:annotation" => annotation = true,
                    "text:p" if paragraph.is_none() => {
                        paragraph = Some(depth);
                        let target = if annotation {
                            &mut comment
                        } else {
                            &mut display
                        };
                        if annotation {
                            if !target.is_empty() {
                                target.push(' ');
                            }
                        } else {
                            if paragraphs != 0 {
                                target.push('\n');
                            }
                            paragraphs += 1;
                        }
                    }
                    "text:a" if !annotation && link.is_none() => {
                        link = archive::attr(&tag, "xlink:href")?
                    }
                    "text:s" if paragraph.is_some() => {
                        let spaces = repeat(&tag, "text:c")?;
                        let target = if annotation {
                            &mut comment
                        } else {
                            &mut display
                        };
                        if (target.len() as u64).saturating_add(spaces) > limit {
                            return Err(budget(limit));
                        }
                        target.extend(std::iter::repeat_n(' ', spaces as usize));
                    }
                    "text:tab" | "text:line-break" if paragraph.is_some() => {
                        (if annotation {
                            &mut comment
                        } else {
                            &mut display
                        })
                        .push(
                            if tag.name().as_ref() == b"text:line-break" {
                                '\n'
                            } else {
                                ' '
                            },
                        );
                    }
                    _ => {}
                }
            }
            Event::End(tag) => {
                if paragraph == Some(depth) {
                    paragraph = None;
                }
                if tag.name().as_ref() == "office:annotation" {
                    annotation = false;
                }
                depth -= 1;
            }
            Event::Text(text) if paragraph.is_some() => {
                let target = if annotation {
                    &mut comment
                } else {
                    &mut display
                };
                let text = text.xml_content(XmlVersion::Implicit1_0);
                if (target.len() as u64).saturating_add(text.len() as u64) > limit {
                    return Err(budget(limit));
                }
                target.push_str(&text);
            }
            Event::GeneralRef(entity) if paragraph.is_some() => {
                let target = if annotation {
                    &mut comment
                } else {
                    &mut display
                };
                if let Some(ch) = entity.resolve_char_ref().map_err(|_| damaged())? {
                    target.push(ch);
                } else {
                    target.push_str(
                        sheet_xml::escape::resolve_predefined_entity(entity.as_ref())
                            .ok_or_else(damaged)?,
                    );
                }
            }
            Event::Eof => return Err(damaged()),
            _ => {}
        }
    }
    Ok(VisualCell {
        display: (!display.is_empty()).then_some(display),
        link,
        comment: (!comment.is_empty()).then_some(comment),
        ..Default::default()
    })
}

fn drawing(
    tag: &sheet_xml::events::BytesStart<'_>,
    visual: &mut VisualSheet,
    targets: &HashSet<String>,
) -> Result<(), DocumentError> {
    match tag.name().as_ref() {
        "draw:image" => visual.pictures += 1,
        "draw:object" => {
            if archive::attr(tag, "xlink:href")?.is_some_and(|href| {
                targets.contains(href.trim_start_matches("./").trim_end_matches('/'))
            }) {
                visual.charts += 1;
            }
        }
        _ => {}
    }
    Ok(())
}

fn charts(zip: &mut archive::Archive<'_>) -> Result<HashSet<String>, DocumentError> {
    let Some(mut xml) = archive::xml(zip, "META-INF/manifest.xml")? else {
        return Ok(HashSet::new());
    };
    let mut buf = Vec::new();
    let mut out = HashSet::new();
    loop {
        match archive::next(&mut xml, &mut buf)? {
            Event::Start(tag) if tag.name().as_ref() == "manifest:file-entry" => {
                if archive::attr(&tag, "manifest:media-type")?.as_deref()
                    == Some("application/vnd.oasis.opendocument.chart")
                {
                    let path = archive::attr(&tag, "manifest:full-path")?.ok_or_else(damaged)?;
                    out.insert(path.trim_end_matches('/').into());
                }
            }
            Event::Eof => return Ok(out),
            _ => {}
        }
    }
}
