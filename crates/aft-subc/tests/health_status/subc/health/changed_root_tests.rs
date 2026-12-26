//! A rollup reuses what it measured for folders that did not change. A change
//! in one folder must still show in the very next report.

use super::*;
use crate::subc::test_support::test_root;
use aft_engine::test_bridge::{
    display_data::memory_profile::with_memory_walk_clock_for_test,
    search_misc::watcher_backend::counters::WatcherOverflowPrefix,
};

fn context(root: &ProjectRootId, storage: &Path) -> Arc<AppContext> {
    let mut config = crate::config::Config {
        project_root: Some(root.as_path().to_path_buf()),
        storage_dir: Some(storage.to_path_buf()),
        ..Default::default()
    };
    config.indexes.semantic = false;
    let ctx = Arc::new(crate::test_context(
        Box::new(crate::parser::TreeSitterProvider::new()),
        config,
    ));
    ctx.set_canonical_cache_root(root.as_path().to_path_buf());
    ctx
}

#[test]
fn a_change_in_one_folder_shows_in_the_next_report_while_the_others_are_reused() {
    let storage = tempfile::tempdir().unwrap();
    let executor = Executor::new();
    let app = crate::test_app();
    let cache = HealthRollupCache::new();
    let mut folders = Vec::new();
    for name in ["index", "memory", "overflow", "unchanged"] {
        let (dir, root) = test_root(&format!("health-changed-{name}"));
        std::fs::write(root.as_path().join("lib.rs"), "pub fn changed() {}\n").unwrap();
        let ctx = context(&root, storage.path());
        assert!(executor.register_actor(root.clone(), Arc::clone(&ctx)));
        folders.push((dir, root.as_path().display().to_string(), ctx));
    }
    let [index, memory, overflow, unchanged] = &folders[..] else {
        unreachable!()
    };

    let epoch = Instant::now();
    let report_at = |now_ms: u64| {
        cache.clock_ms.store(now_ms, Ordering::Relaxed);
        with_memory_walk_clock_for_test(epoch + Duration::from_millis(now_ms), || {
            cache.refresh_for_test(&executor, &app);
        });
        cache.published_snapshot().metrics.clone()
    };
    let row = |report: &Value, label: &str| {
        report["roots"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["project_root"] == label)
            .cloned()
            .unwrap_or_else(|| panic!("{label} is missing: {report}"))
    };
    let bytes = |report: &Value, label: &str| {
        report["memory"]["roots"][label]["attributed_bytes"]
            .as_u64()
            .unwrap_or_else(|| panic!("{label} has no memory: {report}"))
    };
    let age = |report: &Value, label: &str| {
        report["memory"]["roots"][label]["memory_measured_age_ms"]
            .as_u64()
            .unwrap()
    };

    let before = report_at(0);
    assert_eq!(row(&before, &index.1)["search_index"]["status"], "off");
    assert_eq!(row(&before, &overflow.1)["watcher"]["overflows_total"], 0);

    let checkout = index.2.data_checkout().unwrap();
    assert!(matches!(
        checkout.fresh_view(Duration::from_secs(60)),
        aft_engine::data_layer::runtime::Fresh::Ready(_)
    ));
    memory.2.symbol_cache().write().unwrap().insert(
        std::path::PathBuf::from("/health-changed/new.rs"),
        SystemTime::UNIX_EPOCH,
        12,
        blake3::hash(b"new"),
        Vec::new(),
    );
    overflow.2.watcher_counters().note_overflow(
        crate::watcher_filter::RescanReason::KernelDropped,
        vec![WatcherOverflowPrefix::new("src".to_string(), 1)],
    );

    let after = report_at(3_000);
    // A report leaves an index out while another thread holds its state, which
    // the end of the first build can still do on a busy computer. What it must
    // never do is repeat the old "off".
    let mut status = row(&after, &index.1)["search_index"]["status"].clone();
    for now_ms in 3_001..3_500 {
        if !status.is_null() {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
        status = row(&report_at(now_ms), &index.1)["search_index"]["status"].clone();
    }
    assert_eq!(status, "ready");
    assert!(bytes(&after, &memory.1) > bytes(&before, &memory.1));
    // The index build of the first folder can measure all of them once more
    // between the change and this report.
    assert!(
        age(&after, &memory.1) < 3_000,
        "the changed cache was not measured since the first report"
    );
    let watcher = &row(&after, &overflow.1)["watcher"];
    assert_eq!(watcher["overflows_total"], 1);
    assert_eq!(watcher["loss_unrecovered"], true);

    // The folder that did not change keeps its figures and says how old
    // they are.
    assert_eq!(bytes(&after, &unchanged.1), bytes(&before, &unchanged.1));
    assert!(age(&after, &unchanged.1) > 0);
}

/// Only `memory.census` reads the full census, so rollups carry it until a
/// read asks for a new one, however old it gets.
#[test]
fn rollups_measure_the_full_census_only_when_a_read_asks() {
    let storage = tempfile::tempdir().unwrap();
    let executor = Executor::new();
    let app = crate::test_app();
    let cache = HealthRollupCache::new();
    let (_first_dir, first) = test_root("census-on-demand-first");
    assert!(executor.register_actor(first.clone(), context(&first, storage.path())));
    let refresh_at = |now_ms: u64| {
        let before = cache.census_builds_for_test();
        cache.clock_ms.store(now_ms, Ordering::Relaxed);
        cache.refresh_for_test(&executor, &app);
        cache.census_builds_for_test() - before
    };
    let served_roots = || {
        cache.published_snapshot().memory_census["roots"]
            .as_object()
            .unwrap()
            .len()
    };
    assert_eq!(refresh_at(0), 1, "the first rollup has nothing to carry");
    assert_eq!(refresh_at(3_600_000), 0);
    assert_eq!(cache.published_snapshot().memory_census_at_ms, Some(0));

    cache.request_census();
    assert_eq!(refresh_at(3_603_000), 1);
    assert_eq!(refresh_at(3_604_000), 0, "the read was already answered");

    // A read takes a census this recent without asking for another, so it
    // must show a root bound since.
    let (_second_dir, second) = test_root("census-on-demand-second");
    assert!(executor.register_actor(second.clone(), context(&second, storage.path())));
    assert_eq!(refresh_at(3_605_000), 1);
    assert_eq!(served_roots(), 2);

    // An older one is never served without asking first.
    let (_third_dir, third) = test_root("census-on-demand-third");
    assert!(executor.register_actor(third.clone(), context(&third, storage.path())));
    assert_eq!(refresh_at(3_609_000), 0);
    cache.request_census();
    assert_eq!(refresh_at(3_612_000), 1);
    assert_eq!(served_roots(), 3);
}
