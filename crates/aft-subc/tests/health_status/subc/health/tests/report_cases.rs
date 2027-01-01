#[test]
fn health_self_size_uses_one_borrowed_traversal() {
    let mut metrics = serde_json::json!({"roots":[{"path":"é\\\"","detail":"x".repeat(4096)}]})
        .as_object()
        .unwrap()
        .clone();
    super::HEALTH_SIZE_WORK.with(|work| *work.borrow_mut() = (0, 0));
    let bytes = super::refresh_metrics_bytes(&mut metrics);
    let work = super::HEALTH_SIZE_WORK.with(|work| *work.borrow());
    eprintln!(
        "health sizing: traversals={} temporary_serialized_bytes={}",
        work.0, work.1
    );
    assert_eq!(bytes, serde_json::to_vec(&metrics).unwrap().len());
    assert_eq!(
        work,
        (1, 0),
        "one borrowed traversal and no serialized buffer"
    );
}

fn legacy_health_budget(metrics: &mut serde_json::Map<String, serde_json::Value>) {
    use serde_json::json;
    let mut ledger_compacted = false;
    loop {
        metrics.insert("metrics_bytes".into(), json!(0));
        let mut bytes = 0;
        for _ in 0..4 {
            bytes = serde_json::to_vec(&serde_json::Value::Object(metrics.clone()))
                .unwrap()
                .len();
            if metrics["metrics_bytes"].as_u64() == Some(bytes as u64) {
                break;
            }
            metrics.insert("metrics_bytes".into(), json!(bytes));
        }
        if bytes <= super::HEALTH_METRICS_BUDGET_BYTES {
            return;
        }
        if metrics
            .get_mut("roots")
            .and_then(serde_json::Value::as_array_mut)
            .is_some_and(|roots| roots.pop().is_some())
        {
            let omitted = metrics
                .get("root_details_omitted")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0)
                .saturating_add(1);
            metrics.insert("root_details_omitted".into(), json!(omitted));
            continue;
        }
        if !ledger_compacted {
            super::compact_write_ledger_root_ids(metrics);
            ledger_compacted = true;
            continue;
        }
        return;
    }
}

/// A cache recovery can clear a context's unavailable reason at any
/// moment. The health rollup reads it once per context, so a recovery
/// landing right after the read cannot panic the health worker, and the
/// next refresh reads the new state.
#[test]
fn health_cache_codes_survive_a_recovery_between_reads() {
    let temp = tempfile::tempdir().unwrap();
    let ctx = crate::test_context(
        Box::new(crate::parser::TreeSitterProvider::new()),
        crate::config::Config {
            storage_dir: Some(temp.path().join("storage")),
            ..Default::default()
        },
    );
    // Each read returns the reason once, then the recovered state. The
    // description also resolves the cache root, mirroring the tick's
    // once-per-context read of both together.
    let reads = std::sync::atomic::AtomicUsize::new(0);
    let recovering = |ctx: &AppContext| {
        (reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0).then(|| {
            (
                ctx.cache_dir(),
                "cache_dir_unavailable: volume missing".to_string(),
            )
        })
    };
    let refresh = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        super::cache_unavailable_codes(std::iter::once(&ctx), &recovering)
    }));
    let codes = refresh.expect("a recovery between reads panicked the health refresh");
    assert_eq!(
        codes.get(&ctx.cache_dir()).copied(),
        Some(crate::root_cache::CACHE_DIR_UNAVAILABLE)
    );
    // The next refresh runs and sees the recovered state.
    assert!(super::cache_unavailable_codes(std::iter::once(&ctx), &recovering).is_empty());
}

#[test]
fn health_budget_drops_long_cache_root_paths_and_counts_them() {
    use serde_json::json;
    let long = |index: usize| format!("/{}/{index}", "cache-volume".repeat(200));
    let mut metrics = json!({
        "cache_roots": (0..8).map(long).collect::<Vec<_>>(),
        "cache_roots_omitted": 0,
        "cache_unavailable": (0..4)
            .map(|index| (long(index), "cache_dir_unavailable"))
            .collect::<std::collections::BTreeMap<_, _>>(),
        "cache_unavailable_omitted": 0,
    })
    .as_object()
    .unwrap()
    .clone();
    super::budget_health_metrics(&mut metrics);
    let bytes = serde_json::to_vec(&metrics).unwrap().len();
    assert!(bytes <= super::HEALTH_METRICS_BUDGET_BYTES, "{bytes}");
    assert_eq!(metrics["metrics_bytes"].as_u64(), Some(bytes as u64));
    let listed = metrics["cache_roots"].as_array().unwrap().len() as u64;
    assert_eq!(listed + metrics["cache_roots_omitted"].as_u64().unwrap(), 8);
    let unavailable = metrics["cache_unavailable"].as_object().unwrap().len() as u64;
    assert_eq!(
        unavailable + metrics["cache_unavailable_omitted"].as_u64().unwrap(),
        4
    );
    // Unavailable roots are trimmed first: they repeat paths already
    // counted in cache_roots.
    assert_eq!(unavailable, 0);
}

