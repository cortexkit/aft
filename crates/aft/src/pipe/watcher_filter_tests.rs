use super::{dispatch_panic_response, write_push_frame_or_request_shutdown};
use crate::dispatch::dispatch;
use aft::config::{BackupConfig, Config};
use aft::context::{
    AppContext, SemanticIndexStatus, SemanticRefreshEvent, SemanticRefreshRequest,
    SemanticRefreshWorkerSlot,
};

use aft::lsp::diagnostics::{DiagnosticSeverity, StoredDiagnostic};
use aft::lsp::registry::ServerKind;
use aft::lsp::roots::ServerKey;
use aft::parser::TreeSitterProvider;
use aft::protocol::{ConfigureWarningsFrame, PushFrame, RawRequest, Response};
use aft::response_finalize::finalize_response;
use aft::runtime_drain::{
    drain_watcher_events_bounded, record_semantic_refresh_transient_failure,
    schedule_semantic_refresh_retry, semantic_refresh_circuit_is_open,
    semantic_refresh_probe_is_scheduled_for_test,
    semantic_refresh_transient_failure_count_for_test, watcher_path_is_callgraph_indexed,
    BREAKER_TRIP_THRESHOLD, MAX_RETRY_ATTEMPTS, WATCHER_PATH_DRAIN_BATCH_CAP,
};

/// Apply every queued watcher event. One drain call applies a single slice
/// with a 250 ms budget, so on a slow runner it can stop before the later
/// index phases; production finishes the rest on later turns.
fn drain_watcher_events(ctx: &AppContext) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while drain_watcher_events_bounded(ctx, WATCHER_PATH_DRAIN_BATCH_CAP).has_more {
        assert!(
            std::time::Instant::now() < deadline,
            "watcher drain never finished"
        );
    }
}
use aft::semantic_index::SemanticIndex;
use aft::watcher_filter::{
    watcher_event_invalidates, FilteredWatcherPaths, WatcherDispatchEvent, WatcherFilterConfig,
};
use notify::event::{
    AccessKind, AccessMode, CreateKind, DataChange, MetadataKind, ModifyKind, RemoveKind,
    RenameMode,
};
use notify::EventKind;

use tempfile::TempDir;

/// Wait budget for an async dispatch (semantic-refresh request / status
/// frame) the worker produces on a freshly-spawned thread. The dispatch
/// thread does `spawn -> sleep(backoff) -> send`, so under CI load the
/// spawn-plus-wakeup latency can briefly exceed a tight budget. The wait
/// returns the instant the value arrives, so this is zero-cost on the happy
/// path. Negative waits (asserting absence) must stay short and are NOT
/// this const.
const RECV_DISPATCH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

fn make_ctx_with_root(root: &std::path::Path) -> AppContext {
    AppContext::new(
        Box::new(TreeSitterProvider::new()),
        crate::context_storage::isolate(Config {
            project_root: Some(root.to_path_buf()),
            ..Config::default()
        }),
    )
    .with_test_checkpoint_store()
}

fn install_watcher_rx(ctx: &AppContext) -> crossbeam_channel::Sender<WatcherDispatchEvent> {
    let (tx, rx) = crossbeam_channel::unbounded();
    *ctx.watcher_rx().lock() = Some(rx);
    tx
}

fn watcher_paths_event(path: std::path::PathBuf) -> WatcherDispatchEvent {
    WatcherDispatchEvent::Paths(vec![path])
}

fn filter_watcher_raw_paths<I>(ctx: &AppContext, raw_paths: I) -> FilteredWatcherPaths
where
    I: IntoIterator<Item = std::path::PathBuf>,
{
    let root = ctx
        .canonical_cache_root_opt()
        .or_else(|| ctx.config().project_root.clone())
        .expect("test context has project root");
    let root = std::fs::canonicalize(&root).unwrap_or(root);
    let config = WatcherFilterConfig::new(root, ctx.git_common_dir());
    aft::watcher_filter::filter_watcher_raw_paths_for_test(
        &config,
        &ctx.shared_gitignore(),
        raw_paths,
    )
}

