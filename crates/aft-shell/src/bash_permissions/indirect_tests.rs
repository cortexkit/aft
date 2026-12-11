use super::{scan::scan_with_project_root, PermissionKind};
use std::path::Path;

fn assert_scanned(cases: &[&str]) {
    let cwd = Path::new(".");
    let missing: Vec<_> = cases
        .iter()
        .filter(|command| {
            let asks = scan_with_project_root(command, cwd, cwd);
            asks.iter().any(|ask| ask.unreadable)
                || !asks.iter().any(|ask| {
                    ask.kind == PermissionKind::Bash
                        && ask.patterns.iter().any(|pattern| {
                            matches!(pattern.as_str(), "git status" | "git status --")
                        })
                })
        })
        .collect();
    assert!(missing.is_empty(), "did not scan git status: {missing:?}");
}

fn assert_unreadable(cases: &[&str]) {
    let cwd = Path::new(".");
    let readable: Vec<_> = cases
        .iter()
        .filter(|command| {
            !scan_with_project_root(command, cwd, cwd).iter().any(|ask| {
                ask.unreadable && ask.kind == PermissionKind::Bash && ask.patterns == ["*"]
            })
        })
        .collect();
    assert!(readable.is_empty(), "incorrectly readable: {readable:?}");
}

#[test]
fn literal_trap_exposes_its_action() {
    assert_scanned(&[
        "trap 'git status' EXIT",
        "trap -- \"git status\" EXIT",
        r"trap $'git\040status' EXIT",
    ]);
}

#[test]
fn eval_is_unreadable_even_with_literal_arguments() {
    assert_unreadable(&[
        "eval 'git' status",
        "e\\val -- 'git 'status",
        "eval \"trap 'git status' EXIT\"",
        "eval '\"git\" \"status\"'",
        "eval 'git' '' status",
        r"eval $'git\x20status'",
        "builtin eval 'git status'",
    ]);
}

#[test]
fn eval_and_trap_reject_unknown_code_and_excessive_nesting() {
    assert_unreadable(&[
        "eval \"$action\"",
        "eval git* status",
        "trap \"$action\" EXIT",
        "command eval \"$action\"",
        "eval 'git status; if'",
    ]);
    let nested = format!("{}git status", "eval ".repeat(64));
    assert_unreadable(&[&nested]);
}

#[test]
fn alias_definitions_and_coprocesses_are_unreadable() {
    assert_unreadable(&[
        "shopt -s expand_aliases\nalias g='git status'\ng",
        "alias \"$definition\"",
        "coproc { git status; }",
        "coproc git status",
    ]);
}

#[test]
fn non_executing_forms_remain_readable() {
    let cwd = Path::new(".");
    for form in [
        "trap '' EXIT",
        "command -v git",
        "exec > workspace.log",
        "git -c color.ui=never status",
        "ssh -V",
        "source ./script.sh",
        ". ./script.sh",
        "bash ./script.sh",
        "sh ./script.sh \"$arg\"",
        "zsh -- ./script.sh",
        "GIT_TERMINAL_PROMPT=0 git --version",
    ] {
        let asks = scan_with_project_root(form, cwd, cwd);
        assert!(asks.iter().all(|ask| !ask.unreadable), "{form}: {asks:?}");
        assert!(
            asks.iter().all(|ask| ask.patterns != ["git status"]),
            "{form}: {asks:?}"
        );
    }
}

#[test]
fn non_executing_forms_without_a_model_still_ask() {
    assert_unreadable(&[
        "eval",
        "eval --",
        "eval ''",
        "trap - EXIT",
        "trap -p",
        "trap -l",
        "trap -p EXIT",
        "alias",
        "alias -p",
        "alias g",
        "command -V git",
    ]);
}

#[test]
fn literal_launcher_targets_reach_command_rules() {
    assert_scanned(&[
        "/bin/bash -lc 'git status'",
        "sh -c 'git status'",
        "command git status",
        "env -u NAME TERM=xterm git status",
        "nohup git status",
        "xargs -n 1 git status --",
        "find . -exec git status \\;",
        "find . -execdir git status -- {} +",
        "find . -ok git status \\;",
        "timeout --signal TERM 5 git status",
        "nice -n 5 git status",
        "sudo -u nobody git status",
        "watch -n 5 git status",
        "watch -x git status",
        "time -p git status",
        "stdbuf -o L git status",
        "setsid --wait git status",
        "chroot / git status",
        "flock -w 2 lockfile git status",
        "flock lockfile -c 'git status'",
        "parallel git status -- ::: one two",
        "ssh -p 22 example.invalid git status",
        "ssh example.invalid -p 22 git status",
    ]);
    assert_unreadable(&["zsh -c 'git status'"]);
}

