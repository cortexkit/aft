#![cfg(unix)]

use std::ffi::CString;
use std::fs;
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use aft::bash_background::persistence::{
    create_task_layout, resolve_task_layout, session_tasks_dir, task_bundle_files, task_paths,
    write_task, write_task_at, PersistedTask,
};
use aft::bash_background::{BgTaskRegistry, BgTaskStatus};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

use super::helpers::{user_config, wait_for_task_metadata, AftProcess, ReleaseOnDrop};
use super::test_helpers::{init_test_logger, take_logs};

const SESSION: &str = "persist-session";
const TASK_LAYOUT_RESOLVE_RETRY_WINDOW: Duration = Duration::from_millis(500);
const TASK_LAYOUT_RESOLVE_RETRY_DELAY: Duration = Duration::from_millis(5);

fn spawn_storage_dir(name: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join(name)).unwrap();
    dir
}

fn configure_background(aft: &mut AftProcess, project: &Path, storage: &Path, session: &str) {
    configure_background_for_harness(aft, project, storage, session, "opencode");
}

fn configure_background_for_harness(
    aft: &mut AftProcess,
    project: &Path,
    storage: &Path,
    session: &str,
    harness: &str,
) {
    configure_background_with_config(aft, project, storage, session, harness, json!({}));
}

fn configure_background_with_config(
    aft: &mut AftProcess,
    project: &Path,
    storage: &Path,
    session: &str,
    harness: &str,
    mut config: Value,
) {
    config["bash"] = json!({ "rewrite": false, "compress": false, "background": true });
    let response = aft.send(
        &json!({
            "id": format!("cfg-{session}"),
            "session_id": session,
            "command": "configure",
            "harness": harness,
            "project_root": project,
            "storage_dir": storage,
            "config": user_config(config),
            "max_background_bash_tasks": 32,
        })
        .to_string(),
    );
    assert_eq!(response["success"], true, "configure failed: {response:?}");
}

fn configure_background_with_ticket(aft: &mut AftProcess, project: &Path, storage: &Path) {
    configure_background_with_config(
        aft,
        project,
        storage,
        SESSION,
        "opencode",
        json!({ "github": { "shim": true } }),
    );
}

fn configure_background_without_storage(aft: &mut AftProcess, project: &Path, session: &str) {
    let response = aft.send(
        &json!({
            "id": format!("cfg-no-storage-{session}"),
            "session_id": session,
            "command": "configure",
            "harness": "opencode",
            "project_root": project,
            "config": user_config(serde_json::json!({
                "bash": { "rewrite": false, "compress": false, "background": true }
            })),
            "max_background_bash_tasks": 32,
        })
        .to_string(),
    );
    assert_eq!(response["success"], true, "configure failed: {response:?}");
}

fn spawn_bg(aft: &mut AftProcess, session: &str, command: &str, timeout: Option<u64>) -> String {
    let mut params = json!({ "command": command, "background": true });
    if let Some(timeout) = timeout {
        params["timeout"] = json!(timeout);
    }
    let response = aft.send(
        &json!({
            "id": "spawn-persist-bg",
            "session_id": session,
            "command": "bash",
            "params": params,
        })
        .to_string(),
    );
    assert_eq!(response["success"], true, "spawn failed: {response:?}");
    response["task_id"].as_str().unwrap().to_string()
}

fn status(aft: &mut AftProcess, session: &str, task_id: &str) -> Value {
    aft.send(
        &json!({
            "id": format!("status-{task_id}"),
            "session_id": session,
            "command": "bash_status",
            "params": { "task_id": task_id }
        })
        .to_string(),
    )
}

fn drain(aft: &mut AftProcess, session: &str) -> Value {
    aft.send(
        &json!({
            "id": "drain-persist-bg",
            "session_id": session,
            "command": "bash_drain_completions"
        })
        .to_string(),
    )
}

fn ack(aft: &mut AftProcess, session: &str, task_id: &str) -> Value {
    aft.send(
        &json!({
            "id": "ack-persist-bg",
            "session_id": session,
            "command": "bash_ack_completions",
            "params": { "task_ids": [task_id] }
        })
        .to_string(),
    )
}

fn notify(aft: &mut AftProcess, session: &str, task_id: &str, pattern: &str, once: bool) -> Value {
    aft.send(
        &json!({
            "id": "notify-persist-bg",
            "session_id": session,
            "command": "bash_notify",
            "params": { "task_id": task_id, "pattern": pattern, "once": once }
        })
        .to_string(),
    )
}

fn notify_once(aft: &mut AftProcess, session: &str, task_id: &str, pattern: &str) -> Value {
    notify(aft, session, task_id, pattern, true)
}

fn wait_for_pattern_frame(aft: &mut AftProcess, task_id: &str) -> Value {
    let started = Instant::now();
    loop {
        if let Some(frame) = aft.try_read_next_timeout(Duration::from_millis(200)) {
            if frame["type"] == "bash_pattern_match" && frame["task_id"] == task_id {
                return frame;
            }
        }
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "timed out waiting for pattern frame for {task_id}"
        );
    }
}

fn wait_for_completion_frame(aft: &mut AftProcess, task_id: &str) -> Value {
    let started = Instant::now();
    loop {
        if let Some(frame) = aft.try_read_next_timeout(Duration::from_millis(200)) {
            if frame["type"] == "bash_completed" && frame["task_id"] == task_id {
                return frame;
            }
        }
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "timed out waiting for completion frame for {task_id}"
        );
    }
}

struct TaskForensics<'a> {
    storage: &'a Path,
    spawned_at: Instant,
}

impl TaskForensics<'_> {
    fn describe(&self, aft: &mut AftProcess, task_id: &str) -> String {
        // Read disk before sending a diagnostic drain, which may advance replay.
        // Do not print command, environment, output, or watch match contents.
        let saved = match resolve_task_layout(&session_tasks_dir(self.storage, SESSION), task_id) {
            Ok(task) => {
                let paths = task.paths;
                let metadata = fs::File::open(&paths.json).and_then(|file| {
                    let mut bytes = Vec::new();
                    file.take(16 * 1024).read_to_end(&mut bytes)?;
                    serde_json::from_slice::<Value>(&bytes).map_err(std::io::Error::other)
                });
                let state = match metadata {
                    Ok(metadata) => json!({
                        "status": metadata["status"],
                        "completion_delivered": metadata["completion_delivered"],
                        "notify_on_completion": metadata["notify_on_completion"],
                        "child_pid": metadata["child_pid"], "pgid": metadata["pgid"],
                    }),
                    Err(error) => json!({"metadata_error": format!("{:?}", error.kind())}),
                };
                let artifacts = [
                    ("json", &paths.json),
                    ("exit", &paths.exit),
                    ("stdout", &paths.stdout),
                    ("stderr", &paths.stderr),
                    ("pty", &paths.pty),
                    ("pipeline_status", &paths.pipeline_status),
                    ("command", &paths.command),
                    ("wrapper", &paths.wrapper),
                    ("environment", &paths.environment),
                    ("manifest", &paths.manifest),
                    ("sandbox_profile", &paths.sandbox_profile),
                    ("sandbox_unavailable", &paths.sandbox_unavailable),
                ]
                .into_iter()
                .map(|(name, path)| {
                    let entry = match fs::metadata(path) {
                        Ok(metadata) => json!({"exists": true, "bytes": metadata.len()}),
                        Err(error) => {
                            json!({"exists": false, "error": format!("{:?}", error.kind())})
                        }
                    };
                    (name.to_string(), entry)
                })
                .collect::<serde_json::Map<_, _>>();
                let mut exit = String::new();
                let _ = fs::File::open(&paths.exit)
                    .and_then(|file| file.take(32).read_to_string(&mut exit));
                json!({"state": state, "exit_marker": exit, "artifacts": artifacts})
            }
            Err(error) => {
                // A missing or unreadable metadata file must not hide the
                // remaining artifacts from the failure report.
                let session_dir = session_tasks_dir(self.storage, SESSION);
                let mut directories = vec![(session_dir.join(task_id), 0)];
                let mut artifacts = serde_json::Map::new();
                while let Some((directory, depth)) = directories.pop() {
                    let Ok(entries) = fs::read_dir(&directory) else {
                        continue;
                    };
                    for entry in entries.flatten().take(12) {
                        if artifacts.len() == 12 {
                            break;
                        }
                        let path = entry.path();
                        let Ok(metadata) = entry.metadata() else {
                            continue;
                        };
                        let name = path
                            .strip_prefix(&session_dir)
                            .unwrap_or(&path)
                            .to_string_lossy()
                            .chars()
                            .take(96)
                            .collect::<String>();
                        artifacts.insert(name, json!({"exists": true, "bytes": metadata.len()}));
                        if metadata.is_dir() && depth < 1 {
                            directories.push((path, depth + 1));
                        }
                    }
                }
                if let Ok(paths) = task_paths(self.storage, SESSION, task_id) {
                    for path in task_bundle_files(&paths).into_iter().take(12) {
                        if artifacts.len() == 12 {
                            break;
                        }
                        if let Ok(metadata) = fs::metadata(&path) {
                            artifacts.insert(
                                path.file_name().unwrap().to_string_lossy().into_owned(),
                                json!({"exists": true, "bytes": metadata.len()}),
                            );
                        }
                    }
                }
                json!({"state": {"status": "unavailable"},
                    "layout_error": format!("{:?}", error.kind()), "artifacts_first_12": artifacts})
            }
        };
        json!({
            "task_id": task_id, "spawn_elapsed_ms": self.spawned_at.elapsed().as_millis(),
            "saved_before_probe": saved, "transport": aft.background_failure_context(SESSION),
        })
        .to_string()
    }
}

fn wait_for_frame_with_forensics(
    aft: &mut AftProcess,
    task_id: &str,
    kind: &str,
    forensics: &TaskForensics<'_>,
    timeout: Duration,
) -> Value {
    let started = Instant::now();
    loop {
        if let Some(frame) = aft.try_read_next_timeout(Duration::from_millis(200)) {
            if frame["type"] == kind && frame["task_id"] == task_id {
                return frame;
            }
        }
        assert!(
            started.elapsed() < timeout,
            "timed out waiting for {kind} frame for {task_id}\n{}",
            forensics.describe(aft, task_id)
        );
    }
}

#[test]
fn missing_background_frame_panic_includes_bounded_non_destructive_forensics() {
    let project = tempfile::tempdir().unwrap();
    let storage = spawn_storage_dir("storage");
    let mut aft = AftProcess::spawn();
    configure_background(&mut aft, project.path(), storage.path(), SESSION);
    let forensics = TaskForensics {
        storage: storage.path(),
        spawned_at: Instant::now(),
    };
    let task_id = spawn_bg(&mut aft, SESSION, "printf forensics", None);
    wait_for_completion_frame(&mut aft, &task_id);
    let frame = json!({"type": "unrelated", "session_id": SESSION, "task_id": "other"});
    aft.queue_pending_frame_for_test(frame.clone());
    let failure = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        wait_for_frame_with_forensics(
            &mut aft,
            &task_id,
            "never-emitted",
            &forensics,
            Duration::ZERO,
        )
    }))
    .unwrap_err();
    let message = failure.downcast_ref::<String>().unwrap();
    for expected in [
        "saved_before_probe",
        "completed",
        "exit_marker",
        "artifacts",
        "registry_pending_after_probe",
        "pending_frames_before_probe",
        "spawn_elapsed_ms",
        "stderr_tail",
    ] {
        assert!(message.contains(expected), "missing {expected}: {message}");
    }
    assert!(
        message.len() < 6144,
        "unbounded forensics: {} bytes",
        message.len()
    );
    // Unsolicited pushes of the server may interleave queued frames. The
    // diagnostic probe must keep the test's own frames in FIFO order.
    let status_push = json!({"type": "status_changed", "session_id": null});
    let later_frame = json!({"type": "unrelated", "session_id": SESSION, "task_id": "later"});
    aft.queue_pending_frame_for_test(status_push.clone());
    aft.queue_pending_frame_for_test(frame.clone());
    aft.queue_pending_frame_for_test(status_push);
    aft.queue_pending_frame_for_test(later_frame.clone());
    let context = forensics.describe(&mut aft, &task_id);
    assert!(context.contains(&task_id));
    for expected in [frame, later_frame] {
        let next = loop {
            let next = aft.try_read_next_timeout(Duration::ZERO);
            if next
                .as_ref()
                .is_some_and(|frame| frame["type"] != "unrelated")
            {
                continue;
            }
            break next;
        };
        assert_eq!(next, Some(expected));
    }
    assert_eq!(
        drain(&mut aft, SESSION)["bg_completions"]
            .as_array()
            .unwrap()
            .len(),
        1,
        "diagnostic drains must not acknowledge a completion"
    );
    assert!(aft.shutdown().success());
}

#[cfg(feature = "test-timing-hooks")]
#[test]
fn short_background_completion_is_not_held_behind_spawn_response() {
    let project = tempfile::tempdir().unwrap();
    let storage = spawn_storage_dir("storage");
    let gate = project.path().join("spawn-response-gate");
    fs::write(&gate, "hold").unwrap();
    let mut aft =
        AftProcess::spawn_with_env(&[("AFT_TEST_BASH_AFTER_CREATE_GATE", gate.as_os_str())]);
    configure_background(&mut aft, project.path(), storage.path(), SESSION);
    let forensics = TaskForensics {
        storage: storage.path(),
        spawned_at: Instant::now(),
    };
    aft.send_silent(
        &json!({
            "id": "gated-spawn", "session_id": SESSION, "command": "bash",
            "params": {"command": "printf before-response", "background": true, "compressed": false}
        })
        .to_string(),
    );
    // The existing after-create gate holds the response, not the child or its
    // watchdog. Observe completion before allowing the spawn handler to return.
    let started = Instant::now();
    let completion = loop {
        if let Some(frame) = aft.try_read_next_timeout(Duration::from_millis(200)) {
            assert!(
                frame.get("id").is_none(),
                "spawn response escaped the gate: {frame}"
            );
            if frame["type"] == "bash_completed" {
                break frame;
            }
        }
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "completion held behind spawn response\n{}",
            forensics.describe(&mut aft, "unpublished-task-id")
        );
    };
    assert_eq!(completion["output_preview"], "before-response");
    fs::remove_file(&gate).unwrap();
    let response = aft.read_next();
    assert_eq!(response["id"], "gated-spawn");
    assert_eq!(response["task_id"], completion["task_id"]);
    assert_eq!(response["success"], true);
    assert!(aft.shutdown().success());
}

fn shell_quote_path(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', "'\\''"))
}

fn sigkill_aft(aft: AftProcess) {
    let pid = aft.pid();
    let result = unsafe { libc::kill(pid as i32, libc::SIGKILL) };
    assert_eq!(result, 0, "failed to SIGKILL aft process {pid}");
    assert!(
        !aft.shutdown().success(),
        "SIGKILLed aft exited successfully"
    );
}

fn process_is_alive(pid: u32) -> bool {
    let output = Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .expect("query child process state");
    output.status.success() && !String::from_utf8_lossy(&output.stdout).contains('Z')
}

fn persisted_watch_rows_for_harness(
    storage: &Path,
    harness: &str,
    session: &str,
    task_id: &str,
) -> Vec<aft::db::bash_watches::BashPatternWatchRow> {
    let conn = rusqlite::Connection::open(storage.join("aft.db")).expect("open watch database");
    aft::db::bash_watches::list_bash_pattern_watches_for_task(&conn, harness, session, task_id)
        .expect("read persisted watch rows")
}

fn persisted_watch_rows(
    storage: &Path,
    session: &str,
    task_id: &str,
) -> Vec<aft::db::bash_watches::BashPatternWatchRow> {
    persisted_watch_rows_for_harness(storage, "opencode", session, task_id)
}

fn erase_persisted_task_row(
    storage: &Path,
    harness: &str,
    session: &str,
    task_id: &str,
) -> aft::db::bash_tasks::BashTaskRow {
    let conn = rusqlite::Connection::open(storage.join("aft.db")).expect("open task database");
    // Production connections enforce the task-to-watch cascade. These tests
    // deliberately plant legacy corruption so replay can exercise its fallback.
    conn.pragma_update(None, "foreign_keys", "OFF")
        .expect("disable cascade for orphan-watch fixture");
    let row = aft::db::bash_tasks::get_bash_task(&conn, harness, session, task_id)
        .expect("read persisted task row")
        .expect("persisted task row");
    let deleted = conn
        .execute(
            "DELETE FROM bash_tasks WHERE harness = ?1 AND session_id = ?2 AND task_id = ?3",
            rusqlite::params![harness, session, task_id],
        )
        .expect("erase persisted task row");
    assert_eq!(deleted, 1, "expected exactly one erased task row");
    row
}

