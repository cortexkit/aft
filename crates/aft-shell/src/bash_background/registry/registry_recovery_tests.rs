// Session/project recovery and replay of durable task records.

#[cfg(target_os = "linux")]
#[test]
fn lifecycle_replay_crash_helper() {
    let Some(storage) = std::env::var_os("AFT_LIFECYCLE_CRASH_STORAGE") else {
        return;
    };
    let storage = PathBuf::from(storage);
    let registry = BgTaskRegistry::default();
    let id = registry
        .spawn(
            SpawnPlan::Unsandboxed,
            "trap '' HUP; sleep 300",
            "session".into(),
            storage.clone(),
            HashMap::new(),
            crate::bash_background::HardKill::After(Duration::from_secs(300)),
            None,
            storage.clone(),
            10,
            true,
            false,
            Some(storage.clone()),
        )
        .unwrap();
    fs::write(storage.join("task-id"), &id).unwrap();
    let (reached, _release) = install_kill_signal_gate_for_test(&id);
    let killer = registry.clone();
    std::thread::spawn(move || {
        let _ = killer.kill(&id, "session");
    });
    reached.recv_timeout(Duration::from_secs(30)).unwrap();
    fs::write(storage.join("paused"), b"Killing persisted before signal").unwrap();
    loop {
        std::thread::park();
    }
}

#[cfg(unix)]
fn persisted_running_pty(storage: &Path, id: &str, pid: u32) -> TaskPaths {
    let layout = create_task_layout(storage, "session", id).unwrap();
    drop(TaskIoHandles::create(&layout, BgMode::Pty, false).unwrap());
    let mut metadata = PersistedTask::starting(
        id.to_string(),
        "session".to_string(),
        "sleep 30".to_string(),
        storage.to_path_buf(),
        Some(storage.to_path_buf()),
        Some(30_000),
        true,
        false,
    );
    metadata.mode = BgMode::Pty;
    metadata.mark_running(pid, pid as i32);
    metadata.started_at = unix_millis();
    write_task(&layout.paths.json, &metadata).unwrap();
    layout.paths
}

#[cfg(unix)]
fn adopted_task_recording(
    registry: &BgTaskRegistry,
    dir: &tempfile::TempDir,
    pid: u32,
    started_at: u64,
) -> Arc<BgTask> {
    let task = lifecycle_running_fixture(registry, dir);
    {
        let mut state = task.lock_state().unwrap();
        state.runtime = TaskRuntime::Piped(None);
        state.detached = true;
        state.metadata.child_pid = Some(pid);
        state.metadata.pgid = Some(pid as i32);
        state.metadata.started_at = started_at;
    }
    task
}

#[cfg(unix)]
#[test]
fn adopted_task_ids_are_signalled_only_while_they_name_its_processes() {
    use std::os::unix::process::CommandExt;
    let dir = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    let mut other = std::process::Command::new("sleep")
        .arg("30")
        .process_group(0)
        .spawn()
        .unwrap();
    let pid = other.id();
    // The task began two minutes before this process: the pid was reused.
    let reused = adopted_task_recording(&registry, &dir, pid, unix_millis() - 120_000);
    assert_eq!(
        adopted_identity::signal_targets(&reused.lock_state().unwrap()),
        (None, None)
    );
    assert!(adopted_identity::child_gone(
        &reused.lock_state().unwrap().metadata
    ));
    // Recorded after the process started: these ids are the task's.
    let own = adopted_task_recording(&registry, &dir, pid, unix_millis());
    assert_eq!(
        adopted_identity::signal_targets(&own.lock_state().unwrap()),
        (Some(pid as i32), Some(pid))
    );
    assert!(!adopted_identity::child_gone(
        &own.lock_state().unwrap().metadata
    ));
    other.kill().unwrap();
    other.wait().unwrap();
    // No process holds the leader's pid, so the group can only hold the
    // task's own remaining members; the child itself is gone.
    assert_eq!(
        adopted_identity::signal_targets(&own.lock_state().unwrap()),
        (Some(pid as i32), None)
    );
    assert!(adopted_identity::child_gone(
        &own.lock_state().unwrap().metadata
    ));
}

#[cfg(unix)]
#[test]
fn killing_an_adopted_task_spares_a_process_that_reused_its_pid() {
    use std::os::unix::process::CommandExt;
    let dir = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    let mut other = std::process::Command::new("sleep")
        .arg("30")
        .process_group(0)
        .spawn()
        .unwrap();
    let task = adopted_task_recording(&registry, &dir, other.id(), unix_millis() - 120_000);
    let _ = registry.kill(&task.task_id, &task.session_id);
    let survived = other.try_wait().unwrap().is_none();
    let _ = other.kill();
    let _ = other.wait();
    assert!(
        survived,
        "the kill signalled a process group that is not the task's"
    );
}

