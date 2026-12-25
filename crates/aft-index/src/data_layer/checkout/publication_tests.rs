//! Publication holder equivalence and an opt-in, real-source scaling probe.

use super::*;
use std::cell::{Cell, RefCell};
use std::sync::{mpsc, Mutex};
use std::time::Duration;

thread_local! {
    static STATE_DECODES: Cell<usize> = const { Cell::new(0) };
    static PUBLISHED_OPENS: Cell<usize> = const { Cell::new(0) };
    static REUSE: Cell<bool> = const { Cell::new(true) };
    static HOLDER_PROBES: Cell<usize> = const { Cell::new(0) };
    static TIMINGS: RefCell<Option<Vec<(&'static str, f64, f64)>>> = const { RefCell::new(None) };
    static DELTA_COMMIT_GATE: Cell<Option<DeltaCommitGate>> = const { Cell::new(None) };
    static ADOPTION_VIEW: Cell<Option<mpsc::Sender<CheckoutView>>> = const { Cell::new(None) };
}

pub(super) fn observe_adoption_view(checkout: &Checkout) {
    if let Some(sender) = ADOPTION_VIEW.take() {
        sender
            .send(checkout.view().expect("adoption installed a publication"))
            .unwrap();
    }
}

/// Counts each other checkout's state a publication, build or fold reads.
pub(super) fn note_state_decode() {
    STATE_DECODES.with(|count| count.set(count.get() + 1));
}

/// What `run` returned, and how many states of other checkouts it read.
fn counting_state_decodes<T>(run: impl FnOnce() -> T) -> (T, usize) {
    STATE_DECODES.with(|count| count.set(0));
    let result = run();
    (result, STATE_DECODES.with(Cell::get))
}

/// Counts each publication opened from the store.
pub(super) fn note_published_open() {
    PUBLISHED_OPENS.with(|count| count.set(count.get() + 1));
}

/// What `run` returned, and how many publications it opened.
pub(in crate::data_layer) fn counting_published_opens<T>(run: impl FnOnce() -> T) -> (T, usize) {
    PUBLISHED_OPENS.with(|count| count.set(0));
    let result = run();
    (result, PUBLISHED_OPENS.with(Cell::get))
}

struct DeltaCommitGate {
    reached: mpsc::Sender<()>,
    resume: mpsc::Receiver<()>,
}

pub(in crate::data_layer) fn hold_delta_commit(
    reached: mpsc::Sender<()>,
    resume: mpsc::Receiver<()>,
) {
    DELTA_COMMIT_GATE.set(Some(DeltaCommitGate { reached, resume }));
}

pub(super) fn after_delta_commit() {
    if let Some(gate) = DELTA_COMMIT_GATE.take() {
        if gate.reached.send(()).is_ok() {
            let _ = gate.resume.recv();
        }
    }
}

static WRITER_WAITS: Mutex<BTreeMap<PathBuf, mpsc::Sender<()>>> = Mutex::new(BTreeMap::new());

pub(in crate::data_layer) struct WriterWait {
    root: PathBuf,
    reached: mpsc::Receiver<()>,
}

pub(in crate::data_layer) fn watch_writer_wait(root: &Path) -> WriterWait {
    let (notify, reached) = mpsc::channel();
    WRITER_WAITS
        .lock()
        .unwrap()
        .insert(root.to_path_buf(), notify);
    WriterWait {
        root: root.to_path_buf(),
        reached,
    }
}

impl WriterWait {
    pub(in crate::data_layer) fn wait(&self) {
        self.reached
            .recv_timeout(Duration::from_secs(15))
            .expect("the sibling did not reach the held writer");
    }
}

impl Drop for WriterWait {
    fn drop(&mut self) {
        WRITER_WAITS.lock().unwrap().remove(&self.root);
    }
}

pub(super) fn note_writer_wait(root: &Path) {
    if let Some(notify) = WRITER_WAITS.lock().unwrap().remove(root) {
        let _ = notify.send(());
    }
}

pub(in crate::data_layer) fn disk_full_sync_error() -> std::io::Error {
    #[cfg(unix)]
    return std::io::Error::from_raw_os_error(libc::ENOSPC);
    #[cfg(windows)]
    return std::io::Error::from_raw_os_error(112);
    #[cfg(not(any(unix, windows)))]
    std::io::Error::from(std::io::ErrorKind::StorageFull)
}

pub(super) fn reuse_lookups() -> bool {
    REUSE.with(Cell::get)
}

pub(super) fn note_holder_probe() {
    HOLDER_PROBES.with(|probes| probes.set(probes.get() + 1));
}

fn with_reuse<T>(reuse: bool, f: impl FnOnce() -> T) -> T {
    struct Reset(bool);
    impl Drop for Reset {
        fn drop(&mut self) {
            REUSE.with(|value| value.set(self.0));
        }
    }
    let _reset = Reset(REUSE.with(|value| value.replace(reuse)));
    f()
}

pub(in crate::data_layer) struct Phase {
    name: &'static str,
    start: Option<(Instant, Duration)>,
}

pub(in crate::data_layer) fn phase(name: &'static str) -> Phase {
    Phase {
        name,
        start: TIMINGS.with(|timings| timings.borrow().as_ref().map(|_| (Instant::now(), cpu()))),
    }
}

pub(super) fn next_phase(previous: &mut Phase, name: &'static str) {
    // Finish the previous phase before starting the next clock.
    previous.finish();
    *previous = phase(name);
}

impl Phase {
    fn finish(&mut self) {
        if let Some((wall, start_cpu)) = self.start.take() {
            let elapsed = wall.elapsed().as_secs_f64() * 1000.0;
            let elapsed_cpu = cpu().saturating_sub(start_cpu).as_secs_f64() * 1000.0;
            TIMINGS.with(|timings| {
                if let Some(timings) = timings.borrow_mut().as_mut() {
                    timings.push((self.name, elapsed, elapsed_cpu));
                }
            });
        }
    }
}

impl Drop for Phase {
    fn drop(&mut self) {
        self.finish();
    }
}

#[cfg(target_os = "linux")]
fn cpu() -> Duration {
    let mut now = std::mem::MaybeUninit::<libc::timespec>::uninit();
    // SAFETY: clock_gettime initializes the supplied timespec on success.
    assert_eq!(
        unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, now.as_mut_ptr()) },
        0
    );
    let now = unsafe { now.assume_init() };
    Duration::new(now.tv_sec as u64, now.tv_nsec as u32)
}

