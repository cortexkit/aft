use super::{rules::edit_value, *};

#[test]
fn excel_edit_keeps_simple_rich_runs_and_never_rewrites_the_shared_list() {
    let runs =
        "<r><rPr><b/></rPr><t>Warm</t></r><r><rPr><i/></rPr><t xml:space='preserve'> blue</t></r>";
    let shared = format!("<sst xmlns='{NS}' count='1' uniqueCount='1'><si>{runs}</si></sst>");
    let data = "<sheetData><row r='1'><c r='A1' t='s'><v>0</v></c></row></sheetData>";
    let bytes = workbook(
        &[("Art", data)],
        "",
        &[("xl/sharedStrings.xml", "sharedStrings", &shared)],
    );
    let partial = edit_value(&bytes, "Warm blue", "Light blue").unwrap();
    assert_eq!(part(&partial.bytes, "xl/sharedStrings.xml"), shared);
    let xml = part(&partial.bytes, SHEET);
    assert!(xml.contains("<rPr><b/></rPr><t xml:space=\"preserve\">Light</t>"));
    assert!(xml.contains("<rPr><i/></rPr><t xml:space=\"preserve\"> blue</t>"));
    let whole = edit_value(&bytes, "Warm blue", "Finished").unwrap();
    assert!(!part(&whole.bytes, SHEET).contains("<rPr>"));
    assert_eq!(
        edit_value(&bytes, "Warm blue", "Wax glue").unwrap_err(),
        EditRefusal::RichCell
    );

    let data = format!(
        "<sheetData><row r='1'><c r='A1' t='inlineStr'><is>{runs}</is></c></row></sheetData>"
    );
    let bytes = workbook(&[("Art", &data)], "", &[]);
    let partial = edit_value(&bytes, "Warm blue", "Dark blue").unwrap();
    assert!(
        part(&partial.bytes, SHEET).contains("<rPr><b/></rPr><t xml:space=\"preserve\">Dark</t>")
    );
}

#[test]
fn excel_edit_leaves_every_other_package_record_and_sheet_feature_unchanged() {
    let svg = "<svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 1 1'><rect width='1' height='1'/></svg>";
    let drawing = "<xdr:wsDr xmlns:xdr='http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing' xmlns:c='http://schemas.openxmlformats.org/drawingml/2006/chart' xmlns:r='http://schemas.openxmlformats.org/officeDocument/2006/relationships'><xdr:absoluteAnchor><xdr:pic/><xdr:graphicFrame><c:chart r:id='chart'/></xdr:graphicFrame></xdr:absoluteAnchor></xdr:wsDr>";
    let drawing_rels = relationship_part(&format!(
        "{}{}",
        relationship("chart", "chart", "../charts/chart1.xml"),
        relationship("picture", "image", "../media/picture.svg")
    ));
    let chart = "<c:chartSpace xmlns:c='http://schemas.openxmlformats.org/drawingml/2006/chart'><c:chart><c:plotArea><c:layout/><c:barChart><c:barDir val='col'/></c:barChart></c:plotArea></c:chart></c:chartSpace>";
    let comments = format!("<comments xmlns='{NS}'><authors><author>Kit</author></authors><commentList><comment ref='A1' authorId='0'><text><t>Keep this note</t></text></comment></commentList></comments>");
    let extras = "<conditionalFormatting sqref='A1'><cfRule type='expression' priority='1'><formula>A1&gt;0</formula></cfRule></conditionalFormatting><dataValidations count='1'><dataValidation type='whole' sqref='A1'><formula1>0</formula1><formula2>10</formula2></dataValidation></dataValidations><drawing r:id='drawing'/>";
    let sheet = format!("<sheetData><row r='1'><c r='A1'><v>5</v></c></row></sheetData>{extras}");
    let sheet_rels = relationship_part(&format!(
        "{}{}",
        relationship("drawing", "drawing", "../drawings/drawing1.xml"),
        relationship("comment", "comments", "../comments.xml")
    ));
    let parts = [
        ("xl/drawings/drawing1.xml", "", drawing),
        ("xl/drawings/_rels/drawing1.xml.rels", "", &drawing_rels),
        ("xl/charts/chart1.xml", "", chart),
        ("xl/media/picture.svg", "", svg),
        ("xl/comments.xml", "", &comments),
        ("xl/worksheets/_rels/sheet1.xml.rels", "", &sheet_rels),
        ("xl/vbaProject.bin", "vbaProject", "made-up macro bytes"),
    ];
    let bytes = workbook(&[("Budget", &sheet)], "", &parts);
    let edited = edit_value(
        &bytes,
        "5 [Comment: Keep this note]",
        "8 [Comment: Keep this note]",
    )
    .unwrap();
    assert!(part(&edited.bytes, SHEET).ends_with(&format!("{extras}</worksheet>")));
    let zip = ZipArchive::new(Cursor::new(&bytes)).unwrap();
    for path in zip
        .file_names()
        .map(|name| name.unwrap())
        .filter(|path| path.as_ref() != SHEET)
    {
        assert_eq!(
            local_record(&bytes, &path),
            local_record(&edited.bytes, &path),
            "{path}"
        );
    }
    assert_eq!(
        edit_value(&bytes, "Keep this note", "Alter the note").unwrap_err(),
        EditRefusal::Comment
    );
    for sign in ["_xmlsignatures/sig1.xml", "xl/vbaProjectSignatureV3.bin"] {
        let contents = if sign.ends_with(".xml") {
            "<signature/>"
        } else {
            "signature"
        };
        let signed = workbook(
            &[("Budget", &sheet)],
            "",
            &[parts.as_slice(), &[(sign, "", contents)]].concat(),
        );
        assert_eq!(
            edit_value(&signed, "5 [Comment", "8 [Comment").unwrap_err(),
            EditRefusal::Signed
        );
    }
}

