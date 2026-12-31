// Foreground detach, child exit, and kill settlement tests.

#[cfg(unix)]
fn approved_reap_fixture(command: &str) -> (tempfile::TempDir, BgTaskRegistry, Arc<BgTask>) {
    use std::os::unix::process::ExitStatusExt;
    let dir = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    let layout = create_task_layout(dir.path(), "signal-session", "bash-0000000000000008").unwrap();
    let handles = TaskIoHandles::create(&layout, BgMode::Pipes, false).unwrap();
    let mut child: Child = std::process::Command::new("/bin/sh")
        .args(["-c", command])
        .spawn()
        .unwrap()
        .into();
    let mut metadata = PersistedTask::starting(
        layout.paths.task_id.clone(),
        "signal-session".into(),
        command.into(),
        dir.path().into(),
        Some(dir.path().into()),
        Some(30_000),
        false,
        false,
    );
    metadata.mark_running(child.id(), child.id() as i32);
    assert!(metadata.child_start_time_ms.is_some());
    let exit = child.wait().unwrap();
    match command {
        "kill -TERM $$" => assert_eq!(exit.signal(), Some(libc::SIGTERM)),
        "kill -KILL $$" => assert_eq!(exit.signal(), Some(libc::SIGKILL)),
        _ => assert_eq!(exit.code(), Some(7)),
    }
    write_task_at(&layout, &metadata).unwrap();
    registry
        .insert_rehydrated_task(metadata, layout.paths, false)
        .unwrap();
    let task = registry
        .task_for_session("bash-0000000000000008", "signal-session")
        .unwrap();
    {
        let mut state = task.lock_state().unwrap();
        state.runtime = TaskRuntime::Piped(Some(child));
        state.io_handles = Some(handles);
    }
    (dir, registry, task)
}

/// The exit marker as written, read through the registered-artifact
/// opener like every other consumer of task artifacts.
#[cfg(unix)]
fn registered_exit_marker(task: &BgTask) -> String {
    let bytes = open_task_artifact(&task.paths, TaskArtifact::Exit)
        .unwrap()
        .read_all()
        .unwrap();
    String::from_utf8(bytes).unwrap()
}

#[cfg(unix)]
#[test]
fn approved_signal_death_synthesizes_shell_exit_code() {
    for (command, expected) in [("kill -TERM $$", 143), ("kill -KILL $$", 137)] {
        let (_dir, registry, task) = approved_reap_fixture(command);
        registry.reap_child(&task);
        assert_eq!(registered_exit_marker(&task), expected.to_string());
        registry.poll_task(&task).unwrap();
        let snapshot = task.snapshot(0);
        assert_eq!(snapshot.info.status, BgTaskStatus::Failed);
        assert_eq!(snapshot.exit_code, Some(expected));
    }
}

#[cfg(unix)]
#[test]
fn approved_numeric_exit_code_is_preserved() {
    let (_dir, registry, task) = approved_reap_fixture("exit 7");
    registry.reap_child(&task);
    assert_eq!(registered_exit_marker(&task), "7");
    registry.poll_task(&task).unwrap();
    assert_eq!(task.snapshot(0).exit_code, Some(7));
}

#[test]
fn lifecycle_cleanup_prunes_completion_causes() {
    let registry = BgTaskRegistry::default();
    let dir = tempfile::tempdir().unwrap();
    let (id, task) = insert_terminal_piped_task(&registry, &dir, "true", "", "", false);
    registry
        .inner
        .completion_pass_cause
        .lock()
        .unwrap()
        .insert(id.clone(), WatchdogPassCause::Wake);
    registry.remove_cleanup_task(&task);
    assert_eq!(registry.completion_pass_cause(&id), None);
}

#[test]
fn lifecycle_cleanup_prunes_watch_cursors() {
    let registry = BgTaskRegistry::default();
    let dir = tempfile::tempdir().unwrap();
    let (id, task) = insert_terminal_piped_task(&registry, &dir, "true", "", "", false);
    registry
        .inner
        .persisted_watch_cursors
        .lock()
        .unwrap()
        .insert(id.clone(), (1, 2, 3));
    registry.remove_cleanup_task(&task);
    assert!(!registry
        .inner
        .persisted_watch_cursors
        .lock()
        .unwrap()
        .contains_key(&id));
}

#[test]
fn lifecycle_failed_kill_persist_leaves_terminal_state_retryable() {
    use super::super::persistence::{with_task_io_fault, TaskIoFault};

    let registry = BgTaskRegistry::default();
    registry.inner.shutdown.store(true, Ordering::SeqCst);
    let dir = tempfile::tempdir().unwrap();
    let task = lifecycle_running_fixture(&registry, &dir);
    let stopped = with_task_io_fault(TaskIoFault::TerminalEnospc, || {
        registry.kill(&task.task_id, "session").unwrap()
    });
    assert_eq!(stopped.info.status, BgTaskStatus::Killed);
    assert!(stopped.kill_state_warning.is_some());
    assert!(!task.kill_in_flight());
    assert!(task.terminal_persist_dirty.load(Ordering::SeqCst));
    registry.retry_terminal_persist(&task).unwrap();
    assert_eq!(
        read_task(&task.paths.json).unwrap().status,
        BgTaskStatus::Killed
    );
}

#[test]
fn lifecycle_failed_promotion_does_not_claim_slot() {
    let registry = BgTaskRegistry::default();
    let dir = tempfile::tempdir().unwrap();
    let task = lifecycle_running_fixture(&registry, &dir);
    fs::remove_file(&task.paths.json).unwrap();
    fs::create_dir(&task.paths.json).unwrap();
    assert!(registry.promote(&task.task_id, "session").is_err());
    assert!(!task.holds_background_slot.load(Ordering::SeqCst));
}

#[test]
fn promotion_reserves_background_slot_before_releasing_admission() {
    let registry = BgTaskRegistry::default();
    let dir = tempfile::tempdir().unwrap();
    let task = lifecycle_running_fixture(&registry, &dir);
    let (arrived_tx, arrived_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    *registry.inner.before_promotion_commit.lock().unwrap() = Some((arrived_tx, release_rx));
    let promoting = registry.clone();
    let id = task.task_id.clone();
    let worker = std::thread::spawn(move || promoting.promote(&id, "session"));
    arrived_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("promotion reached commit checkpoint");
    let admission_held = registry.inner.background_admission.try_lock().is_err();
    release_tx.send(()).unwrap();
    worker.join().unwrap().unwrap();
    assert!(
        admission_held,
        "promotion must serialize its slot claim with admission"
    );
    let refusal = registry
        .check_background_slot(super::super::TaskSlot::Background { max: 1 }, "session")
        .expect_err("successful promotion must hold the slot");
    assert!(refusal.contains(&task.task_id), "{refusal}");
}

#[test]
fn lifecycle_terminal_promotion_enables_completion_delivery() {
    let registry = BgTaskRegistry::default();
    let dir = tempfile::tempdir().unwrap();
    let (id, task) = insert_terminal_piped_task(&registry, &dir, "true", "", "", false);
    {
        let mut state = task.lock_state().unwrap();
        state.metadata.notify_on_completion = false;
        state.metadata.completion_delivered = true;
        write_task(&task.paths.json, &state.metadata).unwrap();
    }
    registry.promote(&id, "session").unwrap();
    let metadata = read_task(&task.paths.json).unwrap();
    assert!(metadata.notify_on_completion);
    assert!(!metadata.completion_delivered);
}

fn completed_frame_count(frames: &Mutex<Vec<PushFrame>>) -> usize {
    frames
        .lock()
        .unwrap()
        .iter()
        .filter(|frame| matches!(frame, PushFrame::BashCompleted(_)))
        .count()
}

#[test]
fn promotion_after_routed_foreground_exit_queues_one_completion() {
    let storage = tempfile::tempdir().unwrap();
    let (registry, _db, frames) = registry_with_db_and_frames(storage.path());
    let task = lifecycle_running_fixture(&registry, &storage);
    {
        let mut state = task.lock_state().unwrap();
        state
            .metadata
            .mark_terminal(BgTaskStatus::Completed, Some(0), None);
        assert!(
            state.metadata.completion_delivered,
            "a foreground exit starts out delivered"
        );
    }
    // The exit is routed while the call is still a foreground call, so
    // its notice is suppressed.
    registry.post_terminal_transition(&task, true).unwrap();
    assert!(registry
        .drain_completions_for_session(Some("session"))
        .is_empty());
    assert_eq!(completed_frame_count(&frames), 0);

    registry.promote(&task.task_id, "session").unwrap();
    assert_eq!(
        registry
            .drain_completions_for_session(Some("session"))
            .len(),
        1,
        "promoting a finished foreground task must queue its completion"
    );
    assert_eq!(completed_frame_count(&frames), 1);

    // A second promotion of the same finished task adds nothing.
    registry.promote(&task.task_id, "session").unwrap();
    assert_eq!(
        registry
            .drain_completions_for_session(Some("session"))
            .len(),
        1
    );
    assert_eq!(completed_frame_count(&frames), 1);
}

#[test]
fn promotion_completion_survives_in_flight_foreground_exit() {
    let storage = tempfile::tempdir().unwrap();
    let (registry, _db, frames) = registry_with_db_and_frames(storage.path());
    let task = lifecycle_running_fixture(&registry, &storage);
    let foreground = {
        let mut state = task.lock_state().unwrap();
        state
            .metadata
            .mark_terminal(BgTaskStatus::Completed, Some(0), None);
        assert!(state.metadata.completion_delivered);
        state.metadata.clone()
    };

    let (reached_tx, reached_rx) = crossbeam_channel::bounded(1);
    let (release_tx, release_rx) = crossbeam_channel::bounded(1);
    TERMINAL_PUBLICATION_GATES
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap()
        .insert(
            task.task_id.clone(),
            KillSignalGate {
                reached: reached_tx,
                release: release_rx,
            },
        );
    let promoting = registry.clone();
    let id = task.task_id.clone();
    let worker = std::thread::spawn(move || promoting.promote(&id, "session"));
    reached_rx.recv_timeout(Duration::from_secs(30)).unwrap();

    // The promotion has updated delivery state, but the exit publisher can
    // still arrive with the foreground snapshot it took before the update.
    registry.enqueue_completion_from_parts(
        &foreground,
        None,
        Some(&task.paths),
        true,
        None,
        CompletionTokenPolicy::Count,
    );
    release_tx.send(()).unwrap();
    worker.join().unwrap().unwrap();

    assert_eq!(registry.drain_completions().len(), 1);
    assert_eq!(completed_frame_count(&frames), 1);
}

#[test]
fn promotion_while_running_delivers_exactly_one_completion() {
    let storage = tempfile::tempdir().unwrap();
    let (registry, _db, frames) = registry_with_db_and_frames(storage.path());
    let task = lifecycle_running_fixture(&registry, &storage);
    registry.promote(&task.task_id, "session").unwrap();
    task.lock_state()
        .unwrap()
        .metadata
        .mark_terminal(BgTaskStatus::Completed, Some(0), None);
    registry.post_terminal_transition(&task, true).unwrap();
    registry.post_terminal_transition(&task, true).unwrap();
    assert_eq!(
        registry
            .drain_completions_for_session(Some("session"))
            .len(),
        1
    );
    assert_eq!(completed_frame_count(&frames), 1);

    // Once the session has acknowledged that notice, promoting the task
    // again must not send it a second time.
    registry.ack_completions_for_session(Some("session"), &[task.task_id.clone()]);
    assert!(registry
        .drain_completions_for_session(Some("session"))
        .is_empty());
    registry.promote(&task.task_id, "session").unwrap();
    assert!(registry
        .drain_completions_for_session(Some("session"))
        .is_empty());
    assert_eq!(completed_frame_count(&frames), 1);
}

#[test]
fn promotion_reopens_durable_foreground_delivery() {
    let storage = tempfile::tempdir().unwrap();
    let (registry, db, _frames) = registry_with_db_and_frames(storage.path());
    let task = lifecycle_running_fixture(&registry, &storage);
    task.lock_state().unwrap().metadata.completion_delivered = true;
    registry.write_current_task_row(&task);
    let row = || {
        crate::db::bash_tasks::get_bash_task(
            &db.lock().unwrap(),
            "opencode",
            "session",
            &task.task_id,
        )
        .unwrap()
        .unwrap()
    };
    assert!(row().completion_delivered);
    registry.promote(&task.task_id, "session").unwrap();
    assert!(row().status == "running");
    assert!(
        !row().completion_delivered,
        "promotion left the task durably delivered"
    );
}

#[test]
fn promotion_resets_delivery_after_pre_promotion_snapshots() {
    let storage = tempfile::tempdir().unwrap();
    let (registry, db, _frames) = registry_with_db_and_frames(storage.path());
    let task = lifecycle_running_fixture(&registry, &storage);
    let task_id = task.task_id.clone();
    let delivered = || {
        crate::db::bash_tasks::get_bash_task(&db.lock().unwrap(), "opencode", "session", &task_id)
            .unwrap()
            .unwrap()
            .completion_delivered
    };
    let mut before = DeferredDbWrites::new(&registry, &task);
    {
        let mut state = task.lock_state().unwrap();
        state.metadata.completion_delivered = true;
        registry
            .persist_task_locked(&task, &state.metadata, &mut before)
            .unwrap();
    }
    let (parked_tx, parked_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    *task.db_write_order.before_fenced_change.lock().unwrap() = Some(Box::new(move || {
        parked_tx.send(()).unwrap();
        release_rx.recv_timeout(CHILD_EXIT_LIVENESS_BOUND).unwrap();
    }));
    let promoting = {
        let registry = registry.clone();
        let task_id = task_id.clone();
        std::thread::spawn(move || registry.promote(&task_id, "session"))
    };
    parked_rx.recv_timeout(CHILD_EXIT_LIVENESS_BOUND).unwrap();
    assert!(delivered(), "the fence must drain the old delivered row");
    // The promotion fence holds the flush lock, but has not updated task
    // metadata. A deferred write can still queue the old foreground snapshot.
    let mut during = DeferredDbWrites::new(&registry, &task);
    {
        let state = task.lock_state().unwrap();
        registry
            .persist_task_locked(&task, &state.metadata, &mut during)
            .unwrap();
    }
    release_tx.send(()).unwrap();
    assert!(promoting.join().unwrap().unwrap());
    assert!(
        !delivered(),
        "promotion must reset the durable delivery bit"
    );
    drop(before);
    drop(during);
    assert!(!delivered(), "an old foreground snapshot undid promotion");
    assert!(!task.lock_state().unwrap().metadata.completion_delivered);
}

#[test]
fn lifecycle_poisoned_running_task_is_not_retired() {
    let registry = BgTaskRegistry::default();
    let dir = tempfile::tempdir().unwrap();
    let task = lifecycle_running_fixture(&registry, &dir);
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut state = task.lock_state().unwrap();
        state.kill_in_flight = true;
        panic!("poison task state");
    }));
    assert!(task.is_running());
    assert!(task.kill_in_flight());
}

