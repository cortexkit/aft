//! The local-secret tables follow the unversioned additive pattern: writable
//! opens create them, the schema and reader floor stay at 29, and a schema-29
//! reader keeps opening the database.
use super::*;
use crate::local_secret::cards;
use tempfile::tempdir;

fn table_sql(conn: &Connection) -> Vec<(String, String)> {
    conn.prepare("SELECT name, sql FROM sqlite_master WHERE type='table' ORDER BY name")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

const TABLES: [&str; 2] = ["local_secret_pending_cards", "local_secret_source_a_rules"];

#[test]
fn local_secret_tables_are_additive_and_leave_the_schema_29_reader_and_floor_intact() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("aft.db");
    let old_schema = {
        let mut conn = Connection::open(&path).unwrap();
        assert_eq!(run_migrations_supported(&mut conn, 29).unwrap(), 29);
        conn.execute(
            "INSERT INTO host_state(key,value,updated_at) VALUES ('legacy','preserved',1)",
            [],
        )
        .unwrap();
        table_sql(&conn)
    };
    assert!(old_schema
        .iter()
        .all(|(name, _)| !TABLES.contains(&name.as_str())));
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

    let conn = open(&path).unwrap();
    assert_eq!(current_schema_version(&conn).unwrap(), 29);
    // Other writable-open steps also adjust tables, so compare the install
    // alone: remove the two tables, snapshot, and install them again.
    conn.execute_batch(
        "DROP TABLE local_secret_pending_cards; DROP TABLE local_secret_source_a_rules;",
    )
    .unwrap();
    let before_install = table_sql(&conn);
    crate::local_secret::install(&conn).unwrap();
    let current = table_sql(&conn);
    for (name, sql) in &before_install {
        let now = current.iter().find(|(table, _)| table == name);
        assert_eq!(
            now.map(|(_, sql)| sql),
            Some(sql),
            "existing table {name} changed"
        );
    }
    let added: Vec<&str> = current
        .iter()
        .map(|(name, _)| name.as_str())
        .filter(|name| !before_install.iter().any(|(old, _)| old == name))
        .collect();
    assert_eq!(added, TABLES);
    assert_eq!(current_schema_version(&conn).unwrap(), 29);
    conn.execute(
        "INSERT INTO local_secret_pending_cards (elicitation_id, scope_stamp, expires_at_ms)
         VALUES ('el_1', '{}', 1)",
        [],
    )
    .unwrap();
    drop(conn);

    // The real schema-29 reader: it opens the database with both tables present
    // and a pending row, and older rows read back unchanged.
    let mut previous_reader = Connection::open(&path).unwrap();
    assert_eq!(
        run_migrations_supported(&mut previous_reader, 29).unwrap(),
        29
    );
    let value: String = previous_reader
        .query_row("SELECT value FROM host_state WHERE key='legacy'", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(value, "preserved");
    drop(previous_reader);
    assert_eq!(std::fs::read(floor).unwrap(), before);
}

#[test]
fn feature_off_startup_peek_reads_a_database_without_local_secret_tables() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("aft.db");
    {
        let mut conn = Connection::open(&path).unwrap();
        assert_eq!(run_migrations_supported(&mut conn, 29).unwrap(), 29);
    }
    // Startup only peeks read-only; it must neither fail nor create the tables.
    let read = open_readonly(&path).unwrap();
    assert!(!cards::has_pending(&read).unwrap());
    let names = table_sql(&read);
    assert!(names
        .iter()
        .all(|(name, _)| !TABLES.contains(&name.as_str())));
}