#[cfg(not(target_os = "linux"))]
fn cpu() -> Duration {
    Duration::ZERO
}

pub(super) fn write(root: &Path, path: &str, text: &str) {
    let file = root.join(path);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(file, text).unwrap();
}

pub(super) fn family() -> FamilyId {
    FamilyId::from_digest(Digest128::of(b"publication-fixture"))
}

#[test]
fn index_store_regression_sibling_overlay_precedes_ready_view() {
    let sibling = tempfile::tempdir().unwrap();
    let target = tempfile::tempdir().unwrap();
    let store = tempfile::tempdir().unwrap();
    let layer = Arc::new(DataLayer::new(8 << 20, 2));
    let run_path = "src/run.ts";
    let target_run = "export function run() { return 2; }\n";
    for root in [sibling.path(), target.path()] {
        write(root, "src/helper.ts", "export function oldHelper() {}\n");
        write(root, "src/other.ts", "export function other() {}\n");
        write(root, "notes.txt", "same in both worktrees\n");
    }
    write(
        sibling.path(),
        run_path,
        "import { oldHelper } from './helper';\nexport function run() { oldHelper(); }\n",
    );
    write(target.path(), run_path, target_run);
    let sibling =
        Checkout::bind(Arc::clone(&layer), store.path(), family(), sibling.path()).unwrap();
    sibling.build().unwrap();
    let target = Checkout::bind(layer, store.path(), family(), target.path()).unwrap();
    let (sender, receiver) = mpsc::channel();
    ADOPTION_VIEW.set(Some(sender));
    assert_eq!(target.build().unwrap().started_from_sibling, Some(1));
    let view = receiver
        .try_recv()
        .expect("sibling adoption released its live write lock");
    let current = target.view().unwrap();
    assert_eq!(current.status().callgraph, PlaneStatus::Ready);
    assert_eq!(
        view.current_state()
            .get(run_path.as_bytes())
            .unwrap()
            .content,
        aft_store::ids::ContentKey::of(target_run.as_bytes()),
        "a reader pinned the sibling's run.ts when adoption unlocked"
    );
    assert_ne!(
        view.status().callgraph,
        PlaneStatus::Ready,
        "the pinned graph still needs to resolve the changed run.ts"
    );
}

