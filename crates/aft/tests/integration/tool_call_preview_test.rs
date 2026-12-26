use std::fs;
use std::path::Path;

use serde_json::{json, Value};

use super::helpers::{fixture_path, AftProcess};

const SESSION_ID: &str = "tool-call-preview-session";

#[test]
fn tool_call_top_level_preview_does_not_mutate_edit_or_write_modes() {
    let dir = tempfile::tempdir().expect("temp project");
    let root = dir.path();
    fs::create_dir_all(root.join("src")).expect("create src dir");

    let append_path = root.join("src/append.txt");
    fs::write(&append_path, "alpha\n").expect("write append fixture");

    let replace_path = root.join("src/replace.txt");
    fs::write(&replace_path, "replace old value\n").expect("write replace fixture");

    let symbol_path = root.join("src/symbol.ts");
    fs::copy(fixture_path("sample.ts"), &symbol_path).expect("copy symbol fixture");
    let symbol_original = fs::read_to_string(&symbol_path).expect("read symbol fixture");

    let batch_path = root.join("src/batch.txt");
    fs::write(&batch_path, "one two three\n").expect("write batch fixture");

    let write_new_path = root.join("src/write-new.txt");
    assert!(
        !write_new_path.exists(),
        "new write fixture should start absent"
    );

    let write_overwrite_path = root.join("src/write-overwrite.txt");
    fs::write(&write_overwrite_path, "before write\n").expect("write overwrite fixture");

    let apply_patch_path = root.join("src/apply-patch.txt");
    fs::write(&apply_patch_path, "before patch\n").expect("write apply_patch fixture");

    let mut aft = AftProcess::spawn();
    let configure = aft.configure(root);
    assert_eq!(
        configure["success"], true,
        "configure failed: {configure:#}"
    );

    assert_preview_does_not_mutate(
        &mut aft,
        "edit append",
        "edit",
        json!({"filePath": "src/append.txt", "appendContent": "beta\n"}),
        &append_path,
        Some("alpha\n"),
    );

    assert_preview_does_not_mutate(
        &mut aft,
        "edit oldString",
        "edit",
        json!({"filePath": "src/replace.txt", "oldString": "old", "newString": "new"}),
        &replace_path,
        Some("replace old value\n"),
    );

    assert_preview_does_not_mutate(
        &mut aft,
        "edit symbol",
        "edit",
        json!({
            "filePath": "src/symbol.ts",
            "symbol": "greet",
            "content": "function greet(name: string): string {\n  return `Preview, ${name}!`;\n}",
        }),
        &symbol_path,
        Some(&symbol_original),
    );

    assert_preview_does_not_mutate(
        &mut aft,
        "edit batch",
        "edit",
        json!({
            "filePath": "src/batch.txt",
            "edits": [
                {"oldString": "one", "newString": "ONE"},
                {"oldString": "three", "newString": "THREE"},
            ],
        }),
        &batch_path,
        Some("one two three\n"),
    );

    assert_preview_does_not_mutate(
        &mut aft,
        "write create",
        "write",
        json!({"filePath": "src/write-new.txt", "content": "new file contents\n"}),
        &write_new_path,
        None,
    );

    assert_preview_does_not_mutate(
        &mut aft,
        "write overwrite",
        "write",
        json!({"filePath": "src/write-overwrite.txt", "content": "after write\n"}),
        &write_overwrite_path,
        Some("before write\n"),
    );

    assert_preview_does_not_mutate(
        &mut aft,
        "apply_patch update",
        "apply_patch",
        json!({"patchText": "*** Begin Patch\n*** Update File: src/apply-patch.txt\n@@\n-before patch\n+after patch\n*** End Patch"}),
        &apply_patch_path,
        Some("before patch\n"),
    );

    let status = aft.shutdown();
    assert!(status.success());
}

