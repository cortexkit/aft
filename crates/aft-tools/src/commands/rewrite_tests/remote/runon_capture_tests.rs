use super::*;
use aft_engine::bash_changed_files::{test_fixture, Capture, Journal};
use aft_engine::test_bridge::bash_remote::{
    control_test_capture_wait, remote_wire::Daemon, BgTaskRegistryTestExt as _, CaptureWaitGate,
};
use std::collections::BTreeMap;

const HOLD: &str = "until test -e .release-editor; do sleep 0.02; done";
const EDIT: &str = "until test -e .release-editor; do sleep 0.02; done\nprintf 'edited before capture\n' > tracked.txt";
// Let the release marker control the editor. Keep a hard kill only to clean up
// a fixture if the test fails before it can create the marker.
const EDITOR_CLEANUP: Duration = Duration::from_secs(120);

fn local_command(
    ctx: &crate::context::AppContext,
    workdir: &Path,
    session: &str,
    slot: crate::bash_background::TaskSlot,
    command: &str,
) -> String {
    ctx.bash_background()
        .spawn_with_shell_in_slot(
            SpawnPlan::Unsandboxed,
            command,
            crate::bash_background::BashShell::Bash,
            aft_engine::test_bridge::bash_remote::resolve_posix_shell(),
            session.into(),
            workdir.into(),
            HashMap::new(),
            crate::bash_background::HardKill::After(EDITOR_CLEANUP),
            None,
            crate::bash_background::task_storage_dir(ctx),
            slot,
            false,
            false,
            ctx.config().project_root.clone(),
        )
        .unwrap()
}

fn start_runon(ctx: &crate::context::AppContext, daemon: &Daemon) -> String {
    let response = handle_with_policy(
        ctx,
        Some(launch(daemon.connection().clone())),
        serde_json::json!({"command": "printf capture", "runon": "linux", "compressed": false}),
    );
    assert!(response.success, "{response:?}");
    response.data["task_id"].as_str().unwrap().into()
}

#[cfg(unix)]
fn start_remote_editor(
    ctx: &crate::context::AppContext,
    daemon: &Daemon,
    workdir: &Path,
) -> String {
    start_foreground_remote(
        ctx,
        launch(daemon.connection().clone()),
        workdir,
        &format!("touch .editor-started; {EDIT}"),
    )
}

fn start_foreground_remote(
    ctx: &crate::context::AppContext,
    launch: crate::bash_background::RemoteLaunch,
    workdir: &Path,
    command: &str,
) -> String {
    ctx.bash_background()
        .spawn_remote(
            launch,
            SpawnPlan::Unsandboxed,
            command,
            resolve_posix_shell(),
            "session".into(),
            workdir.into(),
            HashMap::new(),
            crate::bash_background::HardKill::After(EDITOR_CLEANUP),
            None,
            crate::bash_background::task_storage_dir(ctx),
            crate::bash_background::TaskSlot::Foreground,
            false,
            false,
            ctx.config().project_root.clone(),
        )
        .unwrap()
}

fn start_log_capture(root: &Path) -> Arc<Mutex<Vec<String>>> {
    let capture = Arc::new(Mutex::new(Vec::new()));
    remote_launch_log_captures()
        .lock()
        .unwrap()
        .insert(root.canonicalize().unwrap(), capture.clone());
    capture
}

async fn assert_waiting_for_editor(wait: &CaptureWaitGate, daemon: &Daemon) {
    tokio::select! {
        biased;
        _ = daemon.wait_for_requests("exec.run", 1) => panic!("runner skipped the foreground editor"),
        _ = wait.wait_started() => {},
    }
}

fn assert_warning(snapshot: &BgTaskSnapshot, expected: Option<&str>) {
    assert_eq!(
        snapshot.info.status,
        BgTaskStatus::Completed,
        "{snapshot:?}"
    );
    assert_eq!(
        snapshot
            .output_preview
            .lines()
            .filter(|line| line.starts_with("Copied while another command in this checkout"))
            .collect::<Vec<_>>(),
        expected.into_iter().collect::<Vec<_>>(),
        "{}",
        snapshot.output_preview,
    );
}

