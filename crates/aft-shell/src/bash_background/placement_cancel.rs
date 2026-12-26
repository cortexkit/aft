use super::*;
use crate::bash_background::registry::{ShellStop, STOPPED_BY_PERSON_REASON};
use crate::bash_background::HardKill;
use crate::exec_remote::wire_fixture::{
    AdmissionCancel, Daemon, UploadCancel, LATE_CANCEL_OUTPUT, UPLOAD_CANCEL_JOB_ID,
};

const CANCEL_WAIT: Duration = Duration::from_secs(120);
const UNCONFIRMED: &str = "cancelled before start; runner did not confirm cancellation";
const KILL_UNCONFIRMED: &str = "killed; the runner did not confirm cancellation within 2 minutes, so the job may still run on the build server; don't rerun it unless you have checked";
const ADMISSION_EXPIRED: &str =
    "runner never admitted the job within its queue limit; it did not run";
// The queue limit and another five minutes of grace.
const ADMISSION_WAIT: Duration = Duration::from_secs(super::super::admission::QUEUE_WAIT_S + 300);

#[test]
fn remote_unknown_outcome_without_a_sent_cancel_keeps_existing_advice() {
    for caller_cancel in [None, Some(remote_types::CallerCancel::Requested)] {
        let dir = tempfile::tempdir().unwrap();
        let (registry, task_id, paths) =
            persist_accepted_with_snapshot(dir.path(), dir.path().join("unused"), "printf unused");
        let task = registry.task(&task_id).unwrap();
        task.state
            .lock()
            .unwrap()
            .metadata
            .remote
            .as_mut()
            .unwrap()
            .caller_cancel = caller_cancel;

        registry.remote_terminal(&task, Verdict::OutcomeUnknown, None);

        let done = registry.observed_status(&task_id, "session", 8192).unwrap();
        let expected = format!("remote outcome unknown (job {}); the remote job could not affect this machine or the network, so rerunning is safe; job {} may still be running on ck-motor and holding this workspace for up to its run timeout of 30s, and AFT can no longer fetch its result: a rerun in this workspace waits behind it and can be refused with queue_wait_exceeded, so wait for it to end or cancel it with bash_kill, then rerun", id(), id());
        assert_eq!(done.info.status_reason.as_deref(), Some(expected.as_str()));
        assert!(done.output_preview.contains(&expected), "{done:?}");
        assert_eq!(
            read_task(&paths.json)
                .unwrap()
                .remote
                .unwrap()
                .caller_cancel,
            caller_cancel
        );
    }
}

#[tokio::test]
async fn remote_admission_stall_ends_at_queue_limit_plus_grace() {
    assert_admission_stall(HardKill::After(Duration::from_secs(30)), ADMISSION_WAIT).await;
}

#[tokio::test]
async fn remote_admission_stall_without_a_timeout_ends_after_the_same_wait() {
    assert_admission_stall(HardKill::Default, ADMISSION_WAIT).await;
}

async fn assert_admission_stall(hard_kill: HardKill, wait: Duration) {
    let daemon = gated_admission_runner(false).await;
    let dir = tempfile::tempdir().unwrap();
    let clock = PausedReattachClock::new(dir.path());
    let registry = registry();
    let task_id = start_with_hard_kill(&registry, dir.path(), daemon.connection.clone(), hard_kill);
    let task = registry.task(&task_id).unwrap();
    wait_for_job(&task, false).await;
    let expected_deadline = source_cancel::runner_wall_now_ms(Some(dir.path())) + duration_ms(wait);
    let saved = read_task(&task.paths.json).unwrap().remote.unwrap();
    assert_eq!(saved.admission_deadline_ms, Some(expected_deadline));

    clock.advance(wait - Duration::from_millis(1));
    assert_no_admission_cancel(&daemon, &task).await;
    clock.advance(Duration::from_millis(1));

    let done = tokio::time::timeout(Duration::from_secs(3), terminal(&registry, &task_id))
        .await
        .expect("the job must finish once its queue limit plus grace has elapsed");
    assert_eq!(done.info.status, BgTaskStatus::Failed);
    assert!(done.output_preview.contains(ADMISSION_EXPIRED), "{done:?}");
    assert!(!done.output_preview.contains("ran remotely"), "{done:?}");
    assert_eq!(cancel_requests(&daemon).len(), 1);
    assert_eq!(
        cancel_requests(&daemon)[0]["params"]["job_id"],
        id().to_string()
    );

    remote_worker_exited(&task_id).await;
    let saved = read_task(&task.paths.json).unwrap();
    assert_eq!(saved.status, BgTaskStatus::Failed);
    let remote = saved.remote.unwrap();
    assert!(remote.started.is_none());
    let terminal = remote.terminal.unwrap();
    assert_eq!(terminal.ran, Some(Ran::None));
    assert_eq!(exec::grade(&terminal), Verdict::Cancelled);
    assert!(!remote.cancel_requested);
    assert_eq!(cancel_requests(&daemon).len(), 1);
}

async fn assert_no_admission_cancel(
    daemon: &crate::exec_remote::wire_fixture::Daemon,
    task: &BgTask,
) {
    assert!(tokio::time::timeout(
        Duration::from_millis(150),
        daemon.wait_for_requests("exec.cancel", 1)
    )
    .await
    .is_err());
    assert!(!task.state.lock().unwrap().metadata.is_terminal());
}

