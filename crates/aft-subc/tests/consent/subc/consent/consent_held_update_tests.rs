#[test]
fn held_update_v1_packaged_vectors_match_the_published_bytes() {
    use cortexkit_role_tool_provider::{
        late_results::{AckRequest, LateEntry, LateResultsReply},
        result::{self, ToolResult},
    };
    use sha2::Digest;
    let bytes = cortexkit_role_tool_provider::vectors::HELD_UPDATE_V1_JSON.as_bytes();
    assert_eq!(
        format!("{:x}", sha2::Sha256::digest(bytes)),
        "88d25951598e4fad4c65c737faac3f5f0254c13a871191c00ea9f4c9c396d230"
    );
    let vectors: Value = serde_json::from_slice(bytes).unwrap();
    let sequence = &vectors["sequence"];
    let first: ToolResult = serde_json::from_value(sequence["first_reply"].clone()).unwrap();
    result::validate(&first).unwrap();
    let reply: LateResultsReply = serde_json::from_value(sequence["reply"].clone()).unwrap();
    assert_eq!(serde_json::to_value(&reply).unwrap(), sequence["reply"]);
    let ack: AckRequest = serde_json::from_value(sequence["ack"].clone()).unwrap();
    assert_eq!(serde_json::to_value(ack).unwrap(), sequence["ack"]);
    let mut waits = Vec::new();
    let mut effective_at = Vec::new();
    let mut answer = None;
    for entry in &reply.entries {
        entry.validate().unwrap();
        if let Some(held) = entry.held().unwrap() {
            waits.push(result::is_person_wait(&held.reason));
            effective_at.push(entry.settled_at);
        } else {
            answer = Some(entry.event_id.clone());
        }
    }
    assert_eq!(json!(waits), sequence["person_wait"]);
    assert_eq!(json!(effective_at), sequence["effective_at"]);
    assert_eq!(json!(answer.unwrap()), sequence["answer_event_id"]);
    for case in vectors["valid"].as_array().unwrap() {
        let entry: LateEntry = serde_json::from_value(case["entry"].clone()).unwrap();
        entry.validate().unwrap();
        assert_eq!(
            serde_json::to_value(entry).unwrap(),
            case["entry"],
            "{}",
            case["name"]
        );
    }
    for case in vectors["invalid"].as_array().unwrap() {
        assert!(
            serde_json::from_value::<LateEntry>(case["entry"].clone())
                .and_then(|entry| entry.validate())
                .is_err(),
            "{}",
            case["name"]
        );
    }
    for case in vectors["gating"].as_array().unwrap() {
        let caps: Option<Vec<String>> =
            serde_json::from_value(case["consumer_capabilities"].clone()).unwrap();
        let may_send = case["first_reply_held"] == true
            && cortexkit_role_tool_provider::consumer_reads_held_update_v1(caps.as_deref());
        assert_eq!(json!(may_send), case["may_send"], "{}", case["name"]);
    }
}

#[test]
fn held_update_migration_preserves_schema_24_calls() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("aft.db");
    let db = aft_engine::db::open(&path).unwrap();
    let key = ledger::Key {
        carrier: "migration-test".into(),
        call_key: "kept".into(),
    };
    ledger::admit(
        &db,
        &key,
        "kept-digest",
        None,
        ledger::State::DispatchStarted,
    )
    .unwrap();
    db.execute_batch("DROP TABLE call_ledger_updates; UPDATE schema_version SET version=24;")
        .unwrap();
    drop(db);
    let db = aft_engine::db::open(&path).unwrap();
    assert_eq!(
        db.query_row("SELECT version FROM schema_version", [], |row| row
            .get::<_, u32>(0))
            .unwrap(),
        aft_engine::db::CURRENT_SCHEMA_VERSION
    );
    let count: i64 = db
        .query_row("SELECT count(*) FROM call_ledger_updates", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(count, 0);
    assert_eq!(
        ledger::get(&db, &key).unwrap().unwrap().digest,
        "kept-digest"
    );
}

