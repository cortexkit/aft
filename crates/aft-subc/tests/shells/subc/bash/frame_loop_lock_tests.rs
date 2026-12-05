use super::*;
#[cfg(not(target_os = "linux"))]
use aft_engine::test_bridge::bash_remote::BgTaskRegistryTestExt as _;

#[tokio::test]
async fn module_drain_keeps_live_capture_when_stale_replay_loses_registration() {
    let (dir, registry, task) =
            aft_engine::test_bridge::bash_remote::remote_support::captured_task_after_losing_replay_for_test();
    let root = ProjectRootId::from_path(dir.path()).unwrap();
    let cached = registry.drain_reply_cache(&task.task_id(), &task.session_id());
    let metrics = DispatchPathMetrics::new();
    let route = RouteChannel {
        channel: 1,
        epoch: 1,
    };
    metrics.held_bash_calls.insert(route, 1);
    metrics
        .held_bash_calls
        .set_phase(route, 1, drain::BashHoldPhase::Wait);
    metrics.held_bash_calls.set_detach_target(
        route,
        1,
        drain::BashDetachTarget {
            reply_cache: cached.clone(),
            run_scoped: true,
            task_id: task.task_id().to_owned(),
            session_id: task.session_id().to_owned(),
            wait_mode: false,
            worker_session: false,
            server_completion: false,
            late_results: false,
            registry: registry.clone(),
            request_id: "losing-replay".into(),
            ver: PROTOCOL_VERSION,
            flags: Flags::new(false, Priority::Passive, false),
            format_context: Default::default(),
        },
    );
    let routes = HashMap::from([(
        route,
        super::super::test_support::route_identity(&root, &task.session_id()),
    )]);
    let (writer_tx, mut writer_rx) = mpsc::channel::<WriterFrame>(4);
    let state = task.test_state().lock().unwrap();
    assert!(state.metadata().remote.as_ref().unwrap().accepted);
    let no_task_locks = aft_engine::test_bridge::bash_remote::bash_background::registry::forbid_task_state_locks_for_test();
    let reply = answer_held_bash_calls_from_module_loop(&writer_tx, &routes, &metrics, true);
    tokio::pin!(reply);
    let answered = std::future::poll_fn(|cx| {
        std::task::Poll::Ready(std::future::Future::poll(reply.as_mut(), cx))
    })
    .await;
    assert!(
        matches!(answered, std::task::Poll::Ready(Ok(1))),
        "drain must not wait on task state: {answered:?}"
    );
    let frame = writer_rx.try_recv().expect("drain frame").frame;
    let body: Value = serde_json::from_slice(&frame.body).unwrap();
    assert_eq!(
        body["structuredContent"]["status"], "running",
        "losing replay rewound capture: {body}"
    );
    assert!(
        !body.to_string().contains(REMOTE_INPUT_CAPTURE_WARNING),
        "{body}"
    );
    assert!(
        !body.to_string().contains("stale pre-capture replay"),
        "{body}"
    );
    let published = cached.snapshot();
    assert_eq!(published.inputs_captured, Some(true));
    assert_eq!(
        published.execution_note.as_deref(),
        Some("live input capture recorded")
    );
    assert_eq!(published.deadline.unwrap().0.limit_ms, 60_000);
    drop(no_task_locks);
    drop(state);
}