// The callgraph store indexes every detected language (not just the trigram
// SOURCE_EXTENSIONS set), so its watcher refresh must too — otherwise edits
// to Java/C/C++/C#/Kotlin/Ruby/… serve stale call results until full rebuild.
#[test]
fn callgraph_watcher_gate_covers_all_indexed_languages() {
    use std::path::Path;
    for ok in [
        "Foo.java",
        "x.cpp",
        "kernel.cu",
        "shader.metal",
        "y.c",
        "Svc.cs",
        "m.kt",
        "a.rb",
        "z.php",
        "s.scala",
        "C.sol",
        "app.ts",
        "main.rs",
        "h.go",
        "p.py",
        "config.toml",
    ] {
        assert!(
            watcher_path_is_callgraph_indexed(Path::new(ok)),
            "{ok} should be callgraph-indexed"
        );
    }
    // Genuinely-undetected extensions (detect_language → None). Note md/json/
    // yaml/toml ARE detected (the store walks them at cold-build), so matching
    // cold-build means they refresh too — refresh coverage == index coverage.
    for skip in ["notes.txt", "image.png", "Cargo.lock", "data.csv"] {
        assert!(
            !watcher_path_is_callgraph_indexed(Path::new(skip)),
            "{skip} should not be callgraph-indexed"
        );
    }
}

fn install_semantic_refresh_channels(
    ctx: &AppContext,
) -> (
    crossbeam_channel::Receiver<SemanticRefreshRequest>,
    crossbeam_channel::Sender<SemanticRefreshEvent>,
) {
    let (request_tx, request_rx) = crossbeam_channel::unbounded();
    let (event_tx, event_rx) = crossbeam_channel::unbounded();
    let worker_slot: SemanticRefreshWorkerSlot = std::sync::Arc::new(std::sync::Mutex::new(None));
    ctx.install_semantic_refresh_worker(request_tx, event_rx, worker_slot);
    (request_rx, event_tx)
}

fn transient_embedding_error() -> String {
    format!(
        "{}backend unavailable",
        aft::semantic_index::TRANSIENT_EMBEDDING_MARKER
    )
}

fn recv_files_request(
    request_rx: &crossbeam_channel::Receiver<SemanticRefreshRequest>,
) -> Vec<std::path::PathBuf> {
    match request_rx
        .recv_timeout(RECV_DISPATCH_TIMEOUT)
        .expect("semantic refresh request")
    {
        SemanticRefreshRequest::Files { paths } => paths,
        SemanticRefreshRequest::Corpus => panic!("unexpected corpus refresh"),
    }
}

fn status_frame_rx(ctx: &AppContext) -> std::sync::mpsc::Receiver<PushFrame> {
    let (tx, rx) = std::sync::mpsc::channel();
    ctx.set_progress_sender(Some(std::sync::Arc::new(Box::new(move |frame| {
        let _ = tx.send(frame);
    }))));
    rx
}

fn recv_status_changed(rx: &std::sync::mpsc::Receiver<PushFrame>) -> serde_json::Value {
    match rx
        .recv_timeout(RECV_DISPATCH_TIMEOUT)
        .expect("status_changed frame")
    {
        PushFrame::StatusChanged(frame) => frame.snapshot,
        other => panic!("unexpected frame: {other:?}"),
    }
}

fn err_diag(file: &std::path::Path) -> StoredDiagnostic {
    StoredDiagnostic {
        file: file.to_path_buf(),
        line: 1,
        column: 1,
        end_line: 1,
        end_column: 2,
        severity: DiagnosticSeverity::Error,
        message: "boom".into(),
        code: None,
        source: None,
    }
}

