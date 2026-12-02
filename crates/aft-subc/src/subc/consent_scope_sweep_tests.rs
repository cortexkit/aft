use super::*;

struct WithdrawRoutes {
    endpoint: SharedFake,
    calls: Arc<StdMutex<Vec<(String, Value)>>>,
}

impl ConsentTransport for WithdrawRoutes {
    fn call(&self, call: ConsentCall) -> ConsentFuture {
        if call.method == "consent.withdraw" {
            self.calls
                .lock()
                .unwrap()
                .push((call.session.clone(), call.params.clone()));
        }
        self.endpoint.call(call)
    }
}

async fn wait_for_await(fake: &FakeCingulate, call_key: &str) -> String {
    let id = fake.state.lock().unwrap().asks[call_key].clone();
    wait_for(|| {
        fake.calls("consent.await")
            .iter()
            .any(|params| params["elicitation_id"] == id)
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
async fn consent_folder_grant_releases_held_read_in_another_session_of_the_same_scope() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let _probe = DirectoryScopeProbeBudgetOverride::generous();
    let f = fixture(FakeCingulate::up());
    set_hold_budget_for_test(Some(Duration::from_secs(5)));
    let withdrawals = Arc::new(StdMutex::new(Vec::new()));
    install_test_transport(Some(Arc::new(WithdrawRoutes {
        endpoint: SharedFake(f.fake.clone()),
        calls: Arc::clone(&withdrawals),
    })));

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
    let covered_id = wait_for_await(&f.fake, &covered_key).await;
    allow_folder(&f.fake, &first_key);
    let first = receive_tool_reply(first).await;
    assert!(text(&first).contains("a contents"), "{first}");

    // A new call on the second session already has this grant. A held call
    // using the same scope should not require any additional permission.
    let fresh = f.read(&other, &fresh, 917).await;
    assert!(text(&fresh).contains("fresh contents"), "{fresh}");
    let covered = receive_tool_reply(covered).await;
    assert!(text(&covered).contains("b contents"), "{covered}");
    assert_eq!(
        *withdrawals.lock().unwrap(),
        vec![(other.session.clone(), json!({"elicitation_id": covered_id}))]
    );
}

#[tokio::test]
async fn consent_folder_grant_sweep_survives_detach_after_commit() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let _probe = DirectoryScopeProbeBudgetOverride::generous();
    let mut f = fixture(FakeCingulate::up());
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
    let covered_id = wait_for_await(&f.fake, &covered_key).await;
    allow_folder(&f.fake, &first_key);
    wait_for(|| gate.0.entered.load(Ordering::SeqCst)).await;
    assert_eq!(f.worker_grants().len(), 1, "grant committed before detach");

    // Drop the answering receipt while its blocking work has not returned.
    // The other call uses an independent connection and is still held.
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
    let (a, b) = sibling_files(&f);
    set_hold_budget_for_test(Some(Duration::from_millis(300)));
    let parked = f.read(&f.worker, &a, 915).await;
    assert_eq!(code(&parked), "access_pending", "{parked}");
    let first_key = call_key_for_file(&f.fake.calls("consent.request"), "a.txt");
    reopen_consent_database(&f);

    // Start the covered hold before recovery applies the answer to the
    // persisted card. No retry of the original tool call runs that answer.
    set_hold_budget_for_test(Some(Duration::from_secs(5)));
    let covered = f.send_read(&f.worker, &b, 916).await;
    let requests = wait_for_file_consent_requests(&f.fake, &[&a, &b]).await;
    let covered_key = call_key_for_file(&requests, "b.txt");
    let covered_id = wait_for_await(&f.fake, &covered_key).await;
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
