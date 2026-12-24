use super::{indirect::ShellSyntax, scan::scan_with_syntax, PermissionAsk, PermissionKind};
use std::path::Path;

fn scan(line: &str, cwd: &Path) -> Vec<PermissionAsk> {
    scan_with_syntax(line, cwd, cwd, None, ShellSyntax::Bash)
}

fn unreadable(line: &str) -> bool {
    scan(line, Path::new("/workspace/project"))
        .iter()
        .any(|ask| ask.unreadable)
}

#[test]
fn review_six_shell_locale_requires_safe_literal_values() {
    for line in [
        "LC_ALL=zh_TW.Big5; echo fixture",
        "LANG=zh_CN.GBK echo fixture",
        "export LC_CTYPE=ja_JP.SJIS; echo fixture",
        "env LC_TIME=ja_JP.EUC-JP echo fixture",
        "sudo LANG=zh_CN.GB18030 echo fixture",
        "LC_ALL=\"$locale\" echo fixture",
        "read LANG",
        "unset LC_CTYPE",
        "env -u LC_ALL echo fixture",
        "env -u \"$name\" echo fixture",
        "export -n LC_ALL=C; echo fixture",
    ] {
        assert!(unreadable(line), "{line}");
    }
    for line in [
        "LC_ALL=C; echo fixture",
        "LANG=POSIX echo fixture",
        "export LC_CTYPE='en_US.UTF-8'; echo fixture",
        "env LC_TIME=fr_FR.utf8 echo fixture",
        "sudo LANG=C.UTF-8 echo fixture",
    ] {
        assert!(!unreadable(line), "{line}");
    }
}

#[test]
fn review_six_inherited_locale_is_checked_before_scanning() {
    const CHILD: &str = "AFT_TEST_SCANNER_LOCALE_CHILD";
    if let Ok(expected) = std::env::var(CHILD) {
        let cwd = Path::new("/workspace/project");
        let asks = super::scan::scan_with_project_root("echo fixture", cwd, cwd);
        assert_eq!(asks.iter().any(|ask| ask.unreadable), expected == "refuse");
        // The texts of a line that was not parsed must not be compared.
        assert!(asks.iter().all(|ask| ask.directories.is_none()), "{asks:?}");
        return;
    }
    for (lang, ctype, all, expected) in [
        ("zh_TW.Big5", "", "", "refuse"),
        ("en_US.UTF-8", "", "", "allow"),
        ("en_US.UTF-8", "zh_TW.Big5", "", "refuse"),
        ("zh_TW.Big5", "zh_TW.Big5", "C", "allow"),
    ] {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "bash_permissions::review_six_tests::review_six_inherited_locale_is_checked_before_scanning",
            ])
            .env(CHILD, expected)
            .env("LANG", lang)
            .env("LC_CTYPE", ctype)
            .env("LC_ALL", all)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "LANG={lang} LC_CTYPE={ctype} LC_ALL={all}: {}",
            String::from_utf8_lossy(&output.stdout)
        );
    }
}

#[test]
fn review_six_variable_name_subscripts_are_not_arithmetic() {
    for line in [
        "wait -p 'slot[index]'",
        "wait -np 'slot[1+2]'",
        "command wait -p 'slot[index]'",
        "read 'slot[index]'",
        "read -a 'slot[index]'",
        "printf -v 'slot[index]' '%s' fixture",
        "mapfile 'slot[index]'",
        "readarray 'slot[index]'",
        "declare 'slot[index]'",
        "typeset 'slot[index]'",
        "f() { local 'slot[index]'; }",
        "unset 'slot[index]'",
        "[[ -v 'slot[index]' ]]",
        "test -v 'slot[index]'",
        "test \"$operator\" 'slot[index]'",
        "let 'slot[index]=1'",
        "getopts n 'slot[index]'",
    ] {
        assert!(unreadable(line), "{line}");
    }
    for line in [
        "wait -p slot",
        "wait -p 'slot[1]'",
        "read 'slot[1]'",
        "unset 'slot[1]'",
        "[[ -v 'slot[1]' ]]",
        "test -v 'slot[1]'",
    ] {
        assert!(!unreadable(line), "{line}");
    }
    assert!(unreadable("wait -p LANG"));
}

#[test]
fn review_six_code_files_check_stream_ancestors_before_following_links() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    symlink("/", dir.path().join("ancestor")).unwrap();
    symlink("ancestor/dev/stdin", dir.path().join("descriptor")).unwrap();
    symlink("loop", dir.path().join("loop")).unwrap();
    std::fs::write(dir.path().join("regular"), "").unwrap();
    symlink("regular", dir.path().join("ordinary")).unwrap();
    for line in [
        "bash ancestor/dev/aft-missing-fixture",
        "source ancestor/proc/self/fd/0",
        "make -f descriptor",
        "bash loop",
    ] {
        assert!(
            scan(line, dir.path()).iter().any(|ask| ask.unreadable),
            "{line}"
        );
    }
    assert!(scan("bash ordinary", dir.path())
        .iter()
        .all(|ask| !ask.unreadable));
}

#[test]
fn review_six_false_refusals_accept_only_the_modeled_environment() {
    for line in [
        "AFT_TEST_REQUIRE_RUST_ANALYZER=1 cargo test",
        "COLUMNS=200 cargo test",
        "HUSKY=0 git status",
        "PYTHONUNBUFFERED=1 python3 example.py",
        "GIT_PAGER=cat git log",
        "export GIT_EDITOR=true; git status",
        "env GIT_EDITOR=: git status",
    ] {
        assert!(!unreadable(line), "{line}");
    }
    for line in [
        "GIT_PAGER=more git log",
        "export GIT_PAGER='cat -n'; git log",
        "env GIT_PAGER=\"$pager\" git log",
        "GIT_EDITOR=vim git status",
        "GIT_EDITOR= git status",
        "read GIT_EDITOR",
        "AFT_TEST_UNREVIEWED=1 cargo test",
    ] {
        assert!(unreadable(line), "{line}");
    }
}

#[test]
fn review_six_cargo_output_directory_gets_write_policy() {
    let cwd = Path::new("/workspace/project");
    for line in [
        "CARGO_TARGET_DIR=target/fixture cargo build",
        "export CARGO_TARGET_DIR=target/fixture; cargo build",
        "env CARGO_TARGET_DIR=target/fixture cargo build",
    ] {
        let asks = scan(line, cwd);
        assert!(
            asks.iter()
                .all(|ask| !ask.unreadable && ask.kind != PermissionKind::ExternalDirectory),
            "{line}: {asks:?}"
        );
    }
    for line in [
        "CARGO_TARGET_DIR=../out cargo build",
        "CARGO_TARGET_DIR=/outside/project/out; cargo build",
        "export CARGO_TARGET_DIR=/outside/project/out; cargo build",
        "env CARGO_TARGET_DIR=/outside/project/out cargo build",
        "sudo CARGO_TARGET_DIR=/outside/project/out cargo build",
    ] {
        let asks = scan(line, cwd);
        assert!(asks.iter().all(|ask| !ask.unreadable), "{line}: {asks:?}");
        assert!(
            asks.iter()
                .any(|ask| ask.kind == PermissionKind::ExternalDirectory),
            "{line}: {asks:?}"
        );
    }
    assert!(unreadable("CARGO_TARGET_DIR=\"$dest\" cargo build"));
    assert!(unreadable(
        "export CARGO_TARGET_DIR=target/fixture; cd ..; cargo build"
    ));
    assert!(unreadable(
        "env CARGO_TARGET_DIR=target/fixture bash -c 'cargo build'"
    ));
}
