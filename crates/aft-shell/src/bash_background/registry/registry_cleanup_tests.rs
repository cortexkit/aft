// Persisted sweeps and terminal task or scratch removal tests.

#[test]
fn persisted_gc_removes_existing_empty_task_and_quarantine_sessions() {
    let storage = tempfile::tempdir().unwrap();
    let task_session = storage.path().join("bash-tasks").join("empty-task-session");
    let quarantine_session = storage
        .path()
        .join("bash-tasks-quarantine")
        .join("empty-quarantine-session");
    std::fs::create_dir_all(&task_session).unwrap();
    std::fs::create_dir_all(&quarantine_session).unwrap();

    super::BgTaskRegistry::default()
        .maybe_gc_persisted(storage.path())
        .unwrap();

    assert!(
        !task_session.exists(),
        "persisted GC left an empty task session"
    );
    assert!(
        !quarantine_session.exists(),
        "quarantine GC left an empty quarantine session"
    );
}

#[cfg(unix)]
#[test]
fn persisted_gc_keeps_an_empty_session_pinned_by_a_live_task() {
    let registry = super::BgTaskRegistry::default();
    let storage = tempfile::tempdir().unwrap();
    let task_id = "bash-0000000000000042".to_string();
    let layout =
        super::super::persistence::create_task_layout(storage.path(), "live-session", &task_id)
            .unwrap();
    let mut metadata = super::PersistedTask::starting(
        task_id.clone(),
        "live-session".into(),
        "sleep 60".into(),
        storage.path().to_path_buf(),
        Some(storage.path().to_path_buf()),
        None,
        true,
        false,
    );
    metadata.status = super::BgTaskStatus::Running;
    super::super::persistence::write_task(&layout.paths.json, &metadata).unwrap();
    registry
        .insert_rehydrated_task(metadata, layout.paths.clone(), true)
        .unwrap();
    let task = registry.task_for_session(&task_id, "live-session").unwrap();
    let session_dir = task.paths.session_dir.clone();
    std::fs::remove_dir_all(&task.paths.dir).unwrap();

    registry.maybe_gc_persisted(storage.path()).unwrap();

    assert!(
        session_dir.exists(),
        "GC removed a session pinned by a live task"
    );
    assert!(registry
        .task_for_session(&task_id, "live-session")
        .is_some());
}

#[test]
#[cfg(unix)]
fn bash_background_terminal_temp_cleanup_waits_for_db_hint() {
    let registry = BgTaskRegistry::default();
    let dir = tempfile::tempdir().unwrap();
    let (_, task) = insert_terminal_piped_task(&registry, &dir, "true", "", "", false);
    let scratch = crate::sandbox_spawn::create_task_temp_dir(&task.paths.io_dir).unwrap();
    {
        let mut state = task.lock_state().unwrap();
        state.metadata.sandbox_temp_dir = Some(scratch.clone());
        write_task(&task.paths.json, &state.metadata).unwrap();
    }
    let job = Arc::new(crate::bash_db_hints::HintJob::new(
        "sqlite3 store.db 'SELECT substrate FROM tasks'",
        dir.path(),
        &HashMap::new(),
        &SpawnPlan::Unsandboxed,
        true,
    ));
    registry
        .inner
        .db_hint_jobs
        .lock()
        .unwrap()
        .insert(task.task_id.clone(), (Arc::downgrade(&task), job.clone()));
    assert!(!registry.cleanup_terminal_task_temp(&task).unwrap());
    assert!(task.lock_state().unwrap().temp_cleanup.is_none());

    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let hint = std::thread::spawn(move || {
        job.finish_with_output(
            || {
                entered_tx.send(()).unwrap();
                release_rx.recv_timeout(Duration::from_secs(60)).unwrap();
                "no such column: substrate"
            },
            Some(1),
        );
    });
    entered_rx.recv_timeout(Duration::from_secs(30)).unwrap();
    assert!(!registry.cleanup_terminal_task_temp(&task).unwrap());
    assert!(task.lock_state().unwrap().temp_cleanup.is_none());
    assert!(scratch.exists(), "in-flight hint lost its launch sandbox");
    release_tx.send(()).unwrap();
    hint.join().unwrap();
    wait_for_task_temp_cleanup(&registry, &task);
    assert!(!scratch.exists(), "finished hint leaked task scratch");
    assert!(!scratch.with_extension("owner").exists());
}

/// The optional SQLite schema probe for one finished task runs off the
/// shared watchdog: while that probe is held, another task's exit is still
/// observed and its completion delivered. The held task publishes its own
/// completion notice once its probe returns.
#[test]
#[cfg(unix)]
fn held_db_hint_probe_does_not_delay_another_tasks_completion() {
    let registry = BgTaskRegistry::default();
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    fs::write(root.join("store.db"), b"").unwrap();
    let (ran, probing, release) = (root.join("ran"), root.join("probing"), root.join("release"));
    let sqlite = root.join("sqlite3");
    // The first run is the command (a schema miss); the second is the probe,
    // which announces itself and waits for the test to release it.
    crate::executable_cache::write_executable(
            &sqlite,
            format!(
                "#!/bin/sh\nif [ ! -e '{ran}' ]; then : > '{ran}'; echo 'Error: in prepare, no such column: missing' >&2; exit 1; fi\n: > '{probing}'\n{gate}\nexit 1\n",
                ran = ran.display(),
                probing = probing.display(),
                gate = crate::test_gate::gate(&format!("'{}'", release.display()), "sleep 0.02"),
            )
            .as_bytes(),
        )
        .unwrap();
    let spawn = |command: &str| {
        registry
            .spawn(
                SpawnPlan::Unsandboxed,
                command,
                "session".into(),
                root.clone(),
                HashMap::new(),
                super::super::HardKill::Default,
                None,
                root.clone(),
                8,
                true,
                false,
                Some(root.clone()),
            )
            .unwrap()
    };
    let slow = spawn(&format!(
        "'{}' store.db 'SELECT missing FROM tasks'",
        sqlite.display()
    ));
    // This task ends only once the other task's probe is running.
    let other = spawn(&format!(
        "{}; echo other-done",
        crate::test_gate::gate(&format!("'{}'", probing.display()), "sleep 0.02")
    ));
    let mut delivered = Vec::new();
    let mut wait_for = |task_id: &str, failure: &str| {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !delivered
            .iter()
            .any(|notice: &BgCompletion| notice.task_id == task_id)
        {
            assert!(Instant::now() < deadline, "{failure}");
            delivered.extend(registry.drain_completions());
            std::thread::sleep(Duration::from_millis(10));
        }
        delivered
            .iter()
            .map(|notice| notice.task_id.clone())
            .collect::<Vec<_>>()
    };
    let seen = wait_for(&other, "a held probe delayed another task's completion");
    assert!(probing.exists());
    assert!(!seen.contains(&slow), "published before its probe returned");
    fs::write(&release, b"").unwrap();
    wait_for(
        &slow,
        "the probed task never published after its probe returned",
    );
}

