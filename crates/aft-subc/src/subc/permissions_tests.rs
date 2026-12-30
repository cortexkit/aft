use super::super::{
    control_flags, read_frame, run_module_loop, write_frame, ModuleControlRequest, QuiescedLsp,
    RouteTarget, HELLO_CORR,
};
use super::*;

#[test]
fn permissions_app_wire_keeps_legacy_refusals() {
    for operation in [LIST_OPERATION, REVOKE_OPERATION] {
        let request = Request {
            operation,
            params: Map::new(),
            needs_confirmation: false,
        };
        let error = answer(None, &request, |_| unreachable!()).unwrap_err();
        assert_eq!(error.code, "grants_unavailable");
        assert_eq!(
            error.message,
            "saved grants unavailable: aft.db is not open"
        );
        let detail = error.detail.unwrap();
        let cause = &detail["causes"][0];
        assert_eq!(cause["code"], "database_unavailable");
        assert_eq!(cause["module"], "cortexkit-store");
        assert_eq!(cause["values"], json!({"module":{"id":"aft"}}));
        assert_eq!(
            cause["started"].as_str(),
            (operation == REVOKE_OPERATION).then_some("no")
        );
    }
    let reply = not_found();
    assert_eq!(reply["outcome"], "not_found");
    assert_eq!(
        reply["causes"],
        json!([{"code":"permission_gone","group":"not_found","started":"no"}])
    );
    let error = confirmation_unavailable();
    assert_eq!(error.code, "permissions_confirm_unavailable");
    assert_eq!(
        error.message,
        "Couldn't confirm the removal. No access was removed."
    );
}

#[test]
fn permissions_app_wire_keeps_db_certainty_at_the_call_site() {
    let sqlite = |code| rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(code), None);
    for (error, code, started) in [
        (
            revoke_failure(sqlite(rusqlite::ffi::SQLITE_FULL)),
            "disk_full",
            Some("unknown"),
        ),
        (
            before_revoke_failure(sqlite(rusqlite::ffi::SQLITE_CORRUPT)),
            "database_damaged",
            Some("no"),
        ),
        (
            read_failure(sqlite(rusqlite::ffi::SQLITE_BUSY)),
            "database_in_use",
            None,
        ),
    ] {
        let detail = error.detail.unwrap();
        let cause = &detail["causes"][0];
        assert_eq!(cause["code"], code);
        assert_eq!(cause["module"], "cortexkit-store");
        assert_eq!(cause["started"].as_str(), started);
    }
}
use crate::access_policy::{AccessDecision, AccessGrant};
use crate::config::Config;
use crate::db::access_grants::{self as store, ScopeKey};
use std::time::Duration;
use subc_client_rs::test_support::OperatorRefusal;
use subc_protocol::peer::OperatorApp;
use subc_protocol::session::{OperatorConfirmKind, OperatorConfirmReply, OperatorConfirmRequest};
use tokio::io::DuplexStream;

const OWNER: &str = r#"{"kind":"reserved","module_id":"prefrontal"}"#;

fn key(scope_ref: &str, epoch: u64) -> ScopeKey {
    ScopeKey {
        owner: OWNER.into(),
        scope_ref: scope_ref.into(),
        epoch,
    }
}

fn head() -> ScopeKey {
    key("scope:head-alf", 7)
}

fn worker() -> ScopeKey {
    key("scope:wkr-7f3a", 3)
}

/// aft.db with a head scope (agent `agent-alf`) and a worker scope it owns,
/// registered the way a daemon-stamped bind registers them.
fn database(dir: &Path) -> crate::db::DbMutex {
    let conn = crate::db::open(&dir.join("aft.db")).unwrap();
    store::register_scope(&conn, &head(), None, &Config::default()).unwrap();
    store::register_agent(&conn, &head(), "agent-alf", true).unwrap();
    store::register_scope(&conn, &worker(), Some(&head()), &Config::default()).unwrap();
    store::register_worker(&conn, &worker()).unwrap();
    crate::db::DbMutex::new(conn)
}

fn grant(path: &Path, kind: GrantKind, operation: AccessOperation) -> AccessGrant {
    AccessGrant {
        path: path.to_path_buf(),
        kind,
        operation,
    }
}

fn cingulate() -> ManagementIdentity {
    ManagementIdentity {
        principal: Some(Principal::Reserved {
            module_id: "cingulate".into(),
        }),
        ..Default::default()
    }
}

fn request(method: &str, params: Value) -> Request {
    admit(&cingulate(), &json!({"method": method, "params": params})).unwrap()
}

fn list_all(db: &crate::db::DbMutex) -> Vec<Value> {
    let reply = answer(Some(db), &request(LIST_OPERATION, json!({})), |_| 0).unwrap();
    reply["grants"].as_array().unwrap().clone()
}

fn revoke(db: &crate::db::DbMutex, id: &str, stopped: usize) -> Value {
    answer(
        Some(db),
        &request(REVOKE_OPERATION, json!({"id": id})),
        |_| stopped,
    )
    .unwrap()
}