#[tokio::test]
async fn module_drain_reports_uncaptured_terminal_before_output_rendering() {
    for refused in [true, false] {
        let fixture = aft_engine::test_bridge::bash_remote::remote_support::uncaptured_terminal_before_render_for_test(refused);
        let root = ProjectRootId::from_path(fixture.dir().path()).unwrap();
        let task = &fixture.task();
        let cached = fixture
            .registry()
            .drain_reply_cache(&task.task_id(), &task.session_id());
        let published = cached.snapshot();
        assert_eq!(published.inputs_captured, Some(false));
        assert!(
            published
                .uncaptured_terminal_facts
                .as_ref()
                .is_some_and(
                    |snapshot| snapshot.info.status == crate::bash_background::BgTaskStatus::Failed
                ),
            "finished facts must accompany terminal metadata"
        );
        assert!(
            published.uncaptured_terminal.is_none(),
            "the terminal renderer must still be gated"
        );
        let metrics = DispatchPathMetrics::new();
        let route = RouteChannel {
            channel: 1,
            epoch: 1,
        };
        metrics.held_bash_calls.insert(route, 1);
        metrics
            .held_bash_calls
            .set_phase(route, 1, drain::BashHoldPhase::Wait);
        metrics.held_bash_calls.set_detach_target(
            route,
            1,
            drain::BashDetachTarget {
                reply_cache: cached,
                run_scoped: true,
                task_id: task.task_id().to_owned(),
                session_id: task.session_id().to_owned(),
                wait_mode: false,
                worker_session: false,
                server_completion: false,
                late_results: false,
                registry: fixture.registry().clone(),
                request_id: "terminal-before-render".into(),
                ver: PROTOCOL_VERSION,
                flags: Flags::new(false, Priority::Passive, false),
                format_context: Default::default(),
            },
        );
        let routes = HashMap::from([(
            route,
            super::super::test_support::route_identity(&root, &task.session_id()),
        )]);
        let (writer_tx, mut writer_rx) = mpsc::channel::<WriterFrame>(4);
        let state = task.test_state().lock().unwrap();
        assert!(state.metadata().status.is_terminal());
        let no_task_locks =
                aft_engine::test_bridge::bash_remote::bash_background::registry::forbid_task_state_locks_for_test();
        let reply = answer_held_bash_calls_from_module_loop(&writer_tx, &routes, &metrics, true);
        tokio::pin!(reply);
        let answered = std::future::poll_fn(|cx| {
            std::task::Poll::Ready(std::future::Future::poll(reply.as_mut(), cx))
        })
        .await;
        assert!(
            matches!(answered, std::task::Poll::Ready(Ok(1))),
            "drain must not wait for rendering: {answered:?}"
        );
        let frame = writer_rx.try_recv().expect("terminal drain frame").frame;
        let body: Value = serde_json::from_slice(&frame.body).unwrap();
        assert_eq!(
            body["structuredContent"]["status"], "failed",
            "refused={refused}: {body}"
        );
        assert_eq!(
            body["structuredContent"]["exit_code"],
            if refused { Value::Null } else { json!(137) }
        );
        assert!(
            !body.to_string().contains(REMOTE_INPUT_CAPTURE_WARNING),
            "{body}"
        );
        assert!(
            !body
                .to_string()
                .contains("Detached because AFT is restarting"),
            "{body}"
        );
        if refused {
            assert_eq!(body["structuredContent"]["success"], false, "{body}");
            assert_eq!(
                body["structuredContent"]["code"], "remote_unavailable",
                "{body}"
            );
            assert!(body.to_string().contains("unreachable"), "{body}");
        } else {
            assert!(body.to_string().contains("remote signal 9"), "{body}");
        }
        drop(no_task_locks);
        drop(state);
    }
}

#[tokio::test]
async fn due_remote_handback_check_never_locks_task_state_on_frame_loop() {
    let (_dir, ctx, task) = crate::tools_test_support::wait_fixture(None);
    let root = ProjectRootId::from_path(_dir.path()).unwrap();
    let executor = Arc::new(Executor::with_config(crate::executor::ExecutorConfig {
        pool_size: 2,
        read_cap: 1,
        actor_cap: 1,
        heavy_permits: 1,
        drr_quantum: 1,
    }));
    executor.register_actor(root.clone(), Arc::new(ctx));
    let metrics = Arc::new(DispatchPathMetrics::new());
    let (completion_tx, mut completion_rx) = mpsc::channel(4);
    let (poll_touch_tx, _poll_touch_rx) = mpsc::channel(4);
    let _no_task_locks = aft_engine::test_bridge::bash_remote::bash_background::registry::forbid_task_state_locks_for_test();
    // A local task still has to be classified when the remote hand-back
    // deadline is due. That classification must stay on a worker thread.
    tokio::time::timeout(
        Duration::from_secs(60),
        run_deferred_bash_wait(
            executor,
            completion_tx,
            poll_touch_tx,
            metrics,
            RouteChannel {
                channel: 1,
                epoch: 1,
            },
            1,
            Flags::new(false, Priority::Passive, false),
            PROTOCOL_VERSION,
            root,
            "remote-handback-lock".into(),
            task.task_id().to_owned(),
            task.session_id().to_owned(),
            Some(_dir.path().into()),
            _dir.path().into(),
            Instant::now(),
            false,
            None,
            1,
            false,
            false,
            None,
            Some((Instant::now(), 0)),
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
            Arc::new(drain::BashCallClaim::default()),
            None,
            false,
            crate::blocking_wait::ReplyBudget::new(Instant::now(), None),
        ),
    )
    .await
    .expect("deferred wait hung");
    let completion = completion_rx.recv().await.unwrap();
    let response = completion.result.unwrap().response;
    assert!(response.success, "{response:?}");
    assert_eq!(response.data["task_id"], task.task_id());
    assert_eq!(response.data["status"], "running");
}

