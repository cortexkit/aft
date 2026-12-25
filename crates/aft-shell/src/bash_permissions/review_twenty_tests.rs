//! Lines joined into any kind of node, line continuations and blanks
//! between words, redirects on function definitions and on `cd`, and the
//! runon write guard's redirect details.

use super::redirect_args_tests::{scan, unreadable, verdict, DENY};
use super::{scan::UNKNOWN_CWD_PERMISSION_REASON, PermissionAsk, PermissionKind};

fn bash_patterns(asks: &[PermissionAsk]) -> Vec<String> {
    asks.iter()
        .filter(|ask| ask.kind == PermissionKind::Bash)
        .flat_map(|ask| ask.patterns.iter().cloned())
        .collect()
}

fn external_targets(asks: &[PermissionAsk]) -> Vec<String> {
    asks.iter()
        .filter(|ask| ask.kind == PermissionKind::ExternalDirectory)
        .flat_map(|ask| ask.targets.iter())
        .map(|target| target.path.to_string_lossy().into_owned())
        .collect()
}

fn unknown_cwd(asks: &[PermissionAsk]) -> bool {
    asks.iter()
        .any(|ask| ask.reason.as_deref() == Some(UNKNOWN_CWD_PERMISSION_REASON))
}

const HIDDEN: &[(&str, &str)] = &[
    ("*", "allow"),
    ("git push *", "deny"),
    ("rm *", "deny"),
    ("reboot*", "deny"),
];

/// The grammar joins the next lines into an `unset` or `export -n` after a
/// pipeline of three or more stages. Bash runs the hidden commands.
#[test]
fn lines_joined_into_any_node_kind_are_unreadable() {
    for line in [
        "a | b | unset\nrm important\ngit push origin main 2>&1",
        "a 2>&1 | b | unset\ngit push origin main 2>&1 | e",
        "a 2>&1 | b | unset\nrm important 2>&1",
        "a 2>&1 | b | export -n\ngit push origin main 2>&1 | e",
        "a 2>&1 | b | unset\nreboot </dev/null",
        "a|b|unset\nreboot 2>&1",
        "bash -c 'a 2>&1 | b | unset\ngit push origin main 2>&1 | e'",
        "x=$(a 2>&1 | b | unset\ngit push origin main 2>&1 | e)",
        "a 2>&1 | b | unset\ngit push origin main 2>&1 && e",
        // On a heredoc opener's line, bash starts the body at the first
        // newline, so `rm` would be body text, not a command after `|`.
        "cat <<E |\nrm -rf y\nE",
    ] {
        let asks = scan(line);
        assert!(unreadable(&asks), "{line:?}: {asks:?}");
        assert_ne!(verdict(line, HIDDEN), "allow", "{line:?}");
    }
    // The grammar also joins the next lines into a plain command. That one the
    // scanner reads as separate commands, so the rule for `rm` applies.
    let line = "a 2>&1 | b | c\nd\nrm -rf y 2>&1 | e";
    let asks = scan(line);
    assert!(!unreadable(&asks), "{asks:?}");
    assert!(bash_patterns(&asks).contains(&"rm -rf y".to_owned()));
    assert_eq!(verdict(line, HIDDEN), "deny");
    // The scanner reads `[` as a command, which ends at the newline (also
    // after an escaped backslash), so `rm` gets its own patterns.
    for line in ["[ -n x\nrm -rf y ]", "[ -n x \\\\\nrm -rf y ]"] {
        let asks = scan(line);
        assert!(
            unreadable(&asks) || verdict(line, HIDDEN) == "deny",
            "{line:?}: {asks:?}"
        );
    }
}

