use super::fake::golden;
#[cfg(test)]
use super::fake::refusal;
use super::fake::FakeClaustrum;
use super::fake::NONCE;
use super::*;

#[cfg(test)]
use crate::secret::parse_answer;
#[cfg(test)]
use crate::secret::SecretUseAnswer;
#[cfg(test)]
use crate::secret::SecretUseRefusal;
#[cfg(test)]
use crate::secret::SecretUseReply;

fn principal(module_id: &str) -> ConsumerIdentity {
    ConsumerIdentity {
        module_id: module_id.into(),
        launch_nonce: NONCE.into(),
    }
}

pub fn transport(daemon: &FakeClaustrum) -> SubcSecretUseTransport {
    SubcSecretUseTransport {
        connection_file: daemon.path.clone(),
        identity: BindIdentity::new("aft-secret-use", "secret-call"),
        timeout: Duration::from_secs(2),
        worker: Arc::default(),
        test_principal: None,
    }
}

fn call(transport: &SubcSecretUseTransport, params: Value) -> Value {
    serde_json::from_slice(&transport.dispatch(params, principal("aft")).unwrap()).unwrap()
}

#[test]
#[cfg(unix)]
fn program_input_cancel_opens_the_same_scope_as_its_stamp() {
    let daemon = FakeClaustrum::start();
    daemon.state.lock().unwrap().advertises_program_input = true;
    let mut transport = transport(&daemon);
    transport.test_principal = Some(principal("aft"));
    let stamp: ScopeStamp = serde_json::from_value(golden(0)["stamp"].clone()).unwrap();
    let start_id = "b".repeat(32);
    let request = Cancel {
        start_id: start_id.clone(),
        stamp: stamp.clone(),
    };

    for answer in [CancelAnswer::Cancelled, CancelAnswer::NotOpen] {
        assert_eq!(transport.secret_cancel(&request), answer);
    }
    let state = daemon.state.lock().unwrap();
    assert_eq!(state.cancels.len(), 2);
    let selector = json!(ScopeSelector::new(
        stamp.owner.clone(),
        stamp.scope_ref.clone(),
        Some(stamp.scope_epoch)
    ));
    for (scope, params) in &state.cancels {
        assert_eq!(scope, &selector);
        assert_eq!(params, &json!({"start_id":start_id, "stamp":stamp}));
    }
}

#[test]
#[cfg(unix)]
fn program_input_cancel_distinguishes_a_vault_refusal_from_transport_failure() {
    let daemon = FakeClaustrum::start();
    let mut transport = transport(&daemon);
    transport.test_principal = Some(principal("aft"));
    let request = Cancel {
        stamp: serde_json::from_value(golden(0)["stamp"].clone()).unwrap(),
        start_id: "b".repeat(32),
    };
    assert_eq!(transport.secret_cancel(&request), CancelAnswer::Unavailable);
    daemon.state.lock().unwrap().advertises_program_input = true;
    daemon.state.lock().unwrap().cancel_error = Some("unknown_method");
    assert_eq!(transport.secret_cancel(&request), CancelAnswer::Unavailable);
    daemon.state.lock().unwrap().cancel_error = Some("invalid_params");
    assert_eq!(transport.secret_cancel(&request), CancelAnswer::Refused);
}

