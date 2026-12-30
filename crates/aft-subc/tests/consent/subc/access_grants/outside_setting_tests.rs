//! What `file_access.outside_project` means for each kind of session under
//! the CortexKit service, where a session's calls run under its scope.
use super::*;
use aft_engine::access_policy::{ApprovalMode, ACCESS_ASK_REQUIRED, PERMISSION_ASK_UNAVAILABLE};

/// The refusal code of a file tool's path check on `route`, or `None` when
/// the tool may go ahead. The test's own folders lie in the temporary folder,
/// which a main agent may use; here they are ordinary folders.
fn file_check(
    ctx: &AppContext,
    route: &RouteIdentity,
    path: &Path,
    operation: AccessOperation,
) -> Option<String> {
    file_check_with_temp(ctx, route, path, operation, Vec::new())
}

fn file_check_with_temp(
    ctx: &AppContext,
    route: &RouteIdentity,
    path: &Path,
    operation: AccessOperation,
    temp: Vec<PathBuf>,
) -> Option<String> {
    let _temp = aft_engine::access_policy::temp::override_roots_for_test(temp);
    let _io = crate::fixture_io::enter();
    let read = operation == AccessOperation::Read;
    let result = call_policy::with_tool_call_policy(
        ctx,
        route,
        "outside-setting",
        ask_route(route),
        route.trust,
        if read { "read" } else { "write" },
        json!({}),
        |_| {
            if read {
                ctx.validate_read_path("outside-setting", &route.session, path)
            } else {
                ctx.validate_path("outside-setting", path)
            }
        },
        |outer| outer.and_then(|inner| inner),
    );
    result
        .err()
        .map(|error| error.data["code"].as_str().unwrap().to_owned())
}

/// `allow` counts for the head only. Its worker's file tools still ask before
/// they leave the worker's checkout, also for the project's main checkout.
#[test]
fn worker_file_tools_ask_outside_their_checkout_under_allow() {
    let dir = tempfile::tempdir().unwrap();
    let base = policy_path(dir.path());
    let (main, own, other) = (
        base.join("main"),
        base.join("worktrees/repo/own"),
        base.join("worktrees/repo/other"),
    );
    for folder in [&main, &own, &other] {
        std::fs::create_dir_all(folder).unwrap();
        std::fs::write(folder.join("file.txt"), "fixture").unwrap();
    }
    let ctx = context(&own, &base.join("store"));
    let head = identity(&main, "head", "head", None);
    let worker = identity(&own, "worker", "worker", Some("head"));
    set_outside(&ctx, OutsideProject::Allow);
    for route in [&head, &worker] {
        register(route, &ctx).unwrap();
    }
    for setting in [OutsideProject::Allow, OutsideProject::Ask] {
        set_outside(&ctx, setting);
        for operation in [AccessOperation::Read, AccessOperation::Write] {
            for folder in [&main, &other] {
                let path = folder.join("file.txt");
                assert_eq!(
                    file_check(&ctx, &worker, &path, operation).as_deref(),
                    Some(ACCESS_ASK_REQUIRED),
                    "{setting:?}"
                );
            }
            let expected = (setting == OutsideProject::Ask).then_some(ACCESS_ASK_REQUIRED);
            let path = other.join("file.txt");
            assert_eq!(
                file_check(&ctx, &head, &path, operation).as_deref(),
                expected
            );
        }
    }
}

