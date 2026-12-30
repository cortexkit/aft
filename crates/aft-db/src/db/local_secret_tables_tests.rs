//! The local-secret tables follow the unversioned additive pattern: writable
//! opens create them, the schema and reader floor stay at 29, and a schema-29
//! reader keeps opening the database.
use super::*;
use crate::local_secret::{
    cards,
    program_inputs::{self, Claim, Owner, PendingStart},
};
use tempfile::tempdir;

fn table_sql(conn: &Connection) -> Vec<(String, String)> {
    conn.prepare("SELECT name, sql FROM sqlite_master WHERE type='table' ORDER BY name")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

const TABLES: [&str; 3] = [
    "local_secret_pending_cards",
    "local_secret_pending_program_inputs",
    "local_secret_source_a_rules",
];

fn start(owner: Owner) -> PendingStart {
    PendingStart {
        start_id: "a".repeat(32),
        stamp: serde_json::from_value(serde_json::json!({
            "owner":{"kind":"reserved","module_id":"prefrontal-core"},
            "kind":"head","ref":"old-run","scope_epoch":9,"owner_authorized":true,
        }))
        .unwrap(),
        expires_at_ms: 100,
        owner: Some(owner),
    }
}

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
    // alone: remove the tables, snapshot, and install them again.
    for table in TABLES {
        conn.execute(&format!("DROP TABLE {table}"), []).unwrap();
    }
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
    let start = start(Owner::current());
    cards::record(
        &conn,
        &cards::PendingCard {
            elicitation_id: "el_1".into(),
            scope: cards::AuthorizationStamp::from(&start.stamp),
            expires_at_ms: 1,
        },
    )
    .unwrap();
    program_inputs::record(&conn, &start).unwrap();
    drop(conn);

    // The schema-29 reader still opens the database, and its card query sees
    // only the elicitation ID, not a program start it might try to withdraw.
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
    let old_cards = cards::pending(&previous_reader).unwrap();
    assert_eq!(old_cards.len(), 1);
    assert_eq!(old_cards[0].elicitation_id, "el_1");
    cards::settle(&previous_reader, "el_1").unwrap();
    assert!(cards::pending(&previous_reader).unwrap().is_empty());
    let starts = program_inputs::pending(&previous_reader).unwrap();
    assert_eq!(starts.len(), 1);
    assert_eq!(starts[0].start_id, start.start_id);
    assert_eq!(
        serde_json::to_value(&starts[0].stamp).unwrap(),
        serde_json::to_value(&start.stamp).unwrap()
    );
    assert!(
        cards::has_pending(&previous_reader).unwrap(),
        "new startup detects the starts-only database"
    );
    drop(previous_reader);
    assert_eq!(std::fs::read(floor).unwrap(), before);
}

#[test]
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn local_secret_program_input_claim_skips_live_owners_and_checks_the_old_owner_on_takeover() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("aft.db");
    let writer = open(&path).unwrap();
    let other = Connection::open(&path).unwrap();
    let owner = Owner::current();
    assert!(
        owner.birth.is_some(),
        "test needs an observable process birth"
    );
    let active = start(owner.clone());
    program_inputs::record(&writer, &active).unwrap();
    assert!(matches!(
        program_inputs::claim(&other, active.clone(), 99).unwrap(),
        Claim::Retry
    ));
    program_inputs::settle(&writer, &active).unwrap();

    let stale = start(Owner {
        pid: owner.pid,
        birth: Some("birth-before-pid-reuse".into()),
    });
    program_inputs::record(&writer, &stale).unwrap();
    let snapshot = program_inputs::pending(&other).unwrap().pop().unwrap();
    let Claim::Cancel(claimed) = program_inputs::claim(&writer, stale, 99).unwrap() else {
        panic!("a reused PID must not keep an old start alive");
    };
    assert_eq!(claimed.owner, Some(owner));
    assert!(matches!(
        program_inputs::claim(&other, snapshot, 99).unwrap(),
        Claim::Retry
    ));
}

#[test]
fn program_input_with_unobservable_birth_is_only_pruned_at_expiry() {
    let dir = tempdir().unwrap();
    let conn = open(&dir.path().join("aft.db")).unwrap();
    let start = start(Owner {
        pid: std::process::id(),
        birth: None,
    });
    program_inputs::record(&conn, &start).unwrap();
    assert!(matches!(
        program_inputs::claim(&conn, start.clone(), 99).unwrap(),
        Claim::Retry
    ));
    assert!(matches!(
        program_inputs::claim(&conn, start, 100).unwrap(),
        Claim::Ended
    ));
    assert!(program_inputs::pending(&conn).unwrap().is_empty());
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
