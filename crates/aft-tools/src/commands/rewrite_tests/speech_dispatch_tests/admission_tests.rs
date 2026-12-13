use super::*;
use aft_engine::test_bridge::bash_remote::AuthorityRecordTestExt as _;
use aft_engine::test_bridge::bash_remote::RouteScopesTestExt as _;
use aft_engine::test_bridge::bash_remote::SpeechTicketTestExt as _;

fn subconscious_options(sdk_daemon: bool) -> LaunchOptions {
    LaunchOptions {
        sdk_daemon,
        repository: Some("cortexkit/subconscious".into()),
        agent: Some("agent_2bfd6927602f7977".into()),
        handle: Some("subc-alfonso".into()),
        ..Default::default()
    }
}

#[tokio::test]
async fn agent_selected_bindings_allow_a_subconscious_head_to_post() {
    let _lock = crate::test_env::process_env_lock();
    let fixture = Fixture::new_with_options(false, subconscious_options(true)).await;
    let answer = fixture.post(false, "subconscious-head").await;
    assert!(answer.ok, "{:?}", answer.data);
    let reads: Vec<_> = fixture
        .sdk
        .as_ref()
        .unwrap()
        .requests()
        .into_iter()
        .filter(|request| request["arguments"]["op"] != "bot_request")
        .collect();
    assert_eq!(
        reads.len(),
        2,
        "capture and send-time revalidation both read bindings"
    );
    assert!(reads.iter().all(|request| request["arguments"]
        == json!({"op":"bindings.read_for_agent", "agent_id":"agent_2bfd6927602f7977"})));
    let state = fixture.plex.state.lock().unwrap();
    assert_eq!(state.posts.len(), 1);
    assert_eq!(state.posts[0]["repository"], "cortexkit/subconscious");
    drop(state);
    let ticket = call_ticket(&fixture).await;
    let mut params = fixture.params.clone();
    params["ticket"] = json!(ticket.value().unwrap());
    params["request_nonce"] = json!("subconscious-scoped-issue-write");
    let answer = post_params(&fixture, &params, &fixture.routes(true)).await;
    assert!(answer.ok, "{:?}", answer.data);
    assert_eq!(fixture.plex.state.lock().unwrap().posts.len(), 2);
}