#[test]
fn permissions_list_and_revoke_door_grants_without_touching_whole_command_grants() {
    let dir = tempfile::tempdir().unwrap();
    let db = database(dir.path());
    let root = dir.path().join("project");
    let moved = dir.path().join("moved");
    let tree = dir.path().join("linked");
    let found = dir.path().join("vercel");
    let (door, whole) = {
        let conn = db.lock().unwrap();
        let door = door_grants::insert(
            &conn,
            &door_grants::NewGrant {
                project_root: &root,
                project_id: Some("pj-first"),
                worktrees: &[tree],
                found_path: &found,
                card_ref: "el_door",
                pin: &door_grants::Pin {
                    name: "vercel".into(),
                    resolved_path: dir.path().join("launcher").into_os_string(),
                    sha256: [7; 32],
                    file: door_grants::FileIdentity {
                        device: 1,
                        inode: 2,
                        size: 3,
                        modified: (4, 5),
                        changed: (6, 7),
                    },
                },
            },
        )
        .unwrap();
        let whole = program_grants::insert(
            &conn,
            &program_grants::NewGrant {
                project_root: &root,
                project_id: Some("pj-first"),
                worktrees: &[],
                programs: std::slice::from_ref(&found),
                card_ref: "el_whole",
                scope: &head(),
                holder: &GrantHolder::Agent { agent_id: None },
            },
        )
        .unwrap();
        (door, whole)
    };
    let mut projects = ProjectIndex::default();
    projects.add_root("pj-first", moved.clone(), vec![root]);
    let listed = list_with_projects(&db.lock().unwrap(), None, &[], Some(&projects)).unwrap();
    let rows = listed["grants"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    let row = rows.iter().find(|row| row["id"] == door).unwrap();
    assert_eq!(row["scope"], PROGRAM_SCOPE);
    assert_eq!(
        row["holder"],
        json!({"kind": "project", "project_root": moved})
    );
    assert_eq!(row["card_ref"], "el_door");
    let label = row["scope_label"].as_str().unwrap();
    assert!(label.contains("vercel") && label.contains("linked"));
    assert!(!label.contains("launcher"));
    assert!(
        list(&db.lock().unwrap(), Some("agent-alf"), &[]).unwrap()["grants"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        confirmation_summary(Some(&db), &door).unwrap_err().code,
        "permissions_confirm_unavailable"
    );

    // Both the app route and bus use the same delete path for project approvals.
    let no_stop = |_: RevokedGrant<'_>| panic!("program revocation does not stop running tasks");
    assert_eq!(revoke(&db, &door, 1), json!({"outcome": "revoked"}));
    assert_eq!(
        apply_revoke(&db, &door, Some(0), no_stop).unwrap(),
        (Outcome::NotFound, 0)
    );
    assert_eq!(list_all(&db)[0]["id"], whole);
}

#[test]
fn grant_revoke_bus_obeys_timestamps_and_replays_for_every_store() {
    let dir = tempfile::tempdir().unwrap();
    let db = database(dir.path());
    let folder = crate::policy_path::policy_path(dir.path());
    {
        let conn = db.lock().unwrap();
        for kind in [GrantKind::Subtree, GrantKind::File] {
            store::insert_with_source(
                &conn,
                &head(),
                &grant(&folder, kind, AccessOperation::Read),
                Some("el_path"),
                Some(access_grant_rows::GrantSource::Person),
            )
            .unwrap();
        }
        program_grants::insert(
            &conn,
            &program_grants::NewGrant {
                project_root: &folder,
                project_id: None,
                worktrees: &[],
                programs: &[folder.join("tool")],
                card_ref: "el_escape",
                scope: &head(),
                holder: &GrantHolder::Agent {
                    agent_id: Some("agent-alf".into()),
                },
            },
        )
        .unwrap();
        remote_grant_rows::save(
            &conn,
            &remote_grant_rows::Key {
                pairing_id: "pair".into(),
                caller_id: "caller".into(),
                project_id: "project".into(),
                root_kind: "main",
                root_key: "root".into(),
            },
            &folder.to_string_lossy(),
            remote_grant_rows::Mode::Read,
            "read",
            "el_remote",
        )
        .unwrap();
        for table in ["access_grants", "remote_folder_grants", "program_grants"] {
            conn.execute(&format!("UPDATE {table} SET granted_at_ms=2000"), [])
                .unwrap();
        }
    }
    let rows = list_all(&db);
    assert_eq!(rows.len(), 4);
    for row in rows {
        let id = row["id"].as_str().unwrap();
        let scope = row["scope"].as_str().unwrap();
        let no_stop = |_: RevokedGrant<'_>| panic!("a kept or absent row never stops work");
        if scope == PROGRAM_SCOPE {
            // Program grant revokes ignore the request time (see
            // program_grants::revoke_through).
            assert_eq!(
                apply_revoke(&db, id, Some(1999), no_stop).unwrap(),
                (Outcome::Revoked, 0)
            );
            assert_eq!(
                apply_revoke(&db, id, Some(1999), no_stop).unwrap(),
                (Outcome::NotFound, 0)
            );
            continue;
        }
        assert_eq!(
            apply_revoke(&db, id, Some(1999), no_stop).unwrap(),
            (Outcome::KeptRegranted, 0)
        );
        assert_eq!(
            apply_revoke(&db, id, Some(1999), no_stop).unwrap(),
            (Outcome::KeptRegranted, 0)
        );
        let stop = |grant: RevokedGrant<'_>| {
            assert!(
                db.try_lock().is_ok(),
                "stop must run after releasing the DB lock"
            );
            match grant {
                RevokedGrant::Local(local) => {
                    assert_eq!(local.path, folder);
                    assert_eq!(local.scope, head());
                    assert_eq!(scope, scope_token(local));
                }
                RevokedGrant::Remote(remote) => assert_eq!(remote, id),
            }
            assert_ne!(scope, PROGRAM_SCOPE, "a program grant stops nothing");
            1
        };
        assert_eq!(
            apply_revoke(&db, id, Some(2000), stop).unwrap(),
            (Outcome::Revoked, 1)
        );
        assert_eq!(
            apply_revoke(&db, id, Some(2000), no_stop).unwrap(),
            (Outcome::NotFound, 0)
        );
    }
    assert!(list_all(&db).is_empty());
}

#[test]
fn grant_revoke_pending_snapshot_omits_person_but_keeps_all_other_sources() {
    use super::super::access_grants::policy_snapshot;
    use access_grant_rows::GrantSource;
    let dir = tempfile::tempdir().unwrap();
    let db = database(dir.path());
    let folder = crate::policy_path::policy_path(dir.path());
    let person = grant(
        &folder.join("person"),
        GrantKind::Subtree,
        AccessOperation::Read,
    );
    let conn = db.lock().unwrap();
    // What a head hands over counts while its own policy opens it.
    let project = Config {
        project_root: Some(folder.clone()),
        ..Default::default()
    };
    store::register_scope(&conn, &head(), None, &project).unwrap();
    for (name, source) in [
        ("head-grant", Some(GrantSource::HeadGrant)),
        ("head-policy", Some(GrantSource::HeadPolicy)),
        ("unknown", Some(GrantSource::Unknown)),
        ("legacy", None),
    ] {
        store::insert_with_source(
            &conn,
            &worker(),
            &grant(
                &folder.join(name),
                GrantKind::Subtree,
                AccessOperation::Read,
            ),
            None,
            source,
        )
        .unwrap();
    }
    store::insert_with_source(
        &conn,
        &worker(),
        &person,
        Some("el_path"),
        Some(GrantSource::Person),
    )
    .unwrap();
    let file = grant(
        &person.path.join("file"),
        GrantKind::File,
        AccessOperation::Read,
    );
    let ctx = super::super::test_support::test_ctx();
    let snapshot = policy_snapshot(&conn, &worker(), &ctx, true, Some(&file))
        .unwrap()
        .unwrap();
    assert!(snapshot.person_could_cover);
    let snapshot_no_cover = policy_snapshot(
        &conn,
        &worker(),
        &ctx,
        true,
        Some(&grant(
            &folder.join("other"),
            GrantKind::File,
            AccessOperation::Read,
        )),
    )
    .unwrap()
    .unwrap();
    assert!(!snapshot_no_cover.person_could_cover);
    let storage = folder.join("store");
    drop(conn);
    let policy = snapshot.resolve(&storage);
    assert!(!policy.grants.contains(&person));
    assert_eq!(policy.grants.len(), 4);
}

#[test]
fn grant_revoke_capability_requires_a_running_reader() {
    let gate = Arc::new(grant_revokes::Gate::default());
    let declared = || {
        let mut manifest = super::super::manifest::build_manifest();
        super::super::manifest::declare_grant_revokes(&mut manifest, &gate);
        manifest
            .capabilities
            .unwrap()
            .provides
            .iter()
            .any(|token| token == grant_revokes::CAPABILITY)
    };
    assert!(!declared());
    let running = gate.start_for_test();
    assert!(declared());
    assert!(!gate.programs_ready());
    drop(running);
    assert!(!declared());
}

#[test]
fn permissions_program_rows_have_card_provenance_and_revoke_without_stopping() {
    let dir = tempfile::tempdir().unwrap();
    let db = database(dir.path());
    let root = dir.path().join("project");
    let tree = dir.path().join("worktree");
    let tool = dir.path().join("tool");
    let (id, granted_at_ms) = {
        let conn = db.lock().unwrap();
        let holder = crate::db::access_grant_rows::holder_for_scope(&conn, &worker())
            .unwrap()
            .unwrap();
        let id = program_grants::insert(
            &conn,
            &program_grants::NewGrant {
                project_root: &root,
                project_id: None,
                worktrees: std::slice::from_ref(&tree),
                programs: std::slice::from_ref(&tool),
                card_ref: "el_escape",
                scope: &worker(),
                holder: &holder,
            },
        )
        .unwrap();
        let at = program_grants::list(&conn, None).unwrap()[0].granted_at_ms;
        store::end_scope_grants(&conn, &worker()).unwrap();
        (id, at)
    };
    let hex = id.strip_prefix("aftg_").unwrap();
    assert_eq!(hex.len(), 24);
    assert!(hex.bytes().all(|byte| byte.is_ascii_hexdigit()));
    let expected = json!({
        "id": id,
        "holder": {"kind": "project", "project_root": root},
        "module": "aft",
        "subject_label": "project",
        "scope": "programs",
        "scope_label": format!("Can run outside the sandbox: {}. Also in these checkouts: {}", tool.display(), tree.display()),
        "granted_at_ms": granted_at_ms,
        "card_ref": "el_escape",
        "source": "person"
    });
    let rows = list_all(&db);
    assert!(rows[0].get("words").is_some());
    assert_eq!(
        rows.into_iter().map(without_words).collect::<Vec<_>>(),
        [expected]
    );
    let filtered = |agent_id| {
        answer(
            Some(&db),
            &request(LIST_OPERATION, json!({"agent_id": agent_id})),
            |_| unreachable!(),
        )
        .unwrap()
    };
    assert_eq!(filtered("agent-alf"), json!({"grants": []}));
    assert_eq!(filtered("agent-other"), json!({"grants": []}));

    let direct = confirmation_summary(Some(&db), &id).unwrap_err();
    assert_eq!(direct.code, "permissions_confirm_unavailable");
    assert_eq!(
        direct.message,
        "Couldn't confirm the removal. No access was removed."
    );
    assert_eq!(list_all(&db).len(), 1);
    let revoke = admit(
        &cingulate(),
        &json!({"method": REVOKE_OPERATION, "params": {"id": id}}),
    )
    .unwrap();
    let revoke_once = || {
        answer(Some(&db), &revoke, |_| {
            panic!("a program revoke must not stop work")
        })
        .unwrap()
    };
    assert_eq!(revoke_once(), json!({"outcome": "revoked"}));
    assert_eq!(revoke_once()["outcome"], "not_found");
    assert!(list_all(&db).is_empty());
}

#[test]
fn permissions_program_table_is_optional_for_readonly_listing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("aft.db");
    let db = database(dir.path());
    let conn = db.into_inner().unwrap();
    for (name, kind) in [("folder", GrantKind::Subtree), ("file", GrantKind::File)] {
        store::insert(
            &conn,
            &head(),
            &grant(&dir.path().join(name), kind, AccessOperation::Read),
        )
        .unwrap();
    }
    conn.execute_batch("DROP TABLE program_grants").unwrap();
    let expected = list(&conn, None, &[]).unwrap();
    assert_eq!(expected["grants"].as_array().unwrap().len(), 2);
    drop(conn);

    let read = crate::db::open_readonly(&path).unwrap();
    assert_eq!(list(&read, None, &[]).unwrap(), expected);
    drop(read);

    let conn = crate::db::open(&path).unwrap();
    let id = program_grants::insert(
        &conn,
        &program_grants::NewGrant {
            project_root: dir.path(),
            project_id: None,
            worktrees: &[],
            programs: &[dir.path().join("tool")],
            card_ref: "el_head",
            scope: &head(),
            holder: &GrantHolder::Agent {
                agent_id: Some("agent-alf".into()),
            },
        },
    )
    .unwrap();
    drop(conn);
    let read = crate::db::open_readonly(&path).unwrap();
    let found = list(&read, None, &[]).unwrap();
    let found = found["grants"].as_array().unwrap();
    assert_eq!(&found[..2], expected["grants"].as_array().unwrap());
    assert_eq!(found[2]["id"], id);
    assert_eq!(
        found[2]["holder"],
        json!({"kind": "project", "project_root": dir.path()})
    );
    assert!(found[2].get("agent_id").is_none());
    assert!(found[2].get("ends_with_holder").is_none());
}

