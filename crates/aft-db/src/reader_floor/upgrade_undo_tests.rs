//! A storage root after `ck upgrade` and `ck upgrade --undo`: the program and
//! `aft.db` are the older ones again, and everything else is as the newer
//! program left it.

use std::path::Path;

use rusqlite::Connection;
use serde_json::{json, Value};

use super::*;

const SUPPORTED: u32 = crate::db::CURRENT_SCHEMA_VERSION;
const NEWER: u32 = SUPPORTED + 1;

fn database_path(root: &Path) -> PathBuf {
    root.join("aft.db")
}

/// A database that holds nothing but its schema number.
fn write_database(path: &Path, version: u32) {
    let _ = fs::remove_file(path);
    let conn = Connection::open(path).unwrap();
    conn.execute_batch("CREATE TABLE schema_version (version INTEGER NOT NULL PRIMARY KEY);")
        .unwrap();
    set_version(&conn, version);
}

fn set_version(conn: &Connection, version: u32) {
    conn.execute("DELETE FROM schema_version", []).unwrap();
    conn.execute("INSERT INTO schema_version(version) VALUES (?1)", [version])
        .unwrap();
}

/// The floor a newer program left behind.
fn write_newer_floor(root: &Path) {
    fs::write(
        floor_path(root),
        json!({
            "floor_schema": FLOOR_SCHEMA,
            "stores": {"aft.db": NEWER, "backup_meta": 6, "bash_task": 7, "future_store": 3},
        })
        .to_string(),
    )
    .unwrap();
}

fn stores(root: &Path) -> BTreeMap<String, u64> {
    read(root).unwrap().unwrap().stores
}

fn database_refused(root: &Path) -> bool {
    let path = database_path(root);
    persisted_format::gate(PersistedStore::AftDb, &path, &path, None).is_err()
}

fn assert_accepted(root: &Path) {
    let refusals = prepare_uncached(root);
    assert!(refusals.is_empty(), "{refusals:?}");
    assert!(!database_refused(root));
    let stores = stores(root);
    assert_eq!(stores["aft.db"], u64::from(SUPPORTED));
    assert_eq!(stores["backup_meta"], 6, "only aft.db may be lowered");
    assert_eq!(stores["bash_task"], 7);
    assert_eq!(stores["future_store"], 3);
}

fn assert_refused(root: &Path) {
    let refusals = prepare_uncached(root);
    assert_eq!(refusals.len(), 1, "{refusals:?}");
    assert_eq!(
        refusals[0],
        UnsupportedPersistedFormat::floor(
            PersistedStore::AftDb,
            floor_path(root),
            u64::from(NEWER)
        )
    );
    assert!(database_refused(root));
    assert_eq!(stores(root)["aft.db"], u64::from(NEWER));
}

#[test]
fn a_database_older_than_its_floor_entry_is_accepted_and_logged_once() {
    let root = tempfile::tempdir().unwrap();
    write_database(&database_path(root.path()), SUPPORTED);
    write_newer_floor(root.path());
    let ((), lines) = crate::logging::capture_log_lines(|| assert_accepted(root.path()));
    let lines = lines
        .iter()
        .filter(|line| line.contains("required aft.db"))
        .collect::<Vec<_>>();
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(
        lines[0].contains(&format!("format version {NEWER}"))
            && lines[0].contains(&format!("format version {SUPPORTED}")),
        "{lines:?}"
    );
}

#[test]
fn a_database_from_an_even_older_build_is_accepted_and_its_migration_is_covered() {
    let root = tempfile::tempdir().unwrap();
    write_database(&database_path(root.path()), SUPPORTED - 1);
    write_newer_floor(root.path());
    // `assert_accepted` expects this build's number: opening the database
    // migrates it, and the floor must cover that beforehand.
    assert_accepted(root.path());
}

#[test]
fn a_missing_database_has_nothing_to_misread() {
    let root = tempfile::tempdir().unwrap();
    write_newer_floor(root.path());
    assert_accepted(root.path());
    assert!(!database_path(root.path()).exists());
}

#[test]
fn a_database_newer_than_this_build_keeps_its_floor_entry() {
    let root = tempfile::tempdir().unwrap();
    write_database(&database_path(root.path()), NEWER);
    write_newer_floor(root.path());
    let before = fs::read(database_path(root.path())).unwrap();
    assert_refused(root.path());
    assert_eq!(fs::read(database_path(root.path())).unwrap(), before);
}

