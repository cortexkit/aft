//! Heredoc boundary cases for the shared bash parse, checked end to end
//! through the permission scanner and the runon directory walker.

#[cfg(unix)]
use std::path::Path;

use crate::bash_permissions::scan::scan_with_project_root;
#[cfg(unix)]
use crate::bash_permissions::scan::top_level_directory_targets;
use crate::bash_permissions::{PermissionAsk, PermissionKind};

fn asks(command: &str) -> Vec<PermissionAsk> {
    let project = tempfile::tempdir().unwrap();
    scan_with_project_root(command, project.path(), project.path())
}

fn patterns(command: &str) -> Vec<String> {
    asks(command)
        .into_iter()
        .flat_map(|ask| ask.patterns)
        .collect()
}

/// The scanner's parse-failure ask: one bash ask for `*`.
fn fails_closed(command: &str) -> bool {
    patterns(command) == ["*"]
}

/// `command` reaches the host as its own bash ask, so rules for it apply.
fn reaches(command: &str, expected: &str) -> bool {
    patterns(command).iter().any(|pattern| pattern == expected)
}

#[test]
fn ssh_quoted_argument_with_heredoc_keeps_its_remote_commands() {
    for (opener, remote) in [
        ("ssh h 'echo hi'", "echo hi"),
        (
            r#"ssh h 'sh -c '\''exec echo -p"$PW" hi'\'''"#,
            r#"echo -p"$PW" hi"#,
        ),
        (
            r"ssh h 'docker exec -i db sh -c '\''exec echo hi'\'''",
            "echo hi",
        ),
    ] {
        let with_body = format!("{opener} <<'SQL'\nSELECT 1;\nSELECT 2;\nSQL");
        let delegated = |command: &str| {
            let asks = asks(command);
            assert!(
                asks.iter()
                    .all(|ask| !ask.unreadable && ask.kind == PermissionKind::Bash),
                "{command:?}: {asks:?}"
            );
            assert!(asks.iter().any(|ask| ask
                .patterns
                .iter()
                .any(|p| p == command.trim_end_matches('\n'))));
            asks.into_iter()
                .filter(|ask| ask.always != ["ssh *"])
                .flat_map(|ask| ask.patterns)
                .collect::<Vec<_>>()
        };
        let expected = delegated(opener);
        assert!(
            expected.iter().any(|p| p == remote),
            "{opener:?}: {expected:?}"
        );
        assert_eq!(
            delegated(&format!("{with_body}\n")),
            expected,
            "{with_body:?}"
        );
    }
}

#[test]
fn a_quoted_join_before_a_heredoc_does_not_hide_local_commands() {
    let deny = glob::Pattern::new("rm *").unwrap();
    for command in [
        "echo 'a'\\''b' ; rm -rf x <<EOF\nbody\nEOF\n",
        "cat 'x'\\''y' <<EOF\nrm -rf body_data\nEOF\nrm -rf x\n",
    ] {
        let asks = asks(command);
        assert!(asks.iter().all(|ask| !ask.unreadable), "{asks:?}");
        let denied: Vec<_> = asks
            .iter()
            .filter(|ask| ask.kind == PermissionKind::Bash)
            .flat_map(|ask| &ask.patterns)
            .filter(|pattern| deny.matches(pattern))
            .collect();
        assert!(!denied.is_empty(), "{command:?}: {asks:?}");
        assert!(
            denied.iter().all(|pattern| pattern.as_str() == "rm -rf x" || pattern.starts_with("rm -rf x <<")),
            "{command:?}: {asks:?}"
        );
    }
}

#[cfg(unix)]
fn assert_external_target(asks: &[PermissionAsk], expected: &str) {
    // Absolute targets are reported as written and `cd` targets resolved, so
    // compare both sides resolved: on macOS `/etc` is a link to `/private/etc`.
    let resolve = |path: &Path| crate::system_temp::resolve_with_existing_ancestors(path);
    let expected = resolve(Path::new(expected));
    assert!(
        asks.iter()
            .any(|ask| ask.kind == PermissionKind::ExternalDirectory
                && ask
                    .targets
                    .iter()
                    .any(|target| resolve(&target.path) == expected)),
        "missing target {expected:?}: {asks:?}"
    );
}

#[cfg(unix)]
#[test]
fn heredoc_output_redirect_on_the_opener_line_has_an_external_target() {
    assert_external_target(&asks("cat <<EOF >/etc/zz4\nbody\nEOF\n"), "/etc/zz4");
}

#[cfg(unix)]
#[test]
fn heredoc_stderr_redirect_before_and_has_an_external_target() {
    let asks = asks("cat <<EOF 2>/etc/zz5 && true\nbody\nEOF\n");
    assert_external_target(&asks, "/etc/zz5");
    assert!(asks
        .iter()
        .any(|ask| ask.kind == PermissionKind::Bash && ask.patterns == ["true"]));
}

#[test]
fn a_pipeline_after_the_heredoc_opener_has_its_own_command() {
    let asks = asks("cat <<EOF | grep body\nbody\nEOF\n");
    let bash: Vec<_> = asks
        .iter()
        .filter(|ask| ask.kind == PermissionKind::Bash)
        .collect();
    assert_eq!(bash.len(), 2, "{asks:?}");
    assert_eq!(bash[0].always, ["cat *"]);
    assert_eq!(bash[1].patterns, ["grep body"]);
    assert_eq!(bash[1].always, ["grep *"]);
    assert!(!bash.iter().any(|ask| ask.unreadable));
}

#[cfg(unix)]
#[test]
fn heredoc_arguments_include_the_external_operand() {
    let asks = asks("rm <<EOF -rf /etc\nbody\nEOF\n");
    assert_external_target(&asks, "/etc");
    let bash = asks
        .iter()
        .find(|ask| ask.kind == PermissionKind::Bash)
        .unwrap();
    assert_eq!(bash.patterns, ["rm -rf /etc"]);
    assert_eq!(bash.always, ["rm *"]);
}

