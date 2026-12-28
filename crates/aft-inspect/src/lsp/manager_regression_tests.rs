use super::*;
use crate::lsp::client::ServerExitReason;
use crate::lsp::registry::builtin_servers;
use serde_json::json;

use crate::lsp::test_support::idle_fixture::{idle_hover_params, IdleLspFixture};

impl IdleLspFixture {
    fn new() -> Self {
        Self::with_manager(crate::fake_lsp_test_helper::fake_server_binary, |_| {
            Arc::new(parking_lot::Mutex::new(LspManager::new()))
        })
    }
}

#[test]
fn server_capacity_evicts_least_recently_used_client_and_clears_its_diagnostics() {
    let fixture = IdleLspFixture::new();
    let key = fixture
        .lsp()
        .server_key_for_file(&fixture.idle, &fixture.config)
        .unwrap();
    {
        let mut manager = fixture.lsp();
        seed_instance_state(&mut manager, &key, &fixture.idle);
        assert_eq!(
            manager
                .make_server_capacity(&key, 2, 2)
                .unwrap_err()
                .durability,
            FailureDurability::Capacity
        );
        assert_eq!(manager.server_count(), 1);
        assert!(!manager.documents.contains_key(&key));
        assert!(!manager.server_binaries.contains_key(&key));
        assert!(!manager
            .diagnostics
            .has_report_for_server_file(&key, &fixture.idle));
    }
    fixture.assert_only_busy();
}

#[test]
fn server_capacity_counts_reservations_refuses_without_caching_and_retries() {
    let tmp = tempfile::tempdir().unwrap();
    let mut manager = LspManager::new();
    manager.override_binary(
        ServerKind::TypeScript(None),
        crate::fake_lsp_test_helper::fake_server_binary(),
    );
    let config = Config {
        lsp_max_servers: 2,
        ..Config::default()
    };
    let def = builtin_servers()
        .into_iter()
        .find(|def| matches!(def.kind, ServerKind::TypeScript(_)))
        .unwrap();
    let mut prepared = Vec::new();
    let mut keys = Vec::new();
    for index in 0..23 {
        let root = tmp.path().join(format!("package{index}"));
        std::fs::create_dir_all(&root).unwrap();
        let file = root.join("index.ts");
        let key = ServerKey {
            kind: def.kind.clone(),
            root,
        };
        let start = manager.begin_file_server_start(&def, &key, &file, &config);
        if index < 2 {
            let FileServerStart::Spawn(spawn) = start else {
                panic!("start should reserve capacity")
            };
            prepared.push(spawn);
            keys.push(key);
        } else {
            let FileServerStart::Failed(ServerAttemptResult::SpawnFailed { reason, .. }) = start
            else {
                panic!("capacity must refuse start")
            };
            assert!(reason.contains(
                "All language-server slots are busy. Retry later or narrow the request."
            ));
            assert!(manager.failure_to_replay(&key).is_none());
        }
        assert!(manager.server_count() <= 2);
    }
    let (error, lines) = crate::logging::capture_log_lines(|| {
        manager.make_server_capacity(&keys[0], 2, 2).unwrap_err()
    });
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(
        lines[0].contains(" reason=project ")
            && lines[0].contains("slot_holders=typescript:package0, typescript:package1"),
        "{lines:?}"
    );
    assert_eq!(error.durability, FailureDurability::Capacity);
    let LspError::ServerNotReady(reason) = error.error else {
        panic!("expected capacity reason")
    };
    assert_eq!(
        reason,
        "All language-server slots are busy. Retry later or narrow the request."
    );
    manager.release_start_reservation(&keys[0]);
    let retry = ServerKey {
        kind: def.kind.clone(),
        root: tmp.path().join("package22"),
    };
    assert!(matches!(
        manager.begin_file_server_start(&def, &retry, &retry.root.join("index.ts"), &config),
        FileServerStart::Spawn(_)
    ));
    manager.starting.clear();
}

fn capacity_manager(
    shared: &Arc<parking_lot::Mutex<ServerCapacity>>,
) -> Arc<parking_lot::Mutex<LspManager>> {
    let manager = Arc::new(parking_lot::Mutex::new(LspManager::new()));
    {
        let mut locked = manager.lock();
        locked.set_server_capacity(Arc::clone(shared));
        locked.enable_background_document_pulls(Arc::downgrade(&manager));
        locked.override_binary(
            ServerKind::TypeScript(None),
            crate::fake_lsp_test_helper::fake_server_binary(),
        );
    }
    manager
}

#[test]
fn server_capacity_warns_once_per_kind_and_root_per_minute_across_managers() {
    use std::sync::atomic::{AtomicU64, Ordering};

    let shared = Arc::new(parking_lot::Mutex::new(ServerCapacity::default()));
    let origin = Instant::now();
    let offset = Arc::new(AtomicU64::new(0));
    let clock = RetryClock::from_fn({
        let offset = Arc::clone(&offset);
        move || origin + Duration::from_millis(offset.load(Ordering::SeqCst))
    });
    let [mut first, mut second] = std::array::from_fn(|_| {
        let mut manager = LspManager::new();
        manager.set_server_capacity(Arc::clone(&shared));
        manager.set_retry_clock(clock.clone());
        manager
    });
    let holder = ServerKey {
        kind: ServerKind::Rust,
        root: PathBuf::from("workers").join("holder"),
    };
    let _slot = first.make_server_capacity(&holder, 8, 1).unwrap();
    let config = Config {
        lsp_max_servers: 8,
        lsp_user_max_servers: Some(1),
        ..Config::default()
    };
    let defs = builtin_servers();
    let request = |manager: &mut LspManager, kind: ServerKind, root: &str| {
        let def = defs.iter().find(|def| def.kind == kind).unwrap();
        let key = ServerKey {
            kind,
            root: PathBuf::from(root),
        };
        assert!(matches!(
            manager.begin_file_server_start(def, &key, &key.root.join("main"), &config),
            FileServerStart::Failed(ServerAttemptResult::SpawnFailed { .. })
        ));
    };
    let (_, lines) = crate::logging::capture_log_lines(|| {
        request(&mut first, ServerKind::Rust, "first");
        request(&mut second, ServerKind::Rust, "first");
        offset.store(59_999, Ordering::SeqCst);
        request(&mut first, ServerKind::Rust, "first");
        request(&mut second, ServerKind::Rust, "second");
        request(&mut second, ServerKind::Python, "first");
        offset.store(60_000, Ordering::SeqCst);
        request(&mut second, ServerKind::Rust, "first");
    });
    let expected = [
        "server=rust path=first ",
        "server=rust path=second ",
        "server=python path=first ",
        "server=rust path=first ",
    ];
    assert_eq!(lines.len(), expected.len(), "{lines:?}");
    for (line, request) in lines.iter().zip(expected) {
        assert!(line.starts_with("WARN "), "{line}");
        for part in [
            request,
            " reason=process limit_count=1 ",
            "slot_holders=rust:holder",
        ] {
            assert!(line.contains(part), "{line}");
        }
    }
}

#[test]
fn server_capacity_parallel_roots_reserve_atomically_and_dropped_roots_release_slots() {
    let tmp = tempfile::tempdir().unwrap();
    let shared = Arc::new(parking_lot::Mutex::new(ServerCapacity::default()));
    let managers: Vec<_> = (0..3).map(|_| capacity_manager(&shared)).collect();
    let barrier = Arc::new(std::sync::Barrier::new(23));
    let def = builtin_servers()
        .into_iter()
        .find(|def| matches!(def.kind, ServerKind::TypeScript(_)))
        .unwrap();
    let mut workers = Vec::new();
    for index in 0..23 {
        let manager = Arc::clone(&managers[index % managers.len()]);
        let barrier = Arc::clone(&barrier);
        let def = def.clone();
        let root = tmp.path().join(format!("root{index}"));
        std::fs::create_dir_all(&root).unwrap();
        workers.push(std::thread::spawn(move || {
            let config = Config {
                lsp_max_servers: 8,
                lsp_user_max_servers: Some(8),
                ..Config::default()
            };
            let key = ServerKey {
                kind: def.kind.clone(),
                root,
            };
            barrier.wait();
            let start = manager.lock().begin_file_server_start(
                &def,
                &key,
                &key.root.join("index.ts"),
                &config,
            );
            matches!(start, FileServerStart::Spawn(_))
        }));
    }
    assert_eq!(
        workers
            .into_iter()
            .map(|worker| worker.join().unwrap())
            .filter(|started| *started)
            .count(),
        8
    );
    assert_eq!(
        managers
            .iter()
            .map(|manager| manager.lock().server_count())
            .sum::<usize>(),
        8
    );
    assert_eq!(
        shared
            .lock()
            .slots
            .iter()
            .filter(|slot| slot.strong_count() > 0)
            .count(),
        8
    );
    drop(managers);
    assert!(shared
        .lock()
        .slots
        .iter()
        .all(|slot| slot.strong_count() == 0));
    let manager = capacity_manager(&shared);
    assert!(manager
        .lock()
        .make_server_capacity(&key(tmp.path()), 1, 8)
        .is_ok());
}

#[test]
fn server_capacity_two_manager_start_race_never_waits_on_the_other_manager() {
    let shared = Arc::new(parking_lot::Mutex::new(ServerCapacity::default()));
    let first = capacity_manager(&shared);
    let second = capacity_manager(&shared);
    let requester = key(Path::new("requester"));
    let slot = first.lock().make_server_capacity(&requester, 8, 1).unwrap();
    let barrier = Arc::new(std::sync::Barrier::new(2));
    let (tx, rx) = std::sync::mpsc::channel();
    let workers: Vec<_> = [first, second]
        .into_iter()
        .map(|manager| {
            let barrier = Arc::clone(&barrier);
            let tx = tx.clone();
            let requester = requester.clone();
            std::thread::spawn(move || {
                let mut manager = manager.lock();
                barrier.wait();
                tx.send(
                    manager
                        .make_server_capacity(&requester, 8, 1)
                        .unwrap_err()
                        .durability,
                )
                .unwrap();
            })
        })
        .collect();
    for _ in 0..2 {
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(30)).unwrap(),
            FailureDurability::Capacity
        );
    }
    for worker in workers {
        worker.join().unwrap();
    }
    drop(slot);
}

#[test]
fn server_capacity_evicts_global_lru_without_spreading_a_project_limit_to_peers() {
    let tmp = tempfile::tempdir().unwrap();
    let shared = Arc::new(parking_lot::Mutex::new(ServerCapacity::default()));
    let first = capacity_manager(&shared);
    let second = capacity_manager(&shared);
    let config = Config {
        lsp_max_servers: 8,
        lsp_user_max_servers: Some(2),
        ..Config::default()
    };
    let files: Vec<_> = (0..3)
        .map(|index| {
            let root = tmp.path().join(format!("project{index}"));
            std::fs::create_dir_all(&root).unwrap();
            std::fs::write(root.join("tsconfig.json"), "{}").unwrap();
            let file = root.join("index.ts");
            std::fs::write(&file, "export const value = 1;").unwrap();
            file
        })
        .collect();
    let mut tightened = config.clone();
    tightened.lsp_max_servers = 1;
    assert_eq!(
        settled_lsp(&mut first.lock(), |manager| manager
            .ensure_server_for_file(&files[0], &tightened))
        .len(),
        1
    );
    assert_eq!(
        settled_lsp(&mut second.lock(), |manager| manager
            .ensure_server_for_file(&files[1], &config))
        .len(),
        1
    );
    first
        .lock()
        .clients
        .values_mut()
        .next()
        .unwrap()
        .set_last_used_at_for_test(Instant::now() - Duration::from_secs(300));
    assert!(second
        .lock()
        .ensure_server_for_file(&files[2], &config)
        .is_empty());
    assert_eq!(first.lock().server_count(), 0);
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if !settled_lsp(&mut second.lock(), |manager| {
            manager.ensure_server_for_file(&files[2], &config)
        })
        .is_empty()
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the retired server did not release its slot"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(second.lock().server_count(), 2);
}

#[test]
fn diagnostic_authority_capacity_counts_a_server_until_its_child_exits() {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("main.ts");
    std::fs::write(&file, "export const value = 1;").unwrap();
    std::fs::write(tmp.path().join("tsconfig.json"), "{}").unwrap();
    let shared = Arc::new(parking_lot::Mutex::new(ServerCapacity::default()));
    let owner = capacity_manager(&shared);
    let peer = capacity_manager(&shared);
    let config = Config::default();
    let requester = key(tmp.path());
    {
        let mut manager = owner.lock();
        manager.set_extra_env("AFT_FAKE_LSP_IGNORE_SHUTDOWN", "1");
        manager.set_extra_env("AFT_FAKE_LSP_EXIT_DELAY_MS", "3000");
        assert_eq!(
            settled_lsp(&mut manager, |lsp| lsp
                .ensure_server_for_file(&file, &config))
            .len(),
            1
        );

        let error = manager.make_server_capacity(&requester, 1, 2).unwrap_err();
        assert_eq!(error.durability, FailureDurability::Capacity);
        assert!(
            manager.clients.is_empty(),
            "the idle server should be retiring"
        );
        assert_eq!(
            manager
                .make_server_capacity(&requester, 1, 2)
                .unwrap_err()
                .durability,
            FailureDurability::Capacity,
            "its child still counts locally"
        );
    }
    let error = peer
        .lock()
        .make_server_capacity(&requester, 2, 1)
        .unwrap_err();
    assert_eq!(error.durability, FailureDurability::Capacity);

    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if peer.lock().make_server_capacity(&requester, 2, 1).is_ok() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "retired child did not release its slot"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(owner.lock().server_count(), 0);
}

#[test]
fn local_capacity_does_not_retire_another_client_while_shared_retirement_is_pending() {
    let tmp = tempfile::tempdir().unwrap();
    let shared = Arc::new(parking_lot::Mutex::new(ServerCapacity::default()));
    let owner = capacity_manager(&shared);
    let peer = capacity_manager(&shared);
    let config = Config::default();
    for (name, manager) in [("owner", &owner), ("peer", &peer)] {
        let root = tmp.path().join(name);
        std::fs::create_dir(&root).unwrap();
        let file = root.join("main.ts");
        std::fs::write(&file, "export const value = 1;").unwrap();
        std::fs::write(root.join("tsconfig.json"), "{}").unwrap();
        assert_eq!(
            settled_lsp(&mut manager.lock(), |lsp| lsp
                .ensure_server_for_file(&file, &config))
            .len(),
            1
        );
    }
    let mut peer = peer.lock();
    let mut owner = owner.lock();
    // Holding the peer's lock means the shared limit can retire only the owner's client.
    let retiring_child = Arc::clone(owner.capacity_slots.values().next().unwrap());
    let requester = key(tmp.path());
    assert_eq!(
        owner
            .make_server_capacity(&requester, 2, 2)
            .unwrap_err()
            .durability,
        FailureDurability::Capacity
    );
    assert!(owner.clients.is_empty());
    assert_eq!(
        peer.make_server_capacity(&requester, 1, 2)
            .unwrap_err()
            .durability,
        FailureDurability::Capacity
    );
    assert_eq!(
        peer.clients.len(),
        1,
        "an admission already started a retirement"
    );
    drop(retiring_child);
}

