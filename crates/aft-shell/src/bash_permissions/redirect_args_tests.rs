//! A redirect written before a command's arguments must not hide them.
//!
//! The grammar files every word after a file redirect's target under that
//! redirect, but bash passes those words to the command. These tests check
//! that argument-keyed rules, the offered "always" grant, the wrapper models
//! and the redirect-target checks all see the words bash runs.

use std::path::Path;

use super::{scan::scan_with_project_root, PermissionAsk, PermissionKind};

pub(super) const PROJECT: &str = "/workspace/project";

pub(super) fn scan(line: &str) -> Vec<PermissionAsk> {
    let project = Path::new(PROJECT);
    scan_with_project_root(line, project, project)
}

/// OpenCode's wildcard match (`hostWildcardMatches` in the bridge): anchored,
/// `*` matches anything, `?` one character, and a trailing ` *` also matches
/// the bare prefix.
fn wildcard(text: &str, pattern: &str) -> bool {
    let (body, optional_tail) = match pattern.strip_suffix(" *") {
        Some(body) => (body, true),
        None => (pattern, false),
    };
    let mut re = String::from("(?s)^");
    for c in body.chars() {
        match c {
            '*' => re.push_str(".*"),
            '?' => re.push('.'),
            c => re.push_str(&regex::escape(&c.to_string())),
        }
    }
    if optional_tail {
        re.push_str("( .*)?");
    }
    re.push('$');
    regex::Regex::new(&re).unwrap().is_match(text)
}

/// The host's verdict for a line: the last matching rule wins for each bash
/// pattern, any deny denies, and an unreadable line or an external folder
/// asks unless a pattern is denied.
pub(super) fn verdict(line: &str, rules: &[(&str, &str)]) -> &'static str {
    let mut verdict = "allow";
    for ask in scan(line) {
        if ask.kind != PermissionKind::Bash {
            if verdict == "allow" {
                verdict = "ask";
            }
            continue;
        }
        if ask.unreadable && verdict != "deny" {
            verdict = "ask";
        }
        for pattern in &ask.patterns {
            let action = rules
                .iter()
                .rev()
                .find(|(rule, _)| wildcard(pattern, rule))
                .map_or("ask", |(_, action)| *action);
            match action {
                "deny" => verdict = "deny",
                "ask" if verdict != "deny" => verdict = "ask",
                _ => {}
            }
        }
    }
    verdict
}

pub(super) const DENY: &[(&str, &str)] = &[
    ("*", "allow"),
    ("git push *", "deny"),
    ("rm -rf *", "deny"),
    ("echo hi extra*", "deny"),
    ("cat more*", "deny"),
    ("cat arg*", "deny"),
    ("find * -delete*", "deny"),
];

