use super::pong_priority_tests::{Gate, GatedWriter, ReleaseOnDrop};
use super::*;

struct EdgeGates {
    writer: Arc<Gate>,
    handoff: Arc<tool_provider::AdmissionHandoffGate>,
    hooks: stall_watchdog::FrameLoopTestHooks,
}

struct Daemon {
    socket: tokio::io::DuplexStream,
    module: std::thread::JoinHandle<Result<ModuleLoopExit, SubcError>>,
    executor: Arc<Executor>,
}

impl Daemon {
    async fn start(root: &Path, ctx: &Arc<AppContext>, ops: &[&str], dispatch: DispatchFn) -> Self {
        Self::start_with_ack(root, ctx, json!({"subc_ops": ops}), dispatch, false).await
    }

    async fn start_with_ack(
        root: &Path,
        ctx: &Arc<AppContext>,
        ack: Value,
        dispatch: DispatchFn,
        manage_settings: bool,
    ) -> Self {
        Self::start_inner(root, ctx, ack, dispatch, manage_settings, None).await
    }

    async fn start_inner(
        root: &Path,
        ctx: &Arc<AppContext>,
        ack: Value,
        dispatch: DispatchFn,
        manage_settings: bool,
        gates: Option<EdgeGates>,
    ) -> Self {
        let executor = Arc::new(Executor::new());
        assert!(executor.register_actor(ProjectRootId::from_path(root).unwrap(), ctx.clone()));
        let (socket, module) = tokio::io::duplex(128 * 1024);
        let root = root.to_owned();
        // The pre-registered actor keeps its fixture storage on bind. Startup
        // recovery must open that same database, not replace the App's handle.
        let storage = ctx.storage_dir();
        let app = ctx.app().clone();
        let startup_ctx = manage_settings.then(|| ctx.clone());
        let workers = executor.clone();
        let module = std::thread::Builder::new()
            .stack_size(MODULE_RUNTIME_STACK_BYTES)
            .spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                let (read, write) = tokio::io::split(module);
                let (writer_gate, handoff, hooks) = gates.map_or_else(
                    || (Arc::default(), None, None),
                    |gates| (gates.writer, Some(gates.handoff), Some(gates.hooks)),
                );
                let connection_path = root.join("missing-subc.json");
                let serving = run_module_loop_with_task_scopes(
                    read,
                    GatedWriter {
                        inner: write,
                        gate: writer_gate,
                    },
                    &connection_path,
                    app,
                    workers,
                    dispatch,
                    Some(test_support::bind_config_without_indexes(&root)),
                    false,
                    MAX_FRAME_BODY_LEN as usize,
                    None,
                    &storage,
                    startup_ctx,
                    QuiescedLsp::ReapInBackground,
                    None,
                    false,
                    None,
                    hooks,
                );
                if let Some(handoff) = handoff {
                    runtime.block_on(tool_provider::TEST_ADMISSION_HANDOFF.scope(handoff, serving))
                } else {
                    runtime.block_on(serving)
                }
            })
            .unwrap();
        let mut daemon = Self {
            socket,
            module,
            executor,
        };
        assert_eq!(daemon.recv().await.header.ty, FrameType::Hello);
        daemon.send(FrameType::HelloAck, 0, HELLO_CORR, ack).await;
        daemon
    }

    async fn send(&mut self, ty: FrameType, channel: u16, corr: u64, body: Value) {
        let epoch = u32::from(channel != 0);
        let body = if body.is_null() {
            Vec::new()
        } else {
            serde_json::to_vec(&body).unwrap()
        };
        let frame = Frame::build(ty, control_flags(), channel, epoch, corr, body).unwrap();
        write_frame(&mut self.socket, &frame).await.unwrap();
    }

    async fn recv(&mut self) -> Frame {
        tokio::time::timeout(Duration::from_secs(10), read_frame(&mut self.socket))
            .await
            .expect("daemon did not receive a frame")
            .unwrap()
            .unwrap()
    }

    async fn reply(&mut self, channel: u16, corr: u64) -> Frame {
        loop {
            let frame = self.recv().await;
            if frame.header.channel == channel && frame.header.corr == corr {
                return frame;
            }
        }
    }

    async fn bind(&mut self, root: &Path, channel: u16) {
        self.bind_with_role(root, channel, true).await;
    }

    async fn bind_with_role(&mut self, root: &Path, channel: u16, provider_v1: bool) {
        self.bind_session(root, channel, provider_v1, "edge-lifecycle")
            .await;
    }

    async fn bind_session(&mut self, root: &Path, channel: u16, provider_v1: bool, session: &str) {
        let corr = u64::from(channel) + 100;
        let mut bind = serde_json::to_value(ModuleControlRequest::RouteBind {
            route_channel: channel,
            epoch: 1,
            target: RouteTarget::ToolProvider {
                module_id: "aft".into(),
            },
            identity: subc_protocol::BindIdentity::new("opencode", session),
            principal: Some(Principal::Direct),
            consumer_capabilities: None,
            admission_facts: Default::default(),
            scope: None,
            role_versions: provider_v1
                .then(|| std::collections::BTreeMap::from([("tool-provider".into(), "v1".into())])),
            call_mode: None,
        })
        .unwrap();
        bind["identity"]["project_root"] = json!(root);
        self.send(FrameType::Request, 0, corr, bind).await;
        let ack = self.reply(0, corr).await;
        assert!(matches!(
            serde_json::from_slice(&ack.body).unwrap(),
            ModuleControlResponse::RouteBindAck {}
        ));
    }

    async fn finish(mut self) {
        self.send(FrameType::Goodbye, 0, 0, Value::Null).await;
        drop(self.socket);
        self.module.join().unwrap().unwrap();
        for (root, ctx) in self.executor.actor_entries() {
            ctx.bash_background().shutdown();
            ctx.clear_db();
            self.executor.remove_actor(&root);
        }
    }
}

