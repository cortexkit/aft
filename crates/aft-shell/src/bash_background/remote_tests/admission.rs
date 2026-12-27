use super::*;
use crate::exec_remote::wire_fixture::daemon_with_capabilities;
use futures_util::FutureExt;

fn assert_remote_result_warning(detail: &str, code: i32, expected: Option<&str>) {
    let dir = tempfile::tempdir().unwrap();
    let (registry, task_id, _) =
        persist_accepted_with_snapshot(dir.path(), dir.path().join("unused"), "true");
    let task = registry.task(&task_id).unwrap();
    let mut metadata = task.state.lock().unwrap().metadata.clone();
    metadata.mark_terminal(BgTaskStatus::Completed, Some(i64::from(code)), None);
    metadata.remote.as_mut().unwrap().terminal = Some(
        TerminalRecord::new(id(), Outcome::Exit { code }, 1, 0, 0).with_refusal_detail(detail),
    );
    assert_eq!(remote_result_warning(&metadata).as_deref(), expected);
    let bodies = crate::bash_background::frames::bash_bodies(&metadata, None, None);
    assert_eq!(
        bodies.facts["outcome"],
        if code == 0 && expected.is_none() {
            "success"
        } else {
            "error"
        }
    );
}

#[test]
fn remote_result_warning_disk_full_and_incomplete() {
    assert_remote_result_warning("rule=disk_full; output_incomplete=true; extra", 0, Some("This job reached its disk limit. Some output is missing. Files may be incomplete. Do not rely on the result."));
}

#[test]
fn remote_result_warning_disk_full() {
    assert_remote_result_warning("rule=disk_full; extra", 0, Some("This job reached its disk limit. Output and files may be incomplete. Do not rely on the result."));
}

#[test]
fn remote_result_warning_incomplete_output() {
    assert_remote_result_warning(
        "rule=output_incomplete; extra",
        0,
        Some("Some job output is missing. Do not rely on the result."),
    );
}

#[test]
fn remote_result_warning_nonzero_exit() {
    assert_remote_result_warning(
        "rule=output_incomplete; extra",
        7,
        Some("Some job output is missing. Do not rely on the result."),
    );
}

#[test]
fn remote_result_warning_unrecognized_detail() {
    assert_remote_result_warning("other detail", 0, None);
}

#[test]
fn remote_result_warning_keeps_memory_advice() {
    let dir = tempfile::tempdir().unwrap();
    let (registry, task_id, _) =
        persist_accepted_with_snapshot(dir.path(), dir.path().join("unused"), "true");
    let task = registry.task(&task_id).unwrap();
    let mut metadata = task.state.lock().unwrap().metadata.clone();
    metadata.remote.as_mut().unwrap().terminal = Some(
        TerminalRecord::new(id(), Outcome::Signal { signal: 9 }, 1, 0, 0)
            .with_oom_kill(OomKill::new("job_limit"))
            .with_refusal_detail("rule=disk_full; extra"),
    );
    assert!(remote_oom_kill(&metadata).is_some());
    assert!(remote_result_warning(&metadata).is_some());
}

#[test]
fn remote_result_warning_refusal_and_cancel_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let (registry, task_id, _) =
        persist_accepted_with_snapshot(dir.path(), dir.path().join("unused"), "true");
    let task = registry.task(&task_id).unwrap();
    let mut metadata = task.state.lock().unwrap().metadata.clone();
    metadata.remote.as_mut().unwrap().terminal = Some(
        TerminalRecord::new(id(), Outcome::Cancelled, 1, 0, 0)
            .with_refusal_detail("rule=disk_full; output_incomplete=true;"),
    );
    assert_eq!(remote_result_warning(&metadata), None);
    metadata.remote.as_mut().unwrap().terminal = Some(
        TerminalRecord::new(id(), Outcome::Exit { code: 0 }, 1, 0, 0)
            .with_killed(Killed::Cancel)
            .with_refusal_detail("rule=disk_full; output_incomplete=true;"),
    );
    assert_eq!(remote_result_warning(&metadata), None);
    metadata.remote.as_mut().unwrap().terminal = Some(
        TerminalRecord::new(
            id(),
            Outcome::RefusedBeforeStart {
                reason: RefusalReason::RunnerDraining,
            },
            1,
            0,
            0,
        )
        .with_refusal_detail("rule=disk_full; output_incomplete=true;"),
    );
    assert_eq!(remote_result_warning(&metadata), None);
}

