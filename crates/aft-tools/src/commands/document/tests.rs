use super::*;

use aft_documents::{Locator, PartKind, TextBuilder};
use serde_json::json;

use crate::protocol::RawRequest;

#[test]
fn document_open_checks_access_before_content_and_leaves_the_handle_unread() {
    use std::io::Seek;

    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("fake.pdf");
    std::fs::write(&path, "ordinary text").unwrap();
    let err = Opened::open(
        &path,
        false,
        |_| Err(io::ErrorKind::PermissionDenied.into()),
    )
    .err()
    .unwrap();
    assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
    let opened = Opened::open(&path, false, |_| Ok(())).unwrap();
    assert_eq!(opened.metadata().len(), 13);
    let mut handle = opened.file();
    assert_eq!(handle.stream_position().unwrap(), 0);
    assert!(opened.prepare().unwrap().is_none());

    let _mark = aft_base::cloud_files::test_support::mark_cloud_only(&path);
    let err = Opened::open(&path, false, |_| Ok(())).err().unwrap();
    assert!(aft_base::cloud_files::is_cloud_only_error(&err));
    assert!(Opened::open(&path, true, |_| Ok(())).is_ok());
}

#[test]
fn document_cache_does_not_authorize_a_denied_path() {
    let temp = tempfile::tempdir().unwrap();
    let allowed = temp.path().join("visible.docx");
    let denied = temp.path().join("denied.docx");
    let bytes = b"PK\x03\x04fake document";
    std::fs::write(&allowed, bytes).unwrap();
    std::fs::write(&denied, bytes).unwrap();
    let ctx = crate::test_context(
        crate::context::default_language_provider_factory(),
        crate::config::Config {
            project_root: Some(temp.path().to_path_buf()),
            storage_dir: Some(temp.path().join("store")),
            ..Default::default()
        },
    );
    let root = crate::root_cache::cache_root(&ctx.config());
    let key = ContentKey::of(bytes);
    let mut text = TextBuilder::new(1000);
    text.begin(
        PartKind::Heading,
        "Project violet",
        None,
        1,
        Locator::Paragraph {
            entry: "word/document.xml".into(),
            index: 0,
        },
    );
    text.line("# Project violet");
    text.line("Separate from the filename.");
    DocumentReader::global().keep_for_test(&root, key, text.finish(Format::Word, None));
    assert!(matches!(
        DocumentReader::global().known(&root, Format::Word, &key),
        Some(Ok(_))
    ));
    let request = |command: &str, path: &Path| RawRequest {
        id: format!("{command}-document-test"),
        command: command.into(),
        lsp_hints: None,
        session_id: None,
        params: json!({"file":path,"symbols":"Project violet"}),
    };
    let slot = crate::capture::Slot::new(2048);
    let read = {
        let _capture = crate::capture::enter(Some(slot.clone()));
        super::super::read::handle_read(&request("read", &allowed), &ctx)
    };
    assert_eq!(read.data["kind"], "document", "{:?}", read.data);
    assert!(read.data["content"]
        .as_str()
        .unwrap()
        .contains("Project violet"));
    let Some(crate::capture::Facts::Read(facts)) = slot.take() else {
        panic!("expected a document read display record");
    };
    assert_eq!(facts.fields["readKind"], "document");
    assert_eq!(facts.fields["documentFormat"], "word");
    assert_eq!(facts.detail.unwrap()["lines"].as_array().unwrap().len(), 2);
    ctx.update_config(|config| config.sandbox.read_deny = vec![denied.clone()]);
    for (command, handler) in [
        (
            "read",
            super::super::read::handle_read
                as fn(&RawRequest, &crate::context::AppContext) -> Response,
        ),
        ("outline", super::super::outline::handle_outline),
        ("zoom", super::super::zoom::handle_zoom),
    ] {
        let response = handler(&request(command, &denied), &ctx);
        assert!(!response.success, "{command}: {:?}", response.data);
        assert!(!response.data.to_string().contains("Project violet"));
    }
}