/// A worker's limits come from the daemon's stamp on its calls. When the registration
/// that writes its database rows failed, in whole or in part, it still asks
/// outside its checkout and can't change files that run later.
#[test]
fn a_worker_whose_registration_failed_keeps_its_limits() {
    let (dir, ctx, head, worker) = allow_fixture();
    ctx.update_config(|config| {
        config.project_root = Some(worker.project_root.clone());
        config.sandbox.profile.worker = aft_base::config::SandboxMode::Strict;
    });
    let outside = policy_path(dir.path()).join("outside.txt");
    std::fs::write(&outside, "fixture").unwrap();
    let inside = worker.project_root.join("file.txt");
    let control = worker.project_root.join(".envrc");
    for table in [None, Some("access_scope_agents"), Some("access_scopes")] {
        if let Some(table) = table {
            let db = ctx.db().unwrap();
            let sql = format!("DELETE FROM {table} WHERE scope_ref='worker'");
            assert_eq!(db.lock().unwrap().execute(&sql, []).unwrap(), 1);
        }
        for operation in BOTH {
            assert_eq!(
                file_check(&ctx, &worker, &outside, operation).as_deref(),
                Some(ACCESS_ASK_REQUIRED),
                "{table:?}"
            );
            assert_eq!(file_check(&ctx, &head, &outside, operation), None);
        }
        let write = AccessOperation::Write;
        assert_eq!(
            file_check(&ctx, &worker, &control, write).as_deref(),
            Some("access_project_control"),
            "{table:?}"
        );
        assert_eq!(file_check(&ctx, &worker, &inside, write), None);
        assert_eq!(file_check(&ctx, &head, &control, write), None);
    }
}

/// A parent link names a session, not its kind. A parent without a row that
/// says it is a main agent gets nothing that the setting gives main agents.
#[test]
fn a_parent_without_its_role_row_gets_nothing_from_allow() {
    let (dir, ctx, head, _) = allow_fixture();
    let grant = subtree(
        &policy_path(dir.path()).join("elsewhere"),
        AccessOperation::Read,
    );
    let decide = || {
        let policy = policy_for_scope(&ctx.db().unwrap().lock().unwrap(), &scope_key(&head), &ctx);
        policy.unwrap().unwrap().head_policy(&grant)
    };
    assert_eq!(decide(), HeadPolicy::Allow);
    ctx.db()
        .unwrap()
        .lock()
        .unwrap()
        .execute("DELETE FROM access_scope_agents WHERE scope_ref='head'", [])
        .unwrap();
    let policy = policy_for_scope(&ctx.db().unwrap().lock().unwrap(), &scope_key(&head), &ctx);
    assert_eq!(policy.unwrap().unwrap().outside, AccessDecision::Ask);
    assert_eq!(decide(), HeadPolicy::NotHeld);
}

/// Files that a call opens later are judged by the call's record. `allow`
/// counts there for main agents only, as for the paths the call names.
#[test]
fn the_record_of_a_workers_call_does_not_open_what_only_heads_may() {
    use aft_base::call_places::CallPlaces;

    let (dir, ctx, head, worker) = allow_fixture();
    let outside = policy_path(dir.path()).join("outside.txt");
    std::fs::write(&outside, "fixture").unwrap();
    for (route, opens) in [(&head, true), (&worker, false)] {
        ctx.update_config(|config| config.project_root = Some(route.project_root.clone()));
        let named = route.project_root.join("link.txt");
        let admits = call_policy::with_tool_call_policy(
            &ctx,
            route,
            "record",
            ask_route(route),
            route.trust,
            "read",
            json!({}),
            |_| {
                let call = aft_engine::context::confinement::judged_call().unwrap();
                assert!(call.admits_read(&named, &named));
                call.admits_read(&named, &outside)
            },
            |admits| admits.unwrap(),
        );
        assert_eq!(admits, opens, "{}", route.session);
    }
}

const BOTH: [AccessOperation; 2] = [AccessOperation::Read, AccessOperation::Write];

fn subtree(path: &Path, operation: AccessOperation) -> AccessGrant {
    AccessGrant {
        path: path.to_path_buf(),
        kind: GrantKind::Subtree,
        operation,
    }
}

