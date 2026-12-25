//! A command that a build server refused and that then runs on this computer.
//! Only commands an older worker plan sends there by itself do this. Windows
//! sends no command by itself, so it has no such run to test.

use super::*;
#[path = "fallback_worker_broker.rs"]
mod fallback_worker_broker;

include!("../remote_refusal_tests.rs");

#[tokio::test]
async fn memory_limit_replayed_fallback_keeps_saved_cap() {
    assert_replayed_fallback_cap(None).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn memory_limit_attach_eperm_replayed_fallback_enforces_watcher() {
    assert_replayed_fallback_cap(Some(libc::EPERM)).await;
}

async fn assert_replayed_fallback_cap(attach_error: Option<i32>) {
    #[cfg(target_os = "linux")]
    if attach_error.is_some()
        && !crate::bash_background::memory_limit::sampling_available_for_test()
    {
        super::super::super::memory_limit_tests::report_memory_runtime_skip(
            "memory_limit_attach_eperm_replayed_fallback_enforces_watcher",
            "RSS sampling is unavailable for the forced fallback",
        );
        return;
    }
    let daemon = daemon(Script::AttachRefused, "exec-remote/v1").await;
    let dir = tempfile::tempdir().unwrap();
    let (original, task_id, paths) = persist_accepted_with_snapshot_cap(
        dir.path(),
        daemon.connection.clone(),
        if attach_error.is_some() {
            super::super::super::memory_limit_tests::MEMORY_PRESSURE_COMMAND
        } else {
            "exit 0"
        },
        Some(64),
    );
    drop(original);
    #[cfg(target_os = "linux")]
    let attach_fault = attach_error.map(|errno| {
        crate::bash_background::memory_limit::AttachFaultGuard::for_task(
            task_id.clone(),
            dir.path().join("denied-cgroup"),
            errno,
        )
    });
    let restarted = registry();
    restarted.replay_session(dir.path(), "session").unwrap();
    let done = terminal(&restarted, &task_id).await;
    if attach_error.is_some() {
        assert_eq!(done.info.status, BgTaskStatus::Failed, "{done:?}");
        assert!(
            done.info
                .status_reason
                .as_deref()
                .unwrap_or_default()
                .contains("64 MiB memory cap"),
            "{done:?}"
        );
        assert!(
            done.output_preview
                .contains("Linux process-group RSS watcher; kernel memory controller unavailable"),
            "{done:?}"
        );
    } else {
        assert_eq!(done.exit_code, Some(0), "{done:?}");
    }
    #[cfg(target_os = "linux")]
    if let Some(fault) = &attach_fault {
        assert_eq!(fault.attempts(), 1);
        assert!(!dir.path().join("denied-cgroup").exists());
    }
    let metadata = read_task(&paths.json).unwrap();
    assert!(metadata.local_fallback_started);
    assert_eq!(
        metadata.memory_policy.as_ref().map(|policy| policy.mib),
        Some(64)
    );
}

#[tokio::test]
async fn exec_remote_bash_from_a_jailed_worker_is_submitted_unchanged() {
    // A jailed worker's shell plan is a native-launcher plan. runon still
    // snapshots and submits from AFT itself, outside the shell sandbox; the
    // launcher plan only backs a local fallback, which this run never needs.
    let daemon = daemon(Script::Utf8, "exec-remote/v1").await;
    let dir = tempfile::tempdir().unwrap();
    ensure_git_fixture(dir.path());
    let temp = dir.path().join("sandbox-temp");
    fs::create_dir_all(&temp).unwrap();
    let launcher = temp.join("unexpected-local-launch");
    fs::write(&launcher, b"#!/bin/sh\nexit 99\n").unwrap();
    fs::set_permissions(
        &launcher,
        std::os::unix::fs::PermissionsExt::from_mode(0o700),
    )
    .unwrap();
    let profile = crate::sandbox_profile::SandboxProfile::build(
        vec![dir.path().into()],
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        temp,
    )
    .unwrap();
    let registry = registry();
    let task = crate::sandbox_spawn::with_worker_jail(true, || {
        registry
            .spawn_remote(
                launch(daemon.connection.clone()),
                SpawnPlan::launcher_for_test(profile, launcher),
                "printf local-proof",
                resolve_posix_shell(),
                "session".into(),
                dir.path().into(),
                HashMap::new(),
                crate::bash_background::HardKill::After(Duration::from_secs(30)),
                None,
                dir.path().into(),
                crate::bash_background::TaskSlot::Background { max: 10 },
                true,
                false,
                Some(dir.path().into()),
            )
            .unwrap()
    });
    let done = terminal(&registry, &task).await;
    let task = registry.task(&task).unwrap();
    assert_eq!(fs::read(&task.paths.stdout).unwrap(), "€".as_bytes());
    assert_eq!(
        done.output_preview.lines().next(),
        Some("ran remotely on ck-motor (job 0192a64a-1234-7000-8000-000000000001)")
    );
    assert!(!done.output_preview.contains("local-proof"));
}

#[tokio::test]
async fn exec_remote_bash_restart_refusal_uses_original_launch_plan() {
    let daemon = daemon(Script::AttachRefused, "exec-remote/v1").await;
    let dir = tempfile::tempdir().unwrap();
    let command =
        "if [ -z \"$HOME\" ]; then printf '%s' \"$ORIGINAL_PLAN\"; else printf wrong-plan; fi";
    let (original, task_id, paths) =
        persist_accepted_with_snapshot(dir.path(), daemon.connection.clone(), command);
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(
                paths
                    .control_dir
                    .join(crate::sandbox_spawn::local_launch::REMOTE_LOCAL_LAUNCH)
            )
            .unwrap()
            .permissions()
            .mode()
                & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(&paths.control_dir)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
    }
    drop(original);
    ensure_git_fixture(dir.path());
    let restarted = &registry();
    restarted.replay_session(dir.path(), "session").unwrap();
    let done = terminal(restarted, &task_id).await;
    assert_eq!(fs::read(&paths.stdout).unwrap(), b"host-proof");
    assert!(done.output_preview.contains(&format!(
        "ran locally on {}: remote refused: future_refusal",
        local_os_name()
    )));
    assert!(
        crate::bash_background::persistence::read_task(&paths.json)
            .unwrap()
            .local_fallback_started
    );
    assert!(!daemon
        .log
        .lock()
        .unwrap()
        .iter()
        .any(|(_, b)| b["method"] == "exec.run"));
}