async fn hold_lane(
    executor: &Executor,
    root: &ProjectRootId,
    lane: Lane,
) -> std::sync::mpsc::Sender<()> {
    let (entered, ready) = oneshot::channel();
    let (release, held) = std::sync::mpsc::channel();
    drop(executor.submit_async(
        root.clone(),
        lane,
        "hold-edge-lane".into(),
        Box::new(move |_| {
            let _ = entered.send(());
            let _ = held.recv_timeout(Duration::from_secs(20));
            Response::success("hold-edge-lane", json!({}))
        }),
    ));
    ready.await.unwrap();
    release
}

fn dispatch(request: RawRequest, ctx: &AppContext) -> Response {
    match request.command.as_str() {
        "configure" => crate::commands::configure::handle_configure(&request, ctx),
        "bash" => crate::commands::bash::handle(&request, ctx),
        _ => panic!("unexpected tool dispatch: {}", request.command),
    }
}

async fn stop_ledger_fixture(
    root: &ProjectRootId,
    ctx: &Arc<AppContext>,
    recorded_result: bool,
) -> (Daemon, Arc<tool_provider::AdmissionHandoffGate>) {
    let handoff = Arc::new(tool_provider::AdmissionHandoffGate {
        recorded_result,
        ..Default::default()
    });
    let mut daemon = Daemon::start_inner(
        root.as_path(),
        ctx,
        json!({}),
        |request, ctx| {
            if request.command == "read" {
                Response::success(request.id, json!({"content":"retained result"}))
            } else {
                dispatch(request, ctx)
            }
        },
        false,
        Some(EdgeGates {
            writer: Arc::default(),
            handoff: handoff.clone(),
            hooks: stall_watchdog::FrameLoopTestHooks {
                before_turn_work: None,
                metrics: Arc::new(DispatchPathMetrics::new()),
                config: None,
                before_speech_open: None,
                before_frame: Arc::new(|| {}),
                writer_setup: None,
            },
        }),
    )
    .await;
    daemon
        .bind_session(root.as_path(), 1, true, "ledger-owner")
        .await;
    ctx.wait_for_database_settled(Instant::now() + Duration::from_secs(10))
        .await;
    (daemon, handoff)
}

fn stop_request(id: &str) -> Value {
    json!({"name":"tool.stop_session", "arguments":{"request_id":id}})
}

