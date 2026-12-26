//! While a scoped inspect waits for a server's pushes it polls the manager, and
//! other requests need the manager's lock too. Asking the filesystem where a
//! file's name leads belongs to accepting a report, not to every poll.

use super::*;
use crate::inspect::scoped_diagnostics_sweep::{sweep_scoped_files, test_observer, ScopedSweep};
use crate::lsp::manager::idle_fixture::{
    lifecycle_fake_client_with_env, publish_after_document_sync_for_test,
};
use parking_lot::Mutex;

/// Upper bound for anything a test waits for; a wait ends as soon as its
/// condition holds.
const WAIT: Duration = Duration::from_secs(20);

struct Host(Arc<Mutex<LspManager>>);

impl crate::inspect::diagnostics_host::DiagnosticsHost for Host {
    fn lsp_manager(&self) -> Arc<Mutex<LspManager>> {
        Arc::clone(&self.0)
    }

    fn forward_queued_watcher_changes(&self) {}
}

/// A server that only pushes, and pushes nothing by itself.
struct PushServer {
    _tmp: tempfile::TempDir,
    owner: Arc<Mutex<LspManager>>,
    key: ServerKey,
}

impl PushServer {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = canonicalize_for_lsp(tmp.path()).unwrap();
        std::fs::write(root.join("go.mod"), "module example.com/pushes\n").unwrap();
        let key = ServerKey {
            kind: ServerKind::Go,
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
                // Without static pull support this only keeps the fake from
                // publishing an empty report for every opened document.
                [("AFT_FAKE_LSP_PULL_FROM_CONTENT", "1")],
            );
            manager.clients.insert(key.clone(), client);
        }
        Self {
            _tmp: tmp,
            owner,
            key,
        }
    }

    fn write(&self, name: &str) -> PathBuf {
        let file = self.key.root.join(name);
        std::fs::write(&file, "package main\n").unwrap();
        file
    }

    /// Push one error for the open text of `file`.
    fn publish(&self, file: &Path) {
        let mut manager = self.owner.lock();
        let version = manager.documents[&self.key].version(file).unwrap();
        publish_after_document_sync_for_test(
            &mut manager,
            &self.key,
            file,
            &serde_json::json!({
                "uri": uri_for_path(file).unwrap(),
                "version": version,
                "diagnostics": [{
                    "range": {"start": {"line": 0, "character": 0},
                        "end": {"line": 0, "character": 1}},
                    "severity": 1,
                    "message": "pushed error",
                }],
            }),
        );
    }

    /// Sweep `files` and run `meanwhile` once the sweep has polled `polls`
    /// times for their reports.
    fn sweep(
        &self,
        files: &[PathBuf],
        budget: Duration,
        polls: usize,
        meanwhile: impl FnOnce(),
    ) -> ScopedSweep {
        let config = Config {
            project_root: Some(self.key.root.clone()),
            ..Config::default()
        };
        let host = Host(Arc::clone(&self.owner));
        std::thread::scope(|scope| {
            let sweeping = scope.spawn(|| {
                sweep_scoped_files(
                    &host,
                    &config,
                    &self.key.root,
                    files,
                    std::slice::from_ref(&self.key),
                    |_, _| false,
                    Instant::now() + budget,
                )
            });
            let deadline = Instant::now() + WAIT;
            while test_observer::wait_polls(&self.key.root).len() < polls {
                assert!(Instant::now() < deadline, "the sweep stopped polling");
                std::thread::sleep(Duration::from_millis(5));
            }
            meanwhile();
            sweeping.join().unwrap()
        })
    }
}

#[test]
fn polls_for_pushed_reports_resolve_no_names_until_a_report_arrives() {
    const FILES: usize = 20;
    // Past two of the polls that check every name again.
    const QUIET_POLLS: usize = 45;
    let server = PushServer::new();
    let files = (0..FILES)
        .map(|index| server.write(&format!("f{index:02}.go")))
        .collect::<Vec<_>>();

    let sweep = server.sweep(&files, WAIT, QUIET_POLLS, || {
        for file in &files {
            server.publish(file);
        }
    });

    assert!(sweep.unanswered.is_empty(), "{sweep:?}");
    let manager = server.owner.lock();
    for file in &files {
        let rows = manager.server_file_diagnostics(&server.key, file).unwrap();
        assert_eq!(rows.len(), 1, "{rows:?}");
    }
    let polls = test_observer::wait_polls(&server.key.root);
    let (quiet, accepting) = polls.split_at(QUIET_POLLS);
    for (index, lookups) in quiet.iter().enumerate() {
        let expected = if (index + 1).is_multiple_of(20) {
            FILES
        } else {
            0
        };
        assert_eq!(*lookups, expected, "poll {}: {polls:?}", index + 1);
    }
    assert!(
        accepting.iter().sum::<usize>() >= FILES,
        "a report was accepted without looking where its file's name leads: {polls:?}"
    );
}

/// The scoped file is a link. A report for the file it led to when it was
/// opened says nothing about the file it leads to afterwards.
#[test]
fn a_report_for_the_old_target_of_a_moved_link_is_not_accepted() {
    for moved in [false, true] {
        let server = PushServer::new();
        let (old, new) = (server.write("old.go"), server.write("new.go"));
        let link = server.key.root.join("link.go");
        std::os::unix::fs::symlink(&old, &link).unwrap();

        let budget = if moved { Duration::from_secs(3) } else { WAIT };
        let sweep = server.sweep(std::slice::from_ref(&link), budget, 1, || {
            if moved {
                std::fs::remove_file(&link).unwrap();
                std::os::unix::fs::symlink(&new, &link).unwrap();
            }
            server.publish(&old);
        });

        let manager = server.owner.lock();
        assert!(
            manager.server_file_diagnostics(&server.key, &old).is_some(),
            "the report for the opened document was stored"
        );
        assert_eq!(
            sweep.unanswered.contains_key(&link),
            moved,
            "moved={moved}: {sweep:?}"
        );
    }
}