#[test]
fn remote_admission_progress_lines_are_exact_and_detail_is_plain_text() {
    use exec::types::{Progress, ProgressPhase};
    for (phase, elapsed, without, with) in [
        (ProgressPhase::Upload, 14_000,
         "The remote job is uploading its files (14s so far).",
         "The remote job is uploading its files (14s so far): <room> & **capacity**."),
        (ProgressPhase::PlacementWait, 130_000,
         "The remote job is waiting for a free build host (2m 10s so far).",
         "The remote job is waiting for a free build host (2m 10s so far): <room> & **capacity**."),
        (ProgressPhase::Connect, 3_000,
         "The remote job is connecting to its build host (3s so far).",
         "The remote job is connecting to its build host (3s so far): <room> & **capacity**."),
    ] {
        for detail in [None, Some(String::new()), Some(" \u{2003}  ".into())] {
            assert_eq!(admission_progress_line(&Progress::new(phase.clone(), elapsed, detail).unwrap()).as_deref(), Some(without));
        }
        assert_eq!(admission_progress_line(&Progress::new(phase, elapsed, Some("<room> & **capacity**".into())).unwrap()).as_deref(), Some(with));
    }
    assert_eq!(
        admission_progress_line(
            &Progress::new(ProgressPhase::Unknown("future_phase".into()), 40_000, None).unwrap()
        ),
        None
    );
}

#[test]
fn remote_connection_refusal_log_includes_masked_agent_reason() {
    let dir = tempfile::tempdir().unwrap();
    let (registry, task_id, _) =
        persist_accepted_with_snapshot(dir.path(), dir.path().join("unused"), "true");
    let task = registry.task(&task_id).unwrap();
    {
        let mut state = task.state.lock().unwrap();
        let remote = state.metadata.remote.as_mut().unwrap();
        remote.explicit_runon = true;
        remote.accepted = false;
        remote.job_id = None;
    }
    let secret = "opaque-deploy-credential";
    *task.completion_secrets.lock().unwrap() =
        Some(crate::log_redact::SecretValues::from_environment([(
            std::ffi::OsStr::new("DEPLOY_TOKEN"),
            std::ffi::OsStr::new(secret),
        )]));
    let error = format!("remote execution connection: failed to connect to subc endpoint claim binding from '': claim authentication failed ({secret})");
    let (_, logs) = crate::logging::capture_log_lines(|| {
        registry
            .refuse_remote_before_dispatch(&task, &error)
            .unwrap();
    });
    let line = logs
        .iter()
        .find(|line| line.contains("runon: remote task refusal"))
        .expect("refusal log line");
    assert!(line.contains("code=remote_unavailable"), "{line}");
    assert!(line.contains("remote execution connection: failed to connect to subc endpoint claim binding from '': claim authentication failed"), "{line}");
    assert!(!line.contains(secret), "{line}");
    assert!(
        line.contains(crate::log_redact::SECRET_PLACEHOLDER),
        "{line}"
    );
}