#[test]
fn agent_supplied_argument_preview_is_ignored_and_normal_tool_call_mutates() {
    let dir = tempfile::tempdir().expect("temp project");
    let root = dir.path();
    fs::create_dir_all(root.join("src")).expect("create src dir");

    let smuggled_path = root.join("src/smuggled.txt");
    fs::write(&smuggled_path, "before smuggle\n").expect("write smuggle fixture");

    let normal_path = root.join("src/normal.txt");
    fs::write(&normal_path, "before normal\n").expect("write normal fixture");

    let mut aft = AftProcess::spawn();
    let configure = aft.configure(root);
    assert_eq!(
        configure["success"], true,
        "configure failed: {configure:#}"
    );

    let smuggled = send_tool_call(
        &mut aft,
        "smuggled-argument-preview",
        "edit_match",
        json!({
            "file": smuggled_path.to_string_lossy(),
            "match": "before smuggle",
            "replacement": "after smuggle",
            "preview": true,
        }),
        false,
    );
    assert_eq!(
        smuggled["success"], true,
        "smuggled preview failed: {smuggled:#}"
    );
    assert_ne!(
        smuggled.get("preview").and_then(Value::as_bool),
        Some(true),
        "arguments.preview must not put the leaf in preview mode: {smuggled:#}"
    );
    assert_eq!(
        fs::read_to_string(&smuggled_path).expect("read smuggled file"),
        "after smuggle\n"
    );

    let normal = send_tool_call(
        &mut aft,
        "normal-no-preview",
        "edit",
        json!({"filePath": "src/normal.txt", "oldString": "before normal", "newString": "after normal"}),
        false,
    );
    assert_eq!(
        normal["success"], true,
        "normal tool_call failed: {normal:#}"
    );
    assert_ne!(
        normal.get("preview").and_then(Value::as_bool),
        Some(true),
        "normal tool_call must not be a preview: {normal:#}"
    );
    assert_eq!(
        fs::read_to_string(&normal_path).expect("read normal file"),
        "after normal\n"
    );

    let status = aft.shutdown();
    assert!(status.success());
}

#[test]
fn tool_call_bash_preserves_command_argument_for_standalone_dispatch() {
    let dir = tempfile::tempdir().expect("temp project");
    let root = dir.path();

    let mut aft = AftProcess::spawn();
    let configure = aft.configure(root);
    assert_eq!(
        configure["success"], true,
        "configure failed: {configure:#}"
    );

    let response = send_tool_call(
        &mut aft,
        "bash-command-envelope",
        "bash",
        json!({
            "command": "echo standalone-tool-call-ok",
            "compressed": false,
        }),
        false,
    );
    assert_eq!(response["success"], true, "response: {response:#}");
    let task_id = response["task_id"].as_str().expect("bash task id");
    let started = std::time::Instant::now();
    let completed = loop {
        let status = aft.send(
            &json!({
                "id": "bash-command-envelope-status",
                "session_id": SESSION_ID,
                "command": "bash_status",
                "params": { "task_id": task_id },
            })
            .to_string(),
        );
        assert_eq!(status["success"], true, "status: {status:#}");
        match status["status"].as_str().unwrap_or_default() {
            "completed" => break status,
            "failed" | "killed" | "timed_out" => {
                panic!("bash task ended unsuccessfully: {status:#}")
            }
            _ => {}
        }
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "timed out waiting for bash task: {status:#}"
        );
        std::thread::sleep(std::time::Duration::from_millis(25));
    };
    assert!(
        completed["output_preview"]
            .as_str()
            .is_some_and(|text| text.contains("standalone-tool-call-ok")),
        "completed bash output missing sentinel: {completed:#}"
    );

    let status = aft.shutdown();
    assert!(status.success());
}

