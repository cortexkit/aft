//! Outside writes the scan missed after the third scanner review: awk
//! programs read differently from the way awk reads them, descriptor
//! aliases hidden inside code a line runs, paths from input behind a
//! launcher, gawk's output options and indirect calls, writers whose
//! outputs sit next to an operand or in an option the tables skipped, and
//! descriptor numbers followed by an expansion. Also lines that asked
//! more than they needed to.
//!
//! `/usr` is the outside folder (see `scanner_review_one_tests`). No
//! command is run; the scan only reads the disk.

#![cfg(unix)]

use std::path::Path;

use super::review_twenty_four_tests::{reads_inside, unknown_cwd};
use super::scanner_review_one_tests::{assert_rows, project};
use super::PermissionAsk;

fn scanner(project: &Path) -> impl Fn(&str) -> Vec<PermissionAsk> + '_ {
    move |line: &str| super::scan::scan_with_project_root(line, project, project)
}

/// awk reads a `/` right after an `if`, `while` or `for` header as the
/// start of a regular expression, a `]` first in a bracket expression as
/// literal, `[:alpha:]` inside one as a class, and `getline / 1` as a
/// division, and a comment doesn't end the statement it follows. Read any
/// other way, a `#` or `"` in the program can hide a `print >` redirect.
/// What the scan can't settle (a `"` inside a regular expression, a string
/// or regular expression that doesn't end, a bracket without its opener)
/// asks for the exact command.
#[test]
fn awk_programs_are_read_the_way_awk_reads_them() {
    let (_temp, project) = project();
    let scan = scanner(&project);
    let rows = [
        (
            "if-header",
            "awk 'BEGIN { if (1) /#/; print > \"/usr/x\" }'",
        ),
        (
            "while-header",
            "awk 'BEGIN { while (0) /#/; print > \"/usr/x\" }'",
        ),
        (
            "for-header",
            "awk 'BEGIN { for (;0;) /#/; print > \"/usr/x\" }'",
        ),
        (
            "for-in-header",
            "awk 'BEGIN { for (k in a) /#/; print > \"/usr/x\" }'",
        ),
        ("literal-bracket", "awk '/[]/]#/ { print > \"/usr/x\" }' f"),
        ("negated-bracket", "awk '/[^]/]#/ { print > \"/usr/x\" }' f"),
        ("class", "awk '/[[:alpha:]/]#/ { print > \"/usr/x\" }' f"),
        ("getline", "awk 'BEGIN { getline / 1; print > \"/usr/x\" }'"),
        (
            "comment-after-comma",
            "awk 'BEGIN { print \"a\", # c\n\"b\" > \"/usr/x\" }'",
        ),
        // The shapes the review ran, with a `"` that opened a false string.
        (
            "if-quote",
            "awk 'BEGIN { if (1) /\"/; print > \"/usr/x\" }'",
        ),
        ("bracket-quote", "awk '/[]/]\"/ { print > \"/usr/x\" }' f"),
        // What the scan can't settle.
        ("quote-in-regex", "awk '/\"/ {print}' f"),
        ("unterminated-string", "awk 'BEGIN { print \"a }' f"),
        ("unterminated-regex", "awk '/a {print}' f"),
        ("unclosed-bracket", "awk '/[a/ {print}' f"),
        ("stray-parenthesis", "awk '{print $1)}' f"),
    ];
    assert_rows(&rows, &scan, unknown_cwd);
    let inside = [
        ("header-division", "awk '{ if (NF) n = $1 / 2 }' f"),
        ("subscript-division", "awk '{ x = a[1] / 2 }' f"),
        ("literal-bracket", "awk '/[]a]/ {print}' f"),
        ("class", "awk '/[[:digit:]]+/ {print}' f"),
        ("comment-regex", "awk '/^#/ {next} {print}' f"),
        (
            "getline-file",
            "awk 'BEGIN { while ((getline l < \"f\") > 0) n++ }'",
        ),
        ("if-print", "awk '{ if ($1 > 0) print }' f"),
    ];
    assert_rows(&inside, &scan, reads_inside);
}
