//! Heredoc boundary cases for the shared bash parse, checked end to end
//! through the permission scanner and the runon directory walker.

#[cfg(unix)]
use std::path::Path;

use crate::bash_permissions::scan::scan_with_project_root;
#[cfg(unix)]
use crate::bash_permissions::scan::top_level_directory_targets;
use crate::bash_permissions::PermissionAsk;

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
fn body_line_starting_with_the_delimiter_does_not_end_the_heredoc() {
    let command = "cat <<'END'\nENDING\nEND\ngit stash show; echo after";
    assert_eq!(
        patterns(command),
        ["cat <<'END'\nENDING\nEND", "git stash show", "echo after"]
    );
}

#[test]
fn short_delimiter_prefix_of_a_code_line_does_not_end_the_heredoc() {
    let command = "cat <<'E'\nEffect.forkScoped(x)\nE\ngit stash show; echo after";
    assert_eq!(
        patterns(command),
        [
            "cat <<'E'\nEffect.forkScoped(x)\nE",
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
    for line in ["foo END", "END foo", "END;", "END\r"] {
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
fn backslash_newline_in_an_unquoted_body_joins_the_next_line() {
    // The shell reads `foo\` + `E` as the body line `fooE`, so the heredoc
    // ends at the later `E` and `cat <<X` is body text.
    let command = "cat <<E\nfoo\\\nE\ncat <<X\nE\ngit stash show\nX\n";
    assert!(
        reaches(command, "git stash show"),
        "{:?}",
        patterns(command)
    );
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
