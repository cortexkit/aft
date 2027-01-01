use super::*;

const TABLE: &str = "xl/tables/table1.xml";
const SHEET_RELS: &str = "xl/worksheets/_rels/sheet1.xml.rels";

pub(super) fn styles(codes: &str, xfs: &str) -> String {
    format!(
        r#"<styleSheet xmlns="{NS}">{codes}<fonts count="1"><font><name val="Calibri"/><sz val="11"/></font></fonts><fills count="2"><fill><patternFill patternType="none"/></fill><fill><patternFill patternType="gray125"/></fill></fills><borders count="1"><border/></borders><cellStyleXfs count="1"><xf numFmtId="0" fontId="0" fillId="0" borderId="0"/></cellStyleXfs><cellXfs><xf numFmtId="0" fontId="0" fillId="0" borderId="0" xfId="0"/>{xfs}</cellXfs><cellStyles count="1"><cellStyle name="Normal" xfId="0" builtinId="0"/></cellStyles></styleSheet>"#
    )
}

pub(super) fn edit_value(bytes: &[u8], old: &str, new: &str) -> Result<EditedDocument> {
    edit(bytes, |text| text.replacen(old, new, 1))
}

#[test]
fn excel_edit_preserves_old_excel_as_read_only() {
    let result = crate::edit::run(
        Format::OldExcel,
        vec![],
        EditRequest::new("", ""),
        &Limits::default(),
    );
    assert_eq!(result.unwrap_err(), EditRefusal::ReadOnlyFormat);
}

#[test]
fn excel_edit_accepts_locale_displays_only_when_unambiguous() {
    let style = styles(
        r#"<numFmts count="2"><numFmt numFmtId="164" formatCode="[$-407]#,##0"/><numFmt numFmtId="165" formatCode="[$-407]#,##0.00 [$€-407]"/></numFmts>"#,
        r#"<xf numFmtId="164"/><xf numFmtId="2"/><xf numFmtId="165"/>"#,
    );
    let bytes = workbook(
        &[(
            "Budget",
            r#"<sheetData><row r="1"><c r="A1" s="1"><v>1200</v></c><c r="B1" s="2"><v>1.2</v></c><c r="C1" s="3"><v>1200</v></c></row></sheetData>"#,
        )],
        "",
        &[(STYLES, "styles", &style)],
    );
    let ambiguous = edit_value(&bytes, "| 1.200 |", "| 1.300 |").unwrap_err();
    assert!(matches!(ambiguous, EditRefusal::AmbiguousNumber { .. }));
    assert!(ambiguous.to_string().contains("1.3 or 1300"));
    let edited = edit(&bytes, |text| {
        text.replace("| 1.20 |", "| 1.300 |")
            .replace("1.200,00 €", "1.300,00 €")
    })
    .unwrap();
    let sheet = part(&edited.bytes, SHEET);
    assert!(sheet.contains("<v>1.3</v>"));
    assert!(sheet.contains("<v>1300</v>"));
    assert_eq!(
        edited.notes[1].to_string(),
        "Budget!C1: 1.200,00 € → 1.300,00 € (number 1300)"
    );
}