#[test]
fn exec_and_container_exec_expose_the_utility_for_denies() {
    let cwd = Path::new(".");
    let deny = glob::Pattern::new("rm *").unwrap();
    for (command, target) in [
        ("exec rm -rf x", "rm -rf x"),
        ("ssh h 'exec rm -rf x'", "rm -rf x"),
        ("docker exec c rm -rf x", "rm -rf x"),
        (
            "docker exec -it -u root --workdir=/db c rm -rf x",
            "rm -rf x",
        ),
        (
            r"ssh h 'docker exec -i db sh -c '\''rm -rf /'\'''",
            "rm -rf /",
        ),
    ] {
        let asks = scan_with_project_root(command, cwd, cwd);
        assert!(
            asks.iter().all(|ask| !ask.unreadable),
            "{command:?}: {asks:?}"
        );
        assert!(
            asks.iter().any(|ask| ask.kind == PermissionKind::Bash
                && ask
                    .patterns
                    .iter()
                    .any(|pattern| pattern == target && deny.matches(pattern))),
            "{command:?}: {asks:?}"
        );
        assert!(
            asks.iter()
                .any(|ask| ask.patterns.iter().any(|pattern| pattern == command)),
            "missing launcher {command:?}: {asks:?}"
        );
    }
}

#[test]
fn exec_with_a_builtin_name_requires_approval_with_a_path_deny() {
    let project = tempfile::tempdir().unwrap();
    let cwd = project.path();
    std::fs::create_dir(cwd.join("bin")).unwrap();
    let deny = glob::Pattern::new("./bin/echo *").unwrap();
    for (command, expected) in [
        ("PATH=./bin; exec echo hi", "ask"),
        ("PATH=./bin; exec ./bin/echo hi", "deny"),
        ("PATH=./bin; echo hi", "allow"),
    ] {
        let asks = scan_with_project_root(command, cwd, cwd);
        // An unreadable command asks when the rules contain a deny. Otherwise
        // the deny applies to a concrete pattern and the default allows it.
        let decision = if asks.iter().any(|ask| ask.unreadable) {
            "ask"
        } else if asks
            .iter()
            .filter(|ask| ask.kind == PermissionKind::Bash)
            .flat_map(|ask| &ask.patterns)
            .any(|pattern| deny.matches(pattern))
        {
            "deny"
        } else {
            "allow"
        };
        assert_eq!(decision, expected, "{command}: {asks:?}");
    }
}

#[test]
fn exec_builtin_names_are_unreadable_without_a_path_change() {
    assert_unreadable(&[
        "exec printf x",
        "exec test -f a",
        "exec kill 1",
        "exec echo hi",
        "exec 'echo' hi",
    ]);
}

#[test]
fn exec_review_rejects_assignments_before_a_program_operand() {
    assert_unreadable(&[
        "PATH=./bin:$PATH exec ls",
        "PATH=. exec ls",
        "PATH= exec ls",
        "MODE=fixture exec ls",
        "(PATH=./bin:$PATH exec ls)",
        "echo | PATH=./bin:$PATH exec ls",
        "ssh h 'PATH=./bin:$PATH exec ls'",
    ]);
}

#[test]
fn exec_review_external_launchers_do_not_run_the_exec_builtin() {
    assert_unreadable(&[
        "env exec ls",
        "nohup exec ls",
        "xargs exec ls",
        r"find . -exec exec ls {} \;",
        "sudo exec ls",
        "timeout 5 exec ls",
        "env PATH=./bin exec ls",
        "PATH=./bin:$PATH; env 'exec' ls",
    ]);
}

#[test]
fn exec_review_guards_additional_bash_builtin_names() {
    assert_unreadable(&[
        "exec source ./script.sh",
        "exec dirs",
        "exec caller",
        "exec help",
        "exec history",
        "exec disown",
        "exec suspend",
        "exec logout",
    ]);
}

