use super::*;

fn deleted_path_notifications(diagnostics: bool) -> (usize, Vec<i64>) {
    let (_temp, root, files) =
        typescript_workspace_with_files(&["importer.ts", "removed.ts", "survivor.ts"]);
    let [importer, removed, survivor] = files.as_slice() else {
        unreachable!("three fixture files");
    };
    let log = root.join("document-changes.jsonl");
    let watched_log = root.join("watched-changes.jsonl");
    let ctx = AppContext::new(
        Box::new(TreeSitterProvider::new()),
        crate::context_storage::isolate(Config {
            project_root: Some(root.clone()),
            format_on_edit: false,
            ..Config::default()
        }),
    )
    .with_test_checkpoint_store();
    {
        let mut lsp = ctx.lsp();
        lsp.override_binary(ServerKind::TypeScript(None), fake_server_path());
        lsp.set_extra_env(
            "AFT_FAKE_LSP_WATCHED_GLOBS",
            r#"[{"globPattern":"**/*.ts"}]"#,
        );
        lsp.set_extra_env("AFT_FAKE_LSP_DID_CHANGE_LOG", log.to_str().unwrap());
        lsp.set_extra_env("AFT_FAKE_LSP_WATCHED_LOG", watched_log.to_str().unwrap());
    }
    for path in [importer, removed, survivor] {
        let content = fs::read_to_string(path).unwrap();
        let outcome =
            ctx.lsp_notify_and_collect_diagnostics(path, &content, Duration::from_secs(10));
        assert!(outcome.complete(), "fake server startup: {outcome:?}");
    }
    ctx.lsp().drain_events();

    let transient = "export const modifiedBeforeDelete = 2;";
    let request = RawRequest {
        id: "patch-delete-and-edit".into(),
        command: "apply_patch".into(),
        params: serde_json::json!({
            "diagnostics": diagnostics,
            "wait_ms": 1000,
            "patch_text": format!("*** Begin Patch\n*** Update File: {}\n@@\n-export const value = 1;\n+{transient}\n*** Delete File: {}\n*** Update File: {}\n@@\n-export const value = 1;\n+export const survivingEdit = 3;\n*** End Patch", removed.display(), removed.display(), survivor.display()),
        }),
        lsp_hints: None,
        session_id: None,
    };
    let response = aft::commands::apply_patch::handle_apply_patch(&request, &ctx);
    assert!(
        response.success && response.data["complete"] == true,
        "{:#}",
        response.data
    );
    assert_eq!(response.data.get("lsp_diagnostics").is_some(), diagnostics);
    assert!(!removed.exists());
    assert!(fs::read_to_string(survivor)
        .unwrap()
        .contains("survivingEdit"));

    // The server acknowledges the unchanged importer's new message only
    // after receiving all earlier document and watched notifications.
    let uri =
        aft::lsp::position::uri_for_path(&crate::helpers::canonicalize_like_product(importer))
            .unwrap();
    ctx.lsp()
        .notify_file_changed(importer, "export const importerFence = 1;\n", &ctx.config())
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    'acknowledgement: loop {
        for event in ctx.lsp().drain_events() {
            if let LspEvent::Notification {
                method,
                params: Some(params),
                ..
            } = event
            {
                if method == "custom/documentChanged" && params["uri"] == uri.as_str() {
                    break 'acknowledgement;
                }
            }
        }
        assert!(
            Instant::now() < deadline,
            "server missed the importer acknowledgement"
        );
        thread::sleep(Duration::from_millis(10));
    }
    let document_changes = fs::read_to_string(&log).unwrap().matches(transient).count();
    // The opted-in collector can drain the server's echoed notifications.
    // Read the fake server's receipts to compare everything it got in both modes.
    let lifecycle = fs::read_to_string(&watched_log)
        .unwrap()
        .lines()
        .flat_map(|line| forwarded_changes(&root, &serde_json::from_str(line).unwrap()))
        .filter_map(|(path, kind)| (path == "src/removed.ts").then_some(kind))
        .collect();
    (document_changes, lifecycle)
}

#[test]
fn lsp_patch_diagnostics_preserve_notifications_for_a_deleted_file() {
    let ordinary = deleted_path_notifications(false);
    assert_eq!(ordinary, (1, vec![3]));
    assert_eq!(deleted_path_notifications(true), ordinary);
}