async fn gated_admission_runner(connect: bool) -> crate::exec_remote::wire_fixture::Daemon {
    crate::exec_remote::wire_fixture::daemon_with_capabilities(
        Script::GatedAdmissionBackstop {
            connect,
            cancel: AdmissionCancel::Confirm,
        },
        &["exec-remote/v1", exec::types::PROGRESS_CAPABILITY],
        1,
    )
    .await
}

#[tokio::test]
async fn remote_admission_unconfirmed_cancel_keeps_debt_and_late_result() {
    assert_admission_without_proof(AdmissionCancel::Refuse).await;
}

#[tokio::test]
async fn remote_admission_cancel_receipt_is_not_terminal_proof() {
    assert_admission_without_proof(AdmissionCancel::ReceiptOnly).await;
}

async fn assert_admission_without_proof(cancel: AdmissionCancel) {
    let daemon = crate::exec_remote::wire_fixture::daemon_with_capabilities(
        Script::GatedAdmissionBackstop {
            connect: false,
            cancel,
        },
        &["exec-remote/v1", exec::types::PROGRESS_CAPABILITY],
        2,
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let clock = PausedReattachClock::new(dir.path());
    let registry = registry();
    let task_id = start(&registry, dir.path(), daemon.connection.clone());
    let task = registry.task(&task_id).unwrap();
    wait_for_job(&task, false).await;
    clock.advance(ADMISSION_WAIT);

    let done = tokio::time::timeout(Duration::from_secs(8), terminal(&registry, &task_id))
        .await
        .expect("an unconfirmed cancellation must end the local wait");
    assert_eq!(done.info.status, BgTaskStatus::FateUnknown);
    assert!(done.output_preview.contains("runner never admitted the job within its queue limit; cancellation not confirmed, so it may still run"));
    assert!(
        read_task(&task.paths.json)
            .unwrap()
            .remote
            .unwrap()
            .cancel_pending
    );
    assert!(owed_cancel_marker(&task.paths).unwrap().is_file());
    tokio::time::timeout(
        Duration::from_secs(3),
        daemon.wait_for_requests("exec.cancel", 2),
    )
    .await
    .expect("a worker must retry the owed cancellation");
    let completions = wait_for("the local outcome must be reported once", || {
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

    daemon.acceptance_gate.notify_one();
    daemon.completion_gate.notify_one();
    remote_worker_exited(&task_id).await;
    let saved = read_task(&task.paths.json).unwrap();
    assert_eq!(saved.status, BgTaskStatus::Completed);
    assert!(saved.completion_delivered);
    let remote = saved.remote.unwrap();
    assert_eq!(
        exec::grade(&remote.terminal.unwrap()),
        Verdict::Exited { code: 0 }
    );
    assert!(!remote.cancel_pending);
    assert!(!owed_cancel_marker(&task.paths).unwrap().exists());
    let snapshot = registry
        .status(&task_id, "session", None, None, 1024)
        .unwrap();
    assert_eq!(snapshot.info.status, BgTaskStatus::Completed);
    assert_eq!(snapshot.exit_code, Some(0));
    assert!(registry
        .drain_completions_for_session(Some("session"))
        .is_empty());
}

#[tokio::test]
async fn remote_admission_at_the_last_tick_runs_normally() {
    let daemon = gated_admission_runner(false).await;
    let dir = tempfile::tempdir().unwrap();
    let clock = PausedReattachClock::new(dir.path());
    let registry = registry();
    let task_id = start(&registry, dir.path(), daemon.connection.clone());
    let task = registry.task(&task_id).unwrap();
    wait_for_job(&task, false).await;
    clock.advance(ADMISSION_WAIT - Duration::from_millis(1));
    daemon.acceptance_gate.notify_one();
    wait_for_job(&task, true).await;
    clock.advance(Duration::from_millis(1));
    assert_no_admission_cancel(&daemon, &task).await;
    daemon.completion_gate.notify_one();
    let done = terminal(&registry, &task_id).await;
    assert_eq!(done.info.status, BgTaskStatus::Completed);
    assert_eq!(done.exit_code, Some(0));
    assert!(cancel_requests(&daemon).is_empty());
}

#[tokio::test]
async fn remote_admission_with_host_connection_evidence_keeps_waiting() {
    let daemon = gated_admission_runner(true).await;
    let dir = tempfile::tempdir().unwrap();
    let clock = PausedReattachClock::new(dir.path());
    let registry = registry();
    let task_id = start(&registry, dir.path(), daemon.connection.clone());
    let task = registry.task(&task_id).unwrap();
    wait_for("host connection progress must be observed", || {
        let state = task.state.lock().unwrap();
        state
            .metadata
            .remote
            .as_ref()
            .unwrap()
            .host_connect_seen
            .then_some(())
    })
    .await;
    clock.advance(ADMISSION_WAIT);
    assert_no_admission_cancel(&daemon, &task).await;
    daemon.acceptance_gate.notify_one();
    daemon.completion_gate.notify_one();
    let done = terminal(&registry, &task_id).await;
    assert_eq!(done.info.status, BgTaskStatus::Completed);
}

#[tokio::test]
async fn remote_admission_restart_uses_the_saved_deadline() {
    let daemon = gated_admission_runner(false).await;
    let dir = tempfile::tempdir().unwrap();
    let clock = PausedReattachClock::new(dir.path());
    let (original, task_id, paths) = persist_accepted_with_snapshot(
        dir.path(),
        daemon.connection.clone(),
        "printf must-not-run",
    );
    // Model the record left by a process that exited while its job was in placement.
    let mut saved = read_task(&paths.json).unwrap();
    let remote = saved.remote.as_mut().unwrap();
    remote.accepted = false;
    remote.queue_position = None;
    let deadline =
        source_cancel::runner_wall_now_ms(Some(dir.path())) + duration_ms(ADMISSION_WAIT);
    remote.admission_deadline_ms = Some(deadline);
    write_task(&paths.json, &saved).unwrap();
    original.dual_write_task(&paths, &saved);
    drop(original);

    // The limit passed while AFT was off. An attach must confirm that the job
    // is still in placement, not give it a new interval or cancel it blindly.
    clock.advance(ADMISSION_WAIT + Duration::from_millis(1));
    let restarted = registry();
    restarted.replay_session(dir.path(), "session").unwrap();
    let done = tokio::time::timeout(Duration::from_secs(3), terminal(&restarted, &task_id))
        .await
        .expect("restarting AFT must not restart the admission wait");
    assert_eq!(done.info.status, BgTaskStatus::Failed);
    assert!(done.output_preview.contains(ADMISSION_EXPIRED), "{done:?}");
    assert_eq!(
        read_task(&paths.json)
            .unwrap()
            .remote
            .unwrap()
            .admission_deadline_ms,
        Some(deadline)
    );
    let order: Vec<_> = daemon
        .log
        .lock()
        .unwrap()
        .iter()
        .filter_map(|(_, body)| match body["method"].as_str() {
            Some("exec.attach") => Some("exec.attach"),
            Some("exec.cancel") => Some("exec.cancel"),
            _ => None,
        })
        .collect();
    assert_eq!(
        order,
        ["exec.attach", "exec.cancel"],
        "inspect the saved job before cancelling it"
    );
    assert!(exec_runs(&daemon).is_empty(), "replay must not resubmit");
    remote_worker_exited(&task_id).await;
}

/// A failed first attach does not show that the job is still in the queue.
/// Follow the same job without either cancelling or renewing its queue wait.
#[tokio::test]
async fn remote_admission_expired_at_restart_follows_a_job_whose_attach_failed() {
    use crate::exec_remote::wire_fixture::{outage_daemon_with_replay, OutageReplay};

    let daemon = outage_daemon_with_replay(OutageReplay::NotFoundOnce).await;
    let dir = tempfile::tempdir().unwrap();
    let clock = PausedReattachClock::new(dir.path());
    let (original, task_id, paths) = persist_accepted_with_snapshot(
        dir.path(),
        daemon.connection.clone(),
        "printf must-not-run",
    );
    let mut saved = read_task(&paths.json).unwrap();
    let remote = saved.remote.as_mut().unwrap();
    remote.accepted = false;
    remote.queue_position = None;
    remote.admission_deadline_ms =
        Some(source_cancel::runner_wall_now_ms(Some(dir.path())) + duration_ms(ADMISSION_WAIT));
    write_task(&paths.json, &saved).unwrap();
    original.dual_write_task(&paths, &saved);
    drop(original);
    clock.advance(ADMISSION_WAIT + Duration::from_secs(60));

    let restarted = registry();
    let mut pauses = clock.control_pauses();
    restarted.replay_session(dir.path(), "session").unwrap();
    let backoff = tokio::select! {
        pause = pauses.wait_for(|delay| !delay.is_zero()) => *pause.unwrap(),
        () = daemon.wait_for_requests("exec.cancel", 1) => panic!("a failed attach does not authorize cancellation"),
    };
    clock.advance(backoff);
    remote_worker_exited(&task_id).await;
    assert!(
        daemon.methods("exec.cancel").is_empty(),
        "no attach reported that the job was still waiting"
    );
    let saved = read_task(&paths.json).unwrap();
    assert_eq!(saved.status, BgTaskStatus::Completed);
    assert_eq!(fs::read(&paths.stdout).unwrap(), b"AB");
    assert!(!saved.remote.unwrap().cancel_pending);
    assert!(!owed_cancel_marker(&paths).unwrap().exists());
    assert_eq!(daemon.methods("exec.attach").len(), 2);
    assert!(daemon.methods("exec.run").is_empty(), "never resubmit");
    let task = restarted.task(&task_id).unwrap();
    wait_for("the finished worker must free the task", || {
        (!task.remote_worker_running.load(Ordering::Acquire)).then_some(())
    })
    .await;
}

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

#[tokio::test]
async fn remote_cancel_restart_with_progress_id_cancels_before_acceptance() {
    let daemon = daemon(Script::PlacementWait { job_id: true }, "exec-remote/v1").await;
    let dir = tempfile::tempdir().unwrap();
    let (original, task_id, paths) = persist_accepted_with_snapshot(
        dir.path(),
        daemon.connection.clone(),
        "printf must-not-run",
    );
    let mut saved = read_task(&paths.json).unwrap();
    let remote = saved.remote.as_mut().unwrap();
    remote.accepted = false;
    remote.queue_position = None;
    remote.cancel_requested = true;
    write_task(&paths.json, &saved).unwrap();
    original.dual_write_task(&paths, &saved);
    drop(original);
    let restarted = registry();
    restarted.replay_session(dir.path(), "session").unwrap();
    let done = terminal(&restarted, &task_id).await;
    assert_eq!(done.info.status, BgTaskStatus::Killed);
    assert!(
        done.output_preview
            .contains("command never started on ck-motor"),
        "{done:?}"
    );
    let requests = cancel_requests(&daemon);
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["params"]["job_id"], id().to_string());
    assert!(!daemon
        .log
        .lock()
        .unwrap()
        .iter()
        .any(|(_, body)| body["method"] == "exec.run"));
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
async fn remote_cancel_placement_stall_finishes_locally_then_records_late_exit_once() {
    let daemon = daemon(Script::PlacementCancelStallsWithOutput, "exec-remote/v1").await;
    let dir = tempfile::tempdir().unwrap();
    let clock = PausedReattachClock::new(dir.path());
    let registry = registry();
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
    assert_eq!(done.info.status, BgTaskStatus::FateUnknown);
    assert!(done.output_preview.contains(UNCONFIRMED), "{done:?}");
    assert!(!done.output_preview.contains("ran remotely"), "{done:?}");
    assert!(!done.output_preview.contains(LATE_CANCEL_OUTPUT));
    assert_eq!(
        kill.await.unwrap().unwrap().info.status,
        BgTaskStatus::FateUnknown
    );
    let saved = read_task(&task.paths.json).unwrap();
    let remote = saved.remote.unwrap();
    assert!(!remote.accepted);
    assert!(remote.cancel_pending);
    assert!(owed_cancel_marker(&task.paths).unwrap().is_file());
    daemon.wait_for_requests("exec.cancel", 2).await;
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

    assert_late_output_before_exit(&daemon, &registry, &task).await;
    daemon.completion_gate.notify_one();
    remote_worker_exited(&task_id).await;
    assert!(registry
        .drain_completions_for_session(Some("session"))
        .is_empty());
    let saved = read_task(&task.paths.json).unwrap();
    assert_eq!(saved.status, BgTaskStatus::Completed);
    assert_eq!(saved.exit_code, Some(0));
    assert!(saved.completion_delivered);
    let remote = saved.remote.unwrap();
    assert_eq!(
        exec::grade(&remote.terminal.unwrap()),
        Verdict::Exited { code: 0 }
    );
    assert!(!remote.cancel_pending);
    assert!(!owed_cancel_marker(&task.paths).unwrap().exists());
    assert!(task.state.lock().unwrap().terminal_output_cache.is_none());
    let snapshot = registry
        .status(&task_id, "session", None, None, 1024)
        .unwrap();
    assert_eq!(snapshot.info.status, BgTaskStatus::Completed);
    assert_eq!(snapshot.exit_code, Some(0));
    assert!(snapshot
        .output_preview
        .contains(LATE_CANCEL_OUTPUT.trim_end()));
}

async fn assert_late_output_before_exit(daemon: &Daemon, registry: &BgTaskRegistry, task: &BgTask) {
    daemon.output_gate.notify_one();
    wait_for("late stdout must reach the task before final exit", || {
        let state = task.state.lock().unwrap();
        state
            .metadata
            .remote
            .as_ref()?
            .output_received
            .then_some(())
    })
    .await;
    let snapshot = registry
        .status(&task.task_id, "session", None, None, 1024)
        .unwrap();
    assert_eq!(snapshot.info.status, BgTaskStatus::FateUnknown);
    assert!(
        snapshot
            .output_preview
            .contains(LATE_CANCEL_OUTPUT.trim_end()),
        "late stdout missing from bash_status: {snapshot:?}"
    );
}

#[tokio::test]
async fn remote_cancel_placement_stall_uses_runner_result_before_deadline_if_start_is_observed() {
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
        .kill_deadline_ms
        .is_some());
    clock.advance(CANCEL_WAIT - Duration::from_millis(1));
    assert!(!task.state.lock().unwrap().metadata.is_terminal());

    daemon.completion_gate.notify_one();
    let done = terminal(&registry, &task_id).await;
    assert_eq!(done.info.status, BgTaskStatus::FateUnknown);
    assert!(!done.output_preview.contains(UNCONFIRMED), "{done:?}");
    assert!(!done.output_preview.contains(KILL_UNCONFIRMED), "{done:?}");
    assert_eq!(
        kill.await.unwrap().unwrap().info.status,
        BgTaskStatus::FateUnknown
    );
}

async fn wait_for_accepted_queue(task: &BgTask) {
    wait_for(
        "the runner must accept the task without starting it",
        || {
            let state = task.state.lock().unwrap();
            let remote = state.metadata.remote.as_ref().unwrap();
            (remote.accepted && remote.started.is_none()).then_some(())
        },
    )
    .await;
}

#[tokio::test]
async fn remote_cancel_accepted_stall_ends_locally_then_records_late_exit_once() {
    let daemon = daemon(Script::AcceptedCancelStallsWithOutput, "exec-remote/v1").await;
    let dir = tempfile::tempdir().unwrap();
    let clock = PausedReattachClock::new(dir.path());
    let registry = registry();
    let task_id = start(&registry, dir.path(), daemon.connection.clone());
    let task = registry.task(&task_id).unwrap();
    wait_for_accepted_queue(&task).await;

    let (pending, _) = timed_kill(&registry, &task_id, Some(Duration::from_millis(250))).await;
    assert!(pending.unwrap_err().contains("remote cancellation pending"));
    daemon.wait_for_requests("exec.attach", 1).await;
    clock.advance(CANCEL_WAIT - Duration::from_millis(1));
    assert!(!task.state.lock().unwrap().metadata.is_terminal());
    clock.advance(Duration::from_millis(1));

    let done = tokio::time::timeout(Duration::from_millis(900), terminal(&registry, &task_id))
        .await
        .expect("an accepted runner job must stop counting as running at the kill deadline");
    assert_eq!(done.info.status, BgTaskStatus::FateUnknown);
    assert_eq!(done.info.status_reason.as_deref(), Some(KILL_UNCONFIRMED));
    assert!(!done.output_preview.contains(LATE_CANCEL_OUTPUT));
    let saved = read_task(&task.paths.json).unwrap();
    assert!(saved.finished_at.is_some());
    assert!(saved.remote.unwrap().cancel_pending);
    assert!(owed_cancel_marker(&task.paths).unwrap().is_file());
    daemon.wait_for_requests("exec.cancel", 2).await;

    let completions = wait_for("the local outcome must be reported once", || {
        let completions = registry.drain_completions_for_session(Some("session"));
        (!completions.is_empty()).then_some(completions)
    })
    .await;
    assert_eq!(completions.len(), 1);
    assert_eq!(completions[0].task_id, task_id);
    assert!(completions[0].output_preview.contains(KILL_UNCONFIRMED));
    assert_eq!(
        registry.ack_completions_for_session(Some("session"), std::slice::from_ref(&task_id)),
        vec![task_id.clone()]
    );

    assert_late_output_before_exit(&daemon, &registry, &task).await;
    daemon.completion_gate.notify_one();
    remote_worker_exited(&task_id).await;
    let saved = read_task(&task.paths.json).unwrap();
    assert_eq!(saved.status, BgTaskStatus::Failed);
    assert_eq!(saved.exit_code, Some(7));
    assert!(saved.completion_delivered);
    assert!(!saved.remote.unwrap().cancel_pending);
    assert!(!owed_cancel_marker(&task.paths).unwrap().exists());
    assert!(task.state.lock().unwrap().terminal_output_cache.is_none());
    let snapshot = registry
        .status(&task_id, "session", None, None, 1024)
        .unwrap();
    assert_eq!(snapshot.info.status, BgTaskStatus::Failed);
    assert_eq!(snapshot.exit_code, Some(7));
    assert!(snapshot
        .output_preview
        .contains(LATE_CANCEL_OUTPUT.trim_end()));
    assert!(registry
        .drain_completions_for_session(Some("session"))
        .is_empty());
}

#[tokio::test]
async fn remote_caller_cancel_keeps_killed_when_attach_cannot_recover_output() {
    let daemon = daemon(Script::CancelTerminalGap, "exec-remote/v1").await;
    let dir = tempfile::tempdir().unwrap();
    shorten_reattach_budget(dir.path());
    let clock = PausedReattachClock::new(dir.path());
    let registry = registry();
    let task_id = start(&registry, dir.path(), daemon.connection.clone());
    let task = registry.task(&task_id).unwrap();
    wait_for_job(&task, false).await;

    let (pending, _) = timed_kill(&registry, &task_id, Some(Duration::from_millis(250))).await;
    assert!(pending.unwrap_err().contains("remote cancellation pending"));
    daemon.wait_for_requests("exec.cancel", 1).await;
    daemon.wait_for_requests("exec.attach", 2).await;

    let saved = read_task(&task.paths.json).unwrap().remote.unwrap();
    assert_eq!(
        saved.caller_cancel,
        Some(remote_types::CallerCancel::Sent(id()))
    );
    let proof = saved.gap_recovery.unwrap().terminal;
    assert_eq!(proof.job_id, id());
    assert!(proof.execution_ended());
    assert_eq!(proof.outcome, Outcome::OutcomeUnknown);
    assert!(saved.terminal.is_none());

    let budget = Duration::from_millis(1_500);
    assert!(
        source_cancel::runner_wall_now_ms(Some(dir.path())) + duration_ms(budget)
            < saved.kill_deadline_ms.unwrap()
    );
    clock.advance(budget);
    let done = terminal(&registry, &task_id).await;
    let saved = read_task(&task.paths.json).unwrap();
    assert_eq!(saved.remote.unwrap().terminal, Some(proof));
    assert_eq!(saved.incomplete_output, [(0, 0)]);
    assert_eq!(fs::read(&task.paths.stdout).unwrap(), b"B");
    assert_eq!(done.info.status, BgTaskStatus::Killed);
    assert_eq!(done.exit_code, None);
}

#[tokio::test]
async fn person_stop_remote_cancel_pending_then_confirms_with_person_reason() {
    let daemon = daemon(Script::AcceptedCancelWithGatedProof, "exec-remote/v1").await;
    let dir = tempfile::tempdir().unwrap();
    let _clock = PausedReattachClock::new(dir.path());
    let registry = registry();
    let task_id = start(&registry, dir.path(), daemon.connection.clone());
    let task = registry.task(&task_id).unwrap();
    wait_for_job(&task, true).await;

    let reader = registry.shell_reader(&task_id).unwrap();
    let stop = tokio::task::spawn_blocking(move || reader.stop_by_person());
    daemon.wait_for_requests("exec.attach", 1).await;
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(8), stop)
            .await
            .unwrap()
            .unwrap(),
        Some(ShellStop::Pending)
    );
    assert!(!task.state.lock().unwrap().metadata.is_terminal());

    daemon.completion_gate.notify_one();
    let done = tokio::time::timeout(Duration::from_secs(30), terminal(&registry, &task_id))
        .await
        .unwrap();
    assert_eq!(done.info.status, BgTaskStatus::Killed);
    assert_eq!(done.exit_code, None);
    assert_eq!(
        done.info.status_reason.as_deref(),
        Some(STOPPED_BY_PERSON_REASON)
    );
    let saved = read_task(&task.paths.json).unwrap();
    assert_eq!(
        saved.status_reason.as_deref(),
        Some(STOPPED_BY_PERSON_REASON)
    );
    let record = crate::bash_background::frames::bash_bodies(&saved, None, None).facts;
    assert_eq!(record["endReason"], "killed");
}

