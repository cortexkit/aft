use super::*;

fn snapshot_findings(cache: &HealthRollupCache) -> Vec<Value> {
    serde_json::to_value(cache.findings(1_000_000))
        .unwrap()
        .as_array()
        .unwrap()
        .iter()
        .filter(|finding| finding["check"] == "health_snapshot")
        .cloned()
        .collect()
}

fn meaning_test_route(root: &ProjectRootId, kind: &str) -> crate::subc::RouteIdentity {
    use crate::subc::test_support::route_identity_with_harness;
    use crate::subc::BindTrust;

    let mut route = route_identity_with_harness(root, kind, BindTrust::FirstParty, "runner");
    Arc::get_mut(&mut route.0).unwrap().scope = Some(
        serde_json::from_value(json!({
            "owner": { "kind": "reserved", "module_id": "prefrontal-core" },
            "ref": kind, "scope_epoch": 1, "kind": kind, "owner_authorized": true,
        }))
        .unwrap(),
    );
    route
}

#[test]
fn index_plane_outage_degrades_health_and_recovers() {
    use crate::context::SemanticIndexStatus;
    use crate::subc::route_key;
    use crate::subc::test_support::{test_ctx, test_root};

    let cache = HealthRollupCache::new();
    let executor = Executor::new();
    let app = App::default_shared();
    let metrics = DispatchPathMetrics::new();
    let (_dir, root) = test_root("semantic-outage-rollup");
    let ctx = test_ctx();
    ctx.update_config(|config| {
        config.indexes.semantic = true;
        config.indexes.trigram = false;
        config.indexes.callgraph = false;
    });
    assert!(executor.register_actor(root.clone(), Arc::clone(&ctx)));
    let mut routes = HashMap::new();
    let mut channels = HashMap::new();
    install_route(
        &executor,
        &app.route_delivery_sessions,
        &mut routes,
        &mut channels,
        route_key(1, 1),
        meaning_test_route(&root, "head"),
        &root,
        &metrics,
    );

    let check = |at_ms| {
        cache.clock_ms.store(at_ms, Ordering::Relaxed);
        cache.refresh_for_test(&executor, &app);
        let health = build_health_report(&cache, &executor, &HashMap::new(), &metrics, &app);
        let findings = serde_json::to_value(cache.findings(10_000_000 + at_ms)).unwrap();
        let outages = findings
            .as_array()
            .unwrap()
            .iter()
            .filter(|finding| finding["check"] == "index_plane_outage")
            .cloned()
            .collect::<Vec<_>>();
        (health, outages)
    };
    let start = 300;
    let hour = 3_600_000;
    let (health, outages) = check(start);
    assert_eq!(health.status, HealthStatus::Ok);
    assert_eq!(
        health.metrics.unwrap()["index_plane_counts"]["semantic_index"]["off"],
        1
    );
    let (health, outages_at_hour) = check(start + hour);
    assert_eq!(health.status, HealthStatus::Ok);
    assert!(outages.is_empty() && outages_at_hour.is_empty());

    let (health, outages) = check(start + hour + 1);
    let summary = "Meaning search has not been ready on any open project for over an hour (most common reason: runtime_not_observed).";
    assert_eq!(health.status, HealthStatus::Degraded);
    assert_eq!(health.detail.as_deref(), Some(summary));
    assert_eq!(outages.len(), 1, "{outages:?}");
    assert_eq!(outages[0]["key"], "semantic");
    assert_eq!(outages[0]["severity"], "error");
    assert_eq!(outages[0]["first_seen_ms"], 10_000_000 + start);
    assert_eq!(outages[0]["summary"], summary);
    assert_eq!(
        outages[0]["hint"],
        "See index_plane_counts in AFT's health report, and each project's index details."
    );
    assert_eq!(
        outages[0]["samples"],
        json!([{ "reason":"runtime_not_observed", "roots":1 }])
    );

    *ctx.semantic_index_status().write().unwrap() = SemanticIndexStatus::ready();
    let (health, outages) = check(start + hour + 2);
    assert_eq!(health.status, HealthStatus::Ok);
    assert_eq!(
        health.metrics.unwrap()["index_plane_counts"]["semantic_index"]["ready"],
        1
    );
    assert!(outages.is_empty());
    clear_installed_routes(&mut routes);
}

