#![cfg_attr(test, allow(hidden_glob_reexports))]
pub use aft_db::db::*;

#[cfg(test)]
pub fn open(path: &Path) -> Result<TrackedConnection, OpenError> {
    open_with_mode(path, OpenMode::Deferred)
}

#[cfg(test)]
pub fn open_with_mode(path: &Path, mode: OpenMode) -> Result<TrackedConnection, OpenError> {
    crate::test_storage::assert_database(path);
    aft_db::db::open_with_mode(path, mode)
}

#[cfg(test)]
pub(crate) use display_records::test_support::{current_schema_version, run_migrations_supported};
#[cfg(test)]
mod codemode_owners_tests;
#[cfg(test)]
mod display_records_tests;

#[cfg(test)]
#[allow(unused_imports)]
pub use crate::live_db_files as file_identity;
#[cfg(test)]
#[allow(unused_imports)]
pub use lifecycle::{
    connection_snapshot, SqliteConnectionSnapshot, SqliteStore, SqliteStoreCount, TrackedConnection,
};
#[cfg(test)]
#[allow(unused_imports)]
use rusqlite::{Connection, OpenFlags, TransactionBehavior};
#[cfg(test)]
#[allow(unused_imports)]
use std::fmt;
#[cfg(test)]
#[allow(unused_imports)]
use std::path::Path;
#[cfg(test)]
#[allow(unused_imports)]
use std::time::Duration;

#[cfg(test)]
mod tests {
    use aft_db::db::tests::*;

    use super::*;

    use tempfile::tempdir;

