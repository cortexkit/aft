use super::*;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::{Mutex, MutexGuard};

pub struct IdleLspFixture {
    manager: Arc<Mutex<LspManager>>,
    pub config: Config,
    pub busy: PathBuf,
    pub idle: PathBuf,
    _tmp: tempfile::TempDir,
}

impl IdleLspFixture {
    pub fn with_manager(
        server_binary: impl FnOnce() -> PathBuf,
        manager_for_config: impl FnOnce(&Config) -> Arc<Mutex<LspManager>>,
    ) -> Self {
        let fixture = Self::with_manager_without_hover(server_binary, manager_for_config);
        fixture.hover(&fixture.busy);
        fixture
    }

    pub(crate) fn with_manager_without_hover(
        server_binary: impl FnOnce() -> PathBuf,
        manager_for_config: impl FnOnce(&Config) -> Arc<Mutex<LspManager>>,
    ) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let config = Config {
            project_root: Some(tmp.path().to_path_buf()),
            lsp_idle_minutes: 5,
            ..Config::default()
        };
        let manager = manager_for_config(&config);
        manager
            .lock()
            .override_binary(ServerKind::TypeScript(None), server_binary());
        manager
            .lock()
            .set_extra_env("AFT_FAKE_LSP_IGNORE_SHUTDOWN", "1");
        manager
            .lock()
            .set_extra_env("AFT_FAKE_LSP_REPORT_SHUTDOWN", "1");
        let busy = tmp.path().join("busy/index.ts");
        let idle = tmp.path().join("idle/index.ts");
        for (index, file) in [&busy, &idle].into_iter().enumerate() {
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file.parent().unwrap().join("tsconfig.json"), "{}").unwrap();
            // Distinct SDKs retain two clients even with a shared repository root.
            let sdk = file.parent().unwrap().join("node_modules/typescript");
            std::fs::create_dir_all(&sdk).unwrap();
            std::fs::write(
                sdk.join("package.json"),
                format!(r#"{{"version":"5.9.{index}"}}"#),
            )
            .unwrap();
            std::fs::write(file, "export const n = 1;\n").unwrap();
            assert_eq!(
                settled_lsp(&mut manager.lock(), |manager| {
                    manager.ensure_server_for_file(file, &config)
                })
                .len(),
                1
            );
            manager
                .lock()
                .client_for_file_mut(file, &config)
                .unwrap()
                .set_last_used_at_for_test(Instant::now() - Duration::from_secs(301));
        }
        Self {
            manager,
            config,
            busy,
            idle,
            _tmp: tmp,
        }
    }

    pub fn hover(&self, file: &Path) {
        let hover = self
            .lsp()
            .client_for_file_mut(file, &self.config)
            .unwrap()
            .send_request::<lsp_types::request::HoverRequest>(idle_hover_params(file))
            .unwrap();
        assert!(hover.is_some());
    }

    pub fn pid(&self, file: &Path) -> Option<u32> {
        self.lsp()
            .client_for_file(file, &self.config)
            .map(LspClient::child_pid)
    }

    pub fn assert_only_busy(&self) {
        assert!(
            self.pid(&self.busy).is_some(),
            "recently requested server must survive"
        );
        assert!(
            self.pid(&self.idle).is_none(),
            "idle package must be detached despite a busy root"
        );
    }

    pub(crate) fn lsp(&self) -> MutexGuard<'_, LspManager> {
        self.manager.lock()
    }
}

pub(crate) fn idle_hover_params(file: &Path) -> lsp_types::HoverParams {
    serde_json::from_value(json!({
        "textDocument": { "uri": url::Url::from_file_path(file).unwrap().as_str() },
        "position": { "line": 0, "character": 0 }
    }))
    .unwrap()
}

