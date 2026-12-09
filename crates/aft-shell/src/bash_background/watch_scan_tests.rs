//! Watch scans over captures that a restart interrupts or that cannot all be
//! opened.

use super::tests::{pattern_match_frames, registry_with_db_and_frames};
use super::watch_scan::{set_match_writes_before_stop_for_test, set_watch_scan_budget_for_test};
use super::*;

/// Spawn a long-running piped task with a repeating `READY` watch. The
/// registry's watchdog is stopped first, so only the test scans the output.
fn watched_task(storage: &Path, registry: &BgTaskRegistry) -> (Arc<BgTask>, String) {
    let task_id = registry
        .spawn(
            SpawnPlan::Unsandboxed,
            "sleep 30",
            "session".to_string(),
            storage.to_path_buf(),
            HashMap::new(),
            crate::bash_background::HardKill::After(Duration::from_secs(60)),
            None,
            storage.to_path_buf(),
            10,
            true,
            false,
            Some(storage.to_path_buf()),
        )
        .unwrap();
    registry
        .inner
        .shutdown
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let watch_id = registry
        .register_watch(
            task_id.clone(),
            WatchPattern::Substring("READY".into()),
            false,
        )
        .unwrap();
    (
        registry.task_for_session(&task_id, "session").unwrap(),
        watch_id,
    )
}

fn append(path: &Path, bytes: &[u8]) {
    fs::OpenOptions::new()
        .append(true)
        .open(path)
        .unwrap()
        .write_all(bytes)
        .unwrap();
}

#[test]
fn background_poll_work_counts_by_caller() {
    use crate::bash_background::persistence::{create_task_layout, work_counts};

    const TASKS: usize = 20;
    const WATCHERS: usize = 10;
    const PATTERNS_PER_TASK: usize = 2;
    const POLLS: usize = 5;
    let storage = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    let tasks: Vec<_> = (0..TASKS)
        .map(|index| {
            let id = format!("bash-{index:016x}");
            let layout = create_task_layout(storage.path(), "session", &id).unwrap();
            let mut metadata = PersistedTask::starting(
                id.clone(),
                "session".into(),
                "printf 'a realistic long build command'; ".repeat(128),
                storage.path().into(),
                Some(storage.path().into()),
                None,
                false,
                false,
            );
            metadata.status = BgTaskStatus::Running;
            metadata.sandbox_native = true;
            write_task_at(&layout, &metadata).unwrap();
            let mut handles = TaskIoHandles::create(&layout, BgMode::Pipes, false).unwrap();
            handles
                .write(TaskArtifact::Stdout, b"quiet output\n")
                .unwrap();
            registry
                .insert_rehydrated_task(metadata, layout.paths, false)
                .unwrap();
            let task = registry.task(&id).unwrap();
            for index in 0..PATTERNS_PER_TASK {
                registry
                    .register_watch(
                        id.clone(),
                        WatchPattern::Substring(format!("READY-{index}")),
                        false,
                    )
                    .unwrap();
            }
            task
        })
        .collect();

    let measure = |caller, poll: &mut dyn FnMut()| {
        work_counts::reset();
        for _ in 0..POLLS {
            poll();
        }
        let counts = work_counts::get();
        eprintln!("{caller}: {TASKS} tasks, {WATCHERS} watchers, {POLLS} polls: {counts:?}");
        counts
    };
    let watch = measure("pattern-watch scan (shared)", &mut || {
        for task in &tasks {
            assert!(registry.scan_task_watch_output(task));
        }
    });
    assert_eq!(
        watch.parses,
        TASKS * 2,
        "only the first scan should open each stream"
    );
    let status = measure("status snapshot (no preview)", &mut || {
        for _ in 0..WATCHERS {
            for task in &tasks {
                assert!(!task.snapshot(0).sandbox_unavailable);
            }
        }
    });
    assert_eq!(
        status.opens, 0,
        "an empty marker cannot report sandbox failure"
    );
    let preview = measure("status snapshot (128-byte preview)", &mut || {
        for _ in 0..WATCHERS {
            for task in &tasks {
                let snapshot = task.snapshot(128);
                assert!(snapshot.output_preview.contains("quiet output"));
                assert!(!snapshot.sandbox_unavailable);
            }
        }
    });
    assert_eq!(
        preview.parses,
        TASKS * 2,
        "observers should reuse the first preview"
    );
    let mut feed_cache = Default::default();
    measure("live shells feed (shared snapshot cache)", &mut || {
        assert_eq!(
            registry
                .shell_snapshots_cached(&mut feed_cache, |_| true)
                .len(),
            TASKS
        );
    });
    measure("cleanup (not expired)", &mut || {
        registry.cleanup_finished(Duration::from_secs(60 * 60));
    });

    let changed = &tasks[0];
    append(&changed.paths.stdout, b"new output\n");
    let watch = measure("pattern-watch scan (one task appended)", &mut || {
        for task in &tasks {
            assert!(registry.scan_task_watch_output(task));
        }
    });
    assert_eq!(watch.parses, 2);
    let preview = measure("status snapshot (one task appended)", &mut || {
        for task in &tasks {
            assert_eq!(
                task.snapshot(128).output_preview.contains("new output"),
                task.task_id == changed.task_id
            );
        }
    });
    assert_eq!(preview.parses, 2);

    // A replacement may have the same size and timestamp as its predecessor.
    let path = &changed.paths.stdout;
    let replacement = path.with_extension("replacement");
    let modified = filetime::FileTime::from_last_modification_time(&fs::metadata(path).unwrap());
    fs::write(&replacement, b"loud! output\nnew output\n").unwrap();
    filetime::set_file_mtime(&replacement, modified).unwrap();
    fs::rename(replacement, path).unwrap();
    assert!(changed
        .snapshot(128)
        .output_preview
        .contains("loud! output"));

    // A cached preview must not bypass the resolver's duplicate-layout check.
    let flat_record = changed
        .paths
        .session_dir
        .join(format!("{}.json", changed.task_id));
    fs::copy(&changed.paths.json, &flat_record).unwrap();
    let refused = changed.snapshot(128);
    assert!(refused.output_truncated);
    assert!(!refused.output_preview.contains("loud! output"));
    fs::remove_file(flat_record).unwrap();
    assert!(changed
        .snapshot(128)
        .output_preview
        .contains("loud! output"));

    fs::write(&changed.paths.sandbox_unavailable, b"sandbox_unavailable").unwrap();
    assert!(changed.snapshot(0).sandbox_unavailable);
}

