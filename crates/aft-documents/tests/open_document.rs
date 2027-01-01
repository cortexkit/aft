use std::io::{Cursor, Write};
use std::path::Path;

use aft_documents::{read, DocumentError, Format, GapKind, Limits, Locator, PartKind};
use zip::{write::SimpleFileOptions, CompressionMethod, ZipWriter};

const NS: &str = r#"xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0"
    xmlns:t="urn:oasis:names:tc:opendocument:xmlns:text:1.0"
    xmlns:style="urn:oasis:names:tc:opendocument:xmlns:style:1.0"
    xmlns:draw="urn:oasis:names:tc:opendocument:xmlns:drawing:1.0"
    xmlns:p="urn:oasis:names:tc:opendocument:xmlns:presentation:1.0"
    xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0"
    xmlns:svg="urn:oasis:names:tc:opendocument:xmlns:svg-compatible:1.0"
    xmlns:xlink="http://www.w3.org/1999/xlink"
    xmlns:dc="http://purl.org/dc/elements/1.1/""#;
const MANIFEST: &str = "urn:oasis:names:tc:opendocument:xmlns:manifest:1.0";

fn zip(entries: &[(&str, &str)], stored_mimetype: bool) -> Vec<u8> {
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    for (name, value) in entries {
        let method = if *name == "mimetype" && stored_mimetype {
            CompressionMethod::Stored
        } else {
            CompressionMethod::Deflated
        };
        zip.start_file(
            *name,
            SimpleFileOptions::default().compression_method(method),
        )
        .unwrap();
        zip.write_all(value.as_bytes()).unwrap();
    }
    zip.finish().unwrap().into_inner()
}

fn content(kind: &str, body: &str, styles: &str) -> String {
    format!(
        r#"<office:document-content {NS}><office:automatic-styles>{styles}</office:automatic-styles><office:body><office:{kind}>{body}</office:{kind}></office:body></office:document-content>"#
    )
}

fn package(kind: &str, content: &str, encryption: &str, extra: &[(&str, &str)]) -> Vec<u8> {
    let mime = format!("application/vnd.oasis.opendocument.{kind}");
    let manifest = format!(
        r#"<m:manifest xmlns:m="{MANIFEST}"><m:file-entry m:full-path="/" m:media-type="{mime}"/><m:file-entry m:full-path="content.xml" m:media-type="text/xml">{encryption}</m:file-entry></m:manifest>"#
    );
    let meta = format!(
        r#"<office:document-meta {NS}><office:meta><dc:title>Paper Lantern</dc:title></office:meta></office:document-meta>"#
    );
    let mut entries = vec![
        ("mimetype", mime.as_str()),
        ("META-INF/manifest.xml", manifest.as_str()),
        ("content.xml", content),
        ("meta.xml", meta.as_str()),
    ];
    entries.extend_from_slice(extra);
    zip(&entries, true)
}

fn detect(name: &str, bytes: &[u8]) -> Option<Format> {
    // Use the same probe length as the tools, not the central directory.
    Format::detect(
        Path::new(name),
        &bytes[..bytes.len().min(aft_documents::HEAD_BYTES)],
    )
}

#[test]
fn odf_recognises_documents_and_templates_by_content_and_the_ending_as_hint() {
    for (extension, kind) in [
        ("odt", "text"),
        ("ott", "text-template"),
        ("odp", "presentation"),
        ("otp", "presentation-template"),
    ] {
        let body = kind.trim_end_matches("-template");
        let xml = content(body, "", "");
        let bytes = package(kind, &xml, "", &[]);
        let nominated = Format::from_extension(extension).unwrap();
        assert_eq!(detect("no-extension", &bytes), Some(nominated));
        assert_eq!(detect("unrelated.docx", &bytes), Some(nominated));
        assert_eq!(
            read(nominated, &bytes, &Limits::default()).unwrap().format,
            nominated
        );

        let unusual = zip(
            &[
                ("content.xml", &xml),
                (
                    "mimetype",
                    &format!("application/vnd.oasis.opendocument.{kind}"),
                ),
            ],
            false,
        );
        let name = format!("mixed.{}", extension.to_ascii_uppercase());
        assert_eq!(detect(&name, &unusual), Some(nominated));
        assert_eq!(detect("unrelated.zip", &unusual), None);
        assert_eq!(detect(&name, b"plain text"), None);
        let valid_zip_wrong_type = zip(
            &[("mimetype", "application/zip"), ("content.xml", &xml)],
            true,
        );
        assert!(matches!(
            read(nominated, &valid_zip_wrong_type, &Limits::default()),
            Err(DocumentError::Damaged { .. })
        ));
    }
    for extension in ["fodt", "fodp"] {
        assert_eq!(Format::from_extension(extension), None);
    }
}

