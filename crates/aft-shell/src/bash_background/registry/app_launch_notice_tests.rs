//! The line that a command gets when the sandbox kept it from opening
//! something, from the exit marker to the completion.

use super::test_support::lifecycle_running_fixture;
use super::*;
use crate::bash_background::app_launch_block::{NOTICE, SAMPLE};
use crate::bash_background::persistence::{read_task, write_task};
use crate::bash_background::sandbox_refusal::{Enforced, Found};

mod windows_changes;

fn blocked(metadata: &PersistedTask, buffer: &BgBuffer, mounts: Option<bool>) -> bool {
    let enforced = Enforced {
        mounts,
        ..Enforced::default()
    };
    Found::search(metadata, Some(1), buffer, &enforced).app_launch
}

fn occurrences(text: &str) -> usize {
    text.matches(NOTICE).count()
}

#[test]
fn a_refused_app_launch_adds_its_line_once_to_the_completion() {
    for (denied, code, expected) in [(true, 1, true), (true, 0, false), (false, 1, false)] {
        let label = format!("denied={denied} exit={code}");
        let registry = BgTaskRegistry::default();
        let dir = tempfile::tempdir().unwrap();
        let task = lifecycle_running_fixture(&registry, &dir);
        std::fs::write(&task.paths.stderr, SAMPLE).unwrap();
        {
            let mut state = task.lock_state().unwrap();
            state.metadata.app_launch_denied = denied;
            state.metadata.notify_on_completion = true;
            write_task(&task.paths.json, &state.metadata).unwrap();
        }
        registry
            .finalize_from_marker(&task, ExitMarker::Code(code), None)
            .unwrap();
        let first = registry.completion_snapshot_for_task(&task).unwrap();
        let second = registry.completion_snapshot_for_task(&task).unwrap();
        for completion in [first, second] {
            assert_eq!(
                occurrences(&completion.output_preview),
                usize::from(expected),
                "{label}: {}",
                completion.output_preview
            );
        }
        let saved = read_task(&task.paths.json).unwrap();
        assert_eq!(saved.app_launch_blocked, expected, "{label}");
        assert_eq!(
            task.snapshot(0).app_launch_blocked,
            expected,
            "{label}: bash_status would disagree with the completion"
        );
    }
}

#[test]
fn a_terminal_screen_and_a_restarted_daemon_show_the_same_refusal() {
    let registry = BgTaskRegistry::default();
    let dir = tempfile::tempdir().unwrap();
    let task = lifecycle_running_fixture(&registry, &dir);
    let mut metadata = task.lock_state().unwrap().metadata.clone();
    metadata.app_launch_denied = true;
    metadata.mode = BgMode::Pty;
    std::fs::write(&task.paths.pty, SAMPLE.replace('\n', "\r\n")).unwrap();
    let screen = BgBuffer::registered(&task.paths, BgMode::Pty);
    assert!(blocked(&metadata, &screen, None));
    // Without bubblewrap nothing is hidden on Linux, so the message has
    // another cause.
    assert_eq!(
        blocked(&metadata, &screen, Some(false)),
        cfg!(target_os = "macos")
    );
    let ended = scope_runtime::replay_terminal_metadata(
        metadata.clone(),
        &task.paths,
        ExitMarker::Code(1),
        None,
        None,
    );
    assert!(ended.app_launch_blocked);
    metadata.app_launch_denied = false;
    assert!(
        !blocked(&metadata, &screen, None),
        "a command without the rule"
    );
}

#[test]
fn saved_key_write_notice_is_saved_and_shown_once_for_a_refused_write() {
    const LINE: &str = "This command ran in the closed sandbox, because its text names a saved key ({{ck-secret:…}}). There it can't read saved logins, and it can write only in the project, $TMPDIR and other allowed places.";
    for (confined, code, output, expected) in [
        (true, 1, "touch: /outside/file: Permission denied\n", true),
        (
            true,
            1,
            "cat: /outside/file: Operation not permitted\n",
            true,
        ),
        (true, 1, "C:\\outside\\file: Access is denied.\n", true),
        (
            true,
            1,
            "ssh: connect to host host.test port 22: Permission denied\n",
            false,
        ),
        (
            true,
            1,
            "git@example.test: Permission denied (publickey).\n",
            true,
        ),
        (true, 1, "file not found\n", false),
        // A later command of the script ended well.
        (true, 0, "touch: /outside/file: Permission denied\n", true),
        (true, 0, "done\n", false),
        (false, 0, "touch: /outside/file: Permission denied\n", false),
        (false, 1, "touch: /outside/file: Permission denied\n", false),
    ] {
        let registry = BgTaskRegistry::default();
        let dir = tempfile::tempdir().unwrap();
        let task = lifecycle_running_fixture(&registry, &dir);
        std::fs::write(&task.paths.stderr, output).unwrap();
        {
            let mut state = task.lock_state().unwrap();
            state.metadata.sandbox_confines_saved_keys = true;
            state.metadata.sandbox_saved_key_raised = confined;
            state.metadata.notify_on_completion = true;
            write_task(&task.paths.json, &state.metadata).unwrap();
        }
        registry
            .finalize_from_marker(&task, ExitMarker::Code(code), None)
            .unwrap();
        let completion = registry.completion_snapshot_for_task(&task).unwrap();
        assert_eq!(
            completion.output_preview.matches(LINE).count(),
            usize::from(expected)
        );
        assert_eq!(
            read_task(&task.paths.json).unwrap().saved_key_write_refused,
            expected
        );
        assert_eq!(task.snapshot(0).saved_key_write_refused, expected);
    }
}

