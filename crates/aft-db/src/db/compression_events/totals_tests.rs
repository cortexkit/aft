use super::totals_index::{
    build_observed, Build, Schedule, BUILD_AT_OPEN_ROWS, RETRY_AFTER_LONG_BUILD,
};
use super::*;
use crate::db::DbMutex;
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

/// A build limit that no test build reaches.
const NO_LIMIT: Duration = Duration::from_secs(60 * 60);

const HARNESS: &str = "opencode";
const PROJECT: &str = "project-a";
const SESSION: &str = "session-1";

fn insert(conn: &Connection, project_key: &str, task_id: &str, created_at: i64) -> i64 {
    insert_compression_event(conn, &event(project_key, task_id, created_at))
        .unwrap()
        .unwrap()
}

fn event<'a>(project_key: &'a str, task_id: &'a str, created_at: i64) -> CompressionEventRow<'a> {
    CompressionEventRow {
        harness: HARNESS,
        session_id: Some(SESSION),
        project_key,
        tool: "bash",
        task_id: Some(task_id),
        compressor: "test",
        original_bytes: 400,
        compressed_bytes: 160,
        original_tokens: 100,
        compressed_tokens: 40,
        created_at,
    }
}

fn store(events: usize) -> (tempfile::TempDir, Arc<DbMutex>) {
    let dir = tempfile::tempdir().unwrap();
    let conn = crate::db::open(&dir.path().join("aft.db")).unwrap();
    let tx = conn.unchecked_transaction().unwrap();
    for index in 0..events {
        insert(&tx, PROJECT, &format!("task-{index}"), 1);
    }
    tx.commit().unwrap();
    (dir, Arc::new(DbMutex::new(conn)))
}

fn exact(conn: &Connection) -> (CompressionAggregate, CompressionAggregate) {
    (
        aggregate_for_project(conn, HARNESS, PROJECT).unwrap(),
        aggregate_for_session(conn, HARNESS, PROJECT, SESSION).unwrap(),
    )
}

fn sum(
    cache: &CompressionAggregateCache,
    db: &DbMutex,
    during_sum: impl FnOnce(),
) -> (CompressionAggregate, CompressionAggregate) {
    let key = SessionAggregateKey::new(HARNESS, PROJECT, SESSION);
    let epoch = cache.epoch.load(Ordering::Acquire);
    cache
        .sum_beside_shared_connection(
            db,
            db.lock().unwrap(),
            &key,
            epoch,
            SharedWait::Queue,
            during_sum,
        )
        .unwrap()
        .unwrap()
}

fn validated(
    cache: &CompressionAggregateCache,
    conn: &TrackedConnection,
) -> Option<(CompressionAggregate, CompressionAggregate)> {
    cache
        .validated_for_status(conn, HARNESS, PROJECT, SESSION)
        .unwrap()
}

/// SQL that `db`'s connection finishes while `run` runs, on any thread.
fn shared_statements(db: &DbMutex, run: impl FnOnce()) -> Vec<String> {
    use rusqlite::trace::{TraceEvent, TraceEventCodes};
    static ONE_TRACE: Mutex<()> = Mutex::new(());
    static SEEN: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let _one = ONE_TRACE.lock();
    SEEN.lock().clear();
    db.lock()
        .unwrap()
        .trace_v2(
            TraceEventCodes::SQLITE_TRACE_PROFILE,
            Some(|event: TraceEvent<'_>| {
                if let TraceEvent::Profile(statement, _) = event {
                    SEEN.lock().push(statement.sql().into_owned());
                }
            }),
        )
        .unwrap();
    run();
    db.lock()
        .unwrap()
        .trace_v2(
            TraceEventCodes::empty(),
            None::<fn(rusqlite::trace::TraceEvent<'_>)>,
        )
        .unwrap();
    std::mem::take(&mut *SEEN.lock())
}

fn reads_history(sql: &String) -> bool {
    sql.contains("SELECT SUM(events), SUM(original)")
}

