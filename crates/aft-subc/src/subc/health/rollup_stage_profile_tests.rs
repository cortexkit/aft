//! Offline per-stage CPU profile of the real health rollup over many bound
//! roots, the shape of a long-running daemon. Prints thread CPU and heap
//! allocations per rollup stage, summed over a run of simulated 3 s ticks.

use super::*;
use crate::subc::test_support::{test_ctx, test_root};

#[test]
#[ignore = "manual health rollup profile with populated aft.db"]
fn profile_health_rollup_with_task_history() {
    use crate::test_allocations::profile::{cpu_ns, STEPS};

    for standing in [false, true] {
        for root_count in [100, 160, 200] {
            let (executor, app, _dirs) = task_history_fixture(root_count, standing);
            let cache = HealthRollupCache::new();
            cache.clock_ms.store(0, Ordering::Relaxed);
            cache.refresh_for_test(&executor, &app);

            for tick in 1..=5 {
                cache.clock_ms.store(tick * 30_000, Ordering::Relaxed);
                STEPS.with(|steps| *steps.borrow_mut() = Some(Default::default()));
                let wall = Instant::now();
                let cpu = cpu_ns();
                cache.refresh_for_test(&executor, &app);
                let total_cpu = (cpu_ns() - cpu) as f64 / 1e6;
                let total_wall = wall.elapsed().as_secs_f64() * 1e3;
                let steps = STEPS.with(|steps| steps.borrow_mut().take().unwrap());
                let snapshot = cache.published_snapshot();
                assert_eq!(snapshot.metrics["actor_count"], root_count);
                assert_eq!(snapshot.metrics["root_count"], root_count);
                assert_eq!(
                    snapshot.metrics["bash_task_retention"]["eligible_but_unpruned_rows"],
                    160_080
                );
                let wall_steps = &snapshot.memory_census["health_rollup_tick"]["steps"];
                eprintln!(
                    "rollup-sample|{root_count}|{standing}|{tick}|total|{total_wall:.3}|{total_cpu:.3}"
                );
                for (step, (cpu, _, _)) in steps {
                    // CPU-only nested probes overlap these top-level stages.
                    let Some(wall) = wall_steps[step]["elapsed_ms"].as_f64() else {
                        continue;
                    };
                    eprintln!(
                        "rollup-sample|{root_count}|{standing}|{tick}|{step}|{wall:.3}|{:.3}",
                        cpu as f64 / 1e6,
                    );
                }
            }
        }
    }
}

pub(super) fn task_history_fixture(
    root_count: usize,
    standing: bool,
) -> (Executor, Arc<App>, tempfile::TempDir) {
    let dirs = tempfile::tempdir().unwrap();
    let storage = dirs.path().join("storage");
    std::fs::create_dir(&storage).unwrap();
    let mut db = crate::db::open(&storage.join("aft.db")).unwrap();
    db.execute_batch(&format!(
        "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<160080)
         INSERT INTO bash_tasks
         (harness, session_id, task_id, project_key, command, cwd, status, started_at, completed_at, completion_delivered)
         SELECT 'opencode', printf('session-%d', i % 2000), printf('task-%d', i),
                printf('root-%03d', i % {root_count}), 'cargo check', '.', 'completed',
                i*1000, i*1000+100, 1 FROM n;"
    ))
    .unwrap();
    let mut roots = vec![];
    let mut index = crate::config::IndexConfig::default();
    for i in 0..root_count {
        let path = dirs.path().join(format!("root-{i:03}"));
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("lib.rs"), "pub fn health_fixture() {}\n").unwrap();
        let root = ProjectRootId::from_path(&path).unwrap();
        if standing {
            let path = root.as_path().to_str().unwrap().to_owned();
            let indexes = vec![crate::config::IndexKind::Search];
            crate::db::standing_roots::ensure_standing_root(
                &mut db,
                &crate::db::standing_roots::StandingRootRecord {
                    literal_path: path.clone(),
                    resolved_target: path.clone(),
                    resolved_git_toplevel: None,
                    scoped_relative_path: None,
                },
                &indexes,
            )
            .unwrap();
            index
                .roots
                .push(crate::config::IndexRootConfig { path, indexes });
        }
        roots.push(root);
    }

    let app = crate::test_app();
    app.set_db(Arc::new(crate::db::DbMutex::new(db)));
    let executor = Executor::new();
    for root in roots {
        let ctx = AppContext::from_app(
            Arc::clone(&app),
            crate::config::Config {
                project_root: Some(root.as_path().to_path_buf()),
                storage_dir: Some(storage.clone()),
                index: index.clone(),
                ..Default::default()
            },
        );
        assert!(executor.register_actor(root, Arc::new(ctx)));
    }
    (executor, app, dirs)
}