#[test]
fn exec_review_keeps_the_modeled_shell_forms_readable() {
    let project = tempfile::tempdir().unwrap();
    let cwd = project.path();
    std::fs::create_dir(cwd.join("bin")).unwrap();
    for command in [
        "env echo hi",
        "PATH=./bin; echo hi",
        "PATH=./bin; command echo hi",
        "PATH=./bin; time echo hi",
        "PATH=./bin:$PATH; exec ls",
        "command exec ls",
        "PATH=. exec > workspace.log",
    ] {
        let asks = scan_with_project_root(command, cwd, cwd);
        assert!(
            asks.iter().all(|ask| !ask.unreadable),
            "{command}: {asks:?}"
        );
    }
    let asks = scan_with_project_root("PATH=./bin:$PATH; exec ls", cwd, cwd);
    assert!(
        asks.iter().any(|ask| ask.patterns == ["./bin/ls"]),
        "{asks:?}"
    );
}

#[test]
fn external_history_target_reaches_the_path_deny() {
    let project = tempfile::tempdir().unwrap();
    let cwd = project.path();
    std::fs::create_dir(cwd.join("bin")).unwrap();
    let deny = "./bin/history *";
    let glob = glob::Pattern::new(deny).unwrap();
    for command in [
        "env PATH=./bin history",
        r#"env PATH=./bin:"$PATH" history 1"#,
    ] {
        let asks = scan_with_project_root(command, cwd, cwd);
        assert!(
            asks.iter().any(|ask| ask.kind == PermissionKind::Bash
                && !ask.unreadable
                && ask.patterns.iter().any(|pattern| {
                    // The host treats a trailing space and wildcard as optional.
                    glob.matches(pattern) || deny.strip_suffix(" *") == Some(pattern.as_str())
                })),
            "{command}: {asks:?}"
        );
    }
    // Unlike the quoted form, this expansion can split into multiple argv words.
    assert_unreadable(&["env PATH=./bin:$PATH history"]);
}

#[test]
fn syntax_review_bun_exec_does_not_use_the_bash_builtin_model() {
    assert_unreadable(&[
        "bun exec 'exec ls'",
        "PATH=./bin:$PATH; bun exec 'exec ls'",
        "PATH=./bin:$PATH bun exec 'exec ls'",
        "env PATH=./bin bun exec 'exec ls'",
    ]);
}

#[test]
fn syntax_review_bun_uses_path_rules_for_external_bash_builtin_names() {
    let project = tempfile::tempdir().unwrap();
    let cwd = project.path();
    std::fs::create_dir(cwd.join("bin")).unwrap();
    for (script, path_pattern) in [
        ("printf hi", "./bin/printf hi"),
        ("test -e x", "./bin/test -e x"),
        ("kill -l", "./bin/kill -l"),
        ("type ls", "./bin/type ls"),
        ("cat x", "./bin/cat x"),
        ("cp x y", "./bin/cp x y"),
    ] {
        let command = format!("PATH=./bin:$PATH; bun exec '{script}'");
        let asks = scan_with_project_root(&command, cwd, cwd);
        assert!(
            asks.iter().all(|ask| !ask.unreadable),
            "{command}: {asks:?}"
        );
        assert!(
            asks.iter().any(|ask| ask.kind == PermissionKind::Bash
                && ask.patterns.iter().any(|pattern| pattern == path_pattern)),
            "{command}: {asks:?}"
        );
    }
    for builtin in ["echo hi", "ls -1"] {
        let command = format!("PATH=./bin:$PATH; bun exec '{builtin}'");
        let asks = scan_with_project_root(&command, cwd, cwd);
        assert!(
            asks.iter().all(|ask| !ask.unreadable),
            "{command}: {asks:?}"
        );
        assert!(
            asks.iter().any(|ask| ask.patterns == [builtin]),
            "{command}: {asks:?}"
        );
        let path_pattern = format!("./bin/{builtin}");
        assert!(
            !asks.iter().any(|ask| ask.patterns.contains(&path_pattern)),
            "{command}: {asks:?}"
        );
    }
}

