// Artifact ownership and paging, output rendering, and preview tests.

#[test]
fn gh_structured_detection_rejects_piped_commands() {
    assert!(is_gh_structured_command(
        "gh issue list --json number,title"
    ));
    assert!(is_gh_structured_command(
        "cd repo && gh issue list --json number,title"
    ));

    assert!(!is_gh_structured_command(
        "gh issue list --json number,title | jq '.[]'"
    ));
    assert!(!is_gh_structured_command(
        "gh issue list --json number,title |"
    ));
}

/// A capture that cannot be read at render time is named in the reply
/// instead of looking like a command that printed nothing; the readable
/// stream and a legitimately empty capture are unaffected.
#[test]
fn unreadable_piped_capture_is_named_not_rendered_as_empty() {
    for compressed in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let registry = BgTaskRegistry::default();
        let (task_id, task) =
            insert_terminal_piped_task(&registry, &dir, "cmd", "", "warning: kept\n", compressed);
        fs::remove_file(&task.paths.stdout).unwrap();
        let status = registry.observed_status(&task_id, "session", 8192).unwrap();
        assert!(
            status.output_preview.contains("warning: kept"),
            "{status:?}"
        );
        assert!(
            status
                .output_preview
                .contains("[stdout could not be read (")
                && status
                    .output_preview
                    .contains("); the output above may be incomplete]"),
            "compressed={compressed}: {status:?}"
        );
        assert!(status.output_truncated, "compressed={compressed}");

        let (task_id, _) =
            insert_terminal_piped_task(&registry, &dir, "cmd", "", "warning: kept\n", compressed);
        let status = registry.observed_status(&task_id, "session", 8192).unwrap();
        assert!(
            !status.output_preview.contains("could not be read"),
            "{status:?}"
        );
        assert!(!status.output_truncated, "compressed={compressed}");
    }
}

pub(crate) use super::test_support::insert_terminal_piped_task;

#[test]
fn status_page_masks_the_same_capture_that_supplied_its_offset() {
    use crate::bash_background::persistence::{allocate_task_layout, replace_artifact_with_tail};
    let registry = BgTaskRegistry::default();
    let dir = tempfile::tempdir().unwrap();
    let source = format!("old 001\nold 002\nnew 001\nnew 002\n{}", "other line\n".repeat(5000));
    let layout = allocate_task_layout(dir.path(), "session").unwrap();
    let id = layout.paths.task_id.clone();
    let mut record = PersistedTask::starting(
        id.clone(), "session".into(), "build".into(), dir.path().into(), None, None, false, false,
    );
    record.mark_terminal(BgTaskStatus::Completed, Some(0), None);
    crate::bash_background::persistence::write_task_at(&layout, &record).unwrap();
    fs::write(&layout.paths.stdout, &source).unwrap();
    fs::write(&layout.paths.stderr, "").unwrap();
    registry
        .insert_rehydrated_task(record, layout.paths.clone(), true)
        .unwrap();
    let stdout = TaskArtifact::Stdout;
    ARTIFACT_RANGE_AFTER_STAT.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(|paths| {
            let len = fs::metadata(&paths.stdout).unwrap().len();
            assert_eq!(
                replace_artifact_with_tail(paths, TaskArtifact::Stdout, len - 16).unwrap(),
                16
            );
        }));
    });
    let mut sampled = registry
        .read_artifact_page_context(&id, "session", stdout, 8)
        .unwrap();
    let page = &sampled.page;
    let start = page.next_offset - page.bytes.len() as u64;
    assert_eq!((page.removed_prefix, start), (0, 8));
    assert!(page.bytes.starts_with(b"old 002\n"));
    let fresh = registry
        .read_artifact_page_context(&id, "session", stdout, 8)
        .unwrap();
    assert_eq!(fresh.page.removed_prefix, 16);
    let (shown, display, content) = registry.masked_status_page_with_display(
        &id,
        stdout,
        (start, &page.bytes[..4096]),
        Some(("session", None)),
        true,
        Some(&mut sampled.source),
    );
    for text in [shown.as_str(), display.as_deref().unwrap(), content.as_str()] {
        assert!(
            text.starts_with("old 002\n"),
            "first line: {:?}",
            text.lines().next()
        );
    }
}

#[test]
fn status_page_does_not_treat_a_growing_sample_as_terminal_for_masking() {
    use std::io::Write;

    let registry = BgTaskRegistry::default();
    let dir = tempfile::tempdir().unwrap();
    let partial = "ready\nhttps://user:unfinished-value";
    let (id, task) = insert_terminal_piped_task(&registry, &dir, "true", partial, "", false);
    let stdout = TaskArtifact::Stdout;
    let mut sampled = registry
        .read_artifact_page_context(&id, "session", stdout, 0)
        .unwrap();
    fs::OpenOptions::new()
        .append(true)
        .open(&task.paths.stdout)
        .unwrap()
        .write_all(b"-suffix@example.test\n")
        .unwrap();

    assert_eq!(sampled.page.next_offset, partial.len() as u64);
    let (shown, display, content) = registry.masked_status_page_with_display(
        &id,
        stdout,
        (0, &sampled.page.bytes),
        Some(("session", None)),
        true,
        Some(&mut sampled.source),
    );
    assert!(
        shown.contains("ready") && shown.contains(completion_preview::TRUNCATED_PREVIEW_WITHHELD),
        "{shown}"
    );
    for text in [shown.as_str(), display.as_deref().unwrap(), content.as_str()] {
        assert!(!text.contains("unfinished-value"), "{text}");
    }
}

#[test]
fn approved_artifact_range_pages_without_skipping_bytes() {
    let registry = BgTaskRegistry::default();
    let dir = tempfile::tempdir().unwrap();
    let output = "abcdefgh".repeat(32 * 1024);
    let (id, _task) = insert_terminal_piped_task(&registry, &dir, "true", &output, "", false);
    let mut cursor = 11;
    let mut collected = Vec::new();
    loop {
        let (bytes, next) = registry
            .read_artifact_range(&id, "session", TaskArtifact::Stdout, cursor)
            .unwrap();
        assert!(
            bytes.len() <= 64 * 1024,
            "one read allocated {} bytes",
            bytes.len()
        );
        assert_eq!(next, cursor + bytes.len() as u64);
        if bytes.is_empty() {
            break;
        }
        collected.extend(bytes);
        cursor = next;
    }
    assert_eq!(collected, &output.as_bytes()[11..]);
}

#[test]
fn approved_artifact_short_read_returns_actual_next_offset() {
    let registry = BgTaskRegistry::default();
    let dir = tempfile::tempdir().unwrap();
    let (id, _task) = insert_terminal_piped_task(&registry, &dir, "true", "abcdefghij", "", false);
    ARTIFACT_RANGE_AFTER_STAT.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(|paths| {
            fs::write(&paths.stdout, "abcde").unwrap();
        }))
    });
    let (bytes, next) = registry
        .read_artifact_range(&id, "session", TaskArtifact::Stdout, 2)
        .unwrap();
    assert_eq!(bytes, b"cde");
    assert_eq!(next, 5, "sampled EOF skipped unread bytes after shortening");
}

#[test]
fn bash_zero_preview_running_status_skips_output_read_while_explicit_preview_reads() {
    let registry = BgTaskRegistry::default();
    let dir = tempfile::tempdir().unwrap();
    let task_id = random_slug();
    let paths = task_paths(dir.path(), "session", &task_id).unwrap();
    fs::create_dir_all(&paths.dir).unwrap();
    fs::write(&paths.stdout, "live output\n").unwrap();
    fs::write(&paths.stderr, "").unwrap();
    let stdout_path = paths.stdout.clone();
    let mut metadata = PersistedTask::starting(
        task_id.clone(),
        "session".to_string(),
        "sleep 60".to_string(),
        dir.path().to_path_buf(),
        Some(dir.path().to_path_buf()),
        Some(30_000),
        true,
        false,
    );
    metadata.status = BgTaskStatus::Running;
    write_task(&paths.json, &metadata).unwrap();
    registry
        .insert_rehydrated_task(metadata, paths, false)
        .expect("insert running task");

    crate::bash_background::buffer::reset_tail_read_count(&stdout_path);
    for _ in 0..5 {
        let snapshot = registry
            .status(&task_id, "session", Some(dir.path()), Some(dir.path()), 0)
            .expect("running snapshot");
        assert_eq!(snapshot.info.status, BgTaskStatus::Running);
        assert!(snapshot.output_preview.is_empty());
    }
    assert_eq!(
        crate::bash_background::buffer::tail_read_count(&stdout_path),
        0
    );

    let snapshot = registry
        .status(
            &task_id,
            "session",
            Some(dir.path()),
            Some(dir.path()),
            RUNNING_OUTPUT_PREVIEW_BYTES,
        )
        .expect("explicit running snapshot");
    assert_eq!(snapshot.output_preview, "live output\n");
    assert_eq!(
        crate::bash_background::buffer::tail_read_count(&stdout_path),
        1
    );
}

#[test]
fn artifact_read_capability_requires_exact_canonical_path_and_session() {
    let registry = BgTaskRegistry::default();
    let dir = tempfile::tempdir().unwrap();
    let (_task_id, task) = insert_terminal_piped_task(
        &registry,
        &dir,
        "printf output",
        "stdout\n",
        "stderr\n",
        true,
    );
    fs::write(&task.paths.exit, "0\n").unwrap();

    assert!(registry.is_session_owned_artifact_path("session", &task.paths.stdout));
    assert!(registry.is_session_owned_artifact_path("session", &task.paths.stderr));
    assert!(registry.is_session_owned_artifact_path("session", &task.paths.exit));
    assert!(!registry.is_session_owned_artifact_path("different-session", &task.paths.stdout));
    assert!(!registry.is_session_owned_artifact_path("session", &task.paths.json));

    let unregistered = task.paths.dir.join("unregistered-output");
    fs::write(&unregistered, "not a task artifact\n").unwrap();
    assert!(!registry.is_session_owned_artifact_path("session", &unregistered));
}

