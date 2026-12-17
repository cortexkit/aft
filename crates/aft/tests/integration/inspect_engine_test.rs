use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use aft::cache_freshness;
use aft::config::Config;
use aft::inspect::{
    contribution_is_fresh, inspect_pool_size_for_test, inspect_pool_thread_count_for_test,
    verify_contribution_file, ContributionFreshness, FileContribution, InspectCache,
    InspectCategory, InspectManager, InspectResult, InspectScanSuccess, InspectSnapshot,
    InspectWorker, JobKey, JobOutcome, JobScope,
};
use aft::parser::SymbolCache;
use serde_json::json;

use super::helpers::{user_config, AftProcess};

fn fixture_project() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let root = temp_dir.path().join("project");
    let src = root.join("src");
    fs::create_dir_all(&src).expect("create src");
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"inspect-fixture\"\nversion = \"0.1.0\"\n",
    )
    .expect("write manifest");
    let file = src.join("lib.rs");
    fs::write(&file, "pub fn alive() {}\n").expect("write source");
    (temp_dir, root, file)
}

fn snapshot(project_root: &Path, inspect_dir: &Path) -> InspectSnapshot {
    let config = Config {
        project_root: Some(project_root.to_path_buf()),
        ..Config::default()
    };
    InspectSnapshot::new(
        project_root.to_path_buf(),
        inspect_dir.to_path_buf(),
        Arc::new(config),
        Arc::new(RwLock::new(SymbolCache::new())),
    )
}

fn test_worker(worker_count: Arc<AtomicUsize>, sleep_for: Duration, count: u64) -> InspectWorker {
    Arc::new(move |job| {
        let started = Instant::now();
        worker_count.fetch_add(1, Ordering::SeqCst);
        thread::sleep(sleep_for);
        let aggregate = json!({
            "count": count,
            "items": [{"file": "src/lib.rs", "line": 1}],
        });
        InspectResult::success(
            &job,
            InspectScanSuccess {
                scanned_files: job.scope_files.clone(),
                contributions: Vec::new(),
                aggregate,
            },
            started.elapsed(),
        )
    })
}

fn gated_worker(
    worker_count: Arc<AtomicUsize>,
    count: u64,
) -> (
    InspectWorker,
    crossbeam_channel::Receiver<()>,
    crossbeam_channel::Sender<()>,
) {
    let (entered_tx, entered_rx) = crossbeam_channel::unbounded();
    let (release_tx, release_rx) = crossbeam_channel::unbounded();
    let worker = test_worker(worker_count, Duration::ZERO, count);
    let gated: InspectWorker = Arc::new(move |job| {
        entered_tx.send(()).unwrap();
        // Dropping the release sender also unblocks the worker on test failure.
        let _ = release_rx.recv();
        worker(job)
    });
    (gated, entered_rx, release_tx)
}

/// Liveness ceiling for "the pool started my worker". Nothing in these tests
/// asserts speed; the bound exists only so a wedged pool fails instead of
/// hanging, and it must survive a contended CI runner starting the pool cold
/// (Windows shard 3 missed a 2 s bound once with the worker still pending).
const WORKER_START_LIVENESS: Duration = Duration::from_secs(30);

fn wait_for_worker_count(worker_count: &AtomicUsize, expected: usize, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        if worker_count.load(Ordering::SeqCst) >= expected {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "worker_count did not reach {expected} before timeout; current={}",
            worker_count.load(Ordering::SeqCst)
        );
        thread::sleep(Duration::from_millis(5));
    }
}

fn wait_for_flag(flag: &AtomicBool, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while !flag.load(Ordering::SeqCst) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    flag.load(Ordering::SeqCst)
}

/// Longest time the large interleaving scan holds its pool worker waiting for
/// the small scan to start. Both callers wait up to `WORKER_START_LIVENESS`,
/// which must stay well above this: when the callers used the manager's 10 s
/// soft deadline, a hold that ran to its 10 s ceiling (a one-thread pool, or a
/// small scan delayed on a loaded runner) returned the large scan as Pending
/// instead of Fresh because the caller stopped waiting first.
const LARGE_SCAN_HOLD_CEILING: Duration = Duration::from_secs(10);

