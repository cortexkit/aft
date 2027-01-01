use std::io::{Cursor, Write};
use std::path::Path;

use aft_documents::{read, DocumentError, Format, GapKind, Limits, Locator, PartKind};
use zip::{write::SimpleFileOptions, CompressionMethod, ZipWriter};

const RELS: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";

fn zip(entries: &[(&str, &str)]) -> Vec<u8> {
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    for (name, value) in entries {
        zip.start_file(
            *name,
            SimpleFileOptions::default().compression_method(CompressionMethod::Deflated),
        )
        .unwrap();
        zip.write_all(value.as_bytes()).unwrap();
    }
    zip.finish().unwrap().into_inner()
}

fn xlsx(sheet: &str, epoch: bool, extra: &[(&str, &str)]) -> Vec<u8> {
    let book = format!(
        r#"<workbook xmlns:r="{RELS}"><workbookPr date1904="{}"/><sheets><sheet name="Budget" sheetId="1" r:id="tab" state="hidden"/></sheets></workbook>"#,
        u8::from(epoch)
    );
    let rels = format!(
        r#"<Relationships><Relationship Id="tab" Type="{RELS}/worksheet" Target="worksheets/sheet1.xml"/></Relationships>"#
    );
    let root = format!(
        r#"<Relationships><Relationship Id="book" Type="{RELS}/officeDocument" Target="xl/workbook.xml"/></Relationships>"#
    );
    let styles = r##"<styleSheet><numFmts count="2"><numFmt numFmtId="164" formatCode="#,##0.00 [$€-407]"/><numFmt numFmtId="165" formatCode="dd.mm.yyyy"/></numFmts><cellXfs count="4"><xf numFmtId="0"/><xf numFmtId="164"/><xf numFmtId="165"/><xf numFmtId="10"/></cellXfs></styleSheet>"##;
    let mut files = vec![
        ("_rels/.rels", root.as_str()),
        ("xl/workbook.xml", book.as_str()),
        ("xl/_rels/workbook.xml.rels", rels.as_str()),
        ("xl/worksheets/sheet1.xml", sheet),
        ("xl/styles.xml", styles),
    ];
    files.retain(|(path, _)| !extra.iter().any(|(override_path, _)| override_path == path));
    files.extend_from_slice(extra);
    zip(&files)
}

#[test]
fn document_xlsx_sparse_values_styles_notes_and_drawing_gaps() {
    let sheet = r#"<worksheet xmlns:r="r"><dimension ref="A1:XFD1048576"/><sheetData>
    <row r="2" hidden="1"><c r="B2" s="1"><v>1234.56</v></c><c r="D2" s="2"><v>46387</v></c></row>
    <row r="4"><c r="B4"><f>B2*B3</f><v>42</v></c><c r="D4" s="3"><v>0.12345</v></c></row>
    <row r="5"><c r="B5" t="b"><v>1</v></c><c r="D5" t="e"><v>#DIV/0!</v></c></row>
    <row r="6"><c r="B6" t="inlineStr"><is><t>Plan</t></is></c><c r="D6"><v>123</v></c></row>
    <row r="7"><c r="D7"><f>3+4</f></c></row>
    </sheetData><mergeCells><mergeCell ref="B6:D6"/></mergeCells><hyperlinks><hyperlink ref="B6" r:id="h"/></hyperlinks></worksheet>"#;
    let rels = format!(
        r#"<Relationships><Relationship Id="h" Type="{RELS}/hyperlink" Target="https://example.invalid/plan" TargetMode="External"/><Relationship Id="c" Type="{RELS}/comments" Target="../comments1.xml"/><Relationship Id="d" Type="{RELS}/drawing" Target="../drawings/drawing1.xml"/></Relationships>"#
    );
    let bytes = xlsx(
        sheet,
        false,
        &[
            ("xl/worksheets/_rels/sheet1.xml.rels", &rels),
            (
                "xl/comments1.xml",
                r#"<comments><commentList><comment ref="D7"><text><r><t>Made &amp; checked</t></r></text></comment></commentList></comments>"#,
            ),
            (
                "xl/drawings/drawing1.xml",
                "<drawing><pic/><chart/></drawing>",
            ),
        ],
    );
    let text = read(Format::Excel, &bytes, &Limits::default()).unwrap();
    assert_eq!(
        text.parts[0].locator,
        Locator::Sheet {
            name: "Budget".into(),
            first_row: 2,
            first_column: 2
        }
    );
    assert!(
        text.text
            .starts_with("── sheet Budget: B2:D7, hidden ──\n| Row | B | D |\n"),
        "{}",
        text.text
    );
    assert!(
        text.text.contains("| 2 | 1.234,56 € | 31.12.2026 |"),
        "{}",
        text.text
    );
    assert!(
        text.text.contains("| 4 | 42 (=B2*B3) | 12.35% |"),
        "{}",
        text.text
    );
    assert!(text.text.contains("TRUE | #DIV/0!"));
    assert!(text.text.contains("Plan (https://example.invalid/plan)"));
    assert!(text.text.contains("=3+4 [Comment: Made & checked]"));
    assert!(!text.text.contains("| 3 |"));
    assert!(!text.text.contains("| 123 |"));
    assert!(text.gaps.iter().any(|g| g.kind == GapKind::Chart));
    assert!(text.gaps.iter().any(|g| g.kind == GapKind::Picture));
}

