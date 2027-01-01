use super::*;

fn database() -> Connection {
    let conn = Connection::open_in_memory().unwrap();
    install(&conn).unwrap();
    conn
}

#[test]
fn display_read_store_ack_window_is_inclusive_and_unacked_survives_twenty_four_hours() {
    let conn = database();
    let now = 1_000_000;
    assert!(persist(&conn, "acked", b"exact bytes", now).unwrap());
    acknowledged(&conn, "acked", now + 100).unwrap();
    assert_eq!(
        read(&conn, "acked", now + 600_100).unwrap(),
        Some(b"exact bytes".to_vec())
    );
    assert!(read(&conn, "acked", now + 600_101).unwrap().is_none());
    assert!(persist(&conn, "unacked", b"pending", now).unwrap());
    assert!(read(&conn, "unacked", now + 600_101).unwrap().is_some());
    assert!(read(&conn, "unacked", now + 86_400_000).unwrap().is_some());
    assert!(read(&conn, "unacked", now + 86_400_001).unwrap().is_none());
    assert_eq!(sweep(&conn, now + 86_400_001).unwrap(), 2);
}

#[test]
fn pending_notices_recover_only_unconfirmed_live_notices_from_before_the_writer() {
    let conn = database();
    let now = 100_000_000;
    let started = now - 100;
    let old = "notice:01-old";
    let awaited = "notice:awaited:active";
    for (id, at) in [
        (old, now - 86_400_000),
        ("notice:confirmed", started - 1),
        ("notice:expired", now - 86_400_001),
        ("draft:notice:awaited:prepared", started - 1),
        ("notice:at-start", started),
        ("notice:after-start", started + 1),
        ("notice;other", started - 1),
        ("record:tool", started - 1),
        (awaited, started + 1),
    ] {
        assert!(persist(&conn, id, b"body", at).unwrap());
    }
    acknowledged(&conn, "notice:confirmed", started - 1).unwrap();

    assert_eq!(count_pending_notices(&conn, now, started).unwrap(), 2);
    assert_eq!(
        pending_notice(&conn, now, started, &[]).unwrap().as_deref(),
        Some(old)
    );
    assert_eq!(
        pending_notice(&conn, now, started, &[old.into()])
            .unwrap()
            .as_deref(),
        Some(awaited)
    );
    assert_eq!(
        pending_notice(&conn, now, started, &[old.into(), awaited.into()]).unwrap(),
        None
    );
}

#[test]
fn pending_notices_skip_zero_timestamps_even_when_unexpired() {
    let conn = database();
    let now = 1_000;
    assert!(persist(&conn, "notice:awaited:unlinked", b"body", 0).unwrap());

    assert_eq!(count_pending_notices(&conn, now, now - 1).unwrap(), 0);
    assert_eq!(pending_notice(&conn, now, now - 1, &[]).unwrap(), None);
}

#[test]
fn display_read_store_admits_a_peak_ten_minute_window() {
    let conn = database();
    let count = 5_000;
    let bytes = [b'x'; 1_100];
    let start = 1_000_000;
    for index in 0..count {
        let id = index.to_string();
        let now = start + index as i64 * 120;
        assert!(persist(&conn, &id, &bytes, now).unwrap(), "record {index}");
        acknowledged(&conn, &id, now).unwrap();
    }
    assert_eq!(totals(&conn).unwrap(), (count, count * bytes.len()));
    assert_eq!(
        read(&conn, "0", start + 600_000).unwrap().as_deref(),
        Some(bytes.as_slice())
    );
}

#[test]
fn display_read_store_defers_count_and_byte_pressure_without_evicting_protected_rows() {
    let now = 1_000_000;
    for size in [1, MAX_BYTES / 2] {
        let conn = database();
        let count = if size == 1 { MAX_RECORDS } else { 2 };
        let bytes = vec![b'x'; size];
        for index in 0..count {
            assert!(persist(&conn, &index.to_string(), &bytes, now).unwrap());
            acknowledged(&conn, &index.to_string(), now).unwrap();
        }
        assert!(!persist(&conn, "deferred", b"new", now + 1).unwrap());
        assert_eq!(read(&conn, "0", now + 1).unwrap(), Some(bytes.clone()));
        assert!(read(&conn, "deferred", now + 1).unwrap().is_none());
        assert!(persist(&conn, "deferred", b"new", now + 600_001).unwrap());
        assert_eq!(
            read(&conn, "deferred", now + 600_001).unwrap(),
            Some(b"new".to_vec())
        );
    }
}