fn interleaving_worker(
    large_root: PathBuf,
    large_started: Arc<AtomicBool>,
    large_finished: Arc<AtomicBool>,
    small_finished: Arc<AtomicBool>,
    small_interleaved: Arc<AtomicBool>,
) -> InspectWorker {
    let small_started = Arc::new(AtomicBool::new(false));
    Arc::new(move |job| {
        let started = Instant::now();
        let is_large = job.project_root == large_root;
        if is_large {
            large_started.store(true, Ordering::SeqCst);
            // Hold the worker until the small job has started (or a liveness
            // ceiling passes). A fixed sleep here made the interleaving
            // observation a race against submission latency on loaded runners;
            // a serialized pool still reds because the small job cannot start
            // while this one holds the only worker, so the wait runs to the
            // ceiling and the small job observes the large one finished.
            wait_for_flag(small_started.as_ref(), LARGE_SCAN_HOLD_CEILING);
            large_finished.store(true, Ordering::SeqCst);
        } else {
            small_interleaved.store(!large_finished.load(Ordering::SeqCst), Ordering::SeqCst);
            small_started.store(true, Ordering::SeqCst);
            thread::sleep(Duration::from_millis(25));
            small_finished.store(true, Ordering::SeqCst);
        }
        InspectResult::success(
            &job,
            InspectScanSuccess {
                scanned_files: job.scope_files.clone(),
                contributions: Vec::new(),
                aggregate: json!({"count": job.scope_files.len()}),
            },
            started.elapsed(),
        )
    })
}

#[test]
fn inspect_engine_active_categories_include_diagnostics() {
    assert!(InspectCategory::active().contains(&InspectCategory::Diagnostics));
    assert!(InspectCategory::Diagnostics.is_active());
}

#[test]
fn inspect_engine_cache_persists_tier2_contributions_and_aggregate() {
    let (_temp_dir, root, file) = fixture_project();
    let inspect_dir = root.join(".aft-cache").join("inspect");
    let cache = InspectCache::open(inspect_dir.clone(), root.clone()).expect("open cache");
    let freshness = cache_freshness::collect(&file).expect("collect freshness");
    let key = JobKey::for_project_category(InspectCategory::DeadCode);
    let contribution = FileContribution::new(
        InspectCategory::DeadCode,
        file.clone(),
        freshness,
        json!({"file": "src/lib.rs", "exported_symbols": [], "outbound_calls": []}),
    );

    cache
        .store_tier2_result(
            key.clone(),
            std::slice::from_ref(&file),
            &[contribution],
            json!({"count": 1, "items": [{"file": "src/lib.rs", "symbol": "alive"}]}),
        )
        .expect("store result");

    assert!(cache.sqlite_path().starts_with(&inspect_dir));
    assert!(
        cache
            .contribution_set_hash(InspectCategory::DeadCode)
            .unwrap()
            .len()
            >= 32
    );

    let reopened = InspectCache::open(inspect_dir, root).expect("reopen cache");
    let aggregate = reopened
        .get_aggregated(&key)
        .expect("read aggregate")
        .expect("aggregate present");
    assert_eq!(aggregate["count"], 1);

    let contributions = reopened
        .load_tier2_contributions(InspectCategory::DeadCode)
        .expect("load contributions");
    assert_eq!(contributions.len(), 1);
    assert_eq!(contributions[0].file_path, PathBuf::from("src/lib.rs"));
    assert_eq!(contributions[0].contribution["file"], "src/lib.rs");
}

#[test]
fn inspect_engine_freshness_treats_hot_and_content_fresh_as_fresh() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let file = temp_dir.path().join("a.rs");
    fs::write(&file, "alpha").expect("write file");
    let freshness = cache_freshness::collect(&file).expect("collect freshness");

    assert!(contribution_is_fresh(&file, &freshness));

    filetime::set_file_mtime(&file, filetime::FileTime::from_unix_time(1, 0)).expect("touch mtime");
    match verify_contribution_file(&file, &freshness) {
        ContributionFreshness::Fresh {
            metadata_changed, ..
        } => assert!(metadata_changed),
        other => panic!("expected content-fresh contribution, got {other:?}"),
    }

    // Same-size content change. The non-strict fast path returns HotFresh
    // WITHOUT hashing when (mtime, size) both match the cached snapshot — so to
    // exercise the content-hash path that detects this change we must ensure the
    // mtime differs from the cached snapshot. Set it explicitly to a fixed value
    // distinct from the original collect time; otherwise on coarse-granularity
    // filesystems (e.g. Docker overlayfs, 1s mtime resolution) the write can land
    // in the same mtime bucket as the original collect and the fast path would
    // report HotFresh, masking the content change. A fixed mtime makes the
    // content-hash comparison deterministic on every filesystem.
    fs::write(&file, "bravo").expect("write changed same-size file");
    filetime::set_file_mtime(&file, filetime::FileTime::from_unix_time(2, 0))
        .expect("set distinct mtime after same-size edit");
    assert_eq!(
        verify_contribution_file(&file, &freshness),
        ContributionFreshness::Stale
    );

    fs::remove_file(&file).expect("delete file");
    assert_eq!(
        verify_contribution_file(&file, &freshness),
        ContributionFreshness::Deleted
    );
}

