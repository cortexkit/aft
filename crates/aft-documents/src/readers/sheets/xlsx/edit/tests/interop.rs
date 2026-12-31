use super::{rules, *};

#[test]
#[ignore = "creates fixtures for the separate LibreOffice and openpyxl check"]
fn excel_edit_interop_generate() {
    let directory = std::path::PathBuf::from(std::env::var_os("AFT_EXCEL_INTEROP_DIR").unwrap());
    std::fs::create_dir_all(&directory).unwrap();
    let bytes = workbook(
        &[(
            "Budget",
            r#"<sheetData><row r="1"><c r="A1"><v>1</v></c><c r="B1"><f>A1*2</f><v>2</v></c></row></sheetData>"#,
        )],
        "",
        &[],
    );
    let changed = edit(&bytes, |old| old.replace("| 1 | 1 |", "| 1 | 6 |")).unwrap();
    std::fs::write(directory.join("budget.xlsx"), changed.bytes).unwrap();
    let chain = rules::edit_value(&rules::chain(), "| 1 | 2 | 3 |", "| 1 | 5 | 3 |").unwrap();
    std::fs::write(directory.join("chain.xlsx"), chain.bytes).unwrap();
    let table = rules::edit_value(
        &rules::sales(false),
        "| 2 | Pencil | 7.00 |\n",
        "| 2 | Pencil | 7.00 |\n| 3 | Paper | 5 |\n",
    )
    .unwrap();
    std::fs::write(directory.join("table.xlsx"), table.bytes).unwrap();
    let date = rules::styles(
        r#"<numFmts count="1"><numFmt numFmtId="164" formatCode="yyyy-mm-dd"/></numFmts>"#,
        r#"<xf numFmtId="164"/>"#,
    );
    let mut expected = serde_json::json!({
        "budget.xlsx": {"Budget": {"A1": [6, 6], "B1": ["=A1*2", 12]}},
        "chain.xlsx": {
            "Input O'Brien": {"A1": [5, 5], "B1": [3, 3]},
            "Middle": {"A1": ["=SUM('Input O''Brien'!$A:$A)", 5], "B1": ["=Rate*2", 10], "C1": ["=SUM('Input O''Brien'!2:2)", 0], "D1": ["=SUM('Input O''Brien'!1:1)", 8]},
            "Totals": {"A1": ["=Middle!A1+Middle!B1", 15], "B1": ["=A1*2", 30], "C1": ["=SUM(Middle!C1:C1)", 0]},
        },
        "table.xlsx": {"Budget": {"B2": [7, 7], "A3": ["Paper", "Paper"], "B3": [5, 5]}, "Summary": {"A1": ["=SUM(Sales[Amount])", 12]}}
    });
    for (epoch, year) in [(0, 1900), (1, 1904)] {
        let filename = format!("dates-{year}.xlsx");
        let body = "<sheetData><row r='1'><c r='A1' s='1'><v>44000</v></c><c r='B1'><f>DAY(A1)</f><v>18</v></c></row></sheetData>";
        let bytes = workbook(
            &[("Dates", body)],
            &format!("<workbookPr date1904='{epoch}'/><!--SHEETS-->"),
            &[(STYLES, "styles", &date)],
        );
        let result = edit(&bytes, |text| {
            text.lines()
                .map(|line| {
                    if line.starts_with("| 1 |") {
                        "| 1 | 2027-03-01 | 18 (=DAY(A1)) |\n".to_owned()
                    } else {
                        format!("{line}\n")
                    }
                })
                .collect()
        })
        .unwrap();
        std::fs::write(directory.join(&filename), result.bytes).unwrap();
        expected[filename] = serde_json::json!({"Dates": {"A1": ["2027-03-01", "2027-03-01"], "B1": ["=DAY(A1)", 1]}});
    }
    let formulas = edit_formulas();
    std::fs::write(directory.join("formulas.xlsx"), formulas.bytes).unwrap();
    expected["formulas.xlsx"] = serde_json::json!({
        "Formula examples": {
            "C1": ["=_xlfn.XLOOKUP(3,A1:A3,B1:B3)", 7, [24, 8]],
            "D1": ["=SUMIFS(B1:B3,A1:A3,\">=3\")", 16],
            "E1": ["=IFERROR(VLOOKUP(99,A1:B3,2,FALSE),\"\")", ""],
            "F1": ["=25%*B3", 2.25],
            "G1": ["=\"She said \"\"yes\"\"\"", "She said \"yes\""],
            "H1": ["=SUM(Sales[Amount])", 7],
            "I1": ["=SUMPRODUCT(A1:A3*B1:B3)", 67],
        },
        "Budget": {"A2": ["Pencil", "Pencil"], "B2": [7, 7]},
    });
    let entries = edit_entries();
    std::fs::write(directory.join("entries.xlsx"), entries.bytes).unwrap();
    expected["entries.xlsx"] = serde_json::json!({
        "Entry examples": {
            "A1": ["00123", "00123"], "B1": ["1234567890123456", "1234567890123456"],
            "C1": ["67890", "67890"], "D1": ["2027-04-03 10:30:15", "2027-04-03 10:30:15"],
            "E1": ["10:30:00", "10:30:00 AM"], "F1": ["112:05:30", "112:05:30"],
        }
    });
    std::fs::write(
        directory.join("expected.json"),
        serde_json::to_string_pretty(&expected).unwrap(),
    )
    .unwrap();
}

