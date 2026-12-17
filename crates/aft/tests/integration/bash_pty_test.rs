use std::fs;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use aft::bash_background::persistence::{
    resolve_task_layout, session_tasks_dir, task_bundle_files, task_paths, write_task, BgMode,
    PersistedTask, TaskPaths, SCHEMA_VERSION,
};
use aft::bash_background::pty_runtime::CompletionCoordinator;
use aft::bash_background::{BgCompletion, BgTaskRegistry, BgTaskStatus};
use serde_json::json;

#[cfg(unix)]
use super::helpers::ReleaseOnDrop;

const SESSION: &str = "pty-phase-1a";

fn registry() -> BgTaskRegistry {
    BgTaskRegistry::new(Arc::new(Mutex::new(None)))
}

fn spawned_paths(storage: &std::path::Path, task_id: &str) -> TaskPaths {
    resolve_task_layout(&session_tasks_dir(storage, SESSION), task_id)
        .unwrap()
        .paths
}

fn pty_completed_print_command(text: &str) -> String {
    format!("printf {text}")
}

fn base_task(
    storage: &std::path::Path,
    project: &std::path::Path,
    task_id: &str,
    mode: BgMode,
    status: BgTaskStatus,
) -> PersistedTask {
    let mut task = PersistedTask::starting(
        task_id.to_string(),
        SESSION.to_string(),
        "true".to_string(),
        project.to_path_buf(),
        Some(project.to_path_buf()),
        Some(30_000),
        true,
        false,
    );
    task.mode = mode;
    if status.is_terminal() {
        task.mark_terminal(status, Some(0), None);
        task.completion_delivered = false;
    } else {
        task.status = status;
        task.child_pid = Some(999_999);
        task.pgid = Some(999_999);
    }
    let paths = task_paths(storage, SESSION, task_id).unwrap();
    write_task(&paths.json, &task).unwrap();
    fs::write(&paths.stdout, b"stdout").unwrap();
    fs::write(&paths.stderr, b"stderr").unwrap();
    fs::write(&paths.pty, b"pty").unwrap();
    task
}

