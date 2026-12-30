//! Integration tests for the write and edit_symbol commands.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use aft::edit::replace_byte_range;

use super::helpers::{fixture_path, user_config, AftProcess};
#[cfg(unix)]
use super::helpers::{link_cached_executable, warm_executable};

fn fake_server_path() -> PathBuf {
    crate::test_helpers::fake_lsp::fake_server_binary()
}

#[cfg(unix)]
fn install_executable(dir: &std::path::Path, name: &str, script: &str) -> PathBuf {
    let bin_dir = dir.join("node_modules").join(".bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let tool = bin_dir.join(name);
    link_cached_executable(&tool, script.as_bytes()).unwrap();
    warm_executable(&tool, &["--version"]);
    tool
}

#[cfg(unix)]
fn path_with_node_bin(dir: &std::path::Path) -> std::ffi::OsString {
    let mut paths =
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()).collect::<Vec<_>>();
    paths.insert(0, dir.join("node_modules").join(".bin"));
    std::env::join_paths(paths).unwrap()
}

pub(super) fn inline_lsp_diagnostics_fixture(
    package_name: &str,
    configure_id: &str,
) -> (tempfile::TempDir, PathBuf, AftProcess) {
    inline_lsp_diagnostics_fixture_with_status(package_name, configure_id, None)
}

fn inline_lsp_diagnostics_fixture_with_status(
    package_name: &str,
    configure_id: &str,
    server_status: Option<&str>,
) -> (tempfile::TempDir, PathBuf, AftProcess) {
    let status_env =
        server_status.map(|status| ("AFT_FAKE_LSP_SERVER_STATUS", std::ffi::OsStr::new(status)));
    inline_lsp_diagnostics_fixture_with_env(package_name, configure_id, status_env.as_slice())
}

/// Same fixture as `inline_lsp_diagnostics_fixture`, with extra environment
/// variables passed to the fake language server (for example a log path).
pub(super) fn inline_lsp_diagnostics_fixture_with_env(
    package_name: &str,
    configure_id: &str,
    extra_env: &[(&str, &std::ffi::OsStr)],
) -> (tempfile::TempDir, PathBuf, AftProcess) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let file = root.join("main.rs");
    fs::write(
        root.join("Cargo.toml"),
        format!("[package]\nname = \"{package_name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
    )
    .unwrap();
    fs::write(
        &file,
        "fn main() { let value = 1; println!(\"{}\", value); }\n",
    )
    .unwrap();

    let fake_server = fake_server_path();
    let mut env = vec![("AFT_LSP_RUST_BINARY", fake_server.as_os_str())];
    env.extend_from_slice(extra_env);
    let mut aft = AftProcess::spawn_with_env(&env);
    let configure = aft.send(&format!(
        r#"{{"id":"{configure_id}","command":"configure","harness":"opencode","project_root":{}}}"#,
        crate::helpers::json_string(&root.display())
    ));
    assert_eq!(
        configure["success"], true,
        "configure failed: {configure:?}"
    );

    (dir, file, aft)
}

/// Observe the fake server's first report on a separate file so the edit
/// targets remain unopened until the mutation under test.
pub(super) fn wait_for_inline_lsp_warmup(aft: &mut AftProcess, warmup_file: &Path) {
    let request = serde_json::json!({
        "id": "inline-diag-warmup",
        "command": "lsp_diagnostics",
        "file": warmup_file,
        "wait_ms": 1_000,
    })
    .to_string();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let response = aft.send(&request);
        assert_eq!(
            response["success"], true,
            "warmup query failed: {response:#}"
        );
        if response["complete"] == true
            && response["diagnostics"].as_array().is_some_and(|items| {
                items.iter().any(|item| {
                    item["source"] == "fake-lsp" && item["message"] == "test diagnostic error"
                })
            })
        {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "warmup did not observe the fake server's diagnostics: {response:#}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

// ============================================================================
// write command tests
// ============================================================================

#[test]
fn write_creates_new_file() {
    let mut aft = AftProcess::spawn();
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("write_new.txt");
    // Ensure file doesn't exist
    let _ = fs::remove_file(&target);

    let resp = aft.send(&format!(
        r#"{{"id":"w-1","command":"write","file":{},"content":"hello world"}}"#,
        crate::helpers::json_string(&target.display())
    ));

    assert_eq!(resp["success"], true, "write should succeed: {:?}", resp);
    assert_eq!(resp["file"], target.display().to_string());
    assert_eq!(
        resp["created"], true,
        "file was new, created should be true"
    );
    // New files get a tombstone backup so undo can delete them.
    assert!(
        resp["backup_id"].is_string(),
        "new file should have tombstone backup_id"
    );

    // Verify content on disk
    let on_disk = fs::read_to_string(&target).unwrap();
    assert_eq!(on_disk, "hello world");

    // Cleanup
    let _ = fs::remove_file(&target);
    let status = aft.shutdown();
    assert!(status.success());
}

#[test]
fn write_created_file_undo_removes_created_parent_dirs() {
    let mut aft = AftProcess::spawn();
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("newdir").join("sub").join("created.txt");

    let resp = aft.send(&format!(
        r#"{{"id":"write-created-nested","command":"write","file":{},"content":"created"}}"#,
        crate::helpers::json_string(&target.display())
    ));
    assert_eq!(resp["success"], true, "write should succeed: {resp:?}");
    assert!(target.exists());

    let undo = aft.send(&format!(
        r#"{{"id":"undo-created-nested","command":"undo","file":{}}}"#,
        crate::helpers::json_string(&target.display())
    ));
    assert_eq!(undo["success"], true, "undo should succeed: {undo:?}");
    assert!(!target.exists(), "created file should be removed");
    assert!(
        !dir.path().join("newdir").exists(),
        "empty parent directories created for the file should be removed"
    );

    let status = aft.shutdown();
    assert!(status.success());
}

#[test]
fn write_auto_rollback_discards_fake_undo_entry() {
    let mut aft = AftProcess::spawn();
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("rolled_back.ts");
    fs::write(&target, "const value = 1;\n").unwrap();

    let resp = aft.send(&format!(
        r#"{{"id":"write-invalid","command":"write","file":{},"content":"const value = {{;\n"}}"#,
        crate::helpers::json_string(&target.display())
    ));
    assert_eq!(
        resp["success"], true,
        "write should report validation result: {resp:?}"
    );
    assert_eq!(
        resp["rolled_back"], true,
        "invalid write should roll back: {resp:?}"
    );
    assert_eq!(fs::read_to_string(&target).unwrap(), "const value = 1;\n");

    let undo = aft.send(&format!(
        r#"{{"id":"undo-after-rollback","command":"undo","file":{}}}"#,
        crate::helpers::json_string(&target.display())
    ));
    assert_eq!(
        undo["success"], false,
        "rollback backup entry should be discarded: {undo:?}"
    );
    assert_eq!(undo["code"], "no_undo_history");

    let status = aft.shutdown();
    assert!(status.success());
}

/// With a history of one step, a write that AFT rolled back must not cost the
/// step of the last change that stayed.
#[test]
fn a_rolled_back_write_leaves_a_full_undo_history_as_it_was() {
    let mut aft = AftProcess::spawn();
    let dir = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let target = dir.path().join("value.ts");
    fs::write(&target, "const value = 0;\n").unwrap();
    let mut send =
        |request: serde_json::Value| -> serde_json::Value { aft.send(&request.to_string()) };
    let configured = send(serde_json::json!({
        "id": "cfg-one-step",
        "command": "configure",
        "harness": "opencode",
        "project_root": dir.path(),
        "storage_dir": storage.path(),
        "config": [{
            "tier": "user",
            "source": "test",
            "doc": serde_json::json!({"backup": {"max_depth": 1}}).to_string(),
        }],
    }));
    assert_eq!(configured["success"], true, "{configured:?}");
    for (id, content, rolled_back) in [
        ("valid", "const value = 1;\n", false),
        ("invalid", "const value = {;\n", true),
    ] {
        let reply = send(serde_json::json!({
            "id": id, "command": "write", "file": target, "content": content,
        }));
        assert_eq!(reply["success"], true, "{reply:?}");
        assert_eq!(reply["rolled_back"] == true, rolled_back, "{reply:?}");
    }
    assert_eq!(fs::read_to_string(&target).unwrap(), "const value = 1;\n");

    let undo = send(serde_json::json!({"id": "undo", "command": "undo", "file": target}));
    assert_eq!(undo["success"], true, "{undo:?}");
    assert_eq!(fs::read_to_string(&target).unwrap(), "const value = 0;\n");

    let status = aft.shutdown();
    assert!(status.success());
}

#[test]
fn configured_storage_writes_backups_under_harness_namespace() {
    let mut aft = AftProcess::spawn();
    let dir = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let target = dir.path().join("namespaced-backup.txt");
    fs::write(&target, "before").unwrap();

    let configure = aft.send(
        &serde_json::json!({
            "id": "cfg-storage-backups",
            "command": "configure",
            "harness": "opencode",
            "project_root": dir.path(),
            "storage_dir": storage.path(),
        })
        .to_string(),
    );
    assert_eq!(
        configure["success"], true,
        "configure failed: {configure:?}"
    );

    let resp = aft.send(&format!(
        r#"{{"id":"write-storage-backup","command":"write","file":{},"content":"after"}}"#,
        crate::helpers::json_string(&target.display())
    ));
    assert_eq!(resp["success"], true, "write failed: {resp:?}");
    assert!(
        storage.path().join("opencode").join("backups").exists(),
        "backups should be stored under the harness namespace"
    );
    assert!(
        !storage.path().join("backups").exists(),
        "new backups should not be written to the shared root"
    );

    let status = aft.shutdown();
    assert!(status.success());
}

#[test]
fn write_backups_existing_file() {
    let mut aft = AftProcess::spawn();
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("write_backup.txt");
    fs::write(&target, "original content").unwrap();

    // Overwrite via write command
    let resp = aft.send(&format!(
        r#"{{"id":"w-2","command":"write","file":{},"content":"new content"}}"#,
        crate::helpers::json_string(&target.display())
    ));

    assert_eq!(resp["success"], true, "write should succeed: {:?}", resp);
    assert_eq!(resp["created"], false);
    assert!(
        resp["backup_id"].is_string(),
        "should have backup_id for existing file"
    );

    // Verify new content on disk
    assert_eq!(fs::read_to_string(&target).unwrap(), "new content");

    // Undo — should restore original
    let undo_resp = aft.send(&format!(
        r#"{{"id":"w-2u","command":"undo","file":{}}}"#,
        crate::helpers::json_string(&target.display())
    ));
    assert_eq!(
        undo_resp["success"], true,
        "undo should succeed: {:?}",
        undo_resp
    );
    assert_eq!(fs::read_to_string(&target).unwrap(), "original content");

    // Cleanup
    let _ = fs::remove_file(&target);
    let status = aft.shutdown();
    assert!(status.success());
}

#[test]
fn write_syntax_valid() {
    let mut aft = AftProcess::spawn();
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("write_valid.ts");
    let _ = fs::remove_file(&target);

    let resp = aft.send(&format!(
        r#"{{"id":"w-3","command":"write","file":{},"content":"export function hello(): string {{ return \"hi\"; }}"}}"#,
        crate::helpers::json_string(&target.display())
    ));

    assert_eq!(resp["success"], true, "write should succeed: {:?}", resp);
    assert_eq!(
        resp["syntax_valid"], true,
        "valid TS should have syntax_valid: true"
    );

    let _ = fs::remove_file(&target);
    let status = aft.shutdown();
    assert!(status.success());
}

#[test]
fn write_syntax_invalid() {
    let mut aft = AftProcess::spawn();
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("write_invalid.ts");
    let _ = fs::remove_file(&target);

    let resp = aft.send(&format!(
        r#"{{"id":"w-4","command":"write","file":{},"content":"export function {{ broken syntax"}}"#,
        crate::helpers::json_string(&target.display())
    ));

    assert_eq!(
        resp["success"], true,
        "write should succeed even with bad syntax: {:?}",
        resp
    );
    assert_eq!(
        resp["syntax_valid"], false,
        "broken TS should have syntax_valid: false"
    );
    assert_eq!(resp["rolled_back"], false);

    let _ = fs::remove_file(&target);
    let status = aft.shutdown();
    assert!(status.success());
}

#[test]
fn single_file_write_rolls_back_on_invalid_syntax() {
    let mut aft = AftProcess::spawn();
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("write_rollback_valid_to_invalid.ts");
    let original = "export function ok(): string { return \"ok\"; }\n";
    fs::write(&target, original).unwrap();

    let req = serde_json::json!({
        "id": "w-rb-1",
        "command": "write",
        "file": target.display().to_string(),
        "content": "export function { broken syntax",
    });
    let resp = aft.send(&serde_json::to_string(&req).unwrap());

    assert_eq!(
        resp["success"], true,
        "write should report syntax failure: {:?}",
        resp
    );
    assert_eq!(resp["syntax_valid"], false);
    assert_eq!(resp["rolled_back"], true);
    assert_eq!(fs::read_to_string(&target).unwrap(), original);

    let _ = fs::remove_file(&target);
    let status = aft.shutdown();
    assert!(status.success());
}

#[test]
fn single_file_write_does_not_rollback_when_pre_was_invalid() {
    let mut aft = AftProcess::spawn();
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("write_no_rollback_pre_invalid.ts");
    fs::write(&target, "export function { already broken\n").unwrap();
    let replacement = "export const = still_broken\n";

    let req = serde_json::json!({
        "id": "w-rb-2",
        "command": "write",
        "file": target.display().to_string(),
        "content": replacement,
    });
    let resp = aft.send(&serde_json::to_string(&req).unwrap());

    assert_eq!(
        resp["success"], true,
        "write should preserve invalid replacement: {:?}",
        resp
    );
    assert_eq!(resp["syntax_valid"], false);
    assert_eq!(resp["rolled_back"], false);
    assert_eq!(fs::read_to_string(&target).unwrap(), replacement);

    let _ = fs::remove_file(&target);
    let status = aft.shutdown();
    assert!(status.success());
}

#[test]
fn single_file_write_does_not_rollback_when_new_file() {
    let mut aft = AftProcess::spawn();
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("write_no_rollback_new_invalid.ts");
    let _ = fs::remove_file(&target);

    let req = serde_json::json!({
        "id": "w-rb-3",
        "command": "write",
        "file": target.display().to_string(),
        "content": "export function { broken syntax",
    });
    let resp = aft.send(&serde_json::to_string(&req).unwrap());

    assert_eq!(
        resp["success"], true,
        "new invalid file should be written: {:?}",
        resp
    );
    assert_eq!(resp["syntax_valid"], false);
    assert_eq!(resp["rolled_back"], false);
    assert!(fs::read_to_string(&target)
        .unwrap()
        .contains("broken syntax"));

    let _ = fs::remove_file(&target);
    let status = aft.shutdown();
    assert!(status.success());
}

// ============================================================================
// edit_symbol command tests
// ============================================================================

#[test]
fn edit_symbol_replace() {
    let mut aft = AftProcess::spawn();
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("edit_replace.ts");

    // Copy fixture
    let fixture = fixture_path("sample.ts");
    fs::copy(&fixture, &target).unwrap();

    // Build request with serde_json to avoid escaping issues
    // Note: symbol range starts at `function` (col 7), not at `export`
    let req = serde_json::json!({
        "id": "es-1",
        "command": "edit_symbol",
        "file": target.display().to_string(),
        "symbol": "greet",
        "operation": "replace",
        "content": "function greet(name: string): string {\n  return `Hey, ${name}!`;\n}"
    });

    let resp = aft.send(&serde_json::to_string(&req).unwrap());

    assert_eq!(
        resp["success"], true,
        "edit_symbol replace should succeed: {:?}",
        resp
    );
    assert_eq!(resp["symbol"], "greet");
    assert_eq!(resp["operation"], "replace");
    assert_eq!(resp["syntax_valid"], true, "replacement should be valid TS");
    assert!(resp["backup_id"].is_string(), "should have backup_id");
    assert!(resp["range"].is_object(), "should have original range");

    // Verify content changed on disk
    let content = fs::read_to_string(&target).unwrap();
    assert!(
        content.contains("Hey,"),
        "should contain new greeting: {}",
        content
    );
    assert!(
        !content.contains("Hello,"),
        "should not contain old greeting"
    );

    let _ = fs::remove_file(&target);
    let status = aft.shutdown();
    assert!(status.success());
}

fn replace_symbol_with_edit_tool(aft: &mut AftProcess, file: &str, symbol: &str, content: &str) {
    let req = serde_json::json!({
        "id": "symbol-indent",
        "command": "tool_call",
        "name": "edit",
        "arguments": { "path": file, "symbol": symbol, "content": content },
    });
    let resp = aft.send(&req.to_string());
    assert_eq!(resp["success"], true, "{file}: {resp:#}");
    assert_eq!(resp["syntax_valid"], true, "{file}: {resp:#}");
}

#[test]
fn edit_symbol_replace_does_not_double_indent_js_comments() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("dialog.js");
    let before =
        "(() => {\n  // old comment line 1\n  // old comment line 2\n  // old comment line 3\n";
    fs::write(
        &target,
        format!("{before}  function conversationDialog() {{ return 1; }}\n}})();\n"),
    )
    .unwrap();
    let mut aft = AftProcess::spawn();
    assert_eq!(aft.configure(dir.path())["success"], true);
    let replacement = "  // new comment line 1\n  // new comment line 2\n  function conversationDialog() { return 2; }";
    replace_symbol_with_edit_tool(&mut aft, "dialog.js", "conversationDialog", replacement);
    assert_eq!(
        fs::read_to_string(target).unwrap(),
        format!("{before}{replacement}\n}})();\n")
    );
    assert!(aft.shutdown().success());
}

#[test]
fn edit_symbol_replace_accepts_explicit_or_inherited_indentation() {
    let dir = tempfile::tempdir().unwrap();
    let mut aft = AftProcess::spawn();
    assert_eq!(aft.configure(dir.path())["success"], true);
    for (file, before, old, replacement, after) in [
        (
            "example.ts",
            "class Example {\n",
            "  method(): number { return 1; }",
            "  method(): number { return 2; }",
            "\n}\n",
        ),
        (
            "example.rs",
            "struct Example;\nimpl Example {\n",
            "    fn method() -> i32 { 1 }",
            "    fn method() -> i32 { 2 }",
            "\n}\n",
        ),
        (
            "example.py",
            "class Example:\n",
            "    @staticmethod\n    def method():\n        return 1",
            "    @staticmethod\n    def method():\n        return 2",
            "\n",
        ),
        (
            "example.go",
            "package example\n\nfunc outer() {\n",
            "\ttype method struct{ Old int }",
            "\ttype method struct{ New int }",
            "\n}\n",
        ),
    ] {
        let target = dir.path().join(file);
        for content in [replacement.trim_start_matches([' ', '\t']), replacement] {
            fs::write(&target, format!("{before}{old}{after}")).unwrap();
            replace_symbol_with_edit_tool(&mut aft, file, "method", content);
            assert_eq!(
                fs::read_to_string(&target).unwrap(),
                format!("{before}{replacement}{after}"),
                "{file}: {content:?}"
            );
        }
    }
    assert!(aft.shutdown().success());
}

#[test]
fn edit_symbol_replace_preserves_code_before_inline_symbol() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("inline.js");
    fs::write(&target, "(() => { function inner() { return 1; } })();\n").unwrap();
    let mut aft = AftProcess::spawn();
    assert_eq!(aft.configure(dir.path())["success"], true);
    replace_symbol_with_edit_tool(
        &mut aft,
        "inline.js",
        "inner",
        " function inner() { return 2; }",
    );
    assert_eq!(
        fs::read_to_string(target).unwrap(),
        "(() => {  function inner() { return 2; } })();\n"
    );
    assert!(aft.shutdown().success());
}

