//! Cards of a quick session: a chat in a project folder that belongs to no
//! agent. Its scope is a head of Prefrontal without an `agent_id`. Approvals
//! never offers it a lasting choice.
use super::*;
use aft_engine::db::access_grant_rows::{self, GrantHolder};

fn quick(f: &Fixture, name: &str) -> RouteIdentity {
    let root = f.ctx.config().project_root.clone().unwrap();
    let mut stamp = stamp(name, "head", None);
    stamp.project_id = Some("project-quick".into());
    stamp.workdir = Some(root.display().to_string());
    assert!(stamp.attributes.is_empty());
    let session = identity(&root, Some(stamp));
    access_grants::register(&session, &f.ctx).unwrap();
    remote_policy::catalog(
        json!({"preset":"head","params":{"mode":"ask"}}),
        &session,
        &f.ctx,
    )
    .unwrap();
    session
}

fn grants(f: &Fixture, session: &RouteIdentity) -> Vec<AccessGrant> {
    let db = f.ctx.db().unwrap();
    let conn = db.lock().unwrap();
    store::list(&conn, &access_grants::scope_key(session)).unwrap()
}

#[tokio::test]
async fn quick_session_outside_file_cards_and_answers_are_its_own() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    let (a, b) = (quick(&f, "quick:a"), quick(&f, "quick:b"));
    // Approvals can offer folders, but refuses a question of this chat that
    // lists them.
    f.fake.state.lock().unwrap().folder_choice = true;
    let path = f.dir.path().join("elsewhere.txt");
    let answer = |index: usize, outcome: &'static str| {
        let fake = f.fake.clone();
        async move {
            let card = wait_for_request_at(&fake, index).await;
            assert!(card.get("head_policy").is_none(), "{card}");
            assert!(card.get("scopes").is_none(), "{card}");
            fake.answer(
                card["call_key"].as_str().unwrap(),
                json!({"state":"settled", "outcome":outcome, "answered_by":"user"}),
            );
            card
        }
    };

    let (reply, first) = tokio::join!(f.read(&a, &path, 7001), answer(0, "allow_once"));
    assert!(text(&reply).contains("unheld contents"), "{reply}");
    // The answer covered one call of one session.
    let (reply, second) = tokio::join!(f.read(&a, &path, 7002), answer(1, "deny"));
    assert_eq!(code(&reply), "access_declined", "{reply}");
    let (reply, third) = tokio::join!(f.read(&b, &path, 7003), answer(2, "deny"));
    assert_eq!(code(&reply), "access_declined", "{reply}");
    assert_ne!(first["call_key"], second["call_key"]);
    assert_ne!(second["args_hash"], third["args_hash"]);
    assert_eq!(
        f.fake.state.lock().unwrap().filing_scopes,
        [&a, &a, &b].map(|session| selector(session.scope.as_ref().unwrap()))
    );
    assert!(grants(&f, &a).is_empty() && grants(&f, &b).is_empty());

    // An Approvals version that still offers the folder saves it for the
    // session that asked, and the other one's open card stays open.
    let (kept, granted, _) = tokio::join!(
        f.read(&a, &path, 7004),
        async {
            wait_for_request_at(&f.fake, 3).await;
            f.read(&b, &path, 7005).await
        },
        async {
            answer(4, "allow_scope").await;
            tokio::time::timeout(Duration::from_secs(15), async {
                while grants(&f, &b).is_empty() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("the folder is saved");
            assert!(f.fake.calls("consent.withdraw").is_empty());
            answer(3, "deny").await;
        }
    );
    assert!(text(&granted).contains("unheld contents"), "{granted}");
    assert_eq!(code(&kept), "access_declined", "{kept}");
    assert!(grants(&f, &a).is_empty());

    let db = f.ctx.db().unwrap();
    let conn = db.lock().unwrap();
    let rows = access_grant_rows::live_rows(&conn).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].scope, access_grants::scope_key(&b));
    assert_eq!(rows[0].holder, GrantHolder::Agent { agent_id: None });
    // The end of one session leaves the other's rows alone.
    store::end_scope_grants(&conn, &access_grants::scope_key(&a)).unwrap();
    assert!(!store::is_head(&conn, &access_grants::scope_key(&a)).unwrap());
    assert!(store::is_head(&conn, &access_grants::scope_key(&b)).unwrap());
    assert_eq!(access_grant_rows::live_rows(&conn).unwrap(), rows);
}

/// AFT adds its offer to save the programs before Approvals decides which
/// choices to show, so a session without lasting choices answers such a card.
#[tokio::test]
async fn quick_session_answers_a_card_that_carried_a_program_offer() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    for choice in ["run_once", "decline", "always_programs"] {
        let f = fixture(FakeCingulate::up());
        f.fake.state.lock().unwrap().sandbox_escape_always = true;
        let gate = f.ctx.app().grant_revoke_gate().clone();
        let _running = gate.start_for_test();
        gate.drain_for_test();
        let mut session = quick(&f, "quick:escape");
        if choice == "always_programs" {
            // The wire also allows an empty id, which names no agent either.
            let scope = &mut Arc::get_mut(&mut session.0).unwrap().scope;
            scope.as_mut().unwrap().attributes.agent_id = Some(String::new());
        }
        let (first, args, grant) = always::analyzed_plan(&f, &session);
        let call = held_call(&f, &session, args);
        let id = call.request_id.clone();
        let run = tokio::spawn(run_with_consent(
            call,
            (first, String::new()),
            move |_, grants| {
                assert_ne!(choice, "decline", "a declined command never starts");
                assert_eq!(grants, [grant.clone()]);
                std::future::ready(Some((Response::success(&id, json!({})), String::new())))
            },
        ));
        let card = wait_for_request(&f.fake).await;
        assert!(card["sandbox_escape"]["always_programs"].is_object());
        let mut record = answer(&card, "answered", Some(choice));
        record["elicitation_id"] = json!("el_1");
        f.fake
            .answer(card["sandbox_escape"]["call_key"].as_str().unwrap(), record);
        let (reply, _) = tokio::time::timeout(Duration::from_secs(15), run)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(reply.success, choice != "decline", "{choice}: {reply:?}");
        let db = f.ctx.db().unwrap();
        let saved = crate::db::program_grants::list(&db.lock().unwrap(), None).unwrap();
        assert_eq!(saved.len(), usize::from(choice == "always_programs"));
        // An older Approvals can still return the lasting choice.
        assert!(saved
            .iter()
            .all(|row| row.holder == GrantHolder::Agent { agent_id: None }));
    }
}
