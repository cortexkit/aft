//! Source text the grammar drops, Windows `.exe` program names, and commands
//! that Windows runs under PowerShell or cmd.

use super::{
    executable_case::ExecutableNames,
    indirect::ShellSyntax,
    scan::{scan_in_launch_shell, scan_with_syntax_and_names, windows_launch_syntax},
    PermissionAsk, PermissionKind,
};
use crate::windows_shell::WindowsShell;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

const CWD: &str = "/workspace/project";

fn asks_with(line: &str, names: ExecutableNames, bounded: bool) -> Vec<PermissionAsk> {
    let cwd = Path::new(CWD);
    let launch: HashSet<String> = ["PATH", "HOME"].into_iter().map(str::to_owned).collect();
    scan_with_syntax_and_names(
        line,
        cwd,
        cwd,
        None,
        ShellSyntax::Bash,
        names,
        bounded.then_some(&launch),
    )
}

/// Unreadable both with no known launch environment and with one whose
/// variable names are known.
fn unreadable_with(line: &str, names: ExecutableNames) -> bool {
    [false, true].into_iter().all(|bounded| {
        asks_with(line, names, bounded)
            .iter()
            .any(|ask| ask.unreadable)
    })
}

fn unreadable(line: &str) -> bool {
    unreadable_with(line, ExecutableNames::EXACT)
}

/// A readable line that has a bash resource spelled exactly `pattern`.
fn names_resource(line: &str, names: ExecutableNames, pattern: &str) -> bool {
    let asks = asks_with(line, names, false);
    !asks.iter().any(|ask| ask.unreadable)
        && asks.iter().any(|ask| {
            ask.kind == PermissionKind::Bash && ask.patterns.iter().any(|p| p == pattern)
        })
}

#[test]
fn review_ten_dropped_dash_word_is_unreadable() {
    for line in [
        "- x=1; ls",
        "PATH=.:$PATH; - x=1; ls",
        "true; - x=1 && git status",
        "- x=1 | cat",
        "if - x=1; then ls; fi",
        "( - x=1 ); ls",
        "x=1 - y=2; ls",
        "- x=1 ls",
        "- x=; ls",
        "- PATH=/tmp; ls",
        "ls; - x=1",
        "export - x=1; ls",
    ] {
        assert!(unreadable(line), "{line}");
    }
}

#[test]
fn review_ten_dropped_escaped_space_is_unreadable() {
    for line in [
        "\\ ls",
        "\\ x=1; ls",
        "x=1 \\ y=2; ls",
        "\\ x=1 | cat",
        "echo a \\ x=1; ls",
    ] {
        assert!(unreadable(line), "{line}");
    }
}

/// A launcher hands its command words to a nested scan, which must refuse
/// the same dropped word.
#[test]
fn review_ten_launcher_before_dash_word_is_unreadable() {
    for line in [
        "nohup - x=git push",
        "nohup - x=git",
        "nohup -- - x=git push",
        "timeout 5 - x=git push",
        "nice - x=git push",
        "stdbuf -o0 - x=git push",
        "setsid - x=git push",
        "sudo - x=git push",
        "xargs - x=git push",
        "watch -x - x=git push",
        "time - x=git push",
        "PATH=.:$PATH; nohup - x=git push",
    ] {
        assert!(unreadable(line), "{line}");
    }
}

/// The grammar also drops a lone `-` before a redirect. As a launcher's
/// command or as the program itself it names a program `-` the scan never
/// sees.
#[test]
fn review_ten_dash_program_before_a_redirect_is_unreadable() {
    for line in [
        "PATH=.:$PATH; nohup - <<EOF\nx\nEOF",
        "nohup - <<EOF\nx\nEOF",
        "true; - <<EOF\nx\nEOF",
        "- <<EOF\nx\nEOF",
        "nohup - < /dev/null",
        "ls; - x=1 <<EOF\nx\nEOF",
    ] {
        assert!(unreadable(line), "{line:?}");
    }
}