#[tokio::test]
async fn unknown_digest_field_reserves_again_and_rechecks_the_send_gate() {
    use aft_engine::test_bridge::bash_remote::{
        queued_bot_response, reserved_bot_request, QueuedResponseError,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    let _lock = crate::test_env::process_env_lock();
    let fixture = Fixture::new(false).await;
    let reservations = Arc::new(Mutex::new(Vec::new()));
    let attempts = reservations.clone();
    let gates = Arc::new(AtomicUsize::new(0));
    let gate_calls = gates.clone();
    fixture.partners(|partners| {
        let reserve = partners.reserve().clone();
        *partners.reserve_mut() = Arc::new(move |project, session, scope, body| {
            let first = {
                let mut attempts = attempts.lock().unwrap();
                attempts.push(body.clone());
                attempts.len() == 1
            };
            if first {
                Ok(reserved_bot_request(|| {
                    Ok(queued_bot_response(async {
                        // Inject the validated refusal to exercise a second send gate.
                        // The value is not a sample of the provider's wire refusal.
                        Err(QueuedResponseError::DigestFieldUnknown(
                            json!({"error":{"code":"invalid_params"}}),
                        ))
                    }))
                }))
            } else {
                reserve(project, session, scope, body)
            }
        });
        *partners.before_final_gate_mut() = Some(Arc::new(move || {
            gate_calls.fetch_add(1, Ordering::SeqCst);
        }));
    });

    let answer = fixture.post(true, "digest-downgrade").await;
    assert_eq!(
        answer.data["result"]["status"], "completed",
        "{:?}",
        answer.data
    );
    let reservations = reservations.lock().unwrap();
    assert_eq!(reservations.len(), 2);
    assert_eq!(
        reservations[0], reservations[1],
        "same nonce, request and binding expectation"
    );
    assert_eq!(gates.load(Ordering::SeqCst), 2);
    let dispatched = fixture.plex.state.lock().unwrap();
    assert_eq!(dispatched.sends, 1);
    assert_eq!(dispatched.posts, vec![fixture.params["request"].clone()]);
}

#[tokio::test]
async fn agent_selected_bindings_without_a_row_refuse_with_a_specific_detail() {
    let _lock = crate::test_env::process_env_lock();
    let fixture = Fixture::new_with_options(
        false,
        LaunchOptions {
            sdk_daemon: true,
            handle: Some("aft-alfonso".into()),
            ..Default::default()
        },
    )
    .await;
    fixture.plex.state.lock().unwrap().agent = "agent-not-bound-to-the-head".into();
    let ticket = call_ticket(&fixture).await;
    let speech =
        aft_engine::test_bridge::bash_remote::speech_for_ticket(ticket.value().unwrap()).unwrap();
    let denial = speech.prepared().denial().unwrap();
    assert_eq!(denial.code, Code::AuthorityUnavailable);
    assert_eq!(denial.reason, "binding_unverifiable");
    assert!(denial
        .detail()
        .as_deref()
        .unwrap()
        .starts_with("no_binding_row:"));
    let mut params = fixture.params.clone();
    params["ticket"] = json!(ticket.value().unwrap());
    let answer = post_params(&fixture, &params, &fixture.routes(true)).await;
    assert_eq!(answer.data["refusal_code"], "task_gh_authority_unavailable");
    assert_eq!(answer.data["detail"], denial.detail().as_deref().unwrap());
    assert_eq!(fixture.plex.state.lock().unwrap().sends, 0);
}

#[tokio::test]
async fn agent_selected_bindings_reject_even_a_signed_row_for_another_agent() {
    let _lock = crate::test_env::process_env_lock();
    let fixture = Fixture::new_with_options(false, subconscious_options(false)).await;
    let mut reply = fixture.plex.bindings();
    let manifest = SpeechManifest::new();
    let (other_repo, other_agent) = manifest.bindings().iter().next().unwrap();
    reply["bindings"].as_array_mut().unwrap().push(json!({
        "repository":other_repo, "agent_id":other_agent, "app_handle_id":"another-handle"
    }));
    fixture.partners(|partners| *partners.bindings_mut() = Arc::new(move |_, _| Ok(reply.clone())));
    let ticket = call_ticket(&fixture).await;
    let speech =
        aft_engine::test_bridge::bash_remote::speech_for_ticket(ticket.value().unwrap()).unwrap();
    let denial = speech.prepared().denial().unwrap();
    assert_eq!(denial.code, Code::IdentityConflict);
    assert_eq!(denial.reason, "binding_changed");
    let detail = denial.detail().as_deref().unwrap();
    assert!(
        detail.contains(other_agent) && detail.contains("agent_2bfd6927602f7977"),
        "{detail}"
    );
    let mut params = fixture.params.clone();
    params["ticket"] = json!(ticket.value().unwrap());
    let answer = post_params(&fixture, &params, &fixture.routes(true)).await;
    assert!(!answer.ok, "{:?}", answer.data);
    assert_eq!(fixture.plex.state.lock().unwrap().sends, 0);
}

#[tokio::test]
async fn preparation_distinguishes_absent_runtime_from_entered_tokio_runtime() {
    let _lock = crate::test_env::process_env_lock();
    let fixture = Fixture::new(false).await;
    let warm = aft_engine::test_bridge::bash_remote::speech_for_ticket(
        fixture.params["ticket"].as_str().unwrap(),
    )
    .unwrap();
    let context = warm.prepared().context().clone();
    assert_eq!(
        context.test_prepare().denial().unwrap().detail().as_deref(),
        Some("inside_tokio_runtime")
    );
    let dir = tempfile::tempdir().unwrap();
    crate::db::open(&dir.path().join("aft.db")).unwrap();
    let context = aft_engine::test_bridge::bash_remote::LaunchContext::for_test(
        context.seed().clone(),
        aft_engine::test_bridge::bash_remote::record_service(dir.path()),
    );
    assert_eq!(
        context.test_prepare().denial().unwrap().detail().as_deref(),
        Some("no_runtime")
    );
}

async fn call_ticket(fixture: &Fixture) -> crate::gh_shim_ticket::ScopedTicket {
    call_ticket_after(fixture, || ()).await.0
}

async fn call_ticket_after<T: Send + 'static>(
    fixture: &Fixture,
    before_mint: impl FnOnce() -> T + Send + 'static,
) -> (crate::gh_shim_ticket::ScopedTicket, T) {
    let speech = aft_engine::test_bridge::bash_remote::speech_for_ticket(
        fixture.params["ticket"].as_str().unwrap(),
    )
    .unwrap();
    let seed = speech.prepared().context().seed().clone();
    let root = fixture
        .service
        .store
        .test_path()
        .parent()
        .unwrap()
        .to_path_buf();
    let session = fixture.session.clone();
    let project = seed.project_root.clone();
    // Ticket capture obtains authenticated bindings on a plain executor thread,
    // not while a Tokio runtime is entered on the calling thread.
    tokio::task::spawn_blocking(move || {
        std::thread::spawn(move || {
            crate::gh_shim_speech::service::with_launch(Some(seed), &root, || {
                let ready = before_mint();
                let ticket =
                    crate::gh_shim_ticket::ScopedTicket::issue(&session, "foreground", &project);
                (ticket, ready)
            })
        })
        .join()
        .unwrap()
    })
    .await
    .unwrap()
}