const MSYS_CRASH: &str = concat!(
    r"sh.exe: *** fatal error - NtCreateDirectoryObject(\BaseNamedObjects\msys-2.0S5-1888ae32e00d56aa): 0xC0000022",
    "\r\n",
);

#[test]
fn windows_msys_refusal_requires_a_crash_in_the_windows_sandbox() {
    let registry = BgTaskRegistry::default();
    let dir = tempfile::tempdir().unwrap();
    let task = lifecycle_running_fixture(&registry, &dir);
    std::fs::write(&task.paths.stderr, MSYS_CRASH).unwrap();
    let mut metadata = task.lock_state().unwrap().metadata.clone();
    let buffer = BgBuffer::registered(&task.paths, BgMode::Pipes);
    let found = |metadata: &PersistedTask, code, windows| {
        Found::search_on_host(metadata, code, &buffer, &Enforced::default(), windows)
            .windows_msys_refusal
            .is_some()
    };

    metadata.sandbox_native = true;
    metadata.app_launch_denied = true;
    assert!(found(&metadata, Some(1), true));
    assert_eq!(
        Found::search(&metadata, Some(1), &buffer, &Enforced::default())
            .windows_msys_refusal
            .is_some(),
        cfg!(windows)
    );
    assert!(!found(&metadata, Some(1), false));
    assert!(
        found(&metadata, Some(0), true),
        "the last part of a chain can end well"
    );
    assert!(!found(&metadata, None, true));
    metadata.app_launch_denied = false;
    assert!(!found(&metadata, Some(1), true));
    metadata.app_launch_denied = true;
    metadata.sandbox_native = false;
    assert!(!found(&metadata, Some(1), true));
    metadata.sandbox_native = true;
    std::fs::write(&task.paths.sandbox_unavailable, "sandbox_unavailable").unwrap();
    assert!(!found(&metadata, Some(1), true));
}

#[test]
fn windows_msys_refusal_is_saved_and_shown_once_without_changing_the_capture() {
    use crate::bash_background::closed_login::{ClosedLogins, EscapeAdvice, TEST_HOME};

    const LINE: &str = "Git hooks and Git Bash can't start in the sandbox with this Git for Windows. They work from version 2.98.0 on.";
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join(".git-credentials"), "").unwrap();
    TEST_HOME.with(|slot| slot.replace(Some(home.path().to_path_buf())));
    let diagnostic = format!("{MSYS_CRASH}fatal: unable to get password from user\r\n");
    for (stdout, can_ask) in [(true, false), (false, true)] {
        let registry = BgTaskRegistry::default();
        let dir = tempfile::tempdir().unwrap();
        let task = lifecycle_running_fixture(&registry, &dir);
        let path = if stdout {
            &task.paths.stdout
        } else {
            &task.paths.stderr
        };
        std::fs::write(path, &diagnostic).unwrap();
        {
            let mut state = task.lock_state().unwrap();
            state.metadata.sandbox_native = true;
            state.metadata.app_launch_denied = true;
            state.metadata.closed_logins = Some(ClosedLogins {
                escape_advice: EscapeAdvice::from_schema(can_ask, Some(can_ask)),
                ..ClosedLogins::default()
            });
            let mut metadata =
                terminal_metadata_from_marker(state.metadata.clone(), ExitMarker::Code(1), None);
            let found = |windows| {
                Found::search_on_host(
                    &metadata,
                    metadata.exit_code,
                    &state.buffer,
                    &Enforced::default(),
                    windows,
                )
            };
            assert!(found(false).login.is_some());
            found(true).save(&mut metadata);
            write_task(&task.paths.json, &metadata).unwrap();
            state.metadata = metadata;
        }

        let expected = if can_ask {
            format!("{LINE} Ask to run this command outside the sandbox.")
        } else {
            LINE.to_owned()
        };
        let completion = registry.completion_snapshot_for_task(&task).unwrap();
        let notices: Vec<_> = completion
            .output_preview
            .lines()
            .filter(|line| line.starts_with(LINE))
            .collect();
        assert_eq!(notices, [expected.as_str()]);
        assert!(!completion.output_preview.contains("saved logins closed"));
        let saved = read_task(&task.paths.json).unwrap();
        assert!(saved.windows_msys_refusal.is_some());
        assert_eq!(
            task.snapshot(0).windows_msys_refusal,
            saved.windows_msys_refusal
        );
        assert_eq!(
            terminal_metadata_snapshot(saved.clone()).windows_msys_refusal,
            saved.windows_msys_refusal
        );
        assert_eq!(std::fs::read_to_string(path).unwrap(), diagnostic);
    }
}