/// A lone `-` argument before a redirect is reparsed as a word, so the
/// common inline script stays readable and the models see the `-`.
#[test]
fn review_ten_dash_argument_before_a_redirect_stays_readable() {
    for line in [
        "python3 - <<'PY'\nprint(1)\nPY",
        "git log -1 && python3 - <<'PY'\nprint(1)\nPY",
        "python3 - <<E\nE_PATH = open('$B/x.json')\nE",
        "python3 - < script.py",
        "cat - <<EOF\nx\nEOF",
    ] {
        for bounded in [false, true] {
            let asks = asks_with(line, ExecutableNames::EXACT, bounded);
            assert!(
                !asks.is_empty() && !asks.iter().any(|ask| ask.unreadable),
                "{line:?}: {:?}",
                patterns(&asks)
            );
        }
    }
    let line = "python3 - <<'PY'\nprint(1)\nPY";
    let tree = super::scan::parse_tree(line).unwrap();
    let command = super::heredoc::preorder(tree.root_node())
        .into_iter()
        .find(|node| node.kind() == "command")
        .unwrap();
    let mut cursor = command.walk();
    let arguments: Vec<&str> = command
        .children_by_field_name("argument", &mut cursor)
        .map(|node| &line[node.byte_range()])
        .collect();
    assert_eq!(arguments, ["-"]);
    // `--` is the program here, and the permission pattern names it.
    let asks = asks_with("-- - <<EOF\nx\nEOF", ExecutableNames::EXACT, false);
    assert!(
        asks.iter().any(|ask| ask.unreadable)
            || asks
                .iter()
                .any(|ask| ask.patterns.iter().any(|p| p.starts_with("-- -"))),
        "{:?}",
        patterns(&asks)
    );
    // Without blanks on both sides the `-` is not repaired.
    assert!(
        unreadable("python3 -<<'PY'\nprint(1)\nPY") || {
            let tree = super::heredoc::parse_unchecked("python3 -<<'PY'\nprint(1)\nPY").unwrap();
            super::parse_coverage::every_byte_parsed("python3 -<<'PY'\nprint(1)\nPY", &tree)
        }
    );
}

/// The `time` keyword takes only the exact word `-p`; any other word that
/// starts with `-` is the program it runs.
#[test]
fn review_ten_time_keyword_takes_only_the_exact_p_option() {
    let line = "time -pp x=git";
    let asks = asks_with(line, ExecutableNames::EXACT, false);
    assert!(
        !asks.iter().any(|ask| ask.unreadable),
        "{line}: {:?}",
        patterns(&asks)
    );
    assert!(
        asks.iter()
            .any(|ask| ask.patterns.iter().any(|p| p == "-pp x=git")),
        "{line}: {:?}",
        patterns(&asks)
    );
    assert!(
        !asks
            .iter()
            .any(|ask| ask.patterns.iter().any(|p| p.contains("'x=git'"))),
        "{line}: {:?}",
        patterns(&asks)
    );
    assert!(names_resource(
        "time -p git status",
        ExecutableNames::EXACT,
        "git status"
    ));
    assert!(names_resource(
        "time -p -- git status",
        ExecutableNames::EXACT,
        "git status"
    ));
}

fn patterns(asks: &[PermissionAsk]) -> Vec<&[String]> {
    asks.iter().map(|ask| ask.patterns.as_slice()).collect()
}

/// Lines in which every byte is part of a word, an operator, a comment, or
/// the blanks and line continuations between them stay readable.
#[test]
fn review_ten_fully_parsed_lines_stay_readable() {
    for line in [
        "ls -- x=1",
        "echo - x=1",
        "TERM=xterm ls",
        "ls \\\n  -la",
        "ls # trailing comment",
        "# leading comment\nls",
        "echo \"a $HOME b\"",
        "echo a\\ b",
        "cat <<EOF\nhello $HOME\nEOF",
        "cat <<'EOF'\n- x=1\nEOF",
        "\tls\t",
    ] {
        for bounded in [false, true] {
            let asks = asks_with(line, ExecutableNames::EXACT, bounded);
            assert!(
                !asks.is_empty() && !asks.iter().any(|ask| ask.unreadable),
                "{line:?}: {:?}",
                patterns(&asks)
            );
        }
    }
}

/// Bytes of `line` outside every leaf of the grammar's own parse, other than
/// blanks and line continuations. `None` when the grammar reports an error.
fn dropped_bytes(line: &str) -> Option<String> {
    let tree = super::heredoc::parse_unchecked(line)?;
    let mut covered = vec![false; line.len()];
    for node in super::heredoc::preorder(tree.root_node()) {
        if node.child_count() == 0 {
            covered[node.start_byte()..node.end_byte()].fill(true);
        }
    }
    let bytes = line.as_bytes();
    let mut dropped = String::new();
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] == b'\\' && bytes.get(at + 1) == Some(&b'\n') && !covered[at] {
            at += 2;
            continue;
        }
        if !covered[at] && !matches!(bytes[at], b' ' | b'\t' | b'\n') {
            dropped.push(bytes[at] as char);
        }
        at += 1;
    }
    Some(dropped)
}

