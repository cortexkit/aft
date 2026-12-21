use crate::context::AppContext;
use crate::protocol::RawRequest;
use serde_json::json;

use super::with_fixture_budget;

const IETF_URL: &str =
    "https://www.ietf.org/archive/id/draft-ietf-oauth-client-id-metadata-document-03.html";
const IETF_HTML: &[u8] =
    include_bytes!("fixtures/draft-ietf-oauth-client-id-metadata-document-03.html");
const IETF_HEADINGS: [&str; 4] = [
    "Client Identifier URL",
    "Client ID Metadata Document",
    "Client Information Discovery",
    "Authorization Server Metadata",
];

fn cached_html(url: &str, html: &[u8]) -> (tempfile::TempDir, AppContext) {
    let storage = tempfile::tempdir().unwrap();
    let ctx = crate::test_context(
        Box::new(crate::parser::TreeSitterProvider::new()),
        crate::config::Config {
            storage_dir: Some(storage.path().to_path_buf()),
            url_fetch_allow_private: true,
            // A cache miss must fail rather than contacting the origin.
            cache_config_unknown: Some("fixture uses cached content only".into()),
            ..Default::default()
        },
    );
    aft_net::url_fetch::fixture_cache::seed_html(&ctx.cache_dir(), url, html);
    (storage, ctx)
}

fn zoom_headings(
    ctx: &AppContext,
    url: &str,
    symbols: &[&str],
) -> (crate::protocol::Response, String) {
    let translated = crate::subc_translate::subc_translate(
        "zoom",
        &json!({"batch": [{"target": url, "symbols": symbols}]}),
        std::path::Path::new("."),
    )
    .unwrap();
    let mut args = translated.args;
    args.insert("id".into(), json!("headings"));
    args.insert("command".into(), json!(translated.command));
    let req: RawRequest = serde_json::from_value(json!(args)).unwrap();
    let response = with_fixture_budget(|| crate::commands::zoom::handle_zoom(&req, ctx));
    let text = crate::subc_format::format_response("zoom", &response, false);
    (response, text)
}

#[test]
fn ietf_url_heading_batch_resolves_linked_numbered_headings() {
    let (_storage, ctx) = cached_html(IETF_URL, IETF_HTML);
    let (response, text) = zoom_headings(&ctx, IETF_URL, &IETF_HEADINGS);
    eprintln!("BEGIN IETF LOOKUP\n{text}\nEND IETF LOOKUP");
    let entries = response.data["targets"].as_array().expect(&text);
    assert_eq!(entries.len(), IETF_HEADINGS.len());
    for ((entry, heading), section) in entries.iter().zip(IETF_HEADINGS).zip([3, 4, 6, 8]) {
        assert_eq!(entry["name"], heading);
        assert_eq!(entry["response"]["success"], true, "{text}");
        assert_eq!(entry["response"]["kind"], "heading", "{text}");
        let (numbered, numbered_text) =
            zoom_headings(&ctx, IETF_URL, &[&format!("{section}. {heading}")]);
        let numbered = &numbered.data["targets"][0]["response"];
        assert_eq!(numbered["kind"], "heading", "{numbered_text}");
        assert_eq!(numbered["range"], entry["response"]["range"]);
    }
}

#[test]
fn ietf_url_heading_misses_share_one_visible_heading_list() {
    let (_storage, ctx) = cached_html(IETF_URL, IETF_HTML);
    let (_, text) = zoom_headings(
        &ctx,
        IETF_URL,
        &["Missing first heading", "Missing second heading"],
    );
    eprintln!("BEGIN IETF MISSES\n{text}\nEND IETF MISSES");
    let list_header = "Use the same URL with one of these values for `symbols`:";
    let list_start = text.find(list_header).unwrap();
    assert_eq!(text.matches(list_header).count(), 1);
    for heading in ["Missing first heading", "Missing second heading"] {
        assert!(text[..list_start].contains(&format!("Heading {heading:?} not found.")));
    }
    assert!(
        text.contains("- 3. Client Identifier URL (lines "),
        "{text}"
    );
    assert!(!text.contains("](#"), "{text}");

    let req = serde_json::from_value(json!({
        "id": "native", "command": "zoom", "file": IETF_URL,
        "symbols": ["Missing first heading", "Missing second heading"],
    }))
    .unwrap();
    let native = with_fixture_budget(|| crate::commands::zoom::handle_zoom(&req, &ctx));
    let entries = native.data["symbols"]
        .as_array()
        .expect("native symbol batch");
    assert!(!entries[0]["response"]["message"]
        .as_str()
        .unwrap()
        .contains(list_header));
    assert!(entries[1]["response"]["message"]
        .as_str()
        .unwrap()
        .contains(list_header));
}

#[test]
fn ietf_url_heading_outline_displays_visible_numbered_headings() {
    let (_storage, ctx) = cached_html(IETF_URL, IETF_HTML);
    let req = serde_json::from_value(json!({
        "id": "outline", "command": "outline", "file": IETF_URL,
    }))
    .unwrap();
    let response = with_fixture_budget(|| crate::commands::outline::handle_outline(&req, &ctx));
    assert!(response.success, "{:?}", response.data);
    let text = response.data["text"].as_str().unwrap();
    eprintln!("BEGIN IETF OUTLINE\n{text}\nEND IETF OUTLINE");
    assert!(text.contains("## 3. Client Identifier URL "), "{text}");
    assert!(!text.contains("](#"), "{text}");
}

#[test]
fn outline_local_markdown_heading_keeps_source_markup() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sections.md");
    std::fs::write(&path, "## 3\\. [Client Identifier](#client-id)\n\nBody.").unwrap();
    let ctx = crate::test_context(
        Box::new(crate::parser::TreeSitterProvider::new()),
        crate::config::Config::default(),
    );
    let req = serde_json::from_value(json!({
        "id": "outline", "command": "outline", "file": path,
    }))
    .unwrap();
    let response = crate::commands::outline::handle_outline(&req, &ctx);
    assert_eq!(
        response.data["text"],
        "sections.md\n  ## 3\\. [Client Identifier](#client-id) 1:3\n"
    );
}

#[test]
fn url_heading_lookup_keeps_case_sensitive_priority_and_ambiguity() {
    let url = "https://example.test/numbered.html";
    let (_storage, ctx) = cached_html(
        url,
        br##"
        <h2><a href="#appendix">A.2. </a><a href="#first">Repeated</a></h2><p>First body.</p>
        <h2><a href="#section">3.1. </a><a href="#second">Repeated</a></h2><p>Second body.</p>
        <h2><a href="#case">4.1. </a><a href="#third">repeated</a></h2><p>Third body.</p>
    "##,
    );
    let (response, text) = zoom_headings(
        &ctx,
        url,
        &["Repeated", "REPEATED", "A.2. Repeated", "3.1. Repeated"],
    );
    let responses: Vec<_> = response.data["targets"]
        .as_array()
        .expect(&text)
        .iter()
        .map(|entry| &entry["response"])
        .collect();
    assert_eq!(responses[0]["kind"], "ambiguous_symbol", "{text}");
    assert_eq!(responses[0]["candidates"].as_array().unwrap().len(), 2);
    assert_eq!(responses[1]["kind"], "ambiguous_symbol", "{text}");
    assert_eq!(responses[1]["candidates"].as_array().unwrap().len(), 3);
    for (response, body) in [
        (responses[2], "First body."),
        (responses[3], "Second body."),
    ] {
        assert_eq!(response["kind"], "heading", "{text}");
        assert!(
            response["content"].as_str().unwrap().contains(body),
            "{text}"
        );
    }
}
