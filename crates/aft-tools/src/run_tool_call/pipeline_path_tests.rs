use super::*;
use std::{fs, path::Path};

#[test]
fn tool_relative_missing_path_uses_native_separators() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let expected = root.join(".cortexkit").join("no-such-file.txt");
    for input in [
        ".cortexkit/no-such-file.txt",
        ".cortexkit//no-such-file.txt",
    ] {
        let resolved = crate::subc_translate::resolve_path_from_project_root(root, input);
        assert_eq!(resolved.as_os_str(), expected.as_os_str(), "{input}");
    }
}

fn local_context(root: &Path) -> AppContext {
    crate::test_context(
        Box::new(crate::parser::TreeSitterProvider::new()),
        crate::config::Config {
            project_root: Some(root.to_owned()),
            file_access: aft_base::config::FileAccessConfig {
                outside_project: aft_base::config::OutsideProject::Refuse,
            },
            storage_dir: Some(root.join("storage")),
            ..Default::default()
        },
    )
}

fn call(root: &Path, name: &str, args: Value) -> ToolCallResult {
    let ctx = local_context(root);
    let format = crate::subc_format::FormatContext::from_tool_call(name, &args, root);
    let tool_ctx = ToolCallContext {
        project_root: root.to_owned(),
        request_id: format!("test-{name}"),
        ..Default::default()
    };
    let dispatch = |req: RawRequest, ctx: &AppContext| match req.command.as_str() {
        "read" => crate::commands::read::handle_read(&req, ctx),
        "write" => crate::commands::write::handle_write(&req, ctx),
        "batch" => crate::commands::batch::handle_batch(&req, ctx),
        "grep" => crate::commands::grep::handle_grep(&req, ctx),
        "ast_replace" => crate::commands::ast_replace::handle_ast_replace(&req, ctx),
        "callers" => Response::success(req.id, json!({"callers": [], "total_callers": 0})),
        other => panic!("unexpected command: {other}"),
    };
    let ToolCallOutcome::Unary(result) =
        run_tool_call(name, args, &format, &tool_ctx, &ctx, &dispatch, None, None);
    result
}

#[test]
fn padded_reply_key_uses_callgraph_callers_format() {
    let dir = tempfile::tempdir().unwrap();
    let result = call(
        dir.path(),
        "callgraph",
        json!({"op ": "callers", "path": "main.rs", "symbol": "main"}),
    );
    assert!(result.response.success, "{:?}", result.response);
    // This project has no watcher, which the reply names below the answer.
    assert_eq!(
        result.text.lines().next(),
        Some("0 callers · 0 file groups")
    );
}

#[test]
fn padded_reply_key_renders_ast_replace_preview_diff() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let file = root.join("main.rs");
    let original = "fn main() {}\n";
    fs::write(&file, original).unwrap();
    let result = call(
        &root,
        "ast_replace",
        json!({
            "pattern": "fn main() {}",
            "rewrite": "fn main() { let changed = 1; }",
            "lang": "rust",
            "paths": ["main.rs"],
            "dryRun ": true,
        }),
    );
    assert!(result.response.success, "{:?}", result.response);
    assert_eq!(result.response.data["dry_run"], true);
    assert_eq!(fs::read_to_string(file).unwrap(), original);
    assert!(
        result.text.contains("[DRY RUN] Would replace 1"),
        "{}",
        result.text
    );
    assert!(
        result.text.contains("+fn main() { let changed = 1; }"),
        "{}",
        result.text
    );
}

#[test]
fn padded_task_id_is_classified_as_an_agent_call_before_native_renaming() {
    let dir = tempfile::tempdir().unwrap();
    let app = local_context(dir.path());
    let mut ctx = ToolCallContext {
        project_root: dir.path().to_owned(),
        request_id: "test-status".into(),
        ..Default::default()
    };
    let args = json!({"taskId ": "task-1", "outputMode ": "raw"});
    let mut trace = PhaseTrace::new(Instant::now());
    let mut repeat = None;
    let format = crate::subc_format::FormatContext::default();
    let prepared = prepare_tool_call_inner(
        "bash_status",
        args.clone(),
        &format,
        &ctx,
        &app,
        Some(&mut trace),
        Some(&mut repeat),
    )
    .unwrap();
    assert_eq!(
        trace.caller_or(ToolCallCaller::Plumbing),
        ToolCallCaller::Agent
    );
    assert_eq!(prepared.request().params["task_id"], "task-1");
    assert!(prepared.reply.agent_visible);
    assert_eq!(
        prepared.reply.format_context.bash_output_mode.as_deref(),
        Some("raw")
    );
    assert_eq!(
        prepared.reply.repeat.unwrap().call.semantic_key,
        r#"{"outputMode":"raw","taskId":"task-1"}"#
    );

    ctx.disabled_tools = Some(std::sync::Arc::new(vec!["bash_status".into()]));
    let refusal = prepare_tool_call("bash_status", args, &format, &ctx, &app, None)
        .err()
        .expect("a disabled agent tool must not be handled as native plumbing");
    assert_eq!(refusal.response.data["code"], "tool_disabled");
}