/// Waits for the process running a task to write the task's erased row again.
fn wait_for_task_row(storage: &Path, harness: &str, session: &str, task_id: &str) {
    let conn = rusqlite::Connection::open(storage.join("aft.db")).expect("open task database");
    let started = Instant::now();
    while aft::db::bash_tasks::get_bash_task(&conn, harness, session, task_id)
        .expect("read persisted task row")
        .is_none()
    {
        assert!(
            started.elapsed() < Duration::from_secs(6),
            "the running task's erased row was not written again"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Deletes a task's row and its watch rows.
fn erase_persisted_task_and_watch_rows(
    storage: &Path,
    harness: &str,
    session: &str,
    task_id: &str,
) {
    let conn = rusqlite::Connection::open(storage.join("aft.db")).expect("open task database");
    for table in ["bash_pattern_watches", "bash_tasks"] {
        conn.execute(
            &format!("DELETE FROM {table} WHERE harness = ?1 AND session_id = ?2 AND task_id = ?3"),
            rusqlite::params![harness, session, task_id],
        )
        .expect("erase persisted task rows");
    }
}

fn wait_for_process_exit(pid: u32) {
    let started = Instant::now();
    while process_is_alive(pid) {
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "background child {pid} did not exit"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PersistedOnceMatch {
    watch_id: String,
    match_text: String,
    match_offset: i64,
}

fn persisted_once_match(storage: &Path, session: &str, task_id: &str) -> PersistedOnceMatch {
    let rows = persisted_watch_rows(storage, session, task_id);
    assert_eq!(rows.len(), 1, "expected one durable watch row: {rows:?}");
    let row = &rows[0];
    assert!(row.once, "expected a once-watch row: {row:?}");
    assert!(
        !row.scanning,
        "matched once-watch must stop scanning: {row:?}"
    );
    assert!(
        row.pending_match,
        "matched watch must remain pending: {row:?}"
    );
    PersistedOnceMatch {
        watch_id: row.watch_id.clone(),
        match_text: row.match_text.clone().expect("persisted match text"),
        match_offset: row.match_offset.expect("persisted match offset"),
    }
}

fn wait_for_status(aft: &mut AftProcess, session: &str, task_id: &str, expected: &str) -> Value {
    let started = Instant::now();
    loop {
        let response = status(aft, session, task_id);
        assert_eq!(response["success"], true, "status failed: {response:?}");
        if response["status"] == expected {
            return response;
        }
        // 30s budget instead of 8s so shared CI hardware (GitHub macOS runners
        // in particular) doesn't flake when 200 iterations of `sleep 0.01` plus
        // I/O exceed the previous tighter window. Tasks finish in ~2-3s
        // locally; the budget is just a backstop against a hung registry.
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "timed out waiting for {expected}: {response:?}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn task_file(storage: &Path, session: &str, task_id: &str, suffix: &str) -> PathBuf {
    task_file_with_resolver(storage, session, task_id, suffix, resolve_task_layout)
}

fn task_file_with_resolver(
    storage: &Path,
    session: &str,
    task_id: &str,
    suffix: &str,
    mut resolve: impl FnMut(
        &Path,
        &str,
    ) -> std::io::Result<aft::bash_background::persistence::ResolvedTask>,
) -> PathBuf {
    let session_dir = session_tasks_dir(storage, session);
    let legacy_json = session_dir.join(format!("{task_id}.json"));
    let task_dir = session_dir.join(task_id);
    let legacy_path = session_dir.join(format!("{task_id}.{suffix}"));
    let deadline = Instant::now() + TASK_LAYOUT_RESOLVE_RETRY_WINDOW;

    // Task directories and their metadata are created in separate filesystem
    // operations, so an unresolved directory task is not evidence of a flat
    // legacy layout. Use the flat path only when its metadata is present and no
    // directory task exists; otherwise give the layout time to become resolvable.
    loop {
        match resolve(&session_dir, task_id) {
            Ok(task) => {
                return match suffix {
                    "json" => task.paths.json,
                    "stdout" => task.paths.stdout,
                    "stderr" => task.paths.stderr,
                    "exit" => task.paths.exit,
                    "pty" => task.paths.pty,
                    "sandbox-unavailable" => task.paths.sandbox_unavailable,
                    other => task.paths.io_dir.join(other),
                };
            }
            Err(_error) if legacy_json.is_file() && !task_dir.exists() => return legacy_path,
            Err(error) if Instant::now() >= deadline => {
                panic!("could not resolve task layout for {task_id}: {error}");
            }
            Err(_) => std::thread::sleep(TASK_LAYOUT_RESOLVE_RETRY_DELAY),
        }
    }
}

#[test]
fn task_file_does_not_mistake_a_transient_resolution_error_for_legacy_layout() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let task_id = "bash-0000000000000001";
    let task = create_task_layout(storage.path(), SESSION, task_id).unwrap();
    let metadata = PersistedTask::starting(
        task_id.to_string(),
        SESSION.to_string(),
        "true".to_string(),
        project.path().to_path_buf(),
        Some(project.path().to_path_buf()),
        None,
        true,
        true,
    );
    write_task_at(&task, &metadata).unwrap();

    let mut resolve_attempts = 0;
    let path = task_file_with_resolver(
        storage.path(),
        SESSION,
        task_id,
        "json",
        |session_dir, id| {
            resolve_attempts += 1;
            if resolve_attempts == 1 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "simulated transient resolver failure during metadata rewrite",
                ));
            }
            resolve_task_layout(session_dir, id)
        },
    );

    let contents = fs::read_to_string(path).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&contents).unwrap()["task_id"],
        task_id
    );
    assert_eq!(resolve_attempts, 2);
}

fn read_json(storage: &Path, session: &str, task_id: &str) -> Value {
    serde_json::from_str(&fs::read_to_string(task_file(storage, session, task_id, "json")).unwrap())
        .unwrap()
}

fn wait_for_persisted_timeout(storage: &Path, session: &str, task_id: &str) {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let metadata = read_json(storage, session, task_id);
        if metadata["status"] == "timed_out" {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "watchdog did not persist a timeout for {task_id}: {metadata:?}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn registry() -> BgTaskRegistry {
    BgTaskRegistry::new(Arc::new(Mutex::new(None)))
}

fn wait_for_path(path: &Path) {
    wait_for_path_with_diagnostics(path, String::new);
}

fn wait_for_path_with_diagnostics(path: &Path, mut diagnostics: impl FnMut() -> String) {
    // File publication is the event; the deadline only catches a wedged child
    // or persistence worker and is deliberately outside normal scheduling cost.
    let started = Instant::now();
    let is_exit_marker = path.file_name().is_some_and(|name| name == "exit")
        || path
            .extension()
            .is_some_and(|extension| extension == "exit");
    while !path.exists()
        || (is_exit_marker && fs::metadata(path).is_ok_and(|metadata| metadata.len() == 0))
    {
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "timed out waiting for {}\n{}",
            path.display(),
            diagnostics()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn set_mtime(path: &Path, age: Duration) {
    let target = SystemTime::now().checked_sub(age).unwrap_or(UNIX_EPOCH);
    let secs = target
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as libc::time_t;
    let times = [
        libc::timeval {
            tv_sec: secs,
            tv_usec: 0,
        },
        libc::timeval {
            tv_sec: secs,
            tv_usec: 0,
        },
    ];
    let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
    let rc = unsafe { libc::utimes(c_path.as_ptr(), times.as_ptr()) };
    assert_eq!(rc, 0, "failed to set mtime for {}", path.display());
}

fn chmod(path: &Path, mode: u32) {
    let mut permissions = fs::metadata(path).unwrap().permissions();
    permissions.set_mode(mode);
    fs::set_permissions(path, permissions).unwrap();
}

fn fake_task(
    storage: &Path,
    project: &Path,
    session: &str,
    task_id: &str,
    status: BgTaskStatus,
    completion_delivered: bool,
) -> aft::bash_background::persistence::TaskPaths {
    let paths = task_paths(storage, session, task_id).unwrap();
    let mut metadata = PersistedTask::starting(
        task_id.to_string(),
        session.to_string(),
        "true".to_string(),
        project.to_path_buf(),
        Some(project.to_path_buf()),
        None,
        true,
        true,
    );
    if status.is_terminal() {
        metadata.mark_terminal(status, Some(0), None);
    } else {
        metadata.status = status;
    }
    // This synthetic task has no child environment credentials.
    metadata.completion_has_env_secrets = Some(false);
    metadata.completion_has_non_ticket_env_secrets = Some(false);
    metadata.completion_delivered = completion_delivered;
    write_task(&paths.json, &metadata).unwrap();
    fs::write(&paths.stdout, "stdout").unwrap();
    fs::write(&paths.stderr, "stderr").unwrap();
    fs::write(&paths.exit, "0").unwrap();
    paths
}

#[test]
fn configure_repairs_legacy_root_bash_tasks_into_harness_namespace() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let task_id = "bash-0000000000000100";
    fake_task(
        storage.path(),
        project.path(),
        SESSION,
        task_id,
        BgTaskStatus::Completed,
        true,
    );
    assert!(
        storage.path().join("bash-tasks").exists(),
        "test setup should create legacy root bash tasks"
    );

    let mut aft = AftProcess::spawn();
    configure_background(&mut aft, project.path(), storage.path(), SESSION);

    let harness_json = storage
        .path()
        .join("opencode")
        .join("bash-tasks")
        .join(aft::backup::hash_session(SESSION))
        .join(format!("{task_id}.json"));
    // Configure returns before the legacy-task repair now; poll for the
    // maintenance side effect before checking the migrated layout.
    wait_for_path(&harness_json);
    assert!(
        !storage.path().join("bash-tasks").exists(),
        "legacy root task directory should be removed after repair"
    );

    let response = status(&mut aft, SESSION, task_id);
    assert_eq!(
        response["success"], true,
        "status should find repaired task: {response:?}"
    );
    assert_eq!(response["status"], "completed");

    let status = aft.shutdown();
    assert!(status.success());
}

fn write_legacy_task_json(storage: &Path, session: &str, task_id: &str, project: &Path) -> PathBuf {
    let path = session_tasks_dir(storage, session).join(format!("{task_id}.json"));
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(
        &path,
        serde_json::to_vec_pretty(&json!({
            "schema_version": 1,
            "task_id": task_id,
            "session_id": session,
            "command": "echo legacy",
            "workdir": project,
            "status": "completed",
            "started_at": 1,
            "finished_at": 2,
            "duration_ms": 1,
            "timeout_ms": null,
            "exit_code": 0,
            "child_pid": null,
            "pgid": null,
            "completion_delivered": true,
            "notify_on_completion": true,
            "compressed": false,
            "status_reason": null
        }))
        .unwrap(),
    )
    .unwrap();
    fs::write(task_file(storage, session, task_id, "stdout"), "legacy\n").unwrap();
    fs::write(task_file(storage, session, task_id, "stderr"), "").unwrap();
    path
}

#[test]
fn bash_status_same_session_cold_bridge_replays_from_disk() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let first = registry();
    let task_id = first
        .spawn(
            aft::sandbox_spawn::SpawnPlan::Unsandboxed,
            "true",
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
    wait_for_path(&task_file(storage.path(), SESSION, &task_id, "exit"));

    let fresh = registry();
    let snapshot = fresh
        .status(
            &task_id,
            SESSION,
            Some(project.path()),
            Some(storage.path()),
            1024,
        )
        .expect("same-session status should replay from disk");

    assert_eq!(snapshot.info.status, BgTaskStatus::Completed);
    assert_eq!(snapshot.exit_code, Some(0));
}

#[test]
fn bash_status_cross_session_same_project_finds_task_by_id() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let first = registry();
    let task_id = first
        .spawn(
            aft::sandbox_spawn::SpawnPlan::Unsandboxed,
            "true",
            "session-a".to_string(),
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
    // The wrapper writes the exit marker before exiting. Wait for the owning
    // registry to publish completion before the fresh registry reads the task.
    wait_for_task_metadata(storage.path(), "", &task_id, "completed");

    let fresh = registry();
    let snapshot = fresh
        .status(
            &task_id,
            "session-b",
            Some(project.path()),
            Some(storage.path()),
            1024,
        )
        .expect("cross-session status should find same-project task");

    assert_eq!(snapshot.info.status, BgTaskStatus::Completed);
}

#[test]
fn cross_session_project_restart_sweep_retires_fate_unknown_without_delivery() {
    let storage = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let task_id = "bash-0000000000000199";
    let paths = task_paths(storage.path(), "session-a", task_id).unwrap();
    let mut metadata = PersistedTask::starting(
        task_id.to_string(),
        "session-a".to_string(),
        "release-command".to_string(),
        project.path().to_path_buf(),
        Some(project.path().to_path_buf()),
        None,
        true,
        true,
    );
    metadata.status = BgTaskStatus::Running;
    metadata.child_pid = Some(999_999);
    metadata.pgid = Some(999_999);
    write_task(&paths.json, &metadata).unwrap();
    fs::write(&paths.stdout, "last release output").unwrap();
    fs::write(&paths.stderr, "").unwrap();

    let registry = registry();
    registry.set_harness(aft::harness::Harness::Opencode);
    let conn = Arc::new(aft::db::DbMutex::new(
        aft::db::open(&storage.path().join("aft.db")).unwrap(),
    ));
    {
        let db = conn.lock().unwrap();
        aft::db::bash_tasks::upsert_bash_task(
            &db,
            &metadata.to_bash_task_row("opencode", &paths).unwrap(),
        )
        .unwrap();
    }
    registry.set_db_pool(conn);

    registry
        .replay_session_for_project(storage.path(), "session-b", project.path())
        .unwrap();
    assert!(registry
        .drain_completions_for_session(Some("session-b"))
        .is_empty());
    let snapshot = registry
        .status(
            task_id,
            "session-b",
            Some(project.path()),
            Some(storage.path()),
            1024,
        )
        .expect("cross-session status should preserve control access");
    assert_eq!(snapshot.info.status, BgTaskStatus::FateUnknown);
    assert!(snapshot.output_preview.contains("last release output"));
    assert_eq!(
        read_json(storage.path(), "session-a", task_id)["completion_delivered"],
        true
    );
    registry
        .replay_session_for_project(storage.path(), "session-b", project.path())
        .unwrap();
    assert!(registry
        .drain_completions_for_session(Some("session-b"))
        .is_empty());
}

#[test]
fn replay_retires_old_id_once_without_touching_valid_id() {
    init_test_logger();
    let storage = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let old_id = "bash-deadbeef";
    let valid_id = "bash-00000000deadbeef";
    let session_dir = session_tasks_dir(storage.path(), SESSION);
    fs::create_dir_all(&session_dir).unwrap();
    let old_bundle = session_dir.join(format!("{old_id}.json"));
    fs::write(&old_bundle, b"legacy bundle").unwrap();
    let registry = registry();
    registry.set_harness(aft::harness::Harness::Opencode);
    let conn = Arc::new(aft::db::DbMutex::new(
        aft::db::open(&storage.path().join("aft.db")).unwrap(),
    ));
    for id in [old_id, valid_id] {
        let metadata = PersistedTask::starting(
            id.to_string(),
            SESSION.to_string(),
            "true".to_string(),
            project.path().to_path_buf(),
            Some(project.path().to_path_buf()),
            None,
            false,
            true,
        );
        let mut row = metadata
            .to_bash_task_row(
                "opencode",
                &task_paths(storage.path(), SESSION, valid_id).unwrap(),
            )
            .unwrap();
        row.task_id = id.to_string();
        aft::db::bash_tasks::upsert_bash_task(&conn.lock().unwrap(), &row).unwrap();
    }
    registry.set_db_pool(Arc::clone(&conn));
    registry
        .replay_session_for_project(storage.path(), SESSION, project.path())
        .unwrap();
    registry
        .replay_session_for_project(storage.path(), SESSION, project.path())
        .unwrap();
    let db = conn.lock().unwrap();
    assert!(
        aft::db::bash_tasks::get_bash_task(&db, "opencode", SESSION, old_id)
            .unwrap()
            .is_none()
    );
    assert!(
        aft::db::bash_tasks::get_bash_task(&db, "opencode", SESSION, valid_id)
            .unwrap()
            .is_some()
    );
    assert!(!old_bundle.exists());
    let warnings = take_logs()
        .into_iter()
        .filter(|line| {
            line.contains(&format!(
                "retired old-id background task {old_id}: reason=invalid_legacy_id"
            ))
        })
        .count();
    assert_eq!(warnings, 1);
}

#[test]
fn foreign_replay_retires_orphan_when_gc_already_removed_its_layout() {
    init_test_logger();
    let storage = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let task_id = "bash-0000000000000200";
    let paths = task_paths(storage.path(), "session-a", task_id).unwrap();
    let mut metadata = PersistedTask::starting(
        task_id.to_string(),
        "session-a".to_string(),
        "release-command".to_string(),
        project.path().to_path_buf(),
        Some(project.path().to_path_buf()),
        None,
        true,
        true,
    );
    metadata.mark_terminal(
        BgTaskStatus::FateUnknown,
        None,
        Some("fixture terminal state".to_string()),
    );
    write_task(&paths.json, &metadata).unwrap();
    fs::write(&paths.stdout, "last release output").unwrap();
    fs::write(&paths.stderr, "").unwrap();

    let registry = registry();
    registry.set_harness(aft::harness::Harness::Opencode);
    let conn = Arc::new(aft::db::DbMutex::new(
        aft::db::open(&storage.path().join("aft.db")).unwrap(),
    ));
    {
        let db = conn.lock().unwrap();
        aft::db::bash_tasks::upsert_bash_task(
            &db,
            &metadata.to_bash_task_row("opencode", &paths).unwrap(),
        )
        .unwrap();
    }
    registry.set_db_pool(Arc::clone(&conn));

    registry
        .replay_session_for_project(storage.path(), "session-a", project.path())
        .unwrap();
    fs::remove_dir_all(&paths.dir).expect("simulate persisted GC removing the task layout");

    registry
        .replay_session_for_project(storage.path(), "session-b", project.path())
        .expect("a missing orphan layout must not abort replay");
    let row =
        aft::db::bash_tasks::get_bash_task(&conn.lock().unwrap(), "opencode", "session-a", task_id)
            .unwrap();
    assert!(
        row.is_none(),
        "already-reaped orphan left a durable task row"
    );
    assert!(take_logs().iter().any(|line| {
        line.contains(&format!(
            "orphaned completion already reaped: task_id={task_id} reason=layout_missing"
        ))
    }));
}

#[test]
fn foreign_harness_replay_preserves_missing_layout_until_owner_retires_once() {
    init_test_logger();
    let storage = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let task_id = "bash-00000000000002a1";
    let paths = task_paths(storage.path(), "retired-session", task_id).unwrap();
    let mut metadata = PersistedTask::starting(
        task_id.to_string(),
        "retired-session".to_string(),
        "true".to_string(),
        project.path().to_path_buf(),
        Some(project.path().to_path_buf()),
        None,
        true,
        true,
    );
    metadata.mark_terminal(BgTaskStatus::Completed, Some(0), None);
    let conn = Arc::new(aft::db::DbMutex::new(
        aft::db::open(&storage.path().join("aft.db")).unwrap(),
    ));
    let stored_row = metadata.to_bash_task_row("pi", &paths).unwrap();
    aft::db::bash_tasks::upsert_bash_task(&conn.lock().unwrap(), &stored_row).unwrap();
    let registry = registry();
    registry.set_harness(aft::harness::Harness::Opencode);
    registry.set_db_pool(Arc::clone(&conn));
    for _ in 0..5 {
        registry
            .replay_session_for_project(storage.path(), "current-session", project.path())
            .unwrap();
    }
    let untouched_row =
        aft::db::bash_tasks::get_bash_task(&conn.lock().unwrap(), "pi", "retired-session", task_id)
            .unwrap()
            .expect("another harness must leave the missing-layout row for its owner");
    assert_eq!(untouched_row.metadata, stored_row.metadata);
    assert_eq!(untouched_row.status, stored_row.status);
    assert_eq!(
        untouched_row.completion_delivered,
        stored_row.completion_delivered
    );
    let foreign_logs = take_logs();
    assert!(
        !foreign_logs.iter().any(|line| line.contains(task_id)),
        "another harness must not report or retire the task: {foreign_logs:?}"
    );

    registry.set_harness(aft::harness::Harness::Pi);
    for _ in 0..5 {
        registry
            .replay_session_for_project(storage.path(), "pi-current-session", project.path())
            .unwrap();
    }
    assert!(
        aft::db::bash_tasks::get_bash_task(
            &conn.lock().unwrap(),
            "pi",
            "retired-session",
            task_id,
        )
        .unwrap()
        .is_none(),
        "the owning harness must retire its missing-layout row"
    );
    let warnings = take_logs()
        .into_iter()
        .filter(|line| line.contains(task_id) && line.contains("reaped"))
        .collect::<Vec<_>>();
    assert_eq!(warnings.len(), 1, "retirement must warn once: {warnings:?}");
}

#[test]
fn replay_delete_failure_keeps_later_live_tasks_and_retries_orphan() {
    struct KillOnDrop<'a> {
        registry: &'a BgTaskRegistry,
        task_id: String,
    }
    impl Drop for KillOnDrop<'_> {
        fn drop(&mut self) {
            let _ = self.registry.kill(&self.task_id, "live-session");
        }
    }

    for resident in [false, true] {
        init_test_logger();
        let storage = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let orphan_id = if resident {
            "bash-00000000000002a3"
        } else {
            "bash-00000000000002a2"
        };
        let paths = task_paths(storage.path(), "orphan-session", orphan_id).unwrap();
        let mut orphan = PersistedTask::starting(
            orphan_id.to_string(),
            "orphan-session".to_string(),
            "true".to_string(),
            project.path().to_path_buf(),
            Some(project.path().to_path_buf()),
            None,
            true,
            true,
        );
        orphan.started_at = 1;
        orphan.mark_terminal(BgTaskStatus::Completed, Some(0), None);
        let conn = Arc::new(aft::db::DbMutex::new(
            aft::db::open(&storage.path().join("aft.db")).unwrap(),
        ));
        aft::db::bash_tasks::upsert_bash_task(
            &conn.lock().unwrap(),
            &orphan.to_bash_task_row("pi", &paths).unwrap(),
        )
        .unwrap();
        let replayer = registry();
        // Both the orphan and the live task belong to Pi. Replay from another Pi
        // session so the injected orphan-delete failure tests retry and continued
        // live-task recovery, not cross-harness access.
        replayer.set_harness(aft::harness::Harness::Pi);
        replayer.set_db_pool(Arc::clone(&conn));
        if resident {
            write_task(&paths.json, &orphan).unwrap();
            fs::write(&paths.stdout, "").unwrap();
            fs::write(&paths.stderr, "").unwrap();
            replayer
                .replay_session_for_project(storage.path(), "orphan-session", project.path())
                .unwrap();
            assert!(replayer
                .list(0)
                .iter()
                .any(|task| task.info.task_id == orphan_id));
            fs::remove_dir_all(&paths.dir).unwrap();
        }

        let owner = registry();
        owner.set_harness(aft::harness::Harness::Pi);
        owner.set_db_pool(Arc::clone(&conn));
        let live_id = owner
            .spawn(
                aft::sandbox_spawn::SpawnPlan::Unsandboxed,
                "sleep 60",
                "live-session".to_string(),
                project.path().to_path_buf(),
                Default::default(),
                aft::bash_background::HardKill::After(Duration::from_secs(90)),
                None,
                storage.path().to_path_buf(),
                10,
                true,
                false,
                Some(project.path().to_path_buf()),
            )
            .unwrap();
        let _cleanup = KillOnDrop {
            registry: &owner,
            task_id: live_id.clone(),
        };
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let row = aft::db::bash_tasks::get_bash_task(
                &conn.lock().unwrap(),
                "pi",
                "live-session",
                &live_id,
            )
            .unwrap();
            if row.is_some_and(|row| row.status == "running") {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "live task was not persisted as running"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!replayer
            .list(0)
            .iter()
            .any(|task| task.info.task_id == live_id));
        {
            let db = conn.lock().unwrap();
            let rows = aft::db::bash_tasks::list_replayable_bash_tasks_for_project(
                &db,
                "pi",
                &aft::path_identity::project_scope_key(project.path()),
            )
            .unwrap();
            assert_eq!(rows[0].task_id, orphan_id);
            assert_eq!(rows[1].task_id, live_id);
            // Reject only this delete so reads and recovery of later rows stay usable.
            db.execute_batch(&format!(
                "CREATE TRIGGER reject_orphan_delete BEFORE DELETE ON bash_tasks
                 WHEN OLD.task_id = '{orphan_id}'
                 BEGIN SELECT RAISE(FAIL, 'orphan_delete_busy'); END;"
            ))
            .unwrap();
        }
        let _ = take_logs();
        replayer
            .replay_session_for_project(storage.path(), "current-session", project.path())
            .expect("one failed orphan delete must not abort the batch");
        let live = replayer
            .list(0)
            .into_iter()
            .find(|task| task.info.task_id == live_id)
            .expect("the live row after the orphan must be rehydrated without status recovery");
        assert_eq!(live.info.status, BgTaskStatus::Running);
        let logs = take_logs();
        assert_eq!(
            logs.iter()
                .filter(|line| line.contains(orphan_id) && line.contains("orphan_delete_busy"))
                .count(),
            1,
            "the failed delete should warn once: {logs:?}"
        );
        assert!(!logs
            .iter()
            .any(|line| line.contains(orphan_id)
                && line.contains("orphaned completion already reaped")));
        assert!(aft::db::bash_tasks::get_bash_task(
            &conn.lock().unwrap(),
            "pi",
            "orphan-session",
            orphan_id
        )
        .unwrap()
        .is_some());

        conn.lock()
            .unwrap()
            .execute_batch("DROP TRIGGER reject_orphan_delete;")
            .unwrap();
        for _ in 0..2 {
            replayer
                .replay_session_for_project(storage.path(), "current-session", project.path())
                .unwrap();
        }
        assert!(aft::db::bash_tasks::get_bash_task(
            &conn.lock().unwrap(),
            "pi",
            "orphan-session",
            orphan_id
        )
        .unwrap()
        .is_none());
        let logs = take_logs();
        assert_eq!(
            logs.iter()
                .filter(|line| line.contains(orphan_id)
                    && line.contains("orphaned completion already reaped"))
                .count(),
            1
        );
    }
}