#[test]
#[ignore = "manual per-stage health rollup CPU profile over 100 roots"]
fn profile_rollup_stages_over_one_hundred_roots() {
    const ROOTS: usize = 100;
    const TICKS: u64 = 40;
    let executor = Executor::with_config(crate::executor::ExecutorConfig {
        pool_size: 1,
        read_cap: 1,
        actor_cap: 128,
        heavy_permits: 1,
        drr_quantum: 1,
    });
    let mut dirs = Vec::new();
    for index in 0..ROOTS {
        let (dir, root) = test_root(&format!("rollup-stages-{index:02}"));
        std::fs::write(dir.path().join("lib.rs"), "pub fn stage() {}\n").unwrap();
        dirs.push(dir);
        assert!(executor.register_actor(root, test_ctx()));
    }
    let app = crate::test_app();
    let cache = HealthRollupCache::new();
    // Warm once outside the measured window: first-touch work is not steady state.
    cache.clock_ms.store(0, Ordering::Relaxed);
    cache.refresh_for_test(&executor, &app);
    crate::test_allocations::profile::STEPS
        .with(|steps| *steps.borrow_mut() = Some(Default::default()));
    let mut total_cpu_ns = 0u64;
    let mut slowest_ns = 0u64;
    let walks_before = crate::memory::allocator_snapshot_calls_for_test();
    let wall = Instant::now();
    for tick in 1..=TICKS {
        cache.clock_ms.store(tick * 3_000, Ordering::Relaxed);
        let started = crate::test_allocations::profile::cpu_ns();
        cache.refresh_for_test(&executor, &app);
        let spent = crate::test_allocations::profile::cpu_ns() - started;
        total_cpu_ns += spent;
        slowest_ns = slowest_ns.max(spent);
    }
    let wall = wall.elapsed();
    let walks = crate::memory::allocator_snapshot_calls_for_test() - walks_before;
    let steps = crate::test_allocations::profile::STEPS
        .with(|steps| steps.borrow_mut().take())
        .unwrap();
    let marked_ns: u64 = steps.values().map(|(cpu, _, _)| cpu).sum();
    let mut rows: Vec<_> = steps.into_iter().collect();
    rows.sort_by(|a, b| b.1 .0.cmp(&a.1 .0));
    eprintln!(
        "rollup-stages roots={ROOTS} ticks={TICKS} census_builds={} allocator_walks={walks} wall_ms={} cpu_ms_total={:.1} cpu_ms_per_tick={:.2} slowest_tick_ms={:.2} unmarked_cpu_ms={:.1}",
        cache.census_builds_for_test(),
        wall.as_millis(),
        total_cpu_ns as f64 / 1e6,
        total_cpu_ns as f64 / 1e6 / TICKS as f64,
        slowest_ns as f64 / 1e6,
        total_cpu_ns.saturating_sub(marked_ns) as f64 / 1e6,
    );
    for (step, (cpu_ns, allocations, bytes)) in rows {
        eprintln!(
            "rollup-stage {step:<36} cpu_ms_total={:>8.1} share={:>5.1}% cpu_ms_per_tick={:>6.2} allocations_per_tick={:>8} bytes_per_tick={:>10}",
            cpu_ns as f64 / 1e6,
            cpu_ns as f64 * 100.0 / total_cpu_ns.max(1) as f64,
            cpu_ns as f64 / 1e6 / TICKS as f64,
            allocations as u64 / TICKS,
            bytes as u64 / TICKS,
        );
    }
    std::hint::black_box(dirs);
}