#[test]
fn index_plane_outage_ignores_worker_with_default_meaning_status() {
    use crate::subc::route_key;
    use crate::subc::test_support::{test_ctx, test_root};

    let cache = HealthRollupCache::new();
    let executor = Executor::new();
    let app = App::default_shared();
    let metrics = DispatchPathMetrics::new();
    let (_dir, root) = test_root("semantic-worker-default-status");
    let ctx = test_ctx();
    ctx.update_config(|config| {
        config.indexes.semantic = true;
        config.indexes.trigram = false;
        config.indexes.callgraph = false;
    });
    assert!(executor.register_actor(root.clone(), ctx));

    let worker = route_key(1, 1);
    let mut routes = HashMap::new();
    let mut channels = HashMap::new();
    install_route(
        &executor,
        &app.route_delivery_sessions,
        &mut routes,
        &mut channels,
        worker,
        meaning_test_route(&root, "worker"),
        &root,
        &metrics,
    );

    for at_ms in [0, 3_600_001] {
        cache.clock_ms.store(at_ms, Ordering::Relaxed);
        cache.refresh_for_test(&executor, &app);
        let rollup = cache.published_snapshot();
        assert_eq!(
            rollup.metrics["roots"][0]["semantic_index"]["status"],
            "disabled"
        );
        assert_eq!(
            rollup.metrics["index_plane_counts"]["semantic_index"]["off"],
            1
        );
        assert_eq!(rollup.status, HealthStatus::Ok);
        let findings = json!(cache.findings(10_000_000 + at_ms));
        assert!(
            findings
                .as_array()
                .unwrap()
                .iter()
                .all(|finding| finding["check"] != "index_plane_outage"),
            "{findings}"
        );
    }
    assert!(routes.contains_key(&worker));
    assert!(channels[&root].contains(&worker));
}

#[test]
fn index_plane_outage_not_opened_requires_an_installed_meaning_opener() {
    use crate::context::SemanticIndexStatus;
    use crate::subc::route_key;
    use crate::subc::test_support::{test_ctx, test_root};

    let cache = HealthRollupCache::new();
    let executor = Executor::new();
    let app = App::default_shared();
    let metrics = DispatchPathMetrics::new();
    let (_dir, root) = test_root("semantic-not-opened-rollup");
    let ctx = test_ctx();
    ctx.update_config(|config| {
        config.indexes.semantic = true;
        config.indexes.trigram = false;
        config.indexes.callgraph = false;
    });
    *ctx.semantic_index_status().write().unwrap() =
        SemanticIndexStatus::Failed(crate::semantic_admission::NOT_OPENED_STATUS.to_owned());
    assert!(executor.register_actor(root.clone(), Arc::clone(&ctx)));

    let mut routes = HashMap::new();
    let mut channels = HashMap::new();
    let mut install = |channel, kind| {
        install_route(
            &executor,
            &app.route_delivery_sessions,
            &mut routes,
            &mut channels,
            channel,
            meaning_test_route(&root, kind),
            &root,
            &metrics,
        );
    };
    let observe = |at_ms| {
        cache.clock_ms.store(at_ms, Ordering::Relaxed);
        cache.refresh_for_test(&executor, &app);
        let rollup = cache.published_snapshot();
        assert_eq!(
            rollup.metrics["index_plane_counts"]["semantic_index"]["off"],
            1
        );
        let findings = json!(cache.findings(10_000_000 + at_ms));
        let outage = findings
            .as_array()
            .unwrap()
            .iter()
            .find(|finding| {
                finding["check"] == "index_plane_outage" && finding["key"] == "semantic"
            })
            .cloned();
        (rollup.status, outage)
    };
    let hour = 3_600_000;
    install(route_key(1, 1), "worker");
    assert_eq!(observe(0), (HealthStatus::Ok, None));
    assert_eq!(observe(hour + 1), (HealthStatus::Ok, None));

    let head = route_key(2, 1);
    install(head, "head");
    let head_started = hour + 2;
    assert_eq!(observe(head_started), (HealthStatus::Ok, None));
    assert_eq!(observe(head_started + hour), (HealthStatus::Ok, None));
    let (status, outage) = observe(head_started + hour + 1);
    assert_eq!(status, HealthStatus::Degraded);
    assert_eq!(
        outage.unwrap()["samples"],
        json!([{ "reason": "not_opened", "roots": 1 }])
    );

    remove_route_channel(&mut routes, &mut channels, head).unwrap();
    assert_eq!(observe(head_started + hour + 2), (HealthStatus::Ok, None));
    assert_eq!(routes.len(), 1);
}

