use super::*;

fn attempt(
    body: &str,
    related: &str,
    parts: &[(&str, &str)],
    change: impl FnOnce(&str) -> String,
) -> Result<EditedDocument> {
    let bytes = document(body, related, parts);
    let limits = Limits::default();
    let old = crate::read(Format::Word, &bytes, &limits).unwrap().text;
    let new = change(&old);
    assert_ne!(old, new, "fixture did not show the words to change");
    edit(bytes, EditRequest::new(&old, &new), &limits)
}

#[test]
fn edit_refuses_signed_enforced_and_tracking_packages() {
    let body = "<w:p><w:r><w:t>old</w:t></w:r></w:p>";
    let change = |text: &str| text.replace("old", "new");
    for (parts, related, refusal) in [
        (vec![("_xmlsignatures/sig1.xml", "<made-up/>")], String::new(), EditRefusal::Signed),
        (vec![], format!("<Relationship Id='sig' Type='{RELS}/digital-signature/origin' Target='signature'/>"), EditRefusal::Signed),
        (vec![("word/settings.xml", "<w:settings xmlns:w='http://schemas.openxmlformats.org/wordprocessingml/2006/main'><w:documentProtection w:enforcement='1'/></w:settings>")], String::new(), EditRefusal::Protected),
        (vec![("word/settings.xml", "<w:settings xmlns:w='http://schemas.openxmlformats.org/wordprocessingml/2006/main'><w:trackRevisions/></w:settings>")], String::new(), EditRefusal::TrackingOn),
    ] {
        assert_eq!(attempt(body, &related, &parts, change).unwrap_err(), refusal);
    }
    let disabled = format!("<w:settings xmlns:w='{WORD}'><w:trackRevisions w:val='off'/><w:documentProtection w:enforcement='false'/></w:settings>");
    assert!(attempt(body, "", &[("word/settings.xml", &disabled)], change).is_ok());
}

#[test]
fn tracked_author_is_not_needed_for_a_refused_or_unchanged_edit() {
    let body =
        "<w:p><w:fldSimple w:instr='PAGE'><w:r><w:t>computed</w:t></w:r></w:fldSimple></w:p>";
    let settings = format!("<w:settings xmlns:w='{WORD}'><w:trackRevisions/></w:settings>");
    let parts = [("word/settings.xml", settings.as_str())];
    assert_eq!(
        attempt(body, "", &parts, |old| old.replace("computed", "new")).unwrap_err(),
        EditRefusal::Computed
    );
    let bytes = document(body, "", &parts);
    let limits = Limits::default();
    let text = crate::read(Format::Word, &bytes, &limits).unwrap().text;
    let unchanged = edit(bytes.clone(), EditRequest::new(&text, &text), &limits).unwrap();
    assert_eq!(unchanged.bytes, bytes);
}

#[test]
fn edit_preserves_ranges_inserted_runs_and_unrendered_markers() {
    let body = "<w:p><w:bookmarkStart w:id='2' w:name='keep'/><w:permStart w:id='5'/><w:ins w:id='12' w:author='Made up'><w:r><w:t>pre</w:t></w:r><w:proofErr w:type='spellStart'/><w:r><w:t>view</w:t></w:r></w:ins><w:bookmarkEnd w:id='2'/><w:permEnd w:id='5'/></w:p>";
    let edited = attempt(body, "", &[], |text| text.replace("preview", "final")).unwrap();
    let xml = part(&edited.bytes, "word/document.xml");
    assert!(xml.contains(&body.replace(">pre<", ">final<").replace(">view<", "><")));
    assert_eq!(edited.text.text, "final\n");
}

#[test]
fn edit_keeps_link_target_and_adds_word_breaks_and_tabs() {
    let body = "<w:p><w:hyperlink r:id='link'><w:r><w:t>our site</w:t></w:r></w:hyperlink><w:r><w:t xml:space='default'> today</w:t></w:r></w:p>";
    let related = format!("<Relationship Id='link' Type='{ID}/hyperlink' Target='https://example.test/a' TargetMode='External'/>");
    let edited = attempt(body, &related, &[], |text| {
        text.replace("our site", "the page")
            .replace(" today", "<br>or\ttomorrow")
    })
    .unwrap();
    assert_eq!(
        edited.text.text,
        "[the page](https://example.test/a)<br>or\ttomorrow\n"
    );
    assert!(part(&edited.bytes, "word/document.xml").contains("<w:br/>"));
    assert!(part(&edited.bytes, "word/document.xml").contains("<w:tab/>"));
    assert_eq!(
        attempt(body, &related, &[], |text| text
            .replace("example.test", "different.test"))
        .unwrap_err(),
        EditRefusal::LinkAddress
    );
}