#[test]
fn tool_call_bash_wait_rejects_stringified_background_and_pty() {
    let dir = tempfile::tempdir().expect("temp project");
    let root = dir.path();

    let mut aft = AftProcess::spawn();
    let configure = aft.configure(root);
    assert_eq!(
        configure["success"], true,
        "configure failed: {configure:#}"
    );

    let background = send_tool_call(
        &mut aft,
        "bash-wait-background-reject",
        "bash",
        json!({
            "command": "echo should-not-run",
            "wait": "true",
            "background": "true",
        }),
        false,
    );
    assert_eq!(background["success"], false, "response: {background:#}");
    assert_eq!(background["code"], "invalid_request");
    assert!(background["message"]
        .as_str()
        .unwrap()
        .contains("wait:true cannot be used with background:true"));

    let pty = send_tool_call(
        &mut aft,
        "bash-wait-pty-reject",
        "bash",
        json!({
            "command": "echo should-not-run",
            "wait": "true",
            "pty": "true",
        }),
        false,
    );
    assert_eq!(pty["success"], false, "response: {pty:#}");
    assert_eq!(pty["code"], "invalid_request");
    assert!(pty["message"]
        .as_str()
        .unwrap()
        .contains("wait:true cannot be used with pty:true"));

    let status = aft.shutdown();
    assert!(status.success());
}

fn assert_preview_does_not_mutate(
    aft: &mut AftProcess,
    label: &str,
    tool: &str,
    arguments: Value,
    path: &Path,
    expected_content: Option<&str>,
) {
    let response = send_tool_call(
        aft,
        &format!("preview-{}", label.replace(' ', "-")),
        tool,
        arguments,
        true,
    );

    assert_eq!(
        response["success"], true,
        "preview {label} should succeed: {response:#}"
    );
    assert_eq!(
        response["preview"], true,
        "preview {label} should mark the response as a preview: {response:#}"
    );
    let preview_diff = response["preview_diff"]
        .as_str()
        .unwrap_or_else(|| panic!("preview {label} missing preview_diff: {response:#}"));
    assert!(
        !preview_diff.is_empty(),
        "preview {label} returned an empty preview_diff"
    );
    if tool == "apply_patch" {
        assert!(
            response["affected_paths"].is_array(),
            "preview {label} missing affected_paths: {response:#}"
        );
    } else {
        assert!(
            response["diff"].is_object(),
            "preview {label} missing structured diff: {response:#}"
        );
    }

    match expected_content {
        Some(content) => assert_eq!(
            fs::read_to_string(path).expect("read preview target"),
            content,
            "preview {label} must leave existing file content unchanged"
        ),
        None => assert!(
            !path.exists(),
            "preview {label} must not create the missing file {}",
            path.display()
        ),
    }
    assert_no_undo_entry(aft, label, path);
}

fn assert_no_undo_entry(aft: &mut AftProcess, label: &str, path: &Path) {
    let history = aft.send(
        &json!({
            "id": format!("history-after-{label}"),
            "command": "edit_history",
            "session_id": SESSION_ID,
            "file": path.to_string_lossy(),
        })
        .to_string(),
    );
    assert_eq!(
        history["success"], true,
        "history failed for {label}: {history:#}"
    );
    let entries = history["entries"]
        .as_array()
        .unwrap_or_else(|| panic!("history entries missing for {label}: {history:#}"));
    assert!(
        entries.is_empty(),
        "preview {label} must not create backup history: {history:#}"
    );

    let undo_preview = aft.send(
        &json!({
            "id": format!("undo-preview-after-{label}"),
            "command": "undo_preview",
            "session_id": SESSION_ID,
            "file": path.to_string_lossy(),
        })
        .to_string(),
    );
    assert_eq!(
        undo_preview["success"], false,
        "preview {label} must not create undo state: {undo_preview:#}"
    );
    assert_eq!(undo_preview["code"], "no_undo_history");
}

fn send_tool_call(
    aft: &mut AftProcess,
    id: &str,
    name: &str,
    arguments: Value,
    preview: bool,
) -> Value {
    let mut request = json!({
        "id": id,
        "command": "tool_call",
        "session_id": SESSION_ID,
        "name": name,
        "arguments": arguments,
    });
    if preview {
        request["preview"] = json!(true);
    }
    aft.send(&request.to_string())
}