fn assert_empty_symbol_replacement(source: &str, expected: &str) {
    let dir = tempfile::tempdir().unwrap();
    let mut aft = AftProcess::spawn();
    for extension in ["ts", "tsx", "js"] {
        let target = dir.path().join(format!("delete_const.{extension}"));
        for operation in ["replace", "delete"] {
            fs::write(&target, source).unwrap();
            let req = serde_json::json!({
                "id": format!("empty-symbol-{extension}"),
                "command": "edit_symbol",
                "file": target.display().to_string(),
                "symbol": "formatReset",
                "operation": operation,
                "content": ""
            });
            let resp = aft.send(&req.to_string());
            assert_eq!(resp["success"], true, "{extension}: {resp:?}");
            assert_eq!(resp["syntax_valid"], true, "{extension}: {resp:?}");
            let after = fs::read_to_string(&target).unwrap();
            assert_eq!(
                after, expected,
                "{extension}: declaration and docs must be gone"
            );
            assert_eq!(aft::edit::validate_syntax_str(&after, &target), Some(true));
        }
    }
    assert!(aft.shutdown().success());
}

#[test]
fn edit_symbol_empty_content_deletes_nested_arrow_const() {
    for value in ["() => { return 1; }", "function () { return 1; }"] {
        let source = format!(
            "function outer() {{\n  /** Format the reset time. */\n  const formatReset = {value};\n  return 2;\n}}\n"
        );
        assert_empty_symbol_replacement(&source, "function outer() {\n  return 2;\n}\n");
    }
}

#[test]
fn edit_symbol_empty_content_deletes_top_level_arrow_const() {
    for value in ["() => { return 1; }", "function () { return 1; }"] {
        let source = format!(
            "/** Format the reset time. */\nexport const formatReset = {value};\nconst keep = 2;\n"
        );
        assert_empty_symbol_replacement(&source, "const keep = 2;\n");
    }
}

#[test]
fn edit_symbol_deletion_preserves_inline_neighbors() {
    assert_empty_symbol_replacement(
        "function outer() { const formatReset = () => 1; return 2; }\n",
        "function outer() {  return 2; }\n",
    );
    assert_empty_symbol_replacement(
        "function outer() {\n  const formatReset = () => {\n    return 1;\n  }; return 2;\n}\n",
        "function outer() {\n   return 2;\n}\n",
    );
}

#[test]
fn edit_symbol_deletion_removes_whole_crlf_lines_and_eof() {
    assert_empty_symbol_replacement(
        "\t/** Format reset. */\r\n\tconst formatReset = () => {\r\n\t  return 1;\r\n\t}; \t\r\nconst keep = 2;\r\n",
        "const keep = 2;\r\n",
    );
    assert_empty_symbol_replacement("  const formatReset = () => 1; ", "");
}

#[test]
fn edit_symbol_refuses_multi_declarator_by_name() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("shared.ts");
    let mut aft = AftProcess::spawn();
    for source in [
        "export const formatReset = () => 1, keep = 2;\n",
        "function outer() { const keep = 2, formatReset = function () { return 1; }; }\n",
    ] {
        for operation in ["replace", "delete"] {
            fs::write(&target, source).unwrap();
            let req = serde_json::json!({
                "id": "shared-symbol",
                "command": "edit_symbol",
                "file": target.display().to_string(),
                "symbol": "formatReset",
                "operation": operation,
                "content": ""
            });
            let resp = aft.send(&req.to_string());
            assert_eq!(
                resp["success"], false,
                "must refuse before editing: {resp:?}"
            );
            assert_eq!(resp["code"], "invalid_request", "{resp:?}");
            let message = resp["message"].as_str().unwrap();
            assert!(message.contains("formatReset"), "{message}");
            assert!(message.contains("multiple declarators"), "{message}");
            assert_eq!(fs::read_to_string(&target).unwrap(), source);
        }
    }
    assert!(aft.shutdown().success());
}

