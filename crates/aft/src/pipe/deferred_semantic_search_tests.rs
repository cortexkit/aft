use super::request::{
    deferred_tool_call_name, handle_cancel_request, offloads_full_validation,
    DEFERRED_DISPATCH_PROBE,
};
use super::{attach_command_for_request, write_ready_pending_to_writer, write_response_to_writer};
use crate::dispatch::commands::wait_for_semantic_index_before_search;
use crate::dispatch::dispatch;
use aft::config::{Config, SemanticBackend, SemanticBackendConfig};
use aft::context::{AppContext, SemanticIndexStatus};
use aft::parser::TreeSitterProvider;
use aft::protocol::RawRequest;
use aft::response_finalize::{finalize_response, DispatchOutcome, PendingResponses};
use aft::semantic_index::SemanticIndex;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::sync::mpsc;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

fn dispatch_outcome(req: RawRequest, ctx: &Arc<AppContext>) -> DispatchOutcome {
    super::request::dispatch_outcome(req, ctx, dispatch)
}

struct SemanticReadyWaitEnv;

impl Drop for SemanticReadyWaitEnv {
    fn drop(&mut self) {
        std::env::remove_var("AFT_WAIT_FOR_SEMANTIC_READY");
        std::env::remove_var("AFT_WAIT_FOR_SEMANTIC_READY_MS");
    }
}

fn request(id: &str, command: &str, params: serde_json::Value) -> RawRequest {
    RawRequest {
        id: id.to_string(),
        command: command.to_string(),
        lsp_hints: None,
        session_id: Some("standalone-search-test".to_string()),
        params,
    }
}

fn slow_search_request(id: &str) -> RawRequest {
    request(
        id,
        "semantic_search",
        serde_json::json!({
            "query": "where does standalone search cancellation stop a remote request"
        }),
    )
}

fn semantic_context(root: &Path, base_url: String) -> Arc<AppContext> {
    let ctx = Arc::new(
        AppContext::new(
            Box::new(TreeSitterProvider::new()),
            crate::context_storage::isolate(Config {
                project_root: Some(root.to_path_buf()),
                indexes: aft::config::IndexesConfig {
                    trigram: false,
                    semantic: true,
                    callgraph: true,
                },
                semantic: SemanticBackendConfig {
                    backend: SemanticBackend::OpenAiCompatible,
                    model: "test-embedding".to_string(),
                    base_url: Some(base_url),
                    base_url_template: None,
                    api_key: None,
                    query_timeout_ms: 3_000,
                    ..SemanticBackendConfig::default()
                },
                ..Config::default()
            }),
        )
        .with_test_checkpoint_store(),
    );
    *ctx.semantic_index_status()
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = SemanticIndexStatus::ready();
    *ctx.semantic_index()
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) =
        Some(SemanticIndex::new(root.to_path_buf(), 3));
    ctx
}

fn start_slow_embedding_server(
    response_delay: Duration,
) -> (String, mpsc::Receiver<()>, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind slow embedding server");
    let addr = listener
        .local_addr()
        .expect("slow embedding server address");
    let (started_tx, started_rx) = mpsc::sync_channel(1);
    let handle = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept embedding request");
        let mut request = [0u8; 4096];
        let _ = stream.read(&mut request);
        started_tx.send(()).expect("signal embedding request start");
        thread::sleep(response_delay);
        let body = r#"{"data":[{"embedding":[0.1,0.2,0.3],"index":0}]}"#;
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let _ = stream.write_all(response.as_bytes());
    });
    (format!("http://{addr}"), started_rx, handle)
}

