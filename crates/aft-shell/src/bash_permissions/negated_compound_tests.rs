use std::path::Path;

use super::{scan::scan_with_project_root, PermissionAsk, PermissionKind};

fn bash_patterns(asks: &[PermissionAsk]) -> Vec<&str> {
    asks.iter()
        .filter(|ask| ask.kind == PermissionKind::Bash)
        .flat_map(|ask| ask.patterns.iter().map(String::as_str))
        .collect()
}

fn scan(line: &str) -> Vec<PermissionAsk> {
    scan_with_project_root(line, Path::new("."), Path::new("."))
}

/// Bash runs `git stash` in each of these lines, so the rules for it apply.
#[test]
fn a_negated_loop_or_branch_shows_the_commands_in_it() {
    for line in [
        "! for i in a; do git stash; done",
        "! while true; do git stash; done",
        "! until false; do git stash; done",
        "! if true; then git stash; fi",
        "! if false; then ls; else git stash; fi",
        "! case a in a) git stash;; esac",
        "ls && ! for i in a; do git stash; done",
        "ls; !  for i in a; do\n  git stash\ndone",
        "if ! for i in a; do git stash; done; then ls; fi",
        "( ! if true; then git stash; fi )",
        "echo \"$(! if true; then git stash; fi)\"",
        "! for i in a; do ! if true; then git stash; fi; done",
        "! if [ -f a ]; then git stash; fi",
        "! ! for i in a; do git stash; done",
    ] {
        let asks = scan(line);
        assert!(asks.iter().all(|ask| !ask.unreadable), "{line}: {asks:?}");
        let patterns = bash_patterns(&asks);
        assert!(patterns.contains(&"git stash"), "{line}: {patterns:?}");
        for word in ["for ", "do ", "done", "while ", "if ", "then ", "fi"] {
            assert!(
                !patterns.iter().any(|pattern| pattern.starts_with(word)),
                "{line}: {patterns:?}"
            );
        }
    }
}

