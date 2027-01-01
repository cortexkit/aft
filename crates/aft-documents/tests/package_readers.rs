use std::io::{Cursor, Write};

use aft_documents::{read, DocumentError, Format, GapKind, Limits, Locator, PartKind};
use zip::{write::SimpleFileOptions, CompressionMethod, ZipWriter};

const R: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
const SR: &str = "http://purl.oclc.org/ooxml/officeDocument/relationships";
const W: &str = "http://schemas.openxmlformats.org/wordprocessingml/2006/main";
const SW: &str = "http://purl.oclc.org/ooxml/wordprocessingml/main";
const P: &str = "http://schemas.openxmlformats.org/presentationml/2006/main";
const A: &str = "http://schemas.openxmlformats.org/drawingml/2006/main";
const DC: &str = "http://purl.org/dc/elements/1.1/";
const HTML: &str = "http://www.w3.org/1999/xhtml";
const CONTAINER: &str = "urn:oasis:names:tc:opendocument:xmlns:container";

fn zip(entries: &[(&str, &str)]) -> Vec<u8> {
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    for (name, data) in entries {
        zip.start_file(*name, options).unwrap();
        zip.write_all(data.as_bytes()).unwrap();
    }
    zip.finish().unwrap().into_inner()
}

fn rels(items: &[(&str, &str, &str, bool)]) -> String {
    let mut xml = String::from(
        r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">"#,
    );
    for (id, kind, target, external) in items {
        let mode = if *external {
            r#" TargetMode="External""#
        } else {
            ""
        };
        xml.push_str(&format!(
            r#"<Relationship Id="{id}" Type="{kind}" Target="{target}"{mode}/>"#
        ));
    }
    xml.push_str("</Relationships>");
    xml
}

fn office(
    format: Format,
    ns: &str,
    main: &str,
    related: &[(&str, &str, &str, bool)],
    extra: &[(&str, &str)],
) -> Vec<u8> {
    office_with_types(format, ns, main, related, extra, "")
}

fn office_with_types(
    format: Format,
    ns: &str,
    main: &str,
    related: &[(&str, &str, &str, bool)],
    extra: &[(&str, &str)],
    extra_types: &str,
) -> Vec<u8> {
    let kind = match format {
        Format::Word => "wordprocessingml.document",
        Format::PowerPoint => "presentationml.presentation",
        _ => unreachable!(),
    };
    let content_types = format!(
        r#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Override PartName="/content/main.xml" ContentType="application/vnd.openxmlformats-officedocument.{kind}.main+xml"/>{extra_types}</Types>"#
    );
    let root = rels(&[
        (
            "main",
            &format!("{ns}/officeDocument"),
            "content/main.xml",
            false,
        ),
        (
            "core",
            "http://schemas.openxmlformats.org/package/2006/relationships/metadata/core-properties",
            "meta.xml",
            false,
        ),
    ]);
    let links = rels(related);
    let core = format!(
        r#"<cp:coreProperties xmlns:cp="http://schemas.openxmlformats.org/package/2006/metadata/core-properties" xmlns:dc="{DC}"><dc:title>Paper moon</dc:title></cp:coreProperties>"#
    );
    let mut entries = vec![
        ("[Content_Types].xml", content_types.as_str()),
        ("_rels/.rels", root.as_str()),
        ("content/main.xml", main),
        ("meta.xml", core.as_str()),
        ("content/_rels/main.xml.rels", links.as_str()),
    ];
    entries.extend_from_slice(extra);
    zip(&entries)
}

fn unread(text: &aft_documents::DocumentText, places: &[&str]) {
    let mut actual: Vec<_> = text
        .gaps
        .iter()
        .filter(|gap| gap.kind == GapKind::UnreadPart)
        .map(|gap| {
            assert_eq!(gap.count, 1);
            gap.place.as_deref().unwrap()
        })
        .collect();
    actual.sort_unstable();
    let mut expected = places.to_vec();
    expected.sort_unstable();
    assert_eq!(actual, expected);
}

fn word_body(ns: &str, rel: &str, body: &str) -> String {
    format!(
        r#"<w:document xmlns:w="{ns}" xmlns:r="{rel}" xmlns:a="{A}" xmlns:wp="http://schemas.openxmlformats.org/drawingml/2006/wordprocessingDrawing"><w:body>{body}</w:body></w:document>"#
    )
}

