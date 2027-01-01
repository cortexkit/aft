// Watch registration, acknowledgement, replay, and masked line delivery tests.

#[test]
fn register_watch_rejects_unknown_task() {
    let registry = BgTaskRegistry::default();

    let result = registry.register_watch(
        "missing-task".to_string(),
        WatchPattern::Substring("READY".into()),
        true,
    );

    assert_eq!(result, Err("task_not_found"));
}

/// A restart can cut the answer to a registration, and the caller then repeats
/// it. The match must still be told only once.
#[test]
fn register_watch_twice_with_the_same_arguments_keeps_one_watch() {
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
    let watch = |pattern, once, each_line| {
        registry
            .register_watch_delivery(task_id.clone(), pattern, once, each_line)
            .unwrap()
    };
    let text = || WatchPattern::Substring("READY".into());

    let first = watch(text(), true, false);
    assert_eq!(watch(text(), true, false), first);
    assert_eq!(registry.active_watch_count(&task_id), 1);

    for other in [
        watch(text(), false, false),
        watch(text(), false, true),
        watch(WatchPattern::regex("READY").unwrap(), true, false),
    ] {
        assert_ne!(other, first);
    }
    assert_eq!(registry.active_watch_count(&task_id), 4);
    registry
        .kill_with_status(&task_id, "session", BgTaskStatus::Killed)
        .unwrap();
}

#[test]
fn register_watch_on_terminal_task_scans_existing_output() {
    let frames = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&frames);
    let sender: aft_base::progress_sender::ProgressSender = Arc::new(Box::new(move |frame| {
        captured.lock().unwrap().push(frame);
    })
        as Box<dyn Fn(PushFrame) + Send + Sync>);
    let registry = BgTaskRegistry::new(Arc::new(Mutex::new(Some(sender))));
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
    registry
        .inner
        .shutdown
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let task = registry.task_for_session(&task_id, "session").unwrap();
    std::fs::write(&task.paths.stdout, "READY\n").unwrap();
    registry
        .kill_with_status(&task_id, "session", BgTaskStatus::Killed)
        .unwrap();
    frames.lock().unwrap().clear();
    registry.inner.completions.lock().unwrap().clear();

    registry
        .register_watch(
            task_id.clone(),
            WatchPattern::Substring("READY".into()),
            true,
        )
        .unwrap();

    let frames = frames.lock().unwrap();
    let frame = frames
        .iter()
        .find_map(|frame| match frame {
            PushFrame::BashPatternMatch(frame) => Some(frame),
            _ => None,
        })
        .expect("terminal watch registration should emit pattern frame");
    assert_eq!(frame.reason, "pattern_match");
    assert_eq!(frame.task_id, task_id);
    assert_eq!(frame.session_id, "session");
    assert_eq!(frame.match_text, "READY");
    assert_eq!(frame.match_offset, 0);
    assert_eq!(registry.active_watch_count(&frame.task_id), 0);
    let metadata = read_task(&task.paths.json).unwrap();
    assert!(
        !metadata.completion_delivered,
        "terminal pattern notification remains unacked until explicit ack"
    );
    drop(frames);
    assert_eq!(
        registry.ack_completions_for_session(Some("session"), std::slice::from_ref(&task_id),),
        vec![task_id]
    );
    assert!(read_task(&task.paths.json).unwrap().completion_delivered);
}

#[test]
fn per_match_ack_settles_terminal_completion_only_after_last_watch() {
    let storage = tempfile::tempdir().unwrap();
    let (registry, db, _frames) = registry_with_db_and_frames(storage.path());
    let task_id = "bash-0000000000000198";
    install_delivered_terminal_with_pending_watch(&registry, &db, storage.path(), task_id);
    let task = registry.task_for_session(task_id, "session").unwrap();
    task.set_completion_delivered(false, &registry).unwrap();
    {
        let conn = db.lock().unwrap();
        let mut sibling = crate::db::bash_watches::get_bash_pattern_watch(
            &conn,
            "opencode",
            "session",
            task_id,
            "watch-00000001",
        )
        .unwrap()
        .unwrap();
        sibling.watch_id = "watch-00000002".into();
        sibling.once = false;
        crate::db::bash_watches::upsert_bash_pattern_watch(&conn, &sibling).unwrap();
    }
    assert_eq!(
        registry
            .ack_pattern_match_for_session("foreign", task_id, "watch-00000001", 756_237)
            .unwrap(),
        None
    );
    let first_ack = registry
        .ack_pattern_match_for_session("session", task_id, "watch-00000001", 756_237)
        .unwrap()
        .unwrap();
    assert_eq!(
        serde_json::to_value(&first_ack).unwrap()["task_settled"],
        false
    );
    assert_eq!(
        serde_json::to_value(&first_ack).unwrap()["watch_removed"],
        true
    );
    assert!(!task.lock_state().unwrap().metadata.completion_delivered);
    assert_eq!(
        registry
            .pending_pattern_matches_for_session("session")
            .len(),
        1
    );
    let last_ack = registry
        .ack_pattern_match_for_session("session", task_id, "watch-00000002", 756_237)
        .unwrap()
        .unwrap();
    assert_eq!(
        serde_json::to_value(&last_ack).unwrap()["task_settled"],
        true
    );
    assert_eq!(
        serde_json::to_value(&last_ack).unwrap()["watch_removed"],
        true
    );
    assert!(task.lock_state().unwrap().metadata.completion_delivered);
    assert!(registry
        .pending_pattern_matches_for_session("session")
        .is_empty());
    assert_eq!(
        registry
            .ack_pattern_match_for_session("session", task_id, "watch-00000002", 756_237)
            .unwrap(),
        None
    );
}

#[test]
fn pending_pattern_match_is_returned_by_drain_contract_until_ack() {
    let storage = tempfile::tempdir().unwrap();
    let (registry, db, _frames) = registry_with_db_and_frames(storage.path());
    let task_id = "bash-0000000000000197";
    install_delivered_terminal_with_pending_watch(&registry, &db, storage.path(), task_id);

    let first = registry.pending_pattern_matches_for_session("session");
    let second = registry.pending_pattern_matches_for_session("session");
    assert_eq!(first.len(), 1);
    assert_eq!(second.len(), 1);
    assert_eq!(first[0].task_id, task_id);
    assert_eq!(first[0].watch_id, "watch-00000001");
    assert_eq!(registry.unacked_wake_count_for_session(Some("session")), 1);
    let stuck = registry.stuck_pending_watches_for_session("session", Duration::from_secs(10 * 60));
    assert_eq!(stuck.len(), 1);
    assert_eq!(stuck[0].0, task_id);
    assert_eq!(stuck[0].1, "watch-00000001");
    assert!(stuck[0].2 >= Duration::from_secs(10 * 60).as_millis() as u64);

    assert_eq!(
        registry.ack_completions_for_session(Some("session"), &[task_id.to_string()],),
        vec![task_id.to_string()]
    );
    assert!(registry
        .pending_pattern_matches_for_session("session")
        .is_empty());
    assert_eq!(registry.unacked_wake_count_for_session(Some("session")), 0);
}

#[test]
fn terminalized_watch_is_one_shot_across_registry_restart_after_ack() {
    let storage = tempfile::tempdir().unwrap();
    let (registry, db, _frames) = registry_with_db_and_frames(storage.path());
    let task_id = "bash-0000000000000196";
    install_delivered_terminal_with_pending_watch(&registry, &db, storage.path(), task_id);
    {
        let conn = db.lock().unwrap();
        let mut row = crate::db::bash_watches::get_bash_pattern_watch(
            &conn,
            "opencode",
            "session",
            task_id,
            "watch-00000001",
        )
        .unwrap()
        .unwrap();
        row.scanning = false;
        row.pending_match = true;
        row.match_text = Some(WATCH_TARGET_ERASED_TEXT.to_string());
        row.match_offset = Some(0);
        row.match_context = Some(WATCH_TARGET_ERASED_CONTEXT.to_string());
        crate::db::bash_watches::upsert_bash_pattern_watch(&conn, &row).unwrap();
    }

    let terminalized = registry.pending_pattern_matches_for_session("session");
    assert_eq!(terminalized.len(), 1);
    assert_eq!(terminalized[0].task_id, task_id);
    assert_eq!(terminalized[0].match_text, WATCH_TARGET_ERASED_TEXT);
    assert_eq!(
        registry.ack_completions_for_session(Some("session"), &[task_id.to_string()]),
        vec![task_id.to_string()]
    );
    drop(registry);

    let restarted = BgTaskRegistry::default();
    restarted.set_harness(Harness::Opencode);
    restarted.set_db_pool(db);
    assert!(restarted
        .pending_pattern_matches_for_session("session")
        .is_empty());
}