/// How the folder question of a shell command fares on `route`: the number of
/// questions left, or the code of its refusal.
fn bash_check(ctx: &AppContext, route: &RouteIdentity, path: &Path) -> Result<usize, String> {
    let mut asks = vec![aft_engine::bash_permissions::PermissionAsk {
        kind: aft_engine::bash_permissions::PermissionKind::ExternalDirectory,
        patterns: vec![path.display().to_string()],
        always: vec![path.display().to_string()],
        reason: None,
        unreadable: false,
        directories: None,
        copy_budget_only: false,
        targets: vec![AccessGrant {
            path: path.to_path_buf(),
            kind: GrantKind::File,
            operation: AccessOperation::Write,
        }],
    }];
    let _io = crate::fixture_io::enter();
    call_policy::with_tool_call_policy(
        ctx,
        route,
        "outside-setting",
        ask_route(route),
        route.trust,
        "bash",
        json!({}),
        |_| ctx.filter_bash_outside_asks("outside-setting", &mut asks, true),
        |outer| outer.and_then(|inner| inner),
    )
    .map_err(|error| error.data["code"].as_str().unwrap().to_owned())?;
    Ok(asks.len())
}

#[test]
fn unstored_head_and_its_run_follow_the_setting_in_file_tools_and_bash() {
    let (dir, ctx, head, _) = default_fixture();
    let outside = policy_path(dir.path()).join("outside.txt");
    std::fs::write(&outside, "fixture").unwrap();
    let run = basal_session_run(&head, false);
    // The head stays bound: nothing registers its scope again in between.
    for (setting, head_code, run_code, bash) in [
        (OutsideProject::Allow, None, None, Ok(0)),
        (
            OutsideProject::AskToChange,
            Some(ACCESS_ASK_REQUIRED),
            Some(PERMISSION_ASK_UNAVAILABLE),
            Ok(1),
        ),
        (
            OutsideProject::Ask,
            Some(ACCESS_ASK_REQUIRED),
            Some(PERMISSION_ASK_UNAVAILABLE),
            Ok(1),
        ),
        (
            OutsideProject::Refuse,
            Some("path_outside_root"),
            Some("path_outside_root"),
            Err("path_outside_root".to_owned()),
        ),
        (OutsideProject::Allow, None, None, Ok(0)),
    ] {
        set_outside(&ctx, setting);
        for operation in BOTH {
            let (head_code, run_code) =
                if setting == OutsideProject::AskToChange && operation == AccessOperation::Read {
                    (None, None)
                } else {
                    (head_code, run_code)
                };
            let code = file_check(&ctx, &head, &outside, operation);
            assert_eq!(code.as_deref(), head_code, "{setting:?} {operation:?}");
            let code = file_check(&ctx, &run, &outside, operation);
            assert_eq!(code.as_deref(), run_code, "{setting:?} {operation:?}");
            // The project itself never depends on the setting.
            let inside = head.project_root.join("inside.txt");
            std::fs::write(&inside, "fixture").unwrap();
            assert_eq!(file_check(&ctx, &head, &inside, operation), None);
        }
        assert_eq!(bash_check(&ctx, &head, &outside), bash, "{setting:?}");
    }
}

#[test]
fn a_mode_stored_for_the_head_wins_over_the_setting() {
    let (dir, ctx, head, _) = default_fixture();
    let outside = policy_path(dir.path()).join("outside.txt");
    std::fs::write(&outside, "fixture").unwrap();
    let db = ctx.db().unwrap();
    let hand_over = |ctx: &AppContext| {
        policy_for_scope(&db.lock().unwrap(), &scope_key(&head), ctx)
            .unwrap()
            .unwrap()
            .head_policy(&subtree(&outside, AccessOperation::Read))
    };
    set_outside(&ctx, OutsideProject::AskToChange);
    assert_eq!(hand_over(&ctx), HeadPolicy::NotHeld);
    for (stored, setting, code, held) in [
        (
            ApprovalMode::FullAccess,
            OutsideProject::Ask,
            None,
            HeadPolicy::Allow,
        ),
        // `allow` passes a named path, but a stored `ask` holds no folder that
        // the head could hand over.
        (
            ApprovalMode::Ask,
            OutsideProject::Allow,
            None,
            HeadPolicy::NotHeld,
        ),
        (
            ApprovalMode::ReadOnly,
            OutsideProject::Ask,
            Some("access_read_only"),
            HeadPolicy::NotHeld,
        ),
    ] {
        store::set_mode(&db.lock().unwrap(), &scope_key(&head), stored).unwrap();
        set_outside(&ctx, setting);
        assert_eq!(
            file_check(&ctx, &head, &outside, AccessOperation::Write).as_deref(),
            code,
            "{stored:?} {setting:?}"
        );
        assert_eq!(hand_over(&ctx), held, "{stored:?} {setting:?}");
    }
}

