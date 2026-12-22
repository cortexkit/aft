//! What an idle checkout keeps, and what it opens again, when another
//! checkout of the repository publishes.

use super::publication_tests::{
    counting_published_opens, family, publish_edit, publish_state, publish_vector, small_family,
    write,
};
use super::*;
use crate::data_layer::checkout::composed_checks::candidates_for;

/// Moves `idle` to the newest generation, as the process does after another
/// checkout publishes, and returns how many publications it opened.
fn advance(idle: &Checkout) -> usize {
    let newest = idle.family.newest_generation().unwrap();
    counting_published_opens(|| idle.advance_idle_publication(newest).unwrap()).1
}

fn served(checkout: &Checkout) -> Arc<Published> {
    checkout.live.read().unwrap().published.clone().unwrap()
}

/// Every segment the checkout can read is named by the generation it leases,
/// and is still there after everything unleased was deleted.
fn assert_reads_leased_files(checkout: &Checkout) {
    checkout
        .family
        .try_write()
        .unwrap()
        .unwrap()
        .reclaim()
        .unwrap();
    let published = served(checkout);
    let snapshot = published.snapshot();
    assert!(!published.segments.is_empty());
    for segment in &published.segments {
        assert!(snapshot.manifest().segment(segment.id()).is_some());
        assert!(segment.path().is_file(), "{:?}", segment.path());
    }
}

#[test]
fn a_vector_only_sibling_generation_keeps_an_idle_checkouts_index_and_engine() {
    let dir = tempfile::tempdir().unwrap();
    let checkouts = small_family(dir.path(), 2);
    let (busy, idle) = (&checkouts[0], &checkouts[1]);
    // An unpublished edit the engine has resolved is lost with the engine.
    let record = |text: &str| {
        write(idle.root(), "src/edit.rs", text);
        idle.record_paths(&[b"src/edit.rs".to_vec()]).unwrap();
        idle.refresh_callgraph().unwrap();
    };
    record("pub fn first_edit() {}\n");
    let starts = idle.engine_starts();
    let view = idle.view().unwrap();
    let before = served(idle);

    for round in 0..3_u8 {
        publish_vector(busy, &[round]);
        assert_eq!(advance(idle), 0, "nothing this checkout reads changed");
    }
    assert!(Arc::ptr_eq(&before, &served(idle)));
    assert_eq!(
        before.snapshot().generation(),
        idle.family.newest_generation().unwrap(),
        "the checkout must not hold the old generations on disk"
    );
    assert_eq!(
        idle.view().unwrap().text_generation(),
        view.text_generation()
    );
    assert_reads_leased_files(idle);

    // The engine goes on, and the next edit is still seen.
    record("pub fn second_edit() {}\n");
    assert_eq!(idle.engine_starts(), starts, "the engine must survive");
    let now = idle.view().unwrap();
    assert_ne!(now.text_generation(), view.text_generation());
    assert_eq!(candidates_for(&now, "second_edit"), ["src/edit.rs"]);
    assert!(candidates_for(&now, "first_edit").is_empty());
    assert!(idle.publish_changes().unwrap().is_some());
}

#[test]
fn a_siblings_added_segment_opens_nothing_for_an_idle_checkout() {
    let dir = tempfile::tempdir().unwrap();
    let checkouts = small_family(dir.path(), 2);
    let (busy, idle) = (&checkouts[0], &checkouts[1]);
    let before = idle.view().unwrap().text_generation();
    for round in 0..3 {
        // The same file each time: the segment of the round before is
        // retired, and the idle checkout never opened it.
        publish_edit(busy, "src/new.rs", &format!("pub fn new_{round}() {{}}\n"));
        assert_eq!(advance(idle), 0, "round {round}");
    }
    assert_eq!(idle.view().unwrap().text_generation(), before);
    assert_reads_leased_files(idle);
    assert_eq!(
        candidates_for(&idle.view().unwrap(), "own_1"),
        ["src/own.rs"]
    );
    assert!(candidates_for(&idle.view().unwrap(), "new_2").is_empty());
}

