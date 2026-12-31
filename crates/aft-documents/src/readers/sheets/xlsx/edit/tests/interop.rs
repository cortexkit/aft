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
    std::fs::write(
        directory.join("expected.json"),
        serde_json::to_string_pretty(&expected).unwrap(),
    )
    .unwrap();
}
