use std::io::Write;
use std::sync::{Arc, Mutex};

use aft_base::url_fetch::deadline_tests::{serve, url};

use crate::context::AppContext;
use crate::protocol::RawRequest;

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
    let response = crate::commands::outline::handle_outline(&request("outline", target, ""), ctx);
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

    let zoom = crate::commands::zoom::handle_zoom(&request("zoom", &target, "Guide"), &ctx);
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
    let zoom = crate::commands::zoom::handle_zoom(
        &request("zoom", &url(address, "/start"), "Guide"),
        &ctx,
    );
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
