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
    let folder = f.head_root.join("shared-folder");
    std::fs::create_dir(&folder).unwrap();
    let a = folder.join("a.txt");
    let b = folder.join("b.txt");
    let fresh = folder.join("fresh.txt");
    std::fs::write(&a, "a contents\n").unwrap();
    std::fs::write(&b, "b contents\n").unwrap();
    std::fs::write(&fresh, "fresh contents\n").unwrap();

    let first = f.send_read(&f.worker, &a, 915).await;
    let covered = f.send_read(&other, &b, 916).await;
    let requests = wait_for_file_consent_requests(&f.fake, &[&a, &b]).await;
    let first_key = call_key_for_file(&requests, "a.txt");
    let covered_key = call_key_for_file(&requests, "b.txt");
    let covered_id = f.fake.state.lock().unwrap().asks[&covered_key].clone();
    wait_for(|| {
        f.fake
            .calls("consent.await")
            .iter()
            .any(|params| params["elicitation_id"] == covered_id)
    })
    .await;
    f.fake.answer(
        &first_key,
        json!({"state":"settled", "outcome":"allow_scope", "answered_by":"user"}),
    );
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
