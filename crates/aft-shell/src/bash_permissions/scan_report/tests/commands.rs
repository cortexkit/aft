//! Which commands a report lists, and the words of each.

use super::*;
use serde_json::{json, Value};

/// The commands of `report` as `[text, argv]`.
fn listed(report: &Report) -> Value {
    let commands = report.commands.iter();
    commands
        .map(|command| json!([command.text, command.argv]))
        .collect()
}

/// The words of the first command. A line without one gives `false`.
fn argv(report: &Report) -> Value {
    let first = report.commands.first();
    first.map_or(json!(false), |command| json!(command.argv))
}

/// Fails with each line whose answer isn't the wanted one.
fn all_equal(cases: Vec<(&str, Value, Value)>) {
    let wrong = cases.iter().filter(|(_, answer, wanted)| answer != wanted);
    let wrong: Vec<_> = wrong
        .map(|(line, answer, wanted)| format!("{line}\n  {answer}\n  {wanted}\n"))
        .collect();
    assert!(wrong.is_empty(), "\n{}", wrong.concat());
}

#[test]
fn a_started_command_follows_the_one_that_starts_it() {
    let world = world();
    let mut cases = Vec::new();
    for (line, commands) in [
        (
            "timeout 5 git stash",
            json!([
                ["timeout 5 git stash", ["timeout", "5", "git", "stash"]],
                ["git stash", ["git", "stash"]],
            ]),
        ),
        (
            "bash -c 'git stash'",
            json!([
                ["bash -c 'git stash'", ["bash", "-c", "git stash"]],
                ["git stash", ["git", "stash"]],
            ]),
        ),
        (
            "git -C sub stash",
            json!([["git -C sub stash", ["git", "-C", "sub", "stash"]]]),
        ),
        ("git 'stash'", json!([["git 'stash'", ["git", "stash"]]])),
        (
            "X=1 git stash",
            json!([["X=1 git stash", ["git", "stash"]]]),
        ),
        (
            "X=1 git -C \"$D\" stash",
            json!([["X=1 git -C \"$D\" stash", ["git", "-C", null, "stash"]]]),
        ),
        (
            "ls; env a=1 nice -n 5 git stash > out && pwd",
            json!([
                ["ls", ["ls"]],
                [
                    "env a=1 nice -n 5 git stash > out",
                    ["env", "a=1", "nice", "-n", "5", "git", "stash"],
                ],
                ["nice -n 5 git stash", ["nice", "-n", "5", "git", "stash"]],
                ["git stash", ["git", "stash"]],
                ["pwd", ["pwd"]],
            ]),
        ),
        (
            "bash -c \"timeout 5 sh -c 'git stash; ls'\"",
            json!([
                [
                    "bash -c \"timeout 5 sh -c 'git stash; ls'\"",
                    ["bash", "-c", "timeout 5 sh -c 'git stash; ls'"],
                ],
                [
                    "timeout 5 sh -c 'git stash; ls'",
                    ["timeout", "5", "sh", "-c", "git stash; ls"],
                ],
                ["sh -c 'git stash; ls'", ["sh", "-c", "git stash; ls"]],
                ["git stash", ["git", "stash"]],
                ["ls", ["ls"]],
            ]),
        ),
        // `ls` runs once, before `timeout`, so it is there once.
        (
            "timeout 5 git log $(timeout 3 ls)",
            json!([
                [
                    "timeout 5 git log $(timeout 3 ls)",
                    ["timeout", "5", "git", "log", null],
                ],
                ["git log $(timeout 3 ls)", ["git", "log", null]],
                ["timeout 3 ls", ["timeout", "3", "ls"]],
                ["ls", ["ls"]],
            ]),
        ),
        (
            "bash -c 'echo $(git stash)'",
            json!([
                [
                    "bash -c 'echo $(git stash)'",
                    ["bash", "-c", "echo $(git stash)"]
                ],
                ["echo $(git stash)", ["echo", null]],
                ["git stash", ["git", "stash"]],
            ]),
        ),
        // The words that `xargs` and `find` add are unknown.
        (
            "xargs git stash",
            json!([
                ["xargs git stash", ["xargs", "git", "stash"]],
                ["git stash", ["git", "stash", null]],
            ]),
        ),
        (
            "find src -exec rm {} \\; -exec env ls {} +",
            json!([
                [
                    "find src -exec rm {} \\; -exec env ls {} +",
                    ["find", "src", "-exec", "rm", "{}", ";", "-exec", "env", "ls", "{}", "+"],
                ],
                ["rm", ["rm", null]],
                ["env ls", ["env", "ls", null]],
                ["ls", ["ls", null]],
            ]),
        ),
        (
            "env time ls",
            json!([
                ["env time ls", ["env", "time", "ls"]],
                ["time ls", ["time", "ls"]],
                ["ls", ["ls"]],
            ]),
        ),
        (
            "trap 'git stash' EXIT",
            json!([
                ["trap 'git stash' EXIT", ["trap", "git stash", "EXIT"]],
                ["git stash", ["git", "stash"]],
            ]),
        ),
        // The scanner doesn't follow `strace`.
        (
            "strace git stash",
            json!([["strace git stash", ["strace", "git", "stash"]]]),
        ),
    ] {
        let report = world.report(line);
        cases.push((line, listed(&report), commands));
    }
    all_equal(cases);
}

