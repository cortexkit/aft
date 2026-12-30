//! The ledger edge in front of the socket: the proxy every outgoing frame
//! passes through, connection close, and repeats that attach to a keyed call
//! that is still running.

use super::*;
use crate::db::call_ledger::{self as ledger, Key, RecordedFrame, State};
use crate::executor::Lane;
use crate::subc::*;
use aft_engine::test_bridge::display_data::AppContextTestExt as _;
use std::sync::Arc;

#[cfg(unix)]
impl LedgerEdge {
    pub(in crate::subc) fn tracks_request(&self, route: RouteChannel, corr: u64) -> bool {
        self.calls.lock().unwrap().contains_key(&(route, corr))
    }
}

fn ledger_ctx(dir: &tempfile::TempDir) -> Arc<crate::context::AppContext> {
    let ctx = test_support::test_ctx();
    ctx.set_db(Arc::new(crate::db::DbMutex::new(
        crate::db::open(&dir.path().join("aft.db")).unwrap(),
    )));
    ctx
}

fn ledger_call(root: &ProjectRootId, key: &Key, shell: bool, detached: bool) -> LedgerCall {
    LedgerCall {
        root: root.clone(),
        key: key.clone(),
        shell,
        detached,
        detach_ready: None,
        withdrawn: None,
        yieldable: None,
        yielded: false,
        expires_at: Instant::now() + Duration::from_secs(60),
        custody_identity: None,
    }
}

fn fixture_key(name: &str) -> Key {
    Key {
        carrier: "fixture".into(),
        call_key: name.into(),
    }
}

fn admit_running(ctx: &crate::context::AppContext, key: &Key) {
    let db = ctx.db().unwrap();
    let conn = db.lock().unwrap();
    ledger::admit(&conn, key, "digest", None, State::DispatchStarted).unwrap();
}

fn row(ctx: &crate::context::AppContext, key: &Key) -> Option<ledger::Row> {
    let db = ctx.db().unwrap();
    let conn = db.lock().unwrap();
    ledger::get(&conn, key).unwrap()
}

async fn wait_for_settled(ctx: &crate::context::AppContext, key: &Key) -> ledger::Row {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if let Some(row) = row(ctx, key).filter(|row| row.state == State::Settled) {
                return row;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the row must settle")
}

/// Occupies the root's `lane` until the returned sender is used or dropped.
async fn hold_lane(
    executor: &Arc<crate::context::Executor>,
    root: &ProjectRootId,
    lane: Lane,
) -> (
    std::sync::mpsc::Sender<()>,
    tokio::sync::oneshot::Receiver<crate::protocol::Response>,
) {
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let job = executor.submit_async(
        root.clone(),
        lane,
        "held-lane".into(),
        Box::new(move |_| {
            started_tx.send(()).unwrap();
            let _ = release_rx.recv_timeout(Duration::from_secs(30));
            crate::protocol::Response::success("held-lane", json!({}))
        }),
    );
    started_rx.await.unwrap();
    (release_tx, job)
}

fn response(channel: u16, epoch: u32, corr: u64, body: Value) -> Frame {
    Frame::build(
        FrameType::Response,
        control_flags(),
        channel,
        epoch,
        corr,
        serde_json::to_vec(&body).unwrap(),
    )
    .unwrap()
}

async fn next_frame(socket: &mut tokio::sync::mpsc::Receiver<WriterFrame>) -> WriterFrame {
    tokio::time::timeout(Duration::from_secs(30), socket.recv())
        .await
        .expect("a frame must reach the socket")
        .expect("the writer must stay open")
}

fn keyed_read(corr: u64, call_key: &str) -> DecodedFrame {
    request(
        corr,
        &json!({"name":"read", "arguments":{"filePath":"README.md"}, "call_key":call_key}),
    )
}

fn stepped_keyed_read(call_key: &str) -> Value {
    use cortexkit_role_tool_provider::call::{step_body, CallStep};

    step_body(
        keyed_read(7, call_key).body().unwrap().clone(),
        &CallStep::new("msg", 0, vec![], vec![]),
    )
    .unwrap()
}

fn request(corr: u64, body: &Value) -> DecodedFrame {
    DecodedFrame {
        parsed_body: Default::default(),
        confinement: None,
        launch_restore: None,
        codemode_policies: None,
        frame: Frame::build(
            FrameType::Request,
            control_flags(),
            42,
            1,
            corr,
            serde_json::to_vec(body).unwrap(),
        )
        .unwrap(),
        phase_trace: PhaseTrace::new(Instant::now()),
    }
}

#[test]
fn keyed_call_logs_successful_patch() {
    assert_patch_logs("patch-ok", "old", "ok", false);
}

#[test]
fn keyed_call_logs_patch_context_mismatch() {
    assert_patch_logs("patch-mismatch", "missing", "apply_patch_failed", false);
}

#[test]
fn keyed_call_logs_late_result() {
    assert_patch_logs("patch-late", "old", "late", true);
}

#[test]
fn keyed_call_logs_closed_writer_durable() {
    let key = "closed-writer-durable";
    let logs = closed_writer_logs(key, true);
    assert_keyed_call_logs(&logs, key, "read", "late");
}

#[test]
fn keyed_call_logs_closed_writer_non_durable() {
    let key = "closed-writer-non-durable";
    let logs = closed_writer_logs(key, false);
    assert_eq!(
        logs.iter()
            .filter(|line| line.contains("keyed call "))
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["INFO keyed call received carrier=direct key=closed-writer-non-durable route=42 tool=read"],
        "no reply was sent and no result was retained"
    );
}

fn closed_writer_logs(key: &str, durable: bool) -> Vec<String> {
    let (_, logs) = crate::logging::capture_log_lines(|| {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let call = admitted_call(key).await;
                let request = keyed_read(7, key);
                assert!(call.edge.has_waiting(&request.frame));
                assert!(!call.edge.finish_waiting(&request.frame));
                if !durable {
                    call.with_conn(|conn| {
                        conn.execute_batch(
                            "CREATE TRIGGER refuse_settlement BEFORE UPDATE ON call_ledger
                             BEGIN SELECT RAISE(ABORT, 'settlement fixture failure'); END;",
                        )
                        .unwrap();
                    });
                }

                let (actual, socket) = tokio::sync::mpsc::channel(8);
                let writer_refs = actual.downgrade();
                let (writer, proxy) =
                    call.edge
                        .proxy(actual, call.executor.clone(), call.metrics.clone());
                drop(socket);
                let terminal =
                    response(42, 1, 7, json!({"content":[{"type":"text","text":"done"}]}));
                let expected_body = terminal.body.clone();
                send_reliable_writer_frame(&writer, &call.metrics, terminal, "test")
                    .await
                    .unwrap();
                finish_closed_writer(writer, proxy, writer_refs).await;
                assert!(!call
                    .edge
                    .calls
                    .lock()
                    .unwrap()
                    .contains_key(&(route_key(42, 1), 7)));
                let row = row(&call.ctx, &call.key).unwrap();
                if durable {
                    assert_eq!(row.state, State::Settled);
                    assert_eq!(row.outcome.as_deref(), Some("ok"));
                    assert_eq!(row.frame.unwrap().body, expected_body);
                } else {
                    assert_eq!(row.state, State::DispatchStarted);
                    assert!(row.frame.is_none());
                }
            })
    });
    logs
}