#[test]
#[cfg(unix)]
fn bash_background_terminal_temp_cleanup_does_not_delay_notice_or_hold_lock() {
    let registry = BgTaskRegistry::default();
    let dir = tempfile::tempdir().unwrap();
    let (_, task) = insert_terminal_piped_task(&registry, &dir, "true", "done", "", false);
    let scratch = crate::sandbox_spawn::create_task_temp_dir(&task.paths.io_dir).unwrap();
    {
        let mut state = task.lock_state().unwrap();
        state.metadata.sandbox_temp_dir = Some(scratch.clone());
        // Already past its retention time, so the exit itself deletes it.
        state.metadata.sandbox_temp_delete_at = Some(0);
        write_task(&task.paths.json, &state.metadata).unwrap();
    }
    let (entered, release) = super::super::temp_cleanup::block_removal(&scratch);
    let (finished_tx, finished_rx) = std::sync::mpsc::channel();
    let publishing = registry.clone();
    let publishing_task = task.clone();
    let publisher = std::thread::spawn(move || {
        let result = publishing.post_terminal_transition(&publishing_task, true);
        finished_tx.send(result).unwrap();
    });
    entered.recv_timeout(Duration::from_secs(30)).unwrap();
    finished_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("terminal notice waited for scratch removal")
        .unwrap();
    assert!(
        task.state.try_lock().is_ok(),
        "scratch removal held task lock"
    );
    let completions = registry.drain_completions_for_session(Some("session"));
    assert_eq!(completions.len(), 1);
    assert_eq!(completions[0].task_id, task.task_id);
    assert_eq!(
        registry.ack_completions_for_session(Some("session"), &[task.task_id.clone()]),
        vec![task.task_id.clone()]
    );
    registry.cleanup_finished(Duration::ZERO);
    assert!(
        task.paths.json.exists(),
        "pending scratch lost its task record"
    );
    assert_eq!(
        read_task(&task.paths.json).unwrap().sandbox_temp_dir,
        Some(scratch.clone())
    );
    assert!(scratch.exists());
    drop(release);
    publisher.join().unwrap();
    wait_for_task_temp_cleanup(&registry, &task);
    assert!(!scratch.exists());
    assert!(!scratch.with_extension("owner").exists());
    registry.cleanup_finished(Duration::ZERO);
    assert!(!task.paths.json.exists());
}

#[test]
#[cfg(unix)]
fn bash_background_terminal_temp_cleanup_does_not_block_watchdog_timeouts() {
    let registry = BgTaskRegistry::default();
    let dir = tempfile::tempdir().unwrap();
    let (_, task) = insert_terminal_piped_task(&registry, &dir, "true", "", "", false);
    let scratch = crate::sandbox_spawn::create_task_temp_dir(&task.paths.io_dir).unwrap();
    {
        let mut state = task.lock_state().unwrap();
        state.metadata.sandbox_temp_dir = Some(scratch.clone());
        // Already past its retention time, so the watchdog deletes it.
        state.metadata.sandbox_temp_delete_at = Some(0);
        write_task(&task.paths.json, &state.metadata).unwrap();
    }
    let (entered, release) = super::super::temp_cleanup::block_removal(&scratch);
    registry
        .inner
        .watchdog_tasks
        .lock()
        .unwrap()
        .insert(task.task_id.clone(), task.clone());
    registry.start_watchdog();
    entered.recv_timeout(Duration::from_secs(30)).unwrap();

    let other = BgTaskRegistry::default();
    let other_dir = tempfile::tempdir().unwrap();
    let id = other
        .spawn(
            SpawnPlan::Unsandboxed,
            "sleep 30",
            "session".into(),
            other_dir.path().into(),
            HashMap::new(),
            super::super::HardKill::After(Duration::from_millis(100)),
            None,
            other_dir.path().into(),
            1,
            true,
            false,
            Some(other_dir.path().into()),
        )
        .unwrap();
    let other_task = other.task(&id).unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    while !other_task.is_terminal() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    let status = other_task.lock_state().unwrap().metadata.status.clone();
    if !status.is_terminal() {
        other.kill(&id, "session").unwrap();
    }
    assert_eq!(
        status,
        BgTaskStatus::TimedOut,
        "watchdog timeout waited for scratch removal"
    );
    assert!(scratch.exists(), "removal hook did not stay blocked");
    drop(release);
    wait_for_task_temp_cleanup(&registry, &task);
    assert!(!scratch.exists());
}

/// Drive scratch cleanup to completion with the clock past any retention
/// time, the way the watchdog finishes it once the delete time is due.
#[cfg(unix)]
fn wait_for_task_temp_cleanup(registry: &BgTaskRegistry, task: &BgTask) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        if registry
            .cleanup_terminal_task_temp_at(task, u64::MAX)
            .unwrap()
        {
            assert!(read_task(&task.paths.json)
                .unwrap()
                .sandbox_temp_dir
                .is_none());
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("task scratch cleanup did not finish");
}

#[test]
#[cfg(unix)]
fn bash_background_terminal_temp_cleanup_keeps_record_during_persisted_gc() {
    let registry = BgTaskRegistry::default();
    let dir = tempfile::tempdir().unwrap();
    let (_, task) = insert_terminal_piped_task(&registry, &dir, "true", "", "", false);
    let scratch = crate::sandbox_spawn::create_task_temp_dir(&task.paths.io_dir).unwrap();
    {
        let mut state = task.lock_state().unwrap();
        state.metadata.sandbox_temp_dir = Some(scratch.clone());
        // Already past its retention time, so cleanup starts the deletion.
        state.metadata.sandbox_temp_delete_at = Some(0);
        state.metadata.completion_delivered = true;
        write_task(&task.paths.json, &state.metadata).unwrap();
    }
    let (entered, release) = super::super::temp_cleanup::block_removal(&scratch);
    assert!(!registry.cleanup_terminal_task_temp(&task).unwrap());
    entered.recv_timeout(Duration::from_secs(30)).unwrap();
    filetime::set_file_mtime(
        &task.paths.json,
        filetime::FileTime::from_unix_time((unix_millis() / 1000) as i64 - 2 * 24 * 3600, 0),
    )
    .unwrap();
    assert_eq!(
        registry.maybe_gc_persisted(dir.path()).unwrap(),
        0,
        "persisted GC deleted a record with pending scratch removal"
    );
    assert!(task.paths.json.exists());
    assert!(scratch.exists());
    let collector = BgTaskRegistry::default();
    assert_eq!(collector.maybe_gc_persisted(dir.path()).unwrap(), 0);
    let task_id = task.task_id.clone();
    let record = task.paths.json.clone();
    drop(task);
    drop(registry);
    assert_eq!(
        collector.maybe_gc_persisted(dir.path()).unwrap(),
        0,
        "unloaded registry lost its pending scratch ownership"
    );
    drop(release);
    let deadline = Instant::now() + Duration::from_secs(15);
    while task_db_write_order_is_live("session", &task_id) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!task_db_write_order_is_live("session", &task_id));
    assert!(!scratch.exists());
    assert!(record.exists());
    assert_eq!(collector.maybe_gc_persisted(dir.path()).unwrap(), 1);
    assert!(!record.exists());
}

#[test]
#[cfg(unix)]
fn bash_background_terminal_temp_cleanup_retries_failed_worker() {
    let registry = BgTaskRegistry::default();
    let dir = tempfile::tempdir().unwrap();
    let (_, task) = insert_terminal_piped_task(&registry, &dir, "true", "", "", false);
    let scratch = crate::sandbox_spawn::create_task_temp_dir(&task.paths.io_dir).unwrap();
    for disconnected in [false, true] {
        let (tx, rx) = crossbeam_channel::bounded(1);
        if !disconnected {
            tx.send(Err(std::io::Error::other("injected removal failure")))
                .unwrap();
        }
        drop(tx);
        {
            let mut state = task.lock_state().unwrap();
            state.metadata.sandbox_temp_dir = Some(scratch.clone());
            state.temp_cleanup = Some(rx);
            write_task(&task.paths.json, &state.metadata).unwrap();
        }
        assert!(registry.cleanup_terminal_task_temp(&task).is_err());
        assert!(task.lock_state().unwrap().temp_cleanup.is_none());
        assert_eq!(
            read_task(&task.paths.json).unwrap().sandbox_temp_dir,
            Some(scratch.clone())
        );
        assert!(scratch.exists());
    }
    wait_for_task_temp_cleanup(&registry, &task);
    assert!(!scratch.exists());
}

