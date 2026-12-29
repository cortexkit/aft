use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use aft::backup::BackupPolicy;
use aft::commands::lsp_prepare_rename::handle_lsp_prepare_rename;
use aft::commands::lsp_rename::handle_lsp_rename;
use aft::context::AppContext;
use aft::error::AftError;
use aft::lsp::client::LspEvent;
use aft::lsp::registry::ServerKind;
use aft::parser::TreeSitterProvider;
use aft::{config::Config, protocol::RawRequest};
use tempfile::tempdir;

fn fake_server_path() -> PathBuf {
    crate::test_helpers::fake_lsp::fake_server_binary()
}

fn rust_workspace_with_file() -> (tempfile::TempDir, PathBuf) {
    let temp_dir = tempdir().expect("tempdir");
    let root = temp_dir.path().join("workspace");
    let src_dir = root.join("src");

    fs::create_dir_all(&src_dir).expect("create src dir");
    fs::write(root.join("Cargo.toml"), "[package]\nname = \"demo\"\n").expect("write Cargo.toml");

    let main_rs = src_dir.join("main.rs");
    fs::write(&main_rs, "let hello = 1;\nprintln!(\"hello\");\nhello\n").expect("write main.rs");

    (temp_dir, main_rs)
}

fn app_context_with_fake_lsp() -> AppContext {
    let ctx = AppContext::new(
        Box::new(TreeSitterProvider::new()),
        crate::context_storage::isolate(Config::default()),
    )
    .with_test_checkpoint_store();
    ctx.lsp()
        .override_binary(ServerKind::Rust, fake_server_path());
    ctx
}

fn collect_event<F>(ctx: &AppContext, predicate: F) -> Option<LspEvent>
where
    F: Fn(&LspEvent) -> bool,
{
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        for event in ctx.lsp().drain_events() {
            if predicate(&event) {
                return Some(event);
            }
        }
        thread::sleep(Duration::from_millis(25));
    }
    None
}

fn custom_event(ctx: &AppContext, method: &str) -> serde_json::Value {
    let maybe_event = collect_event(ctx, |event| {
        matches!(
            event,
            LspEvent::Notification {
                method: event_method,
                ..
            } if event_method == method
        )
    });

    match maybe_event {
        Some(LspEvent::Notification {
            method: event_method,
            params,
            ..
        }) if event_method == method => params.expect("custom notification params"),
        Some(other) => panic!("unexpected event: {other:?}"),
        None => panic!("timed out waiting for {method}"),
    }
}

fn file_uri(path: &Path) -> String {
    let canonical = crate::helpers::canonicalize_like_product(path);
    let url = url::Url::from_file_path(&canonical).expect("file url");
    url.to_string()
}

#[test]
fn test_prepare_rename_success() {
    let (_temp_dir, main_rs) = rust_workspace_with_file();
    let ctx = app_context_with_fake_lsp();

    let req: RawRequest = serde_json::from_value(serde_json::json!({
        "id": "prepare-1",
        "command": "lsp_prepare_rename",
        "file": main_rs.display().to_string(),
        "line": 1,
        "character": 5,
    }))
    .expect("request parses");

    let response = handle_lsp_prepare_rename(&req, &ctx);
    let json = serde_json::to_value(&response).expect("response serializes");

    assert_eq!(json["success"], true, "expected success: {json:#}");
    assert_eq!(json["can_rename"], true);
    assert_eq!(json["range"]["start_line"], 1);
    assert_eq!(json["range"]["start_column"], 5);
    assert_eq!(json["range"]["end_line"], 1);
    assert_eq!(json["range"]["end_column"], 10);
    assert_eq!(json["placeholder"], "hello");
}

#[test]
fn test_rename_applies_changes() {
    let (_temp_dir, main_rs) = rust_workspace_with_file();
    let ctx = app_context_with_fake_lsp();

    let req: RawRequest = serde_json::from_value(serde_json::json!({
        "id": "rename-1",
        "command": "lsp_rename",
        "file": main_rs.display().to_string(),
        "line": 1,
        "character": 5,
        "new_name": "greet",
    }))
    .expect("request parses");

    let response = handle_lsp_rename(&req, &ctx);
    let json = serde_json::to_value(&response).expect("response serializes");

    assert_eq!(json["success"], true, "expected success: {json:#}");
    assert_eq!(json["renamed"], true);
    assert_eq!(json["total_files"], 1);
    assert_eq!(json["total_edits"], 2);
    assert_eq!(json["changes"][0]["edits"], 2);
    let content = fs::read_to_string(&main_rs).expect("read renamed file");
    assert!(content.contains("let greet = 1;"), "content was: {content}");
    assert!(
        content.contains("println!(\"hello\");"),
        "content was: {content}"
    );
    assert!(content.contains("\ngreet\n"), "content was: {content}");
}

