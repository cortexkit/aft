use std::{fs, path::PathBuf, sync::Arc};

fn fixture() -> (tempfile::TempDir, PathBuf, AppContext) {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    let root = base.join("project");
    let storage = base.join("storage");
    fs::create_dir(&root).unwrap();
    let ctx = crate::test_context(
        Box::new(TreeSitterProvider::new()),
        Config {
            project_root: Some(root.clone()),
            storage_dir: Some(storage.clone()),
            ..Default::default()
        },
    );
    ctx.set_db(Arc::new(crate::db::DbMutex::new(
        crate::db::open(&storage.join("aft.db")).unwrap(),
    )));
    (dir, root, ctx)
}

fn register(ctx: &AppContext, worker: bool) -> ScopeKey {
    let scope = ScopeKey {
        owner: "test-owner".into(),
        scope_ref: format!("worker-{worker}"),
        epoch: 1,
    };
    let db = ctx.db().unwrap();
    let conn = db.lock().unwrap();
    access_grants::register_scope(&conn, &scope, None, &ctx.config()).unwrap();
    if worker {
        access_grants::register_worker(&conn, &scope).unwrap();
    } else {
        access_grants::register_agent(&conn, &scope, "head", true).unwrap();
    }
    scope
}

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
    // File tools enforce project controls even without a native shell sandbox.
    crate::sandbox_spawn::with_implicit_profile_availability_for_test(
        false,
        assert_project_control_file_tools_follow_worker_level,
    );
}

fn assert_project_control_file_tools_follow_worker_level() {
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
    let (_dir, root, ctx) = fixture();
    for worker in [true, false] {
        let _scope = crate::access_policy::scope_guard(Some(register(&ctx, worker)));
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
                    assert!(result.success, "{worker} {mode} {operation}: {result:?}");
                }
            }
        }
    }
}

#[test]
#[cfg(unix)]
fn project_control_file_tools_refuse_mutating_an_intermediate_link() {
    for mode in [SandboxMode::Standard, SandboxMode::Strict] {
        let (_dir, root, ctx) = fixture();
        let _scope = crate::access_policy::scope_guard(Some(register(&ctx, true)));
        ctx.update_config(|config| config.sandbox.profile.worker = mode);
        let alias = root.join("alias.json");
        std::os::unix::fs::symlink("alias.json", root.join(".mcp.json")).unwrap();
        std::os::unix::fs::symlink("original.json", &alias).unwrap();
        fs::write(root.join("original.json"), "original\n").unwrap();

        let req = |command: &str, params| RawRequest {
            id: format!("{mode}-{command}"),
            command: command.into(),
            params,
            lsp_hints: None,
            session_id: None,
        };
        refused(
            &super::write::handle_write(
                &req("write", json!({"file": "alias.json", "content": "new\n"})),
                &ctx,
            ),
            "alias.json",
        );
        refused(
            &super::move_file::handle_move_file(
                &req(
                    "move",
                    json!({"file": "alias.json", "destination": "moved.json"}),
                ),
                &ctx,
            ),
            "alias.json",
        );
        refused(
            &super::delete_file::handle_delete_file(
                &req("delete", json!({"file": "alias.json"})),
                &ctx,
            ),
            "alias.json",
        );
        assert_eq!(
            fs::read_link(&alias).unwrap(),
            PathBuf::from("original.json")
        );
        assert_eq!(fs::read_to_string(&alias).unwrap(), "original\n");
        assert!(!root.join("moved.json").exists());
    }
}

#[test]
#[cfg(unix)]
fn project_control_file_tools_refuse_targets_linked_from_outside_directories() {
    use std::os::unix::fs::symlink;

    let (_dir, root, ctx) = fixture();
    let _scope = crate::access_policy::scope_guard(Some(register(&ctx, true)));
    let external = root.with_file_name("external");
    fs::create_dir(&external).unwrap();
    symlink(&external, root.join(".vscode")).unwrap();
    symlink("../project/ordinary.json", external.join("tasks.json")).unwrap();
    fs::write(root.join("ordinary.json"), "old\n").unwrap();

    type Handler = fn(&RawRequest, &AppContext) -> Response;
    let operations: [(&str, Handler, Value); 4] = [
        (
            "write",
            super::write::handle_write,
            json!({"file": "ordinary.json", "content": "new\n"}),
        ),
        (
            "edit",
            super::edit_match::handle_edit_match,
            json!({"file": "ordinary.json", "match": "old", "replacement": "new", "validate": "off"}),
        ),
        (
            "apply_patch",
            super::apply_patch::handle_apply_patch,
            json!({"patch_text": "*** Begin Patch\n*** Update File: ordinary.json\n@@\n-old\n+new\n*** End Patch", "validate": "off"}),
        ),
        (
            "aft_move",
            super::move_file::handle_move_file,
            json!({"file": "ordinary.json", "destination": "moved.json"}),
        ),
    ];
    for mode in [SandboxMode::Standard, SandboxMode::Strict] {
        ctx.update_config(|config| config.sandbox.profile.worker = mode);
        let req = |command: &str, params| RawRequest {
            id: format!("{mode}-{command}"),
            command: command.into(),
            params,
            lsp_hints: None,
            session_id: None,
        };
        for (command, handler, params) in &operations {
            refused(
                &handler(&req(command, params.clone()), &ctx),
                "ordinary.json",
            );
            assert_eq!(
                fs::read_to_string(external.join("tasks.json")).unwrap(),
                "old\n"
            );
            assert!(!root.join("moved.json").exists());
        }
        let content = format!("{mode}\n");
        let reply = super::write::handle_write(
            &req(
                "write",
                json!({"file": "unlinked.txt", "content": &content}),
            ),
            &ctx,
        );
        assert!(reply.success, "{mode}: {reply:?}");
        assert_eq!(
            fs::read_to_string(root.join("unlinked.txt")).unwrap(),
            content
        );
    }
}