/// Embedding server that holds its reply until the test releases it, so a
/// test can observe what happens while a query embedding is in flight
/// without racing a timer.
fn start_gated_embedding_server() -> (
    String,
    mpsc::Receiver<()>,
    mpsc::SyncSender<()>,
    thread::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind gated embedding server");
    let addr = listener
        .local_addr()
        .expect("gated embedding server address");
    let (started_tx, started_rx) = mpsc::sync_channel(1);
    let (release_tx, release_rx) = mpsc::sync_channel::<()>(1);
    let handle = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept embedding request");
        let mut request = [0u8; 4096];
        let _ = stream.read(&mut request);
        started_tx.send(()).expect("signal embedding request start");
        let _ = release_rx.recv();
        let body = r#"{"data":[{"embedding":[0.1,0.2,0.3],"index":0}]}"#;
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let _ = stream.write_all(response.as_bytes());
    });
    (format!("http://{addr}"), started_rx, release_tx, handle)
}

fn register_deferred(outcome: DispatchOutcome) -> PendingResponses {
    let mut pending = PendingResponses::default();
    match outcome {
        DispatchOutcome::Deferred(response) => pending
            .register(response)
            .unwrap_or_else(|_| panic!("pending request id must be unique")),
        DispatchOutcome::Immediate(response) => {
            panic!("semantic search must be deferred, got {response:?}")
        }
    }
    pending
}