#[test]
fn edit_refuses_computed_fields_and_bound_controls_but_not_ordinary_neighbours() {
    let cases = [
        "<w:p><w:fldSimple w:instr='PAGE'><w:r><w:t>computed</w:t></w:r></w:fldSimple></w:p>",
        "<w:p><w:r><w:fldChar w:fldCharType='begin'/></w:r><w:r><w:instrText>PAGE</w:instrText></w:r><w:r><w:fldChar w:fldCharType='separate'/></w:r><w:r><w:t>computed</w:t></w:r><w:r><w:fldChar w:fldCharType='end'/></w:r></w:p>",
        "<w:sdt><w:sdtPr><w:dataBinding w:xpath='/record'/></w:sdtPr><w:sdtContent><w:p><w:r><w:t>computed</w:t></w:r></w:p></w:sdtContent></w:sdt>",
    ];
    for body in cases {
        let body = format!("{body}<w:p><w:r><w:t>plain</w:t></w:r></w:p>");
        assert_eq!(
            attempt(&body, "", &[], |text| text.replace("computed", "new")).unwrap_err(),
            EditRefusal::Computed
        );
        assert!(attempt(&body, "", &[], |text| text.replace("plain", "changed")).is_ok());
    }
}

#[test]
fn document_equations_are_visible_but_only_editable_as_whole_paragraphs() {
    let body = concat!(
        "<w:p><w:r><w:t>Cost model: </w:t></w:r>",
        "<m:oMath xmlns:m='http://schemas.openxmlformats.org/officeDocument/2006/math'>",
        "<m:r><m:t>Net=Revenue</m:t></m:r><m:r><m:t>−Fees</m:t></m:r></m:oMath></w:p>",
        "<m:oMathPara xmlns:m='http://schemas.openxmlformats.org/officeDocument/2006/math'>",
        "<m:oMath><m:r><m:t>Total</m:t></m:r></m:oMath><m:oMath/></m:oMathPara>",
        "<w:p><w:r><w:t>End</w:t></w:r></w:p>"
    );
    let bytes = document(body, "", &[]);
    let read = crate::read(Format::Word, &bytes, &Limits::default()).unwrap();
    assert_eq!(
        read.text,
        "Cost model: [equation: Net=Revenue−Fees]\n[equation: Total][equation]\nEnd\n"
    );
    assert!(attempt(body, "", &[], |text| text.replace("Revenue", "Sales")).is_err());
    let edited = attempt(body, "", &[], |text| {
        text.replace("Cost model: [equation: Net=Revenue−Fees]\n", "")
    })
    .unwrap();
    assert!(!part(&edited.bytes, "word/document.xml").contains("Net=Revenue"));
    assert!(edited.text.text.contains("[equation: Total]"));
}

#[test]
fn document_without_resolved_ranges_refuses_a_formatted_duplicate_deletion() {
    let bold = "<w:p><w:r><w:rPr><w:b/></w:rPr><w:t>Signed</w:t></w:r></w:p>";
    let italic = "<w:p><w:r><w:rPr><w:i/></w:rPr><w:t>Signed</w:t></w:r></w:p>";
    let body = format!("{bold}{italic}");
    assert_eq!(
        attempt(&body, "", &[], |_| "Signed\n".into()).unwrap_err(),
        EditRefusal::AmbiguousLineRemoval
    );
    let body = format!("{bold}{bold}");
    assert!(attempt(&body, "", &[], |_| "Signed\n".into()).is_ok());
}