async fn finish_closed_writer(
    writer: WriterSender,
    proxy: tokio::task::JoinHandle<()>,
    writer_refs: tokio::sync::mpsc::WeakSender<WriterFrame>,
) {
    drop(writer);
    proxy.await.unwrap();
    // The settlement task holds its own writer sender until it has tried to
    // forward the reply. Wait for that task before checking the captured logs.
    tokio::time::timeout(Duration::from_secs(30), async {
        while writer_refs.strong_count() != 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the settlement task must finish");
}

fn capture_ledger_logs(test: impl std::future::Future<Output = ()>) -> Vec<String> {
    crate::logging::capture_log_lines(|| {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(test)
    })
    .1
}

#[test]
fn keyed_call_logs_retained_failed_replay() {
    assert_failed_replay_logs("failed-replay", false, false);
}

#[test]
fn keyed_call_logs_retained_failed_attached_replay() {
    assert_failed_replay_logs("failed-attached-replay", true, false);
}

#[test]
fn keyed_call_logs_closed_writer_replay() {
    assert_failed_replay_logs("closed-replay", false, true);
}

#[test]
fn keyed_call_logs_closed_writer_replay_after_attach() {
    assert_failed_replay_logs("closed-attached-replay", true, true);
}

fn assert_failed_replay_logs(key: &str, attached: bool, closed_writer: bool) {
    let logs = capture_ledger_logs(async {
        let mut call = ledger_edge_fixture(key);
        let route = route_key(42, 1);
        let identity = call.routes.get_mut(&route).unwrap();
        Arc::get_mut(&mut identity.0).unwrap().trust = BindTrust::Untrusted;
        let arguments = json!({"path":"README.md"});
        let digest =
            composition_digest(&json!({"name":"read", "schema_pin":null, "arguments":arguments}))
                .unwrap();
        let recorded = RecordedFrame {
            ty: FrameType::Response,
            body: serde_json::to_vec(
                &json!({"content":[{"type":"text","text":"read failed"}], "isError":true}),
            )
            .unwrap(),
        };
        let settle = || {
            call.with_conn(|conn| {
                assert!(ledger::settle(
                    conn,
                    &call.key,
                    &recorded,
                    "not_found",
                    None,
                    ledger::now_ms()
                )
                .unwrap());
            })
        };
        call.with_conn(|conn| {
            ledger::admit(conn, &call.key, &digest, None, State::DispatchStarted).unwrap();
        });
        let waiting = call
            .edge
            .attach_wait_without_poll
            .get_or_init(Default::default);
        if !attached {
            settle();
        }
        let (actual, socket) = tokio::sync::mpsc::channel(8);
        let writer_refs = actual.downgrade();
        let socket = (!closed_writer).then_some(socket);
        let (writer, proxy) = call
            .edge
            .proxy(actual, call.executor.clone(), call.metrics.clone());
        let decoded = request(
            8,
            &json!({"name":"read", "arguments":arguments, "call_key":key}),
        );
        assert!(call
            .edge
            .defer(
                decoded,
                &call.routes,
                &call.executor,
                &writer,
                &call.metrics
            )
            .is_ok());
        if attached {
            tokio::time::timeout(Duration::from_secs(30), waiting.notified())
                .await
                .expect("the repeat must attach before the row settles");
            settle();
        }
        if let Some(mut socket) = socket {
            let mut reply = next_frame(&mut socket).await;
            assert_eq!(
                (reply.header.corr, reply.header.ty),
                (8, FrameType::Response)
            );
            reply.prepare_client_delivery().unwrap();
            assert_eq!(
                reply.body(),
                recorded.body.as_slice(),
                "the private code must not change the replay body"
            );
            drop(writer);
            proxy.await.unwrap();
            assert!(socket.recv().await.is_none());
        } else {
            finish_closed_writer(writer, proxy, writer_refs).await;
            let settled = row(&call.ctx, &call.key).unwrap();
            assert_eq!(settled.state, State::Settled);
            assert_eq!(settled.frame.unwrap().body, recorded.body);
        }
    });
    assert_keyed_call_logs(
        &logs,
        key,
        "read",
        if closed_writer { "late" } else { "not_found" },
    );
}

#[test]
fn keyed_call_logs_retained_running_hold_on_closed_writer() {
    let key = "saved-running-hold";
    assert_keyed_call_logs(&closed_handoff_logs(key, None), key, "bash", "late");
}

#[test]
fn keyed_call_logs_retained_drain_handoff_on_closed_writer() {
    let key = "saved-drain-handoff";
    assert_keyed_call_logs(&closed_handoff_logs(key, Some(true)), key, "bash", "late");
}

#[test]
fn keyed_call_logs_no_answer_for_unsaved_drain_handoff_on_closed_writer() {
    let logs = closed_handoff_logs("unsaved-drain-handoff", Some(false));
    assert_eq!(
        logs.iter()
            .filter(|line| line.contains("keyed call "))
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["INFO keyed call received carrier=direct key=unsaved-drain-handoff route=42 tool=bash"]
    );
}

fn closed_handoff_logs(key: &str, drain_saved: Option<bool>) -> Vec<String> {
    capture_ledger_logs(async {
        let mut call = ledger_edge_fixture(key);
        let route = route_key(42, 1);
        let (actual, socket) = tokio::sync::mpsc::channel(8);
        let writer_refs = actual.downgrade();
        let (writer, proxy) = call
            .edge
            .proxy(actual, call.executor.clone(), call.metrics.clone());
        let decoded = request(
            7,
            &json!({"name":"bash", "arguments":{"command":"true","description":"fixture"}, "call_key":key}),
        );
        assert!(call
            .edge
            .defer(
                decoded,
                &call.routes,
                &call.executor,
                &writer,
                &call.metrics
            )
            .is_ok());
        let admitted = tokio::time::timeout(Duration::from_secs(30), call.ready.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(admitted.frame.header.corr, 7);
        assert!(!call.edge.finish_waiting(&admitted.frame));
        call.with_conn(|conn| ledger::link_task(conn, &call.key, DRAIN_TASK).unwrap());
        drop(socket);

        if let Some(saved) = drain_saved {
            if !saved {
                call.with_conn(|conn| {
                    conn.execute_batch(
                        "CREATE TRIGGER refuse_detach BEFORE UPDATE OF recovered ON call_ledger
                     BEGIN SELECT RAISE(ABORT, 'detach fixture failure'); END;",
                    )
                    .unwrap()
                });
            }
            drain_bash(
                &call.ctx,
                &call.metrics,
                &writer,
                route,
                call.routes[&route].clone(),
            )
            .await;
        } else {
            let frame = wire::build_held_frame(
                PROTOCOL_VERSION,
                route,
                7,
                control_flags(),
                "running",
                Some(json!({"task_id":DRAIN_TASK})),
            )
            .unwrap();
            call.with_conn(|conn| {
                assert!(
                    ledger::hold_running(conn, &call.key, DRAIN_TASK, &frame.body, true).unwrap()
                );
            });
            let held = WriterFrame::held(frame, "running", false);
            send_reliable_writer_frame(&writer, &call.metrics, held, "test")
                .await
                .unwrap();
        }
        finish_closed_writer(writer, proxy, writer_refs).await;
        call.with_conn(|conn| {
            let recovered = conn
                .query_row(
                    "SELECT recovered FROM call_ledger WHERE carrier=?1 AND call_key=?2",
                    rusqlite::params![call.key.carrier, call.key.call_key],
                    |r| r.get::<_, bool>(0),
                )
                .unwrap();
            assert_eq!(
                recovered,
                drain_saved.unwrap_or(true),
                "the test must distinguish saved and unsaved handoffs"
            );
        });
    })
}

#[test]
fn keyed_call_logs_admission_refusal_but_not_unkeyed_calls() {
    let (_, logs) = crate::logging::capture_log_lines(|| {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let mut call = ledger_edge_fixture("refused-read");
                let identity = call.routes.get_mut(&route_key(42, 1)).unwrap();
                Arc::get_mut(&mut identity.0).unwrap().trust = BindTrust::Untrusted;
                call.ctx.clear_db();
                let (actual, mut socket) = tokio::sync::mpsc::channel(8);
                let (writer, proxy) =
                    call.edge
                        .proxy(actual, call.executor.clone(), call.metrics.clone());
                assert!(call
                    .edge
                    .defer(
                        keyed_read(7, "refused-read"),
                        &call.routes,
                        &call.executor,
                        &writer,
                        &call.metrics,
                    )
                    .is_ok());
                let reply = next_frame(&mut socket).await;
                let body: Value = serde_json::from_slice(&reply.body).unwrap();
                assert_eq!(body["isError"], true, "{body}");
                assert!(
                    body.get("errorCode").is_none() && body.get("structuredContent").is_none(),
                    "{body}"
                );
                assert!(call.ready.try_recv().is_err());

                let unkeyed = request(8, &json!({"name":"read", "arguments":{"path":"README.md"}}));
                assert!(call
                    .edge
                    .defer(
                        unkeyed,
                        &call.routes,
                        &call.executor,
                        &writer,
                        &call.metrics
                    )
                    .is_err());
                send_reliable_writer_frame(
                    &writer,
                    &call.metrics,
                    response(
                        42,
                        1,
                        8,
                        json!({"content":[{"type":"text","text":"unkeyed"}]}),
                    ),
                    "test",
                )
                .await
                .unwrap();
                assert_eq!(next_frame(&mut socket).await.header.corr, 8);
                drop(writer);
                proxy.await.unwrap();
            })
    });
    assert_keyed_call_logs(&logs, "refused-read", "read", "database_unavailable");
}

#[test]
fn keyed_call_logs_running_handoff_with_task_id() {
    let (_, logs) = crate::logging::capture_log_lines(|| {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let mut call = ledger_edge_fixture("handed-back");
                let (actual, mut socket) = tokio::sync::mpsc::channel(8);
                let (writer, proxy) =
                    call.edge
                        .proxy(actual, call.executor.clone(), call.metrics.clone());
                let decoded = request(
                    7,
                    &json!({
                        "name":"bash", "arguments":{"command":"true","description":"fixture"},
                        "call_key":"handed-back"
                    }),
                );
                assert!(call
                    .edge
                    .defer(
                        decoded,
                        &call.routes,
                        &call.executor,
                        &writer,
                        &call.metrics
                    )
                    .is_ok());
                assert_eq!(
                    tokio::time::timeout(Duration::from_secs(30), call.ready.recv())
                        .await
                        .unwrap()
                        .unwrap()
                        .frame
                        .header
                        .corr,
                    7
                );
                let frame = wire::build_held_frame(
                    PROTOCOL_VERSION,
                    route_key(42, 1),
                    7,
                    control_flags(),
                    "running",
                    Some(json!({"task_id":"bash-0000000000000001"})),
                )
                .unwrap();
                let held = WriterFrame::held(frame, "running", false);
                send_reliable_writer_frame(&writer, &call.metrics, held, "test")
                    .await
                    .unwrap();
                assert!(next_frame(&mut socket).await.held_reply);
                drop(writer);
                proxy.await.unwrap();
            })
    });
    assert_keyed_call_logs(
        &logs,
        "handed-back",
        "bash",
        "held task=bash-0000000000000001",
    );
}

