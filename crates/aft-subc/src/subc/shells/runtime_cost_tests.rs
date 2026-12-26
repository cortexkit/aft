//! How much work the shells list does: rows copied, rows read from the
//! database, statements asked and files looked at. None of these tests measures
//! time, and each also checks that its count moves when there is work to do.
use super::*;
use crate::bash_background::persistence::{read_task_at, write_task_at, ResolvedTask};
use crate::db::bash_tasks::{upsert_bash_task, BashTaskRow};

/// A finished task that only the database knows, with a record of the size
/// real tasks have. No file belongs to it, so the list reads but never shows it.
fn recorded_task(index: usize) -> BashTaskRow {
    BashTaskRow {
        harness: "test".into(),
        session_id: "recorded-session".into(),
        task_id: format!("bash-c057{index:012x}"),
        project_key: "project".into(),
        command: format!("echo {index}"),
        cwd: ".".into(),
        status: "completed".into(),
        exit_code: Some(0),
        pid: None,
        pgid: None,
        started_at: 1,
        completed_at: Some(now() as i64 - 1_000),
        stdout_path: None,
        stderr_path: None,
        compressed: false,
        timeout_ms: None,
        completion_delivered: true,
        output_bytes: None,
        metadata: "m".repeat(4096),
    }
}

fn record_tasks(conn: &rusqlite::Connection, count: usize) {
    let tx = conn.unchecked_transaction().unwrap();
    for index in 0..count {
        upsert_bash_task(&tx, &recorded_task(index)).unwrap();
    }
    tx.commit().unwrap();
}

/// Save the task's own file and its database row through `conn`.
fn save_command(conn: &rusqlite::Connection, task: &ResolvedTask, command: &str) {
    let mut metadata = read_task_at(task).unwrap();
    metadata.command = command.into();
    write_task_at(task, &metadata).unwrap();
    upsert_bash_task(
        conn,
        &metadata.to_bash_task_row("test", &task.paths).unwrap(),
    )
    .unwrap();
}

/// A service whose only refreshes are the ones the test asks for.
async fn service_without_driver(app: Arc<App>, executor: Arc<Executor>) -> Arc<Service> {
    let (_changes, rx) = watch::channel(0);
    let service = Service::with_changes(app, executor, rx, Some((0, 0)));
    service.stop();
    service.driver_done.cancelled().await;
    service
}

/// A copy of a row has its text at another address, because the original is
/// still alive while the copy is made. Equal addresses therefore mean that no
/// refresh copied the rows, on whichever thread.
#[tokio::test]
async fn shells_v1_refreshes_hand_the_saved_rows_on_without_copying_them() {
    const ROWS: usize = 200;
    let (_dir, _ctx, executor, app) = status_context();
    record_tasks(&app.db().unwrap().lock().unwrap(), ROWS);
    let service = service_without_driver(app, executor).await;
    let texts = || -> Vec<usize> {
        lock_facts(&service.db_facts)
            .saved
            .values()
            .map(|row| row.metadata.as_ptr() as usize)
            .collect()
    };
    service.refresh(true).await;
    let first = texts();
    assert_eq!(first.len(), ROWS, "the rows were not read at all");
    for include_rows in [false, true, false, true] {
        service.refresh(include_rows).await;
        assert_eq!(texts(), first, "a refresh copied the saved rows");
    }
    assert_eq!(service.collect_calls.load(Ordering::Relaxed), 5);
}

/// A closed app drops the refresh it waits for while the collection still
/// runs. What was published stays, the rows read so far are kept, and the next
/// refresh publishes them although nothing changed since they were read.
#[tokio::test]
async fn shells_v1_dropped_refresh_keeps_its_rows_for_the_next_one() {
    let (dir, _ctx, executor, app) = status_context();
    let (_, _, task) = captured(dir.path(), b"output\n", false, true);
    let id = task.paths.task_id.clone();
    save_command(
        &app.db().unwrap().lock().unwrap(),
        &task,
        "printf published",
    );
    let service = service_without_driver(app, executor).await;
    service.refresh(true).await;
    assert_eq!(
        service.state.read().await.rows[&id].command,
        "printf published"
    );

    // The revisions of this service are fixed, so only a write through another
    // connection tells it to read the row again.
    let other = crate::db::open(&dir.path().join("aft.db")).unwrap();
    save_command(&other, &task, "printf collected");
    let (arrived, collected) = tokio::sync::oneshot::channel();
    let (release, released) = std::sync::mpsc::channel();
    *service.after_collect.lock().unwrap() = Some(Box::new(move || {
        let _ = arrived.send(());
        let _ = released.recv_timeout(Duration::from_secs(30));
    }));
    let refresh = |include_rows| {
        let service = service.clone();
        tokio::spawn(async move { service.refresh(include_rows).await })
    };
    let dropped = refresh(true);
    collected.await.unwrap();
    dropped.abort();
    assert!(dropped.await.unwrap_err().is_cancelled());
    assert_eq!(
        service.state.read().await.rows[&id].command,
        "printf published"
    );
    assert!(service.sources.read().await.contains_key(&id));

    let next = refresh(false);
    tokio::task::yield_now().await;
    assert!(
        !next.is_finished(),
        "a refresh started while the dropped one still held the saved rows"
    );
    release.send(()).unwrap();
    next.await.unwrap();
    assert_eq!(
        service.state.read().await.rows[&id].command,
        "printf collected"
    );
    let facts = lock_facts(&service.db_facts);
    assert_eq!(facts.saved.len(), 1);
    assert!(!facts.unpublished);
    assert_eq!(service.collect_calls.load(Ordering::Relaxed), 3);
}