#[test]
fn linux_namespace_refusal_requires_failed_local_bubblewrap_command() {
    let registry = BgTaskRegistry::default();
    let dir = tempfile::tempdir().unwrap();
    let task = lifecycle_running_fixture(&registry, &dir);
    std::fs::write(
        &task.paths.stderr,
        "unshare: unshare failed: No space left on device\n",
    )
    .unwrap();
    let mut metadata = task.lock_state().unwrap().metadata.clone();
    let buffer = BgBuffer::registered(&task.paths, BgMode::Pipes);
    let found = |metadata: &PersistedTask, code, mounts| {
        Found::search(
            metadata,
            code,
            &buffer,
            &Enforced {
                mounts,
                ..Enforced::default()
            },
        )
        .linux_namespace_refusal
        .is_some()
    };

    assert!(!found(&metadata, Some(1), Some(true)));
    metadata.sandbox_native = true;
    assert_eq!(
        found(&metadata, Some(1), Some(true)),
        cfg!(target_os = "linux")
    );
    assert!(!found(&metadata, Some(0), Some(true)));
    assert!(!found(&metadata, None, Some(true)));
    assert!(!found(&metadata, Some(1), Some(false)));
    assert!(!found(&metadata, Some(1), None));
    // A build prints more than AFT searches before it reaches the container step.
    let mut long = "Compiling another part\n".repeat(200_000);
    long.push_str("basil: fork/exec /proc/self/exe: no space left on device\n");
    std::fs::write(&task.paths.stderr, long).unwrap();
    assert_eq!(
        found(&metadata, Some(1), Some(true)),
        cfg!(target_os = "linux")
    );
    metadata.remote = Some(
        serde_json::from_value(serde_json::json!({
            "harness":"h", "session":"s", "stdout_len":0, "stderr_len":0,
            "cancel_requested":false, "explicit_runon":true,
        }))
        .unwrap(),
    );
    assert!(!found(&metadata, Some(1), Some(true)));
}

#[cfg(target_os = "linux")]
#[test]
fn linux_namespace_refusal_survives_reload_and_ends_the_completion_preview() {
    use crate::bash_background::closed_login::{ClosedLogins, EscapeAdvice};

    const LINE: &str = "The sandbox doesn't let a command create its own user namespace, which container builds need.";
    const DIAGNOSTIC: &str = "unshare: No space left on device\n";
    for (can_ask, program, ending) in [
        (false, "unshare", ""),
        (true, "unshare", " Ask to run this command outside the sandbox."),
        (true, "'/usr/bin/buildah'", " Start `buildah` by its name, without a path: the person is asked, and only it runs outside."),
    ] {
        let registry = BgTaskRegistry::default();
        let dir = tempfile::tempdir().unwrap();
        let task = lifecycle_running_fixture(&registry, &dir);
        std::fs::write(&task.paths.stdout, DIAGNOSTIC).unwrap();
        assert!(read_task(&task.paths.json).unwrap().linux_namespace_refusal.is_none());
        {
            let mut state = task.lock_state().unwrap();
            state.metadata.command = format!("{program} build .");
            state.metadata.sandbox_native = true;
            let mut closed = serde_json::to_value(ClosedLogins {
                escape_advice: EscapeAdvice::from_schema(can_ask, Some(can_ask)),
                ..ClosedLogins::default()
            }).unwrap();
            closed["places"] = serde_json::json!({
                "home": dir.path(), "targets": [], "ssh_config": false, "supplied_ssh_files": false,
                "programs": { "floor": {}, "calls": { "buildah": true }, "other_calls": [] },
            });
            state.metadata.closed_logins = Some(serde_json::from_value(closed).unwrap());
            let mut metadata = terminal_metadata_from_marker(state.metadata.clone(), ExitMarker::Code(1), None);
            let enforced = Enforced { mounts: Some(true), ..Enforced::default() };
            Found::search(&metadata, metadata.exit_code, &state.buffer, &enforced).save(&mut metadata);
            write_task(&task.paths.json, &metadata).unwrap();
            state.metadata = metadata;
        }

        let completion = registry.completion_snapshot_for_task(&task).unwrap();
        let expected = format!("{LINE}{ending}");
        assert!(completion.output_preview.trim_end().ends_with(&expected), "{}", completion.output_preview);
        assert_eq!(completion.output_preview.matches(LINE).count(), 1);
        let saved = read_task(&task.paths.json).unwrap();
        assert!(saved.linux_namespace_refusal.is_some());
        assert_eq!(terminal_metadata_snapshot(saved.clone()).linux_namespace_refusal, saved.linux_namespace_refusal);
        assert_eq!(std::fs::read_to_string(&task.paths.stdout).unwrap(), DIAGNOSTIC);
    }
}