fn assert_saved_overlaps(registry: &BgTaskRegistry, job: &str, overlaps: &[(&str, &str)]) {
    let path = registry.task_json_path(job, "session").unwrap();
    let saved: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    let remote = &saved["remote"];
    // The old reader knows only this boolean and ignores additional fields.
    #[derive(serde::Deserialize)]
    struct OldRemote {
        copy_warning: bool,
    }
    assert!(
        serde_json::from_value::<OldRemote>(remote.clone())
            .unwrap()
            .copy_warning
    );
    assert_eq!(
        remote["copy_warning_commands"],
        serde_json::json!(overlaps.iter().copied().collect::<BTreeMap<_, _>>()),
    );
}

#[tokio::test]
async fn runon_capture_waits_for_foreground_edit_in_a_checkout_subdirectory() {
    use crate::bash_background::TaskSlot::Foreground;
    let daemon = daemon(Script::CaptureCheckout { gated: false }, "exec-remote/v1").await;
    let dir = tempfile::tempdir().unwrap();
    let ctx = remote_test_context(dir.path());
    let subdir = dir.path().join("child");
    fs::create_dir(&subdir).unwrap();
    let local = local_command(
        &ctx,
        &subdir,
        "session",
        Foreground,
        &format!("cd ..; {EDIT}"),
    );
    let logs = start_log_capture(dir.path());
    let wait = control_test_capture_wait(dir.path());
    let job = start_runon(&ctx, &daemon);
    assert_waiting_for_editor(&wait, &daemon).await;
    fs::write(dir.path().join(".release-editor"), "").unwrap();
    terminal(ctx.bash_background(), &local).await;
    let done = terminal(ctx.bash_background(), &job).await;
    assert!(
        done.output_preview.contains("edited before capture"),
        "{done:?}"
    );
    assert_warning(&done, None);
    let logs = logs.lock().unwrap();
    let wait = logs
        .iter()
        .find(|line| line.contains("runon: foreground capture wait "))
        .unwrap();
    assert!(
        wait.contains(&job) && wait.contains(&local) && wait.contains("cap_hit=false"),
        "{wait}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn runon_capture_waits_for_foreground_local_fallback() {
    let refused = daemon(Script::KnownRefused, "exec-remote/v1").await;
    let capture = daemon(Script::CaptureCheckout { gated: false }, "exec-remote/v1").await;
    let dir = tempfile::tempdir().unwrap();
    let ctx = remote_test_context(dir.path());
    let local = start_remote_editor(&ctx, &refused, dir.path());
    refused.wait_for_requests("exec.run", 1).await;
    wait_for("the fallback editor to start", || {
        dir.path().join(".editor-started").exists().then_some(())
    })
    .await;

    let logs = start_log_capture(dir.path());
    let wait = control_test_capture_wait(dir.path());
    let job = start_runon(&ctx, &capture);
    assert_waiting_for_editor(&wait, &capture).await;
    fs::write(dir.path().join(".release-editor"), "").unwrap();
    let finished = terminal(ctx.bash_background(), &local).await;
    assert_eq!(finished.exit_code, Some(0), "{finished:?}");
    let done = terminal(ctx.bash_background(), &job).await;
    assert!(
        done.output_preview.contains("edited before capture"),
        "{done:?}"
    );
    assert_warning(&done, None);
    assert!(logs.lock().unwrap().iter().any(|line| {
        line.contains("runon: foreground capture wait ")
            && line.contains(&job)
            && line.contains(&local)
            && line.contains("cap_hit=false")
    }));
}

#[cfg(unix)]
#[tokio::test]
async fn runon_capture_does_not_wait_or_warn_after_fallback_spawn_failure() {
    let refused = daemon(
        Script::GatedPreStartRefusal {
            reason: "unreachable",
            detail: None,
        },
        "exec-remote/v1",
    )
    .await;
    let capture = daemon(Script::CaptureCheckout { gated: false }, "exec-remote/v1").await;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().real_path().unwrap();
    let ctx = remote_test_context(&root);
    let workdir = root.join("editor");
    fs::create_dir(&workdir).unwrap();
    let local = start_remote_editor(&ctx, &refused, &workdir);
    refused.wait_for_requests("exec.run", 1).await;
    // Leave the checkout intact, but make the local spawn fail in its workdir.
    fs::remove_dir(workdir).unwrap();
    refused.acceptance_gate().notify_one();
    let failed = terminal(ctx.bash_background(), &local).await;
    assert_eq!(failed.child_pid, None, "{failed:?}");
    assert!(
        failed
            .output_preview
            .contains("failed to spawn bash command"),
        "{failed:?}"
    );

    let logs = start_log_capture(&root);
    let _cap = control_test_capture_wait(&root);
    let job = start_runon(&ctx, &capture);
    assert_warning(&terminal(ctx.bash_background(), &job).await, None);
    assert!(!logs
        .lock()
        .unwrap()
        .iter()
        .any(|line| line.contains("foreground capture wait")));
}

#[tokio::test]
async fn runon_capture_submits_after_cap_and_warns_once() {
    use crate::bash_background::TaskSlot::Foreground;
    let daemon = daemon(Script::CaptureCheckout { gated: true }, "exec-remote/v1").await;
    let dir = tempfile::tempdir().unwrap();
    let ctx = remote_test_context(dir.path());
    let root = dir.path().real_path().unwrap();
    let wait = control_test_capture_wait(&root);
    let local = local_command(&ctx, &root, "session", Foreground, EDIT);
    let logs = start_log_capture(&root);
    let job = start_runon(&ctx, &daemon);
    assert_waiting_for_editor(&wait, &daemon).await;
    wait.expire();
    daemon.wait_for_requests("exec.run", 1).await;

    // Let the editor finish after submission but before the runner reads the
    // checkout. The warning records the overlap even if the copy sees the edit.
    fs::write(root.join(".release-editor"), "").unwrap();
    assert_eq!(
        terminal(ctx.bash_background(), &local).await.exit_code,
        Some(0)
    );
    daemon.acceptance_gate().notify_one();
    let done = terminal(ctx.bash_background(), &job).await;
    assert!(
        done.output_preview.contains("edited before capture"),
        "{done:?}"
    );
    assert_warning(&done, Some("Copied while another command in this checkout was still running (`until test -e .release-editor; do sleep 0.02; done`); its changes may be missing from the job."));
    assert_saved_overlaps(ctx.bash_background(), &job, &[(&local, HOLD)]);
    assert!(logs
        .lock()
        .unwrap()
        .iter()
        .any(|line| line.contains(&local) && line.contains("cap_hit=true")));
}

#[tokio::test]
async fn runon_capture_ignores_background_promoted_other_checkout_and_other_session() {
    use crate::bash_background::TaskSlot::{Background, Foreground};
    let daemon = daemon(Script::CaptureCheckout { gated: false }, "exec-remote/v1").await;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("copy");
    let other = dir.path().join("copy-other");
    fs::create_dir(&root).unwrap();
    fs::create_dir(&other).unwrap();
    let ctx = remote_test_context(&root);
    let root = root.real_path().unwrap();
    let _cap = control_test_capture_wait(&root);
    let background = local_command(&ctx, &root, "session", Background { max: 8 }, HOLD);
    let promoted = local_command(&ctx, &root, "session", Foreground, HOLD);
    ctx.bash_background().promote(&promoted, "session").unwrap();
    let outside = local_command(&ctx, &other, "session", Foreground, HOLD);
    let other_session = local_command(&ctx, &root, "other-session", Foreground, HOLD);
    let logs = start_log_capture(&root);
    let job = start_runon(&ctx, &daemon);
    assert_warning(&terminal(ctx.bash_background(), &job).await, None);
    assert!(!logs
        .lock()
        .unwrap()
        .iter()
        .any(|line| line.contains("foreground capture wait")));
    for cwd in [&root, &other] {
        fs::write(cwd.join(".release-editor"), "").unwrap();
    }
    for id in [background, promoted, outside] {
        terminal(ctx.bash_background(), &id).await;
    }
    wait_for("other session editor to finish", || {
        ctx.bash_background()
            .observed_status(&other_session, "other-session", 0)
            .filter(|snapshot| snapshot.info.status.is_terminal())
    })
    .await;
}

#[tokio::test]
async fn runon_capture_warns_if_overlapping_command_edits_a_copied_file() {
    let command = "printf 'edited during copy\\n' > tracked.txt";
    let done = run_with_overlaps(&[(command, Some("tracked.txt"), true)]).await;
    assert_warning(&done, Some("Copied while another command in this checkout was still running (`printf 'edited during copy\\n' > tracked.txt`); its changes may be missing from the job."));
}

#[tokio::test]
async fn runon_capture_does_not_warn_for_read_only_overlap_that_refreshes_the_index() {
    let done = run_with_overlaps(&[("git status --porcelain", Some(".git/index"), false)]).await;
    assert_warning(&done, None);
}

#[tokio::test]
async fn runon_capture_warns_for_git_status_without_watcher_evidence() {
    let done = run_with_overlaps(&[("git status --porcelain", None, true)]).await;
    assert_warning(&done, Some("Copied while another command in this checkout was still running (`git status --porcelain`); its changes may be missing from the job."));
}

#[tokio::test]
async fn runon_capture_does_not_warn_for_proven_read_only_overlap_without_a_watcher() {
    let done = run_with_overlaps(&[("set -eu; git rev-parse --show-toplevel", None, false)]).await;
    assert_warning(&done, None);
}

#[tokio::test]
async fn runon_capture_warns_for_unmodeled_overlap_without_a_watcher() {
    let done = run_with_overlaps(&[("eval 'printf optional'", None, true)]).await;
    assert_warning(&done, Some("Copied while another command in this checkout was still running (`eval 'printf optional'`); its changes may be missing from the job."));
}

#[tokio::test]
async fn runon_capture_names_only_the_writer_in_a_mixed_overlap() {
    let writer = "printf 'edited during copy\\n' > tracked.txt";
    let done = run_with_overlaps(&[("printf reader", None, false), (writer, None, true)]).await;
    assert_warning(&done, Some("Copied while another command in this checkout was still running (`printf 'edited during copy\\n' > tracked.txt`); its changes may be missing from the job."));
}

#[tokio::test]
async fn runon_capture_warns_for_a_write_through_an_outside_hard_link() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().real_path().unwrap();
    let root = base.join("checkout");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("tracked.txt"), "fixture\n").unwrap();
    // The outside name is the checkout's tracked.txt under a second name, so
    // writing it edits the checkout even though the target is outside. The
    // command names it relative to the checkout so it stays short enough to
    // be saved and shown in full.
    fs::hard_link(root.join("tracked.txt"), base.join("outside")).unwrap();
    let writer = "printf 'edited during copy\\n' > ../outside";
    let done = run_overlaps_in(&root, &[(writer, None, true)]).await;
    assert_eq!(
        fs::read_to_string(root.join("tracked.txt")).unwrap(),
        "edited during copy\n"
    );
    assert_warning(&done, Some(&format!("Copied while another command in this checkout was still running (`{writer}`); its changes may be missing from the job.")));
}

