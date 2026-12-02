//! A completed rust-analyzer check is certified by fingerprinting the Rust
//! inputs it read. These tests hold, slow down or fail that capture through a
//! test hook, so no test depends on real slowness.

use super::*;
use crate::lsp::completed_rust_check::test_hook::CertifyHook;
use crate::lsp::completed_rust_check::{CompletedRustCheck, Runtime};
use crate::lsp::manager::idle_fixture::{lifecycle_fake_client_with_env, send_work_done};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

/// Upper bound for anything a test waits for. Each wait ends as soon as its
/// condition holds; only a failing test waits this long.
const WAIT: Duration = Duration::from_secs(20);
const TOKEN: &str = "rust-analyzer/flycheck/0";

struct Fixture {
    _tmp: tempfile::TempDir,
    storage: tempfile::TempDir,
    owner: Arc<Mutex<LspManager>>,
    key: ServerKey,
    clock: Arc<Mutex<Instant>>,
    next_order: u64,
    settle_at: Option<Instant>,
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
            let binary = crate::fake_lsp_test_helper::fake_server_binary();
            let mut client = lifecycle_fake_client_with_env(
                &manager,
                &key,
                &binary,
                [("AFT_FAKE_LSP_SERVER_STATUS", "disabled")]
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
                validation_gate: None,
            };
            client.completed_rust_check = Some(
                CompletedRustCheck::new(&key.root, &key.root, storage.path(), runtime).unwrap(),
            );
            manager.clients.insert(key.clone(), client);
        }
        let mut fixture = Self {
            _tmp: tmp,
            storage,
            owner,
            key,
            clock,
            next_order: 1,
            settle_at: None,
        };
        fixture.begin();
        fixture.end();
        fixture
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
    let fixture = Fixture::new(&[]);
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
    let fixture = Fixture::new(&[]);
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
