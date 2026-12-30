//! The line that a command gets when its program found no login because the
//! sandbox closes them, from the exit marker to the completion.

use super::test_support::lifecycle_running_fixture;
use super::*;
use crate::bash_background::closed_login::{
    places::AtLaunch, ClosedLogins, EscapeAdvice, MissedLogin, TEST_HOME, WAY_OUT,
};
use crate::bash_background::persistence::{read_task, write_task};
use crate::bash_background::sandbox_refusal::{Enforced, Found};
use aft_db::login_files::LoginProgram;

const MESSAGE: &str = "npm error code ENEEDAUTH\n";
const LINE: &str = "AFT's sandbox keeps the person's saved logins closed to this shell, so `npm` finds none, even if they are logged in.";

#[test]
fn closed_login_path_requires_a_diagnostic_for_a_place_that_stayed_closed() {
    let _home = home(true);
    // The temporary folder can stand under a short name on Windows, and a home
    // folder doesn't.
    let home = crate::policy_path::policy_path(_home.path());
    let path = home.join(".npmrc");
    let login = path.to_str().unwrap();
    let registry = BgTaskRegistry::default();
    let dir = tempfile::tempdir().unwrap();
    let task = lifecycle_running_fixture(&registry, &dir);
    let mut metadata = task.lock_state().unwrap().metadata.clone();
    metadata.closed_logins = Some(ClosedLogins {
        places: Some(AtLaunch::diagnostic_fixture(home)),
        ..ClosedLogins::default()
    });
    let buffer = BgBuffer::registered(&task.paths, BgMode::Pipes);
    let closed = Enforced::default();
    let opened = Enforced {
        open_reads: vec![login.to_owned()],
        ..Enforced::default()
    };
    for (diagnostic, expected) in [
        (
            "warning: failed to load config: open PATH: operation not permitted",
            true,
        ),
        ("open PATH: permission denied", true),
        ("stat PATH: no such file or directory", true),
        (
            "error: read PATH: Operation not permitted (os error 1)",
            true,
        ),
        ("error: read PATH: Permission denied (os error 13)", true),
        (
            "error: read PATH: No such file or directory (os error 2)",
            true,
        ),
        ("EPERM: operation not permitted, open 'PATH'", true),
        ("EACCES: permission denied, open 'PATH'", true),
        ("ENOENT: no such file or directory, open 'PATH'", true),
        (
            "Error: ENOENT: no such file or directory, scandir 'PATH'",
            true,
        ),
        ("ENOENT: no such file or directory, stat 'PATH'", true),
        ("ENOENT: no such file or directory, mkdir 'PATH'", true),
        (
            "PermissionError: [Errno 1] Operation not permitted: 'PATH'",
            true,
        ),
        (
            "The manual mentions permission denied when discussing PATH.",
            false,
        ),
        ("loading login file PATH", false),
        ("open PATH\noperation not permitted", false),
        ("read PATH: Permission denied (os error 2)", false),
        ("EPERM: permission denied, open 'PATH'", false),
    ] {
        let text = diagnostic.replace("PATH", login);
        std::fs::write(&task.paths.stderr, &text).unwrap();
        let missed = Found::search(&metadata, Some(1), &buffer, &closed).login;
        assert_eq!(
            missed,
            expected.then(|| MissedLogin::Place {
                place: "~/.npmrc".into(),
                escape_advice: EscapeAdvice::default(),
            }),
            "{text}"
        );
        assert!(
            Found::search(&metadata, Some(1), &buffer, &opened)
                .login
                .is_none(),
            "{text}"
        );
    }
}

/// A home folder on this thread, with or without npm's login file.
fn home(login: bool) -> tempfile::TempDir {
    let home = tempfile::tempdir().unwrap();
    if login {
        std::fs::write(home.path().join(".npmrc"), "").unwrap();
    }
    TEST_HOME.with(|slot| slot.replace(Some(home.path().to_path_buf())));
    home
}

#[test]
fn a_closed_login_adds_its_line_once_to_the_completion() {
    let closed = |can_ask| {
        Some(ClosedLogins {
            escape_advice: EscapeAdvice::from_schema(can_ask, Some(can_ask)),
            ..ClosedLogins::default()
        })
    };
    for (closed, code, login, expected) in [
        (closed(true), 1, true, Some(true)),
        (closed(false), 1, true, Some(false)),
        (closed(true), 0, true, None),
        (closed(true), 1, false, None),
        (None, 1, true, None),
    ] {
        let label = format!("closed={closed:?} exit={code} login={login}");
        let _home = home(login);
        let registry = BgTaskRegistry::default();
        let dir = tempfile::tempdir().unwrap();
        let task = lifecycle_running_fixture(&registry, &dir);
        std::fs::write(&task.paths.stderr, MESSAGE).unwrap();
        {
            let mut state = task.lock_state().unwrap();
            state.metadata.closed_logins = closed;
            state.metadata.notify_on_completion = true;
            write_task(&task.paths.json, &state.metadata).unwrap();
        }
        registry
            .finalize_from_marker(&task, ExitMarker::Code(code), None)
            .unwrap();
        let first = registry.completion_snapshot_for_task(&task).unwrap();
        let second = registry.completion_snapshot_for_task(&task).unwrap();
        for text in [first, second].map(|completion| completion.output_preview) {
            assert_eq!(
                text.matches(LINE).count(),
                usize::from(expected.is_some()),
                "{label}: {text}"
            );
            assert_eq!(
                text.contains(&format!("{LINE} {WAY_OUT}")),
                expected == Some(true),
                "{label}: {text}"
            );
        }
        let expected = expected.map(|can_ask| MissedLogin::Program {
            program: LoginProgram::Npm,
            escape_advice: EscapeAdvice::from_schema(can_ask, Some(can_ask)),
        });
        let saved = read_task(&task.paths.json).unwrap();
        assert_eq!(saved.missed_login, expected, "{label}");
        assert_eq!(
            task.snapshot(0).missed_login,
            expected,
            "{label}: bash_status would disagree with the completion"
        );
    }
}