/// A scratch removal that fails every time is retried with growing waits,
/// not rescheduled on every observer call: every watchdog pass asks again,
/// and unspaced retries kept the removal worker busy around the clock.
#[test]
#[cfg(unix)]
fn bash_background_terminal_temp_cleanup_backs_off_after_failed_removal() {
    let registry = BgTaskRegistry::default();
    let dir = tempfile::tempdir().unwrap();
    let (_, task) = insert_terminal_piped_task(&registry, &dir, "true", "", "", false);
    let scratch = crate::sandbox_spawn::create_task_temp_dir(&task.paths.io_dir).unwrap();
    {
        let mut state = task.lock_state().unwrap();
        state.metadata.sandbox_temp_dir = Some(scratch.clone());
        write_task(&task.paths.json, &state.metadata).unwrap();
    }
    super::super::temp_cleanup::fail_removal(&scratch);
    // Ask far more often than the watchdog's two passes a second.
    let started = Instant::now();
    let mut calls = 0usize;
    while started.elapsed() < Duration::from_millis(2_500) {
        // Exercise failed deletion after retention, not the successful
        // handoff that keeps a newly finished task's scratch on disk.
        let _ = registry.cleanup_terminal_task_temp_at(&task, u64::MAX);
        calls += 1;
        std::thread::sleep(Duration::from_millis(5));
    }
    let attempts = super::super::temp_cleanup::stop_failing_removal(&scratch);
    eprintln!(
            "persistently failing scratch removal: {attempts} removal attempts for {calls} observer calls in 2.5s"
        );
    assert!(attempts >= 1, "the failing removal was never attempted");
    // One attempt at once, one after the first one-second wait, and the
    // next only after a further two seconds.
    assert!(
            attempts <= 3,
            "a failing scratch removal was retried on every observer call: {attempts} attempts for {calls} calls"
        );
    assert!(scratch.exists());
    assert_eq!(
        read_task(&task.paths.json).unwrap().sandbox_temp_dir,
        Some(scratch.clone()),
        "a failed removal must keep the scratch path for later attempts"
    );
    wait_for_task_temp_cleanup(&registry, &task);
    assert!(!scratch.exists());
}

#[test]
#[cfg(unix)]
fn bash_background_terminal_temp_cleanup_waits_for_process_group() {
    use std::os::unix::process::CommandExt;
    let registry = BgTaskRegistry::default();
    let dir = tempfile::tempdir().unwrap();
    let (_, task) = insert_terminal_piped_task(&registry, &dir, "true", "", "", false);
    let scratch = crate::sandbox_spawn::create_task_temp_dir(&task.paths.io_dir).unwrap();
    let mut child = std::process::Command::new("sh")
        .args(["-c", "read line"])
        .stdin(std::process::Stdio::piped())
        .process_group(0)
        .spawn()
        .unwrap();
    {
        let mut state = task.lock_state().unwrap();
        state.metadata.sandbox_temp_dir = Some(scratch.clone());
        state.metadata.mark_running(child.id(), child.id() as i32);
        state.metadata.live_descendants = Some(Vec::new());
    }
    registry.retry_terminal_persist(&task).unwrap();
    assert!(scratch.exists(), "running task lost its scratch directory");
    task.lock_state()
        .unwrap()
        .metadata
        .mark_terminal(BgTaskStatus::Completed, Some(0), None);
    registry.post_terminal_transition(&task, false).unwrap();
    assert!(
        scratch.exists(),
        "terminal leader still has a live process group"
    );
    child.kill().unwrap();
    child.wait().unwrap();
    registry.retry_terminal_persist(&task).unwrap();
    wait_for_task_temp_cleanup(&registry, &task);
    assert!(
        !scratch.exists(),
        "finished task scratch directory was leaked"
    );
    assert!(!scratch.with_extension("owner").exists());
    registry.retry_terminal_persist(&task).unwrap();
}

#[test]
#[cfg(unix)]
fn bash_background_terminal_temp_cleanup_covers_replay_modes_and_outcomes() {
    for mode in [BgMode::Pipes, BgMode::Pty] {
        for status in [
            BgTaskStatus::Completed,
            BgTaskStatus::Failed,
            BgTaskStatus::TimedOut,
            BgTaskStatus::Killed,
        ] {
            let registry = BgTaskRegistry::default();
            let dir = tempfile::tempdir().unwrap();
            let paths = task_paths(dir.path(), "session", &random_slug()).unwrap();
            fs::create_dir_all(&paths.io_dir).unwrap();
            let scratch = crate::sandbox_spawn::create_task_temp_dir(&paths.io_dir).unwrap();
            let mut metadata = PersistedTask::starting(
                paths.task_id.clone(),
                "session".into(),
                "true".into(),
                dir.path().into(),
                None,
                None,
                false,
                false,
            );
            metadata.mode = mode.clone();
            metadata.mark_terminal(status, None, None);
            metadata.sandbox_temp_dir = Some(scratch.clone());
            write_task(&paths.json, &metadata).unwrap();
            registry
                .rehydrate_resolved_task(metadata, paths.clone(), "session")
                .unwrap();
            let task = registry.task(&paths.task_id).unwrap();
            wait_for_task_temp_cleanup(&registry, &task);
            assert!(!scratch.exists(), "replay leaked {mode:?} scratch");
            assert!(read_task(&paths.json).unwrap().sandbox_temp_dir.is_none());
        }
    }
}

/// Attach fresh scratch holding one file to a finished task, as a spawn
/// records it, and return the scratch directory and the task's exit time.
#[cfg(unix)]
fn attach_scratch(task: &BgTask) -> (PathBuf, u64) {
    let scratch = crate::sandbox_spawn::create_task_temp_dir(&task.paths.io_dir).unwrap();
    fs::write(scratch.join("note.txt"), "kept").unwrap();
    let mut state = task.lock_state().unwrap();
    state.metadata.sandbox_temp_dir = Some(scratch.clone());
    write_task(&task.paths.json, &state.metadata).unwrap();
    (scratch, state.metadata.finished_at.unwrap())
}