#[test]
fn server_capacity_prepare_failure_releases_its_process_slot() {
    let tmp = tempfile::tempdir().unwrap();
    let shared = Arc::new(parking_lot::Mutex::new(ServerCapacity::default()));
    let manager = capacity_manager(&shared);
    let def = builtin_servers()
        .into_iter()
        .find(|def| matches!(def.kind, ServerKind::TypeScript(_)))
        .unwrap();
    let key = ServerKey {
        kind: def.kind.clone(),
        root: tmp.path().to_path_buf(),
    };
    manager
        .lock()
        .override_binary(def.kind.clone(), tmp.path().join("missing"));
    assert!(matches!(
        manager.lock().begin_file_server_start(
            &def,
            &key,
            &tmp.path().join("index.ts"),
            &Config::default()
        ),
        FileServerStart::Failed(_)
    ));
    assert!(manager.lock().capacity_slots.is_empty());
    assert!(shared
        .lock()
        .slots
        .iter()
        .all(|slot| slot.strong_count() == 0));
}

#[cfg(unix)]
#[test]
fn server_capacity_does_not_evict_pending_requests_and_retries_when_finished() {
    let tmp = tempfile::tempdir().unwrap();
    let mut manager = LspManager::new();
    let mut client = sleeping_rust_client(&manager, tmp.path());
    let request = client
        .start_request::<lsp_types::request::HoverRequest>(idle_hover_params(
            &tmp.path().join("lib.rs"),
        ))
        .unwrap();
    let key = key(tmp.path());
    manager.clients.insert(key.clone(), client);
    assert_eq!(
        manager
            .make_server_capacity(&key, 1, 1)
            .unwrap_err()
            .durability,
        FailureDurability::Capacity
    );
    assert_eq!(manager.clients.len(), 1);
    assert!(request.wait(Duration::ZERO).is_err());
    assert_eq!(
        manager
            .make_server_capacity(&key, 1, 1)
            .unwrap_err()
            .durability,
        FailureDurability::Capacity
    );
    assert_eq!(manager.server_count(), 0);
    manager.make_server_capacity(&key, 1, 1).unwrap();
}

#[test]
fn idle_lsp_restart_races_return_start_in_progress_after_three_attempts() {
    for pull in [false, true] {
        let fixture = IdleLspFixture::new();
        let key = fixture
            .lsp()
            .server_key_for_file(&fixture.idle, &fixture.config)
            .unwrap();
        // Both callers acquire the manager to resolve startup, then again to
        // use the client. A pull opens the document in that second acquisition.
        let locks_per_attempt = 2;
        let locks = std::cell::Cell::new(0);
        let detached = std::cell::RefCell::new(None);
        let detachments = std::cell::Cell::new(0);
        let lock = || {
            let call = locks.get();
            assert!(
                call < 3 * locks_per_attempt,
                "restart must stop after three attempts"
            );
            let mut manager = fixture.lsp();
            // Keep startup successful without spawning another process, then
            // detach the client again before the caller can re-lock to use it.
            if call % locks_per_attempt == 0 {
                if let Some(client) = detached.borrow_mut().take() {
                    assert!(manager.clients.insert(key.clone(), client).is_none());
                }
            }
            if (call + 1) % locks_per_attempt == 0 {
                *detached.borrow_mut() = Some(manager.clients.remove(&key).expect("ready client"));
                detachments.set(detachments.get() + 1);
            }
            locks.set(call + 1);
            manager
        };
        let result = if pull {
            pull_file_diagnostics_unlocked(lock, &fixture.idle, &fixture.config, None).map(|_| ())
        } else {
            ensure_file_open_unlocked(lock, &fixture.idle, &fixture.config).map(|_| ())
        };
        match result {
            Err(LspError::ServerNotReady(reason)) => assert_eq!(reason, START_IN_PROGRESS_REASON),
            other => panic!("expected retryable startup error, got {other:?}"),
        }
        assert_eq!(detachments.get(), 3);
        assert_eq!(locks.get(), 3 * locks_per_attempt);
    }
}

#[test]
fn rust_compiler_recheck_is_not_repeated_after_reopening_unchanged_contents() {
    let tmp = tempfile::tempdir().unwrap();
    let root = canonicalize_for_lsp(tmp.path()).unwrap();
    let key = key(&root);
    let file = root.join("lib.rs");
    std::fs::write(&file, "pub fn first() {}\n").unwrap();
    let mut manager = LspManager::new();
    let client =
        lifecycle_fake_client_with_env(&manager, &key, [("AFT_FAKE_LSP_CHECK_ON_SAVE", "0")]);
    manager.clients.insert(key.clone(), client);
    let servers = std::slice::from_ref(&key);
    manager.open_document_for_servers(&file, servers).unwrap();
    manager
        .unproven_rust_compiler_reports
        .insert((key.clone(), file.clone()), None);
    let initial = manager.documents[&key].version(&file);
    assert!(manager.recheck_unproven_rust_file(&key, &file));
    manager.close_inspect_documents(&file, servers).unwrap();
    manager.open_document_for_servers(&file, servers).unwrap();
    assert!(manager.documents[&key].version(&file) > initial);
    assert!(manager.rust_compiler_report_unproven(&key, &file));
    assert!(!manager.recheck_unproven_rust_file(&key, &file));

    manager.close_inspect_documents(&file, servers).unwrap();
    std::fs::write(&file, "pub fn edited() {}\n").unwrap();
    manager.open_document_for_servers(&file, servers).unwrap();
    assert!(manager.recheck_unproven_rust_file(&key, &file));
}

#[test]
fn idle_lsp_detach_clears_only_reaped_instance_state_and_restarts_during_stop() {
    let fixture = IdleLspFixture::new();
    let old_pid = fixture.pid(&fixture.idle).unwrap();
    // Use the manager's own key: its root is canonical, and on Windows the
    // temp path's short `RUNNER~1` spelling would name a different key.
    let key = fixture
        .lsp()
        .server_key_for_file(&fixture.idle, &fixture.config)
        .unwrap();
    {
        let mut manager = fixture.lsp();
        seed_instance_state(&mut manager, &key, &fixture.idle);
    }
    let events = fixture.lsp().event_rx.clone();
    let clients = fixture
        .lsp()
        .take_idle_clients(Instant::now(), Duration::from_secs(300), false);
    assert_eq!(clients.len(), 1);
    LspManager::spawn_idle_lsp_reap(clients);
    // The fake server acknowledges receiving Shutdown but withholds its reply.
    // Start the racing request only after the background stop has begun.
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let event = events
            .recv_deadline(deadline)
            .expect("retiring server must receive Shutdown");
        if matches!(&event.event, LspEvent::Notification { method, .. } if method == "aft-test/shutdownReceived")
        {
            break;
        }
    }
    fixture.assert_only_busy();
    {
        let manager = fixture.lsp();
        assert!(!manager.documents.contains_key(&key));
        assert!(!manager
            .diagnostics
            .has_report_for_server_file(&key, &fixture.idle));
        assert!(!manager
            .diagnostics
            .latest_pull_for_rust
            .contains_key(&(key.clone(), fixture.idle.clone())));
    }
    let response = send_file_request_unlocked::<lsp_types::request::HoverRequest, _>(
        || fixture.lsp(),
        &fixture.idle,
        &fixture.config,
        idle_hover_params(&fixture.idle),
    )
    .expect("a request racing idle detach must restart the server")
    .unwrap();
    assert!(response.is_some());
    assert_ne!(fixture.pid(&fixture.idle).unwrap(), old_pid);
    fixture.hover(&fixture.idle);
    fixture.hover(&fixture.busy);
    // A retired reader's exit must not remove the new client or its state.
    fixture
        .lsp()
        .handle_event(
            &LspEvent::ServerExited {
                server_kind: key.kind.clone(),
                root: key.root.clone(),
                pid: old_pid,
                reason: ServerExitReason::Eof,
            }
            .into(),
        )
        .unwrap();
    fixture.lsp().drain_events();
    fixture.hover(&fixture.idle);
}

#[test]
fn idle_lsp_document_notifications_refresh_last_use_but_push_diagnostics_do_not() {
    use lsp_types::notification::{
        DidChangeTextDocument, DidOpenTextDocument, DidSaveTextDocument,
    };
    let fixture = IdleLspFixture::new();
    let uri: lsp_types::Uri = url::Url::from_file_path(&fixture.idle)
        .unwrap()
        .as_str()
        .parse()
        .unwrap();
    let old = Instant::now() - Duration::from_secs(301);
    let mut manager = fixture.lsp();
    // The manager's own key root, canonical on every platform.
    let server_key = manager
        .server_key_for_file(&fixture.idle, &fixture.config)
        .unwrap();
    let client = manager
        .client_for_file_mut(&fixture.idle, &fixture.config)
        .unwrap();
    macro_rules! refreshed {
        ($send:expr) => {{
            client.set_last_used_at_for_test(old);
            let before = Instant::now();
            $send;
            assert!(client.last_used_at() >= before);
        }};
    }
    refreshed!(client.send_notification::<DidOpenTextDocument>(serde_json::from_value(json!({
        "textDocument": { "uri": uri.as_str(), "languageId": "typescript", "version": 1, "text": "export const n = 1;" }
    })).unwrap()).unwrap());
    refreshed!(client.send_notification::<DidChangeTextDocument>(serde_json::from_value(json!({
        "textDocument": { "uri": uri.as_str(), "version": 2 }, "contentChanges": [{"text": "export const n = 2;"}]
    })).unwrap()).unwrap());
    refreshed!(client
        .send_notification::<DidSaveTextDocument>(
            serde_json::from_value(json!({
                "textDocument": { "uri": uri.as_str() }
            }))
            .unwrap()
        )
        .unwrap());
    refreshed!(client
        .send_full_did_change(&uri, 3, "export const n = 3;")
        .unwrap());
    refreshed!(client.send_did_save_borrowed(&uri, None).unwrap());
    refreshed!(client.record_startup_sync(&uri, true, None));
    client.set_last_used_at_for_test(old);
    manager
        .handle_event(
            &LspEvent::Notification {
                server_kind: server_key.kind,
                root: server_key.root,
                method: "textDocument/publishDiagnostics".into(),
                params: Some(json!({"uri": uri.as_str(), "diagnostics": []})),
            }
            .into(),
        )
        .unwrap();
    assert_eq!(
        manager
            .client_for_file(&fixture.idle, &fixture.config)
            .unwrap()
            .last_used_at(),
        old
    );
}

#[cfg(unix)]
#[test]
fn idle_lsp_never_detaches_an_in_flight_request_even_for_an_idle_root() {
    let tmp = tempfile::tempdir().unwrap();
    let mut manager = LspManager::new();
    let mut client = sleeping_rust_client(&manager, tmp.path());
    let request = client
        .start_request::<lsp_types::request::HoverRequest>(idle_hover_params(
            &tmp.path().join("lib.rs"),
        ))
        .unwrap();
    client.set_last_used_at_for_test(Instant::now() - Duration::from_secs(301));
    manager.clients.insert(key(tmp.path()), client);
    assert!(manager
        .take_idle_clients(Instant::now(), Duration::from_secs(300), true)
        .is_empty());
    assert_eq!(manager.active_client_count(), 1);
    assert!(request.wait(Duration::ZERO).is_err());
    assert_eq!(
        manager
            .take_idle_clients(Instant::now(), Duration::from_secs(300), true)
            .len(),
        1
    );
}

fn key(root: &Path) -> ServerKey {
    ServerKey {
        kind: ServerKind::Rust,
        root: root.to_path_buf(),
    }
}

fn workspace_reply(
    manager: &LspManager,
    key: &ServerKey,
    reply: serde_json::Value,
) -> WorkspacePullReply {
    WorkspacePullReply {
        watched_epoch: None,
        reply: Ok(reply),
        previous_result_ids: manager
            .diagnostics
            .result_ids_for_server(key)
            .into_iter()
            .map(|(file, id, hash)| (file, (id, hash)))
            .collect(),
    }
}

fn seed_instance_state(manager: &mut LspManager, key: &ServerKey, file: &Path) {
    manager
        .documents
        .entry(key.clone())
        .or_default()
        .open(file.to_path_buf());
    manager
        .server_binaries
        .insert(key.clone(), "stand-in".into());
    manager
        .diagnostics
        .publish(key.clone(), file.to_path_buf(), Vec::new());
    manager
        .diagnostics
        .latest_push_for_pull_servers
        .insert((key.clone(), file.to_path_buf()), Vec::new());
    manager
        .diagnostics
        .latest_pull_for_rust
        .insert((key.clone(), file.to_path_buf()), Vec::new());
    manager.inspect_closed_documents.insert(
        (key.clone(), file.to_path_buf()),
        InspectClosedDocument {
            sequence: 1,
            answered: false,
        },
    );
    manager.watched_file_skip_logged.insert(key.clone());
}

#[test]
fn taking_clients_forgets_every_instance_cache() {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("lib.rs");
    let mut manager = LspManager::new();
    seed_instance_state(&mut manager, &key(tmp.path()), &file);
    assert!(manager.take_all_clients().is_empty());
    assert!(manager.diagnostics.latest_push_for_pull_servers.is_empty());
    assert!(manager.diagnostics.latest_pull_for_rust.is_empty());
    assert!(manager.inspect_closed_documents.is_empty());
    assert!(manager.watched_file_skip_logged.is_empty());
    assert!(manager.documents.is_empty());
    assert!(manager.server_binaries.is_empty());
    assert!(manager.diagnostics.is_empty());
}

#[test]
fn exiting_server_forgets_only_its_instance_state() {
    let tmp = tempfile::tempdir().unwrap();
    let exited = key(&tmp.path().join("old"));
    let live = key(&tmp.path().join("live"));
    let file = tmp.path().join("lib.rs");
    let mut manager = LspManager::new();
    for key in [&exited, &live] {
        seed_instance_state(&mut manager, key, &file);
    }
    let _ = manager.handle_event(
        &LspEvent::ServerExited {
            server_kind: exited.kind.clone(),
            root: exited.root.clone(),
            pid: 4242,
            reason: ServerExitReason::Eof,
        }
        .into(),
    );
    assert!(!manager.watched_file_skip_logged.contains(&exited));
    assert!(manager.watched_file_skip_logged.contains(&live));
    for cache in [
        &manager.diagnostics.latest_pull_for_rust,
        &manager.diagnostics.latest_push_for_pull_servers,
    ] {
        assert!(!cache.contains_key(&(exited.clone(), file.clone())));
        assert!(cache.contains_key(&(live.clone(), file.clone())));
    }
    assert!(!manager
        .inspect_closed_documents
        .contains_key(&(exited.clone(), file.clone())));
    assert!(manager
        .inspect_closed_documents
        .contains_key(&(live.clone(), file.clone())));
    assert!(!manager.documents.contains_key(&exited));
    assert!(manager.documents.contains_key(&live));
    assert!(!manager
        .diagnostics
        .has_report_for_server_file(&exited, &file));
    assert!(manager.diagnostics.has_report_for_server_file(&live, &file));
}

