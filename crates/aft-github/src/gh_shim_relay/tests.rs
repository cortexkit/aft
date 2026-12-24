use super::composed_test_driver::*;
use std::sync::Mutex;

use serde_json::{json, Value};

use super::*;

#[test]
fn gh_shim_shared_relay_unknown_operation_is_not_bot_speech() {
    let transport = FakeTransport::scoped();
    let ticket = crate::gh_shim_ticket::ScopedTicket::issue(
        "unknown-operation-session",
        "unknown-operation-call",
        ".",
    );
    let (reply, _) = run(
        &transport,
        "gh_shim.unknown",
        json!({"ticket": ticket.value().unwrap(), "request": envelope()}),
    );
    assert_eq!(reply.data["refusal_code"], "operation_unknown");
    assert!(transport.calls().is_empty());
}

fn run(transport: &FakeTransport, operation: &str, params: Value) -> (RelayReply, Vec<String>) {
    run_with_scopes(transport, operation, params, &RouteScopes::default())
}

/// A worker's request that names the head agent's session in every
/// caller-controlled field, with a fabricated ticket, is refused before any
/// outbound call.
#[test]
fn fabricated_ticket_with_a_typed_head_session_is_refused_before_any_call() {
    let head = crate::gh_shim_ticket::ScopedTicket::issue("ses-head", "call-head", "/p");
    assert!(
        head.value().is_some(),
        "the head has a live ticket of its own"
    );
    let transport = FakeTransport::default();
    let mut params = bot_params("0123456789abcdef0123456789abcdef", "nonce-fab");
    params["session"] = json!("ses-head");
    params["session_id"] = json!("ses-head");
    params["request"]["metadata"]["session"] = json!("ses-head");
    let (reply, lines) = run(&transport, BOT_REQUEST_OPERATION, params);
    assert!(!reply.ok);
    assert_eq!(reply.data["refusal_code"], "ticket_unknown");
    assert_eq!(
        lines,
        ["gh_shim relay: op=gh_shim.bot_request outcome=ticket_unknown"]
    );
    assert!(transport.calls().is_empty(), "no mint and no plexus call");

    let mut absent = bot_params("", "nonce-absent");
    absent["session"] = json!("ses-head");
    let (reply, _) = run(&transport, BOT_REQUEST_OPERATION, absent);
    assert_eq!(reply.data["refusal_code"], "ticket_absent");
    assert!(transport.calls().is_empty());
}

#[test]
fn cold_speech_requests_can_retry_while_the_speech_service_starts() {
    let transport = FakeTransport::scoped();
    let ticket = "0123456789abcdef0123456789abcdef";
    let storage = tempfile::tempdir().unwrap();
    let path = storage.path().join("aft.db");
    drop(crate::db::open(&path).unwrap());
    let routes = RouteScopes {
        speech_starting: true,
        speech_startup_store: Some(path),
        ..Default::default()
    };
    for (op, params) in [
        (BOT_REQUEST_OPERATION, bot_params(ticket, "cold-write")),
        (
            BINDINGS_READ_OPERATION,
            json!({"ticket": ticket, "purpose": "speech"}),
        ),
    ] {
        let (reply, _) = run_with_scopes(&transport, op, params.clone(), &routes);
        assert_eq!(reply.data["refusal_code"], "task_gh_authority_unavailable");
        assert_eq!(reply.data["reason"], "serving_lock_unavailable");
        let (reply, _) = run(&transport, op, params);
        assert_eq!(reply.data["refusal_code"], "ticket_unknown");
    }
    assert!(transport.calls().is_empty());
}

/// The ticket alone chooses the session: a typed session in the body is
/// ignored even when the ticket is real.
#[test]
fn a_real_ticket_speaks_for_its_own_session_whatever_the_body_says() {
    let worker = crate::gh_shim_ticket::ScopedTicket::issue("ses-worker", "call-w", "/p");
    let transport = FakeTransport::scoped();
    let mut params = bot_params(worker.value().unwrap(), "nonce-typed");
    params["session"] = json!("ses-head");
    let mut scopes = scopes_for("ses-worker", Some(delegating_stamp()));
    scopes.push("ses-head", Some(stamp(Some("agent-head"), true, true)));
    let (reply, _) = run_with_scopes(&transport, BOT_REQUEST_OPERATION, params, &scopes);
    assert!(reply.ok, "{:?}", reply.data);
    let calls = transport.calls();
    assert_eq!(calls[0].0, Target::Plexus);
    assert_eq!(calls[0].1, "ses-worker");
    assert_eq!(
        transport.plexus_scopes(),
        vec![Some(scope_selector(&delegating_stamp()))],
        "the ticket's session's scope, not the typed head's"
    );
}

#[test]
fn untrusted_binds_are_refused_even_with_a_live_ticket() {
    let live = crate::gh_shim_ticket::ScopedTicket::issue("ses-untrusted", "call-u", "/p");
    let transport = FakeTransport::default();
    let params = bot_params(live.value().unwrap(), "nonce-untrusted");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let reply = runtime.block_on(relay_transport_contract(
        &transport,
        RelayCall {
            operation: BOT_REQUEST_OPERATION,
            params: &params,
            first_party: false,
            route_scopes: &RouteScopes::default(),
        },
        &|_| {},
    ));
    assert_eq!(reply.data["refusal_code"], "untrusted_principal");
    assert!(transport.calls().is_empty());
}

#[test]
fn relay_log_omits_untrusted_fields_before_ticket_redemption() {
    let transport = FakeTransport::default();
    let mut params = bot_params("", "nonce\nforged record");
    params["request"]["action"] = json!("action\rforged");
    params["request"]["repository"] = json!("owner/repo\u{001b}[31m");
    let (_, lines) = run(&transport, BOT_REQUEST_OPERATION, params);
    assert_eq!(
        lines,
        ["gh_shim relay: op=gh_shim.bot_request outcome=ticket_absent"]
    );
    assert!(transport.calls().is_empty());
}

#[tokio::test]
async fn closing_one_route_blocks_its_key_but_not_other_route_keys() {
    use std::future::Future;
    use std::task::{Context, Poll, Waker};
    let leases = Arc::new(RouteLeases::default());
    leases.acquire("closing").await;
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let closing_leases = leases.clone();
    let closing = tokio::spawn(async move {
        closing_leases
            .release_with("closing", |_| async move {
                started_tx.send(()).unwrap();
                release_rx.await.unwrap();
            })
            .await;
    });
    started_rx.await.unwrap();
    let mut same_key = std::pin::pin!(leases.acquire("closing"));
    let mut other_key = std::pin::pin!(leases.acquire("other"));
    let mut context = Context::from_waker(Waker::noop());
    assert!(matches!(
        same_key.as_mut().poll(&mut context),
        Poll::Pending
    ));
    assert!(
        matches!(other_key.as_mut().poll(&mut context), Poll::Ready(())),
        "closing a route must not hold the global lease mutex"
    );
    release_tx.send(()).unwrap();
    closing.await.unwrap();
    same_key.await;
}

#[test]
fn an_ended_commands_ticket_no_longer_redeems() {
    let pending = crate::gh_shim_ticket::PendingTicket::issue("ses-ended", "/p");
    let ticket = pending.value().unwrap().to_string();
    pending.bind_task("task-ended-relay");
    crate::gh_shim_ticket::revoke_task("task-ended-relay");
    let transport = FakeTransport::default();
    let (reply, _) = run(
        &transport,
        BOT_REQUEST_OPERATION,
        bot_params(&ticket, "nonce-ended"),
    );
    assert_eq!(reply.data["refusal_code"], "ticket_unknown");
    assert!(transport.calls().is_empty());
}

#[test]
fn a_sent_request_without_a_reply_is_outcome_unknown() {
    let live = crate::gh_shim_ticket::ScopedTicket::issue("ses-unknown", "call-o", "/p");
    let transport = FakeTransport::scoped();
    transport.push_plexus(Err(TransportError::OutcomeUnknown("timed out".to_string())));
    let (reply, _) = run_with_scopes(
        &transport,
        BOT_REQUEST_OPERATION,
        bot_params(live.value().unwrap(), "nonce-unknown"),
        &scopes_for("ses-unknown", Some(delegating_stamp())),
    );
    assert_eq!(reply.data["refusal_code"], "outcome_unknown");
}

#[test]
fn bindings_read_is_relayed_under_the_same_ticket_gate() {
    let transport = FakeTransport::default();
    let (reply, _) = run(
        &transport,
        BINDINGS_READ_OPERATION,
        json!({"ticket": "ffffffffffffffffffffffffffffffff", "agent_id": "agent-fixture"}),
    );
    assert_eq!(reply.data["refusal_code"], "ticket_unknown");
    assert!(transport.calls().is_empty());

    let live = crate::gh_shim_ticket::ScopedTicket::issue_with_scope(
        "ses-bindings",
        "call-b",
        "/p",
        &|| Some(delegating_stamp()),
    );
    let bindings = json!({
        "repo_binding_generation": 3,
        "bindings": [{"repository": "org/repo", "app_handle_id": "aft-alfonso", "agent_id": "agent-fixture"}],
    });
    transport.push_plexus(Ok(bindings.clone()));
    let (reply, _) = run(
        &transport,
        BINDINGS_READ_OPERATION,
        json!({
            "ticket": live.value().unwrap(),
            "agent_id": "caller-cannot-select-an-agent",
            // Caller routing hints cannot replace the agent identity captured
            // from the ticket's authenticated scope.
            "connection_id": "github-handle-someone-else",
        }),
    );
    assert_eq!(reply, RelayReply::relayed(bindings));
    let calls = transport.calls();
    assert_eq!(calls.len(), 1, "a single plexus call, nothing minted");
    assert_eq!(transport.plexus_scopes(), vec![None]);
    assert_eq!(
        calls[0].2,
        json!({
            "name": "github",
            "arguments": {"op": "bindings.read_for_agent", "agent_id": "agent-fixture"},
        })
    );
}

#[test]
fn agent_bindings_request_matches_the_real_plexus_contract() {
    let (request, _) = bindings_contract::vector("agent");
    let actual = agent_bindings_call("agent-x");
    assert_eq!(actual["arguments"], request);
    assert_eq!(
        actual,
        serde_json::json!({"name":"github", "arguments":request})
    );
}

#[test]
fn relay_log_line_carries_session_task_and_nonce_digest_but_no_ticket_or_scope() {
    let live = crate::gh_shim_ticket::ScopedTicket::issue("ses-log", "call-log-7", "/p");
    let ticket = live.value().unwrap().to_string();
    let transport = FakeTransport::scoped();
    let (reply, lines) = run_with_scopes(
        &transport,
        BOT_REQUEST_OPERATION,
        bot_params(&ticket, "nonce-log-42"),
        &scopes_for("ses-log", Some(delegating_stamp())),
    );
    assert!(reply.ok);
    assert_eq!(lines.len(), 1);
    let line = &lines[0];
    assert_eq!(
        line,
        &format!("gh_shim relay: op=gh_shim.bot_request session=ses-log task=call-log-7 nonce_digest={} action=issue reaction repository=org/repo path=stamp outcome=completed", blake3::hash(b"nonce-log-42").to_hex())
    );
    assert!(!line.contains("nonce-log-42"));
    assert!(!line.contains(&ticket));
    assert!(!line.contains("head-ref-1"));
}

#[test]
fn admitted_relay_log_bounds_and_escapes_fields_and_omits_unknown_actions() {
    let session = format!("ses-limit-{}", "é".repeat(100));
    let task = format!("call-limit\n{}", "x".repeat(100));
    let live = crate::gh_shim_ticket::ScopedTicket::issue(&session, &task, "/p");
    let mut params = bot_params(live.value().unwrap(), "nonce-too-sensitive-for-log");
    params["request"]["repository"] = json!(format!("org/\r{}", "r".repeat(100)));
    params["request"]["action"] = json!("unknown-action-not-for-log");
    let (_, lines) = run(&FakeTransport::default(), BOT_REQUEST_OPERATION, params);
    assert_eq!(lines.len(), 1);
    let line = &lines[0];
    assert!(!line.chars().any(char::is_control));
    assert!(line.contains(" action=- repository=org/\\r"));
    assert!(!line.contains("unknown-action-not-for-log"));
    for field in ["session", "task", "repository"] {
        let (_, tail) = line.split_once(&format!(" {field}=")).unwrap();
        let (value, _) = tail.split_once(' ').unwrap();
        assert_eq!(value.len(), 96, "{field}");
    }
}

#[test]
fn facade_reply_unwraps_a_tool_call_result() {
    let direct = json!({"repo_binding_generation": 1, "result": {"status": "completed"}});
    assert_eq!(facade_reply(&direct), direct);
    let wrapped = json!({
        "content": [{"type": "text", "text": direct.to_string()}],
        "isError": false,
    });
    assert_eq!(facade_reply(&wrapped), direct);
}

#[test]
fn facade_reply_prefers_direct_fields_over_inner_result_content() {
    let inner = json!({"status": "completed", "result": {"url": "https://example.test/comment"}});
    let direct = json!({
        "repo_binding_generation": 1,
        "result": inner,
        "content": [{"type": "text", "text": inner.to_string()}],
    });
    assert_eq!(facade_reply(&direct), direct);
    for field in ["result", "error", "repo_binding_generation"] {
        let value = json!({field: null, "content": [{"text": inner.to_string()}]});
        assert_eq!(facade_reply(&value), value, "direct {field} must win");
    }
}

#[test]
fn prefrontal_relay_and_secret_scope_admission_refuses_other_owners() {
    use subc_protocol::{scope::ScopeKind, Principal};
    for module in ["prefrontal", "prefrontal-core", "other"] {
        let mut stamp = delegating_stamp();
        stamp.owner = Principal::Reserved {
            module_id: module.into(),
        };
        let admitted = module == "prefrontal";
        assert_eq!(head_scope(&stamp), admitted);
        assert_eq!(
            aft_net::secret::eligibility::alfonso_of_kind(&stamp, &[ScopeKind::Head]),
            admitted
        );
        stamp.kind = ScopeKind::Worker;
        assert_eq!(worker_scope(&stamp), admitted);
        stamp.owner_authorized = false;
        assert!(!worker_scope(&stamp));
        assert!(!aft_net::secret::eligibility::alfonso_of_kind(
            &stamp,
            &[ScopeKind::Worker]
        ));
    }
}

#[test]
fn authority_never_widens_across_reconnect() {
    let original = delegating_stamp();
    let mut replacement = original.clone();
    replacement.scope_ref = "new-work-scope".into();
    replacement.scope_epoch = 99;
    let ticket = crate::gh_shim_ticket::Redeemed {
        session_id: "same-head-session".into(),
        task_id: "bash-original".into(),
        project_root: "/project".into(),
        read_repository: None,
        launch: Some(
            crate::gh_shim_speech::model::LaunchAuthority::classic(original.clone(), None).unwrap(),
        ),
        lifecycle_scope: Some(original.clone()),
    };
    let routes = scopes_for("same-head-session", Some(replacement));
    assert_eq!(bot_authority(&ticket, &routes), Some(original));
}

// Exercise relay admission rather than only the immutable-authority helper:
// a captured Call ticket must not adopt the session's replacement scope.
#[tokio::test]
async fn call_ticket_must_not_adopt_a_rebound_agent() {
    let original = delegating_stamp();
    let live = crate::gh_shim_ticket::ScopedTicket::issue_with_scope(
        "audit-call-rebind",
        "call",
        "/p",
        &|| Some(original.clone()),
    );
    let redeemed = crate::gh_shim_ticket::redeem(live.value().unwrap()).unwrap();
    assert_eq!(redeemed.launch.unwrap().authority, original);
    let mut replacement = delegating_stamp();
    replacement.scope_ref = "different-head".into();
    replacement.scope_epoch = 99;
    replacement.attributes.agent_id = Some("agent-replacement".into());
    let routes = scopes_for("audit-call-rebind", Some(replacement));
    let mut params = bot_params(live.value().unwrap(), "audit-call-rebound-write");
    params["request"]["metadata"]["agent_id"] = json!("agent-replacement");
    let transport = FakeTransport::scoped();
    let answer = relay(
        &transport,
        RelayCall {
            operation: BOT_REQUEST_OPERATION,
            params: &params,
            first_party: true,
            route_scopes: &routes,
        },
        &|_| {},
    )
    .await;
    assert!(
        transport.calls().is_empty(),
        "the Call ticket captured another head/agent, but relay forwarded under the replacement: {:?}",
        answer.data
    );
}

