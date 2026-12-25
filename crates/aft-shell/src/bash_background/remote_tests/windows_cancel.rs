use super::*;

const UNKNOWN: &str = "remote outcome unknown: Windows platform was not acknowledged; cancel requested; result not trusted";
const NEVER_STARTED: &str = "command never started on ck-motor";

fn cancelled() -> TerminalRecord {
    TerminalRecord::new(id(), Outcome::Cancelled, 0, 0, 0).with_ran(Ran::None)
}

fn refused() -> TerminalRecord {
    TerminalRecord::new(
        id(),
        Outcome::RefusedBeforeStart {
            reason: RefusalReason::RunnerDraining,
        },
        0,
        0,
        0,
    )
    .with_ran(Ran::None)
}

fn windows_exit() -> TerminalRecord {
    TerminalRecord::new(id(), Outcome::WindowsExit { code: 0 }, 1, 0, 0)
}

fn other_windows_exit() -> TerminalRecord {
    let mut record = windows_exit();
    record.job_id = Uuid::from_u128(2);
    assert_ne!(record.job_id, id());
    record
}

async fn windows_cancel_daemon(script: Script) -> crate::exec_remote::wire_fixture::Daemon {
    crate::exec_remote::wire_fixture::daemon_with_capabilities(
        script,
        &["exec-remote/v1", "exec-remote-windows/v1"],
        1,
    )
    .await
}

fn start_windows(registry: &BgTaskRegistry, dir: &Path, connection: PathBuf) -> String {
    let mut launch = launch(connection);
    launch.explicit_runon = true;
    launch.requested_platform = Some(Platform::Windows);
    start_with_launch(
        registry,
        dir,
        launch,
        crate::bash_background::HardKill::After(Duration::from_secs(30)),
    )
}

fn persist_windows_reattach(
    root: &Path,
    connection: PathBuf,
    configure: impl FnOnce(&mut RemoteTask),
) -> (String, TaskPaths) {
    let (original, task_id, paths) = persist_accepted_with_snapshot(root, connection, "make dist");
    let mut saved = read_task(&paths.json).unwrap();
    let remote = saved.remote.as_mut().unwrap();
    remote.explicit_runon = true;
    remote.requested_platform = Some(Platform::Windows);
    configure(remote);
    write_task(&paths.json, &saved).unwrap();
    original.dual_write_task(&paths, &saved);
    (task_id, paths)
}

