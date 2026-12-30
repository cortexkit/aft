use super::{
    force_restrict_tests::{link_worktree, plugin_route},
    AppContext,
};
use crate::access_policy::{self, AccessDecision, ApprovalMode, AskRoute};
use crate::config::{Config, OutsideProject};
use crate::db::access_grants::{self, ScopeKey};
use crate::language::StubProvider;
use std::path::PathBuf;
use std::sync::Arc;

struct Fixture {
    _dir: tempfile::TempDir,
    ctx: AppContext,
    target: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir_in(crate::test_support::manifest_dir()).unwrap();
        let root = dir.path().join("project");
        let store = dir.path().join("store");
        for path in [&root, &store] {
            std::fs::create_dir(path).unwrap();
        }
        // Give the project its own Git directory so the head's linked-worktree
        // exemption does not treat the sibling file as part of this checkout.
        std::fs::create_dir(root.join(".git")).unwrap();
        let target = dir.path().join("outside.txt");
        std::fs::write(&target, "outside the project").unwrap();
        let ctx = AppContext::new(
            Box::new(StubProvider),
            Config {
                project_root: Some(root),
                storage_dir: Some(store),
                ..Config::default()
            },
        );
        Self {
            _dir: dir,
            ctx,
            target,
        }
    }

    fn set(&self, outside: OutsideProject) {
        self.ctx
            .update_config(|config| config.file_access.outside_project = outside);
    }

    fn read(&self) -> Result<PathBuf, crate::protocol::Response> {
        self.ctx
            .validate_read_path("outside", "session", &self.target)
    }

    fn write(&self) -> Result<PathBuf, crate::protocol::Response> {
        self.ctx.validate_write_location("outside", &self.target)
    }
}

fn consent() -> AskRoute {
    AskRoute::Consent {
        once: Vec::new(),
        launch: None,
    }
}

#[test]
fn outside_project_read_and_write_matrix() {
    let f = Fixture::new();
    let owner = Arc::new(());
    let _temp = access_policy::temp::override_roots_for_test(Vec::new());
    let db = Arc::new(crate::db::DbMutex::new(
        crate::db::open(&f.ctx.storage_dir().join("aft.db")).unwrap(),
    ));
    f.ctx.set_db(db.clone());
    for role in ["head", "worker", "run", "plugin"] {
        let key = ScopeKey {
            owner: "test-owner".into(),
            scope_ref: role.into(),
            epoch: 1,
        };
        {
            let conn = db.lock().unwrap();
            access_grants::register_scope(&conn, &key, None, &f.ctx.config()).unwrap();
            match role {
                "head" | "run" => {
                    access_grants::register_agent(&conn, &key, "agent", role == "head").unwrap()
                }
                "worker" => access_grants::register_worker(&conn, &key).unwrap(),
                _ => {}
            }
            access_grants::set_mode(&conn, &key, ApprovalMode::Ask).unwrap();
        }
        let _scope = access_policy::scope_guard(Some(key.clone()));
        let _head =
            access_policy::linked_worktree::head_scope_guard((role == "head").then_some("session"));
        let _route = if role == "plugin" {
            plugin_route(&owner)
        } else {
            access_policy::ask_route_guard(Some(consent()))
        };
        let ask_code = if role == "plugin" {
            "permission_required"
        } else {
            access_policy::ACCESS_ASK_REQUIRED
        };
        // `allow` counts for main agents. A worker still asks its head.
        let under_allow = (role == "worker").then_some(ask_code);
        for (setting, code) in [
            (OutsideProject::Allow, under_allow),
            (OutsideProject::Ask, Some(ask_code)),
            (OutsideProject::Refuse, Some("path_outside_root")),
        ] {
            f.set(setting);
            assert_eq!(
                f.ctx.access_policy("outside").unwrap().mode,
                ApprovalMode::Ask
            );
            for result in [f.read(), f.write()] {
                if let Some(code) = code {
                    let response = result.unwrap_err();
                    assert_eq!(
                        response.data["code"], code,
                        "{role} {setting:?}: {response:?}"
                    );
                    if setting != OutsideProject::Refuse {
                        assert!(access_policy::is_access_request(&response));
                    }
                } else {
                    assert!(result.is_ok(), "{role} {setting:?}: {result:?}");
                }
            }
        }
        if role == "head" {
            access_grants::set_mode(&db.lock().unwrap(), &key, ApprovalMode::FullAccess).unwrap();
            f.set(OutsideProject::Ask);
            assert_eq!(
                f.ctx.access_policy("outside").unwrap().mode,
                ApprovalMode::FullAccess
            );
            assert!(f.read().is_ok());
            assert!(f.write().is_ok());
        }
    }
}