/// Shared serialization lock for tests that override the process-global
/// semantic retry-backoff environment variable. The semantic breaker itself
/// is per-AppContext; only the test seam remains process-global.
fn semantic_breaker_test_lock() -> &'static std::sync::Mutex<()> {
    use std::sync::{Mutex, OnceLock};
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn with_semantic_retry_backoff_ms<R>(ms: u64, f: impl FnOnce() -> R) -> R {
    let _guard = semantic_breaker_test_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let previous = std::env::var_os("AFT_SEMANTIC_RETRY_BACKOFF_MS");
    unsafe {
        std::env::set_var("AFT_SEMANTIC_RETRY_BACKOFF_MS", ms.to_string());
    }
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
    unsafe {
        match previous {
            Some(value) => std::env::set_var("AFT_SEMANTIC_RETRY_BACKOFF_MS", value),
            None => std::env::remove_var("AFT_SEMANTIC_RETRY_BACKOFF_MS"),
        }
    }
    match result {
        Ok(value) => value,
        Err(payload) => std::panic::resume_unwind(payload),
    }
}

/// Run `f` with global git-ignore discovery neutralized.
///
/// `rebuild_gitignore` loads git's global excludes via the `ignore`
/// crate, which discovers them from TWO places: `core.excludesfile` in
/// `$HOME/.gitconfig` (or `$XDG_CONFIG_HOME/git/config`), and the default
/// `$XDG_CONFIG_HOME/git/ignore` / `$HOME/.config/git/ignore` locations.
/// A developer machine commonly has one of these, so any "no project
/// ignore → None" baseline is only deterministic when BOTH discovery
/// roots point at an empty directory — neutralizing only
/// `XDG_CONFIG_HOME` still finds a `~/.gitconfig` `core.excludesfile`.
/// Serialized by the same process-local mutex used by search-cache tests:
/// otherwise a cache written while HOME points here can be rejected when it
/// is read after HOME is restored.
fn with_neutralized_global_gitignore<R>(f: impl FnOnce() -> R) -> R {
    let _guard = global_gitignore_env_test_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let tmp = TempDir::new().unwrap();
    let prev_xdg = std::env::var_os("XDG_CONFIG_HOME");
    let prev_home = std::env::var_os("HOME");
    let prev_userprofile = std::env::var_os("USERPROFILE");
    // SAFETY: serialized by LOCK above; restored immediately after `f`.
    unsafe {
        std::env::set_var("XDG_CONFIG_HOME", tmp.path());
        std::env::set_var("HOME", tmp.path());
        std::env::set_var("USERPROFILE", tmp.path());
    }
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
    unsafe {
        match prev_xdg {
            Some(v) => std::env::set_var("XDG_CONFIG_HOME", v),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        match prev_home {
            Some(v) => std::env::set_var("HOME", v),
            None => std::env::remove_var("HOME"),
        }
        match prev_userprofile {
            Some(v) => std::env::set_var("USERPROFILE", v),
            None => std::env::remove_var("USERPROFILE"),
        }
    }
    match result {
        Ok(r) => r,
        Err(p) => std::panic::resume_unwind(p),
    }
}

#[test]
fn create_and_remove_invalidate() {
    assert!(watcher_event_invalidates(&EventKind::Create(
        CreateKind::File
    )));
    assert!(watcher_event_invalidates(&EventKind::Remove(
        RemoveKind::File
    )));
}

#[test]
fn modify_data_invalidates() {
    // The "actual file write" case — must invalidate.
    assert!(watcher_event_invalidates(&EventKind::Modify(
        ModifyKind::Data(DataChange::Content)
    )));
    assert!(watcher_event_invalidates(&EventKind::Modify(
        ModifyKind::Data(DataChange::Any)
    )));
}

#[test]
fn modify_name_rename_invalidates() {
    // Renames should invalidate the old path's cached state.
    assert!(watcher_event_invalidates(&EventKind::Modify(
        ModifyKind::Name(RenameMode::To)
    )));
    assert!(watcher_event_invalidates(&EventKind::Modify(
        ModifyKind::Name(RenameMode::From)
    )));
    assert!(watcher_event_invalidates(&EventKind::Modify(
        ModifyKind::Name(RenameMode::Both)
    )));
}

#[test]
fn modify_metadata_writetime_invalidates() {
    // mtime change implies real content edit on every supported platform.
    assert!(watcher_event_invalidates(&EventKind::Modify(
        ModifyKind::Metadata(MetadataKind::WriteTime)
    )));
}

#[test]
fn modify_metadata_any_or_other_invalidates() {
    // Catch-all "we can't tell what changed" — better to over-invalidate.
    assert!(watcher_event_invalidates(&EventKind::Modify(
        ModifyKind::Metadata(MetadataKind::Any)
    )));
    assert!(watcher_event_invalidates(&EventKind::Modify(
        ModifyKind::Metadata(MetadataKind::Other)
    )));
}

/// Regression: biome-lint reading every TS file under Linux atime triggers
/// notify `Modify(Metadata(AccessTime))` events. Treating those as
/// invalidations re-parses the entire symbol cache, search index, and
/// semantic index for every read-only lint pass — wasted work.
#[test]
fn modify_metadata_access_time_does_not_invalidate() {
    assert!(!watcher_event_invalidates(&EventKind::Modify(
        ModifyKind::Metadata(MetadataKind::AccessTime)
    )));
}

#[test]
fn modify_metadata_permissions_ownership_extended_do_not_invalidate() {
    // chmod / chown / xattrs don't change content.
    assert!(!watcher_event_invalidates(&EventKind::Modify(
        ModifyKind::Metadata(MetadataKind::Permissions)
    )));
    assert!(!watcher_event_invalidates(&EventKind::Modify(
        ModifyKind::Metadata(MetadataKind::Ownership)
    )));
    assert!(!watcher_event_invalidates(&EventKind::Modify(
        ModifyKind::Metadata(MetadataKind::Extended)
    )));
}

#[test]
fn access_events_do_not_invalidate() {
    // Read syscalls cause an atime feedback loop on Linux when the watcher
    // is watching a directory we read into.
    assert!(!watcher_event_invalidates(&EventKind::Access(
        AccessKind::Open(AccessMode::Read)
    )));
    assert!(!watcher_event_invalidates(&EventKind::Access(
        AccessKind::Read
    )));
    assert!(!watcher_event_invalidates(&EventKind::Access(
        AccessKind::Close(AccessMode::Read)
    )));
}

#[test]
fn other_event_kinds_do_not_invalidate() {
    // `Other`, `Any` — we explicitly opt out of unknown event categories
    // since the existing `Modify(_)` and `Modify(Metadata(Any))` arms
    // already handle the meaningful catch-all cases.
    assert!(!watcher_event_invalidates(&EventKind::Other));
    assert!(!watcher_event_invalidates(&EventKind::Any));
}

#[test]
fn dispatch_panic_response_is_clear_internal_error() {
    let payload: Box<dyn std::any::Any + Send> = Box::new("boom");

    let response = dispatch_panic_response("panic-id", "db_get_state", payload.as_ref());

    assert!(!response.success);
    assert_eq!(response.data["code"], "internal_error");
    assert!(response.data["message"]
        .as_str()
        .unwrap()
        .contains("command 'db_get_state' panicked: boom"));
}

#[test]
fn dispatch_rejects_agent_safety_commands_when_backups_disabled() {
    let temp = TempDir::new().unwrap();
    let mut config = Config {
        project_root: Some(temp.path().to_path_buf()),
        ..Config::default()
    };
    config.backup = BackupConfig {
        enabled: Some(false),
        ..BackupConfig::default()
    };
    let ctx = AppContext::new(
        Box::new(TreeSitterProvider::new()),
        crate::context_storage::isolate(config),
    )
    .with_test_checkpoint_store();
    for command in [
        "undo",
        "undo_preview",
        "edit_history",
        "checkpoint",
        "checkpoint_paths",
        "restore_checkpoint",
        "list_checkpoints",
    ] {
        let response = dispatch(
            RawRequest {
                id: command.to_string(),
                command: command.to_string(),
                params: serde_json::json!({}),
                session_id: None,
                lsp_hints: None,
            },
            &ctx,
        );
        assert!(!response.success, "{command} unexpectedly succeeded");
        assert_eq!(
            response.data,
            serde_json::json!({
                "code": "backups_disabled",
                "message": "Local history is off on this computer."
            })
        );
    }
    let wrapped = dispatch(
        RawRequest {
            id: "wrapped-history".into(),
            command: "tool_call".into(),
            params: serde_json::json!({"name":"aft_safety", "arguments":{"op":"history", "path":"issue://invalid"}}),
            session_id: None,
            lsp_hints: None,
        },
        &ctx,
    );
    assert_eq!(wrapped.data["code"], "backups_disabled");
}

#[test]
fn push_frame_write_error_requests_shutdown() {
    struct BrokenWriter;

    impl std::io::Write for BrokenWriter {
        fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "stdout closed",
            ))
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let shutdown = std::sync::atomic::AtomicBool::new(false);
    let frame = PushFrame::ConfigureWarnings(ConfigureWarningsFrame::new("/repo", Vec::new()));

    write_push_frame_or_request_shutdown(&mut BrokenWriter, &frame, &shutdown);

    assert!(shutdown.load(std::sync::atomic::Ordering::SeqCst));
}