#[test]
fn edit_symbol_delete() {
    let mut aft = AftProcess::spawn();
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("edit_delete.ts");

    // Copy fixture
    let fixture = fixture_path("sample.ts");
    fs::copy(&fixture, &target).unwrap();

    // Verify internalHelper exists
    let before = fs::read_to_string(&target).unwrap();
    assert!(before.contains("internalHelper"));

    let resp = aft.send(&format!(
        r#"{{"id":"es-2","command":"edit_symbol","file":{},"symbol":"internalHelper","operation":"delete"}}"#,
        crate::helpers::json_string(&target.display())
    ));

    assert_eq!(
        resp["success"], true,
        "edit_symbol delete should succeed: {:?}",
        resp
    );
    assert_eq!(resp["operation"], "delete");

    // Verify symbol is gone from disk
    let after = fs::read_to_string(&target).unwrap();
    assert!(
        !after.contains("function internalHelper"),
        "internalHelper should be deleted"
    );

    let _ = fs::remove_file(&target);
    let status = aft.shutdown();
    assert!(status.success());
}

#[test]
fn edit_symbol_ambiguous() {
    let mut aft = AftProcess::spawn();
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("edit_ambig.ts");

    // Copy ambiguous fixture
    let fixture = fixture_path("ambiguous.ts");
    fs::copy(&fixture, &target).unwrap();

    let resp = aft.send(&format!(
        r#"{{"id":"es-3","command":"edit_symbol","file":{},"symbol":"process","operation":"replace","content":"// replaced"}}"#,
        crate::helpers::json_string(&target.display())
    ));

    assert_eq!(
        resp["success"], false,
        "ambiguous response should be an error: {:?}",
        resp
    );
    assert_eq!(resp["code"], "ambiguous_symbol");
    let candidates = resp["candidates"]
        .as_array()
        .expect("should have candidates array");
    assert!(
        candidates.len() >= 2,
        "should have at least 2 candidates: {:?}",
        candidates
    );

    // Each candidate should have name, qualified, line, kind
    for c in candidates {
        assert!(c["name"].is_string(), "candidate should have name: {:?}", c);
        assert!(
            c["qualified"].is_string(),
            "candidate should have qualified: {:?}",
            c
        );
        assert!(c["line"].is_number(), "candidate should have line: {:?}", c);
        assert!(c["kind"].is_string(), "candidate should have kind: {:?}", c);
    }

    let _ = fs::remove_file(&target);
    let status = aft.shutdown();
    assert!(status.success());
}

#[test]
fn edit_symbol_not_found() {
    let mut aft = AftProcess::spawn();
    let file = fixture_path("sample.ts");

    let resp = aft.send(&format!(
        r#"{{"id":"es-4","command":"edit_symbol","file":{},"symbol":"nonexistent_symbol","operation":"replace","content":"// nope"}}"#,
        crate::helpers::json_string(&file.display())
    ));

    assert_eq!(
        resp["success"], false,
        "should fail for nonexistent symbol: {:?}",
        resp
    );
    assert_eq!(resp["code"], "symbol_not_found");
    assert!(resp["message"]
        .as_str()
        .unwrap()
        .contains("nonexistent_symbol"));

    let status = aft.shutdown();
    assert!(status.success());
}

// ============================================================================
// edit_match command tests
// ============================================================================

#[test]
fn edit_match_single_occurrence() {
    let mut aft = AftProcess::spawn();
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("match_single.ts");

    // Copy fixture
    let fixture = fixture_path("sample.ts");
    fs::copy(&fixture, &target).unwrap();

    // "internalHelper" appears exactly once in sample.ts
    let req = serde_json::json!({
        "id": "em-1",
        "command": "edit_match",
        "file": target.display().to_string(),
        "match": "internalHelper",
        "replacement": "secretHelper"
    });
    let resp = aft.send(&serde_json::to_string(&req).unwrap());

    assert_eq!(
        resp["success"], true,
        "edit_match should succeed: {:?}",
        resp
    );
    assert_eq!(resp["replacements"], 1);
    assert_eq!(resp["syntax_valid"], true);
    assert!(resp["backup_id"].is_string(), "should have backup_id");

    // Verify content on disk
    let content = fs::read_to_string(&target).unwrap();
    assert!(
        content.contains("secretHelper"),
        "should contain replacement"
    );
    assert!(
        !content.contains("internalHelper"),
        "should not contain original match"
    );

    let _ = fs::remove_file(&target);
    let status = aft.shutdown();
    assert!(status.success());
}

#[test]
fn edit_match_returns_inline_lsp_diagnostics_when_requested() {
    let (dir, file, mut aft) = inline_lsp_diagnostics_fixture("inline-diag", "cfg-inline");
    let warmup = dir.path().join("warmup.rs");
    fs::write(&warmup, "fn warmup() {}\n").unwrap();
    wait_for_inline_lsp_warmup(&mut aft, &warmup);

    let req = serde_json::json!({
        "id": "em-inline-diag",
        "command": "edit_match",
        "file": file.display().to_string(),
        "match": "let value = 1",
        "replacement": "let answer = 1",
        "diagnostics": true,
    });
    let resp = aft.send(&serde_json::to_string(&req).unwrap());

    assert_eq!(resp["success"], true, "edit_match should succeed: {resp:?}");
    let diagnostics = resp["lsp_diagnostics"]
        .as_array()
        .expect("lsp_diagnostics array");
    assert_eq!(
        diagnostics.len(),
        2,
        "expected inline diagnostics: {resp:?}"
    );

    let canonical_file = crate::helpers::canonicalize_like_product(&file);
    assert_eq!(diagnostics[0]["file"], canonical_file.display().to_string());
    assert_eq!(diagnostics[0]["line"], 1);
    assert_eq!(diagnostics[0]["column"], 1);
    assert_eq!(diagnostics[0]["end_line"], 1);
    assert_eq!(diagnostics[0]["end_column"], 6);
    assert_eq!(diagnostics[0]["severity"], "error");
    assert_eq!(diagnostics[0]["message"], "test diagnostic error");
    assert_eq!(diagnostics[0]["code"], "E0001");
    assert_eq!(diagnostics[0]["source"], "fake-lsp");
    assert_eq!(diagnostics[1]["severity"], "warning");

    let status = aft.shutdown();
    assert!(status.success());
}

#[test]
fn edit_match_complete_empty_requires_settled_clean_publish() {
    let (_dir, file, mut aft) = inline_lsp_diagnostics_fixture_with_status(
        "inline-diag-settled",
        "cfg-inline-settled",
        Some("publish_then_quiescent"),
    );
    let diagnostic_req = serde_json::json!({
        "id": "em-inline-settled",
        "command": "edit_match",
        "file": file.display().to_string(),
        "match": "let value = 1",
        "replacement": "let answer = 1",
        "diagnostics": true,
    });
    let diagnostic_resp = aft.send(&serde_json::to_string(&diagnostic_req).unwrap());

    assert_eq!(
        diagnostic_resp["lsp_complete"], true,
        "quiescent server result should be complete: {diagnostic_resp:?}"
    );
    assert_eq!(
        diagnostic_resp["lsp_diagnostics"]
            .as_array()
            .expect("lsp_diagnostics array")
            .len(),
        2,
        "settling must expose the version-matched diagnostics instead of masking them: {diagnostic_resp:?}"
    );
    assert!(aft.shutdown().success());

    let (_dir, file, mut aft) = inline_lsp_diagnostics_fixture_with_status(
        "inline-diag-clean",
        "cfg-inline-clean",
        Some("empty_then_quiescent"),
    );
    let clean_req = serde_json::json!({
        "id": "em-inline-clean",
        "command": "edit_match",
        "file": file.display().to_string(),
        "match": "let value = 1",
        "replacement": "let answer = 1",
        "diagnostics": true,
    });
    let clean_resp = aft.send(&serde_json::to_string(&clean_req).unwrap());

    assert_eq!(
        clean_resp["lsp_complete"], true,
        "settled clean server result should be complete: {clean_resp:?}"
    );
    assert!(
        clean_resp["lsp_diagnostics"]
            .as_array()
            .expect("lsp_diagnostics array")
            .is_empty(),
        "complete+empty is reserved for the server's version-matched clean publish: {clean_resp:?}"
    );
    assert!(aft.shutdown().success());
}