#[test]
#[cfg(unix)]
fn project_control_file_tools_refuse_when_an_outside_directory_is_unreadable() {
    use std::os::unix::fs::{symlink, PermissionsExt};

    let (_dir, root, ctx) = fixture();
    let _scope = crate::access_policy::scope_guard(Some(register(&ctx, true)));
    ctx.update_config(|config| config.sandbox.profile.worker = SandboxMode::Strict);
    let external = root.with_file_name("external");
    fs::create_dir(&external).unwrap();
    symlink(&external, root.join(".vscode")).unwrap();
    symlink("../project/ordinary.json", external.join("tasks.json")).unwrap();
    fs::write(root.join("ordinary.json"), "old\n").unwrap();

    let permissions = fs::metadata(&external).unwrap().permissions();
    fs::set_permissions(&external, fs::Permissions::from_mode(0o000)).unwrap();
    let probe = fs::read_dir(&external);
    let request = RawRequest {
        id: "write-unreadable".into(),
        command: "write".into(),
        params: json!({"file": "ordinary.json", "content": "new\n"}),
        lsp_hints: None,
        session_id: None,
    };
    let reply = super::write::handle_write(&request, &ctx);
    fs::set_permissions(&external, permissions).unwrap();

    assert_eq!(
        probe
            .err()
            .expect("run without DAC override privileges")
            .kind(),
        std::io::ErrorKind::PermissionDenied,
    );
    assert_eq!(reply.data["code"], "path_access_denied", "{reply:?}");
    assert_eq!(
        fs::read_to_string(root.join("ordinary.json")).unwrap(),
        "old\n"
    );
}

#[test]
#[cfg(unix)]
fn project_control_file_tools_refuse_exactly_granted_link_targets() {
    use crate::access_policy::{AccessGrant, AccessOperation, GrantKind};

    for mode in [SandboxMode::Standard, SandboxMode::Strict] {
        let (_dir, root, ctx) = fixture();
        let scope = register(&ctx, true);
        let target = root.with_file_name("external-mcp.json");
        let ordinary = root.with_file_name("ordinary.json");
        {
            let db = ctx.db().unwrap();
            let conn = db.lock().unwrap();
            for path in [&target, &ordinary] {
                fs::write(path, "original\n").unwrap();
                let grant = AccessGrant {
                    path: path.clone(),
                    kind: GrantKind::File,
                    operation: AccessOperation::Write,
                };
                access_grants::insert(&conn, &scope, &grant).unwrap();
            }
        }
        let _scope = crate::access_policy::scope_guard(Some(scope));
        ctx.update_config(|config| config.sandbox.profile.worker = mode);
        std::os::unix::fs::symlink(&target, root.join(".mcp.json")).unwrap();

        let write = |path: &std::path::Path| {
            let req = RawRequest {
                id: format!("{mode}-write-{}", path.display()),
                command: "write".into(),
                params: json!({"file": path, "content": "new\n"}),
                lsp_hints: None,
                session_id: None,
            };
            super::write::handle_write(&req, &ctx)
        };
        let reply = write(&ordinary);
        assert!(reply.success, "{mode}: {reply:?}");
        assert_eq!(fs::read_to_string(&ordinary).unwrap(), "new\n");
        refused(&write(&target), target.to_str().unwrap());
        assert_eq!(fs::read_to_string(&target).unwrap(), "original\n");
    }
}