#[test]
fn display_read_store_sweep_bounds_each_page_and_retry_preserves_first_bytes() {
    let conn = database();
    for index in 0..MAX_RECORDS {
        assert!(persist(&conn, &index.to_string(), b"first", 0).unwrap());
    }
    assert!(!persist(&conn, "0", b"replacement", 10).unwrap());
    assert!(persist(&conn, "0", b"first", 20).unwrap());
    assert_eq!(
        read(&conn, "0", 86_400_001).unwrap(),
        Some(b"first".to_vec())
    );
    assert_eq!(sweep(&conn, 86_400_001).unwrap(), SWEEP_LIMIT);
    let remaining: usize = conn
        .query_row("SELECT count(*) FROM display_records", [], |row| {
            read_usize(row, 0)
        })
        .unwrap();
    assert_eq!(remaining, MAX_RECORDS - SWEEP_LIMIT);
}

#[test]
fn display_read_store_totals_follow_retries_replacements_expiry_and_discard() {
    let conn = database();
    let now = 1_000_000;
    assert!(persist(&conn, "record", b"first", now).unwrap());
    assert_eq!(totals(&conn).unwrap(), (1, 5));
    assert!(persist(&conn, "record", b"first", now).unwrap());
    assert!(!persist(&conn, "record", b"different", now).unwrap());
    assert_eq!(totals(&conn).unwrap(), (1, 5));
    conn.execute(
        "INSERT INTO display_records(record_id, pull_bytes, announced_at_ms) VALUES (?1, ?2, ?3)
         ON CONFLICT(record_id) DO UPDATE SET pull_bytes = excluded.pull_bytes",
        params!["record", b"replacement".as_slice(), now],
    )
    .unwrap();
    assert_eq!(totals(&conn).unwrap(), (1, 11));

    let notice = "notice:awaited:a";
    assert!(prepare_awaited_notice(&conn, notice, b"draft", now).unwrap());
    assert_eq!(totals(&conn).unwrap(), (2, 16));
    assert!(commit_awaited_notice(&conn, notice, now).unwrap());
    assert_eq!(totals(&conn).unwrap(), (2, 16));
    discard_unlinked_notice(&conn, notice).unwrap();
    assert_eq!(totals(&conn).unwrap(), (1, 11));

    acknowledged(&conn, "record", now).unwrap();
    assert_eq!(sweep(&conn, now + 600_001).unwrap(), 1);
    assert_eq!(totals(&conn).unwrap(), (0, 0));
}

#[test]
fn display_read_store_totals_follow_older_writes_and_reconcile_on_open() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("aft.db");
    let older = Connection::open(&path).unwrap();
    older
        .execute_batch(
            "CREATE TABLE display_records (
                record_id TEXT NOT NULL PRIMARY KEY,
                pull_bytes BLOB NOT NULL,
                announced_at_ms INTEGER NOT NULL,
                wake_acked_at_ms INTEGER
             );",
        )
        .unwrap();
    let insert = "INSERT INTO display_records(record_id, pull_bytes, announced_at_ms)
                  VALUES (?1, ?2, ?3)";
    let now = now_ms();
    older
        .execute(insert, params!["before", b"abc".as_slice(), now])
        .unwrap();
    let conn = crate::db::open(&path).unwrap();
    assert_eq!(totals(&conn).unwrap(), (1, 3));

    older
        .execute(insert, params!["after", b"defg".as_slice(), now])
        .unwrap();
    assert_eq!(totals(&conn).unwrap(), (2, 7));
    older
        .execute("DELETE FROM display_records WHERE record_id = 'before'", [])
        .unwrap();
    assert_eq!(totals(&conn).unwrap(), (1, 4));

    conn.execute(
        "UPDATE display_record_totals SET record_count = 0, pull_bytes = 0",
        [],
    )
    .unwrap();
    drop(conn);
    let reopened = crate::db::open(&path).unwrap();
    assert_eq!(totals(&reopened).unwrap(), (1, 4));
}

fn stored(conn: &Connection) -> usize {
    let stored = totals(conn).unwrap().0;
    let counted = conn
        .query_row("SELECT count(*) FROM display_records", [], |row| {
            read_usize(row, 0)
        })
        .unwrap();
    assert_eq!(stored, counted);
    stored
}

#[test]
fn expired_records_are_removed_at_every_64th_new_one() {
    let conn = database();
    let start = 1_000_000;
    for index in 0..60 {
        let id = format!("old:{index}");
        assert!(persist(&conn, &id, b"old", start).unwrap());
        acknowledged(&conn, &id, start).unwrap();
    }
    let now = start + 600_001;
    for index in 0..3 {
        assert!(persist(&conn, &format!("new:{index}"), b"new", now).unwrap());
    }
    // Repeating a record adds none, and no read hands out an expired one.
    assert!(persist(&conn, "new:0", b"new", now).unwrap());
    assert_eq!(stored(&conn), 63);
    assert!(read(&conn, "old:0", now).unwrap().is_none());
    // The 64th record removes all that expired.
    assert!(persist(&conn, "new:3", b"new", now).unwrap());
    assert_eq!(stored(&conn), 4);
}

