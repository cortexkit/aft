use super::*;

/// A held keyed call admitted for a scope just before that scope ends must
/// not keep a Prepared row once the end is processed: an approval could
/// then still move it to DispatchStarted. The admission is queued first on
/// the call-ledger lane (held up by another job there), then the scope
/// ends, so the end's ledger work must run after the admission commits.
#[tokio::test]
async fn scope_end_settles_a_keyed_admission_queued_before_it() {
    use crate::db::call_ledger::{self as ledger, State};
    use tool_provider::{LedgerEdge, RouteRole};
    let (dir, root) = test_support::test_root("scope-end-after-admission");
    let ctx = test_support::test_ctx();
    let db = Arc::new(StdMutex::new(
        crate::db::open(&dir.path().join("aft.db")).unwrap(),
    ));
    ctx.set_db(db.clone());
    let executor = Arc::new(Executor::new());
    assert!(executor.register_actor(root.clone(), ctx.clone()));
    let stamp: ScopeStamp = serde_json::from_value(json!({
        "owner":{"kind":"reserved","module_id":"prefrontal"},
        "ref":"run:ended-after-admission", "scope_epoch":4,
        "kind":"ephemeral", "owner_authorized":true
    }))
    .unwrap();
    // An untrusted, elicitation-capable route: its keyed bash call is held
    // for permission, so admission records it as Prepared.
    let mut identity = test_support::route_identity(&root, "scoped-runner");
    let data = Arc::get_mut(&mut identity.0).unwrap();
    data.role = RouteRole::ToolProviderV1;
    data.trust = BindTrust::Untrusted;
    data.consumer_elicitation_capable = true;
    data.scope = Some(stamp.clone());
    let key = LedgerEdge::key(&identity, "held-before-end");
    let routes = HashMap::from([(route_key(42, 1), identity)]);

    let (started_tx, started_rx) = oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let holder = executor.submit_async(
        root.clone(),
        Lane::CallLedger,
        "held-call-ledger-lane".into(),
        Box::new(move |_| {
            let _ = started_tx.send(());
            let _ = release_rx.recv_timeout(Duration::from_secs(10));
            Response::success("held-call-ledger-lane", json!({}))
        }),
    );
    tokio::time::timeout(Duration::from_secs(5), started_rx)
        .await
        .expect("the call-ledger holder never started")
        .unwrap();

    let body = json!({
        "name":"bash", "arguments":{"command":"true", "description":"Run the admission fixture"},
        "call_key":"held-before-end", "preset":"head"
    });
    let decoded = DecodedFrame {
        parsed_body: Default::default(),
        confinement: None,
        launch_restore: None,
        codemode_policies: None,
        frame: Frame::build(
            FrameType::Request,
            control_flags(),
            42,
            1,
            7,
            serde_json::to_vec(&body).unwrap(),
        )
        .unwrap(),
        phase_trace: crate::run_tool_call::PhaseTrace::new(Instant::now()),
    };
    let (edge, mut ready) = LedgerEdge::new();
    let (writer, _replies) = mpsc::channel(8);
    assert!(edge
        .defer(
            decoded,
            &routes,
            &executor,
            &writer,
            &Arc::new(DispatchPathMetrics::new())
        )
        .is_ok());
    assert_eq!(
        executor.queued_lane_for_test(&root, "ledger-42-7"),
        Some(Lane::CallLedger),
        "the admission must be queued behind the holder"
    );

    let revoking = tokio::spawn({
        let executor = executor.clone();
        let stamp = stamp.clone();
        async move { revoke(executor, &stamp).await }
    });
    // Let the end queue its ledger work, or finish if it does not wait
    // for the call-ledger lane, before the admission is released.
    tokio::time::timeout(Duration::from_secs(5), async {
        while executor
            .queued_lane_for_test(&root, "scope-ended")
            .is_none()
            && !revoking.is_finished()
        {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("the scope end neither queued its ledger work nor finished");
    let _ = release_tx.send(());
    holder.await.unwrap();
    let revoked = tokio::time::timeout(Duration::from_secs(10), revoking)
        .await
        .expect("the scope end did not finish")
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), ready.recv())
        .await
        .expect("the admission did not finish")
        .unwrap();

    let conn = db.lock().unwrap();
    let row = ledger::get(&conn, &key).unwrap().unwrap();
    assert_eq!(
        row.state,
        State::Settled,
        "the admission committed after the scope end and left a row an approval could dispatch"
    );
    assert_eq!(row.outcome.as_deref(), Some("not_started"));
    let recorded: Value = serde_json::from_slice(
        &row.frame
            .as_ref()
            .expect("a settled row keeps its frame")
            .body,
    )
    .unwrap();
    assert_eq!(recorded["detail"]["reason"], "scope_ended");
    assert!(revoked.complete);
    assert_eq!(revoked.keys, vec![key.clone()]);
    assert!(
        !ledger::transition(&conn, &key, State::Prepared, State::Authorized).unwrap(),
        "an approval must not be able to advance the settled row"
    );
    assert!(!ledger::begin_approved(&conn, &key).unwrap());
}

#[tokio::test(start_paused = true)]
async fn daemon_edge_scope_retry_delivers_keys_from_incomplete_passes() {
    let stamp = ScopeStamp::new(
        Principal::Direct,
        "partial-end",
        1,
        subc_protocol::scope::ScopeKind::Head,
    );
    let key = crate::db::call_ledger::Key {
        carrier: "fixture".into(),
        call_key: "held-call".into(),
    };
    let mut passes = [
        ScopeRevokeResult {
            keys: vec![],
            complete: false,
        },
        ScopeRevokeResult {
            keys: vec![key.clone()],
            complete: false,
        },
        ScopeRevokeResult {
            keys: vec![],
            complete: true,
        },
    ]
    .into_iter();
    let (notices, mut received) = mpsc::unbounded_channel();
    let final_notice = finish_confirmed_end_with(
        stamp.clone(),
        Arc::new(DispatchPathMetrics::new()),
        notices,
        || std::future::ready(passes.next().expect("only three passes")),
    )
    .await;
    let mut collected = Vec::new();
    while let Ok(notice) = received.try_recv() {
        assert_eq!(notice.stamp, stamp);
        collected.extend(notice.keys);
    }
    if let Some(notice) = final_notice {
        assert_eq!(notice.stamp, stamp);
        collected.extend(notice.keys);
    }
    assert_eq!(
        collected,
        [key],
        "the committed settlement must be delivered exactly once"
    );
}

#[tokio::test]
async fn failed_scope_settlement_stays_fenced_in_health_and_retries() {
    use crate::db::{access_grants as grants, call_ledger as ledger};
    let (dir, root) = super::super::test_support::test_root("scope-cleanup-retry");
    let ctx = super::super::test_support::test_ctx();
    ctx.update_config(|config| {
        config.project_root = Some(root.as_path().into());
        config.storage_dir = Some(dir.path().join("store"));
    });
    let db = Arc::new(StdMutex::new(
        crate::db::open(&dir.path().join("aft.db")).unwrap(),
    ));
    ctx.set_db(db.clone());
    let stamp: ScopeStamp = serde_json::from_value(json!({"owner":{"kind":"reserved","module_id":"prefrontal"},"ref":"run:cleanup","scope_epoch":7,"kind":"ephemeral","owner_authorized":true})).unwrap();
    let key = ledger::Key {
        carrier: "reserved:basal".into(),
        call_key: "waiting".into(),
    };
    let scope = ledger::ScopeIdentity {
        owner: "reserved:prefrontal".into(),
        scope_ref: stamp.scope_ref.clone(),
        scope_epoch: 7,
    };
    {
        let conn = db.lock().unwrap();
        ledger::admit(&conn, &key, "digest", Some(&scope), ledger::State::Prepared).unwrap();
        conn.execute_batch("CREATE TRIGGER reject_scope_end BEFORE UPDATE OF state ON call_ledger WHEN NEW.outcome='not_started' BEGIN SELECT RAISE(ABORT, 'temporary scope cleanup failure'); END;").unwrap();
    }
    let executor = Arc::new(Executor::new());
    executor.register_actor(root, ctx.clone());
    let metrics = Arc::new(DispatchPathMetrics::new());
    let (notices, mut received) = mpsc::unbounded_channel();
    let cleanup = tokio::spawn(finish_confirmed_end(
        executor,
        stamp.clone(),
        metrics.clone(),
        notices,
    ));
    let first = tokio::time::timeout(Duration::from_secs(10), received.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(first.keys.is_empty());
    assert_eq!(
        metrics.scope_descriptions.lock().unwrap().cleanup_health(),
        json!({"pending_scopes":1,"failed_attempts":1})
    );
    {
        let conn = db.lock().unwrap();
        assert!(grants::scope_ended(&conn, &grants::ScopeKey::from_stamp(&stamp)).unwrap());
        assert_eq!(
            ledger::get(&conn, &key).unwrap().unwrap().state,
            ledger::State::Prepared
        );
        assert!(ctx
            .bash_background()
            .with_live_scope(&stamp, || ())
            .is_none());
        conn.execute_batch("DROP TRIGGER reject_scope_end").unwrap();
    }
    let retried = tokio::time::timeout(Duration::from_secs(10), cleanup)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(retried.keys, vec![key.clone()]);
    assert_eq!(
        metrics.scope_descriptions.lock().unwrap().cleanup_health(),
        json!({"pending_scopes":0,"failed_attempts":1})
    );
    let conn = db.lock().unwrap();
    assert_eq!(
        ledger::get(&conn, &key)
            .unwrap()
            .unwrap()
            .outcome
            .as_deref(),
        Some("not_started")
    );
    assert!(!ledger::begin_approved(&conn, &key).unwrap());
}

#[tokio::test]
async fn confirmed_head_end_tombstones_policy_for_later_epochs() {
    use crate::db::access_grants::{self as store, ScopeKey};
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("head");
    std::fs::create_dir(&root).unwrap();
    let mut config = crate::config::Config::default();
    config.project_root = Some(root.clone());
    config.storage_dir = Some(dir.path().join("store"));
    let ctx = Arc::new(crate::test_context(
        Box::new(crate::parser::TreeSitterProvider::new()),
        config.clone(),
    ));
    ctx.set_db(Arc::new(StdMutex::new(
        crate::db::open(&ctx.storage_dir().join("aft.db")).unwrap(),
    )));
    let stamp: ScopeStamp = serde_json::from_value(json!({
        "owner":{"kind":"reserved","module_id":"prefrontal"},
        "ref":"head", "scope_epoch":10, "kind":"head", "owner_authorized":true
    }))
    .unwrap();
    let key = ScopeKey::from_stamp(&stamp);
    let older = ScopeKey {
        epoch: 7,
        ..key.clone()
    };
    {
        let db = ctx.db().unwrap();
        let conn = db.lock().unwrap();
        store::register_scope(&conn, &older, None, &config).unwrap();
        assert_eq!(
            store::head_policy_scope(&conn, &key).unwrap(),
            Some(older.clone())
        );
    }
    let executor = Arc::new(Executor::new());
    executor.register_actor(ProjectRootId::from_path(&root).unwrap(), ctx.clone());
    let (writer, mut frames) = mpsc::channel(8);
    let pending = readiness::PendingControlReplies::default();
    let control = Arc::new(readiness::DaemonControl::new(
        writer,
        Arc::new(DispatchPathMetrics::new()),
        PROTOCOL_VERSION,
        vec![subc_protocol::scope::SCOPE_DESCRIBE_OP.into()],
        vec![],
        pending.clone(),
        HELLO_CORR + 1,
    ));
    let live = stamp.clone();
    let census_metrics = control.metrics.clone();
    let (scopes, mut ended, worker) =
        start_with_scope_source(control, executor, Duration::from_secs(60), move || {
            std::future::ready(vec![live.clone()])
        });
    scopes.goodbye(stamp.clone());
    let request = tokio::time::timeout(Duration::from_secs(5), frames.recv())
        .await
        .unwrap()
        .unwrap();
    let answer = ModuleControlResponseToModule::ScopeDescribe {
        status: subc_protocol::scope::ScopeStatus::Ended,
        scope_epoch: Some(10),
        daemon_incarnation: "test-daemon".into(),
        owner_synced: true,
        owner_configured: true,
        scope: None,
    };
    assert!(pending.resolve(
        Frame::build(
            FrameType::Response,
            control_flags(),
            0,
            0,
            request.header.corr,
            serde_json::to_vec(&answer).unwrap(),
        )
        .unwrap()
    ));
    tokio::time::timeout(Duration::from_secs(5), ended.recv())
        .await
        .unwrap()
        .unwrap();
    let described = census_metrics
        .scope_descriptions
        .lock()
        .unwrap()
        .get(&stamp, Instant::now());
    assert_eq!(described["status"], "ended");
    assert_eq!(described["scope_epoch"], 10);
    assert!(described["age_ms"].is_u64());
    worker.abort();
    let db = ctx.db().unwrap();
    let conn = db.lock().unwrap();
    assert!(store::scope_config(&conn, &older).unwrap().is_some());
    for epoch in [10, 12] {
        let target = ScopeKey {
            epoch,
            ..key.clone()
        };
        assert!(store::head_policy_scope(&conn, &target).unwrap().is_none());
    }
}

#[cfg(not(feature = "test-timing-hooks"))]
#[test]
fn production_scope_timing_is_exact() {
    assert_eq!(describe_timeout(), Duration::from_secs(10));
    assert_eq!(poll_interval(), Duration::from_secs(60));
}

#[tokio::test(start_paused = true)]
async fn live_epoch_move_repolls_only_after_scope_poll_interval() {
    let interval = Duration::from_millis(500);
    let started_at = tokio::time::Instant::now();
    let stamp = ScopeStamp::new(
        subc_protocol::Principal::Direct,
        "scope",
        1,
        subc_protocol::scope::ScopeKind::Head,
    );
    let (writer, mut frames) = mpsc::channel(8);
    let pending = readiness::PendingControlReplies::default();
    let control = Arc::new(readiness::DaemonControl::new(
        writer,
        Arc::new(DispatchPathMetrics::new()),
        PROTOCOL_VERSION,
        vec![subc_protocol::scope::SCOPE_DESCRIBE_OP.into()],
        vec![],
        pending.clone(),
        HELLO_CORR + 1,
    ));
    let live = stamp.clone();
    let (scopes, mut ended, worker) =
        start_with_scope_source(control, Arc::new(Executor::new()), interval, move || {
            std::future::ready(vec![live.clone()])
        });
    tokio::task::yield_now().await;
    // Finish a Goodbye query shortly before the connection's periodic tick.
    tokio::time::advance(Duration::from_millis(400)).await;
    scopes.goodbye(stamp.clone());
    let first = frames.recv().await.unwrap();
    let answer = ModuleControlResponseToModule::ScopeDescribe {
        status: subc_protocol::scope::ScopeStatus::Live,
        scope_epoch: Some(2),
        daemon_incarnation: "test-daemon".into(),
        owner_synced: true,
        owner_configured: true,
        scope: None,
    };
    assert!(pending.resolve(
        Frame::build(
            FrameType::Response,
            control_flags(),
            0,
            0,
            first.header.corr,
            serde_json::to_vec(&answer).unwrap(),
        )
        .unwrap()
    ));
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
    let answered_at = tokio::time::Instant::now();
    assert_eq!(answered_at, started_at + Duration::from_millis(400));
    tokio::time::advance(Duration::from_millis(100)).await;
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
    tokio::time::advance(Duration::from_millis(399)).await;
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
    assert!(
        frames.try_recv().is_err(),
        "scope.describe repeated before the interval"
    );
    assert!(
        ended.try_recv().is_err(),
        "live epoch movement revoked the scope"
    );
    // The task's route closed, but Live did not end its scope.
    // A later timer must keep checking for an actual scope end.
    tokio::time::advance(Duration::from_millis(1)).await;
    let repeated = frames.recv().await.unwrap();
    assert_eq!(tokio::time::Instant::now(), answered_at + interval);
    assert_eq!(
        tokio::time::Instant::now(),
        started_at + Duration::from_millis(900)
    );
    assert_eq!(repeated.header.ty, FrameType::Request);
    let body: serde_json::Value = serde_json::from_slice(&repeated.body).unwrap();
    assert_eq!(body["op"], "scope.describe");
    assert_eq!(body["ref"], stamp.scope_ref);
    assert_ne!(repeated.header.corr, first.header.corr);
    assert!(ended.try_recv().is_err());
    let before = scopes.iterations.load(std::sync::atomic::Ordering::Relaxed);
    tokio::time::advance(Duration::from_millis(99)).await;
    for _ in 0..16 {
        tokio::task::yield_now().await;
    }
    let after = scopes.iterations.load(std::sync::atomic::Ordering::Relaxed);
    assert!(
        after - before <= 16,
        "scope loop spun before the next scan: {} iterations",
        after - before
    );
    assert!(
        frames.try_recv().is_err(),
        "one due deadline queues one poll"
    );
    assert!(
        ended.try_recv().is_err(),
        "polling cannot establish scope end"
    );
    assert!(scopes.completed.lock().unwrap().0.is_empty());
    worker.abort();
}

#[tokio::test(start_paused = true)]
async fn completed_scope_ends_expire_and_evict_oldest_at_capacity() {
    let key = |i| ("direct".to_owned(), format!("scope-{i}"), 1);
    let mut completed = CompletedEnds::default();
    for i in 0..COMPLETED_END_CAP {
        completed.insert(key(i));
    }
    assert!(completed.contains(&key(0)));
    completed.insert(key(COMPLETED_END_CAP));
    assert_eq!(completed.0.len(), COMPLETED_END_CAP);
    assert!(!completed.contains(&key(0)));
    assert!(completed.contains(&key(1)));
    tokio::time::advance(COMPLETED_END_TTL).await;
    assert!(!completed.contains(&key(1)));
    assert!(completed.0.is_empty());
}
