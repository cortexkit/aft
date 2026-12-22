//! Undo after AFT died inside a mutating command. The command handlers save
//! the undo step and write the file; the dispatcher records what they left
//! only after they return. Calling a handler directly and then starting a new
//! context therefore stops exactly between those two steps.

use super::handle_undo;
use crate::context::AppContext;
use crate::protocol::{RawRequest, Response};
use aft_engine::test_bridge::search_misc::BackupStoreTestExt as _;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

fn start(root: &Path) -> AppContext {
    let ctx = crate::test_context(
        Box::new(crate::parser::TreeSitterProvider::new()),
        crate::config::Config {
            project_root: Some(root.to_path_buf()),
            ..Default::default()
        },
    );
    {
        let mut backup = ctx.backup().lock();
        backup.set_storage_dir(root.join("backup"), 72);
        backup.permit_temp_path_snapshots_for_test();
    }
    ctx.checkpoint()
        .lock()
        .set_storage_dir_for_harness(root.join("checkpoints"), crate::harness::Harness::Opencode);
    ctx
}

fn request(command: &str, params: Value) -> RawRequest {
    let mut request = params;
    request["id"] = json!(command);
    request["command"] = json!(command);
    serde_json::from_value(request).unwrap()
}

type Handler = fn(&RawRequest, &AppContext) -> Response;

/// Run `command`, die before its result is recorded, let `later` be written to
/// every file it touched, then undo in a new process. Returns the undo reply
/// and the context it ran in.
fn undo_after_interruption(
    root: &Path,
    (handler, command, params): (Handler, &str, Value),
    later: &[(&PathBuf, &str)],
) -> (Response, AppContext) {
    let ctx = start(root);
    let response = handler(&request(command, params), &ctx);
    assert!(response.success, "{response:?}");
    drop(ctx);
    for (path, content) in later {
        std::fs::write(path, content).unwrap();
    }
    let ctx = start(root);
    let undo = handle_undo(&request("undo", json!({})), &ctx);
    assert!(undo.success, "{undo:?}");
    (undo, ctx)
}

fn write_command(path: &Path) -> (Handler, &'static str, Value) {
    (
        crate::commands::write::handle_write,
        "write",
        json!({"file": path, "content": "from AFT\n"}),
    )
}

fn edit_command(path: &Path) -> (Handler, &'static str, Value) {
    (
        crate::commands::edit_match::handle_edit_match,
        "edit_match",
        json!({"file": path, "match": "original", "replacement": "from AFT"}),
    )
}

fn patch_command() -> (Handler, &'static str, Value) {
    let patch = "*** Begin Patch\n*** Update File: edited.txt\n@@\n-original\n+from AFT\n\
                 *** Add File: created.txt\n+from AFT\n*** End Patch";
    (
        crate::commands::apply_patch::handle_apply_patch,
        "apply_patch",
        json!({"patch_text": patch, "validate": "off"}),
    )
}

#[test]
fn undo_after_a_crash_saves_what_was_written_since() {
    for command in ["write", "edit_match", "apply_patch"] {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let created = root.join("created.txt");
        let edited = root.join("edited.txt");
        std::fs::write(&edited, "original\n").unwrap();
        let (run, touched): (_, Vec<(&PathBuf, &str)>) = match command {
            "write" => (write_command(&created), vec![(&created, "newer file\n")]),
            "edit_match" => (edit_command(&edited), vec![(&edited, "newer edit\n")]),
            _ => (
                patch_command(),
                vec![(&created, "newer file\n"), (&edited, "newer edit\n")],
            ),
        };

        let (undo, ctx) = undo_after_interruption(&root, run, &touched);

        assert_eq!(std::fs::read_to_string(&edited).unwrap(), "original\n");
        assert!(
            !created.exists(),
            "{command}: undo removes what AFT created"
        );
        let checkpoint = undo.data["external_change_checkpoint"]
            .as_str()
            .unwrap_or_else(|| panic!("{command}: newer content was not saved: {undo:?}"));
        let restored = crate::commands::restore_checkpoint::handle_restore_checkpoint(
            &request("restore_checkpoint", json!({"name": checkpoint})),
            &ctx,
        );
        assert!(restored.success, "{command}: {restored:?}");
        for (path, content) in touched {
            assert_eq!(std::fs::read_to_string(path).unwrap(), content, "{command}");
        }
    }
}

/// Two sections for one path, and a file added and then updated: each path is
/// written twice but backed up once.
#[test]
fn undo_after_a_crash_recognises_the_last_of_several_patch_writes() {
    let patch = "*** Begin Patch\n*** Update File: edited.txt\n@@\n-original\n+first\n\
                 *** Update File: edited.txt\n@@\n-first\n+second\n\
                 *** Add File: created.txt\n+first\n\
                 *** Update File: created.txt\n@@\n-first\n+second\n*** End Patch";
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let edited = root.join("edited.txt");
    std::fs::write(&edited, "original\n").unwrap();
    let run: (Handler, &str, Value) = (
        |req, ctx| {
            let response = crate::commands::apply_patch::handle_apply_patch(req, ctx);
            let root = ctx.config().project_root.clone().unwrap();
            for name in ["edited.txt", "created.txt"] {
                let content = std::fs::read_to_string(root.join(name)).unwrap();
                assert_eq!(content, "second\n", "{name}: {response:?}");
            }
            response
        },
        "apply_patch",
        json!({"patch_text": patch, "validate": "off"}),
    );

    let (undo, _ctx) = undo_after_interruption(&root, run, &[]);

    assert!(
        undo.data["external_change_checkpoint"].is_null(),
        "{undo:?}"
    );
    assert_eq!(std::fs::read_to_string(&edited).unwrap(), "original\n");
    assert!(!root.join("created.txt").exists());
}

#[test]
fn undo_after_a_crash_recognises_untouched_results_without_a_checkpoint() {
    for command in ["write", "edit_match", "apply_patch"] {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let created = root.join("created.txt");
        let edited = root.join("edited.txt");
        std::fs::write(&edited, "original\n").unwrap();
        let run = match command {
            "write" => write_command(&created),
            "edit_match" => edit_command(&edited),
            _ => patch_command(),
        };

        let (undo, _ctx) = undo_after_interruption(&root, run, &[]);

        assert!(
            undo.data["external_change_checkpoint"].is_null(),
            "{command}: {undo:?}"
        );
        assert_eq!(std::fs::read_to_string(&edited).unwrap(), "original\n");
        assert!(!created.exists(), "{command}");
    }
}
