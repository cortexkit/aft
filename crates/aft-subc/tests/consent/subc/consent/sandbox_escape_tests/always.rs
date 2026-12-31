use super::*;
use aft_subc::testing::consent::presence;
use std::pin::Pin;

fn samples() -> Value {
    // Cingulate's requester vectors pin the saved-program wire format at 0c899ef.
    serde_json::from_str(include_str!(
        "../../../../../src/subc/fixtures/sandbox-escape-v1/always-requester.json"
    ))
    .unwrap()
}

#[test]
fn sandbox_escape_always_wire_matches_cingulate_requests() {
    for (name, sample) in samples().as_object().unwrap() {
        if sample["method"] != "consent.request" {
            continue;
        }
        let params = &sample["params"];
        let decoded = serde_json::from_value::<escape::CardRequest>(params.clone())
            .ok()
            .filter(|card| card.sandbox_escape.validate().is_ok());
        if sample["reply"].get("error").is_some() {
            assert!(decoded.is_none(), "{name}");
        } else {
            assert_eq!(
                serde_json::to_value(decoded.unwrap()).unwrap(),
                *params,
                "{name}"
            );
        }
    }
}

#[test]
fn sandbox_escape_always_choice_and_checkbox_are_validated_against_the_local_offer() {
    let vectors = samples();
    let answered = &vectors["requester-get"]["reply"]["result"];
    let feed = &vectors["requester-answers"]["reply"]["result"]["records"][0];
    let allowed = Settlement::Allow {
        scope: false,
        by_user: true,
    };
    let declined = Settlement::Refused("sandbox_escape_declined".into());
    for record in [answered, feed] {
        assert_eq!(
            escape::decode_answer(record, Some(true)).unwrap(),
            (allowed.clone(), Some(true))
        );
        assert_eq!(
            escape::decode_answer(record, None).unwrap(),
            (declined.clone(), None)
        );
    }
    for offered in [None, Some(false), Some(true)] {
        for choice in ["run_once", "decline", "always_programs"] {
            for flag in [
                None,
                Some(json!(false)),
                Some(json!(true)),
                Some(json!("true")),
                Some(Value::Null),
            ] {
                let mut record = answered.clone();
                record["answered_choice_id"] = json!(choice);
                let object = record.as_object_mut().unwrap();
                object.remove("include_worktrees");
                if let Some(flag) = &flag {
                    object.insert("include_worktrees".into(), flag.clone());
                }
                let saved = match (choice, offered, &flag) {
                    ("always_programs", Some(false), None) => Some(false),
                    ("always_programs", Some(true), Some(Value::Bool(include))) => Some(*include),
                    _ => None,
                };
                let expected = if saved.is_some() || (choice == "run_once" && flag.is_none()) {
                    &allowed
                } else {
                    &declined
                };
                assert_eq!(
                    escape::decode_answer(&record, offered).unwrap(),
                    (expected.clone(), saved),
                    "{choice} {offered:?} {flag:?}"
                );
            }
        }
    }
    let mut impersonated = answered.clone();
    impersonated["answered_by"] = json!("head");
    assert_eq!(
        escape::decode_answer(&impersonated, Some(true)).unwrap(),
        (declined, None)
    );
}

#[test]
fn sandbox_escape_always_accepts_local_desktop_provenance() {
    let vectors = samples();
    let mut record = vectors["requester-get"]["reply"]["result"].clone();
    // The test vectors use a paired device. A confirmed local Desktop
    // answer instead records its surface without a device ID.
    record.as_object_mut().unwrap().remove("answered_device");
    record["answered_surface"] = json!("operator_app");
    assert_eq!(
        escape::decode_answer(&record, Some(true)).unwrap(),
        (
            Settlement::Allow {
                scope: false,
                by_user: true,
            },
            Some(true),
        )
    );
}

#[cfg(unix)]
pub(super) fn analyzed_plan(f: &Fixture, identity: &RouteIdentity) -> (Response, Value, String) {
    analyzed_plan_with(f, identity, None)
}