fn assert_patch_logs(key: &str, expected_line: &str, outcome: &str, late: bool) {
    let (_, logs) = crate::logging::capture_log_lines(|| {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let mut call = ledger_edge_fixture(key);
                let route = route_key(42, 1);
                let identity = call.routes.get_mut(&route).unwrap();
                Arc::get_mut(&mut identity.0).unwrap().scope = Some(
                    serde_json::from_value(json!({
                        "owner":{"kind":"reserved","module_id":"prefrontal-core"},
                        "ref":"session","scope_epoch":1,"kind":"head","owner_authorized":true
                    }))
                    .unwrap(),
                );
                let path = call._dir.path().join("private-fixture.txt");
                std::fs::write(&path, "old\n").unwrap();
                call.ctx.update_config(|config| {
                    config.project_root = Some(call._dir.path().into());
                    config.storage_dir = Some(call._dir.path().join("storage"));
                    config.format_on_edit = false;
                });
                let patch = format!(
                    "*** Begin Patch\n*** Update File: {}\n@@\n-{expected_line}\n+new\n*** End Patch",
                    path.display()
                );
                let (actual, mut socket) = tokio::sync::mpsc::channel(8);
                let (writer, proxy) = call.edge.proxy(actual, call.executor.clone(), call.metrics.clone());
                let decoded = request(7, &json!({"name":"patch", "preset":"head", "arguments":{"patchText":patch}, "call_key":key}));
                assert!(call.edge.defer(decoded, &call.routes, &call.executor, &writer, &call.metrics).is_ok());
                let admitted = tokio::time::timeout(Duration::from_secs(30), call.ready.recv())
                    .await.unwrap().unwrap();
                assert_eq!(admitted.frame.header.corr, 7);

                if late {
                    let held = consent::held_frame(PROTOCOL_VERSION, route, 7, control_flags()).unwrap();
                    send_reliable_writer_frame(&writer, &call.metrics, held, "test").await.unwrap();
                    assert!(next_frame(&mut socket).await.held_reply);
                }

                let req = serde_json::from_value(json!({
                    "id":"patch-test", "command":"apply_patch", "patch_text":patch
                })).unwrap();
                let native = crate::commands::apply_patch::handle_apply_patch(&req, &call.ctx);
                if expected_line == "missing" {
                    assert!(!native.success, "{native:?}");
                    assert_eq!(native.data["code"], "apply_patch_failed");
                    assert_eq!(std::fs::read_to_string(path).unwrap(), "old\n");
                } else {
                    assert!(native.success, "{native:?}");
                    assert_eq!(std::fs::read_to_string(path).unwrap(), "new\n");
                }
                let frame = build_tool_response_frame(
                    PROTOCOL_VERSION, route, 7, control_flags(),
                    &ToolCallResult { text: native.data["output"].as_str().unwrap().into(), response: native },
                    BindTrust::FirstParty,
                ).unwrap();
                send_reliable_writer_frame(&writer, &call.metrics, frame, "test").await.unwrap();
                if late {
                    let settled = wait_for_settled(&call.ctx, &call.key).await;
                    let entry: Value = serde_json::from_str(&settled.late_entry.unwrap()).unwrap();
                    assert_eq!(entry["kind"], "result");
                    assert_eq!(entry["call_key"], key);
                } else {
                    assert_eq!(next_frame(&mut socket).await.header.corr, 7);
                }
                drop(writer);
                proxy.await.unwrap();
                assert!(socket.recv().await.is_none());
            })
    });
    assert_keyed_call_logs(&logs, key, "patch", outcome);
}

fn assert_keyed_call_logs(logs: &[String], key: &str, tool: &str, outcome: &str) {
    let keyed: Vec<_> = logs
        .iter()
        .filter(|line| line.contains("keyed call "))
        .collect();
    let received =
        format!("INFO keyed call received carrier=direct key={key} route=42 tool={tool}");
    let answered =
        format!("INFO keyed call answered carrier=direct key={key} route=42 outcome={outcome}");
    assert_eq!(keyed, [&received, &answered]);
}

struct Attaching {
    _dir: tempfile::TempDir,
    ctx: Arc<crate::context::AppContext>,
    executor: Arc<crate::context::Executor>,
    routes: HashMap<RouteChannel, RouteIdentity>,
    edge: Arc<LedgerEdge>,
    ready: tokio::sync::mpsc::UnboundedReceiver<DecodedFrame>,
    writer: WriterSender,
    replies: tokio::sync::mpsc::Receiver<WriterFrame>,
    metrics: Arc<DispatchPathMetrics>,
    key: Key,
}

fn ledger_edge_fixture(name: &str) -> Attaching {
    let (dir, root) = test_support::test_root(name);
    let ctx = ledger_ctx(&dir);
    let executor = Arc::new(crate::context::Executor::new());
    executor.register_actor(root.clone(), ctx.clone());
    let mut identity = test_support::route_identity(&root, "session");
    Arc::get_mut(&mut identity.0).unwrap().role = RouteRole::ToolProviderV1;
    let routes = HashMap::from([(route_key(42, 1), identity)]);
    let (edge, ready) = LedgerEdge::new();
    let (writer, replies) = tokio::sync::mpsc::channel(64);
    let metrics = Arc::new(DispatchPathMetrics::new());
    let key = LedgerEdge::key(routes.get(&route_key(42, 1)).unwrap(), name);
    Attaching {
        _dir: dir,
        ctx,
        executor,
        routes,
        edge,
        ready,
        writer,
        replies,
        metrics,
        key,
    }
}

