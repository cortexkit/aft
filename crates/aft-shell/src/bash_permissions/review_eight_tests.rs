//! A value the scanner tracks must not be one the shell can rewrite with no
//! assignment in the line: a signal trap, a persisting POSIX prefix, a
//! parameter the shell maintains itself, or a builtin run by `time`.

use super::{indirect::ShellSyntax, scan::scan_with_syntax_and_case, PermissionKind};
use std::collections::HashSet;
use std::path::Path;

fn scan(line: &str, syntax: ShellSyntax, bounded: bool) -> Vec<super::PermissionAsk> {
    let cwd = Path::new("/workspace/project");
    let launch: HashSet<String> = ["PATH", "HOME"].into_iter().map(str::to_owned).collect();
    scan_with_syntax_and_case(
        line,
        cwd,
        cwd,
        None,
        syntax,
        false,
        bounded.then_some(&launch),
    )
}

fn unreadable_in(line: &str, syntax: ShellSyntax, bounded: bool) -> bool {
    scan(line, syntax, bounded).iter().any(|ask| ask.unreadable)
}

/// Unreadable whether or not the launch environment is bounded.
fn unreadable(line: &str) -> bool {
    unreadable_in(line, ShellSyntax::Bash, false) && unreadable_in(line, ShellSyntax::Bash, true)
}

/// Readable with a bounded launch environment.
fn readable(line: &str) -> bool {
    !unreadable_in(line, ShellSyntax::Bash, true)
}

#[test]
fn review_eight_signal_traps_distrust_tracked_values_and_paths() {
    for line in [
        "trap 'c=git' USR1; c=echo; kill -USR1 $$; \"$c\" push",
        "trap 'c=git' CHLD; c=echo; /bin/true; \"$c\" push",
        "y='a[$(git push)]'; trap 'x=$y' USR1; x=0; kill -USR1 $$; echo $((x))",
        "trap 'c=git' SIGUSR1; c=echo; kill -USR1 $$; \"$c\" push",
        "trap 'c=git' usr1; c=echo; kill -USR1 $$; \"$c\" push",
        "trap 'c=git' 10; c=echo; kill -USR1 $$; \"$c\" push",
        "trap 'c=git' SIGEXIT; c=echo; \"$c\" push",
        "trap 'op=-v' USR1; op=-n; kill -USR1 $$; test \"$op\" 'a[$(git push)]'",
        "command trap 'c=git' USR1; c=echo; kill -USR1 $$; \"$c\" push",
        "command command trap 'c=git' USR1; c=echo; kill -USR1 $$; \"$c\" push",
        "t=trap; \"$t\" 'c=git' USR1; c=echo; kill -USR1 $$; \"$c\" push",
        "f() { c=echo; kill -USR1 $$; \"$c\" push; }; trap 'c=git' USR1; f",
        "for i in 1 2; do c=echo; \"$c\" push; trap 'c=git' USR1; kill -USR1 $$; done",
        "trap 'echo bye' INT TERM; c=echo; \"$c\" push",
        "trap 'echo bye' INT; started=$SECONDS; echo $((SECONDS - started))",
        // The handler can change directory between any two commands.
        "trap 'cd /' USR1; kill -USR1 $$; rm -rf x",
        "trap 'cd /' USR1; cd /workspace; kill -USR1 $$; rm -rf x",
        "trap 'cd /' USR1; kill -USR1 $$; echo fixture > out.txt",
    ] {
        assert!(unreadable(line), "{line}");
    }
    for line in [
        "trap 'c=git' EXIT; c=echo; \"$c\" push",
        "trap 'c=git' exit; c=echo; \"$c\" push",
        "trap 'c=git' 0; c=echo; \"$c\" push",
        "log=target/x.log; trap 'rm -f \"$log\"' EXIT; : > \"$log\"; tail -n 3 \"$log\"",
        "trap '' INT; c=echo; \"$c\" push",
        "trap 'echo bye' INT; cargo test",
        "trap 'echo bye' INT TERM; cargo test 2>/dev/null",
    ] {
        assert!(readable(line), "{line}");
    }
}

#[test]
fn review_eight_implicit_traps_match_without_case() {
    for line in [
        "y='a[$(git push)]'; trap 'x=$y' debug; x=0; echo $((x))",
        "trap 'c=git' Debug; c=echo; \"$c\" push",
        "trap 'echo fixture' debug",
        "trap 'echo fixture' err",
        "trap 'echo fixture' Return",
        "trap 'echo fixture' sigdebug",
        "trap 'echo fixture' EXIT dEbUg",
    ] {
        assert!(unreadable(line), "{line}");
    }
}

/// Readable, with a command resource that is exactly `pattern`.
fn emits(line: &str, syntax: ShellSyntax, bounded: bool, pattern: &str) -> bool {
    let asks = scan(line, syntax, bounded);
    !asks.iter().any(|ask| ask.unreadable)
        && asks
            .iter()
            .any(|ask| ask.kind == PermissionKind::Bash && ask.patterns[0] == pattern)
}