#[test]
fn document_pull_ingests_related_full_and_unchanged_reports() {
    let tmp = tempfile::tempdir().unwrap();
    let key = key(tmp.path());
    let requested = tmp.path().join("main.rs");
    let related = tmp.path().join("lib.rs");
    let related_uri = uri_for_path(&related).unwrap().to_string();
    let mut manager = LspManager::new();
    let full = json!({"kind": "full", "items": [], "relatedDocuments": {
        related_uri.clone(): {"kind": "full", "resultId": "related-1", "items": [{
            "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}},
            "message": "dependent error", "severity": 1
        }]}
    }});
    manager.ingest_document_report(
        &key,
        &requested,
        Some(1),
        None,
        serde_json::from_value(full).unwrap(),
    );
    let entries = manager.diagnostics.entries_for_file(&related);
    assert_eq!(
        entries.len(),
        1,
        "dependent-file diagnostics were discarded"
    );
    assert_eq!(entries[0].1.diagnostics[0].message, "dependent error");
    manager.diagnostics.mark_stale_for_file(&related);
    let unchanged = json!({"kind": "unchanged", "resultId": "main-1", "relatedDocuments": {
        related_uri: {"kind": "unchanged", "resultId": "related-1"}
    }});
    manager.ingest_document_report(
        &key,
        &requested,
        Some(1),
        None,
        serde_json::from_value(unchanged).unwrap(),
    );
    assert!(!manager
        .diagnostics
        .has_fresh_report_for_server_file(&key, &related));
    assert_eq!(
        manager.diagnostics.entries_for_file(&related)[0]
            .1
            .diagnostics[0]
            .message,
        "dependent error"
    );
}

#[test]
fn workspace_pull_preserves_versions_and_refreshes_unchanged_reports() {
    let tmp = tempfile::tempdir().unwrap();
    let key = key(tmp.path());
    let file = tmp.path().join("lib.rs");
    let uri = uri_for_path(&file).unwrap();
    let mut manager = LspManager::new();
    std::fs::write(&file, "pub fn f() {}\n").unwrap();
    let file = canonicalize_for_lsp(&file).unwrap();
    manager.sync_document_version_for_test(&key, &file, 7);
    manager
        .finish_workspace_pull(
            &key,
            workspace_reply(
                &manager,
                &key,
                json!({"items": [{
                    "uri": uri, "version": 7, "kind": "full", "resultId": "v1", "items": []
                }]}),
            ),
        )
        .unwrap();
    assert_eq!(
        manager.diagnostics.entries_for_file(&file)[0].1.version,
        Some(7)
    );
    let reply = workspace_reply(
        &manager,
        &key,
        json!({"items": [{
            "uri": uri, "version": 8, "kind": "unchanged", "resultId": "v1"
        }]}),
    );
    manager.diagnostics.mark_stale_for_file(&file);
    manager.sync_document_version_for_test(&key, &file, 8);
    let result = manager.finish_workspace_pull(&key, reply).unwrap();
    assert_eq!(result.files_reported, vec![file.clone()]);
    assert!(manager
        .diagnostics
        .has_fresh_report_for_server_file(&key, &file));
    assert_eq!(
        manager.diagnostics.entries_for_file(&file)[0].1.version,
        Some(8)
    );
    manager.sync_document_version_for_test(&key, &file, 9);
    manager
        .finish_workspace_pull(
            &key,
            workspace_reply(
                &manager,
                &key,
                json!({"items": [{
                    "uri": uri_for_path(&file).unwrap(), "version": 9, "kind": "full", "items": []
                }]}),
            ),
        )
        .unwrap();
    assert!(
        !manager.diagnostics.entries_for_file(&file)[0]
            .1
            .from_document_pull
    );
}

fn workspace_unchanged_fixture() -> (tempfile::TempDir, LspManager, ServerKey, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let key = key(&canonicalize_for_lsp(tmp.path()).unwrap());
    let file = key.root.join("lib.rs");
    std::fs::write(&file, "fn old_text() {}\n").unwrap();
    let mut manager = LspManager::new();
    let mut client = lifecycle_fake_client_with_env(
        &manager,
        &key,
        [
            ("AFT_FAKE_LSP_PULL", "1"),
            ("AFT_FAKE_LSP_WORKSPACE", "1"),
            ("AFT_FAKE_LSP_WS_UNCHANGED", "1"),
        ],
    );
    client.set_rust_analyzer_quiescent(true);
    manager.clients.insert(key.clone(), client);
    manager.sync_document_version_for_test(&key, &file, 7);
    let reply = workspace_reply(
        &manager,
        &key,
        json!({"items": [{
            "uri": uri_for_path(&file).unwrap(), "version": 7, "kind": "full", "resultId": "old",
            "items": [{
                "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}},
                "severity": 1, "message": "diagnostic from old text"
            }]
        }]}),
    );
    manager.finish_workspace_pull(&key, reply).unwrap();
    assert!(manager.has_authoritative_report_for_file(&file));
    (tmp, manager, key, file)
}

#[test]
fn workspace_pull_omits_result_id_after_outside_write() {
    let (_tmp, mut manager, key, file) = workspace_unchanged_fixture();
    std::fs::write(&file, "fn fixed_text() {}\n").unwrap();
    // The fake server echoes unchanged items only for result IDs it receives.
    let result = manager.pull_workspace_diagnostics(&key, None).unwrap();
    assert!(
        result.complete && result.files_reported.is_empty(),
        "{result:?}"
    );
}

#[test]
fn workspace_pull_rejects_unchanged_after_document_sync_in_flight() {
    let (_tmp, mut manager, key, file) = workspace_unchanged_fixture();
    let pending = manager.begin_workspace_pull(&key).unwrap().unwrap();
    let reply = pending.wait(Duration::from_secs(5));
    assert_eq!(
        reply.reply.as_ref().unwrap()["items"][0]["resultId"],
        "next-old"
    );

    std::fs::write(&file, "fn fixed_text() {}\n").unwrap();
    manager.invalidate_diagnostic_content(&key, &file);
    // The fake server puts version 99 on its unchanged replies. Simulate an
    // edit syncing that version before the manager consumes the reply.
    manager.sync_document_version_for_test(&key, &file, 99);
    let result = manager.finish_workspace_pull(&key, reply).unwrap();
    assert!(
        !manager.has_authoritative_report_for_file(&file),
        "{result:?}"
    );
    assert!(
        !result.complete && result.files_reported.is_empty(),
        "{result:?}"
    );
}

#[test]
fn overflow_drift_scan_hashes_each_path_once_across_servers() {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("main.rs");
    std::fs::write(&file, "fn main() {}\n").unwrap();
    let mut manager = LspManager::new();
    for kind in [
        ServerKind::Rust,
        ServerKind::TypeScript(None),
        ServerKind::Biome,
    ] {
        manager
            .documents
            .entry(ServerKey {
                kind,
                root: tmp.path().to_path_buf(),
            })
            .or_default()
            .open(file.clone());
    }
    let before = crate::lsp::document::CONTENT_READS.with(|reads| reads.get());
    assert_eq!(manager.resync_drifted_open_documents(&Config::default()), 0);
    let after = crate::lsp::document::CONTENT_READS.with(|reads| reads.get());
    assert_eq!(
        after - before,
        1,
        "each server independently hashed the same path"
    );
}

#[cfg(unix)]
fn sleeping_rust_client(manager: &LspManager, root: &Path) -> LspClient {
    LspClient::spawn_with_reclaim_root(
        ServerKind::Rust,
        root.to_path_buf(),
        Path::new("sh"),
        &["-c".into(), "exec sleep 60".into()],
        &HashMap::new(),
        manager.event_sender_for_test(),
        manager.child_registry.clone(),
        None,
        false,
    )
    .unwrap()
}

#[cfg(unix)]
#[test]
fn workspace_pull_from_warming_server_remains_provisional() {
    let tmp = tempfile::tempdir().unwrap();
    let key = key(tmp.path());
    let file = tmp.path().join("lib.rs");
    let mut manager = LspManager::new();
    std::fs::write(&file, "pub fn f() {}\n").unwrap();
    let file = canonicalize_for_lsp(&file).unwrap();
    manager.sync_document_version_for_test(&key, &file, 7);
    manager
        .clients
        .insert(key.clone(), sleeping_rust_client(&manager, tmp.path()));
    manager.finish_workspace_pull(&key, workspace_reply(&manager, &key, json!({"items": [{
        "uri": uri_for_path(&file).unwrap(), "version": 7, "kind": "full", "resultId": "v1", "items": []
    }]}))).unwrap();
    assert!(manager.diagnostics.entries_for_file(&file)[0].1.provisional);
    let reply = workspace_reply(
        &manager,
        &key,
        json!({"items": [{
            "uri": uri_for_path(&file).unwrap(), "version": 7, "kind": "unchanged", "resultId": "v1"
        }]}),
    );
    manager.diagnostics.mark_stale_for_file(&file);
    manager.finish_workspace_pull(&key, reply).unwrap();
    assert!(manager.diagnostics.entries_for_file(&file)[0].1.provisional);
    manager
        .clients
        .get_mut(&key)
        .unwrap()
        .set_rust_analyzer_quiescent(true);
    manager.finish_workspace_pull(&key, workspace_reply(&manager, &key, json!({"items": [{
        "uri": uri_for_path(&file).unwrap(), "version": 7, "kind": "unchanged", "resultId": "v1"
    }]}))).unwrap();
    assert!(!manager.diagnostics.entries_for_file(&file)[0].1.provisional);
}

#[cfg(unix)]
#[test]
fn rejected_close_preserves_open_document_and_diagnostics() {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("lib.rs");
    std::fs::write(&file, "fn main() {}\n").unwrap();
    let file = canonicalize_for_lsp(&file).unwrap();
    let key = key(tmp.path());
    let mut manager = LspManager::new();
    let client = sleeping_rust_client(&manager, tmp.path());
    client.mark_unresponsive_if_silent(client.received_message_count());
    manager.clients.insert(key.clone(), client);
    seed_instance_state(&mut manager, &key, &file);
    assert!(matches!(
        manager.close_file_for_servers(&file, std::slice::from_ref(&key)),
        Err(LspError::ServerNotReady(_))
    ));
    assert!(
        manager.documents[&key].is_open(&file),
        "unqueued didClose lost the open document"
    );
    assert!(manager.diagnostics.has_report_for_server_file(&key, &file));
}

fn lifecycle_fake_client(manager: &LspManager, key: &ServerKey) -> LspClient {
    lifecycle_fake_client_with_env(manager, key, [])
}

fn lifecycle_fake_client_with_env<'a>(
    manager: &LspManager,
    key: &ServerKey,
    env: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> LspClient {
    super::idle_fixture::lifecycle_fake_client_with_env(
        manager,
        key,
        &crate::fake_lsp_test_helper::fake_server_binary(),
        env,
    )
}

fn scoped_publish_fixture() -> (tempfile::TempDir, LspManager, ServerKey, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let root = canonicalize_for_lsp(tmp.path()).unwrap();
    let file = root.join("main.ts");
    std::fs::write(&file, "export const n = 1;\n").unwrap();
    let key = ServerKey {
        kind: ServerKind::Biome,
        root,
    };
    let mut manager = LspManager::new();
    let client =
        lifecycle_fake_client_with_env(&manager, &key, [("AFT_FAKE_LSP_PULL_FROM_CONTENT", "1")]);
    manager.clients.insert(key.clone(), client);
    (tmp, manager, key, file)
}

fn queue_scoped_publish(
    manager: &LspManager,
    key: &ServerKey,
    file: &Path,
    version: Option<i32>,
    diagnostics: serde_json::Value,
) {
    manager
        .event_tx
        .send(ReceivedLspEvent {
            instance: Some(manager.clients[key].instance),
            receive_order: None,
            event: LspEvent::Notification {
                server_kind: key.kind.clone(),
                root: key.root.clone(),
                method: "textDocument/publishDiagnostics".into(),
                params: Some(serde_json::json!({
                    "uri": uri_for_path(file).unwrap(),
                    "version": version,
                    "diagnostics": diagnostics,
                })),
            },
        })
        .unwrap();
}

#[test]
fn scoped_publish_teaches_version_support_even_before_an_unversioned_publish() {
    let (_tmp, mut manager, key, file) = scoped_publish_fixture();
    let mut lease = manager.scoped_report_lease();
    manager.reserve_scoped_reports_for_file(&mut lease, &file, std::slice::from_ref(&key), 1);
    queue_scoped_publish(&manager, &key, &file, Some(1), serde_json::json!([]));
    queue_scoped_publish(&manager, &key, &file, None, serde_json::json!([]));
    manager.drain_events();

    manager.note_inspect_closed_document(&key, &file);
    manager.reopen_inspect_closed_document(&key, &file);
    assert!(
        manager.is_late_close_reply(&key, &file, false, true),
        "a later unversioned publish must not hide the evidence that the server versions reports"
    );
}

#[test]
fn scoped_publish_preserves_certified_history_for_a_stale_replacement() {
    let (_tmp, mut manager, key, file) = scoped_publish_fixture();
    let mut lease = manager.scoped_report_lease();
    manager.reserve_scoped_reports_for_file(&mut lease, &file, std::slice::from_ref(&key), 1);
    manager
        .open_document_for_servers(&file, std::slice::from_ref(&key))
        .unwrap();
    let version = manager.documents[&key].version(&file).unwrap();
    queue_scoped_publish(&manager, &key, &file, Some(version), serde_json::json!([]));
    manager.drain_events();
    manager
        .documents
        .get_mut(&key)
        .unwrap()
        .bump_version(&file)
        .unwrap();
    queue_scoped_publish(&manager, &key, &file, None, serde_json::json!([]));
    manager.drain_events();

    assert!(
        manager
            .diagnostics
            .report_for_server_file(&key, &file)
            .unwrap()
            .needs_recertification(),
        "a stale replacement must remember the earlier content-certified publish"
    );
}

#[test]
fn versionless_push_requires_scoped_repull_for_a_non_progress_server() {
    let tmp = tempfile::tempdir().unwrap();
    let root = canonicalize_for_lsp(tmp.path()).unwrap();
    let file = root.join("main.go");
    std::fs::write(&file, "package main\n").unwrap();
    let key = ServerKey {
        kind: ServerKind::Go,
        root,
    };
    let mut lsp = LspManager::new();
    let client = lifecycle_fake_client_with_env(&lsp, &key, [("AFT_FAKE_LSP_PULL", "1")]);
    assert!(!client.uses_analysis_progress());
    lsp.clients.insert(key.clone(), client);
    lsp.open_document_for_servers(&file, std::slice::from_ref(&key))
        .unwrap();
    let version = lsp.documents[&key].version(&file);
    lsp.ingest_document_report(
        &key,
        &file,
        version,
        None,
        serde_json::from_value(json!({"kind":"full", "items":[]})).unwrap(),
    );
    let epoch = lsp.diagnostic_epoch(&key, &file);
    assert!(lsp.server_supports_pull_for_file(&key, &file));
    assert!(lsp.has_report_for_open_document(&key, &file));

    for order in [100, 101] {
        assert!(lsp.handle_publish_diagnostics_ordered(key.kind.clone(), key.root.clone(),
            &json!({"uri": uri_for_path(&file).unwrap(), "diagnostics": new_closed_diagnostics()}), Some(order)).is_none());
        assert_eq!(
            lsp.diagnostic_epoch(&key, &file),
            epoch,
            "the pull rows must not be evicted"
        );
        assert!(
            !lsp.has_report_for_open_document(&key, &file),
            "scoped inspect must ask the server again"
        );
    }
    assert!(lsp.background_pull_pending.is_empty());
    let pull = lsp
        .begin_document_pull(&key, &file, Instant::now() + Duration::from_secs(3))
        .unwrap();
    assert!(matches!(
        lsp.finish_document_pull(pull),
        PullFileOutcome::Full { .. }
    ));
    assert!(lsp.has_report_for_open_document(&key, &file));
}

