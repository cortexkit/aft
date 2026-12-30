use super::*;
use crate::access_policy::AccessGrant;
use crate::config::Config;
use crate::db::access_grants::{self as store, register_agent, register_scope, register_worker};

fn key(name: &str, epoch: u64) -> ScopeKey {
    ScopeKey {
        owner: "owner".into(),
        scope_ref: name.into(),
        epoch,
    }
}

fn folder(path: &std::path::Path, operation: AccessOperation) -> AccessGrant {
    AccessGrant {
        path: path.to_path_buf(),
        kind: GrantKind::Subtree,
        operation,
    }
}

/// The folder `work/<name>` under the test's temporary directory, in the
/// form aft.db stores grant paths. Saving a grant refuses a relative path,
/// and a fixed Unix path such as `/work/x` is relative on Windows because it
/// names no drive.
fn work(dir: &tempfile::TempDir, name: &str) -> PathBuf {
    crate::policy_path::policy_path(dir.path())
        .join("work")
        .join(name)
}

/// A head `head` (agent `agent-alf`) at epoch 7 and its worker `worker`.
fn fixture() -> (tempfile::TempDir, crate::db::TrackedConnection) {
    let dir = tempfile::tempdir().unwrap();
    let conn = crate::db::open(&dir.path().join("aft.db")).unwrap();
    let config = Config::default();
    register_scope(&conn, &key("head", 7), None, &config).unwrap();
    register_agent(&conn, &key("head", 7), "agent-alf", true).unwrap();
    register_scope(&conn, &key("worker", 3), Some(&key("head", 7)), &config).unwrap();
    register_worker(&conn, &key("worker", 3)).unwrap();
    (dir, conn)
}

#[test]
fn scope_config_written_by_main_is_readable_on_rollback() {
    use crate::config::SandboxMode;

    // The sandbox and retired LSP portion of the Config reader at 77625289d0.
    // That reader defaults missing fields and ignores unknown fields.
    #[derive(Default, serde::Deserialize)]
    #[serde(default)]
    struct LegacyConfig {
        sandbox: LegacySandbox,
        restrict_to_project_root: bool,
        lsp_paths_extra: Vec<PathBuf>,
        lsp_auto_install_binaries: std::collections::HashSet<String>,
        lsp_inflight_installs: std::collections::HashSet<String>,
    }

    #[derive(Default, serde::Deserialize)]
    #[serde(default)]
    struct LegacySandbox {
        profile: LegacyRoles,
        write_allow: Vec<PathBuf>,
        read_deny: Vec<PathBuf>,
    }

    #[derive(serde::Deserialize)]
    #[serde(default)]
    struct LegacyRoles {
        worker: LegacyMode,
        head: LegacyMode,
    }

    impl Default for LegacyRoles {
        fn default() -> Self {
            Self {
                worker: LegacyMode::Relaxed,
                head: LegacyMode::Off,
            }
        }
    }

    #[derive(Debug, Copy, Clone, PartialEq, Eq, serde::Deserialize)]
    #[serde(rename_all = "lowercase")]
    enum LegacyMode {
        Off,
        Relaxed,
        Strict,
    }

    let dir = tempfile::tempdir().unwrap();
    let conn = crate::db::open(&dir.path().join("aft.db")).unwrap();
    let scope = key("head", 7);
    let mut config = Config {
        project_root: Some(dir.path().join("project")),
        ..Config::default()
    };
    config.file_access.outside_project = crate::config::OutsideProject::Refuse;
    config.sandbox.write_allow = vec![dir.path().join("work")];
    config.sandbox.read_deny = vec![dir.path().join("secrets")];
    for (worker, head, old_worker, old_head) in [
        (
            SandboxMode::Standard,
            SandboxMode::Credentials,
            LegacyMode::Relaxed,
            LegacyMode::Strict,
        ),
        (
            SandboxMode::Credentials,
            SandboxMode::Strict,
            LegacyMode::Strict,
            LegacyMode::Strict,
        ),
        (
            SandboxMode::Strict,
            SandboxMode::Off,
            LegacyMode::Strict,
            LegacyMode::Off,
        ),
        (
            SandboxMode::Off,
            SandboxMode::Standard,
            LegacyMode::Off,
            LegacyMode::Relaxed,
        ),
    ] {
        config.sandbox.profile.worker = worker;
        config.sandbox.profile.head = head;
        register_scope(&conn, &scope, None, &config).unwrap();

        let json = stored_scope_config(&conn);
        let legacy: LegacyConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(legacy.sandbox.profile.worker, old_worker);
        assert_eq!(legacy.sandbox.profile.head, old_head);
        assert_eq!(legacy.sandbox.write_allow, config.sandbox.write_allow);
        assert_eq!(legacy.sandbox.read_deny, config.sandbox.read_deny);
        assert!(legacy.restrict_to_project_root);
        assert!(legacy.lsp_paths_extra.is_empty());
        assert!(legacy.lsp_auto_install_binaries.is_empty());
        assert!(legacy.lsp_inflight_installs.is_empty());

        let snapshot: serde_json::Value = serde_json::from_str(&json).unwrap();
        for field in [
            "lsp_paths_extra",
            "lsp_auto_install_binaries",
            "lsp_inflight_installs",
        ] {
            assert_eq!(snapshot.get(field), Some(&serde_json::json!([])), "{field}");
        }

        let restored = store::scope_config(&conn, &scope).unwrap().unwrap();
        assert_eq!(restored.sandbox, config.sandbox);
        assert_eq!(restored.project_root, config.project_root);
        assert_eq!(
            restored.file_access.outside_project,
            config.file_access.outside_project
        );
    }
}

