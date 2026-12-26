//! Naming the tasks written since a revision.

use super::*;

fn names(tasks: &[&str]) -> Option<HashSet<String>> {
    Some(tasks.iter().map(|task| task.to_string()).collect())
}

#[test]
fn writes_are_named_from_any_revision_the_list_still_covers() {
    let mut recent = RecentWrites::new();
    assert_eq!(recent.since(0), names(&[]));
    for task in ["a", "b", "a", "c"] {
        recent.note(Some(task));
    }
    assert_eq!(recent.since(0), names(&["a", "b", "c"]));
    assert_eq!(recent.since(2), names(&["a", "c"]));
    assert_eq!(recent.since(4), names(&[]));
    // Nothing is known about a revision later than the last recorded write.
    assert_eq!(recent.since(5), None);
}

#[test]
fn an_unnamed_write_or_a_forgotten_one_names_nothing() {
    let mut recent = RecentWrites::new();
    recent.note(Some("a"));
    recent.note(None);
    recent.note(Some("b"));
    assert_eq!(recent.since(0), None);
    assert_eq!(recent.since(1), None);
    assert_eq!(recent.since(2), names(&["b"]));

    let mut recent = RecentWrites::new();
    for index in 0..NAMED_WRITES + 2 {
        recent.note(Some(&index.to_string()));
    }
    assert_eq!(recent.tasks.len(), NAMED_WRITES);
    assert_eq!(recent.since(1), None);
    assert_eq!(recent.since(2).unwrap().len(), NAMED_WRITES);
}

/// Every writer in this file names its task; other tests may write in between.
#[test]
fn each_writer_names_the_task_it_wrote() {
    let dir = tempfile::tempdir().unwrap();
    let conn = crate::db::open(&dir.path().join("aft.db")).unwrap();
    let row = |id: &str, status: &str, pid: Option<i64>| BashTaskRow {
        harness: "test".into(),
        session_id: "recent-writes".into(),
        task_id: id.into(),
        project_key: "project".into(),
        command: "true".into(),
        cwd: ".".into(),
        status: status.into(),
        exit_code: None,
        pid,
        pgid: pid,
        started_at: 1,
        completed_at: None,
        stdout_path: None,
        stderr_path: None,
        compressed: false,
        timeout_ms: None,
        completion_delivered: true,
        output_bytes: None,
        metadata: r#"{"completion_delivered":false}"#.into(),
    };
    let named = |task: &str, write: &dyn Fn()| {
        let before = store_revision();
        write();
        assert!(store_revision() > before);
        assert!(
            tasks_written_since(before).is_some_and(|tasks| tasks.contains(task)),
            "a write to {task} was not named"
        );
    };
    let task = "bash-recent-0001";
    named(task, &|| {
        upsert_bash_task(&conn, &row(task, "starting", None)).unwrap()
    });
    named(task, &|| {
        upsert_bash_task(&conn, &row(task, "starting", Some(8000))).unwrap()
    });
    named(task, &|| {
        upsert_bash_task(&conn, &row(task, "completed", None)).unwrap()
    });
    named(task, &|| {
        checkpoint_bash_task_acknowledgement(&conn, "test", "recent-writes", task).unwrap()
    });
    named(task, &|| {
        let deleted =
            delete_delivered_terminal_bash_task(&conn, "test", "recent-writes", task, "test");
        assert_eq!(deleted.unwrap(), 1);
    });
    let task = "bash-recent-0002";
    named(task, &|| {
        insert_bash_task_if_missing(&conn, &row(task, "running", None)).unwrap()
    });
    named(task, &|| {
        let deleted = delete_bash_task(&conn, "test", "recent-writes", task);
        assert_eq!(deleted.unwrap(), 1);
    });
}