#[test]
fn document_xlsx_epoch_and_streaming_row_cap() {
    let mut sheet = String::from("<worksheet><dimension ref=\"A1:A1048576\"/><sheetData><row r=\"1\"><c r=\"A1\" s=\"2\"><v>1</v></c></row>");
    for row in 2..=1_000_000 {
        sheet.push_str(&format!(
            "<row r=\"{row}\"><c r=\"A{row}\"><v>25</v></c></row>"
        ));
    }
    sheet.push_str("</sheetData></worksheet>");
    let bytes = xlsx(&sheet, true, &[]);
    let text = read(Format::Excel, &bytes, &Limits::default()).unwrap();
    assert!(text.text.contains("02.01.1904"), "{}", &text.text[..100]);
    assert!(text.text.contains("| 20000 | 25 |"));
    assert!(!text.text.contains("| 20001 |"));
    assert_eq!(
        text.gaps
            .iter()
            .find(|g| g.kind == GapKind::RowsLeftOut)
            .unwrap()
            .count,
        980_000
    );
}

#[test]
fn document_xlsx_bad_xml_zip_and_unpacked_budget() {
    let bytes = xlsx(
        "<worksheet><sheetData><row><c r=\"B1\"><v>2</v></c></row></sheetData></worksheet>",
        false,
        &[],
    );
    assert!(matches!(
        read(Format::Excel, &bytes[..bytes.len() / 2], &Limits::default()),
        Err(DocumentError::Damaged { .. })
    ));
    let deep = format!(
        "<worksheet>{}{}</worksheet>",
        "<deep>".repeat(100_000),
        "</deep>".repeat(100_000)
    );
    let bytes = xlsx(&deep, false, &[]);
    let deep = read(Format::Excel, &bytes, &Limits::default()).unwrap();
    assert!(deep.gaps.iter().any(|gap| gap.kind == GapKind::UnreadPart
        && gap.place.as_deref() == Some("xl/worksheets/sheet1.xml")));
    let bomb = "0".repeat(120_000);
    let bytes = xlsx(
        "<worksheet><sheetData/></worksheet>",
        false,
        &[("unused.bin", &bomb)],
    );
    assert!(bytes.len() < 5000);
    assert_eq!(
        read(
            Format::Excel,
            &bytes,
            &Limits {
                unpacked_bytes: 5000,
                ..Limits::default()
            }
        ),
        Err(DocumentError::UnpacksTooLarge { limit: 5000 })
    );
    let mut wrong_size = xlsx("<worksheet><sheetData/></worksheet>", false, &[]);
    let central = wrong_size
        .windows(b"xl/workbook.xml".len())
        .rposition(|name| name == b"xl/workbook.xml")
        .unwrap();
    let central = central - 46;
    wrong_size[central + 24..central + 28].copy_from_slice(&0u32.to_le_bytes());
    assert!(matches!(
        read(Format::Excel, &wrong_size, &Limits::default()),
        Err(DocumentError::Damaged { .. })
    ));
    let rels = format!(
        r#"<Relationships><Relationship Id="cycle" Type="{RELS}/drawing" Target="sheet1.xml"/></Relationships>"#
    );
    let cycle = xlsx(
        "<worksheet><sheetData/></worksheet>",
        false,
        &[("xl/worksheets/_rels/sheet1.xml.rels", &rels)],
    );
    let cycle = read(Format::Excel, &cycle, &Limits::default()).unwrap();
    assert!(cycle.gaps.iter().any(|gap| gap.kind == GapKind::UnreadPart
        && gap.place.as_deref() == Some("xl/worksheets/_rels/sheet1.xml.rels")));
}

