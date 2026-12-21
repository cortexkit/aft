//! The operator Shells inventory read: which rows it returns, that it never
//! walks the whole table, and how long it holds the shared connection.

use super::*;
use crate::db::connection_mutex::test_support::record_holds;
use crate::db::{DbMutex, TrackedConnection};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::Duration;

const CUTOFF_MS: i64 = 1_000_000;

/// The query the inventory ran before it was split into an indexed id read
/// and batched row reads.
const WHOLE_TABLE_INVENTORY_SQL: &str =
    "SELECT harness, session_id, task_id, project_key, command, cwd, status,
    exit_code, pid, pgid, started_at, completed_at, stdout_path, stderr_path,
    compressed, timeout_ms, completion_delivered, output_bytes, metadata
    FROM bash_tasks NOT INDEXED WHERE completed_at IS NULL OR completed_at > ?1";

fn row(index: usize, completed_at: Option<i64>, metadata: String) -> BashTaskRow {
    BashTaskRow {
        harness: "opencode".into(),
        session_id: format!("session-{}", index % 7),
        task_id: format!("bash-{index:016x}"),
        project_key: "project".into(),
        command: format!("echo {index}"),
        cwd: ".".into(),
        status: if completed_at.is_some() {
            "completed"
        } else {
            "running"
        }
        .into(),
        exit_code: completed_at.map(|_| 0),
        pid: None,
        pgid: None,
        started_at: 1,
        completed_at,
        stdout_path: None,
        stderr_path: None,
        compressed: false,
        timeout_ms: None,
        completion_delivered: completed_at.is_some(),
        output_bytes: None,
        metadata,
    }
}

/// Unfinished, recently finished and long finished tasks, interleaved so
/// that row-id order differs from completion order.
fn completion_for(index: usize) -> Option<i64> {
    match index % 5 {
        0 => None,
        1 => Some(CUTOFF_MS + 10_000 - index as i64),
        2 => Some(CUTOFF_MS),
        _ => Some(index as i64),
    }
}

fn task_ids(rows: &[BashTaskRow]) -> Vec<&str> {
    rows.iter().map(|row| row.task_id.as_str()).collect()
}

/// Steps SQLite took through a whole table while `work` ran on `conn`.
fn full_scan_steps(conn: &mut TrackedConnection, work: impl FnOnce(&TrackedConnection)) -> i64 {
    let steps = Arc::new(AtomicI64::new(0));
    let counted = Arc::clone(&steps);
    conn.trace_v2(
        rusqlite::trace::TraceEventCodes::SQLITE_TRACE_PROFILE,
        Some(move |event: rusqlite::trace::TraceEvent<'_>| {
            if let rusqlite::trace::TraceEvent::Profile(statement, _) = event {
                let scanned = statement.get_status(rusqlite::StatementStatus::FullscanStep);
                counted.fetch_add(i64::from(scanned), Ordering::Relaxed);
            }
        }),
    )
    .unwrap();
    work(conn);
    conn.trace_v2(
        rusqlite::trace::TraceEventCodes::empty(),
        None::<fn(rusqlite::trace::TraceEvent<'_>)>,
    )
    .unwrap();
    steps.load(Ordering::Relaxed)
}

/// The inventory returns exactly the rows, in exactly the order, of the
/// whole-table query it replaced, across several batches.
#[test]
fn operator_inventory_matches_the_whole_table_query() {
    let temp = tempfile::tempdir().unwrap();
    let conn = crate::db::open(&temp.path().join("aft.db")).unwrap();
    for index in 0..(OPERATOR_SHELL_ROW_BATCH * 5 + 3) {
        upsert_bash_task(&conn, &row(index, completion_for(index), "{}".into())).unwrap();
    }
    let expected = conn
        .prepare(&format!("{WHOLE_TABLE_INVENTORY_SQL} ORDER BY rowid"))
        .unwrap()
        .query_map(params![CUTOFF_MS], map_bash_task_row)
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert!(expected.len() > OPERATOR_SHELL_ROW_BATCH * 2);
    let rows = operator_shell_rows(&conn, CUTOFF_MS as u64).unwrap();
    assert_eq!(task_ids(&rows), task_ids(&expected));
    assert_eq!(
        rows.iter().map(|row| &row.metadata).collect::<Vec<_>>(),
        expected.iter().map(|row| &row.metadata).collect::<Vec<_>>()
    );
    // A row deleted after its id was read is skipped, not an error.
    let ids = operator_shell_row_ids(&conn, CUTOFF_MS as u64).unwrap();
    conn.execute("DELETE FROM bash_tasks WHERE rowid = ?1", [ids[1]])
        .unwrap();
    let batch = bash_task_rows_by_rowid(&conn, &ids[..3]).unwrap();
    let mut survivors = task_ids(&expected)[..3].to_vec();
    survivors.remove(1);
    assert_eq!(task_ids(&batch), survivors);
}