#[test]
fn inspect_engine_deduplicates_in_flight_waiters() {
    let (_temp_dir, root, _file) = fixture_project();
    let inspect_dir = root.join(".aft-cache").join("inspect");
    let worker_count = Arc::new(AtomicUsize::new(0));
    // The soft deadline only bounds how long a waiter blocks before it gets a
    // pending answer. This test is about sharing one job, so the deadline is
    // generous: a loaded Windows runner took over 2 s for the 150 ms job.
    let manager = Arc::new(InspectManager::with_worker(
        test_worker(Arc::clone(&worker_count), Duration::from_millis(150), 7),
        Duration::from_secs(30),
    ));
    let snapshot = snapshot(&root, &inspect_dir);
    let scope = JobScope::for_project(root.clone());

    // Sharing one in-flight job does not depend on the category. Duplicates
    // is used because dead code answers nothing until a call graph is
    // published, and this stub manager has no call graph.
    let first_manager = Arc::clone(&manager);
    let first_snapshot = snapshot.clone();
    let first_scope = scope.clone();
    let first = thread::spawn(move || {
        first_manager.submit_category(first_snapshot, InspectCategory::Duplicates, first_scope)
    });

    wait_for_worker_count(worker_count.as_ref(), 1, WORKER_START_LIVENESS);

    let second_manager = Arc::clone(&manager);
    let second = thread::spawn(move || {
        second_manager.submit_category(snapshot, InspectCategory::Duplicates, scope)
    });

    let first = first.join().expect("first waiter");
    let second = second.join().expect("second waiter");

    assert_eq!(
        worker_count.load(Ordering::SeqCst),
        1,
        "one worker job should serve both waiters"
    );
    assert!(
        matches!(first, JobOutcome::Fresh { .. }),
        "first waiter: {first:?}"
    );
    assert!(
        matches!(second, JobOutcome::Fresh { .. }),
        "second waiter: {second:?}"
    );
    assert_eq!(first.payload().unwrap()["count"], 7);
    assert_eq!(second.payload().unwrap()["count"], 7);
}

#[test]
fn inspect_engine_blocking_deadline_outlives_soft_deadline_for_cold_scan() {
    let (_temp_dir, root, _file) = fixture_project();
    let inspect_dir = root.join(".aft-cache").join("inspect");
    let worker_count = Arc::new(AtomicUsize::new(0));
    let (worker, entered, release) = gated_worker(Arc::clone(&worker_count), 11);
    let manager = InspectManager::with_worker(worker, Duration::from_millis(1));
    let snapshot = snapshot(&root, &inspect_dir);
    let scope = JobScope::for_project(root.clone());

    let soft_outcome =
        manager.submit_category(snapshot.clone(), InspectCategory::Metrics, scope.clone());
    assert!(matches!(
        soft_outcome,
        JobOutcome::Pending {
            in_flight: true,
            ..
        }
    ));

    entered
        .recv_timeout(WORKER_START_LIVENESS)
        .expect("cold scan entered");
    drop(release);

    let blocking_outcome = manager.submit_category_until(
        snapshot,
        InspectCategory::Metrics,
        scope,
        Instant::now() + Duration::from_secs(10),
    );

    assert!(matches!(blocking_outcome, JobOutcome::Fresh { .. }));
    assert_eq!(blocking_outcome.payload().unwrap()["count"], 11);
    assert_eq!(
        worker_count.load(Ordering::SeqCst),
        1,
        "the blocking waiter must attach to the cold scan that exceeded the soft deadline"
    );
}

