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

/// The segments of the newest generation that no checkout reads from, when
/// each takes every unit from the newest segment that holds it. Segments with
/// vectors are left out. Versions of AFT that keep no record of what a state
/// reads retire exactly these.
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

/// Publishes a generation without the segments that
/// [`unread_by_newest_holder`] finds, as an older AFT on the same store may
/// do at any time, and returns how many they were.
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

/// The segments a checkout reads from alone, and all it reads from.
fn recounted(checkout: &Checkout) -> (usize, usize) {
    let (_, read) = read_now(checkout);
    let (own, others): (Vec<_>, Vec<_>) = read
        .into_iter()
        .partition(|(id, _)| *id == checkout.checkout);
    let own = &own[0].1;
    let only_own = own
        .iter()
        .filter(|segment| !others.iter().any(|(_, read)| read.contains(segment)))
        .count();
    (only_own, own.len())
}

/// Whether the store holds everything the state of `id` names.
fn is_whole(checkout: &Checkout, id: CheckoutId) -> bool {
    let snapshot = checkout.family.snapshot().unwrap();
    let segments = OpenSegments::of(&snapshot, &checkout.layer.cache).unwrap();
    let state = snapshot.checkout_state(id).unwrap().unwrap();
    let facts = Units::open(&segments)
        .unwrap()
        .facts_of(
            &state,
            Graph::of(&state),
            checkout.layer.policy.max_indexed_len,
        )
        .unwrap();
    facts.missing.is_empty() && !facts.many_missing
}

fn segments_of(checkout: &Checkout) -> Vec<SegmentId> {
    let snapshot = checkout.family.snapshot().unwrap();
    let segments = snapshot.manifest().segments();
    segments.iter().map(|entry| entry.id).collect()
}

/// The same checkout as another AFT process, just started, binds it.
fn in_another_process(checkout: &Checkout) -> Checkout {
    Checkout::bind(
        Arc::new(DataLayer::new(8 << 20, 2)),
        checkout.family.dir(),
        family(),
        checkout.root(),
    )
    .unwrap()
}

fn learn_others(checkout: &Checkout) {
    checkout
        .fill_others(&checkout.family.snapshot().unwrap(), checkout.checkout)
        .unwrap();
}

/// Records and resolves an edit without publishing it.
fn refresh_edit(checkout: &Checkout, path: &str, text: &str) {
    write(checkout.root(), path, text);
    checkout.record_paths(&[path.as_bytes().to_vec()]).unwrap();
    checkout.refresh_callgraph().unwrap();
}

/// What a checkout says about a few names, and what one built from nothing
/// says about the same files.
fn assert_answers_as_a_fresh_index(checkout: &Checkout) {
    let answers = |checkout: &Checkout| {
        let view = checkout.view().unwrap();
        (
            ["shared", "own", "edited", "round"]
                .map(|name| super::super::composed_checks::candidates_for(&view, name)),
            super::super::composed_checks::callers_of(&view, "src/shared.rs", "shared"),
        )
    };
    let store = tempfile::tempdir().unwrap();
    let fresh = Checkout::bind(
        Arc::new(DataLayer::new(8 << 20, 2)),
        store.path(),
        family(),
        checkout.root(),
    )
    .unwrap();
    fresh.build().unwrap();
    assert_eq!(answers(checkout), answers(&fresh));
}

#[test]
fn publishing_an_edit_reads_no_other_checkouts_state() {
    for siblings in [1, 4] {
        let dir = scratch();
        let checkouts = small_family(dir.path(), siblings + 1);
        for round in 0..3 {
            let (report, decodes) = counting_state_decodes(|| {
                publish_edit(
                    &checkouts[0],
                    "src/own.rs",
                    &format!("pub fn edited_{round}() {{ crate::shared::shared(); }}\n"),
                )
            });
            assert_eq!(decodes, 0, "round {round}");
            assert_eq!(report.retired_segments > 0, round > 0, "{report:?}");
            assert_eq!(unread_by_newest_holder(&checkouts[0]), []);
        }
        for checkout in &checkouts {
            assert_answers_as_a_fresh_index(checkout);
        }
    }
}

