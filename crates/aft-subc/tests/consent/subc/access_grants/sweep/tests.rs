use aft_base::config::Config;
use aft_engine::access_policy::{AccessGrant, AccessOperation, GrantKind};
use aft_engine::db::access_grants as store;
use aft_subc::testing::permissions;
use aft_subc::testing::{
    access_grants::sweep::*,
    scope_watch::{Coverage, Key},
};
use aft_subc::testing::{readiness, scope_describe, DispatchPathMetrics};
use serde_json::Value;
use std::path::Path;
use std::{
    collections::HashSet,
    sync::{Arc, Mutex},
    time::Duration,
};
use subc_protocol::scope::ScopeStatus;
use subc_protocol::{scope::ScopeStamp, session::ModuleControlResponseToModule};

fn fixture() -> (tempfile::TempDir, Db) {
    let dir = tempfile::tempdir().unwrap();
    let db = Arc::new(aft_engine::db::DbMutex::new(
        aft_engine::db::open(&dir.path().join("aft.db")).unwrap(),
    ));
    (dir, db)
}

fn save(db: &Db, path: &Path, name: &str, epoch: u64) -> store::ScopeKey {
    save_for(db, path, name, epoch, "prefrontal")
}

fn save_for(db: &Db, path: &Path, name: &str, epoch: u64, module: &str) -> store::ScopeKey {
    let key = store::ScopeKey {
        owner: store::owner_key(&subc_protocol::Principal::Reserved {
            module_id: module.into(),
        }),
        scope_ref: name.into(),
        epoch,
    };
    let conn = db.lock().unwrap();
    store::register_scope(&conn, &key, None, &Config::default()).unwrap();
    store::register_worker(&conn, &key).unwrap();
    store::insert(
        &conn,
        &key,
        &AccessGrant {
            path: path.into(),
            kind: GrantKind::Subtree,
            operation: AccessOperation::Read,
        },
    )
    .unwrap();
    key
}

fn reply(status: ScopeStatus, owner_synced: bool) -> ModuleControlResponseToModule {
    ModuleControlResponseToModule::ScopeDescribe {
        status,
        scope_epoch: Some(1),
        daemon_incarnation: "test".into(),
        owner_synced,
        owner_configured: true,
        scope: None,
    }
}

fn listed(db: &Db) -> Value {
    permissions::list(&db.lock().unwrap(), None, &[]).unwrap()
}

#[tokio::test]
async fn saved_grant_sweep_only_uses_the_registered_owner_and_holds_inferred_ends() {
    for module in ["prefrontal", "prefrontal-core", "other"] {
        let (dir, db) = fixture();
        let key = save_for(&db, dir.path(), "agent", 1, module);
        for (status, configured, synced, ends) in [
            (ScopeStatus::Live, false, true, false),
            (ScopeStatus::Ended, false, true, false),
            (ScopeStatus::NotLive, true, false, false),
            (ScopeStatus::Ended, true, true, true),
        ] {
            let stats = tick(db.clone(), &mut None, |stamp| {
                assert_eq!(
                    stamp.owner,
                    subc_protocol::Principal::Reserved {
                        module_id: module.into()
                    }
                );
                std::future::ready(Ok(ModuleControlResponseToModule::ScopeDescribe {
                    status,
                    scope_epoch: Some(1),
                    daemon_incarnation: "test".into(),
                    owner_synced: synced,
                    owner_configured: configured,
                    scope: None,
                }))
            })
            .await;
            assert_eq!(stats.described, 1);
            assert_eq!(stats.deleted_grants, u64::from(ends));
            let conn = db.lock().unwrap();
            assert_eq!(store::scope_ended(&conn, &key).unwrap(), ends);
            assert_eq!(store::list(&conn, &key).unwrap().is_empty(), ends);
        }
    }
}

#[tokio::test]
async fn saved_grant_sweep_rechecks_coverage_before_each_describe() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    let (dir, db) = fixture();
    save(&db, dir.path(), "first", 1);
    save(&db, dir.path(), "second", 1);
    let protected = AtomicBool::new(false);
    let calls = AtomicUsize::new(0);
    let stats = tick_unwatched(
        db,
        &mut None,
        |_| {
            calls.fetch_add(1, Ordering::Relaxed);
            protected.store(true, Ordering::Relaxed);
            std::future::ready(Ok(reply(ScopeStatus::Live, true)))
        },
        |_| protected.load(Ordering::Relaxed),
    )
    .await;
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    assert_eq!(stats.described, 1);
}