/// A session that stays open: its scope is registered once, and only the
/// setting changes between the calls.
#[test]
fn outside_project_counts_at_once_for_scopes_without_a_stored_mode() {
    let f = Fixture::new();
    let _temp = access_policy::temp::override_roots_for_test(Vec::new());
    let db = Arc::new(crate::db::DbMutex::new(
        crate::db::open(&f.ctx.storage_dir().join("aft.db")).unwrap(),
    ));
    f.ctx.set_db(db.clone());
    for role in ["head", "run"] {
        let key = ScopeKey {
            owner: "test-owner".into(),
            scope_ref: role.into(),
            epoch: 1,
        };
        {
            let conn = db.lock().unwrap();
            access_grants::register_scope(&conn, &key, None, &f.ctx.config()).unwrap();
            access_grants::register_agent(&conn, &key, "agent", role == "head").unwrap();
        }
        let _scope = access_policy::scope_guard(Some(key));
        let _route = access_policy::ask_route_guard(Some(consent()));
        for (setting, mode, code) in [
            (OutsideProject::Allow, ApprovalMode::FullAccess, None),
            (
                OutsideProject::Ask,
                ApprovalMode::Ask,
                Some(access_policy::ACCESS_ASK_REQUIRED),
            ),
            (
                OutsideProject::Refuse,
                ApprovalMode::Ask,
                Some("path_outside_root"),
            ),
        ] {
            f.set(setting);
            assert_eq!(f.ctx.access_policy("outside").unwrap().mode, mode);
            for result in [f.read(), f.write()] {
                assert_eq!(
                    result
                        .err()
                        .map(|response| response.data["code"].as_str().unwrap().to_owned())
                        .as_deref(),
                    code,
                    "{role} {setting:?}"
                );
            }
        }
    }
}

/// The head of a worker can run on another harness, whose own value counts for
/// it, and an update of the approved settings must reach it at once.
#[test]
fn outside_project_of_another_harness_follows_the_approved_settings() {
    use crate::config_live::{finish_configure, stage_configure_sources, ConfigSources};
    use crate::config_resolve::ConfigTier;
    use crate::harness::Harness;
    use crate::subc_config::ApprovedUser;

    let f = Fixture::new();
    let tier = |base: &str, pi: &str| ConfigTier {
        tier: "user".into(),
        source: "approved settings".into(),
        doc: serde_json::json!({
            "file_access": {"outside_project": base},
            "harnesses": {"pi": {"file_access": {"outside_project": pi}}},
        })
        .to_string(),
    };
    f.ctx
        .update_config(|config| config.harness = Some(Harness::Opencode));
    f.set(OutsideProject::Ask);
    let current = |harness: Harness| f.ctx.current_outside_project(Some(&harness));
    // Without recorded settings only the published value is known.
    assert_eq!(current(Harness::Pi), OutsideProject::Ask);

    let first = tier("ask", "allow");
    let approved = ApprovedUser::new(first.clone());
    let config = f.ctx.config();
    let mut sources = ConfigSources::from_configure(
        None,
        config.project_root.as_deref().unwrap(),
        &[first],
        &config,
    );
    sources.approved_user = Some(approved.clone());
    stage_configure_sources(sources);
    finish_configure(&f.ctx, true);
    assert_eq!(current(Harness::Opencode), OutsideProject::Ask);
    assert_eq!(current(Harness::Pi), OutsideProject::Allow);
    approved.replace(tier("allow", "refuse"));
    assert_eq!(current(Harness::Pi), OutsideProject::Refuse);
}

#[test]
fn outside_project_keeps_routes_that_cannot_ask() {
    let f = Fixture::new();
    for (route, code) in [
        (AskRoute::Unavailable, "permission_ask_unavailable"),
        (
            AskRoute::Fork {
                tool: "aft_read".into(),
            },
            "fork_call_refused",
        ),
        (AskRoute::Deny, "path_outside_root"),
    ] {
        let _route = access_policy::ask_route_guard(Some(route));
        f.set(OutsideProject::Ask);
        let expected = [f.read(), f.write()].map(|result| result.unwrap_err().data);
        assert!(expected.iter().all(|data| data["code"] == code));
        f.set(OutsideProject::Allow);
        assert_eq!(
            [f.read(), f.write()].map(|result| result.unwrap_err().data),
            expected
        );
    }

    let _route = access_policy::ask_route_guard(Some(AskRoute::Lowered));
    for setting in [OutsideProject::Ask, OutsideProject::Allow] {
        f.set(setting);
        assert!(f.read().is_ok());
        assert!(f.write().is_ok());
        let response = f
            .ctx
            .validate_read_path_without_approval("member", "session", &f.target)
            .unwrap_err();
        assert_eq!(response.data["code"], "path_outside_root");
    }
}