/// Each line needs its own cause. A command can meet both.
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn a_result_gets_both_lines_only_when_both_causes_are_shown() {
    use crate::bash_background::app_launch_block;
    let _home = home(true);
    let registry = BgTaskRegistry::default();
    let dir = tempfile::tempdir().unwrap();
    let task = lifecycle_running_fixture(&registry, &dir);
    let mut metadata = task.lock_state().unwrap().metadata.clone();
    metadata.app_launch_denied = true;
    metadata.closed_logins = Some(ClosedLogins::default());
    let open = app_launch_block::SAMPLE;
    for (output, app_launch, login) in [
        (MESSAGE.to_owned(), false, true),
        (open.to_owned(), true, false),
        (format!("{open}{MESSAGE}"), true, true),
        ("error: something else\n".to_owned(), false, false),
    ] {
        std::fs::write(&task.paths.stderr, &output).unwrap();
        let ended = scope_runtime::replay_terminal_metadata(
            metadata.clone(),
            &task.paths,
            ExitMarker::Code(1),
            None,
            None,
        );
        assert_eq!(
            (ended.app_launch_blocked, ended.missed_login.is_some()),
            (app_launch, login),
            "{output}"
        );
        let mut text = String::from("output");
        completion_preview::append_ending_notices(&ended, &mut text, None);
        assert_eq!(text.contains(app_launch_block::NOTICE), app_launch);
        assert_eq!(text.contains(LINE), login);
    }
}

/// Without bubblewrap a login file can stay open to the command. Then the
/// program's message has another cause.
#[test]
fn a_login_file_that_stayed_open_does_not_count() {
    let home = home(true);
    let registry = BgTaskRegistry::default();
    let dir = tempfile::tempdir().unwrap();
    let task = lifecycle_running_fixture(&registry, &dir);
    std::fs::write(&task.paths.stderr, MESSAGE).unwrap();
    let buffer = BgBuffer::registered(&task.paths, BgMode::Pipes);
    let mut metadata = task.lock_state().unwrap().metadata.clone();
    metadata.closed_logins = Some(ClosedLogins::default());
    let at = |name: &str| home.path().join(name).to_string_lossy().into_owned();
    for (open, expected) in [
        (vec![], true),
        (vec![at(".npmrc")], false),
        (vec![at("")], false),
        (vec![at(".np"), at(".cargo")], true),
    ] {
        let enforced = Enforced {
            mounts: Some(false),
            open_reads: open,
            ..Enforced::default()
        };
        let found = Found::search(&metadata, Some(1), &buffer, &enforced);
        assert_eq!(found.login.is_some(), expected, "{enforced:?}");
    }
}

#[test]
fn a_closed_login_place_survives_replay_without_changing_raw_output() {
    let home = home(true);
    let registry = BgTaskRegistry::default();
    let dir = tempfile::tempdir().unwrap();
    let task = lifecycle_running_fixture(&registry, &dir);
    let login = home.path().join(".npmrc");
    let raw = "test complete\n";
    std::fs::write(&task.paths.stdout, raw).unwrap();
    {
        let mut state = task.lock_state().unwrap();
        state.metadata.closed_logins = Some(ClosedLogins {
            places: Some(AtLaunch::fixture(
                home.path().to_owned(),
                login.clone(),
                "~/.npmrc",
            )),
            ..ClosedLogins::default()
        });
        state.metadata.notify_on_completion = true;
        write_task(&task.paths.json, &state.metadata).unwrap();
    }
    let metadata = read_task(&task.paths.json).unwrap();
    let buffer = BgBuffer::registered(&task.paths, BgMode::Pipes);
    let opened = Enforced {
        open_reads: vec![login.to_string_lossy().into_owned()],
        ..Enforced::default()
    };
    assert_eq!(
        Found::search(&metadata, Some(0), &buffer, &opened).login,
        None
    );
    let mut refused = metadata.clone();
    refused.sandbox_native = true;
    std::fs::write(&task.paths.sandbox_unavailable, "sandbox_unavailable").unwrap();
    assert_eq!(
        Found::search(&refused, Some(1), &buffer, &Enforced::default()).login,
        None
    );
    std::fs::write(&task.paths.sandbox_unavailable, "").unwrap();

    let replayed = scope_runtime::replay_terminal_metadata(
        metadata,
        &task.paths,
        ExitMarker::Code(0),
        None,
        None,
    );
    let line = "AFT's sandbox keeps ~/.npmrc closed to this shell, so its files look as if they weren't there.";
    assert_eq!(
        replayed
            .missed_login
            .as_ref()
            .map(MissedLogin::notice)
            .as_deref(),
        Some(line)
    );

    registry
        .finalize_from_marker(&task, ExitMarker::Code(0), None)
        .unwrap();
    let completion = registry.completion_snapshot_for_task(&task).unwrap();
    assert_eq!(
        completion.output_preview.matches(line).count(),
        1,
        "{}",
        completion.output_preview
    );
    let saved = read_task(&task.paths.json).unwrap();
    assert_eq!(saved.missed_login, replayed.missed_login);
    assert_eq!(std::fs::read_to_string(&task.paths.stdout).unwrap(), raw);
    assert_eq!(task.snapshot(0).missed_login, saved.missed_login);
}