/// Run real-clock cleanup until the scratch is gone, as the watchdog does
/// after a sweep or a scope end has released it.
#[cfg(unix)]
fn wait_for_released_scratch(registry: &BgTaskRegistry, task: &BgTask) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !registry.cleanup_terminal_task_temp(task).unwrap() {
        assert!(
            Instant::now() < deadline,
            "released scratch was not deleted"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(unix)]
fn retention_ms() -> u64 {
    SCRATCH_RETENTION.as_millis() as u64
}

#[test]
#[cfg(unix)]
fn bash_background_scratch_retention_keeps_scratch_until_its_delete_time() {
    let registry = BgTaskRegistry::default();
    let dir = tempfile::tempdir().unwrap();
    let (_, task) = insert_terminal_piped_task(&registry, &dir, "true", "", "", false);
    let (scratch, finished_at) = attach_scratch(&task);
    let delete_at = finished_at + retention_ms();

    // Right after exit the scratch stays, still recorded on the task, and
    // the delete time is in the task record for a later restart.
    assert!(registry
        .cleanup_terminal_task_temp_at(&task, finished_at + 1)
        .unwrap());
    assert_eq!(
        fs::read_to_string(scratch.join("note.txt")).unwrap(),
        "kept"
    );
    assert_eq!(
        task.lock_state().unwrap().metadata.sandbox_temp_dir,
        Some(scratch.clone())
    );
    assert_eq!(
        read_task(&task.paths.json).unwrap().sandbox_temp_delete_at,
        Some(delete_at)
    );
    assert!(!registry
        .inner
        .watchdog_tasks
        .lock()
        .unwrap()
        .contains_key(&task.task_id));
    let health = registry.try_retained_scratch_health().unwrap();
    assert_eq!(
        (health.count, health.bytes, health.bytes_state),
        (1, None, "unmeasured")
    );

    // A sweep before the delete time keeps it and measures it.
    registry.sweep_retained_scratch_at(delete_at - 1);
    assert!(scratch.join("note.txt").is_file());
    assert!(registry
        .cleanup_terminal_task_temp_at(&task, delete_at - 1)
        .unwrap());
    assert!(scratch.join("note.txt").is_file());
    let health = registry.try_retained_scratch_health().unwrap();
    assert_eq!(
        (
            health.count,
            health.bytes,
            health.bytes_state,
            health.unmeasured
        ),
        (1, Some(4), "measured", 0)
    );

    // Once the time passes the sweep hands it back to the watchdog, which
    // deletes it; reads then take the removed-scratch not-found path.
    registry.sweep_retained_scratch_at(delete_at);
    assert!(registry
        .inner
        .watchdog_tasks
        .lock()
        .unwrap()
        .contains_key(&task.task_id));
    wait_for_released_scratch(&registry, &task);
    assert!(!scratch.exists());
    assert!(read_task(&task.paths.json)
        .unwrap()
        .sandbox_temp_dir
        .is_none());
    assert_eq!(task.lock_state().unwrap().removed_temp_dir, Some(scratch));
    assert_eq!(registry.try_retained_scratch_health().unwrap().count, 0);
}

#[test]
#[cfg(unix)]
fn bash_background_scratch_retention_release_preserves_one_cleanup_backoff_step() {
    for scope_end in [false, true] {
        let registry = BgTaskRegistry::default();
        let dir = tempfile::tempdir().unwrap();
        let (_, task) = insert_terminal_piped_task(&registry, &dir, "true", "", "", false);
        let scope = subc_protocol::scope::ScopeStamp::new(
            subc_protocol::Principal::Reserved {
                module_id: "owner".into(),
            },
            "retained",
            1,
            subc_protocol::scope::ScopeKind::Head,
        )
        .with_owner_authorized(true);
        task.lock_state().unwrap().metadata.scope = Some(scope.clone());
        let (scratch, finished_at) = attach_scratch(&task);
        assert!(registry
            .cleanup_terminal_task_temp_at(&task, finished_at + 1)
            .unwrap());

        // Seed the longest retry step to prove retention release does not
        // wait for, or restart, the deletion worker's failure backoff.
        let retry_started = Instant::now();
        for _ in 0..10 {
            task.lock_state()
                .unwrap()
                .temp_cleanup_retry
                .failed(retry_started);
        }
        if scope_end {
            registry.kill_scope(&scope);
        } else {
            registry.sweep_retained_scratch_at(finished_at + retention_ms());
        }
        assert_eq!(registry.try_retained_scratch_health().unwrap().count, 0);
        assert!(registry
            .inner
            .watchdog_tasks
            .lock()
            .unwrap()
            .contains_key(&task.task_id));
        for _ in 0..64 {
            assert!(!registry.cleanup_terminal_task_temp(&task).unwrap());
            let state = task.lock_state().unwrap();
            assert!(state.scratch_released);
            assert!(state.temp_cleanup.is_none());
            assert!(!state
                .temp_cleanup_retry
                .ready(retry_started + Duration::from_secs(299)));
            assert!(state
                .temp_cleanup_retry
                .ready(retry_started + Duration::from_secs(300)));
        }

        // Move the failure clock into the past instead of sleeping through
        // five minutes; the next observer must schedule the real deletion.
        task.lock_state()
            .unwrap()
            .temp_cleanup_retry
            .failed(Instant::now() - Duration::from_secs(301));
        wait_for_released_scratch(&registry, &task);
        assert!(!scratch.exists());
    }
}

#[test]
#[cfg(unix)]
fn bash_background_scratch_retention_restart_honors_the_recorded_delete_time() {
    let now = unix_millis();
    // (recorded delete time, exit time, kept after replay)
    for (delete_at, finished_at, kept) in [
        (Some(now + 60_000), now, true),
        (Some(1), now, false),
        // Records written before scratch was kept count from their exit.
        (None, now, true),
        (None, now - retention_ms() - 1, false),
    ] {
        let registry = BgTaskRegistry::default();
        let dir = tempfile::tempdir().unwrap();
        let paths = task_paths(dir.path(), "session", &random_slug()).unwrap();
        fs::create_dir_all(&paths.io_dir).unwrap();
        let scratch = crate::sandbox_spawn::create_task_temp_dir(&paths.io_dir).unwrap();
        let mut metadata = PersistedTask::starting(
            paths.task_id.clone(),
            "session".into(),
            "true".into(),
            dir.path().into(),
            None,
            None,
            false,
            false,
        );
        metadata.mark_terminal(BgTaskStatus::Completed, Some(0), None);
        metadata.finished_at = Some(finished_at);
        metadata.sandbox_temp_dir = Some(scratch.clone());
        metadata.sandbox_temp_delete_at = delete_at;
        write_task(&paths.json, &metadata).unwrap();
        registry
            .rehydrate_resolved_task(metadata, paths.clone(), "session")
            .unwrap();
        let task = registry.task(&paths.task_id).unwrap();
        let case = format!("delete_at={delete_at:?} finished_at={finished_at}");
        if kept {
            assert!(scratch.is_dir(), "{case}: replay deleted kept scratch");
            assert_eq!(
                read_task(&paths.json).unwrap().sandbox_temp_dir,
                Some(scratch.clone()),
                "{case}"
            );
            assert_eq!(registry.try_retained_scratch_health().unwrap().count, 1);
            wait_for_task_temp_cleanup(&registry, &task);
        } else {
            assert!(
                registry
                    .inner
                    .watchdog_tasks
                    .lock()
                    .unwrap()
                    .contains_key(&paths.task_id),
                "{case}: due scratch was not handed to the watchdog"
            );
            wait_for_released_scratch(&registry, &task);
            assert_eq!(registry.try_retained_scratch_health().unwrap().count, 0);
        }
        assert!(!scratch.exists(), "{case}");
    }
}

#[test]
#[cfg(unix)]
fn bash_background_scratch_retention_scope_end_deletes_early() {
    let stamp = |scope_ref: &str| {
        subc_protocol::scope::ScopeStamp::new(
            subc_protocol::Principal::Reserved {
                module_id: "owner".into(),
            },
            scope_ref,
            1,
            subc_protocol::scope::ScopeKind::Head,
        )
        .with_owner_authorized(true)
    };
    let registry = BgTaskRegistry::default();
    let dir = tempfile::tempdir().unwrap();
    let mut kept = Vec::new();
    for scope_ref in ["ended", "other"] {
        let (_, task) = insert_terminal_piped_task(&registry, &dir, "true", "", "", false);
        task.lock_state().unwrap().metadata.scope = Some(stamp(scope_ref));
        let (scratch, _) = attach_scratch(&task);
        assert!(registry.cleanup_terminal_task_temp(&task).unwrap());
        assert!(scratch.is_dir());
        kept.push((task, scratch));
    }
    registry.kill_scope(&stamp("ended"));
    let (ended, ended_scratch) = &kept[0];
    wait_for_released_scratch(&registry, ended);
    assert!(!ended_scratch.exists(), "ended scope kept its scratch");
    let (other, other_scratch) = &kept[1];
    assert!(registry.cleanup_terminal_task_temp(other).unwrap());
    assert!(
        other_scratch.is_dir(),
        "another scope's scratch was deleted"
    );
    assert_eq!(registry.try_retained_scratch_health().unwrap().count, 1);
    wait_for_task_temp_cleanup(&registry, other);
}

/// A command can finish just before its scope ends and reach scratch
/// cleanup only afterwards. The scope-end pass then finds nothing listed
/// to release, so cleanup itself must see that the scope has ended and
/// delete the scratch now instead of keeping it for the retention time.
#[test]
#[cfg(unix)]
fn bash_background_scratch_retention_scope_ended_before_cleanup_deletes_early() {
    let stamp = |scope_ref: &str| {
        subc_protocol::scope::ScopeStamp::new(
            subc_protocol::Principal::Reserved {
                module_id: "owner".into(),
            },
            scope_ref,
            1,
            subc_protocol::scope::ScopeKind::Head,
        )
        .with_owner_authorized(true)
    };
    let registry = BgTaskRegistry::default();
    let dir = tempfile::tempdir().unwrap();
    let mut finished = Vec::new();
    for scope_ref in ["ended", "other"] {
        let (_, task) = insert_terminal_piped_task(&registry, &dir, "true", "", "", false);
        task.lock_state().unwrap().metadata.scope = Some(stamp(scope_ref));
        let (scratch, _) = attach_scratch(&task);
        finished.push((task, scratch));
    }
    // The scope ends while both commands have finished but neither has
    // been through scratch cleanup, so no scratch is listed as kept yet.
    assert_eq!(registry.try_retained_scratch_health().unwrap().count, 0);
    registry.kill_scope(&stamp("ended"));

    let (ended, ended_scratch) = &finished[0];
    wait_for_released_scratch(&registry, ended);
    assert!(
        !ended_scratch.exists(),
        "scratch of a scope that ended before cleanup was kept"
    );
    let (other, other_scratch) = &finished[1];
    assert!(registry.cleanup_terminal_task_temp(other).unwrap());
    assert!(
        other_scratch.is_dir(),
        "another scope's scratch was deleted"
    );
    assert_eq!(registry.try_retained_scratch_health().unwrap().count, 1);
    wait_for_task_temp_cleanup(&registry, other);
}

#[test]
#[cfg(unix)]
fn bash_background_scratch_retention_pruned_record_deletes_kept_scratch() {
    let registry = BgTaskRegistry::default();
    let dir = tempfile::tempdir().unwrap();
    let (_, task) = insert_terminal_piped_task(&registry, &dir, "true", "", "", false);
    task.lock_state().unwrap().metadata.completion_delivered = true;
    let (scratch, _) = attach_scratch(&task);
    assert!(registry.cleanup_terminal_task_temp(&task).unwrap());
    assert!(scratch.is_dir());
    let deadline = Instant::now() + Duration::from_secs(15);
    while task.paths.json.exists() {
        assert!(
            Instant::now() < deadline,
            "record with kept scratch was not pruned"
        );
        registry.cleanup_finished(Duration::ZERO);
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!scratch.exists(), "pruned record leaked its kept scratch");
    assert_eq!(registry.try_retained_scratch_health().unwrap().count, 0);
}

#[test]
fn cleanup_finished_removes_terminal_tasks_older_than_threshold() {
    let registry = BgTaskRegistry::default();
    let dir = tempfile::tempdir().unwrap();
    let task_id = registry
        .spawn(
            SpawnPlan::Unsandboxed,
            QUICK_SUCCESS_COMMAND,
            "session".to_string(),
            dir.path().to_path_buf(),
            HashMap::new(),
            crate::bash_background::HardKill::After(Duration::from_secs(30)),
            None,
            dir.path().to_path_buf(),
            10,
            true,
            false,
            Some(dir.path().to_path_buf()),
        )
        .unwrap();
    registry
        .kill_with_status(&task_id, "session", BgTaskStatus::Killed)
        .unwrap();
    let completions = registry.drain_completions_for_session(Some("session"));
    assert_eq!(completions.len(), 1);
    assert_eq!(
        registry.ack_completions_for_session(Some("session"), std::slice::from_ref(&task_id)),
        vec![task_id.clone()]
    );

    let task = registry.task_for_session(&task_id, "session").unwrap();
    let delete_attempted = AtomicBool::new(false);
    let delete_error = Mutex::new(None);
    registry.cleanup_finished_at_with(Duration::ZERO, Instant::now(), |candidate| {
        delete_attempted.store(true, Ordering::SeqCst);
        let state = task.lock_state().unwrap();
        assert!(
            state.io_handles.is_none(),
            "cleanup must close task IO handles before deleting its bundle"
        );
        assert!(
            matches!(
                &state.runtime,
                TaskRuntime::Piped(None) | TaskRuntime::Pty(None)
            ),
            "cleanup must drop the child or PTY runtime before deleting its bundle"
        );
        assert!(
            state.child_exit_observed,
            "cleanup must observe the direct child exit before deleting its output files"
        );
        assert!(
            task.terminal_reader_done.load(Ordering::SeqCst),
            "cleanup must wait for the PTY reader's output-file handle"
        );
        drop(state);
        match delete_task_bundle(&candidate.paths) {
            Ok(()) => Ok(()),
            Err(error) => {
                *delete_error.lock().unwrap() = Some(error.to_string());
                Err(error)
            }
        }
    });

    let delete_result = delete_error.lock().unwrap().clone().unwrap_or_else(|| {
        if delete_attempted.load(Ordering::SeqCst) {
            "delete_bundle returned success".to_string()
        } else {
            "delete_bundle was skipped because task handles remained open".to_string()
        }
    });
    assert!(
        registry.inner.tasks.lock().unwrap().is_empty(),
        "finished task was not removed after one sweep; delete result: {delete_result}"
    );
    assert!(
        !task.paths.json.exists(),
        "finished task metadata remains after one sweep; delete result: {delete_result}"
    );
}

#[test]
fn cleanup_closes_preopened_task_handles_before_deleting_the_bundle() {
    let registry = BgTaskRegistry::default();
    let storage = tempfile::tempdir().unwrap();
    let task_id = random_slug();
    let layout = create_task_layout(storage.path(), "session", &task_id).unwrap();
    let mut metadata = PersistedTask::starting(
        task_id.clone(),
        "session".to_string(),
        "true".to_string(),
        storage.path().to_path_buf(),
        Some(storage.path().to_path_buf()),
        Some(30_000),
        true,
        false,
    );
    metadata.mark_terminal(BgTaskStatus::Completed, Some(0), None);
    metadata.completion_delivered = true;
    write_task_at(&layout, &metadata).unwrap();
    let io_handles = TaskIoHandles::create(&layout, BgMode::Pipes, false).unwrap();
    let paths = layout.paths.clone();
    registry
        .insert_rehydrated_task(metadata, paths.clone(), true)
        .unwrap();
    let task = registry.task_for_session(&task_id, "session").unwrap();
    task.lock_state().unwrap().io_handles = Some(io_handles);
    drop(layout);
    *task.terminal_at.lock().unwrap() = Some(Instant::now());
    let cleanup_now = Instant::now() + Duration::from_secs(1);

    registry.cleanup_finished_at_with(Duration::ZERO, cleanup_now, |candidate| {
        assert!(
            task.state.lock().unwrap().io_handles.is_none(),
            "cleanup must close preopened file and directory handles before deletion"
        );
        delete_task_bundle(&candidate.paths)
    });

    assert!(registry.task_for_session(&task_id, "session").is_none());
    assert!(!paths.json.exists());
}

#[test]
fn finished_retention_keeps_two_hour_task_and_removes_task_past_24_hours() {
    use crate::bash_background::watchdog::FINISHED_RETENTION;

    assert_eq!(FINISHED_RETENTION, Duration::from_secs(24 * 60 * 60));

    let registry = BgTaskRegistry::default();
    let dir = tempfile::tempdir().unwrap();
    let mut task_ids = Vec::new();
    let mut task_jsons = Vec::new();
    for _ in 0..2 {
        let (task_id, task) = insert_terminal_piped_task(
            &registry,
            &dir,
            QUICK_SUCCESS_COMMAND,
            "finished output\n",
            "",
            false,
        );
        let mut state = task.lock_state().unwrap();
        state.metadata.completion_delivered = true;
        write_task(&task.paths.json, &state.metadata).unwrap();
        task_jsons.push(task.paths.json.clone());
        task_ids.push(task_id);
    }

    let clock_origin = Instant::now();
    let two_hours_ago = clock_origin + Duration::from_secs(24 * 60 * 60 + 1);
    let past_retention = clock_origin;
    let cleanup_now = clock_origin + Duration::from_secs(26 * 60 * 60 + 2);
    for (task_id, terminal_at) in task_ids.iter().zip([two_hours_ago, past_retention]) {
        let task = registry.task_for_session(task_id, "session").unwrap();
        *task.terminal_at.lock().unwrap() = Some(terminal_at);
    }

    assert_eq!(registry.estimated_memory().counts["tasks"], 2);
    registry.cleanup_finished_at(FINISHED_RETENTION, cleanup_now);

    let tasks = registry.inner.tasks.lock().unwrap();
    assert!(
        tasks.contains_key(&task_ids[0]),
        "2-hour task must remain available"
    );
    assert!(
        !tasks.contains_key(&task_ids[1]),
        "task past 24 hours must be removed"
    );
    assert!(
        task_jsons[0].exists(),
        "2-hour task files must remain available"
    );
    assert!(
        !task_jsons[1].exists(),
        "expired task files must be deleted"
    );
    drop(tasks);
    assert_eq!(registry.estimated_memory().counts["tasks"], 1);
}

#[test]
fn cleanup_finished_deletes_a_task_from_the_legacy_harness_root() {
    let registry = BgTaskRegistry::default();
    let storage = tempfile::tempdir().unwrap();
    let task_id = random_slug();
    let layout = create_task_layout(storage.path(), "session", &task_id).unwrap();
    let paths = layout.paths.clone();
    let mut metadata = PersistedTask::starting(
        task_id.clone(),
        "session".to_string(),
        "true".to_string(),
        storage.path().to_path_buf(),
        Some(storage.path().to_path_buf()),
        Some(30_000),
        true,
        false,
    );
    metadata.mark_terminal(BgTaskStatus::Completed, Some(0), None);
    metadata.completion_delivered = true;
    metadata.harness = Some("pi".to_string());
    write_task_at(&layout, &metadata).unwrap();
    fs::write(&paths.stdout, "completed output\n").unwrap();
    fs::write(&paths.stderr, "").unwrap();
    registry
        .insert_rehydrated_task(metadata, paths.clone(), true)
        .unwrap();
    let task = registry.task_for_session(&task_id, "session").unwrap();
    let clock_origin = Instant::now();
    *task.terminal_at.lock().unwrap() = Some(clock_origin);

    let legacy_session = storage
        .path()
        .join("pi")
        .join("bash-tasks")
        .join(crate::backup::hash_session("session"));
    fs::create_dir_all(&legacy_session).unwrap();
    let legacy_dir = legacy_session.join(&task_id);
    let legacy_metadata = legacy_dir.join("control").join("metadata.json");
    drop(layout);
    fs::rename(&paths.dir, &legacy_dir).unwrap();
    let cleanup_now = clock_origin + Duration::from_secs(24 * 60 * 60 + 1);

    registry.cleanup_finished_at(
        crate::bash_background::watchdog::FINISHED_RETENTION,
        cleanup_now,
    );

    assert!(
        registry.task_for_session(&task_id, "session").is_none(),
        "an eligible task in the legacy harness root must be removed"
    );
    assert!(
        !legacy_metadata.exists(),
        "the task bundle in the legacy harness root must be deleted"
    );
    assert!(!legacy_dir.exists());
}

#[test]
fn cleanup_finished_skips_an_unrecognized_layout_without_retrying() {
    let registry = BgTaskRegistry::default();
    let storage = tempfile::tempdir().unwrap();
    let (task_id, task) =
        insert_terminal_piped_task(&registry, &storage, "true", "completed output\n", "", false);
    {
        let mut state = task.state.lock().unwrap();
        state.metadata.completion_delivered = true;
        write_task(&task.paths.json, &state.metadata).unwrap();
    }
    for file in super::super::persistence::task_bundle_files(&task.paths) {
        if file.exists() {
            fs::remove_file(file).unwrap();
        }
    }
    let clock_origin = Instant::now();
    *task.terminal_at.lock().unwrap() = Some(clock_origin);

    registry.cleanup_finished_at(
        crate::bash_background::watchdog::FINISHED_RETENTION,
        clock_origin + Duration::from_secs(24 * 60 * 60 + 1),
    );

    assert!(registry.task_for_session(&task_id, "session").is_none());
    assert_eq!(registry.finished_delete_attempt_count(&task_id), 0);
}

#[cfg(unix)]
#[test]
fn cleanup_finished_removes_an_empty_task_directory_without_retrying() {
    let registry = BgTaskRegistry::default();
    let storage = tempfile::tempdir().unwrap();
    let task_id = "bash-0000000000000020".to_string();
    let layout =
        super::super::persistence::create_task_layout(storage.path(), "session", &task_id).unwrap();
    let mut metadata = PersistedTask::starting(
        task_id.clone(),
        "session".into(),
        "true".into(),
        storage.path().to_path_buf(),
        Some(storage.path().to_path_buf()),
        None,
        true,
        false,
    );
    metadata.mark_terminal(BgTaskStatus::Completed, Some(0), None);
    metadata.completion_delivered = true;
    write_task(&layout.paths.json, &metadata).unwrap();
    registry
        .insert_rehydrated_task(metadata, layout.paths.clone(), true)
        .unwrap();
    let task = registry.task_for_session(&task_id, "session").unwrap();
    std::fs::remove_dir_all(&task.paths.dir).unwrap();
    std::fs::create_dir(&task.paths.dir).unwrap();
    let clock_origin = Instant::now();
    *task.terminal_at.lock().unwrap() = Some(clock_origin);

    registry.cleanup_finished_at(
        crate::bash_background::watchdog::FINISHED_RETENTION,
        clock_origin + Duration::from_secs(24 * 60 * 60 + 1),
    );

    assert!(registry.task_for_session(&task_id, "session").is_none());
    assert_eq!(registry.finished_delete_attempt_count(&task_id), 0);
    assert!(
        !task.paths.dir.exists(),
        "empty task directory was left behind"
    );
    assert!(
        !task.paths.session_dir.exists(),
        "empty session directory was left behind"
    );
}

#[test]
fn cleanup_finished_retries_a_transient_bundle_delete_failure() {
    let registry = BgTaskRegistry::default();
    let storage = tempfile::tempdir().unwrap();
    let (task_id, task) =
        insert_terminal_piped_task(&registry, &storage, "true", "completed output\n", "", false);
    {
        let mut state = task.lock_state().unwrap();
        state.metadata.completion_delivered = true;
        write_task(&task.paths.json, &state.metadata).unwrap();
    }
    let task_json = task.paths.json.clone();
    let clock_origin = Instant::now();
    *task.terminal_at.lock().unwrap() = Some(clock_origin);
    let cleanup_now = clock_origin + Duration::from_secs(24 * 60 * 60 + 1);
    let delete_attempts = AtomicUsize::new(0);
    let delete_with_one_transient_failure = |candidate: &BgTask| {
        if delete_attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
            fs::remove_file(&candidate.paths.stdout).unwrap();
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "injected transient bundle deletion failure",
            ))
        } else {
            delete_task_bundle(&candidate.paths)
        }
    };

    registry.cleanup_finished_at_with(
        crate::bash_background::watchdog::FINISHED_RETENTION,
        cleanup_now,
        delete_with_one_transient_failure,
    );

    assert!(
        registry.task_for_session(&task_id, "session").is_some(),
        "failed deletion must retain the task for a later retry"
    );
    assert!(
        task_json.exists(),
        "a failed deletion must leave the bundle in place"
    );

    registry.cleanup_finished_at_with(
        crate::bash_background::watchdog::FINISHED_RETENTION,
        cleanup_now,
        delete_with_one_transient_failure,
    );

    assert_eq!(delete_attempts.load(std::sync::atomic::Ordering::SeqCst), 2);
    assert!(
        registry.task_for_session(&task_id, "session").is_none(),
        "successful retry must release the in-memory task"
    );
    assert!(
        !task_json.exists(),
        "successful retry must delete the bundle"
    );
}

