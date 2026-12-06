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
        "NAME=value; LANG=C printf '%s' \"$NAME\"; unset NAME",
        "PATH=/bin printf '%s' yes",
        "export PATH=/bin; export -n PATH",
        "IFS=: read -r item; cd ./folder",
        "set -eux; set +e +u +x; set -o pipefail; set -o errexit; set -o nounset; set -- one two",
        "command -v git; command git status",
        "source ./script.sh; . ./other.sh",
        "trap 'printf %s done' EXIT",
        "test \"$VALUE\" -eq 1; [ \"$VALUE\" -gt 3 ]; [[ \"$VALUE\" == ok ]]",
    ]);
}

#[test]
fn modeled_integer_sources_and_expressions() {
    assert_readable(&[
        "n=2; echo \"$((n+1))\"; ((n > 0)); [[ n -ne 3 ]]",
        "echo \"$(( $? + $$ + $# + ${#NAME} ))\"",
        "n=$(date +%s); m=$(wc -l < file); p=$(nproc); echo \"$((n+m+p))\"",
        "start=$SECONDS; echo \"$((SECONDS-start))\"",
        "for n in 2 3; do echo \"$((n-1))\"; done",
        "for ((i=0;i<2;i++)); do echo \"$((i+1))\"; done",
    ]);
}

#[test]
fn modeled_heads_expose_the_command_basename() {
    let cwd = Path::new(".");
    for command in [
        "./git status",
        "~/bin/git status",
        "\"$HOME/bin/git\" status",
        "CMD=git; \"$CMD\" status",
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
        "source /proc/self/fd/0",
        "echo \"$((SECONDS+1))\"; unset 'SECONDS'",
        "CMD=1; ((CMD++)); \"$CMD\"",
        "CMD=1; for n in 2; do ((CMD++)); done; \"$CMD\"",
    ] {
        let asks = scan_with_project_root(command, cwd, cwd);
        assert!(
            matches!(asks.as_slice(), [ask] if ask.unreadable && ask.patterns == ["*"] && ask.always.is_empty()),
            "{command}: {asks:?}"
        );
    }
}
