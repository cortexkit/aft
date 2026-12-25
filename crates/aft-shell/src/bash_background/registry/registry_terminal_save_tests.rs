/// A running command with a scratch folder, ready to be ended by its exit
/// marker, and its database.
fn command_about_to_end(
    storage: &tempfile::TempDir,
) -> (BgTaskRegistry, Arc<crate::db::DbMutex>, Arc<BgTask>) {
    let (registry, db, _) = registry_with_db_and_frames(storage.path());
    let layout =
        super::super::persistence::allocate_task_layout(storage.path(), "session").unwrap();
    let scratch = storage.path().join("scratch");
    fs::create_dir_all(&scratch).unwrap();
    let mut metadata = PersistedTask::starting(
        layout.paths.task_id.clone(),
        "session".into(),
        "printf hello".into(),
        storage.path().into(),
        Some(storage.path().into()),
        None,
        true,
        false,
    );
    metadata.harness = Some("opencode".into());
    metadata.status = BgTaskStatus::Running;
    #[cfg(unix)]
    {
        // No process group has this number.
        metadata.pgid = Some(i32::MAX);
    }
    metadata.sandbox_temp_dir = Some(scratch);
    metadata.completion_has_secret_placeholders = Some(false);
    metadata.completion_has_env_secrets = Some(false);
    metadata.completion_has_non_ticket_env_secrets = Some(false);
    write_task_at(&layout, &metadata).unwrap();
    fs::write(&layout.paths.stdout, "hello\n").unwrap();
    fs::write(&layout.paths.stderr, "").unwrap();
    registry.dual_write_task(&layout.paths, &metadata);
    registry
        .insert_registered_task(
            metadata,
            layout.paths.clone(),
            false,
            None,
            storage.path().into(),
            None,
        )
        .unwrap();
    let task = registry.task(&layout.paths.task_id).unwrap();
    (registry, db, task)
}

/// Ends the command and returns two states of its record: right after the end
/// was saved, and after the finish saved everything else.
fn end_command(registry: &BgTaskRegistry, task: &Arc<BgTask>) -> (PersistedTask, PersistedTask) {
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
    fs::write(&task.paths.exit, "0").unwrap();
    let ending = {
        let (registry, task) = (registry.clone(), Arc::clone(task));
        std::thread::spawn(move || registry.poll_task(&task))
    };
    reached_rx.recv_timeout(Duration::from_secs(30)).unwrap();
    let ended = read_task(&task.paths.json).unwrap();
    release_tx.send(()).unwrap();
    ending.join().unwrap().unwrap();
    (ended, read_task(&task.paths.json).unwrap())
}

/// The end of a command is saved at once. The check of its process group, the
/// delete time of its scratch folder and the preview of its output follow in
/// one more write of the record and one more write of its row.
#[test]
fn what_follows_a_commands_end_is_saved_once() {
    let storage = tempfile::tempdir().unwrap();
    let (registry, db, task) = command_about_to_end(&storage);
    // Counts the writes of this connection to the task's row.
    db.lock()
        .unwrap()
        .execute_batch(
            "CREATE TEMP TABLE row_writes (status TEXT);
             CREATE TEMP TRIGGER count_inserts AFTER INSERT ON main.bash_tasks
             BEGIN INSERT INTO row_writes VALUES (NEW.status); END;
             CREATE TEMP TRIGGER count_updates AFTER UPDATE ON main.bash_tasks
             BEGIN INSERT INTO row_writes VALUES (NEW.status); END;",
        )
        .unwrap();
    let writes = || super::super::persistence::record_writes::get(&task.task_id);
    let before = writes();
    let (ended, saved) = end_command(&registry, &task);

    assert_eq!(ended.status, BgTaskStatus::Completed);
    assert_eq!(ended.exit_code, Some(0));
    assert_eq!(ended.live_descendants_unavailable, None);
    assert_eq!(ended.live_descendants, None);
    assert_eq!(ended.sandbox_temp_delete_at, None);
    assert!(ended.completion_preview.is_none());

    assert!(saved.live_descendants.is_some() || saved.live_descendants_unavailable.is_some());
    assert!(saved.sandbox_temp_delete_at.is_some());
    assert!(saved
        .completion_preview
        .as_ref()
        .is_some_and(|preview| preview.output_preview.contains("hello")));
    assert!(!task.terminal_persist_dirty.load(Ordering::SeqCst));
    assert_eq!(writes() - before, 2, "the end, and what followed it");
    let rows: i64 = db
        .lock()
        .unwrap()
        .query_row("SELECT COUNT(*) FROM row_writes", [], |row| row.get(0))
        .unwrap();
    assert_eq!(rows, 2, "the row is written as often as the record");
    let row = crate::db::bash_tasks::get_bash_task(
        &db.lock().unwrap(),
        "opencode",
        "session",
        &task.task_id,
    )
    .unwrap()
    .unwrap();
    let mirrored: PersistedTask = serde_json::from_str(&row.metadata).unwrap();
    assert_eq!(
        mirrored
            .completion_preview
            .map(|preview| preview.output_preview),
        saved
            .completion_preview
            .map(|preview| preview.output_preview)
    );
    registry.detach();
}

