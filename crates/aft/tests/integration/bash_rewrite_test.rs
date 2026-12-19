// These integration tests build shell-style command strings with paths like
// `cat /tmp/x` or `grep needle /tmp/src`. On Windows, the equivalent paths
// contain backslashes (`C:\Users\...\src`) that the shell parser inside the
// rewrite engine treats as escape sequences, breaking command-line tokenization.
// The rewrite engine itself is platform-agnostic (538 unit tests pass on
// Windows); these scenario-driven integration tests are Unix-only by design.
//
// Real Windows agents that send `cat C:\path\file` to AFT bash would either
// quote the path or use forward slashes; the unit-test cases for both shapes
// live in the rewrite parser's own tests, not here.
#![cfg(unix)]

use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, SystemTime};

use aft::bash_rewrite::observation::apply_presentation_normalizations;
use aft::bash_rewrite::{parser, try_rewrite};
use aft::commands::edit_match::handle_edit_match;
use aft::config::Config;
use aft::context::AppContext;
use aft::hashline::integration::RegistrationRequest;
use aft::parser::TreeSitterProvider;
use aft::protocol::{RawRequest, DEFAULT_SESSION_ID};
use aft::sandbox_spawn::AuthenticatedPrincipal;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

// Warn-level log capture is shared across all integration test modules via a
// single process-global, thread-local-capturing logger. See test_helpers.
use crate::test_helpers::{
    init_test_logger, init_test_logger_with_level, take_logs, user_config, AftProcess,
};

fn context(root: &std::path::Path, enabled: bool) -> AppContext {
    aft::commands::register_shell_handlers();
    AppContext::new(
        Box::new(TreeSitterProvider::new()),
        crate::context_storage::isolate(Config {
            project_root: Some(root.to_path_buf()),
            experimental_bash_rewrite: enabled,
            file_access: aft_base::config::FileAccessConfig {
                outside_project: aft_base::config::OutsideProject::Refuse,
            },
            ..Config::default()
        }),
    )
    .with_test_checkpoint_store()
}

fn context_with_search(root: &std::path::Path, aft_search_registered: bool) -> AppContext {
    aft::commands::register_shell_handlers();
    AppContext::new(
        Box::new(TreeSitterProvider::new()),
        crate::context_storage::isolate(Config {
            project_root: Some(root.to_path_buf()),
            experimental_bash_rewrite: true,
            file_access: aft_base::config::FileAccessConfig {
                outside_project: aft_base::config::OutsideProject::Refuse,
            },
            aft_search_registered,
            ..Config::default()
        }),
    )
    .with_test_checkpoint_store()
}

fn request(command: &str, params: Value) -> RawRequest {
    RawRequest {
        id: "test".to_string(),
        command: command.to_string(),
        lsp_hints: None,
        session_id: None,
        params,
    }
}

fn rewrite(command: &str, ctx: &AppContext) -> Option<Value> {
    try_rewrite(command, None, ctx, &AuthenticatedPrincipal::FirstParty)
        .map(|response| response.data)
}

fn rewrite_with_session(command: &str, session_id: &str, ctx: &AppContext) -> Option<Value> {
    try_rewrite(
        command,
        Some(session_id),
        ctx,
        &AuthenticatedPrincipal::FirstParty,
    )
    .map(|response| response.data)
}

fn stable_hash_16(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn output(data: &Value) -> &str {
    data.get("output")
        .and_then(Value::as_str)
        .expect("rewrite output")
}

fn assert_rewritten(command: &str, ctx: &AppContext, tool: &str) -> Value {
    let data = rewrite(command, ctx).unwrap_or_else(|| panic!("{command} should rewrite"));
    assert!(
        output(&data).contains(&format!("Prefer `{tool}` tool over bash.")),
        "missing footer: {data:?}"
    );
    data
}

fn hashline_bash_payload(data: &Value) -> Vec<u8> {
    let normalized = apply_presentation_normalizations(
        output(data).as_bytes(),
        &["gutter-removal", "footer-removal"],
    )
    .expect("known presentation normalizations");
    let text = String::from_utf8(normalized).expect("hashline output is UTF-8");
    let mut lines = text.lines();
    let header = lines.next().expect("hashline output header");
    assert!(header.starts_with('[') && header.contains('#'), "{header}");
    let mut payload = lines
        .map(|line| {
            let (number, content) = line.split_once(':').expect("numbered bash read line");
            assert!(number.chars().all(|ch| ch.is_ascii_digit()), "{line}");
            content
        })
        .collect::<Vec<_>>()
        .join("\n")
        .into_bytes();
    if text.ends_with('\n') {
        payload.push(b'\n');
    }
    payload
}

#[test]
fn tail_from_line_and_existing_head_tail_forms_match_native_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let file = root.join("lines.txt");
    fs::write(&file, "one\ntwo\nthree\nfour\nfive\nsix\n").unwrap();
    let ctx = context(&root, true);
    ctx.hashline_bindings().register(
        &root,
        DEFAULT_SESSION_ID.to_string(),
        RegistrationRequest {
            configured_enabled: true,
            edit_slot_survives: true,
            read_slot_survives: true,
        },
    );

    for (utility, count) in [
        ("tail", "+2"),
        ("tail", "2"),
        ("head", "+3"),
        ("tail", "+0"),
        ("tail", "+1"),
    ] {
        let command = format!("{utility} -n {count} {}", file.display());
        let rewritten =
            rewrite(&command, &ctx).unwrap_or_else(|| panic!("{command} should rewrite"));
        let native = Command::new(format!("/usr/bin/{utility}"))
            .args(["-n", count])
            .arg(&file)
            .output()
            .unwrap();
        assert!(native.status.success());
        assert_eq!(
            hashline_bash_payload(&rewritten),
            native.stdout,
            "{command}"
        );
    }

    assert!(rewrite(&format!("tail -n +7 {}", file.display()), &ctx).is_none());
}

