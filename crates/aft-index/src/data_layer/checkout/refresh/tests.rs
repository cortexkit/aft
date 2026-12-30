use super::*;

mod changed_content;
mod cold_build_admission;
mod method_rows;
mod wide_refresh;

fn published_graph_sections(checkout: &Checkout) -> BTreeMap<(u16, u16), Vec<u8>> {
    let view = checkout.view().unwrap();
    assert!(view.published.graph_built);
    let mut sections = BTreeMap::new();
    for segment in &view.published.segments {
        for (handle, info) in segment.sections() {
            let kind = info.id.kind.get();
            if !(0x0300..=0x0306).contains(&kind) {
                continue;
            }
            let mut bytes = vec![0; usize::try_from(info.len).unwrap()];
            segment.read(handle, 0, &mut bytes).unwrap();
            assert!(sections
                .insert((kind, info.id.key_space.get()), bytes)
                .is_none());
        }
    }
    assert!(!sections.is_empty(), "the graph must not compare empty");
    sections
}

fn assert_cold_build_log(log: &[String], root: &Path, trigger: &str) {
    let completed = log
        .iter()
        .filter(|line| line.contains("cold call-graph build completed:"))
        .collect::<Vec<_>>();
    assert_eq!(completed.len(), 1, "{log:?}");
    let prefix = format!(
        "INFO cold call-graph build completed: root={} trigger={trigger} wall_ms=",
        root.display()
    );
    let fields = completed[0]
        .strip_prefix(prefix.as_str())
        .unwrap_or_else(|| panic!("expected prefix {prefix:?}: {completed:?}"));
    let wall_ms: f64 = fields.split_whitespace().next().unwrap().parse().unwrap();
    assert!(wall_ms.is_finite() && wall_ms > 0.0, "{completed:?}");
}

#[test]
fn cold_build_logs_one_completion_for_first_build_and_forced_rebuild() {
    let root = tempfile::tempdir().unwrap();
    let store = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("lib.rs"), "pub fn callee() {}\n").unwrap();
    let layer = Arc::new(DataLayer::new(8 << 20, 2));
    let family = FamilyId::from_digest(Digest128::of(b"cold build completion"));
    let checkout = Checkout::bind(layer, store.path(), family, root.path()).unwrap();

    for trigger in ["first_build", "forced_rebuild"] {
        let (report, log) = crate::logging::capture_log_lines(|| checkout.build().unwrap());
        assert!(!report.superseded);
        assert_cold_build_log(&log, root.path(), trigger);
    }
}

#[test]
fn refresh_memory_guard_publishes_the_cold_graph_byte_for_byte() {
    let root = tempfile::tempdir().unwrap();
    let store = tempfile::tempdir().unwrap();
    let independent = tempfile::tempdir().unwrap();
    let layer = || Arc::new(DataLayer::new(8 << 20, 2));
    let family = FamilyId::from_digest(Digest128::of(b"refresh memory guard"));
    std::fs::write(root.path().join("go.mod"), "module example.com/p\n").unwrap();
    std::fs::write(
        root.path().join("p.go"),
        "package p\ntype T struct{}\nfunc Use(t T) { t.Run() }\n",
    )
    .unwrap();
    let checkout = Checkout::bind(layer(), store.path(), family, root.path()).unwrap();
    checkout.build().unwrap();
    let before = published_graph_sections(&checkout);

    std::fs::write(root.path().join("run.go"), "package p\nfunc (T) Run() {}\n").unwrap();
    checkout.record_paths(&[b"run.go".to_vec()]).unwrap();
    // Let the update start, then exceed the simulated ceiling during its first file.
    let guard = RefreshMemory::simulated(1, |files, _| Some(if files > 0 { 2 } else { 0 }));
    let (stats, log) = crate::logging::capture_log_lines(|| {
        checkout.refresh_callgraph_with(&guard).unwrap().unwrap()
    });
    assert!(stats.cold_build);
    assert_cold_build_log(&log, root.path(), "refresh_fallback");
    let work = log
        .iter()
        .filter(|line| line.contains("guard_fallback="))
        .collect::<Vec<_>>();
    assert_eq!(work.len(), 1, "{log:?}");
    assert!(
        work[0].contains("INFO call-graph refresh exceeded its memory ceiling: growth=2 ceiling=1"),
        "{work:?}"
    );
    assert!(
        work[0].contains("guard_fallback=true changed=1")
            && work[0].contains("peak_growth_bytes=2"),
        "{work:?}"
    );
    assert!(checkout.engine.lock().unwrap().is_none());
    assert!(
        checkout.publish_changes().unwrap().is_none(),
        "the cold path already published"
    );
    assert_eq!(
        checkout.refresh_counts(),
        RefreshCounts {
            guard_fallbacks: 1,
            ..Default::default()
        }
    );

    let cold = Checkout::bind(layer(), independent.path(), family, root.path()).unwrap();
    cold.build().unwrap();
    let after = published_graph_sections(&checkout);
    assert!(before != after, "the edit must change the published graph");
    assert!(
        after == published_graph_sections(&cold),
        "cold fallback changed graph section bytes"
    );
}

