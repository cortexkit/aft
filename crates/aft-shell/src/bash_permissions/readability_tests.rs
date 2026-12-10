use super::{scan::scan_with_project_root, PermissionKind};
use std::path::Path;

fn assert_readable(commands: &[&str]) {
    let cwd = Path::new(".");
    for command in commands {
        let asks = scan_with_project_root(command, cwd, cwd);
        assert!(
            asks.iter().all(|ask| !ask.unreadable),
            "{command}: {asks:?}"
        );
    }
}

#[test]
fn modeled_words_and_expansions() {
    assert_readable(&[
        "printf '%s' literal 'single' \"double\" $'x\\t'",
        "printf '%s' $HOME ${HOME} \"$@\" $1 $$ $? $# $- $!",
        "printf '%s' ${VALUE:-one} ${VALUE-two} ${VALUE:+three} ${VALUE+four}",
        "printf '%s' ${VALUE#p} ${VALUE##p} ${VALUE%s} ${VALUE%%s}",
        "printf '%s' ${VALUE/p/s} ${VALUE//p/s} ${VALUE^^} ${VALUE,,} ${#VALUE}",
        "printf '%s' \"${VALUES[0]}\" \"${VALUES[@]}\" \"${VALUES[*]}\"",
        "printf '%s' $(echo x) `echo y` \"$(< file)\"",
        "diff <(printf '%s' one) <(printf '%s' two); printf '%s' hi > >(cat)",
    ]);
}

#[test]
fn modeled_control_flow_and_io() {
    assert_readable(&[
        "! false && (true || false); { echo ok; } & wait",
        "time -p echo ok | cat",
        "if true; then echo a; elif false; then echo b; else echo c; fi",
        "while false; do echo a; done; until true; do echo b; done",
        "for f in one two; do echo \"$f\"; done",
        "case \"$VALUE\" in a|b) echo yes ;; *) echo no ;; esac",
        "echo test 2>&1 > file < input; exec 3>&-",
        "read -r item <<< literal",
        "cat <<'EOF'\n$(not a command)\nEOF\n",
        "cat <<EOF\n$HOME ${VALUE:-x} $(echo y)\nEOF\n",
        "f() { local n=1; echo \"$n\"; }; f",
    ]);
}

#[test]
fn modeled_assignments_and_builtins() {
    assert_readable(&[
        "name=value; LANG=C printf '%s' \"$name\"; unset name",
        "PATH=/bin printf '%s' yes",
        "export PATH=/bin; export -n PATH",
        "IFS=: read -r item; cd ./folder",
        "set -eux; set +e +u +x; set -o pipefail; set -o errexit; set -o nounset; set -- one two",
        "command -v git; command git status",
        "source ./script.sh",
        ". ./other.sh",
        "trap 'printf %s done' EXIT",
        "test \"$VALUE\" -eq 1; [ \"$VALUE\" -gt 3 ]; [[ \"$VALUE\" == ok ]]",
    ]);
}

#[test]
fn unsetting_protected_names_remains_readable() {
    assert_readable(&["unset RUSTC_WRAPPER; printf '%s' marker", "unset ENV"]);
    assert_unreadable("cmd=printf; unset cmd; \"$cmd\" marker", Path::new("."));
}

#[test]
fn read_destinations_use_shell_name_case() {
    assert_readable(&["read -r env <<< marker", "read -r ld_marker <<< marker"]);
    for command in [
        "read -r ENV <<< marker",
        "read -r LD_marker <<< marker",
        "read -r GIT_SSH_marker <<< marker",
        "read -r git_ssh_marker <<< marker",
    ] {
        assert_unreadable(command, Path::new("."));
    }
}

#[test]
fn child_environment_names_reject_lowercase_configuration_prefixes() {
    for command in [
        "npm_config_fixture=marker printf '%s' marker",
        "env npm_config_fixture=marker printf '%s' marker",
        "sudo npm_config_fixture=marker printf '%s' marker",
        "export npm_config_fixture=marker; printf '%s' marker",
    ] {
        assert_unreadable(command, Path::new("."));
    }
}