#[test]
fn heredoc_arguments_match_the_deny_glob_for_an_in_project_operand() {
    let asks = asks("rm <<EOF -rf src\nbody\nEOF\n");
    let deny = glob::Pattern::new("rm -rf *").unwrap();
    assert!(
        asks.iter().any(|ask| ask.kind == PermissionKind::Bash
            && !ask.unreadable
            && ask.patterns.iter().any(|pattern| deny.matches(pattern))),
        "{asks:?}"
    );
    assert!(!asks
        .iter()
        .any(|ask| ask.kind == PermissionKind::ExternalDirectory));
}

#[test]
fn heredoc_arguments_preserve_order_in_bash_and_saved_allow_patterns() {
    let asks = asks("git stash <<EOF show\nbody\nEOF\n");
    let bash = asks
        .iter()
        .find(|ask| ask.kind == PermissionKind::Bash)
        .unwrap();
    assert_eq!(bash.patterns, ["git stash show"]);
    assert_eq!(bash.always, ["git stash show *"]);
}

#[test]
fn heredoc_arguments_with_a_leading_assignment_are_unreadable() {
    // The assignment changes which program runs, so a rebuilt `cat input`
    // pattern must not let a `cat *` allow rule approve it.
    for command in [
        "PATH=/tmp/bin cat <<EOF input\nbody\nEOF\n",
        "LD_PRELOAD=x.so rm <<EOF -rf src\nbody\nEOF\n",
    ] {
        let asks = asks(command);
        assert_eq!(asks.len(), 1, "{command:?}: {asks:?}");
        assert_eq!(asks[0].kind, PermissionKind::Bash);
        assert!(asks[0].unreadable, "{command:?}: {asks:?}");
    }
}

#[test]
fn ambiguous_arguments_on_the_heredoc_opener_line_are_unreadable() {
    let asks = asks("printf <<EOF >out word\nbody\nEOF\n");
    assert_eq!(asks.len(), 1, "{asks:?}");
    assert_eq!(asks[0].kind, PermissionKind::Bash);
    assert!(asks[0].unreadable, "{asks:?}");
    assert!(asks[0].always.is_empty());
}

#[cfg(unix)]
#[test]
fn number_as_a_file_redirect_resolves_against_the_current_directory() {
    assert_external_target(&asks("cd /etc && echo hi >2"), "/etc/2");
}

#[cfg(unix)]
#[test]
fn number_as_a_descriptor_is_not_a_file_redirect() {
    for command in ["cd /etc && echo hi >&2", "cd /etc && cat <&2"] {
        let asks = asks(command);
        assert_eq!(asks.len(), 2, "{asks:?}");
        assert_external_target(&asks, "/etc");
        assert_eq!(asks[0].targets.len(), 1, "{asks:?}");
        assert_eq!(asks[1].kind, PermissionKind::Bash);
        assert!(!asks[1].unreadable, "{asks:?}");
    }
}

#[test]
fn body_line_starting_with_the_delimiter_does_not_end_the_heredoc() {
    let command = "cat <<'END'\nENDING\nEND\ngit stash show; echo after";
    assert_eq!(
        patterns(command),
        [
            "cat <<'END'\nENDING\nEND",
            "cat",
            "git stash show",
            "echo after"
        ]
    );
}

#[test]
fn short_delimiter_prefix_of_a_code_line_does_not_end_the_heredoc() {
    let command = "cat <<'E'\nEffect.forkScoped(x)\nE\ngit stash show; echo after";
    assert_eq!(
        patterns(command),
        [
            "cat <<'E'\nEffect.forkScoped(x)\nE",
            "cat",
            "git stash show",
            "echo after"
        ]
    );
}

#[test]
fn controls_without_a_delimiter_prefix_still_reach_their_rules() {
    assert!(reaches(
        "cat <<'END'\nxENDING\nEND\ngit stash show; echo after",
        "git stash show"
    ));
    assert!(reaches(
        "cat <<'END'\nprobe\nEND\ngit stash show; echo after",
        "git stash show"
    ));
    assert!(reaches("git stash show; echo after", "git stash show"));
}

#[test]
fn heredoc_after_a_python_body_reaches_later_git_commands() {
    let command = "python3 - <<'E'\nimport json\nEffect.forkScoped(run)\nE_COUNT = 1\nE\ngit stash push -m wip; git stash pop";
    let patterns = patterns(command);
    assert!(
        patterns.iter().any(|p| p == "git stash push -m wip"),
        "{patterns:?}"
    );
    assert!(
        patterns.iter().any(|p| p == "git stash pop"),
        "{patterns:?}"
    );
    assert!(
        !patterns
            .iter()
            .any(|p| p.starts_with("import") || p.starts_with("E_COUNT")),
        "body lines are data, not commands: {patterns:?}"
    );
}

#[test]
fn leading_blanks_never_end_a_plain_heredoc() {
    // The shell keeps `  END` in the body, so `cat <<X` is body text too and
    // `git stash show` runs after the real terminator.
    let command = "cat <<END\n  END\ncat <<X\nEND\ngit stash show\nX\n";
    assert!(
        reaches(command, "git stash show"),
        "{:?}",
        patterns(command)
    );
    let tabs = "cat <<END\n\tEND\ncat <<X\nEND\ngit stash show\nX\n";
    assert!(reaches(tabs, "git stash show"), "{:?}", patterns(tabs));
}

