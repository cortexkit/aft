//! A completed rust-analyzer check is certified by fingerprinting the Rust
//! inputs it read. These tests hold, slow down or fail that capture through a
//! test hook, so no test depends on real slowness.

use super::*;
use crate::lsp::client::{LspClient, RustCheckState};
use crate::lsp::completed_rust_check::test_hook::CertifyHook;
use crate::lsp::completed_rust_check::{CompletedRustCheck, Runtime};
use crate::lsp::manager::idle_fixture::{
    lifecycle_fake_client_with_env, send_progress_fixture_event, send_work_done,
};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

/// Upper bound for anything a test waits for. Each wait ends as soon as its
/// condition holds; only a failing test waits this long.
const WAIT: Duration = Duration::from_secs(20);
const TOKEN: &str = "rust-analyzer/flycheck/0";
const COMPILER_ERROR: &str = "compiler error from the ended check";

struct Fixture {
    _tmp: tempfile::TempDir,
    storage: tempfile::TempDir,
    owner: Arc<Mutex<LspManager>>,
    key: ServerKey,
    clock: Arc<Mutex<Instant>>,
    next_order: u64,
    settle_at: Option<Instant>,
}

/// Where the fake server logs the checks it was asked for. It lives beside the
/// record storage, outside the checked workspace.
fn check_log(storage: &Path) -> PathBuf {
    storage.join("checks.log")
}

/// A rust-analyzer stand-in for `key`, with a completed-check cache saving
/// into `storage`.
fn rust_client(
    manager: &LspManager,
    key: &ServerKey,
    storage: &Path,
    env: &[(&'static str, &'static str)],
) -> LspClient {
    let binary = crate::fake_lsp_test_helper::fake_server_binary();
    let log = check_log(storage);
    let mut client = lifecycle_fake_client_with_env(
        manager,
        key,
        &binary,
        [
            ("AFT_FAKE_LSP_SERVER_STATUS", "disabled"),
            ("AFT_FAKE_LSP_CHECK_LOG", log.to_str().unwrap()),
        ]
        .into_iter()
        .chain(env.iter().copied()),
    );
    client.set_rust_analyzer_quiescent(true);
    let runtime = Runtime {
        binary,
        args: Vec::new(),
        env: HashMap::new(),
        options: None,
        launch_env: None,
        sandbox: None,
        validation_gate: None,
    };
    client.completed_rust_check =
        Some(CompletedRustCheck::new(&key.root, &key.root, storage, runtime).unwrap());
    client
}

