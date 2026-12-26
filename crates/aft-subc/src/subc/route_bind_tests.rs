//! Bind acknowledgement, deadline, and post-bind configure tests.

use super::test_support::*;
use super::*;
use aft_engine::test_bridge::display_data::AppContextTestExt as _;
use aft_engine::test_bridge::display_data::RetrySlotTestExt as _;
use aft_engine::test_bridge::search_misc::LspClientTestExt as _;

#[test]
fn subc_bridge_routebind_ack_is_prioritized_over_reliable_flood_probe() {
    for batches_after_arrival in [0, 1] {
        let (events_tx, mut events_rx) = mpsc::unbounded_channel();
        let probe = SubcTestLifecycleProbe::new(events_tx);
        let _release = probe.hold_reliable_push_turn_for_test(19);
        probe.reliable_push_batch_drained(RELIABLE_PUSH_DRAIN_BUDGET);
        probe.route_bind_completion_queued(19);
        probe.reliable_push_batch_drained(0);
        for _ in 0..batches_after_arrival {
            probe.reliable_push_batch_drained(RELIABLE_PUSH_DRAIN_BUDGET);
        }
        probe.route_bind_ack_queued(19);
        assert_eq!(
            events_rx.try_recv().unwrap(),
            SubcLifecycleEvent::RouteBindCompletionQueued { corr: 19 }
        );
        assert_eq!(
            events_rx.try_recv().unwrap(),
            SubcLifecycleEvent::RouteBindAckQueued {
                corr: 19,
                reliable_push_batches: batches_after_arrival,
            }
        );
    }
}

#[test]
fn channel_zero_health_response_does_not_wait_for_bash_background_db() {
    let (dir, root) = test_root("health-does-not-lock-bash-db");
    let executor = Arc::new(Executor::new());
    let ctx = test_ctx();
    ctx.set_harness(crate::harness::Harness::Opencode);
    let db = Arc::new(crate::db::DbMutex::new(
        crate::db::open(&dir.path().join("health.db")).expect("open health test DB"),
    ));
    ctx.bash_background().set_db_pool(Arc::clone(&db));
    executor.register_actor(root, ctx);

    let guard = db.lock().expect("hold bash-background DB mutex");
    let app = crate::test_app();
    let metrics = Arc::new(DispatchPathMetrics::new());
    let health_rollup_cache = Arc::new(HealthRollupCache::new());
    let frame = Frame::build_with_version(
        PROTOCOL_VERSION,
        FrameType::Request,
        control_flags(),
        0,
        0,
        77,
        Vec::new(),
    )
    .expect("health request frame");
    let (writer_tx, _writer_rx) = mpsc::channel::<WriterFrame>(1);
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let join = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("health test runtime");
        let result = runtime.block_on(send_cached_health_response(
            &writer_tx,
            &frame,
            &app,
            &executor,
            &HashMap::new(),
            &metrics,
            &health_rollup_cache,
            json!({}),
            None,
        ));
        done_tx.send(result).expect("report health result");
    });

    let result = done_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("channel-0 health blocked on bash-background DB mutex");
    result.expect("send cached health response");
    drop(guard);
    join.join().expect("health thread");
}

#[tokio::test]
async fn route_bind_ack_precedes_route_egress_in_writer_queue() {
    let (_dir, root) = test_root("route-bind-b2-ordering");
    let route = route_key(7, 3);
    let identity = RouteIdentity::new(Arc::new(RouteIdentityData {
        output_scope: Default::default(),
        root: root.clone(),
        project_root: root.as_path().to_path_buf(),
        harness: "opencode".to_string(),
        session: "b2-session".to_string(),
        role: tool_provider::RouteRole::Legacy,
        trust: BindTrust::FirstParty,
        spawn_principal: AuthenticatedPrincipal::FirstParty,
        consumer_elicitation_capable: false,
        held_reply: false,
        held_update: false,
        call_keepalive: false,
        call_yield: false,
        held_release: false,
        tool_result_body: false,
        disabled_tools: Arc::default(),
        run_scope: OnceLock::new(),
        call_mode: subc_protocol::call_mode::CallMode::Classic,
        scope: None,
        made_tool_call: AtomicBool::new(false),
        run_owner: None,
    }));
    let replay_key = push::ReplayKey::from_identity(&identity);
    let completion = RouteBindCompletion {
        route,
        identity,
        bind_root_id: root.clone(),
        inserted_new_actor: false,
        expected_snapshot_id: None,
        gh_shim_enabled: false,
        applied_snapshot_id: None,
        configure_response: Response::success("subc-bind-7", json!({})),
        diagnostics_on_edit: false,
        ver: PROTOCOL_VERSION,
        corr: 91,
        flags: control_flags(),
    };
    let mut pending_binds = HashMap::from([(
        route,
        PendingBind {
            ack_publication: None,
            bind_root_id: root,
            inserted_new_actor: false,
            cancelled: false,
            configure_request_id: "subc-bind-7".to_string(),
            started_at: Instant::now(),
            warned_half_deadline: false,
            deadline_reported: false,
            corr: 91,
            ver: PROTOCOL_VERSION,
            flags: control_flags(),
            cancellation: crate::executor::JobCancellation::new(),
            session: None,
        },
    )]);
    let mut installed_route_epochs = HashMap::from([(route.channel, route.epoch)]);
    let mut push_buffer = PushBuffer::default();
    push_buffer
        .queue(&replay_key)
        .push_back(completion_frame("b2-replay"));
    let (writer_tx, mut writer_rx) = mpsc::channel(8);
    let metrics = Arc::new(DispatchPathMetrics::new());
    let executor = Arc::new(Executor::new());
    let mut published_routes = HashMap::new();
    let (ack_tx, mut ack_rx) = mpsc::channel(8);
    let a0 = A0Egress::new(writer_tx.clone(), ack_tx);
    a0.reserve(route, PROTOCOL_VERSION, 91, control_flags(), &metrics)
        .unwrap()
        .commit();

    handle_route_bind_completion(
        &writer_tx,
        completion,
        false,
        &a0,
        &mut published_routes,
        &mut RootChannels::default(),
        &mut SessionIdentities::default(),
        &mut push_buffer,
        &mut HashMap::new(),
        &mut pending_binds,
        &mut installed_route_epochs,
        &executor,
        &Arc::new(Notify::new()),
        &metrics,
        None,
        &Arc::default(),
    )
    .await
    .unwrap();

    assert!(
        !published_routes.contains_key(&route),
        "route published before actual ACK write"
    );

    let mut ack = writer_rx.recv().await.expect("RouteBindAck");
    assert!(
        writer_rx.try_recv().is_err(),
        "route egress must remain buffered"
    );
    assert!(ack.begin_ack_write());
    ack.finish_ack_write(true);
    let ControlCompletion::AckWritten(completion) = ack_rx.recv().await.unwrap() else {
        panic!("ACK write completion expected");
    };
    handle_route_bind_completion(
        &writer_tx,
        completion,
        true,
        &a0,
        &mut published_routes,
        &mut RootChannels::default(),
        &mut SessionIdentities::default(),
        &mut push_buffer,
        &mut HashMap::new(),
        &mut pending_binds,
        &mut installed_route_epochs,
        &executor,
        &Arc::new(Notify::new()),
        &metrics,
        None,
        &Arc::default(),
    )
    .await
    .unwrap();
    assert!(published_routes.contains_key(&route));
    assert_eq!(ack.header.ty, FrameType::Response);
    assert_eq!((ack.header.channel, ack.header.epoch), (0, 0));
    let route_frame = writer_rx.try_recv().expect("post-ack route frame");
    assert_eq!(route_frame.header.ty, FrameType::Push);
    assert_eq!(
        (route_frame.header.channel, route_frame.header.epoch),
        (route.channel, route.epoch)
    );
}

/// The bind ack path feeds the health report's bind-latency window.
#[tokio::test]
async fn answered_route_bind_is_counted_in_the_bind_ack_window() {
    let (_dir, root) = test_root("route-bind-ack-latency");
    let route = route_key(8, 1);
    let identity = RouteIdentity::new(Arc::new(RouteIdentityData {
        output_scope: Default::default(),
        root: root.clone(),
        project_root: root.as_path().to_path_buf(),
        harness: "opencode".to_string(),
        session: "ack-latency-session".to_string(),
        role: tool_provider::RouteRole::Legacy,
        trust: BindTrust::FirstParty,
        spawn_principal: AuthenticatedPrincipal::FirstParty,
        consumer_elicitation_capable: false,
        held_reply: false,
        held_update: false,
        call_keepalive: false,
        call_yield: false,
        held_release: false,
        tool_result_body: false,
        disabled_tools: Arc::default(),
        run_scope: OnceLock::new(),
        call_mode: subc_protocol::call_mode::CallMode::Classic,
        scope: None,
        made_tool_call: AtomicBool::new(false),
        run_owner: None,
    }));
    let completion = RouteBindCompletion {
        route,
        identity,
        bind_root_id: root.clone(),
        inserted_new_actor: false,
        expected_snapshot_id: None,
        gh_shim_enabled: false,
        applied_snapshot_id: None,
        configure_response: Response::success("subc-bind-8", json!({})),
        diagnostics_on_edit: false,
        ver: PROTOCOL_VERSION,
        corr: 92,
        flags: control_flags(),
    };
    let arrived = Instant::now()
        .checked_sub(Duration::from_secs(7))
        .expect("monotonic clock is older than seven seconds");
    let mut pending_binds = HashMap::from([(
        route,
        PendingBind {
            ack_publication: None,
            bind_root_id: root,
            inserted_new_actor: false,
            cancelled: false,
            configure_request_id: "subc-bind-8".to_string(),
            started_at: arrived,
            warned_half_deadline: false,
            deadline_reported: false,
            corr: 92,
            ver: PROTOCOL_VERSION,
            flags: control_flags(),
            cancellation: crate::executor::JobCancellation::new(),
            session: None,
        },
    )]);
    let mut installed_route_epochs = HashMap::from([(route.channel, route.epoch)]);
    let (writer_tx, _writer_rx) = mpsc::channel(8);
    let metrics = Arc::new(DispatchPathMetrics::new());
    let executor = Arc::new(Executor::new());

    handle_route_bind_completion(
        &writer_tx,
        completion,
        true,
        &A0Egress::new(writer_tx.clone(), mpsc::channel(8).0),
        &mut HashMap::new(),
        &mut RootChannels::default(),
        &mut SessionIdentities::default(),
        &mut PushBuffer::default(),
        &mut HashMap::new(),
        &mut pending_binds,
        &mut installed_route_epochs,
        &executor,
        &Arc::new(Notify::new()),
        &metrics,
        None,
        &Arc::default(),
    )
    .await
    .unwrap();

    let acks = &metrics.snapshot(&HashMap::new())["bind_acks"];
    assert_eq!(acks["count"], 1);
    assert_eq!(acks["slow_count"], 1, "{acks}");
    assert!(acks["worst_ms"].as_u64().is_some_and(|ms| ms >= 7_000));
}

/// A bind whose configure is held open is refused by AFT, with a message
/// naming why, while the daemon's 12 s bind relay is still waiting. An
/// 11 s old bind must already be refused: that leaves the refusal about
/// a second to reach the daemon. A 10 s old bind is left alone.
#[tokio::test]
async fn a_held_bind_is_refused_before_the_daemon_bind_relay_times_out() {
    let (_dir, root) = test_root("route-bind-held-configure");
    let pending_bind = |age: Duration, corr: u64| PendingBind {
        ack_publication: None,
        bind_root_id: root.clone(),
        inserted_new_actor: false,
        cancelled: false,
        configure_request_id: format!("subc-bind-held-{corr}"),
        started_at: Instant::now()
            .checked_sub(age)
            .expect("monotonic clock is older than the bind age"),
        warned_half_deadline: false,
        deadline_reported: false,
        corr,
        ver: PROTOCOL_VERSION,
        flags: control_flags(),
        cancellation: crate::executor::JobCancellation::new(),
        session: None,
    };
    let young = route_key(9, 1);
    let held = route_key(10, 1);
    let mut pending_binds = HashMap::from([
        (young, pending_bind(Duration::from_secs(10), 93)),
        (held, pending_bind(Duration::from_secs(11), 94)),
    ]);
    let mut installed_route_epochs =
        HashMap::from([(young.channel, young.epoch), (held.channel, held.epoch)]);
    let (writer_tx, mut writer_rx) = mpsc::channel(8);
    let metrics = Arc::new(DispatchPathMetrics::new());
    let executor = Arc::new(Executor::new());

    expire_overdue_route_binds(
        &writer_tx,
        &A0Egress::new(writer_tx.clone(), mpsc::channel(8).0),
        &executor,
        &mut pending_binds,
        &mut installed_route_epochs,
        &metrics,
    )
    .await
    .unwrap();

    let refusal = writer_rx.try_recv().expect("named bind refusal");
    assert_eq!(refusal.header.ty, FrameType::Error);
    assert_eq!(refusal.header.corr, 94);
    let body: Value = serde_json::from_slice(&refusal.body).unwrap();
    assert_eq!(body["code"], "bind_busy", "{body}");
    assert_eq!(body["detail"], json!({ "reason": "configure" }));
    assert!(subc_protocol::error_codes::is_retryable_route_open(
        body["code"].as_str().unwrap()
    ));
    let message = body["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("route bind deadline exceeded")
            && message.contains("configure did not finish"),
        "{body}"
    );
    assert!(
        writer_rx.try_recv().is_err(),
        "the 10 s bind is not refused"
    );
    assert!(pending_binds[&held].deadline_reported);
    assert!(!pending_binds[&young].deadline_reported);
}

/// The frame loop serves every session. After it has served session A,
/// the slow-bind warning for a bind that session B requested must carry
/// B's tag, and one for a bind with no session must carry no tag; neither
/// may carry A's.
#[test]
fn slow_pending_bind_warning_carries_the_bind_session_not_the_last_served() {
    let (_dir, root) = test_root("route-bind-slow-warn-session");
    let pending_bind = |corr: u64, session: Option<&str>| PendingBind {
        ack_publication: None,
        bind_root_id: root.clone(),
        inserted_new_actor: false,
        cancelled: false,
        configure_request_id: format!("subc-bind-{corr}"),
        started_at: Instant::now()
            .checked_sub(DISPATCH_PATH_BIND_WARN_AFTER + Duration::from_secs(1))
            .expect("monotonic clock is older than the bind age"),
        warned_half_deadline: false,
        deadline_reported: false,
        corr,
        ver: PROTOCOL_VERSION,
        flags: control_flags(),
        cancellation: crate::executor::JobCancellation::new(),
        session: session.map(str::to_string),
    };
    let owned = route_key(352, 1);
    let unowned = route_key(353, 1);
    let mut pending_binds = HashMap::from([
        (owned, pending_bind(352, Some("ses_B"))),
        (unowned, pending_bind(353, None)),
    ]);
    let executor = Executor::new();

    let ((), lines) = crate::logging::capture_log_lines(|| {
        log_ctx::with_session(Some("ses_A".to_string()), || {
            crate::slog_info!("serving session A");
        });
        warn_slow_pending_binds(&mut pending_binds, &executor);
    });

    assert_eq!(
        lines.first().map(String::as_str),
        Some("INFO [ses_A] serving session A")
    );
    let owned_line = lines
        .iter()
        .find(|line| line.contains("route 352@1"))
        .unwrap_or_else(|| panic!("no warning for route 352: {lines:?}"));
    let unowned_line = lines
        .iter()
        .find(|line| line.contains("route 353@1"))
        .unwrap_or_else(|| panic!("no warning for route 353: {lines:?}"));
    assert!(
        owned_line.starts_with("WARN [ses_B] subc attach: "),
        "{owned_line}"
    );
    assert!(
        unowned_line.starts_with("WARN subc attach: "),
        "{unowned_line}"
    );
    assert!(
        !lines[1..].iter().any(|line| line.contains("ses_A")),
        "{lines:?}"
    );
}

