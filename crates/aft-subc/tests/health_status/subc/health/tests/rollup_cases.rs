#[test]
fn health_names_future_bash_tasks_without_global_shell_degradation() {
    let (dir, root) = test_root("health-task-refusal");
    let storage = dir.path().join("storage");
    let ctx = Arc::new(crate::test_context(
        Box::new(crate::parser::TreeSitterProvider::new()),
        crate::config::Config {
            storage_dir: Some(storage.clone()),
            project_root: Some(root.as_path().into()),
            ..crate::config::Config::default()
        },
    ));
    let harness_storage = storage.join("opencode");
    let task = crate::bash_background::persistence::create_task_layout(
        &harness_storage,
        "session",
        "bash-0000000000000001",
    )
    .unwrap();
    std::fs::write(
        &task.paths.json,
        serde_json::to_vec(
            &json!({"schema_version": crate::bash_background::persistence::SCHEMA_VERSION + 1}),
        )
        .unwrap(),
    )
    .unwrap();
    ctx.bash_background()
        .maybe_gc_persisted(&harness_storage)
        .unwrap();
    let executor = Executor::new();
    assert!(executor.register_actor(root, Arc::clone(&ctx)));
    let cache = HealthRollupCache::new();
    let app = crate::test_app();
    let report = refresh_until_root_count(&cache, &executor, &app, 1);
    let metrics = report.metrics.unwrap();
    let refusals = metrics["bash_task_refusals"].as_array().unwrap();
    assert_eq!(refusals.len(), 1);
    assert_eq!(refusals[0]["path"], task.paths.json.display().to_string());
    assert_eq!(refusals[0]["code"], crate::persisted_format::CODE);
    assert_eq!(report.status, HealthStatus::Ok);
    std::fs::remove_dir_all(&task.paths.session_dir).unwrap();
    ctx.bash_background()
        .maybe_gc_persisted(&harness_storage)
        .unwrap();
    let report = refresh_until_root_count(&cache, &executor, &app, 1);
    assert!(report.metrics.unwrap()["bash_task_refusals"]
        .as_array()
        .unwrap()
        .is_empty());
}

#[test]
fn health_unavailable_rollup_reports_degraded_status_and_reason() {
    let executor = Executor::new();
    let cache = HealthRollupCache::new();
    let app = crate::test_app();
    let metrics = DispatchPathMetrics::new();
    let report = build_health_report(&cache, &executor, &HashMap::new(), &metrics, &app);
    assert_eq!(report.status, HealthStatus::Degraded);
    assert_eq!(report.summary.as_deref(), Some("Agent Foundational Toolkit works, but its first health check isn't ready. Look again in a few minutes."));
    let detail = report.detail.unwrap();
    assert!(
        detail.contains("health diagnostic snapshot is being refreshed")
            || detail.contains(EXECUTOR_SCHEDULER_CONTENTION_DETAIL),
        "{detail}"
    );

    executor.hold_state_lock_for_test(|| {
        cache.refresh(&executor, &app);
    });
    let report = build_health_report(&cache, &executor, &HashMap::new(), &metrics, &app);
    assert_eq!(report.status, HealthStatus::Degraded);
    assert!(report
        .detail
        .unwrap()
        .contains(EXECUTOR_SCHEDULER_CONTENTION_DETAIL));
}

fn contended_health_fixture() -> (tempfile::TempDir, Executor, HealthRollupCache, Arc<App>) {
    let (dir, root) = test_root("health-contended-census");
    let ctx = Arc::new(crate::test_context(
        Box::new(crate::parser::TreeSitterProvider::new()),
        crate::config::Config {
            storage_dir: Some(dir.path().join("storage")),
            project_root: Some(root.as_path().into()),
            ..crate::config::Config::default()
        },
    ));
    let executor = Executor::new();
    assert!(executor.register_actor(root, ctx));
    // Actor registration wakes the scheduler even with no jobs. Let that
    // wake finish before a test relies on an uncontended scheduler probe.
    let dispatch_loop = executor.dispatch_loop_liveness();
    let deadline = Instant::now() + Duration::from_secs(30);
    while dispatch_loop.has_pending_work() {
        assert!(
            Instant::now() < deadline,
            "the scheduler did not finish processing actor registration"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    let cache = HealthRollupCache::new();
    cache.clock_ms.store(1_000, Ordering::Relaxed);
    let app = crate::test_app();
    app.lsp_child_registry().track(std::process::id());
    cache.refresh_for_test(&executor, &app);
    assert_eq!(cache.snapshot().0.metrics["actor_count"], 1);
    (dir, executor, cache, app)
}

#[test]
fn health_contention_waits_for_three_refresh_intervals_and_recovers() {
    let (_dir, executor, cache, app) = contended_health_fixture();
    let good = cache.snapshot().0;
    assert_eq!(good.metrics["lsp_children"]["spawned"], 1);
    cache.clock_ms.store(1_300, Ordering::Relaxed);
    executor.hold_state_lock_for_test(|| {
        cache.refresh(&executor, &app);
    });

    let stale = cache.snapshot().0;
    // A failed refresh only marks the retained census stale. It must not
    // replace or copy the payload while holding the cache lock.
    assert!(
        Arc::ptr_eq(&good, &stale),
        "failed refresh copied the census"
    );
    assert_eq!(
        stale.metrics, good.metrics,
        "last measured census must survive"
    );
    assert_eq!(stale.memory_census, good.memory_census);
    let report = build_health_report(
        &cache,
        &executor,
        &HashMap::new(),
        &DispatchPathMetrics::new(),
        &app,
    );
    assert_eq!(report.status, HealthStatus::Ok);
    // Indexing that other tests run in this process can prefix the detail
    // ("<indexing>; <contention>"), so require the contention text, not
    // an exact detail.
    assert!(
        report
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains(EXECUTOR_SCHEDULER_CONTENTION_DETAIL)),
        "{:?}",
        report.detail
    );
    let metrics = report.metrics.unwrap();
    assert_eq!(metrics["generated_at_ms"], 1_000);
    assert_eq!(metrics["stale"], true);
    assert_eq!(metrics["stale_reason"], "executor_contended");
    assert_eq!(metrics["age_ms"], 300);
    assert_eq!(metrics["snapshot_age_ms"], 300);
    assert_eq!(metrics["runtime"]["spawned_lsp_children"], 1);

    let degraded_at_ms = 1_000 + SNAPSHOT_CONTENTION_DEGRADED_AFTER.as_millis() as u64;
    cache.clock_ms.store(degraded_at_ms - 1, Ordering::Relaxed);
    let report = build_health_report(
        &cache,
        &executor,
        &HashMap::new(),
        &DispatchPathMetrics::new(),
        &app,
    );
    assert_eq!(report.status, HealthStatus::Ok);

    cache.clock_ms.store(degraded_at_ms, Ordering::Relaxed);
    executor.hold_state_lock_for_test(|| {
        cache.refresh(&executor, &app);
    });
    let report = build_health_report(
        &cache,
        &executor,
        &HashMap::new(),
        &DispatchPathMetrics::new(),
        &app,
    );
    assert_eq!(report.status, HealthStatus::Degraded);
    assert!(report.summary.as_deref().is_some_and(|summary| summary.contains("too busy to check itself")));
    assert!(report
        .detail
        .as_deref()
        .is_some_and(|detail| detail.contains(EXECUTOR_SCHEDULER_CONTENTION_DETAIL)));
    let metrics = report.metrics.unwrap();
    assert_eq!(metrics["generated_at_ms"], 1_000);
    assert_eq!(metrics["stale"], true);
    assert_eq!(metrics["stale_reason"], "executor_contended");
    assert_eq!(metrics["age_ms"], degraded_at_ms - 1_000);

    let recovered_at_ms = degraded_at_ms + 1_000;
    cache.clock_ms.store(recovered_at_ms, Ordering::Relaxed);
    cache.refresh_for_test(&executor, &app);
    let report = build_health_report(
        &cache,
        &executor,
        &HashMap::new(),
        &DispatchPathMetrics::new(),
        &app,
    );
    assert_eq!(report.status, HealthStatus::Ok);
    let metrics = report.metrics.unwrap();
    assert_eq!(metrics["generated_at_ms"], recovered_at_ms);
    assert_eq!(metrics["stale"], false);
    assert_eq!(metrics["stale_reason"], Value::Null);
    assert_eq!(metrics["age_ms"], 0);
}

#[test]
fn health_findings_track_root_evidence_gaps_across_rollups_and_recovery() {
    let (_dir, executor, cache, app) = contended_health_fixture();
    let ctx = Arc::clone(&executor.actor_entries()[0].1);
    let rollup = |now_ms, busy| {
        cache.clock_ms.store(now_ms, Ordering::Relaxed);
        if busy {
            ctx.hold_health_snapshot_lock_for_test(|| cache.refresh_for_test(&executor, &app));
        } else {
            cache.refresh_for_test(&executor, &app);
        }
        serde_json::to_value(cache.findings(now_ms + 1_000_000))
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .filter(|finding| finding["check"] == "root_health")
            .cloned()
            .collect::<Vec<_>>()
    };

    let first = 2_000;
    let overdue = first + HEALTH_BUILD_STALL_MS;
    for now_ms in [first, overdue - 1] {
        let findings = rollup(now_ms, true);
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0]["key"], "unavailable/all_roots_unmeasured");
    }
    let findings = rollup(overdue, true);
    assert_eq!(findings.len(), 1);
    assert_eq!(findings[0]["severity"], "warn");
    assert_eq!(findings[0]["first_seen_ms"], first + 1_000_000);
    assert_eq!(
        findings[0]["samples"][0]["elapsed_ms"],
        HEALTH_BUILD_STALL_MS
    );

    assert!(rollup(overdue + 1, false).is_empty());
    let findings = rollup(overdue + 2, true);
    assert_eq!(findings.len(), 1);
    assert_eq!(findings[0]["key"], "unavailable/all_roots_unmeasured");
}

#[test]
fn health_reports_root_and_executor_contention_together() {
    let (_dir, executor, cache, app) = contended_health_fixture();
    let ctx = Arc::clone(&executor.actor_entries()[0].1);
    let dispatch = DispatchPathMetrics::new();
    let threshold_ms = SNAPSHOT_CONTENTION_DEGRADED_AFTER.as_millis() as u64;
    let both_details = format!(
        "1 root actor(s) could not be snapshotted without contention; {EXECUTOR_SCHEDULER_CONTENTION_DETAIL}"
    );

    for (now_ms, expected_status) in [
        (1_000 + threshold_ms - 1, HealthStatus::Ok),
        (1_000 + threshold_ms, HealthStatus::Degraded),
    ] {
        cache.clock_ms.store(now_ms, Ordering::Relaxed);
        ctx.hold_health_snapshot_lock_for_test(|| {
            cache.refresh_for_test(&executor, &app);
            let report = health_report_while_scheduler_locked(&executor, || {
                build_health_report(&cache, &executor, &HashMap::new(), &dispatch, &app)
            });
            assert_eq!(report.status, expected_status, "{report:?}");
            assert!(
                report
                    .detail
                    .as_deref()
                    .is_some_and(|detail| detail.contains(&both_details)),
                "{:?}",
                report.detail
            );
            let metrics = report.metrics.unwrap();
            assert_eq!(metrics["generated_at_ms"], now_ms);
            assert_eq!(metrics["stale_reason"], "executor_contended");
            assert_eq!(metrics["age_ms"], 0);
        });
    }
}

#[test]
fn root_actor_contention_waits_for_three_refresh_intervals_and_recovers() {
    let (_dir, executor, cache, app) = contended_health_fixture();
    let actors = executor.actor_entries();
    let ctx = Arc::clone(&actors[0].1);
    let dispatch = DispatchPathMetrics::new();
    let interval_ms = BACKGROUND_INTERVAL.as_millis() as u64;
    let threshold_ms = SNAPSHOT_CONTENTION_DEGRADED_AFTER.as_millis() as u64;
    assert_eq!(threshold_ms, 3 * interval_ms);
    let contention_detail = "1 root actor(s) could not be snapshotted without contention";
    let contended_report = |now_ms: u64| {
        cache.clock_ms.store(now_ms, Ordering::Relaxed);
        ctx.hold_health_snapshot_lock_for_test(|| {
            cache.refresh_for_test(&executor, &app);
        });
        build_health_report(&cache, &executor, &HashMap::new(), &dispatch, &app)
    };

    for now_ms in [1_000 + interval_ms, 1_000 + 2 * interval_ms] {
        let report = contended_report(now_ms);
        assert_eq!(report.status, HealthStatus::Ok, "{report:?}");
        assert!(
            report
                .detail
                .as_deref()
                .is_some_and(|detail| detail.contains(contention_detail)),
            "{:?}",
            report.detail
        );
        let metrics = report.metrics.unwrap();
        assert_eq!(metrics["generated_at_ms"], now_ms);
        assert_eq!(metrics["stale"], false);
        assert_eq!(metrics["stale_reason"], Value::Null);
        assert_eq!(metrics["age_ms"], 0);
    }

    let degraded_at_ms = 1_000 + threshold_ms;
    let report = contended_report(degraded_at_ms);
    assert_eq!(report.status, HealthStatus::Degraded);
    assert!(report
        .detail
        .as_deref()
        .is_some_and(|detail| detail.contains(contention_detail)));
    let metrics = report.metrics.unwrap();
    assert_eq!(metrics["stale"], false);
    assert_eq!(metrics["stale_reason"], Value::Null);

    let recovered_at_ms = degraded_at_ms + interval_ms;
    cache.clock_ms.store(recovered_at_ms, Ordering::Relaxed);
    cache.refresh_for_test(&executor, &app);
    let report = build_health_report(&cache, &executor, &HashMap::new(), &dispatch, &app);
    assert_eq!(report.status, HealthStatus::Ok);
    let metrics = report.metrics.unwrap();
    assert_eq!(metrics["generated_at_ms"], recovered_at_ms);
    assert_eq!(metrics["stale"], false);
    assert_eq!(metrics["stale_reason"], Value::Null);

    let report = contended_report(recovered_at_ms + interval_ms);
    assert_eq!(
        report.status,
        HealthStatus::Ok,
        "a new miss after recovery starts a new grace period"
    );
}

#[test]
fn health_contention_before_first_census_reports_unknown_metrics() {
    let executor = Executor::new();
    let cache = HealthRollupCache::new();
    cache.clock_ms.store(250, Ordering::Relaxed);
    let app = crate::test_app();
    executor.hold_state_lock_for_test(|| {
        cache.refresh(&executor, &app);
    });
    let report = build_health_report(
        &cache,
        &executor,
        &HashMap::new(),
        &DispatchPathMetrics::new(),
        &app,
    );
    assert_eq!(report.status, HealthStatus::Degraded);
    let metrics = report.metrics.unwrap();
    for key in [
        "actor_count",
        "root_count",
        "root_details_omitted",
        "warming_roots",
        "roots",
        "callgraph_repair_entries_60s_total",
        "callgraph_repair_roots_annotated",
        "callgraph_repair_roots_total",
        "callgraph_commits_60s_total",
        "callgraph_pages_or_bytes_written_60s_total",
        "lsp",
        "threads",
        "sqlite",
        "children",
        "fds",
        "generated_at_ms",
        "age_ms",
        "snapshot_age_ms",
    ] {
        assert_eq!(metrics.get(key), Some(&Value::Null), "unmeasured {key}");
    }
    assert_eq!(metrics["stale"], true);
    assert_eq!(metrics["stale_reason"], "executor_contended");
    assert_eq!(metrics["embedding_backend"]["available"], Value::Null);
    assert_eq!(metrics["runtime"]["spawned_lsp_children"], Value::Null);
    assert_eq!(
        metrics["runtime"]["lsp_children_with_deleted_cwd"],
        Value::Null
    );
    for key in [
        "allocator_slack_bytes",
        "roots",
        "roots_total",
        "rss_bytes",
        "total_attributed_bytes",
    ] {
        assert_eq!(
            metrics["memory"].get(key),
            Some(&Value::Null),
            "unmeasured memory.{key}"
        );
    }
    assert_eq!(cache.memory_census()["roots"], Value::Null);
}

#[test]
fn a_census_read_before_recovery_stays_stale_after_it() {
    let (_dir, executor, cache, app) = contended_health_fixture();
    executor.hold_state_lock_for_test(|| {
        cache.refresh(&executor, &app);
    });
    // A probe takes the stale census, then a refresh recovers before the
    // probe judges its freshness.
    let held = cache.snapshot().0;
    cache.refresh_for_test(&executor, &app);
    assert!(
        cache.census_contended(&held),
        "a census read before recovery was reported fresh after it"
    );
    assert!(!cache.census_contended(&cache.snapshot().0));
}

#[test]
fn health_contention_recovery_clears_staleness() {
    let (_dir, executor, cache, app) = contended_health_fixture();
    cache.clock_ms.store(1_300, Ordering::Relaxed);
    executor.hold_state_lock_for_test(|| {
        cache.refresh(&executor, &app);
    });
    cache.clock_ms.store(1_900, Ordering::Relaxed);
    cache.refresh_for_test(&executor, &app);
    let fresh = cache.snapshot().0;
    assert_eq!(fresh.status, HealthStatus::Ok);
    assert!(!cache.census_contended(&fresh));

    let report = || {
        build_health_report(
            &cache,
            &executor,
            &HashMap::new(),
            &DispatchPathMetrics::new(),
            &app,
        )
    };
    // A pending wake can make the live probe fail even with a fresh census.
    let (release, held) = crossbeam_channel::bounded(1);
    let holder = executor.hold_dispatch_loop_for_test(held);
    let liveness = executor.dispatch_loop_liveness();
    assert!(liveness.has_pending_work());
    let contended = report();
    assert_eq!(contended.status, HealthStatus::Ok);
    let metrics = contended.metrics.unwrap();
    assert_eq!(metrics["generated_at_ms"], 1_900);
    assert_eq!(metrics["stale_reason"], "executor_contended");
    drop(release);
    holder.join().unwrap();

    // Releasing the holder lets the wake run; it does not mean the
    // scheduler has finished taking the lock to process it.
    let deadline = Instant::now() + Duration::from_secs(15);
    while liveness.has_pending_work() {
        assert!(Instant::now() < deadline, "scheduler wake did not settle");
        std::thread::sleep(Duration::from_millis(1));
    }
    let report = report();
    assert_eq!(report.status, HealthStatus::Ok);
    let metrics = report.metrics.unwrap();
    assert_eq!(metrics["stale"], false);
    assert_eq!(metrics["stale_reason"], Value::Null);
    assert_eq!(metrics["generated_at_ms"], 1_900);
    assert_eq!(metrics["age_ms"], 0);
    assert_eq!(metrics["actor_count"], 1);
}