#[test]
fn word_libreoffice_styles_numbering_and_physical_indices() {
    let doc = word_body(
        W,
        R,
        r#"
        <w:p><w:r><w:t>Intro</w:t></w:r></w:p>
        <w:p><w:pPr><w:pStyle w:val="LO_Child"/></w:pPr><w:r><w:t>Weg</w:t></w:r></w:p>
        <w:tbl><w:tr><w:tc><w:tcPr><w:gridSpan w:val="2"/><w:vMerge w:val="restart"/></w:tcPr><w:p><w:r><w:t>First</w:t></w:r></w:p><w:tbl><w:tr><w:tc><w:p><w:r><w:t>Inner</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>cell</w:t></w:r></w:p></w:tc></w:tr></w:tbl></w:tc></w:tr>
        <w:tr><w:tc><w:tcPr><w:gridSpan w:val="2"/><w:vMerge/></w:tcPr><w:p><w:r><w:t>Duplicate</w:t></w:r></w:p></w:tc></w:tr></w:tbl>
        <w:p><w:r><w:pict><w:txbxContent><w:p><w:pPr><w:pStyle w:val="Turkish"/></w:pPr><w:r><w:t>Başlangıç</w:t></w:r></w:p></w:txbxContent></w:pict></w:r></w:p>
        <w:p><w:pPr><w:numPr><w:numId w:val="8"/></w:numPr></w:pPr><w:r><w:t>Alpha</w:t></w:r></w:p>
        <w:p><w:pPr><w:numPr><w:ilvl w:val="1"/><w:numId w:val="8"/></w:numPr></w:pPr><w:r><w:t>Beta</w:t></w:r></w:p>
        <w:p><w:pPr><w:numPr><w:numId w:val="8"/></w:numPr></w:pPr><w:r><w:t>Gamma</w:t></w:r></w:p>
        <w:p><w:pPr><w:numPr><w:numId w:val="9"/></w:numPr></w:pPr><w:r><w:t>Bullet</w:t></w:r></w:p>
    "#,
    );
    let styles = format!(
        r#"<w:styles xmlns:w="{W}"><w:style w:type="paragraph" w:styleId="LO_Child"><w:basedOn w:val="LO_Parent"/></w:style><w:style w:type="paragraph" w:styleId="LO_Parent"><w:name w:val="Überschrift 1"/></w:style><w:style w:type="paragraph" w:styleId="Turkish"><w:name w:val="Başlık 2"/></w:style></w:styles>"#
    );
    let numbering = format!(
        r#"<w:numbering xmlns:w="{W}">
        <w:abstractNum w:abstractNumId="2"><w:lvl w:ilvl="0"><w:start w:val="1"/><w:numFmt w:val="decimal"/><w:lvlText w:val="%1."/></w:lvl><w:lvl w:ilvl="1"><w:start w:val="1"/><w:numFmt w:val="lowerLetter"/><w:lvlText w:val="%1.%2)"/></w:lvl></w:abstractNum>
        <w:abstractNum w:abstractNumId="3"><w:lvl w:ilvl="0"><w:numFmt w:val="bullet"/><w:lvlText w:val="•"/></w:lvl></w:abstractNum>
        <w:num w:numId="8"><w:abstractNumId w:val="2"/><w:lvlOverride w:ilvl="0"><w:startOverride w:val="4"/></w:lvlOverride></w:num><w:num w:numId="9"><w:abstractNumId w:val="3"/></w:num></w:numbering>"#
    );
    let bytes = office(
        Format::Word,
        R,
        &doc,
        &[
            ("styles", &format!("{R}/styles"), "../styles.xml", false),
            (
                "numbers",
                &format!("{R}/numbering"),
                "../numbers.xml",
                false,
            ),
        ],
        &[("styles.xml", &styles), ("numbers.xml", &numbering)],
    );
    let text = read(Format::Word, &bytes, &Limits::default()).unwrap();
    assert_eq!(text.title.as_deref(), Some("Paper moon"));
    assert!(text.text.starts_with("Intro\n# Weg\n"), "{}", text.text);
    assert!(
        text.text.contains("First [nested table: Inner / cell]"),
        "{}",
        text.text
    );
    assert!(!text.text.contains("Duplicate"));
    assert!(
        text.text
            .contains("4. Alpha\n    4.a) Beta\n5. Gamma\n• Bullet\n"),
        "{}",
        text.text
    );
    assert_eq!(text.parts[0].kind, PartKind::Heading);
    assert_eq!(
        text.parts[0].locator,
        Locator::Paragraph {
            entry: "content/main.xml".into(),
            index: 1
        }
    );
    assert_eq!(
        text.parts[1].locator,
        Locator::Paragraph {
            entry: "content/main.xml".into(),
            index: 7
        }
    );
    assert_eq!(
        text.part_at(text.parts[1].first_line).unwrap().label,
        "Başlangıç"
    );
    assert!(text.text.contains("## Başlangıç"));
}

