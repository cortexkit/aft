//! The plugins attach `worker_session: true` next to `session_id` on every
//! request from a delegated worker (subagent) session. A worker cannot be
//! woken once its turn ends, so the engine must never promise it a completion
//! reminder. These tests send the flag the way the plugins do over the
//! standalone protocol and check the bash hand-off text each role gets. (The
//! role on a `tool_call` envelope is covered by the repeat-breaker tests: a
//! standalone `tool_call` bash returns the bare spawn reply, without a
//! hand-off text.)

use std::time::Duration;

use serde_json::{json, Value};

use crate::test_helpers::AftProcess;

const SESSION: &str = "worker-session-test";

fn background_bash_params(project: &std::path::Path) -> Value {
    json!({
        "command": "sleep 5",
        "workdir": project,
        "background": true,
        "notify_on_completion": true,
        "foreground_orchestrate": true,
    })
}

/// A raw `bash` request, as the Pi plugin and the OpenCode plugin in
/// standalone mode send it: the arguments nested under `params`, the role at
/// the top level beside `session_id`.
fn raw_bash_launch_text(aft: &mut AftProcess, project: &std::path::Path, worker: bool) -> String {
    let mut request = json!({
        "id": format!("raw-bash-worker-{worker}"),
        "command": "bash",
        "session_id": SESSION,
        "params": background_bash_params(project),
    });
    if worker {
        request["worker_session"] = json!(true);
    }
    let response = aft.send_with_timeout(&request.to_string(), Duration::from_secs(10));
    assert_eq!(response["success"], true, "raw bash: {response:?}");
    let task_id = response["task_id"].as_str().unwrap_or_default().to_string();
    kill(aft, &task_id);
    response["output"].as_str().unwrap_or_default().to_string()
}

fn kill(aft: &mut AftProcess, task_id: &str) {
    if task_id.is_empty() {
        return;
    }
    let _ = aft.send_with_timeout(
        &json!({
            "id": format!("kill-{task_id}"),
            "command": "bash_kill",
            "session_id": SESSION,
            "task_id": task_id,
        })
        .to_string(),
        Duration::from_secs(10),
    );
}

fn assert_worker_hand_off(label: &str, text: &str) {
    assert!(
        text.contains("Background task started") && text.contains("won't wake you"),
        "{label}: a worker must be told the task won't wake it: {text:?}"
    );
    assert!(
        !text.contains("completion reminder"),
        "{label}: a worker must not be promised a completion reminder: {text:?}"
    );
    // The task's own kill deadline is named, apart from any wait on it.
    assert!(
        text.contains("AFT kills this task at ")
            && text.contains(
                "when it has run 30 minutes (its current deadline). Keep watching to extend it"
            ),
        "{label}: a worker must be told the task's kill deadline: {text:?}"
    );
}

fn assert_primary_hand_off(label: &str, text: &str) {
    assert!(
        text.contains("A completion reminder will be delivered automatically"),
        "{label}: a primary keeps the completion-reminder text: {text:?}"
    );
    assert!(
        text.contains("AFT kills this task at ")
            && text.contains("when it has run 30 minutes (its default background limit) unless you pass a longer `timeout`"),
        "{label}: a primary must be told the task's kill deadline: {text:?}"
    );
}

#[test]
fn worker_role_reaches_the_bash_hand_off_text_over_standalone() {
    let project = tempfile::tempdir().expect("worker session project");
    let mut aft = AftProcess::spawn();
    aft.configure(project.path());

    assert_worker_hand_off(
        "raw bash",
        &raw_bash_launch_text(&mut aft, project.path(), true),
    );
    assert_primary_hand_off(
        "raw bash",
        &raw_bash_launch_text(&mut aft, project.path(), false),
    );
    assert!(aft.shutdown().success());
}

/// Worker wait limit used by the tests below: `bash.worker_wait_max_ms`
/// refuses values under a minute, so the engine process gets the test-only
/// override instead.
const WORKER_LIMIT_MS: &str = "1500";

fn spawn_with_worker_limit() -> AftProcess {
    AftProcess::spawn_with_env(&[(
        "AFT_TEST_WORKER_WAIT_MAX_MS",
        std::ffi::OsStr::new(WORKER_LIMIT_MS),
    )])
}