/// Every printable ASCII character and a few two-character tokens, placed
/// before an assignment or a command word: any line whose parse leaves a
/// byte outside every token is unreadable.
#[test]
fn review_ten_gap_fuzz_lines_with_dropped_bytes_are_unreadable() {
    let mut prefixes: Vec<String> = (0x21u8..0x7f).map(|b| (b as char).to_string()).collect();
    for extra in ["--", "-x", "+x", "-1", "- -", "-=", "-\\", "\\-"] {
        prefixes.push(extra.to_owned());
    }
    let templates = [
        "{p} x=1; ls",
        "{p} x=1 ls",
        "ls; {p} x=1",
        "{p} ls",
        "x=1 {p} y=2; ls",
        "{p} x=1 | cat",
        "export {p} x=1; ls",
        "echo a {p} x=1; ls",
    ];
    let mut with_gaps = 0;
    for template in templates {
        for prefix in &prefixes {
            let line = template.replace("{p}", prefix);
            let Some(dropped) = dropped_bytes(&line) else {
                continue;
            };
            if dropped.is_empty() {
                continue;
            }
            with_gaps += 1;
            assert!(unreadable(&line), "{line:?} drops {dropped:?}");
        }
    }
    // The grammar quirks this guards against must still be exercised.
    assert!(with_gaps >= 15, "{with_gaps}");
}

#[test]
fn review_ten_windows_exe_names_select_the_program_model() {
    let windows = ExecutableNames::WINDOWS;
    for (line, resource) in [
        ("bash.exe -c 'git push'", "git push"),
        ("Bash.Exe -c 'git push'", "git push"),
        ("BASH.EXE -c 'git push'", "git push"),
        ("sh.exe -c 'git push'", "git push"),
        ("/usr/bin/bash.exe -c 'git push'", "git push"),
        ("nohup.exe git push", "git push"),
        ("find.exe . -exec git push \\;", "git push"),
        ("git.exe push --force", "git push --force"),
        ("Git.Exe push --force", "git push --force"),
        ("GIT.EXE push --force", "git push --force"),
    ] {
        assert!(
            names_resource(line, windows, resource),
            "{line}: {:?}",
            patterns(&asks_with(line, windows, false))
        );
    }
    // The spelling the user wrote stays a pattern, so a rule that names it
    // still matches.
    assert!(names_resource(
        "git.exe push --force",
        windows,
        "git.exe push --force"
    ));
    for line in [
        "git.exe -c core.sshCommand=marker push",
        "GIT.EXE -c core.sshCommand=marker push",
        "env.exe GIT_SSH_COMMAND=marker git push",
        "sed.exe -n 'e marker' file",
        "Sed.exe -n 'e marker' file",
        // xargs appends words read from its input, which may be options of
        // `git push`, just as `xargs git push` does.
        "xargs.exe git push",
        "xargs git push",
    ] {
        assert!(unreadable_with(line, windows), "{line}");
    }
}

#[test]
fn review_ten_exe_names_are_kept_where_the_host_does_not_strip_them() {
    // macOS folds case but finds `git.exe` only as a file of that name.
    let macos = ExecutableNames {
        fold_case: true,
        strip_exe: false,
    };
    assert!(names_resource(
        "git.exe -c core.sshCommand=marker push",
        macos,
        "git.exe -c core.sshCommand=marker push"
    ));
    assert!(names_resource(
        "git.exe push",
        ExecutableNames::EXACT,
        "git.exe push"
    ));
    // Only one suffix is removed, and a bare `.exe` is a name of its own.
    assert!(names_resource(
        "git.exe.exe push",
        ExecutableNames::WINDOWS,
        "git.exe push"
    ));
    assert!(names_resource(
        ".exe push",
        ExecutableNames::WINDOWS,
        ".exe push"
    ));
}

#[test]
fn review_ten_shell_names_drop_the_exe_suffix() {
    for (name, syntax) in [
        ("sh.exe", ShellSyntax::Posix),
        ("SH.EXE", ShellSyntax::Posix),
        ("dash.exe", ShellSyntax::Posix),
        ("zsh.exe", ShellSyntax::Zsh),
        ("bash.exe", ShellSyntax::Bash),
    ] {
        assert!(ShellSyntax::for_shell_name(name) == syntax, "{name}");
    }
}

