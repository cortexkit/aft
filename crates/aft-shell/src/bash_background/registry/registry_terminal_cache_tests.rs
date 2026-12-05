// Terminal rendering, DB hints, and terminal cache tests.

use super::*;

use super::test_support::terminal_fixture;
#[test]
fn pty_display_counts_one_stream_and_uses_the_pty_detail_field() {
    let (_dir, registry, task) = terminal_fixture();
    let mut metadata = task.state.lock().unwrap().metadata.clone();
    metadata.mode = BgMode::Pty;
    metadata.completion_has_env_secrets = Some(false);
    metadata.completion_has_non_ticket_env_secrets = Some(false);
    std::fs::write(&task.paths.pty, "ok\n").unwrap();
    let buffer = BgBuffer::registered(&task.paths, BgMode::Pty);
    let bodies = registry.display_bodies(&task, &metadata, &buffer);
    assert_eq!(bodies.facts["outputBytes"], 3);
    assert_eq!(bodies.detail["pty"], "ok\n");
    assert!(bodies.detail.get("stdout").is_none());
    assert!(bodies.detail.get("stderr").is_none());
}

#[test]
fn remote_refusal_display_uses_the_proven_code_without_inventing_an_exit() {
    let (_dir, registry, task) = terminal_fixture();
    let mut metadata = task.state.lock().unwrap().metadata.clone();
    metadata.status = BgTaskStatus::Failed;
    metadata.exit_code = None;
    metadata.child_pid = None;
    metadata.remote = Some(serde_json::from_value(serde_json::json!({
            "harness":"h", "session":"s", "stdout_len":0, "stderr_len":0,
            "cancel_requested":false, "explicit_runon":true,
            "pre_start_refusal":{"code":"runon_cd_outside_checkout","message":"private external path","ran":"none"}
        })).unwrap());
    let buffer = task.state.lock().unwrap().buffer.clone();
    let record = registry.display_bodies(&task, &metadata, &buffer).facts;
    assert_eq!(record["outcome"], "error");
    assert_eq!(record["reason"], "runon_cd_outside_checkout");
    assert!(record.get("exitCode").is_none());
    assert!(record.get("endReason").is_none());
    assert!(!serde_json::to_string(&record)
        .unwrap()
        .contains("private external path"));
}

#[cfg(unix)]
fn install_hint(registry: &BgTaskRegistry, task: &Arc<BgTask>, command: &str, enabled: bool) {
    let job = crate::bash_db_hints::HintJob::new(
        command,
        &task.paths.dir,
        &HashMap::new(),
        &crate::sandbox_spawn::SpawnPlan::Unsandboxed,
        enabled,
    );
    registry
        .inner
        .db_hint_jobs
        .lock()
        .unwrap()
        .insert(task.task_id.clone(), (Arc::downgrade(task), Arc::new(job)));
}

#[cfg(unix)]
#[test]
fn a02_hint_reads_are_lazy_and_once_only() {
    use crate::bash_background::persistence::work_counts;
    for size in [0, 1024 * 1024, 10 * 1024 * 1024] {
        for (command, exit, enabled, expected_opens) in [
            ("echo done", Some(0), true, 0),
            ("unknown", Some(1), true, 2),
            ("unknown | cat", Some(0), true, 2),
            ("unknown", Some(1), false, 2),
        ] {
            let (_dir, registry, task) = terminal_fixture();
            std::fs::write(&task.paths.stdout, vec![b'x'; size]).unwrap();
            install_hint(&registry, &task, command, enabled);
            let (mut metadata, buffer) = {
                let state = task.state.lock().unwrap();
                (state.metadata.clone(), state.buffer.clone())
            };
            metadata.exit_code = exit;
            work_counts::reset();
            registry.finish_db_hint(&metadata, &buffer);
            let first = work_counts::get();
            work_counts::reset();
            registry.finish_db_hint(&metadata, &buffer);
            let repeat = work_counts::get();
            assert_eq!(
                repeat.opens, 0,
                "finished hint reread {size} bytes for {command}"
            );
            assert_eq!(
                first.artifact_opens, expected_opens,
                "first hint for {command}"
            );
            assert_eq!(
                first.artifact_bytes,
                if expected_opens == 0 { 0 } else { size }
            );
            assert_eq!(repeat.artifact_bytes, 0);
        }
    }
}

#[cfg(unix)]
#[test]
fn a02_render_shares_the_hint_input_bytes() {
    use crate::bash_background::persistence::work_counts;
    for size in [0, 1024 * 1024, 10 * 1024 * 1024] {
        let (_dir, registry, task) = terminal_fixture();
        std::fs::write(&task.paths.stdout, vec![b'x'; size]).unwrap();
        install_hint(&registry, &task, "unknown", true);
        let (mut metadata, buffer) = {
            let state = task.state.lock().unwrap();
            (state.metadata.clone(), state.buffer.clone())
        };
        metadata.exit_code = Some(1);
        registry.set_compressor(|_, _| CompressionResult::new("final"));
        work_counts::reset();
        let rendered = registry.render_terminal_output(
            &metadata,
            &buffer,
            DiskTruncation::default(),
            Some(&task.paths),
        );
        let work = work_counts::get();
        assert!(!rendered.output_preview.is_empty());
        assert_eq!(
            work.artifact_bytes, size,
            "hint and render must share a raw read"
        );
    }
}

