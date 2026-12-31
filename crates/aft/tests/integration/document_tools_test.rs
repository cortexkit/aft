use std::io::{Cursor, Write};

use serde_json::json;
use zip::{write::SimpleFileOptions, ZipWriter};

use super::helpers::AftProcess;

const R: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
const RELS: &str = "http://schemas.openxmlformats.org/package/2006/relationships";
const W: &str = "http://schemas.openxmlformats.org/wordprocessingml/2006/main";
const P: &str = "http://schemas.openxmlformats.org/presentationml/2006/main";
const A: &str = "http://schemas.openxmlformats.org/drawingml/2006/main";

fn zip(entries: &[(&str, &str)]) -> Vec<u8> {
    let mut output = ZipWriter::new(Cursor::new(Vec::new()));
    for (name, data) in entries {
        output
            .start_file(
                *name,
                SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored),
            )
            .unwrap();
        output.write_all(data.as_bytes()).unwrap();
    }
    output.finish().unwrap().into_inner()
}

fn office(kind: &str, main: &str, entries: &[(&str, &str)]) -> Vec<u8> {
    let root = format!(
        r#"<Relationships xmlns="{RELS}"><Relationship Id="main" Type="{R}/officeDocument" Target="content/main.xml"/></Relationships>"#
    );
    let types = format!(
        r#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Override PartName="/content/main.xml" ContentType="application/vnd.openxmlformats-officedocument.{kind}.main+xml"/></Types>"#
    );
    let mut all = vec![
        ("_rels/.rels", root.as_str()),
        ("[Content_Types].xml", types.as_str()),
        ("content/main.xml", main),
    ];
    all.extend_from_slice(entries);
    zip(&all)
}

fn word() -> Vec<u8> {
    office(
        "wordprocessingml.document",
        &format!(
            r#"<w:document xmlns:w="{W}"><w:body>
        <w:p><w:pPr><w:outlineLvl w:val="0"/></w:pPr><w:r><w:t>Field notes</w:t></w:r></w:p>
        <w:p><w:r><w:t>A violet compass.</w:t></w:r></w:p>
        </w:body></w:document>"#
        ),
        &[],
    )
}

fn slides() -> Vec<u8> {
    let main = format!(
        r#"<p:presentation xmlns:p="{P}" xmlns:r="{R}"><p:sldIdLst><p:sldId id="30" r:id="slide"/></p:sldIdLst></p:presentation>"#
    );
    let rels = format!(
        r#"<Relationships xmlns="{RELS}"><Relationship Id="slide" Type="{R}/slide" Target="first.xml"/></Relationships>"#
    );
    let slide = format!(
        r#"<p:sld xmlns:p="{P}" xmlns:a="{A}"><p:cSld><p:spTree>
        <p:sp><p:nvSpPr><p:nvPr><p:ph type="title"/></p:nvPr></p:nvSpPr><p:txBody><a:p><a:r><a:t>Milestones</a:t></a:r></a:p></p:txBody></p:sp>
        <p:sp><p:txBody><a:p><a:r><a:t>A silver astrolabe.</a:t></a:r></a:p></p:txBody></p:sp>
        </p:spTree></p:cSld></p:sld>"#
    );
    office(
        "presentationml.presentation",
        &main,
        &[
            ("content/_rels/main.xml.rels", &rels),
            ("content/first.xml", &slide),
        ],
    )
}

fn epub() -> Vec<u8> {
    zip(&[
        ("mimetype", "application/epub+zip"),
        (
            "META-INF/container.xml",
            r#"<container xmlns="urn:oasis:names:tc:opendocument:xmlns:container"><rootfiles><rootfile full-path="book.opf" media-type="application/oebps-package+xml"/></rootfiles></container>"#,
        ),
        (
            "book.opf",
            r#"<package xmlns="http://www.idpf.org/2007/opf" version="3.0"><metadata xmlns:dc="http://purl.org/dc/elements/1.1/"><dc:title>Star atlas</dc:title></metadata><manifest><item id="one" href="first.xhtml" media-type="application/xhtml+xml"/></manifest><spine><itemref idref="one"/></spine></package>"#,
        ),
        (
            "first.xhtml",
            r#"<html xmlns="http://www.w3.org/1999/xhtml"><head><title>Twilight</title></head><body><h1>Twilight</h1><p>A copper sundial.</p></body></html>"#,
        ),
    ])
}

