#![cfg(unix)]

// This regression drives the daemon's Unix-shaped drain restart: SIGTERM to the
// module process group. Windows uses CREATE_NEW_PROCESS_GROUP instead of POSIX
// process groups, so Windows coverage is the cross-target `cargo check` gate.

use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::helpers::ReleaseOnDrop;
use subc_protocol::session::{ModuleControlRequest, ModuleControlResponse};
use subc_protocol::{
    BindIdentity, Flags, Frame, FrameType, ModuleHelloBody, Principal, Priority, RouteTarget,
    PROTOCOL_VERSION,
};
use subc_transport::connection_file::{self, ConnectionInfo, Endpoint, SCHEMA_VERSION};
use subc_transport::{authenticate_server, read_frame, write_frame};
use tokio::net::{TcpListener, TcpStream};

const SESSION_ID: &str = "subc-detach-session";
const ROUTE_CHANNEL: u16 = 1;

#[path = "subc_detach_test/installer.rs"]
mod installer;

#[test]
fn subc_background_bash_survives_module_process_group_restart() {
    background_bash_survives_restart(None);
}

#[test]
#[cfg(debug_assertions)]
fn subc_background_bash_status_waits_for_persistence_after_restart() {
    // Only the restarted module delays its open; the task is already running
    // when status arrives during persistence initialization.
    background_bash_survives_restart(Some(1_500));
}

fn background_bash_survives_restart(database_open_delay_ms: Option<u64>) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");

    runtime.block_on(async {
        let project = tempfile::tempdir().expect("project tempdir");
        let storage = tempfile::tempdir().expect("storage tempdir");
        let conn_dir = tempfile::tempdir().expect("connection tempdir");
        let config_home = tempfile::tempdir().expect("config home tempdir");
        let data_home = tempfile::tempdir().expect("data home tempdir");
        write_user_config_with_local_secrets(config_home.path(), storage.path(), true);

        let listener = write_connection_file(conn_dir.path()).await;
        let conn_path = conn_dir.path().join("subc-connection.json");

        let ready = project.path().join("bg.ready");
        let stop = project.path().join("bg.stop");
        // Declare after all TempDirs: Rust drops locals in reverse declaration
        // order, so this guard writes the sentinel before any TempDir removes its directory.
        let _stop_guard = ReleaseOnDrop::new(stop.clone());
        let command = format!(
            "set -e; touch {ready}; for ((i=0; i<300; i++)); do if [ -f {stop} ]; then printf 'sentinel-stopped\\n'; exit 0; fi; printf 'sentinel-tick %s\\n' \"$i\"; printf '.' >> {ready}; sleep 0.2; done; exit 1",
            ready = shell_quote(&ready),
            stop = shell_quote(&stop),
        );

        let mut first_module = ModuleProcess::spawn(&conn_path, config_home.path(), data_home.path());
        let mut stream = accept_module(&listener).await;
        bind_route(&mut stream, project.path()).await;

        send_tool_call(
            &mut stream,
            ROUTE_CHANNEL,
            20,
            "bash",
            json!({
                "command": command,
                "background": true,
                "timeout": 60_000,
                "compressed": false,
            }),
        )
        .await;
        let launch = read_tool_response(&mut stream, 20, "background bash launch").await;
        assert!(!tool_result_is_error(&launch), "launch failed: {}", frame_body(&launch));
        let task_id = extract_task_id(&launch);
        wait_for_path(&ready, "background task ready file");

        let running = bash_status(&mut stream, 21, &task_id).await;
        assert_eq!(running["status"], "running", "unexpected running status: {running}");
        let child_pid = running["child_pid"]
            .as_u64()
            .and_then(|pid| u32::try_from(pid).ok())
            .expect("running bash_status should report child_pid");

        let first_exit = first_module.terminate_process_group(libc::SIGTERM);
        assert_eq!(
            first_exit.code(),
            Some(128 + libc::SIGTERM),
            "module should exit through the subc signal handler after detaching; signal={:?}, status={first_exit}",
            first_exit.signal()
        );
        drop(stream);
        assert_process_alive(child_pid, "background child after module process-group SIGTERM");
        let gap_start = std::fs::metadata(&ready).unwrap().len();
        let deadline = Instant::now() + Duration::from_secs(5);
        while std::fs::metadata(&ready).unwrap().len() <= gap_start {
            assert!(Instant::now() < deadline, "command stopped printing while AFT was away");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        let mut second_module = ModuleProcess::spawn_with_database_open_delay(
            &conn_path, config_home.path(), data_home.path(), database_open_delay_ms,
        );
        let mut stream = accept_module(&listener).await;
        bind_route(&mut stream, project.path()).await;

        let replayed = bash_status(&mut stream, 30, &task_id).await;
        assert_eq!(
            replayed["status"], "running",
            "fresh module should rehydrate running task: {replayed}"
        );
        assert_eq!(
            replayed["child_pid"].as_u64(),
            Some(u64::from(child_pid)),
            "rehydrated status should describe the same detached child"
        );
        assert!(replayed.get("store_unavailable").is_none(), "{replayed}");
        assert_process_alive(child_pid, "rehydrated background child");

        drop(_stop_guard);
        let completed = wait_for_status(&mut stream, 31, &task_id, "completed").await;
        assert_eq!(completed["exit_code"], 0, "task should exit cleanly: {completed}");
        let output = completed["output_preview"].as_str().unwrap_or_default();
        assert!(
            output.contains("sentinel-stopped"),
            "completion should surface captured output, got {completed}"
        );

        send_connection_goodbye(&mut stream).await;
        let second_exit = second_module.wait_for_exit("second module graceful shutdown");
        assert!(second_exit.success(), "second module exit status: {second_exit}");
    });
}

#[test]
fn subc_foreground_drain_preserves_route_harness_across_restart() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let project = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let conn_dir = tempfile::tempdir().unwrap();
        let config_home = tempfile::tempdir().unwrap();
        let data_home = tempfile::tempdir().unwrap();
        write_user_config(config_home.path(), storage.path());
        let listener = write_connection_file(conn_dir.path()).await;
        let conn_path = conn_dir.path().join("subc-connection.json");
        let ready = project.path().join("foreground.ready");
        let stop = project.path().join("foreground.stop");
        let release = ReleaseOnDrop::new(stop.clone());
        let mut first = ModuleProcess::spawn(&conn_path, config_home.path(), data_home.path());
        let mut stream = accept_module(&listener).await;
        bind_route_as(&mut stream, project.path(), ROUTE_CHANNEL, "runner").await;
        // Another consumer can configure the same root without owning this route.
        bind_route_as(&mut stream, project.path(), 2, "opencode").await;
        send_tool_call(&mut stream, ROUTE_CHANNEL, 20, "bash", json!({
            "command": sentinel_command(&ready, &stop), "wait": true,
            "timeout": 60_000, "compressed": false,
        })).await;
        wait_for_path(&ready, "foreground ready");
        send_module_draining(&mut stream).await;
        let detached = read_tool_response(&mut stream, 20, "drain detach").await;
        assert!(!tool_result_is_error(&detached), "{}", frame_body(&detached));
        let task_id = extract_task_id(&detached);
        let db = rusqlite::Connection::open(data_home.path().join("cortexkit/aft/aft.db")).unwrap();
        let (harness, stdout, stderr, pgid, notify): (String, String, String, i64, bool) = db.query_row(
            "SELECT harness, stdout_path, stderr_path, pgid, json_extract(metadata, '$.notify_on_completion') FROM bash_tasks WHERE task_id = ?1",
            [&task_id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
        ).unwrap();
        assert_eq!(harness, "runner", "persisted owner must be the command route, not the last root configure");
        assert!(pgid > 0 && notify);
        assert!(Path::new(&stdout).is_file() && Path::new(&stderr).is_file());
        assert!(frame_body(&detached).contains(&stdout), "detach must name its output: {}", frame_body(&detached));
        send_connection_goodbye(&mut stream).await;
        assert!(first.wait_for_exit("drained module").success());
        drop(stream);
        let mut second = ModuleProcess::spawn(&conn_path, config_home.path(), data_home.path());
        let mut stream = accept_module(&listener).await;
        bind_route_as(&mut stream, project.path(), ROUTE_CHANNEL, "runner").await;
        let running = bash_status(&mut stream, 30, &task_id).await;
        assert_eq!(running["status"], "running", "{running}");
        assert_eq!(running["child_pid"].as_i64(), Some(pgid));
        drop(release);
        let completed = wait_for_status(&mut stream, 31, &task_id, "completed").await;
        assert_eq!(completed["exit_code"], 0);
        assert!(completed["output_preview"].as_str().unwrap().contains("sentinel-stopped"));
        assert!(std::fs::read_to_string(&stdout).unwrap().contains("sentinel-stopped"));
        let session_dir = Path::new(&stdout).ancestors().nth(3).unwrap();
        let completion_delivered = || {
            use aft::bash_background::persistence::{read_task_at, resolve_task_layout};
            // The terminal watch updates the durable task record before SQLite catches up.
            let task = resolve_task_layout(session_dir, &task_id).unwrap();
            read_task_at(&task).unwrap().completion_delivered
        };
        assert!(!completion_delivered(), "restarted completion is pending before watch");
        send_tool_call(&mut stream, ROUTE_CHANNEL, 110, "bash_watch", json!({ "taskId": task_id })).await;
        let watch = read_tool_response(&mut stream, 110, "terminal watch delivery").await;
        assert!(!tool_result_is_error(&watch), "{}", frame_body(&watch));
        assert_eq!(tool_response_json(&watch)["status"], "completed");
        assert!(
            tool_response_json(&watch)["output_preview"].as_str().unwrap().contains("sentinel-stopped"),
            "{}", frame_body(&watch)
        );
        assert!(completion_delivered(), "terminal watch acknowledges the completion");
        send_connection_goodbye(&mut stream).await;
        assert!(second.wait_for_exit("restarted module").success());
        drop(stream);
        let mut third = ModuleProcess::spawn(&conn_path, config_home.path(), data_home.path());
        let mut stream = accept_module(&listener).await;
        bind_route_as(&mut stream, project.path(), ROUTE_CHANNEL, "runner").await;
        assert_eq!(bash_status(&mut stream, 120, &task_id).await["status"], "completed");
        assert!(completion_delivered(), "completion stays acknowledged across restart");
        send_connection_goodbye(&mut stream).await;
        assert!(third.wait_for_exit("collected module").success());
        let harnesses: String = db.query_row("SELECT group_concat(harness) FROM bash_tasks WHERE task_id = ?1", [&task_id], |row| row.get(0)).unwrap();
        assert_eq!(harnesses, "runner", "watchdog must not rewrite ownership");
    });
}