#[test]
fn lifecycle_poisoned_task_still_polls_exit_marker() {
    let registry = BgTaskRegistry::default();
    let dir = tempfile::tempdir().unwrap();
    let task = lifecycle_running_fixture(&registry, &dir);
    {
        task.lock_state().unwrap().child_exit_observed = true;
    }
    fs::write(&task.paths.exit, "0").unwrap();
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _state = task.lock_state().unwrap();
        panic!("poison task state");
    }));
    registry.poll_task(&task).unwrap();
    assert!(task.snapshot(0).info.status.is_terminal());
}

#[test]
fn lifecycle_unchanged_cursor_does_not_wait_for_database() {
    let dir = tempfile::tempdir().unwrap();
    let (registry, db, _) = registry_with_db_and_frames(dir.path());
    registry
        .inner
        .persisted_watch_cursors
        .lock()
        .unwrap()
        .insert("cursor-task".into(), (1, 2, 3));
    let held = db.lock().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        registry.persist_task_watch_cursors("session", "cursor-task", 1, 2, 3);
        tx.send(()).unwrap();
    });
    let completed_while_locked = rx.recv_timeout(Duration::from_secs(30)).is_ok();
    drop(held);
    worker.join().unwrap();
    assert!(
        completed_while_locked,
        "unchanged cursors attempted database admission"
    );
}

#[cfg(unix)]
#[test]
fn lifecycle_concurrent_spawns_respect_single_background_slot() {
    let registry = BgTaskRegistry::default();
    let storage = tempfile::tempdir().unwrap();
    let barrier = Arc::new(std::sync::Barrier::new(2));
    let workers: Vec<_> = (0..2)
        .map(|_| {
            let registry = registry.clone();
            let storage = storage.path().to_path_buf();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                super::super::persistence::with_task_io_fault(
                    super::super::persistence::TaskIoFault::RunningDelay(Duration::from_millis(
                        300,
                    )),
                    || {
                        registry.spawn(
                            SpawnPlan::Unsandboxed,
                            "sleep 30",
                            "session".into(),
                            storage.clone(),
                            HashMap::new(),
                            crate::bash_background::HardKill::After(Duration::from_secs(60)),
                            None,
                            storage.clone(),
                            1,
                            true,
                            false,
                            Some(storage),
                        )
                    },
                )
            })
        })
        .collect();
    let admitted = workers
        .into_iter()
        .map(|worker| worker.join().unwrap())
        .filter(Result::is_ok)
        .count();
    registry.shutdown();
    assert_eq!(
        admitted, 1,
        "concurrent launches shared one unreserved slot"
    );
}

#[cfg(unix)]
#[test]
fn lifecycle_watchdog_pass_does_not_wait_for_timeout_signaling() {
    let registry = BgTaskRegistry::default();
    let dir = tempfile::tempdir().unwrap();
    let task = lifecycle_running_fixture(&registry, &dir);
    let mut command = std::process::Command::new("/bin/sleep");
    command.arg("30");
    super::super::process::start_new_session(&mut command);
    let child = command.spawn().unwrap();
    {
        let mut state = task.lock_state().unwrap();
        state.metadata.mark_running(child.id(), child.id() as i32);
        state.metadata.timeout_ms = Some(0);
        state.runtime = TaskRuntime::Piped(Some(child.into()));
        write_task(&task.paths.json, &state.metadata).unwrap();
    }
    registry
        .inner
        .watchdog_tasks
        .lock()
        .unwrap()
        .insert(task.task_id.clone(), task.clone());
    let (reached, release) = install_kill_signal_gate_for_test(&task.task_id);
    let (tx, rx) = std::sync::mpsc::channel();
    let worker_registry = registry.clone();
    let pass = std::thread::spawn(move || {
        super::super::watchdog::run_pass(
            &worker_registry,
            WatchdogPassCause::Tick,
            &mut HashMap::new(),
        );
        tx.send(()).unwrap();
    });
    reached.recv_timeout(Duration::from_secs(30)).unwrap();
    let progressed = rx.recv_timeout(Duration::from_secs(30)).is_ok();
    release.send(()).unwrap();
    pass.join().unwrap();
    registry.shutdown();
    assert!(
        progressed,
        "shared scheduler waited for a task's gated kill"
    );
}

#[test]
fn lifecycle_watchdog_releases_handles_after_a_terminal_wrapper_exits() {
    let registry = BgTaskRegistry::default();
    let dir = tempfile::tempdir().unwrap();
    let task_id = random_slug();
    let layout = create_task_layout(dir.path(), "session", &task_id).unwrap();
    let mut handles = TaskIoHandles::create(&layout, BgMode::Pipes, false).unwrap();
    #[cfg(unix)]
    let mut command = {
        let mut command = std::process::Command::new("/bin/sh");
        command.args(["-c", "read release"]);
        command
    };
    #[cfg(windows)]
    let mut command = {
        let mut command = std::process::Command::new("cmd.exe");
        command.args(["/d", "/c", "set /p release="]);
        command
    };
    let mut child = command.stdin(std::process::Stdio::piped()).spawn().unwrap();
    let gate = child.stdin.take().unwrap();
    let mut metadata = PersistedTask::starting(
        task_id.clone(),
        "session".into(),
        "fixture".into(),
        dir.path().into(),
        Some(dir.path().into()),
        None,
        false,
        false,
    );
    metadata.mark_running(child.id(), child.id() as i32);
    handles.write(TaskArtifact::Exit, b"0").unwrap();
    write_task_at(&layout, &metadata).unwrap();
    registry.insert_rehydrated_task(metadata, layout.paths, false).unwrap();
    let task = registry.task(&task_id).unwrap();
    {
        let mut state = task.lock_state().unwrap();
        state.runtime = TaskRuntime::Piped(Some(child.into()));
        state.io_handles = Some(handles);
    }
    #[cfg(windows)]
    let job = {
        let job = Arc::new(crate::local_secret::windows_job::WindowsJob::new().unwrap());
        let weak = Arc::downgrade(&job);
        *task.local_secret_job.lock().unwrap() = Some(job);
        weak
    };

    registry.finalize_from_marker(&task, ExitMarker::Code(0), None).unwrap();
    assert_eq!(task.snapshot(0).info.status, BgTaskStatus::Completed);
    let mut awaiting_reader = HashMap::new();
    let pass = |awaiting_reader: &mut HashMap<_, _>| {
        super::super::watchdog::run_pass(&registry, WatchdogPassCause::Tick, awaiting_reader);
        registry.inner.watchdog_tasks.lock().unwrap().contains_key(&task_id)
    };
    assert!(pass(&mut awaiting_reader), "the live wrapper must stay watched");
    assert!(task.lock_state().unwrap().io_handles.is_some());
    #[cfg(windows)]
    assert!(job.upgrade().is_some());

    drop(gate);
    let deadline = Instant::now() + Duration::from_secs(30);
    while pass(&mut awaiting_reader) {
        assert!(Instant::now() < deadline, "the exited wrapper was not retired");
        std::thread::sleep(Duration::from_millis(10));
    }
    let state = task.lock_state().unwrap();
    assert!(state.child_exit_observed);
    assert!(matches!(state.runtime, TaskRuntime::Piped(None)));
    assert!(state.io_handles.is_none(), "retirement left the I/O handles open");
    #[cfg(windows)]
    assert!(job.upgrade().is_none(), "retirement retained the per-call Job");
}

#[test]
fn lifecycle_terminal_observation_survives_persist_failure_and_retries() {
    let registry = BgTaskRegistry::default();
    let dir = tempfile::tempdir().unwrap();
    let task = lifecycle_running_fixture(&registry, &dir);
    let original = task.lock_state().unwrap().metadata.clone();
    task.holds_background_slot.store(true, Ordering::SeqCst);
    fs::remove_file(&task.paths.json).unwrap();
    fs::create_dir(&task.paths.json).unwrap();
    registry
        .inner
        .watchdog_tasks
        .lock()
        .unwrap()
        .insert(task.task_id.clone(), task.clone());
    let observed = registry.finalize_from_marker(&task, ExitMarker::Code(0), None);
    let terminal = task.snapshot(0).info.status;
    fs::remove_dir(&task.paths.json).unwrap();
    write_task(&task.paths.json, &original).unwrap();
    assert!(
        observed.is_ok(),
        "storage error prevented terminal publication: {observed:?}"
    );
    assert_eq!(terminal, BgTaskStatus::Completed);
    assert!(registry.background_slot_holders("session").own.is_empty());
    super::super::watchdog::run_pass(&registry, WatchdogPassCause::Tick, &mut HashMap::new());
    assert_eq!(
        read_task(&task.paths.json).unwrap().status,
        BgTaskStatus::Completed
    );
}

#[test]
fn lifecycle_root_identity_io_runs_without_registry_or_task_locks() {
    let registry = BgTaskRegistry::default();
    let dir = tempfile::tempdir().unwrap();
    let task = lifecycle_running_fixture(&registry, &dir);
    let probe_registry = registry.clone();
    let calls = Arc::new(AtomicUsize::new(0));
    let probe_calls = calls.clone();
    ROOT_LOCK_PROBE.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move || {
            probe_calls.fetch_add(1, Ordering::SeqCst);
            assert!(
                probe_registry.inner.tasks.try_lock().is_ok(),
                "filesystem operation held registry lock"
            );
            assert!(
                task.state.try_lock().is_ok(),
                "filesystem operation held task state lock"
            );
        }))
    });
    registry.kill_running_tasks_for_root(dir.path());
    ROOT_LOCK_PROBE.with(|hook| hook.borrow_mut().take());
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "root reclaim resolves only its input; task root identities are cached at registration"
    );
}

#[test]
fn root_reclaim_compares_windows_verbatim_spellings() {
    for (verbatim, plain) in [
        (r"\\?\C:\work\gone", r"C:\work\gone"),
        (r"\\?\UNC\server\share\gone", r"\\server\share\gone"),
        (r"\\?\c:\work\gone", "C:/work/gone"),
    ] {
        assert!(
            reclaim_root_paths_match(Path::new(verbatim), Path::new(plain), true),
            "{verbatim} must match {plain}"
        );
        assert!(
            reclaim_root_paths_match(Path::new(plain), Path::new(verbatim), true),
            "{plain} must match {verbatim}"
        );
        assert!(
            !reclaim_root_paths_match(Path::new(verbatim), Path::new(plain), false),
            "non-Windows comparisons must keep literal path identity"
        );
    }
    assert!(!reclaim_root_paths_match(
        Path::new(r"\\?\C:\work\gone"),
        Path::new(r"C:\work\other"),
        true
    ));
    assert!(!reclaim_root_paths_match(
        Path::new(r"\\?\Volume{1234}\gone"),
        Path::new(r"Volume{1234}\gone"),
        true
    ));
}

#[test]
fn lifecycle_detach_reaches_all_active_waits() {
    let registry = BgTaskRegistry::default();
    registry.begin_wait_mode_session("session", "first");
    registry.begin_wait_mode_session("session", "second");
    assert!(registry.signal_wait_mode_detach("session"));
    assert!(registry.take_wait_mode_detach("session"));
    assert!(registry.take_wait_mode_detach("session"));
    registry.end_wait_mode_session("session", "first");
    registry.end_wait_mode_session("session", "second");
    assert!(!registry.take_wait_mode_detach("session"));
}

#[test]
fn pending_detach_before_wait_start() {
    let registry = BgTaskRegistry::default();
    assert!(!registry.request_wait_mode_detach("session"));
    registry.begin_wait_mode_session("session", "first");
    assert!(registry.take_task_wait_mode_detach("session", "first"));
    registry.begin_wait_mode_session("session", "second");
    assert!(!registry.take_task_wait_mode_detach("session", "second"));
}

#[test]
fn pending_detach_during_wait() {
    let registry = BgTaskRegistry::default();
    registry.begin_wait_mode_session("session", "first");
    assert!(registry.request_wait_mode_detach("session"));
    assert!(registry.take_task_wait_mode_detach("session", "first"));
}