#[test]
fn pattern_watch_survives_registry_teardown_and_rehydrate() {
    let dir = tempfile::tempdir().unwrap();
    let storage = dir.path();
    let (registry, _db, frames) = registry_with_db_and_frames(storage);
    let _reap = KillTasksOnDrop::new(registry.clone());
    let task_id = registry
        .spawn(
            SpawnPlan::Unsandboxed,
            LONG_RUNNING_COMMAND,
            "session".to_string(),
            storage.to_path_buf(),
            HashMap::new(),
            crate::bash_background::HardKill::After(Duration::from_secs(30)),
            None,
            storage.to_path_buf(),
            10,
            true,
            false,
            Some(storage.to_path_buf()),
        )
        .unwrap();
    registry
        .register_watch(
            task_id.clone(),
            WatchPattern::Substring("READY".into()),
            true,
        )
        .unwrap();
    let task = registry.task_for_session(&task_id, "session").unwrap();
    // Simulate bridge death: drop in-memory watches only. Durable rows remain.
    registry.clear_task_watch_state(&task_id);
    assert_eq!(registry.active_watch_count(&task_id), 0);

    std::fs::OpenOptions::new()
        .append(true)
        .open(&task.paths.stdout)
        .unwrap()
        .write_all(b"READY\n")
        .unwrap();
    frames.lock().unwrap().clear();

    let (replayed, _db2, replay_frames) = registry_with_db_and_frames(storage);
    let _reap_replayed = KillTasksOnDrop::new(replayed.clone());
    // Keep the original process's task row out of the way; replay loads from DB/disk.
    registry
        .inner
        .shutdown
        .store(true, std::sync::atomic::Ordering::SeqCst);
    replayed
        .replay_session_inner(storage, "session", None)
        .unwrap();

    let task = replayed.task_for_session(&task_id, "session").unwrap();
    let matched = scan_until_watch_frame(&replayed, &task, &replay_frames, "the gap match", |frame| {
        frame.reason == "pattern_match" && frame.match_text == "READY"
    });
    assert_eq!(matched.context, "READY\n");
}

#[test]
#[cfg(unix)]
fn finished_task_backlog_reaches_its_watch_before_the_exit_is_routed() {
    let dir = tempfile::tempdir().unwrap();
    let storage = dir.path();
    let (registry, _db, frames) = registry_with_db_and_frames(storage);
    registry.inner.shutdown.store(true, Ordering::SeqCst);
    let go = storage.join("go");
    let command = format!(
        "{}; head -c 8388608 /dev/zero; printf '\\nLATE\\n'",
        crate::test_gate::gate_exists(&format!("'{}'", go.display()), "sleep 0.01")
    );
    let id = registry
        .spawn(
            SpawnPlan::Unsandboxed,
            &command,
            "session".into(),
            storage.into(),
            HashMap::new(),
            crate::bash_background::HardKill::After(Duration::from_secs(30)),
            None,
            storage.into(),
            10,
            true,
            false,
            Some(storage.into()),
        )
        .unwrap();
    registry
        .register_watch(id.clone(), WatchPattern::Substring("LATE".into()), true)
        .unwrap();
    let task = registry.task_for_session(&id, "session").unwrap();
    fs::write(&go, "").unwrap();
    // Every scan on this thread is out of time after one chunk, so the
    // exit's final scan cannot drain the 8 MiB backlog itself.
    watch_scan::set_watch_scan_budget_for_test(Some(Duration::ZERO));
    let deadline = Instant::now() + Duration::from_secs(20);
    while !task.is_terminal() {
        assert!(Instant::now() < deadline, "the command never finished");
        let _ = registry.poll_task(&task);
        std::thread::sleep(Duration::from_millis(10));
    }
    watch_scan::set_watch_scan_budget_for_test(None);
    let hits = loop {
        let hits = pattern_match_frames(&frames);
        if !hits.is_empty() {
            break hits;
        }
        assert!(Instant::now() < deadline, "no watch notice arrived");
        std::thread::sleep(Duration::from_millis(10));
    };
    assert!(
        hits.iter().any(|hit| hit.match_text == "LATE"),
        "the exit was routed before the drain reached LATE: {:?}",
        hits.iter().map(|hit| &hit.match_text).collect::<Vec<_>>()
    );
}