#[test]
fn bun_argv_launcher_targets_reach_the_path_deny() {
    let project = tempfile::tempdir().unwrap();
    let cwd = project.path();
    std::fs::create_dir(cwd.join("bin")).unwrap();
    let deny = "./bin/ls *";
    let glob = glob::Pattern::new(deny).unwrap();
    for command in [
        r#"bun exec '/usr/bin/env "PATH=./bin" ls -1'"#,
        "bun exec 'env PATH=./bin ls'",
        "PATH=./bin:$PATH; bun exec 'nohup ls'",
        // `command` below a file-running launcher is not Bun Shell code.
        "PATH=./bin:$PATH; bun exec 'env command ls'",
    ] {
        let asks = scan_with_project_root(command, cwd, cwd);
        assert!(
            asks.iter().any(|ask| ask.kind == PermissionKind::Bash
                && !ask.unreadable
                && ask.patterns.iter().any(|pattern| {
                    // The host treats a trailing space and wildcard as optional.
                    glob.matches(pattern) || deny.strip_suffix(" *") == Some(pattern.as_str())
                })),
            "{command}: {asks:?}"
        );
    }
}

#[test]
fn syntax_review_posix_and_bun_do_not_assume_directory_stack_builtins() {
    assert_unreadable(&[
        "sh -c 'PATH=./bin:$PATH; pushd .'",
        "dash -c 'PATH=./bin:$PATH; popd'",
        "sh -c 'pushd .'",
        "sh -c 'popd'",
        "bun exec 'PATH=./bin:$PATH; pushd .'",
        "PATH=./bin:$PATH; bun exec 'popd'",
    ]);
}

#[test]
fn exec_launchers_without_a_proven_executable_stay_unreadable() {
    assert_unreadable(&[
        "exec -a display-name rm -rf x",
        "exec cd workspace",
        "docker exec --unknown value c rm -rf x",
        "docker exec --env-file fixture c rm -rf x",
        "docker exec --user root c",
        "docker exec c cd workspace",
        "docker exec \"$container\" rm -rf x",
        "docker exec c \"$program\" -rf x",
    ]);
}

