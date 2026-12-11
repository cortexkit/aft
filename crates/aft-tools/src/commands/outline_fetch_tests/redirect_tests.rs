use std::fs;
use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use aft_base::url_fetch::deadline_tests::{serve, url};

use crate::context::AppContext;
use crate::protocol::RawRequest;

use super::with_fixture_budget;

fn context(storage: &std::path::Path) -> AppContext {
    crate::test_context(
        Box::new(crate::parser::TreeSitterProvider::new()),
        crate::config::Config {
            url_fetch_allow_private: true,
            storage_dir: Some(storage.to_path_buf()),
            ..Default::default()
        },
    )
}

fn request(command: &str, target: &str, symbol: &str) -> RawRequest {
    serde_json::from_value(serde_json::json!({
        "id": "meta-refresh", "command": command, "file": target, "symbol": symbol,
    }))
    .unwrap()
}

fn outline(ctx: &AppContext, target: &str) -> String {
    let req = request("outline", target, "");
    let response = with_fixture_budget(|| crate::commands::outline::handle_outline(&req, ctx));
    assert!(response.success, "{:?}", response.data);
    response.data["text"].as_str().unwrap().to_string()
}

fn reply(mut stream: std::net::TcpStream, media_type: &str, body: &str) {
    write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: {media_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
}

#[test]
fn outline_follows_only_the_first_meta_refresh_and_zoom_reuses_both_fetches() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = requests.clone();
    let address = serve(move |path, stream| {
        seen.lock().unwrap().push(path.to_string());
        let body = match path {
            "/docs/start" => "<!doctype html><meta HTTP-EQUIV='ReFrEsH' content=\"0; URL='guide'\"><p>Redirecting</p>",
            "/docs/guide" => "<!doctype html><meta http-equiv=refresh content='0; url=/other'><h1>Guide</h1><p>Guide body.</p>",
            "/other" => "<h1>Second redirect destination</h1>",
            _ => panic!("unexpected request path: {path}"),
        };
        reply(stream, "text/html", body);
    });
    let storage = tempfile::tempdir().unwrap();
    let ctx = context(storage.path());
    let target = url(address, "/docs/start");
    let destination = url(address, "/docs/guide");

    let text = outline(&ctx, &target);
    assert_eq!(text, format!("Followed the page's redirect to {destination}.\n{target}\nSections are read with aft_zoom using the same url plus a heading.\n\n  # Guide 1:3\n"));

    let req = request("zoom", &target, "Guide");
    let zoom = with_fixture_budget(|| crate::commands::zoom::handle_zoom(&req, &ctx));
    assert!(zoom.success, "{:?}", zoom.data);
    assert_eq!(zoom.data["content"], "# Guide\n\nGuide body.");
    assert_eq!(*requests.lock().unwrap(), ["/docs/start", "/docs/guide"]);
}

#[test]
fn zoom_follows_an_immediate_meta_refresh_from_a_cold_cache() {
    let address = serve(|path, stream| match path {
        "/start" => reply(
            stream,
            "text/html",
            "<meta http-equiv=refresh content='0; url=/guide.rs'>",
        ),
        "/guide.rs" => reply(stream, "text/markdown", "# Guide\n\nMarkdown body.\n"),
        _ => panic!("unexpected request path: {path}"),
    });
    let storage = tempfile::tempdir().unwrap();
    let ctx = context(storage.path());
    let req = request("zoom", &url(address, "/start"), "Guide");
    let zoom = with_fixture_budget(|| crate::commands::zoom::handle_zoom(&req, &ctx));
    assert!(zoom.success, "{:?}", zoom.data);
    assert_eq!(zoom.data["content"], "# Guide\n\nMarkdown body.");
}

#[test]
fn outline_keeps_html_with_an_ineligible_meta_refresh() {
    let outside = serve(|path, stream| {
        assert_eq!(path, "/outside");
        reply(stream, "text/html", "<h1>Outside</h1>");
    });
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = requests.clone();
    let address = serve(move |path, stream| {
        seen.lock().unwrap().push(path.to_string());
        let content = match path {
            "/cross-site" => format!("0; url={}", url(outside, "/outside")),
            "/nonzero" => "1; url=/other".into(),
            "/unparseable" => "0; url=http://[".into(),
            "/non-http" => "0; url=file:///other".into(),
            "/other" => return reply(stream, "text/html", "<h1>Other</h1>"),
            _ => panic!("unexpected request path: {path}"),
        };
        let body = format!("<meta http-equiv=refresh content='{content}'><h1>Original</h1>");
        reply(stream, "text/html", &body);
    });
    let storage = tempfile::tempdir().unwrap();
    let ctx = context(storage.path());
    let paths = ["/cross-site", "/nonzero", "/unparseable", "/non-http"];
    for path in paths {
        let target = url(address, path);
        let text = outline(&ctx, &target);
        assert_eq!(text, format!("{target}\nSections are read with aft_zoom using the same url plus a heading.\n\n  # Original 1:1\n"));
    }
    assert_eq!(*requests.lock().unwrap(), paths);
}