#[test]
fn permissions_list_keeps_the_program_grant_id_and_shows_the_relocated_folder() {
    let dir = tempfile::tempdir().unwrap();
    let conn = crate::db::open(&dir.path().join("aft.db")).unwrap();
    let old = dir.path().join("old");
    let moved = dir.path().join("moved");
    let id = program_grants::insert(
        &conn,
        &program_grants::NewGrant {
            project_root: &old,
            project_id: Some("pj-first"),
            worktrees: &[],
            programs: &[dir.path().join("tool")],
            card_ref: "card",
            scope: &head(),
            holder: &GrantHolder::Agent { agent_id: None },
        },
    )
    .unwrap();
    let mut projects = ProjectIndex::default();
    projects.add_root("pj-first", moved.clone(), vec![old.clone()]);
    projects.add_root("pj-later", old, vec![]);
    let result = list_with_projects(&conn, None, &[], Some(&projects)).unwrap();
    assert_eq!(result["grants"][0]["id"], id);
    assert_eq!(result["grants"][0]["holder"]["project_root"], json!(moved));
}

/// The fields a `permissions/v1` row may carry, and those it must.
const ROW_FIELDS: [&str; 16] = [
    "id",
    "agent_id",
    "holder",
    "module",
    "subject_label",
    "scope",
    "scope_label",
    "group",
    "methods",
    "expires_at_ms",
    "granted_at_ms",
    "card_ref",
    "source",
    "granted_at_bound",
    "ends_with_holder",
    "words",
];
const REQUIRED_ROW_FIELDS: [&str; 7] = [
    "id",
    "holder",
    "module",
    "subject_label",
    "scope",
    "scope_label",
    "granted_at_ms",
];

fn assert_contract_row(row: &Value) {
    let object = row.as_object().expect("row is an object");
    for field in object.keys() {
        assert!(
            ROW_FIELDS.contains(&field.as_str()),
            "unknown field {field}: {row}"
        );
    }
    for field in REQUIRED_ROW_FIELDS {
        assert!(object.contains_key(field), "missing {field}: {row}");
    }
    assert_eq!(row["module"], "aft");
    assert!(row["granted_at_ms"].is_u64(), "{row}");
    // Saved answers last until revoked or until their scope ends.
    assert!(row.get("expires_at_ms").is_none(), "{row}");
    assert!(row.get("group").is_none() && row.get("methods").is_none());
    if row["scope"] == "programs" {
        assert_eq!(row["holder"]["kind"], "project");
        assert!(row["holder"]["project_root"].is_string());
        assert_eq!(row["holder"].as_object().unwrap().len(), 2);
        assert!(row.get("agent_id").is_none());
        assert!(row.get("ends_with_holder").is_none());
        return;
    }
    assert!(["read", "read_write", "file_read", "file_read_write"]
        .contains(&row["scope"].as_str().unwrap()));
    // The row is listed under the holder's agent (a worker's owning head).
    assert_eq!(row["agent_id"], row["holder"]["agent_id"], "{row}");
    match row["holder"]["kind"].as_str() {
        Some("agent") => assert_eq!(row["holder"].as_object().unwrap().len(), 2, "{row}"),
        Some("worker") => {
            assert_eq!(row["holder"].as_object().unwrap().len(), 3, "{row}");
            assert!(row["holder"]["scope_ref"].is_string(), "{row}");
        }
        other => panic!("AFT never holds a grant as {other:?}: {row}"),
    }
}

fn without_words(mut row: Value) -> Value {
    row.as_object_mut().unwrap().remove("words");
    row
}