#[test]
fn document_xlsx_partial_workbook_keeps_cells_when_optional_parts_break() {
    let book = format!(
        r#"<workbook xmlns:r="{RELS}"><sheets><sheet name="Readable" r:id="tab"/><sheet name="Broken" r:id="broken" state="hidden"/><sheet name="Unlinked"/></sheets></workbook>"#
    );
    let rels = format!(
        r#"<Relationships><Relationship Id="tab" Type="{RELS}/worksheet" Target="worksheets/sheet1.xml"/><Relationship Id="broken" Type="{RELS}/worksheet" Target="worksheets/sheet2.xml"/></Relationships>"#
    );
    let sides = format!(
        r#"<Relationships><Relationship Id="comment" Type="{RELS}/comments" Target="../missing-comment.xml"/><Relationship Id="drawing" Type="{RELS}/drawing" Target="../bad-drawing.xml"/></Relationships>"#
    );
    let sheet = r#"<worksheet xmlns:r="r"><sheetData><row r="1"><c r="A1" s="1"><v>1234.56</v></c></row></sheetData><hyperlinks><hyperlink ref="A1" r:id="missing"/></hyperlinks></worksheet>"#;
    let book = xlsx(
        sheet,
        false,
        &[
            ("xl/workbook.xml", &book),
            ("xl/_rels/workbook.xml.rels", &rels),
            ("xl/worksheets/_rels/sheet1.xml.rels", &sides),
            ("xl/worksheets/sheet2.xml", "<worksheet><sheetData>"),
            ("xl/styles.xml", "<styleSheet><broken>"),
            ("xl/bad-drawing.xml", "<drawing><pic>"),
        ],
    );
    let result = read(Format::Excel, &book, &Limits::default()).unwrap();
    assert_eq!(
        result
            .parts
            .iter()
            .map(|part| part.label.as_str())
            .collect::<Vec<_>>(),
        ["Readable", "Broken", "Unlinked"]
    );
    assert!(result.text.contains("| 1 | 1234.56 |"), "{}", result.text);
    assert!(result
        .text
        .contains("── sheet Broken: unreadable, hidden ──"));
    for path in [
        "xl/styles.xml",
        "xl/missing-comment.xml",
        "xl/bad-drawing.xml",
        "xl/worksheets/_rels/sheet1.xml.rels",
        "xl/worksheets/sheet2.xml",
        "Unlinked",
    ] {
        assert!(
            result
                .gaps
                .iter()
                .any(|gap| gap.kind == GapKind::UnreadPart && gap.place.as_deref() == Some(path)),
            "{path}: {:?}",
            result.gaps
        );
    }
}

#[test]
fn document_xlsx_vendor_paths_and_one_invalid_cell_keep_later_cells() {
    let root = format!(
        r#"<Relationships><Relationship Id="book" Type="{RELS}/officeDocument" Target="xl\workbook.xml"/></Relationships>"#
    );
    let workbook = format!(
        r#"<workbook xmlns:r="{RELS}"><sheets><sheet name="Workshop" r:id="tab"/></sheets></workbook>"#
    );
    let rels = format!(
        r#"<Relationships><Relationship Id="tab" Type="{RELS}/worksheet" Target="worksheets\sheet1.xml"/></Relationships>"#
    );
    let bytes = zip(&[
        (r"_rels\.rels", &root),
        (r"xl\workbook.xml", &workbook),
        (r"xl\_rels\workbook.xml.rels", &rels),
        (
            r"xl\worksheets\sheet1.xml",
            r#"<worksheet><sheetData><row r="1"><c r="1"><v>1</v></c><c r="B1"><v>13</v></c></row></sheetData></worksheet>"#,
        ),
    ]);
    let result = read(Format::Excel, &bytes, &Limits::default()).unwrap();
    assert!(result.text.contains("| 1 | 13 |"), "{}", result.text);
    assert!(result.gaps.iter().any(|gap| gap.kind == GapKind::UnreadPart
        && gap.place.as_deref() == Some("xl/worksheets/sheet1.xml")));
}

