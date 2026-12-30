use super::*;
use crate::db::{self, program_grants};
use aft_base::project_permission::ProjectIndex;

fn pin(path: &Path) -> Pin {
    Pin {
        name: "vercel".into(),
        resolved_path: path.join("actual").into_os_string(),
        sha256: [7; 32],
        file: FileIdentity {
            device: 12,
            inode: u64::MAX - 3,
            size: 23,
            modified: (34, 45),
            changed: (56, 67),
        },
    }
}

#[test]
fn door_grants_store_pins_separately_and_contribute_roots() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("aft.db");
    let root = dir.path().join("project");
    let tree = dir.path().join("tree");
    let other = dir.path().join("other-project");
    let program = root.join("vercel");
    let pin = pin(&root);
    let conn = db::open(&path).unwrap();
    let id = insert(
        &conn,
        &NewGrant {
            project_root: &root,
            project_id: None,
            worktrees: std::slice::from_ref(&tree),
            found_path: &program,
            pin: &pin,
            card_ref: "el_door",
        },
    )
    .unwrap();
    drop(conn);

    let conn = db::open(&path).unwrap();
    let rows = list(&conn).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, id);
    assert_eq!(rows[0].pin, pin);
    assert_eq!(rows[0].found_path, program);
    assert_eq!(rows[0].card_ref, "el_door");
    let project = &ProjectLookup::Standalone;
    assert!(!program_grants::covers(&conn, &root, project, &[program.clone()], |_| false).unwrap());

    // Both stores allocate from the same namespace, even with a forced collision.
    grant_ids::NEXT_ID.with(|next| next.set(Some(id.clone())));
    let whole = program_grants::insert(
        &conn,
        &program_grants::NewGrant {
            project_root: &other,
            project_id: None,
            worktrees: &[],
            programs: &[program.clone()],
            card_ref: "el_escape",
            scope: &db::access_grants::ScopeKey {
                owner: "head".into(),
                scope_ref: "scope".into(),
                epoch: 1,
            },
            holder: &access_grant_rows::GrantHolder::Agent { agent_id: None },
        },
    )
    .unwrap();
    assert_ne!(whole, id);
    assert!(program_grants::covers(&conn, &other, project, &[program], |_| false).unwrap());
    assert_eq!(
        coverage(&conn, &other, project, &pin, |_| false).unwrap(),
        Coverage::None
    );
    assert_eq!(
        coverage(&conn, &root, project, &pin, |_| false).unwrap(),
        Coverage::Covered
    );
    let roots = program_grants::known_project_roots(&conn).unwrap();
    assert_eq!(roots, [other, root, tree]);
}

#[test]
fn door_grants_match_the_shared_project_and_worktree_relation() {
    let dir = tempfile::tempdir().unwrap();
    let conn = db::open(&dir.path().join("aft.db")).unwrap();
    let old = dir.path().join("old");
    let moved = dir.path().join("moved");
    let tree = dir.path().join("tree");
    let pin = pin(&old);
    let found = old.join("vercel");
    let mut grant = NewGrant {
        project_root: &old,
        project_id: Some("pj-first"),
        worktrees: &[],
        found_path: &found,
        pin: &pin,
        card_ref: "el_door",
    };
    insert(&conn, &grant).unwrap();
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
    let tree_project = project("pj-first", Some(moved.clone()));
    let check = |path: &Path, lookup: &ProjectLookup, live: bool| {
        coverage(&conn, path, lookup, &pin, |root| live && root == moved).unwrap()
    };
    assert_eq!(check(&tree, &tree_project, true), Coverage::None);
    grant.worktrees = std::slice::from_ref(&tree);
    insert(&conn, &grant).unwrap();
    assert_eq!(
        check(&moved, &project("pj-first", None), false),
        Coverage::Covered
    );
    assert_eq!(
        check(&old, &project("pj-later", None), false),
        Coverage::None
    );
    assert_eq!(check(&tree, &tree_project, true), Coverage::Covered);
    assert_eq!(check(&tree, &tree_project, false), Coverage::None);
    assert_eq!(
        check(&old, &ProjectLookup::Unavailable, false),
        Coverage::None
    );
}

#[test]
fn door_grants_install_additively_and_old_databases_list_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("aft.db");
    let conn = db::open(&path).unwrap();
    conn.execute("DROP TABLE door_grants", []).unwrap();
    drop(conn);
    let old =
        Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    assert!(list(&old).unwrap().is_empty());
    assert!(program_grants::known_project_roots(&old)
        .unwrap()
        .is_empty());
    drop(old);
    assert!(writable_store(&db::open(&path).unwrap()).unwrap());
}