/// A root context is shared by routes from several harnesses, and each bind
/// reconfigures it with its own harness. An edit and a background command made
/// through the opencode route after a runner route bound the same root must
/// still be found by the opencode route after the module restarts, when only
/// the opencode route binds again.
#[test]
fn subc_undo_and_background_task_survive_restart_after_mixed_harness_binds() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        // Undo snapshots skip files under the system temp directory, so the
        // edited project lives under the target directory instead.
        let target_tmpdir = crate::test_helpers::test_target_tmpdir();
        std::fs::create_dir_all(&target_tmpdir).unwrap();
        let project = tempfile::tempdir_in(&target_tmpdir).unwrap();
        let storage = tempfile::tempdir().unwrap();
        let conn_dir = tempfile::tempdir().unwrap();
        let config_home = tempfile::tempdir().unwrap();
        let data_home = tempfile::tempdir().unwrap();
        write_user_config(config_home.path(), storage.path());
        let listener = write_connection_file(conn_dir.path()).await;
        let conn_path = conn_dir.path().join("subc-connection.json");
        let target = project.path().join("undo-target.txt");
        std::fs::write(&target, "original\n").unwrap();

        let mut first = ModuleProcess::spawn(&conn_path, config_home.path(), data_home.path());
        let mut stream = accept_module(&listener).await;
        bind_route(&mut stream, project.path()).await;
        // Another consumer configures the same root without owning this route.
        bind_route_as(&mut stream, project.path(), 2, "runner").await;

        send_tool_call(
            &mut stream,
            ROUTE_CHANNEL,
            20,
            "write",
            json!({ "filePath": target.to_string_lossy(), "content": "changed\n" }),
        )
        .await;
        let written = read_tool_response(&mut stream, 20, "opencode write").await;
        assert!(!tool_result_is_error(&written), "{}", frame_body(&written));
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "changed\n");

        send_tool_call(
            &mut stream,
            ROUTE_CHANNEL,
            21,
            "bash",
            json!({
                "command": "echo mixed-harness-done", "background": true,
                "timeout": 60_000, "compressed": false,
            }),
        )
        .await;
        let launch = read_tool_response(&mut stream, 21, "opencode background launch").await;
        assert!(!tool_result_is_error(&launch), "{}", frame_body(&launch));
        let task_id = extract_task_id(&launch);
        wait_for_status(&mut stream, 22, &task_id, "completed").await;

        send_module_draining(&mut stream).await;
        send_connection_goodbye(&mut stream).await;
        assert!(first.wait_for_exit("mixed-harness module").success());
        drop(stream);

        let mut second = ModuleProcess::spawn(&conn_path, config_home.path(), data_home.path());
        let mut stream = accept_module(&listener).await;
        bind_route(&mut stream, project.path()).await;

        let replayed = bash_status(&mut stream, 40, &task_id).await;
        assert_eq!(replayed["status"], "completed", "{replayed}");
        assert!(
            replayed["output_preview"]
                .as_str()
                .unwrap_or_default()
                .contains("mixed-harness-done"),
            "{replayed}"
        );

        send_tool_call(
            &mut stream,
            ROUTE_CHANNEL,
            50,
            "safety",
            json!({ "op": "undo", "filePath": target.to_string_lossy() }),
        )
        .await;
        let undo = read_tool_response(&mut stream, 50, "undo after restart").await;
        assert!(
            !tool_result_is_error(&undo),
            "undo history written through the opencode route must survive the restart: {}",
            frame_body(&undo)
        );
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "original\n");

        send_connection_goodbye(&mut stream).await;
        assert!(second.wait_for_exit("restarted module").success());
    });
}

#[test]
fn subc_foreign_harness_cannot_observe_or_recover_task() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let project = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let conn_dir = tempfile::tempdir().unwrap();
        let config_home = tempfile::tempdir().unwrap();
        let data_home = tempfile::tempdir().unwrap();
        write_user_config(config_home.path(), storage.path());
        let listener = write_connection_file(conn_dir.path()).await;
        let conn_path = conn_dir.path().join("subc-connection.json");
        let ready = project.path().join("foreign.ready");
        let stop = project.path().join("foreign.stop");
        let _release = ReleaseOnDrop::new(stop.clone());
        let mut first = ModuleProcess::spawn(&conn_path, config_home.path(), data_home.path());
        let mut stream = accept_module(&listener).await;
        bind_route_as(&mut stream, project.path(), ROUTE_CHANNEL, "runner").await;
        send_tool_call(
            &mut stream,
            ROUTE_CHANNEL,
            20,
            "bash",
            json!({
                "command": sentinel_command(&ready, &stop), "background": true,
                "timeout": 60_000, "compressed": false,
            }),
        )
        .await;
        let launch = read_tool_response(&mut stream, 20, "runner launch").await;
        let task_id = extract_task_id(&launch);
        wait_for_path(&ready, "runner task ready");
        let running = bash_status(&mut stream, 21, &task_id).await;
        let stdout = running["output_path"].as_str().unwrap();
        let stderr = running["stderr_path"].as_str().unwrap();
        send_module_draining(&mut stream).await;
        send_connection_goodbye(&mut stream).await;
        assert!(first.wait_for_exit("runner module").success());
        drop(stream);
        let mut second = ModuleProcess::spawn(&conn_path, config_home.path(), data_home.path());
        let mut stream = accept_module(&listener).await;
        bind_route(&mut stream, project.path()).await;
        send_tool_call(
            &mut stream,
            ROUTE_CHANNEL,
            30,
            "bash_status",
            json!({ "task_id": task_id }),
        )
        .await;
        let refused = read_tool_response(&mut stream, 30, "foreign task refusal").await;
        assert!(
            tool_result_is_error(&refused),
            "must not adopt a foreign namespace"
        );
        let text = frame_body(&refused);
        assert!(
            text.contains(&format!("background task not found: {task_id}"))
                && !text.contains(stdout)
                && !text.contains(stderr),
            "{text}"
        );
        send_tool_call(
            &mut stream,
            ROUTE_CHANNEL,
            40,
            "bash_watch",
            json!({ "taskId": task_id, "pattern": "sentinel-stopped" }),
        )
        .await;
        let refused_watch = read_tool_response(&mut stream, 40, "foreign watch refusal").await;
        let text = frame_body(&refused_watch);
        assert!(
            tool_result_is_error(&refused_watch)
                && text.contains("task_not_found")
                && !text.contains(stdout)
                && !text.contains(stderr),
            "{text}"
        );
        assert_process_alive(
            running["child_pid"].as_u64().unwrap() as u32,
            "unadopted child",
        );
        send_connection_goodbye(&mut stream).await;
        assert!(second.wait_for_exit("refusal module").success());
        drop(stream);
        // Returning to the owning namespace restores normal process control.
        let mut third = ModuleProcess::spawn(&conn_path, config_home.path(), data_home.path());
        let mut stream = accept_module(&listener).await;
        bind_route_as(&mut stream, project.path(), ROUTE_CHANNEL, "runner").await;
        send_tool_call(
            &mut stream,
            ROUTE_CHANNEL,
            31,
            "bash_kill",
            json!({ "task_id": task_id }),
        )
        .await;
        let killed = read_tool_response(&mut stream, 31, "rehydrated kill").await;
        assert!(!tool_result_is_error(&killed), "{}", frame_body(&killed));
        wait_for_status(&mut stream, 32, &task_id, "killed").await;
        send_connection_goodbye(&mut stream).await;
        assert!(third.wait_for_exit("owning module").success());
    });
}

#[test]
fn index_takes_storage_lease_before_cache_access() {
    let temp = tempfile::tempdir().unwrap();
    let storage = temp.path().join("storage");
    std::fs::create_dir_all(storage.join("retention")).unwrap();
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(storage.join("retention/daemon-use.lock"))
        .unwrap();
    lock.try_lock().unwrap();
    let output = Command::new(crate::test_helpers::aft_binary::source_binary())
        .arg("index")
        .env("AFT_STORAGE_DIR", &storage)
        .env("XDG_CONFIG_HOME", temp.path().join("config"))
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("cannot acquire storage lease"),
        "{output:?}"
    );
    assert!(!storage.join("logs").exists());
}