#[test]
fn modeled_integer_sources_and_expressions() {
    assert_readable(&[
        "echo \"$(( $? + $$ + $# + ${#NAME} ))\"",
        "((2 > 0)); [[ 2 -ne 3 ]]",
    ]);
    // A variable's value and a command's output are never known integers.
    for command in [
        "n=2; echo \"$((n+1))\"",
        "n=2; ((n > 0))",
        "n=2; [[ n -ne 3 ]]",
        "n=$(date +%s); m=$(wc -l < file); p=$(nproc); echo \"$((n+m+p))\"",
        "echo \"$(( $(nproc) + 1 ))\"",
        "start=$SECONDS; echo \"$((SECONDS-start))\"",
        "for n in 2 3; do echo \"$((n-1))\"; done",
        "for ((i=0;i<2;i++)); do echo \"$((i+1))\"; done",
    ] {
        assert_unreadable(command, Path::new("."));
    }
}

#[test]
fn modeled_heads_expose_the_command_basename() {
    let cwd = Path::new(".");
    for command in [
        "./git status",
        "~/bin/git status",
        "\"$HOME/bin/git\" status",
        "PATH=/bin git status",
        "export PATH=/bin; git status",
    ] {
        let asks = scan_with_project_root(command, cwd, cwd);
        assert!(
            asks.iter().all(|ask| !ask.unreadable),
            "{command}: {asks:?}"
        );
        assert!(
            asks.iter()
                .any(|ask| ask.kind == PermissionKind::Bash && ask.patterns == ["git status"]),
            "{command}: {asks:?}"
        );
    }
}

#[test]
fn grammar_builtins_expose_their_permission_resources() {
    let cwd = Path::new(".");
    let asks = scan_with_project_root("export PATH=/bin; unset NAME; [ n -eq 1 ]", cwd, cwd);
    for resource in ["export PATH=/bin", "unset NAME", "[ n -eq 1 ]"] {
        assert!(
            asks.iter()
                .any(|ask| ask.patterns == [resource] && !ask.unreadable),
            "{asks:?}"
        );
    }
}

#[test]
fn unknown_syntax_uses_only_the_unreadable_approval() {
    let cwd = Path::new(".");
    for command in [
        "echo ${VALUE:1:2}",
        "echo ${!VALUE}",
        "echo $[1+2]",
        "echo \"$UNKNOWN\"; \"$UNKNOWN\"",
        "set -k",
        "IFS=:; read a",
        "if true; then",
        "echo \"$((SECONDS+1))\"; unset 'SECONDS'",
        "cmd=1; ((cmd++)); \"$cmd\"",
        "cmd=1; for n in 2; do ((cmd++)); done; \"$cmd\"",
        // An assigned command head is an unknown value.
        "cmd=git; \"$cmd\" status",
    ] {
        let asks = scan_with_project_root(command, cwd, cwd);
        assert!(
            matches!(asks.as_slice(), [ask] if is_unreadable_approval(ask)),
            "{command}: {asks:?}"
        );
    }
}

fn is_unreadable_approval(ask: &super::PermissionAsk) -> bool {
    ask.kind == PermissionKind::Bash
        && ask.unreadable
        && ask.patterns == ["*"]
        && ask.always.is_empty()
        && ask.targets.is_empty()
}

fn assert_unreadable(command: &str, cwd: &Path) {
    let asks = scan_with_project_root(command, cwd, cwd);
    let mut unreadable = asks.iter().filter(|ask| ask.unreadable);
    assert!(
        unreadable.next().is_some_and(is_unreadable_approval) && unreadable.next().is_none(),
        "{command}: {asks:?}"
    );
}

#[test]
fn unmodeled_launcher_assignments_share_shell_protections() {
    let cwd = Path::new(".");
    for command in [
        "PS4=marker bash -xc :",
        "env PS4=marker bash -xc :",
        "env SHELLOPTS=xtrace PS4=marker bash -c :",
        "sudo PS4=marker bash -xc :",
        "env BASHOPTS=checkwinsize bash -c :",
        "sudo PROMPT_COMMAND= bash -c :",
    ] {
        assert_unreadable(command, cwd);
    }
    assert_readable(&[
        "PATH=/bin printf '%s' yes",
        "env PATH=/bin printf '%s' yes",
        "sudo PATH=/bin printf '%s' yes",
    ]);
}

