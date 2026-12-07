//! Backslash-newline inside a word, legacy backtick substitutions,
//! bash-only redirect operators under a POSIX shell, and lowercase
//! environment names on Windows.

use super::{
    executable_case::ExecutableNames, indirect::ShellSyntax, scan::scan_with_syntax_and_names,
    PermissionAsk, PermissionKind,
};
use std::collections::HashSet;
use std::path::Path;

const CWD: &str = "/workspace/project";

fn asks_with(
    line: &str,
    syntax: ShellSyntax,
    names: ExecutableNames,
    bounded: bool,
) -> Vec<PermissionAsk> {
    let cwd = Path::new(CWD);
    let launch: HashSet<String> = ["PATH", "HOME"].into_iter().map(str::to_owned).collect();
    scan_with_syntax_and_names(
        line,
        cwd,
        cwd,
        None,
        syntax,
        names,
        bounded.then_some(&launch),
    )
}

/// Unreadable both with no known launch environment and with one whose
/// variable names are known.
fn unreadable_with(line: &str, syntax: ShellSyntax, names: ExecutableNames) -> bool {
    [false, true].into_iter().all(|bounded| {
        asks_with(line, syntax, names, bounded)
            .iter()
            .any(|ask| ask.unreadable)
    })
}

/// Readable both with no known launch environment and with one whose
/// variable names are known.
fn readable_with(line: &str, syntax: ShellSyntax, names: ExecutableNames) -> bool {
    [false, true].into_iter().all(|bounded| {
        !asks_with(line, syntax, names, bounded)
            .iter()
            .any(|ask| ask.unreadable)
    })
}

fn unreadable(line: &str) -> bool {
    unreadable_with(line, ShellSyntax::Bash, ExecutableNames::EXACT)
}

fn readable(line: &str) -> bool {
    readable_with(line, ShellSyntax::Bash, ExecutableNames::EXACT)
}

/// The shell deletes a backslash-newline before it splits words, so the two
/// halves join: `gi\<newline>t` is the program `git`. The grammar ends the
/// word at the backslash instead, so no resource names what runs.
#[test]
fn review_eleven_continuation_inside_a_word_is_unreadable() {
    for line in [
        // Words: a program, keyword or builtin split in two.
        "gi\\\nt push",
        "e\\\nval 'git push'",
        "i\\\nf true; then git push; fi",
        "tr\\\nap 'git push' EXIT",
        "echo 'git push' | so\\\nurce /dev/stdin",
        "ba\\\nsh -c 'git push'",
        "ali\\\nas x=y",
        "printf -\\\nv 'a[$(git push)]' x",
        "test -\\\nv 'a[$(git push)]'",
        "wait -\\\np 'a[$(git push)]'",
        // Launchers hand the joined word to a nested scan.
        "sh -c 'gi\\\nt push'",
        "nohup gi\\\nt push",
        "xargs gi\\\nt push",
        // A `#` joined to the word before it is not a comment.
        "echo a\\\n#; git push",
        "true && echo a\\\n# && git push",
        "echo a\\\n#$(git push)",
        "echo a\\\n#`git push`",
        "x=a\\\n#; git push",
        "x=1\\\n#; git push",
        // `(` joined to `(` is arithmetic, not a subshell.
        "a='x[$(git push)]'; echo $(\\\n(a))",
        "a='x[$(git push)]'; (\\\n(a))",
        // An assignment name split in two.
        "G\\\nIT_SSH_COMMAND=marker git push",
        "ex\\\nport GIT_SSH_COMMAND=marker; git push",
        "BASH_E\\\nNV=/dev/stdin true",
        // A path split in two names the wrong folder.
        "cd /tm\\\np && rm -rf x",
        // An argument split in two: bash passes the one word `literal`.
        "printf '%s' lit\\\neral",
    ] {
        assert!(unreadable(line), "{line:?}");
    }
    for line in [
        "gi\\\nt push",
        "echo a\\\n#; git push",
        "e\\\nval 'git push'",
    ] {
        assert!(
            unreadable_with(line, ShellSyntax::Posix, ExecutableNames::EXACT),
            "{line:?}"
        );
    }
}