#[test]
fn pending_detach_delivery_clears_previous_turn() {
    let registry = BgTaskRegistry::default();
    registry.request_wait_mode_detach("session");
    registry.clear_pending_wait_detach("session");
    registry.begin_wait_mode_session("session", "next-turn");
    assert!(!registry.take_task_wait_mode_detach("session", "next-turn"));
}

#[test]
fn pending_detach_is_session_scoped() {
    let registry = BgTaskRegistry::default();
    registry.request_wait_mode_detach("other");
    registry.begin_wait_mode_session("session", "task");
    assert!(!registry.take_task_wait_mode_detach("session", "task"));
    registry.begin_wait_mode_session("other", "other-task");
    assert!(registry.take_task_wait_mode_detach("other", "other-task"));
}

#[test]
fn pending_detach_registration_is_atomic_with_admission() {
    let registry = BgTaskRegistry::default();
    let other = registry.clone();
    let (registered_tx, registered_rx) = std::sync::mpsc::channel();
    let (admitted_tx, admitted_rx) = std::sync::mpsc::channel();
    let admission = std::thread::spawn(move || {
        registered_rx.recv().unwrap();
        // Probe the exact registration boundary, rather than relying on
        // scheduler timing to land a message inside the critical section.
        let locked = other.inner.wait_detach.try_lock().is_err();
        if locked {
            admitted_tx.send(locked).unwrap();
            other.request_wait_mode_detach("session");
        } else {
            other.request_wait_mode_detach("session");
            admitted_tx.send(locked).unwrap();
        }
    });
    let mut admission_blocked = false;
    registry.begin_wait_mode_session_at("session", "task", || {
        registered_tx.send(()).unwrap();
        admission_blocked = admitted_rx.recv().unwrap();
    });
    admission.join().unwrap();
    assert!(registry.take_task_wait_mode_detach("session", "task"));
    assert!(
        admission_blocked,
        "admission must share the registration lock"
    );
}

#[test]
fn pending_detach_expires_without_delivery_hook() {
    let registry = BgTaskRegistry::default();
    registry.request_wait_mode_detach("session");
    registry
        .inner
        .wait_detach
        .lock()
        .unwrap()
        .pending
        .insert("session".into(), Instant::now() - PENDING_WAIT_DETACH_TTL);
    registry.begin_wait_mode_session("session", "task");
    assert!(!registry.take_task_wait_mode_detach("session", "task"));
}

#[test]
fn lifecycle_new_wait_does_not_clear_pending_detach() {
    let registry = BgTaskRegistry::default();
    registry.begin_wait_mode_session("session", "first");
    assert!(registry.signal_wait_mode_detach("session"));
    registry.begin_wait_mode_session("session", "second");
    assert!(registry.take_wait_mode_detach("session"));
}

#[cfg(target_os = "linux")]
#[test]
fn lifecycle_abort_attempts_every_task_and_retains_failures() {
    let registry = BgTaskRegistry::default();
    let dir = tempfile::tempdir().unwrap();
    let first = lifecycle_running_fixture(&registry, &dir);
    let second = lifecycle_running_fixture(&registry, &dir);
    registry.register_foreground_task("session", &first.task_id);
    registry.register_foreground_task("session", &second.task_id);
    let failing_id = registry.inner.wait_registered_tasks.lock().unwrap()["session"]
        .iter()
        .next()
        .unwrap()
        .clone();
    let failing = registry.task_for_session(&failing_id, "session").unwrap();
    let other = if failing_id == first.task_id {
        second
    } else {
        first
    };
    // The wrapper exited, but the task's cgroup still needs stopping.
    // Make the cgroup kill fail without preventing either state save.
    fs::write(&failing.paths.exit, b"0").unwrap();
    let cgroup = dir.path().join("fake-cgroup");
    fs::create_dir_all(cgroup.join("cgroup.kill")).unwrap();
    registry
        .inner
        .task_scopes
        .register(super::super::task_scope::handle_for_test(
            &failing_id,
            cgroup,
        ));
    assert!(registry
        .abort_inflight("session")
        .unwrap_err()
        .contains("scope could not be killed"));
    assert!(other.state.lock().unwrap().metadata.is_terminal());
    assert!(registry.inner.wait_registered_tasks.lock().unwrap()["session"].contains(&failing_id));
}

#[test]
fn killed_exit_marker_sets_nonzero_sentinel_exit_code() {
    let metadata = PersistedTask::starting(
        "task".to_string(),
        "session".to_string(),
        "cargo test".to_string(),
        PathBuf::from("/tmp"),
        None,
        None,
        true,
        true,
    );

    let terminal = terminal_metadata_from_marker(metadata, ExitMarker::Killed, None);

    assert_eq!(terminal.status, BgTaskStatus::Killed);
    assert_eq!(terminal.exit_code, Some(137));
}

/// The command took 18 seconds. AFT was down when it ended and finds the
/// marker 16 seconds later.
#[test]
fn a_command_that_ended_while_aft_was_down_shows_its_own_duration() {
    let registry = BgTaskRegistry::default();
    let dir = tempfile::tempdir().unwrap();
    let task = lifecycle_running_fixture(&registry, &dir);
    let mut metadata = task.lock_state().unwrap().metadata.clone();
    let now = unix_millis() / 1000;
    metadata.started_at = (now - 34) * 1000;
    fs::write(&task.paths.exit, "0").unwrap();
    let replayed = |ended: u64| {
        let time = filetime::FileTime::from_unix_time(ended as i64, 0);
        filetime::set_file_mtime(&task.paths.exit, time).unwrap();
        let marker = read_exit_marker(&task.paths).unwrap().unwrap();
        scope_runtime::replay_terminal_metadata(metadata.clone(), &task.paths, marker, None, None)
    };

    let found = replayed(now - 16);
    assert_eq!(found.exit_code, Some(0));
    assert_eq!(found.finished_at, Some((now - 16) * 1000));
    assert_eq!(found.duration_ms, Some(18_000));

    // A changed clock never gives an end before the start or in the future.
    assert_eq!(replayed(now - 60).duration_ms, Some(0));
    assert!(replayed(now + 3600).finished_at.unwrap() <= unix_millis());
}

/// Spawn a child process that exits immediately and return it after
/// it has terminated. Used by reap_child tests to simulate the
/// "child exists and is dead" state when the watchdog has already
/// nulled out the original child handle.
fn spawn_dead_child() -> (Child, ProcessIdentity) {
    #[cfg(unix)]
    let mut cmd = std::process::Command::new("true");
    #[cfg(windows)]
    let mut cmd = {
        let mut c = std::process::Command::new("cmd");
        c.args(["/c", "exit", "0"]);
        c
    };
    cmd.stdin(std::process::Stdio::null());
    cmd.stdout(std::process::Stdio::null());
    cmd.stderr(std::process::Stdio::null());
    let mut child: Child = cmd
        .spawn()
        .expect("spawn replacement child for reap test")
        .into();
    let identity = ProcessIdentity::of(child.id()).expect("read owned child start time");
    // Poll try_wait() until the child actually exits, instead of calling
    // wait() which closes the OS handle. On Windows, after wait()
    // closes the handle, subsequent try_wait() calls (which reap_child
    // depends on) return Err — the test was inadvertently giving
    // reap_child an unusable child handle. Polling try_wait() keeps the
    // handle open and observes natural exit, matching the production
    // shape where the watchdog discovers an exited child for the first
    // time.
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if started.elapsed() > CHILD_EXIT_LIVENESS_BOUND {
                    panic!("dead-child stand-in did not exit within the liveness bound");
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => panic!("dead-child try_wait failed: {error}"),
        }
    }
    (child, identity)
}

#[test]
fn terminal_child_reaper_observes_exit_before_releasing_handle() {
    let (child, _identity) = spawn_dead_child();
    let mut child = Some(child);

    assert!(
        reap_piped_child(&mut child),
        "the terminal reaper must observe process exit before cleanup"
    );
    assert!(
        child.is_none(),
        "the exited process handle must be released"
    );
}

