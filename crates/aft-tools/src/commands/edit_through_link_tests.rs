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
            "undo is unavailable for this change: an older version of AFT made it through a link and saved only the link, not the text"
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
            "{}: undo unavailable for this change: an older version of AFT made it through a link and saved only the link, not the text",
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

fn save(ctx: &AppContext, files: Value) -> Response {
    let request = request("checkpoint", json!({"name": "before", "files": files}));
    super::checkpoint::handle_checkpoint(&request, ctx)
}

/// Restore the checkpoint, and check first that the preview, from which the
/// plugins ask the person, names the same files.
fn restore(ctx: &AppContext, mut scope: Value) -> Response {
    scope["name"] = json!("before");
    let preview = super::checkpoint::handle_checkpoint_paths(
        &request("checkpoint_paths", scope.clone()),
        ctx,
    );
    let restored = super::restore_checkpoint::handle_restore_checkpoint(
        &request("restore_checkpoint", scope),
        ctx,
    );
    assert_eq!(
        sorted(&preview.data["paths"]),
        sorted(&restored.data["paths"])
    );
    restored
}

fn sorted(paths: &Value) -> Vec<String> {
    let mut paths: Vec<_> = paths
        .as_array()
        .unwrap()
        .iter()
        .map(|path| path.as_str().unwrap().to_owned())
        .collect();
    paths.sort();
    paths
}

#[test]
fn a_checkpoint_of_a_link_brings_back_the_text_behind_it() {
    for restarted in [false, true] {
        for by_link in [false, true] {
            let case = format!("by link: {by_link}, restarted: {restarted}");
            let f = fixture();
            let both = json!([f.target, f.link]);
            let saved = save(&f.ctx, json!([f.link]));
            assert!(saved.success, "{case}: {saved:?}");
            assert_eq!(saved.data["paths"], both, "{case}");
            assert_eq!(saved.data["requested_count"], saved.data["file_count"]);
            run(&f.ctx, editors(&f.link).swap_remove(1));
            assert_ne!(text(&f.target), BEFORE, "{case}");
            let ctx = if restarted {
                drop(f.ctx);
                start(&f.root)
            } else {
                f.ctx
            };

            let restored = restore(
                &ctx,
                if by_link {
                    json!({"file": f.link})
                } else {
                    json!({})
                },
            );

            assert!(restored.success, "{case}: {restored:?}");
            assert_eq!(sorted(&restored.data["paths"]), sorted(&both), "{case}");
            assert_eq!(restored.data["unchanged"], json!([f.link]), "{case}");
            assert_eq!(text(&f.target), BEFORE, "{case}");
            assert_eq!(std::fs::read_link(&f.link).unwrap(), Path::new("agents.ts"));
        }
    }
}

/// The checkpoint knows where the link led, whatever stands there today.
#[test]
fn a_restored_link_leads_to_its_old_text_again() {
    let f = fixture();
    let other = f.root.join("other.ts");
    std::fs::write(&other, "other\n").unwrap();
    assert!(save(&f.ctx, json!([f.link])).success);
    for path in [&f.link, &f.target] {
        std::fs::remove_file(path).unwrap();
        symlink("other.ts", path).unwrap();
    }

    let restored = restore(&f.ctx, json!({"files": [f.link]}));

    assert!(restored.success, "{restored:?}");
    assert_eq!(std::fs::read_link(&f.link).unwrap(), Path::new("agents.ts"));
    assert!(!f.target.is_symlink());
    assert_eq!(text(&f.target), BEFORE);
    assert_eq!(text(&other), "other\n");
}

#[test]
fn a_checkpoint_of_a_link_without_text_behind_it_holds_the_link() {
    let f = fixture();
    let folder = f.root.join("folder");
    std::fs::create_dir(&folder).unwrap();
    for target in ["folder", "missing.ts"] {
        std::fs::remove_file(&f.link).unwrap();
        symlink(target, &f.link).unwrap();
        let saved = save(&f.ctx, json!([f.link]));
        assert!(saved.success, "{target}: {saved:?}");
        assert_eq!(saved.data["paths"], json!([f.link]), "{target}");
        std::fs::remove_file(&f.link).unwrap();
        let restored = restore(&f.ctx, json!({"file": f.link}));
        assert!(restored.success, "{target}: {restored:?}");
        assert_eq!(std::fs::read_link(&f.link).unwrap(), Path::new(target));
    }
}

