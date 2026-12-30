#[cfg(unix)]
use std::path::Path;

pub use aft_base::process::*;

#[cfg(all(test, unix))]
use std::{
    process::Child,
    thread,
    time::{Duration, Instant},
};

#[cfg(unix)]
// POSIX command exits cannot produce this signed marker. Windows uses the full
// 32-bit exit range, so neither this gate nor its marker interpretation is used there.
pub(crate) const BOOTSTRAP_ABORTED_MARKER: i32 = i32::MIN;

// Use shell builtins before user code, keeping the posix_spawn fast path. A
// subshell here would adjust only itself, not the shell that launches the command.
#[cfg(target_os = "linux")]
macro_rules! shell_oom_priority {
    ($init:literal) => {
        concat!(
            $init,
            r#"if [ -n "$__aft_oom_failure" ]; then
  { printf '%s' 1000 > /proc/self/oom_score_adj; } 2>/dev/null || :
  __aft_oom_value=unreadable
  { IFS= read -r __aft_oom_value < /proc/self/oom_score_adj; } 2>/dev/null || :
  if [ "$__aft_oom_value" != 1000 ]; then
    { printf '%s\n' "$__aft_oom_value" > "$__aft_oom_failure"; } 2>/dev/null || :
  fi
fi
unset __aft_oom_failure __aft_oom_value
"#
        )
    };
}
#[cfg(all(unix, not(target_os = "linux")))]
macro_rules! shell_oom_priority {
    ($init:literal) => {
        ""
    };
}
#[cfg(target_os = "linux")]
pub(crate) use shell_oom_priority;

// The wrapper's checks on its own descriptors (type, size, identity) must ask
// about the open descriptor, not the /dev/fd/N path. On macOS that path is one
// vnode per descriptor number, shared by every process, and stat() on it races
// the same stat() in any other process: it can fail with EBADF or report a mix
// of both processes' file types. Wrappers running side by side check the same
// descriptor numbers, so a check could fail and the run would go uncaptured.
// BSD stat(1) with no file operand describes its standard input through
// fstat(), so the macOS checks redirect the descriptor there. It is named by
// absolute path because a GNU stat earlier in PATH reads `-f` differently.
// Linux resolves /dev/fd/N through the caller's own /proc entry, which no other
// process changes, so it keeps the shell's own tests.