fn git_bash(name: &str) -> WindowsShell {
    WindowsShell::Posix(PathBuf::from(format!("C:/Program Files/Git/bin/{name}")))
}

#[test]
fn review_ten_windows_powershell_and_cmd_commands_are_unreadable() {
    for candidates in [
        vec![
            WindowsShell::Pwsh,
            WindowsShell::Powershell,
            WindowsShell::Cmd,
        ],
        vec![
            WindowsShell::Powershell,
            git_bash("bash.exe"),
            WindowsShell::Cmd,
        ],
        vec![WindowsShell::Cmd],
        // ksh and zsh read some words differently from Bash.
        vec![git_bash("ksh.exe"), WindowsShell::Cmd],
        vec![git_bash("zsh.exe"), WindowsShell::Cmd],
        vec![],
    ] {
        let syntax = windows_launch_syntax(&candidates);
        assert!(syntax.is_none(), "{candidates:?}");
        for line in [
            "iex 'git push'",
            "Invoke-Expression 'git push'",
            "echo fixture",
        ] {
            let cwd = Path::new(CWD);
            let asks = scan_in_launch_shell(
                line,
                cwd,
                cwd,
                None,
                syntax,
                ExecutableNames::WINDOWS,
                None,
                false,
            );
            assert!(
                asks.len() == 1 && asks[0].unreadable,
                "{candidates:?} {line}: {:?}",
                patterns(&asks)
            );
        }
    }
}

#[test]
fn review_ten_windows_git_bash_commands_get_the_bash_scan() {
    for (candidates, expected) in [
        (
            vec![git_bash("bash.exe"), WindowsShell::Pwsh, WindowsShell::Cmd],
            ShellSyntax::Bash,
        ),
        (
            vec![git_bash("BASH.EXE"), WindowsShell::Cmd],
            ShellSyntax::Bash,
        ),
        (
            vec![git_bash("sh.exe"), WindowsShell::Cmd],
            ShellSyntax::Posix,
        ),
    ] {
        let syntax = windows_launch_syntax(&candidates);
        assert!(syntax == Some(expected), "{candidates:?}");
        let cwd = Path::new(CWD);
        let asks = scan_in_launch_shell(
            "git.exe push --force",
            cwd,
            cwd,
            None,
            syntax,
            ExecutableNames::WINDOWS,
            None,
            false,
        );
        assert!(
            !asks.iter().any(|ask| ask.unreadable)
                && asks
                    .iter()
                    .any(|ask| ask.patterns.iter().any(|p| p == "git push --force")),
            "{candidates:?}: {:?}",
            patterns(&asks)
        );
    }
}

#[test]
fn windows_launch_does_not_replace_the_scanned_shell_when_it_is_missing() {
    use crate::bash_background::BashShell;
    use crate::windows_shell::{self, CandidateFailure, PipedAttemptError, PtyAttemptError};

    let selected = git_bash("bash.exe");
    let plan = windows_shell::bash_tool_candidates_with(BashShell::Bash, || {
        vec![selected.clone(), WindowsShell::Pwsh, WindowsShell::Cmd]
    });
    assert!(windows_launch_syntax(&plan) == Some(ShellSyntax::Bash));

    let mut piped_attempts = Vec::new();
    let piped = windows_shell::spawn_piped_candidates(&plan, |shell, _| {
        piped_attempts.push(shell.clone());
        if shell == &selected {
            Err(PipedAttemptError::Spawn(
                std::io::ErrorKind::NotFound.into(),
            ))
        } else {
            Ok(())
        }
    });
    let mut pty_attempts = Vec::new();
    let pty = windows_shell::spawn_pty_candidates(&plan, |shell| {
        pty_attempts.push(shell.clone());
        if shell == &selected {
            Err(PtyAttemptError::Spawn("NotFound".into()))
        } else {
            Ok(())
        }
    });
    assert_eq!(piped_attempts, [selected.clone()]);
    assert_eq!(pty_attempts, [selected]);
    assert!(matches!(
        piped,
        Err(CandidateFailure::Exhausted { last: Some((0, _)) })
    ));
    assert!(matches!(
        pty,
        Err(CandidateFailure::Exhausted { last: Some((0, _)) })
    ));
}

