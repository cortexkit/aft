use super::{indirect::ShellSyntax, scan::scan_with_syntax_and_case};
use std::path::Path;

fn unreadable_with_case(line: &str, fold_executable_case: bool) -> bool {
    let cwd = Path::new("/workspace/project");
    scan_with_syntax_and_case(
        line,
        cwd,
        cwd,
        None,
        ShellSyntax::Bash,
        fold_executable_case,
        None,
    )
    .iter()
    .any(|ask| ask.unreadable)
}

fn unreadable(line: &str) -> bool {
    unreadable_with_case(line, false)
}

#[test]
fn review_seven_launch_options_that_change_parsing_refuse_the_payload() {
    for line in [
        "bash -k -c 'bash -c true BASH_ENV=/dev/stdin'",
        "bash -kc 'git diff HEAD GIT_EXTERNAL_DIFF=fixture'",
        "bash -o keyword -c 'cargo test RUSTC_WRAPPER=fixture'",
        "sh -k -c 'sh -c true ENV=/dev/stdin'",
        "sudo bash -k -c 'cargo test RUSTC_WRAPPER=fixture'",
        "find . -maxdepth 0 -exec bash -k -c 'echo fixture' \\;",
        "bash -a -c 'echo fixture'",
        "bash -o allexport -c 'echo fixture'",
        "bash -i -c 'echo fixture'",
        "bash -H -c 'echo fixture'",
        "bash -o history -c 'echo fixture'",
        "bash -o histexpand -c 'echo fixture'",
        "bash -P -c 'echo fixture'",
        "bash -o physical -c 'echo fixture'",
        "bash --posix -c 'echo fixture'",
        "bash -o posix -c 'echo fixture'",
        "bash -O expand_aliases -c 'echo fixture'",
        "bash -O extglob -c 'echo fixture'",
        "bash -o vi -c 'echo fixture'",
    ] {
        assert!(unreadable(line), "{line}");
    }
    for line in [
        "bash -c 'echo fixture'",
        "bash -eu -o pipefail -c 'echo fixture'",
        "bash -x -o errexit -c 'echo fixture'",
        "bash -lc 'echo fixture'",
        "bash --noprofile --norc -c 'echo fixture'",
        "sh -e -c 'echo fixture'",
    ] {
        assert!(!unreadable(line), "{line}");
    }
}

#[test]
fn review_seven_builtin_wrapper_executables_check_name_operands() {
    for line in [
        "/usr/bin/read 'slot[$(git push)]' <<< fixture",
        "/usr/bin/read 'slot[index]' < /dev/null",
        "/usr/bin/read -r 'slot[index]' < /dev/null",
        "command /usr/bin/read 'slot[index]' < /dev/null",
        "/usr/bin/wait -p 'slot[index]'",
    ] {
        assert!(unreadable(line), "{line}");
    }
    for line in [
        "Read 'slot[$(git push)]' <<< fixture",
        "READ 'slot[index]' < /dev/null",
        "/usr/bin/READ 'slot[index]' < /dev/null",
        "WAIT -p 'slot[index]'",
    ] {
        assert!(unreadable_with_case(line, true), "{line}");
    }
    for line in [
        "/usr/bin/read -r line < /dev/null",
        "/usr/bin/read 'slot[1]' < /dev/null",
        "/usr/bin/wait -p slot",
    ] {
        assert!(!unreadable(line), "{line}");
    }
    assert!(!unreadable_with_case("Read -r line < /dev/null", true));
}

#[test]
fn review_seven_expanded_test_and_printf_operators_are_refused() {
    for line in [
        "set -- -v 'slot[$(git push)]'; test \"$@\"",
        "set -- -v 'slot[index]'; [ \"$@\" ]",
        "set -- -v 'slot[index]' fixture; printf \"$@\"",
        "test ! \"$op\" 'slot[index]'",
        "op=-v; test ! \"$op\" 'slot[index]'",
        "test \"$op\" fixture",
        "test $words",
        "[ -d $directory ]",
        "[ \"$a\" \"$b\" ]",
        "command test \"$@\"",
        "command printf \"$@\"",
        "printf \"$format\"",
        "printf \"$format\" fixture",
        // An assigned format is an unknown value too.
        "format='%s\\n'; printf \"$format\" fixture",
        "printf \"${args[@]}\"",
    ] {
        assert!(unreadable(line), "{line}");
    }
    for line in [
        "test \"$value\"",
        "[ -n \"$value\" ]",
        "[ \"$left\" = \"$right\" ]",
        "[ \"$left\" != \"$right\" -a -n \"$other\" ]",
        "[ ! -f \"$value\" ]",
        "[ $# -gt 0 ]",
        "test \"$count\" -ge 2",
        "printf '%s\\n' \"$@\"",
        "printf -- \"$@\"",
    ] {
        assert!(!unreadable(line), "{line}");
    }
}

#[test]
fn review_seven_false_refusals_accept_only_the_modeled_environment() {
    for line in [
        "GIT_SEQUENCE_EDITOR=true git rebase -i HEAD~2",
        "GIT_SEQUENCE_EDITOR=: git rebase -i HEAD~2",
        "env GIT_SEQUENCE_EDITOR=true git rebase -i HEAD~2",
        "export GIT_SEQUENCE_EDITOR=:; git rebase -i HEAD~2",
        "LANGUAGE=zh_TW git status",
        "LANGUAGE=zh_TW:zh git status",
        "export LANGUAGE=de; git status",
    ] {
        assert!(!unreadable(line), "{line}");
    }
    for line in [
        "GIT_SEQUENCE_EDITOR=vim git rebase -i HEAD~2",
        "GIT_SEQUENCE_EDITOR= git rebase -i HEAD~2",
        "GIT_SEQUENCE_EDITOR=\"$editor\" git rebase -i HEAD~2",
        "read GIT_SEQUENCE_EDITOR",
    ] {
        assert!(unreadable(line), "{line}");
    }
}