#[cfg(unix)]
#[test]
fn replay_stops_a_pty_command_that_survived_the_restart() {
    use std::os::unix::process::CommandExt;
    let storage = tempfile::tempdir().unwrap();
    // Its own process group, like a PTY child that ignored the hangup.
    let mut survivor = std::process::Command::new("sleep")
        .arg("30")
        .process_group(0)
        .spawn()
        .unwrap();
    let paths = persisted_running_pty(storage.path(), "bash-00000000000000a1", survivor.id());
    BgTaskRegistry::default()
        .replay_session(storage.path(), "session")
        .unwrap();
    let metadata = read_task(&paths.json).unwrap();
    // Replay records Killed once it has signalled the group, without
    // waiting for the kernel to finish the process off. This test is the
    // command's parent, so wait for it to exit and reap it, bounded.
    let started = std::time::Instant::now();
    let exited = loop {
        let exited = survivor.try_wait().unwrap();
        if exited.is_some() || started.elapsed() >= Duration::from_secs(5) {
            break exited;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    if exited.is_none() {
        let _ = survivor.kill();
        let _ = survivor.wait();
    }
    assert_eq!(metadata.status, BgTaskStatus::Killed);
    assert!(
        exited.is_some(),
        "replay reported Killed but left the command running"
    );
}

#[cfg(unix)]
#[test]
fn replay_reports_a_vanished_pty_command_as_fate_unknown() {
    let storage = tempfile::tempdir().unwrap();
    let mut gone = std::process::Command::new("true").spawn().unwrap();
    let pid = gone.id();
    gone.wait().unwrap();
    let paths = persisted_running_pty(storage.path(), "bash-00000000000000a2", pid);
    BgTaskRegistry::default()
        .replay_session(storage.path(), "session")
        .unwrap();
    assert_eq!(
        read_task(&paths.json).unwrap().status,
        BgTaskStatus::FateUnknown,
        "nothing stopped this command, so its outcome is unknown, not killed"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn lifecycle_replay_killing_terminates_live_group_after_daemon_crash() {
    let storage = tempfile::tempdir().unwrap();
    let mut daemon = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "bash_background::registry::tests::lifecycle_replay_crash_helper",
            "--nocapture",
        ])
        .env("AFT_LIFECYCLE_CRASH_STORAGE", storage.path())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while !storage.path().join("paused").exists() && Instant::now() < deadline {
        assert!(
            daemon.try_wait().unwrap().is_none(),
            "crash fixture exited before its kill gate"
        );
        std::thread::yield_now();
    }
    daemon.kill().unwrap();
    daemon.wait().unwrap();
    assert!(
        storage.path().join("paused").exists(),
        "crash fixture never reached pre-signal gate"
    );
    let id = fs::read_to_string(storage.path().join("task-id")).unwrap();
    let session_dir = super::super::persistence::session_tasks_dir(storage.path(), "session");
    let paths = resolve_task_layout(&session_dir, &id).unwrap().paths;
    let metadata = read_task(&paths.json).unwrap();
    let pgid = metadata.pgid.unwrap();
    struct ReapGroup(i32);
    impl Drop for ReapGroup {
        fn drop(&mut self) {
            unsafe {
                libc::killpg(self.0, libc::SIGKILL);
            }
        }
    }
    let _cleanup = ReapGroup(pgid);
    assert_eq!(metadata.status, BgTaskStatus::Killing);
    assert!(
        !super::super::process::live_process_group_members(pgid)
            .unwrap()
            .members
            .is_empty(),
        "target did not survive daemon loss"
    );
    let restarted = BgTaskRegistry::default();
    test_support::without_named_task_scope(|| restarted.replay_session(storage.path(), "session"))
        .unwrap();
    assert_eq!(read_task(&paths.json).unwrap().status, BgTaskStatus::Killed);
    assert!(
        super::super::process::live_process_group_members(pgid)
            .unwrap()
            .members
            .is_empty(),
        "replay published Killed without terminating the surviving group"
    );
}

/// Nine hours have passed by the wall clock, and by `Instant` on Windows, but
/// the computer slept for all of them except five minutes.
#[test]
fn sleep_does_not_count_towards_a_recovered_commands_time_limit() {
    const MINUTE: Duration = Duration::from_secs(60);
    let dir = tempfile::tempdir().unwrap();
    let id = "bash-0000000000000009";
    let layout = create_task_layout(dir.path(), "session", id).unwrap();
    let mut metadata = PersistedTask::starting(
        id.into(),
        "session".into(),
        "build".into(),
        dir.path().into(),
        Some(dir.path().into()),
        Some((60 * MINUTE).as_millis() as u64),
        false,
        false,
    );
    metadata.status = BgTaskStatus::Running;
    metadata.started_at -= (9 * 60 * MINUTE).as_millis() as u64;
    metadata.time_used = Some(aft_base::awake_time::AwakeTime::with_used(5 * MINUTE));
    write_task(&layout.paths.json, &metadata).unwrap();

    let registry = BgTaskRegistry::default();
    let saved = read_task(&layout.paths.json).unwrap();
    registry
        .insert_rehydrated_task(saved, layout.paths, true)
        .unwrap();
    let task = registry.task_for_session(id, "session").unwrap();
    assert!(!super::super::watchdog::check_and_schedule_timeout_kill(
        &registry,
        &task,
        BgTask::time_used
    ));
    let left = registry.hard_kill_remaining(id, "session").unwrap();
    assert!(left > 54 * MINUTE && left <= 55 * MINUTE, "{left:?}");
    #[cfg(unix)]
    {
        let armed = super::super::hard_kill_timer::armed_remaining_for_test(&task).unwrap();
        assert!(armed > 54 * MINUTE && armed <= 55 * MINUTE, "{armed:?}");
    }
    // What people see still comes from the wall clock.
    assert!(task.snapshot(0).elapsed_ms >= Some((9 * 60 * MINUTE).as_millis() as u64));
}

#[test]
fn concurrent_watch_recovery_keeps_the_first_registered_task() {
    let registry = BgTaskRegistry::default();
    let dir = tempfile::tempdir().unwrap();
    let (task_id, first) = insert_terminal_piped_task(&registry, &dir, "exit 1", "", "", false);
    let stale_metadata = read_task(&first.paths.json).unwrap();
    // Model replay reading a stale record, then inserting that snapshot
    // after a watch registered the task and updated its live state.
    first.lock_state().unwrap().metadata.status_reason = Some("live observation".into());
    registry
        .insert_rehydrated_task(stale_metadata, first.paths.clone(), true)
        .unwrap();
    let current = registry.task_for_session(&task_id, "session").unwrap();
    assert!(
        Arc::ptr_eq(&first, &current),
        "replay must not replace the live task"
    );
    assert_eq!(
        current
            .state
            .lock()
            .unwrap()
            .metadata
            .status_reason
            .as_deref(),
        Some("live observation")
    );
}

fn insert_terminal_pty_task(
    registry: &BgTaskRegistry,
    dir: &tempfile::TempDir,
    pty_output: &str,
) -> (String, Arc<BgTask>) {
    let task_id = random_slug();
    let paths = task_paths(dir.path(), "session", &task_id).unwrap();
    fs::create_dir_all(&paths.dir).unwrap();
    fs::write(&paths.pty, pty_output).unwrap();
    let mut metadata = PersistedTask::starting(
        task_id.clone(),
        "session".to_string(),
        "python".to_string(),
        dir.path().to_path_buf(),
        Some(dir.path().to_path_buf()),
        Some(30_000),
        true,
        true,
    );
    metadata.mode = BgMode::Pty;
    metadata.mark_terminal(BgTaskStatus::Completed, Some(0), None);
    write_task(&paths.json, &metadata).unwrap();
    registry
        .insert_rehydrated_task(metadata, paths, true)
        .expect("insert terminal pty task");
    let task = registry.task_for_session(&task_id, "session").unwrap();
    (task_id, task)
}

#[cfg(unix)]
fn wait_for_terminal_snapshot(
    registry: &BgTaskRegistry,
    task_id: &str,
    session_id: &str,
    project: &Path,
    storage: &Path,
) -> BgTaskSnapshot {
    let started = Instant::now();
    loop {
        let snapshot = registry
            .status(task_id, session_id, Some(project), Some(storage), 4096)
            .expect("spawned task should be visible to status");
        if snapshot.info.status.is_terminal() {
            return snapshot;
        }
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "timed out waiting for task {task_id} to finish; last status={:?}",
            snapshot.info.status
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn write_running_project_task(storage: &Path, project: &Path, session: &str, task_id: &str) {
    let paths = task_paths(storage, session, task_id).unwrap();
    let mut metadata = PersistedTask::starting(
        task_id.to_string(),
        session.to_string(),
        "sleep 60".to_string(),
        project.to_path_buf(),
        Some(project.to_path_buf()),
        Some(30_000),
        true,
        true,
    );
    metadata.status = BgTaskStatus::Running;
    // The harness's own PID is an always-alive process for READ-ONLY
    // paths (status replay never signals it). Kill-path tests must never
    // copy this: recording the harness PID where the product kills
    // child_pid takes down the whole libtest process on Windows - spawn
    // a disposable child instead (see bash_kill.rs tests).
    metadata.child_pid = Some(std::process::id());
    write_task(&paths.json, &metadata).unwrap();
    fs::write(&paths.stdout, "still running\n").unwrap();
    fs::write(&paths.stderr, "").unwrap();
}

#[test]
fn secret_restart_replay_keeps_first_adoption_through_terminal_replay() {
    use super::super::secret_restart::Helpers;

    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let session = "helper-replay";
    let id = "bash-00000000000000a3";
    write_running_project_task(root, root, session, id);
    let paths = task_paths(root, session, id).unwrap();
    let mut saved = read_task(&paths.json).unwrap();
    saved.secret_helpers = Some(Helpers::SavedKeys);
    write_task(&paths.json, &saved).unwrap();

    let first = BgTaskRegistry::default();
    let before = unix_millis();
    first.replay_session(root, session).unwrap();
    let adopted = first
        .task(id)
        .unwrap()
        .snapshot(0)
        .secret_restart_notice_at
        .unwrap();
    assert!((before..=unix_millis()).contains(&adopted));
    assert_eq!(
        read_task(&paths.json).unwrap().secret_helpers_lost_at,
        Some(adopted)
    );
    first.detach();
    std::thread::sleep(Duration::from_millis(2));
    assert!(unix_millis() > adopted);

    let second = BgTaskRegistry::default();
    second.replay_session(root, session).unwrap();
    assert_eq!(
        second.task(id).unwrap().snapshot(0).secret_restart_notice_at,
        Some(adopted)
    );
    second.detach();

    let mut saved = read_task(&paths.json).unwrap();
    saved.mark_terminal(BgTaskStatus::Completed, Some(0), None);
    write_task(&paths.json, &saved).unwrap();
    let third = BgTaskRegistry::default();
    third.replay_session(root, session).unwrap();
    let notices = third.drain_completions_for_session(Some(session));
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].exit_code, Some(0));
    let line = super::super::notice_text::secret_restart(adopted);
    assert_eq!(notices[0].output_preview.matches(&line).count(), 1);
    third.detach();
}

#[test]
fn secret_restart_replay_filters_signin_success_and_stops_and_keeps_plain_tasks_unmarked() {
    use super::super::secret_restart::Helpers;
    use BgTaskStatus::{Completed, Failed, Killed, TimedOut};

    let sign_ins = Some(Helpers::SignIns);
    let person = Some(STOPPED_BY_PERSON_REASON);
    let output_limit = Some(super::super::buffer::OUTPUT_LIMIT_REASON);

    for (helpers, status, code, stop_reason, expect_line) in [
        (None, Failed, 1, None, false),
        (sign_ins, Completed, 0, None, false),
        (sign_ins, Failed, 1, None, true),
        (sign_ins, Killed, 137, person, false),
        (sign_ins, TimedOut, 124, None, false),
        (sign_ins, Failed, 137, output_limit, false),
    ] {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let session = "helper-replay-outcome";
        let id = "bash-00000000000000a4";
        write_running_project_task(root, root, session, id);
        let paths = task_paths(root, session, id).unwrap();
        let mut saved = read_task(&paths.json).unwrap();
        saved.secret_helpers = helpers;
        write_task(&paths.json, &saved).unwrap();

        let registry = BgTaskRegistry::default();
        registry.replay_session(root, session).unwrap();
        assert_eq!(
            registry.task(id).unwrap().snapshot(0).secret_restart_notice_at,
            None
        );
        registry.detach();
        let mut saved = read_task(&paths.json).unwrap();
        assert_eq!(saved.secret_helpers_lost_at.is_some(), helpers.is_some());
        saved.mark_terminal(status, Some(code), stop_reason.map(str::to_owned));
        write_task(&paths.json, &saved).unwrap();

        let replay = BgTaskRegistry::default();
        replay.replay_session(root, session).unwrap();
        let notices = replay.drain_completions_for_session(Some(session));
        assert_eq!(notices.len(), 1);
        assert_eq!(
            notices[0].output_preview.contains("AFT restarted at "),
            expect_line
        );
        assert_eq!(
            replay.task(id).unwrap().snapshot(0).secret_restart_notice_at.is_some(),
            expect_line
        );
        replay.detach();
    }
}

#[test]
fn status_replay_filters_same_session_by_project_root() {
    let project_a = tempfile::tempdir().unwrap();
    let project_b = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let session = "shared-session";
    let task_id = "bash-2222222222222222";
    write_running_project_task(storage.path(), project_a.path(), session, task_id);

    let actor_b = BgTaskRegistry::new(Arc::new(Mutex::new(None)));
    assert!(actor_b
        .status(
            task_id,
            session,
            Some(project_b.path()),
            Some(storage.path()),
            1024,
        )
        .is_none());
    assert!(actor_b.task_for_session(task_id, session).is_none());

    let actor_a = BgTaskRegistry::new(Arc::new(Mutex::new(None)));
    let snapshot = actor_a
        .status(
            task_id,
            session,
            Some(project_a.path()),
            Some(storage.path()),
            1024,
        )
        .expect("owning project should replay its task");
    assert_eq!(snapshot.info.status, BgTaskStatus::Running);
}

#[test]
fn replay_merges_disk_task_omitted_by_nonempty_db_result() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let session = "partial-db-replay-session";
    let db_task_id = "bash-1111111111111111";
    let disk_task_id = "bash-2222222222222222";
    let delivered_task_id = "bash-3333333333333333";
    let (registry, db, _) = registry_with_db_and_frames(storage.path());

    write_running_project_task(storage.path(), project.path(), session, db_task_id);
    write_running_project_task(storage.path(), project.path(), session, disk_task_id);
    write_running_project_task(storage.path(), project.path(), session, delivered_task_id);
    let delivered_paths = task_paths(storage.path(), session, delivered_task_id).unwrap();
    let mut delivered = read_task(&delivered_paths.json).unwrap();
    delivered.mark_terminal(BgTaskStatus::Completed, Some(0), None);
    delivered.completion_delivered = true;
    write_task(&delivered_paths.json, &delivered).unwrap();

    let db_paths = task_paths(storage.path(), session, db_task_id).unwrap();
    let db_metadata = read_task(&db_paths.json).unwrap();
    let row = db_metadata.to_bash_task_row("opencode", &db_paths).unwrap();
    crate::db::bash_tasks::upsert_bash_task(&db.lock().unwrap(), &row).unwrap();

    registry.replay_session(storage.path(), session).unwrap();

    assert!(
        registry.task_for_session(disk_task_id, session).is_some(),
        "a replayable disk task omitted from a nonempty DB result must be restored"
    );
    assert!(registry.task_for_session(db_task_id, session).is_some());
    assert!(
        registry
            .task_for_session(delivered_task_id, session)
            .is_none(),
        "a delivered terminal bundle must not be resurrected after DB retirement"
    );
    registry.detach();
}

#[test]
fn project_replay_merges_disk_only_task_from_db_known_project_session() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let db_session = "project-replay-db-session";
    let disk_session = db_session;
    let bind_session = "project-replay-bind-session";
    let db_task_id = "bash-4444444444444444";
    let disk_task_id = "bash-5555555555555555";
    let (registry, db, _) = registry_with_db_and_frames(storage.path());
    // The assertion below claims one pass reaches every session. A duration
    // limit lets a loaded machine stop the scan before it gets there.
    registry.set_project_replay_scan_budget_for_test(
        PROJECT_REPLAY_SCAN_ENTRY_BUDGET,
        Duration::from_secs(60),
    );

    write_running_project_task(storage.path(), project.path(), db_session, db_task_id);
    write_running_project_task(storage.path(), project.path(), disk_session, disk_task_id);
    let db_paths = task_paths(storage.path(), db_session, db_task_id).unwrap();
    let db_metadata = read_task(&db_paths.json).unwrap();
    let row = db_metadata.to_bash_task_row("opencode", &db_paths).unwrap();
    crate::db::bash_tasks::upsert_bash_task(&db.lock().unwrap(), &row).unwrap();

    registry
        .replay_session_for_project(storage.path(), bind_session, project.path())
        .unwrap();

    assert!(registry.task_for_session(db_task_id, db_session).is_some());
    assert!(
        registry
            .task_for_session(disk_task_id, disk_session)
            .is_some(),
        "project replay must merge disk-only tasks from a session identified by its DB rows"
    );
    registry.detach();
}

#[test]
fn project_replay_keeps_delivered_terminal_readable_without_redelivering_it() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let session = "delivered-project-task";
    let task_id = "bash-6666666666666666";
    let (registry, _db, _) = registry_with_db_and_frames(storage.path());
    // This asserts the first pass already decided the delivered bundle is not
    // replayed. A duration limit would defer that decision to a later pass.
    registry.set_project_replay_scan_budget_for_test(
        PROJECT_REPLAY_SCAN_ENTRY_BUDGET,
        Duration::from_secs(60),
    );
    write_running_project_task(storage.path(), project.path(), session, task_id);
    let paths = task_paths(storage.path(), session, task_id).unwrap();
    let mut metadata = read_task(&paths.json).unwrap();
    metadata.mark_terminal(BgTaskStatus::Completed, Some(0), None);
    metadata.completion_delivered = true;
    write_task(&paths.json, &metadata).unwrap();

    registry
        .replay_session_for_project(storage.path(), session, project.path())
        .unwrap();
    assert!(registry.task_for_session(task_id, session).is_none());
    let snapshot = registry
        .status_settled_owned(task_id, session, Some(project.path()), storage.path(), 1024)
        .expect("explicit status can read the delivered bundle");
    assert_eq!(snapshot.info.status, BgTaskStatus::Completed);
    assert!(registry.task_for_session(task_id, session).is_some());
    assert!(registry.drain_completions().is_empty());
    registry.kill(task_id, session).unwrap();
    registry.kill(task_id, session).unwrap();
    assert_eq!(
        registry
            .inner
            .completion_processing_attempts
            .load(Ordering::SeqCst),
        0,
        "a delivered task recovered for status must not be finalized again"
    );
    assert!(registry.drain_completions().is_empty());
    registry.detach();
}