fn wait_for_response(ctx: &AppContext, pending: &mut PendingResponses) -> aft::protocol::Response {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if let Some(response) = pending.poll_ready(ctx).into_iter().next() {
            return response.response;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for deferred search"
        );
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn deferred_search_keeps_sibling_status_latency_bounded() {
    const EMBED_DELAY: Duration = Duration::from_millis(650);
    let root = tempfile::tempdir().expect("create search project");

    let (inline_url, _inline_started, inline_server) = start_slow_embedding_server(EMBED_DELAY);
    let inline_ctx = semantic_context(root.path(), inline_url);
    let inline_started_at = Instant::now();
    let inline_response = dispatch(slow_search_request("inline-search"), &inline_ctx);
    assert!(inline_response.success);
    let inline_status = dispatch(
        request("inline-status", "status", serde_json::json!({})),
        &inline_ctx,
    );
    let inline_sibling_latency = inline_started_at.elapsed();
    assert!(inline_status.success);
    inline_server.join().expect("inline embedding server joins");

    let (deferred_url, deferred_started, release_embedding, deferred_server) =
        start_gated_embedding_server();
    let deferred_ctx = semantic_context(root.path(), deferred_url);
    let mut pending = register_deferred(dispatch_outcome(
        slow_search_request("deferred-search"),
        &deferred_ctx,
    ));
    deferred_started
        .recv_timeout(Duration::from_secs(10))
        .expect("deferred query embedding starts");
    // The embedding server holds its reply until released below, so the
    // query embedding is provably still in flight while status runs. If
    // status waited behind it, status could only return after the query
    // timeout gave up on the embedding, and by then the deferred search
    // would have resolved, which the poll below would see.
    let deferred_status = dispatch(
        request("deferred-status", "status", serde_json::json!({})),
        &deferred_ctx,
    );
    assert!(deferred_status.success);
    assert!(
        pending.poll_ready(&deferred_ctx).is_empty(),
        "status must not wait behind the deferred query embedding"
    );

    eprintln!(
        "standalone sibling status latency: inline={}ms",
        inline_sibling_latency.as_millis(),
    );
    assert!(
        inline_sibling_latency >= Duration::from_millis(500),
        "inline control must include the slow query embedding"
    );

    release_embedding
        .send(())
        .expect("release the held query embedding");
    let response = wait_for_response(&deferred_ctx, &mut pending);
    assert!(response.success);
    deferred_server
        .join()
        .expect("deferred embedding server joins");
}

#[test]
fn cancel_request_stops_deferred_query_embedding_and_resolves_cancelled() {
    let root = tempfile::tempdir().expect("create search project");
    let (base_url, started, server) = start_slow_embedding_server(Duration::from_millis(1_000));
    let ctx = semantic_context(root.path(), base_url);
    let mut pending = register_deferred(dispatch_outcome(
        slow_search_request("cancelled-search"),
        &ctx,
    ));
    started
        .recv_timeout(Duration::from_secs(30))
        .expect("query embedding starts");

    let cancel_started_at = Instant::now();
    let cancel = handle_cancel_request(
        &request(
            "cancel-command",
            "cancel_request",
            serde_json::json!({"params": {"id": "cancelled-search"}}),
        ),
        &mut pending,
    );
    assert!(cancel.success);
    assert_eq!(cancel.data["cancelled"], true);
    let response = wait_for_response(&ctx, &mut pending);
    let cancel_latency = cancel_started_at.elapsed();
    assert_eq!(response.id, "cancelled-search");
    assert!(!response.success);
    assert_eq!(response.data["code"], "request_cancelled");
    assert!(
        cancel_latency < Duration::from_millis(300),
        "cancellation must wake the query-embedding wait, not wait for the remote response"
    );
    server.join().expect("cancel embedding server joins");
}

#[test]
fn semantic_ready_harness_wait_wakes_on_cancellation() {
    let _env_guard = crate::test_env::process_env_lock();
    std::env::set_var("AFT_WAIT_FOR_SEMANTIC_READY", "1");
    std::env::set_var("AFT_WAIT_FOR_SEMANTIC_READY_MS", "5000");
    let _wait_env = SemanticReadyWaitEnv;
    let root = tempfile::tempdir().expect("create search project");
    let ctx = Arc::new(
        AppContext::new(
            Box::new(TreeSitterProvider::new()),
            crate::context_storage::isolate(Config {
                project_root: Some(root.path().to_path_buf()),
                indexes: aft::config::IndexesConfig {
                    trigram: false,
                    semantic: true,
                    callgraph: true,
                },
                ..Config::default()
            }),
        )
        .with_test_checkpoint_store(),
    );
    *ctx.semantic_index_status()
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = SemanticIndexStatus::Building {
        stage: "test_wait".to_string(),
        files: None,
        entries_done: None,
        entries_total: None,
    };
    let cancellation = aft::executor::JobCancellation::new();
    let worker_cancellation = cancellation.clone();
    let worker_ctx = Arc::clone(&ctx);
    let (started_tx, started_rx) = mpsc::sync_channel(1);
    let (response_tx, response_rx) = mpsc::sync_channel(1);
    let worker = thread::spawn(move || {
        let _installed = aft::executor::install_job_cancellation(worker_cancellation);
        started_tx.send(()).expect("signal semantic wait start");
        let response = wait_for_semantic_index_before_search(
            &slow_search_request("cancelled-ready-wait"),
            &worker_ctx,
        )
        .expect("cancelled wait returns a response");
        response_tx
            .send(response)
            .expect("send cancelled wait response");
    });
    started_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("semantic-ready wait starts");
    thread::sleep(Duration::from_millis(20));
    cancellation.request_cancel();
    let response = response_rx
        .recv_timeout(Duration::from_millis(300))
        .expect("cancellation wakes semantic-ready wait");
    assert_eq!(response.data["code"], "request_cancelled");
    worker.join().expect("semantic-ready waiter joins");
}

#[test]
fn every_bare_deferred_route_has_a_deferred_tool_call_wrapper() {
    for name in [
        "search",
        "grep",
        "inspect",
        "read",
        "bash",
        "powershell",
        "lsp_hover",
        "lsp_goto_definition",
        "lsp_find_references",
        "lsp_prepare_rename",
    ] {
        let req = request(
            "deferred-route-audit",
            "tool_call",
            serde_json::json!({"name": name, "arguments": {}}),
        );
        assert_eq!(
            deferred_tool_call_name(&req),
            Some(name),
            "bare deferred route {name} must defer its tool_call wrapper"
        );
    }

    let prefixed = request(
        "prefixed-inspect-route",
        "tool_call",
        serde_json::json!({"name": "aft_inspect", "arguments": {}}),
    );
    assert_eq!(deferred_tool_call_name(&prefixed), Some("aft_inspect"));
}

#[test]
fn deferred_grep_preserves_bytes_and_admission_order_without_blocking_status() {
    for name in ["grep", "tool_call", "aft_grep"] {
        let root = tempfile::tempdir().expect("create grep project");
        let file = root.path().join("fixture.txt");
        std::fs::write(&file, "before\n").unwrap();
        let ctx = Arc::new(
            AppContext::new(
                Box::new(TreeSitterProvider::new()),
                crate::context_storage::isolate(Config {
                    project_root: Some(root.path().to_path_buf()),
                    ..Config::default()
                }),
            )
            .with_test_checkpoint_store(),
        );
        // An inline edit completes before the following grep is admitted.
        let edited = dispatch(
            request(
                "preceding-edit",
                "write",
                serde_json::json!({"file": file, "content": "after\n"}),
            ),
            &ctx,
        );
        assert!(edited.success, "{edited:?}");
        let args = serde_json::json!({"path": file, "pattern": "after"});
        let make_request = || {
            if name == "grep" {
                request("parity-grep", "grep", args.clone())
            } else {
                request(
                    "parity-grep",
                    "tool_call",
                    serde_json::json!({
                        "name": if name == "tool_call" { "grep" } else { name },
                        "arguments": args
                    }),
                )
            }
        };
        aft::commands::tool_call::register_dispatch(dispatch);
        let mut expected = dispatch(make_request(), &ctx);
        assert_eq!(expected.success, name != "aft_grep", "{expected:?}");
        let (entered_tx, entered_rx) = mpsc::sync_channel(1);
        let (release_tx, release_rx) = mpsc::sync_channel(1);
        DEFERRED_DISPATCH_PROBE.with(|probe| {
            *probe.borrow_mut() = Some(Box::new(move |ctx| {
                entered_tx.send(()).unwrap();
                release_rx.recv_timeout(Duration::from_secs(30)).unwrap();
                assert_eq!(
                    ctx.config().file_access.outside_project,
                    aft_base::config::OutsideProject::AskToChange
                );
            }));
        });
        let mut pending = register_deferred(dispatch_outcome(make_request(), &ctx));
        entered_rx.recv_timeout(Duration::from_secs(30)).unwrap();
        let started = Instant::now();
        let status = dispatch_outcome(
            request("sibling-status", "status", serde_json::json!({})),
            &ctx,
        );
        assert!(matches!(status, DispatchOutcome::Immediate(response) if response.success));
        assert!(pending.poll_ready(&ctx).is_empty());
        eprintln!("deferred {name} sibling status: {:?}", started.elapsed());
        // A later configuration publication must not change this grep's pin.
        ctx.update_config(|config| {
            config.file_access.outside_project = aft_base::config::OutsideProject::Refuse
        });
        release_tx.send(()).unwrap();
        let mut actual = wait_for_response(&ctx, &mut pending);
        // Native grep includes elapsed time; tool_call returns rendered text.
        expected.data.as_object_mut().unwrap().remove("search_ms");
        actual.data.as_object_mut().unwrap().remove("search_ms");
        assert_eq!(
            serde_json::to_vec(&actual).unwrap(),
            serde_json::to_vec(&expected).unwrap()
        );
        assert_eq!(
            ctx.config().file_access.outside_project,
            aft_base::config::OutsideProject::Refuse
        );
    }
}

#[test]
fn deferred_tool_call_search_preserves_inline_response_bytes() {
    let root = tempfile::tempdir().expect("create search project");
    std::fs::write(
        root.path().join("fixture.rs"),
        "fn parity_needle() -> usize { 4 }\n",
    )
    .expect("write parity fixture");
    let make_ctx = || {
        Arc::new(
            AppContext::new(
                Box::new(TreeSitterProvider::new()),
                crate::context_storage::isolate(Config {
                    project_root: Some(root.path().to_path_buf()),
                    ..Config::default()
                }),
            )
            .with_test_checkpoint_store(),
        )
    };
    let make_request = || {
        request(
            "parity-search",
            "tool_call",
            serde_json::json!({
                "name": "search",
                "arguments": {"query": "parity_needle.*"}
            }),
        )
    };

    aft::commands::tool_call::register_dispatch(dispatch);
    let inline_ctx = make_ctx();
    let inline_request = make_request();
    let inline_attach = attach_command_for_request(&inline_request);
    let mut inline_response = dispatch(inline_request, &inline_ctx);
    finalize_response(
        &mut inline_response,
        &inline_ctx,
        "standalone-search-test",
        &inline_attach,
    );
    let mut inline_bytes = Vec::new();
    write_response_to_writer(&mut inline_bytes, &inline_response)
        .expect("serialize inline response");

    let deferred_ctx = make_ctx();
    let mut pending = register_deferred(dispatch_outcome(make_request(), &deferred_ctx));
    let mut deferred_bytes = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if write_ready_pending_to_writer(&deferred_ctx, &mut pending, &mut deferred_bytes)
            .expect("serialize deferred response")
            == 1
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for deferred parity response"
        );
        thread::sleep(Duration::from_millis(5));
    }

    assert_eq!(deferred_bytes, inline_bytes);
}