#[test]
fn outline_says_when_a_url_has_no_headings() {
    let address = serve(|path, stream| match path {
        "/empty" => reply(
            stream,
            "text/html",
            "<title>Page title</title><p>No headings.</p>",
        ),
        "/markdown" => reply(stream, "text/markdown", "No headings.\n"),
        _ => panic!("unexpected request path: {path}"),
    });
    let storage = tempfile::tempdir().unwrap();
    let ctx = context(storage.path());
    for path in ["/empty", "/markdown"] {
        let target = url(address, path);
        assert_eq!(
            outline(&ctx, &target).trim_end(),
            format!("{target}\nNo headings found on this page.")
        );
    }
}

fn prime_legacy_html(ctx: &AppContext, target: &str, body: &str) {
    let cache_dir = ctx.cache_dir();
    let path = crate::url_fetch::cache_content_path_for_url(&cache_dir, target, ".md");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, body).unwrap();
    fs::write(
        crate::url_fetch::cache_meta_path_for_url(&cache_dir, target),
        serde_json::to_vec(&serde_json::json!({
            "url": target,
            "contentType": "text/markdown; charset=utf-8",
            "responseContentType": "text/html",
            "extension": ".md",
            "html_converted": true,
            "fetchedAt": SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as u64,
            "downloaded_bytes": body.len(),
        }))
        .unwrap(),
    )
    .unwrap();
}

#[test]
fn older_html_cache_entries_are_downloaded_again_to_find_redirects() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let requests = seen.clone();
    let address = serve(move |path, stream| {
        requests.lock().unwrap().push(path.to_string());
        let body = match path {
            "/start" => "<meta http-equiv=refresh content='0; url=/guide'>",
            "/guide" => "<h1>Guide</h1>",
            _ => panic!("unexpected request path: {path}"),
        };
        reply(stream, "text/html", body);
    });
    let storage = tempfile::tempdir().unwrap();
    let ctx = context(storage.path());
    let target = url(address, "/start");
    let destination = url(address, "/guide");
    let expected_line = format!("Followed the page's redirect to {destination}.");
    prime_legacy_html(&ctx, &target, "Old redirect stub\n");
    for _ in 0..2 {
        let text = outline(&ctx, &target);
        assert_eq!(text.lines().next(), Some(expected_line.as_str()));
        assert!(text.contains("# Guide"), "{text}");
    }
    assert_eq!(*seen.lock().unwrap(), ["/start", "/guide"]);
}

#[test]
fn older_html_cache_entry_is_served_if_the_upgrade_download_fails() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let requests = seen.clone();
    let address = serve(move |path, mut stream| {
        requests.lock().unwrap().push(path.to_string());
        stream
            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .unwrap();
    });
    let storage = tempfile::tempdir().unwrap();
    let ctx = context(storage.path());
    let target = url(address, "/unavailable");
    prime_legacy_html(&ctx, &target, "# Cached\n");
    for _ in 0..2 {
        let text = outline(&ctx, &target);
        assert!(text.contains("# Cached"), "{text}");
    }
    assert_eq!(*seen.lock().unwrap(), ["/unavailable"]);
}

#[test]
fn older_html_cache_entry_is_served_if_cache_configuration_is_unavailable() {
    let storage = tempfile::tempdir().unwrap();
    let ctx = crate::test_context(
        Box::new(crate::parser::TreeSitterProvider::new()),
        crate::config::Config {
            storage_dir: Some(storage.path().to_path_buf()),
            cache_config_unknown: Some("user config is not valid JSONC".into()),
            url_fetch_allow_private: true,
            ..Default::default()
        },
    );
    let address = serve(|path, _| panic!("unexpected request path: {path}"));
    let target = url(address, "/cached");
    prime_legacy_html(&ctx, &target, "# Cached\n");
    let text = outline(&ctx, &target);
    assert!(text.contains("# Cached"), "{text}");
}