#[tokio::test]
async fn runon_capture_warns_for_a_write_after_parent_traversal_through_a_symlink() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().real_path().unwrap();
    let root = base.join("checkout");
    let subdir = root.join("subdir");
    let outside = base.join("out");
    fs::create_dir_all(&subdir).unwrap();
    fs::create_dir(&outside).unwrap();
    aft_base::test_links::link_dir(&subdir, outside.join("link")).unwrap();

    let writer = "printf hi > ../out/link/../new.txt";
    let done = run_overlaps_in(&root, &[(writer, None, true)]).await;
    assert_eq!(fs::read_to_string(root.join("new.txt")).unwrap(), "hi");
    assert_warning(&done, Some(&format!("Copied while another command in this checkout was still running (`{writer}`); its changes may be missing from the job.")));
}

async fn run_with_overlaps(commands: &[(&str, Option<&str>, bool)]) -> BgTaskSnapshot {
    let dir = tempfile::tempdir().unwrap();
    run_overlaps_in(&dir.path().real_path().unwrap(), commands).await
}

async fn run_overlaps_in(root: &Path, commands: &[(&str, Option<&str>, bool)]) -> BgTaskSnapshot {
    use crate::bash_background::TaskSlot::Foreground;
    let daemon = daemon(Script::CaptureCheckoutThenGate, "exec-remote/v1").await;
    let root = root.to_owned();
    let ctx = remote_test_context(&root);
    let job = start_runon(&ctx, &daemon);
    tokio::time::timeout(Duration::from_secs(30), daemon.output_gate().notified())
        .await
        .expect("runner must read the tracked file before acceptance");
    let mut warned = Vec::new();
    for &(command, observed_path, warns) in commands {
        let capture = observed_path.map(|path| watcher_capture(&root, path));
        let local = test_fixture::with_capture_for_spawn(capture, || {
            local_command(&ctx, &root, "session", Foreground, command)
        });
        let local_done = terminal(ctx.bash_background(), &local).await;
        assert_eq!(local_done.exit_code, Some(0), "{local_done:?}");
        assert_eq!(local_done.changed_files.is_some(), observed_path.is_some());
        if observed_path == Some("tracked.txt") {
            assert_eq!(
                fs::read_to_string(root.join("tracked.txt")).unwrap(),
                "edited during copy\n"
            );
        }
        if warns {
            warned.push((local, command));
        }
    }
    daemon.acceptance_gate().notify_one();
    let done = terminal(ctx.bash_background(), &job).await;
    assert!(
        done.output_preview.lines().any(|line| line == "fixture"),
        "{done:?}"
    );
    if !warned.is_empty() {
        let warned: Vec<_> = warned
            .iter()
            .map(|(id, command)| (id.as_str(), *command))
            .collect();
        assert_saved_overlaps(ctx.bash_background(), &job, &warned);
    }
    done
}