#[test]
fn macos_exec_refusal_reports_only_a_failed_native_sandbox_diagnostic() {
    const PS: &str = "/bin/bash: line 1: /bin/ps: Operation not permitted\n";

    let registry = BgTaskRegistry::default();
    let dir = tempfile::tempdir().unwrap();
    let task = lifecycle_running_fixture(&registry, &dir);
    std::fs::write(&task.paths.stderr, PS).unwrap();
    let mut metadata = task.lock_state().unwrap().metadata.clone();
    metadata.sandbox_native = true;
    metadata.app_launch_denied = true;
    let buffer = BgBuffer::registered(&task.paths, BgMode::Pipes);
    let found = |metadata: &PersistedTask, code, buffer: &BgBuffer| {
        Found::search(metadata, code, buffer, &Enforced::default())
            .macos_exec_refusal
            .is_some()
    };

    assert_eq!(
        found(&metadata, Some(126), &buffer),
        cfg!(target_os = "macos")
    );
    assert!(!found(&metadata, Some(0), &buffer));
    assert!(!found(&metadata, None, &buffer));
    metadata.app_launch_denied = false;
    assert!(!found(&metadata, Some(126), &buffer));
    metadata.app_launch_denied = true;
    metadata.sandbox_native = false;
    assert!(!found(&metadata, Some(126), &buffer));
    metadata.sandbox_native = true;
    std::fs::write(&task.paths.sandbox_unavailable, "sandbox_unavailable").unwrap();
    assert!(!found(&metadata, Some(126), &buffer));
    std::fs::write(&task.paths.sandbox_unavailable, "").unwrap();

    std::fs::write(&task.paths.stdout, PS).unwrap();
    std::fs::write(
        &task.paths.stderr,
        "touch: /bin/ps: Operation not permitted\n",
    )
    .unwrap();
    assert!(!found(&metadata, Some(126), &buffer));

    std::fs::write(&task.paths.pty, PS).unwrap();
    let screen = BgBuffer::registered(&task.paths, BgMode::Pty);
    assert!(!found(&metadata, Some(126), &screen));
}

#[cfg(target_os = "macos")]
#[test]
fn macos_exec_refusal_appears_once_in_completion_and_leaves_raw_output_unchanged() {
    use crate::bash_background::closed_login::{ClosedLogins, EscapeAdvice};

    for (diagnostic, can_ask, expected) in [
        (
            "/bin/bash: line 1: /bin/ps: Operation not permitted\n",
            true,
            "The sandbox can't start /bin/ps on macOS. Ask to run this command outside the sandbox.",
        ),
        (
            "zsh:1: operation not permitted: /usr/bin/top\n",
            false,
            "The sandbox can't start /usr/bin/top on macOS.",
        ),
    ] {
        let registry = BgTaskRegistry::default();
        let dir = tempfile::tempdir().unwrap();
        let task = lifecycle_running_fixture(&registry, &dir);
        std::fs::write(&task.paths.stderr, diagnostic).unwrap();
        {
            let mut state = task.lock_state().unwrap();
            state.metadata.sandbox_native = true;
            state.metadata.app_launch_denied = true;
            state.metadata.closed_logins = Some(ClosedLogins {
                escape_advice: EscapeAdvice::from_schema(can_ask, Some(can_ask)),
                ..ClosedLogins::default()
            });
            state.metadata.notify_on_completion = true;
            write_task(&task.paths.json, &state.metadata).unwrap();
        }

        registry.finalize_from_marker(&task, ExitMarker::Code(126), None).unwrap();
        let completion = registry.completion_snapshot_for_task(&task).unwrap();
        let notices: Vec<_> = completion.output_preview.lines().filter(|line| line.starts_with("The sandbox can't start ")).collect();
        assert_eq!(notices, [expected]);
        let saved = read_task(&task.paths.json).unwrap();
        assert!(saved.macos_exec_refusal.is_some());
        assert_eq!(task.snapshot(0).macos_exec_refusal, saved.macos_exec_refusal);
        assert_eq!(std::fs::read_to_string(&task.paths.stderr).unwrap(), diagnostic);
        assert_eq!(std::fs::read_to_string(&task.paths.stdout).unwrap(), "");
    }
}