#[test]
fn cleanup_finished_waits_for_the_pty_reader_file_handle() {
    let registry = BgTaskRegistry::default();
    let storage = tempfile::tempdir().unwrap();
    let (task_id, task) = insert_terminal_pty_task(&registry, &storage, "pty output\n");
    {
        let mut state = task.lock_state().unwrap();
        state.metadata.completion_delivered = true;
        write_task(&task.paths.json, &state.metadata).unwrap();
    }
    let task_json = task.paths.json.clone();
    task.terminal_reader_done.store(false, Ordering::SeqCst);
    let clock_origin = Instant::now();
    *task.terminal_at.lock().unwrap() = Some(clock_origin);
    let cleanup_now = clock_origin + Duration::from_secs(1);
    let delete_attempts = AtomicUsize::new(0);
    let delete_bundle = |candidate: &BgTask| {
        delete_attempts.fetch_add(1, Ordering::SeqCst);
        delete_task_bundle(&candidate.paths)
    };

    registry.cleanup_finished_at_with(Duration::ZERO, cleanup_now, delete_bundle);

    assert_eq!(delete_attempts.load(Ordering::SeqCst), 0);
    assert!(registry.task_for_session(&task_id, "session").is_some());
    assert!(task_json.exists());

    task.terminal_reader_done.store(true, Ordering::SeqCst);
    registry.cleanup_finished_at_with(Duration::ZERO, cleanup_now, delete_bundle);

    assert_eq!(delete_attempts.load(Ordering::SeqCst), 1);
    assert!(registry.task_for_session(&task_id, "session").is_none());
    assert!(!task_json.exists());
}