/// The scan adds a word for the input of `xargs`, which is not in the line.
#[test]
fn a_reason_shows_only_words_of_the_line() {
    let world = world();
    for (line, text) in [
        ("xargs git stash", "git stash"),
        ("xargs -I{} cat {}", "cat"),
    ] {
        let report = world.report(line);
        for part in &report.unreadable {
            let shown = part.text.as_deref();
            assert!(shown.is_none_or(|shown| shown == text), "{line}: {part:?}");
        }
        assert!(!report.unreadable.is_empty(), "{line}");
    }
}

/// An assignment such as `D=/srv/x` makes a line unreadable, but not the
/// commands after it.
#[test]
fn an_unreadable_line_still_lists_each_part_and_what_it_starts() {
    let world = world();
    for (line, commands) in [
        (
            "X=\"$1\" ls; git push origin main",
            vec!["X=\"$1\" ls", "git push origin main"],
        ),
        (
            "D=/srv/x; timeout 5 git stash",
            vec!["D=/srv/x", "timeout 5 git stash", "git stash"],
        ),
        (
            "D=/srv/x; bash -c \"X=1; timeout 5 git stash\"",
            vec![
                "D=/srv/x",
                "bash -c \"X=1; timeout 5 git stash\"",
                "X=1",
                "timeout 5 git stash",
                "git stash",
            ],
        ),
        (
            "PATH=\"$P\"; make; timeout 5 git stash",
            vec!["PATH=\"$P\"", "make", "timeout 5 git stash", "git stash"],
        ),
        (
            "eval \"$X\"; $TOOL x; alias a=b; source f; env ls",
            vec![
                "eval \"$X\"",
                "$TOOL x",
                "alias a=b",
                "source f",
                "env ls",
                "ls",
            ],
        ),
        ("cat $\"x\"; env ls", vec!["cat $\"x\"", "env ls", "ls"]),
    ] {
        let report = world.report(line);
        assert_eq!(texts(&report), commands, "{line}");
        assert!(!report.unreadable.is_empty(), "{line}");
    }
}

/// The exceptions to the rule above, which `docs/shell-scan.md` names.
#[test]
fn a_line_that_nothing_can_be_read_of_lists_nothing() {
    let world = world();
    let deep = format!("git stash; {}ls{}", "(".repeat(300), ")".repeat(300));
    for line in ["git stash; if ls; then", "{ git; } > out stash", &deep] {
        let report = world.report(line);
        assert_eq!(texts(&report), [""; 0], "{line}");
        assert!(!report.unreadable.is_empty(), "{line}");
    }
}

#[test]
fn an_unreadable_line_keeps_the_places_of_its_other_parts() {
    let world = world();
    let log = ("@/archive/a.log".to_owned(), Read, false);
    let plan = ("@/drafts/plan.txt".to_owned(), Write, false);
    for first in [
        "X=1",
        "X=\"$1\" ls",
        "PATH=\"$P\"; make",
        "eval \"$X\"",
        "$TOOL",
        "cat $\"x\"",
        "[[ $A == b ]]",
        "export A=1",
    ] {
        let line = format!("{first}; cat @/archive/a.log; timeout 5 rm @/drafts/plan.txt");
        assert_eq!(world.outside(&line), [log.clone(), plan.clone()], "{line}");
    }
}