#[cfg(unix)]
#[test]
fn project_replay_parks_failed_session_and_scans_remaining_sessions_in_same_batch() {
    use std::os::unix::fs::PermissionsExt;
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let (registry, _db, _) = registry_with_db_and_frames(storage.path());
    // The batch is expected to reach the healthy session after parking the
    // blocked one. A duration limit could stop the scan in between.
    registry.set_project_replay_scan_budget_for_test(
        PROJECT_REPLAY_SCAN_ENTRY_BUDGET,
        Duration::from_secs(60),
    );
    let blocked_session = "unreadable-project-session";
    let healthy_session = "readable-project-session";
    let healthy_task = "bash-000000000000beef";
    write_running_project_task(
        storage.path(),
        project.path(),
        blocked_session,
        "bash-000000000000feed",
    );
    write_running_project_task(
        storage.path(),
        project.path(),
        healthy_session,
        healthy_task,
    );
    let blocked = session_tasks_dir(storage.path(), blocked_session);
    fs::set_permissions(&blocked, fs::Permissions::from_mode(0o000)).unwrap();
    let batch = registry.replay_session_from_disk_for_project(
        storage.path(),
        project.path(),
        [blocked_session.to_string(), healthy_session.to_string()],
        &HashSet::new(),
        false,
    );
    fs::set_permissions(&blocked, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(
        batch
            .tasks
            .iter()
            .map(|task| task.task_id.as_str())
            .collect::<Vec<_>>(),
        [healthy_task],
        "an unreadable first session must not stop the rest of the current batch"
    );
    assert!(batch.retry_deferred);
    assert!(registry.project_replay_pending(storage.path(), project.path()));
    assert!(registry.project_replay_retry_at().is_some());
    registry.detach();
}

#[test]
fn project_replay_scan_stops_at_budget_reports_and_resumes() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let (registry, db, _) = registry_with_db_and_frames(storage.path());
    registry.set_project_replay_scan_budget_for_test(8, Duration::from_secs(5));

    let mut rows = Vec::new();
    for session_index in 0..12 {
        let session = format!("bounded-project-session-{session_index:02}");
        for task_index in 0..8 {
            let task_id = format!("bash-{:016x}", session_index * 8 + task_index);
            write_running_project_task(storage.path(), project.path(), &session, &task_id);
            if task_index == 0 {
                let paths = task_paths(storage.path(), &session, &task_id).unwrap();
                let metadata = read_task(&paths.json).unwrap();
                rows.push(metadata.to_bash_task_row("opencode", &paths).unwrap());
            }
        }
    }
    let conn = db.lock().unwrap();
    let tx = conn.unchecked_transaction().unwrap();
    for row in rows {
        crate::db::bash_tasks::upsert_bash_task(&tx, &row).unwrap();
    }
    tx.commit().unwrap();
    drop(conn);

    let (_, first_logs) = crate::logging::capture_log_lines(|| {
        registry
            .replay_session_for_project(
                storage.path(),
                "bounded-project-bind-session",
                project.path(),
            )
            .unwrap();
    });
    assert_eq!(
        registry.project_replay_scan_total_examined_for_test(),
        Some(8),
        "the first pass must stop exactly at its iterator budget"
    );
    assert!(
        first_logs.iter().any(|line| {
            line.contains("replay merged ")
                && line.contains("scan incomplete: entry budget, examined 8")
        }),
        "the incomplete scan must be reported: {first_logs:?}"
    );

    let (_, next_logs) = crate::logging::capture_log_lines(|| {
        registry
            .replay_session_for_project(
                storage.path(),
                "bounded-project-bind-session",
                project.path(),
            )
            .unwrap();
    });
    assert_eq!(
        registry.project_replay_scan_total_examined_for_test(),
        Some(16),
        "the following pass must continue from the saved iterator"
    );
    assert!(
        next_logs.iter().any(|line| {
            line.contains("replay merged ")
                && line.contains("scan incomplete: entry budget, examined 8")
        }),
        "the resumed scan must report its incomplete work: {next_logs:?}"
    );

    registry.set_project_replay_scan_budget_for_test(8, Duration::ZERO);
    let (_, time_logs) = crate::logging::capture_log_lines(|| {
        registry
            .replay_session_for_project(
                storage.path(),
                "bounded-project-bind-session",
                project.path(),
            )
            .unwrap();
    });
    assert!(
        time_logs.iter().any(|line| {
            line.contains("replay merged ")
                && line.contains("scan incomplete: time budget, examined 0")
        }),
        "the elapsed-time limit must report its reason: {time_logs:?}"
    );
    registry.detach();
}

fn project_replay_history_fixture(
    storage: &Path,
    project: &Path,
    db: &Arc<crate::db::DbMutex>,
) -> (String, Vec<String>) {
    let session = "shared-history-session";
    for index in 0..4003 {
        let task_id = format!("bash-{index:016x}");
        let paths = task_paths(storage, session, &task_id).unwrap();
        let other_project = storage.join(format!("other-project-{}", index % 170));
        let mut metadata = PersistedTask::starting(
            task_id,
            session.to_string(),
            "finished fixture".to_string(),
            other_project.clone(),
            Some(other_project),
            None,
            true,
            true,
        );
        metadata.mark_terminal(BgTaskStatus::Completed, Some(0), None);
        metadata.completion_delivered = true;
        write_task(&paths.json, &metadata).unwrap();
    }
    // Directory order is filesystem-dependent. Choose the live records from
    // the actual tail, not from lexically high task IDs.
    let ids = fs::read_dir(session_tasks_dir(storage, session))
        .unwrap()
        .filter_map(|entry| {
            let name = entry.unwrap().file_name().into_string().unwrap();
            let id = match name.split_once('.') {
                Some((id, "json")) => id,
                Some(_) => return None,
                None => &name,
            };
            validate_task_id(id).ok().map(|()| id.to_string())
        })
        .collect::<Vec<_>>();
    let live = ids[4000..].to_vec();
    for task_id in &live {
        write_running_project_task(storage, project, session, task_id);
    }
    let conn = db.lock().unwrap();
    let tx = conn.unchecked_transaction().unwrap();
    for task_id in &ids[..3993] {
        let paths = task_paths(storage, session, task_id).unwrap();
        let metadata = read_task(&paths.json).unwrap();
        crate::db::bash_tasks::upsert_bash_task(
            &tx,
            &metadata.to_bash_task_row("opencode", &paths).unwrap(),
        )
        .unwrap();
    }
    tx.commit().unwrap();
    (session.to_string(), live)
}

fn drain_project_replay_fixture(
    registry: &BgTaskRegistry,
    storage: &Path,
    project: &Path,
    session: &str,
    cold: bool,
) -> (Vec<String>, Vec<String>, usize) {
    let mut merged = Vec::new();
    let mut reads = Vec::new();
    for pass in 1..=80 {
        let batch = registry.replay_session_from_disk_for_project(
            storage,
            project,
            [session.to_string()],
            &HashSet::new(),
            false,
        );
        if cold && pass == 1 {
            assert!(
                batch.tasks.is_empty(),
                "live tasks must be beyond the first budget"
            );
            assert_eq!(batch.incomplete_reason, Some("entry budget"));
        }
        reads.extend(batch.bundle_reads);
        merged.extend(batch.tasks.into_iter().map(|task| task.task_id));
        if !registry.project_replay_pending(storage, project) {
            return (merged, reads, pass);
        }
    }
    panic!(
        "project replay did not finish within 80 passes; merged={merged:?}, bundle reads={}",
        reads.len()
    );
}

#[test]
fn project_replay_history_reads_only_unknown_bundles_and_records_them() {
    let storage = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let (registry, db, _) = registry_with_db_and_frames(storage.path());
    let (session, mut live) = project_replay_history_fixture(storage.path(), project.path(), &db);
    // The pass after the drain is expected to restore the live tasks on its
    // own. A duration limit could stop it before reaching their session.
    registry.set_project_replay_scan_budget_for_test(64, Duration::from_secs(60));
    let (mut merged, reads, passes) =
        drain_project_replay_fixture(&registry, storage.path(), project.path(), &session, true);
    let unique = reads.iter().collect::<HashSet<_>>().len();
    eprintln!("fixture: 4000 finished / 170 projects + 3 live; DB owns 3993; passes={passes}, bundle_reads={}, unique={unique}, rescans={}, merged={}", reads.len(), reads.len() - unique, merged.len());
    merged.sort();
    live.sort();
    assert_eq!(
        merged, live,
        "all three late live tasks, and no delivered terminals, must merge"
    );
    assert_eq!(
        reads.len(),
        unique,
        "continuations must never restart the prefix"
    );
    assert_eq!(
        reads.len(),
        10,
        "known DB owners must be filtered before opening bundles"
    );

    let (_, second_reads, second_passes) =
        drain_project_replay_fixture(&registry, storage.path(), project.path(), &session, false);
    eprintln!(
        "second replay: passes={second_passes}, bundle_reads={}",
        second_reads.len()
    );
    assert!(
        second_reads.is_empty(),
        "valid discoveries must be recorded even for foreign projects and delivered terminals"
    );
    registry
        .replay_session_for_project(storage.path(), &session, project.path())
        .unwrap();
    for task_id in &live {
        assert!(
            registry.task_for_session(task_id, &session).is_some(),
            "a late live task must be restored into the registry"
        );
    }
    assert_eq!(
        registry.list(0).len(),
        3,
        "delivered and foreign bundles must not be resurrected"
    );
    assert!(registry.drain_completions().is_empty());
    registry.detach();
}

#[test]
fn project_replay_examined_across_new_binds() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let (registry, db, _) = registry_with_db_and_frames(storage.path());
    registry.inner.persisted_gc_started.store(true, Ordering::SeqCst);
    registry.set_project_replay_scan_budget_for_test(
        PROJECT_REPLAY_SCAN_ENTRY_BUDGET,
        Duration::from_secs(60),
    );

    let conn = db.lock().unwrap();
    let tx = conn.unchecked_transaction().unwrap();
    // More folders than two scan budgets hold, so the first bind needs two
    // continuations.
    for owner in 0..4 {
        let session = format!("replay-history-{owner}");
        for index in 0..300 {
            let task_id = format!("bash-{:016x}", owner * 300 + index);
            let layout = create_task_layout(storage.path(), &session, &task_id).unwrap();
            let mut metadata = PersistedTask::starting(
                task_id,
                session.clone(),
                "fixture".to_string(),
                project.path().to_path_buf(),
                Some(project.path().to_path_buf()),
                None,
                true,
                true,
            );
            if index == 0 {
                metadata.status = BgTaskStatus::Running;
                // This replay-only fixture does not signal the recorded PID.
                metadata.child_pid = Some(std::process::id());
                fs::write(&layout.paths.stdout, "still running\n").unwrap();
                fs::write(&layout.paths.stderr, "").unwrap();
            } else {
                metadata.mark_terminal(BgTaskStatus::Completed, Some(0), None);
                metadata.completion_delivered = true;
            }
            fs::write(&layout.paths.json, serde_json::to_vec(&metadata).unwrap()).unwrap();
            let row = metadata.to_bash_task_row("opencode", &layout.paths).unwrap();
            crate::db::bash_tasks::upsert_bash_task(&tx, &row).unwrap();
        }
    }
    tx.commit().unwrap();
    drop(conn);

    // Measure stable history, not directories still in their timestamp window.
    std::thread::sleep(replay_memo::DIRECTORY_SETTLE_TIME);
    let mut measurements = Vec::new();
    for index in 0..5 {
        let session = format!("ses_basal:codemode:fixture-{index}");
        let before = registry.inner.project_replay_examined.load(Ordering::Relaxed);
        registry
            .replay_session_for_project(storage.path(), &session, project.path())
            .unwrap();
        let initial = registry.inner.project_replay_examined.load(Ordering::Relaxed) - before;
        let mut continuations = 0;
        while registry.project_replay_pending(storage.path(), project.path()) {
            assert!(continuations < 8, "the fixture must finish within its scan budget");
            registry
                .continue_project_replay(storage.path(), &session, project.path(), false)
                .unwrap();
            continuations += 1;
        }
        let total = registry.inner.project_replay_examined.load(Ordering::Relaxed) - before;
        measurements.push((initial, total, continuations));
    }
    eprintln!("1200 task folders; (initial examined, total examined, continuations) per bind: {measurements:?}");
    assert_eq!(measurements[0], (512, 1209, 2));
    assert_eq!(measurements[1..], [(5, 5, 0); 4]);
    registry.detach();
}