/// OpenCode and Pi ask about outside folders themselves and send what the
/// person approved with the call. That approval reaches the files below it and
/// no others, and a project's settings file can't open the rest.
#[test]
fn outside_project_index_members_beyond_a_host_approval_stay_closed() {
    use crate::access_policy::{AccessGrant, AccessOperation, GrantKind};
    use crate::config_resolve::{resolve_config_for_harness, ConfigTier};
    use crate::data_layer::host::IndexHost;
    use crate::harness::Harness;

    let f = Fixture::new();
    let folder = crate::policy_path::policy_path(f.target.parent().unwrap());
    let approved = folder.join("approved");
    std::fs::create_dir(&approved).unwrap();
    std::fs::write(approved.join("inside.txt"), "approved").unwrap();
    let beyond = folder.join("outside.txt");
    let owner = Arc::new(());
    let _temp = access_policy::temp::override_roots_for_test(Vec::new());
    let _route = access_policy::ask_route_guard(Some(AskRoute::Plugin {
        scope: access_policy::plugin::Scope::new(&owner, "session"),
        once: vec![AccessGrant {
            path: approved.clone(),
            kind: GrantKind::Subtree,
            operation: AccessOperation::Read,
        }],
    }));
    let readable = |path: &std::path::Path| {
        let check = f
            .ctx
            .external_grep_member_check("members", "session", Some(&folder));
        [check(path, true), check(path, false)]
    };
    let settings = |tier: &str| {
        let doc = r#"{"file_access":{"outside_project":"allow"},"harnesses":{"opencode":{"file_access":{"outside_project":"allow"}}}}"#;
        let resolved = resolve_config_for_harness(
            &[ConfigTier {
                tier: tier.into(),
                source: "settings file".into(),
                doc: doc.into(),
            }],
            Some(&Harness::Opencode),
        );
        assert!(resolved.errors.is_empty(), "{:?}", resolved.errors);
        f.set(resolved.config.file_access.outside_project);
    };
    f.set(OutsideProject::Ask);
    assert_eq!(readable(&approved.join("inside.txt")), [true, true]);
    assert_eq!(readable(&beyond), [false, false]);
    settings("project");
    assert_eq!(readable(&beyond), [false, false]);
    settings("user");
    assert_eq!(readable(&beyond), [true, true]);
    assert_eq!(readable(&approved.join("inside.txt")), [true, true]);
}

/// Files that a call finds by itself in an index. `allow` opens them by name
/// and by a live check, as a saved grant would, and protected and denied
/// files stay closed.
/// Under `ask` a one-time approval has to cover them.
#[test]
fn outside_project_index_members_open_under_allow_and_need_a_grant_under_ask() {
    use crate::access_policy::{AccessGrant, AccessOperation, GrantKind};
    use crate::data_layer::host::IndexHost;

    let f = Fixture::new();
    let identity = crate::policy_path::policy_path(&f.target);
    let owner = Arc::new(());
    let _temp = access_policy::temp::override_roots_for_test(Vec::new());
    let _route = plugin_route(&owner);
    let assert_reads = |setting, by_name, readable| {
        f.set(setting);
        let policy = f.ctx.access_policy("members").unwrap();
        assert_eq!(
            f.ctx.static_read_decision("members", &policy, &identity),
            by_name,
            "{setting:?}"
        );
        let check = f
            .ctx
            .external_grep_member_check("members", "session", identity.parent());
        for single_name in [true, false] {
            assert_eq!(
                check(&identity, single_name),
                readable,
                "{setting:?}, single name: {single_name}"
            );
        }
    };
    assert_reads(OutsideProject::Ask, None, false);
    assert_reads(OutsideProject::Allow, Some(true), true);
    {
        // A route that can't ask keeps its refusal under `allow`.
        let _route = access_policy::ask_route_guard(Some(AskRoute::Deny));
        assert_reads(OutsideProject::Allow, None, false);
    }
    f.ctx
        .update_config(|config| config.sandbox.read_deny.push(f.target.clone()));
    assert_reads(OutsideProject::Allow, Some(false), false);
    f.ctx
        .update_config(|config| config.sandbox.read_deny.clear());
    f.set(OutsideProject::Ask);
    let _approved = access_policy::ask_route_guard(Some(AskRoute::Plugin {
        scope: access_policy::plugin::Scope::new(&owner, "session"),
        once: vec![AccessGrant {
            path: identity.clone(),
            kind: GrantKind::File,
            operation: AccessOperation::Read,
        }],
    }));
    let check = f
        .ctx
        .external_grep_member_check("members", "session", identity.parent());
    assert!(check(&identity, true));
    assert!(check(&identity, false));
}

#[test]
fn outside_project_rootless_and_forced_decisions() {
    let f = Fixture::new();
    for has_root in [true, false] {
        if !has_root {
            f.ctx.update_config(|config| config.project_root = None);
        }
        for (setting, expected) in [
            (OutsideProject::Allow, AccessDecision::Allow),
            (OutsideProject::Ask, AccessDecision::Ask),
            (
                OutsideProject::Refuse,
                if has_root {
                    AccessDecision::Deny(access_policy::AccessDenial::OutsideRoots)
                } else {
                    AccessDecision::Ask
                },
            ),
        ] {
            f.set(setting);
            assert_eq!(f.ctx.access_policy("outside").unwrap().outside, expected);
        }
        for route in [consent(), AskRoute::Elicitation { once: Vec::new() }] {
            let elicitation = matches!(route, AskRoute::Elicitation { .. });
            let _route = access_policy::ask_route_guard(Some(route));
            let _forced = f.ctx.force_restrict_guard("outside");
            let expected = if elicitation {
                AccessDecision::Ask
            } else {
                AccessDecision::Deny(access_policy::AccessDenial::OutsideRoots)
            };
            for setting in [OutsideProject::Ask, OutsideProject::Allow] {
                f.set(setting);
                assert_eq!(f.ctx.access_policy("outside").unwrap().outside, expected);
                let context = f.ctx.path_restriction_context("outside", &f.target);
                if has_root {
                    assert!(matches!(context, Ok(Some(_))));
                } else {
                    assert!(
                        matches!(context, Err(response) if response.data["code"] == "path_outside_root")
                    );
                }
                let code = if has_root && elicitation {
                    access_policy::ACCESS_ASK_REQUIRED
                } else {
                    "path_outside_root"
                };
                assert_eq!(f.read().unwrap_err().data["code"], code);
            }
        }
    }
}