/// A continuation next to a blank breaks words the same way for the shell
/// and the grammar, so these lines stay readable.
#[test]
fn review_eleven_continuation_beside_a_blank_stays_readable() {
    for line in [
        "git status \\\n  --short",
        "git status \\\n--short",
        "git status\\\n  --short",
        "git status &&\\\n  git diff",
        "git status \\\n\\\n  --short",
        "cat <<'EOF'\nline one\\\nline two\nEOF",
        "cat <<EOF\nline one\\\nline two\nEOF",
    ] {
        assert!(readable(line), "{line:?}");
    }
}

/// Inside a backtick substitution bash removes one level of backslashes
/// before `` ` ``, `$` and `\`, so an escaped backtick or dollar there opens
/// a nested substitution the grammar reads as plain text.
#[test]
fn review_eleven_escaped_substitution_inside_backticks_is_unreadable() {
    for line in [
        r"echo `echo \`git push\` `",
        r#"echo `echo "\`git push\`"`"#,
        r#"echo "`echo \`git push\``""#,
        r"x=`echo \`git push\` `",
        r"cat <<< `echo \`git push\` `",
        r"sh -c 'echo `echo \`git push\` `'",
        r"echo `echo \$(git push)`",
        r#"echo `echo "\$(git push)"`"#,
        r"echo `echo \${x[$(git push)]}`",
        // Five backslashes leave an escaped backslash and a live backtick.
        r"echo `echo \\\\\`git push\\\\\` `",
    ] {
        assert!(unreadable(line), "{line}");
    }
    assert!(unreadable_with(
        r"echo `echo \`git push\` `",
        ShellSyntax::Posix,
        ExecutableNames::EXACT
    ));
}

/// Three backslashes leave an escaped backtick after bash removes one
/// level, so the text stays literal and the line stays readable.
#[test]
fn review_eleven_doubly_escaped_backtick_stays_readable() {
    for line in [
        r"echo `echo \\\`git push\\\` `",
        "echo `git rev-parse HEAD`",
        r"echo `echo \\ a`",
    ] {
        assert!(readable(line), "{line}");
    }
}

fn assert_backtick_bodies_unreadable(lines: &[&str]) {
    let readable: Vec<_> = lines
        .iter()
        .flat_map(|&line| [ShellSyntax::Bash, ShellSyntax::Posix].map(|syntax| (line, syntax)))
        .filter(|&(line, syntax)| !unreadable_with(line, syntax, ExecutableNames::EXACT))
        .map(|(line, syntax)| {
            (
                line,
                if syntax == ShellSyntax::Bash {
                    "bash"
                } else {
                    "posix"
                },
            )
        })
        .collect();
    assert!(readable.is_empty(), "readable backticks: {readable:?}");
}

#[test]
fn backtick_body_with_quotes_or_backslashes_is_unreadable() {
    assert_backtick_bodies_unreadable(&[
        r"echo `echo \\'; git push; echo \\'`",
        r#"echo `echo \\"; git push; echo \\"`"#,
        r"echo `echo $(echo \\'; git push; echo \\')`",
        r"echo `echo a\\'; git push; echo \\'`",
        r#"echo `echo a\\"; git push; echo \\"`"#,
        r"echo `echo a\\\\\\'; git push; echo \\\\\\'`",
        r#"echo "`echo \"'\"; git push; echo \"'\"`""#,
        "cat <<EOF\n`echo a\\\\'; git push; echo \\\\'`\nEOF",
        r"echo `echo $(echo a\\'; git push; echo \\')`",
        "echo `echo '; git push; echo '`",
        r#"echo `echo "text"`"#,
        r"echo `gi\\ t`",
    ]);
}

#[test]
fn backtick_body_with_newlines_is_unreadable() {
    assert_backtick_bodies_unreadable(&[
        "echo `gi\\\\\nt push`",
        "echo `echo a\\\\\n#; git push\n`",
        "echo `date\npwd`",
    ]);
}

#[test]
fn backtick_closing_earlier_than_the_grammar_is_unreadable() {
    assert_backtick_bodies_unreadable(&[
        "echo `echo '`; git push; echo '` #'",
        r#"echo `echo "`; git push; echo "` #""#,
        "echo `echo $(echo `pwd`)`",
    ]);
}