/// Git Bash on Windows read its standard input as a script through every one
/// of these spellings of its own root's `dev` folder (live check on Git for
/// Windows 2.56, MSYS root `C:/Program Files/Git/`).
#[test]
fn review_ten_windows_msys_root_streams_are_refused() {
    use super::path_resolution::stream_path;
    for path in [
        "C:/Program Files/Git/dev/stdin",
        "C:\\Program Files\\Git\\dev\\stdin",
        "C:/Program Files/Git//dev/stdin",
        "C:\\Program Files\\Git\\\\dev\\stdin",
        "\\\\?\\C:\\Program Files\\Git\\dev\\stdin",
        "C:/Program Files/Git/DEV/Stdin",
        "C:/msys64/proc/self/fd/0",
        "C:\\dev\\stdin",
        "/dev\\stdin",
    ] {
        assert!(stream_path(Path::new(path), true, true), "{path}");
    }
    for path in [
        "C:/work/project/script.sh",
        "C:/work/devtools/script.sh",
        "C:/work/process/script.sh",
    ] {
        assert!(!stream_path(Path::new(path), true, true), "{path}");
    }
    // Elsewhere only the first folder below the root is the shell's own.
    assert!(stream_path(Path::new("/dev/stdin"), false, false));
    assert!(!stream_path(
        Path::new("/home/user/dev/script.sh"),
        false,
        false
    ));
}

/// On Windows the folders that hold the project don't make its code files
/// streams, but a `dev` or `proc` folder inside the project or anywhere
/// outside it does.
#[test]
fn review_ten_windows_project_folders_above_the_root_do_not_count() {
    use super::path_resolution::stream_path_in;
    let stream = |path: &str, project: &str| {
        stream_path_in(Path::new(path), Some(Path::new(project)), true, true)
    };
    let project = "C:/dev/myrepo";
    assert!(!stream("C:/dev/myrepo/x.sh", project));
    assert!(!stream("C:/dev/myrepo/tools/build.sh", project));
    // Folders on the way to the project root, checked as the walk reaches them.
    assert!(!stream("C:/dev", project));
    assert!(!stream("C:/Dev/myrepo", "C:/Dev/myrepo"));
    // A junction inside the project could lead into an MSYS root.
    assert!(stream("C:/dev/myrepo/tools/dev/x.sh", project));
    assert!(stream("C:/dev/myrepo/proc/x.sh", project));
    // Outside the project every folder counts: an MSYS root's own streams,
    // reached directly or after a `cd` or `workdir` into its `dev` folder,
    // and `/dev/stdin` joined onto the drive.
    assert!(stream("C:/Program Files/Git/dev/stdin", project));
    assert!(stream("C:/Program Files/Git/dev/stdin", "C:/work/repo"));
    assert!(stream("C:/dev/stdin", project));
    assert!(stream("C:/dev/myrepo2/x.sh", project));
}

/// The same rule through the scanner, on a Windows host.
#[cfg(windows)]
#[test]
fn review_ten_windows_scan_refuses_msys_root_streams() {
    let base = tempfile::tempdir().unwrap();
    let base = std::fs::canonicalize(base.path()).unwrap();
    let msys_dev = base.join("Git").join("dev");
    let project = base.join("dev").join("myrepo");
    std::fs::create_dir_all(&msys_dev).unwrap();
    std::fs::create_dir_all(project.join("tools").join("dev")).unwrap();
    std::fs::write(project.join("x.sh"), "echo fixture\n").unwrap();
    std::fs::write(
        project.join("tools").join("dev").join("x.sh"),
        "echo fixture\n",
    )
    .unwrap();
    let scan = |line: &str, cwd: &Path| {
        super::scan::scan_with_syntax_and_names(
            line,
            &project,
            cwd,
            None,
            ShellSyntax::Bash,
            ExecutableNames::WINDOWS,
            None,
        )
        .iter()
        .any(|ask| ask.unreadable)
    };
    let dev = msys_dev.to_string_lossy().replace('\\', "/");
    assert!(!scan("bash x.sh", &project));
    assert!(scan("bash tools/dev/x.sh", &project));
    assert!(scan(&format!("bash '{dev}/stdin'"), &project));
    assert!(scan(&format!("cd '{dev}' && bash stdin"), &project));
    // The bash tool's `workdir` set to the MSYS `dev` folder.
    assert!(scan("bash stdin", &msys_dev));
}