/// Newlines bash reads as separators or blank space keep a line readable.
#[test]
fn newlines_where_bash_allows_them_stay_readable() {
    let failures = [
        "a 2>&1 | b\nrm -rf y 2>&1 | e",
        "echo a &&\nrm -rf y 2>&1",
        "echo a ||\n\n# why\nrm -rf y",
        "echo a |\nrm -rf y",
        "echo a |&\nrm -rf y",
        "{\n  echo a\n} > /dev/null\nrm -rf y 2>&1",
        "(\n  echo a\n)\nrm -rf y",
        "if echo a\nthen\n  echo b\nelif echo c\nthen echo d\nelse\n  echo e\nfi",
        "while echo a\ndo\n  echo b\ndone",
        "for x in a b\ndo\n  echo \"$x\"\ndone",
        "case a in\n  a)\n    echo a\n    ;;\n  *) echo b;;\nesac",
        "f()\n{\n  echo a\n}\nf",
        "x=$(\n  echo a\n  echo b\n)",
        "echo \"a\nb\" 'c\nd'",
        "(( 1 +\n 2 ))",
        "echo $((1 +\n2))",
        "[[ -n a &&\n -n b ]]",
        "cat <<EOF | grep x > out\nbody\nEOF",
        "cat <<EOF > out\nbody\nEOF",
        "cat > out <<EOF\nbody\nEOF\necho done",
        "cat <<EOF 2>&1 | tee out\nbody\nEOF",
        "{ cat <<EOF\nbody\nEOF\n} > out",
        "cat <<-EOF\n\tbody\n\tEOF",
        "cat >> f <<'EOF'\n\n\nbody\nEOF\necho done",
        "echo a # note \\\necho b",
        "rm \\\n  -rf y 2>&1 | e",
    ]
    .into_iter()
    .filter(|line| unreadable(&scan(line)))
    .collect::<Vec<_>>();
    assert!(failures.is_empty(), "{failures:#?}");
}

/// A line continuation, repeated blanks or a tab between two words hide
/// them from a rule: the host reads a space in a rule as exactly one space
/// (and a trailing ` *` as optional), so `git push *` matches neither
/// `git \⏎push --force` nor `git\tpush --force`.
#[test]
fn blanks_between_words_still_hit_argument_rules() {
    for (line, argv) in [
        ("git \\\npush --force", "git push --force"),
        ("git push \\\n--force", "git push --force"),
        ("git \\\n  push --force", "git push --force"),
        ("rm \\\n-rf y", "rm -rf y"),
        ("git  push --force", "git push --force"),
        ("git\tpush --force", "git push --force"),
        ("git push\t--force", "git push --force"),
        ("git push\t2>&1", "git push"),
        ("git \\\npush --force > /dev/null", "git push --force"),
        ("echo a && git \\\npush --force", "git push --force"),
    ] {
        let asks = scan(line);
        assert!(!unreadable(&asks), "{line:?}: {asks:?}");
        assert!(
            bash_patterns(&asks).iter().any(|pattern| pattern == argv),
            "{line:?}: {asks:?}"
        );
        assert_eq!(verdict(line, DENY), "deny", "{line:?}: {asks:?}");
    }
    // A plain line gets no extra pattern.
    assert_eq!(
        bash_patterns(&scan("git push --force")),
        ["git push --force"]
    );
}

/// Bash opens a function definition's redirects each time it is called.
#[test]
fn redirects_on_a_function_definition_are_checked() {
    for line in [
        "f() { echo k; } >> /outside/keys; f",
        "f() { :; } > /outside/keys; f",
        "function f { :; } > /outside/keys; f",
        "f() ( : ) > /outside/keys; f",
        "f() { :; } 2>/outside/keys; f",
    ] {
        let asks = scan(line);
        assert!(!unreadable(&asks), "{line:?}: {asks:?}");
        assert!(
            external_targets(&asks)
                .iter()
                // Windows reports the target with its own separator.
                .any(|target| target.replace('\\', "/").ends_with("outside/keys")),
            "{line:?}: {asks:?}"
        );
        assert_eq!(
            verdict(line, &[("*", "allow"), ("*/outside/keys*", "deny")]),
            "deny",
            "{line:?}: {asks:?}"
        );
    }
    let asks = scan("f() { echo k; } >> /outside/keys; f");
    assert!(
        bash_patterns(&asks).contains(&"echo k >> /outside/keys".to_owned()),
        "{asks:?}"
    );
    // The target opens in the directory of the call, which the scan can't
    // tell once anything changes directory.
    for line in [
        "f() { :; } > passwd; cd /etc; f",
        "cd /etc; f() { :; } > passwd; f",
        "f() { cd /etc; } ; g() { :; } > passwd; f; g",
    ] {
        let asks = scan(line);
        assert!(unknown_cwd(&asks), "{line:?}: {asks:?}");
    }
    // With no directory change, it opens in the starting directory.
    let asks = scan("f() { :; } > out.txt; f");
    assert!(!unknown_cwd(&asks), "{asks:?}");
    assert!(external_targets(&asks).is_empty(), "{asks:?}");
}

