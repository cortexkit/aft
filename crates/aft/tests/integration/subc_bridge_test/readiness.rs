use std::{path::Path, time::Duration};

use aft::{config::IndexKind, context::Executor, db, path_identity::ProjectRootId};
use serde_json::{json, Value};
use subc_client_rs::config::{ConfigGetReply, ConfigStatus, ConfigView, CONFIG_GATE_CAPABILITY};
use subc_protocol::manifest::ProviderRole;
use subc_protocol::session::{
    ModuleControlRequest, ModuleControlRequestFromModule, ModuleControlResponseToModule,
};
use subc_protocol::{Frame, FrameType, ModuleHelloAckBody, ModuleHelloBody, PROTOCOL_VERSION};
use subc_transport::authenticate_server;
use tokio::net::TcpStream;

use super::{
    control_flags, expect_health_check_report, read_any_frame_timeout, send_connection_goodbye,
    send_control_request, send_frame, FakeDaemonInput, FakeDaemonSession, FAKE_DAEMON_VERSION,
};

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
    let (mut session, _) = open_fake_daemon_session_with_features(
        input,
        &["catalog.update", "scope.describe", "scope.watch"],
        &[CONFIG_GATE_CAPABILITY, "config.settings.projects/v1"],
    )
    .await;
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

#[test]
fn subc_standing_legacy_user_file_builds_and_retires_without_a_bind() {
    super::run_subc_bridge_production_test(
        "subc_standing_legacy_user_file_builds_and_retires_without_a_bind",
        Duration::from_secs(60),
        |input| async move {
            let root = input.callgraph_root.clone();
            let user_path = input.user_config_path.clone();
            let db = user_path.with_file_name("aft.db");
            std::fs::write(&user_path, standing_user_config(&root).to_string()).unwrap();
            let FakeDaemonSession {
                mut stream,
                executor,
                ..
            } = super::open_fake_daemon_session(input).await;
            wait_for_standing_pass(&db, &root).await;

            std::fs::remove_file(user_path).unwrap();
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

async fn wait_for_settings_ready(stream: &mut TcpStream) {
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

pub(super) async fn open_fake_daemon_session_with_features(
    input: FakeDaemonInput,
    advertised_ops: &[&str],
    capabilities: &[&str],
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
    let (mut stream, _) = listener.accept().await.expect("accept aft client");
    authenticate_server(
        &mut stream,
        &key,
        &daemon_id,
        FAKE_DAEMON_VERSION,
        Duration::from_secs(5),
    )
    .await
    .expect("authenticate aft client");

    let hello = read_any_frame_timeout(&mut stream, "ModuleHello").await;
    assert_eq!(hello.header.ty, FrameType::Hello);
    let hello_body: ModuleHelloBody = serde_json::from_slice(&hello.body).expect("hello body");
    send_frame(
        &mut stream,
        Frame::build(
            FrameType::HelloAck,
            control_flags(),
            0,
            0,
            hello.header.corr,
            serde_json::to_vec(&ModuleHelloAckBody {
                negotiated_ver: PROTOCOL_VERSION,
                subc_ops: advertised_ops.iter().map(|op| (*op).into()).collect(),
                subc_capabilities: capabilities
                    .iter()
                    .map(|capability| (*capability).into())
                    .collect(),
                storage: None,
                machine_id: None,
                resume_token: None,
            })
            .expect("hello ack body"),
        )
        .expect("hello ack frame"),
    )
    .await;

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

pub(super) async fn read_ready_catalog_update(stream: &mut TcpStream) -> (u64, Vec<ProviderRole>) {
    let flip = read_any_frame_timeout(stream, "catalog.update request").await;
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
pub(super) fn empty_hello_ack() -> Vec<u8> {
    serde_json::to_vec(&ModuleHelloAckBody {
        negotiated_ver: PROTOCOL_VERSION,
        subc_ops: Vec::new(),
        subc_capabilities: Vec::new(),
        storage: None,
        machine_id: None,
        resume_token: None,
    })
    .expect("hello ack body")
}