#[test]
fn document_xlsx_rejects_ambiguous_package_paths() {
    let markup = "<workbook><sheets/></workbook>";
    let bytes = zip(&[("xl/workbook.xml", markup), (r"xl\workbook.xml", markup)]);
    assert!(matches!(
        read(Format::Excel, &bytes, &Limits::default()),
        Err(DocumentError::Damaged { .. })
    ));
    // Patch both local and central entry names, since the ZIP writer refuses
    // to create an archive with exactly duplicate names.
    let mut duplicates = zip(&[("xl/workbook.xml", markup), ("xl/fakebook.xml", markup)]);
    let entries: Vec<_> = duplicates
        .windows(15)
        .enumerate()
        .filter_map(|(offset, name)| (name == b"xl/fakebook.xml").then_some(offset))
        .collect();
    assert_eq!(entries.len(), 2);
    for offset in entries {
        duplicates[offset..offset + 15].copy_from_slice(b"xl/workbook.xml");
    }
    assert!(matches!(
        read(Format::Excel, &duplicates, &Limits::default()),
        Err(DocumentError::Damaged { .. })
    ));
}

#[test]
fn document_excel_recognizes_raw_early_biff_without_calling_it_corrupt() {
    let raw = [0x09, 0x02, 0x06, 0x00, 0, 0, 0x10, 0, 0, 0, 0x0a, 0, 0, 0];
    assert_eq!(
        Format::detect(Path::new("Workshop.xls"), &raw),
        Some(Format::OldExcel)
    );
    assert_eq!(
        read(Format::OldExcel, &raw, &Limits::default()),
        Err(DocumentError::NotSupported)
    );
}

#[test]
fn document_encrypted_office_detects_and_checks_the_compound_directory() {
    let mut file = cfb::CompoundFile::create(Cursor::new(Vec::new())).unwrap();
    file.create_stream("/EncryptedPackage")
        .unwrap()
        .write_all(b"synthetic payload")
        .unwrap();
    let bytes = file.into_inner().into_inner();
    for (ext, format) in [
        ("xlsx", Format::Excel),
        ("docx", Format::Word),
        ("pptx", Format::PowerPoint),
    ] {
        assert_eq!(
            Format::detect(Path::new(&format!("Locked.{ext}")), &bytes[..1024]),
            Some(format)
        );
        assert_eq!(
            read(format, &bytes, &Limits::default()),
            Err(DocumentError::Protected)
        );
    }
    assert!(matches!(
        read(Format::Excel, &bytes[..512], &Limits::default()),
        Err(DocumentError::Damaged { .. })
    ));
}

#[test]
fn document_mail_mime_charsets_plain_over_html_and_attached_message() {
    let raw = concat!(
        "From: =?UTF-8?B?TWFkZS11cA==?= <sender@example.invalid>\r\n",
        "To: recipient@example.invalid\r\nCc: copy@example.invalid\r\n",
        "Date: Fri, 1 Jan 2027 10:11:12 -0330 (example)\r\nSubject: A sample\r\n",
        "MIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=outer\r\n\r\n",
        "--outer\r\nContent-Type: multipart/alternative; boundary=inner\r\n\r\n",
        "--inner\r\nContent-Type: text/plain; charset=windows-1252\r\n",
        "Content-Transfer-Encoding: quoted-printable\r\n\r\ncaf=E9\r\n> a quote\r\n",
        "--inner\r\nContent-Type: text/html\r\n\r\n<p>Different representation</p>\r\n--inner--\r\n",
        "--outer\r\nContent-Type: application/octet-stream\r\nContent-Disposition: attachment; filename=sample.bin\r\n",
        "Content-Transfer-Encoding: base64\r\n\r\nYWJj\r\n",
        "--outer\r\nContent-Type: message/rfc822\r\n\r\nSubject: Inside\r\n\r\nInner text\r\n--outer--\r\n",
    );
    let result = read(Format::Email, raw.as_bytes(), &Limits::default()).unwrap();
    assert!(
        result
            .text
            .contains("From: Made-up <sender@example.invalid>"),
        "{}",
        result.text
    );
    assert!(result
        .text
        .contains("Date: Fri, 1 Jan 2027 10:11:12 -0330 (example)"));
    assert!(result.text.contains("café\n> a quote"));
    assert!(!result.text.contains("Different representation"));
    assert!(result
        .text
        .contains("sample.bin (application/octet-stream, 3 bytes)"));
    assert!(result.text.contains("Subject: Inside\n\nInner text"));
    assert_eq!(
        result
            .gaps
            .iter()
            .find(|g| g.kind == GapKind::Attachment)
            .unwrap()
            .count,
        1
    );
    assert_eq!(
        result.parts[1].locator,
        Locator::Message {
            offset: raw.find("Subject: Inside").unwrap() as u64
        }
    );
}

