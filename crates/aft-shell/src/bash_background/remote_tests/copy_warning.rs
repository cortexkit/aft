use super::*;
use crate::bash_background::{BashShell, HardKill, TaskSlot};

const STAGED_NOTE: &str = "Note: the build server got your working files, not Git's staging area. Run checks of staged changes on this computer.";

#[tokio::test]
async fn staged_capture_reaches_a_submitted_job() {
    let daemon = crate::exec_remote::wire_fixture::daemon_with_capabilities(
        Script::GatedAcceptanceThenExit,
        &["exec-remote/v1", PROGRESS_CAPABILITY],
        1,
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().real_path().unwrap();
    git_fixture(&root);
    fs::write(root.join("tracked.txt"), "staged").unwrap();
    hermetic_git(&root, &["add", "tracked.txt"]);
    let registry = registry();
    let job = start_runon_retry(&registry, &root, daemon.connection.clone());
    daemon.wait_for_requests("exec.run", 1).await;
    let task = registry.task(&job).unwrap();
    let answer = wait_for("staged probe must finish", || {
        task.staged_probe.lock().unwrap().as_ref()?.try_recv().ok()
    })
    .await;
    assert!(answer);
    let (sender, receiver) = std::sync::mpsc::channel();
    sender.send(answer).unwrap();
    *task.staged_probe.lock().unwrap() = Some(receiver);
    daemon.acceptance_gate.notify_one();
    let done = terminal(&registry, &job).await;
    assert_eq!(done.exit_code, Some(0));
    let note =
        completion_preview::rendered_execution_note(&task.state.lock().unwrap().metadata).unwrap();
    assert_eq!(
        note.lines().filter(|line| *line == STAGED_NOTE).count(),
        1,
        "{note}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn staged_capture_slow_or_failing_git_does_not_stop_the_job() {
    use std::os::unix::fs::PermissionsExt;
    for (name, script) in [("slow", "sleep 3\nexit 1"), ("failure", "exit 128")] {
        let daemon = crate::exec_remote::wire_fixture::daemon_with_capabilities(
            Script::GatedAcceptanceThenExit,
            &["exec-remote/v1", PROGRESS_CAPABILITY],
            1,
        )
        .await;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().real_path().unwrap();
        git_fixture(&root);
        let fake = root.join("fake-git");
        fs::write(&fake, format!("#!/bin/sh\n{script}\n")).unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o700)).unwrap();
        let registry = registry();
        let job = start_runon_retry(&registry, &root, daemon.connection.clone());
        daemon.wait_for_requests("exec.run", 1).await;
        let task = registry.task(&job).unwrap();
        let (sender, receiver) = std::sync::mpsc::channel();
        let checkout = root.clone();
        let probe = std::thread::spawn(move || {
            let answer = snapshot_paths::staged_changes(
                &checkout,
                &fake,
                Instant::now() + Duration::from_millis(100),
            );
            let _ = sender.send(answer);
            answer
        });
        *task.staged_probe.lock().unwrap() = Some(receiver);
        daemon.acceptance_gate.notify_one();
        let done = terminal(&registry, &job).await;
        assert_eq!(done.exit_code, Some(0), "{name}");
        let note =
            completion_preview::rendered_execution_note(&task.state.lock().unwrap().metadata)
                .unwrap_or_default();
        assert!(!note.contains(STAGED_NOTE), "{name}: {note}");
        assert!(!probe.join().unwrap(), "{name}");
    }
}

#[test]
fn staged_capture_git_reports_only_the_copied_checkout_index() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let probe = |path: &Path| {
        snapshot_paths::staged_changes(
            path,
            Path::new("git"),
            Instant::now() + Duration::from_secs(2),
        )
    };
    assert!(!probe(root));
    git_fixture(root);
    fs::write(root.join("tracked.txt"), "unstaged").unwrap();
    fs::write(root.join("new.txt"), "untracked").unwrap();
    assert!(!probe(root));
    hermetic_git(root, &["add", "tracked.txt"]);
    assert!(probe(root));
    assert!(!snapshot_paths::staged_changes(
        root,
        &root.join("missing-git"),
        Instant::now() + Duration::from_secs(2)
    ));
    assert!(!snapshot_paths::staged_changes(
        root,
        Path::new("git"),
        Instant::now()
    ));
}

