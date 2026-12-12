use std::path::Path;

use super::{scan::scan_with_project_root, PermissionKind};

fn readable_but_should_ask(commands: &[&str]) -> Vec<String> {
    let cwd = Path::new(".");
    commands
        .iter()
        .filter(|command| {
            let asks = scan_with_project_root(command, cwd, cwd);
            !asks.iter().any(|ask| {
                ask.unreadable
                    && ask.kind == PermissionKind::Bash
                    && ask.patterns == ["*"]
                    && ask.always.is_empty()
            })
        })
        .map(|command| (*command).to_string())
        .collect()
}

fn assert_unreadable(commands: &[&str]) {
    let missing = readable_but_should_ask(commands);
    assert!(missing.is_empty(), "not marked unreadable: {missing:#?}");
}

#[test]
fn loop_exits_do_not_keep_later_writes() {
    assert_unreadable(&[
        "x=4; for i in 1; do x='b[$(git stash)]'; break; x=4; done; echo $((x))",
        "x=4; for i in 1 2; do echo $((x)); x='b[$(git stash)]'; continue; x=4; done",
        "x=4; for ((;;)); do x='b[$(git stash)]'; break; x=4; done; echo $((x))",
        "x=4; for i in 1; do for j in 1; do x='b[$(git stash)]'; break 2; done; x=4; done; echo $((x))",
        "x=4; while x='b[$(git stash)]' && false; do x=4; done; echo $((x))",
        "x=4; until x='b[$(git stash)]'; true; do x=4; done; echo $((x))",
        "f() { x=4; while true; do x='b[$(git stash)]'; break; x=4; done; echo $((x)); }; f",
    ]);
}

#[test]
fn if_branches_join_every_path() {
    assert_unreadable(&[
        "x=4; if true; then x='b[$(git stash)]'; else x=4; fi; echo $((x))",
        "x=4; if x='b[$(git stash)]'; false; then x=4; fi; echo $((x))",
        "x=4; if x='b[$(git stash)]'; false; then x=4; else echo $((x)); fi",
    ]);
}

#[test]
fn builtin_names_are_normalized() {
    assert_unreadable(&[
        "\\declare -n r='b[$(git stash)]'; echo $r",
        "command -p declare -n r='b[$(git stash)]'; echo $r",
        "time declare -n r='b[$(git stash)]'; echo $r",
        "d=declare; $d -n r='b[$(git stash)]'; echo $r",
        "x='b[$(git stash)]'; \\let x+1",
        "x='b[$(git stash)]'; time let x+1",
        "x='b[$(git stash)]'; command -p let x+1",
        "shopt -s expand_aliases\nalias d='declare -n'\nd r='b[$(git stash)]'; echo $r",
        // The grammar reads `coproc {` as a plain command with words.
        "coproc { declare -n r='b[$(git stash)]'; echo $r; }; wait",
    ]);
}

#[test]
fn dynamic_declaration_words_ask() {
    assert_unreadable(&[
        "v='b[$(git stash)]=1'; declare -- \"$v\"",
        "v='b[$(git stash)]=1'; declare x \"$v\"",
        "declare -i n; v='n=b[$(git stash)]'; export -- \"$v\"",
    ]);
}

#[test]
fn array_literals_are_arithmetic() {
    assert_unreadable(&[
        "x='b[$(git stash)]'; a=([x]=1)",
        "x='b[$(git stash)]'; declare -a a=([x]=1)",
        "x='b[$(git stash)]'; a+=([x]=1)",
        "declare -i a=('b[$(git stash)]')",
        "declare -ai a; a=('b[$(git stash)]')",
        "declare -i a; a+=('b[$(git stash)]')",
    ]);
}

#[test]
fn integer_attributes_follow_every_writer() {
    assert_unreadable(&[
        "f() { declare -gi n; }; f; n='b[$(git stash)]'",
        "f() { n='b[$(git stash)]'; }; declare -i n; f",
        "eval 'declare -i n'; n='b[$(git stash)]'",
        "declare -i n; read n <<< 'b[$(git stash)]'",
        "declare -i n; printf -v n '%s' 'b[$(git stash)]'",
        "declare -i n; mapfile -t n <<< 'b[$(git stash)]'",
        "declare -i n; a='b[$(git stash)]'; getopts a n -a",
        "x=4; printf -vx %s 'b[$(git stash)]'; echo $((x))",
    ]);
}

#[test]
fn subscripted_name_arguments_are_arithmetic() {
    assert_unreadable(&[
        "x='b[$(git stash)]'; unset 'a[x]'",
        "x='b[$(git stash)]'; unset a[x]",
        "x='b[$(git stash)]'; read 'a[x]' <<< 1",
        "x='b[$(git stash)]'; read a[x] <<< 1",
        "x='b[$(git stash)]'; printf -v 'a[x]' %s 1",
        "x='b[$(git stash)]'; [[ -v a[x] ]]",
        "x='b[$(git stash)]'; [[ -v 'a[x]' ]]",
        "x='b[$(git stash)]'; test -v 'a[x]'",
        "x='b[$(git stash)]'; [ -v 'a[x]' ]",
    ]);
}