#[test]
fn unmodeled_environment_hooks_are_opaque_in_both_positions() {
    let cwd = Path::new(".");
    for key in [
        "GIT_EXTERNAL_DIFF",
        "GIT_SSH",
        "GIT_SSH_COMMAND",
        "GIT_SSH_VARIANT",
        "GIT_CONFIG_NOSYSTEM",
        "GIT_EXEC_PATH",
        "GIT_EDITOR",
        "GIT_SEQUENCE_EDITOR",
        "GIT_PAGER",
        "GIT_ASKPASS",
        "SSH_ASKPASS",
        "GIT_PROXY_COMMAND",
        "PAGER",
        "EDITOR",
        "VISUAL",
        "LD_PRELOAD",
        "DYLD_INSERT_LIBRARIES",
        "BASH_ENV",
        "ENV",
        "IFS",
        "NODE_OPTIONS",
        "RUSTC_WRAPPER",
        "ZDOTDIR",
    ] {
        for launcher in ["", "env ", "sudo "] {
            assert_unreadable(&format!("{launcher}{key}= printf '%s' marker"), cwd);
        }
    }
}

#[test]
fn unmodeled_brace_expansions_are_opaque_in_arguments() {
    let cwd = Path::new(".");
    for command in [
        "printf '%s' item{one,two}",
        "printf '%s' item{1..3}",
        "printf '%s' item{one,'two three'}",
        "printf '%s' item{${VALUE},two}",
        "printf '%s' item{outer{one,two}}",
        "printf '%s' item{1.\\\n.3}",
        "printf '%s' item{one,\\\ntwo}",
        "bash -c 'printf %s item{one,two}'",
    ] {
        assert_unreadable(command, cwd);
    }
    assert_readable(&[
        r#"printf '%s' '{}' {literal} 'quoted{one,two}' "{1..3}""#,
        r"printf '%s' item\{one,two\} item{one\,two}",
        r#"printf '%s' item{"one,two"} item{1".."3}"#,
    ]);
}

#[test]
fn unmodeled_zsh_command_heads_are_opaque() {
    let cwd = Path::new(".");
    for command in [
        "zsh -c 'noglob printf %s marker'",
        "zsh -c 'nocorrect printf %s marker'",
        "zsh -c '=printf %s marker'",
        "zsh -c '- printf %s marker'",
        "true && noglob printf %s marker",
        "zsh -c 'true; (nocorrect printf %s marker)'",
    ] {
        assert_unreadable(command, cwd);
    }
    assert_readable(&["printf '%s' noglob =printf"]);
}

#[test]
fn review_2_posix_arithmetic_commands_are_opaque() {
    let cwd = Path::new(".");
    for shell in [
        "sh",
        "dash",
        "ash",
        "posh",
        "yash",
        "busybox sh",
        "busybox ash",
    ] {
        assert_unreadable(&format!("{shell} -c '((1)); :'"), cwd);
    }
    assert_readable(&["bash -c '((1)); :'", "sh -c 'echo $((1+2)); ( : )'"]);
}

