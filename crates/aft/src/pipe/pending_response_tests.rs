use super::{drain_runtime_events_and_write_pending_to_writer, write_ready_pending_to_writer};
use crate::dispatch::dispatch;
use aft::bash_background::persistence::{task_paths, write_task, PersistedTask};
use aft::bash_background::registry::BgTaskSnapshot;
use aft::bash_background::BgTaskStatus;
use aft::config::Config;
use aft::context::{App, AppContext};
use aft::parser::TreeSitterProvider;
use aft::protocol::{ConfigureWarningsFrame, PushFrame, RawRequest, Response};
use aft::response_finalize::{
    attach_bg_completions, finalize_response, PendingResponse, PendingResponses,
};
use aft::runtime_registry::RuntimeRegistry;
use aft_base::harness::Harness;
use aft_engine::test_bridge::bash_remote::BgTaskRegistryTestExt as _;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use tempfile::TempDir;

struct FinalizeFixture {
    _root: TempDir,
    _storage: TempDir,
    ctx: AppContext,
}

fn make_ctx_with_root(root: &Path) -> AppContext {
    AppContext::new(
        Box::new(TreeSitterProvider::new()),
        crate::context_storage::isolate(Config {
            project_root: Some(root.to_path_buf()),
            ..Config::default()
        }),
    )
    .with_test_checkpoint_store()
}

fn make_runtime_registry(root: &Path) -> RuntimeRegistry {
    let app = App::default_shared();
    let ctx = Arc::new(
        AppContext::from_app(
            Arc::clone(&app),
            crate::context_storage::isolate(Config {
                project_root: Some(root.to_path_buf()),
                ..Config::default()
            }),
        )
        .with_test_checkpoint_store(),
    );
    RuntimeRegistry::standalone(app, ctx)
}

fn install_pending_completion(
    ctx: &AppContext,
    storage: &Path,
    root: &Path,
    session_id: &str,
    task_id: &str,
) {
    let paths = task_paths(storage, session_id, task_id).unwrap();
    let mut metadata = PersistedTask::starting(
        task_id.to_string(),
        session_id.to_string(),
        "echo done".to_string(),
        root.to_path_buf(),
        Some(root.to_path_buf()),
        None,
        true,
        true,
    );
    metadata.mark_terminal(BgTaskStatus::Completed, Some(0), None);
    write_task(&paths.json, &metadata).unwrap();
    std::fs::write(&paths.stdout, "done\n").unwrap();
    let registry = ctx.bash_background();
    let harness = Harness::Opencode;
    // The first entry opens the session directory; the task is found in a
    // later batch, regardless of how quickly the filesystem responds.
    registry.set_project_replay_scan_budget_for_test(1, Duration::from_secs(60));
    registry
        .claim_project_replay_batch()
        .expect("fixture replay batch should be available")
        .replay_session_for_project(storage, &harness, session_id, root)
        .unwrap();

    // The fixture bypasses configure, which normally resumes the scan in
    // later maintenance steps. Finish enough batches to queue the completion.
    let deadline = Instant::now() + Duration::from_secs(15);
    while !registry.has_completions_for_session(Some(session_id)) {
        assert!(
            registry.project_replay_pending(storage, root),
            "replay finished without queuing {task_id}"
        );
        assert!(
            registry.project_replay_retry_at().is_none(),
            "replay could not scan the fixture for {task_id}"
        );
        assert!(Instant::now() < deadline, "replay did not queue {task_id}");
        registry
            .claim_project_replay_batch()
            .expect("fixture replay batch should be available")
            .continue_project_replay(storage, &harness, session_id, root, false)
            .unwrap();
    }
}

fn fixture_with_completion_and_status(session_id: &str, task_id: &str) -> FinalizeFixture {
    let root = TempDir::new().unwrap();
    let storage = TempDir::new().unwrap();
    let ctx = make_ctx_with_root(root.path());
    install_pending_completion(&ctx, storage.path(), root.path(), session_id, task_id);
    ctx.update_status_bar_todos(Some(6));
    FinalizeFixture {
        _root: root,
        _storage: storage,
        ctx,
    }
}