#[test]
fn parameter_expansion_offsets_and_indirection() {
    assert_unreadable(&[
        "x='b[$(git stash)]'; echo ${a:x}",
        "x='b[$(git stash)]'; echo ${a:1:x}",
        "x='b[$(git stash)]'; echo ${a: x}",
        "x='b[$(git stash)]'; echo ${a[@]:x:1}",
        "x='b[$(git stash)]'; echo ${@:x}",
        "x='b[$(git stash)]'; echo ${!x}",
        // Not arithmetic, but the same class: prompt expansion of a value runs
        // the command substitution inside it.
        "x='$(git stash)'; echo ${x@P}",
    ]);
}

#[test]
fn inline_substitution_output_is_an_unknown_value() {
    assert_unreadable(&[
        "echo $(( $(echo 'b[$(git stash)]') ))",
        "echo $(( `echo 'b[$(git stash)]'` ))",
        "[[ $(echo 'b[$(git stash)]') -eq 0 ]]",
        "let \"$(echo 'b[$(git stash)]')\"",
        "a[$(echo 'b[$(git stash)]')]=1",
    ]);
}

#[test]
fn integer_sources_cannot_be_spoofed() {
    assert_unreadable(&[
        "unset RANDOM; RANDOM='b[$(git stash)]'; f() { echo $((RANDOM)); }; f",
        "printf %s 'b[$(git stash)]' > +%s; hash -p /bin/cat date; n=$(date +%s); echo $((n))",
    ]);
}

#[test]
fn hidden_writes_between_statements() {
    assert_unreadable(&[
        "set -o posix; x=4; x='b[$(git stash)]' :; echo $((x))",
        "set -o posix; x=4; x='b[$(git stash)]' export y; echo $((x))",
        "f() { x='b[$(git stash)]'; }; trap f DEBUG; x=4; echo $((x))",
    ]);
}

// code bash runs from a string, while the scanner does not mark the command

#[test]
fn time_and_coproc_wrap_compound_arithmetic() {
    assert_unreadable(&[
        "x='b[$(git stash)]'; time [[ x -eq 1 ]]",
        "x='b[$(git stash)]'; time -p [[ x -eq 1 ]]",
        "x='b[$(git stash)]'; time ((x))",
        "x='b[$(git stash)]'; time ! let x",
        "x='b[$(git stash)]'; time { let x; }",
        "x='b[$(git stash)]'; time for i in 1; do let x; done",
        "x='b[$(git stash)]'; time if let x; then :; fi",
        "x='b[$(git stash)]'; coproc let x",
        "x='b[$(git stash)]'; coproc [[ x -eq 1 ]]",
    ]);
}

#[test]
fn code_strings_are_checked_against_outer_values() {
    assert_unreadable(&[
        "x='b[$(git stash)]'; eval 'echo $((x))'",
        "x='b[$(git stash)]'; trap 'echo $((x))' EXIT",
        "x='b[$(git stash)]'; trap 'declare -n r=a[x]; echo $r' EXIT",
        "x='b[$(git stash)]'; mapfile -C 'echo $((x)) #' -c 1 a <<< z",
        "declare -i n; eval \"n='b[\\$(git stash)]'\"",
        "declare -i n; trap \"n='b[\\$(git stash)]'\" EXIT",
        "declare -i n; eval 'read n' <<< 'b[$(git stash)]'",
    ]);
}

#[test]
fn unfollowed_heads_make_later_assignments_arithmetic() {
    assert_unreadable(&[
        "d=declare; $d -i n; n='b[$(git stash)]'",
        "$(echo declare) -i n; n='b[$(git stash)]'",
        ". /dev/stdin <<< 'declare -i n'; n='b[$(git stash)]'",
        "source <(echo declare -i n); n='b[$(git stash)]'",
        "shopt -s expand_aliases\nalias d='declare -i'\nd n\nn='b[$(git stash)]'",
        "shopt -s expand_aliases\neval \"alias d='declare -i'\nd n\"\nn='b[$(git stash)]'",
        "shopt -s expand_aliases\nd=1; BASH_ALIASES[d]='declare -i'\nd n; n='b[$(git stash)]'; echo done",
        // A loop runs the assignment again after a later statement added -i.
        "v='declare -i n'; for i in 1 2; do n='b[$(git stash)]'; eval \"$v\"; done",
        "for i in 1 2; do n='b[$(git stash)]'; trap 'declare -i n' DEBUG; done",
        // Namerefs declared through an alias whose text is not `declare -n ...`.
        "shopt -s expand_aliases\nalias d=declare\nd -n r='a[$(git stash)]'\necho $r",
        "shopt -s expand_aliases\nalias d='builtin declare -n'\nd r='a[$(git stash)]'\necho $r",
        "shopt -s expand_aliases\nd=1; BASH_ALIASES[d]='declare -n'\nd r='a[$(git stash)]'; echo $r",
    ]);
}

