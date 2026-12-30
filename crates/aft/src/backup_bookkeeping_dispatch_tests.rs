use crate::{
    dispatch::{dispatch, DISPATCH_CONFIG_PROBE},
    pipe::dispatch_outcome,
};
use aft::config::Config;
use aft::context::AppContext;
use aft::protocol::RawRequest;
use aft::response_finalize::DispatchOutcome;
use std::path::PathBuf;
use std::sync::{mpsc, Arc};
use std::time::Duration;

mod history_off_edits;

fn request(command: &str, params: serde_json::Value) -> RawRequest {
    RawRequest {
        id: format!("backup-bookkeeping-{command}"),
        command: command.into(),
        params,
        session_id: Some("backup-bookkeeping".into()),
        lsp_hints: None,
    }
}

fn fixture() -> (tempfile::TempDir, Arc<AppContext>) {
    // Undo must exercise a real snapshot, not the system-temp backup exemption.
    let scratch = PathBuf::from(
        std::env::var_os("CARGO_MANIFEST_DIR")
            .expect("cargo provides the runtime manifest directory"),
    )
    .join("../../target/scratch");
    std::fs::create_dir_all(&scratch).unwrap();
    let root = tempfile::Builder::new()
        .prefix("backup-bookkeeping-")
        .tempdir_in(scratch)
        .unwrap();
    let config = crate::context_storage::isolate(Config {
        project_root: Some(root.path().canonicalize().unwrap()),
        ..Config::default()
    });
    let storage = config.storage_dir.clone().unwrap();
    let ctx = Arc::new(AppContext::new(
        Box::new(aft::parser::TreeSitterProvider::new()),
        config,
    ));
    ctx.backup().lock().set_storage_dir(storage);
    std::fs::write(root.path().join("small.rs"), "pub fn small() {}\n").unwrap();
    (root, ctx)
}

#[test]
fn backup_bookkeeping_native_and_wrapped_readers_complete_with_store_owned() {
    let (_root, ctx) = fixture();
    let owner = ctx.backup().lock();
    let (tx, rx) = mpsc::sync_channel(1);
    std::thread::scope(|scope| {
        let reader_ctx = Arc::clone(&ctx);
        let worker = scope.spawn(move || {
            let mut responses = Vec::new();
            for (command, params) in [
                ("outline", serde_json::json!({"file": "small.rs"})),
                ("outline", serde_json::json!({"files": ["small.rs"]})),
                ("outline", serde_json::json!({"directory": "."})),
                ("outline", serde_json::json!({"target": ".", "files": true})),
                ("read", serde_json::json!({"file": "small.rs"})),
                (
                    "tool_call",
                    serde_json::json!({"name": "outline", "arguments": {"target": "small.rs"}}),
                ),
                (
                    "tool_call",
                    serde_json::json!({"name": "read", "arguments": {"path": "small.rs"}}),
                ),
            ] {
                responses.push(dispatch(request(command, params), &reader_ctx));
            }
            tx.send(responses).unwrap();
        });
        let completed_while_owned = rx.recv_timeout(Duration::from_secs(30));
        // A regression must release the owner before joining its blocked reader.
        drop(owner);
        worker.join().unwrap();
        for response in completed_while_owned.expect("native reader waited for BackupStore") {
            assert!(response.success, "{response:?}");
        }
    });
}

#[test]
fn standalone_version_and_ping_skip_backup_bookkeeping() {
    let (_root, ctx) = fixture();
    let owner = ctx.backup().lock();
    let (tx, rx) = mpsc::sync_channel(1);
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| {
            let replies = ["version", "ping"]
                .map(|command| dispatch(request(command, serde_json::Value::Null), &ctx));
            tx.send(replies).unwrap();
        });
        let replies = rx.recv_timeout(Duration::from_secs(30));
        drop(owner);
        worker.join().unwrap();
        let [version, ping] = replies.expect("standalone controls waited for BackupStore");
        assert!(version.success);
        assert_eq!(version.data["version"], env!("CARGO_PKG_VERSION"));
        assert!(ping.success);
        assert_eq!(ping.data["command"], "pong");
    });
}

