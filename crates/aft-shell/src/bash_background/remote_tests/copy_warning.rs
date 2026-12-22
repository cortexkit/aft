use super::*;
use crate::bash_background::{BashShell, HardKill, TaskSlot};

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
    let root = dir.path().canonicalize().unwrap();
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
    let root = dir.path().canonicalize().unwrap();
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
    let local = registry
        .spawn_with_shell_in_slot(
            SpawnPlan::Unsandboxed,
            "eval 'printf late-local-command'",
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
    use crate::bash_changed_files::{test_fixture::event, Capture, Journal};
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