#[test]
fn staged_capture_note_survives_disk_replay_and_does_not_duplicate() {
    let dir = tempfile::tempdir().unwrap();
    let (registry, task_id, paths) =
        persist_accepted_with_snapshot(dir.path(), dir.path().join("unused"), "true");
    let task = registry.task(&task_id).unwrap();
    let (sender, receiver) = std::sync::mpsc::channel();
    sender.send(true).unwrap();
    *task.staged_probe.lock().unwrap() = Some(receiver);
    let mut sink = TaskSink::new(&registry, task).unwrap();
    sink.accepted(&Accepted::new(id(), 1)).unwrap();
    let metadata = read_task(&paths.json).unwrap();
    let note = completion_preview::rendered_execution_note(&metadata).unwrap();
    assert_eq!(
        note.lines().filter(|line| *line == STAGED_NOTE).count(),
        1,
        "{note}"
    );
    let mut local = metadata;
    local.local_fallback_started = true;
    assert!(!completion_preview::rendered_execution_note(&local)
        .unwrap_or_default()
        .contains(STAGED_NOTE));
}

#[test]
fn staged_capture_unfinished_probe_answers_with_the_end_of_the_job() {
    let dir = tempfile::tempdir().unwrap();
    let (registry, task_id, paths) =
        persist_accepted_with_snapshot(dir.path(), dir.path().join("unused"), "true");
    let task = registry.task(&task_id).unwrap();
    let (sender, receiver) = std::sync::mpsc::channel();
    *task.staged_probe.lock().unwrap() = Some(receiver);
    let mut sink = TaskSink::new(&registry, task).unwrap();
    sink.accepted(&Accepted::new(id(), 1)).unwrap();
    let metadata = read_task(&paths.json).unwrap();
    assert!(!completion_preview::rendered_execution_note(&metadata)
        .unwrap_or_default()
        .contains(STAGED_NOTE));

    sender.send(true).unwrap();
    let record = TerminalRecord::new(id(), Outcome::Exit { code: 0 }, 1, 0, 0);
    let verdict = exec::grade(&record);
    sink.terminal(&record, &verdict).unwrap();
    let metadata = read_task(&paths.json).unwrap();
    assert!(completion_preview::rendered_execution_note(&metadata)
        .unwrap()
        .contains(STAGED_NOTE));
}

#[tokio::test]
async fn runon_capture_hides_copy_warning_when_queue_expires_before_acceptance() {
    assert_no_copy_warning_for_refusal(
        Script::GatedPreStartRefusal {
            reason: "queue_wait_exceeded",
            detail: None,
        },
        "queue_wait_exceeded",
    )
    .await;
}

#[tokio::test]
async fn runon_capture_hides_copy_warning_when_accepted_job_is_refused_before_start() {
    assert_no_copy_warning_for_refusal(Script::GatedAcceptanceThenRefused, "unreachable").await;
}