#[tokio::test]
async fn person_stop_remote_cancel_can_end_unconfirmed_without_claiming_an_exit() {
    let daemon = daemon(Script::AcceptedCancelStalls, "exec-remote/v1").await;
    let dir = tempfile::tempdir().unwrap();
    let clock = PausedReattachClock::new(dir.path());
    let registry = registry();
    let task_id = start(&registry, dir.path(), daemon.connection.clone());
    let task = registry.task(&task_id).unwrap();
    wait_for_accepted_queue(&task).await;

    let reader = registry.shell_reader(&task_id).unwrap();
    let stop = tokio::task::spawn_blocking(move || reader.stop_by_person());
    daemon.wait_for_requests("exec.attach", 1).await;
    clock.advance(CANCEL_WAIT);
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), stop)
            .await
            .unwrap()
            .unwrap(),
        Some(ShellStop::Unconfirmed)
    );
    let done = terminal(&registry, &task_id).await;
    assert_eq!(done.info.status, BgTaskStatus::FateUnknown);
    assert_eq!(done.exit_code, None);
    assert_eq!(
        done.info.status_reason.as_deref(),
        Some(STOPPED_BY_PERSON_REASON)
    );
    assert!(done.output_preview.contains(KILL_UNCONFIRMED));
    assert_eq!(
        registry.shell_reader(&task_id).unwrap().stop_by_person(),
        Some(ShellStop::AlreadyFinished)
    );
}

