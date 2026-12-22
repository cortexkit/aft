//! What `edit`, `apply_patch` and `ast_grep_replace` leave in the file and say
//! in their reply, checked through the command handlers.

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::config::Config;
use crate::context::AppContext;
use crate::parser::TreeSitterProvider;
use crate::protocol::{RawRequest, Response};

fn config(root: &Path) -> Config {
    Config {
        project_root: Some(root.to_path_buf()),
        format_on_edit: false,
        ..Config::default()
    }
}

fn context(config: Config) -> AppContext {
    crate::test_context(Box::new(TreeSitterProvider::new()), config)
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
        id: format!("edit-behavior-{command}"),
        command: command.into(),
        lsp_hints: None,
        session_id: Some("edit-behavior".into()),
        params,
    }
}

fn text(path: &Path) -> String {
    fs::read_to_string(path).unwrap()
}

fn patch(ctx: &AppContext, patch_text: &str) -> Response {
    super::apply_patch::handle_apply_patch(
        &request("apply_patch", json!({ "patch_text": patch_text })),
        ctx,
    )
}

fn batch(ctx: &AppContext, file: &Path, edit: Value) -> Response {
    super::batch::handle_batch(
        &request("batch", json!({ "file": file, "edits": [edit] })),
        ctx,
    )
}

/// The text the agent sees for a reply of the tool `name`.
fn reply_text(name: &str, response: &Response) -> String {
    crate::subc_format::format_response(name, response, false)
}

// Loose matches

#[test]
fn loose_patch_match_keeps_yaml_nesting() {
    let (_dir, root) = project();
    let file = put(
        &root,
        "deploy.yaml",
        "service:\n  limits:\n    memory: 1Gi\n  replicas: 2\n",
    );
    let ctx = context(config(&root));
    let response = patch(
        &ctx,
        "*** Begin Patch\n*** Update File: deploy.yaml\n@@\n-  memory: 1Gi\n+  memory: 2Gi\n*** End Patch",
    );
    assert_eq!(
        text(&file),
        "service:\n  limits:\n    memory: 2Gi\n  replicas: 2\n"
    );
    assert_eq!(
        reply_text("apply_patch", &response),
        "Updated deploy.yaml\nThe hunk at line 3 matched only after ignoring indentation and trailing whitespace; its added lines were re-indented to match the file."
    );
}

#[test]
fn loose_patch_match_keeps_python_blocks() {
    let (_dir, root) = project();
    let source = "def total(items, tax):\n    result = sum(items)\n    if tax:\n        result = result * 2\n        result = round(result)\n    return result\n";
    let file = put(&root, "total.py", source);
    let ctx = context(config(&root));
    let response = patch(
        &ctx,
        "*** Begin Patch\n*** Update File: total.py\n@@\n-    result = round(result)\n+    result = round(result, 2)\n*** End Patch",
    );
    assert!(response.success, "{}", response.data);
    assert_eq!(
        text(&file),
        source.replace("round(result)", "round(result, 2)")
    );
}

#[test]
fn loose_patch_match_does_not_rewrite_context_lines() {
    let (_dir, root) = project();
    let file = put(
        &root,
        "notes.md",
        "He said \u{201c}wait\u{201d} \u{2014} twice.\nold line\n",
    );
    let ctx = context(config(&root));
    let response = patch(
        &ctx,
        "*** Begin Patch\n*** Update File: notes.md\n*** Move to: moved.md\n@@\n He said \"wait\" - twice.\n-old line\n+new line\n*** End Patch",
    );
    assert!(!file.exists());
    assert_eq!(
        text(&root.join("moved.md")),
        "He said \u{201c}wait\u{201d} \u{2014} twice.\nnew line\n"
    );
    assert_eq!(
        reply_text("apply_patch", &response),
        "Updated and moved notes.md \u{2192} moved.md\nThe hunk at line 1 matched only after ignoring indentation, trailing whitespace and Unicode punctuation (curly quotes, dashes, ellipses, non-breaking spaces)."
    );
}

/// The agent remembers a call on one line that the formatter wrapped, and
/// remembers it one level too shallow.
#[test]
fn reflowed_edit_does_not_leave_its_block() {
    let (_dir, root) = project();
    let file = put(
        &root,
        "total.py",
        "def total(items, tax):\n    if tax:\n        result = add_tax(items,\n                         tax)\n        log(result)\n    return result\n",
    );
    let ctx = context(config(&root));
    let response = batch(
        &ctx,
        &file,
        json!({
            "match": "    result = add_tax(items, tax)\n    log(result)",
            "replacement": "    result = add_tax(items, tax, 2)\n    log(result)",
        }),
    );
    assert_eq!(
        text(&file),
        "def total(items, tax):\n    if tax:\n        result = add_tax(items, tax, 2)\n        log(result)\n    return result\n"
    );
    assert!(reply_text("edit", &response).contains(
        "oldString matched only after ignoring line breaks and spacing; newString was re-indented to match the file."
    ));
}
