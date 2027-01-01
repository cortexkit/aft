use super::*;
use crate::data_layer::checkout::cold_build_probe;
use crate::data_layer::checkout::composed_checks::{callers_of, candidates_for, family, write};
use std::cell::Cell;
use std::rc::Rc;

type Meanwhile = Box<dyn FnOnce(&Checkout)>;

thread_local! {
    static BEFORE_TAKE_OVER: Cell<Option<Meanwhile>> = const { Cell::new(None) };
}

/// Runs what a test set for the moment between the comparison and the
/// publication of the other checkout's state.
pub(super) fn before_take_over(checkout: &Checkout) {
    if let Some(meanwhile) = BEFORE_TAKE_OVER.take() {
        meanwhile(checkout);
    }
}

/// Checkouts of one repository in one store.
struct Repository {
    layer: Arc<DataLayer>,
    store: tempfile::TempDir,
}

struct Folder {
    dir: tempfile::TempDir,
    checkout: Checkout,
}

/// Twelve files that call one another. `variant` changes four of them, one
/// of which every other file calls, and adds one.
fn tree(variant: &str) -> BTreeMap<String, String> {
    let mut files = BTreeMap::from([
        (
            "util.ts".to_string(),
            format!("export function util() {{}}\nexport function {variant}() {{}}\n"),
        ),
        ("notes.txt".to_string(), "the same everywhere\n".to_string()),
        (
            format!("{variant}.ts"),
            format!("import {{ {variant} }} from './util';\nexport function only_{variant}() {{ {variant}(); }}\n"),
        ),
    ]);
    for index in 0..10 {
        let calls = if index < 3 { variant } else { "util" };
        files.insert(
            format!("f{index}.ts"),
            format!("import {{ {calls} }} from './util';\nexport function f{index}() {{ {calls}(); }}\n"),
        );
    }
    files
}

impl Repository {
    fn new() -> Self {
        Self {
            layer: Arc::new(DataLayer::new(8 << 20, 2)),
            store: tempfile::tempdir().unwrap(),
        }
    }

    fn bind(&self, root: &Path) -> Checkout {
        Checkout::bind(Arc::clone(&self.layer), self.store.path(), family(), root).unwrap()
    }

    fn folder(&self, files: &BTreeMap<String, String>) -> Folder {
        let dir = tempfile::tempdir().unwrap();
        for (path, text) in files {
            write(dir.path(), path, text);
        }
        let checkout = self.bind(dir.path());
        Folder { dir, checkout }
    }

    fn built(&self, files: &BTreeMap<String, String>) -> Folder {
        let folder = self.folder(files);
        folder.checkout.build().unwrap();
        folder
    }
}

impl Folder {
    /// Makes the folder hold exactly `files`, as a branch switch does.
    fn switch(&self, files: &BTreeMap<String, String>) {
        for entry in std::fs::read_dir(self.dir.path()).unwrap() {
            std::fs::remove_file(entry.unwrap().path()).unwrap();
        }
        for (path, text) in files {
            write(self.dir.path(), path, text);
        }
        self.checkout.rescan().unwrap();
    }

    /// A refresh that gives up once it has begun to work on its files.
    fn refresh_giving_up(&self) -> UpdateStats {
        let guard = RefreshMemory::simulated(1, |files, _| Some(if files > 0 { 2 } else { 0 }));
        self.checkout
            .refresh_callgraph_with(&guard)
            .unwrap()
            .unwrap()
    }

    fn whole_builds(&self) -> usize {
        source_work_for_test(self.dir.path()).cold_builds
    }

    fn assert_equals_a_whole_build(&self, checkout: &Checkout) {
        let store = tempfile::tempdir().unwrap();
        let layer = Arc::new(DataLayer::new(8 << 20, 2));
        let cold = Checkout::bind(layer, store.path(), family(), self.dir.path()).unwrap();
        cold.build().unwrap();
        assert_eq!(checkout.changed_paths(), 0, "everything is published");
        assert_eq!(graph(checkout), graph(&cold));
        let (ours, theirs) = (checkout.view().unwrap(), cold.view().unwrap());
        for pattern in ["util", "beta", "only_", "the same"] {
            assert_eq!(
                candidates_for(&ours, pattern),
                candidates_for(&theirs, pattern),
                "{pattern}"
            );
        }
        assert_eq!(
            callers_of(&ours, "util.ts", "util"),
            callers_of(&theirs, "util.ts", "util")
        );
    }
}

