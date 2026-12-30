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

#[test]
fn edit_with_no_match_returns_an_error_and_keeps_file_bytes() {
    let (_dir, root) = project();
    let original = b"original text\r\n";
    let file = put(&root, "unchanged.txt", original);
    let ctx = context(config(&root));
    let response = super::edit_match::handle_edit_match(
        &request(
            "edit_match",
            json!({"file": file, "match": "missing", "replacement": "changed"}),
        ),
        &ctx,
    );
    assert!(!response.success, "{}", response.data);
    assert_eq!(response.data["code"], "match_not_found");
    assert_eq!(fs::read(file).unwrap(), original.as_slice());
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

// Glob edits

fn glob_edit(ctx: &AppContext, pattern: &str, find: &str, replace: &str) -> Response {
    super::edit_match::handle_edit_match(
        &request(
            "edit_match",
            json!({ "file": pattern, "match": find, "replacement": replace, "replace_all": true }),
        ),
        ctx,
    )
}

#[test]
fn glob_edit_is_not_blocked_by_a_file_that_was_already_broken() {
    let (_dir, root) = project();
    let good = put(&root, "src/good.ts", "export const oldName = 1;\n");
    let broken = put(&root, "src/fixture.ts", "const = oldName {{{\n");
    let ctx = context(config(&root));
    let response = glob_edit(&ctx, "src/*.ts", "oldName", "newName");
    assert!(response.success, "{}", response.data);
    assert_eq!(text(&good), "export const newName = 1;\n");
    assert_eq!(text(&broken), "const = newName {{{\n");
}

#[test]
fn glob_edit_blames_only_the_file_its_replacement_broke() {
    let (_dir, root) = project();
    let good = put(&root, "good.ts", "export const oldName = 1;\n");
    let broken = put(&root, "broken.ts", "const = oldName {{{\n");
    let ctx = context(config(&root));
    let response = glob_edit(&ctx, "*.ts", "oldName", "new Name");
    assert_eq!(response.data["code"], "syntax_invalid");
    assert_eq!(response.data["rollback_succeeded"], true);
    let message = response.data["message"].as_str().unwrap();
    assert!(message.contains("1 of 2 file(s)"), "{message}");
    assert!(message.contains("good.ts"), "{message}");
    assert!(!message.contains("broken.ts"), "{message}");
    assert_eq!(text(&good), "export const oldName = 1;\n");
    assert_eq!(text(&broken), "const = oldName {{{\n");
}

#[test]
fn glob_edit_names_files_it_could_not_edit_as_text() {
    let (_dir, root) = project();
    put(&root, "a.txt", "oldName\n");
    let latin1 = put(&root, "b.txt", b"caf\xe9 oldName\n");
    put(&root, "unrelated.txt", b"caf\xe9\n");
    let ctx = context(config(&root));
    // On Windows the reply's path mixes both separators.
    let slashes = |text: &str| text.replace('\\', "/");
    let skipped = slashes(&format!(
        "\n\nIncomplete: skipped 1 file(s)\n  {}: not_utf8",
        aft_base::windows_path::display_path_text(&latin1)
    ));
    let response = glob_edit(&ctx, "*.txt", "oldName", "newName");
    assert!(response.success);
    assert_eq!(
        slashes(&reply_text("edit", &response)),
        format!("Edited 1 file (1 replacement).{skipped}")
    );
    // The text is in no other file now, so the reply must not only say that
    // it wasn't found.
    let response = glob_edit(&ctx, "*.txt", "oldName", "newName");
    assert_eq!(response.data["code"], "match_not_found");
    let reply = reply_text("edit", &response);
    assert!(slashes(&reply).ends_with(&skipped), "{reply}");
}

#[test]
fn glob_edit_matches_multiline_text_whatever_the_files_line_endings() {
    let (_dir, root) = project();
    let unix = put(&root, "unix.txt", "one\ntwo\n");
    let windows = put(&root, "windows.txt", "one\r\ntwo\r\n");
    let mixed = put(&root, "mixed.txt", "one\r\ntwo\r\none\ntwo\r\n");
    let ctx = context(config(&root));
    let response = glob_edit(&ctx, "*.txt", "one\ntwo", "1\n2");
    assert_eq!(response.data["total_replacements"], 4, "{}", response.data);
    assert_eq!(text(&unix), "1\n2\n");
    assert_eq!(text(&windows), "1\r\n2\r\n");
    assert_eq!(text(&mixed), "1\r\n2\r\n1\r\n2\r\n");
    // Text starting with a line break takes the carriage return with it.
    glob_edit(&ctx, "*.txt", "\n2", "\nend");
    assert_eq!(text(&unix), "1\nend\n");
    assert_eq!(text(&windows), "1\r\nend\r\n");
    // Text sent with CRLF matches files that use LF.
    glob_edit(&ctx, "*.txt", "1\r\nend", "3\r\n4");
    assert_eq!(text(&unix), "3\n4\n");
    assert_eq!(text(&windows), "3\r\n4\r\n");
}

/// Install `body` as the project's prettier. It reads the text on stdin and
/// gets the file's name as `$2`.
#[cfg(unix)]
fn formatting_context(root: &Path, body: &str) -> AppContext {
    use std::os::unix::fs::PermissionsExt;
    let tool = put(
        root,
        "node_modules/.bin/prettier",
        format!("#!/bin/sh\n{body}\n"),
    );
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
    let mut settings = config(root);
    settings.format_on_edit = true;
    settings.formatter_timeout_secs = 20;
    settings.formatter = [("typescript".to_string(), "prettier".to_string())].into();
    context(settings)
}

/// A file saved while the glob edit was still formatting others keeps that
/// save when the batch rolls back, and the reply names it.
#[cfg(unix)]
#[test]
fn glob_rollback_keeps_a_later_save_and_names_the_file() {
    let (_dir, root) = project();
    let saved = put(&root, "a.ts", "export const a = 'oldName';\n");
    let breaks = put(&root, "b.ts", "export const oldName = 1;\n");
    let formatted = put(&root, "c.ts", "export const c = 'oldName';\n");
    let later = "export const a = 'saved in the editor';\n";
    // Formatting b.ts stands in for an editor saving a.ts meanwhile. The
    // formatter really changes every file, which must not count as a later save.
    let ctx = formatting_context(
        &root,
        &format!(
            "case \"$2\" in *b.ts) printf '%s' \"{later}\" > '{}';; esac\ncat\necho '// formatted'",
            saved.display()
        ),
    );
    let response = glob_edit(&ctx, "*.ts", "oldName", "new Name");
    assert_eq!(response.data["code"], "syntax_invalid", "{}", response.data);
    assert_eq!(text(&saved), later);
    assert_eq!(text(&breaks), "export const oldName = 1;\n");
    assert_eq!(text(&formatted), "export const c = 'oldName';\n");
    assert_eq!(response.data["rollback_succeeded"], false);
    let message = response.data["message"].as_str().unwrap();
    let checkpoint = response.data["recovery_checkpoint"].as_str().unwrap();
    assert!(
        message.ends_with(&format!(
            "Affected: {}. Not rolled back, because they no longer hold what the edit wrote: {}; recovery checkpoint: {checkpoint}",
            breaks.display(),
            saved.display()
        )),
        "{message}"
    );
}

/// When every file was saved meanwhile, none is rolled back, and the reply
/// doesn't say so first.
#[cfg(unix)]
#[test]
fn glob_edit_does_not_claim_a_rollback_that_changed_no_file() {
    let (_dir, root) = project();
    let first = put(&root, "a.ts", "export const oldName = 1;\n");
    let last = put(&root, "b.ts", "export const oldName = 2;\n");
    let later = "export const later = 3;\n";
    let ctx = formatting_context(
        &root,
        &format!(
            "case \"$2\" in *a.ts) printf '%s' \"{later}\" > '{}';; *b.ts) printf '%s' \"{later}\" > '{}';; esac\ncat",
            last.display(),
            first.display()
        ),
    );
    let response = glob_edit(&ctx, "*.ts", "oldName", "new Name");
    assert_eq!(response.data["code"], "syntax_invalid", "{}", response.data);
    assert_eq!(text(&first), later);
    assert_eq!(text(&last), later);
    let message = response.data["message"].as_str().unwrap();
    assert!(!message.contains("; rolled back"), "{message}");
    assert!(
        message.contains(&format!(
            "Not rolled back, because they no longer hold what the edit wrote: {}, {}",
            first.display(),
            last.display()
        )),
        "{message}"
    );
}

// Byte order marks and line endings

#[test]
fn line_edit_of_line_one_keeps_the_byte_order_mark() {
    let (_dir, root) = project();
    let ctx = context(config(&root));
    for (line_end, content, expected) in [
        (1, "changed", "\u{feff}changed\nsecond\n"),
        (1, "\u{feff}changed", "\u{feff}changed\nsecond\n"),
        (1, "", "\u{feff}second\n"),
        (2, "all", "\u{feff}all\n"),
    ] {
        let file = put(&root, "a.txt", "\u{feff}first\nsecond\n");
        let response = batch(
            &ctx,
            &file,
            json!({ "line_start": 1, "line_end": line_end, "content": content }),
        );
        assert!(response.success, "{}", response.data);
        assert_eq!(text(&file), expected, "{content:?}");
    }
}

#[test]
fn patch_can_change_line_one_of_a_file_with_a_byte_order_mark() {
    let (_dir, root) = project();
    let file = put(&root, "Program.cs", "\u{feff}using System;\n\nclass P {}\n");
    let ctx = context(config(&root));
    let response = patch(
        &ctx,
        "*** Begin Patch\n*** Update File: Program.cs\n@@\n-using System;\n+using System.IO;\n*** End Patch",
    );
    assert!(response.success, "{}", response.data);
    assert_eq!(text(&file), "\u{feff}using System.IO;\n\nclass P {}\n");
}

#[test]
fn append_uses_the_files_line_endings() {
    let (_dir, root) = project();
    let ctx = context(config(&root));
    for (before, appended, after) in [
        ("one\r\n", "two\nthree\n", "one\r\ntwo\r\nthree\r\n"),
        ("one\n", "two\r\n", "one\ntwo\n"),
        // No line break to follow.
        ("one", "\r\ntwo\r\n", "one\r\ntwo\r\n"),
    ] {
        let file = put(&root, "a.txt", before);
        let append = |preview: bool| {
            super::edit_match::handle_edit_match(
                &request(
                    "edit_match",
                    json!({ "op": "append", "file": file, "append_content": appended, "preview": preview }),
                ),
                &ctx,
            )
        };
        let preview = append(true);
        assert_eq!(text(&file), before);
        let response = append(false);
        assert!(response.success, "{}", response.data);
        assert_eq!(text(&file), after);
        assert_eq!(response.data["bytes_written"], after.len() - before.len());
        assert_eq!(
            preview.data["bytes_written"],
            response.data["bytes_written"]
        );
    }
}

#[test]
fn append_that_creates_a_file_writes_the_text_as_given() {
    let (_dir, root) = project();
    let ctx = context(config(&root));
    let file = root.join("new.txt");
    super::edit_match::handle_edit_match(
        &request(
            "edit_match",
            json!({ "op": "append", "file": file, "append_content": "one\r\ntwo\r\n" }),
        ),
        &ctx,
    );
    assert_eq!(text(&file), "one\r\ntwo\r\n");
}

fn ast_replace(ctx: &AppContext, rewrite: &str, extra: Value) -> Response {
    let mut params = json!({
        "pattern": "console.log($MSG)", "rewrite": rewrite,
        "lang": "typescript", "dry_run": false,
    });
    params
        .as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    super::ast_replace::handle_ast_replace(&request("ast_replace", params), ctx)
}

#[test]
fn ast_replace_uses_each_files_line_endings() {
    let (_dir, root) = project();
    let windows = put(
        &root,
        "windows.ts",
        "const a = 1;\r\nconsole.log(1);\r\nconst b = 2;\r\n",
    );
    let unix = put(&root, "unix.ts", "const a = 1;\nconsole.log(1);\n");
    let ctx = context(config(&root));
    let response = ast_replace(&ctx, "logger.info(\n  $MSG,\n)", json!({}));
    assert!(response.success, "{}", response.data);
    assert_eq!(
        text(&windows),
        "const a = 1;\r\nlogger.info(\r\n  1,\r\n);\r\nconst b = 2;\r\n"
    );
    assert_eq!(text(&unix), "const a = 1;\nlogger.info(\n  1,\n);\n");
}

// Refused and incomplete edits

#[test]
fn deleting_a_line_past_the_end_is_refused() {
    let (_dir, root) = project();
    let ctx = context(config(&root));
    let file = put(&root, "a.txt", "one\ntwo\n");
    let line_three = |content: &str| json!({ "line_start": 3, "line_end": 3, "content": content });
    let response = batch(&ctx, &file, line_three(""));
    assert_eq!(
        reply_text("edit", &response),
        "batch: edit[0] line_start 3 out of range (file has 2 lines)"
    );
    assert_eq!(text(&file), "one\ntwo\n");
    // Text there still appends, a blank line included.
    assert!(batch(&ctx, &file, line_three("\n")).success);
    assert_eq!(text(&file), "one\ntwo\n\n");
}

#[test]
fn ast_replace_reports_source_folders_it_skips_by_name() {
    let (_dir, root) = project();
    put(&root, ".gitignore", "/dist\n");
    let skipped = put(&root, "src/build/steps.ts", "console.log(1);\n");
    put(&root, "src/main.ts", "console.log(2);\n");
    put(&root, "dist/bundle.ts", "console.log(3);\n");
    put(&root, "tools/target/notes.txt", "no source here\n");
    let ctx = context(config(&root));

    let response = ast_replace(&ctx, "logger.info($MSG)", json!({}));
    let reply = reply_text("ast_replace", &response);
    assert!(
        reply.ends_with("\n\nSkipped folders (name one in paths to include it):\n  src/build"),
        "{reply}"
    );
    assert_eq!(text(&skipped), "console.log(1);\n");

    // A folder the globs exclude was not asked for.
    let response = ast_replace(
        &ctx,
        "logger.info($MSG)",
        json!({ "globs": ["!src/build/**"] }),
    );
    assert!(response.data.get("skipped_folders").is_none());

    // Named in paths, it is changed and no longer reported.
    let response = ast_replace(
        &ctx,
        "logger.info($MSG)",
        json!({ "paths": ["src", "src/build"] }),
    );
    assert!(
        response.data.get("skipped_folders").is_none(),
        "{}",
        response.data
    );
    assert_eq!(text(&skipped), "logger.info(1);\n");
}

#[test]
fn batch_reports_a_skipped_syntax_rollback() {
    let (_dir, root) = project();
    let file = put(&root, "a.ts", "const value = 1;\n");
    let ctx = context(config(&root));
    let hook = file.clone();
    let response = aft_engine::test_bridge::search_misc::edit::with_before_syntax_rollback_for_test(
        move || fs::write(&hook, "const value = 3;\n").unwrap(),
        || {
            batch(
                &ctx,
                &file,
                json!({ "match": "const value = 1;", "replacement": "const value = {;" }),
            )
        },
    );
    assert_eq!(response.data["rollback_skipped_reason"], "file_changed");
    let reply = reply_text("edit", &response);
    assert!(
        reply.contains(
            "\n\nEdit not rolled back: the change produced invalid syntax, but the file changed on disk before it could be restored."
        ),
        "{reply}"
    );
}

/// Glob edits replace every match, so a request for one of them is refused.
/// A concrete file path still takes it.
#[test]
fn glob_edit_refuses_occurrence() {
    let (_dir, root) = project();
    let file = put(&root, "a.txt", "x\nx\n");
    let ctx = context(config(&root));
    let edit = |path: &str| {
        let translated = crate::subc_translate::subc_translate(
            "edit",
            &json!({"path": path, "edits": [{"oldString": "x", "newString": "y", "occurrence": 2}]}),
            &root,
        )
        .unwrap_or_else(|error| panic!("{}", error.message));
        let request = request(&translated.command, Value::Object(translated.args));
        match translated.command.as_str() {
            "batch" => super::batch::handle_batch(&request, &ctx),
            _ => super::edit_match::handle_edit_match(&request, &ctx),
        }
    };
    assert_eq!(
        reply_text("edit", &edit("*.txt")),
        "edit: glob targets replace every match; 'occurrence' needs a concrete file path"
    );
    assert_eq!(text(&file), "x\nx\n");
    assert!(edit("a.txt").success);
    assert_eq!(text(&file), "x\ny\n");
}
