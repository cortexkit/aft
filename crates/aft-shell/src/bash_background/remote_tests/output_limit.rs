use super::*;

#[tokio::test]
async fn exec_remote_bash_continuous_output_cannot_starve_cancel() {
    let daemon = daemon(Script::Continuous, "exec-remote/v1").await;
    let dir = tempfile::tempdir().unwrap();
    let registry = registry();
    let task_id = start(&registry, dir.path(), daemon.connection.clone());
    let task = registry.task(&task_id).unwrap();
    // Cancel while output is active without waiting for its saved cursor.
    wait_for(
        "continuous output must be consumed before cancelling",
        || (fs::metadata(&task.paths.stdout).unwrap().len() >= 11).then_some(()),
    )
    .await;
    assert!(registry.record_remote_cancel(&task).unwrap());
    daemon.wait_for_requests("exec.cancel", 1).await;
    assert_eq!(
        terminal(&registry, &task_id).await.info.status,
        BgTaskStatus::Killed
    );
}

#[tokio::test]
async fn output_limit_caps_remote_capture_and_requests_one_cancel() {
    use crate::bash_background::buffer::{limit_for_test, OUTPUT_LIMIT_REASON};

    let daemon = daemon(Script::Continuous, "exec-remote/v1").await;
    let dir = tempfile::tempdir().unwrap();
    let _limit = limit_for_test(session_tasks_dir(dir.path(), "session"), 3);
    let registry = registry();
    let task_id = start(&registry, dir.path(), daemon.connection.clone());
    let task = registry.task(&task_id).unwrap();
    daemon.wait_for_requests("exec.cancel", 1).await;
    let done = terminal(&registry, &task_id).await;
    assert_eq!(done.info.status, BgTaskStatus::Killed);
    assert_eq!(
        done.info.status_reason.as_deref(),
        Some(OUTPUT_LIMIT_REASON)
    );
    assert_eq!(fs::read(&task.paths.stdout).unwrap(), b"xxx");
    assert_eq!(fs::metadata(&task.paths.stderr).unwrap().len(), 0);
    let saved = read_task(&task.paths.json).unwrap().remote.unwrap();
    assert!(saved.output_limit_dropped_bytes > 0);
    assert_eq!(
        daemon
            .log
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, record)| record["method"] == "exec.cancel")
            .count(),
        1
    );
}

#[test]
fn output_limit_remote_exit_zero_keeps_its_result_and_discloses_dropped_output() {
    use crate::bash_background::buffer::{limit_for_test, OUTPUT_LIMIT_REASON};

    let dir = tempfile::tempdir().unwrap();
    let (registry, task_id, paths) =
        persist_accepted_with_snapshot(dir.path(), dir.path().join("unused"), "printf remote");
    let task = registry.task(&task_id).unwrap();
    let _limit = limit_for_test(task.paths.session_dir.clone(), 4);
    let mut sink = TaskSink::new(&registry, task.clone()).unwrap();
    sink.output(1, OutputStream::Stdout, b"a").unwrap();
    sink.output(2, OutputStream::Stdout, b"oversized").unwrap();
    let remote = read_task(&paths.json).unwrap().remote.unwrap();
    assert_eq!(remote.output_limit_dropped_bytes, 9);
    assert!(remote.cancel_requested);
    assert_eq!(fs::read(&paths.stdout).unwrap(), b"a");

    // The runner exited before it received the cancellation request.
    let record = TerminalRecord::new(id(), Outcome::Exit { code: 0 }, 2, 0, 0);
    let verdict = exec::grade(&record);
    sink.terminal(&record, &verdict).unwrap();
    drop(sink);

    let mut recovered = read_task(&paths.json).unwrap();
    terminal_metadata_from_proof(&mut recovered).unwrap();
    registry.remote_terminal(&task, verdict, None);
    let saved = read_task(&paths.json).unwrap();
    for metadata in [&recovered, &saved] {
        assert_eq!(metadata.status, BgTaskStatus::Completed);
        assert_eq!(metadata.exit_code, Some(0));
        assert_eq!(metadata.status_reason.as_deref(), Some(OUTPUT_LIMIT_REASON));
    }
    assert!(saved.execution_note.unwrap().contains(OUTPUT_LIMIT_REASON));
}

