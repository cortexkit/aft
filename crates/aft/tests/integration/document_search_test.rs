use super::{
    configure_grep, grep, office, slides, tool, word_with_body, xlsx_with_omitted_tail,
    xlsx_with_rows, zip, AftProcess, R, RELS, W,
};
use serde_json::{json, Value};
use std::fs;

fn search(aft: &mut AftProcess, params: Value) -> Value {
    let mut request = json!({"id":"doc-search", "command":"semantic_search"});
    request
        .as_object_mut()
        .unwrap()
        .extend(params.as_object().unwrap().clone());
    aft.send(&request.to_string())
}

fn git(root: &std::path::Path, args: &[&str]) {
    let run = std::process::Command::new("git")
        .current_dir(root)
        .args(args)
        .output()
        .unwrap();
    assert!(run.status.success(), "{run:?}");
}

fn wait_for_text_index(aft: &mut AftProcess) {
    let start = std::time::Instant::now();
    loop {
        let status = aft.send(r#"{"id":"document-index-status","command":"status"}"#);
        if status["search_index"]["status"] == "ready" {
            break;
        }
        assert!(
            start.elapsed() < std::time::Duration::from_secs(30),
            "{status}"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

#[test]
fn document_search_reports_omitted_documents_in_a_named_git_folder() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    git(&root, &["init", "--quiet"]);
    fs::write(root.join(".gitignore"), "ignored/\n").unwrap();
    for folder in ["docs", "untracked", "ignored"] {
        fs::create_dir(root.join(folder)).unwrap();
        fs::write(
            root.join(folder).join("notes.pdf"),
            include_bytes!("../fixtures/document-two-pages.pdf"),
        )
        .unwrap();
        fs::write(root.join(folder).join("book.epub"), super::epub()).unwrap();
    }
    fs::write(root.join("docs/code.rs"), "fn unrelated() {}\n").unwrap();
    git(&root, &["add", "docs", ".gitignore"]);
    let mut warm = AftProcess::spawn();
    configure_grep(&mut warm, &root, true, &[]);
    wait_for_text_index(&mut warm);
    let mut cold = AftProcess::spawn();
    configure_grep(&mut cold, &root, false, &[]);
    let outside = tempfile::tempdir().unwrap();
    let mut external = AftProcess::spawn();
    configure_grep(&mut external, outside.path(), false, &[]);

    let mut sessions = [warm, cold, external];
    let mut failures = Vec::new();
    for (session, label, path) in [
        (0, "absolute with ready index", json!(root.join("docs"))),
        (0, "relative with ready index", json!("docs")),
        (1, "relative with no index", json!("untracked")),
        (1, "ignored with no index", json!(root.join("ignored"))),
        (2, "external with no index", json!(root.join("untracked"))),
    ] {
        for name in ["grep", "search"] {
            let reply = tool(
                &mut sessions[session],
                name,
                json!({"path":path, "pattern":"copper telescope"}),
            );
            if !reply["text"].as_str().is_some_and(|text| {
                text.contains("2 documents (EPUB, PDF) weren't searched")
                    && text.contains(if name == "grep" {
                        "`include`"
                    } else {
                        "`path`"
                    })
            }) {
                failures.push(format!("{label} {name}: {reply}"));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn document_search_in_git_uses_the_same_mail_lines_as_read() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    git(&root, &["init", "--quiet"]);
    let mail = concat!(
        "Delivered-To: admin@example.org\r\nX-Provider: Test\r\nX-Spam: no\r\n",
        "From: admin@example.org\r\nTo: info@example.org\r\nSubject: Die =?utf-8?q?Gr=C3=B6=C3=9Fe?= der Welt\r\n",
        "MIME-Version: 1.0\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nInvoice issued backlogitem.\r\n",
    );
    fs::write(root.join("receipt.eml"), mail).unwrap();
    fs::write(
        root.join("saved.mbox"),
        format!("From admin@example.org Tue Jan  5 15:10:00 2027\n{mail}"),
    )
    .unwrap();
    fs::write(
        root.join("plain.eml"),
        "Not an email; another backlogitem.\n",
    )
    .unwrap();
    fs::write(root.join("plain.mbox"), "No mailbox here; a backlogitem.\n").unwrap();
    fs::write(root.join("normal.rs"), "// A code backlogitem.\n").unwrap();
    git(&root, &["add", "."]);
    for indexed in [false, true] {
        let mut aft = AftProcess::spawn();
        configure_grep(&mut aft, &root, indexed, &[]);
        if indexed {
            wait_for_text_index(&mut aft);
        }
        let literal = tool(&mut aft, "grep", json!({"pattern":"backlogitem"}));
        assert_eq!(literal["total_matches"], 5, "{literal}");
        let ranked = tool(&mut aft, "search", json!({"pattern":"Die Größe der Welt"}));
        assert_eq!(ranked["result_count"], 2, "{ranked}");
        for name in [
            "receipt.eml",
            "saved.mbox",
            "plain.eml",
            "plain.mbox",
            "normal.rs",
        ] {
            let hit = literal["matches"]
                .as_array()
                .unwrap()
                .iter()
                .find(|hit| hit["file"].as_str().unwrap().ends_with(name))
                .unwrap();
            if ["plain.eml", "plain.mbox", "normal.rs"].contains(&name) {
                assert_eq!(hit["line"], 1, "{hit}");
                assert!(hit.get("place").is_none(), "{hit}");
            } else {
                let read = tool(&mut aft, "read", json!({"path":root.join(name)}));
                let expected = format!("{}: Invoice issued backlogitem.", hit["line"]);
                assert!(
                    read["content"].as_str().unwrap().contains(&expected),
                    "{read}; {hit}"
                );
                assert!(hit["place"].is_string(), "{hit}");
            }
        }
        assert!(!ranked.to_string().contains("Gr=C3=B6=C3=9Fe"), "{ranked}");
        let ranked = tool(&mut aft, "search", json!({"query":"Die Größe der Welt"}));
        assert_eq!(ranked["result_count"], 2, "{ranked}");
        assert!(
            ranked["results"]
                .as_array()
                .unwrap()
                .iter()
                .all(|hit| hit["lane"] == "document"),
            "{ranked}"
        );
        let saved = aft_documents::list_storage::load(&aft.cache_dir().join("aft"), &root)
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .unwrap();
        for name in ["receipt.eml", "saved.mbox"] {
            let identity = &saved["entries"][name]["identity"]["Document"];
            assert!(
                identity["content"].is_array() && identity["trigrams"].is_string(),
                "{saved}"
            );
        }
        assert_eq!(
            tool(&mut aft, "grep", json!({"pattern":"Delivered-To:"}))["total_matches"],
            0
        );
    }
}

#[test]
fn document_search_and_grep_find_text_across_a_sheet_cell_break() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("address.xlsx");
    fs::write(
        &file,
        xlsx_with_rows(
            "<row r='2'><c r='A2' t='inlineStr'><is><t>Flat 2\nOld Street</t></is></c></row>",
        ),
    )
    .unwrap();
    let mut aft = AftProcess::spawn();
    configure_grep(&mut aft, dir.path(), false, &[]);
    let pattern = "Flat 2<br>Old Street";
    let result = grep(&mut aft, pattern, json!({"path": file}));
    assert_eq!(result["matches"][0]["place"], "Budget!A2", "{result}");
    let result = search(&mut aft, json!({"path": file, "pattern":pattern}));
    assert_eq!(result["results"][0]["place"], "Budget!A2", "{result}");
    assert!(
        result["text"].as_str().unwrap().contains(pattern),
        "{result}"
    );
}

#[test]
fn document_search_and_grep_use_word_header_and_footer_parts() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("letter.docx");
    let bytes = office(
        "wordprocessingml.document",
        &format!(
            r#"<w:document xmlns:w="{W}" xmlns:r="{R}"><w:body>
        <w:p><w:pPr><w:outlineLvl w:val="0"/></w:pPr><w:r><w:t>Bibliography</w:t></w:r></w:p>
        <w:p><w:r><w:t>Header:</w:t></w:r></w:p>
        <w:p><w:r><w:t>Ordinary body text</w:t></w:r></w:p>
        <w:sectPr><w:headerReference w:type="default" r:id="h"/><w:footerReference w:type="default" r:id="f"/></w:sectPr>
        </w:body></w:document>"#
        ),
        &[
            (
                "content/_rels/main.xml.rels",
                &format!(
                    r#"<Relationships xmlns="{RELS}"><Relationship Id="h" Type="{R}/header" Target="header.xml"/><Relationship Id="f" Type="{R}/footer" Target="footer.xml"/></Relationships>"#
                ),
            ),
            (
                "content/header.xml",
                &format!(
                    r#"<w:hdr xmlns:w="{W}"><w:p><w:r><w:t>Corporate letterhead</w:t></w:r></w:p></w:hdr>"#
                ),
            ),
            (
                "content/footer.xml",
                &format!(
                    r#"<w:ftr xmlns:w="{W}"><w:p><w:r><w:t>Confidential notice</w:t></w:r></w:p></w:ftr>"#
                ),
            ),
        ],
    );
    fs::write(&file, bytes).unwrap();
    let mut aft = AftProcess::spawn();
    configure_grep(&mut aft, dir.path(), false, &[]);
    for (query, place) in [
        ("Corporate", "header"),
        ("Confidential", "footer"),
        ("Ordinary", "Bibliography"),
    ] {
        let result = search(&mut aft, json!({"path": file, "query":query}));
        assert_eq!(result["results"][0]["place"], place, "{result}");
        let result = grep(&mut aft, query, json!({"path": file}));
        assert_eq!(result["matches"][0]["place"], place, "{result}");
    }
    assert_eq!(
        grep(&mut aft, "── header ──", json!({"path": file}))["total_matches"],
        0
    );
}

#[test]
fn document_search_keeps_pdf_silent_in_git_until_it_is_named() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    assert!(std::process::Command::new("git")
        .args(["init", "--quiet"])
        .arg(root)
        .status()
        .unwrap()
        .success());
    let file = root.join("telescope.pdf");
    fs::write(&file, include_bytes!("../fixtures/document-two-pages.pdf")).unwrap();
    let mut aft = AftProcess::spawn();
    configure_grep(&mut aft, root, false, &[]);
    let implicit = search(&mut aft, json!({"pattern":"copper telescope"}));
    assert_eq!(implicit["results"], json!([]), "{implicit}");
    assert!(implicit.get("documents_pending").is_none());
    let named = search(&mut aft, json!({"path": file, "query":"copper telescope"}));
    let hit = &named["results"][0];
    assert_eq!(hit["lane"], "document", "{named}");
    assert_eq!(hit["place"], "page 2");
    assert!(named["text"].as_str().unwrap().contains("[page 2]"));
    assert!(named.get("document_meaning").is_none());
    assert!(!aft
        .cache_dir()
        .join("aft")
        .join(aft_index::document_plane::DIRECTORY)
        .exists());
}

#[test]
fn document_search_mixes_exact_text_and_document_rows_and_pages_them() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(
        root.join("contract.docx"),
        word_with_body("The lease deposit is paid by the tenant."),
    )
    .unwrap();
    fs::write(
        root.join("contract.txt"),
        "The lease deposit is refundable.\n",
    )
    .unwrap();
    let mut aft = AftProcess::spawn();
    configure_grep(&mut aft, root, false, &[]);
    let full = search(&mut aft, json!({"query":"lease deposit", "top_k":5}));
    assert_eq!(full["result_count"], 2, "{full}");
    assert!(
        full["results"][0]["file"]
            .as_str()
            .unwrap()
            .ends_with("contract.txt"),
        "{full}"
    );
    assert_eq!(full["results"][1]["lane"], "document", "{full}");
    let second = search(
        &mut aft,
        json!({"query":"lease deposit", "top_k":1, "offset":1}),
    );
    assert_eq!(second["results"][0], full["results"][1], "{second}");
}

#[test]
fn document_search_pattern_lists_every_line_of_a_text_file_beside_a_document() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    fs::write(
        root.join("code.ts"),
        "export function DuplicateItem() {}\n\nexport const first = DuplicateItem();\n\nexport const second = DuplicateItem();\n",
    )
    .unwrap();
    fs::write(root.join("many.txt"), "DuplicateItem\n".repeat(12)).unwrap();
    fs::write(root.join("once.txt"), "head\nDuplicateItem 222\n").unwrap();
    fs::write(
        root.join("notes.docx"),
        word_with_body("DuplicateItem in a document"),
    )
    .unwrap();
    let mut aft = AftProcess::spawn();
    configure_grep(&mut aft, &root, true, &[]);
    wait_for_text_index(&mut aft);
    let found = search(&mut aft, json!({"pattern":"DuplicateItem"}));
    let text = found["text"].as_str().unwrap();
    for listed in [
        "code.ts\n      1: export function DuplicateItem() {}\n      3: export const first = DuplicateItem();\n      5: export const second = DuplicateItem();",
        "many.txt\n      1: DuplicateItem\n",
        "      +7 more in this file",
        "once.txt:2\n      DuplicateItem 222",
        "notes.docx:2 [Field notes]\n      2: DuplicateItem in a document",
        "Besides documents, 3 files match (16 matching lines)",
    ] {
        assert!(text.contains(listed), "{listed}\n---\n{text}");
    }
}

#[test]
fn document_search_finds_pattern_beside_multilingual_question_and_names_unreadable() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(
        root.join("rent.docx"),
        word_with_body("İş yeri kirasının bedeli. Registration 3CDE."),
    )
    .unwrap();
    fs::write(
        root.join("broken.pdf"),
        b"%PDF-1.7\nthis is not a readable PDF",
    )
    .unwrap();
    let mut aft = AftProcess::spawn();
    configure_grep(&mut aft, root, false, &[]);
    let reply = search(
        &mut aft,
        json!({"query":"iş yeri kira bedeli", "pattern":"3CDE"}),
    );
    assert_eq!(reply["results"][0]["lane"], "document", "{reply}");
    assert_eq!(reply["results"][0]["matched_by"], "both", "{reply}");
    assert_eq!(reply["documents_unreadable"], 1, "{reply}");
    assert!(reply["text"]
        .as_str()
        .unwrap()
        .contains("Couldn't search these documents:"));
}