/// The head's stored scope still names the setting of its last bind. A change
/// must count for the very next launch, in both directions.
#[test]
fn handing_a_folder_to_a_worker_follows_a_live_change_of_the_setting() {
    let (dir, ctx, head, worker) = allow_fixture();
    let outside = policy_path(&dir.path().join("outside"));
    std::fs::create_dir(&outside).unwrap();
    register(&head, &ctx).unwrap();
    let raw = json!([{"path":outside,"mode":"read"}]);
    let launch = |epoch| {
        remote_policy::catalog(
            catalog_request(raw.clone()),
            &at_epoch(&worker, epoch),
            &ctx,
        )
    };
    launch(20).unwrap();
    set_outside(&ctx, OutsideProject::Ask);
    assert_head_not_held(&launch(21).unwrap_err(), &outside);
    set_outside(&ctx, OutsideProject::Allow);
    launch(22).unwrap();
    set_outside(&ctx, OutsideProject::Ask);
    let db = ctx.db().unwrap();
    store::insert(
        &db.lock().unwrap(),
        &scope_key(&head),
        &subtree(&outside, AccessOperation::Read),
    )
    .unwrap();
    launch(23).unwrap();
}

#[test]
fn sessions_that_cannot_ask_refuse_at_once_under_ask() {
    let (dir, ctx, head, _) = default_fixture();
    let outside = policy_path(dir.path()).join("outside.txt");
    std::fs::write(&outside, "fixture").unwrap();
    set_outside(&ctx, OutsideProject::Ask);
    let changed = |change: &dyn Fn(&mut RouteIdentityData)| {
        let mut data = copied_identity(&head);
        change(&mut data);
        RouteIdentity::new(Arc::new(data))
    };
    // A page shown in the rich UI, and a session without a scope stamp on a
    // host that shows no questions.
    let no_scope = changed(&|data| data.scope = None);
    for route in [with_carrier(&head, "reserved:occipital"), no_scope] {
        for operation in BOTH {
            assert_eq!(
                file_check(&ctx, &route, &outside, operation).as_deref(),
                Some("path_outside_root")
            );
        }
    }
    // Without an agent id the stamp still names a head, so the person gets
    // the ordinary card.
    let nameless = changed(&|data| data.scope.as_mut().unwrap().attributes.agent_id = None);
    register(&nameless, &ctx).unwrap();
    assert_eq!(
        file_check(&ctx, &nameless, &outside, AccessOperation::Read).as_deref(),
        Some(ACCESS_ASK_REQUIRED)
    );
}

#[test]
fn only_a_worker_is_told_about_its_worktree() {
    let (dir, ctx, head, worker) = default_fixture();
    let _temp = aft_engine::access_policy::temp::override_roots_for_test(Vec::new());
    let outside = policy_path(dir.path()).join("outside.txt");
    std::fs::write(&outside, "fixture").unwrap();
    set_outside(&ctx, OutsideProject::Ask);
    for (route, reason) in [
        (&head, "needs outside-access permission"),
        (
            &worker,
            "is outside this worker's worktree and needs permission",
        ),
    ] {
        let _io = crate::fixture_io::enter();
        let refused = call_policy::with_tool_call_policy(
            &ctx,
            route,
            "outside-setting",
            ask_route(route),
            route.trust,
            "read",
            json!({}),
            |_| ctx.validate_read_path("outside-setting", &route.session, &outside),
            |outer| outer.and_then(|inner| inner),
        )
        .unwrap_err();
        assert_eq!(
            refused.data["message"],
            format!("path '{}' {reason}", outside.display())
        );
    }
}