#[test]
fn odf_writer_renders_structure_and_preserves_visible_text() {
    let xml = content(
        "text",
        r#"
        <t:tracked-changes><t:changed-region t:id="gone"><t:deletion><office:change-info/><t:p>Deleted words</t:p></t:deletion></t:changed-region><t:changed-region t:id="added"><t:insertion><office:change-info/></t:insertion></t:changed-region></t:tracked-changes>
        <t:h t:outline-level="2">Field report</t:h>
        <t:p t:style-name="Heading_20_1">Not a heading</t:p>
        <t:p>First<t:s t:c="3"/>column<t:tab/>right<t:line-break/>next <t:a xlink:href="https://example.invalid/a(b)">map [A]</t:a> <t:hidden-text t:is-hidden="true" t:string-value="Secret words"/> <t:conditional-text t:current-value="true" t:string-value-if-true="Shown field" t:string-value-if-false="Other branch">Shown field</t:conditional-text><t:note t:note-class="footnote"><t:note-citation>7</t:note-citation><t:note-body><t:p>Foot text</t:p><t:p>second line</t:p></t:note-body></t:note><t:note t:note-class="endnote"><t:note-citation>i</t:note-citation><t:note-body><t:p>End text</t:p></t:note-body></t:note><office:annotation office:name="a"><dc:creator>Jan</dc:creator><dc:date>2025-01-01</dc:date><t:p>Check figure</t:p></office:annotation></t:p>
        <t:p>Live <t:change t:change-id="gone"/><t:change-start t:change-id="added"/>inserted<t:change-end t:change-id="added"/> text</t:p>
        <t:list t:style-name="Numbered" xml:id="first"><t:list-item t:start-value="4"><t:p>Alpha</t:p><t:p>Continuation</t:p><t:list><t:list-item><t:p>Beta</t:p></t:list-item></t:list></t:list-item><t:list-item><t:p>Gamma</t:p></t:list-item></t:list>
        <t:list t:style-name="Numbered" t:continue-list="first"><t:list-item><t:p>Delta</t:p></t:list-item></t:list>
        <table:table><table:table-header-rows><table:table-row><table:table-cell table:number-columns-spanned="2" table:number-rows-spanned="2"><t:p>First|cell</t:p><t:p>Again</t:p><table:table><table:table-row><table:table-cell><t:p>Inner</t:p></table:table-cell><table:table-cell><t:p>Nested</t:p></table:table-cell></table:table-row></table:table></table:table-cell><table:covered-table-cell/></table:table-row></table:table-header-rows><table:table-row><table:covered-table-cell table:number-columns-repeated="2"><t:p>Duplicate</t:p></table:covered-table-cell></table:table-row></table:table>
        <t:p>Before <draw:frame draw:name="Map frame"><draw:image xlink:href="Pictures/map.png"/><svg:desc>City map</svg:desc></draw:frame> between <draw:frame draw:name="Sidebar"><draw:text-box><t:p>Box text</t:p></draw:text-box></draw:frame> after</t:p>
        <t:section t:display="none"><t:p>Hidden section</t:p></t:section>
        <t:p>Final body</t:p>
        "#,
        r#"<style:style style:name="Heading_20_1" style:family="paragraph"/><t:list-style style:name="Numbered"><t:list-level-style-number t:level="1" style:num-format="1" style:num-suffix="."/><t:list-level-style-number t:level="2" t:display-levels="2" style:num-format="a" style:num-suffix=")"/></t:list-style>"#,
    );
    let styles = format!(
        r#"<office:document-styles {NS}><office:master-styles><style:master-page style:name="Standard"><style:header><t:p>Header words</t:p></style:header><style:footer><t:p>Footer words</t:p></style:footer></style:master-page></office:master-styles></office:document-styles>"#
    );
    let bytes = package("text", &xml, "", &[("styles.xml", &styles)]);
    let doc = read(
        detect("letters.odt", &bytes).unwrap(),
        &bytes,
        &Limits::default(),
    )
    .unwrap();
    assert_eq!(doc.title.as_deref(), Some("Paper Lantern"));
    assert_eq!(doc.parts.len(), 1, "{:?}", doc.parts);
    let heading = &doc.parts[0];
    assert_eq!(
        (heading.kind, heading.level, heading.label.as_str()),
        (PartKind::Heading, 2, "Field report")
    );
    assert!(matches!(&heading.locator, Locator::Paragraph { entry, .. } if entry == "content.xml"));
    for exact_line in [
        "## Field report",
        "Not a heading",
        "Live inserted text",
        "4. Alpha",
        "   Continuation",
        "  4.a) Beta",
        "5. Gamma",
        "6. Delta",
        "| First\\|cell<br>Again [nested table: Inner / Nested] |  |",
        "| --- | --- |",
        "|  |  |",
        "Header:",
        "Header words",
        "Footer:",
        "Footer words",
        "[^1]: Foot text<br>second line",
        "[^2]: End text",
    ] {
        assert!(
            doc.text.lines().any(|line| line == exact_line),
            "missing {exact_line:?} in\n{}",
            doc.text
        );
    }
    for fragment in [
        "First   column\tright<br>next [map \\[A\\]](https://example.invalid/a%28b%29)",
        "Secret words Shown field[^1][^2] [comment, Jan: Check figure]",
        "Hidden section",
        "[picture: City map]",
        "[frame: Sidebar]",
        "Box text",
    ] {
        assert!(
            doc.text.contains(fragment),
            "missing {fragment:?} in\n{}",
            doc.text
        );
    }
    for omitted in ["Deleted words", "Other branch", "Duplicate", "2025-01-01"] {
        assert!(
            !doc.text.contains(omitted),
            "{omitted:?} leaked into\n{}",
            doc.text
        );
    }
    assert_eq!(doc.text.matches("Header words").count(), 1);
    assert!(doc.text.find("Final body").unwrap() < doc.text.find("Header:").unwrap());
    assert!(doc.text.find("Before").unwrap() < doc.text.find("Box text").unwrap());
    assert!(doc.text.find("Box text").unwrap() < doc.text.find("after").unwrap());
    assert!(doc
        .gaps
        .iter()
        .any(|gap| gap.kind == GapKind::DeletedText && gap.count == 1));
    assert!(doc
        .gaps
        .iter()
        .any(|gap| gap.kind == GapKind::Picture && gap.count == 1));
}