#[test]
fn health_contention_repeated_attempts_do_not_reset_age() {
    let (_dir, executor, cache, app) = contended_health_fixture();
    let dispatch = DispatchPathMetrics::new();
    for (now_ms, age_ms) in [(1_300, 300), (1_700, 700)] {
        cache.clock_ms.store(now_ms, Ordering::Relaxed);
        executor.hold_state_lock_for_test(|| {
            cache.refresh(&executor, &app);
        });
        let report = build_health_report(&cache, &executor, &HashMap::new(), &dispatch, &app);
        let metrics = report.metrics.unwrap();
        assert_eq!(metrics["age_ms"], age_ms);
        assert_eq!(metrics["generated_at_ms"], 1_000);
        assert_eq!(metrics["stale_reason"], "executor_contended");
    }
    cache.clock_ms.store(2_000, Ordering::Relaxed);
    let metrics = build_health_report(&cache, &executor, &HashMap::new(), &dispatch, &app)
        .metrics
        .unwrap();
    assert_eq!(
        metrics["age_ms"], 1_000,
        "age advances on reads, not only refreshes"
    );
}

#[test]
fn health_wait_retries_an_unavailable_rollup() {
    let (dir, root) = test_root("health-contended-rollup");
    let ctx = Arc::new(crate::test_context(
        Box::new(crate::parser::TreeSitterProvider::new()),
        crate::config::Config {
            storage_dir: Some(dir.path().join("storage")),
            project_root: Some(root.as_path().into()),
            ..crate::config::Config::default()
        },
    ));
    let executor = Executor::new();
    assert!(executor.register_actor(root, ctx));
    let cache = HealthRollupCache::new();
    let app = crate::test_app();
    let (locked_tx, locked_rx) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            executor.hold_state_lock_for_test(|| {
                locked_tx.send(()).unwrap();
                // Keep the first refresh unavailable regardless of scheduling
                // speed, then let the polling helper capture the actor.
                let deadline = Instant::now() + Duration::from_secs(30);
                while cache.refresh_count_for_test() == 0 {
                    assert!(Instant::now() < deadline, "health refresh never attempted");
                    std::thread::yield_now();
                }
            });
        });
        locked_rx.recv_timeout(Duration::from_secs(30)).unwrap();
        let report = refresh_until_root_count(&cache, &executor, &app, 1);
        assert_eq!(report.metrics.unwrap()["root_count"], 1);
        assert!(cache.refresh_count_for_test() >= 2);
    });
}

fn allocator_rollup(cache: &HealthRollupCache) -> HealthDiagnosticRollup {
    cache.request_census();
    build_health_diagnostic_rollup_from_actors(
        cache,
        &Executor::new(),
        &crate::test_app(),
        Vec::new(),
    )
}

#[test]
fn diagnostics_findings_200_roots_are_independent_of_report_trimming() {
    let cache = HealthRollupCache::new();
    cache.clock_ms.store(0, Ordering::Relaxed);
    let scan = |elapsed, budget| {
        with_root_scan_clock_for_test(elapsed, budget, || json!(cache.findings(1_000_000)))
    };
    let executor = Executor::new();
    let app = crate::test_app();
    let context = test_ctx();
    // Settled roots exercise optional-detail trimming; warming roots must
    // now retain their evidence before the byte budget is applied.
    context.update_config(|config| {
        config.indexes.trigram = false;
        config.indexes.semantic = false;
        config.indexes.callgraph = false;
        config.inspect.enabled = false;
    });
    let roots = (0..200)
        .map(|index| test_root(&format!("diagnostics-root-{index:03}")))
        .collect::<Vec<_>>();
    let actors = roots
        .iter()
        .map(|(_, root)| (root.clone(), Arc::clone(&context)))
        .collect();
    let mut rollup = build_health_diagnostic_rollup_from_actors(&cache, &executor, &app, actors);
    assert_eq!(
        rollup.findings_metrics["roots"].as_array().unwrap().len(),
        200
    );
    assert_eq!(
        rollup.metrics["root_details_omitted"],
        200 - HEALTH_ROOT_DETAIL_CAP
    );
    // Long cache paths also force the byte budget to omit cache entries.
    rollup.metrics["cache_unavailable"] = json!((0..200)
        .map(|index| {
            (
                format!("/cache/{index:03}/{}", "segment/".repeat(30)),
                json!("unavailable"),
            )
        })
        .collect::<serde_json::Map<_, _>>());
    cache.publish(Some(rollup));

    let report = build_health_report(
        &cache,
        &executor,
        &HashMap::new(),
        &DispatchPathMetrics::new(),
        &app,
    );
    let metrics = report.metrics.unwrap();
    assert!(metrics["root_details_omitted"].as_u64().unwrap() > 0);
    assert!(metrics["cache_unavailable_omitted"].as_u64().unwrap() > 0);
    health_section_sizes("200-root diagnostic report", metrics.as_object().unwrap());
    assert!(metrics["metrics_bytes"].as_u64().unwrap() <= HEALTH_METRICS_BUDGET_BYTES as u64);

    // A zero budget reproduces the timeout. The default budget must also
    // expire at 20 ms, even though report trimming does not need a real clock.
    for (elapsed, budget) in [
        (Duration::ZERO, Some(Duration::ZERO)),
        (Duration::from_millis(20), None),
    ] {
        let findings = scan(elapsed, budget);
        assert_eq!(findings.as_array().unwrap().len(), 1, "{findings}");
        let row = &findings[0];
        assert_eq!(row["check"], "root_health");
        assert_eq!(row["severity"], "warn");
        assert_eq!(row["key"], "unavailable/root_scan_deadline");
        assert_eq!(row["count"], 200);
    }
    let findings = scan(Duration::from_millis(19), None);
    assert!(findings.as_array().unwrap().is_empty(), "{findings}");

    // A failure beyond the rendered roots must not disappear with their detail.
    let mut rollup = (*cache.snapshot().0).clone();
    let hidden = rollup.findings_metrics["roots"]
        .as_array()
        .unwrap()
        .iter()
        .position(|root| {
            !rollup.metrics["roots"]
                .as_array()
                .unwrap()
                .iter()
                .any(|shown| shown["project_root"] == root["project_root"])
        })
        .unwrap();
    rollup.findings_metrics["roots"][hidden]["diagnostics_evidence"]["database_open_failed"] =
        json!(true);
    cache.publish(Some(rollup));
    let findings = scan(Duration::from_millis(19), None);
    assert_eq!(findings.as_array().unwrap().len(), 1, "{findings}");
    assert_eq!(findings[0]["check"], "database_open");
}

#[test]
fn rollup_allocator_both_surfaces_share_one_measurement() {
    let cache = HealthRollupCache::new();
    let before = crate::memory::allocator_snapshot_calls_for_test();
    let rollup = allocator_rollup(&cache);
    assert_eq!(
        crate::memory::allocator_snapshot_calls_for_test() - before,
        1
    );
    assert_eq!(
        rollup.metrics["memory"]["allocator_observation_age_ms"],
        rollup.memory_census["process"]["allocator_observation_age_ms"]
    );
    assert_eq!(
        rollup.metrics["memory"]["allocator_slack_bytes"],
        rollup.memory_census["process"]["allocator_slack_bytes"]
    );
}

#[test]
fn rollup_allocator_reuses_measurement_across_refreshes() {
    let cache = HealthRollupCache::new();
    let before = crate::memory::allocator_snapshot_calls_for_test();
    for now_ms in [0, 3_000, 6_000, 12_000, 24_000, 27_000] {
        cache.clock_ms.store(now_ms, Ordering::Relaxed);
        allocator_rollup(&cache);
    }
    assert_eq!(
        crate::memory::allocator_snapshot_calls_for_test() - before,
        1
    );
}

#[test]
fn rollup_allocator_remeasures_expired_observation() {
    let cache = HealthRollupCache::new();
    // Model a cheap walk, so the reuse window stays at its five-minute floor even
    // if a loaded test host makes the real walk slow.
    cache.allocator_walk_ms_for_test.store(0, Ordering::Relaxed);
    cache.clock_ms.store(0, Ordering::Relaxed);
    allocator_rollup(&cache);
    let before = crate::memory::allocator_snapshot_calls_for_test();
    cache.clock_ms.store(300_001, Ordering::Relaxed);
    allocator_rollup(&cache);
    assert_eq!(
        crate::memory::allocator_snapshot_calls_for_test() - before,
        1
    );
}