#[test]
fn a_head_under_ask_keeps_what_other_rules_open_to_it() {
    let (dir, ctx, head, _) = default_fixture();
    let base = policy_path(dir.path());
    set_outside(&ctx, OutsideProject::Ask);
    let (approved, other, closed) = (
        base.join("approved"),
        base.join("other"),
        base.join("approved/closed.txt"),
    );
    for folder in [&approved, &other] {
        std::fs::create_dir(folder).unwrap();
        std::fs::write(folder.join("file.txt"), "fixture").unwrap();
    }
    std::fs::write(&closed, "fixture").unwrap();
    ctx.update_config(|config| config.sandbox.read_deny = vec![closed.clone()]);
    // An "always" answer to a card is a saved grant of the head's scope.
    store::insert(
        &ctx.db().unwrap().lock().unwrap(),
        &scope_key(&head),
        &subtree(&approved, AccessOperation::Read),
    )
    .unwrap();
    let run = basal_session_run(&head, false);
    let file = approved.join("file.txt");
    for route in [&head, &run] {
        assert_eq!(file_check(&ctx, route, &file, AccessOperation::Read), None);
        assert_eq!(
            file_check(&ctx, route, &closed, AccessOperation::Read).as_deref(),
            Some("denied_floor")
        );
    }
    for (path, operation) in [
        (&file, AccessOperation::Write),
        (&other.join("file.txt"), AccessOperation::Read),
    ] {
        assert_eq!(
            file_check(&ctx, &head, path, operation).as_deref(),
            Some(ACCESS_ASK_REQUIRED)
        );
    }
}

#[test]
fn refused_hand_over_tells_the_head_how_to_get_the_folder() {
    let (dir, ctx, head, worker) = default_fixture();
    let outside = policy_path(&dir.path().join("outside"));
    std::fs::create_dir(&outside).unwrap();
    let refusal = |mode: &str| {
        let raw = json!([{"path":outside,"mode":mode}]);
        let error = remote_policy::catalog(catalog_request(raw), &worker, &ctx).unwrap_err();
        assert_head_not_held(&error, &outside);
        error.message
    };
    set_outside(&ctx, OutsideProject::Ask);
    assert_eq!(refusal("read"), "allow_paths[0]: head_not_held. You don't have read access to this folder yourself, so you can't give it to a worker. Read something in it first. The person can then allow the folder on the permission card until your session ends. Then launch the worker again. If no card appears, launch the worker without this folder: the worker can ask for it itself.");
    assert_eq!(refusal("write"), "allow_paths[0]: head_not_held. You don't have write access to this folder yourself, so you can't give it to a worker. Make a change in it yourself first. The person can then allow the folder on the permission card until your session ends. Then launch the worker again. If no card appears, launch the worker without this folder: the worker can ask for it itself.");
    set_outside(&ctx, OutsideProject::Refuse);
    for access in ["read", "write"] {
        assert_eq!(refusal(access), format!("allow_paths[0]: head_not_held. You don't have {access} access to this folder yourself, so you can't give it to a worker. The person's settings don't allow access outside the project."));
    }
    // A stored read-only mode gets no card for a change.
    store::set_mode(
        &ctx.db().unwrap().lock().unwrap(),
        &scope_key(&head),
        ApprovalMode::ReadOnly,
    )
    .unwrap();
    assert_eq!(refusal("write"), "allow_paths[0]: head_not_held. You don't have write access to this folder yourself, so you can't give it to a worker.");
}

