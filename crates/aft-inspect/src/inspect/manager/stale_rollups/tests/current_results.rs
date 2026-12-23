//! Scoped requests over current rows share one whole-project result, also when
//! whole-project requests run in between.

use super::*;

const CATEGORIES: [InspectCategory; 4] = [
    InspectCategory::UnusedExports,
    InspectCategory::Cycles,
    InspectCategory::Duplicates,
    InspectCategory::Complexity,
];

struct Project {
    _dir: tempfile::TempDir,
    snapshot: InspectSnapshot,
    memoized: InspectManager,
    uncached: InspectManager,
}

impl Project {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = crate::inspect::job::canonicalize_normalized(dir.path());
        let project = Self {
            snapshot: InspectSnapshot::new(
                root.clone(),
                root.join(".aft-cache/inspect"),
                Arc::new(Config::default()),
                Arc::new(RwLock::new(SymbolCache::new())),
            ),
            memoized: InspectManager::new(),
            uncached: without_memo(),
            _dir: dir,
        };
        project.write("package.json", r#"{"private":true}"#);
        project.write("left/a.ts", &format!("import '../right/b';\n{}", busy(1)));
        project.write("right/b.ts", &format!("import '../left/a';\n{}", busy(1)));
        project.write("right/c.ts", &busy(2));
        project
    }

    fn write(&self, relative: &str, text: &str) {
        let path = self.snapshot.project_root.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn run_whole_project(&self, category: InspectCategory) {
        self.memoized
            .tier2_run_with_reuse_result(self.snapshot.clone(), category, None)
            .outcome
            .unwrap();
    }

    fn last_run(&self, category: InspectCategory) -> i64 {
        InspectCache::open_readonly(
            self.snapshot.inspect_dir.clone(),
            self.snapshot.project_root.clone(),
        )
        .unwrap()
        .unwrap()
        .last_full_run(category)
        .unwrap()
        .unwrap()
    }

    /// The memoized replies for a file and a folder, after comparing each with
    /// a reply worked out from the rows, and the entry both came from.
    fn scoped(&self, category: InspectCategory) -> ([JobOutcome; 2], Arc<Entry>) {
        let root = &self.snapshot.project_root;
        let outcomes = ["left/a.ts", "right"].map(|path| {
            let scope = JobScope::from_roots(root, vec![root.join(path)]);
            let read = |manager: &InspectManager| {
                manager.tier2_read_cached_readonly(self.snapshot.clone(), category, scope.clone())
            };
            let outcome = read(&self.memoized);
            assert_eq!(
                serde_json::to_vec(&outcome).unwrap(),
                serde_json::to_vec(&read(&self.uncached)).unwrap(),
                "{category} {path}"
            );
            outcome
        });
        let checkout = self.memoized.stale_rollups.checkout.lock().unwrap();
        let entry = Arc::clone(&checkout.as_ref().unwrap().entries[&category]);
        (outcomes, entry)
    }
}

/// An unused export complex and long enough to be reported when duplicated.
fn busy(seed: usize) -> String {
    let branches = (0..30)
        .map(|index| {
            format!("  if (value > {index}) {{ total += value * {seed} + {index}; calls.push(total); }}\n")
        })
        .collect::<String>();
    format!("export function busy(value: number) {{\n  let total = 0;\n  const calls: number[] = [];\n{branches}  return calls;\n}}\n")
}

fn assert_current(outcomes: &[JobOutcome; 2]) {
    for outcome in outcomes {
        assert!(matches!(outcome, JobOutcome::Fresh { .. }), "{outcome:?}");
    }
}

#[test]
fn scoped_requests_share_a_result_across_whole_project_requests() {
    for category in CATEGORIES {
        let project = Project::new();
        project.run_whole_project(category);
        let (first, entry) = project.scoped(category);
        assert_current(&first);
        assert!(
            first
                .iter()
                .any(|outcome| outcome.payload().unwrap()["count"] != 0),
            "{category}: {first:#?}"
        );

        let before = project.last_run(category);
        project.run_whole_project(category);
        assert!(
            project.last_run(category) > before,
            "{category}: the run is recorded"
        );
        let (_, again) = project.scoped(category);
        assert!(
            Arc::ptr_eq(&entry, &again),
            "{category}: recording a run that found nothing new keeps the result"
        );

        // The rows now hold old text: the reply must not be a current one.
        project.write("right/c.ts", "export const changed = 1;\n");
        let (stale, _) = project.scoped(category);
        assert!(
            stale
                .iter()
                .all(|outcome| matches!(outcome, JobOutcome::Stale { .. })),
            "{category}: {stale:?}"
        );
        project.run_whole_project(category);
        let (edited, after_edit) = project.scoped(category);
        assert_current(&edited);
        assert!(!Arc::ptr_eq(&entry, &after_edit), "{category}: new rows");

        fs::remove_file(project.snapshot.project_root.join("right/b.ts")).unwrap();
        let (stale, _) = project.scoped(category);
        assert!(
            !matches!(stale[0], JobOutcome::Fresh { .. }),
            "{category}: {stale:?}"
        );
        project.run_whole_project(category);
        let (removed, after_removal) = project.scoped(category);
        assert_current(&removed);
        assert!(!Arc::ptr_eq(&after_edit, &after_removal), "{category}");
    }
}

/// A project whose call graph is published, so dead code reads a kept graph.
struct PublishedProject {
    project: Project,
    checkout: Arc<crate::data_layer::runtime::DataCheckout>,
    _storage: tempfile::TempDir,
}

impl PublishedProject {
    fn new(project: Project) -> Self {
        let root = &project.snapshot.project_root;
        let storage = tempfile::tempdir().unwrap();
        let checkout =
            crate::data_layer::runtime::DataCheckout::open(root, storage.path(), None).unwrap();
        let deadline = Instant::now() + Duration::from_secs(60);
        while !checkout
            .view()
            .is_some_and(|view| view.status().callgraph_published)
        {
            assert!(Instant::now() < deadline, "the checkout never published");
            std::thread::sleep(Duration::from_millis(20));
        }
        project.memoized.bind_data_checkout(root, &checkout);
        Self {
            project,
            checkout,
            _storage: storage,
        }
    }

