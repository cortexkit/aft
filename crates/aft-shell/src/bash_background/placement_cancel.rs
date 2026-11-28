use super::*;

const CANCEL_WAIT: Duration = Duration::from_secs(120);
const UNCONFIRMED: &str = "cancelled before start; runner did not confirm cancellation";

#[tokio::test]
async fn remote_cancel_placement_progress_id_cancels_before_acceptance() {
    let daemon = crate::exec_remote::wire_fixture::daemon_with_capabilities(
        Script::PlacementWait { job_id: true },
        &["exec-remote/v1", exec::types::PROGRESS_CAPABILITY],
        1,
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let registry = registry();
    let task_id = start(&registry, dir.path(), daemon.connection.clone());
    wait_for(
        "progress must supply the job id before cancellation",
        || {
            registry
                .status(&task_id, "session", None, None, 0)
                .unwrap()
                .remote_job_id
        },
    )
    .await;
    let task = registry.task(&task_id).unwrap();
    let saved = read_task(&task.paths.json).unwrap();
    let remote = saved.remote.unwrap();
    assert_eq!(remote.job_id, Some(id()));
    assert!(!remote.accepted);
    assert_eq!(remote.last_seq, None);
    let killing = registry.clone();
    let killed_id = task_id.clone();
    let done = tokio::task::spawn_blocking(move || killing.kill(&killed_id, "session").unwrap())
        .await
        .unwrap();
    assert_eq!(done.info.status, BgTaskStatus::Killed);
    let expected_job_id = id().to_string();
    assert_eq!(
        done.remote_job_id.as_deref(),
        Some(expected_job_id.as_str())
    );
    assert!(
        done.output_preview
            .contains("command never started on ck-motor"),
        "{done:?}"
    );
    assert!(!done.output_preview.contains("ran remotely"), "{done:?}");
    let requests = cancel_requests(&daemon);
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["params"]["job_id"], id().to_string());
    let saved = read_task(&task.paths.json).unwrap();
    let remote = saved.remote.unwrap();
    assert!(!remote.accepted, "the fake server never released Accepted");
    assert_eq!(remote.terminal.unwrap().ran, Some(Ran::None));
}

async fn stalled_runner(started: bool) -> crate::exec_remote::wire_fixture::Daemon {
    crate::exec_remote::wire_fixture::daemon_with_capabilities(
        Script::PlacementCancelStalls { started },
        &["exec-remote/v1", exec::types::PROGRESS_CAPABILITY],
        2,
    )
    .await
}

async fn wait_for_job(task: &BgTask, started: bool) {
    wait_for("runner job must be known before cancelling", || {
        let state = task.state.lock().unwrap();
        let remote = state.metadata.remote.as_ref().unwrap();
        (remote.job_id == Some(id()) && (!started || remote.started.is_some())).then_some(())
    })
    .await;
}

#[tokio::test]
async fn remote_cancel_placement_stall_finishes_locally() {
    let daemon = stalled_runner(false).await;
    let dir = tempfile::tempdir().unwrap();
    let clock = PausedReattachClock::new(dir.path());
    let registry = registry();
    let logs = Arc::new(Mutex::new(Vec::new()));
    remote_launch_log_captures()
        .lock()
        .unwrap()
        .insert(canonicalized_path(dir.path()), logs.clone());
    let task_id = start(&registry, dir.path(), daemon.connection.clone());
    let task = registry.task(&task_id).unwrap();
    wait_for_job(&task, false).await;

    let killing = registry.clone();
    let killed_id = task_id.clone();
    let kill = tokio::task::spawn_blocking(move || killing.kill(&killed_id, "session"));
    daemon.wait_for_requests("exec.cancel", 1).await;
    wait_for(
        "attach must observe that the runner is still queued",
        || {
            let state = task.state.lock().unwrap();
            (state.metadata.remote.as_ref().unwrap().queue_wait_ms == Some(11)).then_some(())
        },
    )
    .await;
    clock.advance(CANCEL_WAIT - Duration::from_secs(1));
    assert!(!task.state.lock().unwrap().metadata.is_terminal());
    clock.advance(Duration::from_secs(1));

    let done = tokio::time::timeout(Duration::from_secs(3), terminal(&registry, &task_id))
        .await
        .expect("an unconfirmed placement cancellation must finish after the bounded wait");
    assert_eq!(done.info.status, BgTaskStatus::Killed);
    assert!(done.output_preview.contains(UNCONFIRMED), "{done:?}");
    assert!(!done.output_preview.contains("ran remotely"), "{done:?}");
    assert_eq!(
        kill.await.unwrap().unwrap().info.status,
        BgTaskStatus::Killed
    );
    let completions = wait_for("local cancellation must be delivered", || {
        let completions = registry.drain_completions_for_session(Some("session"));
        (!completions.is_empty()).then_some(completions)
    })
    .await;
    assert_eq!(completions.len(), 1);
    assert_eq!(completions[0].task_id, task_id);
    assert_eq!(
        registry.ack_completions_for_session(Some("session"), std::slice::from_ref(&task_id)),
        vec![task_id.clone()]
    );

    daemon.completion_gate.notify_one();
    remote_worker_exited(&task_id).await;
    let logs = logs.lock().unwrap();
    assert!(
        logs.iter().any(|line| line.contains(&format!(
            "discarded late runner terminal task_id={task_id} job_id={}",
            id()
        ))),
        "{logs:?}"
    );
    assert!(registry
        .drain_completions_for_session(Some("session"))
        .is_empty());
    let saved = read_task(&task.paths.json).unwrap();
    assert_eq!(saved.status, BgTaskStatus::Killed);
    assert!(saved.completion_delivered);
    assert!(saved.remote.unwrap().terminal.is_none());
}

