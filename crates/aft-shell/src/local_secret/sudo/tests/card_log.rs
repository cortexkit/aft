//! The log line for an approved sudo card after which sudo got no password.

use super::*;
use crate::local_secret::card_log::CardLog;
use crate::local_secret::refusal::Program;
use crate::logging::capture_log_lines;

const PASSWORD: &[u8] = b"invented-sudo-secret";

/// Prints the prompt that `spawn` chose, then waits for the password. The pause
/// lets the monitor read the prompt before the test asks it to finish.
const ASKS: &str = "printf '%s' \"$SUDO_PROMPT\" >&2\ncat > /dev/null\nsleep 0.3\n";

struct Call {
    launch: Handoff,
    authorization: Arc<crate::local_secret::approval::Authorization>,
    observation: Observation,
    _owner: tempfile::TempDir,
}

fn call(password: &[u8]) -> Call {
    let (mut launch, authorization, _owner) = handoff(password, fake_argv());
    let log = CardLog::new(Program::Sudo, None);
    log.set_request("el_sudo");
    launch.approved.set_card_log(log);
    Call {
        launch,
        authorization,
        observation: observation(),
        _owner,
    }
}

/// Runs `script` in place of sudo. Returns AFT's log lines and how often the
/// password was written.
fn run(call: Call, script: &str) -> (Vec<String>, usize) {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    let executable = root.path().join("sudo");
    std::fs::write(&executable, format!("#!/bin/sh\n{script}")).unwrap();
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
    let text = crate::local_secret::statement::quote_argv(&call.launch.argv).unwrap();
    let file = |name: &str| std::fs::File::create(root.path().join(name)).unwrap();
    let observer: Arc<dyn ProcessObserver> =
        Arc::new(FakeObserver(Mutex::new(Some(call.observation))));
    let (writes, lines) = capture_log_lines(|| {
        let started = execution::with_test_process(executable, observer, || {
            with_handoff(call.launch, || {
                name_task("bash-sudo");
                spawn(
                    &text,
                    root.path(),
                    root.path(),
                    file("out"),
                    file("err"),
                    true,
                )
            })
        })
        .unwrap();
        let Ok(child) = started else {
            return 0;
        };
        let mut child = child.unwrap();
        let _ = child.wait();
        let _ = finish_capture(child.id());
        execution::take_writes(child.id())
    });
    (lines, writes)
}

fn assert_line(lines: &[String], reason: &str, code: &str, task: &str) {
    let expected = format!(
        "INFO approval card gave nothing: reason={reason} code={code} kind=sudo request_id=el_sudo task_id={task}"
    );
    let cards = lines
        .iter()
        .filter(|line| line.contains("approval card gave nothing"))
        .collect::<Vec<_>>();
    assert_eq!(cards, [&expected]);
    for line in lines {
        for secret in ["invented", "/usr/bin/sudo", "install"] {
            assert!(!line.contains(secret), "{line}");
        }
    }
}

#[test]
fn a_delivered_password_writes_no_line() {
    let (lines, writes) = run(call(PASSWORD), ASKS);
    assert_eq!(writes, 1);
    assert!(
        !lines.iter().any(|line| line.contains("approval card")),
        "{lines:?}"
    );
}

#[test]
fn a_failed_process_check_is_logged() {
    let mut call = call(PASSWORD);
    call.observation.children = true;
    let (lines, writes) = run(call, ASKS);
    assert_eq!(writes, 0);
    assert_line(&lines, "process_unverified", "sudo_unverified", "bash-sudo");
}

#[test]
fn a_password_that_cannot_be_hidden_is_logged() {
    let call = call(PASSWORD);
    call.launch.registry.set_local_secret_scrubbing(false);
    let (lines, writes) = run(call, ASKS);
    assert_eq!(writes, 0);
    assert_line(&lines, "not_maskable", "secret_not_maskable", "bash-sudo");
}

#[test]
fn a_password_that_sudo_could_not_read_is_logged() {
    let (lines, writes) = run(call(b"invented\nsecond line"), ASKS);
    assert_eq!(writes, 0);
    assert_line(
        &lines,
        "typed_text_unusable",
        "secret_not_delivered",
        "bash-sudo",
    );
}

#[test]
fn a_password_that_sudo_does_not_take_is_logged() {
    let script = "exec 0<&-\nprintf '%s' \"$SUDO_PROMPT\" >&2\nsleep 0.3\n";
    // The write fails once nobody holds the pipe's other end. A program that
    // another test is just starting holds a copy until its exec.
    let (lines, _) = (0..5)
        .map(|_| run(call(PASSWORD), script))
        .find(|(_, writes)| *writes == 0)
        .expect("the password never met a closed pipe");
    assert_line(
        &lines,
        "handoff_failed",
        "secret_handoff_failed",
        "bash-sudo",
    );
}

#[test]
fn sudo_that_needs_a_terminal_is_logged() {
    let script = "echo 'sudo: a terminal is required to read the password' >&2\nsleep 0.3\n";
    let (lines, writes) = run(call(PASSWORD), script);
    assert_eq!(writes, 0);
    assert_line(
        &lines,
        "terminal_required",
        "sudo_requires_terminal",
        "bash-sudo",
    );
}

#[test]
fn sudo_that_never_asks_is_logged() {
    let (lines, writes) = run(call(PASSWORD), "exit 0\n");
    assert_eq!(writes, 0);
    assert_line(&lines, "not_asked_for", "none", "bash-sudo");
}

#[test]
fn a_scope_that_ends_before_sudo_starts_is_logged() {
    let call = call(PASSWORD);
    call.authorization.revoke();
    let (lines, writes) = run(call, ASKS);
    assert_eq!(writes, 0);
    assert_line(&lines, "scope_ended", "secret_asker_ended", "bash-sudo");
}

#[test]
fn sudo_that_never_starts_is_logged() {
    let call = call(PASSWORD);
    let (result, lines) = capture_log_lines(|| with_handoff(call.launch, || ()));
    assert!(result.is_err());
    assert_line(&lines, "start_failed", "sudo_not_started", "none");
}
