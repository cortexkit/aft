use super::pong_priority_tests::{Gate, GatedWriter, ReleaseOnDrop};
use super::*;

#[path = "edge_deferred_reply_tests.rs"]
mod edge_deferred_reply_tests;

struct EdgeGates {
    writer: Arc<Gate>,
    handoff: Arc<tool_provider::AdmissionHandoffGate>,
    hooks: stall_watchdog::FrameLoopTestHooks,
}

struct Daemon {
    socket: tokio::io::DuplexStream,
    module: std::thread::JoinHandle<Result<ModuleLoopExit, SubcError>>,
    executor: Arc<Executor>,
    metrics: Arc<DispatchPathMetrics>,
    /// Declared by every route bound after this is set.
    consumer_capabilities: Option<Vec<String>>,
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
        Self::start_inner(root, ctx, ack, dispatch, manage_settings, None, None).await
    }

    async fn start_inner(
        root: &Path,
        ctx: &Arc<AppContext>,
        ack: Value,
        dispatch: DispatchFn,
        manage_settings: bool,
        gates: Option<EdgeGates>,
        hooks: Option<stall_watchdog::FrameLoopTestHooks>,
    ) -> Self {
        // A fixed size, so a held read leaves room for others on a small host.
        let executor = Arc::new(Executor::with_config(crate::executor::ExecutorConfig {
            pool_size: 6,
            read_cap: 4,
            actor_cap: 4,
            heavy_permits: 2,
            drr_quantum: 1,
        }));
        assert!(executor.register_actor(ProjectRootId::from_path(root).unwrap(), ctx.clone()));
        let (socket, module) = tokio::io::duplex(128 * 1024);
        let root = root.to_owned();
        // The pre-registered actor keeps its fixture storage on bind. Startup
        // recovery must open that same database, not replace the App's handle.
        let storage = ctx.storage_dir();
        let app = ctx.app().clone();
        let startup_ctx = manage_settings.then(|| ctx.clone());
        let workers = executor.clone();
        let metrics = Arc::new(DispatchPathMetrics::new());
        let module_metrics = Arc::clone(&metrics);
        let module = std::thread::Builder::new()
            .stack_size(MODULE_RUNTIME_STACK_BYTES)
            .spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                let (read, write) = tokio::io::split(module);
                let (writer_gate, handoff, hooks) = gates.map_or_else(
                    || (Arc::default(), None, hooks),
                    |gates| (gates.writer, Some(gates.handoff), Some(gates.hooks)),
                );
                let connection_path = root.join("missing-subc.json");
                let serving = run_module_loop_with_task_scopes(
                    Box::new(read),
                    Box::new(GatedWriter {
                        inner: write,
                        gate: writer_gate,
                    }),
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
                    Some(module_metrics),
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
            metrics,
            consumer_capabilities: None,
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

    // Positive waits use the 30 s budget: a route bind on a loaded hosted
    // Windows arm64 runner took over 10 s to answer. Waits that poll for a
    // queued state use 20 s, so their own message wins over a frame timeout.
    async fn recv(&mut self) -> Frame {
        tokio::time::timeout(Duration::from_secs(30), read_frame(&mut self.socket))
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
        self.bind_with_scope(root, channel, provider_v1, session, None)
            .await;
    }

    async fn bind_with_scope(
        &mut self,
        root: &Path,
        channel: u16,
        provider_v1: bool,
        session: &str,
        scope: Option<subc_protocol::scope::ScopeStamp>,
    ) {
        let corr = u64::from(channel) + 100;
        let mut bind = serde_json::to_value(ModuleControlRequest::RouteBind {
            route_channel: channel,
            epoch: 1,
            target: RouteTarget::ToolProvider {
                module_id: "aft".into(),
            },
            identity: subc_protocol::BindIdentity::new("opencode", session),
            principal: Some(Principal::Direct),
            consumer_capabilities: self.consumer_capabilities.clone(),
            admission_facts: Default::default(),
            scope,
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
            // The test releases the lane explicitly. This limit only stops a
            // failed test from holding the lane forever, so it must outlast
            // every wait between taking the lane and releasing it (frame
            // reads allow 30 s each).
            let _ = held.recv_timeout(Duration::from_secs(120));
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

fn dispatch_step_file(request: RawRequest, ctx: &AppContext) -> Response {
    match request.command.as_str() {
        "read" => crate::commands::read::handle_read(&request, ctx),
        "batch" => crate::commands::batch::handle_batch(&request, ctx),
        _ => dispatch(request, ctx),
    }
}

#[tokio::test]
async fn step_order_edit_then_read_returns_new_text_without_overlap_note() {
    use cortexkit_role_tool_provider::call::{step_body, CallStep};

    let (_dir, root) = test_support::test_root("step-order-real-file");
    let ctx = test_support::test_ctx();
    std::fs::write(root.as_path().join("file.txt"), "before-needle\n").unwrap();
    let mut daemon = Daemon::start(root.as_path(), &ctx, &[], dispatch_step_file).await;
    daemon.bind(root.as_path(), 1).await;
    ctx.wait_for_database_settled(Instant::now() + Duration::from_secs(15))
        .await;
    let release = hold_lane(&daemon.executor, &root, Lane::Mutating).await;

    // Send the read first to reproduce transport scheduling that reverses
    // model order. The intervening ping proves the frame loop stays responsive.
    let read = step_body(
        json!({"name":"read", "arguments":{"path":"file.txt"}}),
        &CallStep::new("msg", 1, vec![0], vec![]),
    )
    .unwrap();
    daemon.send(FrameType::Request, 1, 21, read).await;
    daemon.send(FrameType::Ping, 0, 1000, Value::Null).await;
    loop {
        let frame = daemon.recv().await;
        assert_ne!(
            (frame.header.channel, frame.header.corr),
            (1, 21),
            "read replied before the earlier edit arrived"
        );
        if frame.header.ty == FrameType::Pong && frame.header.corr == 1000 {
            break;
        }
    }
    assert_eq!(
        daemon.executor.queued_lane_for_test(&root, "subc-1-21"),
        None,
        "read entered the executor before the earlier edit arrived"
    );
    let edit = step_body(json!({"name":"edit", "arguments":{"path":"file.txt","edits":[{"oldString":"before-needle","newString":"after-needle"}]}}), &CallStep::new("msg", 0, vec![], vec![])).unwrap();
    daemon.send(FrameType::Request, 1, 20, edit).await;
    release.send(()).unwrap();
    let mut read_result = None;
    let mut edit_result = None;
    while read_result.is_none() || edit_result.is_none() {
        let frame = daemon.recv().await;
        if frame.header.channel == 1 {
            match frame.header.corr {
                20 => edit_result = Some(frame),
                21 => read_result = Some(frame),
                _ => {}
            }
        }
    }
    let read = read_result.unwrap();
    let edit = edit_result.unwrap();
    daemon.finish().await;
    for frame in [&edit, &read] {
        assert_eq!(
            frame.header.ty,
            FrameType::Response,
            "{}",
            String::from_utf8_lossy(&frame.body)
        );
        let value: Value = serde_json::from_slice(&frame.body).unwrap();
        assert_eq!(value["isError"], false, "{value}");
    }
    let read: Value = serde_json::from_slice(&read.body).unwrap();
    let text = read["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("after-needle"), "{text}");
    assert!(
        !text.contains("Another call was still changing this file while it was read."),
        "{text}"
    );
}

#[tokio::test]
async fn step_order_withdraw_ends_waiting_call_without_dispatching_it() {
    use cortexkit_role_tool_provider::call::{step_body, CallStep};

    let (_dir, root) = test_support::test_root("step-order-withdraw");
    let ctx = test_support::test_ctx();
    let path = root.as_path().join("file.txt");
    std::fs::write(&path, "before-needle\n").unwrap();
    let mut daemon = Daemon::start(root.as_path(), &ctx, &[], dispatch_step_file).await;
    daemon.bind(root.as_path(), 1).await;
    ctx.wait_for_database_settled(Instant::now() + Duration::from_secs(15))
        .await;
    let edit = step_body(
        json!({"name":"edit", "arguments":{"path":"file.txt","edits":[{"oldString":"before-needle","newString":"after-needle"}]},"call_key":"step-edit"}),
        &CallStep::new("msg", 1, vec![0], vec![]),
    ).unwrap();
    daemon.send(FrameType::Request, 1, 21, edit).await;
    daemon
        .send(
            FrameType::Request,
            1,
            22,
            json!({"name":"tool.withdraw", "arguments":{"call_key":"step-edit"}}),
        )
        .await;
    let ended = daemon.reply(1, 21).await;
    let answer = daemon.reply(1, 22).await;
    assert_eq!(ended.header.ty, FrameType::Error);
    let ended: Value = serde_json::from_slice(&ended.body).unwrap();
    assert_eq!(ended["code"], "not_started");
    assert_eq!(ended["detail"]["reason"], "withdrawn");
    assert_eq!(answer.header.ty, FrameType::Response);
    assert_eq!(
        serde_json::from_slice::<Value>(&answer.body).unwrap(),
        json!({"answer":"withdrawn"})
    );

    let pred = step_body(
        json!({"name":"read", "arguments":{"path":"file.txt"}}),
        &CallStep::new("msg", 0, vec![], vec![]),
    )
    .unwrap();
    daemon.send(FrameType::Request, 1, 20, pred).await;
    let pred = daemon.reply(1, 20).await;
    assert_eq!(pred.header.ty, FrameType::Response);
    daemon.finish().await;
    assert_eq!(std::fs::read_to_string(path).unwrap(), "before-needle\n");
}

#[tokio::test]
async fn step_order_retransmission_of_a_live_key_attaches_instead_of_waiting() {
    use cortexkit_role_tool_provider::call::{step_body, CallStep};

    let (_dir, root) = test_support::test_root("step-order-repeat");
    let ctx = test_support::test_ctx();
    let path = root.as_path().join("file.txt");
    std::fs::write(&path, "before-needle\n").unwrap();
    let mut daemon = Daemon::start(root.as_path(), &ctx, &[], dispatch_step_file).await;
    daemon.bind(root.as_path(), 1).await;
    ctx.wait_for_database_settled(Instant::now() + Duration::from_secs(15))
        .await;

    let release = hold_lane(&daemon.executor, &root, Lane::CallLedger).await;
    let edit = json!({"name":"edit", "arguments":{"path":"file.txt","edits":[{"oldString":"before-needle","newString":"after-needle"}]},"call_key":"step-edit"});
    daemon.send(FrameType::Request, 1, 21, edit.clone()).await;
    daemon
        .send(
            FrameType::Request,
            1,
            22,
            step_body(edit, &CallStep::new("msg", 1, vec![0], vec![])).unwrap(),
        )
        .await;
    daemon.send(FrameType::Ping, 0, 1000, Value::Null).await;
    let pong = daemon.reply(0, 1000).await;
    assert_eq!(pong.header.ty, FrameType::Pong);
    assert!(!daemon.metrics.step_order.is_waiting(route_key(1, 1), 22));
    release.send(()).unwrap();

    let mut replies = HashSet::new();
    while replies.len() != 2 {
        let frame = daemon.recv().await;
        if frame.header.channel == 1 && matches!(frame.header.corr, 21 | 22) {
            assert_eq!(
                frame.header.ty,
                FrameType::Response,
                "{}",
                String::from_utf8_lossy(&frame.body)
            );
            let reply: Value = serde_json::from_slice(&frame.body).unwrap();
            assert_eq!(reply["isError"], false, "{reply}");
            replies.insert(frame.header.corr);
        }
    }
    daemon.finish().await;
    assert_eq!(std::fs::read_to_string(path).unwrap(), "after-needle\n");
}

fn custody_step_edit() -> Value {
    json!({"name":"edit", "arguments":{"path":"file.txt","edits":[{"oldString":"before-needle","newString":"after-needle"}]},"call_key":"step-edit"})
}

async fn withdraw_custody_step(daemon: &mut Daemon, corr: u64) {
    daemon
        .send(
            FrameType::Request,
            1,
            corr,
            json!({"name":"tool.withdraw", "arguments":{"call_key":"step-edit"}}),
        )
        .await;
}

async fn step_order_durable_withdrawal(retransmit: bool) {
    use cortexkit_role_tool_provider::call::{step_body, CallStep};

    let (_dir, root) = test_support::test_root("step-order-durable-withdrawal");
    let ctx = test_support::test_ctx();
    let path = root.as_path().join("file.txt");
    std::fs::write(&path, "before-needle\n").unwrap();
    let mut daemon = Daemon::start(root.as_path(), &ctx, &[], dispatch_step_file).await;
    daemon.bind(root.as_path(), 1).await;
    ctx.wait_for_database_settled(Instant::now() + Duration::from_secs(15))
        .await;
    let queued = step_body(
        custody_step_edit(),
        &CallStep::new("msg", 1, vec![0], vec![]),
    )
    .unwrap();
    daemon.send(FrameType::Request, 1, 21, queued).await;
    withdraw_custody_step(&mut daemon, 22).await;
    let terminal = daemon.reply(1, 21).await;
    let withdrawn = daemon.reply(1, 22).await;
    assert_eq!(terminal.header.ty, FrameType::Error);
    assert_eq!(
        serde_json::from_slice::<Value>(&terminal.body).unwrap()["code"],
        "not_started"
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&withdrawn.body).unwrap(),
        json!({"answer":"withdrawn"})
    );

    if retransmit {
        daemon
            .send(FrameType::Request, 1, 23, custody_step_edit())
            .await;
        let replay = daemon.reply(1, 23).await;
        assert_eq!(
            replay.header.ty,
            FrameType::Error,
            "a withdrawn key must never be dispatched again"
        );
        assert_eq!(replay.body, terminal.body);
    } else {
        withdraw_custody_step(&mut daemon, 23).await;
        let repeat = daemon.reply(1, 23).await;
        assert_eq!(repeat.header.ty, FrameType::Response);
        assert_eq!(
            repeat.body, withdrawn.body,
            "withdrawal must replay its stored answer"
        );
    }
    daemon.finish().await;
    assert_eq!(std::fs::read_to_string(path).unwrap(), "before-needle\n");
}

#[tokio::test]
async fn step_order_repeat_withdraw_returns_the_stored_answer() {
    step_order_durable_withdrawal(false).await;
}

#[tokio::test]
async fn step_order_retransmitting_a_withdrawn_key_never_runs() {
    step_order_durable_withdrawal(true).await;
}

#[tokio::test]
async fn step_order_withdrawal_claims_a_call_during_durable_preflight() {
    use cortexkit_role_tool_provider::call::{step_body, CallStep};
    let (_dir, root) = test_support::test_root("step-order-withdraw-preflight");
    let path = root.as_path().join("file.txt");
    std::fs::write(&path, "before-needle\n").unwrap();
    let ctx = test_support::test_ctx();
    let mut daemon = Daemon::start(root.as_path(), &ctx, &[], dispatch_step_file).await;
    daemon.bind(root.as_path(), 1).await;
    ctx.wait_for_database_settled(Instant::now() + Duration::from_secs(15))
        .await;
    let release = hold_lane(&daemon.executor, &root, Lane::CallLedger).await;
    let edit = step_body(
        custody_step_edit(),
        &CallStep::new("msg", 1, vec![0], vec![]),
    )
    .unwrap();
    daemon.send(FrameType::Request, 1, 21, edit).await;
    withdraw_custody_step(&mut daemon, 22).await;
    daemon.send(FrameType::Ping, 0, 1000, Value::Null).await;
    let mut received = HashMap::new();
    loop {
        let frame = daemon.recv().await;
        if frame.header.ty == FrameType::Pong && frame.header.corr == 1000 {
            break;
        }
        if frame.header.channel == 1 {
            received.insert(frame.header.corr, frame);
        }
    }
    release.send(()).unwrap();
    while ![21, 22].iter().all(|corr| received.contains_key(corr)) {
        let frame = daemon.recv().await;
        if frame.header.channel == 1 {
            received.insert(frame.header.corr, frame);
        }
    }
    let terminal = &received[&21];
    let answer = &received[&22];
    assert_eq!(
        serde_json::from_slice::<Value>(&terminal.body).unwrap()["code"],
        "not_started"
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&answer.body).unwrap()["answer"],
        "withdrawn"
    );
    daemon
        .send(FrameType::Request, 1, 23, custody_step_edit())
        .await;
    let retransmit = daemon.reply(1, 23).await;
    assert_eq!(
        retransmit.body, terminal.body,
        "the preflight cancellation must survive retransmission"
    );
    daemon.finish().await;
    assert_eq!(std::fs::read_to_string(path).unwrap(), "before-needle\n");
}

#[tokio::test]
async fn step_order_settled_key_replay_bypasses_the_gate() {
    use cortexkit_role_tool_provider::call::{step_body, CallStep};

    let (_dir, root) = test_support::test_root("step-order-settled-replay");
    let ctx = test_support::test_ctx();
    let path = root.as_path().join("file.txt");
    std::fs::write(&path, "before-needle\n").unwrap();
    let mut daemon = Daemon::start(root.as_path(), &ctx, &[], dispatch_step_file).await;
    daemon.bind(root.as_path(), 1).await;
    ctx.wait_for_database_settled(Instant::now() + Duration::from_secs(15))
        .await;

    daemon
        .send(FrameType::Request, 1, 21, custody_step_edit())
        .await;
    let settled = daemon.reply(1, 21).await;
    assert_eq!(settled.header.ty, FrameType::Response);
    let replay = step_body(
        custody_step_edit(),
        &CallStep::new("late", 1, vec![0], vec![]),
    )
    .unwrap();
    daemon.send(FrameType::Request, 1, 22, replay).await;
    daemon.send(FrameType::Ping, 0, 1000, Value::Null).await;
    let mut result = None;
    loop {
        let frame = daemon.recv().await;
        if (frame.header.channel, frame.header.corr) == (1, 22) {
            result = Some(frame);
        } else if frame.header.ty == FrameType::Pong && frame.header.corr == 1000 {
            break;
        }
    }
    assert!(
        !daemon.metrics.step_order.is_waiting(route_key(1, 1), 22),
        "a settled key must bypass the gate"
    );
    let replayed = match result {
        Some(frame) => frame,
        None => daemon.reply(1, 22).await,
    };
    assert_eq!(replayed.header.ty, settled.header.ty);
    assert_eq!(replayed.body, settled.body);
    daemon.finish().await;
    assert_eq!(std::fs::read_to_string(path).unwrap(), "after-needle\n");
}

/// The key of a call that expired long ago. Storage maintenance has already
/// removed its row, so the key check of the new call finds nothing and the call
/// takes its place in the step.
async fn step_order_swept_key_fixture(retransmit: bool) {
    use crate::db::call_ledger as ledger;
    use cortexkit_role_tool_provider::call::{step_body, CallStep};

    let (_dir, root) = test_support::test_root("step-order-swept-key");
    let ctx = test_support::test_ctx();
    let path = root.as_path().join("file.txt");
    std::fs::write(&path, "before-needle\n").unwrap();
    let mut daemon = Daemon::start(root.as_path(), &ctx, &[], dispatch_step_file).await;
    daemon.bind(root.as_path(), 1).await;
    ctx.wait_for_database_settled(Instant::now() + Duration::from_secs(15))
        .await;
    let key = ledger::Key {
        carrier: "direct".into(),
        call_key: "step-edit".into(),
    };
    {
        let db = ctx.db().unwrap();
        let conn = db.lock().unwrap();
        assert!(matches!(
            ledger::admit(
                &conn,
                &key,
                "old-digest",
                None,
                ledger::State::DispatchStarted
            )
            .unwrap(),
            ledger::Admission::New
        ));
        assert!(ledger::settle(
            &conn,
            &key,
            &ledger::not_started(&key, "withdrawn"),
            "not_started",
            None,
            1
        )
        .unwrap());
        assert_eq!(ledger::sweep(&conn, ledger::now_ms()).unwrap(), 1);
        assert!(!ledger::contains_key(&conn, &key).unwrap());
    }

    let later = step_body(
        custody_step_edit(),
        &CallStep::new("msg", 1, vec![0], vec![]),
    )
    .unwrap();
    daemon.send(FrameType::Request, 1, 21, later.clone()).await;
    if tokio::time::timeout(
        Duration::from_secs(2),
        daemon
            .metrics
            .step_order
            .wait_for_waiter(route_key(1, 1), 21),
    )
    .await
    .is_err()
    {
        let early = daemon.reply(1, 21).await;
        assert_eq!(
            early.header.ty,
            FrameType::Response,
            "{}",
            String::from_utf8_lossy(&early.body)
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "after-needle\n");
        panic!("the swept key executed a fresh writer before its predecessor arrived");
    }
    if retransmit {
        daemon.send(FrameType::Request, 1, 22, later).await;
    }
    let earlier = step_body(
        json!({"name":"read", "arguments":{"path":"file.txt"}}),
        &CallStep::new("msg", 0, vec![], vec![]),
    )
    .unwrap();
    daemon.send(FrameType::Request, 1, 20, earlier).await;
    let mut replies = HashMap::new();
    while replies.len() < if retransmit { 3 } else { 2 } {
        let frame = daemon.recv().await;
        if frame.header.channel == 1 && matches!(frame.header.corr, 20..=22) {
            assert_eq!(
                frame.header.ty,
                FrameType::Response,
                "{}",
                String::from_utf8_lossy(&frame.body)
            );
            assert_eq!(
                serde_json::from_slice::<Value>(&frame.body).unwrap()["isError"],
                false
            );
            replies.insert(frame.header.corr, frame.body);
        }
    }
    assert!(String::from_utf8_lossy(&replies[&20]).contains("before-needle"));
    if retransmit {
        assert_eq!(
            replies[&21], replies[&22],
            "the retransmission replays one execution"
        );
    }
    daemon.finish().await;
    assert_eq!(std::fs::read_to_string(path).unwrap(), "after-needle\n");
}

/// An expired row that maintenance has not removed yet still names a call that
/// may have run. Its key is answered at once and never runs again.
#[tokio::test]
async fn step_order_expired_key_that_is_still_stored_is_answered_without_running() {
    use crate::db::call_ledger as ledger;
    use cortexkit_role_tool_provider::call::{step_body, CallStep};

    let (_dir, root) = test_support::test_root("step-order-expired-key");
    let ctx = test_support::test_ctx();
    let path = root.as_path().join("file.txt");
    std::fs::write(&path, "before-needle\n").unwrap();
    // The daemon's maintenance removes expired rows, at most once a minute per
    // process. A run on an empty database uses up this minute's turn, so the row
    // below stays stored for the whole test.
    let unrelated = crate::db::TrackedConnection::open_in_memory(crate::db::SqliteStore::AftDb);
    crate::bash_background::persistence::retention::maybe_spawn_retention(
        Some(Arc::new(crate::db::DbMutex::new(unrelated.unwrap()))),
        || None,
    );
    let mut daemon = Daemon::start(root.as_path(), &ctx, &[], dispatch_step_file).await;
    daemon.bind(root.as_path(), 1).await;
    ctx.wait_for_database_settled(Instant::now() + Duration::from_secs(15))
        .await;
    let edit = custody_step_edit();
    let key = ledger::Key {
        carrier: "direct".into(),
        call_key: "step-edit".into(),
    };
    let digest = cortexkit_role_tool_provider::catalog::composition_digest(
        &json!({"name":"edit","schema_pin":null,"arguments":edit["arguments"]}),
    )
    .unwrap();
    let with_conn = |check: &dyn Fn(&rusqlite::Connection)| {
        let db = ctx.db().unwrap();
        let conn = db.lock().unwrap();
        check(&conn);
    };
    with_conn(&|conn| {
        ledger::admit(conn, &key, &digest, None, ledger::State::DispatchStarted).unwrap();
        let old = ledger::RecordedFrame {
            ty: FrameType::Response,
            body: b"{}".to_vec(),
        };
        assert!(ledger::settle(conn, &key, &old, "ok", None, 1).unwrap());
    });

    let later = step_body(edit, &CallStep::new("msg", 1, vec![0], vec![])).unwrap();
    daemon.send(FrameType::Request, 1, 21, later).await;
    let answer = daemon.reply(1, 21).await;
    assert_eq!(answer.header.ty, FrameType::Error);
    assert_eq!(
        serde_json::from_slice::<Value>(&answer.body).unwrap()["code"],
        "result_not_retained"
    );
    with_conn(&|conn| assert!(ledger::contains_key(conn, &key).unwrap()));
    daemon.finish().await;
    assert_eq!(std::fs::read_to_string(path).unwrap(), "before-needle\n");
}

#[tokio::test]
async fn step_order_swept_key_enters_gate_before_fresh_execution() {
    step_order_swept_key_fixture(false).await;
}

#[tokio::test]
async fn step_order_swept_key_retransmission_during_wait_replays_one_execution() {
    step_order_swept_key_fixture(true).await;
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
        None,
    )
    .await;
    daemon
        .bind_session(root.as_path(), 1, true, "ledger-owner")
        .await;
    ctx.wait_for_database_settled(Instant::now() + Duration::from_secs(15))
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
    tokio::time::timeout(Duration::from_secs(30), handoff.entered.notified())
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
    tokio::time::timeout(Duration::from_secs(30), handoff.entered.notified())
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
        None,
    )
    .await;
    let writer = setup_rx.recv().await.unwrap();
    daemon
        .bind_session(root.as_path(), 1, true, "stop-owner")
        .await;
    daemon
        .bind_session(root.as_path(), 2, true, "other-route")
        .await;
    ctx.wait_for_database_settled(Instant::now() + Duration::from_secs(15))
        .await;
    daemon
        .send(
            FrameType::Request,
            1,
            10,
            json!({"name":"read", "arguments":{"path":"README.md"}, "call_key":"handoff"}),
        )
        .await;
    tokio::time::timeout(Duration::from_secs(30), handoff.entered.notified())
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
    tokio::time::timeout(Duration::from_secs(15), async {
        while metrics.writer_queued.load(Ordering::Relaxed) == depth {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the Pong lane proves stop ran before releasing the handoff");
    while received.try_recv().is_ok() {}
    handoff.release.notify_one();
    tokio::time::timeout(Duration::from_secs(30), received.recv())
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
    let serviced = tokio::time::timeout(Duration::from_secs(15), async {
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
    let mut daemon = Daemon::start_inner(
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
        None,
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
        .recv_timeout(Duration::from_secs(30))
        .expect("the inspect producer must defer before the writer fills");

    let writer = writer_rx.recv().await.unwrap();
    // Reserve all slots so a writer task cannot make room during the assertion.
    let held = writer.try_reserve_many(WRITER_QUEUE_CAPACITY).unwrap();
    let saturations = metrics.writer_saturation_count.load(Ordering::Relaxed);
    release.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(15), async {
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
        tokio::time::timeout(Duration::from_secs(15), async {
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
        let kinds = tokio::time::timeout(Duration::from_secs(30), async {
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
async fn status_snapshot_does_not_panic_during_a_second_roots_first_bind() {
    let (_first_dir, first) = test_support::test_root("status-bind-already-configured");
    let (_second_dir, second) = test_support::test_root("status-bind-new-root");
    let ctx = test_support::test_ctx();
    let mut daemon = Daemon::start(first.as_path(), &ctx, &[], dispatch).await;
    daemon.bind(first.as_path(), 1).await;
    ctx.wait_for_database_settled(Instant::now() + Duration::from_secs(30))
        .await;
    assert!(
        ctx.db().is_some(),
        "the first root opens the shared database"
    );

    // Hold the real RouteBind configure after it publishes the project root.
    // Background status publication may see that root while configure is held.
    // The gate uses the canonical cache path, including the verbatim prefix on Windows.
    let gate_root = std::fs::canonicalize(second.as_path()).expect("canonical second root");
    let (published, release) = crate::tools_test_support::gate_configure_commit_for_test(gate_root);
    let executor = daemon.executor.clone();
    let root = second.clone();
    let snapshot = tokio::task::spawn_blocking(move || {
        published
            .recv_timeout(Duration::from_secs(20))
            .expect("second-root configure must publish");
        let binding = executor.actor_context(&root).expect("binding root actor");
        assert!(
            binding.db().is_some(),
            "the new root sees the shared database"
        );
        let snapshot = binding.build_status_snapshot();
        release.send(()).unwrap();
        snapshot
    });
    let ((), snapshot) = tokio::join!(daemon.bind(second.as_path(), 2), snapshot);
    daemon.finish().await;
    let snapshot = snapshot.expect("status snapshot must not panic during configure");
    assert_eq!(snapshot["project_root"], json!(second.as_path()));
}

#[tokio::test]
async fn route_close_retires_admission_before_dispatch() {
    let (_dir, root) = test_support::test_root("close-ledger-admission");
    let ctx = test_support::test_ctx();
    let mut daemon = Daemon::start(root.as_path(), &ctx, &[], dispatch).await;
    daemon.bind(root.as_path(), 1).await;
    daemon.bind(root.as_path(), 2).await;
    ctx.wait_for_database_settled(Instant::now() + Duration::from_secs(30))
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
        queued = tokio::time::timeout(Duration::from_secs(20), async {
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
async fn remote_policy_refreshes_keyed_bash_after_unrelated_catalog_save() {
    use subc_protocol::scope::{ScopeKind, ScopeStamp};

    let (_dir, root) = test_support::test_root("refresh-ledger-confinement");
    let ctx = test_support::test_ctx();
    let mut daemon = Daemon::start(root.as_path(), &ctx, &[], dispatch).await;
    for (channel, session) in [(1, "waiting-worker"), (2, "unrelated-worker")] {
        let scope = ScopeStamp::new(Principal::Direct, session, 1, ScopeKind::Worker)
            .with_owner_authorized(true);
        daemon
            .bind_with_scope(root.as_path(), channel, true, session, Some(scope))
            .await;
    }
    ctx.wait_for_database_settled(Instant::now() + Duration::from_secs(30))
        .await;

    let release = hold_lane(&daemon.executor, &root, Lane::CallLedger).await;
    daemon
        .send(
            FrameType::Request,
            1,
            10,
            json!({"name":"bash", "preset":"worker", "call_key":"refresh-bash", "arguments":{
                "command":"printf 'refreshed-%s' bash-output", "description":"Print a test marker"
            }}),
        )
        .await;
    // Admission reads the policy before queuing on the ledger lane. Wait for
    // that queue entry so the unrelated save invalidates the carried answer.
    tokio::time::timeout(Duration::from_secs(20), async {
        while daemon.executor.queued_lane_for_test(&root, "ledger-1-10") != Some(Lane::CallLedger) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("keyed bash never queued behind the ledger holder");
    let generation = ctx.policy_confinement_generation();
    daemon
        .send(
            FrameType::Request,
            2,
            20,
            json!({"op":"tool.catalog", "preset":"worker", "params":{"confine":"root"}}),
        )
        .await;
    let catalog = loop {
        let frame = daemon.recv().await;
        match (frame.header.channel, frame.header.corr) {
            (1, 10) => panic!("keyed bash replied while its ledger lane was held"),
            (2, 20) => break frame,
            _ => {}
        }
    };
    assert_eq!(
        catalog.header.ty,
        FrameType::Response,
        "{}",
        String::from_utf8_lossy(&catalog.body)
    );
    assert_ne!(ctx.policy_confinement_generation(), generation);

    release.send(()).unwrap();
    let reply = daemon.reply(1, 10).await;
    let body: Value = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(reply.header.ty, FrameType::Response, "{body}");
    assert_eq!(body["isError"], false, "{body}");
    assert!(body.to_string().contains("refreshed-bash-output"), "{body}");

    // Drain the writer on disconnect to detect another terminal for the call.
    daemon.send(FrameType::Goodbye, 0, 0, Value::Null).await;
    tokio::time::timeout(Duration::from_secs(30), async {
        while let Some(frame) = read_frame(&mut daemon.socket).await.unwrap() {
            assert_ne!(
                (frame.header.channel, frame.header.corr),
                (1, 10),
                "duplicate keyed bash reply"
            );
        }
    })
    .await
    .expect("daemon writer did not close");
    daemon.join();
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
    ctx.wait_for_database_settled(Instant::now() + Duration::from_secs(30))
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
    tokio::time::timeout(Duration::from_secs(20), async {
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
    ctx.wait_for_database_settled(Instant::now() + Duration::from_secs(30))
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

#[cfg(unix)]
#[path = "edge_call_yield_tests.rs"]
mod call_yield_tests;
#[path = "edge_build_job_order_tests.rs"]
mod edge_build_job_order_tests;
#[path = "edge_ledger_lane_tests.rs"]
mod edge_ledger_lane_tests;
#[path = "edge_stop_order_tests.rs"]
mod edge_stop_order_tests;
#[path = "edge_withdraw_scope_tests.rs"]
mod edge_withdraw_scope_tests;
#[path = "recorded_call_tests.rs"]
mod recorded_call_tests;
