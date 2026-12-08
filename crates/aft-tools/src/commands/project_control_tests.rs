use std::{
    fs,
    sync::{Arc, Mutex},
};

use serde_json::{json, Value};

use crate::db::access_grants::{self, ScopeKey};
use crate::{
    config::{Config, SandboxMode},
    context::AppContext,
    parser::TreeSitterProvider,
    protocol::{RawRequest, Response},
};

fn refused(response: &Response, path: &str) {
    assert_eq!(
        response.data["code"], "access_project_control",
        "{response:?}"
    );
    assert_eq!(response.data["message"], format!("{path} is a project control file (editor, agent, shell or Git settings). Worker sessions can't change it; ask the agent that started you."));
}

#[test]
fn project_control_file_tools_follow_worker_level() {
    type Handler = fn(&RawRequest, &AppContext) -> Response;
    let operations: [(&str, Handler, Value, &str, bool); 6] = [
        (
            "write",
            super::write::handle_write,
            json!({"file": ".mcp.json", "content": "new\n"}),
            ".mcp.json",
            false,
        ),
        (
            "edit",
            super::edit_match::handle_edit_match,
            json!({"file": ".mcp.json", "match": "old", "replacement": "new"}),
            ".mcp.json",
            true,
        ),
        (
            "patch",
            super::apply_patch::handle_apply_patch,
            json!({"patch_text": "*** Begin Patch\n*** Add File: .vscode/tasks.json\n+new\n*** End Patch", "validate": "off"}),
            ".vscode/tasks.json",
            false,
        ),
        (
            "delete",
            super::delete_file::handle_delete_file,
            json!({"file": ".mcp.json"}),
            ".mcp.json",
            true,
        ),
        (
            "move in",
            super::move_file::handle_move_file,
            json!({"file": "ordinary.txt", "destination": ".mcp.json"}),
            ".mcp.json",
            false,
        ),
        (
            "move out",
            super::move_file::handle_move_file,
            json!({"file": ".mcp.json", "destination": "moved.txt"}),
            ".mcp.json",
            true,
        ),
    ];
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    let root = base.join("project");
    let storage = base.join("storage");
    fs::create_dir(&root).unwrap();
    let ctx = AppContext::new(
        Box::new(TreeSitterProvider::new()),
        Config {
            project_root: Some(root.clone()),
            storage_dir: Some(storage.clone()),
            ..Default::default()
        },
    );
    ctx.set_db(Arc::new(Mutex::new(
        crate::db::open(&storage.join("aft.db")).unwrap(),
    )));
    for worker in [true, false] {
        let scope = ScopeKey {
            owner: "test-owner".into(),
            scope_ref: format!("worker-{worker}"),
            epoch: 1,
        };
        {
            let db = ctx.db().unwrap();
            let conn = db.lock().unwrap();
            access_grants::register_scope(&conn, &scope, None, &ctx.config()).unwrap();
            if worker {
                access_grants::register_worker(&conn, &scope).unwrap();
            } else {
                access_grants::register_agent(&conn, &scope, "head", true).unwrap();
            }
        }
        let _scope = crate::access_policy::scope_guard(Some(scope));
        for mode in [
            SandboxMode::Standard,
            SandboxMode::Strict,
            SandboxMode::Off,
            SandboxMode::Credentials,
        ] {
            ctx.update_config(|config| {
                config.sandbox.profile.head = mode;
                config.sandbox.profile.worker = mode;
            });
            for (operation, handler, params, control, exists) in &operations {
                let _ = fs::remove_dir_all(root.join(".vscode"));
                let _ = fs::remove_file(root.join(".mcp.json"));
                let _ = fs::remove_file(root.join("moved.txt"));
                fs::write(root.join("ordinary.txt"), "source\n").unwrap();
                if *exists {
                    fs::write(root.join(control), "old\n").unwrap();
                }
                let req = RawRequest {
                    id: format!("{worker}-{mode}-{operation}"),
                    command: operation.to_string(),
                    params: params.clone(),
                    lsp_hints: None,
                    session_id: None,
                };
                let result = handler(&req, &ctx);
                if worker && mode >= SandboxMode::Standard {
                    refused(&result, control);
                    if *exists {
                        assert_eq!(fs::read_to_string(root.join(control)).unwrap(), "old\n");
                    } else {
                        assert!(!root.join(control).exists());
                    }
                    assert_eq!(
                        fs::read_to_string(root.join("ordinary.txt")).unwrap(),
                        "source\n"
                    );
                    assert!(!root.join("moved.txt").exists());
                } else {
                    assert!(
                        result.data.get("code").is_none(),
                        "{worker} {mode} {operation}: {result:?}"
                    );
                }
            }
        }
    }
}