#[cfg(unix)]
pub(super) fn analyzed_plan_with(
    f: &Fixture,
    identity: &RouteIdentity,
    refusal: Option<aft_engine::sandbox_spawn::sandbox_escape::ProgramOfferRefusal>,
) -> (Response, Value, String) {
    use aft_engine::bash_background::BashShell;
    use aft_engine::bash_permissions::host_lane_analyzer::analyze;
    use aft_engine::sandbox_spawn::{self, sandbox_escape as host};
    let root = identity.project_root.canonicalize().unwrap();
    let shell = Path::new("/bin/bash").canonicalize().unwrap();
    let command = "/bin/pwd";
    let (mut plan, args) = request_plan("always-test", command, &root);
    let env =
        sandbox_spawn::approved_payload_environment(&Default::default(), &std::env::temp_dir());
    let grant = host::mint_host_escape_card(
        f.ctx.as_ref(),
        &sandbox_spawn::AuthenticatedPrincipal::FirstParty,
        command.as_bytes(),
        &root,
        &root,
        &shell,
        &env,
        &root.join("store"),
        "always-test",
        |env| {
            let analysis = match refusal {
                Some(reason) => Err(reason),
                None => Ok(
                    analyze(command, BashShell::Bash, &shell, &root, env, |_, _| Ok(())).ok()?,
                ),
            };
            let db = f.ctx.db().unwrap();
            let saved = crate::db::saved_authority::SavedAuthority::read(&db.lock().unwrap());
            Some((analysis, Arc::new(saved.unwrap())))
        },
    )
    .unwrap();
    host::retain_host_escalation_for_escape(f.ctx.as_ref(), &grant).unwrap();
    plan.data["sandbox_escape"]["grant_id"] = json!(grant);
    plan.data["sandbox_escape"]["shell"] = json!(shell);
    (plan, args, grant)
}

#[cfg(unix)]
fn add_worktree(root: &Path) -> PathBuf {
    // A linked worktree must have both Git pointers. No Git process needs to run.
    let git = root.join(".git");
    let registration = git.join("worktrees/other");
    std::fs::create_dir_all(&registration).unwrap();
    let worktree = root.with_file_name("other");
    std::fs::create_dir_all(&worktree).unwrap();
    std::fs::write(registration.join("commondir"), "../..\n").unwrap();
    std::fs::write(
        registration.join("gitdir"),
        worktree.join(".git").as_os_str().as_encoded_bytes(),
    )
    .unwrap();
    std::fs::write(
        worktree.join(".git"),
        format!("gitdir: {}\n", registration.display()),
    )
    .unwrap();
    worktree
}

#[cfg(unix)]
#[tokio::test]
async fn sandbox_escape_always_requires_advertisement_analysis_and_a_usable_store() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    let identity = head(&f);
    let gate = f.ctx.app().grant_revoke_gate().clone();
    let db = f.ctx.db().unwrap();
    let make_card = |advertised| {
        let (first, args, _) = analyzed_plan(&f, &identity);
        let permission = escape::requested_permission(&first).unwrap();
        let Prep::Ask(prep) = escape::prepare(
            &db,
            &identity,
            "bash",
            &args,
            &permission,
            None,
            false,
            Some((&f.ctx, advertised)),
            false,
            false,
        )
        .unwrap() else {
            panic!("the two-choice card must still file")
        };
        crate::db::access_asks::discard(&db.lock().unwrap(), &prep.key).unwrap();
        prep.request["sandbox_escape"]
            .get("always_programs")
            .is_some()
    };
    assert!(!make_card(true), "the revoke reader is absent");
    let _running = gate.start_for_test();
    assert!(!make_card(true), "the reader has not drained yet");
    gate.drain_for_test();
    assert!(
        !make_card(false),
        "Cingulate did not advertise the capability"
    );
    {
        let (first, args) = request_plan("unanalysed", "echo harmless", &identity.project_root);
        let grant = escape::requested_permission(&first).unwrap();
        let Prep::Ask(prep) = escape::prepare(
            &db,
            &identity,
            "bash",
            &args,
            &grant,
            None,
            false,
            Some((&f.ctx, true)),
            false,
            false,
        )
        .unwrap() else {
            panic!("the two-choice card must still file")
        };
        assert!(prep.request["sandbox_escape"]
            .get("always_programs")
            .is_none());
    }
    assert!(make_card(true), "a provable command can be offered now");
    db.lock()
        .unwrap()
        .execute_batch("DROP TABLE program_grants")
        .unwrap();
    assert!(!make_card(true), "the store cannot save program rows");
}