#[test]
fn review_eight_posix_special_builtin_prefixes_persist() {
    for line in [
        "x=echo; x=git :; \"$x\" push",
        "x=echo; x=git set -e; \"$x\" push",
        "x=echo; x=git shift 0; \"$x\" push",
        "x=echo; x=git times; \"$x\" push",
        "x=echo; x=git unset y; \"$x\" push",
        "x=echo; x=git exec 3>/dev/null; \"$x\" push",
    ] {
        // POSIX mode keeps the prefix, so `git push` runs.
        assert!(emits(line, ShellSyntax::Posix, false, "git push"), "{line}");
        // Without a known launch environment, Bash may have inherited POSIX mode.
        assert!(unreadable_in(line, ShellSyntax::Bash, false), "{line}");
        // Bash outside POSIX mode keeps it for that one command only.
        assert!(emits(line, ShellSyntax::Bash, true, "echo push"), "{line}");
    }
    for line in [
        "x=0; x='a[$(git push)]' :; echo $((x))",
        "op=-n; op=-v :; test \"$op\" 'a[$(git push)]'",
    ] {
        assert!(unreadable_in(line, ShellSyntax::Posix, false), "{line}");
        assert!(unreadable_in(line, ShellSyntax::Bash, false), "{line}");
        assert!(!unreadable_in(line, ShellSyntax::Bash, true), "{line}");
    }
    for line in [
        "sh -c 'x=echo; x=git :; \"$x\" push'",
        "dash -c 'x=echo; x=git :; \"$x\" push'",
        "busybox sh -c 'x=echo; x=git :; \"$x\" push'",
    ] {
        assert!(emits(line, ShellSyntax::Bash, true, "git push"), "{line}");
    }
    assert!(emits(
        "x=echo; x=cat :; \"$x\" README.md",
        ShellSyntax::Posix,
        false,
        "cat README.md"
    ));
    // An ordinary builtin's prefix is temporary in every mode, and `x=1 unset x`
    // leaves the name unset.
    for syntax in [ShellSyntax::Posix, ShellSyntax::Bash] {
        assert!(!unreadable_in(
            "x=echo; x=git true; \"$x\" push",
            syntax,
            false
        ));
        assert!(unreadable_in(
            "x=echo; x=git unset x; \"$x\" push",
            syntax,
            true
        ));
    }
}

#[test]
fn review_eight_shell_written_parameters_are_never_proven() {
    for line in [
        "for _ in 1; do : 'a[$(git push)]'; echo $((_)); done",
        "for REPLY in 1; do read < /dev/null; echo $((REPLY)); done",
        "for LINES in 1; do /bin/true; echo $((LINES)); done",
    ] {
        assert!(unreadable(line), "{line}");
    }
    // Shells rewrite or ignore these after a plain assignment.
    for line in [
        "REPLY=echo; \"$REPLY\" push",
        "GROUPS=echo; \"$GROUPS\" push",
        "COLUMNS=echo; \"$COLUMNS\" push",
        "LINES=echo; /bin/true; \"$LINES\" push",
        "BASH_SUBSHELL=echo; ( \"$BASH_SUBSHELL\" push )",
        "MAPFILE=echo; \"$MAPFILE\" push",
        "COPROC=echo; \"$COPROC\" push",
        "COLUMNS=-v; test \"$COLUMNS\" 'a[$(git push)]'",
        // `command unset` is scanned as a separate script, so SECONDS may no
        // longer be the shell's counter.
        "command unset SECONDS; read SECONDS <<< 'a[$(git push)]'; echo $((SECONDS))",
        "f() { echo $((SECONDS)); }; command unset SECONDS; read SECONDS <<< 'a[$(git push)]'; f",
    ] {
        assert!(unreadable_in(line, ShellSyntax::Bash, true), "{line}");
    }
    for line in [
        "started=$SECONDS; sleep 1; echo $((SECONDS - started))",
        "printf '%s\\n' \"$((SECONDS + 1))\"",
        "COLUMNS=200 cargo test",
        "for i in 1 2; do echo $((i)); done",
    ] {
        assert!(readable(line), "{line}");
    }
}

#[test]
fn review_eight_time_keyword_builtins_are_refused() {
    for line in [
        "x=echo; time x=git; \"$x\" push",
        "x=echo; time -p x=git; \"$x\" push",
        "cd /workspace; time cd /; rm -rf x",
        "time trap 'c=git' USR1; c=echo; kill -USR1 $$; \"$c\" push",
        "REPLY=echo; time read < /dev/null; \"$REPLY\" push",
        "time unset SECONDS; read SECONDS <<< 'a[$(git push)]'; echo $((SECONDS))",
        "f() { c=git; }; c=echo; time f; \"$c\" push",
        "time . ./x.sh",
    ] {
        assert!(unreadable(line), "{line}");
    }
    for line in [
        "time cargo test",
        "time -p cargo test; c=echo; \"$c\" push",
        "\\time x=git",
    ] {
        assert!(readable(line), "{line}");
    }
}
