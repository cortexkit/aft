//! URL fetches against local test servers: deadlines for servers that stall
//! in one phase, remembered failures, and reuse of the document cache.

use std::io::Write;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
#[cfg(unix)]
use std::time::Duration;
use std::time::Instant;

#[cfg(unix)]
use crate::url_fetch::{cache_content_path_for_url, URL_REPLY_MARGIN};

use super::with_fixture_budget;

#[allow(unused_imports)]
pub(crate) use aft_base::url_fetch::deadline_tests::*;

#[test]
fn outline_html_viewers_use_html_even_with_source_suffixes_and_zoom_reuses_the_cache() {
    let storage = tempfile::tempdir().unwrap();
    let requests = Arc::new(AtomicUsize::new(0));
    let seen = requests.clone();
    let address = serve(move |_, mut stream| {
        seen.fetch_add(1, Ordering::Relaxed);
        let body = b"<!doctype html><html><body>\n<h1>Probe</h1>\n<h2>Section</h2>\n<p>body</p>\n</body></html>\n";
        write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).unwrap();
        stream.write_all(body).unwrap();
    });
    let ctx = crate::test_context(
        Box::new(crate::parser::TreeSitterProvider::new()),
        crate::config::Config {
            url_fetch_allow_private: true,
            storage_dir: Some(storage.path().to_path_buf()),
            ..Default::default()
        },
    );
    for suffix in ["rs", "md"] {
        let target = url(address, &format!("/source/fixture.{suffix}"));
        let req = serde_json::from_value(serde_json::json!({
            "id": "source-viewer", "command": "outline", "file": target,
        }))
        .unwrap();
        let response = with_fixture_budget(|| crate::commands::outline::handle_outline(&req, &ctx));
        assert!(response.success, "{:?}", response.data);
        assert_eq!(
            response.data,
            serde_json::json!({
                "text": format!("{target}\nSections are read with aft_zoom using the same url plus a heading.\n\n  # Probe 1:5\n    .## Section 3:5\n"),
                "complete": true,
                "content_files": [],
            })
        );

        let req = serde_json::from_value(serde_json::json!({
            "id": "follow-heading", "command": "zoom", "file": target, "symbol": "Probe",
        }))
        .unwrap();
        let response = with_fixture_budget(|| crate::commands::zoom::handle_zoom(&req, &ctx));
        assert!(response.success, "{:?}", response.data);
        assert_eq!(response.data["content"], "# Probe\n\n## Section\n\nbody");
    }
    assert_eq!(
        requests.load(Ordering::Relaxed),
        2,
        "zoom refetched the HTML viewer"
    );
}