#[test]
fn project_replay_recovers_disk_only_bundle_added_after_a_completed_scan() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let (registry, db, _) = registry_with_db_and_frames(storage.path());
    registry.inner.persisted_gc_started.store(true, Ordering::SeqCst);
    registry.set_project_replay_scan_budget_for_test(64, Duration::from_secs(60));

    let owner = "__default__";
    let anchor = "bash-0000000000000001";
    write_running_project_task(storage.path(), project.path(), owner, anchor);
    let paths = task_paths(storage.path(), owner, anchor).unwrap();
    let row = read_task(&paths.json)
        .unwrap()
        .to_bash_task_row("opencode", &paths)
        .unwrap();
    crate::db::bash_tasks::upsert_bash_task(&db.lock().unwrap(), &row).unwrap();

    std::thread::sleep(replay_memo::DIRECTORY_SETTLE_TIME);
    let scan = || {
        registry.replay_session_from_disk_for_project(
            storage.path(),
            project.path(),
            [owner.to_string()],
            &HashSet::new(),
            false,
        )
    };
    assert!(scan().examined > 1, "the first scan must examine the directory");
    assert_eq!(scan().examined, 1, "the next scan must use the memo");

    crate::db::bash_tasks::delete_bash_task(&db.lock().unwrap(), "opencode", owner, anchor)
        .unwrap();
    assert_eq!(scan().bundle_reads, [anchor], "a memo cannot hide a missing row");
    assert_eq!(scan().examined, 1, "the repaired row covers the memo again");

    let late = "bash-0000000000000002";
    let layout = create_task_layout(storage.path(), owner, late).unwrap();
    let mut metadata = PersistedTask::starting(
        late.to_string(),
        owner.to_string(),
        "finished before the database opened".to_string(),
        project.path().to_path_buf(),
        Some(project.path().to_path_buf()),
        None,
        true,
        true,
    );
    metadata.mark_terminal(BgTaskStatus::Completed, Some(0), None);
    let writer_without_db = BgTaskRegistry::default();
    write_task_at(&layout, &metadata).unwrap();
    writer_without_db.dual_write_task(&layout.paths, &metadata);
    assert!(crate::db::bash_tasks::get_bash_task(&db.lock().unwrap(), "opencode", owner, late)
        .unwrap()
        .is_none());

    registry
        .replay_session_for_project(storage.path(), "new-project-session", project.path())
        .unwrap();
    assert!(registry.task_for_session(late, owner).is_some());
    assert!(crate::db::bash_tasks::get_bash_task(&db.lock().unwrap(), "opencode", owner, late)
        .unwrap()
        .is_some());
    registry.detach();
}

#[test]
fn project_replay_backfill_cannot_overwrite_an_existing_row() {
    let storage = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let (registry, db, _) = registry_with_db_and_frames(storage.path());
    let session = "concurrent-backfill-session";
    let task_id = "bash-000000000000feed";
    write_running_project_task(storage.path(), project.path(), session, task_id);
    let paths = task_paths(storage.path(), session, task_id).unwrap();
    let stale = read_task(&paths.json).unwrap();
    let mut current = stale.clone();
    current.mark_terminal(BgTaskStatus::Completed, Some(42), None);
    current.completion_delivered = true;
    crate::db::bash_tasks::upsert_bash_task(
        &db.lock().unwrap(),
        &current.to_bash_task_row("opencode", &paths).unwrap(),
    )
    .unwrap();
    registry.record_replay_discovery(&stale, &paths).unwrap();
    let row =
        crate::db::bash_tasks::get_bash_task(&db.lock().unwrap(), "opencode", session, task_id)
            .unwrap()
            .unwrap();
    assert_eq!(row.status, "completed");
    assert_eq!(row.exit_code, Some(42));
    assert!(row.completion_delivered);
    registry.detach();
}

#[test]
fn project_replay_uses_scheduled_harness_after_root_harness_changes() {
    let storage = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let namespace = storage.path().join("opencode");
    let (registry, db, _) = registry_with_db_and_frames(storage.path());
    registry
        .inner
        .persisted_gc_started
        .store(true, Ordering::SeqCst);
    let session = "scheduled-opencode-replay";
    let task_id = "bash-000000000000c11d";
    write_running_project_task(&namespace, project.path(), session, task_id);
    let paths = task_paths(&namespace, session, task_id).unwrap();
    let mut metadata = read_task(&paths.json).unwrap();
    metadata.harness = Some("opencode".into());
    metadata.child_pid = None;
    metadata.completion_has_env_secrets = Some(false);
    metadata.completion_has_non_ticket_env_secrets = Some(false);
    write_task(&paths.json, &metadata).unwrap();
    fs::write(&paths.exit, "19").unwrap();
    crate::db::bash_tasks::upsert_bash_task(
        &db.lock().unwrap(),
        &metadata.to_bash_task_row("opencode", &paths).unwrap(),
    )
    .unwrap();

    // A later bind changes the shared root's fallback before the queued
    // opencode replay runs. The replay still belongs to its saved harness.
    registry.set_harness(Harness::Runner);
    registry
        .claim_project_replay_batch()
        .unwrap()
        .replay_session_for_project(&namespace, &Harness::Opencode, session, project.path())
        .unwrap();
    let completions = registry.drain_completions_for_session(Some(session));
    assert_eq!(completions.len(), 1);
    assert_eq!(completions[0].task_id, task_id);
    assert_eq!(completions[0].status, BgTaskStatus::Failed);
    assert_eq!(completions[0].exit_code, Some(19));
    assert_eq!(read_task(&paths.json).unwrap().exit_code, Some(19));
    registry.detach();
}

#[test]
fn project_replay_ignores_indexed_tasks_from_other_harnesses() {
    let storage = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let (registry, db, _) = registry_with_db_and_frames(storage.path());
    // The first pass is expected to reach the task directory of this session;
    // a duration limit could postpone it to a later pass.
    registry.set_project_replay_scan_budget_for_test(
        PROJECT_REPLAY_SCAN_ENTRY_BUDGET,
        Duration::from_secs(60),
    );
    let session = "cross-harness-project-session";
    let task_id = "bash-000000000000cafe";
    write_running_project_task(storage.path(), project.path(), session, task_id);
    let paths = task_paths(storage.path(), session, task_id).unwrap();
    let mut metadata = read_task(&paths.json).unwrap();
    metadata.harness = Some("pi".to_string());
    write_task(&paths.json, &metadata).unwrap();
    crate::db::bash_tasks::upsert_bash_task(
        &db.lock().unwrap(),
        &metadata.to_bash_task_row("pi", &paths).unwrap(),
    )
    .unwrap();
    let other_project = tempfile::tempdir().unwrap();
    let other_task = "bash-000000000000dada";
    write_running_project_task(storage.path(), other_project.path(), session, other_task);
    let other_paths = task_paths(storage.path(), session, other_task).unwrap();
    let other = read_task(&other_paths.json).unwrap();
    crate::db::bash_tasks::upsert_bash_task(
        &db.lock().unwrap(),
        &other.to_bash_task_row("pi", &other_paths).unwrap(),
    )
    .unwrap();
    let rows = registry
        .replay_session_from_db(session, Some(project.path()), Some("opencode"))
        .unwrap()
        .unwrap();
    assert_eq!(
        rows.len(),
        0,
        "the DB namespace filter must exclude another harness's project rows"
    );
    registry
        .replay_session_for_project(storage.path(), session, project.path())
        .unwrap();
    assert!(registry.task_for_session(task_id, session).is_none());
    assert!(registry.task_for_session(other_task, session).is_none());

    registry.set_harness(Harness::Pi);
    registry
        .replay_session_for_project(storage.path(), session, project.path())
        .unwrap();
    assert!(registry.task_for_session(task_id, session).is_some());
    assert!(registry.task_for_session(other_task, session).is_none());
    registry.detach();
}

#[test]
fn project_replay_row_query_failure_does_not_skip_db_owned_bundles() {
    let storage = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let (registry, db, _) = registry_with_db_and_frames(storage.path());
    let session = "unreadable-row-project-session";
    let task_id = "bash-000000000000babe";
    write_running_project_task(storage.path(), project.path(), session, task_id);
    let paths = task_paths(storage.path(), session, task_id).unwrap();
    let metadata = read_task(&paths.json).unwrap();
    crate::db::bash_tasks::upsert_bash_task(
        &db.lock().unwrap(),
        &metadata.to_bash_task_row("opencode", &paths).unwrap(),
    )
    .unwrap();
    db.lock()
        .unwrap()
        .execute("UPDATE bash_tasks SET pid = 'unreadable'", [])
        .unwrap();
    let recorded = registry
        .replay_recorded_task_ids(session, &[task_id.to_string()], None)
        .unwrap();
    assert_eq!(recorded.1.unwrap().len(), 1);
    registry.set_project_replay_scan_budget_for_test(1, Duration::from_secs(60));
    registry
        .replay_session_for_project(storage.path(), session, project.path())
        .unwrap();
    for _ in 0..8 {
        if !registry
            .continue_project_replay(storage.path(), session, project.path(), false)
            .unwrap()
        {
            break;
        }
    }
    assert!(
        registry.task_for_session(task_id, session).is_some(),
        "a successful ID lookup must not mask a failed row query"
    );
    registry.detach();
}

#[test]
fn project_replay_continuation_retains_initial_database_exclusions() {
    let storage = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    let session = "retained-exclusion-session";
    let task_id = "bash-000000000000abba";
    write_running_project_task(storage.path(), project.path(), session, task_id);
    registry.set_project_replay_scan_budget_for_test(1, Duration::from_secs(60));
    let initial = registry.replay_session_from_disk_for_project(
        storage.path(),
        project.path(),
        [session.to_string()],
        &HashSet::from([(session.to_string(), task_id.to_string())]),
        false,
    );
    assert!(initial.bundle_reads.is_empty());
    for _ in 0..8 {
        let batch = registry.replay_session_from_disk_for_project(
            storage.path(),
            project.path(),
            std::iter::empty(),
            &HashSet::new(),
            false,
        );
        assert!(
            batch.bundle_reads.is_empty(),
            "initial DB exclusions survive even when a later ownership lookup is unavailable"
        );
        if !registry.project_replay_pending(storage.path(), project.path()) {
            return;
        }
    }
    panic!("continuation did not exhaust the small fixture");
}

#[test]
fn project_replay_failed_recording_is_reported_and_retried() {
    let storage = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let (registry, db, _) = registry_with_db_and_frames(storage.path());
    let session = "recording-failure-session";
    let task_id = "bash-000000000000face";
    write_running_project_task(storage.path(), project.path(), session, task_id);
    db.lock().unwrap().execute_batch(
            "CREATE TRIGGER reject_discovery BEFORE INSERT ON bash_tasks BEGIN SELECT RAISE(FAIL, 'fixture recording refused'); END;"
        ).unwrap();
    // The product's 25 ms time budget can expire on a slow runner after
    // the task is read but before the session directory is exhausted, and
    // a budget stop is reported ahead of the recording failure. A wide
    // time budget keeps each pass checking the recording-failure report.
    registry.set_project_replay_scan_budget_for_test(
        PROJECT_REPLAY_SCAN_ENTRY_BUDGET,
        Duration::from_secs(60),
    );
    for _ in 0..2 {
        let batch = registry.replay_session_from_disk_for_project(
            storage.path(),
            project.path(),
            [session.to_string()],
            &HashSet::new(),
            false,
        );
        assert_eq!(batch.bundle_reads, [task_id]);
        assert_eq!(
            batch.tasks.len(),
            1,
            "a recording failure must not lose the live task"
        );
        assert_eq!(
            batch.incomplete_reason,
            Some("disk task database recording failed")
        );
    }
    db.lock()
        .unwrap()
        .execute_batch("DROP TRIGGER reject_discovery")
        .unwrap();
    let recorded = registry.replay_session_from_disk_for_project(
        storage.path(),
        project.path(),
        [session.to_string()],
        &HashSet::new(),
        false,
    );
    assert_eq!(recorded.bundle_reads, [task_id]);
    assert_eq!(recorded.incomplete_reason, None);
    let next = registry.replay_session_from_disk_for_project(
        storage.path(),
        project.path(),
        [session.to_string()],
        &HashSet::new(),
        false,
    );
    assert!(next.bundle_reads.is_empty());
    registry.detach();
}

