//! The line that a command gets when the sandbox kept it from opening
//! something, from the exit marker to the completion.

use super::test_support::lifecycle_running_fixture;
use super::*;
use crate::bash_background::app_launch_block::{blocked, NOTICE, SAMPLE};
use crate::bash_background::persistence::{read_task, write_task};

fn occurrences(text: &str) -> usize {
    text.matches(NOTICE).count()
}

#[test]
fn a_refused_app_launch_adds_its_line_once_to_the_completion() {
    for (native, code, expected) in [(true, 1, true), (true, 0, false), (false, 1, false)] {
        let label = format!("native={native} exit={code}");
        let registry = BgTaskRegistry::default();
        let dir = tempfile::tempdir().unwrap();
        let task = lifecycle_running_fixture(&registry, &dir);
        std::fs::write(&task.paths.stderr, SAMPLE).unwrap();
        {
            let mut state = task.lock_state().unwrap();
            state.metadata.sandbox_native = native;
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
    metadata.sandbox_native = true;
    metadata.mode = BgMode::Pty;
    std::fs::write(&task.paths.pty, SAMPLE.replace('\n', "\r\n")).unwrap();
    let screen = BgBuffer::registered(&task.paths, BgMode::Pty);
    assert!(blocked(&metadata, &screen));
    let ended = scope_runtime::replay_terminal_metadata(
        metadata.clone(),
        &task.paths,
        ExitMarker::Code(1),
        None,
        None,
    );
    assert!(ended.app_launch_blocked);
    metadata.sandbox_native = false;
    assert!(!blocked(&metadata, &screen), "an unsandboxed command");
}