#[test]
fn rollup_allocator_reuse_window_stretches_with_walk_cost() {
    let cache = HealthRollupCache::new();
    let walks = || crate::memory::allocator_snapshot_calls_for_test();
    let refresh_at = |now_ms: u64| {
        cache.clock_ms.store(now_ms, Ordering::Relaxed);
        allocator_rollup(&cache);
    };
    // A two-second walk on a fragmented multi-GiB heap:
    // the next walk waits 200 times as long.
    cache
        .allocator_walk_ms_for_test
        .store(2_000, Ordering::Relaxed);
    let before = walks();
    for now_ms in (0..=399_000).step_by(3_000) {
        refresh_at(now_ms);
    }
    assert_eq!(
        walks() - before,
        1,
        "134 explicit requests over 399 s must share one expensive walk"
    );
    // Past the stretched window the rollup walks again; this walk is
    // cheap, so the window drops back to its five-minute floor.
    cache.allocator_walk_ms_for_test.store(0, Ordering::Relaxed);
    refresh_at(400_001);
    assert_eq!(walks() - before, 2);
    refresh_at(699_001);
    assert_eq!(walks() - before, 2);
    refresh_at(700_002);
    assert_eq!(walks() - before, 3);
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn rollup_allocator_reports_reused_age_on_both_surfaces() {
    let cache = HealthRollupCache::new();
    cache.clock_ms.store(0, Ordering::Relaxed);
    let first = allocator_rollup(&cache);
    let first_age = first.metrics["memory"]["allocator_observation_age_ms"]
        .as_u64()
        .expect("measured observation age");
    cache.clock_ms.store(12_000, Ordering::Relaxed);
    let reused = allocator_rollup(&cache);
    for age in [
        &reused.metrics["memory"]["allocator_observation_age_ms"],
        &reused.memory_census["process"]["allocator_observation_age_ms"],
    ] {
        assert_eq!(age.as_u64(), Some(first_age + 12_000));
    }
}

#[test]
fn a_rollup_estimates_each_roots_memory_once() {
    let (storage, root) = test_root("health-memory-once");
    let mut config = crate::config::Config::default();
    config.storage_dir = Some(storage.path().join("state"));
    let ctx = Arc::new(crate::test_context(
        Box::new(crate::parser::TreeSitterProvider::new()),
        config,
    ));
    let executor = Executor::new();
    assert!(executor.register_actor(root, Arc::clone(&ctx)));
    let cache = HealthRollupCache::new();
    let app = crate::test_app();

    let before_contended_attempt =
        aft_engine::test_bridge::display_data::context::memory_estimate_walks_for_test();
    executor.hold_state_lock_for_test(|| {
        cache.refresh(&executor, &app);
    });
    assert_eq!(
        aft_engine::test_bridge::display_data::context::memory_estimate_walks_for_test()
            - before_contended_attempt,
        0,
        "a contended refresh walked the root's indexes"
    );

    let epoch = Instant::now();
    let refresh_at = |now_ms| {
        cache.clock_ms.store(now_ms, Ordering::Relaxed);
        let walks_before =
            aft_engine::test_bridge::display_data::context::memory_estimate_walks_for_test();
        let census_before = cache.census_builds_for_test();
        aft_engine::test_bridge::display_data::memory_profile::with_memory_walk_clock_for_test(
            epoch + Duration::from_millis(now_ms),
            || cache.refresh_for_test(&executor, &app),
        );
        let rollup = cache.snapshot().0;
        // Root membership is valid for both a new census and a reused one;
        // root_count does not say whether this refresh walked any indexes.
        assert_eq!(rollup.metrics["root_count"], 1);
        (
            aft_engine::test_bridge::display_data::context::memory_estimate_walks_for_test()
                - walks_before,
            cache.census_builds_for_test() - census_before,
            rollup.memory_census_at_ms,
        )
    };
    // The census row and rollup row share one root-index walk, reused inside
    // the window and measured again exactly at the 30 s boundary. The full
    // census is measured again only for a read.
    assert_eq!(refresh_at(0), (1, 1, Some(0)));
    assert_eq!(refresh_at(29_999), (0, 0, Some(0)));
    cache.request_census();
    assert_eq!(refresh_at(30_000), (1, 1, Some(30_000)));
    assert_eq!(refresh_at(60_000), (1, 0, Some(30_000)));
}

#[test]
fn memory_figure_rollup_never_rewalks_an_unchanged_retained_engine() {
    let (storage, root) = test_root("health-memory-retained");
    std::fs::write(root.as_path().join("lib.rs"), "pub fn original() {}\n").unwrap();
    let mut config = crate::config::Config::default();
    config.storage_dir = Some(storage.path().join("state"));
    config.project_root = Some(root.as_path().to_path_buf());
    config.indexes.semantic = false;
    let ctx = Arc::new(crate::test_context(
        Box::new(crate::parser::TreeSitterProvider::new()),
        config,
    ));
    ctx.set_canonical_cache_root(root.as_path().to_path_buf());
    let checkout = ctx.data_checkout().unwrap();
    assert!(matches!(
        checkout.fresh_view(Duration::from_secs(60)),
        aft_engine::data_layer::runtime::Fresh::Ready(_)
    ));
    // A published ready view can precede the build worker's completion.
    // Wait before recording the edit so its refresh cannot be skipped.
    checkout.wait_for_memory_profile_idle_for_test();
    std::fs::write(root.as_path().join("extra.rs"), "pub fn extra() {}\n").unwrap();
    checkout
        .checkout()
        .record_paths(&[b"extra.rs".to_vec()])
        .unwrap();
    let refresh = checkout.checkout().refresh_callgraph().unwrap();
    // Drain any refresh queued by the build before probing the engine's
    // nonblocking lock or taking the baseline memory walk count.
    checkout.wait_for_memory_profile_idle_for_test();
    let deadline = Instant::now() + Duration::from_secs(60);
    while checkout.checkout().engine_memory_parts().is_none() {
        // The thread that evicts idle engines can briefly take the engine lock
        // after checkout work ends. Retry contention, but never accept an absent engine.
        let engine = checkout
            .checkout()
            .memory(&mut aft_store::heap::Seen::new())
            .engine;
        assert!(
            !matches!(
                engine,
                crate::data_layer::checkout::EngineMemory::NotStarted
            ),
            "the fixture has no retained engine after refresh (cold build: {:?})",
            refresh.as_ref().map(|stats| stats.cold_build)
        );
        assert!(
            Instant::now() < deadline,
            "retained engine probe stayed busy: {engine:?}"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    // Seed a complete current figure before measuring reuse. Lock contention
    // must not turn the baseline into an incomplete census scheduled for retry.
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let memory =
            aft_engine::test_bridge::display_data::surfaces::shared_memory_estimate(&ctx).unwrap();
        assert_ne!(
            memory.counts.get("callgraph_engine_started"),
            Some(&0),
            "the retained engine disappeared before the baseline census"
        );
        if memory.bytes_status == "estimated" {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "baseline census stayed incomplete: {:?}",
            memory
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    let executor = Executor::new();
    assert!(executor.register_actor(root, ctx));
    let app = crate::test_app();
    let cache = HealthRollupCache::new();
    let epoch = Instant::now();
    let refresh_at = |seconds| {
        cache.clock_ms.store(seconds * 1000, Ordering::Relaxed);
        aft_engine::test_bridge::display_data::memory_profile::with_memory_walk_clock_for_test(
            epoch + Duration::from_secs(seconds),
            || cache.refresh_for_test(&executor, &app),
        );
    };
    refresh_at(0);
    let memory_epoch = checkout.checkout().memory_epoch();
    let walks =
        aft_engine::test_bridge::display_data::memory_profile::memory_figure_walks_for_test();
    for tick in 1..=40 {
        refresh_at(tick * 3);
    }
    assert_eq!(
        checkout.checkout().memory_epoch(),
        memory_epoch,
        "the fixture changed memory after its baseline walk"
    );
    assert_eq!(
        aft_engine::test_bridge::display_data::memory_profile::memory_figure_walks_for_test(),
        walks,
        "health walked the unchanged engine maps again"
    );
    let rollup = cache.snapshot().0;
    assert_eq!(rollup.metrics["root_count"], 1);
    assert!(rollup
        .memory_census
        .to_string()
        .contains("memory_measured_age_ms"));
}

#[test]
fn rollup_resolves_shared_storage_paths_once_per_tick() {
    // One shared App, so every context names the same storage root the way
    // the daemon's contexts do; only the project roots differ.
    let app = crate::test_app();
    let executor = Executor::new();
    let cache = HealthRollupCache::new();
    let shared_app = crate::test_app();
    let mut entries = Vec::new();
    let mut dirs = Vec::new();
    for index in 0..32 {
        let (dir, root) = test_root(&format!("health-shared-storage-{index:02}"));
        let ctx = Arc::new(AppContext::from_app(
            Arc::clone(&app),
            crate::config::Config::default(),
        ));
        entries.push((root, ctx));
        dirs.push(dir);
    }
    // The fixture really shares one storage root. Comparing configured
    // spellings resolves nothing, so the tick below measures the first
    // registration of this root.
    let storage = entries[0].1.config().storage_dir.clone();
    assert!(storage.is_some());
    for (_, ctx) in &entries {
        assert_eq!(ctx.config().storage_dir, storage);
    }
    crate::storage_path::reset_storage_dir_calls_for_test();
    crate::project_content::reset_register_canonicalizations_for_test();
    let rollup =
        build_health_diagnostic_rollup_from_actors(&cache, &executor, &shared_app, entries);
    assert_eq!(
        rollup.metrics["root_count"], 32,
        "the tick must have visited every actor"
    );
    // One tick over 32 contexts sharing a root resolves it once (plus the
    // one standing-roots probe, which runs once per tick by construction).
    // Resolving once per context would report hundreds here.
    let resolutions = crate::storage_path::storage_dir_calls_for_test();
    let canonicalizations = crate::project_content::register_canonicalizations_for_test();
    println!(
        "health tick over 32 contexts: {resolutions} storage resolutions, {canonicalizations} canonicalizations"
    );
    assert!(
        resolutions <= 8,
        "shared storage resolved once per context: {resolutions}",
    );
    // The first registration canonicalizes the root; repeats reuse the
    // retained spelling without another realpath probe.
    assert!(
        canonicalizations <= 4,
        "storage root canonicalized once per context: {canonicalizations}",
    );
    drop(dirs);
}

#[test]
fn rollup_110_root_step_counters_keep_current_numbers_and_age() {
    let executor = Executor::new();
    let app = crate::test_app();
    let cache = HealthRollupCache::new();
    cache.clock_ms.store(0, Ordering::Relaxed);
    let mut dirs = Vec::new();
    let mut first = None;
    for index in 0..110 {
        let (dir, root) = test_root(&format!("rollup-counters-{index}"));
        let ctx = test_ctx();
        if index == 0 {
            first = Some((root.clone(), Arc::clone(&ctx)));
        }
        assert!(executor.register_actor(root, ctx));
        dirs.push(dir);
    }
    cache.refresh_for_test(&executor, &app);
    let (root, ctx) = first.unwrap();
    let label = root.as_path().display().to_string();
    let before = cache.memory_census()["roots"][&label]["attributed_bytes"]
        .as_u64()
        .unwrap();
    cache.clock_ms.store(3000, Ordering::Relaxed);
    assert_eq!(cache.snapshot().1, Some(3000));
    assert_eq!(cache.memory_census()["health_rollup_tick"]["age_ms"], 3000);
    ctx.symbol_cache().write().unwrap().insert(
        root.as_path().join("current.rs"),
        SystemTime::UNIX_EPOCH,
        12,
        blake3::hash(b"current"),
        Vec::new(),
    );
    cache.refresh_for_test(&executor, &app);
    let (snapshot, age) = cache.snapshot();
    assert_eq!(age, Some(0));
    let tick = &snapshot.memory_census["health_rollup_tick"];
    assert!(snapshot.metrics.get("health_rollup_tick").is_none());
    assert_eq!(tick["steps"]["per-root memory census"]["calls"], 110);
    assert_eq!(tick["steps"]["lifecycle OS probes"]["calls"], 1);
    assert_eq!(tick["steps"].as_object().unwrap().len(), 13);
    assert!(tick["elapsed_ms"].as_f64().unwrap() >= 0.0);
    let census = cache.memory_census();
    assert_eq!(census["health_rollup_tick"]["age_ms"], 0);
    assert_eq!(census["roots"].as_object().unwrap().len(), 110);
    assert!(
        census["roots"][&label]["attributed_bytes"]
            .as_u64()
            .unwrap()
            > before
    );
    assert!(census["roots"][&label]["memory_measured_age_ms"].is_u64());
}

#[test]
fn rollup_step_debug_log_is_due_once_per_minute() {
    let cache = HealthRollupCache::new();
    cache.clock_ms.store(0, Ordering::Relaxed);
    assert!(cache.step_log_due());
    assert!(!cache.step_log_due());
    cache.clock_ms.store(59_999, Ordering::Relaxed);
    assert!(!cache.step_log_due());
    cache.clock_ms.store(60_000, Ordering::Relaxed);
    assert!(cache.step_log_due());
    assert!(!cache.step_log_due());
}

/// The rollup asks every root for its memory every few seconds. While a
/// root's indexes keep their shape it must reuse the last index walk, a
/// shape change must walk again at once, and the reported age must say how
/// old the reused figures are.
#[test]
fn rollup_reuses_an_unchanged_roots_memory_walk_and_reports_its_age() {
    let ctx = test_ctx();
    let walks = aft_engine::test_bridge::display_data::context::memory_estimate_walks_for_test;
    let measure = || {
        let before = walks();
        let (_, rollup) = ctx.memory_root_snapshot_and_rollup();
        (
            walks() - before,
            rollup.measured_age_ms.expect("rollup age"),
        )
    };
    let (first_walks, first_age) = measure();
    assert_eq!(first_walks, 1, "the first rollup must walk the indexes");
    assert!(first_age < 1_000, "a fresh walk reported age {first_age}");
    std::thread::sleep(Duration::from_millis(30));
    let (reused_walks, reused_age) = measure();
    assert_eq!(reused_walks, 0, "an unchanged root was walked again");
    assert!(
        reused_age >= 30,
        "a reused walk must report its age, got {reused_age}"
    );
    ctx.symbol_cache().write().unwrap().insert(
        std::path::PathBuf::from("/rollup-shape/changed.rs"),
        std::time::SystemTime::UNIX_EPOCH,
        1,
        blake3::hash(b"changed"),
        Vec::new(),
    );
    let (changed_walks, changed_age) = measure();
    assert_eq!(changed_walks, 1, "a shape change must walk again at once");
    assert!(
        changed_age < reused_age,
        "a new walk must reset the age: {changed_age} >= {reused_age}"
    );
    let (_, rollup) = ctx.memory_root_snapshot_and_rollup();
    let rendered = memory_rollup_metrics(Some(
        aft_engine::test_bridge::search_misc::memory_census::rollup_snapshot(
            "ready",
            std::collections::BTreeMap::from([("/rollup-shape".to_string(), rollup)]),
            crate::memory::AllocatorObservation::measure(),
        ),
    ));
    assert!(
        rendered["roots"]["/rollup-shape"]["memory_measured_age_ms"].is_u64(),
        "the per-root memory row must carry its age: {rendered}"
    );
    // A status read outside the rollup always walks and carries no age.
    let before = walks();
    let _ = ctx.memory_root_snapshot();
    assert_eq!(walks() - before, 1);
    // The memory census the rollup publishes also carries, per root, the
    // age of the index walk behind its memory figures.
    let (_root_dir, root) = test_root("rollup-shape-census");
    let executor = Executor::new();
    assert!(executor.register_actor(root.clone(), Arc::clone(&ctx)));
    let cache = HealthRollupCache::new();
    cache.refresh_for_test(&executor, &crate::test_app());
    let census = cache.memory_census();
    let label = root.as_path().display().to_string();
    assert!(
        census["roots"][label.as_str()]["memory_measured_age_ms"].is_u64(),
        "the census row must carry its age: {census}"
    );
}

#[test]
fn quiet_rollup_does_not_rebuild_inspect_memory_payloads() {
    let executor = Executor::new();
    let app = crate::test_app();
    let cache = HealthRollupCache::new();
    let storage = tempfile::tempdir().unwrap();
    let mut dirs = Vec::new();
    for index in 0..200 {
        let (dir, root) = test_root(&format!("quiet-memory-payload-{index}"));
        let ctx = Arc::new(crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                storage_dir: Some(storage.path().to_path_buf()),
                project_root: Some(root.as_path().to_path_buf()),
                ..crate::config::Config::default()
            },
        ));
        let inspect = ctx
            .inspect_manager()
            .cache_for_paths(ctx.inspect_dir(), root.as_path().to_path_buf())
            .unwrap();
        let scope = crate::inspect::JobScope::for_project(root.as_path().to_path_buf());
        let key = crate::inspect::JobKey::for_category_scope(
            crate::inspect_category::InspectCategory::Diagnostics,
            &scope,
        );
        inspect
            .store_aggregated(
                key,
                json!({"items": [{"message": format!("warning {index}")}]}),
            )
            .unwrap();
        assert!(executor.register_actor(root, ctx));
        dirs.push(dir);
    }
    let now = Instant::now();
    cache.clock_ms.store(0, Ordering::Relaxed);
    aft_engine::test_bridge::display_data::memory_profile::with_memory_walk_clock_for_test(
        now,
        || {
            cache.refresh_for_test(&executor, &app);
        },
    );
    let before =
        aft_engine::test_bridge::search_misc::inspect::cache::aggregate_memory_walks_for_test();
    cache.clock_ms.store(3_000, Ordering::Relaxed);
    aft_engine::test_bridge::display_data::memory_profile::with_memory_walk_clock_for_test(
        now + Duration::from_secs(3),
        || {
            cache.refresh_for_test(&executor, &app);
        },
    );
    assert_eq!(
        aft_engine::test_bridge::search_misc::inspect::cache::aggregate_memory_walks_for_test()
            - before,
        0,
        "a quiet 200-root tick rebuilt retained inspect payload estimates",
    );
    let (root, ctx) = executor.actor_entries().into_iter().next().unwrap();
    let inspect = ctx
        .inspect_manager()
        .cache_for_paths(ctx.inspect_dir(), root.as_path().to_path_buf())
        .unwrap();
    let scope = crate::inspect::JobScope::for_project(root.as_path().to_path_buf());
    let key = crate::inspect::JobKey::for_category_scope(
        crate::inspect_category::InspectCategory::Diagnostics,
        &scope,
    );
    inspect
        .store_aggregated(
            key,
            json!({"items": [{"message": "a changed diagnostic with a longer message"}]}),
        )
        .unwrap();
    let before =
        aft_engine::test_bridge::search_misc::inspect::cache::aggregate_memory_walks_for_test();
    cache.clock_ms.store(6_000, Ordering::Relaxed);
    aft_engine::test_bridge::display_data::memory_profile::with_memory_walk_clock_for_test(
        now + Duration::from_secs(6),
        || {
            cache.refresh_for_test(&executor, &app);
        },
    );
    assert_eq!(
        aft_engine::test_bridge::search_misc::inspect::cache::aggregate_memory_walks_for_test()
            - before,
        1,
        "only the changed root may rebuild its inspect estimate"
    );
    let label = root.as_path().display().to_string();
    let snapshot = cache.snapshot().0;
    assert!(snapshot.metrics["memory"]["roots"]
        .as_object()
        .unwrap()
        .contains_key(&label));
    assert!(snapshot.metrics["roots"]
        .as_array()
        .unwrap()
        .iter()
        .any(|row| row["project_root"] == label));
}

#[test]
fn inspect_memory_rollup_json_matches_legacy_under_churn() {
    let root = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let inspect =
        crate::inspect::InspectCache::open(storage.path().to_path_buf(), root.path().to_path_buf())
            .unwrap();
    let peers = (0..2)
        .map(|index| {
            let cache = crate::inspect::InspectCache::open(
                storage.path().join(format!("peer-{index}")),
                root.path().to_path_buf(),
            )
            .unwrap();
            cache
                .store_aggregated(
                    crate::inspect::JobKey::for_project_category(
                        crate::inspect_category::InspectCategory::Todos,
                    ),
                    json!({"items": ["fixed peer diagnostic".repeat(30 * (index + 1))]}),
                )
                .unwrap();
            cache
        })
        .collect::<Vec<_>>();
    let assert_parity = || {
        let caches = std::iter::once(&inspect).chain(peers.iter());
        let legacy = caches
            .clone()
            .map(|cache| cache.legacy_estimated_memory_for_test())
            .collect::<Vec<_>>();
        let current = caches
            .map(|cache| cache.estimated_memory())
            .collect::<Vec<_>>();
        assert_eq!(
            serde_json::to_vec(&current).unwrap(),
            serde_json::to_vec(&legacy).unwrap()
        );
        let shared = crate::memory_census::shared_process_memory();
        let allocator = crate::memory::AllocatorObservation::measure();
        let build = |estimates: &[crate::memory::MemoryEstimate]| {
            let roots = (0..200usize)
                .map(|index| {
                    let other = crate::memory::MemoryEstimate::estimated(index as u64 * 100);
                    let row = crate::memory::RootMemoryRollup::from_estimates(&[
                        &estimates[index % estimates.len()],
                        &other,
                    ])
                    .with_measured_age_ms(3_000);
                    let row = if index % 3 == 0 {
                        row.with_standing()
                    } else {
                        row
                    };
                    (format!("/parity/root-{index:03}"), row)
                })
                .collect();
            crate::memory_census::rollup_snapshot_with_shared(
                "ready",
                roots,
                allocator.clone(),
                &shared,
            )
        };
        let expected = build(&legacy);
        let mut actual = build(&current);
        let root_and_shared = |process: &crate::memory::ProcessMemorySnapshot| {
            // sqlite, embedding-model, and reusable-parser-pool bytes are
            // process-wide and re-measured inside each
            // `rollup_snapshot_with_shared` build (see
            // `process_from_root_rollups`), so other test threads can change
            // them between the two builds; compare without them. The
            // parser-pool term is read here from each snapshot, the same
            // number the production rollup added to `total_attributed_bytes`.
            process.total_attributed_bytes
                - process.sqlite.memory_used_bytes
                - process.embedding_model_bytes
                - process.reusable_parser_pools.estimated_bytes.unwrap_or(0)
        };
        assert_eq!(
            root_and_shared(&actual.process),
            root_and_shared(&expected.process)
        );
        assert_eq!(actual.process.root_count, expected.process.root_count);
        assert_eq!(
            actual.process.busy_subsystems,
            expected.process.busy_subsystems
        );
        assert_eq!(
            actual.process.not_estimated_subsystems,
            expected.process.not_estimated_subsystems
        );
        // Process counters can change between constructors. Their root-derived
        // totals were checked above; use one observation for the wire comparison.
        actual.process = expected.process.clone();
        assert_eq!(
            serde_json::to_vec(&memory_rollup_metrics(Some(actual))).unwrap(),
            serde_json::to_vec(&memory_rollup_metrics(Some(expected))).unwrap(),
        );
    };
    assert_parity();
    let project = crate::inspect::JobKey::for_project_category(
        crate::inspect_category::InspectCategory::Todos,
    );
    for revision in 0..140 {
        inspect.store_aggregated(project.clone(), json!({"items": [{"message": "warning".repeat(revision + 1), "revision": revision}]})).unwrap();
        inspect
            .store_aggregated(
                crate::inspect::JobKey {
                    category: crate::inspect_category::InspectCategory::Todos,
                    scope_hash: Some(format!("scope-{revision}")),
                },
                json!({"nested": [{"unicode": "λ", "values": [null, false, revision]}]}),
            )
            .unwrap();
        assert_parity();
        inspect.get_aggregated(&project).unwrap().unwrap();
        assert_parity();
    }
}

fn census_runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("census test runtime")
}

#[test]
fn a_fresh_census_read_does_not_force_the_next_rollup_to_resample() {
    let (_dir, root) = test_root("census-fresh-hit");
    let executor = Executor::new();
    assert!(executor.register_actor(root, test_ctx()));
    let cache = HealthRollupCache::new();
    let app = crate::context::App::default_shared();
    cache.clock_ms.store(0, Ordering::Relaxed);
    // Populate the allocator cache too; a first breakdown is a cache miss
    // even when the last memory census is fresh.
    cache.request_census();
    cache.refresh_for_test(&executor, &app);
    assert!(!cache.allocator_breakdown_due());
    let builds_before = cache.census_builds_for_test();

    cache.clock_ms.store(1, Ordering::Relaxed);
    let census = census_runtime().block_on(fresh_memory_census(&cache, Instant::now()));
    assert_eq!(census["health_rollup_tick"]["age_ms"], 1);
    cache.clock_ms.store(2, Ordering::Relaxed);
    cache.refresh_for_test(&executor, &app);
    assert_eq!(cache.census_builds_for_test() - builds_before, 0);
    assert_eq!(cache.published_snapshot().memory_census_at_ms, Some(0));
}

/// After a quiet period longer than the census interval, the served
/// census is old. The first read must not get it: it starts a rollup and
/// receives a census measured after the read began.
#[test]
fn a_census_read_after_a_quiet_period_gets_a_census_measured_after_it() {
    let (_dir, root) = test_root("census-after-quiet");
    let executor = Arc::new(Executor::new());
    assert!(executor.register_actor(root.clone(), test_ctx()));
    let cache = Arc::new(HealthRollupCache::new());
    let app = crate::test_app();
    cache.clock_ms.store(0, Ordering::Relaxed);
    // Seed a known publication without relying on a periodic worker's
    // nonblocking scheduler snapshot, which may legitimately skip a tick.
    cache.refresh_for_test(&executor, &app);
    let builds_before = cache.census_builds_for_test();
    cache.clock_ms.store(31_000, Ordering::Relaxed);
    let (wake_tx, wake_rx) = std::sync::mpsc::sync_channel(1);
    *cache.census_wake.lock().unwrap() = Some(wake_tx);
    let census = std::thread::scope(|scope| {
        // No periodic refresh: only the read's census wake can publish.
        // The blocking test snapshot isolates freshness from lock contention.
        let cache = &cache;
        let executor = &executor;
        let app = &app;
        scope.spawn(move || {
            assert_eq!(
                wake_rx.recv_timeout(Duration::from_secs(30)).unwrap(),
                RollupWake::Census
            );
            cache.refresh_for_test(&executor, &app);
        });
        let started = Instant::now();
        census_runtime().block_on(fresh_memory_census(
            &cache,
            started + MEMORY_CENSUS_REPLY_MARGIN + Duration::from_secs(5),
        ))
    });
    assert_eq!(
        census["health_rollup_tick"]["age_ms"], 0,
        "the read was served the census from before the quiet period"
    );
    assert_eq!(cache.census_builds_for_test() - builds_before, 1);
    assert!(census["roots"]
        .get(root.as_path().display().to_string().as_str())
        .is_some());
}

/// A rollup thread that never publishes must not hold the reply past its
/// budget: the read returns the old census, with its age, within the
/// bound.
#[test]
fn a_census_read_returns_the_old_census_when_no_rollup_publishes_in_time() {
    let (_dir, root) = test_root("census-no-publish");
    let executor = Executor::new();
    assert!(executor.register_actor(root, test_ctx()));
    let cache = HealthRollupCache::new();
    cache.clock_ms.store(0, Ordering::Relaxed);
    cache.refresh_for_test(&executor, &crate::test_app());
    // A wake channel nobody reads, as a stuck rollup thread leaves it.
    let (wake_tx, _wake_rx) = std::sync::mpsc::sync_channel(1);
    *cache.census_wake.lock().unwrap() = Some(wake_tx);
    cache.clock_ms.store(31_000, Ordering::Relaxed);
    let runtime = census_runtime();

    let wait = Duration::from_millis(300);
    let started = Instant::now();
    let census = runtime.block_on(fresh_memory_census(
        &cache,
        started + MEMORY_CENSUS_REPLY_MARGIN + wait,
    ));
    let elapsed = started.elapsed();
    assert_eq!(census["health_rollup_tick"]["age_ms"], 31_000);
    assert!(
        elapsed >= wait,
        "the read did not wait for a rollup: {elapsed:?}"
    );
    assert!(
        elapsed < wait + Duration::from_secs(2),
        "the read outlived its bound: {elapsed:?}"
    );

    // A request whose budget is already inside the reply margin is
    // answered at once.
    let started = Instant::now();
    let census = runtime.block_on(fresh_memory_census(&cache, started));
    assert_eq!(census["health_rollup_tick"]["age_ms"], 31_000);
    assert!(started.elapsed() < Duration::from_secs(1));
}

#[test]
fn bg_observability_rate_limit_reports_suppressed_count_and_lifecycle_lines() {
    let (_dir, root) = test_root("health-bg-observability-rate");
    let metrics = DispatchPathMetrics::new();
    let now = Instant::now();
    let session = "bg-health-session";

    assert_eq!(
        metrics.record_bg_event_at(&root, session, BgEventKind::ArmHit, now),
        Some(0)
    );
    assert_eq!(
        metrics.record_bg_event_at(
            &root,
            session,
            BgEventKind::ArmHit,
            now + Duration::from_secs(1),
        ),
        None
    );
    assert_eq!(
        metrics.record_bg_event_at(
            &root,
            session,
            BgEventKind::ArmHit,
            now + BG_OBSERVABILITY_INTERVAL,
        ),
        Some(1)
    );

    take_bg_observability_logs_for_test();
    let channel = super::super::route_key(21, 3);
    metrics.record_bg_subscription_installed(&root, session, channel);
    metrics.record_bg_subscription_ended(&root, session, channel, "goodbye");
    assert_eq!(
        take_bg_observability_logs_for_test(),
        vec![
            format!(
                "subc bg subscription: installed root={} session=bg-health-session channel=21@3 cause=subscribe suppressed=0",
                root.as_path().display()
            ),
            format!(
                "subc bg subscription: ended root={} session=bg-health-session channel=21@3 cause=goodbye suppressed=0",
                root.as_path().display()
            ),
        ]
    );
}

#[test]
fn interactive_occupancy_census_names_job_lane_age_and_root_once() {
    let executor = Executor::new();
    let (_dir, root) = test_root("interactive-occupancy-census");
    executor.register_actor(root.clone(), test_ctx());
    let (started_tx, started_rx) = std::sync::mpsc::sync_channel(1);
    let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
    let response = executor.submit_async(
        root.clone(),
        Lane::PureRead,
        "long-search".to_string(),
        Box::new(move |_| {
            started_tx.send(()).expect("signal long search");
            release_rx.recv().expect("release long search");
            Response::success("long-search", json!({}))
        }),
    );
    started_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("long search starts");
    take_interactive_occupancy_logs_for_test();

    // The production census deliberately uses try_lock, so a scheduler turn
    // may make one observation a no-op. Retry until the nonblocking snapshot
    // succeeds, then prove later observations do not report the same job.
    let deadline = Instant::now() + Duration::from_secs(30);
    let logs = loop {
        warn_slow_running_interactive_jobs_after(&executor, Duration::ZERO);
        let logs = take_interactive_occupancy_logs_for_test();
        if !logs.is_empty() {
            break logs;
        }
        assert!(Instant::now() < deadline, "occupancy census stayed busy");
        std::thread::yield_now();
    };
    warn_slow_running_interactive_jobs_after(&executor, Duration::ZERO);
    assert!(
        take_interactive_occupancy_logs_for_test().is_empty(),
        "a reported running job must not emit a second census line"
    );
    release_tx.send(()).expect("release long search");
    assert!(response.blocking_recv().expect("search response").success);

    assert_eq!(logs.len(), 1, "one running job emits one census line");
    let line = &logs[0];
    assert!(line.contains("class=Interactive"));
    assert!(line.contains("job=long-search"));
    assert!(line.contains("command="));
    assert!(line.contains("lane=PureRead"));
    assert!(line.contains("state=executing"));
    assert!(line.contains("age_ms="));
    assert!(line.contains(&format!("root={root}")));
}

#[cfg(unix)]
#[test]
fn bash_posix_spawn_health_reports_forced_fallback() {
    let executor = Executor::new();
    let metrics = DispatchPathMetrics::new();
    let app = crate::test_app();
    let cache = HealthRollupCache::new();
    crate::posix_spawn::FORCE_FALLBACK.set(true);
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            crate::posix_spawn::FORCE_FALLBACK.set(false);
        }
    }
    let _reset = Reset;
    let health = build_health_report(&cache, &executor, &HashMap::new(), &metrics, &app)
        .metrics
        .unwrap();
    assert_eq!(health["bash_spawn"], "fork_fallback");
    assert!(health["bash_spawn_missing_capability"]
        .as_str()
        .unwrap()
        .contains("test-forced"));
    assert!(health["bash_spawn_fallback_spawns"].is_u64());
    assert_eq!(health["bash_pty_spawn"], "fork");
}