#[test]
fn background_refresh_never_sums_history_on_the_shared_connection() {
    let (_dir, db) = store(300);
    let cache = Arc::new(CompressionAggregateCache::default());
    let statements = shared_statements(&db, || {
        let (tx, rx) = mpsc::channel();
        cache.refresh_for_status(
            Arc::clone(&db),
            HARNESS.into(),
            PROJECT.into(),
            SESSION.into(),
            Arc::new(move || tx.send(()).unwrap()),
        );
        rx.recv_timeout(Duration::from_secs(60)).unwrap();
    });
    assert!(!statements.is_empty());
    assert!(!statements.iter().any(reads_history), "{statements:?}");
    let conn = db.lock().unwrap();
    let totals = exact(&conn);
    assert_eq!(totals.0.events, 300);
    assert_eq!(validated(&cache, &conn), Some(totals));
}

#[test]
fn status_request_never_sums_history_on_the_shared_connection() {
    let (_dir, db) = store(300);
    let cache = CompressionAggregateCache::default();
    let mut totals = None;
    let statements = shared_statements(&db, || {
        let conn = db.try_lock().unwrap();
        totals = cache
            .aggregates_for_status(&db, conn, HARNESS, PROJECT, SESSION)
            .unwrap();
    });
    assert!(!statements.is_empty());
    assert!(!statements.iter().any(reads_history), "{statements:?}");
    assert_eq!(totals, Some(exact(&db.lock().unwrap())));
}

/// After a start, every open session asks for its totals at once.
#[test]
fn simultaneous_refreshes_sum_the_shared_project_once() {
    let (_dir, db) = store(300);
    let cache = Arc::new(CompressionAggregateCache::default());
    let (tx, rx) = mpsc::channel();
    let held = db.lock().unwrap();
    for session in 0..5 {
        let tx = tx.clone();
        cache.refresh_for_status(
            Arc::clone(&db),
            HARNESS.into(),
            PROJECT.into(),
            format!("session-{session}"),
            Arc::new(move || tx.send(()).unwrap()),
        );
    }
    drop(held);
    for _ in 0..5 {
        rx.recv_timeout(Duration::from_secs(60)).unwrap();
    }
    assert_eq!(
        cache.aggregate_scan_count_for_test(),
        6,
        "one sum per session and one for their project"
    );
}

/// The sum is held open while the shared connection inserts and another
/// connection commits. Both finish first, and the stored totals include them.
#[test]
fn shared_connection_stays_free_while_history_is_summed() {
    let (dir, db) = store(300);
    let external = crate::db::open(&dir.path().join("aft.db")).unwrap();
    let cache = CompressionAggregateCache::default();
    let totals = sum(&cache, &db, || {
        let conn = db.try_lock().expect("the sum must not hold the connection");
        let id = insert(&conn, PROJECT, "local", 2);
        cache.record_successful_insert(&conn, &event(PROJECT, "local", 2), id);
        drop(conn);
        insert(&external, PROJECT, "external", 2);
        insert(&external, "project-b", "unrelated", 2);
    });
    let conn = db.lock().unwrap();
    assert_eq!(totals.0.events, 302);
    assert_eq!(totals, exact(&conn));
    assert_eq!(validated(&cache, &conn), Some(totals));
    // The stored totals end at the newest event, so an insert extends them.
    let scans = cache.aggregate_scan_count_for_test();
    let id = insert(&conn, PROJECT, "next", 2);
    cache.record_successful_insert(&conn, &event(PROJECT, "next", 2), id);
    assert_eq!(validated(&cache, &conn), Some(exact(&conn)));
    assert_eq!(cache.aggregate_scan_count_for_test(), scans);
}