fn watcher_capture(root: &Path, path: &str) -> Arc<Capture> {
    // Feed the watcher journal directly so the shell and acceptance gates
    // don't depend on the operating system's event delivery timing.
    let journal = Arc::new(Journal::default());
    let capture = Capture::begin(
        root.to_owned(),
        journal.clone(),
        crate::config::BashChangedFiles::List,
        true,
        Arc::new(test_fixture::FlushAnswer(true)),
    );
    test_fixture::event(
        &journal,
        root,
        path,
        notify::EventKind::Modify(notify::event::ModifyKind::Data(
            notify::event::DataChange::Content,
        )),
    );
    capture
}

// Tests run in parallel in one process. Had these fixtures shared the default
// storage root, a test that restarts and replays session "session" would load
// a concurrent test's in-flight task and later save its stale copy over that
// task's completed record, dropping fields such as `copy_warning`.
#[test]
fn runon_capture_fixtures_do_not_share_task_storage() {
    let dir = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    let storage = crate::bash_background::task_storage_dir(&remote_test_context(dir.path()));
    assert_ne!(
        storage,
        crate::bash_background::task_storage_dir(&remote_test_context(other.path()))
    );
    // A restarted context for the same project must find the same tasks.
    assert_eq!(
        storage,
        crate::bash_background::task_storage_dir(&restarted_context(dir.path()))
    );
}

