use std::io::{Cursor, Write};
use std::path::Path;

use serde_json::json;
use zip::{write::SimpleFileOptions, ZipWriter};

use super::helpers::AftProcess;

#[cfg(target_os = "linux")]
#[path = "document_grep_measure.rs"]
mod measure;
#[path = "document_search_test.rs"]
mod search;

#[path = "document_author_test.rs"]
mod author;
#[path = "document_diagnostics_test.rs"]
mod diagnostics;
#[path = "document_edit_tools_test.rs"]
mod edit_tools;
#[path = "document_open_document_test.rs"]
mod open_document;

const R: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
const RELS: &str = "http://schemas.openxmlformats.org/package/2006/relationships";
pub(super) const W: &str = "http://schemas.openxmlformats.org/wordprocessingml/2006/main";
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

pub(super) fn office(kind: &str, main: &str, entries: &[(&str, &str)]) -> Vec<u8> {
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
    word_with_body("A violet compass.")
}

fn word_with_body(body: &str) -> Vec<u8> {
    office(
        "wordprocessingml.document",
        &format!(
            r#"<w:document xmlns:w="{W}"><w:body>
        <w:p><w:pPr><w:outlineLvl w:val="0"/></w:pPr><w:r><w:t>Field notes</w:t></w:r></w:p>
        <w:p><w:r><w:t>{body}</w:t></w:r></w:p>
        </w:body></w:document>"#
        ),
        &[],
    )
}

fn configure_grep(aft: &mut AftProcess, root: &Path, indexed: bool, deny: &[&Path]) {
    let response = aft.send(&json!({
        "id": "doc-grep-configure", "command": "configure", "harness": "opencode", "project_root": root,
        "config": crate::test_helpers::user_config(json!({
            "indexes": {"trigram": indexed, "semantic": false, "callgraph": false},
            "sandbox": { "read_deny": deny },
        })),
    }).to_string());
    assert_eq!(response["success"], true, "{response}");
}

fn grep(aft: &mut AftProcess, pattern: &str, extra: serde_json::Value) -> serde_json::Value {
    let mut request = json!({"id":"doc-grep", "command":"grep", "pattern":pattern});
    request
        .as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    let response = aft.send(&request.to_string());
    assert_eq!(response["success"], true, "{response}");
    response
}

fn tool(aft: &mut AftProcess, name: &str, arguments: serde_json::Value) -> serde_json::Value {
    aft.send(
        &json!({"id":"document-tool", "command":"tool_call", "name":name, "arguments":arguments})
            .to_string(),
    )
}

#[test]
fn document_grep_before_index_is_ready_and_after_change_move_and_delete() {
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("notes.docx");
    let moved = root.path().join("changed.docx");
    std::fs::write(&file, word_with_body("fu\u{308}r violet compass")).unwrap();
    let mut aft = AftProcess::spawn();
    configure_grep(&mut aft, root.path(), false, &[]);
    for pattern in ["für", "fu\u{308}r"] {
        let reply = grep(&mut aft, pattern, json!({}));
        assert_eq!(reply["total_matches"], 1, "{reply}");
        assert_eq!(reply["matches"][0]["place"], "Field notes", "{reply}");
        assert!(reply["text"]
            .as_str()
            .unwrap()
            .contains("für violet compass [Field notes]"));
    }
    std::fs::write(&file, word_with_body("silver astrolabe")).unwrap();
    assert_eq!(grep(&mut aft, "compass", json!({}))["total_matches"], 0);
    std::fs::rename(&file, &moved).unwrap();
    let reply = grep(&mut aft, "astrolabe", json!({}));
    assert_eq!(reply["total_matches"], 1, "{reply}");
    assert!(reply["matches"][0]["file"]
        .as_str()
        .unwrap()
        .ends_with("changed.docx"));
    std::fs::remove_file(&moved).unwrap();
    assert_eq!(grep(&mut aft, "astrolabe", json!({}))["total_matches"], 0);
}