#[test]
fn tab_stripping_heredoc_strips_tabs_but_not_spaces() {
    let tabs = "cat <<-END\n\tbody\n\tENDING\n\t\tEND\ngit stash show";
    assert!(reaches(tabs, "git stash show"), "{:?}", patterns(tabs));
    assert!(!reaches(tabs, "ENDING"));

    let spaces = "cat <<-END\n    END\ncat <<X\nEND\ngit stash show\nX\n";
    assert!(reaches(spaces, "git stash show"), "{:?}", patterns(spaces));
}

#[test]
fn quoted_and_escaped_delimiters_end_at_the_unquoted_word() {
    for opener in ["<<'END'", "<<\"END\"", "<<\\END", "<< 'END'", "<<END"] {
        let command = format!("cat {opener}\nENDING\nEND\ngit stash show");
        assert!(
            reaches(&command, "git stash show"),
            "{command:?}: {:?}",
            patterns(&command)
        );
        assert!(!reaches(&command, "ENDING"), "{command:?}");
    }
}

#[test]
fn delimiter_later_in_a_body_line_does_not_end_the_heredoc() {
    // A carriage return makes the input too irregular to repair, so that
    // line may only fail closed.
    let cr = "cat <<'END'\nEND\r\nEND\ngit stash show";
    assert!(
        fails_closed(cr) || reaches(cr, "git stash show"),
        "{:?}",
        patterns(cr)
    );
    for line in ["foo END", "END foo", "END;"] {
        let command = format!("cat <<'END'\n{line}\nEND\ngit stash show");
        assert!(
            reaches(&command, "git stash show"),
            "{command:?}: {:?}",
            patterns(&command)
        );
        assert!(!reaches(&command, "foo END"), "{command:?}");
    }
}

#[test]
fn backslash_newline_in_an_unquoted_body_is_never_followed() {
    // The shell reads `foo\` + `E` as the body line `fooE`, so the heredoc
    // ends at the later `E` and `cat <<X` is body text. The grammar ends the
    // body at the first `E`; the two readings disagree, so the scanner
    // refuses the parse.
    let command = "cat <<E\nfoo\\\nE\ncat <<X\nE\ngit stash show\nX\n";
    assert!(fails_closed(command), "{:?}", patterns(command));
    // A quoted body has no line joining, so the first `E` ends it.
    let quoted = "cat <<'E'\nfoo\\\nE\ngit stash show";
    assert!(reaches(quoted, "git stash show"), "{:?}", patterns(quoted));
}

#[test]
fn several_heredocs_on_one_line_never_hide_later_commands() {
    for command in [
        "cat <<A <<B\nA1\nA\nB1\nB\ngit stash show",
        "cat <<A <<B\nAx\nA\nBx\nB\ngit stash show",
    ] {
        assert!(
            reaches(command, "git stash show") || fails_closed(command),
            "{command:?}: {:?}",
            patterns(command)
        );
    }
    let separate = "cat <<A; cat <<B\nAx\nA\nBx\nB\ngit stash show";
    assert!(
        reaches(separate, "git stash show") || fails_closed(separate),
        "{:?}",
        patterns(separate)
    );
}

#[test]
fn missing_terminator_fails_closed() {
    assert!(fails_closed("cat <<'END'\nENDING\ngit stash show"));
    assert!(fails_closed("cat <<END\nfoo\ngit stash show"));
    assert!(fails_closed("cat <<-END\n  END\ngit stash show"));
}

#[test]
fn delimiters_the_grammar_reads_differently_fail_closed() {
    // The shell's delimiter is `EX`; the grammar stops at the closing quote.
    assert!(fails_closed("cat <<'E'X\nE\nEX\ngit stash show"));
}

// The runon directory walker only runs on Unix hosts.
#[cfg(unix)]
#[test]
fn runon_directory_walker_sees_cd_after_a_prefix_body_line() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().canonicalize().unwrap();
    let command = format!("cat <<'E'\nEND\nE\ncd '{}'", target.display());
    let targets = top_level_directory_targets(&command, Path::new("/"), &|_| true);
    assert_eq!(
        targets
            .into_iter()
            .map(|target| target.path)
            .collect::<Vec<_>>(),
        [target]
    );
}

/// Bash runs `git stash show` in each command passed here; the scanner must
/// report it as its own ask or refuse the parse, never leave it in a body.
fn never_hidden(command: &str) {
    assert!(
        reaches(command, "git stash show") || fails_closed(command),
        "{command:?}: {:?}",
        patterns(command)
    );
}

#[test]
fn carriage_return_and_other_blanks_after_the_delimiter_belong_to_the_word() {
    // Bash ends a word only at space, tab, newline or an operator, so the
    // delimiter here is `END` plus the control byte, and the second line ends
    // the body.
    for blank in ['\r', '\x0b', '\x0c'] {
        never_hidden(&format!(
            "cat <<END{blank}\nEND{blank}\ngit stash show\nEND\n"
        ));
        never_hidden(&format!(
            "cat <<'END'{blank}\nEND{blank}\ngit stash show\nEND\n"
        ));
    }
}

#[test]
fn backslash_newline_in_an_unquoted_body_fails_closed() {
    // Bash joins `EN\` + `D` into the terminator `END`.
    for command in [
        "cat <<END\nEN\\\nD\ngit stash show\nEND\n",
        "cat <<E\nE\\\n\ngit stash show\nE\n",
        "cat <<-END\n\tEN\\\nD\ngit stash show\nEND\n",
        "cat <<END\n\\\nEND\ngit stash show\nEND\n",
    ] {
        never_hidden(command);
        assert!(
            fails_closed(command),
            "{command:?}: {:?}",
            patterns(command)
        );
    }
}