#[test]
fn outline_and_zoom_use_readable_json_and_markdown_media_types_before_the_suffix() {
    let storage = tempfile::tempdir().unwrap();
    let address = serve(|path, mut stream| {
        let (media_type, body) = match path {
            "/counter.md" => ("application/json", r#"{"count":3}"#),
            "/guide.rs" => ("text/markdown", "# Guide\n\nBody\n"),
            _ => panic!("unexpected request path: {path}"),
        };
        write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: {media_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
    });
    let ctx = crate::test_context(
        Box::new(crate::parser::TreeSitterProvider::new()),
        crate::config::Config {
            url_fetch_allow_private: true,
            storage_dir: Some(storage.path().to_path_buf()),
            ..Default::default()
        },
    );
    for (path, symbol, outline_entry, zoom_content) in [
        ("/counter.md", "count", "- \"count\": 1 bytes", "3"),
        ("/guide.rs", "Guide", "  # Guide 1:3", "# Guide\n\nBody"),
    ] {
        let target = url(address, path);
        let request = serde_json::from_value(serde_json::json!({
            "id": "mime-outline", "command": "outline", "file": target,
        }))
        .unwrap();
        let outline =
            with_fixture_budget(|| crate::commands::outline::handle_outline(&request, &ctx));
        assert!(outline.success, "{:?}", outline.data);
        assert!(
            outline.data["text"]
                .as_str()
                .unwrap()
                .lines()
                .any(|line| line == outline_entry),
            "{:?}",
            outline.data
        );

        let request = serde_json::from_value(serde_json::json!({
            "id": "mime-zoom", "command": "zoom", "file": target, "symbol": symbol,
        }))
        .unwrap();
        let zoom = with_fixture_budget(|| crate::commands::zoom::handle_zoom(&request, &ctx));
        assert!(zoom.success, "{:?}", zoom.data);
        assert_eq!(zoom.data["content"], zoom_content);
    }
}

#[test]
fn outline_reports_the_url_processing_deadline_without_an_outline_or_partial_result() {
    let ctx = crate::test_context(
        Box::new(crate::parser::TreeSitterProvider::new()),
        crate::config::Config::default(),
    );
    let _reply = aft_base::secret::call_context::FetchReplyDeadline::enter(Instant::now());
    for params in [
        serde_json::json!({"file": "http://127.0.0.1:1/fixture.rs"}),
        serde_json::json!({"files": ["http://127.0.0.1:1/fixture.rs"]}),
    ] {
        let mut raw = params;
        raw["id"] = "expired-url".into();
        raw["command"] = "outline".into();
        let req = serde_json::from_value(raw).unwrap();
        let response = crate::commands::outline::handle_outline(&req, &ctx);
        assert!(!response.success, "{:?}", response.data);
        assert_eq!(response.data["code"], "read_deadline_exceeded");
        assert_eq!(
            response.data["message"],
            "Outlining this URL ran past the call's time limit and was stopped."
        );
        assert!(response.data.get("text").is_none());
    }
}

#[test]
fn outline_reports_the_typed_timeout_and_its_phase() {
    let storage = tempfile::tempdir().unwrap();
    let address = serve(|_, _stream| thread::sleep(SERVER_STALL));
    let ctx = crate::test_context(
        Box::new(crate::parser::TreeSitterProvider::new()),
        crate::config::Config {
            url_fetch_allow_private: true,
            storage_dir: Some(storage.path().to_path_buf()),
            ..Default::default()
        },
    );
    let req = serde_json::from_value(serde_json::json!({
        "id": "silent-url",
        "command": "outline",
        "file": url(address, "/silent.md"),
    }))
    .unwrap();
    let _call = crate::bounded_io::enter(Some(crate::bounded_io::Budget::after(CALL_BUDGET)));
    let started = Instant::now();
    let response = crate::commands::outline::handle_outline(&req, &ctx);
    assert!(!response.success);
    assert_eq!(
        response.data["code"], "url_fetch_timeout",
        "{:?}",
        response.data
    );
    assert_eq!(response.data["phase"], "headers", "{:?}", response.data);
    assert!(started.elapsed() < FETCH_DONE_BY);
}

#[test]
fn outline_says_a_repeated_failure_is_cached_and_when_it_is_fetched_again() {
    let storage = tempfile::tempdir().unwrap();
    let (address, _) = status_server();
    let ctx = crate::test_context(
        Box::new(crate::parser::TreeSitterProvider::new()),
        crate::config::Config {
            url_fetch_allow_private: true,
            storage_dir: Some(storage.path().to_path_buf()),
            ..Default::default()
        },
    );
    let req: crate::protocol::RawRequest = serde_json::from_value(serde_json::json!({
        "id": "failing-url",
        "command": "outline",
        "file": url(address, "/503"),
    }))
    .unwrap();
    let first = with_fixture_budget(|| crate::commands::outline::handle_outline(&req, &ctx));
    assert_eq!(first.data["code"], "url_fetch_failed", "{:?}", first.data);
    assert!(first.data.get("cached").is_none(), "{:?}", first.data);

    let second = with_fixture_budget(|| crate::commands::outline::handle_outline(&req, &ctx));
    assert_eq!(second.data["code"], "url_fetch_failed", "{:?}", second.data);
    assert_eq!(second.data["cached"], true, "{:?}", second.data);
    assert!(
        second.data["retry_after_ms"].as_u64().unwrap() <= 60_000,
        "{:?}",
        second.data
    );
    assert!(second.data["message"]
        .as_str()
        .unwrap()
        .contains("cached failure"));
}

#[cfg(unix)]
#[test]
fn a_fetch_ending_inside_its_deadline_and_a_stalled_read_back_still_reply_before_the_call_budget() {
    let storage = tempfile::tempdir().unwrap();
    // A 10 s call: the fetch deadline is the call deadline minus the reply
    // margin and the read-back reserve (7 s), and this server answers at
    // 5.5 s, so the download ends late in its window while a slow runner
    // still has 1.5 s to receive it.
    let budget = Duration::from_secs(10);
    let answer_after = Duration::from_millis(5_500);
    let address = serve(move |_, mut stream| {
        thread::sleep(answer_after);
        let body = b"# Late\n\n## Section\n\ntext\n";
        let _ = write!(
            stream,
            "HTTP/1.1 200 OK\r\ncontent-type: text/markdown\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
            body.len()
        );
        let _ = stream.write_all(body);
    });
    let target = url(address, "/late.md");
    let ctx = crate::test_context(
        Box::new(crate::parser::TreeSitterProvider::new()),
        crate::config::Config {
            url_fetch_allow_private: true,
            storage_dir: Some(storage.path().to_path_buf()),
            ..Default::default()
        },
    );
    let req: crate::protocol::RawRequest = serde_json::from_value(serde_json::json!({
        "id": "late-url",
        "command": "outline",
        "file": target,
    }))
    .unwrap();
    // The first filesystem access to the downloaded document never finishes.
    let document = cache_content_path_for_url(storage.path(), &target, ".md");
    let stalled_read_back = crate::bounded_io::stall_running_helper(&document);
    let _call = crate::bounded_io::enter(Some(crate::bounded_io::Budget::after(budget)));
    let started = Instant::now();
    let response = crate::commands::outline::handle_outline(&req, &ctx);
    let elapsed = started.elapsed();
    drop(stalled_read_back);

    assert!(
        elapsed >= answer_after,
        "the download completed: {elapsed:?}"
    );
    assert!(document.exists(), "the download reached the cache");
    assert!(!response.success, "{:?}", response.data);
    assert_ne!(
        response.data["code"], "url_fetch_timeout",
        "{:?}",
        response.data
    );
    // The stalled read gives up before the reply margin, so the reply is
    // ready with that margin to spare.
    assert!(
        elapsed + URL_REPLY_MARGIN / 2 < budget,
        "the reply came {elapsed:?} into a {budget:?} call"
    );
}