    fn read_with(&self, manager: &InspectManager, folders: &[&str]) -> Value {
        let root = &self.project.snapshot.project_root;
        let outcome = manager.tier2_read_cached_readonly(
            self.project.snapshot.clone(),
            InspectCategory::DeadCode,
            JobScope::from_roots(
                root,
                folders.iter().map(|folder| root.join(folder)).collect(),
            ),
        );
        assert!(matches!(outcome, JobOutcome::Fresh { .. }), "{outcome:?}");
        outcome.payload().unwrap().clone()
    }

    fn read(&self, folders: &[&str]) -> Value {
        self.read_with(&self.project.memoized, folders)
    }

    /// Reads the graph kept on disk: a new manager holds no earlier result.
    fn read_from_disk(&self, folders: &[&str]) -> Value {
        let manager = InspectManager::new();
        manager.bind_data_checkout(&self.project.snapshot.project_root, &self.checkout);
        self.read_with(&manager, folders)
    }

    fn kept_bytes(&self) -> u64 {
        let results = &self.project.memoized.stale_rollups;
        results.dead_code().estimated_bytes()
    }
}

#[test]
fn dead_code_keeps_its_result_until_the_call_graph_changes() {
    let published = PublishedProject::new(Project::new());
    let project = &published.project;
    project.run_whole_project(InspectCategory::DeadCode);
    let first = published.read(&["right"]);
    assert_eq!(first, published.read_from_disk(&["right"]));
    assert!(published.kept_bytes() > 0);
    assert!(project.memoized.stale_rollups.estimated_bytes() >= published.kept_bytes());
    assert_eq!(published.read(&["right"]), first);

    project.write("right/c.ts", "export function another() { return 1; }\n");
    published
        .checkout
        .note_paths(&[project.snapshot.project_root.join("right/c.ts")]);
    project.run_whole_project(InspectCategory::DeadCode);
    let edited = published.read(&["right"]);
    assert_ne!(edited, first);
    assert_eq!(edited, published.read_from_disk(&["right"]));

    project.memoized.evict_idle_caches();
    assert_eq!(published.kept_bytes(), 0);
}

/// The kept graph is named by a manifest's size and modification time, not its
/// content, so this edit makes `left` a product folder under the same name.
#[test]
fn dead_code_ranks_a_kept_result_again_when_project_roles_change() {
    const MANIFEST: &str = "left/package.json";
    let folders = ["left", "right"];
    let files = |payload: &Value| {
        let items = payload["items"].as_array().unwrap();
        items
            .iter()
            .map(|item| item["file"].as_str().unwrap().to_string())
            .collect::<Vec<_>>()
    };
    let project = Project::new();
    project.write(MANIFEST, r#"{"private":true,"name":"missing.js"}"#);
    let published = PublishedProject::new(project);
    let project = &published.project;
    project.run_whole_project(InspectCategory::DeadCode);
    let tooling = published.read(&folders);
    assert!(published.kept_bytes() > 0);
    assert_eq!(
        files(&tooling),
        ["right/b.ts", "right/c.ts", "left/a.ts"],
        "{tooling:#}"
    );

    let manifest = project.snapshot.project_root.join(MANIFEST);
    let modified =
        filetime::FileTime::from_last_modification_time(&fs::metadata(&manifest).unwrap());
    project.write(MANIFEST, r#"{"private":true,"main":"missing.js"}"#);
    filetime::set_file_mtime(&manifest, modified).unwrap();
    published.checkout.note_paths(&[manifest]);
    project.run_whole_project(InspectCategory::DeadCode);
    let product = published.read(&folders);
    assert_eq!(files(&product), ["left/a.ts", "right/b.ts", "right/c.ts"]);
    assert_eq!(product, published.read_from_disk(&folders));
}

#[test]
fn a_database_without_a_revision_still_drops_results_with_every_commit() {
    let category = InspectCategory::Duplicates;
    let project = Project::new();
    project.run_whole_project(category);
    let open = || {
        InspectCache::open_readonly(
            project.snapshot.inspect_dir.clone(),
            project.snapshot.project_root.clone(),
        )
        .unwrap()
        .unwrap()
    };
    let reader = open();
    assert!(matches!(
        reader.results_version().unwrap(),
        ResultsVersion::Revision(_)
    ));
    let old = rusqlite::Connection::open(reader.sqlite_path()).unwrap();
    let triggers = old
        .prepare("SELECT name FROM sqlite_master WHERE type = 'trigger'")
        .unwrap()
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(triggers.len(), 6, "{triggers:?}");
    for trigger in triggers {
        old.execute_batch(&format!("DROP TRIGGER {trigger}"))
            .unwrap();
    }
    old.execute_batch("DROP TABLE tier2_results_revision")
        .unwrap();

    let before = reader.results_version().unwrap();
    assert!(matches!(before, ResultsVersion::AnyCommit(_)));
    let (_, entry) = project.scoped(category);
    old.execute(
        "UPDATE tier2_meta SET last_full_run = last_full_run + 1 WHERE category = ?1",
        [category.as_str()],
    )
    .unwrap();
    assert_ne!(reader.results_version().unwrap(), before);
    let (_, after) = project.scoped(category);
    assert!(!Arc::ptr_eq(&entry, &after));
}