pub fn enqueue_maintenance_backlog_for_test(manager: &mut LspManager, root: &Path) -> impl Drop {
    let event = LspEvent::Notification {
        server_kind: ServerKind::Rust,
        root: root.to_path_buf(),
        method: "custom/pending".into(),
        params: None,
    };
    // One maintenance batch fits both queues, but a reader can also
    // leave a final exit in its priority slot when ingress is full.
    for _ in 0..EVENT_CAP {
        manager.enqueue_event_for_test(event.clone());
        manager
            .ready_startup_events
            .push_back(StartupEventDelivery {
                event: event.clone().into(),
                published: None,
            });
    }
    let instance = ServerInstanceId::next();
    let root = root.to_path_buf();
    let key = ServerKey {
        kind: ServerKind::Rust,
        root: root.clone(),
    };
    let lease = manager.event_tx.register(instance, key);
    manager
        .event_tx
        .send(ReceivedLspEvent {
            event: LspEvent::ServerExited {
                server_kind: ServerKind::Rust,
                root,
                pid: 0,
                reason: crate::lsp::client::ServerExitReason::Eof,
            },
            instance: Some(instance),
            receive_order: None,
        })
        .unwrap();
    assert!(manager.event_tx.exit_pending_for_test(instance));
    lease
}
/// Inject an unversioned push received after the file's last document sync.
/// Return the open document's version for comparison with the diagnostic report.
pub fn publish_after_document_sync_for_test(
    manager: &mut LspManager,
    key: &ServerKey,
    path: &Path,
    params: &serde_json::Value,
) -> Option<i32> {
    let document = manager.documents.get(key)?.entry(path)?;
    let version = document.version;
    let received_after_sync = document.sync_order? + 1;
    manager.handle_publish_diagnostics_ordered(
        key.kind.clone(),
        key.root.clone(),
        params,
        Some(received_after_sync),
    );
    Some(version)
}

#[cfg(any(test, unix))]
pub(super) fn lifecycle_fake_client_with_env<'a>(
    manager: &LspManager,
    key: &ServerKey,
    binary: &Path,
    env: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> LspClient {
    let env = [("AFT_FAKE_LSP_DISABLE_PUSH", "1")]
        .into_iter()
        .chain(env)
        .map(|(key, value)| (key.into(), value.into()))
        .collect();
    let mut client = LspClient::spawn_with_reclaim_root(
        key.kind.clone(),
        key.root.clone(),
        binary,
        &[],
        &env,
        LspEventSender::Managed {
            sender: manager.event_tx.clone(),
            instance: ServerInstanceId::next(),
        },
        manager.child_registry.clone(),
        None,
        false,
    )
    .unwrap();
    client.initialize(&key.root, None).unwrap();
    client
}

#[cfg(unix)]
pub const FLYCHECK_PUBLISH_SETTLE_FOR_TEST: Duration = FLYCHECK_PUBLISH_SETTLE;

#[cfg(any(test, unix))]
pub(super) fn fill_progress_queue(manager: &LspManager, key: &ServerKey, mut order: u64) -> u64 {
    while manager.event_rx.len() < EVENT_CAP {
        send_work_done(manager, key, order, "ignored", "report");
        order += 1;
    }
    assert_eq!(manager.event_rx.len(), EVENT_CAP);
    order
}

#[cfg(any(test, unix))]
pub(super) fn send_work_done(
    manager: &LspManager,
    key: &ServerKey,
    order: u64,
    token: &str,
    kind: &str,
) {
    let event = if kind == "create" {
        LspEvent::ServerRequest {
            server_kind: key.kind.clone(),
            root: key.root.clone(),
            id: crate::lsp::jsonrpc::RequestId::Int(1),
            method: "window/workDoneProgress/create".into(),
            params: Some(json!({"token": token})),
        }
    } else {
        LspEvent::Notification {
            server_kind: key.kind.clone(),
            root: key.root.clone(),
            method: "$/progress".into(),
            params: Some(json!({"token": token, "value": {"kind": kind, "title": "cargo check"}})),
        }
    };
    send_progress_fixture_event(manager, key, order, event);
}