#[test]
fn lsp_patch_diagnostics_see_deleted_import_before_collecting_the_importer() {
    let (_temp, root, files) = typescript_workspace_with_files(&["a.ts", "b.ts"]);
    let importer = &files[0];
    let dependency = &files[1];
    let before = "import { value } from './b';\nexport const answer = value;\n";
    fs::write(importer, before).unwrap();

    let ctx = AppContext::new(
        Box::new(TreeSitterProvider::new()),
        crate::context_storage::isolate(Config {
            project_root: Some(root),
            format_on_edit: false,
            ..Config::default()
        }),
    )
    .with_test_checkpoint_store();
    {
        let mut lsp = ctx.lsp();
        lsp.override_binary(ServerKind::TypeScript(None), fake_server_path());
        lsp.set_extra_env(
            "AFT_FAKE_LSP_WATCHED_GLOBS",
            r#"[{"globPattern":"**/*.ts"}]"#,
        );
        lsp.set_extra_env("AFT_FAKE_LSP_PATCH_IMPORT_DELETE", "1");
    }
    let before = ctx.lsp_notify_and_collect_diagnostics(importer, before, Duration::from_secs(10));
    assert!(
        before.complete() && before.diagnostics.is_empty(),
        "{before:?}"
    );

    let request = RawRequest {
        id: "delete-import-and-edit-importer".into(),
        command: "apply_patch".into(),
        params: serde_json::json!({
            "diagnostics": true,
            "wait_ms": 10_000,
            "patch_text": format!("*** Begin Patch\n*** Delete File: {}\n*** Update File: {}\n@@\n-export const answer = value;\n+export const answer = value + 1;\n*** End Patch", dependency.display(), importer.display()),
        }),
        lsp_hints: None,
        session_id: None,
    };
    let response = aft::commands::apply_patch::handle_apply_patch(&request, &ctx);
    assert!(response.success, "{:#}", response.data);
    assert_eq!(response.data["lsp_complete"], true, "{:#}", response.data);
    let diagnostics = response.data["lsp_diagnostics"].as_array().unwrap();
    assert!(
        diagnostics.iter().any(|diagnostic| {
            diagnostic["message"] == "Cannot find module './b'."
                && diagnostic["file"]
                    .as_str()
                    .is_some_and(|path| path.ends_with("a.ts"))
        }),
        "the server did not see the delete before the importer edit: {:#}",
        response.data
    );
    assert_eq!(response.data["metadata"]["lsp_file_count"], 1);
    assert_eq!(
        response.data["metadata"]["files"].as_array().unwrap().len(),
        2
    );
}

#[test]
fn lsp_patch_diagnostics_see_new_text_of_an_open_dependency() {
    let (_temp, root, files) = typescript_workspace_with_files(&["a.ts", "b.ts"]);
    let log = root.join("document-changes.jsonl");
    let importer = &files[0];
    let dependency = &files[1];
    let importer_before =
        "import { variant } from './b';\nexport const accepted: 'old' = variant;\n";
    let dependency_before = "export const variant = 'old';\n";
    fs::write(importer, importer_before).unwrap();
    fs::write(dependency, dependency_before).unwrap();

    let ctx = AppContext::new(
        Box::new(TreeSitterProvider::new()),
        crate::context_storage::isolate(Config {
            project_root: Some(root),
            format_on_edit: false,
            ..Config::default()
        }),
    )
    .with_test_checkpoint_store();
    {
        let mut lsp = ctx.lsp();
        lsp.override_binary(ServerKind::TypeScript(None), fake_server_path());
        lsp.set_extra_env("AFT_FAKE_LSP_PATCH_DEPENDENCY_TEXT", "1");
        lsp.set_extra_env("AFT_FAKE_LSP_DID_CHANGE_LOG", log.to_str().unwrap());
    }
    for (path, text) in [(dependency, dependency_before), (importer, importer_before)] {
        let outcome = ctx.lsp_notify_and_collect_diagnostics(path, text, Duration::from_secs(10));
        assert!(outcome.complete(), "fake server startup: {outcome:?}");
        if path == importer {
            assert!(outcome.diagnostics.is_empty(), "{outcome:?}");
        }
    }

    let request = RawRequest {
        id: "patch-open-dependency-and-importer".into(),
        command: "apply_patch".into(),
        params: serde_json::json!({
            "diagnostics": true,
            "wait_ms": 10_000,
            "patch_text": format!("*** Begin Patch\n*** Update File: {}\n@@\n-export const accepted: 'old' = variant;\n+export const changed: 'old' = variant;\n*** Update File: {}\n@@\n-export const variant = 'old';\n+export const variant = 'new';\n*** End Patch", importer.display(), dependency.display()),
        }),
        lsp_hints: None,
        session_id: None,
    };
    let response = aft::commands::apply_patch::handle_apply_patch(&request, &ctx);
    assert!(response.success, "{:#}", response.data);
    assert_eq!(response.data["lsp_complete"], true, "{:#}", response.data);
    assert!(
        response.data["lsp_diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|diagnostic| {
                diagnostic["message"] == "Type 'new' is not assignable to type 'old'."
                    && diagnostic["file"]
                        .as_str()
                        .is_some_and(|path| path.ends_with("a.ts"))
            }),
        "the server did not analyze the importer with the new dependency text: {:#}",
        response.data
    );
    let order: Vec<_> = fs::read_to_string(log)
        .unwrap()
        .lines()
        .filter_map(|line| {
            let change: serde_json::Value = serde_json::from_str(line).unwrap();
            let text = change.pointer("/contentChanges/0/text")?.as_str()?;
            if text.contains("export const changed:") {
                Some("a.ts")
            } else if text.contains("export const variant = 'new';") {
                Some("b.ts")
            } else {
                None
            }
        })
        .collect();
    assert_eq!(order, ["a.ts", "b.ts", "a.ts", "b.ts"]);
}