#[tokio::test]
async fn reply_availability_keeps_the_stored_reply_when_a_key_is_reused() {
    let mut call = ledger_edge_fixture("same-key-new-tools");
    let (actual, mut socket) = tokio::sync::mpsc::channel(8);
    let (writer, proxy) = call
        .edge
        .proxy(actual, call.executor.clone(), call.metrics.clone());
    let mut body = json!({
        "name": "zoom", "preset": "head", "call_key": call.key.call_key,
        "arguments": {"batch": [{"target": "pr://example/project/42/diff/src/lib.rs", "symbols": "1"}]},
        "tools_not_offered": ["read"]
    });
    assert!(call
        .edge
        .defer(
            request(7, &body),
            &call.routes,
            &call.executor,
            &writer,
            &call.metrics
        )
        .is_ok());
    let admitted = tokio::time::timeout(Duration::from_secs(30), call.ready.recv())
        .await
        .unwrap()
        .unwrap();
    let first = super::route_tests::exchange_decoded_with_actor(
        admitted,
        &call.routes,
        &call.executor,
        &call.metrics,
        |req, ctx| crate::commands::zoom::handle_zoom(&req, ctx),
    )
    .await;
    let result: Value = serde_json::from_slice(first.body()).unwrap();
    let text = result["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("does not support diff links"), "{text}");
    assert!(!text.contains("Use read for diffs"), "{text}");
    let frame = Frame::build(
        FrameType::Response,
        control_flags(),
        42,
        1,
        7,
        first.body().to_vec(),
    )
    .unwrap();
    send_reliable_writer_frame(&writer, &call.metrics, frame, "store the original reply")
        .await
        .unwrap();
    let original = next_frame(&mut socket).await;
    assert_eq!(row(&call.ctx, &call.key).unwrap().state, State::Settled);

    body["tools_not_offered"] = json!([]);
    assert!(call
        .edge
        .defer(
            request(8, &body),
            &call.routes,
            &call.executor,
            &writer,
            &call.metrics
        )
        .is_ok());
    let mut replay = next_frame(&mut socket).await;
    replay.prepare_client_delivery().unwrap();
    assert_eq!(replay.header.corr, 8);
    assert_eq!(replay.body(), original.body());
    assert!(
        call.ready.try_recv().is_err(),
        "replay must not submit another job"
    );
    drop(writer);
    proxy.await.unwrap();
}

/// Admits keyed call corr 7, so later requests with the same key attach to it.
async fn admitted_call(name: &str) -> Attaching {
    let mut call = ledger_edge_fixture(name);
    call.attach(7);
    let admitted = tokio::time::timeout(Duration::from_secs(30), call.ready.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(admitted.frame.header.corr, 7);
    call
}

impl Attaching {
    fn attach(&self, corr: u64) {
        assert!(self
            .edge
            .defer(
                keyed_read(corr, &self.key.call_key),
                &self.routes,
                &self.executor,
                &self.writer,
                &self.metrics
            )
            .is_ok());
    }

    fn with_conn(&self, change: impl FnOnce(&rusqlite::Connection)) {
        let db = self.ctx.db().unwrap();
        let conn = db.lock().unwrap();
        change(&conn);
    }

    fn admit_with_database_wait(
        &self,
        frame: DecodedFrame,
        waits: &mut persistence::DatabaseWaits,
    ) {
        self.admit_with_step_and_database_wait(frame, None, waits);
    }

    fn admit_with_step_and_database_wait(
        &self,
        frame: DecodedFrame,
        step_resume: Option<step_order::Resume>,
        waits: &mut persistence::DatabaseWaits,
    ) {
        assert!(self
            .edge
            .defer_after_step(
                frame,
                &self.routes,
                &self.executor,
                &self.writer,
                &self.metrics,
                LedgerPrerequisites {
                    step_resume,
                    database_waits: Some(waits),
                },
            )
            .is_ok());
    }
}

#[tokio::test]
async fn keyed_read_resumed_step_waits_for_database() {
    let mut call = ledger_edge_fixture("resumed-read-during-open");
    let mut body = stepped_keyed_read(&call.key.call_key);
    body["deadline_ms"] = json!(deadline_ms(Duration::from_secs(60)));
    let mut waits = persistence::DatabaseWaits::default();
    call.admit_with_database_wait(request(7, &body), &mut waits);
    let resumed = tokio::time::timeout(
        Duration::from_secs(2),
        call.metrics.step_order.next_dispatch(),
    )
    .await
    .expect("the keyed read must return from its step check");
    assert!(matches!(resumed.resume, step_order::Resume::Allowed));

    tokio::time::pause();
    call.ctx.mark_database_runtime_initializing_for_test();
    call.admit_with_step_and_database_wait(resumed.frame, Some(resumed.resume), &mut waits);
    assert!(
        !waits.is_empty(),
        "the resumed keyed read must park while persistence opens"
    );
    assert!(row(&call.ctx, &call.key).is_none());
    assert!(call.ready.try_recv().is_err());
    assert!(call.replies.try_recv().is_err());
    assert!(tokio::time::timeout(Duration::from_secs(14), waits.next_with_step())
        .await
        .is_err(), "the old three-second cap and the default ten-second budget must not shorten the caller's deadline");

    call.ctx.finish_database_runtime(Ok(()));
    let ready = tokio::time::timeout(Duration::from_secs(2), waits.next_with_step())
        .await
        .expect("readiness must wake the parked step");
    assert!(matches!(
        ready.step_resume,
        Some(step_order::Resume::Allowed)
    ));
    call.admit_with_step_and_database_wait(ready.frame, ready.step_resume, &mut waits);
    tokio::time::resume();
    let admitted = tokio::time::timeout(Duration::from_secs(30), call.ready.recv())
        .await
        .unwrap()
        .expect("ledger admission must not send the frame through step order again");
    assert_eq!(admitted.frame.header.corr, 7);
    assert_eq!(
        row(&call.ctx, &call.key).unwrap().state,
        State::DispatchStarted
    );
    assert!(call.replies.try_recv().is_err());
}

#[tokio::test]
async fn keyed_read_rechecks_step_probe_that_found_initializing_database() {
    let call = ledger_edge_fixture("step-probe-during-open");
    call.ctx.mark_database_runtime_initializing_for_test();
    let refusal = call
        .ctx
        .database_runtime_refusal("step-key", "bash")
        .unwrap();
    let resume = step_order::Resume::Replay(Box::new(Err(refusal)));
    let mut waits = persistence::DatabaseWaits::default();
    let frame = request(7, &stepped_keyed_read(&call.key.call_key));
    call.admit_with_step_and_database_wait(frame, Some(resume), &mut waits);
    assert!(!waits.is_empty());

    call.ctx.finish_database_runtime(Ok(()));
    let ready = tokio::time::timeout(Duration::from_secs(2), waits.next_with_step())
        .await
        .expect("readiness must wake the parked step probe");
    call.admit_with_step_and_database_wait(ready.frame, ready.step_resume, &mut waits);
    let retried = tokio::time::timeout(
        Duration::from_secs(2),
        call.metrics.step_order.next_dispatch(),
    )
    .await
    .expect("a probe that did not reach the ledger must be retried");
    assert!(matches!(retried.resume, step_order::Resume::Allowed));
}

/// A stepped edit whose key names an expired call, taken out of the step gate
/// with the answer its key check found. Storage maintenance has removed the
/// row since that check, before the call reaches its admission.
async fn swept_after_step_check(
    name: &str,
    same_call: bool,
) -> (Attaching, step_order::ReadyFrame) {
    use cortexkit_role_tool_provider::call::{step_body, CallStep};

    let call = ledger_edge_fixture(name);
    let args = json!({"path":"README.md","edits":[{"oldString":"a","newString":"b"}]});
    let digest = if same_call {
        composition_digest(&json!({"name":"edit","schema_pin":null,"arguments":args})).unwrap()
    } else {
        "another call".to_owned()
    };
    call.with_conn(|conn| {
        ledger::admit(conn, &call.key, &digest, None, State::DispatchStarted).unwrap();
        assert!(ledger::settle(conn, &call.key, &recorded("old"), "ok", None, 1).unwrap());
    });
    let edit = step_body(
        json!({"name":"edit", "arguments":args, "call_key":call.key.call_key}),
        &CallStep::new("msg", 1, vec![0], vec![]),
    )
    .unwrap();
    call.admit_with_database_wait(
        request(7, &edit),
        &mut persistence::DatabaseWaits::default(),
    );
    let checked = tokio::time::timeout(
        Duration::from_secs(30),
        call.metrics.step_order.next_dispatch(),
    )
    .await
    .expect("a key that names a call must not wait for its step");
    assert!(matches!(checked.resume, step_order::Resume::Replay(_)));
    call.with_conn(|conn| {
        assert_eq!(ledger::sweep(conn, ledger::now_ms()).unwrap(), 1);
        assert!(!ledger::contains_key(conn, &call.key).unwrap());
    });
    (call, checked)
}

#[tokio::test]
async fn a_row_swept_between_step_check_and_admission_is_answered_never_run() {
    for same_call in [true, false] {
        let (mut call, checked) = swept_after_step_check("swept-before-admission", same_call).await;
        call.admit_with_step_and_database_wait(
            checked.frame,
            Some(checked.resume),
            &mut persistence::DatabaseWaits::default(),
        );
        let reply = tokio::select! {
            reply = next_frame(&mut call.replies) => reply,
            _ = call.ready.recv() => panic!("the edit ran without waiting for its step"),
            _ = tokio::time::sleep(Duration::from_secs(30)) => panic!("no answer"),
        };
        assert_eq!(reply.header.ty, FrameType::Error);
        let body: Value = serde_json::from_slice(&reply.body).unwrap();
        if same_call {
            assert_eq!(body["code"], "result_not_retained");
        }
        assert!(
            row(&call.ctx, &call.key).is_none(),
            "no new call was recorded"
        );
        assert!(call.ready.try_recv().is_err());
    }
}

/// Between its key check and its admission a call can wait for something else,
/// such as a policy read, and come back without the check's answer.
#[tokio::test]
async fn a_swept_row_whose_check_answer_was_lost_is_checked_again_and_waits_for_its_step() {
    let (mut call, checked) = swept_after_step_check("swept-answer-lost", true).await;
    call.admit_with_database_wait(checked.frame, &mut persistence::DatabaseWaits::default());
    tokio::select! {
        _ = call.metrics.step_order.wait_for_waiter(route_key(42, 1), 7) => {},
        _ = call.metrics.step_order.next_dispatch() => panic!("the edit left the gate before its step"),
        _ = tokio::time::sleep(Duration::from_secs(30)) => panic!("the edit never reached the gate"),
    }
    assert!(row(&call.ctx, &call.key).is_none());
    assert!(call.ready.try_recv().is_err());
}

#[tokio::test]
async fn keyed_read_waits_for_database_notification_before_durable_admission() {
    let mut call = ledger_edge_fixture("read-during-open");
    // Nothing is scheduled to finish the open until the test publishes readiness.
    call.ctx.mark_database_runtime_initializing_for_test();
    let mut waits = persistence::DatabaseWaits::default();
    call.admit_with_database_wait(keyed_read(7, &call.key.call_key), &mut waits);
    assert!(
        !waits.is_empty(),
        "the read must park while persistence opens"
    );
    assert!(row(&call.ctx, &call.key).is_none());
    assert!(call.ready.try_recv().is_err());
    assert!(call.replies.try_recv().is_err());

    call.ctx.finish_database_runtime(Ok(()));
    let frame = tokio::time::timeout(Duration::from_secs(2), waits.next())
        .await
        .expect("readiness must wake the call before the default budget");
    call.admit_with_database_wait(frame, &mut waits);
    let admitted = tokio::time::timeout(Duration::from_secs(30), call.ready.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(admitted.frame.header.corr, 7);
    assert_eq!(
        row(&call.ctx, &call.key).unwrap().state,
        State::DispatchStarted
    );
    assert!(waits.is_empty());
    assert!(call.replies.try_recv().is_err());
}

#[tokio::test(start_paused = true)]
async fn keyed_read_database_open_budget_expires_before_admission() {
    assert_keyed_read_database_wait_expires(None, None).await;
}

#[tokio::test(start_paused = true)]
async fn keyed_read_resumed_step_wait_stops_at_caller_deadline() {
    assert_keyed_read_database_wait_expires(
        Some(Duration::from_millis(1500)),
        Some(step_order::Resume::Allowed),
    )
    .await;
}

fn deadline_ms(after: Duration) -> u64 {
    (ledger::now_ms() as u64).saturating_add(after.as_millis() as u64)
}

async fn assert_keyed_read_database_wait_expires(
    caller_budget: Option<Duration>,
    step_resume: Option<step_order::Resume>,
) {
    let mut call = ledger_edge_fixture("read-open-deadline");
    call.ctx.mark_database_runtime_initializing_for_test();
    let mut waits = persistence::DatabaseWaits::default();
    let mut body = keyed_read(7, &call.key.call_key).body().unwrap().clone();
    let received_at = tokio::time::Instant::now();
    let receipt_unix_ms = 1_000_000;
    if let Some(budget) = caller_budget {
        body["deadline_ms"] = json!(receipt_unix_ms + budget.as_millis() as u64);
    }
    let mut frame = request(7, &body);
    frame.phase_trace = PhaseTrace::new_with_receipt_clock(received_at.into_std(), receipt_unix_ms);
    call.admit_with_step_and_database_wait(frame, step_resume, &mut waits);
    assert!(!waits.is_empty());
    let deadline = received_at + caller_budget.unwrap_or(persistence::WAIT_BUDGET);
    let timer_tick_slack = Duration::from_millis(10);
    assert!(
        tokio::time::timeout_at(deadline - timer_tick_slack, waits.next_with_step())
            .await
            .is_err()
    );
    let ready = tokio::time::timeout_at(deadline + timer_tick_slack, waits.next_with_step())
        .await
        .expect("the read must resume when its deadline expires even if the store never opens");
    call.admit_with_step_and_database_wait(ready.frame, ready.step_resume, &mut waits);
    assert!(waits.is_empty(), "an expired wait must not park again");

    let reply = next_frame(&mut call.replies).await;
    assert_eq!(reply.frame.header.corr, 7);
    let result: Value = serde_json::from_slice(&reply.frame.body).unwrap();
    let refusal = &result["structuredContent"];
    assert_eq!(refusal["code"], "database_initializing");
    assert_eq!(refusal["retryable"], true);
    assert_eq!(refusal["message"], "Project persistence is still initializing after route bind; retry the tool shortly. No tool operation was performed.");
    assert!(call.ready.try_recv().is_err());
    assert!(row(&call.ctx, &call.key).is_none());
}

#[tokio::test]
async fn keyed_read_database_waits_are_owned_by_stop_and_drain() {
    let mut call = ledger_edge_fixture("read-open-stop-drain");
    call.ctx.mark_database_runtime_initializing_for_test();
    let mut waits = persistence::DatabaseWaits::default();
    let owner =
        cortexkit_role_tool_provider::stop_session::SessionKey::new("direct", "runner", "session");
    let frame = |corr| {
        let mut frame = keyed_read(corr, &call.key.call_key);
        frame.phase_trace.set_stop_owner(Some(owner.clone()));
        frame
    };
    call.admit_with_database_wait(frame(7), &mut waits);
    let stopped = waits.stop_for_owner(&owner);
    assert_eq!(stopped.len(), 1);
    assert_eq!(stopped[0].1, 7);

    call.admit_with_database_wait(frame(8), &mut waits);
    let drained = waits.drain_for_module_drain().unwrap();
    assert_eq!(drained.len(), 1);
    assert_eq!(drained[0].header.corr, 8);
    assert!(waits.held_since().is_empty());
    assert!(row(&call.ctx, &call.key).is_none());
    assert!(call.ready.try_recv().is_err());
    assert!(call.replies.try_recv().is_err());
}

/// Stops a session whose resent key was looked up and found `found`. The gate
/// has not read the lookup, and `since` changed the ledger after it.
async fn stop_after_lookup(
    name: &str,
    found: Option<State>,
    since: impl FnOnce(&rusqlite::Connection, &Key),
) -> (Attaching, Value, LedgerStopOutcome) {
    let mut call = ledger_edge_fixture(name);
    let owner = call.routes[&route_key(42, 1)].clone();
    let candidate = step_order::LedgerCall {
        key: call.key.clone(),
        digest: "digest".into(),
        scope: None,
    };
    let frame = request(7, &stepped_keyed_read(&call.key.call_key));
    let order = call.metrics.step_order.clone();
    let check = order
        .begin_key_check(frame, &owner, candidate)
        .unwrap_or_else(|_| panic!("the gate has room"));
    if let Some(found) = found {
        admit_running(&call.ctx, &call.key);
        if found == State::Settled {
            call.with_conn(|conn| finish_call(conn, &call.key, "done"));
        }
    }
    let row = row(&call.ctx, &call.key);
    order.key_checked(&check, Ok(row.map(ledger::Admission::Repeat)));
    call.with_conn(|conn| since(conn, &call.key));

    let session = stop_session::key_for_route(&owner).unwrap();
    let stopped = order.stop_session(&session).pop().unwrap();
    let stop = call
        .edge
        .stop_step_call(stopped, &call.executor, &call.writer, &call.metrics);
    let outcome = stop.confirmation.unwrap().await.unwrap();
    let reply = next_frame(&mut call.replies).await;
    assert_eq!(reply.frame.header.corr, 7);
    let reply = serde_json::from_slice(&reply.frame.body).unwrap();
    (call, reply, outcome)
}

fn finish_call(conn: &rusqlite::Connection, key: &Key, text: &str) {
    assert!(ledger::settle(conn, key, &recorded(text), "ok", None, ledger::now_ms()).unwrap());
}

fn acknowledge(conn: &rusqlite::Connection, _: &Key) {
    assert_eq!(conn.execute("DELETE FROM call_ledger", []).unwrap(), 1);
}

#[tokio::test]
async fn a_stop_returns_the_result_the_unread_key_lookup_found() {
    let (call, reply, outcome) =
        stop_after_lookup("stop-found-result", Some(State::Settled), acknowledge).await;
    assert_eq!(reply["content"][0]["text"], "done", "{reply}");
    assert!(matches!(outcome, LedgerStopOutcome::Settled));
    assert!(row(&call.ctx, &call.key).is_none());
}

#[tokio::test]
async fn a_stop_records_no_row_for_a_key_that_named_a_running_call() {
    let found = Some(State::DispatchStarted);
    let (call, reply, _) = stop_after_lookup("stop-found-running", found, acknowledge).await;
    assert_eq!(reply["code"], "cancelled", "{reply}");
    assert!(row(&call.ctx, &call.key).is_none());
}

#[tokio::test]
async fn a_stop_returns_the_result_of_a_running_call_that_finished_since_the_lookup() {
    let found = Some(State::DispatchStarted);
    let (_call, reply, outcome) = stop_after_lookup("stop-found-finishing", found, |conn, key| {
        finish_call(conn, key, "done");
    })
    .await;
    assert_eq!(reply["content"][0]["text"], "done", "{reply}");
    assert!(matches!(outcome, LedgerStopOutcome::Settled));
}

#[tokio::test]
async fn a_stop_never_returns_the_result_of_a_later_call_that_reused_the_key() {
    let found = Some(State::DispatchStarted);
    let (call, reply, outcome) = stop_after_lookup("stop-reused-key", found, |conn, key| {
        acknowledge(conn, key);
        ledger::admit(conn, key, "digest", None, State::DispatchStarted).unwrap();
        finish_call(conn, key, "later call");
    })
    .await;
    assert_eq!(reply["code"], "cancelled", "{reply}");
    assert!(matches!(outcome, LedgerStopOutcome::Stopped));
    let later = row(&call.ctx, &call.key).unwrap();
    assert_eq!(later.frame.unwrap().body, recorded("later call").body);
}

#[tokio::test]
async fn a_stop_records_its_row_once_a_briefly_busy_ledger_is_free() {
    let (call, reply, _) = stop_after_lookup("stop-busy-ledger", None, |conn, _| {
        conn.busy_timeout(Duration::ZERO).unwrap();
        let other = rusqlite::Connection::open(conn.path().unwrap()).unwrap();
        other.execute_batch("BEGIN IMMEDIATE").unwrap();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(500));
            other.execute_batch("ROLLBACK").unwrap();
        });
    })
    .await;
    assert_eq!(reply["code"], "not_started", "{reply}");
    let row = row(&call.ctx, &call.key).unwrap();
    assert_eq!(row.outcome.as_deref(), Some("not_started"));
}