#[test]
fn document_mail_mixed_related_and_signed_bodies_in_wire_order() {
    let raw = concat!(
        "Subject: Dispatch\r\nMIME-Version: 1.0\r\nContent-Type: multipart/signed; boundary=signed; protocol=application/pgp-signature\r\n\r\n",
        "--signed\r\nContent-Type: multipart/mixed; boundary=mixed\r\n\r\n",
        "--mixed\r\nContent-Type: text/plain\r\n\r\nNotes below.\r\n",
        "--mixed\r\nContent-Type: multipart/alternative; boundary=first\r\n\r\n",
        "--first\r\nContent-Type: text/html\r\n\r\n<p>Duplicate notes.</p>\r\n",
        "--first\r\nContent-Type: text/plain\r\n\r\nPreferred notes.\r\n--first--\r\n",
        "--mixed\r\nContent-Type: multipart/related; boundary=related\r\n\r\n",
        "--related\r\nContent-Type: multipart/alternative; boundary=second\r\n\r\n",
        "--second\r\nContent-Type: text/plain\r\n\r\n\r\n",
        "--second\r\nContent-Type: text/html\r\n\r\n<p>Remaining balance: 200.</p>\r\n--second--\r\n",
        "--related\r\nContent-Type: text/plain\r\n\r\nRelated instructions.\r\n--related--\r\n",
        "--mixed\r\nContent-Type: text/html\r\nContent-Transfer-Encoding: base64\r\n\r\n%%%%\r\n",
        "--mixed\r\nContent-Type: message/rfc822\r\n\r\nSubject: Forwarded\r\n\r\nEnclosed instructions.\r\n",
        "--mixed\r\nContent-Type: text/plain\r\n\r\nFinal note.\r\n--mixed--\r\n",
        "--signed\r\nContent-Type: application/pgp-signature\r\n\r\nSignature data\r\n--signed--\r\n",
    );
    let result = read(Format::Email, raw.as_bytes(), &Limits::default()).unwrap();
    let lines = result.text.lines().collect::<Vec<_>>();
    let mut previous = 0;
    for expected in [
        "Notes below.",
        "Preferred notes.",
        "Remaining balance: 200.",
        "Related instructions.",
        "Final note.",
        "Enclosed instructions.",
    ] {
        let line = lines.iter().position(|line| *line == expected);
        assert!(
            line.is_some_and(|line| line > previous),
            "{expected}: {result:?}"
        );
        previous = line.unwrap();
    }
    assert!(!result.text.contains("Duplicate notes."), "{result:?}");
    assert!(!result.text.contains("Signature data"), "{result:?}");
    assert!(
        result.gaps.iter().any(|gap| gap.kind == GapKind::UnreadPart
            && gap
                .place
                .as_deref()
                .is_some_and(|place| place.contains("text/html"))),
        "{result:?}"
    );
    assert_eq!(
        result.parts[1].locator,
        Locator::Message {
            offset: raw.find("Subject: Forwarded").unwrap() as u64,
        }
    );
}

#[test]
fn document_mail_shows_an_invitations_page_instead_of_its_calendar_data() {
    let raw = concat!(
        "Subject: Planning\r\nMIME-Version: 1.0\r\n",
        "Content-Type: multipart/alternative; boundary=invite\r\n\r\n",
        "--invite\r\nContent-Type: text/calendar; method=REQUEST\r\n\r\n",
        "BEGIN:VCALENDAR\r\nEND:VCALENDAR\r\n",
        "--invite\r\nContent-Type: text/html\r\n\r\n<p>See you on Monday.</p>\r\n--invite--\r\n",
    );
    let text = read(Format::Email, raw.as_bytes(), &Limits::default())
        .unwrap()
        .text;
    assert!(text.contains("See you on Monday."), "{text}");
    assert!(!text.contains("VCALENDAR"), "{text}");
}