fn wait_for_status(
    registry: &BgTaskRegistry,
    task_id: &str,
    status: BgTaskStatus,
) -> aft::bash_background::registry::BgTaskSnapshot {
    let started = Instant::now();
    loop {
        if let Some(snapshot) = registry.status(task_id, SESSION, None, None, 2048) {
            if snapshot.info.status == status {
                return snapshot;
            }
        }
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "timed out waiting for {status:?}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn wait_for_completion(registry: &BgTaskRegistry, task_id: &str) -> BgCompletion {
    let started = Instant::now();
    loop {
        let completions = registry.drain_completions_for_session(Some(SESSION));
        if let Some(completion) = completions.into_iter().find(|c| c.task_id == task_id) {
            return completion;
        }
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "timed out waiting for completion for {task_id}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(unix)]
#[test]
fn pty_spawn_echo_exit() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let registry = registry();
    let task_id = registry
        .spawn_pty(
            aft::sandbox_spawn::SpawnPlan::Unsandboxed,
            "printf 'hello pty\\n'",
            SESSION.to_string(),
            project.path().to_path_buf(),
            Default::default(),
            aft::bash_background::HardKill::After(Duration::from_secs(30)),
            None,
            storage.path().to_path_buf(),
            10,
            true,
            false,
            Some(project.path().to_path_buf()),
            24,
            80,
        )
        .unwrap();

    let snapshot = wait_for_status(&registry, &task_id, BgTaskStatus::Completed);
    assert_eq!(snapshot.info.mode, BgMode::Pty);
    let output_path = snapshot.output_path.expect("PTY output path");
    assert!(fs::read_to_string(output_path)
        .unwrap()
        .contains("hello pty"));
    assert_eq!(snapshot.stderr_path, None);
}

#[test]
fn pty_replay_reports_fate_unknown_when_its_process_is_gone() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    // `base_task` records pid and process group 999999, which no running
    // process holds, so replay finds the command gone and cannot know how
    // it ended.
    base_task(
        storage.path(),
        project.path(),
        "bash-0000000000000201",
        BgMode::Pty,
        BgTaskStatus::Running,
    );

    let registry = registry();
    registry.replay_session(storage.path(), SESSION).unwrap();
    let snapshot = registry
        .status("bash-0000000000000201", SESSION, None, None, 1024)
        .unwrap();
    assert_eq!(snapshot.info.status, BgTaskStatus::FateUnknown);
    let persisted: PersistedTask = serde_json::from_str(
        &fs::read_to_string(
            task_paths(storage.path(), SESSION, "bash-0000000000000201")
                .unwrap()
                .json,
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(persisted.status, BgTaskStatus::FateUnknown);
    let reason = persisted.status_reason.unwrap_or_default();
    assert!(
        reason.starts_with("task bash-0000000000000201: daemon restarted, process fate unknown"),
        "unexpected reason: {reason}"
    );
}

/// Stops and reaps a test's helper process if the test ends early.
#[cfg(unix)]
struct KillOnDrop(std::process::Child);

#[cfg(unix)]
impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[cfg(unix)]
#[test]
fn pty_replay_stops_a_live_process_and_reports_it_killed() {
    use std::os::unix::process::CommandExt;

    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let task_id = "bash-0000000000000202";
    // A command that outlived AFT's restart: it leads its own process group,
    // as a PTY command does.
    let mut process = KillOnDrop(
        std::process::Command::new("sleep")
            .arg("600")
            .process_group(0)
            .spawn()
            .unwrap(),
    );
    let pid = process.0.id();
    let mut task = base_task(
        storage.path(),
        project.path(),
        task_id,
        BgMode::Pty,
        BgTaskStatus::Running,
    );
    // Replay signals the group only when the saved birth matches its leader.
    task.mark_running(pid, i32::try_from(pid).unwrap());
    write_task(
        &task_paths(storage.path(), SESSION, task_id).unwrap().json,
        &task,
    )
    .unwrap();

    let registry = registry();
    registry.replay_session(storage.path(), SESSION).unwrap();
    let snapshot = registry.status(task_id, SESSION, None, None, 1024).unwrap();
    assert_eq!(snapshot.info.status, BgTaskStatus::Killed);
    let persisted: PersistedTask = serde_json::from_str(
        &fs::read_to_string(task_paths(storage.path(), SESSION, task_id).unwrap().json).unwrap(),
    )
    .unwrap();
    assert_eq!(persisted.status, BgTaskStatus::Killed);
    assert_eq!(
        persisted.status_reason.as_deref(),
        Some("pty_lost_on_bridge_restart")
    );

    // Replay signalled the process; it is this test's child, so reap it.
    let started = Instant::now();
    loop {
        if process.0.try_wait().unwrap().is_some() {
            break;
        }
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "the command was still running after replay reported it killed"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn pty_replay_keeps_terminal_when_already_terminal() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let mut task = base_task(
        storage.path(),
        project.path(),
        "bash-0000000000000202",
        BgMode::Pty,
        BgTaskStatus::Completed,
    );
    task.status_reason = Some("keep-me".to_string());
    write_task(
        &task_paths(storage.path(), SESSION, "bash-0000000000000202")
            .unwrap()
            .json,
        &task,
    )
    .unwrap();

    let registry = registry();
    registry.replay_session(storage.path(), SESSION).unwrap();
    let snapshot = registry
        .status("bash-0000000000000202", SESSION, None, None, 1024)
        .unwrap();
    assert_eq!(snapshot.info.status, BgTaskStatus::Completed);
    let persisted: PersistedTask = serde_json::from_str(
        &fs::read_to_string(
            task_paths(storage.path(), SESSION, "bash-0000000000000202")
                .unwrap()
                .json,
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(persisted.status_reason.as_deref(), Some("keep-me"));
}

#[test]
fn pty_replay_uses_exit_marker_when_present() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    base_task(
        storage.path(),
        project.path(),
        "bash-0000000000000203",
        BgMode::Pty,
        BgTaskStatus::Running,
    );
    let paths = task_paths(storage.path(), SESSION, "bash-0000000000000203").unwrap();
    fs::write(&paths.exit, b"7").unwrap();

    let registry = registry();
    registry.replay_session(storage.path(), SESSION).unwrap();
    let snapshot = registry
        .status("bash-0000000000000203", SESSION, None, None, 1024)
        .unwrap();
    assert_eq!(snapshot.info.status, BgTaskStatus::Failed);
    assert_eq!(snapshot.exit_code, Some(7));
}

#[test]
fn pty_replay_accepts_schema_version_2_as_piped() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let paths = task_paths(storage.path(), SESSION, "bash-0000000000000204").unwrap();
    fs::create_dir_all(&paths.dir).unwrap();
    fs::write(
        &paths.json,
        serde_json::to_vec_pretty(&json!({
            "schema_version": 2,
            "task_id": "bash-0000000000000204",
            "session_id": SESSION,
            "command": "true",
            "workdir": project.path(),
            "project_root": project.path(),
            "status": "completed",
            "started_at": 1,
            "finished_at": 2,
            "duration_ms": 1,
            "timeout_ms": null,
            "exit_code": 0,
            "child_pid": null,
            "pgid": null,
            "completion_delivered": false,
            "notify_on_completion": true,
            "compressed": false,
            "status_reason": null
        }))
        .unwrap(),
    )
    .unwrap();
    fs::write(&paths.stdout, b"ok").unwrap();
    fs::write(&paths.stderr, b"").unwrap();

    let registry = registry();
    registry.replay_session(storage.path(), SESSION).unwrap();
    let snapshot = registry
        .status("bash-0000000000000204", SESSION, None, None, 1024)
        .unwrap();
    assert_eq!(snapshot.info.mode, BgMode::Pipes);
    assert_eq!(snapshot.info.status, BgTaskStatus::Completed);
}

#[cfg(unix)]
#[test]
fn pipes_unaffected_by_pty_changes() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let registry = registry();
    let task_id = registry
        .spawn(
            aft::sandbox_spawn::SpawnPlan::Unsandboxed,
            "test -c /dev/stdin && ! IFS= read -r ignored && printf pipe-ok",
            SESSION.to_string(),
            project.path().to_path_buf(),
            Default::default(),
            aft::bash_background::HardKill::After(Duration::from_secs(30)),
            None,
            storage.path().to_path_buf(),
            10,
            true,
            false,
            Some(project.path().to_path_buf()),
        )
        .unwrap();
    let snapshot = wait_for_status(&registry, &task_id, BgTaskStatus::Completed);
    assert_eq!(snapshot.info.mode, BgMode::Pipes);
    assert!(snapshot.output_path.unwrap().ends_with("stdout"));
    assert!(snapshot.stderr_path.unwrap().ends_with("stderr"));
    assert!(snapshot.output_preview.contains("pipe-ok"));
}

#[cfg(unix)]
#[test]
fn pty_waiter_writes_code_marker_on_natural_exit() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let registry = registry();
    let task_id = registry
        .spawn_pty(
            aft::sandbox_spawn::SpawnPlan::Unsandboxed,
            "exit 3",
            SESSION.to_string(),
            project.path().to_path_buf(),
            Default::default(),
            aft::bash_background::HardKill::After(Duration::from_secs(30)),
            None,
            storage.path().to_path_buf(),
            10,
            true,
            false,
            Some(project.path().to_path_buf()),
            24,
            80,
        )
        .unwrap();
    let snapshot = wait_for_status(&registry, &task_id, BgTaskStatus::Failed);
    assert_eq!(snapshot.exit_code, Some(3));
    assert_eq!(
        fs::read_to_string(spawned_paths(storage.path(), &task_id).exit)
            .unwrap()
            .trim(),
        "3"
    );
}

#[cfg(unix)]
#[test]
fn pty_reader_drains_before_completion_fires() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let registry = registry();
    let task_id = registry
        .spawn_pty(
            aft::sandbox_spawn::SpawnPlan::Unsandboxed,
            "head -c 102400 /dev/zero | tr '\\0' A",
            SESSION.to_string(),
            project.path().to_path_buf(),
            Default::default(),
            aft::bash_background::HardKill::After(Duration::from_secs(30)),
            None,
            storage.path().to_path_buf(),
            10,
            true,
            false,
            Some(project.path().to_path_buf()),
            24,
            80,
        )
        .unwrap();
    let snapshot = wait_for_status(&registry, &task_id, BgTaskStatus::Completed);
    let output = fs::read(snapshot.output_path.unwrap()).unwrap();
    assert!(
        output.len() >= 100 * 1024,
        "PTY output drained only {} bytes",
        output.len()
    );
}

#[test]
fn pty_completion_coordinator_fires_only_when_both_done() {
    let (tx, rx) = crossbeam_channel::bounded(1);
    let coordinator = CompletionCoordinator::new("task".to_string(), SESSION.to_string(), tx);
    coordinator.signal_one_done();
    assert!(rx.recv_timeout(Duration::from_millis(25)).is_err());
    coordinator.signal_one_done();
    rx.recv_timeout(Duration::from_secs(30)).unwrap();
}

#[cfg(unix)]
#[test]
fn pty_watchdog_wake_channel_triggers_immediate_completion() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let wake_ready = project.path().join("wake-ready");
    // Declare after both TempDirs: Rust drops locals in reverse declaration order,
    // so this guard writes the sentinel before either TempDir removes its directory.
    let _release_guard = ReleaseOnDrop::new(wake_ready.clone());
    let registry = registry();
    let task_id = registry.spawn_pty(aft::sandbox_spawn::SpawnPlan::Unsandboxed, "/bin/sh -c 'polls=0; while [ ! -f wake-ready ] && [ \"$polls\" -lt 6000 ]; do sleep 0.01; polls=$((polls + 1)); done; if [ -f wake-ready ]; then printf wake; else printf gate-timeout; fi'", SESSION.to_string(), project.path().to_path_buf(), Default::default(), aft::bash_background::HardKill::After(Duration::from_secs(30)), None, storage.path().to_path_buf(), 10, true, false, Some(project.path().to_path_buf()), 24, 80)
        .unwrap();
    // Start the budget AFTER spawn returns, not before. The watchdog's 500ms
    // periodic-poll clock starts at task registration (during spawn_pty), so the
    // wake-vs-poll race is measured from spawn-completion. Timing from before
    // spawn folded PTY allocation + fork + `/bin/sh` startup into the budget —
    // the heavy, CI-variable cost that flaked this assertion under load.
    let started = Instant::now();
    drop(_release_guard);

    // Do not poll status here: status() calls poll_task directly and can
    // complete PTY tasks without the watchdog. Draining completions observes
    // the completion frame queued by the watchdog thread.
    let completion = wait_for_completion(&registry, &task_id);
    assert_eq!(completion.status, BgTaskStatus::Completed);

    // The command waits for this test to arm it after spawn_pty returns, so the
    // reader/waiter cannot signal before the task is registered. The watchdog
    // records which pass observed the task terminal; asserting on that record
    // proves the wake channel beat the 500 ms periodic poll without racing a
    // contended runner's scheduler on the wall clock (the earlier 450 ms bound
    // failed on a loaded Linux CI runner with the mechanism intact). The
    // elapsed bound that remains is liveness only.
    assert_eq!(
        registry.completion_pass_cause(&task_id),
        Some(aft::bash_background::WatchdogPassCause::Wake),
        "completion must be observed by a wake-channel pass, not the periodic ticker"
    );
    assert!(started.elapsed() < Duration::from_secs(30));
}