#[test]
fn odf_impress_reads_titles_sorted_shapes_tables_notes_and_hidden_slides() {
    let xml = content(
        "presentation",
        r#"
        <draw:page draw:name="page1" draw:style-name="hidden">
            <draw:frame svg:x="1cm" svg:y="2cm"><draw:text-box><t:p>Last by position</t:p></draw:text-box></draw:frame>
            <draw:frame svg:x="140mm" svg:y="1cm"><draw:text-box><t:p>Second column</t:p></draw:text-box></draw:frame>
            <draw:g><draw:custom-shape svg:x="28.35pt" svg:y="10mm"><t:p>First column</t:p></draw:custom-shape></draw:g>
            <draw:frame p:class="title" svg:y="4cm"><draw:text-box><t:p>Quarterly report</t:p></draw:text-box></draw:frame>
            <draw:frame svg:y="5cm"><table:table><table:table-row><table:table-cell><t:p>Area</t:p></table:table-cell><table:table-cell><t:p>North</t:p></table:table-cell></table:table-row></table:table></draw:frame>
            <p:notes><draw:page-thumbnail p:class="page"/><draw:frame p:class="notes"><draw:text-box><t:p>Speaker note</t:p></draw:text-box></draw:frame></p:notes>
        </draw:page>
        <draw:page draw:name="Appendix"><draw:frame><draw:text-box><t:p>Another slide</t:p></draw:text-box></draw:frame></draw:page>
        "#,
        r#"<style:style style:name="hidden" style:family="drawing-page"><style:drawing-page-properties p:visibility="hidden"/></style:style>"#,
    );
    let bytes = package("presentation", &xml, "", &[]);
    let doc = read(
        detect("slides.odp", &bytes).unwrap(),
        &bytes,
        &Limits::default(),
    )
    .unwrap();
    let slides: Vec<_> = doc
        .parts
        .iter()
        .filter(|part| part.kind == PartKind::Slide)
        .collect();
    assert_eq!(slides.len(), 2);
    assert_eq!(slides[0].label, "slide 1");
    assert!(doc.text.contains("── slide 1: hidden ──"));
    assert_eq!(
        slides[0].locator,
        Locator::Slide {
            number: 1,
            entry: "content.xml".into()
        }
    );
    assert_eq!(slides[1].label, "slide 2");
    let expected = [
        "# Quarterly report",
        "First column",
        "Second column",
        "Last by position",
        "| Area | North |",
        "Notes:",
        "Speaker note",
        "── slide 2 ──",
        "# Appendix",
        "Another slide",
    ];
    let mut remaining = doc.text.as_str();
    for piece in expected {
        remaining = remaining
            .split_once(piece)
            .unwrap_or_else(|| panic!("missing or out of order: {piece:?} in\n{}", doc.text))
            .1;
    }
    assert_eq!(doc.text.matches("Quarterly report").count(), 1);
}

