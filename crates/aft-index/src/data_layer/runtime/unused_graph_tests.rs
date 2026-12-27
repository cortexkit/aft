//! What a bind does on a root that only workers use, before and after
//! somebody asks for its call graph.

use super::publication_fixture::wait_until;
use super::*;
use crate::data_layer::checkout::PlaneStatus;

/// A published checkout with one file changed while nothing had it open, as
/// a restart of AFT finds it.
struct Restarted {
    root: PathBuf,
    storage: tempfile::TempDir,
    _root: tempfile::TempDir,
}

impl Restarted {
    fn new() -> Self {
        let (dir, storage) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let root = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::create_dir(root.join("src")).unwrap();
        std::fs::write(root.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
        std::fs::write(root.join("src/lib.rs"), "pub fn original() {}\n").unwrap();
        let restarted = Self {
            root,
            storage,
            _root: dir,
        };
        let first = restarted.open(true);
        assert!(matches!(
            first.fresh_view(Duration::from_secs(60)),
            Fresh::Ready(_)
        ));
        wait_until(|| !first.work.running());
        drop(first);
        restarted.change("added");
        restarted
    }

    fn change(&self, name: &str) -> PathBuf {
        let path = self.root.join(format!("src/{name}.rs"));
        std::fs::write(&path, format!("pub fn {name}() {{}}\n")).unwrap();
        path
    }

    fn open(&self, background_refresh: bool) -> Arc<DataCheckout> {
        DataCheckout::open_bound(
            &self.root,
            self.storage.path(),
            None,
            Planes::ALL,
            background_refresh,
        )
        .unwrap()
    }
}

fn refreshes(handle: &DataCheckout) -> usize {
    handle.work.refreshes_started.load(Ordering::SeqCst)
}

/// A bind of a root bound before, whose comparison reads every file.
fn bind_again(handle: &DataCheckout) {
    handle.work.compare_for_configure(1, None);
    wait_until(|| !handle.work.rescanning.load(Ordering::Acquire));
    wait_until(|| !handle.work.running());
}

fn assert_left_pending(handle: &DataCheckout) {
    assert_eq!(refreshes(handle), 0, "a bind counted as a use");
    let status = handle.checkout().status();
    assert!(status.callgraph_published && status.callgraph_pending > 0);
    assert_ne!(status.callgraph, PlaneStatus::Ready);
    // Everything that does not read the call graph is complete already.
    assert_eq!(status.text, PlaneStatus::Ready);
}

#[test]
fn binds_leave_a_worker_roots_graph_alone_until_it_is_used() {
    let restarted = Restarted::new();
    let handle = restarted.open(false);
    wait_until(|| !handle.work.running());
    assert_left_pending(&handle);
    restarted.change("found_by_the_bind");
    bind_again(&handle);
    assert_left_pending(&handle);
    assert_eq!(handle.checkout().status().callgraph_pending, 2);

    let Fresh::Ready(view) = handle.fresh_view(Duration::from_secs(60)) else {
        panic!("the first use did not bring the graph up to date");
    };
    for file in ["src/added.rs", "src/found_by_the_bind.rs"] {
        assert!(view.callgraph_has_file(file), "{file} is missing");
    }
    wait_until(|| !handle.work.running());
    assert_eq!(refreshes(&handle), 1);

    // Binds after a use leave later changes to the next use, too.
    restarted.change("after_the_first_use");
    bind_again(&handle);
    assert_eq!(refreshes(&handle), 1);
    assert_eq!(handle.checkout().status().callgraph_pending, 1);
    let Fresh::Ready(view) = handle.fresh_view(Duration::from_secs(60)) else {
        panic!("the second use did not bring the graph up to date");
    };
    assert!(view.callgraph_has_file("src/after_the_first_use.rs"));
}

#[test]
fn a_reader_that_waits_during_a_comparison_gets_what_it_found() {
    let restarted = Restarted::new();
    let handle = restarted.open(false);
    assert!(matches!(
        handle.fresh_view(Duration::from_secs(60)),
        Fresh::Ready(_)
    ));
    wait_until(|| !handle.work.running());

    // A comparison runs and nothing is pending, so the read has nothing to
    // ask for yet.
    handle.work.rescanning.store(true, Ordering::Release);
    handle.checkout().begin_rescan();
    let checks = handle.work.fresh_view_checks.load(Ordering::SeqCst);
    let reader = Arc::clone(&handle);
    let read = std::thread::spawn(move || reader.fresh_view(Duration::from_secs(60)));
    wait_until(|| handle.work.fresh_view_checks.load(Ordering::SeqCst) > checks);
    assert_eq!(refreshes(&handle), 1);

    let found = restarted.change("found_while_waiting");
    record(&handle.work, &restarted.root, &[found]);
    handle.checkout().end_rescan();
    handle.work.rescanning.store(false, Ordering::Release);
    let Fresh::Ready(view) = read.join().unwrap() else {
        panic!("the read was left waiting");
    };
    assert!(view.callgraph_has_file("src/found_while_waiting.rs"));
}

#[test]
fn a_session_that_joins_workers_gets_the_refresh_their_bind_left_out() {
    let handle = Restarted::new().open(false);
    wait_until(|| !handle.work.running());
    assert_left_pending(&handle);
    // The quiet period is two minutes, which this does not wait for.
    let joined = Instant::now();
    handle.set_background_refresh(true);
    wait_until(|| !pending(handle.checkout()));
    assert!(joined.elapsed() < QUIET / 2);
}

#[test]
fn a_worker_root_without_a_published_index_builds_at_its_bind() {
    let dir = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("lib.rs"), "pub fn only() {}\n").unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let handle = DataCheckout::open_bound(&root, storage.path(), None, Planes::ALL, false).unwrap();
    wait_until(|| handle.checkout().status().callgraph == PlaneStatus::Ready);
}

