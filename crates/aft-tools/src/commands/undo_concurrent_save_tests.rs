//! Undo after someone else saved a file while AFT's request on it was still
//! running. That save is not what AFT left, although it is on disk when the
//! request ends.

use super::handle_undo;
use crate::context::AppContext;
use crate::edit::mutation::set_before_last_look;
use crate::protocol::{RawRequest, Response};
use crate::run_tool_call::FinishUndoSteps;
use aft_engine::test_bridge::search_misc::BackupStoreTestExt as _;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;

const ORIGINAL: &str = "const value = 1;\n";
const SAVED: &str = "const value = 'someone else';\n";

#[test]
fn safety_and_direct_undo_keep_a_save_after_checkpointing_the_earlier_version() {
    use crate::protocol::DEFAULT_SESSION_ID;

    const SAVED_EARLIER: &str = "const value = 'earlier save';\n";
    for (safety, by_file) in [(false, false), (false, true), (true, false), (true, true)] {
        let Fixture { _dir, file, ctx } = fixture();
        let steps = FinishUndoSteps(&ctx);
        let written = crate::commands::write::handle_write(
            &request(
                "write",
                json!({"file": file, "content": "const value = 2;\n"}),
            ),
            &ctx,
        );
        assert!(written.success, "{written:?}");
        drop(steps);
        std::fs::write(&file, SAVED_EARLIER).unwrap();

        let undo = if safety {
            let args = if by_file {
                json!({"op": "undo", "path": file})
            } else {
                json!({"op": "undo"})
            };
            let translated =
                crate::subc_translate::subc_translate_owned("safety", args, file.parent().unwrap())
                    .unwrap();
            assert_eq!(translated.command, "undo");
            request(&translated.command, Value::Object(translated.args))
        } else {
            request(
                "undo",
                if by_file {
                    json!({"file": file})
                } else {
                    json!({})
                },
            )
        };
        let saved = file.clone();
        set_before_last_look(
            &file,
            Some(Arc::new(move || std::fs::write(&saved, SAVED).unwrap())),
        );
        let result = handle_undo(&undo, &ctx);
        set_before_last_look(&file, None);

        assert!(!result.success, "{result:?}");
        assert_eq!(result.data["code"], "file_changed_since_read");
        assert!(result.data.get("restored").is_none());
        assert!(result.data.get("backup_id").is_none());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), SAVED);
        let history = ctx
            .backup()
            .lock()
            .try_history(DEFAULT_SESSION_ID, &file)
            .unwrap();
        assert_eq!(history.len(), 1);
        assert!(history[0].external_change_checkpoint.is_none());

        let checkpoints = ctx.checkpoint().lock().list(DEFAULT_SESSION_ID).unwrap();
        assert_eq!(checkpoints.len(), 1, "{checkpoints:?}");
        let restored = crate::commands::restore_checkpoint::handle_restore_checkpoint(
            &request("restore_checkpoint", json!({"name": checkpoints[0].name})),
            &ctx,
        );
        assert!(restored.success, "{restored:?}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), SAVED_EARLIER);
    }
}

struct Fixture {
    _dir: tempfile::TempDir,
    file: PathBuf,
    ctx: AppContext,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let file = root.join("file.ts");
    std::fs::write(&file, ORIGINAL).unwrap();
    let ctx = crate::test_context(
        Box::new(crate::parser::TreeSitterProvider::new()),
        crate::config::Config {
            project_root: Some(root.clone()),
            format_on_edit: false,
            ..Default::default()
        },
    );
    {
        let mut backup = ctx.backup().lock();
        backup.set_storage_dir(root.join("backup"));
        backup.permit_temp_path_snapshots_for_test();
    }
    ctx.checkpoint()
        .lock()
        .set_storage_dir_for_harness(root.join("checkpoints"), crate::harness::Harness::Opencode);
    Fixture {
        _dir: dir,
        file,
        ctx,
    }
}

fn request(command: &str, params: Value) -> RawRequest {
    let mut request = params;
    request["id"] = json!(command);
    request["command"] = json!(command);
    serde_json::from_value(request).unwrap()
}

/// Undo by operation or by file, and expect the save to survive in a checkpoint.
fn undo_keeps_the_save(ctx: &AppContext, path: &Path, by_file: bool, what: &str) {
    let params = if by_file {
        json!({"file": path})
    } else {
        json!({})
    };
    let undo = handle_undo(&request("undo", params), ctx);
    assert!(undo.success, "{what}: {undo:?}");
    let checkpoint = undo.data["external_change_checkpoint"]
        .as_str()
        .unwrap_or_else(|| panic!("{what}: the save was not kept: {undo:?}"));
    let restored = crate::commands::restore_checkpoint::handle_restore_checkpoint(
        &request("restore_checkpoint", json!({"name": checkpoint})),
        ctx,
    );
    assert!(restored.success, "{what}: {restored:?}");
    assert_eq!(std::fs::read_to_string(path).unwrap(), SAVED, "{what}");
}

#[test]
fn undo_keeps_a_save_that_stopped_the_syntax_rollback() {
    for by_file in [false, true] {
        let Fixture { _dir, file, ctx } = fixture();
        let write = request(
            "write",
            json!({"file": file, "content": "const value = {;\n"}),
        );
        let saved_file = file.clone();
        let steps = FinishUndoSteps(&ctx);
        let response =
            aft_engine::test_bridge::search_misc::edit::with_before_syntax_rollback_for_test(
                move || std::fs::write(&saved_file, SAVED).unwrap(),
                || crate::commands::write::handle_write(&write, &ctx),
            );
        drop(steps);
        assert_eq!(
            response.data["rollback_skipped_reason"], "file_changed",
            "{response:?}"
        );

        undo_keeps_the_save(&ctx, &file, by_file, "rollback");
    }
}

#[test]
fn undo_keeps_a_save_made_after_the_mutation_and_before_the_request_ended() {
    type Handler = fn(&RawRequest, &AppContext) -> Response;
    let mutations: [(Handler, &str, Value); 5] = [
        (
            crate::commands::write::handle_write,
            "write",
            json!({"content": "const value = 2;\n"}),
        ),
        (
            crate::commands::edit_match::handle_edit_match,
            "edit_match",
            json!({"match": "1", "replacement": "2"}),
        ),
        (
            crate::commands::edit_match::handle_edit_match,
            "edit_match",
            json!({"op": "append", "append_content": "const more = 2;\n"}),
        ),
        (
            crate::commands::delete_file::handle_delete_file,
            "delete_file",
            json!({}),
        ),
        (
            crate::commands::move_file::handle_move_file,
            "move_file",
            json!({"destination": "moved.ts"}),
        ),
    ];
    for (handler, command, params) in &mutations {
        for by_file in [false, true] {
            let Fixture { _dir, file, ctx } = fixture();
            let mut params = params.clone();
            params["file"] = json!(file);
            let what = format!("{command} {params} by_file={by_file}");
            let touched = if *command == "move_file" {
                file.with_file_name("moved.ts")
            } else {
                file.clone()
            };
            let steps = FinishUndoSteps(&ctx);
            let response = handler(&request(command, params), &ctx);
            assert!(response.success, "{what}: {response:?}");
            std::fs::write(&touched, SAVED).unwrap();
            drop(steps);

            undo_keeps_the_save(&ctx, &touched, by_file, &what);
        }
    }
}
