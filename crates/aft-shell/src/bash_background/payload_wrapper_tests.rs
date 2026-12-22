//! Behaviour of `PAYLOAD_WRAPPER` when it captures per-segment pipeline
//! statuses: the command must run exactly as `shell -c command` would, and the
//! wrapper's own staging files must never block it or write anywhere else.

use super::{start_new_session, PAYLOAD_WRAPPER};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::Duration;

/// Longer than any case here needs; a run that reaches it is hung.
const RUN_LIMIT: Duration = Duration::from_secs(20);

fn zsh_for_tests() -> Option<&'static str> {
    if Path::new("/bin/zsh").is_file() {
        Some("/bin/zsh")
    } else {
        which::which("zsh").ok().map(|_| "zsh")
    }
}

fn pipeline_shells() -> Vec<(&'static str, &'static str)> {
    let mut shells = vec![("/bin/bash", "bash")];
    if let Some(zsh) = zsh_for_tests() {
        shells.push((zsh, "zsh"));
    }
    shells
}

fn wrapper_text() -> &'static str {
    std::str::from_utf8(PAYLOAD_WRAPPER).expect("wrapper is UTF-8")
}

/// Waits for `command` in its own process group and kills the group once
/// `RUN_LIMIT` passes. `None` means the run hung.
fn output_within_limit(mut command: Command) -> Option<Output> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    start_new_session(&mut command);
    let child = command.spawn().expect("spawn wrapper");
    let pid = child.id() as libc::pid_t;
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = sender.send(child.wait_with_output());
    });
    match receiver.recv_timeout(RUN_LIMIT) {
        Ok(output) => Some(output.expect("wait for wrapper")),
        Err(_) => {
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
            let _ = receiver.recv_timeout(RUN_LIMIT);
            None
        }
    }
}

/// How far past the highest descriptor listed before a spawn the reference
/// child still checks. A descriptor another test thread opens between the
/// listing and the fork takes the lowest free number, so it lands among or
/// just above the listed ones.
const LATE_DESCRIPTOR_MARGIN: RawFd = 256;

/// Starts `command`'s child with only stdin, stdout and stderr, the way the
/// background spawn path starts the wrapper (`apply_marker_fd_allowlist`
/// marks every other descriptor close-on-exec). The test process can hold an
/// inheritable descriptor it never opened, for example one handed down by the
/// test runner. A bare reference shell would inherit it while the wrapper run
/// does not, and bash 3.2 restores an inherited descriptor 10 right after
/// `exec 10>file`, so the reference command would write to that stray
/// descriptor instead of its file.
fn inherit_only_stdio(command: &mut Command) {
    use std::os::unix::process::CommandExt;
    let highest = std::fs::read_dir("/dev/fd")
        .expect("list open descriptors")
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse::<RawFd>().ok())
        .max()
        .unwrap_or(2);
    let last = highest.saturating_add(LATE_DESCRIPTOR_MARGIN);
    unsafe {
        command.pre_exec(move || {
            for fd in 3..=last {
                let flags = libc::fcntl(fd, libc::F_GETFD);
                if flags >= 0 && flags & libc::FD_CLOEXEC == 0 {
                    libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
                }
            }
            Ok(())
        });
    }
}

/// Runs `wrapper` the way the background spawn path does, with the exit and
/// failure markers in `io`. The caller sets the working directory on `command`.
fn run_wrapper(
    mut command: Command,
    wrapper: &str,
    shell: &str,
    kind: &str,
    payload: &str,
    status_path: &Path,
    io: &Path,
) -> Option<Output> {
    let exit_file = std::fs::File::create(io.join("exit")).unwrap();
    let failure_file = std::fs::File::create(io.join("failure")).unwrap();
    command
        .args(super::payload_wrapper_args(
            [shell, payload, "3"].map(std::ffi::OsString::from),
        ))
        .arg(status_path)
        .arg(kind)
        .env(super::PAYLOAD_WRAPPER_ENV, wrapper);
    crate::sandbox_spawn::apply_marker_fd_allowlist(
        &mut command,
        exit_file.as_raw_fd(),
        failure_file.as_raw_fd(),
    )
    .unwrap();
    output_within_limit(command)
}