#[test]
fn a_remote_run_without_a_file_handle_gets_the_line_and_the_code() {
    for (error, code) in [
        // The number of this error means something else on Windows.
        #[cfg(unix)]
        (
            "remote execution connection: Too many open files (os error 24)",
            "spawn_no_file_handles",
        ),
        (
            "remote execution connection: Connection refused (os error 111)",
            "remote_unavailable",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (registry, task_id, _) =
            persist_accepted_with_snapshot(dir.path(), dir.path().join("unused"), "true");
        let task = registry.task(&task_id).unwrap();
        {
            let mut state = task.state.lock().unwrap();
            let remote = state.metadata.remote.as_mut().unwrap();
            remote.explicit_runon = true;
            remote.accepted = false;
            remote.job_id = None;
        }
        registry
            .refuse_remote_before_dispatch(&task, error)
            .unwrap();
        // A restarted AFT reads the same refusal from the saved record.
        let saved = serde_json::to_string(&task.state.lock().unwrap().metadata).unwrap();
        let metadata: PersistedTask = serde_json::from_str(&saved).unwrap();
        assert_eq!(metadata.status, BgTaskStatus::Failed);
        let refusal = remote_refusal(&metadata).unwrap();
        assert_eq!(refusal.code, code, "{error}");
        assert!(super::super::super::RemoteRefusal::is_code(refusal.code));
        if code == "spawn_no_file_handles" {
            let line = crate::process_spawn::NO_FILE_HANDLES;
            assert_eq!(refusal.message, line);
            assert_eq!(metadata.status_reason.as_deref(), Some(line));
        }
    }
}

#[tokio::test]
async fn runon_queued_draining_refusal_uses_fresh_admission() {
    for keyed in [false, true] {
        let caps = if keyed {
            &["exec-remote/v1", "exec-remote-submission-key/v1"][..]
        } else {
            &["exec-remote/v1"][..]
        };
        let daemon = daemon_with_capabilities(
            Script::QueuedThenDraining {
                unkeyed_retry: false,
            },
            caps,
            1,
        )
        .await;
        let dir = tempfile::tempdir().unwrap();
        let mut clock = PausedDrainingClock::new(dir.path());
        let registry = registry();
        let task = start_runon_retry(&registry, dir.path(), daemon.connection.clone());
        let first = clock.now();
        clock.expect_sleep(first, first + 1000).await;
        assert_eq!(exec_runs(&daemon).len(), 1);

        clock.advance(5000);
        let done = terminal(&registry, &task).await;
        assert_eq!(done.exit_code, Some(0), "keyed={keyed}: {done:?}");
        assert_no_retry_sleep(&mut clock);
        let mut runs = exec_runs(&daemon);
        assert_eq!(runs.len(), 2);
        assert!(!daemon
            .log
            .lock()
            .unwrap()
            .iter()
            .any(|(_, body)| body["method"] == "exec.attach"));
        let keys: Vec<_> = runs
            .iter_mut()
            .map(|run| run.as_object_mut().unwrap().remove("submission_key"))
            .collect();
        if keyed {
            assert!(keys
                .iter()
                .all(|key| key.as_ref().is_some_and(|k| k.is_string())));
            assert_ne!(keys[0], keys[1]);
        } else {
            assert_eq!(keys, [None, None]);
        }
        assert_eq!(runs[0], runs[1], "only the submission key may change");
        let saved = read_task(&registry.task(&task).unwrap().paths.json).unwrap();
        assert_eq!(
            saved.remote.unwrap().job_id,
            Some(Uuid::from_bytes([0x88; 16]))
        );
    }
}

#[tokio::test]
async fn runon_draining_retry_does_not_reuse_its_original_key_when_capability_returns() {
    let daemon = daemon_with_capabilities(
        Script::QueuedThenDraining {
            unkeyed_retry: true,
        },
        &["exec-remote/v1", "exec-remote-submission-key/v1"],
        3,
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut clock = PausedDrainingClock::new(root);
    let first = clock.now();

    // Stop each worker after its refusal is saved so the next executor route
    // discovers capabilities again before sending its retry.
    stopped_draining_roots().lock().unwrap().insert(root.into());
    let original = registry();
    let task = start_runon_retry(&original, root, daemon.connection.clone());
    clock.expect_event(DrainingClockEvent::Stopped).await;
    remote_worker_exited(&task).await;
    drop(original);

    let mut gate = HeldDrainingGate::arm(root, DrainingGate::BeforeResubmit);
    let second = registry();
    second.replay_session(root, "session").unwrap();
    clock.expect_sleep(first, first + 1000).await;
    clock.advance(5000);
    gate.reached().await;
    let mut before_exit = HeldDrainingGate::arm(root, DrainingGate::BeforeWorkerExit);
    stopped_draining_roots().lock().unwrap().insert(root.into());
    drop(gate);
    clock.expect_event(DrainingClockEvent::Stopped).await;
    before_exit.reached().await;
    assert!(
        remote_workers_exited(&task, 2).now_or_never().is_none(),
        "the first worker's exit must not let replay skip the still-running second worker"
    );
    drop(before_exit);
    remote_workers_exited(&task, 2).await;
    drop(second);

    let third = registry();
    third.replay_session(root, "session").unwrap();
    clock.expect_sleep(first + 5000, first + 6000).await;
    clock.advance(10_000);
    daemon.wait_for_requests("exec.run", 3).await;
    let runs = exec_runs(&daemon);
    assert_eq!(runs[0]["submission_key"], format!("aft:{task}"));
    assert!(runs[1].get("submission_key").is_none());
    assert!(runs[2]["submission_key"].is_string());
    assert_ne!(runs[0]["submission_key"], runs[2]["submission_key"]);
    assert_eq!(terminal(&third, &task).await.exit_code, Some(0));
    assert_no_retry_sleep(&mut clock);
}

#[tokio::test]
async fn runon_queue_wait_is_twelve_hours_whatever_the_runtime() {
    for (platform, timeout_ms, runtime_s) in [
        (None, None, 1800),
        (Some(Platform::Linux), None, 1800),
        (Some(Platform::Macos), Some(30_001), 31),
        (Some(Platform::Windows), None, 1800),
        (Some(Platform::Windows), Some(30_001), 31),
        (None, Some(43_200_001), 43201),
    ] {
        let script = if platform == Some(Platform::Windows) {
            Script::Windows {
                code: Some(0),
                acknowledge: true,
            }
        } else {
            Script::Plain
        };
        let daemon =
            daemon_with_capabilities(script, &["exec-remote/v1", "exec-remote-windows/v1"], 1)
                .await;
        let dir = tempfile::tempdir().unwrap();
        let registry = registry();
        let mut launch = launch(daemon.connection.clone());
        launch.explicit_runon = true;
        launch.requested_platform = platform.clone();
        let task = start_with_launch(
            &registry,
            dir.path(),
            launch,
            crate::bash_background::HardKill::from_timeout_ms(timeout_ms),
        );
        let done = terminal(&registry, &task).await;
        assert_eq!(done.exit_code, Some(0), "{done:?}");
        let runs = exec_runs(&daemon);
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0]["timeout"], runtime_s);
        assert_eq!(
            runs[0].get("queue_wait_limit_s"),
            Some(&serde_json::Value::from(43_200)),
            "platform={platform:?}, timeout_ms={timeout_ms:?}"
        );
    }
}