#[test]
fn bash_background_replay_prefers_exit_marker_written_during_process_probe() {
    for status in [
        BgTaskStatus::Starting,
        BgTaskStatus::Running,
        BgTaskStatus::Killing,
    ] {
        for (code, expected) in [(0, BgTaskStatus::Completed), (7, BgTaskStatus::Failed)] {
            for delivered in [false, true] {
                let registry = BgTaskRegistry::default();
                let dir = tempfile::tempdir().unwrap();
                let paths = task_paths(dir.path(), "session", &random_slug()).unwrap();
                fs::create_dir_all(&paths.io_dir).unwrap();
                let mut metadata = PersistedTask::starting(
                    paths.task_id.clone(),
                    "session".into(),
                    format!("exit {code}"),
                    dir.path().into(),
                    None,
                    None,
                    true,
                    false,
                );
                metadata.mark_running(u32::MAX, i32::MAX);
                metadata.status = status.clone();
                metadata.completion_delivered = delivered;
                write_task(&paths.json, &metadata).unwrap();
                let probed = std::cell::Cell::new(false);
                registry
                    .rehydrate_resolved_task_with_process_probe(
                        metadata,
                        paths.clone(),
                        "session",
                        |_| {
                            assert!(!probed.replace(true));
                            assert_eq!(read_exit_marker(&paths).unwrap(), None);
                            // The wrapper publishes its status after replay's first
                            // marker read, then exits before the liveness probe.
                            fs::write(&paths.exit, code.to_string()).unwrap();
                            false
                        },
                    )
                    .unwrap();
                assert!(probed.get());
                let task = registry.task(&paths.task_id).unwrap();
                let state = task.lock_state().unwrap();
                assert_eq!(state.metadata.status, expected, "replayed {status:?}");
                assert_eq!(state.metadata.exit_code, Some(code));
                assert_eq!(
                    state.metadata.status_reason.as_deref(),
                    (status == BgTaskStatus::Killing)
                        .then_some("recovered from inconsistent killing state on replay")
                );
                assert_eq!(state.metadata.exit_marker_unavailable, None);
                assert_eq!(state.metadata.completion_delivered, delivered);
                drop(state);
                let persisted = read_task(&paths.json).unwrap();
                assert_eq!(persisted.status, expected);
                assert_eq!(persisted.exit_code, Some(code));
                assert_eq!(
                    read_exit_marker(&paths).unwrap(),
                    Some(ExitMarker::Code(code as i32))
                );
                assert_eq!(
                    registry
                        .drain_completions_for_session(Some("session"))
                        .len(),
                    usize::from(!delivered)
                );
            }
        }
    }
}

#[test]
fn open_card_timeout_survives_replay_with_a_numeric_exit_marker() {
    let dir = tempfile::tempdir().unwrap();
    let paths = task_paths(dir.path(), "session", &random_slug()).unwrap();
    fs::create_dir_all(&paths.io_dir).unwrap();
    let mut metadata = PersistedTask::starting(
        paths.task_id.clone(), "session".into(), "ssh example.com".into(),
        dir.path().into(), None, None, true, false,
    );
    metadata.status = BgTaskStatus::Killing;
    metadata.timeout_waiting_on_local_approval = true;
    let reason = "killed by the `timeout` of 6s you passed (exit 124)";
    metadata.status_reason = Some(reason.into());
    write_task(&paths.json, &metadata).unwrap();
    fs::write(&paths.exit, "255").unwrap();
    let restarted = BgTaskRegistry::default();
    restarted.rehydrate_resolved_task_with_process_probe(metadata, paths.clone(), "session", |_| false).unwrap();
    let persisted = read_task(&paths.json).unwrap();
    assert_eq!(persisted.status, BgTaskStatus::TimedOut);
    assert_eq!(persisted.exit_code, Some(124));
    assert_eq!(persisted.status_reason.as_deref(), Some(reason));
    assert!(persisted.timeout_waiting_on_local_approval);
}

/// A task persisted in `killing` with an empty exit file (the on-disk
/// shape a failed kill left behind) is finished by the next restore.
#[cfg(unix)]
#[test]
fn replay_recovers_task_stuck_in_killing_with_empty_exit_file() {
    let storage = tempfile::tempdir().unwrap();
    let session = "stuck-killing-replay";
    let (task_id, paths, mut metadata) =
        spawn_long_running_then_drop_registry(storage.path(), session);
    let pgid = metadata.pgid.expect("piped task records its process group");
    unsafe {
        libc::killpg(pgid, libc::SIGKILL);
    }
    metadata.status = BgTaskStatus::Killing;
    write_task(&paths.json, &metadata).unwrap();
    assert_eq!(fs::metadata(&paths.exit).unwrap().len(), 0);

    let restarted = BgTaskRegistry::new(Arc::new(Mutex::new(None)));
    test_support::without_named_task_scope(|| restarted.replay_session(storage.path(), session))
        .unwrap();

    let persisted = read_task(&paths.json).unwrap();
    assert_eq!(persisted.status, BgTaskStatus::Killed);
    assert_eq!(
        persisted.status_reason.as_deref(),
        Some("recovered from inconsistent killing state on replay")
    );
    assert_eq!(fs::read_to_string(&paths.exit).unwrap(), "killed");
    let completion = wait_for_pending_completion(&restarted, session, &task_id);
    assert_eq!(completion.status, BgTaskStatus::Killed);
}

fn install_delivered_terminal_with_pending_watch(
    registry: &BgTaskRegistry,
    db: &Arc<crate::db::DbMutex>,
    storage: &Path,
    task_id: &str,
) -> TaskPaths {
    let paths = task_paths(storage, "session", task_id).unwrap();
    let mut metadata = PersistedTask::starting(
        task_id.to_string(),
        "session".to_string(),
        "false".to_string(),
        storage.to_path_buf(),
        Some(storage.to_path_buf()),
        None,
        true,
        true,
    );
    metadata.mark_terminal(BgTaskStatus::Failed, Some(1), None);
    metadata.completion_delivered = true;
    write_task(&paths.json, &metadata).unwrap();
    {
        let conn = db.lock().unwrap();
        crate::db::bash_tasks::upsert_bash_task(
            &conn,
            &metadata.to_bash_task_row("opencode", &paths).unwrap(),
        )
        .unwrap();
        crate::db::bash_watches::upsert_bash_pattern_watch(
            &conn,
            &BashPatternWatchRow {
                harness: "opencode".into(),
                session_id: "session".into(),
                task_id: task_id.into(),
                watch_id: "watch-00000001".into(),
                pattern_kind: "substring".into(),
                pattern: "(fail)".into(),
                once: true,
                created_at: 1,
                stdout_offset: 756_243,
                stderr_offset: 0,
                pty_offset: 0,
                scanning: false,
                pending_match: true,
                match_text: Some("(fail)".into()),
                match_offset: Some(756_237),
                match_context: Some("release output ... (fail)".into()),
                each_line: false,
                match_batch: None,
            },
        )
        .unwrap();
    }
    registry
        .insert_rehydrated_task(metadata, paths.clone(), true)
        .unwrap();
    paths
}

fn replay_store_snapshot(
    storage: &Path,
    conn: &crate::db::TrackedConnection,
) -> (
    BTreeMap<PathBuf, Option<Vec<u8>>>,
    BTreeMap<String, Vec<Vec<rusqlite::types::Value>>>,
) {
    fn walk(root: &Path, dir: &Path, files: &mut BTreeMap<PathBuf, Option<Vec<u8>>>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let relative = path.strip_prefix(root).unwrap().to_path_buf();
            // Compare database contents logically; SQLite rewrites its own
            // pages and journals even when only one task row is deleted.
            if ["aft.db", "aft.db-wal", "aft.db-shm"].contains(&relative.to_str().unwrap()) {
                continue;
            }
            let bytes = if path.is_dir() {
                walk(root, &path, files);
                None
            } else {
                Some(fs::read(&path).unwrap())
            };
            files.insert(relative, bytes);
        }
    }
    let mut files = BTreeMap::new();
    walk(storage, storage, &mut files);
    let tables = conn
            .prepare("SELECT name FROM sqlite_schema WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
    let rows = tables
        .into_iter()
        .map(|table| {
            let mut statement = conn
                .prepare(&format!("SELECT * FROM \"{}\"", table.replace('"', "\"\"")))
                .unwrap();
            let columns = statement.column_count();
            let rows = statement
                .query_map([], |row| {
                    (0..columns)
                        .map(|column| row.get(column))
                        .collect::<rusqlite::Result<Vec<rusqlite::types::Value>>>()
                })
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap();
            (table, rows)
        })
        .collect();
    (files, rows)
}

fn dangling_replay_fixture(
    storage: &Path,
) -> (BgTaskRegistry, Arc<crate::db::DbMutex>, BashTaskRow) {
    let (registry, db, _) = registry_with_db_and_frames(storage);
    registry
        .inner
        .persisted_gc_started
        .store(true, Ordering::SeqCst);
    let task_id = "bash-0000000000000500";
    let paths = task_paths(storage, "session", task_id).unwrap();
    let mut metadata = PersistedTask::starting(
        task_id.into(),
        "session".into(),
        "echo gone".into(),
        storage.to_path_buf(),
        Some(storage.to_path_buf()),
        None,
        true,
        true,
    );
    metadata.started_at = unix_millis().saturating_sub(6 * 60 * 1000);
    let row = metadata.to_bash_task_row("opencode", &paths).unwrap();
    crate::db::bash_tasks::upsert_bash_task(&db.lock().unwrap(), &row).unwrap();
    (registry, db, row)
}

#[test]
fn durability_replay_removes_only_the_dangling_database_row_once() {
    for session_directory_exists in [false, true] {
        let storage = tempfile::tempdir().unwrap();
        let (registry, db, row) = dangling_replay_fixture(storage.path());
        for (harness, session) in [("pi", "session"), ("opencode", "other-session")] {
            let mut other = row.clone();
            other.harness = harness.into();
            other.session_id = session.into();
            crate::db::bash_tasks::upsert_bash_task(&db.lock().unwrap(), &other).unwrap();
        }
        let canary = session_tasks_dir(storage.path(), "other-session");
        fs::create_dir_all(canary.join("unrelated-directory")).unwrap();
        fs::write(canary.join("unrelated-file"), b"keep exactly").unwrap();
        if session_directory_exists {
            let session = session_tasks_dir(storage.path(), "session");
            fs::create_dir_all(&session).unwrap();
            fs::write(session.join("unrelated-file"), b"also keep").unwrap();
        }
        let mut expected = replay_store_snapshot(storage.path(), &db.lock().unwrap());
        let tasks = expected.1.get_mut("bash_tasks").unwrap();
        let count_before = tasks.len();
        tasks.retain(|values| {
            values[0] != rusqlite::types::Value::Text("opencode".into())
                || values[1] != rusqlite::types::Value::Text("session".into())
        });
        assert_eq!(tasks.len(), count_before - 1);

        let (_, first_logs) = crate::logging::capture_log_lines(|| {
            registry.replay_session(storage.path(), "session").unwrap();
        });
        let task_logs = first_logs
            .iter()
            .filter(|line| line.contains(&row.task_id))
            .collect::<Vec<_>>();
        assert_eq!(task_logs.len(), 1, "{first_logs:?}");
        assert!(task_logs[0].starts_with("WARN "), "{first_logs:?}");
        assert!(task_logs[0].contains("source=bash_tasks"));
        assert!(task_logs[0].contains("reaped"));
        assert_eq!(
            replay_store_snapshot(storage.path(), &db.lock().unwrap()),
            expected
        );

        let (_, second_logs) = crate::logging::capture_log_lines(|| {
            registry.replay_session(storage.path(), "session").unwrap();
        });
        assert!(
            second_logs.iter().all(|line| !line.contains(&row.task_id)),
            "{second_logs:?}"
        );
        assert_eq!(
            replay_store_snapshot(storage.path(), &db.lock().unwrap()),
            expected
        );
    }
}

