use super::*;

pub fn running_bash_stub(req: RawRequest, ctx: &AppContext) -> Response {
    let raw_params = req
        .params
        .get("params")
        .cloned()
        .unwrap_or_else(|| req.params.clone());
    let command = raw_params
        .get("command")
        .and_then(Value::as_str)
        .unwrap_or("sleep 1");
    aft_engine::test_bridge::bash_remote::bash_background::spawn(
        &req.id,
        req.session(),
        command,
        crate::bash_background::BashShell::Bash,
        std::path::PathBuf::from("/bin/bash"),
        None,
        None,
        crate::bash_background::HardKill::from_timeout_ms(
            raw_params.get("timeout").and_then(Value::as_u64),
        ),
        ctx,
        false,
        false,
        false,
        false,
        24,
        80,
        Vec::new(),
        false,
        None,
        None,
    )
}

pub async fn assert_deferred_wait_entrypoint(
    ctx: Arc<AppContext>,
    command: &str,
    release: Option<&std::path::Path>,
) {
    let executor = Arc::new(Executor::with_config(crate::executor::ExecutorConfig {
        pool_size: 2,
        read_cap: 1,
        actor_cap: 1,
        heavy_permits: 1,
        drr_quantum: 1,
    }));
    let metrics = Arc::new(DispatchPathMetrics::new());
    let (completion_tx, mut completion_rx) = mpsc::channel(4);
    let (poll_touch_tx, _poll_touch_rx) = mpsc::channel(16);
    let (_dir, root) = crate::subc::consent_fixtures::test_root("bash-wait-lock");
    executor.register_actor(root.clone(), ctx);
    let hang_timeout = Duration::from_secs(120);
    let _no_task_locks = aft_engine::test_bridge::bash_remote::bash_background::registry::forbid_task_state_locks_for_test();

    submit_deferred_bash(
        false,
        &executor,
        &completion_tx,
        &poll_touch_tx,
        &metrics,
        running_bash_stub,
        root.clone(),
        root.as_path().to_path_buf(),
        "session-lock".to_string(),
        "wait-lock".to_string(),
        RouteChannel {
            channel: 1,
            epoch: 1,
        },
        1,
        Flags::new(false, Priority::Passive, false),
        PROTOCOL_VERSION,
        json!({
            "command": command,
            "wait": true,
            // Only catch hangs: loaded Windows runners can spend the old
            // 10-second budget starting Git Bash, before `sleep 2` runs.
            // Frame-loop responsiveness is checked independently below.
            "timeout": hang_timeout.as_millis() as u64,
        }),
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

    drop(completion_tx);
    // Require a real deferred wait before releasing a gated command. Its
    // terminal reply below also requires the wait's observation/poll path.
    tokio::time::timeout(hang_timeout, async {
        while metrics
            .deferred_bash_waits_in_flight
            .load(Ordering::Relaxed)
            < 1
        {
            tokio::select! {
                _ = completion_rx.recv() => panic!(
                    "bash completed before the deferred wait entered"
                ),
                _ = tokio::time::sleep(Duration::from_millis(5)) => {}
            }
        }
    })
    .await
    .expect("bash startup hung before the deferred wait entered");
    if let Some(release) = release {
        std::fs::write(release, b"release").unwrap();
    }

    // Wait for the completion event, not a second deadline that also charges
    // Windows shell startup and persistence against the frame-loop test.
    // The command's hard kill still bounds execution; require a normal exit
    // below so a hung command cannot pass merely by timing out.
    let completion = completion_rx.recv().await.expect("deferred completion");
    let response = completion.response_for_test();
    assert!(response.success, "{response:?}");
    assert_eq!(response.data["status"], "completed", "{response:?}");
    assert_eq!(response.data["exit_code"], 0, "{response:?}");
}