fn scratch() -> tempfile::TempDir {
    let base = crate::test_support::manifest_dir().join("../../target/scratch/publication");
    std::fs::create_dir_all(&base).unwrap();
    tempfile::tempdir_in(base).unwrap()
}

fn pin_readers(checkout: &Checkout, snapshot: &Snapshot, states: &[&CheckoutState]) {
    let collect = |reuse| {
        with_reuse(reuse, || {
            HOLDER_PROBES.with(|probes| probes.set(0));
            let mut notes = Vec::new();
            let read = checkout
                .segments_read_noting(snapshot, states, |member, unit, holder| {
                    notes.push(format!("{member}:{unit:?}:{holder}"));
                })
                .unwrap();
            ((read.needed, notes), HOLDER_PROBES.with(Cell::get))
        })
    };
    let (cached, cached_probes) = collect(true);
    let (original, original_probes) = collect(false);
    assert_eq!(cached, original, "newest holders and every member callback");
    assert!(cached_probes < original_probes, "shared units must not probe each sibling's tables again: {cached_probes} vs {original_probes}");
}

fn pin_retirement(checkout: &Checkout, own: &CheckoutState) {
    for own_reads in [false, true] {
        let collect = |reuse| {
            with_reuse(reuse, || {
                let retired = checkout.unneeded(own, own_reads, &[]).unwrap();
                (retired.segments, retired.checkouts)
            })
        };
        assert_eq!(
            collect(true),
            collect(false),
            "retirement, own_reads={own_reads}"
        );
    }
    // A publication of changes combines what the other checkouts read with
    // what it reads itself, instead of looking all of them up together.
    let snapshot = checkout.family.snapshot().unwrap();
    let others = checkout.other_readers(&snapshot).unwrap();
    let combined = checkout
        .unneeded_with(&snapshot, &others, own, &[])
        .unwrap();
    let together = checkout.unneeded(own, true, &[]).unwrap();
    assert_eq!(
        (combined.segments, combined.checkouts),
        (together.segments, together.checkouts),
        "retirement from the states read once"
    );
}

#[test]
fn publication_holder_memo_preserves_retirement_and_member_holders() {
    let dir = scratch();
    let store = dir.path().join("store");
    let layer = Arc::new(DataLayer::new(8 << 20, 2));
    let mut checkouts = Vec::new();
    for (index, text) in ["shared", "shared", "partly shared", "unshared"]
        .iter()
        .enumerate()
    {
        let root = dir.path().join(format!("checkout-{index}"));
        write(&root, "Cargo.toml", "[package]\nname = \"demo\"\n");
        write(
            &root,
            "src/lib.rs",
            "mod util; pub fn caller() { util::callee(); }\n",
        );
        write(&root, "src/util.rs", "pub fn callee() {}\n");
        write(&root, "notes.txt", text);
        if index == 3 {
            write(&root, "src/util.rs", "pub fn separate() {}\n");
            write(
                &root,
                "src/lib.rs",
                "mod util; pub fn alone() { util::separate(); }\n",
            );
        }
        let checkout = Checkout::bind(Arc::clone(&layer), &store, family(), &root).unwrap();
        checkout.build().unwrap();
        checkouts.push(checkout);
    }
    let checkout = &checkouts[0];
    for round in 0..4 {
        if round == 2 {
            // A sibling disappears after a previous holder computation. No
            // answer may survive into a later snapshot or hide its retirement.
            std::fs::remove_dir_all(checkouts[3].root()).unwrap();
        }
        let snapshot = checkout.family.snapshot().unwrap();
        let states = snapshot
            .manifest()
            .checkouts()
            .iter()
            .map(|entry| snapshot.checkout_state(entry.checkout).unwrap().unwrap())
            .collect::<Vec<_>>();
        pin_readers(checkout, &snapshot, &states.iter().collect::<Vec<_>>());
        // Repeated missing keys are memoized and still produce no holder.
        let mut missing_paths = states[0].paths().to_vec();
        missing_paths[0].content = ContentKey::from_digest(Digest128::of(b"absent content"));
        missing_paths[0].language = "rust".into();
        let fragments = vec![Some(Digest128::of(b"absent fragment")); missing_paths.len()];
        let missing = CheckoutState::new(Vec::new(), Digest128::of(b"missing"), missing_paths)
            .unwrap()
            .with_fragments_for(fragments, EXTRACTOR_VERSION)
            .unwrap();
        pin_readers(checkout, &snapshot, &[&missing, &missing]);
        let own = checkout.view().unwrap().state().clone();
        pin_retirement(checkout, &own);
        if round == 2 {
            assert!(checkout
                .unneeded(&own, true, &[])
                .unwrap()
                .checkouts
                .contains(&checkouts[3].checkout));
        }
        write(
            checkout.root(),
            "src/util.rs",
            &format!("pub fn callee() {{}}\npub fn round_{round}() {{ callee(); }}\n"),
        );
        checkout.record_paths(&[b"src/util.rs".to_vec()]).unwrap();
        checkout.refresh_callgraph().unwrap();
        checkout.publish_changes().unwrap().unwrap();
        pin_retirement(checkout, checkout.view().unwrap().state());
    }
}