impl Fixture {
    /// A rust-analyzer stand-in whose first check has ended and whose status
    /// reply has arrived. The manager clock still stands before the publish
    /// settle deadline, so no drain has tried to certify the check yet.
    fn new(env: &[(&'static str, &'static str)]) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("Cargo.toml"),
            "[package]\nname = \"certify-test\"\nversion = \"0.1.0\"\nbuild = false\n",
        )
        .unwrap();
        std::fs::write(tmp.path().join("lib.rs"), "pub fn ready() {}\n").unwrap();
        let storage = tempfile::tempdir().unwrap();
        let key = ServerKey {
            kind: ServerKind::Rust,
            root: canonicalize_for_lsp(tmp.path()).unwrap(),
        };
        let owner = Arc::new(Mutex::new(LspManager::new()));
        let clock = Arc::new(Mutex::new(Instant::now()));
        {
            let mut manager = owner.lock();
            // A certification worker reaches the manager through this owner,
            // as it does in the daemon.
            manager.startup_owner = Arc::downgrade(&owner);
            let read = Arc::clone(&clock);
            manager.set_retry_clock(RetryClock::from_fn(move || *read.lock()));
            let client = rust_client(&manager, &key, storage.path(), env);
            manager.clients.insert(key.clone(), client);
        }
        Self {
            _tmp: tmp,
            storage,
            owner,
            key,
            clock,
            next_order: 1,
            settle_at: None,
        }
    }

    /// [`Self::new`] with one check run delivered, BEGIN to settled END.
    fn ended(env: &[(&'static str, &'static str)]) -> Self {
        let mut fixture = Self::new(env);
        fixture.begin();
        fixture.end();
        fixture
    }

    fn file(&self) -> PathBuf {
        self.key.root.join("lib.rs")
    }

    /// Deliver a compiler error for `lib.rs` as the running check's push,
    /// tagged with `version` when given.
    fn publish_compiler_error(&mut self, version: Option<i32>) {
        let order = self.next_order();
        let mut manager = self.owner.lock();
        send_progress_fixture_event(
            &manager,
            &self.key,
            order,
            LspEvent::Notification {
                server_kind: ServerKind::Rust,
                root: self.key.root.clone(),
                method: "textDocument/publishDiagnostics".into(),
                params: Some(serde_json::json!({
                    "uri": uri_for_path(&self.file()).unwrap(),
                    "version": version,
                    "diagnostics": [{
                        "range": {"start": {"line": 0, "character": 0},
                            "end": {"line": 0, "character": 1}},
                        "severity": 1,
                        "source": "rustc",
                        "message": COMPILER_ERROR,
                    }],
                })),
            },
        );
        manager.drain_events();
    }

    /// Whether a certified check stored its compiler rows for `lib.rs`.
    /// Only certification puts rows for a push-only server here.
    fn certified_rows_applied(&self, manager: &LspManager) -> bool {
        manager
            .diagnostics
            .latest_push_for_pull_servers
            .get(&(self.key.clone(), self.file()))
            .is_some_and(|rows| rows.iter().any(|row| row.message == COMPILER_ERROR))
    }

    fn cache<'a>(&self, manager: &'a LspManager) -> &'a CompletedRustCheck {
        manager.clients[&self.key]
            .completed_rust_check
            .as_ref()
            .unwrap()
    }

    fn next_order(&mut self) -> u64 {
        let order = self.next_order;
        self.next_order += 1;
        order
    }

    fn begin(&mut self) {
        let order = self.next_order();
        let mut manager = self.owner.lock();
        // Stamped in the future, so the check counts as starting after the
        // Cargo inputs this fixture just wrote.
        manager.clients[&self.key]
            .receive_flycheck_begin_for_test(order, SystemTime::now() + Duration::from_secs(3));
        send_work_done(&manager, &self.key, order, TOKEN, "begin");
        manager.drain_events();
    }

    fn end(&mut self) {
        let order = self.next_order();
        let mut manager = self.owner.lock();
        send_work_done(&manager, &self.key, order, TOKEN, "end");
        manager.drain_events();
        // The injected END is ahead of the fake server's own message order;
        // finish its status barrier directly instead of waiting for a reply.
        manager
            .clients
            .get_mut(&self.key)
            .unwrap()
            .complete_rust_check_barrier_for_test();
        manager.drain_events();
        self.settle_at = manager.clients[&self.key].rust_publish_settle_deadline();
        assert!(self.settle_at.is_some(), "the ended check waits to settle");
    }

    fn install(&self, hook: CertifyHook) {
        self.owner
            .lock()
            .clients
            .get_mut(&self.key)
            .unwrap()
            .completed_rust_check
            .as_mut()
            .unwrap()
            .set_certify_hook_for_test(hook);
    }

    /// Move the manager clock past the publish settle deadline, so the next
    /// drain certifies the ended check.
    fn settle(&self) {
        *self.clock.lock() = self.settle_at.unwrap();
    }

    fn record_saved(&self) -> bool {
        std::fs::read_dir(self.storage.path().join("rust-completed-checks"))
            .into_iter()
            .flatten()
            .flatten()
            .any(|entry| entry.path().extension().is_some_and(|ext| ext == "json"))
    }

    /// Poll `done` with the manager locked, draining first, and release the
    /// lock between polls so a certification worker can apply its result.
    fn wait_for(&self, mut done: impl FnMut(&mut LspManager) -> bool) -> bool {
        let deadline = Instant::now() + WAIT;
        loop {
            {
                let mut manager = self.owner.lock();
                manager.drain_events();
                if done(&mut manager) {
                    return true;
                }
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn wait_until_saved(&self) -> bool {
        self.wait_for(|_| self.record_saved())
    }
}

#[test]
fn certification_capture_runs_without_holding_the_manager_lock() {
    let fixture = Fixture::ended(&[]);
    let (entered_tx, entered_rx) = crossbeam_channel::bounded(1);
    let (release_tx, release_rx) = crossbeam_channel::bounded::<()>(1);
    fixture.install(CertifyHook {
        entered: Some(entered_tx),
        release: Some(release_rx),
        ..CertifyHook::default()
    });
    fixture.settle();
    let drain = std::thread::spawn({
        let owner = Arc::clone(&fixture.owner);
        move || {
            owner.lock().drain_events();
        }
    });
    entered_rx
        .recv_timeout(WAIT)
        .expect("the settled check started its certification capture");
    // Another manager operation, while the capture is still held.
    let other = fixture
        .owner
        .try_lock_for(Duration::from_secs(1))
        .map(|manager| manager.has_client(&fixture.key));
    drop(release_tx);
    drain.join().unwrap();
    assert_eq!(
        other,
        Some(true),
        "the certification capture held the manager lock"
    );
    assert!(
        fixture.wait_until_saved(),
        "the released capture must certify and save the check"
    );
}

#[test]
fn slow_certification_capture_still_certifies_and_saves() {
    let fixture = Fixture::ended(&[]);
    // Longer than the two seconds the capture used to get under the lock.
    fixture.install(CertifyHook {
        elapsed: Duration::from_secs(5),
        ..CertifyHook::default()
    });
    fixture.settle();
    fixture.owner.lock().drain_events();
    assert!(
        fixture.wait_until_saved(),
        "a capture slower than two seconds must still certify and save the check"
    );
}

/// Hold the next certification capture until the returned sender is dropped.
fn hold_capture(
    fixture: &Fixture,
) -> (
    crossbeam_channel::Sender<()>,
    crossbeam_channel::Receiver<()>,
) {
    let (entered_tx, entered_rx) = crossbeam_channel::bounded(4);
    let (release_tx, release_rx) = crossbeam_channel::bounded::<()>(1);
    fixture.install(CertifyHook {
        entered: Some(entered_tx),
        release: Some(release_rx),
        ..CertifyHook::default()
    });
    (release_tx, entered_rx)
}

#[test]
fn certification_superseded_by_a_newer_begin_never_applies() {
    let mut fixture = Fixture::new(&[]);
    fixture.begin();
    fixture.publish_compiler_error(None);
    fixture.end();
    let (release, entered) = hold_capture(&fixture);
    fixture.settle();
    fixture.owner.lock().drain_events();
    entered
        .recv_timeout(WAIT)
        .expect("the settled check started its certification capture");
    // A new run begins while the ended run's capture is still held.
    fixture.begin();
    drop(release);
    assert!(
        fixture.wait_for(|manager| fixture.cache(manager).certifier_idle_for_test()),
        "the certification worker finished its jobs"
    );
    {
        let manager = fixture.owner.lock();
        assert!(
            !fixture.certified_rows_applied(&manager),
            "the superseded run's compiler rows were applied"
        );
        assert!(!fixture.record_saved(), "the superseded run was saved");
        assert_eq!(
            manager.rust_check_state(&fixture.key),
            RustCheckState::Running,
            "the newer run is still checking"
        );
    }
    // The newer run certifies as usual: the rows above stayed out because
    // they were superseded, not because this fixture cannot apply them.
    fixture.end();
    fixture.settle();
    fixture.owner.lock().drain_events();
    assert!(fixture.wait_for(|manager| fixture.certified_rows_applied(manager)));
    assert!(fixture.record_saved());
}

#[test]
fn failed_certification_capture_takes_the_refusal_path() {
    let mut fixture = Fixture::new(&[]);
    fixture.begin();
    fixture.publish_compiler_error(None);
    fixture.end();
    let (entered_tx, entered_rx) = crossbeam_channel::bounded(1);
    fixture.install(CertifyHook {
        entered: Some(entered_tx),
        fail: true,
        ..CertifyHook::default()
    });
    fixture.settle();
    fixture.owner.lock().drain_events();
    entered_rx
        .recv_timeout(WAIT)
        .expect("the settled check started its certification capture");
    assert!(
        fixture
            .wait_for(|manager| manager.rust_check_state(&fixture.key) == RustCheckState::Current),
        "a refused certification must not leave the check waiting"
    );
    let manager = fixture.owner.lock();
    // As when a capture under the lock refused: the check is current, but
    // nothing it reported is certified or saved.
    assert!(manager.rust_check_completed_current(&fixture.key));
    assert!(!fixture.certified_rows_applied(&manager));
    assert!(!fixture.record_saved());
}

struct Host(Arc<Mutex<LspManager>>);

impl crate::inspect::diagnostics_host::DiagnosticsHost for Host {
    fn lsp_manager(&self) -> Arc<Mutex<LspManager>> {
        Arc::clone(&self.0)
    }

    fn forward_queued_watcher_changes(&self) {}
}

/// A pull-mode rust-analyzer stand-in whose ended check is certifying, with
/// the capture held. `lib.rs` is open, and the check pushed a compiler error
/// for its open version.
fn pending_certification_with_open_file() -> (Fixture, crossbeam_channel::Sender<()>) {
    let mut fixture = Fixture::new(&[
        ("AFT_FAKE_LSP_PULL", "1"),
        ("AFT_FAKE_LSP_PULL_FROM_CONTENT", "1"),
    ]);
    fixture.begin();
    let version = {
        let mut manager = fixture.owner.lock();
        manager
            .open_document_for_servers(&fixture.file(), std::slice::from_ref(&fixture.key))
            .unwrap();
        manager.documents[&fixture.key]
            .version(&fixture.file())
            .unwrap()
    };
    fixture.publish_compiler_error(Some(version));
    fixture.end();
    let (release, entered) = hold_capture(&fixture);
    fixture.settle();
    fixture.owner.lock().drain_events();
    entered
        .recv_timeout(WAIT)
        .expect("the settled check started its certification capture");
    assert_eq!(
        fixture.owner.lock().rust_check_state(&fixture.key),
        RustCheckState::Running,
        "a check waiting for certification is still checking"
    );
    (fixture, release)
}

fn scoped_sweep(
    fixture: &Fixture,
    budget: Duration,
) -> crate::inspect::scoped_diagnostics_sweep::ScopedSweep {
    let config = crate::config::Config {
        project_root: Some(fixture.key.root.clone()),
        ..crate::config::Config::default()
    };
    crate::inspect::scoped_diagnostics_sweep::sweep_scoped_files(
        &Host(Arc::clone(&fixture.owner)),
        &config,
        &fixture.key.root,
        &[fixture.file()],
        std::slice::from_ref(&fixture.key),
        |_, _| false,
        Instant::now() + budget,
    )
}

#[test]
fn scoped_sweep_returns_rows_once_a_pending_certification_finishes() {
    let (fixture, release) = pending_certification_with_open_file();
    let sweep = std::thread::scope(|scope| {
        let sweeping = scope.spawn(|| scoped_sweep(&fixture, WAIT));
        // Release the capture only once the sweep has seen the server still
        // checking, so the rows below prove that it waited for them.
        let looked = Instant::now() + WAIT;
        while crate::inspect::scoped_diagnostics_sweep::test_observer::rust_waits(&fixture.key.root)
            == 0
        {
            assert!(
                Instant::now() < looked,
                "the sweep never waited for the check"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        drop(release);
        sweeping.join().unwrap()
    });
    assert!(sweep.still_checking.is_empty(), "{sweep:?}");
    assert!(!sweep.unanswered.contains_key(&fixture.file()), "{sweep:?}");
    let manager = fixture.owner.lock();
    let rows = manager
        .server_file_diagnostics(&fixture.key, &fixture.file())
        .unwrap_or_default();
    assert!(
        rows.iter().any(|row| row.message == COMPILER_ERROR),
        "the certified compiler error is missing: {rows:?}"
    );
    assert!(fixture.record_saved());
}

#[test]
fn scoped_sweep_reports_still_checking_when_certification_outlasts_its_deadline() {
    let (fixture, release) = pending_certification_with_open_file();
    let sweep = scoped_sweep(&fixture, Duration::from_millis(500));
    assert!(
        sweep.still_checking.contains(&fixture.key),
        "a file waiting for certification must count as still checking: {sweep:?}"
    );
    drop(release);
    assert!(fixture.wait_until_saved());
}

#[test]
fn pending_certification_reports_finished_check_inputs_verifying_reason() {
    let (fixture, _release) = pending_certification_with_open_file();
    let reason = fixture.owner.lock().rust_check_running_reason(&fixture.key);
    assert_eq!(
        reason,
        crate::inspect::diagnostics_category::RUST_CHECK_CERTIFICATION_PENDING_REASON,
        "a check waiting for certification must name the verifying-inputs reason"
    );
    assert_eq!(
        reason,
        crate::lsp::completed_rust_check::certifier::pending_reason(),
        "the running reason for a pending certification is the pending reason"
    );
    assert_ne!(
        reason,
        crate::inspect::diagnostics_category::RUST_CHECK_RUNNING_REASON,
        "the pending-certification reason must differ from the still-running reason"
    );
}

/// Wait until `cache` (still owned by the manager) has no certification work
/// queued or running.
fn wait_until_worker_idle(fixture: &Fixture) {
    assert!(
        fixture.wait_for(|manager| fixture.cache(manager).certifier_idle_for_test()),
        "the certification worker finished its jobs"
    );
}

#[test]
fn scoped_sweep_does_not_request_a_check_while_certification_is_pending() {
    // The fake logs each check it is asked for and runs none of them, so a
    // requested check shows in the log without starting a new run.
    let mut fixture = Fixture::new(&[
        ("AFT_FAKE_LSP_PULL", "1"),
        ("AFT_FAKE_LSP_PULL_FROM_CONTENT", "1"),
        ("AFT_FAKE_LSP_CHECK_ON_SAVE", "10"),
        ("AFT_FAKE_LSP_CHECK_DROP", "load,save,run"),
    ]);
    fixture.begin();
    // lib.rs is closed, so its compiler rows cannot be matched to its content
    // until the check that pushed them is certified.
    fixture.publish_compiler_error(None);
    assert!(fixture
        .owner
        .lock()
        .rust_compiler_report_unproven(&fixture.key, &fixture.file()));
    fixture.end();
    let (release, entered) = hold_capture(&fixture);
    fixture.settle();
    fixture.owner.lock().drain_events();
    entered
        .recv_timeout(WAIT)
        .expect("the settled check started its certification capture");
    let sweep = scoped_sweep(&fixture, Duration::from_millis(500));
    assert!(sweep.still_checking.contains(&fixture.key), "{sweep:?}");
    let requested = std::fs::read_to_string(check_log(fixture.storage.path())).unwrap_or_default();
    assert!(
        !requested.contains("save"),
        "the sweep asked for a new check while the ended one was certifying: {requested:?}"
    );
    drop(release);
    assert!(
        fixture.wait_for(|manager| fixture.certified_rows_applied(manager)),
        "the certification the sweep left alone proves the compiler rows"
    );
}

#[test]
fn superseded_queued_certification_never_runs_its_capture() {
    let mut fixture = Fixture::ended(&[]);
    let (release, entered) = hold_capture(&fixture);
    fixture.settle();
    fixture.owner.lock().drain_events();
    entered
        .recv_timeout(WAIT)
        .expect("the settled check started its certification capture");
    // A second run ends while the first capture is held, so its certification
    // queues behind it; an abort then supersedes the queued one too.
    fixture.begin();
    fixture.end();
    fixture.settle();
    fixture.owner.lock().drain_events();
    fixture
        .owner
        .lock()
        .invalidate_server_diagnostics(&fixture.key);
    drop(release);
    wait_until_worker_idle(&fixture);
    assert_eq!(
        entered.try_iter().count(),
        0,
        "the superseded queued certification ran its capture"
    );
    assert!(!fixture.record_saved());
}

#[test]
fn panicking_certification_capture_is_refused_at_once() {
    let mut fixture = Fixture::new(&[]);
    fixture.begin();
    fixture.publish_compiler_error(None);
    fixture.end();
    fixture.install(CertifyHook {
        panic: true,
        ..CertifyHook::default()
    });
    fixture.settle();
    fixture.owner.lock().drain_events();
    // Well inside the capture budget and its grace period: only a refusal
    // recorded when the capture panicked ends the wait this early.
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        {
            let mut manager = fixture.owner.lock();
            manager.drain_events();
            if manager.rust_check_state(&fixture.key) == RustCheckState::Current {
                assert!(!fixture.certified_rows_applied(&manager));
                break;
            }
        }
        assert!(
            Instant::now() < deadline,
            "a panicked capture left the check waiting for certification"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!fixture.record_saved());
}

#[test]
fn certification_superseded_by_an_abort_never_applies() {
    let mut fixture = Fixture::new(&[]);
    fixture.begin();
    fixture.publish_compiler_error(None);
    fixture.end();
    let (release, entered) = hold_capture(&fixture);
    fixture.settle();
    fixture.owner.lock().drain_events();
    entered
        .recv_timeout(WAIT)
        .expect("the settled check started its certification capture");
    // Lost server events invalidate the ended check while it certifies.
    fixture
        .owner
        .lock()
        .invalidate_server_diagnostics(&fixture.key);
    drop(release);
    wait_until_worker_idle(&fixture);
    fixture.owner.lock().drain_events();
    assert!(!fixture.certified_rows_applied(&fixture.owner.lock()));
    assert!(!fixture.record_saved(), "the invalidated check was saved");
}

#[test]
fn certification_for_a_replaced_server_applies_nothing() {
    let mut fixture = Fixture::new(&[]);
    fixture.begin();
    fixture.publish_compiler_error(None);
    fixture.end();
    let (release, entered) = hold_capture(&fixture);
    fixture.settle();
    fixture.owner.lock().drain_events();
    entered
        .recv_timeout(WAIT)
        .expect("the settled check started its certification capture");
    // The server restarts while its old instance's check certifies. Keep the
    // old client to watch its worker finish.
    let old = {
        let mut manager = fixture.owner.lock();
        let old = manager.clients.remove(&fixture.key).unwrap();
        let replacement = rust_client(&manager, &fixture.key, fixture.storage.path(), &[]);
        manager.clients.insert(fixture.key.clone(), replacement);
        old
    };
    drop(release);
    let finished = Instant::now() + WAIT;
    while !old
        .completed_rust_check
        .as_ref()
        .unwrap()
        .certifier_idle_for_test()
    {
        assert!(Instant::now() < finished, "the old worker never finished");
        std::thread::sleep(Duration::from_millis(10));
    }
    let mut manager = fixture.owner.lock();
    manager.drain_events();
    assert!(!fixture.certified_rows_applied(&manager));
    assert!(
        !fixture.record_saved(),
        "the old instance's check was saved"
    );
    assert_eq!(
        fixture.cache(&manager).certifications_requested_for_test(),
        0,
        "the replacement has not ended a check"
    );
}

#[test]
fn certification_past_its_expiry_counts_as_refused() {
    let mut fixture = Fixture::new(&[]);
    fixture.begin();
    fixture.publish_compiler_error(None);
    fixture.end();
    let (entered_tx, entered_rx) = crossbeam_channel::bounded(1);
    let (release, release_rx) = crossbeam_channel::bounded::<()>(1);
    fixture.install(CertifyHook {
        entered: Some(entered_tx),
        release: Some(release_rx),
        expires_after: Some(Duration::from_millis(200)),
        ..CertifyHook::default()
    });
    fixture.settle();
    fixture.owner.lock().drain_events();
    entered_rx
        .recv_timeout(WAIT)
        .expect("the settled check started its certification capture");
    assert!(
        fixture.wait_for(|manager| {
            manager.rust_check_state(&fixture.key) == RustCheckState::Current
                && fixture.cache(manager).certification_deadline().is_none()
        }),
        "an expired certification must stop the check waiting"
    );
    // The capture finishing late must not apply what the expiry refused.
    drop(release);
    wait_until_worker_idle(&fixture);
    fixture.owner.lock().drain_events();
    assert!(!fixture.certified_rows_applied(&fixture.owner.lock()));
    assert!(!fixture.record_saved());
}

#[path = "deferred_pull_window_tests.rs"]
mod deferred_pull_windows;