#[tokio::test]
async fn saved_grant_sweep_defers_end_after_watch_takes_over() {
    use aft_engine::db::call_ledger as ledger;
    use aft_subc::testing::scope_watch::Coverage;

    let (dir, db) = fixture();
    let key = save(&db, dir.path(), "handoff", 1);
    let call = ledger::Key {
        carrier: "direct".into(),
        call_key: "queued-before-watch-end".into(),
    };
    ledger::admit(
        &db.lock().unwrap(),
        &call,
        "digest",
        ledger::ledger_scope(&key).as_ref(),
        ledger::State::Prepared,
    )
    .unwrap();
    let (watch, covered) = tokio::sync::watch::channel(Coverage::default());
    let (describes, mut requests) = tokio::sync::mpsc::channel(1);
    let describe = |stamp| {
        let describes = describes.clone();
        async move {
            let (reply, answered) = tokio::sync::oneshot::channel();
            describes.send((stamp, reply)).await.unwrap();
            Ok(answered.await.unwrap())
        }
    };
    let mut cursor = None;
    let (stats, ()) = tokio::join!(
        tick_unwatched(db.clone(), &mut cursor, describe, |stamp| covered
            .borrow()
            .covers_grant_reference(stamp)),
        async {
            let (request, answer) = tokio::time::timeout(Duration::from_secs(30), requests.recv())
                .await
                .expect("the uncovered scope sent a describe")
                .unwrap();
            let expected = scope_describe::stamp_key(&stamp(&key).unwrap());
            assert_eq!(scope_describe::stamp_key(&request), expected);
            // The scope wasn't covered when its describe left, but the watch
            // owns cleanup by the time the daemon's reply arrives.
            watch.send_replace(Coverage {
                keys: [expected].into_iter().collect(),
                all: true,
            });
            answer.send(reply(ScopeStatus::Ended, true)).unwrap();
        },
    );
    assert_eq!(stats.described, 1);
    let conn = db.lock().unwrap();
    assert_eq!(
        ledger::get(&conn, &call).unwrap().unwrap().state,
        ledger::State::Prepared
    );
    assert!(!store::scope_ended(&conn, &key).unwrap());
    assert_eq!(store::list(&conn, &key).unwrap().len(), 1);
}

#[tokio::test]
async fn saved_grant_sweep_older_epoch_is_covered_and_watch_loss_restores_polling() {
    use aft_subc::testing::scope_watch::Coverage;
    let (dir, db) = fixture();
    let key = save(&db, dir.path(), "retained", 1);
    let mut newer = stamp(&key).unwrap();
    newer.scope_epoch = 9;
    let covered = Coverage {
        keys: [scope_describe::stamp_key(&newer)].into_iter().collect(),
        all: false,
    };
    let stats = tick_unwatched(
        db.clone(),
        &mut None,
        |_| async { panic!("a watched ref must not be described for an older grant epoch") },
        |stamp| covered.covers_grant_reference(stamp),
    )
    .await;
    assert_eq!(stats.described, 0);
    assert_eq!(store::list(&db.lock().unwrap(), &key).unwrap().len(), 1);
    let stats = tick_unwatched(
        db.clone(),
        &mut None,
        |_| std::future::ready(Ok(reply(ScopeStatus::Ended, true))),
        |stamp| Coverage::default().covers_grant_reference(stamp),
    )
    .await;
    assert_eq!(stats.described, 1);
    assert_eq!(stats.deleted_grants, 1);
    assert!(store::scope_ended(&db.lock().unwrap(), &key).unwrap());
}

#[tokio::test]
async fn saved_grant_sweep_live_table_shape_describe_counts() {
    use aft_subc::testing::scope_watch::Coverage;
    use std::sync::atomic::{AtomicUsize, Ordering};
    let (dir, db) = fixture();
    let mut covered = Coverage::default();
    for (index, count) in [3, 4, 1, 1, 1].into_iter().enumerate() {
        for grant in 0..count {
            let key = save(
                &db,
                &dir.path().join(format!("{index}-{grant}")),
                &format!("scope-{index}"),
                1,
            );
            covered
                .keys
                .insert(scope_describe::stamp_key(&stamp(&key).unwrap()));
        }
    }
    assert_eq!(listed(&db)["grants"].as_array().unwrap().len(), 10);
    for (coverage, expected) in [
        (covered, vec![0, 0, 0]),
        (Coverage::default(), vec![4, 1, 0]),
    ] {
        let calls = AtomicUsize::new(0);
        let mut cursor = None;
        let mut per_tick = Vec::new();
        loop {
            let before = calls.load(Ordering::Relaxed);
            tick_unwatched(
                db.clone(),
                &mut cursor,
                |_| {
                    calls.fetch_add(1, Ordering::Relaxed);
                    std::future::ready(Ok(reply(ScopeStatus::Live, true)))
                },
                |stamp| coverage.covers_grant_reference(stamp),
            )
            .await;
            per_tick.push(calls.load(Ordering::Relaxed) - before);
            if cursor.is_none() {
                break;
            }
        }
        assert_eq!(per_tick, expected);
    }
}

