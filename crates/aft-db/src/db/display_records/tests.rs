use super::*;

fn database() -> Connection {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(CACHE_DDL).unwrap();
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
fn display_read_cache_absent_or_readonly_is_memory_only_without_errors() {
    let absent = Connection::open_in_memory().unwrap();
    assert!(read(&absent, "any", 0).unwrap().is_none());
    assert!(!persist(&absent, "any", b"bytes", 0).unwrap());
    assert_eq!(sweep(&absent, i64::MAX).unwrap(), 0);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("aft.db");
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(CACHE_DDL).unwrap();
    assert!(persist(&conn, "any", b"bytes", 0).unwrap());
    drop(conn);
    let readonly =
        Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    assert!(read(&readonly, "any", 0).unwrap().is_none());
    assert!(!persist(&readonly, "new", b"bytes", 0).unwrap());
    assert_eq!(sweep(&readonly, i64::MAX).unwrap(), 0);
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