#[tokio::test]
async fn stop_session_distinct_ids_do_not_both_claim_one_ledger_wait() {
    let (_dir, root) = test_support::test_root("stop-ledger-once");
    let ctx = test_support::test_ctx();
    let (mut daemon, handoff) = stop_ledger_fixture(&root, &ctx, false).await;
    daemon
        .send(
            FrameType::Request,
            1,
            10,
            json!({"name":"read", "arguments":{"path":"README.md"}, "call_key":"one-wait"}),
        )
        .await;
    tokio::time::timeout(Duration::from_secs(5), handoff.entered.notified())
        .await
        .unwrap();
    daemon
        .send(FrameType::Request, 1, 11, stop_request("first"))
        .await;
    let first = serde_json::from_slice::<Value>(&daemon.reply(1, 11).await.body).unwrap();
    daemon
        .send(FrameType::Request, 1, 12, stop_request("second"))
        .await;
    let second = serde_json::from_slice::<Value>(&daemon.reply(1, 12).await.body).unwrap();
    handoff.release.notify_one();
    assert_eq!(first["items"][0]["outcome"], "stopped", "{first}");
    assert_eq!(
        second["items"],
        json!([]),
        "a different request must not claim that wait again"
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&daemon.reply(1, 10).await.body).unwrap()["code"],
        "cancelled"
    );
    daemon.finish().await;
}