#[tokio::test]
async fn a_stop_that_cannot_settle_its_row_leaves_none_for_a_resend_to_wait_on() {
    let (mut call, reply, _) = stop_after_lookup("stop-unsettled", None, |conn, _| {
        conn.execute_batch(
            "CREATE TRIGGER refuse_settlement BEFORE UPDATE ON call_ledger
             BEGIN SELECT RAISE(ABORT, 'settlement fixture failure'); END;",
        )
        .unwrap();
    })
    .await;
    assert!(row(&call.ctx, &call.key).is_none());
    assert_eq!(reply["code"], "cancelled", "{reply}");

    call.with_conn(|conn| {
        conn.execute_batch("DROP TRIGGER refuse_settlement")
            .unwrap();
    });
    call.attach(8);
    let resent = tokio::time::timeout(Duration::from_secs(30), call.ready.recv())
        .await
        .expect("the resend is admitted")
        .unwrap();
    assert_eq!(resent.frame.header.corr, 8);
}

fn recorded(text: &str) -> RecordedFrame {
    RecordedFrame {
        ty: FrameType::Response,
        body: serde_json::to_vec(&json!({"content":[{"type":"text","text":text}]})).unwrap(),
    }
}

#[tokio::test]
async fn connection_close_settles_admitted_undispatched_calls_not_started() {
    let mut call = admitted_call("close-undispatched").await;
    assert_eq!(
        row(&call.ctx, &call.key).unwrap().state,
        State::DispatchStarted
    );
    call.edge.close();
    let settled = wait_for_settled(&call.ctx, &call.key).await;
    assert_eq!(settled.outcome.as_deref(), Some("not_started"));
    assert!(call.replies.try_recv().is_err(), "the connection is gone");
    assert!(call.ready.try_recv().is_err());
}

