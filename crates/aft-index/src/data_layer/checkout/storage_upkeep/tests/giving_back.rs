//! What a pass gives back that publications had to leave, and what it reads
//! to know it.

use super::super::super::publication_tests::{
    publish_edit, publish_state, unread_by_newest_holder,
};
use super::*;

const EVERYTHING: clean::Limits = clean::Limits {
    min_segment: 1,
    min_freed: 1,
    max_written: 1 << 30,
    source_batch: u64::MAX,
    grace: Duration::ZERO,
};

fn copy_folder(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_folder(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), &target).unwrap();
        }
    }
}

impl Store {
    /// The store as another AFT process finds it that was just started: it
    /// knows nothing of any state.
    fn restarted(&self) -> Self {
        let other = Self::new();
        copy_folder(&self.storage(), &other.storage());
        other
    }

    fn segment_bytes(&self) -> u64 {
        let snapshot = self.family().snapshot().unwrap();
        let segments = snapshot.manifest().segments();
        segments.iter().map(|entry| entry.len).sum()
    }

    /// Runs passes here, and in a copy of the store for a process that knows
    /// nothing of any state yet. That one learns every state anew and finds
    /// each unit in the newest segment that holds it, which is how segments
    /// were retired before what a state reads was kept. Nothing may be left
    /// here that leaves there.
    fn pass_gives_back_as_much_as_before(&mut self, roots: &[PathBuf]) {
        let mut before = self.restarted();
        before.upkeep.limits = self.upkeep.limits;
        for store in [&mut before, self] {
            for _ in 0..4 {
                if !store.pass(SystemTime::now(), roots).changed() {
                    break;
                }
            }
        }
        let checkout = self.bind(&roots[0]);
        assert_eq!(unread_by_newest_holder(&checkout), []);
        assert!(
            self.segment_bytes() <= before.segment_bytes(),
            "{} bytes stay, and {} did",
            self.segment_bytes(),
            before.segment_bytes()
        );
    }
}

fn edit(store: &Store, root: &Path, path: &str, text: &str) {
    publish_edit(&store.bind(root), path, text);
}

#[test]
fn a_pass_goes_on_with_the_states_the_last_one_had_no_time_for() {
    let mut store = Store::new();
    let roots = (0..6)
        .map(|index| store.indexed(&format!("checkout-{index}")))
        .collect::<Vec<_>>();
    store.layer = Arc::new(DataLayer::new(8 << 20, 2));
    let family = store.family();
    let snapshot = family.snapshot().unwrap();
    let asked = std::cell::Cell::new(0);
    let cache = Arc::new(BlockCache::new(PASS_CACHE));
    let learned = unread::Family {
        layer: &store.layer,
        dir: &store.family_dir(),
        snapshot: &snapshot,
        stop: &|| {
            asked.set(asked.get() + 1);
            asked.get() > 2
        },
    }
    .learn(&cache)
    .unwrap();
    assert!(!learned, "it was stopped");
    drop(snapshot);

    let second = store.pass(SystemTime::now(), &roots);
    assert_eq!((second.families, second.states_read), (1, 4), "{second:?}");
    let third = store.pass(SystemTime::now(), &roots);
    assert_eq!((third.families, third.states_read), (1, 0), "{third:?}");
    assert!(!third.changed());

    // One that publishes meanwhile is the only one to be read again, and not
    // even that when this process published it.
    edit(&store, &roots[0], "src/own.rs", "pub fn own() {}\n");
    assert_eq!(store.pass(SystemTime::now(), &roots).states_read, 0);
    let other = Checkout::bind(
        Arc::new(DataLayer::new(8 << 20, 2)),
        &store.family_dir(),
        super::family(),
        &roots[1],
    )
    .unwrap();
    publish_edit(&other, "src/own.rs", "pub fn own_there() {}\n");
    assert_eq!(store.pass(SystemTime::now(), &roots).states_read, 1);
}

