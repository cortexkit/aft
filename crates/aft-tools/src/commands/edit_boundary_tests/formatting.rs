//! A formatter works on a copy of the text: whatever it does, and whoever saves
//! the file meanwhile, the edit tools must not lose anything on disk.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::config::Config;
use crate::context::AppContext;
use crate::parser::TreeSitterProvider;
use crate::protocol::{RawRequest, Response};

fn project() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    (dir, root)
}

fn put(root: &Path, name: &str, content: &str) -> PathBuf {
    let path = root.join(name);
    fs::write(&path, content).unwrap();
    path
}

/// Install `body` as the project's prettier. It reads the text on stdin and
/// gets the file's name as `$2`.
fn prettier(root: &Path, body: &str) {
    let bin = root.join("node_modules/.bin");
    fs::create_dir_all(&bin).unwrap();
    crate::executable_cache::write_executable(
        &bin.join("prettier"),
        format!("#!/bin/sh\n{body}\n").as_bytes(),
    )
    .unwrap();
}

fn context(root: &Path, formatter_timeout_secs: Option<u32>) -> AppContext {
    crate::test_context(
        Box::new(TreeSitterProvider::new()),
        Config {
            project_root: Some(root.to_path_buf()),
            format_on_edit: formatter_timeout_secs.is_some(),
            formatter_timeout_secs: formatter_timeout_secs.unwrap_or(1),
            formatter: [("typescript".to_string(), "prettier".to_string())].into(),
            ..Config::default()
        },
    )
}

fn call(
    handler: fn(&RawRequest, &AppContext) -> Response,
    ctx: &AppContext,
    params: Value,
) -> Response {
    let request = RawRequest {
        id: "formatting".into(),
        command: "edit".into(),
        lsp_hints: None,
        session_id: Some("formatting".into()),
        params,
    };
    handler(&request, ctx)
}

fn batch(ctx: &AppContext, file: &Path, from: &str, to: &str) -> Response {
    call(
        crate::commands::batch::handle_batch,
        ctx,
        json!({ "file": file, "edits": [{ "match": from, "replacement": to }] }),
    )
}

#[test]
fn formatting_keeps_an_editor_save_made_while_the_formatter_runs() {
    let saved = "export const a = 2;\nexport const typedByThePerson = true;\n";
    let save_then_format = |file: &Path| {
        format!(
            "cat >/dev/null; printf '%s' '{saved}' > '{}'; echo 'export const formatted = 1;'",
            file.display()
        )
    };
    // Every route to the formatter: one file, append, patch and glob.
    for route in ["batch", "append", "patch", "glob"] {
        let (_dir, root) = project();
        let file = put(&root, "a.ts", "export const a = 1;\n");
        prettier(&root, &save_then_format(&file));
        let ctx = context(&root, Some(30));
        let response = match route {
            "batch" => batch(&ctx, &file, "const a = 1", "const a = 2"),
            "append" => call(
                crate::commands::edit_match::handle_edit_match,
                &ctx,
                json!({ "op": "append", "file": file, "append_content": "export const b = 1;\n" }),
            ),
            "glob" => call(
                crate::commands::edit_match::handle_edit_match,
                &ctx,
                json!({ "file": root.join("*.ts"), "match": "a = 1", "replacement": "a = 2" }),
            ),
            _ => call(
                crate::commands::apply_patch::handle_apply_patch,
                &ctx,
                json!({ "patch_text": "*** Begin Patch\n*** Update File: a.ts\n@@\n-export const a = 1;\n+export const a = 2;\n*** End Patch" }),
            ),
        };
        assert!(response.success, "{route}: {}", response.data);
        assert_eq!(fs::read_to_string(&file).unwrap(), saved, "{route}");
        if route != "patch" {
            assert!(
                response.data.to_string().contains("\"file_changed\""),
                "{route}: {}",
                response.data
            );
        }
    }
}

#[test]
fn formatting_keeps_another_sessions_edit() {
    let (_dir, root) = project();
    let file = put(&root, "a.ts", "export const a = 1;\nexport const b = 1;\n");
    prettier(
        &root,
        &format!(
            "text=$(cat); : > '{root}/reading'; while [ ! -e '{root}/edited' ]; do sleep 0.05; done; printf '%s\\n' \"$text\" '// formatted'",
            root = root.display()
        ),
    );
    let first = context(&root, Some(30));
    let second = context(&root, None);
    let (first_reply, second_reply) = std::thread::scope(|scope| {
        let slow = scope.spawn(|| batch(&first, &file, "const a = 1", "const a = 2"));
        let started = Instant::now();
        while !root.join("reading").exists() {
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "formatter never ran"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        let reply = batch(&second, &file, "const b = 1", "const b = 2");
        fs::write(root.join("edited"), "").unwrap();
        (slow.join().unwrap(), reply)
    });
    assert!(first_reply.success && second_reply.success);
    assert_eq!(first_reply.data["format_skipped_reason"], "file_changed");
    assert_eq!(
        fs::read_to_string(&file).unwrap(),
        "export const a = 2;\nexport const b = 2;\n",
        "both edits were reported as applied"
    );
}

#[test]
fn a_formatter_that_fails_leaves_the_file_as_written() {
    let written = "export const a = 2;\nexport const b = 1;\n";
    let cases = [
        ("printf 'export const a = '; sleep 30", 1, "timeout"),
        (
            "cat >/dev/null; printf 'export const a = '; exit 2",
            30,
            "error",
        ),
        (
            "cat >/dev/null; printf 'const a = \"\\377\";\\n'",
            30,
            "error",
        ),
        ("cat >/dev/null", 30, "formatter_excluded_path"),
    ];
    for (body, timeout, reason) in cases {
        let (_dir, root) = project();
        let file = put(&root, "a.ts", "export const a = 1;\nexport const b = 1;\n");
        prettier(&root, body);
        let response = batch(
            &context(&root, Some(timeout)),
            &file,
            "const a = 1",
            "const a = 2",
        );
        assert!(response.success, "{body}: {}", response.data);
        assert_eq!(fs::read_to_string(&file).unwrap(), written, "{body}");
        assert_eq!(response.data["format_skipped_reason"], reason, "{body}");
        assert_eq!(response.data["syntax_valid"], true, "{body}");
    }
}