#[test]
fn delimiters_with_expansion_characters_fail_closed() {
    for command in [
        "cat <<a${x:-b c}\na${x:-b c}\ngit stash show\na${x:-b\n",
        "cat <<a$[1 + 2]\na$[1 + 2]\ngit stash show\na$[1\n",
        "cat <<$E\n$E\ngit stash show\n",
        "cat <<a{b,c}\na{b,c}\ngit stash show\n",
        "cat <<a[b]\na[b]\ngit stash show\n",
        "cat <<a`b`\na`b`\ngit stash show\n",
    ] {
        never_hidden(command);
        assert!(
            fails_closed(command),
            "{command:?}: {:?}",
            patterns(command)
        );
    }
}

#[test]
fn backtick_in_an_unquoted_body_fails_closed() {
    for command in [
        "cat <<EOF\nversion: `git stash show`\nEOF\n",
        "cat <<EOF\n${x:-`git stash show`}\nEOF\n",
    ] {
        never_hidden(command);
        assert!(
            fails_closed(command),
            "{command:?}: {:?}",
            patterns(command)
        );
    }
    // A quoted body is plain text to bash, so Markdown code fences are fine.
    let quoted = "cat <<'EOF'\n```sh\nls `pwd`\n```\nEOF\ngit stash show";
    assert!(reaches(quoted, "git stash show"), "{:?}", patterns(quoted));
}

#[test]
fn command_substitution_in_an_unquoted_body_reaches_its_rules() {
    // The grammar parses `$(…)` inside an unquoted body, and the scanner
    // reports the command in it as its own ask.
    for command in [
        "cat <<EOF\n$(git stash show)\nEOF\n",
        "cat <<EOF\nx: $(git stash show)\nEOF\n",
        "cat <<EOF\n$(\ngit stash show\n)\nEOF\n",
        "cat <<EOF\n\"$(git stash show)\"\nEOF\n",
    ] {
        assert!(
            reaches(command, "git stash show"),
            "{command:?}: {:?}",
            patterns(command)
        );
    }
}

#[test]
fn unknown_arithmetic_in_an_unquoted_body_asks() {
    let command = "cat <<EOF\n$(( $(git stash show) ))\nEOF\n";
    assert!(super::parse_checked(command).is_some());
    assert!(asks(command).iter().any(|ask| ask.unreadable));
}

#[test]
fn heredoc_inside_backticks_fails_closed() {
    for command in [
        "echo `cat <<E\n`\ngit stash show\nE\n`\n",
        "echo `cat <<'E'\nx\nE\n`; git stash show",
    ] {
        never_hidden(command);
        assert!(
            fails_closed(command),
            "{command:?}: {:?}",
            patterns(command)
        );
    }
}

#[test]
fn rest_of_the_heredoc_line_must_end_at_its_newline() {
    // Bash reads the body only after the command line ends, so a quote,
    // substitution or line continuation left open moves the body start.
    for command in [
        "cat <<E $(\ngit stash show\n)\nE\n",
        "cat <<E \"\ngit stash show\n\"\nE\n",
        "cat <<E \\\ngit stash show\nE\n",
    ] {
        never_hidden(command);
    }
    let redirect = "cat <<'E' > \"out file.txt\"\nENDING\nE\ngit stash show";
    assert!(
        reaches(redirect, "git stash show"),
        "{:?}",
        patterns(redirect)
    );
}

#[test]
fn masking_runs_only_for_plainly_safe_input() {
    // The grammar ends these bodies early, and the input is not plain enough
    // to repair, so the scanner refuses instead of guessing.
    for command in [
        "cat <<'END'\nENDING\r\nEND\ngit stash show",
        "cat <<'END-X'\nEND-XY\nEND-X\ngit stash show",
    ] {
        assert!(
            fails_closed(command),
            "{command:?}: {:?}",
            patterns(command)
        );
    }
    // Without a grammar mismatch the same delimiter needs no repair.
    let direct = "cat <<'END-X'\nbody\nEND-X\ngit stash show";
    assert!(reaches(direct, "git stash show"), "{:?}", patterns(direct));
}

/// Inputs the checked parse refuses but tree-sitter parses cleanly: the
/// best-effort guards keep reading them as they did before the check.
/// (Two heredocs on one line, `cat <<A <<B`, fail the grammar's own parse
/// too, so those guards never saw such input.)
const UNCHECKED_SHAPES: [&str; 4] = [
    "cat <<\"$X\"\nx\n$X\n",
    "cat <<EOF\n`date`\nEOF\n",
    "cat <<E\nfoo\\\nE\n",
    "cat <<EOF\r\nx\nEOF\r\n",
];

fn refused_only_by_the_check(command: &str) {
    assert!(
        super::parse_checked(command).is_none(),
        "checked parse accepts {command:?}"
    );
    assert!(
        super::parse_unchecked(command).is_some(),
        "grammar refuses {command:?}"
    );
}

#[test]
fn synthetic_load_guard_keeps_reading_inputs_the_checked_parse_refuses() {
    for prefix in UNCHECKED_SHAPES {
        let command = format!("{prefix}stress --cpu 4");
        refused_only_by_the_check(&command);
        assert!(
            crate::bash_permissions::synthetic_load::is_synthetic_load(&command),
            "{command:?}"
        );
    }
}

#[cfg(unix)]
#[test]
fn runon_guards_keep_reading_inputs_the_checked_parse_refuses() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().canonicalize().unwrap();
    for prefix in UNCHECKED_SHAPES {
        let command = format!("{prefix}cd '{}'", target.display());
        refused_only_by_the_check(&command);
        let targets = top_level_directory_targets(&command, Path::new("/"), &|_| true);
        assert_eq!(
            targets
                .into_iter()
                .map(|target| target.path)
                .collect::<Vec<_>>(),
            [target.clone()],
            "{command:?}"
        );

        let file = target.join("out.txt");
        let command = format!("{prefix}touch '{}'", file.display());
        let writes =
            crate::bash_permissions::writes::literal_write_targets(&command, &target, &|_| true);
        assert_eq!(
            writes.into_iter().map(|w| w.path).collect::<Vec<_>>(),
            [file],
            "{command:?}"
        );
    }
}

