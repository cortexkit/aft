use super::request::{complete_deferred_dispatch, dispatch_with_offloaded_validation};
use super::*;
use crate::dispatch::commands::handle_echo;
use crate::dispatch::{dispatch, DISPATCH_CONFIG_PROBE};
use aft::response_finalize::PendingResponse;
use std::io::BufRead;
use std::sync::mpsc;

#[test]
fn standalone_configure_git_timeout_acknowledges_without_a_path_key() {
    use aft::root_identity::key::bind_git;
    let _env = crate::test_env::process_env_lock();
    let _git = aft_base::test_env::hermetic_git_env_guard();
    let project = tempfile::tempdir().unwrap();
    let root = project.path().canonicalize().unwrap();
    std::fs::create_dir(root.join(".git")).unwrap();
    std::fs::write(root.join("hello.rs"), "fn hello() {}\n").unwrap();
    let config = crate::context_storage::isolate(Config::default());
    let storage = config.storage_dir.clone().unwrap();
    let ctx = AppContext::new(Box::new(aft::parser::TreeSitterProvider::new()), config)
        .with_test_checkpoint_store();
    let request = |command: &str, params| RawRequest {
        id: command.into(),
        command: command.into(),
        params,
        session_id: Some("deadline".into()),
        lsp_hints: None,
    };
    let response = bind_git::expired_for_test(|| {
        dispatch(
            request(
                "configure",
                serde_json::json!({
                    "project_root": root, "harness": "opencode", "storage_dir": storage,
                }),
            ),
            &ctx,
        )
    });
    assert!(response.success, "{}", response.data);
    assert_eq!(response.data["project_root"], root.display().to_string());
    assert!(response.data["warnings"].is_array());
    assert!(response.data["warnings_pending"].is_boolean());
    assert!(response.data["config_dropped_keys"].is_array());
    assert_eq!(
        ctx.artifact_identity_provisional_reason().as_deref(),
        Some(bind_git::TIMED_OUT)
    );
    assert!(aft::root_identity::read(&root, &storage).unwrap().is_none());
    assert!(ctx.cached_artifact_cache_key(&root).is_none());
    assert!(!storage.join("data").exists());
    assert!(dispatch(request("ping", serde_json::json!({})), &ctx).success);
    let read = dispatch(
        request("read", serde_json::json!({"file": root.join("hello.rs")})),
        &ctx,
    );
    assert!(read.success, "{}", read.data);
}

#[test]
fn input_limit_refusals_preserve_error_envelope_and_correlation_rules() {
    let error = io::Error::new(
        io::ErrorKind::InvalidData,
        OversizedLine {
            limit: MAX_LINE_BYTES,
        },
    );
    let oversized = recoverable_stdin_error(&error).unwrap();
    assert_eq!(oversized.id, "_parse_error");
    assert_eq!(oversized.data["code"], "request_too_large");
    assert_eq!(
        oversized.data["message"],
        "request exceeds the 64 MiB (67108864 bytes) input limit; split it into smaller requests"
    );
    assert!(!oversized.success);
    let held = input_queue_full_response("held-id");
    assert_eq!(held.id, "held-id");
    assert_eq!(held.data["code"], "request_queue_full");
    assert_eq!(
        held.data["message"],
        "request queue is full while validation is pending; retry after the current edit finishes"
    );
    assert_eq!(
        serde_json::to_value(held)
            .unwrap()
            .as_object()
            .unwrap()
            .len(),
        4
    );
}

#[test]
fn duplicate_pending_id_is_rejected_before_dispatch_across_sessions() {
    let ctx = Arc::new(
        AppContext::new(
            Box::new(aft::parser::TreeSitterProvider::new()),
            crate::context_storage::isolate(Config::default()),
        )
        .with_test_checkpoint_store(),
    );
    let mut pending = PendingResponses::default();
    pending
        .register(PendingResponse::polling(
            "shared-id".into(),
            "first-session".into(),
            "read".into(),
            Box::new(|_| {
                Some(Response::success(
                    "shared-id",
                    serde_json::json!({"original":true}),
                ))
            }),
        ))
        .unwrap_or_else(|_| panic!("pending request id must be unique"));
    let dispatched = Arc::new(AtomicBool::new(false));
    let observed = Arc::clone(&dispatched);
    DISPATCH_CONFIG_PROBE.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(move |_| {
            observed.store(true, Ordering::SeqCst);
        }))
    });
    let request: RawRequest = serde_json::from_value(
        serde_json::json!({"id":"shared-id","session_id":"second-session","command":"ping"}),
    )
    .unwrap();
    let outcome = dispatch_with_pending_admission(request, &ctx, &mut pending, dispatch);
    DISPATCH_CONFIG_PROBE.with(|slot| slot.borrow_mut().take());
    assert!(
        !dispatched.load(Ordering::SeqCst),
        "duplicate rejection must precede dispatch work"
    );
    let DispatchOutcome::Immediate(response) = outcome else {
        panic!("duplicate must be refused immediately")
    };
    assert_eq!(response.data["code"], "duplicate_request_id");
    assert_eq!(pending.poll_ready(&ctx)[0].response.data["original"], true);
    let reused: RawRequest =
        serde_json::from_value(serde_json::json!({"id":"shared-id","command":"ping"})).unwrap();
    let DispatchOutcome::Immediate(reused) =
        dispatch_with_pending_admission(reused, &ctx, &mut pending, dispatch)
    else {
        panic!("ping is immediate")
    };
    assert!(reused.success, "an id may be reused after its terminal");
}