#[test]
fn backup_bookkeeping_tier2_run_cannot_stamp_an_in_flight_write() {
    let (root, ctx) = fixture();
    let path = root.path().join("small.rs");
    ctx.backup()
        .lock()
        .snapshot_with_op("backup-bookkeeping", &path, "writing", Some("in-flight"))
        .unwrap()
        .expect("a real undo snapshot");

    let reader = dispatch(request("inspect_tier2_run", serde_json::json!({})), &ctx);
    assert!(reader.success, "{reader:?}");
    std::fs::write(&path, "pub fn updated() {}\n").unwrap();
    ctx.backup().lock().record_post_mutation_states();

    let undo = dispatch(
        request("undo", serde_json::json!({"file": "small.rs"})),
        &ctx,
    );
    assert!(undo.success, "{undo:?}");
    assert!(
        undo.data["external_change_checkpoint"].is_null(),
        "{undo:?}"
    );
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "pub fn small() {}\n"
    );
}

#[test]
fn backup_bookkeeping_wrapped_write_keeps_undo_entry_and_post_state() {
    let (root, ctx) = fixture();
    let path = root.path().join("small.rs");
    let original = "pub fn small() {}\n";
    let written = "pub fn changed() {}\n";
    let response = dispatch(
        request(
            "tool_call",
            serde_json::json!({
                "name": "write", "arguments": {"path": "small.rs", "content": written}
            }),
        ),
        &ctx,
    );
    assert!(response.success, "{response:?}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), written);
    assert_eq!(
        ctx.backup()
            .lock()
            .try_history("backup-bookkeeping", &path)
            .unwrap()
            .len(),
        1
    );

    // Missing post-state would let undo adopt this external change as the
    // writer's own result, so it would not save the external-change checkpoint.
    std::fs::write(&path, "pub fn external() {}\n").unwrap();
    let undo = || request("undo", serde_json::json!({"file": "small.rs"}));
    let restored = dispatch(undo(), &ctx);
    assert!(restored.success, "{restored:?}");
    assert!(
        restored.data["external_change_checkpoint"]
            .as_str()
            .is_some_and(|name| name.starts_with("external-change-small.rs-")),
        "undo failed to preserve the external edit: {restored:?}"
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
}

#[test]
fn local_history_late_multifile_patch_never_joins_the_new_generation() {
    use serde_json::json;
    use std::fs;

    for (fallback, after_read) in [(false, false), (true, false), (false, true), (true, true)] {
        let (root, ctx) = fixture();
        let storage = ctx.storage_dir();
        let user = root.path().join("user.jsonc");
        let a = root.path().join("a.txt");
        let b = root.path().join("b.txt");
        fs::write(&a, "original\n").unwrap();
        fs::write(&b, "original\n").unwrap();
        let set_history = |doc| {
            fs::write(&user, doc).unwrap();
            aft::config_live::reload_file_history(&ctx, Some(user.clone()));
        };
        set_history("{}");
        if fallback {
            let db = Arc::new(aft::db::DbMutex::new(
                aft::db::open(&storage.join("aft.db")).unwrap(),
            ));
            let store = ctx.backup().lock();
            store.set_db_pool(db);
            store.set_db_harness(aft_base::harness::Harness::Pi);
            store.set_db_project_key("local-history-fixture".into());
        }
        let patch = |patch_text| request("apply_patch", json!({"patch_text": patch_text}));
        let undo_a = || request("undo", json!({"file": "a.txt"}));
        let (paused, waiting) = mpsc::sync_channel(0);
        let (resume, resumed) = mpsc::sync_channel(1);
        std::thread::scope(|scope| {
            let worker_ctx = &ctx;
            let gate_path = a.clone();
            let late = patch("*** Begin Patch\n*** Update File: a.txt\n@@\n-other\n+late\n*** Update File: b.txt\n@@\n-original\n+late\n*** End Patch");
            let worker = scope.spawn(move || {
                if after_read {
                    let worker = std::thread::current().id();
                    let hold = std::sync::Mutex::new(Some((paused, resumed)));
                    aft::edit::mutation::set_before_check(
                        &gate_path,
                        Some(Arc::new(move || {
                            if std::thread::current().id() == worker {
                                if let Some((paused, resumed)) = hold.lock().unwrap().take() {
                                    paused.send(()).unwrap();
                                    resumed.recv_timeout(Duration::from_secs(30)).unwrap();
                                }
                            }
                        })),
                    );
                } else {
                    DISPATCH_CONFIG_PROBE.with(|probe| {
                        *probe.borrow_mut() = Some(Box::new(move |_| {
                            paused.send(()).unwrap();
                            resumed.recv_timeout(Duration::from_secs(30)).unwrap();
                        }));
                    });
                }
                let unscoped = aft::backup::boundary::unscoped_history_accesses_for_test;
                let before = unscoped();
                let result = dispatch(late, worker_ctx);
                assert_eq!(
                    unscoped(),
                    before,
                    "patch accessed a store without its admitted policy"
                );
                if after_read {
                    aft::edit::mutation::set_before_check(&gate_path, None);
                }
                result
            });
            waiting.recv_timeout(Duration::from_secs(30)).unwrap();
            set_history(r#"{"backup":{"enabled":false}}"#);
            set_history("{}");
            let current = dispatch(
                patch(
                    "*** Begin Patch\n*** Update File: a.txt\n@@\n-original\n+other\n*** End Patch",
                ),
                &ctx,
            );
            resume.send(()).unwrap();
            assert!(current.success, "{current:?}");
            let late = worker.join().unwrap();
            if after_read {
                assert!(!late.success, "{late:?}");
                assert_eq!(late.data["code"], "file_changed_since_read", "{late:?}");
            } else {
                assert!(late.success, "{late:?}");
                assert_eq!(late.data["backup_skipped_reason"], "disabled", "{late:?}");
            }
        });
        assert_eq!(
            fs::read_to_string(&a).unwrap(),
            if after_read { "other\n" } else { "late\n" }
        );
        let expected_b = if after_read { "original\n" } else { "late\n" };
        assert_eq!(fs::read_to_string(&b).unwrap(), expected_b);
        if fallback {
            let mut removed = 0;
            let mut directories = vec![storage];
            while let Some(directory) = directories.pop() {
                for entry in fs::read_dir(directory).unwrap() {
                    let entry = entry.unwrap();
                    if entry.file_type().unwrap().is_dir() {
                        directories.push(entry.path());
                    } else if entry.file_name() == "meta.json" {
                        fs::remove_file(entry.path()).unwrap();
                        removed += 1;
                    }
                }
            }
            assert!(removed > 0);
            ctx.backup().lock().release_memory();
        }
        let undone = dispatch(undo_a(), &ctx);
        assert!(undone.success, "{undone:?}");
        assert_eq!(
            undone.data["external_change_checkpoint"].is_string(),
            !after_read,
            "{undone:?}"
        );
        assert_eq!(fs::read_to_string(&a).unwrap(), "original\n");
        assert!(!dispatch(undo_a(), &ctx).success);
        assert!(!dispatch(request("undo", json!({"file": "b.txt"})), &ctx).success);
        assert_eq!(fs::read_to_string(&b).unwrap(), expected_b);
    }
}

/// Every ordinary way to change a file must leave a finished undo step, so that
/// undoing it right away overwrites exactly what AFT left and saves nothing.
#[test]
fn every_ordinary_mutation_finishes_its_undo_step() {
    let (root, ctx) = fixture();
    ctx.update_config(|config| {
        config.format_on_edit = true;
        config.formatter = [("rust".to_string(), "rustfmt".to_string())].into();
        // What a shell command needs before AFT runs it as an edit instead.
        config.experimental_bash_rewrite = true;
        config.bash.changed_files = aft::config::BashChangedFiles::Off;
        config.sandbox.profile.head = aft::config::SandboxMode::Off;
    });
    aft::commands::register_shell_handlers();
    let session = "backup-bookkeeping";
    let read = |name: &str| std::fs::read_to_string(root.path().join(name)).ok();
    let bash = |foreground: bool| {
        request(
            "bash",
            serde_json::json!({
                "command": "cat >> notes.txt << 'EOF'\nappended\nEOF",
                "foreground_orchestrate": foreground,
            }),
        )
    };
    let patch = "*** Begin Patch\n*** Update File: notes.txt\n@@\n-before\n+after\n\
                 *** Add File: added.txt\n+added\n*** End Patch";
    let tool = |name: &str, arguments: serde_json::Value| {
        request(
            "tool_call",
            serde_json::json!({"name": name, "arguments": arguments}),
        )
    };
    let mutations = [
        (
            "create",
            request(
                "write",
                serde_json::json!({"file": "added.txt", "content": "new\n"}),
            ),
        ),
        (
            "write",
            tool(
                "write",
                serde_json::json!({"path": "notes.txt", "content": "new\n"}),
            ),
        ),
        (
            "edit",
            tool(
                "edit",
                serde_json::json!({"path": "notes.txt", "oldString": "before", "newString": "after"}),
            ),
        ),
        (
            "formatted edit",
            tool(
                "edit",
                serde_json::json!({
                    "path": "small.rs",
                    "oldString": "pub fn small() {}",
                    "newString": "pub  fn   formatted( ) { }",
                }),
            ),
        ),
        (
            "batch",
            request(
                "batch",
                serde_json::json!({
                    "file": "notes.txt",
                    "edits": [{"match": "before", "replacement": "after"}],
                }),
            ),
        ),
        (
            "patch",
            request("apply_patch", serde_json::json!({"patch_text": patch})),
        ),
        (
            "delete",
            request("delete_file", serde_json::json!({"file": "notes.txt"})),
        ),
        (
            "move",
            request(
                "move_file",
                serde_json::json!({"file": "notes.txt", "destination": "added.txt"}),
            ),
        ),
        ("dispatched bash rewrite", bash(false)),
        ("foreground bash rewrite", bash(true)),
    ];
    for (name, mutation) in mutations {
        if cfg!(windows) && name.contains("bash") {
            continue; // Windows shells never take the rewrite.
        }
        for leftover in ["added.txt", "notes.txt"] {
            let _ = std::fs::remove_file(root.path().join(leftover));
        }
        std::fs::write(root.path().join("notes.txt"), "before\n").unwrap();
        std::fs::write(root.path().join("small.rs"), "pub fn small() {}\n").unwrap();
        let files = ["added.txt", "notes.txt", "small.rs"];
        let before = files.map(read);

        let DispatchOutcome::Immediate(response) = dispatch_outcome(mutation, &ctx, dispatch)
        else {
            panic!("{name}: a rewritten or direct mutation answers at once");
        };
        assert!(response.success, "{name}: {response:?}");
        let after = files.map(read);
        assert_ne!(after, before, "{name} must change a file: {response:?}");
        if name == "formatted edit" {
            assert_eq!(after[2].as_deref(), Some("pub fn formatted() {}\n"));
        }
        for file in files {
            for entry in ctx
                .backup()
                .lock()
                .try_history(session, &root.path().join(file))
                .unwrap()
            {
                assert!(entry.post_state.is_some(), "{name}: {file} is unfinished");
            }
        }

        let undo = dispatch(request("undo", serde_json::json!({})), &ctx);
        assert!(undo.success, "{name}: {undo:?}");
        assert!(
            undo.data["external_change_checkpoint"].is_null(),
            "{name}: {undo:?}"
        );
        assert_eq!(files.map(read), before, "{name}");
    }
}

/// A handler that panics still finishes its step at once. Leaving that to the
/// next request would record whatever is at the path by then as AFT's result.
#[test]
fn a_panicking_mutation_records_what_it_left() {
    let (root, ctx) = fixture();
    let path = root.path().join("small.rs");
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _finish = aft::run_tool_call::FinishUndoSteps(&ctx);
        ctx.backup()
            .lock()
            .snapshot_with_op("backup-bookkeeping", &path, "writing", Some("panics"))
            .unwrap();
        std::fs::write(&path, "written before the panic").unwrap();
        panic!("injected handler failure");
    }));
    assert!(panicked.is_err());
    std::fs::write(&path, "written later").unwrap();

    let undo = dispatch(request("undo", serde_json::json!({})), &ctx);
    assert!(undo.success, "{undo:?}");
    assert!(
        undo.data["external_change_checkpoint"].is_string(),
        "{undo:?}"
    );
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "pub fn small() {}\n"
    );
}