#[test]
fn document_grep_in_git_requires_a_named_extension_and_verifies_pdf_magic() {
    let root = tempfile::tempdir().unwrap();
    let init = std::process::Command::new("git")
        .args(["init", "--quiet"])
        .arg(root.path())
        .output()
        .unwrap();
    assert!(init.status.success(), "{init:?}");
    let word_path = root.path().join("notes.docx");
    std::fs::write(&word_path, word()).unwrap();
    std::fs::write(root.path().join("fake.pdf"), "not a document at all\n").unwrap();
    let pdf = root.path().join("broken.pdf");
    std::fs::write(&pdf, b"%PDF-1.7\nsynthetic PDF marker only\n").unwrap();
    let mut aft = AftProcess::spawn();
    configure_grep(&mut aft, root.path(), false, &[]);
    for extra in [json!({}), json!({"include":"*"})] {
        let response = grep(&mut aft, "violet", extra);
        assert_eq!(response["total_matches"], 0, "{response}");
        assert!(response.get("documents_unreadable").is_none());
    }
    for extra in [
        json!({"include":"*.{docx,pptx}"}),
        json!({"path":word_path}),
    ] {
        let response = grep(&mut aft, "violet", extra);
        assert_eq!(response["matches"][0]["place"], "Field notes", "{response}");
    }
    let response = grep(&mut aft, "document", json!({"include":"*.pdf"}));
    assert_eq!(response["total_matches"], 1, "{response}");
    assert!(response["matches"][0]["file"]
        .as_str()
        .unwrap()
        .ends_with("fake.pdf"));
    assert!(response["matches"][0].get("place").is_none());
    assert_eq!(response["documents_unreadable"], 1, "{response}");
    assert!(
        response["text"].as_str().unwrap().contains("broken.pdf:"),
        "{response}"
    );
}

/// The OpenCode 2 end-to-end matrix (`tests/docker/opencode2/scenarios/grep`)
/// expects exactly these lines for the same files.
#[test]
fn document_grep_names_five_broken_documents_and_counts_the_rest() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join(".git")).unwrap();
    let folder = root.path().join("document-errors");
    std::fs::create_dir(&folder).unwrap();
    for index in 1..=6 {
        let cut_off = format!("PK\u{3}\u{4}cut off {index}");
        std::fs::write(folder.join(format!("broken-{index}.docx")), cut_off).unwrap();
    }
    let mut aft = AftProcess::spawn();
    configure_grep(&mut aft, root.path(), false, &[]);
    let reply = grep(
        &mut aft,
        "documentErrors ScenarioMarker",
        json!({"path": folder, "include": "*.docx"}),
    );
    let text = reply["text"].as_str().unwrap();
    let lines = text.lines().collect::<Vec<_>>();
    let start = lines
        .iter()
        .position(|line| *line == "Couldn't search these documents:")
        .unwrap_or_else(|| panic!("{reply}"));
    for line in &lines[start + 1..start + 6] {
        let (file, reason) = line.split_once(": ").unwrap();
        // Shown with the separator of the system.
        let file = std::path::Path::new(file);
        assert!(file.starts_with("document-errors"), "{reply}");
        assert_eq!(file.extension(), Some("docx".as_ref()), "{reply}");
        assert_eq!(
            reason,
            "The file is damaged or incomplete, so AFT can't read its text."
        );
    }
    assert_eq!(lines[start + 6], "and 1 more");
    assert_eq!(reply["documents_unreadable"], 6);
    assert!(!text.contains("shown 5 of 6"), "{reply}");
}

#[test]
fn document_tools_extract_pdf_text_and_identify_its_page() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("telescope.pdf");
    std::fs::write(&path, include_bytes!("../fixtures/document-two-pages.pdf")).unwrap();
    let mut aft = AftProcess::spawn();
    configure_grep(&mut aft, root.path(), false, &[]);

    let read = aft.send(&json!({"id":"pdf-read", "command":"read", "file":path}).to_string());
    assert_eq!(read["kind"], "document", "{read}");
    assert_eq!(read["format"], "pdf", "{read}");
    assert!(read.get("attachments").is_none(), "{read}");
    let text = read["content"].as_str().unwrap();
    assert!(
        text.contains("── page 2 ──") && text.contains("A copper telescope"),
        "{read}"
    );

    let outline =
        aft.send(&json!({"id":"pdf-outline", "command":"outline", "file":path}).to_string());
    assert_eq!(outline["kind"], "document", "{outline}");
    let structure = outline["text"].as_str().unwrap();
    assert!(
        structure.contains("page 1") && structure.contains("page 2"),
        "{outline}"
    );

    let zoom = aft.send(
        &json!({"id":"pdf-zoom", "command":"zoom", "file":path, "symbols":"page 2"}).to_string(),
    );
    assert_eq!(zoom["kind"], "document", "{zoom}");
    let page = zoom["content"].as_str().unwrap();
    assert!(
        page.contains("A copper telescope") && !page.contains("the launch"),
        "{zoom}"
    );

    let hit = grep(&mut aft, "copper telescope", json!({}));
    assert_eq!(hit["total_matches"], 1, "{hit}");
    assert_eq!(hit["matches"][0]["place"], "page 2", "{hit}");
    assert!(hit["text"].as_str().unwrap().contains("[page 2]"), "{hit}");
}