#[test]
fn odf_classifies_protected_damaged_and_bounded_packages() {
    let limits = Limits::default();
    for (ending, kind) in [("odt", "text"), ("odp", "presentation")] {
        let format = Format::from_extension(ending).unwrap();
        let locked = package(kind, "not XML", "<m:encryption-data/>", &[]);
        assert_eq!(
            read(format, &locked, &limits),
            Err(DocumentError::Protected)
        );
        let malformed = package(kind, "<invalid>", "", &[]);
        assert!(matches!(
            read(format, &malformed, &limits),
            Err(DocumentError::Damaged { .. })
        ));
        assert!(matches!(
            read(format, &malformed[..90], &limits),
            Err(DocumentError::Damaged { .. })
        ));
        let deep = content(
            kind,
            &format!("{}{}", "<t:span>".repeat(150), "</t:span>".repeat(150)),
            "",
        );
        let deep = package(kind, &deep, "", &[]);
        assert!(matches!(
            read(format, &deep, &limits),
            Err(DocumentError::ReaderEnded { .. })
        ));
        assert_eq!(
            read(
                format,
                &malformed,
                &Limits {
                    unpacked_bytes: 64,
                    ..limits
                }
            ),
            Err(DocumentError::UnpacksTooLarge { limit: 64 })
        );
        assert_eq!(
            read(
                format,
                &malformed,
                &Limits {
                    file_bytes: 32,
                    ..limits
                }
            ),
            Err(DocumentError::FileTooLarge { limit: 32 })
        );
    }
    for block in [
        r#"<t:p>A<t:s t:c="18446744073709551615"/>Z</t:p>"#,
        r#"<table:table><table:table-row table:number-rows-repeated="18446744073709551615"><table:table-cell><t:p>Repeated</t:p></table:table-cell></table:table-row></table:table>"#,
    ] {
        let bytes = package("text", &content("text", block, ""), "", &[]);
        let doc = read(
            detect("letter.odt", &bytes).unwrap(),
            &bytes,
            &Limits {
                text_bytes: 100,
                ..limits
            },
        )
        .unwrap();
        assert!(doc.text.len() <= 100 && doc.gaps.iter().any(|gap| gap.kind == GapKind::TextCut));
    }
}