/// Retention deletes events and adds them to the rollups while the sum is
/// open. An event folded before anyone counted it must not go missing.
#[test]
fn retention_during_the_sum_cannot_change_or_lose_events() {
    for warm in [false, true] {
        let (_dir, db) = store(300);
        let cache = CompressionAggregateCache::default();
        let now = RETENTION_AGE_MS + 100;
        if warm {
            sum(&cache, &db, || {});
            insert(&db.lock().unwrap(), PROJECT, "after-warm-up", now);
        }
        let before = exact(&db.lock().unwrap());
        let summed = sum(&cache, &db, || {
            let mut conn = db.try_lock().unwrap();
            insert(&conn, PROJECT, "old", 1);
            insert(&conn, "project-b", "newest", now);
            assert_eq!(prune_compression_events(&mut conn, now).unwrap(), 301);
        });
        assert_eq!(summed, before, "one snapshot, untouched by retention");
        let after = exact(&db.lock().unwrap());
        assert_eq!(after.0.events, before.0.events + 1);
        assert_eq!(
            validated(&cache, &db.lock().unwrap()),
            None,
            "totals that miss an event must not pass as current"
        );
        assert_eq!(sum(&cache, &db, || {}), after);
        assert_eq!(validated(&cache, &db.lock().unwrap()), Some(after));
    }
}

/// Two sessions refresh the same project. The slower one read an older
/// project total and must not store it over the newer one.
#[test]
fn a_slower_refresh_keeps_the_newer_project_total() {
    let (_dir, db) = store(10);
    let cache = CompressionAggregateCache::default();
    let totals = sum(&cache, &db, || {
        insert(&db.lock().unwrap(), PROJECT, "later", 2);
        sum(&cache, &db, || {});
    });
    assert_eq!(totals.0.events, 11);
    assert_eq!(totals, exact(&db.lock().unwrap()));
}

#[test]
fn a_status_request_does_not_queue_to_store_its_totals() {
    let (_dir, db) = store(10);
    let cache = CompressionAggregateCache::default();
    let key = SessionAggregateKey::new(HARNESS, PROJECT, SESSION);
    let mut held = None;
    let totals = cache
        .sum_beside_shared_connection(&db, db.lock().unwrap(), &key, 0, SharedWait::Never, || {
            held = Some(db.lock().unwrap())
        })
        .unwrap();
    let conn = held.unwrap();
    assert_eq!(totals, Some(exact(&conn)));
    assert_eq!(validated(&cache, &conn), None);
}