#[tokio::test]
async fn legacy_call_without_origin_rejects_disagreeing_session_routes() {
    let original = delegating_stamp();
    let ticket = crate::gh_shim_ticket::ScopedTicket::issue_with_scope(
        "legacy-call-mixed-routes",
        "call",
        "/p",
        &|| Some(original.clone()),
    );
    let launch = crate::gh_shim_ticket::redeem(ticket.value().unwrap())
        .unwrap()
        .launch
        .unwrap();
    assert_eq!(launch.authority, original);
    assert!(launch.origin.is_none());
    let mut replacement = original.clone();
    replacement.scope_epoch += 1;
    for other in [None, Some(replacement)] {
        let mut routes = scopes_for("legacy-call-mixed-routes", Some(original.clone()));
        routes.push("legacy-call-mixed-routes", other);
        let transport = FakeTransport::scoped();
        let answer = relay(
            &transport,
            RelayCall {
                operation: BOT_REQUEST_OPERATION,
                params: &bot_params(ticket.value().unwrap(), "legacy-call-write"),
                first_party: true,
                route_scopes: &routes,
            },
            &|_| {},
        )
        .await;
        assert_eq!(answer.data["refusal_code"], "task_gh_identity_conflict");
        assert_eq!(answer.data["reason"], "request_mismatch");
        assert!(transport.calls().is_empty());
    }
}

fn background_ticket(
    root: &std::path::Path,
    session: &str,
    stamp: &ScopeStamp,
) -> crate::gh_shim_ticket::PendingTicket {
    let launch = crate::gh_shim_speech::model::LaunchAuthority::classic(
        stamp.clone(),
        Some(launch_origin()),
    )
    .unwrap();
    let seed = crate::gh_shim_speech::service::LaunchSeed {
        coauthor_agent: None,
        launch: Ok(launch),
        lifecycle: Some(stamp.clone()),
        session: session.into(),
        harness: "fixture".into(),
        project_root: "/project".into(),
    };
    let ticket = crate::gh_shim_speech::service::with_launch(Some(seed), root, || {
        crate::gh_shim_ticket::PendingTicket::issue_with_scope(session, "/project", &|| {
            Some(stamp.clone())
        })
    });
    crate::gh_shim_ticket::speech_for_ticket(ticket.value().unwrap())
        .unwrap()
        .background
        .store(true, std::sync::atomic::Ordering::SeqCst);
    ticket
}

fn launch_origin() -> crate::gh_shim_speech::model::RouteOrigin {
    crate::gh_shim_speech::model::RouteOrigin {
        run_nonce: crate::gh_shim_speech::service::run_nonce().unwrap().into(),
        connection_generation: "control-fixture".into(),
        channel: 1,
        epoch: 1,
    }
}

#[tokio::test]
async fn production_foreground_without_capture_and_background_without_policy_are_refused() {
    let root = tempfile::tempdir().unwrap();
    let relay_state = GhRelay::new(root.path().join("unused-connection.json"));
    let service = crate::gh_shim_speech::service::start(
        root.path(),
        &relay_state,
        std::sync::Arc::new(|_| {
            Box::pin(async { panic!("unconfirmed posting must not probe scopes") })
        }),
        "control-fixture".into(),
        true,
    );
    let stamp = delegating_stamp();
    let foreground =
        crate::gh_shim_ticket::ScopedTicket::issue("unconfirmed-post", "call", "/project");
    let mut params = bot_params(foreground.value().unwrap(), "foreground-write");
    params["request"]["metadata"]["agent_id"] = json!(stamp.attributes.agent_id);
    let mut routes = scopes_for("unconfirmed-post", Some(stamp.clone()));
    routes.speech = Some(service);
    let transport = FakeTransport::scoped();
    assert!(crate::gh_shim_speech::partner::require_reserved_send().is_ok());
    let answer = relay(
        &transport,
        RelayCall {
            operation: BOT_REQUEST_OPERATION,
            params: &params,
            first_party: true,
            route_scopes: &routes,
        },
        &|_| {},
    )
    .await;
    assert!(!answer.ok);
    assert_eq!(answer.data["refusal_code"], "task_gh_authority_unavailable");
    assert_eq!(answer.data["reason"], "owner_unresolved");
    assert!(transport.calls().is_empty());

    let background = background_ticket(root.path(), "unconfirmed-post", &stamp);
    *crate::gh_shim_ticket::speech_for_ticket(background.value().unwrap())
        .unwrap()
        .failure
        .lock()
        .unwrap() = None;
    params["ticket"] = json!(background.value().unwrap());
    routes.push_origin(launch_origin(), Some(stamp.clone()));
    let bound = relay(
        &transport,
        RelayCall {
            operation: BOT_REQUEST_OPERATION,
            params: &params,
            first_party: true,
            route_scopes: &routes,
        },
        &|_| {},
    )
    .await;
    assert!(!bound.ok);
    assert_eq!(
        bound.data["reason"], "start_policy_missing",
        "a bound route cannot authorize an uncaptured background ticket"
    );
    assert!(transport.calls().is_empty());
    routes.origins.clear();
    let mut reconnected = stamp;
    reconnected.scope_epoch += 1;
    routes.routes.clear();
    routes.push("unconfirmed-post", Some(reconnected));
    let answer = relay(
        &transport,
        RelayCall {
            operation: BOT_REQUEST_OPERATION,
            params: &params,
            first_party: true,
            route_scopes: &routes,
        },
        &|_| {},
    )
    .await;
    assert!(!answer.ok);
    assert_eq!(answer.data["reason"], "start_policy_missing");
    assert_eq!(answer.data["refusal_code"], "task_gh_authority_unavailable");
    assert_eq!(answer.data["message"], "this command's bot-write permission cannot be verified (start_policy_missing); start the command again from a live session, and tell the operator if it repeats.");
    assert!(transport.calls().is_empty());
}

#[tokio::test]
async fn posting_admission_never_serves_speech_without_a_subc_service() {
    let root = tempfile::tempdir().unwrap();
    crate::gh_shim_speech::service::record_service(root.path());
    let stamp = delegating_stamp();
    let live = background_ticket(root.path(), "standalone-post", &stamp);
    let mut params = bot_params(live.value().unwrap(), "no-serving-mode");
    params["request"]["metadata"]["agent_id"] = json!(stamp.attributes.agent_id);
    let routes = scopes_for("standalone-post", Some(stamp));
    let transport = FakeTransport::scoped();
    let answer = relay(
        &transport,
        RelayCall {
            operation: BOT_REQUEST_OPERATION,
            params: &params,
            first_party: true,
            route_scopes: &routes,
        },
        &|_| {},
    )
    .await;
    assert!(!answer.ok);
    assert_eq!(answer.data["reason"], "not_serving_mode");
    assert!(transport.calls().is_empty());
}

#[tokio::test]
async fn posting_admission_recorded_end_wins_over_live_rebind_and_partner_seams() {
    let root = tempfile::tempdir().unwrap();
    let relay_state = GhRelay::new(root.path().join("unused.json"));
    let service = crate::gh_shim_speech::service::start(
        root.path(),
        &relay_state,
        std::sync::Arc::new(|_| Box::pin(async { panic!("recorded end must not describe again") })),
        "control-fixture".into(),
        true,
    );
    let stamp = delegating_stamp();
    let ended = subc_protocol::session::ModuleControlResponseToModule::ScopeDescribe {
        status: subc_protocol::scope::ScopeStatus::Ended,
        scope_epoch: Some(stamp.scope_epoch),
        daemon_incarnation: "daemon-a".into(),
        owner_synced: true,
        owner_configured: true,
        scope: None,
    };
    let proof = match crate::gh_shim_speech::scope::validate_scope_identity(
        &stamp,
        crate::gh_shim_speech::ScopeRole::Authority,
        &ended,
        "control-fixture",
        "control-fixture",
        0,
    )
    .unwrap()
    {
        crate::gh_shim_speech::scope::Answer::Ended(proof) => proof,
        _ => panic!("expected end"),
    };
    service.record_end(&stamp, proof).unwrap();
    let live = background_ticket(root.path(), "ended-rebind", &stamp);
    let mut params = bot_params(live.value().unwrap(), "end-wins");
    params["request"]["metadata"]["agent_id"] = json!(stamp.attributes.agent_id);
    let mut routes = scopes_for("ended-rebind", Some(stamp));
    routes.speech = Some(service);
    let transport = FakeTransport::scoped();
    let answer = relay(
        &transport,
        RelayCall {
            operation: BOT_REQUEST_OPERATION,
            params: &params,
            first_party: true,
            route_scopes: &routes,
        },
        &|_| {},
    )
    .await;
    assert!(!answer.ok);
    assert_eq!(answer.data["reason"], "ended_previously");
    assert!(transport.calls().is_empty());
}

/// A delegating scope on the session's route sends the write under that scope,
/// and the body sent to plexus carries no `assertion` field.
#[test]
fn a_delegating_stamped_route_sends_the_write_under_its_scope() {
    let live = crate::gh_shim_ticket::ScopedTicket::issue("ses-stamp", "call-stamp", "/p");
    let transport = FakeTransport::scoped();
    let (reply, lines) = run_with_scopes(
        &transport,
        BOT_REQUEST_OPERATION,
        bot_params(live.value().unwrap(), "nonce-stamp"),
        &scopes_for("ses-stamp", Some(delegating_stamp())),
    );

    assert!(reply.ok, "{:?}", reply.data);
    let calls = transport.calls();
    assert_eq!(calls.len(), 1, "one plexus call per invocation");
    assert_eq!(calls[0].0, Target::Plexus);
    assert_eq!(calls[0].1, "ses-stamp");
    assert_eq!(
        calls[0].2,
        json!({
            "name": "github",
            "arguments": {
                "op": "bot_request",
                "request_nonce": "nonce-stamp",
                "request": envelope(),
            },
        }),
        "the write is unchanged except that it carries no assertion"
    );
    assert_eq!(
        transport.plexus_scopes(),
        vec![Some(ScopeSelector::new(
            subc_protocol::Principal::Reserved {
                module_id: "prefrontal".to_string(),
            },
            "head-ref-1",
            Some(7),
        ))],
        "the plexus route is opened under the session's scope at its epoch"
    );
    assert_eq!(lines.len(), 1);
    assert!(lines[0].contains(" path=stamp "), "{}", lines[0]);
    assert!(!lines[0].contains("head-ref-1"), "{}", lines[0]);
}

#[test]
fn head_tool_and_background_routes_use_the_stamp() {
    for harness in ["opencode", "pi"] {
        let session = format!("{harness}-head");
        let ticket = crate::gh_shim_ticket::ScopedTicket::issue(&session, "head-write", "/p");
        let transport = FakeTransport::scoped();
        let mut routes = scopes_for(&session, Some(delegating_stamp()));
        // The tool-call route and the idle completion subscription's separate route must carry the same stamp.
        routes.push(&session, Some(delegating_stamp()));
        let (reply, _) = run_with_scopes(
            &transport,
            BOT_REQUEST_OPERATION,
            bot_params(ticket.value().unwrap(), "head-write-nonce"),
            &routes,
        );
        assert!(reply.ok, "{:?}", reply.data);
        assert_eq!(transport.count(Target::Plexus), 1);
        assert_eq!(
            transport.plexus_scopes(),
            vec![Some(scope_selector(&delegating_stamp()))]
        );
        assert!(transport.calls()[0].2["arguments"]
            .get("assertion")
            .is_none());
    }
}

/// Plexus's scope refusals reach the shim exactly as plexus sent them,
/// `legs_sent` included, and the write is never sent a second time.
#[test]
fn a_stamp_path_refusal_is_relayed_verbatim_with_no_retry() {
    let live = crate::gh_shim_ticket::ScopedTicket::issue("ses-stamp-refused", "call-sr", "/p");
    for code in [
        "scope_unverifiable",
        "scope_ended",
        "delegation_withdrawn",
        "agent_identity_conflict",
    ] {
        let refusal = json!({
            "repo_binding_generation": 1,
            "result": {
                "status": "refused",
                "refusal_code": code,
                "legs_sent": ["add_reaction"],
            },
        });
        let transport = FakeTransport::scoped();
        transport.push_plexus(Ok(refusal.clone()));
        let (reply, lines) = run_with_scopes(
            &transport,
            BOT_REQUEST_OPERATION,
            bot_params(live.value().unwrap(), "nonce-stamp-refused"),
            &scopes_for("ses-stamp-refused", Some(delegating_stamp())),
        );
        assert_eq!(reply, RelayReply::relayed(refusal), "{code}");
        assert_eq!(transport.count(Target::Plexus), 1, "{code}: no second send");
        assert!(transport.calls()[0].2["arguments"]
            .get("assertion")
            .is_none());
        assert!(
            lines[0].ends_with(&format!("path=stamp outcome={code}")),
            "{}",
            lines[0]
        );
    }

    // A refusal from the subc layer on the stamp path is not retried either.
    let transport = FakeTransport::scoped();
    transport.push_plexus(Err(TransportError::Refused {
        code: "scope_ended".to_string(),
        message: "the scope ended".to_string(),
    }));
    let (reply, _) = run_with_scopes(
        &transport,
        BOT_REQUEST_OPERATION,
        bot_params(live.value().unwrap(), "nonce-stamp-subc"),
        &scopes_for("ses-stamp-refused", Some(delegating_stamp())),
    );
    assert!(!reply.ok);
    assert_eq!(reply.data["refusal_code"], "scope_ended");
    assert_eq!(reply.data["stage"], "plexus");
    assert_eq!(transport.count(Target::Plexus), 1);
}

/// Plexus takes the agent from a delegating stamp, so a request naming a
/// different agent is refused before anything is sent rather than posted as
/// the stamp's bot.
#[test]
fn a_stamp_naming_another_agent_is_refused_before_any_call() {
    let live = crate::gh_shim_ticket::ScopedTicket::issue("ses-other-agent", "call-oa", "/p");
    let transport = FakeTransport::scoped();
    let (reply, lines) = run_with_scopes(
        &transport,
        BOT_REQUEST_OPERATION,
        bot_params(live.value().unwrap(), "nonce-other-agent"),
        &scopes_for(
            "ses-other-agent",
            Some(stamp(Some("agent-someone-else"), true, true)),
        ),
    );
    assert!(!reply.ok);
    assert_eq!(reply.data["refusal_code"], "agent_identity_conflict");
    assert_eq!(reply.data["stage"], "scope");
    assert!(transport.calls().is_empty());
    assert!(lines[0].contains(" path=stamp "), "{}", lines[0]);
}

/// A session whose route carries no stamp has no agent to speak as. Its bot
/// write is refused before anything is sent: the daemon mints no assertions.
#[test]
fn an_unstamped_route_is_refused_before_any_call() {
    let live = crate::gh_shim_ticket::ScopedTicket::issue("ses-unstamped", "call-un", "/p");
    let transport = FakeTransport::scoped();
    let (reply, lines) = run_with_scopes(
        &transport,
        BOT_REQUEST_OPERATION,
        bot_params(live.value().unwrap(), "nonce-unstamped"),
        &scopes_for("ses-unstamped", None),
    );
    assert!(!reply.ok);
    assert_eq!(reply.data["refusal_code"], "bot_write_requires_scope");
    assert_eq!(reply.data["stage"], "scope");
    assert_eq!(reply.data["repository"], envelope()["repository"]);
    assert_eq!(reply.data["action"], envelope()["action"]);
    assert!(
        reply.data["message"]
            .as_str()
            .unwrap()
            .contains("Restart the host session"),
        "{:?}",
        reply.data
    );
    assert!(transport.calls().is_empty(), "nothing reached plexus");
    assert!(lines[0].contains(" path=- "), "{}", lines[0]);
    assert!(
        lines[0].ends_with("outcome=bot_write_requires_scope"),
        "{}",
        lines[0]
    );
}

#[test]
fn v19_pr_ready_without_a_bot_identity_is_refused_before_any_call() {
    let live =
        crate::gh_shim_ticket::ScopedTicket::issue("ses-ready-no-bot", "call-ready-no-bot", "/p");
    for scope in [None, Some(stamp(None, true, true))] {
        for undo in [false, true] {
            let transport = FakeTransport::scoped();
            let mut params = bot_params(live.value().unwrap(), "nonce-ready-no-bot");
            params["request"] = json!({
                "operation": "gh.route", "gh_route_schema": 1,
                "verb": "pr ready", "repository": "cortexkit/aft", "number": "7",
                "undo": undo, "manifest_version": 19,
                "metadata": { "agent_id": "agent-fixture" }
            });
            let (reply, _) = run_with_scopes(
                &transport,
                BOT_REQUEST_OPERATION,
                params,
                &scopes_for("ses-ready-no-bot", scope.clone()),
            );
            assert!(!reply.ok);
            assert_eq!(reply.data["refusal_code"], "bot_write_requires_scope");
            assert_eq!(reply.data["stage"], "scope");
            assert_eq!(reply.data["action"], "pr ready");
            assert!(transport.calls().is_empty());
        }
    }
}