#[tokio::test]
async fn runon_capture_ignores_commands_started_after_first_progress() {
    let daemon = crate::exec_remote::wire_fixture::daemon_with_capabilities(
        Script::GatedAcceptanceThenExit,
        &["exec-remote/v1", PROGRESS_CAPABILITY],
        1,
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().real_path().unwrap();
    let registry = registry();
    let job = start_runon_retry(&registry, &root, daemon.connection.clone());
    let task = registry.task(&job).unwrap();
    wait_for("AFT must consume progress before acceptance", || {
        let state = task.state.lock().unwrap();
        state.remote_admission_progress.as_ref().map(|_| ())
    })
    .await;

    run_late_local_command(&registry, &root).await;
    daemon.acceptance_gate.notify_one();
    let done = terminal(&registry, &job).await;
    assert_eq!(done.exit_code, Some(0), "{done:?}");
    assert!(
        !done.output_preview.contains("Copied while another command"),
        "{}",
        done.output_preview
    );
}

async fn assert_no_copy_warning_for_refusal(script: Script, reason: &str) {
    let daemon = daemon(script, "exec-remote/v1").await;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().real_path().unwrap();
    let registry = registry();
    let job = start_runon_retry(&registry, &root, daemon.connection.clone());
    daemon.wait_for_requests("exec.run", 1).await;

    // Keep the terminal reply gated until a foreground shell has run after dispatch.
    run_late_local_command(&registry, &root).await;
    daemon.acceptance_gate.notify_one();

    let done = terminal(&registry, &job).await;
    let refusal = done.remote_refusal.expect("runner refusal");
    assert!(refusal.message.contains(reason), "{refusal:?}");
    assert!(
        refusal.message.contains("command was not run"),
        "{refusal:?}"
    );
    let task = registry.task(&job).unwrap();
    let completion = registry.completion_snapshot_for_task(&task).unwrap();
    for preview in [&done.output_preview, &completion.output_preview] {
        assert!(
            !preview.contains("Copied while another command"),
            "{preview}"
        );
    }
}

async fn run_late_local_command(registry: &BgTaskRegistry, root: &Path) {
    run_local_command(registry, root, "eval 'printf late-local-command'").await;
}

async fn run_local_command(registry: &BgTaskRegistry, root: &Path, command: &str) {
    let local = registry
        .spawn_with_shell_in_slot(
            SpawnPlan::Unsandboxed,
            command,
            BashShell::Bash,
            resolve_posix_shell(),
            "session".into(),
            root.to_owned(),
            HashMap::new(),
            HardKill::Default,
            None,
            root.to_owned(),
            TaskSlot::Foreground,
            false,
            false,
            Some(root.to_owned()),
        )
        .unwrap();
    assert_eq!(terminal(registry, &local).await.exit_code, Some(0));
}

#[test]
fn runon_capture_renders_the_old_warning_from_a_record_without_command_names() {
    let dir = tempfile::tempdir().unwrap();
    let (_registry, _task, paths) = persist_accepted_with_snapshot(
        dir.path(),
        dir.path().join("unused-connection"),
        "printf capture",
    );
    let mut old: serde_json::Value =
        serde_json::from_slice(&fs::read(&paths.json).unwrap()).unwrap();
    let remote = old["remote"].as_object_mut().unwrap();
    assert!(!remote.contains_key("copy_warning_commands"));
    assert_eq!(remote.insert("copy_warning".into(), true.into()), None);
    let metadata: PersistedTask = serde_json::from_value(old).unwrap();
    let note = completion_preview::rendered_execution_note(&metadata).unwrap();
    assert_eq!(note.lines().last(), Some("Copied while another command in this checkout was still running; its changes may be missing from the job."));
}

#[test]
fn runon_capture_keeps_its_warning_on_success_without_a_memory_cap_line() {
    let dir = tempfile::tempdir().unwrap();
    let (_registry, _task, paths) = persist_accepted_with_snapshot(
        dir.path(),
        dir.path().join("unused-connection"),
        "printf capture",
    );
    let mut metadata = read_task(&paths.json).unwrap();
    metadata.mark_terminal(BgTaskStatus::Completed, Some(0), None);
    metadata.execution_note = None;
    metadata.memory_policy = Some(crate::bash_background::memory_limit::MemoryPolicy {
        mib: 64,
        kind: "test enforcement".into(),
        cgroup: None,
    });
    metadata.remote.as_mut().unwrap().capture_notes.active = true;
    assert_eq!(
        completion_preview::rendered_execution_note(&metadata).as_deref(),
        Some("Copied while another command in this checkout was still running; its changes may be missing from the job.")
    );
}

#[test]
fn runon_capture_requires_a_complete_quiet_report_for_the_checkout() {
    use crate::bash_changed_files::{
        test_fixture::{event, FlushAnswer},
        Capture, Journal,
    };
    use crate::config::BashChangedFiles;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let journal = Arc::new(Journal::default());
    let begin = |active| {
        Capture::begin(
            root.to_owned(),
            journal.clone(),
            BashChangedFiles::List,
            active,
            Arc::new(FlushAnswer(true)),
        )
    };
    let clean = begin(true);
    assert!(!clean.finished_without_worktree_changes(root));

    // Index stat refreshes are not changes to the runner's worktree files.
    let write = notify::EventKind::Modify(notify::event::ModifyKind::Data(
        notify::event::DataChange::Content,
    ));
    event(&journal, root, ".git/index", write);
    clean.finish();
    assert!(clean.finished_without_worktree_changes(root));
    assert!(!clean.finished_without_worktree_changes(&root.join("other")));

    let edited = begin(true);
    event(&journal, root, "tracked.txt", write);
    edited.finish();
    assert!(!edited.finished_without_worktree_changes(root));

    let overflowed = begin(true);
    journal.gap();
    overflowed.finish();
    assert!(!overflowed.finished_without_worktree_changes(root));

    let no_watcher = begin(false);
    no_watcher.finish();
    assert!(!no_watcher.finished_without_worktree_changes(root));
}

fn progress_frame(captured_at_ms: Option<u64>) -> Vec<u8> {
    let mut frame =
        serde_json::json!({"type": "progress", "phase": "queue_wait", "phase_elapsed_ms": 1});
    if let Some(at) = captured_at_ms {
        frame["inputs_captured_at_ms"] = at.into();
    }
    serde_json::to_vec(&frame).unwrap()
}

/// The time can come before or after acceptance, or on a stream resumed after a
/// restart. Its first value counts, and a record without it changes nothing.
#[test]
fn runon_capture_time_is_saved_from_the_first_record_that_has_it() {
    for stage in ["before acceptance", "after acceptance", "resumed"] {
        let dir = tempfile::tempdir().unwrap();
        let (registry, task_id, paths) =
            persist_accepted_with_snapshot(dir.path(), dir.path().join("unused"), "true");
        let task = registry.task(&task_id).unwrap();
        let point = {
            let mut state = task.state.lock().unwrap();
            let remote = state.metadata.remote.as_mut().unwrap();
            remote.explicit_runon = true;
            remote.accepted = false;
            remote.point().unwrap()
        };
        let mut sink = TaskSink::new(&registry, task.clone()).unwrap();
        let mut consumer = if stage == "resumed" {
            exec::StreamConsumer::resume(point)
        } else {
            exec::StreamConsumer::new()
        };
        if stage == "after acceptance" {
            consumer
                .consume(StreamRecord::Accepted(Accepted::new(id(), 1)), &mut sink)
                .unwrap();
        }
        let copied = || {
            let snapshot = registry.observed_status(&task_id, "session", 0).unwrap();
            assert_eq!(
                snapshot.remote_inputs_copied,
                registry.runon_inputs_copied(&task_id, "session")
            );
            snapshot.remote_inputs_copied
        };
        consumer
            .consume_bytes(&progress_frame(None), &mut sink)
            .unwrap();
        assert!(!copied(), "{stage}: absent means unknown");
        for at in [1_000, 2_000] {
            consumer
                .consume_bytes(&progress_frame(Some(at)), &mut sink)
                .unwrap();
        }
        assert!(copied(), "{stage}");
        let saved = read_task(&paths.json).unwrap().remote.unwrap();
        assert_eq!(
            saved.capture_notes.inputs_captured_at_ms,
            Some(1_000),
            "{stage}"
        );
    }
}

/// A progress record without the copy time doesn't say that the copy is done, so
/// edits still count until the record that has the time.
#[tokio::test]
async fn runon_capture_counts_edits_until_the_record_with_the_copy_time() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().real_path().unwrap();
    let (registry, task_id, _) =
        persist_accepted_with_snapshot(&root, root.join("unused"), "cargo test");
    let task = registry.task(&task_id).unwrap();
    {
        let mut state = task.state.lock().unwrap();
        let remote = state.metadata.remote.as_mut().unwrap();
        remote.explicit_runon = true;
        remote.accepted = false;
    }
    let mut sink = TaskSink::new(&registry, task.clone()).unwrap();
    let mut consumer = exec::StreamConsumer::new();
    let copy = runon_capture::Submission::new(task.clone(), &root)
        .before_send()
        .await
        .unwrap();
    consumer.observe_copy_for_test(copy);

    consumer
        .consume_bytes(&progress_frame(None), &mut sink)
        .unwrap();
    run_local_command(&registry, &root, "printf during > tracked.txt").await;
    consumer
        .consume_bytes(&progress_frame(Some(unix_millis())), &mut sink)
        .unwrap();
    run_local_command(&registry, &root, "printf after > tracked.txt").await;
    consumer
        .consume(StreamRecord::Accepted(Accepted::new(id(), 1)), &mut sink)
        .unwrap();

    assert_eq!(
        fs::read_to_string(root.join("tracked.txt")).unwrap(),
        "after",
        "both commands changed the file"
    );
    let metadata = task.state.lock().unwrap().metadata.clone();
    let note = completion_preview::rendered_execution_note(&metadata).unwrap();
    assert_eq!(note.lines().last(), Some("Copied while another command in this checkout was still running (`printf during > tracked.txt`); its changes may be missing from the job."));
}

