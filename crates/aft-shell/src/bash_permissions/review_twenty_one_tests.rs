//! A function body and every redirect of a function definition run when the
//! function is called, in the directory of that moment, not where the
//! function is defined. The runon write guard reads a compound command's
//! redirects once, in the directory bash opens them in.

use super::redirect_args_tests::{scan, unreadable};
use super::{scan::UNKNOWN_CWD_PERMISSION_REASON, PermissionAsk, PermissionKind};

fn external_targets(asks: &[PermissionAsk]) -> Vec<std::path::PathBuf> {
    asks.iter()
        .filter(|ask| ask.kind == PermissionKind::ExternalDirectory)
        .flat_map(|ask| ask.targets.iter())
        .map(|target| target.path.clone())
        .collect()
}

fn unknown_cwd(asks: &[PermissionAsk]) -> bool {
    asks.iter()
        .any(|ask| ask.reason.as_deref() == Some(UNKNOWN_CWD_PERMISSION_REASON))
}

/// Compares component by component, so Windows separators match too.
fn reports(asks: &[PermissionAsk], tail: &str) -> bool {
    external_targets(asks)
        .iter()
        .any(|target| target.ends_with(tail))
}

/// With two or more redirects after a function body, tree-sitter files only
/// the first under the function definition and wraps the definition in a
/// `redirected_statement` for the rest. Bash opens all of them at each call.
#[test]
fn every_redirect_of_a_function_definition_opens_at_the_call() {
    // The `(( 1 ))` bodies hold no simple command, so only the redirects
    // can make the directory matter.
    for line in [
        "f() { (( 1 )); } 2>&1 >> authorized_keys; cd ~/.ssh; f",
        "f() { (( 1 )); } 2>&1 > rel; cd ..; f",
        "f() { (( 1 )); } 2>/dev/null > rel; cd ..; f",
        "f() { (( 1 )); } < /dev/null > rel; cd ..; f",
        "f() { (( 1 )); } > /dev/null 2> rel; cd ..; f",
        "f() { (( 1 )); } >&2 2> rel; cd ..; f",
        "f() { (( 1 )); } 3>/dev/null > rel; cd ..; f",
        "function f { (( 1 )); } 2>&1 > rel; cd ..; f",
        "f() ( (( 1 )) ) 2>&1 > rel; cd ..; f",
        "f() { (( 1 )); } 2>&1 > rel; (cd .. && f)",
        "f() { (( 1 )); } 2>&1 > rel\ncd ..\nf",
        "f() { (( 1 )); } 2>&1 > rel && cd .. && f",
        "f() { (( 1 )); } <<E > rel\nE\ncd ..; f",
        "f() { (( 1 )); } 2>&1 > rel; cd ..; f; cd w; f",
        "f() { x; } 2>&1 >> authorized_keys; cd ~/.ssh; f",
    ] {
        let asks = scan(line);
        assert!(!unreadable(&asks), "{line:?}: {asks:?}");
        assert!(unknown_cwd(&asks), "{line:?}: {asks:?}");
    }
    // An absolute target names the same file wherever it opens.
    let asks = scan("f() { (( 1 )); } 2>&1 > /outside/keys; f");
    assert!(reports(&asks, "outside/keys"), "{asks:?}");
    // With no directory change, the call runs in the starting directory.
    for line in [
        "f() { (( 1 )); } 2>&1 > rel; f",
        "f() { x; } 2>&1 >> rel; f",
    ] {
        let asks = scan(line);
        assert!(!unknown_cwd(&asks), "{line:?}: {asks:?}");
        assert!(external_targets(&asks).is_empty(), "{line:?}: {asks:?}");
    }
}

/// A compound command inside a function body opens its redirects when the
/// body runs, so in the directory of the call.
#[test]
fn compound_redirects_inside_a_function_body_open_at_the_call() {
    for line in [
        "f() { { (( 1 )); } > victim; }; cd /etc; f",
        "f() { ( (( 1 )) ) > victim; }; cd /etc; f",
        "f() { if (( 1 )); then (( 2 )); fi > victim; }; cd /etc; f",
        "f() { { echo x; } > victim; }; cd /etc; f",
    ] {
        let asks = scan(line);
        assert!(!unreadable(&asks), "{line:?}: {asks:?}");
        assert!(unknown_cwd(&asks), "{line:?}: {asks:?}");
    }
    let asks = scan("f() { { (( 1 )); } > /outside/victim; }; f");
    assert!(reports(&asks, "outside/victim"), "{asks:?}");
    let asks = scan("f() { { (( 1 )); } > victim; }; f");
    assert!(!unknown_cwd(&asks), "{asks:?}");
    assert!(external_targets(&asks).is_empty(), "{asks:?}");
}

