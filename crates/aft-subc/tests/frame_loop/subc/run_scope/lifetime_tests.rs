use super::*;

#[test]
fn authorization_lease_holds_the_revocation_lock_and_refuses_after_end() {
    let scope = RunScope::for_test(None);
    let (entered, started) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel();
    let applying = scope.clone();
    let worker = std::thread::spawn(move || {
        applying.with_live_authority(|| {
            entered.send(()).unwrap();
            released.recv().unwrap();
        })
    });
    started.recv_timeout(Duration::from_secs(10)).unwrap();
    let locked = scope.authorization.try_lock().is_err();
    release.send(()).unwrap();
    assert!(worker.join().unwrap().is_some());
    assert!(locked);
    scope.revoke();
    assert!(scope
        .with_live_authority(|| panic!("ended authority must not be used"))
        .is_none());
}

#[test]
fn confirmed_scope_end_invalidates_cached_run_budget() {
    let scope = RunScope::for_test(None);
    assert!(scope.cached_budget().is_ok());
    scope.revoked.store(true, Ordering::Release);
    assert_eq!(scope.cached_budget().unwrap_err().code, "run_scope_revoked");
}

#[test]
fn close_outcomes_are_definitive_only() {
    use subc_protocol::{scope::ScopeStatus, session::ModuleControlResponseToModule};

    for (status, epoch, synced, expected) in [
        (ScopeStatus::Live, Some(1), true, false),
        (ScopeStatus::Live, Some(2), true, false),
        (ScopeStatus::Live, None, true, false),
        (ScopeStatus::Ended, Some(1), true, true),
        (ScopeStatus::NotLive, None, true, true),
        (ScopeStatus::NotLive, None, false, false),
    ] {
        let reply = ModuleControlResponseToModule::ScopeDescribe {
            status,
            scope_epoch: epoch,
            daemon_incarnation: "daemon".into(),
            owner_synced: synced,
            owner_configured: true,
            scope: None,
        };
        assert_eq!(
            super::super::scope_describe::describe_answer_ends_scope(&reply),
            expected,
            "{status:?}, {epoch:?}, synced={synced}"
        );
    }
    assert!(!super::super::scope_describe::describe_answer_ends_scope(
        &ModuleControlResponseToModule::CatalogUpdate {}
    ));
}

#[test]
fn run_budget_cancels_pending_long_work() {
    let cancel = JobCancellation::new();
    let pending = PendingResponse::polling(
        "run-inspect".into(),
        "run".into(),
        "inspect".into(),
        Box::new(|_| None),
    )
    .with_cancellation(cancel.clone());
    let mut pending = RunBudget {
        deadline: Some(Instant::now()),
        now_for_test: None,
    }
    .guard_pending(pending);
    let response =
        (pending.poll)(&test_support::test_ctx()).expect("expired run must resolve pending work");
    assert!(!response.success);
    assert_eq!(response.data["code"], "run_deadline_expired");
    assert!(cancel.cancel_already_requested());
}
