use std::collections::{BTreeMap, HashMap, HashSet};

use calamine::Dimensions;
use quick_xml::events::Event;

use super::{archive, damaged, validate, DocumentError, Point};

#[derive(Default)]
pub(super) struct Metadata {
    pub cells: BTreeMap<Point, CellNote>,
    pub merges: Vec<Dimensions>,
    pub pictures: u32,
    pub charts: u32,
}

#[derive(Default)]
pub(super) struct CellNote {
    pub link: Option<String>,
    pub display: Option<String>,
    pub comment: Option<String>,
}

struct Relation {
    kind: String,
    target: String,
    external: bool,
}

pub(super) fn sheets(
    zip: &mut archive::Archive<'_>,
) -> Result<HashMap<String, String>, DocumentError> {
    let root = relationships(zip, "")?;
    let workbook = root
        .values()
        .find(|r| r.kind == "officeDocument" && !r.external)
        .map_or_else(
            || Ok("xl/workbook.xml".into()),
            |r| archive::package_path("", &r.target),
        )?;
    let rels = relationships(zip, &workbook)?;
    let mut xml = archive::xml(zip, &workbook)?.ok_or_else(damaged)?;
    let mut buf = Vec::new();
    let mut out = HashMap::new();
    let mut tab_paths = HashSet::new();
    loop {
        match archive::next(&mut xml, &mut buf)? {
            Event::Start(tag) if tag.local_name().as_ref() == "sheet" => {
                let name = archive::attr(&tag, "name")?.ok_or_else(damaged)?;
                let id = relation_id(&tag)?.ok_or_else(damaged)?;
                let relation = rels.get(&id).filter(|r| !r.external).ok_or_else(damaged)?;
                let path = archive::package_path(&workbook, &relation.target)?;
                if path == workbook || !tab_paths.insert(path.clone()) {
                    return Err(damaged());
                }
                if out.insert(name, path).is_some() {
                    return Err(damaged());
                }
            }
            Event::Eof => return Ok(out),
            _ => {}
        }
    }
}