#[test]
fn a_backlog_of_expired_records_shrinks_while_as_many_arrive() {
    let conn = database();
    let start = 1_000_000;
    for index in 0..640 {
        assert!(persist(&conn, &format!("old:{index}"), b"old", start).unwrap());
    }
    let now = start + 86_400_001;
    for index in 0..640 {
        assert!(persist(&conn, &format!("new:{index}"), b"new", now).unwrap());
    }
    assert_eq!(stored(&conn), 640);
    assert!(read(&conn, "new:0", now).unwrap().is_some());
}

/// The limits hold between sweeps, too: a full store removes expired records
/// at once, however recent the last sweep was.
#[test]
fn a_full_store_removes_expired_records_without_waiting_for_the_64th() {
    let conn = database();
    let start = 1_000_000;
    let bytes = vec![b'x'; MAX_BYTES / 4];
    for index in 0..4 {
        assert!(persist(&conn, &index.to_string(), &bytes, start).unwrap());
    }
    assert!(!persist(&conn, "next", b"next", start).unwrap());
    acknowledged(&conn, "0", start).unwrap();
    let now = start + 600_001;
    assert!(persist(&conn, "next", b"next", now).unwrap());
    assert_eq!(totals(&conn).unwrap(), (4, 3 * bytes.len() + 4));
}

#[test]
fn an_expired_record_does_not_stop_a_new_one_with_its_id() {
    let conn = database();
    let now = 1_000_000;
    let later = now + 86_400_001;
    assert!(persist(&conn, "record", b"first", now).unwrap());
    assert!(!persist(&conn, "record", b"second", now).unwrap());
    assert!(persist(&conn, "record", b"second", later).unwrap());
    assert_eq!(
        read(&conn, "record", later).unwrap(),
        Some(b"second".to_vec())
    );

    let notice = "notice:awaited:a";
    for at in [now, later] {
        assert!(prepare_awaited_notice(&conn, notice, b"card", at).unwrap());
        assert!(commit_awaited_notice(&conn, notice, at).unwrap());
        activate_awaited_notice(&conn, notice, at).unwrap();
        assert!(read(&conn, notice, at).unwrap().is_some());
    }
}

#[test]
fn acknowledgements_written_together_take_one_commit_and_skip_missing_records() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("aft.db");
    let conn = crate::db::open(&path).unwrap();
    let watcher = Connection::open(&path).unwrap();
    let now = now_ms();
    for id in ["a", "b"] {
        assert!(persist(&conn, id, b"bytes", now).unwrap());
    }
    let version = || -> i64 {
        watcher
            .query_row("PRAGMA data_version", [], |row| row.get(0))
            .unwrap()
    };
    let before = version();
    acknowledged_together(&conn, [("a", now + 1), ("gone", now + 2), ("b", now + 3)]).unwrap();
    assert_eq!(version(), before + 1);
    for (id, acked) in [("a", now + 1), ("b", now + 3)] {
        assert!(read(&conn, id, acked + 600_000).unwrap().is_some());
        assert!(read(&conn, id, acked + 600_001).unwrap().is_none());
    }
}

/// A stopping process waits for the connection only as long as it may.
#[test]
fn acknowledgements_at_stop_wait_a_bounded_time() {
    let dir = tempfile::tempdir().unwrap();
    let conn = crate::db::open(&dir.path().join("aft.db")).unwrap();
    let now = now_ms();
    assert!(persist(&conn, "a", b"bytes", now).unwrap());
    let db = crate::db::DbMutex::new(conn);
    let wakes = std::collections::HashMap::from([("a".to_string(), now)]);
    std::thread::scope(|scope| {
        let held = db.lock().unwrap();
        assert!(acknowledged_at_stop(&db, &wakes, Duration::from_millis(20)).is_err());
        let writing =
            scope.spawn(|| acknowledged_at_stop(&db, &wakes, Duration::from_secs(30)).unwrap());
        std::thread::sleep(Duration::from_millis(20));
        drop(held);
        writing.join().unwrap();
    });
    let conn = db.lock().unwrap();
    assert!(read(&conn, "a", now + 600_001).unwrap().is_none());
}

#[test]
fn display_read_store_eviction_log_is_limited_to_one_running_total_per_minute() {
    let start = Instant::now();
    let mut evictions = Evictions::default();
    assert_eq!(evictions.record(start, 1, 10), Some((1, 10)));
    assert_eq!(
        evictions.record(start + Duration::from_secs(59), 2, 20),
        None
    );
    assert_eq!(
        evictions.record(start + Duration::from_secs(60), 3, 30),
        Some((6, 60))
    );
    assert_eq!(
        evictions.record(start + Duration::from_secs(61), 4, 40),
        None
    );
}

