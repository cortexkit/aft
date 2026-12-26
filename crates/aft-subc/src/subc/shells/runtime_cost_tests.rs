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

/// A finished task with files and a database row, but in no registry, as every
/// task of a project that nobody opened since the last restart.
fn finished_task(dir: &std::path::Path, db: &crate::db::DbMutex) -> ResolvedTask {
    let (_, _, task) = captured(dir, b"output\n", false, true);
    save_row(db, &task);
    task
}

fn save_row(db: &crate::db::DbMutex, task: &ResolvedTask) {
    let metadata = read_task_at(task).unwrap();
    upsert_bash_task(
        &db.lock().unwrap(),
        &metadata.to_bash_task_row("test", &task.paths).unwrap(),
    )
    .unwrap();
}

/// What one quiet tick collects while no revision moves, with the files it
/// opened and the file stamps it read.
fn tick(executor: &Executor, db: &crate::db::DbMutex, facts: DbFacts) -> (Collected, u64, usize) {
    use aft_engine::test_bridge::bash_remote::{with_artifact_opens, work_counts};
    with_artifact_opens(|count| count.set(0));
    work_counts::reset();
    let collected =
        collect_with_revisions(executor, Some(db), SampleRows::ProbeSources, facts, 0, 0);
    let counts = work_counts::get();
    let opens = with_artifact_opens(|count| count.get()) + counts.opens as u64;
    (collected, opens, counts.stats)
}

/// Ticks until one finds nothing to do. Listing a task for the first time
/// writes its revision to its file, which the tick after it sees as a change.
fn settle(executor: &Executor, db: &crate::db::DbMutex, mut facts: DbFacts) -> DbFacts {
    for _ in 0..5 {
        let (collected, _, _) = tick(executor, db, facts);
        facts = collected.db;
        if !collected.rows_refreshed {
            return facts;
        }
    }
    panic!("unchanged tasks were collected again on every tick");
}

fn listed(collected: &Collected, task: &ResolvedTask) -> Row {
    assert!(collected.rows_refreshed, "a tick missed the change");
    collected
        .rows
        .iter()
        .find(|row| row.task_id == task.paths.task_id)
        .expect("the task is listed")
        .clone()
}

#[test]
fn shells_v1_quiet_tick_reads_only_stamps_and_every_change_still_shows() {
    use aft_engine::test_bridge::bash_remote::BgTaskRegistryTestExt as _;
    let (dir, ctx, executor, app) = status_context();
    let db = app.db().unwrap();
    let registry = ctx.bash_background();
    let saved: Vec<_> = (0..3).map(|_| finished_task(dir.path(), &db)).collect();
    let live: Vec<_> = (0..2)
        .map(|_| {
            let (_, _, task) = captured(dir.path(), b"output\n", false, true);
            registry
                .insert_shell_fixture(read_task_at(&task).unwrap(), task.paths.clone())
                .unwrap();
            task
        })
        .collect();
    // The files say that this task ended before the window, the row doesn't.
    // It is not listed, and that must not cost a collection on every tick.
    let unlisted = finished_task(dir.path(), &db);
    let mut metadata = read_task_at(&unlisted).unwrap();
    metadata.finished_at = Some(now() - RETENTION_MS - 60_000);
    write_task_at(&unlisted, &metadata).unwrap();
    assert!(!registry.watchdog_started_for_test());

    let first = collect_at_store_revision(&executor, Some(&db), true, DbFacts::default(), 0, 0);
    assert_eq!(first.rows.len(), 5);
    let facts = settle(&executor, &db, first.db);
    let (quiet, opens, stats) = tick(&executor, &db, facts);
    assert!(!quiet.rows_refreshed && quiet.rows.is_empty());
    assert_eq!(opens, 0, "a quiet tick opened task files");
    assert_eq!(stats, 4 * 4 + 2 * 2, "every listed task is still checked");

    // A descendant of the finished command writes on.
    super::cache::append(&saved[0].paths.stdout, b"late\n");
    let (late, ..) = tick(&executor, &db, quiet.db);
    assert_eq!(listed(&late, &saved[0]).output_bytes.stdout, 12);

    // Another file of the same size takes the place of the output.
    let facts = settle(&executor, &db, late.db);
    let replacement = dir.path().join("replacement");
    std::fs::write(&replacement, b"OUTPUT\n").unwrap();
    std::fs::rename(&replacement, &saved[2].paths.stdout).unwrap();
    let (replaced, ..) = tick(&executor, &db, facts);
    listed(&replaced, &saved[2]);

    // A registry's task changes. Normally the facts revision moves with it;
    // this test keeps that still, so only the look at the registry can tell.
    let facts = settle(&executor, &db, replaced.db);
    registry
        .update_shell_fixture(&live[0].paths.task_id, |metadata| {
            metadata.exit_code = Some(7);
        })
        .unwrap();
    let (exited, ..) = tick(&executor, &db, facts);
    let exit = listed(&exited, &live[0]).exit.unwrap();
    assert_eq!(exit.code, Some(7));

    // Somebody opens the project, and its registry takes over a saved task.
    let facts = settle(&executor, &db, exited.db);
    registry
        .insert_shell_fixture(read_task_at(&saved[1]).unwrap(), saved[1].paths.clone())
        .unwrap();
    let (adopted, ..) = tick(&executor, &db, facts);
    listed(&adopted, &saved[1]);
    assert!(!adopted.sources[&saved[1].paths.task_id].is_persisted());

    // Tasks that leave the window cost nothing, not even one last collection.
    let mut facts = settle(&executor, &db, adopted.db);
    let expired = facts
        .saved
        .values_mut()
        .find(|row| row.task_id == saved[2].paths.task_id)
        .unwrap();
    expired.completed_at = Some((now() - RETENTION_MS - 60_000) as i64);
    let (after, opens, stats) = tick(&executor, &db, facts);
    assert!(!after.rows_refreshed);
    assert_eq!((opens, stats), (0, 2 * 4 + 3 * 2));
}