/// Outer-shell function: true when descriptor $2 is a regular file and is the
/// same file path $1 names, and $1 is not a symlink.
#[cfg(target_os = "macos")]
macro_rules! fd_is_regular_file_at_fn {
    () => {
        r#"fd_is_regular_file_at() {
  [ ! -L "$1" ] || return
  fd_identity=$(/usr/bin/stat -f '%HT %d %i' 2>/dev/null <&"$2") &&
    path_identity=$(/usr/bin/stat -f '%d %i' -- "$1" 2>/dev/null) || return
  [ "$fd_identity" = "Regular File $path_identity" ]
}
"#
    };
}
#[cfg(all(unix, not(target_os = "macos")))]
macro_rules! fd_is_regular_file_at_fn {
    () => {
        r#"# Where /dev/fd/N reports another device, -ef fails and the inode
# numbers are compared instead.
fd_is_regular_file_at() {
  [ ! -L "$1" ] && [ -f "/dev/fd/$2" ] || return
  [ "$1" -ef "/dev/fd/$2" ] && return
  fd_inode=$("$ls_tool" -diL -- "/dev/fd/$2" 2>/dev/null) &&
    path_inode=$("$ls_tool" -di -- "$1" 2>/dev/null) || return
  fd_inode=${fd_inode#"${fd_inode%%[0-9]*}"}
  path_inode=${path_inode#"${path_inode%%[0-9]*}"}
  fd_inode=${fd_inode%%[!0-9]*}
  [ -n "$fd_inode" ] && [ "$fd_inode" = "${path_inode%%[!0-9]*}" ]
}
"#
    };
}

/// Payload-shell test, true when descriptor `$fd` has any content. The text
/// sits inside single quotes, so it holds none. If the descriptor cannot be
/// examined, the macOS form counts it as having content, which keeps any
/// startup EXIT trap rather than replacing it.
#[cfg(target_os = "macos")]
macro_rules! fd_is_nonempty {
    ($fd:literal) => {
        concat!(
            r#"builtin test "$(exec /usr/bin/stat -f %z 2>/dev/null <&"#,
            $fd,
            r#")" != 0"#
        )
    };
}
#[cfg(all(unix, not(target_os = "macos")))]
macro_rules! fd_is_nonempty {
    ($fd:literal) => {
        concat!("builtin test -s /dev/fd/", $fd)
    };
}

/// Payload-shell test, true when descriptor `$fd` is an empty regular file.
/// `$fd` may close the surrounding single quotes to splice in a number.
#[cfg(target_os = "macos")]
macro_rules! fd_is_empty_regular_file {
    ($fd:literal) => {
        concat!(
            r#"builtin test "$(exec /usr/bin/stat -f %HT:%z 2>/dev/null <&"#,
            $fd,
            r#")" = "Regular File:0""#
        )
    };
}
#[cfg(all(unix, not(target_os = "macos")))]
macro_rules! fd_is_empty_regular_file {
    ($fd:literal) => {
        concat!(
            "builtin test -f /dev/fd/",
            $fd,
            " && builtin test ! -s /dev/fd/",
            $fd
        )
    };
}

/// Bash and zsh keep per-segment pipeline statuses only in the shell that ran
/// the pipeline, which is also the shell running the user's command. So the
/// command runs as that shell's own `-c` script, byte for byte, after a
/// one-line prefix that sets an EXIT trap to report the statuses unless a
/// startup trap needs to be preserved. Nothing is added after the command:
/// appended text could be absorbed by a trailing backslash or pipe or an
/// unterminated heredoc and become part of the command.
///
/// The payload shell never sees an artifact path, only a descriptor to an
/// unlinked staging file. The command can rewrite variables or helpers, and
/// it can make its shell report well-formed but false statuses (the only
/// effect is a wrong note about a segment), but it cannot choose where the
/// report is written. The outer POSIX shell keeps every path, validates what
/// came back and publishes it. Capture is enabled only when the launch plan
/// does not restrict filesystem writes beyond the user's own permissions.
/// Plain POSIX sh has no per-segment status array and runs the original
/// command unchanged.
#[cfg(unix)]
pub(crate) const PAYLOAD_WRAPPER: &[u8] = concat!(
    r#"#!/bin/sh
shell=$1
command=$2
exit_fd=$3
pipeline_status_path=$4
pipeline_shell=$5
"#,
    shell_oom_priority!("__aft_oom_failure=${7-}\n"),
    r#"if [ "${6-}" = "wait-for-identity" ]; then
  if ! IFS= read -r __aft_start || [ "$__aft_start" != "run" ]; then
    printf '%s' '-2147483648' >&"$exit_fd"
    exit 125
  fi
  exec </dev/null
fi
# The wrapper's own helpers are named by absolute path. PATH here is the
# command's launch PATH, which can list folders the agent writes.
mktemp_tool=/usr/bin/mktemp; [ -x "$mktemp_tool" ] || mktemp_tool=/bin/mktemp
od_tool=/usr/bin/od; [ -x "$od_tool" ] || od_tool=/bin/od
rm_tool=/bin/rm; [ -x "$rm_tool" ] || rm_tool=/usr/bin/rm
mv_tool=/bin/mv; [ -x "$mv_tool" ] || mv_tool=/usr/bin/mv
ls_tool=/bin/ls; [ -x "$ls_tool" ] || ls_tool=/usr/bin/ls
pipeline_path_is_safe() {
  [ -d "$pipeline_dir" ] && [ ! -L "$pipeline_dir" ] &&
    [ ! -L "$pipeline_status_path" ] &&
    { [ ! -e "$pipeline_status_path" ] || [ -f "$pipeline_status_path" ]; }
}
# Staging files are opened once with <>, which neither truncates nor waits on
# a FIFO, and checked through the open descriptor before it is used, so a file
# swapped in before the open is refused and one swapped in after it is never
# written.
"#,
    fd_is_regular_file_at_fn!(),
    r#"publish_pipeline_status() {
  pipeline_path_is_safe || return
  # Read bytes so command substitution cannot silently strip untrusted NULs.
  # One extra byte lets us detect an oversized snapshot without reading it all.
  octets=$("$od_tool" -An -v -tu1 -N 4097 <&6) || return
  bytes=0
  text= line=
  for octet in $octets; do
    bytes=$((bytes + 1))
    [ "$bytes" -le 4096 ] || return
    case "$octet" in
      10)
        [ -n "$line" ] || return
        text="$text$line
"
        line=
        ;;
      4[89]|5[0-7]) line=$line$((octet - 48)) ;;
      *) return ;;
    esac
  done
  [ -n "$text" ] && [ -z "$line" ] || return
  publish_tmp=$("$mktemp_tool" "$pipeline_dir/.pipeline-publish.XXXXXXXXXX") || return
  if { fd_is_regular_file_at "$publish_tmp" 7 && printf '%s' "$text" >&7; } 7<>"$publish_tmp" &&
    pipeline_path_is_safe; then
    "$mv_tool" -f -- "$publish_tmp" "$pipeline_status_path" && return
  fi
  "$rm_tool" -f -- "$publish_tmp"
}
run_captured_pipeline() {
  # The payload shell runs the user's command, which can rewrite any variable
  # or define functions named like our helpers, so it gets descriptor 5 on an
  # already-unlinked staging file and never a path. Its prefix moves that
  # descriptor to a high number a command is unlikely to use (19 in bash; in
  # zsh, which cannot name descriptors above 9, the first free one from 10)
  # and has the EXIT trap write the statuses there. A shell cannot mark the
  # descriptor close-on-exec, so the command's children inherit it; it is a
  # regular file, so it cannot hold a wait open the way a pipe would. Junk
  # written to it fails validation below. A command that sets or clears its
  # own EXIT trap, or execs another program, simply publishes nothing.
  # In bash 3.2, a command that reopens descriptor 19 without closing it first
  # can still write to the capture file instead of its own file.
  "$rm_tool" -f -- "$capture_path" || return
  ran_payload=yes
  "$shell" -c "$capture_prefix$command" "$shell" 3>&- 4>&- 6<&-
  code=$?
  publish_pipeline_status 5>&- 2>/dev/null
}
# The trap first saves the status array, since every later command resets it.
# It writes only while the descriptor is still an empty regular file, so a
# command that reused the number for its own non-empty file or a pipe gets
# nothing added, and `|| builtin :` keeps a failed write from tripping set -e.
# A shell's exit status is not changed by its EXIT trap.
# List traps in the payload shell itself: a subshell can lose them. The listing
# goes to descriptor 5, not the command's stdout; the publisher rejects it
# because it is not a list of numeric statuses.
case "$pipeline_shell" in
  bash)
    # A forked segment can inherit the trap on expansion errors, but only the
    # main shell has the whole pipeline's statuses. Bash 3.2 has no BASHPID,
    # so ask a child shell for its parent PID instead.
    capture_prefix='if ! builtin trap -p EXIT 2>/dev/null >&5 || "#,
    fd_is_nonempty!("5"),
    r#"; then exec 5>&-; else '
    capture_prefix=$capture_prefix'exec 19>&5 5>&-; builtin trap '\''builtin set -- "${PIPESTATUS[@]}"; builtin test "${BASHPID-$(exec /bin/sh -c "echo \$PPID")}" = "$$" && "#,
    fd_is_empty_regular_file!("19"),
    r#" && builtin printf "%s\n" "$@" 2>/dev/null >&19 || builtin :'\'' EXIT; fi; '
    ;;
  zsh)
    # Unlike bash, zsh can only list all traps, so skip capture if it lists any
    # rather than risk replacing an EXIT trap (including a TRAPEXIT function).
    # Parse the descriptor allocation in zsh mode even if .zshenv disables
    # brace syntax. The command still runs with the startup options intact.
    capture_prefix='if ! builtin trap 2>/dev/null >&5 || "#,
    fd_is_nonempty!("5"),
    r#"; then exec 5>&-; else '
    capture_prefix=$capture_prefix'builtin emulate zsh -c '\''exec {__aft_status_fd}>&5 5>&-'\''; builtin trap '\''builtin set -- "${pipestatus[@]}"; "#,
    fd_is_empty_regular_file!(r"'\''$__aft_status_fd'\''"),
    r#" && builtin printf "%s\n" "$@" 2>/dev/null >&'\''$__aft_status_fd'\'' || builtin :'\'' EXIT; builtin unset __aft_status_fd; fi; '
    ;;
  *) capture_prefix= ;;