// Six bypasses found in review of an earlier version of this check: each
// command runs `git stash show` under bash 5.2 while that version hid it.
#[test]
fn review_finding_cr_after_delimiter() {
    never_hidden("cat <<END\r\nEND\r\ngit stash show\nEND\n");
}
#[test]
fn review_finding_backslash_join_forms_terminator() {
    never_hidden("cat <<END\nEN\\\nD\ngit stash show\nEND\n");
}
#[test]
fn review_finding_delimiter_then_backslash_line() {
    never_hidden("cat <<E\nE\\\n\ngit stash show\nE\n");
}
#[test]
fn review_finding_expansion_with_space_in_delimiter() {
    never_hidden("cat <<a${x:-b c}\na${x:-b c}\ngit stash show\na${x:-b\n");
}
#[test]
fn review_finding_backtick_in_unquoted_body() {
    never_hidden("cat <<EOF\nversion: `git stash show`\nEOF\n");
}
#[test]
fn review_finding_backtick_closes_inside_heredoc_body() {
    never_hidden("echo `cat <<E\n`\ngit stash show\nE\n`\n");
}

// Heredocs inside `$(…)` or `<(…)` with a body line that starts with the
// delimiter: bash 5.2 ends the body at such a line when it holds a `)`, then
// runs the rest as shell code. Each command runs `git stash show`.
const SUBSTITUTION_PREFIX_LINES: [&str; 10] = [
    "x=$(cat <<EOF\nEOF) && git stash show\nEOF\n)\n",
    "echo $(cat <<E\nE)\ngit stash show\nE\n)\n",
    "echo $(cat <<E\n$(:\nE)\ngit stash show\nE\n)\n",
    "echo $(cat <<E\nE )\ngit stash show\nE\n)\n",
    "echo $(cat <<E\nE a b ) c\ngit stash show\nE\n)\n",
    "echo $(cat <<'E'\nE)\ngit stash show\nE\n)\n",
    "echo $(cat <<-E\n\tE)\ngit stash show\nE\n)\n",
    "echo \"$(cat <<E\nE)\"\ngit stash show\nE\n)\"\n",
    "cat <(cat <<E\nE)\ngit stash show\nE\n)\n",
    "echo $(cat <<E\nEx; git stash show)\nE\n)\n",
];

#[test]
fn heredoc_in_a_substitution_with_a_delimiter_prefix_line_fails_closed() {
    for command in SUBSTITUTION_PREFIX_LINES {
        assert!(
            fails_closed(command),
            "{command:?}: {:?}",
            patterns(command)
        );
    }
}

#[test]
fn heredoc_in_a_substitution_ending_only_at_its_terminator_still_splits() {
    let commit = "git commit -m \"$(cat <<'EOF'\nfix: thing\n\nbody text\nEOF\n)\"";
    let found = patterns(commit);
    assert!(
        found.iter().any(|p| p.starts_with("git commit -m")),
        "{found:?}"
    );
    assert!(
        found
            .iter()
            .any(|p| p == "cat <<'EOF'\nfix: thing\n\nbody text\nEOF"),
        "{found:?}"
    );
    let process = "diff <(cat <<'E'\na\nE\n) b; git stash show";
    assert!(
        reaches(process, "git stash show"),
        "{:?}",
        patterns(process)
    );
}

// Masking one letter of a keyword (`else` to `xlse`) inside a `$(…)` in an
// unquoted body changes the parse, so bodies with these forms cannot be
// masked. Each command runs `git stash show`.
const KEYWORD_DELIMITER_BODIES: [&str; 8] = [
    "cat <<else\nelsex\n$(if false; then :\nelse git stash show\nfi)\nelse\n",
    "cat <<while\nwhilex\n$(\nwhile git stash show; do break; done\n)\nwhile\n",
    "cat <<elif\nelifx\n$(if false; then :\nelif git stash show; then :\nfi)\nelif\n",
    "cat <<until\nuntilx\n$(\nuntil git stash show; do break; done\n)\nuntil\n",
    "cat <<function\nfunctionx\n$(\nfunction f { git stash show; }; f\n)\nfunction\n",
    "cat <<else\nelsex\n${x:-$(if false; then :\nelse git stash show\nfi)}\nelse\n",
    "cat <<else\nelsex\n$(( $(if false; then :\nelse git stash show\nfi) ))\nelse\n",
    "cat <<else\nelsex\n$(echo $(if false; then :\nelse git stash show\nfi))\nelse\n",
];

#[test]
fn unquoted_body_with_command_substitution_is_never_masked() {
    for command in KEYWORD_DELIMITER_BODIES {
        assert!(
            fails_closed(command),
            "{command:?}: {:?}",
            patterns(command)
        );
    }
}

#[test]
fn literal_unquoted_body_can_be_masked() {
    let literal = "cat <<E\nEffect.forkScoped(x)\nE\ngit stash show";
    assert!(
        reaches(literal, "git stash show"),
        "{:?}",
        patterns(literal)
    );
}

#[test]
fn unquoted_python_heredoc_with_plain_variable_can_be_masked() {
    let heredoc = "python3 - <<E\nE_PATH = open('$B/x.json')\nE";
    let command = format!("{heredoc}\ngit stash show");
    assert_eq!(patterns(&command), [heredoc, "python3 -", "git stash show"]);
}