#[test]
fn status_bar_line_skips_unchanged_fingerprint() {
    let tmp = TempDir::new().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let ctx = make_ctx_with_root(&root);
    // Diagnostics totals count only after server discovery has recorded
    // which language servers apply to the project; a context built
    // without configure never runs discovery. Record an empty applicable
    // set so the report published below is the whole project's answer.
    ctx.lsp().store_empty_project_applicability_for_test();
    ctx.update_status_bar_todos(Some(4));
    {
        let key = ServerKey {
            kind: ServerKind::TypeScript(None),
            root: root.clone(),
        };
        let file = root.join("known.ts");
        std::fs::write(&file, "").unwrap();
        ctx.lsp()
            .diagnostics_store_mut_for_test()
            .publish(key, file.clone(), vec![]);
        ctx.lsp().certify_diagnostic_content_for_test(&file);
    }

    // The bar rides in the agent-visible text, never as a `status_bar` field.
    let with_text = |id: &str| Response::success(id, serde_json::json!({ "text": "body" }));
    let mut first = with_text("one");
    finalize_response(&mut first, &ctx, "session-status", "read");
    assert_eq!(first.data["text"], "body\n\n[AFT E0 W0 | T4]");
    assert!(first.data.get("status_bar").is_none());

    let mut unchanged = with_text("two");
    finalize_response(&mut unchanged, &ctx, "session-status", "read");
    assert_eq!(unchanged.data["text"], "body");

    ctx.update_status_bar_todos(Some(5));
    let mut changed = with_text("three");
    finalize_response(&mut changed, &ctx, "session-status", "read");
    assert_eq!(changed.data["text"], "body\n\n[AFT E0 W0 | T5]");
}