#[test]
fn inspect_engine_roots_share_bounded_named_thread_pool() {
    let (_first_temp, first_root, _first_file) = fixture_project();
    let (_second_temp, second_root, _second_file) = fixture_project();
    let worker_count = Arc::new(AtomicUsize::new(0));
    let (release_tx, release_rx) = crossbeam_channel::unbounded();
    let controlled_worker = |count| -> InspectWorker {
        let worker = test_worker(Arc::clone(&worker_count), Duration::ZERO, count);
        let release_rx = release_rx.clone();
        Arc::new(move |job| {
            let result = worker(job);
            release_rx
                .recv_timeout(WORKER_START_LIVENESS)
                .expect("release shared-pool worker");
            result
        })
    };
    let first_manager = Arc::new(InspectManager::with_worker(
        controlled_worker(1),
        Duration::ZERO,
    ));
    let second_manager = Arc::new(InspectManager::with_worker(
        controlled_worker(2),
        Duration::ZERO,
    ));

    let first_pool = first_manager.inspect_pool_for_test();
    let second_pool = second_manager.inspect_pool_for_test();
    assert!(
        Arc::ptr_eq(&first_pool, &second_pool),
        "inspect roots must submit to one process-wide rayon pool"
    );
    let pool_size = inspect_pool_size_for_test();

    let first_snapshot = snapshot(&first_root, &first_root.join(".aft-cache/inspect"));
    let second_snapshot = snapshot(&second_root, &second_root.join(".aft-cache/inspect"));
    let first_scope = JobScope::for_project(first_root.clone());
    let second_scope = JobScope::for_project(second_root.clone());
    // The test releases workers after observing the shared pool. Caller-
    // owned liveness deadlines prevent a wedged test, not normal scan latency.
    let first_manager_for_thread = Arc::clone(&first_manager);
    let first = thread::spawn(move || {
        first_manager_for_thread.submit_category_until(
            first_snapshot,
            InspectCategory::DeadCode,
            first_scope,
            Instant::now() + WORKER_START_LIVENESS,
        )
    });
    let second_manager_for_thread = Arc::clone(&second_manager);
    let second = thread::spawn(move || {
        second_manager_for_thread.submit_category_until(
            second_snapshot,
            InspectCategory::DeadCode,
            second_scope,
            Instant::now() + WORKER_START_LIVENESS,
        )
    });

    wait_for_worker_count(
        worker_count.as_ref(),
        pool_size.min(2),
        WORKER_START_LIVENESS,
    );
    let named_threads = inspect_pool_thread_count_for_test();
    assert!(
        named_threads > 0,
        "running scans must start named inspect workers"
    );
    assert!(
        named_threads <= pool_size,
        "named inspect workers ({named_threads}) must stay within the shared pool size ({pool_size})"
    );
    release_tx.send(()).expect("release first worker");
    if pool_size == 1 {
        // A single-thread pool must finish one root before it can run the other.
        wait_for_worker_count(worker_count.as_ref(), 2, WORKER_START_LIVENESS);
    }
    release_tx.send(()).expect("release second worker");
    let first_outcome = first.join().expect("first scan");
    assert!(
        matches!(first_outcome, JobOutcome::Fresh { .. }),
        "first scan outcome: {first_outcome:?}"
    );
    let second_outcome = second.join().expect("second scan");
    assert!(
        matches!(second_outcome, JobOutcome::Fresh { .. }),
        "second scan outcome: {second_outcome:?}"
    );
}

#[test]
fn inspect_engine_small_root_interleaves_with_large_scan() {
    let (_large_temp, large_root, _large_file) = fixture_project();
    let (_small_temp, small_root, _small_file) = fixture_project();
    let pool_size = inspect_pool_size_for_test();
    let large_started = Arc::new(AtomicBool::new(false));
    let large_finished = Arc::new(AtomicBool::new(false));
    let small_finished = Arc::new(AtomicBool::new(false));
    let small_interleaved = Arc::new(AtomicBool::new(false));
    let worker = interleaving_worker(
        large_root.clone(),
        Arc::clone(&large_started),
        Arc::clone(&large_finished),
        Arc::clone(&small_finished),
        Arc::clone(&small_interleaved),
    );
    let large_manager = Arc::new(InspectManager::with_worker(
        Arc::clone(&worker),
        Duration::from_secs(10),
    ));
    let small_manager = Arc::new(InspectManager::with_worker(worker, Duration::from_secs(10)));

    let large_snapshot = snapshot(&large_root, &large_root.join(".aft-cache/inspect"));
    let large_scope = JobScope::for_project(large_root.clone());
    let large_manager_for_thread = Arc::clone(&large_manager);
    let large = thread::spawn(move || {
        large_manager_for_thread.submit_category_until(
            large_snapshot,
            InspectCategory::Todos,
            large_scope,
            Instant::now() + WORKER_START_LIVENESS,
        )
    });
    assert!(
        wait_for_flag(large_started.as_ref(), WORKER_START_LIVENESS),
        "large scan did not start"
    );

    let small_snapshot = snapshot(&small_root, &small_root.join(".aft-cache/inspect"));
    let small_scope = JobScope::for_project(small_root.clone());
    // Submit the small scan from this test thread. Spawning another OS thread
    // here lets a heavily loaded runner delay submission until after the fixed
    // large-scan sleep, producing a false serialization failure.
    let small_result = small_manager.submit_category_until(
        small_snapshot,
        InspectCategory::Todos,
        small_scope,
        Instant::now() + WORKER_START_LIVENESS,
    );
    // Longer than the large job's hold ceiling so a serialized pool fails on
    // the interleaving assertion below rather than on this completion wait.
    let small_completed_before_timeout =
        wait_for_flag(small_finished.as_ref(), Duration::from_secs(15));
    let large_result = large.join().expect("large scan");

    assert!(
        small_completed_before_timeout,
        "small root did not complete within the interleaving budget"
    );
    if pool_size > 1 {
        assert!(
            small_interleaved.load(Ordering::SeqCst),
            "small root did not start while the large scan was running (pool_size={pool_size})"
        );
    }
    assert!(
        matches!(large_result, JobOutcome::Fresh { .. }),
        "large scan outcome: {large_result:?}"
    );
    assert!(
        matches!(small_result, JobOutcome::Fresh { .. }),
        "small scan outcome: {small_result:?}"
    );
}