#[test]
fn rewrites_grep_and_rejects_pipes() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join("src")).unwrap();
    fs::write(dir.path().join("src/lib.rs"), "fn Needle() {}\n").unwrap();
    filetime::set_file_mtime(
        dir.path().join("src"),
        filetime::FileTime::from_system_time(SystemTime::now() - Duration::from_secs(61)),
    )
    .unwrap();
    let ctx = context(dir.path(), true);

    let data = rewrite(
        &format!("grep -rni needle {}", dir.path().join("src").display()),
        &ctx,
    )
    .expect("grep should rewrite");
    // grep/rg use the enforced code-search footer, not the generic "Prefer" one.
    assert!(
        output(&data).contains("DO NOT search code by running grep/rg in bash"),
        "missing enforced grep footer: {data:?}"
    );
    assert_eq!(data["success"], Value::Null);
    assert!(output(&data).contains("Needle"));
    assert!(rewrite("grep needle src | wc -l", &ctx).is_none());
    assert!(rewrite("grep -x needle src", &ctx).is_none());
}

#[test]
fn grep_with_non_edge_anchor_declines_to_native() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("env.txt");
    fs::write(&file, "$HOME\n").unwrap();
    let ctx = context(dir.path(), true);

    assert!(rewrite(&format!("grep '$HOME' {}", file.display()), &ctx).is_none());
}

#[test]
fn grep_footer_steers_to_aft_search_when_registered() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join("src")).unwrap();
    fs::write(dir.path().join("src/lib.rs"), "fn needle() {}\n").unwrap();
    filetime::set_file_mtime(
        dir.path(),
        filetime::FileTime::from_system_time(SystemTime::now() - Duration::from_secs(61)),
    )
    .unwrap();
    filetime::set_file_mtime(
        dir.path().join("src"),
        filetime::FileTime::from_system_time(SystemTime::now() - Duration::from_secs(61)),
    )
    .unwrap();
    let target = format!("grep -rni needle {}", dir.path().join("src").display());

    // Registered → footer names `aft_search`, not the grep tool.
    let registered = context_with_search(dir.path(), true);
    let data = rewrite(&target, &registered).expect("grep should rewrite");
    let out = output(&data);
    assert!(out.contains("Use the `aft_search` tool instead"), "{out}");
    assert!(!out.contains("Use the `grep` tool instead"), "{out}");

    // Not registered → footer falls back to the indexed grep tool.
    let not_registered = context_with_search(dir.path(), false);
    let data = rewrite(&target, &not_registered).expect("grep should rewrite");
    let out = output(&data);
    assert!(out.contains("Use the `grep` tool instead"), "{out}");
    assert!(!out.contains("Use the `aft_search` tool instead"), "{out}");
}

#[test]
fn grep_rewrite_rejects_oversized_regex_programs() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("notes.txt"), "needle\n").unwrap();
    let ctx = context(dir.path(), true);
    let pattern = "(a?){500000}";

    assert!(rewrite(&format!("grep '{pattern}' {}", dir.path().display()), &ctx).is_none());
}