/// `count` checkouts with one shared and one private file, all built.
pub(super) fn small_family(dir: &Path, count: usize) -> Vec<Checkout> {
    let layer = Arc::new(DataLayer::new(8 << 20, 2));
    (0..count)
        .map(|index| {
            let root = dir.join(format!("checkout-{index}"));
            write(&root, "src/shared.rs", "pub fn shared() {}\n");
            write(
                &root,
                "src/own.rs",
                &format!("pub fn own_{index}() {{ crate::shared::shared(); }}\n"),
            );
            let checkout =
                Checkout::bind(Arc::clone(&layer), &dir.join("store"), family(), &root).unwrap();
            checkout.build().unwrap();
            checkout
        })
        .collect()
}

pub(super) fn publish_edit(checkout: &Checkout, path: &str, text: &str) -> DeltaReport {
    write(checkout.root(), path, text);
    checkout.record_paths(&[path.as_bytes().to_vec()]).unwrap();
    checkout.refresh_callgraph().unwrap();
    checkout.publish_changes().unwrap().unwrap()
}

/// Publishes `state` as the state of checkout `id`, with no new segment.
pub(super) fn publish_state(checkout: &Checkout, id: CheckoutId, state: &CheckoutState) {
    let mut session = checkout.writer().unwrap();
    let written = session.write_checkout_state(id, state).unwrap();
    let outcome = session
        .publish(&Publication {
            states: vec![written],
            ..Publication::default()
        })
        .unwrap();
    assert_eq!(outcome.sync, aft_store::family::PublishSync::Synced);
}

/// Publishes a segment that holds one vector and nothing else, as a fill of
/// another checkout does.
pub(super) fn publish_vector(checkout: &Checkout, text: &[u8]) {
    use aft_store::vector::{ModelIdentity, TextDigest, VectorSectionsBuilder};
    let mut vectors = VectorSectionsBuilder::new(ModelIdentity {
        name: "fixture".into(),
        revision: "1".into(),
        dimensions: 2,
        normalized: false,
        text_template: 1,
        chunk_template: 1,
    })
    .unwrap();
    vectors
        .add_vector(TextDigest::of(text), &[1.0, 0.0])
        .unwrap();
    let mut session = checkout.writer().unwrap();
    let mut pending = session.create_segment().unwrap();
    vectors.write(pending.writer()).unwrap();
    let segment = session.finish_segment(pending).unwrap();
    let outcome = session
        .publish(&Publication {
            add_segments: vec![segment],
            ..Publication::default()
        })
        .unwrap();
    assert_eq!(outcome.sync, aft_store::family::PublishSync::Synced);
}

/// The report's segment counts, worked out again from every stored state.
fn recounted(checkout: &Checkout) -> (usize, usize) {
    let snapshot = checkout.family.snapshot().unwrap();
    let own = snapshot.checkout_state(checkout.checkout).unwrap().unwrap();
    let own = checkout.segments_read_by(&snapshot, &[&own]).unwrap();
    let states = snapshot
        .manifest()
        .checkouts()
        .iter()
        .filter(|entry| entry.checkout != checkout.checkout)
        .map(|entry| snapshot.checkout_state(entry.checkout).unwrap().unwrap())
        .collect::<Vec<_>>();
    let others = checkout
        .segments_read_by(&snapshot, &states.iter().collect::<Vec<_>>())
        .unwrap();
    let only_own = own
        .needed
        .iter()
        .zip(&others.needed)
        .filter(|(own, other)| **own && !**other)
        .count();
    (only_own, own.needed.iter().filter(|own| **own).count())
}