/// The exit code a POSIX shell reports for `status`, so a command killed by a
/// signal compares equal to the wrapper's `exit 128+N`.
fn shell_code(status: std::process::ExitStatus) -> i32 {
    status
        .code()
        .or_else(|| status.signal().map(|signal| 128 + signal))
        .expect("exit status has a code or a signal")
}

fn dir_entries(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// Same command, same shell: once bare (`shell -c command`) and once through
/// the capturing wrapper, each in its own working directory seeded with the
/// same files.
struct Comparison {
    reference: Output,
    captured: Output,
    reference_dir: tempfile::TempDir,
    captured_dir: tempfile::TempDir,
    io: tempfile::TempDir,
}

impl Comparison {
    fn run(shell: &str, kind: &str, payload: &str, seed: &[&str]) -> Self {
        Self::run_with_startup_env(shell, kind, payload, seed, None)
    }

    fn run_with_startup_env(
        shell: &str,
        kind: &str,
        payload: &str,
        seed: &[&str],
        startup_env: Option<(&str, &Path)>,
    ) -> Self {
        let reference_dir = tempfile::tempdir().unwrap();
        let captured_dir = tempfile::tempdir().unwrap();
        for name in seed {
            std::fs::write(reference_dir.path().join(name), b"keep").unwrap();
            std::fs::write(captured_dir.path().join(name), b"keep").unwrap();
        }
        let mut reference = Command::new(shell);
        reference
            .args(["-c", payload])
            .current_dir(reference_dir.path());
        inherit_only_stdio(&mut reference);
        let mut wrapper = Command::new("/bin/sh");
        wrapper.current_dir(captured_dir.path());
        if let Some((name, value)) = startup_env {
            reference.env(name, value);
            wrapper.env(name, value);
        }
        let reference = output_within_limit(reference)
            .unwrap_or_else(|| panic!("{kind}: reference run of {payload:?} hung"));
        let io = tempfile::tempdir().unwrap();
        let captured = run_wrapper(
            wrapper,
            wrapper_text(),
            shell,
            kind,
            payload,
            &io.path().join("pipeline-status"),
            io.path(),
        )
        .unwrap_or_else(|| panic!("{kind}: wrapper run of {payload:?} hung"));
        Self {
            reference,
            captured,
            reference_dir,
            captured_dir,
            io,
        }
    }

    fn assert_same_run(&self, label: &str, compare_stderr: bool) {
        let code = shell_code(self.reference.status);
        assert_eq!(
            self.captured.status.code(),
            Some(code),
            "{label}: exit code; wrapper stderr {:?}",
            String::from_utf8_lossy(&self.captured.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&self.captured.stdout),
            String::from_utf8_lossy(&self.reference.stdout),
            "{label}: stdout"
        );
        if compare_stderr {
            assert_eq!(
                String::from_utf8_lossy(&self.captured.stderr),
                String::from_utf8_lossy(&self.reference.stderr),
                "{label}: stderr"
            );
        }
        assert_eq!(
            std::fs::read_to_string(self.io.path().join("exit")).unwrap(),
            code.to_string(),
            "{label}: exit marker"
        );
        assert_eq!(
            dir_entries(self.captured_dir.path()),
            dir_entries(self.reference_dir.path()),
            "{label}: files in the working directory"
        );
        for name in dir_entries(self.reference_dir.path()) {
            assert_eq!(
                std::fs::read(self.captured_dir.path().join(&name)).unwrap(),
                std::fs::read(self.reference_dir.path().join(&name)).unwrap(),
                "{label}: contents of {name}"
            );
        }
    }

    fn published(&self) -> Option<String> {
        std::fs::read_to_string(self.io.path().join("pipeline-status")).ok()
    }
}

#[test]
fn payload_runs_open_ended_commands_exactly_as_written() {
    // A command whose last line is left open (a trailing backslash or pipe,
    // an unterminated heredoc) would absorb any text placed after it, so the
    // wrapper must add nothing after the command. Files named like words the
    // wrapper uses are seeded to show that none of them reach the command.
    let seed = ["builtin", "set", "0", "1", "keep"];
    for (shell, kind) in pipeline_shells() {
        for payload in [
            "echo a | cat \\",
            "echo a | rm -f \\",
            "echo a |",
            "cat <<'EOF' | cat\nhello",
            "printf 'no final newline' | cat",
            "printf 'final newline\\n' | cat\n",
            // The command's own descriptor 10 keeps its data (bash used to
            // hold a saved copy of the wrapper's descriptor there).
            "exec 10>f10; echo ten >&10; cat f10 | cat",
        ] {
            let run = Comparison::run(shell, kind, payload, &seed);
            run.assert_same_run(&format!("{kind}: {payload:?}"), true);
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn reference_run_ignores_a_descriptor_10_the_test_process_inherited() {
    // The test process can start with an inheritable descriptor 10 it never
    // opened. Bash 3.2 saves an open descriptor 10 before `exec 10>f10` and
    // restores it right after, so a bare reference shell that inherited it
    // writes `ten` to that descriptor instead of f10. A read-only descriptor
    // makes the write fail, as an unwritable one did on a hosted macOS runner
    // ("echo: write error"), and the wrapper run, which closes it, no longer
    // matches. The comparison must hold anyway.
    if !crate::sandbox_spawn::tests::isolated_descriptor_test(
        "bash_background::process::payload_wrapper_tests::reference_run_ignores_a_descriptor_10_the_test_process_inherited",
    ) {
        return;
    }
    let read_only = std::fs::File::open("/dev/null").unwrap();
    // dup2 leaves the copy inheritable. It stays open until this one-test
    // process exits, so every child spawned below starts with it.
    assert_eq!(unsafe { libc::dup2(read_only.as_raw_fd(), 10) }, 10);
    let payload = "exec 10>f10; echo ten >&10; cat f10 | cat";
    // Only bash: zsh reads `10>f10` as the word `10` followed by `>f10`.
    let run = Comparison::run("/bin/bash", "bash", payload, &[]);
    let label = format!("bash: {payload:?} with descriptor 10 inherited");
    run.assert_same_run(&label, true);
    assert_eq!(
        String::from_utf8_lossy(&run.reference.stdout),
        "ten\n",
        "{label}"
    );
    assert_eq!(
        std::fs::read(run.reference_dir.path().join("f10")).unwrap(),
        b"ten\n",
        "{label}: the reference command must write its own file"
    );
}

#[test]
fn payload_status_trap_keeps_exit_status_and_yields_to_command_traps() {
    // The statuses come from an EXIT trap the wrapper sets before the command.
    // It must never change how the shell exits, and a command that sets or
    // clears its own EXIT trap wins: its trap runs as written and nothing is
    // published. Each row lists the reports it accepts.
    for (shell, kind) in pipeline_shells() {
        for (payload, statuses, compare_stderr) in [
            ("false | (exit 3) | true", &[Some("1\n3\n0\n")][..], true),
            ("true | (exit 4)", &[Some("0\n4\n")], true),
            ("set -eu\nfalse | true", &[Some("1\n0\n")], true),
            (
                "set -e\nfalse | true\nfalse\necho unreachable",
                &[Some("1\n")],
                true,
            ),
            // An explicit exit leaves the statuses of the last pipeline that
            // ran; production capture is limited to single pipelines.
            ("false | true\nexit 7", &[Some("1\n0\n")], true),
            // Bash 5 runs EXIT traps on SIGTERM (reporting the `kill` itself);
            // bash 3.2 and zsh do not. The outer /bin/sh reports the signal
            // death on stderr whether or not statuses are captured.
            ("kill -TERM $$", &[None, Some("0\n")], false),
            // Bash reports the killed segment with process ids on stderr.
            ("true | sh -c 'kill -9 $$'", &[Some("0\n137\n")], false),
            ("false | true\nexec /bin/sh -c 'exit 3'", &[None], true),
            ("trap 'echo own trap' EXIT\nfalse | true", &[None], true),
            ("trap - EXIT\nfalse | true", &[None], true),
        ] {
            let label = format!("{kind}: {payload:?}");
            let run = Comparison::run(shell, kind, payload, &[]);
            run.assert_same_run(&label, compare_stderr);
            let published = run.published();
            assert!(
                statuses.contains(&published.as_deref()),
                "{label}: statuses {published:?}, expected one of {statuses:?}"
            );
        }
    }
}

#[test]
fn payload_bash_expansion_failure_reports_the_whole_pipeline() {
    for (payload, statuses) in [
        (r#"echo "${AFT_WRAPPER_UNSET:?}" | tee log"#, "127\n0\n"),
        (r#"echo "${AFT_WRAPPER_UNSET?}" | cat | cat"#, "127\n0\n0\n"),
        ("echo $((1/0)) | cat", "1\n0\n"),
        (r#"true | echo "${AFT_WRAPPER_UNSET:?}""#, "0\n127\n"),
    ] {
        let command = format!("unset AFT_WRAPPER_UNSET\n{payload}");
        let run = Comparison::run("/bin/bash", "bash", &command, &[]);
        run.assert_same_run(payload, false);
        assert_eq!(run.published().as_deref(), Some(statuses), "{payload}");
    }
}

#[test]
fn payload_status_trap_skips_a_descriptor_the_command_reused() {
    // The trap writes only while descriptor 19 is still an empty regular file.
    // A command that reopened 19 on its own pipe or non-empty file keeps it as
    // it was, and nothing is published. Bash 3.2 can keep writing to the old
    // file after a plain reopen, so the command closes 19 first. zsh cannot
    // name the descriptor it gets (above 9), so only bash is covered.
    for payload in [
        "exec 19>&-\nexec 19>&1\nfalse | true",
        "exec 19>&-\nexec 19>own\necho keep >&19\nfalse | true",
    ] {
        let label = format!("bash: {payload:?}");
        let run = Comparison::run("/bin/bash", "bash", payload, &[]);
        run.assert_same_run(&label, true);
        assert_eq!(run.published(), None, "{label}");
    }
}

/// A Seatbelt profile under which every stat() of a /dev/fd/N path fails,
/// while the open descriptors themselves keep working. On macOS, /dev/fd/N is
/// one vnode per descriptor number shared by all processes, so the same stat()
/// fails now and then (EBADF) or reports a wrong file type whenever another
/// process looks at the same number at that moment. The profile makes that
/// failure certain, so a check that still goes through the path fails every
/// time instead of once in many parallel runs.
#[cfg(target_os = "macos")]
const DENY_DEV_FD_STAT: &str =
    r#"(version 1)(allow default)(deny file-read-metadata (regex #"^/dev/fd/"))"#;

#[cfg(target_os = "macos")]
fn sandboxed_sh() -> Command {
    let mut command = Command::new("/usr/bin/sandbox-exec");
    command.args(["-p", DENY_DEV_FD_STAT, "/bin/sh"]);
    command
}

#[cfg(target_os = "macos")]
#[test]
fn payload_capture_checks_descriptors_without_dev_fd_paths() {
    // The profile must really refuse the path, or the cases below prove nothing.
    let probe = output_within_limit({
        let mut command = sandboxed_sh();
        command.args(["-c", "[ -e /dev/fd/1 ]"]);
        command
    })
    .expect("sandbox probe hung");
    assert_eq!(
        probe.status.code(),
        Some(1),
        "/dev/fd stat allowed: {probe:?}"
    );

    for (shell, kind) in pipeline_shells() {
        // Every descriptor check the wrapper and the payload's trap make must
        // still succeed, so the statuses are published.
        let io = tempfile::tempdir().unwrap();
        let status = io.path().join("pipeline-status");
        let mut command = sandboxed_sh();
        command.current_dir(io.path());
        let output = run_wrapper(
            command,
            wrapper_text(),
            shell,
            kind,
            "false | true",
            &status,
            io.path(),
        )
        .unwrap_or_else(|| panic!("{kind}: wrapper hung"));
        assert_eq!(output.status.code(), Some(0), "{kind}: {output:?}");
        assert_eq!(
            std::fs::read_to_string(io.path().join("exit")).unwrap(),
            "0",
            "{kind}"
        );
        assert_eq!(
            std::fs::read_to_string(&status).ok().as_deref(),
            Some("1\n0\n"),
            "{kind}: published statuses; wrapper stderr {:?}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    // The check for a startup EXIT trap must also read its listing through the
    // descriptor: if it failed it would take the listing as empty, replace the
    // startup trap, and publish.
    let startup = tempfile::tempdir().unwrap();
    let bash_env = startup.path().join("bash-env");
    std::fs::write(&bash_env, "trap 'echo cleanup >startup-exit' EXIT\n").unwrap();
    let io = tempfile::tempdir().unwrap();
    let status = io.path().join("pipeline-status");
    let mut command = sandboxed_sh();
    command.current_dir(io.path()).env("BASH_ENV", &bash_env);
    let output = run_wrapper(
        command,
        wrapper_text(),
        "/bin/bash",
        "bash",
        "false | true",
        &status,
        io.path(),
    )
    .expect("bash startup trap: wrapper hung");
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(
        std::fs::read(io.path().join("startup-exit"))
            .ok()
            .as_deref(),
        Some(&b"cleanup\n"[..]),
        "startup trap must run"
    );
    assert!(!status.exists(), "must not publish statuses");
}

const STARTUP_CLEANUP: &str =
    "if test -e /dev/fd/5; then echo descriptor-leaked; else echo cleanup; fi >startup-exit";

fn assert_startup_trap_preserved(shell: &str, kind: &str, env: (&str, &Path), label: &str) {
    let run = Comparison::run_with_startup_env(shell, kind, "false | true", &[], Some(env));
    assert_eq!(run.reference.status.code(), Some(0), "{label}");
    assert_eq!(
        std::fs::read(run.reference_dir.path().join("startup-exit")).unwrap(),
        b"cleanup\n",
        "{label}: startup trap in the bare shell"
    );
    run.assert_same_run(label, true);
    assert_eq!(run.published(), None, "{label}: must not publish statuses");
}

#[test]
fn payload_preserves_bash_startup_exit_trap() {
    let startup = tempfile::tempdir().unwrap();
    let bash_env = startup.path().join("bash-env");
    std::fs::write(&bash_env, format!("trap '{STARTUP_CLEANUP}' EXIT\n")).unwrap();
    assert_startup_trap_preserved("/bin/bash", "bash", ("BASH_ENV", &bash_env), "BASH_ENV");
}

#[test]
fn payload_preserves_zsh_startup_exit_trap() {
    let Some(shell) = zsh_for_tests() else {
        eprintln!("skipping zsh startup traps: zsh is unavailable");
        return;
    };
    let zdotdir = tempfile::tempdir().unwrap();
    for (form, startup) in [
        ("trap", format!("trap '{STARTUP_CLEANUP}' EXIT\n")),
        ("TRAPEXIT", format!("TRAPEXIT() {{ {STARTUP_CLEANUP}; }}\n")),
    ] {
        std::fs::write(zdotdir.path().join(".zshenv"), startup).unwrap();
        assert_startup_trap_preserved(shell, "zsh", ("ZDOTDIR", zdotdir.path()), form);
    }
}

#[test]
fn payload_zsh_startup_options_do_not_break_capture_or_change_parsing() {
    let Some(shell) = zsh_for_tests() else {
        eprintln!("skipping zsh startup options: zsh is unavailable");
        return;
    };
    let zdotdir = tempfile::tempdir().unwrap();
    for startup in ["setopt ignore_braces", "emulate sh"] {
        std::fs::write(zdotdir.path().join(".zshenv"), startup).unwrap();
        let run = Comparison::run_with_startup_env(
            shell,
            "zsh",
            "false | printf '%s\\n' {left,right} | cat",
            &[],
            Some(("ZDOTDIR", zdotdir.path())),
        );
        assert_eq!(run.reference.stdout, b"{left,right}\n", "{startup}");
        run.assert_same_run(startup, true);
        assert_eq!(run.published().as_deref(), Some("1\n0\n0\n"), "{startup}");
    }
}

/// The two places where the outer shell creates a staging file, as written in
/// the wrapper. The tests below replace the fresh file right after creation.
const CAPTURE_MKTEMP: &str =
    r#"capture_path=$("$mktemp_tool" "$pipeline_dir/.pipeline-capture.XXXXXXXXXX" 2>/dev/null)"#;
const PUBLISH_MKTEMP: &str =
    r#"publish_tmp=$("$mktemp_tool" "$pipeline_dir/.pipeline-publish.XXXXXXXXXX")"#;

fn fifo_supported(dir: &Path) -> bool {
    let probe = dir.join("fifo-probe");
    let path = std::ffi::CString::new(probe.to_str().unwrap()).unwrap();
    let made = unsafe { libc::mkfifo(path.as_ptr(), 0o600) } == 0;
    let _ = std::fs::remove_file(&probe);
    made
}

#[test]
fn payload_staging_file_swapped_for_fifo_or_symlink_never_blocks_or_redirects() {
    // Another process able to write into the task's folder could replace a
    // staging file between its creation and its use. A FIFO must not hold the
    // wrapper open, and a symlink must not send the wrapper's write elsewhere.
    for (shell, kind) in pipeline_shells() {
        for (anchor, variable) in [
            (CAPTURE_MKTEMP, "capture_path"),
            (PUBLISH_MKTEMP, "publish_tmp"),
        ] {
            for swap in ["fifo", "symlink"] {
                let temp = tempfile::tempdir().unwrap();
                if swap == "fifo" && !fifo_supported(temp.path()) {
                    eprintln!("skipping FIFO swap: mkfifo unsupported here");
                    continue;
                }
                let victim = temp.path().join("victim");
                std::fs::write(&victim, b"keep").unwrap();
                let replacement = match swap {
                    "fifo" => format!("mkfifo \"${variable}\""),
                    _ => format!("ln -s '{}' \"${variable}\"", victim.display()),
                };
                let wrapper = wrapper_text().replacen(
                    anchor,
                    &format!("{anchor} && {{ rm -f -- \"${variable}\"; {replacement}; }}"),
                    1,
                );
                assert_ne!(wrapper, wrapper_text(), "staging step not found");
                let status = temp.path().join("pipeline");
                std::fs::write(&status, b"").unwrap();
                let label = format!("{kind}: {variable} swapped for a {swap}");
                let mut command = Command::new("/bin/sh");
                command.current_dir(temp.path());
                let output = run_wrapper(
                    command,
                    &wrapper,
                    shell,
                    kind,
                    "false | true",
                    &status,
                    temp.path(),
                )
                .unwrap_or_else(|| panic!("{label}: wrapper hung"));
                assert_eq!(output.status.code(), Some(0), "{label}: {output:?}");
                assert_eq!(
                    std::fs::read_to_string(temp.path().join("exit")).unwrap(),
                    "0",
                    "{label}"
                );
                assert_eq!(std::fs::read(&victim).unwrap(), b"keep", "{label}");
                assert!(std::fs::read(&status).unwrap().is_empty(), "{label}");
                assert_eq!(
                    dir_entries(temp.path()),
                    ["exit", "failure", "pipeline", "victim"],
                    "{label}"
                );
            }
        }
    }
}

/// The wrapper inherits the launch PATH, whose folders the command's own tools
/// may need but which can include folders the agent writes. The wrapper's own
/// helpers must not be looked up there.
#[test]
fn wrapper_helpers_never_run_programs_found_through_path() {
    use std::os::unix::fs::PermissionsExt;

    let root = tempfile::tempdir().unwrap();
    let planted = root.path().join("planted");
    let io = root.path().join("io");
    std::fs::create_dir(&planted).unwrap();
    std::fs::create_dir(&io).unwrap();
    let marker = root.path().join("planted-ran");
    for helper in ["mktemp", "rm", "od", "mv", "ls"] {
        let path = planted.join(helper);
        std::fs::write(
            &path,
            format!(
                "#!/bin/sh\necho {helper} >> '{}'\nexit 1\n",
                marker.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let status = root.path().join("pipeline");
    for (shell, kind) in pipeline_shells() {
        let mut command = Command::new("/bin/sh");
        command
            .current_dir(&io)
            .env("PATH", format!("{}:/usr/bin:/bin", planted.display()));
        let output = run_wrapper(
            command,
            wrapper_text(),
            shell,
            kind,
            "false | true",
            &status,
            &io,
        )
        .expect("wrapper hung");
        assert!(output.status.success(), "{shell}: {output:?}");
        assert!(
            !marker.exists(),
            "{shell}: planted helpers ran: {}",
            std::fs::read_to_string(&marker).unwrap_or_default()
        );
        assert_eq!(
            std::fs::read_to_string(&status).unwrap(),
            "1\n0\n",
            "{shell}"
        );
        std::fs::remove_file(&status).unwrap();
    }
}