#[test]
fn argv_has_the_words_after_quote_removal() {
    let world = world();
    let mut cases = Vec::new();
    for (line, words) in [
        (
            "echo 'a b' \"c d\" e\\ f",
            json!(["echo", "a b", "c d", "e f"]),
        ),
        (
            "git 'st'ash \"st\"a'sh' s\\tash",
            json!(["git", "stash", "stash", "stash"]),
        ),
        ("git $'st\\x61sh' $'a\\tb'", json!(["git", "stash", "a\tb"])),
        ("git ''  \"\" x", json!(["git", "", "", "x"])),
        ("echo \"a\\\"b\\$c\\d\"", json!(["echo", "a\"b$c\\d"])),
        (
            "echo '$x' '*' \\* \\$x",
            json!(["echo", "$x", "*", "*", "$x"]),
        ),
        ("git \\\n  stash", json!(["git", "stash"])),
        ("[ -f x ]", json!(["[", "-f", "x", "]"])),
        (
            "echo a == b =~ c",
            json!(["echo", "a", "==", "b", null, "c"]),
        ),
        ("echo {} a#b x=1", json!(["echo", "{}", "a#b", "x=1"])),
        // Redirects and the words around them.
        ("git > out stash 2>&1", json!(["git", "stash"])),
        ("< in git stash", json!(["git", "stash"])),
        ("cat <<E a b\ntext\nE", json!(["cat", "a", "b"])),
        ("cat <<<\"a b\" c", json!(["cat", "c"])),
        // Parts that start no command, and builtins.
        ("A=1", json!([])),
        ("A=1 B=2", json!([])),
        ("> out", json!([])),
        ("[[ -f x ]]", json!([])),
        ("export A='b c' D=$E", json!(["export", "A=b c", null])),
        ("unset A", json!(["unset", "A"])),
        // Unknown words.
        (
            "echo $x \"$x\" ${x} a$x",
            json!(["echo", null, null, null, null]),
        ),
        ("echo $(ls) `ls` <(ls)", json!(["echo", null, null, null])),
        (
            "echo *.txt a? [ab] {a,b} {1..3}",
            json!(["echo", null, null, null, null, null]),
        ),
        (
            "echo ~ ~/a ~ada a=~/b",
            json!(["echo", null, null, null, null]),
        ),
        ("$TOOL x", json!([null, "x"])),
        ("\"$HOME/bin/x\" y", json!([null, "y"])),
        ("echo $\"a\" x", json!(["echo", null, "x"])),
        ("echo $'\\u00e4' $'\\cA'", json!(["echo", null, null])),
        // A person knows these words, but the scanner doesn't decode them.
        (
            "git show HEAD~1 stash@{0}",
            json!(["git", "show", null, null]),
        ),
    ] {
        cases.push((line, argv(&world.report(line)), words));
    }
    all_equal(cases);
}

/// Between backquotes the shell removes backslashes before it reads the words,
/// so `\$x` is a variable there. The scanner doesn't read such a line at all.
#[test]
fn a_backslash_between_backquotes_shows_no_wrong_word() {
    let world = world();
    assert_eq!(texts(&world.report("echo `git stash`")).len(), 2);
    for line in [
        "echo `git \\$x`",
        "echo `git 'a\\\\b'`",
        "echo `bash -c 'git \\$x'`",
    ] {
        let report = world.report(line);
        assert_eq!(texts(&report), [""; 0], "{line}");
        assert_eq!(reasons(&report), [Reason::UnsupportedSyntax], "{line}");
    }
}

/// A word that the grammar splits where the shell doesn't is unknown.
#[test]
fn a_word_in_pieces_is_never_shown_in_pieces() {
    let world = world();
    for line in [
        "echo a\\\n'b' c",
        "echo a\\\n\"b\" c",
        "echo 'a'\\\nb c",
        "echo $\"\"a c",
        "echo a\\\n>x c",
        "echo =~\\\nb c",
    ] {
        let report = world.report(line);
        let Some(argv) = &report.commands.first().and_then(|first| first.argv.clone()) else {
            continue;
        };
        let known: Vec<_> = argv.iter().flatten().map(String::as_str).collect();
        assert!(
            known == ["echo", "ab", "c"] || known == ["echo", "a", "c"] || known == ["echo", "c"],
            "{line}: {argv:?}"
        );
        assert!(
            !(known.len() == 3 && known[1] == "a" && !line.contains('>')),
            "{line}: {argv:?}"
        );
    }
}

#[test]
fn powershell_words_are_known_only_when_literal() {
    let world = world();
    let mut cases = Vec::new();
    for (line, words) in [
        ("git stash", json!([["git", "stash"]])),
        ("git 'stash' \"a b\"", json!([["git", "stash", "a b"]])),
        ("& 'git' stash", json!([["git", "stash"]])),
        (
            "git -C $d stash > out",
            json!([["git", "-C", null, "stash"]]),
        ),
        (
            "git st`ash a,b *.txt ~/x \"\" -a.b",
            json!([["git", null, null, null, null, null, null]]),
        ),
        (
            "Get-Content a.log | Sort-Object",
            json!([["Get-Content", "a.log"], ["Sort-Object"]]),
        ),
        (
            "git log (Get-Date)",
            json!([["git", "log", null], ["Get-Date"]]),
        ),
        ("'x' > out", json!([null])),
        ("$x = 1 > out", json!([null])),
    ] {
        let report = scan(
            line,
            &world.project,
            &world.project,
            Shell::PowerShell,
            TIME,
        )
        .unwrap();
        let argv: Vec<_> = report
            .commands
            .iter()
            .map(|command| &command.argv)
            .collect();
        cases.push((line, json!(argv), words));
    }
    all_equal(cases);
}

#[cfg(unix)]
mod real_shell;