    #[test]
    fn migration_v21_opens_v20_with_default_first_match_and_new_reader_floor() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("aft.db");
        let conn = Connection::open(&path).unwrap();
        for version in 1..=20 {
            apply_migration_statements(&conn, version).unwrap();
        }
        conn.execute("INSERT INTO schema_version(version) VALUES (20)", [])
            .unwrap();
        drop(conn);
        crate::reader_floor::raise(
            dir.path(),
            &[(crate::persisted_format::PersistedStore::AftDb, 20)],
        )
        .unwrap();
        assert!(crate::reader_floor::prepare(dir.path()).is_empty());
        let conn = open(&path).unwrap();
        // Opening migrates through every later version too, so the result is
        // the current schema; the v21 columns below must still be present.
        assert_eq!(schema_version(&conn), CURRENT_SCHEMA_VERSION);
        let columns = conn
            .prepare("PRAGMA table_info(bash_pattern_watches)")
            .unwrap()
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, bool>(3)?,
                    row.get::<_, Option<String>>(4)?,
                ))
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert!(columns.contains(&("each_line".into(), "INTEGER".into(), true, Some("0".into()))));
        assert!(columns.contains(&("match_batch".into(), "TEXT".into(), false, None)));
        let result_source_type: String = conn.query_row(
            "SELECT type FROM pragma_table_info('call_ledger') WHERE name = 'tool_result_source'",
            [], |row| row.get(0),
        ).unwrap();
        assert_eq!(result_source_type, "BLOB");
        assert_eq!(
            crate::reader_floor::read(dir.path())
                .unwrap()
                .unwrap()
                .get(crate::persisted_format::PersistedStore::AftDb),
            Some(u64::from(CURRENT_SCHEMA_VERSION))
        );
    }

    #[test]
    fn additive_task_owner_index_keeps_v18_schema_and_reader_floor() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("aft.db");
        let conn = Connection::open(&path).unwrap();
        for version in 1..=18 {
            apply_migration_statements(&conn, version).unwrap();
        }
        conn.execute("INSERT INTO schema_version(version) VALUES (18)", [])
            .unwrap();
        conn.execute(
            "INSERT INTO host_state(key, value, updated_at) VALUES ('compatibility', 'v18', 0)",
            [],
        )
        .unwrap();
        let table_schema = |conn: &Connection| {
            conn.prepare("SELECT name, sql FROM sqlite_master WHERE type = 'table' ORDER BY name")
                .unwrap()
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap()
        };
        let v18_tables = table_schema(&conn);
        assert!(!sqlite_names(&conn, "index").contains(&"idx_bash_tasks_task_owner".to_string()));
        drop(conn);

        // Today's startup baseline includes newer table formats; this fixture
        // intentionally models only the optional index on the historical schema.
        std::fs::write(
            crate::reader_floor::floor_path(dir.path()),
            br#"{"floor_schema":1,"stores":{"aft.db":18}}"#,
        )
        .unwrap();
        let floor_before = std::fs::read(crate::reader_floor::floor_path(dir.path())).unwrap();
        // Isolate the optional index at its historical table version; writable
        // opens now also perform later table-format migrations.
        let conn = Connection::open(&path).unwrap();
        ensure_additive_indexes(&conn).unwrap();
        assert_eq!(schema_version(&conn), 18);
        assert_eq!(
            crate::reader_floor::read(dir.path())
                .unwrap()
                .unwrap()
                .get(crate::persisted_format::PersistedStore::AftDb),
            Some(18)
        );
        assert_eq!(
            std::fs::read(crate::reader_floor::floor_path(dir.path())).unwrap(),
            floor_before
        );
        assert!(sqlite_names(&conn, "index").contains(&"idx_bash_tasks_task_owner".to_string()));
        // Scope-end indexes follow their tables: v18 has launch params and
        // remote-exec policies, but edit modes first exist at v26.
        let indexes = sqlite_names(&conn, "index");
        for index in [
            "idx_access_launch_params_scope",
            "idx_remote_exec_policies_scope",
        ] {
            assert!(indexes.contains(&index.to_string()), "{index}");
        }
        assert!(!indexes.contains(&"idx_catalog_edit_modes_scope".to_string()));
        assert_eq!(table_schema(&conn), v18_tables);
        assert_eq!(
            conn.query_row(
                "SELECT value FROM host_state WHERE key = 'compatibility'",
                [],
                |row| row.get::<_, String>(0)
            )
            .unwrap(),
            "v18"
        );
        drop(conn);

        // A v18 reader accepts these version gates and can still query every
        // table it knew before the optional performance index was installed.
        let legacy = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        assert_eq!(schema_version(&legacy), 18);
        assert_eq!(table_schema(&legacy), v18_tables);
        for (table, _) in v18_tables {
            let mut statement = legacy
                .prepare(&format!("SELECT * FROM \"{table}\" LIMIT 0"))
                .unwrap();
            assert!(statement.query([]).unwrap().next().unwrap().is_none());
        }
    }

    #[test]
    fn scope_end_indexes_keep_current_schema_and_reader_floor() {
        const TABLES: [&str; 3] = [
            "access_launch_params",
            "remote_exec_policies",
            "catalog_edit_modes",
        ];
        let table_schema = |conn: &Connection| {
            conn.prepare("SELECT name, sql FROM sqlite_master WHERE type = 'table' ORDER BY name")
                .unwrap()
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap()
        };
        let plan = |conn: &Connection, table: &str| {
            conn.prepare(&format!(
                "EXPLAIN QUERY PLAN DELETE FROM {table} WHERE owner=?1 AND scope_ref=?2 AND epoch=?3"
            ))
            .unwrap()
            .query_map(["o", "s", "1"], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
            .join("; ")
        };
        let dir = tempdir().unwrap();
        let path = dir.path().join("aft.db");
        drop(open(&path).unwrap());
        // Model the file as the build without these indexes left it.
        let conn = Connection::open(&path).unwrap();
        for table in TABLES {
            conn.execute(&format!("DROP INDEX IF EXISTS idx_{table}_scope"), [])
                .unwrap();
            assert!(plan(&conn, table).contains(&format!("SCAN {table}")));
        }
        let tables_before = table_schema(&conn);
        drop(conn);
        // The running build writes today's formats as the reader floor.
        assert!(crate::reader_floor::prepare(dir.path()).is_empty());
        let floor_path = crate::reader_floor::floor_path(dir.path());
        let floor_before = std::fs::read(&floor_path).unwrap();

        let conn = open(&path).unwrap();
        assert_eq!(schema_version(&conn), CURRENT_SCHEMA_VERSION);
        assert_eq!(std::fs::read(&floor_path).unwrap(), floor_before);
        assert_eq!(table_schema(&conn), tables_before);
        for table in TABLES {
            let plan = plan(&conn, table);
            assert!(
                plan.contains(&format!("SEARCH {table} USING INDEX idx_{table}_scope"))
                    && !plan.contains("SCAN"),
                "{table}: {plan}"
            );
        }
        drop(conn);

        // A rolled-back build at the same schema version and floor opens the
        // file without migrating, and reads every table it knows.
        assert!(crate::reader_floor::prepare(dir.path()).is_empty());
        assert_eq!(
            crate::reader_floor::read(dir.path())
                .unwrap()
                .unwrap()
                .get(crate::persisted_format::PersistedStore::AftDb),
            Some(u64::from(CURRENT_SCHEMA_VERSION))
        );
        let mut previous = Connection::open(&path).unwrap();
        assert_eq!(
            run_migrations_supported(&mut previous, CURRENT_SCHEMA_VERSION).unwrap(),
            CURRENT_SCHEMA_VERSION
        );
        for (table, _) in table_schema(&previous) {
            let mut statement = previous
                .prepare(&format!("SELECT * FROM \"{table}\" LIMIT 0"))
                .unwrap();
            assert!(statement.query([]).unwrap().next().unwrap().is_none());
        }
    }

    #[test]
    fn scope_end_times_table_is_ignored_by_a_rollback_open() {
        use crate::db::access_grants::{end_scope_grants, register_scope, scope_ended, ScopeKey};
        let dir = tempdir().unwrap();
        let path = dir.path().join("aft.db");
        let fresh = open(&path).unwrap();
        // Model a file the build without the optional end-time table wrote.
        fresh
            .execute_batch(
                "DROP TABLE access_scope_ends;
                 DROP INDEX idx_access_scopes_tombstones;",
            )
            .unwrap();
        drop(fresh);
        assert!(crate::reader_floor::prepare(dir.path()).is_empty());
        let floor_path = crate::reader_floor::floor_path(dir.path());
        let floor_before = std::fs::read(&floor_path).unwrap();

        let upgraded = open(&path).unwrap();
        assert_eq!(schema_version(&upgraded), CURRENT_SCHEMA_VERSION);
        let key = ScopeKey {
            owner: "owner".into(),
            scope_ref: "worker".into(),
            epoch: 1,
        };
        register_scope(&upgraded, &key, None, &crate::config::Config::default()).unwrap();
        end_scope_grants(&upgraded, &key).unwrap();
        let recorded: i64 = upgraded
            .query_row("SELECT COUNT(*) FROM access_scope_ends", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(recorded, 1);
        drop(upgraded);

        // The previous build uses the same version check, knows nothing of
        // the side table, and still sees the tombstone.
        assert_eq!(peek_schema_version(&path), Some(CURRENT_SCHEMA_VERSION));
        let mut rollback = Connection::open(&path).unwrap();
        assert_eq!(
            run_migrations_supported(&mut rollback, CURRENT_SCHEMA_VERSION).unwrap(),
            CURRENT_SCHEMA_VERSION
        );
        assert!(scope_ended(&rollback, &key).unwrap());
        assert_eq!(std::fs::read(&floor_path).unwrap(), floor_before);
    }

    #[test]
    fn result_source_migration_preserves_legacy_frames_and_sets_reader_floor() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("aft.db");
        let conn = Connection::open(&path).unwrap();
        for version in 1..=18 {
            apply_migration_statements(&conn, version).unwrap();
        }
        conn.execute("INSERT INTO schema_version(version) VALUES (18)", [])
            .unwrap();
        let legacy = br#"{"content":[{"type":"text","text":"legacy"}],"isError":true}"#;
        conn.execute("INSERT INTO call_ledger(carrier,call_key,digest,state,event_id,frame_type,frame_body) VALUES ('carrier','key','digest','Settled','event','Response',?1)", [legacy.as_slice()]).unwrap();
        drop(conn);
        assert!(crate::reader_floor::prepare(dir.path()).is_empty());
        let conn = open(&path).unwrap();
        assert_eq!(schema_version(&conn), CURRENT_SCHEMA_VERSION);
        let row = call_ledger::get_for_replay(
            &conn,
            &call_ledger::Key {
                carrier: "carrier".into(),
                call_key: "key".into(),
            },
        )
        .unwrap()
        .unwrap();
        assert_eq!(row.frame.unwrap().body, legacy);
        assert!(row.tool_result_source.is_none());
        assert_eq!(
            crate::reader_floor::read(dir.path())
                .unwrap()
                .unwrap()
                .get(crate::persisted_format::PersistedStore::AftDb),
            Some(u64::from(CURRENT_SCHEMA_VERSION))
        );
    }
}
#[cfg(test)]
pub mod compression_events;

#[cfg(test)]
pub mod call_ledger;

#[cfg(test)]
pub mod runner_harness_keys;

#[cfg(test)]
pub mod access_grant_rows;

#[cfg(test)]
pub mod rich_ui;

#[cfg(test)]
pub mod bash_tasks;