#[test]
fn rewrites_rg_and_rejects_chains() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("notes.txt"), "alpha beta\n").unwrap();
    filetime::set_file_mtime(
        dir.path(),
        filetime::FileTime::from_system_time(SystemTime::now() - Duration::from_secs(61)),
    )
    .unwrap();
    let ctx = context(dir.path(), true);

    let data =
        rewrite(&format!("rg alpha {}", dir.path().display()), &ctx).expect("rg should rewrite");
    assert!(
        output(&data).contains("DO NOT search code by running grep/rg in bash"),
        "missing enforced rg footer: {data:?}"
    );
    assert!(output(&data).contains("alpha beta"));
    assert!(rewrite("rg alpha . && echo done", &ctx).is_none());
}

#[test]
fn rewrites_find_and_rejects_other_flags() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join("src")).unwrap();
    fs::write(dir.path().join("src/main.rs"), "fn main() {}\n").unwrap();
    let ctx = context(dir.path(), true);

    let data = assert_rewritten("find src -name '*.rs' -type f", &ctx, "glob");
    assert!(output(&data).contains("src/main.rs"));
    assert!(rewrite("find src -maxdepth 1 -name '*.rs'", &ctx).is_none());
}

#[test]
fn find_declines_ignored_files_directories_and_skipped_roots() {
    let dir = tempfile::tempdir().unwrap();
    let initialized = Command::new("/usr/bin/git")
        .args(["init", "-q"])
        .current_dir(dir.path())
        .status()
        .unwrap();
    assert!(initialized.success());
    fs::write(dir.path().join(".gitignore"), "*.log\nignored/\n").unwrap();
    fs::write(dir.path().join("ignored.log"), "hidden\n").unwrap();
    fs::create_dir_all(dir.path().join("ignored/src")).unwrap();
    fs::write(dir.path().join("ignored/src/inside.rs"), "fn inside() {}\n").unwrap();
    fs::create_dir_all(dir.path().join("sub")).unwrap();
    fs::create_dir_all(dir.path().join("node_modules/pkg")).unwrap();
    fs::write(dir.path().join("node_modules/pkg/package.json"), "{}\n").unwrap();
    let ctx = context(dir.path(), true);
    ctx.rebuild_gitignore();

    let ignored = Command::new("/usr/bin/find")
        .args([".", "-type", "f", "-name", "*.log"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(ignored.status.success());
    assert_eq!(ignored.stdout, b"./ignored.log\n");
    assert!(rewrite("find . -type f -name '*.log'", &ctx).is_none());

    let ignored_root = Command::new("/usr/bin/find")
        .args(["ignored", "-type", "f", "-name", "*.rs"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(ignored_root.status.success());
    assert_eq!(ignored_root.stdout, b"ignored/src/inside.rs\n");
    assert!(rewrite("find ignored -type f -name '*.rs'", &ctx).is_none());

    let directory = Command::new("/usr/bin/find")
        .args([".", "-name", "sub"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(directory.status.success());
    assert_eq!(directory.stdout, b"./sub\n");
    assert!(rewrite("find . -name sub", &ctx).is_none());

    assert!(rewrite("find node_modules -type f -name package.json", &ctx).is_none());
}

#[test]
fn find_files_only_unignored_tree_matches_native_sorted_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let initialized = Command::new("/usr/bin/git")
        .args(["init", "-q"])
        .current_dir(dir.path())
        .status()
        .unwrap();
    assert!(initialized.success());
    let root = fs::canonicalize(dir.path()).unwrap();
    fs::create_dir_all(root.join("src/nested")).unwrap();
    fs::write(root.join("src/lib.rs"), "pub fn lib() {}\n").unwrap();
    fs::write(root.join("src/nested/main.rs"), "fn main() {}\n").unwrap();
    fs::write(root.join("README.md"), "fixture\n").unwrap();
    let ctx = context(&root, true);

    let rewritten = rewrite("find . -type f -name '*.rs'", &ctx)
        .expect("complete files-only find should rewrite");
    let mut rewritten_paths = rewritten["files"]
        .as_array()
        .expect("glob files")
        .iter()
        .map(|path| {
            let path = Path::new(path.as_str().expect("glob file path"));
            let relative = path.strip_prefix(&root).expect("path under fixture root");
            format!("./{}", relative.display())
        })
        .collect::<Vec<_>>();
    rewritten_paths.sort();
    let rewritten_bytes = format!("{}\n", rewritten_paths.join("\n")).into_bytes();

    let native = Command::new("/usr/bin/find")
        .args([".", "-type", "f", "-name", "*.rs"])
        .current_dir(&root)
        .output()
        .unwrap();
    assert!(native.status.success());
    let mut native_paths = String::from_utf8(native.stdout)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect::<Vec<_>>();
    native_paths.sort();
    let native_bytes = format!("{}\n", native_paths.join("\n")).into_bytes();

    assert_eq!(rewritten_bytes, native_bytes);
}

#[test]
fn rewrites_cat_read_and_rejects_multiple_files() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("a.txt"), "hello\n").unwrap();
    fs::write(dir.path().join("b.txt"), "world\n").unwrap();
    let ctx = context(dir.path(), true);

    let data = assert_rewritten(
        &format!("cat {}", dir.path().join("a.txt").display()),
        &ctx,
        "read",
    );
    assert!(output(&data).contains("1: hello"));
    assert!(rewrite("cat a.txt b.txt", &ctx).is_none());
}

/// One standalone process, two sessions of one root: an OpenCode 2 session
/// that sends its tool names (`shell`, `patch`) on each request and a session
/// that sends none. Interleaved, each reply names the caller's own command
/// tool; nothing either session sent changes the other's text.
#[test]
fn standalone_rewrite_footer_names_each_sessions_own_command_tool() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    fs::write(project.path().join("a.txt"), "hello\n").unwrap();
    let mut aft = AftProcess::spawn();
    let configured = aft.send(
        &json!({
            "id": "configure-host-tool-names",
            "session_id": "opencode-2-session",
            "command": "configure",
            "harness": "opencode",
            "project_root": project.path(),
            "storage_dir": storage.path(),
            "config": user_config(json!({
                "bash": { "rewrite": true },
                "indexes": { "trigram": false, "semantic": false, "callgraph": false },
            })),
        })
        .to_string(),
    );
    assert_eq!(
        configured["success"], true,
        "configure failed: {configured:?}"
    );

    let names = json!({ "bash": "shell", "apply_patch": "patch" });
    for (index, (session, sent)) in [
        ("opencode-2-session", Some(&names)),
        ("default-session", None),
        ("opencode-2-session", Some(&names)),
        ("default-session", None),
    ]
    .into_iter()
    .enumerate()
    {
        let shell = if sent.is_some() { "shell" } else { "bash" };
        // The bridge sends a bash request with its arguments nested under
        // `params` and the envelope fields beside it at the top level.
        let mut request = json!({
            "id": format!("cat-{index}"),
            "session_id": session,
            "command": "bash",
            "params": {
                "command": format!("cat {}", project.path().join("a.txt").display()),
                "workdir": project.path(),
                "compressed": false,
            },
        });
        if let Some(sent) = sent {
            request["host_tool_names"] = sent.clone();
        }
        let reply = aft.send(&request.to_string());
        assert_eq!(reply["success"], true, "rewrite failed: {reply:?}");
        assert!(
            output(&reply).ends_with(&format!("Prefer `read` tool over {shell}.")),
            "{session}: {}",
            output(&reply)
        );

        let mut pwsh = json!({
            "id": format!("pwsh-{index}"),
            "session_id": session,
            "command": "bash",
            "params": { "command": "Write-Output hi", "shell": "powershell" },
        });
        if let Some(sent) = sent {
            pwsh["host_tool_names"] = sent.clone();
        }
        let reply = aft.send(&pwsh.to_string());
        if reply["code"] == "powershell_not_installed" {
            let message = reply["message"].as_str().unwrap_or_default();
            assert!(
                message.contains(&format!("call the {shell} tool without")),
                "{session}: {message}"
            );
        }
    }
}

#[test]
fn rewrites_cat_append_and_echo_append() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path(), true);

    let notes = dir.path().join("notes.txt");
    assert_rewritten(
        &format!("cat >> {} <<EOF\nfirst\nEOF", notes.display()),
        &ctx,
        "edit",
    );
    assert_rewritten(
        &format!("echo \"second line\" >> {}", notes.display()),
        &ctx,
        "edit",
    );
    assert_eq!(fs::read_to_string(notes).unwrap(), "first\nsecond line\n");
    assert!(rewrite("cat > notes.txt", &ctx).is_none());
}