#[test]
fn a_retired_segment_an_idle_checkout_reads_is_replaced_before_it_is_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let checkouts = small_family(dir.path(), 2);
    let busy = &checkouts[0];
    // Bound after this publication, the idle checkout opens its segment.
    publish_edit(busy, "src/own.rs", "pub fn first() {}\n");
    let idle = &Checkout::bind(
        Arc::clone(&busy.layer),
        busy.family_dir(),
        family(),
        checkouts[1].root(),
    )
    .unwrap();
    let before = idle.view().unwrap().text_generation();
    let held = served(idle);
    publish_edit(busy, "src/own.rs", "pub fn second() {}\n");
    assert!(matches!(busy.fold().unwrap(), Folded::Done(_)));
    let newest = idle.family.snapshot().unwrap();
    assert!(
        held.segments
            .iter()
            .any(|segment| newest.manifest().segment(segment.id()).is_none()),
        "a segment the idle checkout opened must be retired"
    );
    drop(held);
    assert_eq!(advance(idle), 1);
    assert_ne!(idle.view().unwrap().text_generation(), before);
    assert_reads_leased_files(idle);
    assert_eq!(
        candidates_for(&idle.view().unwrap(), "own_1"),
        ["src/own.rs"]
    );
}

#[test]
fn an_idle_checkout_never_moves_its_lease_past_its_own_newer_state() {
    let dir = tempfile::tempdir().unwrap();
    let checkouts = small_family(dir.path(), 1);
    let other_handle = &checkouts[0];
    let idle = Checkout::bind(
        Arc::clone(&other_handle.layer),
        other_handle.family_dir(),
        family(),
        other_handle.root(),
    )
    .unwrap();
    let before = served(&idle).snapshot().generation();
    publish_edit(other_handle, "src/own.rs", "pub fn newer_state() {}\n");
    assert_eq!(advance(&idle), 0);
    assert_eq!(served(&idle).snapshot().generation(), before);
    // The generation that names the new state is still ahead of its lease,
    // so the next adoption finds it.
    assert!(idle.adopt_newer_publication().unwrap());
    assert_eq!(
        candidates_for(&idle.view().unwrap(), "newer_state"),
        ["src/own.rs"]
    );
}

#[test]
fn a_publication_missing_a_text_is_opened_again_once_a_sibling_stores_it() {
    let dir = tempfile::tempdir().unwrap();
    let mut checkouts = small_family(dir.path(), 2);
    let idle = checkouts.pop().unwrap();
    let busy = &checkouts[0];
    let text = "pub fn stored_later() {}\n";
    let state = idle.view().unwrap().state().clone();
    let mut paths = state.paths().to_vec();
    let own = state.position(b"src/own.rs").unwrap();
    paths[own].content = ContentKey::of(text.as_bytes());
    paths[own].stat.size = text.len() as u64;
    let missing = CheckoutState::new(state.git.clone(), state.conversion, paths)
        .unwrap()
        .with_root_of(&state);
    let (layer, root, id) = (
        Arc::clone(&idle.layer),
        idle.root().to_path_buf(),
        idle.checkout,
    );
    drop(idle);
    write(&root, "src/own.rs", text);
    publish_state(busy, id, &missing);
    let idle = Checkout::bind(layer, busy.family_dir(), family(), &root).unwrap();
    assert_eq!(served(&idle).membership.missing(), 1);

    publish_edit(busy, "src/own.rs", text);
    assert_eq!(advance(&idle), 1, "the new segment holds the missing text");
    assert_eq!(served(&idle).membership.missing(), 0);
}

#[test]
fn an_idle_publication_holds_no_vector_segment_open() {
    let dir = tempfile::tempdir().unwrap();
    let checkouts = small_family(dir.path(), 2);
    publish_vector(&checkouts[0], b"before the open");
    let root = checkouts[1].root().to_path_buf();
    let reopened = Checkout::bind(
        Arc::clone(&checkouts[0].layer),
        checkouts[0].family_dir(),
        family(),
        &root,
    )
    .unwrap();
    assert_eq!(
        served(&reopened).segments.len() + 1,
        reopened.store_segments().unwrap()
    );
}
