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

const NOTICE: &str = " changed before it could be formatted, so the newer version was kept. Read it before editing it again.";

/// The text the agent reads for a reply.
fn reply_text(tool: &str, response: &Response) -> String {
    crate::subc_format::format_response(tool, response, false)
}

/// Every way to edit one file, as the tool that renders the reply and a call
/// that turns `a = 1` in `a.ts` into `a = 2` (append adds a line instead).
type Route = (
    &'static str,
    &'static str,
    fn(&AppContext, &Path) -> Response,
);
const ROUTES: [Route; 6] = [
    ("batch", "edit", |ctx, root| {
        call(
            crate::commands::batch::handle_batch,
            ctx,
            json!({ "file": root.join("a.ts"), "edits": [{ "match": "a = 1", "replacement": "a = 2" }], "include_diff_content": true }),
        )
    }),
    ("match", "edit", |ctx, root| {
        call(
            crate::commands::edit_match::handle_edit_match,
            ctx,
            json!({ "file": root.join("a.ts"), "match": "a = 1", "replacement": "a = 2", "include_diff_content": true }),
        )
    }),
    ("symbol", "edit", |ctx, root| {
        call(
            crate::commands::edit_symbol::handle_edit_symbol,
            ctx,
            json!({ "file": root.join("a.ts"), "symbol": "a", "operation": "replace", "content": "export const a = 2;", "include_diff_content": true }),
        )
    }),
    ("append", "edit", |ctx, root| {
        call(
            crate::commands::edit_match::handle_edit_match,
            ctx,
            json!({ "op": "append", "file": root.join("a.ts"), "append_content": "export const b = 1;\n", "include_diff_content": true }),
        )
    }),
    ("write", "write", |ctx, root| {
        call(
            crate::commands::write::handle_write,
            ctx,
            json!({ "file": root.join("a.ts"), "content": "export const a = 2;\n", "include_diff_content": true }),
        )
    }),
    ("patch", "apply_patch", |ctx, _| {
        call(
            crate::commands::apply_patch::handle_apply_patch,
            ctx,
            json!({ "patch_text": "*** Begin Patch\n*** Update File: a.ts\n@@\n-export const a = 1;\n+export const a = 2;\n*** End Patch" }),
        )
    }),
];

#[test]
fn a_kept_newer_version_is_reported_with_only_its_own_text() {
    let original = "export const a = 1;\n";
    // Their version, with this edit missing from it, and the file as it was.
    for saved in ["export const typedByThePerson = true;\n", original] {
        for (route, tool, edit) in ROUTES {
            let (_dir, root) = project();
            let file = put(&root, "a.ts", original);
            prettier(
                &root,
                &format!(
                    "cat >/dev/null; printf '%s' '{saved}' > '{}'; echo 'export const formatted = 1;'",
                    file.display()
                ),
            );
            let response = edit(&context(&root, Some(30)), &root);
            assert!(response.success, "{route}: {}", response.data);
            assert_eq!(fs::read_to_string(&file).unwrap(), saved, "{route}");
            let text = reply_text(tool, &response);
            assert_eq!(
                text.matches(&format!("The file{NOTICE}")).count(),
                1,
                "{route}: {text}"
            );
            assert!(!text.contains("byte-identical"), "{route}: {text}");
            assert!(!text.contains("On disk now"), "{route}: {text}");
            // Added and unchanged lines are what the file holds now.
            let diff = response.data["metadata"]["diff"].as_str().unwrap_or("");
            for line in diff.lines().filter(|line| !line.starts_with("+++")) {
                if let Some(line) = line.strip_prefix(['+', ' ']) {
                    assert!(saved.contains(line), "{route}: {diff}");
                }
            }
            if let Some(after) = response.data["diff"]["after"].as_str() {
                assert_eq!(after, saved, "{route}");
            }
            assert!(response.data.get("reformatted").is_none(), "{route}");
        }
    }
}

/// The diff must not show text as present in a file that is gone.
fn assert_diff_ends_empty(diff: &str, context: &str) {
    assert!(diff.contains("\n-export const a = 1;"), "{context}: {diff}");
    for line in diff.lines().filter(|line| !line.starts_with("+++")) {
        assert!(!line.starts_with(['+', ' ']), "{context}: {diff}");
    }
}

#[test]
fn a_file_deleted_before_formatting_is_reported_as_gone() {
    for (route, tool, edit) in ROUTES {
        let (_dir, root) = project();
        let file = put(&root, "a.ts", "export const a = 1;\n");
        prettier(
            &root,
            &format!(
                "cat >/dev/null; rm '{}'; echo 'export const formatted = 1;'",
                file.display()
            ),
        );
        let response = edit(&context(&root, Some(30)), &root);
        assert!(response.success, "{route}: {}", response.data);
        assert!(!file.exists(), "{route}");
        let text = reply_text(tool, &response);
        assert_eq!(
            text.matches("The file was deleted before it could be formatted, so the edit is gone.")
                .count(),
            1,
            "{route}: {text}"
        );
        assert!(!text.contains("newer version"), "{route}: {text}");
        assert!(!text.contains("Warning"), "{route}: {text}");
        assert_diff_ends_empty(
            response.data["metadata"]["diff"].as_str().unwrap_or(""),
            route,
        );
        if route != "patch" {
            assert_eq!(response.data["format_skipped_reason"], "file_deleted");
            assert_eq!(response.data["diff"]["after"], "", "{route}");
        }
    }
}

