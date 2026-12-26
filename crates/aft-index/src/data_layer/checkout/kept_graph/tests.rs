use super::*;
use crate::data_layer::checkout::composed_checks::{candidates_for, family, write};

struct Fixture {
    root: tempfile::TempDir,
    store: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        Self {
            root: tempfile::tempdir().unwrap(),
            store: tempfile::tempdir().unwrap(),
        }
    }

    fn bind(&self) -> Checkout {
        Checkout::bind(
            Arc::new(DataLayer::new(8 << 20, 2)),
            self.store.path(),
            family(),
            self.root.path(),
        )
        .unwrap()
    }

    fn a(&self) {
        let _ = fs::remove_file(self.root.path().join("b.ts"));
        write(self.root.path(), "api.ts", "export function alpha() {}\n");
        write(
            self.root.path(),
            "a.ts",
            "import {alpha} from './api'; alpha();\n",
        );
        write(
            self.root.path(),
            "shared.ts",
            "export function sharedBefore() {}\n",
        );
    }

    fn b(&self) {
        fs::remove_file(self.root.path().join("a.ts")).unwrap();
        write(self.root.path(), "api.ts", "export function beta() {}\n");
        write(
            self.root.path(),
            "b.ts",
            "import {beta} from './api'; beta();\n",
        );
        self.advance_a();
    }

    fn advance_a(&self) {
        write(
            self.root.path(),
            "shared.ts",
            "export function sharedAfter() {}\n",
        );
    }

    fn cold_switch(&self) -> Checkout {
        self.a();
        let checkout = self.bind();
        checkout.build().unwrap();
        self.b();
        checkout.build().unwrap();
        assert!(self.kept_dir(&checkout).join(GRAPH).is_file());
        checkout
    }

    fn kept_dir(&self, checkout: &Checkout) -> PathBuf {
        keep_root(&checkout.family).join(checkout.checkout.to_string())
    }

    fn graph(&self, checkout: &Checkout) -> Vec<(Vec<u8>, Option<Digest128>, Option<String>)> {
        let view = checkout.view().unwrap();
        let published = &view.published;
        published
            .state
            .paths()
            .iter()
            .enumerate()
            .map(|(index, record)| {
                let file = std::str::from_utf8(&record.path).unwrap();
                (
                    record.path.to_vec(),
                    published.state.fragment(index),
                    published.graph.fragment_digest(file).unwrap(),
                )
            })
            .collect()
    }
}

#[test]
fn kept_graph_exact_restore_swaps_roles_without_resolution_after_restart() {
    let fixture = Fixture::new();
    let checkout = fixture.cold_switch();
    let branch_b = fixture.graph(&checkout);
    drop(checkout);

    fixture.a();
    let checkout = fixture.bind();
    let before = source_work_for_test(fixture.root.path());
    let restored = checkout.refresh_callgraph().unwrap().unwrap();
    assert!(!restored.cold_build);
    assert_eq!(restored.changed_paths, 0);
    assert_eq!(
        source_work_for_test(fixture.root.path()).resolutions,
        before.resolutions
    );
    let view = checkout.view().unwrap();
    assert_eq!(candidates_for(&view, "alpha"), ["a.ts", "api.ts"]);
    assert!(candidates_for(&view, "beta").is_empty());
    let prior = read_manifest(&fixture.kept_dir(&checkout)).unwrap();
    assert!(prior.get(b"b.ts").is_some());
    drop(checkout);

    fixture.b();
    let checkout = fixture.bind();
    assert_eq!(
        checkout.refresh_callgraph().unwrap().unwrap().changed_paths,
        0
    );
    assert_eq!(fixture.graph(&checkout), branch_b);
}

/// A program started while a slot is in use holds a copy of its lock file for
/// a moment, and the slot is free all the same once its user is done.
#[test]
fn a_slot_is_free_after_use_while_a_started_program_holds_its_file() {
    let dir = tempfile::tempdir().unwrap();
    let slot = Slot::lock(dir.path(), "one").unwrap().unwrap();
    let copy = slot.lock.try_clone().unwrap();
    assert!(Slot::lock(dir.path(), "one").unwrap().is_none());
    drop(slot);
    assert!(Slot::lock(dir.path(), "one").unwrap().is_some());
    drop(copy);
}

/// A publication leaves no copy behind on a checkout only workers use, not
/// even one kept while another session used it. A worker still goes back to
/// such a copy when it can.
#[test]
fn a_checkout_only_workers_use_keeps_no_earlier_graph() {
    let fixture = Fixture::new();
    let checkout = fixture.cold_switch();
    let kept = fixture.kept_dir(&checkout);
    checkout.set_only_workers(true);
    fixture.a();
    fixture.advance_a();
    checkout.build().unwrap();
    assert!(!kept.exists());
    fixture.b();
    checkout.build().unwrap();
    assert!(!kept.exists());

    checkout.set_only_workers(false);
    fixture.a();
    checkout.build().unwrap();
    assert!(kept.join(GRAPH).is_file());
    checkout.set_only_workers(true);
    fixture.b();
    checkout.rescan().unwrap();
    let restored = checkout.refresh_callgraph().unwrap().unwrap();
    assert_eq!((restored.changed_paths, restored.cold_build), (0, false));
    assert!(!kept.exists());
}