#[tokio::test]
async fn saved_grant_sweep_only_deletes_definite_ends() {
    let (dir, db) = fixture();
    for (name, expected_end) in [
        ("ended", true),
        ("synced", true),
        ("unsynced", false),
        ("error", false),
        ("timeout", false),
        ("live", false),
        ("unknown", false),
    ] {
        let key = save(&db, &dir.path().join(name), name, 1);
        let stats = tick(db.clone(), &mut None, |_| async {
            match name {
                "ended" => Ok(reply(ScopeStatus::Ended, false)),
                "synced" => Ok(reply(ScopeStatus::NotLive, true)),
                "unsynced" => Ok(reply(ScopeStatus::NotLive, false)),
                "error" => Err(readiness::ControlError::ConnectionClosed),
                "timeout" => Err(readiness::ControlError::Timeout),
                "unknown" => Ok(ModuleControlResponseToModule::CatalogUpdate {}),
                _ => Ok(reply(ScopeStatus::Live, true)),
            }
        })
        .await;
        assert_eq!(stats.described, 1);
        assert_eq!(stats.deleted_grants, u64::from(expected_end));
        let conn = db.lock().unwrap();
        assert_eq!(
            store::scope_ended(&conn, &key).unwrap(),
            expected_end,
            "{name}"
        );
        assert_eq!(
            store::list(&conn, &key).unwrap().is_empty(),
            expected_end,
            "{name}"
        );
        if !expected_end {
            // Grants are stored in policy form (on Windows the temp folder's
            // spelling differs), and the sweep must start from an empty table
            // each round so it describes exactly one scope.
            let stored = aft_base::policy_path::policy_path(&dir.path().join(name));
            assert_eq!(store::revoke(&conn, &key, &stored).unwrap(), 1, "{name}");
        }
        match name {
            "error" => assert_eq!(stats.errors, 1),
            "timeout" => assert_eq!(stats.timeouts, 1),
            "unsynced" | "unknown" => assert_eq!(stats.indeterminate, 1),
            "live" => assert_eq!(stats.live, 1),
            _ => assert_eq!(stats.ended, 1),
        }
    }
}

#[tokio::test]
async fn saved_grant_sweep_is_bounded_deduplicated_and_advances() {
    let (dir, db) = fixture();
    for epoch in 1..=2 {
        save(&db, &dir.path().join("same"), "a", epoch);
    }
    for name in ["b", "c", "d", "e", "f"] {
        save(&db, &dir.path().join(name), name, 1);
    }
    let calls = std::sync::atomic::AtomicUsize::new(0);
    let describe = |_| {
        calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        async { Ok(reply(ScopeStatus::Live, true)) }
    };
    let mut cursor = None;
    let first = tick(db.clone(), &mut cursor, &describe).await;
    assert_eq!(first.described, 3, "two epochs of a share one describe");
    assert!(calls.load(std::sync::atomic::Ordering::SeqCst) <= PER_TICK);
    let second = tick(db, &mut cursor, &describe).await;
    assert_eq!(second.described, 3);
    assert_eq!(
        cursor.unwrap().scope_ref,
        "f",
        "live early rows must not starve later scopes"
    );
}

#[tokio::test]
async fn saved_grant_sweep_slow_describe_does_not_block_permissions_call() {
    let (dir, db) = fixture();
    save(&db, &dir.path().join("live"), "live", 1);
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let worker = tokio::spawn({
        let db = db.clone();
        let entered = entered.clone();
        let release = release.clone();
        async move {
            tick(db, &mut None, |_| {
                let entered = entered.clone();
                let release = release.clone();
                async move {
                    entered.notify_one();
                    release.notified().await;
                    Ok(reply(ScopeStatus::Live, true))
                }
            })
            .await
        }
    });
    entered.notified().await;
    let reply = tokio::time::timeout(
        Duration::from_secs(30),
        tokio::task::spawn_blocking(move || listed(&db)),
    )
    .await
    .expect("permissions.list waited for a daemon describe")
    .unwrap();
    assert_eq!(reply["grants"].as_array().unwrap().len(), 1);
    release.notify_one();
    assert_eq!(worker.await.unwrap().live, 1);
}