#[tokio::test]
async fn runon_capture_warns_with_one_name_and_counts_other_overlapping_tasks() {
    use crate::bash_background::TaskSlot::Foreground;
    let daemon = daemon(Script::CaptureCheckout { gated: true }, "exec-remote/v1").await;
    let dir = tempfile::tempdir().unwrap();
    let ctx = remote_test_context(dir.path());
    let root = dir.path().real_path().unwrap();
    let wait = control_test_capture_wait(&root);
    let first = local_command(&ctx, &root, "session", Foreground, HOLD);
    let job = start_runon(&ctx, &daemon);
    assert_waiting_for_editor(&wait, &daemon).await;
    wait.expire();
    daemon.wait_for_requests("exec.run", 1).await;
    let second_command = "eval 'printf second'";
    let second = local_command(&ctx, &root, "session", Foreground, second_command);
    terminal(ctx.bash_background(), &second).await;
    daemon.acceptance_gate().notify_one();

    let shown = if first < second { HOLD } else { second_command };
    let done = terminal(ctx.bash_background(), &job).await;
    assert_warning(&done, Some(&format!("Copied while another command in this checkout was still running (`{shown}` and 1 more); its changes may be missing from the job.")));
    assert_saved_overlaps(
        ctx.bash_background(),
        &job,
        &[(&first, HOLD), (&second, second_command)],
    );
    fs::write(root.join(".release-editor"), "").unwrap();
    terminal(ctx.bash_background(), &first).await;
}

