use super::{
    configure_grep, grep, office, word_with_body, xlsx_with_omitted_tail, xlsx_with_rows,
    AftProcess, R, RELS, W,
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
