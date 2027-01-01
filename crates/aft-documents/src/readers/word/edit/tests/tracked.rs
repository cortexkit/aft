use std::collections::HashSet;

use super::{part, ID, WORD};
use crate::readers::word::edit::{edit, revisions, Result};
use crate::readers::word::W;
use crate::{EditAuthor, EditRefusal, EditRequest, EditedDocument, Format, Limits};

pub(super) const AUTHOR: EditAuthor<'static> = EditAuthor {
    name: "Alex & Jo \"AJ\"",
    date: "2026-12-31T22:30:00Z",
};
const MAIN: &str = "word/document.xml";

pub(super) fn document(body: &str, related: &str, extras: &[(&str, &str)]) -> Vec<u8> {
    let settings = format!("<w:settings xmlns:w='{WORD}'><w:trackRevisions/></w:settings>");
    let mut parts = vec![("word/settings.xml", settings.as_str())];
    parts.extend_from_slice(extras);
    super::document(body, related, &parts)
}

fn tracked(body: &str, new: &str) -> Result<EditedDocument> {
    let bytes = document(body, "", &[]);
    let old = crate::read(Format::Word, &bytes, &Limits::default())
        .unwrap()
        .text;
    let output = edit(
        bytes,
        EditRequest::new(&old, new).with_author(AUTHOR),
        &Limits::default(),
    )?;
    assert_eq!(output.text.text, new);
    assert_rejects_to(&output.bytes, &old);
    Ok(output)
}

pub(super) fn assert_rejects_to(bytes: &[u8], old: &str) {
    let limits = Limits::default();
    let mut package = crate::package::Package::open(bytes, &limits).unwrap();
    let names = package.xml_part_names().unwrap();
    let mut ids = HashSet::new();
    for name in &names {
        for node in package.xml(name).unwrap().descendants() {
            if node.attr(W, "author") == Some(AUTHOR.name) {
                assert_eq!(node.attr(W, "date"), Some(AUTHOR.date));
                assert!(ids.insert(node.attr(W, "id").unwrap().parse().unwrap()));
            }
        }
    }
    assert!(!ids.is_empty());
    let back =
        revisions::read_rejected(bytes, names.iter().map(String::as_str), &ids, &limits).unwrap();
    assert_eq!(back.text, old);
}

#[test]
fn tracked_generated_single_line_edits_prove_both_versions() {
    super::generated_edits(true);
}

#[test]
fn tracked_splits_formatted_text_and_preserves_surrounding_xml() {
    let untouched = "<!--out of range--><w:r w:rsidR='BEEF'><w:t>outside</w:t></w:r>";
    let body = format!("<w:p><w:r w:rsidR='BEEF'><w:rPr><w:b/><w:rPrChange w:id='2' w:author='Before'><w:rPr><w:i/></w:rPr></w:rPrChange></w:rPr><w:t xml:space='preserve'>Keep &amp; thirty days. </w:t></w:r>{untouched}</w:p>");
    let result = tracked(&body, "Keep & fourteen days. outside\n").unwrap();
    let xml = part(&result.bytes, MAIN);
    assert!(xml.contains(untouched));
    let mut package = crate::package::Package::open(&result.bytes, &Limits::default()).unwrap();
    let tree = package.xml(MAIN).unwrap();
    let del = tree.descendant(W, "del").unwrap().child(W, "r").unwrap();
    assert_eq!(del.child(W, "delText").unwrap().text(), "thirty");
    let ins = tree.descendant(W, "ins").unwrap().child(W, "r").unwrap();
    assert_eq!(ins.child(W, "t").unwrap().text(), "fourteen");
    assert!(ins.child(W, "rPr").unwrap().child(W, "b").is_some());
    assert!(ins.descendant(W, "rPrChange").is_none());
    assert!(xml.contains("<w:rPrChange w:id='2' w:author='Before'>"));
    assert!(xml.contains("Keep &amp; "));
}