async fn post_params(fixture: &Fixture, params: &Value, routes: &RouteScopes) -> RelayReply {
    crate::gh_shim_relay::relay(
        &fixture.plex,
        RelayCall {
            operation: BOT_REQUEST_OPERATION,
            params,
            first_party: true,
            route_scopes: routes,
        },
        &|_| {},
    )
    .await
}

fn hold_mint_writer(writer: crate::db::TrackedConnection) -> std::thread::JoinHandle<()> {
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    std::thread::spawn(move || {
        // Exceed the ordinary 50 ms busy wait, but release well within the
        // 250 ms budget given to mint-time transactions.
        std::thread::sleep(Duration::from_millis(125));
        writer.execute_batch("ROLLBACK").unwrap();
    })
}

#[tokio::test]
async fn scoped_mint_posts_after_transient_storage_busy() {
    let _lock = crate::test_env::process_env_lock();
    let fixture = Fixture::new(false).await;
    let capture_writer = Arc::new(Mutex::new(None));
    fixture.partners(|partners| {
        let binding_read = partners.bindings().clone();
        let capture_writer = capture_writer.clone();
        let writer = fixture.service.store.test_connect().unwrap();
        let writer = Mutex::new(Some(writer));
        *partners.bindings_mut() = Arc::new(move |project, session| {
            let reply = binding_read(project, session)?;
            // Policy registration has finished. Hold a second writer lock so
            // inserting the captured authority also has to wait.
            if let Some(writer) = writer.lock().unwrap().take() {
                *capture_writer.lock().unwrap() = Some(hold_mint_writer(writer));
            }
            Ok(reply)
        });
    });
    let writer = fixture.service.store.test_connect().unwrap();
    let (ticket, policy_writer) =
        call_ticket_after(&fixture, move || hold_mint_writer(writer)).await;
    policy_writer.join().unwrap();
    let capture_writer = capture_writer.lock().unwrap().take();
    let held_during_capture = capture_writer.is_some();
    if let Some(writer) = capture_writer {
        writer.join().unwrap();
    }
    let mut params = fixture.params.clone();
    params["ticket"] = json!(ticket.value().unwrap());
    params["request_nonce"] = json!("transient-busy-at-scoped-mint");
    let reply = post_params(&fixture, &params, &fixture.routes(true)).await;
    assert!(reply.ok, "{:?}", reply.data);
    assert!(held_during_capture, "capture contention was not exercised");
    assert_eq!(fixture.plex.state.lock().unwrap().sends, 1);
}

