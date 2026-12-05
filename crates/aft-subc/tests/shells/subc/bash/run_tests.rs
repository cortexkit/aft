use super::*;
use aft_engine::test_bridge::bash_remote::BgTaskRegistryTestExt as _;

async fn run(command: &str, timeout: u64, deadline: Option<Instant>) -> Value {
    run_with_scope(
        command,
        timeout,
        super::super::run_scope::RunScope::for_test(deadline),
        1,
        aft_subc::testing::shells_bash::bash_wait_fixture::running_bash_stub,
    )
    .await
    .data
}

async fn run_with_scope(
    command: &str,
    timeout: u64,
    scope: Arc<super::super::run_scope::RunScope>,
    expected_tasks: usize,
    dispatch: DispatchFn,
) -> Response {
    let (_dir, root) = super::super::test_support::test_root("run-bash-lifetime");
    let ctx = super::super::test_support::test_ctx();
    ctx.update_config(|config| config.foreground_wait_window_ms = 10);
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
        dispatch,
        root.clone(),
        root.as_path().into(),
        "run-session".into(),
        "run-call".into(),
        RouteChannel {
            channel: 1,
            epoch: 1,
        },
        1,
        control_flags(),
        PROTOCOL_VERSION,
        json!({"command":command,"timeout":timeout}),
        crate::subc_format::FormatContext::default(),
        BashWaitCancel {
            keepalive: None,
            speech_seed: None,
            run_scope: Some(scope),
            scope: None,
            late_results: false,
            ledger_carrier: None,
            connection: PersistentCancelSignal::new(),
            route: PersistentCancelSignal::new(),
            drain: drain::ModuleDrainWindow::default(),
        },
        BindTrust::FirstParty,
        AuthenticatedPrincipal::FirstParty,
        None,
        None,
        None,
        None,
        None,
        false,
        false,
        false,
        false,
        super::super::remote_policy::RemoteSource::None,
        Instant::now(),
    );
    let done = tokio::time::timeout(Duration::from_secs(5), completion_rx.recv())
        .await
        .unwrap()
        .unwrap();
    let response = done.response_for_test();
    let ctx = executor.actor_context(&root).unwrap();
    let tasks = ctx.bash_background().list(0);
    assert_eq!(tasks.len(), expected_tasks, "{response:?}");
    for task in &tasks {
        assert!(
            task.info.status.is_terminal(),
            "no background promotion: {task:?}"
        );
    }
    if let Some(task) = response.data.get("task_id").and_then(Value::as_str) {
        if let Some(path) = ctx.bash_background().task_json_path(task, "run-session") {
            let persisted: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
            assert_eq!(
                persisted["notify_on_completion"], false,
                "promotion enables background completion delivery: {persisted}"
            );
        }
    }
    copy_response(response)
}

#[tokio::test]
async fn run_scoped_foreground_timeout_never_promotes() {
    let response = run("sleep 30", 150, None).await;
    assert_eq!(response["status"], "timed_out", "{response:?}");
    assert_eq!(response["exit_code"], 124);
}

#[tokio::test]
async fn run_scoped_foreground_outlives_wait_window_without_promotion() {
    let started = Instant::now();
    let response = run("sleep 0.2; printf done", 5000, None).await;
    assert!(started.elapsed() >= Duration::from_millis(150));
    assert_eq!(response["status"], "completed", "{response:?}");
}

#[tokio::test]
async fn run_available_budget_reaches_spawn_and_kills_at_deadline() {
    // Keep 200 ms available when the executor constrains the command,
    // regardless of queue time. The real child must receive that timeout
    // and return exit 124 instead of being promoted or running for 5 s.
    let started = Instant::now();
    let scope = super::super::run_scope::RunScope::for_test_with_clock(
        Some(started + Duration::from_millis(200)),
        Some(started),
    );
    let response = run_with_scope("sleep 30", 5000, scope, 1, budgeted_bash_stub).await;
    assert!(response.success, "{response:?}");
    assert_eq!(response.data["status"], "timed_out", "{response:?}");
    assert_eq!(response.data["exit_code"], 124);
}

#[tokio::test]
async fn run_budget_expired_before_spawn_refuses_without_a_task() {
    let deadline = Instant::now() + Duration::from_millis(200);
    let scope =
        super::super::run_scope::RunScope::for_test_with_clock(Some(deadline), Some(deadline));
    let response = run_with_scope("sleep 30", 5000, scope, 0, budgeted_bash_stub).await;
    assert!(!response.success, "{response:?}");
    assert_eq!(response.data["code"], "run_deadline_expired");
    assert_eq!(
        response.data["message"],
        "the codemode run's time budget has expired"
    );
    assert!(response.data.get("status").is_none(), "{response:?}");
    assert!(response.data.get("exit_code").is_none(), "{response:?}");
}

fn budgeted_bash_stub(req: RawRequest, ctx: &AppContext) -> Response {
    let params = req.params.get("params").unwrap_or(&req.params);
    assert_eq!(
        params["timeout"], 200,
        "spawn must receive the available run budget"
    );
    aft_subc::testing::shells_bash::bash_wait_fixture::running_bash_stub(req, ctx)
}