/// Every published file with the graph its publication holds for it.
pub(in crate::data_layer::checkout) fn graph(
    checkout: &Checkout,
) -> Vec<(Vec<u8>, ContentKey, Option<Digest128>, Option<String>)> {
    let view = checkout.view().unwrap();
    let published = &view.published;
    let paths = published.state.paths().iter().enumerate();
    paths
        .map(|(index, record)| {
            let file = std::str::from_utf8(&record.path).unwrap();
            (
                record.path.to_vec(),
                record.content,
                published.state.fragment(index),
                published.graph.fragment_digest(file).unwrap(),
            )
        })
        .collect()
}

/// The result is a whole build's: right after the start, after an edit that
/// the same engine resolves, and after one that a restarted AFT resolves.
#[test]
fn a_refresh_that_gives_up_starts_from_a_checkout_that_published_its_files() {
    let repository = Repository::new();
    let main = repository.built(&tree("alpha"));
    let _other = repository.built(&tree("beta"));
    let mut files = tree("beta");
    files.insert(
        "f9.ts".to_string(),
        "import { beta } from './util';\nexport function f9() { beta(); }\n".to_string(),
    );
    main.switch(&files);
    let before = main.whole_builds();

    let stats = main.refresh_giving_up();

    assert_eq!(
        (stats.cold_build, stats.published, stats.changed_paths),
        (false, true, 1),
        "one file differs from the other checkout: {stats:?}"
    );
    assert_eq!(main.whole_builds(), before);
    assert!(callers_of(&main.checkout.view().unwrap(), "util.ts", "beta").contains("f9"));
    main.assert_equals_a_whole_build(&main.checkout);

    let edit = |checkout: &Checkout, name: &str| {
        write(
            main.dir.path(),
            "f8.ts",
            &format!("import {{ beta }} from './util';\nexport function {name}() {{ beta(); }}\n"),
        );
        checkout.rescan().unwrap();
        checkout.refresh_callgraph().unwrap().unwrap();
        checkout.publish_changes().unwrap().unwrap();
        main.assert_equals_a_whole_build(checkout);
    };
    edit(&main.checkout, "warm");
    edit(&repository.bind(main.dir.path()), "restarted");
}

/// The refresh that gave up started six files away. Four away is no better
/// bet, three is.
#[test]
fn only_a_checkout_at_most_half_as_far_away_is_taken_over() {
    for (away, taken) in [(4, false), (3, true)] {
        let repository = Repository::new();
        let main = repository.built(&tree("alpha"));
        let mut other = tree("beta");
        for index in 5..5 + away {
            other.insert(
                format!("f{index}.ts"),
                format!("export function away{index}() {{}}\n"),
            );
        }
        let _other = repository.built(&other);
        main.switch(&tree("beta"));
        assert_eq!(main.checkout.changed_paths(), 6);

        let stats = main.refresh_giving_up();

        assert_eq!(stats.cold_build, !taken, "{away} away: {stats:?}");
        main.assert_equals_a_whole_build(&main.checkout);
    }
}

/// There is one start from another checkout, then a whole build, and the
/// copy of the previous graph kept for a switch back is still the one this
/// checkout itself had.
#[test]
fn a_refresh_that_gives_up_again_builds_everything_once() {
    let repository = Repository::new();
    let main = repository.built(&tree("alpha"));
    let own = graph(&main.checkout);
    let _other = repository.built(&{
        let mut files = tree("beta");
        files.insert(
            "f9.ts".to_string(),
            "export function away() {}\n".to_string(),
        );
        files
    });
    main.switch(&tree("beta"));
    let before = main.whole_builds();
    cold_build_probe::install(
        Arc::new(super::super::build_admission::ColdBuildAdmission::new(1)),
        true,
        || {},
        || {},
    );

    let stats = main.checkout.refresh_callgraph().unwrap().unwrap();

    assert!(stats.cold_build && stats.published, "{stats:?}");
    assert_eq!(main.whole_builds(), before + 1);
    assert_eq!(main.checkout.refresh_counts().guard_fallbacks, 2);
    main.assert_equals_a_whole_build(&main.checkout);

    main.switch(&tree("alpha"));
    let back = main.checkout.refresh_callgraph().unwrap().unwrap();
    assert_eq!(
        (back.cold_build, back.changed_paths),
        (false, 0),
        "{back:?}"
    );
    assert_eq!(graph(&main.checkout), own);
}