fn line_values(writer: &[u8]) -> Vec<serde_json::Value> {
    let output = std::str::from_utf8(writer).unwrap();
    output
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

const WAIT_DETACH_COMMAND: &str = "sleep 1.5 && echo detached";

fn wait_for_snapshot(
    ctx: &AppContext,
    root: &Path,
    storage: &Path,
    session_id: &str,
    task_id: &str,
    predicate: impl Fn(&BgTaskSnapshot) -> bool,
) -> BgTaskSnapshot {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if let Some(snapshot) =
            ctx.bash_background()
                .status(task_id, session_id, Some(root), Some(storage), 1024)
        {
            if predicate(&snapshot) {
                return snapshot;
            }
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for snapshot for {task_id}"
        );
        thread::sleep(Duration::from_millis(25));
    }
}

#[test]
fn finalize_response_matches_inline_finalizers() {
    let session_id = "session-finalize";
    let inline_fixture = fixture_with_completion_and_status(session_id, "bash-0000000000000501");
    let mut inline = Response::success("req-finalize", serde_json::json!({"value": true}));
    attach_bg_completions(&mut inline, &inline_fixture.ctx, session_id, "read");

    let helper_fixture = fixture_with_completion_and_status(session_id, "bash-0000000000000501");
    let mut helper = Response::success("req-finalize", serde_json::json!({"value": true}));
    finalize_response(&mut helper, &helper_fixture.ctx, session_id, "read");

    // Recovered previews include output-file pointers. Compare their content
    // without treating the two fixtures' private storage roots as a mismatch.
    let normalize = |response: &Response, storage: &Path| {
        let mut value = serde_json::to_value(response).unwrap();
        let preview = value["bg_completions"][0]["output_preview"]
            .as_str()
            .unwrap_or_else(|| panic!("missing completion preview: {value}"));
        let root = storage.display().to_string();
        assert!(
            preview.contains(&root),
            "recovery pointers missing: {preview}"
        );
        value["bg_completions"][0]["output_preview"] =
            serde_json::json!(preview.replace(&root, "<storage>"));
        value
    };
    assert_eq!(
        normalize(&helper, helper_fixture._storage.path()),
        normalize(&inline, inline_fixture._storage.path())
    );
    assert_eq!(
        helper.data["bg_completions"][0]["task_id"],
        "bash-0000000000000501"
    );
    assert!(helper.data.get("status_bar").is_none());
}

#[test]
fn pending_registry_writes_once_after_resolution_and_finalizes() {
    let session_id = "session-registry";
    let fixture = fixture_with_completion_and_status(session_id, "bash-0000000000000502");
    let mut pending = PendingResponses::default();
    let poll_calls = Arc::new(AtomicUsize::new(0));
    let calls_for_poll = Arc::clone(&poll_calls);
    pending
        .register(PendingResponse::polling(
            "pending-registry".to_string(),
            session_id.to_string(),
            "read".to_string(),
            Box::new(move |_| {
                let next = calls_for_poll.fetch_add(1, Ordering::SeqCst) + 1;
                if next <= 2 {
                    None
                } else {
                    Some(Response::success(
                        "pending-registry",
                        serde_json::json!({"ready": true}),
                    ))
                }
            }),
        ))
        .unwrap_or_else(|_| panic!("pending request id must be unique"));

    let mut writer = Vec::new();
    for expected_calls in 1..=2 {
        assert_eq!(
            write_ready_pending_to_writer(&fixture.ctx, &mut pending, &mut writer).unwrap(),
            0
        );
        assert!(writer.is_empty());
        assert_eq!(poll_calls.load(Ordering::SeqCst), expected_calls);
    }

    assert_eq!(
        write_ready_pending_to_writer(&fixture.ctx, &mut pending, &mut writer).unwrap(),
        1
    );
    assert!(pending.is_empty());
    assert_eq!(poll_calls.load(Ordering::SeqCst), 3);
    let values = line_values(&writer);
    assert_eq!(values.len(), 1);
    assert_eq!(values[0]["id"], "pending-registry");
    assert_eq!(
        values[0]["bg_completions"][0]["task_id"],
        "bash-0000000000000502"
    );
    assert!(values[0].get("status_bar").is_none());

    assert_eq!(
        write_ready_pending_to_writer(&fixture.ctx, &mut pending, &mut writer).unwrap(),
        0
    );
    assert_eq!(line_values(&writer).len(), 1);
    assert_eq!(poll_calls.load(Ordering::SeqCst), 3);
}

