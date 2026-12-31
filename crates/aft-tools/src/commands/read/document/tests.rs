use super::*;
use std::sync::Arc;

use aft_documents::{Locator, TextBuilder};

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
fn document_pdf_fallback_with_no_reader_preserves_legacy_attachment() {
    assert_eq!(
        pdf_attachment(&Outcome::Error(DocumentError::NotSupported)),
        Some(None)
    );
    if !Format::Pdf.has_reader() {
        let root = tempfile::tempdir().unwrap();
        let bytes = b"%PDF-1.7\nfake PDF\n";
        let input = Input::prepare(Path::new("fake.pdf"), bytes, &mut &[][..], None)
            .unwrap()
            .unwrap();
        let req = RawRequest {
            id: "pdf".into(),
            command: "read".into(),
            lsp_hints: None,
            session_id: None,
            params: json!({"start_line":9}),
        };
        assert_eq!(
            read(&req, root.path(), input).data,
            super::super::handle_pdf_media(&req.id, bytes.to_vec()).data
        );
    }
}

#[test]
fn document_pdf_fallback_distinguishes_scans_text_and_broken_readers() {
    let decide = |pages: &[bool]| pdf_attachment(&Outcome::Text(Arc::new(pdf(pages))));
    assert_eq!(decide(&[false, false]), Some(Some(PDF_NO_TEXT.into())));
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
            pdf_attachment(&Outcome::Error(error.clone())),
            Some(Some(error.to_string()))
        );
    }
    assert_eq!(
        pdf_attachment(&Outcome::Error(DocumentError::Protected)),
        None
    );
    assert_eq!(pdf_attachment(&Outcome::Pending), None);
}

#[test]
fn document_pdf_fallback_ignores_markers_even_without_scan_gaps() {
    let mut blank = pdf(&[false, false]);
    blank.gaps.clear();
    let decision = pdf_attachment(&Outcome::Text(Arc::new(blank)));
    assert_eq!(decision, Some(Some(PDF_NO_TEXT.into())));

    let mut mixed = pdf(&[false, false]);
    mixed.gaps.pop();
    let decision = pdf_attachment(&Outcome::Text(Arc::new(mixed)));
    assert_eq!(decision, Some(Some(PDF_NO_TEXT.into())));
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
    let response = render(&req, &pdf(&[true, true, false]), 99);
    assert_eq!(response.data["content"], "4: ── page 2 ──\n(PDF, 3 pages, 7 lines of text · lines 4-4 shown · next: startLine 5)\n(Not in the text: page 3 has no text layer.)");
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
        let result = render(&req, &doc, 200);
        let content = result.data["content"].as_str().unwrap();
        assert!(content.len() <= crate::tool_output::TEXT_LIMIT);
        assert!(content.lines().count() <= crate::tool_output::LINE_LIMIT);
        let next = result.data["end_line"].as_u64().unwrap() + 1;
        assert_eq!(result.data["truncated"], true);
        assert!(content.ends_with(&format!("next: startLine {next})")));
    }
}
