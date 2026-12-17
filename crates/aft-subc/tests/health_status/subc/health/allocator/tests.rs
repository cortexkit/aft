use super::super::*;

#[test]
fn rollup_timer_never_walks_allocator_even_after_expiry() {
    let cache = HealthRollupCache::new();
    let before = crate::memory::allocator_snapshot_calls_for_test();
    for now in [0, 3_000, 30_000, 300_001, 3_600_000] {
        cache.clock_ms.store(now, Ordering::Relaxed);
        cache.refresh_for_test(&Executor::new(), &crate::test_app());
    }
    assert_eq!(crate::memory::allocator_snapshot_calls_for_test(), before);
}

#[test]
fn rollup_explicit_breakdown_is_reused_on_timer_with_its_age() {
    let cache = HealthRollupCache::new();
    cache.clock_ms.store(0, Ordering::Relaxed);
    cache.request_census();
    let first = cache.allocator_observation();
    let before = crate::memory::allocator_snapshot_calls_for_test();
    cache.clock_ms.store(600_000, Ordering::Relaxed);
    let old = cache.allocator_observation();
    assert_eq!(crate::memory::allocator_snapshot_calls_for_test(), before);
    assert_eq!(old.snapshot, first.snapshot);
    assert_eq!(old.age_ms, first.age_ms.map(|age| age + 600_000));
    cache.request_census();
    cache.allocator_observation();
    assert_eq!(
        crate::memory::allocator_snapshot_calls_for_test(),
        before + 1
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn rollup_explicit_census_read_gets_allocator_breakdown_from_worker() {
    let cache = Arc::new(HealthRollupCache::new());
    let worker = HealthRollupWorker::start(
        Arc::clone(&cache),
        Arc::new(Executor::new()),
        crate::test_app(),
    );
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let census = runtime.block_on(fresh_memory_census(
        &cache,
        Instant::now() + Duration::from_secs(5),
    ));
    worker.shutdown();
    assert_eq!(
        census["process"]["allocator_slack_measured"], true,
        "{census}"
    );
    assert!(census["process"]["allocator_observation_age_ms"].is_number());
    assert!(cache.allocator.lock().unwrap().is_some());
}