#[test]
fn tracked_changes_split_someone_elses_insertion_inside_a_hyperlink() {
    let body = "<w:p><w:hyperlink w:anchor='map'><w:ins w:id='0' w:author='Before' w:date='2026-12-30T09:00:00Z'><w:r><w:t>Old street map</w:t></w:r></w:ins></w:hyperlink></w:p>";
    let result = tracked(body, "[Old city map](#map)\n").unwrap();
    let mut package = crate::package::Package::open(&result.bytes, &Limits::default()).unwrap();
    let tree = package.xml(MAIN).unwrap();
    let link = tree.descendant(W, "hyperlink").unwrap();
    let ins: Vec<_> = link.children(W, "ins").collect();
    assert_eq!(ins.len(), 3);
    assert_eq!(ins[0].attr(W, "id"), Some("0"));
    assert_eq!(
        ins[0]
            .child(W, "del")
            .unwrap()
            .descendant(W, "delText")
            .unwrap()
            .text(),
        "street"
    );
    assert_eq!(ins[1].attr(W, "author"), Some(AUTHOR.name));
    assert_eq!(ins[2].attr(W, "author"), Some("Before"));
    assert_ne!(ins[2].attr(W, "id"), ins[0].attr(W, "id"));
}

#[test]
fn tracked_controls_are_removed_and_inserted_as_run_elements() {
    for (removed, added, new) in [("tab", "br", "one<br>two\n"), ("br", "tab", "one\ttwo\n")] {
        let body = format!("<w:p><w:r><w:t>one</w:t><w:{removed}/><w:t>two</w:t></w:r></w:p>");
        let result = tracked(&body, new).unwrap();
        let mut package = crate::package::Package::open(&result.bytes, &Limits::default()).unwrap();
        let tree = package.xml(MAIN).unwrap();
        assert!(tree
            .descendants()
            .any(|node| node.is(W, "ins") && node.descendant(W, added).is_some()));
        assert!(tree
            .descendants()
            .any(|node| node.is(W, "del") && node.descendant(W, removed).is_some()));
    }
}

#[test]
fn tracked_addressed_append_only_changes_the_neighbor_paragraph_mark() {
    use aft_base::line_changes::LineChange;

    let plain = "<w:r w:rsidR='BEEF'><w:rPr><w:i/></w:rPr><w:t>Last</w:t></w:r>";
    let body = format!("<w:p><w:pPr><w:rPr/></w:pPr><!--preserve-->{plain}</w:p>");
    let bytes = document(&body, "", &[]);
    let changes = [LineChange {
        old: 1..1,
        new: 1..2,
    }];
    let output = edit(
        bytes,
        EditRequest::new("Last\n", "Last\nAdded\n")
            .with_line_changes(&changes)
            .with_author(AUTHOR),
        &Limits::default(),
    )
    .unwrap();
    let xml = part(&output.bytes, MAIN);
    assert!(
        xml.contains(&format!("</w:rPr></w:pPr><!--preserve-->{plain}</w:p>")),
        "{xml}"
    );
    assert_rejects_to(&output.bytes, "Last\n");
}

#[test]
fn tracked_word_paragraph_removal_keeps_its_equation_until_accepted() {
    let body = "<w:p><w:r><w:t>Cost </w:t></w:r><m:oMath xmlns:m='http://schemas.openxmlformats.org/officeDocument/2006/math'><m:r><m:t>x+y</m:t></m:r></m:oMath></w:p><w:p><w:r><w:t>Keep</w:t></w:r></w:p>";
    let output = tracked(body, "Keep\n").unwrap();
    assert!(part(&output.bytes, MAIN).contains("<m:t>x+y</m:t>"));
}