#[test]
fn subc_process_storage_lease_covers_configure_loop_and_exit_tail() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let project = tempfile::tempdir().unwrap();
        let config = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let conn = tempfile::tempdir().unwrap();
        let storage = data.path().join("cortexkit/aft");
        std::fs::create_dir_all(storage.join("retention")).unwrap();
        std::fs::create_dir_all(config.path().join("cortexkit")).unwrap();
        std::fs::write(
            config.path().join("cortexkit/aft.jsonc"),
            r#"{"indexes":{"trigram":false,"semantic":false,"callgraph":false}}"#,
        )
        .unwrap();
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(storage.join("retention/daemon-use.lock"))
            .unwrap();
        lock.try_lock().unwrap();
        let listener = write_connection_file(conn.path()).await;
        let conn_path = conn.path().join("subc-connection.json");
        let blocked_stderr = data.path().join("storage-busy.stderr");
        let mut blocked = ModuleProcess::spawn_with_stderr(
            &conn_path,
            config.path(),
            data.path(),
            Some(&blocked_stderr),
        );
        assert!(!blocked.wait_for_exit("storage-busy startup").success());
        let diagnostic = std::fs::read_to_string(blocked_stderr).unwrap();
        assert!(
            diagnostic.contains("cannot acquire storage lease"),
            "{diagnostic}"
        );
        assert!(
            !storage.join("logs").exists(),
            "binary initialized logging before taking its storage lease"
        );
        lock.unlock().unwrap();
        for bind in [false, true] {
            let stderr_path = data
                .path()
                .join(if bind { "bound.stderr" } else { "idle.stderr" });
            let probe = data
                .path()
                .join(if bind { "bound.ready" } else { "idle.ready" });
            let mut module = ModuleProcess::spawn_with_storage_probe(
                &conn_path,
                config.path(),
                data.path(),
                &probe,
                &stderr_path,
            );
            let mut stream =
                accept_module_with_diagnostics(&listener, &mut module.child, &stderr_path).await;
            assert!(matches!(
                lock.try_lock(),
                Err(std::fs::TryLockError::WouldBlock)
            ));
            if bind {
                bind_route(&mut stream, project.path()).await;
            }
            assert!(matches!(
                lock.try_lock(),
                Err(std::fs::TryLockError::WouldBlock)
            ));
            send_connection_goodbye(&mut stream).await;
            tokio::time::timeout(Duration::from_secs(15), async {
                while !probe.is_file() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("module did not reach the production exit tail");
            assert!(
                matches!(lock.try_lock(), Err(std::fs::TryLockError::WouldBlock)),
                "storage lease ended before the process exit tail"
            );
            std::fs::write(probe.with_extension("release"), b"release").unwrap();
            assert!(module.wait_for_exit("storage lease process exit").success());
            lock.try_lock().unwrap();
            lock.unlock().unwrap();
        }
    });
}

#[test]
fn subc_bare_eof_exits_nonzero_and_goodbye_exits_zero() {
    const CONNECTION_LOST_EXIT_CODE: i32 = 3;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");

    runtime.block_on(async {
        let project = tempfile::tempdir().expect("project tempdir");
        let storage = tempfile::tempdir().expect("storage tempdir");
        let conn_dir = tempfile::tempdir().expect("connection tempdir");
        let config_home = tempfile::tempdir().expect("config home tempdir");
        let data_home = tempfile::tempdir().expect("data home tempdir");
        write_user_config(config_home.path(), storage.path());
        let listener = write_connection_file(conn_dir.path()).await;
        let conn_path = conn_dir.path().join("subc-connection.json");

        // Arm 1: the daemon's socket goes away with no Goodbye (the 2026-09-06
        // outage shape: the daemon dropped the module connection on a client
        // error and the module exited 0, so nothing respawned it for 4.5 h).
        let mut module = ModuleProcess::spawn(&conn_path, config_home.path(), data_home.path());
        let mut stream = accept_module(&listener).await;
        bind_route(&mut stream, project.path()).await;
        drop(stream);
        let exit = module.wait_for_exit("module after bare EOF");
        assert_eq!(
            exit.code(),
            Some(CONNECTION_LOST_EXIT_CODE),
            "bare EOF must exit with the connection-lost code so the supervisor respawns; status={exit}"
        );

        // Arm 2 (control): an explicit channel-0 Goodbye is a stop request.
        let mut module = ModuleProcess::spawn(&conn_path, config_home.path(), data_home.path());
        let mut stream = accept_module(&listener).await;
        bind_route(&mut stream, project.path()).await;
        send_connection_goodbye(&mut stream).await;
        let exit = module.wait_for_exit("module after channel-0 Goodbye");
        assert_eq!(
            exit.code(),
            Some(0),
            "channel-0 Goodbye is a stop request and must exit 0; status={exit}"
        );
    });
}

/// A supervisor restart or daemon shutdown sends `module.draining`, then the
/// daemon closes the module's connection. That end is initiated by the
/// supervisor, so the module must exit 0 and say so in its log; the supervisor
/// reads any non-zero exit as a crash. A 2026-09-24 daemon shutdown recorded
/// such an exit as `exit 1` with no log line explaining it. Both ways the
/// daemon can drop the socket are driven: an orderly close (EOF) and an abort
/// (reset) while a request is still held open. The bare-EOF test above is the
/// control: without the drain notice the same close is still a lost
/// connection (exit 3).
#[test]
fn subc_connection_close_after_drain_exits_zero_and_logs_it() {
    const DRAIN_CLOSE_LINE: &str = "daemon closed the connection after its module.draining notice; supervisor-initiated shutdown, exiting 0";
    const EXIT_LINE: &str = "subc module stopped at the daemon's request; exiting 0";
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");

    runtime.block_on(async {
        let project = tempfile::tempdir().expect("project tempdir");
        let storage = tempfile::tempdir().expect("storage tempdir");
        let conn_dir = tempfile::tempdir().expect("connection tempdir");
        let config_home = tempfile::tempdir().expect("config home tempdir");
        let data_home = tempfile::tempdir().expect("data home tempdir");
        let logs = tempfile::tempdir().expect("module stderr tempdir");
        write_user_config(config_home.path(), storage.path());
        let listener = write_connection_file(conn_dir.path()).await;
        let conn_path = conn_dir.path().join("subc-connection.json");

        for abort in [false, true] {
            let label = if abort { "reset" } else { "close" };
            let stderr_path = logs.path().join(format!("module-{label}.stderr"));
            let mut module = ModuleProcess::spawn_with_stderr(
                &conn_path,
                config_home.path(),
                data_home.path(),
                Some(&stderr_path),
            );
            let mut stream =
                accept_module_with_diagnostics(&listener, &mut module.child, &stderr_path).await;
            bind_route(&mut stream, project.path()).await;
            if abort {
                // A request still held when the daemon aborts the socket: the
                // module is mid-answer when the connection goes.
                send_tool_call(
                    &mut stream,
                    ROUTE_CHANNEL,
                    40,
                    "bash",
                    json!({
                        "command": "sleep 5",
                        "foreground_orchestrate": true,
                        "wait": true,
                        "timeout": 60_000,
                        "compressed": false,
                    }),
                )
                .await;
            }
            send_module_draining(&mut stream).await;
            // Let the module act on the notice before the daemon drops it.
            tokio::time::sleep(Duration::from_millis(500)).await;
            if abort {
                // Linger 0 makes the drop send a reset instead of a FIN. It
                // cannot block here: there is nothing left to flush.
                #[allow(deprecated)]
                let linger = stream.set_linger(Some(Duration::ZERO));
                linger.expect("set linger 0");
            }
            drop(stream);

            let exit = module.wait_for_exit(&format!("module after drain and {label}"));
            let log = std::fs::read_to_string(&stderr_path).expect("read module stderr");
            assert_eq!(
                exit.code(),
                Some(0),
                "a connection {label} after module.draining is a supervisor-initiated shutdown and must exit 0; status={exit}; log tail:\n{}",
                log_tail(&log)
            );
            assert!(
                log.contains(DRAIN_CLOSE_LINE) && log.contains(EXIT_LINE),
                "the module log must say why it exited 0 after the drain ({label}); log tail:\n{}",
                log_tail(&log)
            );
        }
    });
}

#[test]
fn subc_drain_exits_with_many_live_lsp_servers_in_one_deadline() {
    // Four independent slow servers distinguish one shared budget from a
    // per-server budget while keeping the negative control below the hang cap.
    drain_with_live_lsp_servers_and_writer("", false, "40", None, false, 4);
}

/// Servers that ignore the Shutdown request and SIGTERM, and linger after
/// their client leaves, stop only for a forced kill. An injected 30 s fake
/// server exit delay, rather than busy-loop threads, prevents natural exit
/// from satisfying the test. The LSP phase (kill and reap included) must end
/// within its ceiling, the whole exit within the drain budget, and no server
/// may outlive the module.
#[test]
fn subc_drain_exit_stays_bounded_when_lsp_servers_ignore_sigterm_with_delayed_exit() {
    drain_with_live_lsp_servers(
        "AFT_FAKE_LSP_IGNORE_SIGTERM=1 AFT_FAKE_LSP_EXIT_DELAY_MS=30000",
        false,
    );
}

/// Scoped inspect waits, within its startup budget, for a server it starts:
/// with every fake server slow to come up (nothing, not even its pid file,
/// exists for half a second), each inspect still answers only after that
/// root's server is running, so all 34 pid files exist when the drain starts.
#[test]
fn subc_drain_with_slow_starting_lsp_servers_finds_every_server_started() {
    drain_with_live_lsp_servers("AFT_FAKE_LSP_START_DELAY_MS=500", false);
}

#[test]
fn subc_drain_with_active_ort_flushes_final_line_before_hard_exit() {
    drain_with_live_lsp_servers("", true);
}

#[test]
fn subc_drain_with_slow_writer_persists_terminal_line() {
    drain_with_live_lsp_servers_and_writer("", false, "1000", Some("1000"), true, 34);
}

/// Bind independent roots that each start a fake rust-analyzer which never
/// answers Shutdown, then check the LSP phase's own budget and absence of
/// surviving children. `server_env` holds extra
/// `NAME=value` assignments for the fake servers, including deterministic
/// startup and exit delays.
fn drain_with_live_lsp_servers(server_env: &str, active_ort: bool) {
    drain_with_live_lsp_servers_and_writer(server_env, active_ort, "40", None, false, 34);
}