#[test]
fn document_search_includes_a_named_external_folder_without_a_borrowed_index() {
    let session = tempfile::tempdir().unwrap();
    let external = tempfile::tempdir().unwrap();
    let root = external.path();
    fs::write(
        root.join("contract.docx"),
        word_with_body("The lease deposit is paid."),
    )
    .unwrap();
    fs::write(root.join("notes.txt"), "The lease deposit is refundable.\n").unwrap();
    let mut aft = AftProcess::spawn();
    configure_grep(&mut aft, session.path(), false, &[]);
    for query in ["lease", "lease deposit"] {
        let reply = search(&mut aft, json!({"path": root, "query": query, "top_k":5}));
        assert_eq!(reply["semantic_status"], "external_unindexed", "{reply}");
        assert_eq!(reply["result_count"], 2, "{reply}");
        assert_eq!(reply["results"][1]["lane"], "document", "{reply}");
    }
}

#[test]
fn document_search_finds_slide_title_and_keeps_the_slide_location() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("deck.pptx");
    fs::write(&path, slides()).unwrap();
    let mut aft = AftProcess::spawn();
    configure_grep(&mut aft, dir.path(), false, &[]);
    let literal = grep(&mut aft, "Milestones", json!({"path":path}));
    assert_eq!(literal["total_matches"], 1, "{literal}");
    assert_eq!(literal["matches"][0]["line"], 2, "{literal}");
    assert_eq!(literal["matches"][0]["place"], "slide 1", "{literal}");
    let literal = grep(&mut aft, "slide 1", json!({"path":path}));
    assert_eq!(literal["total_matches"], 0, "{literal}");
    for query in ["Milestones", "astrolabe"] {
        let ranked = search(&mut aft, json!({"path":path, "query":query}));
        assert_eq!(ranked["result_count"], 1, "{ranked}");
        assert_eq!(ranked["results"][0]["start_line"], 3, "{ranked}");
        assert_eq!(ranked["results"][0]["place"], "slide 1", "{ranked}");
    }
}