#[test]
fn a_switch_there_and_back_builds_nothing_when_another_checkout_has_the_branch() {
    let repository = Repository::new();
    let main = repository.built(&tree("alpha"));
    let other = repository.built(&tree("beta"));
    let (own, before) = (graph(&main.checkout), main.whole_builds());

    main.switch(&tree("beta"));
    let there = main.refresh_giving_up();
    assert_eq!((there.cold_build, there.changed_paths), (false, 0));
    assert_eq!(graph(&main.checkout), graph(&other.checkout));

    main.switch(&tree("alpha"));
    let back = main.checkout.refresh_callgraph().unwrap().unwrap();
    assert_eq!((back.cold_build, back.changed_paths), (false, 0));
    assert!(back.published);
    assert_eq!(graph(&main.checkout), own);
    assert_eq!(main.whole_builds(), before);
}

/// The other checkout moves on, or its folder goes and it is retired, after
/// it was compared. What its old state names may then leave the store.
#[test]
fn a_checkout_that_changes_during_the_comparison_is_not_taken_over() {
    for retired in [false, true] {
        let repository = Repository::new();
        let main = repository.built(&tree("alpha"));
        let other = repository.built(&tree("beta"));
        main.switch(&tree("beta"));
        let before = main.whole_builds();
        BEFORE_TAKE_OVER.set(Some(Box::new(move |main| {
            if retired {
                let mut writer = main.family.try_write().unwrap().unwrap();
                let _ = writer
                    .publish(&Publication {
                        retire_checkouts: vec![other.checkout.checkout],
                        ..Publication::default()
                    })
                    .unwrap();
                writer.reclaim().unwrap();
            } else {
                other.switch(&tree("gamma"));
                other.checkout.build().unwrap();
            }
        })));

        let stats = main.refresh_giving_up();

        assert!(stats.cold_build, "retired={retired}: {stats:?}");
        assert_eq!(main.whole_builds(), before + 1);
        main.assert_equals_a_whole_build(&main.checkout);
    }
}

/// Publishes one more file in `other` each time a state of it is about to be
/// taken over, `times` times.
fn publish_before_take_over(other: &Rc<Folder>, times: usize) {
    if times == 0 {
        return;
    }
    let other = Rc::clone(other);
    BEFORE_TAKE_OVER.set(Some(Box::new(move |_| {
        let name = format!("later{times}.ts");
        write(other.dir.path(), &name, "export function later() {}\n");
        other.checkout.record_paths(&[name.into_bytes()]).unwrap();
        other.checkout.refresh_callgraph().unwrap().unwrap();
        other.checkout.publish_changes().unwrap().unwrap();
        publish_before_take_over(&other, times - 1);
    })));
}

/// A checkout that is being edited publishes while a new worktree scans its
/// files. Its new state is taken over instead, a few times, and only then is
/// everything built.
#[test]
fn a_sibling_that_publishes_during_the_scan_is_taken_over_as_it_is_then() {
    for (publishes, taken) in [(1, Some(1)), (TRIES - 1, Some(TRIES - 1)), (TRIES, None)] {
        let repository = Repository::new();
        let sibling = Rc::new(repository.built(&tree("alpha")));
        let worktree = repository.folder(&tree("alpha"));
        // `taken` files of the sibling are not in the worktree.
        publish_before_take_over(&sibling, publishes);

        let report = worktree.checkout.build().unwrap();

        BEFORE_TAKE_OVER.take();
        assert_eq!(
            report.started_from_sibling, taken,
            "{publishes}: {report:?}"
        );
        assert_eq!(worktree.whole_builds(), usize::from(taken.is_none()));
        worktree.assert_equals_a_whole_build(&worktree.checkout);
    }
}

#[test]
fn a_refresh_that_gives_up_follows_a_checkout_that_publishes_meanwhile() {
    let repository = Repository::new();
    let main = repository.built(&tree("alpha"));
    let other = Rc::new(repository.built(&tree("beta")));
    main.switch(&tree("beta"));
    publish_before_take_over(&other, 1);

    let stats = main.refresh_giving_up();

    assert_eq!((stats.cold_build, stats.changed_paths), (false, 1));
    main.assert_equals_a_whole_build(&main.checkout);
}