#[test]
fn v19_pr_ready_is_forwarded_unchanged_under_the_callers_bot_scope() {
    let live = crate::gh_shim_ticket::ScopedTicket::issue("ses-ready", "call-ready", "/p");
    for undo in [false, true] {
        let transport = FakeTransport::scoped();
        let request = json!({
            "operation": "gh.route", "gh_route_schema": 1,
            "verb": "pr ready", "repository": "cortexkit/aft", "number": "7",
            "undo": undo, "manifest_version": 19,
            "metadata": { "agent_id": "agent-fixture" }
        });
        let (reply, _) = run_with_scopes(
            &transport,
            BOT_REQUEST_OPERATION,
            json!({"ticket": live.value().unwrap(), "request_nonce": "nonce-ready", "request": request}),
            &scopes_for("ses-ready", Some(delegating_stamp())),
        );
        assert!(reply.ok, "{:?}", reply.data);
        let calls = transport.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].1, "ses-ready");
        assert_eq!(calls[0].2["arguments"]["request"], request);
        assert!(transport.plexus_scopes()[0].is_some());
    }
}

/// A stamp that does not let plexus act as its agent (not delegating, an
/// owner the daemon does not trust with agent identity, or no agent) is
/// refused exactly as an unstamped route is.
#[test]
fn a_non_delegating_stamp_is_refused_before_any_call() {
    let live = crate::gh_shim_ticket::ScopedTicket::issue("ses-nondeleg", "call-nd", "/p");
    for (label, non_delegating) in [
        ("not delegating", stamp(Some("agent-fixture"), false, true)),
        (
            "owner not authorized",
            stamp(Some("agent-fixture"), true, false),
        ),
        ("no agent", stamp(None, true, true)),
    ] {
        assert_eq!(delegating_agent(&non_delegating), None, "{label}");
        let transport = FakeTransport::scoped();
        let (reply, _) = run_with_scopes(
            &transport,
            BOT_REQUEST_OPERATION,
            bot_params(live.value().unwrap(), "nonce-nondeleg"),
            &scopes_for("ses-nondeleg", Some(non_delegating)),
        );
        assert_eq!(
            reply.data["refusal_code"], "bot_write_requires_scope",
            "{label}"
        );
        assert!(transport.calls().is_empty(), "{label}");
    }
}

/// The production transport opens scoped routes, so a write under a delegating
/// stamp is sent to plexus. With no subc connection, that plexus call fails.
/// A transport that cannot open a scoped route refuses the same write locally,
/// because the scope is the only way a write names its agent.
#[test]
fn production_transport_takes_the_stamp_path_for_a_delegating_stamp() {
    let production = SubcRelayTransport::new(std::path::PathBuf::from(
        "/nonexistent/aft-gh-relay-test/connection.json",
    ));
    assert!(production.opens_scoped_routes());
    let live = crate::gh_shim_ticket::ScopedTicket::issue("ses-prod", "call-prod", "/p");
    let scopes = scopes_for("ses-prod", Some(delegating_stamp()));
    let (reply, lines) = run_with_scopes(
        &production,
        BOT_REQUEST_OPERATION,
        bot_params(live.value().unwrap(), "nonce-prod"),
        &scopes,
    );
    assert!(!reply.ok);
    assert_eq!(reply.data["stage"], "plexus", "{:?}", reply.data);
    assert!(lines[0].contains(" path=stamp "), "{}", lines[0]);

    let unscoped = FakeTransport::default();
    let (reply, lines) = run_with_scopes(
        &unscoped,
        BOT_REQUEST_OPERATION,
        bot_params(live.value().unwrap(), "nonce-prod-fake"),
        &scopes,
    );
    assert!(!reply.ok);
    assert_eq!(reply.data["refusal_code"], "bot_write_requires_scope");
    assert!(unscoped.calls().is_empty());
    assert!(lines[0].contains(" path=- "), "{}", lines[0]);
}

/// A session's stamp is used only when every route bound for it carries the
/// same one; otherwise the relay cannot tell which route ran the command.
#[test]
fn route_scopes_answer_only_when_the_sessions_routes_agree() {
    let mut scopes = RouteScopes::default();
    scopes.push("ses-a", Some(delegating_stamp()));
    scopes.push("ses-a", Some(delegating_stamp()));
    scopes.push("ses-other", None);
    assert_eq!(scopes.for_session("ses-a"), Some(&delegating_stamp()));
    assert_eq!(scopes.for_session("ses-missing"), None);
    assert_eq!(scopes.for_session("ses-other"), None);

    let mut mixed = RouteScopes::default();
    mixed.push("ses-b", Some(delegating_stamp()));
    mixed.push("ses-b", None);
    assert_eq!(mixed.for_session("ses-b"), None);
    let mut unstamped_first = RouteScopes::default();
    unstamped_first.push("ses-c", None);
    unstamped_first.push("ses-c", Some(delegating_stamp()));
    assert_eq!(unstamped_first.for_session("ses-c"), None);

    let mut newer_epoch = delegating_stamp();
    newer_epoch.scope_epoch += 1;
    let mut disagreeing = RouteScopes::default();
    disagreeing.push("ses-d", Some(delegating_stamp()));
    disagreeing.push("ses-d", Some(newer_epoch));
    assert_eq!(disagreeing.for_session("ses-d"), None);
}

use super::daemon_fixture::*;

#[tokio::test]
async fn stale_consumer_failure_does_not_clear_a_replacement_connection() {
    let daemon = fake_daemon(DaemonScript::default()).await;
    let transport = daemon.transport().await;
    let failed = transport.consumer().await.unwrap();
    let replacement_transport = daemon.transport().await;
    let replacement = replacement_transport.consumer().await.unwrap();
    assert!(!Arc::ptr_eq(&failed, &replacement));
    *transport.consumer.lock().await = Some(Arc::clone(&replacement));
    transport.clear_failed_consumer(&failed).await;
    assert!(transport
        .consumer
        .lock()
        .await
        .as_ref()
        .is_some_and(|current| Arc::ptr_eq(current, &replacement)));
    transport.clear_failed_consumer(&replacement).await;
    assert!(transport.consumer.lock().await.is_none());
}

fn is_scoped_open(open: &Value) -> bool {
    open.get("scope").is_some_and(|scope| !scope.is_null())
}

async fn relay_stamped(
    transport: &SubcRelayTransport,
    session: &str,
    nonce: &str,
) -> (RelayReply, Vec<String>) {
    let live = crate::gh_shim_ticket::ScopedTicket::issue(session, "call-scoped", "/p");
    let params = bot_params(live.value().unwrap(), nonce);
    let scopes = scopes_for(session, Some(delegating_stamp()));
    let lines = Mutex::new(Vec::new());
    let reply = relay_transport_contract(
        transport,
        RelayCall {
            operation: BOT_REQUEST_OPERATION,
            params: &params,
            first_party: true,
            route_scopes: &scopes,
        },
        &|line| lines.lock().unwrap().push(line.to_string()),
    )
    .await;
    (reply, lines.into_inner().unwrap())
}

/// A delegating stamp on the production transport opens plexus's route under
/// the stamp's scope, pinned to its epoch, sends the write with no assertion,
/// mints nothing, and closes the route through its handle.
#[tokio::test]
async fn production_transport_opens_a_delegating_stamps_route_under_its_scope() {
    let daemon = fake_daemon(DaemonScript::default()).await;
    let transport = daemon.transport().await;
    let (reply, lines) = relay_stamped(&transport, "ses-scoped-open", "nonce-scoped-open").await;
    assert!(reply.ok, "{:?}", reply.data);
    assert!(lines[0].contains(" path=stamp "), "{}", lines[0]);

    let opens = daemon.opens();
    assert_eq!(
        opens.len(),
        1,
        "one route, to plexus, and no mint: {opens:?}"
    );
    assert_eq!(
        opens[0]["scope"],
        serde_json::to_value(scope_selector(&delegating_stamp())).unwrap()
    );
    assert_eq!(opens[0]["scope"]["scope_epoch"], 7);
    assert!(
        opens[0].to_string().contains(PLEXUS_MODULE_ID),
        "{}",
        opens[0]
    );
    let requests = daemon.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["arguments"]["op"], "bot_request");
    assert!(requests[0]["arguments"].get("assertion").is_none());
    let closes = daemon.closes(1).await;
    assert_eq!(
        closes.len(),
        1,
        "the scoped route is closed after the write"
    );
    assert_eq!(
        closes[0]["channel"], 41,
        "closed through its handle, on its own channel"
    );
}

/// Each terminal scope refusal of the route open reaches the shim under its
/// own code. Nothing else is opened afterwards: no unscoped route to plexus,
/// and no route to prefrontal for an assertion.
#[tokio::test]
async fn a_scope_refusal_on_route_open_is_relayed_typed_and_never_reopened_unscoped() {
    for code in [
        "scope_not_live",
        "scope_ended",
        "scope_epoch_required",
        "scope_not_carrier",
    ] {
        let daemon = fake_daemon(DaemonScript {
            refuse_scoped_opens: Some(code.to_string()),
            ..DaemonScript::default()
        })
        .await;
        let transport = daemon.transport().await;
        let (reply, lines) = relay_stamped(&transport, "ses-scope-refused", "nonce-refused").await;
        assert!(!reply.ok, "{code}");
        assert_eq!(reply.data["refusal_code"], code);
        assert_eq!(reply.data["stage"], "plexus", "{code}");
        assert!(
            lines[0].ends_with(&format!("path=stamp outcome={code}")),
            "{}",
            lines[0]
        );
        let opens = daemon.opens();
        assert_eq!(opens.len(), 1, "{code}: exactly one route.open: {opens:?}");
        assert!(is_scoped_open(&opens[0]), "{code}");
        assert!(daemon.requests().is_empty(), "{code}: nothing was sent");
    }
}

/// After the daemon closes a scoped route because its scope was removed, the
/// next write for that session opens a fresh route under the same scope, and
/// the daemon's typed refusal of that open reaches the shim as it is: no
/// unscoped route, no assertion mint, nothing sent.
#[tokio::test]
async fn a_write_after_a_scope_close_relays_the_daemons_typed_refusal() {
    let daemon = fake_daemon(DaemonScript {
        end_scope_after_first_write: true,
        ..DaemonScript::default()
    })
    .await;
    let transport = daemon.transport().await;
    let (first, _) = relay_stamped(&transport, "ses-scope-closed", "nonce-closed-1").await;
    assert!(first.ok, "{:?}", first.data);

    let (again, lines) = relay_stamped(&transport, "ses-scope-closed", "nonce-closed-2").await;
    assert!(!again.ok);
    assert_eq!(again.data["refusal_code"], "scope_ended");
    assert_eq!(again.data["stage"], "plexus");
    assert!(again.data.get("retryable").is_none(), "{:?}", again.data);
    assert!(
        lines[0].ends_with("path=stamp outcome=scope_ended"),
        "{}",
        lines[0]
    );
    let opens = daemon.opens();
    assert_eq!(opens.len(), 2, "one open per write: {opens:?}");
    assert!(opens.iter().all(is_scoped_open), "{opens:?}");
    assert_eq!(
        daemon
            .requests()
            .iter()
            .filter(|body| body["arguments"]["op"] == "bot_request")
            .count(),
        1,
        "the refused write was never sent"
    );
}

/// Two overlapping writes for one session share the client's cached route.
/// The one that finishes first leaves the route open for the other, and the
/// route is closed once, after both.
#[tokio::test]
async fn overlapping_writes_for_one_session_keep_their_shared_route_until_both_finish() {
    let release_first = Arc::new(tokio::sync::Notify::new());
    let daemon = fake_daemon(DaemonScript {
        hold_first_request: true,
        held_reply_release: Some(release_first.clone()),
        ..DaemonScript::default()
    })
    .await;
    let transport = daemon.transport().await;
    let selector = scope_selector(&delegating_stamp());
    let body = || json!({"name": "github", "arguments": {"op": "bot_request"}});

    let first = transport.plexus("/p", "ses-overlap", Some(&selector), body());
    let second = async {
        while daemon.requests().is_empty() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let result = transport
            .plexus("/p", "ses-overlap", Some(&selector), body())
            .await;
        release_first.notify_one();
        result
    };
    let (first, second) = tokio::join!(first, second);
    assert!(second.is_ok(), "{second:?}");
    assert!(first.is_ok(), "the first write lost its route: {first:?}");
    assert_eq!(daemon.opens().len(), 1, "both writes used one route");
    assert_eq!(daemon.requests().len(), 2);
    assert_eq!(daemon.closes(1).await.len(), 1);
}

/// When the daemon keeps refusing a scoped open for a reason the client
/// retries (`scope_not_synced`, `scope_changed`) until the deadline runs out,
/// the shim gets that code, marked retryable.
///
/// The subc client measures that deadline on tokio's clock, so the test
/// pauses it and moves it by hand. The deadline then passes only after the
/// refusal has reached the client, while the client waits to retry, which is
/// the case this test is about. On the real clock a slow runner can let the
/// deadline pass while a route open is still waiting for its answer; the
/// client then reports that open's outcome as unknown, and the relay answers
/// `relay_unavailable`, which is right for that case but is not the outcome
/// asserted here. The fake daemon delays each refusal by more than the
/// deadline in real time, so the test also shows that real elapsed time no
/// longer decides the outcome.
#[tokio::test]
async fn a_retried_scope_refusal_that_outlasts_the_deadline_keeps_its_code() {
    const DEADLINE: std::time::Duration = std::time::Duration::from_millis(300);
    let mut clock = ManualSocketClock::new();
    for code in ["scope_not_synced", "scope_changed"] {
        let daemon = fake_daemon(DaemonScript {
            refuse_scoped_opens: Some(code.to_string()),
            scoped_refusal_delay: Some(DEADLINE + std::time::Duration::from_millis(100)),
            announce_scoped_refusals: true,
            ..DaemonScript::default()
        })
        .await;
        let consumer = clock.wait(daemon.consumer()).await;
        let mut announced = consumer.control_pushes(8);
        let transport = SubcRelayTransport::with_consumer(consumer, Some(DEADLINE));
        let expire = async {
            // The channel closes without a notice only when a failed call
            // has dropped the client's connection; the assertions on the
            // reply below then name the failure.
            if let Some(push) = announced.recv().await {
                assert_eq!(push.op, "test.route_open_refused", "{code}");
                tokio::time::advance(DEADLINE + Duration::from_millis(1)).await;
            }
        };
        let ((reply, _), ()) = clock
            .wait(async {
                tokio::join!(
                    relay_stamped(&transport, "ses-scope-retried", "nonce-retried"),
                    expire
                )
            })
            .await;
        assert!(!reply.ok, "{code}");
        assert_eq!(reply.data["refusal_code"], code, "{:?}", reply.data);
        assert_eq!(reply.data["retryable"], true, "{code}");
        assert_eq!(reply.data["stage"], "plexus", "{code}");
        let opens = daemon.opens();
        // One open reached the daemon: the retry after its refusal came due
        // only once the deadline had passed, so the client never sent it.
        assert_eq!(opens.len(), 1, "{code}: {opens:?}");
        assert!(is_scoped_open(&opens[0]), "{code}: {opens:?}");
        assert!(daemon.requests().is_empty(), "{code}: nothing was sent");
    }
}

/// AFT makes its plexus calls as itself, never as a relay of another
/// principal's tool call, so the body names no `origin` and keeps the plain
/// two-field shape plexus reads.
#[test]
fn plexus_calls_name_no_origin() {
    let body = github_call(json!({"op": "bindings.read"}));
    assert_eq!(
        body,
        json!({"name": "github", "arguments": {"op": "bindings.read"}})
    );
    let call: subc_protocol::tool_call::ToolCallRequest = serde_json::from_value(body).unwrap();
    assert_eq!(call.origin, None);
}

/// The relay never asks prefrontal to mint an agent assertion: agent identity
/// reaches plexus only through a session's scope stamp.
#[test]
fn the_relay_has_no_assertion_mint_call() {
    let source = include_str!("mod.rs");
    assert!(!source.contains("assertion_mint"));
    assert!(!source.contains("ManagementSurface"));
}