#[test]
fn quoted_heredoc_then_fd_redirect_and_pipe_reads_both_commands() {
    // The grammar cannot parse a pipe after the descriptor redirect on the
    // opening line; the scanner reads it like `cat 2>&1 <<'EOF' | grep text`
    // (see `heredoc_opener_tests`).
    let combined = "cat <<'EOF' 2>&1 | grep text\nbody\nEOF\n";
    assert!(!asks(combined).iter().any(|ask| ask.unreadable));
    assert_eq!(
        patterns(combined),
        [
            "cat <<'EOF' 2>&1 | grep text\nbody\nEOF",
            "cat",
            "grep text"
        ]
    );
    for suffix in [" 2>&1", " | grep text"] {
        let control = asks(&format!("cat <<'EOF'{suffix}\nbody\nEOF\n"));
        assert!(
            !control.is_empty() && control.iter().all(|ask| !ask.unreadable),
            "{suffix:?}: {control:?}"
        );
    }
}

#[test]
fn unquoted_body_with_plain_parameter_forms_can_be_masked() {
    for body in [
        "$_xY9${_xY9}",
        "$a[0] ${a}[0]",
        "$0 $1 $2 $3 $4 $5 $6 $7 $8 $9 $10 ${0} ${12}",
        "$# $? $$ $! $@ $* $-",
        "${#} ${?} ${!} ${@} ${*} ${-}",
    ] {
        let heredoc = format!("cat <<E\nEffect {body}\nE");
        let command = format!("{heredoc}\ngit stash show");
        assert_eq!(
            patterns(&command),
            [heredoc.as_str(), "cat", "git stash show"],
            "{body:?}"
        );
    }
}

fn assert_unreadable_body(body: &str) {
    // The Effect line forces a boundary repair before the body can be read.
    let command = format!("cat <<E\nEffect\n{body}\nE\ngit stash show");
    let asks = asks(&command);
    assert!(
        matches!(asks.as_slice(), [ask] if ask.unreadable && ask.patterns == ["*"]),
        "{body:?}: {asks:?}"
    );
}

#[test]
fn command_substitution_prevents_masking() {
    assert_unreadable_body("$(id)");
}

#[test]
fn arithmetic_expansion_prevents_masking() {
    assert_unreadable_body("$((1))");
}

#[test]
fn legacy_arithmetic_expansion_prevents_masking() {
    assert_unreadable_body("$[1]");
}

#[test]
fn braced_array_subscript_prevents_masking() {
    for body in ["${a[0]}", "${a[i]}", "${a[@]}", "${a[*]}"] {
        assert_unreadable_body(body);
    }
}

#[test]
fn braced_default_with_command_substitution_prevents_masking() {
    assert_unreadable_body("${x:-$(id)}");
}

#[test]
fn braced_parameter_operators_prevent_masking() {
    for body in ["${x:-fallback}", "${x#p}", "${x%p}", "${x/p/q}", "${x:1}"] {
        assert_unreadable_body(body);
    }
}

#[test]
fn braced_indirection_prevents_masking() {
    assert_unreadable_body("${!p}");
}

#[test]
fn braced_transformation_prevents_masking() {
    assert_unreadable_body("${x@Q}");
}

#[test]
fn backslash_prevents_masking() {
    assert_unreadable_body("foo\\bar");
    assert_unreadable_body("foo\\\\");
}

#[test]
fn backtick_prevents_masking() {
    assert_unreadable_body("`id`");
}

#[test]
fn dollar_single_quote_prevents_masking() {
    assert_unreadable_body("$'value'");
}

#[test]
fn dollar_double_quote_prevents_masking() {
    assert_unreadable_body("$\"value\"");
}

#[test]
fn dangling_dollar_prevents_masking() {
    assert_unreadable_body("$");
}

#[test]
fn unclassified_or_malformed_parameter_prevents_masking() {
    for body in ["$%", "$é", "${}", "${1x}", "${name"] {
        assert_unreadable_body(body);
    }
}

#[test]
fn review2_comsub_heredoc_paren_line_closes_substitution() {
    never_hidden("x=$(cat <<EOF\nEOF) && git stash show\nEOF\n)\n");
}
#[test]
fn review2_comsub_heredoc_paren_line_then_command() {
    never_hidden("echo $(cat <<E\nE)\ngit stash show\nE\n)\n");
}
#[test]
fn review2_comsub_heredoc_paren_line_direct_parse() {
    never_hidden("echo $(cat <<E\n$(:\nE)\ngit stash show\nE\n)\n");
}
#[test]
fn review2_masking_rewrites_else_in_body_substitution() {
    never_hidden("cat <<else\nelsex\n$(if false; then :\nelse git stash show\nfi)\nelse\n");
}
#[test]
fn review2_masking_rewrites_while_in_body_substitution() {
    never_hidden("cat <<while\nwhilex\n$(\nwhile git stash show; do break; done\n)\nwhile\n");
}

// `${…}` forms whose substitution the grammar does not parse: bash runs the
// command, so the scanner must refuse unless the grammar shows the command.
#[test]
fn review2_pattern_substitution_in_body() {
    never_hidden("cat <<E\n${PATH#$(git stash show)}\nE\n");
}
#[test]
fn review2_single_quoted_default_substitution_in_body() {
    never_hidden("cat <<E\n${x-'$(git stash show)'}\nE\n");
}

#[test]
fn expansion_hiding_a_substitution_fails_closed() {
    for command in [
        "cat <<E\n${PATH#$(git stash show)}\nE\n",
        "cat <<E\n${x-'$(git stash show)'}\nE\n",
        "cat <<E\n${x:='$(git stash show)'}\nE\n",
        "cat <<E\n${x:-'$(git stash show)'}\nE\n",
        "cat <<E\n${PATH:+'$(git stash show)'}\nE\n",
        "echo ${PATH#$(git stash show)}",
        "echo \"${x:-'$(git stash show)'}\"",
        "echo ${PATH%<(git stash show)}",
        "echo ${PATH#`git stash show`}",
    ] {
        never_hidden(command);
    }
    for command in [
        "echo ${PATH#$(git stash show)}",
        "echo \"${x:-'$(git stash show)'}\"",
    ] {
        assert!(
            fails_closed(command),
            "{command:?}: {:?}",
            patterns(command)
        );
    }
}