/// A bind whose deadline passes while it waits behind a reader on its root
/// is refused with a retryable busy code, and the message names the
/// reader's job, its tool and how long it has run, so whoever retries the
/// bind can see what holds the root.
#[tokio::test]
async fn bind_overdue_behind_a_reader_is_refused_naming_the_reader_job_and_tool() {
    let (_dir, root) = test_root("route-bind-blocked-by-reader");
    let executor = Arc::new(Executor::new());
    assert!(executor.register_actor(root.clone(), test_ctx()));
    let (reader_started_tx, reader_started_rx) = crossbeam_channel::bounded::<()>(1);
    let (release_reader_tx, release_reader_rx) = crossbeam_channel::bounded::<()>(1);
    let (reader, _reader_token) = executor.submit_tool_call_cancellable_async(
        root.clone(),
        Lane::PureRead,
        "subc-1-789".to_string(),
        "grep",
        Box::new(move |_| {
            reader_started_tx.send(()).expect("signal reader start");
            let _ = release_reader_rx.recv_timeout(Duration::from_secs(30));
            Response::success("subc-1-789", json!({}))
        }),
    );
    reader_started_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("the reader starts");
    // A plain (not repeatable) bind is never started beside readers, so it
    // stays queued behind the reader, as a bind that must change the root
    // does.
    let (bind, bind_token) = executor.submit_cancellable_async(
        root.clone(),
        Lane::Mutating,
        "subc-bind-11".to_string(),
        Box::new(|_| Response::success("subc-bind-11", json!({}))),
    );
    let deadline = Instant::now() + Duration::from_secs(15);
    while !executor
        .try_bind_blocker_snapshot(&root, "subc-bind-11")
        .is_some_and(|snapshot| snapshot.configure_state == "queued")
    {
        assert!(Instant::now() < deadline, "the bind never queued");
        std::thread::sleep(Duration::from_millis(2));
    }

    let route = route_key(11, 1);
    let mut pending_binds = HashMap::from([(
        route,
        PendingBind {
            ack_publication: None,
            bind_root_id: root.clone(),
            inserted_new_actor: false,
            cancelled: false,
            configure_request_id: "subc-bind-11".to_string(),
            started_at: Instant::now()
                .checked_sub(Duration::from_secs(11))
                .expect("monotonic clock is older than the bind age"),
            warned_half_deadline: false,
            deadline_reported: false,
            corr: 95,
            ver: PROTOCOL_VERSION,
            flags: control_flags(),
            cancellation: bind_token,
            session: None,
        },
    )]);
    let mut installed_route_epochs = HashMap::from([(route.channel, route.epoch)]);
    let (writer_tx, mut writer_rx) = mpsc::channel(8);
    let metrics = Arc::new(DispatchPathMetrics::new());

    expire_overdue_route_binds(
        &writer_tx,
        &A0Egress::new(writer_tx.clone(), mpsc::channel(8).0),
        &executor,
        &mut pending_binds,
        &mut installed_route_epochs,
        &metrics,
    )
    .await
    .unwrap();
    let _ = release_reader_tx.send(());
    let bind_response = bind.await.expect("bind completion");
    assert!(reader.await.expect("reader completion").success);

    let refusal = writer_rx.try_recv().expect("named bind refusal");
    assert_eq!(refusal.header.ty, FrameType::Error);
    assert_eq!(refusal.header.corr, 95);
    let body: Value = serde_json::from_slice(&refusal.body).unwrap();
    assert_eq!(body["code"], "bind_busy", "{body}");
    assert_eq!(body["detail"], json!({ "reason": "reader" }));
    assert!(subc_protocol::error_codes::is_retryable_route_open(
        body["code"].as_str().unwrap()
    ));
    let message = body["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("route bind deadline exceeded")
            && message.contains("job=subc-1-789")
            && message.contains("tool=grep")
            && message.contains("age_ms="),
        "{body}"
    );
    // Refusing the bind also cancelled its queued configure job.
    assert_eq!(bind_response.data["code"], "request_cancelled");
}

fn frozen_lsp_edit_write_is_visible(
    file_len: std::io::Result<u64>,
    edit_in_flight: bool,
) -> std::io::Result<bool> {
    match file_len {
        Ok(len) => Ok(len >= 1024 * 1024),
        // On Windows, replacing a file can briefly make its path return
        // NotFound. Retry only while the edit is in flight; absence is not
        // evidence that the replacement bytes have been written.
        Err(error) if edit_in_flight && error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

#[test]
fn frozen_lsp_write_poll_retries_not_found_only_in_flight() {
    let missing = || std::io::Error::from(std::io::ErrorKind::NotFound);
    assert!(!frozen_lsp_edit_write_is_visible(Err(missing()), true).unwrap());
    assert_eq!(
        frozen_lsp_edit_write_is_visible(Err(missing()), false)
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::NotFound
    );
}

#[test]
fn frozen_lsp_write_poll_requires_large_file() {
    for in_flight in [false, true] {
        assert!(!frozen_lsp_edit_write_is_visible(Ok(0), in_flight).unwrap());
        assert!(!frozen_lsp_edit_write_is_visible(Ok(1024 * 1024 - 1), in_flight).unwrap());
        assert!(frozen_lsp_edit_write_is_visible(Ok(1024 * 1024), in_flight).unwrap());
    }
}

#[test]
fn frozen_lsp_write_poll_rejects_other_errors() {
    for in_flight in [false, true] {
        assert_eq!(
            frozen_lsp_edit_write_is_visible(
                Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied)),
                in_flight,
            )
            .unwrap_err()
            .kind(),
            std::io::ErrorKind::PermissionDenied
        );
    }
}

#[tokio::test]
async fn frozen_lsp_edit_releases_writer_before_route_bind_deadline() {
    use crate::lsp::client::LspEvent;
    use crate::lsp::registry::ServerKind;

    let (_dir, root) = test_root("frozen-lsp-edit-bind");
    let file = root.as_path().join("main.ts");
    let release = root.as_path().join("resume-lsp");
    std::fs::write(root.as_path().join("package.json"), "{}").unwrap();
    std::fs::write(&file, "// original\n").unwrap();
    let ctx = Arc::new(crate::test_context(
        Box::new(crate::parser::TreeSitterProvider::new()),
        crate::config::Config {
            project_root: Some(root.as_path().to_path_buf()),
            storage_dir: Some(root.as_path().join("storage")),
            ..Default::default()
        },
    ));
    let _reap = ReapContextChildren(Arc::clone(&ctx));
    ctx.lsp()
        .override_binary(ServerKind::TypeScript(None), fake_lsp::fake_server_binary());
    ctx.lsp()
        .set_extra_env("AFT_FAKE_LSP_FREEZE_AFTER_OPEN", release.to_str().unwrap());
    ctx.lsp()
        .notify_file_changed(&file, "// original\n", &ctx.config())
        .unwrap();
    let startup_deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if ctx.lsp().drain_events().into_iter().any(|event| {
            matches!(event,
            LspEvent::Notification { method, .. } if method == "custom/frozen")
        }) {
            break;
        }
        assert!(
            Instant::now() < startup_deadline,
            "fake server did not freeze"
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    let executor = Arc::new(Executor::new());
    assert!(executor.register_actor(root.clone(), Arc::clone(&ctx)));
    // More than any platform's anonymous pipe capacity: didChange must
    // actually write into a full stdin pipe, not merely wait for diagnostics.
    let replacement = format!("// edited {}\n", "x".repeat(2 * 1024 * 1024));
    let request: RawRequest = serde_json::from_value(json!({
        "id": "frozen-edit", "command": "edit_match", "file": file,
        "match": "// original\n", "replacement": replacement,
        "diagnostics": true, "wait_ms": 500,
    }))
    .unwrap();
    let started = Instant::now();
    let (mut edit, _) = executor.submit_tool_call_cancellable_async(
        root.clone(),
        Lane::Mutating,
        "frozen-edit".into(),
        "edit",
        Box::new(move |ctx| crate::commands::edit_match::handle_edit_match(&request, ctx)),
    );
    let write_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let edit_in_flight = edit.is_empty();
        if frozen_lsp_edit_write_is_visible(
            std::fs::metadata(&file).map(|metadata| metadata.len()),
            edit_in_flight,
        )
        .unwrap()
        {
            break;
        }
        assert!(Instant::now() < write_deadline, "edit never wrote the file");
        std::thread::sleep(Duration::from_millis(5));
    }
    let configure: RawRequest = serde_json::from_value(json!({
        "id": "subc-bind-frozen", "command": "configure",
        "project_root": root.as_path(), "storage_dir": root.as_path().join("storage"),
        "harness": "opencode", "session_id": "frozen-bind",
        "config": [{"tier": "user", "source": "/user/aft.jsonc", "doc": json!({
            "indexes": { "trigram": false, "semantic": false, "callgraph": false },
        }).to_string()}],
    }))
    .unwrap();
    let (mut bind, cancellation) = executor.submit_cancellable_async(
        root.clone(),
        Lane::Mutating,
        "subc-bind-frozen".into(),
        Box::new(move |ctx| crate::commands::configure::handle_configure(&configure, ctx)),
    );
    let route = route_key(71, 1);
    let mut pending_binds = HashMap::from([(
        route,
        PendingBind {
            ack_publication: None,
            bind_root_id: root.clone(),
            inserted_new_actor: false,
            cancelled: false,
            configure_request_id: "subc-bind-frozen".into(),
            started_at: Instant::now(),
            warned_half_deadline: false,
            deadline_reported: false,
            corr: 71,
            ver: PROTOCOL_VERSION,
            flags: control_flags(),
            cancellation,
            session: None,
        },
    )]);
    let mut installed = HashMap::from([(route.channel, route.epoch)]);
    let (writer_tx, mut writer_rx) = mpsc::channel(8);
    let metrics = Arc::new(DispatchPathMetrics::new());
    let mut edit_response = None;
    let mut bind_response = None;
    let mut edit_elapsed = None;
    let mut printed_blocker = false;
    while started.elapsed() < Duration::from_secs(12) {
        if edit_response.is_none() {
            if let Ok(response) = edit.try_recv() {
                edit_elapsed = Some(started.elapsed());
                edit_response = Some(response);
            }
        }
        if let Ok(response) = bind.try_recv() {
            bind_response = Some(response);
            break;
        }
        if !printed_blocker && started.elapsed() >= ROUTE_BIND_DEADLINE {
            let snapshot = executor.bind_blocker_snapshot(&root, "subc-bind-frozen");
            eprintln!(
                "{}",
                health::pending_bind_breadcrumb(
                    route,
                    &root,
                    started.elapsed(),
                    "subc-bind-frozen",
                    &snapshot
                )
            );
            printed_blocker = true;
        }
        expire_overdue_route_binds(
            &writer_tx,
            &A0Egress::new(writer_tx.clone(), mpsc::channel(8).0),
            &executor,
            &mut pending_binds,
            &mut installed,
            &metrics,
        )
        .await
        .unwrap();
        if pending_binds[&route].deadline_reported {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let refusal = writer_rx
        .try_recv()
        .ok()
        .map(|frame| serde_json::from_slice::<Value>(&frame.body).unwrap());
    eprintln!("frozen LSP reproduction: elapsed_ms={} edit_finished={} bind_finished={} refusal={refusal:?}", started.elapsed().as_millis(), edit_response.is_some(), bind_response.is_some());
    // Always resume before asserting, including on the broken implementation.
    std::fs::write(&release, "resume").unwrap();
    let response = match edit_response {
        Some(response) => response,
        None => tokio::time::timeout(Duration::from_secs(15), edit)
            .await
            .unwrap()
            .unwrap(),
    };
    if bind_response.is_none() {
        let _ = tokio::time::timeout(Duration::from_secs(15), bind)
            .await
            .unwrap();
    }
    // Unbounded, the edit ends only with the server, which resumes after the
    // loop above. A busy computer needs more than the edit's own bound.
    assert!(
        edit_elapsed.is_some_and(|elapsed| elapsed < Duration::from_secs(6)),
        "edit with frozen stdin exceeded its bound: elapsed={edit_elapsed:?}; refusal={refusal:?}"
    );
    assert!(response.success, "{response:?}");
    assert_eq!(response.data["lsp_complete"], false, "{response:?}");
    assert_eq!(
        response.data["lsp_pending_servers"],
        json!(["typescript"]),
        "{response:?}"
    );
    // The caller's diagnostics budget may expire before the helper reports
    // the frozen pipe's timeout. Both outcomes must remain explicitly unknown.
    assert!(
        matches!(
            response.data["lsp_status"].as_str(),
            Some(
                "diagnostics unknown (server not responding)"
                    | "diagnostics unknown (no authoritative response within the diagnostics budget)"
            )
        ),
        "{response:?}"
    );
    assert!(
        bind_response.is_some_and(|response| response.success),
        "bind missed its deadline: {refusal:?}"
    );
}

#[test]
fn frozen_lsp_stdin_write_is_bounded_and_recovers_without_restart() {
    use crate::lsp::client::{LspClient, LspEvent};
    use crate::lsp::registry::ServerKind;
    use lsp_types::notification::{DidChangeTextDocument, DidOpenTextDocument};

    let dir = tempfile::tempdir().unwrap();
    let release = dir.path().join("resume");
    let (tx, rx) = crossbeam_channel::unbounded();
    let mut client = LspClient::spawn(
        ServerKind::TypeScript(None),
        dir.path().to_path_buf(),
        &fake_lsp::fake_server_binary(),
        &[],
        &HashMap::from([(
            "AFT_FAKE_LSP_FREEZE_AFTER_OPEN".into(),
            release.to_str().unwrap().into(),
        )]),
        tx,
        crate::lsp::child_registry::LspChildRegistry::new(),
    )
    .unwrap();
    client.initialize(dir.path(), None).unwrap();
    let uri = crate::lsp::position::path_to_uri(&dir.path().join("main.ts"))
        .unwrap()
        .as_str()
        .parse::<lsp_types::Uri>()
        .unwrap();
    client
        .send_notification::<DidOpenTextDocument>(lsp_types::DidOpenTextDocumentParams {
            text_document: lsp_types::TextDocumentItem::new(
                uri.clone(),
                "typescript".into(),
                0,
                "// original\n".into(),
            ),
        })
        .unwrap();
    loop {
        let event = rx.recv_timeout(Duration::from_secs(15)).unwrap();
        if matches!(event, LspEvent::Notification { method, .. } if method == "custom/frozen") {
            break;
        }
    }
    let pid = client.child_pid();
    let change = |version, text: String| lsp_types::DidChangeTextDocumentParams {
        text_document: lsp_types::VersionedTextDocumentIdentifier::new(uri.clone(), version),
        content_changes: vec![lsp_types::TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text,
        }],
    };
    // The watchdog releases the pipe even if the bound is removed. A red
    // test should fail an assertion, not strand the test runner in write(2).
    let watchdog_release = release.clone();
    let watchdog = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(3));
        std::fs::write(watchdog_release, "resume").unwrap();
    });
    let started = Instant::now();
    let blocked =
        client.send_notification::<DidChangeTextDocument>(change(1, "x".repeat(2 * 1024 * 1024)));
    let elapsed = started.elapsed();
    let skipped = client.send_notification::<DidChangeTextDocument>(change(2, "// later\n".into()));
    let skipped_elapsed = started.elapsed().saturating_sub(elapsed);
    let still_alive = !client.child_exited();
    std::fs::write(&release, "resume").unwrap();
    let mut resumed = false;
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        if let Ok(LspEvent::Notification { method, .. }) =
            rx.recv_timeout(Duration::from_millis(100))
        {
            if method == "textDocument/publishDiagnostics" {
                resumed = true;
                break;
            }
        }
    }
    let recovered =
        client.send_notification::<DidChangeTextDocument>(change(3, "// recovered\n".into()));
    watchdog.join().unwrap();
    assert!(
        blocked.is_err() && elapsed < Duration::from_secs(1),
        "stdin write bound failed: result={blocked:?} elapsed={elapsed:?}"
    );
    assert!(
        skipped.is_err() && skipped_elapsed < Duration::from_millis(100),
        "unresponsive server was consulted again: {skipped:?} {skipped_elapsed:?}"
    );
    assert!(still_alive, "timeout killed the suspended server");
    assert!(
        resumed && recovered.is_ok(),
        "same server did not recover: {recovered:?}"
    );
    assert_eq!(client.child_pid(), pid, "recovery restarted the server");
}