fn stored_scope_config(conn: &Connection) -> String {
    conn.query_row("SELECT config FROM access_scopes", [], |row| row.get(0))
        .unwrap()
}

#[test]
fn scope_config_reopens_snapshots_without_exact_levels() {
    use crate::config::SandboxMode;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("aft.db");
    let conn = crate::db::open(&path).unwrap();
    let scope = key("head", 7);
    let mut config = Config::default();
    config.sandbox.write_allow = vec![dir.path().join("relaxed")];
    register_scope(&conn, &scope, None, &config).unwrap();

    drop(conn);

    let reopened = crate::db::open(&path).unwrap();
    for (worker, head, expected_worker, expected_head) in [
        (
            "relaxed",
            "strict",
            SandboxMode::Standard,
            SandboxMode::Strict,
        ),
        ("off", "relaxed", SandboxMode::Off, SandboxMode::Standard),
        (
            "standard",
            "credentials",
            SandboxMode::Standard,
            SandboxMode::Credentials,
        ),
    ] {
        let snapshot = serde_json::json!({
            "restrict_to_project_root": false,
            "sandbox": {
                "profile": {"worker": worker, "head": head},
                "write_allow": config.sandbox.write_allow,
            },
        })
        .to_string();
        reopened
            .execute("UPDATE access_scopes SET config=?1", [&snapshot])
            .unwrap();

        let restored = store::scope_config(&reopened, &scope).unwrap().unwrap();
        assert_eq!(restored.sandbox.profile.worker, expected_worker);
        assert_eq!(restored.sandbox.profile.head, expected_head);
        assert_eq!(restored.sandbox.write_allow, config.sandbox.write_allow);
        assert_eq!(stored_scope_config(&reopened), snapshot);
    }
}

#[test]
fn scope_config_only_falls_back_when_exact_levels_are_absent() {
    use crate::config::SandboxMode;

    let (_dir, conn) = fixture();
    let scope = key("head", 7);
    let set_sandbox = |sandbox: serde_json::Value| {
        let snapshot =
            serde_json::json!({"restrict_to_project_root": false, "sandbox": sandbox}).to_string();
        conn.execute(
            "UPDATE access_scopes SET config=?1 WHERE scope_ref='head'",
            [&snapshot],
        )
        .unwrap();
    };

    set_sandbox(serde_json::json!({
        "profile": {"worker": "future", "head": "strict"},
        "levels": {"worker": "standard", "head": "credentials"},
    }));
    let restored = store::scope_config(&conn, &scope).unwrap().unwrap();
    assert_eq!(restored.sandbox.profile.worker, SandboxMode::Standard);
    assert_eq!(restored.sandbox.profile.head, SandboxMode::Credentials);

    for levels in [
        serde_json::Value::Null,
        serde_json::json!({"worker": "standard"}),
        serde_json::json!({"worker": "off", "head": "future"}),
    ] {
        set_sandbox(serde_json::json!({
            "profile": {"worker": "relaxed", "head": "strict"},
            "levels": levels,
        }));
        assert!(matches!(
            store::scope_config(&conn, &scope),
            Err(rusqlite::Error::FromSqlConversionFailure(..))
        ));
    }
}

