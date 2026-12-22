use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use subc_protocol::{ErrorBody, Frame, FrameType};
use tokio::sync::mpsc;

use super::super::{
    consent, control_flags, route_key, test_support, AuthenticatedPrincipal, DecodedFrame,
    DispatchPathMetrics, PhaseTrace, ProjectRootId, PROTOCOL_VERSION,
};
use super::{LedgerEdge, LedgerPrerequisites, RouteRole};
use crate::context::Executor;
use crate::db::call_ledger::{self as ledger, Key, RecordedFrame, ScopeIdentity, State};

const THALAMUS: &str = "reserved:thalamus-harness";
const HEAD_OWNER: &str = "reserved:prefrontal-core";
const HEAD_SESSION: &str = "head-session";

fn head_identity(root: &ProjectRootId, carrier: &str) -> super::super::RouteIdentity {
    let mut identity = test_support::route_identity(root, HEAD_SESSION);
    let data = Arc::get_mut(&mut identity.0).unwrap();
    data.role = RouteRole::ToolProviderV1;
    data.held_reply = true;
    data.held_update = true;
    data.scope = Some(
        serde_json::from_value(json!({
            "owner": {"kind": "reserved", "module_id": "prefrontal-core"},
            "ref": HEAD_SESSION, "scope_epoch": 1, "kind": "head", "owner_authorized": true,
        }))
        .unwrap(),
    );
    let AuthenticatedPrincipal::RouteBind { principal_id, .. } = &mut data.spawn_principal else {
        unreachable!()
    };
    *principal_id = Some(carrier.into());
    identity
}

async fn exchange(
    executor: &Arc<Executor>,
    root: &ProjectRootId,
    channel: u16,
    carrier: &str,
    name: &str,
    arguments: Value,
) -> (FrameType, Value) {
    let routes = [(route_key(channel, 1), head_identity(root, carrier))].into();
    let (edge, _ready) = LedgerEdge::new();
    let (writer, mut replies) = mpsc::channel(8);
    edge.defer(
        DecodedFrame {
            parsed_body: Default::default(),
            confinement: None,
            launch_restore: None,
            codemode_policies: None,
            frame: Frame::build(
                FrameType::Request,
                control_flags(),
                channel,
                1,
                7,
                serde_json::to_vec(&json!({"name": name, "arguments": arguments})).unwrap(),
            )
            .unwrap(),
            phase_trace: PhaseTrace::new(Instant::now()),
        },
        &routes,
        executor,
        &writer,
        &Arc::new(DispatchPathMetrics::new()),
    )
    .ok()
    .expect("the v1 ledger edge must handle custody requests");
    let reply = tokio::time::timeout(Duration::from_secs(30), replies.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reply.header.channel, channel);
    assert_eq!(reply.header.corr, 7);
    (
        reply.header.ty,
        serde_json::from_slice(&reply.body).unwrap(),
    )
}