#[test]
fn rewrite_append_uses_original_session_for_backups() {
    let parent = crate::test_helpers::manifest_dir().join("../../target/aft-bash-rewrite-tests");
    fs::create_dir_all(&parent).unwrap();
    let dir = tempfile::Builder::new()
        .prefix("case-")
        .tempdir_in(parent)
        .unwrap();
    let storage = tempfile::tempdir().unwrap();
    let file = dir.path().join("notes.txt");
    fs::write(&file, "before\n").unwrap();
    let ctx = context(dir.path(), true);
    ctx.update_config(|config| {
        config.storage_dir = Some(storage.path().to_path_buf());
    });
    ctx.backup()
        .lock()
        .set_storage_dir(storage.path().to_path_buf(), 168);
    let session_id = "bash-rewrite-session";

    rewrite_with_session(
        &format!("echo scoped >> {}", file.display()),
        session_id,
        &ctx,
    )
    .expect("session rewrite succeeds");

    let session_file = storage
        .path()
        .join("backups")
        .join(stable_hash_16(session_id.as_bytes()))
        .join("session.json");
    let marker = fs::read_to_string(session_file).expect("session marker exists");
    assert!(marker.contains(session_id), "marker: {marker}");
}

#[test]
fn rewrites_sed_range_and_rejects_other_forms() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("lines.txt"), "one\ntwo\nthree\n").unwrap();
    let ctx = context(dir.path(), true);

    let data = assert_rewritten(
        &format!("sed -n '2,3p' {}", dir.path().join("lines.txt").display()),
        &ctx,
        "read",
    );
    assert!(output(&data).contains("2: two"));
    assert!(output(&data).contains("3: three"));
    assert!(rewrite("sed 's/two/TWO/' lines.txt", &ctx).is_none());
}