#[test]
fn tracked_paragraph_changes_mark_runs_and_the_right_breaks() {
    let p = |value| format!("<w:p><w:r><w:t>{value}</w:t></w:r></w:p>");
    let body = p("First") + &p("Middle") + &p("Last");
    for (new, marks) in [
        (
            "First\nAdded\nMiddle\nLast\n",
            [None, Some("ins"), None, None].as_slice(),
        ),
        (
            "First\nMiddle\nLast\nAdded\n",
            [None, None, Some("ins"), None].as_slice(),
        ),
        ("First\nLast\n", [None, Some("del"), None].as_slice()),
        ("First\nMiddle\n", [None, Some("del"), None].as_slice()),
    ] {
        let output = tracked(&body, new).unwrap();
        let mut package = crate::package::Package::open(&output.bytes, &Limits::default()).unwrap();
        let tree = package.xml(MAIN).unwrap();
        let body = tree.child(W, "body").unwrap();
        assert_eq!(
            body.children(W, "p")
                .map(|p| crate::readers::word::paragraphs::mark(p).map(|mark| mark.name.as_str()))
                .collect::<Vec<_>>(),
            marks
        );
    }
    let output = tracked(&p("Only paragraph"), "").unwrap();
    let mut package = crate::package::Package::open(&output.bytes, &Limits::default()).unwrap();
    let tree = package.xml(MAIN).unwrap();
    let remaining = tree.descendant(W, "p").unwrap();
    assert!(remaining.child(W, "del").is_some());
    assert!(crate::readers::word::paragraphs::mark(remaining).is_none());
}

#[test]
fn tracked_paragraph_marks_come_before_the_marks_other_properties() {
    let p = |properties, value| {
        format!(
            "<w:p><w:pPr><w:rPr>{properties}</w:rPr></w:pPr><w:r><w:t>{value}</w:t></w:r></w:p>"
        )
    };
    let bold = "<w:b/><w:sz w:val='28'/>";
    let another = "<w:ins w:id='7' w:author='Before'/><w:b/>";
    let body = p(bold, "First") + &p(another, "Middle") + &p(bold, "Gone") + &p(bold, "Last");
    for (new, first, count) in [
        ("First\nAdded\nMiddle\nGone\nLast\n", "ins", 2),
        ("First\nMiddle\nLast\n", "del", 1),
    ] {
        let output = tracked(&body, new).unwrap();
        let mut package = crate::package::Package::open(&output.bytes, &Limits::default()).unwrap();
        let tree = package.xml(MAIN).unwrap();
        let properties: Vec<Vec<_>> = tree
            .descendants()
            .filter(|node| node.is(W, "pPr"))
            .map(|node| {
                let run = node.child(W, "rPr").unwrap();
                run.elements().map(|child| child.name.as_str()).collect()
            })
            .collect();
        assert_eq!(
            properties.iter().filter(|names| names[0] == first).count(),
            count,
            "{properties:?}"
        );
        for names in properties {
            assert!(
                !names[1..].iter().any(|name| matches!(*name, "ins" | "del")),
                "{names:?}"
            );
        }
    }
}

#[test]
fn tracked_can_append_heading_then_plain_text_but_cannot_replace_the_final_marks_look() {
    let body = "<w:p><w:r><w:t>Start</w:t></w:r></w:p>";
    let related = format!("<Relationship Id='styles' Type='{ID}/styles' Target='styles.xml'/>");
    let styles = format!("<w:styles xmlns:w='{WORD}'><w:style w:type='paragraph' w:styleId='customTwenty'><w:name w:val='Überschrift 2'/></w:style></w:styles>");
    let bytes = document(body, &related, &[("word/styles.xml", &styles)]);
    let run = |new| {
        edit(
            bytes.clone(),
            EditRequest::new("Start\n", new).with_author(AUTHOR),
            &Limits::default(),
        )
    };
    let output = run("Start\n## End heading\nEnd words\n").unwrap();
    assert_eq!(output.text.text, "Start\n## End heading\nEnd words\n");
    assert_rejects_to(&output.bytes, "Start\n");
    assert_eq!(
        run("Start\n## End heading\n").unwrap_err(),
        EditRefusal::TrackedLastInsert
    );
    let styled =
        format!("{body}<w:p><w:pPr><w:jc w:val='center'/></w:pPr><w:r><w:t>End</w:t></w:r></w:p>");
    assert_eq!(
        tracked(&styled, "Start\n").unwrap_err(),
        EditRefusal::TrackedLastRemove
    );
}