fn drain_with_live_lsp_servers_and_writer(
    server_env: &str,
    active_ort: bool,
    writer_delay: &str,
    flush_hold: Option<&str>,
    phase_rendezvous: bool,
    server_count: usize,
) {
    assert!(
        server_count >= 3,
        "shared-deadline proof needs at least three servers"
    );
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    runtime.block_on(async {
        let projects = (0..server_count)
            .map(|_| tempfile::tempdir().unwrap())
            .collect::<Vec<_>>();
        let storage = tempfile::tempdir().unwrap();
        let conn_dir = tempfile::tempdir().unwrap();
        let config_home = tempfile::tempdir().unwrap();
        let data_home = tempfile::tempdir().unwrap();
        let pids = tempfile::tempdir().unwrap();
        let logs = tempfile::tempdir().unwrap();
        let stderr_path = logs.path().join("module.stderr");
        let phase_events_path = logs.path().join("exit-phase-events.log");
        let config_dir = config_home.path().join("cortexkit");
        std::fs::create_dir_all(&config_dir).unwrap();
        let fake = crate::test_helpers::fake_lsp::fake_server_binary();
        let bin_dir = tempfile::tempdir().unwrap();
        let wrapper = bin_dir.path().join("rust-analyzer");
        let source = format!(
            "#!/bin/sh\nAFT_FAKE_LSP_IGNORE_SHUTDOWN=1 {server_env} AFT_FAKE_LSP_PID_DIR='{}' exec '{}' \"$@\"\n",
            pids.path().display(),
            fake.display()
        );
        crate::test_helpers::executable_cache::link_cached_executable(
            &wrapper,
            source.as_bytes(),
        )
        .unwrap();
        std::fs::write(
            config_dir.join("aft.jsonc"),
            serde_json::to_vec(&json!({
                "storage_dir": storage.path(),
                // Exercise shutdown of every fixture server, not capacity eviction
                // of older roots before the exit phase begins. Only the user tier
                // may raise the process-wide budget above the default.
                "lsp": { "max_servers": server_count },
                "indexes": { "trigram": false, "semantic": false, "callgraph": false }
            }))
            .unwrap(),
        )
        .unwrap();
        let listener = write_connection_file(conn_dir.path()).await;
        let conn_path = conn_dir.path().join("subc-connection.json");
        let mut module = ModuleProcess::spawn_with_exit_hooks(
            &conn_path,
            config_home.path(),
            data_home.path(),
            Some(&stderr_path),
            Some(bin_dir.path()),
            active_ort,
            true,
            writer_delay,
            flush_hold,
            phase_rendezvous.then_some(phase_events_path.as_path()),
            None,
            &[],
        );
        let mut stream = accept_module(&listener).await;
        for (index, project) in projects.iter().enumerate() {
            std::fs::write(
                project.path().join("Cargo.toml"),
                "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            )
            .unwrap();
            std::fs::create_dir_all(project.path().join("src")).unwrap();
            let source = project.path().join("src/main.rs");
            std::fs::write(&source, "source").unwrap();
            bind_route_as(&mut stream, project.path(), (index + 1) as u16, "opencode").await;
            let corr = 100 + index as u64;
            send_tool_call(
                &mut stream,
                (index + 1) as u16,
                corr,
                "inspect",
                json!({"scope": source}),
            )
            .await;
            let result = read_frame_timeout(&mut stream, "spawn fake LSP").await;
            assert_eq!(result.header.channel, (index + 1) as u16);
            assert_eq!(result.header.corr, corr);
            assert!(!tool_result_is_error(&result), "{}", frame_body(&result));
        }
        let children = std::fs::read_dir(pids.path())
            .unwrap()
            .map(|entry| {
                entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .parse::<u32>()
                    .unwrap()
            })
            .collect::<Vec<_>>();
        assert_eq!(children.len(), server_count, "every root must own a live server");
        send_module_draining(&mut stream).await;
        let drained = Instant::now();
        send_connection_goodbye(&mut stream).await;
        let exit = module.wait_for_exit("drained module with live LSP servers");
        let elapsed = drained.elapsed();
        eprintln!(
            "drain completion to process exit: {} ms",
            elapsed.as_millis()
        );
        let log = std::fs::read_to_string(&stderr_path).unwrap();
        if phase_rendezvous {
            let events = std::fs::read_to_string(&phase_events_path)
                .expect("shutdown phase event hook recorded its boundaries");
            assert_lsp_shutdown_phase_recorded(&events);
        }
        if writer_delay == "1000" {
            assert!(log.contains("phase=log_flush_done flushed=false"),
                "slow writer must exhaust the async flush budget: {}", log_tail(&log));
            // The terminal marker is mirrored to stderr after the queued
            // flush; the stderr exit fence must deliver it there as well as
            // to the durable file checked below.
            assert!(log.contains("subc exit phase=process_exit mode="),
                "stderr exit fence must deliver the terminal marker: {}", log_tail(&log));
        }
        // Print phase and LSP summary lines. The bound below uses the LSP
        // phase's own elapsed value, never the outer process-exit observation.
        for line in log
            .lines()
            .filter(|line| line.contains("subc exit phase=") || line.contains("lsp shutdown_all:"))
        {
            eprintln!("{line}");
        }
        assert!(exit.success(), "{exit}; {}", log_tail(&log));
        // The process wait has a generous hang ceiling. Correct teardown is
        // proved below by its phases, durable terminal marker and child census,
        // not by how quickly the runner schedules this assertion thread.
        let shutdowns = log
            .lines()
            .filter(|line| line.contains("subc exit phase=lsp_shutdown "))
            .collect::<Vec<_>>();
        assert_eq!(shutdowns.len(), 1, "one shared LSP shutdown phase: {log}");
        assert!(
            shutdowns[0].contains(" budget_ms=1500 "),
            "all servers must be admitted under one 1500 ms shutdown budget: {log}"
        );
        // Connection teardown leaves every running server to the exit phase,
        // so the phase takes all of them however late the runner schedules it.
        assert!(
            shutdowns[0].contains(&format!(" servers={server_count} ")),
            "the exit phase must take every root's running server: {}",
            shutdowns[0]
        );
        let durable_path = data_home.path().join("aft").join("logs").join(format!("aft-{}.log", module.child.id()));
        let durable = std::fs::read_to_string(&durable_path)
            .unwrap_or_else(|error| panic!("{}: {error}", durable_path.display()));
        let mode = if active_ort { "skip_native_teardown" } else { "return" };
        assert!(
            durable.contains(&format!("subc exit phase=process_exit mode={mode}")),
            "missing durable terminal marker; {}", log_tail(&durable)
        );
        if active_ort {
            assert!(durable.contains("phase=ort_quiesce active=1 budget_ms=0"), "{}", log_tail(&durable));
        }
        // One summary, covering every server: the exit phase owns them all, so
        // its count does not depend on timing. The graceful/killed split does.
        let summaries: Vec<&str> = log
            .lines()
            .filter(|line| line.contains("lsp shutdown_all: servers="))
            .collect();
        assert_eq!(
            summaries.len(),
            1,
            "expected one shutdown summary; {}",
            log_tail(&log)
        );

        let summary_field = |field: &str| {
            summaries[0]
                .split_whitespace()
                .find_map(|word| word.strip_prefix(field))
                .and_then(|value| value.parse::<u128>().ok())
                .unwrap_or_else(|| panic!("missing {field} in shutdown summary: {}", summaries[0]))
        };
        let servers = summary_field("servers=");
        assert_eq!(
            servers, server_count as u128,
            "shared-deadline proof needs every server stopped by the exit phase: {}",
            summaries[0]
        );
        let lsp_elapsed_ms = summary_field("elapsed_ms=");
        let lsp_ceiling_ms = 2 * aft::lsp::manager::LSP_SHUTDOWN_ALL_BUDGET.as_millis();
        // Measure AFT's phase, not the parent thread's wakeup or process exit.
        // Two shared budgets tolerate overshoot but not N sequential budgets.
        assert!(
            lsp_elapsed_ms < lsp_ceiling_ms,
            "LSP shutdown took {lsp_elapsed_ms} ms for {servers} servers; expected less than two shared budgets ({lsp_ceiling_ms} ms): {}",
            log_tail(&log)
        );

        // A server killed too late to be reaped before the module exited is
        // reaped by the system right after, so allow that a moment.
        let deadline = Instant::now() + Duration::from_secs(30);
        for pid in children {
            while aft_base::process::is_process_alive(pid) && Instant::now() < deadline
            {
                std::thread::sleep(Duration::from_millis(20));
            }
            assert!(
                !aft_base::process::is_process_alive(pid),
                "orphaned LSP pid {pid}"
            );
        }
    });
}

fn log_tail(log: &str) -> String {
    let lines = log.lines().collect::<Vec<_>>();
    lines[lines.len().saturating_sub(20)..].join("\n")
}

/// The LSP shutdown phase ran once, start before end. It is the only exit
/// phase left that records boundaries; the index flush it used to overlap went
/// with the retired text index.
fn assert_lsp_shutdown_phase_recorded(events: &str) {
    let events = events.lines().collect::<Vec<_>>();
    let position = |event: &str| {
        let positions = events
            .iter()
            .enumerate()
            .filter_map(|(index, recorded)| (*recorded == event).then_some(index))
            .collect::<Vec<_>>();
        assert_eq!(positions.len(), 1, "expected one {event} event: {events:?}");
        positions[0]
    };

    let lsp_start = position("lsp_shutdown:start");
    let lsp_end = position("lsp_shutdown:end");
    assert!(
        lsp_start < lsp_end,
        "invalid LSP shutdown interval: {events:?}"
    );
}

pub(super) fn write_user_config(config_home: &Path, storage: &Path) {
    write_user_config_with_local_secrets(config_home, storage, false);
}

fn write_user_config_with_local_secrets(config_home: &Path, storage: &Path, enabled: bool) {
    let config_dir = config_home.join("cortexkit");
    std::fs::create_dir_all(&config_dir).expect("create user config dir");
    std::fs::write(
        config_dir.join("aft.jsonc"),
        serde_json::to_string(&json!({
            "storage_dir": storage,
            "bash": { "background": true },
            "secrets": { "local": { "enabled": enabled } },
            "indexes": { "trigram": false, "semantic": false, "callgraph": false },
        }))
        .expect("serialize user config"),
    )
    .expect("write user config");
}

pub(super) async fn write_raw_connection_file(conn_dir: &Path) -> TcpListener {
    write_raw_connection_file_with_version(conn_dir, "subc-detach-test").await
}

pub(super) async fn write_raw_connection_file_with_version(
    conn_dir: &Path,
    daemon_version: &str,
) -> TcpListener {
    // The connection-file contract rejects writable shared parents, even
    // when a permissive runner umask gives its temporary directories 0775.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(conn_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let std_listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind fake daemon");
    std_listener
        .set_nonblocking(true)
        .expect("set fake daemon nonblocking");
    let port = std_listener.local_addr().expect("fake daemon addr").port();
    let conn_path = conn_dir.join("subc-connection.json");
    let conn = ConnectionInfo {
        schema: SCHEMA_VERSION,
        wire_version: Some(PROTOCOL_VERSION),
        endpoints: vec![Endpoint {
            host: "127.0.0.1".to_string(),
            port,
        }],
        key: vec![0x42; subc_transport::KEY_LEN],
        daemon_id: [0x24; subc_transport::DAEMON_ID_LEN],
        pid: std::process::id(),
        daemon_ver: daemon_version.to_string(),
    };
    connection_file::write_atomic(&conn_path, &conn).expect("write connection file");
    TcpListener::from_std(std_listener).expect("tokio listener")
}

pub(super) struct ModuleListener {
    modules: tokio::sync::Mutex<tokio::sync::mpsc::UnboundedReceiver<(TcpStream, Frame)>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for ModuleListener {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub(super) async fn write_connection_file(conn_dir: &Path) -> ModuleListener {
    let listener = write_raw_connection_file(conn_dir).await;
    let (modules, receiver) = tokio::sync::mpsc::unbounded_channel();
    let task = tokio::spawn(async move {
        let mut connections = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                accepted = listener.accept() => {
                    let (mut stream, _) = accepted.expect("accept daemon connection");
                    let modules = modules.clone();
                    connections.spawn(async move {
                        // Authentication is shared by modules and consumers. Only
                        // the first framed message identifies a module registration.
                        if authenticate_server(
                            &mut stream,
                            &[0x42; subc_transport::KEY_LEN],
                            &[0x24; subc_transport::DAEMON_ID_LEN],
                            "0.39.0",
                            Duration::from_secs(30),
                        ).await.is_err() {
                            return;
                        }
                        let Ok(Ok(Some(first))) = tokio::time::timeout(
                            Duration::from_secs(5), read_frame(&mut stream)
                        ).await else { return; };
                        if first.header.ty == FrameType::Hello && first.header.channel == 0 {
                            let _ = modules.send((stream, first));
                        } else {
                            crate::subc_fake::serve_without_modules(stream, first).await;
                        }
                    });
                }
                Some(result) = connections.join_next() => result.expect("daemon connection handler"),
            }
        }
    });
    ModuleListener {
        modules: tokio::sync::Mutex::new(receiver),
        task,
    }
}

#[tokio::test]
async fn module_listener_refuses_bus_consumers_without_consuming_module_restarts() {
    let directory = tempfile::tempdir().unwrap();
    let listener = write_connection_file(directory.path()).await;
    let connection =
        connection_file::read_for_client(&directory.path().join("subc-connection.json")).unwrap();
    let address = format!("127.0.0.1:{}", connection.endpoints[0].port);

    // An abandoned startup socket must not become the next module session.
    drop(TcpStream::connect(&address).await.unwrap());
    let mut consumer = TcpStream::connect(&address).await.unwrap();
    subc_transport::authenticate_client(&mut consumer, &connection, Duration::from_secs(5))
        .await
        .unwrap();
    for module in ["ckbus", "absent-module"] {
        send_frame(
            &mut consumer,
            Frame::build(
                FrameType::Request,
                control_flags(),
                0,
                0,
                77,
                serde_json::to_vec(&json!({
                    "op": "route.open",
                    "target": {"kind": "management_surface", "module_id": module},
                    "identity": {"harness": "aft", "session": "bus"}
                }))
                .unwrap(),
            )
            .unwrap(),
        )
        .await;
        let refusal = read_any_frame_timeout(&mut consumer, "consumer route refusal").await;
        assert_eq!(refusal.header.ty, FrameType::Error);
        assert_eq!(refusal.header.channel, 0);
        assert_eq!(refusal.header.corr, 77);
        assert_eq!(
            serde_json::from_slice::<Value>(&refusal.body).unwrap()["code"],
            "target_unavailable"
        );
    }

    for _ in 0..2 {
        let mut module = TcpStream::connect(&address).await.unwrap();
        subc_transport::authenticate_client(&mut module, &connection, Duration::from_secs(5))
            .await
            .unwrap();
        send_frame(
            &mut module,
            Frame::build(
                FrameType::Hello,
                control_flags(),
                0,
                0,
                1,
                serde_json::to_vec(&ModuleHelloBody {
                    manifest: subc_protocol::manifest::ModuleManifest::builder("aft", "0.0.0")
                        .build(),
                    protocol_ver: PROTOCOL_VERSION,
                    control_ops: None,
                    launch_nonce: None,
                    module_capabilities: None,
                    resume_token: None,
                })
                .unwrap(),
            )
            .unwrap(),
        )
        .await;
        let (stream, _) = accept_module_hello(&listener).await;
        let ack = read_any_frame_timeout(&mut module, "module hello ack").await;
        assert_eq!(ack.header.ty, FrameType::HelloAck);
        assert_eq!(ack.header.corr, 1);
        drop(stream);
    }
}

pub(super) struct ModuleProcess {
    pub(super) child: Child,
}

impl ModuleProcess {
    fn spawn_with_storage_probe(
        conn_path: &Path,
        config_home: &Path,
        data_home: &Path,
        probe: &Path,
        stderr_path: &Path,
    ) -> Self {
        use std::os::unix::process::CommandExt;
        let binary = crate::test_helpers::aft_binary::aft_binary();
        let mut command = Command::new(binary);
        command
            .args([std::ffi::OsStr::new("--subc"), conn_path.as_os_str()])
            .env("XDG_CONFIG_HOME", config_home)
            .env("XDG_DATA_HOME", data_home)
            .env("AFT_TEST_STORAGE_LEASE_EXIT_PROBE", probe)
            .env("AFT_TEST_SUBC_STARTUP_TRACE", "1")
            .env("AFT_TEST_DISABLE_FILE_WATCHER", "1")
            .env_remove("AFT_STORAGE_DIR")
            .env_remove("AFT_DATA_HOME")
            .env_remove("SUBC_MODULE_ID")
            .env_remove("SUBC_LAUNCH_NONCE")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(stderr_path).expect("create module stderr file"));
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        Self {
            child: command.spawn().unwrap(),
        }
    }

    pub(super) fn spawn(conn_path: &Path, config_home: &Path, data_home: &Path) -> Self {
        Self::spawn_with_stderr(conn_path, config_home, data_home, None)
    }

    /// Spawns the module, sending its stderr (which carries every log line)
    /// to `stderr_path` when given.
    fn spawn_with_stderr(
        conn_path: &Path,
        config_home: &Path,
        data_home: &Path,
        stderr_path: Option<&Path>,
    ) -> Self {
        Self::spawn_with_stderr_and_path(conn_path, config_home, data_home, stderr_path, None)
    }

    fn spawn_with_stderr_and_path(
        conn_path: &Path,
        config_home: &Path,
        data_home: &Path,
        stderr_path: Option<&Path>,
        bin_dir: Option<&Path>,
    ) -> Self {
        Self::spawn_with_exit_hooks(
            conn_path,
            config_home,
            data_home,
            stderr_path,
            bin_dir,
            false,
            false,
            "40",
            None,
            None,
            None,
            &[],
        )
    }

    fn spawn_with_database_open_delay(
        conn_path: &Path,
        config_home: &Path,
        data_home: &Path,
        delay_ms: Option<u64>,
    ) -> Self {
        Self::spawn_with_exit_hooks(
            conn_path,
            config_home,
            data_home,
            None,
            None,
            false,
            false,
            "40",
            None,
            None,
            delay_ms,
            &[],
        )
    }

    fn spawn_with_exit_hooks(
        conn_path: &Path,
        config_home: &Path,
        data_home: &Path,
        stderr_path: Option<&Path>,
        bin_dir: Option<&Path>,
        active_ort: bool,
        busy_index: bool,
        writer_delay: &str,
        flush_hold: Option<&str>,
        phase_events_path: Option<&Path>,
        database_open_delay_ms: Option<u64>,
        extra_env: &[(&str, &std::ffi::OsStr)],
    ) -> Self {
        use std::os::unix::process::CommandExt;

        let stderr = match stderr_path {
            Some(path) => {
                Stdio::from(std::fs::File::create(path).expect("create module stderr file"))
            }
            None => Stdio::null(),
        };
        let binary = crate::test_helpers::aft_binary::aft_binary();
        let mut command = Command::new(binary);
        command
            .arg("--subc")
            .arg(conn_path)
            .env("AFT_TEST_DISABLE_FILE_WATCHER", "1")
            .env("AFT_TEST_SUBC_STARTUP_TRACE", "1")
            .env("XDG_CONFIG_HOME", config_home)
            .env("XDG_DATA_HOME", data_home)
            .env_remove("AFT_STORAGE_DIR")
            .env_remove("AFT_DATA_HOME")
            .env_remove("SUBC_MODULE_ID")
            .env_remove("SUBC_LAUNCH_NONCE")
            // A command with a secret in its environment shows no output preview
            // after a restart, and some build servers set these for every job.
            .env_remove("AWS_ACCESS_KEY_ID")
            .env_remove("AWS_SECRET_ACCESS_KEY")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(stderr);
        if let Some(delay_ms) = database_open_delay_ms {
            command.env("AFT_TEST_DATABASE_OPEN_DELAY_MS", delay_ms.to_string());
        }
        if active_ort {
            command.env("AFT_TEST_HOLD_ORT_SECTION", "1");
        }
        if busy_index {
            command.env("AFT_CACHE_DIR", data_home);
            command.env("AFT_TEST_LOG_WRITER_DELAY_MS", writer_delay);
        }
        if let Some(path) = phase_events_path {
            command.env("AFT_TEST_EXIT_PHASE_EVENTS", path);
        }
        if let Some(hold) = flush_hold {
            // A writer this slow cannot acknowledge a flush inside the exit
            // budget, wherever in its batch delay the request lands.
            command.env("AFT_TEST_LOG_FLUSH_HOLD_MS", hold);
            // Keep the stderr mirror from writing the exit's last lines until
            // the stderr exit fence starts, so the stderr assertions prove the
            // fence delivers them instead of depending on the mirror thread
            // being scheduled before the process exits.
            command.env("AFT_TEST_STDERR_EXIT_HOLD", "1");
        }
        if let Some(bin_dir) = bin_dir {
            // The test supplies its language servers through `bin_dir`. An
            // `AFT_LSP_<KIND>_BINARY` override inherited from the runner's
            // environment (set, for example, to run the real rust-analyzer
            // suites) would take precedence over PATH, start the real server
            // instead of the fake one, and leave the fake servers' pid files
            // unwritten.
            for (key, _) in std::env::vars_os() {
                let key = key.to_string_lossy();
                if key.starts_with("AFT_LSP_") && key.ends_with("_BINARY") {
                    command.env_remove(key.as_ref());
                }
            }
            command.env(
                "PATH",
                format!(
                    "{}:{}",
                    bin_dir.display(),
                    std::env::var("PATH").unwrap_or_default()
                ),
            );
        }
        command.envs(extra_env.iter().copied());
        #[cfg(all(target_os = "linux", feature = "test-hooks"))]
        crate::test_helpers::subc_pin::prepare(&command).expect("prepare module fixture pin");
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        Self {
            child: command.spawn().expect("spawn aft --subc module"),
        }
    }

    fn pid_i32(&self) -> i32 {
        i32::try_from(self.child.id()).expect("module pid fits i32")
    }

    fn terminate_process_group(&mut self, signal: i32) -> ExitStatus {
        let rc = unsafe { libc::killpg(self.pid_i32(), signal) };
        assert_eq!(
            rc,
            0,
            "failed to signal module process group: {}",
            std::io::Error::last_os_error()
        );
        self.wait_for_exit("module process-group termination")
    }

    pub(super) fn wait_for_exit(&mut self, label: &str) -> ExitStatus {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => return status,
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(25))
                }
                Ok(None) => {
                    let _ = unsafe { libc::killpg(self.pid_i32(), libc::SIGKILL) };
                    let _ = self.child.wait();
                    panic!("timed out waiting for {label}");
                }
                Err(error) => panic!("wait for {label}: {error}"),
            }
        }
    }
}