#[test]
fn deferred_tool_call_inspect_preserves_inline_response_bytes() {
    let root = tempfile::tempdir().expect("create inspect project");
    std::fs::write(root.path().join("fixture.rs"), "fn inspect_parity() {}\n")
        .expect("write parity fixture");
    let make_ctx = || {
        Arc::new(
            AppContext::new(
                Box::new(TreeSitterProvider::new()),
                crate::context_storage::isolate(Config {
                    project_root: Some(root.path().to_path_buf()),
                    ..Config::default()
                }),
            )
            .with_test_checkpoint_store(),
        )
    };
    let make_request = || {
        request(
            "parity-inspect",
            "tool_call",
            serde_json::json!({
                "name": "aft_inspect",
                "arguments": {"sections": ["todos"], "scope": "fixture.rs"}
            }),
        )
    };

    aft::commands::tool_call::register_dispatch(dispatch);
    let inline_ctx = make_ctx();
    let inline_request = make_request();
    let inline_attach = attach_command_for_request(&inline_request);
    let mut inline_response = dispatch(inline_request, &inline_ctx);
    finalize_response(
        &mut inline_response,
        &inline_ctx,
        "standalone-inspect-test",
        &inline_attach,
    );
    let mut inline_bytes = Vec::new();
    write_response_to_writer(&mut inline_bytes, &inline_response)
        .expect("serialize inline response");

    let deferred_ctx = make_ctx();
    let mut pending = register_deferred(dispatch_outcome(make_request(), &deferred_ctx));
    let mut deferred_bytes = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if write_ready_pending_to_writer(&deferred_ctx, &mut pending, &mut deferred_bytes)
            .expect("serialize deferred response")
            == 1
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for deferred inspect parity response"
        );
        thread::sleep(Duration::from_millis(5));
    }

    assert_eq!(deferred_bytes, inline_bytes);
}