#[test]
fn rewrites_ls_directory_and_rejects_unknown_flags() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join("src")).unwrap();
    fs::write(dir.path().join("src/lib.rs"), "fn lib() {}\n").unwrap();
    let ctx = context(dir.path(), true);

    // -A matches a directory read (no `.`/`..`); rewrite to read.
    let data = assert_rewritten(
        &format!("ls -A {}", dir.path().join("src").display()),
        &ctx,
        "read",
    );
    assert!(output(&data).contains("lib.rs"));
    assert!(rewrite("ls -h src", &ctx).is_none());
    // -a also prints `.` and `..`, which a directory read never returns.
    assert!(rewrite("ls -a src", &ctx).is_none());
}

#[test]
fn binary_rewrite_matches_bash_for_double_quoted_backslashes() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let preserved_path = project.path().join(r"read\q.txt");
    let stripped_path = project.path().join("readq.txt");
    fs::write(&preserved_path, "PRESERVED_READ_TARGET\n").unwrap();
    fs::write(&stripped_path, "WRONG_READ_TARGET\n").unwrap();

    let quoted_path = project.path().join("a\"q.txt");
    fs::write(&quoted_path, "ESCAPED_QUOTE_TARGET\n").unwrap();

    let mut aft = AftProcess::spawn();
    let configured = aft.send(
        &json!({
            "id": "configure-double-quote-backslashes",
            "session_id": "double-quote-backslashes",
            "command": "configure",
            "harness": "runner",
            "project_root": project.path(),
            "storage_dir": storage.path(),
            "config": user_config(json!({
                "bash": { "rewrite": true },
                "indexes": { "trigram": false, "semantic": false, "callgraph": false },
            })),
        })
        .to_string(),
    );
    assert_eq!(
        configured["success"], true,
        "configure failed: {configured:?}"
    );

    let preserved_command = format!(r#"cat "{}""#, preserved_path.display());
    let native_preserved = std::process::Command::new("/bin/bash")
        .args(["-lc", &preserved_command])
        .current_dir(project.path())
        .output()
        .unwrap();
    assert!(
        native_preserved.status.success(),
        "native cat failed: {native_preserved:?}"
    );
    let rewritten_preserved = aft.send(
        &json!({
            "id": "read-preserved-backslash",
            "session_id": "double-quote-backslashes",
            "command": "bash",
            "params": {
                "command": preserved_command,
                "workdir": project.path(),
                "compressed": false,
            },
        })
        .to_string(),
    );
    assert_eq!(
        rewritten_preserved["success"], true,
        "rewrite failed: {rewritten_preserved:?}"
    );
    let rewritten_stdout = format!(
        "{}\n",
        output(&rewritten_preserved)
            .lines()
            .next()
            .and_then(|line| line.strip_prefix("1: "))
            .expect("numbered read output")
    );
    assert_eq!(rewritten_stdout.as_bytes(), native_preserved.stdout);
    assert!(!output(&rewritten_preserved).contains("WRONG_READ_TARGET"));

    let escaped_quote_command = format!(
        "cat \"{}\"",
        quoted_path.display().to_string().replace('"', "\\\"")
    );
    let native_escaped = std::process::Command::new("/bin/bash")
        .args(["-lc", &escaped_quote_command])
        .current_dir(project.path())
        .output()
        .unwrap();
    assert!(
        native_escaped.status.success(),
        "native cat failed: {native_escaped:?}"
    );
    let rewritten_escaped = aft.send(
        &json!({
            "id": "read-escaped-quote",
            "session_id": "double-quote-backslashes",
            "command": "bash",
            "params": {
                "command": escaped_quote_command,
                "workdir": project.path(),
                "compressed": false,
            },
        })
        .to_string(),
    );
    assert_eq!(
        rewritten_escaped["success"], true,
        "rewrite failed: {rewritten_escaped:?}"
    );
    let rewritten_stdout = format!(
        "{}\n",
        output(&rewritten_escaped)
            .lines()
            .next()
            .and_then(|line| line.strip_prefix("1: "))
            .expect("numbered read output")
    );
    assert_eq!(rewritten_stdout.as_bytes(), native_escaped.stdout);

    let append_path = project.path().join(r"append\q.txt");
    let wrong_append_path = project.path().join("appendq.txt");
    fs::write(&append_path, "before\n").unwrap();
    fs::write(&wrong_append_path, "wrong-before\n").unwrap();
    let append_command = format!(r#"echo appended >> "{}""#, append_path.display());
    let native_append = std::process::Command::new("/bin/bash")
        .args(["-lc", &append_command])
        .current_dir(project.path())
        .output()
        .unwrap();
    assert!(
        native_append.status.success(),
        "native append failed: {native_append:?}"
    );
    let native_append_content = fs::read_to_string(&append_path).unwrap();
    fs::write(&append_path, "before\n").unwrap();

    let rewritten_append = aft.send(
        &json!({
            "id": "append-preserved-backslash",
            "session_id": "double-quote-backslashes",
            "command": "bash",
            "params": {
                "command": append_command,
                "workdir": project.path(),
                "compressed": false,
            },
        })
        .to_string(),
    );
    assert_eq!(
        rewritten_append["success"], true,
        "rewrite failed: {rewritten_append:?}"
    );
    assert_eq!(
        fs::read_to_string(&append_path).unwrap(),
        native_append_content
    );
    assert_eq!(
        fs::read_to_string(&wrong_append_path).unwrap(),
        "wrong-before\n"
    );
}

#[test]
fn binary_ls_rewrite_preserves_hidden_visibility_and_direct_read_default() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let tree = project.path().join("tree");
    fs::create_dir(&tree).unwrap();
    fs::write(tree.join("visible.txt"), "visible\n").unwrap();
    fs::write(tree.join(".secret"), "secret\n").unwrap();

    let mut aft = AftProcess::spawn();
    let configured = aft.send(
        &json!({
            "id": "configure-ls-hidden",
            "session_id": "ls-hidden-rewrite",
            "command": "configure",
            "harness": "runner",
            "project_root": project.path(),
            "storage_dir": storage.path(),
            "config": user_config(json!({
                "bash": { "rewrite": true },
                "indexes": { "trigram": false, "semantic": false, "callgraph": false },
            })),
        })
        .to_string(),
    );
    assert_eq!(
        configured["success"], true,
        "configure failed: {configured:?}"
    );

    let plain = aft.send(
        &json!({
            "id": "ls-hidden-plain",
            "session_id": "ls-hidden-rewrite",
            "command": "bash",
            "params": {
                "command": format!("ls {}", tree.display()),
                "workdir": project.path(),
                "compressed": false,
            },
        })
        .to_string(),
    );
    assert_eq!(
        plain["entries"],
        json!(["visible.txt"]),
        "plain ls: {plain:?}"
    );
    assert!(
        plain["output"]
            .as_str()
            .is_some_and(|value| value.contains("Prefer `read` tool over bash.")),
        "plain ls did not traverse the rewrite path: {plain:?}"
    );

    let native = std::process::Command::new("/bin/bash")
        .args(["-lc", "ls tree"])
        .current_dir(project.path())
        .output()
        .unwrap();
    assert!(native.status.success(), "native ls failed: {native:?}");
    assert_eq!(String::from_utf8(native.stdout).unwrap(), "visible.txt\n");

    let all = aft.send(
        &json!({
            "id": "ls-hidden-all",
            "session_id": "ls-hidden-rewrite",
            "command": "bash",
            "params": {
                "command": format!("ls -A {}", tree.display()),
                "workdir": project.path(),
                "compressed": false,
            },
        })
        .to_string(),
    );
    assert_eq!(
        all["entries"],
        json!([".secret", "visible.txt"]),
        "ls -A: {all:?}"
    );

    let direct = aft.send(
        &json!({
            "id": "read-hidden-direct",
            "session_id": "ls-hidden-rewrite",
            "command": "read",
            "file": tree,
        })
        .to_string(),
    );
    assert_eq!(
        direct["entries"],
        json!([".secret", "visible.txt"]),
        "direct read must retain its show-all default: {direct:?}"
    );
}