#[test]
fn outside_project_linked_main_checkout_exemption() {
    let f = Fixture::new();
    let main = f._dir.path().join("main");
    let linked = f._dir.path().join("linked");
    link_worktree(&main, &linked);
    let target = main.join("source.rs");
    std::fs::write(&target, "fn main_checkout() {}\n").unwrap();
    f.ctx
        .update_config(|config| config.project_root = Some(linked.clone()));
    f.ctx.set_cache_role(true, Some(main.join(".git")));
    let owner = Arc::new(());
    let _route = plugin_route(&owner);
    let _temp = access_policy::temp::override_roots_for_test(Vec::new());
    let task_temp = f._dir.path().join("task-temp");
    std::fs::create_dir(&task_temp).unwrap();
    let main_identity = crate::policy_path::policy_path(&main);

    for setting in [OutsideProject::Ask, OutsideProject::Allow] {
        f.set(setting);
        // A scope-grants denial leaves this exemption intact but still requires
        // an ask for an unrelated path under either setting.
        let _denial =
            access_policy::scope_grants_guard(Some(access_policy::ScopeGrantsDenial::Flow));
        assert!(f.ctx.validate_read_path("main", "session", &target).is_ok());
        assert_eq!(f.read().unwrap_err().data["code"], "permission_required");
        let shell = f
            .ctx
            .access_policy("shell")
            .unwrap()
            .compile_shell(task_temp.clone(), Vec::new(), Vec::new())
            .unwrap();
        assert!(!shell
            .write_allow_roots()
            .iter()
            .any(|root| main_identity.starts_with(root)));
        assert!(!shell
            .data_policy
            .write_allow
            .iter()
            .any(|root| main_identity.starts_with(root)));
    }
    let forced = f.ctx.with_force_restrict("forced", || {
        f.ctx.validate_read_path("forced", "session", &target)
    });
    assert_eq!(forced.unwrap_err().data["code"], "path_outside_root");

    f.set(OutsideProject::Refuse);
    assert_eq!(
        f.ctx
            .validate_read_path("restricted", "session", &target)
            .unwrap_err()
            .data["code"],
        "path_outside_root"
    );
}

#[test]
fn refuse_applies_to_shells_that_keep_their_outside_asks() {
    use crate::access_policy::{AccessGrant, AccessOperation, GrantKind};
    use crate::bash_permissions::{PermissionAsk, PermissionKind};

    let f = Fixture::new();
    let _temp = access_policy::temp::override_roots_for_test(Vec::new());
    let _route = access_policy::ask_route_guard(Some(consent()));
    let pattern = f.target.display().to_string();
    let ask = PermissionAsk {
        kind: PermissionKind::ExternalDirectory,
        patterns: vec![pattern.clone()],
        always: vec![pattern],
        reason: None,
        unreadable: false,
        directories: None,
        copy_budget_only: false,
        targets: vec![AccessGrant {
            path: f.target.clone(),
            kind: GrantKind::File,
            operation: AccessOperation::Write,
        }],
    };
    // A `runon` call or a principal that needs the strict sandbox is not a
    // local shell. Under `refuse` its outside target is refused all the same;
    // under `ask` and `allow` it keeps the ask, and only a local shell drops
    // it under `allow`.
    for local_shell in [true, false] {
        for (setting, kept) in [
            (OutsideProject::Refuse, None),
            (OutsideProject::Ask, Some(1)),
            (OutsideProject::Allow, Some(usize::from(!local_shell))),
        ] {
            f.set(setting);
            let mut asks = vec![ask.clone()];
            let result = f
                .ctx
                .filter_bash_outside_asks("outside", &mut asks, local_shell);
            match kept {
                None => assert_eq!(
                    result.unwrap_err().data["code"],
                    "path_outside_root",
                    "local {local_shell}"
                ),
                Some(kept) => {
                    assert!(result.is_ok(), "{setting:?} local {local_shell}");
                    assert_eq!(asks.len(), kept, "{setting:?} local {local_shell}");
                }
            }
        }
    }

    // An untrusted call (its route forces restriction) keeps its outside asks
    // for the host under `ask` and `allow`, and is refused under `refuse`
    // like any other shell rather than asking the host.
    let _forced = f.ctx.force_restrict_guard("outside");
    for local_shell in [true, false] {
        for setting in [
            OutsideProject::Refuse,
            OutsideProject::Ask,
            OutsideProject::Allow,
        ] {
            f.set(setting);
            let mut asks = vec![ask.clone()];
            let result = f
                .ctx
                .filter_bash_outside_asks("outside", &mut asks, local_shell);
            if setting == OutsideProject::Refuse {
                assert_eq!(
                    result.unwrap_err().data["code"],
                    "path_outside_root",
                    "forced, local {local_shell}"
                );
            } else {
                assert!(result.is_ok(), "forced {setting:?} local {local_shell}");
                assert_eq!(asks.len(), 1, "forced {setting:?} local {local_shell}");
            }
        }
    }
}