fn index_names(conn: &Connection) -> Vec<String> {
    conn.prepare("SELECT name FROM sqlite_master WHERE type='index' AND tbl_name='compression_events' AND name LIKE 'idx_%' ORDER BY name")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

/// A populated store as an AFT without the covering index leaves it.
fn store_without_index(events: usize) -> (tempfile::TempDir, Arc<DbMutex>) {
    let (dir, db) = store(events);
    db.lock()
        .unwrap()
        .execute_batch("DROP INDEX idx_compression_totals")
        .unwrap();
    drop(db);
    let conn = crate::db::open(&dir.path().join("aft.db")).unwrap();
    (dir, Arc::new(DbMutex::new(conn)))
}

fn build(db: &Arc<DbMutex>) -> Build {
    build_observed(db, NO_LIMIT, || {}).unwrap()
}

#[test]
fn opening_a_large_store_leaves_the_index_to_maintenance() {
    let rows = usize::try_from(BUILD_AT_OPEN_ROWS).unwrap();
    let (_dir, small) = store_without_index(rows);
    assert!(totals_index::exists(&small.lock().unwrap()).unwrap());
    assert_eq!(build(&small), Build::NotNeeded);

    let (dir, db) = store_without_index(rows + 1);
    let (before, names) = {
        let conn = db.lock().unwrap();
        assert!(!totals_index::exists(&conn).unwrap());
        (exact(&conn), index_names(&conn))
    };
    assert_eq!(before.0.events, rows as u64 + 1);
    let cache = CompressionAggregateCache::default();
    assert_eq!(sum(&cache, &db, || {}), before);

    assert_eq!(build(&db), Build::Built);
    assert_eq!(build(&db), Build::NotNeeded);
    let conn = db.lock().unwrap();
    assert_eq!(exact(&conn), before);
    // An older AFT names the original indexes and accepts this schema version.
    let mut expected = names;
    expected.push("idx_compression_totals".into());
    expected.sort();
    assert_eq!(index_names(&conn), expected);
    assert_eq!(
        crate::db::peek_schema_version(&dir.path().join("aft.db")),
        Some(crate::db::CURRENT_SCHEMA_VERSION)
    );
    for sql in [
        PROJECT_AGGREGATE_UNCOVERED_SQL,
        SESSION_AGGREGATE_UNCOVERED_SQL,
    ] {
        conn.prepare(sql).unwrap();
    }
}

/// A tool call starts writing while the index is being built. The build has
/// SQLite's write lock, so the write can only finish if the build gives up.
#[test]
fn an_index_build_gives_way_to_a_write_on_the_shared_connection() {
    let (_dir, db) = store_without_index(5_000);
    let before = exact(&db.lock().unwrap());
    let (holding, held) = mpsc::channel();
    let (written, write_done) = mpsc::channel();
    let writer_db = Arc::clone(&db);
    let mut checks = 0;
    let outcome = build_observed(&db, NO_LIMIT, move || {
        checks += 1;
        if checks == 1 {
            let (db, holding, written) = (Arc::clone(&writer_db), holding.clone(), written.clone());
            std::thread::spawn(move || {
                let conn = db.lock().unwrap();
                holding.send(()).unwrap();
                insert(&conn, PROJECT, "tool-call", 2);
                written.send(()).unwrap();
            });
            held.recv().unwrap();
        } else if checks == 2 {
            // Make the connection look held for longer than a statement takes.
            std::thread::sleep(Duration::from_millis(5));
        }
    })
    .unwrap();
    assert_eq!(outcome, Build::CallerWaiting);
    write_done.recv_timeout(Duration::from_secs(60)).unwrap();
    {
        let conn = db.lock().unwrap();
        assert!(!totals_index::exists(&conn).unwrap());
        assert_eq!(exact(&conn).0.events, before.0.events + 1);
    }
    assert_eq!(build(&db), Build::Built);
    assert_eq!(
        exact(&db.lock().unwrap()).0.events,
        before.0.events + 1,
        "the covering index holds the interrupted build's rows and the new one"
    );
}

/// Another process waiting for the write lock is invisible here, so a slow
/// build stops by itself and leaves the store as it was for an hour.
#[test]
fn an_index_build_over_its_time_limit_stops_and_waits_an_hour() {
    let (_dir, db) = store_without_index(5_000);
    let before = exact(&db.lock().unwrap());
    let schedule = Schedule::new();
    let now = Instant::now();
    assert_eq!(
        schedule.build_within(&db, now, Duration::ZERO).unwrap(),
        Build::TookTooLong
    );
    {
        let conn = db.lock().unwrap();
        assert!(!totals_index::exists(&conn).unwrap());
        assert_eq!(exact(&conn), before);
        // The stopped build no longer has the write lock.
        insert(&conn, PROJECT, "afterwards", 2);
    }
    for wait in [
        Duration::from_secs(60),
        RETRY_AFTER_LONG_BUILD - Duration::from_millis(1),
    ] {
        assert_eq!(
            schedule.build_within(&db, now + wait, NO_LIMIT).unwrap(),
            Build::Postponed
        );
    }
    let cache = CompressionAggregateCache::default();
    let totals = sum(&cache, &db, || {});
    assert_eq!(totals.0.events, before.0.events + 1);
    assert_eq!(
        schedule
            .build_within(&db, now + RETRY_AFTER_LONG_BUILD, NO_LIMIT)
            .unwrap(),
        Build::Built
    );
    assert_eq!(exact(&db.lock().unwrap()), totals);
}

/// Giving way to a caller must not postpone the next try.
#[test]
fn an_index_build_that_gave_way_is_tried_again_at_the_next_tick() {
    let (_dir, db) = store_without_index(5_000);
    let schedule = Schedule::new();
    let now = Instant::now();
    let held = db.lock().unwrap();
    assert_eq!(
        schedule.build_within(&db, now, NO_LIMIT).unwrap(),
        Build::CallerWaiting
    );
    drop(held);
    assert_eq!(
        schedule
            .build_within(&db, now + Duration::from_secs(60), NO_LIMIT)
            .unwrap(),
        Build::Built
    );
}