#[test]
fn configure_warning_drain_drops_stale_generation() {
    let tmp = TempDir::new().unwrap();
    let ctx = make_ctx_with_root(tmp.path());
    let (frame_tx, frame_rx) = std::sync::mpsc::channel();
    ctx.set_progress_sender(Some(std::sync::Arc::new(Box::new(move |frame| {
        let _ = frame_tx.send(frame);
    }))));

    let warnings_tx = ctx.configure_warnings_sender();
    let current_generation = ctx.advance_configure_generation();
    warnings_tx
        .send((
            current_generation - 1,
            ConfigureWarningsFrame::new("/stale", Vec::new()),
        ))
        .unwrap();
    warnings_tx
        .send((
            current_generation,
            ConfigureWarningsFrame::new("/current", Vec::new()),
        ))
        .unwrap();

    aft::runtime_drain::drain_configure_warning_events(&ctx);

    let frame = frame_rx.try_recv().expect("current warning frame");
    match frame {
        PushFrame::ConfigureWarnings(frame) => {
            assert_eq!(frame.project_root, "/current");
        }
        other => panic!("unexpected frame: {other:?}"),
    }
    assert!(frame_rx.try_recv().is_err());
}

#[test]
fn gitignore_write_rebuilds_before_filtering_same_batch_paths() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let gitignore = root.join(".gitignore");
    let ignored = root.join("foo.txt");
    let kept = root.join("bar.txt");
    std::fs::write(&ignored, "ignored").unwrap();
    std::fs::write(&kept, "kept").unwrap();

    let ctx = make_ctx_with_root(root);
    with_neutralized_global_gitignore(|| ctx.rebuild_gitignore());
    assert!(ctx.gitignore().is_none());

    std::fs::write(&gitignore, "foo.txt\n").unwrap();
    with_neutralized_global_gitignore(|| ctx.rebuild_gitignore());
    let changed =
        filter_watcher_raw_paths(&ctx, vec![gitignore.clone(), ignored.clone(), kept.clone()]);

    let gitignore = std::fs::canonicalize(gitignore).unwrap();
    let ignored = std::fs::canonicalize(ignored).unwrap();
    let kept = std::fs::canonicalize(kept).unwrap();
    assert!(changed.ignore_file_changed);
    assert!(changed.changed.contains(&gitignore));
    assert!(!changed.changed.contains(&ignored));
    assert!(changed.changed.contains(&kept));
}