#[test]
fn bg_runtime_health_fields_are_always_present() {
    let executor = Executor::new();
    let metrics = DispatchPathMetrics::new();
    let app = crate::test_app();
    let (_dir, root) = test_root("health-bg-runtime-fields");
    let channel = super::super::route_key(22, 4);
    let cache = HealthRollupCache::new();
    cache.refresh(&executor, &app);

    let cold = build_health_report(&cache, &executor, &HashMap::new(), &metrics, &app);
    let cold_metrics = cold.metrics.expect("cold health metrics");
    let cold_runtime = &cold_metrics["runtime"];
    for (section, field) in [
        ("lsp", "children_total"),
        ("lsp", "children_by_root"),
        ("lsp", "children_without_client"),
        ("lsp", "children_with_deleted_cwd"),
        ("threads", "total"),
        ("threads", "classified"),
        ("threads", "by_class"),
        ("sqlite", "open_connections"),
        ("sqlite", "open_by_store"),
        ("children", "detached_total"),
        ("fds", "open"),
        ("fds", "soft_limit"),
    ] {
        assert!(
            cold_metrics[section].get(field).is_some(),
            "health omitted {section}.{field}: {cold_metrics:#}"
        );
    }
    assert_eq!(cold_runtime["bg_subscriptions"].as_u64(), Some(0));
    assert_eq!(cold_runtime["bg_wake_pending"].as_u64(), Some(0));
    assert_eq!(cold_runtime["bg_wake_unacked_total"].as_u64(), Some(0));
    assert_eq!(cold_runtime["bg_wake_rearm_total"].as_u64(), Some(0));
    assert_eq!(
        cold_runtime["bg_nudges_enqueued_60s_total"].as_u64(),
        Some(0)
    );
    assert_eq!(cold_runtime["bg_arm_misses_60s_total"].as_u64(), Some(0));
    assert_eq!(
        cold_metrics["cold_build_limiter"]["cap"].as_u64(),
        Some(crate::cold_build_limiter::limit() as u64)
    );
    assert!(cold_metrics["cold_build_limiter"]["holders"].is_array());
    assert!(cold_metrics["cold_build_limiter"]["queued"].is_array());

    metrics.record_bg_runtime(2, 1, 3);
    metrics.record_bg_wake_rearm();
    metrics.record_bg_arm_miss(&root, "missing-session", 2);
    metrics.record_bg_nudge_enqueued(&root, "live-session", channel);

    // The rollup remains unchanged; liveness counters must bypass it.
    let hot = build_health_report(&cache, &executor, &HashMap::new(), &metrics, &app);
    let hot_metrics = hot.metrics.expect("hot health metrics");
    let hot_runtime = &hot_metrics["runtime"];
    assert_eq!(hot_runtime["bg_subscriptions"].as_u64(), Some(2));
    assert_eq!(hot_runtime["bg_wake_pending"].as_u64(), Some(1));
    assert_eq!(hot_runtime["bg_wake_unacked_total"].as_u64(), Some(3));
    assert_eq!(hot_runtime["bg_wake_rearm_total"].as_u64(), Some(1));
    assert_eq!(
        hot_runtime["bg_nudges_enqueued_60s_total"].as_u64(),
        Some(1)
    );
    assert_eq!(hot_runtime["bg_arm_misses_60s_total"].as_u64(), Some(1));
}

#[test]
fn tier2_first_scan_keeps_root_in_warming_rollup() {
    let executor = Executor::with_config(crate::executor::ExecutorConfig {
        pool_size: 1,
        read_cap: 1,
        actor_cap: 1,
        heavy_permits: 1,
        drr_quantum: 1,
    });
    let (_dir, root) = test_root("health-tier2-first-scan");
    let mut config = crate::config::Config::default();
    config.project_root = Some(root.as_path().to_path_buf());
    config.indexes.trigram = false;
    config.indexes.semantic = false;
    config.indexes.callgraph = false;
    config.inspect.enabled = true;
    let ctx = Arc::new(crate::test_context(
        Box::new(crate::parser::TreeSitterProvider::new()),
        config,
    ));
    ctx.inspect_manager()
        .set_tier2_in_flight_for_test(crate::inspect_category::InspectCategory::DeadCode, true);
    assert!(executor.register_actor(root.clone(), Arc::clone(&ctx)));

    // Health reads try-locks by design and reports "could not be snapshotted
    // without contention" when a parallel test holds one; that is the busy
    // signal, not the verdict under test, so retry until a real snapshot.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    let report = loop {
        let report = test_health_report(
            &executor,
            &HashMap::new(),
            &DispatchPathMetrics::new(),
            &crate::test_app(),
        );
        let busy = report
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains("without contention"));
        if !busy {
            break report;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "health snapshot stayed contended: {report:?}"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    assert_eq!(
        report.detail.as_deref(),
        Some("1 root(s) warming background indexes (serving normally)")
    );
    let metrics = report.metrics.expect("health metrics");
    // The data layer serves the text search index and the call graph;
    // when the configuration switches either off, health reports it
    // "off", the word every index consumer uses
    // (spec/feature-config/consumer-responses.json). Semantic search
    // still reports its own index.
    assert_eq!(metrics["roots"][0]["search_index"]["status"], "off");
    assert_eq!(metrics["roots"][0]["semantic_index"]["status"], "disabled");
    assert_eq!(metrics["roots"][0]["callgraph_store"]["status"], "off");
    assert_eq!(metrics["roots"][0]["tier2"]["status"], "building");

    ctx.inspect_manager()
        .set_tier2_in_flight_for_test(crate::inspect_category::InspectCategory::DeadCode, false);
}

#[test]
fn health_exposes_the_live_privacy_disclaim_setting_per_root() {
    let executor = Executor::with_config(crate::executor::ExecutorConfig {
        pool_size: 1,
        read_cap: 1,
        actor_cap: 1,
        heavy_permits: 1,
        drr_quantum: 1,
    });
    let (_dir, root) = test_root("health-privacy-disclaim");
    let ctx = Arc::new(crate::test_context(
        Box::new(crate::parser::TreeSitterProvider::new()),
        crate::config::Config {
            project_root: Some(root.as_path().to_owned()),
            ..Default::default()
        },
    ));
    assert!(executor.register_actor(root.clone(), Arc::clone(&ctx)));
    for enabled in [true, false] {
        ctx.update_config(|config| config.bash.disclaim_privacy = enabled);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        loop {
            let report = test_health_report(
                &executor,
                &HashMap::new(),
                &DispatchPathMetrics::new(),
                &crate::test_app(),
            );
            if let Some(roots) = report
                .metrics
                .as_ref()
                .and_then(|metrics| metrics["roots"].as_array())
            {
                if let Some(snapshot) = roots
                    .iter()
                    .find(|snapshot| snapshot["project_root"].as_str() == root.as_path().to_str())
                {
                    assert_eq!(snapshot["bash"]["disclaim_privacy"], enabled);
                    assert_eq!(
                        snapshot["bash"]["privacy_disclaim_effective"],
                        enabled && cfg!(target_os = "macos")
                    );
                    break;
                }
            }
            assert!(std::time::Instant::now() < deadline, "{report:?}");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }
}

#[test]
fn switched_off_callgraph_reports_off_not_building_in_a_contended_read() {
    let executor = Executor::new();
    let (_dir, root) = test_root("health-callgraph-switched-off");
    std::fs::write(root.as_path().join("lib.rs"), "pub fn lib() {}\n").unwrap();
    let mut config = crate::config::Config::default();
    config.project_root = Some(root.as_path().to_path_buf());
    config.indexes.callgraph = false;
    let ctx = Arc::new(crate::test_context(
        Box::new(crate::parser::TreeSitterProvider::new()),
        config,
    ));
    ctx.set_canonical_cache_root(root.as_path().to_path_buf());
    // The root's checkout is bound and builds the text search index
    // alone: the call graph reports off because the configuration
    // switches it off, not because nothing has bound the root yet.
    let checkout = ctx.data_checkout().expect("the data layer binds the root");
    assert!(!checkout.checkout().planes().callgraph);
    assert!(executor.register_actor(root.clone(), ctx));

    let app = crate::test_app();
    let cache = HealthRollupCache::new();
    cache.refresh_for_test(&executor, &app);
    let metrics = DispatchPathMetrics::new();
    let mut reads = 0;
    let report = health_report_after_scheduler_contention(
        "switched_off_callgraph_reports_off_not_building_in_a_contended_read",
        || {
            reads += 1;
            let read_report =
                || build_health_report(&cache, &executor, &HashMap::new(), &metrics, &app);
            if reads <= 3 {
                health_report_while_scheduler_locked(&executor, read_report)
            } else {
                read_report()
            }
        },
    );
    // The scheduler thread itself may also hold the lock on a later read, so
    // more retries are valid; three forced collisions need at least four.
    assert!(reads >= 4, "the test must retry the three contended reads");

    assert_ne!(
        report.status,
        HealthStatus::Degraded,
        "a switched-off call graph is not a degradation: {report:?}"
    );
    // build_health_report reads one rollup Arc for both the verdict and
    // the roots detail, so they describe the same moment.
    let metrics = report.metrics.expect("health metrics");
    assert_eq!(
        metrics["roots"][0]["callgraph_store"],
        json!({"status": "off"}),
        "a switched-off call graph reports off, never building: {metrics:#}"
    );
}

#[test]
fn overdue_bind_refusal_blames_the_oldest_reader_only_while_the_bind_is_queued() {
    let reader = |request_id: &str, command: &str, started_age_ms: u64| {
        crate::executor::BindBlockerReaderSnapshot {
            request_id: request_id.to_string(),
            command: command.to_string(),
            lane: Lane::PureRead,
            started_age_ms,
            execution_started: true,
            started_before_oldest_writer: true,
        }
    };
    let snapshot = |configure_state: &'static str| BindBlockerSnapshot {
        configure_state,
        configure_phase_timings: None,
        blockers: Vec::new(),
        oldest_queued_writer_age_ms: Some(10_600),
        in_flight_readers: vec![
            reader("subc-1-790", "read", 900),
            reader("subc-1-789", "grep", 840_000),
        ],
        in_flight_writer: None,
        reader_admissions_while_promoted_writer_waited: 0,
    };
    let age = Duration::from_millis(10_600);
    let deadline = Duration::from_millis(10_500);
    let relay = Duration::from_secs(12);

    let refusal = route_bind_deadline_refusal(age, deadline, relay, &snapshot("queued"));
    assert_eq!(refusal.code, "bind_busy");
    assert_eq!(refusal.detail.as_ref().unwrap()["reason"], "reader");
    let message = refusal.message;
    assert!(
        message.contains("job=subc-1-789 tool=grep age_ms=840000")
            && message.contains("and 1 other reader(s)"),
        "{message}"
    );

    // A bind whose configure is still running when the deadline passes was
    // not held back by readers, so it names configure as the cause.
    let refusal = route_bind_deadline_refusal(age, deadline, relay, &snapshot("running"));
    assert_eq!(refusal.code, "bind_busy");
    assert_eq!(refusal.detail.as_ref().unwrap()["reason"], "configure");
    let message = refusal.message;
    assert!(message.contains("configure did not finish"), "{message}");
}

#[test]
fn pending_bind_breadcrumb_does_not_claim_running_configure_has_no_io_waits() {
    let (_dir, root) = test_root("breadcrumb-running");
    let breadcrumb = pending_bind_breadcrumb(
        RouteChannel {
            channel: 7,
            epoch: 1,
        },
        &root,
        Duration::from_secs(6),
        "subc-bind-7",
        &BindBlockerSnapshot {
            configure_state: "running",
            configure_phase_timings: Some(
                "standing_bind=6000ms(reconciliation_lock=6000ms)".into(),
            ),
            blockers: Vec::new(),
            oldest_queued_writer_age_ms: None,
            in_flight_readers: Vec::new(),
            in_flight_writer: None,
            reader_admissions_while_promoted_writer_waited: 0,
        },
    );
    assert!(breadcrumb.contains("admission_blockers=[none (scheduler admission only; executing configure may wait on I/O or locks)]"), "{breadcrumb}");
    assert!(breadcrumb.contains("standing_bind=6000ms(reconciliation_lock=6000ms)"));
}