#[test]
fn edit_match_inline_lsp_diagnostics_respects_wait_ms() {
    let (_dir, file, mut aft) =
        inline_lsp_diagnostics_fixture("inline-diag-fast", "cfg-inline-fast");

    // Wait for a real diagnostics response before timing the edit under test.
    // This keeps slow process startup outside the wait_ms assertion, especially
    // on Windows runners where spawning the fake LSP can take several seconds.
    let warmup = serde_json::json!({
        "id": "em-inline-diag-warmup",
        "command": "edit_match",
        "file": file.display().to_string(),
        "match": "let value = 1",
        "replacement": "let warmed = 1",
        "diagnostics": true,
        "wait_ms": 2_000,
    });
    let warmup_resp = aft.send(&serde_json::to_string(&warmup).unwrap());
    assert_eq!(
        warmup_resp["success"], true,
        "warmup edit_match should succeed: {warmup_resp:?}"
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let mut last_resp = warmup_resp;
    let mut diagnostic_count = last_resp["lsp_diagnostics"].as_array().map(Vec::len);
    while diagnostic_count != Some(2) {
        assert!(
            std::time::Instant::now() < deadline,
            "warmup must observe the fake LSP diagnostics: {last_resp:?}"
        );
        let poll = serde_json::json!({
            "id": "em-inline-diag-warmup-poll",
            "command": "lsp_diagnostics",
            "file": file.display().to_string(),
            "wait_ms": 1_000,
        });
        let resp = aft.send(&poll.to_string());
        assert_eq!(resp["success"], true, "diagnostics poll failed: {resp:?}");
        diagnostic_count = resp["diagnostics"].as_array().map(Vec::len);
        last_resp = resp;
        if diagnostic_count != Some(2) {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }

    let start = std::time::Instant::now();
    let req = serde_json::json!({
        "id": "em-inline-diag-fast",
        "command": "edit_match",
        "file": file.display().to_string(),
        "match": "let warmed = 1",
        "replacement": "let answer = 1",
        "diagnostics": true,
        "wait_ms": 2_000,
    });
    let resp = aft.send(&serde_json::to_string(&req).unwrap());
    let elapsed = start.elapsed();

    assert_eq!(resp["success"], true, "edit_match should succeed: {resp:?}");
    let diagnostics = resp["lsp_diagnostics"]
        .as_array()
        .expect("lsp_diagnostics array");
    assert_eq!(
        diagnostics.len(),
        1,
        "expected fresh diagnostics after the warm LSP edit: {resp:?}"
    );
    assert_eq!(diagnostics[0]["message"], "test diagnostic after change");
    assert!(
        elapsed < std::time::Duration::from_millis(4_000),
        "expected event-driven wait, elapsed: {elapsed:?}, resp: {resp:?}"
    );

    let status = aft.shutdown();
    assert!(status.success());
}

#[test]
fn edit_match_multiple_occurrences_returns_candidates() {
    let mut aft = AftProcess::spawn();
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("match_ambig.ts");

    // Write a file with a repeated string
    let content = "const a = \"hello\";\nconst b = \"hello\";\nconst c = \"world\";\n";
    fs::write(&target, content).unwrap();

    let req = serde_json::json!({
        "id": "em-2",
        "command": "edit_match",
        "file": target.display().to_string(),
        "match": "hello",
        "replacement": "bye"
    });
    let resp = aft.send(&serde_json::to_string(&req).unwrap());

    assert_eq!(
        resp["success"], false,
        "ambiguous response should be an error: {:?}",
        resp
    );
    assert_eq!(resp["code"], "ambiguous_match");
    let message = resp["message"].as_str().unwrap_or_default();
    assert!(message.starts_with("Found 2 matches."));
    assert!(message.contains("occurrence"));
    assert!(message.contains("1-based"));
    assert!(message.contains("2 occurrences: #1 at line 1, #2 at line 2"));
    assert!(!message.contains("0-based"));
    assert!(!message.contains("0-indexed"));
    let occurrences = resp["occurrences"]
        .as_array()
        .expect("should have occurrences array");
    assert_eq!(occurrences.len(), 2, "should have exactly 2 occurrences");

    // Each occurrence should have index, line, context
    for occ in occurrences {
        assert!(
            occ["occurrence"].is_number(),
            "should have 1-based occurrence: {:?}",
            occ
        );
        assert!(occ["line"].is_number(), "should have line: {:?}", occ);
        assert!(occ["context"].is_string(), "should have context: {:?}", occ);
    }

    // File should be unchanged
    assert_eq!(
        fs::read_to_string(&target).unwrap(),
        content,
        "file should not be modified"
    );

    let _ = fs::remove_file(&target);
    let status = aft.shutdown();
    assert!(status.success());
}

#[test]
fn edit_match_with_occurrence_selector() {
    let mut aft = AftProcess::spawn();
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("match_occ.ts");

    // Write a file with a repeated string
    let content = "const a = \"hello\";\nconst b = \"hello\";\nconst c = \"world\";\n";
    fs::write(&target, content).unwrap();

    // Select occurrence 2 (the second match)
    let req = serde_json::json!({
        "id": "em-3",
        "command": "edit_match",
        "file": target.display().to_string(),
        "match": "hello",
        "replacement": "bye",
         "occurrence": 2
    });
    let resp = aft.send(&serde_json::to_string(&req).unwrap());

    assert_eq!(
        resp["success"], true,
        "edit_match with occurrence should succeed: {:?}",
        resp
    );
    assert_eq!(resp["replacements"], 1);

    // Verify: first "hello" untouched, second replaced
    let result = fs::read_to_string(&target).unwrap();
    assert!(
        result.contains("const a = \"hello\""),
        "first occurrence should be untouched"
    );
    assert!(
        result.contains("const b = \"bye\""),
        "second occurrence should be replaced"
    );

    let _ = fs::remove_file(&target);
    let status = aft.shutdown();
    assert!(status.success());
}

#[test]
fn edit_match_no_match() {
    let mut aft = AftProcess::spawn();
    let file = fixture_path("sample.ts");

    let req = serde_json::json!({
        "id": "em-4",
        "command": "edit_match",
        "file": file.display().to_string(),
        "match": "this_string_does_not_exist_anywhere",
        "replacement": "export const add"
    });
    let resp = aft.send(&serde_json::to_string(&req).unwrap());

    assert_eq!(
        resp["success"], false,
        "should fail for no match: {:?}",
        resp
    );
    assert_eq!(resp["code"], "match_not_found");
    assert!(resp["message"]
        .as_str()
        .unwrap_or_default()
        .contains("newString is already present at line 7; the edit may already be applied."));

    let status = aft.shutdown();
    assert!(status.success());
}

// Regression for #132: edit_match must treat literal paths with brackets as
// single-file edits, not glob patterns. Brackets (`[]`) are glob metacharacters,
// so the old character-detection heuristic misclassified real file paths.
#[test]
fn edit_match_handles_brackets_in_literal_path() {
    let mut aft = AftProcess::spawn();
    let dir = tempfile::tempdir().unwrap();
    let subdir = dir.path().join("[another]");
    fs::create_dir_all(&subdir).unwrap();
    let target = subdir.join("file.ts");
    fs::write(&target, "const value = OLD;\n").unwrap();

    let req = serde_json::json!({
        "id": "em-brackets",
        "command": "edit_match",
        "file": target.display().to_string(),
        "match": "OLD",
        "replacement": "NEW"
    });
    let resp = aft.send(&serde_json::to_string(&req).unwrap());

    assert_eq!(
        resp["success"], true,
        "edit_match should succeed for path with brackets: {:?}",
        resp
    );
    assert_eq!(resp["replacements"], 1);
    let content = fs::read_to_string(&target).unwrap();
    assert!(
        content.contains("NEW"),
        "replacement should apply: {}",
        content
    );
    assert!(
        !content.contains("OLD"),
        "original text should be gone: {}",
        content
    );

    let status = aft.shutdown();
    assert!(status.success());
}

// Sanity check: parentheses are also called out in the issue, but they are
// not glob metacharacters, so they were never misclassified. This test only
// ensures literal paths containing them remain single-file edits.
#[test]
fn edit_match_handles_parentheses_in_literal_path() {
    let mut aft = AftProcess::spawn();
    let dir = tempfile::tempdir().unwrap();
    let subdir = dir.path().join("(something)");
    fs::create_dir_all(&subdir).unwrap();
    let target = subdir.join("file.ts");
    fs::write(&target, "const value = OLD;\n").unwrap();

    let req = serde_json::json!({
        "id": "em-parens",
        "command": "edit_match",
        "file": target.display().to_string(),
        "match": "OLD",
        "replacement": "NEW"
    });
    let resp = aft.send(&serde_json::to_string(&req).unwrap());

    assert_eq!(
        resp["success"], true,
        "edit_match should succeed for path with parentheses: {:?}",
        resp
    );
    assert_eq!(resp["replacements"], 1);
    let content = fs::read_to_string(&target).unwrap();
    assert!(
        content.contains("NEW"),
        "replacement should apply: {}",
        content
    );
    assert!(
        !content.contains("OLD"),
        "original text should be gone: {}",
        content
    );

    let status = aft.shutdown();
    assert!(status.success());
}

// Regression for #132: relative paths with brackets must also be treated as
// literal single-file edits when resolved against the configured project root.
#[test]
fn edit_match_handles_brackets_in_relative_literal_path() {
    let mut aft = AftProcess::spawn();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let subdir = root.join("[another]");
    fs::create_dir_all(&subdir).unwrap();
    let target = subdir.join("file.ts");
    fs::write(&target, "const value = OLD;\n").unwrap();

    let configure = aft.send(
        &serde_json::json!({
            "id": "cfg-restrict",
            "command": "configure",
            "harness": "opencode",
            "project_root": root.to_string_lossy(),
            "config": user_config(serde_json::json!({ "file_access": {"outside_project": "refuse"} }))
        })
        .to_string(),
    );
    assert_eq!(
        configure["success"], true,
        "configure should succeed: {configure:?}"
    );

    let req = serde_json::json!({
        "id": "em-brackets-relative",
        "command": "edit_match",
        "file": "[another]/file.ts",
        "match": "OLD",
        "replacement": "NEW"
    });
    let resp = aft.send(&serde_json::to_string(&req).unwrap());

    assert_eq!(
        resp["success"], true,
        "edit_match should succeed for relative path with brackets: {:?}",
        resp
    );
    assert_eq!(resp["replacements"], 1);
    let content = fs::read_to_string(&target).unwrap();
    assert!(
        content.contains("NEW"),
        "replacement should apply: {}",
        content
    );
    assert!(
        !content.contains("OLD"),
        "original text should be gone: {}",
        content
    );

    let status = aft.shutdown();
    assert!(status.success());
}

fn edit_tool_call(
    aft: &mut AftProcess,
    id: &str,
    arguments: serde_json::Value,
) -> serde_json::Value {
    aft.send(
        &serde_json::json!({ "id": id, "command": "tool_call", "name": "edit", "arguments": arguments })
            .to_string(),
    )
}

// Regression for #486: the agent-facing `edit` tool must send multi-item and
// line-range edits on an existing bracketed path (a Next.js dynamic route) to
// the single-file batch command instead of refusing it as a glob target.
#[test]
fn edit_tool_batches_and_line_ranges_on_existing_bracketed_path() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let route = root.join("app/[id]");
    fs::create_dir_all(&route).unwrap();
    let page = route.join("page.tsx");
    fs::write(
        &page,
        "const first = 1;\nconst second = 2;\nconst third = 3;\n",
    )
    .unwrap();

    let mut aft = AftProcess::spawn();
    let configured = aft.configure(root);
    assert_eq!(configured["success"], true, "{configured:?}");

    let batched = edit_tool_call(
        &mut aft,
        "bracketed-two-items",
        serde_json::json!({
            "path": "app/[id]/page.tsx",
            "edits": [
                { "oldString": "first = 1", "newString": "first = 10" },
                { "oldString": "second = 2", "newString": "second = 20" },
            ],
        }),
    );
    assert_eq!(batched["success"], true, "two-item batch: {batched:?}");
    assert_eq!(
        fs::read_to_string(&page).unwrap(),
        "const first = 10;\nconst second = 20;\nconst third = 3;\n"
    );

    let line_range = edit_tool_call(
        &mut aft,
        "bracketed-line-range",
        serde_json::json!({
            "path": "app/[id]/page.tsx",
            "edits": [{ "startLine": 3, "endLine": 3, "content": "const third = 30;" }],
        }),
    );
    assert_eq!(line_range["success"], true, "line range: {line_range:?}");
    assert_eq!(
        fs::read_to_string(&page).unwrap(),
        "const first = 10;\nconst second = 20;\nconst third = 30;\n"
    );

    assert!(aft.shutdown().success());
}

// The same edits on a bracketed file outside the project ask for the folder, as
// for any other file there. Without the approval, the existence of the file is
// not known, so the target must not be refused as a glob.
#[test]
fn edit_tool_asks_for_a_bracketed_path_outside_the_project() {
    let project = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir_in(crate::helpers::cargo_manifest_dir()).unwrap();
    let route = outside.path().join("app/[id]");
    fs::create_dir_all(&route).unwrap();
    let page = route.join("page.tsx");
    let original = "const first = 1;\nconst second = 2;\n";
    fs::write(&page, original).unwrap();

    let mut aft = AftProcess::spawn();
    let configured = aft.configure(project.path());
    assert_eq!(configured["success"], true, "{configured:?}");

    let mut arguments = serde_json::json!({
        "path": page,
        "edits": [
            { "oldString": "first = 1", "newString": "first = 10" },
            { "oldString": "second = 2", "newString": "second = 20" },
        ],
    });
    let ask = edit_tool_call(&mut aft, "outside-ask", arguments.clone());
    assert_eq!(ask["code"], "permission_required", "{ask:?}");
    let asked = |answer: &serde_json::Value| {
        answer["asks"]
            .as_array()
            .expect("asks")
            .iter()
            .map(|ask| PathBuf::from(ask["path"].as_str().expect("path")))
            .collect::<Vec<_>>()
    };
    let canonical = crate::helpers::canonicalize_like_product(&page);
    assert!(!asked(&ask).is_empty(), "{ask:?}");
    for path in asked(&ask) {
        assert_eq!(path, canonical, "{ask:?}");
    }
    assert_eq!(fs::read_to_string(&page).unwrap(), original);

    // The answer before the approval does not tell if the file exists.
    let mut missing = arguments.clone();
    missing["path"] = serde_json::json!(route.join("none.tsx"));
    let missing = edit_tool_call(&mut aft, "outside-missing", missing);
    assert_eq!(missing["code"], "permission_required", "{missing:?}");
    assert_eq!(asked(&missing).len(), asked(&ask).len(), "{missing:?}");

    arguments["permissions_granted"] = ask["asks"]
        .as_array()
        .expect("asks")
        .iter()
        .map(|ask| ask["grant_id"].clone())
        .collect();
    let edited = edit_tool_call(&mut aft, "outside-approved", arguments);
    assert_eq!(edited["success"], true, "{edited:?}");
    assert_eq!(
        fs::read_to_string(&page).unwrap(),
        "const first = 10;\nconst second = 20;\n"
    );

    // A spelling that is almost never a file name does not ask first.
    for name in ["*.tsx", "pag?.tsx"] {
        let glob = edit_tool_call(
            &mut aft,
            "outside-glob",
            serde_json::json!({
                "path": route.join(name),
                "edits": [
                    { "oldString": "first", "newString": "a" },
                    { "oldString": "second", "newString": "b" },
                ],
            }),
        );
        assert_eq!(glob["code"], "invalid_request", "{name}: {glob:?}");
    }

    assert!(aft.shutdown().success());
}

// Where a rule denies the folder, the edit gives the refusal of that rule, as
// for a file without brackets, and nobody is asked.
#[test]
fn edit_tool_gives_the_refusal_for_a_denied_bracketed_path() {
    for (case, code) in [
        ("refuse", "path_outside_root"),
        ("read_deny", "denied_floor"),
    ] {
        let project = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir_in(crate::helpers::cargo_manifest_dir()).unwrap();
        let original = "const first = 1;\nconst second = 2;\n";
        let pages = ["plain", "[id]"].map(|name| {
            let route = outside.path().join(name);
            fs::create_dir_all(&route).unwrap();
            fs::write(route.join("page.tsx"), original).unwrap();
            route.join("page.tsx")
        });

        let mut aft = AftProcess::spawn();
        let config = if case == "refuse" {
            serde_json::json!({ "file_access": { "outside_project": "refuse" } })
        } else {
            serde_json::json!({ "sandbox": { "read_deny": [outside.path()] } })
        };
        let configured = aft.send(
            &serde_json::json!({
                "id": "cfg-denied-brackets",
                "command": "configure",
                "harness": "opencode",
                "project_root": project.path(),
                "config": user_config(config),
            })
            .to_string(),
        );
        assert_eq!(configured["success"], true, "{case}: {configured:?}");

        for page in &pages {
            let refused = edit_tool_call(
                &mut aft,
                "denied-brackets",
                serde_json::json!({
                    "path": page,
                    "edits": [
                        { "oldString": "first = 1", "newString": "first = 10" },
                        { "oldString": "second = 2", "newString": "second = 20" },
                    ],
                }),
            );
            assert_eq!(
                refused["code"],
                code,
                "{case} {}: {refused:?}",
                page.display()
            );
            assert_eq!(fs::read_to_string(page).unwrap(), original);
        }
        assert!(aft.shutdown().success());
    }
}

// The other side of the #486 fix above: when nothing exists at the literal
// bracketed path, the spelling is a glob and keeps today's behaviour. A single
// find/replace edits every match; batches and line ranges are refused before
// anything is written.
#[test]
fn edit_tool_keeps_glob_behaviour_when_bracketed_path_does_not_exist() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let src = root.join("src");
    fs::create_dir_all(&src).unwrap();
    let a = src.join("a.ts");
    let b = src.join("b.ts");
    fs::write(&a, "export const a = \"OLD\";\n").unwrap();
    fs::write(&b, "export const b = \"OLD\";\n").unwrap();

    let mut aft = AftProcess::spawn();
    let configured = aft.configure(root);
    assert_eq!(configured["success"], true, "{configured:?}");

    for (label, pattern) in [("bracket class", "src/[ab].ts"), ("star", "src/*.ts")] {
        for (shape, edits) in [
            (
                "two items",
                serde_json::json!([
                    { "oldString": "OLD", "newString": "NEW" },
                    { "oldString": "export", "newString": "export" },
                ]),
            ),
            (
                "line range",
                serde_json::json!([{ "startLine": 1, "endLine": 1, "content": "x" }]),
            ),
        ] {
            let refused = edit_tool_call(
                &mut aft,
                "glob-refused",
                serde_json::json!({ "path": pattern, "edits": edits }),
            );
            assert_eq!(refused["success"], false, "{label} {shape}: {refused:?}");
            assert_eq!(
                refused["code"], "invalid_request",
                "{label} {shape}: {refused:?}"
            );
            assert!(
                refused["message"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("glob targets support exactly one find/replace edit"),
                "{label} {shape}: {refused:?}"
            );
        }
        assert_eq!(
            fs::read_to_string(&a).unwrap(),
            "export const a = \"OLD\";\n"
        );
        assert_eq!(
            fs::read_to_string(&b).unwrap(),
            "export const b = \"OLD\";\n"
        );
    }

    let globbed = edit_tool_call(
        &mut aft,
        "bracket-glob-single",
        serde_json::json!({
            "path": "src/[ab].ts",
            "edits": [{ "oldString": "OLD", "newString": "NEW" }],
        }),
    );
    assert_eq!(globbed["success"], true, "{globbed:?}");
    assert_eq!(
        fs::read_to_string(&a).unwrap(),
        "export const a = \"NEW\";\n"
    );
    assert_eq!(
        fs::read_to_string(&b).unwrap(),
        "export const b = \"NEW\";\n"
    );

    let starred = edit_tool_call(
        &mut aft,
        "star-glob-single",
        serde_json::json!({
            "path": "src/*.ts",
            "edits": [{ "oldString": "NEW", "newString": "DONE" }],
        }),
    );
    assert_eq!(starred["success"], true, "{starred:?}");
    assert_eq!(
        fs::read_to_string(&a).unwrap(),
        "export const a = \"DONE\";\n"
    );
    assert_eq!(
        fs::read_to_string(&b).unwrap(),
        "export const b = \"DONE\";\n"
    );

    assert!(aft.shutdown().success());
}

// ============================================================================
// batch command tests
// ============================================================================

#[test]
fn batch_table_replace_all_preserves_fuzzy_boundaries() {
    let mut aft = AftProcess::spawn();
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("table.md");
    fs::write(
        &target,
        "  | For  a task | b |  \n  | For  a task | b |  \n",
    )
    .unwrap();
    let resp = aft.send(&serde_json::json!({
        "id": "batch-table", "command": "batch", "file": target,
        "edits": [{"oldString": "| For a task | b |", "newString": "| Changed | b |", "replaceAll": true}]
    }).to_string());
    assert_eq!(resp["success"], true, "{resp:?}");
    assert_eq!(resp["fuzzy_matches"].as_array().unwrap().len(), 2);
    assert_eq!(
        fs::read_to_string(&target).unwrap(),
        "  | Changed | b |  \n  | Changed | b |  \n"
    );
    assert!(aft.shutdown().success());
}

#[test]
fn batch_multiple_edits() {
    let mut aft = AftProcess::spawn();
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("batch_multi.ts");

    let content = "const greeting = \"hello\";\nconst farewell = \"goodbye\";\nconst count = 42;\n";
    fs::write(&target, content).unwrap();

    let req = serde_json::json!({
        "id": "b-1",
        "command": "batch",
        "file": target.display().to_string(),
        "edits": [
            { "match": "hello", "replacement": "hi" },
            { "match": "goodbye", "replacement": "bye" }
        ]
    });
    let resp = aft.send(&serde_json::to_string(&req).unwrap());

    assert_eq!(resp["success"], true, "batch should succeed: {:?}", resp);
    assert_eq!(resp["edits_applied"], 2);
    assert!(resp["backup_id"].is_string(), "should have backup_id");

    let result = fs::read_to_string(&target).unwrap();
    assert!(
        result.contains("\"hi\""),
        "first edit should apply: {}",
        result
    );
    assert!(
        result.contains("\"bye\""),
        "second edit should apply: {}",
        result
    );
    assert!(
        result.contains("count = 42"),
        "untouched line should remain"
    );

    let _ = fs::remove_file(&target);
    let status = aft.shutdown();
    assert!(status.success());
}

#[test]
fn batch_reports_aggregate_diff_counts() {
    // Regression: batch responses used to report `edits_applied` but no `diff`,
    // so the agent-facing summary said "Edited (+0/-0, N edits)" even when
    // content changed. With include_diff, batch must return aggregate
    // additions/deletions across all edits (computed source -> final content).
    let mut aft = AftProcess::spawn();
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("batch_diff.ts");

    // Two line replacements (each is -1/+1) plus one pure insertion line.
    let content = "const a = 1;\nconst b = 2;\nconst c = 3;\n";
    fs::write(&target, content).unwrap();

    let req = serde_json::json!({
        "id": "b-diff-1",
        "command": "batch",
        "file": target.display().to_string(),
        "include_diff": true,
        "edits": [
            { "match": "const a = 1;", "replacement": "const a = 10;\nconst aa = 11;" },
            { "match": "const b = 2;", "replacement": "const b = 20;" }
        ]
    });
    let resp = aft.send(&serde_json::to_string(&req).unwrap());

    assert_eq!(resp["success"], true, "batch should succeed: {:?}", resp);
    assert_eq!(resp["edits_applied"], 2);
    let diff = &resp["diff"];
    assert!(
        diff.is_object(),
        "batch must include aggregate diff counts: {:?}",
        resp
    );
    // a: 1->2 lines (a=10 + aa=11) => +2/-1 ; b: 1->1 line => +1/-1.
    // Aggregate: additions = 3, deletions = 2.
    assert_eq!(diff["additions"], 3, "additions mismatch: {:?}", diff);
    assert_eq!(diff["deletions"], 2, "deletions mismatch: {:?}", diff);

    let _ = fs::remove_file(&target);
    let status = aft.shutdown();
    assert!(status.success());
}

#[test]
fn batch_rollback_on_failure() {
    let mut aft = AftProcess::spawn();
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("batch_rollback.ts");

    let content = "const greeting = \"hello\";\nconst count = 42;\n";
    fs::write(&target, content).unwrap();

    // First edit is valid, second has a match that doesn't exist
    let req = serde_json::json!({
        "id": "b-2",
        "command": "batch",
        "file": target.display().to_string(),
        "edits": [
            { "match": "hello", "replacement": "hi" },
            { "match": "nonexistent_string", "replacement": "nope" }
        ]
    });
    let resp = aft.send(&serde_json::to_string(&req).unwrap());

    assert_eq!(resp["success"], false, "batch should fail: {:?}", resp);
    assert_eq!(resp["code"], "batch_edit_failed");
    let message = resp["message"].as_str().unwrap_or_default();
    assert!(message.starts_with("batch: edit[1] match 'nonexistent_string' not found in file"));
    assert!(message.contains("file has 2 lines"));
    assert!(!message.contains("Nearest candidate"));

    // File should be unchanged — no partial application, no backup taken
    let on_disk = fs::read_to_string(&target).unwrap();
    assert_eq!(
        on_disk, content,
        "file should be unchanged after failed batch"
    );

    let _ = fs::remove_file(&target);
    let status = aft.shutdown();
    assert!(status.success());
}

#[test]
fn batch_fuzzy_match() {
    let mut aft = AftProcess::spawn();
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("batch_fuzzy.ts");

    // Source has specific whitespace; edits use slightly different whitespace
    let content = "function greet() {\n    console.log(\"hello\");  \n    return true;\n}\n";
    fs::write(&target, content).unwrap();

    let req = serde_json::json!({
        "id": "b-fuzzy",
        "command": "batch",
        "file": target.display().to_string(),
        "edits": [
            // Trailing whitespace mismatch: source line has trailing spaces, match text doesn't
            { "match": "    console.log(\"hello\");", "replacement": "    console.log(\"hi\");" },
        ]
    });
    let resp = aft.send(&serde_json::to_string(&req).unwrap());

    assert_eq!(
        resp["success"], true,
        "batch fuzzy should succeed: {:?}",
        resp
    );
    assert_eq!(resp["edits_applied"], 1);

    let result = fs::read_to_string(&target).unwrap();
    assert!(
        result.contains("\"hi\""),
        "fuzzy edit should apply: {}",
        result
    );
    // Trailing spaces from the original line should be replaced (not left behind)
    assert!(
        !result.contains("\"hello\""),
        "old text should be gone: {}",
        result
    );

    let _ = fs::remove_file(&target);
    let status = aft.shutdown();
    assert!(status.success());
}

#[test]
fn batch_near_miss_reports_candidate_and_divergence() {
    let mut aft = AftProcess::spawn();
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("batch_near_miss.ts");
    let original = "const first = 1;\nconst actual = 2;\nconst last = 3;\n";
    fs::write(&target, original).unwrap();

    let req = serde_json::json!({
        "id": "b-near-miss",
        "command": "batch",
        "file": target.display().to_string(),
        "edits": [{
            "match": "const first = 1;\nconst expected = 2;\nconst last = 3;",
            "replacement": "const first = 1;\nconst actual = 2;\nconst last = 3;"
        }]
    });
    let resp = aft.send(&serde_json::to_string(&req).unwrap());

    assert_eq!(
        resp["success"], false,
        "batch near miss should fail: {resp:?}"
    );
    assert_eq!(resp["code"], "batch_edit_failed");
    let message = resp["message"].as_str().unwrap_or_default();
    assert!(message.starts_with("batch: edit[0] match 'const first = 1;"));
    assert!(message.contains("Nearest candidate at lines 1-3"));
    assert!(message.contains("- expected: const expected = 2;"));
    assert!(message.contains("+ actual: const actual = 2;"));
    assert!(message
        .contains("newString is already present at line 1; the edit may already be applied."));
    assert_eq!(fs::read_to_string(&target).unwrap(), original);

    let status = aft.shutdown();
    assert!(status.success());
}

// Regression: a batch fuzzy (oldString/newString) match whose range includes
// the trailing newline (line-based fuzzy passes do) must not merge the last
// replaced line with the next line when the replacement has no trailing newline
// (#83 class — edit_match had the fix, batch's string path did not).
#[test]
fn batch_fuzzy_preserves_trailing_newline() {
    let mut aft = AftProcess::spawn();
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("batch_nl.ts");
    // Trailing spaces force the rstrip fuzzy pass (pass 2).
    fs::write(
        &target,
        "function f() {\n  const a = 1;   \n  const b = 2;   \n  return a + b;\n}\n",
    )
    .unwrap();

    let req = serde_json::json!({
        "id": "b-nl",
        "command": "batch",
        "file": target.display().to_string(),
        "edits": [
            // Match has no trailing spaces (forces fuzzy) and the replacement has
            // no trailing newline (the bug condition).
            { "oldString": "  const a = 1;\n  const b = 2;", "newString": "  const c = 3;" },
        ]
    });
    let resp = aft.send(&serde_json::to_string(&req).unwrap());
    assert_eq!(resp["success"], true, "batch should succeed: {resp:?}");

    let result = fs::read_to_string(&target).unwrap();
    assert!(
        result.contains("  const c = 3;   \n  return a + b;"),
        "the line after the match must not be merged: {result:?}"
    );
    assert!(
        !result.contains("const c = 3;  return a + b;"),
        "last replaced line merged with the next line: {result:?}"
    );

    let _ = fs::remove_file(&target);
    let status = aft.shutdown();
    assert!(status.success());
}

#[test]
fn batch_line_range_edit() {
    let mut aft = AftProcess::spawn();
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("batch_linerange.ts");

    let content = "line zero\nline one\nline two\nline three\n";
    fs::write(&target, content).unwrap();

    // Replace line 2 (1-indexed, i.e. "line one") with new content
    let req = serde_json::json!({
        "id": "b-3",
        "command": "batch",
        "file": target.display().to_string(),
        "edits": [
            { "line_start": 2, "line_end": 2, "content": "replaced line\n" }
        ]
    });
    let resp = aft.send(&serde_json::to_string(&req).unwrap());

    assert_eq!(
        resp["success"], true,
        "batch line-range should succeed: {:?}",
        resp
    );
    assert_eq!(resp["edits_applied"], 1);

    let result = fs::read_to_string(&target).unwrap();
    assert!(result.contains("line zero"), "line 0 untouched");
    assert!(
        result.contains("replaced line"),
        "line 1 should be replaced"
    );
    assert!(
        !result.contains("line one"),
        "original line 1 should be gone"
    );
    assert!(result.contains("line two"), "line 2 untouched");

    let _ = fs::remove_file(&target);
    let status = aft.shutdown();
    assert!(status.success());
}

#[test]
fn batch_line_range_edit_with_bare_cr_replaces_the_requested_lf_line() {
    let mut aft = AftProcess::spawn();
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("batch_bare_cr.txt");
    fs::write(&target, "alpha\rbeta\ngamma\n").unwrap();

    let req = serde_json::json!({
        "id": "b-bare-cr",
        "command": "batch",
        "file": target.display().to_string(),
        "edits": [
            { "line_start": 2, "line_end": 2, "content": "replacement" }
        ]
    });
    let resp = aft.send(&serde_json::to_string(&req).unwrap());

    assert_eq!(
        resp["success"], true,
        "batch line-range should succeed: {resp:?}"
    );
    assert_eq!(
        fs::read_to_string(&target).unwrap(),
        "alpha\rbeta\nreplacement\n"
    );

    let status = aft.shutdown();
    assert!(status.success());
}

#[test]
fn batch_line_range_append_to_empty_file_does_not_prepend_newline() {
    let mut aft = AftProcess::spawn();
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("batch_empty_append.txt");
    fs::write(&target, b"").unwrap();

    let req = serde_json::json!({
        "id": "b-empty-append",
        "command": "batch",
        "file": target.display().to_string(),
        "edits": [
            { "line_start": 1, "line_end": 1, "content": "hello" }
        ]
    });
    let resp = aft.send(&serde_json::to_string(&req).unwrap());

    assert_eq!(
        resp["success"], true,
        "batch append should succeed: {resp:?}"
    );
    assert_eq!(
        fs::read(&target).unwrap(),
        b"hello\n",
        "appending to an empty file must not create a blank first line"
    );

    let status = aft.shutdown();
    assert!(status.success());
}

#[test]
fn batch_with_undo() {
    let mut aft = AftProcess::spawn();
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("batch_undo.ts");

    let original = "const x = 1;\nconst y = 2;\n";
    fs::write(&target, original).unwrap();

    // Apply batch
    let req = serde_json::json!({
        "id": "b-4",
        "command": "batch",
        "file": target.display().to_string(),
        "edits": [
            { "match": "const x = 1", "replacement": "const x = 100" },
            { "match": "const y = 2", "replacement": "const y = 200" }
        ]
    });
    let resp = aft.send(&serde_json::to_string(&req).unwrap());
    assert_eq!(resp["success"], true, "batch should succeed: {:?}", resp);

    // Verify edits applied
    let modified = fs::read_to_string(&target).unwrap();
    assert!(modified.contains("x = 100"), "should have x = 100");
    assert!(modified.contains("y = 200"), "should have y = 200");

    // Undo
    let undo_resp = aft.send(&format!(
        r#"{{"id":"b-4u","command":"undo","file":{}}}"#,
        crate::helpers::json_string(&target.display())
    ));
    assert_eq!(
        undo_resp["success"], true,
        "undo should succeed: {:?}",
        undo_resp
    );

    // Verify original restored
    let restored = fs::read_to_string(&target).unwrap();
    assert_eq!(restored, original, "undo should restore original content");

    let _ = fs::remove_file(&target);
    let status = aft.shutdown();
    assert!(status.success());
}

#[test]
fn batch_overlapping_ranges_returns_overlapping_edits_error() {
    let mut aft = AftProcess::spawn();
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("batch_overlap.txt");
    let original = "abcdefghij\n";
    fs::write(&target, original).unwrap();

    let req = serde_json::json!({
        "id": "b-overlap",
        "command": "batch",
        "file": target.display().to_string(),
        "edits": [
            { "match": "cdef", "replacement": "XXXX" },
            { "match": "defg", "replacement": "YYYY" }
        ]
    });
    let resp = aft.send(&serde_json::to_string(&req).unwrap());

    assert_eq!(resp["success"], false, "batch should fail: {:?}", resp);
    assert_eq!(resp["code"], "overlapping_edits");
    assert_eq!(
        resp["message"],
        "edits[0] (lines 1-1) and edits[1] (lines 1-1) overlap. Combine them into one edit; every edit is matched against the file as it was before the call."
    );
    assert_eq!(fs::read_to_string(&target).unwrap(), original);

    let status = aft.shutdown();
    assert!(status.success());
}

#[test]
fn batch_no_op_overlap_does_not_block_real_change() {
    let mut aft = AftProcess::spawn();
    let dir = tempfile::tempdir().unwrap();
    let original = "abcdefghij\nnext line\n";
    for (name, no_op) in [
        (
            "match",
            serde_json::json!({ "oldString": "cdef", "newString": "cdef" }),
        ),
        (
            "lines",
            serde_json::json!({ "line_start": 1, "line_end": 1, "content": "abcdefghij" }),
        ),
    ] {
        let target = dir.path().join(format!("{name}.txt"));
        fs::write(&target, original).unwrap();
        let req = serde_json::json!({
            "id": name,
            "command": "batch",
            "file": target,
            "edits": [no_op, { "match": "defg", "replacement": "YYYY" }]
        });
        let resp = aft.send(&serde_json::to_string(&req).unwrap());

        assert_eq!(
            resp["success"], true,
            "{name}: identity edit blocked real change: {resp:?}"
        );
        assert_eq!(resp["edits_applied"], 2);
        assert_eq!(
            fs::read_to_string(&target).unwrap(),
            "abcYYYYhij\nnext line\n"
        );
    }
    assert!(aft.shutdown().success());
}

#[test]
fn batch_of_only_identical_edits_succeeds_without_writing() {
    let mut aft = AftProcess::spawn();
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("identity.txt");
    let original = "alpha beta gamma\n";
    fs::write(&target, original).unwrap();
    let mut req = serde_json::json!({
        "id": "identity-preview",
        "command": "batch",
        "file": target,
        "preview": true,
        "edits": [
            { "match": "alpha", "replacement": "alpha" },
            { "match": "gamma", "replacement": "gamma" }
        ]
    });
    let preview = aft.send(&serde_json::to_string(&req).unwrap());
    assert_eq!(preview["success"], true, "{preview:?}");
    assert_eq!(preview["no_op"], true);
    assert_eq!(preview["edits_applied"], 2);
    assert_eq!(fs::read_to_string(&target).unwrap(), original);

    req["id"] = serde_json::json!("identity-apply");
    req["preview"] = serde_json::json!(false);
    let resp = aft.send(&serde_json::to_string(&req).unwrap());
    assert_eq!(resp["success"], true, "{resp:?}");
    assert_eq!(resp["nothing_written"], true, "{resp:?}");
    assert_eq!(fs::read_to_string(&target).unwrap(), original);
    assert!(aft.shutdown().success());
}

#[test]
fn batch_accepts_old_string_new_string_keys() {
    let mut aft = AftProcess::spawn();
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("batch_old_new.txt");
    let original = "alpha beta gamma\n";
    fs::write(&target, original).unwrap();

    let req = serde_json::json!({
        "id": "b-old-new",
        "command": "batch",
        "file": target.display().to_string(),
        "edits": [
            { "oldString": "alpha", "newString": "ALPHA" },
            { "oldString": "gamma", "newString": "GAMMA" }
        ]
    });
    let resp = aft.send(&serde_json::to_string(&req).unwrap());

    assert_eq!(resp["success"], true, "batch should succeed: {:?}", resp);
    assert_eq!(resp["edits_applied"], 2);
    assert_eq!(fs::read_to_string(&target).unwrap(), "ALPHA beta GAMMA\n");

    let status = aft.shutdown();
    assert!(status.success());
}

#[test]
fn batch_fuzzy_matching_covers_all_progressive_passes() {
    let mut aft = AftProcess::spawn();
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("batch_fuzzy_passes.txt");
    let original = concat!(
        "exact = 1\n",
        "trailing = 2   \n",
        "    trimmed = 3   \n",
        "normalized\u{00a0}space = 4\n"
    );
    fs::write(&target, original).unwrap();

    let req = serde_json::json!({
        "id": "b-fuzzy-passes",
        "command": "batch",
        "file": target.display().to_string(),
        "edits": [
            { "match": "exact = 1\n", "replacement": "exact = 10\n" },
            { "match": "trailing = 2\n", "replacement": "trailing = 20\n" },
            { "match": "trimmed = 3\n", "replacement": "trimmed = 30\n" },
            { "match": "normalized space = 4", "replacement": "normalized space = 40\n" }
        ]
    });
    let resp = aft.send(&serde_json::to_string(&req).unwrap());

    assert_eq!(resp["success"], true, "batch should succeed: {:?}", resp);
    assert_eq!(resp["edits_applied"], 4);
    assert_eq!(
        fs::read_to_string(&target).unwrap(),
        concat!(
            "exact = 10\n",
            "trailing = 20   \n",
            "    trimmed = 30   \n",
            "normalized space = 40\n"
        )
    );

    let status = aft.shutdown();
    assert!(status.success());
}

#[test]
fn batch_replace_all_replaces_every_occurrence() {
    let mut aft = AftProcess::spawn();
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("batch_replace_all.txt");
    fs::write(&target, "hello hello hello\n").unwrap();

    let req = serde_json::json!({
        "id": "b-replace-all",
        "command": "batch",
        "file": target.display().to_string(),
        "edits": [
            { "match": "hello", "replacement": "bye", "replaceAll": true }
        ]
    });
    let resp = aft.send(&serde_json::to_string(&req).unwrap());

    assert_eq!(resp["success"], true, "batch should succeed: {resp:?}");
    assert_eq!(resp["edits_applied"], 1);
    assert_eq!(fs::read_to_string(&target).unwrap(), "bye bye bye\n");

    let status = aft.shutdown();
    assert!(status.success());
}

#[test]
fn batch_replace_all_and_plain_edit_apply_atomically() {
    let mut aft = AftProcess::spawn();
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("batch_replace_all_mixed.txt");
    fs::write(&target, "red red blue\n").unwrap();

    let req = serde_json::json!({
        "id": "b-replace-all-mixed",
        "command": "batch",
        "file": target.display().to_string(),
        "edits": [
            { "match": "red", "replacement": "green", "replace_all": true },
            { "match": "blue", "replacement": "cyan" }
        ]
    });
    let resp = aft.send(&serde_json::to_string(&req).unwrap());

    assert_eq!(resp["success"], true, "batch should succeed: {resp:?}");
    assert_eq!(resp["edits_applied"], 2);
    assert_eq!(fs::read_to_string(&target).unwrap(), "green green cyan\n");

    let status = aft.shutdown();
    assert!(status.success());
}

#[test]
fn batch_replace_all_and_occurrence_are_mutually_exclusive() {
    let mut aft = AftProcess::spawn();
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("batch_replace_all_occurrence.txt");
    let original = "same same\n";
    fs::write(&target, original).unwrap();

    let req = serde_json::json!({
        "id": "b-replace-all-occurrence",
        "command": "batch",
        "file": target.display().to_string(),
        "edits": [
            { "match": "same", "replacement": "new", "replaceAll": true, "occurrence": 0 }
        ]
    });
    let resp = aft.send(&serde_json::to_string(&req).unwrap());

    assert_eq!(resp["success"], false, "batch should fail: {resp:?}");
    assert_eq!(resp["code"], "invalid_request");
    assert!(resp["message"]
        .as_str()
        .unwrap()
        .contains("mutually exclusive"));
    assert_eq!(fs::read_to_string(&target).unwrap(), original);

    let status = aft.shutdown();
    assert!(status.success());
}

#[test]
fn batch_replace_all_expansion_uses_overlap_guard() {
    let mut aft = AftProcess::spawn();
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("batch_replace_all_overlap.txt");
    let original = "alpha alpha\n";
    fs::write(&target, original).unwrap();

    let req = serde_json::json!({
        "id": "b-replace-all-overlap",
        "command": "batch",
        "file": target.display().to_string(),
        "edits": [
            { "match": "alpha", "replacement": "A", "replaceAll": true },
            { "match": "alpha alpha", "replacement": "B", "replaceAll": true }
        ]
    });
    let resp = aft.send(&serde_json::to_string(&req).unwrap());

    assert_eq!(resp["success"], false, "batch should fail: {resp:?}");
    assert_eq!(resp["code"], "overlapping_edits");
    assert_eq!(fs::read_to_string(&target).unwrap(), original);

    let status = aft.shutdown();
    assert!(status.success());
}

#[test]
fn batch_replace_all_supports_empty_replacement_deletion() {
    let mut aft = AftProcess::spawn();
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("batch_replace_all_delete.txt");
    fs::write(&target, "drop keep drop\n").unwrap();

    let req = serde_json::json!({
        "id": "b-replace-all-delete",
        "command": "batch",
        "file": target.display().to_string(),
        "edits": [
            { "oldString": "drop", "newString": "", "replace_all": true }
        ]
    });
    let resp = aft.send(&serde_json::to_string(&req).unwrap());

    assert_eq!(resp["success"], true, "batch should succeed: {resp:?}");
    assert_eq!(fs::read_to_string(&target).unwrap(), " keep \n");

    let status = aft.shutdown();
    assert!(status.success());
}

#[test]
fn batch_ambiguity_error_mentions_occurrence_and_replace_all() {
    let mut aft = AftProcess::spawn();
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("batch_ambiguous.txt");
    let original = "same same\n";
    fs::write(&target, original).unwrap();

    let req = serde_json::json!({
        "id": "b-ambiguous",
        "command": "batch",
        "file": target.display().to_string(),
        "edits": [{ "match": "same", "replacement": "new" }]
    });
    let resp = aft.send(&serde_json::to_string(&req).unwrap());

    assert_eq!(resp["success"], false, "batch should fail: {resp:?}");
    assert_eq!(resp["code"], "ambiguous_match");
    let message = resp["message"].as_str().unwrap();
    assert!(message.starts_with("batch: edits[0] match 'same' is ambiguous ("));
    assert!(message.contains("occurrence"));
    assert!(message.contains("1-based"));
    assert!(message.contains("2 occurrences: #1 at line 1, #2 at line 1"));
    assert!(!message.contains("0-based"));
    assert!(!message.contains("0-indexed"));
    assert!(message.contains("'replaceAll': true"));
    assert!(message.contains("edits[0]"));
    let occurrences = resp["occurrences"].as_array().expect("occurrences array");
    assert_eq!(occurrences.len(), 2);
    assert_eq!(occurrences[0]["occurrence"], 1);
    assert_eq!(occurrences[1]["occurrence"], 2);
    assert_eq!(occurrences[0]["line"], 1);
    assert_eq!(occurrences[1]["line"], 1);
    assert_eq!(occurrences[0]["context"], "same same");
    assert_eq!(fs::read_to_string(&target).unwrap(), original);

    let status = aft.shutdown();
    assert!(status.success());
}

#[test]
fn edit_match_replace_all_replaces_multiple_occurrences() {
    let mut aft = AftProcess::spawn();
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("match_replace_all.txt");
    let original = "hello hello hello\n";
    fs::write(&target, original).unwrap();

    let req = serde_json::json!({
        "id": "em-replace-all",
        "command": "edit_match",
        "file": target.display().to_string(),
        "match": "hello",
        "replacement": "bye",
        "replace_all": true,
        "replaceAll": true
    });
    let resp = aft.send(&serde_json::to_string(&req).unwrap());

    assert_eq!(
        resp["success"], true,
        "edit_match should succeed: {:?}",
        resp
    );
    assert_eq!(resp["replacements"], 3);
    assert_eq!(fs::read_to_string(&target).unwrap(), "bye bye bye\n");

    let status = aft.shutdown();
    assert!(status.success());
}

#[test]
fn replace_byte_range_invalid_ranges_return_errors() {
    let aft = AftProcess::spawn();
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("replace_invalid.txt");
    fs::write(&target, "abcdef").unwrap();
    let source = fs::read_to_string(&target).unwrap();

    let start_after_end = replace_byte_range(&source, 4, 2, "x").unwrap_err();
    assert_eq!(start_after_end.code(), "invalid_request");
    assert!(start_after_end.to_string().contains("start must be <= end"));

    let end_out_of_bounds = replace_byte_range(&source, 0, source.len() + 1, "x").unwrap_err();
    assert_eq!(end_out_of_bounds.code(), "invalid_request");
    assert!(end_out_of_bounds
        .to_string()
        .contains("end exceeds source length"));

    assert_eq!(fs::read_to_string(&target).unwrap(), "abcdef");

    let status = aft.shutdown();
    assert!(status.success());
}

#[test]
fn replace_byte_range_rejects_non_char_boundaries() {
    let aft = AftProcess::spawn();
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("replace_utf8.txt");
    fs::write(&target, "aéz").unwrap();
    let source = fs::read_to_string(&target).unwrap();

    let invalid_end = replace_byte_range(&source, 1, 2, "x").unwrap_err();
    assert_eq!(invalid_end.code(), "invalid_request");
    assert!(invalid_end
        .to_string()
        .contains("end is not a char boundary"));

    let invalid_start = replace_byte_range(&source, 2, 3, "x").unwrap_err();
    assert_eq!(invalid_start.code(), "invalid_request");
    assert!(invalid_start
        .to_string()
        .contains("start is not a char boundary"));

    assert_eq!(fs::read_to_string(&target).unwrap(), "aéz");

    let status = aft.shutdown();
    assert!(status.success());
}

// ============================================================================
// glob edit_match tests
// ============================================================================

#[test]
fn edit_match_glob_replaces_across_files() {
    let mut aft = AftProcess::spawn();
    let dir = tempfile::tempdir().unwrap();
    let dir_path = dir.path();

    fs::write(dir_path.join("a.ts"), "const x = \"OLD_VALUE\";\n").unwrap();
    fs::write(
        dir_path.join("b.ts"),
        "const y = \"OLD_VALUE\";\nconst z = \"OLD_VALUE\";\n",
    )
    .unwrap();
    fs::write(dir_path.join("c.json"), "{\"key\": \"OLD_VALUE\"}\n").unwrap();

    let req = serde_json::json!({
        "id": "glob-1",
        "command": "edit_match",
        "file": format!("{}/**/*.ts", dir_path.display()),
        "match": "OLD_VALUE",
        "replacement": "NEW_VALUE"
    });
    let resp = aft.send(&serde_json::to_string(&req).unwrap());

    assert_eq!(
        resp["success"], true,
        "glob edit should succeed: {:?}",
        resp
    );
    assert_eq!(resp["total_files"], 2, "should match 2 .ts files");
    assert_eq!(
        resp["total_replacements"], 3,
        "should replace 3 occurrences"
    );
    assert!(resp["files"].is_array(), "should have files array");
    assert_eq!(resp["files"].as_array().unwrap().len(), 2);

    let a_content = fs::read_to_string(dir_path.join("a.ts")).unwrap();
    assert!(
        a_content.contains("NEW_VALUE"),
        "a.ts should have NEW_VALUE"
    );
    assert!(
        !a_content.contains("OLD_VALUE"),
        "a.ts should not have OLD_VALUE"
    );

    let b_content = fs::read_to_string(dir_path.join("b.ts")).unwrap();
    assert_eq!(b_content.matches("NEW_VALUE").count(), 2);

    let c_content = fs::read_to_string(dir_path.join("c.json")).unwrap();
    assert!(
        c_content.contains("OLD_VALUE"),
        "c.json should be unchanged"
    );

    let status = aft.shutdown();
    assert!(status.success());
}

#[test]
fn edit_match_glob_no_matches_in_files() {
    let mut aft = AftProcess::spawn();
    let dir = tempfile::tempdir().unwrap();
    let dir_path = dir.path();

    fs::write(dir_path.join("a.ts"), "const x = 1;\n").unwrap();

    let req = serde_json::json!({
        "id": "glob-nomatch-1",
        "command": "edit_match",
        "file": format!("{}/*.ts", dir_path.display()),
        "match": "NONEXISTENT",
        "replacement": "whatever"
    });
    let resp = aft.send(&serde_json::to_string(&req).unwrap());

    assert_eq!(resp["success"], false);

    let status = aft.shutdown();
    assert!(status.success());
}

#[test]
fn edit_match_glob_no_files_matched() {
    let mut aft = AftProcess::spawn();
    let dir = tempfile::tempdir().unwrap();
    let dir_path = dir.path();

    let req = serde_json::json!({
        "id": "glob-nofiles-1",
        "command": "edit_match",
        "file": format!("{}/*.xyz", dir_path.display()),
        "match": "something",
        "replacement": "else"
    });
    let resp = aft.send(&serde_json::to_string(&req).unwrap());

    assert_eq!(resp["success"], false);

    let status = aft.shutdown();
    assert!(status.success());
}

#[test]
#[cfg(unix)]
fn edit_match_glob_formats_each_matched_file() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("biome.json"), "{}\n").unwrap();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("src/a.ts"), "export   const   a=\"OLD\";\n").unwrap();
    fs::write(root.join("src/b.ts"), "export   const   b=\"OLD\";\n").unwrap();
    install_executable(
        root,
        "biome",
        r#"#!/bin/sh
if [ "$1" = "--version" ]; then echo "biome 2.0.0"; exit 0; fi
file=""
for arg in "$@"; do file="${arg#--stdin-file-path=}"; done
echo "$file" >> "$(dirname "$file")/formatter-count.log"
sed -E '/^$/d; s/^export +const +([a-z]+) *= */export const \1 = /'
"#,
    );

    let path = path_with_node_bin(root);
    let mut aft = AftProcess::spawn_with_env(&[("PATH", path.as_os_str())]);
    let cfg = aft.send(
        &serde_json::json!({
            "id": "cfg-glob-fmt",
            "command": "configure",
            "harness": "opencode",
            "project_root": root.display().to_string(),
            "config": user_config(serde_json::json!({
                "format_on_edit": true,
                "formatter": { "typescript": "biome" }
            }))
        })
        .to_string(),
    );
    assert_eq!(cfg["success"], true, "configure should succeed: {cfg:?}");
    let resp = aft.send(
        &serde_json::json!({
            "id": "glob-fmt-success",
            "command": "edit_match",
            "file": format!("{}/*.ts", root.join("src").display()),
            "match": "OLD",
            "replacement": "NEW  VALUE"
        })
        .to_string(),
    );

    assert_eq!(resp["success"], true, "glob edit should succeed: {resp:?}");
    assert_eq!(resp["total_files"], 2);
    assert_eq!(resp["format_skipped_count"], 0);
    assert_eq!(resp["format_skip_reasons"].as_array().unwrap().len(), 0);
    let files = resp["files"].as_array().unwrap();
    assert!(files.iter().all(|f| f["formatted"] == true), "{resp:?}");
    assert!(files
        .iter()
        .all(|f| f.get("format_skipped_reason").is_none()));
    let count_log = fs::read_to_string(root.join("src/formatter-count.log")).unwrap();
    assert_eq!(count_log.lines().count(), 2);
    assert!(fs::read_to_string(root.join("src/a.ts"))
        .unwrap()
        .contains("export const a = \"NEW  VALUE\";"));

    let status = aft.shutdown();
    assert!(status.success());
}