#[test]
fn versionless_push_preserves_open_pull_certificate_and_queues_repull() {
    let tmp = tempfile::tempdir().unwrap();
    let root = canonicalize_for_lsp(tmp.path()).unwrap();
    let file = root.join("main.py");
    std::fs::write(&file, "n = 1\n").unwrap();
    let key = ServerKey {
        kind: ServerKind::Python,
        root,
    };
    let manager = Arc::new(parking_lot::Mutex::new(LspManager::new()));
    let mut lsp = manager.lock();
    let client = lifecycle_fake_client_with_env(&lsp, &key, [("AFT_FAKE_LSP_PULL", "1")]);
    lsp.clients.insert(key.clone(), client);
    lsp.open_document_for_servers(&file, std::slice::from_ref(&key))
        .unwrap();
    let version = lsp.documents[&key].version(&file);
    lsp.ingest_document_report(
        &key,
        &file,
        version,
        None,
        serde_json::from_value(json!({"kind":"full", "items":[]})).unwrap(),
    );
    let epoch = lsp.diagnostic_epoch(&key, &file);
    assert!(lsp.report_content_hash(&key, &file).is_some());
    assert!(lsp.server_supports_pull_for_file(&key, &file));
    assert!(lsp.has_current_open_diagnostic_certificate(&key, &file));
    lsp.enable_background_document_pulls(Arc::downgrade(&manager));
    lsp.background_pull_pauses = 1;
    let pair = (key.clone(), file.clone());
    assert!(!lsp.background_pull_pending.contains(&pair));

    // Handle only this receipt: a queued startup refresh can also schedule
    // a pull and would hide a missing re-pull from the publication itself.
    let replaced = lsp.handle_publish_diagnostics_ordered(
        key.kind.clone(),
        key.root.clone(),
        &json!({"uri": uri_for_path(&file).unwrap(), "diagnostics": new_closed_diagnostics()}),
        Some(100),
    );
    assert!(replaced.is_none());
    assert_eq!(
        lsp.diagnostic_epoch(&key, &file),
        epoch,
        "the pull certificate must not be evicted"
    );
    assert!(
        lsp.background_pull_pending.contains(&pair),
        "the differing push should still request updated analysis"
    );
}

#[test]
fn ineligible_pushes_leave_current_versioned_and_pulled_diagnostics_in_place() {
    let (_tmp, mut manager, key, file) = versionless_push_fixture();
    queue_scoped_publish(&manager, &key, &file, Some(2), new_closed_diagnostics());
    manager.drain_events();
    let versioned_epoch = manager.diagnostic_epoch(&key, &file).unwrap();
    queue_scoped_publish(&manager, &key, &file, Some(3), json!([]));
    manager.drain_events();
    assert_eq!(manager.diagnostic_epoch(&key, &file), Some(versioned_epoch));
    ordered_versionless_publish(&manager, &key, &file, 11, json!([]));
    manager.drain_events();
    assert_eq!(manager.diagnostic_epoch(&key, &file), Some(versioned_epoch));

    manager.ingest_document_report(
        &key,
        &file,
        Some(2),
        None,
        serde_json::from_value(json!({"kind":"full", "items":new_closed_diagnostics()})).unwrap(),
    );
    let pulled_epoch = manager.diagnostic_epoch(&key, &file).unwrap();
    ordered_versionless_publish(&manager, &key, &file, 12, json!([]));
    manager.drain_events();
    assert_eq!(manager.diagnostic_epoch(&key, &file), Some(pulled_epoch));
    assert_eq!(manager.get_diagnostics_for_file(&file).len(), 1);
}

#[test]
fn diagnostics_clears_drop_only_matching_merge_inputs() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let rust = ServerKey {
        kind: ServerKind::Rust,
        root: root.into(),
    };
    let other = ServerKey {
        kind: ServerKind::Rust,
        root: root.join("other"),
    };
    let first = root.join("first.rs");
    let second = root.join("second.rs");
    for clear in ["pair", "file", "server"] {
        let pairs = [
            (rust.clone(), first.clone()),
            (rust.clone(), second.clone()),
            (other.clone(), first.clone()),
        ];
        let mut store = DiagnosticsStore::new();
        for (key, file) in &pairs {
            store.publish_full(key.clone(), file.clone(), vec![], None, None);
            store
                .latest_push_for_pull_servers
                .insert((key.clone(), file.clone()), vec![]);
            store
                .latest_pull_for_rust
                .insert((key.clone(), file.clone()), vec![]);
        }
        match clear {
            "pair" => store.clear_for_server_file(&rust, &first),
            "file" => assert!(store.clear_for_file(&first)),
            "server" => store.clear_for_server(&rust),
            _ => unreachable!(),
        }
        for (key, file) in pairs {
            let expected = store.report_for_server_file(&key, &file).is_some();
            let pair = (key, file);
            assert_eq!(
                store.latest_push_for_pull_servers.contains_key(&pair),
                expected,
                "{clear}: push {pair:?}"
            );
            assert_eq!(
                store.latest_pull_for_rust.contains_key(&pair),
                expected,
                "{clear}: pull {pair:?}"
            );
        }
    }
}

#[test]
fn disabling_worker_cargo_discards_merge_inputs_for_the_retired_instance() {
    let (_tmp, mut lsp, rust) = progress_overflow_client(ServerKind::Rust);
    let file = rust.root.join("lib.rs");
    let pair = (rust.clone(), file.clone());
    lsp.diagnostics
        .publish_full(rust.clone(), file, vec![], None, None);
    lsp.diagnostics
        .latest_push_for_pull_servers
        .insert(pair.clone(), vec![]);
    lsp.diagnostics
        .latest_pull_for_rust
        .insert(pair.clone(), vec![]);
    lsp.unproven_rust_compiler_reports
        .insert(pair.clone(), None);

    lsp.disable_rust_cargo_for_worker();
    assert!(!lsp.clients.contains_key(&rust));
    assert!(
        !lsp.unproven_rust_compiler_reports.contains_key(&pair),
        "the worker's client must not inherit the retired client's compiler retry state"
    );
    assert!(!lsp
        .diagnostics
        .latest_push_for_pull_servers
        .contains_key(&pair));
    assert!(!lsp.diagnostics.latest_pull_for_rust.contains_key(&pair));
}

#[test]
fn diagnostics_lru_drops_both_merge_inputs_on_insert_and_shrink() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let file = root.join("main.rs");
    let rust = ServerKey {
        kind: ServerKind::Rust,
        root: root.into(),
    };
    let other = ServerKey {
        kind: ServerKind::Custom("other".into()),
        root: root.into(),
    };
    for (first, last) in [(2, 2), (3, 2)] {
        let mut manager = LspManager::new();
        manager.diagnostics.set_capacity(first);
        let more = root.join(format!("extra-{first}.rs"));
        for key in [&rust, &other] {
            manager
                .diagnostics
                .publish_full(key.clone(), file.clone(), vec![], None, None);
            let pair = (key.clone(), file.clone());
            manager
                .diagnostics
                .latest_push_for_pull_servers
                .insert(pair.clone(), vec![]);
            manager
                .diagnostics
                .latest_pull_for_rust
                .insert(pair, vec![]);
        }
        manager
            .diagnostics
            .publish_full(rust.clone(), more, vec![], None, None);
        manager.diagnostics.set_capacity(last);
        let evicted = (rust.clone(), file.clone());
        let retained = (other.clone(), file.clone());
        assert!(manager
            .diagnostics
            .report_for_server_file(&rust, &file)
            .is_none());
        for cache in [
            &manager.diagnostics.latest_push_for_pull_servers,
            &manager.diagnostics.latest_pull_for_rust,
        ] {
            assert!(
                cache.get(&evicted).is_none(),
                "eviction did not drop the merge input"
            );
            assert!(
                cache.get(&retained).is_some(),
                "eviction dropped another producer's merge input"
            );
        }
    }
}

#[test]
fn diagnostic_authority_delayed_older_push_does_not_replace_current_report() {
    let (_tmp, mut manager, key, file) = scoped_publish_fixture();
    manager.sync_document_version_for_test(&key, &file, 2);
    queue_scoped_publish(&manager, &key, &file, Some(2), new_closed_diagnostics());
    manager.drain_events();
    assert!(manager.report_content_hash(&key, &file).is_some());

    queue_scoped_publish(&manager, &key, &file, Some(1), json!([]));
    manager.drain_events();

    let report = manager
        .diagnostics
        .report_for_server_file(&key, &file)
        .unwrap();
    assert_eq!(report.version, Some(2));
    assert_eq!(report.diagnostics.len(), 1);
    assert!(manager.report_content_hash(&key, &file).is_some());
}

fn versionless_push_fixture() -> (tempfile::TempDir, LspManager, ServerKey, PathBuf) {
    versionless_push_fixture_with_reopen_mode("silent")
}

fn versionless_push_fixture_with_reopen_mode(
    mode: &str,
) -> (tempfile::TempDir, LspManager, ServerKey, PathBuf) {
    versionless_push_fixture_with_env(mode, &[])
}

fn versionless_push_fixture_with_env(
    mode: &str,
    extra: &[(&str, &str)],
) -> (tempfile::TempDir, LspManager, ServerKey, PathBuf) {
    // Content mode suppresses the fake's automatic empty didOpen and didClose
    // reports. Pull capability stays off, so tests control every publication.
    let mut env = vec![
        ("AFT_FAKE_LSP_PULL", "0"),
        ("AFT_FAKE_LSP_PULL_FROM_CONTENT", "1"),
        ("AFT_FAKE_LSP_REOPEN_BARRIER", mode),
    ];
    env.extend_from_slice(extra);
    let (tmp, mut manager, key) =
        progress_overflow_client_with_env(ServerKind::TypeScript(None), &env);
    let file = key.root.join("main.ts");
    let text = "const n = 2;\n";
    std::fs::write(&file, text).unwrap();
    let snapshot = DiskSnapshot::for_content(&file, text, Instant::now()).with_sync_order(Some(10));
    manager
        .documents
        .entry(key.clone())
        .or_default()
        .sync_at_version(file.clone(), 2, &snapshot);
    assert!(!manager.clients[&key].uses_document_pull(Some(&file)));
    (tmp, manager, key, file)
}

fn ordered_versionless_publish(
    manager: &LspManager,
    key: &ServerKey,
    file: &Path,
    order: u64,
    diagnostics: serde_json::Value,
) {
    send_progress_fixture_event(
        manager,
        key,
        order,
        LspEvent::Notification {
            server_kind: key.kind.clone(),
            root: key.root.clone(),
            method: "textDocument/publishDiagnostics".into(),
            params: Some(json!({"uri": uri_for_path(file).unwrap(), "diagnostics": diagnostics})),
        },
    );
}

#[test]
fn versionless_push_dequeued_by_waiter_cannot_replace_a_newer_receipt() {
    let (_tmp, mut manager, key, file) = versionless_push_fixture();
    ordered_versionless_publish(&manager, &key, &file, 11, new_closed_diagnostics());
    let older = std::iter::from_fn(|| manager.event_rx.try_recv().ok()).find(|receipt| {
        receipt.receive_order == Some(11) && matches!(&receipt.event, LspEvent::Notification { method, .. } if method == "textDocument/publishDiagnostics")
    }).expect("publication A must be held by the waiter");
    ordered_versionless_publish(&manager, &key, &file, 12, json!([]));
    manager.drain_events();
    let newer_epoch = manager.diagnostic_epoch(&key, &file).unwrap();
    manager.handle_waited_event(Some(older));
    assert_eq!(manager.diagnostic_epoch(&key, &file), Some(newer_epoch));
    assert!(manager.get_diagnostics_for_file(&file).is_empty());
}

#[test]
fn versionless_push_waits_for_the_newest_publication_in_the_settle_window() {
    let (_tmp, mut manager, key, file) = versionless_push_fixture();
    let pre = manager.snapshot_pre_edit_state(&file);
    let expected = [(key.clone(), 2)];
    ordered_versionless_publish(&manager, &key, &file, 11, new_closed_diagnostics());

    let immediate = manager.wait_for_post_edit_diagnostics(
        &file,
        &Config::default(),
        &expected,
        &pre,
        Duration::ZERO,
    );
    assert!(
        !immediate.complete(),
        "old publication answered before it settled: {immediate:?}"
    );
    ordered_versionless_publish(&manager, &key, &file, 12, json!([]));
    let started = Instant::now();
    let settled = manager.wait_for_post_edit_diagnostics(
        &file,
        &Config::default(),
        &expected,
        &pre,
        Duration::from_secs(2),
    );
    let elapsed = started.elapsed();
    eprintln!("TypeScript versionless post-edit wait: {elapsed:?}");

    assert!(
        settled.complete() && settled.diagnostics.is_empty(),
        "{settled:?}"
    );
    assert!(elapsed >= Duration::from_millis(300), "{elapsed:?}");
    assert!(elapsed < Duration::from_millis(600), "{elapsed:?}");
}

#[test]
fn versionless_push_stays_provisional_after_a_versioned_report_for_this_document() {
    let (_tmp, mut manager, key, file) = versionless_push_fixture();
    queue_scoped_publish(&manager, &key, &file, Some(2), json!([]));
    manager.drain_events();
    assert!(manager.report_content_hash(&key, &file).is_some());

    let text = std::fs::read_to_string(&file).unwrap();
    let edited = DiskSnapshot::for_content(&file, &text, Instant::now()).with_sync_order(Some(10));
    assert_eq!(
        manager
            .documents
            .get_mut(&key)
            .unwrap()
            .bump_version_with(&file, &edited),
        Some(3)
    );

    ordered_versionless_publish(&manager, &key, &file, 11, new_closed_diagnostics());
    manager.drain_events();
    let report = manager
        .diagnostics
        .report_for_server_file(&key, &file)
        .unwrap();
    assert!(
        report.provisional && report.content_hash.is_none(),
        "{report:?}"
    );

    let store = manager.documents.get_mut(&key).unwrap();
    store.close(&file).unwrap();
    let snapshot =
        DiskSnapshot::for_content(&file, &text, Instant::now()).with_sync_order(Some(20));
    assert_eq!(store.open_with(file.clone(), &snapshot), 4);
    ordered_versionless_publish(&manager, &key, &file, 21, json!([]));
    manager.drain_events();
    assert!(
        manager.push_settles_at(&key, &file).is_some(),
        "a reopened document can establish support independently"
    );
}

#[test]
fn versionless_push_stays_incomplete_when_the_budget_expires_mid_window() {
    let (_tmp, mut manager, key, file) = versionless_push_fixture();
    let pre = manager.snapshot_pre_edit_state(&file);
    ordered_versionless_publish(&manager, &key, &file, 11, json!([]));
    let outcome = manager.wait_for_post_edit_diagnostics(
        &file,
        &Config::default(),
        &[(key.clone(), 2)],
        &pre,
        Duration::from_millis(40),
    );
    assert_eq!(outcome.pending_servers, [key], "{outcome:?}");
    assert!(outcome.accepted_snapshots.is_empty(), "{outcome:?}");
}

#[test]
fn diagnostic_authority_quiet_post_edit_wait_keeps_syncing_text() {
    let tmp = tempfile::tempdir().unwrap();
    let root = canonicalize_for_lsp(tmp.path()).unwrap();
    let file = root.join("main.ts");
    let key = ServerKey {
        kind: ServerKind::Biome,
        root,
    };
    let mut manager = LspManager::new();
    let client = lifecycle_fake_client_with_env(
        &manager,
        &key,
        [
            ("AFT_FAKE_LSP_DISABLE_PUSH", "0"),
            ("AFT_FAKE_LSP_SILENT_FIRST_CHANGE", "1"),
        ],
    );
    manager.clients.insert(key.clone(), client);
    let mut edit = |text, timeout| {
        std::fs::write(&file, text).unwrap();
        let pre = manager.snapshot_pre_edit_state(&file);
        let sent = manager
            .notify_file_changed_for_server_keys(file.clone(), text, vec![key.clone()])
            .expect("a quiet post-edit wait must not prevent the next sync");
        manager.wait_for_post_edit_diagnostics(&file, &Config::default(), &sent, &pre, timeout)
    };
    assert!(edit("const n = 1;", Duration::from_secs(5)).complete());
    let quiet = edit("const n = 2;", Duration::from_millis(100));
    assert_eq!(quiet.pending_servers, vec![key.clone()]);
    let next = edit("const n = 3;", Duration::from_secs(5));
    assert!(next.complete(), "{next:?}");
    assert!(quiet.unresponsive_servers.is_empty(), "{quiet:?}");
}