#[test]
fn cleanup_finished_gives_up_after_bounded_delete_attempts() {
    let registry = BgTaskRegistry::default();
    let storage = tempfile::tempdir().unwrap();
    let (task_id, task) =
        insert_terminal_piped_task(&registry, &storage, "true", "completed output\n", "", false);
    {
        let mut state = task.lock_state().unwrap();
        state.metadata.completion_delivered = true;
        write_task(&task.paths.json, &state.metadata).unwrap();
    }
    let task_json = task.paths.json.clone();
    let clock_origin = Instant::now();
    *task.terminal_at.lock().unwrap() = Some(clock_origin);
    let cleanup_now = clock_origin + Duration::from_secs(24 * 60 * 60 + 1);
    let delete_attempts = AtomicUsize::new(0);
    let always_fail = |_: &BgTask| {
        delete_attempts.fetch_add(1, Ordering::SeqCst);
        Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "injected persistent bundle deletion failure",
        ))
    };

    for attempt in 0..FINISHED_DELETE_MAX_ATTEMPTS {
        registry.cleanup_finished_at_with(
            crate::bash_background::watchdog::FINISHED_RETENTION,
            cleanup_now,
            always_fail,
        );
        assert_eq!(
            registry.task_for_session(&task_id, "session").is_some(),
            attempt + 1 < FINISHED_DELETE_MAX_ATTEMPTS,
            "task retention after deletion attempt {}",
            attempt + 1
        );
    }

    assert_eq!(
        delete_attempts.load(Ordering::SeqCst),
        FINISHED_DELETE_MAX_ATTEMPTS
    );
    assert!(
        task_json.exists(),
        "the test leaves an on-disk orphan for GC"
    );
    registry.cleanup_finished_at_with(
        crate::bash_background::watchdog::FINISHED_RETENTION,
        cleanup_now,
        always_fail,
    );
    assert_eq!(
        delete_attempts.load(Ordering::SeqCst),
        FINISHED_DELETE_MAX_ATTEMPTS,
        "an abandoned task must not be retried or warned on every sweep"
    );
}