#[test]
fn pending_bind_breadcrumb_names_every_blocker_class() {
    let (_dir, root) = test_root("breadcrumb-blockers");
    let cases = [
        "queued_behind_configure(2)",
        "queued_behind_maintenance(job=subc-maintenance-drain-watcher lane=Mutating root=/tmp/a age_ms=1)",
        "waiting_on_readers",
        "idle_workers==0(job=subc-bind-other lane=Mutating root=/tmp/b age_ms=2)",
    ];

    for blocker in cases {
        let breadcrumb = pending_bind_breadcrumb(
            RouteChannel {
                channel: 7,
                epoch: 1,
            },
            &root,
            Duration::from_secs(6),
            "subc-bind-7",
            &BindBlockerSnapshot {
                configure_state: "queued",
                configure_phase_timings: Some("artifact_owner_claim=12ms".to_string()),
                blockers: vec![blocker.to_string()],
                oldest_queued_writer_age_ms: Some(6_000),
                in_flight_readers: Vec::new(),
                in_flight_writer: None,
                reader_admissions_while_promoted_writer_waited: 0,
            },
        );
        assert!(
            breadcrumb.contains(blocker),
            "breadcrumb omitted blocker class: {breadcrumb}"
        );
        assert!(
            breadcrumb.contains("configure_phase_timings=[artifact_owner_claim=12ms]"),
            "breadcrumb omitted configure phase timings: {breadcrumb}"
        );
    }
}

#[test]
fn health_report_exposes_stall_watchdog_counters() {
    let executor = Executor::new();
    let metrics = Arc::new(DispatchPathMetrics::new());
    let app = crate::test_app();

    let report = test_health_report(&executor, &HashMap::new(), &metrics, &app);
    let stall = &report.metrics.expect("health metrics")["dispatch_path"]["stall_watchdog"];
    assert_eq!(stall["stall_count"].as_u64(), Some(0), "{stall}");
    assert!(stall["last_stall_duration_ms"].is_null(), "{stall}");
    assert_eq!(stall["active_stalls"].as_u64(), Some(0), "{stall}");
    assert_eq!(stall["captures"].as_u64(), Some(0), "{stall}");
}

#[test]
fn health_report_exposes_live_durable_log_counters() {
    let executor = Executor::new();
    let metrics = DispatchPathMetrics::new();
    let app = crate::test_app();
    let report = build_health_report(
        &HealthRollupCache::new(),
        &executor,
        &HashMap::new(),
        &metrics,
        &app,
    );
    let health = &report.metrics.expect("health metrics")["durable_log"];
    assert!(health["dropped_lines_total"].is_u64(), "{health}");
    assert!(health.get("last_write_error").is_some(), "{health}");
    assert!(health.get("failing_since").is_some(), "{health}");
    assert!(
        health["stderr_mirror"]["dropped_lines_total"].is_u64(),
        "{health}"
    );
    assert!(
        health["stderr_mirror"]["dropped_flushes_total"].is_u64(),
        "{health}"
    );
    assert!(
        health["stderr_mirror"]["best_effort"].is_boolean(),
        "{health}"
    );
}

#[test]
fn health_report_exposes_unconfigured_binding_refusal_counter() {
    let executor = Executor::new();
    let metrics = DispatchPathMetrics::new();
    let app = crate::test_app();
    let report = build_health_report(
        &HealthRollupCache::new(),
        &executor,
        &HashMap::new(),
        &metrics,
        &app,
    );
    assert!(report.metrics.expect("health metrics")["gh_speech"]
        ["unconfigured_binding_refusals_total"]
        .is_u64());
}

#[test]
fn health_report_exposes_full_sync_fallbacks() {
    let before = aft_store::sync::full_sync_fallbacks();
    let report = build_health_report(
        &HealthRollupCache::new(),
        &Executor::new(),
        &HashMap::new(),
        &DispatchPathMetrics::new(),
        &crate::test_app(),
    );
    let metrics = report.metrics.expect("health metrics");
    let fallbacks = metrics["full_sync_fallbacks"]
        .as_u64()
        .expect("fallback count");
    assert!(fallbacks >= before);
    assert_eq!(metrics["sync_mode"], aft_store::sync::mode());
    #[cfg(not(target_os = "macos"))]
    assert_eq!(fallbacks, 0);
}

#[test]
fn health_report_exposes_memory_profile_choice_and_ram() {
    let report = build_health_report(
        &HealthRollupCache::new(),
        &Executor::new(),
        &HashMap::new(),
        &DispatchPathMetrics::new(),
        &crate::test_app(),
    );
    let metrics = report.metrics.expect("health metrics");
    let profile = &metrics["memory_profile"];
    assert!(matches!(
        profile["value"].as_str(),
        Some("lean" | "balanced" | "fast")
    ));
    assert!(matches!(
        profile["source"].as_str(),
        Some("auto" | "config")
    ));
    assert!(profile.get("total_ram_bytes").is_some());
    assert!(
        profile["total_ram_bytes"].is_null()
            || profile["total_ram_bytes"]
                .as_u64()
                .is_some_and(|bytes| bytes > 0)
    );
    assert_eq!(profile.as_object().unwrap().len(), 3);
}

#[test]
fn health_report_exposes_deferred_bash_waits_in_flight() {
    let executor = Executor::new();
    let metrics = Arc::new(DispatchPathMetrics::new());
    let app = crate::test_app();
    let guard = DeferredBashWaitGuard::new(&metrics);

    let report = test_health_report(&executor, &HashMap::new(), &metrics, &app);
    assert_eq!(
        report
            .metrics
            .as_ref()
            .and_then(|metrics| metrics["dispatch_path"]["deferred_bash_waits_in_flight"].as_u64()),
        Some(1)
    );

    drop(guard);
    let report = test_health_report(&executor, &HashMap::new(), &metrics, &app);
    assert_eq!(
        report
            .metrics
            .as_ref()
            .and_then(|metrics| metrics["dispatch_path"]["deferred_bash_waits_in_flight"].as_u64()),
        Some(0)
    );
}

#[test]
fn health_report_includes_nonblocking_dispatch_liveness_for_queued_interactive() {
    let executor = Executor::with_config(crate::executor::ExecutorConfig {
        pool_size: 2,
        read_cap: 1,
        actor_cap: 1,
        heavy_permits: 2,
        drr_quantum: 1,
    });
    let (_dir_a, root_a) = test_root("health-liveness-a");
    let (_dir_b, root_b) = test_root("health-liveness-b");
    let (_dir_c, root_c) = test_root("health-liveness-c");
    executor.register_actor(root_a.clone(), test_ctx());
    executor.register_actor(root_b.clone(), test_ctx());
    executor.register_actor(root_c.clone(), test_ctx());

    let (started_tx, started_rx) = crossbeam_channel::bounded(2);
    let (release_tx, release_rx) = crossbeam_channel::bounded(2);
    let mut blockers = Vec::new();
    for (index, root) in [root_a, root_b].into_iter().enumerate() {
        let started_tx = started_tx.clone();
        let release_rx = release_rx.clone();
        blockers.push(executor.submit(
            root,
            Lane::PureRead,
            format!("health-blocker-{index}"),
            Box::new(move |_| {
                started_tx.send(index).expect("signal blocker start");
                release_rx
                    .recv_timeout(Duration::from_secs(30))
                    .expect("release blocker");
                Response::success(format!("blocker-{index}"), json!({ "ok": true }))
            }),
        ));
    }
    for _ in 0..2 {
        started_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("blocker starts");
    }

    let queued = executor.submit(
        root_c,
        Lane::PureRead,
        "queued-interactive".to_string(),
        Box::new(|_| Response::success("queued-interactive", json!({ "ok": true }))),
    );
    std::thread::sleep(Duration::from_millis(75));

    let metrics = DispatchPathMetrics::new();
    let pending_binds = HashMap::new();
    let report = test_health_report(&executor, &pending_binds, &metrics, &crate::test_app());
    let dispatch = report
        .metrics
        .as_ref()
        .and_then(|metrics| metrics.get("dispatch_liveness"))
        .expect("dispatch_liveness metric");
    assert_eq!(dispatch.get("scheduler_busy"), None);
    let report_metrics = report.metrics.as_ref().unwrap();
    // Ancillary dispatch-path telemetry may yield before the queued roots' diagnostics.
    if report_metrics["dispatch_path"]["omitted"] == true {
        assert!(report_metrics["metrics_fields_omitted"]
            .as_array()
            .unwrap()
            .contains(&json!("dispatch_path")));
        assert!(report_metrics["dispatch_path"]["bytes"].as_u64().unwrap() > 0);
    } else {
        assert_eq!(
            report_metrics["dispatch_path"]["deferred_bash_waits_in_flight"],
            0
        );
    }
    assert_eq!(dispatch["interactive"]["queued"].as_u64(), Some(1));
    assert_eq!(
        dispatch["running"]["phantom"]["interactive"].as_u64(),
        Some(0)
    );
    assert_eq!(
        dispatch["running"]["phantom"]["maintenance"].as_u64(),
        Some(0)
    );
    assert_eq!(dispatch["phantom_running_maintenance"].as_u64(), Some(0));
    assert!(dispatch["interactive"]["oldest_age_ms"].as_u64().is_some());

    for _ in 0..2 {
        release_tx.send(()).expect("release blocker");
    }
    for blocker in blockers {
        blocker
            .recv_timeout(Duration::from_secs(30))
            .expect("blocker completion response");
    }
    queued
        .recv_timeout(Duration::from_secs(30))
        .expect("queued completion response");
}

#[test]
fn health_metrics_memory_rollup_reports_per_root_and_process_totals() {
    let executor = Executor::with_config(crate::executor::ExecutorConfig {
        pool_size: 1,
        read_cap: 1,
        actor_cap: 1,
        heavy_permits: 1,
        drr_quantum: 1,
    });
    let dispatch_path_metrics = Arc::new(DispatchPathMetrics::new());
    let app = crate::test_app();
    let registry = app.lsp_child_registry();
    registry.track(std::process::id());
    let cache = HealthRollupCache::new();
    cache.request_census();
    cache.refresh(&executor, &app);
    let report = build_health_report(
        &cache,
        &executor,
        &HashMap::new(),
        &dispatch_path_metrics,
        &app,
    );
    let metrics = report.metrics.expect("health metrics present");
    let memory = metrics.get("memory").expect("memory rollup present");
    // No actors registered: ready rollup with zero roots and process totals.
    assert_eq!(memory.get("status").and_then(Value::as_str), Some("ready"));
    assert_eq!(memory.get("roots_total").and_then(Value::as_u64), Some(0));
    assert!(memory.get("total_attributed_bytes").is_some());
    assert!(memory.get("rss_bytes").is_some());
    assert!(memory
        .get("allocator_slack_bytes")
        .is_some_and(Value::is_u64));
    assert!(memory
        .get("allocator_slack_measured")
        .is_some_and(Value::is_boolean));
    assert_eq!(memory["allocator_slack_kind"], ALLOCATOR_SLACK_KIND);
    assert!(memory["last_relief_allocator_accounting_bytes"].is_u64());
    assert!(memory.get("last_relief_rss_drop_bytes").is_some());
    #[cfg(target_os = "linux")]
    {
        let stats = &memory["jemalloc"];
        assert_eq!(stats["accounting_source"], "jemalloc");
        let allocated = stats["allocated"].as_u64().unwrap();
        let active = stats["active"].as_u64().unwrap();
        let resident = stats["resident"].as_u64().unwrap();
        assert!(allocated > 0 && allocated <= active && active <= resident);
        assert!(stats["retained"].is_u64());
    }
    if memory
        .get("allocator_slack_measured")
        .and_then(Value::as_bool)
        .is_some_and(|measured| !measured)
    {
        assert_eq!(memory["allocator_slack_bytes"], 0);
    }
    // Lifecycle audit counters ride the same probe so operator drill-downs
    // and fleet leak checks read one surface.
    let runtime = metrics.get("runtime").expect("runtime counters present");
    for key in ["live_watchers", "live_actor_roots", "open_routes"] {
        assert!(
            runtime.get(key).and_then(Value::as_u64).is_some(),
            "runtime.{key} must be a number"
        );
    }
    assert_eq!(runtime["spawned_lsp_children"].as_u64(), Some(1));
    assert_eq!(runtime["lsp_children_with_deleted_cwd"].as_u64(), Some(0));

    let busy_memory = memory_rollup_metrics(None);
    assert_eq!(busy_memory["allocator_slack_bytes"], Value::Null);
    assert_eq!(
        busy_memory["allocator_slack_measured"].as_bool(),
        Some(false)
    );
    registry.untrack(std::process::id());
}

#[cfg(target_os = "linux")]
#[test]
fn linux_allocator_relief_smoke_keeps_health_fields_present() {
    let mut allocation = vec![0u8; 32 * 1024 * 1024];
    for byte in allocation.iter_mut().step_by(4096) {
        *byte = 1;
    }
    std::hint::black_box(&allocation);
    drop(allocation);
    let _relief = crate::memory::relieve_allocator_pressure();

    let executor = Executor::with_config(crate::executor::ExecutorConfig {
        pool_size: 1,
        read_cap: 1,
        actor_cap: 1,
        heavy_permits: 1,
        drr_quantum: 1,
    });
    let app = crate::test_app();
    let report = test_health_report(
        &executor,
        &HashMap::new(),
        &DispatchPathMetrics::new(),
        &app,
    );
    let memory = report
        .metrics
        .expect("health metrics present")
        .get("memory")
        .cloned()
        .expect("memory rollup present");
    assert!(memory["allocator_slack_bytes"].is_u64());
    assert!(memory["allocator_slack_measured"].is_boolean());
}

#[test]
fn cached_health_reply_is_fixed_cost_and_caps_root_detail_before_assembly() {
    fn fixture(root_count: usize) -> (Executor, Vec<tempfile::TempDir>) {
        let executor = Executor::with_config(crate::executor::ExecutorConfig {
            pool_size: 1,
            read_cap: 1,
            actor_cap: 64,
            heavy_permits: 1,
            drr_quantum: 1,
        });
        let mut dirs = Vec::with_capacity(root_count);
        for index in 0..root_count {
            let (dir, root) = test_root(&format!("health-cost-{root_count}-{index:02}"));
            let ctx = test_ctx();
            ctx.update_config(|config| {
                config.indexes.trigram = false;
                config.indexes.semantic = index % 2 != 0;
                config.indexes.callgraph = false;
                config.inspect.enabled = false;
            });
            assert!(executor.register_actor(root, ctx));
            dirs.push(dir);
        }
        (executor, dirs)
    }

    let app = crate::test_app();
    let metrics = DispatchPathMetrics::new();
    let (five, five_dirs) = fixture(5);
    let five_cache = HealthRollupCache::new();
    refresh_until_root_count(&five_cache, &five, &app, 5);
    let five_work = five_cache.root_details_assembled_for_test();
    let five_bytes = serde_json::to_vec(&build_health_report(
        &five_cache,
        &five,
        &HashMap::new(),
        &metrics,
        &app,
    ))
    .expect("serialize five-root health report")
    .len();

    let (fifty, fifty_dirs) = fixture(50);
    let fifty_cache = HealthRollupCache::new();
    refresh_until_root_count(&fifty_cache, &fifty, &app, 50);
    let fifty_work = fifty_cache.root_details_assembled_for_test();
    let report = build_health_report(&fifty_cache, &fifty, &HashMap::new(), &metrics, &app);
    let fifty_bytes = serde_json::to_vec(&report)
        .expect("serialize fifty-root health report")
        .len();
    let report_metrics = report.metrics.expect("health metrics");

    assert_eq!(report_metrics["root_count"].as_u64(), Some(50));
    for (plane, off) in [
        ("search_index", 50),
        ("semantic_index", 25),
        ("callgraph_store", 50),
    ] {
        assert_eq!(
            report_metrics["index_plane_counts"][plane],
            json!({"ready": 0, "building": 0, "unavailable": 0, "off": off, "disabled": 50 - off}),
            "{plane} counts should include roots without detail rows"
        );
    }
    let rendered_roots = report_metrics["roots"]
        .as_array()
        .expect("rendered root details")
        .len();
    let omitted_roots = report_metrics["root_details_omitted"]
        .as_u64()
        .expect("omitted root count") as usize;
    assert_eq!(rendered_roots + omitted_roots, 50);
    assert!(rendered_roots <= HEALTH_ROOT_DETAIL_CAP);
    assert_eq!(five_work, 5);
    assert_eq!(
        fifty_work, HEALTH_ROOT_DETAIL_CAP,
        "cached root detail assembly scaled with roots"
    );
    assert!(report_metrics["metrics_bytes"]
        .as_u64()
        .is_some_and(|bytes| bytes <= HEALTH_METRICS_BUDGET_BYTES as u64));
    // Each test context has its own storage, so there are fifty distinct
    // cache roots; the reply lists a bounded number and counts the rest.
    let listed_cache_roots = report_metrics["cache_roots"]
        .as_array()
        .expect("cache roots")
        .len();
    assert!(listed_cache_roots <= HEALTH_ROOT_DETAIL_CAP);
    assert_eq!(
        listed_cache_roots as u64
            + report_metrics["cache_roots_omitted"]
                .as_u64()
                .expect("omitted cache root count"),
        50
    );
    // Healthy root detail yields before the process memory evidence.
    assert_ne!(report_metrics["memory"]["omitted"], true);
    let (snapshot, _) = fifty_cache.snapshot();
    let memory = &snapshot.metrics["memory"];
    assert_eq!(memory["roots_total"].as_u64(), Some(50));
    assert_eq!(
        memory["roots"].as_object().map(serde_json::Map::len),
        Some(8)
    );
    assert!(
        fifty_bytes <= five_bytes.saturating_mul(2),
        "cached reply payload scaled with roots: five={five_bytes}, fifty={fifty_bytes}"
    );
    std::hint::black_box((five_dirs, fifty_dirs));
}