#[test]
fn tracked_inserted_row_marks_its_properties_and_cell_runs() {
    let output = tracked("<w:tbl><w:tr><w:trPr><w:cantSplit/></w:trPr><w:tc><w:p><w:r><w:t>item</w:t></w:r></w:p></w:tc></w:tr></w:tbl>",
        "| item |\n| --- |\n| another |\n").unwrap();
    let mut package = crate::package::Package::open(&output.bytes, &Limits::default()).unwrap();
    let tree = package.xml(MAIN).unwrap();
    let row = tree
        .descendant(W, "tbl")
        .unwrap()
        .children(W, "tr")
        .nth(1)
        .unwrap();
    let props = row.child(W, "trPr").unwrap();
    assert!(props.child(W, "cantSplit").is_some());
    assert!(props.child(W, "ins").is_some());
    let p = row.descendant(W, "p").unwrap();
    assert_eq!(
        p.child(W, "ins")
            .unwrap()
            .descendant(W, "t")
            .unwrap()
            .text(),
        "another"
    );
    assert!(crate::readers::word::paragraphs::mark(p).is_none());
}

#[test]
fn tracked_ids_avoid_annotations_in_other_parts_and_direct_edits_ignore_the_author() {
    let body = "<w:p><w:pPr><w:pPrChange w:id='2' w:author='Before'><w:pPr/></w:pPrChange></w:pPr><w:r><w:t>old</w:t></w:r></w:p><w:p><w:r><w:t>end</w:t></w:r></w:p>";
    let comments = format!(
        "<w:comments xmlns:w='{WORD}'><w:comment w:id='00'/><w:comment w:id='+1'/></w:comments>"
    );
    let output = edit(
        document(body, "", &[("word/comments.xml", &comments)]),
        EditRequest::new("old\nend\n", "new\nadded\nend\n").with_author(AUTHOR),
        &Limits::default(),
    )
    .unwrap();
    let xml = part(&output.bytes, MAIN);
    assert_eq!(xml.matches("pPrChange w:id='2'").count(), 1);
    assert_rejects_to(&output.bytes, "old\nend\n");
    let mut package = crate::package::Package::open(&output.bytes, &Limits::default()).unwrap();
    assert!(package
        .xml(MAIN)
        .unwrap()
        .descendants()
        .filter(|n| n.attr(W, "author") == Some(AUTHOR.name))
        .all(|n| n.attr(W, "id").unwrap().parse::<i32>().unwrap() > 2));
    let plain = super::document(body, "", &[]);
    let request = EditRequest::new("old\nend\n", "new\nend\n");
    let invalid = EditAuthor {
        name: "\0",
        date: "not a date",
    };
    let direct = edit(plain.clone(), request, &Limits::default()).unwrap();
    assert_eq!(
        edit(plain, request.with_author(invalid), &Limits::default())
            .unwrap()
            .bytes,
        direct.bytes
    );
    assert_eq!(
        edit(
            document(body, "", &[]),
            request.with_author(invalid),
            &Limits::default()
        )
        .unwrap_err(),
        EditRefusal::TrackingAuthor
    );
}

#[test]
fn tracked_refuses_alternate_content() {
    let body = "<w:p xmlns:mc='http://schemas.openxmlformats.org/markup-compatibility/2006'><mc:AlternateContent><mc:Choice Requires='w'><w:r><w:t>old</w:t></w:r></mc:Choice><mc:Fallback><w:r><w:t>old</w:t></w:r></mc:Fallback></mc:AlternateContent></w:p>";
    assert_eq!(
        tracked(body, "new\n").unwrap_err(),
        EditRefusal::AlternateContent
    );
}

