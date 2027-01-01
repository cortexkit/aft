use super::{rules, *};

fn formula_book() -> Vec<u8> {
    workbook(
        &[("Budget", "<sheetData><row r='1'><c r='A1'><v>2</v></c><c r='B1'><v>3</v></c><c r='C1'><v>0</v></c></row><row r='2'><c r='A2'><v>4</v></c><c r='B2'><v>7</v></c><c r='C2'><f>_xll.UsedHere(B2)</f><v>9</v></c></row></sheetData>"),
          ("Other Sheet", "<sheetData><row r='1'><c r='A1'><v>6</v></c></row></sheetData>")],
        "<definedNames><definedName name='CustomRate'>2</definedName><definedName name='Rates'>Budget!$A$1:$A$3</definedName></definedNames>",
        &[],
    )
}

fn enter(bytes: &[u8], input: &str) -> Result<EditedDocument> {
    rules::edit_value(
        bytes,
        "| 1 | 2 | 3 | 0 |",
        &format!("| 1 | 2 | 3 | {input} |"),
    )
}

#[test]
fn excel_edit_validates_the_whole_formula_grammar() {
    let bytes = formula_book();
    for (input, message) in [
        ("=", "nothing after ="),
        (
            "=SUM(A1;B1)",
            "semicolons belong only inside array constants",
        ),
        ("=SUM(A1", "closing parenthesis"),
        ("=1,5*B2", "a decimal uses a point"),
        (
            "=Budget!12",
            "a sheet name must be followed by a cell reference or name",
        ),
        (
            "=Budget!TRUE",
            "a sheet name must be followed by a cell reference or name",
        ),
        ("=UNIQUE(A1:A3)+", "a value is missing"),
        ("=1.5E+*B2", "an exponent needs digits"),
        ("=SUM(A1,B1))", "extra closing mark"),
        ("=\"missing quote", "a quote is missing"),
        ("=SUM({1,2;3})", "aren't the same length"),
        ("=SUM({1,{2};3,4})", "other than a constant"),
        ("=SUM({A1,2})", "other than a constant"),
        ("=SUM({1;})", "other than a constant"),
        ("=VLOOKUP(A1,B1:B2)", "the wrong number of arguments"),
        ("=COUNTIFS(A1:A3,2,B1:B3)", "the wrong number of arguments"),
    ] {
        let Err(refusal) = enter(&bytes, input) else {
            panic!("{input}: the edit was accepted");
        };
        assert!(
            matches!(refusal, EditRefusal::InvalidFormula(_)),
            "{input}: {refusal:?}"
        );
        let detail = refusal.to_string();
        assert!(
            detail.contains(&format!("`{input}` isn't a formula that Excel can store")),
            "{detail}"
        );
        assert!(detail.contains(message), "{input}: {detail}");
        assert!(detail.contains("e.g. `=SUM(A1,B1)`"), "{detail}");
        assert!(
            !format!("{refusal:?}").contains(input),
            "debug exposed the rejected entry"
        );
    }
    for input in [
        "=SUM(A1,B1)",
        "=IF(A1,,2)",
        "=SUM({1,2;3,4})",
        "=SUM((A1,B1))",
        "=IFERROR(#N/A,12.5%)",
        r#"="a ""quote"" and a semicolon;""#,
        "=SUM('Other Sheet'!$A$1,A1) + 1.5E-1",
        "=-(2^3)/4",
        "=#DIV/0!",
        "=A1:A1",
    ] {
        let edited = enter(&bytes, input).unwrap_or_else(|error| panic!("{input}: {error}"));
        assert!(edited.text.text.contains(input), "{}", edited.text.text);
    }
}