#[test]
fn identity_edits_preserve_mtime_and_undo_history() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("identity.ts");
    let body = "function identity() { return 1; }\n";
    fs::write(&path, body).unwrap();
    let modified = fs::metadata(&path).unwrap().modified().unwrap();
    let mut aft = AftProcess::spawn();
    assert_eq!(aft.configure(dir.path())["success"], true);
    let cases = [
        (
            "match",
            "edit",
            json!({"filePath": "identity.ts", "oldString": "return 1", "newString": "return 1"}),
        ),
        (
            "symbol",
            "edit",
            json!({"filePath": "identity.ts", "symbol": "identity", "content": "function identity() { return 1; }"}),
        ),
        (
            "batch",
            "edit",
            json!({"filePath": "identity.ts", "edits": [{"oldString": "return 1", "newString": "return 1"}]}),
        ),
        (
            "write",
            "write",
            json!({"filePath": "identity.ts", "content": body}),
        ),
    ];
    for (label, tool, arguments) in cases {
        let response = send_tool_call(&mut aft, label, tool, arguments, false);
        if tool == "edit" {
            assert_eq!(response["success"], true, "{label}: {response:#}");
            assert_eq!(
                response["text"],
                "No change: the new text equals the old one. Nothing was written.",
                "{label}"
            );
        } else {
            assert_eq!(response["success"], false, "{label}: {response:#}");
            assert_eq!(response["code"], "no_change", "{label}: {response:#}");
        }
        assert_eq!(fs::read_to_string(&path).unwrap(), body);
        assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), modified);
        assert_no_undo_entry(&mut aft, label, &path);
    }
    // Equal texts don't stand in for finding the old one the way an edit must.
    for (label, old, code) in [
        ("missing", "return 2", "batch_edit_failed"),
        ("ambiguous", "i", "ambiguous_match"),
    ] {
        let edits = json!({"path": "identity.ts", "edits": [{"oldString": old, "newString": old}]});
        let response = send_tool_call(&mut aft, label, "edit", edits, false);
        assert_eq!(response["code"], code, "{label}: {response:#}");
    }
    let append = aft.send(
        &json!({
            "id": "empty-append", "command": "edit_match", "op": "append",
            "session_id": SESSION_ID, "file": path, "appendContent": ""
        })
        .to_string(),
    );
    assert_eq!(append["code"], "no_change");
    assert_no_undo_entry(&mut aft, "empty-append", &path);
    assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), modified);
    assert!(aft.shutdown().success());
}

#[test]
fn a_batch_applies_its_real_edits_beside_an_identical_one() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mixed.txt");
    fs::write(&path, "alpha\nbeta\n").unwrap();
    let mut aft = AftProcess::spawn();
    assert_eq!(aft.configure(dir.path())["success"], true);
    let edits = json!({"path": "mixed.txt", "edits": [
        {"oldString": "alpha", "newString": "alpha"},
        {"oldString": "beta", "newString": "gamma"},
    ]});
    let response = send_tool_call(&mut aft, "mixed", "edit", edits, false);
    assert_eq!(response["success"], true, "{response:#}");
    assert!(!response["text"]
        .as_str()
        .unwrap()
        .contains("Nothing was written"));
    assert_eq!(fs::read_to_string(&path).unwrap(), "alpha\ngamma\n");
    assert!(aft.shutdown().success());
}

