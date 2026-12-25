//! Token ends the shell and tree-sitter-bash disagree on: a backslash-newline
//! inside double quotes, the closing quote of an ANSI-C string, the closing
//! brace of a `${…}` expansion, the end of a `case`, `[[ == ]]` or `[[ =~ ]]`
//! pattern, and bash 3.2's end of `$(…)` and `<(…)`. Each row below once hid
//! `git push` from the scanner, because bash ended a token at a different
//! place than the grammar and the command landed inside the grammar's
//! token. The tests only scan the text; nothing is executed. The comment
//! above each row names the security review probe that found it.

use super::{
    executable_case::ExecutableNames, indirect::ShellSyntax, scan::scan_with_syntax_and_names,
    PermissionAsk, PermissionKind,
};
use std::collections::HashSet;
use std::path::Path;

/// Run `check` on the scan of `line` in each syntax, with no known launch
/// environment and with a bounded one, and report every mode it fails in.
pub(super) fn in_launch_modes(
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

pub(super) fn assert_unreadable(line: &str) {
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
    assert_programs_with_names(line, syntaxes, expected, ExecutableNames::EXACT);
}

pub(super) fn assert_programs_with_names(
    line: &str,
    syntaxes: &[ShellSyntax],
    expected: &[&str],
    names: ExecutableNames,
) {
    in_launch_modes(line, syntaxes, names, |asks| {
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

/// The grammar's `case` and `[[ == ]]` pattern token has no quote state and
/// lets `\\` escape the blank after it. Bash closes the quote, or ends the
/// word at that blank, and runs the text the grammar kept inside a string or
/// inside the pattern.
const REVIEW_14_GLOB_PATTERN_END: &[&str] = &[
    // E1_dbl
    "[[ x == ab'c ]] && echo ']] ; git push ; echo ' #'",
    // E1_semi
    "[[ x == ab'c ]]; echo ']] ; git push ; echo ' #'",
    // E1_ne
    "[[ x != ab'c ]] || echo ']] ; git push ; echo ' #'",
    // E1_ansi
    "[[ x == ab$'c ]] && echo ']] ; git push ; echo ' #'",
    // E1_dbl2
    "[[ x == ab'c ]] && echo ' ]] ; git push ; echo ' #'",
    // E1_semi2
    "[[ x == ab'c ]]; echo ' ]] ; git push ; echo ' #'",
    // E1_ne2
    "[[ x != ab'c ]] || echo ' ]] ; git push ; echo ' #'",
    // E1_ansi2
    "[[ x == ab$'c ]] && echo ' ]] ; git push ; echo ' #'",
    // E1_case2
    "case 'bc) echo ' in *b'c) echo ') (git push ; echo ' ;; esac; case y in de'f) ;; esac",
    // E1_case2_open
    "case 'bc) echo ' in (*b'c) echo ') (git push ; echo ' ;; esac; case y in (de'f) ;; esac",
    // E1_shc2
    r#"bash -c "[[ x == ab'c ]] && echo ' ]] ; git push ; echo ' #'""#,
    // E1_nohup
    r#"nohup bash -c "[[ x == ab'c ]]; echo ' ]] ; git push ; echo ' #'""#,
    // E2_brace, E2_brace_tree, E2_brace_win
    r"[[ x == [[a\\ ]];{git,push};: ]]",
    // E2_brace_ne
    r"[[ x != [[a\\ ]];{git,push};: ]]",
    // E2_bare
    r"[[ x == [[a\\ ]];git;: ]]",
];

/// The grammar's `[[ =~ ]]` and `[[ = ]]` regex token treats `"` as a plain
/// byte, lets a backslash escape inside `'…'`, and counts quoted brackets.
/// Bash's `]]` and the command after it then sit inside the grammar's token
/// or string.
const REVIEW_14_REGEX_END: &[&str] = &[
    // R1_dq
    r#"[[ x =~ a" ]] && echo "]] ; git push ; echo " #""#,
    // R1_eq
    r#"[[ x = a" ]] && echo "]] ; git push ; echo " #""#,
    // R1_dq2
    r#"[[ x =~ a" ]] && echo " ]] ; git push ; echo " #""#,
    // R1_eq2
    r#"[[ x = a" ]] && echo " ]] ; git push ; echo " #""#,
    // R2_sqbs, R2_posix, R2_tree
    r"[[ x =~ '[[a\' ]] ; git push ; echo ' ]] #'",
    // R2_eq
    r"[[ x = '[[a\' ]] ; git push ; echo ' ]] #'",
    // R2_shc
    r#"sh -c "[[ x =~ '[[a\\' ]] ; git push ; echo ' ]] #'""#,
    // R3_sqparen, R3_posix, R3_tree
    "[[ x =~ ([[ '(' ) ]] ; git push ; '' ]]",
];

/// Bash 3.2 ends `$(…)` and `<(…)` at the first `)` its parenthesis count
/// reaches. It does not skip heredoc text, and it does not start a comment at
/// a `#` right after `;` or `&`, so the rest of the body runs as top-level
/// commands.
const REVIEW_14_BASH_3_2_SUBSTITUTION_END: &[&str] = &[
    // C32_hd, C32_hd_tree
    "echo $(cat <<'EOF'\n)\ngit push\nEOF\n)",
    // C32_hd_unq
    "echo $(cat <<EOF\n)\ngit push\nEOF\n)",
    // C32_hd_assign
    "x=$(cat <<'EOF'\n)\ngit push\nEOF\n)",
    // C32_procsub
    "cat <(cat <<'EOF'\n)\ngit push\nEOF\n)",
    // C32_semihash, C32_semihash_tree
    "echo $(echo a;# ) ; git push\n)",
    // C32_amphash
    "echo $(echo a&# ) ; git push\n)",
];

/// Lines that run `git push` and were already unreadable for other reasons:
/// a comment inside arithmetic, a `$`-prefixed backtick substitution, an
/// escaped backtick inside a backtick body, and `==` or `=~` as a command
/// argument.
const REVIEW_14_ALREADY_UNREADABLE: &[&str] = &[
    // A1_base
    "b=2; (( $b#1 )); git push\n))",
    // A1_cmd
    "(( 1 #)); git push\n))",
    // BT_a
    r"echo $`echo \\'; git push; echo \\'`",
    // BT_c
    "echo $`echo '`; git push; echo '` #'",
    // BT_dq
    r#"echo "$`echo \`git push\``""#,
    // BT_l2
    r"echo $`echo \`git push\` `",
    // BT_ctl_plain
    r"echo `echo \`git push\` `",
    // CMD_eqeq
    "( echo == a ; git push )",
    // CMD_eqtilde
    "( echo =~ a ; git push )",
];

#[test]
fn review_14_glob_pattern_past_bash_word_end_is_unreadable() {
    for line in REVIEW_14_GLOB_PATTERN_END {
        assert_unreadable(line);
    }
}

#[test]
fn review_14_regex_past_bash_word_end_is_unreadable() {
    for line in REVIEW_14_REGEX_END {
        assert_unreadable(line);
    }
}

#[test]
fn review_14_substitution_bash_3_2_closes_early_is_unreadable() {
    for line in REVIEW_14_BASH_3_2_SUBSTITUTION_END {
        assert_unreadable(line);
    }
}

#[test]
fn review_14_lines_refused_for_other_reasons_stay_unreadable() {
    for line in REVIEW_14_ALREADY_UNREADABLE {
        assert_unreadable(line);
    }
}

#[test]
fn token_boundaries_refuse_patterns_with_quotes_escapes_or_blanks() {
    // Each quote, backslash or blank here sits inside the grammar's pattern
    // or regex token rather than in a separate string or word.
    for line in [
        "[[ x == *b'c ]]",
        "case x in *b'c) echo sample ;; esac",
        r#"[[ x =~ a"b" ]]"#,
        r"[[ x =~ a\.b ]]",
        "[[ x =~ (a b) ]]",
    ] {
        assert_unreadable(line);
    }
}

#[test]
fn token_boundaries_refuse_substitutions_bash_3_2_may_close_early() {
    for line in [
        // A heredoc body holding a byte that counting reacts to, in each
        // substitution form, or a terminator line that is not exact.
        "echo $(cat <<'EOF'\nsample (text\nEOF\n)",
        "value=$(cat <<EOF\nsample's text\nEOF\n)",
        "cat <(cat <<EOF\nsample \"text\nEOF\n)",
        "echo sample > >(cat <<EOF\nsample # text\nEOF\n)",
        "echo $(cat <<EOF\nsample $HOME\nEOF\n)",
        "echo $(cat <<EOF\nsample \\ text\nEOF\n)",
        "echo $(cat <<EOF\nsample `text\nEOF\n)",
        "echo $(cat <<-EOF\nsample\n\tEOF\n)",
        // A `#` outside quotes, whether or not it starts a comment.
        "echo $(echo sample;# comment\n)",
        "echo $(echo sample &# comment\n)",
        "echo $(echo sample # comment\n)",
        "echo $(echo sample#text)",
        "echo $(echo ${#HOME})",
        // A `case` statement, or a `)` or `#` in quotes other than plain ones.
        "echo $(case x in x) echo sample ;; esac)",
        "echo sample > >(echo $')')",
        "echo $(echo $'#')",
        r#"cat <(echo "\)")"#,
        r#"cat <(echo "$@)")"#,
        r#"echo $(echo "${HOME})")"#,
        r#"echo $(echo "$(echo a)")"#,
        "echo $(echo `echo \\)`)",
    ] {
        assert_unreadable(line);
    }
}

#[test]
fn token_boundaries_keep_simple_patterns_and_substitutions_readable() {
    let bash = &[ShellSyntax::Bash];
    assert_programs(r#"case "$x" in *.rs) cargo test ;; esac"#, BOTH, &["cargo"]);
    assert_programs("case $f in [a-z]*|x) ls ;; esac", BOTH, &["ls"]);
    assert_programs("[[ $x == *foo* ]] && echo y", bash, &["[[", "echo"]);
    assert_programs("[[ -n $x ]] && ls", bash, &["[[", "ls"]);
    assert_programs("[[ $x =~ ^[0-9]+$ ]] && echo y", bash, &["[[", "echo"]);
    assert_programs(r#"echo "$(git rev-parse HEAD)""#, BOTH, &["echo", "git"]);
    assert_programs("diff <(sort a) <(sort b)", bash, &["diff", "sort"]);
    assert_programs("echo sample # outside substitution", BOTH, &["echo"]);
    // A `)` or `#` inside plain quotes is counted the same way by bash 3.2.
    assert_programs("echo $(echo ')#')", BOTH, &["echo"]);
    assert_programs(r#"echo $(echo "$HOME)#")"#, BOTH, &["echo"]);
    assert_programs("diff <(grep -E '^#{2} ' a) b", bash, &["diff", "grep"]);
}

#[test]
fn token_boundaries_keep_plain_heredoc_bodies_in_substitutions_readable() {
    let commit = "git commit -m \"$(cat <<'EOF'\nfix: subject\n\nbody text, more: yes.\nEOF\n)\"";
    assert_programs(commit, BOTH, &["git", "cat"]);
    assert_programs(
        "cat <(cat <<EOF\nplain\nEOF\n)",
        &[ShellSyntax::Bash],
        &["cat"],
    );
}

#[test]
fn token_boundaries_refuse_heredoc_bodies_bash_3_2_counts_differently() {
    for body in ["fix (scope", "fix) scope", "it's", "a \"quote\""] {
        assert_unreadable(&format!("git commit -m \"$(cat <<'EOF'\n{body}\nEOF\n)\""));
    }
}

/// The grammar ends a word at the closing quote or brace when a backslash
/// follows. The shell reads on, so the parts are one word.
#[test]
fn token_boundaries_join_a_word_the_grammar_cuts_in_two() {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().canonicalize().unwrap();
    let key = project.with_file_name("aft-fixture-key");
    let folder = project.parent().unwrap().display();
    for line in [
        format!(r"cat '{folder}/aft-fixture-ke'\y"),
        format!("cat \"{folder}/aft-fixture-ke\"\\y"),
        format!(r"cat '{folder}/aft-fixture-'\k'e'\y x"),
        format!(r"cat < '{folder}/aft-fixture-ke'\y"),
        format!(r"cat x > out '{folder}/aft-fixture-ke'\y"),
        format!(r"'ca'\t {folder}/aft-fixture-key"),
    ] {
        // Only single quotes keep the backslashes of a Windows folder.
        if cfg!(windows) && !line.contains(&format!("'{folder}")) {
            continue;
        }
        let (_, targets) = super::scan::capture_escape_argument_targets(|| {
            super::scan::scan_with_project_root(&line, &project, &project)
        });
        let redirect = line.contains('<') || line.contains('>');
        assert!(
            redirect || targets.iter().any(|target| target.path == key),
            "{line}: {targets:?}"
        );
        // An ask also shows a program's name as it is typed.
        if !line.starts_with('\'') {
            assert_programs(&line, BOTH, &["cat"]);
        }
    }
    for line in [
        r"cat a.m\d",
        r"cat 'a.m'd",
        r#"cat 'a.m'"d" "a"'b'c"#,
        r"cat 'it'\''s'",
        r"cat 'a.m' \d",
        r#"cat "$HOME"/a"#,
        r"cat *.md[ab]",
        r"cat [a]\d*",
        r"for f in 'a.m'\d x; do cat x; done",
    ] {
        assert_programs(line, BOTH, &["cat"]);
    }
    assert_unreadable("cat 'a.m'\\\nd");
}

/// After an expansion in the same word, the grammar ends the word at the next
/// `$` when text follows the name. The shell reads one word.
#[test]
fn token_boundaries_join_a_word_cut_at_a_later_variable() {
    for line in [
        "cat $a/$b/$c",
        "cat $S/$n.log",
        "cat $S/$n.log $S/$n-x.$m.txt",
        "cat x$a/$b,$c:d",
        "cat $S/$1.log > out.txt",
        "cat \"$S\"/$n.log",
        "cat $S/$1",
        "cat $S/$1 $S/$2 > out.txt",
        "cat $S/$?.log",
        "cat $S/$?",
        "cat $S/$n*",
        "cat $S/$n?.$1*",
        "cat $S/$n~",
        "cat $S/$n! $S/$n^",
        "for f in $a/$b.x; do cat $f; done",
    ] {
        assert_programs(line, BOTH, &["cat"]);
    }
    // One word, so the text behind the name is no argument of its own.
    let folders = |line: &str| {
        super::scan::scan_with_project_root(
            line,
            std::path::Path::new("."),
            std::path::Path::new("."),
        )
        .into_iter()
        .filter(|ask| ask.kind == super::PermissionKind::ExternalDirectory)
        .map(|ask| ask.patterns)
        .collect::<Vec<_>>()
    };
    for (written, braced) in [
        ("$n./../../aft-fixture-key", "${n}./../../aft-fixture-key"),
        (
            "$1/../../../aft-fixture-key",
            "${1}/../../../aft-fixture-key",
        ),
        (
            "$?/../../../aft-fixture-key",
            "${?}/../../../aft-fixture-key",
        ),
        (
            "$n*/../../../aft-fixture-key",
            "${n}*/../../../aft-fixture-key",
        ),
        (
            "$n?/../../../aft-fixture-key",
            "${n}?/../../../aft-fixture-key",
        ),
    ] {
        for start in ["$S/", "$HOME/", "/srv/$S/"] {
            for program in ["touch", "cat", "rm -r"] {
                let written = format!("{program} {start}{written}");
                let braced = format!("{program} {start}{braced}");
                assert_eq!(folders(&written), folders(&braced), "{written}");
            }
        }
    }
    for line in ["cat $S/$12.log", "cat $S/$1a", "cat $S/$1_b.log"] {
        assert_unreadable(line);
    }
    // `:h` changes the value in zsh, wherever the variable stands.
    let readable = |line: &str| {
        !super::scan::scan_with_project_root(
            line,
            std::path::Path::new("."),
            std::path::Path::new("."),
        )
        .iter()
        .any(|ask| ask.unreadable)
    };
    assert_eq!(readable("cat $S/$n:h"), readable("cat x$n:h"));
}

/// The grammar reads the line after a longer pipeline as arguments of its last
/// command. The shell starts a command there.
#[test]
fn token_boundaries_end_a_long_pipeline_at_its_line() {
    for line in [
        "ls | grep a | head -3\nrm x 2>&1",
        "ls | grep a | head -3 \n\nrm x 2>&1",
        "ls | grep a | head -3\n# next\nrm x 2>&1",
    ] {
        assert_programs(line, BOTH, &["ls", "grep", "head", "rm"]);
    }
    assert_programs(
        "ls | grep a | head -3 \\\n -v 2>&1",
        BOTH,
        &["ls", "grep", "head"],
    );
    // A heredoc in another line changes nothing.
    for line in [
        "ls | grep a | head -3\nrm - <<'E'\nprint(1)\nE",
        "ls | grep a | head -3\nrm - <<E 2>&1\nls | b | c\ngit push\nE\n",
        "ls <<E\nls | b | c\ngit push\nE\ngrep b | grep a | head -3\nrm x 2>&1",
    ] {
        let expected: &[&str] = if line.contains("grep b") {
            &["ls", "grep", "grep", "head", "rm"]
        } else {
            &["ls", "grep", "head", "rm"]
        };
        assert_programs(line, BOTH, expected);
    }
    assert_programs(
        "ls | grep a | head -3\nrm x <<< 'a << b'",
        &[ShellSyntax::Bash],
        &["ls", "grep", "head", "rm"],
    );
}
