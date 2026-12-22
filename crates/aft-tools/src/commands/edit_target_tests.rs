//! Edits, replacements and moves must change the files the caller named and no
//! others, and must not strip anything from the files they do change.

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::config::Config;
use crate::context::AppContext;
use crate::parser::TreeSitterProvider;
use crate::protocol::{RawRequest, Response};

fn context(root: &Path) -> AppContext {
    crate::test_context(
        Box::new(TreeSitterProvider::new()),
        Config {
            project_root: Some(root.to_path_buf()),
            format_on_edit: false,
            ..Config::default()
        },
    )
}

fn project() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    (dir, root)
}

fn put(root: &Path, name: &str, content: impl AsRef<[u8]>) -> PathBuf {
    let path = root.join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, content).unwrap();
    path
}

fn request(command: &str, params: Value) -> RawRequest {
    RawRequest {
        id: format!("edit-target-{command}"),
        command: command.into(),
        lsp_hints: None,
        session_id: Some("edit-target".into()),
        params,
    }
}

fn text(path: &Path) -> String {
    fs::read_to_string(path).unwrap()
}

// ── Symbols that a file only re-exports ─────────────────────────────────────

const BARREL: &str = "export { a } from './a';\nexport { b } from './b';\nexport { helper } from './helper';\nexport { c } from './c';\n";

fn replace_symbol(ctx: &AppContext, file: &Path, symbol: &str, content: &str) -> Response {
    super::edit_symbol::handle_edit_symbol(
        &request(
            "edit_symbol",
            json!({ "file": file, "symbol": symbol, "operation": "replace", "content": content }),
        ),
        ctx,
    )
}

/// The defining file's line range would land on unrelated lines of the barrel.
#[test]
fn symbol_edit_through_a_reexport_is_refused_and_names_the_defining_file() {
    let (_dir, root) = project();
    let index = put(&root, "src/index.ts", BARREL);
    let helper = put(&root, "src/helper.ts", "export type helper = 'x' | 'y';\n");
    let ctx = context(&root);
    // The agent's own arguments, through the translator its calls take.
    let translated = crate::subc_translate::subc_translate(
        "edit",
        &json!({
            "path": "src/index.ts", "symbol": "helper",
            "content": "export type helper = 'x' | 'y' | 'z';",
        }),
        &root,
    )
    .unwrap_or_else(|_| panic!("edit arguments were refused"));
    let response = super::edit_symbol::handle_edit_symbol(
        &request(&translated.command, Value::Object(translated.args)),
        &ctx,
    );
    assert!(!response.success, "{}", response.data);
    assert_eq!(response.data["code"], "invalid_request");
    assert_eq!(
        response.data["message"],
        "edit: src/index.ts only re-exports 'helper'. Nothing was changed; edit 'helper' in src/helper.ts instead."
    );
    assert_eq!(text(&index), BARREL);
    assert_eq!(text(&helper), "export type helper = 'x' | 'y';\n");
}

/// The usual shape of an `index.ts`: the symbol sits deeper in its own file
/// than the barrel is long. A rename shows the name to use in that file.
#[test]
fn symbol_edit_through_a_renaming_reexport_names_the_original_symbol() {
    let (_dir, root) = project();
    let barrel = "export { formatDate as format } from './dates';\n";
    let index = put(&root, "index.ts", barrel);
    put(
        &root,
        "dates.ts",
        "const a = 1;\nconst b = 2;\nconst c = 3;\n\nexport function formatDate(d: Date): string {\n  return d.toISOString();\n}\n",
    );
    let response = replace_symbol(
        &context(&root),
        &index,
        "format",
        "export function format() {}",
    );
    assert_eq!(
        response.data["message"],
        "edit: index.ts only re-exports 'format'. Nothing was changed; edit 'formatDate' in dates.ts instead."
    );
    assert_eq!(text(&index), barrel);
}