/// Up to AFT 0.75 a checkpoint of a link held only the link.
#[test]
fn an_older_checkpoint_of_only_the_link_still_restores() {
    let f = fixture();
    let session = request("checkpoint", json!({})).session().to_owned();
    f.ctx
        .checkpoint()
        .lock()
        .create_for_files(&session, "before", vec![f.link.clone()])
        .unwrap();
    std::fs::remove_file(&f.link).unwrap();
    let restored = restore(&f.ctx, json!({"file": f.link}));
    assert!(restored.success, "{restored:?}");
    assert_eq!(restored.data["paths"], json!([f.link]));
    assert_eq!(std::fs::read_link(&f.link).unwrap(), Path::new("agents.ts"));
}

#[test]
fn a_checkpoint_of_both_entries_restores_only_the_named_link() {
    for legacy in [true, false] {
        let f = fixture();
        let saved = if legacy {
            let session = request("checkpoint", json!({})).session().to_owned();
            f.ctx
                .checkpoint()
                .lock()
                .create_for_files(&session, "before", vec![f.link.clone(), f.target.clone()])
                .unwrap()
                .file_count
        } else {
            let saved = save(&f.ctx, json!([f.link, f.target]));
            assert!(saved.success, "{saved:?}");
            saved.data["file_count"].as_u64().unwrap() as usize
        };
        assert_eq!(saved, 2);
        drop(f.ctx);
        let ctx = start(&f.root);
        std::fs::write(&f.target, "newer text\n").unwrap();
        std::fs::remove_file(&f.link).unwrap();
        symlink("other.ts", &f.link).unwrap();

        let restored = restore(&ctx, json!({"file": f.link}));

        assert!(restored.success, "{restored:?}");
        assert_eq!(restored.data["paths"], json!([f.link]));
        assert_eq!(std::fs::read_link(&f.link).unwrap(), Path::new("agents.ts"));
        assert_eq!(text(&f.target), "newer text\n");
    }
}

#[test]
fn a_checkpoint_of_a_link_is_refused_where_an_edit_through_it_is() {
    let f = fixture();
    let outside = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(outside.path(), BEFORE).unwrap();
    std::fs::remove_file(&f.link).unwrap();
    symlink(outside.path(), &f.link).unwrap();
    f.ctx.update_config(|config| {
        config.file_access.outside_project = aft_base::config::OutsideProject::Refuse;
    });
    let (command, handler, params) = editors(&f.link).swap_remove(1);
    let edited = handler(&request(command, params), &f.ctx);
    assert!(!edited.success, "{edited:?}");

    let saved = save(&f.ctx, json!([f.target, f.link]));

    assert!(!saved.success, "{saved:?}");
    assert_eq!(saved.data, edited.data);
}

/// `app.ts` leads to `store/3f2a`, whose own name tells no language. The
/// project's prettier adds a line with the file name it was given.
fn unnamed_target() -> Fixture {
    let mut f = fixture();
    let store = f.root.join("store");
    std::fs::create_dir(&store).unwrap();
    f.target = store.join("3f2a");
    f.link = f.root.join("app.ts");
    std::fs::write(&f.target, BEFORE).unwrap();
    symlink("store/3f2a", &f.link).unwrap();
    let bin = f.root.join("node_modules/.bin");
    std::fs::create_dir_all(&bin).unwrap();
    crate::executable_cache::write_executable(
        &bin.join("prettier"),
        b"#!/bin/sh\ncat\necho \"// $2\"\n",
    )
    .unwrap();
    f.ctx.update_config(|config| {
        config.formatter = [("typescript".to_owned(), "prettier".to_owned())].into();
        config.formatter_timeout_secs = 60;
    });
    f
}

#[test]
fn a_link_tells_the_language_of_a_file_whose_own_name_does_not() {
    for index in 0..editors(Path::new("")).len() {
        let f = unnamed_target();
        f.ctx.update_config(|config| config.format_on_edit = true);
        let editor = editors(&f.link).swap_remove(index);
        let command = editor.0;

        let response = run(&f.ctx, editor);

        assert_eq!(response.data["syntax_valid"], true, "{command}");
        assert_eq!(response.data["formatted"], true, "{command}: {response:?}");
        // The formatter gets the link's name, but looks for settings from the
        // folder of the file itself.
        let line = format!("// {}\n", f.root.join("store/app.ts").display());
        assert!(text(&f.target).contains(&line), "{command}");
        assert!(f.link.is_symlink(), "{command}");
        assert!(undo(&f.ctx, json!({"file": f.link})).success, "{command}");
        assert_eq!(text(&f.target), BEFORE, "{command}");
    }
}