#[cfg(unix)]
#[tokio::test]
async fn sandbox_escape_always_resend_uses_live_member_and_never_rebuilds_after_loss() {
    use aft_engine::sandbox_spawn::sandbox_escape as host;
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    let identity = head(&f);
    let gate = f.ctx.app().grant_revoke_gate().clone();
    let _running = gate.start_for_test();
    gate.drain_for_test();
    let root = identity.project_root.canonicalize().unwrap();
    let worktree = add_worktree(&root);
    let (first, args, token) = analyzed_plan(&f, &identity);
    let permission = escape::requested_permission(&first).unwrap();
    let db = f.ctx.db().unwrap();
    let prepare = |permission, advertised| {
        escape::prepare(
            &db,
            &identity,
            "bash",
            &args,
            permission,
            None,
            false,
            Some((&f.ctx, advertised)),
            false,
            false,
        )
        .unwrap()
    };
    let Prep::Ask(filed) = prepare(&permission, true) else {
        panic!("card should file")
    };
    assert_eq!(
        filed.request["sandbox_escape"]["always_programs"]["worktrees"],
        json!([worktree])
    );
    let row = crate::db::access_asks::get(&db.lock().unwrap(), &filed.key)
        .unwrap()
        .unwrap();
    let stored = row.request.unwrap();
    assert!(stored["sandbox_escape"].get("always_programs").is_none());
    assert_eq!(
        stored["_live_escape_only"]["member"],
        filed.request["sandbox_escape"]["always_programs"]
    );
    std::fs::remove_file(worktree.join(".git")).unwrap();
    let (second, _, _) = analyzed_plan(&f, &identity);
    let fresh = escape::requested_permission(&second).unwrap();
    let Prep::Ask(resent) = prepare(&fresh, false) else {
        panic!("live card should resend")
    };
    assert_eq!(resent.call_key, filed.call_key);
    assert_eq!(resent.request, filed.request);
    assert_eq!(resent.grant, permission);

    host::refuse_host_escape(f.ctx.as_ref(), &token);
    let (third, _, _) = analyzed_plan(&f, &identity);
    let third = escape::requested_permission(&third).unwrap();
    assert!(matches!(prepare(&third, true), Prep::LostEscape));
    assert!(crate::db::program_grants::list(&db.lock().unwrap(), None)
        .unwrap()
        .is_empty());
}

/// The project's registrations are read once while the card is prepared. Run
/// `change` at that point and return the card's save offer.
#[cfg(unix)]
fn offer_with_change(
    f: &Fixture,
    identity: &RouteIdentity,
    change: impl Fn() + 'static,
) -> Option<Value> {
    use aft_engine::sandbox_spawn::sandbox_escape::registration_reads;
    let (first, args, _) = analyzed_plan(f, identity);
    let permission = escape::requested_permission(&first).unwrap();
    let db = f.ctx.db().unwrap();
    let reads = std::rc::Rc::new(std::cell::Cell::new(0));
    let prep = registration_reads::with_observer(
        {
            let reads = reads.clone();
            move |_| {
                reads.set(reads.get() + 1);
                change();
            }
        },
        || {
            escape::prepare(
                &db,
                identity,
                "bash",
                &args,
                &permission,
                None,
                false,
                Some((&f.ctx, true)),
                false,
                false,
            )
            .unwrap()
        },
    );
    let Prep::Ask(prep) = prep else {
        panic!("the two-choice card must still file")
    };
    assert_eq!(reads.get(), 1);
    crate::db::access_asks::discard(&db.lock().unwrap(), &prep.key).unwrap();
    prep.request["sandbox_escape"]
        .get("always_programs")
        .cloned()
}

/// Run `work` on the shared connection from another thread and report whether
/// it got the connection before the timeout.
#[cfg(unix)]
fn as_other_user(
    db: &Arc<crate::db::DbMutex>,
    work: impl FnOnce(&rusqlite::Connection) + Send + 'static,
) -> bool {
    let db = db.clone();
    let (done, finished) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        work(&db.lock().unwrap());
        let _ = done.send(());
    });
    finished.recv_timeout(Duration::from_secs(5)).is_ok()
}

