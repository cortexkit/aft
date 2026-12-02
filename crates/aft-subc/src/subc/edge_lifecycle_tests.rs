use super::*;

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
        Self::start_with_hooks(root, ctx, ack, dispatch, manage_settings, None).await
    }

    async fn start_with_hooks(
        root: &Path,
        ctx: &Arc<AppContext>,
        ack: Value,
        dispatch: DispatchFn,
        manage_settings: bool,
        hooks: Option<stall_watchdog::FrameLoopTestHooks>,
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
                runtime.block_on(run_module_loop_with_task_scopes(
                    read,
                    write,
                    &root.join("missing-subc.json"),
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
                ))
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
        let corr = u64::from(channel) + 100;
        let mut bind = serde_json::to_value(ModuleControlRequest::RouteBind {
            route_channel: channel,
            epoch: 1,
            target: RouteTarget::ToolProvider {
                module_id: "aft".into(),
            },
            identity: subc_protocol::BindIdentity::new("opencode", "edge-lifecycle"),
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
        self.join();
    }

    fn join(self) {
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

#[tokio::test]
async fn deferred_reply_on_full_writer_does_not_block_another_route() {
    assert_deferred_reply_survives_backpressure(false).await;
}

#[tokio::test]
async fn deferred_reply_already_queued_at_route_close_has_one_terminal() {
    assert_deferred_reply_survives_backpressure(true).await;
}

async fn assert_deferred_reply_survives_backpressure(close_route: bool) {
    let _serial = crate::tools_test_support::deferred_inspect_test_lock();
    let (_dir, root) = test_support::test_root("deferred-writer-backpressure");
    std::fs::write(root.as_path().join("README.md"), "# Fixture\n").unwrap();
    let ctx = test_support::test_ctx();
    let metrics = Arc::new(DispatchPathMetrics::new());
    let (writer_tx, mut writer_rx) = mpsc::unbounded_channel();
    let hooks = stall_watchdog::FrameLoopTestHooks {
        before_turn_work: None,
        metrics: metrics.clone(),
        config: None,
        before_speech_open: None,
        before_frame: Arc::new(|| {}),
        writer_setup: Some(Arc::new(move |writer| writer_tx.send(writer).unwrap())),
    };
    let mut daemon = Daemon::start_with_hooks(
        root.as_path(),
        &ctx,
        json!({}),
        |request, ctx| {
            if request.command == "read" {
                std::fs::write(
                    ctx.config()
                        .project_root
                        .as_ref()
                        .unwrap()
                        .join("dispatched"),
                    &request.id,
                )
                .unwrap();
                Response::success(request.id, json!({}))
            } else {
                dispatch(request, ctx)
            }
        },
        false,
        Some(hooks),
    )
    .await;
    daemon.bind(root.as_path(), 1).await;
    daemon.bind(root.as_path(), 2).await;

    let (started, release) =
        crate::tools_test_support::install_deferred_inspect_body_gate_for_request_for_test(
            "subc-1-10",
        );
    daemon
        .send(
            FrameType::Request,
            1,
            10,
            json!({"name":"inspect", "arguments":{"scope":"README.md", "sections":"diagnostics"}}),
        )
        .await;
    started
        .recv_timeout(Duration::from_secs(10))
        .expect("the inspect producer must defer before the writer fills");

    let writer = writer_rx.recv().await.unwrap();
    // Reserve all slots so a writer task cannot make room during the assertion.
    let held = writer.try_reserve_many(WRITER_QUEUE_CAPACITY).unwrap();
    let saturations = metrics.writer_saturation_count.load(Ordering::Relaxed);
    release.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while metrics.writer_saturation_count.load(Ordering::Relaxed) == saturations {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the resolved inspect must hit writer backpressure");

    if close_route {
        daemon.send(FrameType::Cancel, 1, 10, Value::Null).await;
        daemon.send(FrameType::Goodbye, 1, 0, Value::Null).await;
        // Pong has its own queue. Receiving it proves that Cancel and Goodbye
        // were handled without letting the claimed terminal enter the writer.
        daemon.send(FrameType::Ping, 0, 1000, Value::Null).await;
        let pong = daemon.recv().await;
        assert_eq!(pong.header.ty, FrameType::Pong);
        assert_eq!(pong.header.corr, 1000);
    } else {
        daemon
            .send(
                FrameType::Request,
                2,
                20,
                json!({"name":"read", "arguments":{"filePath":"README.md"}}),
            )
            .await;
        tokio::time::timeout(Duration::from_secs(5), async {
            while !root.as_path().join("dispatched").exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect(
            "another route must dispatch while the deferred reply is waiting on the full writer",
        );
    }
    assert_eq!(writer.capacity(), 0);

    drop(held);
    drop(writer);
    if close_route {
        daemon.send(FrameType::Goodbye, 0, 0, Value::Null).await;
        let kinds = tokio::time::timeout(Duration::from_secs(10), async {
            let mut kinds = Vec::new();
            while let Some(frame) = read_frame(&mut daemon.socket).await.unwrap() {
                if (frame.header.channel, frame.header.corr) == (1, 10) {
                    kinds.push(frame.header.ty);
                }
            }
            kinds
        })
        .await
        .expect("connection must flush queued terminals and close");
        daemon.join();
        assert_eq!(kinds, [FrameType::Response]);
        return;
    }
    let mut terminals = HashSet::new();
    while terminals.len() < 2 {
        let frame = daemon.recv().await;
        let request = (frame.header.channel, frame.header.corr);
        if matches!(request, (1, 10) | (2, 20)) {
            assert_eq!(frame.header.ty, FrameType::Response);
            assert!(terminals.insert(request), "duplicate terminal: {request:?}");
        }
    }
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