#[test]
fn publication_report_counts_match_a_recount_of_every_state() {
    let dir = scratch();
    let checkouts = small_family(dir.path(), 4);
    for round in 0..3 {
        for (index, checkout) in checkouts.iter().enumerate() {
            // Every other edit stores contents a sibling already reads.
            let text = if round == 1 {
                "pub fn same_everywhere() {}\n".to_string()
            } else {
                format!("pub fn edited_{index}_{round}() {{}}\n")
            };
            for path in ["src/own.rs", "src/shared.rs"] {
                let report = publish_edit(checkout, path, &text);
                assert_eq!(
                    (report.segments, report.read_segments),
                    recounted(checkout),
                    "round {round}, checkout {index}, {path}"
                );
            }
        }
    }
}

/// Two files of one checkout get the same content, one after the other. The
/// second publication finds the content in the first one's segment, which
/// nobody but this checkout reads.
#[test]
fn a_publication_stores_nothing_that_a_live_segment_holds() {
    let dir = scratch();
    let checkouts = small_family(dir.path(), 2);
    let text = "pub fn edited_twice() {}\n";
    publish_edit(&checkouts[0], "src/first.rs", text);
    let report = publish_edit(&checkouts[0], "src/second.rs", text);
    assert_eq!((report.shared.text_units, report.shared.records), (1, 1));
    assert_eq!(unread_by_newest_holder(&checkouts[0]), []);
    assert_answers_as_a_fresh_index(&checkouts[0]);
}

#[test]
fn a_state_nobody_read_yet_keeps_every_segment_until_it_is_read() {
    let dir = scratch();
    let checkouts = small_family(dir.path(), 3);
    publish_edit(&checkouts[1], "src/own.rs", "pub fn edited_before() {}\n");
    let checkout = in_another_process(&checkouts[0]);
    let before = segments_of(&checkout);
    for round in 0..3 {
        let (report, decodes) = counting_state_decodes(|| {
            publish_edit(
                &checkout,
                "src/own.rs",
                &format!("pub fn round_{round}() {{ crate::shared::shared(); }}\n"),
            )
        });
        assert_eq!(decodes, 0);
        assert_eq!(report.retired_segments, 0);
        assert_eq!(report.segments, 0, "somebody may read any of them");
        assert_eq!(report.read_segments, recounted(&checkout).1);
        let now = segments_of(&checkout);
        assert!(before.iter().all(|id| now.contains(id)));
        assert_eq!(now.len(), before.len() + round + 1);
    }

    let ((), decodes) = counting_state_decodes(|| learn_others(&checkout));
    assert_eq!(decodes, 2);
    let ((), decodes) = counting_state_decodes(|| learn_others(&checkout));
    assert_eq!(decodes, 0, "a state is read once");
    let report = publish_edit(&checkout, "src/own.rs", "pub fn round_last() {}\n");
    assert!(report.retired_segments >= 3, "{report:?}");
    assert_eq!(unread_by_newest_holder(&checkout), []);
    assert_eq!(
        (report.segments, report.read_segments),
        recounted(&checkout)
    );
    for other in &checkouts[1..] {
        assert!(is_whole(&checkout, other.checkout));
        assert_answers_as_a_fresh_index(&in_another_process(other));
    }
}