#[test]
fn display_read_cache_absent_or_readonly_is_memory_only_without_errors() {
    let absent = Connection::open_in_memory().unwrap();
    assert!(read(&absent, "any", 0).unwrap().is_none());
    assert!(!persist(&absent, "any", b"bytes", 0).unwrap());
    assert_eq!(sweep(&absent, i64::MAX).unwrap(), 0);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("aft.db");
    let conn = Connection::open(&path).unwrap();
    install(&conn).unwrap();
    assert!(persist(&conn, "any", b"bytes", 0).unwrap());
    drop(conn);
    let readonly =
        Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    assert!(read(&readonly, "any", 0).unwrap().is_none());
    assert!(!persist(&readonly, "new", b"bytes", 0).unwrap());
    assert_eq!(sweep(&readonly, i64::MAX).unwrap(), 0);
}

#[test]
fn display_read_cache_up_to_date_writable_open_does_not_wait_for_writer() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("aft.db");
    let writer = crate::db::open(&path).unwrap();
    let now = now_ms();
    assert!(persist(&writer, "committed", b"stored", now).unwrap());

    let tx = Transaction::new_unchecked(&writer, TransactionBehavior::Immediate).unwrap();
    tx.execute(
        "INSERT INTO display_records(record_id, pull_bytes, announced_at_ms) VALUES (?1, ?2, ?3)",
        params!["uncommitted", b"hidden".as_slice(), now],
    )
    .unwrap();
    let reopened =
        crate::db::open(&path).expect("an up-to-date cache does not need the write lock");
    assert!(!reopened.is_readonly("main").unwrap());
    assert_eq!(totals(&reopened).unwrap(), (1, 6));
    tx.rollback().unwrap();
}

#[test]
fn display_read_cache_writable_open_restores_missing_triggers_with_matching_totals() {
    let conn = database();
    for name in [
        "display_records_count_insert",
        "display_records_count_delete",
        "display_records_count_update",
    ] {
        conn.execute_batch(&format!("DROP TRIGGER {name}")).unwrap();
        assert_eq!(totals(&conn).unwrap(), (0, 0));
        install(&conn).unwrap();
        assert!(conn
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM sqlite_schema WHERE type = 'trigger' AND name = ?1)",
                [name],
                |row| row.get::<_, bool>(0),
            )
            .unwrap());
    }
}

#[test]
fn display_read_cache_writable_open_sweeps_only_one_expired_page() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("aft.db");
    let conn = crate::db::open(&path).unwrap();
    for index in 0..MAX_RECORDS {
        assert!(persist(&conn, &index.to_string(), b"expired", 0).unwrap());
    }
    drop(conn);
    let reopened = crate::db::open(&path).unwrap();
    let remaining: usize = reopened
        .query_row("SELECT count(*) FROM display_records", [], |row| {
            read_usize(row, 0)
        })
        .unwrap();
    assert_eq!(remaining, MAX_RECORDS - SWEEP_LIMIT);
}

/// Another connection commits between `persist`'s first read and its INSERT.
/// In WAL mode a DEFERRED transaction then fails with SQLITE_BUSY_SNAPSHOT at
/// the INSERT, without waiting, and the display record is lost. `persist` must
/// hold the write lock from its first statement so the other writer waits
/// instead, and the record is stored.
#[test]
fn display_read_store_persist_survives_a_concurrent_writer_between_read_and_insert() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("aft.db");
    let conn = crate::db::open(&path).unwrap();
    let other = Connection::open(&path).unwrap();
    // Without a wait the other writer reports at once whether the lock is held.
    other.busy_timeout(std::time::Duration::ZERO).unwrap();
    let outcome = std::rc::Rc::new(std::cell::RefCell::new(None));
    let seen = outcome.clone();
    BEFORE_INSERT.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(move || {
            let result = other.execute(
                "INSERT INTO display_records(record_id,pull_bytes,announced_at_ms) VALUES ('other',x'00',0)",
                [],
            );
            *seen.borrow_mut() = Some((result, other));
        }));
    });
    assert!(persist(&conn, "mine", b"bytes", 0).unwrap());
    assert_eq!(read(&conn, "mine", 0).unwrap(), Some(b"bytes".to_vec()));
    let (result, other) = outcome.borrow_mut().take().expect("the hook ran");
    match result {
        Err(rusqlite::Error::SqliteFailure(error, _)) => {
            assert_eq!(error.code, rusqlite::ErrorCode::DatabaseBusy)
        }
        other => panic!("the concurrent write should wait for persist: {other:?}"),
    }
    // Once persist commits, the other writer proceeds normally.
    other
        .execute(
            "INSERT INTO display_records(record_id,pull_bytes,announced_at_ms) VALUES ('other',x'00',0)",
            [],
        )
        .unwrap();
}