#[test]
fn foreign_session_replay_retires_completion_but_preserves_status_control() {
    let project = tempfile::tempdir().unwrap();
    let storage = spawn_storage_dir("storage");
    let task_id = {
        let mut session_a = AftProcess::spawn();
        configure_background(&mut session_a, project.path(), storage.path(), "session-a");
        let task_id = spawn_bg(&mut session_a, "session-a", "echo session-a-done", None);
        let completed = wait_for_task_metadata(storage.path(), "opencode", &task_id, "completed");
        assert_eq!(completed["exit_code"], 0);
        assert_eq!(
            read_json(storage.path(), "session-a", &task_id)["completion_delivered"],
            false
        );
        assert!(session_a.shutdown().success());
        task_id
    };

    let mut session_b = AftProcess::spawn();
    configure_background(&mut session_b, project.path(), storage.path(), "session-b");
    let foreign_drain = drain(&mut session_b, "session-b");
    assert!(
        foreign_drain["bg_completions"]
            .as_array()
            .expect("background completions array")
            .is_empty(),
        "session B received session A's completion: {foreign_drain:?}"
    );
    assert!(
        foreign_drain["pending_matches"]
            .as_array()
            .expect("pending matches array")
            .is_empty(),
        "session B received session A's watch match: {foreign_drain:?}"
    );

    let visible = status(&mut session_b, "session-b", &task_id);
    assert_eq!(
        visible["success"], true,
        "session B lost cross-session status control: {visible:?}"
    );
    assert_eq!(visible["status"], "completed");
    assert_eq!(
        read_json(storage.path(), "session-a", &task_id)["completion_delivered"],
        true,
        "foreign replay did not retire the orphaned completion"
    );
    assert!(session_b.shutdown().success());
}

#[test]
fn bash_status_cross_session_different_project_returns_not_found() {
    let project_a = tempfile::tempdir().unwrap();
    let project_b = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let first = registry();
    let task_id = first
        .spawn(
            aft::sandbox_spawn::SpawnPlan::Unsandboxed,
            "true",
            "session-a".to_string(),
            project_a.path().to_path_buf(),
            Default::default(),
            aft::bash_background::HardKill::After(Duration::from_secs(30)),
            None,
            storage.path().to_path_buf(),
            10,
            true,
            false,
            Some(project_a.path().to_path_buf()),
        )
        .unwrap();
    wait_for_path(&task_file(storage.path(), "session-a", &task_id, "exit"));

    let fresh = registry();
    assert!(fresh
        .status(
            &task_id,
            "session-b",
            Some(project_b.path()),
            Some(storage.path()),
            1024,
        )
        .is_none());
}

/// Replay opens its per-session quarantine directory before renaming invalid
/// task artifacts into it. The detached sweep used to unlink that directory
/// while it was still empty, so the following rename failed with `ENOENT` and
/// replay left the legacy artifact behind. Hold replay's recovery gate and the
/// pinned destination across the sweep to drive that interleave exactly.
#[test]
fn persisted_gc_keeps_replays_open_quarantine_destination() {
    let storage = tempfile::tempdir().unwrap();
    let session_id = "session-quarantine-race";
    let session_dir = session_tasks_dir(storage.path(), session_id);
    fs::create_dir_all(&session_dir).unwrap();
    let legacy_name = CString::new("bash-legacy1.json").unwrap();
    let legacy_path = session_dir.join("bash-legacy1.json");
    fs::write(&legacy_path, b"{}").unwrap();

    let quarantine_session = storage
        .path()
        .join("bash-tasks-quarantine")
        .join(aft::backup::hash_session(session_id));
    fs::create_dir_all(&quarantine_session).unwrap();
    let quarantined_name = CString::new("bash-legacy1.json.invalid-test").unwrap();

    let pinned_session = fs::File::open(&session_dir).unwrap();
    let pinned_destination = fs::File::open(&quarantine_session).unwrap();
    let registry = registry();
    let _recovery = registry.begin_session_recovery(storage.path(), session_id);
    registry.maybe_gc_persisted(storage.path()).unwrap();

    let renamed = unsafe {
        libc::renameat(
            pinned_session.as_raw_fd(),
            legacy_name.as_ptr(),
            pinned_destination.as_raw_fd(),
            quarantined_name.as_ptr(),
        )
    };
    assert_eq!(
        renamed,
        0,
        "persisted GC invalidated replay's pinned quarantine destination: {}",
        std::io::Error::last_os_error()
    );
    assert!(!legacy_path.exists());
    assert!(quarantine_session
        .join("bash-legacy1.json.invalid-test")
        .is_file());
}

#[test]
fn replay_continues_after_invalid_entry_quarantine_failure() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let session_id = "session-quarantine-error";
    let task_id = "bash-aaaaaaaaaaaaaaaa";
    fake_task(
        storage.path(),
        project.path(),
        session_id,
        task_id,
        BgTaskStatus::Completed,
        false,
    );

    let session_dir = session_tasks_dir(storage.path(), session_id);
    let legacy_path = session_dir.join("bash-legacy1.json");
    fs::write(&legacy_path, b"{}").unwrap();
    fs::write(storage.path().join("bash-tasks-quarantine"), b"blocked").unwrap();

    init_test_logger();
    let registry = registry();
    registry.replay_session(storage.path(), session_id).unwrap();

    assert!(
        legacy_path.exists(),
        "failed quarantine moved the invalid file"
    );
    assert!(
        registry
            .list(1024)
            .iter()
            .any(|snapshot| snapshot.info.task_id == task_id),
        "quarantine failure prevented the valid task from being replayed"
    );
    assert!(
        registry
            .drain_completions_for_session(Some(session_id))
            .iter()
            .any(|completion| completion.task_id == task_id),
        "quarantine failure prevented completion redelivery"
    );

    let logs = take_logs().join("\n");
    assert!(
        logs.contains(&legacy_path.display().to_string()),
        "quarantine warning omitted source path {}: {logs}",
        legacy_path.display()
    );
    assert!(
        logs.contains("os error"),
        "quarantine warning omitted the underlying I/O error: {logs}"
    );
}

#[test]
fn bash_status_legacy_persisted_task_is_quarantined_on_replay() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let task_id = "bash-legacy1";
    let legacy_path = write_legacy_task_json(storage.path(), "session-a", task_id, project.path());

    let same = registry();
    same.replay_session(storage.path(), "session-a").unwrap();
    // Wait for the detached sweep as well as inline replay so this assertion
    // covers the exact overlap that left the file behind on macOS CI.
    let deadline = Instant::now() + Duration::from_secs(30);
    while same.persisted_gc_thread().is_none() {
        assert!(
            Instant::now() < deadline,
            "persisted GC never finished after replay"
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    // If a legacy file remains after replay reports success, retry the same
    // quarantine rename so the failure distinguishes an I/O error from missed
    // discovery instead of showing only a bare `exists()` assertion.
    if legacy_path.exists() {
        let session_dir =
            aft::bash_background::persistence::session_tasks_dir(storage.path(), "session-a");
        aft::bash_background::persistence::quarantine_invalid_entry(
            storage.path(),
            &session_dir,
            std::ffi::OsStr::new("bash-legacy1.json"),
        )
        .expect("quarantine of the legacy metadata file failed during replay");
        panic!(
            "replay left the legacy metadata file in place, but a direct quarantine of it succeeds"
        );
    }

    let quarantine_session = storage
        .path()
        .join("bash-tasks-quarantine")
        .join(aft::backup::hash_session("session-a"));
    let quarantined = fs::read_dir(quarantine_session)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    assert!(quarantined
        .iter()
        .any(|name| name.starts_with("bash-legacy1.json.invalid.aft-quarantined-")));
}

#[test]
fn bash_kill_cross_session_still_returns_not_found() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let registry = registry();
    let task_id = registry
        .spawn(
            aft::sandbox_spawn::SpawnPlan::Unsandboxed,
            "sleep 5",
            "session-a".to_string(),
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

    let error = registry.kill(&task_id, "session-b").unwrap_err();
    assert!(error.contains("not found"));
    let _ = registry.kill(&task_id, "session-a");
}

#[test]
fn bash_kill_command_cross_session_same_project_finds_task_by_id() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let mut aft = AftProcess::spawn();
    configure_background(&mut aft, project.path(), storage.path(), "session-a");
    let task_id = spawn_bg(&mut aft, "session-a", "sleep 5", None);

    let killed = aft.send(
        &json!({
            "id": "kill-cross-session",
            "session_id": "session-b",
            "command": "bash_kill",
            "params": { "task_id": task_id }
        })
        .to_string(),
    );

    assert_eq!(killed["success"], true, "kill failed: {killed:?}");
    assert_eq!(killed["status"], "killed");
    assert!(aft.shutdown().success());
}

#[test]
fn bash_promote_cross_session_still_returns_not_found() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let registry = registry();
    let task_id = registry
        .spawn(
            aft::sandbox_spawn::SpawnPlan::Unsandboxed,
            "sleep 5",
            "session-a".to_string(),
            project.path().to_path_buf(),
            Default::default(),
            aft::bash_background::HardKill::After(Duration::from_secs(30)),
            None,
            storage.path().to_path_buf(),
            10,
            false,
            false,
            Some(project.path().to_path_buf()),
        )
        .unwrap();

    let error = registry.promote(&task_id, "session-b").unwrap_err();
    assert!(error.contains("not found"));
    let _ = registry.kill(&task_id, "session-a");
}

#[test]
fn gc_persisted_deletes_delivered_terminals_older_than_grace() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    for idx in 0..5 {
        let paths = fake_task(
            storage.path(),
            project.path(),
            SESSION,
            &format!("bash-{idx:016x}"),
            BgTaskStatus::Completed,
            true,
        );
        set_mtime(&paths.json, Duration::from_secs(25 * 60 * 60));
    }

    let deleted = registry().maybe_gc_persisted(storage.path()).unwrap();

    assert_eq!(deleted, 5);
    match fs::read_dir(session_tasks_dir(storage.path(), SESSION)) {
        Ok(mut entries) => assert!(entries.next().is_none(), "GC should leave no task entries"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => panic!("failed to read task session after GC: {error}"),
    }
}

#[test]
fn gc_persisted_keeps_undelivered_terminals() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let paths = fake_task(
        storage.path(),
        project.path(),
        SESSION,
        "bash-0000000000000110",
        BgTaskStatus::Completed,
        false,
    );
    set_mtime(&paths.json, Duration::from_secs(25 * 60 * 60));

    assert_eq!(registry().maybe_gc_persisted(storage.path()).unwrap(), 0);
    assert!(paths.json.exists());
}

#[test]
fn gc_persisted_keeps_recent_files() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let paths = fake_task(
        storage.path(),
        project.path(),
        SESSION,
        "bash-0000000000000111",
        BgTaskStatus::Completed,
        true,
    );
    set_mtime(&paths.json, Duration::from_secs(60 * 60));

    assert_eq!(registry().maybe_gc_persisted(storage.path()).unwrap(), 0);
    assert!(paths.json.exists());
}

#[test]
fn gc_persisted_quarantines_corrupt_json() {
    let storage = tempfile::tempdir().unwrap();
    let paths = task_paths(storage.path(), SESSION, "bash-0000000000000112").unwrap();
    fs::create_dir_all(&paths.dir).unwrap();
    fs::write(&paths.json, "not-json").unwrap();
    fs::write(&paths.stdout, "stdout").unwrap();
    fs::write(&paths.stderr, "stderr").unwrap();
    fs::write(&paths.exit, "0").unwrap();
    set_mtime(&paths.json, Duration::from_secs(25 * 60 * 60));

    assert_eq!(registry().maybe_gc_persisted(storage.path()).unwrap(), 0);

    assert!(!paths.json.exists());
    assert!(!paths.stdout.exists());
    assert!(!paths.stderr.exists());
    assert!(!paths.exit.exists());
    let quarantine_session = storage
        .path()
        .join("bash-tasks-quarantine")
        .join(aft::backup::hash_session(SESSION));
    let quarantined = fs::read_dir(quarantine_session)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    assert_eq!(quarantined.len(), 4);
    assert!(quarantined
        .iter()
        .any(|name| { name.starts_with("bash-0000000000000112.json.invalid.aft-quarantined-") }));
}

#[test]
fn maybe_gc_persisted_cleans_quarantine_older_than_30_days() {
    let storage = tempfile::tempdir().unwrap();
    let quarantine_session = storage
        .path()
        .join("bash-tasks-quarantine")
        .join(aft::backup::hash_session(SESSION));
    fs::create_dir_all(&quarantine_session).unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let set_aside = |task: &str, days: u64| {
        quarantine_session.join(format!(
            "bash-{task}.json.corrupt.aft-quarantined-{}-0123456789abcdef",
            now - days * 24 * 60 * 60
        ))
    };
    let old = set_aside("old", 31);
    let recent = set_aside("recent", 1);
    let undated = quarantine_session.join("bash-undated.json.corrupt-1");
    fs::write(&old, "old").unwrap();
    fs::write(&recent, "recent").unwrap();
    fs::write(&undated, "undated").unwrap();

    assert_eq!(registry().maybe_gc_persisted(storage.path()).unwrap(), 0);

    assert!(!old.exists());
    assert!(recent.exists());
    // An earlier AFT's name says nothing about the time: it gets one now.
    assert!(!undated.exists());
    let dated = fs::read_dir(&quarantine_session)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("bash-undated.json.corrupt-1.aft-quarantined-"))
        .count();
    assert_eq!(dated, 1);
}