async fn assert_windows_reattach(
    terminal_record: fn(&mut TerminalRecord),
    status: BgTaskStatus,
    exit_code: Option<i64>,
) {
    let daemon = crate::exec_remote::wire_fixture::daemon_with_capabilities(
        Script::ReturnVectorAttach {
            vector: "three-chunks-short-last",
            terminal: terminal_record,
        },
        &[
            "exec-remote/v1",
            "exec-remote-windows/v1",
            "exec-remote-return/v2",
        ],
        1,
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let (task_id, paths) = persist_windows_reattach(&root, daemon.connection.clone(), |remote| {
        // The job ID and start cursor survived the restart, but acceptance did not.
        remote.accepted = false;
        remote.last_seq = Some(0);
        remote.return_paths = vec!["dist/app.bin".into()];
    });

    let restarted = registry();
    restarted.replay_session(&root, "session").unwrap();
    let done = terminal(&restarted, &task_id).await;
    let log = daemon.log().lock().unwrap();
    let attaches: Vec<_> = log
        .iter()
        .filter(|(_, body)| body["method"] == "exec.attach")
        .map(|(_, body)| &body["params"])
        .collect();
    assert_eq!(attaches.len(), 1);
    assert_eq!(attaches[0]["job_id"], id().to_string());
    assert_eq!(attaches[0]["from_seq"], 1);
    assert!(!log
        .iter()
        .any(|(_, body)| body["method"] == "exec.run" || body["method"] == "exec.cancel"));
    assert_eq!(fs::read(root.join("dist/app.bin")).unwrap(), b"0123456789");
    let remote = read_task(&paths.json).unwrap().remote.unwrap();
    assert!(!remote.accepted);
    assert_eq!(remote.accepted_platform, None);
    assert_eq!(done.info.status, status, "{done:?}");
    assert_eq!(done.exit_code, exit_code, "{done:?}");
    assert_eq!(
        done.output_preview.contains("result not trusted"),
        status == BgTaskStatus::FateUnknown,
        "{done:?}"
    );
}

#[tokio::test]
async fn runon_windows_reattach_zero_exit_without_acceptance() {
    assert_windows_reattach(
        |record| record.outcome = Outcome::WindowsExit { code: 0 },
        BgTaskStatus::Completed,
        Some(0),
    )
    .await;
}

#[tokio::test]
async fn runon_windows_reattach_nonzero_exit_without_acceptance() {
    assert_windows_reattach(
        |record| record.outcome = Outcome::WindowsExit { code: 0xc0000005 },
        BgTaskStatus::Failed,
        Some(3_221_225_477),
    )
    .await;
}

#[tokio::test]
async fn runon_windows_reattach_cancelled_job_without_acceptance_is_stopped() {
    assert_windows_reattach(
        |record| {
            record.outcome = Outcome::WindowsExit { code: 0xc000013a };
            record.killed = Some(crate::exec_remote::types::Killed::Cancel);
            record.ran = Some(Ran::Remote);
        },
        BgTaskStatus::Killed,
        None,
    )
    .await;
}

#[tokio::test]
async fn runon_windows_reattach_generic_exit_without_acceptance_stays_unknown() {
    assert_windows_reattach(|_| {}, BgTaskStatus::FateUnknown, None).await;
}

#[tokio::test]
async fn runon_windows_reattach_no_run_contradicts_windows_exit() {
    assert_windows_reattach(
        |record| {
            record.outcome = Outcome::WindowsExit { code: 0 };
            record.ran = Some(Ran::None);
        },
        BgTaskStatus::FateUnknown,
        None,
    )
    .await;
}

async fn assert_windows_exit_after_unacknowledged_acceptance(platform: Option<Platform>) {
    let daemon = windows_cancel_daemon(Script::WindowsCancelTerminal(Some(windows_exit))).await;
    let dir = tempfile::tempdir().unwrap();
    let (task_id, _) = persist_windows_reattach(dir.path(), daemon.connection.clone(), |remote| {
        remote.accepted = true;
        remote.accepted_platform = platform;
    });
    let restarted = registry();
    restarted.replay_session(dir.path(), "session").unwrap();
    let done = terminal(&restarted, &task_id).await;
    assert_eq!(done.info.status, BgTaskStatus::FateUnknown, "{done:?}");
    assert_eq!(done.exit_code, None, "{done:?}");
    assert!(done.output_preview.contains(UNKNOWN), "{done:?}");
    let log = daemon.log().lock().unwrap();
    let methods: Vec<_> = log
        .iter()
        .filter_map(|(_, body)| body["method"].as_str())
        .filter(|method| matches!(*method, "exec.cancel" | "exec.attach" | "exec.run"))
        .collect();
    assert_eq!(methods, ["exec.cancel", "exec.attach"]);
}

// Rehydrate without starting the worker so the stream and proof checks can be
// exercised separately from the worker's cancellation for platform mismatches.
async fn read_reattached_windows_exit(
    record: fn() -> TerminalRecord,
    configure: impl FnOnce(&mut RemoteTask),
) -> (
    Arc<BgTask>,
    exec::RemoteStream,
    Result<StreamProgress, exec::Error>,
) {
    let daemon = windows_cancel_daemon(Script::WindowsCancelTerminal(Some(record))).await;
    let dir = tempfile::tempdir().unwrap();
    let (task_id, paths) =
        persist_windows_reattach(dir.path(), daemon.connection.clone(), configure);
    let saved = read_task(&paths.json).unwrap();
    let point = saved.remote.as_ref().unwrap().point().unwrap();
    let restarted = registry();
    restarted
        .insert_rehydrated_task(saved, paths, false)
        .unwrap();
    let task = restarted.task(&task_id).unwrap();
    let mut sink = TaskSink::new(&restarted, task.clone()).unwrap();
    let identity = subc_protocol::BindIdentity::new("runner", "session");
    let client = ExecRemoteClient::connect(&daemon.connection, identity)
        .await
        .unwrap();
    // The test runner replays the terminal only after acknowledging cancellation.
    client.cancel_job(point.job_id).await.unwrap();
    let mut stream = client.attach(point).await.unwrap();
    let result = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match stream.next(&mut sink).await {
                Ok(StreamProgress::Record) => {}
                result => break result,
            }
        }
    })
    .await
    .expect("the attached runner must replay the terminal");
    (task, stream, result)
}