#[tokio::test]
async fn exec_remote_cancel_before_start_is_killed_without_unknown_warning() {
    assert_cancel_terminal(
        || cancel_terminal(Outcome::Cancelled, None, Ran::None),
        "",
        BgTaskStatus::Killed,
    )
    .await;
}

#[tokio::test]
async fn remote_upload_cancel_live_terminal_is_replayed_after_kill() {
    // AFT switches to attach after exec.cancel, even when the original stream
    // also received the terminal. Remote Builds replays the same proof there.
    assert_upload_cancel(UploadCancel::LiveAndReplay).await;
}

#[tokio::test]
async fn remote_upload_cancel_recovers_terminal_after_stream_loss() {
    assert_upload_cancel(UploadCancel::ReplayOnly).await;
}

#[tokio::test]
async fn remote_upload_cancel_without_terminal_stays_outcome_unknown() {
    assert_upload_cancel(UploadCancel::ReceiptOnly).await;
}

async fn assert_upload_cancel(delivery: UploadCancel) {
    let daemon = crate::exec_remote::wire_fixture::daemon_with_capabilities(
        Script::UploadCancel(delivery),
        &["exec-remote/v1", exec::types::PROGRESS_CAPABILITY],
        1,
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let clock = PausedReattachClock::new(dir.path());
    shorten_reattach_budget(dir.path());
    let registry = registry();
    let mut launch = launch(daemon.connection.clone());
    launch.explicit_runon = true;
    let task_id = start_with_launch(&registry, dir.path(), launch, HardKill::Default);
    let task = registry.task(&task_id).unwrap();
    let job_id = UPLOAD_CANCEL_JOB_ID.parse().unwrap();
    wait_for(
        "upload progress must identify a job before Accepted",
        || {
            let state = task.state.lock().unwrap();
            let remote = state.metadata.remote.as_ref()?;
            let uploading = state
                .remote_admission_progress
                .as_ref()
                .is_some_and(|progress| {
                    progress
                        .render(admission_now_ms(Some(dir.path())))
                        .starts_with("The remote job is uploading its files")
                });
            (uploading && remote.job_id == Some(job_id) && !remote.accepted).then_some(())
        },
    )
    .await;

    let stopping = registry.clone();
    let stopped_id = task_id.clone();
    let kill = tokio::task::spawn_blocking(move || stopping.kill_for_reply(&stopped_id, "session"));
    let confirmed = !matches!(delivery, UploadCancel::ReceiptOnly);
    if !confirmed {
        daemon.wait_for_requests("exec.attach", 1).await;
        // The second budgeted wait is recovery after the empty attach stream.
        clock.after_waits(2).await;
        assert!(!task.is_terminal(), "a receipt alone is not terminal proof");
        clock.advance(Duration::from_secs(2));
    }
    let killed = kill.await.unwrap().unwrap();
    remote_worker_exited(&task_id).await;
    let status = registry
        .status_settled(&task_id, "session", None, None, 8192)
        .unwrap();
    let completions = registry.drain_completions_for_session(Some("session"));
    assert_eq!(completions.len(), 1);
    let completion = &completions[0];
    assert_eq!(completion.task_id, task_id);
    let expected = if confirmed {
        BgTaskStatus::Killed
    } else {
        BgTaskStatus::FateUnknown
    };
    assert_eq!(killed.info.status, expected);
    assert_eq!(status.info.status, expected);
    assert_eq!(completion.status, expected);
    assert_eq!(
        (killed.exit_code, status.exit_code, completion.exit_code),
        (None, None, None)
    );
    for (reason, text) in [
        (
            killed.info.status_reason.as_deref(),
            killed.output_preview.as_str(),
        ),
        (
            status.info.status_reason.as_deref(),
            status.output_preview.as_str(),
        ),
        (
            completion.status_reason.as_deref(),
            completion.output_preview.as_str(),
        ),
    ] {
        let reason = reason.unwrap();
        if confirmed {
            assert_eq!(reason, "remote cancel");
            let heading = format!("command never started on ck-motor (job {job_id})");
            assert!(text.lines().any(|line| line == heading), "{text:?}");
            for warning in [
                "remote outcome unknown",
                "did not confirm that the job stopped",
                "queue and run time limits",
                "queue_wait_exceeded",
            ] {
                assert!(!text.contains(warning), "{text:?}");
            }
        } else {
            assert!(reason.starts_with("remote outcome unknown"), "{reason}");
            assert!(
                reason.contains("did not confirm that the job stopped"),
                "{reason}"
            );
            assert!(reason.contains("queue and run time limits"), "{reason}");
            assert!(text.contains(reason), "{text:?}");
            assert!(!text.contains("command never started"), "{text:?}");
        }
    }

    let remote = read_task(&task.paths.json).unwrap().remote.unwrap();
    assert!(!remote.accepted);
    assert!(remote.started.is_none());
    if confirmed {
        let terminal = remote.terminal.unwrap();
        assert_eq!(terminal.job_id, job_id);
        assert_eq!(terminal.outcome, Outcome::Cancelled);
        assert_eq!(terminal.ran, Some(Ran::None));
        assert_eq!(
            terminal.refusal_detail(),
            Some("cancelled before the Run was sent")
        );
    } else {
        assert!(remote.terminal.is_none());
    }
    assert_eq!(exec_runs(&daemon).len(), 1, "never resubmit the command");
    let requests = cancel_requests(&daemon);
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["params"]["job_id"], UPLOAD_CANCEL_JOB_ID);
    assert!(daemon
        .log
        .lock()
        .unwrap()
        .iter()
        .any(|(_, body)| body["method"] == "exec.attach"));
}