#[test]
fn head_uses_the_temporary_folder_under_ask_with_the_plugins_guards() {
    let (dir, ctx, head, worker) = default_fixture();
    let base = policy_path(dir.path());
    let temp = base.join("temp");
    std::fs::create_dir(&temp).unwrap();
    let outside = base.join("outside.txt");
    std::fs::write(&outside, "fixture").unwrap();
    let file = temp.join("notes.txt");
    std::fs::write(&file, "fixture").unwrap();
    let database = temp.join("state.sqlite");
    std::fs::write(&database, "fixture").unwrap();
    let linked = temp.join("linked.txt");
    std::fs::hard_link(&outside, &linked).unwrap();
    let check = |route: &RouteIdentity, path: &Path, operation| {
        file_check_with_temp(&ctx, route, path, operation, vec![temp.clone()])
    };
    let run = basal_session_run(&head, false);
    let mut flow = copied_identity(&head);
    flow.scope.as_mut().unwrap().attributes.flow_id = Some("flow".into());
    let flow = RouteIdentity::new(Arc::new(flow));
    let untrusted = {
        let mut data = copied_identity(&head);
        data.trust = BindTrust::Untrusted;
        RouteIdentity::new(Arc::new(data))
    };
    set_outside(&ctx, OutsideProject::Ask);
    for operation in BOTH {
        for route in [&head, &run] {
            assert_eq!(check(route, &file, operation), None);
            assert_eq!(check(route, &temp.join("new.txt"), operation), None);
        }
        for guarded in [&database, &linked] {
            assert_eq!(
                check(&head, guarded, operation).as_deref(),
                Some("unsafe_temp_path"),
                "{guarded:?}"
            );
        }
        for route in [&worker, &flow] {
            assert_eq!(
                check(route, &file, operation).as_deref(),
                Some(ACCESS_ASK_REQUIRED)
            );
        }
        assert_eq!(
            check(&untrusted, &file, operation).as_deref(),
            Some("path_outside_root")
        );
        assert_eq!(
            check(&head, &outside, operation).as_deref(),
            Some(ACCESS_ASK_REQUIRED)
        );
    }
    #[cfg(unix)]
    {
        let link = temp.join("link.txt");
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        for operation in BOTH {
            assert_eq!(
                check(&head, &link, operation).as_deref(),
                Some(ACCESS_ASK_REQUIRED),
                "the place a link leads to counts"
            );
        }
    }
    // The allowance is for the head's own file tools, not for its workers.
    let raw = json!([{"path":temp,"mode":"read"}]);
    let _temp = aft_engine::access_policy::temp::override_roots_for_test(vec![temp.clone()]);
    let refused = remote_policy::catalog(catalog_request(raw), &worker, &ctx).unwrap_err();
    assert_head_not_held(&refused, &temp);
    set_outside(&ctx, OutsideProject::Refuse);
    for operation in BOTH {
        assert_eq!(
            check(&head, &file, operation).as_deref(),
            Some("path_outside_root")
        );
    }
}

/// A project and a permission stay as they were for a head whose folders lie
/// in the temporary folder: the temp guards judge only what they alone open.
#[test]
fn temp_guards_leave_a_heads_project_and_permissions_alone() {
    let (dir, ctx, head, _) = default_fixture();
    let base = policy_path(dir.path());
    let approved = base.join("approved");
    std::fs::create_dir(&approved).unwrap();
    store::insert(
        &ctx.db().unwrap().lock().unwrap(),
        &scope_key(&head),
        &subtree(&approved, AccessOperation::Write),
    )
    .unwrap();
    set_outside(&ctx, OutsideProject::Ask);
    for folder in [&head.project_root, &approved] {
        let file = folder.join("source.txt");
        std::fs::write(&file, "fixture").unwrap();
        std::fs::hard_link(&file, folder.join("second.txt")).unwrap();
        for operation in BOTH {
            assert_eq!(
                file_check_with_temp(&ctx, &head, &file, operation, vec![base.clone()]),
                None,
                "{folder:?} {operation:?}"
            );
        }
    }
}