#[test]
fn session_context_uses_the_redeemed_ticket_and_authenticated_worker_stamp() {
    use subc_protocol::scope::ScopeKind;
    let ticket = crate::gh_shim_ticket::ScopedTicket::issue("ses-context", "context-call", "/p");
    let transport = FakeTransport::scoped();
    for (kind, parented, expected) in [
        (ScopeKind::Head, false, false),
        (ScopeKind::Worker, false, true),
        (ScopeKind::Ephemeral, false, false),
        (ScopeKind::Ephemeral, true, true),
    ] {
        let mut scope = serde_json::to_value(delegating_stamp()).unwrap();
        scope["kind"] = serde_json::to_value(kind).unwrap();
        if parented {
            scope["parent"] = json!({"owner":scope["owner"],"ref":"head-parent","scope_epoch":7});
        }
        let scope: ScopeStamp = serde_json::from_value(scope).unwrap();
        let (reply, _) = run_with_scopes(
            &transport,
            SESSION_CONTEXT_OPERATION,
            json!({"ticket":ticket.value().unwrap(),"worker":!expected,"session_id":"ses-forged"}),
            &scopes_for("ses-context", Some(scope)),
        );
        assert!(reply.ok, "{:?}", reply.data);
        assert_eq!(reply.data["worker"], expected);
        assert_eq!(reply.data["head"], !expected);
    }
    for mut scope in [
        delegating_stamp(),
        stamp(Some("agent-fixture"), true, false),
    ] {
        scope.kind = ScopeKind::Worker;
        if scope.owner_authorized {
            scope.owner = subc_protocol::Principal::Reserved {
                module_id: "other-owner".into(),
            };
        }
        let (reply, _) = run_with_scopes(
            &transport,
            SESSION_CONTEXT_OPERATION,
            json!({"ticket":ticket.value().unwrap()}),
            &scopes_for("ses-context", Some(scope)),
        );
        assert!(!reply.ok);
        assert_eq!(reply.data["refusal_code"], "session_unscoped");
    }
    let (reply, _) = run(
        &transport,
        SESSION_CONTEXT_OPERATION,
        json!({"ticket":"0123456789abcdef0123456789abcdef","worker":true}),
    );
    assert!(!reply.ok);
    assert_eq!(reply.data["refusal_code"], "ticket_unknown");
    assert!(
        transport.calls().is_empty(),
        "session classification never contacts Plexus"
    );
}

#[test]
fn session_context_refuses_ambiguous_scopes_instead_of_guessing_head() {
    let ticket =
        crate::gh_shim_ticket::ScopedTicket::issue("ses-ambiguous-context", "context-call", "/p");
    let transport = FakeTransport::scoped();
    let mut scopes = scopes_for("ses-ambiguous-context", Some(delegating_stamp()));
    let mut worker = delegating_stamp();
    worker.kind = subc_protocol::scope::ScopeKind::Worker;
    scopes.push("ses-ambiguous-context", Some(worker));
    let (reply, _) = run_with_scopes(
        &transport,
        SESSION_CONTEXT_OPERATION,
        json!({"ticket":ticket.value().unwrap()}),
        &scopes,
    );
    assert!(!reply.ok);
    assert_eq!(reply.data["refusal_code"], "session_unscoped");
    assert!(transport.calls().is_empty());
}

#[test]
fn session_context_replayed_ticket_cannot_restore_worker_routing() {
    let ticket =
        crate::gh_shim_ticket::ScopedTicket::issue("ses-replay-context", "context-call", "/p");
    let value = ticket.value().unwrap().to_string();
    let transport = FakeTransport::scoped();
    let mut worker = delegating_stamp();
    worker.kind = subc_protocol::scope::ScopeKind::Worker;
    let scopes = scopes_for("ses-replay-context", Some(worker));
    let (live, _) = run_with_scopes(
        &transport,
        SESSION_CONTEXT_OPERATION,
        json!({"ticket":value}),
        &scopes,
    );
    assert_eq!(live.data["worker"], true);
    drop(ticket);
    let (replay, _) = run_with_scopes(
        &transport,
        SESSION_CONTEXT_OPERATION,
        json!({"ticket":value}),
        &scopes,
    );
    assert!(!replay.ok);
    assert_eq!(replay.data["refusal_code"], "ticket_unknown");
    assert!(transport.calls().is_empty());
}

fn read_params(ticket: &str) -> Value {
    json!({"ticket":ticket,"request":{"action":"github.repo.get","repository":"cortexkit/aft","args":{"path":"pulls/7/files","accept":"application/vnd.github+json"}}})
}

fn read_worker_stamp() -> ScopeStamp {
    let mut scope = delegating_stamp();
    scope.kind = subc_protocol::scope::ScopeKind::Worker;
    scope
}

fn codemode_run_stamp(
    parent: &ScopeStamp,
    attributes: subc_protocol::scope::ScopeAttributes,
) -> ScopeStamp {
    use subc_protocol::scope::{ParentState, ScopeKind, ScopeParent};
    ScopeStamp::new(
        parent.owner.clone(),
        "codemode-run",
        3,
        ScopeKind::Ephemeral,
    )
    .with_parent(Some(ScopeParent::new(
        parent.owner.clone(),
        parent.scope_ref.clone(),
        parent.scope_epoch,
    )))
    .with_parent_state(Some(ParentState::Linked))
    .with_attributes(attributes.with_run_id(Some("program-a".into())))
    .with_owner_authorized(true)
    .with_expires_at_ms(Some(crate::db::call_ledger::now_ms() as u64 + 60_000))
}

fn issue_comment_params(ticket: &str) -> Value {
    let mut params = bot_params(ticket, "codemode-issue-comment");
    params["request"]["action"] = json!("issue comment");
    params["request"]["body"] = json!({"body":"fixture comment"});
    params["request"]["repository"] = json!("cortexkit/aft");
    params
}

#[test]
fn codemode_gh_head_read_delegates_in_either_order_with_bot_comment() {
    use crate::gh_shim_speech::{model::LaunchAuthority, service};
    use subc_protocol::scope::ScopeAttributes;
    let root = tempfile::tempdir().unwrap();
    let session = "codemode-head-read-comment";
    let head = delegating_stamp();
    let run = codemode_run_stamp(
        &head,
        ScopeAttributes::new().with_agent_id(head.attributes.agent_id.clone()),
    );
    let mut routes = scopes_for(session, Some(head.clone()));
    let head_origin = launch_origin();
    let run_origin = crate::gh_shim_speech::model::RouteOrigin {
        channel: 2,
        ..head_origin.clone()
    };
    routes.push_origin(head_origin.clone(), Some(head.clone()));
    routes.push_origin(run_origin.clone(), Some(run.clone()));
    let launch = LaunchAuthority::codemode(
        head.clone(),
        run.clone(),
        Some(run_origin),
        Some(head_origin),
    )
    .unwrap();
    for operations in [
        [SESSION_CONTEXT_OPERATION, BOT_REQUEST_OPERATION],
        [BOT_REQUEST_OPERATION, SESSION_CONTEXT_OPERATION],
    ] {
        let seed = service::LaunchSeed {
            coauthor_agent: None,
            launch: Ok(launch.clone()),
            lifecycle: Some(run.clone()),
            session: session.into(),
            harness: "pi".into(),
            project_root: "/project".into(),
        };
        let ticket = service::with_launch(Some(seed), root.path(), || {
            crate::gh_shim_ticket::ScopedTicket::issue(session, "call", "/project")
        });
        let value = ticket.value().unwrap();
        let transport = FakeTransport::scoped();
        for operation in operations {
            let params = if operation == SESSION_CONTEXT_OPERATION {
                json!({"ticket":value})
            } else {
                issue_comment_params(value)
            };
            let (reply, _) = run_with_scopes(&transport, operation, params, &routes);
            assert!(reply.ok, "{operation}: {:?}", reply.data);
            if operation == SESSION_CONTEXT_OPERATION {
                // The shim delegates to native gh for a head instead of issuing read_request.
                assert_eq!(reply.data["head"], true, "{operations:?}");
                assert_eq!(reply.data["worker"], false, "{operations:?}");
            }
        }
        let calls = transport.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(
            calls[0].2["arguments"]["request"]["action"],
            "issue comment"
        );
        assert_eq!(transport.plexus_scopes(), vec![Some(scope_selector(&head))]);
    }
}

#[test]
fn codemode_gh_worker_run_keeps_scoped_reads_and_refuses_bot_comment() {
    use subc_protocol::scope::ScopeAttributes;
    let session = "codemode-worker-read-comment";
    let worker = read_worker_stamp();
    let run = codemode_run_stamp(
        &worker,
        ScopeAttributes::new().with_on_behalf_of_agent(Some("agent-fixture".into())),
    );
    let ticket =
        crate::gh_shim_ticket::ScopedTicket::issue_with_scope(session, "call", "/project", &|| {
            Some(run.clone())
        });
    let value = ticket.value().unwrap();
    let routes = scopes_for(session, Some(worker.clone()));
    let transport = FakeTransport::scoped();
    let (context, _) = run_with_scopes(
        &transport,
        SESSION_CONTEXT_OPERATION,
        json!({"ticket":value}),
        &routes,
    );
    assert!(context.ok, "{:?}", context.data);
    assert_eq!(context.data["worker"], true);
    assert_eq!(context.data["head"], false);
    let (refusal, _) = run_with_scopes(
        &transport,
        BOT_REQUEST_OPERATION,
        issue_comment_params(value),
        &routes,
    );
    assert!(!refusal.ok);
    assert_eq!(
        refusal.data["refusal_code"],
        crate::gh_shim_speech::WORKER_WRITE_CODE
    );

    let head_routes = scopes_for(session, Some(delegating_stamp()));
    let (context, _) = run_with_scopes(
        &transport,
        SESSION_CONTEXT_OPERATION,
        json!({"ticket":value}),
        &head_routes,
    );
    assert_eq!(context.data["worker"], true);
    let (refusal, _) = run_with_scopes(
        &transport,
        READ_REQUEST_OPERATION,
        read_params(value),
        &head_routes,
    );
    assert_eq!(refusal.data["refusal_code"], "agent_identity_required");
    assert!(transport.calls().is_empty());

    let (read, _) = run_with_scopes(
        &transport,
        READ_REQUEST_OPERATION,
        read_params(value),
        &routes,
    );
    assert!(read.ok, "{:?}", read.data);
    assert_eq!(
        transport.plexus_scopes(),
        vec![Some(scope_selector(&worker))]
    );
}

#[tokio::test]
async fn read_bulk_selection_follows_each_routes_live_advertisement() {
    let description = Arc::new(Mutex::new(json!({})));
    let advertised = description.clone();
    let reply: Value = serde_json::from_str(include_str!(
        "../../fixtures/test-vectors/plexus-read-bulk-v1/read-bulk-replies-contract/repo-get-diff.json"
    ))
    .unwrap();
    let expected_reply = reply["reply"].clone();
    let daemon = fake_daemon(DaemonScript {
        reply: Some(Arc::new(move |body, _| {
            if let Some(refusal) = plexus_management_refusal(body) {
                refusal
            } else if body["name"] == "role.describe" {
                advertised.lock().unwrap().clone()
            } else {
                reply["reply"].clone()
            }
        })),
        ..DaemonScript::default()
    })
    .await;
    let transport = daemon.transport().await;
    let selector = scope_selector(&read_worker_stamp());
    let parsed = serde_json::from_value(read_params("unused")["request"].clone()).unwrap();
    let tool = read_call(&parsed, false);
    let bulk = read_call(&parsed, true);
    let descriptions = [
        (
            json!({"majors":[{"version":"tool-provider/v1","ops":["tool.call"]}]}),
            false,
        ),
        (json!({"capabilities":[READ_BULK_CAPABILITY]}), true),
        // Rollback on the same daemon connection must not reuse a prior advert.
        (
            json!({"majors":[{"version":"tool-provider/v1","ops":["tool.call"]}]}),
            false,
        ),
        (
            json!({"majors":[{"version":"tool-provider/v1","ops":[READ_BULK_OPERATION]}]}),
            true,
        ),
        (
            json!({"isError":true,"error":{"code":"unknown_method"}}),
            false,
        ),
        (
            json!({"capabilities":["plexus:github.read/v1"],"majors":[{"version":"other/v1","ops":[READ_BULK_OPERATION]}]}),
            false,
        ),
        (Value::Null, false),
    ];
    for (index, (advert, use_bulk)) in descriptions.into_iter().enumerate() {
        *description.lock().unwrap() = advert;
        let result = transport
            .plexus("/p", "read-bulk-session", Some(&selector), tool.clone())
            .await
            .unwrap();
        assert_eq!(result, expected_reply);
        let requests = daemon.requests();
        assert_eq!(requests.len(), (index + 1) * 2);
        assert_eq!(
            requests[index * 2],
            json!({"name":"role.describe","arguments":{}})
        );
        assert_eq!(
            requests[index * 2 + 1],
            if use_bulk { &bulk } else { &tool }.clone()
        );
        if !use_bulk {
            assert_eq!(serde_json::to_vec(&requests[index * 2 + 1]).unwrap(), br#"{"name":"github_read","arguments":{"action":"github.repo.get","repository":"cortexkit/aft","args":{"path":"pulls/7/files","accept":"application/vnd.github+json"}}}"#);
        }
    }
    for open in daemon.opens() {
        assert_eq!(
            open["target"],
            serde_json::to_value(subc_protocol::RouteTarget::ToolProvider {
                module_id: PLEXUS_MODULE_ID.into()
            })
            .unwrap()
        );
        assert_eq!(open["scope"], serde_json::to_value(&selector).unwrap());
    }
    let log = daemon.log.lock().unwrap();
    assert_eq!(log.opens.len(), 7);
    for channels in log.request_channels.chunks_exact(2) {
        assert_eq!(
            channels[0], channels[1],
            "probe and read must share the route"
        );
    }
}

#[tokio::test]
async fn action_digest_read_routing_requires_advertisement_and_uses_the_matching_action() {
    let advertised = Arc::new(Mutex::new(json!({})));
    let description = advertised.clone();
    let daemon = fake_daemon(DaemonScript {
        reply: Some(Arc::new(move |body, _| {
            if body["name"] == "role.describe" {
                description.lock().unwrap().clone()
            } else {
                json!({"result":{"sent":true}})
            }
        })),
        ..Default::default()
    })
    .await;
    let transport = daemon.transport().await;
    let selector = scope_selector(&read_worker_stamp());
    for (caps, path, digest, bulk) in [
        (
            vec![capabilities::ACTION_DIGEST_CAPABILITY],
            "issues/42",
            Some("f1b5b722c455cee2c8a00420c04c6bbe34751fb3545ba470f3a6721d8293d0fb"),
            false,
        ),
        (
            vec![capabilities::ACTION_DIGEST_CAPABILITY],
            "actions/jobs/42/logs",
            Some("328aeab3a08d126b7e46ce23bda9a7af8972141bc2448801d07b17b9776be079"),
            false,
        ),
        (
            vec![capabilities::ACTION_DIGEST_CAPABILITY, READ_BULK_CAPABILITY],
            "",
            Some("a287d5850f77faa962b925b23092270ded62651ea4d76c24c558427b5680fe9e"),
            true,
        ),
        (
            vec![capabilities::ACTION_DIGEST_CAPABILITY],
            "compare/a...b",
            Some("04419c85b09e95dc34f4cd04bfb5fdf4d0611e1139295af761cde7a47268a083"),
            false,
        ),
        (
            vec![capabilities::ACTION_DIGEST_CAPABILITY],
            "branches/feature%2Ftopic",
            None,
            false,
        ),
        (vec![], "branches/feature%2Ftopic", None, false),
    ] {
        let rejects = !caps.is_empty() && digest.is_none();
        *advertised.lock().unwrap() = json!({"capabilities":caps});
        let mut request = read_params("unused")["request"].clone();
        request["args"]["path"] = json!(path);
        let parsed = serde_json::from_value(request).unwrap();
        let call = read_call(&parsed, false);
        let before = daemon.requests().len();
        let reply = transport
            .plexus("/p", "read-digest-session", Some(&selector), call.clone())
            .await
            .unwrap();
        let all_requests = daemon.requests();
        let sent = &all_requests[before..];
        assert_eq!(sent[0]["name"], "role.describe");
        if rejects {
            assert_eq!(sent.len(), 1, "unmatched read reached Service Connections");
            assert_eq!(reply["error"]["code"], ACTION_DIGEST_UNSUPPORTED);
            assert_eq!(reply["error"]["transmission"], "not_sent");
            assert_eq!(reply["error"]["reason"], REASON_NO_MATCHING_READ);
        } else {
            assert_eq!(sent.len(), 2);
            assert_eq!(reply["result"]["sent"], true);
            let args = if bulk {
                assert_eq!(sent[1]["method"], READ_BULK_OPERATION);
                &sent[1]["params"]
            } else {
                assert_eq!(sent[1]["name"], "github_read");
                &sent[1]["arguments"]
            };
            assert_eq!(args["action"], "github.repo.get");
            assert_eq!(args["action_digest"].as_str(), digest);
            if digest.is_none() {
                assert_eq!(
                    serde_json::to_vec(&sent[1]).unwrap(),
                    serde_json::to_vec(&call).unwrap()
                );
            }
        }
    }
}

#[tokio::test]
async fn not_sent_invalid_read_retries_without_digest_on_the_same_route() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    for bulk in [false, true] {
        // Live Service Connections reply for an extra member in github_read.
        // Exercise the same refusal shape for the bulk operation.
        let legacy_refusal: Value = serde_json::from_str(
            r#"{"error":{"code":"invalid_request","message":"github_read requires only action, repository (string or string array), and args (object)","transmission":"not_sent"}}"#,
        )
        .unwrap();
        let refresh = Arc::new(tokio::sync::Notify::new());
        let refreshed = refresh.clone();
        let connection_probes = AtomicUsize::new(0);
        let daemon = fake_daemon(DaemonScript {
            reply: Some(Arc::new(move |body, scope| {
                if body["name"] == "role.describe" {
                    if scope.is_none() && connection_probes.fetch_add(1, Ordering::SeqCst) != 0 {
                        refreshed.notify_one();
                        return json!({});
                    }
                    let mut capabilities = vec![capabilities::ACTION_DIGEST_CAPABILITY];
                    if bulk {
                        capabilities.push(READ_BULK_CAPABILITY);
                    }
                    return json!({"capabilities": capabilities});
                }
                let key = if bulk { "params" } else { "arguments" };
                if body[key]["action_digest"].is_string() {
                    legacy_refusal.clone()
                } else {
                    json!({"result":{"sent":true}})
                }
            })),
            ..Default::default()
        })
        .await;
        let transport = daemon.transport().await;
        let consumer = transport.consumer().await.unwrap();
        transport
            .write_capabilities
            .discover(consumer.clone())
            .unwrap()
            .await
            .unwrap();
        let writer = github_call(
            json!({"op":"bot_request", "request_nonce":"nonce", "request":{"action":"issue comment"}}),
        );
        let mut prepared = writer.clone();
        transport
            .write_capabilities
            .prepare_write(&consumer, &mut prepared);
        assert!(prepared["arguments"]["action_digest"].is_string());

        let mut request = read_params("unused")["request"].clone();
        request["args"]["path"] = json!("");
        let request = serde_json::from_value(request).unwrap();
        let tool = read_call(&request, false);
        let undecorated = read_call(&request, bulk);
        let selector = scope_selector(&read_worker_stamp());
        for _ in 0..2 {
            let reply = transport
                .plexus("/p", "read-downgrade", Some(&selector), tool.clone())
                .await
                .unwrap();
            assert_eq!(reply, json!({"result":{"sent":true}}), "bulk: {bulk}");
            tokio::time::timeout(Duration::from_secs(3), refresh.notified())
                .await
                .unwrap();
        }
        let mut prepared = writer.clone();
        transport
            .write_capabilities
            .prepare_write(&consumer, &mut prepared);
        assert_eq!(prepared, writer);

        let log = daemon.log.lock().unwrap();
        let mut reads = log
            .requests
            .iter()
            .zip(&log.request_channels)
            .filter(|(request, _)| request["name"] != "role.describe");
        for _ in 0..2 {
            let (mut decorated, channel) = reads
                .next()
                .map(|(body, channel)| (body.clone(), channel))
                .unwrap();
            let (retried, retry_channel) = reads.next().unwrap();
            let key = if bulk { "params" } else { "arguments" };
            assert_eq!(
                decorated[key]
                    .as_object_mut()
                    .unwrap()
                    .remove("action_digest"),
                Some(json!(
                    "a287d5850f77faa962b925b23092270ded62651ea4d76c24c558427b5680fe9e"
                ))
            );
            assert_eq!(decorated, undecorated);
            assert_eq!(retried, &undecorated);
            assert_eq!(channel, retry_channel);
        }
        assert!(reads.next().is_none());
        assert_eq!(
            log.opens
                .iter()
                .filter(|open| open["scope"].is_object())
                .count(),
            2
        );
    }
}

