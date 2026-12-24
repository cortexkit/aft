//! Rules for a Git subcommand also match a command with options before it.

use std::path::Path;

use super::scan::{scan_with_syntax, shell_syntax};
use super::{PermissionAsk, PermissionKind};

/// How the host (OpenCode, both major versions) matches a rule: `*` is any text, `?` is one character,
/// and a final ` *` also matches the text before it alone.
fn host_wildcard(text: &str, rule: &str) -> bool {
    let (body, optional_tail) = match rule.strip_suffix(" *") {
        Some(body) => (body, "( .*)?"),
        None => (rule, ""),
    };
    let body = regex::escape(body).replace(r"\*", ".*").replace(r"\?", ".");
    regex::RegexBuilder::new(&format!("^{body}{optional_tail}$"))
        .dot_matches_new_line(true)
        .build()
        .unwrap()
        .is_match(text)
}

fn scan(command: &str) -> Vec<PermissionAsk> {
    let cwd = Path::new(".");
    scan_with_syntax(
        command,
        cwd,
        cwd,
        None,
        shell_syntax(Path::new("/bin/bash")),
    )
}

/// One "deny" match refuses the command.
fn a_rule_matches(command: &str, rule: &str) -> bool {
    scan(command)
        .iter()
        .flat_map(|ask| &ask.patterns)
        .any(|pattern| host_wildcard(pattern, rule))
}

/// The host runs a command without a question only if rules allow each pattern.
fn rules_allow(command: &str, rules: &[String]) -> bool {
    scan(command)
        .iter()
        .filter(|ask| ask.kind == PermissionKind::Bash)
        .flat_map(|ask| &ask.patterns)
        .all(|pattern| rules.iter().any(|rule| host_wildcard(pattern, rule)))
}

fn always(command: &str) -> Vec<String> {
    scan(command)
        .into_iter()
        .filter(|ask| ask.kind == PermissionKind::Bash)
        .flat_map(|ask| ask.always)
        .collect()
}

#[test]
fn a_rule_for_git_reset_matches_each_way_to_run_it() {
    for (expected, command) in [
        (Some(true), "git reset --hard"),
        (Some(true), "env git reset --hard"),
        (Some(true), "command git reset --hard"),
        (Some(true), "/usr/bin/git reset --hard"),
        (Some(true), "git -C sub reset --hard"),
        (Some(true), "git --git-dir=.git reset --hard"),
        (Some(true), "git >/dev/null reset --hard"),
        (Some(true), "git 2>/dev/null reset --hard"),
        (Some(true), "git \\\nreset --hard"),
        (Some(true), "sudo git reset --hard"),
        (Some(true), "timeout 5 git reset --hard"),
        (Some(true), "nice git reset --hard"),
        (Some(true), "stdbuf -oL git reset --hard"),
        (Some(true), "git --work-tree=. reset --hard"),
        (Some(false), "git status"),
        (Some(false), "echo git reset --hard"),
        (Some(false), "git log --grep reset"),
        (Some(false), "printf 'git reset'"),
        (Some(false), "env git status"),
        // These can run other code, so the host asks about `*`.
        (None, "X=1 git reset --hard"),
        (None, "git -c core.pager=cat reset --hard"),
        (None, "env X=1 git reset --hard"),
    ] {
        let asks = scan(command);
        match expected {
            Some(expected) => {
                assert_eq!(
                    a_rule_matches(command, "git reset *"),
                    expected,
                    "{command}: {asks:?}"
                );
                assert!(
                    asks.iter().all(|ask| !ask.unreadable),
                    "{command}: {asks:?}"
                );
            }
            None => assert!(
                asks.iter().any(|ask| ask.unreadable) || a_rule_matches(command, "git reset *"),
                "{command}: {asks:?}"
            ),
        }
    }
}

#[test]
fn options_before_the_subcommand_do_not_hide_it() {
    for options in [
        "-C sub",
        "-C sub -C 'other one'",
        "-C \"$DIR\"",
        "--git-dir .git",
        "--git-dir=\"$DIR\"",
        "--work-tree .",
        "--namespace x",
        "--namespace=x",
        "--no-pager",
        "--bare",
        "--literal-pathspecs --no-optional-locks -C sub",
    ] {
        let command = format!("git {options} reset --hard");
        let asks = scan(&command);
        let [ask] = asks
            .iter()
            .filter(|ask| ask.patterns.contains(&command) && !ask.always.is_empty())
            .collect::<Vec<_>>()[..]
        else {
            panic!("{command}: {asks:?}");
        };
        assert!(
            ask.patterns.contains(&"git reset --hard".to_owned()),
            "{command}: {asks:?}"
        );
        assert_eq!(ask.always[0], "git reset *", "{command}");
        assert_eq!(ask.always[1], format!("git {options} reset *"));
    }
    // A redirect that a rule names stays in the text.
    assert!(a_rule_matches("git -C sub status > out", "git status > *"));
}

#[test]
fn a_saved_answer_allows_the_same_subcommand_in_the_same_folder() {
    for command in [
        "git -C sub reset --hard",
        "git -C 'a b' stash pop",
        "git -C \"a b\" reset --hard",
        "git --git-dir=.git config user.name x",
        "git --no-pager log -3",
    ] {
        assert!(rules_allow(command, &always(command)), "{command}");
    }
    let saved = always("git -C sub reset --hard");
    assert_eq!(saved, ["git reset *", "git -C sub reset *"]);
    assert!(rules_allow("git -C sub reset --soft HEAD~1", &saved));
    for command in [
        "git -C sub push",
        "git -C other reset --hard",
        "git push",
        "git -C sub reset --hard; git -C sub push",
    ] {
        assert!(!rules_allow(command, &saved), "{command}");
    }
    // An answer saved for every subcommand no longer covers one by itself,
    // and still counts for the text as typed.
    let old = "git -C *".to_owned();
    assert!(!rules_allow("git -C sub reset --hard", &[old.clone()]));
    assert!(rules_allow(
        "git -C sub reset --hard",
        &[old, "git reset *".to_owned()]
    ));
}

#[test]
fn a_wildcard_in_a_folder_name_is_not_saved() {
    assert_eq!(always("git -C '*' reset --hard"), ["git reset *"]);
}

#[test]
fn other_options_before_the_subcommand_add_no_pattern() {
    for command in [
        "git --help reset",
        "git --unknown reset --hard",
        "git -C sub --unknown reset --hard",
        "git -c color.ui=always reset --hard",
        "git --exec-path=bin reset --hard",
        "git -C sub",
    ] {
        assert!(!a_rule_matches(command, "git reset *"), "{command}");
    }
    assert_eq!(
        always("git -c color.ui=always status"),
        ["git -c *"],
        "the answer for `-c` stays as it was"
    );
}

#[test]
fn a_function_named_git_keeps_its_text() {
    assert!(!a_rule_matches(
        "git() { echo \"$@\"; }; git -C sub reset --hard",
        "git reset *"
    ));
}
