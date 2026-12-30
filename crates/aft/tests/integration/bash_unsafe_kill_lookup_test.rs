use super::helpers::{user_config, AftProcess};
use serde_json::{json, Value};
use std::process::Command;
use std::time::{Duration, Instant};

fn configured(project: &std::path::Path) -> AftProcess {
    let mut aft = AftProcess::spawn();
    let configured = aft.send(
        &json!({
            "id": "configure", "command": "configure", "harness": "opencode",
            "project_root": project, "bash_permissions": false,
            "config": user_config(json!({
                "bash": {"background": true, "rewrite": false, "shell": "/bin/bash"},
                "sandbox": {"profile": {"head": "off"}},
                "indexes": {"trigram": false},
            })),
        })
        .to_string(),
    );
    assert_eq!(configured["success"], true, "{configured}");
    aft
}

fn bash(aft: &mut AftProcess, session: &str, id: &str, command: &str, background: bool) -> Value {
    aft.send(
        &json!({
            "id": id, "method": "bash", "session_id": session,
            "params": {"command": command, "background": background,
                "foreground_orchestrate": !background, "wait": !background, "compressed": false},
        })
        .to_string(),
    )
}

fn marked_pids(pattern: &str) -> Vec<u32> {
    let result = Command::new("/usr/bin/pgrep")
        .args(["-fx", "--", pattern])
        .output()
        .unwrap();
    assert!(matches!(result.status.code(), Some(0 | 1)), "{result:?}");
    String::from_utf8(result.stdout)
        .unwrap()
        .lines()
        .map(|pid| pid.parse().unwrap())
        .collect()
}

#[test]
fn unsafe_kill_lookup_refuses_foreign_task_but_allows_its_owner() {
    let project = tempfile::tempdir().unwrap();
    let mut aft = configured(project.path());
    let nonce = tempfile::Builder::new()
        .prefix("aft_signal_fixture_")
        .rand_bytes(24)
        .tempfile_in(project.path())
        .unwrap();
    let marker = nonce.path().file_name().unwrap().to_str().unwrap();
    let target = format!("{marker} 30");
    let job = bash(
        &mut aft,
        "owner",
        "launch",
        &format!("printf '%s\\n' \"$$\" > child.pid; exec -a {marker} /bin/sleep 30"),
        true,
    );
    assert_eq!(job["success"], true, "{job}");

    // The full argv must match only the child this test started. In particular,
    // neither the test runner nor a shell carrying this command is a match.
    let deadline = Instant::now() + Duration::from_secs(5);
    let pid = loop {
        if let Ok(text) = std::fs::read_to_string(project.path().join("child.pid")) {
            if let Ok(pid) = text.trim().parse::<u32>() {
                if marked_pids(&target) == [pid] {
                    break pid;
                }
            }
        }
        assert!(Instant::now() < deadline, "marked sleep did not start");
        std::thread::sleep(Duration::from_millis(10));
    };
    let command = format!("pkill -fx -- '{target}'");
    let started = Instant::now();
    let foreign = bash(&mut aft, "other", "foreign", &command, false);
    eprintln!(
        "Foreign-target preflight round trip: {:?}",
        started.elapsed()
    );
    assert_eq!(foreign["code"], "unsafe_kill_refused", "{foreign}");
    assert!(
        foreign["message"]
            .as_str()
            .unwrap()
            .contains("a running command of another agent"),
        "{foreign}"
    );
    assert_eq!(marked_pids(&target), [pid]);

    let own = bash(&mut aft, "owner", "own", &command, false);
    assert_eq!(own["success"], true, "{own}");
    assert_eq!(own["exit_code"], 0, "{own}");
    let deadline = Instant::now() + Duration::from_secs(5);
    while !marked_pids(&target).is_empty() {
        assert!(Instant::now() < deadline, "own marked sleep still running");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn unsafe_kill_lookup_failure_leaves_command_runnable() {
    let project = tempfile::tempdir().unwrap();
    let mut aft = configured(project.path());
    // An invalid regular expression cannot select a process in either program.
    let reply = bash(
        &mut aft,
        "owner",
        "invalid-regex",
        "pkill -fx 'aft_invalid[' 2>/dev/null || printf 'ran normally'",
        false,
    );
    assert_eq!(reply["success"], true, "{reply}");
    assert_eq!(reply["exit_code"], 0, "{reply}");
    assert_eq!(
        reply["output"]
            .as_str()
            .and_then(|output| output.lines().next()),
        Some("ran normally"),
        "{reply}"
    );
}