#[tokio::test]
async fn detached_terminal_whose_projection_fails_still_settles_its_row() {
    let (dir, root) = test_support::test_root("detached-projection-failure");
    let ctx = ledger_ctx(&dir);
    let executor = Arc::new(crate::context::Executor::new());
    executor.register_actor(root.clone(), ctx.clone());
    let key = fixture_key("detached-unprojectable");
    admit_running(&ctx, &key);
    let (edge, _) = LedgerEdge::new();
    edge.calls
        .lock()
        .unwrap()
        .insert((route_key(42, 3), 7), ledger_call(&root, &key, false, true));
    let storage = tempfile::tempdir().unwrap();
    let scope_ctx = crate::test_context(
        Box::new(crate::parser::TreeSitterProvider::new()),
        crate::config::Config {
            storage_dir: Some(storage.path().into()),
            ..Default::default()
        },
    )
    .with_test_checkpoint_store();
    let mut policy = crate::subc::wire::ToolResponsePolicy::from(BindTrust::FirstParty);
    policy.output_scope = Some(Arc::new(crate::output_store::OutputScope::new(
        &scope_ctx,
        "projection-session",
        Some("opencode"),
    )));
    // Projection reparses an oversized text reply under an output scope; a
    // body that is not JSON makes it fail.
    let body = vec![b'x'; crate::tool_output::TEXT_LIMIT + 1];
    let frame = Frame::build(FrameType::Response, control_flags(), 42, 3, 7, body).unwrap();
    let outgoing = WriterFrame::retained_tool_response(frame, policy, None);
    let metrics = Arc::new(DispatchPathMetrics::new());
    let (actual, mut socket) = tokio::sync::mpsc::channel(8);
    let (writer, proxy) = edge.proxy(actual, executor.clone(), metrics.clone());
    send_reliable_writer_frame(&writer, &metrics, outgoing, "test")
        .await
        .unwrap();
    let settled = wait_for_settled(&ctx, &key).await;
    let frame = settled.frame.unwrap();
    let recorded: Value = serde_json::from_slice(&frame.body).unwrap();
    assert_eq!(frame.ty, FrameType::Response);
    assert_eq!(recorded["errorCode"], "outcome_unknown", "{recorded}");
    drop(writer);
    proxy.await.unwrap();
    assert!(
        socket.recv().await.is_none(),
        "a detached call's request was already answered"
    );
}

#[tokio::test]
async fn bash_drain_detaches_ledger_before_reply_and_goodbye() {
    let (dir, root) = test_support::test_root("detach-behind-read");
    let ctx = ledger_ctx(&dir);
    let executor = Arc::new(crate::context::Executor::new());
    executor.register_actor(root.clone(), ctx.clone());
    let key = fixture_key("held-shell");
    admit_running(&ctx, &key);
    let (release, read) = hold_lane(&executor, &root, Lane::PureRead).await;
    let (edge, _) = LedgerEdge::new();
    edge.calls
        .lock()
        .unwrap()
        .insert((route_key(42, 3), 7), ledger_call(&root, &key, true, false));
    let metrics = Arc::new(DispatchPathMetrics::new());
    let (actual, mut socket) = tokio::sync::mpsc::channel(8);
    let (writer, proxy) = edge.proxy(actual, executor.clone(), metrics.clone());
    let route = route_key(42, 3);
    let mut identity = test_support::route_identity(&root, "session");
    let bind = Arc::get_mut(&mut identity.0).unwrap();
    bind.role = RouteRole::ToolProviderV1;
    bind.tool_result_body = true;
    drain_bash(&ctx, &metrics, &writer, route, identity).await;
    let goodbye = build_goodbye_frame(PROTOCOL_VERSION, 42, 3, 0).unwrap();
    send_reliable_writer_frame(&writer, &metrics, goodbye, "test")
        .await
        .unwrap();
    send_reliable_writer_frame(&writer, &metrics, response(50, 1, 9, json!({})), "test")
        .await
        .unwrap();
    // The detach job waits for the root's read; another route's frame must not.
    let first = next_frame(&mut socket).await;
    assert_eq!((first.header.channel, first.header.corr), (50, 9));
    release.send(()).unwrap();
    read.await.unwrap();
    let mut second = next_frame(&mut socket).await;
    assert_eq!(
        (second.header.channel, second.header.corr, second.header.ty),
        (42, 7, FrameType::Response)
    );
    second.prepare_client_delivery().unwrap();
    let result: Value = serde_json::from_slice(second.body()).unwrap();
    assert!(result.get("held").is_none(), "{result}");
    assert_ne!(result["isError"], true, "{result}");
    let message = result["content"][0]["text"].as_str().unwrap();
    assert_eq!(message, DRAIN_MESSAGE);
    assert_eq!(result["structuredContent"]["task_id"], DRAIN_TASK);
    assert_eq!(result["structuredContent"]["status"], "running");
    assert_eq!(result["structuredContent"]["output"], message);
    assert_eq!(result["structuredContent"]["mode"], "pipes");
    let row = row(&ctx, &key).unwrap();
    assert_eq!(row.state, State::DispatchStarted);
    let db = ctx.db().unwrap();
    assert!(db
        .lock()
        .unwrap()
        .query_row(
            "SELECT recovered FROM call_ledger WHERE carrier=?1 AND call_key=?2",
            rusqlite::params![key.carrier, key.call_key],
            |r| r.get::<_, bool>(0),
        )
        .unwrap());
    assert_eq!(next_frame(&mut socket).await.header.ty, FrameType::Goodbye);
    drop(writer);
    proxy.await.unwrap();
}

/// AFT may stop right after the drain reply. The reply promises a completion
/// notice, so the command must be saved as owing one before the reply is out.
/// A command that its run owns gets no notice.
#[tokio::test]
async fn bash_drain_saves_the_promised_notice_before_the_reply_leaves() {
    for (run_scoped, notice_owed) in [(false, true), (true, false)] {
        let (dir, ctx, task) = crate::tools_test_support::wait_fixture(None);
        let ctx = Arc::new(ctx);
        ctx.set_db(Arc::new(crate::db::DbMutex::new(
            crate::db::open(&dir.path().join("aft.db")).unwrap(),
        )));
        let root = ProjectRootId::from_path(dir.path()).unwrap();
        let executor = Arc::new(crate::context::Executor::new());
        executor.register_actor(root.clone(), ctx.clone());
        let key = fixture_key("promised-notice");
        admit_running(&ctx, &key);
        ledger::link_task(&ctx.db().unwrap().lock().unwrap(), &key, task.task_id()).unwrap();
        let route = route_key(42, 3);
        let (edge, _) = LedgerEdge::new();
        edge.calls
            .lock()
            .unwrap()
            .insert((route, 7), ledger_call(&root, &key, true, false));
        let (out, mut socket) = tokio::sync::mpsc::channel(8);
        let (writer, proxy) = edge.proxy(out, executor, Arc::new(DispatchPathMetrics::new()));
        let registry = ctx.bash_background();
        let mut identity = test_support::route_identity(&root, task.session_id());
        Arc::get_mut(&mut identity.0).unwrap().role = RouteRole::ToolProviderV1;
        // Only the reply is sent. The module loop's own promotion of the task
        // runs beside it and may lose the race against AFT's exit.
        let reply = bash::build_drain_detach_reply(
            &drain::BashDetachTarget {
                reply_cache: registry.drain_reply_cache(task.task_id(), task.session_id()),
                run_scoped,
                task_id: task.task_id().into(),
                session_id: task.session_id().into(),
                wait_mode: false,
                worker_session: false,
                server_completion: true,
                late_results: false,
                registry: registry.clone(),
                request_id: "bash-at-restart".into(),
                ver: PROTOCOL_VERSION,
                flags: control_flags(),
                format_context: Default::default(),
            },
            &identity,
            route,
            7,
        )
        .unwrap();
        writer.send(reply).await.unwrap();
        assert_eq!(next_frame(&mut socket).await.header.ty, FrameType::Response);

        let saved = crate::bash_background::persistence::read_task(&task.paths().json).unwrap();
        assert_eq!(saved.notify_on_completion, notice_owed, "{run_scoped}");
        assert_eq!(saved.completion_delivered, !notice_owed, "{run_scoped}");
        drop(writer);
        proxy.await.unwrap();
    }
}

const DRAIN_TASK: &str = "bash-00000000000000aa";
const DRAIN_MESSAGE: &str = "call detached; command still running in the background as bash-00000000000000aa. A completion reminder will be delivered automatically; use bash_status({ taskId: \"bash-00000000000000aa\" }) to inspect output or bash_kill({ taskId: \"bash-00000000000000aa\" }) to terminate.\nDetached because AFT is restarting.\nThis task has no kill deadline.";

async fn drain_bash(
    ctx: &crate::context::AppContext,
    metrics: &DispatchPathMetrics,
    writer: &WriterSender,
    route: RouteChannel,
    identity: RouteIdentity,
) {
    let registry = ctx.bash_background();
    metrics.held_bash_calls.insert(route, 7);
    metrics
        .held_bash_calls
        .set_phase(route, 7, drain::BashHoldPhase::Foreground);
    metrics.held_bash_calls.set_detach_target(
        route,
        7,
        drain::BashDetachTarget {
            reply_cache: registry.drain_reply_cache(DRAIN_TASK, &identity.session),
            run_scoped: false,
            task_id: DRAIN_TASK.into(),
            session_id: identity.session.clone(),
            wait_mode: false,
            worker_session: false,
            server_completion: true,
            late_results: identity.held_reply,
            registry: registry.clone(),
            request_id: "bash-at-restart".into(),
            ver: PROTOCOL_VERSION,
            flags: control_flags(),
            format_context: Default::default(),
        },
    );
    assert_eq!(
        bash::answer_held_bash_calls_from_module_loop(
            writer,
            &HashMap::from([(route, identity)]),
            metrics,
            true,
        )
        .await
        .unwrap(),
        1
    );
}