#[tokio::test]
async fn scoped_mint_refuses_when_storage_stays_busy() {
    let _lock = crate::test_env::process_env_lock();
    let fixture = Fixture::new(false).await;
    let writer = fixture.service.store.test_connect().unwrap();
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    let ticket = tokio::time::timeout(Duration::from_secs(3), call_ticket(&fixture)).await;
    writer.execute_batch("ROLLBACK").unwrap();
    let ticket = ticket.expect("scoped mint must not wait indefinitely for a database writer");
    let mut params = fixture.params.clone();
    params["ticket"] = json!(ticket.value().unwrap());
    params["request_nonce"] = json!("persistent-busy-at-scoped-mint");
    let reply = post_params(&fixture, &params, &fixture.routes(true)).await;
    assert!(!reply.ok, "{:?}", reply.data);
    assert_eq!(reply.data["refusal_code"], "task_gh_authority_unavailable");
    assert_eq!(reply.data["reason"], "storage_busy");
    assert_eq!(
        reply.data["message"],
        "bot writes from background commands are briefly unavailable (storage_busy); retry in a few seconds."
    );
    assert_eq!(fixture.plex.state.lock().unwrap().sends, 0);
}

#[tokio::test]
async fn foreground_calls_and_unpromoted_tasks_use_captured_guards() {
    let _lock = crate::test_env::process_env_lock();
    for codemode in [false, true] {
        let fixture = Fixture::new_with_options(
            codemode,
            LaunchOptions {
                foreground: true,
                ..Default::default()
            },
        )
        .await;
        assert!(
            fixture.startup_error.is_none(),
            "{:?}",
            fixture.startup_error
        );
        let guarded = Arc::new(Mutex::new(Vec::new()));
        let seen = guarded.clone();
        fixture.partners(|partners| {
            let reserve = partners.reserve().clone();
            *partners.reserve_mut() = Arc::new(move |project, session, scope, body| {
                seen.lock().unwrap().push(body["arguments"].clone());
                reserve(project, session, scope, body)
            });
        });
        let warm = aft_engine::test_bridge::bash_remote::speech_for_ticket(
            fixture.params["ticket"].as_str().unwrap(),
        )
        .unwrap();
        assert!(!warm.background().load(std::sync::atomic::Ordering::SeqCst));
        assert!(fixture
            .service
            .store
            .get(&fixture.incarnation)
            .unwrap()
            .ticket_digest()
            .is_none());
        let answer = fixture.post(true, "unpromoted-guarded").await;
        assert!(answer.ok, "{:?}", answer.data);
        let ticket = call_ticket(&fixture).await;
        let mut params = fixture.params.clone();
        params["ticket"] = json!(ticket.value().unwrap());
        params["request_nonce"] = json!("call-guarded");
        let answer = post_params(&fixture, &params, &fixture.routes(true)).await;
        assert!(answer.ok, "{:?}", answer.data);
        let state = fixture.plex.state.lock().unwrap();
        assert_eq!(state.posts.len(), 2);
        let guarded = guarded.lock().unwrap();
        assert_eq!(guarded.len(), 2);
        assert!(guarded
            .iter()
            .all(|body| body["expect"]["app_handle_id"] == "app-original"));
        if codemode {
            assert!(guarded.iter().all(|body| !body["run_scope"].is_null()));
        }
    }
}

