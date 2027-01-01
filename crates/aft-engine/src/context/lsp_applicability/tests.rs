//! When the background applicability walks start. Waits are set to an hour, so a
//! walk that starts within a test was let go, never merely slow to be held.

use super::*;
use crate::lsp::manager::{applicability_metrics, walk_applicable_area};
use crate::watcher_filter::WatcherThreadHandle;

const NEVER: Duration = Duration::from_secs(3600);

struct Fixture {
    ctx: Arc<AppContext>,
    config: Config,
    root: PathBuf,
    _dir: tempfile::TempDir,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let root = crate::path_identity::canonicalize_normalized(dir.path());
    let ctx = Arc::new(AppContext::new(
        Box::new(crate::parser::TreeSitterProvider::new()),
        Config::default(),
    ));
    let fixture = Fixture {
        ctx,
        config: Config {
            project_root: Some(root.clone()),
            ..Config::default()
        },
        root,
        _dir: dir,
    };
    fixture.waits(|waits| {
        *waits = ApplicabilityWaits {
            settle: NEVER,
            settle_at_most: NEVER,
            watcher_at_most: NEVER,
        };
    });
    fixture
}

impl Fixture {
    fn progress(&self) -> &ProjectApplicabilityProgress {
        &self.ctx.project_applicability.progress
    }

    fn waits(&self, change: impl FnOnce(&mut ApplicabilityWaits)) {
        self.progress()
            .update_refresh(|refresh| change(&mut refresh.waits));
    }

    fn started(&self) -> usize {
        self.progress().scans.lock().started
    }