impl Drop for ModuleProcess {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = unsafe { libc::killpg(self.pid_i32(), libc::SIGKILL) };
            let _ = self.child.wait();
        }
    }
}

async fn accept_module_with_diagnostics(
    listener: &ModuleListener,
    child: &mut Child,
    stderr_path: &Path,
) -> TcpStream {
    use futures_util::FutureExt;

    match std::panic::AssertUnwindSafe(accept_module(listener))
        .catch_unwind()
        .await
    {
        Ok(stream) => stream,
        Err(panic) => {
            // Preserve the original timeout or assertion while exposing whether
            // the child exited early or is still inside a startup phase.
            eprintln!("{}", module_startup_diagnostics(child, stderr_path));
            std::panic::resume_unwind(panic);
        }
    }
}

fn module_startup_diagnostics(child: &mut Child, stderr_path: &Path) -> String {
    let mut diagnostics = format!(
        "aft --subc startup failure: pid={} status={:?}\nstderr ({}):\n{}",
        child.id(),
        child.try_wait(),
        stderr_path.display(),
        match std::fs::read_to_string(stderr_path) {
            Ok(stderr) => log_tail(&stderr),
            Err(error) => format!("cannot read child stderr: {error}"),
        }
    );
    if cfg!(target_os = "linux") {
        for name in ["status", "wchan"] {
            let path = format!("/proc/{}/{name}", child.id());
            match std::fs::read_to_string(&path) {
                Ok(state) => diagnostics.push_str(&format!("\n{path}:\n{state}")),
                Err(error) => diagnostics.push_str(&format!("\n{path}: {error}")),
            }
        }
    }
    diagnostics
}