#[test]
fn redirect_before_the_arguments_still_hits_argument_deny_rules() {
    let mut failures = Vec::new();
    for line in [
        "git push --force",
        "git push --force > /dev/null",
        "git push > /dev/null --force",
        "git > /dev/null push --force",
        "git >/dev/null push --force",
        "git 2>&1 >/dev/null push",
        "git 2>&1>/dev/null push",
        "git 2>&1 push --force",
        "git 1>/dev/null push --force",
        "git 2>/dev/null push --force",
        "git 3>/dev/null push --force",
        "git &> /dev/null push --force",
        "git &>> log.txt push --force",
        "git >| /dev/null push --force",
        "git >> log.txt push --force",
        "git >& log.txt push --force",
        "git < /dev/null push --force",
        "git <&- push",
        "git >\"/dev/null\" push --force",
        "git >'/dev/null' push --force",
        "git > a push > b --force",
        "git <<<x push --force",
        "git <<< x push > y --force",
        "git > x push 'a b' \"c\"",
        "git > /dev/null push --force && ls",
        "ls && git > /dev/null push --force",
        "ls || git > /dev/null push --force",
        "git > /dev/null push --force | cat",
        "ls | git > /dev/null push --force",
        "! git > /dev/null push --force",
        "ls; git > /dev/null push --force &",
        "( git > /dev/null push --force )",
        "{ git > /dev/null push --force; }",
        "echo \"$(git > /dev/null push --force)\"",
        "if true; then git > /dev/null push --force; fi",
        "rm -rf /tmp/x 2>/dev/null",
        "rm >/dev/null -rf /tmp/x",
        "rm 2>/dev/null -rf /tmp/x",
        "rm 2>/dev/null -rf ./x",
        "rm 2>/dev/null -rf x",
        "rm 2>/dev/null -rf /etc/aftprobe",
        "echo hi > out.txt extra",
        "cat < in.txt more",
        "cat <<<x arg",
        "cat <<< x more",
        "cat <<EOF arg\nbody\nEOF",
        "cat > out.txt arg <<EOF\nbody\nEOF",
        "find > /dev/null . -delete",
        // Wrapped commands are read from the recovered argv too.
        "sudo > /dev/null git push --force",
        "env > /dev/null git push --force",
        "xargs > /dev/null rm -rf < list.txt",
        "nice > /dev/null git push --force",
        "timeout > /dev/null 5 git push --force",
        "bash > /dev/null -c 'rm -rf x'",
        "sh 2>/dev/null -c 'git push --force'",
        "bash -c 'git > /dev/null push --force'",
    ] {
        let verdict = verdict(line, DENY);
        if verdict != "deny" {
            failures.push(format!("{line:?}: {verdict} {:?}", scan(line)));
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

/// An exact rule matches neither the raw text, which ends with the redirect,
/// nor a part of it. So the argv must be a pattern of its own.
#[test]
fn a_redirect_after_the_last_word_leaves_the_argv_as_a_pattern() {
    for (line, argv) in [
        ("git push --force > /dev/null", "git push --force"),
        ("git push --force 2>&1", "git push --force"),
        ("rm -rf /tmp/x 2>/dev/null", "rm -rf /tmp/x"),
        ("cat <<EOF\nbody\nEOF", "cat"),
    ] {
        let asks = scan(line);
        // Only the Bash ask matters here: on Windows /tmp/x is outside the
        // system temp folder, so it also gets an external-directory ask.
        let bash: Vec<_> = asks
            .iter()
            .filter(|ask| ask.kind == PermissionKind::Bash)
            .collect();
        assert!(
            matches!(bash.as_slice(), [ask] if ask.patterns == [line, argv] && !ask.unreadable),
            "{line:?}: {asks:?}"
        );
    }
}

#[test]
fn an_exact_deny_rule_holds_whatever_redirect_follows() {
    let rules = [("git restore -- *", "allow"), ("git restore -- .", "deny")];
    for line in [
        "git restore -- .",
        "git restore -- . 2>&1",
        "git restore -- . >/dev/null",
        "git restore -- . > log 2>&1",
        "git restore 2>&1 -- .",
        "ls | git restore -- . 2>&1",
    ] {
        assert_eq!(verdict(line, &rules), "deny", "{line:?}: {:?}", scan(line));
    }
    let named = "git restore -- src/lib.rs 2>&1";
    assert_eq!(verdict(named, &rules), "allow", "{:?}", scan(named));
}

#[test]
fn ask_rules_on_trailing_words_still_ask() {
    let rules = [("*", "allow"), ("git push --force*", "ask")];
    for line in [
        "git push > /dev/null --force",
        "git > /dev/null push --force",
        "git 2>/dev/null push > log --force",
    ] {
        assert_eq!(verdict(line, &rules), "ask", "{line:?}: {:?}", scan(line));
    }
}

#[test]
fn recovered_argv_is_a_pattern_and_the_always_grant() {
    for (line, argv, always) in [
        (
            "git > /dev/null push --force",
            "git push --force",
            "git push *",
        ),
        ("git 2>&1 >/dev/null push", "git push", "git push *"),
        ("git <<<x push --force", "git push --force", "git push *"),
        ("git push > x --force", "git push --force", "git push *"),
        ("rm 2>/dev/null -rf x", "rm -rf x", "rm *"),
        // Each word keeps the spelling the person wrote.
        (
            "git > x push 'a b' \"c\"",
            "git push 'a b' \"c\"",
            "git push *",
        ),
        ("ls && git > x push", "git push", "git push *"),
    ] {
        let asks = scan(line);
        assert!(asks.iter().all(|ask| !ask.unreadable), "{line:?}: {asks:?}");
        let ask = asks
            .iter()
            .find(|ask| ask.patterns.iter().any(|pattern| pattern == argv))
            .unwrap_or_else(|| panic!("{line:?}: {asks:?}"));
        assert_eq!(ask.always, [always], "{line:?}: {asks:?}");
    }
}

/// A redirect before the arguments gives every pattern and grant that the
/// same command without the redirect gets, including the wrapped command's.
#[test]
fn a_redirect_keeps_every_pattern_of_the_plain_command() {
    for (plain, redirected) in [
        ("git push --force", "git > /dev/null push --force"),
        ("git push --force", "git 2>&1 push --force"),
        ("sudo git push --force", "sudo > /dev/null git push --force"),
        ("sudo git push --force", "sudo git > /dev/null push --force"),
        ("env git push --force", "env > /dev/null git push --force"),
        ("nice git push --force", "nice 2>/dev/null git push --force"),
        (
            "timeout 5 git push --force",
            "timeout > /dev/null 5 git push --force",
        ),
        ("xargs rm -rf", "xargs > /dev/null rm -rf"),
        ("git -C . push --force", "git -C . > /dev/null push --force"),
        (
            "bash -c 'git push --force'",
            "bash > /dev/null -c 'git push --force'",
        ),
        ("rm -rf /etc/aftprobe", "rm 2>/dev/null -rf /etc/aftprobe"),
    ] {
        let plain_asks = scan(plain);
        let redirected_asks = scan(redirected);
        assert!(
            redirected_asks.iter().all(|ask| !ask.unreadable),
            "{redirected:?}: {redirected_asks:?}"
        );
        for ask in &plain_asks {
            for pattern in &ask.patterns {
                let found = redirected_asks
                    .iter()
                    .find(|other| other.kind == ask.kind && other.patterns.contains(pattern))
                    .unwrap_or_else(|| {
                        panic!("{redirected:?} lacks {pattern:?}: {redirected_asks:?}")
                    });
                if ask.kind == PermissionKind::Bash && *pattern == plain {
                    assert_eq!(found.always, ask.always, "{redirected:?}");
                }
            }
        }
    }
}

#[test]
fn only_the_redirect_target_is_checked_as_a_file() {
    for (line, external) in [
        ("git > /outside/out push /outside/arg", "/outside/out"),
        ("git 2>/outside/err push --force", "/outside/err"),
        ("echo hi > out.txt /outside/arg", ""),
        ("git push > /dev/null /outside/arg", ""),
        ("git 2>&1 /outside/arg", ""),
        ("git <&- /outside/arg", ""),
    ] {
        let asks = scan(line);
        let targets: Vec<_> = asks
            .iter()
            .filter(|ask| ask.kind == PermissionKind::ExternalDirectory)
            .flat_map(|ask| ask.targets.iter().map(|target| target.path.clone()))
            .collect();
        if external.is_empty() {
            assert!(targets.is_empty(), "{line:?}: {asks:?}");
        } else {
            assert!(
                matches!(targets.as_slice(), [path] if path.ends_with(external.trim_start_matches('/'))),
                "{line:?}: {asks:?}"
            );
        }
    }
}

#[test]
fn a_directory_change_reads_its_operand_after_a_redirect() {
    // Bash changes to /etc, so the relative path is outside the project.
    let asks = scan("cd > /dev/null /etc && rm -rf ./x");
    assert!(
        asks.iter().any(|ask| ask
            .targets
            .iter()
            .any(|target| target.path.ends_with("etc/x"))),
        "{asks:?}"
    );
}

pub(super) fn unreadable(asks: &[PermissionAsk]) -> bool {
    asks.iter()
        .any(|ask| ask.unreadable && ask.patterns == ["*"])
}

#[test]
fn unclear_words_after_a_redirect_target_fail_closed() {
    for line in [
        // A line continuation or escaped blank between the target and a word.
        "git > x \\\npush --force",
        "git >\\\nx push",
        // Words after a compound command's redirect target: bash refuses
        // the line, and no simple command owns the words.
        "{ git; } > x push",
        "(git) > x push",
        "while true; do git; done > x push",
        "if true; then git; fi > x push",
        // `exec` with a program replaces the shell.
        "exec > x foo",
        // The grammar has no rule for `<>`, and a heredoc followed by a file
        // redirect with words after its target is refused.
        "git <>/dev/null push --force",
        // The grammar fails to parse a second word after a descriptor close.
        "git <&- push --force",
        "cat <<EOF > out.txt arg\nbody\nEOF",
        "cat <<EOF arg > out.txt\nbody\nEOF",
    ] {
        let asks = scan(line);
        assert!(unreadable(&asks), "{line:?}: {asks:?}");
    }
}

/// Bash 4.2 and later evaluate an array subscript in the operand of
/// `test -v`, so `a[$(touch PWNED)]` runs `touch`. A redirect between `-v`
/// and the operand must not hide the operand from that check, in either
/// spelling and wherever the redirect sits.
#[test]
fn test_operands_after_a_redirect_are_checked() {
    let operand = "'a[$(touch PWNED)]'";
    let mut lines = Vec::new();
    for redirect in [
        "> /dev/null",
        ">/dev/null",
        "1> /dev/null",
        "2>/dev/null",
        ">> /dev/null",
        ">| /dev/null",
        "&> /dev/null",
        "&>> /dev/null",
        ">& /dev/null",
        ">&2",
        "2>&1",
        "< /dev/null",
        "<&0",
        "<&-",
        "> \"/dev/null\"",
        "> /dev/null\"\"",
        "> /dev/null$''",
        ">$'/dev/null'",
        ">/dev/null \t",
        ">/dev/null<<<x",
        "<<< x > /dev/null",
    ] {
        for (before, after) in [
            ("test -v", ""),
            ("test", "-v"),
            ("[ -v", "]"),
            ("[", "-v"),
            ("test ! -v", ""),
            ("test -n a -a -v", ""),
            ("[ ! -v", "]"),
            ("[ -n a -a -v", "]"),
        ] {
            let (middle, tail) = if after == "-v" {
                (
                    format!("-v {operand}"),
                    if before == "[" { " ]" } else { "" },
                )
            } else {
                (operand.to_owned(), if after == "]" { " ]" } else { "" })
            };
            lines.push(format!("{before} {redirect} {middle}{tail}"));
        }
    }
    let line = format!("test -v > /dev/null {operand}");
    for wrapped in [
        format!("! {line}"),
        format!("( {line} )"),
        format!("{{ {line}; }}"),
        format!("{line} > /dev/null"),
        format!("{line} && :"),
        format!(": | {line}"),
        format!(": ; {line}"),
        format!("if {line}; then :; fi"),
        format!("while {line}; do break; done"),
        format!("command {line}"),
        format!("builtin {line}"),
    ] {
        lines.push(wrapped);
    }
    // More `[` lines with a redirect next to `-v` and its operand.
    for probe in [
        "[ -v > /dev/null 'a[$(touch PWNED)]' ]",
        "[ -v ] > /dev/null 'a[$(touch PWNED)]' ]",
        "[ -v <<EOF > /dev/null 'a[$(touch PWNED)]' ]\nx\nEOF",
        "[ -v <<< x > /dev/null 'a[$(touch PWNED)]' ]",
        "test -v > /dev/null 'a[$(touch PWNED)]'",
        "test -v <<< x 'a[$(touch PWNED)]'",
        "command [ -v > /dev/null 'a[$(touch PWNED)]' ]",
        "builtin [ -v > /dev/null 'a[$(touch PWNED)]' ]",
        "! [ -v > /dev/null 'a[$(touch PWNED)]' ]",
        "[ ! -v > /dev/null 'a[$(touch PWNED)]' ]",
        "[ -n a -a -v > /dev/null 'a[$(touch PWNED)]' ]",
        "[ -v >/dev/null<<<x 'a[$(touch PWNED)]' ]",
        "[ -v > /dev/null 'a[$(touch PWNED)]' ] > /dev/null",
        "[ a ];[ -v > /dev/null 'a[$(touch PWNED)]' ]",
        "( [ -v > /dev/null 'a[$(touch PWNED)]' ] )",
        "[ -v 1> /dev/null 'a[$(touch PWNED)]' ]",
        "[ -v >/dev/null \t'a[$(touch PWNED)]' ]",
        "[ -v > \"/dev/null\" 'a[$(touch PWNED)]' ]",
        "[ -v > /dev/null\"\" 'a[$(touch PWNED)]' ]",
        "[ -v > /dev/null$'' 'a[$(touch PWNED)]' ]",
        "[ -v >$'/dev/null' 'a[$(touch PWNED)]' ]",
        "if [ -v > /dev/null 'a[$(touch PWNED)]' ]; then :; fi",
        "while [ -v > /dev/null 'a[$(touch PWNED)]' ]; do break; done",
        "[ x ] >/tmp/r19ext/out 2>&1 -v 'a[$(touch PWNED)]' ]",
    ] {
        lines.push(probe.to_owned());
    }
    let failures: Vec<_> = lines
        .iter()
        .filter(|line| !unreadable(&scan(line)))
        .map(|line| format!("{line:?}: {:?}", scan(line)))
        .collect();
    assert!(failures.is_empty(), "{failures:#?}");
}

#[test]
fn bracket_and_test_read_words_after_a_redirect_as_operands() {
    for (line, argv) in [
        ("[ a > /outside/output ]", "[ a ]"),
        ("[ -n > /outside/output b ]", "[ -n b ]"),
        ("test a > /outside/output c", "test a c"),
        ("test > /outside/output -n c", "test -n c"),
        ("! [ a > /outside/output ]", "[ a ]"),
    ] {
        let asks = scan(line);
        assert!(asks.iter().all(|ask| !ask.unreadable), "{line:?}: {asks:?}");
        assert!(
            asks.iter()
                .any(|ask| ask.patterns.iter().any(|pattern| pattern == argv)),
            "{line:?}: {asks:?}"
        );
        let targets: Vec<_> = asks
            .iter()
            .filter(|ask| ask.kind == PermissionKind::ExternalDirectory)
            .flat_map(|ask| ask.targets.iter().map(|target| target.path.clone()))
            .collect();
        assert!(
            matches!(targets.as_slice(), [path] if path.ends_with("outside/output")),
            "{line:?}: {asks:?}"
        );
    }
}

#[test]
fn redirects_on_compound_commands_are_checked() {
    for line in [
        "( echo a ) > /outside/x",
        "{ echo a; } > /outside/x",
        "if echo a; then :; fi > /outside/x",
        "while [ a ]; do break; done > /outside/x",
        "for f in a; do echo \"$f\"; done > /outside/x",
        "case a in a) echo a;; esac > /outside/x",
        "( [ a ] ) > /outside/x",
        "{ [ a ]; } > /outside/x",
        "if [ a ]; then :; fi > /outside/x",
        "ls && ( echo a ) > /outside/x",
        "( echo a ) 2>&1 > /outside/x | cat",
        "[[ -n a ]] > /outside/x",
        "{ ( echo a ) > /dev/null; } > /outside/x",
    ] {
        let asks = scan(line);
        assert!(asks.iter().all(|ask| !ask.unreadable), "{line:?}: {asks:?}");
        assert!(
            asks.iter()
                .any(|ask| ask.kind == PermissionKind::ExternalDirectory
                    && ask
                        .targets
                        .iter()
                        .any(|target| target.path.ends_with("outside/x"))),
            "{line:?}: {asks:?}"
        );
        // A rule keyed on the redirect sees it in some bash pattern.
        assert_eq!(
            verdict(line, &[("*", "allow"), ("*/outside/x*", "deny")]),
            "deny",
            "{line:?}: {asks:?}"
        );
    }
    // Only the last part of a list gets the redirect.
    let asks = scan("ls && ( echo a ) > /outside/x");
    assert!(
        asks.iter()
            .any(|ask| ask.patterns.iter().any(|pattern| pattern == "ls")),
        "{asks:?}"
    );
    assert!(
        !asks.iter().any(|ask| ask
            .patterns
            .iter()
            .any(|pattern| pattern.starts_with("ls "))),
        "{asks:?}"
    );
}

#[test]
fn compound_redirects_use_the_directory_where_bash_opens_them() {
    let opened_outside = |line: &str| {
        scan(line).iter().any(|ask| {
            ask.targets
                .iter()
                .any(|target| target.path.ends_with("etc/rel"))
        })
    };
    // Bash opens the redirect after a `cd` before the compound command, and
    // before a `cd` inside it.
    assert!(opened_outside("cd /etc && { echo a; } > rel"));
    assert!(opened_outside("cd /etc; ( echo a ) > rel"));
    assert!(!opened_outside("( cd /etc && echo a ) > rel"));
    assert!(!opened_outside("{ cd /etc && echo a; } > rel"));
}

#[cfg(unix)]
#[test]
fn runon_write_guard_reads_the_same_redirects() {
    let cwd = Path::new(PROJECT);
    for (line, expected) in [
        ("git > /outside/out push /outside/arg", Some("/outside/out")),
        ("rm 2>/dev/null -rf /outside/dir", Some("/outside/dir")),
        ("[ a >& /outside/out ]", Some("/outside/out")),
        ("echo a >& /outside/out", Some("/outside/out")),
        ("echo a >&2", None),
        ("echo a 2>&1", None),
        ("{ echo a; } > /outside/out", Some("/outside/out")),
        ("( echo a ) >> /outside/out", Some("/outside/out")),
        ("! echo a > /outside/out", Some("/outside/out")),
        (
            "[ a ] <<EOF > /outside/out\nbody\nEOF",
            Some("/outside/out"),
        ),
    ] {
        let targets: Vec<_> = super::writes::literal_write_targets(line, cwd, &|_| false)
            .into_iter()
            .map(|target| target.path)
            .collect();
        match expected {
            Some(path) => assert!(
                targets
                    .iter()
                    .any(|target| target.ends_with(path.trim_start_matches('/'))),
                "{line:?}: {targets:?}"
            ),
            None => assert!(targets.is_empty(), "{line:?}: {targets:?}"),
        }
        assert!(
            !targets.iter().any(|target| target.ends_with("arg")),
            "{line:?}: {targets:?}"
        );
    }
}

/// The grammar can join the lines after a pipeline whose first stage has a
/// redirect into one command, so the later lines' commands would get no
/// patterns of their own. Bash ends a command at the newline.
#[test]
fn a_command_never_continues_past_a_newline() {
    for (joined, separated) in [
        (
            "a 2>&1 | b | c\nd\nrm -rf y 2>&1 | e",
            "a 2>&1 | b | c; d; rm -rf y 2>&1 | e",
        ),
        (
            "a 2>&1 | grep b | head -20\necho X\nrm -rf y 2>&1 | grep c | head",
            "a 2>&1 | grep b | head -20; echo X; rm -rf y 2>&1 | grep c | head",
        ),
        (
            "set -eo pipefail\ncargo fmt --check\necho FMT_OK\n\
             cargo clippy --locked --all-targets -- -D warnings 2>&1 \
             | grep -E \"^(warning|error)|Finished\" | head -20\necho CLIPPY_DONE\n\
             rm -rf target 2>&1 | grep -E \"^test result|FAILED|panicked\" | head\n\
             echo TESTS_DONE",
            "set -eo pipefail; cargo fmt --check; echo FMT_OK; \
             cargo clippy --locked --all-targets -- -D warnings 2>&1 \
             | grep -E \"^(warning|error)|Finished\" | head -20; echo CLIPPY_DONE; \
             rm -rf target 2>&1 | grep -E \"^test result|FAILED|panicked\" | head; \
             echo TESTS_DONE",
        ),
    ] {
        let asks = scan(joined);
        assert!(
            unreadable(&asks) || verdict(joined, DENY) == "deny",
            "{joined:?}: {asks:?}"
        );
        assert_eq!(verdict(separated, DENY), "deny", "{separated:?}");
    }
    // Newlines the grammar reads correctly keep the line readable.
    for line in [
        "a 2>&1 | b\nrm -rf y 2>&1 | e",
        "a 2>&1 | b | c\nrm -rf y | e",
        "rm \\\n  -rf y 2>&1 | e",
        "echo a &&\nrm -rf y 2>&1",
        "{\n  echo a\n} > /dev/null\nrm -rf y 2>&1",
    ] {
        let asks = scan(line);
        assert!(!unreadable(&asks), "{line:?}: {asks:?}");
        assert_eq!(verdict(line, DENY), "deny", "{line:?}: {asks:?}");
    }
}