#[test]
fn a_damaged_state_keeps_every_segment_and_is_not_read_again() {
    let dir = scratch();
    let checkouts = small_family(dir.path(), 3);
    let damaged = checkouts[2].checkout;
    let checkout = in_another_process(&checkouts[0]);
    let number = {
        let snapshot = checkout.family.snapshot().unwrap();
        snapshot.manifest().checkout(damaged).unwrap().number
    };
    let file = checkout
        .family
        .dir()
        .join(format!("checkouts/{damaged}/STATE-{number}"));
    let mut bytes = std::fs::read(&file).unwrap();
    *bytes.last_mut().unwrap() ^= 1;
    std::fs::write(&file, &bytes).unwrap();

    learn_others(&checkout);
    let before = segments_of(&checkout);
    for round in 0..2 {
        let (report, decodes) = counting_state_decodes(|| {
            publish_edit(
                &checkout,
                "src/own.rs",
                &format!("pub fn round_{round}() {{}}\n"),
            )
        });
        assert_eq!((decodes, report.retired_segments), (0, 0));
        assert_eq!(
            report.segments, report.read_segments,
            "the checkout can still be folded"
        );
    }
    let ((), decodes) = counting_state_decodes(|| learn_others(&checkout));
    assert_eq!(decodes, 0, "reading it again tells nothing new");
    let now = segments_of(&checkout);
    assert!(before.iter().all(|id| now.contains(id)));
    assert_eq!(std::fs::read(&file).unwrap(), bytes);
}

#[test]
fn a_state_of_an_older_version_keeps_what_it_reads() {
    let dir = scratch();
    let checkouts = small_family(dir.path(), 3);
    super::super::tests::publish_legacy_graph(&checkouts[1], "older", Some("older"));
    let reads = |id| {
        let (_, read) = read_now(&checkouts[0]);
        let read = read.into_iter().find(|(checkout, _)| *checkout == id);
        read.unwrap().1
    };
    let older = reads(checkouts[1].checkout);
    learn_others(&checkouts[0]);
    for round in 0..3 {
        publish_edit(
            &checkouts[0],
            "src/own.rs",
            &format!("pub fn round_{round}() {{}}\n"),
        );
        assert_eq!(reads(checkouts[1].checkout), older);
    }
    let fold = checkouts[0].fold().unwrap();
    assert!(matches!(fold, Folded::Done(_)), "{fold:?}");
    assert!(is_whole(&checkouts[0], checkouts[1].checkout));
    assert!(is_whole(&checkouts[0], checkouts[2].checkout));
}

/// An older version retires a segment once its readers find every unit in a
/// newer one. What was known of them named the older copy.
#[test]
fn an_older_version_that_retires_an_older_copy_leaves_the_newer_one_read() {
    let dir = scratch();
    let checkouts = small_family(dir.path(), 2);
    let (checkout, other) = (&checkouts[0], &checkouts[1]);
    publish_edit(other, "src/own.rs", "pub fn edited_there() {}\n");
    let original = *segments_of(checkout).last().unwrap();
    let copy = {
        let path = checkout
            .family
            .snapshot()
            .unwrap()
            .segment_path(original)
            .unwrap();
        let mut session = checkout.writer().unwrap();
        let copy = session.copy_segment(&path).unwrap();
        let _ = session
            .publish(&Publication {
                add_segments: vec![copy],
                ..Publication::default()
            })
            .unwrap();
        copy
    };
    assert_eq!(unread_by_newest_holder(checkout), [original]);
    assert_eq!(retire_as_older_versions_do(checkout), 1);

    let (report, decodes) =
        counting_state_decodes(|| publish_edit(checkout, "src/own.rs", "pub fn round() {}\n"));
    assert_eq!((decodes, report.retired_segments), (0, 0), "{report:?}");
    assert!(segments_of(checkout).contains(&copy));
    assert!(is_whole(checkout, other.checkout));

    learn_others(checkout);
    publish_edit(checkout, "src/own.rs", "pub fn round_two() {}\n");
    assert!(segments_of(checkout).contains(&copy));
    assert!(is_whole(checkout, other.checkout));
    assert_eq!(unread_by_newest_holder(checkout), []);
    assert_answers_as_a_fresh_index(&in_another_process(other));
}