#[test]
fn remote_admission_recovery_allows_queue_and_runtime() {
    let dir = tempfile::tempdir().unwrap();
    let (registry, task_id, _) =
        persist_accepted_with_snapshot(dir.path(), dir.path().join("unused"), "true");
    let task = registry.task(&task_id).unwrap();
    let mut metadata = task.state.lock().unwrap().metadata.clone();
    metadata.started_at = 1_000;
    metadata.timeout_ms = Some(1_800_000);
    let submission = KeyedSubmission {
        key: "queued-submission".into(),
        created_at_ms: metadata.started_at,
        request_digest: "digest".into(),
        attempts: 1,
        recovery_started_at_ms: None,
        fresh_key_used: false,
        resuming: false,
        reattached: false,
        refusal: None,
    };
    let expected_end = metadata.started_at + (43_200 + 1_800) * 1_000;
    for platform in [None, Some(Platform::Windows)] {
        metadata.remote.as_mut().unwrap().requested_platform = platform;
        assert_eq!(ReattachBudget::job_end(&metadata).0, expected_end);
        assert_eq!(
            submission.expires_at(&metadata),
            expected_end + duration_ms(REMOTE_REATTACH_GRACE)
        );
    }
}

#[test]
fn draining_default_backoff_is_bounded() {
    for (attempt, expected) in [
        (1, 5000),
        (2, 10000),
        (3, 20000),
        (4, 40000),
        (5, 60000),
        (100, 60000),
    ] {
        assert_eq!(draining_delay_ms(attempt, None, |_| 0), expected);
        assert_eq!(
            draining_delay_ms(attempt, None, |max| max),
            expected + expected / 5
        );
    }
    assert_eq!(draining_delay_ms(100, Some(17), |_| 0), 5000);
    assert_eq!(draining_delay_ms(1, Some(0), |max| max), 6000);
    assert_eq!(draining_delay_ms(1, Some(30_000), |max| max), 36_000);
    assert_eq!(draining_delay_ms(1, Some(u64::MAX), |max| max), u64::MAX);
}