/// Path arguments and redirects of simple commands in a function body are
/// resolved in the directory of the call, and a call whose body may change
/// directory leaves the caller's directory unknown.
#[test]
fn simple_commands_in_a_function_body_run_in_the_directory_of_the_call() {
    for line in [
        "f() { rm x; }; cd /etc; f",
        "f() { echo y > z; }; cd /etc; f",
        // The body's `cd` runs at the call, after the `cd` written later.
        "f() { cd /etc; }; cd /workspace/project; f; rm x",
        "g() { cd /etc; }; f() { g; }; cd /workspace/project; f; rm x",
    ] {
        let asks = scan(line);
        assert!(!unreadable(&asks), "{line:?}: {asks:?}");
        assert!(unknown_cwd(&asks), "{line:?}: {asks:?}");
    }
    // A `cd` in the body is followed inside the body. The line changes
    // directory, so the body starts in an unknown directory, and only an
    // absolute `cd` target gives it a known one again. On Windows
    // `/outside` has no drive letter, so it is not absolute there and the
    // directory stays unknown, which asks as well.
    let asks = scan("f() { cd /outside; rm x; }; f");
    if cfg!(windows) {
        assert!(unknown_cwd(&asks), "{asks:?}");
    } else {
        assert!(reports(&asks, "outside/x"), "{asks:?}");
    }
    let asks = scan("f() { rm /outside/x; }; f");
    assert!(reports(&asks, "outside/x"), "{asks:?}");
    // With no directory change anywhere, the body runs where the line starts.
    let asks = scan("f() { rm x; echo y > z; }; f");
    assert!(!unknown_cwd(&asks), "{asks:?}");
    assert!(external_targets(&asks).is_empty(), "{asks:?}");
}

#[cfg(unix)]
fn guard_targets(line: &str) -> Vec<std::path::PathBuf> {
    let cwd = std::path::Path::new(super::redirect_args_tests::PROJECT);
    super::writes::literal_write_targets(line, cwd, &|_| false)
        .into_iter()
        .map(|target| target.path)
        .collect()
}

/// Bash opens a compound command's redirect once, before the compound runs,
/// not again in the directory of each command inside it.
#[cfg(unix)]
#[test]
fn runon_write_guard_opens_a_compound_redirect_once() {
    for line in [
        "(cd sub && echo x) > out",
        "{ cd sub; echo x; } > out",
        "(cd sub; echo x) > out",
    ] {
        let found = guard_targets(line);
        assert!(
            found.iter().any(|target| target.ends_with("project/out")),
            "{line:?}: {found:?}"
        );
        assert!(
            !found.iter().any(|target| target.ends_with("sub/out")),
            "{line:?}: {found:?}"
        );
    }
}

/// Redirects on `if`, `while`, `until` and `case`, and every redirect of a
/// function definition, are reported.
#[cfg(unix)]
#[test]
fn runon_write_guard_reads_every_compound_and_function_redirect() {
    for (line, expected) in [
        ("f() { x; } 2>&1 > rel; f", "project/rel"),
        ("f() { x; } 2>&1 > /outside/f; f", "outside/f"),
        ("f() { x; } < /dev/null >> rel; f", "project/rel"),
        ("if x; then :; fi > out", "project/out"),
        ("if cd .; then :; fi > out", "project/out"),
        ("while false; do :; done > out", "project/out"),
        ("while cd .; do break; done > out", "project/out"),
        ("until x; do :; done > out", "project/out"),
        ("case a in a) x;; esac > out", "project/out"),
        ("cd sub && if x; then :; fi > out", "sub/out"),
    ] {
        let found = guard_targets(line);
        assert!(
            found.iter().any(|target| target.ends_with(expected)),
            "{line:?}: {found:?}"
        );
    }
    // A relative function target after a directory change has no known path.
    let found = guard_targets("f() { x; } 2>&1 > rel; cd /etc; f");
    assert!(
        !found.iter().any(|target| target.ends_with("rel")),
        "{found:?}"
    );
}
