use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt::Write;

use calamine::Dimensions;
use sheet_xml::events::Event;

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

pub(super) struct Book {
    pub workbook: String,
    pub styles: String,
    pub strings: String,
    pub epoch: bool,
    pub tabs: Vec<Tab>,
}

pub(super) struct Tab {
    pub name: String,
    pub path: Option<String>,
    pub hidden: bool,
    pub chart: bool,
}

struct Relation {
    kind: String,
    target: String,
    external: bool,
}

pub(super) fn sheets(
    zip: &mut archive::Archive<'_>,
    unread: &mut BTreeSet<String>,
) -> Result<Book, DocumentError> {
    let root = side_relationships(zip, "", unread);
    let workbook = root
        .values()
        .find(|r| r.kind == "officeDocument" && !r.external)
        .map_or_else(
            || Ok("xl/workbook.xml".into()),
            |r| archive::package_path("", &r.target),
        )?;
    if unread.contains(&workbook) {
        return Err(damaged());
    }
    let rels = side_relationships(zip, &workbook, unread);
    let mut xml = archive::xml(zip, &workbook)?.ok_or_else(damaged)?;
    let mut buf = Vec::new();
    let mut tabs = Vec::new();
    let mut names = HashSet::new();
    let mut tab_paths = HashSet::new();
    let mut epoch = false;
    let mut root_seen = false;
    loop {
        match archive::next(&mut xml, &mut buf)? {
            Event::Start(tag) if tag.local_name().as_ref() == "workbook" => root_seen = true,
            Event::Start(tag) if tag.local_name().as_ref() == "workbookPr" => {
                if let Some(flag) = archive::attr(&tag, "date1904")? {
                    epoch = matches!(flag.as_str(), "true" | "1");
                }
            }
            Event::Start(tag) if tag.local_name().as_ref() == "sheet" => {
                let name = archive::attr(&tag, "name")?.ok_or_else(damaged)?;
                if !names.insert(name.clone()) {
                    return Err(damaged());
                }
                let relation = relation_id(&tag)?
                    .and_then(|id| rels.get(&id))
                    .filter(|r| !r.external);
                let path = relation
                    .and_then(|relation| archive::package_path(&workbook, &relation.target).ok())
                    .filter(|path| path != &workbook && tab_paths.insert(path.clone()));
                let hidden = matches!(
                    archive::attr(&tag, "state")?.as_deref(),
                    Some("hidden" | "veryHidden")
                );
                let chart = relation.is_some_and(|relation| relation.kind == "chartsheet");
                tabs.push(Tab {
                    name,
                    path,
                    hidden,
                    chart,
                });
            }
            Event::Eof if root_seen => break,
            Event::Eof => return Err(damaged()),
            _ => {}
        }
    }
    Ok(Book {
        styles: archive::package_path(&workbook, "styles.xml")?,
        strings: archive::package_path(&workbook, "sharedStrings.xml")?,
        workbook,
        epoch,
        tabs,
    })
}

impl Book {
    pub(super) fn replacement(&self, unread: &BTreeSet<String>) -> Vec<(String, String)> {
        use sheet_xml::escape::escape;
        const OFFICE: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
        let package = format!(
            r#"<Relationships><Relationship Id="book" Type="{OFFICE}/officeDocument" Target="/{}"/></Relationships>"#,
            escape(&self.workbook)
        );
        let mut workbook = format!(
            r#"<workbook xmlns:r="{OFFICE}"><workbookPr date1904="{}"/><sheets>"#,
            u8::from(self.epoch)
        );
        let mut relations = String::from("<Relationships>");
        for (i, tab) in self.tabs.iter().enumerate() {
            let Some(path) = tab.path.as_ref().filter(|path| !unread.contains(*path)) else {
                continue;
            };
            let kind = if tab.chart { "chartsheet" } else { "worksheet" };
            let _ = write!(
                workbook,
                r#"<sheet name="{}" r:id="tab{i}"/>"#,
                escape(&tab.name)
            );
            let _ = write!(
                relations,
                r#"<Relationship Id="tab{i}" Type="{OFFICE}/{kind}" Target="/{}"/>"#,
                escape(path)
            );
        }
        workbook.push_str("</sheets></workbook>");
        relations.push_str("</Relationships>");
        vec![
            ("_rels/.rels".into(), package),
            (self.workbook.clone(), workbook),
            (relationship_path(&self.workbook), relations),
        ]
    }
}