#[test]
fn document_mail_html_no_fetch_markdown_and_deep_nesting() {
    let raw = format!(
        "Subject: HTML\nContent-Type: text/html; charset=UTF-8\n\n{}\
        <h2>Fiction &amp; examples</h2><p><a href='https://example.invalid/a'>Link</a></p>\
        <script>if (3 < 4) hidden();</script><style>.secret {{ color: red }}</style>\
        <img src='https://example.invalid/image'><table><tr><th>A<th>B<tr><td>a|b<td>2</table>",
        "<span>".repeat(100_000)
    );
    let result = read(Format::Email, raw.as_bytes(), &Limits::default()).unwrap();
    assert!(
        result.text.contains("## Fiction & examples"),
        "{}",
        result.text
    );
    assert!(result.text.contains("Link (https://example.invalid/a)"));
    assert!(
        result
            .text
            .contains("| A | B |\n| --- | --- |\n| a\\|b | 2 |"),
        "{}",
        result.text
    );
    assert!(!result.text.contains("image"));
    assert!(!result.text.contains("hidden()"));
    assert!(!result.text.contains("secret"));
}

#[test]
fn document_mail_mbox_offsets_unquote_limits_and_encryption() {
    let first = "From initial Fri Jan 1 08:00:00 2027\nFrom: a@example.invalid\nDate: as written\nSubject: First\n\n>From behind the mail escape\n>>From already quoted\n\n";
    let second =
        "From second Fri Jan 1 09:00:00 2027\nFrom: b@example.invalid\nSubject: Second\n\nNext\n";
    let bytes = format!("{first}{second}");
    let result = read(Format::Mailbox, bytes.as_bytes(), &Limits::default()).unwrap();
    assert_eq!(result.parts.len(), 2);
    assert_eq!(result.parts[1].label, "message 2");
    assert_eq!(result.parts[1].kind, PartKind::Message);
    assert_eq!(
        result.parts[1].locator,
        Locator::Message {
            offset: first.len() as u64
        }
    );
    assert!(result
        .text
        .contains("message 1: as written — a@example.invalid — First"));
    assert!(result
        .text
        .contains("From behind the mail escape\n>From already quoted\n"));
    let cut = read(
        Format::Mailbox,
        bytes.as_bytes(),
        &Limits {
            unpacked_bytes: first.split_once('\n').unwrap().1.len() as u64 * 3,
            ..Limits::default()
        },
    )
    .unwrap();
    assert_eq!(cut.parts.len(), 1);
    assert!(cut.text.contains("From behind the mail escape"));
    assert!(!cut.text.contains("Second"));
    assert!(cut.gaps.iter().any(|gap| gap.kind == GapKind::TextCut));
    for raw in [
        "Content-Type: application/pkcs7-mime; smime-type=enveloped-data\n\nabc",
        "Subject: Hidden\n\n-----BEGIN PGP MESSAGE-----\nabc",
    ] {
        assert_eq!(
            read(Format::Email, raw.as_bytes(), &Limits::default()),
            Err(DocumentError::Protected)
        );
    }
    let signed = b"Content-Type: multipart/signed; boundary=boundary\n\n--boundary\nContent-Type: text/plain\n\nReadable\n--boundary\nContent-Type: application/pgp-signature\n\nexample\n--boundary--";
    assert!(read(Format::Email, signed, &Limits::default())
        .unwrap()
        .text
        .contains("Readable"));
    assert!(read(Format::Email, b"\x00\x00", &Limits::default()).is_err());
}