#[test]
fn document_search_finds_consecutive_empty_headings_once_each() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("notes.docx");
    let heading = |text| {
        format!(
            r#"<w:p><w:pPr><w:outlineLvl w:val="0"/></w:pPr><w:r><w:t>{text}</w:t></w:r></w:p>"#
        )
    };
    let main = format!(
        r#"<w:document xmlns:w="{W}"><w:body>{}<w:p><w:r><w:t>Summary</w:t></w:r></w:p>{}{}</w:body></w:document>"#,
        heading("Overview"),
        heading("Appendix"),
        heading("Bibliography"),
    );
    fs::write(&path, office("wordprocessingml.document", &main, &[])).unwrap();
    let mut aft = AftProcess::spawn();
    configure_grep(&mut aft, dir.path(), false, &[]);
    for (query, line) in [("Overview", 2), ("Appendix", 3), ("Bibliography", 4)] {
        let reply = search(&mut aft, json!({"path":path, "query":query}));
        assert_eq!(reply["result_count"], 1, "{reply}");
        let hit = &reply["results"][0];
        assert_eq!(hit["start_line"], line, "{reply}");
        assert_eq!(hit["end_line"], line, "{reply}");
        assert_eq!(hit["place"], query, "{reply}");
    }
}

#[test]
fn document_search_finds_empty_sheet_and_epub_navigation_titles() {
    let dir = tempfile::tempdir().unwrap();
    let sheet = dir.path().join("workbook.xlsx");
    fs::write(&sheet, xlsx_with_rows("")).unwrap();
    let book = dir.path().join("book.epub");
    fs::write(&book, zip(&[
        ("mimetype", "application/epub+zip"),
        ("META-INF/container.xml", r#"<container xmlns="urn:oasis:names:tc:opendocument:xmlns:container"><rootfiles><rootfile full-path="book.opf" media-type="application/oebps-package+xml"/></rootfiles></container>"#),
        ("book.opf", r#"<package xmlns="http://www.idpf.org/2007/opf" version="3.0"><manifest><item id="nav" href="nav.xhtml" media-type="application/xhtml+xml" properties="nav"/><item id="one" href="one.xhtml" media-type="application/xhtml+xml"/><item id="two" href="two.xhtml" media-type="application/xhtml+xml"/></manifest><spine><itemref idref="one"/><itemref idref="two"/></spine></package>"#),
        ("nav.xhtml", r#"<html xmlns="http://www.w3.org/1999/xhtml" xmlns:epub="http://www.idpf.org/2007/ops"><body><nav epub:type="toc"><ol><li><a href="one.xhtml">North Harbor</a></li></ol></nav></body></html>"#),
        ("one.xhtml", r#"<html xmlns="http://www.w3.org/1999/xhtml"><body></body></html>"#),
        ("two.xhtml", r#"<html xmlns="http://www.w3.org/1999/xhtml"><body><p>Ocean currents</p></body></html>"#),
    ])).unwrap();
    let mut aft = AftProcess::spawn();
    configure_grep(&mut aft, dir.path(), false, &[]);
    for (path, query) in [(&sheet, "Budget"), (&book, "North Harbor")] {
        let literal = grep(&mut aft, query, json!({"path":path}));
        assert_eq!(literal["total_matches"], 1, "{literal}");
        assert_eq!(literal["matches"][0]["line"], 1, "{literal}");
        let ranked = search(&mut aft, json!({"path":path, "query":query}));
        assert_eq!(ranked["result_count"], 1, "{ranked}");
        assert_eq!(ranked["results"][0]["start_line"], 1, "{ranked}");
        assert_eq!(ranked["results"][0]["end_line"], 1, "{ranked}");
    }
    let synthetic = grep(&mut aft, "chapter 2", json!({"path":book}));
    assert_eq!(synthetic["total_matches"], 0, "{synthetic}");
}

#[test]
fn document_search_and_grep_find_distinct_inline_mail_bodies() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("dispatch.eml");
    fs::write(&path, concat!(
        "Subject: Accounts\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=report\r\n\r\n",
        "--report\r\nContent-Type: text/plain\r\n\r\nNotes below.\r\n",
        "--report\r\nContent-Type: text/html\r\n\r\n<p>Remaining balance: 200.</p>\r\n--report--\r\n",
    )).unwrap();
    let mut aft = AftProcess::spawn();
    configure_grep(&mut aft, dir.path(), false, &[]);
    for query in ["Accounts", "Notes below", "Remaining balance"] {
        let literal = grep(&mut aft, query, json!({"path":path}));
        assert_eq!(literal["total_matches"], 1, "{literal}");
        assert_eq!(literal["complete"], true, "{literal}");
        let ranked = search(&mut aft, json!({"path":path, "query":query}));
        assert_eq!(ranked["result_count"], 1, "{ranked}");
        assert_eq!(ranked["results"][0]["place"], "message", "{ranked}");
        assert_eq!(ranked["complete"], true, "{ranked}");
    }
}

#[test]
fn document_search_degraded_folder_does_not_read_email_as_plain_text() {
    let dir = tempfile::tempdir().unwrap();
    let mail = dir.path().join("mail");
    fs::create_dir(&mail).unwrap();
    fs::write(mail.join("receipt.eml"), "From: admin@example.org\nTo: info@example.org\nSubject: March accounts\n\nInvoice issued backlogitem.\n").unwrap();
    fs::write(
        mail.join("plain.eml"),
        "Not an email; another backlogitem.\n",
    )
    .unwrap();
    let mut aft = AftProcess::spawn();
    configure_grep(&mut aft, dir.path(), false, &[]);
    let reply = search(&mut aft, json!({"path":mail, "query":"backlogitem"}));
    assert_eq!(reply["result_count"], 2, "{reply}");
    let rows = reply["results"].as_array().unwrap();
    assert!(
        rows.iter().any(|hit| hit["lane"] == "document"
            && hit["file"].as_str().unwrap().ends_with("receipt.eml")
            && hit["snippet"] == "6: Invoice issued backlogitem."),
        "{reply}"
    );
    assert!(
        rows.iter()
            .any(|hit| hit["line"] == 1 && hit["file"].as_str().unwrap().ends_with("plain.eml")),
        "{reply}"
    );
}

#[test]
fn document_search_discloses_missing_words_even_when_a_saved_filter_rules_out_the_text() {
    use std::time::{Duration, Instant};

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let file = root.join("long.xlsx");
    fs::write(&file, xlsx_with_omitted_tail()).unwrap();

    let check = |reply: Value| {
        assert_eq!(reply["success"], true, "{reply}");
        assert_eq!(reply["complete"], false, "{reply}");
        assert_eq!(reply["documents_partly_searched"], 1, "{reply}");
        assert_eq!(reply["result_count"], 0, "{reply}");
        assert!(
            reply["text"].as_str().unwrap().contains(
                "long.xlsx has parts without readable text, so a match there isn't listed. \
             `read` on it says which."
            ),
            "{reply}"
        );
    };

    let mut cold = AftProcess::spawn();
    configure_grep(&mut cold, &root, false, &[]);
    check(search(&mut cold, json!({"path": file, "query": "violet"})));

    let mut warm = AftProcess::spawn();
    configure_grep(&mut warm, &root, true, &[]);
    let cache = warm.cache_dir().join("aft");
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let saved = aft_documents::list_storage::load(&cache, &root)
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
        if saved.is_some_and(|list| {
            let identity = &list["entries"]["long.xlsx"]["identity"]["Document"];
            identity["trigrams"].is_string() && identity["leaves_out_words"] == true
        }) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "document list never saved the filter"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    check(search(
        &mut warm,
        json!({"path": file, "pattern": "violet"}),
    ));
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "optimised warm-corpus document search timing"]
fn document_search_measure_saved_corpus() {
    use std::time::{Duration, Instant};

    const COUNT: usize = 5_000;
    let project = tempfile::tempdir().unwrap();
    let root = project.path().canonicalize().unwrap();
    let body = "A report about distribution, costs, and local revenue. ".repeat(1_850);
    for index in 0..COUNT {
        let subject = if index % 100 == 0 {
            "The lease requires refundable deposits."
        } else {
            "The store reports yearly sales."
        };
        fs::write(
            root.join(format!("report-{index:05}.docx")),
            word_with_body(&format!("{subject} Report {index:05}. {body}")),
        )
        .unwrap();
    }
    let mut aft = AftProcess::spawn();
    let fill = Instant::now();
    configure_grep(&mut aft, &root, true, &[]);
    let cache = aft.cache_dir().join("aft");
    loop {
        let ready = aft_documents::list_storage::load(&cache, &root)
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .is_some_and(|list| {
                list["entries"].as_object().is_some_and(|entries| {
                    entries.len() == COUNT
                        && entries.values().all(|entry| {
                            entry["identity"]["Document"]["passage_totals"].is_object()
                        })
                })
            });
        if ready {
            break;
        }
        assert!(
            fill.elapsed() < Duration::from_secs(360),
            "document index did not finish in {}",
            cache.display()
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    eprintln!(
        "document-search corpus count={COUNT} bytes_per_document={} fill_ms={:.1}",
        body.len(),
        fill.elapsed().as_secs_f64() * 1_000.0
    );
    for (kind, query) in [
        ("hit", "does lease require refundable deposits"),
        ("miss", "orchards blossom beneath distant mountains"),
        ("common", "compare yearly inventory transfers overseas"),
    ] {
        for repeat in 0..3 {
            let started = Instant::now();
            let response = aft.send(&json!({"id":"doc-timing", "command":"tool_call", "name":"search", "arguments":{"query":query,"topK":5}}).to_string());
            eprintln!(
                "document-search warm_{kind} repeat={repeat} wall_ms={:.1} results={} pending={}",
                started.elapsed().as_secs_f64() * 1_000.0,
                response["result_count"],
                response["documents_pending"].as_u64().unwrap_or_default()
            );
            assert_eq!(response["success"], true, "{response}");
            assert_eq!(
                response["result_count"],
                if kind == "miss" { 0 } else { 5 },
                "{response}"
            );
            assert!(response.get("documents_pending").is_none(), "{response}");
        }
    }
}