#[test]
fn excel_edit_normalizes_function_names_and_only_allows_known_calls() {
    let bytes = formula_book();
    for (typed, stored) in [
        ("xlookup(A1,A1:A3,B1:B3)", "_xlfn.XLOOKUP(A1,A1:A3,B1:B3)"),
        (
            "_XlFn.XLoOkUp(A1,A1:A3,B1:B3)",
            "_xlfn.XLOOKUP(A1,A1:A3,B1:B3)",
        ),
        ("SumIfS(B1:B3,A1:A3,2)", "SUMIFS(B1:B3,A1:A3,2)"),
        ("_xlfn.sum(A1,A2)", "SUM(A1,A2)"),
        ("_xlfn.NETWORKDAYS.INTL(1,2)", "NETWORKDAYS.INTL(1,2)"),
        ("CustomRate(A1,4)", "CustomRate(A1,4)"),
        ("usedhere(A1)", "_xll.UsedHere(A1)"),
    ] {
        let edited =
            enter(&bytes, &format!("={typed}")).unwrap_or_else(|error| panic!("{typed}: {error}"));
        assert!(
            part(&edited.bytes, SHEET).contains(&format!("<f>{stored}</f>")),
            "{typed}"
        );
        assert!(
            edited.text.text.contains(&format!("={stored}")),
            "{}",
            edited.text.text
        );
        assert!(edited.notes[0].to_string().contains(&format!("={stored}")));
    }
    for (localized, english) in [
        ("SUMME(A1;B1)", "SUM"),
        ("SOMME(A1,B1)", "SUM"),
        ("SUMA(A1,B1)", "SUM"),
        ("TOPLA(A1,B1)", "SUM"),
        ("mitTELwert(A1)", "AVERAGE"),
        ("SI(A1,,B1)", "IF"),
        ("CONTAR(A1)", "COUNT"),
        ("eğersay(A1,3)", "COUNTIF"),
        ("SOMME.SI(A1,3)", "SUMIF"),
        ("BUSCARV(A1,A1:B4,2)", "VLOOKUP"),
        ("RUNDEN(A1,1)", "ROUND"),
        ("MİN(A1,B1)", "MIN"),
        ("MAK(A1,B1)", "MAX"),
        ("HEUTE()", "TODAY"),
        ("FECHA(2027,4,3)", "DATE"),
        ("VE(A1,B1)", "AND"),
        ("OU(A1,B1)", "OR"),
    ] {
        let error = enter(&bytes, &format!("={localized}")).unwrap_err();
        assert!(
            error
                .to_string()
                .contains(&format!("use {english} for this function")),
            "{localized}: {error}"
        );
    }
    let unknown = enter(&bytes, "=TOTALLYUNKNOWN(A1)").unwrap_err();
    assert!(matches!(unknown, EditRefusal::InvalidFormula(_)));
    assert!(unknown
        .to_string()
        .contains("the function isn't known in this workbook"));
}

#[test]
fn excel_edit_accepts_a_range_only_where_a_function_takes_one() {
    let bytes = formula_book();
    for input in [
        "=GCD(A1:A3,B1)",
        "=NETWORKDAYS(A1,B1,A1:A3)",
        "=WORKDAY.INTL(A1,5,1,A1:A3)",
        "=TRIMMEAN(A1:A3,0.2)",
        "=PERCENTRANK.INC(A1:A3,B1)",
        "=FORECAST(A1,B1:B3,A1:A3)",
        "=T.TEST(A1:A3,B1:B3,2,1)",
        "=FVSCHEDULE(A1,B1:B3)",
        "=DSUM(A1:B3,2,A1:A2)",
    ] {
        enter(&bytes, input).unwrap_or_else(|error| panic!("{input}: {error}"));
    }
    for input in [
        "=NETWORKDAYS(A1:A3,B1)",
        "=WORKDAY(A1,B1:B3)",
        "=TRIMMEAN(A1:A3,B1:B3)",
        "=FORECAST(A1:A3,B1:B3,A1:A3)",
        "=DSUM(A1:B3,A1:A2,A1:A2)",
    ] {
        assert_eq!(
            enter(&bytes, input).err(),
            Some(EditRefusal::FormulaShape),
            "{input}"
        );
    }
}

