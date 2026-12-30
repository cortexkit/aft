//! A "save" answer for a folder the kernel gives each process for itself,
//! such as `/proc/self/cwd`, covers the asking call and saves nothing.
use super::*;

/// Asks for the folder as the caller wrote it, as a card filed by an older
/// AFT may carry it, and reports `served` once this call has the approval.
fn ask_as_written(request: RawRequest, _: &AppContext) -> Response {
    let grant = AccessGrant {
        path: PathBuf::from(request.params["file"].as_str().unwrap()),
        kind: GrantKind::Subtree,
        operation: AccessOperation::Read,
    };
    if matches!(
        aft_engine::access_policy::current_ask_route(),
        AskRoute::Consent { once, .. } if once.contains(&grant)
    ) {
        return Response::error(&request.id, "served", "served");
    }
    Response::error_with_data(
        &request.id,
        aft_engine::access_policy::ACCESS_ASK_REQUIRED,
        "needs permission",
        json!({"ask": grant}),
    )
}

/// Run one call whose `index`th card is answered with `outcome`.
async fn answered(f: &Fixture, path: &Path, index: usize, outcome: &str) -> Value {
    let corr = 930 + index as u64;
    let reply = f.send_with(&f.worker, path, corr, ask_as_written).await;
    wait_for(|| f.fake.calls("consent.request").len() > index).await;
    let request = f.fake.calls("consent.request")[index].clone();
    assert_eq!(request["paths"], json!([path]));
    f.fake.answer(
        request["call_key"].as_str().unwrap(),
        json!({"state":"settled", "outcome":outcome, "answered_by":"user"}),
    );
    receive_tool_reply(reply).await
}

#[tokio::test]
async fn consent_saved_answer_for_a_process_folder_covers_one_call() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    set_hold_budget_for_test(None);
    let me = f.dir.path().join("me");
    std::os::unix::fs::symlink("/proc/self", &me).unwrap();
    let own = PathBuf::from(format!("/proc/{}/cwd", std::process::id()));
    for (index, path) in [
        PathBuf::from("/proc/self/cwd"),
        PathBuf::from("/proc/thread-self/cwd"),
        PathBuf::from("/dev/fd"),
        own,
        me.join("cwd"),
        // It holds the folders of all processes.
        PathBuf::from("/proc"),
    ]
    .iter()
    .enumerate()
    {
        let reply = answered(&f, path, 2 * index, "allow_scope").await;
        assert_eq!(code(&reply), "served", "{path:?}: {reply}");
        assert_eq!(f.worker_grants(), [], "{path:?}");
        // The same call asks again: the answer covered the first one only.
        let reply = answered(&f, path, 2 * index + 1, "deny").await;
        assert_eq!(code(&reply), "access_declined", "{path:?}: {reply}");
    }

    let folder = f.dir.path().join("folder");
    std::fs::create_dir(&folder).unwrap();
    let alias = f.dir.path().join("alias");
    std::os::unix::fs::symlink(&folder, &alias).unwrap();
    let reply = answered(&f, &alias, 12, "allow_scope").await;
    assert_eq!(code(&reply), "served", "{reply}");
    assert!(
        f.worker_grants().is_empty(),
        "the older card showed the alias, not its target"
    );

    let folder = aft_base::policy_path::policy_path(&folder);
    let reply = answered(&f, &folder, 13, "allow_scope").await;
    assert_eq!(code(&reply), "served", "{reply}");
    assert_eq!(
        f.worker_grants(),
        [AccessGrant {
            path: folder,
            kind: GrantKind::Subtree,
            operation: AccessOperation::Read,
        }]
    );
}

#[tokio::test]
async fn consent_late_saved_answer_for_a_process_folder_waits_for_its_call() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    set_hold_budget_for_test(Some(Duration::from_millis(100)));
    let path = Path::new("/proc/self/cwd");
    let parked = f.send_with(&f.worker, path, 960, ask_as_written).await;
    let parked = receive_tool_reply(parked).await;
    assert_eq!(code(&parked), "access_pending", "{parked}");
    let request = f.fake.calls("consent.request")[0].clone();
    f.fake.answer(
        request["call_key"].as_str().unwrap(),
        json!({"state":"settled", "outcome":"allow_scope", "answered_by":"user"}),
    );
    // A restarted AFT applies saved answers without a retry of their calls.
    reopen_consent_database(&f);
    let polls = f.fake.calls("consent.await").len();
    reattach(&f.ctx, &f.worker, &tokio::runtime::Handle::current());
    wait_for(|| f.fake.calls("consent.await").len() > polls).await;
    let retried = f
        .settled_reply(f.send_with(&f.worker, path, 961, ask_as_written))
        .await;
    assert_eq!(code(&retried), "served", "{retried}");
    assert_eq!(f.worker_grants(), []);
    assert!(f.asks().is_empty(), "the answer is used up");
}

/// `/proc/<pid>` is a true folder for a file tool, but its number goes to
/// another process once this one ends.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn consent_read_of_a_process_file_is_never_saved() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    set_hold_budget_for_test(None);
    let path = PathBuf::from(format!("/proc/{}/status", std::process::id()));
    let reply = f.send_read(&f.worker, &path, 970).await;
    wait_for_file_consent_requests(&f.fake, &[&path]).await;
    let request = f.fake.calls("consent.request")[0].clone();
    f.fake.answer(
        request["call_key"].as_str().unwrap(),
        json!({"state":"settled", "outcome":"allow_scope", "answered_by":"user"}),
    );
    let reply = receive_tool_reply(reply).await;
    assert!(text(&reply).contains("Name:"), "{reply}");
    assert_eq!(f.worker_grants(), []);
}
