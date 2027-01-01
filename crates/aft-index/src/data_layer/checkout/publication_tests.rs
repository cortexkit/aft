//! Publication holder equivalence and an opt-in, real-source scaling probe.

use super::*;
use std::cell::{Cell, RefCell};
use std::sync::{mpsc, Mutex};
use std::time::Duration;

thread_local! {
    static STATE_DECODES: Cell<usize> = const { Cell::new(0) };
    static PUBLISHED_OPENS: Cell<usize> = const { Cell::new(0) };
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
pub(super) fn counting_state_decodes<T>(run: impl FnOnce() -> T) -> (T, usize) {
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

pub(super) fn note_holder_probe() {
    HOLDER_PROBES.with(|probes| probes.set(probes.get() + 1));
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

mod others;
pub(super) use others::{retire_as_older_versions_do, unread_by_newest_holder};
mod encode_once;