#[tokio::test]
async fn digest_read_downgrade_requires_not_sent_invalid_request_and_is_not_repeated() {
    let mismatching: Value = serde_json::from_str(include_str!(
        "../../fixtures/test-vectors/plexus-action-digest-replies/github-read-mismatching.json"
    ))
    .unwrap();
    let mut request = mismatching["request"].clone();
    request["arguments"]
        .as_object_mut()
        .unwrap()
        .remove("action_digest");
    let invalid =
        |transmission| json!({"error":{"code":"invalid_request", "transmission":transmission}});
    for (advertised, refusal, sends) in [
        (true, mismatching["reply"].clone(), 1),
        (true, invalid("unknown"), 1),
        (true, invalid("sent"), 1),
        (true, json!({"error":{"code":"invalid_request"}}), 1),
        (
            true,
            json!({"error":invalid("not_sent")["error"],"result":{"status":200}}),
            1,
        ),
        (false, invalid("not_sent"), 1),
        (true, invalid("not_sent"), 2),
    ] {
        let response = refusal.clone();
        let daemon = fake_daemon(DaemonScript {
            reply: Some(Arc::new(move |body, _| {
                if body["name"] == "role.describe" {
                    json!({"capabilities": if advertised { vec![capabilities::ACTION_DIGEST_CAPABILITY] } else { vec![] }})
                } else {
                    response.clone()
                }
            })),
            ..Default::default()
        }).await;
        let transport = daemon.transport().await;
        let selector = scope_selector(&read_worker_stamp());
        let reply = transport
            .plexus("/p", "read-refusal", Some(&selector), request.clone())
            .await
            .unwrap();
        assert_eq!(reply, refusal);
        let requests: Vec<_> = daemon
            .requests()
            .into_iter()
            .filter(|request| request["name"] == "github_read")
            .collect();
        assert_eq!(requests.len(), sends, "{refusal}");
        assert_eq!(
            requests[0]["arguments"]["action_digest"].is_string(),
            advertised
        );
        if sends == 2 {
            assert!(requests[1]["arguments"].get("action_digest").is_none());
        }
    }
}

#[tokio::test]
async fn action_digest_in_scoped_reservation_stays_outside_the_bot_request() {
    let advertised = Arc::new(Mutex::new(json!({})));
    let description = advertised.clone();
    let daemon = fake_daemon(DaemonScript {
        reply: Some(Arc::new(move |body, _| {
            if body["name"] == "role.describe" {
                description.lock().unwrap().clone()
            } else {
                json!({"result":{"sent":true}})
            }
        })),
        ..Default::default()
    })
    .await;
    let transport = daemon.transport().await;
    let legacy = github_call(
        json!({"op":"bot_request", "request_nonce":"nonce", "expect":{"repo_binding_generation":1}, "request":{"action":"issue comment","number":42,"body":"hello"}}),
    );
    for (index, digest) in [
        Some("050bff41fb2c09da3e0554b5d32d0de0c3b865a568cfaea81eba4a20d079619c"),
        None,
    ]
    .into_iter()
    .enumerate()
    {
        *advertised.lock().unwrap() = if digest.is_some() {
            json!({"capabilities":[capabilities::ACTION_DIGEST_CAPABILITY]})
        } else {
            json!({})
        };
        // Reconnecting must forget the old advertisement, even when the new
        // provider answers that it supports only the legacy request.
        let consumer = Arc::new(daemon.consumer().await);
        *transport.consumer.lock().await = Some(consumer.clone());
        transport
            .write_capabilities
            .discover(consumer.clone())
            .unwrap()
            .await
            .unwrap();
        assert!(transport.write_capabilities.discover(consumer).is_none());
        let stamp = delegating_stamp();
        let slot = transport
            .reserve_scoped(
                "/p",
                "write-digest-session",
                &stamp,
                legacy.clone(),
                tokio::time::Instant::now() + Duration::from_secs(5),
            )
            .await
            .unwrap();
        let reply = slot.send().unwrap().response().await.unwrap();
        assert_eq!(reply["result"]["sent"], true);
        let direct = transport
            .plexus(
                "/p",
                "direct-digest-session",
                Some(&scope_selector(&stamp)),
                legacy.clone(),
            )
            .await
            .unwrap();
        assert_eq!(direct["result"]["sent"], true);
        let sent = daemon.requests();
        assert_eq!(sent.len(), (index + 1) * 3);
        assert_eq!(sent[index * 3]["name"], "role.describe");
        for mut actual in sent[index * 3 + 1..].iter().cloned() {
            let digest_field = actual["arguments"]
                .as_object_mut()
                .unwrap()
                .remove("action_digest");
            assert_eq!(digest_field.as_ref().and_then(Value::as_str), digest);
            assert_eq!(
                serde_json::to_vec(&actual).unwrap(),
                serde_json::to_vec(&legacy).unwrap()
            );
        }
    }
}

#[tokio::test]
async fn bound_bot_observation_survives_relay_restart_and_empty_binding_read() {
    let response = Arc::new(Mutex::new(
        json!({"result":{"repo_binding_generation":1,"bindings":[]}}),
    ));
    let bindings = response.clone();
    let daemon = fake_daemon(DaemonScript {
        reply: Some(Arc::new(move |_, _| bindings.lock().unwrap().clone())),
        ..Default::default()
    })
    .await;
    let root = daemon._dir.path().join("governance-state");
    let marker = root.join("ever-governed");
    let mut transport = daemon.transport().await;
    transport.governed_state_root = Some(root.clone());
    transport
        .plexus(
            "/p",
            "binding-session",
            None,
            agent_bindings_call("agent-x"),
        )
        .await
        .unwrap();
    assert!(!marker.exists());
    *response.lock().unwrap() = json!({"result":{"repo_binding_generation":2,"bindings":[
        {"agent_id":"agent-x","repository":"cortexkit/aft","app_handle_id":"app-x"}
    ]}});
    transport
        .plexus(
            "/p",
            "binding-session",
            None,
            agent_bindings_call("agent-x"),
        )
        .await
        .unwrap();
    assert!(marker.is_file());
    drop(transport);
    *response.lock().unwrap() = json!({"result":{"repo_binding_generation":3,"bindings":[]}});
    let mut transport = daemon.transport().await;
    transport.governed_state_root = Some(root);
    transport
        .plexus(
            "/p",
            "binding-session",
            None,
            agent_bindings_call("agent-x"),
        )
        .await
        .unwrap();
    assert!(marker.is_file());
}

#[tokio::test]
async fn write_never_waits_for_role_description() {
    for silence_describe in [true, false] {
        let daemon = fake_daemon(DaemonScript {
            silence_describe,
            reply: Some(Arc::new(|body, _| {
                if body["name"] == "role.describe" {
                    json!({"error":{"code":"unavailable"}})
                } else {
                    json!({"result":{"sent":true}})
                }
            })),
            ..Default::default()
        })
        .await;
        let transport = daemon.transport().await;
        let probe = transport
            .write_capabilities
            .discover(transport.consumer().await.unwrap())
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while daemon.requests().is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(daemon.requests()[0]["name"], "role.describe");
        if !silence_describe {
            // Exercise a failed, rather than a still-pending, discovery.
            probe.await.unwrap();
            assert_legacy_writes(&transport, &daemon).await;
            continue;
        }
        assert_legacy_writes(&transport, &daemon).await;
        assert!(
            !probe.is_finished(),
            "the silent probe returned before the writes"
        );
        probe.await.unwrap();
    }
}