#[tokio::test]
async fn runon_capture_shortens_a_long_command_on_a_character_boundary() {
    use crate::bash_background::TaskSlot::Foreground;
    let daemon = daemon(Script::CaptureCheckout { gated: true }, "exec-remote/v1").await;
    let dir = tempfile::tempdir().unwrap();
    let ctx = remote_test_context(dir.path());
    let job = start_runon(&ctx, &daemon);
    daemon.wait_for_requests("exec.run", 1).await;
    let command = format!(
        "printf '%s' '{}'\neval 'printf second-line'",
        "é".repeat(100)
    );
    let local = local_command(&ctx, dir.path(), "session", Foreground, &command);
    terminal(ctx.bash_background(), &local).await;
    daemon.acceptance_gate().notify_one();

    let done = terminal(ctx.bash_background(), &job).await;
    let shown = format!("printf '%s' '{}…", "é".repeat(67));
    assert_warning(&done, Some(&format!("Copied while another command in this checkout was still running (`{shown}`); its changes may be missing from the job.")));
    assert_saved_overlaps(ctx.bash_background(), &job, &[(&local, &shown)]);
}

#[tokio::test]
async fn runon_capture_does_not_warn_about_another_runon_in_the_same_checkout() {
    let first = daemon(Script::CaptureCheckout { gated: true }, "exec-remote/v1").await;
    let second = daemon(Script::CaptureCheckout { gated: false }, "exec-remote/v1").await;
    let dir = tempfile::tempdir().unwrap();
    let ctx = remote_test_context(dir.path());
    let _cap = control_test_capture_wait(dir.path());
    let remote = start_foreground_remote(
        &ctx,
        crate::bash_background::RemoteLaunch {
            explicit_runon: true,
            ..launch(first.connection().clone())
        },
        dir.path(),
        "printf first remote",
    );
    first.wait_for_requests("exec.run", 1).await;
    let job = start_runon(&ctx, &second);
    assert_warning(&terminal(ctx.bash_background(), &job).await, None);
    first.acceptance_gate().notify_one();
    assert_warning(&terminal(ctx.bash_background(), &remote).await, None);
}