#[test]
fn subc_startup_failure_diagnostics_include_exit_status_and_stderr() {
    let logs = tempfile::tempdir().unwrap();
    let stderr_path = logs.path().join("child.stderr");
    let mut child = Command::new("sh")
        .args(["-c", "echo startup-diagnostic-marker >&2; exit 7"])
        .stderr(std::fs::File::create(&stderr_path).unwrap())
        .spawn()
        .unwrap();
    assert_eq!(child.wait().unwrap().code(), Some(7));
    let diagnostics = module_startup_diagnostics(&mut child, &stderr_path);
    assert!(diagnostics.contains("status=Ok(Some("), "{diagnostics}");
    assert!(
        diagnostics.contains("startup-diagnostic-marker"),
        "{diagnostics}"
    );
}

pub(super) async fn accept_module(listener: &ModuleListener) -> TcpStream {
    let (mut stream, hello) = accept_module_hello(listener).await;
    crate::test_helpers::service_peer::finish_startup(&mut stream, &hello, &[]).await;
    stream
}

async fn accept_module_hello(listener: &ModuleListener) -> (TcpStream, Frame) {
    // A daemon whose startup copies its own debug image into a private pin
    // can take 10-14 s on a CI runner without fast file cloning, before it
    // connects, and two daemons copying at once on a slow runner have taken
    // over 30 s. This is a wait for a connection that will arrive, so it gets
    // a generous positive budget.
    let (mut stream, hello) = tokio::time::timeout(Duration::from_secs(120), async {
        listener.modules.lock().await.recv().await
    })
    .await
    .expect("timed out accepting module connection")
    .expect("accept module connection");
    assert_eq!(hello.header.ty, FrameType::Hello);
    let _hello_body: ModuleHelloBody = serde_json::from_slice(&hello.body).expect("hello body");
    send_frame(
        &mut stream,
        Frame::build(
            FrameType::HelloAck,
            control_flags(),
            0,
            0,
            hello.header.corr,
            serde_json::to_vec(&aft_subc::testing::supported_service_ack())
                .expect("hello ack body"),
        )
        .expect("hello ack frame"),
    )
    .await;
    (stream, hello)
}

pub(super) trait FixtureIo: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin {
    fn service_socket(
        &mut self,
    ) -> Option<&mut dyn crate::test_helpers::service_peer::ServiceSocket>;
}
impl<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + 'static> FixtureIo for T {
    fn service_socket(
        &mut self,
    ) -> Option<&mut dyn crate::test_helpers::service_peer::ServiceSocket> {
        let socket = self as &mut dyn std::any::Any;
        #[cfg(unix)]
        if socket.is::<tokio::net::UnixStream>() {
            return socket
                .downcast_mut::<tokio::net::UnixStream>()
                .map(|stream| stream as _);
        }
        socket.downcast_mut::<TcpStream>().map(|stream| stream as _)
    }
}

pub(super) async fn bind_route(stream: &mut impl FixtureIo, root: &Path) {
    bind_route_as(stream, root, ROUTE_CHANNEL, "opencode").await;
}

async fn bind_route_as(stream: &mut impl FixtureIo, root: &Path, channel: u16, harness: &str) {
    bind_route_as_at_epoch(stream, root, channel, harness, 1).await;
}

pub(super) async fn bind_route_at_epoch(stream: &mut TcpStream, root: &Path, epoch: u32) {
    send_route_bind(stream, root, ROUTE_CHANNEL, "opencode", epoch).await;
}

async fn bind_route_as_at_epoch(
    stream: &mut impl FixtureIo,
    root: &Path,
    channel: u16,
    harness: &str,
    epoch: u32,
) {
    let project_cfg = root.join(".cortexkit").join("aft.jsonc");
    std::fs::create_dir_all(project_cfg.parent().expect("project config parent"))
        .expect("create project config dir");
    std::fs::write(
        &project_cfg,
        serde_json::to_string(&json!({
            "indexes": { "trigram": false, "semantic": false, "callgraph": false },
        }))
        .expect("serialize project config"),
    )
    .expect("write project config");
    send_route_bind(stream, root, channel, harness, epoch).await;
}

/// Bind a route to `root` with whatever settings its config files hold.
pub(super) async fn send_route_bind(
    stream: &mut impl FixtureIo,
    root: &Path,
    channel: u16,
    harness: &str,
    epoch: u32,
) {
    send_route_bind_with_scope(stream, root, channel, harness, epoch, None).await;
}

