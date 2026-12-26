use super::*;
use crate::data_layer::checkout::build_admission::ColdBuildAdmission;
use crate::data_layer::checkout::cold_build_probe;
use crate::data_layer::checkout::composed_checks::{candidates_for, family, write};
use crate::data_layer::checkout::sibling::tests::graph;
use crate::executor::root_lifecycle::SubcLifecycleAdmission;
use crate::executor::{install_job_cancellation, JobCancellation};
use std::sync::atomic::AtomicU64;
use std::sync::mpsc;
use std::thread::JoinHandle;

const DEADLINE: Duration = Duration::from_secs(60);

static WAITING: Mutex<BTreeMap<PathBuf, mpsc::Sender<()>>> = Mutex::new(BTreeMap::new());

/// Tells the test that watches `root` that its build waits for another.
pub(super) fn note_waiting(root: &Path) {
    if let Some(notify) = WAITING.lock().unwrap().get(root) {
        let _ = notify.send(());
    }
}

/// How the first build ends.
#[derive(Clone, Copy, Debug, PartialEq)]
enum End {
    Finishes,
    Fails,
    Cancelled,
    Panics,
}

/// New worktrees of one repository with the same files and nothing
/// published. The first one's build holds before it resolves anything.
struct Worktrees {
    roots: Vec<tempfile::TempDir>,
    _store: tempfile::TempDir,
    checkouts: Vec<Arc<Checkout>>,
    admission: Arc<ColdBuildAdmission>,
}

type BuildResult = std::thread::Result<Result<BuildReport, DataError>>;

struct FirstBuild {
    hold: CallGraphHold,
    lifecycle: SubcLifecycleAdmission,
    build: JoinHandle<BuildResult>,
}

impl Worktrees {
    fn new(count: usize) -> Self {
        let store = tempfile::tempdir().unwrap();
        let layer = Arc::new(DataLayer::new(8 << 20, 2));
        let roots = (0..count)
            .map(|_| {
                let root = tempfile::tempdir().unwrap();
                write(root.path(), "util.ts", "export function util() {}\n");
                for index in 0..5 {
                    write(
                        root.path(),
                        &format!("f{index}.ts"),
                        &format!("import {{ util }} from './util';\nexport function f{index}() {{ util(); }}\n"),
                    );
                }
                root
            })
            .collect::<Vec<_>>();
        let checkouts = roots
            .iter()
            .map(|root| {
                let layer = Arc::clone(&layer);
                Arc::new(Checkout::bind(layer, store.path(), family(), root.path()).unwrap())
            })
            .collect();
        Self {
            roots,
            _store: store,
            checkouts,
            admission: Arc::new(ColdBuildAdmission::new(2)),
        }
    }

    fn whole_builds(&self, index: usize) -> usize {
        source_work_for_test(self.roots[index].path()).cold_builds
    }