/// Nothing but reading it again tells how an unfinished task without a
/// registry is doing. That is done for this one alone, until it ends.
#[test]
fn shells_v1_quiet_tick_reads_only_the_unfinished_saved_task_again() {
    let (dir, _ctx, executor, app) = status_context();
    let db = app.db().unwrap();
    for _ in 0..3 {
        finished_task(dir.path(), &db);
    }
    let (_, _, pending) = captured(dir.path(), b"", false, false);
    let mut metadata = read_task_at(&pending).unwrap();
    metadata.remote = Some(serde_json::from_value(json!({"harness":"test","session":"plain-session","job_id":"0b816da2-78cb-4fef-8abc-000000000007","stdout_len":0,"stderr_len":0,"cancel_requested":false})).unwrap());
    write_task_at(&pending, &metadata).unwrap();
    save_row(&db, &pending);

    let first = collect_at_store_revision(&executor, Some(&db), true, DbFacts::default(), 0, 0);
    assert_eq!(listed(&first, &pending).state, "queued");
    let facts = settle(&executor, &db, first.db);
    let (quiet, opens, _) = tick(&executor, &db, facts);
    assert!(!quiet.rows_refreshed);
    assert!(opens > 0, "the unfinished task was not checked");

    let mut metadata = read_task_at(&pending).unwrap();
    metadata.mark_terminal(BgTaskStatus::Completed, Some(3), None);
    write_task_at(&pending, &metadata).unwrap();
    let (ended, ..) = tick(&executor, &db, quiet.db);
    assert_eq!(listed(&ended, &pending).state, "ended");
    let facts = settle(&executor, &db, ended.db);
    let (quiet, opens, stats) = tick(&executor, &db, facts);
    assert!(!quiet.rows_refreshed);
    assert_eq!((opens, stats), (0, 4 * 4));
}