#[cfg(any(test, unix))]
pub(super) fn send_progress_fixture_event(
    manager: &LspManager,
    key: &ServerKey,
    order: u64,
    event: LspEvent,
) {
    manager
        .event_tx
        .send(ReceivedLspEvent {
            event,
            instance: Some(manager.clients[key].instance),
            receive_order: Some(order),
        })
        .unwrap();
}

#[cfg(unix)]
pub fn drain_flycheck_end_for_maintenance_test(
    manager: &mut LspManager,
    root: &Path,
    storage: &Path,
    binary: &Path,
) -> (ServerKey, Instant) {
    use crate::lsp::completed_rust_check::{CompletedRustCheck, Runtime};

    let key = ServerKey {
        kind: ServerKind::Rust,
        root: canonicalize_for_lsp(root).unwrap(),
    };
    let mut client = lifecycle_fake_client_with_env(
        manager,
        &key,
        binary,
        // Without this the fake registers for watched files right after
        // initialization, and that request can arrive after the fixture's
        // last drain, leaving work the caller does not expect.
        [
            ("AFT_FAKE_LSP_SERVER_STATUS", "disabled"),
            ("AFT_FAKE_LSP_NO_WATCHED_FILES", "1"),
        ],
    );
    client.set_rust_analyzer_quiescent(true);
    let cache = CompletedRustCheck::new(
        &key.root,
        &key.root,
        storage,
        Runtime {
            binary: binary.to_path_buf(),
            args: Vec::new(),
            env: HashMap::new(),
            options: None,
            launch_env: None,
            sandbox: None,
            #[cfg(test)]
            validation_gate: None,
        },
    )
    .unwrap();
    #[cfg(all(not(test), feature = "test-support"))]
    let cache = {
        let mut cache = cache;
        cache.wait_for_persistence_for_test();
        cache
    };
    client.completed_rust_check = Some(cache);
    manager.clients.insert(key.clone(), client);
    let settle_at = finish_flycheck_for_maintenance_test(manager, &key, 1);
    (key, settle_at)
}

/// How many certifications the Rust server's completed-check cache has handed
/// to its worker. Zero after an overflow proves no ticket was requested for
/// the invalidated check, without racing the worker that would save it.
#[cfg(unix)]
pub fn rust_certifications_requested_for_maintenance_test(
    manager: &LspManager,
    key: &ServerKey,
) -> u64 {
    manager.clients[key]
        .completed_rust_check
        .as_ref()
        .map_or(0, |cache| cache.certifications_requested_for_test())
}

#[cfg(unix)]
pub fn finish_flycheck_for_maintenance_test(
    manager: &mut LspManager,
    key: &ServerKey,
    begin_order: u64,
) -> Instant {
    // Stamp BEGIN three seconds in the future, so the check counts as
    // starting after the Cargo inputs this test just wrote.
    manager.clients[key].receive_flycheck_begin_for_test(
        begin_order,
        std::time::SystemTime::now() + Duration::from_secs(3),
    );
    let token = "rust-analyzer/flycheck/0";
    send_work_done(manager, key, begin_order, token, "begin");
    send_work_done(manager, key, begin_order + 1, token, "end");
    manager.drain_events();
    // The overflow fixture injects orders ahead of the fake server's wire
    // counter. Finish the synthetic END's barrier without a lower-order
    // wire reply that the manager would have to discard.
    let client = manager.clients.get_mut(key).unwrap();
    client.complete_rust_check_barrier_for_test();
    let settle_at = client.rust_publish_settle_deadline().unwrap();
    // The fake emits custom/initialized after replying to initialize. The
    // reader can also have taken the handler for the wire barrier reply before
    // we discarded it. Wait for a later reply so both earlier messages have
    // passed through the reader before the final drain.
    let hover = client
        .send_request::<lsp_types::request::HoverRequest>(idle_hover_params(
            &key.root.join("lib.rs"),
        ))
        .unwrap();
    assert!(hover.is_some());
    manager.drain_events();
    settle_at
}