#[test]
fn maybe_gc_persisted_continues_after_per_task_deletion_failure() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let failing = fake_task(
        storage.path(),
        project.path(),
        "session-fail",
        "bash-0000000000000113",
        BgTaskStatus::Completed,
        true,
    );
    let succeeding = fake_task(
        storage.path(),
        project.path(),
        "session-ok",
        "bash-0000000000000114",
        BgTaskStatus::Completed,
        true,
    );
    set_mtime(&failing.json, Duration::from_secs(25 * 60 * 60));
    set_mtime(&succeeding.json, Duration::from_secs(25 * 60 * 60));
    chmod(&failing.dir, 0o555);

    let deleted = registry().maybe_gc_persisted(storage.path()).unwrap();

    chmod(&failing.dir, 0o755);
    assert_eq!(deleted, 1);
    assert!(failing.json.exists());
    assert!(!succeeding.json.exists());
}

#[test]
fn quarantine_corrupt_json_moves_siblings_too() {
    let storage = tempfile::tempdir().unwrap();
    let paths = task_paths(storage.path(), SESSION, "bash-0000000000000115").unwrap();
    fs::create_dir_all(&paths.dir).unwrap();
    fs::write(&paths.json, "not-json").unwrap();
    for extension in ["stdout", "stderr", "exit", "ps1", "bat", "sh"] {
        fs::write(
            paths.dir.join(format!("bash-0000000000000115.{extension}")),
            extension,
        )
        .unwrap();
    }
    set_mtime(&paths.json, Duration::from_secs(25 * 60 * 60));

    assert_eq!(registry().maybe_gc_persisted(storage.path()).unwrap(), 0);

    assert!(
        task_bundle_files(&paths).iter().all(|path| !path.exists()),
        "corrupt flat bundle siblings remained"
    );
    let quarantine_session = storage
        .path()
        .join("bash-tasks-quarantine")
        .join(aft::backup::hash_session(SESSION));
    let quarantined = fs::read_dir(quarantine_session)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    for extension in ["json", "stdout", "stderr", "exit", "ps1", "bat", "sh"] {
        assert!(
            quarantined.iter().any(|name| name.starts_with(&format!(
                "bash-0000000000000115.{extension}.invalid.aft-quarantined-"
            ))),
            "missing quarantined {extension} sibling in {quarantined:?}"
        );
    }
}

#[test]
fn bash_status_cross_session_canonicalizes_paths() {
    let canonical_project = tempfile::tempdir().unwrap();
    let alias_parent = tempfile::tempdir().unwrap();
    let alias_project = alias_parent.path().join("project-link");
    std::os::unix::fs::symlink(canonical_project.path(), &alias_project).unwrap();
    let storage = tempfile::tempdir().unwrap();
    let task_id = "bash-0000000000000116";
    fake_task(
        storage.path(),
        &alias_project,
        "session-a",
        task_id,
        BgTaskStatus::Completed,
        true,
    );

    let snapshot = registry()
        .status(
            task_id,
            "session-b",
            Some(canonical_project.path()),
            Some(storage.path()),
            1024,
        )
        .expect("cross-session status should match canonical project paths");

    assert_eq!(snapshot.info.status, BgTaskStatus::Completed);
}

#[test]
fn cleanup_finished_deletes_disk_bundle_of_delivered_terminal() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let registry = registry();
    let task_id = registry
        .spawn(
            aft::sandbox_spawn::SpawnPlan::Unsandboxed,
            "sleep 5",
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
    let paths = resolve_task_layout(&session_tasks_dir(storage.path(), SESSION), &task_id)
        .unwrap()
        .paths;
    registry.kill(&task_id, SESSION).unwrap();
    assert_eq!(
        registry.drain_completions_for_session(Some(SESSION)).len(),
        1
    );
    assert_eq!(
        registry
            .ack_completions_for_session(Some(SESSION), std::slice::from_ref(&task_id))
            .len(),
        1
    );

    registry.cleanup_finished(Duration::ZERO);

    assert!(registry
        .status(&task_id, SESSION, None, None, 1024)
        .is_none());
    assert!(!paths.json.exists());
    assert!(!paths.stdout.exists());
    assert!(!paths.stderr.exists());
    assert!(!paths.exit.exists());
    assert!(
        !paths.session_dir.exists(),
        "finished-task cleanup left an empty session directory"
    );
}

#[test]
#[cfg(any(debug_assertions, feature = "test-timing-hooks"))]
fn cleanup_finished_does_not_block_other_registry_operations_during_delete() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let registry = registry();
    let removable = registry
        .spawn(
            aft::sandbox_spawn::SpawnPlan::Unsandboxed,
            "sleep 5",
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
    let live = registry
        .spawn(
            aft::sandbox_spawn::SpawnPlan::Unsandboxed,
            "sleep 5",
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
    registry.kill(&removable, SESSION).unwrap();
    assert_eq!(
        registry.drain_completions_for_session(Some(SESSION)).len(),
        1
    );
    assert_eq!(
        registry
            .ack_completions_for_session(Some(SESSION), std::slice::from_ref(&removable))
            .len(),
        1
    );
    let removable_dir =
        resolve_task_layout(&session_tasks_dir(storage.path(), SESSION), &removable)
            .unwrap()
            .paths
            .dir;
    let mut delete_gate = registry.park_finished_delete_for_test(&removable);
    let cleanup_registry = registry.clone();
    let (cleanup_done_tx, cleanup_done_rx) = std::sync::mpsc::channel();
    let cleanup_thread = std::thread::spawn(move || {
        cleanup_registry.cleanup_finished(Duration::ZERO);
        cleanup_done_tx.send(()).unwrap();
    });
    let join_bound = Duration::from_secs(5);
    delete_gate
        .wait_until_parked(join_bound)
        .expect("cleanup must reach the task's filesystem-delete boundary");
    assert!(
        removable_dir.exists(),
        "task folder must exist while delete is parked"
    );

    let status_registry = registry.clone();
    let status_storage = storage.path().to_path_buf();
    let status_live = live.clone();
    let (status_done_tx, status_done_rx) = std::sync::mpsc::channel();
    let status_thread = std::thread::spawn(move || {
        let snapshot = status_registry.status(
            &status_live,
            SESSION,
            None,
            Some(status_storage.as_path()),
            1024,
        );
        status_done_tx.send(snapshot).unwrap();
    });

    // No release has been sent and the gate never releases itself. Receiving a
    // snapshot here proves status completed during deletion, not before it.
    // The join bound only diagnoses a deadlock, rather than measuring latency.
    let status_while_parked = status_done_rx.recv_timeout(join_bound);
    assert!(
        matches!(
            cleanup_done_rx.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        ),
        "cleanup must remain parked until the delete fence is released"
    );
    delete_gate.release();
    cleanup_done_rx
        .recv_timeout(join_bound)
        .expect("cleanup must finish after the delete fence is released");
    cleanup_thread.join().unwrap();
    if status_while_parked.is_err() {
        // Unpark deletion before reporting a failed lock fence so a blocked
        // status worker can settle instead of leaking into another test.
        let _ = status_done_rx
            .recv_timeout(join_bound)
            .expect("status must settle after deletion is released");
    }
    status_thread.join().unwrap();
    assert!(
        !removable_dir.exists(),
        "cleanup must remove the task folder"
    );
    let _ = registry.kill(&live, SESSION);
    let snapshot = status_while_parked.expect(
        "status() did not complete while task deletion was parked; cleanup_finished may hold the registry lock across deletion",
    );
    assert!(snapshot.is_some(), "live task status disappeared");
}

#[test]
fn cleanup_finished_retains_undelivered_terminals() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let registry = registry();
    let task_id = registry
        .spawn(
            aft::sandbox_spawn::SpawnPlan::Unsandboxed,
            "sleep 5",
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
    registry.kill(&task_id, SESSION).unwrap();

    registry.cleanup_finished(Duration::ZERO);

    assert!(registry
        .status(&task_id, SESSION, None, None, 1024)
        .is_some());
}

/// Task metadata is republished by writing a temporary file and renaming it
/// over the old name. A reader that opened the previous file microseconds
/// earlier finds it at zero links and is told the artifact was concurrently
/// replaced. That is a routine write landing, not a damaged layout, so the
/// layout resolver must not report it as a failure to resolve: the persisted
/// sweep quarantines every layout it cannot resolve, which would rename a
/// healthy task's whole bundle away while its own metadata was being written.
///
/// The window is one rename wide, so the test drives both sides in a loop and
/// asserts the bundle is still there afterwards. It can therefore miss the race
/// on a very slow machine, but it can never fail on code that handles it.
#[test]
fn gc_persisted_keeps_a_task_whose_metadata_is_being_rewritten() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let task_id = "bash-0000000000000119";
    // Running and undelivered: the sweep's delete path cannot apply to this
    // task at all, so anything that removes it came from the quarantine path.
    let paths = fake_task(
        storage.path(),
        project.path(),
        SESSION,
        task_id,
        BgTaskStatus::Running,
        false,
    );

    let stop = Arc::new(AtomicBool::new(false));
    let writer_stop = Arc::clone(&stop);
    let json_path = paths.json.clone();
    let project_path = project.path().to_path_buf();
    // Stands in for replay rewriting a recovered task's metadata.
    let writer = std::thread::spawn(move || {
        let mut metadata = PersistedTask::starting(
            task_id.to_string(),
            SESSION.to_string(),
            "true".to_string(),
            project_path.clone(),
            Some(project_path),
            None,
            true,
            true,
        );
        metadata.status = BgTaskStatus::Running;
        while !writer_stop.load(Ordering::SeqCst) {
            write_task(&json_path, &metadata).unwrap();
        }
    });

    let registry = registry();
    let mut swept = 0;
    while swept < 4_000 && paths.json.exists() {
        registry.maybe_gc_persisted(storage.path()).unwrap();
        swept += 1;
    }
    stop.store(true, Ordering::SeqCst);
    writer.join().unwrap();

    let quarantine = storage.path().join("bash-tasks-quarantine");
    assert!(
        !quarantine.exists(),
        "sweep {swept} quarantined a task while its metadata was being rewritten"
    );
    assert!(
        paths.json.exists(),
        "sweep {swept} removed a task while its metadata was being rewritten"
    );
}

/// Replay and the persisted sweep both walk the same session task directory,
/// and replay's recovery rewrites the metadata of every task it restores. A
/// sweep that reads that directory mid-recovery judges tasks by what it caught
/// in flight, so it can delete or quarantine a bundle the recovery just put
/// back. The two must be ordered: while a session is being recovered the sweep
/// leaves it alone and picks it up afterwards.
///
/// The recovery gate is held by this test rather than timed, so the sweep runs
/// at an exactly chosen point on either side of it.
#[test]
fn gc_persisted_defers_a_session_under_replay_recovery() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let paths = fake_task(
        storage.path(),
        project.path(),
        SESSION,
        "bash-0000000000000120",
        BgTaskStatus::Completed,
        true,
    );
    // Delivered, terminal and past the grace period: a bundle the sweep is
    // entitled to delete the moment no recovery is in flight.
    set_mtime(&paths.json, Duration::from_secs(25 * 60 * 60));
    let registry = registry();

    {
        let _recovery = registry.begin_session_recovery(storage.path(), SESSION);
        assert_eq!(
            registry.maybe_gc_persisted(storage.path()).unwrap(),
            0,
            "sweep collected a session while replay was recovering it"
        );
        assert!(
            paths.json.exists(),
            "sweep removed a task from a session replay was recovering"
        );
    }

    assert_eq!(
        registry.maybe_gc_persisted(storage.path()).unwrap(),
        1,
        "sweep must collect the bundle once the recovery is done"
    );
    assert!(!paths.json.exists());
}

#[test]
fn replay_session_recovers_killing_state() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let paths = fake_task(
        storage.path(),
        project.path(),
        SESSION,
        "bash-0000000000000117",
        BgTaskStatus::Killing,
        false,
    );
    fs::write(&paths.exit, "0").unwrap();

    registry().replay_session(storage.path(), SESSION).unwrap();
    let replayed = read_json(storage.path(), SESSION, "bash-0000000000000117");

    assert_eq!(replayed["status"], "completed");
    assert_eq!(replayed["exit_code"], 0);
    assert_eq!(
        replayed["status_reason"],
        "recovered from inconsistent killing state on replay"
    );
}

