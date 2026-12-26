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
            .iter()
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
