use crate::prelude::*;
use aft_base::config::OutsideProject;
use aft_engine::access_policy::{AccessDecision, AccessDenial};
use aft_engine::db::access_grants::ScopeKey;
use aft_subc::testing::access_grants::*;

fn operation(
    body: Value,
    op: &str,
    identity: &RouteIdentity,
    ctx: &AppContext,
) -> Result<Value, subc_protocol::ErrorBody> {
    access_grants::operation(body, op, identity, ctx, |scope, path| {
        let db = ctx.db().unwrap();
        assert!(
            db.try_lock().is_ok(),
            "revoke must release aft.db before stopping tasks"
        );
        permissions::stop_folder_tasks_in(std::slice::from_ref(ctx.bash_background()), scope, path);
    })
}

#[cfg(unix)]
#[path = "access_grants_restore_tests.rs"]
mod slow_restore;

#[cfg(unix)]
#[path = "found_file_tests.rs"]
mod found_file;
#[path = "handed_over_tests.rs"]
mod handed_over;
#[path = "outside_setting_tests.rs"]
mod outside_setting;
#[cfg(unix)]
#[path = "replaced_file_tests.rs"]
mod replaced_file;
#[cfg(unix)]
#[path = "replaced_folder_tests.rs"]
mod replaced_folder;
#[path = "spelled_paths_tests.rs"]
mod spelled_paths;

fn identity(root: &Path, name: &str, kind: &str, parent: Option<&str>) -> RouteIdentity {
    let stamp = serde_json::from_value(json!({"owner":{"kind":"reserved","module_id":"prefrontal"},"ref":name,"scope_epoch":7,"kind":kind,"parent":parent.map(|name|json!({"owner":{"kind":"reserved","module_id":"prefrontal"},"ref":name,"scope_epoch":7})),"owner_authorized":true,"attributes":{"agent_id":match kind {"head"=>Some(name),"ephemeral" if parent.is_none()=>Some("head"),_=>None}}})).unwrap();
    RouteIdentity::new(Arc::new(RouteIdentityData {
        output_scope: Default::default(),
        root: ProjectRootId::from_path(root).unwrap(),
        project_root: root.into(),
        harness: "runner".into(),
        session: name.into(),
        role: tool_provider::RouteRole::ToolProviderV1,
        trust: BindTrust::FirstParty,
        spawn_principal: AuthenticatedPrincipal::RouteBind {
            trust: aft_engine::sandbox_spawn::PrincipalTrust::FirstParty,
            route_channel: 41,
            route_epoch: 1,
            project_root: root.into(),
            harness: "runner".into(),
            session_id: name.into(),
            principal_id: Some("reserved:broca".into()),
        },
        consumer_elicitation_capable: false,
        held_reply: false,
        held_update: false,
        call_keepalive: false,
        call_yield: false,
        held_release: false,
        tool_result_body: false,
        disabled_tools: Arc::new(vec![]),
        scope: Some(stamp),
        call_mode: subc_protocol::call_mode::CallMode::Classic,
        run_scope: OnceLock::new(),
        made_tool_call: AtomicBool::new(false),
        run_owner: None,
    }))
}
fn context(root: &Path, storage: &Path) -> AppContext {
    let mut config = aft_base::config::Config::default();
    config.project_root = Some(root.into());
    config.storage_dir = Some(storage.into());
    let ctx = aft_tools::tools_test_support::daemon_test_context(
        Box::new(aft_engine::parser::TreeSitterProvider::new()),
        config,
    );
    ctx.set_db(Arc::new(aft_engine::db::DbMutex::new(
        aft_engine::db::open(&storage.join("aft.db")).unwrap(),
    )));
    ctx
}

#[test]
fn shared_rust_analyzer_policy_uses_scope_not_catalog() {
    use aft_engine::lsp::manager::RustAnalyzerSession;
    use tool_provider::CallerRole;

    let root = tempfile::tempdir().unwrap();
    let worker = identity(root.path(), "worker", "worker", Some("head"));
    let mut head = identity(root.path(), "head", "head", None);
    for role in [CallerRole::Head, CallerRole::Worker, CallerRole::Reader] {
        assert_eq!(
            rust_analyzer_session(&worker, role, false),
            Some(RustAnalyzerSession::Worker)
        );
        assert_eq!(
            rust_analyzer_session(&head, role, false),
            Some(RustAnalyzerSession::Head)
        );
    }
    Arc::get_mut(&mut head.0)
        .unwrap()
        .scope
        .as_mut()
        .unwrap()
        .owner_authorized = false;
    assert_eq!(rust_analyzer_session(&head, CallerRole::Head, false), None);
}

#[test]
fn prefrontal_access_scope_admission_preserves_authorization_and_kind() {
    let dir = tempfile::tempdir().unwrap();
    for module in ["prefrontal", "prefrontal-core", "other"] {
        let mut route = identity(dir.path(), "head", "head", None);
        let stamp = Arc::get_mut(&mut route.0).unwrap().scope.as_mut().unwrap();
        stamp.owner = Principal::Reserved {
            module_id: module.into(),
        };
        assert_eq!(alfonso(stamp), module == "prefrontal");
        stamp.owner_authorized = false;
        assert!(!alfonso(stamp));
    }
}

#[test]
fn prefrontal_parent_grant_keys_use_the_exact_wire_owner() {
    let dir = tempfile::tempdir().unwrap();
    let mut route = identity(dir.path(), "run", "ephemeral", Some("head"));
    let stamp = Arc::get_mut(&mut route.0).unwrap().scope.as_mut().unwrap();
    let wire = serde_json::to_string(stamp).unwrap();
    assert_eq!(
        aft_subc::testing::tool_provider::ledger_scope(stamp).owner,
        "reserved:prefrontal"
    );
    assert_eq!(
        ScopeKey::from_stamp(stamp).owner,
        r#"{"kind":"reserved","module_id":"prefrontal"}"#
    );
    assert_eq!(
        head_scope(&route).unwrap().owner,
        r#"{"kind":"reserved","module_id":"prefrontal"}"#
    );
    assert_eq!(
        policy_scope_key(&route).owner,
        head_scope(&route).unwrap().owner
    );
    let ctx = context(dir.path(), &dir.path().join("store"));
    register(&route, &ctx).unwrap();
    let db = ctx.db().unwrap();
    let conn = db.lock().unwrap();
    assert_eq!(
        store::parent(&conn, &scope_key(&route)).unwrap(),
        head_scope(&route)
    );
    assert_eq!(
        serde_json::to_string(route.scope.as_ref().unwrap()).unwrap(),
        wire
    );
}
fn default_fixture() -> (tempfile::TempDir, AppContext, RouteIdentity, RouteIdentity) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("head");
    let work = dir.path().join("worker");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&work).unwrap();
    // Resolve macOS's /var -> /private/var alias, but remove Windows's verbatim
    // `\\?\` prefix: launch params are plain paths, where `?` denotes a glob.
    let root = policy_path(&root);
    let work = policy_path(&work);
    let ctx = context(&root, &dir.path().join("store"));
    let head = identity(&root, "head", "head", None);
    let worker = identity(&work, "worker", "worker", Some("head"));
    register(&head, &ctx).unwrap();
    register(&worker, &ctx).unwrap();
    (dir, ctx, head, worker)
}
/// A head without a stored mode whose person allows access outside the project.
fn allow_fixture() -> (tempfile::TempDir, AppContext, RouteIdentity, RouteIdentity) {
    let result = default_fixture();
    set_outside(&result.1, OutsideProject::Allow);
    result
}
fn set_outside(ctx: &AppContext, setting: OutsideProject) {
    ctx.update_config(|config| config.file_access.outside_project = setting);
}
fn fixture() -> (tempfile::TempDir, AppContext, RouteIdentity, RouteIdentity) {
    let result = default_fixture();
    remote_policy::catalog(
        json!({"preset":"head","params":{"mode":"ask"}}),
        &result.2,
        &result.1,
    )
    .unwrap();
    result
}

#[cfg(unix)]
#[test]
fn grants_revoke_by_listed_path_does_not_follow_a_changed_identity() {
    let (dir, ctx, head, _) = fixture();
    let original = dir.path().join("original");
    let moved = dir.path().join("moved");
    std::fs::create_dir(&original).unwrap();
    let db = ctx.db().unwrap();
    store::insert(
        &db.lock().unwrap(),
        &scope_key(&head),
        &AccessGrant {
            path: original.clone(),
            kind: GrantKind::Subtree,
            operation: AccessOperation::Read,
        },
    )
    .unwrap();
    let list = operation(json!({}), "grants.list", &head, &ctx).unwrap();
    let listed = list["grants"][0]["path"].as_str().unwrap();
    std::fs::rename(&original, &moved).unwrap();
    std::os::unix::fs::symlink(&moved, &original).unwrap();
    assert_ne!(policy_path(Path::new(listed)), Path::new(listed));

    let revoke = operation(json!({"path": listed}), "grants.revoke", &head, &ctx).unwrap();
    assert_eq!(
        revoke,
        json!({"scope":"head", "scope_epoch":7, "path":listed, "revoked":1})
    );
    assert!(store::list(&db.lock().unwrap(), &scope_key(&head))
        .unwrap()
        .is_empty());
}

#[cfg(unix)]
#[test]
fn grants_revoke_resolves_an_alias_with_database_unlocked() {
    use aft_base::policy_path::path_probe;
    let (dir, ctx, head, _) = fixture();
    let target = policy_path(&dir.path().join("target"));
    let alias = dir.path().join("alias");
    std::fs::create_dir(&target).unwrap();
    std::os::unix::fs::symlink(&target, &alias).unwrap();
    let db = ctx.db().unwrap();
    store::insert(
        &db.lock().unwrap(),
        &scope_key(&head),
        &AccessGrant {
            path: target.clone(),
            kind: GrantKind::Subtree,
            operation: AccessOperation::Read,
        },
    )
    .unwrap();
    let probes = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let revoke = path_probe::capture(
        {
            let (db, probes, alias) = (db.clone(), probes.clone(), alias.clone());
            move |kind, path| {
                if path == alias {
                    probes.borrow_mut().push((kind, db.try_lock().is_ok()));
                }
            }
        },
        || operation(json!({"path":alias}), "grants.revoke", &head, &ctx).unwrap(),
    );
    assert_eq!(revoke["revoked"], 1);
    assert_eq!(revoke["path"], json!(target));
    assert_eq!(*probes.borrow(), [(path_probe::Kind::Resolve, true)]);
}

#[cfg(unix)]
#[test]
fn grants_revoke_by_path_stops_only_shells_using_the_saved_grant() {
    revoke_stops_only_shells_using_saved_grant(GrantKind::Subtree, |ctx, head, granted| {
        assert_eq!(
            operation(json!({"path":granted}), "grants.revoke", head, ctx).unwrap(),
            json!({"scope":"head", "scope_epoch":7, "path":granted, "revoked":1})
        );
    });
}

#[cfg(unix)]
#[test]
fn grant_revoke_bus_and_direct_stop_the_same_folder_and_file_shells() {
    use aft_engine::{db::access_grant_rows, late_result_bus::grant_revokes::Outcome};
    for kind in [GrantKind::Subtree, GrantKind::File] {
        for bus in [true, false] {
            revoke_stops_only_shells_using_saved_grant(kind, |ctx, _, _| {
                let db = ctx.db().unwrap();
                let row = access_grant_rows::live_rows(&db.lock().unwrap())
                    .unwrap()
                    .pop()
                    .unwrap();
                let stop = |grant: permissions::RevokedGrant<'_>| {
                    let permissions::RevokedGrant::Local(row) = grant else {
                        panic!("expected a local grant")
                    };
                    permissions::stop_folder_tasks_in(
                        std::slice::from_ref(ctx.bash_background()),
                        &row.scope,
                        &row.path,
                    )
                };
                if bus {
                    assert_eq!(
                        permissions::apply_revoke(
                            &db,
                            &row.grant_id,
                            Some(row.granted_at_ms),
                            stop
                        )
                        .unwrap(),
                        (Outcome::Revoked, 1)
                    );
                } else {
                    let request = permissions::admit_from_cingulate(
                        &json!({"method":"permissions.revoke", "params":{"id":row.grant_id}}),
                    )
                    .unwrap();
                    assert_eq!(
                        permissions::answer(Some(&db), &request, stop).unwrap(),
                        json!({"outcome":"revoked", "stopping":true})
                    );
                }
            });
        }
    }
}