#[test]
#[cfg(unix)]
fn a02_running_watch_catches_up_before_child_exit() {
    use crate::bash_background::persistence::work_counts;
    let dir = tempfile::tempdir().unwrap();
    let storage = dir.path();
    let (registry, _db, frames) = registry_with_db_and_frames(storage);
    registry.inner.shutdown.store(true, Ordering::SeqCst);
    let go = storage.join("go");
    // The line break keeps LATE's line within the watch preview's mask cap;
    // LATE still arrives in the fourth 64 KiB scan chunk.
    let command = format!(
        "{}; head -c 196608 /dev/zero; printf '\\nLATE'; sleep 30",
        crate::test_gate::gate_exists(&format!("'{}'", go.display()), "sleep 0.01")
    );
    let id = registry
        .spawn(
            SpawnPlan::Unsandboxed,
            &command,
            "session".into(),
            storage.into(),
            HashMap::new(),
            crate::bash_background::HardKill::After(Duration::from_secs(30)),
            None,
            storage.into(),
            10,
            true,
            false,
            Some(storage.into()),
        )
        .unwrap();
    registry
        .register_watch(id.clone(), WatchPattern::Substring("LATE".into()), true)
        .unwrap();
    let task = registry.task_for_session(&id, "session").unwrap();
    fs::write(&go, "").unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    while fs::metadata(&task.paths.stdout).unwrap().len() < 196612 {
        assert!(
            Instant::now() < deadline,
            "producer never emitted the burst"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    work_counts::reset();
    registry.scan_task_watch_output(&task);
    let work = work_counts::get();
    let still_running = task.state.lock().unwrap().metadata.status == BgTaskStatus::Running;
    let hits = pattern_match_frames(&frames);
    registry.kill(&id, "session").unwrap();
    assert!(still_running, "the match must not depend on terminal drain");
    assert!(
        hits.iter()
            .any(|hit| hit.task_id == id && hit.match_text == "LATE"),
        "late-stream match was not caught in one fair running scan; read {} bytes",
        work.artifact_bytes
    );
    // Matching stays chunked. Presentation reads only a bounded neighborhood
    // of the hit instead of rereading the entire capture for masking.
    assert!(work.artifact_bytes > 196612);
    assert!(work.artifact_bytes <= 196612 + completion_preview::WATCH_PREVIEW_SOURCE_BYTES);
    assert_eq!(
        work.artifact_opens, 2,
        "fresh validation is shared by all chunks in this pass"
    );
}

#[test]
fn a02_running_watch_preserves_stream_chunk_order() {
    let dir = tempfile::tempdir().unwrap();
    let (registry, _db, frames) = registry_with_db_and_frames(dir.path());
    let task = lifecycle_running_fixture(&registry, &dir);
    registry
        .register_watch(
            task.task_id.clone(),
            WatchPattern::Substring("WINNER".into()),
            true,
        )
        .unwrap();
    fs::write(&task.paths.stdout, "x".repeat(64 * 1024) + "WINNER stdout").unwrap();
    fs::write(&task.paths.stderr, "WINNER stderr").unwrap();
    registry.scan_task_watch_output(&task);
    let hits = pattern_match_frames(&frames);
    assert_eq!(hits.len(), 1);
    assert_eq!(
        hits[0].match_offset, 0,
        "stderr's first chunk must win before stdout's second chunk for a once watch"
    );
    assert!(hits[0].context.contains("stderr"));
}

#[test]
fn noisy_watch_scan_is_bounded_and_other_task_matches() {
    let dir = tempfile::tempdir().unwrap();
    let storage = dir.path();
    let (registry, _db, frames) = registry_with_db_and_frames(storage);
    let _reap = KillTasksOnDrop::new(registry.clone());
    registry.inner.shutdown.store(true, Ordering::SeqCst);
    let spawn = || {
        registry
            .spawn(
                SpawnPlan::Unsandboxed,
                LONG_RUNNING_COMMAND,
                "session".to_string(),
                storage.to_path_buf(),
                HashMap::new(),
                crate::bash_background::HardKill::After(Duration::from_secs(30)),
                None,
                storage.to_path_buf(),
                10,
                true,
                false,
                Some(storage.to_path_buf()),
            )
            .unwrap()
    };
    let noisy = spawn();
    let other = spawn();
    registry
        .register_watch(
            noisy.clone(),
            WatchPattern::Substring("CROSS-CHUNK".into()),
            true,
        )
        .unwrap();
    registry
        .register_watch(other.clone(), WatchPattern::Substring("READY".into()), true)
        .unwrap();
    let noisy_task = registry.task_for_session(&noisy, "session").unwrap();
    let other_task = registry.task_for_session(&other, "session").unwrap();
    let mut burst = vec![b'x'; 1024 * 1024 - 5];
    // Line breaks keep the match's line within the watch preview's mask
    // cap; CROSS-CHUNK still straddles the 1 MiB tick boundary.
    let line_break = burst.len() - 200;
    burst[line_break] = b'\n';
    burst.extend_from_slice(b"CROSS-CHUNK\n");
    burst.extend(std::iter::repeat_n(b'x', 1024 * 1024 - 1));
    std::fs::OpenOptions::new()
        .append(true)
        .open(&noisy_task.paths.stdout)
        .unwrap()
        .write_all(&burst)
        .unwrap();
    std::fs::OpenOptions::new()
        .append(true)
        .open(&other_task.paths.stdout)
        .unwrap()
        .write_all(b"READY")
        .unwrap();
    // Measure the tick from wherever the cursor stood before it.
    let before = registry.watch_stream_cursors(&noisy).0;
    // A tick out of time reads one chunk per stream and leaves the rest
    // of the burst for later ticks.
    watch_scan::set_watch_scan_budget_for_test(Some(Duration::ZERO));
    registry.scan_task_watch_output(&noisy_task);
    // One later tick must read all the rest, on a busy computer, too.
    watch_scan::set_watch_scan_budget_for_test(Some(Duration::from_secs(30)));
    let first = registry.watch_stream_cursors(&noisy).0;
    assert_eq!(
        first - before,
        64 * 1024,
        "one running tick must not consume the whole burst"
    );
    registry.scan_task_watch_output(&other_task);
    registry.scan_task_watch_output(&noisy_task);
    watch_scan::set_watch_scan_budget_for_test(None);
    let hits = pattern_match_frames(&frames);
    assert!(hits
        .iter()
        .any(|hit| hit.task_id == other && hit.match_text == "READY"));
    assert!(hits
        .iter()
        .any(|hit| hit.task_id == noisy && hit.match_text == "CROSS-CHUNK"));
}

#[test]
fn sticky_watch_notification_counts_further_matches_in_the_same_output() {
    let dir = tempfile::tempdir().unwrap();
    let storage = dir.path();
    let (registry, _db, frames) = registry_with_db_and_frames(storage);
    let _reap = KillTasksOnDrop::new(registry.clone());
    registry.inner.shutdown.store(true, Ordering::SeqCst);
    let id = registry
        .spawn(
            SpawnPlan::Unsandboxed,
            LONG_RUNNING_COMMAND,
            "session".to_string(),
            storage.to_path_buf(),
            HashMap::new(),
            crate::bash_background::HardKill::After(Duration::from_secs(30)),
            None,
            storage.to_path_buf(),
            10,
            true,
            false,
            Some(storage.to_path_buf()),
        )
        .unwrap();
    registry
        .register_watch(id.clone(), WatchPattern::Substring("READY".into()), false)
        .unwrap();
    let task = registry.task_for_session(&id, "session").unwrap();
    let append = |bytes: &[u8]| {
        std::fs::OpenOptions::new()
            .append(true)
            .open(&task.paths.stdout)
            .unwrap()
            .write_all(bytes)
            .unwrap();
    };
    append(b"READY 1\nREADY 2\nREADY 3\n");
    registry.scan_task_watch_output(&task);
    let hits = pattern_match_frames(&frames);
    assert_eq!(hits.len(), 1, "one notification per watch per scan");
    assert!(
        hits[0]
            .context
            .ends_with("2 more matches followed in the same output; read them with bash_status."),
        "{}",
        hits[0].context
    );
    append(b"READY 4\n");
    registry.scan_task_watch_output(&task);
    let hits = pattern_match_frames(&frames);
    assert_eq!(hits.len(), 2);
    assert!(
        !hits[1].context.contains("more matches"),
        "{}",
        hits[1].context
    );
}

#[test]
fn running_watch_scan_catches_up_on_a_large_backlog_in_one_tick() {
    let dir = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    let task = lifecycle_running_fixture(&registry, &dir);
    registry
        .register_watch(
            task.task_id.clone(),
            WatchPattern::Substring("READY".into()),
            true,
        )
        .unwrap();
    let mut output = vec![b'.'; 4 * 1024 * 1024];
    output.extend_from_slice(b"READY\n");
    fs::write(&task.paths.stdout, &output).unwrap();
    // Time is not what this checks: a tick may read past the old 1 MiB cap.
    watch_scan::set_watch_scan_budget_for_test(Some(Duration::from_secs(30)));
    registry.scan_task_watch_output(&task);
    watch_scan::set_watch_scan_budget_for_test(None);
    assert_eq!(
        registry.watch_stream_cursors(&task.task_id).0,
        output.len() as u64
    );
    assert_eq!(
        registry.active_watch_count(&task.task_id),
        0,
        "READY not seen"
    );
}

#[test]
fn terminal_watch_drain_is_bounded_per_pass_and_finishes_later() {
    let dir = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    let task = lifecycle_running_fixture(&registry, &dir);
    registry
        .register_watch(
            task.task_id.clone(),
            WatchPattern::Substring("READY".into()),
            true,
        )
        .unwrap();
    let mut output = vec![b'.'; 4 * 1024 * 1024];
    output.extend_from_slice(b"READY\n");
    fs::write(&task.paths.stdout, &output).unwrap();
    task.lock_state()
        .unwrap()
        .metadata
        .mark_terminal(BgTaskStatus::Completed, Some(0), None);
    assert!(!task.is_running());
    watch_scan::set_watch_scan_budget_for_test(Some(Duration::ZERO));
    let mut passes = 1;
    while !registry.scan_task_watch_output(&task) {
        passes += 1;
        assert!(passes <= 100, "the drain never finished");
    }
    watch_scan::set_watch_scan_budget_for_test(None);
    // A drain out of time reads one 64 KiB chunk per pass.
    assert!(passes > 60, "the drain took {passes} passes");
    assert_eq!(
        registry.active_watch_count(&task.task_id),
        0,
        "READY not seen"
    );
}

#[test]
fn idle_watched_task_does_not_write_unchanged_cursors() {
    let dir = tempfile::tempdir().unwrap();
    let storage = dir.path();
    let (registry, db, _) = registry_with_db_and_frames(storage);
    let _reap = KillTasksOnDrop::new(registry.clone());
    let task_id = registry
        .spawn(
            SpawnPlan::Unsandboxed,
            LONG_RUNNING_COMMAND,
            "session".to_string(),
            storage.to_path_buf(),
            HashMap::new(),
            crate::bash_background::HardKill::After(Duration::from_secs(30)),
            None,
            storage.to_path_buf(),
            10,
            true,
            false,
            Some(storage.to_path_buf()),
        )
        .unwrap();
    registry
        .register_watch(
            task_id.clone(),
            WatchPattern::Substring("NEVER".into()),
            true,
        )
        .unwrap();
    let task = registry.task_for_session(&task_id, "session").unwrap();
    let before = db.lock().unwrap().total_changes();
    for _ in 0..8 {
        registry.scan_task_watch_output(&task);
    }
    let after = db.lock().unwrap().total_changes();
    assert_eq!(after - before, 0, "idle ticks updated watch rows");
}

#[test]
fn held_regex_match_survives_a_restart_and_is_reported_once() {
    let dir = tempfile::tempdir().unwrap();
    let storage = dir.path();
    let (registry, _db, frames) = registry_with_db_and_frames(storage);
    let _reap = KillTasksOnDrop::new(registry.clone());
    let task_id = registry
        .spawn(
            SpawnPlan::Unsandboxed,
            LONG_RUNNING_COMMAND,
            "session".to_string(),
            storage.to_path_buf(),
            HashMap::new(),
            crate::bash_background::HardKill::After(Duration::from_secs(30)),
            None,
            storage.to_path_buf(),
            10,
            true,
            false,
            Some(storage.to_path_buf()),
        )
        .unwrap();
    registry
        .register_watch(
            task_id.clone(),
            WatchPattern::regex("READY$").unwrap(),
            true,
        )
        .unwrap();
    // A watch that keeps reporting (not `once`) and matches inside the
    // held line: the restart must not report it a second time.
    registry
        .register_watch(
            task_id.clone(),
            WatchPattern::Substring("EAD".into()),
            false,
        )
        .unwrap();
    let task = registry.task_for_session(&task_id, "session").unwrap();
    let append = |bytes: &[u8]| {
        std::fs::OpenOptions::new()
            .append(true)
            .open(&task.paths.stdout)
            .unwrap()
            .write_all(bytes)
            .unwrap();
    };
    let texts = |frames| -> Vec<String> {
        pattern_match_frames(frames)
            .into_iter()
            .filter(|frame| frame.task_id == task_id && frame.reason == "pattern_match")
            .map(|frame| frame.match_text)
            .collect()
    };
    // The command pauses mid-line: READY may still become READYING.
    append(b"boot\nREADY");
    scan_until_watch_frame(&registry, &task, &frames, "the substring match", |frame| {
        frame.reason == "pattern_match" && frame.match_text == "EAD"
    });
    assert_eq!(texts(&frames), vec!["EAD".to_string()]);
    registry.ack_completions_for_session(Some("session"), std::slice::from_ref(&task_id));

    let (replayed, _db2, replay_frames) = registry_with_db_and_frames(storage);
    registry
        .inner
        .shutdown
        .store(true, std::sync::atomic::Ordering::SeqCst);
    replayed
        .replay_session_inner(storage, "session", None)
        .unwrap();
    let task = replayed.task_for_session(&task_id, "session").unwrap();
    assert!(task.is_running());
    assert!(
        texts(&replay_frames).is_empty(),
        "the restart reported a match on a line still being written"
    );
    append(b"\n");
    scan_until_watch_frame(
        &replayed,
        &task,
        &replay_frames,
        "the completed regex line",
        |frame| frame.reason == "pattern_match" && frame.match_text == "READY",
    );
    replayed.scan_task_watch_output(&task);
    assert_eq!(
        texts(&replay_frames),
        vec!["READY".to_string()],
        "the held match must be reported once, and the sticky one not again"
    );
}

#[test]
fn pattern_watch_gap_match_between_teardown_and_rehydrate_delivers_once() {
    let dir = tempfile::tempdir().unwrap();
    let storage = dir.path();
    let (registry, _db, frames) = registry_with_db_and_frames(storage);
    let _reap = KillTasksOnDrop::new(registry.clone());
    let task_id = registry
        .spawn(
            SpawnPlan::Unsandboxed,
            LONG_RUNNING_COMMAND,
            "session".to_string(),
            storage.to_path_buf(),
            HashMap::new(),
            crate::bash_background::HardKill::After(Duration::from_secs(30)),
            None,
            storage.to_path_buf(),
            10,
            true,
            false,
            Some(storage.to_path_buf()),
        )
        .unwrap();
    registry
        .register_watch(
            task_id.clone(),
            WatchPattern::Substring("GAP-HIT".into()),
            true,
        )
        .unwrap();
    let task = registry.task_for_session(&task_id, "session").unwrap();
    let cursor_before = registry.watch_stream_cursors(&task_id).0;
    registry.clear_task_watch_state(&task_id);

    // Bytes land while the watch registry is down.
    std::fs::OpenOptions::new()
        .append(true)
        .open(&task.paths.stdout)
        .unwrap()
        .write_all(b"prefix GAP-HIT suffix\n")
        .unwrap();
    frames.lock().unwrap().clear();

    let (replayed, _db2, replay_frames) = registry_with_db_and_frames(storage);
    registry
        .inner
        .shutdown
        .store(true, std::sync::atomic::Ordering::SeqCst);
    replayed
        .replay_session_inner(storage, "session", None)
        .unwrap();

    let task = replayed.task_for_session(&task_id, "session").unwrap();
    scan_until_watch_frame(&replayed, &task, &replay_frames, "the gap match", |frame| {
        frame.reason == "pattern_match" && frame.match_text == "GAP-HIT"
    });
    let matches: Vec<_> = pattern_match_frames(&replay_frames)
        .into_iter()
        .filter(|frame| frame.task_id == task_id && frame.reason == "pattern_match")
        .collect();
    assert_eq!(
        matches.len(),
        1,
        "gap match must deliver exactly once: {matches:?}"
    );
    assert_eq!(matches[0].match_text, "GAP-HIT");
    assert_eq!(matches[0].context, "prefix GAP-HIT suffix\n");
    assert!(
        matches[0].match_offset >= cursor_before,
        "match offset should be at/after the persisted cursor ({cursor_before}), got {}",
        matches[0].match_offset
    );
}

#[test]
fn each_line_pending_snapshots_merge_and_partial_line_survives_restart() {
    let dir = tempfile::tempdir().unwrap();
    let storage = dir.path();
    let (registry, db, _) = registry_with_db_and_frames(storage);
    let _reap = KillTasksOnDrop::new(registry.clone());
    // Let the test drive scans on both sides of the simulated restart.
    registry.inner.watchdog_started.store(true, Ordering::SeqCst);
    let task_id = registry
        .spawn(
            SpawnPlan::Unsandboxed,
            LONG_RUNNING_COMMAND,
            "session".to_string(),
            storage.to_path_buf(),
            HashMap::new(),
            crate::bash_background::HardKill::After(Duration::from_secs(30)),
            None,
            storage.to_path_buf(),
            10,
            true,
            false,
            Some(storage.to_path_buf()),
        )
        .unwrap();
    let watch_id = registry
        .register_watch_delivery(
            task_id.clone(),
            WatchPattern::Substring("ERROR".into()),
            false,
            true,
        )
        .unwrap();
    let task = registry.task_for_session(&task_id, "session").unwrap();
    append_each_line_output(&task.paths.stdout, b"ERROR a\nER");
    let pending = |registry: &BgTaskRegistry| {
        registry
            .pending_pattern_matches_for_session("session")
            .into_iter()
            .find(|frame| frame.task_id == task_id && frame.watch_id == watch_id)
            .and_then(|frame| frame.batch)
    };
    let first = scan_until_watch_observed(&registry, &task, "the first pending batch", || {
        pending(&registry)
    });
    assert_eq!(first.lines.len(), 1, "{first:?}");
    assert_eq!(first.lines[0].text, "ERROR a");
    let row = crate::db::bash_watches::get_bash_pattern_watch(
        &db.lock().unwrap(),
        "opencode",
        "session",
        &task_id,
        &watch_id,
    )
    .unwrap()
    .unwrap();
    assert!(row.each_line);
    assert_eq!(row.stdout_offset, 8, "resume before the unfinished line");
    registry.clear_task_watch_state(&task_id);
    append_each_line_output(&task.paths.stdout, b"ROR b\n");
    let (replayed, _, replay_frames) = registry_with_db_and_frames(storage);
    replayed.inner.watchdog_started.store(true, Ordering::SeqCst);
    replayed
        .replay_session_inner(storage, "session", None)
        .unwrap();
    let replay_notice = pattern_match_frames(&replay_frames)
        .into_iter()
        .find(|frame| frame.task_id == task_id && frame.watch_id == watch_id)
        .and_then(|frame| frame.batch)
        .expect("replay should deliver the saved pending batch");
    assert!(replay_notice.snapshot);
    assert_eq!(replay_notice.pending_id, first.pending_id);
    let replayed_task = replayed.task_for_session(&task_id, "session").unwrap();
    // Replay can re-push the saved batch before a scan sees the rest of the
    // line. Later live pushes carry only new rows; the pending snapshot merges them.
    let batch = scan_until_watch_observed(&replayed, &replayed_task, "the merged snapshot", || {
        pending(&replayed).filter(|batch| batch.lines.len() >= 2)
    });
    assert_eq!(batch.lines.len(), 2, "{batch:?}");
    assert!(batch.snapshot);
    assert_eq!(batch.pending_id, first.pending_id);
    assert!(batch.version.unwrap() > first.version.unwrap());
    assert_eq!(batch.lines[0].text, "ERROR a");
    assert_eq!(batch.lines[1].text, "ERROR b");
    assert_eq!(batch.lines[1].offset, 8);
    let mut page = b"page text\n".repeat(6000);
    page.extend_from_slice(b"page final\n");
    let from = fs::metadata(&task.paths.stdout).unwrap().len();
    append_each_line_output(&task.paths.stdout, &page);
    let masked = registry.masked_status_page(&task_id, TaskArtifact::Stdout, from, &page);
    assert_eq!(masked.lines().count(), 6001);
    assert!(masked.ends_with("page final\n"));
}

/// Retry scans like the watchdog does when a capture is temporarily unreadable.
fn scan_until_watch_observed<T>(
    registry: &BgTaskRegistry,
    task: &Arc<BgTask>,
    expected: &str,
    mut observe: impl FnMut() -> Option<T>,
) -> T {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        registry.scan_task_watch_output(task);
        if let Some(observed) = observe() {
            return observed;
        }
        if std::time::Instant::now() >= deadline {
            panic!(
                "{}: timed out waiting for {expected}: active={} running={} cursors={:?}",
                task.task_id,
                registry.active_watch_count(&task.task_id),
                task.is_running(),
                registry.watch_stream_cursors(&task.task_id),
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn scan_until_watch_frame(
    registry: &BgTaskRegistry,
    task: &Arc<BgTask>,
    frames: &Mutex<Vec<PushFrame>>,
    expected: &str,
    matches: impl Fn(&BashPatternMatchFrame) -> bool,
) -> BashPatternMatchFrame {
    scan_until_watch_observed(registry, task, expected, || {
        pattern_match_frames(frames)
            .into_iter()
            .find(|frame| frame.task_id == task.task_id && matches(frame))
    })
}

/// A running task with an each-line watch is reloaded by a fresh registry
/// from disk, as after a daemon restart. A task recorded at launch with no
/// secret values previews its rows; one recorded with secret values names
/// the output file in each row instead.
#[test]
fn each_line_rows_after_restart_preview_or_name_the_output_file() {
    for secrets in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (registry, task, _, watch) = each_line_running_fixture(dir.path());
        let _reap = KillTasksOnDrop::new(registry.clone());
        let metadata = {
            let mut state = task.lock_state().unwrap();
            state.metadata.completion_has_env_secrets = Some(secrets);
            state.metadata.completion_has_non_ticket_env_secrets = Some(secrets);
            state.metadata.completion_ticket_digest = None;
            state.metadata.clone()
        };
        // Both the task file and its aft.db row carry the launch record.
        registry.persist_task(&task.paths, &metadata).unwrap();
        registry.clear_task_watch_state(&task.task_id);
        let (replayed, _, frames) = registry_with_db_and_frames(dir.path());
        replayed
            .replay_session_inner(dir.path(), "session", None)
            .unwrap();
        replayed
            .inner
            .shutdown
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let _reap_replayed = KillTasksOnDrop::new(replayed.clone());
        append_each_line_output(&task.paths.stdout, b"READY 03b92ca085 failed\n");
        let reloaded = replayed.task_for_session(&task.task_id, "session").unwrap();
        let matched = scan_until_watch_frame(
            &replayed,
            &reloaded,
            &frames,
            "the replayed line",
            |frame| frame.batch.as_ref().is_some_and(|batch| batch.has_matches()),
        );
        assert_eq!(matched.watch_id, watch, "secrets={secrets}");
        let row = &matched.batch.as_ref().unwrap().lines[0];
        if secrets {
            assert_eq!(
                row.text,
                format!(
                    "{}\nOutput file: {}",
                    completion_preview::RESTART_WATCH_PREVIEW_WITHHELD,
                    task.paths.stdout.display()
                )
            );
            assert!(!matched.context.contains("03b92ca085"));
        } else {
            assert_eq!(row.text, "READY 03b92ca085 failed");
        }
    }
}

#[test]
fn each_line_rows_never_mask_the_watch_pattern() {
    let dir = tempfile::tempdir().unwrap();
    let (registry, task, frames, _) = each_line_running_fixture(dir.path());
    let _reap = KillTasksOnDrop::new(registry.clone());
    let token = format!("ghp_{}", "Q".repeat(36));
    let prefix_watch = registry
        .register_watch_delivery(
            task.task_id.clone(),
            WatchPattern::Substring("ghp_".into()),
            false,
            true,
        )
        .unwrap();
    let token_watch = registry
        .register_watch_delivery(
            task.task_id.clone(),
            WatchPattern::Substring(token.clone()),
            false,
            true,
        )
        .unwrap();
    append_each_line_output(&task.paths.stdout, format!("auth {token} ok\n").as_bytes());
    registry.scan_task_watch_output(&task);
    let row = |watch: &str| {
        pattern_match_frames(&frames)
            .into_iter()
            .find(|frame| frame.watch_id == watch)
            .unwrap_or_else(|| panic!("no batch for {watch}"))
            .batch
            .unwrap()
            .lines[0]
            .text
            .clone()
    };
    // The rest of the credential stays masked.
    assert_eq!(
        row(&prefix_watch),
        format!("auth ghp_{} ok", crate::log_redact::SECRET_PLACEHOLDER)
    );
    // A pattern that is the whole credential is the agent's own text.
    assert_eq!(row(&token_watch), format!("auth {token} ok"));
}

#[test]
fn each_line_once_warning_stays_armed_through_ack_and_restart() {
    for restart in [false, true] {
        for acknowledge_warning in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let (registry, task, frames, watch) =
                each_line_running_fixture_with_once(dir.path(), true);
            let _reap = KillTasksOnDrop::new(registry.clone());
            let mut noise = vec![b'x'; super::super::watch_lines::MAX_LINE_BYTES + 1];
            noise.push(b'\n');
            append_each_line_output(&task.paths.stdout, &noise);
            let warning = scan_until_watch_frame(
                &registry,
                &task,
                &frames,
                "the long-line warning",
                |frame| frame.watch_id == watch && frame.batch.is_some(),
            );
            assert_eq!(
                registry.active_watch_count(&task.task_id),
                1,
                "a warning is not a proven pattern match"
            );
            assert!(!warning.once);
            assert_eq!(warning.batch.as_ref().unwrap().skipped_long_lines, 1);
            assert!(warning.context.contains("the scan is incomplete"));
            let row = || {
                let (_, pool) = registry.db_harness_and_pool_for_session("session").unwrap();
                let conn = pool.lock().unwrap();
                crate::db::bash_watches::get_bash_pattern_watch(
                    &conn,
                    "opencode",
                    "session",
                    &task.task_id,
                    &watch,
                )
                .unwrap()
                .unwrap()
            };
            assert!(row().scanning);
            if acknowledge_warning {
                let ack = registry
                    .ack_pattern_match_for_session(
                        "session",
                        &task.task_id,
                        &watch,
                        warning.match_offset,
                    )
                    .unwrap()
                    .unwrap();
                assert!(!ack.watch_removed);
                assert!(row().scanning);
            }
            let (live, live_frames) = if restart {
                registry.clear_task_watch_state(&task.task_id);
                let (replayed, _, replay_frames) = registry_with_db_and_frames(dir.path());
                replayed
                    .replay_session_inner(dir.path(), "session", None)
                    .unwrap();
                replayed
                    .inner
                    .shutdown
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                assert_eq!(replayed.active_watch_count(&task.task_id), 1);
                for frame in pattern_match_frames(&replay_frames) {
                    assert!(!frame.once);
                }
                (replayed, replay_frames)
            } else {
                (registry.clone(), frames.clone())
            };
            let _reap_live = KillTasksOnDrop::new(live.clone());
            append_each_line_output(&task.paths.stdout, b"READY after warning\n");
            let live_task = live.task_for_session(&task.task_id, "session").unwrap();
            let matched = scan_until_watch_frame(
                &live,
                &live_task,
                &live_frames,
                "the line after the warning",
                |frame| {
                    frame.watch_id == watch
                        && frame.batch.as_ref().is_some_and(|batch| batch.has_matches())
                },
            );
            assert_eq!(
                matched.batch.as_ref().unwrap().lines[0].text,
                "READY after warning"
            );
            assert!(matched.once);
            assert_eq!(live.active_watch_count(&task.task_id), 0);
            let (_, pool) = live.db_harness_and_pool_for_session("session").unwrap();
            let conn = pool.lock().unwrap();
            assert!(
                !crate::db::bash_watches::get_bash_pattern_watch(
                    &conn,
                    "opencode",
                    "session",
                    &task.task_id,
                    &watch
                )
                .unwrap()
                .unwrap()
                .scanning
            );
        }
    }
}

#[test]
fn each_line_over_mask_limit_is_counted_unavailable_without_false_secret_text() {
    let dir = tempfile::tempdir().unwrap();
    let (registry, task, frames, _) = each_line_running_fixture(dir.path());
    let _reap = KillTasksOnDrop::new(registry.clone());
    let line = format!(
        "{{\"status\":\"READY\",\"payload\":\"{}\"}}\n",
        "x".repeat(10 * 1024)
    );
    append_each_line_output(&task.paths.stdout, line.as_bytes());
    registry.scan_task_watch_output(&task);
    let first = pattern_match_frames(&frames).pop().unwrap();
    assert!(
        !first
            .context
            .contains(crate::log_redact::SECRET_PLACEHOLDER),
        "nonsecret text must not be represented as a secret"
    );
    let batch = serde_json::to_value(first.batch.as_ref().unwrap()).unwrap();
    assert_eq!(batch["lines"][0]["unavailable"], true);
    assert_eq!(batch["lines"][0]["offset"], 0);
    assert_eq!(batch["lines"][0]["stream"], "stdout");
    assert_eq!(first.context, "stdout byte 0: 1 matching line over 8 KiB was not shown; AFT can check lines only up to 8 KiB for secrets.");
    assert_eq!(registry.masked_status_page(&task.task_id, TaskArtifact::Stdout, 0, line.as_bytes()),
            line);
    append_each_line_output(&task.paths.stdout, line.as_bytes());
    let both = line.repeat(2);
    assert_eq!(registry.masked_status_page(&task.task_id, TaskArtifact::Stdout, 0, both.as_bytes()),
            both);
}

#[test]
fn masked_status_page_utf8_internal_boundary_renders_character_once() {
    let dir = tempfile::tempdir().unwrap();
    let (registry, task, _, _) = each_line_running_fixture(dir.path());
    let _reap = KillTasksOnDrop::new(registry.clone());
    let line = format!("{}€{}\n", "x".repeat(4095), "y".repeat(1024));
    append_each_line_output(&task.paths.stdout, line.as_bytes());
    let page = registry.masked_status_page(&task.task_id, TaskArtifact::Stdout, 0, line.as_bytes());
    assert_eq!(
        page.matches('€').count(),
        1,
        "an internal byte split must not duplicate a character"
    );
    assert_eq!(page, line);
}

/// A caller may ask for any byte offset, for example "the last 4,000 bytes", so
/// a page can start or end inside a character.
#[test]
fn masked_status_pages_cut_at_any_byte_join_to_the_whole_output() {
    let dir = tempfile::tempdir().unwrap();
    let (registry, task, _, _) = each_line_running_fixture(dir.path());
    let _reap = KillTasksOnDrop::new(registry.clone());
    let text = "┌── büro 🙂\n│ ok ─ é\nplain\n└──🙂🙂──┘\n";
    append_each_line_output(&task.paths.stdout, text.as_bytes());
    let page = |from: usize, to: usize| {
        registry.masked_status_page(
            &task.task_id,
            TaskArtifact::Stdout,
            from as u64,
            &text.as_bytes()[from..to],
        )
    };
    for cut in 0..=text.len() {
        assert_eq!(
            page(0, cut) + &page(cut, text.len()),
            text,
            "pages split at byte {cut}"
        );
        for to in cut..=text.len() {
            page(cut, to);
        }
    }
}

#[test]
fn masked_status_pages_of_invalid_text_start_at_any_byte() {
    let dir = tempfile::tempdir().unwrap();
    let (registry, task, _, _) = each_line_running_fixture(dir.path());
    let _reap = KillTasksOnDrop::new(registry.clone());
    let bytes = b"\xe2\x94 cut \xff\xfe ok \xf0\x9f\x99\nsecond \xe2\x94\x80\xe2\x94\n";
    append_each_line_output(&task.paths.stdout, bytes);
    for from in 0..bytes.len() {
        for to in from..=bytes.len() {
            registry.masked_status_page(
                &task.task_id,
                TaskArtifact::Stdout,
                from as u64,
                &bytes[from..to],
            );
        }
    }
}

#[test]
fn masked_status_page_unavailable_line_now_shows_the_line_and_neighbors() {
    let dir = tempfile::tempdir().unwrap();
    let (registry, task, _, _) = each_line_running_fixture(dir.path());
    let _reap = KillTasksOnDrop::new(registry.clone());
    let input = format!(
        "plain before\n{{\"payload\":\"{}\"}}\nplain after\n",
        "x".repeat(10 * 1024)
    );
    append_each_line_output(&task.paths.stdout, input.as_bytes());
    assert_eq!(registry.masked_status_page(&task.task_id, TaskArtifact::Stdout, 0, input.as_bytes()),
            input);
}

#[test]
fn masked_status_page_keeps_real_secret_redaction_across_chunk_edges() {
    let dir = tempfile::tempdir().unwrap();
    let (registry, task, _, _) = each_line_running_fixture(dir.path());
    let _reap = KillTasksOnDrop::new(registry.clone());
    let secret = "actual-secret-crossing-the-internal-boundary";
    let fixed = "{\"padding\":\"\",\"password\":\"".len();
    let input = format!(
        "{{\"padding\":\"{}\",\"password\":\"{secret}\",\"tail\":\"{}\"}}\n",
        "x".repeat(4090 - fixed),
        "y".repeat(16 * 1024)
    );
    let start = input.find(secret).unwrap();
    assert!(start < 4096 && start + secret.len() > 4096);
    append_each_line_output(&task.paths.stdout, input.as_bytes());
    let page =
        registry.masked_status_page(&task.task_id, TaskArtifact::Stdout, 0, input.as_bytes());
    assert!(!page.contains(secret));
    assert!(!page.contains("actual-secret"));
    assert!(!page.contains("internal-boundary"));
    assert_eq!(page, input.replace(secret, crate::log_redact::SECRET_PLACEHOLDER));
}

#[test]
fn each_line_stream_offsets_do_not_collide_as_ack_versions() {
    let dir = tempfile::tempdir().unwrap();
    let (registry, task, frames, watch) = each_line_running_fixture(dir.path());
    let _reap = KillTasksOnDrop::new(registry.clone());
    append_each_line_output(&task.paths.stdout, b"READY a\n");
    registry.scan_task_watch_output(&task);
    append_each_line_output(&task.paths.stderr, b"READY b\n");
    registry.scan_task_watch_output(&task);
    let frames = pattern_match_frames(&frames);
    assert_eq!(frames.len(), 2);
    assert_eq!(frames[0].batch.as_ref().unwrap().lines[0].offset, 0);
    assert_eq!(frames[1].batch.as_ref().unwrap().lines[0].offset, 0);
    assert!(
        frames[1].match_offset > frames[0].match_offset,
        "different streams must not share an acknowledgement version"
    );
    assert!(registry
        .ack_pattern_match_for_session("session", &task.task_id, &watch, frames[0].match_offset)
        .unwrap()
        .is_none());
    assert_eq!(
        registry
            .pending_pattern_matches_for_session("session")
            .len(),
        1
    );
}

#[test]
fn each_line_final_partial_flush_advances_version_without_cursor_movement() {
    let dir = tempfile::tempdir().unwrap();
    let (registry, task, frames, watch) = each_line_running_fixture(dir.path());
    let _reap = KillTasksOnDrop::new(registry.clone());
    append_each_line_output(&task.paths.stdout, b"READY tail");
    append_each_line_output(&task.paths.stderr, b"READY other\n");
    registry.scan_task_watch_output(&task);
    let first = pattern_match_frames(&frames).pop().unwrap();
    let cursors = registry.watch_stream_cursors(&task.task_id);
    let mut final_match = registry
        .take_watch_line_batches(&task.task_id, true)
        .pop()
        .unwrap();
    assert_eq!(
        final_match.batch.as_ref().unwrap().lines[0].text,
        "READY tail"
    );
    registry.persist_watch_match("session", &task.task_id, &mut final_match, Some(cursors));
    assert_eq!(registry.watch_stream_cursors(&task.task_id), cursors);
    assert!(
        final_match.match_offset > first.match_offset,
        "a final partial line needs a new acknowledgement version even without another read"
    );
    assert!(registry
        .ack_pattern_match_for_session("session", &task.task_id, &watch, first.match_offset)
        .unwrap()
        .is_none());
}

#[test]
fn each_line_ack_version_survives_daemon_restart_before_and_after_ack() {
    for acknowledge_first in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (registry, task, frames, watch) = each_line_running_fixture(dir.path());
        let _reap = KillTasksOnDrop::new(registry.clone());
        append_each_line_output(&task.paths.stdout, b"READY a\n");
        let first = scan_until_watch_frame(&registry, &task, &frames, "the stdout line", |frame| {
            frame.watch_id == watch && frame.batch.is_some()
        });
        let pending_id = first.batch.as_ref().unwrap().pending_id.clone().unwrap();
        if acknowledge_first {
            assert!(registry
                .ack_pattern_match_for_session("session", &task.task_id, &watch, first.match_offset)
                .unwrap()
                .is_some());
        }
        registry.clear_task_watch_state(&task.task_id);
        let (replayed, _, replay_frames) = registry_with_db_and_frames(dir.path());
        let _reap_replayed = KillTasksOnDrop::new(replayed.clone());
        replayed
            .replay_session_inner(dir.path(), "session", None)
            .unwrap();
        replayed
            .inner
            .shutdown
            .store(true, std::sync::atomic::Ordering::SeqCst);
        if !acknowledge_first {
            let replay = pattern_match_frames(&replay_frames).pop().unwrap();
            assert_eq!(replay.match_offset, first.match_offset);
        }
        let replayed_task = replayed.task_for_session(&task.task_id, "session").unwrap();
        append_each_line_output(&task.paths.stderr, b"READY b\n");
        let newest = scan_until_watch_frame(
            &replayed,
            &replayed_task,
            &replay_frames,
            "the stderr line",
            |frame| {
                frame.watch_id == watch
                    && frame.batch.as_ref().is_some_and(|batch| {
                        batch.lines.iter().any(|line| line.stream == "stderr")
                    })
            },
        );
        assert!(
            newest.match_offset > first.match_offset,
            "acknowledged first: {acknowledge_first}"
        );
        assert_eq!(
            newest.batch.as_ref().unwrap().lines.last().unwrap().offset,
            0
        );
        if acknowledge_first {
            assert_ne!(
                newest.batch.as_ref().unwrap().pending_id.as_ref().unwrap(),
                &pending_id
            );
        } else {
            assert_eq!(
                newest.batch.as_ref().unwrap().pending_id.as_ref().unwrap(),
                &pending_id
            );
        }
        assert!(replayed
            .ack_pattern_match_for_session("session", &task.task_id, &watch, first.match_offset)
            .unwrap()
            .is_none());
    }
}

#[test]
fn each_line_default_push_frame_stays_byte_identical() {
    let dir = tempfile::tempdir().unwrap();
    let (registry, _, frames) = registry_with_db_and_frames(dir.path());
    registry.record_live_delivery_session("session-v2");
    registry.emit_bash_pattern_match(
        "session-v2",
        PatternMatch {
            durable_pending: false,
            watch_id: "watch-ready".into(),
            task_id: "bash-running".into(),
            match_text: "READY".into(),
            match_offset: 42,
            context: "READY".into(),
            once: false,
            batch: None,
            literal_pattern: false,
        },
    );
    assert_eq!(
        serde_json::to_string(&pattern_match_frames(&frames)[0]).unwrap(),
        r#"{"type":"bash_pattern_match","task_id":"bash-running","session_id":"session-v2","watch_id":"watch-ready","match_text":"READY","match_offset":42,"context":"READY","once":false,"reason":"pattern_match"}"#
    );
}

fn each_line_terminal_frame() -> BashPatternMatchFrame {
    let dir = tempfile::tempdir().unwrap();
    let (registry, _, frames) = registry_with_db_and_frames(dir.path());
    registry.record_live_delivery_session("session-v2");
    let batch = super::super::watch_lines::LineBatch {
        terminal_summary: true,
        dropped_lines: 7,
        first_dropped_stream: Some("stderr".into()),
        first_dropped_offset: Some(123),
        lines: vec![super::super::watch_lines::WatchLine {
            stream: "stdout".into(),
            offset: 0,
            end_offset: 8,
            count: 1,
            text: "ERROR a".into(),
            unavailable: false,
        }],
        ..Default::default()
    };
    registry.emit_bash_pattern_match(
        "session-v2",
        PatternMatch {
            durable_pending: false,
            watch_id: "watch-ready".into(),
            task_id: "bash-running".into(),
            match_text: "matching lines".into(),
            match_offset: 123,
            context: "ignored".into(),
            once: false,
            batch: Some(batch),
            literal_pattern: false,
        },
    );
    let mut frames = pattern_match_frames(&frames);
    assert_eq!(frames.len(), 1);
    frames.remove(0)
}

#[test]
fn each_line_terminal_rate_exemption_is_one_summary_line() {
    let frame = each_line_terminal_frame();
    assert_eq!(frame.reason, "pattern_match");
    assert_eq!(frame.watch_id, "watch-ready");
    assert_eq!(frame.match_offset, 123);
    assert!(frame.batch.as_ref().unwrap().lines.is_empty());
    assert_eq!(frame.context.lines().count(), 1);
    assert!(frame.context.contains("7 matching lines dropped"));
    assert!(frame.context.contains("stderr_offset: 123"));
    assert!(!frame.context.contains("ERROR a"));
}

#[test]
fn each_line_terminal_summary_frame_fixture() {
    // Host integration tests consume the checked-in native emitter frame
    // (packages/opencode-plugin/src/__tests__/fixtures/each-line-terminal-frame.json),
    // not a reconstruction that could hide a disagreement in durable identity.
    // Spawning cargo from a host test hangs offline builders, so the frame
    // lives in the file and this test pins it: if the emitter changes,
    // update the fixture to the new live frame printed below.
    let live = serde_json::to_value(&each_line_terminal_frame()).unwrap();
    let pinned: serde_json::Value = serde_json::from_str(include_str!(
        "../../../fixtures/opencode/each-line-terminal-frame.json"
    ))
    .unwrap();
    assert_eq!(live, pinned);
}

#[test]
fn pattern_watch_acked_match_does_not_redeliver_after_restart() {
    let dir = tempfile::tempdir().unwrap();
    let storage = dir.path();
    let (registry, db, frames) = registry_with_db_and_frames(storage);
    let _reap = KillTasksOnDrop::new(registry.clone());
    let task_id = registry
        .spawn(
            SpawnPlan::Unsandboxed,
            LONG_RUNNING_COMMAND,
            "session".to_string(),
            storage.to_path_buf(),
            HashMap::new(),
            crate::bash_background::HardKill::After(Duration::from_secs(30)),
            None,
            storage.to_path_buf(),
            10,
            true,
            false,
            Some(storage.to_path_buf()),
        )
        .unwrap();
    registry
        .register_watch(
            task_id.clone(),
            WatchPattern::Substring("READY".into()),
            true,
        )
        .unwrap();
    let task = registry.task_for_session(&task_id, "session").unwrap();
    std::fs::OpenOptions::new()
        .append(true)
        .open(&task.paths.stdout)
        .unwrap()
        .write_all(b"READY\n")
        .unwrap();
    scan_until_watch_frame(&registry, &task, &frames, "the live match", |frame| {
        frame.match_text == "READY"
    });
    // Ack via the same lane completions use.
    assert!(registry
        .ack_completions_for_session(Some("session"), std::slice::from_ref(&task_id))
        .contains(&task_id));
    {
        let conn = db.lock().unwrap();
        let rows = crate::db::bash_watches::list_bash_pattern_watches_for_task(
            &conn, "opencode", "session", &task_id,
        )
        .unwrap();
        assert!(
            rows.is_empty(),
            "acked once-watch rows must be deleted: {rows:?}"
        );
    }

    frames.lock().unwrap().clear();
    let (replayed, _db2, replay_frames) = registry_with_db_and_frames(storage);
    registry
        .inner
        .shutdown
        .store(true, std::sync::atomic::Ordering::SeqCst);
    replayed
        .replay_session_inner(storage, "session", None)
        .unwrap();
    let matches = pattern_match_frames(&replay_frames)
        .into_iter()
        .filter(|frame| frame.task_id == task_id)
        .collect::<Vec<_>>();
    assert!(
        matches.is_empty(),
        "acked match must not re-deliver after restart: {matches:?}"
    );
}

#[test]
fn pending_watch_match_redelivers_after_terminal_cleanup_removes_task_bundle() {
    let dir = tempfile::tempdir().unwrap();
    let storage = dir.path();
    let (registry, db, frames) = registry_with_db_and_frames(storage);
    let task_id = "bash-aaaaaaaaaaaaaaa1";
    let paths = install_delivered_terminal_with_pending_watch(&registry, &db, storage, task_id);
    frames.lock().unwrap().clear();

    registry.cleanup_finished(Duration::ZERO);
    assert!(registry.task(task_id).is_none());
    assert!(
        !paths.json.exists(),
        "cleanup must remove the task metadata bundle"
    );

    let _ = registry.drain_completions_for_session(Some("session"));
    let matches = pattern_match_frames(&frames);
    assert!(
        matches.iter().any(|frame| {
            frame.task_id == task_id
                && frame.watch_id == "watch-00000001"
                && frame.match_text == "(fail)"
                && frame.context == "release output ... (fail)"
        }),
        "durable pending match must redeliver without an in-memory task: {matches:?}"
    );
    assert!(registry
        .ack_completions_for_session(Some("session"), &[task_id.to_string()])
        .contains(&task_id.to_string()));
    let rows = crate::db::bash_watches::list_bash_pattern_watches_for_task(
        &db.lock().unwrap(),
        "opencode",
        "session",
        task_id,
    )
    .unwrap();
    assert!(rows.is_empty(), "ack must end durable redelivery");
}

#[test]
fn status_uses_intact_terminal_db_row_after_task_bundle_cleanup() {
    let dir = tempfile::tempdir().unwrap();
    let storage = dir.path();
    let (registry, db, _frames) = registry_with_db_and_frames(storage);
    let task_id = "bash-aaaaaaaaaaaaaaa2";
    let paths = install_delivered_terminal_with_pending_watch(&registry, &db, storage, task_id);

    registry.cleanup_finished(Duration::ZERO);
    assert!(registry.task(task_id).is_none());
    assert!(
        !paths.json.exists(),
        "cleanup must remove the task metadata bundle"
    );
    assert!(
        crate::db::bash_tasks::get_bash_task(&db.lock().unwrap(), "opencode", "session", task_id)
            .unwrap()
            .is_some(),
        "cleanup must retain the terminal database row"
    );

    let snapshot = registry
        .status(
            task_id,
            "session",
            Some(storage),
            Some(storage),
            RUNNING_OUTPUT_PREVIEW_BYTES,
        )
        .expect("intact terminal row must remain visible after artifact cleanup");
    assert_eq!(snapshot.info.status, BgTaskStatus::Failed);
    assert_eq!(snapshot.exit_code, Some(1));
    assert!(snapshot.info.duration_ms.is_some());
}

#[test]
fn pattern_watch_rows_are_deleted_when_task_is_gc_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let storage = dir.path();
    let (registry, db, _frames) = registry_with_db_and_frames(storage);
    let task_id = "bash-aaaaaaaaaaaaaaaa";
    let paths = task_paths(storage, "session", task_id).unwrap();
    let mut metadata = PersistedTask::starting(
        task_id.to_string(),
        "session".to_string(),
        "true".to_string(),
        storage.to_path_buf(),
        Some(storage.to_path_buf()),
        None,
        true,
        true,
    );
    metadata.mark_terminal(BgTaskStatus::Completed, Some(0), None);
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
                pattern: "x".into(),
                once: true,
                created_at: 1,
                stdout_offset: 0,
                stderr_offset: 0,
                pty_offset: 0,
                scanning: true,
                pending_match: false,
                match_text: None,
                match_offset: None,
                match_context: None,
                each_line: false,
                match_batch: None,
            },
        )
        .unwrap();
    }
    let old = SystemTime::now()
        .checked_sub(Duration::from_secs(25 * 60 * 60))
        .unwrap();
    filetime::set_file_mtime(&paths.json, filetime::FileTime::from_system_time(old)).unwrap();

    let deleted = registry.maybe_gc_persisted(storage).unwrap();
    assert!(
        deleted >= 1,
        "expected GC to delete the terminal task bundle"
    );
    let conn = db.lock().unwrap();
    let watches = crate::db::bash_watches::list_bash_pattern_watches_for_task(
        &conn, "opencode", "session", task_id,
    )
    .unwrap();
    assert!(
        watches.is_empty(),
        "task-row GC must cascade to every persisted watch"
    );
}