pub(super) fn sheet(
    zip: &mut archive::Archive<'_>,
    path: &str,
    unread: &mut BTreeSet<String>,
) -> Result<Metadata, DocumentError> {
    let rels = side_relationships(zip, path, unread);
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
                        let Some(position) = archive::attr(&tag, "ref")?.and_then(|range| {
                            point(range.split(':').next().unwrap_or(&range)).ok()
                        }) else {
                            unread.insert(path.into());
                            continue;
                        };
                        let id = relation_id(&tag)?;
                        let target = id
                            .as_ref()
                            .and_then(|id| rels.get(id))
                            .map(|r| r.target.as_str());
                        if id.is_some() && target.is_none() {
                            unread.insert(relationship_path(path));
                        }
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
                    "drawing" if relation_id(&tag)?.is_some_and(|id| !rels.contains_key(&id)) => {
                        unread.insert(relationship_path(path));
                    }
                    _ => {}
                },
                Event::Eof => break,
                _ => {}
            }
        }
    }
    for relation in rels.values().filter(|r| !r.external) {
        let part = match relation.kind.as_str() {
            "comments" | "threadedComment" | "drawing" => {
                match archive::package_path(path, &relation.target) {
                    Ok(target) if target != path => target,
                    _ => {
                        unread.insert(relationship_path(path));
                        continue;
                    }
                }
            }
            _ => continue,
        };
        if unread.contains(&part) {
            continue;
        }
        match relation.kind.as_str() {
            "comments" | "threadedComment" => {
                let mut notes = BTreeMap::new();
                if comments(zip, &part, &mut notes).is_err() {
                    unread.insert(part);
                    continue;
                }
                for (pos, note) in notes {
                    if let Some(comment) = note.comment {
                        append_comment(&mut meta.cells, pos, comment);
                    }
                }
            }
            "drawing" => match drawing(zip, &part, &mut buf) {
                Ok((pictures, charts)) => {
                    meta.pictures += pictures;
                    meta.charts += charts;
                }
                Err(_) => {
                    unread.insert(part);
                }
            },
            _ => {}
        }
    }
    Ok(meta)
}

fn drawing(
    zip: &mut archive::Archive<'_>,
    path: &str,
    buf: &mut Vec<u8>,
) -> Result<(u32, u32), DocumentError> {
    let mut xml = archive::xml(zip, path)?.ok_or_else(damaged)?;
    let (mut pictures, mut charts) = (0, 0);
    loop {
        match archive::next(&mut xml, buf)? {
            Event::Start(tag) if tag.local_name().as_ref() == "pic" => pictures += 1,
            Event::Start(tag) if tag.local_name().as_ref() == "chart" => charts += 1,
            Event::Eof => return Ok((pictures, charts)),
            _ => {}
        }
    }
}

fn append_comment(cells: &mut BTreeMap<Point, CellNote>, pos: Point, comment: String) {
    let entry = cells.entry(pos).or_default();
    if let Some(existing) = &mut entry.comment {
        existing.push_str("; ");
        existing.push_str(&comment);
    } else {
        entry.comment = Some(comment);
    }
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
                    append_comment(cells, pos, std::mem::take(&mut value));
                }
            }
            Event::Text(text) if in_text => value.push_str(text.as_ref()),
            Event::GeneralRef(entity) if in_text => {
                if let Some(ch) = entity.resolve_char_ref().map_err(|_| damaged())? {
                    value.push(ch);
                } else {
                    let name = entity.as_ref();
                    value.push_str(
                        sheet_xml::escape::resolve_predefined_entity(name).ok_or_else(damaged)?,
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
    let path = relationship_path(owner);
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

pub(super) fn relationship_path(owner: &str) -> String {
    if owner.is_empty() {
        "_rels/.rels".into()
    } else if let Some((folder, file)) = owner.rsplit_once('/') {
        format!("{folder}/_rels/{file}.rels")
    } else {
        format!("_rels/{owner}.rels")
    }
}

fn side_relationships(
    zip: &mut archive::Archive<'_>,
    owner: &str,
    unread: &mut BTreeSet<String>,
) -> BTreeMap<String, Relation> {
    let path = relationship_path(owner);
    if unread.contains(&path) {
        return BTreeMap::new();
    }
    relationships(zip, owner).unwrap_or_else(|_| {
        unread.insert(path);
        BTreeMap::new()
    })
}

fn relation_id(tag: &sheet_xml::events::BytesStart<'_>) -> Result<Option<String>, DocumentError> {
    for attr in tag.attributes() {
        let attr = attr.map_err(|_| damaged())?;
        if attr.key.as_ref().contains(':') && attr.key.local_name().as_ref() == "id" {
            return archive::attr(tag, attr.key.as_ref());
        }
    }
    Ok(None)
}

pub(super) fn point(reference: &str) -> Result<Point, DocumentError> {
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