#[test]
fn wait_true_detach_signal_finalizes_early_and_keeps_completion_reminder() {
    let root = TempDir::new().unwrap();
    let storage = TempDir::new().unwrap();
    let ctx = AppContext::new(
        Box::new(TreeSitterProvider::new()),
        crate::context_storage::isolate(Config {
            project_root: Some(root.path().to_path_buf()),
            storage_dir: Some(storage.path().to_path_buf()),
            ..Config::default()
        }),
    )
    .with_test_checkpoint_store();
    let frames = Arc::new(Mutex::new(Vec::<PushFrame>::new()));
    let frames_for_sender = Arc::clone(&frames);
    ctx.set_progress_sender(Some(Arc::new(Box::new(move |frame| {
        frames_for_sender.lock().unwrap().push(frame);
    }))));
    let session_id = "session-wait-detach";
    let request = RawRequest {
        id: "wait-detach".to_string(),
        command: "bash".to_string(),
        lsp_hints: None,
        session_id: Some(session_id.to_string()),
        params: serde_json::json!({
            "command": WAIT_DETACH_COMMAND,
            "timeout": 10_000,
            "foreground_orchestrate": true,
            "block_to_completion": true,
            "wait": true,
            "notify_on_completion": false,
            "compressed": true,
        }),
    };
    let spawn_response = aft::commands::bash::handle(&request, &ctx);
    assert!(spawn_response.success);
    assert_eq!(spawn_response.data["status"], serde_json::json!("running"));
    let task_id = spawn_response.data["task_id"].as_str().unwrap().to_string();
    let outcome =
        aft::commands::bash_orchestrate::build_bash_outcome(&request, &ctx, spawn_response);
    let mut pending = PendingResponses::default();
    match outcome {
        aft::response_finalize::DispatchOutcome::Deferred(pending_response) => {
            pending
                .register(pending_response)
                .unwrap_or_else(|_| panic!("pending request id must be unique"));
        }
        aft::response_finalize::DispatchOutcome::Immediate(response) => {
            panic!("expected deferred wait-mode bash, got immediate response: {response:?}");
        }
    }

    let mut writer = Vec::new();
    assert_eq!(
        write_ready_pending_to_writer(&ctx, &mut pending, &mut writer).unwrap(),
        0
    );
    assert!(writer.is_empty());

    let detach = dispatch(
        RawRequest {
            id: "wait-detach-signal".to_string(),
            command: "bash_wait_detach".to_string(),
            lsp_hints: None,
            session_id: Some(session_id.to_string()),
            params: serde_json::json!({}),
        },
        &ctx,
    );
    assert!(detach.success);
    assert_eq!(detach.data["detached"], serde_json::json!(true));

    assert_eq!(
        write_ready_pending_to_writer(&ctx, &mut pending, &mut writer).unwrap(),
        1
    );
    let values = line_values(&writer);
    let response = values.last().unwrap();
    let output = response["output"].as_str().unwrap();
    assert_eq!(response["id"], serde_json::json!("wait-detach"));
    assert_eq!(response["status"], serde_json::json!("running"));
    assert!(output.contains(&task_id));
    assert!(output.contains("Detached because a user message arrived."));
    assert!(output.contains("AFT kills this task at "), "{output}");
    assert!(
        output.contains("when it has run 10s (the `timeout` you passed)"),
        "{output}"
    );
    // That detaching never extends an explicit timeout is asserted on the
    // registry in commands::bash tests; its test-only accessor is not
    // visible to this binary's tests.
    assert!(pending.is_empty());

    let running = wait_for_snapshot(
        &ctx,
        root.path(),
        storage.path(),
        session_id,
        &task_id,
        |snapshot| snapshot.info.status == BgTaskStatus::Running,
    );
    assert_eq!(running.info.status, BgTaskStatus::Running);

    wait_for_snapshot(
        &ctx,
        root.path(),
        storage.path(),
        session_id,
        &task_id,
        |snapshot| snapshot.info.status.is_terminal(),
    );

    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let saw_completion = frames.lock().unwrap().iter().any(|frame| {
            matches!(
                frame,
                PushFrame::BashCompleted(completion)
                    if completion.task_id == task_id && completion.session_id == session_id
            )
        });
        if saw_completion {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for completion reminder for {task_id}"
        );
        thread::sleep(Duration::from_millis(25));
    }
}