/// The copy of a segment is newer, so readers would look there first, but
/// what is known of them names the original, and that is the one that stays.
#[test]
fn a_newer_copy_that_nobody_is_known_to_need_goes_and_its_original_stays() {
    let dir = scratch();
    let checkouts = small_family(dir.path(), 2);
    let (checkout, other) = (&checkouts[0], &checkouts[1]);
    publish_edit(other, "src/own.rs", "pub fn edited_there() {}\n");
    let original = *segments_of(checkout).last().unwrap();
    let path = checkout
        .family
        .snapshot()
        .unwrap()
        .segment_path(original)
        .unwrap();
    let mut session = checkout.writer().unwrap();
    let copy = session.copy_segment(&path).unwrap();
    let _ = session
        .publish(&Publication {
            add_segments: vec![copy],
            ..Publication::default()
        })
        .unwrap();
    drop(session);

    publish_edit(checkout, "src/own.rs", "pub fn round() {}\n");
    let now = segments_of(checkout);
    assert!(now.contains(&original) && !now.contains(&copy), "{now:?}");
    assert!(is_whole(checkout, other.checkout));
    assert_answers_as_a_fresh_index(&in_another_process(other));
}

/// A checkout moves on from a content while another process publishes a
/// state that reads the very same content.
#[test]
fn a_state_published_by_another_process_at_the_same_moment_keeps_its_segments() {
    let dir = scratch();
    let checkouts = small_family(dir.path(), 2);
    let checkout = &checkouts[0];
    publish_edit(checkout, "src/own.rs", "pub fn edited_first() {}\n");
    let first = *segments_of(checkout).last().unwrap();
    let late_root = dir.path().join("late");
    std::fs::create_dir_all(&late_root).unwrap();
    let state = checkout
        .view()
        .unwrap()
        .published
        .state
        .clone()
        .with_root(&late_root);
    let late = CheckoutId::from_digest(Digest128::of(b"late"));
    refresh_edit(checkout, "src/own.rs", "pub fn edited_second() {}\n");

    let waiting = watch_writer_wait(checkout.root());
    let mut session = checkouts[1].writer().unwrap();
    let report = std::thread::scope(|scope| {
        let publishing = scope.spawn(|| checkout.publish_changes().unwrap().unwrap());
        waiting.wait();
        let written = session.write_checkout_state(late, &state).unwrap();
        let _ = session
            .publish(&Publication {
                states: vec![written],
                ..Publication::default()
            })
            .unwrap();
        drop(session);
        publishing.join().unwrap()
    });
    assert_eq!(report.retired_segments, 0, "{report:?}");
    assert!(segments_of(checkout).contains(&first));
    assert!(is_whole(checkout, late));
    assert_answers_as_a_fresh_index(checkout);
}

#[test]
fn a_unit_siblings_were_missing_counts_as_theirs_once_published() {
    let dir = scratch();
    let checkouts = small_family(dir.path(), 2);
    let checkout = &checkouts[0];
    let text = "pub fn missing_elsewhere() {}\n";
    // A sibling state that names contents no segment holds yet.
    let state = checkout.view().unwrap().state().clone();
    let mut paths = state.paths().to_vec();
    paths[0].content = ContentKey::of(text.as_bytes());
    let sibling_root = dir.path().join("missing");
    std::fs::create_dir_all(&sibling_root).unwrap();
    let missing = CheckoutState::new(Vec::new(), Digest128::of(b"missing"), paths)
        .unwrap()
        .with_root(&sibling_root);
    let id = CheckoutId::from_digest(Digest128::of(b"missing"));
    publish_state(checkout, id, &missing);
    learn_others(checkout);
    assert!(!is_whole(checkout, id));

    let (report, decodes) = counting_state_decodes(|| publish_edit(checkout, "src/own.rs", text));
    assert_eq!(decodes, 0);
    assert_eq!((report.segments, report.read_segments), recounted(checkout));
    assert!(is_whole(checkout, id), "the new segment holds it");
    publish_edit(checkout, "src/own.rs", "pub fn edited_away() {}\n");
    assert!(
        is_whole(checkout, id),
        "the sibling goes on reading the segment"
    );
}