#[test]
fn mutation_modes_supply_host_diff_without_include_diff() {
    let dir = tempfile::tempdir().unwrap();
    let mut aft = AftProcess::spawn();
    assert_eq!(aft.configure(dir.path())["success"], true);
    let cases = [
        (
            "match",
            "edit",
            json!({"filePath": "change.ts", "oldString": "return 1", "newString": "return 2"}),
        ),
        (
            "symbol",
            "edit",
            json!({"filePath": "change.ts", "symbol": "change", "content": "function change() { return 2; }"}),
        ),
        (
            "batch",
            "edit",
            json!({"filePath": "change.ts", "edits": [{"oldString": "return 1", "newString": "return 2"}]}),
        ),
        (
            "append",
            "edit",
            json!({"filePath": "change.ts", "appendContent": "// added\n"}),
        ),
        (
            "write",
            "write",
            json!({"filePath": "change.ts", "content": "function change() { return 2; }\n"}),
        ),
        (
            "patch",
            "apply_patch",
            json!({"patchText": "*** Begin Patch\n*** Update File: change.ts\n@@\n-function change() { return 1; }\n+function change() { return 2; }\n*** End Patch"}),
        ),
    ];
    for (label, tool, arguments) in cases {
        fs::write(
            dir.path().join("change.ts"),
            "function change() { return 1; }\n",
        )
        .unwrap();
        let response = send_tool_call(&mut aft, label, tool, arguments, false);
        assert_eq!(response["success"], true, "{label}: {response:#}");
        let diff = response["metadata"]["diff"]
            .as_str()
            .unwrap_or_else(|| panic!("{label}: {response:#}"));
        assert!(diff.contains("@@"), "{label}: {diff}");
        assert!(diff.contains("+"), "{label}: {diff}");
    }
    assert!(aft.shutdown().success());
}

#[test]
fn delete_accepts_model_shaped_recursive_and_files_at_both_boundaries() {
    let dir = tempfile::tempdir().unwrap();
    // Exercise argument coercion, not backup durability or index maintenance.
    // Recursive delete with backups can exhaust the filesystem deadline on CI.
    let config_dir = tempfile::tempdir().unwrap();
    let user_config = config_dir.path().join("user-aft.jsonc");
    fs::write(
        &user_config,
        r#"{
        "disabled_tools": [],
        "backup": { "enabled": false },
        "indexes": { "trigram": false, "semantic": false, "callgraph": false }
    }"#,
    )
    .unwrap();
    let mut aft = AftProcess::spawn();
    let configured = aft.send(
        &json!({
            "id": "cfg",
            "command": "configure",
            "harness": "opencode",
            "project_root": dir.path(),
            "cortexkit_user_config_path": user_config,
        })
        .to_string(),
    );
    assert_eq!(configured["success"], true, "{configured:#}");
    for (index, raw) in [" true ", "TrUe", "1", " false ", "FaLsE", "0"]
        .iter()
        .enumerate()
    {
        for native in [false, true] {
            let path = dir.path().join(format!("delete-{index}-{native}"));
            fs::create_dir(&path).unwrap();
            fs::write(path.join("file.txt"), "non-empty directory\n").unwrap();
            let files = json!([path]).to_string();
            let response = if native {
                aft.send(&json!({"id": "native-delete", "command": "delete_file", "files": files, "recursive": raw}).to_string())
            } else {
                send_tool_call(
                    &mut aft,
                    "shaped-delete",
                    "delete",
                    json!({"files": files, "recursive": raw}),
                    false,
                )
            };
            let should_delete = index < 3;
            assert_eq!(
                response["success"], should_delete,
                "native={native}, raw={raw}: {response:#}"
            );
            assert_eq!(!path.exists(), should_delete);
        }
    }
    assert!(aft.shutdown().success());
}

#[test]
fn batch_present_invalid_old_string_reports_the_actual_shape() {
    use aft::subc_translate::subc_translate;
    let root = Path::new("/project");
    for (old, reason) in [
        (json!(17), "must be a string (got number)"),
        (Value::Null, "is null"),
        (json!(""), "is empty"),
    ] {
        let args = json!({"path": "file.txt", "edits": [
            {"oldString": "first", "newString": "FIRST"},
            {"oldString": old, "newString": "second"},
            {"startLine": 3, "endLine": 3, "content": "third"}
        ]});
        let error = subc_translate("edit", &args, root).unwrap_err();
        assert_eq!(error.message, format!("edit: edits[1].oldString {reason}"));
    }
    let valid = json!({"path": "file.txt", "edits": [
        {"startLine": 1, "endLine": 1, "content": "first"},
        {"oldString": "second", "newString": "SECOND"},
        {"oldString": "third", "newString": "THIRD"}
    ]});
    assert!(subc_translate("edit", &valid, root).is_ok());
}
