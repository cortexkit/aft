use aft_engine::test_bridge::bash_remote::BgTaskRegistryTestExt as _;
#[cfg(not(windows))]
use aft_engine::test_bridge::bash_remote::ReplyBudgetTestExt as _;
#[cfg(not(windows))]
use aft_engine::test_bridge::bash_remote::SpawnReceiptTestExt as _;
use aft_subc::testing::shells_bash::bash_wait_fixture::{
    assert_deferred_wait_entrypoint, running_bash_stub,
};

#[cfg(unix)]
#[tokio::test]
async fn bash_progress_reaches_subc_origin_before_command_finishes() {
    use super::*;
    const CHILD: &str = "AFT_TEST_BASH_PROGRESS_CHILD";
    if std::env::var_os(CHILD).is_none() {
        // This case tests progress delivery, not masking of the runner's
        // ambient credentials. Run the test subprocess with a clean environment.
        let isolated = tempfile::tempdir().unwrap();
        let home = isolated.path().join("home");
        let temp = isolated.path().join("tmp");
        for path in [&home, &temp] {
            std::fs::create_dir(path).unwrap();
        }
        let test = concat!(
            module_path!(),
            "::bash_progress_reaches_subc_origin_before_command_finishes"
        );
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test.split_once("::").unwrap().1, "--nocapture"])
            .env_clear()
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .env("HOME", &home)
            .env("TMPDIR", &temp)
            .env("SHELL", "/bin/bash")
            .env(CHILD, "1")
            .current_dir(&home)
            .output()
            .unwrap();
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }

    let (dir, root) = super::super::test_support::test_root("bash-progress");
    let ctx = super::super::test_support::test_ctx();
    ctx.update_config(|config| {
        config.project_root = Some(dir.path().into());
        config.storage_dir = Some(dir.path().join("storage"));
    });
    let (progress_tx, mut progress_rx) = mpsc::unbounded_channel();
    ctx.set_progress_sender(Some(Arc::new(Box::new(move |frame| {
        if let crate::protocol::PushFrame::Progress(frame) = frame {
            let _ = progress_tx.send(frame);
        }
    }))));
    let executor = Arc::new(Executor::new());
    executor.register_actor(root.clone(), ctx.clone());
    let metrics = Arc::new(DispatchPathMetrics::new());
    let (tx, mut rx) = mpsc::channel(8);
    let (touch, _touch_rx) = mpsc::channel(8);
    submit_deferred_bash(
        true,
        &executor,
        &tx,
        &touch,
        &metrics,
        |req, ctx| crate::commands::bash::handle(&req, ctx),
        root,
        dir.path().to_path_buf(),
        "progress-session".into(),
        "progress-request".into(),
        RouteChannel {
            channel: 7,
            epoch: 3,
        },
        1052,
        Flags::new(false, Priority::Interactive, false),
        PROTOCOL_VERSION,
        json!({"command": format!("echo hello; {}", crate::test_gate::gate("release", "sleep 0.1")), "wait": true}),
        crate::subc_format::FormatContext::default(),
        BashWaitCancel {
            keepalive: None,
            speech_seed: None,
            run_scope: None,
            scope: None,
            late_results: false,
            ledger_carrier: None,
            connection: PersistentCancelSignal::new(),
            route: PersistentCancelSignal::new(),
            drain: drain::ModuleDrainWindow::default(),
        },
        BindTrust::FirstParty,
        crate::sandbox_spawn::AuthenticatedPrincipal::FirstParty,
        None,
        None,
        None,
        None,
        None,
        false,
        false,
        false,
        false,
        super::remote_policy::RemoteSource::None,
        Instant::now(),
    );
    let frame = tokio::time::timeout(Duration::from_secs(15), progress_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(frame.request_id, "progress-request");
    assert_eq!(frame.chunk, "hello\n");
    let origin = frame.origin.unwrap();
    assert_eq!((origin.channel, origin.epoch, origin.corr), (7, 3, 1052));
    assert!(
        rx.try_recv().is_err(),
        "terminal reply arrived before releasing the child"
    );
    std::fs::write(dir.path().join("release"), "").unwrap();
    let done = tokio::time::timeout(Duration::from_secs(15), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(done.response_for_test().success);
}

/// The deferred bash dispatch persists the original call's schema pin,
/// independently of the current catalog or a later polling call.
#[cfg(unix)]
#[tokio::test]
async fn deferred_bash_dispatch_records_the_call_schema_pin() {
    let pin = super::super::tool_views::SHIPPED
        .keys()
        .find(|pin| pin.starts_with("tp1:bash:"))
        .unwrap()
        .clone();
    let (dir, root) = super::super::test_support::test_root("dispatch-schema-pin");
    let ctx = super::super::test_support::test_ctx();
    ctx.update_config(|config| {
        config.project_root = Some(dir.path().into());
        config.storage_dir = Some(dir.path().join("storage"));
    });
    let db = std::sync::Arc::new(std::sync::Mutex::new(
        crate::db::open(&dir.path().join("aft.db")).unwrap(),
    ));
    ctx.set_db(std::sync::Arc::clone(&db));
    ctx.bash_background()
        .set_db_pool(std::sync::Arc::clone(&db));
    ctx.bash_background()
        .set_harness(crate::harness::Harness::Opencode);
    let executor = Arc::new(Executor::new());
    executor.register_actor(root.clone(), ctx.clone());
    let metrics = Arc::new(DispatchPathMetrics::new());
    let (tx, mut rx) = mpsc::channel(8);
    let (touch, _touch_rx) = mpsc::channel(8);
    let session = "pin-dispatch-session";
    submit_deferred_bash(
        false,
        &executor,
        &tx,
        &touch,
        &metrics,
        crate::tools_test_support::completed_spawn_for_test,
        root.clone(),
        dir.path().to_path_buf(),
        session.into(),
        "pin-dispatch".into(),
        RouteChannel {
            channel: 1,
            epoch: 1,
        },
        1,
        Flags::new(false, Priority::Interactive, false),
        PROTOCOL_VERSION,
        json!({"command": "exit 0", "background": true}),
        crate::subc_format::FormatContext::default(),
        BashWaitCancel {
            run_scope: None,
            keepalive: None,
            speech_seed: None,
            scope: None,
            late_results: false,
            ledger_carrier: None,
            connection: PersistentCancelSignal::new(),
            route: PersistentCancelSignal::new(),
            drain: drain::ModuleDrainWindow::default(),
        },
        BindTrust::FirstParty,
        crate::sandbox_spawn::AuthenticatedPrincipal::FirstParty,
        None,
        None,
        Some(pin.clone()),
        None,
        None,
        false,
        false,
        false,
        false,
        super::remote_policy::RemoteSource::None,
        Instant::now(),
    );
    let done = tokio::time::timeout(Duration::from_secs(15), rx.recv())
        .await
        .unwrap()
        .unwrap();
    let response = done.response_for_test();
    assert!(response.success, "{response:?}");
    let task_id = response.data["task_id"].as_str().unwrap().to_string();
    let started = Instant::now();
    let stored = loop {
        let conn = db.lock().unwrap();
        let row =
            crate::db::bash_tasks::get_bash_task(&conn, "opencode", session, &task_id).unwrap();
        let settled = row.as_ref().is_some_and(|row| row.status == "completed");
        drop(conn);
        if settled {
            break row.unwrap();
        }
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "pinned task did not settle"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let persisted: serde_json::Value = serde_json::from_str(&stored.metadata).unwrap();
    assert_eq!(persisted["schema_pin"], pin);
}

fn secret_bash_scope_probe(req: RawRequest, _: &AppContext) -> Response {
    use crate::secret::{ApiKeyTarget, SecretScope, SecretVault, UseAnswer};
    struct Vault(std::sync::atomic::AtomicUsize);
    impl SecretVault for Vault {
        fn use_secret(&self, scope: &SecretScope, _: &str, _: &ApiKeyTarget) -> UseAnswer {
            assert_eq!(scope.reference(), "secret-bash");
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            UseAnswer::Unavailable
        }
        fn audit(
            &self,
            _: &secret_rules::audit::AuditRecordV1,
        ) -> Result<(), crate::secret::AuditError> {
            Ok(())
        }
    }
    let vault = Vault(std::sync::atomic::AtomicUsize::new(0));
    let decision = super::super::secret_consent::use_current_secret_label(
        &vault,
        "test",
        &ApiKeyTarget {
            scheme: "https".into(),
            host: "x.test".into(),
            port: Some(443),
            path: "/repos/a".into(),
        },
    );
    let super::super::secret_consent::LaunchDecision::Refuse(outcome) = decision else {
        panic!("unavailable vault must refuse");
    };
    Response::error_with_data(
        &req.id,
        outcome.code().unwrap(),
        "scope probe",
        json!({"resolve_calls": vault.0.load(std::sync::atomic::Ordering::SeqCst)}),
    )
}

#[tokio::test]
async fn secret_bash_dedicated_executor_keeps_scope_on_resume_and_clears_it() {
    let (dir, root) = super::super::test_support::test_root("secret-bash-dedicated");
    let ctx = super::super::test_support::test_ctx();
    ctx.update_config(|config| {
        config.project_root = Some(dir.path().into());
        config.storage_dir = Some(dir.path().join("storage"));
    });
    let executor = Arc::new(Executor::new());
    executor.register_actor(root.clone(), ctx);
    let metrics = Arc::new(DispatchPathMetrics::new());
    let stamp: subc_protocol::scope::ScopeStamp = serde_json::from_value(json!({"owner":{"kind":"reserved","module_id":"prefrontal"},"ref":"secret-bash","kind":"worker","scope_epoch":1,"owner_authorized":true})).unwrap();
    for (stamped, resumed) in [(true, false), (true, true), (false, false)] {
        let (tx, mut rx) = mpsc::channel(8);
        let (touch, _touch_rx) = mpsc::channel(8);
        let submit = || {
            submit_deferred_bash(
                false,
                &executor,
                &tx,
                &touch,
                &metrics,
                secret_bash_scope_probe,
                root.clone(),
                root.as_path().into(),
                "secret-bash".into(),
                "secret-bash".into(),
                RouteChannel {
                    channel: 1,
                    epoch: 1,
                },
                1,
                Flags::new(false, Priority::Interactive, false),
                PROTOCOL_VERSION,
                json!({"command":"echo '{{ck-secret:test}}'", "scope":{"ref":"forged-head"}}),
                crate::subc_format::FormatContext::default(),
                BashWaitCancel {
                    keepalive: None,
                    speech_seed: None,
                    run_scope: None,
                    scope: stamped.then(|| stamp.clone()),
                    late_results: false,
                    ledger_carrier: None,
                    connection: PersistentCancelSignal::new(),
                    route: PersistentCancelSignal::new(),
                    drain: drain::ModuleDrainWindow::default(),
                },
                BindTrust::FirstParty,
                crate::sandbox_spawn::AuthenticatedPrincipal::FirstParty,
                None,
                None,
                // The secret probe carries no v1 schema pin.
                None,
                resumed.then(|| vec![]),
                None,
                false,
                false,
                false,
                false,
                super::remote_policy::RemoteSource::None,
                Instant::now(),
            )
        };
        if stamped {
            crate::subc::with_secret_identity_for_test(root.as_path(), stamp.clone(), submit);
        } else {
            submit();
        }
        let done = tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .unwrap()
            .unwrap();
        let response = done.response_for_test();
        assert_eq!(
            response.data["code"],
            if stamped {
                "secrets_unavailable"
            } else {
                "secret_refused"
            }
        );
        assert_eq!(response.data["resolve_calls"], usize::from(stamped));
        assert!(matches!(
            crate::context::call_context::current_call_scopes(),
            Err(crate::secret::Ineligibility::NoScope)
        ));
    }
}
#[cfg(unix)]
static CHANGED_FILES_BUDGET_FOR_TEST: std::sync::Mutex<
    Option<aft_engine::test_bridge::bash_remote::SharedCallDeadline>,
> = std::sync::Mutex::new(None);

#[cfg(unix)]
fn changed_files_budget_running_stub(req: RawRequest, ctx: &AppContext) -> Response {
    let deadline = aft_engine::test_bridge::bash_remote::changed_files_deadline_for_spawn()
        .expect("reply deadline bound before dispatch");
    assert!(deadline.lock().unwrap().is_some());
    *CHANGED_FILES_BUDGET_FOR_TEST.lock().unwrap() = Some(deadline);
    slow_running_write_stub(req, ctx)
}

#[cfg(unix)]
#[tokio::test]
async fn changed_files_budget_clears_at_startup_handoff_before_spawn_finishes() {
    let received_at = Instant::now();
    let (dir, root) = super::super::test_support::test_root("bash-changed-files-budget");
    let ctx = super::super::test_support::test_ctx();
    ctx.update_config(|config| {
        config.foreground_wait_window_ms = 500;
        config.project_root = Some(root.as_path().into());
        config.storage_dir = Some(dir.path().join("storage"));
        config.sandbox.profile.head = crate::config::SandboxMode::Off;
        config.experimental_bash_rewrite = false;
        config.bash.changed_files = crate::config::BashChangedFiles::List;
    });
    let executor = Arc::new(Executor::new());
    executor.register_actor(root.clone(), ctx.clone());
    let mut timing = BashTimingForTest::new(received_at);
    Arc::get_mut(&mut timing).unwrap().dispatch = Some(changed_files_budget_running_stub);
    let rx = with_bash_timing_for_test(Some(timing.clone()), || {
        deadline_test_call_owned(
            &executor,
            &root,
            controlled_startup_dispatch,
            json!({"command":"printf ran > started-command", "timeout":60000}),
            received_at,
            false,
        )
    });
    let mut startup = ControlledStartup {
        call: StartupCall { dir, ctx, rx },
        timing,
    };
    let done = startup.reply_at_checkpoint().await;
    assert!(
        done.response_for_test().success,
        "{:?}",
        done.response_for_test()
    );
    let state = CHANGED_FILES_BUDGET_FOR_TEST
        .lock()
        .unwrap()
        .take()
        .expect("capture budget observed");
    assert!(
        state.lock().unwrap().is_none(),
        "handoff releases the reply budget before the executor finishes"
    );
    startup.finish().await;
}
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use serde_json::json;
use tokio::sync::{mpsc, oneshot};

use super::*;

#[cfg(unix)]
#[tokio::test]
async fn quick_terminal_spawn_replies_are_complete() {
    for (background, pty, server_completion) in [
        (true, false, false),
        (false, true, false),
        (false, false, false),
        (true, false, true),
    ] {
        let (dir, root) = super::super::test_support::test_root("quick-terminal-subc");
        let ctx = super::super::test_support::test_ctx();
        ctx.update_config(|config| {
            config.project_root = Some(dir.path().into());
            config.storage_dir = Some(dir.path().join("storage"));
            config.sandbox.profile.head = crate::config::SandboxMode::Off;
        });
        let executor = Arc::new(Executor::new());
        executor.register_actor(root.clone(), ctx);
        let metrics = Arc::new(DispatchPathMetrics::new());
        let (tx, mut rx) = mpsc::channel(8);
        let (touch, _touch_rx) = mpsc::channel(8);
        submit_deferred_bash(
            false,
            &executor,
            &tx,
            &touch,
            &metrics,
            crate::tools_test_support::completed_spawn_for_test,
            root.clone(),
            root.as_path().into(),
            "quick-terminal-session".into(),
            "quick-terminal".into(),
            RouteChannel {
                channel: 1,
                epoch: 1,
            },
            1,
            Flags::new(false, Priority::Interactive, false),
            PROTOCOL_VERSION,
            json!({"command": "printf 'quick-output\\n'; exit 7", "background": background, "pty": pty}),
            crate::subc_format::FormatContext::default(),
            BashWaitCancel {
                keepalive: None,
                speech_seed: None,
                run_scope: None,
                scope: None,
                late_results: false,
                ledger_carrier: None,
                connection: PersistentCancelSignal::new(),
                route: PersistentCancelSignal::new(),
                drain: drain::ModuleDrainWindow::default(),
            },
            BindTrust::FirstParty,
            crate::sandbox_spawn::AuthenticatedPrincipal::FirstParty,
            None,
            None,
            None,
            None,
            None,
            false,
            false,
            false,
            server_completion,
            super::remote_policy::RemoteSource::None,
            Instant::now(),
        );
        let done = tokio::time::timeout(Duration::from_secs(15), rx.recv())
            .await
            .unwrap()
            .unwrap();
        let response = done.response_for_test();
        assert!(response.success, "{response:?}");
        assert_eq!(response.data["status"], "failed");
        let task_id = response.data["task_id"].as_str().unwrap();
        let text = done.text_for_test().unwrap();
        assert!(text.contains(task_id), "reply must name its task: {text:?}");
        if (background || pty) && !server_completion {
            assert!(
                text.contains(
                    &crate::commands::bash_orchestrate::format_background_launch(
                        task_id, pty, false, false
                    )
                ),
                "launch must include task guidance: {text}"
            );
        } else {
            assert!(text.contains("quick-output"), "{text}");
            assert!(text.contains("[exit code: 7]"), "{text}");
            assert_eq!(response.data["exit_code"], 7);
        }
    }
}

#[test]
fn late_nonfatal_bash_error_after_handoff_logs_identity_without_another_reply() {
    let (_dir, root) = super::super::test_support::test_root("late-nonfatal-log");
    let ctx = super::super::test_support::test_ctx();
    let claim = drain::BashCallClaim::default();
    assert!(claim.claim_for_deadline_handoff());
    let (tx, mut rx) = mpsc::channel(1);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (_, lines) = crate::logging::capture_log_lines(|| {
        runtime.block_on(send_ready_bash_result(
            &tx,
            &DispatchPathMetrics::new(),
            RouteChannel {
                channel: 1,
                epoch: 1,
            },
            116,
            Flags::new(false, Priority::Interactive, false),
            PROTOCOL_VERSION,
            root,
            "late-error".into(),
            ToolCallResult {
                text: "late error".into(),
                response: Response::error(
                    "late-error",
                    "execution_failed",
                    "late failure\nsecond line",
                ),
            },
            &ctx,
            &crate::subc_format::FormatContext::default(),
            None,
            &claim,
            "late-task",
            "late-session",
        ))
    });
    assert_eq!(lines.len(), 1, "one canonical warning: {lines:?}");
    let line = &lines[0];
    assert!(
        line.contains("late bash result discarded after handoff"),
        "{line}"
    );
    assert!(line.contains("task_id=\"late-task\""), "{line}");
    assert!(line.contains("session=\"late-session\""), "{line}");
    assert!(
        line.contains("error=\"late failure\\nsecond line\""),
        "{line}"
    );
    assert!(!line.contains('\n'), "warning must fit one line: {line:?}");
    assert!(
        rx.try_recv().is_err(),
        "handoff already answered and settled the request"
    );
}

#[test]
fn failed_background_handoff_logs_identity_and_keeps_status_observable() {
    use aft_engine::test_bridge::bash_remote::{with_task_io_fault, TaskIoFault};

    let (dir, _root) = super::super::test_support::test_root("detach-failure-log");
    let ctx = super::super::test_support::test_ctx();
    ctx.update_config(|config| {
        config.project_root = Some(dir.path().into());
        config.storage_dir = Some(dir.path().join("storage"));
        config.sandbox.profile.head = crate::config::SandboxMode::Off;
    });
    let marker = dir.path().join("started");
    let release = dir.path().join("release");
    let _release_guard = DeferredWaitReleaseGuard(vec![release.clone()]);
    let marker_path = marker.to_string_lossy().replace('\\', "/");
    let release_path = release.to_string_lossy().replace('\\', "/");
    let command = if cfg!(windows) {
        format!(
            "Set-Content -Path '{marker_path}' -Value started; {}; Write-Output 'handoff-finished'",
            crate::test_gate::powershell_gate(&release_path, 20)
        )
    } else {
        format!(
            "printf started > '{marker_path}'; {}; printf 'handoff-finished\\n'",
            crate::test_gate::gate_exists(&format!("'{release_path}'"), "sleep 0.02")
        )
    };
    let session = "detach-log-session";
    let request = RawRequest {
        id: "detach-log".into(),
        command: "bash".into(),
        lsp_hints: None,
        session_id: Some(session.into()),
        params: json!({ "command": command, "timeout": 60000 }),
    };
    let spawned = running_bash_stub(request, &ctx);
    assert!(spawned.success, "{spawned:?}");
    let task_id = spawned.data["task_id"].as_str().unwrap().to_string();
    let started_by = Instant::now() + Duration::from_secs(10);
    while !marker.exists() {
        assert!(
            Instant::now() < started_by,
            "foreground command must actually start"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let registry = ctx.bash_background();
    registry.register_foreground_task(session, &task_id);
    let target = drain::BashDetachTarget {
        reply_cache: registry.drain_reply_cache(&task_id, session),
        run_scoped: false,
        task_id: task_id.clone(),
        session_id: session.into(),
        wait_mode: false,
        worker_session: false,
        server_completion: false,
        late_results: false,
        registry: registry.clone(),
        request_id: "detach-log".into(),
        ver: PROTOCOL_VERSION,
        flags: Flags::new(false, Priority::Interactive, false),
        format_context: crate::subc_format::FormatContext::default(),
    };
    let (_, lines) = crate::logging::capture_log_lines(|| {
        with_task_io_fault(TaskIoFault::RunningEnospc, || {
            detach_held_bash_sync(target, false)
        })
    });
    let warnings: Vec<_> = lines
        .iter()
        .filter(|line| line.contains("bash background handoff failed"))
        .collect();
    assert_eq!(warnings.len(), 1, "one handoff warning: {lines:?}");
    let line = warnings[0];
    assert!(line.contains(&format!("task_id={task_id:?}")), "{line}");
    assert!(line.contains("session=\"detach-log-session\""), "{line}");
    assert!(
        line.contains("error=\"failed to promote background task:"),
        "{line}"
    );
    assert!(!line.contains('\n'), "warning must fit one line: {line:?}");

    // A failed metadata write must not destroy the task id that the caller
    // already received. Exercise the same status handler the caller can use.
    let status_request = RawRequest {
        id: "status-after-detach-error".into(),
        command: "bash_status".into(),
        lsp_hints: None,
        session_id: Some(session.into()),
        params: json!({ "task_id": task_id }),
    };
    let running = crate::commands::bash_status::handle(&status_request, &ctx);
    assert!(running.success, "{running:?}");
    assert_eq!(running.data["status"], "running", "{running:?}");
    std::fs::write(&release, b"release").unwrap();
    let completed_by = Instant::now() + Duration::from_secs(10);
    let completed = loop {
        let status = crate::commands::bash_status::handle(&status_request, &ctx);
        assert!(status.success, "{status:?}");
        if status.data["status"] == "completed" {
            break status;
        }
        assert!(
            Instant::now() < completed_by,
            "command must finish after release: {status:?}"
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(completed.data["exit_code"], 0, "{completed:?}");
    let task = registry.test_task(&task_id).unwrap();
    let state = task.test_state().lock().unwrap();
    let notify = state.metadata().notify_on_completion;
    let delivered = state.metadata().completion_delivered;
    drop(state);
    let notices = registry.drain_completions().len();
    eprintln!("failed-detach observation: running_status={} terminal_status={} exit_code={} notify_on_completion={notify} completion_delivered={delivered} completion_notices={notices}",
            running.data["status"], completed.data["status"], completed.data["exit_code"]);
}

#[tokio::test]
async fn late_promotion_fatal_signals_teardown_without_settling_hold_twice() {
    let (_dir, root) = super::super::test_support::test_root("late-promotion-fatal");
    let ctx = super::super::test_support::test_ctx();
    let route = RouteChannel {
        channel: 1,
        epoch: 1,
    };
    let metrics = DispatchPathMetrics::new();
    let claim = drain::BashCallClaim::default();
    assert!(claim.claim_for_deadline_handoff());
    let (completion_tx, mut completion_rx) = mpsc::channel(1);
    send_ready_bash_result(
        &completion_tx,
        &metrics,
        route,
        116,
        Flags::new(false, Priority::Interactive, false),
        PROTOCOL_VERSION,
        root.clone(),
        "late-panic".into(),
        ToolCallResult {
            text: "forced panic".into(),
            response: Response::error("late-panic", "actor_fatal", "forced panic"),
        },
        &ctx,
        &crate::subc_format::FormatContext::default(),
        None,
        &claim,
        "late-task",
        "late-session",
    )
    .await;
    let done = tokio::time::timeout(Duration::from_secs(30), completion_rx.recv())
        .await
        .expect("late fatal must still reach the completion queue")
        .expect("late fatal observation");
    assert!(done.fatal);
    assert!(done.result.is_none(), "handoff already answered the caller");
    assert!(!done.settles_hold, "handoff already settled its accounting");

    let mut meta = RootMeta::new(Instant::now());
    meta.active_bash_waits = 1;
    let mut roots = HashMap::from([(root.clone(), meta)]);
    let mut cancels = HashMap::from([(
        route,
        RouteBashCancel {
            token: PersistentCancelSignal::new(),
            active_waits: 1,
        },
    )]);
    metrics.held_bash_calls.insert(route, 117);
    let (tx, mut rx) = mpsc::channel::<WriterFrame>(2);
    let shutdown = Arc::new(Notify::new());
    handle_bash_deferred_completion(
        &tx,
        done,
        &HashMap::new(),
        &mut roots,
        &mut cancels,
        &shutdown,
        &metrics,
    )
    .await
    .unwrap();
    assert_eq!(
        roots[&root].active_bash_waits, 1,
        "retain the sibling's hold"
    );
    assert_eq!(
        cancels[&route].active_waits, 1,
        "retain the sibling's cancellation entry"
    );
    assert!(metrics.held_bash_calls.request_cancel(route, 117));
    for channel in [1, 0] {
        let frame = rx.recv().await.expect("fatal goodbye").frame;
        assert_eq!(frame.header.ty, FrameType::Goodbye);
        assert_eq!(frame.header.channel, channel);
    }
    assert!(rx.try_recv().is_err(), "no second tool response");
    tokio::time::timeout(Duration::from_secs(30), shutdown.notified())
        .await
        .expect("fatal shutdown");
}

#[test]
fn foreground_background_and_pty_share_submit_deferred_spawn_path() {
    let source = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/src/subc/bash.rs"));
    let submit = source
        .split_once("fn submit_deferred_bash(")
        .and_then(|(_, source)| source.split("async fn run_deferred_bash_wait").next())
        .expect("submit_deferred_bash source");
    assert_eq!(
        submit.matches("dispatch(raw_req, ctx)").count(),
        1,
        "all bash modes must use the same authenticated dispatch"
    );
    let dispatch = submit.find("dispatch(raw_req, ctx)").unwrap();
    let mode_branch = submit
        .find("if launch_answers_now && (is_pty || settings.background)")
        .expect("background/PTY branch");
    let foreground_wait = submit
        .find("select_foreground_wait_window_ms")
        .expect("foreground branch");
    assert!(dispatch < mode_branch && mode_branch < foreground_wait);
    assert!(submit.contains("with_authenticated_principal"));
}

// The deferred result is only useful after spawn; publish its task id so
// the test can wait for the corresponding registry transition.
static PENDING_MESSAGE_TASK_ID_TX: std::sync::LazyLock<
    std::sync::Mutex<Option<oneshot::Sender<String>>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(None));

fn running_bash_stub_with_task_id(req: RawRequest, ctx: &AppContext) -> Response {
    let response = running_bash_stub(req, ctx);
    if let Some(sender) = PENDING_MESSAGE_TASK_ID_TX
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take()
    {
        let task_id = response
            .data
            .get("task_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let _ = sender.send(task_id);
    }
    response
}

fn observe_worker_jail(req: RawRequest, _ctx: &AppContext) -> Response {
    Response::error_with_data(
        &req.id,
        "worker_jail_observation",
        "test dispatch observes the shell policy without spawning",
        json!({"worker_jail": crate::sandbox_spawn::worker_jail_active()}),
    )
}

fn observe_ledger_identity(req: RawRequest, _ctx: &AppContext) -> Response {
    Response::error_with_data(
        &req.id,
        "ledger_identity_observation",
        "test dispatch observes the ledger identity a task would record",
        json!({
            "task_requester": aft_engine::test_bridge::bash_remote::call_key_for_new_task("task").requester,
            "ledger_carrier": aft_engine::test_bridge::bash_remote::bash_background::registry::ledger_spawn_for_test()
                .map(|key| key.carrier),
        }),
    )
}

/// A codemode program's shell call spawns with its head agent's
/// principal, but its task and its call-ledger row both name the run
/// route's carrier, so the run route's late_results finds the result.
#[tokio::test]
async fn run_shell_task_and_ledger_row_name_the_run_route_carrier() {
    let (_dir, root) = super::super::test_support::test_root("run-shell-carrier");
    let executor = Arc::new(Executor::new());
    executor.register_actor(root.clone(), super::super::test_support::test_ctx());
    let metrics = Arc::new(DispatchPathMetrics::new());
    let (tx, mut rx) = mpsc::channel(8);
    let (touch, _touch_rx) = mpsc::channel(8);
    submit_deferred_bash(
        false,
        &executor,
        &tx,
        &touch,
        &metrics,
        observe_ledger_identity,
        root.clone(),
        root.as_path().into(),
        "head-session".into(),
        "run-shell-carrier".into(),
        RouteChannel {
            channel: 1,
            epoch: 1,
        },
        1,
        Flags::new(false, Priority::Interactive, false),
        PROTOCOL_VERSION,
        json!({"command":"echo test","timeout":5000}),
        crate::subc_format::FormatContext::default(),
        BashWaitCancel {
            keepalive: None,
            speech_seed: None,
            run_scope: None,
            scope: None,
            late_results: true,
            ledger_carrier: Some("reserved:basal".into()),
            connection: PersistentCancelSignal::new(),
            route: PersistentCancelSignal::new(),
            drain: drain::ModuleDrainWindow::default(),
        },
        BindTrust::FirstParty,
        crate::sandbox_spawn::AuthenticatedPrincipal::RouteBind {
            trust: crate::sandbox_spawn::PrincipalTrust::FirstParty,
            route_channel: 7,
            route_epoch: 1,
            project_root: root.as_path().into(),
            harness: "opencode".into(),
            session_id: "head-session".into(),
            principal_id: Some("direct".into()),
        },
        None,
        Some("program-shell".into()),
        None,
        None,
        None,
        false,
        false,
        false,
        true,
        super::remote_policy::RemoteSource::None,
        Instant::now(),
    );
    let done = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();
    let response = done.response_for_test();
    assert_eq!(response.data["code"], "ledger_identity_observation");
    assert_eq!(response.data["task_requester"], "reserved:basal");
    assert_eq!(response.data["ledger_carrier"], "reserved:basal");
}

#[tokio::test]
async fn consent_routing_does_not_choose_worker_shell_confinement() {
    for worker_jail in [false, true] {
        let (_dir, root) = super::super::test_support::test_root("consent-shell-policy");
        let executor = Arc::new(Executor::new());
        executor.register_actor(root.clone(), super::super::test_support::test_ctx());
        let metrics = Arc::new(DispatchPathMetrics::new());
        let (tx, mut rx) = mpsc::channel(8);
        let (touch, _touch_rx) = mpsc::channel(8);
        {
            let _route = crate::access_policy::ask_route_guard(Some(
                crate::access_policy::AskRoute::Consent {
                    once: Vec::new(),
                    launch: None,
                },
            ));
            submit_deferred_bash(
                false,
                &executor,
                &tx,
                &touch,
                &metrics,
                observe_worker_jail,
                root.clone(),
                root.as_path().into(),
                "consent-shell".into(),
                "jail-observation".into(),
                RouteChannel {
                    channel: 1,
                    epoch: 1,
                },
                1,
                Flags::new(false, Priority::Interactive, false),
                PROTOCOL_VERSION,
                json!({"command":"echo test","timeout":5000}),
                crate::subc_format::FormatContext::default(),
                BashWaitCancel {
                    keepalive: None,
                    speech_seed: None,
                    run_scope: None,
                    scope: None,
                    late_results: false,
                    ledger_carrier: None,
                    connection: PersistentCancelSignal::new(),
                    route: PersistentCancelSignal::new(),
                    drain: drain::ModuleDrainWindow::default(),
                },
                BindTrust::FirstParty,
                crate::sandbox_spawn::AuthenticatedPrincipal::FirstParty,
                None,
                None,
                None,
                None,
                None,
                false,
                false,
                worker_jail,
                true,
                super::remote_policy::RemoteSource::None,
                Instant::now(),
            );
        }
        let done = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap();
        let response = done.response_for_test();
        assert_eq!(response.data["code"], "worker_jail_observation");
        assert_eq!(
            response.data["worker_jail"],
            json!(worker_jail),
            "heads ask without confinement; workers still require it"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn scope_confirmation_kills_a_task_registered_after_its_snapshot() {
    let (_dir, root) = super::super::test_support::test_root("late-scope-registration");
    let ctx = super::super::test_support::test_ctx();
    let registry = ctx.bash_background().clone();
    let scope = subc_protocol::scope::ScopeStamp::new(
        Principal::Reserved {
            module_id: "owner".into(),
        },
        "scope",
        1,
        subc_protocol::scope::ScopeKind::Head,
    )
    .with_owner_authorized(true);
    registry.kill_scope(&scope);
    let executor = Arc::new(Executor::new());
    executor.register_actor(root.clone(), ctx);
    let metrics = Arc::new(DispatchPathMetrics::new());
    let (completion_tx, mut completion_rx) = mpsc::channel(8);
    let (touch_tx, _touch_rx) = mpsc::channel(8);
    submit_deferred_bash(
        false,
        &executor,
        &completion_tx,
        &touch_tx,
        &metrics,
        running_bash_stub,
        root.clone(),
        root.as_path().into(),
        "late-session".into(),
        "late-call".into(),
        RouteChannel {
            channel: 1,
            epoch: 1,
        },
        1,
        Flags::new(false, Priority::Interactive, false),
        PROTOCOL_VERSION,
        json!({"command":"sleep 2","timeout":10000,"foreground_orchestrate":true,"block_to_completion":true}),
        crate::subc_format::FormatContext::default(),
        BashWaitCancel {
            keepalive: None,
            speech_seed: None,
            run_scope: None,
            scope: Some(scope),
            late_results: false,
            ledger_carrier: None,
            connection: PersistentCancelSignal::new(),
            route: PersistentCancelSignal::new(),
            drain: drain::ModuleDrainWindow::default(),
        },
        BindTrust::FirstParty,
        crate::sandbox_spawn::AuthenticatedPrincipal::FirstParty,
        None,
        None,
        None,
        None,
        None,
        false,
        false,
        false,
        true,
        super::remote_policy::RemoteSource::None,
        Instant::now(),
    );
    let completion = tokio::time::timeout(Duration::from_secs(5), completion_rx.recv())
        .await
        .unwrap()
        .unwrap();
    let response = completion.response_for_test();
    assert_eq!(response.data["status"], "killed", "{response:?}");
    let task = response.data["task_id"].as_str().unwrap();
    assert_eq!(
        registry
            .status(task, "late-session", None, None, 0)
            .unwrap()
            .info
            .status_reason
            .as_deref(),
        Some(crate::bash_background::registry::SCOPE_REVOKED_REASON)
    );
}

#[cfg(unix)]
#[tokio::test]
async fn v1_server_completion_holds_foreground_and_background_launches() {
    let ctx = super::super::test_support::test_ctx();
    let registry = ctx.bash_background().clone();
    let target = drain::BashDetachTarget {
        reply_cache: registry.drain_reply_cache("bash-00000000000000aa", "session"),
        run_scoped: false,
        task_id: "bash-00000000000000aa".into(),
        session_id: "session".into(),
        wait_mode: false,
        worker_session: false,
        server_completion: true,
        late_results: false,
        registry,
        request_id: "request".into(),
        ver: PROTOCOL_VERSION,
        flags: Flags::new(false, Priority::Interactive, false),
        format_context: Default::default(),
    };
    let detached = build_detached_frame(&target, 1, 1, 1).unwrap();
    assert_eq!(detached.header.ty, FrameType::Error);
    let detached: Value = serde_json::from_slice(&detached.body).unwrap();
    assert_eq!(detached["code"], "detached");
    // The runner shows only the code and message, so the message names
    // the task the command became and how to reach it.
    assert_eq!(
            detached["message"],
            "call detached; command still running in the background as bash-00000000000000aa. A completion reminder will be delivered automatically; use bash_status({ taskId: \"bash-00000000000000aa\" }) to inspect output or bash_kill({ taskId: \"bash-00000000000000aa\" }) to terminate.\nDetached because AFT is restarting.\nThis task has no kill deadline."
        );
    assert_eq!(
        detached["detail"],
        json!({"task_id":"bash-00000000000000aa","late_results":false})
    );
    for background in [false, true] {
        let (_dir, root) = super::super::test_support::test_root("v1-shell-completion");
        let ctx = super::super::test_support::test_ctx();
        ctx.update_config(|config| config.foreground_wait_window_ms = 10);
        let executor = Arc::new(Executor::new());
        executor.register_actor(root.clone(), ctx);
        let metrics = Arc::new(DispatchPathMetrics::new());
        let (completion_tx, mut completion_rx) = mpsc::channel(8);
        let (touch_tx, _touch_rx) = mpsc::channel(8);
        let started = Instant::now();
        submit_deferred_bash(
            false,
            &executor,
            &completion_tx,
            &touch_tx,
            &metrics,
            running_bash_stub,
            root.clone(),
            root.as_path().into(),
            "v1-session".into(),
            "v1-shell".into(),
            RouteChannel {
                channel: 1,
                epoch: 1,
            },
            1,
            Flags::new(false, Priority::Interactive, false),
            PROTOCOL_VERSION,
            json!({"command":"sleep 0.2", "timeout":5000,"background":background,"foreground_orchestrate":true,"block_to_completion":true}),
            crate::subc_format::FormatContext::default(),
            BashWaitCancel {
                keepalive: None,
                speech_seed: None,
                run_scope: None,
                scope: None,
                late_results: false,
                ledger_carrier: None,
                connection: PersistentCancelSignal::new(),
                route: PersistentCancelSignal::new(),
                drain: drain::ModuleDrainWindow::default(),
            },
            BindTrust::FirstParty,
            crate::sandbox_spawn::AuthenticatedPrincipal::FirstParty,
            None,
            None,
            None,
            None,
            None,
            false,
            false,
            false,
            true,
            super::remote_policy::RemoteSource::None,
            Instant::now(),
        );
        let completion = tokio::time::timeout(Duration::from_secs(5), completion_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(
            started.elapsed() >= Duration::from_millis(100),
            "returned before command completion"
        );
        let response = completion.response_for_test();
        assert_ne!(
            response.data.get("status").and_then(Value::as_str),
            Some("running")
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(100), completion_rx.recv())
                .await
                .is_err()
        );
    }
}

struct DeferredWaitReleaseGuard(Vec<std::path::PathBuf>);

fn deadline_test_call(
    executor: &Arc<Executor>,
    root: &ProjectRootId,
    dispatch: DispatchFn,
    arguments: Value,
) -> mpsc::Receiver<BashDeferredCompletion> {
    deadline_test_call_received(executor, root, dispatch, arguments, Instant::now())
}

fn pending_message_command() -> &'static str {
    // Windows can select cmd.exe, PowerShell, or Git Bash at runtime.
    if cfg!(windows) {
        "ping -n 2 127.0.0.1"
    } else {
        "sleep 1"
    }
}

#[tokio::test]
async fn pending_message_detach_preserves_subc_wait_mode_eligibility() {
    const HANG_GUARD: Duration = Duration::from_secs(60);
    for wait in [true, false] {
        let (_dir, root) = super::super::test_support::test_root("pending-bash-message");
        let ctx = super::super::test_support::test_ctx();
        let registry = ctx.bash_background().clone();
        registry.request_wait_mode_detach("deadline-session");
        let executor = Arc::new(Executor::new());
        executor.register_actor(root.clone(), ctx);
        let (task_id_tx, task_id_rx) = oneshot::channel();
        *PENDING_MESSAGE_TASK_ID_TX
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(task_id_tx);
        let mut arguments = json!({"command": pending_message_command(), "timeout": 10_000});
        if wait {
            arguments["wait"] = json!(true);
        }
        let mut replies =
            deadline_test_call(&executor, &root, running_bash_stub_with_task_id, arguments);
        let task_id = tokio::time::timeout(HANG_GUARD, task_id_rx)
            .await
            .expect("bash stub did not publish the spawned task id")
            .expect("bash stub dropped the task id sender");
        assert!(!task_id.is_empty(), "bash stub did not start a task");
        if wait {
            tokio::time::timeout(HANG_GUARD, async {
                while !registry.wait_mode_detach_pending("deadline-session") && replies.is_empty() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("pending detach was neither attached to the wait nor answered");
        } else {
            tokio::time::timeout(HANG_GUARD, async {
                while !registry.is_task_terminal(&task_id) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("bash task did not reach a terminal state");
        }
        let completion = tokio::time::timeout(HANG_GUARD, replies.recv())
            .await
            .expect("deferred bash response did not follow the task state transition")
            .unwrap();
        let response = completion.result.unwrap().response;
        if let Some(task_id) = response.data["task_id"].as_str() {
            let _ = registry.kill(task_id, "deadline-session");
        }
        assert!(response.success, "{response:?}");
        assert_eq!(
            response
                .data
                .to_string()
                .contains("Detached because a user message arrived"),
            wait,
            "{response:?}"
        );
        if !wait {
            assert_eq!(response.data["status"], "completed", "{response:?}");
            assert_eq!(response.data["exit_code"], 0, "{response:?}");
        }
    }
}

fn deadline_test_call_received(
    executor: &Arc<Executor>,
    root: &ProjectRootId,
    dispatch: DispatchFn,
    arguments: Value,
    received_at: Instant,
) -> mpsc::Receiver<BashDeferredCompletion> {
    deadline_test_call_owned(executor, root, dispatch, arguments, received_at, false)
}

fn deadline_test_call_owned(
    executor: &Arc<Executor>,
    root: &ProjectRootId,
    dispatch: DispatchFn,
    arguments: Value,
    received_at: impl Into<crate::blocking_wait::ReplyBudget>,
    server_completion: bool,
) -> mpsc::Receiver<BashDeferredCompletion> {
    let metrics = Arc::new(DispatchPathMetrics::new());
    deadline_test_call_controlled(
        executor,
        root,
        dispatch,
        arguments,
        received_at,
        server_completion,
        false,
        metrics,
        BashWaitCancel {
            keepalive: None,
            speech_seed: None,
            run_scope: None,
            scope: None,
            late_results: false,
            ledger_carrier: None,
            connection: PersistentCancelSignal::new(),
            route: PersistentCancelSignal::new(),
            drain: drain::ModuleDrainWindow::default(),
        },
    )
}

#[allow(clippy::too_many_arguments)]
fn deadline_test_call_controlled(
    executor: &Arc<Executor>,
    root: &ProjectRootId,
    dispatch: DispatchFn,
    arguments: Value,
    received_at: impl Into<crate::blocking_wait::ReplyBudget>,
    server_completion: bool,
    worker_session: bool,
    metrics: Arc<DispatchPathMetrics>,
    cancel: BashWaitCancel,
) -> mpsc::Receiver<BashDeferredCompletion> {
    let (tx, rx) = mpsc::channel(8);
    let (touch_tx, _) = mpsc::channel(8);
    let repeat = crate::run_tool_call::RepeatObservation::for_agent_call(
        "deadline-session",
        "bash",
        &arguments,
        false,
        false,
        false,
    );
    submit_deferred_bash(
        false,
        executor,
        &tx,
        &touch_tx,
        &metrics,
        dispatch,
        root.clone(),
        root.as_path().into(),
        "deadline-session".into(),
        "deadline-call".into(),
        RouteChannel {
            channel: 1,
            epoch: 1,
        },
        1,
        Flags::new(false, Priority::Interactive, false),
        PROTOCOL_VERSION,
        arguments,
        crate::subc_format::FormatContext::default(),
        cancel,
        BindTrust::FirstParty,
        crate::sandbox_spawn::AuthenticatedPrincipal::FirstParty,
        None,
        None,
        None,
        None,
        repeat,
        worker_session,
        false,
        false,
        server_completion,
        super::remote_policy::RemoteSource::None,
        received_at,
    );
    rx
}

#[cfg(unix)]
#[test]
fn blocking_bash_hands_back_before_client_deadline() {
    fn held_running_stub(req: RawRequest, ctx: &AppContext) -> Response {
        let response = gated_running_stub(req, ctx);
        let timing = BASH_TIMING_FOR_TEST.with(|slot| slot.borrow().clone().unwrap());
        BashTimingForTest::wait(&timing.result, "spawn result");
        response
    }

    tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .max_blocking_threads(1)
            .build()
            .unwrap()
            .block_on(async {
                for mode in ["wait", "block_to_completion"] {
                    let (_dir, root) =
                        super::super::test_support::test_root("bash-client-deadline");
                    let ctx = super::super::test_support::test_ctx();
                    let executor = Arc::new(Executor::new());
                    executor.register_actor(root.clone(), ctx.clone());
                    let started = tokio::time::Instant::now();
                    let mut timing = BashTimingForTest::new(started.into_std());
                    Arc::get_mut(&mut timing).unwrap().reply_uses_clock = true;
                    BashTimingForTest::release(&timing.admission);
                    let budget = crate::blocking_wait::ReplyBudget::new(
                        started.into_std(),
                        Some((started + Duration::from_secs(3)).into_std()),
                    ).with_runtime_clock();
                    let mut args = json!({"command":"sleep 10","timeout":10000});
                    args[mode] = json!(true);
                    let mut rx = with_bash_timing_for_test(Some(timing.clone()), || {
                        deadline_test_call_owned(
                            &executor,
                            &root,
                            held_running_stub,
                            args,
                            budget,
                            false,
                        )
                    });
                    tokio::select! {
                        biased;
                        done = rx.recv() => panic!("{mode}: answered before registration: {:?}", done.map(|done| copy_response(done.response_for_test()))),
                        _ = timing.committed.notified() => {},
                    }

                    // Keep ordinary task observation off the blocking pool so only the
                    // Tokio reply-deadline timer can hand back the still-running task.
                    // Prevent polling the child before the blocker below holds
                    // the only pool thread: held_running_stub delays returning
                    // the task id until timing.result is released.
                    let (occupied_tx, occupied_rx) = std::sync::mpsc::channel();
                    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
                    let blocker = tokio::task::spawn_blocking(move || {
                        occupied_tx.send(()).unwrap();
                        let _ = release_rx.recv();
                    });
                    occupied_rx.recv().unwrap();
                    // Startup bookkeeping consumes the receipt-relative budget
                    // before the reply watchdog is armed, too.
                    tokio::time::advance(Duration::from_millis(100)).await;
                    BashTimingForTest::release(&timing.result);
                    tokio::select! {
                        biased;
                        done = rx.recv() => panic!("{mode}: answered before reply watchdog: {:?}", done.map(|done| copy_response(done.response_for_test()))),
                        _ = timing.reply.armed.notified() => {},
                    }
                    let armed_at = tokio::time::Instant::now();
                    timing.reply.fire.notify_one();
                    // Earlier calls can leave observation timers alive while
                    // executor startup awaits. Paused Tokio may advance to
                    // those timers, so target the receipt's absolute boundary
                    // rather than adding another full interval after arming.
                    let before_deadline = started + Duration::from_millis(1499);
                    assert!(armed_at < before_deadline);
                    tokio::time::advance(before_deadline - armed_at).await;
                    let early_reply = rx.try_recv();
                    assert!(matches!(
                        &early_reply,
                        Err(mpsc::error::TryRecvError::Empty)
                    ), "{mode}: reply before deadline; armed after {:?}, now {:?}: {:?}",
                        armed_at - started,
                        tokio::time::Instant::now() - started,
                        early_reply.map(|done| copy_response(done.response_for_test())));

                    let cutoff = started + Duration::from_millis(2500);
                    // A running blocking job inhibits Tokio's automatic clock
                    // advancement, so drive the clock while it holds the pool.
                    let done = loop {
                        if let Ok(done) = rx.try_recv() {
                            break done;
                        }
                        assert!(
                            tokio::time::Instant::now() < cutoff,
                            "{mode}: blocking bash must hand back before transport expiry"
                        );
                        tokio::time::advance(Duration::from_millis(1)).await;
                        tokio::task::yield_now().await;
                    };
                    let replied_at = tokio::time::Instant::now();
                    drop(release_tx);
                    blocker.await.unwrap();
                    let response = done.response_for_test();
                    let task = response.data["task_id"].as_str().expect("running task id");

                    // Cleanup can outlive the client's deadline without making a timely
                    // reply late. Measure receipt, not synchronous process termination.
                    tokio::time::advance(Duration::from_secs(3)).await;
                    let _ = ctx.bash_background().kill(task, "deadline-session");
                    assert!(response.success, "{response:?}");
                    assert_eq!(response.data["status"], "running", "{response:?}");
                    assert!(
                        replied_at < cutoff,
                        "{mode}: reply arrived after safety cutoff: {:?}",
                        replied_at - started
                    );
                }
            });
}

#[tokio::test]
async fn bash_deadline_counts_reader_queue_time_from_receipt() {
    let (_dir, root) = super::super::test_support::test_root("bash-receipt-clock");
    let ctx = super::super::test_support::test_ctx();
    ctx.update_config(|config| config.foreground_wait_window_ms = 2000);
    let executor = Arc::new(Executor::new());
    executor.register_actor(root.clone(), ctx);
    let mut rx = deadline_test_call_received(
        &executor,
        &root,
        slow_start_stub,
        json!({"command":"sleep 3", "timeout":60000}),
        Instant::now() - Duration::from_secs(3),
    );
    let done = tokio::time::timeout(Duration::from_millis(150), rx.recv())
        .await
        .expect("time spent in the reader queue is part of startup's reply budget")
        .unwrap();
    assert_eq!(done.response_for_test().data["code"], "bash_start_deadline");
}

#[cfg(unix)]
#[tokio::test]
async fn remote_timeout_metadata_cannot_hold_capped_bash_past_promotion() {
    use aft_engine::test_bridge::bash_remote::remote_support::accepted_task_past_runner_timeout_for_test;

    fn dispatch_registered_task(req: RawRequest, _: &AppContext) -> Response {
        Response::success(
            req.id,
            json!({"task_id": req.params["command"], "status": "running", "mode": "pipes"}),
        )
    }

    let (_root_dir, root) = super::super::test_support::test_root("bash-remote-runtime-metadata");
    let ctx = super::super::test_support::test_ctx();
    ctx.update_config(|config| config.bash.worker_wait_max_ms = 60_000);
    let (_task_dir, task) =
        accepted_task_past_runner_timeout_for_test(ctx.bash_background(), "deadline-session");
    let executor = Arc::new(Executor::new());
    executor.register_actor(root.clone(), ctx);
    let timing = BashTimingForTest::new(Instant::now());
    // The wait window has elapsed. Keep the fallback reply timer paused
    // so the call must move the command to the background to answer.
    let receipt = Instant::now() - Duration::from_secs(60);
    let mut reply = with_bash_timing_for_test(Some(timing), || {
        deadline_test_call_owned(
            &executor,
            &root,
            dispatch_registered_task,
            json!({"command": task.task_id(), "wait": true}),
            receipt,
            true,
        )
    });
    let completion = tokio::time::timeout(Duration::from_secs(5), reply.recv())
        .await
        .expect("remote timeout metadata must not suppress promotion at the wait cap")
        .unwrap();
    let response = completion.response_for_test();
    assert_eq!(response.data["task_id"], task.task_id());
    assert_eq!(response.data["status"], "running");
    let state = task.test_lock_state().unwrap();
    assert!(!state.metadata().is_terminal());
    assert!(!state.metadata().remote.as_ref().unwrap().cancel_requested);
}

/// The fake runner's connection file for [`remote_runon_stub`]; a dispatch
/// function is a plain `fn`, so it cannot capture one.
#[cfg(unix)]
static REMOTE_RUNON_CONNECTION: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<PathBuf, PathBuf>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

/// Runs the bash handler with a remote policy pointing at the fake runner.
#[cfg(unix)]
fn remote_runon_stub(mut req: RawRequest, ctx: &AppContext) -> Response {
    req.params
        .as_object_mut()
        .unwrap()
        .entry("workdir")
        .or_insert_with(|| json!(ctx.config().project_root));
    let launch = crate::bash_background::RemoteLaunch {
        explicit_runon: false,
        requested_platform: None,
        requested_vcpus: None,
        requested_memory_mib: None,
        requested_network: false,
        configured_env_names: Vec::new(),
        return_paths: Vec::new(),
        connection_file: REMOTE_RUNON_CONNECTION
            .lock()
            .unwrap()
            .get(ctx.config().project_root.as_ref().unwrap())
            .cloned(),
        harness: "broca".into(),
        session: "session".into(),
        params: crate::exec_remote::FrozenParams {
            remote_exec: Some(crate::exec_remote::policy::RemoteExecPolicy {
                enabled: true,
                ..Default::default()
            }),
            ..Default::default()
        },
    };
    crate::bash_background::with_remote_policy(Some(launch), || {
        crate::commands::bash::handle(&req, ctx)
    })
}

#[cfg(unix)]
#[tokio::test]
async fn subc_blocking_runon_queued_past_its_timeout_answers_with_job_and_phase() {
    use aft_engine::test_bridge::bash_remote::remote_wire::{daemon, id, Script};
    // Keep the accepted job queued until the call hands it back.
    let daemon = daemon(Script::GatedStages { position: 7 }, "exec-remote/v1").await;
    let (dir, root) = super::super::test_support::test_root("remote-handback");
    REMOTE_RUNON_CONNECTION
        .lock()
        .unwrap()
        .insert(dir.path().into(), daemon.connection().clone());
    assert!(std::process::Command::new("git")
        .args(["init", "--quiet"])
        .current_dir(dir.path())
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_COMMON_DIR")
        .status()
        .unwrap()
        .success());
    let ctx = super::super::test_support::test_ctx();
    ctx.update_config(|config| {
        config.project_root = Some(dir.path().into());
        config.remote_exec.enabled = true;
        config.sandbox.profile.head = crate::config::SandboxMode::Off;
    });
    let executor = Arc::new(Executor::new());
    executor.register_actor(root.clone(), ctx.clone());
    let timeout_ms = 10_000;
    let mut rx = deadline_test_call(
        &executor,
        &root,
        remote_runon_stub,
        json!({"command":"uname -s", "runon":"linux", "wait":true, "timeout":timeout_ms, "foreground_orchestrate":true}),
    );
    // The OpenCode and Pi plugins stop waiting for this call 10 s after
    // its `timeout`.
    let transport_deadline = Duration::from_millis(timeout_ms + 10_000);
    let done = tokio::time::timeout(transport_deadline, rx.recv())
        .await
        .expect("a blocking runon call must answer before the transport deadline")
        .unwrap();
    let response = done.response_for_test();
    assert!(response.success, "{response:?}");
    // The call's timeout counts time spent while the system is suspended,
    // so a test stopwatch can read slightly under it. Check the reply's
    // handback reason instead of timing the call.
    let output = response.data["output"].as_str().unwrap();
    assert!(
        output
            .contains("The remote command did not finish within 10s, the longest this call waits"),
        "{output}"
    );
    assert_eq!(response.data["status"], "running", "{response:?}");
    assert_eq!(response.data["remote_phase"], "queued", "{response:?}");
    assert_eq!(response.data["queue_position"], 7, "{response:?}");
    assert_eq!(response.data["remote_job_id"], id().to_string());
    let cancels = || {
        daemon
            .log()
            .lock()
            .unwrap()
            .iter()
            .filter(|(header, body)| {
                body["method"] == "exec.cancel" || header.ty == subc_protocol::FrameType::Cancel
            })
            .count()
    };
    assert_eq!(cancels(), 0, "the queued job must not be cancelled");
    // The queued runon job still leaves the queue and completes in the
    // background after the call returned.
    let task_id = response.data["task_id"].as_str().unwrap().to_string();
    daemon.output_gate().notify_one();
    daemon.completion_gate().notify_one();
    let finished = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let snapshot = ctx
                .bash_background()
                .observed_status(&task_id, "deadline-session", 0)
                .unwrap();
            if snapshot.info.status.is_terminal() {
                return snapshot;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        finished.info.status,
        crate::protocol::BgTaskStatus::Completed
    );
    assert_eq!(cancels(), 0);
}

include!("grant_path_tests/runon.rs");
include!("grant_path_tests/startup.rs");