#[test]
fn health_names_roots_whose_index_store_failed_within_the_reply_budgets() {
    use crate::data_layer::surfaces::{reason, DataCheckoutProbe};
    let app = crate::test_app();
    for root_count in [1usize, 12, 50] {
        let executor = Executor::with_config(crate::executor::ExecutorConfig {
            pool_size: 1,
            read_cap: 1,
            actor_cap: 64,
            heavy_permits: 1,
            drr_quantum: 1,
        });
        let mut dirs = Vec::with_capacity(root_count);
        let mut paths = Vec::with_capacity(root_count);
        for index in 0..root_count {
            let (dir, root) = test_root(&format!("store-failed-{root_count}-{index:02}"));
            let ctx = test_ctx();
            // The index store writes under `data` in the storage folder;
            // a regular file there makes its bind fail, as a root the
            // operating system keeps the daemon out of does, while the
            // rest of the storage folder works.
            let storage = dir.path().join("storage");
            std::fs::create_dir(&storage).expect("create the storage folder");
            std::fs::write(storage.join("data"), b"").expect("block the index store");
            ctx.update_config(|config| config.storage_dir = Some(storage));
            ctx.set_canonical_cache_root(
                std::fs::canonicalize(dir.path()).expect("canonical root"),
            );
            assert!(ctx.data_checkout().is_none(), "the bind fails");
            assert!(matches!(
                ctx.probe_data_checkout(),
                Some(DataCheckoutProbe::BindFailed(_))
            ));
            paths.push((
                root.as_path().display().to_string(),
                dir.path().display().to_string(),
            ));
            assert!(executor.register_actor(root, ctx));
            dirs.push(dir);
        }
        paths.sort();
        let (roots, temp_dirs): (Vec<_>, Vec<_>) = paths.into_iter().unzip();
        let cache = HealthRollupCache::new();
        refresh_until_root_count(&cache, &executor, &app, root_count as u64);
        // The index-store errors name the storage folder under the temp
        // directory as the OS spells it, which on Windows can differ from
        // the root's canonical spelling (a short 8.3 folder name).
        let paths = fixed_health_fixture_root_names_with_aliases(&cache, &roots, &temp_dirs);
        fixed_health_fixture_store_errors(&cache);
        let report = build_health_report(
            &cache,
            &executor,
            &HashMap::new(),
            &DispatchPathMetrics::new(),
            &app,
        );
        let report_bytes = serde_json::to_vec(&report)
            .expect("serialize health report")
            .len();
        assert_eq!(report.status, HealthStatus::Degraded, "{report:?}");
        let detail = report.detail.clone().expect("a degraded detail");
        let metrics = report.metrics.expect("health metrics");

        let named = metrics["data_store_failed"].as_array().unwrap().len();
        assert!(named <= root_count.min(HEALTH_DATA_STORE_FAILED_NAMED));
        assert_eq!(metrics["data_store_failed_roots"], json!(root_count));
        assert_eq!(
            metrics["data_store_failed"],
            json!(paths[..named]
                .iter()
                .map(|path| json!({"project_root": path, "reason": reason::BIND_FAILED}))
                .collect::<Vec<_>>())
        );
        assert_eq!(
            metrics["data_store_failed_omitted"],
            json!(root_count - named)
        );
        let metrics_bytes = metrics["metrics_bytes"].as_u64().expect("metrics bytes") as usize;
        let (snapshot, _) = cache.snapshot();
        assert_eq!(
            snapshot.metrics["roots"].as_array().unwrap().len(),
            root_count,
            "failure roots must bypass the healthy-detail cap"
        );
        assert_eq!(cache.root_details_assembled_for_test(), root_count);
        assert_eq!(
            metrics_bytes,
            serde_json::to_vec(&metrics).expect("encode metrics").len()
        );
        assert!(
            report_bytes <= HEALTH_REPLY_HARD_LIMIT_BYTES,
            "whole reply: {report_bytes}"
        );
        if root_count == 12 {
            assert_eq!(metrics["roots"].as_array().unwrap().len(), root_count);
            assert_eq!(metrics["root_details_omitted"], 0);
        }

        // The detail names the same roots, in the same order, and counts
        // the rest, within its own cap.
        let names = detail
            .split_once("could not build or refresh their index store")
            .and_then(|(_, rest)| rest.split_once("; see roots[].data_store"))
            .map(|(names, _)| names)
            .unwrap_or_else(|| panic!("the detail names no failed roots: {detail}"));
        assert!(
            names.len() <= HEALTH_DATA_STORE_FAILED_DETAIL_BYTES,
            "{names}"
        );
        let detail_named = root_count.min(HEALTH_DATA_STORE_FAILED_NAMED);
        let expected = paths[..detail_named]
            .iter()
            .map(|path| format!("{path} (bind_failed)"))
            .collect::<Vec<_>>()
            .join(", ");
        let tail = if root_count > detail_named {
            format!(" and {} more", root_count - detail_named)
        } else {
            String::new()
        };
        assert_eq!(names, format!(": {expected}{tail}"));
        eprintln!(
            "failed index stores: roots={root_count} metrics_bytes={metrics_bytes} \
             detail_bytes={} report_bytes={report_bytes}",
            detail.len()
        );
        std::hint::black_box(dirs);
    }
}

#[test]
fn health_payload_exposes_root_local_query_embed_timeout_and_p50_metrics() {
    let executor = Executor::new();
    let (_dir, root) = test_root("semantic-query-embed-health");
    let ctx = test_ctx();
    aft_engine::test_bridge::search_misc::semantic_index::record_query_embed_observation_for_test(
        root.as_path(),
        120,
        false,
    );
    aft_engine::test_bridge::search_misc::semantic_index::record_query_embed_observation_for_test(
        root.as_path(),
        200,
        true,
    );
    aft_engine::test_bridge::search_misc::semantic_index::record_query_embed_observation_for_test(
        root.as_path(),
        900,
        false,
    );
    assert!(executor.register_actor(root.clone(), ctx));
    let app = crate::test_app();
    let metrics = DispatchPathMetrics::new();
    let cache = HealthRollupCache::new();

    refresh_until_root_count(&cache, &executor, &app, 1);
    let report = build_health_report(&cache, &executor, &HashMap::new(), &metrics, &app)
        .metrics
        .expect("health metrics");
    let semantic = &report["roots"][0]["semantic_index"];
    assert_eq!(semantic["query_embed_timeouts"], 1);
    assert_eq!(semantic["query_embed_p50_ms"], 200);
}

#[test]
fn health_explains_battery_pause_once_and_clears_the_note_when_filling_resumes() {
    use crate::synapse_embed::route_fixture::{Computer, Daemon, Reply};
    use std::sync::{atomic::AtomicBool, Mutex};

    const NOTE: &str = "Preparing files for search by meaning is paused until this computer is plugged in.";
    let on_battery = Arc::new(AtomicBool::new(true));
    let power = Arc::clone(&on_battery);
    let daemon = Daemon::with_computer(Arc::new(Mutex::new(Computer {
        module_version: "0.1.0-alpha.13",
        replies: Some(Arc::new(move |request| {
            (power.load(Ordering::Acquire)
                && request["method"] == "embed.batch"
                && request["params"]["can_wait"] == true)
                .then(|| {
                    Reply::Error(json!({"code":"on_battery", "message":"CPU on battery",
                        "detail":{"class":"transient", "details":{"retry_after_ms":900_000}}}))
                })
        })),
        ..Computer::with_model()
    })));
    let (dir, root) = test_root("health-battery-pause");
    std::fs::write(root.as_path().join("lib.rs"), "pub fn sample() {}\n").unwrap();
    let ctx = Arc::new(crate::test_context(
        Box::new(crate::parser::TreeSitterProvider::new()),
        crate::config::Config {
            project_root: Some(root.as_path().into()),
            storage_dir: Some(dir.path().join("storage")),
            ..crate::config::Config::default()
        },
    ));
    ctx.set_canonical_cache_root(root.as_path().to_path_buf());
    let checkout = ctx.data_checkout().expect("bound checkout");
    assert!(matches!(
        checkout.fresh_view(Duration::from_secs(30)),
        aft_engine::data_layer::runtime::Fresh::Ready(_)
    ));
    let executor = Executor::new();
    assert!(executor.register_actor(root.clone(), ctx));
    let cache = HealthRollupCache::new();
    let app = crate::test_app();
    let report_when = |status| {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let report = refresh_until_root_count(&cache, &executor, &app, 1);
            if report.metrics.as_ref().unwrap()["roots"][0]["semantic_index"]["status"] == status {
                return report;
            }
            assert!(Instant::now() < deadline, "expected {status}: {report:?}");
            std::thread::sleep(Duration::from_millis(20));
        }
    };

    let mut semantic = crate::config::SemanticBackendConfig {
        backend: crate::config::SemanticBackend::Synapse,
        model: "qwen3-embedding-0.6b-ane".into(),
        subc_connection_file: Some(daemon.path.clone()),
        route_project_root: Some(root.as_path().into()),
        ..Default::default()
    };
    checkout.configure_meaning(Some(&semantic));
    let paused = report_when("paused_on_battery");
    assert_eq!(paused.status, HealthStatus::Ok);
    assert_eq!(
        paused.detail.as_deref().unwrap_or_default().matches(NOTE).count(),
        1
    );

    on_battery.store(false, Ordering::Release);
    // Changing the semantic index's file limit starts a new fill without waiting fifteen minutes.
    semantic.max_files += 1;
    checkout.configure_meaning(Some(&semantic));
    let ready = report_when("ready");
    assert_eq!(ready.status, HealthStatus::Ok);
    assert!(!ready.detail.as_deref().unwrap_or_default().contains(NOTE));
}

#[test]
fn semantic_backend_planned_pause_is_information_but_does_not_hide_outages() {
    let executor = Executor::new();
    let (dir, root) = test_root("semantic-planned-pause-health");
    let ctx = Arc::new(crate::test_context(
        Box::new(crate::parser::TreeSitterProvider::new()),
        crate::config::Config {
            storage_dir: Some(dir.path().join("storage")),
            project_root: Some(root.as_path().into()),
            ..crate::config::Config::default()
        },
    ));
    ctx.set_canonical_cache_root(root.as_path().to_path_buf());
    let until = crate::semantic_index::unix_millis_now() + 1_399_000;
    aft_engine::test_bridge::search_misc::share_lane_pause(
        root.as_path(),
        &crate::synapse_embed::LanePause {
            lane_id: "health-planned-lane".into(),
            fingerprint: None,
            retry_after_ms: Some(1_399_000),
            paused_until_ms: until,
            reason: "Neural Engine maintenance".into(),
            cause: crate::synapse_embed::PauseCause::LanePaused,
            safe_to_retry_same_request: true,
            record_id: 0,
        },
    );
    assert!(executor.register_actor(root, ctx));
    let app = crate::test_app();
    let cache = HealthRollupCache::new();
    let report = refresh_until_root_count(&cache, &executor, &app, 1)
        .metrics
        .unwrap();
    assert_eq!(report["embedding_backend"]["available"], false);
    assert_eq!(report["embedding_backend"]["state"], "paused");
    assert_eq!(report["embedding_backend"]["pause_cause"], "lane_paused");
    assert_eq!(report["embedding_backend"]["paused_until_ms"], until);

    let (_outage_dir, outage_root) = test_root("semantic-outage-with-pause-health");
    let outage = test_ctx();
    outage.trip_semantic_refresh_circuit(1, "connection refused");
    assert!(executor.register_actor(outage_root, outage));
    let report = refresh_until_root_count(&cache, &executor, &app, 2)
        .metrics
        .unwrap();
    assert_eq!(report["embedding_backend"]["state"], "backend_unavailable");
    assert!(report["embedding_backend"]["pause_cause"].is_null());
}

#[test]
fn semantic_backend_outage_is_distinct_per_root_and_aggregated_once() {
    let executor = Executor::new();
    let (_dir, root) = test_root("semantic-backend-unavailable-health");
    let ctx = test_ctx();
    *ctx.semantic_index_status().write().unwrap() = crate::context::SemanticIndexStatus::Building {
        stage: "embedding_symbols".to_string(),
        files: Some(1),
        entries_done: Some(0),
        entries_total: Some(12),
    };
    ctx.trip_semantic_refresh_circuit(1, "connection refused by embedding backend");
    assert!(executor.register_actor(root.clone(), ctx));
    let app = crate::test_app();
    let metrics = DispatchPathMetrics::new();
    let cache = HealthRollupCache::new();

    refresh_until_root_count(&cache, &executor, &app, 1);
    let report = build_health_report(&cache, &executor, &HashMap::new(), &metrics, &app)
        .metrics
        .expect("health metrics");
    let semantic = &report["roots"][0]["semantic_index"];
    assert_eq!(semantic["status"], "backend_unavailable");
    assert_eq!(
        semantic["reason"],
        "connection refused by embedding backend"
    );
    assert!(semantic["since_ms"].is_u64());
    assert!(semantic["next_retry_ms"].is_u64());
    assert_eq!(report["embedding_backend"]["available"], false);
    assert_eq!(
        report["embedding_backend"]["last_error"],
        "connection refused by embedding backend"
    );
    assert!(report["embedding_backend"]["since_ms"].is_u64());
}

#[test]
fn cold_semantic_retry_reports_backend_unavailable_with_retry_deadline() {
    let executor = Executor::new();
    let (_dir, root) = test_root("semantic-cold-backend-unavailable-health");
    let ctx = test_ctx();
    *ctx.semantic_index_status().write().unwrap() = crate::context::SemanticIndexStatus::Building {
        stage: "waiting_for_embedding_backend: connection refused".to_string(),
        files: None,
        entries_done: None,
        entries_total: None,
    };
    aft_engine::test_bridge::search_misc::semantic::record_embedding_backend_build_failure_for_test(
        root.as_path(),
        "connection refused",
    );
    assert!(executor.register_actor(root.clone(), ctx));
    let app = crate::test_app();
    let metrics = DispatchPathMetrics::new();
    let cache = HealthRollupCache::new();

    refresh_until_root_count(&cache, &executor, &app, 1);
    let report = build_health_report(&cache, &executor, &HashMap::new(), &metrics, &app)
        .metrics
        .expect("health metrics");
    let semantic = &report["roots"][0]["semantic_index"];
    assert_eq!(semantic["status"], "backend_unavailable");
    assert_eq!(semantic["reason"], "connection refused");
    assert!(semantic["since_ms"].is_u64());
    assert!(semantic["next_retry_ms"].as_u64() > semantic["since_ms"].as_u64());
    assert_eq!(report["embedding_backend"]["available"], false);
    assert_eq!(
        report["embedding_backend"]["last_error"],
        "connection refused"
    );
}

#[test]
fn health_payload_carries_live_semantic_build_progress_only_while_running() {
    let executor = Executor::new();
    let (_dir, root) = test_root("semantic-build-progress-health");
    let ctx = test_ctx();
    let progress = crate::context::SemanticBuildProgress::default();
    progress.report(6, 12, 3);
    ctx.set_semantic_build_progress(Some(progress));
    *ctx.semantic_index_status().write().unwrap() = crate::context::SemanticIndexStatus::Building {
        stage: "embedding_symbols".to_string(),
        files: Some(1),
        entries_done: Some(6),
        entries_total: Some(12),
    };
    assert!(executor.register_actor(root.clone(), ctx.clone()));
    let app = crate::test_app();
    let metrics = DispatchPathMetrics::new();
    let cache = HealthRollupCache::new();
    refresh_until_root_count(&cache, &executor, &app, 1);
    let building = build_health_report(&cache, &executor, &HashMap::new(), &metrics, &app)
        .metrics
        .expect("health metrics");
    let semantic = &building["roots"][0]["semantic_index"];
    assert_eq!(semantic["status"], "building");
    assert_eq!(semantic["stage"], "embedding_symbols");
    assert_eq!(semantic["embedded_chunks"], 6);
    assert_eq!(semantic["total_chunks"], 12);
    assert_eq!(semantic["current_batch"], 2);
    assert_eq!(semantic["total_batches"], 4);

    ctx.set_semantic_build_progress(None);
    *ctx.semantic_index_status().write().unwrap() = crate::context::SemanticIndexStatus::ready();
    refresh_until_root_count(&cache, &executor, &app, 1);
    let ready = build_health_report(&cache, &executor, &HashMap::new(), &metrics, &app)
        .metrics
        .expect("health metrics");
    assert!(ready["roots"][0]["semantic_index"]
        .get("embedded_chunks")
        .is_none());
    assert!(ready["roots"][0]["semantic_index"]
        .get("total_chunks")
        .is_none());
}

/// Choose large-read telemetry before the first budget pass, so another
/// test's process-wide counters cannot decide whether this root fits.
fn largest_meaning_fill_health_metrics(
    large_reads: Value,
) -> (u64, serde_json::Map<String, Value>) {
    meaning_fill_health_metrics(large_reads, false)
}

// The fixture's real temp storage directories still make each project's
// index-store bind fail, which these tests rely on. Only the cached
// telemetry gets fixed project names, before rendering, so the length of
// the OS temp path cannot decide which rows or root details fit the budget.
fn fixed_health_fixture_root_names(cache: &HealthRollupCache, paths: &[String]) -> Vec<String> {
    fixed_health_fixture_root_names_with_aliases(cache, paths, &[])
}

/// As [`fixed_health_fixture_root_names`], also renaming `aliases[i]`, a
/// second spelling of `paths[i]`, to the same fixed name.
fn fixed_health_fixture_root_names_with_aliases(
    cache: &HealthRollupCache,
    paths: &[String],
    aliases: &[String],
) -> Vec<String> {
    fn rename(value: &mut Value, from: &str, to: &str) {
        match value {
            Value::String(text) => *text = text.replace(from, to),
            Value::Array(rows) => rows.iter_mut().for_each(|row| rename(row, from, to)),
            Value::Object(fields) => fields
                .values_mut()
                .for_each(|value| rename(value, from, to)),
            _ => {}
        }
    }
    let mut snapshot = cache.snapshot.write().unwrap();
    let snapshot = Arc::make_mut(&mut snapshot);
    let mut fixed = Vec::new();
    for (index, path) in paths.iter().enumerate() {
        let name = format!("/health/root-{index:03}");
        // Telemetry can spell one root several ways: the canonical form
        // (on Windows with or without the `\\?\` prefix, on macOS under
        // `/private`) beside the form the test registered. Replace every
        // spelling, longest first so a prefixed form is never left half
        // renamed, or Windows rows keep their long temp paths.
        for from in fixture_path_spellings(path, aliases.get(index)) {
            rename(&mut snapshot.metrics, &from, &name);
            if let Some(detail) = &mut snapshot.detail {
                *detail = detail.replace(&from, &name);
            }
        }
        fixed.push(name);
    }
    fixed
}

/// Replace each root's index-store error text with one fixed string. The
/// text is the operating system's own message (much longer on Windows than
/// on Linux), so like the temp path it must not decide which rows fit the
/// reply budget.
fn fixed_health_fixture_store_errors(cache: &HealthRollupCache) {
    let mut snapshot = cache.snapshot.write().unwrap();
    let snapshot = Arc::make_mut(&mut snapshot);
    if let Some(roots) = snapshot.metrics["roots"].as_array_mut() {
        for root in roots {
            if root["data_store"]["error"].is_string() {
                root["data_store"]["error"] = json!("fixture index store error");
            }
        }
    }
}