#[test]
fn excel_edit_refuses_shapes_that_would_be_implicitly_intersected() {
    let bytes = formula_book();
    for formula in [
        "=SUM(A1:A3*B1:B3)",
        "=A1:A3",
        "=Rates",
        "=FILTER(A1:A3,B1:B3>0)",
        "=UNIQUE(A1:A3)",
        "=SEQUENCE(4)",
        "=LET(x,2,x+1)",
        "=LAMBDA(x,x+1)",
        "=XLOOKUP(A1,A1:A3,B1:C3)",
        "=XLOOKUP(A1:A3,A1:A3,B1:B3)",
        "=INDEX(A1:B3,2)",
        "=INDEX(A1:B3,0,2)",
        "=INDEX(A1:B3,,2)",
        "=INDEX(A1:B3,0+0,2)",
        "=VLOOKUP(A1:A3,A1:B3,2)",
        "=HLOOKUP(A1:A3,A1:B3,2)",
        "=MATCH(A1:A3,B1:B3)",
        "=OFFSET(A1,0,0)",
        "=INDIRECT(\"A1:A3\")",
        "=SUM(OFFSET(A1,0,0)+1)",
        "=SUMPRODUCT(INDIRECT(\"A1:A3\")*B1:B3)",
        "=SUM(IF(A1:A3,A1:A3,B1:B3))",
        "=IF(A1,A1:A3,B1:B3)",
        "=SUM(ABS(A1:A3))",
        "=CustomRate(A1:A3)",
        "={1,2;3,4}",
    ] {
        assert_eq!(
            enter(&bytes, formula).unwrap_err(),
            EditRefusal::FormulaShape,
            "{formula}"
        );
    }
    for formula in [
        "=SUMPRODUCT(A1:A3*B1:B3)",
        "=SUM(A1:A3)",
        "=SUM(Rates)",
        "=XLOOKUP(A1,A1:A3,B1:B3)",
        "=XLOOKUP(A1,A1:C1,A2:C2)",
        "=LOOKUP(A1,A1:C1,A2:C2)",
        "=INDEX(A1:B3,2,2)",
        "=INDEX(A1:A3,MATCH(A1,B1:B3,0))",
        "=INDEX(A1:C1,2)",
        "=VLOOKUP(A1,A1:B3,2)",
        "=HLOOKUP(A1,A1:B3,2)",
        "=MATCH(A1,B1:B3)",
        "=SUM(OFFSET(A1,0,0))",
        "=COUNTIFS(INDIRECT(\"A1:A3\"),2)",
        "=SUM(IF(A1,A1:A3,B1:B3))",
        "=CustomRate(A1)",
    ] {
        enter(&bytes, formula).unwrap_or_else(|error| panic!("{formula}: {error}"));
    }
}