#[test]
#[cfg(unix)]
fn edit_match_glob_reports_formatter_excluded_path_per_file_and_summary() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("src/a.ts"), "export const a = \"OLD\";\n").unwrap();
    fs::write(root.join("src/b.ts"), "export const b = \"OLD\";\n").unwrap();
    install_executable(
        root,
        "biome",
        "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo \"biome 2.0.0\"; exit 0; fi\necho \"No files were processed in the specified paths.\" >&2\nexit 1\n",
    );

    let path = path_with_node_bin(root);
    let mut aft = AftProcess::spawn_with_env(&[("PATH", path.as_os_str())]);
    let cfg = aft.send(
        &serde_json::json!({
            "id": "cfg-glob-excluded",
            "command": "configure",
            "harness": "opencode",
            "project_root": root.display().to_string(),
            "config": user_config(serde_json::json!({
                "format_on_edit": true,
                "formatter": { "typescript": "biome" }
            }))
        })
        .to_string(),
    );
    assert_eq!(cfg["success"], true, "configure should succeed: {cfg:?}");
    let resp = aft.send(
        &serde_json::json!({
            "id": "glob-fmt-excluded",
            "command": "edit_match",
            "file": format!("{}/*.ts", root.join("src").display()),
            "match": "OLD",
            "replacement": "NEW"
        })
        .to_string(),
    );

    assert_eq!(resp["success"], true, "glob edit should succeed: {resp:?}");
    assert_eq!(resp["format_skipped_count"], 2);
    assert_eq!(
        resp["format_skip_reasons"],
        serde_json::json!(["formatter_excluded_path"])
    );
    let files = resp["files"].as_array().unwrap();
    assert!(files.iter().all(|f| f["formatted"] == false), "{resp:?}");
    assert!(
        files
            .iter()
            .all(|f| f["format_skipped_reason"] == "formatter_excluded_path"),
        "{resp:?}"
    );

    let status = aft.shutdown();
    assert!(status.success());
}