/// The table keeps every task until retention deletes it, so reading the
/// inventory must not step through the table: its cost has to follow the
/// rows shown, not the tasks kept.
#[test]
fn operator_inventory_never_scans_the_whole_table() {
    let temp = tempfile::tempdir().unwrap();
    let mut conn = crate::db::open(&temp.path().join("aft.db")).unwrap();
    let tx = conn.unchecked_transaction().unwrap();
    for index in 0..2_000 {
        // Long finished: kept, but not shown.
        upsert_bash_task(&tx, &row(index, Some(1), "{}".into())).unwrap();
    }
    for index in 2_000..2_010 {
        upsert_bash_task(&tx, &row(index, completion_for(index), "{}".into())).unwrap();
    }
    tx.commit().unwrap();
    let mut shown = 0;
    let steps = full_scan_steps(&mut conn, |conn| {
        shown = operator_shell_rows(conn, CUTOFF_MS as u64).unwrap().len();
    });
    assert_eq!(shown, 4);
    assert_eq!(
        steps, 0,
        "the inventory stepped through bash_tasks instead of searching an index"
    );
}

/// Seeds `total` long-finished tasks with `metadata_bytes` of metadata each,
/// plus `open` unfinished and `recent` recently finished ones, and reports
/// the longest shared-connection hold of the whole-table query and of the
/// batched read. Run with `--ignored --nocapture`; it writes about
/// `total * metadata_bytes` bytes.
fn measure_inventory_holds(total: usize, open: usize, recent: usize, metadata_bytes: usize) {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("aft.db");
    {
        let conn = crate::db::open(&path).unwrap();
        let metadata = format!("{{\"padding\":\"{}\"}}", "x".repeat(metadata_bytes));
        let tx = conn.unchecked_transaction().unwrap();
        for index in 0..total {
            let completed = if index < open {
                None
            } else if index < open + recent {
                Some(CUTOFF_MS + 1)
            } else {
                Some(1)
            };
            // Spread shown rows through the table, as real history does.
            let index = (index * 7919) % total;
            upsert_bash_task(&tx, &row(index, completed, metadata.clone())).unwrap();
        }
        tx.commit().unwrap();
    }
    let db = DbMutex::new(crate::db::open(&path).unwrap());
    let (legacy_rows, legacy) = record_holds(|| {
        let conn = db.lock().unwrap();
        let rows = conn
            .prepare(WHOLE_TABLE_INVENTORY_SQL)
            .unwrap()
            .query_map(params![CUTOFF_MS], map_bash_task_row)
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        rows.len()
    });
    let (batched_rows, batched) = record_holds(|| {
        let ids = operator_shell_row_ids(&db.lock().unwrap(), CUTOFF_MS as u64).unwrap();
        let mut rows = 0;
        for batch in ids.chunks(OPERATOR_SHELL_ROW_BATCH) {
            rows += bash_task_rows_by_rowid(&db.lock().unwrap(), batch)
                .unwrap()
                .len();
        }
        rows
    });
    assert_eq!(legacy_rows, open + recent);
    assert_eq!(batched_rows, legacy_rows);
    let longest = |holds: &[crate::db::connection_mutex::Hold]| {
        holds
            .iter()
            .map(|hold| hold.held)
            .max()
            .unwrap_or(Duration::ZERO)
    };
    println!(
        "inventory over {total} tasks ({metadata_bytes} B metadata each), {} shown: \
         whole-table query held the connection {:?} in 1 hold; \
         indexed ids + batches held it at most {:?} over {} holds",
        legacy_rows,
        longest(&legacy),
        longest(&batched),
        batched.len()
    );
}

#[test]
#[ignore = "seeds about 900 MB; run on its own with --ignored --nocapture"]
fn measure_operator_inventory_holds_over_200k_tasks() {
    measure_inventory_holds(200_000, 444, 500, 4_400);
}

/// Drops the operating system's cached pages of `path` (Linux only; elsewhere
/// the measurement runs warm), so the next read comes from the disk.
fn evict_page_cache(path: &std::path::Path) -> bool {
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        let Ok(file) = std::fs::File::open(path) else {
            return false;
        };
        let _ = file.sync_all();
        unsafe { libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED) == 0 }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = path;
        false
    }
}

/// How long building `idx_bash_tasks_completed_at` takes on a 200,000-task
/// table with 4.4 kB of metadata per task, from a cold and a warm page cache.
#[test]
#[ignore = "seeds about 900 MB; run on its own with --ignored --nocapture"]
fn measure_completion_index_build_over_200k_tasks() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("aft.db");
    {
        let conn = crate::db::open(&path).unwrap();
        let metadata = format!("{{\"padding\":\"{}\"}}", "x".repeat(4_400));
        let tx = conn.unchecked_transaction().unwrap();
        for index in 0..200_000 {
            let completed = if index % 450 == 0 { None } else { Some(1) };
            upsert_bash_task(&tx, &row(index, completed, metadata.clone())).unwrap();
        }
        tx.commit().unwrap();
        conn.execute_batch("DROP INDEX IF EXISTS idx_bash_tasks_completed_at")
            .unwrap();
        conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
            .unwrap();
    }
    let bytes = std::fs::metadata(&path).unwrap().len();
    for (label, cold) in [("cold", true), ("warm", false)] {
        let evicted = cold && evict_page_cache(&path);
        let conn = rusqlite::Connection::open(&path).unwrap();
        let started = std::time::Instant::now();
        conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_bash_tasks_completed_at ON bash_tasks(completed_at)",
        )
        .unwrap();
        let elapsed = started.elapsed();
        println!(
            "CREATE INDEX idx_bash_tasks_completed_at over 200000 tasks ({bytes} B file), {label} cache (evicted={evicted}): {elapsed:?}"
        );
        conn.execute_batch("DROP INDEX idx_bash_tasks_completed_at")
            .unwrap();
    }
}
