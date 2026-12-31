use std::io::{Cursor, Read, Write};

use ::zip::{write::SimpleFileOptions, CompressionMethod, ZipArchive, ZipWriter};

use super::*;

mod entry;
mod interop;
mod preservation;
mod rules;

pub(super) const NS: &str = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
pub(super) const RELS: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
const PACKAGE_RELS: &str = "http://schemas.openxmlformats.org/package/2006/relationships";
const CONTENT_TYPES: &str = "http://schemas.openxmlformats.org/package/2006/content-types";
pub(super) const SHEET: &str = "xl/worksheets/sheet1.xml";
pub(super) const STYLES: &str = "xl/styles.xml";

pub(super) fn workbook(
    tabs: &[(&str, &str)],
    workbook_xml: &str,
    extra: &[(&str, &str, &str)],
) -> Vec<u8> {
    let mut sheets = String::new();
    let mut rels = String::new();
    let mut types = String::new();
    let mut parts = BTreeMap::new();
    for (index, (name, body)) in tabs.iter().enumerate() {
        let num = index + 1;
        let name = crate::edit::xml::escape(name).unwrap();
        sheets.push_str(&format!(
            r#"<sheet name="{name}" sheetId="{num}" r:id="tab{num}"/>"#
        ));
        rels.push_str(&relationship(
            &format!("tab{num}"),
            "worksheet",
            &format!("worksheets/sheet{num}.xml"),
        ));
        let path = format!("xl/worksheets/sheet{num}.xml");
        types.push_str(&override_type(
            &path,
            "application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml",
        ));
        parts.insert(
            path,
            format!(r#"<worksheet xmlns="{NS}" xmlns:r="{RELS}">{body}</worksheet>"#),
        );
    }
    let macro_enabled = extra
        .iter()
        .any(|(path, _, _)| path.ends_with("vbaProject.bin"));
    types.push_str(&override_type(
        "xl/workbook.xml",
        if macro_enabled {
            "application/vnd.ms-excel.sheet.macroEnabled.main+xml"
        } else {
            "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"
        },
    ));
    for &(path, kind, value) in extra {
        if !kind.is_empty() {
            let mime = if kind == "vbaProject" {
                "application/vnd.ms-office.vbaProject".into()
            } else {
                format!("application/vnd.openxmlformats-officedocument.spreadsheetml.{kind}+xml")
            };
            types.push_str(&override_type(path, &mime));
            rels.push_str(&relationship(
                kind,
                kind,
                path.strip_prefix("xl/").unwrap_or(path),
            ));
        }
        parts.insert(path.into(), value.into());
    }
    let before = workbook_xml.split_once("<!--SHEETS-->");
    let (pre, post) = before.unwrap_or(("", workbook_xml));
    parts.insert("xl/workbook.xml".into(), format!(r#"<workbook xmlns="{NS}" xmlns:r="{RELS}">{pre}<sheets>{sheets}</sheets>{post}</workbook>"#));
    parts.insert(
        "xl/_rels/workbook.xml.rels".into(),
        relationship_part(&rels),
    );
    parts.insert(
        "_rels/.rels".into(),
        relationship_part(&relationship("office", "officeDocument", "xl/workbook.xml")),
    );
    parts.insert("[Content_Types].xml".into(), format!(r#"<Types xmlns="{CONTENT_TYPES}"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/>{types}</Types>"#));
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    for (path, body) in parts {
        zip.start_file(
            path,
            SimpleFileOptions::default().compression_method(CompressionMethod::Deflated),
        )
        .unwrap();
        zip.write_all(body.as_bytes()).unwrap();
    }
    zip.finish().unwrap().into_inner()
}

fn override_type(path: &str, kind: &str) -> String {
    format!(r#"<Override PartName="/{path}" ContentType="{kind}"/>"#)
}

pub(super) fn relationship_part(body: &str) -> String {
    format!(r#"<Relationships xmlns="{PACKAGE_RELS}">{body}</Relationships>"#)
}

pub(super) fn relationship(id: &str, kind: &str, target: &str) -> String {
    format!(r#"<Relationship Id="{id}" Type="{RELS}/{kind}" Target="{target}"/>"#)
}

pub(super) fn part(bytes: &[u8], path: &str) -> String {
    let mut zip = ZipArchive::new(Cursor::new(bytes)).unwrap();
    let mut result = String::new();
    zip.by_name(path)
        .unwrap()
        .read_to_string(&mut result)
        .unwrap();
    result
}

pub(super) fn edit(bytes: &[u8], change: impl FnOnce(&str) -> String) -> Result<EditedDocument> {
    let limits = Limits::default();
    let read = crate::read(Format::Excel, bytes, &limits).unwrap();
    let new = change(&read.text);
    assert_ne!(
        new, read.text,
        "fixture did not target a cell: {}",
        read.text
    );
    crate::edit::run(
        Format::Excel,
        bytes.to_vec(),
        EditRequest {
            old: &read.text,
            new: &new,
        },
        &limits,
    )
}

#[test]
fn excel_edit_types_and_escapes_cells_by_column() {
    let bytes = workbook(
        &[(
            "Budget",
            r#"<sheetData><row r="1"><c r="A1"><v>1</v></c><c r="B1"><v>2</v></c><c r="C1"><v>3</v></c><c r="D1"><v>4</v></c></row></sheetData>"#,
        )],
        "",
        &[],
    );
    let edited = edit(&bytes, |text| {
        text.replace(
            "| 1 | 1 | 2 | 3 | 4 |",
            r"| 1 | 19% | TRUE | literal\|pipe\\backslash | =A1*2 |",
        )
    })
    .unwrap();
    let xml = part(&edited.bytes, SHEET);
    for needle in [
        "<v>0.19</v>",
        "<v>1</v>",
        r"literal|pipe\backslash",
        "<f>A1*2</f>",
    ] {
        assert!(xml.contains(needle), "{needle}: {xml}");
    }
    assert_eq!(edited.notes.len(), 5);
    assert!(edited
        .text
        .text
        .contains(r"| 1 | 0.19 | TRUE | literal\|pipe\\backslash | =A1*2 |"));
}