/// The request must be saved before it is sent. When that write fails nothing
/// was sent, so the job is refused rather than reported as an unknown outcome.
#[tokio::test]
async fn runon_whose_request_cannot_be_saved_is_refused_not_unknown() {
    let daemon = daemon(Script::GatedRoute, "exec-remote/v1").await;
    let dir = tempfile::tempdir().unwrap();
    let registry = registry();
    let task_id = start_runon_retry(&registry, dir.path(), daemon.connection.clone());
    let task = registry.task(&task_id).unwrap();
    // The request file is created exclusively, so this makes its write fail.
    let control = task.paths.json.parent().unwrap();
    fs::write(control.join("remote-retry-request"), b"taken").unwrap();
    daemon.acceptance_gate.notify_one();

    let done = terminal(&registry, &task_id).await;
    assert_eq!(done.info.status, BgTaskStatus::Failed, "{done:?}");
    let refusal = done.remote_refusal.expect("a refusal");
    assert_eq!(refusal.code, "remote_unavailable");
    assert!(
        refusal
            .message
            .contains("runon refused: remote execution is unavailable; command did not run: "),
        "{refusal:?}"
    );
    let log = daemon.log.lock().unwrap();
    assert!(!log.iter().any(|(_, body)| body["method"] == "exec.run"));
}

/// Every end a record can prove: how long the job may still wait, and nothing
/// left to wait for once it is known to have started.
#[test]
fn remote_recovery_ends_with_the_limits_the_record_proves() {
    const MINUTE: u64 = 60 * 1_000;
    let dir = tempfile::tempdir().unwrap();
    let (registry, task_id, _) =
        persist_accepted_with_snapshot(dir.path(), dir.path().join("unused"), "true");
    let task = registry.task(&task_id).unwrap();
    let mut metadata = task.state.lock().unwrap().metadata.clone();
    let start = metadata.started_at;
    let submission = KeyedSubmission {
        created_at_ms: start,
        ..preacceptance_submission_for_test(&task_id)
    };
    // A 30-minute job sent with a one-hour queue limit, plus five minutes.
    let deadline = Some(start + 65 * MINUTE);
    for (run, deadline, observed, attach_end, resubmit_end) in [
        // An older record names no limit: allow the longest that AFT sends.
        (30, None, None, 720 + 30, 725 + 30),
        (600, None, None, 720 + 600, 725 + 600),
        (30, deadline, None, 60 + 30, 65 + 30),
        (30, deadline, Some(start + 10 * MINUTE), 10 + 30, 10 + 30),
        // The start was seen only after an outage, but the queue limit held.
        (30, deadline, Some(start + 200 * MINUTE), 65 + 30, 65 + 30),
    ] {
        metadata.timeout_ms = Some(run * MINUTE);
        let remote = metadata.remote.as_mut().unwrap();
        remote.admission_deadline_ms = deadline;
        remote.execution_observed_at_ms = observed;
        let context = format!("run {run}m, deadline {deadline:?}, observed {observed:?}");
        assert_eq!(
            ReattachBudget::job_end(&metadata).0,
            start + attach_end * MINUTE,
            "{context}"
        );
        assert_eq!(
            submission.expires_at(&metadata),
            start + resubmit_end * MINUTE,
            "{context}"
        );
    }
}

