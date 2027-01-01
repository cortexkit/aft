//! Publishing one checkout's changes beside the others of its family.

use super::*;
use family_units::{OpenSegments, Units};
use state_facts::Graph;

/// What every checkout of the newest generation reads, from its stored state
/// and by the newest segment that holds each unit, as a reader would find it.
fn read_now(checkout: &Checkout) -> (Snapshot, Vec<(CheckoutId, HashSet<SegmentId>)>) {
    let snapshot = checkout.family.snapshot().unwrap();
    let segments = OpenSegments::of(&snapshot, &checkout.layer.cache).unwrap();
    let mut units = Units::open(&segments).unwrap();
    let read = snapshot
        .manifest()
        .checkouts()
        .iter()
        .map(|entry| {
            let state = snapshot.checkout_state(entry.checkout).unwrap().unwrap();
            let facts = units
                .facts_of(
                    &state,
                    Graph::of(&state),
                    checkout.layer.policy.max_indexed_len,
                )
                .unwrap();
            let read = facts.reads.iter().map(|read| read.segment()).collect();
            (entry.checkout, read)
        })
        .collect();
    drop(units);
    (snapshot, read)
}

/// The segments of the newest generation that no reader would take a unit
/// from, apart from those with vectors: what versions before this one retire.
pub(in crate::data_layer::checkout) fn unread_by_newest_holder(
    checkout: &Checkout,
) -> Vec<SegmentId> {
    let (snapshot, read) = read_now(checkout);
    let segments = OpenSegments::of(&snapshot, &checkout.layer.cache).unwrap();
    (0..segments.entries.len())
        .filter(|place| !segments.has_vectors(*place))
        .map(|place| segments.entries[place].id)
        .filter(|id| !read.iter().any(|(_, read)| read.contains(id)))
        .collect()
}

/// Retires what versions before this one do, and returns how many segments.
pub(in crate::data_layer::checkout) fn retire_as_older_versions_do(checkout: &Checkout) -> usize {
    let unread = unread_by_newest_holder(checkout);
    let count = unread.len();
    let mut session = checkout.writer().unwrap();
    let outcome = session
        .publish(&Publication {
            remove_segments: unread,
            ..Publication::default()
        })
        .unwrap();
    assert_eq!(outcome.sync, aft_store::family::PublishSync::Synced);
    session.reclaim().unwrap();
    count
}