#[test]
fn a_change_that_breaks_the_language_of_the_link_is_taken_back() {
    let editors: [(&str, Handler, Value); 2] = [
        (
            "write",
            super::write::handle_write,
            json!({"file": "app.ts", "content": "const broken = {;\n"}),
        ),
        (
            "batch",
            super::batch::handle_batch,
            json!({"file": "app.ts", "edits": [{"match": "return 1;", "replacement": "return {;"}]}),
        ),
    ];
    for editor in editors {
        let f = unnamed_target();
        let command = editor.0;
        let response = run(&f.ctx, editor);
        assert_eq!(response.data["rolled_back"], true, "{command}");
        assert_eq!(text(&f.target), BEFORE, "{command}");
    }
    let several_files: [(&str, &str, Handler, Value); 2] = [
        (
            "syntax_invalid",
            "edit_match",
            super::edit_match::handle_edit_match,
            json!({"file": "app*.ts", "match": "return 1;", "replacement": "return {;"}),
        ),
        (
            "invalid_rewrite",
            "ast_replace",
            super::ast_replace::handle_ast_replace,
            json!({"pattern": "return 1", "rewrite": "return {", "lang": "typescript",
                "paths": ["app.ts"], "dry_run": false}),
        ),
    ];
    for (code, command, handler, params) in several_files {
        let f = unnamed_target();
        let response = handler(&request(command, params), &f.ctx);
        assert_eq!(response.data["code"], code, "{command}: {response:?}");
        assert_eq!(text(&f.target), BEFORE, "{command}");
    }
}

#[test]
fn a_patch_through_a_link_is_formatted_and_checked() {
    let f = unnamed_target();
    f.ctx.update_config(|config| config.format_on_edit = true);
    let patch = |line: &str| {
        let text = format!(
            "*** Begin Patch\n*** Update File: app.ts\n@@\n-  return 1;\n+  {line}\n*** End Patch"
        );
        super::apply_patch::handle_apply_patch(
            &request("apply_patch", json!({ "patch_text": text })),
            &f.ctx,
        )
    };

    let broken = patch("return {;");
    assert!(
        broken
            .data
            .to_string()
            .contains("produced invalid syntax (rolled back)"),
        "{broken:?}"
    );
    assert_eq!(text(&f.target), BEFORE);

    let patched = patch("return 2;");
    assert!(patched.success, "{patched:?}");
    let line = format!("// {}\n", f.root.join("store/app.ts").display());
    let after = text(&f.target);
    assert!(
        after.contains("return 2;") && after.contains(&line),
        "{after}"
    );
    assert!(f.link.is_symlink());
}

/// Other files import both modules by the names of their links, so the moved
/// symbol is imported by such a name too.
#[test]
fn a_symbol_moves_between_files_that_only_their_links_name() {
    let f = unnamed_target();
    let moved_to = f.root.join("store/9b1c");
    let consumer = f.root.join("main.ts");
    std::fs::write(
        &f.target,
        "export function value() {\n  return 1;\n}\n\nexport const rest = 2;\n",
    )
    .unwrap();
    std::fs::write(&moved_to, "export const kept = 1;\n").unwrap();
    symlink("store/9b1c", f.root.join("other.ts")).unwrap();
    std::fs::write(&consumer, "import { value } from './app';\nvalue();\n").unwrap();

    let params = json!({"file": "app.ts", "symbol": "value", "destination": "other.ts"});
    let moved = super::move_symbol::handle_move_symbol(&request("move_symbol", params), &f.ctx);

    assert!(moved.success, "{moved:?}");
    for result in moved.data["results"].as_array().unwrap() {
        assert_eq!(result["syntax_valid"], true, "{moved:?}");
    }
    assert!(!text(&f.target).contains("value"));
    assert!(text(&moved_to).contains("export function value()"));
    assert!(text(&consumer).contains("from './other'"));
    assert!(f.link.is_symlink() && f.root.join("other.ts").is_symlink());
}

/// The target's own extension counts, whatever the link is called.
#[test]
fn a_file_with_an_extension_keeps_its_language_behind_any_link() {
    let f = unnamed_target();
    let link = f.root.join("notes.md");
    symlink("agents.ts", &link).unwrap();
    let written = run(
        &f.ctx,
        (
            "write",
            super::write::handle_write,
            json!({"file": link, "content": "# A note, not a script\n"}),
        ),
    );
    assert_eq!(written.data["rolled_back"], true, "{written:?}");
    assert_eq!(text(&f.root.join("agents.ts")), BEFORE);
}
