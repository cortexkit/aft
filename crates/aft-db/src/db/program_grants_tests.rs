use super::*;
use crate::access_policy::{AccessGrant, AccessOperation, GrantKind};
use crate::db::{self, access_asks, access_grants, remote_grant_rows, sandbox_escape_records};
use aft_base::project_permission::ProjectIndex;

fn scope(agent: &str) -> ScopeKey {
    ScopeKey {
        owner: "prefrontal".into(),
        scope_ref: agent.into(),
        epoch: 1,
    }
}

fn register(conn: &Connection, agent: &str) -> ScopeKey {
    let scope = scope(agent);
    access_grants::register_scope(conn, &scope, None, &crate::config::Config::default()).unwrap();
    access_grants::register_agent(conn, &scope, agent, true).unwrap();
    scope
}

fn save(
    conn: &Connection,
    root: &Path,
    worktrees: &[PathBuf],
    programs: &[PathBuf],
    agent: &str,
    card_ref: &str,
) -> String {
    insert(
        conn,
        &NewGrant {
            project_root: root,
            project_id: None,
            worktrees,
            programs,
            card_ref,
            scope: &scope(agent),
            holder: &GrantHolder::Agent {
                agent_id: Some(agent.into()),
            },
        },
    )
    .unwrap()
}

fn assert_program_id(id: &str) {
    let hex = id.strip_prefix("aftg_").unwrap();
    assert_eq!(hex.len(), 24);
    assert!(hex.bytes().all(|byte| byte.is_ascii_hexdigit()));
}

fn covers(
    conn: &Connection,
    root: &Path,
    programs: &[PathBuf],
    verify: impl FnMut(&Path) -> bool,
) -> rusqlite::Result<bool> {
    super::covers(conn, root, &ProjectLookup::Standalone, programs, verify)
}

#[test]
fn program_grants_follow_registered_identity_not_the_old_path() {
    let dir = tempfile::tempdir().unwrap();
    let conn = db::open(&dir.path().join("aft.db")).unwrap();
    let old = dir.path().join("old");
    let moved = dir.path().join("moved");
    let tree = dir.path().join("linked");
    let programs = [dir.path().join("program")];
    insert(
        &conn,
        &NewGrant {
            project_root: &old,
            project_id: Some("pj-first"),
            worktrees: std::slice::from_ref(&tree),
            programs: &programs,
            card_ref: "card",
            scope: &scope("head"),
            holder: &GrantHolder::Agent { agent_id: None },
        },
    )
    .unwrap();
    let project = |id: &str, worktree_of: Option<PathBuf>| {
        let mut index = ProjectIndex::default();
        index.add_root("pj-first", moved.clone(), vec![old.clone()]);
        index.add_root("pj-later", old.clone(), vec![]);
        ProjectLookup::Resolved {
            id: Some(id.into()),
            worktree_of,
            index,
        }
    };
    let check = |path: &Path, lookup: &ProjectLookup, live_tree: bool| {
        super::covers(&conn, path, lookup, &programs, |source| {
            live_tree && source == moved
        })
        .unwrap()
    };
    assert!(!check(&old, &project("pj-later", None), false));
    assert!(check(&moved, &project("pj-first", None), false));
    assert!(check(
        &tree,
        &project("pj-first", Some(moved.clone())),
        true
    ));
    assert!(!check(
        &tree,
        &project("pj-first", Some(moved.clone())),
        false
    ));
    assert!(!check(&tree, &project("pj-later", Some(old.clone())), true));
    assert!(!check(&old, &ProjectLookup::Unavailable, false));
}

