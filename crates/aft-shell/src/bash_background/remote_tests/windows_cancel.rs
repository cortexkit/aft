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
    assert_eq!(cancels[0]["params"]["job_id"], id().to_string());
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
            "both subscriptions must be ready before either is observed"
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
