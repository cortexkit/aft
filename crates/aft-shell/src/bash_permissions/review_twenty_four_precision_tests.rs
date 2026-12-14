//! Directory state a line inherits, and `popd` on an empty stack.
//!
//! An inherited `CDPATH` makes bash look for a relative `cd` operand in its
//! folders first; a symlink in the project can lead a later `..` out of it;
//! and a `popd` after a failed `pushd` fails and stays where it was.

use std::path::Path;

use super::redirect_args_tests::{scan, unreadable, PROJECT};
use super::review_twenty_four_tests::{asks_for_outside, failures, reads_inside, unknown_cwd};

/// Scans `line` in `project` for a bash that may (`cdpath`) search CDPATH.
fn scan_with(line: &str, project: &Path, cdpath: bool) -> Vec<super::PermissionAsk> {
    super::scan::scan_in_launch_shell(
        line,
        project,
        project,
        None,
        Some(super::scan::LaunchSyntax::Posix(
            super::indirect::ShellSyntax::Bash,
        )),
        super::executable_case::ExecutableNames::EXACT,
        None,
        cdpath,
    )
}

#[test]
fn an_inherited_cdpath_makes_a_relative_cd_unknown() {
    let with_cdpath = |line: &str| scan_with(line, Path::new(PROJECT), true);
    let rows = [
        ("E1", "cd other && x > w"),
        ("E3", "cd other && rm -r x"),
        ("pushd", "pushd other && x > w"),
        ("quoted", "cd 'other' && x > w"),
    ];
    let wrong = failures(&rows, with_cdpath, asks_for_outside);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    // Bash doesn't search CDPATH for these.
    for line in [
        "cd ./sub && x > w",
        "cd .. && x > project/w",
        "cd /workspace/project/sub && x > w",
    ] {
        let asks = with_cdpath(line);
        assert!(
            !unknown_cwd(&asks) && !unreadable(&asks),
            "{line:?}: {asks:?}"
        );
    }
    // Without CDPATH the scan follows the folder as before.
    assert!(reads_inside(&scan("cd sub && x > w")));
    // A launcher that sets CDPATH for a nested shell.
    for line in [
        "env CDPATH=.. bash -c 'cd other && x > w'",
        "CDPATH=.. bash -c 'cd other && x > w'",
    ] {
        let asks = scan(line);
        assert!(asks_for_outside(&asks), "{line:?}: {asks:?}");
    }
}

/// The directory a script runs in comes from the same `cd`.
#[test]
fn an_inherited_cdpath_makes_the_directory_of_a_script_unknown() {
    let temp = tempfile::tempdir().unwrap();
    let project = std::fs::canonicalize(temp.path()).unwrap();
    std::fs::create_dir_all(project.join("sub")).unwrap();
    std::fs::write(project.join("sub/run.sh"), "true\n").unwrap();
    let line = "cd sub && bash ./run.sh";
    let asks = scan_with(line, &project, false);
    assert!(!unreadable(&asks) && !unknown_cwd(&asks), "{asks:?}");
    let asks = scan_with(line, &project, true);
    assert!(unreadable(&asks) || unknown_cwd(&asks), "{asks:?}");
}

/// `x > lnk/../w` with `lnk -> ../other`: the kernel resolves `lnk` first,
/// so the `..` leaves `other`, not the project.
#[cfg(unix)]
#[test]
fn a_symlink_before_dot_dot_is_followed_for_a_missing_file() {
    let temp = tempfile::tempdir().unwrap();
    let base = std::fs::canonicalize(temp.path()).unwrap();
    let project = base.join("workspace/project");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::create_dir_all(base.join("workspace/other")).unwrap();
    std::os::unix::fs::symlink("../other", project.join("lnk")).unwrap();
    for (word, expected) in [
        ("lnk/../w", base.join("workspace/w")),
        ("lnk/../../w", base.join("w")),
        ("lnk/new/../w", base.join("workspace/other/w")),
        ("sub/../w", project.join("w")),
    ] {
        let target = super::scan::path_target_for_tests(word, &project);
        assert_eq!(target, Some(expected), "{word}");
    }
}

/// The bash tool starts a new shell for each line, so its `pushd` stack
/// starts empty: after a failed `pushd`, `popd` fails too and the shell
/// stays where it was.
#[test]
fn popd_on_an_empty_stack_keeps_the_directory() {
    let temp = tempfile::tempdir().unwrap();
    let project = std::fs::canonicalize(temp.path()).unwrap();
    std::fs::create_dir_all(project.join("sub")).unwrap();
    let in_project = |line: &str| super::scan::scan_with_project_root(line, &project, &project);
    for line in [
        "pushd sub; make; popd; echo x > out",
        "popd; x > w",
        "pushd sub && popd && popd; x > w",
    ] {
        let asks = in_project(line);
        assert!(
            !unknown_cwd(&asks) && !unreadable(&asks),
            "{line:?}: {asks:?}"
        );
    }
    // A function body may run with directories pushed by its caller, and
    // a sourced file may push its own.
    for line in [
        "f() { popd; x > w; }; f",
        "pushd sub; source ./rc; popd; x > w",
    ] {
        let asks = in_project(line);
        assert!(
            unknown_cwd(&asks) || unreadable(&asks),
            "{line:?}: {asks:?}"
        );
    }
}