#[test]
fn review_2_posix_ansi_c_words_are_opaque() {
    let cwd = Path::new(".");
    for shell in [
        "sh",
        "dash",
        "ash",
        "posh",
        "yash",
        "busybox sh",
        "busybox ash",
    ] {
        assert_unreadable(&format!(r#"{shell} -c "printf %s \$'marker'""#), cwd);
    }
    assert_readable(&[
        r#"bash -c "printf %s \$'marker'""#,
        r#"sh -c "printf %s \"\$'marker'\"""#,
        r#"sh -c 'bash -c "((1)); :"'"#,
    ]);
}

#[test]
fn posix_host_fallback_uses_posix_readability() {
    use super::scan::{scan_with_syntax, shell_syntax};

    let cwd = Path::new(".");
    for (path, unreadable) in [("/bin/sh", true), ("/bin/bash", false)] {
        for command in ["((1)); :", "printf %s $'marker'"] {
            let asks = scan_with_syntax(command, cwd, cwd, None, shell_syntax(Path::new(path)));
            assert_eq!(
                asks.iter().any(|ask| ask.unreadable),
                unreadable,
                "{path}: {command}"
            );
        }
    }
}

#[test]
fn review_2_tool_environment_hooks_are_opaque() {
    let cwd = Path::new(".");
    for key in [
        "TAR_OPTIONS",
        "MAKEFLAGS",
        "MFLAGS",
        "RUSTC",
        "RUSTDOC",
        "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER",
        "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER",
        "CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUNNER",
        "npm_config_node_options",
        "NPM_CONFIG_NODE_OPTIONS",
        "npm_config_script_shell",
        "PS0",
        "PROMPT",
        "PROMPT1",
        "PROMPT2",
        "PROMPT3",
        "PROMPT4",
        "RPROMPT",
        "RPROMPT2",
        "RPS1",
        "RPS2",
        "SPROMPT",
        "MANOPT",
        "BROWSER",
    ] {
        for launcher in ["", "env ", "sudo "] {
            assert_unreadable(&format!("{launcher}{key}= printf '%s' marker"), cwd);
        }
    }
    assert_readable(&[
        "CARGO_TERM_COLOR=never CARGO_BUILD_JOBS=2 cargo check",
        "npm_config_loglevel=warn npm_config_fund=false npm --version",
        "unset TAR_OPTIONS MAKEFLAGS RUSTC",
    ]);
}

#[test]
fn review_2_zsh_launcher_payloads_are_opaque() {
    let cwd = Path::new(".");
    for command in ["zsh -c ':'", "env /bin/zsh -fc ':'", "zsh -c ''"] {
        assert_unreadable(command, cwd);
    }
}

#[test]
fn review_2_jobs_builtin_is_opaque() {
    assert_unreadable("jobs -x :", Path::new("."));
}

#[test]
fn review_2_history_heads_are_opaque_but_pipeline_negation_is_not() {
    let cwd = Path::new(".");
    for command in ["!!", "!marker", "!42", "printf %s hi; !-1"] {
        assert_unreadable(command, cwd);
    }
    let asks = scan_with_project_root("! false | true", cwd, cwd);
    assert!(asks.iter().all(|ask| !ask.unreadable), "{asks:?}");
    for head in ["false", "true"] {
        assert!(asks.iter().any(|ask| ask.patterns == [head]), "{asks:?}");
    }
}

#[test]
fn review_2_git_program_options_are_opaque() {
    let cwd = Path::new(".");
    for command in [
        "git rebase -x : HEAD",
        "git rebase HEAD --exec=:",
        "git rebase --exe=:",
        "git rebase -ix: HEAD",
        "git -c alias.rebase=status rebase -x : HEAD",
        "git bisect run :",
        "git submodule --quiet foreach --recursive :",
        "git filter-branch --tree-filter : HEAD",
        "git filter-branch --index-filter : HEAD",
        "git difftool -x: HEAD",
        "git difftool --extcmd=: HEAD",
        "git difftool -t vimdiff HEAD",
        "git mergetool -t vimdiff",
        "git grep -Oless marker",
        "git grep --open-files-in-pager=less marker",
        "git clone -u: origin",
        "git fetch-pack --exec=: origin",
        "git fetch --upload-pack=: origin",
        "git ls-remote --upload-pack=: origin",
        "git push --receive-pack=: origin",
        "git push -q origin $REF",
        "git push \"-$OPT\" origin",
        "git send-pack --exec=: origin",
    ] {
        assert_unreadable(command, cwd);
    }
    assert_readable(&[
        "git rebase --continue",
        "git bisect log",
        "git submodule status --recursive",
        "git difftool --no-prompt HEAD -- -x",
        "git mergetool --tool-help",
        "git grep -e -O",
        "git grep -- marker -O",
        "git push -q -- origin \"$REF\"",
        "git push \"origin-$SUFFIX\"",
        "git log -t -- --upload-pack",
    ]);
}