#[test]
fn program_grants_bind_legacy_paths_only_to_a_unique_registered_project() {
    let dir = tempfile::tempdir().unwrap();
    let conn = db::open(&dir.path().join("aft.db")).unwrap();
    let old = dir.path().join("old");
    let moved = dir.path().join("moved");
    let programs = [dir.path().join("program")];
    let id = save(&conn, &old, &[], &programs, "head", "card");
    // Path-derived ids from another writer must be treated like NULL.
    conn.execute(
        "UPDATE program_grants SET project_id='pj-implicit1-test' WHERE id=?1",
        [&id],
    )
    .unwrap();
    let check = |root, id: &str, ambiguous| {
        let mut index = ProjectIndex::default();
        index.add_root("pj-first", moved.clone(), vec![old.clone()]);
        if ambiguous {
            index.add_root("pj-later", old.clone(), vec![]);
        }
        let lookup = ProjectLookup::Resolved {
            id: Some(id.into()),
            worktree_of: None,
            index,
        };
        super::covers(&conn, root, &lookup, &programs, |_| false).unwrap()
    };
    assert!(!check(&moved, "pj-first", true));
    assert!(!check(&old, "pj-later", true));
    assert_eq!(
        list(&conn, None).unwrap()[0].project_id.as_deref(),
        Some("pj-implicit1-test")
    );
    assert!(check(&moved, "pj-first", false));
    assert_eq!(
        list(&conn, None).unwrap()[0].project_id.as_deref(),
        Some("pj-first")
    );
    assert!(check(&moved, "pj-first", true));
    assert!(!check(&old, "pj-later", true));
}

#[test]
fn program_grants_install_adds_id_to_the_original_table() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(DDL).unwrap();
    conn.execute_batch("ALTER TABLE program_grants DROP COLUMN project_id")
        .unwrap();
    conn.execute_batch("INSERT INTO program_grants (id, project_root, worktrees, programs, granted_at_ms, card_ref, scope_owner, scope_ref, scope_epoch, worker) VALUES ('old','/old','[]','[]',1,'card','owner','head','1',0)").unwrap();
    assert!(list(&conn, None).unwrap()[0].project_id.is_none());
    install(&conn).unwrap();
    install(&conn).unwrap();
    assert!(has_project_id(&conn).unwrap());
    assert!(list(&conn, None).unwrap()[0].project_id.is_none());
}

#[test]
fn program_grants_are_additive_and_leave_the_schema_29_reader_and_floor_intact() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("aft.db");
    let root = dir.path().join("project");
    let ask = access_asks::AskKey {
        scope: scope("head"),
        args_hash: "args".into(),
    };
    let (old_ask, old_card) = {
        let mut conn = Connection::open(&path).unwrap();
        assert_eq!(db::run_migrations_supported(&mut conn, 29).unwrap(), 29);
        assert!(!present(&conn).unwrap());
        access_asks::open(
            &conn,
            &ask,
            "ask",
            &serde_json::json!({}),
            &serde_json::json!({}),
            &AccessGrant {
                path: root.clone(),
                kind: GrantKind::Subtree,
                operation: AccessOperation::Read,
            },
            100,
        )
        .unwrap();
        sandbox_escape_records::insert(
            &conn,
            &sandbox_escape_records::NewRecord {
                call_key: "escape".into(),
                requested_at_ms: 110,
                caller_session: "session".into(),
                caller_scope: "head".into(),
                agent_id: Some("head".into()),
                command: "build".into(),
                cwd: root.display().to_string(),
                shell: "bash".into(),
                escapes_level: "strict".into(),
                background: false,
            },
        )
        .unwrap();
        sandbox_escape_records::note_elicitation(&conn, "escape", "el_old").unwrap();
        (
            access_asks::get(&conn, &ask).unwrap().unwrap(),
            sandbox_escape_records::get(&conn, "escape")
                .unwrap()
                .unwrap(),
        )
    };
    let floor = crate::reader_floor::floor_path(dir.path());
    assert!(crate::reader_floor::prepare(dir.path()).is_empty());
    let before = std::fs::read(&floor).unwrap();
    assert_eq!(
        crate::reader_floor::read(dir.path())
            .unwrap()
            .unwrap()
            .get(crate::persisted_format::PersistedStore::AftDb),
        Some(29)
    );

    let conn = db::open_with_mode(&path, db::OpenMode::SingleAttempt).unwrap();
    assert!(writable_store(&conn).unwrap());
    let id = save(&conn, &root, &[], &[root.join("tool")], "head", "el_1");
    assert_program_id(&id);
    assert_eq!(db::current_schema_version(&conn).unwrap(), 29);
    drop(conn);

    let mut previous_reader = Connection::open(&path).unwrap();
    assert_eq!(
        db::run_migrations_supported(&mut previous_reader, 29).unwrap(),
        29
    );
    assert_eq!(
        access_asks::get(&previous_reader, &ask).unwrap(),
        Some(old_ask)
    );
    assert_eq!(
        sandbox_escape_records::get(&previous_reader, "escape").unwrap(),
        Some(old_card)
    );
    drop(previous_reader);
    let reopened = db::open(&path).unwrap();
    assert_eq!(list(&reopened, None).unwrap()[0].id, id);
    assert_eq!(std::fs::read(floor).unwrap(), before);
}