pub(super) fn sheet(zip: &mut archive::Archive<'_>, path: &str) -> Result<Metadata, DocumentError> {
    let rels = relationships(zip, path)?;
    let mut meta = Metadata::default();
    let mut buf = Vec::new();
    {
        let mut xml = archive::xml(zip, path)?.ok_or_else(damaged)?;
        loop {
            match archive::next(&mut xml, &mut buf)? {
                Event::Start(tag) => match tag.local_name().as_ref() {
                    "mergeCell" => {
                        let coords = archive::attr(&tag, "ref")?.ok_or_else(damaged)?;
                        let (start, end) = coords.split_once(':').ok_or_else(damaged)?;
                        let (start, end) = (point(start)?, point(end)?);
                        if start.0 > end.0 || start.1 > end.1 {
                            return Err(damaged());
                        }
                        meta.merges.push(Dimensions::new(start, end));
                    }
                    "hyperlink" => {
                        let reference = archive::attr(&tag, "ref")?.ok_or_else(damaged)?;
                        let position = point(reference.split(':').next().ok_or_else(damaged)?)?;
                        let target = relation_id(&tag)?
                            .and_then(|id| rels.get(&id))
                            .map(|r| r.target.as_str());
                        let location = archive::attr(&tag, "location")?;
                        let link = match (target, location) {
                            (Some(target), Some(location)) => Some(format!("{target}#{location}")),
                            (Some(target), None) => Some(target.into()),
                            (None, location) => location,
                        };
                        let cell = meta.cells.entry(position).or_default();
                        cell.link = link;
                        cell.display = archive::attr(&tag, "display")?;
                    }
                    _ => {}
                },
                Event::Eof => break,
                _ => {}
            }
        }
    }
    for relation in rels.values().filter(|r| !r.external) {
        match relation.kind.as_str() {
            "comments" | "threadedComment" => {
                let target = archive::package_path(path, &relation.target)?;
                if target == path {
                    return Err(damaged());
                }
                comments(zip, &target, &mut meta.cells)?;
            }
            "drawing" => {
                let target = archive::package_path(path, &relation.target)?;
                if target == path {
                    return Err(damaged());
                }
                let mut xml = archive::xml(zip, &target)?.ok_or_else(damaged)?;
                loop {
                    match archive::next(&mut xml, &mut buf)? {
                        Event::Start(tag) if tag.local_name().as_ref() == "pic" => {
                            meta.pictures += 1
                        }
                        Event::Start(tag) if tag.local_name().as_ref() == "chart" => {
                            meta.charts += 1
                        }
                        Event::Eof => break,
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    Ok(meta)
}

fn comments(
    zip: &mut archive::Archive<'_>,
    path: &str,
    cells: &mut BTreeMap<Point, CellNote>,
) -> Result<(), DocumentError> {
    let mut xml = archive::xml(zip, path)?.ok_or_else(damaged)?;
    let mut buf = Vec::new();
    let mut current = None;
    let mut value = String::new();
    let mut in_text = false;
    loop {
        match archive::next(&mut xml, &mut buf)? {
            Event::Start(tag)
                if matches!(
                    tag.local_name().as_ref(),
                    "comment" | "ThreadedComment" | "threadedComment"
                ) =>
            {
                let reference = archive::attr(&tag, "ref")?.ok_or_else(damaged)?;
                current = Some(point(&reference)?);
            }
            Event::Start(tag) if matches!(tag.local_name().as_ref(), "t" | "text") => {
                in_text = current.is_some()
            }
            Event::End(tag) if tag.local_name().as_ref() == "t" => in_text = false,
            Event::End(tag)
                if matches!(
                    tag.local_name().as_ref(),
                    "comment" | "ThreadedComment" | "threadedComment"
                ) =>
            {
                in_text = false;
                if let Some(pos) = current.take() {
                    let cell = cells.entry(pos).or_default();
                    if let Some(existing) = &mut cell.comment {
                        existing.push_str("; ");
                        existing.push_str(&value);
                        value.clear();
                    } else {
                        cell.comment = Some(std::mem::take(&mut value));
                    }
                }
            }
            Event::Text(text) if in_text => value.push_str(text.as_ref()),
            Event::GeneralRef(entity) if in_text => {
                if let Some(ch) = entity.resolve_char_ref().map_err(|_| damaged())? {
                    value.push(ch);
                } else {
                    let name = entity.as_ref();
                    value.push_str(
                        quick_xml::escape::resolve_predefined_entity(name).ok_or_else(damaged)?,
                    );
                }
            }
            Event::Eof => return Ok(()),
            _ => {}
        }
    }
}

fn relationships(
    zip: &mut archive::Archive<'_>,
    owner: &str,
) -> Result<BTreeMap<String, Relation>, DocumentError> {
    let path = if owner.is_empty() {
        "_rels/.rels".into()
    } else if let Some((folder, file)) = owner.rsplit_once('/') {
        format!("{folder}/_rels/{file}.rels")
    } else {
        format!("_rels/{owner}.rels")
    };
    let mut out = BTreeMap::new();
    let Some(mut xml) = archive::xml(zip, &path)? else {
        return Ok(out);
    };
    let mut buf = Vec::new();
    loop {
        match archive::next(&mut xml, &mut buf)? {
            Event::Start(tag) if tag.local_name().as_ref() == "Relationship" => {
                let id = archive::attr(&tag, "Id")?.ok_or_else(damaged)?;
                let kind = archive::attr(&tag, "Type")?.ok_or_else(damaged)?;
                let target = archive::attr(&tag, "Target")?.ok_or_else(damaged)?;
                let external = archive::attr(&tag, "TargetMode")?.as_deref() == Some("External");
                out.insert(
                    id,
                    Relation {
                        kind: kind.rsplit('/').next().unwrap_or(&kind).into(),
                        target,
                        external,
                    },
                );
            }
            Event::Eof => return Ok(out),
            _ => {}
        }
    }
}

fn relation_id(tag: &quick_xml::events::BytesStart<'_>) -> Result<Option<String>, DocumentError> {
    for attr in tag.attributes() {
        let attr = attr.map_err(|_| damaged())?;
        if attr.key.as_ref().contains(':') && attr.key.local_name().as_ref() == "id" {
            return archive::attr(tag, attr.key.as_ref());
        }
    }
    Ok(None)
}

fn point(reference: &str) -> Result<Point, DocumentError> {
    let reference = reference.trim_start_matches('$');
    let split = reference
        .bytes()
        .position(|byte| !byte.is_ascii_alphabetic())
        .ok_or_else(damaged)?;
    let (col, row) = reference.split_at(split);
    let row: u32 = row.trim_start_matches('$').parse().map_err(|_| damaged())?;
    let col = col
        .bytes()
        .try_fold(0u32, |index, ch| {
            index
                .checked_mul(26)?
                .checked_add(u32::from(ch.to_ascii_uppercase() - b'A' + 1))
        })
        .ok_or_else(damaged)?;
    validate((
        row.checked_sub(1).ok_or_else(damaged)?,
        col.checked_sub(1).ok_or_else(damaged)?,
    ))
}