/// Another process published this checkout meanwhile: its publication is
/// served, not replaced by an older state.
#[test]
fn a_checkout_published_by_another_process_meanwhile_serves_that() {
    let repository = Repository::new();
    let main = repository.built(&tree("alpha"));
    let _other = repository.built(&tree("beta"));
    main.switch(&tree("beta"));
    let before = main.whole_builds();
    let elsewhere = repository.bind(main.dir.path());
    BEFORE_TAKE_OVER.set(Some(Box::new(move |_| {
        elsewhere.build().unwrap();
    })));

    main.refresh_giving_up();

    assert_eq!(
        main.whole_builds(),
        before + 1,
        "only the other process built"
    );
    main.assert_equals_a_whole_build(&main.checkout);
}

#[test]
fn an_edit_recorded_during_the_comparison_stays() {
    let repository = Repository::new();
    let main = repository.built(&tree("alpha"));
    let _other = repository.built(&tree("beta"));
    main.switch(&tree("beta"));
    BEFORE_TAKE_OVER.set(Some(Box::new(|main| {
        write(
            main.root(),
            "late.ts",
            "import { beta } from './util';\nexport function late() { beta(); }\n",
        );
        main.record_paths(&[b"late.ts".to_vec()]).unwrap();
    })));

    let stats = main.refresh_giving_up();

    assert_eq!((stats.cold_build, stats.changed_paths), (false, 1));
    let view = main.checkout.view().unwrap();
    assert!(callers_of(&view, "util.ts", "beta").contains("late"));
    main.assert_equals_a_whole_build(&main.checkout);
}

#[test]
fn a_damaged_checkout_leads_to_a_whole_build() {
    let repository = Repository::new();
    let main = repository.built(&tree("alpha"));
    let segments = |checkout: &Checkout| {
        let snapshot = checkout.family.snapshot().unwrap();
        let entries = snapshot.manifest().segments().iter();
        entries.map(|entry| entry.id).collect::<BTreeSet<_>>()
    };
    let own = segments(&main.checkout);
    let other = repository.built(&tree("beta"));
    let theirs = segments(&other.checkout);
    let added = theirs.difference(&own).copied().collect::<Vec<_>>();
    assert!(!added.is_empty());
    let snapshot = other.checkout.family.snapshot().unwrap();
    for id in added {
        let cache = Arc::new(BlockCache::new(1 << 20));
        let segment = snapshot
            .open_shared_segment(id, &known_sections(), &cache)
            .unwrap();
        // The section that holds the encoded fragments. The file and its
        // tables stay readable, so only reading a fragment finds the damage.
        let (handle, info) = segment
            .sections()
            .find(|(_, info)| info.id.kind.get() == 0x0301)
            .unwrap();
        let mut fragment = [0; 48];
        segment.read(handle, info.len / 2, &mut fragment).unwrap();
        let path = segment.path().to_path_buf();
        drop(segment);
        let mut bytes = std::fs::read(&path).unwrap();
        let at = bytes
            .windows(fragment.len())
            .position(|window| window == fragment)
            .expect("a section is stored as it is read");
        bytes[at] ^= 0xff;
        std::fs::write(&path, bytes).unwrap();
    }
    drop(snapshot);
    drop(other.checkout);
    // A new AFT, which has none of the damaged file's blocks in memory.
    let layer = Arc::new(DataLayer::new(8 << 20, 2));
    let Folder { dir, checkout } = main;
    drop(checkout);
    let main = Folder {
        checkout: Checkout::bind(layer, repository.store.path(), family(), dir.path()).unwrap(),
        dir,
    };
    main.switch(&tree("beta"));
    let before = main.whole_builds();

    let stats = main.refresh_giving_up();

    assert!(stats.cold_build, "{stats:?}");
    assert_eq!(main.whole_builds(), before + 1);
    assert!(main.checkout.last_failure().is_none());
    main.assert_equals_a_whole_build(&main.checkout);
}

/// A new worktree that only workers use publishes the state it started from
/// and leaves its own changed files pending. It holds the wanted files, but
/// not their graph.
#[test]
fn a_worktree_whose_files_still_wait_counts_as_the_state_it_published() {
    let repository = Repository::new();
    let main = repository.built(&tree("alpha"));
    let mut files = tree("alpha");
    files.insert(
        "f1.ts".to_string(),
        "export function moved() {}\n".to_string(),
    );
    files.insert(
        "f2.ts".to_string(),
        "export function moved() {}\n".to_string(),
    );
    let worker = repository.folder(&files);
    worker.checkout.set_only_workers(true);
    worker.checkout.build().unwrap();
    assert_eq!(worker.checkout.changed_paths(), 2, "they wait for a reader");
    main.switch(&files);

    let stats = main.refresh_giving_up();

    assert!(stats.cold_build, "{stats:?}");
    main.assert_equals_a_whole_build(&main.checkout);
}

