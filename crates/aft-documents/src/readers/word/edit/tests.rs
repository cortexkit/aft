use std::io::{Cursor, Read, Write};

use super::*;

const WORD: &str = "http://schemas.openxmlformats.org/wordprocessingml/2006/main";
const RELS: &str = "http://schemas.openxmlformats.org/package/2006/relationships";
const ID: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";

// Small, hand-written Office parts: the producer-specific files are exercised
// separately so these tests can assert exact spelling and offsets.
pub(in crate::readers::word) fn document(
    body: &str,
    related: &str,
    extras: &[(&str, &str)],
) -> Vec<u8> {
    let main =
        format!("<w:document xmlns:w='{WORD}' xmlns:r='{ID}'><w:body>{body}</w:body></w:document>");
    let rels = format!("<Relationships xmlns='{RELS}'><Relationship Id='rDoc' Type='{ID}/officeDocument' Target='word/document.xml'/></Relationships>");
    let doc_rels = format!("<Relationships xmlns='{RELS}'>{related}</Relationships>");
    let mut zip = ::zip::ZipWriter::new(Cursor::new(Vec::new()));
    for (name, data) in [
        ("[Content_Types].xml", "<Types xmlns='http://schemas.openxmlformats.org/package/2006/content-types'><Override PartName='/word/document.xml' ContentType='application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml'/></Types>"),
        ("_rels/.rels", &rels),
        ("word/document.xml", &main),
        ("word/_rels/document.xml.rels", &doc_rels),
    ].into_iter().chain(extras.iter().copied()) {
        zip.start_file(name, ::zip::write::SimpleFileOptions::default().compression_method(::zip::CompressionMethod::Deflated)).unwrap();
        zip.write_all(data.as_bytes()).unwrap();
    }
    zip.finish().unwrap().into_inner()
}

fn part(bytes: &[u8], name: &str) -> String {
    let mut archive = ::zip::ZipArchive::new(Cursor::new(bytes)).unwrap();
    let mut out = String::new();
    archive
        .by_name(name)
        .unwrap()
        .read_to_string(&mut out)
        .unwrap();
    out
}

#[test]
fn document_edit_words_replace_only_their_xml_bytes_and_keep_the_first_runs_format() {
    let body = "<w:p><w:r><w:rPr><w:b/></w:rPr><w:t>3</w:t></w:r><!-- no change --><w:r><w:lastRenderedPageBreak/></w:r><w:r><w:t xml:space='preserve'>0 days &amp; more</w:t></w:r></w:p>";
    let bytes = document(body, "", &[("custom/untouched.xml", "<extra/>")]);
    let edited = edit(
        bytes.clone(),
        EditRequest {
            old: "30 days & more\n",
            new: "14 days & more\n",
        },
        &Limits::default(),
    )
    .unwrap();
    assert_eq!(edited.text.text, "14 days & more\n");
    assert_eq!(
        part(&edited.bytes, "word/document.xml"),
        part(&bytes, "word/document.xml")
            .replace(">3<", ">14<")
            .replace(">0 days", "> days")
    );
    assert_eq!(part(&edited.bytes, "custom/untouched.xml"), "<extra/>");
}
