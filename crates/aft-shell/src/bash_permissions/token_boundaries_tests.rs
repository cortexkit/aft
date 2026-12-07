//! Token ends the shell and tree-sitter-bash disagree on: a backslash-newline
//! inside double quotes, the closing quote of an ANSI-C string, and the
//! closing brace of a `${…}` expansion. Each row below once hid `git push`
//! from the scanner, because the grammar ended a token later than bash
//! does and the command landed inside it. The tests only scan the text;
//! nothing is executed.

use super::{
    executable_case::ExecutableNames, indirect::ShellSyntax, scan::scan_with_syntax_and_names,
    PermissionAsk, PermissionKind,
};
use std::collections::HashSet;
use std::path::Path;

/// Run `check` on the scan of `line` in each syntax, with no known launch
/// environment and with a bounded one, and report every mode it fails in.
fn in_launch_modes(
    line: &str,
    syntaxes: &[ShellSyntax],
    names: ExecutableNames,
    check: impl Fn(&[PermissionAsk]) -> bool,
) {
    let cwd = Path::new("/workspace/project");
    let launch = HashSet::from(["PATH".to_owned(), "HOME".to_owned()]);
    let mut unexpected = Vec::new();
    for &syntax in syntaxes {
        for launch in [None, Some(&launch)] {
            let asks = scan_with_syntax_and_names(line, cwd, cwd, None, syntax, names, launch);
            if !check(&asks) {
                unexpected.push((syntax == ShellSyntax::Posix, launch.is_some(), asks));
            }
        }
    }
    assert!(
        unexpected.is_empty(),
        "{line:?} (POSIX, bounded, asks): {unexpected:?}"
    );
}

const BOTH: &[ShellSyntax] = &[ShellSyntax::Bash, ShellSyntax::Posix];

fn assert_unreadable(line: &str) {
    for names in [ExecutableNames::EXACT, ExecutableNames::WINDOWS] {
        in_launch_modes(line, BOTH, names, |asks| {
            asks.iter()
                .any(|ask| ask.kind == PermissionKind::Bash && ask.unreadable)
        });
    }
}

/// Readable, and the programs named by the line's Bash asks are exactly
/// `expected` (the `*` ask of an assignment or builtin is not a program).
fn assert_programs(line: &str, syntaxes: &[ShellSyntax], expected: &[&str]) {
    in_launch_modes(line, syntaxes, ExecutableNames::EXACT, |asks| {
        !asks.iter().any(|ask| ask.unreadable)
            && asks
                .iter()
                .filter(|ask| ask.kind == PermissionKind::Bash && ask.reason.is_none())
                // Skip leading `NAME=value` words to reach the program.
                .filter_map(|ask| {
                    ask.patterns
                        .first()?
                        .split_whitespace()
                        .find(|word| !word.contains('='))
                })
                .filter(|program| *program != "*")
                .collect::<HashSet<_>>()
                == expected.iter().copied().collect()
    });
}

/// Bash deletes a backslash-newline inside double quotes before it looks for
/// `$(`, `$((` or `$[`, so `"$\<newline>(…)"` is a command substitution.
/// The grammar reads a bare `$` and separate string text.
const REVIEW_13_CONTINUATION_IN_DOUBLE_QUOTES: &[&str] = &[
    // B_dq
    "echo \"$\\\n(git push)\"",
    // B_dq_a
    "echo \"a$\\\n(git push)\"",
    // B_dq_twice
    "echo \"$\\\n\\\n(git push)\"",
    // B_dq_assign
    "x=\"$\\\n(git push)\"",
    // B_dq_test
    "[[ -n \"$\\\n(git push)\" ]]",
    // B_dq_case
    "case \"$\\\n(git push)\" in *) ;; esac",
    // B_dq_shc
    "sh -c 'echo \"$\\\n(git push)\"'",
    // B2_arith_var
    "x='a[$(git push)]'; echo \"$\\\n((x))\"",
    // B2_arith_brack
    "x='a[$(git push)]'; echo \"$\\\n[x]\"",
    // B2_herestr
    "cat <<< \"$\\\n(git push)\"",
    // B2_procsub
    "cat <(echo \"$\\\n(git push)\")",
    // B2_nested
    "echo \"$(echo \"$\\\n(git push)\")\"",
];

/// Bash closes `$'…'` at the first quote after an even run of backslashes;
/// the grammar treats any `\'` as escaped and runs on to a later quote.
const REVIEW_13_ANSI_C_CLOSING_QUOTE: &[&str] = &[
    // A_bs2
    "echo $'\\\\' ; git push ; echo ' #'",
    // A_bs2_and
    "echo $'a\\\\' && git push && echo ' #'",
    // A_bs2_assign
    "x=$'\\\\' ; git push ; y=' #'",
    // A_bs2_launcher
    "nohup echo $'\\\\' ; git push ; echo ' #'",
    // A_bs4
    "echo $'\\\\\\\\' ; git push ; echo ' #'",
    // A_bs2_nl
    "echo $'\\\\'\ngit push\necho '",
    // A_bs2_shc
    "bash -c \"echo \\$'\\\\\\\\' ; git push ; echo ' #'\"",
    // A_trap
    "trap \"echo \\$'\\\\\\\\' ; git push ; echo ' #'\" EXIT",
    // A2_herestr
    "cat <<< $'\\\\' ; git push ; echo ' #'",
    // A2_cmdsub
    "echo $(echo $'\\\\' ; git push ; echo ' #'\n)",
    // A2_redirect
    "echo a > $'\\\\' ; git push ; echo ' #'",
    // A2_concat
    "echo a$'\\\\'b ; git push ; echo ' #'",
];

