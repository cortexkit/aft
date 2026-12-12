//! Outside writes the scan missed after the first scanner review: writes
//! through a descriptor alias that reopen a file the line opened for
//! reading, per-process paths with an expansion, tool options that name or
//! hide the files a tool writes, and write targets the scan can't spell out.
//!
//! `/usr` is the outside folder (see `scanner_review_one_tests`). No
//! command is run; the scan only reads the disk.

#![cfg(unix)]

use std::path::{Path, PathBuf};

use super::redirect_args_tests::unreadable;
use super::review_twenty_four_tests::{reads_inside, unknown_cwd};
use super::scanner_review_one_tests::{assert_rows, project, targets, writes_usr};
use super::PermissionAsk;
use crate::access_policy::AccessOperation;

fn scanner(project: &Path) -> impl Fn(&str) -> Vec<PermissionAsk> + '_ {
    move |line: &str| super::scan::scan_with_project_root(line, project, project)
}

/// The line reads `/usr/x` and writes nothing outside.
fn reads_usr_x_only(asks: &[PermissionAsk]) -> bool {
    targets(asks).any(|target| target.path == Path::new("/usr/x"))
        && targets(asks).all(|target| target.operation == AccessOperation::Read)
        && !unknown_cwd(asks)
        && !unreadable(asks)
}

fn with_outside_link(project: &Path) -> PathBuf {
    let link = project.join("lnkf");
    std::os::unix::fs::symlink("/usr/aft-outside-file", &link).unwrap();
    link
}

/// On Linux, `/dev/stdin`, `/dev/stdout`, `/dev/stderr` and `/dev/fd/N`
/// lead to `/proc/self/fd/N`, and opening one opens the file behind that
/// descriptor again with the new mode: `echo x < f > /dev/stdin` truncates
/// and writes `f`. A line that writes to such an alias writes the files its
/// input redirects open.
#[test]
fn a_write_through_a_descriptor_alias_writes_the_input_files() {
    let (_temp, project) = project();
    with_outside_link(&project);
    let scan = scanner(&project);
    let rows = [
        ("stdin", "echo pwned < /usr/x > /dev/stdin"),
        ("fd3", "cat f 3</usr/x > /dev/fd/3"),
        ("stdout", "echo pwned 1</usr/x >/dev/stdout"),
        ("stderr", "true 2</usr/x 2>/dev/stderr"),
        ("cp", "cp f /dev/fd/3 3</usr/x"),
        ("tee", "echo pwned | tee /dev/fd/3 3</usr/x"),
        ("dd", "dd if=f of=/dev/stdin < /usr/x"),
        ("colon", ": < /usr/x > /dev/stdin"),
        ("append", "echo pwned < /usr/x >> /dev/fd/0"),
        ("exec", "exec 3</usr/x; echo pwned > /dev/fd/3"),
        ("pipe", "cat < /usr/x | tee /dev/stdin"),
        ("quoted", "echo pwned < /usr/x > /dev/'std'in"),
        ("nested", "bash -c 'echo pwned > /dev/stdin' < /usr/x"),
        ("nested-input", "bash -c 'cat < /usr/x' > /dev/stdin"),
        ("link", "echo pwned < lnkf > /dev/stdin"),
        ("cd", "cd /usr && echo pwned < f > /dev/stdin"),
    ];
    assert_rows(&rows, &scan, writes_usr);
    // An input file the scan can't spell out may be anywhere.
    let unknown = [("dynamic", "echo pwned < \"$f\" > /dev/stdin")];
    assert_rows(&unknown, &scan, unknown_cwd);
    // Without an input redirect the aliases are the tool's own pipes, and
    // without an alias an input redirect only reads.
    let reads = [
        ("operand", "cat /usr/x > /dev/stdout"),
        ("null", "cat < /usr/x > /dev/null"),
        ("plain", "cat < /usr/x > out"),
    ];
    assert_rows(&reads, &scan, reads_usr_x_only);
    assert_rows(&[("inside", "cat f > /dev/stdout")], &scan, reads_inside);
}
