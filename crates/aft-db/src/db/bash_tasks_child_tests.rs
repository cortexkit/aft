use super::query_plan_tests::{explain, record};
use super::*;
use crate::db::lifecycle::WalCheckpointMode;
use crate::db::TrackedConnection;
use crate::write_ledger::Domain;

fn open() -> (tempfile::TempDir, TrackedConnection) {
    let dir = tempfile::tempdir().unwrap();
    let conn = crate::db::open(&dir.path().join("aft.db")).unwrap();
    (dir, conn)
}

fn starting(index: i64) -> BashTaskRow {
    BashTaskRow {
        harness: "opencode".into(),
        session_id: format!("session-{index}"),
        task_id: format!("bash-{index:016x}"),
        project_key: "project".into(),
        command: "true".into(),
        cwd: ".".into(),
        status: "starting".into(),
        exit_code: None,
        pid: None,
        pgid: None,
        started_at: 1_700_000_000_000 + index,
        completed_at: None,
        stdout_path: Some("stdout".into()),
        stderr_path: None,
        compressed: true,
        timeout_ms: None,
        completion_delivered: false,
        output_bytes: Some(0),
        metadata: format!(r#"{{"payload":"{}"}}"#, "a".repeat(4200)),
    }
}

fn with_child(row: &BashTaskRow) -> BashTaskRow {
    let pid = 8000 + row.started_at % 1000;
    BashTaskRow {
        pid: Some(pid),
        pgid: Some(pid),
        output_bytes: Some(7),
        metadata: format!(r#"{{"pid":{pid},"payload":"{}"}}"#, "a".repeat(4200)),
        ..row.clone()
    }
}

fn saved(conn: &Connection, row: &BashTaskRow) -> Option<BashTaskRow> {
    get_bash_task(conn, &row.harness, &row.session_id, &row.task_id).unwrap()
}

type Save = fn(&Connection, &BashTaskRow) -> rusqlite::Result<()>;

/// WAL frames written by saving the child of 128 starting tasks.
fn child_save_frames(save: Save) -> i64 {
    save_frames(starting, |index| with_child(&starting(index)), save)
}

/// WAL frames written by saving 128 tasks once more after `before`.
fn save_frames(before: fn(i64) -> BashTaskRow, after: fn(i64) -> BashTaskRow, save: Save) -> i64 {
    let (_dir, conn) = open();
    for row in (0..128).map(before) {
        upsert_every_column(&conn, &row).unwrap();
    }
    conn.checkpoint_wal_as(WalCheckpointMode::Truncate, Domain::AftDb)
        .unwrap();
    for row in (0..128).map(after) {
        save(&conn, &row).unwrap();
        assert_eq!(saved(&conn, &row), Some(row));
    }
    let checkpoint = conn
        .checkpoint_wal_as(WalCheckpointMode::Passive, Domain::AftDb)
        .unwrap();
    assert_eq!(checkpoint.busy, 0);
    checkpoint.log_frames
}

#[test]
fn saving_a_child_writes_far_less_than_rewriting_every_index() {
    let every_column = child_save_frames(upsert_every_column);
    let production = child_save_frames(upsert_bash_task);
    println!("child identity WAL frames: every column {every_column}, production {production}");
    assert!(
        production * 5 < every_column * 3,
        "production wrote {production} frames, a full rewrite {every_column}"
    );
}

fn running(index: i64) -> BashTaskRow {
    BashTaskRow {
        status: "running".into(),
        ..with_child(&starting(index))
    }
}

fn ended(index: i64) -> BashTaskRow {
    BashTaskRow {
        status: "completed".into(),
        exit_code: Some(0),
        pid: None,
        completed_at: Some(1_700_000_100_000 + index),
        metadata: format!(r#"{{"end":1,"payload":"{}"}}"#, "a".repeat(4200)),
        ..running(index)
    }
}

fn with_preview(index: i64) -> BashTaskRow {
    BashTaskRow {
        output_bytes: Some(9),
        metadata: format!(r#"{{"preview":1,"payload":"{}"}}"#, "a".repeat(4200)),
        ..ended(index)
    }
}

/// The saves after a command's end change only metadata; starting to run and
/// ending leave the indexes on fixed columns alone.
#[test]
fn later_saves_write_less_than_rewriting_every_index() {
    for (name, before, after, tenths) in [
        (
            "preview",
            ended as fn(i64) -> _,
            with_preview as fn(i64) -> _,
            5,
        ),
        ("running", |index| with_child(&starting(index)), running, 9),
        ("ended", running, ended, 9),
    ] {
        let every_column = save_frames(before, after, upsert_every_column);
        let production = save_frames(before, after, upsert_bash_task);
        println!("{name} WAL frames: every column {every_column}, production {production}");
        assert!(
            production * 10 <= every_column * tenths,
            "{name}: production wrote {production} frames, a full rewrite {every_column}"
        );
    }
}

/// Which statement saves which step of a command.
#[test]
fn each_step_of_a_command_uses_the_narrowest_statement_that_fits() {
    let columns = |sql: &str| {
        let set = sql.split(" SET ").nth(1).unwrap();
        let set = set.split(" WHERE ").next().unwrap();
        set.split(", ")
            .map(|part| part.split(" = ").next().unwrap().trim().to_string())
            .collect::<Vec<_>>()
            .join(" ")
    };
    const METADATA: &str = "output_bytes metadata";
    const PROGRESS: &str =
        "status exit_code pid pgid completed_at completion_delivered output_bytes metadata";
    let delivered = BashTaskRow {
        completion_delivered: true,
        ..with_preview(1)
    };
    let (_dir, mut conn) = open();
    upsert_bash_task(&conn, &starting(1)).unwrap();
    for (row, expected) in [
        (with_child(&starting(1)), "pid pgid output_bytes metadata"),
        (running(1), PROGRESS),
        (ended(1), PROGRESS),
        (with_preview(1), METADATA),
        (delivered.clone(), PROGRESS),
        // An older snapshot changes the metadata, not the saved delivery.
        (ended(1), METADATA),
    ] {
        let (result, statements) = record(&mut conn, |conn| upsert_bash_task(conn, &row));
        result.unwrap();
        let last = statements.last().unwrap();
        let template = last.template.split_whitespace().collect::<Vec<_>>();
        assert_eq!(columns(&template.join(" ")), expected);
        let plan = explain(&conn, &last.sql);
        assert!(
            plan.contains(
                "sqlite_autoindex_bash_tasks_1 (harness=? AND session_id=? AND task_id=?)"
            ),
            "{plan}"
        );
    }
    assert!(saved(&conn, &delivered).unwrap().completion_delivered);
}

#[test]
fn saving_a_child_is_one_primary_key_update_and_advances_the_store_revision() {
    let (_dir, mut conn) = open();
    let row = starting(1);
    upsert_bash_task(&conn, &row).unwrap();
    let child = with_child(&row);
    let revision = store_revision();
    let (result, statements) = record(&mut conn, |conn| upsert_bash_task(conn, &child));
    result.unwrap();
    assert!(store_revision() > revision);
    assert_eq!(statements.len(), 1, "{statements:?}");
    assert!(
        statements[0].template.starts_with("UPDATE bash_tasks"),
        "{statements:?}"
    );
    let plan = explain(&conn, &statements[0].sql);
    assert!(
        plan.contains("sqlite_autoindex_bash_tasks_1 (harness=? AND session_id=? AND task_id=?)"),
        "{plan}"
    );
}

/// Whatever the saved row looks like, the result is the one the full upsert
/// gives, including when nullable columns differ and when the row is missing.
#[test]
fn every_save_matches_the_full_upsert() {
    type Change = fn(&mut BashTaskRow);
    let differences: [(&str, Change); 18] = [
        ("nothing", |_| {}),
        ("project_key", |row| row.project_key = "other".into()),
        ("command", |row| row.command = "other".into()),
        ("cwd", |row| row.cwd = "/other".into()),
        ("status", |row| row.status = "running".into()),
        ("exit_code", |row| row.exit_code = Some(3)),
        ("pid", |row| row.pid = Some(1)),
        ("pgid", |row| row.pgid = Some(1)),
        ("started_at", |row| row.started_at = 1),
        ("completed_at", |row| row.completed_at = Some(2)),
        ("stdout_path set to null", |row| row.stdout_path = None),
        ("stdout_path", |row| row.stdout_path = Some("other".into())),
        ("stderr_path set from null", |row| {
            row.stderr_path = Some("stderr".into())
        }),
        ("compressed", |row| row.compressed = false),
        ("timeout_ms", |row| row.timeout_ms = Some(5)),
        ("completion_delivered", |row| {
            row.completion_delivered = true
        }),
        ("output_bytes", |row| row.output_bytes = None),
        ("metadata", |row| row.metadata = "{}".into()),
    ];
    type Step = (fn(i64) -> BashTaskRow, fn(i64) -> BashTaskRow);
    let steps: [Step; 4] = [
        (starting, |index| with_child(&starting(index))),
        (|index| with_child(&starting(index)), running),
        (running, ended),
        (ended, with_preview),
    ];
    let (_dir, conn) = open();
    for ((before, after), snapshot_delivered) in steps
        .into_iter()
        .flat_map(|step| [(step, false), (step, true)])
    {
        let mut child = after(1);
        child.completion_delivered = snapshot_delivered;
        for (name, change) in differences {
            let results = [upsert_bash_task, upsert_every_column].map(|save| {
                let mut before = before(1);
                change(&mut before);
                upsert_every_column(&conn, &before).unwrap();
                save(&conn, &child).unwrap();
                let result = saved(&conn, &child).unwrap();
                let (harness, session, task) = (&child.harness, &child.session_id, &child.task_id);
                assert_eq!(delete_bash_task(&conn, harness, session, task).unwrap(), 1);
                result
            });
            assert_eq!(results[0], results[1], "{name}");
            assert_eq!(
                results[0].completion_delivered,
                snapshot_delivered || name == "completion_delivered",
                "a saved acknowledgement must survive an older snapshot: {name}"
            );
        }
        upsert_bash_task(&conn, &child).unwrap();
        assert_eq!(saved(&conn, &child).as_ref(), Some(&child));
        conn.execute("DELETE FROM bash_tasks", []).unwrap();
    }
}