pub(super) async fn send_head_route_bind(stream: &mut impl FixtureIo, root: &Path) {
    let scope = subc_protocol::scope::ScopeStamp::new(
        Principal::Reserved {
            module_id: "llm-runner".into(),
        },
        SESSION_ID,
        1,
        subc_protocol::scope::ScopeKind::Head,
    )
    .with_owner_authorized(true);
    send_route_bind_with_scope(stream, root, ROUTE_CHANNEL, "opencode", 1, Some(scope)).await;
}

async fn send_route_bind_with_scope(
    stream: &mut impl FixtureIo,
    root: &Path,
    channel: u16,
    harness: &str,
    epoch: u32,
    scope: Option<subc_protocol::scope::ScopeStamp>,
) {
    let request = {
        let mut bind = serde_json::to_value(ModuleControlRequest::RouteBind {
            route_channel: channel,
            epoch,
            target: RouteTarget::ToolProvider {
                module_id: "aft".to_string(),
            },
            identity: BindIdentity::new(harness.to_string(), SESSION_ID.to_string()),
            principal: Some(if harness == "opencode" {
                Principal::Reserved {
                    // The restart tests inspect structured task and undo results.
                    module_id: "llm-runner".into(),
                }
            } else {
                Principal::Direct
            }),
            consumer_capabilities: None,
            admission_facts: Default::default(),
            scope,
            role_versions: None,
            call_mode: None,
        })
        .unwrap();
        aft::subc::stamp_bind_workdir_for_test(&mut bind, root);
        if root.join(".cortexkit/aft.jsonc").is_file()
            && stream
                .service_socket()
                .is_some_and(|socket| crate::test_helpers::service_peer::is_registered(socket))
        {
            aft::subc::stamp_bind_project_for_test(&mut bind);
        }

        bind
    };
    send_frame(
        stream,
        Frame::build(
            FrameType::Request,
            control_flags(),
            0,
            0,
            10,
            serde_json::to_vec(&request).expect("route bind body"),
        )
        .expect("route bind frame"),
    )
    .await;

    let ack = read_frame_timeout(stream, "RouteBindAck").await;
    assert_eq!(ack.header.ty, FrameType::Response);
    assert_eq!(ack.header.channel, 0);
    assert_eq!(ack.header.corr, 10);
    let body: ModuleControlResponse = serde_json::from_slice(&ack.body).expect("ack body");
    assert_eq!(body, ModuleControlResponse::RouteBindAck {});
}

pub(super) async fn send_tool_call(
    stream: &mut impl FixtureIo,
    channel: u16,
    corr: u64,
    name: &str,
    arguments: Value,
) {
    let body = json!({ "name": name, "preset":"head", "arguments": arguments });
    send_frame(
        stream,
        Frame::build(
            FrameType::Request,
            Flags::new(false, Priority::Interactive, false),
            channel,
            1,
            corr,
            serde_json::to_vec(&body).expect("tool call body"),
        )
        .expect("tool call frame"),
    )
    .await;
}

async fn bash_status(stream: &mut impl FixtureIo, corr: u64, task_id: &str) -> Value {
    send_tool_call(
        stream,
        ROUTE_CHANNEL,
        corr,
        "bash_status",
        json!({ "params": { "task_id": task_id } }),
    )
    .await;
    let frame = read_tool_response(stream, corr, "bash_status response").await;
    assert!(
        !tool_result_is_error(&frame),
        "bash_status failed: {}",
        frame_body(&frame)
    );
    tool_response_json(&frame)
}

pub(super) async fn wait_for_status(
    stream: &mut impl FixtureIo,
    start_corr: u64,
    task_id: &str,
    expected: &str,
) -> Value {
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut corr = start_corr;
    loop {
        let status = bash_status(stream, corr, task_id).await;
        if status["status"] == expected {
            return status;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {expected}: {status}"
        );
        corr += 1;
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

pub(super) async fn send_connection_goodbye(stream: &mut impl FixtureIo) {
    send_frame(
        stream,
        Frame::build(FrameType::Goodbye, control_flags(), 0, 0, 99, Vec::new())
            .expect("goodbye frame"),
    )
    .await;
}

/// Sends the daemon's one-way `module.draining` notice (a channel-0 Push), the
/// first step of a supervisor restart or a daemon shutdown.
async fn send_module_draining(stream: &mut TcpStream) {
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("wall clock after epoch")
        .as_millis() as u64;
    let body = json!({
        "op": "module.draining",
        "reason": "restart",
        "deadline_ms": now_ms + 30_000,
    });
    send_frame(
        stream,
        Frame::build(
            FrameType::Push,
            control_flags(),
            0,
            0,
            0,
            serde_json::to_vec(&body).expect("module.draining body"),
        )
        .expect("module.draining frame"),
    )
    .await;
}

pub(super) async fn send_frame(stream: &mut impl FixtureIo, frame: Frame) {
    if let Some(socket) = stream.service_socket() {
        crate::test_helpers::service_peer::observe_bind(socket, &frame);
    }
    write_frame(stream, &frame).await.expect("write frame");
}

async fn read_fixture_frame(
    stream: &mut impl FixtureIo,
) -> Result<Option<Frame>, subc_transport::FrameIoError> {
    if let Some(socket) = stream.service_socket() {
        crate::test_helpers::service_peer::read_service_frame(socket).await
    } else {
        read_frame(stream).await
    }
}

pub(super) async fn read_any_frame_timeout(stream: &mut impl FixtureIo, label: &str) -> Frame {
    tokio::time::timeout(Duration::from_secs(30), read_fixture_frame(stream))
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {label}"))
        .expect("read frame")
        .unwrap_or_else(|| panic!("EOF waiting for {label}"))
}

async fn read_frame_timeout(stream: &mut impl FixtureIo, label: &str) -> Frame {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let now = Instant::now();
        assert!(now < deadline, "timed out waiting for {label}");
        let remaining = deadline.saturating_duration_since(now);
        let frame = tokio::time::timeout(remaining, read_fixture_frame(stream))
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for {label}"))
            .expect("read frame")
            .unwrap_or_else(|| panic!("EOF waiting for {label}"));
        if frame.header.ty != FrameType::Push {
            return frame;
        }
    }
}

pub(super) async fn read_tool_response(
    stream: &mut impl FixtureIo,
    corr: u64,
    label: &str,
) -> Frame {
    let frame = read_frame_timeout(stream, label).await;
    assert_eq!(
        frame.header.ty,
        FrameType::Response,
        "{label} frame type: {}",
        frame_body(&frame)
    );
    assert_eq!(frame.header.channel, ROUTE_CHANNEL, "{label} channel");
    assert_eq!(frame.header.corr, corr, "{label} corr");
    frame
}

pub(super) fn tool_response_json(frame: &Frame) -> Value {
    let body: Value = serde_json::from_slice(&frame.body).expect("tool result body");
    let structured = &body["structuredContent"];
    assert!(
        structured.is_object(),
        "tool response missing structuredContent envelope: {body}"
    );
    structured.clone()
}

pub(super) fn tool_result_is_error(frame: &Frame) -> bool {
    let body: Value = serde_json::from_slice(&frame.body).expect("tool result body");
    body["isError"].as_bool().unwrap_or(false)
}

pub(super) fn frame_body(frame: &Frame) -> String {
    String::from_utf8_lossy(&frame.body).into_owned()
}

pub(super) fn extract_task_id(frame: &Frame) -> String {
    let structured = tool_response_json(frame);
    if let Some(task_id) = structured.get("task_id").and_then(Value::as_str) {
        return task_id.to_string();
    }

    let body: Value = serde_json::from_slice(&frame.body).expect("tool result body");
    let text = body["content"][0]["text"]
        .as_str()
        .expect("tool result text");
    let start = text
        .find("bash-")
        .unwrap_or_else(|| panic!("no bash task id in {text:?}"));
    let tail = &text[start..];
    let end = tail
        .find(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '-'))
        .unwrap_or(tail.len());
    tail[..end].to_string()
}

fn sentinel_command(ready: &Path, stop: &Path) -> String {
    format!(
        "printf 'sentinel-started\\n'; touch {ready}; polls=0; while [ ! -f {stop} ] && [ \"$polls\" -lt 6000 ]; do sleep 0.05; polls=$((polls + 1)); done; if [ -f {stop} ]; then printf 'sentinel-stopped\\n'; else printf 'gate-timeout\\n'; fi",
        ready = shell_quote(ready),
        stop = shell_quote(stop),
    )
}