/// A built Go checkout with one recorded edit for a refresh to apply.
fn edited_checkout(name: &[u8]) -> (tempfile::TempDir, tempfile::TempDir, Checkout) {
    let root = tempfile::tempdir().unwrap();
    let store = tempfile::tempdir().unwrap();
    let layer = Arc::new(DataLayer::new(8 << 20, 2));
    let family = FamilyId::from_digest(Digest128::of(name));
    std::fs::write(root.path().join("go.mod"), "module example.com/p\n").unwrap();
    std::fs::write(
        root.path().join("p.go"),
        "package p\ntype T struct{}\nfunc Use(t T) { t.Run() }\n",
    )
    .unwrap();
    let checkout = Checkout::bind(layer, store.path(), family, root.path()).unwrap();
    checkout.build().unwrap();
    std::fs::write(root.path().join("run.go"), "package p\nfunc (T) Run() {}\n").unwrap();
    checkout.record_paths(&[b"run.go".to_vec()]).unwrap();
    (root, store, checkout)
}

#[test]
fn a_refresh_under_a_concurrent_unrelated_allocation_does_not_fall_back() {
    let (_root, _store, checkout) = edited_checkout(b"concurrent unrelated allocation");
    // The production ceiling, with more than that held elsewhere in the
    // process while the refresh runs, as when many sessions bind at once.
    let guard = RefreshMemory::new(1 << 30);
    let (held, ready) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel::<()>();
    let holder = std::thread::spawn(move || {
        let bytes = vec![1u8; 5 << 28];
        std::hint::black_box(&bytes);
        held.send(()).unwrap();
        let _ = released.recv();
    });
    ready.recv().unwrap();
    let stats = checkout.refresh_callgraph_with(&guard);
    drop(release);
    holder.join().unwrap();
    let stats = stats.unwrap().unwrap();
    assert!(
        !stats.cold_build,
        "fell back: refresh growth={:?}",
        guard.peak_growth()
    );
    assert_eq!(
        checkout.refresh_counts(),
        RefreshCounts {
            refreshes: 1,
            ..Default::default()
        }
    );
}

#[test]
fn a_refresh_that_allocates_past_its_own_ceiling_still_falls_back() {
    let (_root, _store, checkout) = edited_checkout(b"refresh past its own ceiling");
    // Any engine the refresh starts and keeps is more than one byte.
    let guard = RefreshMemory::new(1);
    let stats = checkout
        .refresh_inner(None, &guard, StoredRecords::default)
        .and_then(|end| checkout.finish_refresh(end))
        .unwrap()
        .unwrap();
    assert!(
        guard.metered_peak_growth().is_some_and(|bytes| bytes > 1),
        "the refresh must meter its own growth past the ceiling: {:?}",
        guard.metered_peak_growth()
    );
    assert!(stats.cold_build);
    assert_eq!(
        checkout.refresh_counts(),
        RefreshCounts {
            guard_fallbacks: 1,
            ..Default::default()
        }
    );
}

/// The files an earlier refresh resolved go only once nothing can use them,
/// and the refresh after that answers as a checkout that kept them.
#[test]
fn a_resolved_overlay_goes_once_an_edit_waits_and_its_engine_is_gone() {
    let (root, _store, checkout) = edited_checkout(b"superseded overlay");
    checkout.refresh_callgraph().unwrap().unwrap();
    assert!(checkout.refreshed_files() > 0);
    assert!(
        checkout.take_superseded_overlay().is_none(),
        "nothing waits"
    );

    std::fs::write(
        root.path().join("more.go"),
        "package p\nfunc More(t T) { t.Run() }\n",
    )
    .unwrap();
    checkout.record_paths(&[b"more.go".to_vec()]).unwrap();
    assert!(
        checkout.take_superseded_overlay().is_none(),
        "the engine can go on from what it resolved"
    );
    assert!(checkout.engine.release_idle_for_test(|| {}));
    assert!(checkout.overlay_superseded());
    let epoch = checkout.memory_epoch();
    assert!(checkout.take_superseded_overlay().is_some());
    assert!(checkout.memory_epoch() > epoch);
    assert_eq!(checkout.refreshed_files(), 0);
    assert_eq!(checkout.changed_paths(), 2);
    assert_eq!(checkout.status().callgraph_pending, 2);
    assert!(checkout.take_superseded_overlay().is_none());

    checkout.refresh_callgraph().unwrap().unwrap();
    assert_eq!(checkout.status().callgraph_pending, 0);
    checkout.publish_changes().unwrap().unwrap();
    let store = tempfile::tempdir().unwrap();
    let cold = Checkout::bind(
        Arc::new(DataLayer::new(8 << 20, 2)),
        store.path(),
        FamilyId::from_digest(Digest128::of(b"superseded overlay")),
        root.path(),
    )
    .unwrap();
    cold.build().unwrap();
    let callers = |checkout: &Checkout| {
        crate::data_layer::checkout::composed_checks::callers_of(
            &checkout.view().unwrap(),
            "run.go",
            "Run",
        )
    };
    assert_eq!(callers(&checkout), callers(&cold));
    assert!(
        callers(&checkout).contains("More"),
        "{}",
        callers(&checkout)
    );
}