#[test]
fn durability_replay_defers_a_recent_row_awaiting_its_initial_layout() {
    let storage = tempfile::tempdir().unwrap();
    let (registry, db, row) = dangling_replay_fixture(storage.path());
    let mut metadata = PersistedTask::from(row);
    metadata.started_at = unix_millis();
    let paths = task_paths(storage.path(), "session", &metadata.task_id).unwrap();
    crate::db::bash_tasks::upsert_bash_task(
        &db.lock().unwrap(),
        &metadata.to_bash_task_row("opencode", &paths).unwrap(),
    )
    .unwrap();
    let expected = replay_store_snapshot(storage.path(), &db.lock().unwrap());
    let (_, logs) = crate::logging::capture_log_lines(|| {
        registry.replay_session(storage.path(), "session").unwrap();
    });
    let task_logs = logs
        .iter()
        .filter(|line| line.contains(&metadata.task_id))
        .collect::<Vec<_>>();
    assert_eq!(task_logs.len(), 1, "{logs:?}");
    assert!(
        task_logs[0].contains("reason=pending_initial_record"),
        "{logs:?}"
    );
    assert_eq!(
        replay_store_snapshot(storage.path(), &db.lock().unwrap()),
        expected
    );
}

#[test]
fn durability_replay_keeps_dangling_rows_with_dependents() {
    for dependency in ["watch", "view"] {
        let storage = tempfile::tempdir().unwrap();
        let (registry, db, row) = dangling_replay_fixture(storage.path());
        let sql = if dependency == "watch" {
            "INSERT INTO bash_pattern_watches (harness, session_id, task_id, watch_id, pattern_kind, pattern, created_at)
                 VALUES ('opencode', 'session', ?1, 'watch-keep', 'substring', 'keep', 1)"
        } else {
            "INSERT INTO bash_view_records (harness, session_id, task_id, record, row_template_digest, page_template_digest)
                 VALUES ('opencode', 'session', ?1, 'keep', 'row', 'page')"
        };
        db.lock().unwrap().execute(sql, [&row.task_id]).unwrap();
        let expected = replay_store_snapshot(storage.path(), &db.lock().unwrap());
        let (_, logs) = crate::logging::capture_log_lines(|| {
            registry.replay_session(storage.path(), "session").unwrap();
        });
        let task_logs = logs
            .iter()
            .filter(|line| line.contains(&row.task_id))
            .collect::<Vec<_>>();
        assert_eq!(task_logs.len(), 1, "{logs:?}");
        assert!(task_logs[0].starts_with("WARN "), "{logs:?}");
        let counts = if dependency == "watch" {
            "bash_pattern_watches=1 bash_view_records=0"
        } else {
            "bash_pattern_watches=0 bash_view_records=1"
        };
        assert!(task_logs[0].contains(counts), "{logs:?}");
        assert_eq!(
            replay_store_snapshot(storage.path(), &db.lock().unwrap()),
            expected
        );
    }
}

#[test]
fn durability_replay_keeps_a_dangling_row_with_a_live_database_process() {
    let storage = tempfile::tempdir().unwrap();
    let (registry, db, mut row) = dangling_replay_fixture(storage.path());
    // Leave the metadata snapshot without a PID to exercise the independent
    // database liveness check, not just the replayed metadata's process check.
    row.pid = Some(i64::from(std::process::id()));
    row.started_at = unix_millis() as i64;
    crate::db::bash_tasks::upsert_bash_task(&db.lock().unwrap(), &row).unwrap();
    let expected = replay_store_snapshot(storage.path(), &db.lock().unwrap());
    let (_, logs) = crate::logging::capture_log_lines(|| {
        registry.replay_session(storage.path(), "session").unwrap();
    });
    let task_logs = logs
        .iter()
        .filter(|line| line.contains(&row.task_id))
        .collect::<Vec<_>>();
    assert_eq!(task_logs.len(), 1, "{logs:?}");
    assert!(task_logs[0].starts_with("WARN "), "{logs:?}");
    assert!(
        task_logs[0].contains("refusing to quarantine unresolved live"),
        "{logs:?}"
    );
    assert_eq!(
        replay_store_snapshot(storage.path(), &db.lock().unwrap()),
        expected
    );
}

#[test]
fn durability_replay_reports_a_failed_dangling_row_delete_without_success() {
    let storage = tempfile::tempdir().unwrap();
    let (registry, db, row) = dangling_replay_fixture(storage.path());
    db.lock()
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER refuse_task_delete BEFORE DELETE ON bash_tasks
             BEGIN SELECT RAISE(FAIL, 'injected delete failure'); END",
        )
        .unwrap();
    let expected = replay_store_snapshot(storage.path(), &db.lock().unwrap());
    let (_, logs) = crate::logging::capture_log_lines(|| {
        registry.replay_session(storage.path(), "session").unwrap();
    });
    let task_logs = logs
        .iter()
        .filter(|line| line.contains(&row.task_id))
        .collect::<Vec<_>>();
    assert_eq!(task_logs.len(), 1, "{logs:?}");
    assert!(task_logs[0].starts_with("WARN "), "{logs:?}");
    assert!(task_logs[0].contains("injected delete failure"), "{logs:?}");
    assert_eq!(
        replay_store_snapshot(storage.path(), &db.lock().unwrap()),
        expected
    );
}

#[test]
fn durability_replay_quarantines_missing_and_torn_records_with_reasons() {
    let storage = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    let session_dir = session_tasks_dir(storage.path(), "session");
    for (task_id, bytes) in [
        ("bash-0000000000000501", None),
        ("bash-0000000000000502", Some(&b"{"[..])),
        ("bash-0000000000000503", Some(&b""[..])),
    ] {
        let control = session_dir.join(task_id).join("control");
        fs::create_dir_all(&control).unwrap();
        fs::create_dir_all(session_dir.join(task_id).join("io")).unwrap();
        // A finished wrapper proves this is not a concurrent spawn's
        // brief window between mkdir and the initial metadata write.
        fs::write(session_dir.join(task_id).join("io/exit"), b"0").unwrap();
        if let Some(bytes) = bytes {
            fs::write(control.join("metadata.json"), bytes).unwrap();
        }
    }
    assert!(registry
        .replay_session_from_disk(storage.path(), "session")
        .unwrap()
        .is_empty());
    let quarantine = storage
        .path()
        .join("bash-tasks-quarantine")
        .join(crate::backup::hash_session("session"));
    let names: Vec<_> = fs::read_dir(quarantine)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    for (task_id, reason) in [
        ("bash-0000000000000501", "missing_record"),
        ("bash-0000000000000502", "corrupt_record"),
        ("bash-0000000000000503", "corrupt_record"),
    ] {
        assert!(
            !session_dir.join(task_id).exists(),
            "damaged task silently deferred"
        );
        assert!(
            names
                .iter()
                .any(|name| name.contains(task_id) && name.contains(reason)),
            "named quarantine reason missing: {names:?}"
        );
    }
}

/// Task metadata written by a newer build is refused by name. Neither
/// replay nor GC moves it to the invalid-task quarantine: it stays under
/// its original path, byte for byte.
#[test]
fn replay_and_gc_leave_future_schema_task_metadata_in_place() {
    let dir = tempfile::tempdir().unwrap();
    let storage = dir.path();
    let registry = BgTaskRegistry::default();
    let session_dir = session_tasks_dir(storage, "session");
    let task_id = "bash-0000000000000401";
    let control = session_dir.join(task_id).join("control");
    fs::create_dir_all(&control).unwrap();
    let metadata_path = control.join("metadata.json");
    let metadata = serde_json::to_vec_pretty(&serde_json::json!({
        "schema_version": 99,
        "task_id": task_id,
        "shape": "written-by-a-newer-build",
    }))
    .unwrap();
    fs::write(&metadata_path, &metadata).unwrap();
    let old = SystemTime::now() - Duration::from_secs(60 * 60);
    for path in [&metadata_path, &control, &session_dir.join(task_id)] {
        filetime::set_file_mtime(path, filetime::FileTime::from_system_time(old)).unwrap();
    }

    let _ = registry.replay_session(storage, "session");
    let _ = registry.maybe_gc_persisted(storage);

    assert_eq!(
        fs::read(&metadata_path).unwrap(),
        metadata,
        "metadata changed or moved"
    );
    let quarantined = fs::read_dir(storage.join("bash-tasks-quarantine"))
        .map(|sessions| {
            sessions
                .flatten()
                .map(|session| fs::read_dir(session.path()).map_or(0, |e| e.count()))
                .sum::<usize>()
        })
        .unwrap_or(0);
    assert_eq!(quarantined, 0, "a newer task was quarantined as invalid");
    let refusal = crate::persisted_format::refusal_covering(
        crate::persisted_format::PersistedStore::BashTask,
        &metadata_path,
    )
    .expect("refusal recorded for the status surface");
    assert_eq!(refusal.found, 99);
    assert!(refusal
        .to_string()
        .starts_with(crate::persisted_format::CODE));
}

#[test]
fn daemon_configure_replay_delivers_binding_session_without_an_installed_route() {
    let storage = tempfile::tempdir().unwrap();
    let (task_id, _) = insert_terminal_piped_task(
        &BgTaskRegistry::default(),
        &storage,
        "true",
        "recovered\n",
        "",
        false,
    );
    let registry = BgTaskRegistry::default();
    let delivery = Arc::new(RouteDeliverySessions::default());
    delivery.publish(HashSet::from(["another-session"]));
    registry.use_route_delivery_sessions(&delivery);
    registry.replay_session(storage.path(), "session").unwrap();

    assert!(!registry.originating_session_has_live_route("session"));
    let completions = registry.drain_completions_for_session(Some("session"));
    assert_eq!(completions.len(), 1);
    assert_eq!(completions[0].task_id, task_id);
}