#[cfg(unix)]
#[tokio::test]
async fn sandbox_escape_always_reads_worktrees_with_the_database_released() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    let identity = head(&f);
    let gate = f.ctx.app().grant_revoke_gate().clone();
    let _running = gate.start_for_test();
    gate.drain_for_test();
    let worktree = add_worktree(&identity.project_root.canonicalize().unwrap());
    let db = f.ctx.db().unwrap();
    let served = std::rc::Rc::new(std::cell::Cell::new(false));
    let offer = offer_with_change(&f, &identity, {
        let served = served.clone();
        move || {
            served.set(as_other_user(&db, |conn| {
                conn.query_row("SELECT count(*) FROM standing_roots", [], |row| {
                    row.get::<_, i64>(0)
                })
                .unwrap();
            }));
        }
    });
    assert!(served.get(), "another caller had to wait for the card");
    assert_eq!(offer.unwrap()["worktrees"], json!([worktree]));
}

#[cfg(unix)]
#[tokio::test]
async fn sandbox_escape_always_offers_nothing_once_its_proof_is_stale() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    let identity = head(&f);
    let gate = f.ctx.app().grant_revoke_gate().clone();
    let _running = gate.start_for_test();
    gate.drain_for_test();
    add_worktree(&identity.project_root.canonicalize().unwrap());
    let db = f.ctx.db().unwrap();
    let record_root = |conn: &rusqlite::Connection, root: &str| {
        conn.execute(
            "INSERT INTO standing_roots(literal_path,resolved_target) VALUES (?1,?1)",
            [root],
        )
        .unwrap();
    };

    assert!(offer_with_change(&f, &identity, || {}).is_some());
    let recorded = offer_with_change(&f, &identity, {
        let db = db.clone();
        move || {
            assert!(as_other_user(&db, move |conn| record_root(
                conn,
                "/other/during"
            )))
        }
    });
    assert_eq!(
        recorded, None,
        "a root recorded while the card was prepared"
    );

    let ended = offer_with_change(&f, &identity, {
        let gate = gate.clone();
        move || gate.end_session_for_test()
    });
    assert_eq!(ended, None, "the revoke reader lost its connection");
    gate.drain_for_test();

    // The authority changed after the analysis but before the card was filed.
    let (first, args, _) = analyzed_plan(&f, &identity);
    let permission = escape::requested_permission(&first).unwrap();
    record_root(&db.lock().unwrap(), "/other/before");
    let Prep::Ask(prep) = escape::prepare(
        &db,
        &identity,
        "bash",
        &args,
        &permission,
        None,
        false,
        Some((&f.ctx, true)),
        false,
        false,
    )
    .unwrap() else {
        panic!("the two-choice card must still file")
    };
    assert!(prep.request["sandbox_escape"]
        .get("always_programs")
        .is_none());
}

#[cfg(unix)]
struct ObservedFake {
    transport: SharedFake,
    awaiting: Arc<tokio::sync::Notify>,
    answered: Arc<tokio::sync::Notify>,
    release_answer: Option<Arc<tokio::sync::Notify>>,
}

#[cfg(unix)]
impl ConsentTransport for ObservedFake {
    fn supports_card_presence(&self, _: Duration) -> presence::CapabilityFuture {
        Box::pin(async { true })
    }

    fn sandbox_escape_always(&self) -> Pin<Box<dyn Future<Output = bool> + Send>> {
        self.transport.sandbox_escape_always()
    }

    fn call(&self, mut call: ConsentCall) -> ConsentFuture {
        if self.release_answer.is_some() && call.method == "consent.request" {
            // The fake models the older server's request decoder.
            let presence = call
                .params
                .as_object_mut()
                .unwrap()
                .remove("require_presence");
            assert_eq!(presence, Some(json!(true)));
        }
        let is_await = call.method == "consent.await";
        let reply = self.transport.call(call);
        let awaiting = self.awaiting.clone();
        let answered = self.answered.clone();
        let release_answer = self.release_answer.clone();
        Box::pin(async move {
            if is_await {
                awaiting.notify_one();
            }
            let record = reply.await?;
            if is_await && record["state"] == "answered" {
                answered.notify_one();
                if let Some(release_answer) = release_answer {
                    release_answer.notified().await;
                }
            }
            Ok(record)
        })
    }
}