#[test]
fn diagnostics_findings_keep_last_snapshot_through_idle_interval_and_assembly() {
    let cache = HealthRollupCache::new();
    let executor = Executor::new();
    let app = App::default_shared();
    let (wake_tx, wake_rx) = std::sync::mpsc::sync_channel(1);
    *cache.census_wake.lock().unwrap() = Some(wake_tx);

    let published_at = 1_000;
    cache.clock_ms.store(published_at, Ordering::Relaxed);
    cache.refresh_for_test(&executor, &app);
    let next_start = published_at + duration_millis_u64(BACKGROUND_INTERVAL);
    cache.clock_ms.store(next_start, Ordering::Relaxed);
    let building = build_health_diagnostic_rollup_from_actors(&cache, &executor, &app, vec![]);

    // The worker waits a full interval before building the next rollup.
    // Until it swaps in that rollup, readers still get the last publication.
    let latest_healthy = next_start + 5_000;
    cache.clock_ms.store(latest_healthy, Ordering::Relaxed);
    let findings = snapshot_findings(&cache);
    assert!(findings.is_empty(), "{findings:?}");
    assert_eq!(cache.refresh_count_for_test(), 1);

    // If assembly outlasts the idle interval plus five seconds, the old
    // publication is no longer fresh evidence.
    cache.clock_ms.store(latest_healthy + 1, Ordering::Relaxed);
    let findings = snapshot_findings(&cache);
    assert_eq!(findings.len(), 1);
    assert_eq!(findings[0]["severity"], "error");
    assert_eq!(
        findings[0]["samples"][0]["reason"],
        "snapshot_older_than_30s_or_unmeasured"
    );
    assert_eq!(
        wake_rx.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Empty)
    );
    assert!(!cache.health_requested.load(Ordering::Acquire));

    cache.publish(Some(building));
    assert!(snapshot_findings(&cache).is_empty());
}

#[test]
fn diagnostics_findings_use_fresh_evidence_after_a_contended_refresh() {
    let cache = HealthRollupCache::new();
    let executor = Executor::new();
    let app = App::default_shared();
    cache.clock_ms.store(0, Ordering::Relaxed);
    cache.refresh_for_test(&executor, &app);

    let interval_ms = duration_millis_u64(BACKGROUND_INTERVAL);
    cache.clock_ms.store(interval_ms, Ordering::Relaxed);
    executor.hold_state_lock_for_test(|| {
        assert!(!cache.refresh(&executor, &app));
    });
    let (published, age) = cache.snapshot();
    assert!(cache.census_contended(&published));
    assert_eq!(age, Some(interval_ms));
    let findings = snapshot_findings(&cache);
    assert!(findings.is_empty(), "{findings:?}");

    // Further missed refreshes must not update the last success's age.
    cache.clock_ms.store(interval_ms + 5_001, Ordering::Relaxed);
    executor.hold_state_lock_for_test(|| {
        assert!(!cache.refresh(&executor, &app));
    });
    let findings = snapshot_findings(&cache);
    assert_eq!(findings.len(), 1);
    assert_eq!(findings[0]["severity"], "error");
    assert_eq!(
        findings[0]["samples"][0]["reason"],
        "snapshot_older_than_30s_or_unmeasured"
    );
}

#[test]
fn diagnostics_findings_can_read_last_publication_after_lock_poisoning() {
    let cache = HealthRollupCache::new();
    cache.clock_ms.store(0, Ordering::Relaxed);
    cache.refresh_for_test(&Executor::new(), &App::default_shared());
    std::thread::scope(|scope| {
        assert!(scope
            .spawn(|| {
                let _held = cache.snapshot.write().unwrap();
                panic!("simulate a publication interrupted while holding the pointer lock");
            })
            .join()
            .is_err());
    });
    let findings = snapshot_findings(&cache);
    assert!(findings.is_empty(), "{findings:?}");
}