/// A foreground `bash` request as the plugins send it, with the role beside
/// `session_id` for a worker.
fn foreground_bash(
    aft: &mut AftProcess,
    id: &str,
    params: Value,
    worker: bool,
) -> (Value, Duration) {
    let mut request = json!({
        "id": id,
        "command": "bash",
        "session_id": SESSION,
        "params": params,
    });
    if worker {
        request["worker_session"] = json!(true);
    }
    let started = std::time::Instant::now();
    let response = aft.send_with_timeout(&request.to_string(), Duration::from_secs(20));
    (response, started.elapsed())
}

#[cfg(unix)]
#[test]
fn managed_chat_standalone_removes_inherited_and_requested_mark() {
    let project = tempfile::tempdir().unwrap();
    let mut aft = AftProcess::spawn_with_env(&[(
        "CORTEXKIT_MANAGED_CHAT",
        std::ffi::OsStr::new("inherited"),
    )]);
    aft.configure(project.path());
    let (result, _) = foreground_bash(
        &mut aft,
        "standalone-mark",
        json!({
            "command": "printf 'mark=%s\\n' \"${CORTEXKIT_MANAGED_CHAT-unset}\"",
            "env": {"CORTEXKIT_MANAGED_CHAT": "fake"},
            "timeout": 5000, "foreground_orchestrate": true, "wait": true,
        }),
        true,
    );
    assert_eq!(result["exit_code"], 0, "{result:?}");
    assert!(
        result["output"]
            .as_str()
            .unwrap()
            .lines()
            .any(|line| line == "mark=unset"),
        "{result:?}"
    );
    assert!(aft.shutdown().success());
}

#[cfg(unix)]
#[test]
fn worker_shell_shims_refuse_subprocesses_but_leave_the_head_path_alone() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    // Use the system yes and head for the unshimmed control. An unrelated
    // temporary PATH entry is not an executable grant in the strict sandbox.
    let inherited_path = std::env::var_os("PATH").unwrap_or_default();
    let path = std::env::join_paths(
        [std::path::PathBuf::from("/usr/bin"), "/bin".into()]
            .into_iter()
            .chain(std::env::split_paths(&inherited_path)),
    )
    .unwrap();
    let mut aft = AftProcess::spawn_with_env(&[("PATH", path.as_os_str())]);
    let configure = aft.send(
        &json!({
            "id": "shim-config", "command": "configure", "harness": "opencode",
            "project_root": project.path(), "storage_dir": storage.path(),
            "config": crate::test_helpers::user_config(json!({
                "sandbox": { "profile": { "head": "strict" } }
            })),
        })
        .to_string(),
    );
    assert_eq!(configure["success"], true, "{configure:?}");

    // Verify lookup before spawning so even a broken shim never launches real
    // yes or stress. Python bounds each child; AFT's timeout kills the task's
    // process group if Python, Bash, or a descendant fails to exit.
    let command = r#"python3 -c 'import os, pathlib, shutil, subprocess
for name in ("yes", "stress"):
    found = shutil.which(name)
    first = pathlib.Path(os.environ["PATH"].split(os.pathsep)[0])
    assert first.parts[-2:] == ("shims", "worker") and found == str(first / name), found
    result = subprocess.run([name], timeout=2, capture_output=True, text=True)
    assert result.returncode == 1 and not result.stdout, result
    print(result.stderr, end="")'"#;
    let (worker, _) = foreground_bash(
        &mut aft,
        "worker-shims",
        json!({ "command": command, "timeout": 5000, "foreground_orchestrate": true,
                "wait": true, "compressed": false }),
        true,
    );
    assert_eq!(worker["exit_code"], 0, "{worker:?}");
    let output = worker["output"].as_str().unwrap();
    for name in ["yes", "stress"] {
        let line = format!("{name} is refused in worker shells: synthetic CPU load is not allowed. Prove timing with a paused clock or an awaited event instead.");
        assert!(output.lines().any(|actual| actual == line), "{worker:?}");
    }

    let (head, _) = foreground_bash(
        &mut aft,
        "head-unshimmed",
        json!({ "command": "yes | head -1", "timeout": 5000, "foreground_orchestrate": true,
                "wait": true, "compressed": false }),
        false,
    );
    assert_eq!(head["exit_code"], 0, "{head:?}");
    let stdout = std::fs::read_to_string(head["output_path"].as_str().unwrap()).unwrap();
    assert_eq!(stdout, "y\n", "{head:?}");
    assert!(aft.shutdown().success());
}