#[test]
fn document_form_fields_refuse_text_edits() {
    for field in [
        "<w:date w:fullDate='2027-01-01T00:00:00Z'/>",
        "<w:dropDownList><w:listItem w:displayText='Original' w:value='original'/></w:dropDownList>",
        "<w14:checkbox xmlns:w14='http://schemas.microsoft.com/office/word/2010/wordml'><w14:checked w14:val='1'/></w14:checkbox>",
    ] {
        for body in [
            format!("<w:p><w:r><w:t>Plain </w:t></w:r><w:sdt><w:sdtPr>{field}</w:sdtPr><w:sdtContent><w:r><w:t>Original</w:t></w:r></w:sdtContent></w:sdt></w:p>"),
            format!("<w:sdt><w:sdtPr>{field}</w:sdtPr><w:sdtContent><w:p><w:r><w:t>Original</w:t></w:r></w:p></w:sdtContent></w:sdt>"),
        ] {
            let err = attempt(&body, "", &[], |text| text.replace("Original", "Changed")).unwrap_err();
            assert!(err.to_string().contains("it's a form field; change it in Word"), "{err}");
        }
    }
}

#[test]
fn edit_refuses_removing_sections_note_links_or_picture_paragraphs() {
    let fixtures = [
        ("<w:p><w:pPr><w:sectPr/></w:pPr><w:r><w:t>section</w:t></w:r></w:p>", EditRefusal::SectionBreak),
        ("<w:p><w:r><w:t>picture</w:t><w:drawing><docPr descr='sample'/></w:drawing></w:r></w:p>", EditRefusal::Picture),
        ("<w:p><w:bookmarkStart w:id='3' w:name='saved'/><w:r><w:t>bookmark</w:t></w:r><w:bookmarkEnd w:id='3'/></w:p>", EditRefusal::RangeMarker),
    ];
    for (body, refusal) in fixtures {
        let body = format!("{body}<w:p><w:r><w:t>keep</w:t></w:r></w:p>");
        assert_eq!(
            attempt(&body, "", &[], |_| "keep\n".into()).unwrap_err(),
            refusal
        );
    }
    let body = "<w:p><w:r><w:t>note</w:t><w:footnoteReference w:id='10'/></w:r></w:p><w:p><w:r><w:t>keep</w:t></w:r></w:p>";
    let related = format!("<Relationship Id='foot' Type='{ID}/footnotes' Target='footnotes.xml'/>");
    let footnotes = format!("<w:footnotes xmlns:w='{WORD}'><w:footnote w:id='10'><w:p><w:r><w:t>Details.</w:t></w:r></w:p></w:footnote></w:footnotes>");
    assert_eq!(
        attempt(body, &related, &[("word/footnotes.xml", &footnotes)], |t| t
            .replace("note[^1]\n", ""))
        .unwrap_err(),
        EditRefusal::NoteMark
    );
    assert!(
        attempt(body, &related, &[("word/footnotes.xml", &footnotes)], |t| t
            .replace("Details", "Reasons"))
        .unwrap()
        .text
        .text
        .contains("[^1]: Reasons.")
    );
}

#[test]
fn edit_reads_and_edits_header_footer_and_note_but_not_a_comment() {
    let body = "<w:p><w:r><w:t>message</w:t><w:commentReference w:id='4'/></w:r></w:p><w:sectPr><w:headerReference r:id='head'/><w:footerReference r:id='foot'/></w:sectPr>";
    let related = format!("<Relationship Id='head' Type='{ID}/header' Target='header1.xml'/><Relationship Id='foot' Type='{ID}/footer' Target='footer1.xml'/><Relationship Id='comment' Type='{ID}/comments' Target='comments.xml'/>");
    let header = format!("<w:hdr xmlns:w='{WORD}'><w:p><w:r><w:t>Above</w:t></w:r></w:p></w:hdr>");
    let footer = format!("<w:ftr xmlns:w='{WORD}'><w:p><w:r><w:t>Below</w:t></w:r></w:p></w:ftr>");
    let comments = format!("<w:comments xmlns:w='{WORD}'><w:comment w:id='4' w:author='Author'><w:p><w:r><w:t>Other words</w:t></w:r></w:p></w:comment></w:comments>");
    let parts = [
        ("word/header1.xml", header.as_str()),
        ("word/footer1.xml", footer.as_str()),
        ("word/comments.xml", comments.as_str()),
    ];
    let result = attempt(body, &related, &parts, |t| {
        t.replace("Above", "Top").replace("Below", "Bottom")
    })
    .unwrap();
    assert!(result
        .text
        .text
        .contains("── header ──\nTop\n\n── footer ──\nBottom"));
    assert_eq!(
        attempt(body, &related, &parts, |t| t
            .replace("Other words", "New words"))
        .unwrap_err(),
        EditRefusal::Comment
    );
}