#[cfg(unix)]
fn linked_typescript_context() -> AppContext {
    let config = Config {
        lsp_servers: vec![
            aft::config::UserServerDef {
                id: "typescript".into(),
                disabled: true,
                ..Default::default()
            },
            aft::config::UserServerDef {
                id: "linked-typescript-test".into(),
                extensions: vec!["ts".into()],
                binary: fake_server_path().display().to_string(),
                root_markers: vec!["tsconfig.json".into()],
                ..Default::default()
            },
        ],
        ..Config::default()
    };
    AppContext::new(
        Box::new(TreeSitterProvider::new()),
        crate::context_storage::isolate(config),
    )
    .with_test_checkpoint_store()
}

#[cfg(unix)]
#[test]
fn linked_typescript_rename_and_diagnostics_use_one_document() {
    let temp = tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    fs::create_dir(root.join("store")).unwrap();
    fs::write(root.join("tsconfig.json"), "{}").unwrap();
    let target = root.join("store/3f2a");
    fs::write(&target, "let hello = 1;\nconsole.log(hello);\nhello;\n").unwrap();
    let link = root.join("app.ts");
    std::os::unix::fs::symlink(&target, &link).unwrap();

    let ctx = linked_typescript_context();
    ctx.lsp()
        .set_extra_env("AFT_FAKE_LSP_RENAME_OPEN_DOCUMENT", "1");
    let req: RawRequest = serde_json::from_value(serde_json::json!({
        "id": "rename-link",
        "command": "lsp_rename",
        "file": link,
        "line": 1,
        "character": 5,
        "new_name": "greet",
    }))
    .unwrap();
    let response = serde_json::to_value(handle_lsp_rename(&req, &ctx)).unwrap();
    assert_eq!(response["success"], true, "{response:#}");
    assert!(link.is_symlink());
    assert!(fs::read_to_string(&target)
        .unwrap()
        .starts_with("let greet"));

    let config = ctx.config();
    let reopened = ctx.lsp().ensure_file_open(&target, &config).unwrap();
    assert_eq!(reopened.server_keys.len(), 1);
    assert!(reopened.newly_opened.is_empty());

    let content = "let greet = 2;\nconsole.log(greet);\ngreet;\n";
    fs::write(&target, content).unwrap();
    let outcome = ctx.lsp_notify_and_collect_diagnostics(&link, content, Duration::from_secs(10));
    assert!(outcome.complete(), "{outcome:?}");
    assert!(!outcome.diagnostics.is_empty(), "{outcome:?}");
    assert!(outcome
        .diagnostics
        .iter()
        .all(|diagnostic| diagnostic.file == target));

    ctx.lsp().notify_file_closed(&target).unwrap();
    let closed = custom_event(&ctx, "custom/documentClosed");
    assert_eq!(
        closed["uri"],
        url::Url::from_file_path(&link).unwrap().as_str()
    );
}

/// A server has one open document per name, whichever file the name leads to.
#[cfg(unix)]
#[test]
fn a_link_that_leads_elsewhere_closes_its_previous_document() {
    let temp = tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    fs::create_dir(root.join("store")).unwrap();
    fs::write(root.join("tsconfig.json"), "{}").unwrap();
    let (first, second) = (root.join("store/3f2a"), root.join("store/9c1d"));
    fs::write(&first, "export const first = 1;\n").unwrap();
    fs::write(&second, "export const second = 2;\n").unwrap();
    let link = root.join("app.ts");
    let uri = url::Url::from_file_path(&link).unwrap();
    std::os::unix::fs::symlink(&first, &link).unwrap();
    let ctx = linked_typescript_context();
    let config = ctx.config();
    let open_link = || {
        let opened = crate::test_helpers::settled_lsp(&mut ctx.lsp(), |manager| {
            manager.ensure_file_open(&link, &config)
        });
        assert_eq!(opened.unwrap().newly_opened.len(), 1);
    };
    open_link();

    fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink(&second, &link).unwrap();
    open_link();
    assert_eq!(
        custom_event(&ctx, "custom/documentClosed")["uri"],
        uri.as_str()
    );

    // A file in the link's place, then a link in the file's place.
    fs::remove_file(&link).unwrap();
    fs::write(&link, "export const own = 3;\n").unwrap();
    open_link();
    assert_eq!(
        custom_event(&ctx, "custom/documentClosed")["uri"],
        uri.as_str()
    );
    fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink(&first, &link).unwrap();
    open_link();
    assert_eq!(
        custom_event(&ctx, "custom/documentClosed")["uri"],
        uri.as_str()
    );
}