#[tokio::test]
async fn foreground_launch_uses_its_live_origin_despite_other_session_routes() {
    let _lock = crate::test_env::process_env_lock();
    for codemode in [false, true] {
        let fixture = Fixture::new(codemode).await;
        let ticket = call_ticket(&fixture).await;
        let mut params = fixture.params.clone();
        params["ticket"] = json!(ticket.value().unwrap());
        let captured = fixture.launch.authority().clone();
        fixture.partners(|partners| {
            let reserve = partners.reserve().clone();
            *partners.reserve_mut() = Arc::new(move |project, session, scope, body| {
                assert_eq!(scope, &captured, "dispatch must use the captured authority");
                reserve(project, session, scope, body)
            });
        });
        let mut routes = fixture.routes(true);
        routes.push(&fixture.session, None);
        let mut other = fixture.head.clone();
        other.scope_epoch += 1;
        routes.push(&fixture.session, Some(other));
        assert_eq!(routes.for_session(&fixture.session), None);
        let answer = post_params(&fixture, &params, &routes).await;
        assert!(answer.ok, "codemode={codemode}: {:?}", answer.data);
        assert_eq!(fixture.plex.state.lock().unwrap().sends, 1);
    }
}

#[tokio::test]
async fn foreground_classic_with_closed_origin_still_requires_a_live_launch_route() {
    let _lock = crate::test_env::process_env_lock();
    let fixture = Fixture::new(false).await;
    let ticket = call_ticket(&fixture).await;
    let mut params = fixture.params.clone();
    params["ticket"] = json!(ticket.value().unwrap());
    let routes = fixture.routes(false);
    assert_eq!(routes.for_session(&fixture.session), Some(&fixture.head));
    let answer = post_params(&fixture, &params, &routes).await;
    assert_eq!(answer.data["refusal_code"], "task_gh_authority_unavailable");
    assert_eq!(answer.data["reason"], "owner_unresolved");
    assert_eq!(fixture.plex.state.lock().unwrap().sends, 0);
}

#[tokio::test]
async fn background_classic_with_closed_origin_and_agreeing_routes_still_posts() {
    let _lock = crate::test_env::process_env_lock();
    let fixture = Fixture::new(false).await;
    let routes = fixture.routes(false);
    assert_eq!(routes.for_session(&fixture.session), Some(&fixture.head));
    assert!(!routes.origin_live(fixture.launch.origin().as_ref(), &fixture.head));
    let answer = post_params(&fixture, &fixture.params, &routes).await;
    assert!(answer.ok, "{:?}", answer.data);
    assert_eq!(fixture.plex.state.lock().unwrap().sends, 1);
}

#[tokio::test]
async fn foreground_run_keeps_session_fallback_when_head_origin_closes() {
    let _lock = crate::test_env::process_env_lock();
    let fixture = Fixture::new(true).await;
    let ticket = call_ticket(&fixture).await;
    let mut params = fixture.params.clone();
    params["ticket"] = json!(ticket.value().unwrap());
    let mut routes = fixture.routes(false);
    routes.push_origin(
        fixture.launch.origin().clone().unwrap(),
        fixture.run.clone(),
    );
    let answer = post_params(&fixture, &params, &routes).await;
    assert!(answer.ok, "{:?}", answer.data);
    assert_eq!(fixture.plex.state.lock().unwrap().sends, 1);
}

#[tokio::test]
async fn foreground_live_origin_rejects_request_for_another_agent() {
    let _lock = crate::test_env::process_env_lock();
    let fixture = Fixture::new(false).await;
    let ticket = call_ticket(&fixture).await;
    let mut params = fixture.params.clone();
    params["ticket"] = json!(ticket.value().unwrap());
    params["request"]["metadata"]["agent_id"] = json!("replacement-agent");
    let mut replacement = fixture.head.clone();
    replacement.attributes.agent_id = Some("replacement-agent".into());
    let mut routes = fixture.routes(true);
    routes.push(&fixture.session, Some(replacement));
    assert!(routes.origin_live(fixture.launch.origin().as_ref(), &fixture.head));
    assert_eq!(routes.for_session(&fixture.session), None);
    let answer = post_params(&fixture, &params, &routes).await;
    assert!(!answer.ok, "{:?}", answer.data);
    assert_eq!(answer.data["refusal_code"], "agent_identity_conflict");
    assert_eq!(answer.data["stage"], "scope");
    assert_eq!(fixture.plex.state.lock().unwrap().sends, 0);
}

