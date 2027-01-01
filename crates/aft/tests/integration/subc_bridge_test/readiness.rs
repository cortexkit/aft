use std::{path::Path, time::Duration};

use aft::{config::IndexKind, context::Executor, db, path_identity::ProjectRootId};
use aft_subc::testing::supported_service_ack;
use serde_json::{json, Value};
use subc_client_rs::config::{ConfigGetReply, ConfigStatus, ConfigView};
use subc_protocol::manifest::ProviderRole;
use subc_protocol::session::{
    ModuleControlRequest, ModuleControlRequestFromModule, ModuleControlResponseToModule,
};
use subc_protocol::{Frame, FrameType, ModuleHelloBody};
use subc_transport::authenticate_server;
use tokio::net::TcpStream;

#[path = "personal.rs"]
pub(super) mod personal;

use super::{
    control_flags, expect_health_check_report, expect_route_bind_ack, open_fake_daemon_session,
    read_any_frame_timeout, send_connection_goodbye, send_control_request, send_frame,
    send_route_bind_with_doc, service_peer, FakeDaemonInput, FakeDaemonSession,
    FAKE_DAEMON_VERSION,
};

#[path = "damaged_database.rs"]
mod damaged_database;
#[path = "module_process.rs"]
mod module_process;

pub(super) async fn drive_pending_bind_health_daemon(input: FakeDaemonInput) {
    let FakeDaemonSession {
        mut stream,
        slow_root,
        state,
        ..
    } = open_fake_daemon_session(input).await;

    let started_before = state.begin_slow_configure_wave();
    send_route_bind_with_doc(
        &mut stream,
        11,
        110,
        &slow_root,
        json!({
            "indexes": { "trigram": false, "semantic": false, "callgraph": false },
            "inspect": { "enabled": false },
            "subc_test_slow_configure": true,
        }),
    )
    .await;
    service_peer::serve_project_config(&mut stream).await;
    state.wait_until("pending bind configure started", |inner| {
        inner.slow_configure_started > started_before
    });
    tokio::time::sleep(Duration::from_millis(20)).await;

    send_control_request(&mut stream, 111, ModuleControlRequest::HealthCheck {}).await;
    let report = expect_health_check_report(&mut stream, 111).await;
    let metrics = report.metrics.expect("health check metrics");
    let pending_binds = metrics
        .pointer("/dispatch_path/pending_binds")
        .unwrap_or_else(|| panic!("missing pending_binds in health metrics: {metrics}"));
    assert_eq!(pending_binds.get("count").and_then(Value::as_u64), Some(1));
    assert!(
        pending_binds
            .get("oldest_age_ms")
            .and_then(Value::as_u64)
            .is_some_and(|age| age > 0),
        "pending bind should report a non-zero age: {pending_binds:?}"
    );

    state.release_slow_configures();
    expect_route_bind_ack(&mut stream, 110).await;
    send_connection_goodbye(&mut stream).await;
}

pub(super) fn runner_principal() -> subc_protocol::Principal {
    subc_protocol::Principal::Reserved {
        module_id: "llm-runner".into(),
    }
}

pub(super) async fn open_healthy_fake_daemon_session(input: FakeDaemonInput) -> FakeDaemonSession {
    open_fake_daemon_with_user_view(
        input,
        json!({
            "indexes": {"trigram": false, "semantic": false, "callgraph": false},
            "inspect": {"enabled": false},
            "storage": {"cache_dir": {"kind": "main_disk"}},
        }),
    )
    .await
}

async fn open_fake_daemon_with_user_view(
    input: FakeDaemonInput,
    effective: Value,
) -> FakeDaemonSession {
    let (mut session, _) = open_fake_daemon_session_starting(input, &[], true).await;
    let stream = &mut session.stream;
    reply_to_settings(stream, "config.declare", json!({"op": "config.declare"})).await;
    let active = ConfigView::new(
        1,
        effective,
        Default::default(),
        vec![],
        ConfigStatus::Active,
    );
    reply_to_settings(
        stream,
        "config.get",
        json!(ConfigGetReply::new(Some(active), None)),
    )
    .await;
    let catalog = read_any_frame_timeout(stream, "initial settings catalog").await;
    assert_eq!(catalog.header.ty, FrameType::Request);
    assert_eq!(catalog.header.channel, 0);
    let body: Value = serde_json::from_slice(&catalog.body).expect("initial settings catalog body");
    assert_eq!(body["op"], "catalog.update");
    assert_eq!(body["ready"], false);
    ack_catalog_update(stream, catalog.header.corr).await;
    let (corr, _) = read_ready_catalog_update(stream).await;
    ack_catalog_update(stream, corr).await;
    wait_for_settings_ready(stream).await;
    session
}