#[test]
fn standalone_same_project_multi_session_replay_preserves_earlier_session_delivery() {
    let storage = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let (registry, _db, frames) = registry_with_db_and_frames(storage.path());

    // Session A replays for the project, spawns a watched task, and spawns a completion task.
    registry
        .replay_session_for_project(storage.path(), "session-a", project.path())
        .unwrap();

    let task_watch = registry
        .spawn(
            SpawnPlan::Unsandboxed,
            LONG_RUNNING_COMMAND,
            "session-a".to_string(),
            project.path().to_path_buf(),
            HashMap::new(),
            crate::bash_background::HardKill::After(Duration::from_secs(30)),
            None,
            storage.path().to_path_buf(),
            10,
            true,
            false,
            Some(project.path().to_path_buf()),
        )
        .unwrap();
    registry
        .register_watch(
            task_watch.clone(),
            WatchPattern::Substring("READY".into()),
            true,
        )
        .unwrap();

    let task_comp = registry
        .spawn(
            SpawnPlan::Unsandboxed,
            LONG_RUNNING_COMMAND,
            "session-a".to_string(),
            project.path().to_path_buf(),
            HashMap::new(),
            crate::bash_background::HardKill::After(Duration::from_secs(30)),
            None,
            storage.path().to_path_buf(),
            10,
            true,
            false,
            Some(project.path().to_path_buf()),
        )
        .unwrap();

    // Session B replays for the same project on the shared standalone bridge.
    registry
        .replay_session_for_project(storage.path(), "session-b", project.path())
        .unwrap();

    // Session A's watched task produces matching output.
    let watch_handle = registry.task_for_session(&task_watch, "session-a").unwrap();
    std::fs::OpenOptions::new()
        .append(true)
        .open(&watch_handle.paths.stdout)
        .unwrap()
        .write_all(b"READY\n")
        .unwrap();
    registry.scan_task_watch_output(&watch_handle);

    // Session A's background completion task completes.
    let comp_handle = registry.task_for_session(&task_comp, "session-a").unwrap();
    fs::write(&comp_handle.paths.exit, "0\n").unwrap();
    comp_handle.mark_terminal_now(&mut comp_handle.lock_state().unwrap().metadata);
    comp_handle.lock_state().unwrap().metadata.mark_terminal(
        BgTaskStatus::Completed,
        Some(0),
        None,
    );
    registry
        .post_terminal_transition(&comp_handle, true)
        .unwrap();

    // The completion task was marked terminal while its child is still
    // running, so the descendant sampler finds a survivor and the frame is
    // emitted after its grace period rather than inline.
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let emitted =
            frames.lock().unwrap().iter().any(
                |frame| matches!(frame, PushFrame::BashCompleted(f) if f.task_id == task_comp),
            );
        if emitted || Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }

    let captured = frames.lock().unwrap();
    let pattern_matches = captured
        .iter()
        .filter_map(|frame| match frame {
            PushFrame::BashPatternMatch(frame) => Some(frame),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert!(
        pattern_matches.iter().any(|f| f.task_id == task_watch
            && f.session_id == "session-a"
            && f.match_text == "READY"),
        "session A pattern match must be emitted after session B replay: {pattern_matches:?}"
    );

    let completions = captured
        .iter()
        .filter_map(|frame| match frame {
            PushFrame::BashCompleted(frame) => Some(frame),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert!(
        completions
            .iter()
            .any(|f| f.task_id == task_comp && f.session_id == "session-a"),
        "session A completion must be emitted after session B replay: {completions:?}"
    );
}

/// An ack can reach a registry that does not hold the task (another
/// project root's actor), which marks the aft.db row delivered directly.
/// A snapshot can be captured after the ack's fence drains the pending
/// row but before its SQL update. That snapshot must not undo the ack
/// when it flushes later, or restart replay will deliver a duplicate.
#[cfg(unix)]
#[test]
fn queued_row_snapshot_cannot_undo_a_foreign_registry_ack() {
    let storage = tempfile::tempdir().unwrap();
    let (owner, db, _frames) = registry_with_db_and_frames(storage.path());
    let (task_id, task) =
        insert_terminal_piped_task(&owner, &storage, "echo done", "done\n", "", false);
    owner.write_current_task_row(&task);
    let row = |db: &crate::db::DbMutex| {
        crate::db::bash_tasks::get_bash_task(&db.lock().unwrap(), "opencode", "session", &task_id)
            .unwrap()
            .expect("bash_tasks row")
    };
    assert_eq!(row(&db).status, "completed");
    assert!(!row(&db).completion_delivered);

    // The foreign registry shares aft.db but does not hold the task.
    let foreign = BgTaskRegistry::new(Arc::new(Mutex::new(None)));
    foreign.set_harness(Harness::Opencode);
    foreign.set_db_pool(Arc::clone(&db));

    let (parked_tx, parked_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    *task.db_write_order.before_fenced_change.lock().unwrap() = Some(Box::new(move || {
        parked_tx.send(()).unwrap();
        release_rx.recv_timeout(CHILD_EXIT_LIVENESS_BOUND).unwrap();
    }));
    let ack = {
        let foreign = foreign.clone();
        let task_id = task_id.clone();
        std::thread::spawn(move || foreign.ack_completions_for_session(Some("session"), &[task_id]))
    };
    parked_rx.recv_timeout(CHILD_EXIT_LIVENESS_BOUND).unwrap();
    // The fence holds the flush lock, not the task or JSON-write locks.
    // A live owner can still persist and queue undelivered metadata here.
    let mut queued = DeferredDbWrites::new(&owner, &task);
    {
        let state = task.lock_state().unwrap();
        assert!(!state.metadata.completion_delivered);
        owner
            .persist_task_locked(&task, &state.metadata, &mut queued)
            .unwrap();
    }
    release_tx.send(()).unwrap();
    assert_eq!(ack.join().unwrap(), vec![task_id.clone()]);
    assert!(row(&db).completion_delivered, "ack was not durable");
    drop(queued);

    assert!(
        row(&db).completion_delivered,
        "a snapshot captured before the ack flipped the row back to undelivered"
    );
    assert!(
        PersistedTask::from(row(&db)).completion_delivered,
        "row decoding lost the durable ack"
    );
}

#[cfg(unix)]
#[test]
fn disk_replay_cannot_undo_a_foreign_registry_ack() {
    for project_scoped in [false, true] {
        for prefer_disk in [false, true] {
            let storage = tempfile::tempdir().unwrap();
            let (owner, db, _frames) = registry_with_db_and_frames(storage.path());
            let (task_id, task) =
                insert_terminal_piped_task(&owner, &storage, "echo done", "done\n", "", false);
            {
                let mut queued = DeferredDbWrites::new(&owner, &task);
                let mut state = task.lock_state().unwrap();
                state.metadata.local_fallback_started = prefer_disk;
                owner
                    .persist_task_locked(&task, &state.metadata, &mut queued)
                    .unwrap();
            }
            let foreign = BgTaskRegistry::new(Arc::new(Mutex::new(None)));
            foreign.set_harness(Harness::Opencode);
            foreign.set_db_pool(Arc::clone(&db));
            assert_eq!(
                foreign.ack_completions_for_session(Some("session"), &[task_id.clone()]),
                vec![task_id.clone()]
            );
            assert!(!read_task(&task.paths.json).unwrap().completion_delivered);

            let replay = BgTaskRegistry::new(Arc::new(Mutex::new(None)));
            replay.set_harness(Harness::Opencode);
            replay.set_db_pool(Arc::clone(&db));
            // Keep this replay focused on recovery rather than the detached GC.
            replay
                .inner
                .persisted_gc_started
                .store(true, Ordering::SeqCst);
            if project_scoped {
                // This asserts the first project pass already replayed the task.
                // A duration limit could postpone that to a later pass.
                replay.set_project_replay_scan_budget_for_test(
                    PROJECT_REPLAY_SCAN_ENTRY_BUDGET,
                    Duration::from_secs(60),
                );
                replay
                    .replay_session_for_project(storage.path(), "session", storage.path())
                    .unwrap();
            } else {
                replay.replay_session(storage.path(), "session").unwrap();
            }
            assert!(
                    replay.drain_completions().is_empty(),
                    "durably acked task was replayed: project_scoped={project_scoped}, prefer_disk={prefer_disk}"
                );
            assert!(
                replay
                    .task_for_session(&task_id, "session")
                    .unwrap()
                    .lock_state()
                    .unwrap()
                    .metadata
                    .completion_delivered,
                "rehydration lost the durable ack"
            );
            let checkpoint = crate::db::bash_tasks::get_bash_task(
                &db.lock().unwrap(),
                "opencode",
                "session",
                &task_id,
            )
            .unwrap()
            .unwrap();
            assert!(
                serde_json::from_str::<PersistedTask>(&checkpoint.metadata)
                    .unwrap()
                    .completion_delivered,
                "the DB snapshot must checkpoint the foreign acknowledgement"
            );
            let next_replay = BgTaskRegistry::new(Arc::new(Mutex::new(None)));
            next_replay.set_harness(Harness::Opencode);
            next_replay.set_db_pool(Arc::clone(&db));
            next_replay
                .inner
                .persisted_gc_started
                .store(true, Ordering::SeqCst);
            next_replay
                .replay_session_for_project(storage.path(), "session", storage.path())
                .unwrap();
            assert!(
                next_replay.task_for_session(&task_id, "session").is_none(),
                "an already checkpointed terminal must not be rehydrated again"
            );
            assert!(next_replay.drain_completions().is_empty());
        }
    }
}

#[test]
fn project_replay_checkpoints_acknowledgement_from_the_recorded_harness() {
    let storage = tempfile::tempdir().unwrap();
    let (owner, db, _) = registry_with_db_and_frames(storage.path());
    owner.set_harness(Harness::Pi);
    let (task_id, task) =
        insert_terminal_piped_task(&owner, &storage, "echo done", "done\n", "", false);
    {
        let mut queued = DeferredDbWrites::new(&owner, &task);
        let mut state = task.lock_state().unwrap();
        state.metadata.harness = Some("pi".to_string());
        owner
            .persist_task_locked(&task, &state.metadata, &mut queued)
            .unwrap();
    }
    let foreign = BgTaskRegistry::default();
    foreign.set_harness(Harness::Pi);
    foreign.set_db_pool(Arc::clone(&db));
    assert_eq!(
        foreign.ack_completions_for_session(Some("session"), &[task_id.clone()]),
        [task_id.clone()]
    );

    let replay = BgTaskRegistry::default();
    replay.set_harness(Harness::Opencode);
    replay.set_db_pool(Arc::clone(&db));
    replay
        .inner
        .persisted_gc_started
        .store(true, Ordering::SeqCst);
    // This expects a single pass to reach the task and record the foreign
    // acknowledgement. A duration limit could postpone it to a later pass.
    replay.set_project_replay_scan_budget_for_test(
        PROJECT_REPLAY_SCAN_ENTRY_BUDGET,
        Duration::from_secs(60),
    );
    replay
        .replay_session_for_project(storage.path(), "session", storage.path())
        .unwrap();
    assert!(replay.drain_completions().is_empty());
    let untouched =
        crate::db::bash_tasks::get_bash_task(&db.lock().unwrap(), "pi", "session", &task_id)
            .unwrap()
            .unwrap();
    assert!(untouched.completion_delivered);
    assert!(
        !serde_json::from_str::<PersistedTask>(&untouched.metadata)
            .unwrap()
            .completion_delivered,
        "another harness must not rewrite the task's acknowledgement snapshot"
    );

    replay.set_harness(Harness::Pi);
    replay
        .replay_session_for_project(storage.path(), "session", storage.path())
        .unwrap();
    assert!(replay.drain_completions().is_empty());
    let checkpoint =
        crate::db::bash_tasks::get_bash_task(&db.lock().unwrap(), "pi", "session", &task_id)
            .unwrap()
            .unwrap();
    assert!(
        serde_json::from_str::<PersistedTask>(&checkpoint.metadata)
            .unwrap()
            .completion_delivered
    );
    assert!(replay
        .replay_session_from_db("session", Some(storage.path()), Some("pi"))
        .unwrap()
        .unwrap()
        .is_empty());
}

#[test]
fn replay_session_batch_restores_all_disk_tasks_when_aft_db_is_unreadable() {
    let storage = tempfile::tempdir().unwrap();
    let (owner, db, _frames) = registry_with_db_and_frames(storage.path());
    let task_ids = (0..3)
        .map(|index| {
            insert_terminal_piped_task(
                &owner,
                &storage,
                &format!("echo task {index}"),
                &format!("task {index}\n"),
                "",
                false,
            )
            .0
        })
        .collect::<Vec<_>>();

    // Make both the initial task-list query and the acknowledgement reads fail.
    db.lock()
        .unwrap()
        .execute_batch("DROP TABLE bash_tasks")
        .unwrap();

    let replay = BgTaskRegistry::new(Arc::new(Mutex::new(None)));
    replay.set_harness(Harness::Opencode);
    replay.set_db_pool(db);
    replay
        .inner
        .persisted_gc_started
        .store(true, Ordering::SeqCst);

    let (_, logs) = crate::logging::capture_log_lines(|| {
        replay
            .replay_session(storage.path(), "session")
            .expect("unreadable database must not stop disk replay");
    });

    let fallback_warnings = logs
        .iter()
        .filter(|line| {
            line.contains("falling back to disk without durable completion acknowledgements")
        })
        .collect::<Vec<_>>();
    assert_eq!(fallback_warnings.len(), 1, "{logs:?}");
    assert!(fallback_warnings[0].contains("no such table: bash_tasks"));
    assert!(
        logs.iter()
            .all(|line| !line.contains("completion acknowledgement lookup failed")),
        "replay retried the unreadable database for each task: {logs:?}"
    );

    for task_id in task_ids {
        assert!(
            replay.task_for_session(&task_id, "session").is_some(),
            "disk task was not restored: {task_id}"
        );
        assert!(
            replay
                .pending_completions_for_session("session")
                .iter()
                .any(|completion| completion.task_id == task_id),
            "pending completion was not queued: {task_id}"
        );
    }
}

/// A daemon restart replays every project root at once, and each root's
/// registry asks for a persisted-task GC of the one shared storage root.
/// One sweep must serve them all, and it must ask aft.db about recorded
/// processes once per session rather than once per task: every such
/// query takes the process-wide aft.db mutex.
#[cfg(unix)]
#[test]
fn restart_replay_of_many_registries_runs_one_batched_persisted_gc() {
    const REGISTRIES: usize = 8;
    const SESSIONS: usize = 6;
    const TASKS_PER_SESSION: usize = 5;

    let dir = tempfile::tempdir().unwrap();
    let storage = dir.path();
    let db = Arc::new(crate::db::DbMutex::new(
        crate::db::open(&storage.join("aft.db")).expect("open test DB"),
    ));
    let old = SystemTime::now()
        .checked_sub(Duration::from_secs(25 * 60 * 60))
        .unwrap();
    let mut fixtures = Vec::new();
    for session in 0..SESSIONS {
        let session_id = format!("session-{session}");
        for task in 0..TASKS_PER_SESSION {
            let task_id = format!("bash-{:016x}", session * 100 + task);
            let paths = task_paths(storage, &session_id, &task_id).unwrap();
            let starting = PersistedTask::starting(
                task_id.clone(),
                session_id.clone(),
                "gc-herd-canary".to_string(),
                storage.to_path_buf(),
                Some(storage.to_path_buf()),
                None,
                true,
                false,
            );
            // Delivered and old enough to delete, with no process in the
            // JSON; the aft.db row records a live one (this process, which
            // the GC only probes), so every task reaches the database
            // check and survives every sweep.
            let mut terminal = starting.clone();
            terminal.mark_terminal(BgTaskStatus::Completed, Some(0), None);
            terminal.completion_delivered = true;
            write_task(&paths.json, &terminal).unwrap();
            fs::write(&paths.stdout, b"").unwrap();
            fs::write(&paths.stderr, b"").unwrap();
            filetime::set_file_mtime(&paths.json, filetime::FileTime::from_system_time(old))
                .unwrap();
            let mut running = starting;
            running.mark_running(std::process::id(), std::process::id() as i32);
            crate::db::bash_tasks::upsert_bash_task(
                &db.lock().unwrap(),
                &running.to_bash_task_row("opencode", &paths).unwrap(),
            )
            .unwrap();
            fixtures.push(paths);
        }
    }

    let registries: Vec<BgTaskRegistry> = (0..REGISTRIES)
        .map(|_| {
            let registry = BgTaskRegistry::new(Arc::new(Mutex::new(None)));
            registry.set_harness(Harness::Opencode);
            registry.set_db_pool(Arc::clone(&db));
            registry
        })
        .collect();
    let barrier = Arc::new(std::sync::Barrier::new(REGISTRIES));
    let replays: Vec<_> = registries
        .iter()
        .enumerate()
        .map(|(index, registry)| {
            let registry = registry.clone();
            let barrier = Arc::clone(&barrier);
            let storage = storage.to_path_buf();
            std::thread::spawn(move || {
                barrier.wait();
                registry
                    .replay_session(&storage, &format!("replay-{index}"))
                    .unwrap();
            })
        })
        .collect();
    for replay in replays {
        replay.join().unwrap();
    }
    let deadline = Instant::now() + Duration::from_secs(30);
    while registries
        .iter()
        .any(|registry| registry.persisted_gc_thread().is_none())
    {
        assert!(
            Instant::now() < deadline,
            "a replay's persisted GC never finished"
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    let sweeps: u64 = registries
        .iter()
        .map(|registry| registry.inner.persisted_gc_runs.load(Ordering::SeqCst))
        .sum();
    let queries: u64 = registries
        .iter()
        .map(|registry| registry.inner.gc_db_liveness_queries.load(Ordering::SeqCst))
        .sum();
    eprintln!(
            "restart replay of {REGISTRIES} registries over {SESSIONS} sessions x {TASKS_PER_SESSION} tasks: {sweeps} GC sweeps, {queries} aft.db liveness queries"
        );
    for registry in &registries {
        assert_eq!(
            registry.persisted_gc_thread().as_deref(),
            Some("aft-bash-task-gc")
        );
        registry.shutdown();
    }
    assert!(
        fixtures.iter().all(|paths| paths.json.exists()),
        "GC deleted a task whose aft.db row records a live process"
    );
    assert_eq!(sweeps, 1, "one sweep must serve every registry");
    assert_eq!(
        queries, SESSIONS as u64,
        "the sweep must ask aft.db once per session"
    );
}

/// Run `action` while every open of task metadata on this thread fails the way
/// it does when the process has no file descriptors left.
#[cfg(unix)]
fn with_unreadable_task_records<T>(action: impl FnOnce() -> T) -> T {
    crate::pinned_dir::with_openat_file_hook(
        Box::new(|_, name, _| {
            name.as_encoded_bytes()
                .ends_with(b".json")
                .then(|| Err(std::io::Error::from_raw_os_error(libc::EMFILE)))
        }),
        action,
    )
}

/// One read of a finished task's record fails while AFT restarts. The record
/// is intact, so the next replay must still find the task and its completion.
#[cfg(unix)]
#[test]
fn replay_keeps_a_finished_task_whose_record_could_not_be_read_once() {
    for known_to_database in [false, true] {
        let storage = tempfile::tempdir().unwrap();
        let (owner, db, _) = registry_with_db_and_frames(storage.path());
        let (task_id, task) = if known_to_database {
            insert_terminal_piped_task(&owner, &storage, "true", "done\n", "", false)
        } else {
            let unindexed = BgTaskRegistry::default();
            insert_terminal_piped_task(&unindexed, &storage, "true", "done\n", "", false)
        };
        drop(task);
        drop(owner);
        let restart = || {
            let registry = BgTaskRegistry::default();
            registry.set_harness(Harness::Opencode);
            if known_to_database {
                registry.set_db_pool(Arc::clone(&db));
            }
            registry
                .inner
                .persisted_gc_started
                .store(true, Ordering::SeqCst);
            registry.replay_session(storage.path(), "session").unwrap();
            registry
        };
        with_unreadable_task_records(|| assert!(restart().task(&task_id).is_none()));
        let completions = restart().drain_completions_for_session(Some("session"));
        assert_eq!(
            completions.len(),
            1,
            "known to the database: {known_to_database}"
        );
        assert_eq!(completions[0].task_id, task_id);
        assert!(!storage.path().join("bash-tasks-quarantine").exists());
    }
}

/// The sweep must not undo what replay kept. Only a record that has stayed
/// unreadable for the whole undelivered-result retention is set aside.
#[cfg(unix)]
#[test]
fn gc_quarantines_an_unreadable_record_only_after_the_undelivered_retention() {
    let storage = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    let (_, task) =
        insert_terminal_piped_task(&registry, &storage, "true", "done\n", "", false);
    let record = &task.paths.json;
    let age = |days: u64| {
        let at = SystemTime::now() - Duration::from_secs(days * 24 * 60 * 60);
        filetime::set_file_mtime(record, filetime::FileTime::from_system_time(at)).unwrap();
    };
    age(6);
    with_unreadable_task_records(|| registry.maybe_gc_persisted(storage.path()).unwrap());
    assert!(record.exists());
    age(8);
    with_unreadable_task_records(|| registry.maybe_gc_persisted(storage.path()).unwrap());
    assert!(!record.exists());
}

/// Rows outlive their folders by weeks. A scan asks the database only about
/// the names it finds in the folder, and a scan that finds neither the folder
/// nor any task row changed since the last one asks nothing.
#[test]
fn project_replay_asks_only_for_names_in_the_folder_and_only_after_a_change() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let (registry, db, _) = registry_with_db_and_frames(storage.path());
    let owner = "busy-session";
    let in_folder = PROJECT_REPLAY_LOOKUP_GROUP + 5;
    let task_name = |index: usize| format!("bash-{index:016x}");
    for index in 0..in_folder * 3 {
        let task_id = task_name(index);
        write_running_project_task(storage.path(), project.path(), owner, &task_id);
        let paths = task_paths(storage.path(), owner, &task_id).unwrap();
        // Finished: a restored running task that is past its time limit is
        // killed, and this fixture names the test process as its child.
        let mut metadata = read_task(&paths.json).unwrap();
        metadata.mark_terminal(BgTaskStatus::Completed, Some(0), None);
        metadata.completion_delivered = true;
        metadata.child_pid = None;
        write_task(&paths.json, &metadata).unwrap();
        let row = metadata.to_bash_task_row("opencode", &paths).unwrap();
        crate::db::bash_tasks::upsert_bash_task(&db.lock().unwrap(), &row).unwrap();
        // Two thirds of the rows have no folder any more.
        if index >= in_folder {
            fs::remove_file(&paths.json).unwrap();
            for left in [&paths.stdout, &paths.stderr] {
                let _ = fs::remove_file(left);
            }
        }
    }
    // Small batches, so that names wait for their lookup across batches.
    registry.set_project_replay_scan_budget_for_test(64, Duration::from_secs(60));
    std::thread::sleep(replay_memo::DIRECTORY_SETTLE_TIME);
    let scan = || {
        let before = registry
            .inner
            .project_replay_names_asked
            .load(Ordering::Relaxed);
        let mut read = Vec::new();
        loop {
            let batch = registry.replay_session_from_disk_for_project(
                storage.path(),
                project.path(),
                [owner.to_string()],
                &HashSet::new(),
                false,
            );
            read.extend(batch.bundle_reads);
            if !registry.project_replay_pending(storage.path(), project.path()) {
                break;
            }
        }
        let asked = registry
            .inner
            .project_replay_names_asked
            .load(Ordering::Relaxed)
            - before;
        (asked, read)
    };
    assert_eq!(scan(), (in_folder, vec![]), "each name in the folder, once");

    // Other tests in this process may write task rows of their own, which
    // counts as a change. Only an unchanged stamp promises silence.
    let quiet = (0..200).any(|_| {
        let revision = crate::db::bash_tasks::store_revision();
        let (asked, read) = scan();
        assert_eq!(read, Vec::<String>::new());
        crate::db::bash_tasks::store_revision() == revision && asked == 0
    });
    assert!(quiet, "an unchanged folder with unchanged rows asks nothing");

    let missing = task_name(3);
    crate::db::bash_tasks::delete_bash_task(
        &db.lock().unwrap(),
        "opencode",
        owner,
        &missing,
    )
    .unwrap();
    assert_eq!(scan().1, [missing], "a deleted row is noticed");
    registry.detach();
}

/// The lookup by name seeks each name in the key of the table instead of
/// walking all rows of the session.
#[test]
fn recorded_task_ids_are_found_by_their_key() {
    let storage = tempfile::tempdir().unwrap();
    let (registry, db, _) = registry_with_db_and_frames(storage.path());
    let plan: String = db
        .lock()
        .unwrap()
        .query_row(
            "EXPLAIN QUERY PLAN SELECT task_id FROM bash_tasks
             WHERE harness = ? AND session_id = ? AND task_id IN (?, ?)",
            ["opencode", "session", "bash-1", "bash-2"],
            |row| row.get(3),
        )
        .unwrap();
    assert!(
        plan.contains("harness=? AND session_id=? AND task_id=?"),
        "{plan}"
    );
    registry.detach();
}