#[tokio::test(start_paused = true)]
async fn saved_grant_sweep_deadline_and_database_failure_keep_grants() {
    let (dir, db) = fixture();
    let key = save(&db, &dir.path().join("kept"), "kept", 1);
    let timeout = tick(db.clone(), &mut None, |_| std::future::pending()).await;
    assert_eq!(timeout.timeouts, 1);
    assert_eq!(listed(&db)["grants"].as_array().unwrap().len(), 1);
    db.lock().unwrap().execute_batch("CREATE TRIGGER fail_grant_delete BEFORE DELETE ON access_grants BEGIN SELECT RAISE(ABORT,'injected'); END;").unwrap();
    let failed = tick(db.clone(), &mut None, |_| async {
        Ok(reply(ScopeStatus::Ended, true))
    })
    .await;
    assert_eq!(failed.database_errors, 1);
    assert!(
        !store::scope_ended(&db.lock().unwrap(), &key).unwrap(),
        "end and delete must roll back together"
    );
    assert_eq!(listed(&db)["grants"].as_array().unwrap().len(), 1);
    let metrics = DispatchPathMetrics::new();
    report(&metrics, timeout);
    report(&metrics, failed);
    let health = metrics
        .scope_descriptions
        .lock()
        .unwrap()
        .grant_sweep_health();
    assert_eq!(
        health["errors"], 2,
        "timeouts and database failures count as errors"
    );
    assert_eq!(health["scopes_checked"], 2);
    assert_eq!(health["cant_tell"], 0);
    // A confirmed end whose write failed is not counted as ended.
    assert_eq!(
        (&health["ended"], &health["deferred"], &health["live"]),
        (
            &serde_json::json!(0),
            &serde_json::json!(0),
            &serde_json::json!(0)
        )
    );
    assert!(health["last_pass_at_ms"].as_i64().unwrap() > 0);
    assert_eq!(health.as_object().unwrap().len(), 8);
}

#[cfg(unix)]
#[tokio::test]
async fn saved_grant_sweep_permissions_list_size_1650() {
    let (_dir, db) = fixture();
    {
        let conn = db.lock().unwrap();
        let tx = conn.unchecked_transaction().unwrap();
        for index in 0..1650 {
            let scope = index % 1073;
            let key = store::ScopeKey {
                owner: r#"{"kind":"reserved","module_id":"prefrontal-core"}"#.into(),
                scope_ref: format!("worker:{scope:04}"),
                epoch: 1,
            };
            store::register_scope(&tx, &key, None, &Config::default()).unwrap();
            store::register_worker(&tx, &key).unwrap();
            let path = format!("/Volumes/Lexar/targets/bg_{scope:016x}/ci-logs/{index:04}");
            store::insert(
                &tx,
                &key,
                &AccessGrant {
                    path: path.into(),
                    kind: GrantKind::Subtree,
                    operation: AccessOperation::Read,
                },
            )
            .unwrap();
        }
        tx.execute(
            "UPDATE access_grants SET granted_at_ms=1794234135000,source=NULL",
            [],
        )
        .unwrap();
        tx.commit().unwrap();
    }
    let before = listed(&db);
    assert_eq!(before["grants"].as_array().unwrap().len(), 1650);
    let mut legacy = before.clone();
    for row in legacy["grants"].as_array_mut().unwrap() {
        row.as_object_mut().unwrap().remove("source");
        row.as_object_mut().unwrap().remove("granted_at_bound");
    }
    let mut cursor = None;
    loop {
        let stats = tick(db.clone(), &mut cursor, |stamp| async move {
            let live = stamp.scope_ref[7..].parse::<usize>().unwrap() < 25;
            Ok(reply(
                if live {
                    ScopeStatus::Live
                } else {
                    ScopeStatus::Ended
                },
                true,
            ))
        })
        .await;
        assert!(stats.described <= PER_TICK as u64);
        assert_eq!(stats.database_errors, 0);
        if cursor.is_none() {
            break;
        }
    }
    let after = listed(&db);
    assert_eq!(after["grants"].as_array().unwrap().len(), 50);
    for row in after["grants"].as_array().unwrap() {
        assert!(row["granted_at_ms"].is_i64());
        assert_eq!(row["source"], "unknown");
        assert_eq!(row["granted_at_bound"], "at_or_before");
    }
    println!("permissions_list_size rows=1650 legacy_reply_bytes={} sourced_before_sweep_bytes={} remaining_rows=50 after_sweep_bytes={}", serde_json::to_vec(&legacy).unwrap().len(), serde_json::to_vec(&before).unwrap().len(), serde_json::to_vec(&after).unwrap().len());
}

