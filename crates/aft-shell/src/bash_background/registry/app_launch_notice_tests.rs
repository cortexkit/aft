//! The line that a command gets when the sandbox kept it from opening
//! something, from the exit marker to the completion.

use super::test_support::lifecycle_running_fixture;
use super::*;
use crate::bash_background::app_launch_block::{NOTICE, SAMPLE};
use crate::bash_background::persistence::{read_task, write_task};
use crate::bash_background::sandbox_refusal::{Enforced, Found};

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
    const LINE: &str = "This command names a saved key, so it ran in a closed sandbox that may write in fewer places than other commands: mainly the project's folder and its own temporary folder.";
    for (confined, code, output, expected) in [
        (true, 1, "touch: /outside/file: Permission denied\n", true),
        (
            true,
            1,
            "ssh: connect to host host.test port 22: Permission denied\n",
            false,
        ),
        (true, 0, "touch: /outside/file: Permission denied\n", false),
        (false, 1, "touch: /outside/file: Permission denied\n", false),
    ] {
        let registry = BgTaskRegistry::default();
        let dir = tempfile::tempdir().unwrap();
        let task = lifecycle_running_fixture(&registry, &dir);
        std::fs::write(&task.paths.stderr, output).unwrap();
        {
            let mut state = task.lock_state().unwrap();
            state.metadata.sandbox_confines_saved_keys = confined;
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