#[test]
fn edit_inserts_and_deletes_paragraphs_and_uses_localized_heading_styles() {
    let body = "<w:p xmlns:w14='http://schemas.microsoft.com/office/word/2010/wordml' w14:paraId='11223344'><w:pPr><w:spacing w:after='40'/></w:pPr><w:r><w:rPr><w:i/></w:rPr><w:t>start</w:t></w:r></w:p><w:p><w:r><w:t>remove</w:t></w:r></w:p><w:p><w:r><w:t>end</w:t></w:r></w:p>";
    let related = format!("<Relationship Id='styles' Type='{ID}/styles' Target='styles.xml'/>");
    let styles = format!("<w:styles xmlns:w='{WORD}'><w:style w:type='paragraph' w:styleId='customTwenty'><w:name w:val='Überschrift 2'/></w:style></w:styles>");
    let parts = [("word/styles.xml", styles.as_str())];
    let result = attempt(body, &related, &parts, |t| {
        t.replace("start\n", "start\n## New heading\n")
    })
    .unwrap();
    let xml = part(&result.bytes, "word/document.xml");
    assert_eq!(xml.matches("paraId").count(), 1);
    assert!(xml.contains("<w:pStyle w:val=\"customTwenty\"/>"));
    assert_eq!(xml.matches("<w:spacing w:after='40'/>").count(), 2);
    let requested = result.text.text.replace("remove\n", "");
    let result = edit(
        result.bytes,
        EditRequest::new(&result.text.text, &requested),
        &Limits::default(),
    )
    .unwrap();
    assert_eq!(result.text.text, "start\n## New heading\nend\n");
    assert_eq!(
        attempt(body, &related, &parts, |t| t
            .replace("start\n", "start\n### Missing style\n"))
        .unwrap_err(),
        EditRefusal::HeadingMark
    );
}

#[test]
fn edit_list_insertion_renumbers_later_items_but_never_overwrites_their_words() {
    let item = |value| {
        format!("<w:p><w:pPr><w:numPr><w:ilvl w:val='0'/><w:numId w:val='2'/></w:numPr></w:pPr><w:r><w:t>{value}</w:t></w:r></w:p>")
    };
    let body = [item("first"), item("second"), item("third")].concat();
    let related = format!("<Relationship Id='list' Type='{ID}/numbering' Target='numbering.xml'/>");
    let numbering = format!("<w:numbering xmlns:w='{WORD}'><w:abstractNum w:abstractNumId='1'><w:lvl w:ilvl='0'><w:start w:val='1'/><w:numFmt w:val='decimal'/><w:lvlText w:val='%1.'/></w:lvl></w:abstractNum><w:num w:numId='2'><w:abstractNumId w:val='1'/></w:num></w:numbering>");
    let parts = [("word/numbering.xml", numbering.as_str())];
    let result = attempt(&body, &related, &parts, |t| {
        t.replace("2. second", "9. inserted\n2. second")
    })
    .unwrap();
    assert_eq!(
        result.text.text,
        "1. first\n2. inserted\n3. second\n4. third\n"
    );
    assert_eq!(
        result.notes,
        [crate::EditNote::ListNumbersChanged { count: 2 }]
    );
    assert_eq!(
        attempt(&body, &related, &parts, |t| t
            .replace("2. second", "9. second"))
        .unwrap_err(),
        EditRefusal::ListMark
    );
}