#[test]
fn document_zoom_names_the_extracted_cell_overlap_and_missing_rows() {
    use aft_documents::GapKind;
    let mut builder = TextBuilder::new(1024);
    builder.begin(
        PartKind::Sheet,
        "Budget",
        Some("A1:B5"),
        1,
        Locator::Sheet {
            name: "Budget".into(),
            first_row: 1,
            first_column: 1,
        },
    );
    builder.line("| Row | A | B |");
    builder.line("| --- | --- | --- |");
    builder.line("| 1 | fruit | 4 |");
    builder.line("| 2 | trees | 2 |");
    builder.gap(GapKind::RowsLeftOut, Some("Budget".into()), 3);
    let text = builder.finish(Format::Excel, None);
    let zoom = |selector| zoom("zoom", &text, Path::new("costs.xlsx"), selector);
    let selected = zoom("Budget!B1:D4");
    assert_eq!(selected.data["name"], "Budget!B1:B2");
    assert_eq!(
        selected.data["content"],
        "| Row | B |\n| --- | --- |\n| 1 | 4 |\n| 2 | 2 |\n"
    );
    assert_eq!(
        selected.data["document_notice"],
        "Shown: B1:B2. The sheet goes on to row 5, but AFT keeps the first 2 rows."
    );
    let outside = zoom("Budget!C1");
    assert!(!outside.success);
    assert_eq!(
        outside.data["message"],
        "No cells with content in Budget!C1. The extracted text ends at row 2."
    );
    let mut complete = text;
    complete.gaps.clear();
    let outside = super::zoom("zoom", &complete, Path::new("costs.xlsx"), "Budget!E1:F9");
    assert_eq!(
        outside.data["message"],
        "No cells with content in Budget!E1:F9. The sheet uses A1:B5."
    );
}

#[test]
fn document_zoom_selects_pdf_pages_and_suggests_nearest_labels() {
    let mut builder = TextBuilder::new(1024);
    for number in 4..=7 {
        builder.begin(
            PartKind::Page,
            format!("page {number}"),
            None,
            1,
            Locator::Page { number },
        );
        builder.line(&format!("Page {number} text"));
    }
    let text = builder.finish(Format::Pdf, None);
    let zoom = |selector| zoom("zoom", &text, Path::new("offer.pdf"), selector);
    for selector in ["4", "page 4"] {
        let response = zoom(selector);
        assert_eq!(response.data["range"]["start_line"], 1);
        assert_eq!(response.data["content"], "── page 4 ──\nPage 4 text\n\n");
    }
    let response = zoom("pages 4-6");
    assert!(response.data["content"]
        .as_str()
        .unwrap()
        .contains("Page 6 text"));
    assert!(!response.data["content"]
        .as_str()
        .unwrap()
        .contains("Page 7 text"));
    let response = zoom("pge 6");
    assert!(!response.success);
    let message = response.data["message"].as_str().unwrap();
    assert!(message.contains("nearest: [page 6"), "{message}");
}

#[test]
fn document_outline_and_zoom_name_what_the_text_leaves_out() {
    let mut builder = TextBuilder::new(1024);
    for number in [1, 2] {
        let label = format!("page {number}");
        builder.begin(PartKind::Page, &label, None, 1, Locator::Page { number });
        if number == 1 {
            builder.line("A made-up offer.");
        } else {
            builder.gap(
                aft_documents::GapKind::PageWithoutText,
                Some(label.clone()),
                1,
            );
        }
    }
    let text = builder.finish(Format::Pdf, None);
    let note = "(Not in the text: page 2 has no text layer.)";
    let whole = outline(&text, "offer.pdf", Path::new("offer.pdf"), false);
    assert!(whole["text"].as_str().unwrap().ends_with(note), "{whole}");
    let part = |selector| zoom("zoom", &text, Path::new("offer.pdf"), selector).data;
    assert_eq!(part("page 2")["document_notice"], note);
    assert!(part("page 1").get("document_notice").is_none());
}