/// Whom a new method reaches is found by the rows and keys the other checkout
/// published, in the engine that took them over and in a restarted one.
#[test]
fn methods_added_after_starting_from_a_sibling_reach_what_a_whole_build_says() {
    let repository = Repository::new();
    let with_methods = |variant: &str| {
        let mut files = tree(variant);
        for (path, text) in [
            ("port.ts", "export class Port {}\n"),
            (
                "kid.ts",
                "import { Port } from './port';\nexport class Kid implements Port { get() {} }\n",
            ),
            ("read.ts", "export function read(x) { x.get(); x.put(); }\n"),
        ] {
            files.insert(path.to_string(), text.to_string());
        }
        files
    };
    let main = repository.built(&with_methods("alpha"));
    let _other = repository.built(&with_methods("beta"));
    main.switch(&with_methods("beta"));
    let stats = main.refresh_giving_up();
    assert!(!stats.cold_build && stats.published, "{stats:?}");
    main.assert_equals_a_whole_build(&main.checkout);

    let edit = |checkout: &Checkout, path: &str, text: &str, reaches: bool| {
        write(main.dir.path(), path, text);
        checkout.rescan().unwrap();
        let stats = checkout.refresh_callgraph().unwrap().unwrap();
        assert!(!stats.cold_build, "{path}: {stats:?}");
        assert_eq!(
            stats.touched.contains("read.ts"),
            reaches,
            "{path}: {stats:?}"
        );
        checkout.publish_changes().unwrap().unwrap();
        main.assert_equals_a_whole_build(checkout);
    };
    let edits = |checkout: &Checkout, base: &str, put: &str| {
        let get = format!("export class More {{ get() {{}} {put} }}\n");
        edit(checkout, "more.ts", &get, !put.is_empty());
        edit(checkout, "port.ts", base, true);
    };
    edits(&main.checkout, "export interface Port {}\n", "");
    edits(
        &repository.bind(main.dir.path()),
        "export class Port {}\n",
        "put() {}",
    );
}

/// States of `count` checkouts that exist only in the store. The one at
/// `index` differs from `files` in `index * step` of its files.
fn stored_states(
    repository: &Repository,
    base: &Folder,
    count: usize,
    step: usize,
) -> Vec<StateRef> {
    use crate::data_layer::checkout::publication_tests::publish_state;
    let state = base.checkout.view().unwrap().state().clone();
    let version = state.graph_extractor().unwrap().to_string();
    let fragments = (0..state.paths().len())
        .map(|position| state.fragment(position))
        .collect::<Vec<_>>();
    (0..count)
        .map(|index| {
            let mut paths = state.paths().to_vec();
            for record in paths.iter_mut().take(index * step) {
                record.content = ContentKey::of(format!("{index} changed").as_bytes());
            }
            let root = repository.store.path().join(format!("root-{index}"));
            std::fs::create_dir_all(&root).unwrap();
            let changed = CheckoutState::new(Vec::new(), state.conversion, paths)
                .unwrap()
                .with_root(&root)
                .with_fragments_for(fragments.clone(), &version)
                .unwrap();
            let id = CheckoutId::from_digest(Digest128::of(root.as_os_str().as_encoded_bytes()));
            publish_state(&base.checkout, id, &changed);
            let snapshot = base.checkout.family.snapshot().unwrap();
            *snapshot.manifest().checkout(id).unwrap()
        })
        .collect()
}

/// A tree of more files than may differ for a state to count as close.
fn wide_tree() -> BTreeMap<String, String> {
    (0..4 * CLOSE)
        .map(|index| (format!("notes/{index}.txt"), format!("note {index}\n")))
        .chain([(
            "main.ts".to_string(),
            "export function main() {}\n".to_string(),
        )])
        .collect()
}

impl Repository {
    /// The checkout `folder` as an AFT that was just started binds it.
    fn restarted(&self, folder: &Folder) -> Checkout {
        let layer = Arc::new(DataLayer::new(8 << 20, 2));
        Checkout::bind(layer, self.store.path(), family(), folder.dir.path()).unwrap()
    }
}