#[tokio::test]
async fn bind_overdue_behind_a_mutating_job_names_job_tool_and_age() {
    let (_dir, root) = test_root("bind-blocked-by-mutation");
    let executor = Arc::new(Executor::new());
    assert!(executor.register_actor(root.clone(), test_ctx()));
    let (started_tx, started_rx) = crossbeam_channel::bounded(1);
    let (release_tx, release_rx) = crossbeam_channel::bounded(1);
    let (writer, _) = executor.submit_tool_call_cancellable_async(
        root.clone(),
        Lane::Mutating,
        "subc-5001-1416".into(),
        "edit",
        Box::new(move |_| {
            started_tx.send(()).unwrap();
            let _ = release_rx.recv_timeout(Duration::from_secs(15));
            Response::success("subc-5001-1416", json!({}))
        }),
    );
    started_rx.recv_timeout(Duration::from_secs(30)).unwrap();
    let (bind, cancellation) = executor.submit_cancellable_async(
        root.clone(),
        Lane::Mutating,
        "subc-bind-writer".into(),
        Box::new(|_| Response::success("subc-bind-writer", json!({}))),
    );
    let deadline = Instant::now() + Duration::from_secs(15);
    while !executor
        .try_bind_blocker_snapshot(&root, "subc-bind-writer")
        .is_some_and(|snapshot| snapshot.configure_state == "queued")
    {
        assert!(Instant::now() < deadline, "bind never queued");
        std::thread::sleep(Duration::from_millis(2));
    }
    let route = route_key(72, 1);
    let mut pending_binds = HashMap::from([(
        route,
        PendingBind {
            ack_publication: None,
            bind_root_id: root.clone(),
            inserted_new_actor: false,
            cancelled: false,
            configure_request_id: "subc-bind-writer".into(),
            started_at: Instant::now().checked_sub(Duration::from_secs(11)).unwrap(),
            warned_half_deadline: false,
            deadline_reported: false,
            corr: 72,
            ver: PROTOCOL_VERSION,
            flags: control_flags(),
            cancellation,
            session: None,
        },
    )]);
    let mut installed = HashMap::from([(route.channel, route.epoch)]);
    let (writer_tx, mut writer_rx) = mpsc::channel(8);
    let metrics = Arc::new(DispatchPathMetrics::new());
    expire_overdue_route_binds(
        &writer_tx,
        &A0Egress::new(writer_tx.clone(), mpsc::channel(8).0),
        &executor,
        &mut pending_binds,
        &mut installed,
        &metrics,
    )
    .await
    .unwrap();
    release_tx.send(()).unwrap();
    assert!(writer.await.unwrap().success);
    assert_eq!(bind.await.unwrap().data["code"], "request_cancelled");
    let frame = writer_rx.try_recv().expect("refusal before daemon relay");
    let body: Value = serde_json::from_slice(&frame.body).unwrap();
    assert_eq!(body["code"], "bind_busy", "{body}");
    assert_eq!(body["detail"], json!({ "reason": "writer" }));
    assert!(subc_protocol::error_codes::is_retryable_route_open(
        body["code"].as_str().unwrap()
    ));
    let message = body["message"].as_str().unwrap();
    assert!(
        message.contains("job=subc-5001-1416 tool=edit age_ms="),
        "{body}"
    );
}

#[test]
fn post_edit_diagnostics_budget_includes_manager_contention() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("main.ts");
    std::fs::write(dir.path().join("package.json"), "{}").unwrap();
    std::fs::write(&file, "// original\n").unwrap();
    let ctx = test_ctx();
    ctx.lsp().override_binary(
        crate::lsp::registry::ServerKind::TypeScript(None),
        fake_lsp::fake_server_binary(),
    );
    let guard = ctx.lsp();
    let held_ctx = Arc::clone(&ctx);
    let (tx, rx) = crossbeam_channel::bounded(1);
    let worker = std::thread::spawn(move || {
        let result = held_ctx.lsp_notify_and_collect_diagnostics(
            &file,
            "// changed\n",
            Duration::from_millis(100),
        );
        tx.send(result).unwrap();
    });
    let bounded = rx.recv_timeout(Duration::from_secs(1));
    drop(guard);
    worker.join().unwrap();
    let outcome = bounded.expect("LSP manager contention escaped the diagnostics budget");
    assert!(
        !outcome.complete()
            && (outcome.server_selection_pending || !outcome.pending_servers.is_empty()),
        "{outcome:?}"
    );
}

