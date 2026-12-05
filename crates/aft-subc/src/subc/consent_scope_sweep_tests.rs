use super::*;

struct RecordingTransport {
    endpoint: SharedFake,
    calls: Arc<StdMutex<Vec<ConsentCall>>>,
}

impl ConsentTransport for RecordingTransport {
    fn call(&self, call: ConsentCall) -> ConsentFuture {
        let response = self.endpoint.call(call.clone());
        let calls = Arc::clone(&self.calls);
        Box::pin(async move {
            calls.lock().unwrap().push(call);
            response.await
        })
    }
}

fn record_transport(f: &Fixture) -> Arc<StdMutex<Vec<ConsentCall>>> {
    let calls = Arc::new(StdMutex::new(Vec::new()));
    install_test_transport(Some(Arc::new(RecordingTransport {
        endpoint: SharedFake(f.fake.clone()),
        calls: Arc::clone(&calls),
    })));
    calls
}

async fn wait_for_await(
    calls: &StdMutex<Vec<ConsentCall>>,
    fake: &FakeCingulate,
    call_key: &str,
) -> String {
    let id = fake.state.lock().unwrap().asks[call_key].clone();
    wait_for(|| {
        calls.lock().unwrap().iter().any(|call| {
            call.method == "consent.await"
                && call.params["elicitation_id"] == id
                && call.params["timeout_ms"].as_u64().unwrap() > 0
        })
    })
    .await;
    id
}

fn allow_folder(fake: &FakeCingulate, key: &str) {
    fake.answer(
        key,
        json!({"state":"settled", "outcome":"allow_scope", "answered_by":"user"}),
    );
}

fn sibling_files(f: &Fixture) -> (PathBuf, PathBuf) {
    let folder = f.head_root.join("shared-folder");
    std::fs::create_dir(&folder).unwrap();
    let a = folder.join("a.txt");
    let b = folder.join("b.txt");
    std::fs::write(&a, "a contents\n").unwrap();
    std::fs::write(&b, "b contents\n").unwrap();
    (a, b)
}

#[tokio::test]
async fn consent_folder_grant_withdraw_race_uses_recorded_outcome() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let _probe = DirectoryScopeProbeBudgetOverride::generous();
    // macOS runners can put TMPDIR under /private/var/tmp, where the scope
    // probe deliberately offers files only. Use a user-owned subtree instead.
    let f = fixture_in(
        FakeCingulate::up(),
        tempfile::tempdir_in(test_home()).unwrap(),
    );
    // Let the test's event waits fail first. This race is about the recorded
    // denial, not expiry of the hold or the I/O budget.
    set_hold_budget_for_test(Some(Duration::from_secs(60)));
    let _budgets = [CallOverrides(921), CallOverrides(922)];
    crate::subc::PLAIN_RUN_IO_BUDGET_FOR_TEST
        .lock()
        .unwrap()
        .extend([921, 922].map(|corr| (corr, Duration::from_secs(120))));

    let (a, b) = sibling_files(&f);
    let first = f.send_read(&f.worker, &a, 921).await;
    let denied = f.send_read(&f.worker, &b, 922).await;
    let requests = wait_for_file_consent_requests(&f.fake, &[&a, &b]).await;
    let first_key = call_key_for_file(&requests, "a.txt");
    let denied_key = call_key_for_file(&requests, "b.txt");
    let denied_id = f.fake.state.lock().unwrap().asks[&denied_key].clone();

    // Pause the denial after its receipt but before the held ask is removed.
    let gate = FinishGateOverride::install("subc-41-922", false);
    f.fake
        .answer(&denied_key, json!({"state": "settled", "outcome": "deny"}));
    wait_for(|| gate.0.entered.load(Ordering::SeqCst)).await;
    allow_folder(&f.fake, &first_key);
    let allowed = receive_tool_reply(first).await;
    assert!(text(&allowed).contains("a contents"), "{allowed}");
    // The covering call waits for its sweep before replying. Its exact
    // withdraw must reach the sibling while the recorded denial is held.
    assert_eq!(
        f.fake.calls("consent.withdraw"),
        vec![json!({"elicitation_id": denied_id})],
        "covering offer was {:?}",
        requests
            .iter()
            .find(|ask| ask["call_key"] == first_key)
            .unwrap()["pattern"]
    );
    gate.release();
    let denied = receive_tool_reply(denied).await;
    assert_eq!(
        code(&denied),
        "access_declined",
        "recorded denial wins: {denied}"
    );
}

