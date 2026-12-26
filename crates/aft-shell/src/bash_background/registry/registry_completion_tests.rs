// Completion token accounting, rendering, delivery, and promotion tests.

#[cfg(unix)]
#[test]
fn bash_background_timeout_cleanup_notice_survives_restart() {
    use crate::bash_background::process::TimeoutCleanup;

    const WARNING: &str = "The command timed out. AFT could not confirm that all child processes stopped; some may still be running.";
    let session = "session";
    let task_id = "bash-aaaaaaaaaaaaaaa1";
    let unconfirmed = TimeoutCleanup {
        incomplete: true,
        observed_survivors: 0,
    };
    let stopped = WARNING.strip_prefix("The command timed out. ").unwrap();
    for (cleanup, status, exit, label, expected_warning) in [
        (
            TimeoutCleanup::default(),
            BgTaskStatus::TimedOut,
            124,
            "timed out",
            "".to_string(),
        ),
        (
            unconfirmed,
            BgTaskStatus::TimedOut,
            124,
            "timed out",
            format!("    {WARNING}\n"),
        ),
        (
            unconfirmed,
            BgTaskStatus::Killed,
            137,
            "killed",
            format!("    {stopped}\n"),
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let layout = create_task_layout(dir.path(), session, task_id).unwrap();
        fs::write(&layout.paths.stdout, "captured output\n").unwrap();
        fs::write(&layout.paths.stderr, "").unwrap();
        let mut metadata = PersistedTask::starting(
            task_id.into(),
            session.into(),
            "printf 'captured output\\n'; sleep 60".into(),
            dir.path().to_path_buf(),
            Some(dir.path().to_path_buf()),
            Some(30_000),
            true,
            false,
        );
        metadata.harness = Some(Harness::Opencode.storage_segment());
        metadata.completion_has_env_secrets = Some(false);
        metadata.completion_has_non_ticket_env_secrets = Some(false);
        write_task_at(&layout, &metadata).unwrap();
        metadata.mark_terminal(status.clone(), Some(exit), None);
        // Model the stop's terminal record without needing macOS process cleanup.
        metadata.timeout_cleanup = Some(cleanup);

        let (original, _, _) = registry_with_db_and_frames(dir.path());
        original.persist_task(&layout.paths, &metadata).unwrap();
        original.enqueue_completion_if_needed(&metadata, Some(&layout.paths), false);

        let assert_notice = |completion: BgCompletion| {
            assert_eq!(completion.status, status);
            assert_eq!(completion.exit_code, Some(exit));
            let frame = serde_json::to_value(completion.into_push_frame()).unwrap();
            let notice = crate::bash_background::notice_text::completion(&frame);
            assert_eq!(notice, format!("<system-reminder>\n[BACKGROUND BASH COMPLETED]\n- task {task_id} ({label})\n{expected_warning}    captured output\n</system-reminder>"));
        };
        assert_notice(wait_for_pending_completion(&original, session, task_id));
        original.detach();

        let (restarted, _, _) = registry_with_db_and_frames(dir.path());
        restarted.replay_session(dir.path(), session).unwrap();
        assert_notice(wait_for_pending_completion(&restarted, session, task_id));
        restarted.detach();
    }
}

#[test]
fn bash_background_saved_render_golden() {
    let dir = tempfile::tempdir().unwrap();
    let (registry, db, _frames) = registry_with_db_and_frames(dir.path());
    let task_id = "bash-aaaaaaaaaaaaaaa1";
    let paths = install_delivered_terminal_with_pending_watch(&registry, &db, dir.path(), task_id);

    let reason = hard_kill_reason(HardKillDeadline {
        limit_ms: 90_000,
        source: HardKillSource::Timeout,
    });
    let mut metadata = read_task(&paths.json).unwrap();
    metadata.status_reason = Some(reason);
    write_task(&paths.json, &metadata).unwrap();
    assert_eq!(
        read_task(&paths.json)
            .unwrap()
            .status_reason
            .unwrap()
            .as_bytes(),
        b"killed by the `timeout` of 90s you passed (exit 124)"
    );

    let mut matched = PatternMatch {
        durable_pending: false,
        watch_id: "watch-00000001".into(),
        task_id: task_id.into(),
        match_text: "ERROR".into(),
        match_offset: 16,
        context: String::new(),
        once: true,
        literal_pattern: true,
        batch: Some(super::super::watch_lines::LineBatch {
            lines: vec![super::super::watch_lines::WatchLine {
                stream: "stderr".into(),
                offset: 16,
                end_offset: 30,
                text: "ERROR missing".into(),
                count: 2,
                unavailable: false,
            }],
            ..Default::default()
        }),
    };
    registry.persist_watch_match("session", task_id, &mut matched, Some((0, 30, 0)));
    let saved = crate::db::bash_watches::get_bash_pattern_watch(
        &db.lock().unwrap(),
        "opencode",
        "session",
        task_id,
        "watch-00000001",
    )
    .unwrap()
    .unwrap();
    assert_eq!(
        saved.match_context.unwrap().as_bytes(),
        "stderr byte 16 ×2: ERROR missing".as_bytes()
    );

    #[cfg(unix)]
    {
        let mut preview = "Error: no such table: widgets".to_string();
        crate::shell_format::append_db_schema_hint(&mut preview, "Schema: widget(id)");
        registry.save_completion_preview(task_id, &preview, false, &None);
        let saved = read_task(&paths.json).unwrap().completion_preview.unwrap();
        assert_eq!(
            saved.output_preview.as_bytes(),
            b"Error: no such table: widgets\n\nSchema: widget(id)"
        );
    }
}

#[test]
fn completion_tokenization_failure_skips_all_metrics() {
    for failed in ["raw", "rendered"] {
        let counts = super::completion_counts_for_text("raw", Some("rendered"), |text| {
            if text == failed {
                None
            } else {
                Some(7)
            }
        });
        assert!(counts.tokens_skipped, "failed counting {failed}");
        assert_eq!(counts.original_tokens, None);
        assert_eq!(counts.compressed_tokens, None);
        assert_eq!(counts.original_bytes, None);
        assert_eq!(counts.compressed_bytes, None);
    }
}

#[test]
fn completion_regex_failure_marks_metrics_unavailable() {
    let rendered = format!("prefix{}suffix", " ".repeat(1_000_001));
    let counts = super::completion_counts_for_text("raw", Some(&rendered), super::token_count_u32);
    assert!(counts.tokens_skipped);
    assert_eq!(counts.original_tokens, None);
    assert_eq!(counts.compressed_tokens, None);
    assert_eq!(counts.original_bytes, None);
    assert_eq!(counts.compressed_bytes, None);
}

#[test]
fn completion_without_rendering_tokenizes_once() {
    let mut calls = Vec::new();
    let counts = super::completion_counts_for_text("raw", None, |text| {
        calls.push(text.to_string());
        Some(7)
    });
    assert_eq!(counts.original_tokens, Some(7));
    assert_eq!(counts.compressed_tokens, Some(7));
    assert_eq!(counts.original_bytes, Some(3));
    assert_eq!(counts.compressed_bytes, Some(3));
    assert_eq!(calls, ["raw"]);
}

#[test]
fn completion_with_rendering_counts_both_texts() {
    let mut calls = Vec::new();
    let counts = super::completion_counts_for_text("raw", Some("rendered"), |text| {
        calls.push(text.to_string());
        Some(text.len() as u32)
    });
    assert_eq!(counts.original_tokens, Some(3));
    assert_eq!(counts.compressed_tokens, Some(8));
    assert_eq!(counts.original_bytes, Some(3));
    assert_eq!(counts.compressed_bytes, Some(8));
    assert_eq!(calls, ["raw", "rendered"]);
}

#[test]
fn completion_token_counts_skip_kills_but_preserve_normal_counts() {
    let root = tempfile::tempdir().unwrap();
    let layout = allocate_task_layout(root.path(), "session").unwrap();
    fs::write(&layout.paths.stdout, "hello world").unwrap();
    fs::write(&layout.paths.stderr, "").unwrap();
    // This test is only about the counting policy, so read the files by
    // exact path. The registered lookup re-resolves the task layout from
    // its saved metadata, which this fixture never writes.
    let buffer = BgBuffer::new(layout.paths.stdout.clone(), layout.paths.stderr.clone());
    let mut metadata = PersistedTask::starting(
        layout.paths.task_id.clone(),
        "session".into(),
        "printf 'hello world'".into(),
        root.path().to_path_buf(),
        Some(root.path().to_path_buf()),
        None,
        true,
        false,
    );
    let registry = BgTaskRegistry::default();
    for (status, skipped) in [
        (BgTaskStatus::Completed, false),
        (BgTaskStatus::Failed, false),
        (BgTaskStatus::Killed, true),
        (BgTaskStatus::TimedOut, true),
    ] {
        metadata.status = status;
        let counts = registry.completion_token_counts(
            &metadata,
            Some(&buffer),
            None,
            None,
            CompletionTokenPolicy::Count,
        );
        assert_eq!(counts.tokens_skipped, skipped, "{:?}", metadata.status);
        assert_eq!(counts.original_tokens, (!skipped).then_some(2));
        assert_eq!(counts.compressed_tokens, (!skipped).then_some(2));
        assert_eq!(counts.original_bytes, (!skipped).then_some(11));
        assert_eq!(counts.compressed_bytes, (!skipped).then_some(11));

        // Removing a project root can reach an already-terminal task with
        // live children; a memory-limit kill uses Failed rather than Killed.
        let counts = registry.completion_token_counts(
            &metadata,
            Some(&buffer),
            None,
            None,
            CompletionTokenPolicy::Skip,
        );
        assert!(counts.tokens_skipped);
        assert_eq!(counts.original_tokens, None);
        assert_eq!(counts.compressed_tokens, None);
    }
}

#[test]
fn completion_missing_token_counts_only_warn_when_expected() {
    let registry = BgTaskRegistry::default();
    let mut metadata = PersistedTask::starting(
        "bash-0000000000000100".into(),
        "session".into(),
        "true".into(),
        PathBuf::from("."),
        None,
        None,
        true,
        false,
    );
    for (status, policy, level) in [
        (BgTaskStatus::Killed, CompletionTokenPolicy::Count, "DEBUG "),
        (
            BgTaskStatus::TimedOut,
            CompletionTokenPolicy::Count,
            "DEBUG ",
        ),
        (BgTaskStatus::Failed, CompletionTokenPolicy::Skip, "DEBUG "),
        (
            BgTaskStatus::Completed,
            CompletionTokenPolicy::Skip,
            "DEBUG ",
        ),
        (
            BgTaskStatus::Completed,
            CompletionTokenPolicy::Count,
            "WARN ",
        ),
    ] {
        metadata.status = status;
        let counts = registry.completion_token_counts(&metadata, None, None, None, policy);
        let (_, lines) = crate::logging::capture_log_lines(|| {
            registry.record_compression_event_if_applicable(&metadata, &counts);
        });
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].starts_with(level), "{lines:?}");
    }

    let counts = completion_counts_for_text("raw", None, |_| None);
    let (_, lines) = crate::logging::capture_log_lines(|| {
        registry.record_compression_event_if_applicable(&metadata, &counts);
    });
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].starts_with("WARN "), "{lines:?}");
}