#[test]
fn document_mail_mbox_envelopes_need_a_blank_line_and_headers() {
    let first = concat!(
        "From first Fri Jan 1 08:00:00 2027\r\nSubject: First\r\n\r\n",
        "This is body text.\r\nFrom a line inside a paragraph\r\nX-Body: still body\r\n\r\n",
        "From the beginning, the explanation was readable.\r\nNo header follows.\r\n\r\n",
    );
    let second = concat!(
        "From second Fri Jan 1 09:00:00 2027\r\n",
        ">From quoted envelope preamble\r\nSubject: Second\r\n\r\nNext body text.\r\n"
    );
    let bytes = format!("{first}{second}");
    let result = read(Format::Mailbox, bytes.as_bytes(), &Limits::default()).unwrap();
    assert_eq!(result.parts.len(), 2);
    assert_eq!(
        result.parts[1].locator,
        Locator::Message {
            offset: first.len() as u64
        }
    );
    assert!(result
        .text
        .contains("From a line inside a paragraph\nX-Body: still body"));
    assert!(result
        .text
        .contains("From the beginning, the explanation was readable."));
    assert!(result.text.contains("Subject: Second\n\nNext body text."));
    assert!(!result.text.contains("quoted envelope preamble"));
}

#[test]
fn document_mail_mbox_keeps_readable_messages_around_a_bad_message() {
    let first = "From first Fri Jan 1 08:00:00 2027\nSubject: Before\n\nThe first text.\n\n";
    let bad = format!(
        "From middle Fri Jan 1 09:00:00 2027\n{}",
        "Content-Type: message/rfc822\n\n".repeat(257)
    );
    let last = "From last Fri Jan 1 10:00:00 2027\nSubject: After\n\nThe last text.\n";
    let bytes = format!("{first}{bad}{last}");
    let result = read(Format::Mailbox, bytes.as_bytes(), &Limits::default()).unwrap();
    assert_eq!(
        result
            .parts
            .iter()
            .map(|part| part.label.as_str())
            .collect::<Vec<_>>(),
        ["message 1", "message 3"]
    );
    assert_eq!(
        result.parts[1].locator,
        Locator::Message {
            offset: (first.len() + bad.len()) as u64
        }
    );
    assert!(result.text.contains("The first text."));
    assert!(result.text.contains("The last text."));
    assert!(result
        .gaps
        .iter()
        .any(|gap| gap.kind == GapKind::UnreadPart && gap.place.as_deref() == Some("message 2")));
    assert!(matches!(
        read(Format::Mailbox, bad.as_bytes(), &Limits::default()),
        Err(DocumentError::Damaged { .. })
    ));
}

#[test]
fn document_ods_keeps_inline_breaks_and_paragraph_boundaries_inside_a_cell() {
    let bytes = zip(&[
        ("mimetype", "application/vnd.oasis.opendocument.spreadsheet"),
        (
            "META-INF/manifest.xml",
            r#"<manifest:manifest xmlns:manifest="urn:oasis:names:tc:opendocument:xmlns:manifest:1.0"/>"#,
        ),
        (
            "content.xml",
            r#"<office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0" xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0"><office:body><office:spreadsheet><table:table table:name="Test"><table:table-row><table:table-cell office:value-type="string"><text:p>One<text:line-break/>Two</text:p><text:p>Three</text:p></table:table-cell></table:table-row></table:table></office:spreadsheet></office:body></office:document-content>"#,
        ),
    ]);
    let text = read(Format::OpenSheet, &bytes, &Limits::default()).unwrap();
    assert!(
        text.text.contains("| 1 | One<br>Two<br>Three |"),
        "{}",
        text.text
    );
}

#[test]
fn document_ods_dense_repeat_preflight_ignores_blank_tail() {
    let content = |cell: &str| {
        format!(
            r#"<office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0" xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0"><office:body><office:spreadsheet><table:table table:name="Test"><table:table-row><table:table-cell office:value-type="string"><text:p>Visible</text:p></table:table-cell></table:table-row><table:table-row table:number-rows-repeated="1048575">{cell}</table:table-row></table:table></office:spreadsheet></office:body></office:document-content>"#
        )
    };
    let ods = |content: &str| {
        zip(&[
            ("mimetype", "application/vnd.oasis.opendocument.spreadsheet"),
            (
                "META-INF/manifest.xml",
                r#"<manifest:manifest xmlns:manifest="urn:oasis:names:tc:opendocument:xmlns:manifest:1.0"/>"#,
            ),
            ("content.xml", content),
        ])
    };
    let ordinary = ods(&content(
        r#"<table:table-cell table:number-columns-repeated="16384"/>"#,
    ));
    let document = read(Format::OpenSheet, &ordinary, &Limits::default()).unwrap();
    assert!(
        document.text.contains("| 1 | Visible |"),
        "{}",
        document.text
    );
    let bomb = ods(&content(
        r#"<table:table-cell table:number-columns-repeated="16384" office:value-type="float" office:value="1"/>"#,
    ));
    assert!(matches!(
        read(Format::OpenSheet, &bomb, &Limits::default()),
        Err(DocumentError::UnpacksTooLarge { .. })
    ));
    assert!(matches!(
        read(
            Format::OpenSheet,
            &ordinary[..ordinary.len() / 2],
            &Limits::default()
        ),
        Err(DocumentError::Damaged { .. })
    ));
}