#[test]
fn subc_local_history_transfer_replays_detached_omission_after_reenable() {
    super::run_subc_bridge_production_test(
        "subc_local_history_transfer_replays_detached_omission_after_reenable",
        Duration::from_secs(60),
        drive_local_history_transfer,
        |_, _, _| {},
    );
}

async fn drive_local_history_transfer(input: FakeDaemonInput) {
    use super::{
        expect_error_frame, expect_route_bind_ack, send_management_request,
        send_management_route_bind,
    };
    use subc_protocol::Principal;

    let storage = input.user_config_path.parent().unwrap().to_path_buf();
    let mut effective = json!({
        "backup": {"enabled": false},
        "indexes": {"trigram": false, "semantic": false, "callgraph": false},
        "inspect": {"enabled": false},
    });
    let FakeDaemonSession {
        mut stream,
        root1,
        executor,
        app,
        ..
    } = open_fake_daemon_with_user_view(input, effective.clone()).await;
    let source = storage
        .join("opencode/backups")
        .join(aft::backup::hash_session("old-chat"));
    let target = storage
        .join("runner/backups")
        .join(aft::backup::hash_session("new-chat"));
    for (name, dir) in [("source", &source), ("target", &target)] {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("sentinel"), name).unwrap();
    }
    send_management_route_bind(
        &mut stream,
        2,
        20,
        Some(Principal::Reserved {
            module_id: "prefrontal".into(),
        }),
    )
    .await;
    expect_route_bind_ack(&mut stream, 20).await;
    assert_eq!(
        executor.actor_count(),
        0,
        "management call must stay detached"
    );
    let copy = json!({"op":"agent_data.copy_session","params":{
        "request_key":"detached-local-history",
        "from":{"harness":"opencode", "session":"old-chat"},
        "to":{"harness":"runner", "session":"new-chat"},
        "folder":root1,
    }});
    let mut expected = json!({"done":{
        "undo_files":0, "undo_entries":0, "checkpoints":0,
        "dropped":{}, "already_done":false, "omitted":"history_off",
    }});
    send_management_request(&mut stream, 2, 21, copy.clone()).await;
    assert_eq!(
        local_history_transfer_response(&mut stream, 21).await,
        expected
    );

    effective["backup"]["enabled"] = json!(true);
    send_frame(
        &mut stream,
        Frame::build(
            FrameType::Push,
            control_flags(),
            0,
            0,
            0,
            serde_json::to_vec(
                &json!({"op":"config.changed", "generation":2, "fields":["/backup/enabled"]}),
            )
            .unwrap(),
        )
        .unwrap(),
    )
    .await;
    let active = ConfigView::new(
        2,
        effective,
        Default::default(),
        vec![],
        ConfigStatus::Active,
    );
    reply_to_settings(
        &mut stream,
        "config.get",
        json!(ConfigGetReply::new(Some(active), None)),
    )
    .await;

    use aft::harness::Harness;
    tokio::time::timeout(Duration::from_secs(10), async {
        while app
            .admit_history_transfer(&storage, &Harness::Opencode, Some(&Harness::Runner))
            .require_generation()
            .is_err()
        {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("detached enable committed and published");
    send_management_request(&mut stream, 2, 22, copy.clone()).await;
    expected["done"]["already_done"] = json!(true);
    assert_eq!(
        local_history_transfer_response(&mut stream, 22).await,
        expected
    );

    let mut conflict = copy;
    conflict["params"]["to"]["session"] = json!("other-chat");
    send_management_request(&mut stream, 2, 23, conflict).await;
    expect_error_frame(&mut stream, 2, 23, "request_key_conflict").await;
    for (name, dir) in [("source", &source), ("target", &target)] {
        assert_eq!(std::fs::read_to_string(dir.join("sentinel")).unwrap(), name);
        assert_eq!(std::fs::read_dir(dir).unwrap().count(), 1);
    }
    assert_eq!(executor.actor_count(), 0);
    send_connection_goodbye(&mut stream).await;
}

async fn local_history_transfer_response(stream: &mut TcpStream, corr: u64) -> Value {
    let frame = super::read_frame_timeout(stream, "copy session reply").await;
    assert_eq!(frame.header.ty, FrameType::Response);
    assert_eq!((frame.header.channel, frame.header.corr), (2, corr));
    serde_json::from_slice(&frame.body).unwrap()
}

#[test]
fn subc_standing_managed_user_view_builds_and_retires_without_a_bind() {
    super::run_subc_bridge_production_test(
        "subc_standing_managed_user_view_builds_and_retires_without_a_bind",
        Duration::from_secs(60),
        |input| async move {
            let root = input.callgraph_root.clone();
            let db = input.user_config_path.with_file_name("aft.db");
            let effective = standing_user_config(&root);
            let FakeDaemonSession {
                mut stream,
                executor,
                ..
            } = open_fake_daemon_with_user_view(input, effective.clone()).await;
            wait_for_standing_pass(&db, &root).await;

            send_frame(
                &mut stream,
                Frame::build(
                    FrameType::Push,
                    control_flags(),
                    0,
                    0,
                    0,
                    serde_json::to_vec(
                        &json!({"op":"config.changed", "generation":2, "fields":["/index/roots"]}),
                    )
                    .unwrap(),
                )
                .unwrap(),
            )
            .await;
            let mut effective = effective;
            effective["index"]["roots"] = json!([]);
            reply_to_settings(&mut stream, "config.get", json!({
                "op": "config.get",
                "pending": {"generation": 2, "effective": effective, "sources": {}, "layers": [], "status": "pending", "attempt": 1},
            })).await;
            let applied = read_any_frame_timeout(&mut stream, "config.applied").await;
            let body: Value = serde_json::from_slice(&applied.body).unwrap();
            assert_eq!(body["op"], "config.applied");
            assert_eq!(body["result"], "ack", "{body}");
            send_frame(
                &mut stream,
                Frame::build(
                    FrameType::Response,
                    control_flags(),
                    0,
                    0,
                    applied.header.corr,
                    br#"{"op":"config.applied"}"#.to_vec(),
                )
                .unwrap(),
            )
            .await;

            wait_for_standing_retirement(&db, &root, &executor).await;
            send_connection_goodbye(&mut stream).await;
        },
        |_, _, _| {},
    );
}

fn standing_user_config(root: &Path) -> Value {
    json!({
        "index": {"roots": [{"path": root, "indexes": ["search"]}]},
        "storage": {"cache_dir": {"kind": "main_disk"}},
    })
}

async fn wait_for_standing_pass(db: &Path, root: &Path) {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if let Ok(conn) = db::open_readonly(db) {
                match db::standing_roots::needs_strict_verify(
                    &conn,
                    root.to_str().unwrap(),
                    IndexKind::Search,
                ) {
                    Ok(Some(false)) => return,
                    Ok(_) => {}
                    // The database can open before the daemon creates this table.
                    Err(db::standing_roots::StandingRootError::Sqlite(
                        rusqlite::Error::SqliteFailure(_, Some(message)),
                    )) if message == "no such table: standing_root_freshness" => {}
                    Err(error) => panic!("reading standing root freshness: {error}"),
                }
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("the standing maintenance pass must verify the configured root without any route bind");
}

async fn wait_for_standing_retirement(db: &Path, root: &Path, executor: &Executor) {
    let root_id = ProjectRootId::from_path(root).unwrap();
    let conn = db::open_readonly(db).unwrap();
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if executor.actor_context(&root_id).is_none()
                && db::standing_roots::get_standing_root(&conn, root.to_str().unwrap())
                    .unwrap()
                    .is_none()
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect(
        "removing the standing root must retire its actor and database entry without a route bind",
    );
}

pub(super) async fn wait_for_settings_ready(stream: &mut TcpStream) {
    // The catalog ACK wakes the readiness task. Until that task opens the
    // settings gate, a route bind can still be refused as module_warming.
    // Only the normal health handler reports root_count; its status need not be Ok.
    tokio::time::timeout(Duration::from_secs(15), async {
        for corr in 100_000.. {
            send_control_request(stream, corr, ModuleControlRequest::HealthCheck {}).await;
            let report = expect_health_check_report(stream, corr).await;
            let metrics = report.metrics.expect("settings readiness probe metrics");
            if metrics.get("root_count").is_some() {
                return;
            }
            assert_eq!(metrics["settings"]["ready"], false, "{metrics}");
        }
    })
    .await
    .expect("settings gate opens after the ready catalog ACK");
}

async fn reply_to_settings(stream: &mut TcpStream, op: &str, reply: Value) {
    let request = read_any_frame_timeout(stream, op).await;
    assert_eq!(request.header.ty, FrameType::Request);
    assert_eq!(request.header.channel, 0);
    let body: Value = serde_json::from_slice(&request.body).expect("settings request body");
    assert_eq!(body["op"], op);
    send_frame(
        stream,
        Frame::build(
            FrameType::Response,
            control_flags(),
            0,
            0,
            request.header.corr,
            serde_json::to_vec(&reply).expect("settings reply body"),
        )
        .expect("settings reply frame"),
    )
    .await;
}

pub(super) async fn open_fake_daemon_session_starting(
    input: FakeDaemonInput,
    manual_ops: &[&str],
    custom_startup: bool,
) -> (FakeDaemonSession, ModuleHelloBody) {
    let FakeDaemonInput {
        listener,
        key,
        daemon_id,
        root1,
        root2,
        failed_root,
        push_burst_root,
        slow_root,
        callgraph_root,
        callgraph_file,
        state,
        app,
        executor,
        lifecycle_events,
        ..
    } = input;
    let (stream, hello_body) =
        accept_fake_module(&listener, &key, &daemon_id, manual_ops, custom_startup).await;

    (
        FakeDaemonSession {
            stream,
            root1,
            root2,
            failed_root,
            push_burst_root,
            slow_root,
            callgraph_root,
            callgraph_file,
            state,
            app,
            executor,
            lifecycle_events,
        },
        hello_body,
    )
}

async fn accept_fake_module(
    listener: &tokio::net::TcpListener,
    key: &[u8],
    daemon_id: &[u8; subc_transport::DAEMON_ID_LEN],
    manual_ops: &[&str],
    custom_startup: bool,
) -> (TcpStream, ModuleHelloBody) {
    let (mut stream, _) = listener.accept().await.expect("accept aft client");
    authenticate_server(
        &mut stream,
        key,
        daemon_id,
        FAKE_DAEMON_VERSION,
        Duration::from_secs(30),
    )
    .await
    .expect("authenticate aft client");

    let hello = read_any_frame_timeout(&mut stream, "ModuleHello").await;
    assert_eq!(hello.header.ty, FrameType::Hello);
    let hello_body: ModuleHelloBody = serde_json::from_slice(&hello.body).expect("hello body");
    let ack = supported_service_ack();
    send_frame(
        &mut stream,
        Frame::build(
            FrameType::HelloAck,
            control_flags(),
            0,
            0,
            hello.header.corr,
            serde_json::to_vec(&ack).expect("hello ack body"),
        )
        .expect("hello ack frame"),
    )
    .await;
    if !custom_startup {
        super::service_peer::finish_startup(&mut stream, &hello, manual_ops).await;
    }

    (stream, hello_body)
}

pub(super) async fn read_ready_catalog_update(stream: &mut TcpStream) -> (u64, Vec<ProviderRole>) {
    let flip = loop {
        let frame = read_any_frame_timeout(stream, "catalog.update request").await;
        let body: Value = serde_json::from_slice(&frame.body).expect("startup request body");
        if body["op"] != "config.watch" {
            break frame;
        }
    };
    assert_eq!(flip.header.ty, FrameType::Request);
    assert_eq!(flip.header.channel, 0);
    let body = serde_json::from_slice(&flip.body).expect("catalog.update body");
    match body {
        ModuleControlRequestFromModule::CatalogUpdate {
            provides,
            capabilities,
            ready,
        } => {
            assert_eq!(ready, Some(true));
            assert_eq!(capabilities, None);
            (flip.header.corr, provides)
        }
        other => panic!("expected catalog.update, got {other:?}"),
    }
}

pub(super) async fn ack_catalog_update(stream: &mut TcpStream, corr: u64) {
    send_frame(
        stream,
        Frame::build(
            FrameType::Response,
            control_flags(),
            0,
            0,
            corr,
            serde_json::to_vec(&ModuleControlResponseToModule::CatalogUpdate {})
                .expect("catalog.update reply"),
        )
        .expect("catalog.update reply frame"),
    )
    .await;
}
pub(super) fn supported_hello_ack() -> Vec<u8> {
    serde_json::to_vec(&supported_service_ack()).expect("hello ack body")
}
