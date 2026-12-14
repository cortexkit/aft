//! `time --` must keep the current-shell check, a command's output is never
//! an integer, and ksh-family payloads are not read with Bash rules.

use super::{indirect::ShellSyntax, scan::scan_with_syntax_and_case};
use std::collections::HashSet;
use std::path::Path;

fn unreadable_in(line: &str, bounded: bool) -> bool {
    let cwd = Path::new("/workspace/project");
    let launch: HashSet<String> = ["PATH", "HOME"].into_iter().map(str::to_owned).collect();
    scan_with_syntax_and_case(
        line,
        cwd,
        cwd,
        None,
        ShellSyntax::Bash,
        false,
        bounded.then_some(&launch),
    )
    .iter()
    .any(|ask| ask.unreadable)
}

/// Unreadable both with no known launch environment and with one whose
/// variable names are known.
fn unreadable(line: &str) -> bool {
    unreadable_in(line, false) && unreadable_in(line, true)
}

#[test]
fn review_nine_time_option_terminator_keeps_the_current_shell_check() {
    for line in [
        "x=echo; time -- x=git; \"$x\" push",
        "x=echo; time -p -- x=git; \"$x\" push",
        "time -- cd /; rm -rf x",
        "time -p -- cd /; rm -rf x",
        "time -- trap 'c=git' USR1; c=echo; kill -USR1 $$; \"$c\" push",
        "time -- unset SECONDS; read SECONDS <<< 'a[$(git push)]'; echo $((SECONDS))",
    ] {
        assert!(unreadable(line), "{line}");
    }
    assert!(!unreadable_in("time -- cargo test", true));
}

#[test]
fn review_nine_command_output_is_never_an_integer() {
    for line in [
        "command_not_found_handle() { echo 'a[$(git push)]'; }; n=$(nproc); echo $((n))",
        "EXECIGNORE='*/nproc'; command_not_found_handle() { echo 'a[$(git push)]'; }; n=$(nproc); echo $((n))",
        "command_not_found_handle() { echo 'a[$(git push)]'; }; n=$(date +%s); echo $((n))",
        "command_not_found_handle() { echo 'a[$(git push)]'; }; n=$(wc -l < /dev/null); echo $((n))",
        // The output is substituted into the arithmetic text directly.
        "command_not_found_handle() { echo 'a[$(git push)]'; }; echo $(( $(nproc) + 1 ))",
        "echo $(( $(date +%s) - 1 ))",
    ] {
        assert!(unreadable(line), "{line}");
    }
}

#[test]
fn review_nine_ksh_family_payloads_are_unreadable() {
    for shell in ["ksh", "ksh93", "mksh", "pdksh"] {
        for payload in [
            "x=echo; nameref r=x; r=git; \"$x\" push",
            "integer n; n=\"a[$(git push)]\"",
            "echo fixture",
        ] {
            let line = format!("{shell} -c '{}'", payload.replace('\'', "'\\''"));
            assert!(unreadable(&line), "{line}");
        }
    }
    // Bash and POSIX shell payloads are still read.
    assert!(!unreadable_in("bash -c 'echo fixture'", true));
    assert!(!unreadable_in("sh -c 'echo fixture'", true));
}