#[cfg(unix)]
pub fn overflow_flycheck_inbox_for_maintenance_test(
    manager: &mut LspManager,
    key: &ServerKey,
    file: &Path,
) -> u64 {
    send_progress_fixture_event(
        manager,
        key,
        3,
        LspEvent::Notification {
            server_kind: key.kind.clone(),
            root: key.root.clone(),
            method: "textDocument/publishDiagnostics".into(),
            params: Some(json!({
                "uri": uri_for_path(file).unwrap(),
                "diagnostics": [{"range": {"start": {"line": 0, "character": 0},
                    "end": {"line": 0, "character": 1}}, "severity": 1, "source": "rustc",
                    "message": "compiler report from the invalidated check"}]
            })),
        },
    );
    manager.drain_events();
    assert!(manager.clients[key]
        .completed_rust_check
        .as_ref()
        .unwrap()
        .report_rows_for_test(file)
        .is_some());
    let dropped = fill_progress_queue(manager, key, 4);
    send_work_done(manager, key, dropped, "discarded", "report");
    manager.drain_events();
    dropped + 1
}

pub fn unversioned_closed_push_masks_status_until_a_certified_pull<C>(
    make_context: impl FnOnce(PathBuf) -> C,
    lock: impl for<'a> Fn(&'a C) -> MutexGuard<'a, LspManager>,
    status: impl Fn(&C) -> (Option<usize>, Option<usize>, Option<&'static str>),
) {
    let dir = tempfile::tempdir().unwrap();
    let root = canonicalize_for_lsp(dir.path()).unwrap();
    let file = root.join("broken.go");
    let clean = root.join("clean.go");
    std::fs::write(&file, "package main\nvar n int = \"error\"\n").unwrap();
    std::fs::write(&clean, "package main\n").unwrap();
    let key = ServerKey {
        kind: ServerKind::Go,
        root: root.clone(),
    };
    let ctx = make_context(root);
    lock(&ctx).store_project_applicability(Default::default());
    let pull = |file: &Path, items: serde_json::Value, count| {
        let mut manager = lock(&ctx);
        let version = manager
            .documents
            .entry(key.clone())
            .or_default()
            .open(file.to_path_buf());
        let report =
            decode_document_diagnostic_report(json!({"kind":"full", "items":items})).unwrap();
        assert!(matches!(
            manager.ingest_document_report(&key, file, Some(version), None, report),
            PullFileOutcome::Full { diagnostic_count } if diagnostic_count == count
        ));
        manager
            .close_inspect_documents(file, std::slice::from_ref(&key))
            .unwrap();
        assert!(!manager.documents[&key].is_open(file));
    };
    let status = || status(&ctx);
    let error = json!([{
        "range": {"start":{"line":1,"character":12},"end":{"line":1,"character":19}},
        "severity": 1, "message": "type error"
    }]);
    // The clean row would keep the counts numeric if the unverified error
    // were merely omitted.
    pull(&clean, json!([]), 0);
    pull(&file, error.clone(), 1);
    assert_eq!(status(), (Some(1), Some(0), None));

    for message in ["first unverified error", "new unverified error"] {
        let mut manager = lock(&ctx);
        manager.handle_publish_diagnostics_ordered(
            key.kind.clone(),
            key.root.clone(),
            &json!({
                "uri": uri_for_path(&file).unwrap(), "diagnostics": [{
                    "range": {"start":{"line":1,"character":12},"end":{"line":1,"character":19}},
                    "severity": 1, "message": message
                }]
            }),
            None,
        );
        let entry = manager
            .diagnostics
            .report_for_server_file(&key, &file)
            .unwrap();
        assert!(entry.stale && entry.version.is_none());
        assert_eq!(entry.diagnostics[0].message, message);
        drop(manager);
        assert_eq!(status(), (None, None, Some("producer_reports_pending")));
        assert_eq!(
            status(),
            (None, None, Some("producer_reports_pending")),
            "cached counts"
        );
    }

    pull(&file, error, 1);
    assert_eq!(status(), (Some(1), Some(0), None));
}