/// `cd`, `pushd` and `popd` get no ask of their own, but a redirect that
/// writes a file still does.
#[test]
fn a_directory_change_that_writes_a_file_asks() {
    for (line, pattern) in [
        ("cd . > src/main.rs", "cd . > src/main.rs"),
        ("{ cd .; } > out", "cd . > out"),
        ("( cd /etc ) > out", "cd /etc > out"),
        ("cd . 2>out && git status", "cd . 2>out"),
        ("pushd . >> log", "pushd . >> log"),
        ("cd . >& out", "cd . >& out"),
        ("cd . > \"$f\"", "cd . > \"$f\""),
        ("f() { cd .; } > out; f", "cd . > out"),
    ] {
        let asks = scan(line);
        assert!(!unreadable(&asks), "{line:?}: {asks:?}");
        assert!(
            bash_patterns(&asks).iter().any(|p| p == pattern),
            "{line:?}: {asks:?}"
        );
        assert_eq!(
            verdict(line, &[("*", "ask"), ("git status", "allow")]),
            "ask",
            "{line:?}"
        );
    }
    for line in [
        "cd /tmp > /dev/null",
        "cd . 2>&1",
        "cd . >/dev/null 2>&1 && git status",
        "pushd . > /dev/null",
        "cd . < input",
        "cd . >&2",
        "cd . 2>&1-",
    ] {
        let asks = scan(line);
        assert!(
            !bash_patterns(&asks)
                .iter()
                .any(|pattern| pattern.starts_with("cd") || pattern.starts_with("pushd")),
            "{line:?}: {asks:?}"
        );
    }
}

#[cfg(unix)]
#[test]
fn runon_write_guard_reads_descriptor_moves_heredoc_lines_and_escapes() {
    let cwd = std::path::Path::new(super::redirect_args_tests::PROJECT);
    let targets = |line: &str| -> Vec<String> {
        super::writes::literal_write_targets(line, cwd, &|_| false)
            .into_iter()
            .map(|target| target.path.to_string_lossy().into_owned())
            .collect()
    };
    for line in ["git 2>&1- push", "git >&2- push", "echo a >&2-"] {
        assert!(targets(line).is_empty(), "{line:?}: {:?}", targets(line));
    }
    for (line, expected) in [
        ("cat <<E | git >/outside/x push --force\nx\nE", "outside/x"),
        (
            "cat <<EOF | grep x > /outside/out\nbody\nEOF",
            "outside/out",
        ),
        ("cat <<EOF && tee /outside/tee\nbody\nEOF", "outside/tee"),
        ("git >/outside/a\\ b push", "outside/a b"),
        ("f() { :; } > /outside/f; f", "outside/f"),
        ("f() { :; } > rel; f", "project/rel"),
    ] {
        let found = targets(line);
        assert!(
            found.iter().any(|target| target.ends_with(expected)),
            "{line:?}: {found:?}"
        );
    }
    // A relative function target after a directory change has no known path.
    let found = targets("f() { :; } > rel; cd /etc; f");
    assert!(
        !found.iter().any(|target| target.ends_with("rel")),
        "{found:?}"
    );
}