#[tokio::test]
async fn large_queued_runon_recovery_ends_after_queue_runtime_and_grace() {
    let daemon = crate::exec_remote::wire_fixture::queued_outage_daemon().await;
    let dir = tempfile::tempdir().unwrap();
    let clock = PausedReattachClock::new(dir.path());
    let registry = registry();
    let mut remote = launch(daemon.connection.clone());
    remote.explicit_runon = true;
    remote.requested_vcpus = Some(16);
    let task_id = start_with_launch(
        &registry,
        dir.path(),
        remote,
        crate::bash_background::HardKill::After(DEFAULT_BG_TIMEOUT),
    );
    daemon.after_refused_connects(3).await;
    clock.advance(Duration::from_secs((720 + 30 + 5) * 60));
    let done = terminal(&registry, &task_id).await;
    assert_eq!(done.info.status, BgTaskStatus::FateUnknown, "{done:?}");
    assert!(done.output_preview.contains(&format!(
        "job {} could not be re-attached before its own time limit passed (a queue wait allowance of 720m and its run timeout of 30m have passed since AFT submitted it, plus 5m of grace); command not rerun", id()
    )), "{}", done.output_preview);
    assert_eq!(daemon.methods("exec.run").len(), 1);
}

#[tokio::test]
async fn short_queued_runon_can_be_recovered_until_its_queue_wait_has_passed() {
    let daemon = crate::exec_remote::wire_fixture::queued_outage_daemon().await;
    let dir = tempfile::tempdir().unwrap();
    let clock = PausedReattachClock::new(dir.path());
    let registry = registry();
    let mut remote = launch(daemon.connection.clone());
    remote.explicit_runon = true;
    remote.requested_vcpus = Some(8);
    let task_id = start_with_launch(
        &registry,
        dir.path(),
        remote,
        crate::bash_background::HardKill::After(Duration::from_secs(30)),
    );
    daemon.after_refused_connects(3).await;
    let metadata = registry
        .task(&task_id)
        .unwrap()
        .state
        .lock()
        .unwrap()
        .metadata
        .clone();
    let (remaining, _, _) = ReattachBudget::until_job_end(&metadata);
    assert_eq!(remaining, Duration::from_secs(720 * 60 + 30));
    // One second before the queue wait, run timeout and grace have all passed.
    clock.advance(Duration::from_secs(725 * 60 + 29));
    let refused = *daemon.refused_connects.borrow();
    daemon.after_refused_connects(refused + 3).await;
    assert!(!registry.is_task_terminal(&task_id));
    clock.advance(Duration::from_secs(1));
    let done = terminal(&registry, &task_id).await;
    assert_eq!(done.info.status, BgTaskStatus::FateUnknown, "{done:?}");
    assert!(done.output_preview.contains(&format!(
        "job {} could not be re-attached before its own time limit passed (a queue wait allowance of 720m and its run timeout of 30s have passed since AFT submitted it, plus 5m of grace); command not rerun", id()
    )), "{}", done.output_preview);
    assert_eq!(daemon.methods("exec.run").len(), 1);
}