/// A job whose model step held earlier calls it did not wait out, up to the
/// point where the build server has copied its folder.
async fn copy_after_step_calls(
    root: &Path,
    prepare: impl FnOnce(&BgTaskRegistry, &crate::bash_background::EarlierStepCall),
) -> Option<String> {
    let (registry, task_id, _) = persist_accepted_with_snapshot(root, root.join("unused"), "true");
    let earlier = Arc::new(crate::bash_background::EarlierStepCall::default());
    prepare(&registry, &earlier);
    let task = registry.task(&task_id).unwrap();
    {
        let mut state = task.state.lock().unwrap();
        let remote = state.metadata.remote.as_mut().unwrap();
        remote.explicit_runon = true;
        remote.accepted = false;
    }
    assert!(task.earlier_step_calls.set(vec![earlier]).is_ok());
    let mut sink = TaskSink::new(&registry, task.clone()).unwrap();
    let mut consumer = exec::StreamConsumer::new();
    let copy = tokio::time::timeout(
        Duration::from_secs(20),
        runon_capture::Submission::new(task.clone(), root).before_send(),
    )
    .await
    .expect("a command in another folder must not hold the job back again")
    .unwrap();
    consumer.observe_copy_for_test(copy);
    consumer
        .consume_bytes(&progress_frame(Some(unix_millis() + 1)), &mut sink)
        .unwrap();
    consumer
        .consume(StreamRecord::Accepted(Accepted::new(id(), 1)), &mut sink)
        .unwrap();
    let metadata = task.state.lock().unwrap().metadata.clone();
    completion_preview::rendered_execution_note(&metadata)
        .and_then(|note| note.lines().last().map(str::to_owned))
        .filter(|line| line.starts_with("Copied while another command"))
}