/// Regression for a real user report: `ls -l FILENAME` was being rewritten
/// to `read FILENAME`, swapping metadata (size, mtime, permissions) for
/// file contents — completely different semantics. The rewrite must
/// fall through to real bash whenever:
///   - any -l flag is present (user explicitly wants long-format metadata), OR
///   - the path resolves to a regular file (`ls FILE` echoes filename;
///     `read FILE` would dump contents).
#[test]
fn rejects_ls_with_l_flag() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join("src")).unwrap();
    fs::write(dir.path().join("src/lib.rs"), "fn lib() {}\n").unwrap();
    fs::write(dir.path().join("README.md"), "# project\n").unwrap();
    let ctx = context(dir.path(), true);

    // -l on a directory: user wants metadata, not entries. Fall through.
    assert!(
        rewrite(&format!("ls -l {}", dir.path().join("src").display()), &ctx,).is_none(),
        "ls -l on a directory must fall through to bash (user wants metadata)"
    );

    // -l on a file: the original report. Must fall through.
    assert!(
        rewrite(
            &format!("ls -l {}", dir.path().join("README.md").display()),
            &ctx,
        )
        .is_none(),
        "ls -l on a file must fall through to bash (read would dump contents)"
    );

    // -la on a file: combined flags including -l. Fall through.
    assert!(
        rewrite(
            &format!("ls -la {}", dir.path().join("README.md").display()),
            &ctx,
        )
        .is_none(),
        "ls -la on a file must fall through (-l drops metadata, target is file)"
    );
}

