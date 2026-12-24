//! How often a route bind compares a bound checkout with the disk, and what it
//! answers from when Git or the disk is late.

use super::*;
use crate::data_layer::checkout::source_work_for_test;
#[allow(unused_imports)]
use aft_engine::test_bridge::display_data::{
    AppContextTestExt as _, IndexHost as _, RetrySlotTestExt as _,
};

struct Project {
    ctx: Arc<AppContext>,
    root: PathBuf,
    storage: PathBuf,
    drain: Option<Drain>,
    _temp: tempfile::TempDir,
}

impl Project {
    /// A repository that nothing has bound yet.
    fn unbound() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(temp.path()).unwrap();
        let (root, storage) = (base.join("repo"), base.join("storage"));
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(&storage).unwrap();
        fs::write(root.join("src/lib.rs"), "pub fn original() {}\n").unwrap();
        let git = |args: &[&str]| {
            let mut command = std::process::Command::new("git");
            crate::test_env::apply_hermetic_git_env(command.current_dir(&root));
            assert!(command.args(args).status().unwrap().success());
        };
        git(&["init", "--quiet"]);
        git(&["add", "."]);
        git(&[
            "-c",
            "user.name=AFT Test",
            "-c",
            "user.email=aft@example.test",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--quiet",
            "-m",
            "fixture",
        ]);
        let ctx = Arc::new(crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            Config {
                storage_dir: Some(storage.clone()),
                ..Config::default()
            },
        ));
        Self {
            ctx,
            root,
            storage,
            drain: None,
            _temp: temp,
        }
    }

    /// A bound root whose first build has finished.
    fn bound() -> Self {
        let project = Self::unbound();
        project.configure("first");
        project.tail();
        project.settle();
        assert!(project.ctx.data_checkout().unwrap().view().is_some());
        project
    }

    /// The part of a route bind that runs before its reply.
    fn configure(&self, session: &str) {
        let response = handle_configure(
            &RawRequest {
                id: "bind".to_string(),
                command: "configure".to_string(),
                lsp_hints: None,
                session_id: Some(session.to_string()),
                params: json!({
                    "project_root": self.root,
                    "harness": "opencode",
                    "storage_dir": self.storage,
                    "config": [{
                        "tier": "user",
                        "source": "/u/aft.jsonc",
                        "doc": json!({
                            "indexes": { "trigram": true, "semantic": false, "callgraph": true },
                        }).to_string(),
                    }],
                }),
            },
            &self.ctx,
        );
        assert!(response.success, "{response:?}");
        // The command dispatch does this for the daemon's binds too.
        crate::runtime_drain::standalone_root_configured(&self.ctx);
    }

    /// The configure tail, as the daemon's maintenance runs it after a bind.
    fn tail(&self) {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            drain_deferred_configure_maintenance(&self.ctx);
            if self.ctx.data_checkout().is_some() {
                break;
            }
            // Git answered too late for the bind, which goes on without an
            // index until the repeated question is answered.
            assert!(Instant::now() < deadline, "the checkout never opened");
            thread::sleep(Duration::from_millis(20));
        }
        crate::data_layer::runtime::root_bound(self.ctx.as_ref());
    }

    /// A bound root as the daemon holds it: its background work runs on an
    /// executor, and its watcher runs and is drained on a thread of its own.
    fn watched() -> Self {
        let mut project = Self::bound();
        let executor = crate::context::Executor::new();
        let root = crate::path_identity::ProjectRootId::from_path(&project.root).unwrap();
        assert!(executor.register_actor(root, Arc::clone(&project.ctx)));
        project.ctx.mark_subc_bound();
        project.drain = Some(Drain::start(Arc::clone(&project.ctx), executor));
        let deadline = Instant::now() + Duration::from_secs(60);
        while project.ctx.watcher_coverage().is_none() {
            assert!(Instant::now() < deadline, "the watcher did not start");
            thread::sleep(Duration::from_millis(10));
        }
        // The first bind after the watcher started compares every file.
        project.bind("watched");
        project.settle();
        project
    }

    fn bind(&self, session: &str) {
        self.configure(session);
        self.tail();
    }

    fn comparisons(&self) -> usize {
        source_work_for_test(&self.root).comparisons
    }

    fn write(&self, relative: &str, text: &str) {
        let path = self.root.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    /// The view a call-graph query sent now answers from.
    fn answer(&self) -> crate::data_layer::checkout::CheckoutView {
        use crate::data_layer::runtime::Fresh;
        match self.ctx.data_checkout().unwrap().fresh_callgraph_view() {
            Fresh::Ready(view) => view,
            Fresh::Building => panic!("the call graph is still building"),
            Fresh::Failed(failure) => panic!("the call graph failed: {}", failure.error),
        }
    }

    fn settle(&self) {
        self.ctx
            .data_checkout()
            .unwrap()
            .wait_for_memory_profile_idle_for_test();
    }

    fn scans(&self) -> usize {
        source_work_for_test(&self.root).scans
    }
}

