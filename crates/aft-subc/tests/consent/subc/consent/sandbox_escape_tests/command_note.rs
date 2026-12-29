use super::*;

fn vector(path: &str) -> String {
    let vectors = aft_base::test_support::manifest_dir().join("../../test-vectors");
    std::fs::read_to_string(vectors.join(path)).unwrap()
}

fn sample() -> Value {
    serde_json::from_str(&vector("aft-sandbox-escape-v1/command-note.json")).unwrap()
}

#[test]
fn sandbox_escape_command_note_vector_roundtrips() {
    let sample = sample();
    let file = &sample["file"];
    assert_eq!(file["method"], "consent.request");
    let card: escape::CardRequest = serde_json::from_value(file["params"].clone()).unwrap();
    assert_eq!(serde_json::to_value(card).unwrap(), file["params"]);
    assert_eq!(
        escape::decode_elicitation_id(&file["params"], &file["reply"]["result"]).unwrap(),
        "el_1"
    );
    let note = &file["params"]["sandbox_escape"]["command_note"];
    let english = vector("aft-card-words-v1/en.ftl");
    let phrase = format!(
        "{} = {}",
        note["words"]["code"].as_str().unwrap(),
        note["text"].as_str().unwrap()
    );
    assert!(english.lines().any(|line| line == phrase));
}

#[cfg(unix)]
mod unix {
    use super::*;
    use aft_engine::sandbox_spawn::sandbox_escape as host;
    use host::ProgramOfferRefusal::AgentWritable;

    fn capabilities(f: &Fixture, always: bool, note: bool) {
        let mut state = f.fake.state.lock().unwrap();
        state.sandbox_escape_always = always;
        state.sandbox_escape_command_note = note;
        state.sandbox_escape_partly_read = true;
    }

    #[tokio::test]
    async fn sandbox_escape_command_note_survives_forwarding_from_head() {
        use aft_base::config::SandboxWorkerEscapeRoute as Route;
        use aft_subc::testing::consent::sandbox_escape::head_route;
        use partly_read::{list_prefrontal_for_head_route, HeadCatalogGuard};
        use std::sync::atomic::AtomicBool;

        #[derive(Default)]
        struct ForwardHead(AtomicBool);
        impl head_route::HeadWire for ForwardHead {
            fn call(
                &self,
                _: head_route::HeadRoute,
                _: Value,
                _: Duration,
            ) -> head_route::HeadReply {
                self.0.store(true, Ordering::SeqCst);
                Box::pin(async { Ok(json!({"decision": "forward"})) })
            }
        }

        let _lock = CONSENT_TEST_LOCK.lock().await;
        let f = fixture(FakeCingulate::up());
        head(&f);
        let worker = escape_worker(&f);
        f.ctx.update_config(|config| {
            config.sandbox.worker_escape_route = Route::Head;
            config.sandbox.profile.head = SandboxMode::Credentials;
            config.sandbox.profile_explicit.head = true;
        });
        list_prefrontal_for_head_route(true);
        let forward = Arc::new(ForwardHead::default());
        head_route::install_test_wire(Some(forward.clone()));
        let _catalog = HeadCatalogGuard;
        let gate = f.ctx.app().grant_revoke_gate().clone();
        let _running = gate.start_for_test();
        gate.drain_for_test();
        capabilities(&f, true, true);

        let (first, args, _) = always::analyzed_plan_with(&f, &worker, Some(AgentWritable));
        let (card, _, settled) =
            partly_read::file_and_answer(&f, &worker, args, first, "decline").await;
        assert!(
            forward.0.load(Ordering::SeqCst),
            "the worker asked its head before filing"
        );
        assert_eq!(settled.data["code"], "sandbox_escape_declined");
        assert_eq!(
            card["sandbox_escape"]["command_note"],
            sample()["file"]["params"]["sandbox_escape"]["command_note"]
        );
    }

