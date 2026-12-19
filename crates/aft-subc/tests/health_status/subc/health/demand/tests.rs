use super::super::*;

#[test]
fn health_rollup_retries_contention_briefly_then_resumes_idle_interval() {
    let delay = |published, retries: &mut u8| {
        next_background_delay(BACKGROUND_INTERVAL, published, retries)
    };
    let retry_delay = Duration::from_secs(1);
    let mut retries = 0;
    assert_eq!(delay(true, &mut retries), BACKGROUND_INTERVAL);
    assert_eq!(delay(false, &mut retries), retry_delay);
    assert_eq!(delay(true, &mut retries), BACKGROUND_INTERVAL);

    let mut elapsed = BACKGROUND_INTERVAL;
    for _ in 0..3 {
        let wait = delay(false, &mut retries);
        assert_eq!(wait, retry_delay);
        elapsed += wait;
    }
    assert!((elapsed.as_millis() as u64) < FINDINGS_SNAPSHOT_MAX_AGE_MS);
    assert_eq!(delay(false, &mut retries), BACKGROUND_INTERVAL);
}

fn wait_for_refresh(cache: &HealthRollupCache, count: u64) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while cache.refresh_count_for_test() < count {
        assert!(Instant::now() < deadline, "rollup did not publish");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn rollup_idle_worker_does_not_recompute_at_read_ttl_but_health_read_wakes_it() {
    let cache = Arc::new(HealthRollupCache::new());
    let worker = HealthRollupWorker::start(
        Arc::clone(&cache),
        Arc::new(Executor::new()),
        crate::test_app(),
    );
    wait_for_refresh(&cache, 1);
    std::thread::sleep(HEALTH_ROLLUP_TTL + Duration::from_millis(100));
    let idle_refreshes = cache.refresh_count_for_test();
    cache.request_health_refresh(cache.snapshot().1);
    wait_for_refresh(&cache, 2);
    worker.shutdown();
    assert_eq!(
        idle_refreshes, 1,
        "an idle worker recomputed at the read TTL"
    );
    assert!(
        cache.allocator.lock().unwrap().is_none(),
        "a health liveness read walked the allocator"
    );
}

#[test]
fn rollup_health_read_requests_refresh_only_after_ttl_without_allocator_work() {
    let cache = HealthRollupCache::new();
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    *cache.census_wake.lock().unwrap() = Some(tx);
    let before = crate::memory::allocator_snapshot_calls_for_test();
    cache.request_health_refresh(Some(2_999));
    assert!(rx.try_recv().is_err());
    cache.request_health_refresh(Some(3_000));
    assert_eq!(rx.try_recv().unwrap(), RollupWake::Health);
    assert!(cache.health_requested.load(Ordering::Acquire));
    assert!(!cache.allocator_requested.load(Ordering::Acquire));
    assert_eq!(crate::memory::allocator_snapshot_calls_for_test(), before);
}

#[test]
fn rollup_cached_health_read_advances_allocator_and_engine_ages() {
    let mut metrics = json!({"memory": {
        "allocator_observation_age_ms": 300_000,
        "roots": {"root": {"memory_measured_age_ms": 29_000}, "unknown": {}}
    }})
    .as_object()
    .unwrap()
    .clone();
    advance_memory_ages(&mut metrics, 15_000);
    assert_eq!(metrics["memory"]["allocator_observation_age_ms"], 315_000);
    assert_eq!(
        metrics["memory"]["roots"]["root"]["memory_measured_age_ms"],
        44_000
    );
    assert!(metrics["memory"]["roots"]["unknown"]
        .get("memory_measured_age_ms")
        .is_none());
}