#[test]
fn a_build_that_somebody_else_cancelled_says_so() {
    const WHO: &str = "ended with `ck motor cancel --any` on this computer";
    for (detail, reason) in [
        (Some(WHO), format!("remote cancel: {WHO}")),
        (None, "remote cancel".to_owned()),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (registry, task_id, _) =
            persist_accepted_with_snapshot(dir.path(), dir.path().join("unused"), "printf unused");
        let task = registry.task(&task_id).unwrap();
        let mut record = TerminalRecord::new(id(), Outcome::Cancelled, 0, 0, 0).with_ran(Ran::None);
        if let Some(detail) = detail {
            record = record.with_refusal_detail(detail);
        }
        {
            let mut state = task.state.lock().unwrap();
            state.metadata.remote.as_mut().unwrap().terminal = Some(record.clone());
        }
        registry.remote_terminal(&task, exec::grade(&record), None);
        let done = registry.observed_status(&task_id, "session", 8192).unwrap();
        assert_eq!(done.info.status, BgTaskStatus::Killed);
        assert_eq!(done.info.status_reason, Some(reason));
    }
}

#[tokio::test]
async fn remote_cancel_during_upload_reports_killed_not_transfer_interrupted() {
    let daemon = crate::exec_remote::wire_fixture::daemon_with_capabilities(
        Script::CancelTerminal {
            terminal: || {
                TerminalRecord::new(
                    id(),
                    Outcome::RefusedBeforeStart {
                        reason: RefusalReason::TransferInterrupted,
                    },
                    0,
                    0,
                    0,
                )
                .with_ran(Ran::None)
                .with_refusal_detail("bundle upload stream ended before completion")
            },
            stderr: "",
        },
        &["exec-remote/v1", exec::types::PROGRESS_CAPABILITY],
        1,
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let registry = registry();
    let mut launch = launch(daemon.connection.clone());
    launch.explicit_runon = true;
    let task_id = start_with_launch(&registry, dir.path(), launch, HardKill::Default);
    let task = registry.task(&task_id).unwrap();
    wait_for_accepted_queue(&task).await;

    let stopping = registry.clone();
    let stopped_id = task_id.clone();
    let done = tokio::task::spawn_blocking(move || stopping.kill(&stopped_id, "session"))
        .await
        .unwrap()
        .unwrap();
    let requests = cancel_requests(&daemon);
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["params"]["job_id"], id().to_string());
    assert_eq!(done.info.status, BgTaskStatus::Killed, "{done:?}");
    assert_eq!(done.exit_code, None);
    assert_eq!(done.info.status_reason.as_deref(), Some("remote cancel"));
    assert!(done.remote_refusal.is_none(), "{done:?}");
    assert!(done
        .output_preview
        .contains("command never started on ck-motor"));
    assert!(!done.output_preview.contains("transfer_interrupted"));
    assert!(!done.output_preview.contains("retry on the same platform"));
    remote_worker_exited(&task_id).await;

    let mut saved = read_task(&task.paths.json).unwrap();
    assert_eq!(saved.status, BgTaskStatus::Killed);
    // The disk fallback can see the proof before finalization saves the status.
    saved.status = BgTaskStatus::Running;
    terminal_metadata_from_proof(&mut saved).unwrap();
    assert_eq!(saved.status, BgTaskStatus::Killed);
}