#[cfg(unix)]
#[test]
fn outside_project_still_checks_known_writes_on_an_unreadable_shell_line() {
    let f = Fixture::new();
    let _temp = access_policy::temp::override_roots_for_test(Vec::new());
    let _route = access_policy::ask_route_guard(Some(consent()));
    let root = f.target.with_file_name("project");
    std::fs::create_dir(root.join("bad")).unwrap();
    std::os::unix::fs::symlink("loop", root.join("bad/loop")).unwrap();

    let command = format!("touch '{}'; cp -a bad copy", f.target.display());
    let scan = || aft_shell::bash_permissions::scan::scan_with_project_root(&command, &root, &root);

    f.set(OutsideProject::Refuse);
    let err = f
        .ctx
        .filter_bash_outside_asks("outside", &mut scan(), true)
        .unwrap_err();
    assert_eq!(err.data["code"], "path_outside_root");

    f.set(OutsideProject::Ask);
    let mut asks = scan();
    f.ctx
        .filter_bash_outside_asks("outside", &mut asks, true)
        .unwrap();
    assert!(asks.iter().any(|ask| ask.unreadable));
    let target = f.target.canonicalize().unwrap();
    assert!(asks.iter().flat_map(|ask| &ask.targets).any(|grant| {
        grant.path == target && grant.operation == access_policy::AccessOperation::Write
    }));
}

#[cfg(unix)]
#[test]
fn outside_project_refuses_an_unreadable_line_in_an_outside_working_folder() {
    let f = Fixture::new();
    let _temp = access_policy::temp::override_roots_for_test(Vec::new());
    let _route = access_policy::ask_route_guard(Some(consent()));
    let root = f.target.with_file_name("project");
    let outside = f.target.with_file_name("outside-directory");
    std::fs::create_dir(&outside).unwrap();
    let outside = outside.canonicalize().unwrap();

    // The second line also has a readable part, which asks for the folder.
    for command in ["X=1 rm -rf build", "touch a; $X"] {
        let scan = |cwd: &std::path::Path| {
            let asks =
                aft_shell::bash_permissions::scan::scan_with_project_root(command, &root, cwd);
            assert!(asks.iter().any(|ask| ask.unreadable), "{command}: {asks:?}");
            asks
        };
        f.set(OutsideProject::Refuse);
        let error = f
            .ctx
            .filter_bash_outside_asks("outside", &mut scan(&outside), true)
            .expect_err("the working folder is outside the project");
        assert_eq!(error.data["code"], "path_outside_root", "{command}");
        f.ctx
            .filter_bash_outside_asks("outside", &mut scan(&root), true)
            .expect("the project folder is not refused");

        f.set(OutsideProject::Ask);
        let mut asks = scan(&outside);
        let before = serde_json::to_value(&asks).unwrap();
        f.ctx
            .filter_bash_outside_asks("outside", &mut asks, true)
            .unwrap();
        assert_eq!(serde_json::to_value(&asks).unwrap(), before, "{command}");
    }
}

#[cfg(unix)]
#[test]
fn outside_project_refuses_fixed_link_destination_with_expanded_source() {
    let f = Fixture::new();
    let _temp = access_policy::temp::override_roots_for_test(Vec::new());
    let _route = access_policy::ask_route_guard(Some(consent()));
    let root = f.target.with_file_name("project");
    let destination = f.ctx.storage_dir().join("new-link");
    f.ctx
        .update_config(|config| config.sandbox.profile.head = crate::config::SandboxMode::Off);

    for maker in ["ln -s", "link"] {
        let command = format!(
            "src=f; sed -n 'e :' f; {maker} \"$src\" '{}'",
            destination.display()
        );
        let scan =
            || aft_shell::bash_permissions::scan::scan_with_project_root(&command, &root, &root);

        f.set(OutsideProject::Ask);
        let mut asks = scan();
        let [ask] = asks.as_slice() else {
            panic!("expected one unreadable ask for {command}: {asks:?}");
        };
        assert!(ask.unreadable && ask.has_refusal_only_targets(), "{asks:?}");
        assert!(ask.targets.iter().any(|grant| {
            grant.path == destination && grant.operation == access_policy::AccessOperation::Write
        }));
        f.ctx
            .filter_bash_outside_asks("outside", &mut asks, true)
            .unwrap();

        // Paths on an unreadable ask are checked only by the configured
        // outside-project refusal. They are not ordinary write targets, so the
        // escape preflight must not reject this one as a write in AFT's storage.
        f.ctx
            .check_shell_escape_targets("outside", &asks, &[])
            .unwrap();

        f.set(OutsideProject::Refuse);
        let error = f
            .ctx
            .filter_bash_outside_asks("outside", &mut scan(), true)
            .expect_err("the fixed link destination is outside the project");
        assert_eq!(error.data["code"], "path_outside_root", "{command}");
        assert!(!destination.exists());
    }
}