#[test]
fn inspect_engine_drain_routes_idle_scan_to_cache() {
    let (_temp_dir, root, _file) = fixture_project();
    let inspect_dir = root.join(".aft-cache").join("inspect");
    let worker_count = Arc::new(AtomicUsize::new(0));
    let (worker, entered, release) = gated_worker(Arc::clone(&worker_count), 3);
    let manager = InspectManager::with_worker(worker, Duration::from_secs(1));
    let snapshot = snapshot(&root, &inspect_dir);
    let scope = JobScope::for_project(root.clone());
    let key = manager
        .submit_background(snapshot.clone(), InspectCategory::Duplicates, scope)
        .expect("queue background scan");

    entered
        .recv_timeout(WORKER_START_LIVENESS)
        .expect("background scan entered");
    assert_eq!(manager.drain_completions(), 0, "held scan is not complete");
    drop(release);
    let deadline = Instant::now() + WORKER_START_LIVENESS;
    while !manager.has_pending_completions() {
        assert!(
            Instant::now() < deadline,
            "background result was not queued"
        );
        thread::sleep(Duration::from_millis(5));
    }
    let drained = manager.drain_completions();

    assert_eq!(worker_count.load(Ordering::SeqCst), 1);
    assert_eq!(
        drained, 1,
        "background completion should drain exactly once"
    );
    let cache = manager.cache_for_snapshot(&snapshot).expect("cache");
    let aggregate = cache
        .get_aggregated(&key)
        .expect("aggregate read")
        .expect("aggregate present");
    assert_eq!(aggregate["count"], 3);
}

#[test]
fn inspect_engine_command_returns_lane_a_shape() {
    let (_temp_dir, root, file) = fixture_project();
    let mut aft = AftProcess::spawn();
    let configure = aft.send(
        &json!({
            "id": "cfg",
            "command": "configure",
            "harness": "opencode",
            "project_root": root,
            "config": user_config(json!({
                "lsp": { "disabled": ["rust"] }
            })),
        })
        .to_string(),
    );
    assert_eq!(
        configure["success"], true,
        "configure should succeed: {configure:?}"
    );
    // Dead code answers only once the root's call graph is published; until
    // then the inspect reply is partial, not fresh.
    super::helpers::wait_for_published_call_graph(&mut aft, &file, "alive");

    let response = aft.send(
        &json!({
            "id": "inspect-engine",
            "command": "inspect",
            "sections": "all",
            "topK": 5,
        })
        .to_string(),
    );

    assert_eq!(
        response["success"], true,
        "inspect should succeed: {response:?}"
    );
    assert_eq!(
        response["inspect_terminal"], "fresh",
        "successful lane-A inspect must reach the fresh terminal: {response:?}"
    );
    let diagnostics = response["summary"]["diagnostics"]
        .as_object()
        .expect("diagnostics summary");
    assert_eq!(
        diagnostics.get("errors").and_then(|value| value.as_u64()),
        Some(0),
        "disabled diagnostics producers should yield verified zero errors: {response:?}"
    );
    assert!(response["details"]["diagnostics"].is_array());
    assert!(response["summary"]["metrics"].is_object());
    assert!(response["summary"]["todos"].is_object());
    assert!(response["details"]["dead_code"].is_array());
    assert!(response["scanner_state"]["disabled_categories"]
        .as_array()
        .expect("disabled categories")
        .iter()
        .any(|category| category == "vulnerabilities"));

    assert!(aft.shutdown().success());
}
