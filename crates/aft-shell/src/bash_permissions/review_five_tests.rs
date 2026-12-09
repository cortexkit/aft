use super::{
    indirect::ShellSyntax,
    scan::{scan_with_syntax, scan_with_syntax_and_case},
    PermissionKind,
};
use std::{collections::HashSet, path::Path};

fn scan(line: &str) -> Vec<super::PermissionAsk> {
    let cwd = Path::new("/workspace/project");
    scan_with_syntax(line, cwd, cwd, None, ShellSyntax::Bash)
}

fn unreadable(line: &str) -> bool {
    scan(line).iter().any(|ask| ask.unreadable)
}

fn unreadable_with_launch_names(line: &str, launch_names: &[&str]) -> bool {
    let cwd = Path::new("/workspace/project");
    let names = launch_names
        .iter()
        .map(|name| (*name).to_owned())
        .collect::<HashSet<_>>();
    scan_with_syntax_and_case(line, cwd, cwd, None, ShellSyntax::Bash, false, Some(&names))
        .iter()
        .any(|ask| ask.unreadable)
}

#[test]
fn launch_env_distinguishes_shell_locals_from_exports() {
    let names = ["HOME", "PATH", "LANG"];
    for line in [
        "SHA=abc; echo \"$SHA\"",
        "read -r SHA; true",
        "for SHA in abc; do echo \"$SHA\"; done",
        "SECONDS=0; echo \"$SECONDS\"",
    ] {
        assert!(!unreadable_with_launch_names(line, &names), "{line}");
        assert!(unreadable(line), "an older caller stays strict: {line}");
    }
    // A local's value is unknown, so it cannot be a git argument that might
    // be an option, or an arithmetic operand.
    for line in [
        "SHA=abc; git show \"$SHA\"",
        "SHA=0; (( SHA += 1 )); echo \"$SHA\"",
    ] {
        assert!(unreadable_with_launch_names(line, &names), "{line}");
    }
}

#[test]
fn launch_env_refuses_inherited_or_exported_names() {
    for line in [
        "HOME=/x; git status",
        "read -r HOME; true",
        "X=1; export X; cargo build",
        "X=1; declare -x X; true",
        "X=1; typeset -x X; true",
        "X=1; readonly -x X; true",
        "set -a; X=1; true",
        "set -o allexport; X=1; true",
        "X=1 true",
        "env X=1 true",
        "export X=1; true",
        "CDPATH=/x; true",
        "PS4=fixture; true",
        "POSIXLY_CORRECT=1; true",
        "GLOBIGNORE=fixture; true",
        ". /workspace/setup.sh; SHA=abc; true",
        "command source /workspace/setup.sh; SHA=abc; true",
    ] {
        assert!(unreadable_with_launch_names(line, &["HOME"]), "{line}");
    }
    assert!(unreadable_with_launch_names("read -r; true", &["REPLY"]));
}

#[test]
fn launch_env_accepts_local_names_with_the_production_snapshot() {
    let cwd = Path::new("/workspace/project");
    let names = crate::agent_child_env::bounded_bash_names(
        Path::new("/bin/bash"),
        ["HOME", "PATH", "LANG"].map(str::to_owned),
        &Default::default(),
    )
    .unwrap();
    let asks = scan_with_syntax_and_case(
        "SHA=abc; echo \"$SHA\"",
        cwd,
        cwd,
        None,
        ShellSyntax::Bash,
        false,
        Some(&names),
    );
    assert!(asks.iter().all(|ask| !ask.unreadable), "{asks:?}");
    assert!(asks
        .iter()
        .any(|ask| ask.patterns.iter().any(|part| part.starts_with("echo"))));
}

#[test]
fn review_five_command_wrapper_exposes_target() {
    let asks = scan("/usr/bin/command echo hello");
    assert!(
        asks.iter().any(|ask| ask.kind == PermissionKind::Bash
            && ask.patterns.iter().any(|part| part == "echo hello")),
        "{asks:?}"
    );
}