#[test]
fn kept_graph_near_restore_resolves_only_the_difference_and_matches_cold() {
    let fixture = Fixture::new();
    drop(fixture.cold_switch());
    fixture.a();
    fixture.advance_a();
    let checkout = fixture.bind();
    let result = checkout.refresh_callgraph().unwrap().unwrap();
    assert_eq!(result.changed_paths, 1);
    assert!(!result.cold_build);
    assert_eq!(checkout.changed_paths(), 0);
    let store = tempfile::tempdir().unwrap();
    let cold = Checkout::bind(
        Arc::new(DataLayer::new(8 << 20, 2)),
        store.path(),
        family(),
        fixture.root.path(),
    )
    .unwrap();
    cold.build().unwrap();
    assert_eq!(fixture.graph(&checkout), fixture.graph(&cold));
}

#[cfg(unix)]
#[test]
fn kept_graph_switchback_resolves_retargeted_symlink() {
    use std::os::unix::fs::symlink;

    fn call_target(checkout: &Checkout) -> String {
        let view = checkout.view().unwrap();
        let slice = view.graph.slice("via.ts").unwrap();
        let target = slice
            .edges()
            .find(|edge| edge.target_symbol() == "run")
            .unwrap();
        target.target_file().to_owned()
    }

    let fixture = Fixture::new();
    let root = fixture.root.path();
    write(root, "old/lib.ts", "export function run() { return 1; }\n");
    write(root, "new/lib.ts", "export function run() { return 2; }\n");
    write(
        root,
        "via.ts",
        "import { run } from './linked/lib'; run();\n",
    );
    let link = root.join("linked");
    symlink("old", &link).unwrap();

    fixture.a();
    let checkout = fixture.bind();
    checkout.build().unwrap();
    assert_eq!(call_target(&checkout), "old/lib.ts");
    fixture.b();
    checkout.build().unwrap();
    assert!(fixture.kept_dir(&checkout).join(GRAPH).is_file());
    drop(checkout);

    fixture.a();
    fs::remove_file(&link).unwrap();
    symlink("new", &link).unwrap();
    let checkout = fixture.bind();
    let result = checkout.refresh_callgraph().unwrap().unwrap();
    assert!(!result.cold_build);

    let store = tempfile::tempdir().unwrap();
    let cold = Checkout::bind(
        Arc::new(DataLayer::new(8 << 20, 2)),
        store.path(),
        family(),
        root,
    )
    .unwrap();
    cold.build().unwrap();
    assert_eq!(call_target(&cold), "new/lib.ts");
    assert_eq!(call_target(&checkout), call_target(&cold));
    assert_eq!(fixture.graph(&checkout), fixture.graph(&cold));
    assert_eq!(result.changed_paths, 1);
}

#[test]
fn kept_graph_exact_restore_preserves_a_gap_without_reextracting_it() {
    let fixture = Fixture::new();
    let checkout = fixture.cold_switch();
    let dir = fixture.kept_dir(&checkout);
    let state = read_manifest(&dir).unwrap();
    let fragments = state
        .paths()
        .iter()
        .enumerate()
        .map(|(index, record)| {
            (record.path != b"a.ts")
                .then(|| state.fragment(index))
                .flatten()
        })
        .collect();
    let version = content::graph_version(&state);
    let state = state
        .with_fragments_for(fragments, &version)
        .unwrap()
        .with_skipped_parses(BTreeMap::from([(
            b"a.ts".to_vec(),
            "test grammar gap".into(),
        )]))
        .unwrap();
    fs::remove_file(dir.join(MANIFEST)).unwrap();
    write_manifest(&dir, &state, fs::metadata(dir.join(GRAPH)).unwrap().len()).unwrap();

    fixture.a();
    checkout.rescan().unwrap();
    let result = checkout.refresh_callgraph().unwrap().unwrap();
    assert_eq!(result.changed_paths, 0);
    assert!(checkout
        .view()
        .unwrap()
        .published
        .state
        .skipped_parses()
        .contains_key(b"a.ts".as_slice()));
}