#[test]
fn health_lsp_summary_bounds_long_roots_before_json_and_keeps_all_totals() {
    use crate::lsp::manager::ApplicabilityMetrics;
    let applicability_by_root = (0..72)
        .map(|i| {
            let n = i as u64 + 1;
            (
                format!("/{}root-{i:02}", "long-directory/".repeat(100)),
                ApplicabilityMetrics {
                    hits: n,
                    misses: n,
                    coalesced_hits: n,
                    invalidations: [("config", n)].into_iter().collect(),
                    retained_content_batches: n,
                    retained_topology_batches: n,
                    warm_validations: n,
                    warm_validation_micros: n,
                    warm_validation_dependency_count: n as usize,
                    dependency_count: n as usize,
                    full_walks: n,
                    full_walk_micros: if i < 2 { 10_000 } else { n },
                    absorbed_triggers: n,
                },
            )
        })
        .collect();
    let census = crate::lifecycle_census::LifecycleCensusSnapshot {
        lsp: crate::lifecycle_census::LspCensus {
            capacity_refusals: 3,
            applicability_by_root,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut metrics = json!({});
    insert_lifecycle_metrics(&mut metrics, census.clone());
    // Other consumers must still be able to look up any of the roots.
    assert_eq!(census.lsp.applicability_by_root.len(), 72);
    let lsp = metrics["lsp"].clone();
    assert_eq!(lsp["capacity_refusals"], 3);
    assert_eq!(lsp["applicability_roots_total"], 72);
    assert_eq!(lsp["applicability_roots_omitted"], 66);
    let roots = lsp["applicability_by_root"].as_object().unwrap();
    assert_eq!(roots.len(), 6);
    for i in [0, 1, 68, 69, 70, 71] {
        assert!(roots
            .keys()
            .any(|path| path.ends_with(&format!("/root-{i:02}"))));
    }
    for path in roots.keys() {
        assert!(path.starts_with("<blake3:"));
        assert!(path.len() < 160);
    }
    let totals = &lsp["applicability_totals"];
    for field in [
        "hits",
        "misses",
        "coalesced_hits",
        "retained_content_batches",
        "retained_topology_batches",
        "warm_validations",
        "warm_validation_micros",
        "warm_validation_dependency_count",
        "dependency_count",
        "full_walks",
        "absorbed_triggers",
    ] {
        assert_eq!(totals[field], 2628, "{field} must include omitted roots");
    }
    assert_eq!(totals["full_walk_micros"], 22625);
    assert_eq!(totals["invalidations"], json!({"config": 2628}));
    let metrics = metrics.as_object_mut().unwrap();
    budget_health_metrics(metrics);
    assert_eq!(
        metrics["lsp"], lsp,
        "the bounded LSP summary must fit intact"
    );
    assert!(serde_json::to_vec(metrics).unwrap().len() <= HEALTH_METRICS_BUDGET_BYTES);
}

#[test]
fn health_lsp_summary_orders_cost_then_misses_and_saturates_totals() {
    let lsp = crate::lifecycle_census::LspCensus {
        applicability_by_root: (0..8)
            .map(|i| {
                (
                    format!("/root-{i}"),
                    crate::lsp::manager::ApplicabilityMetrics {
                        full_walk_micros: u64::MAX,
                        misses: i,
                        hits: u64::MAX,
                        invalidations: [("config", u64::MAX)].into_iter().collect(),
                        ..Default::default()
                    },
                )
            })
            .collect(),
        ..Default::default()
    };
    let summary = health_lsp_metrics(lsp);
    assert_eq!(summary["applicability_roots_omitted"], 2);
    let roots = summary["applicability_by_root"].as_object().unwrap();
    assert_eq!(roots.len(), 6);
    assert!(!roots.contains_key("/root-0"));
    assert!(!roots.contains_key("/root-1"));
    assert_eq!(
        summary["applicability_totals"]["full_walk_micros"],
        u64::MAX
    );
    assert_eq!(summary["applicability_totals"]["hits"], u64::MAX);
    assert_eq!(
        summary["applicability_totals"]["invalidations"]["config"],
        u64::MAX
    );
}

#[test]
fn health_root_compaction_keeps_nondefaults_and_complete_failures() {
    let mut root = json!({
        "project_root": "/project", "actor_count": 1, "state": "busy",
        "watcher": {"raw_events_total": 0, "directory_arrivals_total": 7,
            "last_rescan_rss_delta_bytes": -4096, "last_overflow_prefixes": [], "exclusion_planning": null},
        "bash": {"running": 0, "pending_completions": 2, "disclaim_privacy": false,
            "project_replay_failures": [{"reason": "session_directory_open_failed",
                "error": "permission denied", "attempts": 1, "retry_after_ms": 0, "retryable": false}]},
        "views": {"pinned": false, "pending_paths": 0},
        "semantic_index": {"status": "building", "filling": false, "files_pending": 3},
        "diagnostics_evidence": {"database_open_failed": false, "lsp_start_failures": {}},
        "suspended_domains": [],
    });
    compact_health_root(&mut root);
    assert_eq!(
        root,
        json!({
            "project_root": "/project", "actor_count": 1, "state": "busy",
            "watcher": {"directory_arrivals_total": 7, "last_rescan_rss_delta_bytes": -4096},
            "bash": {"running": 0, "pending_completions": 2, "disclaim_privacy": false, "project_replay_failures": [{
                "reason": "session_directory_open_failed", "error": "permission denied",
                "attempts": 1, "retry_after_ms": 0, "retryable": false}]},
            "views": {"pinned": false},
            "semantic_index": {"status": "building", "files_pending": 3},
        })
    );
    let compact = root.clone();
    compact_health_root(&mut root);
    assert_eq!(root, compact);
}

#[test]
fn health_root_compaction_preserves_required_scalars_at_zero() {
    let required = json!({
        "project_root": "/project", "state": "ready", "actor_count": 0,
        "search_index": {"status": "off"}, "semantic_index": {"status": "disabled"},
        "callgraph_store": {"status": "off"}, "tier2": {"status": "disabled"},
        "bash": {"running": 0, "pending_completions": 0},
    });
    let mut root = required.clone();
    root["watcher"] = json!({"raw_events_total": 0, "last_overflow_prefixes": []});
    compact_health_root(&mut root);
    assert_eq!(root, required, "only optional zero counters may disappear");
    for path in ["/actor_count", "/bash/running", "/bash/pending_completions"] {
        assert_eq!(
            root.pointer(path).and_then(Value::as_u64),
            Some(0),
            "{path}"
        );
    }
}

#[test]
fn health_budget_reduction_preserves_ready_root_contract() {
    for actor_count in [json!(1), json!(0), Value::Null] {
        let required = json!({
            "project_root": "/project", "state": "ready", "actor_count": actor_count,
            "search_index": {"status": "off"}, "semantic_index": {"status": "disabled"},
            "callgraph_store": {"status": "off"}, "tier2": {"status": "disabled"},
            "callgraph_refresh": {"refreshes": 0, "guard_fallbacks": 0, "precheck_fallbacks": 0},
            "bash": {"running": 0, "pending_completions": 0},
        });
        let mut root = required.clone();
        root["watcher"]["exclusion_planning"]["effective_prefixes"] = json!((0..40)
            .map(|i| format!("generated/build-{i}"))
            .collect::<Vec<_>>());
        let mut report = json!({"actor_count": 1, "roots": [root]});
        let metrics = report.as_object_mut().unwrap();
        // The row fits the project ceiling, but not the space left by the overall budget.
        budget_health_metrics_with_limits(metrics, 512, HEALTH_REPLY_HARD_LIMIT_BYTES);
        assert_eq!(metrics["root_details_reduced"], 1);
        assert_eq!(metrics["actor_count"], 1);
        assert_eq!(metrics["roots"], json!([required]));
    }
}

fn recovered_overflow_health_fleet() -> serde_json::Map<String, Value> {
    let (_, mut metrics) = largest_meaning_fill_health_metrics(seventeen_active_large_read_sites());
    let roots = (0..5).map(|index| {
        let mut root = json!({
            "project_root": format!("/Users/worker/.local/share/cortexkit/alfonso/worktrees/{}/{}/bg_{index:016x}", "a".repeat(64), "b".repeat(64)),
            "state": "ready", "actor_count": 1,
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
        });
        for component in ["search_index", "semantic_index", "callgraph_store", "tier2"] {
            root[component] = json!({"status": "ready", "ready_at_ms": 1_790_000_000_000u64});
        }
        root
    }).collect::<Vec<_>>();
    metrics["memory"]["roots"] = roots.iter().map(|root| {
        (root["project_root"].as_str().unwrap().to_owned(), json!({"attributed_bytes": 9_999_999, "status": "ready", "memory_measured_age_ms": 1234}))
    }).collect::<serde_json::Map<_, _>>().into();
    metrics["memory"]["roots_total"] = json!(5);
    metrics.insert(
        "lsp".into(),
        health_lsp_metrics(crate::lifecycle_census::LspCensus {
            applicability_by_root: [&roots[0], &roots[1]]
                .into_iter()
                .map(|root| {
                    (
                        root["project_root"].as_str().unwrap().to_owned(),
                        crate::lsp::manager::ApplicabilityMetrics {
                            hits: 1000,
                            misses: 10,
                            full_walks: 10,
                            full_walk_micros: 5000,
                            ..Default::default()
                        },
                    )
                })
                .collect(),
            ..Default::default()
        }),
    );
    metrics.insert("roots".into(), json!(roots));
    metrics.insert("root_count".into(), json!(5));
    metrics.insert("actor_count".into(), json!(5));
    metrics.insert("healthy_roots".into(), json!(5));
    metrics.insert("root_details_omitted".into(), json!(0));
    metrics
}

#[test]
fn health_recovered_overflow_fleet_preserves_memory_and_lsp() {
    let mut metrics = recovered_overflow_health_fleet();
    for (section, range) in [("memory", 1800..2500), ("lsp", 900..1800)] {
        let size = serde_json::to_vec(&metrics[section]).unwrap().len();
        assert!(
            range.contains(&size),
            "realistic {section} section: {size} bytes"
        );
    }
    assert!(metrics["roots"]
        .as_array()
        .unwrap()
        .iter()
        .all(ordinary_ready_health_root));
    let memory = metrics["memory"].clone();
    let lsp_totals = metrics["lsp"]["applicability_totals"].clone();
    budget_health_metrics(&mut metrics);
    assert!(serde_json::to_vec(&metrics).unwrap().len() <= HEALTH_METRICS_BUDGET_BYTES);
    assert_eq!(metrics["memory"], memory);
    assert_eq!(metrics["lsp"]["applicability_totals"], lsp_totals);
    for field in ["memory", "lsp"] {
        assert_ne!(metrics[field]["omitted"], true);
        assert!(!metrics
            .get("metrics_fields_omitted")
            .and_then(Value::as_array)
            .is_some_and(|omitted| omitted.iter().any(|name| name == field)));
    }
}

#[test]
fn health_current_overflow_reduces_root_before_priority_sections() {
    let metrics = recovered_overflow_health_fleet();
    let mut root = metrics["roots"][0].clone();
    root["watcher"]["loss_unrecovered"] = json!(true);
    root["watcher"]["last_overflow_prefixes"] = json!([
        {"count": 2, "prefix": "src"}, {"count": 512, "prefix": "node_modules/.bun"},
        {"count": 10, "prefix": "target"}]);
    root["watcher"]["exclusion_planning"]["detail"] = json!("p".repeat(15_000));
    root["watcher"]["events_by_source"] = (0..150)
        .map(|index| (format!("source_{index:03}"), json!(123_456)))
        .collect::<serde_json::Map<_, _>>()
        .into();
    root["data_store"] = json!({"reason": "bind_failed", "failure": {"code": "checkout_bind_failed", "retry_after_ms": 0, "retryable": false}});
    root["suspended_domains"] = json!(["semantic"]);
    root["bash"]["project_replay_failures"] = json!([{"reason": "session_directory_open_failed", "error": "permission denied", "retry_after_ms": 0}]);
    assert!(!ordinary_ready_health_root(&root));
    let original = root.clone();
    let memory = metrics["memory"].clone();
    let lsp = metrics["lsp"].clone();
    let mut metrics = json!({"roots": [root], "memory": memory, "lsp": lsp})
        .as_object()
        .unwrap()
        .clone();
    budget_health_metrics_with_limits(&mut metrics, 4500, HEALTH_REPLY_HARD_LIMIT_BYTES);
    assert!(serde_json::to_vec(&metrics).unwrap().len() <= 4500);
    assert_eq!(metrics["root_details_reduced"], 1);
    assert_eq!(metrics["roots"].as_array().unwrap().len(), 1);
    let row = &metrics["roots"][0];
    assert_eq!(
        row["watcher"],
        json!({"loss_unrecovered": true, "overflows_total": 1,
        "last_overflow_prefixes": [{"count": 512, "prefix": "node_modules/.bun"}]})
    );
    assert_eq!(row["data_store"], original["data_store"]);
    assert_eq!(row["suspended_domains"], original["suspended_domains"]);
    assert_eq!(
        row["bash"]["project_replay_failures"],
        original["bash"]["project_replay_failures"]
    );
    for component in ["search_index", "semantic_index", "callgraph_store", "tier2"] {
        assert_eq!(row[component], json!({"status": "ready"}));
    }
    assert_eq!(row["state"], "ready");
    assert!(row["project_root"]
        .as_str()
        .unwrap()
        .starts_with("<blake3:"));
    assert_eq!(metrics["memory"], memory);
    assert_eq!(
        metrics["lsp"]["applicability_totals"],
        lsp["applicability_totals"]
    );
    assert_ne!(metrics["lsp"]["omitted"], true);
    let once = metrics.clone();
    budget_health_metrics_with_limits(&mut metrics, 4500, HEALTH_REPLY_HARD_LIMIT_BYTES);
    assert_eq!(metrics, once);
}

#[test]
fn health_historical_loss_counters_do_not_mask_other_failure_evidence() {
    let metrics = recovered_overflow_health_fleet();
    let mut root = metrics["roots"][0].clone();
    for key in [
        "rescans_buffer_overflow_total",
        "rescans_kernel_dropped_total",
        "rescans_unknown_total",
    ] {
        root["watcher"][key] = json!(1);
    }
    assert!(ordinary_ready_health_root(&root));
    for key in [
        "loss_unrecovered",
        "watch_lost_races_total",
        "some_failure",
        "some_error",
        "some_refusal",
    ] {
        let mut abnormal = root.clone();
        abnormal["watcher"][key] = json!(true);
        assert!(!ordinary_ready_health_root(&abnormal), "{key}");
    }
}

fn health_section_sizes(label: &str, metrics: &serde_json::Map<String, Value>) {
    let sizes = metrics
        .iter()
        .map(|(key, value)| (key.clone(), json!(serde_json::to_vec(value).unwrap().len())))
        .collect::<serde_json::Map<_, _>>();
    eprintln!("{label}: {}", json!(sizes));
}

#[test]
fn health_building_fleet_keeps_process_sections() {
    // Keep room for examples independent of live process telemetry. On Linux
    // another test can warm the shared allocator cache and add jemalloc stats.
    for (count, budget, expected_examples) in [
        (52, HEALTH_METRICS_BUDGET_BYTES, 3),
        (100, HEALTH_METRICS_BUDGET_BYTES, 3),
        // The tighter budget fits the process sections and group counts, but no paths.
        (52, 2700, 0),
    ] {
        let roots = (0..count)
            .map(|index| {
                json!({
                    "project_root": format!("/Users/worker/Work/Projects/project-{index:03}"),
                    "state": "warming",
                    "search_index": {"status": "ready"},
                    "semantic_index": {"status": "ready"},
                    "tier2": {"status": "ready"},
                    "callgraph_store": {"status": "building"}
                })
            })
            .collect::<Vec<_>>();
        let memory_roots = (0..5)
            .map(|index| {
                (
                    format!("/workspace/{}/{}/project-{index:03}", "a".repeat(64), "b".repeat(64)),
                    json!({"attributed_bytes": 9_999_999, "status": "ready", "memory_measured_age_ms": 1234}),
                )
            })
            .collect::<serde_json::Map<_, _>>();
        let mut metrics = json!({
            "roots": roots, "root_count": count, "actor_count": count,
            "healthy_roots": 0, "warming_roots": count, "root_details_omitted": 0,
            "memory": {"rss_bytes": 187_654_321, "roots": memory_roots, "roots_total": 5,
                "jemalloc": {"accounting_source": "jemalloc", "allocated": 42_345_678,
                    "active": 45_678_901, "resident": 65_432_100, "retained": 84_321_000}},
            "lsp": {"applicability_totals": {"hits": 2000, "misses": 20},
                "applicability_by_root": {"/workspace/lsp-a": {"hits": 1000, "misses": 10},
                    "/workspace/lsp-b": {"hits": 1000, "misses": 10}},
                "applicability_roots_total": 2, "applicability_roots_omitted": 0},
            "sqlite": {"open_connections": 12, "open_by_store": {"callgraph": 4}},
            "runtime": {"live_actor_roots": count, "open_routes": 42},
            "bus": {"connected": true, "published": 1234},
            "runner_notices": {"completions_awaiting_retry": 2, "pending_unresolved": 1},
            "large_reads": seventeen_active_large_read_sites(),
        })
        .as_object()
        .unwrap()
        .clone();
        let process = [
            "memory",
            "lsp",
            "sqlite",
            "runtime",
            "bus",
            "runner_notices",
        ]
        .map(|key| (key, metrics[key].clone()));
        let before = serde_json::to_vec(&metrics).unwrap().len();
        assert!(before > budget);
        budget_health_metrics_with_limits(&mut metrics, budget, HEALTH_REPLY_HARD_LIMIT_BYTES);
        let after = serde_json::to_vec(&metrics).unwrap().len();
        assert!(
            after <= budget,
            "{count} roots: {after} bytes exceeds {budget}"
        );
        for (key, original) in process {
            assert_ne!(metrics[key]["omitted"], true, "{key}");
            if key == "lsp" {
                assert_eq!(
                    metrics[key]["applicability_totals"],
                    original["applicability_totals"]
                );
            } else {
                assert_eq!(metrics[key], original, "{key}");
            }
        }
        assert!(metrics["roots"].as_array().unwrap().is_empty());
        assert_eq!(metrics["root_details_omitted"], count);
        assert_eq!(metrics["root_detail_gap"]["summarized"], count);
        let group = &metrics["root_groups"][0];
        assert_eq!(group["count"], count);
        assert_eq!(group["callgraph_store"]["status"], "building");
        let examples = group
            .get("examples")
            .map_or(0, |paths| paths.as_array().unwrap().len());
        assert_eq!(
            examples, expected_examples,
            "{count} roots, {budget} bytes: {group}"
        );
        assert_eq!(group["examples_omitted"], count - examples);
        let once = metrics.clone();
        budget_health_metrics_with_limits(&mut metrics, budget, HEALTH_REPLY_HARD_LIMIT_BYTES);
        assert_eq!(metrics, once);
    }
}

#[test]
fn health_standing_identity_within_project_share_survives_process_pressure() {
    let path = format!("/work/{}/repository", "long-directory/".repeat(24));
    let refusal = format!("resolved-path-drift refusal: resolved_target {path}/old");
    let row = json!({
        "project_root": path,
        "root_id": path,
        "state": "degraded",
        "standing": true,
        "standing_entry": path,
        "standing_refusal": refusal,
        "views": {"pinned": true, "optional_preview": "detail".repeat(350)}
    });
    assert!(serde_json::to_vec(&row).unwrap().len() < HEALTH_PROJECT_BUDGET_BYTES);
    let mut metrics = recovered_overflow_health_fleet();
    metrics.insert("roots".into(), json!([row]));
    for (key, count) in [
        ("root_count", 1),
        ("actor_count", 1),
        ("healthy_roots", 0),
        ("warming_roots", 0),
        ("root_details_omitted", 0),
    ] {
        metrics.insert(key.into(), json!(count));
    }
    assert!(encoded_health_metrics_len(&metrics) > HEALTH_METRICS_BUDGET_BYTES);
    budget_health_metrics(&mut metrics);
    assert!(metrics["metrics_bytes"].as_u64().unwrap() <= HEALTH_METRICS_BUDGET_BYTES as u64);
    let row = &metrics["roots"][0];
    for key in ["project_root", "root_id", "standing_entry"] {
        assert_eq!(row[key], path, "{key}");
    }
    assert_eq!(row["standing_refusal"], refusal);
    assert_ne!(row["abbreviated"], true);
}

#[test]
fn health_building_fleet_keeps_three_failures_individually() {
    let roots = (0..100)
        .map(|index| {
            let mut root = json!({
                "project_root": format!("/projects/root-{index:03}"), "state": "ready",
                "search_index": {"status": "ready"}, "semantic_index": {"status": "disabled"},
                "tier2": {"status": "ready"}, "callgraph_store": {"status": "building"}
            });
            if index >= 97 {
                root["state"] = json!("degraded");
                root["callgraph_store"] = json!({"status": "failed", "failure": {
                    "code": "build_failed", "error": "store is unavailable", "retryable": false
                }});
            }
            root
        })
        .collect::<Vec<_>>();
    let failures = roots[97..].to_vec();
    let mut metrics = json!({"root_count": 100, "roots": roots, "root_details_omitted": 0})
        .as_object()
        .unwrap()
        .clone();
    budget_health_metrics(&mut metrics);
    assert_eq!(metrics["roots"], json!(failures));
    assert_eq!(metrics["root_details_omitted"], 97);
    assert_eq!(metrics["root_groups"][0]["count"], 97);
    assert!(serde_json::to_vec(&metrics).unwrap().len() <= HEALTH_METRICS_BUDGET_BYTES);
}

#[test]
fn health_callgraph_progress_groups_but_stalls_errors_and_gaps_do_not() {
    let root = json!({"state": "warming", "project_root": "/projects/building",
        "search_index": {"status": "ready"}, "semantic_index": {"status": "disabled"},
        "tier2": {"status": "ready"}, "callgraph_store": {"status": "building", "since_ms": 1}});
    assert!(progressing_health_root(&root, HEALTH_BUILD_STALL_MS));
    assert!(!progressing_health_root(&root, HEALTH_BUILD_STALL_MS + 2));
    for (pointer, value) in [
        ("/callgraph_store/status", json!("failed")),
        ("/search_index/status", json!("unknown")),
        ("/state", json!("busy")),
    ] {
        let mut abnormal = root.clone();
        *abnormal.pointer_mut(pointer).unwrap() = value;
        assert!(!progressing_health_root(&abnormal, 100), "{pointer}");
    }
    let mut failed = root.clone();
    failed["callgraph_store"]["error"] = json!("cannot open store");
    assert!(!progressing_health_root(&failed, 100));
    let mut advanced = root;
    advanced["callgraph_store"]["last_progress_at_ms"] = json!(HEALTH_BUILD_STALL_MS);
    assert!(progressing_health_root(
        &advanced,
        HEALTH_BUILD_STALL_MS + 2
    ));
}

#[test]
fn health_callgraph_stall_evidence_survives_reduction_and_rebudgeting() {
    let plane = json!({"status": "building", "since_ms": 1,
        "last_progress_at_ms": 2, "reason": "waiting for a worker"});
    let mut root = json!({"project_root": "/projects/stalled-a", "state": "warming", "actor_count": 1,
        "search_index": {"status": "ready"}, "semantic_index": {"status": "disabled"},
        "tier2": {"status": "ready"}, "callgraph_store": plane});
    root["callgraph_store"]["symbols"] = json!(9);
    assert!(reduce_health_root_details(&mut root));
    assert_eq!(root["callgraph_store"], plane);
    assert!(!progressing_health_root(&root, HEALTH_BUILD_STALL_MS + 3));
    let mut other = root.clone();
    other["project_root"] = json!("/projects/stalled-b");
    other["callgraph_store"]["stalled"] = json!(true);
    reduce_health_root_details(&mut other);
    assert_eq!(other["callgraph_store"]["stalled"], true);
    let mut metrics = json!({"root_count": 2, "root_details_omitted": 0, "roots": [root, other]})
        .as_object()
        .unwrap()
        .clone();
    budget_health_metrics(&mut metrics);
    assert_eq!(metrics["roots"].as_array().unwrap().len(), 2);
    assert!(!metrics.contains_key("root_groups"));
    let once = metrics.clone();
    budget_health_metrics(&mut metrics);
    assert_eq!(metrics, once);
}

#[test]
fn health_live_fleet_keeps_process_sections_and_all_five_abnormal_roots() {
    let (_, mut metrics) = largest_meaning_fill_health_metrics(seventeen_active_large_read_sites());
    let mut root = json!({"state": "ready", "actor_count": 1,
        "watcher": metrics["roots"][0]["watcher"], "bash": metrics["roots"][0]["bash"]});
    for component in ["search_index", "semantic_index", "callgraph_store", "tier2"] {
        root[component] = json!({"status": "ready", "ready_at_ms": 1_790_000_000_000u64});
    }
    let mut roots = (0..95)
        .map(|index| {
            let mut row = root.clone();
            row["project_root"] = json!(format!(
                "/Users/worker/.local/share/cortexkit/alfonso/worktrees/{}/{}/bg_{index:016x}",
                "a".repeat(64),
                "b".repeat(64)
            ));
            row
        })
        .collect::<Vec<_>>();
    // Put the actionable roots after the normal detail cap: memory rank
    // must not decide whether a small actor's failure is diagnosable.
    for (index, row) in roots[90..].iter_mut().enumerate() {
        row["state"] = json!(if index == 0 { "busy" } else { "degraded" });
        row["semantic_index"] = json!({"status": "backend_unavailable",
            "reason": format!("embedding backend connection refused for root {index}"),
            "files_failed": index + 1, "next_retry_ms": 1_790_000_001_000u64});
        row["data_store"] = json!({"reason": "bind_failed", "failure": {
            "code": "checkout_bind_failed", "error": format!("database is locked for root {index}"),
            "retry_after_ms": 0, "retryable": false}});
        row["bash"]["project_replay_failures"] = json!([{
            "reason": "session_directory_open_failed", "error": "permission denied",
            "session_dir": format!("/sessions/failed-{index}"), "attempts": index + 1, "retry_after_ms": 0
        }]);
        row["watcher"]["directory_arrivals_total"] = json!(index + 1);
        row["watcher"]["overflows_total"] = json!(index + 2);
    }
    let abnormal = roots[90..].to_vec();
    metrics.insert("roots".into(), json!(roots));
    metrics.insert("root_count".into(), json!(95));
    metrics.insert("actor_count".into(), json!(95));
    metrics.insert("healthy_roots".into(), json!(90));
    metrics.insert("root_details_omitted".into(), json!(0));
    metrics.insert(
        "route_ownership_summary".into(),
        json!({
            "bound_roots": 42, "routes": 95, "detail": "r".repeat(1050)
        }),
    );
    metrics.insert(
        "lsp".into(),
        health_lsp_metrics(crate::lifecycle_census::LspCensus {
            applicability_by_root: (0..68)
                .map(|index| {
                    (
                        format!("/{}root-{index}", "worktree/".repeat(30)),
                        crate::lsp::manager::ApplicabilityMetrics {
                            hits: 1000,
                            misses: 10,
                            full_walks: 10,
                            full_walk_micros: 5000,
                            ..Default::default()
                        },
                    )
                })
                .collect(),
            ..Default::default()
        }),
    );
    let sections = [
        "headline",
        "runtime",
        "threads",
        "memory",
        "sqlite",
        "runner_notices",
        "indexing",
        "gh_speech",
        "embedding_backend",
        "durable_log",
    ];
    let expected_sections = sections.map(|key| (key, metrics.get(key).expect(key).clone()));
    let mut report = HealthReport {
        status: HealthStatus::Degraded,
        detail: Some("5 roots have failed or are busy".into()),
        metrics: Some(json!(metrics)),
        summary: None,
    };
    let before = serde_json::to_vec(&report).unwrap().len();
    health_section_sizes(
        "95-root before",
        report.metrics.as_ref().unwrap().as_object().unwrap(),
    );
    budget_health_report(&mut report);
    health_section_sizes(
        "95-root after",
        report.metrics.as_ref().unwrap().as_object().unwrap(),
    );
    let after = serde_json::to_vec(&report).unwrap().len();
    let metrics = report.metrics.as_ref().unwrap();
    eprintln!("95-actor / 42-bound-root health: raw_reply={before}, budgeted_reply={after}, metrics_bytes={}, omitted={}",
        metrics["metrics_bytes"], metrics["metrics_fields_omitted"]);
    assert!(after <= HEALTH_METRICS_BUDGET_BYTES, "{after}");
    assert_eq!(metrics["healthy_roots"], 90);
    assert_eq!(metrics["actor_count"], 95);
    assert_eq!(metrics["root_count"], 95);
    let retained = metrics["roots"].as_array().unwrap();
    assert_eq!(
        retained.len() + metrics["root_details_omitted"].as_u64().unwrap() as usize,
        95
    );
    for original in abnormal {
        let path = original["project_root"].as_str().unwrap();
        let digest = blake3::hash(path.as_bytes()).to_hex().to_string();
        let row = retained
            .iter()
            .find(|row| {
                row["project_root"] == original["project_root"]
                    || row["project_root"]
                        .as_str()
                        .is_some_and(|path| path.contains(&digest))
            })
            .expect("abnormal root retained");
        for field in ["state", "semantic_index", "data_store"] {
            assert_eq!(row[field], original[field], "{field}");
        }
        assert_eq!(
            row["bash"]["project_replay_failures"],
            original["bash"]["project_replay_failures"]
        );
        assert_eq!(
            row["watcher"]["directory_arrivals_total"],
            original["watcher"]["directory_arrivals_total"]
        );
        assert_eq!(
            row["watcher"]["overflows_total"],
            original["watcher"]["overflows_total"]
        );
    }
    for (section, expected) in expected_sections {
        assert_eq!(metrics[section], expected, "{section} must survive intact");
        assert_ne!(metrics[section]["omitted"], true);
    }
    assert_eq!(metrics["lsp"]["applicability_totals"]["hits"], 68000);
    assert_eq!(metrics["lsp"]["applicability_roots_omitted"], 68);
    let once = serde_json::to_vec(&report).unwrap();
    budget_health_report(&mut report);
    assert_eq!(serde_json::to_vec(&report).unwrap(), once);
}

#[test]
fn health_live_shaped_lsp_fleet_keeps_process_totals_and_semantic_failure_detail() {
    let (_, mut metrics) = meaning_fill_health_metrics(seventeen_active_large_read_sites(), true);
    let mut failed = metrics["roots"][0].clone();
    failed["project_root"] = json!("/projects/failed-root");
    failed["state"] = json!("degraded");
    failed["semantic_index"] = json!({
        "status": "backend_unavailable", "reason": "connection refused by embedding backend",
        "since_ms": 42, "next_retry_ms": 1000,
    });
    let mut ready = metrics["roots"][0].clone();
    ready["project_root"] = json!("/projects/ready-root");
    let mut warming = metrics["roots"][0].clone();
    warming["project_root"] = json!("/projects/warming-root");
    metrics.insert("roots".into(), json!([failed, ready, warming]));
    metrics.insert("root_count".into(), json!(3));
    metrics.insert("actor_count".into(), json!(3));
    metrics.insert("root_details_omitted".into(), json!(0));
    metrics.insert(
        "lsp".into(),
        health_lsp_metrics(crate::lifecycle_census::LspCensus {
            applicability_by_root: (0..68)
                .map(|i| {
                    (
                        format!("/{}checkout-{i}", "scratch/".repeat(100)),
                        crate::lsp::manager::ApplicabilityMetrics {
                            hits: 1000,
                            misses: 10,
                            full_walks: 10,
                            full_walk_micros: 5000,
                            invalidations: [("config", 10)].into_iter().collect(),
                            ..Default::default()
                        },
                    )
                })
                .collect(),
            ..Default::default()
        }),
    );
    assert_eq!(metrics["lsp"]["applicability_roots_total"], 68);
    assert_eq!(metrics["lsp"]["applicability_roots_omitted"], 62);
    assert_eq!(metrics["lsp"]["applicability_totals"]["hits"], 68000);
    let mut roots = metrics["roots"].clone();
    for root in roots.as_array_mut().unwrap() {
        compact_health_root(root);
    }
    let before = metrics.clone();
    assert!(refresh_metrics_bytes(&mut metrics) > HEALTH_METRICS_BUDGET_BYTES);
    budget_health_metrics(&mut metrics);
    assert!(serde_json::to_vec(&metrics).unwrap().len() <= HEALTH_METRICS_BUDGET_BYTES);
    let retained = metrics["roots"].as_array().unwrap();
    assert_eq!(retained.len(), roots.as_array().unwrap().len());
    for (row, original) in retained.iter().zip(roots.as_array().unwrap()) {
        assert_eq!(row["project_root"], original["project_root"]);
        assert_eq!(row["state"], original["state"]);
        for component in ["search_index", "semantic_index", "callgraph_store", "tier2"] {
            assert_eq!(row[component]["status"], original[component]["status"]);
        }
        for field in [
            "reason",
            "since_ms",
            "next_retry_ms",
            "files_failed",
            "chunks_failed",
        ] {
            assert_eq!(
                row["semantic_index"][field], original["semantic_index"][field],
                "{field}"
            );
        }
    }
    assert_eq!(
        metrics["roots"][0]["semantic_index"],
        roots[0]["semantic_index"]
    );
    assert_eq!(metrics["root_details_reduced"], 3);
    assert_eq!(metrics["root_details_omitted"], 0);
    assert_eq!(
        metrics["roots"][0]["semantic_index"]["reason"],
        "connection refused by embedding backend"
    );
    assert_eq!(metrics["lsp"]["applicability_roots_omitted"], 68);
    for field in metrics
        .get("metrics_fields_omitted")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let field = field.as_str().unwrap();
        assert_eq!(metrics[field]["omitted"], true);
        assert_eq!(
            metrics[field]["bytes"],
            serde_json::to_vec(&before[field]).unwrap().len()
        );
    }
}

#[test]
fn health_budget_replaces_unknown_fields_with_largest_first_named_gaps() {
    let mut metrics = json!({
        "fresh_liveness": "x".repeat(13000),
        "future_telemetry": {"payload": "y".repeat(20000)},
    })
    .as_object()
    .unwrap()
    .clone();
    let telemetry_bytes = serde_json::to_vec(&metrics["future_telemetry"])
        .unwrap()
        .len();
    budget_health_metrics(&mut metrics);
    assert_eq!(
        metrics["metrics_fields_omitted"],
        json!(["future_telemetry", "fresh_liveness"])
    );
    assert_eq!(
        metrics["future_telemetry"],
        json!({"omitted": true, "bytes": telemetry_bytes})
    );
    assert_eq!(
        metrics["fresh_liveness"],
        json!({"omitted": true, "bytes": 13002})
    );
    assert_eq!(
        metrics["metrics_bytes"],
        serde_json::to_vec(&metrics).unwrap().len()
    );
    assert!(metrics["metrics_bytes"].as_u64().unwrap() <= HEALTH_METRICS_BUDGET_BYTES as u64);
    let expected = metrics.clone();
    budget_health_metrics(&mut metrics);
    assert_eq!(metrics, expected, "rebudgeting must not omit gaps again");
}

#[test]
fn health_budget_never_gaps_root_identity_failure_or_freshness_fields() {
    let core = json!({
        "roots": [{"project_root": "/failed-root", "state": "degraded", "abbreviated": true,
            "data_store": {"failure": {"code": "unreadable"}}}],
        "cache_roots": ["/cache"], "cache_unavailable": {},
        "root_count": 72, "actor_count": 70, "warming_roots": 2,
        "root_details_omitted": 71, "cache_roots_omitted": 69, "cache_unavailable_omitted": 2,
        "data_store_failed_roots": 7, "data_store_failed": [], "data_store_failed_omitted": 7,
        "stale": true, "stale_reason": "executor_contended", "age_ms": 100,
        "snapshot_age_ms": 100, "generated_at_ms": 42,
    })
    .as_object()
    .unwrap()
    .clone();
    let mut metrics = core.clone();
    metrics.insert("ancillary".into(), json!("x".repeat(30000)));
    budget_health_metrics(&mut metrics);
    for (key, value) in core {
        assert_eq!(metrics[&key], value, "{key} must survive a fallback gap");
    }
    assert_eq!(metrics["metrics_fields_omitted"], json!(["ancillary"]));
    assert!(serde_json::to_vec(&metrics).unwrap().len() <= HEALTH_METRICS_BUDGET_BYTES);
    assert!(!metrics.contains_key("metrics_over_budget"));
}

#[test]
fn health_budget_bounds_long_failure_text_without_losing_its_code() {
    let root = json!({"project_root": "/root", "abbreviated": true,
        "data_store": {"failure": {"code": "build_failed", "error": "x".repeat(20000)}}});
    let mut metrics = json!({"roots": [root], "ancillary": "y".repeat(30000)})
        .as_object()
        .unwrap()
        .clone();
    budget_health_metrics(&mut metrics);
    assert_eq!(
        metrics["roots"][0]["data_store"]["failure"]["code"],
        "build_failed"
    );
    assert!(metrics["roots"][0]["data_store"]["failure"]["error"]
        .as_str()
        .unwrap()
        .contains("19872 bytes cut"));
    assert_eq!(metrics["metrics_fields_omitted"], json!(["ancillary"]));
    assert!(!metrics.contains_key("metrics_over_budget"));
    assert_eq!(
        metrics["metrics_bytes"],
        serde_json::to_vec(&metrics).unwrap().len()
    );
    assert!(metrics["metrics_bytes"].as_u64().unwrap() <= HEALTH_METRICS_BUDGET_BYTES as u64);
}

fn irreducible_health_failure_fleet(count: usize) -> HealthReport {
    let counters = (0..14)
        .map(|index| (format!("backend_fail_count_{index:02}"), json!(123456)))
        .collect::<serde_json::Map<_, _>>();
    HealthReport {
        status: HealthStatus::Degraded,
        detail: Some("roots cannot open their checkout stores".into()),
        metrics: Some(
            json!({"root_count": count, "healthy_roots": 0, "root_details_omitted": 0,
            "roots": (0..count).map(|index| json!({
                "project_root": format!("/projects/failed-{index:03}"), "state": "degraded",
                "semantic_index": {"status": "backend_unavailable", "error": "backend unreachable!", "failures": counters},
                "data_store": {"failure": {"code": "build_failed", "error": "x".repeat(200)}}
            })).collect::<Vec<_>>() }),
        ),
        summary: None,
    }
}

#[test]
fn health_budget_discloses_failure_roots_cut_to_project_share() {
    let mut report = irreducible_health_failure_fleet(18);
    let roots = report.metrics.as_ref().unwrap()["roots"].clone();
    budget_health_report(&mut report);
    let bytes = serde_json::to_vec(&report).unwrap().len();
    let metrics = report.metrics.unwrap();
    assert!(bytes <= HEALTH_METRICS_BUDGET_BYTES, "{bytes}");
    assert!(bytes <= HEALTH_REPLY_HARD_LIMIT_BYTES, "{bytes}");
    let retained = metrics["roots"].as_array().unwrap();
    assert!(!retained.is_empty());
    assert!(retained.len() < 18);
    assert_eq!(retained, &roots.as_array().unwrap()[..retained.len()]);
    assert_eq!(metrics["root_details_omitted"], 18 - retained.len());
    assert_eq!(metrics["root_detail_gap"]["count"], 18 - retained.len());
    assert_eq!(metrics["root_detail_gap"]["omitted"], true);
    let projects = metrics
        .as_object()
        .unwrap()
        .iter()
        .filter(|(key, _)| HEALTH_PROJECT_FIELDS.contains(&key.as_str()))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect::<serde_json::Map<_, _>>();
    assert!(serde_json::to_vec(&projects).unwrap().len() <= HEALTH_PROJECT_BUDGET_BYTES);
}

#[test]
fn health_budget_whole_reply_never_exceeds_daemon_hard_ceiling() {
    let mut report = irreducible_health_failure_fleet(100);
    report.detail = Some("disk reserve refusal: path is unavailable ".repeat(1000));
    budget_health_report(&mut report);
    let bytes = serde_json::to_vec(&report).unwrap().len();
    assert!(
        bytes <= HEALTH_REPLY_HARD_LIMIT_BYTES,
        "whole reply was {bytes} bytes"
    );
    assert!(report.detail.as_deref().unwrap().contains("bytes cut"));
    let metrics = report.metrics.as_ref().unwrap();
    let roots = metrics["roots"].as_array().unwrap();
    let omitted = metrics["root_details_omitted"].as_u64().unwrap();
    assert!(!roots.is_empty());
    assert!(omitted > 0);
    assert_eq!(roots.len() as u64 + omitted, 100);
    assert_eq!(metrics["root_detail_gap"]["omitted"], true);
    assert_eq!(metrics["root_detail_gap"]["count"], omitted);
    for root in roots {
        assert_eq!(root["state"], "degraded");
        assert_eq!(root["data_store"]["failure"]["code"], "build_failed");
        assert_eq!(root["data_store"]["failure"]["error"], "x".repeat(200));
    }
    let once = serde_json::to_vec(&report).unwrap();
    budget_health_report(&mut report);
    assert_eq!(serde_json::to_vec(&report).unwrap(), once);
}

#[test]
fn health_borrowed_budget_matches_golden_json_and_digit_boundaries() {
    use serde_json::json;
    let mut tiny = json!({"a":"é"}).as_object().unwrap().clone();
    super::budget_health_metrics(&mut tiny);
    assert_eq!(
        serde_json::to_string(&tiny).unwrap(),
        r#"{"a":"é","metrics_bytes":29}"#
    );
    for length in [
        0, 58, 59, 60, 61, 957, 958, 959, 960, 9956, 9957, 9958, 9959,
    ] {
        let mut actual = json!({"fresh_liveness":"x".repeat(length)})
            .as_object()
            .unwrap()
            .clone();
        let mut expected = actual.clone();
        legacy_health_budget(&mut expected);
        super::budget_health_metrics(&mut actual);
        assert_eq!(
            serde_json::to_vec(&actual).unwrap(),
            serde_json::to_vec(&expected).unwrap(),
            "length={length}"
        );
        assert_eq!(
            actual["metrics_bytes"].as_u64().unwrap() as usize,
            serde_json::to_vec(&actual).unwrap().len()
        );
    }
    let mut oversized = json!({
        "roots": (0..8).map(|i| json!({"path":i,"detail":"é\\\"".repeat(2000)})).collect::<Vec<_>>(),
        "root_details_omitted": 2,
        "write_ledger_top_10m": [{"root_id":format!("/very/long/{}/root", "directory/".repeat(2000)), "bytes": 123}]
    }).as_object().unwrap().clone();
    super::budget_health_metrics(&mut oversized);
    // Unknown root states are actionable too. Bound their free text rather
    // than silently discarding all but the last row.
    assert_eq!(oversized["roots"].as_array().unwrap().len(), 8);
    assert_eq!(oversized["root_details_omitted"], 2);
    assert_eq!(oversized["write_ledger_top_10m"][0]["root_id"], "root");
    assert_eq!(
        oversized["metrics_bytes"],
        serde_json::to_vec(&oversized).unwrap().len()
    );
    assert!(oversized["metrics_bytes"].as_u64().unwrap() <= HEALTH_METRICS_BUDGET_BYTES as u64);
    let mut cached = json!({"roots":[{
        "project_root": "ordinary", "state": "ready",
        "search_index": {"status": "ready"}, "semantic_index": {"status": "disabled"},
        "callgraph_store": {"status": "ready"}, "tier2": {"status": "ready"},
        "detail":"r".repeat(11800)
    }]})
    .as_object()
    .unwrap()
    .clone();
    super::budget_health_metrics(&mut cached);
    assert_eq!(cached["roots"].as_array().unwrap().len(), 1);
    cached.insert("fresh_liveness".into(), json!("f".repeat(1000)));
    super::budget_health_metrics(&mut cached);
    assert_eq!(cached["roots"].as_array().unwrap().len(), 1);
    // Ordinary root text cannot displace a process observation.
    assert_eq!(cached["roots"][0]["abbreviated"], true);
    assert_eq!(cached["fresh_liveness"], "f".repeat(1000));
    assert_eq!(cached["roots"][0]["project_root"], "ordinary");
    assert_eq!(
        cached["metrics_bytes"],
        serde_json::to_vec(&cached).unwrap().len()
    );
    assert!(cached["metrics_bytes"].as_u64().unwrap() <= HEALTH_METRICS_BUDGET_BYTES as u64);
}

#[test]
fn health_budget_keeps_small_sweeps_before_oversized_root_detail() {
    let roots = json!([{
        "project_root": "standing", "state": "ready", "standing": true,
        "standing_refusal": "resolved-path-drift refusal", "detail":"r".repeat(13000)
    }]);
    let mut metrics = json!({
        "roots": roots,
        "root_details_omitted": 0,
        "v2_family_sweeps": [{"family":"one"}, {"family":"two"}],
        "v2_family_sweeps_omitted": 3,
    })
    .as_object()
    .unwrap()
    .clone();
    super::budget_health_metrics(&mut metrics);
    assert_eq!(
        metrics["v2_family_sweeps"],
        json!([{"family":"one"}, {"family":"two"}])
    );
    assert_eq!(metrics["v2_family_sweeps_omitted"], 3);
    assert_eq!(metrics["root_details_omitted"], 0);
    assert_eq!(metrics["roots"][0]["project_root"], "standing");
    assert_eq!(
        metrics["roots"][0]["standing_refusal"],
        "resolved-path-drift refusal"
    );
    assert_eq!(metrics["roots"][0]["abbreviated"], true);
    assert!(metrics["roots"][0]["detail"]
        .as_str()
        .unwrap()
        .contains("12872 bytes cut"));
}

#[test]
fn health_budget_compacts_other_metrics_before_standing_detail() {
    let root = json!({
        "project_root": "standing", "standing": true,
        "standing_refusal": "resolved-path-drift refusal",
        "diagnostics_evidence": {"build_breaker_error": null,
            "database_open_failed": false, "lsp_start_failures": {}}
    });
    let mut metrics = json!({
        "roots": [root.clone()], "root_details_omitted": 0,
        "write_ledger_top_10m": [{"root_id": format!("/{}project", "directory/".repeat(2000))}],
        "cache_roots": ["c".repeat(13000)], "cache_roots_omitted": 0,
        "cache_unavailable": {"unavailable": "c".repeat(13000)},
        "cache_unavailable_omitted": 0
    })
    .as_object()
    .unwrap()
    .clone();
    budget_health_metrics(&mut metrics);
    assert_eq!(metrics["roots"][0]["project_root"], root["project_root"]);
    assert_eq!(
        metrics["roots"][0]["standing_refusal"],
        root["standing_refusal"]
    );
    assert!(metrics["roots"][0].get("diagnostics_evidence").is_none());
    assert_eq!(metrics["root_details_omitted"], 0);
    assert_eq!(metrics["write_ledger_top_10m"][0]["root_id"], "project");
    assert_eq!(metrics["cache_roots_omitted"], 0);
    assert_eq!(metrics["cache_roots"].as_array().unwrap().len(), 1);
    assert_eq!(metrics["cache_unavailable_omitted"], 1);
    assert!(metrics["metrics_bytes"].as_u64().unwrap() <= HEALTH_METRICS_BUDGET_BYTES as u64);
}

#[test]
fn health_budget_abbreviates_last_oversized_degraded_root() {
    let path = format!("/{}project", "long-directory/".repeat(2000));
    let mut metrics = json!({
        "root_count": 3, "root_details_omitted": 2,
        "roots": [{
            "project_root": path, "state": "ready", "standing": true,
            "standing_entry": format!("{path}/standing-link"),
            "standing_refusal": format!(
                "resolved-path-drift refusal for {path:?}: resolved_target changed from {path:?} to {path:?}"
            ),
            "semantic_index": {"status": "degraded", "detail": "x".repeat(20000)},
            "cache_unavailable_reason": "resolved_path_drift"
        }]
    })
    .as_object()
    .unwrap()
    .clone();
    budget_health_metrics(&mut metrics);
    let roots = metrics["roots"].as_array().unwrap();
    assert_eq!(roots.len(), 1, "the last actionable root must survive");
    let root = &roots[0];
    assert_eq!(root["abbreviated"], true);
    let identity = root["project_root"].as_str().unwrap();
    assert!(identity.contains(blake3::hash(path.as_bytes()).to_hex().as_str()));
    assert!(identity.ends_with("/project"));
    assert_eq!(root["state"], "ready");
    assert_eq!(root["semantic_index"]["status"], "degraded");
    assert_eq!(root["standing"], true);
    assert_eq!(root["cache_unavailable_reason"], "resolved_path_drift");
    let refusal = root["standing_refusal"].as_str().unwrap();
    assert!(refusal.contains("resolved-path-drift refusal"));
    assert!(refusal.contains("resolved_target"));
    assert_eq!(metrics["root_count"], 3);
    assert_eq!(metrics["root_details_omitted"], 2);
    assert_eq!(
        metrics["metrics_bytes"],
        serde_json::to_vec(&metrics).unwrap().len()
    );
    assert!(metrics["metrics_bytes"].as_u64().unwrap() <= HEALTH_METRICS_BUDGET_BYTES as u64);
}

#[test]
fn health_budget_preserves_last_ready_root_and_cache_with_long_temp_paths() {
    let parent = tempfile::tempdir().expect("health fixture parent");
    let mut base = parent.path().to_path_buf();
    // Force byte-budget pressure even when TMPDIR is short. Components stay
    // below NAME_MAX and the complete paths stay below macOS's PATH_MAX.
    while base.as_os_str().len() < 700 {
        base.push("health-budget-long-directory-".repeat(2));
    }
    std::fs::create_dir_all(&base).expect("long health fixture parent");
    let root_path = base.join("project").to_string_lossy().into_owned();
    let cache_path = base.join("cache").to_string_lossy().into_owned();
    let root = json!({
        "project_root": root_path, "actor_count": 1, "state": "ready",
        "search_index": {"status": "disabled"},
        "semantic_index": {"status": "disabled"},
        "callgraph_store": {"status": "disabled"},
        "tier2": {"status": "disabled"},
        "bash": {"running": 0, "pending_completions": 0},
        "detail": "optional root telemetry".repeat(100)
    });
    assert!(ordinary_ready_health_root(&root));
    // Force ancillary telemetry to compete with the last root's full detail.
    let mut metrics = json!({
        "root_count": 1, "root_details_omitted": 0, "roots": [root],
        "cache_roots": [cache_path], "cache_roots_omitted": 0,
        "fresh_liveness": "x".repeat(11000)
    })
    .as_object()
    .unwrap()
    .clone();
    assert!(refresh_metrics_bytes(&mut metrics) > HEALTH_METRICS_BUDGET_BYTES);
    budget_health_metrics(&mut metrics);
    assert_eq!(metrics["roots"].as_array().unwrap().len(), 1);
    assert_eq!(metrics["cache_roots"].as_array().unwrap().len(), 1);
    let root = &metrics["roots"][0];
    // Ancillary liveness yields first so the last root keeps its full detail.
    assert!(root.get("abbreviated").is_none());
    assert_eq!(root["state"], "ready");
    assert_eq!(root["actor_count"], 1);
    assert_eq!(
        root["bash"],
        json!({"running": 0, "pending_completions": 0}),
        "health consumers require these counters even at zero"
    );
    for component in ["search_index", "semantic_index", "callgraph_store", "tier2"] {
        assert_eq!(root[component]["status"], "disabled");
    }
    // Ancillary liveness yields before the root path, while cache paths still compact first.
    assert_eq!(root["project_root"], root_path);
    let cache_identity = metrics["cache_roots"][0].as_str().unwrap();
    assert!(cache_identity.contains(blake3::hash(cache_path.as_bytes()).to_hex().as_str()));
    assert!(cache_identity.ends_with("/cache"));
    assert_eq!(metrics["root_count"], 1);
    assert_eq!(metrics["root_details_omitted"], 0);
    assert_eq!(metrics["cache_roots_omitted"], 0);
    // Ancillary liveness is a named gap rather than displacing root diagnostics.
    assert_eq!(
        metrics["fresh_liveness"],
        json!({"omitted": true, "bytes": 11002})
    );
    let bytes = serde_json::to_vec(&metrics).unwrap().len();
    assert_eq!(metrics["metrics_bytes"], bytes);
    assert!(bytes <= HEALTH_METRICS_BUDGET_BYTES, "{bytes}");
    let once = metrics.clone();
    budget_health_metrics(&mut metrics);
    assert_eq!(metrics, once, "abbreviation must survive rebudgeting");
}

#[test]
fn health_budget_bounds_failed_store_names_with_long_roots() {
    use crate::data_layer::surfaces::{reason, DataStoreHealth};
    let paths = (0..50)
        .map(|index| format!("/long-health-root/{}/{index:02}", "parent-".repeat(26)))
        .collect::<Vec<_>>();
    let store = DataStoreHealth {
        skipped_folders: 0,
        skipped_folder_note: None,
        reason: Some(reason::BIND_FAILED),
        error: Some(format!("could not bind {}", paths[0].repeat(3))),
        pending_edits: 0,
        unparsed_files: 0,
        document_meaning: None,
        failure: None,
    };
    let failed = DataStoreFailedRoots::collect(paths.iter().map(|path| (path.as_str(), &store)));
    let mut metrics = json!({
        "root_count": 50, "root_details_omitted": 49,
        "roots": [{
            "project_root": paths[0], "state": "degraded", "data_store": store
        }],
        // Ancillary telemetry competes with the bounded failed-root names.
        "fresh_liveness": "x".repeat(11400)
    });
    failed.insert_into(&mut metrics);
    let mut roomy = metrics.as_object().unwrap().clone();
    roomy.insert("fresh_liveness".into(), json!("x".repeat(10000)));
    budget_health_metrics(&mut roomy);
    assert_eq!(roomy["data_store_failed"].as_array().unwrap().len(), 5);
    assert_eq!(roomy["data_store_failed_omitted"], 45);
    let metrics = metrics.as_object_mut().unwrap();
    assert!(refresh_metrics_bytes(metrics) > HEALTH_METRICS_BUDGET_BYTES);
    budget_health_metrics(metrics);
    let bytes = serde_json::to_vec(metrics).unwrap().len();
    assert!(bytes <= HEALTH_METRICS_BUDGET_BYTES, "{bytes}");
    assert_eq!(metrics["metrics_bytes"], bytes);
    assert_eq!(metrics["data_store_failed_roots"], 50);
    let names = metrics["data_store_failed"].as_array().unwrap();
    // Ancillary liveness yields first so all five bounded failure names survive.
    assert_eq!(names.len(), 5);
    assert_eq!(
        names.len() as u64 + metrics["data_store_failed_omitted"].as_u64().unwrap(),
        50
    );
    for (entry, path) in names.iter().zip(&paths) {
        assert_eq!(entry["reason"], reason::BIND_FAILED);
        assert!(entry["project_root"]
            .as_str()
            .unwrap()
            .contains(blake3::hash(path.as_bytes()).to_hex().as_str()));
    }
    assert_eq!(
        metrics["roots"][0]["data_store"]["reason"],
        reason::BIND_FAILED
    );
    // Ancillary liveness is a named gap rather than displacing failure evidence.
    assert_eq!(
        metrics["fresh_liveness"],
        json!({"omitted": true, "bytes": 11402})
    );
    let once = metrics.clone();
    budget_health_metrics(metrics);
    assert_eq!(*metrics, once, "budgeting must be idempotent");
}

#[test]
fn health_budget_groups_healthy_roots_before_degraded_refused_and_standing_rows() {
    for detail_bytes in [2000, 2600, 3400, 7000] {
        let mut roots = [
            "healthy-a",
            "degraded",
            "standing",
            "refused",
            "healthy-b",
            "healthy-c",
        ]
        .map(|name| {
            json!({
                "project_root": name, "state": "ready",
                "search_index": {"status": "ready"},
                "semantic_index": {"status": "disabled"},
                "callgraph_store": {"status": "ready"},
                "tier2": {"status": "ready"},
                "diagnostics_evidence": {"build_breaker_error": null,
                    "database_open_failed": false, "lsp_start_failures": {}},
                "detail": "x".repeat(detail_bytes)
            })
        });
        roots[1]["semantic_index"]["status"] = json!("degraded");
        roots[2]["standing"] = json!(true);
        roots[3]["standing_refusal"] = json!("resolved-path-drift refusal");
        let mut metrics = json!({"roots": roots, "root_details_omitted": 2})
            .as_object()
            .unwrap()
            .clone();
        budget_health_metrics(&mut metrics);
        let retained = metrics["roots"].as_array().unwrap();
        let names = retained
            .iter()
            .map(|row| row["project_root"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            names,
            ["refused", "degraded", "standing"],
            "detail_bytes={detail_bytes}"
        );
        assert_eq!(metrics["root_detail_gap"]["summarized"], 3);
        assert_eq!(metrics["root_details_omitted"], 2 + 6 - retained.len());
        assert_eq!(
            metrics["metrics_bytes"],
            serde_json::to_vec(&metrics).unwrap().len()
        );
        assert!(metrics["metrics_bytes"].as_u64().unwrap() <= HEALTH_METRICS_BUDGET_BYTES as u64);
    }
}

#[test]
fn health_budget_does_not_treat_unknown_or_nonready_roots_as_healthy() {
    let ready = json!({
        "state": "ready", "search_index": {"status": "ready"},
        "semantic_index": {"status": "disabled"}, "callgraph_store": {"status": "ready"},
        "tier2": {"status": "ready"},
        "views": {"pinned": true, "pending_paths": 0, "failed_paths": 0}
    });
    assert!(ordinary_ready_health_root(&ready));
    for (pointer, value) in [
        ("/state", json!("busy")),
        ("/search_index/status", json!("building")),
        ("/semantic_index/status", json!("degraded")),
        ("/callgraph_store/status", json!("absent")),
        ("/tier2/status", json!("building")),
        ("/views/pinned", json!(false)),
        ("/views/pending_paths", json!(1)),
        ("/views/failed_paths", json!(1)),
    ] {
        let mut root = ready.clone();
        *root.pointer_mut(pointer).unwrap() = value;
        assert!(!ordinary_ready_health_root(&root), "{pointer}");
    }
    for (field, value) in [
        ("standing", json!(true)),
        ("standing_refusal", json!("resolved-path-drift refusal")),
        ("cache_unavailable_reason", json!("storage unavailable")),
        ("suspended_domains", json!([{"domain": "search"}])),
        ("search_index", Value::Null),
        ("view_load_failures", json!({"trigram:unavailable": 1})),
        (
            "diagnostics_evidence",
            json!({"database_open_failed": true}),
        ),
        (
            "watcher",
            json!({"overflows_total": 1, "loss_unrecovered": true}),
        ),
        ("data_store", json!({"reason": "bind_failed"})),
    ] {
        let mut root = ready.clone();
        root[field] = value;
        assert!(!ordinary_ready_health_root(&root), "{field}");
    }
}

#[test]
fn a_failed_data_store_degrades_the_fleet_and_keeps_its_root_in_detail() {
    let one = DataStoreFailedRoots {
        count: 1,
        named: vec![("/Users/u/Documents".to_string(), "bind_failed")],
        ..Default::default()
    };
    // Warming alone is ok; a root whose data store failed is not warming.
    let (status, detail) =
        with_data_store_failures(root_health_rollup_state(0, 0, 0, 1, None), &one);
    assert_eq!(status, HealthStatus::Degraded);
    assert_eq!(
        detail.as_deref(),
        Some(
            "1 root(s) could not build or refresh their index store: \
             /Users/u/Documents (bind_failed); see roots[].data_store"
        )
    );
    // A fleet already degraded for another reason keeps that reason.
    let (status, detail) =
        with_data_store_failures(root_health_rollup_state(2, 2, 0, 0, None), &one);
    assert_eq!(status, HealthStatus::Degraded);
    assert_eq!(
        detail.as_deref(),
        Some("2 root actor(s) could not be snapshotted without contention")
    );
    // No failure: unchanged.
    assert_eq!(
        with_data_store_failures(
            root_health_rollup_state(0, 0, 0, 0, None),
            &DataStoreFailedRoots::default()
        ),
        (HealthStatus::Ok, None)
    );

    let mut root = json!({
        "project_root": "project", "state": "ready",
        "search_index": {"status": "off"}, "semantic_index": {"status": "disabled"},
        "callgraph_store": {"status": "off"}, "tier2": {"status": "ready"},
        "data_store": {"reason": "not_bound", "pending_edits": 0, "unparsed_files": 0},
    });
    assert!(ordinary_ready_health_root(&root), "not bound is settled");
    root["callgraph_store"]["status"] = json!("ready");
    root["data_store"]["failure"] =
        json!({"stage": "build", "error": "x".repeat(13000), "busy": false, "at_ms": 1});
    assert!(
        !ordinary_ready_health_root(&root),
        "a recorded failure stays in detail"
    );
    assert!(abbreviate_health_root(&mut root));
    assert_eq!(root["data_store"]["failure"]["stage"], "build");
}

fn data_store_health(
    reason: Option<&'static str>,
    failure: Option<(&'static str, bool)>,
) -> crate::data_layer::surfaces::DataStoreHealth {
    crate::data_layer::surfaces::DataStoreHealth {
        skipped_folders: 0,
        skipped_folder_note: None,
        reason,
        error: None,
        pending_edits: 0,
        unparsed_files: 0,
        document_meaning: None,
        failure: failure.map(
            |(stage, busy)| crate::data_layer::surfaces::DataStoreFailure {
                stage,
                error: "cannot walk the root: Operation not permitted".to_string(),
                busy,
                at_ms: 1,
            },
        ),
    }
}

#[test]
fn data_store_unreadable_folders_are_informational_and_keep_budgeted_identity() {
    let mut store = data_store_health(None, None);
    store.skipped_folders = 2;
    let root_path = format!("/work/{}/project", "long/".repeat(100));
    store.skipped_folder_note = Some(crate::data_layer::surfaces::skipped_folder_health_note(
        Path::new(&root_path),
        2,
    ));
    assert_eq!(data_store_failure_reason(&store), None);
    let failed = DataStoreFailedRoots::collect([(root_path.as_str(), &store)]);
    let state = root_health_rollup_state(0, 0, 0, 1, None);
    assert_eq!(with_data_store_failures(state.clone(), &failed), state);
    let mut root = json!({"project_root": root_path, "data_store": store});
    assert!(abbreviate_health_root(&mut root));
    assert_eq!(root["data_store"]["skipped_folders"], 2);
    assert_eq!(
        root["data_store"]["skipped_folder_note"],
        format!(
            "{}: index skipped 2 unreadable folders",
            abbreviated_health_path(&root_path)
        )
    );
}

#[test]
fn failed_index_store_roots_are_named_in_path_order_with_reasons_up_to_five() {
    use crate::data_layer::surfaces::reason;
    let healthy = data_store_health(None, None);
    let not_bound = data_store_health(
        Some(aft_engine::test_bridge::display_data::surfaces::NOT_BOUND),
        None,
    );
    let bind = data_store_health(Some(reason::BIND_FAILED), None);
    let newer = data_store_health(Some(reason::REQUIRES_NEWER_READER), None);
    let build = data_store_health(Some(reason::BUILD_FAILED), Some(("build", false)));
    // A failed build or refresh while the previous build still answers
    // reports no reason code; the recorded failure decides it.
    let busy_served = data_store_health(None, Some(("build", true)));
    let refresh_served = data_store_health(None, Some(("refresh", false)));
    let build_served = data_store_health(None, Some(("build", false)));
    let failed = DataStoreFailedRoots::collect([
        ("/r/h", &healthy),
        ("/r/f", &build),
        ("/r/a", &bind),
        ("/r/nb", &not_bound),
        ("/r/d", &refresh_served),
        ("/r/c", &busy_served),
        ("/r/b", &newer),
        ("/r/e", &build_served),
    ]);
    assert_eq!(failed.count, 6);
    let expected = [
        ("/r/a", reason::BIND_FAILED),
        ("/r/b", reason::REQUIRES_NEWER_READER),
        ("/r/c", reason::STORE_BUSY),
        ("/r/d", reason::REFRESH_FAILED),
        ("/r/e", reason::BUILD_FAILED),
    ];
    assert_eq!(
        failed.named,
        expected
            .iter()
            .map(|(root, reason)| (root.to_string(), *reason))
            .collect::<Vec<_>>()
    );

    let mut metrics = json!({});
    failed.insert_into(&mut metrics);
    assert_eq!(
        metrics,
        json!({
            "data_store_failed_roots": 6,
            "data_store_failed": expected
                .iter()
                .map(|(root, reason)| json!({"project_root": root, "reason": reason}))
                .collect::<Vec<_>>(),
            "data_store_failed_omitted": 1,
        })
    );
    let (status, detail) =
        with_data_store_failures(root_health_rollup_state(0, 0, 0, 0, None), &failed);
    assert_eq!(status, HealthStatus::Degraded);
    assert_eq!(
        detail.as_deref(),
        Some(
            "6 root(s) could not build or refresh their index store: /r/a (bind_failed), \
             /r/b (storage_requires_newer_reader), /r/c (store_busy), \
             /r/d (refresh_failed), /r/e (build_failed) and 1 more; \
             see roots[].data_store"
        )
    );

    // Nothing failed: no fields and no detail.
    let mut metrics = json!({});
    DataStoreFailedRoots::collect([("/r/h", &healthy), ("/r/nb", &not_bound)])
        .insert_into(&mut metrics);
    assert_eq!(metrics, json!({}));
}

#[test]
fn a_root_that_could_not_be_compared_with_its_files_is_named_with_that_reason() {
    use crate::data_layer::surfaces::reason;
    let served = data_store_health(None, Some(("compare", false)));
    let reported = data_store_health(Some(reason::COMPARE_FAILED), Some(("compare", false)));
    let failed = DataStoreFailedRoots::collect([("/r/a", &served), ("/r/b", &reported)]);
    assert_eq!(
        failed.named,
        [
            ("/r/a".to_string(), "compare_failed"),
            ("/r/b".to_string(), "compare_failed")
        ]
    );
}

#[test]
fn failed_index_store_root_names_add_at_most_one_kib_to_the_detail() {
    let bind = data_store_health(Some(crate::data_layer::surfaces::reason::BIND_FAILED), None);
    let base = |count: usize| {
        format!(
            "{count} root(s) could not build or refresh their index store; see roots[].data_store"
        )
    };
    // Five paths just short of abbreviation, five past it with a long
    // multi-byte basename (kept to 64 characters, up to 192 bytes here),
    // and fifty of the latter.
    let short_enough = (0..5)
        .map(|index| format!("/{index}{}", "p".repeat(158)))
        .collect::<Vec<_>>();
    let wide = (0..50)
        .map(|index| format!("/{index:02}/{}", "文".repeat(100)))
        .collect::<Vec<_>>();
    for (paths, all_named) in [
        (&short_enough[..], true),
        (&wide[..5], false),
        (&wide[..], false),
    ] {
        let failed = DataStoreFailedRoots::collect(paths.iter().map(|path| (path.as_str(), &bind)));
        assert_eq!(failed.named.len(), 5);
        let (_, detail) =
            with_data_store_failures(root_health_rollup_state(0, 0, 0, 0, None), &failed);
        let detail = detail.expect("a degraded detail");
        let added = detail.len() - base(paths.len()).len();
        assert!(
            added <= HEALTH_DATA_STORE_FAILED_DETAIL_BYTES,
            "the names added {added} bytes: {detail}"
        );
        let listed = failed
            .named
            .iter()
            .filter(|(root, _)| detail.contains(root.as_str()))
            .count();
        assert!(listed > 0, "{detail}");
        assert_eq!(listed == 5, all_named, "{detail}");
        // Every root is either named or counted.
        let rest = paths.len() - listed;
        assert_eq!(
            detail.contains(&format!(" and {rest} more;")),
            rest > 0,
            "{detail}"
        );
    }
}

#[test]
fn health_budget_keeps_findings_evidence_out_of_the_public_reply() {
    let cache = HealthRollupCache::new();
    let executor = Executor::new();
    let app = crate::test_app();
    let evidence = json!({
        "build_breaker_error": null, "database_open_failed": false,
        "lsp_start_failures": {("server".repeat(HEALTH_METRICS_BUDGET_BYTES / 6)): 3}
    });
    let mut rollup = allocator_rollup(&cache);
    rollup.status = HealthStatus::Degraded;
    rollup.detail = Some("1 standing root(s) refused current resolved-path identity".into());
    rollup.metrics["root_count"] = json!(1);
    rollup.metrics["roots"] = json!([{
        "project_root": "standing", "state": "ready", "standing": true,
        "standing_refusal": "resolved-path-drift refusal", "diagnostics_evidence": evidence
    }]);
    rollup.findings_metrics["roots"] = rollup.metrics["roots"].clone();
    cache.publish(Some(rollup));

    let report = build_health_report(
        &cache,
        &executor,
        &HashMap::new(),
        &DispatchPathMetrics::new(),
        &app,
    );
    assert_eq!(report.status, HealthStatus::Degraded);
    let metrics = report.metrics.unwrap();
    assert_eq!(metrics["roots"].as_array().unwrap().len(), 1);
    assert_eq!(
        metrics["roots"][0]["standing_refusal"],
        "resolved-path-drift refusal"
    );
    assert!(metrics["roots"][0].get("diagnostics_evidence").is_none());
    assert_eq!(metrics["root_details_omitted"], 0);
    assert!(metrics["metrics_bytes"].as_u64().unwrap() <= HEALTH_METRICS_BUDGET_BYTES as u64);
    assert_eq!(
        cache.snapshot().0.metrics["roots"][0]["diagnostics_evidence"],
        evidence
    );
    let findings = serde_json::to_value(cache.findings(1_000)).unwrap();
    assert!(findings
        .as_array()
        .unwrap()
        .iter()
        .any(|finding| finding["check"] == "lsp_start_failures"));
}

#[test]
fn bash_deadline_reply_log_proves_actual_daemon_handoff() {
    use std::cell::RefCell;
    let metrics = super::DispatchPathMetrics::new();
    let now = super::Instant::now();
    let mut frame = crate::subc::Frame::build_with_version(
        crate::subc::PROTOCOL_VERSION,
        crate::subc::FrameType::Request,
        crate::subc::control_flags(),
        1280,
        1,
        1335,
        serde_json::to_vec(&serde_json::json!({"name":"bash"})).unwrap(),
    )
    .unwrap();
    metrics.tool_received(&frame, now);
    let lines = RefCell::new(Vec::new());
    let sink = |line: &str| lines.borrow_mut().push(line.to_string());
    metrics.tool_replied_with(&frame, false, now, &sink);
    assert!(
        lines.borrow().is_empty(),
        "ingress cannot stand in for actual egress"
    );
    frame.header.ty = crate::subc::FrameType::Response;
    metrics.tool_replied_with(&frame, false, now + super::Duration::from_millis(12), &sink);
    assert_eq!(lines.borrow().len(), 1);
    assert!(lines.borrow()[0]
        .contains("channel=1280 epoch=1 corr=1335 total_ms=12 destination=subc_daemon"));
    assert!(metrics.unanswered_tools.lock().unwrap().is_empty());
    metrics.tool_replied_with(&frame, false, now, &sink);
    assert_eq!(
        lines.borrow().len(),
        1,
        "an untracked response is not a second handoff"
    );
}
#[test]
fn an_open_stream_is_answered_and_its_end_forgets_it() {
    use crate::subc::FrameType;
    let metrics = super::DispatchPathMetrics::new();
    let now = super::Instant::now();
    let frame = |ty, corr| {
        crate::subc::Frame::build_with_version(
            crate::subc::PROTOCOL_VERSION,
            ty,
            crate::subc::control_flags(),
            24,
            1,
            corr,
            serde_json::to_vec(&serde_json::json!({"method":"shells.watch"})).unwrap(),
        )
        .unwrap()
    };
    let lines = std::cell::RefCell::new(Vec::new());
    let sink = |line: &str| lines.borrow_mut().push(line.to_string());
    for corr in [1, 2] {
        metrics.tool_received(&frame(FrameType::Request, corr), now);
    }
    metrics.tool_replied(&frame(FrameType::StreamData, 1), false);
    metrics.warn_unanswered_tools_with(now + super::Duration::from_secs(26), &sink);
    assert_eq!(lines.borrow().len(), 1, "{:?}", lines.borrow());
    assert!(lines.borrow()[0].contains("name=shells.watch channel=24 epoch=1 corr=2"));

    for corr in [1, 2] {
        metrics.tool_replied(&frame(FrameType::StreamEnd, corr), false);
    }
    assert!(metrics.unanswered_tools.lock().unwrap().is_empty());
}

#[test]
fn a_call_that_waits_for_its_step_is_not_reported_as_unanswered() {
    use std::cell::RefCell;
    let metrics = super::DispatchPathMetrics::new();
    let now = super::Instant::now();
    let request = crate::subc::Frame::build_with_version(
        crate::subc::PROTOCOL_VERSION,
        crate::subc::FrameType::Request,
        crate::subc::control_flags(),
        24,
        1,
        1189,
        serde_json::to_vec(&serde_json::json!({"name":"read"})).unwrap(),
    )
    .unwrap();
    let route = super::super::route_key(24, 1);
    let lines = RefCell::new(Vec::new());
    let sink = |line: &str| lines.borrow_mut().push(line.to_string());

    metrics.tool_received(&request, now);
    metrics.tool_waits_for_step(route, 1189, true);
    metrics.warn_unanswered_tools_with(now + super::Duration::from_secs(300), &sink);
    assert!(lines.borrow().is_empty());

    metrics.tool_waits_for_step(route, 1189, false);
    let resumed = super::Instant::now();
    metrics.warn_unanswered_tools_with(resumed + super::Duration::from_secs(20), &sink);
    assert!(lines.borrow().is_empty());
    metrics.warn_unanswered_tools_with(resumed + super::Duration::from_secs(26), &sink);
    assert!(lines.borrow()[0].contains("name=read channel=24 epoch=1 corr=1189"));
}

#[test]
fn bash_deadline_watchdog_logs_unanswered_calls_until_actual_write() {
    use std::cell::RefCell;
    let metrics = super::DispatchPathMetrics::new();
    let now = super::Instant::now();
    let request = crate::subc::Frame::build_with_version(
        crate::subc::PROTOCOL_VERSION,
        crate::subc::FrameType::Request,
        crate::subc::control_flags(),
        24,
        1,
        1188,
        serde_json::to_vec(&serde_json::json!({"name":"bash"})).unwrap(),
    )
    .unwrap();
    metrics.tool_received(&request, now);
    metrics.set_bash_unanswered_deadline(
        super::super::route_key(24, 1),
        1188,
        now + super::Duration::from_secs(25),
    );
    let lines = RefCell::new(Vec::new());
    let sink = |line: &str| lines.borrow_mut().push(line.to_string());
    metrics.warn_unanswered_tools_with(now + super::Duration::from_secs(24), &sink);
    assert!(lines.borrow().is_empty());
    metrics.warn_unanswered_tools_with(now + super::Duration::from_secs(25), &sink);
    assert_eq!(lines.borrow().len(), 1);
    assert!(lines.borrow()[0].contains("name=bash channel=24 epoch=1 corr=1188"));
    metrics.warn_unanswered_tools_with(now + super::Duration::from_secs(30), &sink);
    assert_eq!(
        lines.borrow().len(),
        1,
        "warn only once per unanswered call"
    );
    let mut reply = request;
    reply.header.ty = crate::subc::FrameType::Response;
    metrics.tool_replied(&reply, false);
    assert!(metrics.unanswered_tools.lock().unwrap().is_empty());
}

#[test]
fn subscription_streams_do_not_get_unary_deadline_warnings() {
    use std::cell::RefCell;

    let metrics = super::DispatchPathMetrics::new();
    let now = super::Instant::now();
    let request = |corr, body: serde_json::Value| {
        crate::subc::Frame::build_with_version(
            crate::subc::PROTOCOL_VERSION,
            crate::subc::FrameType::Request,
            crate::subc::control_flags(),
            24,
            1,
            corr,
            serde_json::to_vec(&body).unwrap(),
        )
        .unwrap()
    };
    let subscription = request(1187, serde_json::json!({"op": "bg_events"}));
    let unary = request(1188, serde_json::json!({"name": "configure"}));
    metrics.tool_received(&subscription, now);
    metrics.tool_received(&unary, now);

    let lines = RefCell::new(Vec::new());
    let sink = |line: &str| lines.borrow_mut().push(line.to_string());
    metrics.warn_unanswered_tools_with(now + super::Duration::from_secs(26), &sink);

    assert_eq!(lines.borrow().len(), 1);
    assert!(lines.borrow()[0].contains("corr=1188"));
    assert!(!lines.borrow()[0].contains("corr=1187"));
    metrics.warn_unanswered_tools_with(now + super::Duration::from_secs(52), &sink);
    assert_eq!(lines.borrow().len(), 1, "unary calls warn only once");
}

#[test]
fn bash_watch_deadline_warning_uses_its_effective_wait_and_grace() {
    use std::cell::RefCell;

    let worker_limit_ms = 180_000;
    let primary_cap_ms = 120_000;
    let requested_ms = super::bash_watch_warning_wait_ms(
        &serde_json::json!({"timeout_ms": 60_000}),
        false,
        worker_limit_ms,
        primary_cap_ms,
    )
    .unwrap();
    assert_eq!(requested_ms, 60_000);
    assert_eq!(
        super::bash_watch_warning_wait_ms(
            &serde_json::json!({"timeoutMs": 60_000}),
            false,
            worker_limit_ms,
            primary_cap_ms,
        ),
        Some(60_000)
    );
    assert_eq!(
        super::bash_watch_warning_wait_ms(
            &serde_json::json!({}),
            true,
            worker_limit_ms,
            primary_cap_ms,
        ),
        Some(worker_limit_ms)
    );
    assert_eq!(
        super::bash_watch_warning_wait_ms(
            &serde_json::json!({}),
            false,
            worker_limit_ms,
            primary_cap_ms,
        ),
        Some(crate::commands::bash_watch::DEFAULT_PRIMARY_WATCH_TIMEOUT_MS)
    );
    assert_eq!(
        super::bash_watch_warning_wait_ms(
            &serde_json::json!({"background": true, "timeout_ms": 60_000}),
            true,
            worker_limit_ms,
            primary_cap_ms,
        ),
        Some(worker_limit_ms)
    );

    let metrics = super::DispatchPathMetrics::new();
    let now = super::Instant::now();
    let request = crate::subc::Frame::build_with_version(
        crate::subc::PROTOCOL_VERSION,
        crate::subc::FrameType::Request,
        crate::subc::control_flags(),
        24,
        1,
        1186,
        serde_json::to_vec(&serde_json::json!({
            "name": "bash_watch",
            "arguments": {"timeout_ms": requested_ms},
        }))
        .unwrap(),
    )
    .unwrap();
    metrics.tool_received(&request, now);
    metrics.set_bash_watch_unanswered_wait(super::super::route_key(24, 1), 1186, requested_ms);

    let lines = RefCell::new(Vec::new());
    let sink = |line: &str| lines.borrow_mut().push(line.to_string());
    metrics.warn_unanswered_tools_with(now + super::Duration::from_secs(25), &sink);
    assert!(lines.borrow().is_empty());
    metrics.warn_unanswered_tools_with(now + super::Duration::from_millis(65_000), &sink);
    assert_eq!(lines.borrow().len(), 1);
    assert!(lines.borrow()[0].contains("name=bash_watch"));
}

#[tokio::test(start_paused = true)]
async fn bash_deadline_watchdog_uses_the_internal_reply_budget() {
    use crate::blocking_wait::ReplyBudget;
    use std::cell::RefCell;

    let metrics = DispatchPathMetrics::new();
    let now = || tokio::time::Instant::now().into_std();
    let receipt = now();
    let route = super::super::route_key(24, 1);
    let request = |corr, body: Value| {
        Frame::build_with_version(
            crate::subc::PROTOCOL_VERSION,
            crate::subc::FrameType::Request,
            crate::subc::control_flags(),
            route.channel,
            route.epoch,
            corr,
            serde_json::to_vec(&body).unwrap(),
        )
        .unwrap()
    };
    let fallback = request(
        1188,
        json!({"name":"bash", "arguments":{"wait":true,"timeout":40000}}),
    );
    metrics.tool_received(&fallback, receipt);
    let wall = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let explicit = request(1189, json!({"name":"bash", "deadline_ms":wall + 60_000}));
    metrics.tool_received(&explicit, receipt);
    let admitted = ReplyBudget::new(receipt, Some(receipt + Duration::from_secs(60)));
    metrics.set_bash_unanswered_deadline(route, 1189, admitted.deadline);

    let lines = RefCell::new(Vec::new());
    let sink = |line: &str| lines.borrow_mut().push(line.to_owned());
    tokio::time::advance(Duration::from_millis(29_999)).await;
    metrics.warn_unanswered_tools_with(now(), &sink);
    assert!(lines.borrow().is_empty());
    tokio::time::advance(Duration::from_millis(1)).await;
    metrics.warn_unanswered_tools_with(now(), &sink);
    assert_eq!(lines.borrow().len(), 1);
    assert!(lines.borrow()[0].contains("corr=1189 elapsed_ms=30000 deadline_class_ms=30000"));
    tokio::time::advance(Duration::from_millis(1_805_999)).await;
    metrics.warn_unanswered_tools_with(now(), &sink);
    assert_eq!(lines.borrow().len(), 1);
    tokio::time::advance(Duration::from_millis(1)).await;
    metrics.warn_unanswered_tools_with(now(), &sink);
    assert_eq!(lines.borrow().len(), 2);
    assert!(lines.borrow()[1].contains("corr=1188 elapsed_ms=1836000 deadline_class_ms=1836000"));
}

#[test]
fn root_broadcast_pressure_warns_per_root_and_kind_once_per_minute() {
    let (_dir_a, a) = test_root("broadcast-warning-a");
    let (_dir_b, b) = test_root("broadcast-warning-b");
    let metrics = DispatchPathMetrics::new();
    let logs = std::cell::RefCell::new(Vec::<String>::new());
    let capture = |line: &str| logs.borrow_mut().push(line.to_owned());
    let now = Instant::now();
    metrics.record_root_broadcast_with(&a, "status_changed", 1024, 1024, now, &capture);
    assert!(
        logs.borrow().is_empty(),
        "threshold is strictly greater than 1 MiB"
    );
    metrics.record_root_broadcast_with(&a, "status_changed", 22_000, 50, now, &capture);
    metrics.record_root_broadcast_with(
        &a,
        "status_changed",
        22_000,
        50,
        now + Duration::from_secs(10),
        &capture,
    );
    metrics.record_root_broadcast_with(
        &a,
        "status_changed",
        22_000,
        50,
        now + Duration::from_secs(60),
        &capture,
    );
    metrics.record_root_broadcast_with(
        &a,
        "configure_warnings",
        22_000,
        50,
        now + Duration::from_secs(60),
        &capture,
    );
    metrics.record_root_broadcast_with(
        &b,
        "status_changed",
        22_000,
        50,
        now + Duration::from_secs(60),
        &capture,
    );
    assert_eq!(logs.borrow().len(), 4);
    assert!(logs.borrow()[0].contains("kind=status_changed body_bytes=22000 route_count=50"));
    assert!(logs.borrow()[2].contains("kind=configure_warnings"));
    assert!(logs.borrow()[3].contains(&b.as_path().display().to_string()));
    assert_eq!(
        metrics.snapshot(&HashMap::new())["writer"]["root_broadcast_over_1mib_total"],
        5
    );
}

#[test]
fn status_push_backstop_logs_component_sizes_and_counts_suppressed_events() {
    let (_dir, root) = test_root("status-compaction-observability");
    let frame = crate::protocol::StatusChangedFrame::new(
        None,
        json!({"semantic_index":{"status":"loading","entries_done":42_000,"error":"\u{0000}".repeat(12_000)}}),
    );
    let body = crate::status_push::bounded_body(&frame);
    assert!(body.compacted);
    let metrics = DispatchPathMetrics::new();
    let logs = std::cell::RefCell::new(Vec::<String>::new());
    let capture = |line: &str| logs.borrow_mut().push(line.to_owned());
    let now = Instant::now();
    metrics.record_status_push_with(&root, &body, 1, now, &capture);
    metrics.record_status_push_with(&root, &body, 1, now + Duration::from_secs(10), &capture);
    metrics.record_status_push_with(&root, &body, 1, now + Duration::from_secs(60), &capture);
    assert_eq!(
        logs.borrow().len(),
        2,
        "compaction warnings share the existing per-root/kind rate limit"
    );
    let logs = logs.borrow();
    assert!(logs[0].contains("kind=status_changed"));
    assert!(logs[0].contains(&format!("body_bytes={}", body.original_bytes)));
    assert!(logs[0].contains("recipients=1"));
    assert!(logs[0].contains("top_level_field_bytes={\"semantic_index\":"));
    assert!(logs[0].contains(&root.as_path().display().to_string()));
    assert_eq!(
        metrics.snapshot(&HashMap::new())["writer"]["status_push_compacted_total"],
        3
    );
    assert_eq!(
        metrics.snapshot(&HashMap::new())["writer"]["root_broadcast_over_1mib_total"],
        0
    );
}
use serde_json::json;

// Health fixtures own their roots, not the work other tests in this
// process do for theirs. The reply lists rows from process-wide registries
// (indexing jobs, cold-build slots, view publications, write-ledger
// writers, stopped fleet routes) next to the root detail, and a fixture's
// reply sits close to its byte budget: other tests' rows can push the
// fixture's root detail out of it. Fixture replies keep only the rows of
// the executor's own roots, and no store sweep observations. Production
// supplies the live registries and the live sweep snapshot.
fn build_health_report(
    cache: &HealthRollupCache,
    executor: &Executor,
    pending_binds: &HashMap<RouteChannel, PendingBind>,
    metrics: &DispatchPathMetrics,
    app: &App,
) -> HealthReport {
    let roots = fixture_roots(executor);
    let roots = roots
        .iter()
        .map(std::path::PathBuf::as_path)
        .collect::<Vec<_>>();
    build_health_report_with_indexing(
        cache,
        executor,
        pending_binds,
        metrics,
        app,
        |warming_roots| {
            crate::cold_build_limiter::progress::snapshot_for_roots(&roots, warming_roots)
        },
    )
}

/// A fixture reply whose indexing jobs the caller chooses.
fn build_health_report_with_indexing(
    cache: &HealthRollupCache,
    executor: &Executor,
    pending_binds: &HashMap<RouteChannel, PendingBind>,
    metrics: &DispatchPathMetrics,
    app: &App,
    indexing_snapshot: impl FnOnce(u64) -> crate::cold_build_limiter::progress::Snapshot,
) -> HealthReport {
    fixture_health_report(
        cache,
        executor,
        pending_binds,
        metrics,
        app,
        indexing_snapshot,
    )
}

/// A fixture reply whose indexing jobs the caller chooses.
fn fixture_health_report(
    cache: &HealthRollupCache,
    executor: &Executor,
    pending_binds: &HashMap<RouteChannel, PendingBind>,
    metrics: &DispatchPathMetrics,
    app: &App,
    indexing_snapshot: impl FnOnce(u64) -> crate::cold_build_limiter::progress::Snapshot,
) -> HealthReport {
    let roots = fixture_roots(executor);
    let mut report = super::assemble_health_report(
        cache,
        executor,
        pending_binds,
        metrics,
        app,
        indexing_snapshot,
    );
    // Drop other tests' rows before the budget decides what fits.
    if let Some(Value::Object(metrics)) = report.metrics.as_mut() {
        retain_fixture_process_rows(metrics, &roots);
    }
    budget_health_report(&mut report);
    report
}

/// The roots registered with a fixture's executor. A read that finds the
/// scheduler busy owns none, so it keeps no process-wide rows.
fn fixture_roots(executor: &Executor) -> Vec<std::path::PathBuf> {
    executor
        .try_actor_entries()
        .unwrap_or_default()
        .into_iter()
        .map(|(root, _)| root.as_path().to_path_buf())
        .collect()
}

/// Keeps the rows of the process-wide work lists that name a fixture root
/// or a path under one, and drops the rows other tests added.
fn retain_fixture_process_rows(
    metrics: &mut serde_json::Map<String, Value>,
    roots: &[std::path::PathBuf],
) {
    let owned = |row: &Value, field: &str| {
        row[field]
            .as_str()
            .is_some_and(|path| roots.iter().any(|root| Path::new(path).starts_with(root)))
    };
    for (section, list, field) in [
        ("cold_build_limiter", Some("holders"), "root"),
        ("cold_build_limiter", Some("queued"), "root"),
        ("dispatch_path", Some("off_lane_jobs"), "root"),
        ("write_ledger_top_10m", None, "root_id"),
    ] {
        let rows = metrics.get_mut(section).and_then(|value| match list {
            Some(list) => value.get_mut(list),
            None => Some(value),
        });
        if let Some(Value::Array(rows)) = rows {
            rows.retain(|row| owned(row, field));
        }
    }
}

fn test_health_report(
    executor: &Executor,
    pending_binds: &HashMap<RouteChannel, PendingBind>,
    metrics: &DispatchPathMetrics,
    app: &App,
) -> HealthReport {
    let cache = HealthRollupCache::new();
    let root_count = executor.actor_entries().len() as u64;
    if root_count == 0 {
        cache.refresh(executor, app);
    } else {
        refresh_until_root_count(&cache, executor, app, root_count);
    }
    // These tests own an executor, not the process-wide indexing work of
    // other tests. Live indexing has its own root-scoped fixture below.
    build_health_report_with_indexing(
        &cache,
        executor,
        pending_binds,
        metrics,
        app,
        |warming_roots| crate::cold_build_limiter::progress::Snapshot {
            running: Vec::new(),
            queued: Vec::new(),
            warming_roots,
            omitted: crate::cold_build_limiter::progress::Omitted {
                running: 0,
                queued: 0,
            },
        },
    )
}

fn health_report_after_scheduler_contention(
    test_name: &str,
    mut read_report: impl FnMut() -> HealthReport,
) -> HealthReport {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let report = read_report();
        // Indexing started by other tests in the process can prefix the
        // detail ("<indexing>; <contention>"), so match the contention
        // text anywhere; an exact match would return a contended report.
        let contended = report
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains(EXECUTOR_SCHEDULER_CONTENTION_DETAIL));
        if !contended {
            return report;
        }
        assert!(
            Instant::now() < deadline,
            "{test_name}: scheduler remained contended for 30 seconds"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn health_report_while_scheduler_locked(
    executor: &Executor,
    build_report: impl FnOnce() -> HealthReport,
) -> HealthReport {
    std::thread::scope(|scope| {
        // Both channel ends live inside the scope closure, so a panic here
        // drops the release sender before the scope joins the holder, and
        // the holder's recv returns instead of blocking forever.
        let (held_tx, held_rx) = crossbeam_channel::bounded(1);
        let (release_tx, release_rx) = crossbeam_channel::bounded::<()>(1);
        let holder = scope.spawn(move || {
            executor.hold_state_lock_for_test(|| {
                held_tx.send(()).expect("signal held scheduler lock");
                let _ = release_rx.recv();
            });
        });
        held_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("scheduler lock holder starts");
        let report = build_report();
        release_tx.send(()).expect("release scheduler lock holder");
        holder.join().expect("scheduler lock holder joins");
        report
    })
}

#[test]
fn health_reports_live_indexing_and_root_identity_headline() {
    let executor = Executor::new();
    let metrics = DispatchPathMetrics::new();
    let app = crate::test_app();
    let foreign_root = tempfile::tempdir().unwrap();
    let _foreign = crate::cold_build_limiter::progress::start(
        foreign_root.path(),
        "unrelated work",
        None,
        crate::cold_build_limiter::progress::StartLog::Quiet,
    );
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().join("openclaw");
    let _fill = crate::cold_build_limiter::progress::start(
        &root,
        "semantic view fill",
        Some(31_705),
        crate::cold_build_limiter::progress::StartLog::Info,
    );
    crate::cold_build_limiter::progress::phase("embedding", Some(31_705));
    crate::cold_build_limiter::progress::advance(1_280);
    crate::cold_build_limiter::progress::embedded(9_000);
    let _queued =
        crate::cold_build_limiter::progress::queued(&root.to_string_lossy(), "semantic build");
    let cache = HealthRollupCache::new();
    cache.refresh(&executor, &app);
    let report = build_health_report_with_indexing(
        &cache,
        &executor,
        &HashMap::new(),
        &metrics,
        &app,
        |warming_roots| {
            crate::cold_build_limiter::progress::snapshot_for_root(&root, warming_roots)
        },
    );
    let value = report.metrics.as_ref().unwrap();
    let indexing = &value["indexing"];
    let running = indexing["running"].as_array().expect("live indexing block");
    let fill = running
        .iter()
        .find(|row| row["root"].as_str() == Some(root.to_string_lossy().as_ref()))
        .unwrap();
    assert_eq!(fill["done"], 1_280);
    assert_eq!(fill["total"], 31_705);
    assert_eq!(fill["chunks_embedded"], 9_000);
    assert_eq!(fill["phase"], "embedding");
    let headline = value["headline"]
        .as_array()
        .expect("CLI headline selection");
    let expected_headline =
        ["actor_count", "warming_roots", "snapshot_age_ms"].map(|key| json!(key));
    assert_eq!(headline, &expected_headline);
    for key in headline {
        let key = key.as_str().expect("headline keys are strings");
        assert!(value.get(key).is_some(), "headline key {key} is absent");
        assert!(value[key].is_number(), "headline key {key} is not numeric");
    }
    for row in running.iter().chain(indexing["queued"].as_array().unwrap()) {
        let identity = ["project_root", "id", "name", "module_id", "path", "root"]
            .into_iter()
            .find(|key| row[*key].is_string());
        assert_eq!(identity, Some("root"));
    }
    eprintln!("SAMPLE detail: {}", report.detail.unwrap());
    eprintln!("SAMPLE indexing: {}", indexing);
}

#[test]
fn fixture_reply_lists_only_the_process_wide_work_of_its_own_roots() {
    let executor = Executor::new();
    let (_dir, root) = test_root("fixture-owned-process-rows");
    assert!(executor.register_actor(root.clone(), test_ctx()));
    // The registration wake can hold the scheduler lock during the fixture's
    // root lookup and release it before the report checks for a busy
    // scheduler. Wait for the wake to finish and the root to be readable.
    let dispatch_loop = executor.dispatch_loop_liveness();
    let deadline = Instant::now() + Duration::from_secs(30);
    while dispatch_loop.has_pending_work()
        || !executor
            .try_actor_entries()
            .is_some_and(|entries| entries.iter().any(|(actor_root, _)| actor_root == &root))
    {
        assert!(
            Instant::now() < deadline,
            "the fixture could not read its registered root from the scheduler"
        );
        std::thread::yield_now();
    }
    // Another test's job, registered in the same process-wide registry.
    let foreign = tempfile::tempdir().unwrap();
    let _foreign = crate::cold_build_limiter::progress::start(
        foreign.path(),
        "foreign build",
        None,
        crate::cold_build_limiter::progress::StartLog::Quiet,
    );
    let _own = crate::cold_build_limiter::progress::start(
        root.as_path(),
        "own build",
        None,
        crate::cold_build_limiter::progress::StartLog::Quiet,
    );
    let app = crate::test_app();
    let cache = HealthRollupCache::new();

    let report = refresh_until_root_count(&cache, &executor, &app, 1);
    let metrics = report.metrics.expect("health metrics");
    let running = metrics["indexing"]["running"]
        .as_array()
        .expect("indexing rows")
        .iter()
        .map(|row| row["kind"].clone())
        .collect::<Vec<_>>();
    assert_eq!(running, vec![json!("own build")], "{metrics:#}");

    // The registries without a root-scoped snapshot are scoped by their
    // rows' root, keeping paths under a fixture root too.
    let own = root.as_path().display().to_string();
    let nested = root.as_path().join("checkpoints").display().to_string();
    let other = foreign.path().display().to_string();
    let mut synthetic = json!({
        "cold_build_limiter": {
            "holders": [{ "root": own }, { "root": other }],
            "queued": [{ "root": other }],
        },
        "dispatch_path": { "off_lane_jobs": [{ "root": other }, { "root": own }] },
        "write_ledger_top_10m": [{ "root_id": nested }, { "root_id": other }],
    })
    .as_object()
    .expect("synthetic metrics")
    .clone();
    retain_fixture_process_rows(&mut synthetic, &[root.as_path().to_path_buf()]);
    assert_eq!(
        Value::Object(synthetic),
        json!({
            "cold_build_limiter": { "holders": [{ "root": own }], "queued": [] },
            "dispatch_path": { "off_lane_jobs": [{ "root": own }] },
            "write_ledger_top_10m": [{ "root_id": nested }],
        })
    );
}

#[test]
fn indexing_detail_renders_owned_snapshot_with_known_and_unknown_eta() {
    use crate::cold_build_limiter::progress::{Omitted, Queued, Running, Snapshot};
    let mut snapshot = Snapshot {
        running: vec![Running {
            root: "/fake/openclaw".to_owned(),
            root_label: "openclaw".to_owned(),
            kind: "semantic view fill".to_owned(),
            phase: "embedding",
            started_at_ms: 1,
            done: 1_280,
            total: Some(31_705),
            chunks_embedded: Some(9_000),
            rate_per_minute: Some(28.17),
            eta_seconds: Some(64_800.0),
            age_seconds: 60.0,
        }],
        queued: vec![Queued {
            root: "/fake/hermes-agent".to_owned(),
            kind: "semantic build".to_owned(),
            waited_seconds: 5.0,
        }],
        warming_roots: 49,
        omitted: Omitted {
            running: 0,
            queued: 2,
        },
    };
    assert_eq!(indexing_detail(&snapshot).as_deref(), Some(
        "indexing: semantic view fill openclaw 1,280/31,705 files (~18 h, ~28 files/min) [embedding], 3 queued; 49 roots warming"));
    snapshot.running[0].total = None;
    snapshot.running[0].eta_seconds = None;
    snapshot.running[0].rate_per_minute = None;
    assert_eq!(indexing_detail(&snapshot).as_deref(), Some(
        "indexing: semantic view fill openclaw 1,280 files (total measuring) [embedding; measuring rate], 3 queued; 49 roots warming"));
}

#[test]
fn indexing_detail_shows_measured_rate_without_eta_when_total_is_unknown() {
    use crate::cold_build_limiter::progress::{Omitted, Running, Snapshot};
    let snapshot = Snapshot {
        running: vec![Running {
            root: "/fake/openclaw".to_owned(),
            root_label: "openclaw".to_owned(),
            kind: "semantic view fill".to_owned(),
            phase: "embedding",
            started_at_ms: 1,
            done: 1_280,
            total: None,
            chunks_embedded: None,
            rate_per_minute: Some(28.17),
            eta_seconds: None,
            age_seconds: 60.0,
        }],
        queued: Vec::new(),
        warming_roots: 0,
        omitted: Omitted {
            running: 0,
            queued: 0,
        },
    };
    let detail = indexing_detail(&snapshot).unwrap();
    assert!(detail.contains("total measuring"), "{detail}");
    assert!(detail.contains("~28 files/min"), "{detail}");
    assert_eq!(detail.matches('~').count(), 1, "{detail}");
    assert!(!detail.contains("?"), "{detail}");

    let mut varied = snapshot;
    varied.running[0].rate_per_minute = Some(0.2);
    let detail = indexing_detail(&varied).unwrap();
    assert!(detail.contains("~12 files/h"), "{detail}");

    varied.running[0].rate_per_minute = Some(720.0);
    let detail = indexing_detail(&varied).unwrap();
    assert!(detail.contains("~12 files/s"), "{detail}");
}

#[test]
fn indexing_detail_does_not_estimate_from_an_unmeasured_rate() {
    use crate::cold_build_limiter::progress::{Omitted, Running, Snapshot};
    let snapshot = Snapshot {
        running: vec![Running {
            root: "/fake/openclaw".to_owned(),
            root_label: "openclaw".to_owned(),
            kind: "semantic view fill".to_owned(),
            phase: "embedding",
            started_at_ms: 1,
            done: 0,
            total: Some(100),
            chunks_embedded: None,
            rate_per_minute: None,
            eta_seconds: Some(100.0),
            age_seconds: 0.5,
        }],
        queued: Vec::new(),
        warming_roots: 0,
        omitted: Omitted {
            running: 0,
            queued: 0,
        },
    };
    let detail = indexing_detail(&snapshot).unwrap();
    assert!(detail.contains("measuring rate"), "{detail}");
    assert!(!detail.contains("files/s"), "{detail}");
    assert!(!detail.contains("~"), "{detail}");
}

#[test]
fn indexing_detail_uses_preparing_for_unknown_totals_at_start() {
    use crate::cold_build_limiter::progress::{Omitted, Running, Snapshot};
    let snapshot = Snapshot {
        running: vec![Running {
            root: "/fake/openclaw".to_owned(),
            root_label: "openclaw".to_owned(),
            kind: "view publication".to_owned(),
            phase: "starting",
            started_at_ms: 1,
            done: 0,
            total: None,
            chunks_embedded: None,
            rate_per_minute: None,
            eta_seconds: None,
            age_seconds: 0.0,
        }],
        queued: Vec::new(),
        warming_roots: 0,
        omitted: Omitted {
            running: 0,
            queued: 0,
        },
    };

    let detail = indexing_detail(&snapshot).unwrap();
    assert!(detail.contains("preparing [starting]"), "{detail}");
    assert!(!detail.contains("0/?"), "{detail}");
    assert!(!detail.contains("none"), "{detail}");
    assert!(!detail.contains("files/s"), "{detail}");
    assert!(!detail.contains("~"), "{detail}");
}

#[test]
fn indexing_detail_never_emits_an_empty_header_for_queued_or_omitted_work() {
    use crate::cold_build_limiter::progress::{Omitted, Queued, Snapshot};
    let queued = Snapshot {
        running: Vec::new(),
        queued: vec![Queued {
            root: "/fake/openclaw".to_owned(),
            kind: "semantic build".to_owned(),
            waited_seconds: 1.0,
        }],
        warming_roots: 2,
        omitted: Omitted {
            running: 0,
            queued: 0,
        },
    };
    assert_eq!(
        indexing_detail(&queued).as_deref(),
        Some("indexing: 1 queued; 2 roots warming")
    );

    let omitted = Snapshot {
        running: Vec::new(),
        queued: Vec::new(),
        warming_roots: 0,
        omitted: Omitted {
            running: 2,
            queued: 0,
        },
    };
    assert_eq!(
        indexing_detail(&omitted).as_deref(),
        Some("indexing: 2 running; details omitted")
    );
    assert!(indexing_detail(&Snapshot {
        running: Vec::new(),
        queued: Vec::new(),
        warming_roots: 0,
        omitted: Omitted {
            running: 0,
            queued: 0,
        },
    })
    .is_none());
}

#[test]
fn health_headline_omits_indexing_when_there_are_no_work_rows() {
    use crate::cold_build_limiter::progress::{Omitted, Snapshot};
    let executor = Executor::new();
    let dispatch_metrics = DispatchPathMetrics::new();
    let app = crate::test_app();
    let cache = HealthRollupCache::new();
    cache.refresh(&executor, &app);
    let report = build_health_report_with_indexing(
        &cache,
        &executor,
        &HashMap::new(),
        &dispatch_metrics,
        &app,
        |_| Snapshot {
            running: Vec::new(),
            queued: Vec::new(),
            warming_roots: 0,
            omitted: Omitted {
                running: 0,
                queued: 0,
            },
        },
    );
    let metrics = report.metrics.unwrap();
    assert!(metrics["indexing"].is_object());
    let headline = metrics["headline"]
        .as_array()
        .expect("CLI headline selection");
    let expected_headline =
        ["actor_count", "warming_roots", "snapshot_age_ms"].map(|key| json!(key));
    assert_eq!(headline, &expected_headline);
    for key in headline {
        let key = key.as_str().expect("headline keys are strings");
        assert!(metrics.get(key).is_some(), "headline key {key} is absent");
        assert!(
            metrics[key].is_number(),
            "headline key {key} is not numeric"
        );
    }
}

#[test]
fn frame_loop_owes_a_turn_only_after_its_promised_wake_passes() {
    let metrics = DispatchPathMetrics::new();
    assert!(
        !metrics.frame_loop_has_pending_work(),
        "a loop that never parked promised nothing"
    );

    metrics.mark_frame_loop_tick();
    metrics.publish_frame_loop_wake_deadline(Duration::from_secs(60));
    assert!(!metrics.frame_loop_has_pending_work());

    metrics.publish_frame_loop_wake_deadline(Duration::ZERO);
    std::thread::sleep(Duration::from_millis(20));
    assert!(metrics.frame_loop_has_pending_work());
    assert!(metrics.frame_loop_progress_age() >= Duration::from_millis(20));

    metrics.clear_frame_loop_wake_deadline();
    assert!(!metrics.frame_loop_has_pending_work());
}

#[test]
fn health_reports_slow_bind_acks_in_the_window_and_the_worst_latency() {
    let metrics = DispatchPathMetrics::new();
    let executor = Executor::new();
    let app = crate::test_app();
    let quiet = test_health_report(&executor, &HashMap::new(), &metrics, &app);
    let quiet_acks = &quiet.metrics.as_ref().unwrap()["dispatch_path"]["bind_acks"];
    assert_eq!(quiet_acks["count"], 0);
    assert_eq!(quiet_acks["slow_count"], 0);
    assert!(quiet_acks["worst_ms"].is_null());

    for latency_ms in [40, 6_100, 26_500, 900, 17_800] {
        metrics.record_bind_ack(Duration::from_millis(latency_ms));
    }
    let report = test_health_report(&executor, &HashMap::new(), &metrics, &app);
    let acks = &report.metrics.as_ref().unwrap()["dispatch_path"]["bind_acks"];
    assert_eq!(acks["count"], 5);
    assert_eq!(acks["slow_count"], 3, "acks over 5 s: {acks}");
    assert_eq!(acks["slow_threshold_ms"], 5_000);
    assert_eq!(acks["worst_ms"], 26_500);
    assert_eq!(acks["worst_since_start_ms"], 26_500);
    // Buckets: 40 -> 50, 900 -> 1000, 6100 -> 8000, 17800 -> 20000,
    // 26500 -> 30000; nearest rank of p50 is the third sample.
    assert_eq!(acks["percentiles"]["p50_ms"], 8_000, "{acks}");
    assert_eq!(acks["percentiles"]["p90_ms"], 30_000, "{acks}");
    assert_eq!(acks["percentiles"]["p99_ms"], 30_000, "{acks}");
    assert_eq!(acks["percentiles_since_start"], acks["percentiles"]);
    assert!(quiet_acks["percentiles"]["p50_ms"].is_null());
}

#[test]
fn bind_ack_window_forgets_old_acks_but_keeps_the_all_time_worst() {
    let mut acks = BindAckLatencies::default();
    let start = Instant::now();
    acks.record(start, Duration::from_secs(9));
    acks.record(start + Duration::from_secs(1), Duration::from_millis(30));
    let later = start + BIND_ACK_WINDOW + Duration::from_secs(1);
    acks.record(later, Duration::from_millis(50));
    let snapshot = acks.snapshot(later);
    assert_eq!(snapshot["count"], 2);
    assert_eq!(snapshot["slow_count"], 0);
    assert_eq!(snapshot["worst_ms"], 50);
    assert_eq!(snapshot["worst_since_start_ms"], 9_000);
    assert_eq!(snapshot["slow_total"], 1);
    assert_eq!(snapshot["total"], 3);
    // The window forgot the 9 s ack; the since-start histogram did not.
    assert_eq!(snapshot["percentiles"]["p99_ms"], 50);
    assert_eq!(snapshot["percentiles_since_start"]["p50_ms"], 50);
    assert_eq!(snapshot["percentiles_since_start"]["p99_ms"], 10_000);
}

#[test]
fn bind_ack_percentiles_report_the_worst_for_the_overflow_bucket() {
    let mut acks = BindAckLatencies::default();
    let now = Instant::now();
    for _ in 0..98 {
        acks.record(now, Duration::from_millis(3));
    }
    acks.record(now, Duration::from_millis(700));
    acks.record(now, Duration::from_secs(90));
    let snapshot = acks.snapshot(now);
    assert_eq!(snapshot["percentiles"]["p50_ms"], 10);
    assert_eq!(snapshot["percentiles"]["p90_ms"], 10);
    assert_eq!(snapshot["percentiles"]["p99_ms"], 1_000);
    acks.record(now, Duration::from_secs(90));
    let snapshot = acks.snapshot(now);
    assert_eq!(snapshot["percentiles"]["p99_ms"], 90_000);
}

fn refresh_until_root_count(
    cache: &HealthRollupCache,
    executor: &Executor,
    app: &App,
    expected: u64,
) -> HealthReport {
    let metrics = DispatchPathMetrics::new();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        cache.refresh(executor, app);
        let report = build_health_report(cache, executor, &HashMap::new(), &metrics, app);
        // Both the rollup and the live probe can skip a contended scheduler.
        // Wait for the roots, not the diagnostic values being asserted, so
        // a missing diagnostic still fails after a completed refresh.
        let scheduler_busy = report
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains(EXECUTOR_SCHEDULER_CONTENTION_DETAIL));
        if report
            .metrics
            .as_ref()
            .and_then(|metrics| metrics["root_count"].as_u64())
            == Some(expected)
            && !scheduler_busy
        {
            return report;
        }
        assert!(
            Instant::now() < deadline,
            "health cache did not capture {expected} roots without contention: {report:?}"
        );
        std::thread::yield_now();
    }
}

#[test]
fn cold_build_holder_census_renders_one_row_per_root_with_sharers() {
    let limiter = crate::cold_build_limiter::isolated_limiter(2);
    let first = crate::cold_build_limiter::try_acquire_classified_with_limiter(
        &limiter,
        &crate::cold_build_limiter::ColdBuildAdmissionRequest::for_root(
            "/project/shared",
            "health-first",
            crate::cold_build_limiter::ColdBuildAdmissionClass::Maintenance,
        ),
    )
    .expect("first holder");
    let second = crate::cold_build_limiter::try_acquire_classified_with_limiter(
        &limiter,
        &crate::cold_build_limiter::ColdBuildAdmissionRequest::for_root(
            "/project/shared",
            "health-second",
            crate::cold_build_limiter::ColdBuildAdmissionClass::InspectTriggered,
        ),
    )
    .expect("shared holder");

    let rendered = render_cold_build_limiter_census(limiter.census());
    let holders = rendered["holders"].as_array().expect("holder rows");
    assert_eq!(holders.len(), 1);
    assert_eq!(holders[0]["root"], "/project/shared");
    assert_eq!(holders[0]["sharers"], 2);

    drop((first, second));
}

#[test]
fn health_retention_count_reuses_sql_for_30s_with_honest_age() {
    let storage = tempfile::tempdir().unwrap();
    let db = Arc::new(aft_engine::db::DbMutex::new(
        crate::db::open(&storage.path().join("aft.db")).unwrap(),
    ));
    db.lock().unwrap().execute_batch(
        "INSERT INTO bash_tasks
         (harness, session_id, task_id, project_key, command, cwd, status, started_at, completed_at, completion_delivered)
         VALUES ('opencode', 'session', 'old-task', 'project', 'true', '.', 'completed', 0, 1, 1);"
    ).unwrap();
    let app = crate::test_app();
    app.set_db(Arc::clone(&db));
    let cache = HealthRollupCache::new();
    cache.clock_ms.store(0, Ordering::Relaxed);
    let executor = Executor::new();
    cache.refresh_for_test(&executor, &app);
    let first = cache.snapshot().0.metrics["bash_task_retention"].clone();
    assert_eq!(first["eligible_but_unpruned_rows"], 1);
    assert_eq!(cache.retention_count_reads.load(Ordering::Relaxed), 1);

    db.lock()
        .unwrap()
        .execute("DELETE FROM bash_tasks", [])
        .unwrap();
    cache.clock_ms.store(29_999, Ordering::Relaxed);
    let report = build_health_report(
        &cache,
        &executor,
        &HashMap::new(),
        &DispatchPathMetrics::new(),
        &app,
    );
    assert_eq!(
        report.metrics.unwrap()["bash_task_retention"]
            ["eligible_but_unpruned_rows_measured_age_ms"],
        29_999
    );
    let reused = bash_task_retention_metrics(&cache, &app);
    assert_eq!(
        cache.retention_count_reads.load(Ordering::Relaxed),
        1,
        "unchanged health ticks must not recount retention rows"
    );
    assert_eq!(reused["eligible_but_unpruned_rows"], 1);
    assert_eq!(first["eligible_but_unpruned_rows_measured_age_ms"], 0);
    assert_eq!(reused["eligible_but_unpruned_rows_measured_age_ms"], 29_999);

    cache.clock_ms.store(30_000, Ordering::Relaxed);
    let refreshed = bash_task_retention_metrics(&cache, &app);
    assert_eq!(cache.retention_count_reads.load(Ordering::Relaxed), 2);
    assert_eq!(refreshed["eligible_but_unpruned_rows"], 0);
    assert_eq!(refreshed["eligible_but_unpruned_rows_measured_age_ms"], 0);
}

#[test]
fn health_retention_count_invalidates_on_database_change_and_retries_unknown() {
    let storage = tempfile::tempdir().unwrap();
    let db = Arc::new(aft_engine::db::DbMutex::new(
        crate::db::open(&storage.path().join("aft.db")).unwrap(),
    ));
    let cache = HealthRollupCache::new();
    cache.clock_ms.store(0, Ordering::Relaxed);
    assert_eq!(
        cache.retention_count(Some(&db), i64::MAX),
        (Some(0), Some(0))
    );
    let other = Arc::new(aft_engine::db::DbMutex::new(
        crate::db::open(&storage.path().join("other.db")).unwrap(),
    ));
    assert_eq!(
        cache.retention_count(Some(&other), i64::MAX),
        (Some(0), Some(0))
    );
    assert_eq!(cache.retention_count_reads.load(Ordering::Relaxed), 2);
    assert_eq!(cache.retention_count(None, i64::MAX), (None, None));
    assert_eq!(
        cache.retention_count(Some(&other), i64::MAX),
        (Some(0), Some(0))
    );
    assert_eq!(cache.retention_count_reads.load(Ordering::Relaxed), 3);

    cache.clock_ms.store(30_000, Ordering::Relaxed);
    let held = other.lock().unwrap();
    assert_eq!(cache.retention_count(Some(&other), i64::MAX), (None, None));
    drop(held);
    assert_eq!(
        cache.retention_count(Some(&other), i64::MAX),
        (Some(0), Some(0))
    );
    assert_eq!(cache.retention_count_reads.load(Ordering::Relaxed), 5);
    other
        .lock()
        .unwrap()
        .execute_batch("DROP TABLE bash_tasks")
        .unwrap();
    cache.clock_ms.store(60_000, Ordering::Relaxed);
    assert_eq!(cache.retention_count(Some(&other), i64::MAX), (None, None));
    assert_eq!(cache.retention_count(Some(&other), i64::MAX), (None, None));
    assert_eq!(cache.retention_count_reads.load(Ordering::Relaxed), 7);
}

#[test]
fn health_check_reports_eligible_but_unpruned_bash_task_rows() {
    let storage = tempfile::tempdir().expect("storage tempdir");
    let conn = crate::db::open(&storage.path().join("aft.db")).expect("open database");
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let old_completed_at = i64::try_from(now_ms)
        .unwrap_or(i64::MAX)
        .saturating_sub(crate::db::bash_tasks::TERMINAL_ROW_RETENTION_AGE_MS)
        .saturating_sub(1);
    for task_id in ["bash-0000000000000001", "bash-0000000000000002"] {
        conn.execute(
            "INSERT INTO bash_tasks (
                harness, session_id, task_id, project_key, command, cwd, status,
                started_at, completed_at, completion_delivered
             ) VALUES ('opencode', 'health-session', ?1, 'project', 'true', '.',
                       'completed', 1, ?2, 1)",
            rusqlite::params![task_id, old_completed_at],
        )
        .expect("insert eligible bash task");
    }
    let app = crate::test_app();
    app.set_db(Arc::new(aft_engine::db::DbMutex::new(conn)));

    let report = test_health_report(
        &Executor::new(),
        &HashMap::new(),
        &DispatchPathMetrics::new(),
        &app,
    );
    let retention = &report.metrics.expect("health metrics")["bash_task_retention"];

    assert_eq!(retention["eligible_but_unpruned_rows"].as_u64(), Some(2));
    assert!(retention["eligible_but_unpruned_rows_measured_age_ms"].is_u64());
    assert!(retention["last_sweep_skip_reason"].is_null());
    assert_eq!(
        retention["steady_state_ceiling"].as_u64(),
        Some(crate::db::compression_events::BASH_TASK_STEADY_STATE_ROWS as u64)
    );
    // Totals for the sweep over task folders, fixed in size however many
    // storage roots the process has swept.
    assert!(
        retention["disk_sweeps"]["roots_out_of_budget"].is_u64(),
        "{retention}"
    );
    assert!(retention["disk_sweeps"]["roots_failing"].is_u64());
}

#[test]
fn health_check_reports_retention_sweep_lock_budget_skip() {
    let storage = tempfile::tempdir().expect("storage tempdir");
    let conn = crate::db::open(&storage.path().join("aft.db")).expect("open database");
    let db = Arc::new(aft_engine::db::DbMutex::new(conn));
    let held = db.lock().expect("hold database mutex");
    let outcome = crate::bash_background::persistence::retention::prune_retention_sweep(
        &db,
        i64::MAX,
        Some(&[]),
    )
    .expect("retention sweep outcome");
    drop(held);
    let crate::db::compression_events::RetentionSweepOutcome::Skipped(skip) = outcome else {
        panic!("contention was not reported as a skipped sweep: {outcome:?}");
    };
    assert_eq!(
        skip.reason,
        crate::db::compression_events::RetentionSweepSkipReason::OpeningCountLockBudgetExhausted
    );

    let app = crate::test_app();
    app.set_db(db);
    let report = test_health_report(
        &Executor::new(),
        &HashMap::new(),
        &DispatchPathMetrics::new(),
        &app,
    );
    let retention = &report.metrics.expect("health metrics")["bash_task_retention"];

    assert_eq!(
        retention["last_sweep_skip_reason"].as_str(),
        Some("opening_count_lock_budget_exhausted")
    );
}

#[test]
fn health_reports_a_running_mutation_with_its_root_and_current_age() {
    let (_dir, root) = test_root("health-running-mutation");
    let executor = Executor::new();
    assert!(executor.register_actor(
        root.clone(),
        Arc::new(crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config::default(),
        )),
    ));
    let (started_tx, started_rx) = crossbeam_channel::bounded::<()>(1);
    let (release_tx, release_rx) = crossbeam_channel::bounded::<()>(1);
    let mutation = executor.submit_async(
        root.clone(),
        crate::executor::Lane::Mutating,
        "tool-delete-held".to_string(),
        Box::new(move |_| {
            started_tx.send(()).expect("signal start");
            let _ = release_rx.recv_timeout(Duration::from_secs(30));
            crate::protocol::Response::success("tool-delete-held", json!({}))
        }),
    );
    started_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("mutation starts");
    std::thread::sleep(Duration::from_millis(50));

    // A rollup cache that has not been refreshed since the mutation began:
    // what holds a root must not wait for the next background rollup.
    let cache = HealthRollupCache::new();
    let app = crate::test_app();
    let report = build_health_report(
        &cache,
        &executor,
        &HashMap::new(),
        &DispatchPathMetrics::new(),
        &app,
    );
    let _ = release_tx.send(());
    let _ = mutation.blocking_recv();

    let metrics = report.metrics.expect("health metrics");
    let lanes = metrics["dispatch_path"]["mutating_lanes"]
        .as_array()
        .unwrap_or_else(|| panic!("mutating lanes: {}", metrics["dispatch_path"]));
    let lane = lanes
        .iter()
        .find(|lane| lane["request_id"] == "tool-delete-held")
        .unwrap_or_else(|| panic!("running mutation missing: {lanes:?}"));
    assert_eq!(
        lane["root"].as_str(),
        Some(root.as_path().to_string_lossy().as_ref())
    );
    assert!(
        lane["started_age_ms"].as_u64().is_some_and(|age| age >= 50),
        "{lane}"
    );
}

