//! Edits through a link to a file, and their undo. The link stays a link, and
//! undo puts back the text of the file that the link leads to.

use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use aft_engine::test_bridge::search_misc::BackupStoreTestExt as _;
use serde_json::{json, Value};

use super::undo::{handle_undo, handle_undo_preview};
use crate::context::AppContext;
use crate::protocol::{RawRequest, Response};

const BEFORE: &str = "function value() {\n  return 1;\n}\n";

struct Fixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
    target: PathBuf,
    link: PathBuf,
    ctx: AppContext,
}

fn start(root: &Path) -> AppContext {
    let ctx = crate::test_context(
        Box::new(crate::parser::TreeSitterProvider::new()),
        crate::config::Config {
            project_root: Some(root.to_path_buf()),
            format_on_edit: false,
            ..Default::default()
        },
    );
    {
        let mut backup = ctx.backup().lock();
        backup.set_storage_dir(root.join("state/backup"));
        backup.permit_temp_path_snapshots_for_test();
    }
    ctx.checkpoint().lock().set_storage_dir_for_harness(
        root.join("state/checkpoints"),
        crate::harness::Harness::Opencode,
    );
    ctx
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let target = root.join("agents.ts");
    let link = root.join("claude.ts");
    std::fs::write(&target, BEFORE).unwrap();
    symlink("agents.ts", &link).unwrap();
    Fixture {
        ctx: start(&root),
        _dir: dir,
        root,
        target,
        link,
    }
}

fn request(command: &str, mut params: Value) -> RawRequest {
    params["id"] = json!(command);
    params["command"] = json!(command);
    serde_json::from_value(params).unwrap()
}

fn text(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap()
}

type Handler = fn(&RawRequest, &AppContext) -> Response;

/// Every plain editor with one file, with a call that changes `file`.
fn editors(file: &Path) -> Vec<(&'static str, Handler, Value)> {
    let editors: [(&str, Handler, Value); 5] = [
        (
            "write",
            super::write::handle_write,
            json!({"file": file, "content": "const other = 2;\n"}),
        ),
        (
            "edit_match",
            super::edit_match::handle_edit_match,
            json!({"file": file, "match": "return 1", "replacement": "return 2"}),
        ),
        (
            "append",
            super::edit_match::handle_edit_match,
            json!({"file": file, "op": "append", "append_content": "value();\n"}),
        ),
        (
            "batch",
            super::batch::handle_batch,
            json!({"file": file, "edits": [{"match": "return 1", "replacement": "return 2"}]}),
        ),
        (
            "edit_symbol",
            super::edit_symbol::handle_edit_symbol,
            json!({"file": file, "symbol": "value", "operation": "replace",
                "content": "function value() {\n  return 2;\n}"}),
        ),
    ];
    editors.into()
}

/// Run an editor as the dispatcher does, which notes what the step left.
fn run(ctx: &AppContext, (command, handler, params): (&str, Handler, Value)) -> Response {
    let response = handler(&request(command, params), ctx);
    assert!(response.success, "{command}: {response:?}");
    ctx.backup().lock().finish_undo_steps();
    response
}

fn undo(ctx: &AppContext, params: Value) -> Response {
    handle_undo(&request("undo", params), ctx)
}

#[test]
fn undo_puts_back_the_text_that_an_edit_through_a_link_replaced() {
    for index in 0..editors(Path::new("")).len() {
        for restarted in [false, true] {
            for by in ["operation", "link", "target"] {
                let f = fixture();
                let editor = editors(&f.link).swap_remove(index);
                let case = format!("{} by {by}, restarted: {restarted}", editor.0);
                let response = run(&f.ctx, editor);
                assert_eq!(response.data["file"], json!(f.link), "{case}");
                assert_ne!(text(&f.target), BEFORE, "{case}");
                let ctx = if restarted {
                    drop(f.ctx);
                    start(&f.root)
                } else {
                    f.ctx
                };
                let params = match by {
                    "operation" => json!({}),
                    "link" => json!({"file": f.link}),
                    _ => json!({"file": f.target}),
                };
                let preview = handle_undo_preview(&request("undo_preview", params.clone()), &ctx);
                assert_eq!(preview.data["paths"], json!([f.target]), "{case}");

                let undone = undo(&ctx, params);

                assert!(undone.success, "{case}: {undone:?}");
                assert_eq!(text(&f.target), BEFORE, "{case}");
                assert_eq!(std::fs::read_link(&f.link).unwrap(), Path::new("agents.ts"));
            }
        }
    }
}

/// The link and its target both match, but they are one file.
#[test]
fn edits_of_several_files_change_a_linked_file_once() {
    let editors: [(&str, Handler, Value); 2] = [
        (
            "edit_match",
            super::edit_match::handle_edit_match,
            json!({"file": "*.ts", "match": "return 1", "replacement": "return 2"}),
        ),
        (
            "ast_replace",
            super::ast_replace::handle_ast_replace,
            json!({"pattern": "return 1", "rewrite": "return 2", "lang": "typescript",
                "paths": ["claude.ts", "."], "dry_run": false}),
        ),
    ];
    for editor in editors {
        let f = fixture();
        let command = editor.0;
        let response = run(&f.ctx, editor);
        assert_eq!(response.data["total_files"], 1, "{command}: {response:?}");
        assert_eq!(response.data["total_replacements"], 1, "{command}");
        assert_eq!(text(&f.target), BEFORE.replace("return 1", "return 2"));

        let undone = undo(&f.ctx, json!({}));
        assert!(undone.success, "{command}: {undone:?}");
        assert_eq!(text(&f.target), BEFORE, "{command}");
        assert!(f.link.is_symlink(), "{command}");
        let again = undo(&f.ctx, json!({}));
        assert!(!again.success, "{command}: one call left two steps");
    }
}