#[test]
fn infra_ignore_file_does_not_request_corpus_refresh_but_project_aftignore_does() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let infra_gitignore = root.join("node_modules").join("pkg").join(".gitignore");
    std::fs::create_dir_all(infra_gitignore.parent().unwrap()).unwrap();
    std::fs::write(&infra_gitignore, "dist/\n").unwrap();

    let ctx = make_ctx_with_root(root);
    let changed = filter_watcher_raw_paths(&ctx, vec![infra_gitignore]);

    assert!(!changed.ignore_file_changed);
    assert!(changed.changed.is_empty());

    let aftignore = root.join(".aftignore");
    std::fs::write(&aftignore, "ignored/\n").unwrap();
    let changed = filter_watcher_raw_paths(&ctx, vec![aftignore.clone()]);

    let aftignore = std::fs::canonicalize(aftignore).unwrap();
    assert!(changed.ignore_file_changed);
    assert!(changed.changed.contains(&aftignore));
}

#[test]
fn project_git_info_exclude_requests_corpus_refresh_without_indexing_git_dir() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let git_info = root.join(".git").join("info");
    std::fs::create_dir_all(&git_info).unwrap();
    let exclude = git_info.join("exclude");
    std::fs::write(&exclude, "ignored/\n").unwrap();

    let ctx = make_ctx_with_root(root);
    let changed = filter_watcher_raw_paths(&ctx, vec![exclude]);

    assert!(changed.ignore_file_changed);
    assert!(changed.changed.is_empty());
}

#[test]
fn shared_git_info_exclude_requests_corpus_refresh_without_indexing_external_file() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let common = TempDir::new().unwrap();
    let git_info = common.path().join("info");
    std::fs::create_dir_all(&git_info).unwrap();
    let exclude = git_info.join("exclude");
    std::fs::write(&exclude, "ignored/\n").unwrap();

    let ctx = make_ctx_with_root(root);
    ctx.set_cache_role(false, Some(common.path().to_path_buf()));
    let changed = filter_watcher_raw_paths(&ctx, vec![exclude]);

    assert!(changed.ignore_file_changed);
    assert!(changed.changed.is_empty());
}