/// A known checkout whose graph another version of AFT published, as every one
/// is after an update that changes the graph's version.
fn after_an_update() -> Restarted {
    let restarted = Restarted::new();
    let old = restarted.open(false);
    wait_until(|| !old.work.running());
    old.checkout().publish_as_older_version_for_test();
    restarted
}

fn cold_builds(handle: &DataCheckout) -> usize {
    crate::data_layer::checkout::source_work_for_test(handle.root()).cold_builds
}

#[test]
fn an_update_leaves_a_worker_roots_graph_alone_until_its_first_use() {
    let restarted = after_an_update();
    let handle = restarted.open(false);
    let built = cold_builds(&handle);
    wait_until(|| !handle.work.running());
    bind_again(&handle);
    restarted.change("found_by_the_bind");
    bind_again(&handle);
    assert_eq!(cold_builds(&handle), built, "a bind counted as a use");

    // Everything that does not read the call graph is complete, and nothing
    // says that a build is running.
    let status = handle.checkout().status();
    assert_eq!(status.text, PlaneStatus::Ready);
    assert!(!status.callgraph_published && status.callgraph_waits);
    assert!(status.records_published && handle.take_todos_readable());
    let report = crate::data_layer::surfaces::report_of(&handle);
    assert_eq!(report.callgraph.status, crate::data_layer::surfaces::READY);
    let view = handle.view().unwrap();
    assert!(view.outline_symbols(b"src/lib.rs").unwrap().is_some());

    let Fresh::Ready(view) = handle.fresh_view(Duration::from_secs(60)) else {
        panic!("the first use did not build the graph");
    };
    assert!(view.callgraph_has_file("src/found_by_the_bind.rs"));
    assert_eq!(cold_builds(&handle), built + 1);
    assert!(!handle.checkout().status().callgraph_waits);
}

#[test]
fn an_update_builds_the_graph_of_a_session_other_than_a_workers_at_once() {
    let ready = |handle: &DataCheckout| {
        wait_until(|| handle.checkout().status().callgraph == PlaneStatus::Ready);
    };
    let restarted = after_an_update();
    ready(&restarted.open(true));

    let restarted = after_an_update();
    let joined = restarted.open(false);
    wait_until(|| !joined.work.running());
    assert!(joined.checkout().needs_build());
    joined.set_background_refresh(true);
    ready(&joined);
}