/// Install a fast `tsc` stub that reports one TS2322 error for `target`.
#[cfg(unix)]
fn install_fast_tsc_stub(root: &Path, target: &Path) {
    let bin_dir = root.join("node_modules").join(".bin");
    std::fs::create_dir_all(&bin_dir).expect("create stub bin dir");
    let stub = bin_dir.join("tsc");
    crate::executable_cache::write_executable(
        &stub,
        format!(
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo 'Version 5.0.0'; exit 0; fi\nprintf '%s(1,7): error TS2322: Type string is not assignable to type number.\\n' '{}'\nexit 2\n",
            target.display()
        )
        .as_bytes(),
    )
    .expect("write tsc stub");
    // Pay first-exec cost (macOS assessment) outside the checker timeout.
    let _ = std::process::Command::new(&stub)
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .status();
}

/// An edit whose type checker runs off the request thread must produce the
/// same response bytes as the inline edit it replaces.
#[cfg(unix)]
#[test]
fn offloaded_validation_preserves_inline_edit_response_bytes() {
    let root = tempfile::tempdir().expect("create validation project");
    std::fs::write(root.path().join("tsconfig.json"), "{}\n").expect("write tsconfig");
    let target = root.path().join("parity.ts");
    install_fast_tsc_stub(root.path(), &target);
    let make_ctx = || {
        let mut config = Config {
            project_root: Some(root.path().to_path_buf()),
            validate_on_edit: Some("full".to_string()),
            ..Config::default()
        };
        config
            .checker
            .insert("typescript".to_string(), "tsc".to_string());
        Arc::new(
            AppContext::new(
                Box::new(TreeSitterProvider::new()),
                crate::context_storage::isolate(config),
            )
            .with_test_checkpoint_store(),
        )
    };
    let make_request = || {
        request(
            "parity-write",
            "write",
            serde_json::json!({
                "file": target.display().to_string(),
                "content": "const x: number = \"oops\";\n",
            }),
        )
    };

    let inline_ctx = make_ctx();
    let inline_request = make_request();
    let inline_attach = attach_command_for_request(&inline_request);
    let mut inline_response = dispatch(inline_request, &inline_ctx);
    finalize_response(
        &mut inline_response,
        &inline_ctx,
        "standalone-search-test",
        &inline_attach,
    );
    assert_eq!(
        inline_response.data["validation_errors"]
            .as_array()
            .map(Vec::len),
        Some(1),
        "inline control must run the checker: {inline_response:?}"
    );
    let mut inline_bytes = Vec::new();
    write_response_to_writer(&mut inline_bytes, &inline_response)
        .expect("serialize inline response");

    std::fs::remove_file(&target).expect("reset parity target");
    let deferred_ctx = make_ctx();
    let mut pending = register_deferred(dispatch_outcome(make_request(), &deferred_ctx));
    let mut deferred_bytes = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if write_ready_pending_to_writer(&deferred_ctx, &mut pending, &mut deferred_bytes)
            .expect("serialize deferred response")
            == 1
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for offloaded edit response"
        );
        thread::sleep(Duration::from_millis(5));
    }

    assert_eq!(
        String::from_utf8_lossy(&deferred_bytes),
        String::from_utf8_lossy(&inline_bytes)
    );
}