fn trace_statements(db: &crate::db::DbMutex) {
    db.lock()
        .unwrap()
        .trace_v2(
            rusqlite::trace::TraceEventCodes::SQLITE_TRACE_STMT,
            Some(trace_facts_sql),
        )
        .unwrap();
    take_statements();
}

/// The statements run on this thread since the last call.
fn take_statements() -> Vec<String> {
    FACTS_SQL_TRACE.with(|trace| std::mem::take(&mut *trace.borrow_mut()))
}

/// How many saved rows these statements asked for with their metadata.
fn rows_asked(statements: &[String]) -> usize {
    statements
        .iter()
        .filter_map(|sql| sql.split_once("FROM bash_tasks WHERE rowid IN ("))
        .map(|(_, ids)| ids.split(')').next().unwrap().split(',').count())
        .sum()
}

/// Every step leaves the cached rows as a fresh read would return them. Only
/// what a step wrote is read again, or everything when nobody can say what
/// that was.
#[test]
fn shells_v1_one_written_task_reads_one_saved_row() {
    use crate::db::bash_tasks::{delete_bash_task, operator_shell_rows, record_store_write};
    const ROWS: usize = 3_200;
    let (dir, _ctx, executor, app) = status_context();
    let db = app.db().unwrap();
    record_tasks(&db.lock().unwrap(), ROWS);
    let other = crate::db::open(&dir.path().join("aft.db")).unwrap();
    trace_statements(&db);
    let changed = |index, metadata: &str| BashTaskRow {
        metadata: metadata.repeat(4096),
        ..recorded_task(index)
    };
    let mut facts = DbFacts::default();
    let mut step = |name: &str, expected: usize, write: &dyn Fn(&rusqlite::Connection)| {
        write(&db.lock().unwrap());
        take_statements();
        facts = collect_at_revision(&executor, Some(&db), true, std::mem::take(&mut facts), 0).db;
        assert_eq!(rows_asked(&take_statements()), expected, "{name}");
        let fresh =
            operator_shell_rows(&db.lock().unwrap(), now().saturating_sub(RETENTION_MS)).unwrap();
        assert!(facts.saved.values().eq(&fresh), "{name}: stale rows");
        (facts.saved.len(), *facts.saved.keys().last().unwrap())
    };

    let (shown, last_id) = step("a first read", ROWS, &|_| {});
    assert_eq!(shown, ROWS);
    step("one changed row", 1, &|conn| {
        upsert_bash_task(conn, &changed(7, "n")).unwrap();
    });
    step("nothing changed", 0, &|_| {});
    let reused = step("a new task in a deleted one's place", 1, &|conn| {
        let gone = recorded_task(ROWS - 1);
        let deleted = delete_bash_task(conn, &gone.harness, &gone.session_id, &gone.task_id);
        assert_eq!(deleted.unwrap(), 1);
        upsert_bash_task(conn, &recorded_task(ROWS)).unwrap();
    });
    assert_eq!(
        reused,
        (ROWS, last_id),
        "the row id was not given out again"
    );
    step("a write that was taken back", 1, &|conn| {
        let tx = conn.unchecked_transaction().unwrap();
        upsert_bash_task(&tx, &changed(3, "r")).unwrap();
        tx.rollback().unwrap();
    });
    let (shown, _) = step("a task that left the window", 0, &|conn| {
        let old = BashTaskRow {
            completed_at: Some(1),
            ..recorded_task(9)
        };
        upsert_bash_task(conn, &old).unwrap();
    });
    assert_eq!(shown, ROWS - 1);
    step("another connection's write", ROWS - 1, &|_| {
        upsert_bash_task(&other, &changed(5, "o")).unwrap();
    });
    step("one row after a full read", 1, &|conn| {
        upsert_bash_task(conn, &changed(5, "p")).unwrap();
    });
    step("a write without a task's name", ROWS - 1, &|conn| {
        let written = record_store_write(
            conn.execute("UPDATE bash_tasks SET cwd='/moved' WHERE cwd='.'", []),
        );
        assert_eq!(written.unwrap(), ROWS);
    });
}