#[test]
fn secret_use_route_preserves_the_stamp_and_releases_only_after_phone_approval() {
    let daemon = FakeClaustrum::start();
    let transport = transport(&daemon);
    let pending = call(&transport, golden(0));
    assert_eq!(pending, json!({"result":golden(5)}));
    assert_eq!(
        call(&transport, golden(1)),
        pending,
        "defaults recover the same statement bytes"
    );
    daemon
        .state
        .lock()
        .unwrap()
        .approve(pending["result"]["statement_b64url"].as_str().unwrap());
    let released = call(&transport, golden(0));
    assert_eq!(released, json!({"result":golden(3)}));
    let SecretUseAnswer::Reply(SecretUseReply::ReleasedApiKey(key)) =
        parse_answer(&released).unwrap()
    else {
        panic!("the approved API key must be released");
    };
    assert_eq!(key.material(), b"sk-example");
    assert!(!format!("{key:?}").contains("sk-example"));
    assert!(!format!("{key:?}").contains("c2stZXhhbXBsZQ"));
    let state = daemon.state.lock().unwrap();
    assert_eq!(state.calls, 3);
    assert_eq!(state.connections, 1);
    assert_eq!(state.opens.len(), 1);
    for open in &state.opens {
        assert_eq!(
            open["consumer_identity"],
            json!({"module_id":"aft","launch_nonce":NONCE})
        );
        let stamp: ScopeStamp = serde_json::from_value(golden(0)["stamp"].clone()).unwrap();
        assert_eq!(
            open["scope"],
            json!(ScopeSelector::new(
                stamp.owner,
                stamp.scope_ref,
                Some(stamp.scope_epoch)
            ))
        );
    }
}

#[test]
fn secret_use_route_keeps_module_errors_distinct_from_uniform_not_found() {
    let daemon = FakeClaustrum::start();
    let transport = transport(&daemon);
    let mut extra_name = golden(0);
    extra_name["display_name"] = json!("not trusted");
    let rejected = call(&transport, extra_name);
    assert_eq!(
        parse_answer(&rejected).unwrap().refusal(),
        Some(SecretUseRefusal::InvalidParams)
    );

    let mut unknown = golden(0);
    unknown["name"] = json!("unknown");
    let not_found = call(&transport, unknown);
    assert_eq!(not_found, refusal("not_found", "permanent"));
    let mut mismatch = golden(0);
    mismatch["target"]["host"] = json!("other.test");
    assert_eq!(call(&transport, mismatch), not_found);
    let mut mismatch = golden(0);
    mismatch["target"]["path"] = json!("/repos/another");
    assert_eq!(call(&transport, mismatch), not_found);
    assert!(daemon.state.lock().unwrap().pending.is_empty());
}

#[test]
fn secret_use_route_maps_all_sender_refusals_without_releasing_material() {
    use SecretUseRefusal::*;
    let daemon = FakeClaustrum::start();
    let transport = transport(&daemon);
    let mut oversized = golden(0);
    oversized["name"] = json!("a".repeat(65));
    let limit = call(&transport, oversized);
    assert_eq!(limit, refusal("limit_exceeded", "context_overflow"));
    assert_eq!(parse_answer(&limit).unwrap().refusal(), Some(LimitExceeded));
    for expected in [SetupIncomplete, PendingLimit, StoreError] {
        {
            let mut state = daemon.state.lock().unwrap();
            state.setup_incomplete = expected == SetupIncomplete;
            state.other_pending_in_scope = if expected == PendingLimit { 8 } else { 0 };
            state.store_error = expected == StoreError;
        }
        let answer = parse_answer(&call(&transport, golden(0))).unwrap();
        assert_eq!(answer.refusal(), Some(expected));
    }
}

#[test]
fn secret_use_fake_grant_lookup_is_independent_of_requested_coverage_and_covers_linked_workers() {
    let daemon = FakeClaustrum::start();
    let head_transport = transport(&daemon);
    let mut head = golden(0);
    head["coverage"] = json!("agent_and_workers");
    let pending = call(&head_transport, head);
    daemon
        .state
        .lock()
        .unwrap()
        .approve(pending["result"]["statement_b64url"].as_str().unwrap());
    assert_eq!(
        call(&head_transport, golden(1)),
        json!({"result":golden(3)})
    );
    let transport = transport(&daemon);
    let mut worker = golden(0);
    worker["stamp"] = golden(2)["stamp"].clone();
    assert_eq!(
        call(&transport, worker.clone()),
        json!({"result":golden(3)})
    );
    worker["stamp"]["parent_state"] = json!("ended");
    assert!(matches!(
        parse_answer(&call(&transport, worker)).unwrap(),
        SecretUseAnswer::Reply(SecretUseReply::ApprovalRequired(_))
    ));
}