fn edit_formulas() -> EditedDocument {
    let table = rules::sales(false);
    let table_xml = part(&table, "xl/tables/table1.xml");
    let table_rels = part(&table, "xl/worksheets/_rels/sheet1.xml.rels");
    let style = part(&table, STYLES);
    let budget = part(&table, SHEET);
    let budget = budget
        .split_once('>')
        .unwrap()
        .1
        .strip_suffix("</worksheet>")
        .unwrap();
    let outputs = (2..=8)
        .map(|col| format!("<c r='{}'><v>0</v></c>", address((0, col))))
        .collect::<String>();
    let examples = format!("<sheetData><row r='1'><c r='A1'><v>2</v></c><c r='B1'><v>5</v></c>{outputs}</row><row r='2'><c r='A2'><v>3</v></c><c r='B2'><v>7</v></c></row><row r='3'><c r='A3'><v>4</v></c><c r='B3'><v>9</v></c></row></sheetData>");
    let bytes = workbook(
        &[("Budget", budget), ("Formula examples", &examples)],
        "",
        &[
            ("xl/tables/table1.xml", "", &table_xml),
            ("xl/worksheets/_rels/sheet1.xml.rels", "", &table_rels),
            (STYLES, "styles", &style),
        ],
    );
    let edit = r#"| 1 | 2 | 5 | =XLOOKUP(3,A1:A3,B1:B3) | =SUMIFS(B1:B3,A1:A3,">=3") | =IFERROR(VLOOKUP(99,A1:B3,2,FALSE),"") | =25%*B3 | ="She said ""yes""" | =SUM(Sales[Amount]) | =SUMPRODUCT(A1:A3*B1:B3) |"#;
    rules::edit_value(&bytes, "| 1 | 2 | 5 | 0 | 0 | 0 | 0 | 0 | 0 | 0 |", edit).unwrap()
}

fn edit_entries() -> EditedDocument {
    let styles = rules::styles(
        "<numFmts count='3'><numFmt numFmtId='164' formatCode='yyyy-mm-dd hh:mm:ss'/><numFmt numFmtId='165' formatCode='hh:mm:ss'/><numFmt numFmtId='166' formatCode='[hh]:mm:ss'/></numFmts>",
        "<xf numFmtId='49'/><xf numFmtId='164'/><xf numFmtId='165'/><xf numFmtId='166'/>",
    );
    let data = "<sheetData><row r='1'><c r='A1' t='inlineStr'><is><t>00456</t></is></c><c r='B1'><v>1</v></c><c r='C1' s='1'><v>1</v></c><c r='D1' s='2'><v>45000</v></c><c r='E1' s='3'><v>0.5</v></c><c r='F1' s='4'><v>1</v></c></row></sheetData>";
    let bytes = workbook(
        &[("Entry examples", data)],
        "",
        &[(STYLES, "styles", &styles)],
    );
    edit(&bytes, |text| text.lines().map(|line| if line.starts_with("| 1 |") {
        "| 1 | 00123 | 1234567890123456 | 67890 | 2027-04-03 10:30:15 | 10:30 | 112:05:30 |\n".to_owned()
    } else { format!("{line}\n") }).collect()).unwrap()
}