/// A finished task saved in a folder of its own, with its output there.
fn insert_finished_folder_task(
    registry: &BgTaskRegistry,
    storage: &Path,
    task_id: &str,
    owner: Option<crate::bash_background::TaskIdentity>,
) -> TaskPaths {
    let resolved = create_task_layout(storage, "session", task_id).unwrap();
    let mut metadata = PersistedTask::starting(
        task_id.to_string(),
        "session".to_string(),
        "printf output".to_string(),
        storage.to_path_buf(),
        Some(storage.to_path_buf()),
        None,
        true,
        false,
    );
    metadata.launching_identity = owner;
    metadata.mark_terminal(BgTaskStatus::Completed, Some(0), None);
    write_task_at(&resolved, &metadata).unwrap();
    fs::write(&resolved.paths.stdout, "folder output\n").unwrap();
    registry
        .insert_rehydrated_task(metadata, resolved.paths.clone(), true)
        .unwrap();
    resolved.paths
}

/// How many task records `lookup` compared with its path.
fn records_compared<T>(lookup: impl FnOnce() -> T) -> (T, usize) {
    task_records::OUTPUT_OWNERS_COMPARED.with(|count| count.set(0));
    let result = lookup();
    (
        result,
        task_records::OUTPUT_OWNERS_COMPARED.with(std::cell::Cell::get),
    )
}

#[test]
fn output_lookup_compares_only_the_task_its_path_names() {
    let registry = BgTaskRegistry::default();
    let dir = tempfile::tempdir().unwrap();
    let flat: Vec<_> = (0..30)
        .map(|index| {
            let output = format!("flat output {index}\n");
            let (_, task) =
                insert_terminal_piped_task(&registry, &dir, "true", &output, "", false);
            (task.paths.stdout.clone(), output)
        })
        .collect();
    let id = "bash-1111111111111111";
    let folder = insert_finished_folder_task(&registry, dir.path(), id, None);
    let owned = |session: &str, path: &Path| {
        records_compared(|| registry.is_session_owned_artifact_path(session, path))
    };
    let read = |session: &str, path: &Path| {
        records_compared(|| registry.read_artifact_path(session, path))
    };

    let ordinary = dir.path().join("source.rs");
    fs::write(&ordinary, "fn main() {}\n").unwrap();
    assert_eq!(owned("session", &ordinary), (false, 0));
    assert_eq!(read("session", &ordinary), (None, 0));

    for (path, output) in flat
        .iter()
        .chain([&(folder.stdout.clone(), "folder output\n".to_string())])
    {
        assert_eq!(owned("session", path), (true, 1));
        assert_eq!(
            read("session", path),
            (Some(Ok(output.clone().into_bytes())), 1)
        );
        assert_eq!(owned("other", path), (false, 1));
        assert_eq!(read("other", path), (None, 1));
    }

    // A registered id in the path is not enough: the whole path must match.
    let beside = folder.io_dir.join("unregistered");
    let copied_name = dir.path().join(flat[0].0.file_name().unwrap());
    let copied_folder = dir.path().join("elsewhere").join(id).join("io");
    fs::create_dir_all(&copied_folder).unwrap();
    for path in [beside, copied_name, copied_folder.join("stdout")] {
        fs::write(&path, "not this task's output\n").unwrap();
        assert_eq!(owned("session", &path), (false, 1), "{}", path.display());
        assert_eq!(read("session", &path), (None, 1), "{}", path.display());
    }
}

#[test]
fn output_lookup_keeps_the_launching_identity_and_link_checks() {
    use crate::bash_background::{task_identity_scope, TaskIdentity};
    let registry = BgTaskRegistry::default();
    let dir = tempfile::tempdir().unwrap();
    let owner = TaskIdentity {
        principal: None,
        harness: "opencode".into(),
        session: "session".into(),
    };
    let other = TaskIdentity {
        harness: "pi".into(),
        ..owner.clone()
    };
    let paths = insert_finished_folder_task(
        &registry,
        dir.path(),
        "bash-1111111111111111",
        Some(owner.clone()),
    );
    let read = |identity: &TaskIdentity| {
        let _scope = task_identity_scope(Some(identity.clone()));
        registry.read_artifact_path("session", &paths.stdout)
    };
    assert_eq!(read(&owner), Some(Ok(b"folder output\n".to_vec())));
    assert_eq!(read(&other), Some(Err("task_not_found".to_string())));

    fs::hard_link(&paths.stdout, dir.path().join("second-name")).unwrap();
    let refused = read(&owner).unwrap().unwrap_err();
    assert!(refused.starts_with("artifact_refused: "), "{refused}");
}

/// Reading an open artifact goes on with the checked file when another one takes
/// its path.
#[cfg(unix)]
#[test]
fn open_artifact_keeps_the_checked_file_after_a_replacement() {
    use std::io::Read as _;
    let registry = BgTaskRegistry::default();
    let dir = tempfile::tempdir().unwrap();
    let (_, task) = insert_terminal_piped_task(&registry, &dir, "true", "first\n", "", false);
    let open = |session: &str| registry.open_artifact_path(session, &task.paths.stdout);

    let mut file = open("session").unwrap().unwrap();
    let replacement = dir.path().join("replacement");
    fs::write(&replacement, "second\n").unwrap();
    fs::rename(&replacement, &task.paths.stdout).unwrap();
    let mut output = String::new();
    file.read_to_string(&mut output).unwrap();
    assert_eq!(output, "first\n");
    assert!(open("other").is_none());
}

/// A task whose output folder was a link when it was registered owns the files
/// where the link led, so their path does not name the task.
#[cfg(unix)]
#[test]
fn output_lookup_finds_a_captured_folder_that_does_not_name_its_task() {
    let registry = BgTaskRegistry::default();
    let dir = tempfile::tempdir().unwrap();
    let id = "bash-1111111111111111";
    let paths = insert_finished_folder_task(&registry, dir.path(), id, None);
    let metadata = read_task(&paths.json).unwrap();
    registry.inner.tasks.lock().unwrap().remove(id);
    let captured = dir.path().join("captured");
    fs::rename(&paths.io_dir, &captured).unwrap();
    std::os::unix::fs::symlink(&captured, &paths.io_dir).unwrap();
    let output = captured.join("stdout");
    let owned = |session: &str| {
        records_compared(|| registry.is_session_owned_artifact_path(session, &output))
    };

    assert_eq!(owned("session"), (false, 0));
    registry
        .insert_rehydrated_task(metadata, paths, true)
        .unwrap();
    assert_eq!(owned("session"), (true, 1));
    assert_eq!(owned("other"), (false, 1));
    registry.inner.tasks.lock().unwrap().remove(id);
    assert_eq!(owned("session"), (false, 0));
}

#[cfg(unix)]
#[test]
fn artifact_directory_symlink_does_not_create_a_prefix_exception() {
    let registry = BgTaskRegistry::default();
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("project");
    fs::create_dir_all(&project).unwrap();
    let (_task_id, task) =
        insert_terminal_piped_task(&registry, &dir, "printf output", "stdout\n", "", true);
    let link = project.join("task-artifacts");
    std::os::unix::fs::symlink(&task.paths.dir, &link).unwrap();
    let unregistered = task.paths.dir.join("unregistered-output");
    fs::write(&unregistered, "not registered\n").unwrap();

    assert!(!registry.is_session_owned_artifact_path("session", &link));
    assert!(!registry.is_session_owned_artifact_path("session", &link.join("unregistered-output")));
    assert!(registry.is_session_owned_artifact_path(
        "session",
        &link.join(task.paths.stdout.file_name().unwrap())
    ));

    let outside = dir.path().join("outside-secret");
    fs::write(&outside, "must stay private\n").unwrap();
    fs::remove_file(&task.paths.stdout).unwrap();
    std::os::unix::fs::symlink(&outside, &task.paths.stdout).unwrap();
    assert!(!registry.is_session_owned_artifact_path("session", &task.paths.stdout));
}

#[test]
fn restart_artifact_ownership_recovers_only_registered_session_files() {
    let dir = tempfile::tempdir().unwrap();
    let task_id = "bash-1111111111111111";
    let resolved =
        super::super::persistence::create_task_layout(dir.path(), "session", task_id).unwrap();
    let mut metadata = PersistedTask::starting(
        task_id.to_string(),
        "session".to_string(),
        "printf output".to_string(),
        dir.path().to_path_buf(),
        Some(dir.path().to_path_buf()),
        None,
        true,
        false,
    );
    metadata.mark_terminal(BgTaskStatus::Completed, Some(0), None);
    super::super::persistence::write_task_at(&resolved, &metadata).unwrap();
    fs::write(&resolved.paths.stdout, "retained output\n").unwrap();
    fs::write(&resolved.paths.stderr, "retained error\n").unwrap();
    fs::write(&resolved.paths.exit, "0\n").unwrap();
    let unregistered = resolved.paths.stdout.parent().unwrap().join("unregistered");
    fs::write(&unregistered, "private\n").unwrap();
    let registry = BgTaskRegistry::default();
    registry
        .insert_rehydrated_task(metadata, resolved.paths.clone(), true)
        .unwrap();
    drop(registry);

    let restarted = BgTaskRegistry::default();
    assert!(restarted.task(task_id).is_none());
    assert!(!restarted.is_session_owned_artifact_path("other-session", &resolved.paths.stdout));
    assert!(restarted.is_session_owned_artifact_path("session", &resolved.paths.stdout));
    assert!(restarted.is_session_owned_artifact_path("session", &resolved.paths.stderr));
    assert!(restarted.is_session_owned_artifact_path("session", &resolved.paths.exit));
    assert!(!restarted.is_session_owned_artifact_path("session", &resolved.paths.json));
    assert!(!restarted.is_session_owned_artifact_path("session", &resolved.paths.dir));
    assert!(!restarted.is_session_owned_artifact_path("session", &unregistered));
    assert!(restarted.task(task_id).is_none());
    super::super::persistence::work_counts::reset();
    assert!(restarted.is_session_owned_artifact_path("session", &resolved.paths.stdout));
    assert_eq!(super::super::persistence::work_counts::get().parses, 0);
}