#[test]
fn secret_use_workers_choice_is_shared_for_heads_and_falls_back_after_a_downgrade() {
    let daemon = FakeClaustrum::start();
    daemon.state.lock().unwrap().advertises_workers_choice = true;
    workers_choice::prepare(&daemon.path);
    wait_for_workers_choice(&daemon);
    let head = golden(0);
    let mut git = head.clone();
    git.as_object_mut().unwrap().remove("name");
    let mut flow = head.clone();
    flow["stamp"]["attributes"]["flow_id"] = json!("flow");
    let mut worker = head.clone();
    worker["stamp"] = golden(2)["stamp"].clone();
    let first = transport(&daemon);
    let next = transport(&daemon);
    call(&first, head.clone());
    call(&next, git.clone());
    call(&transport(&daemon), flow.clone());
    call(&transport(&daemon), worker.clone());
    daemon.state.lock().unwrap().rejects_workers_choice = true;
    let downgraded = call(&next, head.clone());
    let ordinary = call(&next, head.clone());
    assert_eq!(downgraded, ordinary);
    assert_eq!(ordinary["result"]["status"], "approval_required");
    assert_eq!(workers_choice::cached(&daemon.path), None);

    let mut wide_head = head.clone();
    wide_head["coverage"] = json!("agent_and_workers");
    let mut wide_git = git;
    wide_git["coverage"] = json!("agent_and_workers");
    let mut scoped = head.clone();
    scoped["coverage"] = json!("scope");
    let state = daemon.state.lock().unwrap();
    assert_eq!(state.catalog_asks, 1);
    assert_eq!(
        state.params,
        [
            wide_head.clone(),
            wide_git,
            flow,
            worker,
            wide_head,
            scoped,
            head
        ]
    );
}

