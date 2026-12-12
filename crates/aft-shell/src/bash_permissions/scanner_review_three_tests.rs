//! Outside writes the scan missed after the second scanner review: sed's
//! own `w` commands, awk programs that redirect or run commands, `flock`'s
//! lock file, compressor options that hide or list the files they replace,
//! commands `xargs` runs on paths it reads from input, gawk's other ways to
//! edit in place, BSD `mktemp -t`, Apple's `patch`, abbreviated `cpio`
//! modes, and outputs and writers that were not modelled. Also lines that
//! asked about an input file through a descriptor alias that can't reach it.
//!
//! `/usr` is the outside folder (see `scanner_review_one_tests`). No
//! command is run; the scan only reads the disk.

#![cfg(unix)]

use std::path::Path;

use super::redirect_args_tests::unreadable;
use super::review_twenty_four_tests::{reads_inside, unknown_cwd};
use super::scanner_review_one_tests::{assert_rows, project, targets, writes_usr};
use super::PermissionAsk;

fn scanner(project: &Path) -> impl Fn(&str) -> Vec<PermissionAsk> + '_ {
    move |line: &str| super::scan::scan_with_project_root(line, project, project)
}

/// sed opens the file a `w` or `W` command names while it reads the
/// script, wherever the command sits: after an address or `!`, in a block,
/// after `;` or a newline, with or without a blank before the name.
#[test]
fn sed_write_commands_report_their_files() {
    let (_temp, project) = project();
    let scan = scanner(&project);
    let rows = [
        ("plain", "sed -n 'w /usr/x' f"),
        ("no-blank", "sed '1w/usr/x' f"),
        ("regex-address", "sed -n '/a/w /usr/x' f"),
        ("last-line", "sed -e '$W /usr/x' f"),
        ("negated", "sed -n '/a/!w /usr/x' f"),
        ("block", "sed -n '1{\nw /usr/x\n}' f"),
        ("after-semicolon", "sed -n 'p;w /usr/x' f"),
        ("second-expression", "sed -n -e p -e 'w /usr/x' f"),
        ("long-expression", "sed --expression='w /usr/x' f"),
        ("attached-expression", "sed -n '-ew /usr/x' f"),
        ("in-place", "sed -i -e 'w /usr/x' f"),
    ];
    assert_rows(&rows, &scan, writes_usr);
    // A name that runs into a separator, or a script the scan can't spell
    // out, can't be placed.
    let unknown = [
        ("substitute-flag", "sed 's/a/b/w /usr/x' f"),
        ("separator", "sed -n 'w /usr/x; p' f"),
        ("expansion", "sed -n \"w $out\" f"),
    ];
    assert_rows(&unknown, &scan, unreadable);
    let inside = [
        ("inside", "sed -n 'w out' f"),
        ("print", "sed -n p f"),
        ("letter-in-regex", "sed 's/w/x/' f"),
        ("own-output", "sed -n 'w /dev/stdout' f"),
    ];
    assert_rows(&inside, &scan, reads_inside);
}