/// The timer itself, with an app that watches: after the first frames it goes
/// on looking every second but builds no rows until a file changes.
#[tokio::test(start_paused = true)]
async fn shells_v1_watch_ticks_over_finished_tasks_build_no_rows() {
    use super::idle::{receive, request, settled_calls};
    use aft_engine::test_bridge::bash_remote::BgTaskRegistryTestExt as _;
    let (dir, ctx, executor, app) = status_context();
    let db = app.db().unwrap();
    let saved: Vec<_> = (0..5).map(|_| finished_task(dir.path(), &db)).collect();
    for _ in 0..2 {
        let (_, _, task) = captured(dir.path(), b"output\n", false, true);
        ctx.bash_background()
            .insert_shell_fixture(read_task_at(&task).unwrap(), task.paths.clone())
            .unwrap();
    }
    let (_changes, rx) = watch::channel(0);
    let service = Service::with_changes(app, executor, rx, Some((0, 0)));
    let _stop = service.stop.clone().drop_guard();
    let identity = ManagementIdentity {
        principal: Some(subc_protocol::Principal::Direct),
        operator_app: Some(subc_protocol::peer::OperatorApp::new("alfonso-desktop", 42)),
        ..Default::default()
    };
    let metrics = Arc::new(DispatchPathMetrics::new());
    let (tx, mut output) = tokio::sync::mpsc::channel(64);
    request(&service, &tx, &metrics, &identity, 1, "shells.watch").await;
    let first = receive(&mut output, 1, FrameType::StreamData).await;
    assert_eq!(first["rows"].as_array().unwrap().len(), 7);

    let built = || service.rows_built.load(Ordering::Relaxed);
    let mut before = 0;
    for _ in 0..10 {
        settled_calls(&service).await;
        if built() == before {
            break;
        }
        before = built();
        tokio::time::sleep(Duration::from_secs(3)).await;
    }
    assert!(before >= 7, "the first frame built no rows");
    let calls = settled_calls(&service).await;
    tokio::time::sleep(Duration::from_secs(10)).await;
    let ticks = settled_calls(&service).await - calls;
    assert!(ticks >= 5, "only {ticks} ticks in ten seconds");
    assert_eq!(built(), before, "quiet ticks built rows");

    super::cache::append(&saved[3].paths.stdout, b"late\n");
    loop {
        let frame = receive(&mut output, 1, FrameType::StreamData).await;
        let row = &frame["row"];
        if row["task_id"] == saved[3].paths.task_id && row["output_bytes"]["stdout"] == 12 {
            break;
        }
    }
    assert!(built() > before);
    assert!(service.cancel(route_key(41, 1), 1).await);
}

/// The holders of all listed tasks come from one question, so the connection
/// that every tool call shares is not held for one or two statements a scope.
#[test]
fn shells_v1_holders_of_many_scopes_take_one_statement() {
    use crate::db::access_grants::{register_agent, register_scope, register_worker};
    const HEADS: usize = 50;
    const WORKERS: usize = 150;
    let (_dir, _ctx, _executor, app) = status_context();
    let db = app.db().unwrap();
    let config = crate::config::Config::default();
    let mut scopes = std::collections::HashSet::new();
    {
        let conn = db.lock().unwrap();
        let tx = conn.unchecked_transaction().unwrap();
        for index in 0..HEADS {
            let head = ScopeKey::from_stamp(&stamp(&format!("head-{index}"), false));
            register_scope(&tx, &head, None, &config).unwrap();
            register_agent(&tx, &head, &format!("agent-{index}"), true).unwrap();
            scopes.insert(head);
        }
        for index in 0..WORKERS {
            let head = ScopeKey::from_stamp(&stamp(&format!("head-{}", index % HEADS), false));
            let worker = ScopeKey::from_stamp(&stamp(&format!("worker-{index}"), true));
            register_scope(&tx, &worker, Some(&head), &config).unwrap();
            register_worker(&tx, &worker).unwrap();
            scopes.insert(worker);
        }
        tx.commit().unwrap();
    }
    trace_statements(&db);
    let (facts, available) =
        read_db_facts(Some(&db), &scopes, &Default::default(), DbFacts::default());
    assert!(available);
    assert_eq!(facts.holders.len(), HEADS + WORKERS);
    let worker = ScopeKey::from_stamp(&stamp("worker-57", true));
    assert_eq!(facts.holders[&worker].agent_id(), Some("agent-7"));
    let statements = take_statements();
    assert_eq!(statements.len(), 1, "{} statements", statements.len());
    assert!(statements[0].contains("access_scope_agents"));
}
