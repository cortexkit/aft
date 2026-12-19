use super::{spawn_mock_server, write_response};
use aft::context::AppContext;
use aft::path_identity::ProjectRootId;
use aft::protocol::{RawRequest, Response};
use aft_base::bounded_io::{stall_running_helper, with_budget, Budget, IO_BUDGET};
use aft_net::url_fetch::{fetch_url_to_cache, UrlFetchOptions};
use aft_subc::testing::PLAIN_RUN_IO_BUDGET_FOR_TEST;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tempfile::TempDir;

use crate::subc_bridge_test::{
    bridge_dispatch, open_fake_daemon_session, run_subc_bridge_test_with_dispatch,
};
use crate::subc_detach_test::{
    bind_route, read_tool_response, send_connection_goodbye, send_tool_call,
};

fn cached_markdown(cache: &Path) -> (String, PathBuf) {
    let server = spawn_mock_server(1, |_, stream| {
        write_response(stream, "200 OK", "text/markdown", b"# Cache deadline\n");
    });
    let url = server.url("/cache-deadline.md");
    let document = fetch_url_to_cache(
        &url,
        cache,
        UrlFetchOptions {
            allow_private: true,
            ..Default::default()
        },
    )
    .expect("prime the Markdown cache outside the request budget");
    (url, document.with_extension("meta.json"))
}

fn arguments(tool: &str, url: &str) -> Value {
    match tool {
        "outline" => json!({"target": url}),
        "zoom" => json!({"url": url, "symbols": "Cache deadline"}),
        _ => unreachable!(),
    }
}

fn url_dispatch(req: RawRequest, ctx: &AppContext) -> Response {
    match req.command.as_str() {
        "outline" => aft::commands::outline::handle_outline(&req, ctx),
        "zoom" => aft::commands::zoom::handle_zoom(&req, ctx),
        _ => bridge_dispatch(req, ctx),
    }
}

fn assert_redacted_deadline(tool: &str, data: &Value, message: &Value, meta: &Path) {
    let visible = data.to_string();
    let name = meta.file_name().unwrap().to_str().unwrap();
    assert!(
        !visible.contains("url_cache") && !visible.contains(name),
        "{tool} exposed a cache path: {visible}"
    );
    let message = message.as_str().expect("deadline message");
    let elapsed = message
        .strip_prefix("read_blocked: the requested URL: OS access did not finish within ")
        .and_then(|text| text.split_once(" s"))
        .and_then(|(elapsed, _)| elapsed.parse::<f64>().ok())
        .unwrap_or_else(|| panic!("{tool} did not preserve the refusal message: {message}"));
    // URL reads reserve time to send the reply, so the request's filesystem
    // deadline expires before the helper's separate per-access cap.
    assert!(elapsed < IO_BUDGET.as_secs_f64(), "{message}");
}

#[test]
fn standalone_tool_call_hides_url_cache_paths_on_request_deadline() {
    // The daemon fixture overrides AFT_STORAGE_DIR process-wide. Keep it from
    // changing the cache root between seeding, reading, and redacting this URL.
    let _env = crate::test_helpers::process_env_lock();
    let project = TempDir::new().unwrap();
    let storage = TempDir::new().unwrap();
    let ctx = AppContext::new(
        Box::new(aft::parser::TreeSitterProvider::new()),
        aft::config::Config {
            project_root: Some(project.path().canonicalize().unwrap()),
            storage_dir: Some(storage.path().canonicalize().unwrap()),
            url_fetch_allow_private: true,
            ..Default::default()
        },
    );
    let (url, meta) = cached_markdown(&ctx.cache_dir());
    for tool in ["outline", "zoom"] {
        // Both handlers inspect the cached Markdown sidecar with bounded I/O.
        // Keep the started helper blocked until the tool has returned a reply.
        let gate = stall_running_helper(&meta);
        let req = serde_json::from_value(json!({
            "id": tool,
            "command": "tool_call",
            "name": tool,
            "arguments": arguments(tool, &url),
        }))
        .unwrap();
        let response = with_budget(Some(Budget::after(IO_BUDGET)), || {
            aft::commands::tool_call::handle_with_dispatch(&req, &ctx, &url_dispatch)
        });
        gate.reached.try_recv().unwrap_or_else(|_| {
            panic!(
                "{tool} did not reach the cache sidecar: {:?}",
                response.data
            )
        });
        drop(gate);
        assert!(!response.success, "{tool}: {:?}", response.data);
        assert_eq!(response.data["code"], "read_blocked");
        assert_redacted_deadline(tool, &response.data, &response.data["message"], &meta);
    }
}

#[test]
fn daemon_tool_call_hides_url_cache_paths_on_request_deadline() {
    run_subc_bridge_test_with_dispatch(
        "url_fetch_cache_deadline",
        Duration::from_secs(30),
        |input| async move {
            let session = open_fake_daemon_session(input).await;
            let mut stream = session.stream;
            bind_route(&mut stream, &session.root1).await;
            let root = ProjectRootId::from_path(&session.root1).unwrap();
            let ctx = session.executor.actor_context(&root).expect("bound actor");
            ctx.update_config(|config| config.url_fetch_allow_private = true);
            let cache = ctx.cache_dir();
            let (url, meta) = tokio::task::spawn_blocking(move || cached_markdown(&cache))
                .await
                .expect("cache setup finished");

            for (corr, tool) in [(91_417, "outline"), (91_418, "zoom")] {
                let gate = stall_running_helper(&meta);
                PLAIN_RUN_IO_BUDGET_FOR_TEST
                    .lock()
                    .unwrap()
                    .insert(corr, IO_BUDGET);
                send_tool_call(&mut stream, 1, corr, tool, arguments(tool, &url)).await;
                let frame = read_tool_response(&mut stream, corr, tool).await;
                PLAIN_RUN_IO_BUDGET_FOR_TEST.lock().unwrap().remove(&corr);
                let body: Value = serde_json::from_slice(&frame.body).unwrap();
                gate.reached
                    .try_recv()
                    .unwrap_or_else(|_| panic!("{tool} did not reach the cache sidecar: {body}"));
                drop(gate);
                assert_eq!(body["isError"], true, "{tool}: {body}");
                assert_eq!(body["structuredContent"]["code"], "read_blocked", "{body}");
                assert_redacted_deadline(tool, &body, &body["content"][0]["text"], &meta);
            }
            send_connection_goodbye(&mut stream).await;
        },
        |_, _, _| {},
        url_dispatch,
    );
}