#[test]
fn kept_graph_exact_restore_ignores_stat_only_text_members() {
    let fixture = Fixture::new();
    fixture.a();
    let checkout = fixture.bind();
    let binary = fixture.root.path().join("size-only.txt");
    let create = || {
        // This sparse file is too large for the scan to read. Its key is
        // derived from stat evidence, not from its contents.
        File::create_new(&binary)
            .unwrap()
            .set_len(64 << 20)
            .unwrap();
    };
    create();
    checkout.build().unwrap();
    let old = checkout
        .view()
        .unwrap()
        .published
        .state
        .get(b"size-only.txt")
        .unwrap()
        .clone();
    assert_eq!(old.kind, PathKind::Oversize);
    assert!(old.language.is_empty());

    fixture.b();
    // Keep the old inode alive so the replacement cannot reuse it.
    fs::rename(&binary, fixture.store.path().join("size-only-original.txt")).unwrap();
    checkout.build().unwrap();
    fixture.a();
    create();
    checkout.rescan().unwrap();
    let restored = checkout.refresh_callgraph().unwrap().unwrap();
    assert_eq!(restored.changed_paths, 0);
    let view = checkout.view().unwrap();
    let current = view.published.state.get(b"size-only.txt").unwrap();
    assert_ne!(current.content, old.content);
    assert_eq!(current.kind, PathKind::Oversize);
}

#[test]
fn kept_graph_disk_cleanup_keeps_a_locked_copy_and_respects_reader_leases() {
    let fixture = Fixture::new();
    let checkout = fixture.cold_switch();
    let held = checkout.view().unwrap();
    let dir = fixture.kept_dir(&checkout);
    let slot = Slot::lock(&keep_root(&checkout.family), &checkout.checkout.to_string())
        .unwrap()
        .unwrap();
    evict(&checkout.family);
    assert!(dir.join(GRAPH).is_file());
    drop(slot);
    evict(&checkout.family);
    assert!(!dir.exists());
    fixture.a();
    checkout.build().unwrap();
    evict(&checkout.family);
    assert!(held
        .published
        .graph
        .fragment_digest("b.ts")
        .unwrap()
        .is_some());
}

#[test]
fn kept_graph_is_evicted_by_disk_full_before_a_pause_is_reported() {
    let fixture = Fixture::new();
    let checkout = fixture.cold_switch();
    let dir = fixture.kept_dir(&checkout);
    let fail = crate::disk_full::fail_write_for_test(checkout.family.dir(), "publish");
    fixture.a();
    checkout.rescan().unwrap();
    assert!(matches!(
        checkout.refresh_callgraph(),
        Err(DataError::DiskFull)
    ));
    assert!(checkout.disk_paused(WriteClass::Large));
    assert!(!dir.exists());
    drop(fail);
}

#[test]
fn kept_graph_does_not_replace_a_closer_served_generation() {
    let fixture = Fixture::new();
    let checkout = fixture.cold_switch();
    let kept = fixture.kept_dir(&checkout);
    let before = fs::read(kept.join(MANIFEST)).unwrap();
    write(
        fixture.root.path(),
        "b.ts",
        "import {beta} from './api'; beta(); beta();\n",
    );
    checkout.rescan().unwrap();
    let result = checkout.refresh_callgraph().unwrap().unwrap();
    assert_eq!(result.changed_paths, 1);
    assert!(!result.cold_build);
    assert!(checkout.publish_changes().unwrap().is_some());
    assert_eq!(fs::read(kept.join(MANIFEST)).unwrap(), before);
}

#[test]
fn kept_graph_cannot_bypass_incremental_admission() {
    let fixture = Fixture::new();
    let checkout = fixture.cold_switch();
    fixture.a();
    for ordinal in 0..1025 {
        write(
            fixture.root.path(),
            &format!("extra-{ordinal}.ts"),
            "export const value = 1;\n",
        );
    }
    checkout.rescan().unwrap();
    let result = checkout.refresh_callgraph().unwrap().unwrap();
    assert!(result.cold_build);
    assert_eq!(checkout.refresh_counts().precheck_fallbacks, 1);
    let previous = read_manifest(&fixture.kept_dir(&checkout)).unwrap();
    assert!(previous.get(b"b.ts").is_some());
}

#[test]
fn kept_graph_bind_discards_an_interrupted_or_incomplete_projection() {
    let fixture = Fixture::new();
    let checkout = fixture.cold_switch();
    let installed = fixture.kept_dir(&checkout);
    let pending = keep_root(&checkout.family).join(format!("{}.pending", checkout.checkout));
    drop(checkout);
    fs::create_dir(&pending).unwrap();
    fs::write(pending.join(GRAPH), b"unfinished graph segment").unwrap();
    fs::remove_file(installed.join(MANIFEST)).unwrap();
    let checkout = fixture.bind();
    assert!(!installed.exists());
    assert!(!pending.exists());
    assert!(checkout
        .view()
        .unwrap()
        .published
        .graph
        .fragment_digest("b.ts")
        .unwrap()
        .is_some());
}