#[cfg(target_os = "linux")]
#[test]
fn diagnostics_findings_ignore_expired_allocator_in_fresh_idle_rollups() {
    let cache = HealthRollupCache::new();
    let executor = Executor::new();
    let app = App::default_shared();
    cache.clock_ms.store(0, Ordering::Relaxed);
    cache.allocator_walk_ms_for_test.store(0, Ordering::Relaxed);
    cache.request_census();
    cache.refresh_for_test(&executor, &app);
    let walks = crate::memory::allocator_snapshot_calls_for_test();

    let interval_ms = duration_millis_u64(BACKGROUND_INTERVAL);
    let first_past_reuse = (300_000 / interval_ms + 1) * interval_ms;
    for now in [first_past_reuse, first_past_reuse + interval_ms] {
        cache.clock_ms.store(now, Ordering::Relaxed);
        cache.refresh_for_test(&executor, &app);
        let (rollup, age) = cache.snapshot();
        assert_eq!(age, Some(0));
        assert!(rollup.metrics["memory"]["allocator_observation_age_ms"]
            .as_u64()
            .is_some_and(|age| age >= now));
        assert!(cache.allocator_breakdown_due());
        let findings = snapshot_findings(&cache);
        assert!(findings.is_empty(), "{findings:?}");
    }
    assert_eq!(crate::memory::allocator_snapshot_calls_for_test(), walks);
}

#[test]
fn search_by_meaning_being_off_is_healthy_and_says_why() {
    use crate::context::SemanticIndexStatus;
    use crate::data_layer::status::MeaningOff;
    use crate::subc::route_key;
    use crate::subc::test_support::{test_ctx, test_root};

    let cache = HealthRollupCache::new();
    let executor = Executor::new();
    let app = App::default_shared();
    let metrics = DispatchPathMetrics::new();
    let (_dir, root) = test_root("meaning-off-rollup");
    let ctx = test_ctx();
    ctx.update_config(|config| {
        config.indexes.semantic = true;
        config.indexes.trigram = false;
        config.indexes.callgraph = false;
    });
    assert!(executor.register_actor(root.clone(), Arc::clone(&ctx)));
    let mut routes = HashMap::new();
    let mut channels = HashMap::new();
    install_route(
        &executor,
        &app.route_delivery_sessions,
        &mut routes,
        &mut channels,
        route_key(1, 1),
        meaning_test_route(&root, "head"),
        &root,
        &metrics,
    );
    let check = |status, at_ms| {
        *ctx.semantic_index_status().write().unwrap() = status;
        cache.clock_ms.store(at_ms, Ordering::Relaxed);
        cache.refresh_for_test(&executor, &app);
        // A probe never waits for the scheduler. If it meets a worker that
        // holds it, the report says so in the same sentence; ask again.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            let health = build_health_report(&cache, &executor, &HashMap::new(), &metrics, &app);
            let busy = health
                .detail
                .as_deref()
                .is_some_and(|detail| detail.contains("without contention"));
            if !busy || std::time::Instant::now() >= deadline {
                break health;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    };
    let hour = 3_600_000;
    let mut now = 0;
    for (off, reason) in [
        (
            MeaningOff::NoModel,
            "No model yet. Download it with `ck synapse models download qwen3-embedding-0.6b` (1.2 GB).",
        ),
        (
            MeaningOff::UnusableGraphics,
            "The Local AI Engine can't use this computer's graphics.",
        ),
        (
            MeaningOff::EngineNotInstalled,
            "The Local AI Engine isn't installed. Add it with `ck setup synapse`.",
        ),
    ] {
        for _ in 0..2 {
            now += hour + 1;
            let health = check(SemanticIndexStatus::Off(off), now);
            assert_eq!(health.status, HealthStatus::Ok);
            assert_eq!(
                health.detail,
                Some(format!("Search by meaning: off. {reason}"))
            );
            let metrics = health.metrics.unwrap();
            assert_eq!(metrics["search_by_meaning"], format!("off. {reason}"));
            assert_eq!(metrics["index_plane_counts"]["semantic_index"]["off"], 1);
        }
    }

    let fault = || SemanticIndexStatus::Failed("the engine refused the model".into());
    assert_eq!(check(fault(), now).status, HealthStatus::Ok);
    let health = check(fault(), now + hour + 1);
    assert_eq!(health.status, HealthStatus::Degraded);
    assert!(
        health
            .detail
            .as_deref()
            .unwrap()
            .contains("semantic_build_failed"),
        "{:?}",
        health.detail
    );
    assert!(health.metrics.unwrap().get("search_by_meaning").is_none());
    clear_installed_routes(&mut routes);
}
