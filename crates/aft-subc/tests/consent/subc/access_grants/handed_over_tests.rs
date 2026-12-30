//! A folder that a head hands to its worker under its own policy counts only
//! while the head's present policy opens it.
use super::*;
use aft_engine::access_policy::{ApprovalMode, ACCESS_ASK_REQUIRED};
use aft_engine::db::access_grant_rows::GrantSource;

const BOTH: [AccessOperation; 2] = [AccessOperation::Read, AccessOperation::Write];

/// The refusal codes of a read and a write of `path` by a file tool on
/// `route`. The test's folders lie in the temporary folder, which must not
/// open them here.
fn check(ctx: &AppContext, route: &RouteIdentity, path: &Path) -> [Option<String>; 2] {
    let _temp = aft_engine::access_policy::temp::override_roots_for_test(Vec::new());
    let _io = crate::fixture_io::enter();
    BOTH.map(|operation| {
        call_policy::with_tool_call_policy(
            ctx,
            route,
            "handed-over",
            ask_route(route),
            route.trust,
            "handed-over",
            json!({}),
            |_| match operation {
                AccessOperation::Read => {
                    ctx.validate_read_path("handed-over", &route.session, path)
                }
                AccessOperation::Write => ctx.validate_path("handed-over", path),
            },
            |outer| outer.and_then(|inner| inner),
        )
        .err()
        .map(|error| error.data["code"].as_str().unwrap().to_owned())
    })
}

/// The folders that the worker's sandboxed shell may change.
fn shell_writes(ctx: &AppContext, route: &RouteIdentity) -> Vec<PathBuf> {
    policy_for_scope(&ctx.db().unwrap().lock().unwrap(), &scope_key(route), ctx)
        .unwrap()
        .unwrap()
        .shell_grants(AccessOperation::Write)
}

fn save(ctx: &AppContext, route: &RouteIdentity, grant: &AccessGrant, source: GrantSource) {
    let db = ctx.db().unwrap();
    let conn = db.lock().unwrap();
    store::insert_with_source(&conn, &scope_key(route), grant, None, Some(source)).unwrap();
}

fn folder(base: &Path, name: &str) -> (PathBuf, PathBuf) {
    let folder = policy_path(&base.join(name));
    std::fs::create_dir(&folder).unwrap();
    let file = folder.join("file.txt");
    std::fs::write(&file, "fixture").unwrap();
    (folder, file)
}

fn launch(ctx: &AppContext, worker: &RouteIdentity, folder: &Path) {
    let raw = json!([{"path":folder,"mode":"write"}]);
    remote_policy::catalog(catalog_request(raw), worker, ctx).unwrap();
}

fn refused(code: &str) -> [Option<String>; 2] {
    [Some(code.to_owned()), Some(code.to_owned())]
}

#[test]
fn a_folder_handed_over_under_allow_follows_the_setting() {
    let (dir, ctx, head, worker) = allow_fixture();
    let (outside, file) = folder(dir.path(), "outside");
    launch(&ctx, &worker, &outside);
    for (setting, codes, shell) in [
        (OutsideProject::Refuse, refused("path_outside_root"), vec![]),
        (OutsideProject::Allow, [None, None], vec![outside.clone()]),
        (OutsideProject::Ask, refused(ACCESS_ASK_REQUIRED), vec![]),
    ] {
        set_outside(&ctx, setting);
        assert_eq!(check(&ctx, &worker, &file), codes, "{setting:?}");
        assert_eq!(shell_writes(&ctx, &worker), shell, "{setting:?}");
    }
    // The head gets the folder back from the person, for reading only.
    let read = AccessGrant {
        path: outside.clone(),
        kind: GrantKind::Subtree,
        operation: AccessOperation::Read,
    };
    save(&ctx, &head, &read, GrantSource::Person);
    assert_eq!(
        check(&ctx, &worker, &file),
        refused(ACCESS_ASK_REQUIRED),
        "the worker was given the folder for writing"
    );
    let write = AccessGrant {
        operation: AccessOperation::Write,
        ..read
    };
    save(&ctx, &head, &write, GrantSource::Person);
    assert_eq!(check(&ctx, &worker, &file), [None, None]);
    // The Permissions page still lists the folder, so it can be removed.
    let saved = store::list(&ctx.db().unwrap().lock().unwrap(), &scope_key(&worker)).unwrap();
    assert_eq!(saved, [write]);
}