#[tokio::test]
async fn runon_capture_cancels_a_wait_without_sending_exec_run() {
    use crate::bash_background::TaskSlot::Foreground;
    let daemon = daemon(Script::CaptureCheckout { gated: false }, "exec-remote/v1").await;
    let dir = tempfile::tempdir().unwrap();
    let ctx = remote_test_context(dir.path());
    let local = local_command(&ctx, dir.path(), "session", Foreground, EDIT);
    let wait = control_test_capture_wait(dir.path());
    let job = start_runon(&ctx, &daemon);
    assert_waiting_for_editor(&wait, &daemon).await;
    let registry = ctx.bash_background().clone();
    let done = tokio::task::spawn_blocking(move || registry.kill(&job, "session"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(done.info.status, BgTaskStatus::Killed, "{done:?}");
    assert!(exec_runs(&daemon).is_empty());
    fs::write(dir.path().join(".release-editor"), "").unwrap();
    terminal(ctx.bash_background(), &local).await;
}

#[tokio::test]
async fn runon_launch_logs_send_phases_and_acceptance_capture_time() {
    let daemon = daemon(Script::GatedAcceptance, "exec-remote/v1").await;
    let dir = tempfile::tempdir().unwrap();
    let ctx = remote_test_context(dir.path());
    let capture = Arc::new(Mutex::new(Vec::new()));
    remote_launch_log_captures()
        .lock()
        .unwrap()
        .insert(dir.path().canonicalize().unwrap(), capture.clone());
    let command = "printf runon-diagnostic-command";
    let secret = "runon-diagnostic-secret-value";
    let response = handle_with_policy(
        &ctx,
        Some(launch(daemon.connection().clone())),
        serde_json::json!({
            "command": command,
            "runon": "linux",
            "env": {"DIAGNOSTIC_TOKEN": secret},
        }),
    );
    assert!(response.success, "{response:?}");
    let task_id = response.data["task_id"].as_str().unwrap();
    daemon.wait_for_requests("exec.run", 1).await;
    wait_for(
        "exec.run sent must be logged before the executor accepts",
        || {
            capture
                .lock()
                .unwrap()
                .iter()
                .any(|line| line.contains("runon: exec.run sent "))
                .then_some(())
        },
    )
    .await;
    assert!(!capture
        .lock()
        .unwrap()
        .iter()
        .any(|line| line.contains("runon: remote task accepted ")));
    daemon.acceptance_gate().notify_one();
    wait_for("executor acceptance must be logged", || {
        capture
            .lock()
            .unwrap()
            .iter()
            .any(|line| line.contains("runon: remote task accepted "))
            .then_some(())
    })
    .await;
    let registry = ctx.bash_background().clone();
    let kill_id = task_id.to_string();
    tokio::task::spawn_blocking(move || registry.kill(&kill_id, "session"))
        .await
        .unwrap()
        .unwrap();
    terminal(ctx.bash_background(), task_id).await;
    remote_worker_exited(task_id).await;
    let lines = capture.lock().unwrap().clone();
    let sent: Vec<_> = lines
        .iter()
        .enumerate()
        .filter(|(_, line)| line.contains("runon: exec.run sent "))
        .collect();
    assert_eq!(sent.len(), 1, "{lines:?}");
    let (sent_index, sent) = sent[0];
    assert!(sent.starts_with("INFO "), "{sent}");
    assert!(
        sent.contains(&format!("task_id={task_id} session=session ")),
        "{sent}"
    );
    let (_, timings) = sent.split_once("pre_send_ms=").unwrap();
    let (total, phases) = timings.split_once(" phases=").unwrap();
    let total: u128 = total.parse().unwrap();
    let phases: Vec<_> = phases
        .split(',')
        .map(|phase| {
            let (name, millis) = phase.split_once(':').unwrap();
            (name, millis.parse::<u128>().unwrap())
        })
        .collect();
    for required in [
        "secret_preflight",
        "workdir_return_paths",
        "permission_preflight",
        "sandbox_preflight",
        "changed_files_baseline",
        "workdir_repository_git",
        "cd_snapshot_git",
        "worker_dispatch",
        "connect_route",
        "supports_submission_key",
        "submission_persistence",
        "send",
    ] {
        assert!(
            phases.iter().any(|(name, _)| *name == required),
            "missing {required}: {sent}"
        );
    }
    let phase_total: u128 = phases.iter().map(|(_, millis)| millis).sum();
    assert!(
        phase_total <= total && total - phase_total < phases.len() as u128,
        "{sent}"
    );
    let (accepted_index, accepted) = lines
        .iter()
        .enumerate()
        .find(|(_, line)| line.contains("runon: remote task accepted "))
        .unwrap();
    assert!(sent_index < accepted_index, "{lines:?}");
    assert!(
        accepted.contains(&format!(
            "task_id={task_id} session=session job_id={}",
            id()
        )),
        "{accepted}"
    );
    accepted
        .split_once("capture_ms=")
        .unwrap()
        .1
        .parse::<u128>()
        .unwrap();
    for line in [sent, accepted] {
        assert!(!line.contains(command) && !line.contains(secret), "{line}");
    }
}