#[test]
fn permissions_list_rows_for_agent_and_worker_grants() {
    let dir = tempfile::tempdir().unwrap();
    let db = database(dir.path());
    let home = crate::policy_path::policy_path(dir.path()).join("home");
    let site = home.join("Work").join("site");
    let notes = home.join("Work").join("notes");
    {
        let conn = db.lock().unwrap();
        store::insert_from_card(
            &conn,
            &head(),
            &grant(&site, GrantKind::Subtree, AccessOperation::Read),
            Some("acc_1"),
        )
        .unwrap();
        // Widening the same folder keeps one row per folder per holder.
        store::insert_from_card(
            &conn,
            &head(),
            &grant(&site, GrantKind::Subtree, AccessOperation::Write),
            Some("acc_3"),
        )
        .unwrap();
        store::insert_from_card(
            &conn,
            &worker(),
            &grant(&notes, GrantKind::Subtree, AccessOperation::Read),
            Some("acc_2"),
        )
        .unwrap();
    }
    let rows = list(&db.lock().unwrap(), None, &[home.clone()]).unwrap();
    let rows = rows["grants"].as_array().unwrap().clone();
    assert_eq!(rows.len(), 2, "{rows:?}");
    rows.iter().for_each(assert_contract_row);
    // The label shows the folder the way the person's system writes it:
    // `~/Work/site` on macOS and Linux, `~\Work\site` on Windows.
    let label = |folder: &str| {
        if cfg!(windows) {
            format!(r"~\Work\{folder}")
        } else {
            format!("~/Work/{folder}")
        }
    };
    let agent = &rows[0];
    assert_eq!(
        agent["holder"],
        json!({"kind": "agent", "agent_id": "agent-alf"})
    );
    assert_eq!(agent["subject_label"], label("site"));
    assert_eq!(agent["scope"], "read_write");
    assert_eq!(
        agent["scope_label"],
        format!("read and change files in {}", label("site"))
    );
    assert_eq!(agent["card_ref"], "acc_3");
    let worker_row = &rows[1];
    assert_eq!(
        worker_row["holder"],
        json!({"kind": "worker", "agent_id": "agent-alf", "scope_ref": "scope:wkr-7f3a"})
    );
    assert_eq!(worker_row["agent_id"], "agent-alf");
    assert_eq!(
        worker_row["scope_label"],
        format!("read files in {}", label("notes"))
    );
    assert_ne!(agent["id"], worker_row["id"]);

    // The agent filter keeps the head's own grants and its workers'.
    let filtered = list(&db.lock().unwrap(), Some("agent-alf"), &[home.clone()]).unwrap();
    assert_eq!(filtered["grants"].as_array().unwrap().len(), 2);
    let other = list(&db.lock().unwrap(), Some("agent-other"), &[home]).unwrap();
    assert_eq!(other, json!({"grants": []}));
}

#[test]
fn permissions_list_drops_grants_whose_scope_ended() {
    let dir = tempfile::tempdir().unwrap();
    let db = database(dir.path());
    let notes = crate::policy_path::policy_path(dir.path()).join("notes");
    store::insert(
        &db.lock().unwrap(),
        &worker(),
        &grant(&notes, GrantKind::Subtree, AccessOperation::Read),
    )
    .unwrap();
    let id = list_all(&db)[0]["id"].as_str().unwrap().to_owned();
    // A saved answer ends with the scope that holds it: the daemon confirmed
    // the worker ended, so the row drops out and its id is unknown.
    store::end_scope_grants(&db.lock().unwrap(), &worker()).unwrap();
    assert!(list_all(&db).is_empty());
    assert_eq!(revoke(&db, &id, 0)["outcome"], "not_found");
}

#[test]
fn permissions_list_all_live_sources_have_times_and_remain_revocable() {
    use crate::db::access_grant_rows::GrantSource;
    let dir = tempfile::tempdir().unwrap();
    let db = database(dir.path());
    for (index, source) in [
        Some(GrantSource::Person),
        Some(GrantSource::HeadGrant),
        Some(GrantSource::HeadPolicy),
        None,
    ]
    .into_iter()
    .enumerate()
    {
        store::insert_with_source(
            &db.lock().unwrap(),
            &worker(),
            &grant(
                &dir.path().join(format!("source-{index}")),
                GrantKind::Subtree,
                AccessOperation::Read,
            ),
            source.map(|_| "acc_source"),
            source,
        )
        .unwrap();
    }
    let rows = list_all(&db);
    assert_eq!(rows.len(), 4);
    for (row, source) in rows
        .iter()
        .zip(["person", "head_grant", "head_policy", "unknown"])
    {
        assert_contract_row(row);
        assert_eq!(row["source"], source);
        assert!(
            row["granted_at_ms"].is_i64(),
            "every listed grant needs its time"
        );
        if source == "unknown" {
            assert_eq!(row["granted_at_bound"], "at_or_before");
        } else {
            assert!(row.get("granted_at_bound").is_none());
        }
        assert_eq!(
            revoke(&db, row["id"].as_str().unwrap(), 0),
            json!({"outcome":"revoked"})
        );
    }
    assert!(list_all(&db).is_empty());
}

#[test]
fn permissions_legacy_null_source_time_is_an_upper_bound_even_with_card() {
    let dir = tempfile::tempdir().unwrap();
    let db = database(dir.path());
    store::insert_with_source(
        &db.lock().unwrap(),
        &worker(),
        &grant(
            &dir.path().join("card"),
            GrantKind::Subtree,
            AccessOperation::Read,
        ),
        Some("acc_legacy"),
        None,
    )
    .unwrap();
    let rows = list_all(&db);
    assert_eq!(rows[0]["source"], "unknown");
    assert!(rows[0]["granted_at_ms"].is_i64());
    assert_eq!(rows[0]["granted_at_bound"], "at_or_before");
}

#[test]
fn permissions_materialized_launch_sources_have_exact_times_without_cards() {
    use crate::db::access_grant_rows::GrantSource;
    let dir = tempfile::tempdir().unwrap();
    let db = database(dir.path());
    let grants: Vec<_> = [
        GrantSource::HeadPolicy,
        GrantSource::HeadGrant,
        GrantSource::Unknown,
    ]
    .into_iter()
    .map(|source| {
        (
            grant(
                &dir.path().join(source.as_str()),
                GrantKind::Subtree,
                AccessOperation::Read,
            ),
            Some(source),
        )
    })
    .collect();
    let key = crate::db::remote_exec::PolicyKey {
        project_root: dir.path().display().to_string(),
        harness: "runner".into(),
        session: "worker".into(),
        principal: "reserved:broca".into(),
        owner: worker().owner,
        scope_ref: worker().scope_ref,
        epoch: worker().epoch,
        preset: "worker".into(),
    };
    store::materialize(&db.lock().unwrap(), &key, &json!([]), &grants).unwrap();
    let rows = list_all(&db);
    assert_eq!(rows.len(), grants.len());
    for (_, source) in grants {
        let expected = source.unwrap().as_str();
        let row = rows.iter().find(|row| row["source"] == expected).unwrap();
        assert_contract_row(row);
        assert!(row.get("granted_at_bound").is_none(), "{row}");
        assert!(row.get("card_ref").is_none(), "{row}");
    }
}