#[test]
fn recovery_footer_uses_read_when_artifact_has_persisted_task_record() {
    let registry = BgTaskRegistry::default();
    let dir = tempfile::tempdir().unwrap();
    let task_id = "bash-1111111111111111";
    let paths = task_paths(dir.path(), "session", task_id).unwrap();
    fs::create_dir_all(&paths.dir).unwrap();
    fs::write(
        &paths.stdout,
        format!("{}tail\n", "output-line\n".repeat(2_000)),
    )
    .unwrap();
    fs::write(&paths.stderr, "").unwrap();
    let mut metadata = PersistedTask::starting(
        task_id.to_string(),
        "session".to_string(),
        "printf output".to_string(),
        dir.path().to_path_buf(),
        Some(dir.path().to_path_buf()),
        Some(30_000),
        true,
        true,
    );
    metadata.mark_terminal(BgTaskStatus::Completed, Some(0), None);
    write_task(&paths.json, &metadata).unwrap();

    let cache = registry
        .render_terminal_output_from_paths(&metadata, &paths)
        .expect("terminal render");

    assert!(!cache.output_preview.contains("use bash_status("));
    assert!(cache.output_preview.contains("full output: read "));
}

#[cfg(unix)]
#[test]
fn multiline_pipeline_stdout_persists_all_lines_after_terminal_status() {
    let cases = [
            (
                "long-first",
                "sleep 0.5; printf 'one\\n' | cat\nprintf 'two\\n' | grep -c two\nprintf 'three\\n' | cat",
                vec!["one", "1", "three"],
            ),
            (
                "short-first",
                "printf 'one\\n' | cat\nsleep 0.2; printf 'two\\n' | grep -c two\nprintf 'three\\n' | cat",
                vec!["one", "1", "three"],
            ),
            (
                "failing-middle",
                "sleep 0.2; printf 'one\\n' | cat\nfalse; printf 'after-false\\n' | cat\nprintf 'three\\n' | cat",
                vec!["one", "after-false", "three"],
            ),
        ];

    for (name, command, expected_lines) in cases {
        let registry = BgTaskRegistry::new(Arc::new(Mutex::new(None)));
        let dir = tempfile::tempdir().unwrap();
        let session_id = format!("session-{name}");
        let task_id = registry
            .spawn(
                SpawnPlan::Unsandboxed,
                command,
                session_id.clone(),
                dir.path().to_path_buf(),
                HashMap::new(),
                crate::bash_background::HardKill::After(Duration::from_secs(30)),
                None,
                dir.path().to_path_buf(),
                10,
                true,
                true,
                Some(dir.path().to_path_buf()),
            )
            .unwrap();

        let snapshot =
            wait_for_terminal_snapshot(&registry, &task_id, &session_id, dir.path(), dir.path());
        assert_eq!(
            snapshot.info.status,
            BgTaskStatus::Completed,
            "{name}: task should complete; snapshot={snapshot:?}"
        );
        assert_eq!(
            snapshot.exit_code,
            Some(0),
            "{name}: script should use the final command's exit code"
        );

        let stdout = String::from_utf8(
            registry
                .read_artifact(&task_id, &session_id, TaskArtifact::Stdout)
                .expect("read validated stdout artifact"),
        )
        .expect("stdout is UTF-8");
        let lines: Vec<&str> = stdout.lines().collect();
        assert_eq!(
            lines, expected_lines,
            "{name}: raw stdout artifact must include every newline-separated command's output"
        );
    }
}

#[test]
fn recognizes_all_recovery_marker_forms() {
    assert!(is_recovery_marker(
        "[truncated output; full output: read \"/tmp/out\"]"
    ));
    assert!(is_recovery_marker(
        "[omitted output; see remaining: tail -n +42 \"/tmp/out\"]"
    ));
    assert!(is_recovery_marker(
        "[truncated output; full output unavailable]"
    ));
    assert!(is_recovery_marker(
        r#"[truncated 123 bytes from saved output prefix; retained output: read "/tmp/out"]"#
    ));
}

/// An uncompressed reply shows every line, and its completion notice only the
/// end. The notice must point to the saved output, not call it unavailable.
#[test]
fn uncompressed_task_notice_says_where_its_full_output_is() {
    let dir = tempfile::tempdir().unwrap();
    let frames = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&frames);
    let sender: aft_base::progress_sender::ProgressSender = Arc::new(Box::new(move |frame| {
        captured.lock().unwrap().push(frame);
    }));
    let registry = BgTaskRegistry::new(Arc::new(Mutex::new(Some(sender))));
    registry.record_live_delivery_session("session");
    let mut stdout = String::new();
    for line in 0..120 {
        stdout.push_str(&format!("test module::case_{line:03} ... ok\n"));
    }
    stdout.push_str("\ntest result: ok. 120 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.10s\n");
    let (task_id, task) =
        insert_terminal_piped_task(&registry, &dir, "cargo test", &stdout, "", false);
    let status = registry
        .status(&task_id, "session", None, Some(dir.path()), 1 << 20)
        .unwrap();
    assert!(status.output_preview.contains("case_060"));
    assert!(!status.output_truncated, "{}", status.output_preview);
    registry.post_terminal_transition(&task, true).unwrap();
    let frames = frames.lock().unwrap();
    let completion = frames
        .iter()
        .find_map(|frame| match frame {
            PushFrame::BashCompleted(frame) => Some(frame),
            _ => None,
        })
        .expect("completion frame");
    let preview = &completion.output_preview;
    assert!(!preview.contains("case_060"), "{preview}");
    assert!(!preview.contains("full output unavailable"), "{preview}");
    let marker = preview
        .lines()
        .find(|line| is_recovery_marker(line))
        .unwrap_or_else(|| panic!("no recovery line: {preview}"));
    assert!(
        marker.starts_with("[truncated output; ")
            && (marker.contains(&task.paths.stdout.display().to_string())
                || marker.contains(&format!("bash_status({{taskId: \"{task_id}\""))),
        "{marker}"
    );
}

#[test]
fn recovery_marker_pages_stdout_when_artifacts_are_unreadable() {
    let recovery = unreadable_recovery(false, 0);
    let marker = recovery_marker(&recovery).expect("preview truncation must emit marker");
    assert_eq!(
        marker,
        r#"[truncated output; use bash_status({taskId: "bash-test", outputOffset: 0})]"#
    );
    assert!(is_recovery_marker(&marker));
}