#[cfg(unix)]
fn revoke_stops_only_shells_using_saved_grant(
    kind: GrantKind,
    revoke: impl FnOnce(&AppContext, &RouteIdentity, &Path),
) {
    use aft_engine::bash_background::{
        registry::folder_grants::FOLDER_ACCESS_REVOKED_REASON, BgTaskStatus,
    };
    use aft_engine::sandbox_spawn::SpawnPlan;
    use aft_engine::test_bridge::bash_remote::SpawnPlanTestExt as _;
    let (dir, ctx, head, _) = fixture();
    ctx.update_config(|config| {
        config.experimental_bash_background = true;
        config.sandbox.profile.head = aft_base::config::SandboxMode::Off;
    });
    let key = scope_key(&head);
    let granted = policy_path(&dir.path().join("shared"));
    match kind {
        GrantKind::Subtree => std::fs::create_dir(&granted).unwrap(),
        GrantKind::File => std::fs::write(&granted, "file").unwrap(),
    }
    let db = ctx.db().unwrap();
    store::insert(
        &db.lock().unwrap(),
        &key,
        &AccessGrant {
            path: granted.clone(),
            kind,
            operation: AccessOperation::Read,
        },
    )
    .unwrap();

    // Use a stand-in launcher so this test checks the production grant capture
    // and process stop without requiring a host sandbox backend.
    aft_base::executable_cache::write_executable_with_mode(
        &head.project_root.join("sandbox-launch"),
        b"while [ \"$#\" -gt 0 ]; do\n  if [ \"$1\" = -- ]; then\n    shift\n    exec \"$@\"\n  fi\n  shift\ndone\nexit 78\n",
        0o700,
    ).unwrap();
    let mut profile = aft_db::sandbox_profile::SandboxProfile::build(
        vec![head.project_root.clone()],
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        dir.path().to_path_buf(),
    )
    .unwrap();
    // A start records its grants from the policy its profile was built from.
    profile.saved_grants = vec![AccessGrant {
        path: granted.clone(),
        kind,
        operation: AccessOperation::Read,
    }];
    let spawn = |profile| {
        let plan = SpawnPlan::launcher_for_test(profile, "/bin/sh".into());
        let _scope = aft_engine::access_policy::scope_guard(Some(key.clone()));
        let response = aft_engine::test_bridge::bash_remote::with_spawn_plan_for_test(plan, || {
            aft_engine::test_bridge::bash_remote::bash_background::spawn(
                "path-revoke",
                &head.session,
                "sleep 30",
                aft_engine::bash_background::BashShell::Bash,
                aft_engine::test_bridge::bash_remote::resolve_posix_shell(),
                Some(head.project_root.clone()),
                None,
                aft_engine::bash_background::HardKill::After(Duration::from_secs(60)),
                &ctx,
                true,
                false,
                false,
                false,
                24,
                80,
                Vec::new(),
                false,
                None,
                None,
            )
        });
        assert!(response.success, "{:?}", response.data);
        response.data["task_id"].as_str().unwrap().to_owned()
    };
    let kept = spawn(profile.clone());
    profile.data_policy.read_allow.push(granted.clone());
    let held = spawn(profile);
    let registry = ctx.bash_background();
    assert_eq!(
        registry
            .folder_grant_tasks(&key, &granted)
            .iter()
            .map(|task| &task.task_id)
            .collect::<Vec<_>>(),
        [&held]
    );

    revoke(&ctx, &head, &granted);
    let status = |id| {
        registry
            .status(id, &head.session, None, None, 0)
            .unwrap()
            .info
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    let stopped = loop {
        let result = status(&held);
        if result.status.is_terminal() || std::time::Instant::now() >= deadline {
            break result;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let kept_running = !status(&kept).status.is_terminal();
    let _ = registry.kill(&kept, &head.session);
    if !stopped.status.is_terminal() {
        let _ = registry.kill(&held, &head.session);
    }
    assert_eq!(stopped.status, BgTaskStatus::Killed);
    assert_eq!(
        stopped.status_reason.as_deref(),
        Some(FOLDER_ACCESS_REVOKED_REASON)
    );
    assert!(
        kept_running,
        "the shell that never used the grant must keep running"
    );
}

#[test]
fn grants_answer_source_does_not_change_head_authority() {
    use aft_engine::access_policy::HeadPolicy;
    use aft_engine::db::access_grant_rows::GrantSource;
    let (dir, ctx, head, worker) = fixture();
    let db = ctx.db().unwrap();
    let conn = db.lock().unwrap();
    let inside = AccessGrant {
        path: head.project_root.clone(),
        kind: GrantKind::Subtree,
        operation: AccessOperation::Write,
    };
    let policy = policy_for_scope(&conn, &scope_key(&head), &ctx)
        .unwrap()
        .unwrap();
    assert_eq!(policy.head_policy(&inside), HeadPolicy::Allow);
    assert_eq!(
        answer_source(
            &conn,
            &worker,
            false,
            head_default_allows(Some(&policy), &inside),
            &inside
        )
        .unwrap(),
        Some(GrantSource::HeadPolicy)
    );
    assert_eq!(policy.head_policy(&inside), HeadPolicy::Allow);
    let outside = dir.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    let grant = AccessGrant {
        path: policy_path(&outside),
        kind: GrantKind::Subtree,
        operation: AccessOperation::Write,
    };
    for source in [Some(GrantSource::Person), None] {
        store::revoke(&conn, &scope_key(&head), &grant.path).unwrap();
        store::insert_with_source(&conn, &scope_key(&head), &grant, Some("acc_head"), source)
            .unwrap();
        let policy = policy_for_scope(&conn, &scope_key(&head), &ctx)
            .unwrap()
            .unwrap();
        assert_eq!(policy.head_policy(&grant), HeadPolicy::Allow);
        assert_eq!(
            answer_source(
                &conn,
                &worker,
                false,
                head_default_allows(Some(&policy), &grant),
                &grant
            )
            .unwrap(),
            Some(source.map_or(GrantSource::Unknown, |_| GrantSource::HeadGrant))
        );
        assert_eq!(
            policy.head_policy(&grant),
            HeadPolicy::Allow,
            "classification cannot mutate the approval policy"
        );
    }
    assert_eq!(
        answer_source(&conn, &worker, true, false, &grant).unwrap(),
        Some(GrantSource::Person)
    );
}
fn assert_launch_sources_in_permissions(restore: bool) {
    use aft_engine::db::access_grant_rows::GrantSource;
    let (dir, ctx, head, worker) = fixture();
    let cases = [
        (head.project_root.join("shared"), "head_policy"),
        (policy_path(&dir.path().join("person")), "head_grant"),
        (policy_path(&dir.path().join("legacy")), "unknown"),
    ];
    for (parent, _) in &cases {
        std::fs::create_dir_all(parent.join("child")).unwrap();
    }
    {
        let db = ctx.db().unwrap();
        let conn = db.lock().unwrap();
        for ((parent, _), source) in cases[1..].iter().zip([Some(GrantSource::Person), None]) {
            store::insert_with_source(
                &conn,
                &scope_key(&head),
                &AccessGrant {
                    path: parent.clone(),
                    kind: GrantKind::Subtree,
                    operation: AccessOperation::Write,
                },
                Some("acc_head"),
                source,
            )
            .unwrap();
        }
    }
    let inputs = Value::Array(
        cases
            .iter()
            .map(|(parent, _)| json!({"path": parent.join("child"), "mode": "write"}))
            .collect(),
    );
    remote_policy::catalog(catalog_request(inputs), &worker, &ctx).unwrap();
    let holder = if restore {
        let revived = at_epoch(&worker, worker.scope.as_ref().unwrap().scope_epoch + 1);
        assert_eq!(
            restore_launch(&revived, &ctx, "worker").unwrap(),
            store::LaunchRestore::Materialized
        );
        revived
    } else {
        worker
    };
    let db = ctx.db().unwrap();
    let conn = db.lock().unwrap();
    let key = scope_key(&holder);
    assert_eq!(store::list(&conn, &key).unwrap().len(), cases.len());
    let reply = aft_subc::testing::permissions::list(&conn, None, &[]).unwrap();
    let rows = reply["grants"].as_array().unwrap();
    for (parent, expected_source) in cases {
        let (id, card): (String, Option<String>) = conn
            .query_row(
                "SELECT grant_id,card_ref FROM access_grants WHERE owner=?1 AND scope_ref=?2 AND epoch=?3 AND path=?4",
                rusqlite::params![
                    key.owner,
                    key.scope_ref,
                    key.epoch.to_string(),
                    parent.join("child").to_string_lossy(),
                ],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        let row = rows.iter().find(|row| row["id"] == id).unwrap();
        assert_eq!(row["source"], expected_source, "{row}");
        assert!(row["granted_at_ms"].is_u64(), "{row}");
        assert!(row.get("granted_at_bound").is_none(), "{row}");
        assert!(row.get("card_ref").is_none(), "{row}");
        assert_eq!(card, None);
    }
}

#[test]
fn grants_catalog_launch_sources_reach_permissions() {
    assert_launch_sources_in_permissions(false);
}

#[test]
fn grants_revived_launch_sources_reach_permissions() {
    assert_launch_sources_in_permissions(true);
}

fn catalog_request(raw: Value) -> Value {
    json!({"preset":"worker","params":{"allow_paths":raw}})
}

fn with_carrier(route: &RouteIdentity, principal: &str) -> RouteIdentity {
    let mut data = copied_identity(route);
    if let AuthenticatedPrincipal::RouteBind { principal_id, .. } = &mut data.spawn_principal {
        *principal_id = Some(principal.into());
    }
    RouteIdentity::new(Arc::new(data))
}

fn assert_saved_scope_grants(
    ctx: &AppContext,
    route: &RouteIdentity,
    outside: &Path,
    denial: Option<aft_engine::access_policy::ScopeGrantsDenial>,
) {
    let _storage = aft_engine::test_bridge::test_env::without_storage_override();
    let raw_outside = outside.to_owned();
    let outside = policy_path(outside);
    ctx.update_config(|config| {
        config.project_root = Some(route.project_root.clone());
        config.file_access.outside_project = aft_base::config::OutsideProject::Refuse;
    });
    for operation in [AccessOperation::Read, AccessOperation::Write] {
        store::insert(
            &ctx.db().unwrap().lock().unwrap(),
            &policy_scope_key(route),
            &AccessGrant {
                path: outside.clone(),
                kind: GrantKind::File,
                operation,
            },
        )
        .unwrap();
    }
    assert_eq!(scope_grants_denial(route), denial);
    let _io = crate::fixture_io::enter();
    call_policy::with_tool_call_policy(
        ctx,
        route,
        "saved-grant-carrier",
        ask_route(route),
        BindTrust::Untrusted,
        "read",
        json!({}),
        |_| {
            assert_eq!(
                ctx.validate_read_path("saved-grant-carrier", &route.session, &raw_outside)
                    .is_ok(),
                denial.is_none(),
                "production validation must resolve the caller's path spelling"
            );
            ctx.with_read_policy_snapshot("saved-grant-carrier", || {
                let policy = ctx.access_policy("saved-grant-carrier").unwrap();
                assert_eq!(policy.scope_grants_denial, denial);
                {
                    let _nested = aft_engine::access_policy::scope_grants_guard(Some(
                        aft_engine::access_policy::ScopeGrantsDenial::NotSessionHost,
                    ));
                    let captured = ctx.access_policy("saved-grant-carrier").unwrap();
                    assert!(
                        captured.grants.is_empty(),
                        "must not reuse a host's cached grants"
                    );
                }
                if denial.is_some() {
                    assert!(policy.grants.is_empty());
                }
                let expected = denial.map_or(AccessDecision::Allow, |reason| {
                    AccessDecision::Deny(AccessDenial::ScopeGrants(reason))
                });
                for operation in [AccessOperation::Read, AccessOperation::Write] {
                    assert_eq!(policy.decide(operation, &outside, false), expected);
                    assert_eq!(
                        policy.decide(operation, &route.project_root.join("local.txt"), false),
                        AccessDecision::Allow
                    );
                }
                let outside = outside.to_owned();
                assert_eq!(
                    std::thread::spawn(move || policy.decide(
                        AccessOperation::Read,
                        &outside,
                        false
                    ))
                    .join()
                    .unwrap(),
                    expected
                );
            });
        },
        |result| result.unwrap(),
    );
}

#[test]
fn saved_scope_grants_direct_broca_and_runner_hosts_keep_grants() {
    let (dir, ctx, head, worker) = fixture();
    let outside = dir.path().join("outside.txt");
    std::fs::write(&outside, "saved authority").unwrap();
    for principal in [
        "direct",
        "reserved:broca",
        "reserved:thalamus-harness",
        "reserved:thalamus-pi",
    ] {
        for route in [&head, &worker] {
            assert_saved_scope_grants(&ctx, &with_carrier(route, principal), &outside, None);
        }
    }
}

fn basal_session_run(parent: &RouteIdentity, worker: bool) -> RouteIdentity {
    let mut run = copied_identity(parent);
    let stamp = run.scope.as_mut().unwrap();
    stamp.kind = subc_protocol::scope::ScopeKind::Ephemeral;
    stamp.parent = Some(
        serde_json::from_value(json!({
            "owner": stamp.owner, "ref": stamp.scope_ref, "scope_epoch": stamp.scope_epoch,
        }))
        .unwrap(),
    );
    let run_id = if worker { "worker-run" } else { "head-run" };
    stamp.scope_ref = format!("codemode/{run_id}");
    stamp.attributes.run_id = Some(run_id.into());
    stamp.attributes.agent_id = (!worker).then(|| "head".into());
    stamp.attributes.on_behalf_of_agent = worker.then(|| "head".into());
    run.run_owner = Some(Arc::new(codemode::RunOwner {
        kind: if worker {
            codemode::RunKind::Worker {
                on_behalf_of_agent: "head".into(),
            }
        } else {
            codemode::RunKind::Agent {
                agent_id: "head".into(),
            }
        },
        run_id: run_id.into(),
        task_identity: None,
        owner_route: parent.clone(),
        owner_route_channel: Some(route_key(41, 1)),
        run_route: route_key(42, 1),
        run_principal: with_carrier(parent, "reserved:basal")
            .spawn_principal
            .clone(),
    }));
    RouteIdentity::new(Arc::new(run))
}

#[test]
fn linked_worktree_reads_follow_only_the_authenticated_heads_repository() {
    use aft_engine::access_policy::ApprovalMode;
    use std::fs;

    let _storage = aft_engine::test_bridge::test_env::without_storage_override();
    let dir = tempfile::tempdir().unwrap();
    let base = policy_path(dir.path());
    let main = base.join("main");
    let linked = base.join("linked");
    let other = linked.join("other-repo");
    let malformed = linked.join("malformed");
    let impostor = base.join("impostor");
    for folder in [&main, &impostor] {
        fs::create_dir(folder).unwrap();
    }
    let git = |dir: &Path, args: &[&str]| {
        let output = crate::git_test_support::git_command()
            .args([
                "-c",
                "user.name=AFT test",
                "-c",
                "user.email=test@example.invalid",
            ])
            .args(args)
            .current_dir(dir)
            .output()
            .expect("git runs");
        assert!(output.status.success(), "git {args:?}: {output:?}");
    };
    git(&main, &["init", "-q"]);
    fs::write(main.join("file.txt"), "inside both checkouts").unwrap();
    git(&main, &["add", "file.txt"]);
    git(&main, &["commit", "-qm", "fixture"]);
    git(&main, &["worktree", "add", "-q", "--detach", "../linked"]);
    for folder in [&other, &malformed] {
        fs::create_dir(folder).unwrap();
    }
    git(&other, &["init", "-q"]);
    fs::write(malformed.join(".git"), "not a gitdir pointer\n").unwrap();
    fs::write(impostor.join(".git"), "gitdir: ../main/.git\n").unwrap();
    for folder in [&other, &malformed, &impostor] {
        fs::write(folder.join("file.txt"), "outside").unwrap();
    }

    let ctx = context(&main, &base.join("store"));
    let head = identity(&main, "head", "head", None);
    let reverse = identity(&linked, "reverse", "head", None);
    let unstored = identity(&main, "unstored", "head", None);
    let worker = identity(&main, "worker", "worker", Some("head"));
    for route in [&head, &reverse, &unstored, &worker] {
        register(route, &ctx).unwrap();
    }
    let db = ctx.db().unwrap();
    for route in [&head, &reverse] {
        store::set_mode(&db.lock().unwrap(), &scope_key(route), ApprovalMode::Ask).unwrap();
    }
    let protected = linked.join("protected.txt");
    let connection = linked.join("connection.json");
    for path in [&protected, &connection] {
        fs::write(path, "not readable").unwrap();
    }
    ctx.update_config(|config| {
        config.file_access.outside_project = aft_base::config::OutsideProject::Ask;
        config.sandbox.read_deny = vec![protected.clone()];
        config.semantic.subc_connection_file = Some(connection.clone());
    });

    // These checkouts lie in the temporary folder, which a head may use.
    let _temp = aft_engine::access_policy::temp::override_roots_for_test(Vec::new());
    let check = |route: &RouteIdentity, trust, path: &Path, operation, expected: Option<&str>| {
        let _io = crate::fixture_io::enter();
        let req = "linked-worktree-read";
        let read = operation == AccessOperation::Read;
        #[cfg(unix)]
        let asks = aft_engine::test_bridge::display_data::context::confinement::ask_calls();
        let result = call_policy::with_tool_call_policy(
            &ctx,
            route,
            req,
            ask_route(route),
            trust,
            if read { "read" } else { "write" },
            json!({}),
            |_| {
                if read {
                    ctx.validate_read_path(req, &route.session, path)
                } else {
                    ctx.validate_path(req, path)
                }
            },
            |outer| outer.and_then(|inner| inner),
        );
        match (result, expected) {
            (Ok(_), None) => {
                #[cfg(unix)]
                assert_eq!(
                    asks,
                    aft_engine::test_bridge::display_data::context::confinement::ask_calls()
                );
            }
            (Err(error), Some(code)) => {
                assert_eq!(
                    error.data["code"],
                    code,
                    "{}: {}: {error:?}",
                    route.session,
                    path.display()
                );
            }
            (result, _) => panic!(
                "{}: {}: expected {expected:?}, got {result:?}",
                route.session,
                path.display()
            ),
        }
    };
    let read = |route: &RouteIdentity, path: &Path, expected| {
        check(
            route,
            BindTrust::FirstParty,
            path,
            AccessOperation::Read,
            expected,
        )
    };
    let ask = Some(aft_engine::access_policy::ACCESS_ASK_REQUIRED);
    let linked_file = linked.join("file.txt");
    read(&head, &linked_file, None);
    read(&unstored, &linked_file, None);
    read(&unstored, &impostor.join("file.txt"), ask);
    read(&basal_session_run(&head, false), &linked_file, None);
    read(&worker, &linked_file, ask);
    read(
        &basal_session_run(&worker, true),
        &linked_file,
        Some(aft_engine::access_policy::PERMISSION_ASK_UNAVAILABLE),
    );
    let mut flow = copied_identity(&head);
    flow.scope.as_mut().unwrap().attributes.flow_id = Some("flow".into());
    read(&RouteIdentity::new(Arc::new(flow)), &linked_file, ask);
    check(
        &head,
        BindTrust::Untrusted,
        &linked_file,
        AccessOperation::Read,
        Some("path_outside_root"),
    );
    check(
        &head,
        BindTrust::FirstParty,
        &linked_file,
        AccessOperation::Write,
        ask,
    );
    for path in [&protected, &connection] {
        read(&head, path, Some("denied_floor"));
    }
    for folder in [&other, &malformed, &impostor] {
        read(&head, &folder.join("file.txt"), ask);
    }
    // Even a valid worktree's registration does not cover a copy of its pointer.
    fs::copy(linked.join(".git"), impostor.join(".git")).unwrap();
    read(&head, &impostor.join("file.txt"), ask);
    #[cfg(unix)]
    {
        let link = linked.join("escape.txt");
        std::os::unix::fs::symlink(impostor.join("file.txt"), &link).unwrap();
        read(&head, &link, ask);
    }
    ctx.update_config(|config| {
        config.file_access.outside_project = aft_base::config::OutsideProject::Refuse
    });
    read(&head, &linked_file, Some("path_outside_root"));
    ctx.update_config(|config| {
        config.project_root = Some(linked.clone());
        config.file_access.outside_project = aft_base::config::OutsideProject::Ask;
    });
    read(&reverse, &main.join("file.txt"), None);

    let conn = db.lock().unwrap();
    for route in [&head, &reverse] {
        assert!(store::list(&conn, &scope_key(route)).unwrap().is_empty());
    }
}

#[test]
fn saved_scope_grants_basal_codemode_keeps_grants_but_flow_id_loses_them() {
    let (dir, ctx, head, worker) = fixture();
    let outside = dir.path().join("outside.txt");
    std::fs::write(&outside, "saved authority").unwrap();
    let run = basal_session_run(&head, false);
    assert_saved_scope_grants(&ctx, &run, &outside, None);
    let worker_run = basal_session_run(&worker, true);
    assert_eq!(policy_scope_key(&worker_run), scope_key(&worker));
    assert_ne!(policy_scope_key(&worker_run), scope_key(&head));
    assert_saved_scope_grants(&ctx, &worker_run, &outside, None);
    let mut flow = copied_identity(&run);
    flow.run_owner = run.run_owner.clone();
    flow.scope.as_mut().unwrap().attributes.flow_id = Some("flow-target-lease".into());
    assert_saved_scope_grants(
        &ctx,
        &RouteIdentity::new(Arc::new(flow)),
        &outside,
        Some(aft_engine::access_policy::ScopeGrantsDenial::Flow),
    );
}

#[test]
fn saved_scope_grants_rich_ui_and_unknown_carriers_lose_grants() {
    let (dir, ctx, head, worker) = fixture();
    let outside = dir.path().join("outside.txt");
    std::fs::write(&outside, "saved authority").unwrap();
    for principal in [
        "reserved:occipital",
        "reserved:unknown-runner",
        "reserved:plexus",
        "reserved:basal",
    ] {
        for route in [&head, &worker] {
            assert_saved_scope_grants(
                &ctx,
                &with_carrier(route, principal),
                &outside,
                Some(aft_engine::access_policy::ScopeGrantsDenial::NotSessionHost),
            );
        }
    }
}

#[test]
fn saved_scope_grants_unknown_scope_kind_fails_closed_with_typed_reason() {
    let (dir, ctx, _, worker) = fixture();
    let outside = dir.path().join("outside.txt");
    std::fs::write(&outside, "saved authority").unwrap();
    let mut unknown = copied_identity(&worker);
    unknown.scope.as_mut().unwrap().kind = subc_protocol::scope::ScopeKind::Ephemeral;
    let unknown = with_carrier(&RouteIdentity::new(Arc::new(unknown)), "reserved:basal");
    assert_saved_scope_grants(
        &ctx,
        &unknown,
        &outside,
        Some(aft_engine::access_policy::ScopeGrantsDenial::UnknownScopeKind),
    );
    let mut parentless = copied_identity(&unknown);
    parentless.scope.as_mut().unwrap().parent = None;
    assert_saved_scope_grants(
        &ctx,
        &RouteIdentity::new(Arc::new(parentless)),
        &outside,
        Some(aft_engine::access_policy::ScopeGrantsDenial::UnknownScopeKind),
    );
    let mut missing = copied_identity(&worker);
    missing.scope = None;
    let missing = RouteIdentity::new(Arc::new(missing));
    register(&missing, &ctx).unwrap();
    assert_saved_scope_grants(
        &ctx,
        &missing,
        &outside,
        Some(aft_engine::access_policy::ScopeGrantsDenial::UnknownScopeKind),
    );
}

#[test]
fn federated_scope_cannot_use_saved_grants_or_act_as_a_worker() {
    let (dir, ctx, _, worker) = fixture();
    let outside = dir.path().join("outside.txt");
    std::fs::write(&outside, "saved authority").unwrap();
    let mut federated = copied_identity(&worker);
    federated.scope.as_mut().unwrap().kind = subc_protocol::scope::ScopeKind::Federated;
    let federated = RouteIdentity::new(Arc::new(federated));
    assert!(!alfonso_worker(&federated));
    assert!(head_scope(&federated).is_none());
    assert_saved_scope_grants(
        &ctx,
        &federated,
        &outside,
        Some(aft_engine::access_policy::ScopeGrantsDenial::UnknownScopeKind),
    );
}

#[test]
fn outside_project_keeps_real_scope_grants_denials() {
    use crate::access_policy::{ApprovalMode, ScopeGrantsDenial};
    use aft_base::config::OutsideProject;

    let _storage = crate::test_env::without_storage_override();
    let (dir, ctx, head, worker) = fixture();
    let outside = policy_path(&dir.path().join("undecided.txt"));
    std::fs::write(&outside, "no saved grants").unwrap();
    let run = basal_session_run(&head, false);
    let mut flow = copied_identity(&run);
    flow.run_owner = run.run_owner.clone();
    flow.scope.as_mut().unwrap().attributes.flow_id = Some("flow-target-lease".into());
    let mut federated = copied_identity(&worker);
    federated.scope.as_mut().unwrap().kind = subc_protocol::scope::ScopeKind::Federated;
    for (identity, reason) in [
        (RouteIdentity::new(Arc::new(flow)), ScopeGrantsDenial::Flow),
        (
            RouteIdentity::new(Arc::new(federated)),
            ScopeGrantsDenial::UnknownScopeKind,
        ),
        (
            with_carrier(&head, "reserved:occipital"),
            ScopeGrantsDenial::NotSessionHost,
        ),
    ] {
        // The federated scope is a worker's, and `allow` never counts for one.
        let under_allow = match reason {
            ScopeGrantsDenial::UnknownScopeKind => AccessDecision::Ask,
            _ => AccessDecision::Allow,
        };
        for (setting, fallback) in [
            (OutsideProject::Ask, AccessDecision::Ask),
            (OutsideProject::Allow, under_allow),
        ] {
            ctx.update_config(|config| config.file_access.outside_project = setting);
            let _io = crate::fixture_io::enter();
            let policy = call_policy::with_tool_call_policy(
                &ctx,
                &identity,
                "outside-scope",
                ask_route(&identity),
                BindTrust::FirstParty,
                "read",
                json!({}),
                |_| ctx.access_policy("outside-scope").unwrap(),
                |result| result.unwrap(),
            );
            assert_ne!(policy.mode, ApprovalMode::FullAccess);
            assert_eq!(policy.outside, fallback);
            assert_eq!(policy.scope_grants_denial, Some(reason));
            assert!(policy.grants.is_empty());
            // The retained denial still applies after the caller's route guards are gone.
            for operation in [AccessOperation::Read, AccessOperation::Write] {
                assert_eq!(
                    policy.decide(operation, &outside, false),
                    AccessDecision::Ask,
                    "{reason:?} {setting:?}"
                );
            }
        }
    }
}

#[test]
fn outside_project_root_matrix_and_untrusted_bind_decisions() {
    use crate::access_policy::{ApprovalMode, AskRoute, OutsideRoots};
    use aft_base::config::OutsideProject;

    let (dir, ctx, head, _) = fixture();
    let _temp = aft_engine::access_policy::temp::override_roots_for_test(Vec::new());
    let outside = policy_path(&dir.path().join("undecided.txt"));
    std::fs::write(&outside, "no saved grants").unwrap();
    for has_root in [true, false] {
        ctx.update_config(|config| {
            config.project_root = has_root.then(|| head.project_root.clone())
        });
        for (setting, code) in [
            (OutsideProject::Allow, None),
            (
                OutsideProject::Ask,
                Some(crate::access_policy::ACCESS_ASK_REQUIRED),
            ),
            (
                OutsideProject::Refuse,
                Some(if has_root {
                    "path_outside_root"
                } else {
                    crate::access_policy::ACCESS_ASK_REQUIRED
                }),
            ),
        ] {
            ctx.update_config(|config| config.file_access.outside_project = setting);
            let _io = crate::fixture_io::enter();
            call_policy::with_tool_call_policy(
                &ctx,
                &head,
                "trusted-outside",
                ask_route(&head),
                BindTrust::FirstParty,
                "read",
                json!({}),
                |_| {
                    let result = ctx.validate_read_path("trusted-outside", &head.session, &outside);
                    if let Some(code) = code {
                        assert_eq!(result.unwrap_err().data["code"], code);
                    } else {
                        assert_eq!(result.unwrap(), outside);
                    }
                },
                |result| result.unwrap(),
            );
        }
        for (route, expected, code) in [
            (
                ask_route(&head),
                AccessDecision::Deny(AccessDenial::OutsideRoots),
                "path_outside_root",
            ),
            (
                AskRoute::Elicitation { once: Vec::new() },
                AccessDecision::Ask,
                if has_root {
                    crate::access_policy::ACCESS_ASK_REQUIRED
                } else {
                    "path_outside_root"
                },
            ),
        ] {
            for setting in [OutsideProject::Ask, OutsideProject::Allow] {
                ctx.update_config(|config| config.file_access.outside_project = setting);
                let _io = crate::fixture_io::enter();
                call_policy::with_tool_call_policy(
                    &ctx,
                    &head,
                    "untrusted-outside",
                    route.clone(),
                    BindTrust::Untrusted,
                    "read",
                    json!({}),
                    |_| {
                        assert_eq!(
                            ctx.request_outside_roots("untrusted-outside"),
                            OutsideRoots::Deny
                        );
                        let policy = ctx.access_policy("untrusted-outside").unwrap();
                        assert_eq!(policy.mode, ApprovalMode::Ask);
                        assert_eq!(policy.outside, expected);
                        assert_eq!(
                            policy.decide(AccessOperation::Read, &outside, false),
                            expected
                        );
                        let refusal = ctx
                            .validate_read_path("untrusted-outside", &head.session, &outside)
                            .unwrap_err();
                        assert_eq!(refusal.data["code"], code);
                    },
                    |result| result.unwrap(),
                );
            }
        }
    }
}

fn worker_at_parent_epoch(worker: &RouteIdentity, parent: &str, epoch: u64) -> RouteIdentity {
    let mut data = copied_identity(worker);
    let parent_stamp = data.scope.as_mut().unwrap().parent.as_mut().unwrap();
    parent_stamp.scope_ref = parent.into();
    parent_stamp.scope_epoch = epoch;
    RouteIdentity::new(Arc::new(data))
}

#[test]
fn grants_head_policy_survives_an_unregistered_parent_epoch() {
    let (_dir, ctx, head, worker) = fixture();
    let worker = worker_at_parent_epoch(&worker, "head", 12);
    remote_policy::catalog(
        catalog_request(json!([{"path":head.project_root,"mode":"read"}])),
        &worker,
        &ctx,
    )
    .unwrap();
    assert_eq!(
        operation(json!({}), "grants.list", &worker, &ctx).unwrap()["grants"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn grants_head_policy_never_crosses_identity_future_or_end_boundaries() {
    let (_dir, ctx, head, worker) = fixture();
    let different = worker_at_parent_epoch(&worker, "different-head", 12);
    let future = worker_at_parent_epoch(&worker, "head", 6);
    let mut other_owner = copied_identity(&worker_at_parent_epoch(&worker, "head", 12));
    other_owner
        .scope
        .as_mut()
        .unwrap()
        .parent
        .as_mut()
        .unwrap()
        .owner =
        serde_json::from_value(json!({"kind":"reserved","module_id":"another-owner"})).unwrap();
    for caller in [different, future, RouteIdentity::new(Arc::new(other_owner))] {
        let error = remote_policy::catalog(
            catalog_request(json!([{"path":head.project_root,"mode":"read"}])),
            &caller,
            &ctx,
        )
        .unwrap_err();
        assert_eq!(error.detail.unwrap()["reason"], "head_policy_unknown");
    }
    let mut ended = scope_key(&head);
    ended.epoch = 10;
    store::end_scope_grants(&ctx.db().unwrap().lock().unwrap(), &ended).unwrap();
    for epoch in [10, 12] {
        let caller = worker_at_parent_epoch(&worker, "head", epoch);
        let error = remote_policy::catalog(
            catalog_request(json!([{"path":head.project_root,"mode":"read"}])),
            &caller,
            &ctx,
        )
        .unwrap_err();
        assert_eq!(error.detail.unwrap()["reason"], "head_policy_unknown");
    }
}

#[test]
fn grants_head_policy_tombstone_returns_no_scope_and_refuses_surviving_authority() {
    let (dir, ctx, head, worker) = fixture();
    let latest = at_epoch(&head, 10);
    register(&latest, &ctx).unwrap();
    let older_target = policy_path(&dir.path().join("older-head-grant"));
    let ended_target = policy_path(&dir.path().join("ended-head-grant"));
    let db = ctx.db().unwrap();
    {
        let conn = db.lock().unwrap();
        store::set_mode(
            &conn,
            &scope_key(&latest),
            aft_engine::access_policy::ApprovalMode::Ask,
        )
        .unwrap();
        for (identity, path) in [(&head, &older_target), (&latest, &ended_target)] {
            store::insert(
                &conn,
                &scope_key(identity),
                &AccessGrant {
                    path: path.clone(),
                    kind: GrantKind::Subtree,
                    operation: AccessOperation::Read,
                },
            )
            .unwrap();
            let policy = policy_for_scope(&conn, &scope_key(identity), &ctx)
                .unwrap()
                .unwrap();
            validate(&json!([{"path":path,"mode":"read"}]), Some(&policy), None).unwrap();
        }
        // Leave configuration and stale grants in place deliberately. Ordinary
        // scope-end cleanup also deletes grants; authorization must not depend
        // on that deletion to reject an ended policy.
        let key = scope_key(&latest);
        assert_eq!(
            conn.execute(
                "UPDATE access_scopes SET ended=1 WHERE owner=?1 AND scope_ref=?2 AND epoch=?3",
                rusqlite::params![key.owner, key.scope_ref, key.epoch.to_string()],
            )
            .unwrap(),
            1
        );
        assert!(store::scope_config(&conn, &key).unwrap().is_none());
        assert!(policy_snapshot(&conn, &key, &ctx, false, None)
            .unwrap()
            .is_none());
        let retained_project_root: String = conn
            .query_row(
                "SELECT json_extract(config, '$.project_root') FROM access_scopes
                 WHERE owner=?1 AND scope_ref=?2 AND epoch=?3",
                rusqlite::params![key.owner, key.scope_ref, key.epoch.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            Path::new(&retained_project_root),
            head.project_root.as_path()
        );
        for identity in [&head, &latest] {
            let key = scope_key(identity);
            let retained_grants: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM access_grants WHERE owner=?1 AND scope_ref=?2 AND epoch=?3",
                    rusqlite::params![key.owner, key.scope_ref, key.epoch.to_string()],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(retained_grants, 1);
        }
    }
    for epoch in [10, 12] {
        let caller = worker_at_parent_epoch(&worker, "head", epoch);
        for path in [&older_target, &ended_target, &head.project_root] {
            let error = remote_policy::catalog(
                catalog_request(json!([{"path":path,"mode":"read"}])),
                &caller,
                &ctx,
            )
            .unwrap_err();
            assert_eq!(error.code, "plan_param_refused");
            assert_eq!(error.message, "allow_paths[0]: head_policy_unknown");
            assert_eq!(
                error.detail,
                Some(json!({
                    "param":"allow_paths", "index":0, "path":path, "reason":"head_policy_unknown"
                }))
            );
            assert!(store::list(&db.lock().unwrap(), &scope_key(&caller))
                .unwrap()
                .is_empty());
        }
        let mut parent = scope_key(&latest);
        parent.epoch = epoch;
        assert_eq!(
            store::head_policy_scope(&db.lock().unwrap(), &parent).unwrap(),
            None,
            "a tombstone must resolve to no policy scope, not an ended key"
        );
    }
}

#[test]
fn grants_head_policy_rechecks_revocation_at_source_epoch() {
    let (_dir, ctx, head, worker) = fixture();
    let caller = worker_at_parent_epoch(&worker, "head", 12);
    let target = worker.project_root.join("shared");
    let db = ctx.db().unwrap();
    store::insert(
        &db.lock().unwrap(),
        &scope_key(&head),
        &AccessGrant {
            path: policy_path(&target),
            kind: GrantKind::Subtree,
            operation: AccessOperation::Read,
        },
    )
    .unwrap();
    remote_policy::catalog(
        catalog_request(json!([{"path":target,"mode":"read"}])),
        &caller,
        &ctx,
    )
    .unwrap();
    operation(json!({"path":target}), "grants.revoke", &head, &ctx).unwrap();
    let error = remote_policy::catalog(json!({"preset":"worker"}), &caller, &ctx).unwrap_err();
    assert_eq!(error.detail.unwrap()["reason"], "head_not_held");
}

#[test]
fn grants_head_policy_uses_latest_observed_restrictions() {
    let (_dir, ctx, head, worker) = fixture();
    let target = worker.project_root.join("shared");
    let db = ctx.db().unwrap();
    store::insert(
        &db.lock().unwrap(),
        &scope_key(&head),
        &AccessGrant {
            path: policy_path(&target),
            kind: GrantKind::Subtree,
            operation: AccessOperation::Read,
        },
    )
    .unwrap();
    let newer = at_epoch(&head, 10);
    register(&newer, &ctx).unwrap();
    store::set_mode(
        &db.lock().unwrap(),
        &scope_key(&newer),
        aft_engine::access_policy::ApprovalMode::Ask,
    )
    .unwrap();
    let caller = worker_at_parent_epoch(&worker, "head", 12);
    let error = remote_policy::catalog(
        catalog_request(json!([{"path":target,"mode":"read"}])),
        &caller,
        &ctx,
    )
    .unwrap_err();
    assert_eq!(error.detail.unwrap()["reason"], "head_not_held");
}

fn copied_identity(identity: &RouteIdentity) -> RouteIdentityData {
    RouteIdentityData {
        output_scope: Default::default(),
        root: identity.root.clone(),
        project_root: identity.project_root.clone(),
        harness: identity.harness.clone(),
        session: identity.session.clone(),
        role: identity.role,
        trust: identity.trust,
        spawn_principal: identity.spawn_principal.clone(),
        consumer_elicitation_capable: identity.consumer_elicitation_capable,
        held_reply: identity.held_reply,
        held_update: identity.held_update,
        call_keepalive: identity.call_keepalive,
        call_yield: identity.call_yield,
        held_release: identity.held_release,
        tool_result_body: identity.tool_result_body,
        disabled_tools: identity.disabled_tools.clone(),
        scope: identity.scope.clone(),
        call_mode: identity.call_mode.clone(),
        run_scope: OnceLock::new(),
        made_tool_call: AtomicBool::new(false),
        run_owner: None,
    }
}

fn at_epoch(identity: &RouteIdentity, epoch: u64) -> RouteIdentity {
    let mut data = copied_identity(identity);
    data.scope.as_mut().unwrap().scope_epoch = epoch;
    RouteIdentity::new(Arc::new(data))
}

#[cfg(unix)]
#[test]
fn grants_revived_launch_symlink_changes_never_widen_authority() {
    let (_dir, ctx, head, worker) = fixture();
    let original = head.project_root.join("original");
    let other = head.project_root.join("other");
    let alias = head.project_root.join("alias");
    std::fs::create_dir(&original).unwrap();
    std::fs::create_dir(&other).unwrap();
    std::os::unix::fs::symlink(&original, &alias).unwrap();
    remote_policy::catalog(
        catalog_request(json!([{"path":alias,"mode":"read"}])),
        &worker,
        &ctx,
    )
    .unwrap();
    std::fs::remove_file(&alias).unwrap();
    std::os::unix::fs::symlink(&other, &alias).unwrap();
    let revived = at_epoch(&worker, 8);
    restore_launch(&revived, &ctx, "worker").unwrap();
    let db = ctx.db().unwrap();
    assert_eq!(
        store::list(&db.lock().unwrap(), &scope_key(&revived)).unwrap(),
        vec![AccessGrant {
            path: original.clone(),
            kind: GrantKind::Subtree,
            operation: AccessOperation::Read,
        }]
    );
    std::fs::remove_dir(&original).unwrap();
    std::os::unix::fs::symlink(&other, &original).unwrap();
    let changed = at_epoch(&worker, 9);
    restore_launch(&changed, &ctx, "worker").unwrap();
    assert!(store::list(&db.lock().unwrap(), &scope_key(&changed))
        .unwrap()
        .is_empty());
}

async fn first_read(ctx: Arc<AppContext>, identity: RouteIdentity, preset: &str) {
    let body = first_read_response(ctx, identity, preset).await;
    assert_eq!(body["structuredContent"]["success"], true, "{body}");
}

async fn first_read_response(ctx: Arc<AppContext>, identity: RouteIdentity, preset: &str) -> Value {
    first_read_path_response(ctx, identity, preset, None).await
}

async fn first_read_path_response(
    ctx: Arc<AppContext>,
    identity: RouteIdentity,
    preset: &str,
    target: Option<PathBuf>,
) -> Value {
    crate::fixture_io::tool(Box::pin(send_first_read(ctx, identity, preset, target))).await
}

async fn send_first_read(
    ctx: Arc<AppContext>,
    identity: RouteIdentity,
    preset: &str,
    target: Option<PathBuf>,
) -> Value {
    ctx.update_config(|config| config.project_root = Some(identity.project_root.clone()));
    let target = target.unwrap_or_else(|| identity.project_root.join("first-call.txt"));
    std::fs::create_dir_all(target.parent().unwrap()).unwrap();
    std::fs::write(&target, "first call").unwrap();
    let executor = Arc::new(Executor::new());
    executor.register_actor(identity.root.clone(), ctx.clone());
    let confinement = remote_policy::CarriedConfinement::read(&ctx, &identity);
    let routes = HashMap::from([(route_key(41, 1), identity)]);
    let frame = Frame::build(
        FrameType::Request,
        control_flags(),
        41,
        1,
        7,
        serde_json::to_vec(&json!({
            "op":"tool.call", "name":"read", "preset":preset,
            "arguments":{"filePath":target}
        }))
        .unwrap(),
    )
    .unwrap();
    let decoded = DecodedFrame {
        parsed_body: Default::default(),
        confinement: None,
        launch_restore: None,
        codemode_policies: None,
        frame,
        phase_trace: PhaseTrace::new(Instant::now()),
    };
    let mut waits = persistence::DatabaseWaits::default();
    let decoded = match waits.restore_launch(decoded, &routes, &executor) {
        Ok(()) => waits.next().await,
        Err(decoded) => decoded,
    };
    let frame = decoded.frame;
    let (writer, mut replies) = mpsc::channel(8);
    let (bash_tx, _bash_rx) = mpsc::channel(8);
    let (touch_tx, _touch_rx) = mpsc::channel(8);
    let (entries, _deferred_rx) = mpsc::unbounded_channel();
    handle_tool_call(
        &writer,
        &frame,
        None,
        Some(confinement),
        PhaseTrace::new(Instant::now()),
        &routes,
        &HashMap::new(),
        &ReclaimedRoutes::default(),
        &mut HashMap::new(),
        &executor,
        &Arc::default(),
        &Arc::new(PendingDeferredSetups::default()),
        &Arc::new(Notify::new()),
        &PersistentCancelSignal::new(),
        &bash_tx,
        &touch_tx,
        &Arc::new(DispatchPathMetrics::new()),
        &mut HashMap::new(),
        &mut HashMap::new(),
        &mut 1,
        &mut HashMap::new(),
        &mut HashMap::new(),
        &mut HashMap::new(),
        &mut HashMap::new(),
        |request, ctx| aft_tools::commands::read::handle_read(&request, ctx),
        &DeferredResponseSender {
            entries,
            wake: aft_base::pending_response::DeferredResponseWake::default(),
        },
        false,
        1024 * 1024,
        &drain::ModuleDrainWindow::default(),
        None,
    )
    .await
    .unwrap();
    let reply = tokio::time::timeout(Duration::from_secs(30), replies.recv())
        .await
        .expect("first read must terminate")
        .unwrap();
    let body: Value = serde_json::from_slice(&reply.frame.body).unwrap();
    body
}

#[tokio::test]
async fn grants_revived_launch_first_call_restores_without_catalog() {
    let (_dir, ctx, head, worker) = fixture();
    let worker = at_epoch(&worker, 1);
    let target = head.project_root.join("shared");
    std::fs::create_dir_all(&target).unwrap();
    remote_policy::catalog(
        catalog_request(json!([{"path":target,"mode":"write"}])),
        &worker,
        &ctx,
    )
    .unwrap();
    let revived = at_epoch(&worker, 2);
    let ctx = Arc::new(ctx);
    first_read(ctx.clone(), revived.clone(), "worker").await;
    let conn = ctx.db().unwrap();
    let conn = conn.lock().unwrap();
    let expected = vec![AccessGrant {
        path: policy_path(&target),
        kind: GrantKind::Subtree,
        operation: AccessOperation::Write,
    }];
    assert_eq!(store::list(&conn, &scope_key(&revived)).unwrap(), expected);
    assert_eq!(store::list(&conn, &scope_key(&worker)).unwrap(), expected);
    let markers: i64 = conn
        .query_row("SELECT COUNT(*) FROM access_materialized", [], |r| r.get(0))
        .unwrap();
    assert_eq!(markers, 2, "old-epoch history must remain intact");
}

#[tokio::test]
async fn grants_revived_keyed_launch_restores_after_database_wait() {
    let (_dir, ctx, head, worker) = fixture();
    let target = head.project_root.join("shared");
    std::fs::create_dir(&target).unwrap();
    remote_policy::catalog(
        catalog_request(json!([{"path":target,"mode":"write"}])),
        &worker,
        &ctx,
    )
    .unwrap();
    let revived = at_epoch(&worker, 8);
    ctx.update_config(|config| config.project_root = Some(revived.project_root.clone()));
    let db = ctx.db().unwrap();
    assert!(store::list(&db.lock().unwrap(), &scope_key(&revived))
        .unwrap()
        .is_empty());

    let ctx = Arc::new(ctx);
    ctx.mark_database_runtime_initializing_for_test();
    let executor = Executor::new();
    assert!(executor.register_actor(revived.root.clone(), ctx.clone()));
    let routes = HashMap::from([(route_key(41, 1), revived.clone())]);
    // Model fourteen seconds already spent waiting since ingress, with time
    // remaining on the original sixty-second caller deadline.
    let received_at = Instant::now() - Duration::from_secs(14);
    let receipt_unix_ms = aft_engine::bash_background::persistence::unix_millis() - 14_000;
    let deadline_ms = receipt_unix_ms + 60_000;
    let decoded = DecodedFrame {
        parsed_body: Default::default(),
        confinement: None,
        launch_restore: None,
        codemode_policies: None,
        frame: Frame::build(
            FrameType::Request,
            control_flags(),
            41,
            1,
            7,
            serde_json::to_vec(&json!({
                "op":"tool.call", "name":"read", "preset":"worker",
                "arguments":{"path":target.join("probe.txt")},
                "call_key":"revived-read", "deadline_ms":deadline_ms,
            }))
            .unwrap(),
        )
        .unwrap(),
        phase_trace: PhaseTrace::new_with_receipt_clock(received_at, receipt_unix_ms),
    };
    let mut waits = persistence::DatabaseWaits::default();
    assert!(waits.read_confinement(decoded, &routes, &executor).is_ok());
    ctx.finish_database_runtime(Ok(()));
    let decoded = tokio::time::timeout(Duration::from_secs(5), waits.next())
        .await
        .expect("database readiness must release the confinement read");
    assert!(decoded.confinement.is_some());
    assert!(
        waits.restore_launch(decoded, &routes, &executor).is_ok(),
        "the revived keyed read must start restoring grants within its remaining deadline"
    );
    let decoded = tokio::time::timeout(Duration::from_secs(5), waits.next())
        .await
        .expect("the saved grant must be restored");
    assert!(matches!(decoded.launch_restore, Some(Ok(()))));
    assert_eq!(
        store::list(&db.lock().unwrap(), &scope_key(&revived)).unwrap(),
        vec![AccessGrant {
            path: policy_path(&target),
            kind: GrantKind::Subtree,
            operation: AccessOperation::Write,
        }]
    );
}

#[test]
fn grants_future_targets_restore_only_while_launch_parent_exists() {
    let (_dir, ctx, head, worker) = fixture();
    let parent = head.project_root.join("existing-parent");
    std::fs::create_dir(&parent).unwrap();
    let future = parent.join("future").join("nested");
    let created = parent.join("created-later");
    remote_policy::catalog(
        catalog_request(json!([
            {"path":future,"mode":"write"},
            {"path":created,"mode":"write"}
        ])),
        &worker,
        &ctx,
    )
    .unwrap();
    std::fs::remove_dir(&parent).unwrap();
    let revived = at_epoch(&worker, 8);
    let refused = restore_launch(&revived, &ctx, "worker").unwrap_err();
    assert_eq!(refused.detail.unwrap()["retryable"], true);
    std::fs::create_dir_all(&created).unwrap();
    restore_launch(&revived, &ctx, "worker").unwrap();
    let db = ctx.db().unwrap();
    let restored = store::list(&db.lock().unwrap(), &scope_key(&revived)).unwrap();
    assert_eq!(restored.len(), 2);
    for target in [&future, &created] {
        assert!(restored
            .iter()
            .any(|grant| &grant.path == target && grant.operation == AccessOperation::Write));
    }
    assert!(!future.exists());
}

#[test]
fn grants_revived_launch_failed_restore_refuses_and_retries() {
    let (_dir, ctx, head, worker) = fixture();
    let worker = at_epoch(&worker, 1);
    let target = head.project_root.join("shared");
    remote_policy::catalog(
        catalog_request(json!([{"path":target,"mode":"write"}])),
        &worker,
        &ctx,
    )
    .unwrap();
    let revived = at_epoch(&worker, 2);
    let ctx = Arc::new(ctx);
    let db = ctx.db().unwrap();
    db.lock().unwrap().execute_batch("CREATE TRIGGER fail_restore BEFORE INSERT ON access_grants WHEN NEW.epoch='2' BEGIN SELECT RAISE(ABORT,'injected restore failure'); END;").unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (_, lines) = aft_engine::logging::capture_log_lines(|| {
        let body = runtime.block_on(first_read_path_response(
            ctx.clone(),
            revived.clone(),
            "worker",
            Some(target.join("first-call.txt")),
        ));
        let refused = &body["structuredContent"];
        assert_eq!(refused["code"], "grants_unavailable", "{body}");
        assert_eq!(refused["detail"]["retryable"], true, "{body}");
        assert_eq!(refused["detail"]["path"], json!(target), "{body}");
    });
    assert!(
        lines
            .iter()
            .any(|line| line.contains("launch_grant_restore_failed:")
                && line.contains(&format!("owner={}", scope_key(&revived).owner))
                && line.contains("scope_ref=worker epoch=2 code=grants_unavailable")
                && line.contains("injected restore failure")),
        "{lines:?}"
    );
    assert_eq!(ctx.launch_restore_attempts(), 1);
    assert!(store::list(&db.lock().unwrap(), &scope_key(&revived))
        .unwrap()
        .is_empty());
    aft_engine::access_policy::with_scope(Some(scope_key(&revived)), || {
        assert_ne!(
            ctx.access_policy("read")
                .unwrap()
                .decide(AccessOperation::Read, &target, false),
            AccessDecision::Allow
        );
    });
    db.lock()
        .unwrap()
        .execute_batch("DROP TRIGGER fail_restore;")
        .unwrap();
    runtime.block_on(first_read(ctx.clone(), revived.clone(), "worker"));
    assert_eq!(
        ctx.launch_restore_attempts(),
        2,
        "failed restores must retry"
    );
    assert_eq!(
        store::list(&db.lock().unwrap(), &scope_key(&revived)).unwrap(),
        vec![AccessGrant {
            path: policy_path(&target),
            kind: GrantKind::Subtree,
            operation: AccessOperation::Write,
        }]
    );
}

#[tokio::test]
async fn grants_revived_launch_memo_skips_restore_database_on_second_call() {
    let (_dir, ctx, head, worker) = fixture();
    let worker = at_epoch(&worker, 1);
    std::fs::create_dir_all(head.project_root.join("shared")).unwrap();
    remote_policy::catalog(
        catalog_request(json!([{"path":head.project_root.join("shared"),"mode":"read"}])),
        &worker,
        &ctx,
    )
    .unwrap();
    let ctx = Arc::new(ctx);
    for epoch in [1, 2] {
        let identity = at_epoch(&worker, epoch);
        first_read(ctx.clone(), identity.clone(), "worker").await;
        assert_eq!(ctx.launch_restore_attempts(), epoch as usize);
        // Separately constructed routes for the same scope reuse the cached
        // launch result instead of repeating its database check.
        first_read(ctx.clone(), at_epoch(&worker, epoch), "worker").await;
        assert_eq!(
            ctx.launch_restore_attempts(),
            epoch as usize,
            "second call must not enter the restore database path"
        );
    }
}

#[tokio::test]
async fn grants_revived_launch_no_params_is_not_memoized() {
    let (_dir, ctx, head, worker) = fixture();
    let worker = at_epoch(&worker, 1);
    let revived = at_epoch(&worker, 2);
    let ctx = Arc::new(ctx);
    first_read(ctx.clone(), revived.clone(), "worker").await;
    first_read(ctx.clone(), revived.clone(), "worker").await;
    assert_eq!(
        ctx.launch_restore_attempts(),
        2,
        "no params is not a definite materialization"
    );
    let target = head.project_root.join("late-launch");
    std::fs::create_dir_all(&target).unwrap();
    remote_policy::catalog(
        catalog_request(json!([{"path":target,"mode":"read"}])),
        &worker,
        &ctx,
    )
    .unwrap();
    first_read(ctx.clone(), revived.clone(), "worker").await;
    assert_eq!(ctx.launch_restore_attempts(), 3);
    let db = ctx.db().unwrap();
    assert_eq!(
        store::list(&db.lock().unwrap(), &scope_key(&revived)).unwrap(),
        vec![AccessGrant {
            path: policy_path(&target),
            kind: GrantKind::Subtree,
            operation: AccessOperation::Read,
        }]
    );
    first_read(ctx.clone(), revived, "worker").await;
    assert_eq!(ctx.launch_restore_attempts(), 3);
}

#[tokio::test]
async fn grants_revived_launch_does_not_copy_ask_earned_grants() {
    let (_dir, ctx, head, worker) = fixture();
    let worker = at_epoch(&worker, 1);
    remote_policy::catalog(json!({"preset":"worker"}), &worker, &ctx).unwrap();
    let earned = AccessGrant {
        path: policy_path(&head.project_root.join("consented")),
        kind: GrantKind::Subtree,
        operation: AccessOperation::Write,
    };
    {
        let db = ctx.db().unwrap();
        // Consent installs standing grants, not launch parameters.
        store::insert(&db.lock().unwrap(), &scope_key(&worker), &earned).unwrap();
    }
    let revived = at_epoch(&worker, 2);
    let ctx = Arc::new(ctx);
    first_read(ctx.clone(), revived.clone(), "worker").await;
    let db = ctx.db().unwrap();
    let conn = db.lock().unwrap();
    assert!(store::list(&conn, &scope_key(&revived)).unwrap().is_empty());
    assert_eq!(
        store::list(&conn, &scope_key(&worker)).unwrap(),
        vec![earned]
    );
}

#[test]
fn grants_revived_launch_drops_and_logs_revoked_head_and_floor() {
    let (_dir, ctx, head, worker) = fixture();
    let worker = at_epoch(&worker, 1);
    let held = head.project_root.join("held");
    let revoked = worker.project_root.join("revoked");
    let denied = head.project_root.join("denied");
    for path in [&held, &revoked, &denied] {
        std::fs::create_dir_all(path).unwrap();
    }
    let grant = AccessGrant {
        path: policy_path(&revoked),
        kind: GrantKind::Subtree,
        operation: AccessOperation::Read,
    };
    {
        let db = ctx.db().unwrap();
        store::insert(&db.lock().unwrap(), &scope_key(&head), &grant).unwrap();
    }
    let raw = json!([
        {"path":held,"mode":"write"},
        {"path":revoked,"mode":"read"},
        {"path":denied,"mode":"read"}
    ]);
    remote_policy::catalog(catalog_request(raw.clone()), &worker, &ctx).unwrap();
    operation(json!({"path":revoked}), "grants.revoke", &head, &ctx).unwrap();
    ctx.update_config(|config| config.sandbox.read_deny.push(denied.clone()));
    register(&head, &ctx).unwrap();
    let revived = at_epoch(&worker, 2);
    let (result, mut lines) =
        aft_engine::logging::capture_log_lines(|| restore_launch(&revived, &ctx, "worker"));
    result.unwrap();
    // A slow disk is reported too, and says nothing about the grants.
    lines.retain(|line| !line.contains("long database connection hold"));
    assert_eq!(lines.len(), 2, "{lines:?}");
    for (path, reason) in [(&revoked, "head_not_held"), (&denied, "denied_floor")] {
        assert!(
            lines.iter().any(|line| {
                line.contains(&format!("path={}", json!(path)))
                    && line.contains("mode=\"read\"")
                    && line.contains(&format!("reason=\"{reason}\""))
            }),
            "missing named drop for {path:?}: {lines:?}"
        );
    }
    let db = ctx.db().unwrap();
    {
        let conn = db.lock().unwrap();
        assert_eq!(
            store::list(&conn, &scope_key(&revived)).unwrap(),
            vec![AccessGrant {
                path: policy_path(&held),
                kind: GrantKind::Subtree,
                operation: AccessOperation::Write,
            }]
        );
        assert_eq!(store::list(&conn, &scope_key(&worker)).unwrap().len(), 3);
        let mut saved = store::launch_params(&conn, &launch_key(&revived, "worker").unwrap())
            .unwrap()
            .unwrap();
        for entry in saved.as_array_mut().unwrap() {
            assert_eq!(entry["target"]["state"], "existing");
            assert!(entry.as_object_mut().unwrap().remove("target").is_some());
        }
        assert_eq!(saved, raw);
        store::revoke(&conn, &scope_key(&revived), &policy_path(&held)).unwrap();
    }
    let (result, mut lines) =
        aft_engine::logging::capture_log_lines(|| restore_launch(&revived, &ctx, "worker"));
    result.unwrap();
    // A slow disk is reported too, and says nothing about the grants.
    lines.retain(|line| !line.contains("long database connection hold"));
    assert!(
        lines.is_empty(),
        "repeat call must not revalidate: {lines:?}"
    );
    assert!(store::list(&db.lock().unwrap(), &scope_key(&revived))
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn grants_revived_launch_isolates_ref_owner_session_and_preset() {
    for dimension in [
        "ref",
        "owner",
        "session",
        "preset",
        "principal",
        "harness",
        "root",
    ] {
        let (dir, ctx, head, worker) = fixture();
        let worker = at_epoch(&worker, 1);
        remote_policy::catalog(
            catalog_request(json!([{"path":head.project_root.join("shared"),"mode":"read"}])),
            &worker,
            &ctx,
        )
        .unwrap();
        let mut data = copied_identity(&at_epoch(&worker, 2));
        let mut preset = "worker";
        match dimension {
            "ref" => data.scope.as_mut().unwrap().scope_ref = "other".into(),
            "owner" => {
                data.scope.as_mut().unwrap().owner =
                    serde_json::from_value(json!({"kind":"direct"})).unwrap()
            }
            "session" => data.session = "other".into(),
            "preset" => preset = "head",
            "principal" => {
                if let AuthenticatedPrincipal::RouteBind { principal_id, .. } =
                    &mut data.spawn_principal
                {
                    *principal_id = Some("reserved:other".into());
                }
            }
            "harness" => data.harness = "other".into(),
            _ => {
                data.project_root = dir.path().join("other-root");
                std::fs::create_dir(&data.project_root).unwrap();
                data.root = ProjectRootId::from_path(&data.project_root).unwrap();
            }
        }
        let other = RouteIdentity::new(Arc::new(data));
        let ctx = Arc::new(ctx);
        first_read(ctx.clone(), other.clone(), preset).await;
        let db = ctx.db().unwrap();
        assert!(
            store::list(&db.lock().unwrap(), &scope_key(&other))
                .unwrap()
                .is_empty(),
            "{dimension}"
        );
    }
}

#[test]
fn grants_allow_paths_denied_floor_names_module_and_credential_rules() {
    let dir = tempfile::tempdir().unwrap();
    let home = policy_path(dir.path());
    let policy = AccessPolicy::from_config(
        &aft_base::config::Config::default(),
        &home.join("aft-store"),
        vec![home.join("project")],
        &home,
    );
    // Built one component at a time: the policy names the floor with the
    // platform's own separators, so a "/"-joined literal differs on Windows.
    for (target, floor, rule, description) in [
        (
            home.join(".local/share/cortexkit/signing/hy-memory"),
            home.join(".local")
                .join("share")
                .join("cortexkit")
                .join("signing"),
            "cortexkit_module_data",
            "module data store under ~/.local/share/cortexkit/<module>",
        ),
        (
            home.join(".ssh/keys"),
            home.join(".ssh"),
            "credential_path",
            "credential path",
        ),
    ] {
        let error = validate(
            &json!([{"path":target,"mode":"write"}]),
            Some(&policy),
            None,
        )
        .unwrap_err();
        assert_eq!(error.code, "plan_param_refused");
        assert_eq!(
            error.detail,
            Some(json!({
                "param":"allow_paths", "index":0, "path":target, "reason":"denied_floor",
                "floor_rule":rule, "floor_path":floor,
            }))
        );
        assert_eq!(
            error.message,
            format!(
                "allow_paths[0]: denied_floor ({description}: {})",
                floor.display()
            )
        );
    }
}

#[test]
fn grants_allow_paths_cortexkit_data_home_and_xdg_preserve_private_floors() {
    let _lock = aft_engine::test_bridge::test_env::process_env_lock();
    struct RestoreEnv(Vec<(&'static str, Option<std::ffi::OsString>)>);
    impl Drop for RestoreEnv {
        fn drop(&mut self) {
            for (key, value) in &self.0 {
                if let Some(value) = value {
                    std::env::set_var(key, value);
                } else {
                    std::env::remove_var(key);
                }
            }
        }
    }
    let _restore = RestoreEnv(
        ["XDG_DATA_HOME", "XDG_STATE_HOME"]
            .into_iter()
            .map(|key| (key, std::env::var_os(key)))
            .collect(),
    );
    let dir = tempfile::tempdir().unwrap();
    let home = policy_path(dir.path());
    let xdg = home.join("xdg-data");
    std::env::set_var("XDG_DATA_HOME", &xdg);
    std::env::set_var("XDG_STATE_HOME", home.join("xdg-state"));
    let data_roots = [home.join(".local/share/cortexkit"), xdg.join("cortexkit")];
    let storage = data_roots[0].join("staging/aft-store");
    let connection = data_roots[0].join("staging/connection.json");
    let mut config = aft_base::config::Config::default();
    config.semantic.subc_connection_file = Some(connection.clone());
    for data in &data_roots {
        std::fs::create_dir_all(data.join("staging/nested")).unwrap();
        std::fs::create_dir_all(data.join("synapse")).unwrap();
        std::fs::write(data.join("synapse/caps.db"), "private").unwrap();
        config.sandbox.read_deny.push(data.join("staging/denied"));
    }
    let mut policy =
        AccessPolicy::from_config(&config, &storage, vec![home.join("project")], &home);
    policy.mode = aft_engine::access_policy::ApprovalMode::FullAccess;

    fn assert_floor(policy: &AccessPolicy, target: &Path, rule: &str) {
        let target = policy_path(target);
        for operation in [AccessOperation::Read, AccessOperation::Write] {
            assert_eq!(
                policy.decide(operation, &target, false),
                AccessDecision::Deny(aft_engine::access_policy::AccessDenial::Floor),
                "{}",
                target.display()
            );
            let floor = policy
                .capability_floor(operation, GrantKind::File, &target)
                .unwrap();
            assert_eq!(floor.rule.label(), rule, "{}", target.display());
        }
    }

    for data in &data_roots {
        for relative in [
            "staging",
            "staging/motor.current",
            "staging/nested/subc.current",
            "synapse/x",
            "staging/../synapse/x",
            "staging-old/x",
        ] {
            let target = data.join(relative);
            for operation in [AccessOperation::Read, AccessOperation::Write] {
                assert_eq!(
                    policy.decide(operation, &policy_path(&target), false),
                    AccessDecision::Allow,
                    "{}",
                    target.display()
                );
            }
        }
        let declaration = data.join("staging/motor.current");
        for exists in [false, true] {
            if exists {
                std::fs::write(&declaration, "card declaration").unwrap();
            }
            for mode in ["read", "write"] {
                assert!(
                    validate(
                        &json!([{"path":declaration,"mode":mode}]),
                        Some(&policy),
                        None,
                    )
                    .is_ok(),
                    "{mode}, exists={exists}, {}",
                    declaration.display()
                );
            }
        }
        assert_floor(
            &policy,
            &data.join("run/probe.json"),
            "cortexkit_module_data",
        );
        for relative in [
            "synapse/caps.db",
            "staging/../synapse/caps.db",
            "staging/caps.db",
        ] {
            assert_floor(&policy, &data.join(relative), "cortexkit_database");
        }
        assert_floor(
            &policy,
            &data.join("staging/denied"),
            "configured_read_deny",
        );

        #[cfg(unix)]
        {
            let alias = data.join("staging/module-link");
            std::os::unix::fs::symlink(data.join("synapse"), &alias).unwrap();
            assert_floor(&policy, &alias.join("caps.db"), "cortexkit_database");
            assert_floor(&policy, &alias.join("missing.db"), "cortexkit_database");
        }
    }
    assert_floor(&policy, &storage.join("aft.db"), "aft_storage");
    assert_floor(&policy, &connection, "subc_connection");
    assert_floor(&policy, &home.join(".ssh/keys"), "credential_path");
    assert_floor(
        &policy,
        &home.join(".local/state/cortexkit/synapse/x"),
        "cortexkit_module_state",
    );
    assert_floor(
        &policy,
        &home.join("xdg-state/cortexkit/synapse/x"),
        "cortexkit_module_state",
    );

    // A second private floor on the same root still applies to staging.
    std::env::set_var("XDG_STATE_HOME", &xdg);
    let overlapping = AccessPolicy::from_config(&config, &storage, vec![], &home);
    assert_floor(
        &overlapping,
        &data_roots[1].join("staging/other.current"),
        "cortexkit_module_state",
    );

    #[cfg(unix)]
    for data in &data_roots {
        // Resolving the staging root itself must not turn its target into
        // an exempt directory when a later policy snapshot is built.
        std::fs::remove_dir_all(data.join("staging")).unwrap();
        std::os::unix::fs::symlink(data.join("synapse"), data.join("staging")).unwrap();
        let redirected =
            AccessPolicy::from_config(&config, &storage, vec![home.join("project")], &home);
        assert_floor(
            &redirected,
            &data.join("staging/caps.db"),
            "cortexkit_database",
        );
    }
}

#[test]
fn grants_allow_paths_accepts_a_literal_tilde_inside_an_absolute_path() {
    // Windows short names (C:\Users\RUNNER~1) put `~` inside absolute paths.
    let (_dir, ctx, head, _worker) = fixture();
    let target = head.project_root.join("SHORT~1");
    let raw = json!([{"path":target,"mode":"read"}]);
    remote_policy::catalog(catalog_request(raw), &head, &ctx).unwrap();
}

#[test]
fn grants_allow_paths_preflight_fetch_revoke_restart_reclaim() {
    let (dir, ctx, head, worker) = fixture();
    let target = head.project_root.join("shared");
    let raw = json!([{"path":target,"mode":"read"},{"path":target,"mode":"write"}]);
    remote_policy::catalog(catalog_request(raw.clone()), &head, &ctx).unwrap();
    assert!(
        operation(json!({}), "grants.list", &head, &ctx).unwrap()["grants"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(
        operation(json!({"scope":"worker"}), "grants.list", &head, &ctx).unwrap()["grants"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    remote_policy::catalog(catalog_request(raw.clone()), &worker, &ctx).unwrap();
    let granted = operation(json!({"scope":"worker"}), "grants.list", &head, &ctx).unwrap();
    assert_eq!(granted["grants"].as_array().unwrap().len(), 1);
    assert_eq!(granted["grants"][0]["mode"], "write");
    operation(
        json!({"scope":"worker","path":target}),
        "grants.revoke",
        &head,
        &ctx,
    )
    .unwrap();
    let storage = ctx.storage_dir();
    drop(ctx);
    std::fs::remove_dir(&worker.project_root).unwrap();
    std::fs::create_dir(&worker.project_root).unwrap();
    let restarted = context(&worker.project_root, &storage);
    remote_policy::catalog(catalog_request(raw), &worker, &restarted).unwrap();
    remote_policy::catalog(json!({"preset":"worker"}), &worker, &restarted).unwrap();
    assert!(
        operation(json!({}), "grants.list", &worker, &restarted).unwrap()["grants"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let db = restarted.db().unwrap();
    let conn = db.lock().unwrap();
    let policy = policy_for_scope(&conn, &scope_key(&worker), &restarted)
        .unwrap()
        .unwrap();
    assert_eq!(
        policy.decide(AccessOperation::Write, &target, false),
        AccessDecision::Ask
    );
    assert!(dir.path().exists());
}

#[test]
fn grants_allow_paths_atomic_validation_and_named_refusals() {
    let (_dir, ctx, head, worker) = fixture();
    for (bad, reason) in [
        (json!({"path":"relative","mode":"read"}), "not_absolute"),
        (json!({"path":"~/outside","mode":"read"}), "not_absolute"),
        (json!({"path":"/tmp/../outside","mode":"read"}), "malformed"),
        (json!({"path":"/tmp/*","mode":"read"}), "malformed"),
        (json!({"path":"/tmp/outside"}), "malformed"),
        (json!({"path":"/tmp/outside","mode":"execute"}), "malformed"),
        (
            json!({"path":worker.project_root.join("outside"),"mode":"read"}),
            "head_not_held",
        ),
    ] {
        let raw = json!([{"path":head.project_root.join("ok"),"mode":"read"},bad]);
        for caller in [&head, &worker] {
            let error =
                remote_policy::catalog(catalog_request(raw.clone()), caller, &ctx).unwrap_err();
            assert_eq!(error.code, "plan_param_refused");
            assert_eq!(error.detail.as_ref().unwrap()["index"], 1);
            assert_eq!(error.detail.as_ref().unwrap()["param"], "allow_paths");
            assert_eq!(error.detail.as_ref().unwrap()["reason"], reason);
        }
        assert!(
            operation(json!({}), "grants.list", &worker, &ctx).unwrap()["grants"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        let conn = ctx.db().unwrap();
        assert!(store::launch_params(
            &conn.lock().unwrap(),
            &remote_policy::key(&worker, Some("worker")).unwrap()
        )
        .unwrap()
        .is_none());
    }
    assert_eq!(
        validate(&json!({}), None, None)
            .unwrap_err()
            .detail
            .unwrap()["reason"],
        "malformed"
    );
    let oversized = Value::Array(
        (0..65)
            .map(|_| json!({"path":head.project_root,"mode":"read"}))
            .collect(),
    );
    assert_eq!(
        validate(&oversized, None, None)
            .unwrap_err()
            .detail
            .unwrap()["index"],
        64
    );
}

#[test]
fn grants_catalog_refetch_rechecks_head_grant_and_floor() {
    let (_dir, ctx, head, worker) = fixture();
    let target = worker.project_root.join("allowed");
    let grant = AccessGrant {
        path: aft_base::policy_path::policy_path(&target),
        kind: GrantKind::Subtree,
        operation: AccessOperation::Read,
    };
    {
        let db = ctx.db().unwrap();
        store::insert(&db.lock().unwrap(), &scope_key(&head), &grant).unwrap();
    }
    let raw = json!([{"path":target,"mode":"read"}]);
    remote_policy::catalog(catalog_request(raw), &worker, &ctx).unwrap();
    operation(json!({"path":target}), "grants.revoke", &head, &ctx).unwrap();
    let error = remote_policy::catalog(json!({"preset":"worker"}), &worker, &ctx).unwrap_err();
    assert_eq!(error.detail.unwrap()["reason"], "head_not_held");
    ctx.update_config(|config| {
        config
            .sandbox
            .read_deny
            .push(head.project_root.join("secret"))
    });
    register(&head, &ctx).unwrap();
    let error = remote_policy::catalog(
        catalog_request(json!([{"path":head.project_root,"mode":"write"}])),
        &head,
        &ctx,
    )
    .unwrap_err();
    assert_eq!(error.detail.unwrap()["reason"], "denied_floor");
}

#[test]
fn grants_operations_refuse_other_scopes_and_end_drops_grants() {
    let (_dir, ctx, head, worker) = fixture();
    let other = identity(&worker.project_root, "other", "worker", Some("head"));
    register(&other, &ctx).unwrap();
    for op in ["grants.list", "grants.revoke"] {
        for target in ["head", "other", "unknown"] {
            assert_eq!(
                operation(
                    json!({"scope":target,"path":"/tmp/outside"}),
                    op,
                    &worker,
                    &ctx
                )
                .unwrap_err()
                .code,
                "grants_scope_refused"
            );
        }
    }
    assert!(operation(json!({"scope":"worker"}), "grants.list", &head, &ctx).is_ok());
    remote_policy::catalog(
        catalog_request(json!([{"path":head.project_root.join("shared"),"mode":"read"}])),
        &worker,
        &ctx,
    )
    .unwrap();
    {
        let db = ctx.db().unwrap();
        store::end_scope_grants(&db.lock().unwrap(), &scope_key(&worker)).unwrap();
    }
    assert_eq!(
        operation(json!({}), "grants.list", &worker, &ctx)
            .unwrap_err()
            .code,
        "grants_scope_refused"
    );
    let db = ctx.db().unwrap();
    assert!(store::list(&db.lock().unwrap(), &scope_key(&worker))
        .unwrap()
        .is_empty());
}

#[test]
fn grants_policy_reads_revocation_on_the_next_check() {
    let (_dir, ctx, head, worker) = fixture();
    ctx.update_config(|config| {
        config.file_access.outside_project = aft_base::config::OutsideProject::Refuse
    });
    let path = head.project_root.join("shared");
    std::fs::write(&path, "protected").unwrap();
    remote_policy::catalog(
        catalog_request(json!([{"path":path,"mode":"write"}])),
        &worker,
        &ctx,
    )
    .unwrap();
    ctx.update_config(|config| config.project_root = Some(worker.project_root.clone()));
    let _io = crate::fixture_io::enter();
    let _route = aft_engine::access_policy::ask_route_guard(Some(ask_route(&worker)));
    aft_engine::access_policy::with_scope(Some(scope_key(&worker)), || {
        assert_eq!(
            ctx.access_policy("check").unwrap().decide(
                AccessOperation::Read,
                &aft_base::policy_path::policy_path(&path),
                false
            ),
            AccessDecision::Allow
        );
        assert!(ctx.validate_read_path("check", "worker", &path).is_ok());
        operation(json!({"path":path}), "grants.revoke", &worker, &ctx).unwrap();
        assert_eq!(
            ctx.access_policy("check").unwrap().decide(
                AccessOperation::Read,
                &aft_base::policy_path::policy_path(&path),
                false
            ),
            AccessDecision::Deny(AccessDenial::OutsideRoots)
        );
        assert!(ctx.validate_read_path("check", "worker", &path).is_err());
    });
}

fn read_policy_boundary_fixture() -> (
    tempfile::TempDir,
    AppContext,
    RouteIdentity,
    RouteIdentity,
    PathBuf,
    PathBuf,
) {
    let (dir, ctx, head, scope_a) = fixture();
    let root_b = dir.path().join("worker-b");
    std::fs::create_dir(&root_b).unwrap();
    let scope_b = identity(&policy_path(&root_b), "worker-b", "worker", Some("head"));
    register(&scope_b, &ctx).unwrap();
    let path_a = head.project_root.join("grant-a.txt");
    let path_b = head.project_root.join("grant-b.txt");
    std::fs::write(&path_a, "scope A").unwrap();
    std::fs::write(&path_b, "scope B").unwrap();
    for (route, path) in [(&scope_a, &path_a), (&scope_b, &path_b)] {
        remote_policy::catalog(
            catalog_request(json!([{"path":path,"mode":"read"}])),
            route,
            &ctx,
        )
        .unwrap();
    }
    ctx.update_config(|config| {
        config.project_root = Some(scope_a.project_root.clone());
        config.file_access.outside_project = aft_base::config::OutsideProject::Refuse;
    });
    (dir, ctx, scope_a, scope_b, path_a, path_b)
}

fn assert_boundary_grants(
    policy: &aft_engine::access_policy::AccessPolicy,
    allowed: &Path,
    denied: &Path,
    label: &str,
) {
    assert_eq!(
        policy.decide(AccessOperation::Read, &policy_path(allowed), false),
        AccessDecision::Allow,
        "{label}: wrong grants for allowed path {allowed:?}: {:?}",
        policy.grants
    );
    assert_ne!(
        policy.decide(AccessOperation::Read, &policy_path(denied), false),
        AccessDecision::Allow,
        "{label}: inherited another scope's grant for {denied:?}: {:?}",
        policy.grants
    );
}

#[test]
fn read_policy_snapshot_scope_boundary_uses_current_scope_grants() {
    let _storage_override = aft_engine::test_bridge::test_env::without_storage_override();
    let (_dir, ctx, scope_a, scope_b, path_a, path_b) = read_policy_boundary_fixture();
    let id = "same-request-scope-boundary";
    let probe = aft_engine::test_bridge::display_data::context::policy_load_probe::Probe::new(id);
    aft_engine::access_policy::with_scope(Some(scope_key(&scope_a)), || {
        ctx.with_read_policy_snapshot(id, || {
            let policy_a = ctx.access_policy(id).unwrap();
            assert_boundary_grants(&policy_a, &path_a, &path_b, "scope A");
            let initial = probe.counts();
            aft_engine::access_policy::with_scope(Some(scope_key(&scope_b)), || {
                let policy_b = ctx.access_policy(id).unwrap();
                assert_boundary_grants(
                    &policy_b,
                    &path_b,
                    &path_a,
                    "scope B in A's live request cache",
                );
                assert!(probe.counts().policies > initial.policies);
                ctx.with_read_policy_snapshot(id, || {
                    let nested_b = ctx.access_policy(id).unwrap();
                    assert_boundary_grants(&nested_b, &path_b, &path_a, "nested scope B");
                });
                // Dropping the inner cache restores A's entry, not B's authority.
                let after_nested = ctx.access_policy(id).unwrap();
                assert_boundary_grants(
                    &after_nested,
                    &path_b,
                    &path_a,
                    "scope B after nested cache drop",
                );
            });
        });
    });
    // Reusing both identifiers on this thread after the call must start fresh.
    aft_engine::access_policy::with_scope(Some(scope_key(&scope_b)), || {
        let after_call = ctx.access_policy(id).unwrap();
        assert_boundary_grants(&after_call, &path_b, &path_a, "scope B after call return");
    });
}

#[test]
fn read_policy_snapshot_route_generation_rebuilds_changed_grants() {
    let _storage_override = aft_engine::test_bridge::test_env::without_storage_override();
    let (_dir, ctx, scope_a, _scope_b, path_a, path_b) = read_policy_boundary_fixture();
    let id = "same-request-route-boundary";
    aft_engine::access_policy::with_scope(Some(scope_key(&scope_a)), || {
        ctx.with_read_policy_snapshot(id, || {
            assert_boundary_grants(
                &ctx.access_policy(id).unwrap(),
                &path_a,
                &path_b,
                "initial route",
            );
            let generation = aft_engine::access_policy::ask_route_generation();
            {
                let db = ctx.db().unwrap();
                let conn = db.lock().unwrap();
                assert_eq!(
                    aft_engine::db::access_grants::revoke(
                        &conn,
                        &scope_key(&scope_a),
                        &policy_path(&path_a)
                    )
                    .unwrap(),
                    1
                );
                aft_engine::db::access_grants::insert(
                    &conn,
                    &scope_key(&scope_a),
                    &aft_engine::access_policy::AccessGrant {
                        path: policy_path(&path_b),
                        kind: aft_engine::access_policy::GrantKind::File,
                        operation: AccessOperation::Read,
                    },
                )
                .unwrap();
            }
            assert_eq!(
                aft_engine::access_policy::ask_route_generation(),
                generation
            );
            assert_boundary_grants(
                &ctx.access_policy(id).unwrap(),
                &path_a,
                &path_b,
                "same-route snapshot",
            );
            let _route = aft_engine::access_policy::ask_route_guard(Some(
                aft_engine::access_policy::AskRoute::Lowered,
            ));
            assert_ne!(
                aft_engine::access_policy::ask_route_generation(),
                generation
            );
            assert_boundary_grants(
                &ctx.access_policy(id).unwrap(),
                &path_b,
                &path_a,
                "changed route generation",
            );
        });
    });
}

#[test]
fn read_policy_snapshot_nested_scope_does_not_resurrect_revoked_grants() {
    let _storage_override = aft_engine::test_bridge::test_env::without_storage_override();
    let (_dir, ctx, scope_a, scope_b, path_a, path_b) = read_policy_boundary_fixture();
    let id = "same-request-nested-scope-boundary";
    aft_engine::access_policy::with_scope(Some(scope_key(&scope_a)), || {
        ctx.with_read_policy_snapshot(id, || {
            assert_boundary_grants(
                &ctx.access_policy(id).unwrap(),
                &path_a,
                &path_b,
                "outer scope A",
            );
            aft_engine::access_policy::with_scope(Some(scope_key(&scope_b)), || {
                ctx.with_read_policy_snapshot(id, || {
                    assert_boundary_grants(
                        &ctx.access_policy(id).unwrap(),
                        &path_b,
                        &path_a,
                        "inner scope B",
                    );
                    let db = ctx.db().unwrap();
                    let conn = db.lock().unwrap();
                    assert_eq!(
                        aft_engine::db::access_grants::revoke(
                            &conn,
                            &scope_key(&scope_a),
                            &policy_path(&path_a)
                        )
                        .unwrap(),
                        1
                    );
                });
            });
            let after_nested = ctx.access_policy(id).unwrap();
            assert_ne!(
                after_nested.decide(AccessOperation::Read, &policy_path(&path_a), false),
                AccessDecision::Allow,
                "scope A resurrected revoked grants after scope B: {:?}",
                after_nested.grants
            );
            assert_ne!(
                after_nested.decide(AccessOperation::Read, &policy_path(&path_b), false),
                AccessDecision::Allow
            );
        });
    });
}

#[test]
fn grants_ordinary_detach_and_reclamation_keep_standing_capabilities() {
    let (dir, ctx, _head, worker) = fixture();
    let grant = AccessGrant {
        path: aft_base::policy_path::policy_path(&dir.path().join("shared")),
        kind: GrantKind::Subtree,
        operation: AccessOperation::Read,
    };
    {
        let db = ctx.db().unwrap();
        store::insert(&db.lock().unwrap(), &scope_key(&worker), &grant).unwrap();
    }
    let storage = ctx.storage_dir();
    let scope = scope_key(&worker);
    drop(worker);
    drop(ctx);
    std::fs::remove_dir(dir.path().join("worker")).unwrap();
    std::fs::create_dir(dir.path().join("worker")).unwrap();
    let rebound = context(&dir.path().join("worker"), &storage);
    let db = rebound.db().unwrap();
    assert_eq!(
        store::list(&db.lock().unwrap(), &scope).unwrap(),
        vec![grant]
    );
}

#[test]
fn grants_empty_launch_is_materialized_and_cannot_be_widened_on_refetch() {
    let (_dir, ctx, head, worker) = fixture();
    remote_policy::catalog(json!({"preset":"worker"}), &worker, &ctx).unwrap();
    remote_policy::catalog(
        catalog_request(json!([{"path":head.project_root.join("shared"),"mode":"write"}])),
        &worker,
        &ctx,
    )
    .unwrap();
    assert!(
        operation(json!({}), "grants.list", &worker, &ctx).unwrap()["grants"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn grants_deferred_delete_carries_scope() {
    let (_dir, ctx, head, worker) = fixture();
    ctx.backup()
        .lock()
        .set_policy(aft_engine::backup::BackupPolicy {
            enabled: false,
            ..Default::default()
        });
    let target = head.project_root.join("shared");
    std::fs::write(&target, "protected").unwrap();
    remote_policy::catalog(
        catalog_request(json!([{"path":target,"mode":"write"}])),
        &worker,
        &ctx,
    )
    .unwrap();
    ctx.update_config(|config| {
        config.project_root = Some(worker.project_root.clone());
        config.file_access.outside_project = aft_base::config::OutsideProject::Refuse;
    });
    let ctx = Arc::new(ctx);
    let request: RawRequest = serde_json::from_value(
        json!({"id":"deferred-grant","command":"delete_file","session_id":"worker","file":target}),
    )
    .unwrap();
    let _route = aft_engine::access_policy::ask_route_guard(Some(ask_route(&worker)));
    let outcome = aft_engine::access_policy::with_scope(Some(scope_key(&worker)), || {
        aft_tools::commands::delete_file::handle_delete_deferred_with_restriction(
            &request,
            Arc::clone(&ctx),
            false,
        )
    });
    let mut pending = match outcome {
        aft_tools::response_finalize::DispatchOutcome::Deferred(pending) => pending,
        aft_tools::response_finalize::DispatchOutcome::Immediate(response) => {
            panic!("external temp-file delete must defer: {response:?}");
        }
    };
    let deadline = Instant::now() + Duration::from_secs(15);
    let response = loop {
        if let Some(response) = (pending.poll)(&ctx) {
            break response;
        }
        assert!(
            Instant::now() < deadline,
            "deferred delete did not terminate"
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    assert!(response.success, "{}", response.data);
    assert!(!target.exists());
}

#[test]
fn grants_exact_file_authority_reaches_preserved_final_write_checks() {
    let (_dir, ctx, head, worker) = fixture();
    let path = head.project_root.join("file");
    std::fs::write(&path, "protected").unwrap();
    let grant = AccessGrant {
        path: aft_base::policy_path::policy_path(&path),
        kind: GrantKind::File,
        operation: AccessOperation::Write,
    };
    {
        let db = ctx.db().unwrap();
        store::insert(&db.lock().unwrap(), &scope_key(&worker), &grant).unwrap();
    }
    ctx.update_config(|config| {
        config.project_root = Some(worker.project_root.clone());
        config.file_access.outside_project = aft_base::config::OutsideProject::Refuse;
    });
    let _route = aft_engine::access_policy::ask_route_guard(Some(ask_route(&worker)));
    aft_engine::access_policy::with_scope(Some(scope_key(&worker)), || {
        assert!(ctx.validate_write_location("file-check", &path).is_ok());
        assert!(ctx
            .validate_write_location("file-check", &path.with_file_name("sibling"))
            .is_err());
        operation(json!({"path":path}), "grants.revoke", &worker, &ctx).unwrap();
        assert!(ctx.validate_write_location("file-check", &path).is_err());
    });
}

#[test]
fn grants_codemode_run_uses_agent_policy_and_revocation_without_copying() {
    let (_dir, ctx, head, worker) = fixture();
    let path = head.project_root.join("shared");
    std::fs::write(&path, "protected").unwrap();
    let grant = AccessGrant {
        path: aft_base::policy_path::policy_path(&path),
        kind: GrantKind::File,
        operation: AccessOperation::Write,
    };
    let mut run = identity(&worker.project_root, "run", "ephemeral", Some("worker"));
    Arc::get_mut(&mut run.0).unwrap().call_mode = subc_protocol::call_mode::CallMode::Codemode;
    register(&run, &ctx).unwrap();
    ctx.update_config(|config| {
        config.project_root = Some(worker.project_root.clone());
        config.file_access.outside_project = aft_base::config::OutsideProject::Refuse;
    });
    let worker_key = scope_key(&worker);
    let run_key = scope_key(&run);
    assert_ne!(run_key, worker_key);
    let db = ctx.db().unwrap();
    store::insert(&db.lock().unwrap(), &worker_key, &grant).unwrap();
    let _io = crate::fixture_io::enter();
    let _route = aft_engine::access_policy::ask_route_guard(Some(ask_route(&worker)));
    aft_engine::access_policy::with_scope(Some(policy_scope_key(&run)), || {
        assert!(ctx.validate_read_path("run-check", "worker", &path).is_ok());
        operation(json!({"path":path}), "grants.revoke", &worker, &ctx).unwrap();
        assert!(ctx
            .validate_read_path("run-check", "worker", &path)
            .is_err());
    });
    let conn = db.lock().unwrap();
    assert!(store::list(&conn, &run_key).unwrap().is_empty());
    store::insert(&conn, &worker_key, &grant).unwrap();
    store::end_scope_grants(&conn, &run_key).unwrap();
    assert_eq!(store::list(&conn, &worker_key).unwrap(), vec![grant]);
}

#[test]
fn modes_unstored_head_follows_the_setting_but_worker_still_asks() {
    use aft_engine::access_policy::ApprovalMode;
    let (dir, ctx, head, worker) = default_fixture();
    let outside = policy_path(&dir.path().join("outside"));
    let run = identity(&head.project_root, "head-run", "ephemeral", None);
    register(&run, &ctx).unwrap();
    let db = ctx.db().unwrap();
    let conn = db.lock().unwrap();
    for (setting, mode, decision) in [
        (
            OutsideProject::Allow,
            ApprovalMode::FullAccess,
            AccessDecision::Allow,
        ),
        (OutsideProject::Ask, ApprovalMode::Ask, AccessDecision::Ask),
        (
            OutsideProject::Refuse,
            ApprovalMode::Ask,
            AccessDecision::Deny(AccessDenial::OutsideRoots),
        ),
    ] {
        set_outside(&ctx, setting);
        for route in [&head, &run] {
            let key = scope_key(route);
            assert_eq!(store::mode(&conn, &key, setting).unwrap(), mode);
            let policy = policy_for_scope(&conn, &key, &ctx).unwrap().unwrap();
            for operation in [AccessOperation::Read, AccessOperation::Write] {
                assert_eq!(policy.decide(operation, &outside, false), decision);
            }
        }
        assert_eq!(
            store::mode(&conn, &scope_key(&worker), setting).unwrap(),
            ApprovalMode::Ask
        );
    }
    set_outside(&ctx, OutsideProject::Ask);
    assert_eq!(
        policy_for_scope(&conn, &scope_key(&worker), &ctx)
            .unwrap()
            .unwrap()
            .decide(AccessOperation::Read, &outside, false),
        AccessDecision::Ask
    );
    assert!(matches!(
        ask_route(&head),
        aft_engine::access_policy::AskRoute::Consent { .. }
    ));
}

#[test]
fn modes_policy_mapping_keeps_floor_and_read_only_outside_write_limit() {
    use aft_engine::access_policy::ApprovalMode;
    let (dir, ctx, head, worker) = fixture();
    let outside = dir.path().join("outside");
    let secret = worker.project_root.join("secret");
    ctx.update_config(|config| config.sandbox.read_deny.push(secret.clone()));
    register(&worker, &ctx).unwrap();
    let db = ctx.db().unwrap();
    let conn = db.lock().unwrap();
    for mode in [
        ApprovalMode::Ask,
        ApprovalMode::FullAccess,
        ApprovalMode::ReadOnly,
    ] {
        store::set_mode(&conn, &scope_key(&head), mode).unwrap();
        let policy = policy_for_scope(&conn, &scope_key(&worker), &ctx)
            .unwrap()
            .unwrap();
        assert_eq!(policy.mode, mode);
        assert_eq!(
            policy.decide(AccessOperation::Read, &outside, false),
            if mode == ApprovalMode::FullAccess {
                AccessDecision::Allow
            } else {
                AccessDecision::Ask
            }
        );
        assert_eq!(
            policy.decide(AccessOperation::Write, &outside, false),
            match mode {
                ApprovalMode::FullAccess => AccessDecision::Allow,
                ApprovalMode::Ask => AccessDecision::Ask,
                ApprovalMode::ReadOnly => AccessDecision::Deny(AccessDenial::ReadOnly),
            }
        );
        assert_eq!(
            policy.decide(
                AccessOperation::Write,
                &worker.project_root.join("ok"),
                false
            ),
            AccessDecision::Allow
        );
        for operation in [AccessOperation::Read, AccessOperation::Write] {
            assert_eq!(
                policy.decide(operation, &secret, false),
                AccessDecision::Deny(AccessDenial::Floor)
            );
        }
    }
}

#[test]
fn modes_worker_inherits_live_head_until_plan_override_and_survives_restart() {
    use aft_engine::access_policy::ApprovalMode;
    let (_dir, ctx, head, worker) = fixture();
    remote_policy::catalog(
        json!({"preset":"head","params":{"mode":"full-access"}}),
        &head,
        &ctx,
    )
    .unwrap();
    let head_run = identity(&head.project_root, "head-run", "ephemeral", None);
    register(&head_run, &ctx).unwrap();
    // The launching head validates a worker's plan before the worker starts.
    // That validation must not apply the worker's mode to the head itself.
    remote_policy::catalog(
        json!({"preset":"worker","params":{"mode":"read-only"}}),
        &head,
        &ctx,
    )
    .unwrap();
    {
        let db = ctx.db().unwrap();
        let conn = db.lock().unwrap();
        assert_eq!(
            store::mode(&conn, &scope_key(&head), OutsideProject::Ask).unwrap(),
            ApprovalMode::FullAccess
        );
        assert_eq!(
            store::mode(&conn, &scope_key(&head_run), OutsideProject::Ask).unwrap(),
            ApprovalMode::FullAccess
        );
        assert_eq!(
            store::mode(&conn, &scope_key(&worker), OutsideProject::Ask).unwrap(),
            ApprovalMode::FullAccess
        );
    }
    remote_policy::catalog(
        json!({"preset":"head","params":{"mode":"ask"}}),
        &head,
        &ctx,
    )
    .unwrap();
    {
        let db = ctx.db().unwrap();
        assert_eq!(
            store::mode(
                &db.lock().unwrap(),
                &scope_key(&worker),
                OutsideProject::Ask
            )
            .unwrap(),
            ApprovalMode::Ask
        );
    }
    remote_policy::catalog(
        json!({"preset":"worker","params":{"mode":"read-only"}}),
        &worker,
        &ctx,
    )
    .unwrap();
    let storage = ctx.storage_dir();
    drop(ctx);
    let ctx = context(&worker.project_root, &storage);
    remote_policy::catalog(json!({"preset":"worker"}), &worker, &ctx).unwrap();
    let db = ctx.db().unwrap();
    let conn = db.lock().unwrap();
    assert_eq!(
        store::mode(&conn, &scope_key(&worker), OutsideProject::Ask).unwrap(),
        ApprovalMode::ReadOnly
    );
    let run = identity(&worker.project_root, "run", "ephemeral", Some("worker"));
    assert_eq!(
        store::mode(&conn, &policy_scope_key(&run), OutsideProject::Ask).unwrap(),
        ApprovalMode::ReadOnly
    );
    drop(conn);
    assert!(remote_policy::catalog(
        json!({"preset":"worker","params":{"mode":"unsafe"}}),
        &worker,
        &ctx
    )
    .is_err());
}

#[test]
fn modes_full_access_head_holds_outside_allow_paths_except_denied_floor() {
    use aft_engine::access_policy::ApprovalMode;
    let (dir, ctx, head, worker) = allow_fixture();
    let outside = dir.path().join("scratch-checkout");
    std::fs::create_dir(&outside).unwrap();
    let outside = policy_path(&outside);
    let raw = json!([{"path":outside,"mode":"write"}]);
    {
        let db = ctx.db().unwrap();
        assert_eq!(
            store::mode(
                &db.lock().unwrap(),
                &scope_key(&head),
                OutsideProject::Allow
            )
            .unwrap(),
            ApprovalMode::FullAccess
        );
    }
    remote_policy::catalog(catalog_request(raw.clone()), &head, &ctx).unwrap();
    remote_policy::catalog(catalog_request(raw.clone()), &worker, &ctx).unwrap();
    {
        let db = ctx.db().unwrap();
        let conn = db.lock().unwrap();
        let grant = AccessGrant {
            path: outside.clone(),
            kind: GrantKind::Subtree,
            operation: AccessOperation::Write,
        };
        assert_eq!(
            policy_for_scope(&conn, &scope_key(&head), &ctx)
                .unwrap()
                .unwrap()
                .head_policy(&grant),
            HeadPolicy::Allow
        );
        assert_eq!(
            store::list(&conn, &scope_key(&worker)).unwrap(),
            vec![grant]
        );
    }
    ctx.update_config(|config| config.sandbox.read_deny.push(outside.join("secret")));
    register(&head, &ctx).unwrap();
    for caller in [&head, &worker] {
        let refused =
            remote_policy::catalog(catalog_request(raw.clone()), caller, &ctx).unwrap_err();
        assert_eq!(refused.detail.unwrap()["reason"], "denied_floor");
    }
}

/// Windows signs in at a server as soon as something resolves a path there, so a
/// network folder that the head has no permission for is refused by its text.
/// The access time of a link in the path shows whether anything followed it.
#[cfg(target_os = "linux")]
#[test]
fn a_plan_with_a_foreign_network_folder_is_refused_without_a_look() {
    use aft_engine::context::confinement::allow_network_shares;
    use std::os::unix::fs::MetadataExt;

    let (_dir, ctx, head, worker) = fixture();
    let share = tempfile::tempdir_in("/dev/shm").unwrap();
    let folder = share.path().join("folder");
    std::fs::create_dir_all(folder.join(".git")).unwrap();
    let link = share.path().join("link");
    std::os::unix::fs::symlink(&folder, &link).unwrap();
    let old = |seconds| filetime::FileTime::from_unix_time(seconds, 0);
    filetime::set_symlink_file_times(&link, old(1_000_000_000), old(1_100_000_000)).unwrap();
    let named = format!("/{}", link.display());

    // Paths with two leading slashes count as network folders on this thread.
    let _rule = allow_network_shares(aft_base::network_share::Allowance::for_test([]));
    for caller in [&head, &worker] {
        let paths = catalog_request(json!([{"path":named,"mode":"read"}]));
        let refused = remote_policy::catalog(paths, caller, &ctx).unwrap_err();
        assert_eq!(refused.code, "plan_param_refused", "{refused:?}");
        assert_eq!(refused.detail.unwrap()["reason"], "head_not_held");

        let siblings = json!({"preset":"worker","params":{
            "remote_exec":{"enabled":true},"siblings":[named],
        }});
        let refused = remote_policy::catalog(siblings, caller, &ctx).unwrap_err();
        assert!(refused.message.contains(&named), "{refused:?}");
    }
    let visited = std::fs::symlink_metadata(&link).unwrap().atime() != 1_000_000_000;
    assert!(!visited);
}

/// The head may pass on any folder here, so only the spelling can refuse these.
#[cfg(unix)]
#[test]
fn grants_allow_paths_refuse_folders_that_differ_per_process() {
    let (dir, ctx, head, worker) = allow_fixture();
    let me = dir.path().join("me");
    std::os::unix::fs::symlink("/proc/self", &me).unwrap();
    for path in [
        PathBuf::from("/proc/self/cwd"),
        PathBuf::from("/dev/fd"),
        me.join("cwd"),
        // It holds the folders of all processes.
        PathBuf::from("/proc"),
    ] {
        let raw = json!([{"path":path,"mode":"read"}]);
        for caller in [&head, &worker] {
            let refused =
                remote_policy::catalog(catalog_request(raw.clone()), caller, &ctx).unwrap_err();
            assert_eq!(refused.detail.unwrap()["reason"], "malformed", "{path:?}");
        }
    }
    let db = ctx.db().unwrap();
    let saved = store::list(&db.lock().unwrap(), &scope_key(&worker)).unwrap();
    assert_eq!(saved, []);
}

#[cfg(windows)]
#[test]
fn grants_launch_fixture_roots_do_not_contain_windows_verbatim_glob_prefix() {
    let (_dir, _ctx, head, worker) = fixture();
    for root in [&head.project_root, &worker.project_root] {
        assert!(root.is_absolute());
        assert!(
            !root.to_string_lossy().contains('?'),
            "launch paths must be plain: {}",
            root.display()
        );
        assert_eq!(root, &policy_path(root));
    }
}

/// The launch check resolves the head's policy, which probes the filesystem.
/// It must do so with aft.db unlocked, so a slow or stalled filesystem never
/// keeps other routes (such as a flow read of the head's files) from the
/// database.
#[test]
fn grants_catalog_resolves_head_policy_with_database_unlocked() {
    let (_dir, ctx, head, worker) = fixture();
    let target = head.project_root.join("shared");
    let raw = json!([{"path":target,"mode":"read"}]);
    let db = ctx.db().unwrap();
    let probes = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let hook = {
        let probes = probes.clone();
        unlocked_hook::install(move |_| probes.borrow_mut().push(db.try_lock().is_ok()))
    };
    remote_policy::catalog(catalog_request(raw), &worker, &ctx).unwrap();
    drop(hook);
    let probes = probes.borrow();
    assert!(
        !probes.is_empty(),
        "the launch check resolved the head's policy"
    );
    assert!(
        probes.iter().all(|unlocked| *unlocked),
        "aft.db was locked during resolution: {probes:?}"
    );
    let granted = operation(json!({"scope":"worker"}), "grants.list", &head, &ctx).unwrap();
    assert_eq!(granted["grants"].as_array().unwrap().len(), 1, "{granted}");
}

/// A head's standing grant on an outside directory, which the head therefore
/// holds, and a worker launch asking to read that directory. Returns the
/// directory and the launch's `allow_paths`.
fn delegated_launch() -> (
    tempfile::TempDir,
    AppContext,
    RouteIdentity,
    RouteIdentity,
    PathBuf,
    Value,
) {
    let (dir, ctx, head, worker) = fixture();
    let outside = dir.path().join("outside");
    std::fs::create_dir(&outside).unwrap();
    let outside = policy_path(&outside);
    let raw = json!([{"path":outside,"mode":"read"}]);
    {
        let db = ctx.db().unwrap();
        let conn = db.lock().unwrap();
        store::insert(
            &conn,
            &scope_key(&head),
            &AccessGrant {
                path: outside.clone(),
                kind: GrantKind::Subtree,
                operation: AccessOperation::Read,
            },
        )
        .unwrap();
        // Against the head's policy as stored now, the launch is accepted.
        let policy = policy_for_scope(&conn, &scope_key(&head), &ctx)
            .unwrap()
            .unwrap();
        validate(&raw, Some(&policy), None).unwrap();
    }
    (dir, ctx, head, worker, outside, raw)
}

/// Installs a hook that records every unlocked step and, the first time the
/// catalog reaches `at`, runs `change` on the database as a concurrent route
/// would.
fn change_once_at(
    ctx: &AppContext,
    at: unlocked_hook::Point,
    change: impl Fn(&rusqlite::Connection) + 'static,
) -> (
    unlocked_hook::Installed,
    std::rc::Rc<std::cell::RefCell<Vec<unlocked_hook::Point>>>,
) {
    let db = ctx.db().unwrap();
    let points = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let seen = points.clone();
    let hook = unlocked_hook::install(move |point| {
        let first = !seen.borrow().contains(&point);
        seen.borrow_mut().push(point);
        if point == at && first {
            change(&db.lock().unwrap());
        }
    });
    (hook, points)
}

fn revoke_head_grant(head: &RouteIdentity, path: &Path) -> impl Fn(&rusqlite::Connection) {
    let (key, path) = (scope_key(head), path.to_path_buf());
    move |conn| assert_eq!(store::revoke(conn, &key, &path).unwrap(), 1)
}

fn worker_grants(head: &RouteIdentity, ctx: &AppContext) -> Vec<Value> {
    operation(json!({"scope":"worker"}), "grants.list", head, ctx).unwrap()["grants"]
        .as_array()
        .unwrap()
        .clone()
}

fn assert_head_not_held(error: &subc_protocol::ErrorBody, path: &Path) {
    assert_eq!(error.code, "plan_param_refused", "{error:?}");
    let detail = error.detail.as_ref().expect("refusal names the entry");
    assert_eq!(detail["reason"], "head_not_held", "{error:?}");
    assert_eq!(detail["path"], json!(path), "{error:?}");
}

/// The head stops holding the launch's directory while its policy is being
/// resolved. The launch must be judged by the head's new policy: refused, no
/// grant materialized, and the stored launch parameters never read on the
/// strength of the stale snapshot.
#[test]
fn grants_catalog_head_change_during_resolution_refuses_by_the_new_policy() {
    let (_dir, ctx, head, worker, outside, raw) = delegated_launch();
    let (hook, points) = change_once_at(
        &ctx,
        unlocked_hook::Point::Resolve,
        revoke_head_grant(&head, &outside),
    );
    let error = remote_policy::catalog(catalog_request(raw), &worker, &ctx).unwrap_err();
    drop(hook);
    assert_head_not_held(&error, &outside);
    let points = points.borrow();
    assert!(
        points
            .iter()
            .filter(|point| **point == unlocked_hook::Point::Resolve)
            .count()
            >= 2,
        "the changed policy was resolved again: {points:?}"
    );
    assert!(
        !points.contains(&unlocked_hook::Point::LaunchValidation),
        "stored launch parameters were read after a stale validation: {points:?}"
    );
    assert!(worker_grants(&head, &ctx).is_empty());
}

#[test]
fn grants_revived_launch_rechecks_head_changes_after_unlocked_resolution() {
    let (_dir, ctx, head, worker, outside, raw) = delegated_launch();
    remote_policy::catalog(catalog_request(raw), &worker, &ctx).unwrap();
    let revived = at_epoch(&worker, 8);
    let (hook, points) = change_once_at(
        &ctx,
        unlocked_hook::Point::Resolve,
        revoke_head_grant(&head, &outside),
    );
    restore_launch(&revived, &ctx, "worker").unwrap();
    drop(hook);
    let db = ctx.db().unwrap();
    assert!(
        store::list(&db.lock().unwrap(), &scope_key(&revived))
            .unwrap()
            .is_empty(),
        "the stale head snapshot must not install a revoked grant"
    );
    assert!(
        points
            .borrow()
            .iter()
            .filter(|point| **point == unlocked_hook::Point::Resolve)
            .count()
            >= 2,
        "the changed policy must be resolved again"
    );
}

/// The head stops holding the launch's directory after the launch read its
/// stored parameters and before it materializes them. Nothing may be
/// materialized against the stale snapshot; the new policy refuses.
#[test]
fn grants_catalog_head_change_before_materialize_refuses_by_the_new_policy() {
    let (_dir, ctx, head, worker, outside, raw) = delegated_launch();
    let (hook, points) = change_once_at(
        &ctx,
        unlocked_hook::Point::LaunchValidation,
        revoke_head_grant(&head, &outside),
    );
    let error = remote_policy::catalog(catalog_request(raw), &worker, &ctx).unwrap_err();
    drop(hook);
    assert_head_not_held(&error, &outside);
    let points = points.borrow();
    assert!(
        points
            .iter()
            .filter(|point| **point == unlocked_hook::Point::Resolve)
            .count()
            >= 2,
        "the changed policy was resolved again: {points:?}"
    );
    assert!(worker_grants(&head, &ctx).is_empty());
}

/// Another launch of the same worker scope stores different parameters
/// between this launch's read of them and its materialize step. This launch
/// must then validate the stored parameters, not the ones it read earlier:
/// here the stored ones name a path the head does not hold, so it refuses
/// and names that path.
#[test]
fn grants_catalog_validates_params_stored_by_a_concurrent_launch() {
    let (dir, ctx, head, worker, _outside, raw) = delegated_launch();
    let unheld = policy_path(&dir.path().join("unheld"));
    let key = launch_key(&worker, "worker").unwrap();
    let other = json!([{"path":unheld,"mode":"read"}]);
    let (hook, _points) =
        change_once_at(&ctx, unlocked_hook::Point::LaunchValidation, move |conn| {
            store::materialize(conn, &key, &other, &[]).unwrap()
        });
    let error = remote_policy::catalog(catalog_request(raw), &worker, &ctx).unwrap_err();
    drop(hook);
    assert_head_not_held(&error, &unheld);
    assert!(worker_grants(&head, &ctx).is_empty());
}
use aft_engine::test_bridge::display_data::AppContextTestExt as _;