#[test]
fn program_grants_readonly_open_lists_but_never_supplies_coverage() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("aft.db");
    let root = dir.path().join("project");
    let programs = [root.join("tool")];
    let mut conn = Connection::open(&path).unwrap();
    db::run_migrations_supported(&mut conn, 29).unwrap();
    drop(conn);

    let read = db::open_readonly(&path).unwrap();
    assert!(!present(&read).unwrap());
    assert!(!writable_store(&read).unwrap());
    assert!(list(&read, None).unwrap().is_empty());
    assert!(!covers(&read, &root, &programs, |_| unreachable!()).unwrap());
    drop(read);

    #[cfg(debug_assertions)]
    crate::production_storage::with_test_account(dir.path(), false, || {
        let protected = db::open(&path).unwrap();
        assert!(!present(&protected).unwrap());
        assert!(!writable_store(&protected).unwrap());
    });

    let conn = db::open(&path).unwrap();
    let id = save(&conn, &root, &[], &programs, "head", "el_1");
    assert!(covers(&conn, &root, &programs, |_| unreachable!()).unwrap());
    drop(conn);
    let read = db::open_readonly(&path).unwrap();
    assert_eq!(list(&read, None).unwrap()[0].id, id);
    assert!(!writable_store(&read).unwrap());
    assert!(!covers(&read, &root, &programs, |_| unreachable!()).unwrap());
    assert!(revoke(&read, &id).is_err());
    assert_eq!(list(&read, None).unwrap()[0].id, id);
}

#[test]
fn program_grants_keep_approval_rows_and_cover_only_the_union_of_their_relations() {
    let dir = tempfile::tempdir().unwrap();
    let conn = db::open(&dir.path().join("aft.db")).unwrap();
    let root = dir.path().join("project");
    let tree_a = dir.path().join("tree-a");
    let tree_b = dir.path().join("tree-b");
    let a = dir.path().join("a");
    let b = dir.path().join("b");
    let c = dir.path().join("c");
    let first_scope = register(&conn, "first");
    let first = save(
        &conn,
        &root,
        &[tree_a.clone()],
        &[b.clone(), a.clone()],
        "first",
        "el_first",
    );
    let first_row = list(&conn, Some("first")).unwrap().pop().unwrap();
    assert_eq!(first_row.programs, [a.clone(), b.clone()]);
    let second = save(
        &conn,
        &root,
        &[tree_a.clone(), tree_b.clone()],
        &[c.clone()],
        "second",
        "el_second",
    );
    let repeat = save(
        &conn,
        &root,
        &[tree_a.clone()],
        &[a.clone(), b.clone()],
        "first",
        "el_repeat",
    );
    let rows = list(&conn, None).unwrap();
    assert_eq!(
        rows.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(),
        [first.as_str(), second.as_str(), repeat.as_str()]
    );
    assert_eq!(rows[0], first_row);
    assert_eq!(rows[1].holder.agent_id(), Some("second"));
    assert_eq!(rows[1].card_ref, "el_second");
    assert_eq!(rows[2].card_ref, "el_repeat");
    assert!(rows.iter().all(|row| row.granted_at_ms > 0));

    let all = [a.clone(), b.clone(), c.clone()];
    let verify = |grant_root: &Path| grant_root == root;
    assert!(covers(&conn, &root, &all, |_| unreachable!()).unwrap());
    assert!(covers(&conn, &tree_a, &all, verify).unwrap());
    assert!(!covers(&conn, &tree_b, &all, verify).unwrap());
    assert!(covers(&conn, &tree_b, &[c.clone()], verify).unwrap());
    assert!(!covers(&conn, &tree_a, &all, |_| false).unwrap());
    assert!(!covers(&conn, &dir.path().join("later-worktree"), &all, verify).unwrap());
    assert!(!covers(&conn, &root, &[], |_| true).unwrap());

    access_grants::end_scope_grants(&conn, &first_scope).unwrap();
    assert_eq!(list(&conn, Some("first")).unwrap().len(), 2);
    assert!(covers(&conn, &tree_a, &all, verify).unwrap());
    assert!(revoke(&conn, &first).unwrap());
    assert!(!revoke(&conn, &first).unwrap());
    assert!(covers(&conn, &tree_a, &all, verify).unwrap());
    assert!(revoke(&conn, &repeat).unwrap());
    assert!(!covers(&conn, &tree_a, &all, verify).unwrap());
    assert!(covers(&conn, &tree_a, &[c], verify).unwrap());
}