#[test]
fn pty_task_bundle_files_includes_pty_spill() {
    let storage = tempfile::tempdir().unwrap();
    let paths = task_paths(storage.path(), SESSION, "bash-0000000000000205").unwrap();
    let files = task_bundle_files(&paths);
    assert!(files.iter().any(|path| path == &paths.pty));
}

#[test]
fn pty_v2_task_rehydrates_then_upgrades_to_current_schema_on_next_persist() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let paths = task_paths(storage.path(), SESSION, "bash-0000000000000206").unwrap();
    fs::create_dir_all(&paths.dir).unwrap();
    fs::write(
        &paths.json,
        serde_json::to_vec_pretty(&json!({
            "schema_version": 2,
            "task_id": "bash-0000000000000206",
            "session_id": SESSION,
            "command": "true",
            "mode": "pty",
            "workdir": project.path(),
            "project_root": project.path(),
            "status": "completed",
            "started_at": 1,
            "finished_at": 2,
            "duration_ms": 1,
            "timeout_ms": null,
            "exit_code": 0,
            "child_pid": null,
            "pgid": null,
            "completion_delivered": false,
            "notify_on_completion": true,
            "compressed": false,
            "status_reason": null
        }))
        .unwrap(),
    )
    .unwrap();
    fs::write(&paths.pty, b"done").unwrap();

    let registry = registry();
    registry.replay_session(storage.path(), SESSION).unwrap();
    let before: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&paths.json).unwrap()).unwrap();
    assert_eq!(before["schema_version"], 2);
    let acked =
        registry.ack_completions_for_session(Some(SESSION), &["bash-0000000000000206".to_string()]);
    assert_eq!(acked, vec!["bash-0000000000000206".to_string()]);
    let after: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&paths.json).unwrap()).unwrap();
    assert_eq!(after["schema_version"], SCHEMA_VERSION);
}