/// The server's positions are for the text it was sent. Someone else's save
/// moves that text, so the edits must not be applied to it.
#[test]
fn test_rename_refuses_edits_for_an_older_text() {
    let (_temp_dir, main_rs) = rust_workspace_with_file();
    let ctx = app_context_with_fake_lsp();
    let rename = |new_name: &str| {
        let req: RawRequest = serde_json::from_value(serde_json::json!({
            "id": "rename-stale",
            "command": "lsp_rename",
            "file": main_rs.display().to_string(),
            "line": 1,
            "character": 5,
            "new_name": new_name,
        }))
        .expect("request parses");
        serde_json::to_value(handle_lsp_rename(&req, &ctx)).expect("response serializes")
    };
    let original = fs::read_to_string(&main_rs).expect("read file");

    // The document was opened as version 1.
    let refused = rename("__version_0__");
    assert_eq!(refused["code"], "file_changed_since_read", "{refused:#}");
    assert_eq!(fs::read_to_string(&main_rs).unwrap(), original);

    let refused = rename("__saved_meanwhile__");
    assert_eq!(refused["code"], "file_changed_since_read", "{refused:#}");
    assert_eq!(
        fs::read_to_string(&main_rs).unwrap(),
        format!("log(1, 2, 3);\n{original}")
    );
}

#[test]
fn test_rename_accepts_edits_for_the_version_it_sent() {
    let (_temp_dir, main_rs) = rust_workspace_with_file();
    let ctx = app_context_with_fake_lsp();
    let req: RawRequest = serde_json::from_value(serde_json::json!({
        "id": "rename-versioned",
        "command": "lsp_rename",
        "file": main_rs.display().to_string(),
        "line": 1,
        "character": 5,
        "new_name": "__version_1__",
    }))
    .expect("request parses");
    let json = serde_json::to_value(handle_lsp_rename(&req, &ctx)).expect("response serializes");
    assert_eq!(json["success"], true, "expected success: {json:#}");
    let content = fs::read_to_string(&main_rs).expect("read renamed file");
    assert!(
        content.starts_with("let __version_1__ = 1;"),
        "content was: {content}"
    );
}

#[test]
fn test_rename_rollback_on_failure() {
    let (_temp_dir, main_rs) = rust_workspace_with_file();
    let ctx = app_context_with_fake_lsp();
    let original = fs::read_to_string(&main_rs).expect("read original file");

    let req: RawRequest = serde_json::from_value(serde_json::json!({
        "id": "rename-rollback",
        "command": "lsp_rename",
        "file": main_rs.display().to_string(),
        "line": 1,
        "character": 5,
        "new_name": "__force_failure__",
    }))
    .expect("request parses");

    let response = handle_lsp_rename(&req, &ctx);
    let json = serde_json::to_value(&response).expect("response serializes");

    assert_eq!(json["success"], false, "expected failure: {json:#}");
    let current = fs::read_to_string(&main_rs).expect("read rolled back file");
    assert_eq!(current, original);

    let history = ctx
        .backup()
        .lock()
        .try_history(aft::protocol::DEFAULT_SESSION_ID, &main_rs)
        .unwrap();
    assert!(
        history.is_empty(),
        "rollback should pop consumed backup entries"
    );
}

#[test]
fn test_rename_rollback_on_failure_when_backups_disabled() {
    let (_temp_dir, main_rs) = rust_workspace_with_file();
    let ctx = app_context_with_fake_lsp();
    ctx.backup().lock().set_policy(BackupPolicy {
        enabled: false,
        ..BackupPolicy::default()
    });
    let original = fs::read_to_string(&main_rs).expect("read original file");

    let req: RawRequest = serde_json::from_value(serde_json::json!({
        "id": "rename-rollback-disabled",
        "command": "lsp_rename",
        "file": main_rs.display().to_string(),
        "line": 1,
        "character": 5,
        "new_name": "__force_failure__",
    }))
    .expect("request parses");

    let response = handle_lsp_rename(&req, &ctx);
    let json = serde_json::to_value(&response).expect("response serializes");

    assert_eq!(json["success"], false, "expected failure: {json:#}");
    let current = fs::read_to_string(&main_rs).expect("read rolled back file");
    assert_eq!(current, original);
    let history = ctx
        .backup()
        .lock()
        .try_history(aft::protocol::DEFAULT_SESSION_ID, &main_rs);
    assert!(matches!(history, Err(AftError::BackupsDisabled)));
}

#[test]
fn test_rename_notifies_lsp() {
    let (_temp_dir, main_rs) = rust_workspace_with_file();
    let ctx = app_context_with_fake_lsp();
    let expected_uri = file_uri(&main_rs);

    let req: RawRequest = serde_json::from_value(serde_json::json!({
        "id": "rename-notify",
        "command": "lsp_rename",
        "file": main_rs.display().to_string(),
        "line": 1,
        "character": 5,
        "new_name": "greet",
    }))
    .expect("request parses");

    let response = handle_lsp_rename(&req, &ctx);
    let json = serde_json::to_value(&response).expect("response serializes");
    assert_eq!(json["success"], true, "expected success: {json:#}");

    let changed = custom_event(&ctx, "custom/documentChanged");
    assert_eq!(changed["uri"], expected_uri);
    assert_eq!(changed["version"], 2);
}