fn status_of(aft: &mut AftProcess, task_id: &str) -> Value {
    aft.send_with_timeout(
        &json!({
            "id": format!("status-{task_id}"),
            "command": "bash_status",
            "session_id": SESSION,
            "worker_session": true,
            "task_id": task_id,
        })
        .to_string(),
        Duration::from_secs(10),
    )
}

/// Shell startup can outlast the worker limit, so read command output from the
/// promoted task instead of requiring it in the detach reply.
fn wait_for_worker_output(aft: &mut AftProcess, task_id: &str) -> Value {
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        let status = status_of(aft, task_id);
        let has_started = status["output_preview"]
            .as_str()
            .unwrap_or_default()
            .contains("started");
        if status["success"] != true
            || status["status"] != "running"
            || has_started
            || std::time::Instant::now() >= deadline
        {
            return status;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The reply a caller gets when its blocking call reaches the configured wait
/// limit: the call returns, the command keeps running in the background (it
/// is not killed), and the reply names the task, how long it ran and its
/// output so far.
fn assert_detached_at_limit(
    aft: &mut AftProcess,
    label: &str,
    response: &Value,
    elapsed: Duration,
    main_session: bool,
) {
    assert_eq!(response["success"], true, "{label}: {response:?}");
    assert_eq!(response["status"], "running", "{label}: {response:?}");
    assert!(
        elapsed >= Duration::from_millis(1_400) && elapsed < Duration::from_secs(15),
        "{label}: the call must return at the 1.5s limit, took {elapsed:?}"
    );
    let task_id = response["task_id"].as_str().expect("task id").to_string();
    let text = response["output"].as_str().unwrap_or_default();
    assert!(text.contains(&task_id), "{label}: {text:?}");
    assert!(text.contains("It has run for"), "{label}: {text:?}");
    assert!(text.contains("bash_kill"), "{label}: {text:?}");
    if main_session {
        assert!(
            text.contains(&format!(
                "The wait ended; the command is still running in the background as {task_id}."
            )),
            "{label}: {text:?}"
        );
        assert!(
            text.contains("A completion notice will bring the result."),
            "{label}: {text:?}"
        );
    } else {
        assert!(
            text.contains(&format!("The command is still running after 1.5s, so it now runs in the background as {task_id}; it was not killed.")),
            "{label}: {text:?}"
        );
        assert!(
            text.contains("It won't wake you when it finishes. Wait for it again to keep waiting"),
            "{label}: {text:?}"
        );
        assert!(
            !text.contains("even after you end your turn"),
            "{label}: {text:?}"
        );
        assert!(
            !text.contains("bash.worker_wait_max_ms"),
            "{label}: {text:?}"
        );
        assert!(!text.contains("completion reminder"), "{label}: {text:?}");
    }
    let deadline = if main_session {
        "when it has run 30 minutes (its default background limit)"
    } else {
        "when it has run 30 minutes (its current deadline). Keep watching to extend it"
    };
    assert!(
        text.contains("AFT kills this task at ")
            && text.contains(deadline)
            && text.contains("remain."),
        "{label}: the reply names the task's own kill deadline: {text:?}"
    );
    // Shell startup is not part of the command's run time, so its output can
    // arrive after the wait-limit response on a loaded runner.
    let status = wait_for_worker_output(aft, &task_id);
    let task_output = status["output_preview"].as_str().unwrap_or_default();
    kill(aft, &task_id);
    assert_eq!(status["success"], true, "{label}: {status:?}");
    assert_eq!(
        status["status"], "running",
        "{label}: the command keeps running after the call returns: {status:?}"
    );
    assert!(
        task_output.contains("started"),
        "{label}: command output was not available after detach: {status:?}"
    );
}

/// A delegated worker's `wait: true` call without a timeout returns at the
/// worker wait limit instead of blocking until the command ends: a stuck test
/// run once held a worker this way for fifteen hours.
#[test]
fn worker_wait_detaches_at_the_worker_wait_limit_and_keeps_running() {
    let project = tempfile::tempdir().expect("worker wait project");
    let mut aft = spawn_with_worker_limit();
    aft.configure(project.path());
    let (response, elapsed) = foreground_bash(
        &mut aft,
        "worker-wait-cap",
        json!({
            "command": "printf 'started\\n'; sleep 30",
            "workdir": project.path(),
            "foreground_orchestrate": true,
            "wait": true,
            "compressed": false,
        }),
        true,
    );
    assert_detached_at_limit(&mut aft, "wait:true", &response, elapsed, false);
    assert!(aft.shutdown().success());
}

/// The same limit bounds a worker's plain foreground call that the plugin
/// marks `block_to_completion` (every worker foreground call when
/// `bash.subagent_background` is false), which is never auto-promoted.
#[test]
fn worker_blocking_foreground_detaches_at_the_worker_wait_limit() {
    let project = tempfile::tempdir().expect("worker block project");
    let mut aft = spawn_with_worker_limit();
    aft.configure(project.path());
    let (response, elapsed) = foreground_bash(
        &mut aft,
        "worker-block-cap",
        json!({
            "command": "printf 'started\\n'; sleep 30",
            "workdir": project.path(),
            "foreground_orchestrate": true,
            "block_to_completion": true,
            "compressed": false,
        }),
        true,
    );
    assert_detached_at_limit(&mut aft, "block_to_completion", &response, elapsed, false);
    assert!(aft.shutdown().success());
}

/// A worker's command that finishes before the limit returns its result.
#[test]
fn worker_wait_returns_the_result_before_the_limit() {
    let project = tempfile::tempdir().expect("worker fast project");
    // The gate, not shell startup speed, determines when this command finishes.
    // A minute leaves headroom for a loaded runner; the held-command case below
    // independently checks promotion with the short test limit.
    let mut aft = AftProcess::spawn_with_env(&[(
        "AFT_TEST_WORKER_WAIT_MAX_MS",
        std::ffi::OsStr::new("60000"),
    )]);
    aft.configure(project.path());
    let (marker, release) = queue_gated_worker_wait(&mut aft, project.path());
    wait_for_worker_marker(&marker);
    std::fs::write(&release.0, "release").unwrap();
    let response = read_gated_worker_wait(&mut aft);
    assert_eq!(response["success"], true, "{response:?}");
    assert_eq!(response["status"], "completed", "{response:?}");
    assert_eq!(response["exit_code"], 0, "{response:?}");
    assert!(response["output"]
        .as_str()
        .unwrap_or_default()
        .contains("done"));
    assert!(aft.shutdown().success());
}

#[test]
fn worker_wait_promotes_a_held_command_at_the_limit() {
    let project = tempfile::tempdir().expect("worker held project");
    let mut aft = spawn_with_worker_limit();
    let configure = aft.send(
        &json!({
            "id": "cfg",
            "command": "configure",
            "harness": "broca",
            "project_root": project.path(),
        })
        .to_string(),
    );
    assert_eq!(configure["success"], true, "{configure:?}");
    let (marker, release) = queue_gated_worker_wait(&mut aft, project.path());
    let response = read_gated_worker_wait(&mut aft);
    assert_eq!(response["success"], true, "{response:?}");
    assert_eq!(response["status"], "running", "{response:?}");
    let output = response["output"].as_str().unwrap();
    assert!(output.contains("still running after 1.5s"), "{output}");
    assert!(
        output.contains("Its result reaches you when it ends, even after you end your turn."),
        "{output}"
    );
    assert!(!output.contains("won't wake you"), "{output}");
    wait_for_worker_marker(&marker);
    assert!(!release.0.exists(), "command was released before promotion");
    let task_id = response["task_id"].as_str().expect("promoted task id");
    assert_eq!(status_of(&mut aft, task_id)["status"], "running");
    std::fs::write(&release.0, "release").unwrap();
    kill(&mut aft, task_id);
    assert!(aft.shutdown().success());
}

fn queue_gated_worker_wait(
    aft: &mut AftProcess,
    project: &std::path::Path,
) -> (std::path::PathBuf, crate::test_helpers::ReleaseOnDrop) {
    let marker = project.join("started");
    let release = crate::test_helpers::ReleaseOnDrop::new(project.join("release"));
    let quote = |path: &std::path::Path| {
        let path = path.to_string_lossy();
        #[cfg(windows)]
        let path = path.replace('\\', "/");
        path.replace('\'', "'\\''")
    };
    let command = format!(
        "printf started > '{}'; {}; printf 'done\\n'",
        quote(&marker),
        crate::test_helpers::test_gate::gate_exists(
            &format!("'{}'", quote(&release.0)),
            "sleep 0.01"
        )
    );
    aft.send_silent(
        &json!({
            "id": "gated-worker-wait", "command": "bash", "session_id": SESSION,
            "worker_session": true,
            "params": { "command": command, "workdir": project,
                "foreground_orchestrate": true, "wait": true, "compressed": false },
        })
        .to_string(),
    );
    (marker, release)
}

fn wait_for_worker_marker(marker: &std::path::Path) {
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while !marker.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "worker command never started"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn read_gated_worker_wait(aft: &mut AftProcess) -> Value {
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        let response = aft
            .try_read_next_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
            .expect("worker wait response before the hang deadline");
        if response["id"] == "gated-worker-wait" {
            return response;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "worker wait response missing"
        );
    }
}

/// Head blocking calls share the worker wait limit without killing the task.
#[test]
fn head_wait_detaches_at_the_configured_wait_limit_and_keeps_running() {
    let project = tempfile::tempdir().expect("primary wait project");
    let mut aft = spawn_with_worker_limit();
    aft.configure(project.path());
    let (response, elapsed) = foreground_bash(
        &mut aft,
        "primary-wait",
        json!({
            "command": "printf 'started\\n'; sleep 30",
            "workdir": project.path(),
            "foreground_orchestrate": true,
            "wait": true,
            "compressed": false,
        }),
        false,
    );
    assert_detached_at_limit(&mut aft, "head wait:true", &response, elapsed, true);
    assert!(aft.shutdown().success());
}

#[test]
fn head_blocking_foreground_detaches_at_the_configured_wait_limit() {
    let project = tempfile::tempdir().expect("head block project");
    let mut aft = spawn_with_worker_limit();
    aft.configure(project.path());
    let (response, elapsed) = foreground_bash(
        &mut aft,
        "head-block-cap",
        json!({
            "command": "printf 'started\\n'; sleep 30",
            "workdir": project.path(),
            "foreground_orchestrate": true,
            "block_to_completion": true,
            "compressed": false,
        }),
        false,
    );
    assert_detached_at_limit(
        &mut aft,
        "head block_to_completion",
        &response,
        elapsed,
        true,
    );
    assert!(aft.shutdown().success());
}

#[test]
fn head_wait_returns_the_result_before_the_limit() {
    let project = tempfile::tempdir().expect("head fast project");
    // Shell startup can be slow on loaded Windows runners; this case checks
    // completion before the limit, while sibling tests cover the short limit.
    let mut aft = AftProcess::spawn_with_env(&[(
        "AFT_TEST_WORKER_WAIT_MAX_MS",
        std::ffi::OsStr::new("60000"),
    )]);
    aft.configure(project.path());
    let (response, _) = foreground_bash(
        &mut aft,
        "head-wait-fast",
        json!({
            "command": "sleep 0.2; printf 'head-done\\n'",
            "workdir": project.path(),
            "foreground_orchestrate": true,
            "wait": true,
            "compressed": false,
        }),
        false,
    );
    assert_eq!(response["status"], "completed", "{response:?}");
    assert_eq!(response["exit_code"], 0, "{response:?}");
    assert!(response["output"]
        .as_str()
        .unwrap_or_default()
        .contains("head-done"));
    assert!(aft.shutdown().success());
}