#[test]
fn output_limit_remote_replay_does_not_write_or_recount_dropped_records() {
    use crate::bash_background::buffer::limit_for_test;

    let dir = tempfile::tempdir().unwrap();
    let (registry, task_id, _) =
        persist_accepted_with_snapshot(dir.path(), dir.path().join("unused"), "printf remote");
    let task = registry.task(&task_id).unwrap();
    let _limit = limit_for_test(task.paths.session_dir.clone(), 4);
    {
        let mut sink = TaskSink::new(&registry, task.clone()).unwrap();
        sink.output(1, OutputStream::Stdout, b"a").unwrap();
        sink.output(2, OutputStream::Stderr, b"oversized").unwrap();
    }
    // Build a fresh sink exclusively from the durable cursor and byte counts.
    task.lock_state().unwrap().metadata = read_task(&task.paths.json).unwrap();
    let mut sink = TaskSink::new(&registry, task.clone()).unwrap();
    sink.output(2, OutputStream::Stderr, b"oversized").unwrap();
    sink.output(3, OutputStream::Stderr, b"b").unwrap();
    sink.commit(|_| {}).unwrap();
    let remote = read_task(&task.paths.json).unwrap().remote.unwrap();
    assert_eq!(remote.last_seq, Some(3));
    assert_eq!(remote.output_limit_dropped_bytes, 10);
    assert!(remote.cancel_requested);
    assert_eq!(fs::read(&task.paths.stdout).unwrap(), b"a");
    assert_eq!(fs::metadata(&task.paths.stderr).unwrap().len(), 0);
}

/// A remote pipeline that exits 0 says that an earlier part may have failed,
/// unless the runner sent one status for each part. The runner reports only the
/// last pipeline that ran, so another number of entries can't be matched to
/// this one's parts, and a compound command shows none of them.
#[tokio::test]
async fn remote_pipeline_exit_zero_names_the_failed_part_or_says_it_is_unknown() {
    const UNKNOWN: &str = "note: only the last command's exit code is known; an earlier part of the pipe may have failed.";
    const NAMED: &str =
        "note: `false` (segment 1 of 2) exited 1; the pipeline's exit code is `cat`'s.";
    for (command, pipestatus, expected) in [
        ("false | cat", None, &[UNKNOWN][..]),
        ("false | cat", Some(vec![]), &[UNKNOWN]),
        ("false | cat", Some(vec![1, 0]), &[NAMED]),
        ("true | cat", Some(vec![0, 0]), &[]),
        ("false | cat", Some(vec![0, 0, 0]), &[UNKNOWN]),
        ("false | true | cat", Some(vec![0, 0]), &[UNKNOWN]),
        ("false | cat; true | cat", Some(vec![0, 0]), &[]),
        ("true | cat; false | cat", Some(vec![1, 0]), &[]),
        ("false | cat; true | cat", None, &[]),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (original, task_id, paths) = persist_accepted_with_snapshot(
            dir.path(),
            dir.path().join("unavailable-connection"),
            command,
        );
        let task = original.task(&task_id).unwrap();
        let mut sink = TaskSink::new(&original, task.clone()).unwrap();
        {
            let mut state = task.state.lock().unwrap();
            state.metadata.pipeline_segments = single_top_level_pipeline(command)
                .map(|p| p.segments.into_iter().map(|s| s.label).collect())
                .unwrap_or_default();
            original.persist_task(&paths, &state.metadata).unwrap();
        }
        let mut record = TerminalRecord::new(id(), Outcome::Exit { code: 0 }, 0, 0, 0);
        record.pipestatus = pipestatus.clone();
        sink.terminal(&record, &exec::grade(&record)).unwrap();
        drop(sink);
        drop(task);
        drop(original);

        let restarted = registry();
        restarted.replay_session(dir.path(), "session").unwrap();
        let done = terminal(&restarted, &task_id).await;
        assert_eq!(done.exit_code, Some(0));
        assert_eq!(done.info.status, BgTaskStatus::Completed);
        let notes: Vec<_> = done
            .output_preview
            .lines()
            .filter(|line| line.starts_with("note:"))
            .collect();
        assert_eq!(
            notes, expected,
            "{command} {pipestatus:?}: {}",
            done.output_preview
        );
    }
}