/// Each form runs its command. The scan lists it, or says that it can't read
/// the line. It names the folder in all but the forms that `OPAQUE` starts.
#[test]
fn a_command_and_its_folder_are_found_in_each_compound_form() {
    let forms: &[(&str, &str)] = &[
        ("for", "for i in a; do X; done"),
        ("while", "while true; do X; done"),
        ("while condition", "while X; do ls; done"),
        ("until", "until false; do X; done"),
        ("until condition", "until X; do ls; done"),
        ("select", "select i in a; do X; done"),
        ("if", "if true; then X; fi"),
        ("if condition", "if X; then ls; fi"),
        ("else", "if false; then ls; else X; fi"),
        ("elif", "if false; then ls; elif true; then X; fi"),
        ("elif condition", "if false; then ls; elif X; then ls; fi"),
        ("case", "case a in a) X;; esac"),
        ("case with two patterns", "case a in (a|b) X;; esac"),
        ("group", "{ X; }"),
        ("subshell", "( X )"),
        ("time", "time for i in a; do X; done"),
        ("coproc", "coproc { X; }"),
        ("function", "f() { X; }; f"),
    ];
    const OPAQUE: [&str; 2] = ["time", "coproc"];
    let mut failures = Vec::new();
    for (name, form) in forms {
        for (sign, lead) in [
            ("", ""),
            ("! ", "! "),
            ("! ! ", "! ! "),
            ("list", "ls && ! "),
        ] {
            for lines in [false, true] {
                let mut line = format!("{lead}{form}");
                if lines {
                    line = line
                        .replace(";;", "\u{1}")
                        .replace("; ", "\n")
                        .replace('\u{1}', "\n;;");
                }
                let shell = scan(&line.replace('X', "git stash"));
                let readable = !shell.iter().any(|ask| ask.unreadable);
                let listed = bash_patterns(&shell).contains(&"git stash");
                let folder = scan(&line.replace('X', "rm /srv/other/a"))
                    .iter()
                    .any(|ask| {
                        ask.kind == PermissionKind::ExternalDirectory
                            || format!("{:?}", ask.directories).contains("/srv/other")
                    });
                // PowerShell has a command `select` and reads `! ! ( X )`, so on
                // Windows such a line can be meant for either shell.
                let either_shell = *name == "select" || (*name == "subshell" && sign == "! ! ");
                let opaque = OPAQUE.contains(name)
                    || (cfg!(windows) && either_shell)
                    || (["function", "group"].contains(name) && !lead.is_empty());
                if (readable && !(listed && folder)) || (!folder && !opaque) {
                    failures.push(format!(
                        "{sign}{name} lines={lines}: readable={readable} listed={listed} folder={folder}"
                    ));
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// A word that the shell keeps for its syntax is no program. Where the parse
/// shows one as a program, the parts of the line are not what the shell runs.
#[test]
fn a_shell_word_as_a_program_is_not_readable() {
    for line in [
        "time for i in a; do git stash; done",
        "coproc for i in a; do git stash; done",
        "! { git stash; }",
        "! f() { git stash; }",
        "do git stash",
    ] {
        let asks = scan(line);
        assert!(asks.iter().any(|ask| ask.unreadable), "{line}: {asks:?}");
    }
}

#[test]
fn text_that_only_looks_like_a_negated_loop_stays_as_it_is() {
    for (line, expected) in [
        ("echo ! for i in a", "echo ! for i in a"),
        (
            "echo '! for i in a; do x; done'",
            "echo '! for i in a; do x; done'",
        ),
        ("! git stash", "git stash"),
        ("ls # ! for i in a; do x; done", "ls"),
        ("! ./for a", "./for a"),
        ("! 'for' a", "'for' a"),
    ] {
        let asks = scan(line);
        assert!(bash_patterns(&asks).contains(&expected), "{line}: {asks:?}");
    }
}

/// `!` turns the exit status around, so what `&&` and `||` start is the
/// opposite of what the statement without the `!` starts.
#[test]
fn a_command_behind_a_negated_statement_is_not_skipped() {
    let mut failures = Vec::new();
    for lead in ["!", "! !", "ls; !", "! ! !"] {
        for status in ["true", "false", ":", "cd /srv/other", "ls"] {
            for form in [
                "for i in a; do X; done",
                "while X; do break; done",
                "until X; do break; done",
                "if true; then X; fi",
                "if X; then ls; fi",
                "if false; then ls; else X; fi",
                "case a in a) X;; esac",
                "{ X; }",
                "( X )",
                "X",
            ] {
                for operator in ["&&", "||"] {
                    let line = format!(
                        "{lead} {} {operator} rm /srv/other/a",
                        form.replace('X', status)
                    );
                    // The simple command and the subshell have their own rule.
                    let certain = match (form, lead.matches('!').count() % 2, status, operator) {
                        ("X", 1, "true" | ":", "&&") | ("X", 1, "false", "||") => true,
                        ("X", 0, "true" | ":", "||") | ("X", 0, "false", "&&") => true,
                        _ => false,
                    };
                    let asks = scan(&line);
                    let seen = asks
                        .iter()
                        .any(|ask| ask.unreadable || ask.kind == PermissionKind::ExternalDirectory);
                    if !seen && !certain {
                        failures.push(line);
                    }
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn many_negations_take_linear_time() {
    let start = std::time::Instant::now();
    for tail in ["end", "for i in a; do ls; done"] {
        let comment = format!("ls # {}{tail}", "! ".repeat(50_000));
        assert!(bash_patterns(&scan(&comment)).contains(&"ls"), "{tail}");
    }
    scan(&"! for i in a; do ls; done; ".repeat(1_500));
    assert!(start.elapsed().as_secs() < 20, "{:?}", start.elapsed());
}