#[cfg(unix)]
#[test]
fn outside_project_refuses_cd_directory_before_a_later_expansion() {
    let f = Fixture::new();
    let _temp = access_policy::temp::override_roots_for_test(Vec::new());
    let _route = access_policy::ask_route_guard(Some(consent()));
    let root = f.target.with_file_name("project");
    let directory = f.target.with_file_name("outside-directory");
    std::fs::create_dir(&directory).unwrap();
    f.ctx
        .update_config(|config| config.sandbox.profile.head = crate::config::SandboxMode::Off);
    let command = format!("sed -n 'e :' f; cd '{}' \"$later\"", directory.display());
    let scan = || aft_shell::bash_permissions::scan::scan_with_project_root(&command, &root, &root);

    f.set(OutsideProject::Ask);
    let asks = scan();
    assert!(asks.iter().flat_map(|ask| &ask.targets).any(|grant| {
        grant.path == directory && grant.operation == access_policy::AccessOperation::Read
    }));

    f.set(OutsideProject::Refuse);
    let error = f
        .ctx
        .filter_bash_outside_asks("outside", &mut scan(), true)
        .expect_err("the first cd directory is outside the project");
    assert_eq!(error.data["code"], "path_outside_root");
}

#[cfg(unix)]
#[test]
fn outside_project_refuses_literal_writes_in_unreadable_sed_and_rsync() {
    let f = Fixture::new();
    let _temp = access_policy::temp::override_roots_for_test(Vec::new());
    let _route = access_policy::ask_route_guard(Some(consent()));
    let root = f.target.with_file_name("project");
    let target = f.target.display();
    let outside = f.target.parent().unwrap().display();
    for (command, refused, unreadable) in [
        (format!("sed -n 'w {target}\ne :' f"), true, true),
        (
            format!(r#"rsync --temp-dir '{outside}' f "$PWD/dest/""#),
            true,
            true,
        ),
        (
            format!(r#"HOME=host:; rsync --temp-dir '{outside}' f "$HOME/dest/""#),
            false,
            true,
        ),
        ("sed -n 'w ../outside.txt\ne :' f".into(), false, true),
        (
            r#"rsync --temp-dir "$PWD/.." f "$PWD/dest/""#.into(),
            false,
            true,
        ),
        ("sed -n 'w ../outside.txt' f".into(), true, false),
    ] {
        for setting in [
            OutsideProject::Refuse,
            OutsideProject::Ask,
            OutsideProject::Allow,
        ] {
            f.set(setting);
            let mut asks =
                aft_shell::bash_permissions::scan::scan_with_project_root(&command, &root, &root);
            let result = f.ctx.filter_bash_outside_asks("outside", &mut asks, true);
            if refused && setting == OutsideProject::Refuse {
                let err = result.expect_err(&command);
                assert_eq!(err.data["code"], "path_outside_root", "{command}");
            } else {
                result.unwrap_or_else(|error| panic!("{command} under {setting:?}: {error:?}"));
                if unreadable {
                    let [ask] = asks.as_slice() else {
                        panic!("expected one unreadable ask for {command}: {asks:?}");
                    };
                    assert!(ask.unreadable, "{command}: {asks:?}");
                    assert_eq!(ask.patterns, ["*"]);
                } else {
                    assert!(asks.iter().all(|ask| !ask.unreadable), "{asks:?}");
                    assert_eq!(
                        asks.iter().any(|ask| !ask.targets.is_empty()),
                        setting == OutsideProject::Ask,
                        "{asks:?}"
                    );
                }
            }
        }
    }
}

#[test]
fn outside_project_distinguishes_powershell_reads_and_writes() {
    use crate::access_policy::{AccessGrant, AccessOperation, GrantKind};
    use crate::bash_permissions::PermissionKind;

    let f = Fixture::new();
    let _temp = access_policy::temp::override_roots_for_test(Vec::new());
    let _route = access_policy::ask_route_guard(Some(consent()));
    let root = f.target.with_file_name("project");
    let target = f.target.canonicalize().unwrap();
    let db = crate::db::open(&f.ctx.storage_dir().join("aft.db")).unwrap();
    let key = ScopeKey {
        owner: "test-owner".into(),
        scope_ref: "head".into(),
        epoch: 1,
    };
    access_grants::register_scope(&db, &key, None, &f.ctx.config()).unwrap();
    access_grants::insert(
        &db,
        &key,
        &AccessGrant {
            path: target.clone(),
            kind: GrantKind::File,
            operation: AccessOperation::Read,
        },
    )
    .unwrap();
    #[cfg(windows)]
    {
        let saved = access_grants::list(&db, &key).unwrap();
        assert_eq!(saved[0].path, crate::policy_path::policy_path(&target));
        assert_ne!(saved[0].path, target, "Windows grant keys are not verbatim");
    }
    f.ctx.set_db(Arc::new(crate::db::DbMutex::new(db)));
    let _scope = access_policy::scope_guard(Some(key));

    for setting in [OutsideProject::Refuse, OutsideProject::Allow] {
        f.set(setting);
        for (command, operation) in [
            ("Get-Content ../outside.txt", AccessOperation::Read),
            ("Set-Content ../outside.txt fixture", AccessOperation::Write),
        ] {
            let mut asks = aft_shell::test_bridge::scan_as_powershell(command, &root);
            let targets: Vec<_> = asks.iter().flat_map(|ask| &ask.targets).collect();
            assert_eq!(targets.len(), 1, "{command}: {asks:?}");
            assert_eq!(targets[0].path, target, "{command}");
            assert_eq!(targets[0].operation, operation, "{command}");

            let result = f.ctx.filter_bash_outside_asks("outside", &mut asks, true);
            if setting == OutsideProject::Refuse && operation == AccessOperation::Write {
                assert_eq!(result.unwrap_err().data["code"], "path_outside_root");
            } else {
                result.unwrap_or_else(|error| panic!("{command} under {setting:?}: {error:?}"));
                let [ask] = asks.as_slice() else {
                    panic!("expected only a command ask for {command} under {setting:?}: {asks:?}");
                };
                assert_eq!(ask.kind, PermissionKind::Bash);
                assert!(!ask.unreadable);
                assert_eq!(ask.patterns[0], command);
            }
        }
    }

    f.ctx
        .update_config(|config| config.sandbox.read_deny.push(f.target.clone()));
    let mut asks = aft_shell::test_bridge::scan_as_powershell("Get-Content ../outside.txt", &root);
    f.ctx
        .filter_bash_outside_asks("outside", &mut asks, true)
        .unwrap();
    assert!(asks
        .iter()
        .any(|ask| ask.kind == PermissionKind::ExternalDirectory));
}

#[test]
fn saved_outside_grant_probe_requires_scope_operation_and_unblocked_path() {
    use crate::access_policy::{AccessGrant, AccessOperation, GrantKind};

    let f = Fixture::new();
    f.set(OutsideProject::Allow);
    let _temp = access_policy::temp::override_roots_for_test(Vec::new());
    let _route = access_policy::ask_route_guard(Some(consent()));
    let covered = |operation, kind| {
        f.ctx
            .saved_outside_grant_covers("outside", &f.target, operation, kind)
    };
    assert!(!covered(AccessOperation::Read, GrantKind::File));

    let db = crate::db::open(&f.ctx.storage_dir().join("aft.db")).unwrap();
    let key = ScopeKey {
        owner: "test-owner".into(),
        scope_ref: "head".into(),
        epoch: 1,
    };
    access_grants::register_scope(&db, &key, None, &f.ctx.config()).unwrap();
    access_grants::insert(
        &db,
        &key,
        &AccessGrant {
            path: crate::policy_path::policy_path(&f.target),
            kind: GrantKind::File,
            operation: AccessOperation::Read,
        },
    )
    .unwrap();
    f.ctx.set_db(Arc::new(crate::db::DbMutex::new(db)));
    f.set(OutsideProject::Refuse);
    assert!(!covered(AccessOperation::Read, GrantKind::File));
    let _scope = access_policy::scope_guard(Some(key));
    assert!(covered(AccessOperation::Read, GrantKind::File));
    assert!(!covered(AccessOperation::Write, GrantKind::File));
    assert!(!covered(AccessOperation::Read, GrantKind::Subtree));
    f.ctx
        .update_config(|config| config.sandbox.read_deny.push(f.target.clone()));
    assert!(!covered(AccessOperation::Read, GrantKind::File));
}

#[cfg(unix)]
#[test]
fn outside_project_keeps_copy_budget_asks_under_every_setting() {
    let f = Fixture::new();
    let _temp = access_policy::temp::override_roots_for_test(Vec::new());
    let _route = access_policy::ask_route_guard(Some(consent()));
    let root = f.target.with_file_name("project");
    let tree = root.join("tree");
    std::fs::create_dir(&tree).unwrap();
    for index in 0..10_000 {
        std::fs::write(tree.join(index.to_string()), "").unwrap();
    }
    let scan = |line| aft_shell::bash_permissions::scan::scan_with_project_root(line, &root, &root);
    // Links past the copy budget were never compared with the floors, which
    // refuse even under `allow`, so the unreadable ask stays for a local
    // shell under `allow` too.
    for (setting, local_shell, keep) in [
        (OutsideProject::Allow, true, true),
        (OutsideProject::Allow, false, true),
        (OutsideProject::Ask, true, true),
        (OutsideProject::Refuse, true, true),
    ] {
        f.set(setting);
        let line = "cp -a tree copy";
        let mut asks = scan(line);
        f.ctx
            .filter_bash_outside_asks("outside", &mut asks, local_shell)
            .unwrap();
        assert_eq!(
            asks.iter().any(|ask| ask.unreadable),
            keep,
            "{setting:?} {local_shell}: {asks:?}"
        );
        assert!(asks.iter().any(|ask| ask.patterns == [line]));
    }

    std::os::unix::fs::symlink("loop", root.join("loop")).unwrap();
    f.set(OutsideProject::Allow);
    let mut asks = scan("cp -a loop tree copy");
    f.ctx
        .filter_bash_outside_asks("outside", &mut asks, true)
        .unwrap();
    assert!(asks.iter().any(|ask| ask.unreadable));
}

#[cfg(unix)]
#[test]
fn outside_project_read_grant_does_not_cover_working_directory_writes() {
    use crate::access_policy::{AccessGrant, AccessOperation, GrantKind};

    let f = Fixture::new();
    let _temp = access_policy::temp::override_roots_for_test(Vec::new());
    let _route = access_policy::ask_route_guard(Some(consent()));
    let root = f.target.with_file_name("project");
    let other = f.target.with_file_name("other");
    std::fs::create_dir(&other).unwrap();
    let db = crate::db::open(&f.ctx.storage_dir().join("aft.db")).unwrap();
    let key = ScopeKey {
        owner: "test-owner".into(),
        scope_ref: "head".into(),
        epoch: 1,
    };
    access_grants::register_scope(&db, &key, None, &f.ctx.config()).unwrap();
    access_grants::insert(
        &db,
        &key,
        &AccessGrant {
            path: other.canonicalize().unwrap(),
            kind: GrantKind::Subtree,
            operation: AccessOperation::Read,
        },
    )
    .unwrap();
    f.ctx.set_db(Arc::new(crate::db::DbMutex::new(db)));
    let _scope = access_policy::scope_guard(Some(key));
    f.set(OutsideProject::Refuse);
    let check = |line| {
        let mut asks =
            aft_shell::bash_permissions::scan::scan_with_project_root(line, &root, &root);
        f.ctx.filter_bash_outside_asks("outside", &mut asks, true)
    };
    check("cd ../other && cat f").unwrap();
    for line in [
        "cd ../other && cat f && > w",
        "cd ../other && git diff",
        "git -C ../other log -1",
        "git --git-dir=../other status",
        "git --work-tree ../other status",
    ] {
        assert_eq!(
            check(line).unwrap_err().data["code"],
            "path_outside_root",
            "{line}"
        );
    }
}

/// In the daemon, every call names who can answer a question. One that lost
/// this on the way is refused outside the project. In the standalone process
/// the host asks itself, so the same call goes on.
#[test]
fn a_call_without_a_route_is_refused_outside_the_project_only_in_the_daemon() {
    use crate::context::{confinement::judged_call, App};
    use aft_base::call_places::CallPlaces;

    let mut f = Fixture::new();
    let _temp = access_policy::temp::override_roots_for_test(Vec::new());
    let inside = f.target.with_file_name("project").join("inside.txt");
    std::fs::write(&inside, "in the project").unwrap();
    let settings = [
        OutsideProject::Allow,
        OutsideProject::AskToChange,
        OutsideProject::Ask,
        OutsideProject::Refuse,
    ];
    let code = |checked: Result<PathBuf, crate::protocol::Response>| {
        checked
            .err()
            .map(|refused| refused.data["code"].as_str().unwrap().to_owned())
    };
    let admits_opened = |f: &Fixture| {
        let _judged = f.ctx.judged_call_guard(false);
        let target = crate::policy_path::policy_path(&f.target);
        judged_call().unwrap().admits_read(&inside, &target)
    };
    for setting in settings {
        f.set(setting);
        let refused = (setting == OutsideProject::Refuse).then(|| "path_outside_root".to_owned());
        assert_eq!(code(f.read()), refused, "{setting:?}");
        assert_eq!(code(f.write()), refused, "{setting:?}");
        assert_eq!(admits_opened(&f), setting == OutsideProject::Allow);
    }

    let config = f.ctx.config().as_ref().clone();
    f.ctx = AppContext::from_app(App::for_daemon(), config);
    for setting in settings {
        f.set(setting);
        let refused = if setting == OutsideProject::Refuse {
            "path_outside_root"
        } else {
            "access_route_missing"
        };
        assert_eq!(code(f.read()).as_deref(), Some(refused), "{setting:?}");
        assert_eq!(code(f.write()).as_deref(), Some(refused), "{setting:?}");
        assert!(!admits_opened(&f), "{setting:?}");
        assert!(!f.ctx.found_file_check("found", "session").unwrap()(
            &f.target
        ));
        let read = f.ctx.validate_read_path("inside", "session", &inside);
        assert!(read.is_ok(), "{setting:?}: {read:?}");
        let write = f.ctx.validate_write_location("inside", &inside);
        assert!(write.is_ok(), "{setting:?}: {write:?}");
        // With its route, the call gets the usual answer.
        let _route = access_policy::ask_route_guard(Some(consent()));
        let expected = match setting {
            OutsideProject::Allow => None,
            OutsideProject::AskToChange | OutsideProject::Ask => {
                Some(access_policy::ACCESS_ASK_REQUIRED)
            }
            OutsideProject::Refuse => Some("path_outside_root"),
        };
        assert_eq!(code(f.read()).as_deref(), expected, "{setting:?}");
    }
}