#[test]
fn word_google_docs_runs_in_strict_namespaces() {
    let doc = word_body(
        SW,
        SR,
        r#"
        <w:p><w:pPr><w:outlineLvl w:val="0"/></w:pPr><w:r><w:t>لقاء שלום</w:t></w:r></w:p>
        <w:p><w:hyperlink r:id="external"><w:r><w:t>map</w:t></w:r></w:hyperlink><w:r><w:tab/><w:t>one&#160;two</w:t><w:softHyphen/><w:br/><w:sym w:font="Symbol" w:char="F0B7"/></w:r>
        <w:r><w:fldChar w:fldCharType="begin"/><w:instrText>PAGE</w:instrText><w:t>hidden code</w:t><w:fldChar w:fldCharType="separate"/><w:t>42</w:t><w:fldChar w:fldCharType="end"/></w:r>
        <w:del><w:r><w:delText>erased</w:delText></w:r></w:del><w:ins><w:r><w:t>new</w:t></w:r></w:ins>
        <w:commentRangeEnd w:id="7"/><w:r><w:commentReference w:id="7"/><w:footnoteReference w:id="4"/><w:endnoteReference w:id="5"/></w:r>
        <w:r><w:drawing><wp:inline><wp:docPr id="9" descr="crater"/><a:blip/></wp:inline></w:drawing></w:r></w:p>
        <w:sectPr><w:headerReference r:id="a"/><w:headerReference r:id="a"/></w:sectPr>"#,
    );
    let comments = format!(
        r#"<w:comments xmlns:w="{SW}"><w:comment w:id="7" w:author="Ink"><w:p><w:r><w:t>check</w:t></w:r></w:p></w:comment></w:comments>"#
    );
    let foot = format!(
        r#"<w:footnotes xmlns:w="{SW}"><w:footnote w:id="4"><w:p><w:r><w:t>below</w:t></w:r></w:p></w:footnote></w:footnotes>"#
    );
    let end = format!(
        r#"<w:endnotes xmlns:w="{SW}"><w:endnote w:id="5"><w:p><w:r><w:t>later</w:t></w:r></w:p></w:endnote></w:endnotes>"#
    );
    let header =
        format!(r#"<w:hdr xmlns:w="{SW}"><w:p><w:r><w:t>Moon header</w:t></w:r></w:p></w:hdr>"#);
    let bytes = office(
        Format::Word,
        SR,
        &doc,
        &[
            (
                "external",
                &format!("{SR}/hyperlink"),
                "https://example.invalid/map",
                true,
            ),
            ("comments", &format!("{SR}/comments"), "comments.xml", false),
            ("foot", &format!("{SR}/footnotes"), "foot.xml", false),
            ("end", &format!("{SR}/endnotes"), "end.xml", false),
            ("a", &format!("{SR}/header"), "header.xml", false),
        ],
        &[
            ("content/comments.xml", &comments),
            ("content/foot.xml", &foot),
            ("content/end.xml", &end),
            ("content/header.xml", &header),
        ],
    );
    let text = read(Format::Word, &bytes, &Limits::default()).unwrap();
    assert!(text.text.starts_with("# لقاء שלום\n[map](https://example.invalid/map)\tone\u{a0}two<br>•42new [comment, Ink: check][^1][^2][picture: crater]"), "{}", text.text);
    assert!(!text.text.contains("hidden code"));
    assert!(!text.text.contains("erased"));
    assert_eq!(text.text.matches("Moon header").count(), 1);
    assert!(text.text.contains("[^1]: below\n[^2]: later\n"));
    assert!(text
        .gaps
        .iter()
        .any(|gap| gap.kind == GapKind::DeletedText && gap.count == 1));
    assert!(text
        .gaps
        .iter()
        .any(|gap| gap.kind == GapKind::Picture && gap.count == 1));
}

fn presentation(body: &str) -> String {
    format!(
        r#"<p:presentation xmlns:p="{P}" xmlns:r="{R}"><p:sldIdLst>{body}</p:sldIdLst></p:presentation>"#
    )
}

fn slide(body: &str, hidden: bool) -> String {
    let chart = "http://schemas.openxmlformats.org/drawingml/2006/chart";
    format!(
        r#"<p:sld xmlns:p="{P}" xmlns:a="{A}" xmlns:c="{chart}" show="{}"><p:cSld><p:spTree>{body}</p:spTree></p:cSld></p:sld>"#,
        if hidden { 0 } else { 1 }
    )
}

fn shape(text: &str, x: i32, y: i32, placeholder: &str) -> String {
    format!(
        r#"<p:sp><p:nvSpPr><p:nvPr>{placeholder}</p:nvPr></p:nvSpPr><p:spPr><a:xfrm><a:off x="{x}" y="{y}"/></a:xfrm></p:spPr><p:txBody><a:p><a:r><a:t>{text}</a:t></a:r></a:p></p:txBody></p:sp>"#
    )
}

#[test]
fn powerpoint_spine_title_groups_tables_notes_and_gaps() {
    let main = presentation(
        r#"<p:sldId id="30" r:id="second-file"/><p:sldId id="99" r:id="first-file"/>"#,
    );
    let group = format!(
        r#"<p:grpSp><p:grpSpPr><a:xfrm><a:off x="10" y="10"/><a:ext cx="100" cy="100"/><a:chOff x="90" y="90"/><a:chExt cx="100" cy="100"/></a:xfrm></p:grpSpPr>{}</p:grpSp>"#,
        shape("grouped", 90, 90, "")
    );
    let title = shape("Milestones", 40, 100, r#"<p:ph idx="5"/>"#);
    let left = shape("left", 5, 15, "");
    let right = shape("right", 20, 15, "");
    let pictures = r#"<p:pic><p:nvPicPr><p:cNvPr descr="stone"/></p:nvPicPr></p:pic>
        <p:graphicFrame><p:nvGraphicFramePr><p:cNvPr descr="growth"/></p:nvGraphicFramePr><a:graphic><a:graphicData><c:chart/></a:graphicData></a:graphic></p:graphicFrame>
        <p:graphicFrame><a:graphic><a:graphicData><a:tbl><a:tr><a:tc><a:txBody><a:p><a:r><a:t>Seed</a:t></a:r></a:p></a:txBody></a:tc><a:tc hMerge="1"><a:txBody><a:p><a:r><a:t>Duplicate</a:t></a:r></a:p></a:txBody></a:tc></a:tr></a:tbl></a:graphicData></a:graphic></p:graphicFrame>"#;
    let first = slide(&format!("{right}{title}{left}{group}{pictures}"), true);
    let second = slide(&shape("Last slide", 5, 5, ""), false);
    let layout = format!(
        r#"<p:sldLayout xmlns:p="{P}" xmlns:a="{A}"><p:cSld><p:spTree>{}</p:spTree></p:cSld></p:sldLayout>"#,
        shape("", 0, 0, r#"<p:ph idx="5" type="title"/>"#)
    );
    let notes = format!(
        r#"<p:notes xmlns:p="{P}" xmlns:a="{A}"><p:cSld><p:spTree>{}{}</p:spTree></p:cSld></p:notes>"#,
        shape("ignore this footer", 0, 0, r#"<p:ph type="ftr"/>"#),
        shape("speak slowly", 0, 1, r#"<p:ph type="body"/>"#)
    );
    let links = rels(&[
        ("speaker", &format!("{R}/notesSlide"), "notes.xml", false),
        ("layout", &format!("{R}/slideLayout"), "layout.xml", false),
    ]);
    let bytes = office(
        Format::PowerPoint,
        R,
        &main,
        &[
            ("first-file", &format!("{R}/slide"), "../a.xml", false),
            ("second-file", &format!("{R}/slide"), "../b.xml", false),
        ],
        &[
            ("a.xml", &second),
            ("b.xml", &first),
            ("_rels/b.xml.rels", &links),
            ("notes.xml", &notes),
            ("layout.xml", &layout),
        ],
    );
    let text = read(Format::PowerPoint, &bytes, &Limits::default()).unwrap();
    assert!(
        text.text
            .starts_with("── slide 1: hidden ──\n# Milestones\ngrouped\nleft\nright\n"),
        "{}",
        text.text
    );
    assert!(
        text.text.contains(
            "[picture: stone]\n[chart: growth]\n| Seed |  |\n| --- | --- |\nNotes:\nspeak slowly\n"
        ),
        "{}",
        text.text
    );
    assert!(text.text.ends_with("── slide 2 ──\nLast slide\n"));
    assert_eq!(text.parts[0].label, "slide 1");
    assert_eq!(
        text.parts[0].locator,
        Locator::Slide {
            number: 1,
            entry: "b.xml".into()
        }
    );
    assert!(text
        .gaps
        .iter()
        .any(|gap| gap.kind == GapKind::Chart && gap.place.as_deref() == Some("slide 1")));
    assert!(!text.text.contains("ignore this footer"));
}

fn book(manifest: &str, spine: &str, entries: &[(&str, &str)]) -> Vec<u8> {
    let container = format!(
        r#"<container xmlns="{CONTAINER}"><rootfiles><rootfile full-path="txt/book.opf" media-type="application/oebps-package+xml"/></rootfiles></container>"#
    );
    let opf = format!(
        r#"<package xmlns="http://www.idpf.org/2007/opf" xmlns:dc="{DC}"><metadata><dc:title>Moon stories</dc:title></metadata><manifest>{manifest}</manifest>{spine}</package>"#
    );
    let mut list = vec![
        ("META-INF/container.xml", container.as_str()),
        ("txt/book.opf", opf.as_str()),
    ];
    list.extend_from_slice(entries);
    zip(&list)
}

fn xhtml(body: &str) -> String {
    format!(
        r#"<!DOCTYPE html><html xmlns="{HTML}" xmlns:epub="http://www.idpf.org/2007/ops"><head><title>not chapter text</title></head><body>{body}</body></html>"#
    )
}

const CHAPTER: &str =
    r#"<item id="one" href="pages/moon%20rise.xhtml" media-type="application/xhtml+xml"/>"#;
const SPINE: &str = r#"<spine><itemref idref="one"/></spine>"#;

#[test]
fn epub_spine_nav_ncx_fallback_and_xhtml() {
    let first = xhtml(r#"<p>First &#160;time</p>"#);
    let second = xhtml(
        r#"<h1>Heading in text</h1><p>A &amp; B<br/> <a href="https://example.invalid/ignore"><em>the link</em></a> <ruby>月<rp>(</rp><rt>つき</rt><rp>)</rp></ruby> שלום</p><ol start="4"><li>Four<ul><li>nested</li></ul></li><li>Five</li></ol><table><tr><th>One</th><th>Two</th></tr><tr><td>A | B</td><td>C</td></tr></table><img src="gone.svg" alt="silver rim"/>"#,
    );
    let third = xhtml("<h2>After moonrise</h2><p>More</p>");
    let last = xhtml("<p>End</p>");
    let nav = xhtml(
        r#"<nav epub:type="toc"><ol><li><a href="../pages/moon%20rise.xhtml#start">Through the window</a></li></ol></nav>"#,
    );
    let ncx = r#"<ncx xmlns="http://www.daisy.org/z3986/2005/ncx/"><navMap><navPoint><navLabel><text>Before moonrise</text></navLabel><content src="first.xhtml#one"/></navPoint></navMap></ncx>"#;
    let manifest = format!(
        r#"{CHAPTER}<item id="first" href="first.xhtml" media-type="application/xhtml+xml"/><item id="third" href="after.xhtml" media-type="application/xhtml+xml"/><item id="last" href="last.xhtml" media-type="application/xhtml+xml"/><item id="nav" href="toc/nav.xhtml" media-type="application/xhtml+xml" properties="nav"/><item id="ncx" href="book.ncx" media-type="application/x-dtbncx+xml"/>"#
    );
    let bytes = book(
        &manifest,
        r#"<spine toc="ncx"><itemref idref="first"/><itemref idref="one"/><itemref idref="third"/><itemref idref="last"/></spine>"#,
        &[
            ("txt/toc/nav.xhtml", &nav),
            ("txt/book.ncx", ncx),
            ("txt/pages/moon rise.xhtml", &second),
            ("txt/first.xhtml", &first),
            ("txt/after.xhtml", &third),
            ("txt/last.xhtml", &last),
        ],
    );
    let text = read(Format::Epub, &bytes, &Limits::default()).unwrap();
    assert_eq!(text.title.as_deref(), Some("Moon stories"));
    assert_eq!(
        text.parts
            .iter()
            .map(|part| part.label.as_str())
            .collect::<Vec<_>>(),
        [
            "Before moonrise",
            "Through the window",
            "After moonrise",
            "chapter 4"
        ]
    );
    assert_eq!(
        text.parts[1].locator,
        Locator::Chapter {
            entry: "txt/pages/moon rise.xhtml".into()
        }
    );
    assert!(text
        .text
        .contains("── Through the window ──\n# Heading in text\n"));
    assert!(text.text.contains("A & B<br> the link 月 (つき) שלום"));
    assert!(text.text.contains("4. Four\n    - nested\n5. Five\n"));
    assert!(text
        .text
        .contains("| One | Two |\n| --- | --- |\n| A \\| B | C |\n"));
    assert!(text.text.contains("[picture: silver rim]"));
    assert!(!text.text.contains("example.invalid"));
    assert!(text
        .gaps
        .iter()
        .any(|gap| gap.kind == GapKind::Picture && gap.count == 1));
}

#[test]
fn epub_blocks_never_run_their_words_together() {
    let page = xhtml(
        r#"<dl><dt>Apple</dt><dd>A fruit</dd><dt>Beam</dt><dd>A ray</dd></dl>
        <table><tr><th>Word</th><th>Meaning</th></tr><tr><td><p>Moon</p><p>round</p></td><td><dl><dt>Sun</dt><dd>warm</dd></dl></td></tr></table>
        <figure><img src="gone.svg" alt="orbit"/><figcaption>An orbit</figcaption></figure>"#,
    );
    let bytes = book(CHAPTER, SPINE, &[("txt/pages/moon rise.xhtml", &page)]);
    let text = read(Format::Epub, &bytes, &Limits::default()).unwrap().text;
    assert!(text.contains("Apple\nA fruit\nBeam\nA ray\n"), "{text}");
    assert!(text.contains("| Moon round | Sun warm |"), "{text}");
    assert!(text.contains("[picture: orbit]\nAn orbit"), "{text}");
}

#[test]
fn epub_font_obfuscation_is_not_content_protection() {
    let manifest = format!(r#"{CHAPTER}<item id="font" href="face.otf" media-type="font/otf"/>"#);
    let doc = xhtml("<p>Readable</p>");
    let encode = |algorithm: &str, uri: &str| {
        format!(
            r#"<encryption xmlns="{CONTAINER}" xmlns:enc="http://www.w3.org/2001/04/xmlenc#"><enc:EncryptedData><enc:EncryptionMethod Algorithm="{algorithm}"/><enc:CipherData><enc:CipherReference URI="{uri}"/></enc:CipherData></enc:EncryptedData></encryption>"#
        )
    };
    for (algorithm, uri, protected) in [
        ("http://www.idpf.org/2008/embedding", "txt/face.otf", false),
        (
            "http://www.idpf.org/2008/embedding",
            "txt/pages/moon%20rise.xhtml",
            true,
        ),
        ("urn:example:drm", "txt/pages/moon%20rise.xhtml", true),
    ] {
        let crypt = encode(algorithm, uri);
        let bytes = book(
            &manifest,
            SPINE,
            &[
                ("txt/pages/moon rise.xhtml", &doc),
                ("txt/face.otf", "obfuscated"),
                ("META-INF/encryption.xml", &crypt),
            ],
        );
        let result = read(Format::Epub, &bytes, &Limits::default());
        if protected {
            assert_eq!(result, Err(DocumentError::Protected));
        } else {
            assert!(result.unwrap().text.contains("Readable"));
        }
    }
}

fn simple(format: Format, payload: &str) -> Vec<u8> {
    match format {
        Format::Word => office(Format::Word, R, &word_body(W, R, payload), &[], &[]),
        Format::PowerPoint => office(
            Format::PowerPoint,
            R,
            &presentation(r#"<p:sldId id="1" r:id="slide"/>"#),
            &[("slide", &format!("{R}/slide"), "slide.xml", false)],
            &[("content/slide.xml", &slide(payload, false))],
        ),
        Format::Epub => book(
            CHAPTER,
            SPINE,
            &[("txt/pages/moon rise.xhtml", &xhtml(payload))],
        ),
        _ => unreachable!(),
    }
}

fn header_offsets(bytes: &[u8], signature: &[u8; 4]) -> Vec<usize> {
    bytes
        .windows(4)
        .enumerate()
        .filter_map(|(i, value)| (value == signature).then_some(i))
        .collect()
}

fn forge_unpacked_lengths(bytes: &mut [u8]) {
    // Keep the compressed data and CRC intact but lie in both ZIP headers.
    for (signature, offset) in [(b"PK\x03\x04", 22), (b"PK\x01\x02", 24)] {
        for start in header_offsets(bytes, signature) {
            bytes[start + offset..start + offset + 4].copy_from_slice(&1u32.to_le_bytes());
        }
    }
}

#[test]
fn package_readers_reject_truncation_wrong_sizes_bombs_and_deep_xml() {
    let formats = [Format::Word, Format::PowerPoint, Format::Epub];
    let limits = Limits::default();
    let small = Limits {
        unpacked_bytes: 4096,
        ..limits
    };
    let payload = "x".repeat(1 << 20);
    let nested = format!("{}{}", "<x>".repeat(100_000), "</x>".repeat(100_000));
    for format in formats {
        let valid = simple(format, "<x/>");
        assert!(
            read(format, &valid, &limits).is_ok(),
            "fixture for {format:?}"
        );
        assert!(
            matches!(
                read(format, &valid[..valid.len() / 2], &limits),
                Err(DocumentError::Damaged { .. })
            ),
            "truncated ZIP: {format:?}"
        );
        let truncated = read(format, &simple(format, "<unclosed>"), &limits);
        match format {
            Format::Word => assert!(matches!(truncated, Err(DocumentError::Damaged { .. }))),
            Format::PowerPoint => unread(&truncated.unwrap(), &["slide 1"]),
            Format::Epub => unread(&truncated.unwrap(), &["chapter 1"]),
            _ => unreachable!(),
        }
        let mut wrong = valid;
        forge_unpacked_lengths(&mut wrong);
        assert!(
            matches!(
                read(format, &wrong, &limits),
                Err(DocumentError::Damaged { .. })
            ),
            "wrong length: {format:?}"
        );
        let bomb = simple(format, &payload);
        assert!(bomb.len() < 4096);
        assert_eq!(
            read(format, &bomb, &small),
            Err(DocumentError::UnpacksTooLarge { limit: 4096 })
        );
        assert!(
            matches!(
                read(format, &simple(format, &nested), &limits),
                Err(DocumentError::ReaderEnded { .. })
            ),
            "deep XML: {format:?}"
        );
    }
}

#[test]
fn package_readers_reject_reference_cycles() {
    let styles = format!(
        r#"<w:styles xmlns:w="{W}"><w:style w:type="paragraph" w:styleId="a"><w:basedOn w:val="b"/></w:style><w:style w:type="paragraph" w:styleId="b"><w:basedOn w:val="a"/></w:style></w:styles>"#
    );
    let word = office(
        Format::Word,
        R,
        &word_body(W, R, "<w:p/>"),
        &[("styles", &format!("{R}/styles"), "styles.xml", false)],
        &[("content/styles.xml", &styles)],
    );
    let ppt = office(
        Format::PowerPoint,
        R,
        &presentation(r#"<p:sldId r:id="again"/>"#),
        &[("again", &format!("{R}/slide"), "main.xml", false)],
        &[],
    );
    let epub = book(
        r#"<item id="one" href="book.opf" media-type="application/xhtml+xml"/>"#,
        SPINE,
        &[],
    );
    for (format, bytes, place) in [
        (Format::Word, word, "styles"),
        (Format::PowerPoint, ppt, "slide 1"),
        (Format::Epub, epub, "chapter 1"),
    ] {
        unread(&read(format, &bytes, &Limits::default()).unwrap(), &[place]);
    }
}

#[test]
fn package_reader_refuses_encryption_external_parts_and_custom_entities() {
    let mut encrypted = simple(Format::Word, "<w:p/>");
    for (signature, offset) in [(b"PK\x03\x04", 6), (b"PK\x01\x02", 8)] {
        for start in header_offsets(&encrypted, signature) {
            encrypted[start + offset] |= 1;
        }
    }
    let limits = Limits::default();
    assert_eq!(
        read(Format::Word, &encrypted, &limits),
        Err(DocumentError::Protected)
    );
    // Word before 2007 wrote compound files, too, so only the stream that
    // Office encrypts into tells a password apart from a wrong ending.
    let compound = |streams: &[&str]| {
        let mut file = cfb::CompoundFile::create(Cursor::new(Vec::new())).unwrap();
        for name in streams {
            file.create_stream(name).unwrap().write_all(b"x").unwrap();
        }
        file.into_inner().into_inner()
    };
    assert!(matches!(
        read(Format::Word, &compound(&["/WordDocument"]), &limits),
        Err(DocumentError::Damaged { .. })
    ));
    assert_eq!(
        read(
            Format::Word,
            &compound(&["/EncryptedPackage", "/EncryptionInfo"]),
            &limits
        ),
        Err(DocumentError::Protected)
    );
    let malicious = format!(
        r#"<!DOCTYPE w:document [<!ENTITY other SYSTEM "https://example.invalid/never">]>{}"#,
        word_body(
            W,
            R,
            "<w:p><w:r><w:t>before '&other;' after &amp; &#160;</w:t></w:r></w:p>"
        )
    );
    let text = read(
        Format::Word,
        &office(Format::Word, R, &malicious, &[], &[]),
        &limits,
    )
    .unwrap();
    assert_eq!(text.text, "before '' after & \u{a0}\n");
    let external = office(
        Format::PowerPoint,
        R,
        &presentation(r#"<p:sldId r:id="ext"/>"#),
        &[(
            "ext",
            &format!("{R}/slide"),
            "https://example.invalid/slide.xml",
            true,
        )],
        &[],
    );
    unread(
        &read(Format::PowerPoint, &external, &limits).unwrap(),
        &["slide 1"],
    );
}

#[test]
fn package_readers_mark_output_cut_at_the_line_limit() {
    let word = simple(Format::Word, "<w:p><w:r><w:t>start</w:t></w:r></w:p><w:p><w:r><w:t>This is more than will fit</w:t></w:r></w:p>");
    let result = read(
        Format::Word,
        &word,
        &Limits {
            text_bytes: 10,
            ..Limits::default()
        },
    )
    .unwrap();
    assert_eq!(result.text, "start\n");
    assert_eq!(result.gaps[0].kind, GapKind::TextCut);
}

#[test]
fn word_keeps_body_and_names_each_damaged_side_kind_once() {
    let doc = word_body(
        W,
        R,
        r#"<w:p/><w:p/>
        <w:p><w:pPr><w:numPr><w:numId w:val="7"/></w:numPr></w:pPr><w:r><w:t>Survives</w:t><w:commentReference w:id="1"/><w:footnoteReference w:id="1"/><w:endnoteReference w:id="2"/></w:r></w:p>
        <w:sectPr><w:headerReference r:id="missing"/><w:headerReference r:id="missing"/><w:footerReference r:id="footer"/></w:sectPr>"#,
    );
    let footer = format!(
        r#"<w:ftr xmlns:w="{W}"><w:p><w:r><w:t>Wrong declared type</w:t></w:r></w:p></w:ftr>"#
    );
    let bytes = office_with_types(
        Format::Word,
        R,
        &doc,
        &[
            ("missing", &format!("{R}/header"), "not-there.xml", false),
            ("footer", &format!("{R}/footer"), "footer.xml", false),
            ("comments", &format!("{R}/comments"), "broken.xml", false),
            (
                "numbering",
                &format!("{R}/numbering"),
                "also-missing.xml",
                false,
            ),
            ("foot-1", &format!("{R}/footnotes"), "foot-1.xml", false),
            ("foot-2", &format!("{R}/footnotes"), "foot-2.xml", false),
            ("endnotes", &format!("{R}/endnotes"), "bad-end.xml", false),
        ],
        &[
            ("content/footer.xml", &footer),
            ("content/broken.xml", "<broken>"),
            ("content/bad-end.xml", "<endnotes/>"),
        ],
        r#"<Override PartName="/content/footer.xml" ContentType="application/unknown"/>"#,
    );
    let text = read(Format::Word, &bytes, &Limits::default()).unwrap();
    assert_eq!(text.text, "Survives\n");
    unread(
        &text,
        &[
            "comments",
            "numbering",
            "header",
            "footer",
            "footnotes",
            "endnotes",
        ],
    );
}

#[test]
fn powerpoint_keeps_slide_order_despite_a_bad_slide_layout_and_notes() {
    let slide_three = slide(
        &format!(
            "{}{}",
            shape("Readable", 0, 0, ""),
            shape("42", 0, 1, r#"<p:ph type="sldNum"/>"#)
        ),
        false,
    );
    let slide_two = slide(&shape("Wrong format", 0, 0, ""), false);
    let links = rels(&[
        (
            "layout",
            &format!("{R}/slideLayout"),
            "bad-layout.xml",
            false,
        ),
        ("notes", &format!("{R}/notesSlide"), "missing.xml", false),
    ]);
    let bytes = office_with_types(
        Format::PowerPoint,
        R,
        &presentation(r#"<p:sldId r:id="gone"/><p:sldId r:id="wrong"/><p:sldId r:id="good"/>"#),
        &[
            ("gone", &format!("{R}/slide"), "absent.xml", false),
            ("wrong", &format!("{R}/slide"), "bad-type.xml", false),
            ("good", &format!("{R}/slide"), "present.xml", false),
        ],
        &[
            ("content/bad-type.xml", &slide_two),
            ("content/present.xml", &slide_three),
            ("content/_rels/present.xml.rels", &links),
            ("content/bad-layout.xml", "<truncated>"),
        ],
        r#"<Override PartName="/content/bad-type.xml" ContentType="application/unknown"/>"#,
    );
    let text = read(Format::PowerPoint, &bytes, &Limits::default()).unwrap();
    assert_eq!(text.text, "── slide 3 ──\nReadable\n");
    unread(&text, &["slide 1", "slide 2", "layout", "speaker notes"]);
}

#[test]
fn epub_skips_bad_navigation_and_chapters_and_reads_image_spine_items() {
    let manifest = format!(
        r#"{CHAPTER}<item id="nav" href="nav.xhtml" media-type="application/xhtml+xml" properties="nav"/>
        <item id="second" href="second.xhtml" media-type="application/xhtml+xml"/>
        <item id="picture" href="picture.jpeg" media-type="image/jpeg"/>
        <item id="fallback" href="second.jpeg" media-type="image/jpeg" fallback="description"/>
        <item id="description" href="description.xhtml" media-type="application/xhtml+xml"/>"#
    );
    let content = xhtml(
        r#"<h1>Good</h1><p>Be<span epub:type="pagebreak" title="10">10</span>fore</p>
        <nav hidden="hidden"><ol><li>Not visible</li></ol></nav><epub:switch><epub:case required-namespace="other">Do not duplicate</epub:case><epub:default>Fallback text</epub:default></epub:switch>"#,
    );
    let description = xhtml("<p>A picture of a crater</p>");
    let bytes = book(
        &manifest,
        r#"<spine><itemref idref="one"/><itemref idref="second"/><itemref idref="picture"/><itemref idref="fallback"/></spine>"#,
        &[
            ("txt/nav.xhtml", "<broken>"),
            ("txt/pages/moon rise.xhtml", "<broken>"),
            ("txt/second.xhtml", &content),
            ("txt/picture.jpeg", "pretend picture"),
            ("txt/description.xhtml", &description),
        ],
    );
    let text = read(Format::Epub, &bytes, &Limits::default()).unwrap();
    assert!(
        text.text
            .contains("── Good ──\n# Good\n\nBefore\n\nFallback text"),
        "{}",
        text.text
    );
    assert!(text.text.contains("── chapter 3 ──"));
    assert!(text.text.contains("A picture of a crater"));
    assert!(text
        .gaps
        .iter()
        .any(|gap| gap.kind == GapKind::Picture && gap.place.as_deref() == Some("chapter 3")));
    unread(&text, &["navigation", "chapter 1"]);
}

#[test]
fn epub_bitmap_spine_does_not_repeat_the_navigation_fallback() {
    let bytes = book(
        r#"<item id="nav" href="nav.xhtml" media-type="application/xhtml+xml" properties="nav"/>
            <item id="left" href="left.jpeg" media-type="image/jpeg" fallback="nav"/>
            <item id="right" href="right.jpeg" media-type="image/jpeg" fallback="nav"/>"#,
        r#"<spine><itemref idref="left"/><itemref idref="right"/><itemref idref="nav"/></spine>"#,
        &[
            (
                "txt/nav.xhtml",
                &xhtml(
                    r#"<nav epub:type="toc"><h1>Contents</h1><ol><li><a href="left.jpeg">Left<br/>page</a></li></ol></nav>"#,
                ),
            ),
            ("txt/left.jpeg", "pretend picture"),
            ("txt/right.jpeg", "pretend picture"),
        ],
    );
    let text = read(Format::Epub, &bytes, &Limits::default()).unwrap();
    assert_eq!(text.parts[0].label, "Left page");
    assert_eq!(
        text.parts[0].locator,
        Locator::Chapter {
            entry: "txt/left.jpeg".into()
        }
    );
    assert_eq!(text.parts[1].label, "chapter 2");
    assert_eq!(text.text.matches("# Contents").count(), 1);
    assert_eq!(
        text.gaps
            .iter()
            .filter(|gap| gap.kind == GapKind::Picture)
            .count(),
        2
    );
    unread(&text, &[]);
}