#[tokio::test]
async fn consent_folder_grant_releases_held_read_in_another_session_of_the_same_scope() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let _probe = DirectoryScopeProbeBudgetOverride::generous();
    let f = fixture(FakeCingulate::up());
    set_hold_budget_for_test(Some(Duration::from_secs(5)));
    let calls = record_transport(&f);

    let mut other = identity(&f.worker.project_root, f.worker.scope.clone());
    let inner = Arc::get_mut(&mut other.0).unwrap();
    inner.session = "other-session".into();
    if let AuthenticatedPrincipal::RouteBind { session_id, .. } = &mut inner.spawn_principal {
        *session_id = inner.session.clone();
    }
    let (a, b) = sibling_files(&f);
    let fresh = a.with_file_name("fresh.txt");
    std::fs::write(&fresh, "fresh contents\n").unwrap();

    let first = f.send_read(&f.worker, &a, 915).await;
    let covered = f.send_read(&other, &b, 916).await;
    let requests = wait_for_file_consent_requests(&f.fake, &[&a, &b]).await;
    let first_key = call_key_for_file(&requests, "a.txt");
    let covered_key = call_key_for_file(&requests, "b.txt");
    let covered_id = wait_for_await(&calls, &f.fake, &covered_key).await;
    allow_folder(&f.fake, &first_key);
    let first = receive_tool_reply(first).await;
    assert!(text(&first).contains("a contents"), "{first}");

    // A new call on the second session already has this grant. A held call
    // using the same scope should not require any additional permission.
    let fresh = f.read(&other, &fresh, 917).await;
    assert!(text(&fresh).contains("fresh contents"), "{fresh}");
    let covered = receive_tool_reply(covered).await;
    assert!(text(&covered).contains("b contents"), "{covered}");
    let calls = calls.lock().unwrap();
    let withdrawals: Vec<_> = calls
        .iter()
        .filter(|call| call.method == "consent.withdraw")
        .collect();
    assert_eq!(withdrawals.len(), 1, "{withdrawals:?}");
    assert_eq!(withdrawals[0].session, other.session);
    assert_eq!(withdrawals[0].params, json!({"elicitation_id": covered_id}));
}

#[tokio::test]
async fn consent_folder_grant_sweep_survives_detach_after_commit() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let _probe = DirectoryScopeProbeBudgetOverride::generous();
    let mut f = fixture(FakeCingulate::up());
    let calls = record_transport(&f);
    set_hold_budget_for_test(Some(Duration::from_secs(8)));
    let (a, b) = sibling_files(&f);
    let gate = FinishGateOverride::install("subc-41-915", true);
    let mut first = f.send_read(&f.worker, &a, 915).await;
    let first_connection =
        std::mem::replace(&mut f.connection_cancel, PersistentCancelSignal::new());
    let covered = f.send_read(&f.worker, &b, 916).await;
    let requests = wait_for_file_consent_requests(&f.fake, &[&a, &b]).await;
    let first_key = call_key_for_file(&requests, "a.txt");
    let covered_key = call_key_for_file(&requests, "b.txt");
    let covered_id = wait_for_await(&calls, &f.fake, &covered_key).await;
    allow_folder(&f.fake, &first_key);
    wait_for(|| gate.0.entered.load(Ordering::SeqCst)).await;
    assert_eq!(f.worker_grants().len(), 1, "grant committed before detach");

    // Cancel the connection that received the answer while its blocking work
    // is still running. The held sibling uses an independent connection.
    first_connection.cancel();
    let live_key = (first_key, f.worker.session.clone());
    wait_for(|| !LIVE_COVERABLE.lock().unwrap().contains_key(&live_key)).await;
    gate.release();
    let covered = receive_tool_reply(covered).await;
    assert!(text(&covered).contains("b contents"), "{covered}");
    assert!(first.try_recv().is_err(), "detached call must not reply");
    assert_eq!(
        f.fake.calls("consent.withdraw"),
        vec![json!({"elicitation_id": covered_id})]
    );
}

#[tokio::test]
async fn consent_folder_grant_sweep_releases_held_read_on_reattach() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let _probe = DirectoryScopeProbeBudgetOverride::generous();
    let f = fixture(FakeCingulate::up());
    let calls = record_transport(&f);
    let (a, b) = sibling_files(&f);
    set_hold_budget_for_test(Some(Duration::from_millis(300)));
    let parked = f.read(&f.worker, &a, 915).await;
    assert_eq!(code(&parked), "access_pending", "{parked}");
    let first_key = call_key_for_file(&f.fake.calls("consent.request"), "a.txt");
    reopen_consent_database(&f);

    // Start the held sibling before recovery applies the answer to the saved
    // consent request. Do not retry the original tool call.
    set_hold_budget_for_test(Some(Duration::from_secs(5)));
    let covered = f.send_read(&f.worker, &b, 916).await;
    let requests = wait_for_file_consent_requests(&f.fake, &[&a, &b]).await;
    let covered_key = call_key_for_file(&requests, "b.txt");
    let covered_id = wait_for_await(&calls, &f.fake, &covered_key).await;
    allow_folder(&f.fake, &first_key);
    reattach(&f.ctx, &f.worker, &tokio::runtime::Handle::current());
    wait_for(|| f.worker_grants().len() == 1).await;

    let covered = receive_tool_reply(covered).await;
    assert!(text(&covered).contains("b contents"), "{covered}");
    assert_eq!(
        f.fake.calls("consent.withdraw"),
        vec![json!({"elicitation_id": covered_id})]
    );
}