    /// Builds `index` on a thread of its own with two build places.
    fn build(
        &self,
        index: usize,
        lifecycle: &SubcLifecycleAdmission,
        entered: impl Fn() + Send + 'static,
    ) -> JoinHandle<BuildResult> {
        let checkout = Arc::clone(&self.checkouts[index]);
        let admission = Arc::clone(&self.admission);
        let token = JobCancellation::new()
            .with_root(checkout.root())
            .with_lifecycle(lifecycle.clone());
        std::thread::spawn(move || {
            let _cancel = install_job_cancellation(token);
            cold_build_probe::install(admission, false, entered, || {});
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| checkout.build()))
        })
    }

    fn start_first(&self, panics: bool) -> FirstBuild {
        let hold = hold_call_graph_for_test(self.roots[0].path());
        let lifecycle = SubcLifecycleAdmission::default();
        lifecycle.set_abandon_grace_for_test(Duration::ZERO);
        let (entered, running) = mpsc::channel();
        let root = self.roots[0].path().to_path_buf();
        // A panic has to come while the others wait, so it takes the place
        // of the hold.
        let build = self.build(0, &lifecycle, move || {
            entered.send(()).unwrap();
            if panics {
                while call_graph_holds_for_test().lock().unwrap().contains(&root) {
                    std::thread::sleep(Duration::from_millis(5));
                }
                panic!("the first build panics on purpose");
            }
        });
        running.recv_timeout(DEADLINE).unwrap();
        FirstBuild {
            hold,
            lifecycle,
            build,
        }
    }

    fn start_waiting(
        &self,
        index: usize,
        lifecycle: &SubcLifecycleAdmission,
    ) -> JoinHandle<BuildResult> {
        let (notify, waiting) = mpsc::channel();
        let root = self.roots[index].path().to_path_buf();
        WAITING.lock().unwrap().insert(root.clone(), notify);
        let build = self.build(index, lifecycle, || {});
        waiting
            .recv_timeout(DEADLINE)
            .expect("the build waits for the first one");
        WAITING.lock().unwrap().remove(&root);
        build
    }

    fn assert_equals_a_whole_build(&self, index: usize) {
        let store = tempfile::tempdir().unwrap();
        let layer = Arc::new(DataLayer::new(8 << 20, 2));
        let root = self.roots[index].path();
        let cold = Checkout::bind(layer, store.path(), family(), root).unwrap();
        cold.build().unwrap();
        assert_eq!(graph(&self.checkouts[index]), graph(&cold));
    }
}

impl FirstBuild {
    fn end(self, worktrees: &Worktrees, how: End) {
        match how {
            End::Finishes | End::Panics => {}
            End::Fails => std::fs::remove_dir_all(worktrees.roots[0].path()).unwrap(),
            // Its folder is closed.
            End::Cancelled => self.lifecycle.mark_unbound(&AtomicU64::new(0)),
        }
        drop(self.hold);
        let result = self.build.join().unwrap();
        match how {
            End::Finishes => assert!(result.unwrap().is_ok()),
            End::Fails => assert!(result.unwrap().is_err()),
            End::Cancelled => assert!(matches!(result.unwrap(), Err(DataError::Cancelled))),
            End::Panics => assert!(result.is_err()),
        }
    }
}

/// However the first build ends, nobody waits for it any longer: the two
/// that waited need one build at most.
#[test]
fn builds_of_the_same_files_wait_for_the_first_and_at_most_one_replaces_it() {
    for how in [End::Finishes, End::Fails, End::Cancelled, End::Panics] {
        let worktrees = Worktrees::new(3);
        let first = worktrees.start_first(how == End::Panics);
        let open = SubcLifecycleAdmission::default();
        // The first build holds one of the two build places. Both others
        // reach their wait, so neither keeps the second place.
        let waiting = [1, 2].map(|index| worktrees.start_waiting(index, &open));
        first.end(&worktrees, how);
        for build in waiting {
            build.join().unwrap().unwrap().unwrap();
        }
        let built = worktrees.whole_builds(1) + worktrees.whole_builds(2);
        assert_eq!(built, usize::from(how != End::Finishes), "{how:?}");
        for index in [1, 2] {
            assert!(!worktrees.checkouts[index].is_building());
            worktrees.assert_equals_a_whole_build(index);
        }
    }
}

/// Edits made while a build waits are compared after the wait, and are in
/// what it publishes.
#[test]
fn an_edit_during_the_wait_is_resolved_over_the_first_builds_result() {
    let worktrees = Worktrees::new(2);
    let first = worktrees.start_first(false);
    let waiting = worktrees.start_waiting(1, &SubcLifecycleAdmission::default());
    write(
        worktrees.roots[1].path(),
        "f4.ts",
        "import { util } from './util';\nexport function edited() { util(); }\n",
    );
    worktrees.checkouts[1]
        .record_paths(&[b"f4.ts".to_vec()])
        .unwrap();
    first.end(&worktrees, End::Finishes);

    let report = waiting.join().unwrap().unwrap().unwrap();

    assert_eq!(report.started_from_sibling, Some(1), "{report:?}");
    assert!(report.text_ready_ms.is_some(), "its text came first");
    assert_eq!(worktrees.whole_builds(1), 0);
    let view = worktrees.checkouts[1].view().unwrap();
    assert_eq!(candidates_for(&view, "edited"), ["f4.ts"]);
    worktrees.assert_equals_a_whole_build(1);
}