#[test]
fn permissions_revoke_makes_the_scope_ask_again_and_answers_not_found_twice() {
    let dir = tempfile::tempdir().unwrap();
    let db = database(dir.path());
    let root = dir.path().join("project");
    let outside = dir.path().join("outside");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    let outside = crate::policy_path::policy_path(&outside);
    store::insert_from_card(
        &db.lock().unwrap(),
        &worker(),
        &grant(&outside, GrantKind::Subtree, AccessOperation::Write),
        Some("acc_1"),
    )
    .unwrap();
    let decide = || {
        let mut policy = crate::access_policy::AccessPolicy::from_config(
            &Config::default(),
            &dir.path().join("store"),
            vec![crate::policy_path::policy_path(&root)],
            &dir.path().join("home"),
        );
        policy.grants = store::list(&db.lock().unwrap(), &worker()).unwrap();
        policy.decide(AccessOperation::Write, &outside.join("file.txt"), false)
    };
    assert_eq!(decide(), AccessDecision::Allow);
    let id = list_all(&db)[0]["id"].as_str().unwrap().to_owned();

    let mut stopped_for = Vec::new();
    let reply = answer(
        Some(&db),
        &request(REVOKE_OPERATION, json!({"id": id})),
        |grant| {
            let RevokedGrant::Local(row) = grant else {
                panic!("expected revoked local grant");
            };
            stopped_for.push((row.scope.clone(), row.path.clone()));
            0
        },
    )
    .unwrap();
    assert_eq!(reply, json!({"outcome": "revoked"}));
    assert_eq!(stopped_for, vec![(worker(), outside.clone())]);
    assert_eq!(decide(), AccessDecision::Ask, "the next call asks again");
    assert!(list_all(&db).is_empty());
    assert_eq!(revoke(&db, &id, 0)["outcome"], "not_found");
    assert_eq!(revoke(&db, "grt_99", 0)["outcome"], "not_found");
}