#[tokio::test]
async fn foreground_call_rejects_each_rebound_launch_identity_field() {
    let _lock = crate::test_env::process_env_lock();
    let fixture = Fixture::new(false).await;
    let ticket = call_ticket(&fixture).await;
    let mut params = fixture.params.clone();
    params["ticket"] = json!(ticket.value().unwrap());
    for field in ["owner", "ref", "epoch", "agent"] {
        let mut stamp = fixture.head.clone();
        match field {
            "owner" => {
                stamp.owner = subc_protocol::Principal::Reserved {
                    module_id: "other-owner".into(),
                }
            }
            "ref" => stamp.scope_ref.push_str("-replacement"),
            "epoch" => stamp.scope_epoch += 1,
            "agent" => stamp.attributes.agent_id = Some("replacement-agent".into()),
            _ => unreachable!(),
        }
        params["request"]["metadata"]["agent_id"] = json!(stamp.attributes.agent_id);
        let mut routes = RouteScopes::default();
        routes.speech = Some(fixture.service.clone());
        routes.push_origin(
            fixture.launch.origin().clone().unwrap(),
            Some(stamp.clone()),
        );
        routes.push(&fixture.session, Some(stamp));
        let answer = post_params(&fixture, &params, &routes).await;
        assert_eq!(
            answer.data["refusal_code"], "task_gh_identity_conflict",
            "{field}: {:?}",
            answer.data
        );
        assert_eq!(answer.data["reason"], "request_mismatch");
    }
    assert_eq!(fixture.plex.state.lock().unwrap().sends, 0);
}

#[tokio::test]
async fn current_policy_withdrawal_is_enforced_by_the_production_relay() {
    let _lock = crate::test_env::process_env_lock();
    let fixture = Fixture::new(false).await;
    let mut current = SpeechManifest::new();
    current.bump_version();
    current.remove_issue_comment();
    current.sign_and_load(fixture._dir.path().join("shim"));
    for bound in [false, true] {
        let answer = fixture.post(bound, "current-withdrawn").await;
        assert_eq!(
            answer.data["refusal_code"], "task_gh_policy_denied",
            "{:?}",
            answer.data
        );
        assert_eq!(answer.data["reason"], "classification_changed");
    }
    assert_eq!(fixture.plex.state.lock().unwrap().sends, 0);
}

#[tokio::test]
async fn production_relay_rejects_well_formed_frozen_mutation_mismatches() {
    let _lock = crate::test_env::process_env_lock();
    let fixture = Fixture::new(false).await;
    for (field, replacement) in [
        ("body", "different body"),
        ("action", "issue edit"),
        ("target", "99"),
    ] {
        let mut params = fixture.params.clone();
        params["request"][field] = json!(replacement);
        params["request_nonce"] = json!(format!("frozen-{field}"));
        let answer = post_params(&fixture, &params, &fixture.routes(true)).await;
        assert_eq!(
            answer.data["refusal_code"], "task_gh_policy_denied",
            "{field}: {:?}",
            answer.data
        );
        assert_eq!(answer.data["reason"], "canonicalization_changed");
    }
    assert_eq!(fixture.plex.state.lock().unwrap().sends, 0);
}

