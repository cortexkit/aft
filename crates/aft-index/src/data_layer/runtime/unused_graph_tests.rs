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
fn binds_leave_a_worker_roots_graph_alone_until_its_first_use() {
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

    // Used once, the root is brought up to date by its binds as before.
    restarted.change("after_the_first_use");
    bind_again(&handle);
    wait_until(|| !pending(handle.checkout()));
    assert_eq!(refreshes(&handle), 2);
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