#[cfg(unix)]
#[tokio::test]
async fn sandbox_escape_always_two_observers_wait_for_one_save_even_when_it_fails() {
    use aft_engine::test_bridge::display_data::late_result_bus;
    use rusqlite::functions::FunctionFlags;
    use std::sync::atomic::AtomicUsize;

    let _lock = CONSENT_TEST_LOCK.lock().await;
    for fail_save in [false, true] {
        let f = fixture(FakeCingulate::up());
        f.fake.state.lock().unwrap().sandbox_escape_always = true;
        let awaiting = Arc::new(tokio::sync::Notify::new());
        let answered = Arc::new(tokio::sync::Notify::new());
        install_test_transport(Some(Arc::new(ObservedFake {
            transport: SharedFake(f.fake.clone()),
            awaiting: awaiting.clone(),
            answered: answered.clone(),
            release_answer: None,
        })));
        let identity = head(&f);
        let gate = f.ctx.app().grant_revoke_gate().clone();
        let _running = gate.start_for_test();
        gate.drain_for_test();
        let worktree = add_worktree(&identity.project_root.canonicalize().unwrap());
        let db = f.ctx.db().unwrap();
        let attempts = Arc::new(AtomicUsize::new(0));
        {
            let counted = attempts.clone();
            let conn = db.lock().unwrap();
            conn.create_scalar_function(
                "count_test_save",
                0,
                FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_INNOCUOUS,
                move |_| {
                    counted.fetch_add(1, Ordering::SeqCst);
                    Ok(0)
                },
            )
            .unwrap();
            let fault = if fail_save {
                "SELECT RAISE(FAIL, 'save failed');"
            } else {
                ""
            };
            conn.execute_batch(&format!("CREATE TRIGGER count_test_save BEFORE INSERT ON program_grants BEGIN SELECT count_test_save(); {fault} END;")).unwrap();
        }
        let _attached = late_result_bus::readers::TestAttachment::new("el_1", true);
        let (first, args, grant_id) = analyzed_plan(&f, &identity);
        let call = held_call(&f, &identity, args.clone());
        let launched = Arc::new(AtomicUsize::new(0));
        let running = tokio::spawn({
            let db = db.clone();
            let launched = launched.clone();
            let expected_worktree = worktree.clone();
            async move {
                let id = call.request_id.clone();
                run_with_consent(call, (first, String::new()), move |_, grants| {
                    assert_eq!(grants, [grant_id.clone()]);
                    let rows = crate::db::program_grants::list(&db.lock().unwrap(), None).unwrap();
                    assert_eq!(
                        rows.len(),
                        usize::from(!fail_save),
                        "save must finish before launch"
                    );
                    if let Some(row) = rows.first() {
                        assert_eq!(row.worktrees, [expected_worktree.clone()]);
                        assert_eq!(
                            row.programs,
                            [Path::new("/bin/pwd").canonicalize().unwrap()]
                        );
                        assert_eq!(row.card_ref, "el_1");
                        assert_eq!(row.holder.agent_id(), Some("agent-escape"));
                    }
                    launched.fetch_add(1, Ordering::SeqCst);
                    std::future::ready(Some((Response::success(&id, json!({})), String::new())))
                })
                .await
            }
        });
        let filed = wait_for_request(&f.fake).await;
        assert_eq!(
            filed["sandbox_escape"]["always_programs"]["worktrees"],
            json!([worktree])
        );
        let key = filed["sandbox_escape"]["call_key"].as_str().unwrap();
        tokio::time::timeout(Duration::from_secs(5), awaiting.notified())
            .await
            .expect("requester should start its await");
        std::fs::remove_file(worktree.join(".git")).unwrap();
        let pause = db.lock().unwrap();
        let mut record = answer(&filed, "answered", Some("always_programs"));
        record["elicitation_id"] = json!("el_1");
        record["include_worktrees"] = json!(true);
        f.fake.answer(key, record.clone());
        let wake = tokio::spawn(async {
            late_result_bus::card_wake(
                br#"{"elicitation_id":"el_1","feed":"answers","seq":1}"#,
                "el_1:aft:1",
            )
            .await
        });
        wait_for_method(&f.fake, "consent.get").await;
        tokio::time::timeout(Duration::from_secs(5), answered.notified())
            .await
            .expect("requester should receive the same answer");
        assert!(
            !wake.is_finished(),
            "the bus receipt waits for the save attempt"
        );
        assert_eq!(launched.load(Ordering::SeqCst), 0);
        drop(pause);
        tokio::time::timeout(Duration::from_secs(5), wake)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let done = tokio::time::timeout(Duration::from_secs(5), running)
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .0;
        assert!(done.success, "{done:?}");
        assert_eq!(launched.load(Ordering::SeqCst), 1);
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        {
            let conn = db.lock().unwrap();
            let rows = crate::db::program_grants::list(&conn, None).unwrap();
            assert_eq!(rows.len(), usize::from(!fail_save));
            if let Some(row) = rows.first() {
                crate::db::program_grants::revoke(&conn, &row.id).unwrap();
            }
        }
        late_result_bus::card_wake(
            br#"{"elicitation_id":"el_1","feed":"answers","seq":2}"#,
            "el_1:aft:2",
        )
        .await
        .unwrap();
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        assert!(crate::db::program_grants::list(&db.lock().unwrap(), None)
            .unwrap()
            .is_empty());
    }
}