#[test]
fn padded_zoom_batch_keys_supply_the_normalized_reply_label() {
    let dir = tempfile::tempdir().unwrap();
    let app = local_context(dir.path());
    let ctx = ToolCallContext {
        project_root: dir.path().to_owned(),
        request_id: "test-zoom".into(),
        ..Default::default()
    };
    let format = crate::subc_format::FormatContext {
        worker_session: true,
        ..Default::default()
    };
    let prepared = prepare_tool_call(
        "zoom",
        json!({"batch ": r#"[{"target ":"main.rs","symbols":"main"}]"#}),
        &format,
        &ctx,
        &app,
        None,
    )
    .unwrap();
    assert_eq!(
        prepared.request().params["targets"][0]["target_label"],
        "main.rs"
    );
    assert_eq!(
        prepared.reply.format_context.zoom_target_label.as_deref(),
        Some("main.rs")
    );
    assert!(prepared.reply.format_context.worker_session);
}

#[test]
fn tool_edit_applies_batch_item_with_a_padded_new_string_key() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let file = root.join("edit.json");
    fs::write(&file, r#"{"can_change":[]}"#).unwrap();

    let result = call(
        &root,
        "edit",
        json!({
            "path": "edit.json",
            "edits": [{"newString  ": r#""can_change":["Nothing"]"#, "oldString": r#""can_change":[]"#}],
        }),
    );

    assert!(result.response.success, "{:?}", result.response);
    assert_eq!(
        fs::read_to_string(file).unwrap(),
        r#"{"can_change":["Nothing"]}"#
    );
}

#[cfg(unix)]
#[test]
fn tool_read_and_write_follow_the_physical_symlink_parent() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    fs::create_dir_all(root.join("pkg/deep")).unwrap();
    fs::write(root.join("pkg/target.txt"), "physical parent\n").unwrap();
    fs::write(root.join("target.txt"), "lexical parent\n").unwrap();
    std::os::unix::fs::symlink("pkg/deep", root.join("link")).unwrap();
    let path = "link/../target.txt";
    let expected = fs::read_to_string(root.join(path)).unwrap();
    assert_eq!(expected, "physical parent\n");

    let read = call(&root, "read", json!({"path":path}));
    assert!(read.response.success, "{:?}", read.response);
    let write = call(&root, "write", json!({"path":path,"content":"changed\n"}));
    assert!(write.response.success, "{:?}", write.response);
    assert_eq!(
        (
            read.text.contains(expected.trim_end()),
            fs::read_to_string(root.join(path)).unwrap(),
            fs::read_to_string(root.join("target.txt")).unwrap()
        ),
        (true, "changed\n".to_owned(), "lexical parent\n".to_owned()),
        "translated read returned {:?}",
        read.text,
    );
}

#[cfg(unix)]
#[test]
fn tool_write_uses_physical_parent_for_missing_targets_and_root_checks() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    let root = base.join("project");
    let outside = base.join("outside");
    fs::create_dir_all(root.join("pkg/deep")).unwrap();
    fs::create_dir_all(outside.join("deep")).unwrap();
    std::os::unix::fs::symlink("pkg/deep", root.join("link")).unwrap();
    std::os::unix::fs::symlink(outside.join("deep"), root.join("escape")).unwrap();

    let args = |path| json!({"path":path,"content":"created\n"});
    let created = call(&root, "write", args("link/../new.txt"));
    assert!(created.response.success, "{:?}", created.response);
    assert_eq!(
        fs::read_to_string(root.join("pkg/new.txt")).unwrap(),
        "created\n"
    );
    assert!(!root.join("new.txt").exists());

    let blocked = call(&root, "write", args("escape/../blocked.txt"));
    assert!(!blocked.response.success, "{:?}", blocked.response);
    assert_eq!(blocked.response.data["code"], "path_outside_root");
    assert!(!outside.join("blocked.txt").exists());
    assert!(!root.join("blocked.txt").exists());
}

#[test]
fn tool_grep_searches_existing_roots_and_reports_missing_roots() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir
        .path()
        .canonicalize()
        .unwrap()
        .join("project with spaces");
    fs::create_dir(&root).unwrap();
    for (path, marker) in [
        ("first", "one"),
        ("second", "two"),
        ("literal name", "literal"),
    ] {
        fs::create_dir(root.join(path)).unwrap();
        fs::write(
            root.join(path).join("sample.txt"),
            format!("needle {marker}\n"),
        )
        .unwrap();
    }
    let grep = |path: Value| call(&root, "grep", json!({"pattern":"needle","path":path}));

    for path in [json!("first missing"), json!(["first", "missing"])] {
        let partial = grep(path);
        assert!(partial.response.success, "{:?}", partial.response);
        assert_eq!(partial.response.data["complete"], false);
        assert!(partial.text.contains("needle one"), "{}", partial.text);
        assert!(
            partial
                .text
                .lines()
                .any(|line| line == "Skipped 1 path not found: missing"),
            "{}",
            partial.text
        );
    }

    let literal = grep(json!("literal name"));
    assert!(
        literal.response.success && literal.text.contains("needle literal"),
        "{}",
        literal.text
    );
    let both = grep(json!("first second"));
    assert!(
        both.response.success
            && both.text.contains("needle one")
            && both.text.contains("needle two"),
        "{}",
        both.text
    );

    let explicit = grep(json!(["literal name", "second"]));
    assert!(explicit.response.success, "{:?}", explicit.response);
    assert!(
        explicit.text.contains("needle literal"),
        "{}",
        explicit.text
    );
    assert!(explicit.text.contains("needle two"), "{}", explicit.text);
}