#[test]
fn an_edit_through_a_link_without_a_target_is_refused() {
    for index in 0..editors(Path::new("")).len() {
        let f = fixture();
        std::fs::remove_file(&f.target).unwrap();
        let (command, handler, params) = editors(&f.link).swap_remove(index);
        let response = handler(&request(command, params), &f.ctx);
        assert_eq!(response.data["code"], "dangling_symlink", "{command}");
        assert_eq!(
            response.data["message"],
            format!(
                "Cannot write through dangling symlink '{}'. Write to the target path instead.",
                f.link.display()
            )
        );
        assert!(!f.target.exists(), "{command}");
        assert!(f.link.is_symlink(), "{command}");
        assert_eq!(undo(&f.ctx, json!({})).data["code"], "no_undo_history");
    }
}

#[test]
fn apply_patch_refuses_a_dangling_symlink() {
    let f = fixture();
    std::fs::remove_file(&f.target).unwrap();
    let patch = format!(
        "*** Begin Patch\n*** Add File: {}\n+created\n*** End Patch",
        f.link.display()
    );
    let response = super::apply_patch::handle_apply_patch(
        &request("apply_patch", json!({ "patch_text": patch })),
        &f.ctx,
    );

    assert!(!response.success, "{}", response.data);
    assert_eq!(response.data["code"], "dangling_symlink");
    assert!(f.link.is_symlink());
    assert!(!f.target.exists());
    assert_eq!(undo(&f.ctx, json!({})).data["code"], "no_undo_history");
}

/// Save each path itself, even if it is a link, as older versions did, and then
/// write to it.
fn edit_as_older_versions_did(ctx: &AppContext, session: &str, paths: &[&Path]) {
    let mut backup = ctx.backup().lock();
    for path in paths {
        backup
            .snapshot_with_op(session, path, "older edit", Some("older-op"))
            .unwrap();
        std::fs::write(path, "newer text\n").unwrap();
    }
    backup.record_post_mutation_states();
}

#[test]
fn undo_says_that_an_older_step_holds_only_the_link_and_goes_on_below_it() {
    for by_file in [false, true] {
        let f = fixture();
        let params = if by_file {
            json!({"file": f.link})
        } else {
            json!({})
        };
        run(&f.ctx, editors(&f.target).swap_remove(1));
        let session = request("undo", json!({})).session().to_owned();
        edit_as_older_versions_did(&f.ctx, &session, &[&f.link]);

        let preview = handle_undo_preview(&request("undo_preview", params.clone()), &f.ctx);
        assert_eq!(preview.data["undo_unavailable"], true, "{preview:?}");
        assert_eq!(preview.data["backup_skipped_reason"], "link_only");
        let refused = undo(&f.ctx, params.clone());
        assert!(!refused.success, "{refused:?}");
        assert_eq!(refused.data["code"], "no_undo_history");
        assert_eq!(
            refused.data["message"],
            "undo is unavailable for this change because its backup snapshot was skipped (link_only)"
        );
        assert_eq!(text(&f.target), "newer text\n");
        assert!(f.link.is_symlink());

        // The step below was saved for the file itself.
        let undone = undo(&f.ctx, params);
        assert!(undone.success, "{undone:?}");
        assert_eq!(text(&f.target), BEFORE);
    }
}

#[test]
fn undo_of_several_files_names_the_one_with_only_a_link_saved() {
    let f = fixture();
    let other = f.root.join("other.ts");
    std::fs::write(&other, "other before\n").unwrap();
    let session = request("undo", json!({})).session().to_owned();
    edit_as_older_versions_did(&f.ctx, &session, &[&f.link, &other]);

    let undone = undo(&f.ctx, json!({}));

    assert!(undone.success, "{undone:?}");
    assert_eq!(undone.data["restored_count"], 1);
    assert_eq!(undone.data["restored"][0]["path"], json!(other));
    assert_eq!(
        undone.data["warnings"],
        json!([format!(
            "{}: undo unavailable because backup was skipped (link_only)",
            f.link.display()
        )])
    );
    assert_eq!(text(&other), "other before\n");
    assert_eq!(text(&f.target), "newer text\n");
}

#[test]
fn undo_still_brings_back_a_link_that_was_deleted() {
    let f = fixture();
    run(
        &f.ctx,
        (
            "delete_file",
            super::delete_file::handle_delete_file,
            json!({"file": f.link}),
        ),
    );
    assert!(!f.link.is_symlink());
    let undone = undo(&f.ctx, json!({"file": f.link}));
    assert!(undone.success, "{undone:?}");
    assert_eq!(std::fs::read_link(&f.link).unwrap(), Path::new("agents.ts"));
    assert_eq!(text(&f.target), BEFORE);
}