#[tokio::test]
async fn module_drain_reply_never_locks_task_state_on_frame_loop() {
    let (_dir, ctx, task) = crate::tools_test_support::wait_fixture(None);
    let root = ProjectRootId::from_path(_dir.path()).unwrap();
    let metrics = DispatchPathMetrics::new();
    let route = RouteChannel {
        channel: 1,
        epoch: 1,
    };
    let claim = metrics.held_bash_calls.insert(route, 1);
    metrics
        .held_bash_calls
        .set_phase(route, 1, drain::BashHoldPhase::Wait);
    metrics.held_bash_calls.set_detach_target(
        route,
        1,
        drain::BashDetachTarget {
            reply_cache: ctx
                .bash_background()
                .drain_reply_cache(&task.task_id(), &task.session_id()),
            run_scoped: true,
            task_id: task.task_id().to_owned(),
            session_id: task.session_id().to_owned(),
            wait_mode: false,
            worker_session: false,
            server_completion: false,
            late_results: false,
            registry: ctx.bash_background().clone(),
            request_id: "drain-lock".into(),
            ver: PROTOCOL_VERSION,
            flags: Flags::new(false, Priority::Passive, false),
            format_context: crate::subc_format::FormatContext::default(),
        },
    );
    let routes = HashMap::from([(
        route,
        super::super::test_support::route_identity(&root, &task.session_id()),
    )]);
    let (writer_tx, mut writer_rx) = mpsc::channel::<WriterFrame>(4);
    let registry = ctx.bash_background();
    let initial_note = crate::commands::bash_orchestrate::kill_deadline_note(
        registry,
        &task.task_id(),
        &task.session_id(),
        false,
    );
    // Renew after registering the detach target: drain must see the new
    // deadline even when the update did not need a durable metadata write.
    registry
        .renew_hard_kill(
            &task.task_id(),
            &task.session_id(),
            Duration::from_secs(3600),
        )
        .unwrap();
    registry
        .renew_hard_kill(
            &task.task_id(),
            &task.session_id(),
            Duration::from_secs(3601),
        )
        .unwrap();
    let expected = stateful_module_drain_reply_for_test(
        registry,
        &task.task_id(),
        &task.session_id(),
        "drain-lock",
        false,
        false,
    );
    assert_ne!(
        initial_note,
        crate::commands::bash_orchestrate::kill_deadline_note(
            registry,
            &task.task_id(),
            &task.session_id(),
            false
        )
    );
    let _state = task.test_state().lock().unwrap();
    let _no_task_locks = aft_engine::test_bridge::bash_remote::bash_background::registry::forbid_task_state_locks_for_test();
    // The frame loop awaits this function directly. It must be ready even
    // while task state is unavailable, not merely offload a blocking read
    // and leave the module loop waiting for that worker.
    let reply = answer_held_bash_calls_from_module_loop(&writer_tx, &routes, &metrics, true);
    tokio::pin!(reply);
    let answered = std::future::poll_fn(|cx| {
        std::task::Poll::Ready(std::future::Future::poll(reply.as_mut(), cx))
    })
    .await;
    assert!(
        matches!(answered, std::task::Poll::Ready(Ok(1))),
        "drain reply waited on task state: {answered:?}"
    );
    let frame = writer_rx.recv().await.unwrap().frame;
    let body: Value = serde_json::from_slice(&frame.body).unwrap();
    assert_eq!(body["structuredContent"]["task_id"], task.task_id());
    assert_eq!(body["structuredContent"]["status"], "running");
    assert_eq!(
        body["structuredContent"]["output"], expected.data["output"],
        "drain must preserve the state-reading reply byte for byte"
    );
    assert_eq!(
        body["content"][0]["text"],
        bash_result_from_response(expected, &Default::default()).text
    );
    assert!(claim.claimed_by_module_loop());
    assert!(writer_rx.try_recv().is_err(), "exactly one reply");
}