#[test]
fn cleanup_finished_retains_undelivered_terminals() {
    let registry = BgTaskRegistry::default();
    let dir = tempfile::tempdir().unwrap();
    let task_id = registry
        .spawn(
            SpawnPlan::Unsandboxed,
            QUICK_SUCCESS_COMMAND,
            "session".to_string(),
            dir.path().to_path_buf(),
            HashMap::new(),
            crate::bash_background::HardKill::After(Duration::from_secs(30)),
            None,
            dir.path().to_path_buf(),
            10,
            true,
            false,
            Some(dir.path().to_path_buf()),
        )
        .unwrap();
    registry
        .kill_with_status(&task_id, "session", BgTaskStatus::Killed)
        .unwrap();

    registry.cleanup_finished(Duration::ZERO);

    assert!(registry.inner.tasks.lock().unwrap().contains_key(&task_id));
}

/// On Windows `Instant` cannot go below an origin near boot, so on a
/// machine up for less than a day the 24-hour retention window has no
/// cutoff instant. That window reaches back past every task the process
/// could have finished, so a delivered result stays in memory and on disk
/// until it is really older than the window. `Duration::MAX` reaches past
/// the clock's origin on every platform, which lets this run anywhere.
#[test]
fn cleanup_finished_keeps_delivered_terminals_when_retention_predates_clock_origin() {
    let registry = BgTaskRegistry::default();
    let dir = tempfile::tempdir().unwrap();
    let (task_id, task) = insert_terminal_piped_task(&registry, &dir, "true", "", "", false);
    task.lock_state().unwrap().metadata.completion_delivered = true;
    let now = Instant::now();
    assert!(
        now.checked_sub(Duration::MAX).is_none(),
        "the window must reach past the clock's origin"
    );

    registry.cleanup_finished_at(Duration::MAX, now);

    assert!(
        registry.observed_status(&task_id, "session", 0).is_some(),
        "a delivered result was pruned before its retention window ended"
    );
    assert!(
        task.paths.json.exists(),
        "the task record was deleted early"
    );
    // The same task is pruned once its window has ended, so the check
    // above is not passing only because this task could never be pruned.
    registry.cleanup_finished(Duration::ZERO);
    assert!(registry.observed_status(&task_id, "session", 0).is_none());
}
/// `notify_on_completion: false`, register as foreground tasks, poll
/// `status` with a zero preview until terminal, and return the result
/// inline without draining or acking anything. Retention must still
/// remove them from memory.
#[cfg(unix)]
#[test]
fn cleanup_finished_removes_foreground_shaped_tasks_after_retention() {
    let storage = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let (registry, _db, _frames) = registry_with_db_and_frames(storage.path());
    let session = "ses-foreground-retention";
    let mut task_ids = Vec::new();
    for _ in 0..3 {
        let task_id = registry
            .spawn(
                SpawnPlan::Unsandboxed,
                QUICK_SUCCESS_COMMAND,
                session.to_string(),
                project.path().to_path_buf(),
                HashMap::new(),
                crate::bash_background::HardKill::After(Duration::from_secs(30)),
                None,
                storage.path().to_path_buf(),
                10,
                false,
                true,
                Some(project.path().to_path_buf()),
            )
            .unwrap();
        registry.register_foreground_task(session, &task_id);
        let started = Instant::now();
        loop {
            let snapshot = registry
                .status(
                    &task_id,
                    session,
                    Some(project.path()),
                    Some(storage.path()),
                    0,
                )
                .expect("foreground task visible to status");
            if snapshot.info.status.is_terminal() {
                break;
            }
            assert!(started.elapsed() < CHILD_EXIT_LIVENESS_BOUND);
            std::thread::sleep(Duration::from_millis(20));
        }
        registry.unregister_foreground_task(session, &task_id);
        task_ids.push(task_id);
    }

    registry.cleanup_finished(crate::bash_background::watchdog::FINISHED_RETENTION);
    assert_eq!(registry.inner.tasks.lock().unwrap().len(), 3);
    registry.cleanup_finished(Duration::ZERO);
    let tasks = registry.inner.tasks.lock().unwrap();
    let retained: Vec<&String> = task_ids
        .iter()
        .filter(|id| tasks.contains_key(*id))
        .collect();
    assert!(
        retained.is_empty(),
        "foreground tasks outlived retention: {retained:?}"
    );
}