/// A fold on behalf of an idle checkout runs after nearly every publication.
#[test]
fn looking_for_a_checkout_to_fold_reads_no_state_when_none_is_due() {
    let dir = scratch();
    let checkouts = small_family(dir.path(), 4);
    let (report, decodes) = counting_state_decodes(|| checkouts[0].fold_other().unwrap());
    assert_eq!((report.examined, decodes), (3, 0), "{report:?}");
    assert!(report.fold.is_none());

    let started = in_another_process(&checkouts[0]);
    let (report, decodes) = counting_state_decodes(|| started.fold_other().unwrap());
    assert_eq!((report.examined, decodes), (0, 0), "{report:?}");
    assert!(report.fold.is_none());
}

/// While a state of the family was not read, nobody knows which segments are
/// an idle checkout's own, but how many it reads is known.
#[test]
fn beside_an_unread_state_only_a_checkout_that_reads_many_segments_is_folded() {
    let dir = scratch();
    let checkouts = small_family(dir.path(), 3);
    let (busy, idle) = (&checkouts[0], &checkouts[1]);
    let add = |range: std::ops::Range<usize>| {
        for index in range {
            publish_edit(
                idle,
                &format!("src/added_{index}.rs"),
                &format!("pub fn added_{index}() {{ crate::shared::shared(); }}\n"),
            );
        }
    };
    add(0..COMPACT_AT + 2);
    // Another process publishes the third checkout.
    let third = in_another_process(&checkouts[2]);
    publish_edit(&third, "src/own.rs", "pub fn edited_third() {}\n");
    let (report, decodes) = counting_state_decodes(|| busy.fold_other().unwrap());
    assert_eq!((decodes, report.fold.is_none()), (0, true), "{report:?}");

    add(COMPACT_AT + 2..READ_AT + 1);
    let (report, decodes) = counting_state_decodes(|| busy.fold_other().unwrap());
    assert!(report.fold.is_some(), "{report:?}");
    assert!(report.read_segments > READ_AT, "{report:?}");
    assert_eq!(decodes, 2, "the unread state and the one that was folded");
    for other in [idle, &third] {
        assert!(is_whole(busy, other.checkout));
        assert_answers_as_a_fresh_index(&in_another_process(other));
    }
    assert_eq!(unread_by_newest_holder(busy), []);
}

/// Worktrees read mostly the same units, and what is known of a few hundred
/// of them has to stay small.
#[test]
fn equal_answers_are_kept_once() {
    let dir = scratch();
    let checkout = small_family(dir.path(), 1).remove(0);
    let state = checkout.view().unwrap().state().clone();
    let facts = &checkout.layer.facts;
    let alone = facts.bytes(checkout.family.dir());
    for index in 0..20_u32 {
        let root = dir.path().join(format!("same-{index}"));
        std::fs::create_dir_all(&root).unwrap();
        publish_state(
            &checkout,
            CheckoutId::from_digest(Digest128::of(&index.to_le_bytes())),
            &state.clone().with_root(&root),
        );
    }
    learn_others(&checkout);
    let snapshot = checkout.family.snapshot().unwrap();
    let parts = snapshot
        .manifest()
        .checkouts()
        .iter()
        .map(
            |state| match facts.get(checkout.family.dir(), state).unwrap() {
                state_facts::Fact::Reads(facts) => facts.reads.len(),
                state_facts::Fact::Unreadable => panic!("it was just published"),
            },
        )
        .collect::<Vec<_>>();
    assert_eq!(parts, vec![parts[0]; 21]);
    assert!(facts.bytes(checkout.family.dir()) < alone * 21);

    facts.keep_named(checkout.family.dir(), &aft_store::family::Manifest::empty());
    assert_eq!(facts.bytes(checkout.family.dir()), 0);
}