#[test]
fn a_pass_gives_back_what_publications_beside_an_unread_state_left() {
    let mut store = Store::new();
    let roots = ["busy", "quiet"].map(|name| store.indexed(name));
    store.layer = Arc::new(DataLayer::new(8 << 20, 2));
    let busy = store.bind(&roots[0]);
    let before = store.segments().1;
    for round in 0..40 {
        let report = publish_edit(
            &busy,
            "src/other.rs",
            &format!("pub fn other_{round}() {{ crate::util::callee(); }}\n"),
        );
        assert_eq!(report.retired_segments, 0);
    }
    assert_eq!(store.segments().1, before + 40);
    store.pass_gives_back_as_much_as_before(&roots);
    assert!(store.segments().1 <= before + 1);
    let fresh = Store::new();
    let cold = fresh.bind(&roots[0]);
    cold.build().unwrap();
    assert_eq!(answers(&busy), answers(&cold));
    assert_eq!(answers(&store.bind(&roots[0])), answers(&cold));
}

/// A checkout that goes back to an earlier state gets the call graph it had
/// then copied into the store, where its siblings read the same one from an
/// older segment.
#[test]
fn a_restored_call_graph_beside_its_original_takes_no_more_room_than_before() {
    let mut store = Store::new();
    let roots = ["switching", "staying"].map(|name| store.indexed(name));
    store.upkeep.limits = EVERYTHING;
    let switching = store.bind(&roots[0]);
    let original = std::fs::read_to_string(roots[0].join("src/util.rs")).unwrap();
    let back = answers(&switching);
    write(
        &roots[0],
        "src/util.rs",
        "pub fn callee() {}\npub fn on_the_branch() { callee(); }\n",
    );
    switching.build().unwrap();
    store.pass(SystemTime::now(), &roots);

    write(&roots[0], "src/util.rs", &original);
    switching.rescan().unwrap();
    let restored = switching.refresh_callgraph().unwrap().unwrap();
    assert!(restored.published && !restored.cold_build, "{restored:?}");
    store.pass_gives_back_as_much_as_before(&roots);
    for root in &roots {
        assert_eq!(answers(&store.bind(root)), back);
    }
    let settled = store.pass(SystemTime::now(), &roots);
    assert_eq!((settled.changed(), settled.states_read), (false, 0));
}

/// Both copies of a segment have a reader. The reader of the older one moves
/// to the newer one, after its state was read again, and only then does the
/// older one go.
#[test]
fn a_pass_moves_readers_to_a_newer_copy_that_stays() {
    let mut store = Store::new();
    let roots = ["moving", "first"].map(|name| store.indexed(name));
    let (moving, first) = (store.bind(&roots[0]), store.bind(&roots[1]));
    let snapshot = store.family().snapshot().unwrap();
    let originals = snapshot
        .manifest()
        .segments()
        .iter()
        .map(|entry| (entry.id, snapshot.segment_path(entry.id).unwrap()))
        .collect::<Vec<_>>();
    let family = store.family();
    let mut session = family.try_write().unwrap().unwrap();
    let copies = originals
        .iter()
        .map(|(_, path)| session.copy_segment(path).unwrap())
        .collect();
    let _ = session
        .publish(&Publication {
            add_segments: copies,
            ..Publication::default()
        })
        .unwrap();
    drop((session, snapshot));
    // This checkout publishes now and finds its units in the copies.
    publish_edit(&first, "notes.txt", "another note\n");
    let doubled = store.segment_bytes();

    let before = answers(&moving);
    let report = store.pass(SystemTime::now(), &roots);
    assert_eq!(report.states_read, 1, "{report:?}");
    assert!(store.segment_bytes() < doubled * 2 / 3);
    let named = store.family().snapshot().unwrap();
    for (id, _) in &originals {
        assert!(named.manifest().segment(*id).is_none());
    }
    assert_eq!(unread_by_newest_holder(&moving), []);
    assert_eq!(answers(&store.bind(&roots[0])), before);
}