#[test]
fn edit_match_glob_reports_format_on_edit_false_for_each_file() {
    let mut aft = AftProcess::spawn();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("biome.json"), "{}\n").unwrap();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("src/a.ts"), "export const a = \"OLD\";\n").unwrap();
    fs::write(root.join("src/b.ts"), "export const b = \"OLD\";\n").unwrap();
    let cfg = aft.send(
        &serde_json::json!({
            "id": "cfg-glob-disabled",
            "command": "configure",
            "harness": "opencode",
            "project_root": root.display().to_string(),
            "config": user_config(serde_json::json!({ "format_on_edit": false }))
        })
        .to_string(),
    );
    assert_eq!(cfg["success"], true, "configure should succeed: {cfg:?}");
    let resp = aft.send(
        &serde_json::json!({
            "id": "glob-fmt-disabled",
            "command": "edit_match",
            "file": format!("{}/*.ts", root.join("src").display()),
            "match": "OLD",
            "replacement": "NEW"
        })
        .to_string(),
    );

    assert_eq!(resp["success"], true, "glob edit should succeed: {resp:?}");
    assert_eq!(resp["format_skipped_count"], 2);
    assert_eq!(
        resp["format_skip_reasons"],
        serde_json::json!(["no_formatter_configured"])
    );
    let files = resp["files"].as_array().unwrap();
    assert!(files.iter().all(|f| f["formatted"] == false), "{resp:?}");
    assert!(
        files
            .iter()
            .all(|f| f["format_skipped_reason"] == "no_formatter_configured"),
        "{resp:?}"
    );

    let status = aft.shutdown();
    assert!(status.success());
}