#[test]
fn quoted_array_literals_are_compound_assignments() {
    assert_unreadable(&[
        "declare -a a='($(git stash))'; echo done",
        "declare -a a='([$(git stash)]=1)'; echo done",
        "x='b[$(git stash)]'; declare -a a='([x]=1)'; echo done",
        "a=(); x='b[$(git stash)]'; declare a='([x]=1)'; echo done",
        "x='b[$(git stash)]'; f() { local -a a='([x]=1)'; }; f",
    ]);
}

#[test]
fn associative_arrays_are_not_trusted_blindly() {
    assert_unreadable(&[
        // `declare -A` fails on a name that is already an indexed array.
        "m=(); declare -A m; x='b[$(git stash)]'; m[x]=1; echo done",
        "m[0]=1; declare -A m; x='b[$(git stash)]'; echo ${m[x]}",
        // A prefix assignment gives the function its own plain `m`.
        "declare -A m; f() { m[x]=1; }; x='b[$(git stash)]'; m=1 f",
        // Builtins that take a name expand command substitutions in its key.
        "declare -A m; declare 'm[$(git stash)]=1'; echo done",
        "declare -A m; [[ -v 'm[$(git stash)]' ]]; echo done",
        "declare -A m; test -v 'm[$(git stash)]'",
        "declare -A m; printf -v 'm[$(git stash)]' x",
        "declare -A m; read 'm[$(git stash)]' <<< x",
    ]);
}

#[test]
fn other_numeric_contexts() {
    assert_unreadable(&[
        // A redirection that stores a file descriptor in an array element.
        "x='b[$(git stash)]'; exec {a[x]}>/dev/null",
        "x='b[$(git stash)]'; : {a[x]}>/dev/null",
        // getopts reads OPTIND as a number.
        "OPTIND='b[$(git stash)]'; getopts a o; echo done",
        // Assigning to these shell variables evaluates the value as a number.
        "RANDOM='b[$(git stash)]'; echo done",
        "SRANDOM='b[$(git stash)]'; echo done",
        // The grammar reads `#` as a comment inside arithmetic; bash expands
        // the substitution after it before evaluating anything.
        "((1 # $(git stash)\n)); echo done",
        // Inside a function FUNCNAME is the function's name, whatever was assigned.
        "FUNCNAME=4; g='b[$(git stash)]'; g() { echo $((FUNCNAME)); }; g",
        // With `set -k`, a name=value argument is an assignment for that call.
        "x=4; f() { echo $((x)); }; set -k; f x='b[$(git stash)]'",
        // BASH_CMDS changes what `date` runs, like `hash -p`.
        "date=1; printf %s 'b[$(git stash)]' > +%s; BASH_CMDS[date]=/bin/cat; n=$(date +%s); echo $((n))",
        "date=1; printf %s 'b[$(git stash)]' > +%s; BASH_CMDS=([date]=/bin/cat); n=$(date +%s); echo $((n))",
    ]);
}

#[test]
fn writes_that_bash_skips_leave_the_environment_value() {
    // Bash keeps the value `x` had in the environment in each of these.
    assert_unreadable(&[
        "local x=4; echo $((x))",
        "export -f x=4; echo $((x))",
        "readonly -f x=4; echo $((x))",
        "\x0cx=4; echo $((x))",
        "\x0bx=4; echo $((x))",
        "\rx=4; echo $((x))",
    ]);
}

#[test]
fn expanded_operand_words_are_unknown_values() {
    assert_unreadable(&[
        "x=1; y=1; touch 'x[$(git stash)]+y'; let x*y",
        "x=1; y=1; touch 'x[$(git stash)]+y'; declare -i a=(x*y)",
        "x=1; y=1; touch 'x[$(git stash)]+y'; declare -ai a; a=(x*y)",
        "x=1; y=1; touch 'n=x[$(git stash)]+y'; \\declare -i n=x*y",
        "x=1; y=1; touch 'n=x[$(git stash)]+y'; command declare -i n=x*y",
        "pushd . >/dev/null; DIRSTACK[1]='b[$(git stash)]'; let ~1",
        "pushd . >/dev/null; DIRSTACK[1]='b[$(git stash)]'; [[ ~1 -eq 0 ]]; echo done",
        "pushd . >/dev/null; DIRSTACK[1]='b[$(git stash)]'; declare -i n=~1; echo done",
        "pushd . >/dev/null; DIRSTACK[1]='b[$(git stash)]'; declare -i n; n=~1; echo done",
        "pushd . >/dev/null; DIRSTACK[1]='b[$(git stash)]'; declare -i a=(~1); echo done",
    ]);
}