#[test]
fn publishing_an_edit_reads_each_sibling_state_once() {
    for siblings in [1, 4] {
        let dir = scratch();
        let checkouts = small_family(dir.path(), siblings + 1);
        for round in 0..3 {
            let (_, decodes) = counting_state_decodes(|| {
                publish_edit(
                    &checkouts[0],
                    "src/own.rs",
                    &format!("pub fn edited_{round}() {{}}\n"),
                )
            });
            assert_eq!(decodes, siblings, "round {round}");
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
    publish_state(
        checkout,
        CheckoutId::from_digest(Digest128::of(b"missing")),
        &missing,
    );

    let (report, decodes) = counting_state_decodes(|| publish_edit(checkout, "src/own.rs", text));
    assert_eq!((report.segments, report.read_segments), recounted(checkout));
    assert_eq!(decodes, 2 * 2, "the siblings now read the new segment");
}

#[test]
fn a_later_generation_reads_the_sibling_states_again_for_the_report() {
    let dir = scratch();
    let checkouts = small_family(dir.path(), 2);
    let checkout = &checkouts[0];
    let before = checkout.family.snapshot().unwrap();
    let others = checkout.other_readers(&before).unwrap();
    publish_edit(&checkouts[1], "src/own.rs", "pub fn moved_on() {}\n");
    let after = checkout.family.snapshot().unwrap();
    let segment = after.manifest().segments().last().unwrap().id;
    let (read, decodes) = counting_state_decodes(|| {
        checkout
            .read_by_others_after(&after, before.generation(), segment, &others)
            .unwrap()
    });
    assert_eq!(decodes, 1);
    assert_eq!(read, checkout.other_readers(&after).unwrap().needed);
    assert!(read.last().unwrap(), "the sibling reads its new segment");
}

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        let destination = to.join(entry.file_name());
        if path.is_dir() {
            copy_tree(&path, &destination);
        } else {
            std::fs::copy(path, destination).unwrap();
        }
    }
}