fn spawn_pty_task(
    registry: &BgTaskRegistry,
    storage: &std::path::Path,
    project: &std::path::Path,
    command: &str,
    timeout: Duration,
) -> String {
    spawn_pty_with_hard_kill(
        registry,
        storage,
        project,
        command,
        aft::bash_background::HardKill::After(timeout),
    )
}

fn spawn_pty_with_hard_kill(
    registry: &BgTaskRegistry,
    storage: &std::path::Path,
    project: &std::path::Path,
    command: &str,
    hard_kill: aft::bash_background::HardKill,
) -> String {
    registry
        .spawn_pty(
            aft::sandbox_spawn::SpawnPlan::Unsandboxed,
            command,
            SESSION.to_string(),
            project.to_path_buf(),
            Default::default(),
            hard_kill,
            None,
            storage.to_path_buf(),
            32,
            true,
            false,
            Some(project.to_path_buf()),
            24,
            80,
        )
        .unwrap()
}

fn read_pty_until(path: &std::path::Path, needle: &str, timeout: Duration) -> String {
    let started = Instant::now();
    loop {
        let output = fs::read_to_string(path).unwrap_or_default();
        if output.contains(needle) {
            return output;
        }
        assert!(
            started.elapsed() < timeout,
            "timed out waiting for {needle:?}; last output: {output:?}"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[cfg(unix)]
#[test]
fn pty_write_to_cat() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let ctx = aft::context::AppContext::new(
        Box::new(aft::parser::TreeSitterProvider::new()),
        aft::config::Config {
            project_root: Some(project.path().to_path_buf()),
            storage_dir: Some(storage.path().to_path_buf()),
            ..Default::default()
        },
    )
    .with_test_checkpoint_store();
    let registry = ctx.bash_background();
    let task_id = spawn_pty_with_hard_kill(
        &registry,
        storage.path(),
        project.path(),
        "cat",
        aft::bash_background::HardKill::Default,
    );
    let paths = spawned_paths(storage.path(), &task_id);

    let request = aft::protocol::RawRequest {
        id: "write-cat".into(),
        command: "bash_write".into(),
        lsp_hints: None,
        session_id: Some(SESSION.into()),
        params: serde_json::json!({"task_id":task_id,"input":"hello\n"}),
    };
    let response = aft::commands::bash_write::handle(&request, &ctx);
    assert!(response.success, "{response:?}");
    assert_eq!(response.data["bytes_written"], 6);
    let output = read_pty_until(&paths.pty, "hello", Duration::from_secs(30));
    assert!(output.contains("hello"));
    registry.kill(&task_id, SESSION).unwrap();
    wait_for_status(&registry, &task_id, BgTaskStatus::Killed);
}

#[cfg(unix)]
#[test]
fn pty_interactive_shell_keeps_terminal_stdin() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let ctx = aft::context::AppContext::new(
        Box::new(aft::parser::TreeSitterProvider::new()),
        aft::config::Config {
            project_root: Some(project.path().to_path_buf()),
            storage_dir: Some(storage.path().to_path_buf()),
            ..Default::default()
        },
    )
    .with_test_checkpoint_store();
    let registry = ctx.bash_background();
    let task_id = spawn_pty_with_hard_kill(
        registry,
        storage.path(),
        project.path(),
        "test -t 0 && printf 'tty-%s\\n' present; /bin/bash --noprofile --norc -i",
        aft::bash_background::HardKill::Default,
    );
    let paths = spawned_paths(storage.path(), &task_id);
    read_pty_until(&paths.pty, "tty-present", Duration::from_secs(30));
    let request = aft::protocol::RawRequest {
        id: "interactive-input".into(),
        command: "bash_write".into(),
        lsp_hints: None,
        session_id: Some(SESSION.into()),
        params: serde_json::json!({"task_id":task_id,"input":"printf 'interactive-%s\\n' ok\nexit\n"}),
    };
    let response = aft::commands::bash_write::handle(&request, &ctx);
    assert!(response.success, "{response:?}");
    // The output token is not present verbatim in the echoed input command.
    read_pty_until(&paths.pty, "interactive-ok", Duration::from_secs(30));
    wait_for_status(registry, &task_id, BgTaskStatus::Completed);
}

#[cfg(windows)]
#[test]
fn windows_piped_stdin_remains_eof_without_bootstrap_gate() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let registry = registry();
    let task_id = registry
        .spawn(
            aft::sandbox_spawn::SpawnPlan::Unsandboxed,
            "if IFS= read -r line; then exit 42; fi; printf stdin-eof",
            SESSION.into(),
            project.path().to_path_buf(),
            Default::default(),
            aft::bash_background::HardKill::After(Duration::from_secs(30)),
            None,
            storage.path().to_path_buf(),
            10,
            true,
            false,
            Some(project.path().to_path_buf()),
        )
        .unwrap();
    let snapshot = wait_for_status(&registry, &task_id, BgTaskStatus::Completed);
    assert!(
        snapshot.output_preview.contains("stdin-eof"),
        "{snapshot:?}"
    );
}