#[test]
fn an_unreadable_stderr_capture_does_not_stop_stdout_matches() {
    let dir = tempfile::tempdir().unwrap();
    let (registry, _db, frames) = registry_with_db_and_frames(dir.path());
    let (task, _watch) = watched_task(dir.path(), &registry);
    assert!(registry.scan_task_watch_output(&task));
    fs::remove_file(&task.paths.stderr).unwrap();
    append(&task.paths.stdout, b"READY now\n");

    registry.scan_task_watch_output(&task);

    assert!(
        pattern_match_frames(&frames)
            .iter()
            .any(|frame| frame.task_id == task.task_id),
        "the stdout match was not delivered because stderr could not be opened"
    );
    let _ = registry.kill(&task.task_id, "session");
}

#[test]
fn a_watch_exit_notice_names_a_stream_that_could_not_be_read() {
    let dir = tempfile::tempdir().unwrap();
    let storage = dir.path();
    let (registry, _db, frames) = registry_with_db_and_frames(storage);
    let task_id = registry
        .spawn(
            SpawnPlan::Unsandboxed,
            &format!(
                "{}; echo done",
                crate::test_gate::gate("ready", "sleep 0.01")
            ),
            "session".to_string(),
            storage.to_path_buf(),
            HashMap::new(),
            crate::bash_background::HardKill::After(Duration::from_secs(60)),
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
            WatchPattern::Substring("NEVER PRINTED".into()),
            false,
        )
        .unwrap();
    let task = registry.task_for_session(&task_id, "session").unwrap();
    fs::remove_file(&task.paths.stderr).unwrap();
    fs::write(storage.join("ready"), "").unwrap();

    let exit_prefix = format!("task {task_id} exited");
    let deadline = Instant::now() + Duration::from_secs(30);
    // The live notice needs a connected session; the saved one does not.
    let notice = loop {
        let mut notices = pattern_match_frames(&frames);
        notices.extend(registry.pending_pattern_matches_for_session("session"));
        if let Some(frame) = notices
            .into_iter()
            .find(|frame| frame.task_id == task_id && frame.context.starts_with(&exit_prefix))
        {
            break frame;
        }
        assert!(
            Instant::now() < deadline,
            "the watch never got the task's exit"
        );
        std::thread::sleep(Duration::from_millis(20));
    };

    assert!(
        notice
            .context
            .ends_with("\nwatch: stderr could not be read, so it was not checked for the pattern"),
        "{:?}",
        notice.context
    );
    assert!(
        !notice.context.contains("watch: stdout"),
        "{:?}",
        notice.context
    );
}

#[test]
fn a_restart_between_two_match_writes_loses_neither_match() {
    let dir = tempfile::tempdir().unwrap();
    let storage = dir.path();
    let (registry, _db, _frames) = registry_with_db_and_frames(storage);
    let (task, watch_id) = watched_task(storage, &registry);
    // Two matches in different 64 KiB scan chunks, the second far more than
    // a scan's overlap before the end, so resuming at the end cannot see it.
    let filler = format!("{}\n", "f".repeat(99)).repeat(700);
    let mut output = b"READY one\n".to_vec();
    output.extend_from_slice(filler.as_bytes());
    output.extend_from_slice(b"READY two\n");
    output.extend_from_slice(filler[..16 * 1024].as_bytes());
    append(&task.paths.stdout, &output);

    // Stop the scan right after it saved its first match, as a restart
    // would.
    set_watch_scan_budget_for_test(Some(Duration::from_secs(30)));
    set_match_writes_before_stop_for_test(Some(1));
    registry.scan_task_watch_output(&task);
    set_match_writes_before_stop_for_test(None);
    set_watch_scan_budget_for_test(None);
    registry.clear_task_watch_state(&task.task_id);

    let (replayed, _db2, replay_frames) = registry_with_db_and_frames(storage);
    replayed
        .replay_session_inner(storage, "session", None)
        .unwrap();

    let mut contexts: Vec<String> = pattern_match_frames(&replay_frames)
        .into_iter()
        .filter(|frame| frame.watch_id == watch_id)
        .map(|frame| frame.context)
        .collect();
    contexts.extend(
        replayed
            .pending_pattern_matches_for_session("session")
            .into_iter()
            .filter(|frame| frame.watch_id == watch_id)
            .map(|frame| frame.context),
    );
    assert!(
        contexts.iter().any(|context| context.contains("READY two")),
        "the second match was neither delivered nor saved after the restart: {contexts:?}"
    );
    let _ = replayed.kill(&task.task_id, "session");
    let _ = registry.kill(&task.task_id, "session");
}