#[test]
fn odf_enforces_the_package_entry_limit_even_for_empty_entries() {
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
    writer.start_file("mimetype", options).unwrap();
    writer
        .write_all(b"application/vnd.oasis.opendocument.text")
        .unwrap();
    for i in 0..u16::MAX {
        writer.start_file(format!("empty-{i}"), options).unwrap();
    }
    let bytes = writer.finish().unwrap().into_inner();
    assert!(
        matches!(read(detect("letter.odt", &bytes).unwrap(), &bytes, &Limits::default()), Err(DocumentError::ReaderEnded { what }) if what.contains("package entry limit"))
    );
}

#[test]
fn odf_writer_reads_indexes_and_text_in_drawn_shapes() {
    let xml = content(
        "text",
        r##"
        <t:table-of-content t:name="Contents"><t:table-of-content-source t:outline-level="2"><t:index-title-template>Template words</t:index-title-template></t:table-of-content-source><t:index-body><t:index-title><t:p>Contents</t:p></t:index-title><t:p><t:a xlink:href="#1">Harbour<t:tab/>3</t:a></t:p></t:index-body></t:table-of-content>
        <t:p>Anchor <draw:custom-shape draw:name="Note"><t:p>Shape words</t:p><draw:enhanced-geometry draw:type="rectangle"/></draw:custom-shape> and <draw:g><draw:rect><t:p>Grouped words</t:p></draw:rect></draw:g> and <draw:a xlink:href="https://example.invalid/"><draw:frame draw:name="Linked"><draw:text-box><t:p>Linked words</t:p></draw:text-box></draw:frame></draw:a></t:p>
        <draw:custom-shape><t:p>Page shape</t:p></draw:custom-shape>
        <t:bibliography t:name="Sources"><t:bibliography-source/><t:index-body><t:p>Vale, M.: Lantern keeping</t:p></t:index-body></t:bibliography>
        "##,
        "",
    );
    let doc = read(
        Format::OpenText,
        &package("text", &xml, "", &[]),
        &Limits::default(),
    )
    .unwrap();
    for line in [
        "Contents\n",
        "[Harbour\t3](#1)",
        "Anchor  Shape words and  Grouped words and [frame: Linked] Linked words",
        "\nPage shape\n",
        "Vale, M.: Lantern keeping",
    ] {
        assert!(doc.text.contains(line), "missing {line:?} in\n{}", doc.text);
    }
    assert!(!doc.text.contains("Template words"), "{}", doc.text);
}

#[test]
#[ignore = "requires files prepared by open-document-interop.py with LibreOffice"]
fn odf_libreoffice_interop() {
    let dir = std::path::PathBuf::from(
        std::env::var_os("AFT_ODF_INTEROP_DIR")
            .expect("set AFT_ODF_INTEROP_DIR to the generated fixture directory"),
    );
    for ending in ["odt", "ott", "odp", "otp"] {
        let name = dir.join(format!("interop.{ending}"));
        let bytes =
            std::fs::read(&name).unwrap_or_else(|error| panic!("{}: {error}", name.display()));
        let format = detect("no-extension", &bytes).expect("LibreOffice mimetype header");
        let doc = read(format, &bytes, &Limits::default()).unwrap();
        let expected: &[&str] = if matches!(ending, "odt" | "ott") {
            &[
                "## Lantern ledger",
                "Three   spaces",
                "Paper cell",
                "Keeper's note",
                "Hidden inventory",
                "Vale, M.: Lantern keeping",
                "Shape words",
            ]
        } else {
            &[
                "── slide 1",
                "# Winter survey",
                "Copper sextant",
                "Speaker note",
                "── slide 2: hidden ──",
                "Unshown figures",
            ]
        };
        for &line in expected {
            assert!(
                doc.text.contains(line),
                "{}: missing {line:?} in\n{}",
                name.display(),
                doc.text
            );
        }
    }
}