/// The sweep finds a scope's ledger rows through `call_ledger::ledger_scope`,
/// while the live scope-end handler and admission use `subc::principal_id`. If
/// the two owner spellings drift apart, the sweep settles nothing for that
/// scope without any error, so pin them to each other.
#[test]
fn sweep_ledger_owner_matches_the_live_principal_id() {
    use subc_protocol::Principal;
    let principals = [
        Principal::Direct,
        Principal::Unverified,
        Principal::Reserved {
            module_id: "prefrontal".into(),
        },
        Principal::Reserved {
            module_id: "prefrontal-core".into(),
        },
        Principal::Reserved {
            module_id: "basal".into(),
        },
    ];
    for principal in principals {
        let key = store::ScopeKey {
            owner: store::owner_key(&principal),
            scope_ref: "scope".into(),
            epoch: 9,
        };
        let ledger = aft_engine::db::call_ledger::ledger_scope(&key)
            .unwrap_or_else(|| panic!("no ledger scope for {principal:?}"));
        assert_eq!(
            Some(ledger.owner),
            aft_subc::testing::principal_id(&Some(principal.clone())),
            "{principal:?}"
        );
        assert_eq!(
            (ledger.scope_ref.as_str(), ledger.scope_epoch),
            ("scope", 9)
        );
    }
}

/// Register a scope the way a bind does, with no saved grant, so only the
/// never-ended paging can reach it.
fn register(db: &Db, name: &str, epoch: u64) -> store::ScopeKey {
    let key = store::ScopeKey {
        owner: store::owner_key(&subc_protocol::Principal::Reserved {
            module_id: "prefrontal".into(),
        }),
        scope_ref: name.into(),
        epoch,
    };
    let conn = db.lock().unwrap();
    store::register_scope(&conn, &key, None, &Config::default()).unwrap();
    store::register_worker(&conn, &key).unwrap();
    key
}

fn protected(census: &[&store::ScopeKey], routed: &[&store::ScopeKey]) -> Protected {
    let keys = |keys: &[&store::ScopeKey]| -> Arc<HashSet<Key>> {
        Arc::new(
            keys.iter()
                .map(|key| scope_describe::stamp_key(&stamp(key).unwrap()))
                .collect(),
        )
    };
    let routed = keys(routed);
    Protected {
        census: Arc::new(Mutex::new(Some(keys(census)))),
        routed: Arc::new(move || routed.clone()),
        warm_up: Duration::ZERO,
        census_seen: Arc::default(),
    }
}

// A usable census with a scope other than the one the test is trying to end.
fn census_with_neighbor(key: &store::ScopeKey) -> Protected {
    let neighbor = store::ScopeKey {
        scope_ref: "census-neighbor".into(),
        ..key.clone()
    };
    protected(&[&neighbor], &[])
}

async fn unended_tick<F, Fut>(
    db: &Db,
    incarnation: &mut Option<String>,
    protected: &Protected,
    describe: F,
) -> Stats
where
    F: Fn(ScopeStamp) -> Fut,
    Fut: std::future::Future<
        Output = Result<ModuleControlResponseToModule, readiness::ControlError>,
    >,
{
    unended_tick_with_coverage(db, incarnation, protected, &Coverage::default(), describe).await
}

async fn unended_tick_with_coverage<F, Fut>(
    db: &Db,
    incarnation: &mut Option<String>,
    protected: &Protected,
    covered: &Coverage,
    describe: F,
) -> Stats
where
    F: Fn(ScopeStamp) -> Fut,
    Fut: std::future::Future<
        Output = Result<ModuleControlResponseToModule, readiness::ControlError>,
    >,
{
    tick_page(
        db.clone(),
        Paging::Unended,
        &mut None,
        PER_TICK,
        incarnation,
        describe,
        |stamp| protected.skips_unended(covered, stamp),
    )
    .await
}

fn agent_rows(db: &Db, key: &store::ScopeKey) -> i64 {
    db.lock()
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM access_scope_agents WHERE scope_ref=?1 AND epoch=?2",
            rusqlite::params![key.scope_ref, key.epoch.to_string()],
            |row| row.get(0),
        )
        .unwrap()
}

#[tokio::test]
async fn sweep_coverage_regression_unended_reaches_an_orphan_when_all_census_scopes_are_watched() {
    let (_dir, db) = fixture();
    let orphan = register(&db, "orphan", 1);
    let held = register(&db, "held", 1);
    let guard = protected(&[&held], &[]);
    let covered = Coverage {
        keys: [scope_describe::stamp_key(&stamp(&held).unwrap())]
            .into_iter()
            .collect(),
        all: true,
    };
    let stats = unended_tick_with_coverage(&db, &mut None, &guard, &covered, |stamp| {
        assert_eq!(stamp.scope_ref, "orphan");
        std::future::ready(Ok(reply(ScopeStatus::NotLive, true)))
    })
    .await;

    assert_eq!((stats.described, stats.ended), (1, 1));
    let conn = db.lock().unwrap();
    assert!(store::scope_ended(&conn, &orphan).unwrap());
    assert!(!store::scope_ended(&conn, &held).unwrap());
}