fn one_cell(content: &str, format: &str, epoch: u8) -> Vec<u8> {
    let style = rules::styles(
        &format!(r#"<numFmts count="1"><numFmt numFmtId="164" formatCode="{format}"/></numFmts>"#),
        r#"<xf numFmtId="164"/>"#,
    );
    let data = format!("<sheetData><row r='1'>{content}<c r='B1'><v>9</v></c></row></sheetData>");
    workbook(
        &[("Entry", &data)],
        &format!("<workbookPr date1904='{epoch}'/><!--SHEETS-->"),
        &[(STYLES, "styles", &style)],
    )
}

fn change_a1(bytes: &[u8], input: &str) -> Result<EditedDocument> {
    edit(bytes, |text| {
        text.lines()
            .map(|line| {
                if line.starts_with("| 1 |") {
                    format!("| 1 | {input} | 9 |\n")
                } else {
                    format!("{line}\n")
                }
            })
            .collect()
    })
}

fn value(bytes: &[u8], pos: Point) -> Value {
    let limits = Limits::default();
    let book = Book::read(&mut Package::open(bytes, &limits).unwrap()).unwrap();
    proof::read(bytes, &book, false).unwrap()[0].cells[&pos]
        .value
        .clone()
}

#[test]
fn excel_edit_keeps_number_like_entry_text_when_spelling_or_cell_requires_it() {
    let number = "<c r='A1' s='1'><v>7</v></c>";
    let text = "<c r='A1' s='1' t='inlineStr'><is><t>00456</t></is></c>";
    let label = "<c r='A1' s='1' t='inlineStr'><is><t>label</t></is></c>";
    for (old, format, typed, expected_number) in [
        (number, "General", "00123", None),
        (number, "00000", "00123", None),
        (number, "General", "+123", None),
        (number, "General", "1234567890123456", None),
        (number, "General", "1234567890123450", None),
        (
            number,
            "General",
            "123456789012345",
            Some(123456789012345.0),
        ),
        (number, "General", "0", Some(0.0)),
        (number, "General", "0.5", Some(0.5)),
        (number, "General", "19%", Some(0.19)),
        (number, "General", "1.5e2", Some(150.0)),
        (number, "General", "1e-500", None),
        (label, "General", "1.5e2", None),
        (text, "General", "123", None),
        (text, "General", "19%", None),
        (number, "@", "123", None),
        (label, "General", "123", Some(123.0)),
    ] {
        let bytes = one_cell(old, format, 0);
        let edited = change_a1(&bytes, typed).unwrap_or_else(|error| panic!("{typed}: {error}"));
        let expected = expected_number.map_or_else(|| Value::Text(typed.into()), Value::Number);
        assert_eq!(
            value(&edited.bytes, (0, 0)),
            expected,
            "{old}; {format}; {typed}"
        );
    }
    for (old, format, typed, expected) in [
        (text, "General", "123", Value::Text("123".into())),
        (number, "General", "1e2", Value::Number(100.0)),
        (number, "@", "123", Value::Text("123".into())),
    ] {
        let bytes = one_cell(old, format, 0);
        let edited = edit(&bytes, |preview| format!("{preview}| 2 | {typed} | 9 |\n")).unwrap();
        assert_eq!(
            value(&edited.bytes, (1, 0)),
            expected,
            "{old}; {format}; {typed}"
        );
    }
    let bytes = one_cell(number, "General", 0);
    let edited = edit(&bytes, |preview| {
        format!("{preview}| 2 | 00123 | 9 |\n| 3 | 321 | 9 |\n")
    })
    .unwrap();
    assert_eq!(value(&edited.bytes, (2, 0)), Value::Text("321".into()));
}

#[test]
fn excel_edit_dates_clocks_and_elapsed_times_store_serials_or_explain_the_format() {
    let number = "<c r='A1' s='1'><v>42</v></c>";
    for (epoch, date) in [(0, 46480.0), (1, 45018.0)] {
        for (format, input, expected) in [
            ("yyyy-mm-dd hh:mm:ss", "2027-04-03 10:30", date + 0.4375),
            (
                "yyyy-mm-dd hh:mm:ss",
                "2027-04-03 10:30:15",
                date + 37815.0 / 86400.0,
            ),
            ("yyyy-mm-dd hh:mm:ss", "10:30", 0.4375),
            ("hh:mm", "10:30", 0.4375),
            ("[h]:mm", "36:15", 36.25 / 24.0),
            ("[hh]:mm:ss", "112:05:30", 403530.0 / 86400.0),
            ("[mm]:ss", "65:15", 3915.0 / 86400.0),
        ] {
            let bytes = one_cell(number, format, epoch);
            let edited = change_a1(&bytes, input)
                .unwrap_or_else(|error| panic!("{input} in {format}: {error}"));
            assert_eq!(
                value(&edited.bytes, (0, 0)),
                Value::Number(expected),
                "{input} in {format}"
            );
        }
    }
    for (format, text, refusal, hint) in [
        (
            "yyyy-mm-dd",
            "2027-02-29",
            EditRefusal::DateEntry,
            "2027-04-03",
        ),
        ("yyyy-mm-dd", "45000", EditRefusal::DateEntry, "2027-04-03"),
        (
            "yyyy-mm-dd hh:mm",
            "2027-04-03 25:30",
            EditRefusal::DateEntry,
            "2027-04-03",
        ),
        ("hh:mm", "25:30", EditRefusal::TimeEntry, "like 10:30"),
        ("hh:mm", "10:75", EditRefusal::TimeEntry, "like 10:30"),
        (
            "[hh]:mm:ss",
            "36:75",
            EditRefusal::DurationEntry,
            "like 36:15",
        ),
    ] {
        let bytes = one_cell(number, format, 0);
        let error = change_a1(&bytes, text).unwrap_err();
        assert_eq!(error, refusal, "{format}: {text}");
        assert!(error.to_string().contains(hint));
    }
    for input in ["open", "TBD"] {
        let bytes = one_cell(number, "yyyy-mm-dd hh:mm", 0);
        let edited = change_a1(&bytes, input).unwrap();
        assert_eq!(value(&edited.bytes, (0, 0)), Value::Text(input.into()));
    }
}