/// `ls FILE` (no flags) and `read FILE` are NOT semantically equivalent:
/// `ls FILE` echoes the filename, `read FILE` dumps file contents. The
/// rewrite must check the path's file type and fall through for files.
#[test]
fn rejects_ls_on_regular_file() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("README.md"), "# project\n").unwrap();
    let ctx = context(dir.path(), true);

    assert!(
        rewrite(
            &format!("ls {}", dir.path().join("README.md").display()),
            &ctx,
        )
        .is_none(),
        "ls on a regular file must fall through to bash"
    );
}

/// `ls NONEXISTENT` should fall through too — bash's "No such file or
/// directory" wording is well-known to agents, and we don't gain anything
/// by rewriting a guaranteed-failing call into a different failure shape.
#[test]
fn rejects_ls_on_missing_path() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path(), true);

    assert!(
        rewrite(
            &format!("ls {}", dir.path().join("does-not-exist").display()),
            &ctx,
        )
        .is_none(),
        "ls on a missing path must fall through to bash"
    );
}

#[test]
fn respects_experimental_flag() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("a.txt"), "hello\n").unwrap();
    let ctx = context(dir.path(), false);

    assert!(rewrite("cat a.txt", &ctx).is_none());
}

/// Regression: when the rewrite target tool refuses (e.g. read returns
/// `path_not_found` for a file outside project_root), dispatch must fall
/// through to the actual bash command — the agent's intent was bash, the
/// rewrite is a transparent optimization. Returning the read error would
/// surprise the agent because bash itself has no project_root restriction.
#[test]
fn rewrite_target_failure_logs_decline_before_fallthrough() {
    init_test_logger_with_level(log::LevelFilter::Debug);

    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let outside_path = outside.path().join("outside.txt");
    fs::write(&outside_path, "secret\n").unwrap();
    let ctx = context(dir.path(), true);

    assert!(
        rewrite(&format!("cat {}", outside_path.display()), &ctx).is_none(),
        "rewrite still falls through to bash when target tool refuses"
    );

    let logs = take_logs();
    let resolved = outside_path.canonicalize().unwrap();
    assert!(
        logs.iter().any(|line| {
            line.contains("bash rewrite rule cat declined")
                && line.contains("predicate=path_is_safe")
                && line.contains(&format!("resolved_candidate={resolved:?}"))
        }),
        "expected predicate-specific rewrite decline log, got {logs:?}"
    );
}

#[test]
fn rewrite_shape_decline_log_names_predicate_and_resolved_candidate() {
    init_test_logger_with_level(log::LevelFilter::Debug);

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("oversized.txt");
    fs::write(&path, vec![b'x'; 50 * 1024 + 1]).unwrap();
    let ctx = context(dir.path(), true);

    assert!(
        rewrite("cat oversized.txt", &ctx).is_none(),
        "oversized reads must remain native bash commands"
    );

    let logs = take_logs();
    let resolved = path.canonicalize().unwrap();
    assert!(
        logs.iter().any(|line| {
            line.contains("bash rewrite rule cat declined")
                && line.contains("predicate=read_shape_is_faithful")
                && line.contains(&format!("resolved_candidate={resolved:?}"))
        }),
        "expected predicate-specific shape decline log, got {logs:?}"
    );
}