#[tokio::test]
async fn sweep_coverage_regression_unended_protects_every_scope_with_an_empty_census() {
    let (_dir, db) = fixture();
    let first = register(&db, "first", 1);
    let second = register(&db, "second", 2);
    let guard = protected(&[], &[]);
    // The census and watch coverage are published separately. Even before
    // coverage catches up, an empty census must protect every scope.
    let stats = unended_tick(&db, &mut None, &guard, |_| {
        std::future::ready(Ok(reply(ScopeStatus::NotLive, true)))
    })
    .await;

    assert_eq!((stats.described, stats.ended), (0, 0));
    assert!(!guard.ready());
    let conn = db.lock().unwrap();
    for key in [&first, &second] {
        assert!(!store::scope_ended(&conn, key).unwrap());
    }
}

#[tokio::test]
async fn unended_scope_sweep_ends_a_registered_scope_after_a_confirmed_describe() {
    for (status, synced) in [(ScopeStatus::Ended, false), (ScopeStatus::NotLive, true)] {
        let (_dir, db) = fixture();
        let key = register(&db, "worker", 1);
        let guard = census_with_neighbor(&key);
        let stats = unended_tick(&db, &mut None, &guard, |stamp| {
            assert_eq!(stamp.scope_ref, "worker");
            std::future::ready(Ok(reply(status, synced)))
        })
        .await;
        assert_eq!((stats.described, stats.ended), (1, 1));
        assert!(store::scope_ended(&db.lock().unwrap(), &key).unwrap());
        assert_eq!(agent_rows(&db, &key), 0);
        // The ended scope leaves the paging: the next pass describes nothing.
        let next = unended_tick(&db, &mut None, &guard, |_| async {
            panic!("an ended scope was described again")
        })
        .await;
        assert_eq!(next.described, 0);
    }
}

#[tokio::test]
async fn unended_scope_sweep_keeps_scopes_without_a_definite_end() {
    let (_dir, db) = fixture();
    for name in ["unsynced", "error", "timeout", "live", "unconfigured"] {
        let key = register(&db, name, 1);
        let stats = unended_tick(&db, &mut None, &census_with_neighbor(&key), |_| async {
            match name {
                "unsynced" => Ok(reply(ScopeStatus::NotLive, false)),
                "error" => Err(readiness::ControlError::ConnectionClosed),
                "timeout" => Err(readiness::ControlError::Timeout),
                "unconfigured" => Ok(ModuleControlResponseToModule::ScopeDescribe {
                    status: ScopeStatus::Ended,
                    scope_epoch: Some(1),
                    daemon_incarnation: "test".into(),
                    owner_synced: true,
                    owner_configured: false,
                    scope: None,
                }),
                _ => Ok(reply(ScopeStatus::Live, true)),
            }
        })
        .await;
        assert_eq!((stats.described, stats.ended), (1, 0), "{name}");
        assert!(
            !store::scope_ended(&db.lock().unwrap(), &key).unwrap(),
            "{name}"
        );
        assert_eq!(agent_rows(&db, &key), 1, "{name}");
        // Keep one unended scope at a time in the paging.
        db.lock()
            .unwrap()
            .execute("DELETE FROM access_scopes WHERE scope_ref=?1", [name])
            .unwrap();
    }
}

#[tokio::test]
async fn unended_scope_sweep_skips_routed_and_census_scopes() {
    let (_dir, db) = fixture();
    let routed = register(&db, "routed", 1);
    let held = register(&db, "held", 3);
    // A route or census entry protects every epoch of its scope reference.
    let live_route = store::ScopeKey {
        epoch: 2,
        ..routed.clone()
    };
    let guard = protected(&[&held], &[&live_route]);
    let stats = unended_tick(&db, &mut None, &guard, |stamp| async move {
        panic!("protected scope {} was described", stamp.scope_ref)
    })
    .await;
    assert_eq!(stats.described, 0);
    // Until the census has been read once, every scope is protected.
    let unread = Protected {
        census: Arc::default(),
        routed: Arc::new(|| Arc::new(HashSet::new())),
        warm_up: Duration::ZERO,
        census_seen: Arc::default(),
    };
    let stats = unended_tick(&db, &mut None, &unread, |_| async {
        panic!("described before the census was read")
    })
    .await;
    assert_eq!(stats.described, 0);
    let conn = db.lock().unwrap();
    for key in [&routed, &held] {
        assert!(!store::scope_ended(&conn, key).unwrap());
    }
}