#[test]
fn program_grants_retry_id_collisions_with_local_folders_and_files_in_both_orders() {
    for kind in [GrantKind::Subtree, GrantKind::File] {
        for program_first in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            let conn = db::open(&root.join("aft.db")).unwrap();
            let scope = register(&conn, "head");
            let program = || save(&conn, root, &[], &[root.join("tool")], "head", "el_1");
            let local = || {
                access_grants::insert(
                    &conn,
                    &scope,
                    &AccessGrant {
                        path: root.join("subject"),
                        kind,
                        operation: AccessOperation::Read,
                    },
                )
                .unwrap();
                access_grant_rows::live_rows(&conn)
                    .unwrap()
                    .pop()
                    .unwrap()
                    .grant_id
            };
            let (program_id, local_id) = if program_first {
                let id = program();
                grant_ids::NEXT_ID.with(|next| next.set(Some(id.clone())));
                (id, local())
            } else {
                let id = local();
                grant_ids::NEXT_ID.with(|next| next.set(Some(id.clone())));
                (program(), id)
            };
            assert_ne!(program_id, local_id);
            assert_program_id(&program_id);
            assert_program_id(&local_id);
            if program_first {
                assert!(access_grant_rows::revoke_live(&conn, &local_id)
                    .unwrap()
                    .is_some());
                assert_eq!(list(&conn, None).unwrap()[0].id, program_id);
            } else {
                assert!(revoke(&conn, &program_id).unwrap());
                assert_eq!(
                    access_grant_rows::live_rows(&conn).unwrap()[0].grant_id,
                    local_id
                );
            }
        }
    }
}

#[test]
fn program_grants_retry_id_collisions_with_remote_grants_in_both_orders() {
    for program_first in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let conn = db::open(&root.join("aft.db")).unwrap();
        let program = || save(&conn, root, &[], &[root.join("tool")], "head", "el_program");
        let remote = || {
            remote_grant_rows::save(
                &conn,
                &remote_grant_rows::Key {
                    pairing_id: "pair".into(),
                    caller_id: "caller".into(),
                    project_id: "project".into(),
                    root_kind: "project",
                    root_key: "root".into(),
                },
                root.to_str().unwrap(),
                remote_grant_rows::Mode::Read,
                "read files",
                "el_remote",
            )
            .unwrap()
        };
        let (program_id, remote_id) = if program_first {
            let id = program();
            grant_ids::NEXT_ID.with(|next| next.set(Some(id.clone())));
            (id, remote())
        } else {
            let id = remote();
            grant_ids::NEXT_ID.with(|next| next.set(Some(id.clone())));
            (program(), id)
        };
        assert_ne!(program_id, remote_id);
        assert_program_id(&program_id);
        assert!(remote_id.starts_with("aftrg_"));
        if program_first {
            assert!(remote_grant_rows::revoke(&conn, &remote_id).unwrap());
            assert_eq!(list(&conn, None).unwrap()[0].id, program_id);
        } else {
            assert!(revoke(&conn, &program_id).unwrap());
            assert_eq!(
                remote_grant_rows::list(&conn, None).unwrap()[0].id,
                remote_id
            );
        }
    }
}