#[test]
fn only_validating_mutations_offload_the_checker() {
    let full = Arc::new(
        AppContext::new(
            Box::new(TreeSitterProvider::new()),
            crate::context_storage::isolate(Config {
                validate_on_edit: Some("full".to_string()),
                ..Config::default()
            }),
        )
        .with_test_checkpoint_store(),
    );
    let off = Arc::new(
        AppContext::new(
            Box::new(TreeSitterProvider::new()),
            crate::context_storage::isolate(Config::default()),
        )
        .with_test_checkpoint_store(),
    );
    let edit_tool = request(
        "t",
        "tool_call",
        serde_json::json!({"name": "edit", "arguments": {}}),
    );
    let prefixed_tool = request(
        "t",
        "tool_call",
        serde_json::json!({"name": "aft_edit", "arguments": {}}),
    );
    let outline_tool = request(
        "t",
        "tool_call",
        serde_json::json!({"name": "outline", "arguments": {}}),
    );
    let param_full = request(
        "t",
        "tool_call",
        serde_json::json!({"name": "write", "arguments": {"validate": "full"}}),
    );
    assert!(offloads_full_validation(&edit_tool, &full));
    assert!(offloads_full_validation(&prefixed_tool, &full));
    for name in [
        "patch",
        "apply_patch",
        "aft_patch",
        "aft_apply_patch",
        "edit_match",
    ] {
        let tool = request(
            "t",
            "tool_call",
            serde_json::json!({"name": name, "arguments": {}}),
        );
        assert!(offloads_full_validation(&tool, &full), "{name}");
    }
    assert!(offloads_full_validation(
        &request("t", "edit_match", serde_json::json!({})),
        &full
    ));
    assert!(!offloads_full_validation(&outline_tool, &full));
    assert!(!offloads_full_validation(
        &request("t", "status", serde_json::json!({})),
        &full
    ));
    assert!(!offloads_full_validation(&edit_tool, &off));
    assert!(offloads_full_validation(&param_full, &off));
}