#[test]
fn document_mail_mime_structure_is_bounded_even_without_a_body() {
    let raw = "Content-Type: message/rfc822\r\n\r\n".repeat(100_000);
    assert!(matches!(
        read(Format::Email, raw.as_bytes(), &Limits::default()),
        Err(DocumentError::Damaged { .. })
    ));
    let raw = format!(
        "Content-Type: message/rfc822\r\nContent-Transfer-Encoding: quoted-printable\r\n\r\n{}",
        "=43ontent-Type: message/rfc822\r\n\r\n".repeat(100_000)
    );
    assert!(matches!(
        read(Format::Email, raw.as_bytes(), &Limits::default()),
        Err(DocumentError::Damaged { .. })
    ));
}

#[test]
fn document_mail_accepts_an_exported_unix_envelope_and_empty_header_section() {
    let exported = b"From invented Sat Jan 1 08:00:00 2027\r\nFrom: sample@example.invalid\r\nSubject: Notice\r\n\r\nBody line\r\n";
    assert_eq!(
        Format::detect(Path::new("notice.eml"), exported),
        Some(Format::Email)
    );
    let document = read(Format::Email, exported, &Limits::default()).unwrap();
    assert!(!document.text.contains("invented"));
    assert!(document.text.contains("Subject: Notice\n\nBody line"));
    let headerless = read(
        Format::Email,
        b"\r\nA message with no headers.\r\n",
        &Limits::default(),
    )
    .unwrap();
    assert!(headerless.text.contains("A message with no headers."));
}

#[test]
fn document_xls_keeps_a_break_inside_a_cell() {
    // Replace one byte of an existing BIFF string without changing the
    // string length, record lengths or workbook stream offsets.
    let mut bytes = include_bytes!("files/calc.xls").to_vec();
    let at = bytes
        .windows(b"One merged cell".len())
        .position(|s| s == b"One merged cell")
        .unwrap();
    bytes[at + b"One".len()] = b'\n';
    let document = read(Format::OldExcel, &bytes, &Limits::default()).unwrap();
    assert!(
        document.text.contains("One<br>merged cell"),
        "{}",
        document.text
    );
}

#[test]
fn document_libreoffice_legacy_workbooks_keep_order_languages_and_display() {
    for (format, bytes) in [
        (
            Format::OpenSheet,
            include_bytes!("files/calc.ods").as_slice(),
        ),
        (
            Format::OldExcel,
            include_bytes!("files/calc.xls").as_slice(),
        ),
    ] {
        let result = read(format, bytes, &Limits::default())
            .unwrap_or_else(|error| panic!("{format:?}: {error:?}"));
        let labels: Vec<_> = result
            .parts
            .iter()
            .map(|part| part.label.as_str())
            .collect();
        assert_eq!(labels, ["Budget", "Languages", "Hidden"], "{format:?}");
        assert!(
            result.text.contains("── sheet Budget: A1:D4 ──"),
            "{format:?}: {}",
            result.text
        );
        assert!(
            result.text.contains("── sheet Hidden: A1, hidden ──"),
            "{format:?}: {}",
            result.text
        );
        for expected in [
            "1.234,56 €",
            "31.12.2026",
            "12.5%",
            "One merged cell",
            "Fictional estimate only.",
            "https://example.invalid/fixture",
            "İstanbul ışık",
            "Καλημέρα κόσμε",
        ] {
            assert!(
                result.text.contains(expected),
                "{format:?}: missing {expected:?}\n{}",
                result.text
            );
        }
        assert!(result.text.contains("(="), "{format:?}: {}", result.text);
        assert!(matches!(
            read(format, &bytes[..bytes.len() / 2], &Limits::default()),
            Err(DocumentError::Damaged { .. })
        ));
    }
}