/// A re-export can lead back to the requested file under another spelling of
/// its path. That is still the requested file, so the edit goes ahead.
#[test]
fn symbol_edit_through_a_differently_spelled_path_to_the_same_file_is_applied() {
    let (_dir, root) = project();
    let source = "export function helper() {\n  return 1;\n}\nexport { helper as alias } from '../src/index';\n";
    let index = put(&root, "src/index.ts", source);
    let edited = "export function helper() {\n  return 2;\n}";
    let ctx = context(&root);
    let response = replace_symbol(&ctx, &index, "alias", edited);
    assert!(response.success, "{}", response.data);
    assert_eq!(text(&index), source.replace("return 1", "return 2"));

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("src", root.join("linked")).unwrap();
        std::os::unix::fs::symlink("src/index.ts", root.join("entry.ts")).unwrap();
        for (requested, symbol) in [("linked/index.ts", "alias"), ("entry.ts", "helper")] {
            fs::write(&index, source).unwrap();
            let response = replace_symbol(&ctx, &root.join(requested), symbol, edited);
            assert!(response.success, "{requested}: {}", response.data);
            assert_eq!(text(&index), source.replace("return 1", "return 2"));
        }
    }
}

#[test]
fn symbol_move_through_a_reexport_is_refused_and_names_the_defining_file() {
    let (_dir, root) = project();
    let index = put(&root, "index.ts", BARREL);
    let helper = put(&root, "helper.ts", "export type helper = 'x' | 'y';\n");
    let response = super::move_symbol::handle_move_symbol(
        &request(
            "move_symbol",
            json!({ "file": index, "symbol": "helper", "destination": root.join("new.ts") }),
        ),
        &context(&root),
    );
    assert!(!response.success, "{}", response.data);
    assert_eq!(
        response.data["message"],
        "move_symbol: index.ts only re-exports 'helper'. Nothing was changed; move 'helper' from helper.ts instead."
    );
    assert_eq!(text(&index), BARREL);
    assert_eq!(text(&helper), "export type helper = 'x' | 'y';\n");
    assert!(!root.join("new.ts").exists());
}

// ── Globs that cannot be used ───────────────────────────────────────────────

fn ast_replace(ctx: &AppContext, globs: Value) -> Response {
    super::ast_replace::handle_ast_replace(
        &request(
            "ast_replace",
            json!({
                "pattern": "console.log($MSG)", "rewrite": "logger.info($MSG)",
                "lang": "typescript", "globs": globs, "dry_run": false,
            }),
        ),
        ctx,
    )
}

fn ast_search(ctx: &AppContext, globs: Value) -> Response {
    super::ast_search::handle_ast_search(
        &request(
            "ast_search",
            json!({ "pattern": "console.log($MSG)", "lang": "typescript", "globs": globs }),
        ),
        ctx,
    )
}

/// Dropping the include glob rewrote the whole project; dropping the exclude
/// glob rewrote the excluded folder. A glob starting with `#` was dropped as a
/// comment.
#[test]
fn ast_tools_refuse_a_glob_they_cannot_use_and_name_it() {
    let (_dir, root) = project();
    let page = put(&root, "app/[user-id]/page.ts", "console.log(1);\n");
    let charge = put(&root, "billing/charge.ts", "console.log(2);\n");
    let ctx = context(&root);
    for (globs, named, reason) in [
        (
            json!(["app/[user-id]/**"]),
            "app/[user-id]/**",
            "invalid range; 'r' > 'i'",
        ),
        (
            json!(["!app/[user-id]/**"]),
            "!app/[user-id]/**",
            "invalid range; 'r' > 'i'",
        ),
        (
            json!(["billing/**", "app/[user-id]/**"]),
            "app/[user-id]/**",
            "invalid range; 'r' > 'i'",
        ),
        (
            json!(["#app/**"]),
            "#app/**",
            "a leading # starts a comment",
        ),
    ] {
        for (tool, response) in [
            ("ast_replace", ast_replace(&ctx, globs.clone())),
            ("ast_search", ast_search(&ctx, globs.clone())),
        ] {
            assert!(!response.success, "{tool} {globs}: {}", response.data);
            assert_eq!(response.data["code"], "invalid_request");
            assert_eq!(
                response.data["message"],
                format!("{tool}: invalid glob '{named}': {reason}. No files were searched. To match [, ] or # literally, escape it with a backslash, or put the folder in paths.")
            );
        }
    }
    assert_eq!(text(&page), "console.log(1);\n");
    assert_eq!(text(&charge), "console.log(2);\n");
}