#[test]
fn permissions_revoke_reports_stopping_only_when_running_work_lost_access() {
    let dir = tempfile::tempdir().unwrap();
    let db = database(dir.path());
    let folder = crate::policy_path::policy_path(dir.path()).join("a");
    for scope in [head(), worker()] {
        store::insert(
            &db.lock().unwrap(),
            &scope,
            &grant(&folder, GrantKind::Subtree, AccessOperation::Read),
        )
        .unwrap();
    }
    let ids: Vec<String> = list_all(&db)
        .iter()
        .map(|row| row["id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        revoke(&db, &ids[0], 1),
        json!({"outcome": "revoked", "stopping": true})
    );
    assert_eq!(revoke(&db, &ids[1], 0), json!({"outcome": "revoked"}));
}

#[test]
fn permissions_refuse_callers_other_than_cingulate_and_stamped_desktop() {
    let body = json!({"method": REVOKE_OPERATION, "params": {"id": "aftg_1"}});
    for principal in [
        Some(Principal::Reserved {
            module_id: "plexus".into(),
        }),
        Some(Principal::Reserved {
            module_id: "prefrontal".into(),
        }),
        Some(Principal::Reserved {
            module_id: "aft".into(),
        }),
        Some(Principal::Unverified),
        None,
    ] {
        for body in [&body, &json!({"method": LIST_OPERATION, "params": {}})] {
            let identity = ManagementIdentity {
                principal: principal.clone(),
                ..Default::default()
            };
            let refused = admit(&identity, body).err().unwrap();
            assert_eq!(
                refused.code, "permissions_operator_required",
                "{principal:?}"
            );
        }
    }
    assert!(admit(&cingulate(), &body).is_ok());
    let mut desktop = ManagementIdentity {
        principal: Some(Principal::Direct),
        ..Default::default()
    };
    assert_eq!(
        admit(&desktop, &body).err().unwrap().code,
        "operator_carrier_required"
    );
    desktop.operator_app = Some(subc_protocol::peer::OperatorApp::new("alfonso-desktop", 42));
    assert!(admit(&desktop, &body).is_ok());
    // An admitted caller still sends well-formed parameters.
    for bad in [
        json!({"method": REVOKE_OPERATION, "params": {}}),
        json!({"method": REVOKE_OPERATION, "params": {"id": 7}}),
        json!({"method": LIST_OPERATION, "params": {"agent_id": 7}}),
        json!({"method": LIST_OPERATION, "params": []}),
    ] {
        assert_eq!(
            admit(&cingulate(), &bad).err().unwrap().code,
            "invalid_params"
        );
    }
    assert!(!is_request(&json!({"method": "permissions.list_all"})));
    assert!(is_request(&json!({"op": LIST_OPERATION})));
}

#[test]
fn permissions_subject_labels_show_home_as_tilde() {
    let homes = [PathBuf::from("/Users/person")];
    assert_eq!(display_path(Path::new("/Users/person"), &homes), "~");
    assert_eq!(
        display_path(Path::new("/Users/person/Work/x"), &homes),
        Path::new("~").join("Work").join("x").display().to_string()
    );
    let native = |path: &str| path.replace('/', std::path::MAIN_SEPARATOR_STR);
    assert_eq!(
        display_path(Path::new("/Users/personal/x"), &homes),
        native("/Users/personal/x")
    );
    assert_eq!(
        display_path(Path::new("/srv/data"), &[]),
        native("/srv/data")
    );
}

/// The published sample of AFT's `permissions/v1` rows
/// (`test-vectors/permissions-v1/aft-provider-list.json`): `permissions.list`
/// from this handler for agent, worker, and project grants. Ids and times are
/// pinned in the database so the reply is reproducible.
#[cfg(unix)]
#[test]
fn permissions_list_matches_the_published_sample() {
    use crate::db::access_grant_rows::GrantSource;
    let sample: Value = serde_json::from_str(include_str!(
        "../../../../test-vectors/permissions-v1/aft-provider-list.json"
    ))
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let db = database(dir.path());
    let home = PathBuf::from("/Users/person");
    {
        let conn = db.lock().unwrap();
        for (scope, path, kind, operation, card, source) in [
            (
                head(),
                "Work/site",
                GrantKind::Subtree,
                AccessOperation::Write,
                Some("acc_1"),
                Some(GrantSource::Person),
            ),
            (
                worker(),
                "Work/notes",
                GrantKind::Subtree,
                AccessOperation::Read,
                Some("acc_2"),
                Some(GrantSource::HeadGrant),
            ),
            (
                worker(),
                "Work/ref/spec.md",
                GrantKind::File,
                AccessOperation::Read,
                None,
                None,
            ),
            (
                worker(),
                "Work/tools",
                GrantKind::Subtree,
                AccessOperation::Read,
                None,
                Some(GrantSource::HeadPolicy),
            ),
        ] {
            store::insert_with_source(
                &conn,
                &scope,
                &grant(&home.join(path), kind, operation),
                card,
                source,
            )
            .unwrap();
        }
        for (index, path) in ["Work/site", "Work/notes", "Work/ref/spec.md", "Work/tools"]
            .into_iter()
            .enumerate()
        {
            conn.execute(
                "UPDATE access_grants SET grant_id=?1, granted_at_ms=1000000 WHERE path=?2",
                rusqlite::params![
                    format!("aftg_{:024}", index + 1),
                    home.join(path).to_string_lossy()
                ],
            )
            .unwrap();
        }
        let project_root = home.join("Work/site");
        let worktrees = [
            home.join("Work/site winter"),
            home.join(r#"Work/site "summer""#),
        ];
        let programs = [
            PathBuf::from("/opt/my tools/report"),
            PathBuf::from(r"/opt/my tools/show\raw"),
        ];
        for (index, checkouts, card_ref) in [
            (5, &[][..], "el_project"),
            (6, &worktrees[..], "el_project_and_worktrees"),
        ] {
            let id = program_grants::insert(
                &conn,
                &program_grants::NewGrant {
                    project_root: &project_root,
                    project_id: None,
                    worktrees: checkouts,
                    programs: &programs,
                    card_ref,
                    scope: &head(),
                    holder: &GrantHolder::Agent {
                        agent_id: Some("agent-alf".into()),
                    },
                },
            )
            .unwrap();
            conn.execute(
                "UPDATE program_grants SET id=?1, granted_at_ms=1000000 WHERE id=?2",
                rusqlite::params![format!("aftg_{index:024}"), id],
            )
            .unwrap();
        }
    }
    assert_eq!(sample["method"], LIST_OPERATION);
    assert_eq!(sample["route"]["principal"], "reserved:cingulate");
    let mut reply = list(&db.lock().unwrap(), None, &[home]).unwrap();
    for row in reply["grants"].as_array_mut().unwrap() {
        assert_contract_row(row);
        assert!(row.as_object_mut().unwrap().remove("words").is_some());
    }
    // The published fixture sorts object keys. Compare its bytes in that
    // order after ignoring the new member, as a legacy reader would.
    reply.sort_all_objects();
    assert_eq!(
        serde_json::to_string(&reply).unwrap(),
        serde_json::to_string(&sample["reply"]).unwrap()
    );
}

/// Pin provenance to Cingulate's tagged cross-provider sample. Its app-specific
/// fields differ from AFT's folder fields; the shared fields must be identical.
#[cfg(unix)]
#[test]
fn permissions_list_matches_published_grant_sources_sample() {
    use crate::db::access_grant_rows::GrantSource;
    use sha2::{Digest, Sha256};
    const JSON: &[u8] =
        include_bytes!("../../../../test-vectors/permissions-v1/provider-list-grant-sources.json");
    const JCS: &[u8] =
        include_bytes!("../../../../test-vectors/permissions-v1/provider-list-grant-sources.jcs");
    assert_eq!(
        format!("{:x}", Sha256::digest(JSON)),
        "139dcbcba60df326a5c025c10534cc7e33809c1799e07c38dbedccfc3aa7bd79"
    );
    assert_eq!(
        format!("{:x}", Sha256::digest(JCS)),
        "e186b0523685ee704bf6ada1e9fd1bd80af758d61d74472f2744ee2716f48ae6"
    );
    let sample: Value = serde_json::from_slice(JSON).unwrap();
    assert_eq!(serde_json::from_slice::<Value>(JCS).unwrap(), sample);
    let dir = tempfile::tempdir().unwrap();
    let db = database(dir.path());
    let home = PathBuf::from("/Users/person");
    let head = key("scope:head-cedar", 7);
    let worker = key("scope:wkr-cedar", 3);
    {
        let conn = db.lock().unwrap();
        store::register_scope(&conn, &head, None, &Config::default()).unwrap();
        store::register_agent(&conn, &head, "agent-cedar", true).unwrap();
        store::register_scope(&conn, &worker, Some(&head), &Config::default()).unwrap();
        store::register_worker(&conn, &worker).unwrap();
        for (index, source) in [
            Some(GrantSource::Person),
            Some(GrantSource::HeadGrant),
            Some(GrantSource::HeadPolicy),
            None,
        ]
        .into_iter()
        .enumerate()
        {
            let expected = &sample["reply"]["grants"][index];
            let path = home.join(format!("Work/source-{}", index + 1));
            store::insert_with_source(
                &conn,
                &worker,
                &grant(&path, GrantKind::Subtree, AccessOperation::Read),
                expected["card_ref"].as_str(),
                source,
            )
            .unwrap();
            conn.execute(
                "UPDATE access_grants SET grant_id=?1,granted_at_ms=?2 WHERE path=?3",
                rusqlite::params![
                    expected["id"].as_str().unwrap(),
                    expected["granted_at_ms"].as_i64().unwrap(),
                    path.to_string_lossy()
                ],
            )
            .unwrap();
        }
    }
    let mut reply = list(&db.lock().unwrap(), None, &[home]).unwrap();
    let mut expected = sample["reply"].clone();
    assert_eq!(reply["grants"].as_array().unwrap().len(), 4);
    for (index, (actual, expected)) in reply["grants"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .zip(expected["grants"].as_array_mut().unwrap())
        .enumerate()
    {
        assert_contract_row(actual);
        assert_eq!(actual["scope"], "read");
        assert_eq!(
            actual["subject_label"],
            format!("~/Work/source-{}", index + 1)
        );
        // This sample predates `ends_with_holder`; every row here is a
        // worker's, so each carries it. The ends-with-holder sample pins it.
        assert_eq!(actual["ends_with_holder"], true);
        actual.as_object_mut().unwrap().remove("ends_with_holder");
        actual.as_object_mut().unwrap().remove("words");
        for field in ["module", "scope", "subject_label", "scope_label"] {
            actual.as_object_mut().unwrap().remove(field);
            expected.as_object_mut().unwrap().remove(field);
        }
    }
    assert_eq!(reply, expected);
}

/// Pin `ends_with_holder` to Cingulate's tagged sample: a worker's rows carry
/// it, a head's row does not. Cingulate's app-specific fields differ from AFT's
/// folder fields, and its first row's `expires_at_ms` has no AFT counterpart
/// (AFT grants never expire), so those are dropped before comparing.
#[cfg(unix)]
#[test]
fn permissions_list_matches_published_ends_with_holder_sample() {
    use crate::db::access_grant_rows::GrantSource;
    use sha2::{Digest, Sha256};
    const JSON: &[u8] = include_bytes!(
        "../../../../test-vectors/permissions-v1/provider-list-ends-with-holder.json"
    );
    const JCS: &[u8] = include_bytes!(
        "../../../../test-vectors/permissions-v1/provider-list-ends-with-holder.jcs"
    );
    assert_eq!(
        format!("{:x}", Sha256::digest(JSON)),
        "1cbd85f525dd667cc3b00c36a908db386e99c0c6a40591d492f27cadeb3dacbc"
    );
    assert_eq!(
        format!("{:x}", Sha256::digest(JCS)),
        "8ac482f36c188b2f8dbb3845798af763418e91cec3b505566651a8dce0c0bc81"
    );
    let sample: Value = serde_json::from_slice(JSON).unwrap();
    assert_eq!(serde_json::from_slice::<Value>(JCS).unwrap(), sample);
    let dir = tempfile::tempdir().unwrap();
    let db = database(dir.path());
    let home = PathBuf::from("/Users/person");
    let head = key("scope:head-maple", 7);
    let worker = key("scope:wkr-maple", 3);
    {
        let conn = db.lock().unwrap();
        store::register_scope(&conn, &head, None, &Config::default()).unwrap();
        store::register_agent(&conn, &head, "agent-maple", true).unwrap();
        store::register_scope(&conn, &worker, Some(&head), &Config::default()).unwrap();
        store::register_worker(&conn, &worker).unwrap();
        for (index, (holder, source)) in [
            (&worker, GrantSource::HeadGrant),
            (&worker, GrantSource::HeadPolicy),
            (&head, GrantSource::Person),
        ]
        .into_iter()
        .enumerate()
        {
            let expected = &sample["reply"]["grants"][index];
            let path = home.join(format!("Work/lifetime-{}", index + 1));
            store::insert_with_source(
                &conn,
                holder,
                &grant(&path, GrantKind::Subtree, AccessOperation::Read),
                expected["card_ref"].as_str(),
                Some(source),
            )
            .unwrap();
            conn.execute(
                "UPDATE access_grants SET grant_id=?1,granted_at_ms=?2 WHERE path=?3",
                rusqlite::params![
                    expected["id"].as_str().unwrap(),
                    expected["granted_at_ms"].as_i64().unwrap(),
                    path.to_string_lossy()
                ],
            )
            .unwrap();
        }
    }
    let by_id = |rows: &mut Vec<Value>| {
        rows.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
    };
    let reply = list(&db.lock().unwrap(), None, &[home]).unwrap();
    let mut actual = reply["grants"].as_array().unwrap().clone();
    let mut expected = sample["reply"]["grants"].as_array().unwrap().clone();
    assert_eq!(actual.len(), 3);
    by_id(&mut actual);
    by_id(&mut expected);
    for (actual, expected) in actual.iter_mut().zip(expected.iter_mut()) {
        assert_contract_row(actual);
        actual.as_object_mut().unwrap().remove("words");
        for field in ["module", "scope", "subject_label", "scope_label"] {
            actual.as_object_mut().unwrap().remove(field);
            expected.as_object_mut().unwrap().remove(field);
        }
        expected.as_object_mut().unwrap().remove("expires_at_ms");
    }
    assert_eq!(actual, expected);
}

const EPOCH: u32 = 7;

fn is_confirmation(frame: &Frame) -> bool {
    frame.header.channel == 0
        && frame.header.ty == FrameType::Request
        && serde_json::from_slice::<Value>(&frame.body)
            .is_ok_and(|body| body["op"] == "operator.confirm")
}

async fn next_frame(daemon: &mut DuplexStream) -> Frame {
    tokio::time::timeout(Duration::from_secs(10), read_frame(daemon))
        .await
        .expect("permissions frame timed out")
        .unwrap()
        .unwrap()
}

async fn receive(daemon: &mut DuplexStream, channel: u16, corr: u64) -> Frame {
    loop {
        let frame = next_frame(daemon).await;
        assert!(
            !is_confirmation(&frame),
            "unexpected confirmation: {frame:?}"
        );
        if frame.header.channel == channel && frame.header.corr == corr {
            return frame;
        }
    }
}

async fn send(daemon: &mut DuplexStream, ty: FrameType, channel: u16, corr: u64, body: Vec<u8>) {
    let epoch = if channel == 0 { 0 } else { EPOCH };
    let frame = Frame::build(ty, control_flags(), channel, epoch, corr, body).unwrap();
    write_frame(daemon, &frame).await.unwrap();
}

async fn send_request(daemon: &mut DuplexStream, channel: u16, corr: u64, body: Value) {
    send(
        daemon,
        FrameType::Request,
        channel,
        corr,
        serde_json::to_vec(&body).unwrap(),
    )
    .await;
}

async fn call(daemon: &mut DuplexStream, channel: u16, corr: u64, body: Value) -> Frame {
    send_request(daemon, channel, corr, body).await;
    receive(daemon, channel, corr).await
}

fn error(frame: &Frame) -> ErrorBody {
    assert_eq!(frame.header.ty, FrameType::Error, "{frame:?}");
    serde_json::from_slice(&frame.body).unwrap()
}

fn result(frame: &Frame) -> Value {
    assert_eq!(frame.header.ty, FrameType::Response, "{frame:?}");
    serde_json::from_slice::<Value>(&frame.body).unwrap()["result"].clone()
}

struct PermissionDaemon {
    stream: DuplexStream,
    db: Arc<GrantDb>,
    module: std::thread::JoinHandle<Result<super::super::ModuleLoopExit, SubcError>>,
    _dir: tempfile::TempDir,
}

impl PermissionDaemon {
    fn shutdown(self) {
        drop(self.stream);
        self.module.join().unwrap().unwrap();
    }
}

async fn permission_daemon() -> PermissionDaemon {
    let dir = tempfile::tempdir().unwrap();
    let storage = dir.path().join("module-storage");
    let app = crate::test_app();
    let executor = Arc::new(Executor::new());
    let module_app = app.clone();
    let module_executor = executor.clone();
    let (mut daemon, module) = tokio::io::duplex(64 * 1024);
    let module_storage = storage.clone();
    let module_thread = crate::subc::task_scope_runtime::spawn_module_loop(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (read, write) = tokio::io::split(module);
        runtime.block_on(run_module_loop(
            read,
            write,
            &module_storage.join("absent-connection.json"),
            module_app,
            module_executor,
            |_, _| panic!("permissions routes must not execute commands"),
            None,
            false,
            usize::MAX,
            None,
            &module_storage,
            QuiescedLsp::ReapInBackground,
            None,
            None,
            None,
        ))
    });
    let hello = receive(&mut daemon, 0, HELLO_CORR).await;
    assert_eq!(hello.header.ty, FrameType::Hello);
    let hello: subc_protocol::ModuleHelloBody = serde_json::from_slice(&hello.body).unwrap();
    assert_eq!(
        hello.manifest.confirm_operations.as_deref().unwrap(),
        ["permissions.revoke"]
    );
    send(
        &mut daemon,
        FrameType::HelloAck,
        0,
        HELLO_CORR,
        serde_json::to_vec(&json!({
            "negotiated_ver": hello.protocol_ver,
            "subc_ops": ["operator.confirm"],
            "subc_capabilities": []
        }))
        .unwrap(),
    )
    .await;
    // Share the database the module opens itself: on macOS its startup opens
    // `<storage>/aft.db` (to withdraw earlier builds' macOS cards), and that
    // open replaces a handle installed under any other path. Opening the same
    // path returns the one shared handle, whichever side opens it first.
    std::fs::create_dir_all(&storage).unwrap();
    let db = app.open_db(&storage.join("aft.db")).unwrap();
    let folder = crate::policy_path::policy_path(dir.path()).join("notes");
    {
        let conn = db.lock().unwrap();
        store::register_scope(&conn, &head(), None, &Config::default()).unwrap();
        store::register_agent(&conn, &head(), "agent-alf", true).unwrap();
        store::insert_from_card(
            &conn,
            &head(),
            &grant(&folder, GrantKind::Subtree, AccessOperation::Read),
            Some("acc_1"),
        )
        .unwrap();
    }

    assert!(Arc::ptr_eq(&app.db().unwrap(), &db));
    PermissionDaemon {
        stream: daemon,
        db,
        module: module_thread,
        _dir: dir,
    }
}

async fn bind(
    daemon: &mut DuplexStream,
    channel: u16,
    principal: Option<Principal>,
    app: Option<OperatorApp>,
) {
    let identity =
        subc_protocol::BindIdentity::new("permissions", format!("permissions:{channel}"));
    let mut body = serde_json::to_value(ModuleControlRequest::RouteBind {
        route_channel: channel,
        epoch: EPOCH,
        target: RouteTarget::ManagementSurface {
            module_id: "aft".into(),
        },
        identity,
        principal,
        consumer_capabilities: None,
        admission_facts: Default::default(),
        scope: None,
        role_versions: None,
        call_mode: None,
    })
    .unwrap();
    if let Some(app) = app {
        body["operator_app"] = serde_json::to_value(app).unwrap();
    }
    let ack = call(daemon, 0, u64::from(channel), body).await;
    assert_eq!(ack.header.ty, FrameType::Response, "{ack:?}");
}

/// Cingulate may list and revoke, but AFT must not ask again on its route.
#[tokio::test]
async fn permissions_cingulate_route_serves_only_permissions_operations() {
    let mut harness = permission_daemon().await;
    let daemon = &mut harness.stream;
    bind(daemon, 41, cingulate().principal, None).await;
    let listed = result(
        &call(
            daemon,
            41,
            1,
            json!({"method": LIST_OPERATION, "params": {}}),
        )
        .await,
    );
    let rows = listed["grants"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "{listed}");
    assert_contract_row(&rows[0]);
    let id = rows[0]["id"].clone();

    // The route admits nothing else, not even another management operation.
    for body in [
        json!({"op": "memory.census"}),
        json!({"method": "diagnostics.findings", "params": {}}),
        json!({"op": "tool.call", "name": "read", "arguments": {"path": "x"}}),
        json!({"method": "permissions.list_all", "params": {}}),
    ] {
        assert_eq!(
            error(&call(daemon, 41, 2, body).await).code,
            "route_not_admitted"
        );
    }

    // A first-party route that is not the operator's is refused by name.
    bind(
        daemon,
        42,
        Some(Principal::Reserved {
            module_id: "prefrontal".into(),
        }),
        None,
    )
    .await;
    let refused = call(
        daemon,
        42,
        3,
        json!({"method": REVOKE_OPERATION, "params": {"id": id}}),
    )
    .await;
    assert_eq!(error(&refused).code, "permissions_operator_required");

    let revoke_body = json!({"method": REVOKE_OPERATION, "params": {"id": id}});
    assert_eq!(
        result(&call(daemon, 41, 4, revoke_body.clone()).await),
        json!({"outcome": "revoked"})
    );
    assert_eq!(
        result(&call(daemon, 41, 5, revoke_body).await)["outcome"],
        "not_found"
    );
    assert!(store::list(&harness.db.lock().unwrap(), &head())
        .unwrap()
        .is_empty());

    harness.shutdown();
}

const DESKTOP: u16 = 43;

async fn bind_desktop(daemon: &mut DuplexStream) {
    bind(
        daemon,
        DESKTOP,
        Some(Principal::Direct),
        Some(OperatorApp::new("alfonso-desktop", 42)),
    )
    .await;
}

async fn desktop_list(daemon: &mut DuplexStream, corr: u64) -> Value {
    result(&call(daemon, DESKTOP, corr, json!({"method": "permissions.list"})).await)["grants"]
        .clone()
}

async fn desktop_revoke(daemon: &mut DuplexStream, corr: u64, row: &Value) -> u64 {
    let body = json!({"method": "permissions.revoke", "params": {"id": row["id"]}});
    send_request(daemon, DESKTOP, corr, body).await;
    loop {
        let frame = next_frame(daemon).await;
        assert_ne!(
            (frame.header.channel, frame.header.corr),
            (DESKTOP, corr),
            "revoke completed before asking for confirmation: {frame:?}"
        );
        if is_confirmation(&frame) {
            let confirm: OperatorConfirmRequest = serde_json::from_slice(&frame.body).unwrap();
            assert_eq!(frame.header.epoch, 0);
            assert_eq!(confirm.route_channel, DESKTOP);
            assert_eq!(confirm.route_epoch, EPOCH);
            assert_eq!(confirm.kind, Some(OperatorConfirmKind::Operation));
            assert_eq!(confirm.operation.as_deref(), Some("permissions.revoke"));
            assert_eq!(
                confirm.summary,
                format!(
                    "Remove the agent's access to {}",
                    row["subject_label"].as_str().unwrap()
                )
            );
            return frame.header.corr;
        }
    }
}

async fn confirm(daemon: &mut DuplexStream, corr: u64) {
    send(
        daemon,
        FrameType::Response,
        0,
        corr,
        serde_json::to_vec(&OperatorConfirmReply::confirmed()).unwrap(),
    )
    .await;
}

#[tokio::test]
async fn permissions_desktop_revoke_waits_off_loop_and_keeps_grant_on_refusal() {
    let mut harness = permission_daemon().await;
    let daemon = &mut harness.stream;
    bind_desktop(daemon).await;
    let rows = desktop_list(daemon, 1).await;
    assert_eq!(rows.as_array().unwrap().len(), 1);
    let row = &rows[0];

    for (corr, refusal, reason, code, message) in [
        (
            2,
            OperatorRefusal::Declined,
            "backoff",
            "permissions_confirm_declined",
            "Confirmation was declined. No access was removed.",
        ),
        (
            5,
            OperatorRefusal::PresenceUnavailable,
            "provider_error",
            "permissions_confirm_unavailable",
            "Couldn't confirm the removal. No access was removed.",
        ),
    ] {
        let prompt = desktop_revoke(daemon, corr, row).await;
        // A list over the same route must read the same database while the
        // daemon is still holding the confirmation reply.
        assert_eq!(desktop_list(daemon, corr + 1).await, rows);
        let detail = json!({"reason": reason});
        let refused = ErrorBody::new(refusal.code(), "daemon refusal").with_detail(detail.clone());
        send(
            daemon,
            FrameType::Error,
            0,
            prompt,
            serde_json::to_vec(&refused).unwrap(),
        )
        .await;
        assert_eq!(
            error(&receive(daemon, DESKTOP, corr).await),
            ErrorBody::new(code, message).with_detail(detail)
        );
        assert_eq!(desktop_list(daemon, corr + 2).await, rows);
    }

    let prompt = desktop_revoke(daemon, 8, row).await;
    // A Response that does not carry a confirmation must also leave the row.
    send(
        daemon,
        FrameType::Response,
        0,
        prompt,
        br#"{"op":"operator.confirm","outcome":"unknown"}"#.to_vec(),
    )
    .await;
    assert_eq!(
        error(&receive(daemon, DESKTOP, 8).await).code,
        "permissions_confirm_unavailable"
    );
    assert_eq!(desktop_list(daemon, 9).await, rows);

    let prompt = desktop_revoke(daemon, 10, row).await;
    confirm(daemon, prompt).await;
    assert_eq!(
        result(&receive(daemon, DESKTOP, 10).await),
        json!({"outcome":"revoked"})
    );
    assert_eq!(desktop_list(daemon, 11).await, json!([]));
    harness.shutdown();
}

#[tokio::test]
async fn permissions_desktop_cancel_withdraws_remote_grant_confirmation() {
    let mut harness = permission_daemon().await;
    let id = remote_grant_rows::save(
        &harness.db.lock().unwrap(),
        &remote_grant_rows::Key {
            pairing_id: "device".into(),
            caller_id: "agent-remote".into(),
            project_id: "project".into(),
            root_kind: "folder",
            root_key: "root".into(),
        },
        harness._dir.path().join("remote-notes").to_str().unwrap(),
        remote_grant_rows::Mode::Read,
        "Remote notes",
        "remote-card",
    )
    .unwrap();
    let daemon = &mut harness.stream;
    bind_desktop(daemon).await;
    let rows = desktop_list(daemon, 1).await;
    let row = rows
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == id)
        .unwrap();

    let prompt = desktop_revoke(daemon, 2, row).await;
    send(daemon, FrameType::Cancel, DESKTOP, 2, Vec::new()).await;
    let (mut withdrew, mut replied) = (false, false);
    while !withdrew || !replied {
        let frame = next_frame(daemon).await;
        assert!(!is_confirmation(&frame), "cancel must not ask again");
        match (frame.header.channel, frame.header.corr) {
            (0, corr) if corr == prompt => {
                assert_eq!(frame.header.ty, FrameType::Cancel);
                assert_eq!(frame.header.epoch, 0);
                assert!(!withdrew, "duplicate withdrawal");
                withdrew = true;
            }
            (DESKTOP, 2) => {
                assert_eq!(error(&frame).code, "cancelled");
                assert!(!replied, "duplicate terminal reply");
                replied = true;
            }
            _ => {}
        }
    }
    confirm(daemon, prompt).await;
    assert_eq!(
        desktop_list(daemon, 3).await,
        rows,
        "late approval cannot revoke"
    );

    let next_prompt = desktop_revoke(daemon, 4, row).await;
    assert_ne!(next_prompt, prompt);
    confirm(daemon, next_prompt).await;
    assert_eq!(
        result(&receive(daemon, DESKTOP, 4).await),
        json!({"outcome":"revoked"})
    );
    assert!(!remote_grant_rows::exists(&harness.db.lock().unwrap(), &id).unwrap());
    harness.shutdown();
}