#[tokio::test]
async fn exec_remote_bash_post_spawn_persistence_failure_never_claims_no_run() {
    for restarted in [true, false] {
        let daemon = daemon(
            if restarted {
                Script::AttachRefused
            } else {
                Script::Refused
            },
            "exec-remote/v1",
        )
        .await;
        let dir = tempfile::tempdir().unwrap();
        let counter = dir.path().join("started-count");
        let command = format!("printf x >> '{}'", counter.display());
        let (registry, task_id, paths) =
            persist_accepted_with_snapshot(dir.path(), daemon.connection.clone(), &command);
        let task = registry.task(&task_id).unwrap();
        post_spawn_failures()
            .lock()
            .unwrap()
            .insert(task_id.clone());
        if restarted {
            registry.resume_remote_task(&task_id).unwrap();
        } else {
            let layout = resolve_task_layout(&paths.session_dir, &task_id).unwrap();
            let remote = task.state.lock().unwrap().metadata.remote.clone().unwrap();
            let (
                plan,
                shell_path,
                env,
                linux_scope,
                memory_limit_mib,
                linux_scope_max_runtime_secs,
            ) = crate::sandbox_spawn::restore_local_launch(
                &layout,
                remote.fallback_digest.as_deref().unwrap(),
            )
            .unwrap();
            let request = exec::build_request(
                dir.path(),
                dir.path(),
                dir.path(),
                &command,
                BTreeMap::new(),
                Some(30),
                &exec::PresetParams::default(),
            );
            registry
                .start_remote_worker(
                    task,
                    Some((
                        preflight::Request::Ready(request.map_err(RemoteRequestError::Build)),
                        LocalFallback {
                            plan,
                            shell_path,
                            env,
                            linux_scope,
                            linux_scope_max_runtime_secs,
                            memory_limit_mib,
                            capture_pipeline: false,
                        },
                    )),
                    None,
                )
                .unwrap();
        }
        let done = terminal(&registry, &task_id).await;
        assert_eq!(
            done.info.status,
            BgTaskStatus::FateUnknown,
            "restarted={restarted}: {done:?}"
        );
        assert!(
            done.output_preview
                .contains("the command started locally; AFT lost track of it"),
            "{done:?}"
        );
        assert!(!done.output_preview.contains("did not run"), "{done:?}");
        // `>>` creates the file before printf writes to it, so existence alone
        // can be observed while the file is still empty; wait for the byte.
        wait_for("fallback must write its execution marker", || {
            fs::read(&counter).ok().filter(|bytes| !bytes.is_empty())
        })
        .await;
        assert_eq!(fs::read(&counter).unwrap(), b"x");
        let replay = super::registry();
        replay.replay_session(dir.path(), "session").unwrap();
        let replayed = terminal(&replay, &task_id).await;
        assert_eq!(replayed.info.status, BgTaskStatus::FateUnknown);
        assert_eq!(fs::read(&counter).unwrap(), b"x");
    }
}