fn published_at(checkout: &Checkout, state: &StateRef, seconds: u64) {
    let file = checkout.family.dir().join(format!(
        "checkouts/{}/STATE-{}",
        state.checkout, state.number
    ));
    std::fs::File::options()
        .write(true)
        .open(file)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(seconds))
        .unwrap();
}

fn look(checkout: &Checkout, now: &CheckoutState) -> (Option<Sibling>, usize) {
    use crate::data_layer::checkout::publication_tests::counting_state_decodes;
    let snapshot = checkout.family.snapshot().unwrap();
    counting_state_decodes(|| {
        Search::new(checkout, &snapshot)
            .closest(now, usize::MAX - 1)
            .unwrap()
    })
}

#[test]
fn a_search_among_many_unknown_states_looks_at_eight_and_starts_with_the_newest() {
    let repository = Repository::new();
    let base = repository.built(&wide_tree());
    let now = base.checkout.view().unwrap().state().clone();
    // Each differs in more files than the one before, and all but the first
    // in too many to be close.
    let states = stored_states(&repository, &base, 12, CLOSE / 4 + 1);
    let checkout = repository.restarted(&base);
    for (index, state) in states.iter().enumerate() {
        published_at(&checkout, state, 1_000_000 + index as u64);
    }
    let (found, looks) = look(&checkout, &now);
    assert_eq!(looks, LOOKS);
    assert_eq!(
        found.unwrap().published_as,
        states[4],
        "the closest of the eight published last"
    );

    // The closest one of all was published last now, and ends the search.
    published_at(&checkout, &states[0], 2_000_000);
    let (found, looks) = look(&checkout, &now);
    assert_eq!((looks, found.unwrap().published_as), (1, states[0]));
}

#[test]
fn a_search_among_known_states_reads_the_closest_one_first() {
    let repository = Repository::new();
    let base = repository.built(&wide_tree());
    let now = base.checkout.view().unwrap().state().clone();
    let states = stored_states(&repository, &base, 20, 12);
    let checkout = repository.restarted(&base);
    for (index, state) in states.iter().enumerate() {
        published_at(&checkout, state, 1_000_000 + index as u64);
    }
    checkout
        .fill_others(&checkout.family.snapshot().unwrap(), checkout.checkout)
        .unwrap();
    let (found, looks) = look(&checkout, &now);
    assert_eq!((looks, found.unwrap().published_as), (1, states[0]));

    // A state without a usable call graph isn't even read.
    let without = states
        .iter()
        .map(|state| {
            let snapshot = checkout.family.snapshot().unwrap();
            let stored = snapshot.checkout_state(state.checkout).unwrap().unwrap();
            let text = CheckoutState::new(Vec::new(), stored.conversion, stored.paths().to_vec())
                .unwrap()
                .with_root(stored.root().unwrap());
            (state.checkout, text)
        })
        .collect::<Vec<_>>();
    for (id, text) in without {
        crate::data_layer::checkout::publication_tests::publish_state(&checkout, id, &text);
    }
    checkout
        .fill_others(&checkout.family.snapshot().unwrap(), checkout.checkout)
        .unwrap();
    let (found, looks) = look(&checkout, &now);
    assert!(found.is_none());
    assert_eq!(looks, 0);
}

/// A new worktree of a family with many others, in a process that knows none
/// of them yet.
#[test]
fn a_new_worktree_reads_at_most_eight_states_and_answers_as_a_whole_build() {
    use crate::data_layer::checkout::publication_tests::counting_state_decodes;
    let repository = Repository::new();
    let base = repository.built(&tree("alpha"));
    stored_states(&repository, &base, 20, 0);
    let mut files = tree("alpha");
    files.insert("f9.ts".into(), "export function f9() {}\n".into());
    let new = repository.folder(&files);
    let checkout = repository.restarted(&new);
    let (built, decodes) = counting_state_decodes(|| checkout.build().unwrap());
    assert_eq!(built.started_from_sibling, Some(1), "{built:?}");
    assert!(decodes <= LOOKS, "{decodes} states");
    assert_eq!(new.whole_builds(), 0);
    new.assert_equals_a_whole_build(&checkout);

    // Its own state is known from then on, as it published it itself.
    let snapshot = checkout.family.snapshot().unwrap();
    let own = snapshot.manifest().checkout(checkout.checkout).unwrap();
    assert!(checkout
        .layer
        .facts
        .get(checkout.family.dir(), own)
        .is_some());
}