#[test]
fn a_database_without_a_readable_number_keeps_its_floor_entry() {
    let write_plain = |path: &Path, sql: &str| {
        Connection::open(path).unwrap().execute_batch(sql).unwrap();
    };
    let cases: [(&str, &dyn Fn(&Path)); 5] = [
        ("empty file", &|path| fs::write(path, b"").unwrap()),
        ("not a database", &|path| {
            fs::write(path, [b'x'; 8192]).unwrap()
        }),
        ("no schema table", &|path| {
            write_plain(path, "CREATE TABLE other (x INTEGER);")
        }),
        ("empty schema table", &|path| {
            write_plain(path, "CREATE TABLE schema_version (version INTEGER);")
        }),
        ("a folder", &|path| fs::create_dir(path).unwrap()),
    ];
    for (name, create) in cases {
        eprintln!("case: {name}");
        let root = tempfile::tempdir().unwrap();
        create(&database_path(root.path()));
        write_newer_floor(root.path());
        assert_refused(root.path());
    }
}

#[test]
fn a_locked_database_keeps_its_floor_entry() {
    let root = tempfile::tempdir().unwrap();
    let path = database_path(root.path());
    write_database(&path, SUPPORTED);
    write_newer_floor(root.path());
    let holder = Connection::open(&path).unwrap();
    holder.execute_batch("BEGIN EXCLUSIVE").unwrap();
    assert_refused(root.path());
}

/// A database whose last commit is still only in its write-ahead log, as a
/// stopped or killed program leaves it.
fn write_database_with_leftover_log(path: &Path, main: u32, log: u32, with_index: bool) {
    let source = tempfile::tempdir().unwrap();
    let live = source.path().join("aft.db");
    write_database(&live, main);
    let conn = Connection::open(&live).unwrap();
    conn.pragma_update(None, "journal_mode", "WAL").unwrap();
    conn.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
    set_version(&conn, log);
    for suffix in ["", "-wal", "-shm"] {
        if suffix == "-shm" && !with_index {
            continue;
        }
        let from = PathBuf::from(format!("{}{suffix}", live.display()));
        let to = PathBuf::from(format!("{}{suffix}", path.display()));
        fs::copy(from, to).unwrap();
    }
}

#[test]
fn a_number_that_is_only_in_the_leftover_log_counts() {
    for with_index in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let path = database_path(root.path());
        write_database_with_leftover_log(&path, SUPPORTED, NEWER, with_index);
        write_newer_floor(root.path());
        assert_refused(root.path());

        let root = tempfile::tempdir().unwrap();
        let path = database_path(root.path());
        write_database_with_leftover_log(&path, NEWER, SUPPORTED, with_index);
        write_newer_floor(root.path());
        assert_accepted(root.path());
    }
}

#[test]
fn a_database_this_process_has_open_is_not_opened_a_second_time() {
    let root = tempfile::tempdir().unwrap();
    let path = database_path(root.path());
    write_database(&path, SUPPORTED);
    let open = crate::db::open_readonly(&path).unwrap();
    let peeks = crate::db::schema_peek_count_for_test();
    assert_eq!(restored_database::readable(root.path()), None);
    assert_eq!(crate::db::schema_peek_count_for_test(), peeks);
    drop(open);
    assert_eq!(
        restored_database::readable(root.path()),
        Some(Database::Schema(SUPPORTED))
    );
}

#[test]
fn a_running_build_accepts_a_restored_database_on_its_next_check() {
    let root = tempfile::tempdir().unwrap();
    let path = database_path(root.path());
    write_database(&path, NEWER);
    write_newer_floor(root.path());
    assert_eq!(prepare(root.path()).len(), 1);

    // Prepare rewrote the floor, so let one check record the current file.
    refresh_refused(root.path()).unwrap();
    refresh_refused(root.path()).unwrap();
    assert!(database_refused(root.path()), "the database is still newer");
    assert_eq!(stores(root.path())["aft.db"], u64::from(NEWER));

    // Only the database changes; the floor file keeps its size and times.
    write_database(&path, SUPPORTED);
    let ((), lines) = crate::logging::capture_log_lines(|| refresh_refused(root.path()).unwrap());
    assert!(!database_refused(root.path()));
    assert_eq!(stores(root.path())["aft.db"], u64::from(SUPPORTED));
    assert_eq!(stores(root.path())["backup_meta"], 6);
    assert_eq!(
        lines
            .iter()
            .filter(|line| line.contains("required aft.db"))
            .count(),
        1,
        "{lines:?}"
    );
}