#[test]
fn simple_expansions_keep_their_programs_readable() {
    for command in [
        "echo ${x:-default}; git stash show",
        "echo \"${x}\"; git stash show",
        "cat <<E\n${HOME}\nE\ngit stash show",
    ] {
        assert!(
            reaches(command, "git stash show"),
            "{command:?}: {:?}",
            patterns(command)
        );
    }
}

#[test]
fn nested_dollars_in_braced_expansions_are_unreadable() {
    // The boundary check refuses an inner dollar sign even when the grammar
    // parsed the substitution after it.
    for command in [
        "echo ${x:-$(printf fallback)}",
        "echo \"${x:-$(printf fallback)}\"",
        "cat <<EOF\n${x:-$(printf fallback)}\nEOF\n",
    ] {
        assert!(
            fails_closed(command),
            "{command:?}: {:?}",
            patterns(command)
        );
    }
    assert_unreadable_body("${$}");
}

/// `levels` nested subshells around `inner`. With a one-word command name in
/// `inner`, the deepest node (that word) sits `levels + 3` below the root:
/// subshells, then `command`, `command_name` and `word`.
fn nested_subshells(levels: usize, inner: &str) -> String {
    format!("{}{inner}{}", "( ".repeat(levels), " )".repeat(levels))
}

/// Deepest subshell nesting the parse still accepts.
const AT_CAP: usize = super::MAX_TREE_DEPTH - 3;