#[tokio::test]
async fn exec_remote_bash_restart_snapshot_tampering_refuses_without_run() {
    for missing in [false, true] {
        let daemon = daemon(Script::AttachRefused, "exec-remote/v1").await;
        let dir = tempfile::tempdir().unwrap();
        let (original, task_id, paths) = persist_accepted_with_snapshot(
            dir.path(),
            daemon.connection.clone(),
            "printf must-not-run",
        );
        drop(original);
        let snapshot = paths
            .control_dir
            .join(crate::sandbox_spawn::local_launch::REMOTE_LOCAL_LAUNCH);
        if missing {
            fs::remove_file(&snapshot).unwrap();
        } else {
            let mut value: serde_json::Value =
                serde_json::from_slice(&fs::read(&snapshot).unwrap()).unwrap();
            value["policy"] = serde_json::json!("Unsandboxed");
            fs::write(&snapshot, serde_json::to_vec(&value).unwrap()).unwrap();
        }
        ensure_git_fixture(dir.path());
        let restarted = &registry();
        restarted.replay_session(dir.path(), "session").unwrap();
        let done = terminal(restarted, &task_id).await;
        assert_eq!(done.info.status, BgTaskStatus::Failed);
        assert!(done.output_preview.contains(
            "local fallback could not be restored after restart, so the command did not run"
        ));
        assert!(fs::read(&paths.stdout).unwrap().is_empty());
    }
}

