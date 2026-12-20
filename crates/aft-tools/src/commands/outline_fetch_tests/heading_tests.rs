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

fn ietf_context() -> (tempfile::TempDir, AppContext) {
    let storage = tempfile::tempdir().unwrap();
    let ctx = crate::test_context(
        Box::new(crate::parser::TreeSitterProvider::new()),
        crate::config::Config {
            storage_dir: Some(storage.path().to_path_buf()),
            url_fetch_allow_private: true,
            ..Default::default()
        },
    );
    aft_net::url_fetch::fixture_cache::seed_html(&ctx.cache_dir(), IETF_URL, IETF_HTML);
    (storage, ctx)
}

fn zoom_headings(ctx: &AppContext, symbols: &[&str]) -> (crate::protocol::Response, String) {
    let translated = crate::subc_translate::subc_translate(
        "zoom",
        &json!({"batch": [{"target": IETF_URL, "symbols": symbols}]}),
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
    let (_storage, ctx) = ietf_context();
    let (response, text) = zoom_headings(&ctx, &IETF_HEADINGS);
    eprintln!("BEGIN IETF LOOKUP\n{text}\nEND IETF LOOKUP");
    assert!(
        response.success && response.data["complete"] == true,
        "{text}"
    );
    for (heading, numbered) in IETF_HEADINGS.into_iter().zip([
        "3. Client Identifier URL",
        "4. Client ID Metadata Document",
        "6. Client Information Discovery",
        "8. Authorization Server Metadata",
    ]) {
        let (_, numbered_text) = zoom_headings(&ctx, &[numbered]);
        assert!(numbered_text.contains("[heading "), "{numbered_text}");
        assert!(numbered_text.contains(heading), "{numbered_text}");
    }
}

#[test]
fn ietf_url_heading_misses_share_one_visible_heading_list() {
    let (_storage, ctx) = ietf_context();
    let (_, text) = zoom_headings(&ctx, &["Missing first heading", "Missing second heading"]);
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
}

#[test]
fn ietf_url_heading_outline_displays_visible_numbered_headings() {
    let (_storage, ctx) = ietf_context();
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