#[test]
fn recovery_marker_pages_both_streams_as_retained_when_prefix_is_lost() {
    for (harness, expected) in [
        ("opencode", r#"bash_status({taskId: "bash-test", outputOffset: 0, stderrOffset: 0})"#),
        ("pi", r#"bash_status({task_id: "bash-test", output_offset: 0, stderr_offset: 0})"#),
        ("runner", r#"bash_status({taskId: "bash-test", outputOffset: 0, stderrOffset: 0})"#),
    ] {
        let mut recovery = unreadable_recovery(true, 4096);
        recovery.artifact_access.hint_names = BashHintNames::for_harness_label(harness);
        let marker = recovery_marker(&recovery).expect("disk truncation must emit marker");
        assert_eq!(marker, format!("[truncated output, truncated 4096 bytes from saved output prefix; retained output: use {expected}]"));
        assert!(is_recovery_marker(&marker));
    }
}

fn unreadable_recovery(include_stderr_path: bool, prefix_bytes: u64) -> RecoveryContext {
    RecoveryContext {
        final_lines: Vec::new(),
        dropped_by_class: BTreeMap::new(),
        had_inner_drop: false,
        offset_hint_eligible: false,
        offset_start_line: None,
        byte_truncated: true,
        disk_truncation: DiskTruncation {
            stdout_prefix_bytes: prefix_bytes,
            ..DiskTruncation::default()
        },
        output_path: None,
        stderr_path: None,
        include_stderr_path,
        artifact_access: ArtifactRecoveryAccess {
            task_id: "bash-test".to_string(),
            readable: false,
            hint_names: BashHintNames::CATALOG,
        },
        failed_exit: false,
    }
}

#[test]
fn recovery_marker_reports_disk_prefix_truncation_as_retained_output() {
    let recovery = RecoveryContext {
        final_lines: Vec::new(),
        dropped_by_class: BTreeMap::new(),
        had_inner_drop: false,
        offset_hint_eligible: false,
        offset_start_line: None,
        byte_truncated: false,
        disk_truncation: DiskTruncation {
            stdout_prefix_bytes: 4096,
            ..DiskTruncation::default()
        },
        output_path: Some("/tmp/stdout".to_string()),
        stderr_path: None,
        include_stderr_path: false,
        artifact_access: ArtifactRecoveryAccess {
            task_id: "bash-test".to_string(),
            readable: true,
            hint_names: BashHintNames::CATALOG,
        },
        failed_exit: false,
    };

    let marker = recovery_marker(&recovery).expect("disk truncation must emit marker");

    assert!(marker.contains("truncated 4096 bytes from saved output prefix"));
    assert!(marker.contains(r#"retained output: read "/tmp/stdout""#));
    assert!(!marker.contains("full output: read"));
}

#[test]
fn bash_conflict_hint_is_decided_before_compression() {
    let registry = BgTaskRegistry::default();
    let dir = tempfile::tempdir().unwrap();
    let stdout = format!("Auto-merging story.txt\nCONFLICT (content): Merge conflict in story.txt\n{}", "other stdout\n".repeat(30));
    let stderr = format!("error: could not apply ecdfc5d... main edit\n{}", "other stderr\n".repeat(30));
    let (task_id, task) = insert_terminal_piped_task(&registry, &dir, "git rebase side", &stdout, &stderr, true);
    task.lock_state().unwrap().metadata.exit_code = Some(1);
    registry.set_compressor_with_exit_code(|_, _, _| CompressionResult::new("shortened"));
    let snapshot = registry.observed_status(&task_id, "session", 16_384).unwrap();
    assert!(snapshot.output_preview.contains("shortened"));
    assert!(!snapshot.output_preview.contains("CONFLICT ("));
    assert!(!snapshot.output_preview.contains("error: could not apply"));
    assert!(!registry.take_git_conflict_hint(&task_id, "another-session"));
    assert!(registry.take_git_conflict_hint(&task_id, "session"));
    assert!(!registry.take_git_conflict_hint(&task_id, "session"));
}

#[test]
fn terminal_status_polls_use_cached_render_once_and_off_lock() {
    let registry = BgTaskRegistry::default();
    let dir = tempfile::tempdir().unwrap();
    let (_task_id, task) = insert_terminal_piped_task(
        &registry,
        &dir,
        "custom-tool --verbose",
        &"stdout line\n".repeat(200_000),
        "",
        true,
    );
    let calls = Arc::new(AtomicUsize::new(0));
    let saw_unlocked_state = Arc::new(AtomicBool::new(false));
    let task_holder = Arc::new(Mutex::new(Some(Arc::clone(&task))));
    let calls_for_closure = Arc::clone(&calls);
    let unlocked_for_closure = Arc::clone(&saw_unlocked_state);
    let task_for_closure = Arc::clone(&task_holder);
    registry.set_compressor_with_exit_code(move |_command, output, _exit_code| {
        calls_for_closure.fetch_add(1, Ordering::SeqCst);
        if let Some(task) = task_for_closure.lock().unwrap().as_ref() {
            if task.state.try_lock().is_ok() {
                unlocked_for_closure.store(true, Ordering::SeqCst);
            }
        }
        CompressionResult::new(format!("compressed {} bytes", output.len()))
    });

    let first = registry
        .status(
            &task.task_id,
            "session",
            None,
            Some(dir.path()),
            RUNNING_OUTPUT_PREVIEW_BYTES,
        )
        .unwrap();
    let second = registry
        .status(
            &task.task_id,
            "session",
            None,
            Some(dir.path()),
            RUNNING_OUTPUT_PREVIEW_BYTES,
        )
        .unwrap();
    let listed = registry.list(RUNNING_OUTPUT_PREVIEW_BYTES);

    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "terminal render must be cached"
    );
    assert!(
        saw_unlocked_state.load(Ordering::SeqCst),
        "compressor must run after releasing the task state lock"
    );
    assert!(first.output_preview.starts_with("compressed "));
    assert_eq!(second.output_preview, first.output_preview);
    assert_eq!(listed[0].output_preview, first.output_preview);
}

#[test]
fn completion_preview_success_keeps_tail_only() {
    // Exit-aware completion previews: a SUCCESSFUL task's reminder keeps a
    // short tail only — head context is noise when the command worked
    // (regression: the uniform 4 KiB head+tail cap flooded reminders with
    // ~1K tokens of build noise per completed task).
    let registry = BgTaskRegistry::default();
    let dir = tempfile::tempdir().unwrap();
    let output = format!("HEAD-SIGNAL\n{}TAIL-SIGNAL\n", "middle\n".repeat(2_000));
    let (_task_id, task) =
        insert_terminal_piped_task(&registry, &dir, "cat big.log", &output, "", false);

    registry.post_terminal_transition(&task, true).unwrap();
    let completions = registry.drain_completions_for_session(Some("session"));
    assert_eq!(completions.len(), 1);
    let preview = &completions[0].output_preview;
    assert!(preview.contains("TAIL-SIGNAL"), "preview was {preview:?}");
    assert!(!preview.contains("HEAD-SIGNAL"), "preview was {preview:?}");
    assert!(completions[0].output_truncated);
}

#[test]
fn completion_preview_failure_keeps_head_and_tail() {
    // A FAILED task keeps a small head (first error / command banner) plus
    // a larger tail (tracebacks and summaries land at the end).
    let registry = BgTaskRegistry::default();
    let dir = tempfile::tempdir().unwrap();
    let output = format!("HEAD-SIGNAL\n{}TAIL-SIGNAL\n", "middle\n".repeat(2_000));
    let task_id = random_slug();
    let paths = task_paths(dir.path(), "session", &task_id).unwrap();
    fs::create_dir_all(&paths.dir).unwrap();
    fs::write(&paths.stdout, &output).unwrap();
    fs::write(&paths.stderr, "").unwrap();
    let mut metadata = PersistedTask::starting(
        task_id.clone(),
        "session".to_string(),
        "cat big.log".to_string(),
        dir.path().to_path_buf(),
        Some(dir.path().to_path_buf()),
        Some(30_000),
        true,
        false,
    );
    metadata.mark_terminal(BgTaskStatus::Failed, Some(1), None);
    write_task(&paths.json, &metadata).unwrap();
    registry
        .insert_rehydrated_task(metadata, paths, true)
        .expect("insert terminal task");
    let task = registry.task_for_session(&task_id, "session").unwrap();

    // Exercise head/tail sizing rather than restart withholding. The
    // simulated command has a known environment with no secret variables.
    *task.completion_secrets.lock().unwrap() = Some(Default::default());
    registry.post_terminal_transition(&task, true).unwrap();
    let completions = registry.drain_completions_for_session(Some("session"));
    assert_eq!(completions.len(), 1);
    let preview = &completions[0].output_preview;
    assert!(preview.contains("HEAD-SIGNAL"), "preview was {preview:?}");
    assert!(preview.contains("TAIL-SIGNAL"), "preview was {preview:?}");
}

#[test]
fn unknown_bash_result_masks_secrets_and_reuses_shell_preview_cap() {
    let dir = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    let secret = "opaque-deploy-credential";
    let output = format!(
        "first line {secret}\n{}\nlast line\n",
        "middle line\n".repeat(10_000)
    );
    let (id, task) =
        insert_terminal_piped_task(&registry, &dir, "printf output", &output, "", false);
    *task.completion_secrets.lock().unwrap() =
        Some(crate::log_redact::SecretValues::from_environment([(
            std::ffi::OsStr::new("DEPLOY_TOKEN"),
            std::ffi::OsStr::new(secret),
        )]));
    let frame = registry.unknown_bash_result_for_task(&id, "session");
    let body: serde_json::Value = serde_json::from_slice(&frame.body).unwrap();
    let text = body["content"][0]["text"].as_str().unwrap();
    assert!(!text.contains(secret), "{text}");
    assert!(
        text.contains(crate::log_redact::SECRET_PLACEHOLDER),
        "{text}"
    );
    assert!(text.contains("first line"), "{text}");
    assert!(text.contains("last line"), "{text}");
    assert!(text.len() > super::super::output::COMPLETION_FAILURE_PREVIEW_BYTES);
    assert!(text.len() < output.len());
}

#[test]
fn unknown_bash_result_withholds_output_when_restart_secrets_are_unavailable() {
    let dir = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    let (id, task) = insert_terminal_piped_task(
        &registry,
        &dir,
        "printf output",
        "opaque-deploy-credential\nghp_XXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXX\n",
        "",
        false,
    );
    *task.completion_secrets.lock().unwrap() = None;
    let reply = || {
        let frame = registry.unknown_bash_result_for_task(&id, "session");
        let body: serde_json::Value = serde_json::from_slice(&frame.body).unwrap();
        body["content"][0]["text"].as_str().unwrap().to_owned()
    };
    let known_values_only = reply();
    assert!(known_values_only.contains("opaque-deploy-credential"));
    assert!(known_values_only.contains(crate::log_redact::SECRET_PLACEHOLDER));
    assert!(!known_values_only.contains("ghp_"));
    task.lock_state().unwrap().metadata.completion_has_secret_placeholders = Some(true);
    let text = reply();
    assert!(
        text.contains(super::completion_preview::RESTART_PREVIEW_WITHHELD),
        "{text}"
    );
    assert!(!text.contains("opaque-deploy-credential"), "{text}");
    assert!(text.ends_with("Check this task with bash_status before running the command again."));
}

#[test]
fn structured_gh_json_survives_intact_and_ignores_stderr() {
    let registry = BgTaskRegistry::default();
    let dir = tempfile::tempdir().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_for_closure = Arc::clone(&calls);
    registry.set_compressor_with_exit_code(move |_command, output, _exit_code| {
        calls_for_closure.fetch_add(1, Ordering::SeqCst);
        CompressionResult::new(output)
    });
    let (task_id, _task) = insert_terminal_piped_task(
        &registry,
        &dir,
        "gh pr view 123 --json body",
        "{\"body\":\"hello\"}",
        "warning: stderr must not join json",
        true,
    );

    let snapshot = registry
        .status(
            &task_id,
            "session",
            None,
            Some(dir.path()),
            RUNNING_OUTPUT_PREVIEW_BYTES,
        )
        .unwrap();

    assert_eq!(snapshot.output_preview, "{\"body\":\"hello\"}");
    assert!(!snapshot.output_preview.contains("warning"));
    assert!(!snapshot.output_truncated);
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "structured JSON bypasses compression"
    );
}

#[test]
fn registry_emits_single_recovery_marker_for_class_drops() {
    let registry = BgTaskRegistry::default();
    let dir = tempfile::tempdir().unwrap();
    registry.set_compressor_with_exit_code(move |_command, _output, _exit_code| {
        let mut dropped = BTreeMap::new();
        dropped.insert(DropClass::Error, 18);
        dropped.insert(DropClass::Warning, 6);
        CompressionResult::with_class_drops("kept diagnostic", dropped)
    });
    let (task_id, task) =
        insert_terminal_piped_task(&registry, &dir, "custom-tool", "raw", "", true);

    let snapshot = registry
        .status(
            &task_id,
            "session",
            None,
            Some(dir.path()),
            RUNNING_OUTPUT_PREVIEW_BYTES,
        )
        .unwrap();

    assert_eq!(snapshot.output_preview.matches("full output:").count(), 1);
    assert!(snapshot.output_preview.contains("+18 more errors"));
    assert!(snapshot.output_preview.contains("+6 more warnings"));
    assert!(snapshot
        .output_preview
        .contains(&format!("read \"{}\"", task.paths.stdout.display())));
    assert!(!snapshot.output_preview.contains("tail -n +"));
    assert!(snapshot.output_truncated);
}

#[test]
fn registry_marker_reports_semantic_and_byte_drops_once() {
    let registry = BgTaskRegistry::default();
    let dir = tempfile::tempdir().unwrap();
    registry.set_compressor_with_exit_code(move |_command, _output, _exit_code| {
        let mut dropped = BTreeMap::new();
        dropped.insert(DropClass::Error, 1);
        CompressionResult::with_class_drops(
            format!("HEAD-SIGNAL\n{}TAIL-SIGNAL", "middle\n".repeat(8_000)),
            dropped,
        )
    });
    let (task_id, _task) =
        insert_terminal_piped_task(&registry, &dir, "custom-tool", "raw", "", true);

    let snapshot = registry
        .status(
            &task_id,
            "session",
            None,
            Some(dir.path()),
            RUNNING_OUTPUT_PREVIEW_BYTES,
        )
        .unwrap();

    assert_eq!(snapshot.output_preview.matches("full output:").count(), 1);
    assert!(snapshot.output_preview.contains("+1 more error"));
    assert!(snapshot.output_preview.contains("truncated output"));
    assert!(snapshot.output_preview.contains("HEAD-SIGNAL"));
    assert!(snapshot.output_preview.contains("TAIL-SIGNAL"));
    assert!(!snapshot.output_preview.contains("...<truncated"));
    assert!(snapshot.output_truncated);
}

#[test]
fn cargo_stderr_class_drops_name_both_capture_paths() {
    let registry = BgTaskRegistry::default();
    let dir = tempfile::tempdir().unwrap();
    let filter_registry = crate::compress::toml_filter::FilterRegistry::default();
    registry.set_compressor_with_exit_code(move |command, output, exit_code| {
        crate::compress::compress_with_registry_exit_code(
            command,
            &output,
            exit_code,
            &filter_registry,
        )
    });
    let stderr = (0..22)
        .map(|index| {
            format!(
                "error: cargo failure {index}\n  --> src/lib.rs:{}:1\n   |\n{} | boom\n",
                index + 1,
                index + 1
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let (task_id, task) = insert_terminal_piped_task(
        &registry,
        &dir,
        "cargo check",
        "Finished dev [unoptimized] target(s) in 0.01s\n",
        &stderr,
        true,
    );

    let snapshot = registry
        .status(
            &task_id,
            "session",
            None,
            Some(dir.path()),
            RUNNING_OUTPUT_PREVIEW_BYTES,
        )
        .unwrap();

    assert!(snapshot.output_preview.contains("+2 more errors"));
    assert!(snapshot
        .output_preview
        .contains(&format!("read \"{}\"", task.paths.stdout.display())));
    assert!(snapshot
        .output_preview
        .contains(&format!("read \"{}\"", task.paths.stderr.display())));
    assert!(!snapshot.output_preview.contains("tail -n +"));
}

// Use the disk-backed terminal path, not a proxy for the reply's byte cap.
// stdout is followed by stderr, just as in a real pipes-mode bash task.
fn cargo_verdict_agent_text(
    command: &str,
    stdout: &str,
    stderr: &str,
    exit: i32,
) -> (String, String) {
    let dir = tempfile::tempdir().unwrap();
    cargo_verdict_agent_text_in(&dir, command, stdout, stderr, exit)
}

fn cargo_verdict_agent_text_in(
    dir: &tempfile::TempDir,
    command: &str,
    stdout: &str,
    stderr: &str,
    exit: i32,
) -> (String, String) {
    let frames = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&frames);
    let sender: aft_base::progress_sender::ProgressSender = Arc::new(Box::new(move |frame| {
        captured.lock().unwrap().push(frame);
    }));
    let registry = BgTaskRegistry::new(Arc::new(Mutex::new(Some(sender))));
    registry.record_live_delivery_session("session");
    let filters = crate::compress::toml_filter::FilterRegistry::default();
    registry.set_compressor_with_exit_code(move |command, output, exit_code| {
        let result = crate::compress::compress_with_registry_exit_code(
            command, &output, exit_code, &filters,
        );
        assert!(
            result.text.len() > FINAL_OUTPUT_CAP_BYTES,
            "fixture must reach the reply byte cap after compression"
        );
        result
    });
    let (task_id, task) =
        insert_terminal_piped_task(&registry, dir, command, stdout, stderr, true);
    {
        let mut state = task.lock_state().unwrap();
        state.metadata.exit_code = Some(i64::from(exit));
        state.metadata.status = if exit == 0 {
            BgTaskStatus::Completed
        } else {
            BgTaskStatus::Failed
        };
        state.terminal_output_cache = None;
    }
    let snapshot = registry
        .status(
            &task_id,
            "session",
            None,
            Some(dir.path()),
            RUNNING_OUTPUT_PREVIEW_BYTES,
        )
        .unwrap();
    registry.post_terminal_transition(&task, true).unwrap();
    let frames = frames.lock().unwrap();
    let completion = frames
        .iter()
        .find_map(|frame| match frame {
            PushFrame::BashCompleted(frame) => Some(frame),
            _ => None,
        })
        .expect("actual bash completion frame");
    assert!(snapshot.output_truncated);
    assert!(completion.output_truncated);
    for (text, cap, hint_is_overhead) in [
        (&snapshot.output_preview, FINAL_OUTPUT_CAP_BYTES, false),
        (
            &completion.output_preview,
            completion_preview_threshold(exit == 0),
            true,
        ),
    ] {
        let body = text.rsplit_once("\nshown ").unwrap().0;
        assert!(
            preview_body_bytes(body, hint_is_overhead) <= cap,
            "ordinary verdict fits its real byte cap"
        );
    }
    let normalize = |text: String| {
        text.replace(&task.paths.stdout.display().to_string(), "<stdout>")
            .replace(&task.paths.stderr.display().to_string(), "<stderr>")
    };
    (
        normalize(snapshot.output_preview),
        normalize(completion.output_preview.clone()),
    )
}

fn preview_body_bytes(body: &str, hint_is_overhead: bool) -> usize {
    if hint_is_overhead {
        body.lines()
            .filter(|line| !is_recovery_marker(line))
            .map(|line| line.len() + 1)
            .sum::<usize>()
            .saturating_sub(1)
    } else {
        body.len()
    }
}

fn gate_tail_agent_text(command: &str, stdout: &str, stderr: &str) -> (String, String) {
    gate_tail_agent_text_with_secrets(command, stdout, stderr, Default::default())
}

/// Returns the bash_status preview and the pushed completion preview for a
/// terminal task whose live child environment carried `secrets`.
fn gate_tail_agent_text_with_secrets(
    command: &str,
    stdout: &str,
    stderr: &str,
    secrets: crate::log_redact::SecretValues,
) -> (String, String) {
    let dir = tempfile::tempdir().unwrap();
    gate_tail_agent_text_in(&dir, command, stdout, stderr, secrets)
}

fn gate_tail_agent_text_in(
    dir: &tempfile::TempDir,
    command: &str,
    stdout: &str,
    stderr: &str,
    secrets: crate::log_redact::SecretValues,
) -> (String, String) {
    let frames = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&frames);
    let sender: aft_base::progress_sender::ProgressSender = Arc::new(Box::new(move |frame| {
        captured.lock().unwrap().push(frame);
    }));
    let registry = BgTaskRegistry::new(Arc::new(Mutex::new(Some(sender))));
    registry.record_live_delivery_session("session");
    let filters = crate::compress::toml_filter::build_registry(
        crate::compress::builtin_filters::ALL,
        None,
        None,
    );
    registry.set_compressor_with_exit_code(move |command, output, exit_code| {
        crate::compress::compress_with_registry_exit_code(command, &output, exit_code, &filters)
    });
    let (task_id, task) = insert_terminal_piped_task(&registry, dir, command, stdout, stderr, true);
    *task.completion_secrets.lock().unwrap() = Some(secrets);
    let snapshot = registry
        .status(
            &task_id,
            "session",
            None,
            Some(dir.path()),
            RUNNING_OUTPUT_PREVIEW_BYTES,
        )
        .unwrap();
    registry.post_terminal_transition(&task, true).unwrap();
    let frames = frames.lock().unwrap();
    let completion = frames
        .iter()
        .find_map(|frame| match frame {
            PushFrame::BashCompleted(frame) => Some(frame.output_preview.clone()),
            _ => None,
        })
        .expect("actual bash completion frame");
    (snapshot.output_preview, completion)
}

/// Models command.sh in-process: a Cargo-shaped gate whose stdout ends
/// with its verdict while stderr ends with Cargo's "Finished" line.
fn gate_tail_fixture_streams() -> (String, String) {
    let mut stdout = String::new();
    let mut stderr = String::new();
    for phase in 1..=2 {
        stdout.push_str(&format!(
            "==> cargo test --locked --workspace --quiet (phase {phase})\n"
        ));
        for index in 1..=40 {
            stderr.push_str(&format!("   Compiling gate_dep_{phase}_{index} v0.1.0\n"));
        }
        stderr
            .push_str("    Finished `test` profile [unoptimized + debuginfo] target(s) in 1.00s\n");
        stdout.push_str("running 75 tests\n");
        for index in 1..=75 {
            stdout.push_str(&format!("test phase_{phase}::case_{index} ... ok\n"));
        }
        stdout.push_str("test result: ok. 75 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n    ok (1s)\n");
    }
    stdout.push_str("==> cargo nextest run --workspace\n    Starting 80 tests across 1 binary\n");
    for index in 1..=80 {
        stdout.push_str(&format!("        PASS [   0.001s] gate::case_{index}\n"));
    }
    stdout.push_str("     Summary [   0.080s] 80 tests run: 80 passed, 0 skipped\n    ok (1s)\n==> generated files untouched by the build\n    ok (0s)\nGATE PASSED: all phases green\n");
    (stdout, stderr)
}

// Commands covering each compressor tier the gate fixture can reach.
const GATE_TAIL_COMMANDS: [&str; 4] = [
    "scripts/rust-test-gate.sh",
    "cargo test --workspace",
    "cargo nextest run --workspace",
    "cargo test && printf done",
];

#[test]
fn gate_tail_fixture_keeps_verdict_through_extractors_and_caps() {
    // This tests captured-output compression, not shell launching, and
    // Windows need not have a working POSIX bash.
    let (stdout, stderr) = gate_tail_fixture_streams();
    assert_eq!(stdout.lines().count() + stderr.lines().count(), 327);
    assert_eq!(stdout.lines().last(), Some("GATE PASSED: all phases green"));
    assert!(stderr.lines().last().unwrap().contains("Finished"));

    // The bare script is claimed by Cargo's output-shape extractor. The
    // explicit cargo command takes the command tier; nextest and the shell
    // list take generic compression. Padding forces the 16 KiB reply cap
    // on those generic paths in addition to the 600-byte completion cap.
    for command in GATE_TAIL_COMMANDS {
        for padding in [String::new(), cargo_verdict_noise("build context", 2000)] {
            let (foreground, completion) =
                gate_tail_agent_text(command, &(padding + &stdout), &stderr);
            for text in [foreground, completion] {
                assert!(
                    text.contains("GATE PASSED: all phases green"),
                    "script verdict was lost for {command}: {text}"
                );
                assert!(text.contains("Finished `test` profile"), "{text}");
            }
        }
    }
}

#[test]
fn gate_tail_success_keeps_whole_closing_verdicts_after_many_test_results() {
    // Nextest's success-output pass repeats libtest's result for every test.
    let successes: String = (0..219)
        .map(|case| {
            format!(
                "        PASS [   0.001s] fixture::tests smoke_{case}\n  stdout ───\n\n    running 1 test\n\n    thread 'smoke_{case}' panicked at src/lib.rs:{case}:1:\n    expected panic caught by test\n    test smoke_{case} ... ok\n\n    test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 17 filtered out; finished in 0.01s\n\n"
            )
        })
        .collect();
    let stdout = format!(
        "running 1 test\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n\
        {summary}\n{successes}\
         integration executed=220; clock proof passed\n\
         linux-preflight: all fixture-independent lanes passed; full fixtures/doctests/scripts/Postgres remain in CI/Mac gates\n",
        summary = "     Summary [ 164.065s] 219 tests run: 219 passed, 0 skipped",
    );
    // Both artifact paths appear in the recovery hint. Exercise a long root
    // even on runners whose default temporary directory has a short name.
    for dir in [
        tempfile::tempdir().unwrap(),
        tempfile::Builder::new()
            .prefix(&"completion-artifacts-".repeat(6))
            .tempdir()
            .unwrap(),
    ] {
        let (status, completion) = gate_tail_agent_text_in(
            &dir,
            "bash scripts/linux-preflight.sh",
            &stdout,
            "    Finished `test` profile [unoptimized + debuginfo] target(s) in 0.29s\n",
            Default::default(),
        );
        for (name, preview) in [("status", &status), ("completion", &completion)] {
            for line in [
                "     Summary [ 164.065s] 219 tests run: 219 passed, 0 skipped",
                "integration executed=220; clock proof passed",
                "linux-preflight: all fixture-independent lanes passed; full fixtures/doctests/scripts/Postgres remain in CI/Mac gates",
                "cargo test total: 220 passed, 0 failed, 0 ignored across 220 binaries",
                "    Finished `test` profile [unoptimized + debuginfo] target(s) in 0.29s",
            ] {
                assert!(
                    preview.lines().any(|actual| actual == line),
                    "missing whole line {line:?} from {name}:\n{preview}"
                );
            }
        }
        let hint = status.lines().find(|line| is_recovery_marker(line)).unwrap();
        assert!(hint.starts_with("[truncated output; full output: read "));
        assert_eq!(
            completion.lines().filter(|line| is_recovery_marker(line)).collect::<Vec<_>>(),
            [hint],
            "the exact recovery hint belongs in the completion once"
        );
        let body = completion.rsplit_once("\nshown ").unwrap().0;
        assert!(preview_body_bytes(body, true) <= completion_preview_threshold(true), "{body}");
    }
}

#[test]
fn gate_tail_masked_completion_keeps_verdict() {
    // A credential in the output sends the completion through the masked
    // re-render, which must repair stdout's verdict like bash_status does.
    let secret = "opaque-gate-deploy-credential";
    let (stdout, stderr) = gate_tail_fixture_streams();
    let stdout = format!("deploying with {secret}\n{stdout}");
    let stderr = format!("   Uploading {secret}\n{stderr}");
    for command in GATE_TAIL_COMMANDS {
        for padding in [String::new(), cargo_verdict_noise("build context", 2000)] {
            let secrets = crate::log_redact::SecretValues::from_environment([(
                std::ffi::OsStr::new("DEPLOY_TOKEN"),
                std::ffi::OsStr::new(secret),
            )]);
            let (_, completion) =
                gate_tail_agent_text_with_secrets(command, &(padding + &stdout), &stderr, secrets);
            assert!(
                completion.contains("GATE PASSED: all phases green"),
                "masked completion lost the verdict for {command}: {completion}"
            );
            assert!(
                completion.contains("Finished `test` profile"),
                "{completion}"
            );
            assert!(!completion.contains(secret), "{completion}");
        }
    }
}

#[test]
fn gate_tail_all_compressor_tiers_keep_stream_endings() {
    for (command, stdout, stderr) in [
        (
            "bun install",
            "1 package installed\nSTDOUT VERDICT\n",
            "STDERR VERDICT\n",
        ),
        (
            "curl --silent https://example.invalid",
            "response\n* Connected to STDOUT VERDICT\n",
            "* TLS STDERR VERDICT\n",
        ),
        (
            "custom-command",
            "output\nSTDOUT VERDICT\n",
            "STDERR VERDICT\n",
        ),
    ] {
        let (foreground, completion) = gate_tail_agent_text(command, stdout, stderr);
        for text in [foreground, completion] {
            assert!(text.contains("STDOUT VERDICT"), "{command}: {text}");
            assert!(text.contains("STDERR VERDICT"), "{command}: {text}");
        }
    }
}

#[test]
fn gate_tail_repeated_endings_do_not_expand_soft_cap() {
    let stdout = (0..2000)
        .map(|index| format!("context {index}\nok\n"))
        .collect::<String>();
    let stderr = cargo_verdict_noise("stderr context", 2000) + "ok\n";
    let (foreground, completion) = gate_tail_agent_text("custom-command", &stdout, &stderr);
    for (text, cap, hint_is_overhead) in [
        (foreground, FINAL_OUTPUT_CAP_BYTES, false),
        (completion, completion_preview_threshold(true), true),
    ] {
        let body = text.rsplit_once("\nshown ").unwrap().0;
        assert!(preview_body_bytes(body, hint_is_overhead) <= cap, "repeated endings exhausted the cap");
        assert!(body.ends_with("ok"));
    }
}

#[test]
fn gate_tail_byte_caps_keep_fragments_of_both_oversized_stream_endings() {
    let stdout_last = format!(
        "STDOUT VERDICT {} stdout-end",
        "🦀".repeat(FINAL_OUTPUT_CAP_BYTES)
    );
    let stderr_last = format!(
        "STDERR VERDICT {} stderr-end",
        "é".repeat(FINAL_OUTPUT_CAP_BYTES)
    );
    let stdout = format!(
        "{}\n{stdout_last}\n\n  \n",
        cargo_verdict_noise("stdout context", 2000)
    );
    let stderr = format!(
        "{}\n{stderr_last}\n\n  \n",
        cargo_verdict_noise("stderr context", 2000)
    );
    let (foreground, completion) = gate_tail_agent_text("custom-command", &stdout, &stderr);
    assert!(
        foreground.len() <= FINAL_OUTPUT_CAP_BYTES,
        "{} bytes",
        foreground.len()
    );
    for fragment in [
        "STDOUT VERDICT",
        "stdout-end",
        "STDERR VERDICT",
        "stderr-end",
    ] {
        assert_eq!(foreground.matches(fragment).count(), 1, "{fragment}");
    }
    assert_eq!(foreground.matches("...<truncated ").count(), 2);
    assert!(!completion.contains(&stdout_last));
    assert!(!completion.contains(&stderr_last));
}

#[test]
fn bash_status_preview_caps_sampled_long_final_line() {
    const MIB: usize = 1024 * 1024;
    const HEAD: &str = "long-line-start ";
    const TAIL: &str = " long-line-end";
    const VERDICT: &str =
        "test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out";

    for (prefix_bytes, line_bytes) in [(100 * MIB, 8 * MIB), (0, 4 * MIB)] {
        let dir = tempfile::tempdir().unwrap();
        let registry = BgTaskRegistry::default();
        let mut stdout = String::with_capacity(prefix_bytes + line_bytes + 1);
        let line = format!("{:063}\n", 0);
        for _ in 0..prefix_bytes / line.len() {
            stdout.push_str(&line);
        }
        stdout.push_str(HEAD);
        stdout.extend(std::iter::repeat_n(
            'x',
            line_bytes - HEAD.len() - TAIL.len(),
        ));
        stdout.push_str(TAIL);
        stdout.push('\n');
        let (task_id, task) = insert_terminal_piped_task(
            &registry,
            &dir,
            "custom-command",
            &stdout,
            &format!("{VERDICT}\n"),
            true,
        );
        task.lock_state()
            .unwrap()
            .metadata
            .mark_terminal(BgTaskStatus::Failed, Some(1), None);
        drop(stdout);

        let snapshot = registry
            .status(
                &task_id,
                "session",
                None,
                Some(dir.path()),
                RUNNING_OUTPUT_PREVIEW_BYTES,
            )
            .unwrap();
        let preview = &snapshot.output_preview;
        assert!(
            preview.len() <= FINAL_OUTPUT_CAP_BYTES,
            "{line_bytes}-byte line produced {} preview bytes",
            preview.len()
        );
        assert!(snapshot.output_truncated);
        assert!(preview.contains(VERDICT));
        assert!(preview.contains(TAIL));
        assert!(preview.contains("...<truncated "));
        if prefix_bytes == 0 {
            assert!(preview.contains(HEAD));
        }
        assert_eq!(snapshot.output_path.as_deref(), task.paths.stdout.to_str());
        assert!(preview.contains("output: read") || preview.contains("use bash_status("));
    }
}

fn synapse_agent_text() -> (String, String) {
    let text = cargo_verdict_agent_text(
        include_str!("../../../fixtures/bash/synapse-cargo-test/command.sh").trim(),
        include_str!("../../../fixtures/bash/synapse-cargo-test/stdout"),
        include_str!("../../../fixtures/bash/synapse-cargo-test/stderr"),
        include_str!("../../../fixtures/bash/synapse-cargo-test/exit")
            .trim()
            .parse()
            .unwrap(),
    );
    // Opt-in capture records exactly the agent's output for golden updates
    // and diagnosis; normal test runs never write fixtures.
    if let Ok(prefix) = std::env::var("AFT_BASH_GOLDEN_CAPTURE") {
        fs::write(format!("{prefix}.foreground.txt"), &text.0).unwrap();
        fs::write(format!("{prefix}.completion.txt"), &text.1).unwrap();
    }
    text
}

fn cargo_verdict_noise(label: &str, count: usize) -> String {
    // Distinct lines cannot be folded away by generic consecutive dedup,
    // so these fixtures really exercise the registry's byte caps.
    (0..count)
        .map(|index| format!("{label} {index}\n"))
        .collect()
}

#[test]
fn cargo_verdict_fixture_keeps_failure_names() {
    let (foreground, completion) = synapse_agent_text();
    for text in [foreground, completion] {
        for name in [
            "conv_cache_write_round_trips",
            "conv_step_kernel_is_bit_exact_vs_cpu_reference",
            "conv_step_kernel_is_deterministic",
        ] {
            assert!(
                text.contains(&format!(
                    "test lfm2_decode_metal_step::tests::{name} ... FAILED"
                )),
                "missing failure name: {name}"
            );
        }
    }
}

#[test]
fn cargo_verdict_fixture_keeps_panic_locations() {
    let (foreground, completion) = synapse_agent_text();
    for text in [foreground, completion] {
        for location in ["838:14:", "759:14:", "801:22:"] {
            assert!(
                text.contains(&format!(
                    "panicked at bench/spikes/unified-rt/src/lfm2_decode_metal_step.rs:{location}"
                )),
                "missing panic location: {location}"
            );
        }
    }
}

#[test]
fn cargo_verdict_fixture_keeps_totals() {
    let (foreground, completion) = synapse_agent_text();
    for text in [foreground, completion] {
        assert!(
            text.contains("test result: FAILED. 64 passed; 3 failed; 22 ignored"),
            "missing failed aggregate"
        );
        for count in [7, 58, 12, 30] {
            assert!(
                text.contains(&format!("test result: ok. {count} passed; 0 failed")),
                "missing passing aggregate: {count}"
            );
        }
    }
}

#[test]
fn cargo_verdict_fixture_keeps_rerun_line() {
    let (foreground, completion) = synapse_agent_text();
    for text in [foreground, completion] {
        assert!(
            text.contains(
                "error: test failed, to rerun pass `-p spike-unified-rt --bin spike-unified-rt`"
            ),
            "missing rerun line"
        );
    }
    // A wrapper may print more progress after Cargo's rerun instruction;
    // the instruction must not depend on being the stream's final line.
    let stderr = format!(
        "{}{}wrapper finished\n",
        include_str!("../../../fixtures/bash/synapse-cargo-test/stderr"),
        cargo_verdict_noise("post-test progress", 4000)
    );
    let (foreground, completion) = cargo_verdict_agent_text(
        "cargo fmt --all --check && cargo test --workspace",
        include_str!("../../../fixtures/bash/synapse-cargo-test/stdout"),
        &stderr,
        101,
    );
    for text in [foreground, completion] {
        assert!(
            text.contains(
                "error: test failed, to rerun pass `-p spike-unified-rt --bin spike-unified-rt`"
            ),
            "missing non-final rerun line"
        );
        assert!(text.contains("wrapper finished"));
    }
}

fn nextest_agent_text() -> (String, String) {
    let stderr = format!(
            "{}        FAIL [   0.004s] demo::unit fails\n     TIMEOUT [  60.001s] demo::unit hangs\nthread 'fails' panicked at src/lib.rs:42:9:\n{}     Summary [  60.100s] 100 tests run: 98 passed, 1 failed, 1 timed out\n{}wrapper finished\n",
            cargo_verdict_noise("nextest progress", 2000),
            cargo_verdict_noise("failure backtrace noise", 2000),
            cargo_verdict_noise("wrapper progress", 2000),
        );
    cargo_verdict_agent_text("cargo nextest run", "", &stderr, 100)
}

#[test]
fn cargo_verdict_nextest_keeps_fail_and_timeout_names() {
    let (foreground, completion) = nextest_agent_text();
    for text in [foreground, completion] {
        assert!(text.contains("FAIL [   0.004s] demo::unit fails"));
        assert!(text.contains("TIMEOUT [  60.001s] demo::unit hangs"));
    }
}

#[test]
fn cargo_verdict_nextest_keeps_summary() {
    let (foreground, completion) = nextest_agent_text();
    for text in [foreground, completion] {
        assert!(
            text.contains("Summary [  60.100s] 100 tests run: 98 passed, 1 failed, 1 timed out")
        );
        assert!(text.contains("wrapper finished"));
    }
}

#[test]
fn cargo_verdict_nextest_keeps_panic_location() {
    let (foreground, completion) = nextest_agent_text();
    for text in [foreground, completion] {
        assert!(text.contains("thread 'fails' panicked at src/lib.rs:42:9:"));
    }
}

#[test]
fn cargo_verdict_failed_nextest_keeps_whole_lines_under_pressure() {
    let summary = "     Summary [1709.225s] 5940 tests run: 5837 passed, 103 failed, 10 skipped";
    let error = "error: test run failed";
    let mut stderr = String::new();
    for case in 0..103 {
        let name = format!("worker::checkout::tests::background_job_{case:03}_keeps_external_files");
        let location = if case == 102 { 271 } else { 173 };
        stderr.push_str(&format!(
            "        FAIL [   0.004s] prefrontal-base {name}\n  stdout ───\n\n    running 1 test\n    test {name} ... FAILED\n\n    test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 5939 filtered out; finished in 0.01s\n\n  stderr ───\n    thread '{name}' panicked at crates\\worker\\src\\checkout.rs:{location}:9:\n    checkout did not finish\n\n"
        ));
    }
    stderr.push_str(&format!("────────────\n{summary}\n{error}\nrunner finished\n"));
    let dir = tempfile::Builder::new()
        .prefix(&"completion-artifacts-".repeat(6))
        .tempdir()
        .unwrap();
    let (_, completion) = cargo_verdict_agent_text_in(
        &dir,
        "cargo nextest run -p prefrontal-base --lib --test-threads 1 --no-fail-fast",
        "wrapper finished\r\n",
        &stderr.replace('\n', "\r\n"),
        100,
    );
    for line in [summary, error, "wrapper finished", "runner finished"] {
        assert!(completion.lines().any(|shown| shown == line), "{completion}");
    }
    assert!(!completion.contains("...<truncated "), "{completion}");
    assert!(completion.contains("checkout.rs:173:9:"), "{completion}");
    assert!(completion.contains("checkout.rs:271:9:"), "{completion}");
    assert!(completion.lines().any(|line| {
        stderr.lines().any(|source| source == line)
            && (line.contains(" FAIL [") || line.ends_with(" ... FAILED"))
    }), "{completion}");
    assert!(completion.lines().last().unwrap().ends_with(" lines (cap)"));
}

#[test]
fn cargo_verdict_passing_runs_keep_totals_and_collapse_empty_targets() {
    for (command, stdout, expected) in [
            ("cargo fmt --check && cargo test", "test result: ok. 42 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n".to_string() + &"running 0 tests\n\ntest result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s\n\n".repeat(200), "test result: ok. 42 passed; 0 failed"),
            ("cargo nextest run", "     Summary [   0.050s] 42 tests run: 42 passed, 0 skipped\n".to_string(), "Summary [   0.050s] 42 tests run: 42 passed, 0 skipped"),
        ] {
            let (foreground, completion) = cargo_verdict_agent_text(command, &stdout, &cargo_verdict_noise("runner progress", 2000), 0);
            for text in [foreground, completion] {
                assert!(text.contains(expected));
                if command.contains("cargo test") {
                    assert!(text.contains("(200 empty test targets)"));
                }
            }
        }
}

#[test]
fn cargo_verdict_fixture_layer_diagnosis() {
    let stdout = include_str!("../../../fixtures/bash/synapse-cargo-test/stdout");
    let stderr = include_str!("../../../fixtures/bash/synapse-cargo-test/stderr");
    let merged = combine_streams(stdout, stderr);
    let compressed = crate::compress::compress_with_registry_exit_code(
        include_str!("../../../fixtures/bash/synapse-cargo-test/command.sh").trim(),
        &merged,
        Some(101),
        &crate::compress::toml_filter::FilterRegistry::default(),
    );
    // The compound command deliberately bypasses Cargo's extractor. No
    // failure is lost until the registry applies its reply byte cap.
    assert_eq!(
        compressed.text,
        crate::compress::generic::GenericCompressor::compress_output(&merged)
    );
    assert!(compressed
        .text
        .contains("conv_cache_write_round_trips ... FAILED"));
    assert!(compressed
        .text
        .contains("test result: FAILED. 64 passed; 3 failed"));
    assert!(compressed.text.len() > FINAL_OUTPUT_CAP_BYTES);
    let legacy = super::super::output::cap_head_tail_with_marker(
        &compressed.text,
        FINAL_OUTPUT_CAP_BYTES,
        super::super::output::FINAL_OUTPUT_HEAD_BYTES,
        super::super::output::FINAL_OUTPUT_TAIL_BYTES,
        "[truncated output; full output unavailable]",
    );
    assert!(!legacy
        .text
        .contains("conv_cache_write_round_trips ... FAILED"));
    assert!(!legacy
        .text
        .contains("test result: FAILED. 64 passed; 3 failed"));
}

/// A command no compressor recognises gets only the reply byte cap, which
/// keeps a 6 KiB head and at most twenty tail lines. The compressor-level
/// failure rescue never runs for it, so for a failed command the cap itself
/// puts the failure lines that it would cut from the middle first, each with
/// the lines before it, under the label. A successful command's reply is
/// unchanged.
#[test]
fn reply_cap_keeps_failure_lines_from_the_middle_of_unrecognised_output() {
    let stdout: String = (1..=3000)
        .map(|index| match index {
            1500 => "FAILED: step 1500 could not open fixture\n".to_string(),
            2200 => "ERROR: step 2200 lost its connection\n".to_string(),
            _ => format!("step {index:04} processed\n"),
        })
        .collect();
    let (foreground, _completion) =
        cargo_verdict_agent_text("./scripts/run-steps.sh", &stdout, "", 1);
    let shown = |text: &str| {
        text.lines()
            .filter(|line| line.starts_with("step "))
            .count()
    };
    for failure in [
        "FAILED: step 1500 could not open fixture",
        "ERROR: step 2200 lost its connection",
    ] {
        assert!(
            foreground.contains(failure),
            "{failure:?} dropped; {} ordinary lines shown:\n{foreground}",
            shown(&foreground)
        );
    }
    assert!(
        foreground.starts_with(&format!(
            "{}\nstep 1498 processed\nstep 1499 processed\n\
             FAILED: step 1500 could not open fixture\n\
             step 2198 processed\nstep 2199 processed\n\
             ERROR: step 2200 lost its connection\nstep 0001 processed\n",
            crate::compress::PRESERVED_FAILURES_LABEL
        )),
        "{foreground}"
    );
    assert!(foreground.contains("step 3000 processed"), "{foreground}");
    let (succeeded, _completion) =
        cargo_verdict_agent_text("./scripts/run-steps.sh", &stdout, "", 0);
    assert!(
        !succeeded.contains(crate::compress::PRESERVED_FAILURES_LABEL),
        "{succeeded}"
    );
    assert!(!succeeded.contains("FAILED: step 1500"));
}

#[test]
fn cargo_verdict_fixture_golden_agent_output() {
    let (foreground, completion) = synapse_agent_text();
    // The preview reserves space for recovery instructions with absolute
    // paths to stdout and stderr. Check the optional panic messages
    // separately from the required verdict.
    let golden = include_str!("../../../fixtures/bash/synapse-cargo-test/verdict.txt").trim_end();
    let message = include_str!("../../../../aft/tests/fixtures/bash/synapse-cargo-test/stdout")
        .lines()
        .find(|line| line.starts_with("engine: LFM2 Metal step metallib is missing beside"))
        .expect("fixture panic message");
    let message_line = format!("\n{message}");
    for (text, expected_count) in [(foreground, 3..=3), (completion, 1..=3)] {
        let body = text.rsplit_once("\nshown ").expect("bash cap trailer").0;
        assert!(
            body.replace(&message_line, "").ends_with(golden),
            "agent-visible verdict differs from golden: {body}"
        );
        assert!(expected_count.contains(&body.matches(&message_line).count()));
        for (offset, _) in body.match_indices(&message_line) {
            let location = body[..offset].lines().last().expect("panic location");
            assert!(location.contains(" panicked at ") && location.ends_with(':'));
        }
        assert!(body
            .contains("[truncated output; full output: read \"<stdout>\" and read \"<stderr>\"]"));
    }
}

#[test]
fn over_ceiling_structured_json_uses_pointer_not_partial_json() {
    let registry = BgTaskRegistry::default();
    let dir = tempfile::tempdir().unwrap();
    let body = format!("{{\"body\":\"{}\"}}", "x".repeat(60 * 1024));
    let (task_id, task) = insert_terminal_piped_task(
        &registry,
        &dir,
        "cd /repo && gh pr view 123 --json body",
        &body,
        "",
        true,
    );

    let snapshot = registry
        .status(
            &task_id,
            "session",
            None,
            Some(dir.path()),
            RUNNING_OUTPUT_PREVIEW_BYTES,
        )
        .unwrap();

    assert!(snapshot.output_preview.starts_with("[JSON output "));
    assert!(snapshot
        .output_preview
        .contains(&task.paths.stdout.display().to_string()));
    assert!(!snapshot.output_preview.contains(&"x".repeat(1024)));
    assert!(snapshot.output_truncated);
}

#[test]
fn toml_strip_tail_cap_uses_full_output_hint_not_offset_hint() {
    let registry = BgTaskRegistry::default();
    let dir = tempfile::tempdir().unwrap();
    let filter_registry = crate::compress::toml_filter::build_registry(
        crate::compress::builtin_filters::ALL,
        None,
        None,
    );
    registry.set_compressor_with_exit_code(move |command, output, exit_code| {
        crate::compress::compress_with_registry_exit_code(
            command,
            &output,
            exit_code,
            &filter_registry,
        )
    });
    let stdout = format!(
        "make[1]: Entering directory `/tmp`\n{}",
        (0..100)
            .map(|index| format!("compile line {index}"))
            .collect::<Vec<_>>()
            .join("\n")
    );
    let (task_id, task) =
        insert_terminal_piped_task(&registry, &dir, "make all", &stdout, "", true);

    let snapshot = registry
        .status(
            &task_id,
            "session",
            None,
            Some(dir.path()),
            RUNNING_OUTPUT_PREVIEW_BYTES,
        )
        .unwrap();

    assert!(snapshot.output_preview.contains("compile line 99"));
    assert!(snapshot.output_preview.contains(&format!(
        "full output: read \"{}\"",
        task.paths.stdout.display()
    )));
    assert!(!snapshot
        .output_preview
        .contains(&format!("read \"{}\"", task.paths.stderr.display())));
    assert!(!snapshot.output_preview.contains("tail -n +"));
}

#[test]
fn compressed_false_raw_passthrough_uses_wider_head_tail_cap() {
    let registry = BgTaskRegistry::default();
    let dir = tempfile::tempdir().unwrap();
    let output = format!("RAW-HEAD\n{}RAW-TAIL\n", "raw-middle\n".repeat(8_000));
    let (task_id, task) =
        insert_terminal_piped_task(&registry, &dir, "cat raw.log", &output, "RAW-ERR\n", false);

    let snapshot = registry
        .status(
            &task_id,
            "session",
            None,
            Some(dir.path()),
            RUNNING_OUTPUT_PREVIEW_BYTES,
        )
        .unwrap();

    assert!(snapshot.output_preview.contains("RAW-HEAD"));
    assert!(snapshot.output_preview.contains("RAW-TAIL"));
    assert!(snapshot.output_preview.contains("truncated output"));
    assert!(snapshot
        .output_preview
        .contains(&format!("read \"{}\"", task.paths.stdout.display())));
    assert!(snapshot
        .output_preview
        .contains(&format!("read \"{}\"", task.paths.stderr.display())));
    assert!(!snapshot.output_preview.contains("tail -n +"));
    assert!(snapshot.output_preview.len() > 16 * 1024);
    assert!(snapshot.output_truncated);
}

#[test]
fn pty_terminal_snapshot_bypasses_line_compression() {
    let registry = BgTaskRegistry::default();
    let dir = tempfile::tempdir().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_for_closure = Arc::clone(&calls);
    registry.set_compressor_with_exit_code(move |_command, output, _exit_code| {
        calls_for_closure.fetch_add(1, Ordering::SeqCst);
        CompressionResult::new(output)
    });
    let (task_id, _task) = insert_terminal_pty_task(&registry, &dir, "raw\u{1b}[31m pty bytes");

    let snapshot = registry
        .status(
            &task_id,
            "session",
            None,
            Some(dir.path()),
            RUNNING_OUTPUT_PREVIEW_BYTES,
        )
        .unwrap();

    assert_eq!(snapshot.info.mode, BgMode::Pty);
    assert_eq!(snapshot.output_preview, "");
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[test]
fn pty_dimensions_are_persisted_and_returned_in_snapshot() {
    let registry = BgTaskRegistry::default();
    let dir = tempfile::tempdir().unwrap();
    let task_id = registry
        .spawn_pty(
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
            50,
            120,
        )
        .unwrap();

    let resolved =
        resolve_task_layout(&session_tasks_dir(dir.path(), "session"), &task_id).unwrap();
    let metadata = read_task_at(&resolved).unwrap();
    assert_eq!(
        metadata.schema_version,
        crate::bash_background::persistence::SCHEMA_VERSION
    );
    assert_eq!(metadata.mode, BgMode::Pty);
    assert_eq!(metadata.pty_rows, Some(50));
    assert_eq!(metadata.pty_cols, Some(120));

    let snapshot = registry
        .status(&task_id, "session", None, Some(dir.path()), 1024)
        .unwrap();
    assert_eq!(snapshot.pty_rows, Some(50));
    assert_eq!(snapshot.pty_cols, Some(120));
}