#[tokio::test]
async fn step_order_live_replay_cannot_follow_an_acknowledged_and_reused_key() {
    use super::super::step_order::Resume;
    use cortexkit_role_tool_provider::call::{step_body, CallStep};

    let (dir, root) = test_support::test_root("step-order-reused-ledger-key");
    let db = Arc::new(crate::db::DbMutex::new(
        crate::db::open(&dir.path().join("aft.db")).unwrap(),
    ));
    let scope = ScopeIdentity {
        owner: HEAD_OWNER.into(),
        scope_ref: HEAD_SESSION.into(),
        scope_epoch: 1,
    };
    let key = Key {
        carrier: THALAMUS.into(),
        call_key: "reused-call".into(),
    };
    let args = json!({"pattern":"needle"});
    let digest =
        super::composition_digest(&json!({"name":"grep","schema_pin":null,"arguments":args}))
            .unwrap();
    let recorded = |text| RecordedFrame {
        ty: FrameType::Response,
        body: serde_json::to_vec(&json!({"content":[{"type":"text","text":text}],"isError":false}))
            .unwrap(),
    };
    let saved_probe = {
        let conn = db.lock().unwrap();
        ledger::admit(&conn, &key, &digest, Some(&scope), State::DispatchStarted).unwrap();
        let (saved, _) = ledger::admit_or_probe(
            &conn,
            &key,
            &digest,
            Some(&scope),
            None,
            false,
            ledger::now_ms(),
        )
        .unwrap()
        .unwrap();
        let ledger::Admission::Repeat(first) = &saved else {
            panic!("expected a live repeat")
        };
        assert_eq!(first.state, State::DispatchStarted);
        let now = ledger::now_ms();
        assert!(ledger::settle(&conn, &key, &recorded("first result"), "ok", None, now).unwrap());
        let settled = ledger::get(&conn, &key).unwrap().unwrap();
        assert_eq!(
            ledger::ack(&conn, THALAMUS, settled.seq.unwrap()).unwrap(),
            1
        );
        assert!(!ledger::contains_key(&conn, &key).unwrap());
        // Even identical arguments and scope do not make a replacement row the original execution.
        ledger::admit(&conn, &key, &digest, Some(&scope), State::DispatchStarted).unwrap();
        assert!(ledger::settle(
            &conn,
            &key,
            &recorded("replacement result"),
            "ok",
            None,
            now
        )
        .unwrap());
        assert_ne!(
            ledger::get(&conn, &key).unwrap().unwrap().event_id,
            first.event_id
        );
        saved
    };
    let ctx = test_support::test_ctx();
    ctx.set_db(db);
    let executor = Arc::new(Executor::new());
    assert!(executor.register_actor(root.clone(), ctx));
    let route = route_key(41, 1);
    let routes = [(route, head_identity(&root, THALAMUS))].into();
    let body = step_body(
        json!({"name":"grep","preset":"head","call_key":key.call_key,"arguments":args}),
        &CallStep::new("msg", 1, vec![0], vec![]),
    )
    .unwrap();
    let (edge, _ready) = LedgerEdge::new();
    let (writer, mut replies) = mpsc::channel(8);
    assert!(edge
        .defer_after_step(
            DecodedFrame {
                parsed_body: Default::default(),
                confinement: None,
                launch_restore: None,
                codemode_policies: None,
                frame: Frame::build(
                    FrameType::Request,
                    control_flags(),
                    route.channel,
                    route.epoch,
                    7,
                    serde_json::to_vec(&body).unwrap()
                )
                .unwrap(),
                phase_trace: PhaseTrace::new(Instant::now()),
            },
            &routes,
            &executor,
            &writer,
            &Arc::new(DispatchPathMetrics::new()),
            LedgerPrerequisites {
                step_resume: Some(Resume::Replay(Box::new(Ok(saved_probe)))),
                database_waits: None,
            },
        )
        .is_ok());
    let reply = tokio::time::timeout(Duration::from_secs(30), replies.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reply.header.corr, 7);
    assert_eq!(
        reply.header.ty,
        FrameType::Error,
        "the attachment must not deliver the replacement result: {}",
        String::from_utf8_lossy(&reply.body)
    );
    let body: Value = serde_json::from_slice(&reply.body).unwrap();
    // The attached execution's row is gone, so its result is no longer retained.
    assert_eq!(body["code"], "result_not_retained");
    assert_eq!(body["detail"]["outcome"], "unknown");
}

