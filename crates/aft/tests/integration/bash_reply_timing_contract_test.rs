#![cfg(unix)]

//! Cross-module contract: how long a `bash` tool call can hold its reply.
//!
//! Broca (the CortexKit agent runner) calls AFT over the subc tool surface and
//! sizes how long it waits for a tool reply from these values:
//!   - `bash` with `wait: true` or `block_to_completion: true`:
//!     (timeout ?? 1,800,000 ms) + 30 s;
//!   - any other tool, including `bash_status`: 120 s.
//!
//! Broca's waiting rule depends on every value pinned here. Changing any of
//! them (the 30-minute default hard timeout, or the guarantee that a held call
//! answers once its timeout kills the command) needs a coordinated change in
//! Broca, or Broca will either give up on a live call or wait on a dead one.
//!
//! The bash tests run the real `aft` binary twice over: once over the
//! stdin/stdout protocol and once as a `--subc` module behind a fake daemon,
//! because the subc path holds the call on its own deferred wait loop.
//!
//! `bash_watch` is not on the subc tool surface, so Broca never waits on it:
//! its sync wait loop lives in the OpenCode and Pi plugins, which read
//! `bash.watch_sync_max_ms` from the engine's resolved config. The last test
//! pins that config value's default and clamp range for those plugins.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use aft::bash_background::persistence::{read_task_at, resolve_task_layout, session_tasks_dir};
use aft::config::{
    DEFAULT_BASH_WATCH_SYNC_MAX_MS, MAX_BASH_WATCH_SYNC_MAX_MS, MIN_BASH_WATCH_SYNC_MAX_MS,
};
use aft::config_resolve::{resolve_config, ConfigTier};
use serde_json::{json, Value};
use subc_protocol::session::{ModuleControlRequest, ModuleControlResponse};
use subc_protocol::{
    BindIdentity, Flags, Frame, FrameType, ModuleHelloBody, Principal, Priority, RouteTarget,
    PROTOCOL_VERSION,
};
use subc_transport::connection_file::{self, ConnectionInfo, Endpoint, SCHEMA_VERSION};
use subc_transport::{authenticate_server, write_frame};
use tokio::net::{TcpListener, TcpStream};

use super::helpers::{user_config, AftProcess};

/// Hard timeout Broca assumes when a `bash` call omits `timeout`.
const CONSUMER_DEFAULT_HARD_TIMEOUT_MS: u64 = 1_800_000;
/// `bash.watch_sync_max_ms` default and ceiling Broca assumes.
const CONSUMER_WATCH_SYNC_DEFAULT_MS: u64 = 120_000;
const CONSUMER_WATCH_SYNC_MAX_MS: u64 = 1_800_000;

/// Short hard timeout for the timing tests.
const TIMEOUT_MS: u64 = 1_500;
/// How late after `TIMEOUT_MS` a held call may answer here. The engine needs
/// one watchdog tick (500 ms) to notice the expiry, a SIGTERM to the process
/// group, and one pending-response poll (100 ms); a normal run answers about
/// 0.6 s late. Eight seconds tolerates a heavily loaded CI host while staying
/// well inside Broca's 30 s margin.
const REPLY_MARGIN: Duration = Duration::from_millis(8_000);
/// Backstop so a call that never answers fails the test instead of hanging it.
const HANG_CATCH: Duration = Duration::from_secs(30);

const SESSION_ID: &str = "bash-reply-timing-contract";
const ROUTE_CHANNEL: u16 = 1;

#[test]
fn standalone_foreground_bash_exit_wakes_without_pending_ticks() {
    let dir = tempfile::tempdir().unwrap();
    let mut aft = AftProcess::spawn_with_env(&[
        (
            "AFT_TEST_PENDING_POLL_INTERVAL_MS",
            std::ffi::OsStr::new("30000"),
        ),
        (
            "AFT_TEST_BASH_WATCHDOG_INTERVAL_MS",
            std::ffi::OsStr::new("30000"),
        ),
    ]);
    configure(&mut aft, dir.path(), &dir.path().join("storage"));
    for (id, command) in [
        ("standalone-exit-true", "true"),
        (
            "standalone-exit-delayed",
            "sleep 0.2; printf final-output; true",
        ),
    ] {
        let response = aft.send_with_timeout(
            &bash_request(
                id,
                json!({"command": command, "foreground_orchestrate": true, "wait": true}),
            ),
            Duration::from_secs(10),
        );
        assert_eq!(response["status"], "completed", "{response:?}");
        assert_eq!(response["exit_code"], 0, "{response:?}");
        if command.contains("printf") {
            assert!(response["output"]
                .as_str()
                .unwrap()
                .contains("final-output"));
        }
    }
    assert!(aft.shutdown().success());
}

#[test]
fn foreground_bash_exit_wakes_without_observation_ticks() {
    // Stretch both observation timers beyond the reply deadline. The delayed
    // command cannot finish in the spawn's immediate status check, so only its
    // kernel exit event can make this foreground call answer in time.
    run_subc_with_env(
        &[
            ("AFT_TEST_BASH_EXIT_POLL_MS", "30000"),
            ("AFT_TEST_BASH_WATCHDOG_INTERVAL_MS", "30000"),
        ],
        |mut h| async move {
            for (corr, command, code) in [
                (1900, "true", 0),
                (1901, "sleep 0.2; printf final-output; true", 0),
                (1902, "sleep 0.2; printf final-output; exit 7", 7),
            ] {
                send_tool_call(
                    &mut h.stream,
                    corr,
                    "bash",
                    json!({"command": command, "wait": true}),
                )
                .await;
                let reply = read_tool_response(&mut h.stream, corr, Duration::from_secs(10)).await;
                let result = tool_response_json(&reply);
                assert_eq!(
                    result["status"],
                    if code == 0 { "completed" } else { "failed" },
                    "{}",
                    frame_body(&reply)
                );
                assert_eq!(result["exit_code"], code, "{}", frame_body(&reply));
                if command.contains("printf") {
                    assert!(
                        tool_response_text(&reply).contains("final-output"),
                        "{}",
                        frame_body(&reply)
                    );
                }
            }
            h
        },
    );
}