#[test]
fn tick_drains_runtime_events_and_polls_pending() {
    let root = TempDir::new().unwrap();
    let registry = make_runtime_registry(root.path());
    let drain_frames = Arc::new(AtomicUsize::new(0));
    let frames_for_sender = Arc::clone(&drain_frames);
    registry
        .current()
        .set_progress_sender(Some(Arc::new(Box::new(move |_| {
            frames_for_sender.fetch_add(1, Ordering::SeqCst);
        }))));
    let generation = registry.current().advance_configure_generation();
    registry
        .current()
        .configure_warnings_sender()
        .send((
            generation,
            ConfigureWarningsFrame {
                frame_type: "configure_warnings",
                session_id: Some("session-drain".to_string()),
                project_root: root.path().display().to_string(),
                warnings: Vec::new(),
            },
        ))
        .unwrap();

    let mut pending = PendingResponses::default();
    let poll_calls = Arc::new(AtomicUsize::new(0));
    let calls_for_poll = Arc::clone(&poll_calls);
    pending
        .register(PendingResponse::polling(
            "pending-drain".to_string(),
            "session-drain".to_string(),
            "read".to_string(),
            Box::new(move |_| {
                calls_for_poll.fetch_add(1, Ordering::SeqCst);
                None
            }),
        ))
        .unwrap_or_else(|_| panic!("pending request id must be unique"));
    let mut writer = Vec::new();

    assert_eq!(
        drain_runtime_events_and_write_pending_to_writer(&registry, &mut pending, &mut writer)
            .unwrap(),
        0
    );
    assert_eq!(drain_frames.load(Ordering::SeqCst), 1);
    assert_eq!(poll_calls.load(Ordering::SeqCst), 2);
    assert!(writer.is_empty());
    assert!(!pending.is_empty());
}

#[test]
fn tick_flushes_ready_pending_before_runtime_maintenance() {
    let root = TempDir::new().unwrap();
    let registry = make_runtime_registry(root.path());
    let events = Arc::new(Mutex::new(Vec::new()));
    let events_for_drain = Arc::clone(&events);
    registry
        .current()
        .set_progress_sender(Some(Arc::new(Box::new(move |_| {
            events_for_drain.lock().unwrap().push("drain");
        }))));
    let generation = registry.current().advance_configure_generation();
    registry
        .current()
        .configure_warnings_sender()
        .send((
            generation,
            ConfigureWarningsFrame {
                frame_type: "configure_warnings",
                session_id: Some("session-order".to_string()),
                project_root: root.path().display().to_string(),
                warnings: Vec::new(),
            },
        ))
        .unwrap();

    let events_for_pending = Arc::clone(&events);
    let mut pending = PendingResponses::default();
    pending
        .register(PendingResponse::polling(
            "pending-order".to_string(),
            "session-order".to_string(),
            "bash".to_string(),
            Box::new(move |_| {
                events_for_pending.lock().unwrap().push("pending");
                Some(Response::success("pending-order", serde_json::json!({})))
            }),
        ))
        .unwrap_or_else(|_| panic!("pending request id must be unique"));
    let mut writer = Vec::new();

    assert_eq!(
        drain_runtime_events_and_write_pending_to_writer(&registry, &mut pending, &mut writer)
            .unwrap(),
        1
    );
    assert_eq!(*events.lock().unwrap(), ["pending", "drain"]);
    assert_eq!(line_values(&writer).len(), 1);
    assert!(pending.is_empty());
}

