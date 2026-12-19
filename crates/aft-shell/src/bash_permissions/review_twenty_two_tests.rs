//! Functions that replace `cd`, `pushd` or `popd`, and commands written in
//! the redirect words of a function definition.
//!
//! In bash a function takes precedence over these builtins, so once a line
//! defines `cd() { …; }`, a later `cd sub` runs the function and the shell
//! stays where it was. Bash also expands a function definition's redirects
//! at each call, so a command substitution, process substitution or heredoc
//! body in them runs in the directory of the call.
//!
//! The bodies hold no simple command (`(( 1 ))`, `a=1`, `[[ a ]]`), because
//! a simple command in a body already makes every directory in a line that
//! can change directory unknown, which would hide what these tests check.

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

/// Bash runs the function, not the builtin, so the directory after the call
/// is the one before it. The scan can't see what the body did there, so the
/// line asks with an unknown directory instead of reading `../w` from `sub`.
#[test]
fn a_function_named_cd_does_not_move_the_tracked_directory() {
    let rows = [
        ("R1", "cd() { (( 1 )); }; cd sub; x > ../wR1"),
        ("R2", "cd() { (( 1 )); }; cd sub && x > ../wR2"),
        ("R3", "function cd { (( 1 )); }; cd sub; x > ../wR3"),
        ("R4", "cd() { a=1; }; cd sub; x > ../wR4"),
        (
            "R6",
            "cd() { (( 1 )); }; cd /workspace/project/sub; x > ../wR6",
        ),
        ("R8", "cd() { (( 1 )); }; cd sub; { x; } > ../wR8"),
        ("R9", "cd() { (( 1 )); }; cd sub; cat ../wB60in"),
        ("R10", "cd() { (( 1 )); }; cd sub; x < ../wB48in"),
        ("R11", "cd() { (( 1 )); }\ncd sub\nx > ../wR11"),
        ("R12", "cd() { [[ a ]]; }; cd sub; x > ../wR12"),
        ("R13", "cd() ( (( 1 )) ); cd sub; x > ../wR13"),
        ("R14", "cd() { (( 1 )); }; cd sub; cd inner; x > ../../wR14"),
        ("R16", "cd() { (( 1 )); } > /dev/null; cd sub; x > ../wR16"),
        ("R17", "cd() { (( 1 )); }; cd sub; git push > ../wR17"),
        // Defined in one statement, called in a later one.
        (
            "later-if",
            "if true; then cd() { (( 1 )); }; fi; cd sub; x > ../w",
        ),
        ("later-and", "cd() { (( 1 )); } && cd sub && x > ../w"),
        (
            "later-nested",
            "f() { cd() { (( 1 )); }; }; f; cd sub; x > ../w",
        ),
        // Any spelling of the name calls the function.
        ("quoted", "cd() { (( 1 )); }; \"cd\" sub; x > ../w"),
        ("escaped", "cd() { (( 1 )); }; \\cd sub; x > ../w"),
        // The other directory builtins.
        ("pushd", "pushd() { (( 1 )); }; pushd sub; x > ../w"),
        ("popd", "popd() { (( 1 )); }; cd sub; popd; x > ../w"),
    ];
    let wrong = failures(&rows, |asks| !unreadable(asks) && unknown_cwd(asks));
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// The call is checked like any other command: rules on its words apply.
#[test]
fn a_call_of_a_function_named_cd_is_a_command_rules_see() {
    let asks = scan("cd() { (( 1 )); }; cd sub");
    assert!(!unreadable(&asks), "{asks:?}");
    assert!(
        asks.iter().any(|ask| ask.kind == PermissionKind::Bash
            && ask.patterns.iter().any(|pattern| pattern == "cd sub")),
        "{asks:?}"
    );
}

/// `command cd`, `command pushd` and `command popd` run the builtin in this
/// shell, so the scan follows them like a bare `cd`.
#[test]
fn the_command_builtin_moves_the_tracked_directory() {
    // Bash writes `/workspace/w` in all of these.
    for line in [
        "command cd ..; x > w",
        "command command cd ..; x > w",
        "command \"cd\" ..; x > w",
        "true; command cd sub; x > ../../w",
        "cd() { (( 1 )); }; command cd ..; x > w",
        "command -v cd; x > ../w",
    ] {
        let asks = scan(line);
        assert!(!unreadable(&asks), "{line:?}: {asks:?}");
        assert!(reports(&asks, "workspace/w"), "{line:?}: {asks:?}");
    }
    // Bash writes inside the project. The line stops if the change fails;
    // after `;` a failed change would leave `x` in the project folder.
    let asks = scan("true; command cd sub && x > ../w");
    assert!(!unknown_cwd(&asks), "{asks:?}");
    assert!(!reports(&asks, "workspace/w"), "{asks:?}");
    // The bash tool starts a new shell for the line, so a `popd` past the
    // line's own `pushd` entries fails and the shell stays, as it does when
    // written bare. A function body may run with entries its caller pushed,
    // so there the directory is unknown.
    let asks = scan("cd sub && command popd && x > ../w");
    assert!(!unknown_cwd(&asks), "{asks:?}");
    assert!(!reports(&asks, "workspace/w"), "{asks:?}");
    let asks = scan("f() { command popd; x > w; }; f");
    assert!(unknown_cwd(&asks), "{asks:?}");
    // A program name the scan can't read might be `cd`.
    let asks = scan("command \"$c\" ..; x > w");
    assert!(unreadable(&asks) || unknown_cwd(&asks), "{asks:?}");
}

/// `builtin cd` is refused as before, and `command cd` skips functions, so
/// it reads the same with or without a `cd` function in the line.
#[test]
fn builtin_and_command_still_reach_the_cd_builtin() {
    for line in [
        "builtin cd ..; x > w",
        "cd() { (( 1 )); }; builtin cd sub; x > ../w",
    ] {
        let asks = scan(line);
        assert!(unreadable(&asks), "{line:?}: {asks:?}");
    }
    for tail in ["; command cd sub; x > ../w", "; command cd ..; x > w"] {
        let plain = scan(&format!("true{tail}"));
        let shadowed = scan(&format!("cd() {{ (( 1 )); }}{tail}"));
        let summary = |asks: &[PermissionAsk]| {
            (
                unreadable(asks),
                unknown_cwd(asks),
                reports(asks, "workspace/w"),
                reports(asks, "project/w"),
            )
        };
        assert_eq!(
            summary(&plain),
            summary(&shadowed),
            "{plain:?}\n{shadowed:?}"
        );
    }
}

/// Without a function of that name, `cd` is the builtin and is followed.
#[test]
fn the_cd_builtin_is_still_followed() {
    let asks = scan("f() { (( 1 )); }; cd sub; x > ../../w");
    assert!(!unknown_cwd(&asks), "{asks:?}");
    assert!(reports(&asks, "workspace/w"), "{asks:?}");
    // A body with a simple command still makes the directory unknown in a
    // line that can change directory, as before.
    let asks = scan("cd() { :; }; cd sub; x > ../w");
    assert!(unknown_cwd(&asks), "{asks:?}");
}

/// Commands in a function definition's redirect words run at each call, in
/// the directory of the call, so the line is not read.
#[test]
fn commands_in_function_redirect_words_make_the_line_unreadable() {
    let rows = [
        (
            "R20",
            "f() { (( 1 )); } > \"$(x > wR20; echo /dev/null)\"; cd ..; f",
        ),
        (
            "R21",
            "f() { (( 1 )); } 2>/dev/null > \"$(x > wR21; echo /dev/null)\"; cd ..; f",
        ),
        ("R22", "f() { (( 1 )); } <<< \"$(x > wR22)\"; cd ..; f"),
        ("R23", "f() { (( 1 )); } <<E\n$(x > wR23)\nE\ncd ..; f"),
        ("R24", "f() { (( 1 )); } < <(x > wR24); cd ..; f"),
        ("R25", "f() { (( 1 )); } > >(x > wR25); cd ..; f"),
        (
            "R26",
            "f() { (( 1 )); } > \"`x > wR26; echo /dev/null`\"; cd ..; f",
        ),
        ("R27", "f() { (( 1 )); } <<< \"$(rm wD15keep)\"; cd ..; f"),
        (
            "R28",
            "f() { (( 1 )); } > \"$(x > wR28; echo /dev/null)\"; (cd .. && f)",
        ),
        // With two redirects, tree-sitter puts the heredoc on a statement
        // that wraps the definition; bash still runs its body at each call.
        (
            "split-heredoc",
            "f() { (( 1 )); } 2>&1 <<E\n$(x > w)\nE\ncd ..; f",
        ),
        (
            "nested",
            "g() { f() { (( 1 )); } > \"$(x > w)\"; }; cd ..; g; f",
        ),
    ];
    let wrong = failures(&rows, unreadable);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Redirect words without a command still read, as before.
#[test]
fn function_redirect_words_without_commands_still_read() {
    for line in [
        "f() { (( 1 )); } > /dev/null; f",
        "f() { (( 1 )); } > \"$HOME/x\"; f",
        "f() { (( 1 )); } <<< \"$a\"; f",
        "f() { (( 1 )); } <<E\n$a\nE\nf",
        "f() { (( 1 )); } <<E > rel\nE\ncd ..; f",
        // A substitution in the body runs at the call too, but in the body's
        // own scope, which the scan already resolves in the call directory.
        "f() { (( 1 )); x > \"$(echo w)\"; }; f",
    ] {
        let asks = scan(line);
        assert!(!unreadable(&asks), "{line:?}: {asks:?}");
    }
}