#[test]
fn a02_terminal_cache_fill_is_single_flight() {
    let (_dir, registry, task) = terminal_fixture();
    let registry = registry.clone();
    let renders = Arc::new(AtomicU64::new(0));
    let counter = renders.clone();
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let release_rx = Mutex::new(release_rx);
    registry.set_compressor(move |_, output| {
        let n = counter.fetch_add(1, Ordering::SeqCst);
        entered_tx.send(()).unwrap();
        if n == 0 {
            release_rx.lock().unwrap().recv().unwrap();
        }
        CompressionResult::new(output)
    });
    let first_registry = registry.clone();
    let first_task = task.clone();
    let first = std::thread::spawn(move || {
        first_registry
            .ensure_terminal_output_cache(&first_task)
            .unwrap()
    });
    entered_rx.recv_timeout(Duration::from_secs(30)).unwrap();
    let second_registry = registry.clone();
    let second_task = task.clone();
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let second = std::thread::spawn(move || {
        started_tx.send(()).unwrap();
        second_registry.snapshot_with_terminal_cache(&second_task, 0)
    });
    started_rx.recv().unwrap();
    // Keep the first render in flight while a second cache reader enters.
    let _ = entered_rx.recv_timeout(Duration::from_millis(200));
    release_tx.send(()).unwrap();
    let first = first.join().unwrap();
    let second = second.join().unwrap();
    assert_eq!(first.output_preview, second.output_preview);
    assert_eq!(
        renders.load(Ordering::SeqCst),
        1,
        "concurrent completion/status must render once"
    );
}

#[test]
fn a02_independent_compressors_overlap() {
    let registry = BgTaskRegistry::new(Default::default());
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let release_rx = Mutex::new(release_rx);
    registry.set_compressor(move |command, output| {
        entered_tx.send(command.to_string()).unwrap();
        if command == "first" {
            release_rx.lock().unwrap().recv().unwrap();
        }
        CompressionResult::new(output)
    });
    let first_registry = registry.clone();
    let first = std::thread::spawn(move || {
        first_registry.compress_output("first", "first bytes".into(), Some(0))
    });
    assert_eq!(
        entered_rx.recv_timeout(Duration::from_secs(30)).unwrap(),
        "first"
    );
    let second_registry = registry.clone();
    let second = std::thread::spawn(move || {
        second_registry.compress_output("second", "second bytes".into(), Some(0))
    });
    let overlapped = entered_rx.recv_timeout(Duration::from_secs(30)).is_ok();
    release_tx.send(()).unwrap();
    assert_eq!(first.join().unwrap().text, "first bytes");
    assert_eq!(second.join().unwrap().text, "second bytes");
    assert!(
        overlapped,
        "independent tasks must not wait for the compressor configuration lock"
    );
}

#[test]
fn a02_failed_fill_retries_and_callback_can_reconfigure() {
    let (_dir, registry, task) = terminal_fixture();
    let registry = registry.clone();
    registry.set_compressor(|_, _| panic!("injected render failure"));
    assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(
        || registry.ensure_terminal_output_cache(&task)
    ))
    .is_err());
    assert!(task.state.lock().unwrap().terminal_output_cache.is_none());
    let reconfigure = registry.clone();
    registry.set_compressor(move |_, output| {
        reconfigure.set_compressor(|_, _| CompressionResult::new("replacement"));
        CompressionResult::new(output)
    });
    let rendered = registry.ensure_terminal_output_cache(&task).unwrap();
    assert!(rendered.output_preview.contains("identical output"));
    assert_eq!(
        registry.compress_output("next", "raw".into(), Some(0)).text,
        "replacement"
    );
    assert_eq!(
        registry
            .ensure_terminal_output_cache(&task)
            .unwrap()
            .output_preview,
        rendered.output_preview
    );
}

#[cfg(unix)]
#[test]
fn a02_pty_repeat_and_absent_hint_jobs_do_no_artifact_work() {
    use crate::bash_background::persistence::work_counts;
    let (_dir, registry, task) = terminal_fixture();
    let (mut metadata, buffer) = {
        let state = task.state.lock().unwrap();
        (state.metadata.clone(), state.buffer.clone())
    };
    // Schema probes are created only for local launches; replayed tasks and
    // remote tasks do not retain the local command's probe environment.
    work_counts::reset();
    registry.finish_db_hint(&metadata, &buffer);
    assert_eq!(work_counts::get().artifact_opens, 0);
    metadata.mode = BgMode::Pty;
    metadata.exit_code = Some(1);
    fs::write(&task.paths.pty, "no such table: missing\n").unwrap();
    let pty = BgBuffer::registered(&task.paths, BgMode::Pty);
    install_hint(&registry, &task, "unknown", true);
    registry.finish_db_hint(&metadata, &pty);
    work_counts::reset();
    registry.finish_db_hint(&metadata, &pty);
    assert_eq!(work_counts::get().artifact_opens, 0);
    assert_eq!(work_counts::get().artifact_bytes, 0);
}