#[cfg(unix)]
#[test]
fn shared_temp_root_permission_does_not_keep_a_worker_handover_alive() {
    let (_dir, ctx, head, worker) = allow_fixture();
    let root = policy_path(Path::new("/tmp"));
    let temp = tempfile::tempdir_in(&root).unwrap();
    let (parent, file) = folder(temp.path(), "handed-over");
    let write = |path: &Path| AccessGrant {
        path: path.to_path_buf(),
        kind: GrantKind::Subtree,
        operation: AccessOperation::Write,
    };
    // A handover backed by the head's default policy rechecks the head after launch.
    launch(&ctx, &worker, &parent);
    set_outside(&ctx, OutsideProject::Ask);
    save(&ctx, &head, &write(&parent), GrantSource::Person);
    assert_eq!(check(&ctx, &worker, &file), [None, None]);
    assert_eq!(shell_writes(&ctx, &worker), [parent.clone()]);

    save(&ctx, &head, &write(&root), GrantSource::Person);
    let db = ctx.db().unwrap();
    assert_eq!(
        store::revoke(&db.lock().unwrap(), &scope_key(&head), &parent).unwrap(),
        1
    );
    assert_eq!(check(&ctx, &worker, &file), refused(ACCESS_ASK_REQUIRED));
    assert!(shell_writes(&ctx, &worker).is_empty());
    let request = json!([{"path":parent,"mode":"write"}]);
    assert!(remote_policy::catalog(catalog_request(request), &worker, &ctx).is_err());
}

#[test]
fn a_folder_in_the_heads_project_stays_with_the_worker() {
    let (_dir, ctx, head, worker) = allow_fixture();
    let (inside, file) = folder(&head.project_root, "inside");
    launch(&ctx, &worker, &inside);
    for setting in [OutsideProject::Ask, OutsideProject::Refuse] {
        set_outside(&ctx, setting);
        assert_eq!(check(&ctx, &worker, &file), [None, None], "{setting:?}");
        assert_eq!(shell_writes(&ctx, &worker), [inside.clone()]);
    }
}

/// An answer on the worker's own card must open the folder again, and only as
/// far as the person approved it.
#[test]
fn a_folder_that_the_person_approves_for_the_worker_stays() {
    let (dir, ctx, _, worker) = allow_fixture();
    let (outside, file) = folder(dir.path(), "outside");
    launch(&ctx, &worker, &outside);
    set_outside(&ctx, OutsideProject::Ask);
    let grant = |operation| AccessGrant {
        path: outside.clone(),
        kind: GrantKind::Subtree,
        operation,
    };
    let ask = Some(ACCESS_ASK_REQUIRED.to_owned());
    save(
        &ctx,
        &worker,
        &grant(AccessOperation::Read),
        GrantSource::Person,
    );
    assert_eq!(check(&ctx, &worker, &file), [None, ask]);
    save(
        &ctx,
        &worker,
        &grant(AccessOperation::Write),
        GrantSource::Person,
    );
    set_outside(&ctx, OutsideProject::Refuse);
    assert_eq!(check(&ctx, &worker, &file), [None, None]);
}

#[test]
fn a_handed_over_folder_follows_the_heads_session() {
    let (dir, ctx, head, worker) = allow_fixture();
    let (outside, file) = folder(dir.path(), "outside");
    launch(&ctx, &worker, &outside);
    let db = ctx.db().unwrap();
    let set_mode = |route: &RouteIdentity, mode| {
        store::set_mode(&db.lock().unwrap(), &scope_key(route), mode).unwrap();
    };
    // A mode stored for the head wins over the person's setting.
    set_mode(&head, ApprovalMode::Ask);
    assert!(shell_writes(&ctx, &worker).is_empty());
    set_mode(&head, ApprovalMode::FullAccess);
    set_outside(&ctx, OutsideProject::Ask);
    assert_eq!(check(&ctx, &worker, &file), [None, None]);
    // A revived head keeps its workers, under the policy that it has now.
    let revived = at_epoch(&head, 8);
    register(&revived, &ctx).unwrap();
    store::end_scope_grants(&db.lock().unwrap(), &scope_key(&head)).unwrap();
    assert_eq!(check(&ctx, &worker, &file), refused(ACCESS_ASK_REQUIRED));
    set_mode(&revived, ApprovalMode::FullAccess);
    assert_eq!(check(&ctx, &worker, &file), [None, None]);
    store::end_scope_grants(&db.lock().unwrap(), &scope_key(&revived)).unwrap();
    assert_eq!(check(&ctx, &worker, &file), refused(ACCESS_ASK_REQUIRED));
}