/// `cat` on a file outside the project root (a host temp folder such as
/// `$TMPDIR/opencode/...`) is an expected, routine decline: the command runs as
/// native bash and the agent sees ordinary `cat` output. It should not write a
/// WARN line to the log on every call; the dispatcher already records each
/// decline, with its reason, at debug level.
#[test]
fn routine_out_of_root_cat_decline_is_not_a_warning() {
    init_test_logger();

    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let outside_path = outside.path().join("opencode").join("tool-output.txt");
    fs::create_dir_all(outside_path.parent().unwrap()).unwrap();
    fs::write(&outside_path, "hello\n").unwrap();
    let ctx = context(dir.path(), true);

    assert!(rewrite(&format!("cat {}", outside_path.display()), &ctx).is_none());

    let logs = take_logs();
    assert!(
        !logs
            .iter()
            .any(|line| line.contains("bash rewrite rule cat declined")),
        "routine decline logged at WARN: {logs:?}"
    );
}

#[test]
fn rewrite_target_failure_falls_through_to_bash() {
    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    fs::write(outside.path().join("outside.txt"), "secret\n").unwrap();
    let ctx = context(dir.path(), true);

    // cat a path outside project_root → read refuses → rewrite must NOT swallow
    // the error. try_rewrite returns None so the bash handler runs the actual
    // cat command.
    let outside_path = outside.path().join("outside.txt");
    assert!(
        rewrite(&format!("cat {}", outside_path.display()), &ctx).is_none(),
        "rewrite must fall through when read refuses outside-project paths"
    );

    // sed with the same outside path → read refuses → fall through.
    assert!(
        rewrite(&format!("sed -n '1,1p' {}", outside_path.display()), &ctx).is_none(),
        "sed→read fallthrough must apply for outside-project paths"
    );

    // ls of a directory outside project_root → read refuses → fall through.
    assert!(
        rewrite(&format!("ls {}", outside.path().display()), &ctx).is_none(),
        "ls→read fallthrough must apply for outside-project directories"
    );

    // grep against an outside path → grep refuses → fall through.
    assert!(
        rewrite(
            &format!("grep -n secret {}", outside.path().display()),
            &ctx
        )
        .is_none(),
        "grep fallthrough must apply for outside-project paths"
    );

    // Sanity: in-project rewrites still succeed (the helper isn't over-falling-through).
    fs::write(dir.path().join("a.txt"), "hello\n").unwrap();
    assert_rewritten(
        &format!("cat {}", dir.path().join("a.txt").display()),
        &ctx,
        "read",
    );
}

#[test]
fn parser_handles_quotes_escapes_heredocs_and_rejects_expansion() {
    let parsed = parser::parse("grep 'two words' \"src dir\"").expect("quoted parse");
    assert_eq!(parsed.args, vec!["grep", "two words", "src dir"]);

    let parsed = parser::parse(r"cat file\ name.txt").expect("escaped parse");
    assert_eq!(parsed.args, vec!["cat", "file name.txt"]);

    let parsed = parser::parse("cat >> out.txt <<EOF\nhello\nEOF").expect("heredoc parse");
    assert_eq!(parsed.args, vec!["cat"]);
    assert_eq!(parsed.appends_to.as_deref(), Some("out.txt"));
    assert_eq!(parsed.heredoc.as_deref(), Some("hello\n"));

    assert!(parser::parse("cat $(pwd)").is_none());
    assert!(parser::parse("cat `pwd`").is_none());
    assert!(parser::parse("echo $HOME").is_none());
}

#[test]
fn edit_append_op_appends_creates_and_reports_invalid_paths() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path(), false);
    let existing = dir.path().join("existing.txt");
    fs::write(&existing, "before\n").unwrap();

    let response = handle_edit_match(
        &request(
            "edit_match",
            json!({"op": "append", "file": existing.display().to_string(), "appendContent": "after\n"}),
        ),
        &ctx,
    );
    assert!(response.success, "append should succeed: {response:?}");
    assert_eq!(fs::read_to_string(&existing).unwrap(), "before\nafter\n");

    let response = handle_edit_match(
        &request(
            "edit_match",
            json!({"op": "append", "file": dir.path().join("new.txt").display().to_string(), "appendContent": "created\n"}),
        ),
        &ctx,
    );
    assert!(
        response.success,
        "create append should succeed: {response:?}"
    );
    assert_eq!(
        fs::read_to_string(dir.path().join("new.txt")).unwrap(),
        "created\n"
    );

    let response = handle_edit_match(
        &request(
            "edit_match",
            json!({"op": "append", "file": dir.path().join("missing/child.txt").display().to_string(), "appendContent": "nope", "createDirs": false}),
        ),
        &ctx,
    );
    assert!(!response.success, "invalid path should fail: {response:?}");
}