#[cfg(windows)]
#[test]
fn pty_write_to_cmd_dir() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let registry = registry();
    let task_id = spawn_pty_task(
        &registry,
        storage.path(),
        project.path(),
        "cmd.exe",
        Duration::from_secs(30),
    );
    let paths = spawned_paths(storage.path(), &task_id);

    registry
        .write_pty(&task_id, SESSION, b"dir & exit\r\n")
        .unwrap();
    let output = read_pty_until(&paths.pty, "Directory of", Duration::from_secs(5));
    assert!(output.contains("Directory of"));
    wait_for_status(&registry, &task_id, BgTaskStatus::Completed);
}

#[test]
fn pty_write_python_repl_round_trip() {
    let python = if std::process::Command::new("python3")
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success())
    {
        "python3 -q"
    } else if std::process::Command::new("python")
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success())
    {
        "python -q"
    } else {
        eprintln!("skipping: python not found");
        return;
    };
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let registry = registry();
    let task_id = spawn_pty_task(
        &registry,
        storage.path(),
        project.path(),
        python,
        Duration::from_secs(30),
    );
    let paths = spawned_paths(storage.path(), &task_id);

    // Barrier: require a successful version probe before spawning because Windows app
    // execution aliases start successfully but exit without Python. Then wait for the REPL
    // prompt before writing. On cold Windows CI runners shell + python startup can exceed
    // 5s, and measuring the read deadline from the write (issued before the REPL exists)
    // flaked two release runs. `-q` suppresses the banner, so the prompt is the first thing
    // the REPL prints.
    read_pty_until(&paths.pty, ">>>", Duration::from_secs(30));
    registry
        .write_pty(&task_id, SESSION, b"print('pty-repl-ok')\n")
        .unwrap();
    let output = read_pty_until(&paths.pty, "pty-repl-ok", Duration::from_secs(10));
    assert!(output.contains("pty-repl-ok"));
    registry.kill(&task_id, SESSION).unwrap();
    wait_for_status(&registry, &task_id, BgTaskStatus::Killed);
}