#[tokio::test]
async fn late_results_head_bound_ack_preserves_the_retired_cursor() {
    let (dir, root) = test_support::test_root("late-results-custody");
    let db = Arc::new(crate::db::DbMutex::new(
        crate::db::open(&dir.path().join("aft.db")).unwrap(),
    ));
    let scope = ScopeIdentity {
        owner: HEAD_OWNER.into(),
        scope_ref: HEAD_SESSION.into(),
        scope_epoch: 1,
    };
    let expired = Key {
        carrier: THALAMUS.into(),
        call_key: "expired-call".into(),
    };
    let running = Key {
        carrier: THALAMUS.into(),
        call_key: "running-call".into(),
    };
    {
        let conn = db.lock().unwrap();
        let now = ledger::now_ms();
        let old = now - ledger::RETENTION_MS;
        for key in [&expired, &running] {
            ledger::admit(&conn, key, "digest", Some(&scope), State::DispatchStarted).unwrap();
        }
        assert!(ledger::settle(
            &conn,
            &expired,
            &RecordedFrame {
                ty: FrameType::Response,
                body: br#"{"content":[{"type":"text","text":"done"}]}"#.to_vec(),
            },
            "ok",
            None,
            old,
        )
        .unwrap());
        ledger::reduce_expired(&conn, &expired, now).unwrap();
        let held =
            consent::held_frame(PROTOCOL_VERSION, route_key(41, 1), 7, control_flags()).unwrap();
        assert!(ledger::hold_permission(&conn, &running, &held.body, true).unwrap());
        assert!(ledger::record_running_update(&conn, &running, "approval", now).unwrap());
    }
    let ctx = test_support::test_ctx();
    ctx.set_db(db.clone());
    let executor = Arc::new(Executor::new());
    assert!(executor.register_actor(root.clone(), ctx));

    let (ty, first) = exchange(
        &executor,
        &root,
        41,
        THALAMUS,
        "late_results",
        json!({"since": null}),
    )
    .await;
    assert_eq!(ty, FrameType::Response, "{first}");
    assert_eq!(first["entries"].as_array().unwrap().len(), 2);
    assert_eq!(first["entries"][0]["call_key"], expired.call_key);
    assert_eq!(first["entries"][0]["kind"], "expired");
    assert_eq!(first["entries"][0]["reduced"], true);
    assert_eq!(first["entries"][1]["call_key"], running.call_key);
    assert_eq!(first["entries"][1]["held"], json!({"reason": "running"}));
    let through = first["cursor"].clone();
    assert_eq!(through["seq"], 2);

    let (ty, other) = exchange(
        &executor,
        &root,
        42,
        HEAD_OWNER,
        "late_results",
        json!({"since": null}),
    )
    .await;
    assert_eq!(ty, FrameType::Response, "{other}");
    assert_eq!(other["entries"], json!([]));
    let (ty, error) = exchange(
        &executor,
        &root,
        43,
        HEAD_OWNER,
        "late_results.ack",
        json!({"through": through}),
    )
    .await;
    assert_eq!(ty, FrameType::Error, "{error}");
    assert_eq!(error["code"], "cursor_incarnation_changed");
    assert!(ledger::get(&db.lock().unwrap(), &expired)
        .unwrap()
        .is_some());

    let ack = exchange(
        &executor,
        &root,
        44,
        THALAMUS,
        "late_results.ack",
        json!({"through": through}),
    )
    .await;
    assert_eq!(ack, (FrameType::Response, json!({})));
    {
        let conn = db.lock().unwrap();
        assert!(ledger::get(&conn, &expired).unwrap().is_none());
        let entry: Option<String> = conn
            .query_row(
                "SELECT entry FROM call_ledger_updates WHERE carrier=?1 AND call_key=?2",
                [&running.carrier, &running.call_key],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(entry, None);
    }
    let page = exchange(
        &executor,
        &root,
        45,
        THALAMUS,
        "late_results",
        json!({"since": through}),
    )
    .await;
    assert_eq!(
        page,
        (
            FrameType::Response,
            json!({"entries": [], "cursor": through, "more": false})
        )
    );

    for since in [
        json!({"provider_incarnation": "foreign", "seq": 2}),
        json!({"provider_incarnation": through["provider_incarnation"], "seq": 3}),
    ] {
        let (ty, reply) = exchange(
            &executor,
            &root,
            46,
            THALAMUS,
            "late_results",
            json!({"since": since}),
        )
        .await;
        assert_eq!(ty, FrameType::Error, "{reply}");
        let error: ErrorBody = serde_json::from_value(reply).unwrap();
        assert_eq!(error.code, "cursor_incarnation_changed");
        assert_eq!(
            error.detail.unwrap()["provider_incarnation"],
            through["provider_incarnation"]
        );
    }
}
