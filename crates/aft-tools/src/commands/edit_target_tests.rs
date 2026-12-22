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