#[tokio::test]
async fn exec_remote_bash_double_restart_starts_local_fallback_once() {
    let daemon = daemon(Script::AttachRefused, "exec-remote/v1").await;
    let dir = tempfile::tempdir().unwrap();
    let counter = dir.path().join("local-runs");
    let release = dir.path().join("release");
    let _release_on_failure = ReleaseOnDrop::new(release.clone());
    let command = format!(
        "printf x >> '{}'; {}",
        counter.display(),
        crate::test_gate::gate(&format!("'{}'", release.display()), "/bin/sleep 0.01")
    );
    let (original, task_id, paths) =
        persist_accepted_with_snapshot(dir.path(), daemon.connection.clone(), &command);
    let stale = crate::bash_background::persistence::read_task(&paths.json).unwrap();
    let conn = crate::db::open(&dir.path().join("aft.db")).unwrap();
    let db = Arc::new(DbMutex::new(conn));
    crate::db::bash_tasks::upsert_bash_task(
        &db.lock().unwrap(),
        &stale.to_bash_task_row("runner", &paths).unwrap(),
    )
    .unwrap();
    drop(original);
    crash_tasks().lock().unwrap().insert(task_id.clone());
    let first = registry();
    first.replay_session(dir.path(), "session").unwrap();
    // Wait for the byte, not the file: `>>` creates it before printf writes.
    wait_for("fallback must write its execution marker", || {
        fs::read(&counter).ok().filter(|bytes| !bytes.is_empty())
    })
    .await;
    first.inner.shutdown.store(true, Ordering::SeqCst);
    drop(first);
    let second = registry();
    second.set_harness(crate::harness::Harness::Runner);
    second.set_db_pool(db.clone());
    second.replay_session(dir.path(), "session").unwrap();
    fs::write(&release, b"release").unwrap();
    let _ = terminal(&second, &task_id).await;
    assert_eq!(
        fs::read(&counter).unwrap(),
        b"x",
        "a replay must not start another local fallback"
    );
    second.inner.shutdown.store(true, Ordering::SeqCst);
    drop(second);
    let third = registry();
    third.set_harness(crate::harness::Harness::Runner);
    third.set_db_pool(db);
    third.replay_session(dir.path(), "session").unwrap();
    let _ = terminal(&third, &task_id).await;
    assert_eq!(fs::read(&counter).unwrap(), b"x");
}

#[tokio::test]
async fn exec_remote_bash_refusal_queue_wait_is_not_local_run_time() {
    let daemon = daemon(Script::AttachRefused, "exec-remote/v1").await;
    let dir = tempfile::tempdir().unwrap();
    let release = dir.path().join("release");
    let _release_on_failure = ReleaseOnDrop::new(release.clone());
    let command = format!(
        "{}; printf budget-proof",
        crate::test_gate::gate(&format!("'{}'", release.display()), "/bin/sleep 0.01")
    );
    let (original, task_id, paths) =
        persist_accepted_with_snapshot(dir.path(), daemon.connection.clone(), &command);
    let layout = resolve_task_layout(&paths.session_dir, &task_id).unwrap();
    let mut metadata = read_task_at(&layout).unwrap();
    metadata.started_at = unix_millis().saturating_sub(60000);
    metadata.timeout_ms = Some(15000);
    write_task_at(&layout, &metadata).unwrap();
    drop(original);
    let restarted = registry();
    let replay_started_at = unix_millis();
    restarted.replay_session(dir.path(), "session").unwrap();
    let local_started_at = wait_for("fallback must publish its local start", || {
        let task = restarted.task(&task_id).unwrap();
        let state = task.state.lock().unwrap();
        state
            .metadata
            .local_fallback_started
            .then_some(state.metadata.started_at)
    })
    .await;
    assert!(
        local_started_at >= replay_started_at,
        "the minute in the remote queue cannot consume the local run budget"
    );
    fs::write(&release, b"release").unwrap();
    assert_eq!(
        terminal(&restarted, &task_id).await.info.status,
        BgTaskStatus::Completed
    );
    assert_eq!(fs::read(&paths.stdout).unwrap(), b"budget-proof");
}