#[tokio::test]
async fn production_relay_rejects_malformed_and_oversized_invocations_before_send() {
    let _lock = crate::test_env::process_env_lock();
    let fixture = Fixture::new(false).await;
    for (invocation, reason) in [
        (
            json!({"args":[],"body_inputs":{},"unexpected":true}),
            "snapshot_invalid",
        ),
        (json!({"args":7,"body_inputs":{}}), "snapshot_invalid"),
        (
            json!({"args":["x".repeat(4 * 1024 * 1024 + 1)],"body_inputs":{}}),
            "payload_denied",
        ),
    ] {
        let mut params = fixture.params.clone();
        params["invocation"] = invocation;
        let answer = post_params(&fixture, &params, &fixture.routes(true)).await;
        assert_eq!(answer.data["reason"], reason, "{:?}", answer.data);
        assert!(!answer.ok);
    }
    assert_eq!(fixture.plex.state.lock().unwrap().sends, 0);
}

#[tokio::test]
async fn foreground_call_cannot_acquire_a_current_only_repository() {
    let _lock = crate::test_env::process_env_lock();
    let fixture = Fixture::new(false).await;
    let ticket = call_ticket(&fixture).await;
    let mut current = SpeechManifest::new();
    let agent = current.bindings().values().next().unwrap().clone();
    current.insert_binding("new-owner/new-repo".into(), agent);
    current.bump_version();
    current.sign_and_load(fixture._dir.path().join("shim"));
    let mut params = fixture.params.clone();
    params["ticket"] = json!(ticket.value().unwrap());
    params["request"]["repository"] = json!("new-owner/new-repo");
    let args = params["invocation"]["args"].as_array_mut().unwrap();
    let repo = args.iter().position(|arg| arg == "--repo").unwrap() + 1;
    args[repo] = json!("new-owner/new-repo");
    let answer = post_params(&fixture, &params, &fixture.routes(true)).await;
    assert_eq!(
        answer.data["refusal_code"], "task_gh_identity_conflict",
        "{:?}",
        answer.data
    );
    assert_eq!(answer.data["reason"], "binding_changed");
    assert_eq!(fixture.plex.state.lock().unwrap().sends, 0);
}

#[tokio::test]
async fn production_relay_refuses_different_argv_that_becomes_mechanical() {
    let _lock = crate::test_env::process_env_lock();
    let fixture = Fixture::new(false).await;
    let mut params = fixture.params.clone();
    params["invocation"]["args"] = json!(["issue", "list"]);
    let answer = post_params(&fixture, &params, &fixture.routes(true)).await;
    assert_eq!(answer.data["refusal_code"], "task_gh_policy_denied");
    assert_eq!(answer.data["reason"], "classification_changed");
    assert_eq!(fixture.plex.state.lock().unwrap().sends, 0);
}