#[test]
fn excel_edit_dates_respect_both_excel_epochs() {
    for (epoch, new, stored, shown, builtin) in [
        (0, "1900-02-29", 60, Some("1900-02-29"), false),
        (0, "1900-03-01", 61, None, true),
        (1, "1904-01-02", 1, Some("1904-01-02"), false),
    ] {
        let style = if builtin {
            styles("", r#"<xf numFmtId="14"/>"#)
        } else {
            styles(
                r#"<numFmts count="1"><numFmt numFmtId="164" formatCode="yyyy-mm-dd"/></numFmts>"#,
                r#"<xf numFmtId="164"/>"#,
            )
        };
        let bytes = workbook(
            &[(
                "Dates",
                r#"<sheetData><row r="1"><c r="A1" s="1"><v>42</v></c></row></sheetData>"#,
            )],
            &format!(r#"<workbookPr date1904="{epoch}"/><!--SHEETS-->"#),
            &[(STYLES, "styles", &style)],
        );
        let edited = edit(&bytes, |text| {
            text.lines()
                .map(|line| {
                    if line.starts_with("| 1 |") {
                        format!("| 1 | {new} |\n")
                    } else {
                        format!("{line}\n")
                    }
                })
                .collect()
        })
        .unwrap_or_else(|error| panic!("could not store {new} in date system {epoch}: {error:?}"));
        assert!(part(&edited.bytes, SHEET).contains(&format!("<v>{stored}</v>")));
        if let Some(shown) = shown {
            assert!(edited.text.text.contains(shown), "{}", edited.text.text);
        }
    }
}

#[test]
fn excel_edit_clears_a_value_without_dropping_its_style() {
    let style = styles("", r#"<xf numFmtId="2"/>"#);
    let data = "<sheetData><row r='1'><c r='A1' s='1'><v>2</v></c><c r='B1'><v>3</v></c></row></sheetData>";
    let bytes = workbook(&[("Budget", data)], "", &[(STYLES, "styles", &style)]);
    let edited = edit_value(&bytes, "| 1 | 2.00 | 3 |", "| 1 |  | 3 |").unwrap();
    assert!(part(&edited.bytes, SHEET).contains("<c r='A1' s='1' t=\"n\"></c>"));
    assert!(edited.text.text.contains("| 1 | 3 |"));
    assert!(edited.notes[0].to_string().ends_with("(cleared)"));
}

#[test]
fn excel_edit_refuses_array_data_table_and_shared_origin_cells() {
    for (mode, ty, target, reason) in [
        (
            "array",
            "<f t='array' ref='B1:B2'>A1:A2*2</f>",
            "| 2 | 2 | 4 |",
            EditRefusal::ArrayFormula,
        ),
        (
            "data",
            "<f t='dataTable' ref='B1:B2' r1='A1'/>",
            "| 2 | 2 | 4 |",
            EditRefusal::DataTable,
        ),
        (
            "shared",
            "<f t='shared' si='0' ref='B1:B2'>A1*2</f>",
            "| 1 | 1 | 2 (=A1*2) |",
            EditRefusal::SharedFormulaAnchor,
        ),
    ] {
        let derived = if mode == "shared" {
            "<f t='shared' si='0'/>"
        } else {
            ""
        };
        let body = format!("<sheetData><row r='1'><c r='A1'><v>1</v></c><c r='B1'>{ty}<v>2</v></c></row><row r='2'><c r='A2'><v>2</v></c><c r='B2'>{derived}<v>4</v></c></row></sheetData>");
        let bytes = workbook(&[("Sheet", &body)], "", &[]);
        if mode == "shared" {
            assert_eq!(
                edit_value(&bytes, target, "| 1 | 1 | 5 |").unwrap_err(),
                reason
            );
            let changed =
                edit_value(&bytes, "| 2 | 2 | 4 (=A2*2) |", "| 2 | 7 | 4 (=A2*2) |").unwrap();
            assert!(changed.text.text.contains("| 1 | 1 | 2 (=A1*2) |"));
            assert!(changed.text.text.contains("| 2 | 7 | =A2*2 |"));
            let edited = edit_value(&bytes, "| 2 | 2 | 4 (=A2*2) |", "| 2 | 2 | 5 |").unwrap();
            assert!(edited.text.text.contains("| 2 | 2 | 5 |"));
        } else {
            assert_eq!(
                edit_value(&bytes, target, "| 2 | 2 | 5 |").unwrap_err(),
                reason
            );
        }
    }
}

pub(super) fn chain() -> Vec<u8> {
    let input =
        "<sheetData><row r='1'><c r='A1'><v>2</v></c><c r='B1'><v>3</v></c></row></sheetData>";
    let intermediate = "<sheetData><row r='1'><c r='A1'><f>SUM('Input O''Brien'!$A:$A)</f><v>2</v></c><c r='B1'><f>Rate*2</f><v>4</v></c><c r='C1'><f>SUM('Input O''Brien'!2:2)</f><v>0</v></c><c r='D1'><f>SUM('Input O''Brien'!1:1)</f><v>5</v></c></row></sheetData>";
    let totals = "<sheetData><row r='1'><c r='A1'><f>Middle!A1+Middle!B1</f><v>6</v></c><c r='B1'><f>A1*2</f><v>12</v></c><c r='C1'><f>SUM(Middle!C1:C1)</f><v>0</v></c></row></sheetData>";
    let props = "<definedNames><definedName name='Rate'>'Input O''Brien'!$A$1</definedName></definedNames><calcPr calcId='123' fullCalcOnLoad='0'/>";
    let chain = format!(
        "<calcChain xmlns='{NS}'><c r='A1' i='2'/><c r='B1'/><c r='A1' i='3'/></calcChain>"
    );
    workbook(
        &[
            ("Input O'Brien", input),
            ("Middle", intermediate),
            ("Totals", totals),
        ],
        props,
        &[("xl/calcChain.xml", "calcChain", &chain)],
    )
}

#[test]
fn excel_edit_invalidates_only_dependencies_across_three_sheets() {
    let bytes = chain();
    let edited = edit_value(&bytes, "| 1 | 2 | 3 |", "| 1 | 5 | 3 |").unwrap();
    let middle = part(&edited.bytes, "xl/worksheets/sheet2.xml");
    let totals = part(&edited.bytes, "xl/worksheets/sheet3.xml");
    for (xml, formulas) in [
        (
            &middle,
            vec![
                "SUM('Input O''Brien'!$A:$A)",
                "Rate*2",
                "SUM('Input O''Brien'!1:1)",
            ],
        ),
        (&totals, vec!["Middle!A1+Middle!B1", "A1*2"]),
    ] {
        for formula in formulas {
            assert!(xml.contains(&format!("<f>{formula}</f></c>")), "{xml}");
        }
        assert!(
            xml.contains("<v>0</v>"),
            "an unrelated formula lost its value: {xml}"
        );
    }
    assert_eq!(
        part(&edited.bytes, "xl/calcChain.xml"),
        part(&bytes, "xl/calcChain.xml")
    );
    assert!(part(&edited.bytes, "xl/workbook.xml").contains("fullCalcOnLoad='1'"));
    assert_eq!(
        edited.notes.last().unwrap().to_string(),
        "5 formulas are calculated when Excel opens the file."
    );
}

#[test]
fn excel_edit_removes_all_chain_records_when_formula_changes() {
    let bytes = chain();
    let added = edit_value(&bytes, "| 1 | 2 | 3 |", "| 1 | 2 | =A1+1 |").unwrap();
    let removed = edit_value(&bytes, "6 (=Middle!A1+Middle!B1)", "25").unwrap();
    for edited in [added, removed] {
        assert!(!part(&edited.bytes, "[Content_Types].xml").contains("calcChain"));
        assert!(!part(&edited.bytes, "xl/_rels/workbook.xml.rels").contains("calcChain"));
        let package = ZipArchive::new(Cursor::new(edited.bytes)).unwrap();
        assert!(package.index_for_name("xl/calcChain.xml").is_none());
    }
}

#[test]
fn excel_edit_handles_dynamic_references_as_affected() {
    let sheet = r#"<sheetData><row r='1'><c r='A1'><v>1</v></c><c r='B1'><f>INDIRECT("Z100")</f><v>10</v></c><c r='C1'><f>OFFSET(Z100,0,0)</f><v>10</v></c><c r='D1'><f>UnknownName+1</f><v>10</v></c><c r='E1'><f>[1]External!A1</f><v>10</v></c><c r='F1'><f>LEN("A1")+2.0E-2</f><v>2.02</v></c><c r='G1'><f>SUM(B1:E1)</f><v>40</v></c></row></sheetData>"#;
    let bytes = workbook(&[("Sheet", sheet)], "", &[]);
    let edited = edit_value(&bytes, "| 1 | 1 |", "| 1 | 3 |").unwrap();
    let xml = part(&edited.bytes, SHEET);
    assert!(!xml.contains("<v>10</v>"));
    assert!(!xml.contains("<v>40</v>"));
    assert!(xml.contains("<v>2.02</v>"));
}

#[test]
fn excel_edit_structured_row_reference_does_not_dirty_other_rows() {
    let rels = relationship_part(&relationship("table", "table", "../tables/table1.xml"));
    let table = format!("<table xmlns='{NS}' id='1' name='Sales' displayName='Sales' ref='A1:B3'><tableColumns count='2'><tableColumn id='1' name='Amount'/><tableColumn id='2' name='Double'/></tableColumns></table>");
    let body = "<sheetData><row r='1'><c r='A1' t='inlineStr'><is><t>Amount</t></is></c><c r='B1' t='inlineStr'><is><t>Double</t></is></c></row><row r='2'><c r='A2'><v>2</v></c><c r='B2'><f>[@Amount]*2</f><v>4</v></c></row><row r='3'><c r='A3'><v>3</v></c><c r='B3'><f>[@Amount]*2</f><v>6</v></c></row></sheetData><tableParts><tablePart r:id='table'/></tableParts>";
    let bytes = workbook(
        &[("Budget", body)],
        "",
        &[(TABLE, "", &table), (SHEET_RELS, "", &rels)],
    );
    let edited = edit_value(&bytes, "| 2 | 2 |", "| 2 | 5 |").unwrap();
    let xml = part(&edited.bytes, SHEET);
    assert!(!xml.contains("<v>4</v>"));
    assert!(xml.contains("<v>6</v>"));
}

#[test]
fn excel_edit_refuses_non_anchor_merge_and_hidden_grid_coordinates() {
    let bytes = workbook(&[("Budget", "<sheetData><row r='1'><c r='A1'><v>1</v></c></row><row r='2'><c r='B2'><v>2</v></c></row></sheetData><mergeCells><mergeCell ref='A1:B1'/></mergeCells>")], "", &[]);
    assert_eq!(
        edit_value(&bytes, "| 1 | 1 |  |", "| 1 | 1 | 3 |").unwrap_err(),
        EditRefusal::MergedCell
    );
    assert_eq!(
        edit_value(&bytes, "| Row | A | B |", "| Row | A | B | C |").unwrap_err(),
        EditRefusal::OutsideSheetPreview
    );
    assert_eq!(
        edit_value(&bytes, "| 2 |  | 2 |\n", "| 4 |  | 2 |\n").unwrap_err(),
        EditRefusal::SheetRows
    );
    edit_value(&bytes, "| 1 | 1 |", "| 1 | 3 |").unwrap();
}

#[test]
fn excel_edit_checks_cell_lock_and_leaves_workbook_protection() {
    let style = styles(
        "",
        r#"<xf numFmtId="0" applyProtection="1"><protection locked="0"/></xf>"#,
    );
    let protected = "<workbookProtection lockStructure='1'/><!--SHEETS-->";
    let bytes = workbook(&[("Budget", "<sheetData><row r='1'><c r='A1'><v>1</v></c><c r='B1' s='1'><v>2</v></c></row></sheetData><sheetProtection sheet='1'/>")], protected, &[(STYLES, "styles", &style)]);
    assert_eq!(
        edit_value(&bytes, "| 1 | 1 |", "| 1 | 3 |").unwrap_err(),
        EditRefusal::LockedCell
    );
    let unlocked = edit_value(&bytes, "| 2 |\n", "| 3 |\n").unwrap();
    assert_eq!(
        part(&unlocked.bytes, "xl/workbook.xml"),
        part(&bytes, "xl/workbook.xml")
    );
    let bytes = workbook(
        &[(
            "Budget",
            "<sheetData><row r='1'><c r='A1'><v>1</v></c></row></sheetData>",
        )],
        protected,
        &[],
    );
    let edited = edit(&bytes, |old| format!("{old}| 2 | 2 |\n")).unwrap();
    assert!(edited.text.text.contains("| 2 | 2 |"));
    assert!(part(&edited.bytes, "xl/workbook.xml").contains("lockStructure='1'"));
}

pub(super) fn sales(total: bool) -> Vec<u8> {
    let rels = relationship_part(&relationship("table", "table", "../tables/table1.xml"));
    let totals = if total {
        " totalsRowCount='1' totalsRowShown='1'"
    } else {
        " totalsRowShown='0'"
    };
    let (end, row, labels, amount) = if total {
        ("3", "<row r='3'><c r='A3' t='inlineStr'><is><t>Total</t></is></c><c r='B3'><f>SUM(B2:B2)</f><v>7</v></c></row>", " totalsRowLabel='Total'", " totalsRowFunction='sum'")
    } else {
        ("2", "", "", "")
    };
    let table = format!("<table xmlns='{NS}' id='1' name='Sales' displayName='Sales' ref='A1:B{end}'{totals}><autoFilter ref='A1:B2'/><tableColumns count='2'><tableColumn id='1' name='Item'{labels}/><tableColumn id='2' name='Amount'{amount}/></tableColumns><tableStyleInfo name='TableStyleLight1'/></table>");
    let sheet = format!("<dimension ref='A1:B{end}'/><sheetData><row r='1'><c r='A1' t='inlineStr'><is><t>Item</t></is></c><c r='B1' t='inlineStr'><is><t>Amount</t></is></c></row><row r='2' ht='22' customHeight='1'><c r='A2' t='inlineStr'><is><t>Pencil</t></is></c><c r='B2' s='1'><v>7</v></c></row>{row}</sheetData><tableParts count='1'><tablePart r:id='table'/></tableParts>");
    let summary = "<sheetData><row r='1'><c r='A1'><f>SUM(Sales[Amount])</f><v>7</v></c><c r='B1'><f>ROWS(Sales[Amount])</f><v>1</v></c><c r='C1'><f>B1*50</f><v>50</v></c><c r='D1'><f>2+2</f><v>4</v></c><c r='E1'><f>ROWS(Amounts)</f><v>1</v></c></row></sheetData>";
    let style = styles("", r#"<xf numFmtId="2"/>"#);
    workbook(
        &[("Budget", &sheet), ("Summary", summary)],
        "<definedNames><definedName name='Amounts'>Sales[Amount]</definedName></definedNames>",
        &[
            (TABLE, "", &table),
            (SHEET_RELS, "", &rels),
            (STYLES, "styles", &style),
        ],
    )
}

#[test]
fn excel_edit_extends_table_dimension_filter_and_row_format() {
    let bytes = sales(false);
    assert_eq!(
        edit_value(&bytes, "| Item |", "| Product |").unwrap_err(),
        EditRefusal::SheetTableHeader
    );
    let edited = edit_value(
        &bytes,
        "| 2 | Pencil | 7.00 |\n",
        "| 2 | Pencil | 7.00 |\n| 3 | Paper | 5 |\n",
    )
    .unwrap();
    let table = part(&edited.bytes, TABLE);
    let sheet = part(&edited.bytes, SHEET);
    assert!(table.contains("ref='A1:B3'") && table.contains("<autoFilter ref='A1:B3'"));
    assert!(sheet.contains("<dimension ref='A1:B3'"));
    assert!(sheet.contains("<row r=\"3\" ht=\"22\" customHeight=\"1\">"));
    assert!(sheet.contains("<c r=\"B3\" s=\"1\" t=\"n\"><v>5</v>"));
    assert!(edited.text.text.contains("| 3 | Paper | 5.00 |"));
    assert!(edited.text.text.contains("| 1 | =SUM(Sales[Amount]) |"));
}

#[test]
fn document_excel_growing_table_dirties_empty_columns_and_dependents() {
    let edited = edit_value(
        &sales(false),
        "| 2 | Pencil | 7.00 |\n",
        "| 2 | Pencil | 7.00 |\n| 3 | Book |  |\n",
    )
    .unwrap();
    assert!(part(&edited.bytes, TABLE).contains("ref='A1:B3'"));
    assert!(
        edited
            .text
            .text
            .contains("| =ROWS(Sales[Amount]) | =B1*50 | 4 (=2+2) | =ROWS(Amounts) |"),
        "{}",
        edited.text.text
    );
    // The row inherits a blank styled B3, but no value is written there.
    assert!(part(&edited.bytes, SHEET).contains("<c r=\"B3\" s=\"1\"/>"));
}

#[test]
fn document_excel_preserves_real_breaks_and_refuses_literal_break_markers() {
    let bytes = workbook(
        &[(
            "Address",
            concat!(
                "<sheetData><row r='1'>",
                "<c r='A1' t='inlineStr'><is><t>Flat 2\nOld Street</t></is></c>",
                "<c r='B1' t='inlineStr'><is><t>Wrong &lt;br&gt; marker</t></is></c>",
                "<c r='C1' t='inlineStr'><is><t>Town</t></is></c></row></sheetData>"
            ),
        )],
        "",
        &[],
    );
    let edited = edit_value(&bytes, "Old Street", "New Street").unwrap();
    assert!(edited.text.text.contains("Flat 2<br>New Street"));
    assert!(part(&edited.bytes, SHEET).contains("Flat 2\nNew Street"));
    let edited = edit_value(&bytes, "Town", "Town<br>Country").unwrap();
    let xml = part(&edited.bytes, SHEET);
    assert!(xml.contains("Town\nCountry"));
    assert!(!xml.contains(" s="), "{xml}");
    assert!(edit_value(&bytes, "Wrong", "Literal").is_err());
}

#[test]
fn document_excel_adds_a_break_using_a_wrap_style_from_its_row() {
    let style = styles(
        "",
        r#"<xf numFmtId="0" applyAlignment="1"><alignment wrapText="1"/></xf>"#,
    );
    let bytes = workbook(
        &[(
            "Address",
            concat!(
                "<sheetData><row r='1'>",
                "<c r='A1' t='inlineStr'><is><t>Town</t></is></c>",
                "<c r='B1' s='1' t='inlineStr'><is><t>Wrapped</t></is></c></row></sheetData>"
            ),
        )],
        "",
        &[(STYLES, "styles", &style)],
    );
    let edited = edit_value(&bytes, "Town", "Town<br>Country").unwrap();
    let sheet = part(&edited.bytes, SHEET);
    assert!(sheet.contains("r='A1' t='inlineStr' s=\"1\""), "{sheet}");
    assert_eq!(part(&edited.bytes, STYLES), style);
}

#[test]
fn excel_edit_refuses_totals_formula_and_keeps_totals_label_in_sync() {
    let bytes = sales(true);
    assert_eq!(
        edit_value(
            &bytes,
            "| 3 | Total | 7 (=SUM(B2:B2)) |\n",
            "| 3 | Total | 7 (=SUM(B2:B2)) |\n| 4 | Paper | 5 |\n"
        )
        .unwrap_err(),
        EditRefusal::SheetTableTotal
    );
    assert_eq!(
        edit_value(&bytes, "7 (=SUM(B2:B2))", "5").unwrap_err(),
        EditRefusal::SheetTableTotalFormula
    );
    let edited = edit_value(&bytes, "| Total |", "| Overall |").unwrap();
    assert!(part(&edited.bytes, TABLE).contains("totalsRowLabel='Overall'"));
}