#[test]
fn document_grep_never_uses_saved_text_after_its_path_is_denied() {
    let root = tempfile::tempdir().unwrap();
    let closed = root.path().join("closed");
    std::fs::create_dir(&closed).unwrap();
    let document = closed.join("notes.docx");
    std::fs::write(&document, word()).unwrap();
    let mut aft = AftProcess::spawn();
    configure_grep(&mut aft, root.path(), false, &[]);
    assert_eq!(grep(&mut aft, "violet", json!({}))["total_matches"], 1);
    assert!(std::fs::read_dir(aft.cache_dir().join("aft/documents"))
        .unwrap()
        .any(|entry| { entry.unwrap().file_name().as_encoded_bytes().len() == 2 }));
    configure_grep(&mut aft, root.path(), false, &[&closed]);
    let response = grep(&mut aft, "violet", json!({}));
    assert_eq!(response["total_matches"], 0, "{response}");
    assert!(!response["text"]
        .as_str()
        .unwrap()
        .contains("violet compass"));
}

#[test]
fn document_grep_finds_places_in_spreadsheets_and_mail() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(
        root.path().join("budget.ods"),
        include_bytes!("../../../aft-documents/tests/files/calc.ods"),
    )
    .unwrap();
    std::fs::write(root.path().join("mail.eml"), b"From: reader@example.org\r\nTo: team@example.org\r\nSubject: Field report\r\n\r\nA red sextant.\r\n").unwrap();
    let mut aft = AftProcess::spawn();
    configure_grep(&mut aft, root.path(), false, &[]);
    let mail = grep(&mut aft, "red sextant", json!({}));
    assert_eq!(mail["total_matches"], 1, "{mail}");
    assert!(mail["matches"][0]["place"].is_string(), "{mail}");
    let sheet = grep(&mut aft, "Budget", json!({"include":"*.ods"}));
    assert_eq!(sheet["total_matches"], 1, "{sheet}");
    assert_eq!(sheet["matches"][0]["line"], 1, "{sheet}");
    assert_eq!(sheet["matches"][0]["place"], "Budget", "{sheet}");
    for synthetic in ["sheet Budget", "Budget:"] {
        let reply = grep(&mut aft, synthetic, json!({"include":"*.ods"}));
        assert_eq!(reply["total_matches"], 0, "{reply}");
    }
    let cell = grep(&mut aft, r"1\.234,56 €", json!({"include":"*.ods"}));
    assert_eq!(cell["matches"][0]["place"], "Budget!B2", "{cell}");
}

pub(super) fn slides() -> Vec<u8> {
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
    }
    let folder = send(json!({"id":"folder-doc", "command":"outline", "directory":dir.path()}));
    let text = folder["text"].as_str().unwrap();
    // Reading a document doesn't give an unindexed folder a file stamp. A
    // folder outline can identify the format, but must not hash it for a title.
    assert!(text.contains("slides.pptx  PowerPoint"), "{folder}");
    assert!(!text.contains("1 slide"), "{folder}");
    assert!(!text.contains("Milestones"), "{folder}");
    assert!(text.contains("atlas.epub  EPUB"), "{folder}");
    assert!(!text.contains("Star atlas"), "{folder}");
    let array = send(
        json!({"id":"array-doc", "command":"outline", "files":[dir.path().join("slides.pptx"),dir.path().join("atlas.epub")]}),
    );
    let text = array["text"].as_str().unwrap();
    assert!(
        text.contains("Milestones") && text.contains("Twilight"),
        "{array}"
    );
}