/// Publish `folders` as the approved folders of `session`'s project.
fn approve_folders(ctx: &AppContext, root: &Path, session: &str, folders: &[&Path]) {
    let mut readers = aft_engine::context::external_checkouts::ProjectFolderReaders::default();
    for folder in folders {
        let identity = aft_base::dir_identity::dir_identity(folder).unwrap();
        readers.record_approved(root, session, folder, identity);
    }
    ctx.app().publish_project_folder_readers(readers);
}

#[test]
fn head_reads_its_projects_approved_folders_under_ask() {
    let (dir, ctx, head, worker) = default_fixture();
    set_outside(&ctx, OutsideProject::Ask);
    let base = policy_path(dir.path());
    let library = base.join("library");
    std::fs::create_dir(&library).unwrap();
    let file = library.join("source.txt");
    let closed = library.join("closed.txt");
    let other = base.join("other.txt");
    for path in [&file, &closed, &other] {
        std::fs::write(path, "fixture").unwrap();
    }
    ctx.set_canonical_cache_root(head.project_root.clone());
    approve_folders(&ctx, &head.project_root, &head.session, &[&library]);
    ctx.update_config(|config| config.sandbox.read_deny = vec![closed.clone()]);
    let read =
        |route: &RouteIdentity, path: &Path| file_check(&ctx, route, path, AccessOperation::Read);
    let changed = |change: &dyn Fn(&mut RouteIdentityData)| {
        let mut data = copied_identity(&head);
        change(&mut data);
        RouteIdentity::new(Arc::new(data))
    };
    let ask = Some(ACCESS_ASK_REQUIRED.to_owned());

    assert_eq!(read(&head, &file), None);
    assert_eq!(read(&basal_session_run(&head, false), &file), None);
    assert_eq!(read(&head, &other), ask);
    assert_eq!(read(&head, &closed).as_deref(), Some("denied_floor"));
    assert_eq!(file_check(&ctx, &head, &file, AccessOperation::Write), ask);
    assert_eq!(bash_check(&ctx, &head, &file), Ok(1));
    let raw = json!([{"path":library,"mode":"read"}]);
    let refused = remote_policy::catalog(catalog_request(raw), &worker, &ctx).unwrap_err();
    assert_head_not_held(&refused, &library);

    // The folders belong to one session's project: not to its worker, a flow,
    // an untrusted connection, or a session whose project doesn't have them.
    assert_eq!(read(&worker, &file), ask);
    let flow = changed(&|data| {
        data.scope.as_mut().unwrap().attributes.flow_id = Some("flow".into());
    });
    assert_eq!(read(&flow, &file), ask);
    let untrusted = changed(&|data| data.trust = BindTrust::Untrusted);
    assert_eq!(
        read(&untrusted, &file).as_deref(),
        Some("path_outside_root")
    );
    let elsewhere = changed(&|data| data.session = "other-session".into());
    assert_eq!(read(&elsewhere, &file), ask);

    set_outside(&ctx, OutsideProject::Refuse);
    assert_eq!(read(&head, &file).as_deref(), Some("path_outside_root"));
    set_outside(&ctx, OutsideProject::Ask);

    // The session stays open while its folder is replaced, approved again and
    // taken out of the project.
    std::fs::rename(&library, base.join("moved")).unwrap();
    std::fs::create_dir(&library).unwrap();
    std::fs::write(&file, "another folder").unwrap();
    assert_eq!(read(&head, &file), ask);
    approve_folders(&ctx, &head.project_root, &head.session, &[&library]);
    assert_eq!(read(&head, &file), None);
    approve_folders(&ctx, &head.project_root, &head.session, &[]);
    assert_eq!(read(&head, &file), ask);
}