#[tokio::test]
async fn production_relay_requires_the_captured_binding_after_policy_mapping() {
    let _lock = crate::test_env::process_env_lock();
    let fixture = Fixture::new(false).await;
    let mut record = fixture
        .service
        .store
        .get(&fixture.incarnation)
        .unwrap()
        .record()
        .clone();
    let repo = fixture.params["request"]["repository"].as_str().unwrap();
    assert!(record.bindings_mut().remove(repo).is_some());
    let encoded = serde_json::to_string(&record).unwrap();
    fixture
        .service
        .store
        .connect()
        .unwrap()
        .execute(
            "UPDATE gh_speech_authorities SET record_json=?1,record_digest=?2 WHERE incarnation=?3",
            rusqlite::params![
                encoded,
                blake3::hash(encoded.as_bytes()).as_bytes(),
                fixture.incarnation
            ],
        )
        .unwrap();
    let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = reads.clone();
    fixture.partners(|partners| {
        let binding_read = partners.bindings().clone();
        *partners.bindings_mut() = Arc::new(move |project, session| {
            seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            binding_read(project, session)
        });
    });
    let answer = fixture.post(true, "missing-captured-binding").await;
    assert_eq!(
        answer.data["refusal_code"], "task_gh_policy_denied",
        "{:?}",
        answer.data
    );
    assert_eq!(answer.data["reason"], "repository_denied");
    assert_eq!(reads.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert_eq!(fixture.plex.state.lock().unwrap().sends, 0);
}

#[tokio::test]
async fn existing_storage_and_project_aliases_keep_capture_and_path_spellings() {
    let _lock = crate::test_env::process_env_lock();
    let fixture = Fixture::new(false).await;
    let supplied_project = fixture._dir.path().join("project");
    let original =
        crate::gh_shim_ticket::redeem(fixture.params["ticket"].as_str().unwrap()).unwrap();
    assert_eq!(
        original.project_root,
        supplied_project.display().to_string()
    );
    assert_eq!(
        fixture
            .service
            .store
            .get(&fixture.incarnation)
            .unwrap()
            .record()
            .project_root()
            .as_str(),
        supplied_project.display().to_string()
    );
    let canonical_project = fs::canonicalize(&supplied_project).unwrap();
    let project_alias = fixture._dir.path().join("project-alias");
    let storage_alias = fixture._dir.path().join("storage-alias");
    std::os::unix::fs::symlink(&canonical_project, &project_alias).unwrap();
    std::os::unix::fs::symlink(
        fixture.service.store.test_path().parent().unwrap(),
        &storage_alias,
    )
    .unwrap();
    assert_ne!(project_alias, canonical_project);
    assert_eq!(fs::canonicalize(&project_alias).unwrap(), canonical_project);
    let speech = aft_engine::test_bridge::bash_remote::speech_for_ticket(
        fixture.params["ticket"].as_str().unwrap(),
    )
    .unwrap();
    let template = speech.prepared().context().seed().clone();
    // Keep each scoped ticket alive until both alias pairs are checked. Dropping
    // a ticket queues a revocation that could race the next mint's database writes.
    let mut scoped_tickets = Vec::new();
    for (seed_project, ticket_project) in [
        (
            canonical_project.display().to_string(),
            project_alias.display().to_string(),
        ),
        (
            project_alias.display().to_string(),
            canonical_project.display().to_string(),
        ),
    ] {
        let mut seed = template.clone();
        seed.project_root = seed_project.clone();
        let root = storage_alias.clone();
        let session = fixture.session.clone();
        let supplied = ticket_project.clone();
        let (pending, call) = tokio::task::spawn_blocking(move || {
            std::thread::spawn(move || {
                let lifecycle = seed.lifecycle.clone();
                crate::gh_shim_speech::service::with_launch(Some(seed), &root, || {
                    crate::bash_background::registry::with_scope_spawn(lifecycle, || {
                        (
                            crate::gh_shim_ticket::PendingTicket::issue(&session, &supplied),
                            crate::gh_shim_ticket::ScopedTicket::issue(
                                &session,
                                "alias-call",
                                &supplied,
                            ),
                        )
                    })
                })
            })
            .join()
            .unwrap()
        })
        .await
        .unwrap();
        for (kind, raw) in [
            ("pending", pending.value().unwrap()),
            ("scoped", call.value().unwrap()),
        ] {
            let attached = aft_engine::test_bridge::bash_remote::speech_for_ticket(raw)
                .expect("equivalent existing path aliases must retain launch context");
            let failure = attached.failure().unwrap();
            assert!(
                failure.is_none(),
                "{kind} ticket recorded a launch failure (seed {seed_project}, ticket {ticket_project}): {failure:?}"
            );
            assert!(attached.prepared().policy().is_some());
            assert_eq!(
                attached.prepared().context().seed().project_root,
                seed_project
            );
            assert_eq!(
                crate::gh_shim_ticket::redeem(raw).unwrap().project_root,
                ticket_project
            );
        }
        let attached =
            aft_engine::test_bridge::bash_remote::speech_for_ticket(call.value().unwrap()).unwrap();
        assert_eq!(
            fixture
                .service
                .store
                .get(&attached.incarnation())
                .unwrap()
                .record()
                .project_root()
                .as_str(),
            seed_project
        );
        scoped_tickets.push(call);
    }
}