    #[tokio::test]
    async fn sandbox_escape_command_note_only_explains_a_current_writable_refusal() {
        let _lock = CONSENT_TEST_LOCK.lock().await;
        for case in [
            "writable",
            "offer",
            "partly",
            "old-approvals",
            "no-always",
            "unproved",
            "stale",
        ] {
            let f = fixture(FakeCingulate::up());
            let identity = head(&f);
            let gate = f.ctx.app().grant_revoke_gate().clone();
            let _running = gate.start_for_test();
            gate.drain_for_test();
            capabilities(&f, case != "no-always", case != "old-approvals");
            let (mut first, arguments) = if case == "unproved" {
                request_plan(
                    "unproved",
                    "printf '%s' \"$DYNAMIC\"",
                    &identity.project_root,
                )
            } else {
                let refusal = (case != "offer").then_some(AgentWritable);
                let (first, args, _) = always::analyzed_plan_with(&f, &identity, refusal);
                (first, args)
            };
            if case == "partly" {
                first.data["sandbox_escape"]["partly_read"] = json!(true);
            }
            if case == "stale" {
                f.ctx
                    .db()
                    .unwrap()
                    .lock()
                    .unwrap()
                    .execute_batch("DROP TABLE program_grants")
                    .unwrap();
            }
            let (card, _, settled) =
                partly_read::file_and_answer(&f, &identity, arguments, first, "run_once").await;
            assert!(settled.success, "{case}: {settled:?}");
            let fields = &card["sandbox_escape"];
            assert_eq!(
                fields.get("always_programs").is_some(),
                case == "offer",
                "{card}"
            );
            assert_eq!(
                fields["partly_read"] == json!(true),
                case == "partly",
                "{card}"
            );
            if case == "writable" {
                let mut expected = sample()["file"]["params"].clone();
                for field in ["call_key", "cwd", "shell"] {
                    expected["sandbox_escape"][field] = fields[field].clone();
                }
                assert_eq!(card, expected);
            } else {
                assert!(fields.get("command_note").is_none(), "{case}: {card}");
            }
        }
    }

    #[tokio::test]
    async fn sandbox_escape_command_note_refiles_from_the_saved_card_after_restart() {
        let _lock = CONSENT_TEST_LOCK.lock().await;
        for capability_on_retry in [true, false] {
            let f = fixture(FakeCingulate::up());
            let identity = head(&f);
            let gate = f.ctx.app().grant_revoke_gate().clone();
            let _running = gate.start_for_test();
            gate.drain_for_test();
            let (first, args, token) =
                always::analyzed_plan_with(&f, &identity, Some(AgentWritable));
            let db = f.ctx.db().unwrap();
            let Prep::Ask(saved) = escape::prepare(
                &db,
                &identity,
                "bash",
                &args,
                &escape::requested_permission(&first).unwrap(),
                None,
                false,
                Some((&f.ctx, true)),
                true,
                true,
            )
            .unwrap() else {
                panic!("card should prepare")
            };
            let note = &sample()["file"]["params"]["sandbox_escape"]["command_note"];
            let row = crate::db::access_asks::get(&db.lock().unwrap(), &saved.key)
                .unwrap()
                .unwrap();
            assert_eq!(
                &row.request.unwrap()["sandbox_escape"]["command_note"],
                note
            );

            // After restart the request still exists, but the live token is
            // gone. The new analysis could offer programs on a new card.
            host::refuse_host_escape(f.ctx.as_ref(), &token);
            let (retry, _, fresh_token) = always::analyzed_plan(&f, &identity);
            capabilities(&f, true, capability_on_retry);
            let Prep::Ask(refreshed) = escape::prepare(
                &db,
                &identity,
                "bash",
                &args,
                &escape::requested_permission(&retry).unwrap(),
                None,
                false,
                Some((&f.ctx, true)),
                true,
                capability_on_retry,
            )
            .unwrap() else {
                panic!("card should be reused")
            };
            assert!(
                matches!(refreshed.grant, Permission::SandboxEscape { permissions, .. } if permissions == [fresh_token])
            );
            let (card, _, settled) =
                partly_read::file_and_answer(&f, &identity, args, retry, "run_once").await;
            assert!(settled.success, "{settled:?}");
            assert_eq!(card["sandbox_escape"]["call_key"], saved.call_key);
            assert!(
                card["sandbox_escape"].get("always_programs").is_none(),
                "{card}"
            );
            assert_eq!(
                card["sandbox_escape"].get("command_note"),
                capability_on_retry.then_some(note)
            );
        }
    }
}