#[tokio::test]
async fn exec_remote_bash_fallback_marker_before_cancel_uses_local_kill() {
    let daemon = daemon(Script::AttachRefused, "exec-remote/v1").await;
    let dir = tempfile::tempdir().unwrap();
    let (original, task_id, paths) =
        persist_accepted_with_snapshot(dir.path(), daemon.connection.clone(), "/bin/sleep 30");
    drop(original);
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    marker_gates().lock().unwrap().insert(
        task_id.clone(),
        MarkerGate {
            entered: entered_tx,
            release: release_rx,
        },
    );
    let restarted = registry();
    restarted.replay_session(dir.path(), "session").unwrap();
    tokio::task::spawn_blocking(move || entered_rx.recv_timeout(Duration::from_secs(30)).unwrap())
        .await
        .unwrap();
    let metadata = crate::bash_background::persistence::read_task(&paths.json).unwrap();
    assert!(metadata.local_fallback_started);
    assert!(metadata.remote.is_none());
    let killing = restarted.clone();
    let id = task_id.clone();
    let (invoked_tx, invoked_rx) = std::sync::mpsc::channel();
    let kill = tokio::task::spawn_blocking(move || {
        invoked_tx.send(()).unwrap();
        killing.kill(&id, "session").unwrap()
    });
    tokio::task::spawn_blocking(move || invoked_rx.recv_timeout(Duration::from_secs(30)).unwrap())
        .await
        .unwrap();
    release_tx.send(()).unwrap();
    assert_eq!(kill.await.unwrap().info.status, BgTaskStatus::Killed);
    assert!(!daemon
        .log
        .lock()
        .unwrap()
        .iter()
        .any(|(_, b)| b["method"] == "exec.cancel"));
}

#[tokio::test]
async fn submission_review_current_never_accepted_allows_local_fallback() {
    let daemon = review_daemon(Script::SubmissionFreshReplyLost, 2).await;
    let dir = tempfile::tempdir().unwrap();
    let (old, task_id) = stopped_submission(dir.path(), &daemon).await;
    let task = old.task(&task_id).unwrap();
    let mut saved = read_task(&task.paths.json).unwrap();
    saved
        .remote
        .as_mut()
        .unwrap()
        .submission
        .as_mut()
        .unwrap()
        .attempts = PRE_ACCEPTANCE_RECOVERY_ATTEMPTS;
    write_task(&task.paths.json, &saved).unwrap();
    drop(task);
    drop(old);
    let restarted = registry();
    restarted.replay_session(dir.path(), "session").unwrap();
    let done = terminal(&restarted, &task_id).await;
    assert_eq!(done.info.status, BgTaskStatus::Completed, "{done:?}");
    assert!(done.output_preview.contains("local-proof"));
    let task = restarted.task(&task_id).unwrap();
    assert!(read_task(&task.paths.json).unwrap().local_fallback_started);
    assert_eq!(submission_runs(&daemon).len(), 1);
}

/// A runner that offers chunked file return beside ordinary runs.

#[tokio::test]
async fn local_fallback_with_return_paths_says_the_files_stayed_in_place() {
    // Prefix routing (not runon) may still fall back to a local run when the
    // runner refuses before start. A task that asked for files back says
    // they were written here and nothing was copied.
    let daemon = crate::exec_remote::wire_fixture::daemon_with_capabilities(
        Script::KnownRefused,
        RETURN_CLAIMS,
        1,
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    ensure_git_fixture(dir.path());
    let registry = registry();
    let mut policy = launch(daemon.connection.clone());
    policy.return_paths = vec!["out.txt".into()];
    let task = registry
        .spawn_remote(
            policy,
            SpawnPlan::Unsandboxed,
            "printf local > out.txt",
            resolve_posix_shell(),
            "session".into(),
            dir.path().into(),
            HashMap::new(),
            crate::bash_background::HardKill::After(Duration::from_secs(30)),
            None,
            dir.path().into(),
            crate::bash_background::TaskSlot::Background { max: 10 },
            true,
            false,
            Some(dir.path().into()),
        )
        .unwrap();
    let done = terminal(&registry, &task).await;
    assert_eq!(exec_runs(&daemon).len(), 1);
    assert_eq!(fs::read(dir.path().join("out.txt")).unwrap(), b"local");
    assert!(
        done.output_preview
            .contains(crate::bash_background::registry::return_files::LOCAL_RUN_NOTE),
        "{}",
        done.output_preview
    );
}