/// The two ways the refusal suggests must work, and a blank entry still means
/// no glob.
#[test]
fn ast_tools_reach_a_bracketed_folder_by_escaped_glob_or_path() {
    let (_dir, root) = project();
    let page = put(&root, "app/[user-id]/page.ts", "console.log(1);\n");
    let charge = put(&root, "billing/charge.ts", "console.log(2);\n");
    let ctx = context(&root);

    let response = ast_replace(&ctx, json!([r"app/\[user-id\]/**"]));
    assert!(response.success, "{}", response.data);
    assert_eq!(text(&page), "logger.info(1);\n");
    assert_eq!(text(&charge), "console.log(2);\n");

    fs::write(&page, "console.log(1);\n").unwrap();
    let response = super::ast_replace::handle_ast_replace(
        &request(
            "ast_replace",
            json!({
                "pattern": "console.log($MSG)", "rewrite": "logger.info($MSG)",
                "lang": "typescript", "paths": [root.join("app/[user-id]")], "dry_run": false,
            }),
        ),
        &ctx,
    );
    assert!(response.success, "{}", response.data);
    assert_eq!(text(&page), "logger.info(1);\n");
    assert_eq!(text(&charge), "console.log(2);\n");

    let response = ast_search(&ctx, json!([""]));
    assert!(response.success, "{}", response.data);
    assert_eq!(response.data["total_matches"], 1, "{}", response.data);
}

// ── Moves keep the source's mode ────────────────────────────────────────────

fn patch(ctx: &AppContext, patch_text: &str) -> Response {
    super::apply_patch::handle_apply_patch(
        &request("apply_patch", json!({ "patch_text": patch_text })),
        ctx,
    )
}

fn hashline_context(root: &Path) -> AppContext {
    let ctx = context(root);
    let registration = ctx.hashline_bindings().register(
        root,
        "edit-target".to_string(),
        crate::hashline::integration::RegistrationRequest {
            configured_enabled: true,
            edit_slot_survives: true,
            read_slot_survives: true,
        },
    );
    assert!(registration.effective);
    ctx
}

/// Reads `name` for its tag, then sends a patch with one section of `body`.
fn hashline_edit(ctx: &AppContext, root: &Path, name: &str, body: &str) -> Response {
    let read = request(
        "read",
        json!({ "file": root.join(name), "_hashline_requested_path": name }),
    );
    let response = super::read::handle_read(&read, ctx);
    let tag = response.data["hashline_tag"]
        .as_str()
        .unwrap_or_else(|| panic!("no tag: {}", response.data));
    super::hashline::handle_edit(
        &request(
            "hashline_edit",
            json!({ "patch": format!("*** Begin Patch\n[{name}#{tag}]\n{body}\n*** End Patch") }),
        ),
        ctx,
    )
}

#[cfg(unix)]
fn mode(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path).unwrap().permissions().mode() & 0o7777
}