#[test]
fn project_control_incomplete_walk_uses_existing_path_access_refusal() {
    let (_dir, root, ctx) = fixture();
    let _scope = crate::access_policy::scope_guard(Some(register(&ctx, true)));
    ctx.update_config(|config| config.sandbox.profile.worker = SandboxMode::Strict);
    let depth = crate::access_policy::project_controls::MAX_CONTROL_DEPTH;
    let nested = (0..=depth).fold(root.join(".vscode"), |path, _| path.join("dir"));
    fs::create_dir_all(nested).unwrap();
    let request = RawRequest {
        id: "write-unverified".into(),
        command: "write".into(),
        params: json!({"file": "ordinary.txt", "content": "do not write"}),
        lsp_hints: None,
        session_id: None,
    };
    let reply = super::write::handle_write(&request, &ctx);
    assert_eq!(reply.data["code"], "path_access_denied", "{reply:?}");
    assert!(!root.join("ordinary.txt").exists());
}

#[test]
fn project_control_walk_cost_per_edit() {
    let (_dir, root, ctx) = fixture();
    let _scope = crate::access_policy::scope_guard(Some(register(&ctx, true)));
    for file in [
        ".vscode/settings.json",
        ".vscode/launch.json",
        ".vscode/tasks.json",
        ".vscode/extensions.json",
        ".claude/settings.json",
        ".claude/settings.local.json",
        ".claude/commands/test.md",
        ".claude/commands/deploy.md",
        ".claude/agents/review.md",
    ] {
        let path = root.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "fixture\n").unwrap();
    }
    let mut samples = [Vec::new(), Vec::new()];
    let mut id = 0;
    for _ in 0..32 {
        for (samples, level) in samples
            .iter_mut()
            .zip([SandboxMode::Off, SandboxMode::Strict])
        {
            ctx.update_config(|config| config.sandbox.profile.worker = level);
            let file = root.join("ordinary.txt");
            fs::write(&file, "before\n").unwrap();
            let request = RawRequest {
                id: format!("measure-{id}"),
                command: "edit".into(),
                params: json!({"file": "ordinary.txt", "match": "before", "replacement": "after", "validate": "off"}),
                lsp_hints: None,
                session_id: None,
            };
            id += 1;
            let started = std::time::Instant::now();
            let reply = super::edit_match::handle_edit_match(&request, &ctx);
            samples.push(started.elapsed().as_micros() as i64);
            assert!(reply.success, "{reply:?}");
            assert_eq!(fs::read_to_string(file).unwrap(), "after\n");
        }
    }
    for sample in &mut samples {
        sample.sort_unstable();
    }
    let off = samples[0][16];
    let strict = samples[1][16];
    eprintln!(
        "32 warm edits per level: median off={off}us strict={strict}us, delta={}us",
        strict - off
    );
}