#[test]
fn a_deleted_file_that_was_empty_before_a_write_is_not_called_unchanged() {
    let (_dir, root) = project();
    let file = put(&root, "a.ts", "");
    prettier(
        &root,
        &format!("cat >/dev/null; rm '{}'; echo x", file.display()),
    );
    let response = call(
        crate::commands::write::handle_write,
        &context(&root, Some(30)),
        json!({ "file": file, "content": "export const a = 2;\n" }),
    );
    assert_eq!(response.data["format_skipped_reason"], "file_deleted");
    assert!(response.data.get("no_op").is_none(), "{}", response.data);
}

#[test]
fn a_patch_of_several_files_names_the_one_that_was_deleted() {
    let (_dir, root) = project();
    put(&root, "a.ts", "export const a = 1;\n");
    put(&root, "b.ts", "export const b = 1;\n");
    prettier(
        &root,
        "case \"$2\" in *a.ts) cat >/dev/null; rm \"$2\"; echo 'export const formatted = 1;';; *) sed '/^$/d';; esac",
    );
    let response = call(
        crate::commands::apply_patch::handle_apply_patch,
        &context(&root, Some(30)),
        json!({ "patch_text": "*** Begin Patch\n*** Update File: a.ts\n@@\n-export const a = 1;\n+export const a = 2;\n*** Update File: b.ts\n@@\n-export const b = 1;\n+export const b = 2;\n*** End Patch" }),
    );
    assert!(response.success, "{}", response.data);
    assert_eq!(
        reply_text("apply_patch", &response),
        "Updated a.ts\na.ts was deleted before it could be formatted, so its edit is gone.\nUpdated b.ts"
    );
    let files = &response.data["metadata"]["files"];
    assert_diff_ends_empty(files[0]["patch"].as_str().unwrap(), "a.ts");
    assert_eq!(
        fs::read_to_string(root.join("b.ts")).unwrap(),
        "export const b = 2;\n"
    );
}

#[test]
fn a_file_that_was_formatted_or_skipped_for_another_reason_gets_no_notice() {
    for formatter in ["cat >/dev/null; echo 'export const a = 2;'", "exit 1"] {
        for (route, tool, edit) in ROUTES {
            let (_dir, root) = project();
            put(&root, "a.ts", "export const a = 1;\n");
            prettier(&root, formatter);
            let response = edit(&context(&root, Some(30)), &root);
            assert!(response.success, "{route}: {}", response.data);
            let text = reply_text(tool, &response);
            assert!(!text.contains(NOTICE), "{route}: {text}");
        }
    }
}

#[test]
fn a_patch_of_several_files_names_the_one_whose_newer_version_was_kept() {
    let (_dir, root) = project();
    put(&root, "a.ts", "export const a = 1;\n");
    put(&root, "b.ts", "export const b = 1;\n");
    prettier(
        &root,
        "case \"$2\" in *moved.ts) cat >/dev/null; echo 'export const theirs = 1;' > \"$2\"; echo 'export const formatted = 1;';; *) sed '/^$/d';; esac",
    );
    let response = call(
        crate::commands::apply_patch::handle_apply_patch,
        &context(&root, Some(30)),
        json!({ "patch_text": "*** Begin Patch\n*** Update File: a.ts\n*** Move to: moved.ts\n@@\n-export const a = 1;\n+export const a = 2;\n*** Update File: b.ts\n@@\n-export const b = 1;\n+export const b = 2;\n*** End Patch" }),
    );
    assert!(response.success, "{}", response.data);
    assert_eq!(
        reply_text("apply_patch", &response),
        format!("Updated and moved a.ts → moved.ts\nmoved.ts{NOTICE}\nUpdated b.ts")
    );
    assert_eq!(
        fs::read_to_string(root.join("moved.ts")).unwrap(),
        "export const theirs = 1;\n"
    );
}

#[test]
fn a_glob_edit_keeps_a_newer_version_and_gives_the_reason() {
    let (_dir, root) = project();
    let file = put(&root, "a.ts", "export const a = 1;\n");
    let saved = "export const typedByThePerson = true;\n";
    prettier(
        &root,
        &format!(
            "cat >/dev/null; printf '%s' '{saved}' > '{}'; echo 'export const formatted = 1;'",
            file.display()
        ),
    );
    let response = call(
        crate::commands::edit_match::handle_edit_match,
        &context(&root, Some(30)),
        json!({ "file": root.join("*.ts"), "match": "a = 1", "replacement": "a = 2" }),
    );
    assert!(response.success, "{}", response.data);
    assert_eq!(fs::read_to_string(&file).unwrap(), saved);
    assert!(reply_text("edit", &response).contains("result file(s): file_changed."));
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