fn fixture_path_spellings(path: &str, alias: Option<&String>) -> Vec<String> {
    let mut spellings = vec![path.to_owned()];
    spellings.extend(alias.cloned());
    for spelling in spellings.clone() {
        if let Ok(canonical) = std::fs::canonicalize(&spelling) {
            spellings.push(canonical.display().to_string());
        }
    }
    for spelling in spellings.clone() {
        match spelling.strip_prefix(r"\\?\") {
            Some(plain) => spellings.push(plain.to_owned()),
            None if cfg!(windows) => spellings.push(format!(r"\\?\{spelling}")),
            None => {}
        }
    }
    spellings.sort_by(|left, right| right.len().cmp(&left.len()).then(left.cmp(right)));
    spellings.dedup();
    spellings
}

fn meaning_fill_health_metrics(
    large_reads: Value,
    fixed_roots: bool,
) -> (u64, serde_json::Map<String, Value>) {
    let executor = Executor::new();
    let (_dir, root) = test_root("meaning-fill-health-budget");
    let ctx = test_ctx();
    assert!(executor.register_actor(root.clone(), ctx.clone()));
    let app = crate::test_app();
    let dispatch = DispatchPathMetrics::new();
    let cache = HealthRollupCache::new();
    refresh_until_root_count(&cache, &executor, &app, 1);
    if fixed_roots {
        fixed_health_fixture_root_names(&cache, &[root.to_string()]);
    }
    let roots = fixture_roots(&executor);
    let indexing_roots = roots.iter().map(|root| root.as_path()).collect::<Vec<_>>();
    let mut report = super::assemble_health_report(
        &cache,
        &executor,
        &HashMap::new(),
        &dispatch,
        &app,
        |warming_roots| {
            crate::cold_build_limiter::progress::snapshot_for_roots(&indexing_roots, warming_roots)
        },
    )
    .metrics
    .expect("health metrics");
    if fixed_roots {
        // Keep the root names and their metrics fixed: Windows has no
        // FSEvents counters, and an earlier budget pass may already have
        // shortened the real roots.
        report["roots"] = json!([{
            "project_root": "/health/root-000", "state": "ready", "actor_count": 1,
            "search_index": {"status": "ready", "files": 123456},
            "semantic_index": {"status": "ready"},
            "callgraph_store": {"status": "ready", "symbols": 123456},
            "tier2": {"status": "ready", "chunks": 9999999},
            "watcher": {
                "exclusion_planning": {"status": "planned", "effective_prefixes": ["node_modules/.bun"], "matcher_generation": 2},
                "fsevents_stream_creations_total": 5,
                "invalidating_events_since_last_rescan": 547, "invalidating_events_total": 4275,
                "last_overflow_prefixes": [{"count": 512, "prefix": "node_modules/.bun"}],
                "last_rescan_at_ms": 1_794_682_252_879u64, "last_rescan_cost_ms": 2,
                "last_rescan_rss_delta_bytes": 1_884_160, "overflows_total": 1,
                "paths_after_gitignore_total": 1, "paths_dispatched_total": 1,
                "raw_events_since_last_rescan": 547, "raw_events_total": 4295,
                "rescans_user_dropped_total": 1
            },
            "bash": {"running": 0, "pending_completions": 0}
        }]);
        report
            .as_object_mut()
            .unwrap()
            .remove("root_details_reduced");
    }
    let metrics = report.as_object_mut().unwrap();
    retain_fixture_process_rows(metrics, &roots);
    metrics.insert("large_reads".into(), large_reads);
    let baseline = refresh_metrics_bytes(metrics) as u64;
    let fill = aft_engine::test_bridge::display_data::surfaces::largest_meaning_fill_health();
    let semantic = report["roots"][0]["semantic_index"]
        .as_object_mut()
        .expect("the root's semantic_index");
    for (key, value) in fill.as_object().unwrap() {
        semantic.insert(key.clone(), value.clone());
    }
    (baseline, report.as_object().unwrap().clone())
}

/// With no large reads, a one-root reply has room for the meaning fill
/// at its largest, including pending work and a backend failure.
#[test]
fn one_root_reply_fits_the_meaning_fill_at_its_largest() {
    let (baseline, mut metrics) = largest_meaning_fill_health_metrics(json!({
        "count": 0,
        "bytes": 0,
        "largest": 0,
        "whole_count": 0,
        "whole_bytes": 0,
        "sites_active": 0,
        "top": [],
    }));
    budget_health_metrics(&mut metrics);
    let bytes = metrics["metrics_bytes"].as_u64().unwrap();
    eprintln!(
        "one-root health reply: {baseline} bytes; {bytes} with the meaning fill at its largest"
    );
    assert!(bytes <= HEALTH_METRICS_BUDGET_BYTES as u64);
    assert_eq!(metrics["root_details_omitted"], 0);
    let row = &metrics["roots"][0];
    assert!(row.get("abbreviated").is_none(), "{row}");
    assert_eq!(row["semantic_index"]["files_pending"], 20_988);
    assert_eq!(row["semantic_index"]["stage"], "waiting_for_another_fill");
    assert_eq!(row["semantic_index"]["filling"], true);
}

fn seventeen_active_large_read_sites() -> Value {
    json!({
        "count": 17,
        "bytes": 85_000_000,
        "largest": 5_000_000,
        "whole_count": 17,
        "whole_bytes": 85_000_000,
        "sites_active": 17,
        "top": [
            {"site": "candidate_text", "count": 1, "bytes": 5_000_000, "largest": 5_000_000, "whole_count": 1, "whole_bytes": 5_000_000},
            {"site": "data_file", "count": 1, "bytes": 5_000_000, "largest": 5_000_000, "whole_count": 1, "whole_bytes": 5_000_000},
            {"site": "degraded_grep", "count": 1, "bytes": 5_000_000, "largest": 5_000_000, "whole_count": 1, "whole_bytes": 5_000_000},
            {"site": "exact_corpus", "count": 1, "bytes": 5_000_000, "largest": 5_000_000, "whole_count": 1, "whole_bytes": 5_000_000},
        ],
    })
}

#[test]
fn largest_meaning_fill_with_17_active_large_read_sites_abbreviates_root() {
    let large_reads = seventeen_active_large_read_sites();
    let (_, fixture) = largest_meaning_fill_health_metrics(large_reads.clone());
    for (prefix, separator) in [("/", "/"), ("C:\\", "\\")] {
        for depth in [2048, 3072] {
            let path = format!(
                "{prefix}{}health-root",
                format!("segment{separator}").repeat(depth)
            );
            let mut metrics = fixture.clone();
            // The native report can fit on Windows without abbreviation.
            // Make the root path itself exceed the budget on every platform;
            // these are report strings, so no filesystem path limit applies.
            metrics["roots"][0]["project_root"] = json!(path);
            let before = refresh_metrics_bytes(&mut metrics);
            assert!(before > HEALTH_METRICS_BUDGET_BYTES);
            let mut original_root = metrics["roots"][0].clone();
            compact_health_root(&mut original_root);
            budget_health_metrics(&mut metrics);
            let encoded = serde_json::to_vec(&metrics).unwrap();
            eprintln!(
                "17 active large-read sites, path_bytes={}, raw={before}, budgeted={}",
                path.len(),
                encoded.len()
            );
            assert!(encoded.len() <= HEALTH_METRICS_BUDGET_BYTES);
            assert_eq!(metrics["metrics_bytes"], encoded.len() as u64);
            // Large-read telemetry is a priority section: the root's path is
            // abbreviated instead of dropping it.
            assert_eq!(metrics["large_reads"], large_reads);
            assert_eq!(metrics["root_details_omitted"], 0);
            let root = &metrics["roots"][0];
            assert_eq!(root["abbreviated"], true);
            assert_eq!(root["state"], original_root["state"]);
            assert_eq!(root["actor_count"], original_root["actor_count"]);
            assert_eq!(root["semantic_index"], original_root["semantic_index"]);
            let identity = root["project_root"].as_str().unwrap();
            assert!(identity.starts_with("<blake3:"));
            assert!(identity.ends_with("/health-root"));
        }
    }
}

#[test]
fn largest_meaning_fill_that_fits_preserves_all_reader_fields() {
    let large_reads = seventeen_active_large_read_sites();
    let (_, fixture) = largest_meaning_fill_health_metrics(large_reads.clone());
    for path in ["/health-root", "C:\\health-root"] {
        for target_bytes in [12_127, HEALTH_METRICS_BUDGET_BYTES] {
            let mut root = fixture["roots"][0].clone();
            root["project_root"] = json!(path);
            compact_health_root(&mut root);
            assert_eq!(root["semantic_index"]["files_pending"], 20_988);
            assert_eq!(root["semantic_index"]["filling"], true);
            assert!(root.get("abbreviated").is_none());
            // Keep the real root and read counters, but control ancillary
            // telemetry so a below-budget reply and the exact byte limit
            // both exercise the fitting branch independently of the host.
            let mut metrics = json!({
                "actor_count": 1,
                "root_count": 1,
                "root_details_omitted": 0,
                "embedding_backend": {"available": false, "last_error": ""},
                "large_reads": large_reads,
                "roots": [root],
                "metrics_bytes": target_bytes,
            })
            .as_object()
            .unwrap()
            .clone();
            let base_bytes = encoded_health_metrics_len(&metrics);
            assert!(base_bytes < target_bytes);
            metrics["embedding_backend"]["last_error"] =
                json!("e".repeat(target_bytes - base_bytes));
            assert_eq!(refresh_metrics_bytes(&mut metrics), target_bytes);
            let expected = metrics.clone();
            budget_health_metrics(&mut metrics);
            assert_eq!(metrics, expected);
            assert_eq!(serde_json::to_vec(&metrics).unwrap().len(), target_bytes);
            eprintln!(
                "fitting largest meaning fill, path={path:?}, bytes={target_bytes}, abbreviated={}",
                metrics["roots"][0]["abbreviated"]
            );
        }
    }
}

#[test]
fn completed_tier2_pass_returns_plane_to_ready_and_advances_progress() {
    let executor = Executor::new();
    let (_dir, root) = test_root("tier2-pass-health-transition");
    let mut config = crate::config::Config::default();
    config.project_root = Some(root.as_path().to_path_buf());
    config.indexes.trigram = false;
    config.indexes.semantic = false;
    config.indexes.callgraph = false;
    config.inspect.enabled = true;
    let ctx = Arc::new(crate::test_context(
        Box::new(crate::parser::TreeSitterProvider::new()),
        config,
    ));
    ctx.inspect_manager()
        .set_tier2_in_flight_for_test(crate::inspect_category::InspectCategory::Duplicates, true);
    assert!(executor.register_actor(root.clone(), Arc::clone(&ctx)));
    let app = crate::test_app();
    let dispatch = DispatchPathMetrics::new();
    let cache = HealthRollupCache::new();

    refresh_until_root_count(&cache, &executor, &app, 1);
    let building = build_health_report(&cache, &executor, &HashMap::new(), &dispatch, &app)
        .metrics
        .expect("building health metrics");
    assert_eq!(building["roots"][0]["tier2"]["status"], "building");
    let building_progress = building["roots"][0]["tier2"]["last_progress_at_ms"]
        .as_u64()
        .expect("building progress timestamp");

    std::thread::sleep(Duration::from_millis(2));
    aft_engine::test_bridge::search_misc::record_tier2_attempt_outcome_for_test(
        &ctx.inspect_manager(),
        crate::inspect_category::InspectCategory::Duplicates,
        crate::inspect::JobOutcome::Fresh {
            payload: json!({ "count": 3 }),
        },
    );
    refresh_until_root_count(&cache, &executor, &app, 1);
    let ready = build_health_report(&cache, &executor, &HashMap::new(), &dispatch, &app)
        .metrics
        .expect("ready health metrics");
    assert_eq!(ready["roots"][0]["tier2"]["status"], "ready");
    assert!(
        ready["roots"][0]["tier2"]["last_progress_at_ms"]
            .as_u64()
            .expect("ready progress timestamp")
            > building_progress
    );
}

#[test]
fn display_health_stays_inside_existing_budget() {
    let display = display_health();
    let mut metrics = json!({
        "display": display,
        "roots": (0..100).map(|i| json!({
            "project_root": format!("/workspace/{i}/{}", "long-path".repeat(20)),
            "state": "ready", "search_index": {"status": "ready"},
            "semantic_index": {"status": "ready"}, "callgraph_store": {"status": "ready"},
            "tier2": {"status": "ready"}
        })).collect::<Vec<_>>()
    })
    .as_object()
    .unwrap()
    .clone();
    budget_health_metrics(&mut metrics);
    assert_eq!(metrics["display"], display);
    assert!(metrics["root_details_omitted"].as_u64().unwrap() > 0);
    assert!(encoded_health_metrics_len(&metrics) <= HEALTH_METRICS_BUDGET_BYTES);
}

#[test]
fn budgeted_health_metrics_fit_subc_headroom_with_many_roots() {
    let long_segment = "root-segment".repeat(18);
    let roots = (0..71)
        .map(|index| {
            json!({
                "project_root": format!("/synthetic/{index:02}/{long_segment}"),
                "state": "ready",
                "search_index": { "status": "ready", "since_ms": 1, "last_progress_at_ms": 1 },
                "semantic_index": { "status": "ready", "since_ms": 1, "last_progress_at_ms": 1 },
                "callgraph_store": { "status": "ready", "since_ms": 1, "last_progress_at_ms": 1 },
                "tier2": { "status": "ready", "since_ms": 1, "last_progress_at_ms": 1 },
            })
        })
        .collect::<Vec<_>>();
    let ledger = (0..3)
        .map(|index| {
            json!({
                "domain": "callgraph_refresh",
                "root_id": format!("/very/long/root/{index}/{long_segment}"),
                "logical_bytes": 1024,
                "physical_bytes": 2048,
            })
        })
        .collect::<Vec<_>>();
    let mut metrics = json!({
        "actor_count": 71,
        "bus": {"connected": false, "connects": u64::MAX, "published": u64::MAX,
            "publish_failures": u64::MAX, "last_error": "bus_consumer_disconnected"},
        "root_count": 71,
        "route_ownership_summary": {"scope_watch": {
            "watches": 16, "watched": 4096, "polled": usize::MAX,
            "opens": u64::MAX, "fallbacks": u64::MAX,
            "descriptions": u64::MAX, "drift_repairs": u64::MAX,
            "verifications": u64::MAX, "skipped_grant_rows": u64::MAX,
            "skipped_held_rows": u64::MAX, "poll_keys": usize::MAX,
            "confirmed_cleanup": usize::MAX,
        }},
        "root_details_omitted": 0,
        "embedding_backend": { "available": true, "last_error": null, "since_ms": null },
        "write_ledger_top_10m": ledger,
        "roots": roots,
        // Every large-read site at its widest, so the entry's worst
        // size is part of the budget this test checks.
        "large_reads": aft_engine::test_bridge::search_misc::large_read::widest_health_for_test(),
    })
    .as_object()
    .expect("metrics object")
    .clone();

    #[cfg(target_os = "linux")]
    metrics.insert(
        "memory".into(),
        json!({
            "jemalloc": {
                "accounting_source": "jemalloc",
                "allocated": u64::MAX,
                "active": u64::MAX,
                "resident": u64::MAX,
                "retained": u64::MAX,
            }
        }),
    );
    budget_health_metrics(&mut metrics);
    let encoded =
        serde_json::to_vec(&Value::Object(metrics.clone())).expect("encode budgeted metrics");
    eprintln!(
        "health metrics with all 17 large-read sites at u64::MAX: {} bytes; large_reads: {} bytes",
        encoded.len(),
        serde_json::to_vec(&metrics["large_reads"]).unwrap().len()
    );
    assert!(
        encoded.len() <= 12 * 1024,
        "health metrics exceeded SUBC headroom: {} bytes",
        encoded.len()
    );
    assert_eq!(metrics["actor_count"], 71);
    assert_eq!(metrics["bus"]["published"], u64::MAX);
    #[cfg(target_os = "linux")]
    assert_eq!(
        metrics["memory"]["jemalloc"]["accounting_source"],
        "jemalloc"
    );
    // Large-read telemetry is a priority section: ordinary ready root rows
    // yield before it, even with every site at its widest.
    assert_eq!(
        metrics["large_reads"],
        aft_engine::test_bridge::search_misc::large_read::widest_health_for_test()
    );
    assert_eq!(metrics["root_count"], 71);
    assert!(metrics["embedding_backend"].is_object());
    // Grouping ordinary roots leaves room for the compacted ledger rows.
    assert_eq!(metrics["write_ledger_top_10m"].as_array().unwrap().len(), 3);
    assert_eq!(
        metrics["metrics_bytes"].as_u64(),
        Some(encoded.len() as u64)
    );
}

#[test]
fn budget_compacts_write_ledger_roots_without_dropping_rows() {
    let long_prefix = "nested-root/".repeat(700);
    let mut metrics = json!({
        "actor_count": 0,
        "root_count": 0,
        "root_details_omitted": 0,
        "embedding_backend": { "available": false, "last_error": "connection refused", "since_ms": 1 },
        "write_ledger_top_10m": [
            { "domain": "callgraph_refresh", "root_id": format!("/{long_prefix}project-a"), "logical_bytes": 1, "physical_bytes": 2 },
            { "domain": "semantic_compaction", "root_id": format!("/{long_prefix}project-b"), "logical_bytes": 3, "physical_bytes": 4 },
        ],
        "roots": [],
    })
    .as_object()
    .expect("metrics object")
    .clone();

    budget_health_metrics(&mut metrics);
    let encoded =
        serde_json::to_vec(&Value::Object(metrics.clone())).expect("encode budgeted metrics");
    assert!(encoded.len() <= HEALTH_METRICS_BUDGET_BYTES);
    let rows = metrics["write_ledger_top_10m"]
        .as_array()
        .expect("write ledger rows");
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["root_id"], "project-a");
    assert_eq!(rows[1]["root_id"], "project-b");
    assert_eq!(metrics["embedding_backend"]["available"], false);
    assert_eq!(
        metrics["metrics_bytes"].as_u64(),
        Some(encoded.len() as u64)
    );
}