#[tokio::test]
async fn unended_scope_sweep_skips_a_scope_a_route_takes_over_during_its_describe() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let (_dir, db) = fixture();
    let key = register(&db, "rebound", 1);
    let bound = Arc::new(AtomicBool::new(false));
    let guard = Protected {
        routed: {
            let bound = bound.clone();
            let routed: Arc<HashSet<Key>> = Arc::new(
                [scope_describe::stamp_key(&stamp(&key).unwrap())]
                    .into_iter()
                    .collect(),
            );
            Arc::new(move || {
                if bound.load(Ordering::SeqCst) {
                    routed.clone()
                } else {
                    Arc::default()
                }
            })
        },
        ..census_with_neighbor(&key)
    };
    let stats = unended_tick(&db, &mut None, &guard, |_| {
        bound.store(true, Ordering::SeqCst);
        std::future::ready(Ok(reply(ScopeStatus::Ended, true)))
    })
    .await;
    assert_eq!(stats.described, 1);
    assert!(!store::scope_ended(&db.lock().unwrap(), &key).unwrap());
}

#[tokio::test]
async fn unended_scope_sweep_ignores_answers_across_a_daemon_restart() {
    let (_dir, db) = fixture();
    let key = register(&db, "worker", 1);
    let answer = |incarnation: &'static str| {
        move |_| {
            std::future::ready(Ok(ModuleControlResponseToModule::ScopeDescribe {
                status: ScopeStatus::Ended,
                scope_epoch: Some(1),
                daemon_incarnation: incarnation.into(),
                owner_synced: true,
                owner_configured: true,
                scope: None,
            }))
        }
    };
    // The sweep last heard from incarnation "before"; the first answer from
    // another incarnation is not acted on.
    let mut seen = Some("before".to_string());
    let guard = census_with_neighbor(&key);
    let stats = unended_tick(&db, &mut seen, &guard, answer("after")).await;
    assert_eq!(
        (stats.described, stats.ended, stats.indeterminate),
        (1, 0, 1)
    );
    assert!(!store::scope_ended(&db.lock().unwrap(), &key).unwrap());
    assert_eq!(seen.as_deref(), Some("after"));
    // A later answer from the same incarnation ends the scope.
    let stats = unended_tick(&db, &mut seen, &guard, answer("after")).await;
    assert_eq!(stats.ended, 1);
    assert!(store::scope_ended(&db.lock().unwrap(), &key).unwrap());
}

#[tokio::test]
async fn unended_scope_sweep_leaves_scopes_with_saved_grants_to_the_grant_paging() {
    let (dir, db) = fixture();
    let saved = save(&db, dir.path(), "saved", 1);
    let registered = register(&db, "unended", 1);
    let conn = db.lock().unwrap();
    let (page, after) = store::unended_scope_batch(&conn, None, 1).unwrap();
    assert!(page.is_empty(), "the grant-bearing row consumes the page");
    assert_eq!(after.as_ref(), Some(&saved));
    let (page, _) = store::unended_scope_batch(&conn, after.as_ref(), 1).unwrap();
    assert_eq!(page, [registered]);
    assert_eq!(
        store::saved_scope_batch(&conn, None, PER_TICK).unwrap(),
        [saved]
    );
}

#[tokio::test]
async fn unended_scope_sweep_waits_out_the_warm_up_after_the_census_is_read() {
    let (_dir, db) = fixture();
    let key = register(&db, "worker", 1);
    let guard = census_with_neighbor(&key);
    // The production guard waits minutes after the census is first read.
    let production = Protected::new(guard.census, guard.routed);
    assert_eq!(production.warm_up, UNENDED_WARM_UP);
    assert!(UNENDED_WARM_UP >= Duration::from_secs(60));
    let stats = unended_tick(&db, &mut None, &production, |_| async {
        panic!("described during the warm-up")
    })
    .await;
    assert_eq!(stats.described, 0);
    assert!(!production.ready());

    // A short warm-up shows the paging starts once it has passed.
    let short = Protected {
        warm_up: Duration::from_millis(200),
        census_seen: Arc::default(),
        ..production.clone()
    };
    assert!(!short.ready(), "the census was only just seen");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(short.ready());
    let stats = unended_tick(&db, &mut None, &short, |_| {
        std::future::ready(Ok(reply(ScopeStatus::Ended, true)))
    })
    .await;
    assert_eq!((stats.described, stats.ended), (1, 1));
    assert!(store::scope_ended(&db.lock().unwrap(), &key).unwrap());
}