#[tokio::test]
async fn bash_drain_preserves_the_bridge_detached_error() {
    let (_dir, root) = test_support::test_root("bridge-drain-detach");
    let ctx = test_support::test_ctx();
    let metrics = DispatchPathMetrics::new();
    let (writer, mut socket) = tokio::sync::mpsc::channel(8);
    drain_bash(
        &ctx,
        &metrics,
        &writer,
        route_key(42, 3),
        test_support::route_identity(&root, "session"),
    )
    .await;
    let reply = next_frame(&mut socket).await;
    assert_eq!(reply.header.ty, FrameType::Error);
    assert_eq!(
        serde_json::from_slice::<Value>(reply.body()).unwrap(),
        json!({
            "code": "detached", "message": DRAIN_MESSAGE,
            "detail": {"task_id": DRAIN_TASK, "late_results": false},
        })
    );
}

#[tokio::test]
async fn bash_drain_after_held_reply_preserves_the_one_late_result() {
    crate::subc::lower_hooks::register();
    let (dir, root) = test_support::test_root("bash-drain-after-held");
    let ctx = ledger_ctx(&dir);
    let executor = Arc::new(crate::context::Executor::new());
    executor.register_actor(root.clone(), ctx.clone());
    let key = fixture_key("already-held");
    let route = route_key(42, 3);
    let held = consent::held_frame(PROTOCOL_VERSION, route, 7, control_flags()).unwrap();
    {
        let db = ctx.db().unwrap();
        let conn = db.lock().unwrap();
        let scope = ledger::ScopeIdentity {
            owner: key.carrier.clone(),
            scope_ref: "session".into(),
            scope_epoch: 1,
        };
        ledger::admit(&conn, &key, "digest", Some(&scope), State::Prepared).unwrap();
        assert!(ledger::hold_permission(&conn, &key, &held.body, false).unwrap());
        assert!(ledger::transition(&conn, &key, State::Prepared, State::Authorized).unwrap());
        assert!(
            ledger::transition(&conn, &key, State::Authorized, State::DispatchStarted).unwrap()
        );
        ledger::link_task(&conn, &key, DRAIN_TASK).unwrap();
    }
    let (edge, _) = LedgerEdge::new();
    edge.calls
        .lock()
        .unwrap()
        .insert((route, 7), ledger_call(&root, &key, true, false));
    let metrics = Arc::new(DispatchPathMetrics::new());
    let (out, mut socket) = tokio::sync::mpsc::channel(8);
    let (writer, proxy) = edge.proxy(out, executor, metrics.clone());
    send_reliable_writer_frame(&writer, &metrics, held, "test")
        .await
        .unwrap();
    assert!(next_frame(&mut socket).await.held_reply);

    let mut identity = test_support::route_identity(&root, "session");
    let bind = Arc::get_mut(&mut identity.0).unwrap();
    bind.role = RouteRole::ToolProviderV1;
    bind.held_reply = true;
    drain_bash(&ctx, &metrics, &writer, route, identity).await;
    let goodbye = build_goodbye_frame(PROTOCOL_VERSION, 42, 3, 0).unwrap();
    send_reliable_writer_frame(&writer, &metrics, goodbye, "test")
        .await
        .unwrap();
    assert_eq!(
        next_frame(&mut socket).await.header.ty,
        FrameType::Goodbye,
        "the route already saw its final held reply"
    );
    drop(writer);
    proxy.await.unwrap();
    assert!(socket.recv().await.is_none());

    let db = ctx.db().unwrap();
    let conn = db.lock().unwrap();
    let finished = recorded("command finished");
    // The permission hold leaves settlement to the attached caller. Drain
    // must switch settlement to the terminal task write without replying again.
    let write = ledger::observe_task_with_tool_result_source(
        &conn,
        &key.carrier,
        &key.call_key,
        DRAIN_TASK,
        Some(&finished),
        "ok",
        None,
        None,
    )
    .unwrap();
    assert!(
        write.delivered_held_result,
        "the already-held call must settle through its task"
    );
    let page: Value = serde_json::from_slice(
        &ledger::late_results(
            &conn,
            &key.carrier,
            "restart",
            None,
            None,
            ledger::now_ms(),
            1_000_000,
        )
        .unwrap()
        .unwrap(),
    )
    .unwrap();
    let entries = page["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 1, "{page}");
    assert_eq!(entries[0]["kind"], "result");
    assert_eq!(
        entries[0]["result"]["content"][0]["text"],
        "command finished"
    );
    assert!(entries[0]["result"].get("held").is_none());
}

#[tokio::test]
async fn route_goodbye_waits_for_its_keyed_terminal_settlement() {
    let (dir, root) = test_support::test_root("goodbye-after-terminal");
    let ctx = ledger_ctx(&dir);
    let executor = Arc::new(crate::context::Executor::new());
    executor.register_actor(root.clone(), ctx.clone());
    let key = fixture_key("reclaimed");
    admit_running(&ctx, &key);
    let (edge, _) = LedgerEdge::new();
    edge.calls.lock().unwrap().insert(
        (route_key(42, 3), 7),
        ledger_call(&root, &key, false, false),
    );
    // Hold the CallLedger lane so the terminal's settlement stays pending.
    let (release, held) = hold_lane(&executor, &root, Lane::CallLedger).await;
    let metrics = Arc::new(DispatchPathMetrics::new());
    let (actual, mut socket) = tokio::sync::mpsc::channel(8);
    let (writer, proxy) = edge.proxy(actual, executor.clone(), metrics.clone());
    let terminal = build_error_frame(
        PROTOCOL_VERSION,
        42,
        3,
        7,
        control_flags(),
        "outcome_unknown",
        "root reclaimed",
    )
    .unwrap();
    send_reliable_writer_frame(&writer, &metrics, terminal, "test")
        .await
        .unwrap();
    let goodbye = build_goodbye_frame(PROTOCOL_VERSION, 42, 3, 0).unwrap();
    send_reliable_writer_frame(&writer, &metrics, goodbye, "test")
        .await
        .unwrap();
    send_reliable_writer_frame(&writer, &metrics, response(42, 3, 8, json!({})), "test")
        .await
        .unwrap();
    send_reliable_writer_frame(&writer, &metrics, response(50, 1, 9, json!({})), "test")
        .await
        .unwrap();
    // Another route is not held behind this route's settlement.
    let first = next_frame(&mut socket).await;
    assert_eq!((first.header.channel, first.header.corr), (50, 9));
    assert!(
        tokio::time::timeout(Duration::from_millis(100), socket.recv())
            .await
            .is_err(),
        "the Goodbye must wait for the route's pending terminal"
    );
    release.send(()).unwrap();
    held.await.unwrap();
    let order: Vec<_> = [
        next_frame(&mut socket).await,
        next_frame(&mut socket).await,
        next_frame(&mut socket).await,
    ]
    .iter()
    .map(|frame| (frame.header.ty, frame.header.corr))
    .collect();
    assert_eq!(
        order,
        [
            (FrameType::Error, 7),
            (FrameType::Goodbye, 0),
            (FrameType::Response, 8)
        ]
    );
    drop(writer);
    proxy.await.unwrap();
}

#[tokio::test]
async fn attached_repeat_whose_row_is_gone_or_reused_answers_not_retained() {
    for reuse in [false, true] {
        let mut call = admitted_call(if reuse {
            "attach-reused"
        } else {
            "attach-gone"
        })
        .await;
        call.attach(8);
        // Let the repeat read its running row once before the row changes.
        tokio::time::sleep(Duration::from_millis(50)).await;
        call.with_conn(|conn| {
            let now = ledger::now_ms();
            ledger::settle(conn, &call.key, &recorded("ORIGINAL"), "ok", None, now).unwrap();
            // An acknowledgement deletes the settled row and frees its key.
            assert!(ledger::drop_entry(conn, &call.key).unwrap());
            if reuse {
                ledger::admit(conn, &call.key, "other", None, State::DispatchStarted).unwrap();
                let other = recorded("ANOTHER CALL'S RESULT");
                ledger::settle(conn, &call.key, &other, "ok", None, now).unwrap();
            }
        });
        let reply = next_frame(&mut call.replies).await;
        assert_eq!((reply.header.corr, reply.header.ty), (8, FrameType::Error));
        let body: Value = serde_json::from_slice(&reply.body).unwrap();
        assert_eq!(body["code"], "result_not_retained", "reuse={reuse}: {body}");
        assert_eq!(
            body["detail"]["outcome"], "unknown",
            "reuse={reuse}: {body}"
        );
        assert!(call.replies.try_recv().is_err(), "one terminal per request");
    }
}

#[tokio::test]
async fn attached_repeat_wakes_on_settlement_instead_of_polling() {
    let mut call = admitted_call("attach-wakes").await;
    let timeout = Duration::from_secs(30);
    let waiting = call
        .edge
        .attach_wait_without_poll
        .get_or_init(Default::default);
    call.attach(8);
    // Settle only after the repeat reads the running row. With the fallback
    // poll disabled, it must receive a settlement notification to read again.
    tokio::time::timeout(timeout, waiting.notified())
        .await
        .expect("the repeat must wait on the running row");
    call.with_conn(|conn| {
        let now = ledger::now_ms();
        assert!(ledger::settle(conn, &call.key, &recorded("ORIGINAL"), "ok", None, now).unwrap());
    });
    let reply = tokio::time::timeout(timeout, call.replies.recv())
        .await
        .expect("settlement must wake the attached repeat without polling")
        .expect("the writer must stay open");
    assert_eq!(
        (reply.header.corr, reply.header.ty),
        (8, FrameType::Response)
    );
    assert!(String::from_utf8_lossy(&reply.body).contains("ORIGINAL"));
}

#[tokio::test]
async fn attached_repeats_per_key_are_capped_with_a_retryable_refusal() {
    let mut call = admitted_call("attach-cap").await;
    for corr in 8..8 + 16 {
        call.attach(corr);
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        call.replies.try_recv().is_err(),
        "16 repeats may wait together"
    );
    call.attach(100);
    let reply = next_frame(&mut call.replies).await;
    assert_eq!(
        (reply.header.corr, reply.header.ty),
        (100, FrameType::Error)
    );
    let body: Value = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(body["code"], "database_unavailable", "{body}");
    assert_eq!(body["detail"]["retryable"], true, "{body}");
    assert!(call.replies.try_recv().is_err());
}

#[tokio::test]
async fn proxy_parses_each_body_at_most_once_and_never_a_flagged_hold() {
    let (dir, root) = test_support::test_root("proxy-parses");
    let ctx = ledger_ctx(&dir);
    let executor = Arc::new(crate::context::Executor::new());
    executor.register_actor(root.clone(), ctx.clone());
    let held_key = fixture_key("held");
    let done_key = fixture_key("done");
    admit_running(&ctx, &done_key);
    let (edge, _) = LedgerEdge::new();
    {
        let mut calls = edge.calls.lock().unwrap();
        calls.insert(
            (route_key(42, 3), 7),
            ledger_call(&root, &held_key, false, false),
        );
        calls.insert(
            (route_key(42, 3), 11),
            ledger_call(&root, &done_key, false, false),
        );
    }
    let metrics = Arc::new(DispatchPathMetrics::new());
    let (actual, mut socket) = tokio::sync::mpsc::channel(8);
    let (writer, proxy) = edge.proxy(actual, executor.clone(), metrics.clone());
    PROXY_BODY_PARSES.with(|parses| parses.set(0));
    let hold = consent::held_frame(PROTOCOL_VERSION, route_key(42, 3), 7, control_flags()).unwrap();
    send_reliable_writer_frame(&writer, &metrics, hold, "test")
        .await
        .unwrap();
    let forwarded = next_frame(&mut socket).await;
    assert!(forwarded.held_reply);
    assert_eq!(PROXY_BODY_PARSES.with(|parses| parses.get()), 0);
    assert!(
        edge.calls.lock().unwrap()[&(route_key(42, 3), 7)].detached,
        "a permission hold still detaches its call"
    );
    let plain = response(
        50,
        1,
        9,
        json!({"content":[{"type":"text","text":"plain"}]}),
    );
    send_reliable_writer_frame(&writer, &metrics, plain, "test")
        .await
        .unwrap();
    next_frame(&mut socket).await;
    assert_eq!(PROXY_BODY_PARSES.with(|parses| parses.get()), 0);
    let terminal = response(
        42,
        3,
        11,
        json!({"content":[{"type":"text","text":"done"}]}),
    );
    send_reliable_writer_frame(&writer, &metrics, terminal, "test")
        .await
        .unwrap();
    assert_eq!(next_frame(&mut socket).await.header.corr, 11);
    assert_eq!(PROXY_BODY_PARSES.with(|parses| parses.get()), 1);
    drop(writer);
    proxy.await.unwrap();
}

#[test]
fn route_close_tells_attached_repeats_the_call_keeps_running() {
    let (edge, _) = LedgerEdge::new();
    let route = route_key(42, 1);
    for (corr, attached) in [(7u64, false), (8u64, true)] {
        let decoded = keyed_read(corr, "shared-call");
        edge.waiting.lock().unwrap().insert(
            (route, corr),
            LedgerWait {
                admission: crate::subc::AdmissionWait::from_decoded(&decoded, "read"),
                cancel: crate::subc::PersistentCancelSignal::new(),
                terminal_claim: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                undispatched: None,
                attached_repeat: attached,
                drained: false,
                stop_report: None,
                custody_identity: None,
            },
        );
    }
    let frames = edge.release_route_admissions(route).unwrap();
    assert_eq!(frames.len(), 2, "each wait owes exactly one terminal");
    let mut plain = None;
    let mut attached = None;
    for frame in &frames {
        assert_eq!(frame.header.ty, FrameType::Error, "{frame:?}");
        let body: Value = serde_json::from_slice(&frame.body).unwrap();
        assert_eq!(body["code"], "route_released", "{body}");
        match frame.header.corr {
            7 => plain = Some(body["message"].as_str().unwrap().to_owned()),
            8 => attached = Some(body["message"].as_str().unwrap().to_owned()),
            corr => panic!("unexpected terminal corr={corr}"),
        }
    }
    assert_eq!(
        plain.as_deref(),
        Some("route released before execution; the tool did not run"),
    );
    assert_eq!(
        attached.as_deref(),
        Some("this request stopped waiting; the call itself was not affected"),
    );
    assert!(edge.waiting.lock().unwrap().is_empty());
}

#[path = "ledger_call_cost_tests.rs"]
mod call_cost;

/// A held watch's result goes straight to its ledger row, so nothing would
/// remove its call from the tables once its route has ended.
#[test]
fn route_end_stops_tracking_a_held_watch_and_keeps_an_unheld_one() {
    use crate::commands::bash_watch::{restart, YieldSignal};
    let (dir, root) = test_support::test_root("call-yield-route-end");
    let ctx = ledger_ctx(&dir);
    let (edge, _) = LedgerEdge::new();
    let (route, active) = (route_key(42, 1), ActiveToolCalls::default());
    let metrics = DispatchPathMetrics::new();
    let mut pending = PendingSubcResponses::default();
    let watch = |corr: u64| {
        let signal = Arc::new(YieldSignal::default());
        crate::tools_test_support::install_watch_wait_fixture(
            &signal,
            crate::subc::call_yield::WatchWait::new(
                ctx.clone(),
                serde_json::from_value(json!({"id":"watch", "command":"bash_watch"})).unwrap(),
                crate::blocking_wait::ReplyBudget::new(Instant::now(), None),
                10_000,
            ),
        );
        let key = fixture_key(&format!("watch-{corr}"));
        let mut calls = edge.calls.lock().unwrap();
        calls.insert((route, corr), ledger_call(&root, &key, false, true));
        signal
    };
    let (held, unheld) = (watch(1), watch(2));
    assert!(restart::reserve_watch_hold(&held));
    let mut cancellations = Vec::new();
    for (corr, signal) in [(1, &held), (2, &unheld)] {
        let cancellation = crate::executor::JobCancellation::new();
        pending.register(PendingSubcResponse {
            io_budget: None,
            route,
            corr,
            flags: control_flags(),
            ver: PROTOCOL_VERSION,
            root: root.clone(),
            session_id: "session".into(),
            bare_name: "bash_watch".into(),
            format_context: crate::subc_format::FormatContext::default(),
            bind_trust: BindTrust::FirstParty,
            pending: PendingResponse::polling(
                "watch".into(),
                "session".into(),
                "bash_watch".into(),
                Box::new(|_| None),
            )
            .with_cancellation(cancellation.clone()),
            ledger_key: None,
            custody_identity: None,
            watch: Some(DeferredWatch {
                signal: signal.clone(),
                identity: test_support::route_identity(&root, "session"),
            }),
            surface_downgraded: false,
            phase_trace: PhaseTrace::new(Instant::now()),
            held_since: Instant::now(),
        });
        active.lock().unwrap().insert(
            (route, corr),
            ActiveToolCall {
                root_id: root.clone(),
                stop_key: None,
                cancellation: cancellation.clone(),
                detach_policy: RouteDetachPolicy::ReplyCustody,
                tool: "bash_watch".into(),
                started_at: Instant::now(),
                request: test_support::test_request_meta(),
                answering: false,
            },
        );
        cancellations.push(cancellation);
    }

    pending.end_route_watches(route, &active, &metrics, Some(&edge));

    let left: Vec<_> = pending.entries.iter().map(|entry| entry.corr).collect();
    assert_eq!(left, [2]);
    assert!(pending.entries[0].custody_identity.is_some());
    let requested = crate::tools_test_support::watch_yield_requested;
    assert!(!requested(&held) && requested(&unheld));
    assert!(!cancellations
        .iter()
        .any(|cancellation| cancellation.cancel_already_requested()));
    assert!(!active_tool_call_is_registered(&active, route, 1));
    assert!(active_tool_call_is_registered(&active, route, 2));
    assert!(!edge.mark_withdrawn(route, 1), "the held call is forgotten");
    assert!(edge.mark_withdrawn(route, 2));
    assert!(
        !restart::reserve_watch_hold(&unheld),
        "a watch asked to answer can't be held"
    );
}
