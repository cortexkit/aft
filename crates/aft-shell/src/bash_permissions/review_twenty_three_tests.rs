//! Directory changes in child shells, and directory changes that fail.
//!
//! Bash runs a subshell, a command or process substitution, each pipeline
//! stage and a job started with `&` in a child process, so a `cd` there
//! never moves the shell that runs the rest of the line. A `cd` that fails
//! (a missing folder, too many operands) leaves the directory unchanged, and
//! after `;` the line goes on. In every row that expects a folder ask,
//! bash 5.2 run from `/workspace/project` writes `/workspace/w` or
//! `/workspace/victim`, so the line must ask for that folder.

use super::redirect_args_tests::{scan, unreadable};
use super::{scan::UNKNOWN_CWD_PERMISSION_REASON, PermissionAsk, PermissionKind};

fn unknown_cwd(asks: &[PermissionAsk]) -> bool {
    asks.iter()
        .any(|ask| ask.reason.as_deref() == Some(UNKNOWN_CWD_PERMISSION_REASON))
}

/// Compares component by component, so Windows separators match too.
fn reports(asks: &[PermissionAsk], tail: &str) -> bool {
    asks.iter()
        .filter(|ask| ask.kind == PermissionKind::ExternalDirectory)
        .flat_map(|ask| ask.targets.iter())
        .any(|target| target.path.ends_with(tail))
}

fn outside(asks: &[PermissionAsk]) -> bool {
    !unreadable(asks) && (reports(asks, "workspace/w") || reports(asks, "workspace/victim"))
}

/// Lines whose check gives a wrong answer, with what it gave, so a failure
/// names every row at once.
fn failures<'a>(rows: &[(&'a str, &'a str)], ok: impl Fn(&[PermissionAsk]) -> bool) -> Vec<String> {
    rows.iter()
        .filter_map(|(id, line)| {
            let asks = scan(line);
            (!ok(&asks)).then(|| format!("{id} {line:?}: {asks:?}"))
        })
        .collect()
}

#[test]
fn a_directory_change_in_a_child_shell_stays_there() {
    let rows = [
        ("C14", "command cd sub | true; x > ../w"),
        ("C15", "cd sub | true; x > ../w"),
        ("C16", "command cd sub & x > ../w"),
        ("C17", "(command cd sub); x > ../w"),
        ("C18", "y=$(command cd sub); x > ../w"),
        ("C60", "(command cd sub); echo x > ../victim"),
        ("C61", "(cd sub); echo x > ../victim"),
        ("C62", "y=$(command cd sub); echo x > ../victim"),
        ("C63", "y=$(cd sub); echo x > ../victim"),
        ("C64", "command cd sub | true; echo x > ../victim"),
        ("C65", "cd sub | true; echo x > ../victim"),
        ("C66", "command cd sub & echo x > ../victim"),
        ("C67", "cd sub & echo x > ../victim"),
        ("C68", "{ command cd sub; } | true; echo x > ../victim"),
        ("C69", "true | command cd sub; echo x > ../victim"),
        ("C71", "(command command cd sub); echo x > ../victim"),
        ("C72", "(command cd sub) && echo x > ../victim"),
        ("C74", "if (command cd sub); then echo x > ../victim; fi"),
        ("C75", "( command cd sub; ); echo x > ../victim"),
        ("C76", "command cd sub |& true; echo x > ../victim"),
        // Other child shells and spellings.
        ("backticks", "y=`cd sub`; echo x > ../victim"),
        ("process", "cat <(cd sub); echo x > ../victim"),
        ("pushd", "(pushd /workspace/project/sub); x > ../w"),
        ("and-job", "cd sub && x & echo x > ../victim"),
        ("middle-stage", "true | cd sub | true; x > ../w"),
        ("in-and-list", "true && (cd sub) && x > ../w"),
        // Leaving the child shell restores the directory around it, not the
        // starting one.
        ("nested", "cd .. && { (cd project/sub); x > w; }"),
    ];
    let wrong = failures(&rows, outside);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn a_directory_change_that_may_fail_keeps_the_old_directory() {
    let rows = [
        ("C12", "command cd nonexist; x > ../w"),
        ("C13", "cd nonexist; x > ../w"),
        ("C37", "command cd sub inner; x > ../w"),
        ("C38", "cd sub inner; x > ../w"),
        ("newline", "cd nonexist\nx > ../w"),
        // A failure skips `a` and reaches what comes after the list.
        ("after-and", "cd nonexist && a; x > ../w"),
        ("after-or", "cd nonexist && a || x > ../w"),
        // A success of `a` skips the change and runs `x`.
        ("skipped", "a || cd sub && x > ../w"),
        ("handler", "cd nonexist || echo no; x > ../w"),
        ("handler-runs", "cd nonexist || x > ../w"),
        ("negated", "! cd nonexist; x > ../w"),
        ("chained", "cd sub && cd nonexist; x > ../../w"),
        ("file-arg", "cd nonexist; cat ../w"),
    ];
    let wrong = failures(&rows, outside);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Where a failure stops the commands that follow, or where bash stays in
/// the project, the line reads as before: no folder ask, no unknown
/// directory.
#[test]
fn lines_that_stay_inside_the_project_still_read() {
    let rows = [
        ("C83", "cd sub || exit; x > ../w"),
        ("C84", "cd sub && x > ../w"),
        ("exit-code", "cd sub || exit 1; x > ../w"),
        ("group", "cd sub || { echo no; exit 1; }; x > ../w"),
        ("and-chain", "cd sub && cd inner && x > ../../w"),
        ("command", "command cd sub && x > ../w"),
        // The child shell's `cd ..` never reaches `x`.
        ("C50", "command cd .. & x > w"),
        ("C51", "command cd .. | x > w"),
        ("subshell", "(cd ..); x > w"),
        // Too many operands: bash stays in the project.
        ("operands", "cd .. sub; x > w"),
        ("option-after", "cd .. -L; x > w"),
    ];
    let wrong = failures(&rows, |asks| {
        !unreadable(asks) && !unknown_cwd(asks) && !reports(asks, "workspace/w")
    });
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Lines that already asked for the folder bash writes keep that ask, and
/// `coproc` and a process substitution run as a command stay unreadable.
#[test]
fn clean_rows_keep_their_answer() {
    // The redirect is opened before the substitution runs.
    let rows = [
        ("C73", "echo \"$(command cd sub)\" > ../victim"),
        ("C79", "cat <(command cd sub) > ../victim"),
        ("C80", "echo `command cd sub` > ../victim"),
        ("C52", "command cd .. && x > w"),
        ("C53", "! command cd ..; x > w"),
        ("C54", "command cd -- ..; x > w"),
        ("C56", "command cd -L ..; x > w"),
        ("C70", "f() { command cd sub; }; (f); echo x > ../victim"),
    ];
    let wrong = failures(&rows, outside);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    for (id, line) in [
        ("C77", "coproc command cd sub; echo x > ../victim"),
        ("C78", "<(command cd sub); echo x > ../victim"),
    ] {
        assert!(unreadable(&scan(line)), "{id} {line:?}");
    }
}