#[test]
fn program_grants_keep_their_ids_when_legacy_local_rows_are_backfilled() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let conn = db::open(&root.join("aft.db")).unwrap();
    let scope = register(&conn, "head");
    let id = save(&conn, root, &[], &[root.join("tool")], "head", "el_1");
    conn.execute(
        "INSERT INTO access_grants(owner,scope_ref,epoch,path,kind,mode) VALUES (?1,?2,?3,?4,'file','read')",
        params![scope.owner, scope.scope_ref, scope.epoch.to_string(), root.join("file").to_str().unwrap()],
    ).unwrap();
    grant_ids::NEXT_ID.with(|next| next.set(Some(id.clone())));
    let local_id = access_grant_rows::live_rows(&conn)
        .unwrap()
        .pop()
        .unwrap()
        .grant_id;
    assert_program_id(&local_id);
    assert_ne!(id, local_id);
    assert_eq!(list(&conn, None).unwrap()[0].id, id);
}

#[test]
fn program_grant_revokes_delete_whatever_time_the_request_carries() {
    let dir = tempfile::tempdir().unwrap();
    let conn = db::open(&dir.path().join("aft.db")).unwrap();
    let root = dir.path().join("project");
    let programs = [root.join("tool")];
    // See program_grants::revoke_through: request times are ignored there.
    for requested_at_ms in [Some(0), Some(i64::MAX), None] {
        let id = save(&conn, &root, &[], &programs, "head", "el_1");
        assert_eq!(
            revoke_through(&conn, &id, requested_at_ms).unwrap(),
            Revoke::Revoked(()),
            "{requested_at_ms:?}"
        );
        assert!(!covers(&conn, &root, &programs, |_| unreachable!()).unwrap());
        assert_eq!(
            revoke_through(&conn, &id, requested_at_ms).unwrap(),
            Revoke::NotFound
        );
    }
}

#[test]
fn program_grants_bounds_name_every_project_folder_the_database_records() {
    let dir = tempfile::tempdir().unwrap();
    let conn = db::open(&dir.path().join("aft.db")).unwrap();
    assert!(known_project_roots(&conn).unwrap().is_empty());
    let path = |name: &str| dir.path().join(name);
    register(&conn, "head");
    save(
        &conn,
        &path("granted"),
        &[path("granted-tree")],
        &[path("tool")],
        "head",
        "el_head",
    );
    conn.execute(
        "INSERT INTO access_launch_params(project_root,harness,session,principal,owner,scope_ref,epoch,preset,params)
         VALUES (?1,'h','s','p','o','r','1','worker','{}'), (?1,'h','t','p','o','r','1','worker','{}')",
        [path("launched").to_str().unwrap()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO macos_permission_cards(folder,program,call_key,selector,project_root,session)
         VALUES ('/f','/p','k','s',?1,'s')",
        [path("carded").to_str().unwrap()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO standing_roots(literal_path,resolved_target,resolved_git_toplevel)
         VALUES ('~/a',?1,?2), ('~/b',?3,NULL)",
        [
            path("standing").to_str().unwrap(),
            path("standing-checkout").to_str().unwrap(),
            path("standing-plain").to_str().unwrap(),
        ],
    )
    .unwrap();
    let mut expected = [
        "granted",
        "granted-tree",
        "launched",
        "carded",
        "standing",
        "standing-checkout",
        "standing-plain",
    ]
    .map(path)
    .to_vec();
    expected.sort();
    assert_eq!(known_project_roots(&conn).unwrap(), expected);
}