#[test]
fn document_tools_extract_real_word_powerpoint_and_epub_files() {
    let dir = tempfile::tempdir().unwrap();
    let mut aft = AftProcess::spawn();
    let mut send = |value: serde_json::Value| aft.send(&value.to_string());
    for (filename, bytes, format, selector, body) in [
        (
            "notes.docx",
            word(),
            "word",
            "Field notes",
            "A violet compass.",
        ),
        (
            "slides.pptx",
            slides(),
            "power_point",
            "slide 1",
            "A silver astrolabe.",
        ),
        (
            "atlas.epub",
            epub(),
            "epub",
            "Twilight",
            "A copper sundial.",
        ),
    ] {
        let file = dir.path().join(filename);
        std::fs::write(&file, &bytes).unwrap();
        if format == "epub" {
            let folder =
                send(json!({"id":"cold-folder-doc", "command":"outline", "directory":dir.path()}));
            let text = folder["text"].as_str().unwrap();
            assert!(text.contains("atlas.epub  EPUB"), "{folder}");
            assert!(!text.contains("Star atlas"), "{folder}");
        }
        let read = send(json!({"id":"read-doc", "command":"read", "file":file}));
        assert_eq!(read["kind"], "document", "{read}");
        assert_eq!(read["format"], format, "{read}");
        assert!(read.get("attachments").is_none());
        let content = read["content"].as_str().unwrap();
        let numbered = content.lines().find(|line| line.ends_with(body)).unwrap();
        let (line, _) = numbered.split_once(": ").unwrap();
        let line = line.trim().parse::<usize>().unwrap();
        let outline = send(json!({"id":"outline-doc", "command":"outline", "file":file}));
        assert_eq!(outline["kind"], "document", "{outline}");
        assert!(
            outline["text"].as_str().unwrap().contains(selector),
            "{outline}"
        );
        let zoom =
            send(json!({"id":"zoom-doc", "command":"zoom", "file":file, "symbols":selector}));
        assert_eq!(zoom["kind"], "document", "{zoom}");
        assert!(zoom["content"].as_str().unwrap().contains(body), "{zoom}");
        assert!(zoom["range"]["start_line"].as_u64().unwrap() <= line as u64);
        assert!(zoom["range"]["end_line"].as_u64().unwrap() >= line as u64);
        if format == "word" {
            let edit = send(json!({"id":"edit-doc", "command":"edit_match", "file":file,
                "match":body, "replacement":"Updated notes."}));
            assert_eq!(edit["code"], "not_a_text_file", "{edit}");
            assert_eq!(std::fs::read(&file).unwrap(), bytes);
        }
    }
    let folder = send(json!({"id":"folder-doc", "command":"outline", "directory":dir.path()}));
    let text = folder["text"].as_str().unwrap();
    assert!(
        text.contains("slides.pptx") && text.contains("1 slide"),
        "{folder}"
    );
    assert!(!text.contains("Milestones"), "{folder}");
    assert!(text.contains("Star atlas"), "{folder}");
    let array = send(
        json!({"id":"array-doc", "command":"outline", "files":[dir.path().join("slides.pptx"),dir.path().join("atlas.epub")]}),
    );
    let text = array["text"].as_str().unwrap();
    assert!(
        text.contains("Milestones") && text.contains("Twilight"),
        "{array}"
    );
}

fn xlsx() -> Vec<u8> {
    let book = format!(
        r#"<workbook xmlns:r="{R}"><sheets><sheet name="Budget" sheetId="1" r:id="tab" state="hidden"/></sheets></workbook>"#
    );
    let rels = format!(
        r#"<Relationships><Relationship Id="tab" Type="{R}/worksheet" Target="worksheets/sheet1.xml"/></Relationships>"#
    );
    let root = format!(
        r#"<Relationships><Relationship Id="book" Type="{R}/officeDocument" Target="xl/workbook.xml"/></Relationships>"#
    );
    zip(&[
        ("_rels/.rels", &root),
        ("xl/workbook.xml", &book),
        ("xl/_rels/workbook.xml.rels", &rels),
        (
            "xl/worksheets/sheet1.xml",
            r#"<worksheet><sheetData>
            <row r="2"><c r="A2" t="inlineStr"><is><t>red | blue</t></is></c><c r="C2"><v>42</v></c></row>
            <row r="8"><c r="A8" t="inlineStr"><is><t>south</t></is></c><c r="C8"><v>16</v></c></row>
        </sheetData></worksheet>"#,
        ),
    ])
}

#[test]
fn document_tools_extract_sparse_workbook_cells() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("forecast.xlsx");
    std::fs::write(&file, xlsx()).unwrap();
    let mut aft = AftProcess::spawn();
    let mut send = |value: serde_json::Value| aft.send(&value.to_string());

    let outline = send(json!({"id":"outline-book", "command":"outline", "file":file}));
    assert!(
        outline["text"]
            .as_str()
            .unwrap()
            .contains("Budget  A2:C8, hidden"),
        "{outline}"
    );
    assert_eq!(outline["parts"][0]["header_line"], 2);
    let zoom =
        send(json!({"id":"zoom-book", "command":"zoom", "file":file, "symbols":["Budget!A1:D9"]}));
    assert_eq!(zoom["kind"], "document_cells", "{zoom}");
    assert_eq!(zoom["name"], "Budget!A2:C8");
    assert_eq!(
        zoom["content"],
        "| Row | A | C |\n| --- | --- | --- |\n| 2 | red \\| blue | 42 |\n| 8 | south | 16 |\n"
    );
    assert_eq!(
        zoom["document_notice"],
        "Shown: A2:C8. The sheet has no cells beyond that."
    );
    let absent =
        send(json!({"id":"absent-book", "command":"zoom", "file":file, "symbols":"Budget!B2"}));
    assert_eq!(
        absent["message"],
        "No cells with content in Budget!B2. The sheet uses A2:C8."
    );
}