#[test]
fn has_completions_for_session_matches_pending_delivery() {
    let registry = BgTaskRegistry::default();
    assert!(!registry.has_completions_for_session(Some("session")));
    assert!(!registry.has_completions_for_session(None));

    let dir = tempfile::tempdir().unwrap();
    let (_task_id, task) =
        insert_terminal_piped_task(&registry, &dir, QUICK_SUCCESS_COMMAND, "done\n", "", false);
    registry.post_terminal_transition(&task, true).unwrap();

    assert!(registry.has_completions_for_session(Some("session")));
    assert!(registry.has_completions_for_session(None));
    assert!(!registry.has_completions_for_session(Some("other-session")));

    let completions = registry.drain_completions_for_session(Some("session"));
    assert_eq!(completions.len(), 1);
    assert_eq!(completions[0].task_id, task.task_id);
}

#[test]
fn completion_drain_redelivers_until_ack_marks_it_delivered() {
    let registry = BgTaskRegistry::default();
    let dir = tempfile::tempdir().unwrap();
    let (task_id, task) =
        insert_terminal_piped_task(&registry, &dir, QUICK_SUCCESS_COMMAND, "done\n", "", false);
    registry.post_terminal_transition(&task, true).unwrap();

    let first = registry.drain_completions_for_session(Some("session"));
    let second = registry.drain_completions_for_session(Some("session"));
    assert_eq!(first.len(), 1);
    assert_eq!(second.len(), 1);
    assert_eq!(first[0].task_id, task_id);
    assert_eq!(second[0].task_id, task_id);

    let resolved =
        resolve_task_layout(&session_tasks_dir(dir.path(), "session"), &task_id).unwrap();
    assert!(!read_task_at(&resolved).unwrap().completion_delivered);

    assert_eq!(
        registry.ack_completions_for_session(Some("session"), std::slice::from_ref(&task_id)),
        vec![task_id.clone()]
    );
    assert!(registry
        .drain_completions_for_session(Some("session"))
        .is_empty());
    assert!(read_task_at(&resolved).unwrap().completion_delivered);
}

#[test]
fn ack_marks_delivered_even_when_completion_was_already_consumed_locally() {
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
    registry
        .kill_with_status(&task_id, "session", BgTaskStatus::Killed)
        .unwrap();
    assert_eq!(
        registry
            .drain_completions_for_session(Some("session"))
            .len(),
        1
    );

    // Simulate the plugin consuming a sync bash_watch({ exit:true }) result
    // locally before the Rust completion queue is drained/acked.
    registry.inner.completions.lock().unwrap().clear();

    assert_eq!(
        registry.ack_completions_for_session(Some("session"), std::slice::from_ref(&task_id)),
        vec![task_id.clone()]
    );
    assert!(registry
        .drain_completions_for_session(Some("session"))
        .is_empty());

    let resolved =
        resolve_task_layout(&session_tasks_dir(dir.path(), "session"), &task_id).unwrap();
    let metadata = read_task_at(&resolved).unwrap();
    assert!(metadata.completion_delivered);

    let replayed = BgTaskRegistry::default();
    replayed
        .replay_session_inner(dir.path(), "session", None)
        .unwrap();
    assert!(replayed
        .drain_completions_for_session(Some("session"))
        .is_empty());
}