    /// Waits for the walk without asking for it, which would start it at once.
    fn finished_unasked(&self) {
        let deadline = Instant::now() + Duration::from_secs(60);
        while self.ctx.project_applicability_walk_running() {
            assert!(Instant::now() < deadline, "the walk never ran");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn held_back(&self) -> bool {
        self.progress().refresh.lock().pending.is_some()
    }

    fn write(&self, path: &str, text: &str) -> PathBuf {
        let path = self.root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, text).unwrap();
        path
    }

    /// A report of a language server, whose counts the status bar shows.
    fn report_diagnostics(&self) {
        self.ctx
            .lsp()
            .diagnostics_store_mut_for_test()
            .publish_with_kind(
                crate::lsp::registry::ServerKind::Python,
                self.root.join("reported.py"),
                Vec::new(),
            );
    }

    fn walk_finds_rust(&self) -> bool {
        // Readers use the published configuration. Publishing gives a test its
        // own storage folder, which is part of the walk cache's key when
        // downloaded grammars are compiled in.
        let config = self.ctx.config();
        let walk = walk_applicable_area(&self.root, None, &config, None).unwrap();
        !self
            .ctx
            .lsp()
            .classify_applicable_servers(walk, &config)
            .server_keys
            .is_empty()
    }

    /// Installs a watcher runtime whose operating system watch is not attached.
    fn install_watcher(&self) -> ProjectWatcherStart {
        let startup = self
            .ctx
            .expect_project_watcher(
                self.ctx.configure_generation(),
                self.ctx.watcher_gap_epoch(),
            )
            .unwrap();
        assert!(startup.claim());
        let start = self.ctx.project_watcher_start(&self.root, startup);
        let (_events, receiver) = crossbeam_channel::unbounded();
        let shutdown = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&shutdown);
        let thread = std::thread::spawn(move || {
            while !stop.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        start.installing();
        self.ctx
            .install_watcher_runtime(receiver, WatcherThreadHandle::new(shutdown, thread));
        start.installed();
        start
    }
}

#[test]
fn a_new_roots_first_walk_starts_once_its_watcher_reports_changes() {
    let fixture = fixture();
    fixture.ctx.set_config(fixture.config.clone());
    let watcher = fixture.install_watcher();
    fixture.ctx.project_watcher_start_decided();
    // Nothing reports these files, so only a later walk can find them.
    fixture.write("Cargo.toml", "[package]\nname = \"late\"\n");
    fixture.write("src/lib.rs", "pub fn late() {}\n");
    assert!(fixture.held_back());
    assert_eq!(fixture.started(), 0);

    watcher.attached();
    fixture.finished_unasked();
    assert_eq!(fixture.started(), 1);
    assert_eq!(applicability_metrics(&fixture.root).full_walks, 1);
    // The walk stays valid: the next reader does not walk again.
    assert!(fixture.walk_finds_rust());
    assert_eq!(applicability_metrics(&fixture.root).full_walks, 1);
}

#[test]
fn a_walk_made_while_the_watcher_attaches_is_not_kept() {
    let fixture = fixture();
    fixture.ctx.set_config(fixture.config.clone());
    let watcher = fixture.install_watcher();
    // An inspect cannot wait for the watcher and walks now.
    assert!(!fixture.walk_finds_rust());
    fixture.write("Cargo.toml", "[package]\nname = \"late\"\n");
    fixture.write("src/lib.rs", "pub fn late() {}\n");
    watcher.attached();
    assert!(
        fixture.walk_finds_rust(),
        "a file written before the watcher attached was missed"
    );
}

/// Whether status calls the project's diagnostics complete. No server runs in
/// these tests, so it may only while the stored result names none.
fn diagnostics_complete(fixture: &Fixture) -> bool {
    fixture.ctx.lsp().project_diagnostics_authority().0
}

#[test]
fn a_walk_that_ended_before_the_watcher_attached_is_followed_by_one_more() {
    // The walk goes first for a caller that waits, or because the watcher takes
    // longer than the walk waits for it. The one that follows is made for the
    // counts of a language server, or once somebody asks.
    for (watcher_at_most, caller_waits, reported) in [
        (NEVER, true, true),
        (Duration::from_millis(10), false, true),
        (NEVER, true, false),
        (Duration::from_millis(10), false, false),
    ] {
        let fixture = fixture();
        fixture.waits(|waits| waits.watcher_at_most = watcher_at_most);
        fixture.ctx.set_config(fixture.config.clone());
        let watcher = fixture.install_watcher();
        if caller_waits {
            assert!(fixture
                .ctx
                .wait_for_project_applicability(Duration::from_secs(60)));
        } else {
            fixture.finished_unasked();
        }
        assert_eq!(fixture.started(), 1);
        assert!(diagnostics_complete(&fixture));
        if reported {
            fixture.report_diagnostics();
        }
        // Written before anything reports changes, so no event names them.
        fixture.write("Cargo.toml", "[package]\nname = \"late\"\n");
        fixture.write("src/lib.rs", "pub fn late() {}\n");

        watcher.attached();
        fixture.finished_unasked();
        if !reported {
            assert_eq!(fixture.started(), 1, "nobody reads another walk");
            assert!(fixture
                .ctx
                .wait_for_project_applicability(Duration::from_secs(60)));
        }
        assert_eq!(fixture.started(), 2);
        assert!(
            !diagnostics_complete(&fixture),
            "status still reads the walk that missed the files"
        );
    }
}

#[test]
fn a_root_without_a_watcher_is_walked_once_that_is_known() {
    let known: [fn(&Fixture); 3] = [
        // Configure went past the point where it starts one.
        |fixture| fixture.ctx.project_watcher_start_decided(),
        // The operating system refused the watch.
        |fixture| fixture.install_watcher().failed(),
        // Nobody ever says so.
        |fixture| {
            fixture.waits(|waits| waits.watcher_at_most = Duration::from_millis(10));
            fixture.ctx.set_config(fixture.config.clone());
        },
    ];
    for tell in known {
        let fixture = fixture();
        fixture.ctx.set_config(fixture.config.clone());
        assert!(fixture.held_back());
        tell(&fixture);
        fixture.finished_unasked();
        assert_eq!(fixture.started(), 1);
    }
}

#[test]
fn a_waiting_caller_gets_the_first_walk_without_a_watcher() {
    let fixture = fixture();
    fixture.ctx.set_config(fixture.config.clone());
    assert!(fixture.held_back());
    assert!(fixture
        .ctx
        .wait_for_project_applicability(Duration::from_secs(60)));
    assert_eq!(fixture.started(), 1);
}

#[test]
fn a_burst_of_changes_is_walked_once_and_a_waiting_caller_does_not_wait_it_out() {
    let fixture = fixture();
    fixture.ctx.set_config(fixture.config.clone());
    assert!(fixture
        .ctx
        .wait_for_project_applicability(Duration::from_secs(60)));
    assert!(!fixture.walk_finds_rust());
    fixture.report_diagnostics();
    let walks = applicability_metrics(&fixture.root).full_walks;
    let started = fixture.started();

    let manifest = fixture.write("Cargo.toml", "[package]\nname = \"burst\"\n");
    fixture.ctx.lsp_note_watcher_batch(&[manifest], false);
    for file in 0..20 {
        let path = fixture.write(&format!("src/file{file}.rs"), "pub fn burst() {}\n");
        fixture.ctx.lsp_note_watcher_batch(&[path], false);
    }
    assert!(fixture.held_back());
    assert_eq!(fixture.started(), started);
    // A caller that walks for itself reads the new files at once.
    assert!(fixture.walk_finds_rust());
    assert_eq!(applicability_metrics(&fixture.root).full_walks, walks + 1);

    assert!(fixture
        .ctx
        .wait_for_project_applicability(Duration::from_secs(60)));
    assert_eq!(fixture.started(), started + 1);
    assert_eq!(applicability_metrics(&fixture.root).full_walks, walks + 1);
}

#[test]
fn changes_that_never_pause_are_still_walked() {
    let fixture = fixture();
    fixture.ctx.set_config(fixture.config.clone());
    assert!(fixture
        .ctx
        .wait_for_project_applicability(Duration::from_secs(60)));
    let started = fixture.started();
    fixture.report_diagnostics();
    fixture.waits(|waits| waits.settle_at_most = Duration::from_millis(10));
    let path = fixture.write("Cargo.toml", "[package]\nname = \"busy\"\n");
    fixture.ctx.lsp_note_watcher_batch(&[path], false);
    fixture.finished_unasked();
    assert_eq!(fixture.started(), started + 1);
}

/// A project with a finished first walk that found no language server.
fn walked_fixture() -> Fixture {
    let fixture = fixture();
    // Changes settle at once, so a held back walk cannot pass for none.
    fixture.waits(|waits| waits.settle = Duration::ZERO);
    fixture.ctx.set_config(fixture.config.clone());
    assert!(fixture
        .ctx
        .wait_for_project_applicability(Duration::from_secs(60)));
    assert!(diagnostics_complete(&fixture));
    fixture
}

#[test]
fn a_change_without_a_language_server_is_walked_when_somebody_asks() {
    let fixture = walked_fixture();
    let started = fixture.started();
    let threads = fixture.progress().refresh_spawns.load(Ordering::SeqCst);

    let manifest = fixture.write("Cargo.toml", "[package]\nname = \"unread\"\n");
    let source = fixture.write("src/lib.rs", "pub fn unread() {}\n");
    fixture
        .ctx
        .lsp_note_watcher_batch(&[manifest, source], false);
    fixture
        .ctx
        .lsp_reload_rust_workspaces_after_lost_watcher_events();
    assert!(!fixture.ctx.project_applicability_walk_running());
    assert_eq!(
        fixture.progress().refresh_spawns.load(Ordering::SeqCst),
        threads
    );

    assert!(fixture
        .ctx
        .wait_for_project_applicability(Duration::from_secs(60)));
    assert_eq!(fixture.started(), started + 1);
    assert!(
        !diagnostics_complete(&fixture),
        "the result still names no server after the change was asked for"
    );
    // The result is current now, so asking again walks nothing.
    assert!(fixture
        .ctx
        .wait_for_project_applicability(Duration::from_secs(60)));
    assert_eq!(fixture.started(), started + 1);
}

#[test]
fn a_change_left_out_is_walked_once_a_language_server_reports() {
    let fixture = walked_fixture();
    let started = fixture.started();
    let manifest = fixture.write("Cargo.toml", "[package]\nname = \"later\"\n");
    let source = fixture.write("src/lib.rs", "pub fn later() {}\n");
    fixture
        .ctx
        .lsp_note_watcher_batch(&[manifest, source], false);
    fixture.ctx.status_bar_count_values();
    assert!(!fixture.ctx.project_applicability_walk_running());

    fixture.report_diagnostics();
    fixture.ctx.status_bar_count_values();
    fixture.finished_unasked();
    assert_eq!(fixture.started(), started + 1);
    assert!(!diagnostics_complete(&fixture));
}

#[test]
fn a_dropped_context_ends_a_walk_that_has_not_started() {
    let fixture = fixture();
    fixture.ctx.set_config(fixture.config.clone());
    let progress = Arc::downgrade(&fixture.ctx.project_applicability.progress);
    drop(fixture);
    let deadline = Instant::now() + Duration::from_secs(60);
    while progress.strong_count() != 0 {
        assert!(Instant::now() < deadline, "the walk's thread kept waiting");
        std::thread::sleep(Duration::from_millis(5));
    }
}