#[test]
fn pty_write_non_pty_task() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let registry = registry();
    let task_id = registry
        .spawn(
            aft::sandbox_spawn::SpawnPlan::Unsandboxed,
            "sleep 1",
            SESSION.to_string(),
            project.path().to_path_buf(),
            Default::default(),
            aft::bash_background::HardKill::After(Duration::from_secs(30)),
            None,
            storage.path().to_path_buf(),
            32,
            true,
            false,
            Some(project.path().to_path_buf()),
        )
        .unwrap();

    assert_eq!(
        registry.write_pty(&task_id, SESSION, b"hello").unwrap_err(),
        "task_not_pty"
    );
    let _ = registry.kill(&task_id, SESSION);
}

#[test]
fn pty_write_exited_task() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let registry = registry();
    let task_id = spawn_pty_task(
        &registry,
        storage.path(),
        project.path(),
        &pty_completed_print_command("done"),
        Duration::from_secs(30),
    );
    wait_for_status(&registry, &task_id, BgTaskStatus::Completed);

    assert_eq!(
        registry.write_pty(&task_id, SESSION, b"hello").unwrap_err(),
        "task_exited"
    );
}

#[test]
fn pty_write_too_large() {
    use aft::config::Config;
    use aft::context::AppContext;
    use aft::parser::TreeSitterProvider;
    use aft::protocol::RawRequest;

    let project = tempfile::tempdir().unwrap();
    let ctx = AppContext::new(
        Box::new(TreeSitterProvider::new()),
        crate::context_storage::isolate(Config {
            project_root: Some(project.path().to_path_buf()),
            experimental_bash_background: true,
            storage_dir: Some(project.path().join("storage")),
            ..Config::default()
        }),
    )
    .with_test_checkpoint_store();
    let req: RawRequest = serde_json::from_value(json!({
        "id": "write-large",
        "command": "bash_write",
        "params": { "task_id": "missing", "input": "x".repeat(1_048_577) }
    }))
    .unwrap();

    let response = aft::commands::bash_write::handle(&req, &ctx);
    assert!(!response.success);
    assert_eq!(response.data["code"], "input_too_large");
}

#[test]
fn pty_true_implies_background() {
    use aft::config::Config;
    use aft::context::AppContext;
    use aft::parser::TreeSitterProvider;
    use aft::protocol::RawRequest;

    let project = tempfile::tempdir().unwrap();
    let ctx = AppContext::new(
        Box::new(TreeSitterProvider::new()),
        crate::context_storage::isolate(Config {
            project_root: Some(project.path().to_path_buf()),
            experimental_bash_background: true,
            storage_dir: Some(project.path().join("storage")),
            ..Config::default()
        }),
    )
    .with_test_checkpoint_store();
    let req: RawRequest = serde_json::from_value(json!({
        "id": "pty-implies-bg",
        "command": "bash",
        "params": { "command": "printf hi", "pty": true }
    }))
    .unwrap();

    let response = aft::commands::bash::handle(&req, &ctx);
    assert!(
        response.success,
        "pty:true should imply background: {response:?}"
    );
    assert!(
        matches!(
            response.data["status"].as_str(),
            Some("running" | "completed" | "failed" | "killed" | "timed_out" | "fate_unknown")
        ),
        "unexpected spawn status: {response:?}"
    );
    assert_eq!(response.data["mode"], "pty");
}

#[test]
fn pty_status_output_mode_validation() {
    use aft::config::Config;
    use aft::context::AppContext;
    use aft::parser::TreeSitterProvider;
    use aft::protocol::RawRequest;

    let ctx = AppContext::new(
        Box::new(TreeSitterProvider::new()),
        crate::context_storage::isolate(Config::default()),
    )
    .with_test_checkpoint_store();
    let req: RawRequest = serde_json::from_value(json!({
        "id": "bad-output-mode",
        "command": "bash_status",
        "params": { "task_id": "missing", "output_mode": "ansi" }
    }))
    .unwrap();

    let response = aft::commands::bash_status::handle(&req, &ctx);
    assert!(!response.success);
    assert_eq!(response.data["code"], "invalid_request");
}

#[test]
fn pty_status_accepts_output_modes() {
    use aft::config::Config;
    use aft::context::AppContext;
    use aft::parser::TreeSitterProvider;
    use aft::protocol::RawRequest;

    let ctx = AppContext::new(
        Box::new(TreeSitterProvider::new()),
        crate::context_storage::isolate(Config::default()),
    )
    .with_test_checkpoint_store();
    for output_mode in ["screen", "raw", "both"] {
        let req: RawRequest = serde_json::from_value(json!({
            "id": format!("mode-{output_mode}"),
            "command": "bash_status",
            "params": { "task_id": "missing", "output_mode": output_mode }
        }))
        .unwrap();
        let response = aft::commands::bash_status::handle(&req, &ctx);
        assert!(!response.success);
        assert_eq!(response.data["code"], "task_not_found");
    }
}