/// A command writes its exit marker before AFT collects its process, so its
/// process group usually still exists at the finish. The delete time of its
/// scratch folder is saved with the finish all the same, not by a watchdog pass
/// that comes a moment later.
#[cfg(unix)]
#[test]
fn an_uncollected_process_does_not_cost_one_more_save() {
    use std::os::unix::process::CommandExt as _;
    let storage = tempfile::tempdir().unwrap();
    let (registry, _db, task) = command_about_to_end(&storage);
    let mut ended = std::process::Command::new("true")
        .process_group(0)
        .spawn()
        .unwrap();
    let pgid = ended.id() as i32;
    let deadline = Instant::now() + Duration::from_secs(30);
    while !live_process_group_members(pgid).is_ok_and(|listing| listing.is_clean()) {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    }
    {
        let mut state = task.lock_state().unwrap();
        state.metadata.pgid = Some(pgid);
        // The end is recorded from the saved record.
        write_task(&task.paths.json, &state.metadata).unwrap();
    }
    let writes = || super::super::persistence::record_writes::get(&task.task_id);
    let before = writes();
    let (_, saved) = end_command(&registry, &task);
    assert!(saved.sandbox_temp_delete_at.is_some());
    assert!(
        !registry.retry_terminal_persist(&task).unwrap(),
        "the scratch folder waits for the process group"
    );
    ended.wait().unwrap();
    assert!(registry.retry_terminal_persist(&task).unwrap());
    assert_eq!(writes() - before, 2, "the end, and what followed it");
    registry.detach();
}