#[test]
fn watcher_error_clears_receiver_and_marks_degraded() {
    let tmp = TempDir::new().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let ctx = make_ctx_with_root(&root);
    let watcher_tx = install_watcher_rx(&ctx);
    watcher_tx
        .send(WatcherDispatchEvent::Error(
            "watcher init failed".to_string(),
        ))
        .unwrap();

    drain_watcher_events(&ctx);

    assert!(ctx.watcher_rx().lock().is_none());
    assert!(ctx
        .degraded_reasons()
        .contains(&"watcher_unavailable".to_string()));
    let status = ctx.build_status_snapshot();
    assert!(status["degraded"].as_bool().unwrap_or(false));
    assert_eq!(
        status["degraded_reasons"],
        serde_json::json!(["watcher_unavailable"])
    );
}

#[test]
fn project_root_deleted_control_drops_watcher_rx_and_marks_degraded() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().to_path_buf();
    let ctx = make_ctx_with_root(&root);
    ctx.set_canonical_cache_root(root);

    let watcher_tx = install_watcher_rx(&ctx);
    tmp.close().expect("delete project root");
    watcher_tx.send(WatcherDispatchEvent::RootDeleted).unwrap();

    drain_watcher_events(&ctx);

    assert!(ctx.watcher_rx().lock().is_none());
    assert!(ctx
        .degraded_reasons()
        .contains(&"project_root_deleted".to_string()));
}

#[test]
fn watcher_semantic_refresh_includes_vue_extension() {
    let tmp = TempDir::new().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let file = root.join("App.vue");
    std::fs::write(&file, "<script setup>const n = 1;</script>").unwrap();

    let ctx = make_ctx_with_root(&root);
    *ctx.semantic_index()
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) =
        Some(SemanticIndex::new(root.clone(), 3));
    *ctx.semantic_index_status()
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = SemanticIndexStatus::ready();
    let (request_rx, _event_tx) = install_semantic_refresh_channels(&ctx);
    let watcher_tx = install_watcher_rx(&ctx);
    watcher_tx.send(watcher_paths_event(file.clone())).unwrap();

    drain_watcher_events(&ctx);

    match request_rx
        .recv_timeout(RECV_DISPATCH_TIMEOUT)
        .expect("semantic refresh request")
    {
        SemanticRefreshRequest::Files { paths } => assert_eq!(paths, vec![file]),
        SemanticRefreshRequest::Corpus => panic!("unexpected corpus refresh"),
    }
}

#[test]
fn watcher_rescan_required_coalesces_and_requests_one_corpus_refresh() {
    let tmp = TempDir::new().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let file = root.join("lib.rs");
    std::fs::write(&file, "fn main() {}\n").unwrap();

    let ctx = AppContext::new(
        Box::new(TreeSitterProvider::new()),
        crate::context_storage::isolate(Config {
            project_root: Some(root.clone()),
            indexes: aft::config::IndexesConfig {
                trigram: false,
                semantic: true,
                callgraph: true,
            },
            ..Config::default()
        }),
    )
    .with_test_checkpoint_store();
    ctx.set_canonical_cache_root(root.clone());
    ctx.rebuild_gitignore();
    *ctx.semantic_index()
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(SemanticIndex::new(root, 3));
    *ctx.semantic_index_status()
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = SemanticIndexStatus::ready();
    let (request_rx, _event_tx) = install_semantic_refresh_channels(&ctx);
    let watcher_tx = install_watcher_rx(&ctx);
    watcher_tx.send(watcher_paths_event(file.clone())).unwrap();
    watcher_tx
        .send(WatcherDispatchEvent::RescanRequired(
            aft::watcher_filter::RescanReason::Unknown,
        ))
        .unwrap();
    watcher_tx
        .send(WatcherDispatchEvent::RescanRequired(
            aft::watcher_filter::RescanReason::Unknown,
        ))
        .unwrap();
    watcher_tx.send(watcher_paths_event(file)).unwrap();

    drain_watcher_events(&ctx);

    match request_rx
        .recv_timeout(RECV_DISPATCH_TIMEOUT)
        .expect("semantic corpus refresh request")
    {
        SemanticRefreshRequest::Corpus => {}
        SemanticRefreshRequest::Files { paths } => {
            panic!("expected corpus refresh, got file refresh for {paths:?}")
        }
    }
    assert!(request_rx
        .recv_timeout(std::time::Duration::from_millis(50))
        .is_err());
}