#[test]
#[cfg(unix)]
fn edit_match_glob_mixed_success_and_skip_reasons() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("src/a.ts"), "export   const   a=\"OLD\";\n").unwrap();
    fs::write(root.join("src/b.py"), "x = 'OLD'\n").unwrap();
    fs::write(root.join("src/c.txt"), "OLD\n").unwrap();
    install_executable(
        root,
        "biome",
        r#"#!/bin/sh
if [ "$1" = "--version" ]; then echo "biome 2.0.0"; exit 0; fi
file=""
for arg in "$@"; do file="${arg#--stdin-file-path=}"; done
case "$file" in
  *.ts) sed -E '/^$/d; s/  +/ /g'; exit 0 ;;
  *.py) echo "No files were processed in the specified paths." >&2; exit 1 ;;
esac
exit 0
"#,
    );

    let path = path_with_node_bin(root);
    let mut aft = AftProcess::spawn_with_env(&[("PATH", path.as_os_str())]);
    let cfg = aft.send(
        &serde_json::json!({
            "id": "cfg-glob-mixed",
            "command": "configure",
            "harness": "opencode",
            "project_root": root.display().to_string(),
            "config": user_config(serde_json::json!({
                "format_on_edit": true,
                "formatter": { "typescript": "biome", "python": "biome" }
            }))
        })
        .to_string(),
    );
    assert_eq!(cfg["success"], true, "configure should succeed: {cfg:?}");
    let resp = aft.send(
        &serde_json::json!({
            "id": "glob-fmt-mixed",
            "command": "edit_match",
            "file": format!("{}/*", root.join("src").display()),
            "match": "OLD",
            "replacement": "NEW"
        })
        .to_string(),
    );

    assert_eq!(resp["success"], true, "glob edit should succeed: {resp:?}");
    assert_eq!(resp["total_files"], 3);
    assert_eq!(resp["format_skipped_count"], 2);
    assert_eq!(
        resp["format_skip_reasons"],
        serde_json::json!(["formatter_excluded_path", "unsupported_language"])
    );
    let files = resp["files"].as_array().unwrap();
    let ts = files
        .iter()
        .find(|f| f["file"].as_str().unwrap().ends_with("a.ts"))
        .unwrap();
    let py = files
        .iter()
        .find(|f| f["file"].as_str().unwrap().ends_with("b.py"))
        .unwrap();
    let txt = files
        .iter()
        .find(|f| f["file"].as_str().unwrap().ends_with("c.txt"))
        .unwrap();
    assert_eq!(ts["formatted"], true);
    assert!(ts.get("format_skipped_reason").is_none());
    assert_eq!(py["format_skipped_reason"], "formatter_excluded_path");
    assert_eq!(txt["format_skipped_reason"], "unsupported_language");

    let status = aft.shutdown();
    assert!(status.success());
}

