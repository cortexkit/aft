//! A scoped inspect holds a Rust file's first pull back until the compiler's
//! check has settled, and a Python file's until the server has registered for
//! pulls. What follows that wait is an ordinary first pull, so it goes out
//! several files at a time. The fake server in these tests answers no pull
//! before a whole window of them has arrived.

use super::*;
use crate::inspect::scoped_diagnostics_sweep::{sweep_scoped_files, test_observer, ScopedSweep};

const FILES: usize = 32;

/// `count` sources, every other one with a line the fake server reports.
fn write_sources(root: &Path, extension: &str, comment: &str, count: usize) -> Vec<PathBuf> {
    (0..count)
        .map(|index| {
            let file = root.join(format!("m{index:02}.{extension}"));
            let text = if index % 2 == 0 { "BROKEN" } else { "fine" };
            std::fs::write(&file, format!("{comment} {text}\n")).unwrap();
            file
        })
        .collect()
}

fn sweep(owner: &Arc<Mutex<LspManager>>, key: &ServerKey, files: &[PathBuf]) -> ScopedSweep {
    let config = crate::config::Config {
        project_root: Some(key.root.clone()),
        ..crate::config::Config::default()
    };
    sweep_scoped_files(
        &Host(Arc::clone(owner)),
        &config,
        &key.root,
        files,
        std::slice::from_ref(key),
        |_, _| false,
        Instant::now() + WAIT,
    )
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !done() {
        assert!(Instant::now() < deadline, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Sweep `count` Rust files whose compiler check still runs when the sweep
/// starts and ends while it waits.
fn sweep_past_a_running_check(
    env: &[(&'static str, &'static str)],
    count: usize,
) -> (Fixture, Vec<PathBuf>, ScopedSweep) {
    let mut fixture = Fixture::new(env);
    let files = write_sources(&fixture.key.root, "rs", "//", count);
    fixture.begin();
    let (owner, key) = (Arc::clone(&fixture.owner), fixture.key.clone());
    let sweep = std::thread::scope(|scope| {
        let sweeping = scope.spawn(|| sweep(&owner, &key, &files));
        wait_until("the sweep waits for the running check", || {
            test_observer::rust_waits(&key.root) > 0
        });
        assert_eq!(
            test_observer::pull_windows(&key.root),
            [0usize; 0],
            "a pull went out before the check had settled"
        );
        fixture.end();
        fixture.settle();
        sweeping.join().unwrap()
    });
    (fixture, files, sweep)
}

fn assert_every_rust_file_is_answered(fixture: &Fixture, files: &[PathBuf], sweep: &ScopedSweep) {
    assert!(sweep.still_checking.is_empty(), "{sweep:?}");
    assert!(sweep.unanswered.is_empty(), "{sweep:?}");
    assert!(sweep.failed_rust_pulls.is_empty(), "{sweep:?}");
    let manager = fixture.owner.lock();
    for (index, file) in files.iter().enumerate() {
        let rows = manager
            .server_file_diagnostics(&fixture.key, file)
            .unwrap_or_else(|| panic!("no report for {}", file.display()));
        assert_eq!(rows.len(), usize::from(index % 2 == 0), "{rows:?}");
    }
}

#[test]
fn pulls_that_waited_for_the_check_go_out_sixteen_at_a_time() {
    let (fixture, files, sweep) = sweep_past_a_running_check(
        &[
            ("AFT_FAKE_LSP_PULL", "1"),
            ("AFT_FAKE_LSP_PULL_FROM_CONTENT", "1"),
            ("AFT_FAKE_LSP_PULL_GROUP", "16"),
        ],
        FILES,
    );
    assert_every_rust_file_is_answered(&fixture, &files, &sweep);
    assert_eq!(test_observer::pull_windows(&fixture.key.root), [16, 16]);
}

/// Something that ends one pull can end every pull of its window, so a file
/// that failed there is asked once more on its own.
#[test]
fn a_pull_that_failed_in_its_window_is_asked_again_alone() {
    let (fixture, files, sweep) = sweep_past_a_running_check(
        &[
            ("AFT_FAKE_LSP_PULL", "1"),
            ("AFT_FAKE_LSP_PULL_FROM_CONTENT", "1"),
            ("AFT_FAKE_LSP_PULL_ERROR", "once"),
        ],
        16,
    );
    assert_every_rust_file_is_answered(&fixture, &files, &sweep);
    assert_eq!(test_observer::pull_windows(&fixture.key.root), [16, 1]);
}

#[test]
fn pulls_that_waited_for_their_registration_go_out_sixteen_at_a_time() {
    let tmp = tempfile::tempdir().unwrap();
    let root = canonicalize_for_lsp(tmp.path()).unwrap();
    std::fs::write(root.join("pyproject.toml"), "[project]\nname = 'late'\n").unwrap();
    let files = write_sources(&root, "py", "#", FILES);
    let key = ServerKey {
        kind: ServerKind::Python,
        root,
    };
    let owner = Arc::new(Mutex::new(LspManager::new()));
    {
        let mut manager = owner.lock();
        manager.startup_owner = Arc::downgrade(&owner);
        let client = lifecycle_fake_client_with_env(
            &manager,
            &key,
            &crate::fake_lsp_test_helper::fake_server_binary(),
            [
                ("AFT_FAKE_LSP_PULL_FROM_CONTENT", "1"),
                ("AFT_FAKE_LSP_PULL_GROUP", "16"),
            ],
        );
        manager.clients.insert(key.clone(), client);
    }

    let sweep = std::thread::scope(|scope| {
        let sweeping = scope.spawn(|| sweep(&owner, &key, &files));
        // The sweep opens a file and looks for its registration under one
        // lock, so every file has been found without one by then.
        wait_until("every file is open", || {
            let manager = owner.lock();
            manager
                .documents
                .get(&key)
                .is_some_and(|open| files.iter().all(|file| open.is_open(file)))
        });
        owner
            .lock()
            .clients
            .get_mut(&key)
            .unwrap()
            .register_diagnostics_for_test(&serde_json::json!({"registrations": [{
                "id": "late",
                "method": "textDocument/diagnostic",
                "registerOptions": {
                    "documentSelector": null,
                    "identifier": "fake-lsp",
                    "interFileDependencies": true,
                    "workspaceDiagnostics": false,
                },
            }]}));
        sweeping.join().unwrap()
    });

    assert!(sweep.unanswered.is_empty(), "{sweep:?}");
    assert_eq!(sweep.requested_reports.len(), FILES, "{sweep:?}");
    for (index, file) in files.iter().enumerate() {
        let rows = sweep.requested_reports[&(file.clone(), key.clone())]
            .as_ref()
            .unwrap_or_else(|reason| panic!("{}: {reason}", file.display()));
        assert_eq!(rows.len(), usize::from(index % 2 == 0), "{rows:?}");
    }
    assert_eq!(test_observer::pull_windows(&key.root), [16, 16]);
}