/// Moves or deletes a project's folder. Windows refuses that while a Git
/// process that is still running, or a virus scanner, has a file in it open, so
/// it's tried again until they are done.
fn once_released(change: impl Fn() -> std::io::Result<()>) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while let Err(error) = change() {
        assert!(cfg!(windows) && Instant::now() < deadline, "{error}");
        thread::sleep(Duration::from_millis(20));
    }
}

/// Drains the watcher as the daemon's maintenance does.
struct Drain {
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
    _executor: crate::context::Executor,
}

impl Drain {
    fn start(ctx: Arc<AppContext>, executor: crate::context::Executor) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        let thread = thread::spawn(move || {
            while !stopped.load(Ordering::SeqCst) {
                crate::runtime_drain::drain_watcher_events_bounded(
                    &ctx,
                    crate::runtime_drain::WATCHER_PATH_DRAIN_BATCH_CAP,
                );
                thread::sleep(Duration::from_millis(20));
            }
        });
        Self {
            stop,
            thread: Some(thread),
            _executor: executor,
        }
    }
}

impl Drain {
    fn halt(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for Drain {
    fn drop(&mut self) {
        self.halt();
    }
}

#[test]
fn the_first_bind_of_a_project_takes_its_todo_count_when_its_build_ends() {
    use crate::inspect::Tier2TriggerReason;
    let _git_env = crate::test_env::hermetic_git_env_guard();
    let project = Project::unbound();
    project.write("src/later.rs", "// TODO: later\npub fn later() {}\n");
    let executor = crate::context::Executor::new();
    let root = crate::path_identity::ProjectRootId::from_path(&project.root).unwrap();
    assert!(executor.register_actor(root, Arc::clone(&project.ctx)));
    project.ctx.mark_subc_bound();
    // The configure tail runs before a build of any size ends.
    let held = aft_engine::test_bridge::display_data::data_layer::runtime::hold_builds_for_test(
        &project.root,
    );
    project.bind("first");
    drop(held);
    let deadline = Instant::now() + Duration::from_secs(30);
    // Without the end of the build to start it, it waits 90 seconds.
    let started = loop {
        if let Some(reason) = project
            .ctx
            .tick_tier2_refresh_scheduler_at(Instant::now(), 0)
        {
            break reason;
        }
        assert!(Instant::now() < deadline, "no TODO count was started");
        thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(started, Tier2TriggerReason::Pull);
    while project.ctx.status_bar_count_values().todos != Some(1) {
        assert!(Instant::now() < deadline, "the TODO count did not arrive");
        crate::runtime_drain::drain_inspect_events(&project.ctx);
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn a_file_written_just_before_a_rebind_is_in_the_next_answer() {
    const BINDS: usize = 10;
    let _git_env = crate::test_env::hermetic_git_env_guard();
    let mut project = Project::watched();
    // The daemon can have no worker free to drain the watcher while the
    // query waits.
    project.drain.as_mut().unwrap().halt();
    let before = project.comparisons();
    for bind in 0..BINDS {
        let file = format!("src/added{bind}.rs");
        project.write(&file, &format!("pub fn added{bind}() {{}}\n"));
        project.configure(&format!("bind-{bind}"));
        assert!(project.answer().callgraph_has_file(&file), "{file}");
        project.tail();
    }
    project.settle();
    // A bind compares every file when the watcher is slow to report the
    // marker file it waits for, which a busy host can cause now and then.
    assert!(
        project.comparisons() - before < BINDS / 2,
        "the watcher proves the files unchanged"
    );
}

#[test]
fn a_bind_after_an_unbind_compares_every_file() {
    let _git_env = crate::test_env::hermetic_git_env_guard();
    let project = Project::watched();
    let before = project.comparisons();
    project.ctx.mark_subc_unbound();
    project.write("src/unbound.rs", "pub fn unbound() {}\n");
    project.configure("again");
    project.ctx.mark_subc_bound();
    project.tail();
    assert!(project.answer().callgraph_has_file("src/unbound.rs"));
    project.settle();
    assert!(project.comparisons() > before);
}

#[test]
fn a_route_bind_compares_the_files_once() {
    const BINDS: usize = 5;
    let _git_env = crate::test_env::hermetic_git_env_guard();
    let project = Project::bound();
    for tail_waits_for_the_comparison in [true, false] {
        let before = project.scans();
        for bind in 0..BINDS {
            project.configure(&format!("{tail_waits_for_the_comparison}-{bind}"));
            if tail_waits_for_the_comparison {
                project.settle();
            }
            project.tail();
            project.settle();
        }
        assert_eq!(
            project.scans() - before,
            BINDS,
            "tail waits: {tail_waits_for_the_comparison}"
        );
    }
}

/// An unchanged bind must not ask Git again while a background retry does:
/// it would need the root for itself, and every bind behind it would wait.
#[test]
fn a_bind_during_a_git_retry_is_answered_from_the_last_bind() {
    use crate::provisional_identity_retry::poll;
    use crate::root_identity::key::bind_git;
    use aft_engine::test_bridge::display_data::provisional_identity_retry::with_timing_for_test;

    let _git_env = crate::test_env::hermetic_git_env_guard();
    for replaced in [false, true] {
        let project = Project::unbound();
        let ctx = &project.ctx;
        with_timing_for_test(Duration::ZERO, Duration::from_secs(600), || {
            bind_git::expired_for_test(|| project.configure("first"));
            drain_deferred_configure_maintenance_yielding(ctx);
            assert!(ctx.artifact_identity_provisional());
            assert!(poll(ctx).is_none(), "the first poll only starts Git");
            let generation = ctx.configure_generation();
            let asked = ctx.worktree_bridge_probe_spawns_for_test();

            project.configure("second");
            assert_eq!(ctx.configure_generation(), generation);
            assert_eq!(ctx.worktree_bridge_probe_spawns_for_test(), asked);
            assert!(ctx.has_configure_session_binding(&project.root, "second"));
            assert!(ctx.artifact_identity_provisional());
            assert_eq!(
                ctx.provisional_identity_retry().attempts_for_test(),
                Some(1),
                "the bind started the retry over"
            );

            if replaced {
                let other = Project::unbound();
                let git = |root: &Path, args: &[&str]| {
                    let mut command = std::process::Command::new("git");
                    crate::test_env::apply_hermetic_git_env(command.current_dir(root));
                    assert!(command.args(args).status().unwrap().success());
                };
                // Another root commit makes it another repository.
                git(
                    &other.root,
                    &[
                        "-c",
                        "user.name=AFT Test",
                        "-c",
                        "user.email=aft@example.test",
                        "-c",
                        "commit.gpgsign=false",
                        "commit",
                        "--quiet",
                        "--amend",
                        "-m",
                        "another repository",
                    ],
                );
                let git_folder = project.root.join(".git");
                once_released(|| fs::rename(&git_folder, project.root.join("old-git")));
                once_released(|| fs::rename(other.root.join(".git"), &git_folder));
                project.configure("third");
            }

            let deadline = Instant::now() + Duration::from_secs(60);
            while ctx.artifact_identity_provisional() {
                assert!(Instant::now() < deadline, "{:?}", ctx.degraded_reasons());
                drain_deferred_configure_maintenance(ctx);
                thread::sleep(Duration::from_millis(10));
            }
            let fresh = tempfile::tempdir().unwrap();
            let expected = crate::root_identity::key::artifact_cache_key_for_bind_profiled(
                &project.root,
                &project.root,
                fresh.path(),
                None,
                &mut Default::default(),
            )
            .unwrap();
            assert_eq!(ctx.cached_artifact_cache_key(&project.root), expected);
            assert!(ctx.data_checkout().is_some());
        });
    }
}

/// A person can put another repository in place, or delete the project, while
/// AFT has it bound and watches it. Windows refuses to rename a folder while a
/// folder below it is open, so the watch must not hold one.
#[test]
fn the_folders_of_a_watched_project_can_be_moved_and_deleted() {
    let _git_env = crate::test_env::hermetic_git_env_guard();
    let project = Project::watched();
    let git_folder = project.root.join(".git");
    let old = project.root.join("old-git");
    once_released(|| fs::rename(&git_folder, &old));
    once_released(|| fs::rename(&old, &git_folder));
    once_released(|| fs::remove_dir_all(&git_folder));
    assert!(!git_folder.exists());

    let moved = project.root.with_file_name("moved");
    once_released(|| fs::rename(&project.root, &moved));
    once_released(|| fs::remove_dir_all(&moved));
    assert!(!moved.exists());
}

/// A folder of repositories stays one when the disk is too slow to show a
/// repository within configure's short look. Otherwise an unchanged bind
/// would set the root up again and index the whole folder.
#[test]
fn a_slow_look_at_a_known_parent_folder_changes_nothing() {
    use crate::parent_search as parent;

    let _git_env = crate::test_env::hermetic_git_env_guard();
    let project = Project::unbound();
    // The repository is one level down, behind a plain folder.
    let folder = project.root.with_file_name("folder");
    fs::create_dir_all(folder.join("a-plain-folder")).unwrap();
    fs::rename(&project.root, folder.join("repo")).unwrap();
    fs::rename(&folder, &project.root).unwrap();
    let ctx = &project.ctx;
    project.configure("first");
    let deadline = Instant::now() + Duration::from_secs(30);
    // The first look can also be cut short on a busy host.
    while !parent::held_by(ctx, &project.root) {
        assert!(
            Instant::now() < deadline,
            "the parent session never started"
        );
        project.configure("first");
    }
    assert!(!ctx.config().indexes.trigram);
    let generation = ctx.configure_generation();

    parent::set_discovery_entry_delay(&project.root, Duration::from_millis(500));
    project.configure("slow disk");
    parent::set_discovery_entry_delay(&project.root, Duration::ZERO);
    assert_eq!(ctx.configure_generation(), generation);
    assert!(!ctx.config().indexes.trigram);
    assert!(parent::held_by(ctx, &project.root));

    // A look that finishes still finds a real change.
    fs::remove_dir_all(project.root.join("repo")).unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while !ctx.config().indexes.trigram {
        assert!(
            Instant::now() < deadline,
            "the folder stayed a parent folder"
        );
        project.configure("no repository left");
    }
    assert!(ctx.configure_generation() > generation);
}