async fn assert_legacy_writes(transport: &SubcRelayTransport, daemon: &FakeDaemon) {
    let stamp = delegating_stamp();
    let body = github_call(
        json!({"op":"bot_request", "request_nonce":"nonce", "request":{"action":"issue comment"}}),
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    let slot = transport
        .reserve_scoped("/p", "reserved", &stamp, body.clone(), deadline)
        .await
        .unwrap();
    assert_eq!(
        slot.send().unwrap().response().await.unwrap()["result"]["sent"],
        true
    );
    let selector = scope_selector(&stamp);
    let answer = tokio::time::timeout(
        Duration::from_secs(2),
        transport.plexus("/p", "direct", Some(&selector), body.clone()),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(answer["result"]["sent"], true);
    let writes: Vec<_> = daemon
        .requests()
        .into_iter()
        .filter(|request| request["arguments"]["op"] == "bot_request")
        .collect();
    assert_eq!(writes, vec![body.clone(), body]);
}

#[tokio::test]
async fn binding_reply_survives_governance_marker_io_failure() {
    let response = json!({"result":{"repo_binding_generation":1,"bindings":[
        {"agent_id":"agent-x","repository":"cortexkit/aft","app_handle_id":"app-x"}
    ]}});
    let expected = response.clone();
    let daemon = fake_daemon(DaemonScript {
        reply: Some(Arc::new(move |_, _| response.clone())),
        ..Default::default()
    })
    .await;
    let inaccessible_root = daemon._dir.path().join("not-a-directory");
    std::fs::write(&inaccessible_root, b"regular file").unwrap();
    let mut transport = daemon.transport().await;
    transport.governed_state_root = Some(inaccessible_root);
    let reply = transport
        .plexus(
            "/p",
            "binding-session",
            None,
            agent_bindings_call("agent-x"),
        )
        .await
        .unwrap();
    assert_eq!(reply, expected);
}

#[test]
fn read_relay_uses_github_read_and_the_ticket_scope_without_identity_fields() {
    let ticket = crate::gh_shim_ticket::ScopedTicket::issue("ses-read", "read-call", "/p");
    for worker in [true] {
        let transport = FakeTransport::scoped();
        let vector: Value =
            serde_json::from_str(include_str!("../../fixtures/gh_shim/v20-read-vectors.json"))
                .unwrap();
        transport.push_plexus(Ok(vector["get_success"].clone()));
        let mut scope = stamp(None, false, true);
        if worker {
            scope.kind = subc_protocol::scope::ScopeKind::Worker;
        }
        let mut params = read_params(ticket.value().unwrap());
        params["agent_id"] = json!("forged-agent");
        params["session_id"] = json!("forged-head");
        let (reply, _) = run_with_scopes(
            &transport,
            READ_REQUEST_OPERATION,
            params.clone(),
            &scopes_for("ses-read", Some(scope.clone())),
        );
        assert!(reply.ok);
        assert_eq!(reply.data, vector["get_success"]);
        assert_eq!(transport.calls()[0].1, "ses-read");
        assert_eq!(
            transport.calls()[0].2,
            json!({"name":"github_read","arguments":params["request"]})
        );
        assert_eq!(
            transport.plexus_scopes(),
            vec![Some(scope_selector(&scope))]
        );
    }
}

/// An older Service Connections gets reads without a digest and doesn't know
/// which reads AFT's vocabulary denies, so AFT refuses them itself.
#[test]
fn read_relay_sends_nothing_for_a_read_that_the_vocabulary_denies() {
    let session = "ses-read-denied";
    let ticket = crate::gh_shim_ticket::ScopedTicket::issue(session, "read-call", "/p");
    let read = |path: &str| {
        let transport = FakeTransport::scoped();
        let mut params = read_params(ticket.value().unwrap());
        params["request"]["args"]["path"] = json!(path);
        params["request"]["args"]["query"] = json!({"per_page": "100"});
        let scopes = scopes_for(session, Some(read_worker_stamp()));
        let (reply, _) = run_with_scopes(&transport, READ_REQUEST_OPERATION, params, &scopes);
        assert!(reply.ok, "{path}: {:?}", reply.data);
        (reply.data, transport.calls().len())
    };
    for path in [
        "actions/secrets",
        "code-scanning/alerts",
        "collaborators",
        "hooks",
        "actions/runners",
        "traffic/views",
    ] {
        let (reply, calls) = read(path);
        assert_eq!(calls, 0, "{path}");
        assert_eq!(
            reply["error"],
            json!({
                "code": ACTION_DIGEST_UNSUPPORTED,
                "transmission": "not_sent",
                "reason": REASON_NO_MATCHING_READ,
            }),
            "{path}"
        );
    }
    assert_eq!(read("collaborators/octocat/permission").1, 1);
}

#[test]
fn read_relay_logs_only_the_admitted_get_path_template() {
    let session = "ses-read-path-log";
    let ticket = crate::gh_shim_ticket::ScopedTicket::issue(session, "read-call", "/p");
    let transport = FakeTransport::scoped();
    let mut params = read_params(ticket.value().unwrap());
    params["request"]["args"]["query"] = json!({"per_page": "81"});

    let ((refused, _), lines) = crate::logging::capture_log_lines(|| {
        run(&transport, READ_REQUEST_OPERATION, params.clone())
    });
    assert!(!refused.ok);
    assert!(lines.iter().all(|line| !line.contains("gh relay read:")));

    let ((relayed, _), lines) = crate::logging::capture_log_lines(|| {
        run_with_scopes(
            &transport,
            READ_REQUEST_OPERATION,
            params,
            &scopes_for(session, Some(read_worker_stamp())),
        )
    });
    assert!(relayed.ok);
    let path_lines: Vec<_> = lines
        .iter()
        .map(String::as_str)
        .filter(|line| line.contains("gh relay read:"))
        .collect();
    assert_eq!(
        path_lines,
        ["INFO gh relay read: GET /repos/{owner}/{repo}/pulls/{n}/files"]
    );
}

#[test]
fn read_relay_refuses_unknown_actions_unsafe_paths_and_caller_identity() {
    let ticket = crate::gh_shim_ticket::ScopedTicket::issue("ses-read-invalid", "read-call", "/p");
    let transport = FakeTransport::scoped();
    let scopes = scopes_for("ses-read-invalid", Some(read_worker_stamp()));
    let base = read_params(ticket.value().unwrap());
    let mut cases = Vec::new();
    for path in [
        "/",
        "https://evil.example",
        "../issues",
        "pulls//7",
        "a%2fb",
    ] {
        let mut params = base.clone();
        params["request"]["args"]["path"] = json!(path);
        cases.push(params);
    }
    let mut params = base.clone();
    params["request"]["action"] = json!("github.repo.delete");
    cases.push(params);
    let mut params = base.clone();
    params["request"]["metadata"] = json!({"agent_id":"forged"});
    cases.push(params);
    let mut params = base.clone();
    params["request"]["args"]["method"] = json!("POST");
    cases.push(params);
    let mut params = base;
    params["request"] = json!({"action":"github.search.code","repository":"cortexkit/aft","args":{"q":"repo:other/repo","per_page":100}});
    cases.push(params);
    for params in cases {
        let (reply, _) = run_with_scopes(&transport, READ_REQUEST_OPERATION, params, &scopes);
        assert!(!reply.ok);
        assert_eq!(reply.data["refusal_code"], "request_malformed");
    }
    assert!(transport.calls().is_empty());
}

#[test]
fn read_relay_requires_live_ticket_and_scoped_transport_without_fallback() {
    let ticket = crate::gh_shim_ticket::ScopedTicket::issue("ses-read-scoped", "read-call", "/p");
    let transport = FakeTransport::scoped();
    let params = read_params(ticket.value().unwrap());
    let (reply, _) = run(&transport, READ_REQUEST_OPERATION, params.clone());
    assert_eq!(reply.data["refusal_code"], "agent_identity_required");
    assert!(transport.calls().is_empty());
    let unscoped = FakeTransport::default();
    let (reply, _) = run_with_scopes(
        &unscoped,
        READ_REQUEST_OPERATION,
        params,
        &scopes_for("ses-read-scoped", Some(read_worker_stamp())),
    );
    assert_eq!(reply.data["refusal_code"], "agent_identity_required");
    assert!(unscoped.calls().is_empty());
    let expired = ticket.value().unwrap().to_string();
    drop(ticket);
    for value in [expired, "0123456789abcdef0123456789abcdef".into()] {
        let (reply, _) = run(&transport, READ_REQUEST_OPERATION, read_params(&value));
        assert_eq!(reply.data["refusal_code"], "ticket_unknown");
    }
    assert!(transport.calls().is_empty());
}

#[test]
fn read_relay_preserves_tool_refusals_and_treats_error_frames_as_transport_errors() {
    let ticket = crate::gh_shim_ticket::ScopedTicket::issue("ses-read-errors", "read-call", "/p");
    let scopes = scopes_for("ses-read-errors", Some(read_worker_stamp()));
    let vector: Value =
        serde_json::from_str(include_str!("../../fixtures/gh_shim/v20-read-vectors.json")).unwrap();
    for code in [
        "read_budget_exhausted",
        "repository_not_visible",
        "endpoint_not_allowed",
        "response_too_large",
        "agent_identity_required",
        "vendor_error",
    ] {
        let transport = FakeTransport::scoped();
        transport.push_plexus(Ok(vector[code].clone()));
        let (reply, _) = run_with_scopes(
            &transport,
            READ_REQUEST_OPERATION,
            read_params(ticket.value().unwrap()),
            &scopes,
        );
        assert!(reply.ok, "a tool refusal is still a subc Response");
        assert_eq!(reply.data, vector[code]);
        assert_eq!(transport.calls().len(), 1);
    }
    let transport = FakeTransport::scoped();
    transport.push_plexus(Err(TransportError::Refused {
        code: "decode_error".into(),
        message: "Error frame".into(),
    }));
    let (reply, _) = run_with_scopes(
        &transport,
        READ_REQUEST_OPERATION,
        read_params(ticket.value().unwrap()),
        &scopes,
    );
    assert!(!reply.ok);
    assert_eq!(reply.data["refusal_code"], "decode_error");
    assert_eq!(reply.data["stage"], "plexus");
    assert_eq!(transport.calls().len(), 1);
}

#[test]
fn audit_daemon_read_rejects_head_and_unparented_run_scopes() {
    let ticket =
        crate::gh_shim_ticket::ScopedTicket::issue("ses-read-head-audit", "read-call", "/p");
    let vector: Value =
        serde_json::from_str(include_str!("../../fixtures/gh_shim/v20-read-vectors.json")).unwrap();
    for kind in [
        subc_protocol::scope::ScopeKind::Head,
        subc_protocol::scope::ScopeKind::Ephemeral,
    ] {
        let transport = FakeTransport::scoped();
        transport.push_plexus(Ok(vector["get_success"].clone()));
        let mut scope = delegating_stamp();
        scope.kind = kind;
        let (reply, _) = run_with_scopes(
            &transport,
            READ_REQUEST_OPERATION,
            read_params(ticket.value().unwrap()),
            &scopes_for("ses-read-head-audit", Some(scope)),
        );
        assert!(!reply.ok);
        assert_eq!(reply.data["refusal_code"], "agent_identity_required");
        assert!(transport.calls().is_empty());
        assert!(transport.read_roots.lock().unwrap().is_empty());
    }
}

#[test]
fn audit_daemon_read_binds_repository_to_the_redeemed_checkout() {
    let manifest: Value =
        serde_json::from_str(include_str!("../../fixtures/gh_shim/v20-manifest.json")).unwrap();
    assert!(manifest["bindings"].get("cortexkit/aft").is_some());
    assert!(manifest["bindings"].get("cortexkit/common-auth").is_some());
    let ticket = crate::gh_shim_ticket::ScopedTicket::issue(
        "ses-read-repo-audit",
        "read-call",
        "/trusted/session-checkout",
    );
    let transport = FakeTransport::scoped();
    let mut params = read_params(ticket.value().unwrap());
    params["project_root"] = json!("/forged/checkout");
    params["request"]["repository"] = json!("cortexkit/common-auth");
    let (reply, _) = run_with_scopes(
        &transport,
        READ_REQUEST_OPERATION,
        params,
        &scopes_for("ses-read-repo-audit", Some(read_worker_stamp())),
    );
    assert!(!reply.ok);
    assert_eq!(reply.data["refusal_code"], "repository_not_visible");
    assert_eq!(
        *transport.read_roots.lock().unwrap(),
        vec!["/trusted/session-checkout"]
    );
    assert!(transport.calls().is_empty());
}

#[test]
fn audit_daemon_read_refuses_an_unverifiable_checkout_binding() {
    let ticket =
        crate::gh_shim_ticket::ScopedTicket::issue("ses-read-no-binding-audit", "read-call", "/p");
    let transport = FakeTransport::scoped();
    *transport.read_binding.lock().unwrap() = Some(Err("no verified manifest".into()));
    let (reply, _) = run_with_scopes(
        &transport,
        READ_REQUEST_OPERATION,
        read_params(ticket.value().unwrap()),
        &scopes_for("ses-read-no-binding-audit", Some(read_worker_stamp())),
    );
    assert!(!reply.ok);
    assert_eq!(reply.data["refusal_code"], "repository_not_visible");
    assert!(transport.calls().is_empty());
}

#[test]
fn audit_session_context_never_calls_untrusted_scopes_a_head() {
    let ticket = crate::gh_shim_ticket::ScopedTicket::issue("untrusted-head-scope", "query", "/p");
    let transport = FakeTransport::scoped();
    for mut scope in [stamp(None, false, false), stamp(None, false, true)] {
        if scope.owner_authorized {
            scope.owner = subc_protocol::Principal::Reserved {
                module_id: "other-owner".into(),
            };
        }
        let (reply, _) = run_with_scopes(
            &transport,
            SESSION_CONTEXT_OPERATION,
            json!({"ticket":ticket.value().unwrap()}),
            &scopes_for("untrusted-head-scope", Some(scope)),
        );
        assert!(!reply.ok);
        assert_eq!(reply.data["refusal_code"], "session_unscoped");
    }
    assert!(transport.calls().is_empty());
}

#[tokio::test]
async fn gh_shim_relay_cancellation_after_acquisition_releases_lease() {
    let daemon = fake_daemon(DaemonScript::default()).await;
    let transport = daemon.transport().await;
    let consumer = transport.consumer().await.unwrap();
    let leases = Arc::new(RouteLeases::default());
    let pause = Arc::new(LeaseTestPause::default());
    *leases.pause.lock().unwrap() = Some(pause.clone());
    let task_leases = leases.clone();
    let caller = tokio::spawn(async move {
        route_request(
            &consumer,
            &task_leases,
            &Arc::default(),
            subc_protocol::RouteTarget::ToolProvider {
                module_id: "plexus".into(),
            },
            subc_protocol::BindIdentity::new("lease-test", "cancel-acquire"),
            None,
            Default::default(),
            RELAY_CALL_TIMEOUT,
            &json!({"name":"github_read"}),
        )
        .await
    });
    tokio::time::timeout(Duration::from_secs(30), pause.acquired.notified())
        .await
        .unwrap();
    assert_eq!(leases.holders.lock().await.len(), 1);
    caller.abort();
    let _ = caller.await;
    pause.resume.notify_one();
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if leases.holders.lock().await.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("cancellation after acquire must remove its lease entry");
    assert!(daemon.opens().is_empty());
    assert!(daemon.requests().is_empty());
}

#[tokio::test]
async fn gh_shim_relay_cancellation_after_forwarding_closes_route() {
    let daemon = fake_daemon(DaemonScript {
        hold_first_request: true,
        ..Default::default()
    })
    .await;
    let transport = Arc::new(daemon.transport().await);
    let caller_transport = transport.clone();
    let caller = tokio::spawn(async move {
        caller_transport
            .plexus(
                "/project",
                "cancel-forward",
                Some(&scope_selector(&delegating_stamp())),
                github_call(json!({"op":"bot_request","request_nonce":"cancel-forward"})),
            )
            .await
    });
    tokio::time::timeout(Duration::from_secs(30), async {
        while daemon.requests().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        daemon.requests().len(),
        1,
        "the upstream must actually be reached"
    );
    assert_eq!(transport.leases.holders.lock().await.len(), 1);
    caller.abort();
    let _ = caller.await;
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(30), daemon.closes(1))
            .await
            .unwrap()
            .len(),
        1,
        "canceled forwarding must close the scoped handle"
    );
    assert!(
        transport.leases.holders.lock().await.is_empty(),
        "no canceled lease/map entry may remain"
    );
}

#[tokio::test]
async fn worker_and_parented_ephemeral_writes_have_the_same_specific_refusal() {
    use subc_protocol::scope::{ParentState, ScopeKind, ScopeParent};
    let head = delegating_stamp();
    for kind in [ScopeKind::Worker, ScopeKind::Ephemeral] {
        let mut worker = head.clone();
        worker.kind = kind;
        if kind == ScopeKind::Ephemeral {
            worker.scope_ref = "worker-run".into();
            worker.parent = Some(ScopeParent::new(
                head.owner.clone(),
                head.scope_ref.clone(),
                head.scope_epoch,
            ));
            worker.parent_state = Some(ParentState::Linked);
        }
        let ticket = crate::gh_shim_ticket::PendingTicket::issue_with_scope(
            "worker-run-post",
            "/project",
            &|| Some(worker.clone()),
        );
        let mut params = bot_params(ticket.value().unwrap(), "worker-run-write");
        params["request"]["metadata"]["agent_id"] = json!("agent-fixture");
        let transport = FakeTransport::scoped();
        let routes = scopes_for("worker-run-post", Some(worker));
        let answer = relay(
            &transport,
            RelayCall {
                operation: BOT_REQUEST_OPERATION,
                params: &params,
                first_party: true,
                route_scopes: &routes,
            },
            &|_| {},
        )
        .await;
        assert_eq!(
            answer.data["refusal_code"],
            crate::gh_shim_speech::WORKER_WRITE_CODE,
            "{kind:?}"
        );
        assert_eq!(
            answer.data["message"],
            crate::gh_shim_speech::WORKER_WRITE_REFUSED
        );
        assert!(transport.calls().is_empty());
    }
}

#[tokio::test]
async fn validated_head_codemode_is_not_a_worker_write_but_invalid_head_is() {
    let head = delegating_stamp();
    let run = codemode_run_stamp(
        &head,
        subc_protocol::scope::ScopeAttributes::new().with_agent_id(Some("agent-fixture".into())),
    );
    let launch = crate::gh_shim_speech::model::LaunchAuthority::codemode(
        head.clone(),
        run.clone(),
        None,
        None,
    )
    .unwrap();
    for valid in [true, false] {
        let mut launch = launch.clone();
        if !valid {
            launch.authority.owner_authorized = false;
        }
        let redeemed = crate::gh_shim_ticket::Redeemed {
            session_id: "head-codemode".into(),
            task_id: String::new(),
            project_root: "/project".into(),
            read_repository: None,
            lifecycle_scope: Some(run.clone()),
            launch: Some(launch),
        };
        let mut params = bot_params("not-used-by-this-admission-unit", "codemode-write");
        params["request"]["metadata"]["agent_id"] = json!("agent-fixture");
        let transport = FakeTransport::scoped();
        let (answer, _) = bot_request(
            &transport,
            &redeemed,
            Some(&head),
            &params,
            &RouteScopes::default(),
            true,
        )
        .await;
        if valid {
            assert!(answer.ok);
            assert_eq!(transport.calls().len(), 1);
        } else {
            assert_eq!(
                answer.data["refusal_code"],
                crate::gh_shim_speech::WORKER_WRITE_CODE
            );
            assert!(transport.calls().is_empty());
        }
    }
}

#[tokio::test]
async fn published_sdk_reservation_does_not_send_until_committed_and_releases_on_drop() {
    let daemon = fake_daemon(DaemonScript::default()).await;
    let relay = GhRelay {
        transport: daemon.transport().await,
    };
    let writes = || {
        daemon
            .requests()
            .into_iter()
            .filter(|body| body["arguments"]["op"] == "bot_request")
            .collect::<Vec<_>>()
    };
    let body = github_call(
        json!({"op":"bot_request","request_nonce":"reserved-before-send","request":{"action":"issue comment"}}),
    );
    let reservation = ManualSocketClock::new()
        .wait(relay.reserve_bot(
            "/project",
            "reserved-session",
            &delegating_stamp(),
            body,
            tokio::time::Instant::now() + RELAY_CALL_TIMEOUT,
        ))
        .await
        .expect("published SUBC 0.32.7 must reserve rather than return guard_unsupported");
    assert!(
        writes().is_empty(),
        "reserving a writer slot must not enqueue the mutation"
    );
    assert_eq!(daemon.opens()[0]["scope"]["scope_epoch"], 7);
    drop(reservation);
    assert_eq!(daemon.closes(1).await.len(), 1);
    assert!(writes().is_empty());
    let sent = ManualSocketClock::new()
        .wait(relay.reserve_bot(
            "/project",
            "reserved-session",
            &delegating_stamp(),
            github_call(json!({"op":"bot_request","request_nonce":"reserved-committed"})),
            tokio::time::Instant::now() + RELAY_CALL_TIMEOUT,
        ))
        .await
        .unwrap();
    assert!(writes().is_empty());
    let queued = sent.send().unwrap();
    let reply = queued.response().await.unwrap();
    assert_eq!(facade_reply(&reply)["result"]["status"], "completed");
    let writes = writes();
    assert_eq!(writes.len(), 1);
    assert_eq!(
        writes[0]["arguments"]["request_nonce"],
        "reserved-committed"
    );
    assert_eq!(daemon.closes(2).await.len(), 2);
}

#[tokio::test]
async fn published_sdk_reservation_names_scoped_route_end_before_any_send() {
    let daemon = fake_daemon(DaemonScript {
        refuse_scoped_opens: Some(subc_protocol::error_codes::SCOPE_ENDED.into()),
        ..Default::default()
    })
    .await;
    let relay = GhRelay {
        transport: daemon.transport().await,
    };
    let error = ManualSocketClock::new()
        .wait(relay.reserve_bot(
            "/project",
            "reserved-ended",
            &delegating_stamp(),
            github_call(json!({"op":"bot_request","request_nonce":"reserved-ended"})),
            tokio::time::Instant::now() + RELAY_CALL_TIMEOUT,
        ))
        .await
        .err()
        .expect("an ended epoch-pinned route cannot reserve a mutation");
    assert_eq!(
        (error.code, error.reason.as_str()),
        (crate::gh_shim_speech::Code::ScopeEnded, "ended")
    );
    assert!(daemon.requests().is_empty());
    assert!(daemon.opens().iter().all(|open| !open["scope"].is_null()));
}

/// What plexus answers a route body that names a `method` other than the bulk
/// read: its management surface serves only admin and status ops, so a
/// `{"method":"role.describe"}` probe gets `unknown_method` there. The fake
/// must refuse it the same way, or a probe in that shape passes here and
/// never advertises in production.
fn plexus_management_refusal(body: &Value) -> Option<Value> {
    let method = body.get("method")?.as_str()?;
    (method != READ_BULK_OPERATION).then(|| {
        json!({"isError": true, "error": {"code": "unknown_method", "message": format!("'{method}' is not a plexus management operation")}})
    })
}

pub(crate) async fn fake_daemon_with_read_reply(reply: Value, bulk: bool) -> FakeDaemon {
    fake_daemon(DaemonScript {
        reply: Some(Arc::new(move |body, _| {
            if let Some(refusal) = plexus_management_refusal(body) {
                refusal
            } else if body["name"] == "role.describe" {
                json!({"capabilities": if bulk { vec![READ_BULK_CAPABILITY] } else { vec![] }})
            } else {
                reply.clone()
            }
        })),
        ..DaemonScript::default()
    })
    .await
}

pub(crate) async fn fake_daemon_with_gated_read_reply(
    reply: Value,
) -> (FakeDaemon, Arc<FirstReplyPause>) {
    let pause = Arc::new(FirstReplyPause::default());
    let daemon = fake_daemon(DaemonScript {
        reply: Some(Arc::new(move |_, _| reply.clone())),
        first_reply_pause: Some(pause.clone()),
        ..Default::default()
    })
    .await;
    (daemon, pause)
}

#[tokio::test]
async fn published_sdk_reservation_expired_budget_names_timeout_without_enqueuing() {
    let daemon = fake_daemon(DaemonScript::default()).await;
    let relay = GhRelay {
        transport: daemon.transport().await,
    };
    let error = relay
        .reserve_bot(
            "/project",
            "reserved-timeout",
            &delegating_stamp(),
            github_call(json!({"op":"bot_request","request_nonce":"expired"})),
            tokio::time::Instant::now() - Duration::from_millis(1),
        )
        .await
        .err()
        .unwrap();
    assert_eq!(error.reason, "reservation_timeout");
    assert_eq!(error.text(),"bot writes from background commands are briefly unavailable (reservation_timeout); retry in a few seconds.");
    assert!(daemon.requests().is_empty());
    assert!(daemon.opens().is_empty());
}

#[tokio::test]
async fn published_sdk_reservation_reply_drop_releases_its_scoped_lease_after_enqueue() {
    let daemon = fake_daemon(DaemonScript {
        hold_first_request: true,
        ..Default::default()
    })
    .await;
    let relay = GhRelay {
        transport: daemon.transport().await,
    };
    let slot = ManualSocketClock::new()
        .wait(relay.reserve_bot(
            "/project",
            "reserved-cancel",
            &delegating_stamp(),
            github_call(json!({"op":"bot_request","request_nonce":"cancel-after-send"})),
            tokio::time::Instant::now() + RELAY_CALL_TIMEOUT,
        ))
        .await
        .unwrap();
    let queued = slot.send().unwrap();
    tokio::time::timeout(Duration::from_secs(15), async {
        while daemon.requests().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    drop(queued);
    assert_eq!(daemon.closes(1).await.len(), 1);
    assert_eq!(
        daemon.requests().len(),
        1,
        "dropping a reply cannot turn an already-dequeued mutation into a zero-send claim"
    );
}

#[tokio::test]
async fn published_sdk_reservation_old_connection_cleanup_cannot_close_a_replacement_slot() {
    let daemon = fake_daemon(DaemonScript::default()).await;
    let relay = GhRelay {
        transport: daemon.transport().await,
    };
    let old = ManualSocketClock::new()
        .wait(relay.reserve_bot(
            "/project",
            "same-session",
            &delegating_stamp(),
            github_call(json!({"op":"bot_request","request_nonce":"old-unsent"})),
            tokio::time::Instant::now() + RELAY_CALL_TIMEOUT,
        ))
        .await
        .unwrap();
    // Keep the old socket alive so its GOODBYE proves lease cleanup rather
    // than disappearing with the last consumer when the reservation drops.
    let _old_consumer = relay.transport.consumer.lock().await.clone().unwrap();
    let replacement = daemon.transport().await;
    let consumer = replacement.consumer.lock().await.clone().unwrap();
    *relay.transport.consumer.lock().await = Some(consumer);
    let current = ManualSocketClock::new()
        .wait(relay.reserve_bot(
            "/project",
            "same-session",
            &delegating_stamp(),
            github_call(json!({"op":"bot_request","request_nonce":"new-send"})),
            tokio::time::Instant::now() + RELAY_CALL_TIMEOUT,
        ))
        .await
        .unwrap();
    drop(old);
    assert_eq!(
        daemon.closes(1).await.len(),
        1,
        "the old generation is released without waiting for the new one"
    );
    let reply = current.send().unwrap().response().await.unwrap();
    assert_eq!(facade_reply(&reply)["result"]["status"], "completed");
    assert_eq!(daemon.requests().len(), 1);
    assert_eq!(
        daemon.requests()[0]["arguments"]["request_nonce"],
        "new-send"
    );
    assert_eq!(daemon.closes(2).await.len(), 2);
}

#[tokio::test]
async fn published_sdk_reservation_deadline_bounds_waiting_for_the_consumer_slot() {
    let daemon = fake_daemon(DaemonScript::default()).await;
    let relay = GhRelay {
        transport: daemon.transport().await,
    };
    let slot = relay.transport.consumer.lock().await;
    tokio::time::pause();
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        relay.reserve_bot(
            "/project",
            "consumer-slot-deadline",
            &delegating_stamp(),
            github_call(json!({"op":"bot_request"})),
            tokio::time::Instant::now() + Duration::from_millis(50),
        ),
    )
    .await;
    drop(slot);
    let refusal = result
        .expect("the reservation deadline must bound consumer-slot contention")
        .err()
        .expect("no reservation is possible while the consumer slot is locked");
    assert_eq!(
        refusal.code,
        crate::gh_shim_speech::Code::AuthorityUnavailable
    );
    assert_eq!(refusal.reason, "reservation_timeout");
    assert!(daemon.opens().is_empty());
    assert!(daemon.requests().is_empty());
}

#[tokio::test]
async fn published_sdk_reservation_deadline_bounds_waiting_for_a_route_lease() {
    let daemon = fake_daemon(DaemonScript::default()).await;
    let relay = GhRelay {
        transport: daemon.transport().await,
    };
    let holders = relay.transport.leases.holders.lock().await;
    tokio::time::pause();
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        relay.reserve_bot(
            "/project",
            "lease-deadline",
            &delegating_stamp(),
            github_call(json!({"op":"bot_request"})),
            tokio::time::Instant::now() + Duration::from_millis(50),
        ),
    )
    .await;
    tokio::time::resume();
    drop(holders);
    let refusal = result
        .expect("the reservation deadline must bound route-lease contention")
        .err()
        .expect("no reservation is possible while route leases are locked");
    assert_eq!(refusal.reason, "reservation_timeout");
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if Arc::strong_count(&relay.transport.leases) == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the detached owner must release its expired lease");
    assert!(relay.transport.leases.holders.lock().await.is_empty());
    assert!(daemon.opens().is_empty());
    assert!(daemon.requests().is_empty());
}

#[tokio::test]
async fn published_sdk_reservation_deadline_during_open_retains_cleanup_ownership() {
    let pause = Arc::new(LeaseTestPause::default());
    let daemon = fake_daemon(DaemonScript {
        scoped_open_pause: Some(pause.clone()),
        ..Default::default()
    })
    .await;
    let relay = GhRelay {
        transport: daemon.transport().await,
    };
    let mut clock = ManualSocketClock::new();
    let budget = Duration::from_millis(100);
    let stamp = delegating_stamp();
    let result = relay.reserve_bot(
        "/project",
        "open-deadline",
        &stamp,
        github_call(json!({"op":"bot_request"})),
        tokio::time::Instant::now() + budget,
    );
    tokio::pin!(result);
    clock.wait(async {
        tokio::select! {
            _ = pause.acquired.notified() => {},
            _ = &mut result => panic!("reservation finished before a route open reached the daemon"),
        }
    }).await;
    tokio::time::advance(budget + Duration::from_millis(1)).await;
    let refusal = clock
        .wait(&mut result)
        .await
        .err()
        .expect("the paused open must not produce a reservation before the deadline");
    pause.resume.notify_one();
    drop(clock);
    assert_eq!(refusal.reason, "reservation_timeout");
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let cleaned = {
                let log = daemon.log.lock().unwrap();
                !log.closes.is_empty() || log.connections_closed > 0
            };
            if cleaned {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the timed-out open must release its route or close its original connection");
    assert!(daemon.requests().is_empty());
}

#[tokio::test]
async fn published_sdk_reservation_canceled_open_registers_and_releases_without_sending() {
    let pause = Arc::new(LeaseTestPause::default());
    let daemon = fake_daemon(DaemonScript {
        scoped_open_pause: Some(pause.clone()),
        ..Default::default()
    })
    .await;
    let relay = Arc::new(GhRelay {
        transport: daemon.transport().await,
    });
    let mut clock = ManualSocketClock::new();
    let owner = relay.clone();
    let request = tokio::spawn(async move {
        owner
            .reserve_bot(
                "/project",
                "open-canceled",
                &delegating_stamp(),
                github_call(json!({"op":"bot_request"})),
                tokio::time::Instant::now() + RELAY_CALL_TIMEOUT,
            )
            .await
    });
    clock.wait(pause.acquired.notified()).await;
    request.abort();
    assert!(request.await.err().unwrap().is_cancelled());
    pause.resume.notify_one();
    // Let the late open finish under the same frozen deadline before checking
    // the GOODBYE. Otherwise the SDK could time out before the owner can close it.
    assert_eq!(clock.wait(daemon.closes(1)).await.len(), 1);
    assert!(daemon.requests().is_empty());
}

#[tokio::test]
async fn never_issued_bot_ticket_is_unknown_before_serving_or_authority() {
    let root = tempfile::tempdir().unwrap();
    drop(crate::db::open(&root.path().join("aft.db")).unwrap());
    let service = crate::gh_shim_speech::service::record_service(root.path());
    assert!(!service.try_serve(), "the fixture has no serving runtime");
    let mut routes = RouteScopes::default();
    routes.speech = Some(service);
    let params = bot_params("0123456789abcdef0123456789abcdef", "never-issued");
    let transport = FakeTransport::scoped();
    let answer = relay(
        &transport,
        RelayCall {
            operation: BOT_REQUEST_OPERATION,
            params: &params,
            first_party: true,
            route_scopes: &routes,
        },
        &|_| {},
    )
    .await;
    assert_eq!(answer.data["refusal_code"], "ticket_unknown");
    assert_eq!(answer.data["stage"], "ticket");
    assert!(transport.calls().is_empty());
}

#[tokio::test]
async fn governed_write_reply_budget_starts_at_send_and_outlasts_preflight() {
    assert_eq!(WRITE_REPLY_TIMEOUT, Duration::from_secs(160));
    let pause = Arc::new(FirstReplyPause::default());
    let daemon = fake_daemon(DaemonScript {
        first_reply_pause: Some(pause.clone()),
        ..Default::default()
    })
    .await;
    let mut transport = daemon.transport().await;
    let mut clock = ManualSocketClock::new();
    transport.write_reply_timeout = Duration::from_millis(800);
    let slot = clock
        .wait(transport.reserve_scoped(
            "/project",
            "slow-write",
            &delegating_stamp(),
            github_call(json!({"op":"bot_request", "request_nonce":"slow-once"})),
            tokio::time::Instant::now() + Duration::from_millis(500),
        ))
        .await
        .unwrap();
    tokio::time::advance(Duration::from_millis(400)).await;
    let queued = slot.send().unwrap();
    clock.wait(pause.received.notified()).await;
    // At 850 ms, both preflight and a reply budget started at reservation
    // would have expired. The write has only waited 450 ms since send.
    tokio::time::advance(Duration::from_millis(450)).await;
    pause.release.notify_one();
    let response = clock.wait(queued.response()).await;
    assert!(response.is_ok(), "{response:?}");
    drop(clock);
    assert_eq!(
        daemon.requests().len(),
        1,
        "a slow write must not be resent"
    );
    assert_eq!(
        daemon.requests()[0]["arguments"]["request_nonce"],
        "slow-once"
    );
    assert_eq!(daemon.closes(1).await.len(), 1);
}

#[tokio::test]
async fn governed_write_reply_after_lease_budget_is_still_unknown_without_resending() {
    let pause = Arc::new(FirstReplyPause::default());
    let daemon = fake_daemon(DaemonScript {
        first_reply_pause: Some(pause.clone()),
        ..Default::default()
    })
    .await;
    let mut transport = daemon.transport().await;
    let mut clock = ManualSocketClock::new();
    let reply_budget = Duration::from_millis(600);
    transport.write_reply_timeout = reply_budget;
    let slot = clock
        .wait(transport.reserve_scoped(
            "/project",
            "late-write",
            &delegating_stamp(),
            github_call(json!({"op":"bot_request", "request_nonce":"late-once"})),
            tokio::time::Instant::now() + Duration::from_millis(500),
        ))
        .await
        .unwrap();
    let queued = slot.send().unwrap();
    clock.wait(pause.received.notified()).await;
    // Expire the reply budget only after the daemon has seen the write, and
    // make the daemon wait until after the timeout to attempt its reply.
    tokio::time::advance(reply_budget + Duration::from_millis(1)).await;
    let response = clock.wait(queued.response()).await;
    assert!(
        matches!(response, Err(crate::gh_shim_speech::partner::QueuedResponseError::Unknown(ref cause)) if cause == "reply_timeout"),
        "{response:?}"
    );
    pause.release.notify_one();
    clock.wait(pause.attempted.notified()).await;
    drop(clock);
    tokio::time::timeout(Duration::from_secs(30), async {
        while !transport.leases.holders.lock().await.is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("timeout must release the lease even when its failed connection is closed");
    assert_eq!(daemon.requests().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn pre_send_unreachable_retry_is_bounded_and_preserves_refusals() {
    use crate::gh_shim_speech::{Code, Refusal};
    let unavailable = || {
        let mut error = crate::gh_shim_speech::service::binding_refusal(
            Code::AuthorityUnavailable,
            "binding_unverifiable",
            "connection refused",
        );
        error.retry_before_send = true;
        error
    };
    for recover in [true, false] {
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let started = tokio::time::Instant::now();
        let mut retry = PreSendRetry::new(started + Duration::from_secs(10));
        let result = retry
            .run(|| {
                let attempt = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let error = unavailable();
                async move {
                    if recover && attempt == 1 {
                        Ok(())
                    } else {
                        Err(error)
                    }
                }
            })
            .await;
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert_eq!(
            tokio::time::Instant::now() - started,
            Duration::from_secs(4)
        );
        if recover {
            assert!(result.is_ok());
        } else {
            assert_eq!(result.unwrap_err().wire_data(), unavailable().wire_data());
        }
        let mut calls = 0;
        let _ = retry
            .run(|| {
                calls += 1;
                std::future::ready(Err::<(), _>(unavailable()))
            })
            .await;
        assert_eq!(calls, 1, "binding and reservation share a single retry");
    }
    for reason in ["no_binding_row", "binding_changed", "repository_denied"] {
        let expected = Refusal::new(Code::IdentityConflict, reason);
        let mut calls = 0;
        let mut retry = PreSendRetry::new(tokio::time::Instant::now() + Duration::from_secs(10));
        let result = retry
            .run(|| {
                calls += 1;
                std::future::ready(Err::<(), _>(expected.clone()))
            })
            .await;
        assert_eq!(result.unwrap_err(), expected);
        assert_eq!(calls, 1, "{reason} is a real refusal, not an outage");
    }
}

#[tokio::test]
async fn warming_reservation_is_a_retryable_pre_send_outage_not_a_binding_refusal() {
    let daemon = fake_daemon(DaemonScript {
        refuse_scoped_opens: Some("module_warming".into()),
        announce_scoped_refusals: true,
        ..Default::default()
    })
    .await;
    let mut clock = ManualSocketClock::new();
    let consumer = clock.wait(daemon.consumer()).await;
    let mut announced = consumer.control_pushes(8);
    let open_budget = Duration::from_millis(40);
    let transport = SubcRelayTransport::with_consumer(consumer, Some(open_budget));
    let stamp = delegating_stamp();
    let (result, ()) = clock
        .wait(async {
            tokio::join!(
                transport.reserve_scoped(
                    "/project",
                    "warming",
                    &stamp,
                    github_call(json!({"op":"bot_request","request_nonce":"not-sent"})),
                    tokio::time::Instant::now() + Duration::from_secs(1),
                ),
                async {
                    let push = announced
                        .recv()
                        .await
                        .expect("daemon must acknowledge the warming refusal");
                    assert_eq!(push.op, "test.route_open_refused");
                    tokio::time::advance(open_budget + Duration::from_millis(1)).await;
                }
            )
        })
        .await;
    let error = match result {
        Ok(_) => panic!("warming cannot admit a write"),
        Err(error) => error,
    };
    assert_eq!(error.reason, "relay_unavailable");
    assert!(error.retry_before_send);
    assert!(daemon.requests().is_empty());
    for code in ["module_warming", "module_reloading", "target_unavailable"] {
        assert!(TransportError::Refused {
            code: code.into(),
            message: "unreachable".into()
        }
        .unreachable_before_send());
    }
    for code in [
        "no_binding_row",
        "policy_denied",
        "binding_mismatch",
        "scope_ended",
    ] {
        assert!(!TransportError::Refused {
            code: code.into(),
            message: "refused".into()
        }
        .unreachable_before_send());
    }
    assert!(!TransportError::OutcomeUnknown("sent".into()).unreachable_before_send());
}

#[tokio::test(start_paused = true)]
async fn pre_send_retry_never_outlives_the_overall_preflight_deadline() {
    let started = tokio::time::Instant::now();
    let mut retry = PreSendRetry::new(started + Duration::from_secs(2));
    let error = retry
        .run(|| async {
            tokio::time::sleep(Duration::from_secs(20)).await;
            Ok::<(), crate::gh_shim_speech::Refusal>(())
        })
        .await
        .unwrap_err();
    assert_eq!(error.reason, "reservation_timeout");
    assert_eq!(
        tokio::time::Instant::now() - started,
        Duration::from_secs(2)
    );
}

#[tokio::test]
async fn a_long_reply_budget_does_not_allow_enqueue_after_preflight_expires() {
    let daemon = fake_daemon(DaemonScript::default()).await;
    let transport = daemon.transport().await;
    let mut clock = ManualSocketClock::new();
    let slot = clock
        .wait(transport.reserve_scoped(
            "/project",
            "expired-before-send",
            &delegating_stamp(),
            github_call(json!({"op":"bot_request","request_nonce":"never-enqueued"})),
            tokio::time::Instant::now() + Duration::from_secs(1),
        ))
        .await
        .unwrap();
    tokio::time::advance(Duration::from_secs(2)).await;
    let error = slot
        .send()
        .err()
        .expect("expired preparation must not enqueue a write");
    assert_eq!(error.reason, "reservation_timeout");
    assert!(daemon.requests().is_empty());
}

#[tokio::test]
async fn real_route_open_policy_refusal_never_acquires_the_outage_retry_marker() {
    let daemon = fake_daemon(DaemonScript {
        refuse_scoped_opens: Some("policy_denied".into()),
        ..Default::default()
    })
    .await;
    let transport = daemon.transport().await;
    let mut clock = ManualSocketClock::new();
    let error = clock
        .wait(transport.reserve_scoped(
            "/project",
            "policy-refused",
            &delegating_stamp(),
            github_call(json!({"op":"bot_request","request_nonce":"denied"})),
            tokio::time::Instant::now() + Duration::from_secs(1),
        ))
        .await
        .err()
        .unwrap();
    assert!(!error.retry_before_send);
    assert_eq!(error.reason, "relay_unavailable");
    assert!(daemon.requests().is_empty());
    assert_eq!(daemon.opens().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn shim_binding_version_check_retries_only_a_pre_send_outage_once() {
    let live = crate::gh_shim_ticket::ScopedTicket::issue_with_scope(
        "ses-binding-outage",
        "call-binding-outage",
        "/p",
        &|| Some(delegating_stamp()),
    );
    let redeemed = crate::gh_shim_ticket::redeem(live.value().unwrap()).unwrap();
    let unavailable = TransportError::Unavailable("connection refused".into());
    let bindings = json!({"repo_binding_generation": 3, "bindings": []});
    for recover in [true, false] {
        let transport = FakeTransport::default();
        transport.push_plexus(Err(unavailable.clone()));
        transport.push_plexus(if recover {
            Ok(bindings.clone())
        } else {
            Err(unavailable.clone())
        });
        let started = tokio::time::Instant::now();
        let reply = bindings_read(&transport, &redeemed).await;
        if recover {
            assert_eq!(reply, RelayReply::relayed(bindings.clone()));
        } else {
            assert_eq!(reply, transport_refusal("plexus", unavailable.clone()));
        }
        let calls = transport.calls();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].2, calls[1].2);
        assert_eq!(calls[0].2["arguments"]["op"], "bindings.read_for_agent");
        assert_eq!(
            tokio::time::Instant::now() - started,
            Duration::from_secs(4)
        );
    }
    let transport = FakeTransport::default();
    let denied = TransportError::Refused {
        code: "no_binding_row".into(),
        message: "no binding".into(),
    };
    transport.push_plexus(Err(denied.clone()));
    let reply = bindings_read(&transport, &redeemed).await;
    assert_eq!(reply, transport_refusal("plexus", denied));
    assert_eq!(transport.calls().len(), 1);
}

/// The action-digest gate logs where it decides and returns the decision.
/// One test per outcome path below; each asserts the gate's return value,
/// which is what the new `gh_shim action_digest:` line prints.
#[tokio::test]
async fn action_digest_gate_reports_sent_for_write_and_read() {
    // Write sent: capable provider plus a vendored bot action.
    let daemon = fake_daemon(DaemonScript {
        reply: Some(Arc::new(|body, _| {
            if body["name"] == "role.describe" {
                json!({"capabilities": [capabilities::ACTION_DIGEST_CAPABILITY]})
            } else {
                json!({"result": {"sent": true}})
            }
        })),
        ..Default::default()
    })
    .await;
    let transport = daemon.transport().await;
    let consumer = transport.consumer().await.unwrap();
    transport
        .write_capabilities
        .discover(consumer.clone())
        .unwrap()
        .await
        .unwrap();
    let mut body = github_call(
        json!({"op":"bot_request", "request_nonce":"sent-nonce", "request":{"action":"issue comment"}}),
    );
    let outcome = transport
        .write_capabilities
        .prepare_write(&consumer, &mut body);
    match &outcome {
        capabilities::ActionDigestOutcome::Sent { prefix } => {
            let digest = body["arguments"]["action_digest"]
                .as_str()
                .expect("digest inserted");
            assert_eq!(digest.len(), 64);
            assert_eq!(prefix, &digest[..12]);
        }
        other => panic!("expected sent, got {other:?}"),
    }

    // Read sent: capable provider plus a vendored read action.
    let mut body = json!({"name":"github_read", "arguments":{"action":"github.search.code", "repository":"cortexkit/aft", "args":{"q":"needle"}}});
    let description = json!({"capabilities":[capabilities::ACTION_DIGEST_CAPABILITY]});
    let outcome = capabilities::WriteCapabilities::prepare_read(&mut body, &description);
    match &outcome {
        capabilities::ActionDigestOutcome::Sent { prefix } => {
            let digest = body["arguments"]["action_digest"]
                .as_str()
                .expect("digest inserted");
            assert_eq!(prefix, &digest[..12]);
        }
        other => panic!("expected sent, got {other:?}"),
    }
}

#[tokio::test]
async fn action_digest_gate_omitted_without_capability() {
    // Write omitted: provider never advertised the capability.
    let daemon = fake_daemon(DaemonScript::default()).await;
    let transport = daemon.transport().await;
    let consumer = transport.consumer().await.unwrap();
    let mut body = github_call(
        json!({"op":"bot_request", "request_nonce":"absent-nonce", "request":{"action":"issue comment"}}),
    );
    let outcome = transport
        .write_capabilities
        .prepare_write(&consumer, &mut body);
    assert_eq!(
        outcome,
        capabilities::ActionDigestOutcome::Omitted {
            reason: capabilities::REASON_CAPABILITY_ABSENT
        }
    );
    assert!(body["arguments"].get("action_digest").is_none());

    // Read omitted: same, without the capability advertisement.
    let mut body = json!({"name":"github_read", "arguments":{"action":"github.search.code", "repository":"cortexkit/aft", "args":{"q":"needle"}}});
    let outcome = capabilities::WriteCapabilities::prepare_read(&mut body, &json!({}));
    assert_eq!(
        outcome,
        capabilities::ActionDigestOutcome::Omitted {
            reason: capabilities::REASON_CAPABILITY_ABSENT
        }
    );
}

#[tokio::test]
async fn action_digest_gate_omitted_without_vocabulary_action() {
    // Write omitted: capable provider but no digest for this action.
    let daemon = fake_daemon(DaemonScript {
        reply: Some(Arc::new(|body, _| {
            if body["name"] == "role.describe" {
                json!({"capabilities": [capabilities::ACTION_DIGEST_CAPABILITY]})
            } else {
                json!({"result": {"sent": true}})
            }
        })),
        ..Default::default()
    })
    .await;
    let transport = daemon.transport().await;
    let consumer = transport.consumer().await.unwrap();
    transport
        .write_capabilities
        .discover(consumer.clone())
        .unwrap()
        .await
        .unwrap();
    let mut body = github_call(
        json!({"op":"bot_request", "request_nonce":"unknown-nonce", "request":{"action":"unknown-action-not-for-log"}}),
    );
    let outcome = transport
        .write_capabilities
        .prepare_write(&consumer, &mut body);
    assert_eq!(
        outcome,
        capabilities::ActionDigestOutcome::Omitted {
            reason: capabilities::REASON_NO_VOCABULARY_ACTION
        }
    );

    // Read omitted: capable provider but no digest for this action.
    let mut body = json!({"name":"github_read", "arguments":{"action":"unknown.read", "repository":"cortexkit/aft", "args":{}}});
    let description = json!({"capabilities":[capabilities::ACTION_DIGEST_CAPABILITY]});
    let outcome = capabilities::WriteCapabilities::prepare_read(&mut body, &description);
    assert_eq!(
        outcome,
        capabilities::ActionDigestOutcome::Omitted {
            reason: capabilities::REASON_NO_VOCABULARY_ACTION
        }
    );
}

#[test]
fn action_digest_gate_omitted_for_unsupported_read() {
    // Reads that cannot map to a single vocabulary action report
    // `unsupported_action`; writes never return this reason.
    let mut body = json!({"name":"github_read", "arguments":{"action":"github.repo.get", "repository":"cortexkit/aft", "args":{"path":"branches/feature%2Ftopic"}}});
    let description = json!({"capabilities":[capabilities::ACTION_DIGEST_CAPABILITY]});
    let outcome = capabilities::WriteCapabilities::prepare_read(&mut body, &description);
    assert_eq!(
        outcome,
        capabilities::ActionDigestOutcome::Omitted {
            reason: capabilities::REASON_UNSUPPORTED_ACTION
        }
    );
    assert!(body["arguments"].get("action_digest").is_none());
}

/// When Service Connections rejects the digest, the retry sends without it
/// and logs `omitted reason=provider_rejected` with the same keys, so the
/// earlier `sent` line is not mistaken for the send that reached GitHub.
#[test]
fn read_fallback_logs_provider_rejected_when_digest_rejected() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let daemon = rt.block_on(fake_daemon(DaemonScript {
        reply: Some(Arc::new(|body, _| {
            if body["name"] == "role.describe" {
                return json!({"capabilities": [capabilities::ACTION_DIGEST_CAPABILITY]});
            }
            // Live providers reject the extra field before sending to GitHub.
            if body["arguments"]["action_digest"].is_string()
                || body["params"]["action_digest"].is_string()
            {
                return json!({"error":{"code":"invalid_request","message":"github_read requires only action, repository (string or string array), and args (object)","transmission":"not_sent"}});
            }
            json!({"result": {"sent": true}})
        })),
        ..Default::default()
    }));
    let transport = rt.block_on(daemon.transport());
    let selector = scope_selector(&read_worker_stamp());
    let tool = read_call(
        &serde_json::from_value(read_params("unused")["request"].clone()).unwrap(),
        false,
    );
    let (result, lines) = crate::logging::capture_log_lines(|| {
        rt.block_on(transport.plexus("/p", "read-fallback", Some(&selector), tool))
    });
    let reply = result.unwrap();
    assert_eq!(
        reply,
        json!({"result": {"sent": true}}),
        "retry without digest sends"
    );
    let sent = lines
        .iter()
        .find(|line| line.contains("action_digest=sent"))
        .expect("gate logs sent");
    let omitted = lines
        .iter()
        .find(|line| line.contains("action_digest=omitted reason=provider_rejected"))
        .expect("fallback logs provider_rejected");
    for key in [
        "op=github_read",
        "action=github.repo.get",
        "repository=cortexkit/aft",
    ] {
        assert!(sent.contains(key), "{sent}");
        assert!(omitted.contains(key), "{omitted}");
    }
}

/// When `role.describe` fails, the legacy read sends without a digest and
/// logs `omitted reason=describe_unavailable`. The repository uses the relay
/// line's `log_field` cut so long names join exactly.
#[test]
fn read_fallback_logs_describe_unavailable_with_truncated_repository() {
    let long_repo = format!("org/{}", "r".repeat(200));
    let body = json!({"name":"github_read", "arguments":{"action":"github.repo.get", "repository": long_repo, "args":{"path":"pulls/7/files"}}});
    let (outcome, lines) = crate::logging::capture_log_lines(|| {
        capabilities::WriteCapabilities::log_read_fallback(
            &body,
            capabilities::REASON_DESCRIBE_UNAVAILABLE,
        )
    });
    assert_eq!(
        outcome,
        capabilities::ActionDigestOutcome::Omitted {
            reason: capabilities::REASON_DESCRIBE_UNAVAILABLE
        }
    );
    assert_eq!(lines.len(), 1);
    let line = &lines[0];
    assert!(
        line.contains("action_digest=omitted reason=describe_unavailable"),
        "{line}"
    );
    // The relay line truncates repositories with `log_field` (96 bytes);
    // the fallback line must match it instead of printing the full name.
    assert!(
        !line.contains(&long_repo),
        "full long name must not appear: {line}"
    );
    let truncated = format!("org/{}", "r".repeat(92));
    assert!(line.contains(&format!("repository={truncated}")), "{line}");
    assert!(line.contains("action=github.repo.get"), "{line}");
    // The bulk shape joins on the same keys.
    let bulk = json!({"method":"github.read.bulk", "params":{"action":"github.repo.get", "repository": long_repo, "args":{}}});
    let (_, bulk_lines) = crate::logging::capture_log_lines(|| {
        capabilities::WriteCapabilities::log_read_fallback(
            &bulk,
            capabilities::REASON_PROVIDER_REJECTED,
        )
    });
    assert!(bulk_lines[0].contains("action_digest=omitted reason=provider_rejected"));
    assert!(bulk_lines[0].contains(&format!("repository={truncated}")));
}