#[test]
fn plain_backticks_and_dollar_parens_list_their_inner_commands() {
    for (line, inner) in [
        ("echo `date`", "date"),
        ("x=`git rev-parse HEAD`", "git rev-parse HEAD"),
        (r#"echo "`pwd`""#, "pwd"),
        ("echo $(printf '%s' hello\\ world\npwd)", "pwd"),
    ] {
        for syntax in [ShellSyntax::Bash, ShellSyntax::Posix] {
            for bounded in [false, true] {
                let asks = asks_with(line, syntax, ExecutableNames::EXACT, bounded);
                assert!(!asks.iter().any(|ask| ask.unreadable), "{line:?}: {asks:?}");
                assert!(
                    asks.iter().any(|ask| ask.kind == PermissionKind::Bash
                        && ask.patterns.iter().any(|pattern| pattern == inner)),
                    "missing {inner:?} for {line:?}: {asks:?}"
                );
            }
        }
    }
}

/// dash has no `&>`, `&>>`, `|&` or `<<<`: it reads `cmd &>/dev/null git
/// push` as `cmd &` followed by `>/dev/null git push`.
#[test]
fn review_eleven_bash_only_redirects_are_unreadable_under_posix() {
    for line in [
        "sh -c 'echo &>/dev/null git push'",
        "dash -c 'echo &>/dev/null git push'",
        "sh -c 'true &>>/dev/null git push'",
        "sh -c 'echo &> /dev/null git push --force'",
        "sh -c 'echo a |& git push'",
        "sh -c 'cat <<<x git push'",
        "watch 'echo &>/dev/null git push'",
        "env sh -c 'echo &>/dev/null git push'",
        "timeout 5 sh -c 'echo &>/dev/null git push'",
    ] {
        assert!(unreadable(line), "{line}");
    }
    for line in [
        "echo &>/dev/null git push",
        "true &>>/dev/null git push",
        "echo a |& git push",
        "cat <<<x git push",
    ] {
        assert!(
            unreadable_with(line, ShellSyntax::Posix, ExecutableNames::EXACT),
            "{line}"
        );
    }
}

#[test]
fn review_eleven_bash_only_redirects_stay_readable_under_bash() {
    for line in [
        "ls &>/dev/null",
        "ls &>>log.txt",
        "ls |& cat",
        "cat <<<x",
        "bash -c 'ls &>/dev/null'",
        "sh -c 'ls >/dev/null 2>&1'",
    ] {
        assert!(readable(line), "{line}");
    }
}

/// Native Windows programs look environment names up regardless of letter
/// case, so `editor` there is `EDITOR`. A name set for a command, exported
/// or set by a launcher is inert only when its uppercase spelling is.
#[test]
fn review_eleven_windows_lowercase_environment_names_are_unreadable() {
    let windows = ExecutableNames::WINDOWS;
    let lines = [
        "editor='printf HIDDEN' git commit",
        "export editor='printf HIDDEN'; git commit",
        "env editor='printf HIDDEN' git commit",
        "node_options='--import=data:text/javascript,x' node x.js",
        "visual=x git commit",
        "pager=x git log",
        "rustc_wrapper=./w cargo build",
        "sudo editor=x git commit",
    ];
    for line in lines {
        assert!(unreadable_with(line, ShellSyntax::Bash, windows), "{line}");
    }
    // Linux and macOS keep names case-sensitive, so a lowercase name is a
    // different variable that these programs never read. A scan made on a
    // Windows host always reads names the Windows way, whatever its program
    // lookup rules, so this half applies only elsewhere.
    if cfg!(windows) {
        return;
    }
    let macos = ExecutableNames {
        fold_case: true,
        strip_exe: false,
    };
    for line in lines {
        assert!(
            readable_with(line, ShellSyntax::Bash, ExecutableNames::EXACT),
            "{line}"
        );
        assert!(readable_with(line, ShellSyntax::Bash, macos), "{line}");
    }
}

/// Names whose uppercase spelling is inert stay readable on Windows, and so
/// do shell variables that are never exported.
#[test]
fn review_eleven_windows_inert_names_stay_readable() {
    let windows = ExecutableNames::WINDOWS;
    for line in [
        "TERM=xterm git log",
        "term=xterm git log",
        "x=1; echo $x",
        "PATH=/usr/bin git status",
    ] {
        assert!(readable_with(line, ShellSyntax::Bash, windows), "{line}");
    }
}