/// AFT can stop after it saved the command's end and before it saved the rest.
/// An older AFT saved the rest in steps and could stop after each of them.
/// Whichever of these records a restarted AFT finds, it sends one notice with
/// the output and deletes the scratch folder at the same time as it would have
/// with the complete record.
#[test]
fn recovery_reads_every_record_between_a_commands_end_and_its_finish() {
    let storage = tempfile::tempdir().unwrap();
    let (registry, _db, task) = command_about_to_end(&storage);
    let (ended, complete) = end_command(&registry, &task);
    registry.detach();
    let mut checked = ended.clone();
    checked.live_descendants = complete.live_descendants.clone();
    checked.live_descendants_unavailable = complete.live_descendants_unavailable;
    let mut scratch_kept = checked.clone();
    scratch_kept.sandbox_temp_delete_at = complete.sandbox_temp_delete_at;

    for (state, record) in [
        ("ended", ended),
        ("ended, group checked", checked),
        ("ended, group checked, scratch kept", scratch_kept),
        ("complete", complete.clone()),
    ] {
        let restarted = tempfile::tempdir().unwrap();
        let (registry, _db, _) = registry_with_db_and_frames(restarted.path());
        let layout = create_task_layout(restarted.path(), "session", &record.task_id).unwrap();
        fs::write(&layout.paths.stdout, "hello\n").unwrap();
        fs::write(&layout.paths.stderr, "").unwrap();
        fs::write(&layout.paths.exit, "0").unwrap();
        write_task_at(&layout, &record).unwrap();
        registry.dual_write_task(&layout.paths, &record);
        registry
            .replay_session_for_project(restarted.path(), "session", storage.path())
            .unwrap();

        let notices = registry.drain_completions_for_session(Some("session"));
        assert_eq!(notices.len(), 1, "{state}: {notices:?}");
        assert_eq!(notices[0].status, BgTaskStatus::Completed, "{state}");
        assert_eq!(notices[0].exit_code, Some(0), "{state}");
        assert_eq!(
            Some(&notices[0].output_preview),
            complete
                .completion_preview
                .as_ref()
                .map(|preview| &preview.output_preview),
            "{state}"
        );
        let task = registry.task(&record.task_id).unwrap();
        assert!(registry
            .cleanup_terminal_task_temp_at(&task, record.finished_at.unwrap() + 1)
            .unwrap());
        let state_now = task.lock_state().unwrap();
        assert_eq!(
            state_now.metadata.sandbox_temp_delete_at, complete.sandbox_temp_delete_at,
            "{state}"
        );
        assert_eq!(
            state_now.metadata.sandbox_temp_dir, complete.sandbox_temp_dir,
            "{state}: the scratch folder is kept until then"
        );
        drop(state_now);
        registry.detach();
    }
}

/// A process that outlived its command is saved at once, before the finish
/// waits for it. Only a check that found nobody waits for the finish.
#[cfg(unix)]
#[test]
fn a_survivor_is_saved_before_the_finish_and_an_empty_group_with_it() {
    use std::os::unix::process::CommandExt as _;
    let (_storage, registry, _db, task) = scope_task_store_fixture();
    let mut survivor = std::process::Command::new("sleep")
        .arg("120")
        .process_group(0)
        .spawn()
        .unwrap();
    task.lock_state().unwrap().metadata.pgid = Some(survivor.id() as i32);
    let saved = || {
        read_task(&task.paths.json)
            .unwrap()
            .live_descendants
            .map(|members| members.len())
    };
    registry
        .check_task_process_group(&task, SaveResult::WithFinish)
        .unwrap();
    assert_eq!(saved(), Some(1), "the survivor must not wait for the finish");
    assert!(!task.terminal_persist_dirty.load(Ordering::SeqCst));

    survivor.kill().unwrap();
    survivor.wait().unwrap();
    registry
        .check_task_process_group(&task, SaveResult::WithFinish)
        .unwrap();
    assert_eq!(saved(), Some(1), "the finish saves this result");
    assert!(task.terminal_persist_dirty.load(Ordering::SeqCst));
    // A change that starts from the saved record keeps the unsaved result.
    task.set_completion_delivered(false, &registry).unwrap();
    assert_eq!(saved(), Some(0));
}

/// A change that starts from the saved record can come between a command's end
/// and its finish. It must not throw away what only memory holds.
#[test]
fn a_change_of_the_saved_record_keeps_results_not_saved_yet() {
    let (_storage, registry, _db, task) = scope_task_store_fixture();
    let mut db = DeferredDbWrites::new(&registry, &task);
    let mut state = task.lock_state().unwrap();
    state.metadata.sandbox_temp_delete_at = Some(77);
    registry
        .save_result_locked(&task, &state.metadata, SaveResult::WithFinish, &mut db)
        .unwrap();
    assert_eq!(
        read_task(&task.paths.json).unwrap().sandbox_temp_delete_at,
        None
    );
    state.metadata = registry
        .update_task_metadata_locked(&task, &state.metadata, &mut db, |metadata| {
            metadata.completion_delivered = false;
        })
        .unwrap();
    let saved = read_task(&task.paths.json).unwrap();
    assert_eq!(saved.sandbox_temp_delete_at, Some(77));
    assert!(!saved.completion_delivered);
    assert_eq!(state.metadata.sandbox_temp_delete_at, Some(77));
    assert!(!task.terminal_persist_dirty.load(Ordering::SeqCst));
}