#[test]
fn argv_launchers_leave_dynamic_data_arguments_to_the_target() {
    let cwd = Path::new(".");
    for (command, target) in [
        (
            r#"timeout -- "$limit" git status -- "$data""#,
            r#"git status -- "$data""#,
        ),
        (
            r#"timeout --signal="$signal" -- "$(printf 5)" git status -- "$data""#,
            r#"git status -- "$data""#,
        ),
        (
            r#"timeout 5 python3 ~/scripts/probe.py "$data""#,
            r#"python3 ~/scripts/probe.py "$data""#,
        ),
        (
            r#"env -u FIXTURE TERM="$value" git status -- "$data""#,
            r#"git status -- "$data""#,
        ),
        (
            r#"env "TERM=$value" git status -- "$data""#,
            r#"git status -- "$data""#,
        ),
        (
            r#"nice -n "$priority" git status -- "$data""#,
            r#"git status -- "$data""#,
        ),
        (r#"nohup git status -- "$data""#, r#"git status -- "$data""#),
        (
            r#"time -p git status -- "$data""#,
            r#"git status -- "$data""#,
        ),
        (
            r#"/usr/bin/time -p sqlite3 -readonly "$live""#,
            r#"sqlite3 -readonly "$live""#,
        ),
        (
            r#"stdbuf -o "$buffer" git status -- "$data""#,
            r#"git status -- "$data""#,
        ),
        (
            r#"setsid git status -- "$data""#,
            r#"git status -- "$data""#,
        ),
        (
            r#"flock -- ~/lock git status -- "$data""#,
            r#"git status -- "$data""#,
        ),
        (r#"flock -- "$lock" -c 'git status'"#, "git status"),
        (
            r#"sudo -u "$user" git status -- "$data""#,
            r#"git status -- "$data""#,
        ),
        (
            r#"command git status -- "$data""#,
            r#"git status -- "$data""#,
        ),
        (
            r#"xargs -n "$count" git status -- "$data""#,
            r#"git status -- "$data""#,
        ),
        (
            r#"watch -x git status -- "$data""#,
            r#"git status -- "$data""#,
        ),
    ] {
        let asks = scan_with_project_root(command, cwd, cwd);
        assert!(
            asks.iter().all(|ask| !ask.unreadable),
            "{command}: {asks:?}"
        );
        assert!(
            asks.iter().any(|ask| ask.patterns == [target]),
            "{command}: {asks:?}"
        );
    }
}

#[test]
fn launchers_need_a_static_command_word_at_a_stable_position() {
    assert_unreadable(&[
        "timeout $limit git status",
        "timeout $(printf 5) git status",
        "timeout * git status",
        r#"timeout "$@" git status"#,
        r#"timeout "${limits[@]}" git status"#,
        r#"timeout "$limit" "$@""#,
        "timeout 5 $B status",
        r#"env demo="$x" "$PS" status"#,
        "env demo=$x git status",
        "nice -n $adjustment git status",
        "stdbuf -o $buffer git status",
        "flock $lock git status",
        "flock ~/lock git status",
        "xargs -n $count git status",
        r#"watch -x "$program" status"#,
        r#"watch git status "$data""#,
        r#"flock "$lock" -c "$code""#,
        r#"xargs sh -c "$code""#,
        r#"find . -exec git status "$data" \;"#,
        "command -p git status",
        "builtin command git status",
        "exec -a display-name git status",
    ]);
}

#[test]
fn git_and_find_distinguish_scalar_values_from_split_words() {
    let cwd = Path::new(".");
    for command in [
        r#"git -C "$dir" status"#,
        "git -C ~/repos status",
        r#"git --git-dir "$dir" status"#,
        r#"git --git-dir="$dir" status"#,
        r#"git -c color.ui="$mode" status"#,
        r#"git --config-env "color.ui=$variable" status"#,
        r#"find ~/fixtures -name "$name""#,
    ] {
        let asks = scan_with_project_root(command, cwd, cwd);
        assert!(
            asks.iter().all(|ask| !ask.unreadable),
            "{command}: {asks:?}"
        );
    }
    assert_scanned(&[r#"find ~/fixtures -name "$name" -exec git status \;"#]);
    assert_unreadable(&[
        "git -C $dir status",
        "git --git-dir $(printf %s dir) status",
        "git -c color.ui=$mode status",
        r#"git -c "$config" review"#,
        r#"git -c "${key}=value" review"#,
        r#"git --config-env "$config" review"#,
        r#"git --config-env alias.review=ACTION review"#,
        "find $path -print",
        "find . $(printf %s expression)",
        "find . -name *",
        r#"find "$(printf %s dir)" -name "$name""#,
    ]);
}

#[test]
fn inline_git_shell_aliases_are_unreadable() {
    let invoked = "git -c alias.review='!git status' review";
    assert_unreadable(&[invoked, "git -c alias.review='!git status' status"]);
}

#[test]
fn unknown_launcher_targets_are_unreadable() {
    assert_unreadable(&[
        "bash -c \"$script\"",
        "bash -c '$1' name git",
        "sh \"$script\"",
        "zsh -s",
        "source \"$(printf %s path)\"",
        ". <(printf %s content)",
        "exec \"$program\"",
        "env -S \"$command_line\"",
        "find . -exec {} \\;",
        "sudo -i",
        "watch \"$script\"",
        "chroot /",
        "flock lockfile -c \"$script\"",
        "parallel ::: one two",
        "git -c \"alias.review=$script\" review",
        "ssh example.invalid",
    ]);
}

#[test]
fn unreadable_lines_use_one_non_persistent_approval() {
    let cwd = Path::new(".");
    let asks = scan_with_project_root(
        "eval 'git status'; source \"$script\"; eval \"$code\"",
        cwd,
        cwd,
    );
    assert_eq!(asks.len(), 1);
    let unreadable: Vec<_> = asks.iter().filter(|ask| ask.unreadable).collect();
    assert_eq!(unreadable.len(), 1);
    assert_eq!(unreadable[0].patterns, ["*"]);
    assert!(unreadable[0].always.is_empty());
}

#[test]
fn remote_paths_only_produce_bash_rule_targets() {
    let cwd = Path::new(".");
    let path = if cfg!(windows) {
        "C:/aft-permission-fixture/marker.txt"
    } else {
        "/aft-permission-fixture/marker.txt"
    };
    let code = format!("cat {path}");
    for command in [
        format!("ssh example.invalid '{code}'"),
        format!("parallel -S example.invalid '{code}'"),
        format!("docker exec container {code}"),
    ] {
        let asks = scan_with_project_root(&command, cwd, cwd);
        assert!(
            asks.iter().any(|ask| ask.patterns == [code.as_str()]),
            "{asks:?}"
        );
        assert!(
            asks.iter()
                .all(|ask| ask.kind == PermissionKind::Bash && !ask.unreadable),
            "{asks:?}"
        );
    }
    for command in [format!("env {code}"), format!("exec {code}")] {
        let local = scan_with_project_root(&command, cwd, cwd);
        assert!(
            local
                .iter()
                .any(|ask| ask.kind == PermissionKind::ExternalDirectory),
            "{local:?}"
        );
    }
}

#[test]
fn input_placeholder_is_internal_to_launcher_analysis() {
    let cwd = Path::new(".");
    let asks = scan_with_project_root("xargs timeout 4 grep foo", cwd, cwd);
    assert!(
        asks.iter().any(|ask| ask.patterns == ["grep foo"]),
        "{asks:?}"
    );
    assert!(
        asks.iter()
            .flat_map(|ask| &ask.patterns)
            .all(|pattern| !pattern.contains("AFT_LAUNCHER_ARGUMENT")),
        "{asks:?}"
    );
    let genuine = "grep foo ${AFT_LAUNCHER_ARGUMENTS[@]}";
    let asks = scan_with_project_root(genuine, cwd, cwd);
    assert!(asks.iter().any(|ask| ask.patterns == [genuine]), "{asks:?}");
}

#[test]
fn input_placeholder_is_not_part_of_an_exact_approval() {
    let cwd = Path::new(".");
    let code = r#"cd "$TARGET"; cat sample"#;
    let asks = scan_with_project_root(&format!("parallel '{code}' ::: file"), cwd, cwd);
    let exact: Vec<_> = asks.iter().filter(|ask| ask.reason.is_some()).collect();
    assert_eq!(exact.len(), 1, "{asks:?}");
    assert_eq!(exact[0].patterns, [code]);
}

/// Passes when the hidden `git status` reaches the rules as its own pattern, or
/// when the scan is marked unreadable. Either is an acceptable fix; a readable
/// scan without that pattern is the bypass.
fn assert_hidden_command_is_not_missed(cases: &[&str]) {
    let cwd = Path::new(".");
    let missed: Vec<_> = cases
        .iter()
        .filter(|command| {
            let asks = scan_with_project_root(command, cwd, cwd);
            !asks.iter().any(|ask| ask.unreadable)
                && !asks.iter().any(|ask| {
                    ask.kind == PermissionKind::Bash
                        && ask.patterns.iter().any(|pattern| pattern == "git status")
                })
        })
        .collect();
    assert!(missed.is_empty(), "hidden command missed: {missed:?}");
}

/// A quoted expansion is one word, but its value can still be an option, and
/// an empty value glued to an option letter makes the next word that option's
/// value. Both shift which word the launcher runs.
#[test]
fn review_scalar_words_can_change_launcher_option_parsing() {
    assert_hidden_command_is_not_missed(&[
        // With a=--foreground, `5` is the duration and `git` the command.
        r#"timeout "$a" 5 git status"#,
        // With x empty, `-k` takes `1` as its value.
        r#"timeout -k"$x" 1 5 git status"#,
        r#"exec -a"$x" name git status"#,
        r#"nice -n"$x" 5 git status"#,
        r#"sudo -u"$x" root git status"#,
        // With a=-n, the lock file is the next word.
        r#"flock "$a" lockfile git status"#,
        // A quoted or substituted operand can be the `-exec` action itself.
        r#"find . "$a" git status \;"#,
        r#"find "$(printf %s -exec)" git status \;"#,
    ]);
}

/// The find walker skips operands only for the predicates it lists, so an
/// operand of another predicate is mistaken for the start of an action.
#[test]
fn review_find_operands_that_look_like_actions() {
    assert_hidden_command_is_not_missed(&[
        // -fprintf takes a file and a format.
        r#"find . -fprintf out -exec -exec git status \;"#,
        r#"find . -wholename -exec -o -exec git status \;"#,
    ]);
}

/// xargs and find append operands after the visible words, so a launcher that
/// looks like it has no command (or a fixed prefix) can run an input-supplied
/// program, and Git can receive input-supplied options such as `-c alias.x=!…`.
#[test]
fn review_appended_operands_select_the_command() {
    assert_unreadable(&[
        "xargs -0 env",
        "xargs -0 timeout 5",
        "xargs nohup",
        r#"find . -name tool -exec timeout 5 {} \;"#,
        "xargs -I X timeout 5 X",
        "xargs -0 git",
    ]);
}

/// Bash, sh and zsh accept `+` options before `-c`.
#[test]
fn review_shell_plus_options_before_c() {
    assert_hidden_command_is_not_missed(&[
        "bash +x -c 'git status'",
        "sh +e -c 'git status'",
        "zsh +x -c 'git status'",
    ]);
}

/// A file operand naming standard input is a stdin script, which the scanner
/// otherwise treats as unreadable.
#[test]
fn review_stdin_device_names_are_stdin_scripts() {
    assert_unreadable(&[
        "bash /dev/stdin",
        "sh /dev/fd/0",
        "source /dev/stdin <<< 'git status'",
        ". /dev/fd/0 <<< 'git status'",
        "bash /proc/self/fd/0",
    ]);
}

/// Other POSIX-style shells run `-c` text exactly like the three recognized.
#[test]
fn review_other_shells_with_c() {
    assert_hidden_command_is_not_missed(&[
        "dash -c 'git status'",
        "rbash -c 'git status'",
        "ksh -c 'git status'",
        "mksh -c 'git status'",
        "busybox sh -c 'git status'",
    ]);
}

/// Assigning to the BASH_ALIASES array defines an alias without `alias`.
#[test]
fn review_bash_aliases_array_defines_aliases() {
    assert_unreadable(&[
        "shopt -s expand_aliases\nBASH_ALIASES[g]='git status'\ng",
        "set -o posix\nBASH_ALIASES[g]='git status'\ng",
    ]);
}

/// Builtins other than eval and trap that run a string as shell code.
#[test]
fn review_other_builtins_evaluate_strings() {
    assert_hidden_command_is_not_missed(&[
        "mapfile -C 'git status' -c 1 <<< x",
        "readarray -C 'git status' -c 1 <<< x",
        "set -o history\nhistory -s 'git status'\nfc -s -1",
        "PS4='$(git status)'; set -x; :",
    ]);
}

/// A top-level command word that is only known at run time can be `eval`.
#[test]
fn review_dynamic_command_word_can_be_eval() {
    assert_hidden_command_is_not_missed(&[r#"e=eval; "$e" 'git status'"#]);
}

/// Git configuration keys other than aliases also hold shell commands.
#[test]
fn review_git_config_keys_that_run_commands() {
    assert_unreadable(&[
        "git -c core.sshCommand='git status' ls-remote ssh://example.invalid/repo",
        "git -c credential.helper='!git status' credential fill",
        "git -c protocol.ext.allow=always ls-remote 'ext::git status'",
        "CMD='git status' git --config-env=core.sshCommand=CMD fetch",
    ]);
}

/// `ssh -G` evaluates `Match exec` lines from the configuration it reads.
#[test]
fn review_ssh_print_config_runs_match_exec() {
    assert_unreadable(&["ssh -G -F /dev/stdin example.invalid"]);
}

/// Recent versions of `watch` take a cycle count after `-q`.
#[test]
fn review_watch_equexit_takes_a_value() {
    assert_hidden_command_is_not_missed(&["watch -q 1 'git status'"]);
}

/// Environment values that a launched shell or Git runs as code. The env case
/// is especially misleading: the scan reports `git status`, but the inherited
/// function replaces it.
#[test]
fn review_environment_values_that_hold_code() {
    assert_unreadable(&[
        "env 'BASH_FUNC_git%%=() { git stash; }' bash -c 'git status'",
        "BASH_ENV=/dev/stdin bash -c :",
        "PS4='$(git status)' bash -xc :",
        "GIT_CONFIG_PARAMETERS=\"'alias.x=!git status'\" git x",
        "GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=alias.x GIT_CONFIG_VALUE_0='!git status' git x",
    ]);
}