#[test]
fn frozen_lsp_diagnostics_timeout_keeps_syncing_text_to_silent_server() {
    use crate::lsp::client::LspEvent;
    use crate::lsp::registry::ServerKind;

    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("main.ts");
    let release = dir.path().join("resume");
    let changes_log = dir.path().join("did-change.jsonl");
    std::fs::write(dir.path().join("package.json"), "{}").unwrap();
    std::fs::write(&file, "// original\n").unwrap();
    let ctx = test_ctx();
    ctx.lsp()
        .override_binary(ServerKind::TypeScript(None), fake_lsp::fake_server_binary());
    ctx.lsp()
        .set_extra_env("AFT_FAKE_LSP_FREEZE_AFTER_OPEN", release.to_str().unwrap());
    ctx.lsp()
        .set_extra_env("AFT_FAKE_LSP_DID_CHANGE_LOG", changes_log.to_str().unwrap());
    ctx.lsp()
        .notify_file_changed(&file, "// original\n", &ctx.config())
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if ctx.lsp().drain_events().into_iter().any(|event| {
            matches!(event,
            LspEvent::Notification { method, .. } if method == "custom/frozen")
        }) {
            break;
        }
        assert!(Instant::now() < deadline, "server did not freeze");
        std::thread::sleep(Duration::from_millis(10));
    }
    // The call can time out before the diagnostics worker has finished.
    let wait_for_collector = || {
        let deadline = Instant::now() + Duration::from_secs(30);
        while ctx.lsp_post_edit_worker_running_for_test() {
            assert!(
                Instant::now() < deadline,
                "diagnostics worker did not finish"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    std::fs::write(&file, "// small edit\n").unwrap();
    let outcome = ctx.lsp_notify_and_collect_diagnostics(
        &file,
        "// small edit\n",
        Duration::from_millis(100),
    );
    wait_for_collector();
    let key = ctx.lsp().active_server_keys().pop().unwrap();
    assert_ne!(
        ctx.lsp().producer_failure(&key),
        Some("server not responding")
    );
    std::fs::write(&file, "// another edit\n").unwrap();
    let still_waiting = ctx.lsp_notify_and_collect_diagnostics(
        &file,
        "// another edit\n",
        Duration::from_millis(100),
    );
    wait_for_collector();
    let count = ctx.lsp().server_count();
    std::fs::write(&release, "resume").unwrap();
    std::fs::write(&file, "// current after resume\n").unwrap();
    let recovered = ctx.lsp_notify_and_collect_diagnostics(
        &file,
        "// current after resume\n",
        Duration::from_secs(2),
    );
    assert!(
        !outcome.complete() && outcome.diagnostics.is_empty(),
        "{outcome:?}"
    );
    assert_eq!(count, 1, "timeout removed the suspended server");
    assert!(
        !still_waiting.complete() && still_waiting.unresponsive_servers.is_empty(),
        "a quiet server should leave a diagnostics gap: {still_waiting:?}"
    );
    // The collector drains the same event queue as the test and can consume
    // custom/resumed without preserving it. Use the final versioned snapshot
    // instead: the fake logs each change before publishing diagnostics, so
    // the final snapshot also means the queued changes have been logged.
    assert!(
        recovered.complete(),
        "resumed server could not resync the current document: {recovered:?}"
    );
    let [snapshot] = recovered.accepted_snapshots.as_slice() else {
        panic!("expected one diagnostic snapshot after resuming: {recovered:?}");
    };
    assert_eq!(snapshot.server_key, key);
    assert_eq!(snapshot.document_version, 4, "one open and three edits");
    assert!(
        snapshot
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code.as_deref() == Some("E0002")),
        "expected the fake server's didChange diagnostic: {snapshot:?}"
    );
    let changes: Vec<String> = std::fs::read_to_string(&changes_log)
        .unwrap()
        .lines()
        .map(|line| {
            let params: serde_json::Value = serde_json::from_str(line).unwrap();
            params
                .pointer("/contentChanges/0/text")
                .unwrap()
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();
    assert_eq!(
        changes,
        [
            "// small edit\n",
            "// another edit\n",
            "// current after resume\n"
        ],
    );
}

/// Restart-shaped burst: 40 git roots configured together, then their
/// real configure tails driven through the executor by a 250 ms
/// maintenance tick, as the module loop does. Reports the time from the
/// burst to the last root's watcher start, the last tail's completion, and
/// the peak number of tails running together. A measurement, not a gate:
/// run `configure_tail_burst_measurement_capped` and `..._uncapped`
/// separately with `--ignored --nocapture`.
fn measure_configure_tail_burst(label: &str, tail_limits: ConfigureTailLimits) {
    const ROOTS: usize = 40;
    let _git_env = crate::test_env::hermetic_git_env_guard();
    let storage = tempfile::tempdir().unwrap();
    let executor = Arc::new(Executor::new());
    let mut dirs = Vec::new();
    let mut roots = Vec::new();
    let mut live_roots = HashMap::new();
    for index in 0..ROOTS {
        let dir = tempfile::tempdir().unwrap();
        for file in 0..20 {
            std::fs::write(
                dir.path().join(format!("module_{file}.rs")),
                format!("pub fn function_{file}() -> usize {{ {file} }}\n"),
            )
            .unwrap();
        }
        for args in [
            &["init", "--quiet"][..],
            &["add", "."][..],
            &[
                "-c",
                "user.name=AFT Tests",
                "-c",
                "user.email=aft-tests@example.com",
                "commit",
                "--quiet",
                "-m",
                "initial",
            ][..],
        ] {
            assert!(crate::git_test_support::git_command()
                .current_dir(dir.path())
                .args(args)
                .status()
                .unwrap()
                .success());
        }
        let root = ProjectRootId::from_path(dir.path()).unwrap();
        let ctx = Arc::new(crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            Config {
                storage_dir: Some(storage.path().to_path_buf()),
                ..Config::default()
            },
        ));
        assert!(executor.register_actor(root.clone(), Arc::clone(&ctx)));
        let request = serde_json::from_value::<RawRequest>(json!({
            "id": format!("subc-bind-{index}"),
            "command": "configure",
            "project_root": dir.path(),
            "storage_dir": storage.path(),
            "harness": "opencode",
            "session_id": format!("burst-session-{index}"),
            "config": [{
                "tier": "user",
                "source": "/u/aft.jsonc",
                "doc": json!({ "indexes": { "semantic": false }, }).to_string(),
            }],
        }))
        .unwrap();
        let response = crate::commands::configure::handle_configure(&request, &ctx);
        assert!(response.success, "{}", response.data);
        let mut meta = RootMeta::new(Instant::now());
        meta.maintenance_pending = true;
        meta.maintenance_queued_kinds.extend([
            MaintenanceDrainKind::ConfigureTail,
            MaintenanceDrainKind::CompletionDrains,
        ]);
        live_roots.insert(root.clone(), meta);
        roots.push((root, ctx));
        dirs.push(dir);
    }

    let (done_tx, done_rx) =
        crossbeam_channel::unbounded::<(ProjectRootId, MaintenanceDrainKind, bool)>();
    let started = Instant::now();
    let deadline = started + Duration::from_secs(300);
    let mut tails_running = 0usize;
    let mut peak_tails = 0usize;
    let watcher_started = |root: &ProjectRootId| {
        crate::tools_test_support::configure_unit_records_for_root(root.as_path())
            .into_iter()
            .find(|record| record.stage() == "watcher")
            .map(|record| record.finished_at())
    };
    loop {
        while let Ok((root, kind, requeue)) = done_rx.try_recv() {
            let meta = live_roots.get_mut(&root).unwrap();
            if kind == MaintenanceDrainKind::ConfigureTail {
                meta.configure_tail_in_flight = false;
                tails_running -= 1;
            }
            note_maintenance_completion(meta, requeue.then_some(kind), false, false);
        }
        let tails_done = live_roots.values().all(|meta| {
            !meta.configure_tail_in_flight
                && !meta
                    .maintenance_queued_kinds
                    .contains(&MaintenanceDrainKind::ConfigureTail)
        });
        if tails_done {
            break;
        }
        assert!(Instant::now() < deadline, "{label}: burst did not finish");
        let (due, _) = due_maintenance_jobs_with_tail_limits(
            &mut live_roots,
            Some(&executor),
            &HashMap::new(),
            &BgWakePending::new(),
            MAINTENANCE_SUBMIT_BUDGET,
            &HashSet::new(),
            tail_limits,
        );
        for (root, kind) in due {
            if kind != MaintenanceDrainKind::ConfigureTail {
                // Only the tail is measured; other drains settle at once.
                let _ = done_tx.send((root, kind, false));
                continue;
            }
            tails_running += 1;
            peak_tails = peak_tails.max(tails_running);
            let done = done_tx.clone();
            let completion_root = root.clone();
            drop(executor.submit_maintenance_async(
                root.clone(),
                Lane::MaintenanceCommit,
                format!(
                    "subc-maintenance-drain-configure-tail-{}",
                    root.as_path().display()
                ),
                Box::new(move |ctx| {
                    let requeue = runtime_drain::drain_deferred_configure_maintenance_yielding(ctx);
                    let _ = done.send((completion_root, kind, requeue));
                    Response::success("tail", json!({}))
                }),
            ));
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    let tails_finished = started.elapsed();
    let mut watcher_offsets = roots
        .iter()
        .map(|(root, _)| {
            watcher_started(root)
                .map(|at| at.saturating_duration_since(started))
                .unwrap_or_else(|| panic!("{label}: no watcher start for {root:?}"))
        })
        .collect::<Vec<_>>();
    watcher_offsets.sort();
    let median = watcher_offsets[ROOTS / 2];
    let last = *watcher_offsets.last().unwrap();
    eprintln!(
        "configure-tail burst [{label}] roots={ROOTS} pool={} limits={tail_limits:?}: \
         last watcher start {last:?}, median watcher start {median:?}, \
         all tails done {tails_finished:?}, peak concurrent tails {peak_tails}",
        executor.pool_size()
    );
    assert_eq!(dirs.len(), ROOTS);
}

/// Reaps what a test's context started, background bash tasks and
/// language servers, when the test ends, whether it passed or panicked.
/// The executor keeps its own reference to a registered context, so the
/// context's own teardown may not run before the test process exits; a
/// child left running then outlives the test and, on Windows, keeps the
/// test runner's output handles open.
struct ReapContextChildren(Arc<AppContext>);

impl Drop for ReapContextChildren {
    fn drop(&mut self) {
        self.0.bash_background().shutdown();
        self.0.lsp().shutdown_all();
    }
}

/// A small committed git root whose first route bind (session 0, opencode)
/// has configured it through the executor. Its configure tail is left
/// queued on the context.
struct ConfiguredRoot {
    root: ProjectRootId,
    canonical_root: PathBuf,
    ctx: Arc<AppContext>,
    dir: tempfile::TempDir,
    storage: tempfile::TempDir,
}

impl ConfiguredRoot {
    /// The caller holds `crate::test_env::hermetic_git_env_guard()`.
    fn new(executor: &Executor) -> Self {
        Self::with_first_bind(executor, |first, ctx| {
            crate::commands::configure::handle_configure(first, ctx)
        })
    }

    /// Like [`Self::new`], but Git answers nothing before the first bind has
    /// to reply, as on a host that is too busy to start Git in time.
    fn with_late_git(executor: &Executor) -> Self {
        let configured = Self::with_first_bind(executor, |first, ctx| {
            crate::root_identity::key::bind_git::expired_for_test(|| {
                crate::commands::configure::handle_configure(first, ctx)
            })
        });
        assert!(configured.ctx.artifact_identity_provisional());
        assert!(configured.ctx.provisional_identity_retry().is_armed());
        configured
    }

    fn with_first_bind(
        executor: &Executor,
        configure: impl FnOnce(&RawRequest, &AppContext) -> Response + Send + 'static,
    ) -> Self {
        let configured = Self::unconfigured(executor);
        let first = configured.bind_request(0, "opencode");
        let first = executor.submit(
            configured.root.clone(),
            Lane::Mutating,
            first.id.clone(),
            Box::new(move |ctx| configure(&first, ctx)),
        );
        let first = first
            .recv_timeout(Duration::from_secs(30))
            .expect("first bind completes");
        assert!(first.success, "{}", first.data);
        configured
    }

    fn unconfigured(executor: &Executor) -> Self {
        let storage = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        for file in 0..20 {
            std::fs::write(
                dir.path().join(format!("module_{file}.rs")),
                format!("pub fn function_{file}() -> usize {{ {file} }}\n"),
            )
            .unwrap();
        }
        for args in [
            &["init", "--quiet"][..],
            &["add", "."][..],
            &[
                "-c",
                "user.name=AFT Tests",
                "-c",
                "user.email=aft-tests@example.com",
                "commit",
                "--quiet",
                "-m",
                "initial",
            ][..],
        ] {
            assert!(crate::git_test_support::git_command()
                .current_dir(dir.path())
                .args(args)
                .status()
                .unwrap()
                .success());
        }
        let root = ProjectRootId::from_path(dir.path()).unwrap();
        let canonical_root = std::fs::canonicalize(dir.path()).unwrap();
        let ctx = Arc::new(crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            Config {
                storage_dir: Some(storage.path().to_path_buf()),
                ..Config::default()
            },
        ));
        assert!(executor.register_actor(root.clone(), Arc::clone(&ctx)));
        Self {
            root,
            canonical_root,
            ctx,
            dir,
            storage,
        }
    }

    fn bind_request(&self, index: usize, harness: &str) -> RawRequest {
        serde_json::from_value::<RawRequest>(json!({
            "id": format!("subc-bind-herd-{index}"),
            "command": "configure",
            "project_root": self.dir.path(),
            "storage_dir": self.storage.path(),
            "harness": harness,
            "session_id": format!("herd-session-{index}"),
            "config": [{
                "tier": "user",
                "source": "/u/aft.jsonc",
                "doc": json!({ "indexes": { "semantic": false }, }).to_string(),
            }],
        }))
        .unwrap()
    }

    /// Submit a route bind the way the module loop does.
    fn submit_bind(
        &self,
        executor: &Executor,
        request: RawRequest,
    ) -> tokio::sync::oneshot::Receiver<Response> {
        let request_id = request.id.clone();
        executor
            .submit_bind_cancellable_async(
                self.root.clone(),
                request_id,
                Arc::new(move |ctx| crate::commands::configure::handle_configure(&request, ctx)),
            )
            .0
    }
}

/// What a reader can observe of a root's identity state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct IdentityView {
    indexes_on: bool,
    provisional: bool,
    key_cached: bool,
}

impl IdentityView {
    fn of(ctx: &AppContext, root: &Path) -> Self {
        let config = ctx.config();
        Self {
            indexes_on: config.indexes.trigram || config.indexes.callgraph,
            provisional: ctx.artifact_identity_provisional(),
            key_cached: ctx.cached_artifact_cache_key(root).is_some(),
        }
    }

    /// Either the whole provisional state (indexes off, identity
    /// provisional) or the whole settled state (indexes on, identity
    /// settled, key published). Anything else is a half-published root.
    fn consistent(self) -> bool {
        (!self.indexes_on && self.provisional)
            || (self.indexes_on && !self.provisional && self.key_cached)
    }
}

/// One read from another session: the four read tools a route serves
/// while the root settles, with the identity state seen before and after.
fn identity_retry_read(
    ctx: &AppContext,
    root: &Path,
    index: usize,
) -> (Vec<IdentityView>, Vec<Response>) {
    let file = root.join("module_1.rs");
    let request = |command: &str, params: serde_json::Value| {
        let mut value = params;
        value["id"] = json!(format!("identity-retry-read-{command}-{index}"));
        value["command"] = json!(command);
        serde_json::from_value::<RawRequest>(value).unwrap()
    };
    let before = IdentityView::of(ctx, root);
    let responses = vec![
        crate::commands::grep::handle_grep(
            &request("grep", json!({ "pattern": "function_1" })),
            ctx,
        ),
        crate::commands::outline::handle_outline(&request("outline", json!({ "file": file })), ctx),
        crate::commands::semantic_search::handle_semantic_search(
            &request(
                "semantic_search",
                json!({ "query": "function_1", "top_k": 3 }),
            ),
            ctx,
        ),
        crate::commands::callers::handle_callers(
            &request("callers", json!({ "file": file, "symbol": "function_1" })),
            ctx,
        ),
    ];
    (vec![before, IdentityView::of(ctx, root)], responses)
}

/// Whether a refused `semantic_search` is the ordinary answer of a root
/// whose identity has settled and whose trigram index was just switched on
/// and is still building. Every freshly enabled root answers this way until
/// its first trigram build lands, so it is not a torn root. It counts only
/// when the identity seen before and after the read is the same fully
/// settled state, and the refusal names exactly that state: trigram
/// building and semantic off, as this fixture configures them. A read that
/// straddled a change of identity, or a refusal for any other reason,
/// still fails the test.
fn settled_search_still_building(views: &[IdentityView], data: &serde_json::Value) -> bool {
    let settled = IdentityView {
        indexes_on: true,
        provisional: false,
        key_cached: true,
    };
    views.iter().all(|view| *view == settled)
        && data["code"] == "search_lanes_unavailable"
        && data["lanes"]["trigram"]["status"] == "building"
        && data["lanes"]["semantic"]["status"] == "off"
}

#[test]
fn git_timeout_keeps_recovery_armed_across_index_setting_changes() {
    use crate::root_identity::key::{artifact_cache_key_for_bind_profiled, bind_git};

    let _git = crate::test_env::hermetic_git_env_guard();
    let executor = Executor::new();
    let configured = ConfiguredRoot::unconfigured(&executor);
    let (root, ctx) = (&configured.canonical_root, &configured.ctx);
    let storage = configured.storage.path();
    let saved =
        artifact_cache_key_for_bind_profiled(root, root, storage, None, &mut Default::default())
            .unwrap()
            .unwrap();
    // The layout is known: only the history walk times out. A topology
    // timeout would independently arm the retry and mask a bad memo hit.
    ctx.cache_worktree_bridge(root, false, root.join(".git"));
    let configure = |callgraph| {
        let mut request = configured.bind_request(1, "opencode");
        request.params["config"][0]["doc"] = json!({
            "indexes": { "trigram": true, "semantic": false, "callgraph": callgraph }
        })
        .to_string()
        .into();
        let result = crate::commands::configure::handle_configure(&request, ctx);
        assert!(result.success, "{}", result.data);
        assert_eq!(ctx.config().indexes.callgraph, callgraph);
        assert!(!ctx.is_worktree_bridge());
        assert_eq!(ctx.cached_artifact_cache_key(root).as_ref(), Some(&saved));
    };
    for callgraph in [true, false] {
        bind_git::expired_for_test(|| configure(callgraph));
        assert!(ctx
            .degraded_reasons()
            .iter()
            .any(|r| r == bind_git::RETAINED));
        assert!(ctx.provisional_identity_retry().is_armed());
    }
    // A real verification restores the fast path for subsequent changes.
    configure(true);
    bind_git::expired_for_test(|| configure(false));
    assert!(!bind_git::retry_pending(&ctx.degraded_reasons()));
    assert!(!ctx.provisional_identity_retry().is_armed());
}

#[test]
fn git_timeout_keeps_the_saved_key_and_daemon_replay_restores_main_checkout_writes() {
    use crate::root_identity::key::{artifact_cache_key_for_bind_profiled, bind_git};
    use aft_engine::test_bridge::display_data::provisional_identity_retry::with_timing_for_test;

    let _git = crate::test_env::hermetic_git_env_guard();
    let executor = Arc::new(Executor::new());
    let configured = ConfiguredRoot::unconfigured(&executor);
    let root = &configured.canonical_root;
    let ctx = &configured.ctx;
    // A previous process saved the identity. This actor has no topology memo.
    let saved = artifact_cache_key_for_bind_profiled(
        root,
        root,
        configured.storage.path(),
        None,
        &mut Default::default(),
    )
    .unwrap()
    .unwrap();
    let request = configured.bind_request(1, "opencode");
    let replay = with_timing_for_test(Duration::ZERO, Duration::from_secs(600), || {
        let bound = bind_git::expired_for_test(|| {
            crate::commands::configure::handle_configure(&request, ctx)
        });
        assert!(bound.success, "{}", bound.data);
        assert_eq!(ctx.cached_artifact_cache_key(root).as_ref(), Some(&saved));
        assert!(!ctx.artifact_identity_provisional());
        assert!(ctx.shared_artifacts_read_only());
        assert!(ctx
            .degraded_reasons()
            .iter()
            .any(|reason| reason == bind_git::RETAINED));
        assert!(ctx.provisional_identity_retry().is_armed());
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if let Some(replay) = run_configure_tail_maintenance(ctx).identity_replay {
                break replay;
            }
            assert!(Instant::now() < deadline, "{:?}", ctx.degraded_reasons());
            std::thread::sleep(Duration::from_millis(10));
        }
    });
    let standing = Arc::new(standing::StandingActor::new(
        ctx.app(),
        Arc::clone(&executor),
    ));
    let mut meta = RootMeta::new(Instant::now());
    let response = submit_identity_replay_bind(
        &executor,
        &mut meta,
        configured.root.clone(),
        replay,
        &standing,
    )
    .blocking_recv()
    .unwrap();
    assert!(response.success, "{}", response.data);
    assert!(!ctx.provisional_identity_retry().is_armed());
    assert!(!bind_git::retry_pending(&ctx.degraded_reasons()));
    assert!(!ctx.is_worktree_bridge());
    assert!(ctx.callgraph_writer());
    assert_eq!(ctx.cached_artifact_cache_key(root), Some(saved));
}

/// A root whose bind found aft.db busy settles through the background
/// retry while another session keeps reading it, and no read observes a
/// half-published root: the replayed bind runs as the actor's exclusive
/// writer, exactly like a route bind that changes the root.
#[test]
fn identity_retry_replay_is_admitted_as_a_bind_so_reads_never_see_a_torn_root() {
    let _git_env = crate::test_env::hermetic_git_env_guard();
    let executor = Arc::new(Executor::new());
    let configured = ConfiguredRoot::unconfigured(&executor);
    let root_id = configured.root.clone();
    let canonical_root = configured.canonical_root.clone();
    let ctx = Arc::clone(&configured.ctx);

    // Rollback-journal mode, so the exclusive transaction also blocks the
    // bind's read of its legacy identity pin.
    let lock = rusqlite::Connection::open(configured.storage.path().join("aft.db")).unwrap();
    lock.execute_batch("PRAGMA journal_mode=DELETE; BEGIN EXCLUSIVE;")
        .unwrap();
    let bind: RawRequest = serde_json::from_value(json!({
        "id": "subc-bind-identity-retry-test",
        "command": "configure",
        "project_root": configured.dir.path(),
        "storage_dir": configured.storage.path(),
        "harness": "opencode",
        "session_id": "identity-retry-session",
        "config": [{
            "tier": "user",
            "source": "/u/aft.jsonc",
            "doc": json!({
                "indexes": { "trigram": true, "semantic": false, "callgraph": true },

            }).to_string(),
        }],
    }))
    .unwrap();
    let bound = configured
        .submit_bind(&executor, bind)
        .blocking_recv()
        .expect("provisional bind completes");
    assert!(bound.success, "{}", bound.data);
    assert!(
        ctx.artifact_identity_provisional(),
        "{:?}",
        ctx.degraded_reasons()
    );
    assert!(!ctx.config().indexes.trigram);

    // Another session reads the root throughout.
    let stop = Arc::new(AtomicBool::new(false));
    let reads = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let reader = {
        let (executor, root_id, canonical_root, stop, reads) = (
            Arc::clone(&executor),
            root_id.clone(),
            canonical_root.clone(),
            Arc::clone(&stop),
            Arc::clone(&reads),
        );
        std::thread::spawn(move || {
            let mut index = 0;
            while !stop.load(Ordering::SeqCst) {
                index += 1;
                let (root, sink) = (canonical_root.clone(), Arc::clone(&reads));
                let read = executor.submit(
                    root_id.clone(),
                    Lane::PureRead,
                    format!("identity-retry-read-{index}"),
                    Box::new(move |ctx| {
                        sink.lock().push(identity_retry_read(ctx, &root, index));
                        Response::success("read", json!({}))
                    }),
                );
                let _ = read.recv_timeout(Duration::from_secs(60));
                std::thread::sleep(Duration::from_millis(5));
            }
        })
    };

    // The configure-tail maintenance tick, as the module loop runs it, and
    // the loop's submission of any replay that tick hands back.
    let (commit_reached, commit_release) =
        crate::tools_test_support::gate_configure_commit_for_test(canonical_root.clone());
    let replay_response = Arc::new(parking_lot::Mutex::new(None));
    let standing = Arc::new(standing::StandingActor::new(
        ctx.app(),
        Arc::clone(&executor),
    ));
    let pump = {
        let (executor, root_id, stop, replay_response, standing) = (
            Arc::clone(&executor),
            root_id.clone(),
            Arc::clone(&stop),
            Arc::clone(&replay_response),
            Arc::clone(&standing),
        );
        std::thread::spawn(move || {
            while !stop.load(Ordering::SeqCst) {
                let (outcome_tx, outcome_rx) = crossbeam_channel::bounded(1);
                let tail = executor.submit_maintenance_async(
                    root_id.clone(),
                    Lane::MaintenanceCommit,
                    "subc-maintenance-drain-configure-tail-identity-retry".to_string(),
                    Box::new(move |ctx| {
                        let _ = outcome_tx.send(run_configure_tail_maintenance(ctx));
                        Response::success("tail", json!({}))
                    }),
                );
                let _ = tail.blocking_recv();
                if let Ok(outcome) = outcome_rx.try_recv() {
                    if let Some(replay) = outcome.identity_replay {
                        let mut meta = RootMeta::new(Instant::now());
                        let replayed = submit_identity_replay_bind(
                            &executor,
                            &mut meta,
                            root_id.clone(),
                            replay,
                            &standing,
                        );
                        *replay_response.lock() = replayed.blocking_recv().ok();
                    }
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        })
    };

    // Let the retry see the busy database at least once, then free it.
    std::thread::sleep(Duration::from_millis(600));
    assert!(ctx.artifact_identity_provisional());
    lock.execute_batch("ROLLBACK").unwrap();
    drop(lock);

    // The replayed bind is parked in its commit: configuration published,
    // cache root, artifact access and degraded reasons not yet.
    commit_reached
        .recv_timeout(Duration::from_secs(30))
        .expect("the retry replays the bind once aft.db is free");
    let gated_root = canonical_root.clone();
    let gated_read = executor.submit(
        root_id.clone(),
        Lane::PureRead,
        "identity-retry-gated-read".to_string(),
        Box::new(move |ctx| {
            let view = IdentityView::of(ctx, &gated_root);
            Response::success(
                "gated",
                json!({
                    "indexes_on": view.indexes_on,
                    "provisional": view.provisional,
                    "key_cached": view.key_cached,
                }),
            )
        }),
    );
    let during_commit = gated_read.recv_timeout(Duration::from_millis(500)).ok();
    commit_release.send(()).unwrap();
    let gated = during_commit.unwrap_or_else(|| {
        gated_read
            .recv_timeout(Duration::from_secs(30))
            .expect("the read runs once the replayed bind commits")
    });
    let gated_view = IdentityView {
        indexes_on: gated.data["indexes_on"] == true,
        provisional: gated.data["provisional"] == true,
        key_cached: gated.data["key_cached"] == true,
    };
    assert!(
        gated_view.consistent(),
        "a read admitted while the replayed bind was committing saw a half-published root: {gated_view:?}"
    );

    let deadline = Instant::now() + Duration::from_secs(30);
    while ctx.artifact_identity_provisional() {
        assert!(Instant::now() < deadline, "{:?}", ctx.degraded_reasons());
        std::thread::sleep(Duration::from_millis(20));
    }
    // A few more reads against the settled root.
    std::thread::sleep(Duration::from_millis(300));
    stop.store(true, Ordering::SeqCst);
    reader.join().unwrap();
    pump.join().unwrap();

    let replayed = replay_response.lock().take();
    assert!(
        replayed.as_ref().is_some_and(|response| response.success),
        "the replay ran through the bind submission: {replayed:?}"
    );
    let reads = std::mem::take(&mut *reads.lock());
    assert!(!reads.is_empty());
    for (views, responses) in &reads {
        for view in views {
            assert!(
                view.consistent(),
                "a read saw a half-published root: {view:?}"
            );
        }
        for (tool, response) in responses[..3].iter().enumerate() {
            if !response.success
                && tool == 2
                && settled_search_still_building(views, &response.data)
            {
                continue;
            }
            assert!(
                response.success,
                "read failed while the root settled: {views:?} {}",
                response.data
            );
        }
        assert_ne!(
            responses[3].data["code"], "internal_error",
            "{}",
            responses[3].data
        );
    }
    assert!(reads.iter().any(|(views, _)| views[0].provisional));
    assert!(reads.iter().any(|(views, _)| !views[1].provisional));
    let config = ctx.config();
    assert!(config.indexes.trigram && config.indexes.callgraph);
    assert!(ctx.cached_artifact_cache_key(&canonical_root).is_some());
    assert!(aft_engine::test_bridge::search_misc::read_root_identity(
        &canonical_root,
        configured.storage.path()
    )
    .unwrap()
    .is_some());
}

/// A standing-roots pass over every session actor meets one whose bind
/// left the identity provisional because aft.db was busy. When that pass
/// runs after aft.db frees but before the retry's next attempt, the retry
/// must still settle the root and turn its indexes on, and the pass must
/// leave no key cached for the provisional root.
#[test]
fn standing_pass_over_a_provisional_session_keeps_its_identity_retry() {
    let _git_env = crate::test_env::hermetic_git_env_guard();
    let executor = Arc::new(Executor::new());
    let configured = ConfiguredRoot::unconfigured(&executor);
    let canonical_root = configured.canonical_root.clone();
    let ctx = Arc::clone(&configured.ctx);
    let standing_dir = tempfile::tempdir().unwrap();
    std::fs::write(standing_dir.path().join("lib.rs"), "pub fn standing() {}\n").unwrap();
    let standing_root = std::fs::canonicalize(standing_dir.path()).unwrap();

    // Rollback-journal mode, so the exclusive transaction also blocks the
    // bind's read of its legacy identity pin.
    let lock = rusqlite::Connection::open(configured.storage.path().join("aft.db")).unwrap();
    lock.execute_batch("PRAGMA journal_mode=DELETE; BEGIN EXCLUSIVE;")
        .unwrap();
    let bind: RawRequest = serde_json::from_value(json!({
        "id": "subc-bind-identity-retry-standing",
        "command": "configure",
        "project_root": configured.dir.path(),
        "storage_dir": configured.storage.path(),
        "harness": "opencode",
        "session_id": "identity-retry-standing-session",
        "config": [{
            "tier": "user",
            "source": "/u/aft.jsonc",
            "doc": json!({
                "indexes": { "trigram": true, "semantic": false, "callgraph": false },

                "index": { "roots": [{ "path": standing_root, "indexes": ["search"] }] },
            }).to_string(),
        }],
    }))
    .unwrap();
    aft_engine::test_bridge::display_data::provisional_identity_retry::with_timing_for_test(
        Duration::ZERO,
        Duration::from_secs(600),
        || {
            let bound = crate::commands::configure::handle_configure(&bind, &ctx);
            assert!(bound.success, "{}", bound.data);
            assert!(
                ctx.artifact_identity_provisional(),
                "{:?}",
                ctx.degraded_reasons()
            );
            assert!(!ctx.config().indexes.trigram);
            assert_eq!(ctx.config().index.roots.len(), 1);
            // The bind's own tail; the retry never interleaves with it.
            crate::commands::configure::drain_deferred_configure_maintenance(&ctx);
            assert!(ctx.provisional_identity_retry().is_armed());

            lock.execute_batch("ROLLBACK").unwrap();
            drop(lock);

            let standing = super::standing::StandingActor::new(ctx.app(), Arc::clone(&executor))
                .with_startup_storage_dir(configured.storage.path());
            let derivations = ctx.artifact_cache_key_derivation_count_for_test();
            standing.tick();
            assert_eq!(
                ctx.artifact_cache_key_derivation_count_for_test(),
                derivations,
                "the standing pass claims a provisional session by its folder, not a key"
            );
            let cached_after_pass = ctx.cached_artifact_cache_key(&canonical_root);

            // The standing pass may still be writing aft.db. A busy probe
            // reschedules the retry, so drive its zero-delay attempts until
            // the retry disarms, as the module loop does on later ticks.
            let retry_deadline = Instant::now() + Duration::from_secs(15);
            while ctx.provisional_identity_retry().is_armed() {
                crate::commands::configure::drain_deferred_configure_maintenance(&ctx);
                assert!(
                    Instant::now() < retry_deadline,
                    "identity retry did not finish: {:?}",
                    ctx.degraded_reasons()
                );
                if ctx.provisional_identity_retry().is_armed() {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
            assert!(
                ctx.artifact_identity_provisional_reason().is_none(),
                "{:?}",
                ctx.degraded_reasons()
            );
            assert!(ctx.config().indexes.trigram);
            assert!(!ctx.provisional_identity_retry().is_armed());
            assert!(ctx.cached_artifact_cache_key(&canonical_root).is_some());
            assert_eq!(
                cached_after_pass, None,
                "the pass must not cache a key for a provisional root"
            );
        },
    );
}

/// A session whose Git identity is unreadable (here every root-commit
/// probe for its folder fails, as a dubious-ownership refusal does) stays
/// provisional with no background retry; only a later bind tries the
/// identity again. Meanwhile standing maintenance for another folder
/// keeps ticking. Neither the bind's standing step nor
/// any tick may ask Git about the session's folder: nothing caches a
/// failed Git answer, so every ask costs three Git attempts and their
/// retry sleeps, and it delays maintenance of the other folder.
#[test]
fn standing_ticks_over_an_unreadable_git_session_ask_git_nothing() {
    let _probe_lock = aft_engine::test_bridge::search_misc::root_identity::key::git_root_commit_probe_override_lock_for_test();
    let _git_env = crate::test_env::hermetic_git_env_guard();
    let executor = Arc::new(Executor::new());
    let configured = ConfiguredRoot::unconfigured(&executor);
    let canonical_root = configured.canonical_root.clone();
    let ctx = Arc::clone(&configured.ctx);
    let standing_dir = tempfile::tempdir().unwrap();
    std::fs::write(standing_dir.path().join("lib.rs"), "pub fn standing() {}\n").unwrap();
    let standing_root = std::fs::canonicalize(standing_dir.path()).unwrap();
    let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    // Its sender is dropped at once, so no probe attempt is held.
    let (_, release) = std::sync::mpsc::channel();
    let _probe =
        aft_engine::test_bridge::search_misc::root_identity::key::force_git_root_commit_probe_held_transient_for_paths_for_test(
            vec![canonical_root.clone()],
            Arc::clone(&attempts),
            release,
        );
    let bind: RawRequest = serde_json::from_value(json!({
        "id": "subc-bind-unreadable-git-standing",
        "command": "configure",
        "project_root": configured.dir.path(),
        "storage_dir": configured.storage.path(),
        "harness": "opencode",
        "session_id": "unreadable-git-standing-session",
        "config": [{
            "tier": "user",
            "source": "/u/aft.jsonc",
            "doc": json!({
                "indexes": { "trigram": true, "semantic": false, "callgraph": false },

                "index": { "roots": [{ "path": standing_root, "indexes": ["search"] }] },
            }).to_string(),
        }],
    }))
    .unwrap();
    let bound = crate::commands::configure::handle_configure(&bind, &ctx);
    assert!(bound.success, "{}", bound.data);
    let reason = ctx
        .artifact_identity_provisional_reason()
        .expect("an unreadable Git identity leaves the bind provisional");
    assert!(
        reason.starts_with(aft_engine::test_bridge::search_misc::GIT_IDENTITY_UNAVAILABLE_REASON),
        "{reason}"
    );
    assert!(!ctx.provisional_identity_retry().is_armed());
    assert!(
        attempts.load(Ordering::SeqCst) > 0,
        "the bind asks Git through the stubbed probe"
    );

    let standing = super::standing::StandingActor::new(ctx.app(), Arc::clone(&executor))
        .with_startup_storage_dir(configured.storage.path());
    let before = attempts.load(Ordering::SeqCst);
    standing.begin_session_bind(&ctx);
    for _ in 0..8 {
        standing.tick();
    }
    assert!(
        executor
            .actor_context(&ProjectRootId::from_path(&standing_root).unwrap())
            .is_some(),
        "the ticks reached the standing passes, which run after the session check"
    );
    assert_eq!(
        attempts.load(Ordering::SeqCst) - before,
        0,
        "standing maintenance asked Git about a session folder whose Git identity is unreadable"
    );
    assert!(ctx.artifact_identity_provisional());
}

/// A [`ConfiguredRoot`] whose configure tail runs on the executor and is
/// held at the start of one stage, standing in for a stage that runs long
/// on a large root.
struct HeldConfigureTail {
    executor: Arc<Executor>,
    configured: ConfiguredRoot,
    release: Option<crossbeam_channel::Sender<()>>,
    tail: Option<tokio::sync::oneshot::Receiver<Response>>,
    held_stage: &'static str,
    _gate: crate::tools_test_support::ConfigureTailStageGateGuard,
    _git_env: Option<crate::test_env::HermeticGitEnvGuard>,
}

impl std::ops::Deref for HeldConfigureTail {
    type Target = ConfiguredRoot;

    fn deref(&self) -> &ConfiguredRoot {
        &self.configured
    }
}

impl HeldConfigureTail {
    fn start(held_stage: &'static str) -> Self {
        Self::start_with_stage_gate(held_stage, false)
    }

    fn start_until_released(held_stage: &'static str) -> Self {
        Self::start_with_stage_gate(held_stage, true)
    }

    fn start_with_stage_gate(held_stage: &'static str, test_release_only: bool) -> Self {
        let git_env = crate::test_env::hermetic_git_env_guard();
        let mut fixture = Self::start_on_with_stage_gate(
            Arc::new(Executor::new()),
            held_stage,
            test_release_only,
        );
        fixture._git_env = Some(git_env);
        fixture
    }

    /// The caller holds `crate::test_env::hermetic_git_env_guard()`.
    fn start_on(executor: Arc<Executor>, held_stage: &'static str) -> Self {
        Self::start_on_with_stage_gate(executor, held_stage, false)
    }

    /// The caller holds `crate::test_env::hermetic_git_env_guard()`.
    fn start_on_with_stage_gate(
        executor: Arc<Executor>,
        held_stage: &'static str,
        test_release_only: bool,
    ) -> Self {
        let configured = ConfiguredRoot::new(&executor);
        Self::hold_tail_of(configured, executor, held_stage, test_release_only)
    }

    /// The caller holds `crate::test_env::hermetic_git_env_guard()`.
    fn hold_tail_of(
        configured: ConfiguredRoot,
        executor: Arc<Executor>,
        held_stage: &'static str,
        test_release_only: bool,
    ) -> Self {
        let install_gate = if test_release_only {
            crate::tools_test_support::gate_configure_tail_stage_until_released_for_test
        } else {
            crate::tools_test_support::gate_configure_tail_stage_for_test
        };
        let (gate, tail_held, release) =
            install_gate(configured.canonical_root.clone(), held_stage);
        let tail = executor.submit_maintenance_async(
            configured.root.clone(),
            Lane::MaintenanceCommit,
            format!(
                "subc-maintenance-drain-configure-tail-{}",
                configured.root.as_path().display()
            ),
            Box::new(|ctx| {
                let requeue = runtime_drain::drain_deferred_configure_maintenance_yielding(ctx);
                Response::success("tail", json!({ "requeue": requeue }))
            }),
        );
        let fixture = Self {
            executor,
            configured,
            release: Some(release),
            tail: Some(tail),
            held_stage,
            _gate: gate,
            _git_env: None,
        };
        tail_held
            .recv_timeout(Duration::from_secs(30))
            .expect("the tail reaches the held stage");
        fixture
    }

    fn submit_bind(&self, request: RawRequest) -> tokio::sync::oneshot::Receiver<Response> {
        self.configured.submit_bind(&self.executor, request)
    }

    /// Let the tail go and wait for it.
    fn release_tail(&mut self) {
        if let Some(release) = self.release.take() {
            let _ = release.send(());
        }
        if let Some(tail) = self.tail.take() {
            let tail = tail.blocking_recv().expect("tail completion");
            assert!(tail.success);
        }
        self._gate.join_storage_sweep_worker();
    }
}

impl Drop for HeldConfigureTail {
    fn drop(&mut self) {
        // A failed assertion must not leave the tail parked on its gate.
        if let Some(release) = self.release.take() {
            let _ = release.send(());
        }
        if self.held_stage == "storage_sweeps" {
            if let Some(tail) = self.tail.take() {
                let _ = tail.blocking_recv();
            }
            self._gate.join_storage_sweep_worker();
        }
    }
}

#[test]
fn fresh_root_catalog_and_role_describe_do_not_wait_for_the_configure_tail() {
    let mut fixture = HeldConfigureTail::start("process_flags");
    let (started, running) = std::sync::mpsc::channel();
    let (release, held) = std::sync::mpsc::channel();
    let index = fixture.executor.submit_async(
        fixture.root.clone(),
        Lane::HeavyInit,
        "held-index".into(),
        Box::new(move |_| {
            let _ = started.send(());
            let _ = held.recv();
            Response::success("index", json!({}))
        }),
    );
    running.recv_timeout(Duration::from_secs(30)).unwrap();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let result = runtime.block_on(async {
        for (operation, body) in [
            ("role.describe", json!({})),
            ("tool.catalog", json!({"preset":"head"})),
            ("tool.catalog", json!({"preset":"worker"})),
        ] {
            let (writer, mut replies) = mpsc::channel(8);
            let frame =
                Frame::build(FrameType::Request, control_flags(), 41, 1, 7, vec![]).unwrap();
            submit_provider_read(
                &writer,
                &frame,
                route_identity(&fixture.root, "preflight"),
                &fixture.executor,
                &Arc::default(),
                &Arc::new(DispatchPathMetrics::new()),
                operation,
                body,
                PhaseTrace::new(Instant::now()),
                test_support::test_request_meta(),
            )
            .await
            .unwrap();
            let reply = tokio::time::timeout(Duration::from_secs(30), replies.recv()).await;
            if !matches!(&reply, Ok(Some(frame)) if frame.header.ty == FrameType::Response) {
                return false;
            }
        }
        true
    });
    release.send(()).unwrap();
    assert!(index.blocking_recv().unwrap().success);
    fixture.release_tail();
    assert!(
        result,
        "preflight must answer while real view-load and index work are held"
    );
}

/// After a daemon restart every session of a root rebinds at once, while
/// that root's first configure tail runs one long unit that cannot step
/// aside (a view or artifact load on a large root). The herd rebinds with
/// an unchanged configuration, so each bind must be answered beside the
/// held tail, and none of them may redo the root's configure work.
#[test]
fn same_root_rebind_herd_is_acked_while_the_configure_tail_is_held_in_a_slow_stage() {
    let fixture = HeldConfigureTail::start_until_released("process_flags");
    rebind_herd_is_acked_beside_the_held_tail(fixture);
}

/// The same herd on a computer so busy that Git did not answer the root's
/// first bind in time. Nothing about the root changed, so the herd is
/// answered from what that bind published, and the background retry asks Git
/// afterwards.
#[test]
fn same_root_rebind_herd_is_acked_while_git_has_not_answered_the_first_bind() {
    let _git_env = crate::test_env::hermetic_git_env_guard();
    let executor = Arc::new(Executor::new());
    let configured = ConfiguredRoot::with_late_git(&executor);
    let ctx = Arc::clone(&configured.ctx);
    let root = configured.canonical_root.clone();
    let fixture = HeldConfigureTail::hold_tail_of(configured, executor, "process_flags", true);
    let fixture = rebind_herd_is_acked_beside_the_held_tail(fixture);

    let deadline = Instant::now() + Duration::from_secs(60);
    while ctx.artifact_identity_provisional() {
        assert!(Instant::now() < deadline, "{:?}", ctx.degraded_reasons());
        crate::commands::configure::drain_deferred_configure_maintenance(&ctx);
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!ctx.provisional_identity_retry().is_armed());
    assert!(!ctx.is_worktree_bridge());
    assert!(ctx.cached_artifact_cache_key(&root).is_some());
    drop(fixture);
}

fn rebind_herd_is_acked_beside_the_held_tail(mut fixture: HeldConfigureTail) -> HeldConfigureTail {
    const BINDS: usize = 16;
    const HANG_GUARD: Duration = Duration::from_secs(30);
    let generation = fixture.ctx.configure_generation();

    let binds = (1..=BINDS)
        .map(|index| fixture.submit_bind(fixture.bind_request(index, "opencode")))
        .collect::<Vec<_>>();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    // The stage cannot resume until release_tail (or Drop on failure).
    // The deadline only keeps the test from hanging if an ack waits for it.
    runtime.block_on(async {
        let deadline = tokio::time::Instant::now() + HANG_GUARD;
        for (index, bind) in (1..=BINDS).zip(binds) {
            let response = tokio::time::timeout_at(deadline, bind)
                .await
                .unwrap_or_else(|_| {
                    // The phases and the root's degraded reasons say why
                    // the bind asked for exclusive use.
                    let waiting = fixture
                        .executor
                        .try_bind_blocker_snapshot(&fixture.root, &format!("subc-bind-herd-{index}"))
                        .map(|snapshot| (snapshot.blockers, snapshot.configure_phase_timings));
                    panic!(
                        "bind {index} was not acknowledged while process_flags was held: blockers and phases={waiting:?}, degraded={:?}",
                        fixture.ctx.degraded_reasons()
                    );
                })
                .unwrap_or_else(|err| panic!("bind {index} dropped its ack: {err}"));
            assert!(response.success, "bind {index}: {}", response.data);
        }
    });
    fixture.release_tail();
    crate::commands::configure::drain_deferred_configure_maintenance(&fixture.ctx);

    // None of the herd re-ran the root's configure: the generation is the
    // first bind's, and the root-scoped tail stages ran exactly once.
    assert_eq!(fixture.ctx.configure_generation(), generation);
    let records =
        crate::tools_test_support::configure_unit_records_for_root(&fixture.canonical_root);
    for stage in ["project_runtime", "watcher", "process_flags"] {
        assert_eq!(
            records
                .iter()
                .filter(|record| record.stage() == stage)
                .count(),
            1,
            "{stage} ran more than once: {records:?}"
        );
    }
    for index in 0..=BINDS {
        assert!(
            fixture.ctx.has_configure_session_binding(
                &fixture.canonical_root,
                &format!("herd-session-{index}")
            ),
            "session {index} is bound"
        );
    }
    fixture
}

/// Caller deadline for a bash call that must run once the database opens.
/// It covers the open itself plus bash startup, which the product budgets at
/// 15 s; a loaded test host regularly needs more than a few seconds for
/// both. A bash call that never got the database would still be refused
/// with `database_initializing` when this expires, so the bound proves
/// nothing weaker than a short one.
const BASH_AFTER_OPEN_BUDGET: Duration = Duration::from_secs(15);

fn database_wire_tool(
    executor: &Arc<Executor>,
    fixture: &ConfiguredRoot,
    name: &str,
    wait_budget: Duration,
) -> Value {
    database_wire_tool_with_dispatch(
        executor,
        fixture,
        name,
        wait_budget,
        (
            Duration::from_millis(500),
            Duration::from_secs(3).max(wait_budget),
        ),
        |req, ctx| {
            assert!(
                ctx.database_runtime_refusal(&req.id, &req.command)
                    .is_none(),
                "unready mutation dispatched"
            );
            match req.command.as_str() {
                "read" => crate::commands::read::handle_read(&req, ctx),
                "bash" => crate::commands::bash::handle(&req, ctx),
                other => panic!("unexpected dispatch {other}"),
            }
        },
    )
}

fn database_wire_tool_with_dispatch(
    executor: &Arc<Executor>,
    fixture: &ConfiguredRoot,
    name: &str,
    wait_budget: Duration,
    (dispatch_guard, response_guard): (Duration, Duration),
    dispatch: DispatchFn,
) -> Value {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let route = route_key(41, 1);
        let routes = HashMap::from([(route, route_identity(&fixture.root, "herd-session-0"))]);
        let frame = Frame::build(
            FrameType::Request,
            control_flags(),
            41,
            1,
            7,
            serde_json::to_vec(&json!({
                "name": name,
                "deadline_ms": (std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap() + wait_budget).as_millis() as u64,
                "arguments": {
                    "command": "printf persistence-ready", "background": true,
                    "filePath": fixture.dir.path().join("module_0.rs")
                }
            }))
            .unwrap(),
        )
        .unwrap();
        let mut waits = persistence::DatabaseWaits::default();
        let decoded = DecodedFrame { parsed_body: Default::default(), confinement: None, launch_restore: None, codemode_policies: None, frame, phase_trace: PhaseTrace::new(Instant::now()) };
        let decoded = match waits.defer(decoded, &routes, executor) {
            Ok(()) => waits.next().await,
            Err(decoded) => decoded,
        };
        let frame = decoded.frame;
        let (writer, mut replies) = mpsc::channel(8);
        let (bash_tx, mut bash_rx) = mpsc::channel(8);
        let (touch_tx, _touch_rx) = mpsc::channel(8);
        let (deferred_tx, _deferred_rx) = mpsc::unbounded_channel();
        let deferred_tx = DeferredResponseSender {
            entries: deferred_tx,
            wake: crate::pending_response::DeferredResponseWake::default(),
        };
        tokio::time::timeout(
            dispatch_guard,
            handle_tool_call(&writer, &frame, None, None, decoded.phase_trace,
            &routes,
            &HashMap::new(),
            &ReclaimedRoutes::default(),
            &mut HashMap::new(),
            executor,
            &Arc::default(),
            &Arc::new(PendingDeferredSetups::default()),
            &Arc::new(Notify::new()),
            &PersistentCancelSignal::new(),
            &bash_tx,
            &touch_tx,
            &Arc::new(DispatchPathMetrics::new()),
            &mut HashMap::new(),
            &mut HashMap::new(),
            &mut 1,
            &mut HashMap::new(),
            &mut HashMap::new(),
            &mut HashMap::new(),
            &mut HashMap::new(),
            dispatch,
            &deferred_tx,
            false,
            1024 * 1024,
            &drain::ModuleDrainWindow::default(), None,),
        )
        .await
        .expect("persistence refusal must not wait for the executor")
        .unwrap();
        tokio::time::timeout(response_guard, async {
            tokio::select! {
                reply = replies.recv() => serde_json::from_slice::<Value>(&reply.unwrap().body).unwrap()["structuredContent"].clone(),
                completion = bash_rx.recv() => serde_json::to_value(completion.unwrap().response_for_test()).unwrap(),
            }
        }).await.expect("tool response")
    })
}

fn assert_database_refuses_wire_tool(
    executor: &Arc<Executor>,
    fixture: &ConfiguredRoot,
    name: &str,
    code: &str,
) {
    let started = Instant::now();
    let body = database_wire_tool(executor, fixture, name, Duration::from_millis(150));
    assert_eq!(body["success"], false, "{body}");
    assert_eq!(body["code"], code, "{body}");
    if code == "database_initializing" {
        assert!(
            started.elapsed() >= Duration::from_millis(120),
            "bash did not wait for readiness"
        );
        assert_eq!(body["retryable"], true);
    } else {
        assert!(body["message"]
            .as_str()
            .unwrap()
            .contains(&fixture.storage.path().join("aft.db").display().to_string()));
        assert!(body["message"]
            .as_str()
            .unwrap()
            .contains("Read-only tools still work"));
    }
}

fn assert_read_works_during_database_open(executor: &Arc<Executor>, fixture: &ConfiguredRoot) {
    // A read waiting on a blocked or failed database open would never
    // finish, whatever its deadline; the generous deadline only absorbs
    // slow admission on a loaded Windows runner, which at 1 s refused the
    // read before it ran.
    let body = database_wire_tool(executor, fixture, "read", Duration::from_secs(30));
    assert_eq!(body["success"], true, "{body}");
    assert!(body.to_string().contains("function_0"), "{body}");
    for name in [
        "read",
        "grep",
        "glob",
        "outline",
        "zoom",
        "aft_search",
        "aft_inspect",
    ] {
        assert!(
            fixture
                .ctx
                .database_runtime_refusal("reader", name)
                .is_none(),
            "{name}"
        );
    }
}

/// Poll until `ctx` would admit bash (its database is open and published)
/// or `within` passes; the elapsed time when it became ready.
fn wait_for_database_ready(ctx: &AppContext, within: Duration) -> Option<Duration> {
    let started = Instant::now();
    loop {
        if ctx.database_runtime_refusal("probe", "bash").is_none() && ctx.db().is_some() {
            return Some(started.elapsed());
        }
        if started.elapsed() >= within {
            return None;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Restart storm: many roots bind at once while every root's configure
/// tail is stuck in a long stage (standing in for view loads and sweeps on
/// large roots) and the cold-build limiter is saturated. Tails are
/// admitted only a few at a time, so a database open that lives only in
/// the tail leaves most roots refusing bash and edits for as long as the
/// storm lasts. Every root must get its database while the tails are still
/// held, and for as long as a root waits, a database open it is waiting
/// on must be running.
///
/// The dedicated thread serializes the 32 SQLite opens, which can take
/// several seconds each on a busy runner. Bound the time a root waits
/// without open work in progress, not the time spent behind slow opens.
#[test]
fn every_root_gets_its_database_within_seconds_of_bind_during_a_restart_storm() {
    const ROOTS: usize = 32;
    // Longest a root may wait with no database open running for it.
    // Between two opens the thread only takes the next request off its
    // channel, which takes microseconds.
    const UNACCOUNTED_WAIT_BOUND: Duration = Duration::from_secs(1);
    // Catches an open that never finishes (for example one blocked on the
    // held configure tails); a healthy storm finishes in well under this
    // even on a heavily loaded runner.
    const HANG_BOUND: Duration = Duration::from_secs(180);
    let _git_env = crate::test_env::hermetic_git_env_guard();
    let executor = Arc::new(Executor::new());
    let mut roots = Vec::new();
    let mut gates = Vec::new();
    let mut releases = Vec::new();
    let mut permits = Vec::new();
    for _ in 0..ROOTS {
        let root = ConfiguredRoot::unconfigured(&executor);
        root.ctx.isolate_cold_build_limiter_for_test(1);
        permits.push(
            root.ctx
                .cold_build_limiter()
                .try_acquire()
                .expect("saturate the root's cold-build limiter"),
        );
        let (gate, _held, release) =
            crate::tools_test_support::gate_configure_tail_stage_until_released_for_test(
                root.canonical_root.clone(),
                "process_flags",
            );
        gates.push(gate);
        releases.push(release);
        roots.push(root);
    }

    // All binds at once, as after a daemon restart.
    let mut binds = roots
        .iter()
        .map(|root| Some(root.submit_bind(&executor, root.bind_request(0, "opencode"))))
        .collect::<Vec<_>>();
    let mut acked_at = vec![None; ROOTS];
    let mut tails = Vec::new();
    let mut checked_ready = [false; ROOTS];
    let mut ready_after = Vec::new();
    let mut worst_unaccounted = Duration::ZERO;
    let bind_deadline = Instant::now() + Duration::from_secs(60);
    while ready_after.len() < ROOTS {
        assert!(
            Instant::now() < bind_deadline || acked_at.iter().all(Option::is_some),
            "binds did not finish"
        );
        for (index, slot) in binds.iter_mut().enumerate() {
            let Some(bind) = slot.as_mut() else {
                continue;
            };
            let Ok(response) = bind.try_recv() else {
                continue;
            };
            assert!(response.success, "bind {index}: {}", response.data);
            *slot = None;
            let root = &roots[index];
            // Mirror `handle_route_bind_completion` after the bind reply:
            // mark the root bound and dispatch its database open.
            acked_at[index] = Some(Instant::now());
            root.ctx.mark_subc_bound();
            start_post_ack_configure_services(&executor, &root.root);
            // Queue the root's configure tail; the executor admits only
            // a few maintenance jobs, and admitted tails hold at process_flags.
            tails.push(executor.submit_maintenance_async(
                root.root.clone(),
                Lane::MaintenanceCommit,
                format!("subc-maintenance-drain-configure-tail-storm-{index}"),
                Box::new(|ctx| {
                    let requeue = runtime_drain::drain_deferred_configure_maintenance_yielding(ctx);
                    Response::success("tail", json!({ "requeue": requeue }))
                }),
            ));
        }

        // Observe readiness even while other bind replies are pending,
        // so their bind latency is not charged to an already-ready root.
        let observations: [_; ROOTS] = std::array::from_fn(|index| {
            let acked = acked_at[index].filter(|_| !checked_ready[index])?;
            let root = &roots[index];
            // Observe the state without triggering a retry from tool admission.
            let probe_started = Instant::now();
            let ready = !root.ctx.database_runtime_initializing()
                && !root.ctx.database_runtime_failed()
                && root.ctx.db().is_some();
            // A pending probe cannot establish that the root was still pending
            // if the test thread was descheduled before taking the timestamp.
            let observed_at = if ready { Instant::now() } else { probe_started };
            Some((acked, observed_at, ready))
        });
        let opens = aft_engine::test_bridge::display_data::database_open::recorded_opens_for_test();
        for (index, observation) in observations.into_iter().enumerate() {
            let Some((acked, observed_at, ready)) = observation else {
                continue;
            };
            let (waited, unaccounted) = measure_database_wait(
                &opens,
                &roots[index].canonical_root,
                acked,
                observed_at,
                ready,
            );
            let failure = if unaccounted >= UNACCOUNTED_WAIT_BOUND {
                Some(format!("idle wait exceeded {UNACCOUNTED_WAIT_BOUND:?}"))
            } else if !ready && waited > HANG_BOUND {
                Some(format!("hang cap exceeded {HANG_BOUND:?}"))
            } else {
                None
            };
            if let Some(failure) = failure {
                let state = if ready {
                    "became ready"
                } else {
                    "still refused bash"
                };
                panic!(
                    "{failure}: root {index} {state} {waited:?} after its bind reply while \
                     configure tails were held; {unaccounted:?} of that wait had no database \
                     open running for it. {}",
                    describe_database_opens(&opens, &roots, &acked_at),
                );
            }
            if ready {
                checked_ready[index] = true;
                ready_after.push(waited);
                worst_unaccounted = worst_unaccounted.max(unaccounted);
            }
        }
        if ready_after.len() < ROOTS {
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    drop(releases);
    drop(gates);
    drop(permits);
    for tail in tails {
        let _ = tail.blocking_recv();
    }
    ready_after.sort();
    eprintln!(
        "restart storm: {ROOTS} roots ready, median {:?}, slowest {:?} after bind reply; \
         longest wait with no open running {worst_unaccounted:?}",
        ready_after[ROOTS / 2],
        ready_after[ROOTS - 1]
    );
}

/// Return the total wait and the part that no database open accounts for.
/// A root can be waiting on its own open or on any other open ahead of it
/// on the dedicated thread, which runs one open at a time.
fn measure_database_wait(
    opens: &[aft_engine::test_bridge::display_data::database_open::RecordedOpen],
    root: &Path,
    from: Instant,
    observed_at: Instant,
    ready: bool,
) -> (Duration, Duration) {
    use crate::database_open::DatabaseOpenOutcome;
    use aft_engine::test_bridge::display_data::RecordedOpenTestExt as _;
    // A delayed poll does not keep an already-published database waiting.
    // If publication beat the recording of its finish, the in-progress
    // entry still credits that open through the observation below.
    let to = if ready {
        opens
            .iter()
            .filter(|open| {
                open.root() == root && matches!(open.outcome(), Some(DatabaseOpenOutcome::Ready))
            })
            .filter_map(|open| open.finished_at())
            .filter(|finished| *finished >= from)
            .min()
            .map_or(observed_at, |finished| finished.min(observed_at))
    } else {
        observed_at
    };
    let mut busy = opens
        .iter()
        .filter(|open| {
            open.runner() == crate::database_open::DatabaseOpenRunner::Lane || open.root() == root
        })
        .filter_map(|open| {
            let start = open.started_at().max(from);
            let end = open.finished_at().unwrap_or(to).min(to);
            (start < end).then_some((start, end))
        })
        .collect::<Vec<_>>();
    busy.sort();
    let mut covered = Duration::ZERO;
    let mut cursor = from;
    for (start, end) in busy {
        let start = start.max(cursor);
        if end > start {
            covered += end - start;
            cursor = end;
        }
    }
    let waited = to.saturating_duration_since(from);
    (waited, waited.saturating_sub(covered))
}

#[test]
fn restart_storm_ignores_a_stalled_poll_after_database_completion() {
    use crate::database_open::{run_staged_open, DatabaseOpenOutcome, DatabaseOpenRunner};
    use aft_engine::test_bridge::display_data::{
        database_open::recorded_opens_for_test, RecordedOpenTestExt as _,
    };

    let _git_env = crate::test_env::hermetic_git_env_guard();
    let executor = Executor::new();
    let fixture = ConfiguredRoot::unconfigured(&executor);
    let bind = fixture.submit_bind(&executor, fixture.bind_request(0, "opencode"));
    assert!(bind.blocking_recv().unwrap().success);
    fixture.ctx.mark_subc_bound();
    run_staged_open(&fixture.ctx, DatabaseOpenRunner::ConfigureTail, true);
    assert!(fixture.ctx.db().is_some());

    let mut opens = recorded_opens_for_test();
    opens.retain(|open| open.root() == &fixture.canonical_root);
    let [open] = opens.as_slice() else {
        panic!("expected one recorded open: {opens:?}");
    };
    assert_eq!(open.outcome(), &Some(DatabaseOpenOutcome::Ready));
    let finished_at = open.finished_at().unwrap();
    // Model a short dispatch wait and a poll stalled after completion,
    // without relying on the runner to schedule either delay.
    let dispatch_wait = Duration::from_millis(100);
    let acked = open.started_at() - dispatch_wait;
    let delayed_poll = finished_at + Duration::from_secs(2);
    assert_eq!(
        measure_database_wait(&opens, &fixture.canonical_root, acked, delayed_poll, true),
        (finished_at - acked, dispatch_wait),
        "only the pre-open gap should count as idle wait"
    );
}

/// Every recorded open of the storm's roots relative to that root's bind
/// reply, for a failure message that shows where the time went.
fn describe_database_opens(
    opens: &[aft_engine::test_bridge::display_data::database_open::RecordedOpen],
    roots: &[ConfiguredRoot],
    acked_at: &[Option<Instant>],
) -> String {
    use aft_engine::test_bridge::display_data::RecordedOpenTestExt as _;
    let mut lines = Vec::new();
    for (index, root) in roots.iter().enumerate() {
        let Some(acked) = acked_at[index] else {
            continue;
        };
        let mut any = false;
        for open in opens
            .iter()
            .filter(|open| open.root() == &root.canonical_root)
        {
            any = true;
            lines.push(format!(
                "root {index}: via {:?}, dispatched {:?} and started {:?} after bind reply, \
                 floor check {:?}, open {:?}, finished {:?} after bind reply, outcome {:?}",
                open.runner(),
                open.dispatched_at()
                    .map(|dispatched| dispatched.saturating_duration_since(acked)),
                open.started_at().saturating_duration_since(acked),
                open.floor_check(),
                open.open(),
                open.finished_at()
                    .map(|finished| finished.saturating_duration_since(acked)),
                open.outcome(),
            ));
        }
        if !any {
            lines.push(format!("root {index}: no open started"));
        }
    }
    format!("Opens:\n{}", lines.join("\n"))
}

/// Capture waits without taking the locks an open or a worker may be stuck
/// holding. Other roots' unfinished opens matter because the dedicated
/// database-open thread serves them in order.
fn rebind_wait_diagnostics(executor: &Executor, fixture: &ConfiguredRoot) -> String {
    use aft_engine::test_bridge::display_data::{
        DatabaseOpenSlotTestExt as _, RecordedOpenTestExt as _,
    };
    let (slot, _) = fixture.ctx.database_open_slot();
    let database = match slot.try_lock() {
        Some(slot) => format!(
            "epoch={} committed_age_ms={} running={} pending={:?} ready_for={:?}",
            slot.epoch(),
            slot.committed_at().elapsed().as_millis(),
            slot.running(),
            slot.pending().map(|request| (
                request.epoch(),
                request.dispatched_at().map(|at| at.elapsed().as_millis()),
                request.storage_root(),
            )),
            slot.ready_for,
        ),
        None => "database-open slot locked (attach/publication may be in progress)".into(),
    };
    let opens = aft_engine::test_bridge::display_data::database_open::recorded_opens_for_test()
        .into_iter()
        .filter(|open| open.root() == &fixture.canonical_root || open.finished_at().is_none())
        .map(|open| {
            format!(
                "root={} lane={:?} age_ms={} queued_ms={:?} finished={} floor_ms={} open_ms={} outcome={:?}",
                open.root().display(), open.runner(), open.started_at().elapsed().as_millis(),
                open.dispatched_at().map(|at| open.started_at().saturating_duration_since(at).as_millis()),
                open.finished_at().is_some(), open.floor_check().as_millis(), open.open().as_millis(), open.outcome(),
            )
        })
        .collect::<Vec<_>>();
    format!(
        "database: {database}; opens: {opens:?}; root jobs (None means scheduler locked): {:?}; barriers: {:?}; dispatch: {:?}",
        executor.try_root_job_snapshots(&fixture.root, None),
        executor.try_bind_blocker_snapshot(&fixture.root, "subc-41-7"),
        executor.try_dispatch_liveness_snapshot(),
    )
}

struct RebindWaitDiagnostics<'a>(&'a Executor, &'a ConfiguredRoot);

impl Drop for RebindWaitDiagnostics<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!(
                "rebind wait failure: {}",
                rebind_wait_diagnostics(self.0, self.1)
            );
        }
    }
}

#[test]
fn rebind_wait_diagnostics_name_active_job_without_waiting_on_database_slot() {
    let _git_env = crate::test_env::hermetic_git_env_guard();
    let executor = Executor::new();
    let fixture = ConfiguredRoot::unconfigured(&executor);
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let writer = executor.submit_async(
        fixture.root.clone(),
        Lane::Mutating,
        "held-rebind-writer".into(),
        Box::new(move |_| {
            entered_tx.send(()).unwrap();
            let _ = release_rx.recv();
            Response::success("held-rebind-writer", json!({}))
        }),
    );
    entered_rx.recv_timeout(Duration::from_secs(30)).unwrap();
    let (slot, _) = fixture.ctx.database_open_slot();
    let locked = slot.lock();
    // The separate barriers probe can name the writer even when the
    // nonblocking root-jobs probe lost the scheduler lock. Retry only when
    // the root-jobs section reports contention.
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    loop {
        let diagnostic = rebind_wait_diagnostics(&executor, &fixture);
        let (_, sections) = diagnostic
            .split_once("; root jobs (None means scheduler locked): ")
            .unwrap_or_else(|| panic!("{diagnostic}"));
        let (root_jobs, _) = sections
            .split_once("; barriers: ")
            .unwrap_or_else(|| panic!("{diagnostic}"));
        if root_jobs == "None" && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
            continue;
        }
        assert!(
            diagnostic.contains("database-open slot locked"),
            "{diagnostic}"
        );
        for expected in [
            r#"request_id: "held-rebind-writer""#,
            "lane: Mutating",
            "started_age_ms:",
        ] {
            assert!(root_jobs.contains(expected), "{diagnostic}");
        }
        break;
    }
    drop(locked);
    release_tx.send(()).unwrap();
    assert!(writer.blocking_recv().unwrap().success);
}

/// A rebind can put a working root back into "initializing": here the
/// rebind points the root at a different storage directory, and neither
/// the post-reply dispatch nor the configure tail runs (the tail stands in
/// for one queued behind other roots). A bash call must still get the
/// database within its wait instead of being refused indefinitely, and a
/// rebind that changes nothing must keep the ready database.
#[test]
fn rebind_never_leaves_a_root_initializing_indefinitely() {
    let _git_env = crate::test_env::hermetic_git_env_guard();
    let executor = Arc::new(Executor::new());
    let fixture = ConfiguredRoot::new(&executor);
    let _reap = ReapContextChildren(Arc::clone(&fixture.ctx));
    // Diagnose panics inside database_wire_tool as well as failed response
    // assertions. Run before child cleanup on unwind.
    let _diagnostics = RebindWaitDiagnostics(&executor, &fixture);
    fixture.ctx.mark_subc_bound();
    start_post_ack_configure_services(&executor, &fixture.root);
    assert!(
        wait_for_database_ready(&fixture.ctx, Duration::from_secs(5)).is_some(),
        "first bind's database opened without the configure tail"
    );

    // A rebind that changes configuration but not the root or storage
    // directory keeps the database ready.
    let mut same = fixture.bind_request(1, "opencode");
    same.params["config"][0]["doc"] = json!(json!({
        "indexes": { "semantic": false },
        "file_access": {"outside_project": "refuse"},
    })
    .to_string());
    let same = fixture.submit_bind(&executor, same);
    assert!(same.blocking_recv().unwrap().success);
    assert!(
        fixture
            .ctx
            .database_runtime_refusal("probe", "bash")
            .is_none(),
        "a rebind onto the same database must not re-mark it as initializing"
    );

    // A rebind onto another storage directory must reopen, and nothing
    // but the tool call itself is left to schedule that open.
    let other_storage = tempfile::tempdir().unwrap();
    let mut moved = fixture.bind_request(2, "opencode");
    moved.params["storage_dir"] = json!(other_storage.path());
    let moved = fixture.submit_bind(&executor, moved);
    assert!(moved.blocking_recv().unwrap().success);
    assert!(
        fixture
            .ctx
            .database_runtime_refusal("probe", "bash")
            .is_some(),
        "a storage change reopens the database"
    );
    let started = Instant::now();
    let deadline = started + Duration::from_secs(30);
    let mut wait_budget = BASH_AFTER_OPEN_BUDGET;
    let bash = loop {
        let reply = database_wire_tool(&executor, &fixture, "bash", wait_budget);
        // A startup deadline can expire after database admission, before bash starts.
        // Stop on any other reply so a database refusal still fails the test.
        if reply["code"] != "bash_start_deadline" {
            break reply;
        }
        wait_budget = deadline
            .saturating_duration_since(Instant::now())
            .min(BASH_AFTER_OPEN_BUDGET);
        assert!(
            !wait_budget.is_zero(),
            "bash startup retry budget expired after rebind: {reply}"
        );
    };
    assert_eq!(
        bash["success"], true,
        "bash after a rebind must get the database and start: {bash}"
    );
    assert!(other_storage.path().join("aft.db").is_file());
    eprintln!(
        "rebind bash completed in {}ms; {}",
        started.elapsed().as_millis(),
        rebind_wait_diagnostics(&executor, &fixture),
    );
}

#[test]
fn failed_database_open_refuses_tools_and_rebind_retries_persistence() {
    let _git_env = crate::test_env::hermetic_git_env_guard();
    let executor = Arc::new(Executor::new());
    let fixture = ConfiguredRoot::unconfigured(&executor);
    let db_path = fixture.storage.path().join("aft.db");
    std::fs::create_dir(&db_path).unwrap();
    let first = fixture.submit_bind(&executor, fixture.bind_request(0, "opencode"));
    assert!(first.blocking_recv().unwrap().success);
    crate::commands::configure::drain_deferred_configure_maintenance(&fixture.ctx);
    assert_database_refuses_wire_tool(&executor, &fixture, "bash", "database_unavailable");
    assert_read_works_during_database_open(&executor, &fixture);
    assert!(fixture.ctx.db().is_none());
    std::fs::remove_dir(&db_path).unwrap();
    let retry = fixture.submit_bind(&executor, fixture.bind_request(1, "opencode"));
    assert!(retry.blocking_recv().unwrap().success);
    // The rebind re-marks persistence as initializing while its new open
    // is pending...
    let pending = fixture
        .ctx
        .database_runtime_refusal("pending", "bash")
        .expect("rebind re-marks persistence as initializing");
    assert_eq!(
        serde_json::to_value(pending).unwrap()["code"],
        "database_initializing"
    );
    // ...and a waiting bash call schedules the open itself instead of
    // waiting for the configure tail, so it runs rather than being refused.
    let bash = database_wire_tool(&executor, &fixture, "bash", BASH_AFTER_OPEN_BUDGET);
    assert_eq!(bash["success"], true, "{bash}");
    crate::commands::configure::drain_deferred_configure_maintenance(&fixture.ctx);
    assert!(fixture
        .ctx
        .database_runtime_refusal("ready", "bash")
        .is_none());
    assert!(fixture.ctx.db().is_some());
}

#[test]
fn busy_database_open_retries_through_wire_admission_without_rebind() {
    let _git_env = crate::test_env::hermetic_git_env_guard();
    let executor = Arc::new(Executor::new());
    let fixture = ConfiguredRoot::unconfigured(&executor);
    let lock = rusqlite::Connection::open(fixture.storage.path().join("aft.db")).unwrap();
    lock.execute_batch("CREATE TABLE lock_fixture (id INTEGER); BEGIN EXCLUSIVE;")
        .unwrap();
    let bind = fixture.submit_bind(&executor, fixture.bind_request(0, "opencode"));
    assert!(bind.blocking_recv().unwrap().success);
    crate::commands::configure::drain_deferred_configure_maintenance(&fixture.ctx);
    let refusal = fixture
        .ctx
        .database_runtime_refusal("busy", "db_set_host_state")
        .unwrap();
    let refusal = serde_json::to_value(refusal).unwrap();
    assert_eq!(refusal["code"], "database_unavailable");
    assert_eq!(refusal["retryable"], true);
    lock.execute_batch("ROLLBACK").unwrap();
    let route = route_key(42, 1);
    let routes = HashMap::from([(route, test_support::route_identity(&fixture.root, "test"))]);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let mut waits = persistence::DatabaseWaits::default();
        let frame = DecodedFrame { parsed_body: Default::default(), confinement: None, launch_restore: None, codemode_policies: None, frame: Frame::build(FrameType::Request, control_flags(), 42, 1, 1,
            serde_json::to_vec(&json!({"name": "db_set_host_state", "arguments": {"key": "retry", "value": "ok"}})).unwrap()).unwrap(),
        phase_trace: PhaseTrace::new(Instant::now()), };
        assert!(waits.defer(frame, &routes, &executor).is_ok());
        tokio::time::timeout(Duration::from_secs(12), waits.next()).await.unwrap();
    });
    assert!(fixture
        .ctx
        .database_runtime_refusal("ready", "db_set_host_state")
        .is_none());
    assert!(fixture.ctx.db().is_some());
}

/// Poll a bind's diagnostics until `accept` holds or `within` passes.
fn wait_for_bind_blockers(
    executor: &Executor,
    root: &ProjectRootId,
    request_id: &str,
    within: Duration,
    accept: impl Fn(&crate::executor::BindBlockerSnapshot) -> bool,
) -> Option<crate::executor::BindBlockerSnapshot> {
    let deadline = Instant::now() + within;
    loop {
        if let Some(snapshot) = executor
            .try_bind_blocker_snapshot(root, request_id)
            .filter(|snapshot| accept(snapshot))
        {
            return Some(snapshot);
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn queued_for_exclusive_rerun(snapshot: &crate::executor::BindBlockerSnapshot) -> bool {
    snapshot.configure_state == "queued"
        && snapshot
            .blockers
            .iter()
            .any(|blocker| blocker == "rerun_as_exclusive_writer")
}

#[test]
fn equivalent_new_session_without_a_watcher_does_not_require_exclusive_use() {
    let mut fixture = HeldConfigureTail::start("process_flags");
    fixture.ctx.stop_watcher_runtime();
    let generation = fixture.ctx.configure_generation();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let bind = fixture.submit_bind(fixture.bind_request(1, "opencode"));
    let bound =
        runtime.block_on(async { tokio::time::timeout(Duration::from_secs(30), bind).await });
    fixture.release_tail();
    assert!(
        bound.is_ok(),
        "an unchanged root took the exclusive barrier"
    );
    assert!(bound.unwrap().unwrap().success);
    assert_eq!(fixture.ctx.configure_generation(), generation);
}

/// A bind that changes the root's configuration (here its harness) must
/// not re-establish the root beside a running tail of the previous
/// configuration: it hands its worker back, waits in the actor's queue as
/// an exclusive writer (saying so in the pending-bind diagnostics), and
/// reconfigures once the tail steps aside.
#[test]
fn config_changing_bind_waits_for_the_held_tail_before_reconfiguring() {
    let mut fixture = HeldConfigureTail::start("process_flags");
    let generation = fixture.ctx.configure_generation();

    let request = fixture.bind_request(1, "pi");
    let request_id = request.id.clone();
    let bind = fixture.submit_bind(request);
    let blockers = wait_for_bind_blockers(
        &fixture.executor,
        &fixture.root,
        &request_id,
        Duration::from_secs(10),
        queued_for_exclusive_rerun,
    )
    .map(|snapshot| snapshot.blockers);
    let reconfigured_while_held = fixture.ctx.configure_generation() != generation;

    fixture.release_tail();
    let blockers = blockers.expect("the bind waits as a queued writer while the tail is held");
    assert!(!reconfigured_while_held);
    assert!(
        blockers
            .iter()
            .any(|blocker| blocker.starts_with("configure_tail_stage(stage=process_flags,")),
        "{blockers:?}"
    );
    let response = bind.blocking_recv().expect("bind completion");
    assert!(response.success, "{}", response.data);
    assert!(fixture.ctx.configure_generation() > generation);
}

/// A session that opens an unchanged project while another session's change
/// waits for the running tail is answered at once, with the settings in force.
/// When the change lands, the new settings hold for that session as for one
/// that had been open all along, and the replay of its background commands
/// still runs.
#[test]
fn unchanged_bind_passes_a_waiting_settings_change_and_then_follows_it() {
    use crate::config::OutsideProject;

    let mut fixture = HeldConfigureTail::start("process_flags");
    let generation = fixture.ctx.configure_generation();
    let in_force = fixture.ctx.config();
    let setting_seen_by = |fixture: &HeldConfigureTail, session: usize| {
        let (seen_tx, seen_rx) = crossbeam_channel::bounded(1);
        let read = fixture.executor.submit_async(
            fixture.root.clone(),
            Lane::PureRead,
            format!("read-of-session-{session}"),
            Box::new(move |ctx| {
                let _ = seen_tx.send(ctx.config().file_access.outside_project);
                Response::success("read", json!({}))
            }),
        );
        assert!(read.blocking_recv().unwrap().success);
        seen_rx.recv().unwrap()
    };

    let mut changing = fixture.bind_request(1, "opencode");
    let changing_id = changing.id.clone();
    changing.params["config"][0]["doc"] = json!(json!({
        "indexes": { "semantic": false, "trigram": false },
        "file_access": { "outside_project": "refuse" },
    })
    .to_string());
    let changing = fixture.submit_bind(changing);
    let waiting = wait_for_bind_blockers(
        &fixture.executor,
        &fixture.root,
        &changing_id,
        Duration::from_secs(30),
        queued_for_exclusive_rerun,
    );

    let unchanged = fixture.submit_bind(fixture.bind_request(2, "opencode"));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let unchanged =
        runtime.block_on(async { tokio::time::timeout(Duration::from_secs(30), unchanged).await });
    let still_in_force = Arc::ptr_eq(&in_force, &fixture.ctx.config())
        && fixture.ctx.configure_generation() == generation;
    fixture.release_tail();
    assert!(waiting.is_some(), "the change waits behind the held tail");
    let unchanged = unchanged
        .expect("the unchanged bind waited behind the settings change")
        .unwrap();
    assert!(unchanged.success, "{}", unchanged.data);
    assert!(
        still_in_force,
        "the unchanged bind saw the settings in force"
    );
    assert_eq!(in_force.file_access.outside_project, OutsideProject::Ask);

    let changing = changing.blocking_recv().unwrap();
    assert!(changing.success, "{}", changing.data);
    assert!(fixture.ctx.configure_generation() > generation);
    for session in [0, 2] {
        assert_eq!(
            setting_seen_by(&fixture, session),
            OutsideProject::Refuse,
            "session {session}"
        );
    }
    crate::commands::configure::drain_deferred_configure_maintenance(&fixture.ctx);
    assert!(
        fixture
            .ctx
            .has_configure_session_binding(&fixture.canonical_root, "herd-session-2"),
        "the change dropped the replay of the session that had passed it"
    );
}

/// Two roots each change harness (opencode, then pi) while their tails
/// are held in a long stage, with the general pool busy. Those binds must
/// hand back the reserved bind workers rather than wait on them for the
/// actor, so a third root's ordinary rebind is still answered well inside
/// the daemon's 12 s relay limit while both tails are held.
#[test]
fn harness_changing_binds_on_held_roots_leave_the_bind_reserve_to_other_roots() {
    const ACK_BOUND: Duration = Duration::from_secs(3);
    let _git_env = crate::test_env::hermetic_git_env_guard();
    let executor = Arc::new(Executor::with_config(crate::executor::ExecutorConfig {
        pool_size: 4,
        read_cap: 2,
        actor_cap: 2,
        heavy_permits: 2,
        drr_quantum: 1,
    }));
    let unrelated = ConfiguredRoot::new(&executor);
    let mut held_a = HeldConfigureTail::start_on(Arc::clone(&executor), "process_flags");
    let mut held_b = HeldConfigureTail::start_on(Arc::clone(&executor), "process_flags");

    // Fill what is left of the general pool with long reads elsewhere.
    let busy_dir = tempfile::tempdir().unwrap();
    let busy_root = ProjectRootId::from_path(busy_dir.path()).unwrap();
    assert!(executor.register_actor(
        busy_root.clone(),
        Arc::new(crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            Config::default(),
        )),
    ));
    let (busy_started_tx, busy_started_rx) = crossbeam_channel::unbounded::<()>();
    let (release_busy_tx, release_busy_rx) = crossbeam_channel::unbounded::<()>();
    let busy = (0..2)
        .map(|index| {
            let started = busy_started_tx.clone();
            let release = release_busy_rx.clone();
            executor.submit_async(
                busy_root.clone(),
                Lane::PureRead,
                format!("busy-read-{index}"),
                Box::new(move |_| {
                    let _ = started.send(());
                    let _ = release.recv_timeout(Duration::from_secs(30));
                    Response::success("busy", json!({}))
                }),
            )
        })
        .collect::<Vec<_>>();
    for _ in 0..2 {
        busy_started_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("busy read occupies a general worker");
    }

    let pi_a = held_a.submit_bind(held_a.bind_request(1, "pi"));
    let pi_b = held_b.submit_bind(held_b.bind_request(1, "pi"));
    let queued_a = wait_for_bind_blockers(
        &executor,
        &held_a.root,
        "subc-bind-herd-1",
        Duration::from_secs(10),
        queued_for_exclusive_rerun,
    );
    let queued_b = wait_for_bind_blockers(
        &executor,
        &held_b.root,
        "subc-bind-herd-1",
        Duration::from_secs(10),
        queued_for_exclusive_rerun,
    );
    let idle_with_pi_binds_waiting = executor.idle_workers_for_test();

    let started = Instant::now();
    let mut rebind = unrelated.submit_bind(&executor, unrelated.bind_request(1, "opencode"));
    let rebind_response = loop {
        if let Ok(response) = rebind.try_recv() {
            break Some((response, started.elapsed()));
        }
        if started.elapsed() >= ACK_BOUND {
            break None;
        }
        std::thread::sleep(Duration::from_millis(2));
    };

    held_a.release_tail();
    held_b.release_tail();
    for _ in 0..busy.len() {
        let _ = release_busy_tx.send(());
    }
    for read in busy {
        let _ = read.blocking_recv();
    }
    let rebind_response = match rebind_response {
        Some(answered) => Some(answered),
        None => rebind
            .blocking_recv()
            .ok()
            .map(|response| (response, started.elapsed())),
    };
    for pi in [pi_a, pi_b] {
        let response = pi.blocking_recv().expect("pi bind completion");
        assert!(response.success, "{}", response.data);
    }

    let (response, latency) = rebind_response.expect("the unrelated rebind completes");
    assert!(response.success, "{}", response.data);
    assert!(
        latency < ACK_BOUND,
        "the unrelated rebind took {latency:?} while both pi binds waited \
         (idle workers {idle_with_pi_binds_waiting})"
    );
    assert!(queued_a.is_some(), "root A's pi bind waits in the queue");
    assert!(queued_b.is_some(), "root B's pi bind waits in the queue");
    assert_eq!(
        idle_with_pi_binds_waiting,
        2 + executor.provider_reserve_for_test(),
        "both bind workers and the unused metadata reservation are free while pi binds wait"
    );
}

/// Real configures on two roots, each with its real configure tail held in
/// the yielding drain: root B's equivalent rebind is answered beside its
/// tail, while root A's harness change is deferred, waits as a queued
/// exclusive writer, and runs again only once A's tail yields. Neither
/// bind's discarded or repeated work registers its session or queues
/// maintenance twice, and each bind is answered exactly once.
#[test]
fn real_configure_rerun_waits_for_the_yielding_tail_and_applies_effects_once() {
    let _git_env = crate::test_env::hermetic_git_env_guard();
    // Two tails hold two maintenance workers at once, so the pool must not
    // follow the host's core count: a 3-core CI runner gets a default pool
    // of 2 with one maintenance slot, and root B's tail would never start.
    let executor = Arc::new(Executor::with_config(crate::executor::ExecutorConfig {
        pool_size: 4,
        read_cap: 2,
        actor_cap: 2,
        heavy_permits: 2,
        drr_quantum: 1,
    }));
    let mut held_a = HeldConfigureTail::start_on(Arc::clone(&executor), "process_flags");
    let mut held_b = HeldConfigureTail::start_on(Arc::clone(&executor), "process_flags");
    let generation_a = held_a.ctx.configure_generation();

    let mut rebind_a = held_a.submit_bind(held_a.bind_request(1, "pi"));
    let mut rebind_b = held_b.submit_bind(held_b.bind_request(1, "opencode"));

    let deadline = Instant::now() + Duration::from_secs(15);
    let answered_b = loop {
        if let Ok(response) = rebind_b.try_recv() {
            break Some(response);
        }
        if Instant::now() >= deadline {
            break None;
        }
        std::thread::sleep(Duration::from_millis(2));
    };
    let queued_a = wait_for_bind_blockers(
        &executor,
        &held_a.root,
        "subc-bind-herd-1",
        Duration::from_secs(5),
        queued_for_exclusive_rerun,
    );
    let a_answered_while_held = rebind_a.try_recv().ok();
    let a_was_answered_while_held = a_answered_while_held.is_some();
    let a_effects_while_held =
        aft_engine::test_bridge::display_data::context::configure_bind_effects_for_test(
            &held_a.canonical_root,
            "herd-session-1",
        );
    let a_generation_while_held = held_a.ctx.configure_generation();

    // Let A's tail finish its held stage: it sees the queued writer and
    // yields, and the deferred bind then runs exclusively.
    let tail_a = {
        if let Some(release) = held_a.release.take() {
            let _ = release.send(());
        }
        held_a
            .tail
            .take()
            .expect("tail A")
            .blocking_recv()
            .expect("tail A completion")
    };
    let response_a = match a_answered_while_held {
        Some(response) => response,
        None => rebind_a.blocking_recv().expect("bind A completion"),
    };
    held_b.release_tail();

    assert!(
        !a_was_answered_while_held,
        "root A's harness change was answered while its tail held the root"
    );
    let queued_a = queued_a.expect("root A's bind waits as a queued exclusive writer");
    assert!(
        queued_a
            .configure_phase_timings
            .as_deref()
            .is_some_and(|phases| phases.contains("requeued_exclusive=")),
        "{:?}",
        queued_a.configure_phase_timings
    );
    assert_eq!(
        a_effects_while_held,
        (0, 0),
        "the deferred run changed nothing"
    );
    assert_eq!(a_generation_while_held, generation_a);
    assert_eq!(
        tail_a.data["requeue"], true,
        "tail A yielded to the waiting bind: {}",
        tail_a.data
    );
    assert!(response_a.success, "{}", response_a.data);
    assert!(held_a.ctx.configure_generation() > generation_a);
    let answered_b = answered_b.expect("root B's rebind is answered beside its tail");
    assert!(answered_b.success, "{}", answered_b.data);

    // Each completion is a oneshot that resolved above, so each bind got
    // exactly one terminal response.
    for held in [&held_a, &held_b] {
        assert_eq!(
            aft_engine::test_bridge::display_data::context::configure_bind_effects_for_test(
                &held.canonical_root,
                "herd-session-1"
            ),
            (1, 1),
            "one session registration and one maintenance job per bind"
        );
    }
}

/// A root whose routes all detached is quiesced, and a configure tail
/// that was already running cancels every configure job it finds queued
/// at its next unit. A rebind that arrives meanwhile must not be acked
/// beside that tail with its session's replay job queued underneath it:
/// the tail would cancel the job and forget the session after the ack.
#[test]
fn rebind_of_a_quiesced_root_keeps_its_session_despite_the_running_tail() {
    let mut fixture = HeldConfigureTail::start("process_flags");
    fixture.ctx.mark_subc_unbound();

    let request = fixture.bind_request(1, "opencode");
    let bind = fixture.submit_bind(request);
    let requeued = wait_for_bind_blockers(
        &fixture.executor,
        &fixture.root,
        "subc-bind-herd-1",
        Duration::from_secs(5),
        queued_for_exclusive_rerun,
    );
    fixture.release_tail();
    let response = bind.blocking_recv().expect("bind completion");
    // The module loop marks the root bound when it handles the ack, and
    // the tail it queues then drains what the bind left.
    fixture.ctx.mark_subc_bound();
    crate::commands::configure::drain_deferred_configure_maintenance(&fixture.ctx);

    assert!(response.success, "{}", response.data);
    assert!(
        fixture
            .ctx
            .has_configure_session_binding(&fixture.canonical_root, "herd-session-1"),
        "the rebound session kept its binding (requeued first: {})",
        requeued.is_some()
    );
    assert!(requeued.is_some(), "the rebind waited for exclusive use");
}

#[test]
#[ignore = "measurement: run with --ignored --nocapture"]
fn configure_tail_burst_measurement_capped() {
    measure_configure_tail_burst("capped", ConfigureTailLimits::PRODUCTION);
}

#[test]
#[ignore = "measurement: run with --ignored --nocapture"]
fn configure_tail_burst_measurement_uncapped() {
    measure_configure_tail_burst(
        "uncapped",
        ConfigureTailLimits {
            concurrency: usize::MAX,
            admissions_per_tick: usize::MAX,
        },
    );
}

/// Measure one limit pair, given as `AFT_TAIL_BURST_LIMITS=concurrency,per_tick`.
#[test]
#[ignore = "measurement: run with --ignored --nocapture"]
fn configure_tail_burst_measurement_from_env() {
    let limits = std::env::var("AFT_TAIL_BURST_LIMITS").expect("AFT_TAIL_BURST_LIMITS");
    let (concurrency, per_tick) = limits.split_once(',').expect("concurrency,per_tick");
    measure_configure_tail_burst(
        &limits,
        ConfigureTailLimits {
            concurrency: concurrency.trim().parse().unwrap(),
            admissions_per_tick: per_tick.trim().parse().unwrap(),
        },
    );
}

/// A commit changes files in `.git`, but not the repository's layout. The next
/// session that opens the project must use the remembered layout and not wait
/// for exclusive access behind a read that is still running.
#[test]
fn rebind_after_a_commit_is_answered_beside_a_held_read() {
    let _git_env = crate::test_env::hermetic_git_env_guard();
    let executor = Executor::new();
    let fixture = ConfiguredRoot::new(&executor);
    assert!(crate::git_test_support::git_command()
        .current_dir(fixture.dir.path())
        .args(["-c", "user.name=AFT Tests"])
        .args(["-c", "user.email=aft-tests@example.com"])
        .args(["commit", "--quiet", "--allow-empty", "-m", "next"])
        .status()
        .unwrap()
        .success());
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let read = executor.submit(
        fixture.root.clone(),
        Lane::PureRead,
        "held-read".into(),
        Box::new(move |_| {
            started_tx.send(()).unwrap();
            let _ = release_rx.recv();
            Response::success("held-read", json!({}))
        }),
    );
    started_rx.recv_timeout(Duration::from_secs(30)).unwrap();

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    // The production limit for a route bind, after which it is refused.
    let bind = fixture.submit_bind(&executor, fixture.bind_request(1, "opencode"));
    let bound =
        runtime.block_on(async { tokio::time::timeout(Duration::from_millis(10_500), bind).await });
    release_tx.send(()).unwrap();
    assert!(read.recv_timeout(Duration::from_secs(30)).unwrap().success);
    assert!(
        bound
            .expect("the rebind waited for the held read")
            .unwrap()
            .success
    );
}