#[test]
fn semantic_refresh_circuit_breaker_is_per_app_context() {
    let root_a = TempDir::new().unwrap();
    let root_b = TempDir::new().unwrap();
    let ctx_a = make_ctx_with_root(root_a.path());
    let ctx_b = make_ctx_with_root(root_b.path());

    for _ in 0..BREAKER_TRIP_THRESHOLD {
        record_semantic_refresh_transient_failure(&ctx_a, &transient_embedding_error());
    }

    assert!(semantic_refresh_circuit_is_open(&ctx_a));
    assert_eq!(
        semantic_refresh_transient_failure_count_for_test(&ctx_a),
        BREAKER_TRIP_THRESHOLD
    );
    assert!(!semantic_refresh_circuit_is_open(&ctx_b));
    assert_eq!(semantic_refresh_transient_failure_count_for_test(&ctx_b), 0);
    assert!(!semantic_refresh_probe_is_scheduled_for_test(&ctx_b));
}

#[test]
fn semantic_refresh_retry_attempt_cap_stashes_path_without_hot_timer() {
    let tmp = TempDir::new().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let file = root.join("cap.rs");
    std::fs::write(&file, "fn main() {}\n").unwrap();

    with_semantic_retry_backoff_ms(1, || {
        let ctx = make_ctx_with_root(&root);
        let (request_rx, _event_tx) = install_semantic_refresh_channels(&ctx);
        let error = transient_embedding_error();

        for _ in 0..MAX_RETRY_ATTEMPTS {
            assert!(schedule_semantic_refresh_retry(
                &ctx,
                vec![file.clone()],
                &error
            ));
            assert_eq!(recv_files_request(&request_rx), vec![file.clone()]);
        }

        assert!(schedule_semantic_refresh_retry(
            &ctx,
            vec![file.clone()],
            &error
        ));
        assert!(request_rx
            .recv_timeout(std::time::Duration::from_millis(50))
            .is_err());
        assert_eq!(ctx.take_pending_semantic_index_paths(), vec![file]);
    });
}

#[test]
fn watcher_diagnostics_clear_emits_status_without_semantic_change() {
    let tmp = TempDir::new().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let file = root.join("gone.txt");
    std::fs::write(&file, "deleted").unwrap();

    let ctx = make_ctx_with_root(&root);
    // Diagnostics totals count only after server discovery has recorded
    // which language servers apply to the project; a context built
    // without configure never runs discovery. Record an empty applicable
    // set so the report published below is the whole project's answer.
    ctx.lsp().store_empty_project_applicability_for_test();
    ctx.update_status_bar_todos(Some(4));
    {
        let key = ServerKey {
            kind: ServerKind::TypeScript(None),
            root: root.clone(),
        };
        let mut lsp = ctx.lsp();
        lsp.diagnostics_store_mut_for_test()
            .publish(key, file.clone(), vec![err_diag(&file)]);
        lsp.certify_diagnostic_content_for_test(&file);
    }
    assert_eq!(ctx.status_bar_counts().unwrap().errors, 1);

    std::fs::remove_file(&file).unwrap();
    let rx = status_frame_rx(&ctx);
    let watcher_tx = install_watcher_rx(&ctx);
    watcher_tx.send(watcher_paths_event(file)).unwrap();

    drain_watcher_events(&ctx);

    let snapshot = recv_status_changed(&rx);
    assert!(snapshot["status_bar"].get("errors").is_none());
    assert_eq!(ctx.status_bar_counts(), None);
}

fn global_gitignore_env_test_lock() -> &'static std::sync::Mutex<()> {
    use std::sync::{Mutex, OnceLock};
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}
