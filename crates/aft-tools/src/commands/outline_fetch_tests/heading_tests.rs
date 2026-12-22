use crate::context::AppContext;
use crate::protocol::RawRequest;
use serde_json::json;

use super::with_fixture_budget;

const SPEC_URL: &str = "https://example.test/spec.html";
/// Internet-Drafts link the section number and the title separately, so the
/// converted heading is `[3\.](#section-3) [Client Identifier URL](#name-…)`.
const SPEC_HTML: &[u8] = br##"
    <h1 id="title">Client Metadata</h1>
    <h2 id="name-client-identifier-url">
<a href="#section-3" class="section-number selfRef">3. </a><a href="#name-client-identifier-url" class="section-name selfRef">Client Identifier URL</a>
      </h2><p>Third.</p>
    <h2 id="name-client-id-metadata-document">
<a href="#section-4" class="section-number selfRef">4. </a><a href="#name-client-id-metadata-document" class="section-name selfRef">Client ID Metadata Document</a>
      </h2><p>Fourth.</p>
    <h2 id="name-client-information-discover">
<a href="#section-6" class="section-number selfRef">6. </a><a href="#name-client-information-discover" class="section-name selfRef">Client Information Discovery</a>
      </h2><p>Sixth.</p>
    <h2 id="name-authorization-server-metada">
<a href="#section-8" class="section-number selfRef">8. </a><a href="#name-authorization-server-metada" class="section-name selfRef">Authorization Server Metadata</a>
      </h2><p>Eighth.</p>
"##;
const SPEC_HEADINGS: [&str; 4] = [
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
fn url_heading_batch_resolves_linked_numbered_headings() {
    let (_storage, ctx) = cached_html(SPEC_URL, SPEC_HTML);
    let (response, text) = zoom_headings(&ctx, SPEC_URL, &SPEC_HEADINGS);
    let entries = response.data["targets"].as_array().expect(&text);
    assert_eq!(entries.len(), SPEC_HEADINGS.len());
    for ((entry, heading), section) in entries.iter().zip(SPEC_HEADINGS).zip([3, 4, 6, 8]) {
        assert_eq!(entry["name"], heading);
        assert_eq!(entry["response"]["success"], true, "{text}");
        assert_eq!(entry["response"]["kind"], "heading", "{text}");
        let (numbered, numbered_text) =
            zoom_headings(&ctx, SPEC_URL, &[&format!("{section}. {heading}")]);
        let numbered = &numbered.data["targets"][0]["response"];
        assert_eq!(numbered["kind"], "heading", "{numbered_text}");
        assert_eq!(numbered["range"], entry["response"]["range"]);
    }
}

#[test]
fn url_heading_misses_share_one_visible_heading_list() {
    let (_storage, ctx) = cached_html(SPEC_URL, SPEC_HTML);
    let (_, text) = zoom_headings(
        &ctx,
        SPEC_URL,
        &["Missing first heading", "Missing second heading"],
    );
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
        "id": "native", "command": "zoom", "file": SPEC_URL,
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
fn url_heading_outline_displays_visible_numbered_headings() {
    let (_storage, ctx) = cached_html(SPEC_URL, SPEC_HTML);
    let req = serde_json::from_value(json!({
        "id": "outline", "command": "outline", "file": SPEC_URL,
    }))
    .unwrap();
    let response = with_fixture_budget(|| crate::commands::outline::handle_outline(&req, &ctx));
    assert!(response.success, "{:?}", response.data);
    let text = response.data["text"].as_str().unwrap();
    assert!(text.contains("## 3. Client Identifier URL "), "{text}");
    assert!(!text.contains("](#"), "{text}");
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

#[test]
fn markdown_file_heading_with_escaped_number_is_found_by_its_visible_text() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("spec.md");
    std::fs::write(
        &path,
        "# Spec\n\n## [3\\.](#section-3) [Client URL](#name-client-url)\n\nThird.\n\n## a\\_b\n\nEscaped.\n\n## a_b\n\nPlain.\n\n## \\[x](y)\n\nBrackets.\n\n## see [\\] z](#z)\n\nLinked.\n",
    )
    .unwrap();
    let ctx = crate::test_context(
        Box::new(crate::parser::TreeSitterProvider::new()),
        crate::config::Config::default(),
    );
    let (response, text) = zoom_headings(
        &ctx,
        path.to_str().unwrap(),
        &[
            "Client URL",
            "3. Client URL",
            "a_b",
            "a_b#L7",
            "[x](y)",
            "see ] z",
        ],
    );
    let entries = response.data["targets"].as_array().expect(&text);
    for (entry, body) in entries.iter().zip([
        "Third.",
        "Third.",
        "Plain.",
        "Escaped.",
        "Brackets.",
        "Linked.",
    ]) {
        assert_eq!(entry["response"]["kind"], "heading", "{text}");
        let content = entry["response"]["content"].as_str().unwrap();
        assert!(content.contains(body), "{text}");
    }
}