#[cfg(unix)]
#[tokio::test]
async fn sandbox_escape_always_requires_verified_presence_to_save_or_run() {
    use aft_engine::test_bridge::display_data::late_result_bus;
    use tokio::sync::Notify;

    let _lock = CONSENT_TEST_LOCK.lock().await;
    let _transport_guard = TestTransportGuard::lock().await;
    for verified in [false, true] {
        let f = fixture(FakeCingulate::up());
        f.fake.state.lock().unwrap().sandbox_escape_always = true;
        let release_answer = Arc::new(Notify::new());
        let awaiting = Arc::new(Notify::new());
        install_test_transport(Some(Arc::new(ObservedFake {
            transport: SharedFake(f.fake.clone()),
            awaiting: awaiting.clone(),
            answered: Arc::new(Notify::new()),
            release_answer: Some(release_answer.clone()),
        })));
        let gate = f.ctx.app().grant_revoke_gate().clone();
        let _running = gate.start_for_test();
        gate.drain_for_test();
        let identity = head(&f);
        let (first, args, grant_id) = analyzed_plan(&f, &identity);
        let Prep::Ask(filed) = escape::prepare(
            &f.ctx.db().unwrap(),
            &identity,
            "bash",
            &args,
            &escape::requested_permission(&first).unwrap(),
            None,
            false,
            Some((&f.ctx, true)),
            false,
            false,
        )
        .unwrap() else {
            panic!("card should file")
        };
        demand_check(&f, &filed.key);
        let call = held_call(&f, &identity, args);
        let id = call.request_id.clone();
        let _attached = late_result_bus::readers::TestAttachment::new("el_1", true);
        let run = tokio::spawn(run_with_consent(
            call,
            (first, String::new()),
            move |_, grants| {
                assert!(verified, "an unverified answer cannot launch");
                assert_eq!(grants, [grant_id.clone()]);
                std::future::ready(Some((Response::success(&id, json!({})), String::new())))
            },
        ));
        let filed = wait_for_request(&f.fake).await;
        assert!(filed["sandbox_escape"]["always_programs"].is_object());
        tokio::time::timeout(Duration::from_secs(5), awaiting.notified())
            .await
            .unwrap();
        let mut record = answer(&filed, "answered", Some("always_programs"));
        record["elicitation_id"] = json!("el_1");
        if verified {
            record["presence"] = json!("verified");
        }
        f.fake.answer(
            filed["sandbox_escape"]["call_key"].as_str().unwrap(),
            record,
        );

        // Check the bus path before the requester can apply the answer.
        tokio::time::timeout(
            Duration::from_secs(5),
            late_result_bus::card_wake(
                br#"{"elicitation_id":"el_1","feed":"answers","seq":1}"#,
                "el_1:aft:1",
            ),
        )
        .await
        .unwrap()
        .unwrap();
        wait_for_method(&f.fake, "consent.get").await;
        let saved_count = || {
            crate::db::program_grants::list(&f.ctx.db().unwrap().lock().unwrap(), None)
                .unwrap()
                .len()
        };
        assert_eq!(saved_count(), usize::from(verified));

        release_answer.notify_one();
        let (result, _) = tokio::time::timeout(Duration::from_secs(5), run)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(result.success, verified, "{result:?}");
        if !verified {
            assert_eq!(result.data["code"], "access_declined");
        } else {
            assert_eq!(
                super::execution::wait_for_report(&f.fake).await,
                [json!({"elicitation_id":"el_1", "execution":"executed"})]
            );
        }
        assert_eq!(saved_count(), usize::from(verified));
    }
}