/// The cleaner works by what is known of the states, and carries that over to
/// the segment it writes.
#[test]
fn after_a_cleaning_the_states_need_not_be_read_again() {
    let mut store = Store::new();
    store.upkeep.limits = EVERYTHING;
    let roots = ["left", "right"].map(|name| store.indexed(name));
    for name in ["src/other.rs", "src/more.rs", "src/util.rs"] {
        for root in &roots {
            edit(
                &store,
                root,
                name,
                "pub fn callee() {}\npub fn newer() {}\n",
            );
        }
    }
    let left = store.bind(&roots[0]);
    let before = answers(&left);
    let report = store.pass(SystemTime::now(), &roots);
    assert!(report.cleaned > 0, "{report:?}");
    assert_eq!(report.states_read, 0, "{report:?}");
    let again = store.pass(SystemTime::now(), &roots);
    assert_eq!((again.states_read, again.cleaned), (0, 0), "{again:?}");

    // What was carried over names the right units: the other checkout moves
    // on, and nothing this one reads goes with it.
    edit(&store, &roots[1], "src/lib.rs", "pub fn alone() {}\n");
    assert_eq!(unread_by_newest_holder(&left), []);
    assert_eq!(answers(&store.bind(&roots[0])), before);
    let mut restarted = store.restarted();
    restarted.upkeep.limits = EVERYTHING;
    restarted.pass(SystemTime::now(), &roots);
    assert_eq!(answers(&restarted.bind(&roots[0])), before);
}

#[test]
fn a_state_with_missing_units_keeps_the_segment_that_brings_them() {
    let mut store = Store::new();
    let roots = ["busy", "damaged"].map(|name| store.project(name));
    let busy = store.bind(&roots[0]);
    busy.build().unwrap();
    let text = "pub fn came_later() {}\n";
    let state = busy.view().unwrap().state().clone();
    let mut paths = state.paths().to_vec();
    let position = state.position(b"src/other.rs").unwrap();
    paths[position].content = ContentKey::of(text.as_bytes());
    let missing = CheckoutState::new(Vec::new(), Digest128::of(b""), paths)
        .unwrap()
        .with_root(&roots[1]);
    publish_state(&busy, checkout_id(&roots[1]), &missing);
    assert_eq!(store.pass(SystemTime::now(), &roots).states_read, 1);

    publish_edit(&busy, "src/other.rs", text);
    let brought = {
        let snapshot = store.family().snapshot().unwrap();
        snapshot.manifest().segments().last().unwrap().id
    };
    publish_edit(&busy, "src/other.rs", "pub fn moved_on() {}\n");
    let report = store.pass(SystemTime::now(), &roots);
    assert_eq!(report.states_read, 1, "its answer names the segment now");
    let snapshot = store.family().snapshot().unwrap();
    assert!(snapshot.manifest().segment(brought).is_some());
    assert_eq!(store.pass(SystemTime::now(), &roots).states_read, 0);
}