#[test]
fn cleanup_finished_keeps_running_tasks() {
    let registry = BgTaskRegistry::new(Arc::new(Mutex::new(None)));
    let dir = tempfile::tempdir().unwrap();
    let task_id = registry
        .spawn(
            SpawnPlan::Unsandboxed,
            LONG_RUNNING_COMMAND,
            "session".to_string(),
            dir.path().to_path_buf(),
            HashMap::new(),
            crate::bash_background::HardKill::After(Duration::from_secs(30)),
            None,
            dir.path().to_path_buf(),
            10,
            true,
            false,
            Some(dir.path().to_path_buf()),
        )
        .unwrap();

    registry.cleanup_finished(Duration::ZERO);

    assert!(registry.inner.tasks.lock().unwrap().contains_key(&task_id));
    let _ = registry.kill(&task_id, "session");
}

/// The window a concurrent spawn leaves open: the task directory exists but
/// neither `control/` nor the metadata do yet. GC must leave it alone; an
/// identical directory older than the grace is still quarantined, so the
/// skip is age-bound rather than a blanket exemption.
#[test]
fn gc_skips_a_task_directory_still_being_created_but_quarantines_an_abandoned_one() {
    let dir = tempfile::tempdir().unwrap();
    let storage = dir.path();
    let registry = BgTaskRegistry::default();
    let session_dir = session_tasks_dir(storage, "session");
    let young = session_dir.join("bash-0000000000000301");
    let abandoned = session_dir.join("bash-0000000000000302");
    fs::create_dir_all(&young).unwrap();
    fs::create_dir_all(&abandoned).unwrap();
    let old = SystemTime::now() - Duration::from_secs(6 * 60);
    filetime::set_file_mtime(&abandoned, filetime::FileTime::from_system_time(old)).unwrap();

    registry.maybe_gc_persisted(storage).unwrap();

    assert!(
        young.is_dir(),
        "a task directory younger than the grace was quarantined mid-creation"
    );
    assert!(
        !abandoned.is_dir(),
        "an empty task directory older than the grace must still be quarantined"
    );
    let quarantined = fs::read_dir(storage.join("bash-tasks-quarantine"))
        .map(|entries| entries.flatten().count())
        .unwrap_or(0);
    assert_eq!(
        quarantined, 1,
        "exactly the abandoned layout is quarantined"
    );
}

#[cfg(unix)]
#[test]
fn gc_refuses_to_delete_or_quarantine_a_recorded_live_process() {
    let dir = tempfile::tempdir().unwrap();
    let storage = dir.path();
    let (registry, db, _frames) = registry_with_db_and_frames(storage);
    let task_id = "bash-0000000000000198";
    let paths = task_paths(storage, "session", task_id).unwrap();
    let mut running = PersistedTask::starting(
        task_id.to_string(),
        "session".to_string(),
        "live-process-canary".to_string(),
        storage.to_path_buf(),
        Some(storage.to_path_buf()),
        None,
        true,
        false,
    );
    // Own-PID is safe here because GC only CHECKS liveness (it refuses
    // to delete live bundles, never signals them). Kill-path tests must
    // spawn a disposable child instead - see bash_kill.rs.
    running.mark_running(std::process::id(), std::process::id() as i32);
    write_task(&paths.json, &running).unwrap();
    fs::write(&paths.stdout, b"").unwrap();
    fs::write(&paths.stderr, b"").unwrap();
    {
        let conn = db.lock().unwrap();
        crate::db::bash_tasks::upsert_bash_task(
            &conn,
            &running.to_bash_task_row("opencode", &paths).unwrap(),
        )
        .unwrap();
    }
    let running_json = fs::read(&paths.json).unwrap();
    let mut terminal: PersistedTask = serde_json::from_slice(&running_json).unwrap();
    terminal.mark_terminal(BgTaskStatus::Completed, Some(0), None);
    terminal.completion_delivered = true;
    write_task_at(
        &resolve_task_layout(&paths.session_dir, task_id).unwrap(),
        &terminal,
    )
    .unwrap();
    let old = SystemTime::now()
        .checked_sub(Duration::from_secs(25 * 60 * 60))
        .unwrap();
    filetime::set_file_mtime(&paths.json, filetime::FileTime::from_system_time(old)).unwrap();

    assert_eq!(registry.maybe_gc_persisted(storage).unwrap(), 0);
    assert!(paths.io_dir.exists(), "GC deleted a live task bundle");

    fs::write(&paths.json, b"{corrupt").unwrap();
    filetime::set_file_mtime(&paths.json, filetime::FileTime::from_system_time(old)).unwrap();
    assert_eq!(registry.maybe_gc_persisted(storage).unwrap(), 0);
    assert!(
        paths.io_dir.exists(),
        "GC quarantined a live task with unreadable metadata"
    );

    fs::write(&paths.json, running_json).unwrap();
}