#[test]
fn reclaimed_root_kills_running_task_and_persists_reason() {
    let registry = BgTaskRegistry::default();
    let root = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let task_id = registry
        .spawn(
            SpawnPlan::Unsandboxed,
            LONG_RUNNING_COMMAND,
            "session".to_string(),
            root.path().to_path_buf(),
            HashMap::new(),
            crate::bash_background::HardKill::After(Duration::from_secs(30)),
            None,
            storage.path().to_path_buf(),
            10,
            true,
            false,
            Some(root.path().to_path_buf()),
        )
        .unwrap();
    let pid = registry
        .status(
            &task_id,
            "session",
            Some(root.path()),
            Some(storage.path()),
            0,
        )
        .unwrap()
        .child_pid
        .unwrap();
    assert!(is_process_alive(pid));

    assert_eq!(registry.kill_running_tasks_for_root(root.path()), 1);
    let deadline = Instant::now() + CHILD_EXIT_LIVENESS_BOUND;
    while is_process_alive(pid) {
        assert!(
            Instant::now() < deadline,
            "reclaimed task process survived kill"
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    let snapshot = registry
        .status(
            &task_id,
            "session",
            Some(root.path()),
            Some(storage.path()),
            0,
        )
        .unwrap();
    // A Failed/Completed status here means the command ended on its own
    // before the kill reached it; the exit code says how.
    assert_eq!(
        snapshot.info.status,
        BgTaskStatus::Killed,
        "exit_code={:?} status_reason={:?}",
        snapshot.exit_code,
        snapshot.info.status_reason
    );
    assert_eq!(
        snapshot.info.status_reason.as_deref(),
        Some(ROOT_RECLAIMED_REASON)
    );
    let completions = registry.pending_completions_for_session("session");
    assert_eq!(completions.len(), 1);
    assert!(completions[0].tokens_skipped);
    assert_eq!(completions[0].original_tokens, None);
    assert_eq!(completions[0].compressed_tokens, None);
    let persisted = read_task(
        &registry
            .task_json_path(&task_id, "session")
            .expect("reclaimed task metadata path"),
    )
    .expect("persisted reclaimed task");
    assert_eq!(
        persisted.status_reason.as_deref(),
        Some(ROOT_RECLAIMED_REASON)
    );
    let completion = registry
        .drain_completions_for_session(Some("session"))
        .pop()
        .expect("reclaimed task completion");
    assert_eq!(
        completion.status_reason.as_deref(),
        Some(ROOT_RECLAIMED_REASON)
    );
    registry.detach();
}

/// Kill tests treat `LONG_RUNNING_COMMAND` as still running when they
/// reach it. Check that directly: the command takes about five seconds, so
/// it must not be terminal three seconds after spawn. A fixture that
/// exits early (as `timeout /t` did whenever PATH resolved GNU coreutils
/// `timeout`) fails here with its exit code, instead of intermittently
/// turning a kill test's expected `Killed` into `Failed`.
#[cfg(windows)]
#[test]
fn windows_long_running_command_fixture_keeps_running() {
    let registry = BgTaskRegistry::default();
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
    let window_end = Instant::now() + Duration::from_secs(3);
    while Instant::now() < window_end {
        let snapshot = registry
            .status(&task_id, "session", Some(dir.path()), Some(dir.path()), 0)
            .unwrap();
        assert!(
            !snapshot.info.status.is_terminal(),
            "LONG_RUNNING_COMMAND ended early: status={:?} exit_code={:?}",
            snapshot.info.status,
            snapshot.exit_code
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    // Tests append to this command's stdout file and read their own bytes
    // back; anything it printed would overwrite them.
    let task = registry.task_for_session(&task_id, "session").unwrap();
    assert_eq!(
        std::fs::read(&task.paths.stdout).unwrap(),
        b"",
        "LONG_RUNNING_COMMAND must print nothing"
    );
    registry
        .kill_with_status(&task_id, "session", BgTaskStatus::Killed)
        .unwrap();
    registry.detach();
}

#[test]
fn reclaimed_root_kills_pty_task_and_preserves_reason() {
    let registry = BgTaskRegistry::default();
    let root = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let command = "sleep 30";
    let task_id = registry
        .spawn_pty(
            SpawnPlan::Unsandboxed,
            command,
            "session".to_string(),
            root.path().to_path_buf(),
            HashMap::new(),
            crate::bash_background::HardKill::After(Duration::from_secs(60)),
            None,
            storage.path().to_path_buf(),
            10,
            true,
            false,
            Some(root.path().to_path_buf()),
            24,
            80,
        )
        .unwrap();
    let pid = registry
        .status(
            &task_id,
            "session",
            Some(root.path()),
            Some(storage.path()),
            0,
        )
        .unwrap()
        .child_pid
        .unwrap();
    assert!(is_process_alive(pid));

    assert_eq!(registry.kill_running_tasks_for_root(root.path()), 1);
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let snapshot = registry
            .status(
                &task_id,
                "session",
                Some(root.path()),
                Some(storage.path()),
                0,
            )
            .unwrap();
        if snapshot.info.status.is_terminal() {
            assert_eq!(snapshot.info.status, BgTaskStatus::Killed);
            assert_eq!(
                snapshot.info.status_reason.as_deref(),
                Some(ROOT_RECLAIMED_REASON)
            );
            break;
        }
        assert!(
            Instant::now() < deadline,
            "reclaimed PTY task did not terminate"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(!is_process_alive(pid));
    // The terminal status and the completion frame are written by
    // different actors (kill finalize vs the watchdog's terminal-transition
    // scan), so the completion can trail the observed Killed status. Poll
    // the drain rather than reading it once.
    let completion = loop {
        if let Some(completion) = registry
            .drain_completions_for_session(Some("session"))
            .pop()
        {
            break completion;
        }
        assert!(
            Instant::now() < deadline,
            "reclaimed PTY completion never arrived"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(
        completion.status_reason.as_deref(),
        Some(ROOT_RECLAIMED_REASON)
    );
    registry.detach();
}

/// Path of an open descriptor of this process, read from the kernel.
#[cfg(target_os = "linux")]
fn descriptor_path(fd: i32) -> Option<PathBuf> {
    fs::read_link(format!("/proc/self/fd/{fd}")).ok()
}

/// Path of an open descriptor of this process, read from the kernel.
#[cfg(target_os = "macos")]
fn descriptor_path(fd: i32) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let mut buf = vec![0u8; libc::PATH_MAX as usize];
    // SAFETY: F_GETPATH writes at most PATH_MAX bytes, NUL-terminated,
    // into the buffer; a closed or reused descriptor only returns -1.
    if unsafe { libc::fcntl(fd, libc::F_GETPATH, buf.as_mut_ptr()) } == -1 {
        return None;
    }
    let len = buf.iter().position(|byte| *byte == 0)?;
    Some(PathBuf::from(std::ffi::OsStr::from_bytes(&buf[..len])))
}

/// Counts this process's real open descriptors (files and directories)
/// whose path lies under `root`, by walking the kernel's descriptor table.
/// Other tests running in parallel use their own temp directories, so
/// they never land under `root`.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn open_descriptors_under(root: &Path) -> usize {
    let fd_dir = if Path::new("/proc/self/fd").is_dir() {
        "/proc/self/fd"
    } else {
        "/dev/fd"
    };
    let fds: Vec<i32> = fs::read_dir(fd_dir)
        .unwrap()
        .flatten()
        .filter_map(|entry| entry.file_name().to_str()?.parse().ok())
        .collect();
    fds.into_iter()
        .filter(|fd| descriptor_path(*fd).is_some_and(|path| path.starts_with(root)))
        .count()
}

/// Finished tasks close their pre-opened output handles: the descriptors
/// the process holds under the session's task directory return to the
/// baseline instead of growing by about 8 per task until the process
/// exits. Covers tasks that exit on their own, a killed task and a PTY
/// task.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn finished_tasks_release_their_io_descriptors() {
    const QUICK_TASKS: usize = 6;
    let registry = BgTaskRegistry::default();
    let storage = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let session = "ses-descriptor-release";
    let session_dir = fs::canonicalize(storage.path()).unwrap().join(
        session_tasks_dir(storage.path(), session)
            .strip_prefix(storage.path())
            .unwrap(),
    );
    let baseline = open_descriptors_under(&session_dir);
    let spawn = |command: &str| {
        registry
            .spawn(
                SpawnPlan::Unsandboxed,
                command,
                session.to_string(),
                project.path().to_path_buf(),
                HashMap::new(),
                crate::bash_background::HardKill::After(Duration::from_secs(30)),
                None,
                storage.path().to_path_buf(),
                QUICK_TASKS * 2,
                false,
                false,
                Some(project.path().to_path_buf()),
            )
            .unwrap()
    };

    let mut task_ids: Vec<String> = (0..QUICK_TASKS)
        .map(|_| spawn(QUICK_SUCCESS_COMMAND))
        .collect();
    let killed = spawn(LONG_RUNNING_COMMAND);
    let pty = registry
        .spawn_pty(
            SpawnPlan::Unsandboxed,
            "printf pty-done",
            session.to_string(),
            project.path().to_path_buf(),
            HashMap::new(),
            crate::bash_background::HardKill::After(Duration::from_secs(30)),
            None,
            storage.path().to_path_buf(),
            QUICK_TASKS * 2,
            false,
            false,
            Some(project.path().to_path_buf()),
            24,
            80,
        )
        .unwrap();
    let running = open_descriptors_under(&session_dir);
    assert!(
        running > baseline,
        "the counter must see live task handles (baseline {baseline}, running {running})"
    );
    let snapshot = registry
        .kill_with_status(&killed, session, BgTaskStatus::Killed)
        .unwrap();
    assert_eq!(snapshot.info.status, BgTaskStatus::Killed);
    task_ids.push(killed);
    task_ids.push(pty);
    for task_id in &task_ids {
        wait_for_terminal_snapshot(&registry, task_id, session, project.path(), storage.path());
    }

    // The watchdog thread may be finishing a transition that a status
    // poll already reported terminal; give it a moment to close up.
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut open = open_descriptors_under(&session_dir);
    while open > baseline && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
        open = open_descriptors_under(&session_dir);
    }
    assert_eq!(
        open,
        baseline,
        "{} finished tasks still hold {} descriptors under {}",
        task_ids.len(),
        open - baseline,
        session_dir.display()
    );
    assert_eq!(
        registry.inner.tasks.lock().unwrap().len(),
        task_ids.len(),
        "releasing handles must not drop the tasks themselves"
    );
}

/// An observed child exit gets one watchdog pass for its marker to land;
/// the next pass fails the task if the marker is still absent.
#[test]
fn reap_child_marks_failed_when_child_exits_without_exit_marker() {
    let registry = BgTaskRegistry::new(Arc::new(Mutex::new(None)));
    let dir = tempfile::tempdir().unwrap();
    let task_id = random_slug();
    let layout = create_task_layout(dir.path(), "session", &task_id).unwrap();

    // This test exercises reaping, not shell startup. Own a direct child
    // and wait for its exit instead of racing a wrapper and the watchdog.
    // The production wrapper must observe the first wait so it can retain
    // the exit status after the kernel has reaped the process.
    #[cfg(unix)]
    let mut command = std::process::Command::new("true");
    #[cfg(windows)]
    let mut command = {
        let mut command = std::process::Command::new("cmd");
        command.args(["/c", "exit", "0"]);
        command
    };
    let mut child: Child = command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn child for reap test")
        .into();

    let mut metadata = PersistedTask::starting(
        task_id.clone(),
        "session".to_string(),
        QUICK_SUCCESS_COMMAND.to_string(),
        dir.path().to_path_buf(),
        Some(dir.path().to_path_buf()),
        Some(30_000),
        true,
        false,
    );
    metadata.mark_running(child.id(), child.id() as i32);
    assert!(metadata.child_start_time_ms.is_some());
    assert!(child.wait().expect("wait for child exit").success());
    assert!(child.try_wait().unwrap().is_some());
    write_task_at(&layout, &metadata).unwrap();
    // Restore the task from metadata without starting the watchdog. Restored
    // tasks have no open output handles, so reaping cannot write an exit
    // marker on the child's behalf. This models a wrapper that crashed
    // before it could publish its exit code.
    registry
        .insert_rehydrated_task(metadata, layout.paths.clone(), false)
        .unwrap();
    let task = registry.task_for_session(&task_id, "session").unwrap();
    task.lock_state().unwrap().runtime = TaskRuntime::Piped(Some(child));

    // Sanity: task is still Running per metadata (replay/poll hasn't
    // observed the missing marker yet).
    assert!(
        task.is_running(),
        "precondition: metadata.status == Running"
    );
    assert!(
        !task.paths.exit.exists(),
        "precondition: exit marker absent"
    );

    // First watchdog observation is intentionally insufficient to
    // declare failure. A missing marker may just mean the wrapper is
    // still completing its tmp-file-to-marker rename, so reap_child only
    // drops the child handle and switches to detached PID monitoring.
    registry.reap_child(&task);

    {
        let state = task.lock_state().unwrap();
        assert_eq!(
            state.metadata.status,
            BgTaskStatus::Running,
            "first reap must leave status Running while waiting one pass for marker"
        );
        assert_eq!(
            state.metadata.status_reason, None,
            "first reap must not record a failure reason"
        );
        assert!(
            matches!(state.runtime, TaskRuntime::Piped(None)),
            "child handle must be released after first reap"
        );
        assert!(
            state.detached,
            "task must be marked detached after first reap"
        );
    }

    // Second watchdog observation sees the detached PID is dead and the
    // marker is still absent. That is strong enough evidence that the
    // wrapper exited without persisting an exit code.
    registry.reap_child(&task);

    let state = task.lock_state().unwrap();
    assert!(
        state.metadata.status.is_terminal(),
        "second reap must transition to terminal when PID dead and no marker. Got status={:?}",
        state.metadata.status
    );
    assert_eq!(
        state.metadata.status,
        BgTaskStatus::Failed,
        "must specifically be Failed (not Killed): status={:?}",
        state.metadata.status
    );
    assert_eq!(
        state.metadata.status_reason.as_deref(),
        Some("process exited without exit marker"),
        "reason must match replay path's wording: {:?}",
        state.metadata.status_reason
    );
    assert!(
        matches!(state.runtime, TaskRuntime::Piped(None)),
        "child handle must stay released after second reap"
    );
    assert!(
        state.detached,
        "task must remain detached after second reap"
    );
}

/// Companion to the above: when the exit marker DOES exist on disk
/// at reap_child time, reap_child must NOT mark the task Failed.
/// Instead it leaves status=Running and lets the next poll_task()
/// cycle finalize via the marker.
#[test]
fn reap_child_preserves_running_when_exit_marker_exists() {
    let registry = BgTaskRegistry::new(Arc::new(Mutex::new(None)));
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

    let task = registry.task_for_session(&task_id, "session").unwrap();

    // Wait for child to exit AND for the marker to land. Both happen
    // shortly after the wrapper finishes — but we want both observed.
    let started = Instant::now();
    loop {
        let exited = {
            let mut state = task.lock_state().unwrap();
            match &mut state.runtime {
                TaskRuntime::Piped(Some(child)) => matches!(child.try_wait(), Ok(Some(_))),
                _ => true,
            }
        };
        if exited && task.paths.exit.exists() {
            break;
        }
        assert!(
            started.elapsed() < CHILD_EXIT_LIVENESS_BOUND,
            "child should exit and write marker quickly"
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    // Stop the watchdog so it doesn't race with our manual reap_child.
    // On fast Windows runners the watchdog can call poll_task (which
    // finalizes via marker) before this test asserts the
    // "marker exists, status still Running" invariant. We want
    // exclusive control over the reap path.
    registry
        .inner
        .shutdown
        .store(true, std::sync::atomic::Ordering::SeqCst);
    std::thread::sleep(Duration::from_millis(550));

    // If the watchdog already finalized the task before we stopped it,
    // restore the test setup: reset status to Running and ensure the
    // marker file is still on disk. We're testing reap_child's
    // behavior when called manually with both child-exited AND
    // marker-present, regardless of whether the watchdog beat us.
    {
        let mut state = task.lock_state().unwrap();
        state.metadata.status = BgTaskStatus::Running;
        state.metadata.status_reason = None;
        if matches!(state.runtime, TaskRuntime::Piped(None)) {
            let (child, identity) = spawn_dead_child();
            state.metadata.child_pid = Some(identity.pid);
            state.metadata.child_start_time_ms = Some(identity.started_at_ms);
            state.metadata.pgid = Some(identity.pid as i32);
            state.runtime = TaskRuntime::Piped(Some(child));
        }
    }
    *task.terminal_at.lock().unwrap() = None;
    // Make sure the marker is still on disk (poll_task removes it on
    // finalization). Recreate it if needed.
    if !task.paths.exit.exists() {
        std::fs::write(&task.paths.exit, "0").expect("write replacement exit marker");
    }

    // reap_child sees: child exited, marker exists. It should:
    //  - drop state.child / set state.detached = true
    //  - NOT change status (poll_task will finalize via marker next tick)
    registry.reap_child(&task);

    let state = task.lock_state().unwrap();
    assert!(
        matches!(state.runtime, TaskRuntime::Piped(None)),
        "child handle still released even when marker exists"
    );
    assert!(
        state.detached,
        "task still marked detached even when marker exists"
    );
    // Status remains Running because reap_child defers to poll_task
    // when a marker exists. It would be wrong for reap to record the
    // marker outcome (poll_task does that with proper exit-code
    // parsing).
    assert_eq!(
        state.metadata.status,
        BgTaskStatus::Running,
        "reap_child must defer to poll_task when marker exists"
    );
}

/// Read a process's `ps` state string ("Z", "S", "R", etc). Returns
/// `None` once the PID has been fully reaped (no row), which is the
/// post-reap state we want.
#[cfg(unix)]
fn pid_stat(pid: u32) -> Option<String> {
    let output = std::process::Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stat = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if stat.is_empty() {
        None
    } else {
        Some(stat)
    }
}

/// A `<defunct>` zombie carries `ps` state starting with 'Z'.
#[cfg(unix)]
fn is_zombie(pid: u32) -> bool {
    pid_stat(pid).is_some_and(|stat| stat.starts_with('Z'))
}

/// Spawn a child that exits immediately and wait — via `ps`, NOT
/// `try_wait()`/`wait()` — until it is observably a `<defunct>` zombie,
/// then return the still-unreaped handle. This reproduces the exact
/// state issue #91 leaves behind: an exited OS child whose parent has
/// not reaped it.
#[cfg(unix)]
fn spawn_unreaped_zombie() -> std::process::Child {
    let child = std::process::Command::new("true")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn zombie stand-in");
    let pid = child.id();
    let started = Instant::now();
    while !is_zombie(pid) {
        assert!(
            started.elapsed() < CHILD_EXIT_LIVENESS_BOUND,
            "stand-in child should become a zombie within the liveness bound"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    // Return WITHOUT reaping — the handle still owns an unwaited zombie.
    child
}

/// Regression test for issue #91: the exit-marker terminal path
/// (`poll_task` -> `finalize_from_marker`) must REAP the direct child
/// handle, not merely drop it. Dropping a `std::process::Child` does not
/// `wait()` on Unix, so the exited child lingers as a `[mv] <defunct>`
/// zombie until AFT exits.
///
/// We install a known-unreaped zombie into the task's child slot and
/// drive the marker finalize path, then assert the child is gone (reaped)
/// rather than still `<defunct>`.
#[cfg(unix)]
#[test]
fn finalize_from_marker_reaps_child_no_zombie() {
    use std::sync::atomic::Ordering;

    let registry = BgTaskRegistry::new(Arc::new(Mutex::new(None)));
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

    // Stop the watchdog so the ONLY terminal-transition path under test
    // is the exit-marker finalize (not reap_child's try_wait, which would
    // reap the child for us and mask the bug).
    registry.inner.shutdown.store(true, Ordering::SeqCst);
    std::thread::sleep(Duration::from_millis(550));

    let task = registry.task_for_session(&task_id, "session").unwrap();

    // Wait for the wrapper's exit marker to land. We deliberately do NOT
    // call try_wait()/wait() on the real child here — doing so would reap
    // it and defeat the test.
    let started = Instant::now();
    while !task.paths.exit.exists() {
        assert!(
            started.elapsed() < CHILD_EXIT_LIVENESS_BOUND,
            "exit marker should land quickly for `true`"
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    // Reset to a fresh Running shape and install a guaranteed-unreaped
    // zombie as the child handle, so the finalize path's reap behavior is
    // exercised deterministically regardless of how the real child was
    // handled. Persist Running so update_task's terminal-rollback guard
    // sees a non-terminal starting point.
    let zombie_pid;
    {
        let mut state = task.lock_state().unwrap();
        state.metadata.status = BgTaskStatus::Running;
        state.metadata.status_reason = None;
        state.metadata.exit_code = None;
        state.metadata.finished_at = None;
        state.metadata.duration_ms = None;
        crate::bash_background::persistence::write_task(&task.paths.json, &state.metadata)
            .expect("persist reset Running metadata");
        let zombie = spawn_unreaped_zombie();
        zombie_pid = zombie.id();
        state.runtime = TaskRuntime::Piped(Some(zombie.into()));
    }
    *task.terminal_at.lock().unwrap() = None;

    // Precondition: the installed child is genuinely a `<defunct>` zombie.
    assert!(
        is_zombie(zombie_pid),
        "precondition: stand-in child {zombie_pid} must be a zombie before finalize"
    );

    // Drive the exit-marker terminal path. Before the fix this nulled the
    // Child handle without wait(), leaving the zombie behind.
    registry.poll_task(&task).unwrap();

    {
        let state = task.lock_state().unwrap();
        assert!(
            matches!(state.runtime, TaskRuntime::Piped(None)),
            "child handle must be released after marker finalize"
        );
        assert!(
            state.metadata.status.is_terminal(),
            "task must be terminal after marker finalize: {:?}",
            state.metadata.status
        );
    }

    // The core assertion: the child must have been REAPED, not just
    // dropped. A reaped PID has no `ps` row (or at minimum is not 'Z').
    assert!(
        !is_zombie(zombie_pid),
        "issue #91 regression: child {zombie_pid} left as <defunct> zombie \
             after the exit-marker terminal transition"
    );
}

/// The terminal transition writes the task's JSON and mirrors it into
/// aft.db. The aft.db mutex is shared by the whole process and can be
/// contended for seconds (a restart's replay herd held it for 25 s), so
/// the finalize must not wait for it while holding the task's state lock:
/// every reader of that state, the subc frame loop included, would wait
/// too. The database row must still end at the terminal state.
#[cfg(unix)]
#[test]
fn finalize_releases_task_state_while_aft_db_mutex_is_held() {
    use std::sync::atomic::Ordering;

    let storage = tempfile::tempdir().unwrap();
    let (registry, db, _frames) = registry_with_db_and_frames(storage.path());
    let task_id = registry
        .spawn(
            SpawnPlan::Unsandboxed,
            QUICK_SUCCESS_COMMAND,
            "session".to_string(),
            storage.path().to_path_buf(),
            HashMap::new(),
            crate::bash_background::HardKill::After(Duration::from_secs(30)),
            None,
            storage.path().to_path_buf(),
            10,
            true,
            false,
            Some(storage.path().to_path_buf()),
        )
        .unwrap();
    // Stop the watchdog so only the explicit poll_task call below can
    // run the terminal transition.
    registry.inner.shutdown.store(true, Ordering::SeqCst);
    std::thread::sleep(Duration::from_millis(550));
    let task = registry.task_for_session(&task_id, "session").unwrap();
    let started = Instant::now();
    while !task.paths.exit.exists() {
        assert!(started.elapsed() < CHILD_EXIT_LIVENESS_BOUND);
        std::thread::sleep(Duration::from_millis(20));
    }
    {
        let mut state = task.lock_state().unwrap();
        state.metadata.status = BgTaskStatus::Running;
        state.metadata.status_reason = None;
        state.metadata.exit_code = None;
        state.metadata.finished_at = None;
        state.metadata.duration_ms = None;
        state.terminal_output_cache = None;
        write_task(&task.paths.json, &state.metadata).expect("persist Running");
    }
    *task.terminal_at.lock().unwrap() = None;

    let db_guard = db.lock().unwrap();
    let finalizer = {
        let registry = registry.clone();
        let task = Arc::clone(&task);
        std::thread::spawn(move || registry.poll_task(&task))
    };

    // The JSON write lands before the database write is attempted.
    let json_by = Instant::now() + Duration::from_secs(10);
    while !read_task(&task.paths.json)
        .map(|metadata| metadata.status.is_terminal())
        .unwrap_or(false)
    {
        assert!(
            Instant::now() < json_by,
            "finalize never wrote the terminal JSON"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    let state_by = Instant::now() + Duration::from_millis(1_000);
    let status = loop {
        if let Ok(state) = task.state.try_lock() {
            break state.metadata.status.clone();
        }
        assert!(
            Instant::now() < state_by,
            "finalize kept the task state locked while waiting on the aft.db mutex"
        );
        std::thread::sleep(Duration::from_millis(5));
    };
    assert!(status.is_terminal(), "state must be terminal: {status:?}");

    drop(db_guard);
    finalizer.join().unwrap().unwrap();
    let row =
        crate::db::bash_tasks::get_bash_task(&db.lock().unwrap(), "opencode", "session", &task_id)
            .unwrap()
            .expect("bash_tasks row");
    assert_eq!(row.status, "completed", "the deferred row write must land");
}

/// Companion to the above for the kill path: when a kill observes an
/// already-present exit marker (the child finished on its own first), it
/// must reap the child handle rather than dropping it.
#[cfg(unix)]
#[test]
fn kill_with_existing_marker_reaps_child_no_zombie() {
    use std::sync::atomic::Ordering;

    let registry = BgTaskRegistry::new(Arc::new(Mutex::new(None)));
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

    registry.inner.shutdown.store(true, Ordering::SeqCst);
    std::thread::sleep(Duration::from_millis(550));

    let task = registry.task_for_session(&task_id, "session").unwrap();

    let started = Instant::now();
    while !task.paths.exit.exists() {
        assert!(
            started.elapsed() < CHILD_EXIT_LIVENESS_BOUND,
            "exit marker should land quickly for `true`"
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    let zombie_pid;
    {
        let mut state = task.lock_state().unwrap();
        state.metadata.status = BgTaskStatus::Running;
        state.metadata.status_reason = None;
        state.metadata.exit_code = None;
        state.metadata.finished_at = None;
        state.metadata.duration_ms = None;
        crate::bash_background::persistence::write_task(&task.paths.json, &state.metadata)
            .expect("persist reset Running metadata");
        let zombie = spawn_unreaped_zombie();
        zombie_pid = zombie.id();
        state.runtime = TaskRuntime::Piped(Some(zombie.into()));
    }
    *task.terminal_at.lock().unwrap() = None;

    assert!(
        is_zombie(zombie_pid),
        "precondition: stand-in child {zombie_pid} must be a zombie before kill"
    );

    // Kill observes the existing marker and finalizes from it.
    registry
        .kill_with_status(&task_id, "session", BgTaskStatus::Killed)
        .expect("kill should succeed");

    {
        let state = task.lock_state().unwrap();
        assert!(
            matches!(state.runtime, TaskRuntime::Piped(None)),
            "child handle must be released after marker-aware kill"
        );
        assert!(state.metadata.status.is_terminal());
    }

    assert!(
        !is_zombie(zombie_pid),
        "issue #91 regression: child {zombie_pid} left as <defunct> zombie \
             after a marker-aware kill"
    );
}

/// Spawns a long-running piped task in one registry and then drops that
/// registry without killing the task, the way a daemon restart does. The
/// returned paths and metadata describe the task as it sits on disk: its
/// exit file exists (it is created at spawn) and is still empty.
#[cfg(unix)]
fn spawn_long_running_then_drop_registry(
    storage: &Path,
    session: &str,
) -> (String, TaskPaths, PersistedTask) {
    let original = BgTaskRegistry::new(Arc::new(Mutex::new(None)));
    let task_id = original
        .spawn(
            SpawnPlan::Unsandboxed,
            "sleep 60",
            session.to_string(),
            storage.to_path_buf(),
            HashMap::new(),
            crate::bash_background::HardKill::After(Duration::from_secs(120)),
            None,
            storage.to_path_buf(),
            10,
            true,
            false,
            Some(storage.to_path_buf()),
        )
        .unwrap();
    let task = original.task_for_session(&task_id, session).unwrap();
    let paths = task.paths.clone();
    let metadata = task.lock_state().unwrap().metadata.clone();
    original.detach();
    assert_eq!(metadata.status, BgTaskStatus::Running);
    assert_eq!(
        fs::metadata(&paths.exit).unwrap().len(),
        0,
        "precondition: the exit file exists and is empty while the task runs"
    );
    (task_id, paths, metadata)
}

#[cfg(unix)]
fn wait_for_pending_completion(
    registry: &BgTaskRegistry,
    session: &str,
    task_id: &str,
) -> BgCompletion {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if let Some(completion) = registry
            .pending_completions_for_session(session)
            .into_iter()
            .find(|completion| completion.task_id == task_id)
        {
            return completion;
        }
        assert!(
            Instant::now() < deadline,
            "no completion was queued for {task_id}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(unix)]
#[test]
fn extend_timeout_moves_the_live_watchdog_kill() {
    let storage = tempfile::tempdir().unwrap();
    let session = "extend-watchdog";
    let (task_id, _, _) = spawn_long_running_then_drop_registry(storage.path(), session);
    let registry = BgTaskRegistry::default();
    registry.replay_session(storage.path(), session).unwrap();
    let task = registry.task_for_session(&task_id, session).unwrap();
    let extra = std::num::NonZeroU64::new(1_000).unwrap();

    assert_eq!(
        registry.extend_hard_kill(&task_id, session, extra, &[None]),
        Ok(121_000)
    );
    let tick = |elapsed| {
        crate::bash_background::watchdog::check_and_schedule_timeout_kill(&registry, &task, |_, _| {
            Duration::from_millis(elapsed)
        })
    };
    assert!(
        !tick(120_000),
        "the original deadline must no longer queue a kill"
    );
    assert!(tick(121_000), "the extended deadline still queues a kill");
    let completion = wait_for_pending_completion(&registry, session, &task_id);
    assert_eq!(completion.status, BgTaskStatus::TimedOut);
    assert_eq!(
        completion.status_reason.as_deref(),
        Some("killed by the extended timeout of 121s (exit 124); the command itself did not fail")
    );
    assert_eq!(
        registry.extend_hard_kill(&task_id, session, extra, &[None]),
        Err(ExtendHardKillError::NotRunning)
    );
    assert_eq!(read_task(&task.paths.json).unwrap().timeout_ms, Some(121_000));
}

#[cfg(unix)]
#[test]
fn extend_timeout_persists_the_default_background_limit_across_reload() {
    let storage = tempfile::tempdir().unwrap();
    let session = "extend-default";
    let registry = BgTaskRegistry::default();
    let task_id = registry
        .spawn(
            SpawnPlan::Unsandboxed,
            "sleep 60",
            session.into(),
            storage.path().into(),
            HashMap::new(),
            crate::bash_background::HardKill::from_timeout_ms(None),
            None,
            storage.path().into(),
            10,
            false,
            false,
            Some(storage.path().into()),
        )
        .unwrap();
    // A one-millisecond explicit extension must survive reload. Small automatic
    // renewals from worker waits, by contrast, are batched before writing.
    let extra = std::num::NonZeroU64::MIN;
    assert_eq!(
        registry.extend_hard_kill(&task_id, "another-session", extra, &[None]),
        Err(ExtendHardKillError::NotFound)
    );
    let other = crate::db::access_grants::ScopeKey {
        owner: "other".into(),
        scope_ref: "other".into(),
        epoch: 1,
    };
    assert_eq!(
        registry.extend_hard_kill(&task_id, session, extra, &[Some(other)]),
        Err(ExtendHardKillError::NotFound)
    );
    assert_eq!(
        registry.extend_hard_kill(&task_id, session, extra, &[None]),
        Ok(1_800_001)
    );
    registry.detach();

    let restarted = BgTaskRegistry::default();
    // Keep the restart's automatic worker grace below the saved limit so it
    // cannot hide a missing one-millisecond extension.
    restarted.set_worker_wait_window(Duration::from_secs(60));
    restarted.replay_session(storage.path(), session).unwrap();
    let deadline = restarted.hard_kill_deadline(&task_id, session).unwrap();
    assert_eq!(
        deadline,
        HardKillDeadline {
            limit_ms: 1_800_001,
            source: HardKillSource::Default,
        }
    );
    let task = restarted.task_for_session(&task_id, session).unwrap();
    let remaining = crate::bash_background::hard_kill_timer::armed_remaining_for_test(&task);
    assert!(matches!(remaining, Some(left) if left > Duration::from_secs(60)));
    restarted.kill(&task_id, session).unwrap();
}

#[test]
fn extend_timeout_refuses_remote_jobs_without_changing_their_limit() {
    let storage = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    let session = "extend-remote";
    let task_id = "bash-0000000000000001";
    let layout = create_task_layout(storage.path(), session, task_id).unwrap();
    let mut metadata = PersistedTask::starting(
        task_id.into(),
        session.into(),
        "true".into(),
        storage.path().into(),
        Some(storage.path().into()),
        Some(60_000),
        false,
        false,
    );
    metadata.status = BgTaskStatus::Running;
    metadata.remote = Some(
        serde_json::from_value(serde_json::json!({
            "explicit_runon": true, "harness": "runner", "session": session,
            "stdout_len": 0, "stderr_len": 0, "cancel_requested": false,
        }))
        .unwrap(),
    );
    write_task_at(&layout, &metadata).unwrap();
    registry
        .insert_rehydrated_task(metadata, layout.paths.clone(), false)
        .unwrap();
    assert_eq!(
        registry.extend_hard_kill(task_id, session, std::num::NonZeroU64::MIN, &[None]),
        Err(ExtendHardKillError::Remote)
    );
    assert_eq!(read_task(&layout.paths.json).unwrap().timeout_ms, Some(60_000));
    let task = registry.task_for_session(task_id, session).unwrap();
    assert_eq!(task.lock_state().unwrap().metadata.timeout_ms, Some(60_000));
}

/// A task restored after a restart has no retained output handles, so its
/// kill writes the exit marker by path into the exit file created at spawn,
/// which is still empty while the task runs. That write once went through a
/// read-only handle and failed with EINVAL, after the process group was
/// already terminated, leaving the task in `killing` forever.
#[cfg(unix)]
#[test]
fn kill_of_restored_task_with_empty_exit_file_writes_marker_and_completes() {
    let storage = tempfile::tempdir().unwrap();
    let session = "restored-kill";
    let (task_id, paths, _metadata) =
        spawn_long_running_then_drop_registry(storage.path(), session);

    let restarted = BgTaskRegistry::new(Arc::new(Mutex::new(None)));
    restarted.replay_session(storage.path(), session).unwrap();
    let task = restarted.task_for_session(&task_id, session).unwrap();
    {
        let state = task.lock_state().unwrap();
        assert_eq!(state.metadata.status, BgTaskStatus::Running);
        assert!(
            state.io_handles.is_none(),
            "precondition: a restored task has no retained output handles"
        );
    }

    let snapshot = restarted
        .kill(&task_id, session)
        .expect("kill of a restored task must succeed");

    assert_eq!(snapshot.info.status, BgTaskStatus::Killed);
    assert_eq!(snapshot.info.status_reason, None);
    assert_eq!(fs::read_to_string(&paths.exit).unwrap(), "killed");
    assert_eq!(read_task(&paths.json).unwrap().status, BgTaskStatus::Killed);
    let completion = wait_for_pending_completion(&restarted, session, &task_id);
    assert_eq!(completion.status, BgTaskStatus::Killed);
}

/// A task left in `killing` by a kill whose marker write failed (its
/// process group already gone) must end terminal on the next `bash_kill`.
#[cfg(unix)]
#[test]
fn repeat_kill_recovers_task_stuck_in_killing_with_empty_exit_file() {
    let storage = tempfile::tempdir().unwrap();
    let session = "stuck-killing-repeat";
    let (task_id, paths, metadata) = spawn_long_running_then_drop_registry(storage.path(), session);
    let pgid = metadata.pgid.expect("piped task records its process group");

    let restarted = BgTaskRegistry::new(Arc::new(Mutex::new(None)));
    restarted.replay_session(storage.path(), session).unwrap();
    let task = restarted.task_for_session(&task_id, session).unwrap();
    // Reproduce the state the failed kill left behind: the process group
    // is gone, the exit file is still empty, and the status is `killing`.
    unsafe {
        libc::killpg(pgid, libc::SIGKILL);
    }
    {
        let mut state = task.lock_state().unwrap();
        state.metadata.status = BgTaskStatus::Killing;
        write_task(&paths.json, &state.metadata).unwrap();
    }
    assert_eq!(fs::metadata(&paths.exit).unwrap().len(), 0);

    let snapshot = restarted
        .kill(&task_id, session)
        .expect("a repeat kill must finish a task stuck in killing");

    assert_eq!(snapshot.info.status, BgTaskStatus::Killed);
    assert_eq!(fs::read_to_string(&paths.exit).unwrap(), "killed");
    assert_eq!(read_task(&paths.json).unwrap().status, BgTaskStatus::Killed);
    let completion = wait_for_pending_completion(&restarted, session, &task_id);
    assert_eq!(completion.status, BgTaskStatus::Killed);
}

/// When the process group has been terminated but the exit marker cannot
/// be written, the kill still ends the task, and the status reason names
/// the failed write instead of leaving the task in `killing`.
#[cfg(unix)]
#[test]
fn kill_whose_marker_write_fails_ends_task_with_reason_naming_the_failure() {
    let storage = tempfile::tempdir().unwrap();
    let session = "marker-write-fails";
    let (task_id, paths, _metadata) =
        spawn_long_running_then_drop_registry(storage.path(), session);

    let restarted = BgTaskRegistry::new(Arc::new(Mutex::new(None)));
    restarted.replay_session(storage.path(), session).unwrap();
    // A second hard link raises the exit file's link count above one,
    // which artifact validation refuses as possible tampering, so the
    // marker write fails however it is attempted.
    fs::hard_link(&paths.exit, storage.path().join("exit-alias")).unwrap();

    let snapshot = restarted
        .kill(&task_id, session)
        .expect("a kill that terminated the process group must not fail");

    assert_eq!(snapshot.info.status, BgTaskStatus::Killed);
    let reason = snapshot.info.status_reason.clone().unwrap_or_default();
    assert!(
        reason.contains("exit marker") && reason.contains("multiple hard links"),
        "status reason must name the failed marker write: {reason:?}"
    );
    let persisted = read_task(&paths.json).unwrap();
    assert_eq!(persisted.status, BgTaskStatus::Killed);
    assert_eq!(persisted.status_reason.as_deref(), Some(reason.as_str()));
    let completion = wait_for_pending_completion(&restarted, session, &task_id);
    assert_eq!(completion.status, BgTaskStatus::Killed);
}

#[cfg(unix)]
#[test]
fn completion_kill_skips_tokens_without_changing_output() {
    let registry = BgTaskRegistry::new(Arc::new(Mutex::new(None)));
    let dir = tempfile::tempdir().unwrap();
    let task_id = spawn_unsandboxed_for_kill_test(
        &registry,
        dir.path(),
        "printf 'hello world'; touch ready; exec sleep 60",
    );
    let deadline = Instant::now() + Duration::from_secs(15);
    while !dir.path().join("ready").exists() {
        assert!(Instant::now() < deadline, "child did not write its output");
        std::thread::sleep(Duration::from_millis(10));
    }
    let snapshot = registry.kill(&task_id, "session").unwrap();
    assert_eq!(snapshot.info.status, BgTaskStatus::Killed);
    let completions = completions_for(&registry, &task_id);
    assert_eq!(completions.len(), 1);
    assert!(completions[0].tokens_skipped);
    assert_eq!(completions[0].original_tokens, None);
    assert_eq!(completions[0].compressed_tokens, None);
    assert_eq!(completions[0].output_preview, "hello world");
}

#[cfg(unix)]
#[test]
fn kill_completion_waits_for_a_term_trapped_descendant_to_exit() {
    let registry = BgTaskRegistry::new(Arc::new(Mutex::new(None)));
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("child.sh"),
            // Write `ready` only after the long-lived sleep exists. Otherwise a
            // TERM sent between `ready` and the first `sleep` launch is
            // deferred by bash, the sleep is born after the signal, and it
            // outlives the trapped shell as a survivor this TERM-only kill
            // then waits for.
            format!("trap 'echo trapped > trapped; {}; exit 0' TERM\nsleep 30 & sleeper=$!\necho ready > ready\nwait $sleeper\nwhile :; do sleep 30 & wait $!; done\n", crate::test_gate::gate_exists("release", "sleep 0.01"))).unwrap();
    let task_id = spawn_unsandboxed_for_kill_test(&registry, dir.path(), "bash child.sh & wait");
    let ready_deadline = Instant::now() + Duration::from_secs(15);
    while !dir.path().join("ready").exists() {
        assert!(
            Instant::now() < ready_deadline,
            "descendant did not install its TERM trap"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    // Keep a real descendant alive through the signal. Only this task uses
    // TERM alone; production and the escalation regression still send KILL.
    TERM_ONLY_KILL_TASKS
        .get_or_init(Default::default)
        .lock()
        .unwrap()
        .insert(task_id.clone());
    let (waiting_tx, waiting_rx) = crossbeam_channel::bounded(1);
    KILL_SETTLEMENT_NOTICES
        .get_or_init(Default::default)
        .lock()
        .unwrap()
        .insert(task_id.clone(), waiting_tx);
    let (result_tx, result_rx) = crossbeam_channel::bounded(1);
    let samples = Arc::new(Mutex::new(KillSettlementTestSamples {
        pgid: None,
        count: 0,
        recent: Default::default(),
    }));
    let killer_samples = samples.clone();
    let killer_registry = registry.clone();
    let killer_task = task_id.clone();
    let killer = std::thread::spawn(move || {
        // Freeze only this kill's settlement clock: the release handshake,
        // not scheduler speed, decides when the descendant can exit.
        KILL_SETTLEMENT_TEST_NOW.with(|clock| clock.set(Some(Instant::now())));
        KILL_SETTLEMENT_TEST_SAMPLES.with(|samples| *samples.borrow_mut() = Some(killer_samples));
        let _ = result_tx.send(killer_registry.kill(&killer_task, "session"));
    });
    let premature = crossbeam_channel::select! {
        recv(waiting_rx) -> waiting => {
            waiting.expect("settlement observed the live descendant");
            assert!(completions_for(&registry, &task_id).is_empty());
            None
        }
        recv(result_rx) -> result => Some(result.unwrap().unwrap()),
        default(Duration::from_secs(10)) => panic!("kill neither waited nor completed"),
    };
    fs::write(dir.path().join("release"), "release\n").unwrap();
    let snapshot = premature.unwrap_or_else(|| {
        result_rx
            .recv_timeout(Duration::from_secs(30))
            .unwrap_or_else(|error| {
                panic!(
                    "kill did not settle: {error}; {}",
                    samples.lock().unwrap().diagnostic()
                )
            })
            .unwrap()
    });
    killer.join().unwrap();
    assert_eq!(snapshot.info.status, BgTaskStatus::Killed);
    assert!(
        snapshot.live_descendants_summary.is_none(),
        "kill returned before the descendant exited: {:?}",
        snapshot.live_descendants_summary
    );
    let completions = completions_for(&registry, &task_id);
    assert_eq!(completions.len(), 1);
    assert!(
        completions[0].live_descendants_summary.is_none(),
        "completion sampled a still-exiting descendant: {:?}",
        completions[0].live_descendants_summary
    );
}

/// A kill must not hold the task's state lock while it signals and waits
/// for the process group: status readers see `Killing` while the signal
/// is in flight, then exactly one terminal state and one completion.
#[cfg(unix)]
#[test]
fn kill_publishes_killing_and_releases_the_state_lock_while_signaling() {
    let registry = BgTaskRegistry::new(Arc::new(Mutex::new(None)));
    let dir = tempfile::tempdir().unwrap();
    let task_id = spawn_unsandboxed_for_kill_test(&registry, dir.path(), LONG_RUNNING_COMMAND);
    let task = registry.task_for_test(&task_id).expect("registered task");
    let (reached, release) = install_kill_signal_gate_for_test(&task_id);

    let killer_registry = registry.clone();
    let killer_task_id = task_id.clone();
    let killer = std::thread::spawn(move || killer_registry.kill(&killer_task_id, "session"));
    reached
        .recv_timeout(Duration::from_secs(30))
        .expect("kill reached its signal step");

    // The kill is now about to signal and wait. Its state lock must be
    // free, with the task already published as Killing.
    let status_while_signaling = task
        .state
        .try_lock()
        .map(|state| state.metadata.status.clone())
        .ok();
    release.send(()).expect("release the kill");
    let snapshot = killer
        .join()
        .expect("killer thread")
        .expect("kill succeeds");
    assert_eq!(
        status_while_signaling,
        Some(BgTaskStatus::Killing),
        "the state lock must be free and show Killing while the kill signals"
    );

    assert_eq!(snapshot.info.status, BgTaskStatus::Killed);
    assert_eq!(
        read_task(&task.paths.json).unwrap().status,
        BgTaskStatus::Killed
    );
    wait_for_pending_completion(&registry, "session", &task_id);
    std::thread::sleep(Duration::from_millis(300));
    let completions = completions_for(&registry, &task_id);
    assert_eq!(completions.len(), 1, "exactly one completion");
    assert_eq!(completions[0].status, BgTaskStatus::Killed);
}

#[cfg(unix)]
#[test]
fn cancel_commits_before_process_is_signalled() {
    use aft_github::gh_shim_speech::test_bridge::AuthorityRecord;

    use crate::gh_shim_speech::model::LaunchAuthority;
    let registry = BgTaskRegistry::new(Arc::new(Mutex::new(None)));
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("aft.db");
    let pool = Arc::new(crate::db::DbMutex::new(crate::db::open(&path).unwrap()));
    registry.set_db_pool(pool);
    let task_id = spawn_unsandboxed_for_kill_test(&registry, dir.path(), LONG_RUNNING_COMMAND);
    let scope = subc_protocol::scope::ScopeStamp::new(
        subc_protocol::Principal::Reserved {
            module_id: "prefrontal-core".into(),
        },
        "cancel-head",
        7,
        subc_protocol::scope::ScopeKind::Head,
    )
    .with_attributes(
        subc_protocol::scope::ScopeAttributes::new()
            .with_agent_id(Some("agent-a".into()))
            .with_delegates(true),
    )
    .with_owner_authorized(true);
    let store = crate::gh_shim_speech::store::Store::new(&path);
    store
        .test_capture(&AuthorityRecord::unsealed_for_test(
            "cancel-inc".into(),
            "minting-process".into(),
            "test".into(),
            "session".into(),
            task_id.clone(),
            dir.path().display().to_string(),
            LaunchAuthority::classic(scope, None).unwrap(),
        ))
        .unwrap();
    let (reached, release) = install_kill_signal_gate_for_test(&task_id);
    let killing = registry.clone();
    let id = task_id.clone();
    let killer = std::thread::spawn(move || killing.kill(&id, "session"));
    reached
        .recv_timeout(Duration::from_secs(30))
        .expect("kill reached its pre-signal gate");
    let marker_before_signal = store.test_get("cancel-inc");
    release.send(()).unwrap();
    let result = killer.join().unwrap().unwrap();
    assert_eq!(result.info.status, BgTaskStatus::Killed);
    assert!(
        matches!(marker_before_signal,Err(ref error)if error.reason=="revoked"),
        "the durable marker must already exist before the signal"
    );
}

/// `bash_status` answers with a settled status: during a kill held in
/// flight by the test gate it waits for the kill's outcome instead of
/// answering `killing`, and with no kill in flight it does not wait.
#[cfg(unix)]
#[test]
fn status_settled_waits_out_an_in_flight_kill_and_only_then() {
    let registry = BgTaskRegistry::new(Arc::new(Mutex::new(None)));
    let dir = tempfile::tempdir().unwrap();
    let task_id = spawn_unsandboxed_for_kill_test(&registry, dir.path(), LONG_RUNNING_COMMAND);

    let idle_started = Instant::now();
    let idle = registry
        .status_settled(&task_id, "session", None, None, 0)
        .expect("status without a kill");
    assert_eq!(idle.info.status, BgTaskStatus::Running);
    assert!(
        idle_started.elapsed() < KILL_IN_FLIGHT_WAIT / 2,
        "no kill in flight, so no wait: {:?}",
        idle_started.elapsed()
    );

    let (reached, release) = install_kill_signal_gate_for_test(&task_id);
    let killer_registry = registry.clone();
    let killer_task_id = task_id.clone();
    let killer = std::thread::spawn(move || killer_registry.kill(&killer_task_id, "session"));
    reached
        .recv_timeout(Duration::from_secs(10))
        .expect("kill reached its signal step");

    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let status_registry = registry.clone();
    let status_task_id = task_id.clone();
    let reader = std::thread::spawn(move || {
        let _ =
            done_tx.send(status_registry.status_settled(&status_task_id, "session", None, None, 0));
    });
    let answered_early = done_rx.recv_timeout(Duration::from_millis(300)).ok();
    release.send(()).expect("release the kill");
    let snapshot = match answered_early {
        Some(snapshot) => snapshot,
        None => done_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("status answered once the kill settled"),
    }
    .expect("task status");
    killer
        .join()
        .expect("killer thread")
        .expect("kill succeeds");
    reader.join().expect("status thread");
    assert_eq!(
        snapshot.info.status,
        BgTaskStatus::Killed,
        "a status taken while the kill is in flight answers with its outcome"
    );
}

/// A PTY task whose child has exited while its reader is still draining
/// output is completed by the reader's wake, not by a periodic watchdog
/// pass that happens to land first. The reader is held at end-of-file by a
/// test gate across at least one periodic pass.
#[cfg(unix)]
#[test]
fn exited_pty_is_completed_by_the_reader_wake_not_a_periodic_pass() {
    let registry = BgTaskRegistry::new(Arc::new(Mutex::new(None)));
    let dir = tempfile::tempdir().unwrap();
    let task_id = registry
        .spawn_pty(
            SpawnPlan::Unsandboxed,
            &format!(
                "/bin/sh -c '{}; printf done'",
                crate::test_gate::gate("ready", "sleep 0.01")
            ),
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
            24,
            80,
        )
        .unwrap();
    let release_reader = super::super::pty_process::install_pty_reader_gate_for_test(&task_id);
    fs::write(dir.path().join("ready"), "").unwrap();
    let task = registry.task_for_test(&task_id).expect("registered task");

    let deadline = Instant::now() + Duration::from_secs(15);
    while !registry.pty_exit_awaiting_reader(&task) {
        assert!(
            Instant::now() < deadline,
            "the child never exited with its reader held"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    // Periodic passes run every 500 ms, so at least one sees the exited
    // task while its reader is held.
    std::thread::sleep(Duration::from_millis(700));
    assert_eq!(
        registry.completion_pass_cause(&task_id),
        None,
        "a periodic pass completed the task before its reader finished"
    );
    assert!(!task.is_terminal());

    release_reader.send(()).expect("release the reader");
    let completion = wait_for_pending_completion(&registry, "session", &task_id);
    assert_eq!(completion.status, BgTaskStatus::Completed);
    let deadline = Instant::now() + Duration::from_secs(15);
    while registry.completion_pass_cause(&task_id).is_none() {
        assert!(Instant::now() < deadline, "no pass recorded the completion");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        registry.completion_pass_cause(&task_id),
        Some(WatchdogPassCause::Wake)
    );
}

/// A killed PTY's outcome is decided, so the watchdog never leaves it to
/// the reader's wake: on Windows that reader may not reach end-of-file
/// until the task is finalized. The reader is held at end-of-file here.
#[cfg(unix)]
#[test]
fn a_killed_pty_is_not_left_to_the_reader_wake() {
    let registry = BgTaskRegistry::new(Arc::new(Mutex::new(None)));
    let dir = tempfile::tempdir().unwrap();
    let task_id = registry
        .spawn_pty(
            SpawnPlan::Unsandboxed,
            &format!(
                "/bin/sh -c '{}'",
                crate::test_gate::gate("ready", "sleep 0.01")
            ),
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
            24,
            80,
        )
        .unwrap();
    let release_reader = super::super::pty_process::install_pty_reader_gate_for_test(&task_id);
    fs::write(dir.path().join("ready"), "").unwrap();
    let task = registry.task_for_test(&task_id).expect("registered task");
    let deadline = Instant::now() + Duration::from_secs(15);
    while !registry.pty_exit_awaiting_reader(&task) {
        assert!(
            Instant::now() < deadline,
            "the child never exited with its reader held"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    // Set the flag a kill sets on a PTY before it signals the process
    // group, as if this exited task had been killed.
    if let TaskRuntime::Pty(Some(pty)) = &task.lock_state().unwrap().runtime {
        pty.was_killed.store(true, Ordering::SeqCst);
    }
    assert!(
        !registry.pty_exit_awaiting_reader(&task),
        "a killed PTY must not wait for its reader's wake"
    );
    release_reader.send(()).expect("release the reader");
}

#[cfg(unix)]
#[test]
fn kill_queues_completion_before_return_when_another_publisher_is_paused() {
    let registry = BgTaskRegistry::new(Arc::new(Mutex::new(None)));
    let dir = tempfile::tempdir().unwrap();
    let task_id = spawn_unsandboxed_for_kill_test(&registry, dir.path(), LONG_RUNNING_COMMAND);
    let task = registry.task_for_test(&task_id).unwrap();
    let (kill_reached, release_kill) = install_kill_signal_gate_for_test(&task_id);
    let killer = {
        let registry = registry.clone();
        let task_id = task_id.clone();
        std::thread::spawn(move || registry.kill(&task_id, "session"))
    };
    kill_reached.recv_timeout(Duration::from_secs(30)).unwrap();

    let (published_tx, published_rx) = crossbeam_channel::bounded(1);
    let (release_tx, release_rx) = crossbeam_channel::bounded(1);
    TERMINAL_PUBLICATION_GATES
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap()
        .insert(
            task_id.clone(),
            KillSignalGate {
                reached: published_tx,
                release: release_rx,
            },
        );
    // A watchdog marker poll publishes the natural terminal state while
    // signaling is in flight, then pauses before its completion enqueue.
    fs::write(&task.paths.exit, "0").unwrap();
    let publisher = {
        let registry = registry.clone();
        let task = Arc::clone(&task);
        std::thread::spawn(move || registry.poll_task(&task))
    };
    published_rx.recv_timeout(Duration::from_secs(30)).unwrap();
    assert_eq!(
        task.state.lock().unwrap().metadata.status,
        BgTaskStatus::Completed
    );
    assert!(completions_for(&registry, &task_id).is_empty());

    release_kill.send(()).unwrap();
    let snapshot = killer.join().unwrap().unwrap();
    let first = completions_for(&registry, &task_id);
    // The already-terminal entry path must also finish delivery without
    // waiting for the paused publisher or inserting a second completion.
    let repeated = registry.kill(&task_id, "session").unwrap();
    let second = completions_for(&registry, &task_id);
    registry.ack_completions_for_session(Some("session"), std::slice::from_ref(&task_id));
    release_tx.send(()).unwrap();
    publisher.join().unwrap().unwrap();

    assert_eq!(snapshot.info.status, BgTaskStatus::Completed);
    assert_eq!(repeated.info.status, BgTaskStatus::Completed);
    assert_eq!(
        first.len(),
        1,
        "kill must queue the completion before returning"
    );
    assert_eq!(first[0].status, BgTaskStatus::Completed);
    assert!(first[0].tokens_skipped);
    assert_eq!(first[0].original_tokens, None);
    assert_eq!(first[0].compressed_tokens, None);
    assert_eq!(
        second.len(),
        1,
        "repeated kill must not duplicate the completion"
    );
    assert!(
        completions_for(&registry, &task_id).is_empty(),
        "the delayed publisher must not resurrect an acknowledged completion"
    );
    registry.kill(&task_id, "session").unwrap();
    assert!(
        completions_for(&registry, &task_id).is_empty(),
        "kill must not resurrect an acknowledged completion"
    );
}

#[cfg(unix)]
#[test]
fn kill_repeated_terminal_notification_keeps_watch_routing_once() {
    let dir = tempfile::tempdir().unwrap();
    let (registry, _db, frames) = registry_with_db_and_frames(dir.path());
    let task_id = spawn_unsandboxed_for_kill_test(&registry, dir.path(), LONG_RUNNING_COMMAND);
    registry
        .register_watch(
            task_id.clone(),
            WatchPattern::Substring("never-present".into()),
            true,
        )
        .unwrap();

    registry.kill(&task_id, "session").unwrap();
    registry.kill(&task_id, "session").unwrap();
    assert!(
        completions_for(&registry, &task_id).is_empty(),
        "a watch must not fall through to generic completion on repeated finalization"
    );
    let matches = pattern_match_frames(&frames);
    assert_eq!(matches.len(), 1, "exactly one watch notification");
    assert_eq!(matches[0].reason, "task_exit");
    registry.ack_completions_for_session(Some("session"), std::slice::from_ref(&task_id));
    registry.kill(&task_id, "session").unwrap();
    assert!(completions_for(&registry, &task_id).is_empty());
    assert_eq!(pattern_match_frames(&frames).len(), 1);
    assert_eq!(
        registry
            .inner
            .completion_processing_attempts
            .load(Ordering::SeqCst),
        1,
        "repeated terminal kills must not repeat completion accounting"
    );
}

#[cfg(any(unix, windows))]
#[test]
fn explicit_kill_marker_order_preserves_the_signal_commit() {
    for after_commit in [false, true] {
        for code in [0, 7] {
            let registry = BgTaskRegistry::default();
            registry.inner.shutdown.store(true, Ordering::SeqCst);
            let dir = tempfile::tempdir().unwrap();
            let ready = dir.path().join("ready");
            #[cfg(unix)]
            let (shell, shell_path, command) = (
                crate::bash_background::BashShell::Bash,
                PathBuf::from("/bin/sh"),
                format!(
                    "printf ready > '{}'; sleep 30",
                    ready.display().to_string().replace('\'', "'\\''")
                ),
            );
            #[cfg(windows)]
            let (shell, shell_path, command) = (
                crate::bash_background::BashShell::Powershell,
                PathBuf::from("pwsh.exe"),
                format!(
                    "[IO.File]::WriteAllText('{}', 'ready'); Start-Sleep -Seconds 30",
                    ready.display().to_string().replace('\'', "''")
                ),
            );
            let id = registry
                .spawn_with_shell_in_slot_typed(
                    SpawnPlan::Unsandboxed,
                    &command,
                    shell,
                    shell_path,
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
                    false,
                )
                .unwrap();
            let task = registry.task_for_test(&id).unwrap();
            let ready_deadline = Instant::now() + Duration::from_secs(15);
            while !ready.exists() {
                assert!(Instant::now() < ready_deadline, "command did not start");
                std::thread::sleep(Duration::from_millis(10));
            }
            let gate_key = if after_commit {
                format!("{id}:committed")
            } else {
                id.clone()
            };
            let (reached, release) = install_kill_signal_gate_for_test(&gate_key);
            let kill_registry = registry.clone();
            let kill_id = id.clone();
            let killer = std::thread::spawn(move || kill_registry.kill(&kill_id, "session"));
            reached.recv_timeout(Duration::from_secs(30)).unwrap();

            // Model either a natural exit before the signal decision or a
            // numeric waiter result that arrives after the kill owns it.
            task.lock_state()
                .unwrap()
                .io_handles
                .as_mut()
                .unwrap()
                .write(TaskArtifact::Exit, code.to_string().as_bytes())
                .unwrap();
            // A repeated kill is another consumer of the waiter's marker.
            // It waits for the kill in flight, which owns the outcome,
            // instead of publishing over it.
            let repeated = (code == 7).then(|| {
                let registry = registry.clone();
                let id = id.clone();
                std::thread::spawn(move || registry.kill(&id, "session"))
            });
            registry.poll_task(&task).unwrap();
            let expected_status = if after_commit {
                BgTaskStatus::Killed
            } else if code == 0 {
                BgTaskStatus::Completed
            } else {
                BgTaskStatus::Failed
            };
            let expected_code = if after_commit { 137 } else { code };
            let observed = registry.status(&id, "session", None, None, 0).unwrap();
            assert_eq!(
                observed.info.status, expected_status,
                "after_commit={after_commit} marker={code}"
            );
            assert_eq!(observed.exit_code, Some(expected_code));
            release.send(()).unwrap();
            if let Some(repeated) = repeated {
                let repeated = repeated.join().unwrap().unwrap();
                assert_eq!(repeated.info.status, expected_status);
            }
            let killed = killer.join().unwrap().unwrap();
            assert_eq!(killed.info.status, expected_status);
            assert_eq!(killed.exit_code, Some(expected_code));
            let after = registry.status(&id, "session", None, None, 0).unwrap();
            assert_eq!(after.info.status, expected_status);
            assert_eq!(after.exit_code, Some(expected_code));
            assert_eq!(read_task(&task.paths.json).unwrap().status, expected_status);
            let completions = registry
                .pending_completions_for_session("session")
                .into_iter()
                .filter(|completion| completion.task_id == id)
                .collect::<Vec<_>>();
            assert_eq!(completions.len(), 1);
            assert_eq!(completions[0].status, expected_status);
        }
    }
}

#[cfg(unix)]
fn assert_memory_stop_publication(numeric_marker: bool) {
    let registry = BgTaskRegistry::default();
    registry.inner.shutdown.store(true, Ordering::SeqCst);
    let dir = tempfile::tempdir().unwrap();
    let id = registry
        .spawn(
            SpawnPlan::Unsandboxed,
            LONG_RUNNING_COMMAND,
            "session".into(),
            dir.path().into(),
            HashMap::new(),
            crate::bash_background::HardKill::After(Duration::from_secs(30)),
            Some(256),
            dir.path().into(),
            10,
            true,
            false,
            Some(dir.path().into()),
        )
        .unwrap();
    let task = registry.task_for_test(&id).unwrap();
    let reason = "256 MiB memory cap exceeded".to_string();
    let gate_key = if numeric_marker {
        id.clone()
    } else {
        format!("{id}:terminal-published")
    };
    let (reached, release) = install_kill_signal_gate_for_test(&gate_key);
    let kill_registry = registry.clone();
    let kill_id = id.clone();
    let kill_reason = reason.clone();
    let killer = std::thread::spawn(move || {
        kill_registry.kill_with_status_reason(
            &kill_id,
            "session",
            BgTaskStatus::Failed,
            Some(kill_reason),
        )
    });
    // The kill path runs on its own thread; a busy CI runner can take
    // seconds to reach the gate, so wait as long as the sibling tests do.
    reached.recv_timeout(Duration::from_secs(30)).unwrap();
    if numeric_marker {
        // This poll passed its cap check before the stop was recorded.
        registry
            .finalize_from_marker(&task, ExitMarker::Code(7), None)
            .unwrap();
    }
    // Neither the kill worker nor a status poll may repair accounting
    // before the first terminal metadata is checked.
    let snapshot = task.snapshot(0);
    assert_eq!(snapshot.info.status, BgTaskStatus::Failed);
    assert_eq!(
        snapshot.exit_code,
        Some(137),
        "numeric_marker={numeric_marker}"
    );
    assert_eq!(
        snapshot.info.status_reason.as_deref(),
        Some(reason.as_str())
    );
    release.send(()).unwrap();
    let final_snapshot = killer.join().unwrap().unwrap();
    assert_eq!(final_snapshot.info.status, BgTaskStatus::Failed);
    assert_eq!(final_snapshot.exit_code, Some(137));
    assert_eq!(
        final_snapshot.info.status_reason.as_deref(),
        Some(reason.as_str())
    );
    let metadata = read_task(&task.paths.json).unwrap();
    assert_eq!(metadata.exit_code, Some(137));
    assert_eq!(metadata.status_reason.as_deref(), Some(reason.as_str()));
}

#[cfg(unix)]
#[test]
fn memory_stop_terminal_snapshot_precedes_accounting() {
    assert_memory_stop_publication(false);
}

#[cfg(unix)]
#[test]
fn memory_stop_numeric_marker_during_kill_keeps_outcome() {
    assert_memory_stop_publication(true);
}

#[cfg(unix)]
fn assert_natural_exit_wins_timeout(publish_before_signal: bool) {
    for code in [0, 7] {
        let registry = BgTaskRegistry::default();
        registry.inner.shutdown.store(true, Ordering::SeqCst);
        let dir = tempfile::tempdir().unwrap();
        let finish = dir.path().join("finish");
        let command = format!(
            "{}; exit {code}",
            crate::test_gate::gate(&format!("'{}'", finish.display()), "sleep 0.01")
        );
        let task_id = spawn_unsandboxed_for_kill_test(&registry, dir.path(), &command);
        let task = registry.task_for_test(&task_id).unwrap();
        let (reached, release) = install_kill_signal_gate_for_test(&task_id);
        let killer_registry = registry.clone();
        let killer_task_id = task_id.clone();
        let killer = std::thread::spawn(move || {
            killer_registry.kill_for_timeout(&killer_task_id, "session")
        });
        reached.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(
            task.state.lock().unwrap().metadata.status,
            BgTaskStatus::Killing
        );

        // Let the real command exit before the paused kill delivers a signal.
        fs::write(&finish, "finish").unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while read_exit_marker(&task.paths).unwrap().is_none() {
            assert!(
                Instant::now() < deadline,
                "command did not publish its exit"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        if publish_before_signal {
            registry.poll_task(&task).unwrap();
        }
        release.send(()).unwrap();
        killer.join().unwrap().unwrap();

        let snapshot = registry.status(&task_id, "session", None, None, 0).unwrap();
        let expected = if code == 0 {
            BgTaskStatus::Completed
        } else {
            BgTaskStatus::Failed
        };
        assert_eq!(snapshot.info.status, expected);
        assert_eq!(snapshot.exit_code, Some(code));
        assert_eq!(
            snapshot.info.status_reason, None,
            "a natural exit was not killed by a timeout"
        );
        assert_eq!(read_task(&task.paths.json).unwrap().status_reason, None);
        let completions = completions_for(&registry, &task_id);
        assert_eq!(completions.len(), 1);
        assert_eq!(completions[0].status, expected);
        assert_eq!(completions[0].exit_code, Some(code));
        assert_eq!(completions[0].status_reason, None);
    }
}

#[cfg(unix)]
#[test]
fn timeout_kill_clears_reason_when_natural_exit_wins() {
    assert_natural_exit_wins_timeout(true);
}

#[cfg(unix)]
#[test]
fn timeout_kill_preserves_natural_exit_before_signal_without_poll() {
    assert_natural_exit_wins_timeout(false);
}

#[cfg(unix)]
#[test]
fn timeout_kill_does_not_claim_a_preexisting_natural_exit() {
    let registry = BgTaskRegistry::default();
    registry.inner.shutdown.store(true, Ordering::SeqCst);
    let dir = tempfile::tempdir().unwrap();
    let task_id = spawn_unsandboxed_for_kill_test(&registry, dir.path(), QUICK_SUCCESS_COMMAND);
    let task = registry.task_for_test(&task_id).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while read_exit_marker(&task.paths).unwrap().is_none() {
        assert!(
            Instant::now() < deadline,
            "command did not publish its exit"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    // Keep the marker unobserved so this kill, not the watchdog, publishes it.
    task.lock_state().unwrap().metadata.status = BgTaskStatus::Running;
    registry.kill_for_timeout(&task_id, "session").unwrap();
    let snapshot = registry.status(&task_id, "session", None, None, 0).unwrap();
    assert_eq!(snapshot.info.status, BgTaskStatus::Completed);
    assert_eq!(snapshot.exit_code, Some(0));
    assert_eq!(
        snapshot.info.status_reason, None,
        "the timeout never signaled this command"
    );
    assert_eq!(read_task(&task.paths.json).unwrap().status_reason, None);
}

#[cfg(unix)]
#[test]
fn timeout_kill_signals_before_waiting_for_database_mirror() {
    let dir = tempfile::tempdir().unwrap();
    let (registry, db, _frames) = registry_with_db_and_frames(dir.path());
    registry.inner.shutdown.store(true, Ordering::SeqCst);
    let task_id = spawn_unsandboxed_for_kill_test(&registry, dir.path(), LONG_RUNNING_COMMAND);
    let task = registry.task_for_test(&task_id).unwrap();
    let (reached, release) = install_kill_signal_gate_for_test(&task_id);
    let db_guard = db.lock().unwrap();
    let killer_registry = registry.clone();
    let killer_task_id = task_id.clone();
    let killer =
        std::thread::spawn(move || killer_registry.kill_for_timeout(&killer_task_id, "session"));
    let reached_before_db_release = reached.recv_timeout(Duration::from_secs(10)).is_ok();
    release.send(()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut terminated_before_db_release = false;
    if reached_before_db_release {
        while Instant::now() < deadline {
            if task.lock_state().unwrap().metadata.status.is_terminal() {
                terminated_before_db_release = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    let (status_tx, status_rx) = std::sync::mpsc::channel();
    let status_registry = registry.clone();
    let status_task_id = task_id.clone();
    let reader = std::thread::spawn(move || {
        status_tx
            .send(status_registry.status_settled(&status_task_id, "session", None, None, 0))
            .unwrap();
    });
    let status_before_db_release = if terminated_before_db_release {
        status_rx
            .recv_timeout(Duration::from_secs(10))
            .ok()
            .flatten()
    } else {
        None
    };
    // Always release the database and join before asserting, even on a red run.
    drop(db_guard);
    killer.join().unwrap().unwrap();
    reader.join().unwrap();
    assert!(
        reached_before_db_release,
        "timeout waited on aft.db before delivering its signal"
    );
    assert!(
        terminated_before_db_release,
        "command was not terminated while aft.db was held"
    );
    let snapshot =
        status_before_db_release.expect("status must not await the killed task's DB mirror");
    assert_eq!(snapshot.info.status, BgTaskStatus::TimedOut);
    assert_eq!(snapshot.exit_code, Some(124));
    assert!(snapshot.info.status_reason.unwrap().contains("timeout"));
    let row =
        crate::db::bash_tasks::get_bash_task(&db.lock().unwrap(), "opencode", "session", &task_id)
            .unwrap()
            .unwrap();
    assert_eq!(
        row.status, "timed_out",
        "the deferred terminal mirror still lands"
    );
}

/// A task can finish on its own while a kill is in flight. If its own
/// terminal state is published first (the watchdog reads its exit
/// marker), the kill must not overwrite it, and only one completion is
/// queued.
#[cfg(unix)]
#[test]
fn kill_keeps_a_terminal_state_published_while_its_signal_was_in_flight() {
    let registry = BgTaskRegistry::new(Arc::new(Mutex::new(None)));
    let dir = tempfile::tempdir().unwrap();
    let task_id = spawn_unsandboxed_for_kill_test(&registry, dir.path(), LONG_RUNNING_COMMAND);
    let task = registry.task_for_test(&task_id).expect("registered task");
    let (reached, release) = install_kill_signal_gate_for_test(&task_id);

    let killer_registry = registry.clone();
    let killer_task_id = task_id.clone();
    let killer = std::thread::spawn(move || killer_registry.kill(&killer_task_id, "session"));
    reached
        .recv_timeout(Duration::from_secs(30))
        .expect("kill reached its signal step");

    // The task's own exit lands while the kill is in flight, and the
    // watchdog's poll publishes it first.
    fs::write(&task.paths.exit, "0").expect("write natural exit marker");
    registry
        .poll_task(&task)
        .expect("watchdog poll publishes the natural exit");
    assert_eq!(
        task.state.lock().unwrap().metadata.status,
        BgTaskStatus::Completed
    );

    release.send(()).expect("release the kill");
    let snapshot = killer
        .join()
        .expect("killer thread")
        .expect("kill succeeds");

    assert_eq!(
        snapshot.info.status,
        BgTaskStatus::Completed,
        "the first terminal state stands"
    );
    assert_eq!(
        read_task(&task.paths.json).unwrap().status,
        BgTaskStatus::Completed
    );
    wait_for_pending_completion(&registry, "session", &task_id);
    std::thread::sleep(Duration::from_millis(300));
    let completions = completions_for(&registry, &task_id);
    assert_eq!(completions.len(), 1, "exactly one completion");
    assert_eq!(completions[0].status, BgTaskStatus::Completed);
}