/// A request confined to the project comes from a connected app or from an
/// agent on another computer. The person's own level for workers must not open
/// the control files to it, and everything else in the project stays writable.
#[test]
fn project_control_files_are_closed_to_every_write_of_a_confined_request() {
    const SESSION: &str = "app";
    type Handler = fn(&RawRequest, &AppContext) -> Response;
    let (_dir, root, ctx) = fixture();
    ctx.update_config(|config| {
        config.sandbox.profile.head = SandboxMode::Off;
        config.sandbox.profile.worker = SandboxMode::Off;
    });
    let call = |handler: Handler, command: &str, params: Value, confined: bool| {
        let id = format!("{command}-{confined}");
        let _confined = confined.then(|| ctx.force_restrict_guard(&id));
        handler(
            &RawRequest {
                id,
                command: command.into(),
                params,
                lsp_hints: None,
                session_id: Some(SESSION.into()),
            },
            &ctx,
        )
    };
    let refused = |response: &Response, path: &str| {
        assert_eq!(
            response.data["code"], "access_project_control",
            "{response:?}"
        );
        assert_eq!(response.data["message"], format!("{path} is a project control file (editor, agent, shell or Git settings). Connected apps and agents on other computers can't change it; ask the person to change it."));
    };
    let read = |path: &str| fs::read_to_string(root.join(path)).unwrap();
    let write: Handler = super::write::handle_write;

    fs::create_dir_all(root.join(".git/hooks")).unwrap();
    fs::create_dir_all(root.join(".vscode")).unwrap();
    for path in [
        ".git/config",
        ".git/hooks/pre-commit",
        ".envrc",
        ".vscode/tasks.json",
    ] {
        fs::write(root.join(path), "old\n").unwrap();
        let reply = call(
            write,
            "write",
            json!({"file": path, "content": "new\n"}),
            true,
        );
        refused(&reply, path);
        assert_eq!(read(path), "old\n");
    }

    // The person's own session leaves an undo step and a checkpoint behind.
    let control = ".vscode/launch.ts";
    fs::write(root.join(control), "old(1);\n").unwrap();
    let saved = call(
        super::checkpoint::handle_checkpoint,
        "checkpoint",
        json!({"name": "before", "files": [control]}),
        false,
    );
    assert!(saved.success, "{saved:?}");
    let changed = call(
        write,
        "write",
        json!({"file": control, "content": "old(2);\n"}),
        false,
    );
    assert!(changed.success, "{changed:?}");
    fs::write(root.join("ordinary.txt"), "source\n").unwrap();

    let operations: [(&str, Handler, Value); 9] = [
        (
            "edit",
            super::edit_match::handle_edit_match,
            json!({"file": control, "match": "old", "replacement": "new"}),
        ),
        (
            "apply_patch",
            super::apply_patch::handle_apply_patch,
            json!({"patch_text": format!("*** Begin Patch\n*** Update File: {control}\n@@\n-old(2);\n+new(2);\n*** End Patch"), "validate": "off"}),
        ),
        (
            "delete",
            super::delete_file::handle_delete_file,
            json!({"file": control}),
        ),
        (
            "move in",
            super::move_file::handle_move_file,
            json!({"file": "ordinary.txt", "destination": ".vscode/moved.txt"}),
        ),
        (
            "move out",
            super::move_file::handle_move_file,
            json!({"file": control, "destination": "moved.ts"}),
        ),
        ("undo", super::undo::handle_undo, json!({"file": control})),
        ("undo last", super::undo::handle_undo, json!({})),
        (
            "restore",
            super::restore_checkpoint::handle_restore_checkpoint,
            json!({"name": "before"}),
        ),
        (
            "ast_replace",
            super::ast_replace::handle_ast_replace,
            json!({"pattern": "old($A)", "rewrite": "new($A)", "lang": "typescript", "paths": [control], "dry_run": false}),
        ),
    ];
    for (operation, handler, params) in operations {
        let reply = call(handler, operation, params, true);
        assert_eq!(
            reply.data["code"], "access_project_control",
            "{operation}: {reply:?}"
        );
        assert_eq!(read(control), "old(2);\n", "{operation}");
        assert_eq!(read("ordinary.txt"), "source\n", "{operation}");
        assert!(!root.join("moved.ts").exists(), "{operation}");
        assert!(!root.join(".vscode/moved.txt").exists(), "{operation}");
    }

    for path in [
        "src/main.ts",
        "package.json",
        "Makefile",
        ".github/workflows/ci.yml",
        ".gitignore",
        "src/.vscode/tasks.json",
    ] {
        for content in ["first\n", "second\n"] {
            let reply = call(
                write,
                "write",
                json!({"file": path, "content": content, "create_dirs": true}),
                true,
            );
            assert!(reply.success, "{path}: {reply:?}");
            assert_eq!(read(path), content);
        }
    }

    // The same undo works for the person's own session.
    let undone = call(
        super::undo::handle_undo,
        "undo",
        json!({"file": control}),
        false,
    );
    assert!(undone.success, "{undone:?}");
    assert_eq!(read(control), "old(1);\n");
}

/// A write must not get slow, or impossible, beside large agent settings.
#[test]
fn a_confined_write_beside_too_many_settings_names_the_large_folder() {
    let (_dir, root, ctx) = fixture();
    let packages = root.join(".pi/node_modules");
    let write = |id: &str| {
        let _confined = ctx.force_restrict_guard(id);
        super::write::handle_write(
            &RawRequest {
                id: id.into(),
                command: "write".into(),
                params: json!({"file": "ordinary.txt", "content": format!("{id}\n")}),
                lsp_hints: None,
                session_id: None,
            },
            &ctx,
        )
    };
    // About as many files per folder as installed packages have.
    let fill = |files: std::ops::Range<usize>| {
        for index in files {
            let folder = packages.join((index / 10).to_string());
            if index % 10 == 0 {
                fs::create_dir_all(&folder).unwrap();
            }
            fs::write(folder.join((index % 10).to_string()), []).unwrap();
        }
    };
    let mut from = 0;
    for files in [7_000, 54_000] {
        fill(from..files);
        from = files;
        let mut times: Vec<_> = (0..5)
            .map(|round| {
                let started = std::time::Instant::now();
                let reply = write(&format!("{files}-{round}"));
                assert!(reply.success, "{reply:?}");
                started.elapsed()
            })
            .collect();
        times.sort_unstable();
        eprintln!(
            "one write beside {} entries: median {:?}",
            files + files / 10,
            times[2]
        );
    }
    fill(from..60_000);
    let refused = write("too-many");
    assert_eq!(refused.data["code"], "path_access_denied", "{refused:?}");
    assert_eq!(
        refused.data["message"],
        format!("ordinary.txt can't be changed: {} has more than 65536 entries, too many to check whether one of them is a link to this file. Ask the person to make that folder smaller.", root.join(".pi").display().to_string().trim_start_matches(r"\\?\"))
    );
}