/// The persisted GC walks the whole shared storage root, so it must not run
/// on the thread that called replay: in standalone mode that caller is the
/// request loop, and the first request after configure waited on it (2.4 s on
/// a warm box; past the plugin's 5 s timeout under load). The GC thread name
/// is recorded by the run itself, so the assertion is about where it ran, not
/// how long it took.
#[test]
fn replay_runs_persisted_gc_off_the_calling_thread() {
    let storage = tempfile::tempdir().unwrap();
    let registry = registry();
    registry.replay_session(storage.path(), SESSION).unwrap();

    let deadline = Instant::now() + Duration::from_secs(15);
    let thread = loop {
        if let Some(name) = registry.persisted_gc_thread() {
            break name;
        }
        assert!(
            Instant::now() < deadline,
            "persisted GC never ran after replay"
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(thread, "aft-bash-task-gc");
    assert_ne!(
        Some(thread.as_str()),
        std::thread::current().name(),
        "persisted GC ran on the replay caller's thread"
    );
}

#[test]
fn replay_runs_maybe_gc_persisted_once() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let registry = registry();
    registry.replay_session(storage.path(), SESSION).unwrap();
    // The first replay's GC runs detached; the fixture below is aged past the
    // GC threshold on purpose, so it must be planted only after that sweep has
    // finished or the first run (not a second) deletes it.
    let deadline = Instant::now() + Duration::from_secs(15);
    while registry.persisted_gc_thread().is_none() {
        assert!(
            Instant::now() < deadline,
            "first persisted GC never finished after replay"
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    let paths = fake_task(
        storage.path(),
        project.path(),
        SESSION,
        "bash-0000000000000118",
        BgTaskStatus::Completed,
        true,
    );
    set_mtime(&paths.json, Duration::from_secs(25 * 60 * 60));
    registry.replay_session(storage.path(), SESSION).unwrap();

    assert!(
        paths.json.exists(),
        "second replay must not run persisted GC again"
    );
}

#[test]
fn spawn_detached_survives_parent_restart() {
    let project = tempfile::tempdir().unwrap();
    let storage = spawn_storage_dir("storage");

    // The task must still be running when the restarted process rehydrates
    // it. A fixed-duration sleep races the restart under CI load, so gate the
    // task's exit on a sentinel file the test controls instead.
    let stop_file = project.path().join("stop-detached-task");
    // Declare after both TempDirs: Rust drops locals in reverse declaration order,
    // so this guard writes the sentinel before either TempDir removes its directory.
    let _stop_guard = ReleaseOnDrop::new(stop_file.clone());
    let command = format!(
        "polls=0; while [ ! -e '{}' ] && [ \"$polls\" -lt 6000 ]; do sleep 0.1; polls=$((polls + 1)); done; if [ ! -e '{}' ]; then printf 'gate-timeout\\n'; fi",
        stop_file.display(),
        stop_file.display(),
    );

    let task_id = {
        let mut aft = AftProcess::spawn();
        configure_background(&mut aft, project.path(), storage.path(), SESSION);
        let task_id = spawn_bg(&mut aft, SESSION, &command, None);
        assert!(aft.shutdown().success());
        task_id
    };

    let mut aft = AftProcess::spawn();
    configure_background(&mut aft, project.path(), storage.path(), SESSION);
    let running = status(&mut aft, SESSION, &task_id);
    assert_eq!(
        running["success"], true,
        "task was not rehydrated: {running:?}"
    );
    assert_eq!(running["status"], "running");

    drop(_stop_guard);
    let completed = wait_for_status(&mut aft, SESSION, &task_id, "completed");
    assert_eq!(completed["exit_code"], 0);
    assert!(aft.shutdown().success());
}

#[test]
fn wake_sessions_inventory_recovers_only_the_bound_roots_unsettled_sessions() {
    let project = tempfile::tempdir().unwrap();
    let foreign = tempfile::tempdir().unwrap();
    let storage = spawn_storage_dir("storage");
    let stop_file = project.path().join("release-wake-task");
    let stop_guard = ReleaseOnDrop::new(stop_file.clone());
    let wait = format!(
        "polls=0; while [ ! -e {} ] && [ \"$polls\" -lt 600 ]; do sleep 0.1; polls=$((polls + 1)); done",
        shell_quote_path(&stop_file),
    );
    let mut other = AftProcess::spawn();
    configure_background(&mut other, foreign.path(), storage.path(), "foreign");
    let foreign_pending = spawn_bg(&mut other, "foreign", "printf foreign", None);
    wait_for_completion_frame(&mut other, &foreign_pending);
    assert!(other.shutdown().success());

    let mut original = AftProcess::spawn();
    configure_background(&mut original, project.path(), storage.path(), "pending");
    let pending = spawn_bg(&mut original, "pending", "printf pending", None);
    wait_for_completion_frame(&mut original, &pending);
    let running = spawn_bg(&mut original, "running", &wait, None);
    assert!(original.shutdown().success());

    let mut replacement = AftProcess::spawn();
    let configured = replacement.send(&json!({
        "id": "configure-wake-inventory",
        "command": "configure",
        "harness": "opencode",
        "project_root": project.path(),
        "storage_dir": storage.path(),
        "retain_unrouted_completions": true,
        "config": user_config(json!({ "bash": { "rewrite": false, "compress": false, "background": true } })),
    }).to_string());
    assert_eq!(configured["success"], true, "configure: {configured}");
    let inventory = |aft: &mut AftProcess| {
        let response = aft
            .send(&json!({ "id": "wake-inventory", "command": "bash_wake_sessions" }).to_string());
        assert_eq!(response["success"], true, "inventory: {response}");
        assert_eq!(response["complete"], true, "inventory: {response}");
        response["session_ids"].clone()
    };
    assert_eq!(inventory(&mut replacement), json!(["pending", "running"]));
    assert_eq!(
        drain(&mut replacement, "pending")["bg_completions"][0]["task_id"],
        pending
    );
    assert_eq!(
        ack(&mut replacement, "pending", &pending)["acked_task_ids"],
        json!([pending])
    );
    assert_eq!(inventory(&mut replacement), json!(["running"]));
    drop(stop_guard);
    wait_for_completion_frame(&mut replacement, &running);
    assert!(replacement.shutdown().success());
}

#[test]
fn configure_replays_background_tasks_from_default_storage_dir() {
    assert_configure_replays_from_default_storage(false);
}

#[cfg(feature = "test-timing-hooks")]
#[test]
fn configure_replays_disk_only_completion_after_initial_batch() {
    assert_configure_replays_from_default_storage(true);
}

fn assert_configure_replays_from_default_storage(disk_only: bool) {
    let project = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let storage = cache.path().join("aft");
    let mut forensics = TaskForensics {
        storage: &storage,
        spawned_at: Instant::now(),
    };

    let task_id = {
        let mut aft = AftProcess::spawn_with_env(&[("AFT_CACHE_DIR", cache.path().as_os_str())]);
        configure_background_without_storage(&mut aft, project.path(), SESSION);
        forensics.spawned_at = Instant::now();
        let task_id = spawn_bg(&mut aft, SESSION, "printf default-replay", None);
        wait_for_path_with_diagnostics(&task_file(&storage, SESSION, &task_id, "exit"), || {
            forensics.describe(&mut aft, &task_id)
        });
        assert!(aft.shutdown().success());
        task_id
    };

    if disk_only {
        erase_persisted_task_row(&storage, "opencode", SESSION, &task_id);
    }
    let mut env = vec![("AFT_CACHE_DIR", cache.path().as_os_str())];
    if disk_only {
        // Opening the session directory consumes the first scan entry. Its task
        // is recovered in a later maintenance pass, not configure's first
        // bounded disk batch.
        env.push((
            "AFT_TEST_BASH_REPLAY_SCAN_ENTRY_BUDGET",
            std::ffi::OsStr::new("1"),
        ));
    }
    let mut aft = AftProcess::spawn_with_env(&env);
    configure_background_without_storage(&mut aft, project.path(), SESSION);
    // Configure replays one bounded disk batch before dispatch resumes. Observe
    // the completion queue itself: status would recover the task on demand and
    // could hide a broken configure continuation.
    let started = Instant::now();
    let drained = loop {
        let drained = drain(&mut aft, SESSION);
        assert_eq!(drained["success"], true, "drain failed: {drained:?}");
        if drained["bg_completions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|completion| completion["task_id"] == task_id)
        {
            break drained;
        }
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "replay did not publish completion for {task_id}: {drained:?}"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    let completion = drained["bg_completions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|completion| completion["task_id"] == task_id)
        .unwrap_or_else(|| {
            panic!(
                "missing replayed completion: {drained:?}\n{}",
                forensics.describe(&mut aft, &task_id)
            )
        });

    assert_eq!(completion["status"], "completed");
    assert_eq!(completion["exit_code"], 0);
    assert!(completion["output_preview"]
        .as_str()
        .unwrap()
        .contains("default-replay"));
    let acked = ack(&mut aft, SESSION, &task_id);
    assert_eq!(acked["success"], true, "ack failed: {acked:?}");
    assert!(drain(&mut aft, SESSION)["bg_completions"]
        .as_array()
        .unwrap()
        .iter()
        .all(|completion| completion["task_id"] != task_id));
    assert!(aft.shutdown().success());
}

#[test]
fn exit_file_atomicity_many_short_tasks() {
    let project = tempfile::tempdir().unwrap();
    let storage = spawn_storage_dir("storage");
    let mut aft = AftProcess::spawn();
    configure_background(&mut aft, project.path(), storage.path(), SESSION);

    let task_ids = (0..12)
        .map(|_| spawn_bg(&mut aft, SESSION, "true", None))
        .collect::<Vec<_>>();

    for task_id in &task_ids {
        let exit_path = task_file(storage.path(), SESSION, task_id, "exit");
        let started = Instant::now();
        loop {
            if exit_path.exists() {
                let content = fs::read_to_string(&exit_path).unwrap();
                if !content.trim().is_empty() {
                    assert_eq!(
                        content.trim(),
                        "0",
                        "partial exit marker for {task_id}: {content:?}"
                    );
                    break;
                }
            }
            assert!(started.elapsed() < Duration::from_secs(4));
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    assert!(aft.shutdown().success());
}

#[test]
fn pre_spawn_metadata_starting_replays_as_failed() {
    let storage = tempfile::tempdir().unwrap();
    let task_id = "bash-0000000000000119";
    let metadata = PersistedTask::starting(
        task_id.to_string(),
        SESSION.to_string(),
        "true".to_string(),
        tempfile::tempdir().unwrap().path().to_path_buf(),
        Some(tempfile::tempdir().unwrap().path().to_path_buf()),
        None,
        true,
        true,
    );
    let path = session_tasks_dir(storage.path(), SESSION).join(format!("{task_id}.json"));
    write_task(&path, &metadata).unwrap();

    let registry = BgTaskRegistry::new(Arc::new(Mutex::new(None)));
    registry.replay_session(storage.path(), SESSION).unwrap();
    let replayed = read_json(storage.path(), SESSION, task_id);
    assert_eq!(replayed["status"], "failed");
    assert_eq!(replayed["status_reason"], "spawn aborted");
    let completions = registry.drain_completions_for_session(Some(SESSION));
    assert_eq!(completions.len(), 1);
    assert_eq!(completions[0].status, BgTaskStatus::Failed);
    assert_eq!(
        registry.ack_completions_for_session(Some(SESSION), &[task_id.to_string()]),
        vec![task_id.to_string()]
    );
    assert_eq!(
        read_json(storage.path(), SESSION, task_id)["completion_delivered"],
        true
    );
}

#[test]
fn terminal_state_monotonic_killed_wins_late_exit_file() {
    let project = tempfile::tempdir().unwrap();
    let storage = spawn_storage_dir("storage");
    let mut aft = AftProcess::spawn();
    configure_background(&mut aft, project.path(), storage.path(), SESSION);
    let task_id = spawn_bg(&mut aft, SESSION, "sleep 5", None);

    let killed = aft.send(
        &json!({
            "id": "kill-monotonic",
            "session_id": SESSION,
            "command": "bash_kill",
            "params": { "task_id": task_id }
        })
        .to_string(),
    );
    assert_eq!(killed["status"], "killed");
    fs::write(task_file(storage.path(), SESSION, &task_id, "exit"), "0").unwrap();

    let after = status(&mut aft, SESSION, &task_id);
    assert_eq!(after["status"], "killed");
    assert_eq!(
        read_json(storage.path(), SESSION, &task_id)["status"],
        "killed"
    );
    assert!(aft.shutdown().success());
}

#[test]
fn originating_session_restart_drains_completion_exactly_once_then_acks() {
    let project = tempfile::tempdir().unwrap();
    let storage = spawn_storage_dir("storage");
    let task_id = {
        let mut first_session = AftProcess::spawn();
        configure_background(&mut first_session, project.path(), storage.path(), SESSION);
        let task_id = spawn_bg(&mut first_session, SESSION, "echo durable", None);
        let _ = wait_for_task_metadata(storage.path(), "opencode", &task_id, "completed");
        assert_eq!(
            read_json(storage.path(), SESSION, &task_id)["completion_delivered"],
            false
        );
        assert!(first_session.shutdown().success());
        task_id
    };

    let mut restarted_session = AftProcess::spawn();
    configure_background(
        &mut restarted_session,
        project.path(),
        storage.path(),
        SESSION,
    );
    let first_drain = drain(&mut restarted_session, SESSION);
    assert_eq!(
        first_drain["bg_completions"]
            .as_array()
            .expect("background completions array")
            .iter()
            .filter(|completion| completion["task_id"] == task_id)
            .count(),
        1,
        "originating session did not receive exactly one completion: {first_drain:?}"
    );
    assert_eq!(
        read_json(storage.path(), SESSION, &task_id)["completion_delivered"],
        false
    );

    let acked = ack(&mut restarted_session, SESSION, &task_id);
    assert_eq!(acked["success"], true, "ack failed: {acked:?}");
    assert_eq!(
        read_json(storage.path(), SESSION, &task_id)["completion_delivered"],
        true
    );
    let after_ack = drain(&mut restarted_session, SESSION);
    assert!(
        after_ack["bg_completions"]
            .as_array()
            .expect("background completions array")
            .iter()
            .all(|completion| completion["task_id"] != task_id),
        "acked completion remained drainable: {after_ack:?}"
    );
    assert!(restarted_session.shutdown().success());
}

#[test]
fn pi_erased_bundle_notification_is_not_replayed_after_ack_and_second_restart() {
    let project = tempfile::tempdir().unwrap();
    let storage = spawn_storage_dir("storage");
    let release = project.path().join("release-erased-bundle");

    let task_id = {
        let mut aft = AftProcess::spawn();
        configure_background_for_harness(&mut aft, project.path(), storage.path(), SESSION, "pi");
        let command = format!(
            "{}; printf 'completed\\n'",
            crate::test_helpers::test_gate::gate_exists(&shell_quote_path(&release), "sleep 0.05")
        );
        let task_id = spawn_bg(&mut aft, SESSION, &command, Some(30_000));
        let registered = notify_once(&mut aft, SESSION, &task_id, "never-matches");
        assert_eq!(
            registered["success"], true,
            "watch registration failed: {registered:?}"
        );
        fs::write(&release, "release").unwrap();
        let _ = wait_for_task_metadata(storage.path(), "pi", &task_id, "completed");
        let frame = wait_for_pattern_frame(&mut aft, &task_id);
        assert_eq!(frame["reason"], "task_exit");
        assert!(aft.shutdown().success());
        task_id
    };

    let resolved = resolve_task_layout(&session_tasks_dir(storage.path(), SESSION), &task_id)
        .expect("resolve completed task bundle before erasing it");
    assert_eq!(
        task_bundle_files(&resolved.paths),
        vec![resolved.paths.dir.clone()]
    );
    fs::remove_dir_all(&resolved.paths.dir).expect("erase completed task bundle");

    let mut replay = AftProcess::spawn();
    configure_background_for_harness(&mut replay, project.path(), storage.path(), SESSION, "pi");
    let first_drain = drain(&mut replay, SESSION);
    let first_matches = first_drain["pending_matches"]
        .as_array()
        .expect("pending matches array");
    assert_eq!(
        first_matches
            .iter()
            .filter(|entry| entry["task_id"] == task_id)
            .count(),
        1,
        "erased bundle notification must replay exactly once before ack: {first_drain:?}"
    );
    let acked = ack(&mut replay, SESSION, &task_id);
    assert!(
        acked["acked_task_ids"]
            .as_array()
            .expect("acked task IDs")
            .iter()
            .any(|entry| entry == &task_id),
        "erased bundle notification ack failed: {acked:?}"
    );
    assert!(replay.shutdown().success());

    let mut second_replay = AftProcess::spawn();
    configure_background_for_harness(
        &mut second_replay,
        project.path(),
        storage.path(),
        SESSION,
        "pi",
    );
    let second_drain = drain(&mut second_replay, SESSION);
    assert!(
        second_drain["pending_matches"]
            .as_array()
            .expect("pending matches array")
            .iter()
            .all(|entry| entry["task_id"] != task_id),
        "acked erased-bundle notification re-delivered after second restart: {second_drain:?}"
    );
    assert!(
        second_drain["bg_completions"]
            .as_array()
            .expect("background completions array")
            .iter()
            .all(|entry| entry["task_id"] != task_id),
        "acked erased-bundle completion re-delivered after second restart: {second_drain:?}"
    );
    assert!(second_replay.shutdown().success());
}

#[test]
fn erased_watch_is_process_local_and_never_replays_to_a_foreign_session() {
    const HARNESS: &str = "pi";
    const ORIGINATING_SESSION: &str = "session-a";
    const FOREIGN_SESSION: &str = "session-b";

    let project = tempfile::tempdir().unwrap();
    let storage = spawn_storage_dir("storage");
    let release = project.path().join("release-foreign-erased-watch");

    let mut session_a = AftProcess::spawn();
    configure_background_for_harness(
        &mut session_a,
        project.path(),
        storage.path(),
        ORIGINATING_SESSION,
        HARNESS,
    );
    // The task can outlive the AFT process this test kills, and then nothing
    // kills it at its timeout. Bound the loop itself: it also ends when the
    // test's temp directory disappears or after two minutes, so a test that
    // fails before writing the release file cannot leave it polling forever.
    let command = format!(
        "end=$((SECONDS + 120)); while [ ! -e {} ] && [ -d {} ] && [ $SECONDS -lt $end ]; do sleep 0.05; done",
        shell_quote_path(&release),
        shell_quote_path(release.parent().expect("release file has a parent"))
    );
    let task_id = spawn_bg(&mut session_a, ORIGINATING_SESSION, &command, Some(30_000));
    let registered = notify(
        &mut session_a,
        ORIGINATING_SESSION,
        &task_id,
        "never-matches",
        false,
    );
    assert_eq!(
        registered["success"], true,
        "watch registration failed: {registered:?}"
    );
    let child_pid = status(&mut session_a, ORIGINATING_SESSION, &task_id)["child_pid"]
        .as_u64()
        .expect("running child PID") as u32;

    let _ = erase_persisted_task_row(storage.path(), HARNESS, ORIGINATING_SESSION, &task_id);
    // The process running the task writes its erased row again.
    wait_for_task_row(storage.path(), HARNESS, ORIGINATING_SESSION, &task_id);

    sigkill_aft(session_a);
    // With the originating process gone nothing restores the rows; erase the
    // task and its watches, the state an erased task leaves behind.
    erase_persisted_task_and_watch_rows(storage.path(), HARNESS, ORIGINATING_SESSION, &task_id);
    fs::write(&release, "release").unwrap();
    wait_for_process_exit(child_pid);
    let resolved = resolve_task_layout(
        &session_tasks_dir(storage.path(), ORIGINATING_SESSION),
        &task_id,
    )
    .expect("resolve task bundle before erasing it");
    fs::remove_dir_all(&resolved.paths.dir).expect("erase task bundle");

    let mut session_b = AftProcess::spawn();
    configure_background_for_harness(
        &mut session_b,
        project.path(),
        storage.path(),
        FOREIGN_SESSION,
        HARNESS,
    );
    let foreign_drain = drain(&mut session_b, FOREIGN_SESSION);
    assert!(
        foreign_drain["pending_matches"]
            .as_array()
            .expect("pending matches array")
            .iter()
            .all(|entry| entry["task_id"] != task_id),
        "session B received session A's watch tombstone: {foreign_drain:?}"
    );
    assert!(
        foreign_drain["bg_completions"]
            .as_array()
            .expect("background completions array")
            .iter()
            .all(|entry| entry["task_id"] != task_id),
        "session B received session A's completion: {foreign_drain:?}"
    );
    let row_gone_after_b_replay =
        persisted_watch_rows_for_harness(storage.path(), HARNESS, ORIGINATING_SESSION, &task_id)
            .is_empty();
    assert!(session_b.shutdown().success());

    let mut second_replay = AftProcess::spawn();
    configure_background_for_harness(
        &mut second_replay,
        project.path(),
        storage.path(),
        ORIGINATING_SESSION,
        HARNESS,
    );
    let second_drain = drain(&mut second_replay, ORIGINATING_SESSION);
    assert!(
        second_drain["pending_matches"]
            .as_array()
            .expect("pending matches array")
            .iter()
            .all(|entry| entry["task_id"] != task_id),
        "foreign tombstone re-armed on the second replay: {second_drain:?}"
    );
    assert!(
        row_gone_after_b_replay,
        "erased watch row survived session B's replay"
    );
    assert!(second_replay.shutdown().success());
}

#[test]
fn two_project_foreign_session_replay_does_not_deliver_erased_watch_tombstone() {
    const HARNESS: &str = "pi";
    const ORIGINATING_SESSION: &str = "session-a";
    const FOREIGN_SESSION: &str = "session-b";

    let project_a = tempfile::tempdir().unwrap();
    let project_b = tempfile::tempdir().unwrap();
    let storage = spawn_storage_dir("storage");
    let release = project_a.path().join("release-two-project-erased-watch");

    let mut session_a = AftProcess::spawn();
    configure_background_for_harness(
        &mut session_a,
        project_a.path(),
        storage.path(),
        ORIGINATING_SESSION,
        HARNESS,
    );
    // The task can outlive the AFT process this test kills, and then nothing
    // kills it at its timeout. Bound the loop itself: it also ends when the
    // test's temp directory disappears or after two minutes, so a test that
    // fails before writing the release file cannot leave it polling forever.
    let command = format!(
        "end=$((SECONDS + 120)); while [ ! -e {} ] && [ -d {} ] && [ $SECONDS -lt $end ]; do sleep 0.05; done",
        shell_quote_path(&release),
        shell_quote_path(release.parent().expect("release file has a parent"))
    );
    let task_id = spawn_bg(&mut session_a, ORIGINATING_SESSION, &command, Some(30_000));
    let registered = notify(
        &mut session_a,
        ORIGINATING_SESSION,
        &task_id,
        "never-matches",
        false,
    );
    assert_eq!(
        registered["success"], true,
        "watch registration failed: {registered:?}"
    );
    let child_pid = status(&mut session_a, ORIGINATING_SESSION, &task_id)["child_pid"]
        .as_u64()
        .expect("running child PID") as u32;

    // Erase the row only after the originating process is gone: while it
    // runs, that process writes the row of its running task again.
    sigkill_aft(session_a);
    let _ = erase_persisted_task_row(storage.path(), HARNESS, ORIGINATING_SESSION, &task_id);
    fs::write(&release, "release").unwrap();
    wait_for_process_exit(child_pid);
    let resolved = resolve_task_layout(
        &session_tasks_dir(storage.path(), ORIGINATING_SESSION),
        &task_id,
    )
    .expect("resolve task bundle before erasing it");
    fs::remove_dir_all(&resolved.paths.dir).expect("erase task bundle");

    let mut session_b = AftProcess::spawn();
    configure_background_for_harness(
        &mut session_b,
        project_b.path(),
        storage.path(),
        FOREIGN_SESSION,
        HARNESS,
    );

    // Replay can retire the orphaned row before the watchdog runs. Wait for
    // the watchdog to time out a task in session B before checking for leaks.
    let probe_id = spawn_bg(&mut session_b, FOREIGN_SESSION, "sleep 60", Some(1000));
    wait_for_persisted_timeout(storage.path(), FOREIGN_SESSION, &probe_id);

    let foreign_drain = drain(&mut session_b, FOREIGN_SESSION);
    assert!(
        foreign_drain["pending_matches"]
            .as_array()
            .expect("pending matches array")
            .iter()
            .all(|entry| entry["task_id"] != task_id),
        "session B in project B received session A's watch tombstone: {foreign_drain:?}"
    );
    assert!(
        foreign_drain["bg_completions"]
            .as_array()
            .expect("background completions array")
            .iter()
            .all(|entry| entry["task_id"] != task_id),
        "session B in project B received session A's completion: {foreign_drain:?}"
    );
    let row_gone =
        persisted_watch_rows_for_harness(storage.path(), HARNESS, ORIGINATING_SESSION, &task_id)
            .is_empty();
    assert!(
        row_gone,
        "orphaned watch row must be retired after session B configuration"
    );
    assert!(session_b.shutdown().success());
}

fn assert_pi_erased_watch_is_process_local(task_row_survives_restart: bool) {
    const HARNESS: &str = "pi";

    let project = tempfile::tempdir().unwrap();
    let storage = spawn_storage_dir("storage");
    let release = project.path().join(if task_row_survives_restart {
        "release-erased-watch-with-task-row"
    } else {
        "release-erased-watch"
    });

    let mut aft = AftProcess::spawn();
    configure_background_for_harness(&mut aft, project.path(), storage.path(), SESSION, HARNESS);
    // The task can outlive the AFT process this test kills, and then nothing
    // kills it at its timeout. Bound the loop itself: it also ends when the
    // test's temp directory disappears or after two minutes, so a test that
    // fails before writing the release file cannot leave it polling forever.
    let command = format!(
        "end=$((SECONDS + 120)); while [ ! -e {} ] && [ -d {} ] && [ $SECONDS -lt $end ]; do sleep 0.05; done",
        shell_quote_path(&release),
        shell_quote_path(release.parent().expect("release file has a parent"))
    );
    let task_id = spawn_bg(&mut aft, SESSION, &command, Some(30_000));
    let registered = notify(&mut aft, SESSION, &task_id, "never-matches", false);
    assert_eq!(
        registered["success"], true,
        "watch registration failed: {registered:?}"
    );
    let child_pid = status(&mut aft, SESSION, &task_id)["child_pid"]
        .as_u64()
        .expect("running child PID") as u32;

    let task_row = erase_persisted_task_row(storage.path(), HARNESS, SESSION, &task_id);
    // The process running the task writes its erased row again.
    wait_for_task_row(storage.path(), HARNESS, SESSION, &task_id);
    sigkill_aft(aft);
    // With that process gone nothing restores the rows; erase the task and
    // its watches, the state an erased task leaves behind.
    erase_persisted_task_and_watch_rows(storage.path(), HARNESS, SESSION, &task_id);

    if task_row_survives_restart {
        let conn = rusqlite::Connection::open(storage.path().join("aft.db"))
            .expect("open task database for row restoration");
        aft::db::bash_tasks::upsert_bash_task(&conn, &task_row)
            .expect("restore task row before restart");
    }

    if !task_row_survives_restart {
        fs::write(&release, "release").unwrap();
        wait_for_process_exit(child_pid);
        let resolved = resolve_task_layout(&session_tasks_dir(storage.path(), SESSION), &task_id)
            .expect("resolve task bundle before erasing it");
        fs::remove_dir_all(&resolved.paths.dir).expect("erase task bundle");
    }

    let mut replay = AftProcess::spawn();
    configure_background_for_harness(
        &mut replay,
        project.path(),
        storage.path(),
        SESSION,
        HARNESS,
    );
    let first_drain = drain(&mut replay, SESSION);
    assert!(
        first_drain["pending_matches"]
            .as_array()
            .expect("pending matches array")
            .iter()
            .all(|entry| entry["task_id"] != task_id),
        "process-local watch tombstone replayed after restart: {first_drain:?}"
    );
    let first_restart_status = status(&mut replay, SESSION, &task_id);
    if task_row_survives_restart {
        assert_eq!(
            first_restart_status["success"], true,
            "restored task row must remain addressable: {first_restart_status:?}"
        );
    } else {
        assert_eq!(
            first_restart_status["code"], "task_not_found",
            "erased watch must become unknown after restart: {first_restart_status:?}"
        );
    }

    if task_row_survives_restart {
        sigkill_aft(replay);
        fs::write(&release, "release").unwrap();
        wait_for_process_exit(child_pid);
        let resolved = resolve_task_layout(&session_tasks_dir(storage.path(), SESSION), &task_id)
            .expect("resolve restored task bundle before erasing it");
        fs::remove_dir_all(&resolved.paths.dir).expect("erase restored task bundle");
        let _ = erase_persisted_task_row(storage.path(), HARNESS, SESSION, &task_id);
    } else {
        assert!(replay.shutdown().success());
    }

    let mut second_replay = AftProcess::spawn();
    configure_background_for_harness(
        &mut second_replay,
        project.path(),
        storage.path(),
        SESSION,
        HARNESS,
    );
    let second_drain = drain(&mut second_replay, SESSION);
    assert!(
        second_drain["pending_matches"]
            .as_array()
            .expect("pending matches array")
            .iter()
            .all(|entry| entry["task_id"] != task_id),
        "process-local watch tombstone replayed after second restart: {second_drain:?}"
    );
    let second_restart_status = status(&mut second_replay, SESSION, &task_id);
    assert_eq!(
        second_restart_status["code"], "task_not_found",
        "erased watch must remain unknown without durable rows: {second_restart_status:?}"
    );
    assert!(
        persisted_watch_rows_for_harness(storage.path(), HARNESS, SESSION, &task_id).is_empty(),
        "erased watch row survived the second restart"
    );
    assert!(second_replay.shutdown().success());
}

#[test]
fn pi_erased_watch_is_unknown_after_restart() {
    assert_pi_erased_watch_is_process_local(false);
}

#[test]
fn pi_erased_watch_with_restored_task_row_does_not_replay_tombstone() {
    assert_pi_erased_watch_is_process_local(true);
}

#[test]
fn per_match_ack_preserves_sibling_watch_and_rejects_stale_offset() {
    let project = tempfile::tempdir().unwrap();
    let storage = spawn_storage_dir("storage");
    let release = project.path().join("release-matches");
    let exit = project.path().join("release-exit");
    let release_guard = ReleaseOnDrop::new(release.clone());
    let _exit_guard = ReleaseOnDrop::new(exit.clone());
    let command = format!(
        "{}; printf 'READY\\n'; {}",
        crate::test_helpers::test_gate::gate_exists(&shell_quote_path(&release), "sleep 0.05"),
        crate::test_helpers::test_gate::gate_exists(&shell_quote_path(&exit), "sleep 0.05"),
    );
    let mut aft = AftProcess::spawn();
    configure_background(&mut aft, project.path(), storage.path(), SESSION);
    let task_id = spawn_bg(&mut aft, SESSION, &command, Some(120_000));
    let first = notify_once(&mut aft, SESSION, &task_id, "READY");
    let second = notify(&mut aft, SESSION, &task_id, "READY", false);
    assert_eq!(first["success"], true);
    assert_eq!(second["success"], true);
    drop(release_guard);
    let _ = wait_for_pattern_frame(&mut aft, &task_id);
    let deadline = Instant::now() + Duration::from_secs(15);
    let pending = loop {
        let drained = drain(&mut aft, SESSION);
        let pending = drained["pending_matches"].as_array().unwrap().clone();
        if pending.len() == 2 {
            break pending;
        }
        assert!(
            Instant::now() < deadline,
            "both watches must become pending: {drained:?}"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    for (index, watch) in [first, second].iter().enumerate() {
        let frame = pending
            .iter()
            .find(|frame| frame["watch_id"] == watch["watch_id"])
            .unwrap();
        let offset = frame["match_offset"].as_u64().unwrap();
        let stale = aft.send(&json!({
            "id": "stale-match-ack", "command": "bash_ack_completions", "session_id": SESSION,
            "params": { "matches": [{ "task_id": task_id, "watch_id": watch["watch_id"], "match_offset": offset + 1 }] },
        }).to_string());
        assert_eq!(stale["success"], true);
        assert_eq!(
            drain(&mut aft, SESSION)["pending_matches"]
                .as_array()
                .unwrap()
                .len(),
            2 - index
        );
        let ack = aft.send(&json!({
            "id": "exact-match-ack", "command": "bash_ack_completions", "session_id": SESSION,
            "params": { "matches": [{ "task_id": task_id, "watch_id": watch["watch_id"], "match_offset": offset }] },
        }).to_string());
        assert_eq!(ack["success"], true, "{ack:?}");
        assert_eq!(ack["acked_matches"][0]["watch_removed"], index == 0);
        assert_eq!(ack["acked_matches"][0]["task_settled"], false);
        assert_eq!(
            drain(&mut aft, SESSION)["pending_matches"]
                .as_array()
                .unwrap()
                .len(),
            1 - index
        );
    }
    assert!(aft.shutdown().success());
}

#[test]
fn mid_run_ack_from_rebound_root_preserves_later_watch_and_completion() {
    const WATCH_A: &str = "EARLY-WATCH-MATCH";
    const WATCH_B: &str = "LATE-WATCH-MATCH";

    let project = tempfile::tempdir().unwrap();
    let rebound_project = tempfile::tempdir().unwrap();
    let storage = spawn_storage_dir("storage");
    let release_a = project.path().join("release-watch-a");
    let release_b = project.path().join("release-watch-b");
    let release_exit = project.path().join("release-exit");
    let _release_a_guard = ReleaseOnDrop::new(release_a.clone());
    let _release_b_guard = ReleaseOnDrop::new(release_b.clone());
    let _release_exit_guard = ReleaseOnDrop::new(release_exit.clone());
    let command = format!(
        "{}; printf '%s\\n' '{}'; {}; printf '%s\\n' '{}'; {}",
        crate::test_helpers::test_gate::gate_exists(&shell_quote_path(&release_a), "sleep 0.05"),
        WATCH_A,
        crate::test_helpers::test_gate::gate_exists(&shell_quote_path(&release_b), "sleep 0.05"),
        WATCH_B,
        crate::test_helpers::test_gate::gate_exists(&shell_quote_path(&release_exit), "sleep 0.05"),
    );

    let mut owner = AftProcess::spawn();
    configure_background(&mut owner, project.path(), storage.path(), SESSION);
    let task_id = spawn_bg(&mut owner, SESSION, &command, Some(120_000));
    let watch_a = notify_once(&mut owner, SESSION, &task_id, WATCH_A);
    assert_eq!(watch_a["success"], true, "watch A failed: {watch_a:?}");

    drop(_release_a_guard);
    let frame_a = wait_for_pattern_frame(&mut owner, &task_id);
    assert_eq!(frame_a["match_text"], WATCH_A);

    let watch_b = notify_once(&mut owner, SESSION, &task_id, WATCH_B);
    assert_eq!(watch_b["success"], true, "watch B failed: {watch_b:?}");
    assert_ne!(watch_a["watch_id"], watch_b["watch_id"]);

    // The session has rebound to another project actor. Its ack registry does not
    // own this still-running task, but the shared durable rows remain authoritative.
    let mut rebound = AftProcess::spawn();
    configure_background(
        &mut rebound,
        rebound_project.path(),
        storage.path(),
        SESSION,
    );
    let ack_a = ack(&mut rebound, SESSION, &task_id);
    assert_eq!(ack_a["success"], true, "watch A ack failed: {ack_a:?}");
    assert!(ack_a["acked_task_ids"]
        .as_array()
        .expect("acked task IDs")
        .iter()
        .any(|acked_task_id| acked_task_id == &task_id));
    assert!(rebound.shutdown().success());

    sigkill_aft(owner);
    let mut restored = AftProcess::spawn();
    configure_background(&mut restored, project.path(), storage.path(), SESSION);

    drop(_release_b_guard);
    let frame_b = wait_for_pattern_frame(&mut restored, &task_id);
    assert_eq!(frame_b["match_text"], WATCH_B);

    let mut rebound = AftProcess::spawn();
    configure_background(
        &mut rebound,
        rebound_project.path(),
        storage.path(),
        SESSION,
    );
    let ack_b = ack(&mut rebound, SESSION, &task_id);
    assert_eq!(ack_b["success"], true, "watch B ack failed: {ack_b:?}");
    assert!(rebound.shutdown().success());

    drop(_release_exit_guard);
    let completion = wait_for_completion_frame(&mut restored, &task_id);
    assert_eq!(completion["status"], "completed");
    assert_eq!(completion["exit_code"], 0);
    let final_ack = ack(&mut restored, SESSION, &task_id);
    assert_eq!(
        final_ack["success"], true,
        "completion ack failed: {final_ack:?}"
    );

    let conn =
        rusqlite::Connection::open(storage.path().join("aft.db")).expect("open task database");
    let row = aft::db::bash_tasks::get_bash_task(&conn, "opencode", SESSION, &task_id)
        .expect("read task row")
        .expect("persisted task row");
    assert!(
        row.completion_delivered,
        "completion ack must persist delivery: {row:?}"
    );
    assert!(restored.shutdown().success());
}

#[test]
fn unacked_once_watch_replays_after_unread_rearm_crash_until_ack() {
    const MATCH_TEXT: &str = "PENDING-ONCE-MATCH";

    let project = tempfile::tempdir().unwrap();
    let storage = spawn_storage_dir("storage");
    let release = project.path().join("release-once-watch");
    let stop = project.path().join("stop-once-watch");
    // Declare both guards after the TempDirs: Rust drops locals in reverse
    // declaration order, so they write their sentinels before either TempDir
    // removes the directory during unwinding.
    let _release_guard = ReleaseOnDrop::new(release.clone());
    let _stop_guard = ReleaseOnDrop::new(stop.clone());
    let command = format!(
        "polls=0; while [ ! -e {} ] && [ \"$polls\" -lt 6000 ]; do sleep 0.05; polls=$((polls + 1)); done; if [ ! -e {} ]; then printf 'gate-timeout\\n'; exit 0; fi; printf '%s\\n' '{}'; polls=0; while [ ! -e {} ] && [ \"$polls\" -lt 6000 ]; do sleep 0.05; polls=$((polls + 1)); done; if [ ! -e {} ]; then printf 'gate-timeout\\n'; fi",
        shell_quote_path(&release),
        shell_quote_path(&release),
        MATCH_TEXT,
        shell_quote_path(&stop),
        shell_quote_path(&stop),
    );

    let (task_id, child_pid, persisted_match) = {
        let mut aft = AftProcess::spawn();
        configure_background(&mut aft, project.path(), storage.path(), SESSION);
        let task_id = spawn_bg(&mut aft, SESSION, &command, Some(120_000));
        let registered = notify_once(&mut aft, SESSION, &task_id, MATCH_TEXT);
        assert_eq!(
            registered["success"], true,
            "watch registration failed: {registered:?}"
        );

        drop(_release_guard);
        let frame = wait_for_pattern_frame(&mut aft, &task_id);
        assert_eq!(frame["match_text"], MATCH_TEXT);
        assert_eq!(frame["once"], true);

        let running = status(&mut aft, SESSION, &task_id);
        assert_eq!(
            running["status"], "running",
            "task exited early: {running:?}"
        );
        let child_pid = running["child_pid"].as_u64().expect("running child PID") as u32;
        assert!(process_is_alive(child_pid), "background child is not alive");

        let persisted_match = persisted_once_match(storage.path(), SESSION, &task_id);
        assert_eq!(persisted_match.match_text, MATCH_TEXT);
        assert_eq!(
            frame["match_offset"].as_u64(),
            Some(persisted_match.match_offset as u64)
        );

        sigkill_aft(aft);
        (task_id, child_pid, persisted_match)
    };

    let phase_two_cache = tempfile::tempdir().unwrap();
    let phase_two_ready = project.path().join("phase-two-configured");
    let mut phase_two_command = Command::new(crate::test_helpers::aft_binary::source_pipe_binary());
    phase_two_command
        .env_remove("AFT_STORAGE_DIR")
        .env("AFT_CACHE_DIR", phase_two_cache.path())
        .env("HOME", phase_two_cache.path().join("home"))
        .env("USERPROFILE", phase_two_cache.path().join("home"))
        .env("XDG_CONFIG_HOME", phase_two_cache.path().join("config"))
        .env("XDG_DATA_HOME", phase_two_cache.path().join("data"))
        .env("XDG_CACHE_HOME", phase_two_cache.path().join("cache"))
        .env("AFT_TEST_DISABLE_FILE_WATCHER", "1")
        .env("AFT_TEST_RAW_PATH", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    crate::test_helpers::assert_child_storage_isolated(&phase_two_command);
    let mut phase_two = phase_two_command
        .spawn()
        .expect("spawn unread re-arm process");
    {
        let stdin = phase_two.stdin.as_mut().expect("phase-two stdin");
        writeln!(
            stdin,
            "{}",
            json!({
                "id": "cfg-unread-rearm",
                "session_id": SESSION,
                "command": "configure",
                "harness": "opencode",
                "project_root": project.path(),
                "storage_dir": storage.path(),
                "config": user_config(serde_json::json!({
                    "bash": { "rewrite": false, "compress": false, "background": true }
                })),
                "max_background_bash_tasks": 32,
            })
        )
        .unwrap();
        writeln!(
            stdin,
            "{}",
            json!({
                "id": "phase-two-probe",
                "session_id": SESSION,
                "command": "bash",
                "params": {
                    "command": format!(
                        "printf ready > {}",
                        shell_quote_path(&phase_two_ready)
                    )
                }
            })
        )
        .unwrap();
        stdin.flush().unwrap();
    }
    // Drain stdout from a thread while waiting: configure-time frames (status
    // snapshot, rearm replay, ack) exceed the OS pipe buffer, and an undrained
    // pipe deadlocks the child inside its response flush before the sentinel
    // command ever runs (observed live: main thread parked in write(2) on
    // stdout while this test waited for the marker).
    let phase_two_stdout = phase_two.stdout.take().expect("phase-two stdout");
    let phase_two_reader = std::thread::spawn(move || {
        let mut output = String::new();
        let mut stdout = phase_two_stdout;
        let _ = stdout.read_to_string(&mut output);
        output
    });
    wait_for_path(&phase_two_ready);
    phase_two.kill().expect("SIGKILL unread re-arm process");
    let phase_two_status = phase_two.wait().expect("reap unread re-arm process");
    assert!(!phase_two_status.success());
    let phase_two_output = phase_two_reader
        .join()
        .expect("join phase-two stdout reader");
    let phase_two_frame = phase_two_output
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|frame| frame["type"] == "bash_pattern_match" && frame["task_id"] == task_id)
        .unwrap_or_else(|| panic!("phase two did not emit the pending match: {phase_two_output}"));
    assert_eq!(phase_two_frame["match_text"], persisted_match.match_text);
    assert_eq!(
        phase_two_frame["match_offset"].as_u64(),
        Some(persisted_match.match_offset as u64)
    );

    let mut phase_three = AftProcess::spawn();
    configure_background(&mut phase_three, project.path(), storage.path(), SESSION);
    let phase_three_frame = wait_for_pattern_frame(&mut phase_three, &task_id);
    assert_eq!(phase_three_frame["match_text"], persisted_match.match_text);
    assert_eq!(
        phase_three_frame["match_offset"].as_u64(),
        Some(persisted_match.match_offset as u64)
    );
    let running = status(&mut phase_three, SESSION, &task_id);
    assert_eq!(
        running["status"], "running",
        "task exited early: {running:?}"
    );
    assert_eq!(running["child_pid"].as_u64(), Some(child_pid as u64));
    assert!(
        process_is_alive(child_pid),
        "background child died across re-arm"
    );
    assert_eq!(
        persisted_once_match(storage.path(), SESSION, &task_id),
        persisted_match,
        "restarts must preserve the one durable match row"
    );

    let acked = ack(&mut phase_three, SESSION, &task_id);
    assert_eq!(acked["success"], true, "ack failed: {acked:?}");
    assert!(acked["acked_task_ids"]
        .as_array()
        .expect("acked task IDs")
        .iter()
        .any(|acked_task_id| acked_task_id == &task_id));
    assert!(
        persisted_watch_rows(storage.path(), SESSION, &task_id).is_empty(),
        "ack must delete the re-armed once-watch row"
    );
    assert!(phase_three.shutdown().success());

    let mut phase_four = AftProcess::spawn();
    configure_background(&mut phase_four, project.path(), storage.path(), SESSION);
    // Replay is synchronous with session restore. A following status response is
    // a protocol barrier: AftProcess queues every push frame that preceded that
    // response, so no observation window or scheduler assumption is required.
    let running = status(&mut phase_four, SESSION, &task_id);
    while let Some(frame) = phase_four.try_read_next_timeout(Duration::ZERO) {
        assert!(
            frame["type"] != "bash_pattern_match" || frame["task_id"] != task_id,
            "acked watch re-delivered after restart: {frame:?}"
        );
    }
    // Positive control: the phase-two and phase-three restarts replayed this
    // same row before ack, while the durable row is absent here.
    assert!(persisted_watch_rows(storage.path(), SESSION, &task_id).is_empty());
    assert_eq!(
        running["status"], "running",
        "task exited early: {running:?}"
    );
    assert_eq!(running["child_pid"].as_u64(), Some(child_pid as u64));
    assert!(
        process_is_alive(child_pid),
        "background child died before release"
    );

    drop(_stop_guard);
    let completed = wait_for_status(&mut phase_four, SESSION, &task_id, "completed");
    assert_eq!(completed["exit_code"], 0);
    let final_ack = ack(&mut phase_four, SESSION, &task_id);
    assert_eq!(
        final_ack["success"], true,
        "final ack failed: {final_ack:?}"
    );
    assert!(phase_four.shutdown().success());
}

#[test]
fn persistence_restore_does_not_push_completion_frame() {
    let project = tempfile::tempdir().unwrap();
    let storage = spawn_storage_dir("storage");
    let task_id = {
        let mut aft = AftProcess::spawn();
        configure_background(&mut aft, project.path(), storage.path(), SESSION);
        let task_id = spawn_bg(&mut aft, SESSION, "echo restored", None);
        let _ = wait_for_task_metadata(storage.path(), "opencode", &task_id, "completed");
        assert!(aft.shutdown().success());
        task_id
    };

    let mut aft = AftProcess::spawn();
    configure_background(&mut aft, project.path(), storage.path(), SESSION);

    // Skip the async configure_warnings frame that fires after every configure
    // (introduced when configure stopped doing the file walk synchronously).
    // Anything other than that frame would mean restore emitted an unexpected
    // bash-completion frame, which would be the real bug this test guards.
    let mut deadline_iter = 0;
    loop {
        match aft.try_read_next_timeout(Duration::from_millis(250)) {
            None => break,
            Some(frame)
                if frame.get("type").and_then(|v| v.as_str()) == Some("configure_warnings") =>
            {
                // expected — keep looking
            }
            Some(other) => {
                panic!("restore unexpectedly emitted a push frame: {other:?}");
            }
        }
        deadline_iter += 1;
        assert!(
            deadline_iter < 4,
            "configure_warnings appeared more than once after restore"
        );
    }

    let drained = drain(&mut aft, SESSION);
    assert!(drained["bg_completions"]
        .as_array()
        .unwrap()
        .iter()
        .any(|completion| completion["task_id"] == task_id));
    let acked = ack(&mut aft, SESSION, &task_id);
    assert_eq!(acked["success"], true, "ack failed: {acked:?}");
    assert!(aft.shutdown().success());
}

#[test]
fn kill_marker_idempotency_terminal_and_racy_exit() {
    let project = tempfile::tempdir().unwrap();
    let storage = spawn_storage_dir("storage");
    let mut aft = AftProcess::spawn();
    configure_background(&mut aft, project.path(), storage.path(), SESSION);

    let done = spawn_bg(&mut aft, SESSION, "true", None);
    let completed = wait_for_status(&mut aft, SESSION, &done, "completed");
    let killed_done = aft.send(
        &json!({"id":"kill-done","session_id":SESSION,"command":"bash_kill","params":{"task_id":done}})
            .to_string(),
    );
    assert_eq!(killed_done["status"], completed["status"]);

    let racy = spawn_bg(&mut aft, SESSION, "sleep 5", None);
    fs::write(task_file(storage.path(), SESSION, &racy, "exit"), "0").unwrap();
    let killed = aft.send(
        &json!({"id":"kill-racy","session_id":SESSION,"command":"bash_kill","params":{"task_id":racy}})
            .to_string(),
    );
    assert_eq!(killed["success"], true);
    assert_eq!(
        fs::read_to_string(task_file(storage.path(), SESSION, &racy, "exit")).unwrap(),
        "0"
    );
    assert!(aft.shutdown().success());
}

#[test]
fn disk_read_tail_does_not_truncate_live_file() {
    let project = tempfile::tempdir().unwrap();
    let storage = spawn_storage_dir("storage");
    let mut aft = AftProcess::spawn();
    configure_background(&mut aft, project.path(), storage.path(), SESSION);
    let command = "for i in $(seq 1 80); do printf '%0512d\\n' 0; sleep 0.01; done";
    let task_id = spawn_bg(&mut aft, SESSION, command, None);
    let stdout_path = task_file(storage.path(), SESSION, &task_id, "stdout");

    // Poll for the first output instead of a fixed sleep: on a loaded runner
    // the detached child can take well over half a second to start writing.
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    let before = loop {
        let len = fs::metadata(&stdout_path)
            .map(|meta| meta.len())
            .unwrap_or(0);
        if len > 0 || std::time::Instant::now() >= deadline {
            break len;
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let snapshot = status(&mut aft, SESSION, &task_id);
    assert!(!snapshot["output_preview"].as_str().unwrap().is_empty());
    std::thread::sleep(Duration::from_millis(600));
    let after = fs::metadata(&stdout_path).unwrap().len();
    assert!(
        after > before,
        "live stdout did not keep growing after tail read: {before}->{after}"
    );
    let _ = wait_for_status(&mut aft, SESSION, &task_id, "completed");
    assert!(aft.shutdown().success());
}

#[test]
fn watchdog_deadline_enforcement_without_status_query() {
    let project = tempfile::tempdir().unwrap();
    let storage = spawn_storage_dir("storage");
    let mut aft = AftProcess::spawn();
    configure_background(&mut aft, project.path(), storage.path(), SESSION);
    let task_id = spawn_bg(&mut aft, SESSION, "sleep 60", Some(1000));
    // The timeout must already be on disk before the first status query.
    wait_for_persisted_timeout(storage.path(), SESSION, &task_id);
    let timed_out = status(&mut aft, SESSION, &task_id);
    assert_eq!(
        timed_out["status"], "timed_out",
        "watchdog did not time out task: {timed_out:?}"
    );
    assert_eq!(timed_out["exit_code"], 124);
    assert!(aft.shutdown().success());
}

#[test]
fn session_isolation_on_replay() {
    let project = tempfile::tempdir().unwrap();
    let other_project = tempfile::tempdir().unwrap();
    let storage = spawn_storage_dir("storage");
    let mut aft_a = AftProcess::spawn();
    configure_background(&mut aft_a, project.path(), storage.path(), "session-a");
    let task_id = spawn_bg(&mut aft_a, "session-a", "sleep 1", None);
    assert!(aft_a.shutdown().success());

    let mut aft_b = AftProcess::spawn();
    configure_background(
        &mut aft_b,
        other_project.path(),
        storage.path(),
        "session-b",
    );
    let missing = status(&mut aft_b, "session-b", &task_id);
    assert_eq!(missing["success"], false);
    assert!(aft_b.shutdown().success());

    let mut aft_a2 = AftProcess::spawn();
    configure_background(&mut aft_a2, project.path(), storage.path(), "session-a");
    assert_eq!(status(&mut aft_a2, "session-a", &task_id)["success"], true);
    let _ = wait_for_status(&mut aft_a2, "session-a", &task_id, "completed");
    assert!(aft_a2.shutdown().success());
}

#[test]
fn restart_sweep_marks_dead_pid_fate_unknown_once() {
    let storage = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::new(Arc::new(Mutex::new(None)));
    // The first replay's persisted GC runs detached. Let that storage-wide
    // sweep finish before planting a fixture, or it can observe and remove the
    // fixture concurrently with this test's replay.
    registry.replay_session(storage.path(), SESSION).unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    while registry.persisted_gc_thread().is_none() {
        assert!(
            Instant::now() < deadline,
            "first persisted GC never finished after replay"
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    let task_id = "bash-0000000000000120";
    let mut metadata = PersistedTask::starting(
        task_id.to_string(),
        SESSION.to_string(),
        "sleep 99".to_string(),
        tempfile::tempdir().unwrap().path().to_path_buf(),
        Some(tempfile::tempdir().unwrap().path().to_path_buf()),
        None,
        true,
        true,
    );
    metadata.status = BgTaskStatus::Running;
    metadata.started_at = metadata.started_at.saturating_sub(25 * 60 * 60 * 1000);
    metadata.child_pid = Some(999_999);
    metadata.pgid = Some(999_999);
    write_task(
        &session_tasks_dir(storage.path(), SESSION).join(format!("{task_id}.json")),
        &metadata,
    )
    .unwrap();

    registry.replay_session(storage.path(), SESSION).unwrap();
    let replayed = read_json(storage.path(), SESSION, task_id);
    assert_eq!(replayed["status"], "fate_unknown");
    assert!(replayed["status_reason"]
        .as_str()
        .unwrap()
        .contains("daemon restarted, process fate unknown"));
    registry.replay_session(storage.path(), SESSION).unwrap();
    let completions = registry.drain_completions_for_session(Some(SESSION));
    assert_eq!(completions.len(), 1, "restart sweep must enqueue once");
    assert_eq!(completions[0].status, BgTaskStatus::FateUnknown);
    assert!(completions[0]
        .output_preview
        .contains("daemon restarted, process fate unknown"));
    assert!(completions[0].output_preview.contains("last output at"));
}

#[test]
fn restart_sweep_marks_missing_pid_fate_unknown() {
    let storage = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let task_id = "bash-0000000000000121";
    let paths = task_paths(storage.path(), SESSION, task_id).unwrap();
    let mut metadata = PersistedTask::starting(
        task_id.to_string(),
        SESSION.to_string(),
        "sleep 99".to_string(),
        project.path().to_path_buf(),
        Some(project.path().to_path_buf()),
        Some(60_000),
        true,
        true,
    );
    metadata.status = BgTaskStatus::Running;
    metadata.started_at = metadata.started_at.saturating_sub(61_000);
    write_task(&paths.json, &metadata).unwrap();
    fs::write(&paths.stdout, "").unwrap();
    fs::write(&paths.stderr, "").unwrap();

    let registry = registry();
    registry.replay_session(storage.path(), SESSION).unwrap();

    let snapshot = registry
        .status(
            task_id,
            SESSION,
            Some(project.path()),
            Some(storage.path()),
            1024,
        )
        .expect("rehydrated task should be present");
    assert_eq!(snapshot.info.status, BgTaskStatus::FateUnknown);
    assert_eq!(snapshot.exit_code, None);
    assert!(snapshot
        .info
        .status_reason
        .as_deref()
        .is_some_and(|reason| reason.contains(paths.io_dir.to_string_lossy().as_ref())));
}

#[test]
fn watchdog_marks_rehydrated_detached_task_fate_unknown_when_pid_dies_without_marker() {
    let storage = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let task_id = "bash-0000000000000122";
    let mut child = Command::new("sleep")
        .arg("60")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn stand-in child process");
    let child_pid = child.id();
    let paths = task_paths(storage.path(), SESSION, task_id).unwrap();
    let mut metadata = PersistedTask::starting(
        task_id.to_string(),
        SESSION.to_string(),
        "sleep 60".to_string(),
        project.path().to_path_buf(),
        Some(project.path().to_path_buf()),
        Some(60_000),
        true,
        true,
    );
    metadata.status = BgTaskStatus::Running;
    metadata.child_pid = Some(child_pid);
    metadata.pgid = Some(child_pid as i32);
    write_task(&paths.json, &metadata).unwrap();
    fs::write(&paths.stdout, "").unwrap();
    fs::write(&paths.stderr, "").unwrap();

    let registry = registry();
    registry.replay_session(storage.path(), SESSION).unwrap();
    let running = registry
        .status(
            task_id,
            SESSION,
            Some(project.path()),
            Some(storage.path()),
            1024,
        )
        .expect("rehydrated task should be present");
    assert_eq!(running.info.status, BgTaskStatus::Running);

    child.kill().expect("kill stand-in child process");
    child.wait().expect("reap stand-in child process");

    let started = Instant::now();
    loop {
        let snapshot = registry
            .status(
                task_id,
                SESSION,
                Some(project.path()),
                Some(storage.path()),
                1024,
            )
            .expect("rehydrated task should remain present");
        if snapshot.info.status == BgTaskStatus::FateUnknown {
            let replayed = read_json(storage.path(), SESSION, task_id);
            assert!(replayed["status_reason"]
                .as_str()
                .unwrap()
                .contains("daemon restarted, process fate unknown"));
            assert_eq!(snapshot.exit_code, None);
            // The watchdog marks the task terminal under the state lock but
            // enqueues the completion afterwards (the enqueue does heavy I/O
            // off-lock), so a status poll can observe Failed a beat before the
            // completion is drainable. Settle: accumulate drains until it arrives.
            let mut completions = Vec::new();
            let settle_deadline = Instant::now() + Duration::from_secs(30);
            loop {
                completions.extend(registry.drain_completions_for_session(Some(SESSION)));
                if !completions.is_empty() {
                    break;
                }
                assert!(
                    Instant::now() < settle_deadline,
                    "watchdog marked task Failed but never enqueued its completion"
                );
                std::thread::sleep(Duration::from_millis(25));
            }
            assert_eq!(completions.len(), 1);
            assert_eq!(completions[0].status, BgTaskStatus::FateUnknown);
            break;
        }
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "watchdog did not mark detached dead task fate-unknown: {snapshot:?}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn bash_kill_preserves_real_exit_code_when_marker_present() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let registry = registry();
    let task_id = registry
        .spawn(
            aft::sandbox_spawn::SpawnPlan::Unsandboxed,
            "sleep 5",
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
    fs::write(task_file(storage.path(), SESSION, &task_id, "exit"), "7").unwrap();

    let snapshot = registry.kill(&task_id, SESSION).unwrap();

    assert_eq!(snapshot.info.status, BgTaskStatus::Failed);
    assert_eq!(snapshot.exit_code, Some(7));
}

#[test]
fn failed_spawn_cleans_up_bundle() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let missing_workdir = project.path().join("does-not-exist");
    let registry = registry();

    let err = registry
        .spawn(
            aft::sandbox_spawn::SpawnPlan::Unsandboxed,
            "true",
            SESSION.to_string(),
            missing_workdir,
            Default::default(),
            aft::bash_background::HardKill::After(Duration::from_secs(30)),
            None,
            storage.path().to_path_buf(),
            10,
            true,
            false,
            Some(project.path().to_path_buf()),
        )
        .unwrap_err();

    assert!(err.contains("failed to spawn background bash command"));
    let session_dir = session_tasks_dir(storage.path(), SESSION);
    assert!(
        !session_dir.exists() || fs::read_dir(session_dir).unwrap().next().is_none(),
        "failed spawn left a partial task bundle"
    );
}

#[test]
fn replay_completion_carries_preview() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let paths = fake_task(
        storage.path(),
        project.path(),
        SESSION,
        "bash-0000000000000123",
        BgTaskStatus::Completed,
        false,
    );
    fs::write(&paths.stdout, "preview survives replay\n").unwrap();
    fs::write(&paths.stderr, "").unwrap();

    let registry = registry();
    registry.replay_session(storage.path(), SESSION).unwrap();
    let completions = registry.drain_completions_for_session(Some(SESSION));

    assert_eq!(completions.len(), 1);
    assert!(completions[0]
        .output_preview
        .contains("preview survives replay"));
}

#[cfg(unix)]
#[test]
fn background_bash_uses_bash_syntax_when_available() {
    if which::which("bash").is_err() {
        eprintln!("skipping: bash not available on PATH");
        return;
    }
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let (completed_tx, completed_rx) = std::sync::mpsc::channel();
    let sender: aft::context::ProgressSender = Arc::new(Box::new(move |frame| {
        if let aft::protocol::PushFrame::BashCompleted(completed) = frame {
            let _ = completed_tx.send(completed);
        }
    }));
    let registry = BgTaskRegistry::new(Arc::new(Mutex::new(Some(sender))));
    let task_id = registry
        .spawn(
            aft::sandbox_spawn::SpawnPlan::Unsandboxed,
            "[[ 1 -eq 1 ]] && echo ok",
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
    // The wrapper publishes its exit marker before the process exits. Wait for
    // the registry's terminal notification, not just the marker's publication,
    // before asserting the snapshot has consumed the child exit and its output.
    let completed = completed_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("registry must publish bash completion");
    assert_eq!(completed.task_id, task_id);
    wait_for_path(&task_file(storage.path(), SESSION, &task_id, "exit"));

    let snapshot = registry
        .status(
            &task_id,
            SESSION,
            Some(project.path()),
            Some(storage.path()),
            1024,
        )
        .unwrap();

    assert_eq!(snapshot.info.status, BgTaskStatus::Completed);
    assert_eq!(snapshot.exit_code, Some(0));
    assert!(snapshot.output_preview.contains("ok"));
}

#[test]
fn terminal_status_preserves_completion_until_explicit_acknowledges() {
    let project = tempfile::tempdir().unwrap();
    let storage = spawn_storage_dir("storage");
    let mut aft = AftProcess::spawn();
    configure_background(&mut aft, project.path(), storage.path(), SESSION);
    let task_id = spawn_bg(&mut aft, SESSION, "printf collected", None);
    wait_for_task_metadata(storage.path(), "opencode", &task_id, "completed");
    assert_eq!(
        read_json(storage.path(), SESSION, &task_id)["completion_delivered"],
        false
    );
    let reply = status(&mut aft, SESSION, &task_id);
    assert_eq!(reply["status"], "completed");
    assert_eq!(
        read_json(storage.path(), SESSION, &task_id)["completion_delivered"],
        false
    );
    assert!(aft.shutdown().success());
    let mut restarted = AftProcess::spawn();
    configure_background(&mut restarted, project.path(), storage.path(), SESSION);
    assert_eq!(
        status(&mut restarted, SESSION, &task_id)["status"],
        "completed"
    );
    let pending = drain(&mut restarted, SESSION);
    assert_eq!(
        pending["bg_completions"].as_array().unwrap().len(),
        1,
        "{pending}"
    );
    assert_eq!(pending["bg_completions"][0]["task_id"], task_id);
    let collected_reply = ack(&mut restarted, SESSION, &task_id);
    assert_eq!(collected_reply["success"], true, "{collected_reply}");
    assert_eq!(
        read_json(storage.path(), SESSION, &task_id)["completion_delivered"],
        true
    );
    assert!(drain(&mut restarted, SESSION)["bg_completions"]
        .as_array()
        .unwrap()
        .is_empty());
    assert!(restarted.shutdown().success());
    let mut collected = AftProcess::spawn();
    configure_background(&mut collected, project.path(), storage.path(), SESSION);
    assert!(drain(&mut collected, SESSION)["bg_completions"]
        .as_array()
        .unwrap()
        .is_empty());
    assert_eq!(
        status(&mut collected, SESSION, &task_id)["status"],
        "completed"
    );
    assert!(collected.shutdown().success());
}

fn spawn_redaction_task(aft: &mut AftProcess, command: &str, env: Value) -> String {
    let response = aft.send(
        &json!({
            "id": "spawn-redaction",
            "session_id": SESSION,
            "command": "bash",
            "params": {
                "command": command,
                "background": true,
                "compressed": false,
                "env": env,
                "timeout": 120_000,
            }
        })
        .to_string(),
    );
    assert_eq!(response["success"], true, "spawn failed: {response:?}");
    response["task_id"].as_str().unwrap().to_owned()
}

#[test]
fn redaction_replay_preserves_masked_preview_and_pattern_frame() {
    const SECRET: &str = "opaque deployment credential";
    const MASKED: &str = "<REDACTED_SECRET>";
    let project = tempfile::tempdir().unwrap();
    let storage = spawn_storage_dir("storage");
    let release = project.path().join("release-watch");
    let release_guard = ReleaseOnDrop::new(release.clone());
    let mut owner = AftProcess::spawn();
    configure_background(&mut owner, project.path(), storage.path(), SESSION);
    let env = json!({"DEPLOY_tOkEn": SECRET});
    let completion_forensics = TaskForensics {
        storage: storage.path(),
        spawned_at: Instant::now(),
    };
    let completion_id = spawn_redaction_task(
        &mut owner,
        "printf 'finished %s\\n' \"$DEPLOY_tOkEn\"",
        env.clone(),
    );
    let live_completion = wait_for_frame_with_forensics(
        &mut owner,
        &completion_id,
        "bash_completed",
        &completion_forensics,
        Duration::from_secs(30),
    );
    assert_eq!(
        live_completion["output_preview"],
        format!("finished {MASKED}\n")
    );
    let command = format!(
        "{}; printf 'READY %s\\n' \"$DEPLOY_tOkEn\"",
        crate::test_helpers::test_gate::gate_exists(&shell_quote_path(&release), "sleep 0.05"),
    );
    let watch_forensics = TaskForensics {
        storage: storage.path(),
        spawned_at: Instant::now(),
    };
    let watch_id = spawn_redaction_task(&mut owner, &command, env);
    let registered = owner.send(
        &json!({
            "id": "watch-redaction", "session_id": SESSION, "command": "bash_notify",
            "params": {"task_id": watch_id, "regex": "READY .+", "once": true}
        })
        .to_string(),
    );
    assert_eq!(registered["success"], true, "{registered:?}");
    drop(release_guard);
    let live_pattern = wait_for_frame_with_forensics(
        &mut owner,
        &watch_id,
        "bash_pattern_match",
        &watch_forensics,
        Duration::from_secs(30),
    );
    assert_eq!(live_pattern["match_text"], format!("READY {MASKED}"));
    assert!(live_pattern["context"].as_str().unwrap().contains(MASKED));
    assert!(!live_pattern.to_string().contains(SECRET));
    let persisted = persisted_watch_rows(storage.path(), SESSION, &watch_id);
    assert_eq!(persisted.len(), 1);
    assert_eq!(
        persisted[0].match_text.as_deref(),
        live_pattern["match_text"].as_str()
    );
    assert!(!format!("{:?}", persisted[0]).contains(SECRET));
    sigkill_aft(owner);

    let mut restored = AftProcess::spawn();
    configure_background(&mut restored, project.path(), storage.path(), SESSION);
    let replayed_pattern = wait_for_frame_with_forensics(
        &mut restored,
        &watch_id,
        "bash_pattern_match",
        &watch_forensics,
        Duration::from_secs(30),
    );
    for field in ["match_text", "match_offset", "context"] {
        assert_eq!(replayed_pattern[field], live_pattern[field], "{field}");
    }
    let drained = drain(&mut restored, SESSION);
    let replayed_completion = drained["bg_completions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|completion| completion["task_id"] == completion_id)
        .unwrap_or_else(|| {
            panic!(
                "missing replayed completion: {drained:?}\n{}",
                completion_forensics.describe(&mut restored, &completion_id)
            )
        });
    assert_eq!(
        replayed_completion["output_preview"],
        live_completion["output_preview"]
    );
    assert!(!drained.to_string().contains(SECRET));
    assert!(!replayed_pattern.to_string().contains(SECRET));
    assert!(restored.shutdown().success());
}

#[test]
fn redaction_replay_shows_ticket_only_output_without_exposing_ticket() {
    let project = tempfile::tempdir().unwrap();
    let storage = spawn_storage_dir("storage");
    let release = project.path().join("release-ticket");
    let release_guard = ReleaseOnDrop::new(release.clone());
    let ticket_path = project.path().join("seen-ticket");
    // The child publishes the ticket with a rename: `wait_for_path` returns as
    // soon as the path exists, and a plain `>` redirect creates the file
    // before printf has written to it.
    let ticket_staging = project.path().join("seen-ticket.partial");
    let command = format!(
        "printf '%s' \"$AFT_GH_SHIM_TICKET\" > {}; mv {} {}; {}; printf 'ticket=%s md5=0123456789abcdef0123456789abcdef\\n' \"$AFT_GH_SHIM_TICKET\"",
        shell_quote_path(&ticket_staging),
        shell_quote_path(&ticket_staging),
        shell_quote_path(&ticket_path),
        crate::test_helpers::test_gate::gate_exists(&shell_quote_path(&release), "sleep 0.05"),
    );
    let mut owner = AftProcess::spawn();
    configure_background_with_ticket(&mut owner, project.path(), storage.path());
    let id = spawn_redaction_task(&mut owner, &command, json!({}));
    wait_for_status(&mut owner, SESSION, &id, "running");
    wait_for_path(&ticket_path);
    let ticket = fs::read_to_string(&ticket_path).unwrap();
    assert_eq!(ticket.len(), 32, "the child must receive its AFT ticket");
    assert!(ticket.bytes().all(|byte| byte.is_ascii_hexdigit()));
    let persisted = read_json(storage.path(), SESSION, &id);
    assert_eq!(persisted["completion_has_env_secrets"], true);
    assert_eq!(persisted["completion_has_non_ticket_env_secrets"], false);
    assert_eq!(
        persisted["completion_ticket_digest"],
        blake3::hash(ticket.as_bytes()).to_hex().to_string()
    );
    assert!(!persisted.to_string().contains(&ticket));
    sigkill_aft(owner);

    let mut restored = AftProcess::spawn();
    configure_background_with_ticket(&mut restored, project.path(), storage.path());
    drop(release_guard);
    wait_for_status(&mut restored, SESSION, &id, "completed");
    let drained = drain(&mut restored, SESSION);
    let completion = drained["bg_completions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|completion| completion["task_id"] == id)
        .unwrap();
    let preview = completion["output_preview"].as_str().unwrap();
    assert_eq!(
        preview,
        "ticket=<REDACTED_SECRET> md5=0123456789abcdef0123456789abcdef\n"
    );
    assert!(!preview.contains(&ticket));
    assert!(!preview.contains("secret values aren't available after the daemon restarted"));
    assert!(restored.shutdown().success());
}

#[test]
fn redaction_replay_rebuilds_long_classifier_secret_after_preview_cut() {
    let project = tempfile::tempdir().unwrap();
    let storage = spawn_storage_dir("storage");
    let release = project.path().join("release-long-classifier-secret");
    let release_guard = ReleaseOnDrop::new(release.clone());
    let command = format!(
        "{}; printf '%s' \"$LONG_PREFIX\"; printf '{{\"api_key\":\"%s\"}}\\n' \"$LONG_VALUE\"",
        crate::test_helpers::test_gate::gate_exists(&shell_quote_path(&release), "sleep 0.05"),
    );
    let mut owner = AftProcess::spawn();
    configure_background_with_ticket(&mut owner, project.path(), storage.path());
    let id = spawn_redaction_task(
        &mut owner,
        &command,
        json!({
            "LONG_PREFIX": "x".repeat(30_000),
            "LONG_VALUE": "Z".repeat(40_000),
        }),
    );
    wait_for_status(&mut owner, SESSION, &id, "running");
    let persisted = read_json(storage.path(), SESSION, &id);
    assert_eq!(persisted["completion_has_non_ticket_env_secrets"], false);
    assert!(persisted["completion_ticket_digest"].as_str().is_some());
    sigkill_aft(owner);

    let mut restored = AftProcess::spawn();
    configure_background_with_ticket(&mut restored, project.path(), storage.path());
    drop(release_guard);
    wait_for_status(&mut restored, SESSION, &id, "completed");
    let drained = drain(&mut restored, SESSION);
    let completion = drained["bg_completions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|completion| completion["task_id"] == id)
        .unwrap();
    let preview = completion["output_preview"].as_str().unwrap();
    assert!(preview.contains("<REDACTED_SECRET>"), "{completion}");
    assert!(!preview.contains(&"Z".repeat(64)), "{completion}");
    assert!(!preview.contains("secret values aren't available after the daemon restarted"));
    assert!(restored.shutdown().success());
}

#[test]
fn redaction_replay_withholds_new_secret_output() {
    const SECRET: &str = "opaque post-restart credential";
    let project = tempfile::tempdir().unwrap();
    let storage = spawn_storage_dir("storage");
    let release = project.path().join("release-secret");
    let release_guard = ReleaseOnDrop::new(release.clone());
    let mut owner = AftProcess::spawn();
    configure_background(&mut owner, project.path(), storage.path(), SESSION);
    let command = format!(
        "{}; printf '%s\\n' \"$DEPLOY_tOkEn\"",
        crate::test_helpers::test_gate::gate_exists(&shell_quote_path(&release), "sleep 0.05"),
    );
    let id = spawn_redaction_task(&mut owner, &command, json!({"DEPLOY_tOkEn": SECRET}));
    let watched = spawn_redaction_task(&mut owner, &command, json!({"DEPLOY_tOkEn": SECRET}));
    assert_eq!(
        read_json(storage.path(), SESSION, &id)["completion_has_non_ticket_env_secrets"],
        true,
        "caller-provided credential values still require withholding after restart"
    );
    let registered = owner.send(
        &json!({
            "id": "watch-after-restart", "session_id": SESSION, "command": "bash_notify",
            "params": {"task_id": watched, "regex": ".+", "once": true}
        })
        .to_string(),
    );
    assert_eq!(registered["success"], true, "{registered:?}");
    sigkill_aft(owner);
    let mut restored = AftProcess::spawn();
    configure_background(&mut restored, project.path(), storage.path(), SESSION);
    drop(release_guard);
    let pattern = wait_for_pattern_frame(&mut restored, &watched);
    assert_eq!(pattern["match_text"], "<REDACTED_SECRET>");
    // A watch usually fires while its task runs, when bash_status shows no
    // output, so the withheld notice names the output file instead.
    let context = pattern["context"].as_str().unwrap();
    assert!(
        context.contains("secret values aren't available after the daemon restarted"),
        "{context}"
    );
    assert!(context.contains("Output file: "), "{context}");
    assert!(!context.contains("bash_status"), "{context}");
    assert!(!pattern.to_string().contains(SECRET));
    wait_for_status(&mut restored, SESSION, &id, "completed");
    let drained = drain(&mut restored, SESSION);
    let completion = drained["bg_completions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|completion| completion["task_id"] == id)
        .unwrap();
    let preview = completion["output_preview"].as_str().unwrap();
    assert!(
        preview.contains("secret values aren't available after the daemon restarted"),
        "{completion}"
    );
    // bash_status withholds the same output, so the notice sends nobody there.
    assert!(!preview.contains("bash_status"), "{completion}");
    assert!(preview.contains("Read the output file"), "{completion}");
    assert!(preview.contains("Output file:"), "{completion}");
    assert!(!preview.contains(SECRET));
    assert_eq!(
        status(&mut restored, SESSION, &id)["output_preview"],
        format!("{SECRET}\n")
    );
    assert!(restored.shutdown().success());
}

#[test]
fn redaction_replay_withholds_output_from_inherited_secret_environment() {
    const SECRET: &str = "planted inherited OpenAI API key";
    let project = tempfile::tempdir().unwrap();
    let storage = spawn_storage_dir("storage");
    let release = project.path().join("release-inherited-secret");
    let release_guard = ReleaseOnDrop::new(release.clone());
    let mut owner = AftProcess::spawn_with_env(&[("OPENAI_API_KEY", std::ffi::OsStr::new(SECRET))]);
    configure_background(&mut owner, project.path(), storage.path(), SESSION);
    let command = format!(
        "{}; printf '%s\\n' \"$OPENAI_API_KEY\"",
        crate::test_helpers::test_gate::gate_exists(&shell_quote_path(&release), "sleep 0.05"),
    );
    let id = spawn_redaction_task(&mut owner, &command, json!({}));
    wait_for_status(&mut owner, SESSION, &id, "running");
    let persisted = read_json(storage.path(), SESSION, &id);
    assert_eq!(
        persisted["completion_has_env_secrets"], true,
        "the inherited secret is part of the child's environment"
    );
    sigkill_aft(owner);

    let mut restored = AftProcess::spawn();
    configure_background(&mut restored, project.path(), storage.path(), SESSION);
    drop(release_guard);
    wait_for_status(&mut restored, SESSION, &id, "completed");
    let drained = drain(&mut restored, SESSION);
    let completion = drained["bg_completions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|completion| completion["task_id"] == id)
        .unwrap();
    let preview = completion["output_preview"].as_str().unwrap();
    assert!(
        preview.contains("secret values aren't available after the daemon restarted"),
        "{completion}"
    );
    // bash_status withholds the same output, so the notice sends nobody there.
    assert!(!preview.contains("bash_status"), "{completion}");
    assert!(preview.contains("Read the output file"), "{completion}");
    assert!(!preview.contains(SECRET));
    assert!(restored.shutdown().success());
}

#[test]
fn redaction_replay_shows_new_output_with_only_revoked_ticket() {
    let project = tempfile::tempdir().unwrap();
    let storage = spawn_storage_dir("storage");
    let release = project.path().join("release-ordinary");
    let release_guard = ReleaseOnDrop::new(release.clone());
    let mut owner = AftProcess::spawn();
    configure_background_with_ticket(&mut owner, project.path(), storage.path());
    let command = format!(
        "{}; printf 'ordinary post-restart output\\n'",
        crate::test_helpers::test_gate::gate_exists(&shell_quote_path(&release), "sleep 0.05"),
    );
    let id = spawn_redaction_task(&mut owner, &command, json!({}));
    wait_for_status(&mut owner, SESSION, &id, "running");
    let persisted = read_json(storage.path(), SESSION, &id);
    assert_eq!(
        persisted["completion_has_env_secrets"], true,
        "the child receives AFT's memory-only ticket"
    );
    assert_eq!(
        persisted["completion_has_non_ticket_env_secrets"], false,
        "the ordinary task has no other secret environment values"
    );
    sigkill_aft(owner);
    let mut restored = AftProcess::spawn();
    configure_background_with_ticket(&mut restored, project.path(), storage.path());
    drop(release_guard);
    wait_for_status(&mut restored, SESSION, &id, "completed");
    let drained = drain(&mut restored, SESSION);
    let completion = drained["bg_completions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|completion| completion["task_id"] == id)
        .unwrap();
    assert_eq!(
        completion["output_preview"],
        "ordinary post-restart output\n"
    );
    assert!(restored.shutdown().success());
}

#[test]
fn per_match_ack_wire_reports_settlement_only_after_last_terminal_watch() {
    let project = tempfile::tempdir().unwrap();
    let storage = spawn_storage_dir("storage");
    let release = project.path().join("release-terminal-matches");
    let release_guard = ReleaseOnDrop::new(release.clone());
    let command = format!(
        "{}; printf 'READY\\n'",
        crate::test_helpers::test_gate::gate_exists(&shell_quote_path(&release), "sleep 0.05"),
    );
    let mut aft = AftProcess::spawn();
    configure_background(&mut aft, project.path(), storage.path(), SESSION);
    let task_id = spawn_bg(&mut aft, SESSION, &command, Some(120_000));
    let first = notify_once(&mut aft, SESSION, &task_id, "READY");
    let second = notify(&mut aft, SESSION, &task_id, "READY", false);
    assert_eq!(first["success"], true);
    assert_eq!(second["success"], true);
    drop(release_guard);
    wait_for_status(&mut aft, SESSION, &task_id, "completed");
    // Terminal status is a snapshot, not a delivery barrier. Pattern frames
    // follow durable match writes, so observe both watches before testing drain.
    let mut awaiting_watch_ids = vec![
        first["watch_id"].as_str().unwrap(),
        second["watch_id"].as_str().unwrap(),
    ];
    assert_ne!(awaiting_watch_ids[0], awaiting_watch_ids[1]);
    let started = Instant::now();
    while !awaiting_watch_ids.is_empty() {
        if let Some(frame) = aft.try_read_next_timeout(Duration::from_millis(200)) {
            if frame["type"] == "bash_pattern_match" && frame["task_id"] == task_id {
                if let Some(watch_id) = frame["watch_id"].as_str() {
                    awaiting_watch_ids.retain(|awaiting| *awaiting != watch_id);
                }
            }
        }
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "timed out waiting for persisted pattern frames for {task_id}: {awaiting_watch_ids:?}"
        );
    }
    let pending = drain(&mut aft, SESSION)["pending_matches"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(pending.len(), 2);
    for (index, watch) in [first, second].iter().enumerate() {
        let frame = pending
            .iter()
            .find(|frame| frame["watch_id"] == watch["watch_id"])
            .unwrap();
        let ack = aft.send(&json!({
            "id": "terminal-match-ack", "command": "bash_ack_completions", "session_id": SESSION,
            "params": { "matches": [{ "task_id": task_id, "watch_id": watch["watch_id"], "match_offset": frame["match_offset"] }] },
        }).to_string());
        assert_eq!(ack["success"], true, "{ack:?}");
        assert_eq!(ack["acked_matches"][0]["watch_removed"], true);
        assert_eq!(ack["acked_matches"][0]["task_settled"], index == 1);
        let drained = drain(&mut aft, SESSION);
        assert_eq!(
            drained["pending_matches"].as_array().unwrap().len(),
            1 - index
        );
        assert!(drained["bg_completions"].as_array().unwrap().is_empty());
    }
    assert!(aft.shutdown().success());
}