#[test]
fn offloaded_worker_wakes_loop_after_finishing() {
    let (wake_tx, wake_rx) = crossbeam_channel::bounded(1);
    DEFERRED_RESPONSE_WAKER
        .set(wake_tx)
        .expect("only this test installs the standalone waker");
    let ctx = Arc::new(
        AppContext::new(
            Box::new(aft::parser::TreeSitterProvider::new()),
            crate::context_storage::isolate(Config::default()),
        )
        .with_test_checkpoint_store(),
    );
    let req: RawRequest = serde_json::from_value(
        serde_json::json!({"id":"wake", "command":"echo", "message":"finished"}),
    )
    .unwrap();
    let result = dispatch_with_offloaded_validation(req, ctx, dispatch);
    let DispatchOutcome::Immediate(response) = result else {
        panic!("echo completes before validation")
    };
    assert_eq!(response.data["message"], "finished");
    wake_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("worker completion must wake the loop");
}

#[test]
fn pending_finalization_retains_admission_config() {
    let ctx = AppContext::new(
        Box::new(aft::parser::TreeSitterProvider::new()),
        crate::context_storage::isolate(Config::default()),
    )
    .with_test_checkpoint_store();
    let mut pending = PendingResponses::default();
    pending
        .register(
            PendingResponse::polling(
                "pinned".into(),
                "s".into(),
                "ping".into(),
                Box::new(|_| Some(Response::success("pinned", serde_json::json!({})))),
            )
            .with_admitted_config(ctx.config()),
        )
        .unwrap_or_else(|_| panic!("pending request id must be unique"));
    ctx.update_config(|config| {
        config.file_access.outside_project = aft_base::config::OutsideProject::Refuse
    });
    finalize_ready_pending(&ctx, &mut pending, |_| {
        assert!(
            ctx.config().file_access.outside_project
                == aft_base::config::OutsideProject::AskToChange,
            "finalization must use admission config"
        );
        Ok(())
    })
    .unwrap();
    assert_eq!(
        ctx.config().file_access.outside_project,
        aft_base::config::OutsideProject::Refuse
    );
}

#[test]
fn deferred_panic_delivers_detail_and_wakes() {
    let (tx, rx) = mpsc::sync_channel(1);
    let woke = std::cell::Cell::new(false);
    let _ = catch_unwind(AssertUnwindSafe(|| {
        complete_deferred_dispatch(
            "panic-id",
            "search",
            tx,
            || panic!("worker detail"),
            || woke.set(true),
        )
    }));
    assert!(woke.get(), "panic completion must wake the loop");
    let response = rx
        .try_recv()
        .expect("panic must produce a correlated response");
    assert_eq!(response.id, "panic-id");
    assert_eq!(response.data["code"], "internal_error");
    assert!(response.data["message"]
        .as_str()
        .unwrap()
        .contains("worker detail"));
}

#[test]
fn serialization_failure_leaves_writer_untouched() {
    let mut writer = b"previous\n".to_vec();
    let response = Response::success("bad", serde_json::json!([1, 2]));
    assert!(write_response_to_writer(&mut writer, &response).is_err());
    assert_eq!(writer, b"previous\n");
    write_response_to_writer(
        &mut writer,
        &Response::success("good", serde_json::json!({})),
    )
    .unwrap();
    assert_eq!(std::str::from_utf8(&writer).unwrap().lines().count(), 2);
}

#[test]
fn malformed_request_preserves_only_string_id() {
    assert_eq!(parse_error_request_id(r#"{"id":"mine"}"#), "mine");
    assert_eq!(parse_error_request_id(r#"{"id":4}"#), "_parse_error");
    assert_eq!(parse_error_request_id(r#"{"id":"mine""#), "_parse_error");
}

#[test]
fn invalid_utf8_line_recovers_before_next_request() {
    let mut lines = io::Cursor::new(b"\xff\n{\"id\":\"ok\",\"command\":\"ping\"}\n").lines();
    let error = lines.next().unwrap().unwrap_err();
    let response =
        recoverable_stdin_error(&error).expect("invalid UTF-8 must not terminate the loop");
    assert!(!response.success);
    let next: RawRequest = serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
    assert_eq!(next.id, "ok");
    assert!(recoverable_stdin_error(&io::Error::from(io::ErrorKind::BrokenPipe)).is_none());
}

#[test]
fn flattened_values_reproduction() {
    assert!(serde_json::to_vec(&Response::success("null", serde_json::Value::Null)).is_ok());
    assert!(serde_json::to_vec(&Response::success("array", serde_json::json!([]))).is_err());
    assert!(serde_json::to_vec(&Response::success("string", serde_json::json!("text"))).is_err());
    let encoded = serde_json::to_string(&Response::success(
        "outer",
        serde_json::json!({"id":"inner","success":false}),
    ))
    .unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&encoded).unwrap();
    assert_eq!(parsed["id"], "inner");
    assert_eq!(parsed["success"], false);
    let req: RawRequest = serde_json::from_value(
        serde_json::json!({"id":"echo", "command":"echo", "message": {"id":"inner"}}),
    )
    .unwrap();
    let response = handle_echo(&req);
    assert!(!response.success);
    assert!(serde_json::to_vec(&response).is_ok());
}