#[test]
fn scope_config_reopens_outside_project_policy_without_defaulting() {
    use crate::config::OutsideProject;

    let (_dir, conn) = fixture();
    let scope = key("head", 7);
    for (doc, expected) in [
        (
            r#"{"restrict_to_project_root":true}"#,
            OutsideProject::Refuse,
        ),
        (r#"{"restrict_to_project_root":false}"#, OutsideProject::Ask),
        (
            r#"{"file_access":{"outside_project":"allow"},"restrict_to_project_root":true}"#,
            OutsideProject::Allow,
        ),
    ] {
        conn.execute("UPDATE access_scopes SET config=?1", [doc])
            .unwrap();
        assert_eq!(
            store::scope_config(&conn, &scope)
                .unwrap()
                .unwrap()
                .file_access
                .outside_project,
            expected
        );
    }
    for doc in [
        "not JSON",
        "{}",
        r#"{"restrict_to_project_root":"true"}"#,
        r#"{"file_access":{}}"#,
        r#"{"file_access":{"outside_project":"typo"}}"#,
        r#"{"file_access":null,"restrict_to_project_root":false}"#,
    ] {
        conn.execute("UPDATE access_scopes SET config=?1", [doc])
            .unwrap();
        assert!(
            store::scope_config(&conn, &scope).is_err(),
            "accepted {doc}"
        );
    }
}

#[test]
fn scope_config_with_ask_to_change_is_readable_as_ask_on_rollback() {
    use crate::config::OutsideProject;

    #[derive(serde::Deserialize)]
    struct OldSnapshot {
        file_access: OldFileAccess,
    }
    #[derive(serde::Deserialize)]
    struct OldFileAccess {
        outside_project: OldOutsideProject,
    }
    #[derive(Debug, PartialEq, serde::Deserialize)]
    #[serde(rename_all = "snake_case")]
    enum OldOutsideProject {
        Allow,
        Ask,
        Refuse,
    }

    let (_dir, conn) = fixture();
    let scope = key("head", 7);
    let mut config = Config::default();
    config.file_access.outside_project = OutsideProject::AskToChange;
    register_scope(&conn, &scope, None, &config).unwrap();

    let raw: String = conn
        .query_row(
            "SELECT config FROM access_scopes WHERE scope_ref = 'head'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let old: OldSnapshot = serde_json::from_str(&raw).unwrap();
    assert_eq!(old.file_access.outside_project, OldOutsideProject::Ask);
    let restored = store::scope_config(&conn, &scope).unwrap().unwrap();
    assert_eq!(
        restored.file_access.outside_project,
        OutsideProject::AskToChange
    );
}

#[test]
fn grant_rows_name_agent_and_worker_holders() {
    let (dir, conn) = fixture();
    store::insert_from_card(
        &conn,
        &key("head", 7),
        &folder(&work(&dir, "x"), AccessOperation::Write),
        Some("acc_1"),
    )
    .unwrap();
    store::insert_from_card(
        &conn,
        &key("worker", 3),
        &folder(&work(&dir, "y"), AccessOperation::Read),
        Some("acc_2"),
    )
    .unwrap();
    let rows = live_rows(&conn).unwrap();
    assert_eq!(rows.len(), 2, "{rows:?}");
    let head = rows
        .iter()
        .find(|row| row.scope.scope_ref == "head")
        .unwrap();
    assert_eq!(
        head.holder,
        GrantHolder::Agent {
            agent_id: Some("agent-alf".into())
        }
    );
    assert_eq!(head.card_ref.as_deref(), Some("acc_1"));
    assert_eq!(head.operation, AccessOperation::Write);
    let worker = rows
        .iter()
        .find(|row| row.scope.scope_ref == "worker")
        .unwrap();
    assert_eq!(
        worker.holder,
        GrantHolder::Worker {
            agent_id: Some("agent-alf".into()),
            scope_ref: "worker".into(),
        }
    );
    assert!(head.grant_id.starts_with("aftg_") && head.grant_id.len() == 29);
    assert_ne!(head.grant_id, worker.grant_id);
}

#[test]
fn grant_rows_widening_keeps_the_id_and_refreshes_time_and_card() {
    let (dir, conn) = fixture();
    let head = key("head", 7);
    let x = work(&dir, "x");
    store::insert_from_card(
        &conn,
        &head,
        &folder(&x, AccessOperation::Read),
        Some("acc_1"),
    )
    .unwrap();
    conn.execute("UPDATE access_grants SET granted_at_ms=5", [])
        .unwrap();
    let before = live_rows(&conn).unwrap().remove(0);
    // Answering read again changes nothing about the grant.
    store::insert_from_card(
        &conn,
        &head,
        &folder(&x, AccessOperation::Read),
        Some("acc_9"),
    )
    .unwrap();
    assert_eq!(live_rows(&conn).unwrap(), vec![before.clone()]);
    store::insert_from_card(
        &conn,
        &head,
        &folder(&x, AccessOperation::Write),
        Some("acc_2"),
    )
    .unwrap();
    let rows = live_rows(&conn).unwrap();
    assert_eq!(rows.len(), 1, "one row per folder per holder: {rows:?}");
    assert_eq!(rows[0].grant_id, before.grant_id);
    assert_eq!(rows[0].operation, AccessOperation::Write);
    assert_eq!(rows[0].card_ref.as_deref(), Some("acc_2"));
    assert!(rows[0].granted_at_ms > 5);
}

#[test]
fn grant_rows_leave_out_ended_and_superseded_scopes() {
    let (dir, conn) = fixture();
    store::insert(
        &conn,
        &key("head", 7),
        &folder(&work(&dir, "x"), AccessOperation::Read),
    )
    .unwrap();
    store::insert(
        &conn,
        &key("worker", 3),
        &folder(&work(&dir, "y"), AccessOperation::Read),
    )
    .unwrap();
    let worker_id = live_rows(&conn)
        .unwrap()
        .into_iter()
        .find(|row| row.scope.scope_ref == "worker")
        .unwrap()
        .grant_id;
    // A revived head registers a newer epoch: the old epoch's grants no
    // longer authorize its calls and are no longer listed.
    register_scope(&conn, &key("head", 8), None, &Config::default()).unwrap();
    store::end_scope_grants(&conn, &key("worker", 3)).unwrap();
    assert!(live_rows(&conn).unwrap().is_empty());
    assert_eq!(revoke_live(&conn, &worker_id).unwrap(), None);
}

#[test]
fn grant_rows_revoke_deletes_once() {
    let (dir, conn) = fixture();
    let y = work(&dir, "y");
    store::insert(&conn, &key("worker", 3), &folder(&y, AccessOperation::Read)).unwrap();
    let id = live_rows(&conn).unwrap().remove(0).grant_id;
    let revoked = revoke_live(&conn, &id).unwrap().expect("live grant");
    assert_eq!(revoked.path, y);
    assert!(store::list(&conn, &key("worker", 3)).unwrap().is_empty());
    assert_eq!(revoke_live(&conn, &id).unwrap(), None);
    assert_eq!(revoke_live(&conn, "aftg_unknown").unwrap(), None);
}

#[test]
fn grant_rows_migration_backfills_and_reruns() {
    let mut conn = Connection::open_in_memory().unwrap();
    conn.execute_batch("CREATE TABLE schema_version (version INTEGER NOT NULL PRIMARY KEY)")
        .unwrap();
    for version in 1..SCHEMA_VERSION {
        crate::db::apply_migration(&mut conn, version).unwrap();
    }
    conn.execute(
        "INSERT INTO access_grants(owner,scope_ref,epoch,path,kind,mode) VALUES ('o','s','1','/a','subtree','read')",
        [],
    )
    .unwrap();
    let before = now_ms();
    assert_eq!(
        crate::db::run_migrations_supported(&mut conn, SCHEMA_VERSION).unwrap(),
        SCHEMA_VERSION
    );
    let (id, at): (String, i64) = conn
        .query_row(
            "SELECT grant_id,granted_at_ms FROM access_grants",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert!(id.starts_with("aftg_"));
    assert!(at >= before, "a pre-27 grant shows the upgrade time");
    // A rollback that keeps the columns, then an older build writing a row,
    // then the upgrade again: the migration reruns and fills the new row.
    conn.execute("UPDATE schema_version SET version=26", [])
        .unwrap();
    conn.execute(
        "INSERT INTO access_grants(owner,scope_ref,epoch,path,kind,mode) VALUES ('o','s','1','/b','subtree','read')",
        [],
    )
    .unwrap();
    assert_eq!(
        crate::db::run_migrations_supported(&mut conn, SCHEMA_VERSION).unwrap(),
        SCHEMA_VERSION
    );
    let missing: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM access_grants WHERE grant_id IS NULL OR granted_at_ms IS NULL",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(missing, 0);
    let unchanged: String = conn
        .query_row(
            "SELECT grant_id FROM access_grants WHERE path='/a'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(unchanged, id);
}

#[test]
fn grant_sources_schema28_preserves_rows_and_refuses_schema27_reader() {
    let mut conn = Connection::open_in_memory().unwrap();
    crate::db::run_migrations_supported(&mut conn, 27).unwrap();
    conn.execute("INSERT INTO access_grants(owner,scope_ref,epoch,path,kind,mode,grant_id,granted_at_ms,card_ref) VALUES ('o','s','1','/a','subtree','read','preserved',123,'acc_old')", []).unwrap();
    assert_eq!(
        crate::db::run_migrations_supported(&mut conn, 28).unwrap(),
        28
    );
    let row = || {
        conn.query_row(
            "SELECT grant_id,granted_at_ms,card_ref,source FROM access_grants",
            [],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            },
        )
        .unwrap()
    };
    assert_eq!(row(), ("preserved".into(), 123, "acc_old".into(), None));
    assert!(matches!(
        crate::db::run_migrations_supported(&mut conn, 27),
        Err(crate::db::OpenError::DowngradeRefused {
            db_version: 28,
            supported: 27
        })
    ));
    assert_eq!(
        crate::db::run_migrations_supported(&mut conn, 28).unwrap(),
        28,
        "a supported retry remains readable"
    );
    let row = conn
        .query_row(
            "SELECT grant_id,granted_at_ms,card_ref,source FROM access_grants",
            [],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(row, ("preserved".into(), 123, "acc_old".into(), None));
    conn.execute("UPDATE schema_version SET version=27", [])
        .unwrap();
    assert_eq!(
        crate::db::run_migrations_supported(&mut conn, 28).unwrap(),
        28,
        "migration tolerates an additive-column rollback"
    );
    assert!(conn
        .execute("UPDATE access_grants SET source='invented'", [])
        .is_err());
}

/// Asked together, every scope has the holder it has when asked alone, in as
/// many statements as the scopes need and without reading other scopes.
#[test]
fn holders_asked_together_match_the_ones_asked_alone() {
    use crate::db::bash_tasks::query_plan_tests::{explain, record};
    let (_dir, mut conn) = fixture();
    let config = Config::default();
    let scope = |name: &str, epoch, parent: Option<&ScopeKey>| {
        register_scope(&conn, &key(name, epoch), parent, &config).unwrap();
        key(name, epoch)
    };
    let mut asked = vec![key("head", 7), key("worker", 3)];
    // Revived twice. As text, epoch 9 would come after epoch 10.
    for (epoch, agent) in [(9, "agent-ninth"), (10, "agent-tenth")] {
        let head = scope("head", epoch, None);
        register_agent(&conn, &head, agent, true).unwrap();
        asked.push(head);
    }
    // One parent as it registered, one whose own registration is missing, so
    // that its newest one counts, and one that never registered.
    for (name, parent) in [
        ("exact", Some(key("head", 9))),
        ("revived", Some(key("head", 8))),
        ("orphan", Some(key("nobody", 1))),
        ("parentless", None),
    ] {
        let worker = scope(name, 1, parent.as_ref());
        register_worker(&conn, &worker).unwrap();
        asked.push(worker);
    }
    let run = scope("run", 1, None);
    register_agent(&conn, &run, "agent-run", false).unwrap();
    let nameless = scope("nameless", 1, None);
    register_agent(&conn, &nameless, "", true).unwrap();
    asked.extend([run, nameless, scope("silent", 1, None), key("unknown", 1)]);
    // Enough others to need a second statement.
    for index in 0..SCOPES_PER_STATEMENT {
        let head = scope(&format!("other-{index}"), 1, None);
        register_agent(&conn, &head, &format!("agent-{index}"), true).unwrap();
        asked.push(head);
    }

    let mut alone = HashMap::new();
    for scope in &asked {
        if let Some(holder) = holder_for_scope(&conn, scope).unwrap() {
            alone.insert(scope.clone(), holder);
        }
    }
    let (together, statements) = record(&mut conn, |conn| holders_for_scopes(conn, &asked));
    let together = together.unwrap();
    assert_eq!(together, alone);
    assert_eq!(together.len(), asked.len() - 3);
    let worker = |name: &str| together[&key(name, 1)].agent_id();
    assert_eq!(worker("exact"), Some("agent-ninth"));
    assert_eq!(worker("revived"), Some("agent-tenth"));
    assert_eq!(worker("orphan"), None);
    assert_eq!(statements.len(), 2);
    for statement in &statements {
        let plan = explain(&conn, &statement.sql);
        for table in ["SEARCH a ", "SEARCH s ", "SEARCH h "] {
            assert!(plan.contains(table), "{plan}");
        }
    }
    assert!(holders_for_scopes(&conn, &[]).unwrap().is_empty());
}

#[test]
fn withdrawal_deletes_grants_saved_on_a_clock_ahead_of_afts_now() {
    let (dir, conn) = fixture();
    let now = 1_700_000_000_000_i64;
    let x = work(&dir, "x");

    store::insert(&conn, &key("head", 7), &folder(&x, AccessOperation::Read)).unwrap();
    let id = live_rows(&conn).unwrap().remove(0).grant_id;

    // Saved a year ahead while the clock was wrong; clock now back to `now`.
    conn.execute(
        "UPDATE access_grants SET granted_at_ms=?1",
        params![now + 365 * 24 * 3_600_000],
    )
    .unwrap();
    assert!(matches!(
        revoke_live_through_at(&conn, &id, Some(now), now).unwrap(),
        Revoke::Revoked(_)
    ));
    assert!(live_rows(&conn).unwrap().is_empty());

    // Future save time counts as before the request even if the click's
    // timestamp is also ahead of AFT's clock.
    store::insert(&conn, &key("head", 7), &folder(&x, AccessOperation::Read)).unwrap();
    let id = live_rows(&conn).unwrap().remove(0).grant_id;
    conn.execute(
        "UPDATE access_grants SET granted_at_ms=?1",
        params![now + 10_000],
    )
    .unwrap();
    assert!(matches!(
        revoke_live_through_at(&conn, &id, Some(now + 5_000), now).unwrap(),
        Revoke::Revoked(_)
    ));

    // A real re-grant after the request on a sane clock is still kept.
    store::insert(&conn, &key("head", 7), &folder(&x, AccessOperation::Read)).unwrap();
    let id = live_rows(&conn).unwrap().remove(0).grant_id;
    conn.execute(
        "UPDATE access_grants SET granted_at_ms=?1",
        params![now - 100],
    )
    .unwrap();
    assert_eq!(
        revoke_live_through_at(&conn, &id, Some(now - 200), now).unwrap(),
        Revoke::KeptRegranted
    );
    assert_eq!(live_rows(&conn).unwrap().len(), 1);
}

#[test]
fn remote_withdrawal_deletes_grants_saved_on_a_clock_ahead_of_afts_now() {
    use crate::db::remote_grant_rows::{self, Mode};

    let (dir, conn) = fixture();
    let now = 1_700_000_000_000_i64;
    let key = remote_grant_rows::Key {
        pairing_id: "pair".into(),
        caller_id: "caller".into(),
        project_id: "project".into(),
        root_kind: "main",
        root_key: "root".into(),
    };
    let folder = work(&dir, "remote").to_string_lossy().into_owned();
    let id = remote_grant_rows::save(&conn, &key, &folder, Mode::Read, "read", "card").unwrap();

    conn.execute(
        "UPDATE remote_folder_grants SET granted_at_ms=?1",
        params![now + 86_400_000],
    )
    .unwrap();
    assert_eq!(
        remote_grant_rows::revoke_through_at(&conn, &id, Some(now - 1_000), now).unwrap(),
        Revoke::Revoked(())
    );
    assert!(!remote_grant_rows::exists(&conn, &id).unwrap());

    let id = remote_grant_rows::save(&conn, &key, &folder, Mode::Read, "read", "card").unwrap();
    conn.execute(
        "UPDATE remote_folder_grants SET granted_at_ms=?1",
        params![now - 100],
    )
    .unwrap();
    assert_eq!(
        remote_grant_rows::revoke_through_at(&conn, &id, Some(now - 200), now).unwrap(),
        Revoke::KeptRegranted
    );
    assert!(remote_grant_rows::exists(&conn, &id).unwrap());
}