#[test]
fn held_updates_require_an_initial_held_reply() {
    let dir = tempfile::tempdir().unwrap();
    let db = aft_engine::db::open(&dir.path().join("aft.db")).unwrap();
    let key = ledger::Key {
        carrier: "example:runner".into(),
        call_key: "not-held".into(),
    };
    let scope = ledger::ScopeIdentity {
        owner: "example:owner".into(),
        scope_ref: "scope".into(),
        scope_epoch: 1,
    };
    ledger::admit(&db, &key, "digest", Some(&scope), ledger::State::Prepared).unwrap();
    assert!(ledger::record_running_update(&db, &key, "approval", ledger::now_ms()).is_err());
    assert_eq!(
        db.query_row("SELECT count(*) FROM call_ledger_updates", [], |row| row
            .get::<_, u32>(0))
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn approval_held_update_is_gated_durable_and_followed_by_one_terminal() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    for opted_in in [false, true] {
        let f = fixture(FakeCingulate::up());
        let controlled = Controlled::install(f.fake.clone());
        let mut run = program(
            &f,
            false,
            if opted_in {
                "run:updates"
            } else {
                "run:old-consumer"
            },
        );
        let mut capabilities = vec!["tool-result/v1".into(), "held-reply/v1".into()];
        if opted_in {
            capabilities.push("held-update/v1".into());
        }
        Arc::get_mut(&mut run.0).unwrap().held_update =
            cortexkit_role_tool_provider::consumer_reads_held_update_v1(Some(&capabilities));
        let mut replies = f
            .send_read(&run, &f.dir.path().join("elsewhere.txt"), 9200)
            .await;
        held(&mut replies).await;
        let request = controlled.request(0).await;
        let approved_at = ledger::now_ms();
        controlled.answer(&request, "allow_once");
        assert_ne!(late(&f, &run, 9200).await["isError"], true);
        let key = tool_provider::LedgerEdge::key(&run, "program-9200");
        let db = f.ctx.db().unwrap();
        let row = ledger::get_for_replay(&db.lock().unwrap(), &key)
            .unwrap()
            .unwrap();
        assert!(
            row.tool_result_source.is_some(),
            "a consent-held terminal must retain its native source for exact keyed replay"
        );
        let scope = row.scope.unwrap();
        let owner = scope.owner;
        let custodian = row.custodian.unwrap();
        assert_eq!(owner, "reserved:prefrontal");
        assert_eq!(custodian, "reserved:basal");
        let feed = |conn: &rusqlite::Connection, incarnation: &str| -> Value {
            serde_json::from_slice(
                &ledger::late_results(
                    conn,
                    &custodian,
                    incarnation,
                    None,
                    None,
                    ledger::now_ms(),
                    1024 * 1024,
                )
                .unwrap()
                .unwrap(),
            )
            .unwrap()
        };
        let original = feed(&db.lock().unwrap(), ledger::provider_incarnation());
        let entries = original["entries"].as_array().unwrap();
        assert_eq!(entries.len(), if opted_in { 2 } else { 1 });
        assert_eq!(entries.last().unwrap()["kind"], "result");
        if !opted_in {
            assert!(entries.iter().all(|entry| entry["kind"] != "held"));
            continue;
        }
        let update = &entries[0];
        assert_eq!(update["kind"], "held");
        assert_eq!(update["held"], json!({"reason":"running"}));
        assert_eq!(update["call_key"], "program-9200");
        assert_eq!(update["owner"], owner);
        assert_eq!(update["custodian"], custodian);
        assert_eq!(update["ref"], run.scope.as_ref().unwrap().scope_ref);
        assert_eq!(
            update["scope_epoch"],
            run.scope.as_ref().unwrap().scope_epoch
        );
        let legacy_feed: Value = serde_json::from_slice(
            &ledger::late_results_for_consumer(
                &db.lock().unwrap(),
                &custodian,
                ledger::provider_incarnation(),
                None,
                None,
                ledger::now_ms(),
                1024 * 1024,
                false,
            )
            .unwrap()
            .unwrap(),
        )
        .unwrap();
        assert_eq!(legacy_feed["entries"].as_array().unwrap().len(), 1);
        assert_eq!(legacy_feed["entries"][0]["kind"], "result");
        assert!(update["settled_at"].as_i64().unwrap() >= approved_at);
        let typed: cortexkit_role_tool_provider::late_results::LateEntry =
            serde_json::from_value(update.clone()).unwrap();
        typed.validate().unwrap();
        let reopened = aft_engine::db::open(&f.dir.path().join("store/aft.db")).unwrap();
        ledger::recover(&reopened).unwrap();
        assert!(!ledger::record_running_update(
            &reopened,
            &key,
            request["call_key"].as_str().unwrap(),
            ledger::now_ms()
        )
        .unwrap());
        let replay = feed(&reopened, "after-restart");
        assert_eq!(replay["entries"], original["entries"]);
        let old_cursor: cortexkit_role_tool_provider::late_results::Cursor =
            serde_json::from_value(original["cursor"].clone()).unwrap();
        assert_eq!(
            ledger::ack_through(&reopened, &custodian, "after-restart", &old_cursor)
                .unwrap()
                .unwrap_err()
                .code,
            "cursor_incarnation_changed"
        );
        let update_seq: u64 = reopened
            .query_row(
                "SELECT seq FROM call_ledger_updates WHERE carrier=?1 AND call_key=?2",
                rusqlite::params![key.carrier, key.call_key],
                |row| aft_base::private_storage::sqlite_integer::read_u64(row, 0),
            )
            .unwrap();
        let cursor = cortexkit_role_tool_provider::late_results::Cursor {
            provider_incarnation: "after-restart".into(),
            seq: update_seq,
        };
        ledger::ack_through(&reopened, &custodian, "after-restart", &cursor)
            .unwrap()
            .unwrap();
        assert!(!ledger::record_running_update(
            &reopened,
            &key,
            request["call_key"].as_str().unwrap(),
            ledger::now_ms()
        )
        .unwrap());
        let acked = feed(&reopened, "after-restart");
        assert_eq!(acked["entries"].as_array().unwrap().len(), 1);
        assert_eq!(acked["entries"][0]["kind"], "result");
    }
}

#[tokio::test]
async fn classic_runner_consent_completion_is_slim_after_writer_projection() {
    fn dispatch(request: RawRequest, ctx: &AppContext) -> Response {
        let mut response = read_dispatch(request, ctx);
        if response.success {
            response.data["metadata"] = json!({"diff":"--- a/file\n+++ b/file\n-old display-only line\n+new display-only line\n"});
        }
        response
    }

    let _lock = CONSENT_TEST_LOCK.lock().await;
    for principal in ["reserved:broca", "reserved:thalamus-harness"] {
        let f = fixture(FakeCingulate::up());
        set_hold_budget_for_test(Some(Duration::from_secs(3)));
        let path = f.head_root.join("runner-visible.txt");
        std::fs::write(&path, "visible content\n").unwrap();
        let mut worker = identity(&f.worker.project_root, f.worker.scope.clone());
        let data = Arc::get_mut(&mut worker.0).unwrap();
        data.harness = "opencode".into();
        data.tool_result_body = true;
        data.held_reply = true;
        data.held_update = true;
        let AuthenticatedPrincipal::RouteBind {
            principal_id,
            harness,
            ..
        } = &mut data.spawn_principal
        else {
            unreachable!("fixture route bind")
        };
        *principal_id = Some(principal.into());
        *harness = "opencode".into();
        let mut replies = f.send_with(&worker, &path, 9300, dispatch).await;
        wait_for(|| f.fake.calls("consent.request").len() == 1).await;
        assert!(
            tokio::time::timeout(Duration::from_millis(50), replies.recv())
                .await
                .is_err(),
            "a Classic runner must not be switched to a program held reply"
        );
        let request = f.fake.calls("consent.request")[0].clone();
        f.fake.answer(
            request["call_key"].as_str().unwrap(),
            json!({"state":"settled", "outcome":"allow_once", "answered_by":"user"}),
        );
        let mut reply = tokio::time::timeout(Duration::from_secs(30), replies.recv())
            .await
            .unwrap()
            .unwrap();
        let retained: Value = serde_json::from_slice(&reply.body).unwrap();
        assert!(retained["structuredContent"]["metadata"]["diff"]
            .as_str()
            .unwrap()
            .contains("display-only line"));
        reply.project_tool_result().unwrap();
        let delivered: Value = serde_json::from_slice(&reply.body).unwrap();
        assert_eq!(delivered["isError"], false, "{delivered}");
        assert_eq!(delivered.as_object().unwrap().len(), 2, "{delivered}");
        assert!(text(&delivered).contains("visible content"), "{delivered}");
        assert!(!delivered.to_string().contains("display-only line"));
    }
}

#[tokio::test]
async fn plain_consent_held_reply_closes_keepalive_before_approved_rerun() {
    struct RerunStep {
        ready: oneshot::Sender<()>,
        report: std::sync::mpsc::Receiver<()>,
    }
    static RERUN_STEP: StdMutex<Option<RerunStep>> = StdMutex::new(None);
    static REPORTED_RERUNS: AtomicU64 = AtomicU64::new(0);
    fn progressing_read(request: RawRequest, ctx: &AppContext) -> Response {
        let response = read_dispatch(request, ctx);
        if response.success {
            let step = RERUN_STEP
                .lock()
                .unwrap()
                .take()
                .expect("approved rerun step");
            step.ready.send(()).expect("test is waiting for the rerun");
            step.report
                .recv_timeout(Duration::from_secs(30))
                .expect("test releases the progress report");
            aft_base::tool_progress::report();
            REPORTED_RERUNS.fetch_add(1, Ordering::SeqCst);
        }
        response
    }

    let _lock = CONSENT_TEST_LOCK.lock().await;
    for held_reply in [false, true] {
        REPORTED_RERUNS.store(0, Ordering::SeqCst);
        let f = fixture(FakeCingulate::up());
        let controlled = Controlled::install(f.fake.clone());
        let mut caller = if held_reply {
            program(&f, false, "run:keepalive-held")
        } else {
            identity(&f.worker.project_root, f.worker.scope.clone())
        };
        Arc::get_mut(&mut caller.0).unwrap().call_keepalive = true;
        let clock = aft_subc::testing::keepalive::TestClock::new();
        let path = f.dir.path().join("elsewhere.txt");
        let mut replies = f.send_with(&caller, &path, clock.corr, progressing_read).await;
        if held_reply {
            held(&mut replies).await;
        }
        let request = controlled.request(0).await;
        let (ready, rerun_ready) = oneshot::channel();
        let (report_now, report) = std::sync::mpsc::channel();
        *RERUN_STEP.lock().unwrap() = Some(RerunStep { ready, report });
        controlled.answer(&request, "allow_once");
        tokio::time::timeout(Duration::from_secs(30), rerun_ready)
            .await
            .expect("approved read reaches the progress step")
            .expect("approved read signals readiness");
        // The consent task on this runtime has now published the rerun's active
        // token. Reporting from the worker before that can miss the keepalive.
        clock.now.store(60_000, Ordering::SeqCst);
        report_now.send(()).unwrap();

        if held_reply {
            let result = late(&f, &caller, clock.corr).await;
            assert_ne!(result["isError"], true, "{result}");
            assert!(text(&result).contains("unheld contents"), "{result}");
            // Rerun PUSHes are forwarded before the later result is recorded,
            // so any rerun keepalive has reached replies by now.
            let mut keepalives = 0;
            while let Ok(frame) = replies.try_recv() {
                assert_eq!(frame.header.corr, clock.corr);
                if frame.header.ty == FrameType::Push {
                    assert_eq!(frame.body, br#"{"kind":"keepalive"}"#);
                    keepalives += 1;
                }
            }
            assert_eq!(keepalives, 0, "held RESPONSE ended the original request");
        } else {
            // A consent wait without a held first reply still has an
            // outstanding REQUEST and must retain its progress channel.
            let push = tokio::time::timeout(Duration::from_secs(30), replies.recv())
                .await.unwrap().unwrap();
            assert_eq!(push.header.corr, clock.corr);
            assert_eq!(push.header.ty, FrameType::Push);
            assert_eq!(push.body, br#"{"kind":"keepalive"}"#);
            let terminal = tokio::time::timeout(Duration::from_secs(30), replies.recv())
                .await.unwrap().unwrap();
            assert_eq!(terminal.header.ty, FrameType::Response);
            assert!(text(&serde_json::from_slice(&terminal.body).unwrap()).contains("unheld contents"));
        }
        assert_eq!(REPORTED_RERUNS.load(Ordering::SeqCst), 1);
    }
}

/// Records every outcome written to a call that is still running.
fn log_saved_outcomes(f: &Fixture) {
    f.ctx
        .db()
        .unwrap()
        .lock()
        .unwrap()
        .execute_batch(
            "CREATE TABLE saved_outcomes(call_key TEXT, outcome TEXT);
             CREATE TRIGGER save_outcome AFTER UPDATE OF outcome ON call_ledger
             WHEN NEW.state='DispatchStarted'
             BEGIN INSERT INTO saved_outcomes VALUES (NEW.call_key, NEW.outcome); END;",
        )
        .unwrap();
}

fn saved_outcomes(f: &Fixture, corr: u64) -> Vec<String> {
    let db = f.ctx.db().unwrap();
    let conn = db.lock().unwrap();
    let mut statement = conn
        .prepare("SELECT outcome FROM saved_outcomes WHERE call_key=?1 ORDER BY rowid")
        .unwrap();
    statement
        .query_map([format!("program-{corr}")], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

/// A first run that asked for permission saves its refusal on the row. The
/// approved run's success must replace it, and no other success is written.
#[tokio::test]
async fn an_approved_run_replaces_the_refusal_its_first_run_saved() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    let controlled = Controlled::install(f.fake.clone());
    let run = program(&f, false, "run:outcomes");
    log_saved_outcomes(&f);
    let saved = |corr| saved_outcomes(&f, corr);

    let mut replies = f
        .send_read(&run, &f.dir.path().join("elsewhere.txt"), 9400)
        .await;
    held(&mut replies).await;
    let request = controlled.request(0).await;
    controlled.answer(&request, "allow_once");
    assert_ne!(late(&f, &run, 9400).await["isError"], true);
    assert_eq!(saved(9400), ["access_ask_required", "ok"]);

    // The fixture's actor serves the worker's checkout, so these need no ask.
    let project = &f.worker.project_root;
    let inside = project.join("inside.txt");
    std::fs::write(&inside, "inside\n").unwrap();
    let reply = f.read(&run, &inside, 9401).await;
    assert!(text(&reply).contains("inside"), "{reply}");
    assert_eq!(saved(9401), Vec::<String>::new());

    let reply = f.read(&run, &project.join("absent.txt"), 9402).await;
    assert_eq!(reply["isError"], true, "{reply}");
    assert_eq!(saved(9402).len(), 1);
}

/// The shell path decides on its own whether a success may follow a refusal,
/// so an approved command must also replace the one its first launch saved.
#[tokio::test]
async fn an_approved_shell_replaces_the_refusal_its_first_launch_saved() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    f.ctx
        .update_config(|config| config.sandbox.profile.head = aft_base::config::SandboxMode::Off);
    let controlled = Controlled::install(f.fake.clone());
    let run = program(&f, false, "run:shell-outcomes");
    log_saved_outcomes(&f);

    let mut replies = f
        .send_tool(
            &run,
            "bash",
            json!({"command":"printf approved-shell"}),
            9410,
            shell_permission_dispatch,
        )
        .await;
    held(&mut replies).await;
    controlled.answer(&controlled.request(0).await, "allow_once");
    let result = late(&f, &run, 9410).await;
    assert!(text(&result).contains("approved-shell"), "{result}");
    assert_eq!(saved_outcomes(&f, 9410), ["permission_required", "ok"]);
}

#[tokio::test]
async fn a_shell_that_needs_no_ask_saves_no_outcome() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    f.ctx.update_config(|config| {
        config.sandbox.profile.head = aft_base::config::SandboxMode::Off;
        config.bash_permissions = false;
    });
    let run = program(&f, false, "run:unasked-shell");
    log_saved_outcomes(&f);

    let result = f
        .checkout_tool(
            &run,
            "bash",
            json!({"command":"printf unasked-shell"}),
            9411,
            shell_dispatch,
        )
        .await;
    assert!(text(&result).contains("unasked-shell"), "{result}");
    assert!(f.fake.calls("consent.request").is_empty());
    assert_eq!(saved_outcomes(&f, 9411), Vec::<String>::new());
}