#[cfg(unix)]
fn chmod(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

/// Source mode, and the mode the moved file must have. Set-user-ID and
/// set-group-ID are not carried to a file whose content may have changed.
#[cfg(unix)]
const MOVED_MODES: [(u32, u32); 4] = [
    (0o755, 0o755),
    (0o600, 0o600),
    (0o644, 0o644),
    (0o6755, 0o755),
];

#[cfg(unix)]
#[test]
fn patch_move_keeps_the_source_mode_without_set_id_bits() {
    let (_dir, root) = project();
    let ctx = context(&root);
    for (before, after) in MOVED_MODES {
        let source = put(&root, "run.sh", "#!/bin/sh\necho one\n");
        chmod(&source, before);
        let moved = root.join(format!("bin/{before:o}.sh"));
        let response = patch(
            &ctx,
            &format!("*** Begin Patch\n*** Update File: run.sh\n*** Move to: bin/{before:o}.sh\n@@\n-echo one\n+echo two\n*** End Patch"),
        );
        assert!(response.success, "{}", response.data);
        assert_eq!(text(&moved), "#!/bin/sh\necho two\n");
        assert!(!source.exists());
        assert_eq!(mode(&moved), after, "from {before:o}: {:o}", mode(&moved));
        assert!(
            !response.data.to_string().contains("access_not_kept"),
            "{}",
            response.data
        );
    }
}

#[cfg(unix)]
#[test]
fn hashline_move_keeps_the_source_mode_without_set_id_bits() {
    let (_dir, root) = project();
    let ctx = hashline_context(&root);
    for (before, after) in MOVED_MODES {
        let source = put(&root, "run.sh", "#!/bin/sh\necho one\n");
        chmod(&source, before);
        let moved = root.join(format!("{before:o}.sh"));
        let response = hashline_edit(&ctx, &root, "run.sh", &format!("MV {before:o}.sh"));
        assert!(response.success, "{}", response.data);
        assert!(!source.exists());
        assert_eq!(mode(&moved), after, "from {before:o}: {:o}", mode(&moved));
    }
}

// ── Hashline MV and REM on a symlink ────────────────────────────────────────

#[cfg(unix)]
#[test]
fn hashline_refuses_to_move_or_remove_a_symlink() {
    let (_dir, root) = project();
    let target = put(&root, "real/data.txt", "one\n");
    let link = root.join("link.txt");
    std::os::unix::fs::symlink("real/data.txt", &link).unwrap();
    let ctx = hashline_context(&root);
    for (body, action) in [
        ("MV moved.txt", "move"),
        ("PUT 1:\n+two\nMV moved.txt", "move"),
        ("REM", "delete"),
    ] {
        let response = hashline_edit(&ctx, &root, "link.txt", body);
        assert!(!response.success, "{body}: {}", response.data);
        assert_eq!(
            response.data["message"],
            format!("edit: refusing to {action} symlink 'link.txt'; symlink undo is not supported")
        );
        assert_eq!(text(&target), "one\n");
        assert_eq!(fs::read_link(&link).unwrap(), Path::new("real/data.txt"));
        assert!(!root.join("moved.txt").exists());
    }
}

/// Only the last part of the path decides: a file inside a linked folder can
/// be moved and removed, and a link's content can be edited through it.
#[cfg(unix)]
#[test]
fn hashline_still_edits_through_a_link_and_moves_files_in_a_linked_folder() {
    let (_dir, root) = project();
    let target = put(&root, "real/data.txt", "one\n");
    let link = root.join("link.txt");
    std::os::unix::fs::symlink("real/data.txt", &link).unwrap();
    std::os::unix::fs::symlink("real", root.join("folder")).unwrap();
    let ctx = hashline_context(&root);

    let response = hashline_edit(&ctx, &root, "link.txt", "PUT 1:\n+two");
    assert!(response.success, "{}", response.data);
    assert_eq!(text(&target), "two\n");
    assert_eq!(fs::read_link(&link).unwrap(), Path::new("real/data.txt"));

    let response = hashline_edit(&ctx, &root, "folder/data.txt", "MV folder/moved.txt");
    assert!(response.success, "{}", response.data);
    assert!(!target.exists());
    assert_eq!(text(&root.join("real/moved.txt")), "two\n");

    let response = hashline_edit(&ctx, &root, "folder/moved.txt", "REM");
    assert!(response.success, "{}", response.data);
    assert!(!root.join("real/moved.txt").exists());
}