/// Bash closes `${…}` at the first plain `}`; the grammar's operand tokens
/// skip to a later `}` past a `(` or a `{`. Backtick rows carry the same
/// expansion inside a plain backtick body.
const REVIEW_13_BRACED_EXPANSION_END: &[&str] = &[
    // E_paren_semi
    "echo ${x:-(}; git push; #)a}",
    // E_paren_nl
    "echo ${x:-(}\ngit push\n#)a}",
    // E_paren_minus
    "echo ${x-(}; git push; #)a}",
    // E_paren_plus
    "echo ${x:+(}; git push; #)a}",
    // E_paren_plus2
    "echo ${x+(}; git push; #)a}",
    // E_paren_dq
    "echo \"${x:-(}\"; git push; #)a}\"",
    // E_paren_set
    "x=1; echo ${x:+(}; git push; #)a}",
    // E_paren_assign
    "y=${x:-(}; git push; #)a}",
    // E_paren_shc
    "sh -c 'echo ${x:-(}; git push; #)a}'",
    // E_paren_herestr
    "cat <<< ${x:-(}; git push; #)a}",
    // E_paren_bt
    "echo `echo ${x:-(}; git push; #)a}`",
    // E_slash_brace
    "echo ${x/{}; git push; #/y}",
    // E_slash2_brace
    "echo ${x//{}; git push; #/y}",
    // E_slash_repl_paren
    "echo ${x/a/(}; git push; #)a}",
    // E_hash_brace
    "echo ${x#{}; git push; #}",
    // E_pct_brace
    "echo ${x%{}; git push; #}",
    // E_hash2_brace
    "echo ${x##{}; git push; #}a}",
    // E_upper_brace
    "echo ${x^^{}; git push; #}a}",
    // E2_pctpct
    "echo ${x%%{}; git push; #}",
    // E2_commas
    "echo ${x,,{}; git push; #}",
    // E2_hash_nl
    "echo ${x#{}\ngit push\n#}",
    // E2_array
    "echo ${x[0]:-(}; git push; #)a}",
    // E2_positional
    "echo ${1:-(}; git push; #)a}",
    // E2_dq_hash
    "echo \"${x#{}\"; git push; #}\"",
];

#[test]
fn review_13_continuation_in_double_quotes_is_unreadable() {
    for line in REVIEW_13_CONTINUATION_IN_DOUBLE_QUOTES {
        assert_unreadable(line);
    }
}

#[test]
fn review_13_ansi_c_string_past_its_closing_quote_is_unreadable() {
    for line in REVIEW_13_ANSI_C_CLOSING_QUOTE {
        assert_unreadable(line);
    }
}

#[test]
fn review_13_braced_expansion_past_bash_closing_brace_is_unreadable() {
    for line in REVIEW_13_BRACED_EXPANSION_END {
        assert_unreadable(line);
    }
}

#[test]
fn token_boundaries_refuse_continuations_in_double_quotes() {
    for line in [
        "echo \"first\\\nsecond\"",
        "echo \"$\\\nHOME\"",
        "item=\"first\\\nsecond\"; echo \"$item\"",
        "echo \"$(printf first \\\n second)\"",
    ] {
        assert_unreadable(line);
    }
}

#[test]
fn token_boundaries_refuse_continuations_beside_an_escaped_blank() {
    assert_unreadable("echo first\\ \\\nsecond");
}

#[test]
fn token_boundaries_refuse_an_ansi_c_token_that_passes_its_closing_quote() {
    // The run of two backslashes leaves the next quote unescaped. The
    // remaining text cannot belong to this ANSI-C token.
    let line = r"echo $'a\\' tail'";
    assert!(super::heredoc::parse_unchecked(line).is_some());
    assert!(super::scan::parse_tree(line).is_none());
    assert_unreadable(line);
}

#[test]
fn token_boundaries_require_plain_braced_parameter_operands() {
    for line in [
        "echo ${x:-$HOME}",
        "echo ${x:-${HOME}}",
        r#"echo "${x:-'text'}""#,
        r#"echo "${x:-"text"}""#,
        r#"echo "${x:-a\ b}""#,
        r#"echo "${x:-a(b)}""#,
        r#"echo "${x:-a{b}}""#,
        r#"printf '%s' "${VALUE:-{one,two}}""#,
    ] {
        assert_unreadable(line);
    }
}

#[test]
fn token_boundaries_keep_simple_quoted_words_and_expansions_readable() {
    for (line, program) in [
        (r#"echo "$HOME/x""#, "echo"),
        ("echo ${HOME}", "echo"),
        ("echo ${x:-default}", "echo"),
        (r#"cd "${dir}" && ls"#, "ls"),
        (r#"echo "${#arr}""#, "echo"),
        ("echo 'first\\\nsecond'", "echo"),
    ] {
        assert_programs(line, BOTH, &[program]);
    }
    assert_programs(
        "echo first # comment \\\nprintf second",
        BOTH,
        &["echo", "printf"],
    );
    // The scanner already declines ANSI-C quoting in POSIX mode.
    let bash = &[ShellSyntax::Bash];
    assert_programs(r"printf $'a\tb\n'", bash, &["printf"]);
    assert_programs(r"printf $'a\'b'", bash, &["printf"]);
    assert_programs(r"printf $'a\\'", bash, &["printf"]);
    assert_programs(r"IFS=$'\n' read -r line", bash, &["read"]);
    // An odd run of backslashes escapes the quote, so the string closes at
    // the second quote and the program after it is listed.
    assert_programs(r"echo $'\'' ; git push ; echo ' #'", bash, &["echo", "git"]);
    // Standalone `IFS=` changes protected shell state and stays refused.
    assert_unreadable(r"IFS=$'\n'");
}
