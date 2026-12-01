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

async fn assert_unacknowledged_platform_cancel(
    record: Option<fn() -> TerminalRecord>,
    expected: BgTaskStatus,
    restored: bool,
) {
    let daemon = crate::exec_remote::wire_fixture::daemon_with_capabilities(
        Script::WindowsCancelTerminal(record),
        &["exec-remote/v1", "exec-remote-windows/v1"],
        1,
    )
    .await;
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
        let mut launch = launch(daemon.connection.clone());
        launch.explicit_runon = true;
        launch.requested_platform = Some(Platform::Windows);
        start_with_launch(
            &registry,
            dir.path(),
            launch,
            crate::bash_background::HardKill::After(Duration::from_secs(30)),
        )
    };

    let done = terminal(&registry, &task_id).await;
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
async fn runon_windows_cancel_without_terminal_stays_unknown() {
    assert_unacknowledged_platform_cancel(None, BgTaskStatus::FateUnknown, false).await;
}