/// Run with --profile ci-storm --ignored --exact and --nocapture. Copies Git-tracked
/// AFT source once, then copies its persisted family for each paired run, so
/// both algorithms start from identical segment and checkout-state bytes.
#[test]
#[ignore = "release scaling measurement; builds a complete AFT source fixture"]
fn publication_family_scaling() {
    assert!(cfg!(target_os = "linux"), "CPU measurements require Linux");
    assert!(!cfg!(debug_assertions), "use a release build");
    let source = crate::test_support::manifest_dir().join("../..");
    let tracked = std::process::Command::new("git")
        .args(["ls-files", "-z"])
        .current_dir(&source)
        .output()
        .unwrap();
    assert!(tracked.status.success());
    let dir = scratch();
    let root = dir.path().join("source");
    let mut edits = Vec::new();
    let mut seed_edits = Vec::new();
    for path in tracked
        .stdout
        .split(|&byte| byte == 0)
        .filter(|path| !path.is_empty())
    {
        let relative = Path::new(std::str::from_utf8(path).unwrap());
        let original = source.join(relative);
        if !original.is_file() {
            continue;
        }
        let destination = root.join(relative);
        std::fs::create_dir_all(destination.parent().unwrap()).unwrap();
        std::fs::copy(&original, &destination).unwrap();
        if relative.starts_with("crates/aft/src")
            && relative.extension().is_some_and(|ext| ext == "rs")
        {
            if edits.len() < 50 {
                edits.push((path.to_vec(), std::fs::read(&original).unwrap()));
            } else if seed_edits.len() < 11 {
                seed_edits.push(path.to_vec());
            }
        }
    }
    assert_eq!(edits.len(), 50);
    // Ignore the source repository's artifacts just as a normal checkout does.
    let store = dir.path().join("seed-store");
    let layer = Arc::new(DataLayer::new(64 << 20, 8));
    let seed = Checkout::bind(Arc::clone(&layer), &store, family(), &root).unwrap();
    eprintln!("publication fixture: building AFT source");
    let built = seed.build().unwrap();
    assert!(
        seed.view().unwrap().state().paths().len() >= 6000,
        "{built:?}"
    );
    // Disjoint small publications keep their segments live, matching a
    // worktree that reads a base plus several incremental generations.
    for path in seed_edits {
        let file = root.join(std::str::from_utf8(&path).unwrap());
        let mut bytes = std::fs::read(&file).unwrap();
        bytes.extend_from_slice(b"\n// distinct incremental publication\n");
        std::fs::write(file, bytes).unwrap();
        seed.record_paths(&[path]).unwrap();
        seed.refresh_callgraph().unwrap();
        seed.publish_changes().unwrap().unwrap();
    }
    let state = seed.view().unwrap().state().clone();
    let segments = seed.family.snapshot().unwrap().manifest().segments().len();
    assert!(
        segments >= 12,
        "expected a base plus incremental segments, got {segments}"
    );
    eprintln!(
        "publication fixture: {} paths, {} parsed, {} bytes, {segments} segments; profile=ci-storm",
        state.paths().len(),
        built.parsed_files,
        built.segment_bytes
    );
    for n in [1, 10, 40] {
        let mut session = seed.writer().unwrap();
        let mut states = Vec::new();
        for sibling in 1..n {
            let sibling_root = dir.path().join(format!("sibling-{sibling}"));
            std::fs::create_dir_all(&sibling_root).unwrap();
            let id =
                CheckoutId::from_digest(Digest128::of(sibling_root.to_str().unwrap().as_bytes()));
            states.push(
                session
                    .write_checkout_state(id, &state.clone().with_root(&sibling_root))
                    .unwrap(),
            );
        }
        let outcome = session
            .publish(&Publication {
                states,
                ..Publication::default()
            })
            .unwrap();
        assert_eq!(outcome.sync, aft_store::family::PublishSync::Synced);
        drop(session);
        // ABBA order separates the algorithm from first-run cache effects.
        for (run, reuse) in [false, true, true, false].into_iter().enumerate() {
            for (path, original) in &edits {
                std::fs::write(root.join(std::str::from_utf8(path).unwrap()), original).unwrap();
            }
            let run_store = dir.path().join(format!("run-{n}-{run}"));
            copy_tree(&store, &run_store);
            let run_layer = Arc::new(DataLayer::new(64 << 20, 8));
            let checkout = Checkout::bind(run_layer, &run_store, family(), &root).unwrap();
            for (path, original) in &edits {
                let mut changed = original.clone();
                changed.extend_from_slice(b"\n// publication scaling fixture changed content\n");
                std::fs::write(root.join(std::str::from_utf8(path).unwrap()), changed).unwrap();
            }
            checkout
                .record_paths(
                    &edits
                        .iter()
                        .map(|(path, _)| path.clone())
                        .collect::<Vec<_>>(),
                )
                .unwrap();
            checkout.refresh_callgraph().unwrap();
            TIMINGS.with(|timings| *timings.borrow_mut() = Some(Vec::new()));
            let wall = Instant::now();
            let start_cpu = cpu();
            let report = with_reuse(reuse, || checkout.publish_changes().unwrap().unwrap());
            let total_wall = wall.elapsed().as_secs_f64() * 1000.0;
            let total_cpu = cpu().saturating_sub(start_cpu).as_secs_f64() * 1000.0;
            let timings = TIMINGS.with(|timings| timings.borrow_mut().take().unwrap());
            let mode = if reuse { "after" } else { "before" };
            let mut phases = BTreeMap::new();
            for (phase, wall, cpu) in timings {
                let total = phases.entry(phase).or_insert((0.0, 0.0));
                total.0 += wall;
                total.1 += cpu;
            }
            for (phase, (wall, cpu)) in phases {
                println!("PUBLICATION n={n} run={run} mode={mode} phase={phase} wall_ms={wall:.3} cpu_ms={cpu:.3}");
            }
            println!("PUBLICATION n={n} run={run} mode={mode} phase=total wall_ms={total_wall:.3} cpu_ms={total_cpu:.3} paths={} fragments={} retired={}", report.paths, report.fragments, report.retired_segments);
            assert_eq!(report.paths, 50);
            drop(checkout);
            std::fs::remove_dir_all(run_store).unwrap();
        }
    }
}

mod encode_once;