#[cfg(unix)]
#[test]
fn pty_kill_terminates_sighup_ignoring_cat() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let registry = registry();
    let task_id = spawn_pty_task(
        &registry,
        storage.path(),
        project.path(),
        "trap '' TERM HUP; cat",
        Duration::from_secs(30),
    );

    let killed = registry.kill(&task_id, SESSION).unwrap();
    // The reply reports Killing while the TERM grace runs, or Killed when the
    // watchdog escalated and reaped the child before the reply was built (a
    // slow CI runner); both mean the kill was accepted. The wait below is the
    // real assertion.
    assert!(
        matches!(
            killed.info.status,
            BgTaskStatus::Killing | BgTaskStatus::Killed
        ),
        "unexpected kill status {:?}",
        killed.info.status
    );
    wait_for_status(&registry, &task_id, BgTaskStatus::Killed);
}

#[cfg(windows)]
#[test]
fn pty_kill_terminates_pwsh_infinite_loop() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let registry = registry();
    let task_id = spawn_pty_task(
        &registry,
        storage.path(),
        project.path(),
        "pwsh -NoProfile -Command 'while ($true) { Start-Sleep -Milliseconds 100 }'",
        Duration::from_secs(30),
    );

    registry.kill(&task_id, SESSION).unwrap();
    wait_for_status(&registry, &task_id, BgTaskStatus::Killed);
}

#[cfg(windows)]
#[test]
fn pty_kill_terminates_pwsh_infinite_loop_within_bounded_time() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let registry = registry();
    let task_id = spawn_pty_task(
        &registry,
        storage.path(),
        project.path(),
        "pwsh -NoProfile -Command 'while ($true) { Start-Sleep -Milliseconds 100 }'",
        Duration::from_secs(30),
    );

    let started = Instant::now();
    registry.kill(&task_id, SESSION).unwrap();
    wait_for_status(&registry, &task_id, BgTaskStatus::Killed);
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "Windows PTY kill did not reach terminal status within bounded time"
    );
}

// The kill-marker invariant is covered on Unix; the Windows kill path is
// covered separately by pty_kill_terminates_pwsh_infinite_loop.
#[cfg_attr(
    windows,
    ignore = "POSIX-only harness (`cat`); Unix covers the invariant"
)]
#[test]
fn pty_waiter_writes_killed_marker_on_kill_via_killer_kill() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let registry = registry();
    let task_id = spawn_pty_task(
        &registry,
        storage.path(),
        project.path(),
        "cat",
        Duration::from_secs(30),
    );

    registry.kill(&task_id, SESSION).unwrap();
    wait_for_status(&registry, &task_id, BgTaskStatus::Killed);
    let marker = fs::read_to_string(spawned_paths(storage.path(), &task_id).exit).unwrap();
    assert_eq!(marker.trim(), "killed");
}

// POSIX-only harness: spawns `cat`. Skip on Windows; Unix covers the invariant.
#[cfg_attr(
    windows,
    ignore = "POSIX-only harness (`cat`); Unix covers the invariant"
)]
#[test]
fn pty_kill_with_clones_outstanding_still_terminates() {
    check_pty_kill_with_clones("cat", false);
}

#[cfg(unix)]
#[test]
fn pty_kill_with_clones_outstanding_still_terminates_after_cat_reads() {
    check_pty_kill_with_clones("stty -echo && printf 'cat-ready\\n' && exec cat", true);
}