#[test]
fn document_outline_discovery_uses_the_root_list_in_both_folder_views() {
    use aft_base::native_stat::NativeStat;
    use aft_documents::Format;
    use aft_index::document_list::{DocumentIdentity, DocumentList};
    use aft_store::ContentKey;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let bytes = slides();
    let listed = root.join("cached.pptx");
    std::fs::write(&listed, &bytes).unwrap();
    std::fs::write(root.join("unlisted.pptx"), &bytes).unwrap();
    let mut aft = AftProcess::spawn();
    configure_grep(&mut aft, &root, false, &[]);
    let read = aft.send(&json!({"id":"read-slides", "command":"read", "file":listed}).to_string());
    assert_eq!(read["kind"], "document", "{read}");
    let stamp = NativeStat::read(&listed).unwrap();
    let reusable = stamp.reuse_supported;
    let mut list = DocumentList::default();
    list.insert(
        "cached.pptx".into(),
        stamp,
        DocumentIdentity::from_content(Format::PowerPoint, ContentKey::of(&bytes), None),
    );
    list.publish(&aft.cache_dir().join("aft"), &root).unwrap();

    for mut request in [json!({"files":true}), json!({})] {
        request["id"] = json!("outline-documents");
        request["command"] = json!("outline");
        request["directory"] = json!(root);
        let result = aft.send(&request.to_string());
        assert_eq!(result["success"], true, "{result}");
        let text = result["text"].as_str().unwrap();
        for (name, known) in [("cached.pptx", reusable), ("unlisted.pptx", false)] {
            let row = text
                .lines()
                .find(|row| row.contains(name))
                .unwrap_or_else(|| panic!("missing {name}: {result}"));
            assert!(row.contains("PowerPoint"), "{result}");
            assert_eq!(row.contains("1 slide"), known, "{result}");
        }
    }
}

fn xlsx() -> Vec<u8> {
    xlsx_with_rows(
        r#"
            <row r="2"><c r="A2" t="inlineStr"><is><t>red | blue</t></is></c><c r="C2"><v>42</v></c></row>
            <row r="8"><c r="A8" t="inlineStr"><is><t>south</t></is></c><c r="C8"><v>16</v></c></row>
        "#,
    )
}

pub(super) fn xlsx_with_rows(rows: &str) -> Vec<u8> {
    const S: &str = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
    let sheet = format!("<worksheet xmlns='{S}'><sheetData>{rows}</sheetData></worksheet>");
    let book = format!(
        r#"<workbook xmlns="{S}" xmlns:r="{R}"><sheets><sheet name="Budget" sheetId="1" r:id="tab" state="hidden"/></sheets></workbook>"#
    );
    let rels = format!(
        r#"<Relationships xmlns="{RELS}"><Relationship Id="tab" Type="{R}/worksheet" Target="worksheets/sheet1.xml"/></Relationships>"#
    );
    let root = format!(
        r#"<Relationships xmlns="{RELS}"><Relationship Id="book" Type="{R}/officeDocument" Target="xl/workbook.xml"/></Relationships>"#
    );
    zip(&[
        ("_rels/.rels", &root),
        ("xl/workbook.xml", &book),
        ("xl/_rels/workbook.xml.rels", &rels),
        ("xl/worksheets/sheet1.xml", &sheet),
    ])
}

fn xlsx_with_omitted_tail() -> Vec<u8> {
    let mut rows = String::new();
    for row in 1..=20_001 {
        let word = if row == 20_001 { "violet" } else { "grey" };
        rows.push_str(&format!(
            r#"<row r="{row}"><c r="A{row}" t="inlineStr"><is><t>{word}</t></is></c></row>"#
        ));
    }
    xlsx_with_rows(&rows)
}

/// AFT keeps the first 20,000 rows of a sheet. A search has to say so, also when
/// the document list alone answers that the kept ones don't have the words.
#[test]
fn document_grep_says_when_words_of_a_document_are_missing() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("long.xlsx"), xlsx_with_omitted_tail()).unwrap();
    std::fs::write(dir.path().join("short.xlsx"), xlsx()).unwrap();
    for indexed in [false, true] {
        let mut aft = AftProcess::spawn();
        configure_grep(&mut aft, dir.path(), indexed, &[]);
        for pattern in ["violet", "grey", "violet"] {
            let reply = grep(&mut aft, pattern, json!({}));
            let found = if pattern == "grey" { 20_000 } else { 0 };
            assert_eq!(reply["total_matches"], found, "{pattern}");
            assert_eq!(reply["complete"], false, "{pattern}");
            assert_eq!(reply["documents_partly_searched"], 1, "{pattern}");
            assert!(reply["text"].as_str().unwrap().contains(
                "long.xlsx has parts without readable text, so a match there isn't listed. \
                 `read` on it says which."
            ));
        }
    }
    std::fs::remove_file(dir.path().join("long.xlsx")).unwrap();
    let mut aft = AftProcess::spawn();
    configure_grep(&mut aft, dir.path(), false, &[]);
    let reply = grep(&mut aft, "violet", json!({}));
    assert!(reply.get("documents_partly_searched").is_none(), "{reply}");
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