#[tokio::test]
async fn runon_windows_reattach_refuses_non_windows_platform() {
    assert_windows_exit_after_unacknowledged_acceptance(Some(Platform::Linux)).await;

    let (task, stream, result) = read_reattached_windows_exit(windows_exit, |remote| {
        // A partial record isolates platform evidence from the acceptance flag.
        remote.accepted = false;
        remote.accepted_platform = Some(Platform::Linux);
    })
    .await;
    let verdict = exec::grade(&windows_exit());
    assert_eq!(result.unwrap(), StreamProgress::Complete(verdict.clone()));
    assert!(
        !terminal_proof::windows_exit(&task, &stream, &verdict),
        "WindowsExit must not override a saved non-Windows platform"
    );
}

#[tokio::test]
async fn runon_windows_reattach_refuses_acceptance_without_platform() {
    assert_windows_exit_after_unacknowledged_acceptance(None).await;

    let (task, stream, result) = read_reattached_windows_exit(windows_exit, |remote| {
        remote.accepted = true;
        remote.accepted_platform = None;
    })
    .await;
    let verdict = exec::grade(&windows_exit());
    assert_eq!(result.unwrap(), StreamProgress::Complete(verdict.clone()));
    assert!(
        !terminal_proof::windows_exit(&task, &stream, &verdict),
        "WindowsExit must not override saved acceptance without a platform"
    );
}

#[tokio::test]
async fn runon_windows_reattach_refuses_wrong_job() {
    let (task, stream, result) = read_reattached_windows_exit(other_windows_exit, |remote| {
        remote.accepted = false;
        // The stream rejects this frame before saving it. Seed the conflicting
        // record to test that the proof check also checks the saved job ID.
        remote.terminal = Some(other_windows_exit());
    })
    .await;
    let error = result.unwrap_err();
    assert!(
        error.to_string().contains("record belongs to another job"),
        "{error}"
    );
    let verdict = exec::grade(&other_windows_exit());
    assert!(
        !terminal_proof::windows_exit(&task, &stream, &verdict),
        "a saved WindowsExit must belong to the job being attached"
    );
}

async fn assert_unacknowledged_platform_cancel(
    record: Option<fn() -> TerminalRecord>,
    expected: BgTaskStatus,
    restored: bool,
) {
    let daemon = windows_cancel_daemon(Script::WindowsCancelTerminal(record)).await;
    let dir = tempfile::tempdir().unwrap();
    let registry = registry();
    let task_id = if restored {
        let (original, task_id, paths) =
            persist_accepted_with_snapshot(dir.path(), daemon.connection.clone(), "true");
        let mut saved = read_task(&paths.json).unwrap();
        let remote = saved.remote.as_mut().unwrap();
        remote.explicit_runon = true;
        remote.requested_platform = Some(Platform::Windows);
        write_task(&paths.json, &saved).unwrap();
        original.dual_write_task(&paths, &saved);
        drop(original);
        registry.replay_session(dir.path(), "session").unwrap();
        task_id
    } else {
        start_windows(&registry, dir.path(), daemon.connection.clone())
    };

    let done = if record.is_none() {
        wait_for("cancel receipt must lead to an attach", || {
            daemon
                .log()
                .lock()
                .unwrap()
                .iter()
                .any(|(_, body)| body["method"] == "exec.attach")
                .then_some(())
        })
        .await;
        // Allow scheduling slack beyond the five-second proof window.
        tokio::time::timeout(Duration::from_secs(7), terminal(&registry, &task_id))
            .await
            .expect("a cancel receipt with stalled streams must not extend the proof deadline")
    } else {
        terminal(&registry, &task_id).await
    };
    assert_eq!(done.info.status, expected, "{done:?}");
    assert_eq!(done.exit_code, None, "{done:?}");
    if expected == BgTaskStatus::FateUnknown {
        assert!(done.output_preview.contains(UNKNOWN), "{done:?}");
        assert!(!done.output_preview.contains(NEVER_STARTED), "{done:?}");
    } else {
        assert!(done.output_preview.contains(NEVER_STARTED), "{done:?}");
        assert!(!done.output_preview.contains("outcome unknown"), "{done:?}");
    }
    let log = daemon.log().lock().unwrap();
    let cancel = log
        .iter()
        .position(|(_, body)| body["method"] == "exec.cancel")
        .expect("the job must be cancelled before asking for terminal proof");
    let attach = log
        .iter()
        .position(|(_, body)| body["method"] == "exec.attach")
        .expect("the original run stream does not send terminal proof");
    assert!(cancel < attach);
    assert_eq!(log[cancel].1["params"]["job_id"], id().to_string());
    assert_eq!(
        log.iter()
            .filter(|(_, body)| body["method"] == "exec.run")
            .count(),
        usize::from(!restored),
        "do not resubmit the job automatically"
    );
}