esac
ran_payload=no
if [ -n "$capture_prefix" ] && [ -n "$pipeline_status_path" ]; then
  pipeline_dir=${pipeline_status_path%/*}
  if pipeline_path_is_safe &&
    capture_path=$("$mktemp_tool" "$pipeline_dir/.pipeline-capture.XXXXXXXXXX" 2>/dev/null); then
    # Descriptor 5 is the payload's write end; 6 is a separate open with its
    # own offset, so the validator reads from the start.
    {
      fd_is_regular_file_at "$capture_path" 5 &&
        fd_is_regular_file_at "$capture_path" 6 &&
        run_captured_pipeline
    } 5<>"$capture_path" 6<>"$capture_path"
    if [ "$ran_payload" = no ]; then
      "$rm_tool" -f -- "$capture_path"
    fi
  fi
fi
if [ "$ran_payload" = no ]; then
  "$shell" -c "$command" 3>&- 4>&-
  code=$?
fi
printf "%s" "$code" >&"$exit_fd"
exit "$code"
"#
)
.as_bytes();

#[cfg(unix)]
macro_rules! payload_wrapper_env {
    () => {
        "AFT_PAYLOAD_WRAPPER"
    };
}

/// Environment variable that carries the `PAYLOAD_WRAPPER` text into the
/// wrapper shell. The text used to be the shell's `-c` argument, which put the
/// whole script into the process's command line, so every `ps` or `pgrep -f`
/// listing that matched a task printed it in full. The environment is not part
/// of those listings, and it reaches the wrapper unchanged through every
/// launcher in between (posix_spawn or fork, the sandbox launcher, systemd-run).
#[cfg(unix)]
pub(crate) const PAYLOAD_WRAPPER_ENV: &str = payload_wrapper_env!();

/// The wrapper shell's whole `-c` script: it takes the wrapper text out of the
/// environment, removes the variable so the user's command never inherits it,
/// and runs the text with the shell's own positional parameters. An empty or
/// missing variable stops the shell with an error instead of silently running
/// nothing.
#[cfg(unix)]
const PAYLOAD_WRAPPER_LOADER: &str = concat!(
    "__aft_wrapper=$",
    payload_wrapper_env!(),
    "; unset ",
    payload_wrapper_env!(),
    "; eval \"${__aft_wrapper:?payload wrapper missing}\""
);

/// `$0` of the wrapper shell. It appears in process listings right after the
/// short loader, which tells the wrapper apart from the payload shell it starts.
#[cfg(unix)]
pub(crate) const PAYLOAD_WRAPPER_NAME: &str = "aft-bash-wrapper";

/// Arguments for `/bin/sh` that run `PAYLOAD_WRAPPER` with `positional` as its
/// `$1`, `$2`, ... The caller must also set [`PAYLOAD_WRAPPER_ENV`] to the
/// wrapper text in the same process's environment.
#[cfg(unix)]
pub(crate) fn payload_wrapper_args(
    positional: impl IntoIterator<Item = std::ffi::OsString>,
) -> Vec<std::ffi::OsString> {
    let mut args = vec![
        "-c".into(),
        PAYLOAD_WRAPPER_LOADER.into(),
        PAYLOAD_WRAPPER_NAME.into(),
    ];
    args.extend(positional);
    args
}

/// What a shell without a terminal gets as its command. A PowerShell command in
/// a terminal stays as written: the payload reads its output through a pipeline,
/// so a program that needs a terminal wouldn't find one.
#[cfg(unix)]
pub(crate) fn shell_command_text(shell: super::BashShell, command: &str) -> String {
    if shell.is_powershell() {
        crate::powershell_payload::powershell_payload(command, None)
    } else {
        command.to_owned()
    }
}

pub(super) fn guard_posix_paths<'a>(
    command: &'a str,
    plan: &crate::sandbox_spawn::SpawnPlan,
    env: &std::collections::HashMap<String, String>,
) -> std::borrow::Cow<'a, str> {
    // A prepared task may have a different home than either AFT or the request.
    #[cfg(unix)]
    let home = plan
        .prepared_task()
        .and_then(|task| task.environment().get(std::ffi::OsStr::new("HOME")))
        .and_then(|home| home.to_str());
    #[cfg(not(unix))]
    let home = {
        let _ = plan;
        None
    };
    if let Some(home) = home.or_else(|| env.get("HOME").map(String::as_str)) {
        crate::bash_permissions::guard_empty_paths_with_home(command, Some(home))
    } else {
        crate::bash_permissions::guard_empty_paths(command)
    }
}

#[cfg(unix)]
pub(crate) fn pipeline_shell_kind(shell: &Path) -> Option<&'static str> {
    match shell.file_name().and_then(|name| name.to_str()) {
        Some("bash") => Some("bash"),
        Some("zsh") => Some("zsh"),
        _ => None,
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn oom_priority_marker(scratch: Option<&Path>, io_dir: &Path) -> std::path::PathBuf {
    scratch.unwrap_or(io_dir).join("oom-priority-failure")
}

#[cfg(target_os = "linux")]
static OOM_PRIORITY_FAILURES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[cfg(target_os = "linux")]
#[doc(hidden)]
pub fn oom_priority_failures() -> u64 {
    OOM_PRIORITY_FAILURES.load(std::sync::atomic::Ordering::Relaxed)
}

#[cfg(target_os = "linux")]
pub(crate) fn observe_oom_priority_failure(marker: &Path) {
    let Some(bytes) = aft_base::file_kind::read_head(marker, 16) else {
        return;
    };
    // Removing the marker claims it even when terminal publication is retried.
    if std::fs::remove_file(marker).is_err() {
        return;
    }
    let value = std::str::from_utf8(&bytes)
        .ok()
        .and_then(|value| value.trim().parse::<i32>().ok())
        .filter(|value| (-1000..=1000).contains(value));
    if OOM_PRIORITY_FAILURES.fetch_add(1, std::sync::atomic::Ordering::Relaxed) == 0 {
        crate::slog_warn!(
            "Linux agent shell OOM priority could not be raised to 1000; observed oom_score_adj={}",
            value
                .map(|value| value.to_string())
                .unwrap_or_else(|| "unreadable".into())
        );
    }
}

#[cfg(all(test, unix))]
#[path = "payload_wrapper_tests.rs"]
mod payload_wrapper_tests;

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    #[test]
    fn powershell_unix_command_line_wraps_only_powershell() {
        use super::{payload_wrapper_args, shell_command_text};
        use crate::bash_background::BashShell;
        use std::ffi::OsString;

        let command = "Write-Output 'hello'; exit 3";
        let text = shell_command_text(BashShell::Powershell, command);
        assert!(text.contains("$aftCommand = 'Write-Output ''hello''; exit 3';"));
        assert!(text.contains("Invoke-Expression $aftCommand |"));
        assert!(text.contains("finally { $aftOut.End() }"));
        let args = payload_wrapper_args([
            OsString::from("/usr/bin/pwsh"),
            OsString::from(&text),
            OsString::from("3"),
        ]);
        assert_eq!(&args[3..], &["/usr/bin/pwsh", text.as_str(), "3"]);
        assert_eq!(shell_command_text(BashShell::Bash, command), command);
    }

    #[cfg(unix)]
    #[test]
    fn powershell_unix_flushes_output_before_termination() {
        use super::shell_command_text;
        use crate::bash_background::BashShell;
        use std::process::{Command, Stdio};

        let Ok(pwsh) = which::which("pwsh") else {
            eprintln!("skipping PowerShell output test: pwsh is not installed");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("aft-object-fixture"), "").unwrap();
        for (ending, code, error) in [
            (
                "aft_missing_command_7961",
                1,
                Some("aft_missing_command_7961"),
            ),
            ("exit 3", 3, None),
            ("throw 'aft-throw-marker'", 1, Some("aft-throw-marker")),
            ("/bin/sh -c 'exit 7'", 7, None),
        ] {
            let script = format!("Get-Location; Get-ChildItem; Write-Output 'aft-here'; {ending}");
            let capture = tempfile::tempfile().unwrap();
            let status = Command::new(&pwsh)
                .args(["-c", &shell_command_text(BashShell::Powershell, &script)])
                .current_dir(dir.path())
                .stdout(Stdio::from(capture.try_clone().unwrap()))
                .stderr(Stdio::from(capture.try_clone().unwrap()))
                .status()
                .unwrap();
            use std::io::{Read, Seek};
            let mut capture = capture;
            capture.rewind().unwrap();
            let mut output = String::new();
            capture.read_to_string(&mut output).unwrap();
            assert_eq!(status.code(), Some(code), "{ending}: {output}");
            assert!(output.contains("aft-object-fixture"), "{ending}: {output}");
            let here = output.find("aft-here").expect("held output was lost");
            if let Some(error) = error {
                assert!(
                    here < output.find(error).expect("missing error"),
                    "{output}"
                );
            }
        }
    }

    #[cfg(target_os = "linux")]
    fn oom_priority_wrapper_output(
        wrapper: &str,
        shell: &str,
        command: &str,
        marker: &Path,
        enabled: bool,
    ) -> std::process::Output {
        // The exit marker normally uses fd 3; send it to a separate file here.
        let script = format!("exec 3>\"$8\"\n{wrapper}");
        std::process::Command::new("/bin/sh")
            .args([
                "-c",
                &script,
                "aft-wrapper-test",
                shell,
                command,
                "3",
                "",
                "",
                "",
            ])
            .arg(if enabled { marker } else { Path::new("") })
            .arg(marker.with_extension("exit"))
            .output()
            .unwrap()
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_oom_priority_wrapper_preserves_output_exit_and_pipeline_status() {
        let root = tempfile::tempdir().unwrap();
        let marker = root.path().join("failure");
        let wrapper = std::str::from_utf8(PAYLOAD_WRAPPER).unwrap();
        // Omitting the marker disables only the OOM step, not the payload wrapper.
        for shell in ["/bin/sh", "/bin/bash"] {
            let command = "printf 'stdout\\000bytes\\n'; printf 'stderr\\n' >&2; exit 37";
            let before = oom_priority_wrapper_output(wrapper, shell, command, &marker, false);
            let after = oom_priority_wrapper_output(wrapper, shell, command, &marker, true);
            assert_eq!(after.stdout, b"stdout\0bytes\n");
            assert_eq!(before.stdout, after.stdout);
            assert_eq!(before.stderr, after.stderr);
            assert_eq!(before.status.code(), Some(37));
            assert_eq!(before.status, after.status);
        }
        let status = root.path().join("pipeline");
        let script = format!("exec 3>\"$8\"\n{wrapper}");
        let result = std::process::Command::new("/bin/sh")
            .args([
                "-c",
                &script,
                "aft-wrapper-test",
                "/bin/bash",
                "false | true",
                "3",
            ])
            .arg(&status)
            .args(["bash", ""])
            .arg(&marker)
            .arg(root.path().join("exit"))
            .output()
            .unwrap();
        assert!(result.status.success(), "{:?}", result.stderr);
        assert_eq!(std::fs::read_to_string(status).unwrap(), "1\n0\n");
        assert!(
            !marker.exists(),
            "successful adjustment must not write a failure marker"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_oom_priority_write_failure_runs_command_and_warns_once() {
        // The warning budget is process-wide; unrelated parallel tests must not
        // consume it before this forced-failure scenario runs.
        const CHILD: &str = "AFT_TEST_OOM_PRIORITY_FAILURE_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let result = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "bash_background::process::tests::linux_oom_priority_write_failure_runs_command_and_warns_once",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .output()
                .unwrap();
            assert!(result.status.success(), "{result:?}");
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let readback = root.path().join("readback");
        std::fs::write(&readback, "17\n").unwrap();
        let wrapper = std::str::from_utf8(PAYLOAD_WRAPPER)
            .unwrap()
            .replacen("/proc/self/oom_score_adj", "/dev/full", 1)
            .replace("/proc/self/oom_score_adj", readback.to_str().unwrap());
        assert_eq!(oom_priority_failures(), 0);
        let (_, logs) = crate::logging::capture_log_lines(|| {
            for i in 0..2 {
                let marker = root.path().join(format!("failure-{i}"));
                let result = oom_priority_wrapper_output(
                    &wrapper,
                    "/bin/sh",
                    "printf ran; exit 23",
                    &marker,
                    true,
                );
                assert_eq!(result.stdout, b"ran");
                assert_eq!(result.stderr, b"");
                assert_eq!(result.status.code(), Some(23));
                assert_eq!(std::fs::read_to_string(&marker).unwrap(), "17\n");
                observe_oom_priority_failure(&marker);
                observe_oom_priority_failure(&marker);
            }
        });
        assert_eq!(oom_priority_failures(), 2);
        let warnings: Vec<_> = logs
            .iter()
            .filter(|line| line.contains("Linux agent shell OOM priority"))
            .collect();
        assert_eq!(warnings.len(), 1, "{logs:?}");
        assert!(warnings[0].contains("WARN"));
        assert!(warnings[0].contains("oom_score_adj=17"));
    }

    #[cfg(unix)]
    use super::*;

    #[cfg(unix)]
    fn pipeline_shells() -> Vec<(&'static str, &'static str)> {
        let mut shells = vec![("/bin/bash", "bash")];
        if Path::new("/bin/zsh").is_file() {
            shells.push(("/bin/zsh", "zsh"));
        }
        shells
    }

    #[cfg(unix)]
    fn run_pipeline_payload(
        shell: &str,
        kind: &str,
        payload: &str,
        status_path: &Path,
        workdir: &Path,
    ) -> std::process::Output {
        use std::os::fd::AsRawFd;
        use std::process::Command;

        let exit_file = std::fs::File::create(workdir.join("exit")).unwrap();
        let failure_file = std::fs::File::create(workdir.join("failure")).unwrap();
        let mut command = Command::new("/bin/sh");
        command
            .args(payload_wrapper_args(
                [shell, payload, "3"].map(std::ffi::OsString::from),
            ))
            .arg(status_path)
            .arg(kind)
            .env(
                PAYLOAD_WRAPPER_ENV,
                std::str::from_utf8(PAYLOAD_WRAPPER).expect("wrapper is UTF-8"),
            )
            .current_dir(workdir);
        crate::sandbox_spawn::apply_marker_fd_allowlist(
            &mut command,
            exit_file.as_raw_fd(),
            failure_file.as_raw_fd(),
        )
        .unwrap();
        command.output().expect("run payload wrapper")
    }

    #[cfg(unix)]
    #[test]
    fn payload_wrapper_captures_bash_and_zsh_pipeline_statuses() {
        use std::os::unix::fs::MetadataExt;

        for (shell, kind) in pipeline_shells() {
            let temp = tempfile::tempdir().expect("create wrapper test directory");
            let exit_path = temp.path().join("exit");
            let status_path = temp.path().join("pipeline ' status");
            let status_file = std::fs::File::create(&status_path).expect("create status file");
            let original_status_inode = status_file.metadata().unwrap().ino();
            let result =
                run_pipeline_payload(shell, kind, "false | true", &status_path, temp.path());
            assert!(
                result.status.success(),
                "wrapper failed for {kind}: {result:?}"
            );
            assert_eq!(std::fs::read_to_string(&status_path).unwrap(), "1\n0\n");
            assert_ne!(
                std::fs::metadata(&status_path).unwrap().ino(),
                original_status_inode,
                "status must be published through an atomic rename"
            );
            assert_eq!(std::fs::read_to_string(&exit_path).unwrap(), "0");
        }
    }

    #[cfg(unix)]
    fn dir_entries(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[cfg(unix)]
    #[test]
    fn payload_status_ignores_shell_state() {
        // The command shares the shell that captures pipeline statuses, so any
        // variable or helper it can reach must not choose where the status is
        // written. The victim file must stay untouched and no stray files appear.
        for (shell, kind) in pipeline_shells() {
            let temp = tempfile::tempdir().unwrap();
            let victim = temp.path().join("victim");
            let v = victim.to_str().unwrap();
            let setups = [
                format!("__aft_pipeline_status='{v}'"),
                format!("export __aft_pipeline_status='{v}'"),
                format!("readonly __aft_pipeline_status='{v}'"),
                format!("typeset -g __aft_pipeline_status='{v}'"),
                format!("eval \"__aft_pipeline_status='{v}'\""),
                "__aft_pipeline_status=''".to_string(),
                "unset __aft_pipeline_status".to_string(),
                format!("__aft_status_tmp='{v}'"),
                format!("readonly __aft_status_tmp='{v}'"),
                "readonly __aft_status_tmp=''".to_string(),
                "unset __aft_status_tmp".to_string(),
                "readonly __aft_code=0 __aft_ps=''".to_string(),
                "mv() { return 1; }; rm() { return 1; }; printf() { return 1; }".to_string(),
            ];
            for setup in setups {
                let status = temp.path().join("pipeline");
                std::fs::write(&status, b"").unwrap();
                std::fs::write(&victim, b"keep").unwrap();
                let payload = format!("{setup}\nfalse | true");
                let result = run_pipeline_payload(shell, kind, &payload, &status, temp.path());
                assert!(result.status.success(), "{kind}: {setup}: {result:?}");
                assert_eq!(
                    std::fs::read_to_string(&status).unwrap(),
                    "1\n0\n",
                    "{kind}: {setup}"
                );
                assert_eq!(std::fs::read(&victim).unwrap(), b"keep", "{kind}: {setup}");
                assert_eq!(
                    dir_entries(temp.path()),
                    ["exit", "failure", "pipeline", "victim"],
                    "{kind}: {setup}"
                );
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn payload_status_rejects_malformed_or_missing_snapshot() {
        // The command runs in the shell that reports its statuses, so it can
        // corrupt or skip that report (here by shadowing the `builtin` helper,
        // or by replacing the shell). Nothing is published then and the exit
        // status stays authoritative. It could equally report well-formed but
        // false statuses, which would be published; what it cannot choose is
        // where the report is written.
        for (shell, kind) in pipeline_shells() {
            for (payload, code) in [
                ("builtin() { command printf 'evil\\n'; }\nfalse | true", 0),
                ("false | true\nexec /bin/sh -c 'exit 3'", 3),
            ] {
                let temp = tempfile::tempdir().unwrap();
                let status = temp.path().join("pipeline");
                std::fs::write(&status, b"").unwrap();
                let result = run_pipeline_payload(shell, kind, payload, &status, temp.path());
                assert_eq!(
                    result.status.code(),
                    Some(code),
                    "{kind}: {payload}: {result:?}"
                );
                assert_eq!(
                    std::fs::read_to_string(temp.path().join("exit")).unwrap(),
                    code.to_string()
                );
                assert!(
                    std::fs::read(&status).unwrap().is_empty(),
                    "{kind}: {payload}"
                );
                assert_eq!(
                    dir_entries(temp.path()),
                    ["exit", "failure", "pipeline"],
                    "{kind}: {payload}"
                );
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn payload_status_refuses_symlinked_status_paths() {
        for (shell, kind) in pipeline_shells() {
            // A status file that is a symlink is never written through or replaced.
            let temp = tempfile::tempdir().unwrap();
            let victim = temp.path().join("victim");
            std::fs::write(&victim, b"keep").unwrap();
            let status = temp.path().join("pipeline");
            std::os::unix::fs::symlink(&victim, &status).unwrap();
            let result = run_pipeline_payload(shell, kind, "false | true", &status, temp.path());
            assert!(result.status.success(), "{kind}: {result:?}");
            assert_eq!(std::fs::read(&victim).unwrap(), b"keep", "{kind}");
            assert!(std::fs::symlink_metadata(&status)
                .unwrap()
                .file_type()
                .is_symlink());

            // Nor is anything staged in a status directory reached through a symlink.
            let real_dir = temp.path().join("real");
            std::fs::create_dir(&real_dir).unwrap();
            let linked_dir = temp.path().join("linked");
            std::os::unix::fs::symlink(&real_dir, &linked_dir).unwrap();
            let result = run_pipeline_payload(
                shell,
                kind,
                "false | true",
                &linked_dir.join("pipeline"),
                temp.path(),
            );
            assert!(result.status.success(), "{kind}: {result:?}");
            assert!(dir_entries(&real_dir).is_empty(), "{kind}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn payload_bootstrap_eof_and_wrong_release_never_execute_command() {
        use std::io::Write;
        use std::os::fd::AsRawFd;
        use std::process::{Command, Stdio};
        for release in [None, Some(b"not-run\n".as_slice())] {
            let temp = tempfile::tempdir().unwrap();
            let exit_path = temp.path().join("exit");
            let exit = std::fs::File::create(&exit_path).unwrap();
            let failure = std::fs::File::create(temp.path().join("failure")).unwrap();
            let marker = temp.path().join("must-not-run");
            let payload = format!("printf ran > '{}'", marker.display());
            let mut command = Command::new("/bin/sh");
            command
                .args([
                    "-c",
                    std::str::from_utf8(PAYLOAD_WRAPPER).unwrap(),
                    "aft-payload-wrapper",
                    "/bin/sh",
                    &payload,
                    "3",
                    "",
                    "",
                    "wait-for-identity",
                ])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            crate::sandbox_spawn::apply_marker_fd_allowlist(
                &mut command,
                exit.as_raw_fd(),
                failure.as_raw_fd(),
            )
            .unwrap();
            let mut child = command.spawn().unwrap();
            let mut input = child.stdin.take().unwrap();
            if let Some(release) = release {
                input.write_all(release).unwrap();
            }
            drop(input);
            let output = child.wait_with_output().unwrap();
            assert_eq!(output.status.code(), Some(125));
            assert!(
                !marker.exists(),
                "bootstrap must not run user code without release"
            );
            assert_eq!(std::fs::read_to_string(exit_path).unwrap(), "-2147483648");
        }
    }

    #[cfg(unix)]
    #[test]
    fn payload_wrapper_keeps_control_fds_out_of_user_commands() {
        use std::os::fd::AsRawFd;
        use std::process::Command;

        // A pipeline-capturing shell keeps its status descriptor open while
        // the command runs: the statuses are written by an EXIT trap after the
        // command, and a shell cannot mark a descriptor close-on-exec, so the
        // command's children inherit it. The rule against stray descriptors
        // exists so a leaked pipe cannot hold a wait open; this one is a
        // handle to an unlinked regular file in the task's folder, which
        // cannot do that. Junk written to it fails the wrapper's validation,
        // and a command could write well-formed false statuses through it,
        // but it cannot choose where the wrapper publishes them. So in every
        // pipeline shell exactly one such regular-file descriptor is required,
        // never a pipe, and none at all without capture.
        let mut shells = vec![("/bin/sh", ""), ("/bin/bash", "bash")];
        if Path::new("/bin/zsh").is_file() {
            shells.push(("/bin/zsh", "zsh"));
        }
        for (shell, kind) in shells {
            for pipeline in [false, true] {
                if pipeline && kind.is_empty() {
                    continue;
                }
                let temp = tempfile::tempdir().unwrap();
                let exit_path = temp.path().join("exit");
                let status_path = temp.path().join("status");
                let exit = std::fs::File::create(&exit_path).unwrap();
                let failure = std::fs::File::create(temp.path().join("failure")).unwrap();
                let _status = std::fs::File::create(&status_path).unwrap();
                let probe = temp.path().join("probe");
                // A redirection probe would create Bash's own saved stderr fd
                // and falsely report it as an inherited control descriptor.
                crate::executable_cache::write_executable(&probe, "#!/bin/bash\nif [ ! -c /dev/fd/0 ] || IFS= read -r input; then\n  echo 'command stdin was not restored to /dev/null' >&2\n  exit 44\nfi\nif [ ! -e /dev/fd/1 ] || [ ! -e /dev/fd/2 ]; then\n  echo 'descriptor lookup cannot see open stdio' >&2\n  exit 43\nfi\nstatus_fd=\nfor fd in 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20; do\n  if [ -e \"/dev/fd/$fd\" ]; then\n    if [ -n \"$AFT_PROBE_EXPECT_STATUS_FD\" ] && [ -z \"$status_fd\" ] && [ -f \"/dev/fd/$fd\" ] && [ ! -p \"/dev/fd/$fd\" ] && [ ! -S \"/dev/fd/$fd\" ]; then\n      status_fd=$fd\n      continue\n    fi\n    echo \"leaked control fd $fd\" >&2\n    exit 42\n  fi\ndone\nif [ -n \"$AFT_PROBE_EXPECT_STATUS_FD\" ] && [ -z \"$status_fd\" ]; then\n  echo 'pipeline status descriptor not found' >&2\n  exit 45\nfi\nprintf clean\n".as_bytes()).unwrap();
                let payload = if pipeline {
                    format!("'{}' | cat", probe.display())
                } else {
                    format!("'{}'", probe.display())
                };
                let mut command = Command::new("/bin/sh");
                command.args([
                    "-c",
                    std::str::from_utf8(PAYLOAD_WRAPPER).unwrap(),
                    "aft-payload-wrapper",
                    shell,
                    &payload,
                    "3",
                    if pipeline {
                        status_path.to_str().unwrap()
                    } else {
                        ""
                    },
                    kind,
                    "wait-for-identity",
                ]);
                if pipeline {
                    command.env("AFT_PROBE_EXPECT_STATUS_FD", "1");
                } else {
                    command.env_remove("AFT_PROBE_EXPECT_STATUS_FD");
                }
                crate::sandbox_spawn::apply_marker_fd_allowlist(
                    &mut command,
                    exit.as_raw_fd(),
                    failure.as_raw_fd(),
                )
                .unwrap();
                use std::io::Write;
                use std::process::Stdio;
                command
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped());
                let mut child = command.spawn().unwrap();
                child.stdin.take().unwrap().write_all(b"run\n").unwrap();
                let output = child.wait_with_output().unwrap();
                assert!(
                    output.status.success(),
                    "{shell} pipeline={pipeline}: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
                assert_eq!(
                    output.stdout,
                    b"clean",
                    "{shell} pipeline={pipeline}: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
                assert_eq!(std::fs::read_to_string(&exit_path).unwrap(), "0");
                if pipeline {
                    assert_eq!(std::fs::read_to_string(&status_path).unwrap(), "0\n0\n");
                }
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn file_pipeline_capture_preserves_shell_pipeline_semantics() {
        use std::os::fd::AsRawFd;
        use std::process::{Command, Stdio};

        let mut shells = vec![("/bin/bash", "bash")];
        if Path::new("/bin/zsh").is_file() {
            shells.push(("/bin/zsh", "zsh"));
        }
        for (shell, kind) in shells {
            for payload in [
                "! false | true",
                "time true | cat",
                "printf '%s' \"$0:${1-unset}:$#\" | cat",
                "printf 'sample\\n' | { read value; trap 'printf \"%s\\n\" \"$value\"' EXIT; }",
            ] {
                // The uninstrumented shell is the reference for shell-specific
                // last-stage scope, pipeline negation, timing and positional args.
                let reference = Command::new(shell)
                    .args(["-c", payload])
                    .stdin(Stdio::null())
                    .output()
                    .unwrap();
                let temp = tempfile::tempdir().unwrap();
                let exit_path = temp.path().join("exit");
                let status_path = temp.path().join("pipeline-status");
                let exit = std::fs::File::create(&exit_path).unwrap();
                let failure = std::fs::File::create(temp.path().join("failure")).unwrap();
                let mut command = Command::new("/bin/sh");
                command.args([
                    "-c",
                    std::str::from_utf8(PAYLOAD_WRAPPER).unwrap(),
                    "aft-payload-wrapper",
                    shell,
                    payload,
                    "3",
                    status_path.to_str().unwrap(),
                    kind,
                ]);
                crate::sandbox_spawn::apply_marker_fd_allowlist(
                    &mut command,
                    exit.as_raw_fd(),
                    failure.as_raw_fd(),
                )
                .unwrap();
                let captured = command.stdin(Stdio::null()).output().unwrap();
                assert_eq!(
                    captured.status.code(),
                    reference.status.code(),
                    "{shell}: {payload}"
                );
                assert_eq!(captured.stdout, reference.stdout, "{shell}: {payload}");
                // zsh runs a pipeline's last stage in the main shell, so the
                // last case's EXIT trap replaces the one the wrapper sets to
                // record statuses. The command's trap wins (its output is
                // compared above) and nothing is published; bash runs that
                // stage in a subshell and still publishes.
                let command_replaces_status_trap = kind == "zsh" && payload.contains("trap");
                if status_path.is_file() == command_replaces_status_trap {
                    // Passes on developer Macs and the macOS build server but
                    // failed once on a GitHub-hosted macOS runner, so name what
                    // the payload shell sees there.
                    let probe = Command::new(shell)
                        .args([
                            "-c",
                            "builtin trap -p EXIT; echo \"trap_rc=$? pid=$$ child_ppid=$(exec /bin/sh -c 'echo $PPID')\"",
                        ])
                        .stdin(Stdio::null())
                        .output()
                        .unwrap();
                    let env_names: Vec<String> = std::env::vars_os()
                        .filter_map(|(name, _)| name.into_string().ok())
                        .filter(|name| name.contains("BASH") || name.contains("ENV"))
                        .collect();
                    panic!(
                        "{shell}: {payload}: published={} expected={}; wrapper stderr={:?}; probe stdout={:?} stderr={:?}; env names={env_names:?}",
                        status_path.is_file(),
                        !command_replaces_status_trap,
                        String::from_utf8_lossy(&captured.stderr),
                        String::from_utf8_lossy(&probe.stdout),
                        String::from_utf8_lossy(&probe.stderr),
                    );
                }
                assert_eq!(
                    std::fs::read_to_string(exit_path).unwrap(),
                    reference.status.code().unwrap().to_string()
                );
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn non_pty_child_starts_as_its_own_session_and_process_group_leader() {
        use std::process::Command;

        let mut command = Command::new("/bin/sh");
        command.args(["-c", "sleep 30"]);
        start_new_session(&mut command);
        let mut child = command.spawn().expect("spawn isolated child");
        let pid = child.id() as libc::pid_t;

        assert_eq!(unsafe { libc::getsid(pid) }, pid);
        assert_eq!(unsafe { libc::getpgid(pid) }, pid);

        terminate_process(&mut child);
        let _ = child.wait();
    }

    /// Regression: when the process-group LEADER exits during the SIGTERM grace
    /// window, `terminate_pgid` must still SIGKILL the rest of the group. A
    /// TERM-ignoring descendant (the wrapper-shell / CLI-spawns-child orphan
    /// class) used to survive because the old code returned the instant the
    /// leader was reaped, skipping the group SIGKILL.
    #[cfg(unix)]
    #[test]
    fn terminate_pgid_kills_term_ignoring_descendant_after_leader_exits() {
        use std::os::unix::process::CommandExt;

        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("desc.pid");
        let ready = dir.path().join("ready");

        // Leader becomes its own process-group leader (setsid → pgid == pid).
        // It backgrounds a descendant shell that ignores SIGTERM, signals
        // readiness (so the trap is definitely installed before we terminate),
        // then sleeps. The leader waits for readiness and exits — so by the time
        // we call terminate_pgid, the leader is gone and only SIGKILL can reap
        // the descendant.
        let script = format!(
            "sh -c \"trap '' TERM; echo \\$$ > '{pid}'; touch '{ready}'; sleep 30\" & \
             {}; exit 0",
            crate::test_gate::gate(&format!("'{}'", ready.display()), "sleep 0.02"),
            pid = pidfile.display(),
            ready = ready.display(),
        );
        let mut leader = unsafe {
            std::process::Command::new("/bin/sh")
                .args(["-c", &script])
                .pre_exec(|| {
                    libc::setsid();
                    Ok(())
                })
                .spawn()
                .expect("spawn leader")
        };
        let pgid = leader.id() as i32;

        // Wait for the descendant to be ready (trap installed + pid written).
        let start = Instant::now();
        while !ready.exists() && start.elapsed() < Duration::from_secs(5) {
            thread::sleep(Duration::from_millis(20));
        }
        let desc_pid: u32 = std::fs::read_to_string(&pidfile)
            .expect("descendant pid file")
            .trim()
            .parse()
            .expect("parse descendant pid");
        assert!(is_process_alive(desc_pid), "descendant should be alive");

        let stopping = Instant::now();
        terminate_pgid(pgid, Some(&mut leader));
        assert!(
            stopping.elapsed() >= TERMINATE_GRACE,
            "an ignoring descendant must receive the whole grace period"
        );

        // The TERM-ignoring descendant must be gone (SIGKILL'd via the group).
        let start = Instant::now();
        while is_process_alive(desc_pid) && start.elapsed() < Duration::from_secs(5) {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(
            !is_process_alive(desc_pid),
            "TERM-ignoring descendant must be SIGKILLed when the group is terminated"
        );
    }

    #[cfg(unix)]
    fn termination_wrapper(command: &str, root: &Path) -> Child {
        let wrapper = std::str::from_utf8(PAYLOAD_WRAPPER).unwrap();
        let script = format!("exec 3>\"$8\"\n{wrapper}");
        let mut command_builder = std::process::Command::new("/bin/sh");
        command_builder
            .args([
                "-c",
                &script,
                "aft-termination-test",
                "/bin/sh",
                command,
                "3",
                "",
                "",
                "",
                "",
            ])
            .arg(root.join("exit"))
            .current_dir(root)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        start_new_session(&mut command_builder);
        command_builder.spawn().unwrap()
    }

    #[cfg(unix)]
    fn wait_for_termination_file(path: &Path) {
        let started = Instant::now();
        while !path.exists() && started.elapsed() < Duration::from_secs(10) {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(path.exists(), "command did not create {}", path.display());
    }

    #[cfg(unix)]
    #[test]
    fn terminate_pgid_allows_term_cleanup_after_wrapper_exits() {
        let root = tempfile::tempdir().unwrap();
        let mut child = termination_wrapper(
            "trap 'sleep 0.3; echo cleaned > marker; exit 0' TERM; touch ready; while :; do sleep 0.05; done",
            root.path(),
        );
        wait_for_termination_file(&root.path().join("ready"));
        let stopping = Instant::now();
        terminate_process(&mut child);
        assert!(
            root.path().join("marker").exists(),
            "TERM cleanup was killed early"
        );
        assert!(stopping.elapsed() >= Duration::from_millis(300));
        assert!(
            stopping.elapsed() < TERMINATE_GRACE,
            "a group containing only exited processes must not use the entire grace period"
        );
        child.wait().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn terminate_pgid_gives_term_ignoring_command_full_grace() {
        use std::os::unix::process::ExitStatusExt;

        let root = tempfile::tempdir().unwrap();
        let mut command = std::process::Command::new("/bin/sh");
        command
            .args(["-c", "trap '' TERM; touch ready; while :; do sleep 1; done"])
            .current_dir(root.path());
        start_new_session(&mut command);
        let mut child = command.spawn().unwrap();
        wait_for_termination_file(&root.path().join("ready"));
        let stopping = Instant::now();
        terminate_process(&mut child);
        assert!(stopping.elapsed() >= TERMINATE_GRACE);
        assert!(stopping.elapsed() < Duration::from_secs(15));
        assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGKILL));
    }

    #[cfg(unix)]
    #[test]
    fn terminate_pgid_lsp_leader_grace_ends_when_leader_exits() {
        let root = tempfile::tempdir().unwrap();
        let mut child = termination_wrapper(
            "trap '' TERM; echo $$ > pid; touch ready; exec sleep 30",
            root.path(),
        );
        wait_for_termination_file(&root.path().join("ready"));
        let descendant: u32 = std::fs::read_to_string(root.path().join("pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let stopping = Instant::now();
        crate::lsp::client::kill_lsp_child_group(&mut child);
        assert!(
            stopping.elapsed() < TERMINATE_GRACE,
            "LSP cleanup must not wait for a descendant after its leader exits"
        );
        let killed = Instant::now();
        while is_process_alive(descendant) && killed.elapsed() < Duration::from_secs(10) {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            !is_process_alive(descendant),
            "LSP cleanup must still kill descendants"
        );
    }
}