#[test]
fn edit_changes_cells_and_adds_rows_but_rejects_columns_and_hidden_cells() {
    let body = "<w:tbl><w:tr><w:tc><w:p><w:r><w:t>Item</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>Price</w:t></w:r></w:p></w:tc></w:tr><w:tr><w:tc><w:p><w:r><w:t>Paper</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>nine</w:t></w:r></w:p></w:tc></w:tr></w:tbl>";
    let result = attempt(body, "", &[], |t| {
        t.replace("nine", "seven").replace(
            "| Paper | seven |\n",
            "| Paper | seven |\n| Pen | eight |\n",
        )
    })
    .unwrap();
    assert_eq!(
        result.text.text,
        "| Item | Price |\n| --- | --- |\n| Paper | seven |\n| Pen | eight |\n"
    );
    assert_eq!(
        attempt(body, "", &[], |t| t
            .replace("| Paper | nine |", "| Paper | nine | New |"))
        .unwrap_err(),
        EditRefusal::TableColumns
    );
    let merged = "<w:tbl><w:tr><w:tc><w:tcPr><w:gridSpan w:val='2'/></w:tcPr><w:p><w:r><w:t>first</w:t></w:r></w:p></w:tc></w:tr></w:tbl>";
    assert_eq!(
        attempt(merged, "", &[], |t| t
            .replace("| first |  |", "| first | hidden |"))
        .unwrap_err(),
        EditRefusal::MergedCell
    );
    let empty = attempt(body, "", &[], |t| t.replace("nine", "")).unwrap();
    assert!(part(&empty.bytes, "word/document.xml")
        .contains("<w:tc><w:p><w:r><w:t></w:t></w:r></w:p></w:tc>"));
}

#[test]
fn edit_mirrors_the_words_of_matching_alternate_text_boxes_using_each_branches_runs() {
    let body = "<w:p><w:r><w:drawing><mc:AlternateContent xmlns:mc='http://schemas.openxmlformats.org/markup-compatibility/2006' xmlns:wps='http://schemas.microsoft.com/office/word/2010/wordprocessingShape' xmlns:v='urn:schemas-microsoft-com:vml'><mc:Choice Requires='wps'><wps:txbx><w:txbxContent><w:p><w:r><w:rPr><w:b/></w:rPr><w:t>street</w:t></w:r></w:p></w:txbxContent></wps:txbx></mc:Choice><mc:Fallback><v:textbox><w:txbxContent><w:p><w:r><w:rPr><w:i/></w:rPr><w:t>st</w:t></w:r><w:r><w:t>reet</w:t></w:r></w:p></w:txbxContent></v:textbox></mc:Fallback></mc:AlternateContent></w:drawing></w:r></w:p>";
    let result = attempt(body, "", &[], |text| text.replace("street", "road")).unwrap();
    let xml = part(&result.bytes, "word/document.xml");
    assert!(xml.contains("<w:b/></w:rPr><w:t>road</w:t>"));
    assert!(xml.contains("<w:i/></w:rPr><w:t>road</w:t></w:r><w:r><w:t></w:t>"));
    let different = body.replace(">reet<", ">all<");
    assert_eq!(
        attempt(&different, "", &[], |text| text.replace("street", "road")).unwrap_err(),
        EditRefusal::AlternateContent
    );
    assert_eq!(
        attempt(body, "", &[], |text| text
            .replace("street\n", "street\nnew line\n"))
        .unwrap_err(),
        EditRefusal::AlternateContent
    );
}

#[test]
fn edit_refuses_a_table_typed_as_text() {
    let body = "<w:p><w:r><w:t>first</w:t></w:r></w:p><w:p><w:r><w:t>last</w:t></w:r></w:p>";
    assert_eq!(
        attempt(body, "", &[], |t| t.replace(
            "first\n",
            "first\n| Item | Price |\n| --- | --- |\n| Paper | nine |\n"
        ))
        .unwrap_err(),
        EditRefusal::NewTable
    );
}

#[test]
fn edit_keeps_the_last_paragraph_of_a_header() {
    let body = "<w:p><w:r><w:t>message</w:t></w:r></w:p><w:sectPr><w:headerReference r:id='head'/></w:sectPr>";
    let related = format!("<Relationship Id='head' Type='{ID}/header' Target='header1.xml'/>");
    let paragraph = |words| format!("<w:p><w:r><w:t>{words}</w:t></w:r></w:p>");
    let header = |body: String| format!("<w:hdr xmlns:w='{WORD}'>{body}</w:hdr>");
    let one = header(paragraph("Above"));
    let refused = attempt(body, &related, &[("word/header1.xml", &one)], |t| {
        t.replace("Above\n", "")
    });
    assert_eq!(refused.unwrap_err(), EditRefusal::LastParagraph);
    let two = header(paragraph("Above") + &paragraph("Below"));
    let edited = attempt(body, &related, &[("word/header1.xml", &two)], |t| {
        t.replace("Above\n", "")
    })
    .unwrap();
    assert_eq!(
        part(&edited.bytes, "word/header1.xml"),
        header(paragraph("Below"))
    );
}