#[test]
fn word_reader_joins_paragraphs_at_deleted_marks_even_with_visible_text() {
    let bytes = super::document("<w:p><w:pPr><w:rPr><w:del w:id='1' w:author='Before'/></w:rPr></w:pPr><w:r><w:t xml:space='preserve'>Joined </w:t></w:r></w:p><w:p><w:r><w:t>words</w:t></w:r></w:p><w:p><w:pPr><w:rPr><w:del w:id='2' w:author='Before'/></w:rPr></w:pPr><w:del w:id='3' w:author='Before'><w:r><w:delText>Empty</w:delText></w:r></w:del></w:p><w:p><w:r><w:t>Next line</w:t></w:r></w:p>", "", &[]);
    let read = crate::read(Format::Word, &bytes, &Limits::default()).unwrap();
    assert_eq!(read.text, "Joined words\nNext line\n");
}

#[test]
fn tracked_rejection_proof_fails_even_if_the_accepted_text_is_right() {
    // The writer recorded new text, but omitted the old text's deletion mark.
    let bytes = document(
        "<w:p><w:ins w:id='2' w:author='Author'><w:r><w:t>new</w:t></w:r></w:ins></w:p>",
        "",
        &[],
    );
    let limits = Limits::default();
    assert_eq!(
        crate::read(Format::Word, &bytes, &limits).unwrap().text,
        "new\n"
    );
    assert_eq!(
        revisions::prove_rejected(
            &bytes,
            &[MAIN.into()],
            &HashSet::from([2]),
            "old\n",
            &limits
        ),
        Err(EditRefusal::ProofText)
    );
}

#[test]
fn tracked_word_edits_in_a_header_and_the_body_prove_one_rejection() {
    let body = "<w:p><w:ins w:id='0' w:author='Someone'><w:r><w:t>old body</w:t></w:r></w:ins></w:p><w:sectPr><w:headerReference r:id='head'/></w:sectPr>";
    let related = format!("<Relationship Id='head' Type='{ID}/header' Target='header1.xml'/>");
    let header =
        format!("<w:hdr xmlns:w='{WORD}'><w:p><w:r><w:t>old header</w:t></w:r></w:p></w:hdr>");
    let bytes = document(body, &related, &[("word/header1.xml", &header)]);
    let limits = Limits::default();
    let old = crate::read(Format::Word, &bytes, &limits).unwrap().text;
    let new = old.replace("old", "updated");
    let output = edit(
        bytes,
        EditRequest::new(&old, &new).with_author(AUTHOR),
        &limits,
    )
    .unwrap();
    assert_eq!(output.text.text, new);
    assert_rejects_to(&output.bytes, &old);
}

#[test]
fn tracked_marks_in_default_namespace_strict_word_have_qualified_attributes() {
    let strict = "http://purl.oclc.org/ooxml/wordprocessingml/main";
    let body = format!(
        "<document xmlns='{strict}'><body><p><r><t>old words</t></r></p></body></document>"
    );
    let bytes = document("", "", &[]);
    let limits = Limits::default();
    let bytes = crate::edit::zip::replace(
        &bytes,
        [(MAIN.into(), body.into_bytes())].into(),
        limits.file_bytes,
    )
    .unwrap();
    let revised = edit(
        bytes,
        EditRequest::new("old words\n", "new words\n").with_author(AUTHOR),
        &limits,
    )
    .unwrap();
    assert_eq!(revised.text.text, "new words\n");
    assert!(part(&revised.bytes, MAIN).contains(&format!("xmlns:aftrev=\"{strict}\" aftrev:id=")));
    assert_rejects_to(&revised.bytes, "old words\n");
}