fn restore_exact(fixture: &Fixture, checkout: &Checkout) {
    fixture.a();
    checkout.rescan().unwrap();
    let restored = checkout.refresh_callgraph().unwrap().unwrap();
    assert!(!restored.cold_build);
    assert_eq!(restored.changed_paths, 0);
}

#[test]
fn kept_graph_links_existing_projection_and_each_name_can_be_removed() {
    let fixture = Fixture::new();
    let checkout = fixture.cold_switch();
    restore_exact(&fixture, &checkout);
    let view = checkout.view().unwrap();
    let family = Family::open(checkout.family.dir(), checkout.family.id()).unwrap();
    let slot = Slot::lock(&keep_root(&family), &checkout.checkout.to_string())
        .unwrap()
        .unwrap();
    let projection = GraphProjection::load(&view.published).unwrap();
    let source = projection
        .exact_source()
        .expect("the restored graph is already projected");
    let path = source.path().to_path_buf();
    let id = source.id();
    assert_ne!(id, SegmentId::new(0));

    slot.replace(&family, &view.published).unwrap();
    let linked = slot.open_segment(&family).unwrap();
    assert_eq!(
        linked.id(),
        id,
        "the link retains the source segment header"
    );
    linked.verify().unwrap();
    drop(linked);
    slot.remove().unwrap();
    assert!(path.exists());
    source.verify().unwrap();

    slot.replace(&family, &view.published).unwrap();
    let checkout_id = checkout.checkout;
    drop(projection);
    drop(view);
    drop(checkout);
    let mut writer = family.try_write().unwrap().unwrap();
    let _ = writer
        .publish(&Publication {
            remove_segments: vec![id],
            retire_checkouts: vec![checkout_id],
            ..Publication::default()
        })
        .unwrap();
    writer.reclaim().unwrap();
    assert!(!path.exists());
    let kept = slot.open_segment(&family).unwrap();
    assert_eq!(kept.id(), id);
    kept.verify().unwrap();
}

#[test]
fn kept_graph_folds_when_the_link_is_refused() {
    let fixture = Fixture::new();
    let checkout = fixture.cold_switch();
    restore_exact(&fixture, &checkout);
    let view = checkout.view().unwrap();
    let slot = Slot::lock(&keep_root(&checkout.family), &checkout.checkout.to_string())
        .unwrap()
        .unwrap();
    for kind in [
        io::ErrorKind::CrossesDevices,
        io::ErrorKind::PermissionDenied,
        io::ErrorKind::Unsupported,
    ] {
        let attempted = std::cell::Cell::new(false);
        slot.replace_with(&checkout.family, &view.published, |_, _| {
            attempted.set(true);
            Err(kind.into())
        })
        .unwrap();
        assert!(attempted.get());
        let kept = slot.open_segment(&checkout.family).unwrap();
        assert_eq!(kept.id(), SegmentId::new(0));
        kept.verify().unwrap();
    }
}

#[test]
fn kept_graph_folds_a_mixed_or_partial_projection() {
    let fixture = Fixture::new();
    let checkout = fixture.cold_switch();
    let slot = Slot::lock(&keep_root(&checkout.family), &checkout.checkout.to_string())
        .unwrap()
        .unwrap();
    let never_link = |_: &Path, _: &Path| panic!("the segment is not the whole graph projection");
    let view = checkout.view().unwrap();
    slot.replace_with(&checkout.family, &view.published, never_link)
        .unwrap();
    let kept = slot.open_segment(&checkout.family).unwrap();
    assert_eq!(kept.id(), SegmentId::new(0));
    kept.verify().unwrap();
    drop(kept);
    drop(view);
    drop(slot);

    // Rebuild the alternate kept slot, restore it, then publish a real graph
    // delta so the current graph draws from two segments.
    fixture.a();
    checkout.build().unwrap();
    fixture.b();
    checkout.rescan().unwrap();
    assert_eq!(
        checkout.refresh_callgraph().unwrap().unwrap().changed_paths,
        0
    );
    write(
        fixture.root.path(),
        "b.ts",
        "import {beta} from './api'; beta(); beta();\n",
    );
    checkout.record_paths(&[b"b.ts".to_vec()]).unwrap();
    assert_eq!(
        checkout.refresh_callgraph().unwrap().unwrap().changed_paths,
        1
    );
    assert_eq!(checkout.publish_changes().unwrap().unwrap().fragments, 1);

    let view = checkout.view().unwrap();
    let slot = Slot::lock(&keep_root(&checkout.family), &checkout.checkout.to_string())
        .unwrap()
        .unwrap();
    slot.replace_with(&checkout.family, &view.published, never_link)
        .unwrap();
    let kept = slot.open_segment(&checkout.family).unwrap();
    assert_eq!(kept.id(), SegmentId::new(0));
    kept.verify().unwrap();
}