#[tokio::test]
async fn remote_cancel_placement_stall_keeps_recovery_if_start_is_observed() {
    let daemon = stalled_runner(true).await;
    let dir = tempfile::tempdir().unwrap();
    let clock = PausedReattachClock::new(dir.path());
    let registry = registry();
    let task_id = start(&registry, dir.path(), daemon.connection.clone());
    let task = registry.task(&task_id).unwrap();
    wait_for_job(&task, false).await;
    let killing = registry.clone();
    let killed_id = task_id.clone();
    let kill = tokio::task::spawn_blocking(move || killing.kill(&killed_id, "session"));
    wait_for_job(&task, true).await;
    assert!(read_task(&task.paths.json)
        .unwrap()
        .remote
        .unwrap()
        .cancel_placement_deadline_ms
        .is_some());
    clock.advance(CANCEL_WAIT);
    assert!(!task.state.lock().unwrap().metadata.is_terminal());

    daemon.completion_gate.notify_one();
    let done = terminal(&registry, &task_id).await;
    assert_eq!(done.info.status, BgTaskStatus::FateUnknown);
    assert!(!done.output_preview.contains(UNCONFIRMED), "{done:?}");
    assert_eq!(
        kill.await.unwrap().unwrap().info.status,
        BgTaskStatus::FateUnknown
    );
}

#[tokio::test]
async fn remote_cancel_placement_stall_keeps_original_deadline_across_restart() {
    let daemon = stalled_runner(false).await;
    let dir = tempfile::tempdir().unwrap();
    let clock = PausedReattachClock::new(dir.path());
    let original = registry();
    let task_id = start(&original, dir.path(), daemon.connection.clone());
    let task = original.task(&task_id).unwrap();
    wait_for_job(&task, false).await;
    // Stop the first worker after it sees the kill, before it can send it.
    stopped_draining_roots()
        .lock()
        .unwrap()
        .insert(dir.path().into());
    let (pending, _) = timed_kill(&original, &task_id, Some(Duration::from_millis(250))).await;
    assert!(pending.unwrap_err().contains("remote cancellation pending"));
    remote_worker_exited(&task_id).await;
    let paths = task.paths.clone();
    assert!(!read_task(&paths.json).unwrap().is_terminal());
    drop(task);
    drop(original);

    clock.advance(Duration::from_secs(90));
    let restarted = registry();
    restarted.replay_session(dir.path(), "session").unwrap();
    daemon.wait_for_requests("exec.cancel", 1).await;
    daemon.wait_for_requests("exec.attach", 1).await;
    clock.advance(CANCEL_WAIT - Duration::from_secs(90));
    let done = tokio::time::timeout(Duration::from_secs(3), terminal(&restarted, &task_id))
        .await
        .expect("restarting AFT must not restart the cancellation wait");
    assert_eq!(done.info.status, BgTaskStatus::Killed);
    assert!(done.output_preview.contains(UNCONFIRMED), "{done:?}");
    assert_eq!(exec_runs(&daemon).len(), 1);

    daemon.completion_gate.notify_one();
    wait_for("the restarted worker must exit", || {
        (remote_workers(&task_id).1 == 2).then_some(())
    })
    .await;
    drop(restarted);
    let recovered = registry();
    recovered.replay_session(dir.path(), "session").unwrap();
    let done = terminal(&recovered, &task_id).await;
    assert_eq!(done.info.status, BgTaskStatus::Killed);
    assert!(done.output_preview.contains(UNCONFIRMED), "{done:?}");
    assert_eq!(
        remote_workers(&task_id).0,
        2,
        "terminal replay must not start a worker"
    );
}
