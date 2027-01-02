use super::composed_checks::{callers_of, candidates_for, write};
use super::*;

const HELPER: &[u8] = b"src/helper.rs";
const VANISHED: &[u8] = b"src/vanished.rs";

fn checkout_at(layer: &Arc<DataLayer>, store: &Path, root: &Path, worker: bool) -> Checkout {
    write(
        root,
        "src/lib.rs",
        "mod helper; mod vanished; pub fn target() {}\n",
    );
    write(
        root,
        "src/helper.rs",
        "fn original() { crate::target(); }\n",
    );
    write(
        root,
        "src/vanished.rs",
        "fn original_two() { crate::target(); }\n",
    );
    let checkout = Checkout::bind_in_mode(
        Arc::clone(layer),
        store,
        FamilyId::from_digest(Digest128::of(b"unpublished-test")),
        root,
        Planes::ALL,
        worker,
    )
    .unwrap();
    checkout.build().unwrap();
    checkout
}

#[test]
fn unpublished_refresh_rerecords_a_same_size_edit_and_a_vanished_file() {
    let layer = Arc::new(DataLayer::new(8 << 20, 2));
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    let checkout = checkout_at(&layer, &temp.path().join("store"), &root, true);
    let early = "fn early_edit() { crate::target(); }\n";
    let later = "fn later_edit() { crate::target(); }\n";
    assert_eq!(early.len(), later.len());
    write(&root, "src/helper.rs", early);
    write(
        &root,
        "src/vanished.rs",
        "fn pending_removal() { crate::target(); }\n",
    );
    checkout
        .record_paths(&[HELPER.to_vec(), VANISHED.to_vec()])
        .unwrap();
    let recorded = checkout.view().unwrap();
    assert_eq!(candidates_for(&recorded, "early_edit"), ["src/helper.rs"]);
    write(&root, "src/helper.rs", later);
    std::fs::remove_file(root.join("src/vanished.rs")).unwrap();

    // Let a non-worker join before the graph is first read. The pending
    // worker edit must still be verified, not interpreted using today's file.
    checkout.set_only_workers(false);
    checkout.refresh_callgraph().unwrap().unwrap();
    let view = checkout.view().unwrap();
    assert_eq!(view.status().callgraph_pending, 0);
    assert_eq!(
        view.current_state().get(HELPER).unwrap().content,
        ContentKey::of(later.as_bytes())
    );
    assert!(view.current_state().get(VANISHED).is_none());
    assert_eq!(candidates_for(&view, "later_edit"), ["src/helper.rs"]);
    assert_eq!(candidates_for(&recorded, "early_edit"), ["src/helper.rs"]);
    let callers = callers_of(&view, "src/lib.rs", "target");
    assert!(callers.contains("later_edit"), "{callers}");
    assert!(
        !callers.contains("early_edit") && !callers.contains("pending_removal"),
        "{callers}"
    );
}

#[test]
fn unpublished_todos_record_a_mismatch_without_giving_old_views_new_markers() {
    let layer = Arc::new(DataLayer::new(8 << 20, 2));
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    let checkout = checkout_at(&layer, &temp.path().join("store"), &root, true);
    let paths = &[HELPER.to_vec()];
    write(&root, "src/helper.rs", "// TODO: early marker\n");
    checkout.record_paths(paths).unwrap();
    let old = checkout.view().unwrap();
    write(&root, "src/helper.rs", "// FIXME: later marker\n");
    assert!(matches!(
        checkout.todo_counts(&old, paths, 4096).unwrap().as_slice(),
        [PathTodoCounts::Changed]
    ));
    let now = checkout.view().unwrap();
    let markers = checkout.todo_markers(&now, paths, 4096).unwrap();
    assert!(
        format!("{markers:?}").contains("later marker"),
        "{markers:?}"
    );
    assert_eq!(now.status().callgraph_pending, 1);
}

#[test]
fn unpublished_trigrams_are_shared_between_worker_checkouts_and_not_charged_to_roots() {
    let layer = Arc::new(DataLayer::new(8 << 20, 2));
    let temp = tempfile::tempdir().unwrap();
    let root_a = temp.path().join("a");
    let root_b = temp.path().join("b");
    let store = temp.path().join("store");
    let a = checkout_at(&layer, &store, &root_a, true);
    let b = checkout_at(&layer, &store, &root_b, true);
    let text = "fn common_test_edit() {}\n";
    for (root, checkout) in [(&root_a, &a), (&root_b, &b)] {
        write(root, "src/helper.rs", text);
        checkout.record_paths(&[HELPER.to_vec()]).unwrap();
    }
    let trigrams = |checkout: &Checkout| {
        let live = checkout.live.read().unwrap();
        let Some(OverlayEntry::Content(content)) = live.text.get(HELPER) else {
            panic!("missing trigrams")
        };
        Arc::clone(content)
    };
    let trigrams_a = trigrams(&a);
    assert!(Arc::ptr_eq(&trigrams_a, &trigrams(&b)));
    let mut seen = aft_store::heap::Seen::new();
    let shared = a.memory(&mut seen).live.unwrap().text_overlay_bytes;
    let private = a
        .memory(&mut aft_store::heap::Seen::new().leaving_out_process_shared())
        .live
        .unwrap()
        .text_overlay_bytes;
    assert_eq!(
        shared - private,
        aft_store::heap::heap_bytes_of(&trigrams_a) as u64
    );
}