#[test]
fn health_worker_publishes_a_fresh_snapshot_without_loop_refresh() {
    let cache = Arc::new(HealthRollupCache::new());
    let executor = Arc::new(Executor::new());
    let app = crate::test_app();
    let worker = HealthRollupWorker::start(Arc::clone(&cache), executor, Arc::clone(&app));
    // Generous under a loaded parallel suite: the property is "publishes
    // without the loop", not how fast a starved thread gets scheduled.
    let deadline = Instant::now() + Duration::from_secs(15);
    while cache.refreshes.load(Ordering::Acquire) == 0 {
        assert!(
            Instant::now() < deadline,
            "background health rollup did not publish"
        );
        std::thread::yield_now();
    }
    let report = build_health_report(
        &cache,
        &Executor::new(),
        &HashMap::new(),
        &DispatchPathMetrics::new(),
        &app,
    );
    let report_metrics = report.metrics.expect("health metrics");
    assert!(report_metrics["backup_skipped_too_large_total"].is_u64());
    assert!(report_metrics["backup_skipped_temp_path_total"].is_u64());
    assert!(
        report_metrics["snapshot_age_ms"]
            .as_u64()
            .is_some_and(|age| age < 1_000),
        "the background publication must reset snapshot age"
    );
    worker.shutdown();
}

#[test]
fn health_worker_refresh_requests_respect_minimum_interval() {
    let cache = HealthRollupCache::new();
    let completed = Instant::now();
    let clock = std::cell::Cell::new(completed);
    // Model a refresh wake interrupting each wait, including one handled
    // at the deadline. The worker must not need a receive timeout to tick.
    let mut wakes = [(100, 5), (95, 50), (50, 99), (1, 100)].into_iter();
    let refresh_due = wait_for_next_rollup(
        &cache,
        Duration::from_millis(100),
        || clock.get(),
        |remaining| {
            let (remaining_ms, wake_at_ms) = wakes
                .next()
                .expect("worker waited past the rollup deadline");
            assert_eq!(remaining, Duration::from_millis(remaining_ms));
            clock.set(completed + Duration::from_millis(wake_at_ms));
            Ok(RollupWake::Refresh)
        },
    );
    assert!(refresh_due, "requests must not prevent periodic refreshes");
    assert!(
        wakes.next().is_none(),
        "a request started a rollup before the quiet period ended"
    );
}