#[tokio::test]
async fn remote_upload_interruption_without_cancel_still_reports_refusal() {
    let daemon = daemon(
        Script::GatedPreStartRefusal {
            reason: "transfer_interrupted",
            detail: Some("bundle upload stream ended before completion"),
        },
        "exec-remote/v1",
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let registry = registry();
    let mut launch = launch(daemon.connection.clone());
    launch.explicit_runon = true;
    let task_id = start_with_launch(&registry, dir.path(), launch, HardKill::Default);
    daemon.acceptance_gate.notify_one();
    let done = terminal(&registry, &task_id).await;
    assert_eq!(done.info.status, BgTaskStatus::Failed);
    let refusal = done.remote_refusal.unwrap();
    assert!(refusal.message.contains("transfer_interrupted"));
    assert!(refusal.message.contains("retry on the same platform"));
    assert!(cancel_requests(&daemon).is_empty());
}

#[tokio::test]
async fn remote_cancel_accepted_job_confirmed_within_bound_keeps_killed_outcome() {
    let daemon = daemon(Script::Cancel, "exec-remote/v1").await;
    let dir = tempfile::tempdir().unwrap();
    let clock = PausedReattachClock::new(dir.path());
    let registry = registry();
    let task_id = start(&registry, dir.path(), daemon.connection.clone());
    let task = registry.task(&task_id).unwrap();
    wait_for_accepted_queue(&task).await;

    let (done, _) = timed_kill(&registry, &task_id, None).await;
    clock.advance(CANCEL_WAIT);
    assert_eq!(done.unwrap().info.status, BgTaskStatus::Killed);
    let saved = read_task(&task.paths.json).unwrap();
    assert_eq!(saved.status, BgTaskStatus::Killed);
    let remote = saved.remote.unwrap();
    assert!(matches!(
        exec::grade(&remote.terminal.unwrap()),
        Verdict::Cancelled | Verdict::CancelKilled
    ));
    assert!(!remote.cancel_pending);
}

#[tokio::test]
async fn remote_cancel_accepted_stall_keeps_original_deadline_across_restart() {
    let daemon = crate::exec_remote::wire_fixture::daemon_with_clients(
        Script::AcceptedCancelStalls,
        "exec-remote/v1",
        2,
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let clock = PausedReattachClock::new(dir.path());
    let original = registry();
    let task_id = start(&original, dir.path(), daemon.connection.clone());
    let task = original.task(&task_id).unwrap();
    wait_for_accepted_queue(&task).await;
    stopped_draining_roots()
        .lock()
        .unwrap()
        .insert(dir.path().into());
    let (pending, _) = timed_kill(&original, &task_id, Some(Duration::from_millis(250))).await;
    assert!(pending.unwrap_err().contains("remote cancellation pending"));
    remote_worker_exited(&task_id).await;
    assert!(!read_task(&task.paths.json).unwrap().is_terminal());
    drop(task);
    drop(original);

    let elapsed = Duration::from_secs(90);
    clock.advance(elapsed);
    let restarted = registry();
    restarted.replay_session(dir.path(), "session").unwrap();
    daemon.wait_for_requests("exec.attach", 1).await;
    clock.advance(CANCEL_WAIT - elapsed);
    let done = tokio::time::timeout(Duration::from_millis(900), terminal(&restarted, &task_id))
        .await
        .expect("a restart must not reset the accepted job's kill deadline");
    assert_eq!(done.info.status, BgTaskStatus::FateUnknown);
    assert_eq!(done.info.status_reason.as_deref(), Some(KILL_UNCONFIRMED));
    assert_eq!(exec_runs(&daemon).len(), 1);
    daemon.completion_gate.notify_one();
    wait_for("the restarted worker must record the exit and stop", || {
        (remote_workers(&task_id).1 == 2).then_some(())
    })
    .await;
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
    assert_eq!(done.info.status, BgTaskStatus::FateUnknown);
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
    assert_eq!(done.info.status, BgTaskStatus::Completed);
    assert_eq!(done.exit_code, Some(0));
    assert_eq!(
        remote_workers(&task_id).0,
        2,
        "terminal replay must not start a worker"
    );
}

#[tokio::test]
async fn runon_draining_restart_resubmits_and_accepts() {
    let daemon = crate::exec_remote::wire_fixture::daemon_with_clients(
        Script::Draining {
            refusals: 1,
            retry_after_ms: Some(200),
        },
        "exec-remote/v1",
        2,
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let mut clock = PausedDrainingClock::new(dir.path());
    let admission_clock = PausedReattachClock::new(dir.path());
    clock.set_retry_jitter_ms(1000);
    stopped_draining_roots()
        .lock()
        .unwrap()
        .insert(dir.path().into());
    let original = registry();
    let task = start_runon_retry(&original, dir.path(), daemon.connection.clone());
    clock.expect_event(DrainingClockEvent::Stopped).await;
    let first = clock.now();
    let saved = read_task(&original.task(&task).unwrap().paths.json).unwrap();
    let old_deadline = saved
        .remote
        .as_ref()
        .unwrap()
        .admission_deadline_ms
        .unwrap();
    assert_eq!(
        saved.remote.unwrap().retry.unwrap().next_retry_at_ms,
        Some(first + 6000)
    );
    // Replaying must keep the sampled deadline, not choose jitter again.
    clock.set_retry_jitter_ms(0);
    let restarted = registry();
    restarted.replay_session(dir.path(), "session").unwrap();
    clock.expect_sleep(first, first + 1000).await;
    clock.advance(5999);
    clock.expect_sleep(first + 5999, first + 6000).await;
    assert_eq!(
        exec_runs(&daemon).len(),
        1,
        "persisted jitter must survive restart"
    );
    let now = source_cancel::runner_wall_now_ms(Some(dir.path()));
    admission_clock.advance(Duration::from_millis(old_deadline - now + 1));
    clock.advance(1);
    let done = terminal(&restarted, &task).await;
    assert_eq!(done.exit_code, Some(0), "{done:?}");
    let requests = exec_runs(&daemon);
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0], requests[1]);
    let saved = read_task(&restarted.task(&task).unwrap().paths.json).unwrap();
    let deadline = saved.remote.unwrap().admission_deadline_ms.unwrap();
    assert!(deadline > source_cancel::runner_wall_now_ms(Some(dir.path())));
}