#[test]
fn reporting_on_a_restored_root_changes_nothing() {
    let root = tempfile::tempdir().unwrap();
    let path = database_path(root.path());
    write_newer_floor(root.path());
    let bytes = fs::read(floor_path(root.path())).unwrap();
    let standing = || standing_refusals(root.path(), &read(root.path()).unwrap().unwrap());
    assert!(standing().is_empty(), "no database");
    write_database(&path, SUPPORTED);
    assert!(standing().is_empty(), "restored database");
    write_database(&path, NEWER);
    assert_eq!(standing().len(), 1, "newer database");
    assert_eq!(fs::read(floor_path(root.path())).unwrap(), bytes);
}

fn format_floor(root: &Path) -> Value {
    serde_json::from_slice(&fs::read(format_floor_path(root)).unwrap()).unwrap()
}

#[test]
fn a_new_root_names_exactly_the_formats_undo_does_not_restore() {
    let root = tempfile::tempdir().unwrap();
    assert!(prepare_uncached(root.path()).is_empty());
    assert_eq!(
        format_floor(root.path()),
        json!({"floors": {"backup_meta": 5, "bash_task": 7}})
    );
}

#[test]
fn an_installation_without_the_file_gets_it_from_its_own_floor() {
    let root = tempfile::tempdir().unwrap();
    fs::write(
        floor_path(root.path()),
        json!({
            "floor_schema": FLOOR_SCHEMA,
            "stores": {"aft.db": SUPPORTED, "backup_meta": 6, "bash_task": 7},
        })
        .to_string(),
    )
    .unwrap();
    prepare_uncached(root.path());
    assert_eq!(
        format_floor(root.path()),
        json!({"floors": {"backup_meta": 6, "bash_task": 7}})
    );
}

#[test]
fn the_format_floor_is_raised_before_the_first_write_of_the_format() {
    let root = tempfile::tempdir().unwrap();
    prepare_uncached(root.path());
    crate::durability::take();
    publish_with_floor(root.path(), PersistedStore::BackupMeta, 6, || {
        assert_eq!(
            format_floor(root.path()),
            json!({"floors": {"backup_meta": 6, "bash_task": 7}})
        );
    })
    .unwrap();
    let synced = crate::durability::take()
        .into_iter()
        .filter(|(kind, _)| *kind == crate::durability::EventKind::FileSync)
        .map(|(_, path)| path)
        .collect::<Vec<_>>();
    assert_eq!(
        synced,
        [format_floor_path(root.path()), floor_path(root.path())],
        "both files are flushed, and the one ck reads comes first"
    );
}

#[test]
fn raising_the_format_floor_keeps_higher_values_and_unknown_keys() {
    let root = tempfile::tempdir().unwrap();
    fs::write(
        format_floor_path(root.path()),
        json!({
            "floors": {"backup_meta": 9, "bash_task": 1, "future_format": 4},
            "future_field": {"kept": true},
        })
        .to_string(),
    )
    .unwrap();
    prepare_uncached(root.path());
    assert_eq!(
        format_floor(root.path()),
        json!({
            "floors": {"backup_meta": 9, "bash_task": 7, "future_format": 4},
            "future_field": {"kept": true},
        })
    );
}

#[test]
fn a_format_floor_in_another_form_is_kept_and_blocks_the_raise() {
    for text in [
        "not json",
        "[]",
        "{}",
        r#"{"floors": []}"#,
        r#"{"floors": {"backup_meta": "5"}}"#,
        r#"{"floors": {"backup_meta": 0}}"#,
        r#"{"floors": {"other": 2147483648}}"#,
    ] {
        eprintln!("case: {text}");
        let root = tempfile::tempdir().unwrap();
        let path = format_floor_path(root.path());
        fs::write(&path, text).unwrap();
        let (refusals, lines) = crate::logging::capture_log_lines(|| prepare_uncached(root.path()));
        assert!(refusals.is_empty(), "{refusals:?}");
        assert_eq!(
            lines
                .iter()
                .filter(|line| line.contains(FORMAT_FLOOR_FILE))
                .count(),
            1,
            "{lines:?}"
        );
        let own = stores(root.path());
        assert!(!own.contains_key("backup_meta") && !own.contains_key("bash_task"));
        assert_eq!(
            own["aft.db"],
            u64::from(SUPPORTED),
            "the database may still be migrated, so its entry can't be missing"
        );

        let mut wrote = false;
        let result = publish_with_floor(root.path(), PersistedStore::BackupMeta, 6, || {
            wrote = true;
        });
        assert!(
            matches!(result, Err(FloorError::Unparseable { path: ref found, .. }) if *found == path),
            "{result:?}"
        );
        assert!(!wrote);
        assert_eq!(fs::read_to_string(&path).unwrap(), text);
    }
}