/// The person answers just before AFT withdraws the card of a closed route.
#[cfg(unix)]
struct AnsweredAtWithdrawal {
    fake: SharedFake,
    record: Arc<StdMutex<Option<Value>>>,
}

#[cfg(unix)]
impl ConsentTransport for AnsweredAtWithdrawal {
    fn sandbox_escape_always(&self) -> Pin<Box<dyn Future<Output = bool> + Send>> {
        self.fake.sandbox_escape_always()
    }

    fn call(&self, call: ConsentCall) -> ConsentFuture {
        if call.method == "consent.withdraw" {
            let record = self.record.lock().unwrap().clone().unwrap();
            self.fake
                .0
                .state
                .lock()
                .unwrap()
                .answers
                .insert("el_1".into(), record);
        }
        self.fake.call(call)
    }
}

#[cfg(unix)]
#[tokio::test]
async fn sandbox_escape_always_answered_at_the_withdrawal_is_saved_but_run_once_is_not() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    for (choice, saved) in [("always_programs", 1), ("run_once", 0)] {
        let f = fixture(FakeCingulate::up());
        f.fake.state.lock().unwrap().sandbox_escape_always = true;
        let record = Arc::new(StdMutex::new(None));
        install_test_transport(Some(Arc::new(AnsweredAtWithdrawal {
            fake: SharedFake(f.fake.clone()),
            record: record.clone(),
        })));
        let gate = f.ctx.app().grant_revoke_gate().clone();
        let _running = gate.start_for_test();
        gate.drain_for_test();
        let identity = head(&f);
        let (first, args, _) = analyzed_plan(&f, &identity);
        let call = held_call(&f, &identity, args);
        let route = call.route;
        let run = tokio::spawn(run_with_consent(
            call,
            (first, String::new()),
            |_, _| -> std::future::Ready<Option<(Response, String)>> {
                panic!("a closed route runs nothing")
            },
        ));
        let filed = wait_for_request(&f.fake).await;
        assert!(filed["sandbox_escape"]["always_programs"].is_object());
        let mut answered = answer(&filed, "answered", Some(choice));
        answered["elicitation_id"] = json!("el_1");
        *record.lock().unwrap() = Some(answered);
        aft_subc::testing::consent::note_route_closed(route);
        let result = tokio::time::timeout(Duration::from_secs(15), run)
            .await
            .unwrap()
            .unwrap();
        assert!(result.is_none());
        let db = f.ctx.db().unwrap();
        let conn = db.lock().unwrap();
        assert_eq!(
            crate::db::program_grants::list(&conn, None).unwrap().len(),
            saved,
            "{choice}"
        );
        assert!(asks::for_scope(&conn, &access_grants::scope_key(&identity))
            .unwrap()
            .is_empty());
    }
}

/// Cingulate has lost the card, as after a restored database.
#[cfg(unix)]
struct CardLost(SharedFake);

#[cfg(unix)]
impl ConsentTransport for CardLost {
    fn call(&self, call: ConsentCall) -> ConsentFuture {
        if call.method == "consent.await" {
            return Box::pin(async {
                Err(ConsentError::Refused {
                    code: "elicitation_not_owner".into(),
                    message: "no such card".into(),
                })
            });
        }
        self.0.call(call)
    }
}

#[cfg(unix)]
#[tokio::test]
async fn sandbox_escape_with_a_lost_card_ends_at_once_and_asks_only_once() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    install_test_transport(Some(Arc::new(CardLost(SharedFake(f.fake.clone())))));
    let identity = head(&f);
    let (first, args, _) = analyzed_plan(&f, &identity);
    let (result, _) = tokio::time::timeout(
        Duration::from_secs(15),
        run_with_consent(
            held_call(&f, &identity, args),
            (first, String::new()),
            |_, _| -> std::future::Ready<Option<(Response, String)>> {
                panic!("a lost card approves nothing")
            },
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        result.data["code"],
        aft_engine::sandbox_spawn::sandbox_escape::UNAVAILABLE_CODE
    );
    assert_eq!(f.fake.calls("consent.request").len(), 1);
}

#[cfg(unix)]
async fn wait_for_method(fake: &FakeCingulate, method: &str) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while fake.calls(method).is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("expected a call to {method}"));
}