#[tokio::test]
async fn runon_capture_warns_for_its_steps_command_running_in_another_folder() {
    let start = |registry: &BgTaskRegistry, folder: &Path, command: &str| {
        registry
            .spawn_with_shell_in_slot(
                SpawnPlan::Unsandboxed,
                command,
                BashShell::Bash,
                resolve_posix_shell(),
                "session".into(),
                folder.to_owned(),
                HashMap::new(),
                HardKill::After(Duration::from_secs(120)),
                None,
                folder.to_owned(),
                TaskSlot::Foreground,
                false,
                false,
                Some(folder.to_owned()),
            )
            .unwrap()
    };
    let elsewhere = "until test -e release; do sleep 0.02; done; printf x > ../job/new.txt";
    let named = format!("Copied while another command in this checkout was still running (`{elsewhere}`); its changes may be missing from the job.");
    let unnamed = "Copied while another command in this checkout was still running; its changes may be missing from the job.";
    for (case, command, expected) in [
        ("running", Some(elsewhere), Some(named.as_str())),
        ("promoted", Some(elsewhere), Some(named.as_str())),
        ("ended", Some(elsewhere), None),
        ("not a local command", None, Some(unnamed)),
        ("finished", None, None),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().real_path().unwrap();
        let (root, other) = (base.join("job"), base.join("other"));
        fs::create_dir(&root).unwrap();
        fs::create_dir(&other).unwrap();
        let release = other.join("release");
        let line = copy_after_step_calls(&root, |registry, earlier| {
            if let Some(command) = command {
                let local = start(registry, &other, command);
                earlier.started_locally(&local);
                let task = registry.task(&local).unwrap();
                match case {
                    "promoted" => assert!(registry.promote(&local, "session").unwrap()),
                    // Its process has ended, but its reply is still pending.
                    "ended" => task.finish_local_capture_command(),
                    _ => {}
                }
            }
            if case == "finished" {
                earlier.finish();
            }
        })
        .await;
        fs::write(release, "").unwrap();
        assert_eq!(line.as_deref(), expected, "{case}");
    }
}