#[test]
fn diagnostic_authority_rename_retires_old_document_in_every_server() {
    let (_tmp, mut manager, key, file) = scoped_publish_fixture();
    let other = ServerKey {
        kind: ServerKind::Custom("second-producer".into()),
        root: key.root.clone(),
    };
    let client = lifecycle_fake_client(&manager, &other);
    manager.clients.insert(other.clone(), client);
    let keys = [key, other];
    manager.open_document_for_servers(&file, &keys).unwrap();
    let old_version = manager.documents[&keys[0]].version(&file).unwrap();
    let renamed = file.with_file_name("renamed.ts");
    std::fs::rename(&file, &renamed).unwrap();

    manager.clear_diagnostics_for_file(&file);
    for key in &keys {
        assert!(!manager.documents[key].is_open(&file));
        assert!(manager.documents[key].next_open_version() > old_version);
        queue_scoped_publish(
            &manager,
            key,
            &file,
            Some(old_version),
            new_closed_diagnostics(),
        );
    }
    let mut closed = HashSet::new();
    let deadline = Instant::now() + Duration::from_secs(15);
    while closed.len() < keys.len() {
        for event in manager.drain_events().events {
            if let LspEvent::Notification {
                server_kind,
                method,
                params,
                ..
            } = event
            {
                if method == "custom/documentClosed" {
                    assert_eq!(
                        params.unwrap()["uri"],
                        uri_for_path(&file).unwrap().as_str()
                    );
                    closed.insert(server_kind);
                }
            }
        }
        assert!(
            Instant::now() < deadline,
            "servers that received didClose: {closed:?}"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    std::fs::copy(&renamed, &file).unwrap();
    for key in &keys {
        assert!(manager.report_content_hash(key, &file).is_none());
    }
}

#[test]
fn recreated_rust_file_keeps_compiler_errors_and_rejects_an_older_receipt() {
    use crate::lsp::completed_rust_check::{CompletedRustCheck, Runtime};

    let (_tmp, mut manager, key) = progress_overflow_client(ServerKind::Rust);
    let file = key.root.join("lib.rs");
    std::fs::write(&file, "pub fn f() {}\n").unwrap();
    let cache = CompletedRustCheck::in_memory(
        &key.root,
        &key.root,
        Runtime {
            binary: crate::fake_lsp_test_helper::fake_server_binary().to_path_buf(),
            args: Vec::new(),
            env: HashMap::new(),
            options: None,
            launch_env: None,
            sandbox: None,
            validation_gate: None,
        },
    )
    .unwrap();
    manager.clients.get_mut(&key).unwrap().completed_rust_check = Some(cache);
    manager
        .open_document_for_servers(&file, std::slice::from_ref(&key))
        .unwrap();
    std::fs::remove_file(&file).unwrap();
    std::fs::write(&file, "pub fn f() {}\n").unwrap();
    manager.retire_removed_document(&file);
    assert!(!manager.documents[&key].is_open(&file));

    ordered_versionless_publish(&manager, &key, &file, 100, new_closed_diagnostics());
    manager.drain_events();
    ordered_versionless_publish(&manager, &key, &file, 99, json!([]));
    manager.drain_events();
    let cache = manager.clients[&key].completed_rust_check.as_ref().unwrap();
    assert!(
        matches!(cache.report_rows_for_test(&file), Some(rows) if rows.len() == 1),
        "the newest compiler error must survive the document fence and an older clean receipt"
    );
    assert!(!manager.has_authoritative_report_for_file(&file));
}

fn reopen_versionless_fixture_document(manager: &mut LspManager, key: &ServerKey, file: &Path) {
    manager.retire_removed_document(file);
    assert!(!manager.documents[key].is_open(file));
    manager
        .open_document_for_servers(file, std::slice::from_ref(key))
        .unwrap();
}

#[test]
fn reopened_file_does_not_certify_two_backlogged_publications() {
    for first in [json!([]), new_closed_diagnostics()] {
        let (_tmp, mut manager, key, file) = versionless_push_fixture();
        reopen_versionless_fixture_document(&mut manager, &key, &file);
        let document = manager.documents[&key].entry(&file).unwrap();
        let version = document.version;
        let order = document.sync_order.unwrap() + 1;
        let pre = manager.snapshot_pre_edit_state(&file);
        ordered_versionless_publish(&manager, &key, &file, order, first);
        ordered_versionless_publish(&manager, &key, &file, order + 1, json!([]));
        let outcome = manager.wait_for_post_edit_diagnostics(
            &file,
            &Config::default(),
            &[(key.clone(), version)],
            &pre,
            Duration::from_millis(450),
        );
        assert_eq!(
            outcome.pending_servers,
            [key],
            "old publishes and a late close are not proof for the reopened file: {outcome:?}"
        );
    }
}

/// The late report for the document that a link took the place of names the
/// link, and so the file behind it. It is no answer about that file.
#[cfg(unix)]
#[test]
fn a_late_report_for_the_previous_document_does_not_certify_the_linked_file() {
    let (_tmp, mut manager, key, file) = versionless_push_fixture();
    let target = file.parent().unwrap().join("9c1d");
    std::fs::rename(&file, &target).unwrap();
    std::os::unix::fs::symlink(&target, &file).unwrap();
    let path = super::DocumentPath::new(&file, &Config::default()).unwrap();
    assert_eq!(path.canonical, target);
    manager
        .open_selected_document_for_servers(&path, std::slice::from_ref(&key))
        .unwrap();
    assert!(!manager.documents[&key].is_open(&file));

    let document = manager.documents[&key].entry(&target).unwrap();
    let version = document.version;
    let order = document.sync_order.unwrap() + 1;
    let pre = manager.snapshot_pre_edit_state(&target);
    ordered_versionless_publish(&manager, &key, &file, order, json!([]));
    let outcome = manager.wait_for_post_edit_diagnostics(
        &target,
        &Config::default(),
        &[(key.clone(), version)],
        &pre,
        Duration::from_millis(450),
    );
    assert_eq!(outcome.pending_servers, [key], "{outcome:?}");
}

#[test]
fn review4_probe_server_publishing_once_on_did_open_stays_unknown() {
    let wire = tempfile::tempdir().unwrap();
    let log = wire.path().join("barriers.log");
    let (_tmp, mut manager, key, file) = versionless_push_fixture_with_env(
        "error",
        &[
            ("AFT_FAKE_LSP_PULL_FROM_CONTENT", "0"),
            ("AFT_FAKE_LSP_REOPEN_BARRIER_LOG", log.to_str().unwrap()),
        ],
    );
    manager.retire_removed_document(&file);
    assert!(!manager.documents[&key].is_open(&file));
    // The fake handles messages in order. A hover reply guarantees that the
    // reader has seen every response the server sent before reopening.
    manager
        .clients
        .get_mut(&key)
        .unwrap()
        .send_request::<lsp_types::request::HoverRequest>(idle_hover_params(&file))
        .unwrap();
    let pre = manager.snapshot_pre_edit_state(&file);
    manager
        .open_document_for_servers(&file, std::slice::from_ref(&key))
        .unwrap();
    let version = manager.documents[&key].version(&file).unwrap();
    let outcome = manager.wait_for_post_edit_diagnostics(
        &file,
        &Config::default(),
        &[(key.clone(), version)],
        &pre,
        Duration::from_secs(2),
    );
    assert!(
        outcome.complete() && outcome.diagnostics.is_empty(),
        "the only didOpen report must count: {outcome:?}"
    );
    assert_eq!(
        std::fs::read_to_string(log).unwrap(),
        "0\n",
        "only the close-time barrier should be sent"
    );
}

#[test]
fn review4_probe_held_ordinary_request_replaces_the_barrier() {
    let (_tmp, mut manager, key, file) =
        versionless_push_fixture_with_env("publish", &[("AFT_FAKE_LSP_HOLD_HOVER", "1")]);
    reopen_versionless_fixture_document(&mut manager, &key, &file);
    let version = manager.documents[&key].version(&file).unwrap();
    let pre = manager.snapshot_pre_edit_state(&file);
    let _held = manager
        .clients
        .get_mut(&key)
        .unwrap()
        .start_request::<lsp_types::request::HoverRequest>(idle_hover_params(&file))
        .unwrap();
    assert!(manager.clients[&key].has_pending_requests());
    let outcome = manager.wait_for_post_edit_diagnostics(
        &file,
        &Config::default(),
        &[(key.clone(), version)],
        &pre,
        Duration::from_secs(2),
    );
    assert!(
        outcome.complete() && outcome.diagnostics.is_empty(),
        "the held hover must not prevent the cheap barrier: {outcome:?}"
    );
}

#[test]
fn pull_capable_reopens_do_not_send_a_versionless_barrier() {
    let tmp = tempfile::tempdir().unwrap();
    let root = canonicalize_for_lsp(tmp.path()).unwrap();
    let file = root.join("main.go");
    let log = root.join("barriers.log");
    std::fs::write(&file, "package main\n").unwrap();
    let key = ServerKey {
        kind: ServerKind::Go,
        root,
    };
    let mut manager = LspManager::new();
    let client = lifecycle_fake_client_with_env(
        &manager,
        &key,
        [
            ("AFT_FAKE_LSP_PULL", "1"),
            ("AFT_FAKE_LSP_REOPEN_BARRIER_LOG", log.to_str().unwrap()),
        ],
    );
    manager.clients.insert(key.clone(), client);
    manager
        .open_document_for_servers(&file, std::slice::from_ref(&key))
        .unwrap();
    assert!(manager.server_supports_pull_for_file(&key, &file));
    reopen_versionless_fixture_document(&mut manager, &key, &file);
    manager.ensure_document_reopen_barrier(&key, &file);
    // The hover follows both synchronization points through the same writer.
    manager
        .clients
        .get_mut(&key)
        .unwrap()
        .send_request::<lsp_types::request::HoverRequest>(idle_hover_params(&file))
        .unwrap();
    assert!(
        !log.exists(),
        "a pull server should not receive aft/syncBarrier: {:?}",
        std::fs::read_to_string(log)
    );
}

#[test]
fn reopened_versionless_file_accepts_first_empty_report_after_method_not_found() {
    let (_tmp, mut manager, key, file) = versionless_push_fixture_with_reopen_mode("publish");
    reopen_versionless_fixture_document(&mut manager, &key, &file);
    let version = manager.documents[&key].version(&file).unwrap();
    let pre = manager.snapshot_pre_edit_state(&file);
    let proof = Arc::clone(manager.documents[&key].reopen_barrier(&file).unwrap().1);
    let outcome = manager.wait_for_post_edit_diagnostics(
        &file,
        &Config::default(),
        &[(key.clone(), version)],
        &pre,
        Duration::from_secs(3),
    );
    assert!(
        proof.load(std::sync::atomic::Ordering::Acquire) > 0,
        "MethodNotFound still acknowledges the post-open request"
    );
    assert!(
        outcome.complete() && outcome.diagnostics.is_empty(),
        "{outcome:?}"
    );
    assert!(manager.documents[&key].reopen_barrier(&file).is_none());
}

#[test]
fn reopened_versionless_file_uses_response_to_existing_request() {
    let (_tmp, mut manager, key, file) = versionless_push_fixture();
    reopen_versionless_fixture_document(&mut manager, &key, &file);
    let document = manager.documents[&key].entry(&file).unwrap();
    let version = document.version;
    let proof = Arc::clone(manager.documents[&key].reopen_barrier(&file).unwrap().1);
    manager
        .clients
        .get_mut(&key)
        .unwrap()
        .send_request::<lsp_types::request::HoverRequest>(idle_hover_params(&file))
        .unwrap();
    let response_order = proof.load(std::sync::atomic::Ordering::Acquire);
    assert!(
        response_order > 0,
        "a regular post-open response should disarm the fence"
    );
    ordered_versionless_publish(
        &manager,
        &key,
        &file,
        response_order - 1,
        new_closed_diagnostics(),
    );
    manager.drain_events();
    assert!(manager
        .diagnostics
        .report_for_server_file(&key, &file)
        .is_none());

    ordered_versionless_publish(
        &manager,
        &key,
        &file,
        response_order + 1,
        new_closed_diagnostics(),
    );
    manager.drain_events();
    let entry = manager
        .diagnostics
        .report_for_server_file(&key, &file)
        .expect("a publication after the acknowledged request can be considered for settling");
    assert_eq!(entry.version, Some(version));
    assert_eq!(entry.diagnostics.len(), 1);
    assert!(manager.push_settles_at(&key, &file).is_some());
}

#[test]
fn silent_reopen_barrier_cannot_certify_any_versionless_report() {
    let (_tmp, mut manager, key, file) = versionless_push_fixture();
    reopen_versionless_fixture_document(&mut manager, &key, &file);
    let document = manager.documents[&key].entry(&file).unwrap();
    let (version, order) = (document.version, document.sync_order.unwrap());
    let proof = Arc::clone(manager.documents[&key].reopen_barrier(&file).unwrap().1);
    let pre = manager.snapshot_pre_edit_state(&file);
    manager.ensure_document_reopen_barrier(&key, &file);
    assert!(manager.clients[&key].has_pending_requests());
    ordered_versionless_publish(&manager, &key, &file, order + 100, json!([]));
    ordered_versionless_publish(&manager, &key, &file, order + 101, new_closed_diagnostics());
    let outcome = manager.wait_for_post_edit_diagnostics(
        &file,
        &Config::default(),
        &[(key.clone(), version)],
        &pre,
        Duration::from_millis(450),
    );
    assert_eq!(outcome.pending_servers, [key.clone()]);
    assert_eq!(proof.load(std::sync::atomic::Ordering::Acquire), 0);
    assert!(!manager.has_authoritative_report_for_file(&file));
}

#[test]
fn late_versionless_close_cannot_certify_recreated_document() {
    let (_tmp, mut manager, key, file) = versionless_push_fixture();
    std::fs::remove_file(&file).unwrap();
    let text = "const n = 2;\n";
    std::fs::write(&file, text).unwrap();
    reopen_versionless_fixture_document(&mut manager, &key, &file);
    let entry = manager.documents[&key].entry(&file).unwrap();
    let version = entry.version;
    let order = entry.sync_order.unwrap() + 1;
    let pre = manager.snapshot_pre_edit_state(&file);
    ordered_versionless_publish(&manager, &key, &file, order, json!([]));
    let after_close = manager.wait_for_post_edit_diagnostics(
        &file,
        &Config::default(),
        &[(key.clone(), version)],
        &pre,
        Duration::from_millis(450),
    );
    assert_eq!(
        after_close.pending_servers,
        [key.clone()],
        "the close cannot prove that the replacement was analyzed"
    );
    queue_scoped_publish(&manager, &key, &file, Some(version), json!([]));
    manager.drain_events();
    assert!(manager.has_authoritative_report_for_file(&file));
}

#[test]
fn scoped_publish_teaches_close_reply_support_before_new_diagnostics() {
    let (_tmp, mut manager, key, file) = scoped_publish_fixture();
    let mut lease = manager.scoped_report_lease();
    manager.reserve_scoped_reports_for_file(&mut lease, &file, std::slice::from_ref(&key), 1);
    manager.note_inspect_closed_document(&key, &file);
    queue_scoped_publish(&manager, &key, &file, None, serde_json::json!([]));
    queue_scoped_publish(&manager, &key, &file, None, new_closed_diagnostics());
    manager.drain_events();

    assert!(
        manager.close_answering_servers.contains(&key),
        "later diagnostics must not hide an earlier close reply"
    );
    assert!(!manager.inspect_closed_documents.contains_key(&(key, file)));
}

fn new_closed_diagnostics() -> serde_json::Value {
    serde_json::json!([{
        "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}},
        "message": "new diagnostics after close",
    }])
}

#[test]
fn scoped_publish_ends_the_closed_exception_before_a_later_empty_report() {
    let (_tmp, mut manager, key, file) = scoped_publish_fixture();
    let mut lease = manager.scoped_report_lease();
    manager.reserve_scoped_reports_for_file(&mut lease, &file, std::slice::from_ref(&key), 1);
    manager.note_inspect_closed_document(&key, &file);
    queue_scoped_publish(&manager, &key, &file, None, new_closed_diagnostics());
    queue_scoped_publish(&manager, &key, &file, None, serde_json::json!([]));
    manager.drain_events();

    assert!(
        !manager.close_answering_servers.contains(&key),
        "the later empty publish is a live report, not an answer to the earlier close"
    );
    assert!(!manager.inspect_closed_documents.contains_key(&(key, file)));
}

#[test]
fn review_gpt5_event_overflow_preserves_response_and_exit() {
    let tmp = tempfile::tempdir().unwrap();
    let root = canonicalize_for_lsp(tmp.path()).unwrap();
    let file = root.join("index.ts");
    std::fs::write(&file, "export const n = 1;\n").unwrap();
    let key = ServerKey {
        kind: ServerKind::Biome,
        root,
    };
    let mut manager = LspManager::new();
    let mut client =
        lifecycle_fake_client_with_env(&manager, &key, [("AFT_FAKE_LSP_HOVER_EVENT_BURST", "129")]);
    manager
        .diagnostics
        .publish(key.clone(), file.clone(), Vec::new());
    client
        .send_request::<lsp_types::request::HoverRequest>(idle_hover_params(&file))
        .unwrap();
    assert!(
        manager.event_rx.len() <= EVENT_CAP,
        "retained {} ordinary events",
        manager.event_rx.len()
    );
    let instance = client.instance;
    manager.clients.insert(key.clone(), client);
    let drained = manager.drain_events_bounded(1);
    assert!(drained.diagnostics_changed);
    assert!(!manager
        .diagnostics
        .has_fresh_report_for_server_file(&key, &file));
    manager
        .clients
        .get_mut(&key)
        .unwrap()
        .send_request::<lsp_types::request::HoverRequest>(idle_hover_params(&file))
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while !manager.event_tx.exit_pending_for_test(instance) {
        manager.ingress_rx.recv_deadline(deadline).unwrap();
    }
    assert_eq!(manager.event_rx.len(), EVENT_CAP);
    let drained = manager.drain_events();
    assert!(drained
        .events
        .iter()
        .any(|event| matches!(event, LspEvent::ServerExited { .. })));
    assert!(!manager.clients.contains_key(&key));
}

#[test]
fn event_overflow_does_not_strand_analysis_progress() {
    let (_tmp, mut manager, key) = progress_overflow_client(ServerKind::Python);
    let file = key.root.join("main.py");
    std::fs::write(&file, "n = 1\n").unwrap();
    manager.sync_document_version_for_test(&key, &file, 1);

    send_work_done(&manager, &key, 1, "analysis", "begin");
    publish_for_progress(&manager, &key, 2, &file);
    manager.drain_events();
    assert!(manager.clients[&key].analysis_progress_running());
    assert!(manager.diagnostics.entries_for_file(&file)[0].1.provisional);
    let before_end = manager.diagnostics.current_epoch();

    let end = fill_progress_queue(&manager, &key, 3);
    send_work_done(&manager, &key, end, "analysis", "end");
    manager.drain_events();
    assert!(
        !manager.clients[&key].analysis_progress_running(),
        "analysis finished while the ordinary queue was full"
    );
    assert!(manager.clients[&key].analysis_progress_covered_by_end(before_end));
    assert!(!manager.diagnostics.has_report_for_server_file(&key, &file));

    publish_for_progress(&manager, &key, end + 1, &file);
    manager.drain_events();
    assert!(
        manager.diagnostics.entries_for_file(&file)[0].1.provisional,
        "a report received after the recovered END cannot borrow its authority"
    );

    send_work_done(&manager, &key, end + 2, "next", "begin");
    publish_for_progress(&manager, &key, end + 3, &file);
    send_work_done(&manager, &key, end + 4, "next", "end");
    manager.drain_events();
    assert!(!manager.diagnostics.entries_for_file(&file)[0].1.provisional);
    assert!(manager.has_authoritative_report_for_server(&key));
}

#[test]
fn event_overflow_retains_queued_begin_and_create() {
    let (_tmp, mut manager, key) = progress_overflow_client(ServerKind::Python);
    let file = key.root.join("main.py");
    std::fs::write(&file, "n = 1\n").unwrap();
    manager.sync_document_version_for_test(&key, &file, 1);
    send_work_done(&manager, &key, 1, "active", "begin");
    send_work_done(&manager, &key, 2, "announced", "create");
    let dropped = fill_progress_queue(&manager, &key, 3);
    send_work_done(&manager, &key, dropped, "active", "report");
    manager.drain_events();
    assert!(manager.clients[&key].analysis_progress_running());

    publish_for_progress(&manager, &key, dropped + 1, &file);
    send_work_done(&manager, &key, dropped + 2, "announced", "begin");
    send_work_done(&manager, &key, dropped + 3, "announced", "end");
    manager.drain_events();
    assert!(
        manager.diagnostics.entries_for_file(&file)[0].1.provisional,
        "the active token still has no END"
    );

    send_work_done(&manager, &key, dropped + 4, "pending", "create");
    let dropped = fill_progress_queue(&manager, &key, dropped + 5);
    send_work_done(&manager, &key, dropped, "active", "end");
    manager.drain_events();

    send_work_done(&manager, &key, dropped + 1, "another", "begin");
    publish_for_progress(&manager, &key, dropped + 2, &file);
    send_work_done(&manager, &key, dropped + 3, "another", "end");
    manager.drain_events();
    assert!(
        manager.diagnostics.entries_for_file(&file)[0].1.provisional,
        "the queued create still promises another run"
    );

    send_work_done(&manager, &key, dropped + 4, "pending", "begin");
    send_work_done(&manager, &key, dropped + 5, "pending", "end");
    manager.drain_events();
    assert!(!manager.diagnostics.entries_for_file(&file)[0].1.provisional);
}

#[test]
fn analysis_progress_token_limit_retires_instance_without_certifying() {
    use crate::lsp::analysis_progress::ANALYSIS_TOKEN_LIMIT;

    let (_tmp, mut manager, key) = progress_overflow_client(ServerKind::Python);
    let file = key.root.join("main.py");
    std::fs::write(&file, "n = 1\n").unwrap();
    manager.sync_document_version_for_test(&key, &file, 1);
    publish_for_progress(&manager, &key, 1, &file);
    manager.drain_events();
    assert!(manager.has_authoritative_report_for_server(&key));

    let mut order = 2;
    for index in 0..=ANALYSIS_TOKEN_LIMIT {
        let token = index.to_string();
        send_work_done(&manager, &key, order, &token, "begin");
        send_work_done(&manager, &key, order + 1, &token, "end");
        order += 2;
    }
    manager.drain_events();
    assert!(
        manager.has_client(&key),
        "finished tokens do not occupy slots"
    );

    for index in 0..ANALYSIS_TOKEN_LIMIT {
        send_work_done(&manager, &key, order, &index.to_string(), "begin");
        order += 1;
    }
    manager.drain_events();
    assert!(manager.has_client(&key), "the limit itself is allowed");

    send_work_done(&manager, &key, order, "excess", "begin");
    publish_for_progress(&manager, &key, order + 1, &file);
    manager.drain_events();
    assert!(!manager.has_client(&key));
    assert!(!manager.has_authoritative_report_for_server(&key));
    assert!(!manager.diagnostics.has_report_for_server_file(&key, &file));
}

fn progress_overflow_client(kind: ServerKind) -> (tempfile::TempDir, LspManager, ServerKey) {
    progress_overflow_client_with_env(kind, &[])
}

fn progress_overflow_client_with_env(
    kind: ServerKind,
    env: &[(&str, &str)],
) -> (tempfile::TempDir, LspManager, ServerKey) {
    let tmp = tempfile::tempdir().unwrap();
    let key = ServerKey {
        kind,
        root: canonicalize_for_lsp(tmp.path()).unwrap(),
    };
    let mut manager = LspManager::new();
    let mut client = lifecycle_fake_client_with_env(&manager, &key, env.iter().copied());
    // Wait for the fake server's startup traffic before filling the queue.
    // Use definition because some callers need the server to hold a hover.
    let position = idle_hover_params(&key.root.join("main.py")).text_document_position_params;
    client
        .send_request_with_timeout::<lsp_types::request::GotoDefinition>(
            lsp_types::GotoDefinitionParams {
                text_document_position_params: position,
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            },
            Duration::from_secs(30),
        )
        .expect("fake LSP did not finish its startup traffic");
    manager.clients.insert(key.clone(), client);
    manager.drain_events();
    (tmp, manager, key)
}

use super::idle_fixture::{fill_progress_queue, send_progress_fixture_event, send_work_done};
fn publish_for_progress(manager: &LspManager, key: &ServerKey, order: u64, file: &Path) {
    send_progress_fixture_event(
        manager,
        key,
        order,
        LspEvent::Notification {
            server_kind: key.kind.clone(),
            root: key.root.clone(),
            method: "textDocument/publishDiagnostics".into(),
            params: Some(
                json!({"uri": uri_for_path(file).unwrap(), "version": 1, "diagnostics": []}),
            ),
        },
    );
}

fn send_rust_status(
    manager: &LspManager,
    key: &ServerKey,
    order: u64,
    health: &str,
    quiescent: bool,
) {
    send_progress_fixture_event(
        manager,
        key,
        order,
        LspEvent::Notification {
            server_kind: ServerKind::Rust,
            root: key.root.clone(),
            method: "experimental/serverStatus".into(),
            params: Some(json!({"health": health, "quiescent": quiescent})),
        },
    );
}

#[test]
fn rust_server_status_overflow_does_not_strand_startup_quiescence() {
    let tmp = tempfile::tempdir().unwrap();
    let key = ServerKey {
        kind: ServerKind::Rust,
        root: canonicalize_for_lsp(tmp.path()).unwrap(),
    };
    let mut manager = LspManager::new();
    let client = lifecycle_fake_client_with_env(
        &manager,
        &key,
        [("AFT_FAKE_LSP_SERVER_STATUS", "disabled")],
    );
    manager.clients.insert(key.clone(), client);
    let file = key.root.join("main.rs");
    std::fs::write(&file, "fn main() {}\n").unwrap();
    manager.sync_document_version_for_test(&key, &file, 1);

    let dropped = fill_progress_queue(&manager, &key, 1);
    send_work_done(&manager, &key, dropped, "Indexing", "end");
    manager.drain_events();
    assert!(!manager.producer_has_settled(&key), "no status arrived");

    let dropped = fill_progress_queue(&manager, &key, dropped + 1);
    send_rust_status(&manager, &key, dropped, "error", true);
    send_rust_status(&manager, &key, dropped + 1, "ok", true);
    manager.drain_events();

    assert!(manager.event_rx.is_empty());
    assert!(manager.has_client(&key));
    assert_eq!(manager.producer_failure(&key), None);
    assert!(
        manager.producer_has_settled(&key),
        "the latest status said the analyzer is quiescent even though the inbox was full"
    );
    publish_for_progress(&manager, &key, dropped + 2, &file);
    manager.drain_events();
    assert!(!manager.diagnostics.entries_for_file(&file)[0].1.provisional);

    send_rust_status(&manager, &key, dropped + 3, "ok", true);
    manager.drain_events();
    manager
        .clients
        .get_mut(&key)
        .unwrap()
        .begin_rust_workspace_reload(std::time::SystemTime::now());
    let dropped = fill_progress_queue(&manager, &key, dropped + 4);
    send_work_done(&manager, &key, dropped, "Indexing", "end");
    manager.drain_events();
    assert!(
        !manager.producer_has_settled(&key),
        "overflow must not replay the status already applied to the old workspace load"
    );

    send_rust_status(&manager, &key, dropped + 1, "ok", true);
    let dropped = fill_progress_queue(&manager, &key, dropped + 2);
    send_rust_status(&manager, &key, dropped, "error", true);
    manager.drain_events();
    assert!(
        manager.producer_failure(&key).is_some(),
        "the newer dropped error must win over the queued healthy status"
    );
}

#[test]
fn lsp_inbox_overflow_requeues_diagnostic_pulls_for_open_files() {
    let tmp = tempfile::tempdir().unwrap();
    let key = ServerKey {
        kind: ServerKind::Python,
        root: canonicalize_for_lsp(tmp.path()).unwrap(),
    };
    let file = key.root.join("main.py");
    std::fs::write(&file, "n = 1\n").unwrap();
    let owner = Arc::new(parking_lot::Mutex::new(LspManager::new()));
    let mut manager = owner.lock();
    let client = lifecycle_fake_client_with_env(
        &manager,
        &key,
        [
            ("AFT_FAKE_LSP_PULL", "1"),
            ("AFT_FAKE_LSP_NO_WATCHED_FILES", "1"),
        ],
    );
    assert!(client.uses_document_pull(Some(&file)));
    manager.clients.insert(key.clone(), client);
    manager.sync_document_version_for_test(&key, &file, 1);
    manager.drain_events();
    manager.background_pull_owner = Arc::downgrade(&owner);
    manager.background_pull_pauses = 1;
    assert!(manager.background_pull_pending.is_empty());

    let dropped = fill_progress_queue(&manager, &key, 100);
    send_progress_fixture_event(
        &manager,
        &key,
        dropped,
        LspEvent::ServerRequest {
            server_kind: key.kind.clone(),
            root: key.root.clone(),
            id: crate::lsp::jsonrpc::RequestId::Int(1),
            method: "workspace/diagnostic/refresh".into(),
            params: None,
        },
    );
    manager.drain_events();
    assert!(manager.background_pull_pending.contains(&(key, file)));
}

#[test]
fn failed_overflow_resync_does_not_prevent_a_healthy_file_pull() {
    let tmp = tempfile::tempdir().unwrap();
    let root = canonicalize_for_lsp(tmp.path()).unwrap();
    let file = root.join("main.ts");
    std::fs::write(&file, "export const value = 1;").unwrap();
    std::fs::write(root.join("tsconfig.json"), "{}").unwrap();
    std::fs::write(root.join("biome.json"), "{}").unwrap();
    let config = Config {
        project_root: Some(root.clone()),
        ..Config::default()
    };
    let push = ServerKey {
        kind: ServerKind::TypeScript(None),
        root: root.clone(),
    };
    let pull = ServerKey {
        kind: ServerKind::Biome,
        root,
    };
    let manager = parking_lot::Mutex::new(LspManager::new());
    {
        let mut manager = manager.lock();
        let push_client = lifecycle_fake_client(&manager, &push);
        let pull_client =
            lifecycle_fake_client_with_env(&manager, &pull, [("AFT_FAKE_LSP_PULL", "1")]);
        manager.clients.insert(push.clone(), push_client);
        manager.clients.insert(pull.clone(), pull_client);
        manager
            .open_document_for_servers(&file, &[push.clone(), pull.clone()])
            .unwrap();
        assert!(!manager.server_supports_pull_for_file(&push, &file));
        assert!(manager.server_supports_pull_for_file(&pull, &file));
        manager
            .documents
            .get_mut(&push)
            .unwrap()
            .mark_for_analysis_resync(|_| true);
        reject_fixture_writes(manager.clients.get_mut(&push).unwrap(), &file);
    }
    let results =
        pull_file_diagnostics_with_cargo_check_unlocked(|| manager.lock(), &file, &config, None)
            .unwrap();
    assert_eq!(results.len(), 2);
    assert!(results.iter().any(|result| result.server_key == push
        && matches!(result.outcome, PullFileOutcome::RequestFailed { .. })));
    assert!(results.iter().any(|result| result.server_key == pull
        && matches!(result.outcome, PullFileOutcome::Full { .. })));
}

#[test]
fn diagnostic_authority_overflow_resyncs_unchanged_push_file_on_demand() {
    let (_tmp, mut manager, key) = progress_overflow_client(ServerKind::Biome);
    let file = key.root.join("main.ts");
    std::fs::write(&file, "export const n = 1;\n").unwrap();
    let keys = std::slice::from_ref(&key);
    assert!(!manager.clients[&key].uses_document_pull(Some(&file)));
    manager.open_document_for_servers(&file, keys).unwrap();
    let version = manager.documents[&key].version(&file).unwrap();

    let dropped = fill_progress_queue(&manager, &key, 100);
    publish_for_progress(&manager, &key, dropped, &file);
    manager.drain_events();
    assert_eq!(manager.documents[&key].version(&file), Some(version));

    manager.resync_drifted_document(&file, keys).unwrap();
    assert_eq!(manager.documents[&key].version(&file), Some(version + 1));
    manager.resync_drifted_document(&file, keys).unwrap();
    assert_eq!(manager.documents[&key].version(&file), Some(version + 1));
}

#[test]
fn flycheck_overflow_leaves_no_running_or_completed_check_and_rearms() {
    let tmp = tempfile::tempdir().unwrap();
    let key = ServerKey {
        kind: ServerKind::Rust,
        root: canonicalize_for_lsp(tmp.path()).unwrap(),
    };
    let log = key.root.join("checks.log");
    let mut manager = LspManager::new();
    let mut client = lifecycle_fake_client_with_env(
        &manager,
        &key,
        [
            ("AFT_FAKE_LSP_CHECK_ON_SAVE", "1"),
            ("AFT_FAKE_LSP_CHECK_DROP", "load"),
            ("AFT_FAKE_LSP_CHECK_LOG", log.to_str().unwrap()),
        ],
    );
    client.set_rust_analyzer_quiescent(true);
    let instance = client.instance;
    manager.clients.insert(key.clone(), client);
    let progress = |kind: &str| ReceivedLspEvent {
        event: LspEvent::Notification {
            server_kind: ServerKind::Rust,
            root: key.root.clone(),
            method: "$/progress".into(),
            params: Some(
                json!({"token": "rust-analyzer/flycheck/42", "value": {"kind": kind, "title": "cargo check", "message": "cancelled"}}),
            ),
        },
        instance: Some(instance),
        receive_order: None,
    };
    manager.event_tx.send(progress("begin")).unwrap();
    manager.drain_events();
    assert_eq!(manager.rust_check_state(&key), RustCheckState::Running);

    // The fake server's startup status can take the last slot while we fill
    // the queue. Use no receive order for filler so dropping it cannot make
    // real events from the server look older than the overflow.
    while manager.event_rx.len() < EVENT_CAP {
        manager.event_tx.send(progress("report")).unwrap();
    }
    manager.event_tx.send(progress("end")).unwrap();
    manager.drain_events();
    assert_eq!(
        manager.rust_check_state(&key),
        RustCheckState::Unreported,
        "inspect must not keep waiting for a flycheck run that lost its END"
    );
    assert!(!manager.rust_check_completed_current(&key));

    manager.event_tx.send(progress("end")).unwrap();
    let file = key.root.join("main.rs");
    std::fs::write(&file, "fn main() {}\n").unwrap();
    manager.sync_document_version_for_test(&key, &file, 1);
    publish_for_progress(&manager, &key, 1, &file);
    manager.drain_events();
    assert_eq!(manager.rust_check_state(&key), RustCheckState::Unreported);
    assert!(!manager.rust_check_completed_current(&key));
    assert!(!manager.has_authoritative_report_for_server(&key));

    manager.rearm_unreported_rust_check(&key);
    manager.rearm_unreported_rust_check(&key);
    assert_eq!(manager.rust_check_state(&key), RustCheckState::Running);
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut events_drained = 0;
    let mut events_accepted = 0;
    loop {
        let drained = manager.drain_events();
        events_drained += drained.processed;
        events_accepted += drained.events.len();
        if manager.rust_check_completed_current(&key) {
            break;
        }
        if Instant::now() >= deadline {
            let checks = std::fs::read_to_string(&log);
            let lines = checks
                .as_deref()
                .map(|text| text.lines().collect::<Vec<_>>());
            panic!(
                "the replacement check did not complete: rust_check_state={:?}, \
                 checks.log exists={}, checks.log lines={lines:?}, \
                 events drained={events_drained} ({events_accepted} accepted)",
                manager.rust_check_state(&key),
                log.exists(),
            );
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let checks = std::fs::read_to_string(log).unwrap();
    assert_eq!(checks.lines().filter(|line| *line == "run").count(), 1);
}

#[test]
fn dynamic_pull_survives_same_text_versioned_push_while_in_flight() {
    let tmp = tempfile::tempdir().unwrap();
    let root = canonicalize_for_lsp(tmp.path()).unwrap();
    let file = root.join("main.py");
    std::fs::write(&file, "n = 1\n").unwrap();
    let key = ServerKey {
        kind: ServerKind::Python,
        root,
    };
    let mut manager = LspManager::new();
    let mut client =
        lifecycle_fake_client_with_env(&manager, &key, [("AFT_FAKE_LSP_MULTIPLE_PULL", "1")]);
    client
        .send_request::<lsp_types::request::HoverRequest>(idle_hover_params(&file))
        .unwrap();
    manager.clients.insert(key.clone(), client);
    manager
        .open_document_for_servers(&file, std::slice::from_ref(&key))
        .unwrap();
    let pull = manager
        .begin_document_pull(&key, &file, Instant::now() + Duration::from_secs(5))
        .unwrap();
    assert!(matches!(&pull.state, DocumentPullState::Registered(_)));
    let version = manager.documents[&key].version(&file).unwrap();
    queue_scoped_publish(&manager, &key, &file, Some(version), json!([]));
    manager.drain_events();
    let outcome = manager.finish_document_pull(pull);
    assert!(
        matches!(outcome, PullFileOutcome::Full { .. }),
        "{outcome:?}"
    );
    let report = manager
        .diagnostics
        .report_for_server_file(&key, &file)
        .unwrap();
    assert_eq!(
        report
            .diagnostics
            .iter()
            .map(|item| item.message.as_str())
            .collect::<Vec<_>>(),
        ["lint", "types"]
    );
}

#[cfg(unix)] // Uses a provider registration hook that only Unix tests have.
#[test]
fn late_reply_from_a_replaced_provider_keeps_the_current_providers_report() {
    let tmp = tempfile::tempdir().unwrap();
    let root = canonicalize_for_lsp(tmp.path()).unwrap();
    let file = root.join("main.py");
    std::fs::write(&file, "n = 1\n").unwrap();
    let key = ServerKey {
        kind: ServerKind::Python,
        root,
    };
    let mut manager = LspManager::new();
    let mut client =
        lifecycle_fake_client_with_env(&manager, &key, [("AFT_FAKE_LSP_MULTIPLE_PULL", "1")]);
    client
        .send_request::<lsp_types::request::HoverRequest>(idle_hover_params(&file))
        .unwrap();
    manager.clients.insert(key.clone(), client);
    manager
        .open_document_for_servers(&file, std::slice::from_ref(&key))
        .unwrap();
    // The server's own registration events are not the subject here.
    manager.drain_events();
    let begin = |manager: &mut LspManager| {
        let pull = manager
            .begin_document_pull(&key, &file, Instant::now() + Duration::from_secs(5))
            .unwrap();
        assert!(matches!(&pull.state, DocumentPullState::Registered(_)));
        pull
    };
    // Pyright registers its provider again once it has read the project's
    // configuration, while requests made under the first one are in flight.
    let replace_provider = |manager: &mut LspManager| {
        manager
            .clients
            .get_mut(&key)
            .unwrap()
            .register_diagnostics_for_test(&json!({"registrations":[{
                "id":"types", "method":"textDocument/diagnostic",
                "registerOptions":{"identifier":"types"}
            }]}));
    };

    let before_replacement = begin(&mut manager);
    replace_provider(&mut manager);
    let current = begin(&mut manager);
    let outcome = manager.finish_document_pull(current);
    assert!(
        matches!(outcome, PullFileOutcome::Full { .. }),
        "{outcome:?}"
    );
    let outcome = manager.finish_document_pull(before_replacement);
    assert!(
        matches!(outcome, PullFileOutcome::RequestFailed { .. }),
        "{outcome:?}"
    );
    assert!(
        manager.has_authoritative_report_for_file(&file),
        "the replaced provider's reply withdrew the current provider's report"
    );

    // The stored report now belongs to a replaced provider as well, so a late
    // reply must still withdraw it.
    let before_second_replacement = begin(&mut manager);
    replace_provider(&mut manager);
    manager.finish_document_pull(before_second_replacement);
    assert!(!manager
        .diagnostics
        .has_fresh_report_for_server_file(&key, &file));
}

#[test]
fn review_opus9_pulls_all_matching_dynamic_providers_with_their_own_result_ids() {
    let tmp = tempfile::tempdir().unwrap();
    let root = canonicalize_for_lsp(tmp.path()).unwrap();
    let file = root.join("main.py");
    std::fs::write(&file, "n = 1\n").unwrap();
    let log = root.join("pull.log");
    let key = ServerKey {
        kind: ServerKind::Python,
        root,
    };
    let mut manager = LspManager::new();
    let mut client = lifecycle_fake_client_with_env(
        &manager,
        &key,
        [
            ("AFT_FAKE_LSP_MULTIPLE_PULL", "1"),
            ("AFT_FAKE_LSP_DYNAMIC_PULL_LOG", log.to_str().unwrap()),
        ],
    );
    client
        .send_request::<lsp_types::request::HoverRequest>(idle_hover_params(&file))
        .unwrap();
    manager.clients.insert(key.clone(), client);
    manager
        .open_document_for_servers(&file, std::slice::from_ref(&key))
        .unwrap();
    for _ in 0..2 {
        let pull = manager
            .begin_document_pull(&key, &file, Instant::now() + Duration::from_secs(5))
            .unwrap();
        manager.finish_document_pull(pull);
        let entries = manager.diagnostics.entries_for_file(&file);
        let messages = entries
            .into_iter()
            .flat_map(|(_, entry)| entry.diagnostics.iter().map(|item| item.message.as_str()))
            .collect::<Vec<_>>();
        assert_eq!(messages, ["lint", "types"]);
    }
    assert_eq!(
        std::fs::read_to_string(log)
            .unwrap()
            .lines()
            .collect::<Vec<_>>(),
        [
            "provider=lint previous=null",
            "provider=types previous=null",
            "provider=lint previous=\"lint-result\"",
            "provider=types previous=\"types-result\"",
        ]
    );
    std::fs::write(key.root.join("fail-lint"), "").unwrap();
    let pull = manager
        .begin_document_pull(&key, &file, Instant::now() + Duration::from_secs(5))
        .unwrap();
    assert!(matches!(
        manager.finish_document_pull(pull),
        PullFileOutcome::RequestFailed { .. }
    ));
    assert!(!manager
        .diagnostics
        .has_fresh_report_for_server_file(&key, &file));
}

#[test]
fn review_opus8_watched_overflow_invalidates_existing_reports() {
    use crate::lsp::pending_changes::PENDING_LSP_WATCHED_CAP;

    let tmp = tempfile::tempdir().unwrap();
    let root = canonicalize_for_lsp(tmp.path()).unwrap();
    let biome = ServerKey {
        kind: ServerKind::Biome,
        root: root.join("web"),
    };
    let rust = ServerKey {
        kind: ServerKind::Rust,
        root: root.join("rust"),
    };
    for key in [&biome, &rust] {
        std::fs::create_dir(&key.root).unwrap();
    }
    let biome_file = biome.root.join("index.ts");
    let rust_file = rust.root.join("lib.rs");
    std::fs::write(&biome_file, "export const n = 1;\n").unwrap();
    std::fs::write(&rust_file, "pub const N: usize = 1;\n").unwrap();
    std::fs::write(biome.root.join("biome.json"), "{}").unwrap();
    let mut manager = LspManager::new();
    let mut old_biome =
        lifecycle_fake_client_with_env(&manager, &biome, [("AFT_FAKE_LSP_HOLD_HOVER", "1")]);
    let old_biome_instance = old_biome.instance;
    let rust_client = lifecycle_fake_client(&manager, &rust);
    let rust_instance = rust_client.instance;
    let held = old_biome
        .start_request::<lsp_types::request::HoverRequest>(idle_hover_params(&biome_file))
        .unwrap();
    manager.clients.insert(biome.clone(), old_biome);
    manager.clients.insert(rust.clone(), rust_client);
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let event = manager.event_rx.recv_deadline(deadline).unwrap();
        if matches!(&event.event, LspEvent::Notification { method, .. } if method == "custom/hoverHeld")
        {
            break;
        }
        manager.handle_event(&event).ok();
    }
    manager
        .diagnostics
        .publish(biome.clone(), biome_file.clone(), Vec::new());
    manager
        .diagnostics
        .publish(rust.clone(), rust_file.clone(), Vec::new());
    let slot = manager.pending_change_slot();
    let events = |dropped: PathBuf| {
        (0..PENDING_LSP_WATCHED_CAP)
            .map(|index| {
                (
                    biome.root.join(format!("{index}.ts")),
                    FileChangeType::CREATED,
                )
            })
            .chain(std::iter::once((dropped, FileChangeType::CREATED)))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        slot.queue_watched_for_test(&events(biome.root.join("overflow.ts"))),
        PENDING_LSP_WATCHED_CAP
    );
    manager.deliver_pending_watched_backlog();
    assert!(!manager
        .diagnostics
        .has_fresh_report_for_server_file(&biome, &biome_file));
    assert!(manager
        .diagnostics
        .has_fresh_report_for_server_file(&rust, &rust_file));
    assert_eq!(manager.clients[&biome].instance, old_biome_instance);
    let client = manager.clients.get_mut(&biome).unwrap();
    assert!(matches!(
        client.start_request::<lsp_types::request::HoverRequest>(idle_hover_params(&biome_file)),
        Err(LspError::ServerNotReady(_))
    ));
    client
        .send_notification::<lsp_types::notification::DidChangeConfiguration>(
            lsp_types::DidChangeConfigurationParams {
                settings: json!({}),
            },
        )
        .unwrap();
    held.wait(Duration::from_secs(5)).unwrap();
    manager.deliver_pending_watched_backlog();
    assert!(!manager.clients.contains_key(&biome));

    manager.override_binary(
        ServerKind::Biome,
        crate::fake_lsp_test_helper::fake_server_binary(),
    );
    let config = Config {
        project_root: Some(root.clone()),
        ..Default::default()
    };
    let _ = settled_lsp(&mut manager, |manager| {
        manager.ensure_server_for_file(&biome_file, &config)
    });
    assert_ne!(manager.clients[&biome].instance, old_biome_instance);

    assert_eq!(
        slot.queue_watched_for_test(&events(root.join("unknown.ts"))),
        PENDING_LSP_WATCHED_CAP
    );
    manager.deliver_pending_watched_backlog();
    assert!(!manager
        .diagnostics
        .has_fresh_report_for_server_file(&rust, &rust_file));
    assert!(!manager.clients.contains_key(&biome));
    assert_eq!(manager.clients[&rust].instance, rust_instance);
    manager
        .clients
        .get_mut(&rust)
        .unwrap()
        .send_request::<lsp_types::request::HoverRequest>(idle_hover_params(&rust_file))
        .unwrap();
    let drained = manager.drain_events();
    assert_eq!(drained.events.iter().filter(|event| {
        matches!(event, LspEvent::Notification { method, .. } if method == "custom/reloadWorkspace")
    }).count(), 1);
}

fn reject_fixture_writes(client: &mut LspClient, file: &Path) {
    // Wait for the fake's hover reply before marking it unresponsive. Any
    // earlier notification received after the mark would clear it.
    client
        .send_request::<lsp_types::request::HoverRequest>(idle_hover_params(file))
        .unwrap();
    client.mark_unresponsive_if_silent(client.received_message_count());
}

#[test]
fn same_version_push_does_not_invalidate_completed_file_pull() {
    let tmp = tempfile::tempdir().unwrap();
    let root = canonicalize_for_lsp(tmp.path()).unwrap();
    let file = root.join("main.ts");
    std::fs::write(&file, "export const value = 1;").unwrap();
    let key = ServerKey {
        kind: ServerKind::Biome,
        root,
    };
    let mut lsp = LspManager::new();
    let client = lifecycle_fake_client_with_env(&lsp, &key, [("AFT_FAKE_LSP_PULL", "1")]);
    lsp.clients.insert(key.clone(), client);
    lsp.open_document_for_servers(&file, std::slice::from_ref(&key))
        .unwrap();
    let pull = lsp
        .begin_document_pull(&key, &file, Instant::now() + Duration::from_secs(3))
        .unwrap();
    let mut results = [PullFileResult {
        server_key: key.clone(),
        opened_for_pull: pull.opened_for_pull,
        watched_epoch: pull.watched_epoch,
        outcome: lsp.finish_document_pull(pull),
    }];
    assert!(matches!(results[0].outcome, PullFileOutcome::Full { .. }));
    queue_scoped_publish(
        &lsp,
        &key,
        &file,
        lsp.documents[&key].version(&file),
        new_closed_diagnostics(),
    );
    lsp.drain_events();
    assert!(lsp.report_content_hash(&key, &file).is_some());
    assert!(
        !lsp.diagnostics
            .report_for_server_file(&key, &file)
            .unwrap()
            .from_document_pull
    );
    lsp.revalidate_file_pulls(&file, &mut results);
    assert!(
        matches!(results[0].outcome, PullFileOutcome::Full { .. }),
        "{:?}",
        results[0]
    );
}

#[test]
fn rust_compiler_push_keeps_native_pull_provenance_on_the_union() {
    let tmp = tempfile::tempdir().unwrap();
    let root = canonicalize_for_lsp(tmp.path()).unwrap();
    let file = root.join("lib.rs");
    std::fs::write(&file, "pub fn f() {}\n").unwrap();
    let key = ServerKey {
        kind: ServerKind::Rust,
        root,
    };
    let mut lsp = LspManager::new();
    let mut client = lifecycle_fake_client_with_env(&lsp, &key, [("AFT_FAKE_LSP_PULL", "1")]);
    client.set_rust_analyzer_quiescent(true);
    lsp.clients.insert(key.clone(), client);
    lsp.open_document_for_servers(&file, std::slice::from_ref(&key))
        .unwrap();
    let pull = lsp
        .begin_document_pull(&key, &file, Instant::now() + Duration::from_secs(3))
        .unwrap();
    assert!(matches!(
        lsp.finish_document_pull(pull),
        PullFileOutcome::Full {
            diagnostic_count: 1
        }
    ));
    let diagnostics = lsp.server_file_diagnostics(&key, &file).unwrap();
    lsp.store_pull_push_union(&key, &file, diagnostics);
    queue_scoped_publish(
        &lsp,
        &key,
        &file,
        lsp.documents[&key].version(&file),
        new_closed_diagnostics(),
    );
    lsp.drain_events();
    let entry = lsp.diagnostics.report_for_server_file(&key, &file).unwrap();
    assert_eq!(entry.diagnostics.len(), 2);
    assert!(
        entry.from_document_pull,
        "the compiler push retains the native part of the current pull"
    );
}

#[test]
fn file_pull_revalidation_rejects_a_completed_report_after_its_client_detaches() {
    let tmp = tempfile::tempdir().unwrap();
    let root = canonicalize_for_lsp(tmp.path()).unwrap();
    let file = root.join("main.ts");
    std::fs::write(&file, "export const value = 1;").unwrap();
    let key = ServerKey {
        kind: ServerKind::Biome,
        root,
    };
    let mut manager = LspManager::new();
    let client = lifecycle_fake_client_with_env(&manager, &key, [("AFT_FAKE_LSP_PULL", "1")]);
    manager.clients.insert(key.clone(), client);
    manager
        .open_document_for_servers(&file, std::slice::from_ref(&key))
        .unwrap();
    let pull = manager
        .begin_document_pull(&key, &file, Instant::now() + Duration::from_secs(3))
        .unwrap();
    let mut results = [PullFileResult {
        server_key: key.clone(),
        opened_for_pull: pull.opened_for_pull,
        watched_epoch: pull.watched_epoch,
        outcome: manager.finish_document_pull(pull),
    }];
    manager.revalidate_file_pulls(&file, &mut results);
    assert!(matches!(results[0].outcome, PullFileOutcome::Full { .. }));
    let client = manager.detach_idle_client(&key);
    manager.revalidate_file_pulls(&file, &mut results);
    assert!(matches!(
        results[0].outcome,
        PullFileOutcome::RequestFailed { .. }
    ));
    drop(client);
}

#[test]
fn rejected_delete_close_immediately_fails_an_unrelated_pending_pull() {
    let tmp = tempfile::tempdir().unwrap();
    let root = canonicalize_for_lsp(tmp.path()).unwrap();
    let removed = root.join("removed.ts");
    let live = root.join("live.ts");
    for file in [&removed, &live] {
        std::fs::write(file, "export const value = 1;").unwrap();
    }
    let key = ServerKey {
        kind: ServerKind::Biome,
        root,
    };
    let mut manager = LspManager::new();
    let client = lifecycle_fake_client_with_env(
        &manager,
        &key,
        [
            ("AFT_FAKE_LSP_PULL", "1"),
            ("AFT_FAKE_LSP_PULL_DELAY_MS", "60000"),
        ],
    );
    manager.clients.insert(key.clone(), client);
    for file in [&removed, &live] {
        manager
            .open_document_for_servers(file, std::slice::from_ref(&key))
            .unwrap();
    }
    // The hover reply follows the fake's startup and didOpen notifications.
    // Read it before the held pull so no late notification clears the silence mark.
    manager
        .clients
        .get_mut(&key)
        .unwrap()
        .send_request::<lsp_types::request::HoverRequest>(idle_hover_params(&live))
        .unwrap();
    let pull = manager
        .begin_document_pull(&key, &live, Instant::now() + Duration::from_secs(3))
        .unwrap();
    let DocumentPullState::InFlight { request, .. } = pull.state else {
        panic!("the fake client should have a pending pull");
    };
    let client = &manager.clients[&key];
    client.mark_unresponsive_if_silent(client.received_message_count());
    std::fs::remove_file(&removed).unwrap();
    manager.clear_diagnostics_for_file(&removed);
    assert!(!manager.clients.contains_key(&key));
    assert!(
        matches!(
            request.wait(Duration::ZERO),
            Err(LspError::ServerNotReady(_))
        ),
        "a retired client must disconnect its request channels even before process shutdown"
    );
}

#[test]
fn scoped_close_rejected_before_queue_keeps_the_open_document() {
    let tmp = tempfile::tempdir().unwrap();
    let root = canonicalize_for_lsp(tmp.path()).unwrap();
    let file = root.join("index.ts");
    std::fs::write(&file, "export const n = 1;\n").unwrap();
    let key = ServerKey {
        kind: ServerKind::Biome,
        root,
    };
    let mut manager = LspManager::new();
    let client = lifecycle_fake_client(&manager, &key);
    manager.clients.insert(key.clone(), client);
    let keys = std::slice::from_ref(&key);
    assert_eq!(
        manager.open_document_for_servers(&file, keys).unwrap(),
        keys
    );
    manager
        .diagnostics
        .publish(key.clone(), file.clone(), Vec::new());
    reject_fixture_writes(manager.clients.get_mut(&key).unwrap(), &file);

    assert!(matches!(
        manager.close_inspect_documents(&file, keys),
        Err(LspError::ServerNotReady(_))
    ));
    assert!(manager.documents[&key].is_open(&file));
    assert!(manager
        .open_document_for_servers(&file, keys)
        .unwrap()
        .is_empty());
    assert!(manager.diagnostics.has_report_for_server_file(&key, &file));
}

#[test]
fn failed_first_server_does_not_leave_later_server_on_pre_edit_content() {
    let tmp = tempfile::tempdir().unwrap();
    let root = canonicalize_for_lsp(tmp.path()).unwrap();
    let file = root.join("index.ts");
    std::fs::write(&file, "export const n = 1;\n").unwrap();
    let first = ServerKey {
        kind: ServerKind::TypeScript(None),
        root: root.clone(),
    };
    let second = ServerKey {
        kind: ServerKind::Biome,
        root,
    };
    let keys = vec![first.clone(), second.clone()];
    let mut manager = LspManager::new();
    for key in &keys {
        let client = lifecycle_fake_client(&manager, key);
        manager.clients.insert(key.clone(), client);
    }
    assert_eq!(
        manager.open_document_for_servers(&file, &keys).unwrap(),
        keys
    );
    manager
        .diagnostics
        .publish(second.clone(), file.clone(), Vec::new());
    assert!(manager
        .diagnostics
        .has_fresh_report_for_server_file(&second, &file));
    let old_version = manager.documents[&second].version(&file).unwrap();
    reject_fixture_writes(manager.clients.get_mut(&first).unwrap(), &file);
    let edited = "export const n = 2;\n";
    std::fs::write(&file, edited).unwrap();

    assert!(matches!(
        manager.notify_file_changed_for_server_keys(file.clone(), edited, keys),
        Err(LspError::ServerNotReady(_))
    ));
    assert_eq!(
        manager.documents[&second].version(&file),
        Some(old_version + 1)
    );
    assert!(!manager
        .diagnostics
        .has_fresh_report_for_server_file(&second, &file));
}

#[test]
fn per_file_pulls_close_temporary_documents_at_each_open_version() {
    let tmp = tempfile::tempdir().unwrap();
    let root = canonicalize_for_lsp(tmp.path()).unwrap();
    let config = Config {
        project_root: Some(root.clone()),
        ..Config::default()
    };
    let key = key(&root);
    let manager = parking_lot::Mutex::new(LspManager::new());
    manager.lock().override_binary(
        ServerKind::Rust,
        crate::fake_lsp_test_helper::fake_server_binary(),
    );
    manager.lock().set_extra_env("AFT_FAKE_LSP_PULL", "1");
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = 'temporary-pulls'\nversion = '0.0.0'\n",
    )
    .unwrap();
    std::fs::create_dir(root.join("src")).unwrap();
    for (name, initial_version) in [("lib.rs", 1), ("other.rs", 2)] {
        let file = root.join("src").join(name);
        std::fs::write(&file, "pub fn f() {}\n").unwrap();
        let results = pull_file_diagnostics_unlocked_inner(
            || manager.lock(),
            &file,
            &config,
            None,
            false,
            false,
        )
        .unwrap();
        let mut manager = manager.lock();
        assert_eq!(results.len(), 1);
        assert!(matches!(results[0].outcome, PullFileOutcome::Full { .. }));
        assert_eq!(
            manager.documents[&key].version(&file),
            Some(initial_version)
        );
        manager.close_documents_opened_for_pulls(&file, &results);
        assert!(
            !manager.documents[&key].is_open(&file),
            "{name} stayed open"
        );
    }

    let file = root.join("src/edited.rs");
    std::fs::write(&file, "pub fn f() {}\n").unwrap();
    let pulls = manager
        .lock()
        .begin_file_pulls(&file, &config, None)
        .unwrap();
    let edited = "pub fn edited() {}\n";
    std::fs::write(&file, edited).unwrap();
    manager
        .lock()
        .notify_file_changed_for_server_keys(file.clone(), edited, vec![key.clone()])
        .unwrap();
    let replies = pulls
        .into_iter()
        .map(DocumentPull::wait)
        .collect::<Vec<_>>();
    let mut manager = manager.lock();
    let results = replies
        .into_iter()
        .map(|pull| PullFileResult {
            server_key: pull.key.clone(),
            opened_for_pull: pull.opened_for_pull,
            watched_epoch: pull.watched_epoch,
            outcome: manager.finish_document_pull(pull),
        })
        .collect::<Vec<_>>();
    manager.close_documents_opened_for_pulls(&file, &results);
    assert_eq!(manager.documents[&key].version(&file), Some(4));
}

#[test]
fn owned_pull_ingestion_reuses_diagnostic_and_result_id_allocations() {
    let tmp = tempfile::tempdir().unwrap();
    let key = key(tmp.path());
    let file = tmp.path().join("lib.rs");
    let report: lsp_types::FullDocumentDiagnosticReport = serde_json::from_value(json!({
        "resultId": "owned-result-id",
        "items": [{
            "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}},
            "message": "an owned diagnostic message", "source": "owned-source", "code": "owned-code"
        }]
    }))
    .unwrap();
    let allocations = [
        report.result_id.as_ref().unwrap().as_ptr(),
        report.items[0].message.as_ptr(),
        report.items[0].source.as_ref().unwrap().as_ptr(),
    ];
    let mut manager = LspManager::new();
    manager.ingest_document_report_kind(
        &key,
        &file,
        Some(1),
        None,
        true,
        lsp_types::DocumentDiagnosticReportKind::Full(report),
    );
    let entries = manager.diagnostics.entries_for_file(&file);
    let stored = &entries[0].1;
    // Each nonempty string must retain its allocation across the ownership
    // transfer. Cloning the report would allocate replacement strings while
    // the originals are still live, so this also measures the copies avoided.
    let retained = [
        stored.result_id.as_ref().unwrap().as_ptr(),
        stored.diagnostics[0].message.as_ptr(),
        stored.diagnostics[0].source.as_ref().unwrap().as_ptr(),
    ];
    assert_eq!(
        allocations, retained,
        "owned pull strings were unnecessarily cloned"
    );
}