fn wait_for_workers_choice(daemon: &FakeClaustrum) {
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while workers_choice::cached(&daemon.path) != Some(true) {
        assert!(
            std::time::Instant::now() < deadline,
            "catalog answer not kept"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn secret_use_workers_choice_keeps_the_same_card_across_a_slow_refresh() {
    let daemon = FakeClaustrum::start();
    daemon.state.lock().unwrap().advertises_workers_choice = true;
    workers_choice::prepare(&daemon.path);
    wait_for_workers_choice(&daemon);
    let head = golden(0);
    let first = call(&transport(&daemon), head.clone());

    daemon.state.lock().unwrap().hold_catalog = true;
    workers_choice::prepare_at(
        &daemon.path,
        std::time::Instant::now() + Duration::from_secs(31),
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while daemon.state.lock().unwrap().catalog_asks < 2 {
        assert!(
            std::time::Instant::now() < deadline,
            "refresh did not start"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    let second = call(&transport(&daemon), head);
    assert_eq!(first, second, "coverage changed the pending card");
    let state = daemon.state.lock().unwrap();
    assert_eq!(state.params.len(), 2);
    assert!(state
        .params
        .iter()
        .all(|params| params["coverage"] == "agent_and_workers"));
}

#[test]
fn secret_use_workers_choice_uses_scope_when_the_first_lookup_is_slow() {
    let daemon = FakeClaustrum::start();
    daemon.state.lock().unwrap().hold_catalog = true;
    workers_choice::prepare(&daemon.path);
    assert_eq!(
        call(&transport(&daemon), golden(0)),
        json!({"result":golden(5)})
    );
    let state = daemon.state.lock().unwrap();
    assert_eq!(state.params, [golden(0)]);
}

#[test]
fn secret_use_deadline_covers_scoped_open_reply_and_disconnect_without_secret_errors() {
    for phase in ["open", "reply", "disconnect", "no-daemon"] {
        let daemon = FakeClaustrum::start();
        let mut transport = transport(&daemon);
        // Long enough for a busy computer to connect first: a call that ends
        // before its route is asked for says that there is no route.
        transport.timeout = Duration::from_secs(4);
        {
            let mut state = daemon.state.lock().unwrap();
            state.hold_open = phase == "open";
            state.hold_reply = phase == "reply";
            state.disconnect = phase == "disconnect";
        }
        if phase == "no-daemon" {
            transport.connection_file = daemon.path.with_extension("absent");
        }
        let started = std::time::Instant::now();
        let error = transport.dispatch(golden(0), principal("aft")).unwrap_err();
        let expected = if phase == "no-daemon" {
            NO_ROUTE
        } else {
            UNAVAILABLE
        };
        assert_eq!(error, expected, "{phase}");
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "{phase} exceeded the call deadline"
        );
        assert!(!error.contains("sk-example"));
        assert!(!error.contains("c2stZXhhbXBsZQ"));
    }
}

/// Calls share one connection, so a vault that hangs on the ports would hold up
/// the next key too.
#[test]
fn a_vault_silent_about_ports_holds_the_next_key_only_for_a_moment() {
    let daemon = FakeClaustrum::start();
    daemon.state.lock().unwrap().hold_open = true;
    let mut transport = transport(&daemon);
    transport.timeout = Duration::from_secs(60);
    transport.test_principal = Some(principal("aft"));
    let started = std::time::Instant::now();
    let params = json!({"names": ["test"], "stamp": golden(0)["stamp"]});
    assert_eq!(transport.secret_targets(params).unwrap_err(), UNAVAILABLE);
    daemon.state.lock().unwrap().hold_open = false;
    assert_eq!(
        call(&transport, golden(0)),
        json!({"result":golden(5)}),
        "the key's own ask goes through"
    );
    assert!(started.elapsed() < Duration::from_secs(30));
}

#[test]
fn secret_use_sender_never_sends_a_non_https_target_or_a_nameless_one_off_port_443() {
    let daemon = FakeClaustrum::start();
    let transport = transport(&daemon);
    for (scheme, port, named) in [
        ("http", 443, true),
        ("http", 8443, true),
        ("https", 0, true),
        ("https", 8443, false),
    ] {
        let mut params = golden(0);
        params["target"]["scheme"] = json!(scheme);
        params["target"]["port"] = json!(port);
        if !named {
            params.as_object_mut().unwrap().remove("name");
        }
        assert_eq!(
            transport.dispatch(params, principal("aft")).unwrap_err(),
            UNAVAILABLE
        );
    }
    assert_eq!(daemon.state.lock().unwrap().opens.len(), 0);
    // The vault decides about a named key on any port.
    let mut params = golden(0);
    params["target"]["port"] = json!(8443);
    assert_eq!(
        call(&transport, params.clone()),
        refusal("not_found", "permanent")
    );
    assert_eq!(daemon.state.lock().unwrap().params, [params]);
}

// Negative contract inputs deliberately bypass the sender's typed construction.
// They still travel through the SDK's authenticated connection, scoped open, and
// request path, rather than calling the fake endpoint's handler directly.
fn raw_call(daemon: &FakeClaustrum, identity: Option<ConsumerIdentity>, params: Value) -> Value {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let consumer = aft_base::registration::connect_consumer(
                "secret_transport_test",
                &daemon.path,
                ConsumerOptions::default(),
            )
            .await
            .unwrap();
            let stamp: ScopeStamp = serde_json::from_value(golden(0)["stamp"].clone()).unwrap();
            let route = consumer
                .open_route_scoped(
                    RouteTarget::ManagementSurface {
                        module_id: "claustrum".into(),
                    },
                    BindIdentity::new("secret-contract", "negative"),
                    ScopeSelector::new(stamp.owner, stamp.scope_ref, Some(stamp.scope_epoch)),
                    // A generous positive wait: a busy Windows runner can take
                    // over a second to bind the fake daemon's route.
                    CallOptions {
                        consumer_identity: identity,
                        timeout: Duration::from_secs(30),
                        ..CallOptions::default()
                    },
                )
                .await
                .unwrap();
            let reply = consumer
                .request(
                    &route,
                    serde_json::to_vec(&json!({"method":"secret.use","params":params})).unwrap(),
                    CallOptions {
                        timeout: Duration::from_secs(30),
                        ..CallOptions::default()
                    },
                )
                .await;
            let reply = match reply {
                Ok(bytes) => serde_json::from_slice(&bytes).unwrap(),
                Err(CallError::Module(error)) => json!({"code":error.code,"message":error.message}),
                Err(error) => panic!("fake route failed: {error}"),
            };
            let _ = consumer.close().await;
            reply
        })
}

#[test]
fn fake_claustrum_orders_caller_grammar_scope_and_target_checks() {
    let daemon = FakeClaustrum::start();
    let missing = refusal("not_found", "permanent");
    assert_eq!(
        raw_call(&daemon, Some(principal("other")), json!(null)),
        missing
    );
    assert_eq!(
        raw_call(&daemon, None, golden(0)),
        missing,
        "direct callers are not AFT"
    );
    let mut unstamped = golden(0);
    unstamped["stamp"]
        .as_object_mut()
        .unwrap()
        .remove("owner_authorized");
    assert_eq!(
        raw_call(&daemon, Some(principal("aft")), unstamped),
        missing
    );
    for (field, value) in [("scheme", json!("http")), ("port", json!(8443))] {
        let mut mismatched = golden(0);
        mismatched["target"][field] = value;
        assert_eq!(
            raw_call(&daemon, Some(principal("aft")), mismatched),
            missing
        );
    }
    for target in [
        json!({"scheme":"HTTP","host":"x.test","path":"/repos/a"}),
        json!({"scheme":"https","host":"x.test","path":"/repos/a/%2e"}),
        json!({"scheme":"https","host":"x.test","path":"/repos/a/..;x"}),
        json!({"scheme":"https","host":"x.test","path":"/repos/a?secret"}),
    ] {
        let mut bad = golden(0);
        bad["target"] = target;
        let answer = raw_call(&daemon, Some(principal("aft")), bad);
        assert_eq!(
            parse_answer(&answer).unwrap().refusal(),
            Some(SecretUseRefusal::InvalidParams)
        );
    }
}

#[test]
fn secret_use_module_error_discards_peer_detail_before_returning_the_classification() {
    let daemon = FakeClaustrum::start();
    const KEY: &str = "module-error-credential-0123456789";
    daemon.state.lock().unwrap().module_error_message = Some(KEY.into());
    let transport = transport(&daemon);
    let mut params = golden(0);
    params["display_name"] = json!("invalid sender field");
    let rejected = call(&transport, params);
    assert_eq!(rejected, json!({"code":"invalid_params", "message":""}));
    assert!(!serde_json::to_string(&rejected).unwrap().contains(KEY));
    assert_eq!(
        parse_answer(&rejected).unwrap().refusal(),
        Some(SecretUseRefusal::InvalidParams)
    );
}

#[test]
fn fake_live_expiry_uses_the_documented_statement_field_and_matches_the_pending_reply() {
    use base64::Engine;
    let daemon = FakeClaustrum::start();
    let expires = crate::secret::vault::now_ms() + 600_000;
    daemon.state.lock().unwrap().pending_expires_at_ms = Some(expires);
    let transport = transport(&daemon);
    let reply = call(&transport, golden(0));
    let statement: Value = serde_json::from_slice(
        &base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(reply["result"]["statement_b64url"].as_str().unwrap())
            .unwrap(),
    )
    .unwrap();
    assert_eq!(reply["result"]["expires_at_ms"], expires);
    assert_eq!(statement["request_expires_at_ms"], expires);
    assert!(statement.get("expires_at_ms").is_none());
}

const PRIVATE_MESSAGE: &str = "sk-message-must-not-be-logged";
const PRIVATE_DETAIL: &str = "sk-detail-must-not-be-logged";
const PRIVATE_PATH: &str = "/target-path-must-not-be-logged";

fn private_params() -> Value {
    let mut params = golden(0);
    params["target"]["path"] = json!(PRIVATE_PATH);
    params
}

fn peer_error(code: &str) -> Value {
    json!({"code": code, "message": PRIVATE_MESSAGE, "detail": {"credential": PRIVATE_DETAIL}})
}

fn assert_failure_log(
    call: impl FnOnce() -> Result<Zeroizing<Vec<u8>>, String>,
    expected: &str,
) -> String {
    let (result, lines) = aft_base::logging::capture_log_lines(call);
    let unreachable = [
        "stage=connect",
        "stage=route_open",
        "stage=identity_missing",
    ]
    .iter()
    .any(|stage| expected.starts_with(stage));
    assert_eq!(
        result.unwrap_err(),
        if unreachable { NO_ROUTE } else { UNAVAILABLE }
    );
    assert_eq!(lines.len(), 1, "one WARN per failed call: {lines:?}");
    let line = &lines[0];
    assert!(
        line.starts_with("WARN secret.use transport failed stage="),
        "{line}"
    );
    assert!(line.contains(expected), "{line}");
    for private in [
        PRIVATE_MESSAGE,
        PRIVATE_DETAIL,
        PRIVATE_PATH,
        "sk-example",
        "c2stZXhhbXBsZQ",
    ] {
        assert!(
            !line.contains(private),
            "private material in diagnostic: {line}"
        );
    }
    assert!(!line.contains("message="), "{line}");
    assert!(!line.contains("detail="), "{line}");
    assert!(!line.contains("stamp="), "{line}");
    assert!(!line.contains("params="), "{line}");
    lines.into_iter().next().unwrap()
}

#[test]
fn secret_use_logs_refused_scoped_open_code_and_route_identifiers_only() {
    let daemon = FakeClaustrum::start();
    daemon.state.lock().unwrap().open_error = Some(peer_error("scope_not_carrier"));
    let transport = transport(&daemon);
    let mut params = private_params();
    params["stamp"]["ref"] = json!("98abc73e7203356c1a394ae8239006c4");
    let stamp: ScopeStamp = serde_json::from_value(params["stamp"].clone()).unwrap();
    let line = assert_failure_log(
        || transport.dispatch(params, principal("aft")),
        "stage=route_open variant=NotSent code=scope_not_carrier",
    );
    assert_eq!(line, format!(
        "WARN secret.use transport failed stage=route_open variant=NotSent code=scope_not_carrier scope_kind=head scope_owner=\"reserved:prefrontal-core\" scope_ref=\"98abc73e7203356c1a394ae8239006c4\" scope_epoch={}",
        stamp.scope_epoch
    ));
    assert_eq!(daemon.state.lock().unwrap().calls, 0);
}

#[test]
fn secret_use_logs_module_error_code_without_peer_message_or_detail() {
    let daemon = FakeClaustrum::start();
    daemon.state.lock().unwrap().request_error = Some(peer_error("transient"));
    let transport = transport(&daemon);
    assert_failure_log(
        || transport.dispatch(private_params(), principal("aft")),
        "stage=module_error variant=Module code=transient",
    );
}

#[test]
fn secret_use_logs_unlisted_instead_of_secret_shaped_peer_code() {
    let daemon = FakeClaustrum::start();
    const PRIVATE_CODE: &str = "sk-code-must-not-be-logged";
    daemon.state.lock().unwrap().request_error = Some(peer_error(PRIVATE_CODE));
    let transport = transport(&daemon);
    let line = assert_failure_log(
        || transport.dispatch(private_params(), principal("aft")),
        "stage=module_error variant=Module code=unlisted",
    );
    assert!(!line.contains(PRIVATE_CODE));
}

#[test]
fn secret_use_logs_target_refused_without_the_target() {
    let daemon = FakeClaustrum::start();
    let transport = transport(&daemon);
    let mut params = private_params();
    params["target"]["scheme"] = json!("http");
    assert_failure_log(
        || transport.dispatch(params, principal("aft")),
        "stage=target_refused",
    );
    assert!(daemon.state.lock().unwrap().opens.is_empty());
}

#[test]
fn secret_use_logs_stamp_decode_without_the_stamp_or_decode_error() {
    let daemon = FakeClaustrum::start();
    let transport = transport(&daemon);
    let mut params = private_params();
    params["stamp"] = json!(PRIVATE_DETAIL);
    assert_failure_log(
        || transport.dispatch(params, principal("aft")),
        "stage=stamp_decode",
    );
    assert!(daemon.state.lock().unwrap().opens.is_empty());
}

#[test]
fn secret_use_logs_connect_variant_without_the_connection_file_path() {
    let daemon = FakeClaustrum::start();
    let mut transport = transport(&daemon);
    transport.connection_file = daemon.path.with_file_name(PRIVATE_MESSAGE);
    assert_failure_log(
        || transport.dispatch(private_params(), principal("aft")),
        "stage=connect variant=ConnectionFile",
    );
}

#[test]
fn secret_use_logs_request_variant_without_free_text() {
    let daemon = FakeClaustrum::start();
    daemon.state.lock().unwrap().disconnect = true;
    let transport = transport(&daemon);
    let line = assert_failure_log(
        || transport.dispatch(private_params(), principal("aft")),
        "stage=request variant=OutcomeUnknown",
    );
    assert!(
        !line.contains("code="),
        "a free-text-only error has no code"
    );
}

#[test]
fn secret_use_logs_deadline_once_when_worker_does_not_reply() {
    let daemon = FakeClaustrum::start();
    let mut transport = transport(&daemon);
    transport.timeout = Duration::from_millis(150);
    // Keep the work queued so only the caller's receive deadline can expire.
    // A live scoped open also has an SDK timer that can win with OutcomeUnknown.
    let (sender, mut receiver) = mpsc::channel(QUEUED_WORK_CAPACITY);
    assert!(transport.worker.set(sender).is_ok());
    assert_failure_log(
        || transport.dispatch(private_params(), principal("aft")),
        "stage=deadline",
    );
    assert!(receiver.try_recv().is_ok());
}

#[test]
fn secret_use_logs_worker_failure_when_the_channel_is_closed() {
    let daemon = FakeClaustrum::start();
    let transport = transport(&daemon);
    let (sender, receiver) = mpsc::channel(QUEUED_WORK_CAPACITY);
    drop(receiver);
    assert!(transport.worker.set(sender).is_ok());
    assert_failure_log(
        || transport.dispatch(private_params(), principal("aft")),
        "stage=worker",
    );
}

#[test]
fn secret_use_refuses_a_full_command_queue_as_busy() {
    let daemon = FakeClaustrum::start();
    let transport = transport(&daemon);
    let (sender, _receiver) = mpsc::channel(QUEUED_WORK_CAPACITY);
    let _reserved: Vec<_> = (0..QUEUED_WORK_CAPACITY)
        .map(|_| sender.try_reserve().unwrap())
        .collect();
    assert!(transport.worker.set(sender.clone()).is_ok());
    assert_failure_log(
        || transport.dispatch(private_params(), principal("aft")),
        "stage=busy",
    );
}

#[tokio::test]
async fn secret_use_skips_expired_queue_jobs_without_discarding_the_connection() {
    let daemon = FakeClaustrum::start();
    let transport = transport(&daemon);
    let config = ConnectionConfig {
        connection_file: transport.connection_file,
        identity: transport.identity,
        timeout: transport.timeout,
    };
    let (sender, receiver) = mpsc::channel(QUEUED_WORK_CAPACITY);
    let now = tokio::time::Instant::now();
    let replies: Vec<_> = [now, now + config.timeout, now, now + config.timeout]
        .into_iter()
        .map(|deadline| {
            let (reply, answer) = std::sync::mpsc::channel();
            assert!(sender
                .try_send(Work {
                    method: SECRET_USE,
                    params: golden(0),
                    test_principal: Some(principal("aft")),
                    local_use: None,
                    deadline,
                    reply,
                    failure: Default::default(),
                })
                .is_ok());
            answer
        })
        .collect();
    drop(sender);
    SubcSecretUseTransport::serve(config, receiver).await;
    for (index, answer) in replies.into_iter().enumerate() {
        match (index % 2, answer.try_recv().unwrap()) {
            (0, Err(error)) => assert_eq!(
                error.to_string(),
                "secret.use transport failed stage=deadline"
            ),
            (1, Ok(bytes)) => assert_eq!(
                serde_json::from_slice::<Value>(&bytes).unwrap(),
                json!({"result":golden(5)})
            ),
            _ => panic!("unexpected result for job {index}"),
        }
    }
    let state = daemon.state.lock().unwrap();
    assert_eq!(state.calls, 2);
    assert_eq!(state.connections, 1);
}

#[test]
fn secret_use_logs_missing_attested_identity_without_request_data() {
    let _nonce = aft_base::launch_nonce::install_for_tests(None);
    let daemon = FakeClaustrum::start();
    let transport = transport(&daemon);
    assert_failure_log(
        || transport.secret_use(private_params()),
        "stage=identity_missing",
    );
}

#[test]
fn secret_use_federated_scope_is_labelled_but_never_releases_material() {
    let daemon = FakeClaustrum::start();
    let transport = transport(&daemon);
    let mut params = golden(0);
    params["stamp"]["kind"] = json!("federated");
    let stamp: ScopeStamp = serde_json::from_value(params["stamp"].clone()).unwrap();
    assert_eq!(
        crate::secret::SecretScope::from_stamp(&stamp).kind(),
        "federated"
    );
    assert_eq!(
        call(&transport, params.clone()),
        refusal("not_found", "permanent")
    );
    assert!(daemon.state.lock().unwrap().pending.is_empty());
    daemon.state.lock().unwrap().open_error = Some(peer_error("scope_not_carrier"));
    let diagnostic_transport = SubcSecretUseTransport {
        worker: Arc::default(),
        ..transport.clone()
    };
    let line = assert_failure_log(
        || diagnostic_transport.dispatch(params, principal("aft")),
        "stage=route_open variant=NotSent code=scope_not_carrier",
    );
    assert!(line.contains("scope_kind=federated"));
}

#[test]
fn local_use_lane_preserves_tagged_sudo_bytes_and_refuses_proxy_targets() {
    use crate::local_secret::statement::{Command, Request, SudoDetails, SudoTarget, Undoable};
    use base64::Engine;
    let pack: Value = serde_json::from_str(include_str!(
        "../../../aft/tests/fixtures/secret_local_use_vectors_v1/vectors.json"
    ))
    .unwrap();
    let case = pack["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["case"] == "sudo_password-local")
        .unwrap();
    let params = &case["request"]["json"];
    let stamp: ScopeStamp = serde_json::from_value(params["stamp"].clone()).unwrap();
    let request = Request::sudo_password(
        &stamp,
        Command {
            argv: &["apt".into(), "upgrade".into()],
            workdir: "/home/alice",
        },
        SudoTarget {
            user: "root".into(),
        },
        SudoDetails {
            purpose: "update packages",
            expects: "password prompt",
            undoable: Undoable::No,
        },
    )
    .unwrap();
    let daemon = FakeClaustrum::start();
    let transport = transport(&daemon);
    let _reply = transport
        .dispatch_typed(
            SECRET_USE,
            Value::Null,
            Some(request),
            Some(principal("aft")),
        )
        .unwrap_or_else(|_| panic!("tagged local-use request must reach the transport"));
    let bytes = serde_json::to_vec(&daemon.state.lock().unwrap().params[0]).unwrap();
    assert_eq!(
        bytes,
        base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(case["request"]["b64url"].as_str().unwrap())
            .unwrap()
    );
    assert!(
        transport
            .dispatch(params.clone(), principal("aft"))
            .is_err(),
        "proxy lane must still refuse local program targets"
    );
    let request = Request::proxy(
        &stamp,
        crate::local_secret::statement::ProxyTarget {
            host: "github.com".into(),
            path: "/repos/owner/repo".into(),
        },
    )
    .unwrap();
    assert!(transport
        .dispatch_typed(
            SECRET_USE,
            Value::Null,
            Some(request),
            Some(principal("aft"))
        )
        .is_err());
    assert_eq!(daemon.state.lock().unwrap().calls, 1);
}