#[tokio::test]
async fn runon_windows_kill_while_queued_confirms_no_start() {
    let daemon = crate::exec_remote::wire_fixture::daemon_with_capabilities(
        Script::PlacementWait { job_id: true },
        &[
            "exec-remote/v1",
            "exec-remote-windows/v1",
            exec::types::PROGRESS_CAPABILITY,
        ],
        1,
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let registry = registry();
    let task_id = start_windows(&registry, dir.path(), daemon.connection.clone());
    let task = registry.task(&task_id).unwrap();
    wait_for("queued job id must be available to kill", || {
        let state = task.state.lock().unwrap();
        let remote = state.metadata.remote.as_ref().unwrap();
        (remote.job_id == Some(id()) && !remote.accepted).then_some(())
    })
    .await;

    let killing = registry.clone();
    let killed_id = task_id.clone();
    let done = tokio::task::spawn_blocking(move || killing.kill(&killed_id, "session").unwrap())
        .await
        .unwrap();
    assert_eq!(done.info.status, BgTaskStatus::Killed, "{done:?}");
    assert!(done.output_preview.contains(NEVER_STARTED), "{done:?}");
    assert!(!done.output_preview.contains("outcome unknown"), "{done:?}");
    assert_eq!(exec_cancels(&daemon)[0]["job_id"], id().to_string());
    daemon.wait_for_requests("exec.attach", 1).await;

    let remote = read_task(&task.paths.json).unwrap().remote.unwrap();
    assert!(!remote.accepted);
    assert_eq!(remote.accepted_platform, None);
    assert_eq!(remote.terminal.unwrap().ran, Some(Ran::None));
}

#[tokio::test]
async fn runon_windows_cancelled_before_start() {
    assert_unacknowledged_platform_cancel(Some(cancelled), BgTaskStatus::Killed, false).await;
}

#[tokio::test]
async fn runon_windows_refused_before_start() {
    assert_unacknowledged_platform_cancel(Some(refused), BgTaskStatus::Failed, false).await;
}

#[tokio::test]
async fn runon_windows_cancelled_before_start_after_restore() {
    assert_unacknowledged_platform_cancel(Some(cancelled), BgTaskStatus::Killed, true).await;
}

#[tokio::test]
async fn runon_windows_cancel_without_no_start_proof_stays_unknown() {
    let remote: fn() -> TerminalRecord =
        || TerminalRecord::new(id(), Outcome::Cancelled, 0, 0, 0).with_ran(Ran::Remote);
    let missing: fn() -> TerminalRecord = || TerminalRecord::new(id(), Outcome::Cancelled, 0, 0, 0);
    for record in [remote, missing] {
        assert_unacknowledged_platform_cancel(Some(record), BgTaskStatus::FateUnknown, false).await;
    }
}

#[tokio::test]
async fn runon_windows_process_outcome_contradicts_no_start() {
    let records: [fn() -> TerminalRecord; 3] = [
        || TerminalRecord::new(id(), Outcome::Exit { code: 0 }, 0, 0, 0).with_ran(Ran::None),
        || TerminalRecord::new(id(), Outcome::WindowsExit { code: 0 }, 0, 0, 0).with_ran(Ran::None),
        || TerminalRecord::new(id(), Outcome::Signal { signal: 15 }, 0, 0, 0).with_ran(Ran::None),
    ];
    for record in records {
        assert_unacknowledged_platform_cancel(Some(record), BgTaskStatus::FateUnknown, false).await;
    }
}

#[tokio::test]
async fn runon_windows_unknown_outcome_does_not_prove_no_start() {
    assert_unacknowledged_platform_cancel(
        Some(|| TerminalRecord::new(id(), Outcome::OutcomeUnknown, 0, 0, 0).with_ran(Ran::None)),
        BgTaskStatus::FateUnknown,
        false,
    )
    .await;
}

#[tokio::test]
async fn runon_windows_expired_history_does_not_prove_no_start() {
    assert_unacknowledged_platform_cancel(
        Some(|| TerminalRecord::new(id(), Outcome::HistoryExpired, 0, 0, 0).with_ran(Ran::None)),
        BgTaskStatus::FateUnknown,
        false,
    )
    .await;
}

#[tokio::test]
async fn runon_windows_unrecognized_outcome_does_not_prove_no_start() {
    assert_unacknowledged_platform_cancel(
        Some(|| {
            TerminalRecord::new(
                id(),
                Outcome::Unknown {
                    kind: "future_exit".into(),
                },
                0,
                0,
                0,
            )
            .with_ran(Ran::None)
        }),
        BgTaskStatus::FateUnknown,
        false,
    )
    .await;
}

#[tokio::test]
async fn runon_windows_process_kill_contradicts_no_start() {
    assert_unacknowledged_platform_cancel(
        Some(|| cancelled().with_killed(Killed::Cancel)),
        BgTaskStatus::FateUnknown,
        false,
    )
    .await;
}

#[tokio::test]
async fn runon_windows_last_sequence_contradicts_no_start() {
    assert_unacknowledged_platform_cancel(
        Some(|| {
            let mut record = cancelled();
            record.last_seq = Some(3);
            record
        }),
        BgTaskStatus::FateUnknown,
        false,
    )
    .await;
}

#[tokio::test]
async fn runon_windows_cancel_without_terminal_stays_unknown() {
    assert_unacknowledged_platform_cancel(None, BgTaskStatus::FateUnknown, false).await;
}

#[tokio::test]
async fn runon_windows_original_terminal_does_not_drop_unsent_cancel() {
    let daemon = windows_daemon(Some(0), false).await;
    let dir = tempfile::tempdir().unwrap();
    let registry = registry();
    source_cancel::platform_cancel_early_terminals()
        .lock()
        .unwrap()
        .insert(dir.path().into());
    let task_id = start_windows(&registry, dir.path(), daemon.connection.clone());
    let done = tokio::time::timeout(Duration::from_secs(3), terminal(&registry, &task_id))
        .await
        .expect("the ready original terminal must settle the task without waiting for cancel");
    assert_eq!(done.info.status, BgTaskStatus::FateUnknown, "{done:?}");
    assert!(done.output_preview.contains(UNKNOWN), "{done:?}");
    remote_worker_exited(&task_id).await;
    let cancels = exec_cancels(&daemon);
    assert_eq!(
        cancels.len(),
        1,
        "the early terminal must not drop exec.cancel"
    );
    assert_eq!(cancels[0]["job_id"], id().to_string());
}

#[tokio::test]
async fn runon_windows_record_cancel_matching_ack_clears_debt() {
    let daemon = windows_unknown_runner(1).await;
    let dir = tempfile::tempdir().unwrap();
    let held = HeldRecordCancel::start(dir.path(), daemon.connection.clone()).await;
    let (_registry, paths) = held.release();
    daemon.wait_for_requests("exec.cancel", 1).await;
    remote_worker_exited(&paths.task_id).await;
    assert_record_cancel(&paths, false);
    assert_eq!(
        exec_cancels(&daemon),
        vec![serde_json::json!({"job_id":id()})]
    );
}

#[tokio::test]
async fn runon_windows_record_cancel_wrong_ack_keeps_debt_through_retry() {
    let daemon = crate::exec_remote::wire_fixture::daemon_with_capabilities(
        Script::WindowsCancelRetryAcks,
        &["exec-remote/v1", "exec-remote-windows/v1"],
        3,
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let held = HeldRecordCancel::start(dir.path(), daemon.connection.clone()).await;
    let (_registry, paths) = held.release();
    // Both the original attempt and first retry get the wrong job ID. Hold
    // the matching receipt until the saved debt has been checked.
    daemon.wait_for_requests("exec.cancel", 3).await;
    assert_record_cancel(&paths, true);
    daemon.completion_gate().notify_one();
    remote_worker_exited(&paths.task_id).await;
    assert_record_cancel(&paths, false);
    assert_eq!(
        exec_cancels(&daemon),
        vec![serde_json::json!({"job_id":id()}); 3]
    );
}

#[tokio::test]
async fn runon_windows_record_cancel_survives_restart_through_project_replay() {
    let daemon = windows_unknown_runner(2).await;
    let dir = tempfile::tempdir().unwrap();
    let held = HeldRecordCancel::start(dir.path(), daemon.connection.clone()).await;
    held.registry.detach();
    let (_original, paths) = held.stop_worker(dir.path()).await;
    assert!(exec_cancels(&daemon).is_empty());
    assert_record_cancel(&paths, true);

    let replayed = registry();
    replayed.replay_session(dir.path(), "session").unwrap();
    daemon.wait_for_requests("exec.cancel", 1).await;
    wait_for("replay must settle the record's debt", || {
        (!read_task(&paths.json).ok()?.remote?.cancel_pending).then_some(())
    })
    .await;
    assert_record_cancel(&paths, false);
    assert_eq!(
        exec_cancels(&daemon),
        vec![serde_json::json!({"job_id":id()})]
    );
    assert_eq!(
        exec_runs(&daemon).len(),
        1,
        "replay must not submit another run"
    );
}

#[tokio::test]
async fn runon_windows_record_cancel_stop_proof_clears_debt_after_reply() {
    let daemon = windows_unknown_runner(2).await;
    let dir = tempfile::tempdir().unwrap();
    let held = HeldRecordCancel::start(dir.path(), daemon.connection.clone()).await;
    let (registry, paths) = held.stop_worker(dir.path()).await;
    let db = Arc::new(crate::db::DbMutex::new(
        crate::db::open(&dir.path().join("aft.db")).unwrap(),
    ));
    registry.set_harness(crate::harness::Harness::Runner);
    registry.set_db_pool(db.clone());
    let stopping = registry.clone();
    let task_id = paths.task_id.clone();

    let guard = db.lock().unwrap();
    let reply = tokio::time::timeout(
        Duration::from_secs(3),
        tokio::task::spawn_blocking(move || stopping.kill(&task_id, "session")),
    )
    .await;
    drop(guard);
    let reply = reply
        .expect("stop reply must not wait on aft.db")
        .unwrap()
        .unwrap();
    assert_eq!(reply.info.status, BgTaskStatus::FateUnknown);
    assert_eq!(
        reply.remote_cancel.as_deref(),
        Some("runner confirmed cancellation")
    );
    wait_for("the stop's terminal proof must settle record debt", || {
        (!read_task(&paths.json).ok()?.remote?.cancel_pending).then_some(())
    })
    .await;
    assert_record_cancel(&paths, false);
    assert_eq!(
        registry
            .drain_completions_for_session(Some("session"))
            .len(),
        1
    );
}

async fn windows_unknown_runner(clients: usize) -> crate::exec_remote::wire_fixture::Daemon {
    crate::exec_remote::wire_fixture::daemon_with_capabilities(
        Script::Windows {
            code: None,
            acknowledge: false,
        },
        &["exec-remote/v1", "exec-remote-windows/v1"],
        clients,
    )
    .await
}

struct HeldRecordCancel {
    registry: BgTaskRegistry,
    paths: TaskPaths,
    before_write: HeldDrainingGate,
    before_drain: HeldDrainingGate,
}

impl HeldRecordCancel {
    async fn start(root: &Path, connection: PathBuf) -> Self {
        let registry = registry();
        let mut before_write = HeldDrainingGate::arm(root, DrainingGate::PlatformCancelBeforeWrite);
        let mut before_drain = HeldDrainingGate::arm(root, DrainingGate::PlatformCancelBeforeDrain);
        source_cancel::platform_cancel_early_terminals()
            .lock()
            .unwrap()
            .insert(root.into());
        let task_id = start_windows(&registry, root, connection);
        let paths = registry.task(&task_id).unwrap().paths.clone();
        before_drain.reached().await;
        before_write.reached().await;
        assert_record_cancel(&paths, true);
        Self {
            registry,
            paths,
            before_write,
            before_drain,
        }
    }

    fn release(self) -> (BgTaskRegistry, TaskPaths) {
        self.before_write.release();
        self.before_drain.release();
        (self.registry, self.paths)
    }

    async fn stop_worker(self, root: &Path) -> (BgTaskRegistry, TaskPaths) {
        stopped_draining_roots().lock().unwrap().insert(root.into());
        self.before_drain.release();
        remote_worker_exited(&self.paths.task_id).await;
        (self.registry, self.paths)
    }
}

fn assert_record_cancel(paths: &TaskPaths, owed: bool) {
    let saved = read_task(&paths.json).unwrap();
    assert_eq!(saved.status, BgTaskStatus::FateUnknown);
    let remote = saved.remote.unwrap();
    assert_eq!(remote.job_id, Some(id()));
    assert_eq!(remote.cancel_pending, owed, "record-only cancel debt");
    assert!(
        !owed_cancel_marker(paths).unwrap().exists(),
        "platform mismatch must not write an owed marker"
    );
}

#[tokio::test]
async fn runon_windows_original_proof_does_not_wait_for_cancel_reply() {
    let daemon = windows_cancel_daemon(Script::WindowsCancelOriginal { start_seq: None }).await;
    let dir = tempfile::tempdir().unwrap();
    let registry = registry();
    let task_id = start_windows(&registry, dir.path(), daemon.connection.clone());
    let done = tokio::time::timeout(Duration::from_secs(3), terminal(&registry, &task_id))
        .await
        .expect("the original stream supplies proof while the cancel reply is held open");
    assert_eq!(done.info.status, BgTaskStatus::Killed, "{done:?}");
    assert!(done.output_preview.contains(NEVER_STARTED), "{done:?}");
}

#[tokio::test]
async fn runon_windows_start_evidence_keeps_contradictory_terminal_unknown() {
    for seq in [0, 1] {
        let daemon = windows_cancel_daemon(Script::WindowsCancelOriginal {
            start_seq: Some(seq),
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let registry = registry();
        let task_id = start_windows(&registry, dir.path(), daemon.connection.clone());
        let done = terminal(&registry, &task_id).await;
        assert_eq!(done.info.status, BgTaskStatus::FateUnknown, "{done:?}");
        assert!(done.output_preview.contains(UNKNOWN), "{done:?}");
        assert!(!done.output_preview.contains(NEVER_STARTED), "{done:?}");
    }
}

#[tokio::test]
async fn runon_windows_ready_original_start_vetoes_attach_no_start() {
    for start_seq in [0, 1] {
        let daemon = windows_cancel_daemon(Script::WindowsCancelCompeting { start_seq }).await;
        let dir = tempfile::tempdir().unwrap();
        let registry = registry();
        source_cancel::platform_proof_test_barriers()
            .lock()
            .unwrap()
            .insert(dir.path().into());
        let task_id = start_windows(&registry, dir.path(), daemon.connection.clone());
        let done = terminal(&registry, &task_id).await;
        assert!(
            !source_cancel::platform_proof_test_barriers()
                .lock()
                .unwrap()
                .contains(dir.path()),
            "the attached terminal must be read while the original start waits unread"
        );
        assert_eq!(done.info.status, BgTaskStatus::FateUnknown, "{done:?}");
        assert!(done.output_preview.contains(UNKNOWN), "{done:?}");
        assert!(!done.output_preview.contains(NEVER_STARTED), "{done:?}");
    }
}

async fn assert_owner_pause_settles_with_proof(
    record: fn() -> TerminalRecord,
    scope_stops_first: bool,
) {
    let daemon = windows_cancel_daemon(Script::WindowsCancelGatedAttach(record)).await;
    let dir = tempfile::tempdir().unwrap();
    let original = registry();
    let scope = owner_scope("windows-no-start");
    let task_id = crate::bash_background::registry::with_scope_spawn(Some(scope.clone()), || {
        start_windows(&original, dir.path(), daemon.connection.clone())
    });
    daemon.wait_for_requests("exec.attach", 1).await;
    let members = original.begin_scope_pause(&scope).unwrap();
    assert!(members.contains(&task_id));
    let paths = original.task(&task_id).unwrap().paths.clone();
    let marker = owed_cancel_marker(&paths).unwrap();
    assert!(marker.exists());

    let stopped = scope_stops_first.then(|| original.pause_scope(&scope, true, &members).unwrap());
    if scope_stops_first {
        assert_paused(&original, &task_id);
    }
    let before_proof = read_task(&paths.json).unwrap().remote.unwrap();
    assert!(before_proof.cancel_pending);
    assert!(before_proof.owner_pause_cancel.is_none());
    assert!(
        before_proof.terminal.is_none(),
        "the cancel receipt is not proof"
    );
    daemon.completion_gate().notify_one();

    let receipt = tokio::task::spawn_blocking({
        let original = original.clone();
        let task_id = task_id.clone();
        move || {
            original.wait_owner_pause_cancel(
                &task_id,
                "session",
                Instant::now() + Duration::from_secs(3),
            )
        }
    })
    .await
    .unwrap();
    assert_eq!(receipt.cancel, "sent");
    assert_eq!(receipt.job_id.as_deref(), Some(id().to_string().as_str()));
    remote_worker_exited(&task_id).await;
    let stopped = stopped.unwrap_or_else(|| original.pause_scope(&scope, true, &members).unwrap());
    assert_eq!(stopped.killed.len(), 1);
    assert_eq!(stopped.killed[0].task_id, task_id);
    assert_paused(&original, &task_id);

    let saved = read_task(&paths.json).unwrap();
    let saved_preview = saved.completion_preview.unwrap().output_preview;
    let remote = saved.remote.unwrap();
    assert_eq!(remote.terminal, Some(record()));
    assert_eq!(remote.owner_pause_cancel.as_deref(), Some("sent"));
    assert!(!remote.cancel_pending);
    assert!(!marker.exists());
    let completions = original.drain_completions_for_session(Some("session"));
    assert_eq!(completions.len(), 1, "{completions:?}");
    assert_eq!(completions[0].task_id, task_id);
    let queued_preview = completions[0].output_preview.clone();
    let notices = original.take_cancelled_call_notices("session");
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert!(notices[0].contains(&task_id));
    assert!(original.take_cancelled_call_notices("session").is_empty());
    original.detach();

    let replayed = registry();
    replayed.replay_session(dir.path(), "session").unwrap();
    assert_paused(&replayed, &task_id);
    let done = terminal(&replayed, &task_id).await;
    assert!(done.output_preview.contains(NEVER_STARTED), "{done:?}");
    let completions = replayed.drain_completions_for_session(Some("session"));
    assert_eq!(completions.len(), 1, "{completions:?}");
    assert_eq!(completions[0].task_id, task_id);
    for preview in [
        &completions[0].output_preview,
        &queued_preview,
        &saved_preview,
    ] {
        assert!(preview.contains(NEVER_STARTED), "{preview}");
        assert!(!preview.contains("ran remotely"), "{preview}");
    }
    assert!(replayed.take_cancelled_call_notices("session").is_empty());
    assert_eq!(exec_cancels(&daemon).len(), 1);
}

#[tokio::test]
async fn runon_windows_owner_pause_stops_locally_before_proof() {
    assert_owner_pause_settles_with_proof(cancelled, true).await;
}

#[tokio::test]
async fn runon_windows_refusal_proof_settles_owner_pause_before_stop_pass() {
    assert_owner_pause_settles_with_proof(refused, false).await;
}
