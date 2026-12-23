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

/// `other` starts where `helper` starts in its own file, so its body used to be
/// inlined at the call to `helper`.
#[test]
fn inlining_a_reexported_function_is_refused_and_names_the_defining_file() {
    let (_dir, root) = project();
    let source = "export function other(n: number) {\n  return n * 100;\n}\nimport { helper } from './helper';\nexport { helper } from './helper';\nconst x = helper(2);\nconst y = other(3);\n";
    let index = put(&root, "index.ts", source);
    put(
        &root,
        "helper.ts",
        "export function helper(n: number) {\n  return n + 1;\n}\n",
    );
    let ctx = context(&root);
    let inline = |symbol: &str, line: u32| {
        super::inline_symbol::handle_inline_symbol(
            &request(
                "inline_symbol",
                json!({ "file": index, "symbol": symbol, "call_site_line": line }),
            ),
            &ctx,
        )
    };
    let response = inline("helper", 6);
    assert_eq!(text(&index), source, "{}", response.data);
    assert!(!response.success, "{}", response.data);
    assert_eq!(
        response.data["message"],
        "inline_symbol: index.ts only re-exports 'helper' from helper.ts. Nothing was changed; only a function defined in the same file can be inlined."
    );

    let response = inline("other", 7);
    assert!(response.success, "{}", response.data);
    assert!(text(&index).contains("3 * 100"), "{}", text(&index));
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

#[cfg(unix)]
fn patch(ctx: &AppContext, patch_text: &str) -> Response {
    super::apply_patch::handle_apply_patch(
        &request("apply_patch", json!({ "patch_text": patch_text })),
        ctx,
    )
}

#[cfg(unix)]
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
#[cfg(unix)]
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

// ── Glob edits ──────────────────────────────────────────────────────────────

fn glob_edit(ctx: &AppContext, pattern: &str) -> Response {
    super::edit_match::handle_edit_match(
        &request(
            "edit_match",
            json!({ "file": pattern, "match": "old-name", "replacement": "new-name", "replace_all": true }),
        ),
        ctx,
    )
}

fn reply_text(response: &Response) -> String {
    crate::subc_format::format_response("edit", response, false)
}

/// Creates each file with the text the edit looks for.
fn put_all(root: &Path, names: &[&str]) {
    for name in names {
        put(root, name, "old-name\n");
    }
}

fn changed(root: &Path, names: &[&str]) -> Vec<String> {
    names
        .iter()
        .filter(|name| text(&root.join(name)).contains("new-name"))
        .map(|name| name.to_string())
        .collect()
}

#[test]
fn glob_edit_leaves_git_data_and_ignored_files_alone_and_counts_them() {
    let (_dir, root) = project();
    put(&root, ".gitignore", "node_modules/\n*.log\n!keep.log\n");
    put(&root, "src/.gitignore", "generated.txt\n");
    put(&root, ".aftignore", "vendor/\n");
    let left_out = [
        ".git/HEAD",
        ".git/logs/HEAD",
        "src/nested/.git/config",
        "node_modules/pkg/readme.txt",
        "debug.log",
        "src/generated.txt",
        "vendor/lib.txt",
    ];
    // Hidden files, tracked build folders and re-included files are ordinary
    // project content.
    let edited = [
        "src/a.txt",
        "src/nested/b.txt",
        ".github/workflow.yml",
        "build/steps.txt",
        "keep.log",
    ];
    put_all(&root, &left_out);
    put_all(&root, &edited);
    // pnpm hard-links every package file to one store shared by all projects.
    let (_store_dir, store) = project();
    let stored = put(&store, "files/ab/cdef", "old-name\n");
    fs::hard_link(&stored, root.join("node_modules/pkg/linked.txt")).unwrap();

    let ctx = context(&root);
    let response = glob_edit(&ctx, "**/*");
    assert!(response.success, "{}", response.data);
    assert_eq!(changed(&root, &left_out), Vec::<String>::new());
    assert_eq!(text(&stored), "old-name\n");
    assert_eq!(changed(&root, &edited), edited);
    assert_eq!(response.data["ignored_files"], left_out.len() + 1);
    let reply = reply_text(&response);
    assert!(
        reply.starts_with("Edited 5 files (5 replacements).\n\nNot edited (.git or ignore rules): 8 matching files. Name an exact path to edit one."),
        "{reply}"
    );
}

#[test]
fn glob_edit_that_matches_only_ignored_files_says_so_and_an_exact_path_still_works() {
    let (_dir, root) = project();
    put(&root, ".gitignore", "dist/\n");
    let bundle = put(&root, "dist/bundle.js", "// old-name\n");
    let ctx = context(&root);
    let response = glob_edit(&ctx, "dist/*.js");
    assert!(!response.success, "{}", response.data);
    assert_eq!(text(&bundle), "// old-name\n");
    let reply = reply_text(&response);
    assert!(
        reply.ends_with("no files matched glob 'dist/*.js'\n\nNot edited (.git or ignore rules): 1 matching file. Name an exact path to edit one."),
        "{reply}"
    );

    let response = glob_edit(&ctx, bundle.to_str().unwrap());
    assert!(response.success, "{}", response.data);
    assert_eq!(text(&bundle), "// new-name\n");
}

/// A checkout kept in a folder its parent repository ignores is still a
/// project of its own, and a reply with nothing left out stays as it was.
#[test]
fn glob_edit_works_in_a_project_its_parent_repository_ignores() {
    let (_dir, parent) = project();
    fs::create_dir(parent.join(".git")).unwrap();
    put(&parent, ".gitignore", "checkouts/\n");
    let root = parent.join("checkouts/one");
    let file = put(&root, "src/a.txt", "old-name\n");
    let response = glob_edit(&context(&root), "**/*.txt");
    assert!(response.success, "{}", response.data);
    assert_eq!(text(&file), "new-name\n");
    assert!(response.data.get("ignored_files").is_none());
    assert_eq!(reply_text(&response), "Edited 1 file (1 replacement).");
}

/// `canonicalize` spells a Windows root `\\?\C:\...`, sessions use the plain
/// `C:\...`, and a pattern can carry either.
#[test]
fn glob_edit_works_with_a_resolved_and_a_plain_project_root() {
    let (dir, resolved) = project();
    put(&resolved, ".gitignore", "cache/\n");
    let names = ["src/a.txt", "cache/b.txt"];
    for root in [dir.path(), resolved.as_path()] {
        for pattern in [
            "**/*.txt".to_string(),
            root.join("**/*.txt").display().to_string(),
        ] {
            put_all(&resolved, &names);
            let response = glob_edit(&context(root), &pattern);
            assert!(response.success, "{pattern}: {}", response.data);
            assert_eq!(changed(&resolved, &names), ["src/a.txt"], "{pattern}");
            assert_eq!(response.data["ignored_files"], 1, "{pattern}");
        }
    }
}

/// Rules apply to the folder a pattern leads to, however it is spelled, and
/// outside the project the other repository's own rules apply.
#[cfg(unix)]
#[test]
fn glob_edit_follows_ignore_rules_through_links_and_outside_the_project() {
    let (_dir, base) = project();
    let root = base.join("project");
    put(&root, ".gitignore", "cache/\n");
    put_all(&root, &["src/a.txt", "cache/b.txt"]);
    std::os::unix::fs::symlink("src", root.join("linked-src")).unwrap();
    std::os::unix::fs::symlink("cache", root.join("linked-cache")).unwrap();
    let other = base.join("other");
    put(&other, ".gitignore", "cache/\n");
    put_all(
        &other,
        &["src/a.txt", "src/cache/b.txt", ".git/hooks/c.txt"],
    );
    let ctx = context(&root);

    assert!(glob_edit(&ctx, "linked-src/*.txt").success);
    assert_eq!(text(&root.join("src/a.txt")), "new-name\n");
    assert!(!glob_edit(&ctx, "linked-cache/*.txt").success);
    assert_eq!(text(&root.join("cache/b.txt")), "old-name\n");

    for pattern in ["../other/src/**/*.txt", "../other/.git/**/*.txt"] {
        let mut matched: Vec<PathBuf> = crate::walk_boundary::expand_glob_same_file_system(
            root.join(pattern).to_str().unwrap(),
        )
        .unwrap();
        matched.retain(|path| path.is_file());
        super::glob_edit_scope::drop_ignored_files(&root, &mut matched);
        let kept: Vec<_> = matched
            .iter()
            .map(|path| fs::canonicalize(path).unwrap())
            .collect();
        if pattern.contains(".git") {
            assert!(kept.is_empty(), "{kept:?}");
        } else {
            assert_eq!(kept, [other.join("src/a.txt")]);
        }
    }
}
