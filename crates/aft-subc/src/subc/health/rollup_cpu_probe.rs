use super::super::test_support::{test_ctx, test_root};
use super::*;

#[test]
#[ignore = "60-second offline rollup thread CPU measurement with 50 actor roots"]
fn bench_health_rollup_cpu_per_minute() {
    use std::os::unix::thread::JoinHandleExt;
    let executor = Arc::new(Executor::with_config(crate::executor::ExecutorConfig {
        pool_size: 1,
        read_cap: 1,
        actor_cap: 64,
        heavy_permits: 1,
        drr_quantum: 1,
    }));
    let mut dirs = Vec::new();
    for i in 0..50 {
        let (dir, root) = test_root(&format!("rollup-cpu-{i}"));
        assert!(executor.register_actor(root, test_ctx()));
        dirs.push(dir);
    }
    let cache = Arc::new(HealthRollupCache::new());
    let worker = HealthRollupWorker::start(Arc::clone(&cache), executor, crate::test_app());
    let mut clock = 0;
    assert_eq!(
        unsafe {
            libc::pthread_getcpuclockid(worker.join.as_ref().unwrap().as_pthread_t(), &mut clock)
        },
        0
    );
    let cpu_ns = || {
        let mut time = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        assert_eq!(unsafe { libc::clock_gettime(clock, &mut time) }, 0);
        time.tv_sec as u64 * 1_000_000_000 + time.tv_nsec as u64
    };
    let before = cpu_ns();
    let started = Instant::now();
    // Model route-bind completions; sleeping generates no synthetic CPU load.
    while started.elapsed() < Duration::from_secs(60) {
        worker.request_refresh();
        std::thread::sleep(Duration::from_millis(20));
    }
    let cpu = cpu_ns() - before;
    println!(
        "roots=50 wall_ms={} rollup_cpu_ms_per_minute={} refreshes={}",
        started.elapsed().as_millis(),
        cpu / 1_000_000,
        cache.refreshes.load(Ordering::Acquire)
    );
    worker.shutdown();
}