#[test]
fn review_five_job_and_history_wrappers_are_unreadable() {
    for line in ["/usr/bin/jobs -x :", "/usr/bin/fc -s"] {
        assert!(unreadable(line), "{line}");
    }
    for line in [
        "/usr/bin/jobs -l",
        "/usr/bin/fc -l",
        "/usr/bin/type echo",
        "/usr/bin/hash echo",
        "/usr/bin/command -v echo",
    ] {
        assert!(!unreadable(line), "{line}");
    }
}

#[test]
fn review_five_code_file_operands_use_the_known_directory() {
    // Code files resolve only against an absolute working folder, and
    // `/workspace/project` has no drive, so it is not absolute on Windows.
    let cwd = Path::new(if cfg!(windows) {
        r"C:\workspace\project"
    } else {
        "/workspace/project"
    });
    let unreadable = |line: &str| {
        scan_with_syntax(line, cwd, cwd, None, ShellSyntax::Bash)
            .iter()
            .any(|ask| ask.unreadable)
    };
    for line in [
        "bash ../../dev/null",
        "source ../../dev/null",
        "make -f ../../dev/null",
        "bash /proc/self/mountinfo",
        "cd /dev && bash ./null",
        "cd \"$dest\" && make -f local.mk",
        "cd \"$dest\" && . ./init.sh",
        "(cd /); bash ../../dev/null",
        "command cd /dev; bash ./null",
        "make -C /dev -f ./null",
    ] {
        assert!(unreadable(line), "{line}");
    }
    for line in [
        "bash ./script.sh",
        "source ./init.sh",
        "make -f local.mk",
        "make -f /dev-local/Makefile",
    ] {
        assert!(!unreadable(line), "{line}");
    }
}

#[test]
fn review_five_bun_exec_does_not_accept_bash_heredocs() {
    assert!(unreadable("bun exec 'cat <<EOF\nordinary text\nEOF'"));
    assert!(unreadable("bun exec 'f() { echo hello; }'"));
    assert!(!unreadable("bun exec 'echo hello && echo world'"));
}

#[test]
fn review_five_shell_assignment_requires_an_inert_name() {
    for line in [
        "UNKNOWN_SETTING=1 true",
        "pnpm_config_example=1 true",
        "export UNKNOWN_SETTING=1",
        "UNKNOWN_SETTING=1; true",
        "for UNKNOWN_SETTING in 1; do true; done",
        "(( UNKNOWN_SETTING=1 ))",
        "read -r UNKNOWN_SETTING",
    ] {
        assert!(unreadable(line), "{line}");
    }
    for line in [
        "CI=1 true",
        "count=1; true",
        "read -r count",
        "PATH=/bin true",
    ] {
        assert!(!unreadable(line), "{line}");
    }
}

#[test]
fn review_five_npm_boolean_does_not_consume_a_modeled_operand() {
    for line in ["npm ls --json false", "npm pack --dry-run true"] {
        assert!(unreadable(line), "{line}");
    }
    for line in [
        "npm ls --json example",
        "npm ls --json -- false",
        "npm install --ignore-scripts",
    ] {
        assert!(!unreadable(line), "{line}");
    }
}

#[test]
fn review_five_false_refusals() {
    for line in [
        "make -j8",
        "make -j 8 test",
        "cargo tree -p example",
        "npm test",
        "npm ci",
        "npm i",
        "git blame f",
        "git describe --tags",
        "git remote -v",
        "git remote show -n origin",
        "git shortlog -sn",
        "git reflog",
        "git clean -fd",
        "git commit -m\"$message\"",
    ] {
        assert!(!unreadable(line), "{line}");
    }
    for line in [
        "git remote add x y",
        "git reflog expire",
        "git clean -i",
        "git commit -m$message",
        "git commit -m\"$message\" -- file",
    ] {
        assert!(unreadable(line), "{line}");
    }
}