/// Test runtimes with paused time jump their clock forward whenever every
/// task waits. The warm-up uses `std::time::Instant`, not tokio's clock, so
/// such a fixture running the scope worker still never reaches the
/// never-ended paging.
#[tokio::test(start_paused = true)]
async fn unended_scope_sweep_warm_up_ignores_paused_test_time() {
    let (_dir, db) = fixture();
    let key = register(&db, "worker", 1);
    let guard = census_with_neighbor(&key);
    let guard = Protected::new(guard.census, guard.routed);
    assert!(!guard.ready());
    tokio::time::sleep(UNENDED_WARM_UP * 2).await;
    assert!(!guard.ready());
}

#[tokio::test]
async fn unended_scope_sweep_defers_an_end_while_another_writer_holds_the_database() {
    let (dir, db) = fixture();
    let key = register(&db, "worker", 1);
    let guard = census_with_neighbor(&key);
    let ended = |_| std::future::ready(Ok(reply(ScopeStatus::Ended, true)));
    // Another process holds the write lock. Waiting for it would hold the
    // connection mutex through the steady busy wait, so the end is deferred.
    let foreign = rusqlite::Connection::open(dir.path().join("aft.db")).unwrap();
    foreign.execute_batch("BEGIN IMMEDIATE").unwrap();
    let stats = unended_tick(&db, &mut None, &guard, ended).await;
    // The describe confirmed the end, but nothing was ended yet.
    assert_eq!(
        (stats.ended, stats.deferred, stats.database_errors),
        (0, 1, 0)
    );
    assert!(!store::scope_ended(&db.lock().unwrap(), &key).unwrap());
    assert_eq!(agent_rows(&db, &key), 1);
    // Health shows the deferral, so one that never clears is visible.
    let metrics = DispatchPathMetrics::new();
    report(&metrics, stats);
    let health = metrics
        .scope_descriptions
        .lock()
        .unwrap()
        .grant_sweep_health();
    assert_eq!(
        (&health["ended"], &health["deferred"]),
        (&0.into(), &1.into())
    );
    // A later pass ends it once the write lock is free.
    foreign.execute_batch("COMMIT").unwrap();
    let stats = unended_tick(&db, &mut None, &guard, ended).await;
    assert_eq!((stats.ended, stats.deferred), (1, 0));
    assert!(store::scope_ended(&db.lock().unwrap(), &key).unwrap());
    assert_eq!(agent_rows(&db, &key), 0);
}

#[test]
fn unended_paging_slows_after_a_cycle_that_ends_nothing() {
    let start = std::time::Instant::now();
    let at = |secs: u64| start + Duration::from_secs(secs);
    let mut pace = UnendedPace::default();
    // Full speed until a cycle completes.
    assert!(pace.due(None, at(0)));
    pace.after_page(0, false, None, at(0));
    assert!(!pace.is_slow() && pace.due(None, at(5)));
    // The cycle wrapped and ended nothing: one page per idle interval.
    pace.after_page(0, true, Some(7), at(5));
    assert!(pace.is_slow());
    assert!(!pace.due(Some(7), at(10)));
    assert!(!pace.due(None, at(64)));
    assert!(pace.due(Some(7), at(65)));
    pace.after_page(0, false, Some(7), at(65));
    assert!(
        !pace.due(Some(7), at(70)),
        "the slow page restarts the interval"
    );
    // A new registration restores full speed at once.
    assert!(pace.due(Some(8), at(70)));
    assert!(!pace.is_slow());

    // A cycle in which a page ended (or deferred) a scope keeps full speed,
    // and one found while slow restores it at the end of that cycle.
    pace.after_page(1, false, None, at(75));
    pace.after_page(0, true, Some(8), at(80));
    assert!(!pace.is_slow());
    pace.after_page(0, true, Some(8), at(85));
    assert!(pace.is_slow());
    assert!(pace.due(Some(8), at(145)));
    pace.after_page(1, false, Some(8), at(145));
    assert!(pace.is_slow(), "slow until the cycle completes");
    pace.after_page(0, true, Some(8), at(205));
    assert!(!pace.is_slow());
}

#[test]
fn registration_mark_changes_only_for_a_new_scope_row() {
    let (_dir, db) = fixture();
    let mark = || store::scope_registration_mark(&db.lock().unwrap()).unwrap();
    let empty = mark();
    let key = register(&db, "worker", 1);
    let registered = mark();
    assert_ne!(registered, empty);
    // A bind registers the same scope again: no new row.
    store::register_scope(&db.lock().unwrap(), &key, None, &Config::default()).unwrap();
    assert_eq!(mark(), registered);
    register(&db, "worker", 2);
    assert_ne!(mark(), registered);
}