/// A repository whose main folder is published, and a new worktree of it that
/// adds a file, changes one and removes one.
struct NewWorktree {
    root: PathBuf,
    storage: PathBuf,
    _main: Arc<DataCheckout>,
    _sandbox: tempfile::TempDir,
}

const DIFFERING: usize = 3;

impl NewWorktree {
    fn new() -> Self {
        let sandbox = tempfile::tempdir().unwrap();
        let folder = std::fs::canonicalize(sandbox.path()).unwrap();
        let (main, root) = (folder.join("main"), folder.join("worker"));
        let storage = folder.join("store");
        std::fs::create_dir_all(main.join("src")).unwrap();
        std::fs::write(main.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
        std::fs::write(main.join("src/lib.rs"), "pub fn target() {}\n").unwrap();
        for name in 0..16 {
            let text = format!("pub fn call{name}() {{ crate::target(); }}\n");
            std::fs::write(main.join(format!("src/file{name}.rs")), text).unwrap();
        }
        let git = |args: &[&str]| {
            let result = std::process::Command::new("git")
                .args(["-c", "user.name=AFT Test"])
                .args(["-c", "user.email=aft@example.test"])
                .args(["-c", "commit.gpgsign=false"])
                // The main folder is written here with LF. Git for Windows would
                // give the worktree CRLF, so that every file differed.
                .args(["-c", "core.autocrlf=false"])
                .args(args)
                .current_dir(&main)
                .output()
                .unwrap();
            assert!(result.status.success(), "{result:?}");
        };
        git(&["init"]);
        git(&["add", "."]);
        git(&["commit", "-m", "Initial commit"]);
        // Named from the main folder: Git refuses the `\\?\` form of a canonical
        // Windows path here.
        git(&["worktree", "add", "--detach", "../worker"]);
        let main = DataCheckout::open(&main, &storage, None).unwrap();
        assert!(matches!(
            main.fresh_view(Duration::from_secs(60)),
            Fresh::Ready(_)
        ));
        wait_until(|| !main.work.running());
        std::fs::write(
            root.join("src/lib.rs"),
            "pub fn target() {}\npub fn more() {}\n",
        )
        .unwrap();
        std::fs::write(
            root.join("src/added.rs"),
            "pub fn added() { crate::more(); }\n",
        )
        .unwrap();
        std::fs::remove_file(root.join("src/file0.rs")).unwrap();
        Self {
            root,
            storage,
            _main: main,
            _sandbox: sandbox,
        }
    }

    fn open(&self, background_refresh: bool) -> Arc<DataCheckout> {
        DataCheckout::open_bound(
            &self.root,
            &self.storage,
            None,
            Planes::ALL,
            background_refresh,
        )
        .unwrap()
    }

    /// Opened for a worker, with its first build over.
    fn opened_by_a_worker(&self) -> Arc<DataCheckout> {
        let handle = self.open(false);
        wait_until(|| handle.checkout().status().callgraph_published && !handle.work.running());
        self.assert_left(&handle);
        handle
    }

    fn resolutions(&self) -> usize {
        crate::data_layer::checkout::source_work_for_test(&self.root).resolutions
    }

    fn assert_left(&self, handle: &DataCheckout) {
        assert_left_pending(handle);
        assert_eq!(handle.checkout().status().callgraph_pending, DIFFERING);
        assert_eq!(self.resolutions(), 0, "nobody asked for the call graph");
        let view = handle.view().unwrap();
        let state = view.current_state();
        assert!(state.get(b"src/added.rs").is_some() && state.get(b"src/file0.rs").is_none());
    }

    fn assert_current(&self, handle: &DataCheckout) {
        wait_until(|| handle.checkout().status().callgraph == PlaneStatus::Ready);
        let view = handle.view().unwrap();
        assert!(view.callgraph_has_file("src/added.rs"));
        assert!(!view.callgraph_has_file("src/file0.rs"));
    }
}

#[test]
fn a_new_worktree_of_workers_resolves_its_graph_for_the_first_reader() {
    let worktree = NewWorktree::new();
    let handle = worktree.opened_by_a_worker();
    bind_again(&handle);
    worktree.assert_left(&handle);
    assert!(matches!(
        handle.fresh_view(Duration::from_secs(60)),
        Fresh::Ready(_)
    ));
    worktree.assert_current(&handle);
    assert_eq!(refreshes(&handle), 1);
}

#[test]
fn a_new_worktree_embeds_the_files_whose_graph_it_left_pending() {
    let worktree = NewWorktree::new();
    let _model = crate::data_layer::meaning::fill_with_constant_vectors_for_test(&worktree.root, 2);
    let hold = hold_builds_for_test(&worktree.root);
    let handle = worktree.open(false);
    handle.configure_meaning(Some(&crate::config::SemanticBackendConfig::default()));
    drop(hold);
    let coverage = || match handle.meaning_status() {
        MeaningState::Serving { snapshot, .. } => {
            let coverage = snapshot.coverage();
            Some((coverage.files, coverage.files_embedded))
        }
        _ => None,
    };
    let deadline = Instant::now() + Duration::from_secs(30);
    while !coverage().is_some_and(|(files, embedded)| files > 0 && files == embedded) {
        assert!(Instant::now() < deadline, "{:?}", coverage());
        std::thread::sleep(Duration::from_millis(5));
    }
    // Every source file, the added one included.
    let sources = std::fs::read_dir(worktree.root.join("src")).unwrap();
    assert!(coverage().unwrap().0 >= sources.count(), "{:?}", coverage());
    wait_until(|| !handle.work.running());
    worktree.assert_left(&handle);
}

#[test]
fn a_restart_finds_the_files_a_new_worktree_left_pending() {
    let worktree = NewWorktree::new();
    drop(worktree.opened_by_a_worker());
    let handle = worktree.opened_by_a_worker();
    assert!(matches!(
        handle.fresh_view(Duration::from_secs(60)),
        Fresh::Ready(_)
    ));
    worktree.assert_current(&handle);
}

#[test]
fn a_reader_during_a_new_worktrees_build_gets_its_graph() {
    let read = |handle: &Arc<DataCheckout>| {
        let reader = Arc::clone(handle);
        let read = std::thread::spawn(move || {
            matches!(reader.fresh_view(Duration::from_secs(60)), Fresh::Ready(_))
        });
        wait_until(|| handle.checkout().graph_was_read());
        read
    };
    // Before the build starts: the build itself resolves the graph.
    let worktree = NewWorktree::new();
    let hold = hold_builds_for_test(&worktree.root);
    let handle = worktree.open(false);
    let reader = read(&handle);
    drop(hold);
    assert!(reader.join().unwrap());
    worktree.assert_current(&handle);

    // Once the build has left the files pending, and still runs.
    let worktree = NewWorktree::new();
    let hold = crate::data_layer::checkout::hold_build_publication_for_test(&worktree.root);
    let handle = worktree.open(false);
    hold.wait_until_held();
    assert_eq!(worktree.resolutions(), 0);
    let reader = read(&handle);
    drop(hold);
    assert!(reader.join().unwrap());
    worktree.assert_current(&handle);
}

#[test]
fn a_session_that_joins_a_new_worktree_of_workers_gets_its_graph_at_once() {
    // Before the build, while it runs with the files left pending, and after.
    let before = NewWorktree::new();
    let hold = hold_builds_for_test(&before.root);
    let handle = before.open(false);
    handle.set_background_refresh(true);
    drop(hold);
    before.assert_current(&handle);

    let during = NewWorktree::new();
    let hold = crate::data_layer::checkout::hold_build_publication_for_test(&during.root);
    let handle = during.open(false);
    hold.wait_until_held();
    assert_eq!(during.resolutions(), 0);
    handle.set_background_refresh(true);
    drop(hold);
    during.assert_current(&handle);

    let after = NewWorktree::new();
    let handle = after.opened_by_a_worker();
    handle.set_background_refresh(true);
    after.assert_current(&handle);
}

#[test]
fn a_new_worktree_of_another_session_resolves_its_graph_in_its_first_build() {
    let worktree = NewWorktree::new();
    let handle = worktree.open(true);
    worktree.assert_current(&handle);
    wait_until(|| !handle.work.running());
    assert_eq!(refreshes(&handle), 0);
    assert_eq!(
        handle.checkout().changed_paths(),
        0,
        "published by the build"
    );
}