// ============================================================================
// no_op honest reporting tests (v0.27.1, GitHub #45)
//
// Identity edits succeed without writing; an identical write is still refused;
// real changes retain diff information.
// ============================================================================

#[test]
fn edit_match_no_op_when_old_string_equals_new_string() {
    let mut aft = AftProcess::spawn();
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("identity.txt");
    fs::write(&target, "hello world\nfoo bar\n").unwrap();
    let original = fs::read(&target).unwrap();

    let req = serde_json::json!({
        "id": "no-op-identity",
        "command": "edit_match",
        "file": target.display().to_string(),
        "match": "foo",
        "replacement": "foo",
        "include_diff": true
    });
    let resp = aft.send(&serde_json::to_string(&req).unwrap());

    assert_eq!(resp["success"], true, "{resp:?}");
    assert_eq!(resp["nothing_written"], true, "{resp:?}");

    // File should genuinely be unchanged on disk
    assert_eq!(fs::read(&target).unwrap(), original);

    let _ = fs::remove_file(&target);
    let status = aft.shutdown();
    assert!(status.success());
}

#[test]
fn edit_match_no_op_absent_when_real_change_applied() {
    let mut aft = AftProcess::spawn();
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("real_change.txt");
    fs::write(&target, "hello world\nfoo bar\n").unwrap();

    let req = serde_json::json!({
        "id": "no-op-real",
        "command": "edit_match",
        "file": target.display().to_string(),
        "match": "foo",
        "replacement": "BAR",
        "include_diff": true
    });
    let resp = aft.send(&serde_json::to_string(&req).unwrap());

    assert_eq!(resp["success"], true);
    assert_eq!(resp["replacements"], 1);
    assert!(
        resp.get("no_op").is_none() || resp["no_op"] != true,
        "real change must NOT set no_op: true (got {resp:?})"
    );
    assert_eq!(resp["diff"]["additions"], 1);
    assert_eq!(resp["diff"]["deletions"], 1);

    let _ = fs::remove_file(&target);
    let status = aft.shutdown();
    assert!(status.success());
}

#[test]
fn write_no_op_when_content_identical_to_existing_file() {
    let mut aft = AftProcess::spawn();
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("same.txt");
    let body = "identical content\n";
    fs::write(&target, body).unwrap();

    let req = serde_json::json!({
        "id": "write-same",
        "command": "write",
        "file": target.display().to_string(),
        "content": body,
        "include_diff": true
    });
    let resp = aft.send(&serde_json::to_string(&req).unwrap());

    assert_eq!(
        resp["success"], false,
        "identity write should be rejected: {resp:?}"
    );
    assert_eq!(resp["code"], "no_change");

    let _ = fs::remove_file(&target);
    let status = aft.shutdown();
    assert!(status.success());
}

#[test]
fn write_no_op_absent_when_file_created() {
    // Creating a new file is not a "no-op" — there was no pre-state to compare
    // against. `created: true` is the signal; `no_op` should be unset.
    let mut aft = AftProcess::spawn();
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("brand_new.txt");
    let _ = fs::remove_file(&target);

    let req = serde_json::json!({
        "id": "write-new",
        "command": "write",
        "file": target.display().to_string(),
        "content": "fresh content\n",
        "include_diff": true
    });
    let resp = aft.send(&serde_json::to_string(&req).unwrap());

    assert_eq!(resp["success"], true);
    assert_eq!(resp["created"], true);
    assert!(
        resp.get("no_op").is_none() || resp["no_op"] != true,
        "create-file path must NOT set no_op: true (got {resp:?})"
    );

    let _ = fs::remove_file(&target);
    let status = aft.shutdown();
    assert!(status.success());
}

#[test]
fn write_no_op_absent_when_content_actually_differs() {
    let mut aft = AftProcess::spawn();
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("differs.txt");
    fs::write(&target, "original\n").unwrap();

    let req = serde_json::json!({
        "id": "write-diff",
        "command": "write",
        "file": target.display().to_string(),
        "content": "modified\n",
        "include_diff": true
    });
    let resp = aft.send(&serde_json::to_string(&req).unwrap());

    assert_eq!(resp["success"], true);
    assert_eq!(resp["created"], false);
    assert!(
        resp.get("no_op").is_none() || resp["no_op"] != true,
        "real overwrite must NOT set no_op: true (got {resp:?})"
    );
    assert_eq!(resp["diff"]["additions"], 1);
    assert_eq!(resp["diff"]["deletions"], 1);

    let _ = fs::remove_file(&target);
    let status = aft.shutdown();
    assert!(status.success());
}