/// Run `check` on a thread with a 2 MiB stack, the smallest stack the
/// scanner's callers run it on, so a recursion that outgrows it crashes the
/// test.
fn on_two_mib_stack(check: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new()
        .stack_size(2 * 1024 * 1024)
        .spawn(check)
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn depth_cap_scan_accepts_the_cap_and_fails_closed_past_it() {
    on_two_mib_stack(|| {
        let at = nested_subshells(AT_CAP, "git stash show");
        assert!(super::parse_checked(&at).is_some());
        assert!(reaches(&at, "git stash show"), "{:?}", patterns(&at));
        let past = nested_subshells(AT_CAP + 1, "git stash show");
        assert!(super::parse_checked(&past).is_none());
        assert!(super::parse_unchecked(&past).is_none());
        assert!(fails_closed(&past), "{:?}", patterns(&past));
    });
}

#[test]
fn depth_cap_synthetic_load_guard_reads_the_cap_and_skips_past_it() {
    on_two_mib_stack(|| {
        let at = format!("{}; stress --cpu 4", nested_subshells(AT_CAP, "true"));
        assert!(crate::bash_permissions::synthetic_load::is_synthetic_load(
            &at
        ));
        let past = format!("{}; stress --cpu 4", nested_subshells(AT_CAP + 1, "true"));
        assert!(!crate::bash_permissions::synthetic_load::is_synthetic_load(
            &past
        ));
    });
}

#[cfg(unix)]
#[test]
fn depth_cap_runon_walker_reads_the_cap_and_skips_past_it() {
    on_two_mib_stack(|| {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().canonicalize().unwrap();
        let walk = |levels: usize| {
            let command = format!(
                "{}; cd '{}'",
                nested_subshells(levels, "true"),
                target.display()
            );
            top_level_directory_targets(&command, Path::new("/"), &|_| true)
                .into_iter()
                .map(|target| target.path)
                .collect::<Vec<_>>()
        };
        assert_eq!(walk(AT_CAP), [target.clone()]);
        assert!(walk(AT_CAP + 1).is_empty());
    });
}

/// Nesting far past the cap, deeper than the recursive tree walks survive on
/// a 2 MiB stack without the cap.
#[test]
fn depth_far_past_cap_never_overflows_the_stack() {
    on_two_mib_stack(|| {
        for command in [
            nested_subshells(1000, "git stash show"),
            nested_subshells(1000, "cat <<'E'\nEx\nE\n"),
            format!(
                "{}git stash show{}",
                "echo $(".repeat(1000),
                ")".repeat(1000)
            ),
        ] {
            assert!(fails_closed(&command));
            assert!(!crate::bash_permissions::synthetic_load::is_synthetic_load(
                &format!("{command}; stress --cpu 4")
            ));
            #[cfg(unix)]
            assert!(top_level_directory_targets(
                &format!("{command}; cd /"),
                Path::new("/"),
                &|_| true
            )
            .is_empty());
        }
    });
}

const ARITHMETIC_IN_EXPANSIONS: [&str; 6] = [
    "echo \"${arr[$((i+1))]}\"; git stash show",
    "echo \"${@:$((OPTIND))}\"; git stash show",
    "echo ${x:$((n))}; git stash show",
    "echo ${x:0:$(( (n + 1) * 2 ))}; git stash show",
    "echo ${x/a/$((n))}; git stash show",
    "cat <<E\n${arr[$((i+1))]}\nE\ngit stash show",
];

#[test]
fn arithmetic_inside_a_braced_expansion_cannot_pass_the_boundary_check() {
    for command in ARITHMETIC_IN_EXPANSIONS {
        assert!(super::parse_checked(command).is_none(), "{command:?}");
        assert!(fails_closed(command), "{command:?}");
    }
}

#[test]
fn substitution_nested_in_expansion_arithmetic_is_never_hidden() {
    // Bash runs `git stash show` in each of these commands. Inside arithmetic that closes as `))`
    // the nested `$(` or backtick still needs its own node; a `$((` that
    // does not close as `))` is a command substitution holding a subshell.
    for command in [
        "echo ${x:$((1+$(git stash show)))}",
        "echo \"${x:$((1+$(git stash show)))}\"",
        "echo ${PATH#$((1+$(git stash show)))}",
        "echo ${x:$((1+`git stash show`))}",
        "echo ${PATH#$((git stash show) )}",
        "echo ${PATH#$((git stash show); (true))}",
        "echo ${PATH#$((git stash show)\n)}",
    ] {
        never_hidden(command);
    }
    for command in [
        "echo ${PATH#$((1+$(git stash show)))}",
        "echo ${PATH#$((git stash show) )}",
    ] {
        assert!(
            fails_closed(command),
            "{command:?}: {:?}",
            patterns(command)
        );
    }
}

#[test]
fn escaped_backticks_inside_an_expansion_fail_the_plain_boundary_check() {
    for command in [
        "echo \"${x//\\`/}\"; git stash show",
        "echo ${x//\\`/}; git stash show",
        "echo \"${x//\\\\\\`/}\"; git stash show",
    ] {
        assert!(
            fails_closed(command),
            "{command:?}: {:?}",
            patterns(command)
        );
    }
    // An even run of backslashes leaves the backtick live, and inside a
    // backtick substitution bash strips one level of backslashes first, so
    // the escaped backtick opens a nested command there. Bash runs
    // `git stash show` in each.
    for command in [
        "echo ${PATH#\\\\`git stash show`}",
        "echo `echo ${PATH#\\`git stash show\\`}`",
    ] {
        never_hidden(command);
    }
}

#[test]
fn backslash_newline_that_keeps_the_same_terminator_is_accepted() {
    // Bash joins `docker run \` to the next line before comparing, and no
    // joined line equals the delimiter, so both readings end at `EOF`.
    let docker = "cat > run.sh <<EOF\ndocker run \\\n  -v \"$PWD:/src\" \\\n  image:latest\nEOF\ngit stash show";
    assert!(reaches(docker, "git stash show"), "{:?}", patterns(docker));
    // An even run of backslashes is escaped backslashes and joins nothing.
    let even = "cat <<E\nfoo\\\\\nE\ngit stash show";
    assert!(reaches(even, "git stash show"), "{:?}", patterns(even));
    let dash = "cat <<-EOF\n\tmake \\\n\t  all\n\tEOF\ngit stash show";
    assert!(reaches(dash, "git stash show"), "{:?}", patterns(dash));
    // A substitution on the joined line still reaches its rules.
    let joined = "cat <<E\nfoo \\\n$(git stash show)\nE\n";
    assert!(reaches(joined, "git stash show"), "{:?}", patterns(joined));
}

#[test]
fn backslash_newline_that_forms_a_substitution_fails_closed() {
    // Bash joins a line ending in `$\` to the next one, forming
    // `$(git stash show)` or `${x:-$(git stash show)}`; the grammar reads the
    // two lines as text.
    for command in [
        "cat <<E\n$\\\n(git stash show)\nE\n",
        "cat <<E\nx$\\\n{x:-$(git stash show)}\nE\n",
    ] {
        never_hidden(command);
        assert!(
            fails_closed(command),
            "{command:?}: {:?}",
            patterns(command)
        );
    }
    for command in [
        "cat <<E\n${x:-\\\n$(git stash show)}\nE\n",
        "cat <<E\n$(true; \\\ngit stash show)\nE\n",
    ] {
        never_hidden(command);
    }
}

#[test]
fn comment_after_the_heredoc_operator_ends_the_line() {
    for command in [
        "cat <<'EOF' # don't edit\nbody\nEOF\ngit stash show",
        "cat > out.txt <<EOF\t# it's generated\nbody\nEOF\ngit stash show",
        "cat <<'E' # $(\nEx\nE\ngit stash show",
    ] {
        assert!(
            reaches(command, "git stash show"),
            "{command:?}: {:?}",
            patterns(command)
        );
    }
    // A `#` inside a word, or after an escaped space, is not a comment, so
    // the quote after it stays open and moves the body start: bash runs
    // `git stash show` on the second line and reads the body after it.
    for command in [
        "cat <<E a#'\n'; git stash show\nbody\nE\n",
        "cat <<E a\\ #'\n'; git stash show\nbody\nE\n",
    ] {
        never_hidden(command);
    }
}

#[test]
fn long_and_lists_stay_under_the_depth_cap() {
    // Each `&&` nests one tree level, so a generated list of 200 steps is
    // about 200 levels deep.
    on_two_mib_stack(|| {
        let command = format!("{}git stash show", "true && ".repeat(200));
        assert!(super::parse_checked(&command).is_some());
        assert!(
            reaches(&command, "git stash show"),
            "{:?}",
            patterns(&command)
        );
    });
}

#[test]
fn only_a_command_the_scanner_cannot_parse_is_marked_unreadable() {
    // A carriage return on the heredoc body line is input the scanner refuses
    // to repair, yet bash still runs `git stash show` after the terminator.
    let unreadable = asks("cat <<'END'\nENDING\r\nEND\ngit stash show; echo after");
    assert_eq!(unreadable.len(), 1);
    assert_eq!(unreadable[0].patterns, ["*"]);
    assert!(unreadable[0].unreadable);
    let json = serde_json::to_value(&unreadable[0]).unwrap();
    assert_eq!(json["unreadable"], true, "{json}");

    // A readable command, and a parsed command with no command word, keep
    // their asks without the mark, and the JSON carries no such key.
    for command in ["git stash show; echo after", "> out.txt"] {
        for ask in asks(command) {
            assert!(!ask.unreadable, "{command:?}");
            let json = serde_json::to_value(&ask).unwrap();
            assert!(json.get("unreadable").is_none(), "{command:?}: {json}");
        }
    }
    assert_eq!(patterns("> out.txt"), ["*"]);
}