fn check_pty_kill_with_clones(command: &str, wait_for_cat: bool) {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let registry = registry();
    let task_id = spawn_pty_task(
        &registry,
        storage.path(),
        project.path(),
        command,
        Duration::from_secs(30),
    );

    let paths = || spawned_paths(storage.path(), &task_id);
    if wait_for_cat {
        read_pty_until(&paths().pty, "cat-ready", Duration::from_secs(5));
    }
    let write = registry.write_pty(&task_id, SESSION, b"keep-clones-busy\n");
    if wait_for_cat && write.is_ok() {
        // The shell disabled terminal echo before printing readiness, so only
        // cat reading the line can put this string in the capture.
        read_pty_until(&paths().pty, "keep-clones-busy", Duration::from_secs(5));
    }
    let kill = registry.kill(&task_id, SESSION);
    let started = Instant::now();
    let last = loop {
        let last = registry.status(&task_id, SESSION, None, None, 2048);
        if write.is_ok()
            && kill.is_ok()
            && last
                .as_ref()
                .is_some_and(|snapshot| snapshot.info.status == BgTaskStatus::Killed)
            && started.elapsed() < Duration::from_secs(2)
        {
            return;
        }
        if write.is_err()
            || kill.is_err()
            || last
                .as_ref()
                .is_some_and(|snapshot| snapshot.info.status.is_terminal())
            || started.elapsed() >= Duration::from_secs(2)
        {
            break last;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let paths = paths();
    let birth = fs::read(&paths.json)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<PersistedTask>(&bytes).ok())
        .map(|task| (task.pgid, task.child_start_time_ms));
    let marker = fs::read_to_string(paths.exit);
    let transcript = fs::read_to_string(paths.pty);
    panic!(
        "expected Killed within 2s of kill reply; write={write:?}; kill={kill:?}; \
         last={last:?}; persisted (pgid, start_ms)={birth:?}; \
         exit marker={marker:?}; transcript={transcript:?}"
    );
}

#[test]
fn pty_timeout_kill_finalizes_as_timed_out_not_killed() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let registry = registry();
    let task_id = spawn_pty_task(
        &registry,
        storage.path(),
        project.path(),
        "sleep 5",
        Duration::from_millis(100),
    );

    let snapshot = wait_for_status(&registry, &task_id, BgTaskStatus::TimedOut);
    assert_eq!(snapshot.exit_code, Some(124));
}

// POSIX-only harness: spawns `printf`, not a Windows command. Skip on Windows;
// the snapshot/preview invariant is covered on Unix.
#[cfg_attr(
    windows,
    ignore = "POSIX-only harness (`printf`); Unix covers the invariant"
)]
#[test]
fn pty_status_snapshot_skips_preview_and_uses_pty_path() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let registry = registry();
    let task_id = spawn_pty_task(
        &registry,
        storage.path(),
        project.path(),
        "printf preview",
        Duration::from_secs(30),
    );

    let snapshot = wait_for_status(&registry, &task_id, BgTaskStatus::Completed);
    assert_eq!(snapshot.info.mode, BgMode::Pty);
    assert_eq!(snapshot.output_preview, "");
    assert!(!snapshot.output_truncated);
    assert!(snapshot.output_path.unwrap().ends_with("pty"));
    assert_eq!(snapshot.stderr_path, None);
}

// POSIX-only harness: spawns `printf`. Skip on Windows; Unix covers the invariant.
#[cfg_attr(
    windows,
    ignore = "POSIX-only harness (`printf`); Unix covers the invariant"
)]
#[test]
fn pty_completion_preview_is_empty() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let registry = registry();
    let task_id = spawn_pty_task(
        &registry,
        storage.path(),
        project.path(),
        "printf completion",
        Duration::from_secs(30),
    );
    wait_for_status(&registry, &task_id, BgTaskStatus::Completed);

    let completion = wait_for_completion(&registry, &task_id);
    assert_eq!(completion.output_preview, "");
    assert!(!completion.output_truncated);
}

// POSIX-only harness: spawns `printf`. Skip on Windows; Unix covers the invariant.
#[cfg_attr(
    windows,
    ignore = "POSIX-only harness (`printf`); Unix covers the invariant"
)]
#[test]
fn pty_completion_token_counts_returns_skipped_sentinel() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let registry = registry();
    let task_id = spawn_pty_task(
        &registry,
        storage.path(),
        project.path(),
        "printf tokens",
        Duration::from_secs(30),
    );
    wait_for_status(&registry, &task_id, BgTaskStatus::Completed);

    let completion = wait_for_completion(&registry, &task_id);
    assert_eq!(completion.original_tokens, None);
    assert_eq!(completion.compressed_tokens, None);
    assert!(completion.tokens_skipped);
}

// POSIX-only harness: spawns `printf`. Skip on Windows; Unix covers the invariant.
#[cfg_attr(
    windows,
    ignore = "POSIX-only harness (`printf`); Unix covers the invariant"
)]
#[test]
fn pty_parallel_smoke_10_tasks() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let registry = registry();
    let mut task_ids = Vec::new();
    for index in 0..10 {
        task_ids.push(spawn_pty_task(
            &registry,
            storage.path(),
            project.path(),
            &format!("printf pty-{index}"),
            Duration::from_secs(30),
        ));
    }

    for task_id in task_ids {
        let snapshot = wait_for_status(&registry, &task_id, BgTaskStatus::Completed);
        let output = fs::read_to_string(snapshot.output_path.unwrap()).unwrap();
        assert!(output.contains("pty-"));
    }
}

#[cfg(windows)]
#[test]
fn pty_windows_wrapper_script_runs_utf8_command() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let registry = registry();
    let task_id = spawn_pty_task(
        &registry,
        storage.path(),
        project.path(),
        "echo café-東京",
        Duration::from_secs(30),
    );

    let snapshot = wait_for_status(&registry, &task_id, BgTaskStatus::Completed);
    let output = fs::read_to_string(snapshot.output_path.unwrap()).unwrap();
    assert!(output.contains("café-東京"), "output: {output:?}");
}
