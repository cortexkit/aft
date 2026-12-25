use crate::access_policy::{
    ask_route_guard, scope_guard, AskRoute, ScopeGuard, ACCESS_ASK_REQUIRED,
};
use crate::config::Config;
use crate::context::AppContext;
use crate::db::access_grants::{self, ScopeKey};
use crate::protocol::{RawRequest, Response};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;

struct Fixture {
    ctx: AppContext,
    root: PathBuf,
    typo: PathBuf,
    sibling: PathBuf,
    outside: PathBuf,
}

impl Fixture {
    fn isolated(name: &str) -> Option<Self> {
        let base = crate::upper_test_context::isolated_test_fixture(name, |dir, command| {
            let home = crate::path_identity::canonicalize_normalized(dir).join("home");
            command
                .env("HOME", &home)
                .env("USERPROFILE", &home)
                .env_remove("XDG_DATA_HOME");
        })?;
        let base = crate::path_identity::canonicalize_normalized(&base);
        let checkouts = base.join("home/.local/share/cortexkit/alfonso/worktrees/repo/hash");
        let normalize = crate::path_identity::normalize_path;
        let root = normalize(&checkouts.join("bg_cc3b13cb526972aa"));
        let typo = normalize(&checkouts.join("bg_cc3b13cb526172aa/src/file.rs"));
        let sibling = normalize(&checkouts.join("bg_sibling/src/file.rs"));
        let outside = normalize(&base.join("outside/file.rs"));
        for path in [&root.join("src/file.rs"), &sibling, &outside] {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "before\n").unwrap();
        }
        let config = Config {
            project_root: Some(root.clone()),
            storage_dir: Some(base.join("store")),
            ..Config::default()
        };
        let ctx = crate::test_context(Box::new(crate::language::StubProvider), config);
        ctx.set_db(Arc::new(crate::db::DbMutex::new(
            crate::db::open(&base.join("grants.db")).unwrap(),
        )));
        Some(Self {
            ctx,
            root,
            typo,
            sibling,
            outside,
        })
    }

    fn scope(&self, kind: &str) -> ScopeGuard {
        let stamp = serde_json::from_value(json!({
            "owner": {"kind": "reserved", "module_id": "prefrontal-core"},
            "ref": format!("checkout-{kind}"), "kind": kind, "scope_epoch": 1,
            "owner_authorized": true
        }))
        .unwrap();
        let scope = ScopeKey::from_stamp(&stamp);
        let db = self.ctx.db().unwrap();
        let conn = db.lock().unwrap();
        access_grants::register_scope(&conn, &scope, None, &self.ctx.config()).unwrap();
        if kind == "worker" {
            access_grants::register_worker(&conn, &scope).unwrap();
        }
        scope_guard(Some(scope))
    }

    fn edit(&self, path: &Path) -> Response {
        crate::commands::edit_match::handle_edit_match(
            &request(
                "edit_match",
                json!({"file":path,"match":"before","replacement":"after"}),
            ),
            &self.ctx,
        )
    }

    fn read(&self, path: &Path) -> Response {
        crate::commands::read::handle_read(&request("read", json!({"file":path})), &self.ctx)
    }

    fn assert_typo_refusal(&self, reply: Response) {
        assert!(!reply.success, "{:?}", reply.data);
        assert_eq!(
            reply.data["code"], "path_outside_checkout",
            "{:?}",
            reply.data
        );
        assert_eq!(reply.data["message"], format!(
            "{} is not in your checkout, and its checkout folder does not exist. Your checkout is {}; use a path inside it.",
            self.typo.display(), self.root.display()
        ));
        assert!(reply.data.get("ask").is_none(), "{:?}", reply.data);
    }
}

fn request(command: &str, params: Value) -> RawRequest {
    RawRequest {
        id: "worker-checkout-path".into(),
        command: command.into(),
        session_id: Some("worker-checkout-path".into()),
        lsp_hints: None,
        params,
    }
}

fn consent() -> crate::access_policy::AskRouteGuard {
    ask_route_guard(Some(AskRoute::Consent {
        once: Vec::new(),
        launch: None,
    }))
}

fn assert_asks(reply: Response, path: &Path) {
    assert!(!reply.success, "{:?}", reply.data);
    assert_eq!(reply.data["code"], ACCESS_ASK_REQUIRED, "{:?}", reply.data);
    assert_eq!(
        reply.data["ask"]["path"],
        json!(crate::path_identity::normalize_path(path))
    );
}

#[test]
fn worker_checkout_typo_edit_refuses_without_asking() {
    let name = concat!(
        module_path!(),
        "::worker_checkout_typo_edit_refuses_without_asking"
    );
    let Some(f) = Fixture::isolated(name) else {
        return;
    };
    let _scope = f.scope("worker");
    let _route = consent();
    f.assert_typo_refusal(f.edit(&f.typo));
}

#[test]
fn worker_checkout_typo_read_refuses_without_asking() {
    let name = concat!(
        module_path!(),
        "::worker_checkout_typo_read_refuses_without_asking"
    );
    let Some(f) = Fixture::isolated(name) else {
        return;
    };
    let _scope = f.scope("worker");
    let _route = consent();
    f.assert_typo_refusal(f.read(&f.typo));
}

#[test]
fn worker_checkout_other_outside_paths_keep_asking() {
    let name = concat!(
        module_path!(),
        "::worker_checkout_other_outside_paths_keep_asking"
    );
    let Some(f) = Fixture::isolated(name) else {
        return;
    };
    let _scope = f.scope("worker");
    let _route = consent();
    for path in [&f.sibling, &f.outside] {
        assert_asks(f.edit(path), path);
        assert_asks(f.read(path), path);
    }
    let missing_in_sibling = f.sibling.with_file_name("missing.rs");
    assert_asks(f.edit(&missing_in_sibling), &missing_in_sibling);
    assert_eq!(f.read(&missing_in_sibling).data["code"], "not_found");
}

#[test]
fn head_checkout_typo_keeps_asking_for_edit_and_not_found_for_read() {
    let name = concat!(
        module_path!(),
        "::head_checkout_typo_keeps_asking_for_edit_and_not_found_for_read"
    );
    let Some(f) = Fixture::isolated(name) else {
        return;
    };
    let _scope = f.scope("head");
    let _route = consent();
    assert_asks(f.edit(&f.typo), &f.typo);
    assert_eq!(f.read(&f.typo).data["code"], "not_found");
}

/// `allow` skips the question for a path that a file tool names, also in a
/// worker's session and in another worker's checkout.
#[test]
fn worker_file_tools_leave_the_checkout_unasked_under_allow() {
    let name = concat!(
        module_path!(),
        "::worker_file_tools_leave_the_checkout_unasked_under_allow"
    );
    let Some(f) = Fixture::isolated(name) else {
        return;
    };
    f.ctx.update_config(|config| {
        config.file_access.outside_project = crate::config::OutsideProject::Allow;
    });
    let _scope = f.scope("worker");
    let _route = consent();
    for path in [&f.sibling, &f.outside] {
        let read = f.read(path);
        assert!(read.success, "{path:?}: {:?}", read.data);
        let edit = f.edit(path);
        assert!(edit.success, "{path:?}: {:?}", edit.data);
        assert_eq!(std::fs::read_to_string(path).unwrap(), "after\n");
    }
}