#[test]
fn long_pending_response_is_polled_each_tick_without_writing_until_ready() {
    let root = TempDir::new().unwrap();
    let ctx = make_ctx_with_root(root.path());
    let mut pending = PendingResponses::default();
    let poll_calls = Arc::new(AtomicUsize::new(0));
    let calls_for_poll = Arc::clone(&poll_calls);
    pending
        .register(PendingResponse::polling(
            "pending-long".to_string(),
            "session-long".to_string(),
            "read".to_string(),
            Box::new(move |_| {
                let next = calls_for_poll.fetch_add(1, Ordering::SeqCst) + 1;
                if next <= 50 {
                    None
                } else {
                    Some(Response::success(
                        "pending-long",
                        serde_json::json!({"ready_after_ticks": next}),
                    ))
                }
            }),
        ))
        .unwrap_or_else(|_| panic!("pending request id must be unique"));
    let mut writer = Vec::new();

    for expected_calls in 1..=50 {
        assert_eq!(
            write_ready_pending_to_writer(&ctx, &mut pending, &mut writer).unwrap(),
            0
        );
        assert!(writer.is_empty());
        assert_eq!(poll_calls.load(Ordering::SeqCst), expected_calls);
    }

    assert_eq!(
        write_ready_pending_to_writer(&ctx, &mut pending, &mut writer).unwrap(),
        1
    );
    let values = line_values(&writer);
    assert_eq!(values.len(), 1);
    assert_eq!(values[0]["id"], "pending-long");
    assert_eq!(values[0]["ready_after_ticks"], 51);
    assert!(pending.is_empty());
}

#[test]
fn multiple_pending_responses_resolve_independently() {
    let root = TempDir::new().unwrap();
    let ctx = make_ctx_with_root(root.path());
    let second_ready = Arc::new(AtomicBool::new(false));
    let second_ready_for_poll = Arc::clone(&second_ready);
    let mut pending = PendingResponses::default();
    pending
        .register(PendingResponse::polling(
            "pending-ready".to_string(),
            "session-multi".to_string(),
            "read".to_string(),
            Box::new(|_| {
                Some(Response::success(
                    "pending-ready",
                    serde_json::json!({"which": "ready"}),
                ))
            }),
        ))
        .unwrap_or_else(|_| panic!("pending request id must be unique"));
    pending
        .register(PendingResponse::polling(
            "pending-later".to_string(),
            "session-multi".to_string(),
            "read".to_string(),
            Box::new(move |_| {
                if second_ready_for_poll.load(Ordering::SeqCst) {
                    Some(Response::success(
                        "pending-later",
                        serde_json::json!({"which": "later"}),
                    ))
                } else {
                    None
                }
            }),
        ))
        .unwrap_or_else(|_| panic!("pending request id must be unique"));
    let mut writer = Vec::new();

    assert_eq!(
        write_ready_pending_to_writer(&ctx, &mut pending, &mut writer).unwrap(),
        1
    );
    let values = line_values(&writer);
    assert_eq!(values.len(), 1);
    assert_eq!(values[0]["id"], "pending-ready");
    assert!(!pending.is_empty());

    second_ready.store(true, Ordering::SeqCst);
    assert_eq!(
        write_ready_pending_to_writer(&ctx, &mut pending, &mut writer).unwrap(),
        1
    );
    let values = line_values(&writer);
    assert_eq!(values.len(), 2);
    assert_eq!(values[1]["id"], "pending-later");
    assert!(pending.is_empty());
}

#[test]
fn shutdown_drops_pending_without_polling_or_writing() {
    let root = TempDir::new().unwrap();
    let ctx = make_ctx_with_root(root.path());
    let poll_calls = Arc::new(AtomicUsize::new(0));
    let calls_for_poll = Arc::clone(&poll_calls);
    let mut pending = PendingResponses::default();
    pending
        .register(PendingResponse::polling(
            "pending-shutdown".to_string(),
            "session-shutdown".to_string(),
            "read".to_string(),
            Box::new(move |_| {
                calls_for_poll.fetch_add(1, Ordering::SeqCst);
                Some(Response::success(
                    "pending-shutdown",
                    serde_json::json!({"should_not_write": true}),
                ))
            }),
        ))
        .unwrap_or_else(|_| panic!("pending request id must be unique"));
    let mut writer = Vec::new();

    pending.drain_on_shutdown();
    assert!(pending.is_empty());
    assert_eq!(poll_calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        write_ready_pending_to_writer(&ctx, &mut pending, &mut writer).unwrap(),
        0
    );
    assert!(writer.is_empty());
    assert_eq!(poll_calls.load(Ordering::SeqCst), 0);
}