#[test]
fn cached_health_reply_exposes_snapshot_age_and_counter_coverage() {
    let executor = Executor::with_config(crate::executor::ExecutorConfig {
        pool_size: 1,
        read_cap: 1,
        actor_cap: 1,
        heavy_permits: 1,
        drr_quantum: 1,
    });
    let (_dir, root) = test_root("health-snapshot-age-coverage");
    let ctx = test_ctx();
    let watcher = ctx.watcher_counters();
    use aft_engine::test_bridge::search_misc::watcher_backend::counters::{
        WatcherExclusionPlanningSnapshot, WatcherOverflowPrefix,
    };
    watcher.set_exclusion_planning(WatcherExclusionPlanningSnapshot::new(
        7,
        8,
        8,
        "exhausted",
        Some("io_deadline"),
    ));
    watcher.note_fsevents_stream_creation();
    watcher.note_raw_event();
    watcher.note_raw_event();
    watcher.note_invalidating_event();
    watcher.note_paths_after_gitignore(7);
    watcher.note_paths_dispatched(6);
    watcher.note_overflow(
        crate::watcher_filter::RescanReason::UserDropped,
        vec![WatcherOverflowPrefix::new(
            "packages/opencode-plugin".to_string(),
            23,
        )],
    );
    assert_eq!(
        watcher
            .begin_rescan(crate::watcher_filter::RescanReason::UserDropped)
            .raw_events(),
        2
    );
    watcher.finish_rescan(42, Some(-4096));
    watcher.note_raw_event();
    assert!(executor.register_actor(root.clone(), ctx));
    let app = crate::test_app();
    let metrics = DispatchPathMetrics::new();
    let cache = HealthRollupCache::new();
    refresh_until_root_count(&cache, &executor, &app, 1);
    std::thread::sleep(Duration::from_millis(2));

    let absent = build_health_report(&cache, &executor, &HashMap::new(), &metrics, &app)
        .metrics
        .expect("health metrics");
    assert!(absent["snapshot_age_ms"].is_u64());
    assert_eq!(absent["callgraph_repair_roots_annotated"].as_u64(), Some(0));
    assert_eq!(absent["callgraph_repair_roots_total"].as_u64(), Some(1));
    let watcher = &absent["roots"][0]["watcher"];
    assert_eq!(watcher["exclusion_planning"]["status"], "exhausted");
    assert_eq!(watcher["exclusion_planning"]["matcher_generation"], 7);
    assert_eq!(watcher["exclusion_planning"]["attempts"], 8);
    assert_eq!(watcher["exclusion_planning"]["attempt_limit"], 8);
    assert_eq!(watcher["exclusion_planning"]["last_failure"], "io_deadline");
    assert_eq!(watcher["raw_events_total"].as_u64(), Some(3));
    assert_eq!(watcher["raw_events_since_last_rescan"].as_u64(), Some(1));
    assert_eq!(watcher["invalidating_events_total"].as_u64(), Some(1));
    assert_eq!(watcher["paths_after_gitignore_total"].as_u64(), Some(7));
    assert_eq!(watcher["paths_dispatched_total"].as_u64(), Some(6));
    assert_eq!(watcher["fsevents_stream_creations_total"].as_u64(), Some(1));
    assert_eq!(watcher["overflows_total"].as_u64(), Some(1));
    assert!(watcher.get("overflows_during_rescan").is_none());
    assert_eq!(
        watcher["last_overflow_prefixes"][0]["prefix"].as_str(),
        Some("packages/opencode-plugin")
    );
    assert_eq!(
        watcher["last_overflow_prefixes"][0]["count"].as_u64(),
        Some(23)
    );
    assert!(watcher.get("rescans_kernel_dropped_total").is_none());
    assert_eq!(watcher["rescans_user_dropped_total"].as_u64(), Some(1));
    assert!(watcher.get("rescans_unknown_total").is_none());
    assert!(watcher["last_rescan_at_ms"].is_u64());
    assert_eq!(watcher["last_rescan_cost_ms"].as_u64(), Some(42));
    assert_eq!(watcher["last_rescan_rss_delta_bytes"].as_i64(), Some(-4096));

    let _project_key = crate::root_identity::key::artifact_cache_key(root.as_path());
    refresh_until_root_count(&cache, &executor, &app, 1);
    let measured_zero = build_health_report(&cache, &executor, &HashMap::new(), &metrics, &app)
        .metrics
        .expect("health metrics");
    assert_eq!(
        measured_zero["callgraph_repair_roots_annotated"].as_u64(),
        Some(1)
    );
    assert_eq!(
        measured_zero["callgraph_repair_roots_total"].as_u64(),
        Some(1)
    );
    assert!(measured_zero["roots"][0]
        .get("callgraph_repair_entries_60s")
        .is_none());
}

fn standing_config(root: &std::path::Path, storage: &std::path::Path) -> crate::config::Config {
    crate::config::Config {
        project_root: Some(root.to_path_buf()),
        storage_dir: Some(storage.to_path_buf()),
        index: crate::config::IndexConfig {
            roots: vec![crate::config::IndexRootConfig {
                path: root.display().to_string(),
                indexes: vec![crate::config::IndexKind::Search],
            }],
        },
        ..crate::config::Config::default()
    }
}

fn register_standing_health_actor(
    executor: &Executor,
    app: &Arc<App>,
    root: &std::path::Path,
    config: crate::config::Config,
) {
    let root_id = ProjectRootId::from_path(root).expect("test root identity");
    let ctx = Arc::new(crate::context::AppContext::from_app(
        Arc::clone(app),
        config,
    ));
    ctx.set_canonical_cache_root(root.to_path_buf());
    assert!(executor.register_actor(root_id, ctx));
}

fn assert_standing_health_preserves_legacy_memo(old_entry: bool) {
    assert!(crate::developer_tools::git_usable());
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("repository");
    let storage = directory.path().join("storage");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir(&storage).unwrap();
    std::fs::write(root.join("lib.rs"), "pub fn health_fixture() {}\n").unwrap();
    let git = |args: &[&str]| {
        let output = crate::git_test_support::git_command()
            .current_dir(&root)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "health fixture git: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output
    };
    git(&["init", "-q"]);
    git(&["add", "."]);
    git(&[
        "-c",
        "user.name=Health fixture",
        "-c",
        "user.email=fixture@example.invalid",
        "commit",
        "-q",
        "-m",
        "health fixture",
    ]);
    let root = std::fs::canonicalize(&root).unwrap();
    let commit = String::from_utf8(git(&["rev-parse", "HEAD"]).stdout)
        .unwrap()
        .trim()
        .to_string();
    let memo_root = if old_entry {
        root.clone()
    } else {
        directory.path().join("another-root")
    };
    std::fs::create_dir_all(&memo_root).unwrap();
    let memo = storage.join("cache-keys.json");
    std::fs::write(
        &memo,
        serde_json::to_vec(&json!({ (memo_root.to_string_lossy().to_string()): {
            "key": aft_engine::test_bridge::search_misc::artifact_key_from_git_identity(&commit),
            "git_root_commit": commit, "recorded_at_ms": 0
        }}))
        .unwrap(),
    )
    .unwrap();
    filetime::set_file_mtime(&memo, filetime::FileTime::from_unix_time(60, 0)).unwrap();
    let before = (
        std::fs::read(&memo).unwrap(),
        std::fs::metadata(&memo).unwrap().modified().unwrap(),
    );
    let app = crate::test_app();
    let executor = Executor::new();
    register_standing_health_actor(&executor, &app, &root, standing_config(&root, &storage));
    let metrics = DispatchPathMetrics::new();
    let report = test_health_report(&executor, &HashMap::new(), &metrics, &app);
    let report = report.metrics.unwrap();
    let row = report["roots"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["standing_entry"] == root.display().to_string())
        .unwrap();
    assert!(
        row.get("standing_refusal").is_none(),
        "the fixture must complete identity observation"
    );
    let after = (
        std::fs::read(&memo).unwrap(),
        std::fs::metadata(&memo).unwrap().modified().unwrap(),
    );
    assert_eq!(
        after, before,
        "health changed legacy memo bytes or mtime (old entry: {old_entry})"
    );
    assert!(
        aft_engine::test_bridge::search_misc::read_root_identity(&root, &storage)
            .unwrap()
            .is_none()
    );
}

#[test]
fn standing_health_probe_does_not_write_legacy_memo() {
    assert_standing_health_preserves_legacy_memo(false);
}

#[test]
fn standing_health_lookup_does_not_refresh_legacy_memo() {
    assert_standing_health_preserves_legacy_memo(true);
}

#[test]
fn standing_health_and_memory_reuse_existing_per_root_tables() {
    let storage = tempfile::tempdir().expect("storage directory");
    let root = tempfile::tempdir().expect("standing root");
    let mut config = standing_config(root.path(), storage.path());
    config.indexes.trigram = false;
    config.indexes.semantic = false;
    config.indexes.callgraph = false;
    config.inspect.enabled = false;
    let standing = crate::standing_roots::StandingRoots::default();
    standing
        .reconcile(&config)
        .expect("pin configured standing root");
    let entry = standing
        .entries()
        .into_iter()
        .next()
        .expect("configured standing entry");

    let app = crate::test_app();
    let executor = Executor::new();
    register_standing_health_actor(&executor, &app, root.path(), config.clone());
    let metrics = DispatchPathMetrics::new();
    let report = test_health_report(&executor, &HashMap::new(), &metrics, &app);
    let metrics = report.metrics.expect("health metrics");
    assert_eq!(
        metrics["healthy_roots"], 1,
        "standing does not mean unhealthy"
    );
    let root_row = metrics["roots"]
        .as_array()
        .and_then(|rows| {
            rows.iter()
                .find(|row| row["standing_entry"] == json!(entry.literal_path))
        })
        .expect("standing health row");
    assert_eq!(root_row["standing"], true);
    assert!(root_row.get("standing_refusal").is_none());

    let memory = &metrics["memory"];
    assert_eq!(memory["roots_total"].as_u64(), Some(1));
    assert_eq!(memory["roots"][entry.artifact_key]["standing"], true);
    assert!(memory["roots"]
        .get(&root.path().display().to_string())
        .is_none());
}

#[cfg(unix)]
#[test]
fn standing_health_names_resolved_path_drift_without_re_recording() {
    assert_standing_health_names_resolved_path_drift(false);
}

#[cfg(unix)]
#[test]
fn standing_health_names_resolved_path_drift_with_long_temp_paths() {
    assert_standing_health_names_resolved_path_drift(true);
}

#[cfg(unix)]
fn assert_standing_health_names_resolved_path_drift(long_paths: bool) {
    let parent = tempfile::tempdir().expect("standing fixture parent");
    let mut base = parent.path().to_path_buf();
    if long_paths {
        // Repeated directory paths force budget pressure even with a short
        // system temp directory, so ancillary telemetry must yield.
        // Each component stays below NAME_MAX and complete paths stay below
        // macOS's PATH_MAX.
        while base.as_os_str().len() < 700 {
            base.push("standing-health-resolved-path-drift-".repeat(2));
        }
        std::fs::create_dir_all(&base).expect("long standing fixture parent");
    }
    let directory = || {
        tempfile::Builder::new()
            .tempdir_in(&base)
            .expect("standing directory")
    };
    // Keep the database short so SQLite's path limit does not prevent the
    // long-path variant from reaching health budgeting.
    let storage = tempfile::tempdir().expect("standing storage directory");
    let original = directory();
    let retargeted = directory();
    let link = base.join("standing-link");
    std::os::unix::fs::symlink(original.path(), &link).expect("initial standing symlink");
    let config = standing_config(&link, storage.path());
    let literal_path = config.index.roots[0].path.clone();
    let standing = crate::standing_roots::StandingRoots::default();
    standing
        .reconcile(&config)
        .expect("pin original resolved path");
    let before = {
        let conn = crate::db::open(&storage.path().join("aft.db")).expect("standing database");
        crate::db::standing_roots::get_standing_root(&conn, &literal_path)
            .expect("read original record")
            .expect("original record exists")
    };

    let app = crate::test_app();
    let executor = Executor::new();
    register_standing_health_actor(&executor, &app, original.path(), config.clone());
    std::fs::remove_file(&link).expect("replace standing symlink");
    std::os::unix::fs::symlink(retargeted.path(), &link).expect("retarget standing symlink");

    let cache = HealthRollupCache::new();
    let mut unbudgeted = None;
    // The setup snapshot uses the same bounded actor-contention retry as
    // the health report below; all drift assertions still use real data.
    health_report_after_scheduler_contention("standing drift setup", || {
        unbudgeted = build_health_diagnostic_rollup(&cache, &executor, &app);
        HealthReport {
            status: HealthStatus::Degraded,
            detail: unbudgeted
                .is_none()
                .then(|| EXECUTOR_SCHEDULER_CONTENTION_DETAIL.into()),
            metrics: None,
            summary: None,
        }
    });
    let unbudgeted = unbudgeted.expect("standing diagnostic rollup");
    let mut project = unbudgeted.metrics.as_object().unwrap().clone();
    project.retain(|key, _| HEALTH_PROJECT_FIELDS.contains(&key.as_str()));
    for root in project["roots"].as_array_mut().unwrap() {
        compact_health_root(root);
    }
    let project_bytes = encoded_health_metrics_len(&project);

    let metrics = DispatchPathMetrics::new();
    // A loaded runner can report scheduler contention instead of the root
    // rows; wait that out like the other health tests do.
    let report = health_report_after_scheduler_contention(
        "standing_health_names_resolved_path_drift_without_re_recording",
        || test_health_report(&executor, &HashMap::new(), &metrics, &app),
    );
    assert_eq!(report.status, HealthStatus::Degraded);
    let report_summary = format!("status={:?} detail={:?}", report.status, report.detail);
    let metrics = report.metrics.expect("health metrics");
    let root_row = metrics["roots"]
        .as_array()
        .and_then(|rows| {
            rows.iter()
                .find(|row| row["standing"] == true)
        })
        .unwrap_or_else(|| {
            panic!(
                "drifted standing health row: {report_summary} row_count={:?} roots={} metrics={metrics}",
                metrics["roots"].as_array().map(Vec::len),
                metrics["roots"],
            )
        });
    assert_eq!(root_row["standing"], true);
    if root_row["abbreviated"] == true {
        // An abbreviated row keeps a path of up to 160 bytes as it is and
        // replaces a longer one with its digest plus basename.
        let identity = root_row["standing_entry"].as_str().unwrap();
        assert_eq!(identity, abbreviated_health_path(&literal_path));
        assert!(identity.ends_with("/standing-link"));
    } else {
        assert_eq!(root_row["standing_entry"], literal_path);
    }
    if long_paths {
        // Process telemetry cannot force a path abbreviation by itself;
        // the separate project ceiling can, while retaining refusal facts.
        assert_eq!(
            root_row["abbreviated"] == true,
            project_bytes > HEALTH_PROJECT_BUDGET_BYTES,
            "unbudgeted project bytes={project_bytes}"
        );
    }
    assert_eq!(metrics["root_details_omitted"], 0);
    assert!(metrics["metrics_bytes"].as_u64().unwrap() <= HEALTH_METRICS_BUDGET_BYTES as u64);
    let refusal = root_row["standing_refusal"]
        .as_str()
        .expect("named drift refusal");
    assert!(refusal.contains("resolved-path-drift refusal"));
    assert!(refusal.contains("resolved_target"));

    let conn = crate::db::open(&storage.path().join("aft.db")).expect("standing database");
    let after = crate::db::standing_roots::get_standing_root(&conn, &literal_path)
        .expect("read retained record")
        .expect("retained record exists");
    assert_eq!(after.resolved_target, before.resolved_target);
}

#[test]
fn placeholder_memory_census_carries_process_io() {
    // A cache that has not refreshed yet serves the placeholder census.
    let census = HealthRollupCache::new().memory_census();
    assert_eq!(census["roots"], Value::Null, "{census}");
    for io in [&census["process_io"], &census["process"]["process_io"]] {
        assert!(io["available"].is_boolean(), "{census}");
        assert!(io["sampled_at_ms"].is_u64(), "{census}");
    }
}

#[test]
fn health_report_carries_filesystem_helper_limits_and_replacements() {
    let report = test_health_report(
        &Executor::new(),
        &HashMap::new(),
        &DispatchPathMetrics::new(),
        &crate::test_app(),
    );
    let metrics = report.metrics.expect("health metrics");
    let helpers = &metrics["filesystem_helpers"];
    assert_eq!(helpers["pool_size"], 8);
    assert_eq!(helpers["thread_cap"], 64);
    match helpers["status"].as_str() {
        Some("unavailable") => {
            assert!(matches!(
                helpers["reason"].as_str(),
                Some("state_busy" | "state_poisoned")
            ));
            assert!(helpers.get("live").is_none());
            return;
        }
        Some("not_started" | "ready") => {}
        status => panic!("unexpected helper health status: {status:?}"),
    }
    for field in [
        "live",
        "idle",
        "usable",
        "abandoned",
        "spawned_total",
        "abandoned_total",
        "replacements_total",
        "cap_hits_total",
        "queue_timeouts_total",
    ] {
        assert!(
            helpers[field].is_u64(),
            "missing helper health field: {field}"
        );
    }
}

#[test]
fn health_report_carries_process_io_and_write_ledger_top_writers() {
    let app = crate::test_app();
    let executor = Executor::new();
    let metrics = DispatchPathMetrics::new();
    let report = test_health_report(&executor, &HashMap::new(), &metrics, &app);
    let metrics = report.metrics.expect("health metrics");
    let io = metrics.get("process_io").expect("process_io field");
    assert!(io["available"].is_boolean());
    assert!(io["sampled_at_ms"].is_u64());
    if io["available"].as_bool() == Some(true) {
        assert!(io["diskio_bytes_read"].is_u64());
        assert!(io["diskio_bytes_written"].is_u64());
        assert!(io["logical_bytes_written"].is_u64());
    } else {
        assert!(io.get("diskio_bytes_read").is_none());
        assert!(io.get("diskio_bytes_written").is_none());
        assert!(io.get("logical_bytes_written").is_none());
    }
    assert!(metrics["write_ledger_top_10m"].is_array());
}
