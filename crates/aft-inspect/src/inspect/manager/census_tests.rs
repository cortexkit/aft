//! A request's checks compare stored rows with its opening census. Files are
//! changed here behind that census to show which of the two a check read.

use super::*;
use crate::config::Config;
use crate::inspect::inventory::InspectInventory;
use crate::parser::SymbolCache;
use std::sync::RwLock;

const CATEGORY: InspectCategory = InspectCategory::Duplicates;
const WAIT: Duration = Duration::from_secs(60);

struct Project {
    _dir: tempfile::TempDir,
    manager: Arc<InspectManager>,
    snapshot: InspectSnapshot,
    file: PathBuf,
}

impl Project {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = crate::path_identity::canonicalize_normalized(dir.path());
        let snapshot = InspectSnapshot::new(
            root.clone(),
            root.join(".aft-cache/inspect"),
            Arc::new(Config {
                project_root: Some(root.clone()),
                ..Config::default()
            }),
            Arc::new(RwLock::new(SymbolCache::new())),
        );
        let project = Self {
            _dir: dir,
            manager: Arc::new(InspectManager::new()),
            snapshot,
            file: root.join("lib.rs"),
        };
        project.write("fn alpha() {}\n", 1);
        project
    }

    fn write(&self, text: &str, mtime: i64) {
        std::fs::write(&self.file, text).unwrap();
        let mtime = filetime::FileTime::from_unix_time(1_700_000_000 + mtime, 0);
        filetime::set_file_mtime(&self.file, mtime).unwrap();
    }

    fn census(&self) -> Arc<InspectInventory> {
        let mut census = InspectInventory::collect(&self.snapshot.project_root, || true);
        let stamps = census
            .sources
            .iter()
            .map(|file| (file.clone(), SourceStamp::collect(file).unwrap()))
            .collect::<Vec<_>>();
        census.record_census(&stamps);
        Arc::new(census)
    }

    fn run(&self) -> InspectScanSuccess {
        self.manager
            .tier2_run_with_reuse_result(self.snapshot.clone(), CATEGORY, None)
            .outcome
            .unwrap()
    }

    fn read(&self) -> JobOutcome {
        self.manager.tier2_read_cached_readonly(
            self.snapshot.clone(),
            CATEGORY,
            JobScope::for_project(&self.snapshot.project_root),
        )
    }
}

#[test]
fn checks_compare_rows_with_the_census_instead_of_reading_the_files_again() {
    let project = Project::new();
    project.run();
    let _census = project.census().install();
    // The request's closing census reports this edit; the checks must not
    // spend another stat per file to find it first.
    project.write("fn alpha() {}\nfn beta() {}\n", 2);
    assert!(project.run().scanned_files.is_empty());
    assert!(matches!(project.read(), JobOutcome::Fresh { .. }));
}

#[test]
fn a_row_the_census_does_not_match_is_compared_by_content() {
    let project = Project::new();
    project.run();

    project.write("fn alpha() {}\n", 2);
    {
        let _census = project.census().install();
        assert!(matches!(project.read(), JobOutcome::Fresh { .. }));
        assert!(project.run().scanned_files.is_empty());
    }

    project.write("fn gamma() {}\n", 3);
    let _census = project.census().install();
    assert!(matches!(project.read(), JobOutcome::Stale { .. }));
    assert_eq!(project.run().scanned_files, [project.file.clone()]);
}

#[cfg(unix)]
#[test]
fn a_census_sees_an_edit_that_keeps_size_and_modification_time() {
    let project = Project::new();
    project.run();
    project.write("fn gamma() {}\n", 1);
    let _census = project.census().install();
    assert!(matches!(project.read(), JobOutcome::Stale { .. }));
    assert_eq!(project.run().scanned_files, [project.file.clone()]);
}

#[test]
fn a_pass_without_a_census_reads_the_files_itself() {
    let project = Project::new();
    project.run();
    // The listing a background job installs names the files without states.
    let listing = Arc::new(InspectInventory::collect(
        &project.snapshot.project_root,
        || true,
    ));
    let _listing = listing.install();
    project.write("fn alpha() {}\nfn beta() {}\n", 2);
    assert!(matches!(project.read(), JobOutcome::Stale { .. }));
    assert_eq!(project.run().scanned_files, [project.file.clone()]);
}

/// Registers a caller that has `census` on its own thread. The receiver gets
/// whether that caller has to start a flight, once it is admitted.
fn register(project: &Project, census: Option<Arc<InspectInventory>>) -> Receiver<bool> {
    let manager = Arc::clone(&project.manager);
    let (admitted, admission) = bounded(1);
    std::thread::spawn(move || {
        let _census = census.as_ref().map(|census| census.install());
        let (tx, _rx) = bounded(1);
        let key = JobKey::for_project_category(CATEGORY);
        let _ = admitted.send(manager.register_tier2_reuse_waiter(&key, tx).unwrap());
    });
    admission
}

#[test]
fn a_caller_only_joins_a_flight_whose_census_agrees_with_its_own() {
    let project = Project::new();
    let key = JobKey::for_project_category(CATEGORY);
    let finish = || {
        let waiters = project.manager.take_waiters(&key, None).unwrap();
        waiters.len()
    };
    let old = project.census();
    let same = project.census();
    assert!(register(&project, Some(Arc::clone(&old)))
        .recv_timeout(WAIT)
        .unwrap());
    assert!(
        !register(&project, Some(same)).recv_timeout(WAIT).unwrap(),
        "an equal census joins the running flight"
    );

    project.write("fn alpha() {}\nfn beta() {}\n", 2);
    let deferred = |count| {
        let deadline = Instant::now() + WAIT;
        while project.manager.in_flight.lock().unwrap()[&key]
            .deferred_reuse_waiters
            .len()
            != count
        {
            assert!(Instant::now() < deadline, "the caller never waited");
            std::thread::yield_now();
        }
    };
    let edited = register(&project, Some(project.census()));
    deferred(1);
    let without_census = register(&project, None);
    deferred(2);

    assert_eq!(finish(), 2);
    assert!(
        edited.recv_timeout(WAIT).unwrap(),
        "the caller that saw the edit starts its own flight"
    );
    deferred(1);
    assert!(
        without_census.try_recv().is_err(),
        "a caller without a census waits for that flight too"
    );
    assert_eq!(finish(), 1);
    assert!(without_census.recv_timeout(WAIT).unwrap());
    assert_eq!(finish(), 1);
}