/// Publications leave segments with vectors to the passes, which keep what a
/// published state or a change not published yet needs.
#[test]
fn a_pass_gives_back_vectors_only_when_no_state_and_no_change_needs_them() {
    use crate::data_layer::vectors::{set_clock_for_test, FillBudget, Producer, VectorPlane};
    use aft_store::vector::ModelIdentity;

    struct Clock;
    impl Drop for Clock {
        fn drop(&mut self) {
            set_clock_for_test(None);
        }
    }

    let mut store = Store::new();
    let roots = ["editing", "other"].map(|name| store.indexed(name));
    let checkout = Arc::new(store.bind(&roots[0]));
    let producer = Producer::for_stored_model(ModelIdentity {
        name: "model".into(),
        revision: "1".into(),
        dimensions: 2,
        normalized: false,
        text_template: 1,
        chunk_template: 2,
    });
    let plane = VectorPlane::new(Arc::clone(&checkout), producer, 100);
    let fill = || {
        plane
            .fill(
                &mut |texts| Ok(vec![vec![1.0, 0.0]; texts.len()]),
                FillBudget::default(),
                &mut |_| {},
            )
            .unwrap()
    };
    let vectors = |store: &Store| {
        let snapshot = store.family().snapshot().unwrap();
        let cache = Arc::new(BlockCache::new(1 << 20));
        let segments = family_units::OpenSegments::of(&snapshot, &cache).unwrap();
        (0..segments.entries.len())
            .filter(|place| segments.has_vectors(*place))
            .map(|place| segments.entries[place].id)
            .collect::<Vec<_>>()
    };
    fill();
    let first = vectors(&store);
    assert_eq!(first.len(), 1);
    // An edit that is embedded before it is published.
    write(
        &roots[0],
        "src/other.rs",
        "pub fn other() -> usize {\n    7 * 6\n}\n",
    );
    checkout.record_paths(&[b"src/other.rs".to_vec()]).unwrap();
    checkout.refresh_callgraph().unwrap();
    fill();
    let both = vectors(&store);
    assert_eq!(both.len(), 2);

    let hour = 60 * 60 * 1000;
    let _clock = Clock;
    set_clock_for_test(Some(crate::data_layer::vectors::unix_ms() + hour));
    let held = store.pass(SystemTime::now(), &roots);
    assert_eq!(vectors(&store), both, "{held:?}");

    // Nobody is known to read the edit's vectors after this, so the pass
    // looks them up for the other checkout too before it removes them.
    publish_edit(
        &checkout,
        "src/other.rs",
        "pub fn other() -> usize {\n    9 * 9\n}\n",
    );
    assert_eq!(vectors(&store), both, "a publication leaves vectors");
    store.pass(SystemTime::now(), &roots);
    assert_eq!(vectors(&store), first, "nobody needs the edit's any more");
    let settled = store.pass(SystemTime::now(), &roots);
    assert_eq!((settled.changed(), settled.states_read), (false, 0));
}

/// A segment whose list of units is damaged opens like any other. Nobody can
/// say then what the checkouts read, so a pass takes nothing away, and the
/// next one does not read every state again only to find out the same.
#[test]
fn a_family_with_a_damaged_list_of_units_keeps_everything_and_is_left_alone() {
    let mut store = Store::new();
    let roots = ["one", "two"].map(|name| store.indexed(name));
    edit(&store, &roots[0], "src/other.rs", "pub fn other_now() {}\n");
    store.layer = Arc::new(DataLayer::new(8 << 20, 2));
    let snapshot = store.family().snapshot().unwrap();
    let first = snapshot.manifest().segments()[0].id;
    let path = snapshot.segment_path(first).unwrap();
    let (list, bytes) = {
        let cache = Arc::new(BlockCache::new(1 << 20));
        let segment = snapshot
            .open_segment(first, &known_sections(), cache)
            .unwrap();
        let section = segment
            .section(aft_store::segment::SectionId::new(
                aft_store::text::KNOWN[0].kind,
                aft_store::segment::KeySpace::new(0),
            ))
            .unwrap();
        let len = segment.info(section).len;
        (
            segment.read_range(section, 0..len).unwrap(),
            std::fs::read(&path).unwrap(),
        )
    };
    drop(snapshot);
    let at = bytes
        .windows(list.len())
        .position(|window| window == list.as_slice())
        .expect("the list is stored as it is");
    let mut damaged = bytes.clone();
    damaged[at + list.len() / 2] ^= 0x40;
    std::fs::write(&path, &damaged).unwrap();

    let before = store.segments();
    let generation = store.family().newest_generation().unwrap();
    let report = store.pass(SystemTime::now(), &roots);
    assert!(!report.changed(), "{report:?}");
    let report = store.pass(SystemTime::now(), &roots);
    assert_eq!((report.changed(), report.states_read), (false, 0));
    assert_eq!(store.segments(), before);
    assert_eq!(store.family().newest_generation().unwrap(), generation);

    // Repaired, and a day later, it is looked after again.
    std::fs::write(&path, &bytes).unwrap();
    store.layer = Arc::new(DataLayer::new(8 << 20, 2));
    let report = store.pass(SystemTime::now() + DAY + Duration::from_secs(1), &roots);
    assert_eq!(report.states_read, 2, "{report:?}");
}