fn local_record<'a>(bytes: &'a [u8], path: &str) -> &'a [u8] {
    let mut zip = ZipArchive::new(Cursor::new(bytes)).unwrap();
    let file = zip.by_name(path).unwrap();
    &bytes[file.header_start() as usize
        ..(file.data_start().unwrap() + file.compressed_size()) as usize]
}

#[test]
fn excel_edit_property_reversible_cells_match_the_requested_values() {
    let mut seed = 193u32;
    for _ in 0..64 {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let which = seed as usize % 3;
        let mut rows = Vec::new();
        let original = [
            f64::from(seed % 101 + 1),
            f64::from(seed % 131 + 1),
            f64::from(seed % 149 + 1),
        ];
        for (index, value) in original.into_iter().enumerate() {
            let row = index + 1;
            rows.push(format!("<row r='{row}'><c r='A{row}'><v>{value}</v></c><c r='C{row}' t='inlineStr'><is><t>Row {row}</t></is></c></row>"));
        }
        let sheet = format!("<sheetData>{}</sheetData>", rows.concat());
        let bytes = workbook(&[("Generated 1", &sheet), ("Generated 2", &sheet)], "", &[]);
        let row = which + 1;
        let old = format!("| {row} | {} |", original[which]);
        let candidate = match seed % 4 {
            0 => "-0.125",
            1 => "TRUE",
            2 => "Text with accents é",
            _ => "=1+2",
        };
        let new = format!("| {row} | {candidate} |");
        let edited = edit_value(&bytes, &old, &new).unwrap();
        assert!(edited.text.text.contains(&new));
        let reversed = edit_value(&edited.bytes, &new, &old).unwrap();
        let limits = Limits::default();
        let book = Book::read(&mut Package::open(&bytes, &limits).unwrap()).unwrap();
        for (before, after) in proof::read(&bytes, &book, false)
            .unwrap()
            .iter()
            .zip(proof::read(&reversed.bytes, &book, false).unwrap())
        {
            before.compare(&after).unwrap();
        }
    }
}

#[test]
fn excel_edit_refuses_damaged_and_limited_workbooks() {
    let start = std::time::Instant::now();
    let empty = EditRequest::new("", "changed");
    assert_eq!(
        crate::edit::run(
            Format::Excel,
            b"PK broken".to_vec(),
            empty,
            &Limits::default()
        )
        .unwrap_err(),
        EditRefusal::Damaged
    );
    let body = format!(
        "<sheetData><row r='1'>{}</row></sheetData>",
        (0..=crate::readers::sheets::MAX_COLS)
            .map(|col| format!("<c r='{}'><v>1</v></c>", address((0, col as u32))))
            .collect::<String>()
    );
    let bytes = workbook(&[("At the limit", &body)], "", &[]);
    let text = crate::read(Format::Excel, &bytes, &Limits::default()).unwrap();
    assert_eq!(
        EditRefusal::from_sheet_preview(&text),
        Some(EditRefusal::SheetPreviewColumns)
    );
    assert!(text
        .gaps
        .iter()
        .any(|gap| gap.kind == crate::GapKind::ColumnsLeftOut && gap.count == 1));
    assert_eq!(
        edit_value(&bytes, "| 1 | 1 |", "| 1 | 6 |").unwrap_err(),
        EditRefusal::OutsideSheetPreview
    );
    let limits = Limits {
        unpacked_bytes: 32,
        ..Limits::default()
    };
    assert_eq!(
        crate::edit::run(Format::Excel, bytes, empty, &limits).unwrap_err(),
        EditRefusal::Limit
    );
    assert!(start.elapsed() < std::time::Duration::from_secs(5));
}

#[test]
fn excel_edit_notes_fit_ten_lines_with_recalculation() {
    let data: String = (0..12)
        .map(|col| format!("<c r='{}'><v>1</v></c>", address((0, col))))
        .collect();
    let sheet = format!(
        "<sheetData><row r='1'>{data}<c r='M1'><f>SUM(A1:L1)</f><v>12</v></c></row></sheetData>"
    );
    let bytes = workbook(&[("Budget", &sheet)], "", &[]);
    let edited = edit(&bytes, |text| {
        text.replace(
            &format!("| 1 |{}", " 1 |".repeat(12)),
            &format!("| 1 |{}", " 2 |".repeat(12)),
        )
    })
    .unwrap();
    assert_eq!(edited.notes.len(), 10);
    assert_eq!(edited.notes[8].to_string(), "and 4 more");
    assert_eq!(
        edited.notes[9].to_string(),
        "1 formula is calculated when Excel opens the file."
    );
}
