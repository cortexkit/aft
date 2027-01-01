use super::*;
use std::sync::Arc;

use aft_documents::{Locator, TextBuilder};

fn attachment(outcome: &Outcome, window: Option<&ReadWindow>) -> Option<String> {
    pdf_attachment(outcome, window, false, &scans::Notice::default())
}

fn pdf(page_has_text: &[bool]) -> DocumentText {
    let mut builder = TextBuilder::new(10_000);
    for (index, has_text) in page_has_text.iter().copied().enumerate() {
        let number = index as u32 + 1;
        let label = format!("page {number}");
        builder.begin(PartKind::Page, &label, None, 1, Locator::Page { number });
        if has_text {
            builder.line("This is a made-up offer.");
        } else {
            builder.gap(GapKind::PageWithoutText, Some(label), 1);
        }
    }
    builder.finish(Format::Pdf, Some("Offer".into()))
}

#[test]
fn document_pdf_fallback_distinguishes_scans_text_and_broken_readers() {
    let decide = |pages: &[bool]| attachment(&Outcome::Text(Arc::new(pdf(pages))), None);
    assert_eq!(decide(&[false, false]), Some(PDF_NO_TEXT.into()));
    assert_eq!(decide(&[false, true]), None);
    assert_eq!(decide(&[true]), None);
    for error in [
        DocumentError::ReaderEnded {
            what: "exit".into(),
        },
        DocumentError::Damaged {
            what: "trailer".into(),
        },
        DocumentError::UnpacksTooLarge { limit: 256 << 20 },
    ] {
        assert_eq!(
            attachment(&Outcome::Error(error.clone()), None),
            Some(error.to_string())
        );
    }
    assert_eq!(
        attachment(&Outcome::Error(DocumentError::Protected), None),
        None
    );
    assert_eq!(attachment(&Outcome::Pending, None), None);
}

#[test]
fn document_pdf_fallback_ignores_markers_even_without_scan_gaps() {
    let mut blank = pdf(&[false, false]);
    blank.gaps.clear();
    let decision = attachment(&Outcome::Text(Arc::new(blank)), None);
    assert_eq!(decision, Some(PDF_NO_TEXT.into()));

    let mut mixed = pdf(&[false, false]);
    mixed.gaps.pop();
    let decision = attachment(&Outcome::Text(Arc::new(mixed)), None);
    assert_eq!(decision, Some(PDF_NO_TEXT.into()));
}

/// Page 1 has text in lines 1 to 3, page 2 is a scan in line 4, page 3 has text again.
#[test]
fn document_pdf_with_a_scanned_page_is_attached_only_for_that_page() {
    let mixed = Outcome::Text(Arc::new(pdf(&[true, false, true])));
    let decide = |start, end| {
        let window = ReadWindow {
            start,
            end,
            limit: 2000,
        };
        attachment(&mixed, Some(&window))
    };
    let Outcome::Text(text) = &mixed else {
        unreachable!()
    };
    let scanned = scanned_pages(text, false).collect::<Vec<_>>();
    assert_eq!(scanned.len(), 1);
    let page = scanned[0] as u32;
    assert_eq!(
        decide(page, Some(page.into())),
        Some(PAGES_WITHOUT_TEXT.into())
    );
    assert_eq!(decide(1, None), None, "the whole text");
    assert_eq!(decide(1, Some(1)), None, "the marker of a page with text");
    assert_eq!(decide(page, Some(1)), None, "a range that is refused later");
    assert_eq!(decide(500, None), None, "past the end");
}

/// Where AFT reads scans itself, the file is attached only for a page that it
/// tried and couldn't read.
#[test]
fn document_pdf_is_attached_for_a_scan_that_aft_could_not_read() {
    let decide = |doc: &DocumentText, line, notice: &scans::Notice| {
        let window = ReadWindow {
            start: line,
            end: Some(line.into()),
            limit: 2000,
        };
        let outcome = Outcome::Text(Arc::new(doc.clone()));
        pdf_attachment(&outcome, Some(&window), true, notice)
    };
    let done = scans::Notice::default();
    let mut scan = pdf(&[false, false]);
    assert_eq!(decide(&scan, 1, &scans::Notice::waiting_for(1)), None);
    assert_eq!(
        decide(&scan, 1, &done),
        None,
        "a blank page, page 2 not read"
    );
    scan.gaps[0].kind = GapKind::ScanUnreadable;
    assert_eq!(decide(&scan, 1, &done), Some(SCANS_UNREADABLE.into()));

    let mut mixed = pdf(&[true, false, true]);
    mixed.gaps[0].kind = GapKind::ScanUnreadable;
    let page = scanned_pages(&mixed, true).next().unwrap() as u32;
    assert_eq!(decide(&mixed, page, &done), Some(SCANS_UNREADABLE.into()));
    assert_eq!(decide(&mixed, 1, &done), None);

    let damaged = DocumentError::Damaged {
        what: "trailer".into(),
    };
    assert_eq!(
        pdf_attachment(&Outcome::Error(damaged.clone()), None, true, &done),
        Some(damaged.to_string())
    );
}

#[test]
fn document_read_renders_only_selected_lines_and_their_markers() {
    let req = RawRequest {
        id: "pdf".into(),
        command: "read".into(),
        lsp_hints: None,
        session_id: None,
        params: json!({"start_line":4,"limit":1}),
    };
    let response = render(
        &req,
        &pdf(&[true, true, false]),
        99,
        false,
        &scans::Notice::default(),
        0,
    );
    assert_eq!(response.data["content"], "4: ── page 2 ──\n(PDF, 3 pages, 7 lines of text · lines 4-4 shown · next: startLine 5)\n(Not in the text: page 3 has no text layer.)\n(To see such a page, read only its line, for example startLine 7 and endLine 7. The PDF is then attached.)");
    assert_eq!(
        response.data["parts"],
        json!([{"label":"page 2", "kind":"page", "first_line":4}])
    );
    assert!(response.data.get("attachments").is_none());
    assert!(response.data.get("binary").is_none());
}

#[test]
fn document_read_stays_under_both_reply_limits() {
    let req = RawRequest {
        id: "pdf".into(),
        command: "read".into(),
        lsp_hints: None,
        session_id: None,
        params: json!({"end_line":4500}),
    };
    let mut doc = pdf(&[true]);
    for line in ["a\n".to_owned(), "αβ".repeat(200) + "\n"] {
        doc.text = line.repeat(4500);
        let result = render(&req, &doc, 200, false, &scans::Notice::default(), 0);
        let content = result.data["content"].as_str().unwrap();
        assert!(content.len() <= crate::tool_output::TEXT_LIMIT);
        assert!(content.lines().count() <= crate::tool_output::LINE_LIMIT);
        let next = result.data["end_line"].as_u64().unwrap() + 1;
        assert_eq!(result.data["truncated"], true);
        assert!(content.ends_with(&format!("next: startLine {next})")));
    }
}