#[test]
fn foreground_bash_early_exit_wake_survives_pending_reap() {
    // Darwin can publish a child's exit event before the child can be reaped.
    // The hook supplies that event at once while the child is still held, so a
    // waiter that reads status straight after the event finds it running.
    let probe = tempfile::tempdir().unwrap();
    let probe_dir = probe.path();
    run_subc_with_env(
        &[
            ("AFT_TEST_BASH_EXIT_POLL_MS", "60000"),
            ("AFT_TEST_BASH_WATCHDOG_INTERVAL_MS", "60000"),
            ("AFT_TEST_BASH_EARLY_EXIT_DIR", probe_dir.to_str().unwrap()),
            ("AFT_TEST_BASH_REAP_CONFIRM_BOUND_MS", "30000"),
        ],
        |mut h| async move {
            let release = h.project.path().join("release-child");
            let finished = h.project.path().join("command-finished");
            let command = format!(
                "for ((i = 0; i < 1500; i++)); do test -f {release} && break; sleep 0.02; done; \
                 test -f {release} || exit 99; printf final-output; : > {finished}; exit 7",
                release = shell_quote(&release),
                finished = shell_quote(&finished),
            );
            let corr = 1903;
            send_tool_call(
                &mut h.stream,
                corr,
                "bash",
                json!({"command": command, "wait": true}),
            )
            .await;

            assert!(
                wait_for_probe_file(&probe_dir.join("notified"), Duration::from_secs(10)).await,
                "the observer did not report synthetic exit readiness"
            );
            // Hold the child until the wake path has looked at it after the
            // early event: either the observer's reapability check found it
            // not reapable yet (`reap-pending`), or, with that check missing,
            // the waiter's status read found it still running
            // (`not-reapable`). Releasing any earlier lets a slow waiter read
            // the finished child and pass without the reapability check.
            // Production stops waiting for reapability 1 s after the event;
            // this test raises that to 30 s so a loaded runner's slow release
            // and exit still land inside it.
            let reap_pending = probe_dir.join("reap-pending");
            let read_running = probe_dir.join("not-reapable");
            let held_seen = tokio::time::timeout(Duration::from_secs(30), async {
                loop {
                    if reap_pending.is_file() {
                        return "reapability check";
                    }
                    if read_running.is_file() {
                        return "post-wake status read";
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await;
            std::fs::write(&release, b"").unwrap();
            let held_seen = held_seen.expect(
                "within 30 s of the early exit event, neither the observer's reapability \
                 check nor the waiter's status read reported the held child",
            );
            eprintln!("early exit wake injected; held child seen by the {held_seen}");
            assert!(
                wait_for_probe_file(&finished, Duration::from_secs(10)).await,
                "the command did not reach exit after release"
            );
            eprintln!("command reached exit; waiting for its reply with both ticks delayed");
            let reply = read_tool_response(&mut h.stream, corr, Duration::from_secs(10)).await;
            let result = tool_response_json(&reply);
            assert_eq!(result["status"], "failed", "{}", frame_body(&reply));
            assert_eq!(result["exit_code"], 7, "{}", frame_body(&reply));
            assert!(tool_response_text(&reply).contains("final-output"));
            h
        },
    );
}

#[test]
fn foreground_bash_exit_wake_survives_refused_observer_arm() {
    // On Darwin, arming fails with ESRCH once the child has started exiting,
    // yet waitpid keeps reporting it running until it becomes a zombie. The
    // single status read after arming can then see a running child, and no
    // exit event will follow. The hook refuses the arm while the child is
    // held, so that read deterministically sees it running.
    let probe = tempfile::tempdir().unwrap();
    let probe_dir = probe.path();
    run_subc_with_env(
        &[
            ("AFT_TEST_BASH_EXIT_POLL_MS", "60000"),
            ("AFT_TEST_BASH_WATCHDOG_INTERVAL_MS", "60000"),
            (
                "AFT_TEST_BASH_EXIT_ARM_REFUSED_DIR",
                probe_dir.to_str().unwrap(),
            ),
            ("AFT_TEST_BASH_REAP_CONFIRM_BOUND_MS", "30000"),
        ],
        |mut h| async move {
            let release = h.project.path().join("release-child");
            let finished = h.project.path().join("command-finished");
            let command = format!(
                "for ((i = 0; i < 300; i++)); do test -f {release} && break; sleep 0.1; done; \
                 test -f {release} || exit 99; printf final-output; : > {finished}; exit 7",
                release = shell_quote(&release),
                finished = shell_quote(&finished),
            );
            let corr = 1904;
            send_tool_call(
                &mut h.stream,
                corr,
                "bash",
                json!({"command": command, "wait": true}),
            )
            .await;

            // Release the child only after the waiter's first status read
            // after the refused arm has found it running: releasing earlier
            // lets a slow read see the exit and pass without any wake. The
            // child is released after 10 s regardless so it cannot hang the
            // test, which then fails on the missing marker. The observer then
            // waits for the child to become reapable, for up to 30 s here (1 s
            // in production) so a loaded runner's slow exit still lands inside.
            assert!(
                wait_for_probe_file(&probe_dir.join("arm-refused"), Duration::from_secs(10)).await,
                "the observer arm was never attempted"
            );
            let read_running = wait_for_probe_file(
                &probe_dir.join("running-after-refused-arm"),
                Duration::from_secs(10),
            )
            .await;
            std::fs::write(&release, b"").unwrap();
            assert!(
                read_running,
                "no status read after the refused arm reported the child running"
            );
            assert!(
                wait_for_probe_file(&finished, Duration::from_secs(10)).await,
                "the command did not reach exit after release"
            );
            eprintln!("command reached exit; waiting for its reply with both ticks delayed");
            let reply = read_tool_response(&mut h.stream, corr, Duration::from_secs(10)).await;
            let result = tool_response_json(&reply);
            assert_eq!(result["status"], "failed", "{}", frame_body(&reply));
            assert_eq!(result["exit_code"], 7, "{}", frame_body(&reply));
            assert!(tool_response_text(&reply).contains("final-output"));
            h
        },
    );
}

async fn wait_for_probe_file(path: &Path, limit: Duration) -> bool {
    tokio::time::timeout(limit, async {
        while !path.is_file() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .is_ok()
}

// ---------------------------------------------------------------------------
// (a) Omitted timeout resolves to 30 minutes in the engine.
// ---------------------------------------------------------------------------

#[test]
fn omitted_bash_timeout_resolves_to_thirty_minute_hard_cap() {
    let dir = tempfile::tempdir().unwrap();
    let storage = dir.path().join("storage");
    let mut aft = AftProcess::spawn();
    configure(&mut aft, dir.path(), &storage);

    let response = aft.send(&bash_request(
        "omitted-timeout",
        json!({
            "command": "true",
            "foreground_orchestrate": true,
            "background": true,
        }),
    ));
    assert_eq!(response["success"], true, "response: {response:?}");
    let task_id = response["task_id"].as_str().expect("task_id").to_string();

    // The watchdog kills a task once it has run for `metadata.timeout_ms`, so
    // the persisted value is exactly the hard cap the engine enforces.
    assert_eq!(
        persisted_timeout_ms(&storage, &task_id),
        Some(CONSUMER_DEFAULT_HARD_TIMEOUT_MS),
        "engine default hard timeout changed; Broca's wait rule assumes 1,800,000 ms"
    );
    assert!(aft.shutdown().success());
}

#[test]
fn subc_omitted_bash_timeout_resolves_to_thirty_minute_hard_cap() {
    run_subc(|mut harness| async move {
        send_tool_call(
            &mut harness.stream,
            20,
            "bash",
            json!({ "command": "true", "background": true, "compressed": false }),
        )
        .await;
        let launch = read_tool_response(&mut harness.stream, 20, HANG_CATCH).await;
        assert!(
            !tool_result_is_error(&launch),
            "launch: {}",
            frame_body(&launch)
        );
        let task_id = extract_task_id(&launch);
        assert_eq!(
            persisted_timeout_ms(&harness.runner_task_storage(), &task_id),
            Some(CONSUMER_DEFAULT_HARD_TIMEOUT_MS),
            "subc translation or engine default changed the omitted-timeout hard cap"
        );
        harness
    });
}

// ---------------------------------------------------------------------------
// (b)+(c) A held call answers terminal once its timeout kills the command.
// ---------------------------------------------------------------------------

#[test]
fn wait_true_answers_timed_out_within_timeout_plus_margin() {
    assert_standalone_held_call_times_out("wait");
}

#[test]
fn block_to_completion_answers_timed_out_within_timeout_plus_margin() {
    assert_standalone_held_call_times_out("block_to_completion");
}

#[test]
fn subc_wait_true_answers_timed_out_within_timeout_plus_margin() {
    assert_subc_held_call_times_out("wait");
}

#[test]
fn subc_block_to_completion_answers_timed_out_within_timeout_plus_margin() {
    assert_subc_held_call_times_out("block_to_completion");
}

#[cfg(target_os = "macos")]
const TIMEOUT_CLEANUP_LINE: &str = "The command timed out. AFT could not confirm that all child processes stopped; some may still be running.";

#[cfg(target_os = "macos")]
const MACOS_ANCESTRY_TIMEOUT_MS: u64 = 10_000;
// The detached parent exits on a handshake rather than waiting out its timeout.
// Leave extra time for the fixture to register on a cold runner.
#[cfg(target_os = "macos")]
const MACOS_DETACH_TIMEOUT_MS: u64 = 25_000;
#[cfg(target_os = "macos")]
const MACOS_DETACH_READY_LIMIT: Duration = Duration::from_secs(20);

#[cfg(target_os = "macos")]
#[test]
fn macos_bash_timeout_stops_a_child_in_its_own_group() {
    assert_macos_timeout_ancestry(None, &[], false, false);
}

#[cfg(target_os = "macos")]
#[test]
fn macos_bash_timeout_reports_a_failed_walk_without_signaling_escaped_children() {
    assert_macos_timeout_ancestry(Some("root"), &["first", "second"], true, false);
}

#[cfg(target_os = "macos")]
#[test]
fn macos_bash_timeout_with_partial_ancestry_stops_only_the_proven_child() {
    assert_macos_timeout_ancestry(Some("second"), &["second"], true, false);
}

#[cfg(target_os = "macos")]
#[test]
fn macos_bash_timeout_does_not_stop_detached_children_of_a_completed_command() {
    assert_macos_timeout_ancestry(None, &["first", "second"], false, true);
}

#[cfg(target_os = "macos")]
#[test]
fn macos_bash_kill_with_partial_ancestry_stops_only_the_proven_child() {
    assert_macos_launched_stop(MacosStop::Kill, false);
}

#[cfg(target_os = "macos")]
#[test]
fn macos_pty_kill_with_partial_ancestry_stops_only_the_proven_child() {
    assert_macos_launched_stop(MacosStop::Kill, true);
}

#[cfg(target_os = "macos")]
#[test]
fn macos_pty_timeout_with_partial_ancestry_stops_only_the_proven_child() {
    assert_macos_launched_stop(MacosStop::Timeout, true);
}

#[cfg(target_os = "macos")]
#[derive(Clone, Copy, PartialEq)]
enum MacosStop {
    Kill,
    Timeout,
}

/// Stops a background or terminal command whose two children each left its
/// group. AFT can verify only the first: it must end that one, leave the second
/// alone, and say in the reply and in the status that it could not check all.
#[cfg(target_os = "macos")]
fn assert_macos_launched_stop(stop: MacosStop, pty: bool) {
    let dir = tempfile::tempdir().unwrap();
    let storage = dir.path().join("storage");
    let fixture = dir.path().join("fixture");
    std::fs::create_dir(&fixture).unwrap();
    let script = dir.path().join("escape.py");
    std::fs::write(&script, include_str!("fixtures/macos_timeout_children.py")).unwrap();
    let unreadable = fixture.join("second.pid");
    let mut aft = AftProcess::spawn_with_env(&[(
        "AFT_TEST_MACOS_TIMEOUT_ANCESTRY_UNREADABLE",
        unreadable.as_os_str(),
    )]);
    configure(&mut aft, dir.path(), &storage);
    let limit = match stop {
        MacosStop::Kill => HANG_CATCH.as_millis() as u64 * 2,
        MacosStop::Timeout => MACOS_ANCESTRY_TIMEOUT_MS,
    };
    let launched = aft.send_with_timeout(
        &bash_request(
            "macos-launched-stop",
            json!({
                "command": format!(
                    "exec {} -I {} {} wait",
                    shell_quote(&macos_fixture_python()),
                    shell_quote(&script),
                    shell_quote(&fixture),
                ),
                "foreground_orchestrate": true,
                "background": true,
                "pty": pty,
                "timeout": limit,
                "compressed": false,
            }),
        ),
        HANG_CATCH,
    );
    let task_id = launched["task_id"]
        .as_str()
        .unwrap_or_else(|| panic!("no task: {launched:?}"))
        .to_string();
    let ready = fixture.join("ready");
    assert!(
        wait_for_macos_fixture(MACOS_DETACH_READY_LIMIT, || ready.is_file()),
        "the children did not register: {:?}",
        macos_fixture_files(&fixture)
    );
    let [first, second] = macos_fixture_children(&fixture);

    let line = match stop {
        MacosStop::Kill => TIMEOUT_CLEANUP_LINE
            .strip_prefix("The command timed out. ")
            .unwrap(),
        MacosStop::Timeout => TIMEOUT_CLEANUP_LINE,
    };
    if stop == MacosStop::Kill {
        let killed = aft.send(
            &json!({
                "id": "macos-launched-kill",
                "method": "bash_kill",
                "session_id": SESSION_ID,
                "params": { "task_id": task_id },
            })
            .to_string(),
        );
        assert_eq!(killed["status"], "killed", "{killed:?}");
        assert_eq!(killed["kill_state_warning"], line, "{killed:?}");
    }
    let status = standalone_status_until_terminal(&mut aft, &task_id);
    let expected = match stop {
        MacosStop::Kill => "killed",
        MacosStop::Timeout => "timed_out",
    };
    assert_eq!(status["status"], expected, "{status:?}");
    assert_eq!(status["timeout_cleanup_warning"], line, "{status:?}");
    assert!(
        wait_for_macos_fixture(Duration::from_secs(2), || macos_fixture_child_stopped(
            &first
        )),
        "the proven child survived: {status:?}"
    );
    assert!(
        !macos_fixture_child_stopped(&second),
        "AFT ended a process it could not prove: {status:?}"
    );
    // The second child exits by itself once it has answered.
    std::fs::write(fixture.join("after-reply"), b"").unwrap();
    assert!(
        wait_for_macos_fixture(REPLY_MARGIN, || fixture.join("second.alive").is_file()),
        "the unproven child did not answer: {:?}",
        macos_fixture_files(&fixture)
    );
    assert!(aft.shutdown().success());
}

/// The fixture's two registered children, each checked to run outside the
/// command's group.
#[cfg(target_os = "macos")]
fn macos_fixture_children(fixture: &Path) -> [aft_base::process::ProcessIdentity; 2] {
    let parent_pgid = std::fs::read_to_string(fixture.join("parent.pgid")).unwrap();
    ["first", "second"].map(|label| {
        let pid = std::fs::read_to_string(fixture.join(format!("{label}.pid"))).unwrap();
        let pgid = std::fs::read_to_string(fixture.join(format!("{label}.pgid"))).unwrap();
        assert_eq!(pid, pgid, "{label} did not create its own group");
        assert_ne!(
            pgid, parent_pgid,
            "{label} did not escape the original group"
        );
        let identity = aft_base::process::ProcessIdentity::of(pid.parse().unwrap())
            .expect("ready child has a birth identity");
        assert!(
            !macos_fixture_child_stopped(&identity),
            "{label} exited before readiness was checked"
        );
        identity
    })
}

#[cfg(target_os = "macos")]
fn assert_macos_timeout_ancestry(
    unreadable: Option<&str>,
    survivors: &[&str],
    warn: bool,
    exit_before_timeout: bool,
) {
    let dir = tempfile::tempdir().unwrap();
    let storage = dir.path().join("storage");
    let fixture = dir.path().join("fixture");
    std::fs::create_dir(&fixture).unwrap();
    let script = dir.path().join("escape.py");
    std::fs::write(&script, include_str!("fixtures/macos_timeout_children.py")).unwrap();
    let python = macos_fixture_python();
    let unreadable = unreadable.map(|label| fixture.join(format!("{label}.pid")));
    let mut aft = match unreadable {
        Some(path) => AftProcess::spawn_with_env(&[(
            "AFT_TEST_MACOS_TIMEOUT_ANCESTRY_UNREADABLE",
            path.as_os_str(),
        )]),
        None => AftProcess::spawn(),
    };
    configure(&mut aft, dir.path(), &storage);

    let (timeout_ms, ready_limit) = if exit_before_timeout {
        (MACOS_DETACH_TIMEOUT_MS, MACOS_DETACH_READY_LIMIT)
    } else {
        // The reply itself tells us if AFT timed out before the children were
        // ready. A second 10 s clock would also count time spent dispatching.
        (MACOS_ANCESTRY_TIMEOUT_MS, HANG_CATCH)
    };
    let timeout = Duration::from_millis(timeout_ms);
    let request = bash_request(
        "macos-timeout-ancestry",
        json!({
            "command": format!("exec {} -I {} {} {}", shell_quote(&python), shell_quote(&script), shell_quote(&fixture), if exit_before_timeout { "detach" } else { "wait" }),
            "foreground_orchestrate": true,
            "block_to_completion": true,
            "timeout": timeout_ms,
            "compressed": false,
        }),
    );
    let started = Instant::now();
    let (response, children, ready_at) = std::thread::scope(|scope| {
        let reply =
            scope.spawn(|| aft.send_with_timeout(&request, HANG_CATCH.max(timeout + REPLY_MARGIN)));
        let ready = fixture.join("ready");
        let observed =
            wait_for_macos_fixture(ready_limit, || ready.is_file() || reply.is_finished());
        let ready_at = Instant::now();
        if !observed || !ready.is_file() || reply.is_finished() {
            let waited = ready_at.duration_since(started);
            let response = reply.join();
            panic!(
                "Python fixture did not register both escaped children in time ({waited:?}); \
                 interpreter: {python:?}; AFT reply: {response:?}; fixture files: {:?}",
                macos_fixture_files(&fixture)
            );
        }
        let [first, second] = macos_fixture_children(&fixture);
        let children = [("first", first), ("second", second)];
        eprintln!(
            "macOS ancestry fixture ready after {:?} using {python:?}",
            ready_at.duration_since(started)
        );
        if exit_before_timeout {
            std::fs::write(fixture.join("detach"), b"").unwrap();
        }
        (reply.join().unwrap(), children, ready_at)
    });
    if exit_before_timeout {
        assert_eq!(response["status"], "completed", "{response:?}");
        assert_eq!(response["exit_code"], 0, "{response:?}");
        // AFT starts the timeout before the fixture can report readiness. Watch
        // for an unexpected death until even that latest possible deadline and
        // a watchdog tick have passed, then challenge the surviving children.
        let past_deadline = ready_at + timeout + Duration::from_millis(600);
        let remaining = past_deadline.saturating_duration_since(Instant::now());
        assert!(
            !wait_for_macos_fixture(remaining, || {
                children
                    .iter()
                    .any(|(_, identity)| macos_fixture_child_stopped(identity))
            }),
            "completed command lost an escaped child before the challenge: {response:?}"
        );
    } else {
        assert_eq!(response["status"], "timed_out", "{response:?}");
        assert_eq!(response["exit_code"], 124, "{response:?}");
        assert_eq!(response["timed_out"], true, "{response:?}");
        assert_reply_window_for_timeout("block_to_completion", started.elapsed(), timeout);
    }

    // Check deaths before releasing the children to exit on their own. A late
    // challenge marker alone would not distinguish death from slow scheduling.
    for (label, identity) in &children {
        if !survivors.contains(label) {
            assert!(
                wait_for_macos_fixture(Duration::from_secs(2), || {
                    macos_fixture_child_stopped(identity)
                }),
                "escaped child {label} survived the timeout: {response:?}"
            );
        }
    }
    // A surviving child must answer a challenge issued after the terminal reply;
    // an unreaped zombie or a reused numeric PID cannot write this marker.
    std::fs::write(fixture.join("after-reply"), b"").unwrap();
    assert!(
        wait_for_macos_fixture(REPLY_MARGIN, || survivors
            .iter()
            .all(|label| fixture.join(format!("{label}.alive")).is_file())),
        "not all expected survivors ({survivors:?}) answered the challenge: {response:?}; \
         fixture files: {:?}",
        macos_fixture_files(&fixture)
    );
    let output = response["output"].as_str().unwrap();
    assert_eq!(
        output.lines().any(|line| line == TIMEOUT_CLEANUP_LINE),
        warn,
        "{response:?}"
    );
    assert!(aft.shutdown().success());
}

#[cfg(target_os = "macos")]
fn macos_fixture_python() -> PathBuf {
    // CI provisions Python on PATH. If only Apple's shim is on PATH, resolve
    // its developer-tools lookup before starting the timed bash command.
    let python = which::which("python3").expect("macOS timeout ancestry fixture needs python3");
    if python != Path::new("/usr/bin/python3") {
        return python;
    }
    let found = Command::new("/usr/bin/xcrun")
        .args(["--find", "python3"])
        .output()
        .expect("run xcrun to locate the macOS fixture interpreter");
    assert!(
        found.status.success(),
        "xcrun could not locate python3 ({}): {}",
        found.status,
        String::from_utf8_lossy(&found.stderr)
    );
    let python = PathBuf::from(String::from_utf8(found.stdout).unwrap().trim());
    assert!(python.is_absolute() && python.is_file(), "{python:?}");
    python
}

#[cfg(target_os = "macos")]
fn macos_fixture_child_stopped(identity: &aft_base::process::ProcessIdentity) -> bool {
    use aft_base::process::{has_exited, ProcessIdentity};
    has_exited(identity.pid)
        || ProcessIdentity::of(identity.pid).is_some_and(|current| !identity.same_process(&current))
}

#[cfg(target_os = "macos")]
fn macos_fixture_files(directory: &Path) -> Vec<String> {
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) => return vec![format!("cannot list {}: {error}", directory.display())],
    };
    let mut files: Vec<_> = entries
        .map(|entry| match entry {
            Ok(entry) => format!(
                "{}: {:?}",
                entry.file_name().to_string_lossy(),
                std::fs::read_to_string(entry.path())
            ),
            Err(error) => format!("cannot read directory entry: {error}"),
        })
        .collect();
    files.sort_unstable();
    files
}

#[cfg(target_os = "macos")]
fn wait_for_macos_fixture(limit: Duration, mut check: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + limit;
    loop {
        if check() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn assert_standalone_held_call_times_out(flag: &str) {
    let dir = tempfile::tempdir().unwrap();
    let storage = dir.path().join("storage");
    let pidfile = dir.path().join("grandchild.pid");
    let mut aft = AftProcess::spawn();
    configure(&mut aft, dir.path(), &storage);

    let mut params = json!({
        "command": sleeping_command(&pidfile),
        "foreground_orchestrate": true,
        "timeout": TIMEOUT_MS,
        "compressed": false,
    });
    params[flag] = json!(true);

    let started = Instant::now();
    let response = aft.send_with_timeout(&bash_request("held-timeout", params), HANG_CATCH);
    let elapsed = started.elapsed();

    assert_eq!(response["success"], true, "response: {response:?}");
    assert_eq!(
        response["status"], "timed_out",
        "{flag}: response: {response:?}"
    );
    assert_eq!(
        response["timed_out"], true,
        "{flag}: response: {response:?}"
    );
    assert_reply_window(flag, elapsed);
    assert_grandchild_killed(&pidfile);
    assert!(aft.shutdown().success());
}

fn assert_subc_held_call_times_out(flag: &'static str) {
    run_subc(move |mut harness| async move {
        let pidfile = harness.project.path().join("grandchild.pid");
        let mut arguments = json!({
            "command": sleeping_command(&pidfile),
            "timeout": TIMEOUT_MS,
            "compressed": false,
        });
        arguments[flag] = json!(true);

        let started = Instant::now();
        send_tool_call(&mut harness.stream, 30, "bash", arguments).await;
        let frame = read_tool_response(&mut harness.stream, 30, HANG_CATCH).await;
        let elapsed = started.elapsed();

        let structured = tool_response_json(&frame);
        assert_eq!(
            structured["status"],
            "timed_out",
            "subc {flag}: reply was not terminal: {}",
            frame_body(&frame)
        );
        assert_reply_window(flag, elapsed);
        assert_grandchild_killed(&pidfile);
        harness
    });
}

/// A shell that starts a `sleep` grandchild in the shell's own process group,
/// records the grandchild's pid, and waits on it. Killing only the shell would
/// leave the grandchild alive, so its death proves the whole group was killed.
fn sleeping_command(pidfile: &Path) -> String {
    format!("sleep 30 & echo $! > {}; wait", shell_quote(pidfile))
}

fn assert_reply_window(flag: &str, elapsed: Duration) {
    assert_reply_window_for_timeout(flag, elapsed, Duration::from_millis(TIMEOUT_MS));
}

fn assert_reply_window_for_timeout(flag: &str, elapsed: Duration, timeout: Duration) {
    assert!(
        elapsed >= timeout,
        "{flag}: answered after {elapsed:?}, before its {timeout:?} timeout could fire"
    );
    assert!(
        elapsed <= timeout + REPLY_MARGIN,
        "{flag}: answered after {elapsed:?}, later than timeout {timeout:?} + margin {REPLY_MARGIN:?}"
    );
}

fn assert_grandchild_killed(pidfile: &Path) {
    let pid: i32 = std::fs::read_to_string(pidfile)
        .expect("grandchild pid file")
        .trim()
        .parse()
        .expect("grandchild pid");
    // SIGKILL is sent before the reply, but the orphaned grandchild may linger
    // briefly as a zombie until init reaps it.
    let deadline = Instant::now() + Duration::from_secs(2);
    while unsafe { libc::kill(pid, 0) } == 0 {
        assert!(
            Instant::now() < deadline,
            "grandchild {pid} survived the timeout kill; the process group was not killed"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

// ---------------------------------------------------------------------------
// (e) `timeout` is a hard kill cap in every mode, not only for held calls.
//
// Each command sleeps in a grandchild, then touches a marker file. A timeout
// kill of the whole process group means the marker never appears; killing only
// the shell, or not killing at all, lets `touch` run once the sleep ends. The
// sleep outlasts `TIMEOUT_MS` by several seconds, so a command that ran to
// completion also answers `completed` instead of `timed_out`.
// ---------------------------------------------------------------------------

/// How long the capped commands sleep before touching their marker.
const CAPPED_SLEEP: Duration = Duration::from_secs(5);
/// Foreground wait window for the promotion tests: far shorter than
/// `TIMEOUT_MS`, so the call is promoted to the background before the cap.
const SHORT_FOREGROUND_WAIT_MS: &str = "300";
/// Extra time past `CAPPED_SLEEP` before checking the marker is still absent.
/// The marker would be written right as the sleep ends, so a short slack is
/// enough; a slow host can only make this check pass, never fail it wrongly.
const MARKER_SLACK: Duration = Duration::from_millis(750);

#[test]
fn foreground_without_wait_is_killed_at_its_timeout() {
    let dir = tempfile::tempdir().unwrap();
    let storage = dir.path().join("storage");
    let files = CappedFiles::new(dir.path());
    let mut aft = AftProcess::spawn();
    configure(&mut aft, dir.path(), &storage);

    let started = Instant::now();
    let response = aft.send_with_timeout(
        &bash_request(
            "foreground-timeout",
            json!({
                "command": files.command(),
                "foreground_orchestrate": true,
                "timeout": TIMEOUT_MS,
                "compressed": false,
            }),
        ),
        HANG_CATCH,
    );
    let elapsed = started.elapsed();

    assert_eq!(response["success"], true, "response: {response:?}");
    assert_timed_out_reply("foreground", &response);
    assert_reply_window("foreground", elapsed);
    files.assert_command_killed(started);
    assert!(aft.shutdown().success());
}

#[test]
fn promoted_foreground_is_killed_at_its_timeout() {
    let dir = tempfile::tempdir().unwrap();
    let storage = dir.path().join("storage");
    let files = CappedFiles::new(dir.path());
    let mut aft = AftProcess::spawn_with_env(&[(
        "AFT_TEST_FOREGROUND_WAIT_MS",
        std::ffi::OsStr::new(SHORT_FOREGROUND_WAIT_MS),
    )]);
    configure(&mut aft, dir.path(), &storage);

    let started = Instant::now();
    let response = aft.send_with_timeout(
        &bash_request(
            "promoted-timeout",
            json!({
                "command": files.command(),
                "foreground_orchestrate": true,
                "timeout": TIMEOUT_MS,
                "compressed": false,
            }),
        ),
        HANG_CATCH,
    );
    assert_eq!(response["success"], true, "response: {response:?}");
    assert!(
        matches!(
            response["status"].as_str(),
            Some("running" | "completed" | "failed" | "killed" | "timed_out" | "fate_unknown")
        ),
        "the promoted call may be terminal if the timeout expires before the reply: {response:?}"
    );
    let task_id = response["task_id"].as_str().expect("task_id").to_string();

    let status = standalone_status_until_terminal(&mut aft, &task_id);
    assert_timed_out_status("promoted foreground", &status, started.elapsed());
    files.assert_command_killed(started);
    assert!(aft.shutdown().success());
}

#[test]
fn background_is_killed_at_its_timeout() {
    assert_standalone_launched_task_is_capped("background");
}

#[test]
fn pty_is_killed_at_its_timeout() {
    assert_standalone_launched_task_is_capped("pty");
}

#[test]
fn subc_foreground_without_wait_is_killed_at_its_timeout() {
    run_subc(|mut harness| async move {
        let files = CappedFiles::new(harness.project.path());
        let started = Instant::now();
        send_tool_call(
            &mut harness.stream,
            40,
            "bash",
            json!({
                "command": files.command(),
                "timeout": TIMEOUT_MS,
                "compressed": false,
            }),
        )
        .await;
        let frame = read_tool_response(&mut harness.stream, 40, HANG_CATCH).await;
        let elapsed = started.elapsed();

        assert_timed_out_reply("subc foreground", &tool_response_json(&frame));
        assert_reply_window("subc foreground", elapsed);
        files.assert_command_killed(started);
        harness
    });
}

// Startup is frozen so runner scheduling cannot consume the short promotion window.
// The command timeout and the real promotion timer remain under test.
#[cfg(feature = "test-timing-hooks")]
#[test]
fn subc_promoted_foreground_is_killed_at_its_timeout() {
    run_subc_with_env(
        &[
            ("AFT_TEST_FOREGROUND_WAIT_MS", SHORT_FOREGROUND_WAIT_MS),
            ("AFT_TEST_SUBC_BASH_STARTUP_CLOCK", "frozen"),
        ],
        |mut harness| async move {
            let files = CappedFiles::new(harness.project.path());
            let started = Instant::now();
            send_tool_call(
                &mut harness.stream,
                50,
                "bash",
                json!({
                    "command": files.command(),
                    "timeout": TIMEOUT_MS,
                    "compressed": false,
                }),
            )
            .await;
            let frame = read_tool_response(&mut harness.stream, 50, HANG_CATCH).await;
            assert_eq!(
                tool_response_json(&frame)["status"],
                "running",
                "the call should be promoted before its timeout: {}",
                frame_body(&frame)
            );
            let task_id = extract_task_id(&frame);

            let status = subc_status_until_terminal(&mut harness.stream, 51, &task_id).await;
            assert_timed_out_status("subc promoted foreground", &status, started.elapsed());
            files.assert_command_killed(started);
            harness
        },
    );
}

#[test]
fn subc_background_is_killed_at_its_timeout() {
    assert_subc_launched_task_is_capped("background", 60);
}

#[test]
fn subc_pty_is_killed_at_its_timeout() {
    assert_subc_launched_task_is_capped("pty", 70);
}

/// Launches a `background: true` or `pty: true` task with a timeout, then
/// polls its status until the timeout kill lands.
fn assert_standalone_launched_task_is_capped(flag: &str) {
    let dir = tempfile::tempdir().unwrap();
    let storage = dir.path().join("storage");
    let files = CappedFiles::new(dir.path());
    let mut aft = AftProcess::spawn();
    configure(&mut aft, dir.path(), &storage);

    let mut params = json!({
        "command": files.command(),
        "foreground_orchestrate": true,
        "timeout": TIMEOUT_MS,
        "compressed": false,
    });
    params[flag] = json!(true);
    let started = Instant::now();
    let response = aft.send_with_timeout(&bash_request("launched-timeout", params), HANG_CATCH);
    assert_eq!(response["success"], true, "{flag}: response: {response:?}");
    let task_id = response["task_id"].as_str().expect("task_id").to_string();

    let status = standalone_status_until_terminal(&mut aft, &task_id);
    assert_timed_out_status(flag, &status, started.elapsed());
    files.assert_command_killed(started);
    assert!(aft.shutdown().success());
}

fn assert_subc_launched_task_is_capped(flag: &'static str, corr: u64) {
    run_subc(move |mut harness| async move {
        let files = CappedFiles::new(harness.project.path());
        let mut arguments = json!({
            "command": files.command(),
            "timeout": TIMEOUT_MS,
            "compressed": false,
        });
        arguments[flag] = json!(true);
        let started = Instant::now();
        send_tool_call(&mut harness.stream, corr, "bash", arguments).await;
        let launch = read_tool_response(&mut harness.stream, corr, HANG_CATCH).await;
        assert!(
            !tool_result_is_error(&launch),
            "subc {flag} launch: {}",
            frame_body(&launch)
        );
        let task_id = extract_task_id(&launch);

        let status = subc_status_until_terminal(&mut harness.stream, corr + 1, &task_id).await;
        assert_timed_out_status(flag, &status, started.elapsed());
        files.assert_command_killed(started);
        harness
    });
}

/// The pid file and marker file a capped command writes.
struct CappedFiles {
    pidfile: PathBuf,
    marker: PathBuf,
}

impl CappedFiles {
    fn new(dir: &Path) -> Self {
        Self {
            pidfile: dir.join("capped-grandchild.pid"),
            marker: dir.join("capped-command-finished"),
        }
    }

    /// Sleeps in a grandchild that shares the shell's process group, records
    /// its pid, waits for it, and only then touches the marker.
    fn command(&self) -> String {
        format!(
            "sleep {} & echo $! > {}; wait; touch {}",
            CAPPED_SLEEP.as_secs(),
            shell_quote(&self.pidfile),
            shell_quote(&self.marker)
        )
    }

    /// The sleeping grandchild died, and the command after the sleep never ran.
    fn assert_command_killed(&self, started: Instant) {
        assert_grandchild_killed(&self.pidfile);
        let marker_due = started + CAPPED_SLEEP + MARKER_SLACK;
        let now = Instant::now();
        if marker_due > now {
            std::thread::sleep(marker_due - now);
        }
        assert!(
            !self.marker.exists(),
            "the command after the sleep ran; the timeout did not kill the command"
        );
    }
}

/// A held reply reports the kill exactly like a `wait: true` call does.
fn assert_timed_out_reply(label: &str, reply: &Value) {
    assert_eq!(reply["status"], "timed_out", "{label}: reply: {reply:?}");
    assert_eq!(reply["timed_out"], true, "{label}: reply: {reply:?}");
    assert_eq!(reply["exit_code"], 124, "{label}: reply: {reply:?}");
    let output = reply["output"].as_str().unwrap_or_default();
    assert!(
        output.contains("[command timed out]"),
        "{label}: output lacks the timed-out marker: {reply:?}"
    );
}

/// A background task's final status reports the kill with the same status and
/// exit code a held call's reply carries, within the timeout's reply window.
fn assert_timed_out_status(label: &str, status: &Value, observed_after: Duration) {
    assert_eq!(status["status"], "timed_out", "{label}: status: {status:?}");
    assert_eq!(status["exit_code"], 124, "{label}: status: {status:?}");
    assert_reply_window(label, observed_after);
}

/// How often the status loops below re-read a running task.
const STATUS_POLL_INTERVAL: Duration = Duration::from_millis(100);

fn standalone_status_until_terminal(aft: &mut AftProcess, task_id: &str) -> Value {
    let deadline = Instant::now() + HANG_CATCH;
    loop {
        let status = aft.send(
            &json!({
                "id": "capped-status",
                "method": "bash_status",
                "session_id": SESSION_ID,
                "params": { "task_id": task_id },
            })
            .to_string(),
        );
        assert_eq!(status["success"], true, "bash_status: {status:?}");
        if status["status"] != "running" {
            return status;
        }
        assert!(
            Instant::now() < deadline,
            "task {task_id} still running after {HANG_CATCH:?}"
        );
        std::thread::sleep(STATUS_POLL_INTERVAL);
    }
}

async fn subc_status_until_terminal(stream: &mut TcpStream, corr: u64, task_id: &str) -> Value {
    let deadline = Instant::now() + HANG_CATCH;
    loop {
        send_tool_call(stream, corr, "bash_status", json!({ "task_id": task_id })).await;
        let frame = read_tool_response(stream, corr, HANG_CATCH).await;
        assert!(
            !tool_result_is_error(&frame),
            "bash_status: {}",
            frame_body(&frame)
        );
        let status = tool_response_json(&frame);
        if status["status"] != "running" {
            return status;
        }
        assert!(
            Instant::now() < deadline,
            "task {task_id} still running after {HANG_CATCH:?}"
        );
        tokio::time::sleep(STATUS_POLL_INTERVAL).await;
    }
}

// ---------------------------------------------------------------------------
// (d) bash.watch_sync_max_ms: default 120,000, clamped to 1,000..=1,800,000.
// ---------------------------------------------------------------------------

#[test]
fn bash_watch_sync_max_default_and_clamp_match_consumer_contract() {
    assert_eq!(
        DEFAULT_BASH_WATCH_SYNC_MAX_MS,
        CONSUMER_WATCH_SYNC_DEFAULT_MS
    );
    assert_eq!(MAX_BASH_WATCH_SYNC_MAX_MS, CONSUMER_WATCH_SYNC_MAX_MS);
    assert_eq!(MIN_BASH_WATCH_SYNC_MAX_MS, 1_000);

    let resolved = |doc: &str| {
        let tiers = if doc.is_empty() {
            Vec::new()
        } else {
            vec![ConfigTier {
                tier: "user".to_string(),
                source: "bash_reply_timing_contract".to_string(),
                doc: doc.to_string(),
            }]
        };
        resolve_config(&tiers).config.bash.watch_sync_max_ms
    };

    assert_eq!(resolved(""), CONSUMER_WATCH_SYNC_DEFAULT_MS, "omitted");
    assert_eq!(
        resolved(r#"{ "bash": { "watch_sync_max_ms": 600000 } }"#),
        600_000,
        "in range"
    );
    assert_eq!(
        resolved(r#"{ "bash": { "watch_sync_max_ms": 99999999 } }"#),
        CONSUMER_WATCH_SYNC_MAX_MS,
        "above the ceiling must clamp to 1,800,000"
    );
    assert_eq!(
        resolved(r#"{ "bash": { "watch_sync_max_ms": 5 } }"#),
        1_000,
        "below the floor must clamp to 1,000"
    );
}

// ---------------------------------------------------------------------------
// (f) `bash_watch`, served by the module for the catalog's `worker` preset.
//
// A worker session (its calls name `preset: "worker"`) backgrounds a command
// and waits on it with `bash_watch` over the real subc route, exactly as a
// Broca worker does. The watch must answer on completion or a pattern match,
// and hand back at the worker wait limit while the command keeps running.
// ---------------------------------------------------------------------------

/// Worker wait limit for the hand-back test, short enough to wait out.
const SHORT_WORKER_WAIT_MS: &str = "1500";

#[test]
fn subc_head_wait_hands_back_at_the_configured_wait_limit() {
    assert_subc_head_blocking_wait_detaches(true);
}

#[test]
fn subc_head_implicit_blocking_call_hands_back_at_the_configured_wait_limit() {
    assert_subc_head_blocking_wait_detaches(false);
}

fn assert_subc_head_blocking_wait_detaches(wait: bool) {
    run_subc_with_role(
        &[("AFT_TEST_WORKER_WAIT_MAX_MS", SHORT_WORKER_WAIT_MS)],
        true,
        move |mut harness| async move {
            let started = Instant::now();
            send_tool_call_with_preset(
                &mut harness.stream,
                90,
                "bash",
                json!({ "command": "echo started; sleep 30", "wait": wait, "compressed": false }),
                Some("head"),
            )
            .await;
            let reply = read_tool_response(&mut harness.stream, 90, Duration::from_secs(20)).await;
            let elapsed = started.elapsed();
            assert!(!tool_result_is_error(&reply), "{}", frame_body(&reply));
            assert!(
                elapsed >= Duration::from_millis(1_400) && elapsed < Duration::from_secs(15),
                "{elapsed:?}"
            );
            let structured = tool_response_json(&reply);
            assert_eq!(structured["status"], "running", "{}", frame_body(&reply));
            let task = extract_task_id(&reply);
            let text = tool_response_text(&reply);
            assert!(
                text.contains(&format!(
                    "The wait ended; the command is still running in the background as {task}."
                )),
                "{text}"
            );
            assert!(
                text.contains("A completion notice will bring the result."),
                "{text}"
            );
            assert!(text.contains("AFT kills this task at "), "{text}");
            assert!(text.contains("Recent output:\nstarted"), "{text}");
            assert!(
                !text.contains("bash_watch"),
                "the head catalog does not serve bash_watch: {text}"
            );
            send_tool_call(
                &mut harness.stream,
                91,
                "bash_status",
                json!({ "taskId": task }),
            )
            .await;
            let status = read_tool_response(&mut harness.stream, 91, HANG_CATCH).await;
            assert_eq!(
                tool_response_json(&status)["status"],
                "running",
                "{}",
                frame_body(&status)
            );
            send_tool_call(
                &mut harness.stream,
                92,
                "bash_kill",
                json!({ "taskId": task }),
            )
            .await;
            let _ = read_tool_response(&mut harness.stream, 92, HANG_CATCH).await;
            harness
        },
    );
}

#[test]
fn subc_head_wait_completes_inline_before_the_limit() {
    run_subc_with_role(
        &[("AFT_TEST_WORKER_WAIT_MAX_MS", SHORT_WORKER_WAIT_MS)],
        true,
        |mut harness| async move {
            send_tool_call(
                &mut harness.stream,
                93,
                "bash",
                json!({ "command": "echo head-done", "wait": true }),
            )
            .await;
            let reply = read_tool_response(&mut harness.stream, 93, HANG_CATCH).await;
            assert!(!tool_result_is_error(&reply), "{}", frame_body(&reply));
            let structured = tool_response_json(&reply);
            assert_eq!(structured["status"], "completed", "{}", frame_body(&reply));
            assert_eq!(structured["exit_code"], 0, "{}", frame_body(&reply));
            assert!(tool_response_text(&reply).contains("head-done"));
            harness
        },
    );
}

async fn launch_worker_background(stream: &mut TcpStream, corr: u64, command: &str) -> String {
    send_tool_call_with_preset(
        stream,
        corr,
        "bash",
        json!({ "command": command, "background": true, "compressed": false }),
        Some("worker"),
    )
    .await;
    let launch = read_tool_response(stream, corr, HANG_CATCH).await;
    assert!(
        !tool_result_is_error(&launch),
        "launch: {}",
        frame_body(&launch)
    );
    let text = tool_response_text(&launch);
    assert!(
        text.contains("won't wake you"),
        "a worker's launch must not promise a reminder: {text}"
    );
    extract_task_id(&launch)
}

#[test]
fn subc_worker_bash_watch_blocks_until_the_task_completes() {
    run_subc(|mut harness| async move {
        let task =
            launch_worker_background(&mut harness.stream, 80, "sleep 1; echo watched-done").await;
        let started = Instant::now();
        send_tool_call_with_preset(
            &mut harness.stream,
            81,
            "bash_watch",
            json!({ "taskId": task }),
            Some("worker"),
        )
        .await;
        let reply = read_tool_response(&mut harness.stream, 81, HANG_CATCH).await;
        assert!(
            !tool_result_is_error(&reply),
            "watch: {}",
            frame_body(&reply)
        );
        assert!(
            started.elapsed() >= Duration::from_millis(500),
            "returned before the task ended"
        );
        let structured = tool_response_json(&reply);
        assert_eq!(structured["status"], "completed", "{}", frame_body(&reply));
        assert_eq!(structured["waited"]["reason"], "exited");
        let text = tool_response_text(&reply);
        assert!(text.contains("task exited (completed"), "{text}");
        assert!(text.contains("watched-done"), "{text}");
        harness
    });
}

#[test]
fn subc_runner_cancel_of_bash_watch_leaves_the_watched_child_running() {
    run_subc(|mut harness| async move {
        let release = harness.project.path().join("watch-cancel-release");
        let command = format!(
            "{}; exit 7",
            crate::test_helpers::test_gate::gate(&shell_quote(&release), "sleep 0.02"),
        );
        let task = launch_worker_background(&mut harness.stream, 180, &command).await;
        // The tool-provider-v1 bash route replies on command completion, even
        // for background launches. Start an independent task through legacy bash,
        // then observe it through a tool-provider-v1 watch.
        let watch_channel = ROUTE_CHANNEL + 1;
        bind_route_on_channel(
            &mut harness.stream,
            harness.project.path(),
            true,
            watch_channel,
        )
        .await;
        send_frame(
            &mut harness.stream,
            Frame::build(
                FrameType::Request,
                control_flags(),
                watch_channel,
                1,
                181,
                serde_json::to_vec(
                    &json!({"name":"bash_watch", "preset":"worker", "arguments":{"taskId":task}}),
                )
                .unwrap(),
            )
            .unwrap(),
        )
        .await;
        send_tool_call_with_preset(
            &mut harness.stream,
            182,
            "bash_status",
            json!({"taskId": task}),
            Some("worker"),
        )
        .await;
        let before = read_tool_response(&mut harness.stream, 182, HANG_CATCH).await;
        assert_eq!(tool_response_json(&before)["status"], "running");
        send_frame(
            &mut harness.stream,
            Frame::build(
                FrameType::Cancel,
                control_flags(),
                watch_channel,
                1,
                181,
                vec![],
            )
            .unwrap(),
        )
        .await;
        let cancelled =
            read_non_push_frame(&mut harness.stream, HANG_CATCH, "watch cancellation").await;
        assert_eq!(cancelled.header.corr, 181);
        assert_eq!(cancelled.header.ty, FrameType::Error);
        assert_eq!(
            serde_json::from_slice::<Value>(&cancelled.body).unwrap()["code"],
            "cancelled"
        );
        send_tool_call_with_preset(
            &mut harness.stream,
            183,
            "bash_status",
            json!({"taskId": task}),
            Some("worker"),
        )
        .await;
        let after = read_tool_response(&mut harness.stream, 183, HANG_CATCH).await;
        assert_eq!(tool_response_json(&after)["status"], "running");
        std::fs::write(release, "").unwrap();
        let terminal = subc_status_until_terminal(&mut harness.stream, 184, &task).await;
        assert_eq!(terminal["exit_code"], 7, "{terminal}");
        harness
    });
}

#[test]
fn subc_worker_bash_watch_returns_when_the_pattern_matches() {
    run_subc(|mut harness| async move {
        let task =
            launch_worker_background(&mut harness.stream, 82, "echo READY-TO-GO; sleep 30").await;
        send_tool_call_with_preset(
            &mut harness.stream,
            83,
            "bash_watch",
            json!({ "taskId": task, "pattern": "READY-TO-GO" }),
            Some("worker"),
        )
        .await;
        let reply = read_tool_response(&mut harness.stream, 83, HANG_CATCH).await;
        assert!(
            !tool_result_is_error(&reply),
            "watch: {}",
            frame_body(&reply)
        );
        let structured = tool_response_json(&reply);
        assert_eq!(structured["status"], "running");
        assert_eq!(structured["waited"]["reason"], "matched");
        assert_eq!(structured["waited"]["match_stream"], "stdout");
        let text = tool_response_text(&reply);
        assert!(
            text.contains("matched \"READY-TO-GO\" in stdout at offset 0."),
            "{text}"
        );
        send_tool_call_with_preset(
            &mut harness.stream,
            84,
            "bash_kill",
            json!({ "taskId": task }),
            Some("worker"),
        )
        .await;
        let _ = read_tool_response(&mut harness.stream, 84, HANG_CATCH).await;
        harness
    });
}

#[test]
fn subc_worker_bash_watch_hands_back_at_the_worker_wait_limit() {
    run_subc_with_env(
        &[("AFT_TEST_WORKER_WAIT_MAX_MS", SHORT_WORKER_WAIT_MS)],
        |mut harness| async move {
            let task =
                launch_worker_background(&mut harness.stream, 85, "echo still-going; sleep 30")
                    .await;
            let started = Instant::now();
            send_tool_call_with_preset(
                &mut harness.stream,
                86,
                "bash_watch",
                json!({ "taskId": task }),
                Some("worker"),
            )
            .await;
            let reply = read_tool_response(&mut harness.stream, 86, HANG_CATCH).await;
            let elapsed = started.elapsed();
            assert!(
                !tool_result_is_error(&reply),
                "watch: {}",
                frame_body(&reply)
            );
            assert!(
                elapsed >= Duration::from_millis(1_500)
                    && elapsed <= Duration::from_millis(1_500) + REPLY_MARGIN,
                "handed back after {elapsed:?}, not at the 1.5s worker wait limit"
            );
            let structured = tool_response_json(&reply);
            assert_eq!(structured["status"], "running");
            assert_eq!(structured["waited"]["reason"], "timeout");
            assert_eq!(structured["waited"]["limit_ms"], 1_500);
            let text = tool_response_text(&reply);
            assert!(text.contains("Still running after"), "{text}");
            assert!(text.contains("of waiting (limit 1500ms)"), "{text}");
            assert!(!text.contains("without match"), "{text}");
            assert!(text.contains("Recent output:\nstill-going"), "{text}");
            let expected_deadline_source = match structured["hard_kill"]["source"].as_str() {
                Some("scoped_default") => "(its default background limit; worker waits can extend this deadline, but cannot extend the fixed Linux task scope limit)",
                Some("default") => "(its current deadline). Keep watching to extend it, or set a longer `timeout` when launching a future command.",
                source => panic!("unexpected default deadline source: {source:?}: {structured}"),
            };
            assert!(text.contains(expected_deadline_source), "{text}");
            assert!(!text.contains("completion reminder"), "{text}");
            send_tool_call_with_preset(
                &mut harness.stream,
                87,
                "bash_kill",
                json!({ "taskId": task }),
                Some("worker"),
            )
            .await;
            let _ = read_tool_response(&mut harness.stream, 87, HANG_CATCH).await;
            harness
        },
    );
}

#[test]
fn subc_bash_watch_refuses_unknown_tasks_and_the_reader_preset() {
    run_subc(|mut harness| async move {
        send_tool_call_with_preset(
            &mut harness.stream,
            88,
            "bash_watch",
            json!({ "taskId": "bash-0123456789abcdef" }),
            Some("worker"),
        )
        .await;
        let reply = read_tool_response(&mut harness.stream, 88, HANG_CATCH).await;
        assert!(
            tool_result_is_error(&reply),
            "unknown task: {}",
            frame_body(&reply)
        );
        assert!(
            frame_body(&reply).contains("task_not_found"),
            "{}",
            frame_body(&reply)
        );

        send_tool_call_with_preset(
            &mut harness.stream,
            89,
            "bash_watch",
            json!({ "taskId": "bash-0123456789abcdef" }),
            Some("reader"),
        )
        .await;
        let refusal = read_non_push_frame(&mut harness.stream, HANG_CATCH, "reader refusal").await;
        assert_eq!(
            refusal.header.ty,
            FrameType::Error,
            "{}",
            frame_body(&refusal)
        );
        assert_eq!(refusal.header.corr, 89);
        let body: Value = serde_json::from_slice(&refusal.body).expect("error body");
        assert_eq!(body["code"], "unknown_tool");
        assert_eq!(body["detail"]["tool"], "bash_watch");
        assert_eq!(body["detail"]["preset"], "reader");
        harness
    });
}

// ---------------------------------------------------------------------------
// Standalone (stdin/stdout) helpers.
// ---------------------------------------------------------------------------

fn configure(aft: &mut AftProcess, project: &Path, storage: &Path) {
    let response = aft.send(
        &json!({
            "id": "cfg-bash-reply-timing",
            "command": "configure",
            "harness": "opencode",
            "project_root": project,
            "storage_dir": storage,
            "config": user_config(json!({ "bash": { "background": true } })),
        })
        .to_string(),
    );
    assert_eq!(response["success"], true, "configure failed: {response:?}");
}

fn bash_request(id: &str, params: Value) -> String {
    json!({
        "id": id,
        "method": "bash",
        "session_id": SESSION_ID,
        "params": params,
    })
    .to_string()
}

fn persisted_timeout_ms(storage: &Path, task_id: &str) -> Option<u64> {
    let layout = resolve_task_layout(&session_tasks_dir(storage, SESSION_ID), task_id)
        .unwrap_or_else(|error| panic!("resolve persisted task {task_id}: {error}"));
    read_task_at(&layout)
        .unwrap_or_else(|error| panic!("read persisted task {task_id}: {error}"))
        .timeout_ms
}

fn shell_quote(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', "'\\''"))
}

// ---------------------------------------------------------------------------
// Subc helpers: a fake daemon that accepts one `aft --subc` module.
// ---------------------------------------------------------------------------

struct SubcHarness {
    stream: TcpStream,
    project: tempfile::TempDir,
    data_home: tempfile::TempDir,
}

impl SubcHarness {
    /// Runner tasks use their own harness partition under the module's store.
    fn runner_task_storage(&self) -> PathBuf {
        self.data_home.path().join("cortexkit/aft/runner")
    }
}

/// Runs `body` against a freshly bound subc module, then shuts it down. The
/// body hands the harness back so the temp dirs outlive the module.
fn run_subc<F, Fut>(body: F)
where
    F: FnOnce(SubcHarness) -> Fut,
    Fut: std::future::Future<Output = SubcHarness>,
{
    run_subc_with_env(&[], body);
}

/// [`run_subc`] with extra environment variables for the module process.
fn run_subc_with_env<F, Fut>(env: &[(&str, &str)], body: F)
where
    F: FnOnce(SubcHarness) -> Fut,
    Fut: std::future::Future<Output = SubcHarness>,
{
    run_subc_with_role(env, false, body);
}

fn run_subc_with_role<F, Fut>(env: &[(&str, &str)], v1: bool, body: F)
where
    F: FnOnce(SubcHarness) -> Fut,
    Fut: std::future::Future<Output = SubcHarness>,
{
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    runtime.block_on(async {
        let project = tempfile::tempdir().expect("project tempdir");
        let conn_dir = tempfile::tempdir().expect("connection tempdir");
        let config_home = tempfile::tempdir().expect("config home tempdir");
        let data_home = tempfile::tempdir().expect("data home tempdir");
        write_user_config(config_home.path());

        let listener = write_connection_file(conn_dir.path()).await;
        let mut module = ModuleProcess::spawn(
            &conn_dir.path().join("subc-connection.json"),
            config_home.path(),
            data_home.path(),
            env,
        );
        let mut stream = accept_module(&listener).await;
        bind_route(&mut stream, project.path(), v1).await;

        let mut harness = body(SubcHarness {
            stream,
            project,
            data_home,
        })
        .await;

        send_frame(
            &mut harness.stream,
            Frame::build(FrameType::Goodbye, control_flags(), 0, 0, 99, Vec::new())
                .expect("goodbye frame"),
        )
        .await;
        module.wait_for_exit();
    });
}

fn write_user_config(config_home: &Path) {
    let config_dir = config_home.join("cortexkit");
    std::fs::create_dir_all(&config_dir).expect("create user config dir");
    std::fs::write(
        config_dir.join("aft.jsonc"),
        serde_json::to_string(&json!({
            "bash": { "background": true },
            "indexes": { "trigram": false, "semantic": false, "callgraph": false },
        }))
        .expect("serialize user config"),
    )
    .expect("write user config");
}

async fn write_connection_file(conn_dir: &Path) -> TcpListener {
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
        daemon_ver: "bash-reply-timing-contract".to_string(),
    };
    connection_file::write_atomic(&conn_dir.join("subc-connection.json"), &conn)
        .expect("write connection file");
    TcpListener::from_std(std_listener).expect("tokio listener")
}

struct ModuleProcess {
    child: Child,
}

impl ModuleProcess {
    fn spawn(conn_path: &Path, config_home: &Path, data_home: &Path, env: &[(&str, &str)]) -> Self {
        use std::os::unix::process::CommandExt;

        let binary = crate::test_helpers::aft_binary::aft_binary();
        let mut command = Command::new(binary);
        command
            .arg("--subc")
            .arg(conn_path)
            .env("AFT_TEST_DISABLE_FILE_WATCHER", "1")
            .env_remove("AFT_STORAGE_DIR")
            .env_remove("AFT_CACHE_DIR")
            .env("HOME", config_home.join("home"))
            .env("USERPROFILE", config_home.join("home"))
            .env("XDG_CONFIG_HOME", config_home)
            .env("XDG_DATA_HOME", data_home)
            .env("XDG_CACHE_HOME", data_home.join("cache"))
            .env_remove("SUBC_MODULE_ID")
            .env_remove("SUBC_LAUNCH_NONCE")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        command.envs(env.iter().copied());
        crate::test_helpers::assert_child_storage_isolated(&command);
        #[cfg(all(target_os = "linux", feature = "test-hooks"))]
        crate::test_helpers::subc_pin::prepare(&command).expect("prepare module fixture pin");
        // Own process group, so Drop can kill the module and any bash children.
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

    fn pgid(&self) -> i32 {
        i32::try_from(self.child.id()).expect("module pid fits i32")
    }

    fn wait_for_exit(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(25))
                }
                Ok(None) => panic!("subc module did not exit after Goodbye"),
                Err(error) => panic!("wait for subc module: {error}"),
            }
        }
    }
}

impl Drop for ModuleProcess {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = unsafe { libc::killpg(self.pgid(), libc::SIGKILL) };
            let _ = self.child.wait();
        }
    }
}

async fn accept_module(listener: &TcpListener) -> TcpStream {
    // A fresh binary can be slow to start under load, before any timing assertion runs.
    let (mut stream, _) = tokio::time::timeout(Duration::from_secs(30), listener.accept())
        .await
        .expect("timed out accepting module connection")
        .expect("accept module connection");
    authenticate_server(
        &mut stream,
        &[0x42; subc_transport::KEY_LEN],
        &[0x24; subc_transport::DAEMON_ID_LEN],
        "bash-reply-timing-contract",
        Duration::from_secs(30),
    )
    .await
    .expect("authenticate module");

    let hello = read_non_push_frame(&mut stream, Duration::from_secs(30), "ModuleHello").await;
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
    crate::test_helpers::service_peer::finish_startup(&mut stream, &hello, &[]).await;
    stream
}

async fn bind_route(stream: &mut TcpStream, root: &Path, v1: bool) {
    bind_route_on_channel(stream, root, v1, ROUTE_CHANNEL).await;
}

async fn bind_route_on_channel(stream: &mut TcpStream, root: &Path, v1: bool, channel: u16) {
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

    let request = {
        let mut bind = serde_json::to_value(ModuleControlRequest::RouteBind {
            route_channel: channel,
            epoch: 1,
            target: RouteTarget::ToolProvider {
                module_id: "aft".to_string(),
            },
            identity: BindIdentity::new("runner".to_string(), SESSION_ID.to_string()),
            principal: Some(Principal::Direct),
            consumer_capabilities: None,
            admission_facts: Default::default(),
            scope: None,
            call_mode: None,
            role_versions: v1
                .then(|| std::collections::BTreeMap::from([("tool-provider".into(), "v1".into())])),
        })
        .unwrap();
        aft::subc::stamp_bind_workdir_for_test(&mut bind, root.to_path_buf());
        aft::subc::stamp_bind_project_for_test(&mut bind);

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

    let ack = read_non_push_frame(stream, Duration::from_secs(30), "RouteBindAck").await;
    assert_eq!(ack.header.ty, FrameType::Response);
    let body: ModuleControlResponse = serde_json::from_slice(&ack.body).expect("ack body");
    assert_eq!(body, ModuleControlResponse::RouteBindAck {});
}

async fn send_tool_call(stream: &mut TcpStream, corr: u64, name: &str, arguments: Value) {
    send_tool_call_with_preset(stream, corr, name, arguments, None).await;
}

/// [`send_tool_call`] naming the catalog preset the caller runs under, as a
/// tool-provider consumer does on every call.
async fn send_tool_call_with_preset(
    stream: &mut TcpStream,
    corr: u64,
    name: &str,
    mut arguments: Value,
    preset: Option<&str>,
) {
    if name == "bash" {
        arguments
            .as_object_mut()
            .unwrap()
            .entry("description")
            .or_insert_with(|| json!("Run the timing fixture"));
    }
    let mut body = json!({ "name": name, "preset":"head", "arguments": arguments });
    if let Some(preset) = preset {
        body["preset"] = json!(preset);
    }
    send_frame(
        stream,
        Frame::build(
            FrameType::Request,
            Flags::new(false, Priority::Interactive, false),
            ROUTE_CHANNEL,
            1,
            corr,
            serde_json::to_vec(&body).expect("tool call body"),
        )
        .expect("tool call frame"),
    )
    .await;
}

fn tool_response_text(frame: &Frame) -> String {
    let body: Value = serde_json::from_slice(&frame.body).expect("tool result body");
    body["content"][0]["text"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

async fn send_frame(stream: &mut TcpStream, frame: Frame) {
    crate::test_helpers::service_peer::observe_bind(stream, &frame);
    write_frame(stream, &frame).await.expect("write frame");
}

/// Reads frames until a non-push frame arrives, failing if none arrives
/// within `limit` of the call.
async fn read_non_push_frame(stream: &mut TcpStream, limit: Duration, label: &str) -> Frame {
    let deadline = Instant::now() + limit;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(!remaining.is_zero(), "no {label} within {limit:?}");
        let frame = tokio::time::timeout(
            remaining,
            crate::test_helpers::service_peer::read_service_frame(stream),
        )
        .await
        .unwrap_or_else(|_| panic!("no {label} within {limit:?}"))
        .expect("read frame")
        .unwrap_or_else(|| panic!("EOF waiting for {label}"));
        if frame.header.ty != FrameType::Push {
            return frame;
        }
    }
}

async fn read_tool_response(stream: &mut TcpStream, corr: u64, limit: Duration) -> Frame {
    let frame = read_non_push_frame(stream, limit, "tool response").await;
    assert_eq!(
        frame.header.ty,
        FrameType::Response,
        "tool response frame type"
    );
    assert_eq!(frame.header.channel, ROUTE_CHANNEL, "tool response channel");
    assert_eq!(frame.header.corr, corr, "tool response corr");
    frame
}

fn tool_response_json(frame: &Frame) -> Value {
    let body: Value = serde_json::from_slice(&frame.body).expect("tool result body");
    let structured = &body["structuredContent"];
    assert!(
        structured.is_object(),
        "tool response missing structuredContent envelope: {body}"
    );
    structured.clone()
}

fn tool_result_is_error(frame: &Frame) -> bool {
    let body: Value = serde_json::from_slice(&frame.body).expect("tool result body");
    body["isError"].as_bool().unwrap_or(false)
}

fn frame_body(frame: &Frame) -> String {
    String::from_utf8_lossy(&frame.body).into_owned()
}

fn extract_task_id(frame: &Frame) -> String {
    if let Some(task_id) = tool_response_json(frame)
        .get("task_id")
        .and_then(Value::as_str)
    {
        return task_id.to_string();
    }
    // Some launch replies carry the id only in the rendered text.
    let body: Value = serde_json::from_slice(&frame.body).expect("tool result body");
    let text = body["content"][0]["text"].as_str().unwrap_or_default();
    let start = text
        .find("bash-")
        .unwrap_or_else(|| panic!("no task_id in tool response: {}", frame_body(frame)));
    let tail = &text[start..];
    let end = tail
        .find(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '-'))
        .unwrap_or(tail.len());
    tail[..end].to_string()
}

fn control_flags() -> Flags {
    Flags::new(false, Priority::Passive, false)
}

// pidfd readiness observes the direct wrapper's exit without polling the registry,
// which would itself advance completion and hide a slow observation path.
#[cfg(target_os = "linux")]
fn a02_exit_to_reply_samples(enforce_cadence: bool) {
    run_subc(|mut h| async move {
        use std::os::fd::{AsRawFd, FromRawFd};
        send_tool_call(
            &mut h.stream,
            900,
            "bash",
            json!({"command": "true", "wait": true}),
        )
        .await;
        let warmup = read_tool_response(&mut h.stream, 900, Duration::from_secs(10)).await;
        assert!(
            !tool_result_is_error(&warmup),
            "warmup: {}",
            frame_body(&warmup)
        );
        let mut samples = Vec::new();
        for (i, gap_ms) in [37, 137, 239, 61, 311, 173, 19, 277, 103, 353, 211, 83]
            .into_iter()
            .enumerate()
        {
            tokio::time::sleep(Duration::from_millis(gap_ms)).await;
            let pidfile = h.project.path().join(format!("wrapper-{i}.pid"));
            let armed = h.project.path().join(format!("wrapper-{i}.armed"));
            let observer_file = pidfile.clone();
            let observer_armed = armed.clone();
            let observer_tasks = session_tasks_dir(&h.runner_task_storage(), SESSION_ID);
            let observer = std::thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(15);
                let pid: u32 = loop {
                    if let Ok(text) = std::fs::read_to_string(&observer_file) {
                        if let Ok(pid) = text.trim().parse() {
                            break pid;
                        }
                    }
                    assert!(Instant::now() < deadline, "wrapper pid never appeared");
                    std::thread::sleep(Duration::from_millis(1));
                };
                loop {
                    let registered = std::fs::read_dir(&observer_tasks)
                        .unwrap()
                        .filter_map(Result::ok)
                        .any(|entry| {
                            let id = entry.file_name().to_string_lossy().into_owned();
                            resolve_task_layout(&observer_tasks, &id)
                                .ok()
                                .and_then(|layout| read_task_at(&layout).ok())
                                .is_some_and(|metadata| metadata.child_pid == Some(pid))
                        });
                    if registered {
                        break;
                    }
                    assert!(
                        Instant::now() < deadline,
                        "observed pid was not registered as direct wrapper child"
                    );
                    std::thread::sleep(Duration::from_millis(1));
                }
                let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
                assert!(fd >= 0, "pidfd_open: {}", std::io::Error::last_os_error());
                let file = unsafe { std::fs::File::from_raw_fd(fd as i32) };
                // A slow observer must not miss the exit it is timing.
                std::fs::write(observer_armed, "").unwrap();
                let mut event = libc::pollfd {
                    fd: file.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                let ready = unsafe { libc::poll(&mut event, 1, 10_000) };
                let exited = Instant::now();
                assert_eq!(ready, 1, "pidfd did not become ready");
                assert_ne!(event.revents & libc::POLLIN, 0, "not an exit event");
                (pid, exited)
            });
            let command = format!(
                "printf '%s' \"$PPID\" > {}; sleep 0.1; while [ ! -e {} ]; do sleep 0.01; done; printf audit-ok",
                shell_quote(&pidfile),
                shell_quote(&armed)
            );
            let corr = 901 + i as u64;
            send_tool_call(
                &mut h.stream,
                corr,
                "bash",
                json!({"command": command, "wait": true}),
            )
            .await;
            let reply = read_tool_response(&mut h.stream, corr, Duration::from_secs(10)).await;
            let replied = Instant::now();
            let (pid, exited) = observer.join().expect("exit observer");
            assert!(
                !tool_result_is_error(&reply),
                "reply: {}",
                frame_body(&reply)
            );
            assert!(
                tool_response_text(&reply).contains("audit-ok"),
                "wrong output: {}",
                frame_body(&reply)
            );
            assert!(replied >= exited, "response preceded actual child exit");
            let lag = replied.duration_since(exited).as_secs_f64() * 1000.0;
            samples.push(lag);
            println!(
                "A02_SAMPLE n={} phase_gap_ms={} wrapper_pid={} child_exit_to_reply_ms={:.3}",
                i + 1,
                gap_ms,
                pid,
                lag
            );
        }
        samples.sort_by(f64::total_cmp);
        let mean = samples.iter().sum::<f64>() / samples.len() as f64;
        let median = (samples[5] + samples[6]) / 2.0;
        println!("A02_SUMMARY samples={} min_ms={:.3} p50_ms={:.3} p95_ms={:.3} max_ms={:.3} mean_ms={:.3}", samples.len(), samples[0], median, samples[11], samples[11], mean);
        if enforce_cadence {
            // The sample median tolerates scheduling noise while distinguishing
            // the 100 ms observer from phase-dependent 500 ms watchdog polling.
            assert!(
                median < 170.0,
                "quiet child exits still wait for watchdog: p50={median:.3}ms"
            );
        }
        h
    });
}

#[cfg(target_os = "linux")]
#[test]
fn a02_subc_piped_exit_observation_cadence() {
    a02_exit_to_reply_samples(true);
}