#[tokio::test]
async fn stop_session_preserves_a_recorded_result_already_waiting_for_delivery() {
    let (_dir, root) = test_support::test_root("stop-settled-attachment");
    let ctx = test_support::test_ctx();
    let (mut daemon, handoff) = stop_ledger_fixture(&root, &ctx, true).await;
    let read = json!({"name":"read", "arguments":{"path":"README.md"}, "call_key":"recorded"});
    daemon.send(FrameType::Request, 1, 10, read.clone()).await;
    let original = daemon.reply(1, 10).await;
    assert_eq!(original.header.ty, FrameType::Response);
    daemon.send(FrameType::Request, 1, 11, read).await;
    tokio::time::timeout(Duration::from_secs(5), handoff.entered.notified())
        .await
        .unwrap();
    daemon
        .send(FrameType::Request, 1, 12, stop_request("at-replay"))
        .await;
    daemon.send(FrameType::Ping, 0, 99, Value::Null).await;
    let mut stopped = None;
    loop {
        let frame = daemon.recv().await;
        if (frame.header.channel, frame.header.corr) == (1, 12) {
            stopped = Some(frame);
        } else if frame.header.ty == FrameType::Pong && frame.header.corr == 99 {
            break;
        }
    }
    handoff.release.notify_one();
    let mut replay = None;
    while stopped.is_none() || replay.is_none() {
        let frame = daemon.recv().await;
        match (frame.header.channel, frame.header.corr) {
            (1, 12) => stopped = Some(frame),
            (1, 11) => replay = Some(frame),
            _ => {}
        }
    }
    let replay = replay.unwrap();
    assert_eq!(
        (replay.header.ty, replay.body),
        (original.header.ty, original.body)
    );
    let receipt: Value = serde_json::from_slice(&stopped.unwrap().body).unwrap();
    assert!(
        !receipt["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["outcome"] == "stopped"),
        "{receipt}"
    );
    daemon.finish().await;
}

#[tokio::test]
async fn stop_session_ledger_ready_cancel_does_not_block_another_route() {
    let (_dir, root) = test_support::test_root("stop-ledger-ready-full-writer");
    let ctx = test_support::test_ctx();
    let writer_gate = Arc::new(Gate::default());
    let _release = ReleaseOnDrop(writer_gate.clone());
    let handoff = Arc::new(tool_provider::AdmissionHandoffGate::default());
    let metrics = Arc::new(DispatchPathMetrics::new());
    let (setup_tx, mut setup_rx) = mpsc::unbounded_channel();
    let (received_tx, mut received) = mpsc::unbounded_channel();
    let hooks = stall_watchdog::FrameLoopTestHooks {
        before_turn_work: None,
        metrics: metrics.clone(),
        config: None,
        before_speech_open: None,
        before_frame: Arc::new(move || {
            let _ = received_tx.send(());
        }),
        writer_setup: Some(Arc::new(move |writer| {
            setup_tx.send(writer).unwrap();
        })),
    };
    let mut daemon = Daemon::start_inner(
        root.as_path(),
        &ctx,
        json!({}),
        |request, ctx| {
            if request.command != "glob" {
                return dispatch(request, ctx);
            }
            let project = ctx.config().project_root.clone().unwrap();
            std::fs::write(project.join("other-route-served"), b"yes").unwrap();
            Response::success(request.id, json!({}))
        },
        false,
        Some(EdgeGates {
            writer: writer_gate.clone(),
            handoff: handoff.clone(),
            hooks,
        }),
    )
    .await;
    let writer = setup_rx.recv().await.unwrap();
    daemon
        .bind_session(root.as_path(), 1, true, "stop-owner")
        .await;
    daemon
        .bind_session(root.as_path(), 2, true, "other-route")
        .await;
    ctx.wait_for_database_settled(Instant::now() + Duration::from_secs(10))
        .await;
    daemon
        .send(
            FrameType::Request,
            1,
            10,
            json!({"name":"read", "arguments":{"path":"README.md"}, "call_key":"handoff"}),
        )
        .await;
    tokio::time::timeout(Duration::from_secs(5), handoff.entered.notified())
        .await
        .expect("keyed call was admitted and held before handoff");

    writer_gate.blocked.store(true, Ordering::SeqCst);
    for index in 0..(2 * WRITER_QUEUE_CAPACITY + 2) {
        let frame = Frame::build(
            FrameType::Response,
            control_flags(),
            0,
            0,
            2000 + index as u64,
            Vec::new(),
        )
        .unwrap();
        match tokio::time::timeout(
            Duration::from_millis(200),
            send_reliable_writer_frame(&writer, &metrics, frame, "bulk fixture"),
        )
        .await
        {
            Ok(sent) => sent.unwrap(),
            Err(_) => break,
        }
        if index == 0 {
            writer_gate.entered.notified().await;
        }
    }
    assert_eq!(writer.capacity(), 0);
    let depth = metrics.writer_queued.load(Ordering::Relaxed);
    daemon
        .send(
            FrameType::Request,
            1,
            11,
            json!({"name":"tool.stop_session", "arguments":{"request_id":"at-handoff"}}),
        )
        .await;
    daemon.send(FrameType::Ping, 0, 99, Value::Null).await;
    tokio::time::timeout(Duration::from_secs(5), async {
        while metrics.writer_queued.load(Ordering::Relaxed) == depth {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the Pong lane proves stop ran before releasing the handoff");
    while received.try_recv().is_ok() {}
    handoff.release.notify_one();
    tokio::time::timeout(Duration::from_secs(5), received.recv())
        .await
        .expect("the cancelled ledger frame reached the loop")
        .unwrap();
    daemon
        .send(
            FrameType::Request,
            2,
            20,
            json!({"name":"glob", "arguments":{"pattern":"*"}}),
        )
        .await;
    let serviced = tokio::time::timeout(Duration::from_secs(2), async {
        while !root.as_path().join("other-route-served").exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    assert!(
        serviced.is_ok(),
        "a cancelled ledger handoff cannot block another route on writer capacity"
    );
    assert_eq!(writer.capacity(), 0);
    writer_gate.release();
    let mut replies = HashMap::new();
    while replies.len() < 3 {
        let frame = daemon.recv().await;
        if matches!(
            (frame.header.channel, frame.header.corr),
            (1, 10) | (1, 11) | (2, 20)
        ) {
            assert!(replies.insert(frame.header.corr, frame).is_none());
        }
    }
    assert_eq!(replies[&10].header.ty, FrameType::Error);
    assert_eq!(
        serde_json::from_slice::<Value>(&replies[&10].body).unwrap()["code"],
        "cancelled"
    );
    assert_eq!(replies[&11].header.ty, FrameType::Response);
    assert_eq!(replies[&20].header.ty, FrameType::Response);
    drop(writer);
    daemon.finish().await;
}

#[tokio::test]
async fn fleet_health_names_missing_daemon_settings_capability() {
    let (_dir, root) = test_support::test_root("fleet-health-missing-capability");
    let ctx = test_support::test_ctx();
    let mut daemon = Daemon::start_with_ack(
        root.as_path(),
        &ctx,
        json!({
            "negotiated_ver": PROTOCOL_VERSION,
            "subc_ops": ["catalog.update", "scope.watch", "scope.describe"],
            "subc_capabilities": [],
        }),
        dispatch,
        true,
    )
    .await;
    daemon
        .send(
            FrameType::Request,
            0,
            1001,
            json!(ModuleControlRequest::HealthCheck {}),
        )
        .await;
    let frame = daemon.reply(0, 1001).await;
    daemon.finish().await;

    assert_eq!(frame.header.ty, FrameType::Response);
    let report = serde_json::from_slice::<ModuleControlResponse>(&frame.body)
        .unwrap()
        .health_report()
        .unwrap();
    assert!(
        report
            .detail
            .as_deref()
            .unwrap_or("")
            .contains("config.gate"),
        "health did not name the missing capability: {report:?}"
    );
    assert_eq!(report.status, HealthStatus::Degraded);
}

#[tokio::test]
async fn route_close_retires_admission_before_dispatch() {
    let (_dir, root) = test_support::test_root("close-ledger-admission");
    let ctx = test_support::test_ctx();
    let mut daemon = Daemon::start(root.as_path(), &ctx, &[], dispatch).await;
    daemon.bind(root.as_path(), 1).await;
    daemon.bind(root.as_path(), 2).await;
    ctx.wait_for_database_settled(Instant::now() + Duration::from_secs(10))
        .await;
    let db = ctx
        .db()
        .expect("both binds must share the configured ledger");
    let release = hold_lane(&daemon.executor, &root, Lane::CallLedger).await;
    let call = json!({"name":"read", "arguments":{"path":"README.md"}, "call_key":"same-read"});
    daemon.send(FrameType::Request, 1, 10, call.clone()).await;
    let executor = daemon.executor.clone();
    tokio::select! {
        early = daemon.reply(1, 10) => panic!("unexpected early admission reply: {:?} {}", early.header.ty, String::from_utf8_lossy(&early.body)),
        queued = tokio::time::timeout(Duration::from_secs(5), async {
            while executor.queued_lane_for_test(&root, "ledger-1-10") != Some(Lane::CallLedger) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }) => queued.expect("keyed admission never reached the held ledger lane"),
    }
    daemon.send(FrameType::Goodbye, 1, 0, Value::Null).await;
    daemon.send(FrameType::Ping, 0, 1010, Value::Null).await;
    let mut released = 0;
    loop {
        let frame = daemon.recv().await;
        if frame.header.channel == 1 && frame.header.corr == 10 {
            assert_eq!(frame.header.ty, FrameType::Error);
            assert_eq!(
                serde_json::from_slice::<Value>(&frame.body).unwrap()["code"],
                "route_released"
            );
            released += 1;
        }
        if frame.header.ty == FrameType::Pong && frame.header.corr == 1010 {
            break;
        }
    }
    daemon.send(FrameType::Request, 2, 20, call).await;
    release.send(()).unwrap();
    let repeat = loop {
        let frame = daemon.recv().await;
        if frame.header.channel == 1 && frame.header.corr == 10 {
            assert_eq!(frame.header.ty, FrameType::Error);
            assert_eq!(
                serde_json::from_slice::<Value>(&frame.body).unwrap()["code"],
                "route_released"
            );
            released += 1;
        }
        if frame.header.channel == 2 && frame.header.corr == 20 {
            break frame;
        }
    };
    assert_eq!(repeat.header.ty, FrameType::Error);
    assert_eq!(
        serde_json::from_slice::<Value>(&repeat.body).unwrap()["code"],
        "not_started"
    );
    let conn = db.lock().unwrap();
    let (state, outcome): (String, String) = conn
        .query_row(
            "SELECT state,outcome FROM call_ledger WHERE call_key='same-read'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    drop(conn);
    assert_eq!(
        (state.as_str(), outcome.as_str()),
        ("Settled", "not_started")
    );
    let extra = tokio::time::timeout(Duration::from_millis(150), async {
        loop {
            let frame = daemon.recv().await;
            if frame.header.channel == 1 && frame.header.corr == 10 {
                assert_eq!(
                    serde_json::from_slice::<Value>(&frame.body).unwrap()["code"],
                    "route_released"
                );
                released += 1;
            }
            if frame.header.channel == 2 && frame.header.corr == 20 {
                break;
            }
        }
    })
    .await;
    assert!(extra.is_err(), "repeat received a second terminal");
    assert_eq!(
        released, 1,
        "the closed route must receive exactly one terminal"
    );
    daemon.finish().await;
}

#[cfg(unix)]
#[tokio::test]
async fn retired_shell_does_not_block_pong_or_unrelated_bind() {
    let (project, root) = test_support::test_root("retired-shell");
    let (other, _) = test_support::test_root("unrelated-bind");
    let ctx = test_support::test_ctx();
    let mut daemon = Daemon::start(root.as_path(), &ctx, &[], dispatch).await;
    daemon.bind(root.as_path(), 1).await;
    daemon.bind(root.as_path(), 2).await;
    ctx.wait_for_database_settled(Instant::now() + Duration::from_secs(10))
        .await;
    assert!(
        ctx.db().is_some(),
        "the foreground shell needs the configured ledger"
    );
    let started = project.path().join("started");
    let stop = project.path().join("stop");
    daemon.send(FrameType::Request, 1, 10, json!({
         "name":"bash", "call_key":"detaching-shell", "arguments":{
             "description":"Wait for the background fixture",
            "command":format!("printf x > '{}'; for i in $(seq 1 200); do [ -e '{}' ] && break; sleep 0.05; done", started.display(), stop.display()),
        },
    })).await;
    tokio::time::timeout(Duration::from_secs(5), async {
        while !started.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("foreground keyed shell did not start");
    let release = hold_lane(&daemon.executor, &root, Lane::PureRead).await;
    daemon.send(FrameType::Goodbye, 1, 0, Value::Null).await;
    daemon.send(FrameType::Ping, 0, 1010, Value::Null).await;
    let edge_replies = tokio::time::timeout(Duration::from_secs(30), async {
        assert_eq!(daemon.reply(0, 1010).await.header.ty, FrameType::Pong);
        daemon.bind(other.path(), 3).await;
    })
    .await;
    release.send(()).unwrap();
    std::fs::write(stop, b"done").unwrap();
    daemon.finish().await;
    edge_replies.expect("root A's epoch reader must not delay the Pong or root B's bind");
}

#[tokio::test]
async fn cancel_of_unrelated_corr_keeps_bg_events_stream_open() {
    let (_dir, root) = test_support::test_root("bg-events-cancel-correlation");
    let ctx = test_support::test_ctx();
    let mut daemon = Daemon::start(root.as_path(), &ctx, &[], dispatch).await;
    daemon.bind_with_role(root.as_path(), 1, false).await;
    daemon.bind_with_role(root.as_path(), 2, false).await;
    ctx.wait_for_database_settled(Instant::now() + Duration::from_secs(10))
        .await;
    // A second subscribe must end the first. This proves installation rather
    // than treating the lack of a StreamEnd as proof of a working subscription.
    daemon
        .send(FrameType::Request, 1, 9, json!({"op":"bg_events"}))
        .await;
    daemon
        .send(FrameType::Request, 1, 10, json!({"op":"bg_events"}))
        .await;
    loop {
        let frame = daemon.reply(1, 9).await;
        if frame.header.ty == FrameType::StreamEnd {
            break;
        }
        assert_eq!(frame.header.ty, FrameType::StreamData);
    }
    daemon
        .send(FrameType::Request, 2, 20, json!({"op":"bg_events"}))
        .await;
    daemon.send(FrameType::Cancel, 1, 11, Value::Null).await;
    // Route 2's replacement end comes after the Cancel and anything it sent
    // to the same reliable writer queue. Pong could overtake an already
    // queued end because it uses a separate priority queue.
    daemon
        .send(FrameType::Request, 2, 21, json!({"op":"bg_events"}))
        .await;
    loop {
        let frame = daemon.recv().await;
        match (frame.header.channel, frame.header.corr) {
            (1, 10) => assert_eq!(
                frame.header.ty,
                FrameType::StreamData,
                "a Cancel for another correlation must not end the stream"
            ),
            (2, 20) if frame.header.ty == FrameType::StreamEnd => break,
            (2, 20) => assert_eq!(frame.header.ty, FrameType::StreamData),
            _ => {}
        }
    }
    daemon.send(FrameType::Cancel, 1, 10, Value::Null).await;
    loop {
        let frame = daemon.reply(1, 10).await;
        if frame.header.ty == FrameType::StreamEnd {
            break;
        }
        assert_eq!(frame.header.ty, FrameType::StreamData);
    }
    daemon.finish().await;
}