fn shell_quote(path: &Path) -> String {
    let value = path.to_string_lossy();
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn wait_for_path(path: &Path, label: &str) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !path.exists() {
        assert!(Instant::now() < deadline, "timed out waiting for {label}");
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn assert_process_alive(pid: u32, label: &str) {
    let pid = i32::try_from(pid).expect("pid fits i32");
    let alive = unsafe { libc::kill(pid, 0) == 0 }
        || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM);
    assert!(alive, "{label} should still be alive (pid {pid})");
}

pub(super) fn control_flags() -> Flags {
    Flags::new(false, Priority::Passive, false)
}

// These binds exercise the wire without a real daemon's scope admission policy:
// AFT must accept caller-owned scope metadata and keep trust tied to the bind principal.
fn scope_project_bind_034(project: &Path) -> Value {
    json!({
        "op": "route.bind", "route_channel": ROUTE_CHANNEL, "epoch": 1,
        "target": {"kind": "tool_provider", "module_id": "aft"},
        "identity": {"harness": "runner", "session": SESSION_ID},
        "principal": {"kind": "direct"},
        "scope": {
            "owner": {"kind": "direct"}, "ref": "caller-owned",
            "scope_epoch": 1, "kind": "head", "owner_authorized": false,
            "workdir": project,
        },
    })
}

fn scope_project_case_034(
    make_bind: impl FnOnce(&Path, &Path) -> Value,
    bind_error: Option<&str>,
    rootless: bool,
) {
    // Each case starts a full AFT process. Serialize these fixtures so the
    // connection deadline measures one startup, not competing module startups.
    static CASES: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _serial = CASES.lock().unwrap_or_else(|error| error.into_inner());
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let project = tempfile::tempdir().unwrap();
        let decoy = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let conn_dir = tempfile::tempdir().unwrap();
        let config_home = tempfile::tempdir().unwrap();
        let data_home = tempfile::tempdir().unwrap();
        write_user_config(config_home.path(), storage.path());
        std::fs::write(project.path().join("marker.txt"), "scope_project_034_marker\n").unwrap();
        std::fs::write(decoy.path().join("marker.txt"), "wrong_legacy_project\n").unwrap();
        let listener = write_connection_file(conn_dir.path()).await;
        let stderr_path = storage.path().join("scope-project-module.stderr");
        let mut module = ModuleProcess::spawn_with_stderr(
            &conn_dir.path().join("subc-connection.json"),
            config_home.path(),
            data_home.path(),
            Some(&stderr_path),
        );
        let mut stream = accept_module_with_diagnostics(&listener, &mut module.child, &stderr_path).await;
        let bind = make_bind(project.path(), decoy.path());
        send_frame(&mut stream, Frame::build(FrameType::Request, control_flags(), 0, 0, 10, serde_json::to_vec(&bind).unwrap()).unwrap()).await;
        let ack = read_frame_timeout(&mut stream, "scope project bind").await;
        assert_eq!((ack.header.channel, ack.header.corr), (0, 10));
        if let Some(code) = bind_error {
            assert_eq!(ack.header.ty, FrameType::Error, "{}", frame_body(&ack));
            let error: Value = serde_json::from_slice(&ack.body).unwrap();
            assert_eq!(error["code"], code);
            match code {
                "invalid_workdir" => {
                    assert_eq!(error["message"].as_str().unwrap().as_bytes(), b"This connection has no project folder, so AFT cannot run project tools on it.");
                    assert_eq!(error["detail"]["cause"], "invalid_workdir");
                    assert_eq!(error["detail"]["source"], "scope_workdir");
                }
                "remote_call_not_admitted" => {
                    assert_eq!(error["message"].as_str().unwrap().as_bytes(), b"This computer's AFT can't take calls from other computers.");
                    assert!(error["detail"].is_null(), "{error}");
                }
                _ => panic!("unexpected scope bind refusal: {error}"),
            }
        } else {
            assert_eq!(ack.header.ty, FrameType::Response, "{}", frame_body(&ack));
            assert_eq!(
                serde_json::from_slice::<ModuleControlResponse>(&ack.body).unwrap(),
                ModuleControlResponse::RouteBindAck {},
            );
            for (corr, body) in [
                (20, json!({"name":"read", "preset":"head", "arguments":{"path":"marker.txt"}})),
                (21, json!({"name":"grep", "preset":"head", "arguments":{"pattern":"scope_project_034_marker", "path":"."}})),
            ] {
                send_frame(&mut stream, Frame::build(FrameType::Request, Flags::new(false, Priority::Interactive, false), ROUTE_CHANNEL, 1, corr, serde_json::to_vec(&body).unwrap()).unwrap()).await;
                let reply = read_frame_timeout(&mut stream, "scope project tool").await;
                assert_eq!(reply.header.corr, corr);
                if rootless {
                    assert_eq!(reply.header.ty, FrameType::Error);
                    let error: Value = serde_json::from_slice(&reply.body).unwrap();
                    assert_eq!(error["code"], "project_required");
                    assert_eq!(error["message"].as_str().unwrap().as_bytes(), b"This connection has no project folder, so AFT cannot run project tools on it.");
                    assert_eq!(error["detail"]["requirement"], "absolute_non_root_project_directory");
                    assert!(error["detail"]["cause"].is_string());
                } else {
                    assert_eq!(reply.header.ty, FrameType::Response, "{}", frame_body(&reply));
                    assert!(!tool_result_is_error(&reply), "{}", frame_body(&reply));
                    assert!(frame_body(&reply).contains("scope_project_034_marker"), "{}", frame_body(&reply));
                    if corr == 21 {
                        assert!(frame_body(&reply).contains("marker.txt"), "{}", frame_body(&reply));
                    }
                    assert!(!frame_body(&reply).contains("wrong_legacy_project"));
                }
            }
            if rootless {
                for (corr, op) in [(22, "tool.catalog"), (23, "role.describe")] {
                    send_frame(&mut stream, Frame::build(FrameType::Request, Flags::new(false, Priority::Interactive, false), ROUTE_CHANNEL, 1, corr, serde_json::to_vec(&json!({"op":op})).unwrap()).unwrap()).await;
                    let reply = read_frame_timeout(&mut stream, "project-free metadata").await;
                    assert_eq!(reply.header.ty, FrameType::Response, "{}", frame_body(&reply));
                    let body: Value = serde_json::from_slice(&reply.body).unwrap();
                    if op == "tool.catalog" { assert!(body["tools"].as_array().is_some_and(|tools| !tools.is_empty()), "{body}"); }
                    else { assert!(body.is_object()); }
                }
            }
        }
        send_connection_goodbye(&mut stream).await;
        assert!(module.wait_for_exit("scope project shutdown").success());
    });
}

#[test]
fn subc_034_project_free_scoped_bind_reads_and_greps_workdir_without_core_approval() {
    scope_project_case_034(|project, _| scope_project_bind_034(project), None, false);
}

#[test]
fn subc_034_project_authorized_scoped_bind_reads_and_greps_workdir() {
    scope_project_case_034(
        |project, _| {
            let mut bind = scope_project_bind_034(project);
            bind["scope"]["owner_authorized"] = json!(true);
            bind
        },
        None,
        false,
    );
}

#[test]
fn subc_034_project_scoped_bind_ignores_legacy_identity_folder() {
    scope_project_case_034(
        |project, decoy| {
            let mut bind = scope_project_bind_034(project);
            bind["identity"]["project_root"] = json!(decoy);
            bind
        },
        None,
        false,
    );
}

#[test]
fn subc_034_project_relative_scope_workdir_is_refused_before_canonicalization() {
    scope_project_case_034(
        |project, _| {
            let mut bind = scope_project_bind_034(project);
            // This relative directory exists in every AFT test process's working
            // directory. Canonicalizing before validation would wrongly accept it.
            bind["scope"]["workdir"] = json!(".");
            bind
        },
        Some("invalid_workdir"),
        false,
    );
}

#[test]
fn subc_034_project_empty_scope_workdir_is_refused() {
    scope_project_case_034(
        |project, _| {
            let mut bind = scope_project_bind_034(project);
            bind["scope"]["workdir"] = json!("");
            bind
        },
        Some("invalid_workdir"),
        false,
    );
}

#[test]
fn subc_034_project_missing_scope_workdir_refuses_project_tools() {
    scope_project_case_034(
        |project, _| {
            let mut bind = scope_project_bind_034(project);
            bind["scope"].as_object_mut().unwrap().remove("workdir");
            bind["identity"]["project_root"] = json!(project);
            bind
        },
        None,
        true,
    );
}

#[test]
fn subc_federated_peer_labels_are_refused_on_tool_provider_binds() {
    for (harness, peer_class) in [
        ("fed-app:person", "app"),
        ("fed-computer:person", "computer"),
    ] {
        for extended in [false, true] {
            scope_project_case_034(
                |project, _| {
                    let principal = json!({"kind":"reserved", "module_id":"callosum"});
                    let mut facts = json!({
                        "peer_class": peer_class,
                        "peer_fingerprint": "a".repeat(32),
                        "pairing_id": "pairing",
                        "peer_name": "Peer",
                        "remote_claim": {"kind":"run", "agent_id":"agent"},
                    });
                    if extended {
                        // Use the wire values from subc-protocol's federated roundtrip test.
                        facts["origin_principal"] =
                            json!({"kind":"reserved", "module_id":"origin-module"});
                        facts["project"] = json!({"project_id":"project", "root_key":{"kind":"remote", "key":"owner/repo"}});
                        facts["peer_box_id"] = json!("0123456789abcdef".repeat(2));
                        facts["remote_claim"]["run_id"] = json!("run-1");
                    }
                    json!({
                        "op": "route.bind", "route_channel": ROUTE_CHANNEL, "epoch": 1,
                        "target": {"kind":"tool_provider", "module_id":"aft"},
                        "identity": {"harness":harness, "session":SESSION_ID},
                        "principal": principal,
                        "scope": {
                            "owner": principal, "ref": "peer", "scope_epoch": 1,
                            "kind": "federated", "owner_authorized": false, "workdir":project,
                            "attributes": {"federated":facts},
                        },
                    })
                },
                Some("remote_call_not_admitted"),
                false,
            );
        }
    }
}

#[test]
fn subc_034_project_unscoped_project_free_route_refuses_files_but_serves_catalog() {
    scope_project_case_034(
        |project, _| {
            let mut bind = scope_project_bind_034(project);
            bind.as_object_mut().unwrap().remove("scope");
            bind
        },
        None,
        true,
    );
}

#[test]
fn subc_034_project_unscoped_legacy_root_is_ignored() {
    scope_project_case_034(
        |project, _| {
            let mut bind = scope_project_bind_034(project);
            bind.as_object_mut().unwrap().remove("scope");
            bind["identity"]["project_root"] = json!(project);
            bind["identity"]["project_id"] = json!("old-identity");
            bind
        },
        None,
        true,
    );
}

#[test]
fn subc_034_project_scoped_slash_refuses_read_and_grep_but_serves_catalog() {
    scope_project_case_034(
        |project, _| {
            let mut bind = scope_project_bind_034(project);
            bind["scope"]["workdir"] = json!("/");
            bind
        },
        None,
        true,
    );
}