/// A folder that is closed while its build waits stops waiting, and leaves
/// the first build alone.
#[test]
fn a_waiting_build_ends_when_its_folder_is_closed() {
    let worktrees = Worktrees::new(2);
    let first = worktrees.start_first(false);
    let lifecycle = SubcLifecycleAdmission::default();
    lifecycle.set_abandon_grace_for_test(Duration::ZERO);
    let waiting = worktrees.start_waiting(1, &lifecycle);
    lifecycle.mark_unbound(&AtomicU64::new(0));
    let result = waiting.join().unwrap().unwrap();
    assert!(matches!(result, Err(DataError::Cancelled)), "{result:?}");
    assert!(!worktrees.checkouts[1].is_building());
    first.end(&worktrees, End::Finishes);
}

/// A call that waits for the waiting checkout speeds up the first build, for
/// as long as it waits.
#[test]
fn a_call_for_the_waiting_checkout_counts_for_the_first_build() {
    let worktrees = Worktrees::new(2);
    let first = worktrees.start_first(false);
    let waiting = worktrees.start_waiting(1, &SubcLifecycleAdmission::default());
    let first_waiters = &worktrees.checkouts[0].resolver_waiters;
    let until = |wanted: bool| {
        let deadline = Instant::now() + DEADLINE;
        while first_waiters.any() != wanted {
            assert!(
                Instant::now() < deadline,
                "the call did not count: {wanted}"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    assert!(!first_waiters.any());
    let call = worktrees.checkouts[1].resolver_waiters.enter();
    until(true);
    drop(call);
    until(false);
    let _call = worktrees.checkouts[1].resolver_waiters.enter();
    until(true);
    first.end(&worktrees, End::Finishes);
    waiting.join().unwrap().unwrap().unwrap();
    assert_eq!(
        first_waiters.take_pool_priorities(),
        [crate::data_layer::callgraph::resolver_pool::Priority::Awaited]
    );
    assert!(!first_waiters.any());
}

/// Another repository's build, or one of files that differ too much, is
/// nothing to wait for; and a build that finds one to wait for is not listed.
#[test]
fn only_a_running_build_of_nearly_the_same_files_is_waited_for() {
    let worktrees = Worktrees::new(3);
    let contents = |index: usize| {
        let checkout = &worktrees.checkouts[index];
        checkout.publish_text_first().unwrap();
        checkout.current_contents().unwrap()
    };
    write(
        worktrees.roots[2].path(),
        "f0.ts",
        "export function other() {}\n",
    );
    write(
        worktrees.roots[2].path(),
        "f1.ts",
        "export function other() {}\n",
    );
    let states = [contents(0), contents(1), contents(2)];
    let begin = |index: usize, most| {
        begin(
            &worktrees.checkouts[index],
            Arc::clone(&states[index]),
            most,
        )
    };

    let first = begin(0, Some(1)).ok().unwrap();
    assert!(begin(1, Some(1)).is_err());
    assert!(begin(2, Some(2)).is_err());
    assert!(begin(2, Some(1)).is_ok(), "two files differ");
    assert!(begin(1, None).is_ok(), "it must resolve everything itself");
    drop(first);
    assert!(
        begin(1, Some(1)).is_ok(),
        "the refused builds were not listed"
    );

    let elsewhere = Worktrees::new(1);
    elsewhere.checkouts[0].publish_text_first().unwrap();
    let state = elsewhere.checkouts[0].current_contents().unwrap();
    let _first = begin(0, Some(1)).ok().unwrap();
    assert!(super::begin(&elsewhere.checkouts[0], state, Some(1)).is_ok());
}
