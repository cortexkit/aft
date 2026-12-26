//! The operator Shells inventory read: which rows it returns, and that it
//! never walks the whole table.

use super::*;
use crate::db::TrackedConnection;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;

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
    let (rowids, batch): (Vec<_>, Vec<_>) = bash_task_rows_by_rowid(&conn, &ids[..3])
        .unwrap()
        .into_iter()
        .unzip();
    assert_eq!(rowids, [ids[0], ids[2]]);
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
