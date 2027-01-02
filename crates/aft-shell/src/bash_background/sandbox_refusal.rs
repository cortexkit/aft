//! AFT's lines about a command that ran in its sandbox.
//!
//! The system doesn't tell AFT what the sandbox refused, so the only evidence
//! can come from the paths the command names or the diagnostics it prints.
//! Each cause needs its own evidence. A login program's explanation takes
//! precedence over a note about the login path.

use super::app_launch_block;
use super::buffer::{BgBuffer, StreamKind};
use super::closed_login::{self, EscapeAdvice, MissedLogin};
use super::persistence::PersistedTask;
use super::saved_key_write;

mod linux_namespace;
pub(super) mod windows_changes;
mod windows_msys;
pub use linux_namespace::LinuxNamespaceRefusal;
pub use windows_changes::WindowsChangeRefusal;
pub use windows_msys::WindowsMsysRefusal;

/// How much of the captured output is searched, half at each end.
const SEARCHED_BYTES: usize = 1024 * 1024;

/// How far the sandbox launcher could confine a command on Linux. Everything
/// is unknown on other systems, and when AFT restarted since the launch.
#[derive(Clone, Debug, Default)]
pub(crate) struct Enforced {
    /// Whether bubblewrap hid files and session services from the command.
    pub(crate) mounts: Option<bool>,
    /// The files and folders that should have been closed and stayed readable.
    pub(crate) open_reads: Vec<String>,
    /// Whether a part of the launcher makes the command's connections, and so stays in
    /// the command's process group. False if AFT doesn't know.
    pub(crate) makes_connections: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
enum MacosProgram {
    Ps,
    Top,
}

impl MacosProgram {
    fn from_path(path: &str) -> Option<Self> {
        match path {
            "/bin/ps" => Some(Self::Ps),
            "/usr/bin/top" => Some(Self::Top),
            _ => None,
        }
    }

    fn path(self) -> &'static str {
        match self {
            Self::Ps => "/bin/ps",
            Self::Top => "/usr/bin/top",
        }
    }
}

/// A macOS shell could not start a system executable in the sandbox.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct MacosExecRefusal {
    program: MacosProgram,
    can_ask: bool,
}

impl MacosExecRefusal {
    fn find(buffer: &BgBuffer, can_ask: bool) -> Option<Self> {
        // A terminal screen mixes stdout and stderr. It cannot establish that
        // this was a shell diagnostic rather than ordinary output.
        buffer.stderr_path()?;
        let stderr = buffer.read_stream_bounded(StreamKind::Stderr, SEARCHED_BYTES);
        // A cut could turn part of a longer message into an apparent match.
        if stderr.truncated {
            return None;
        }
        let program = stderr.text.lines().find_map(denied_macos_program)?;
        Some(Self { program, can_ask })
    }

    fn notice(self) -> String {
        let mut line = format!("The sandbox can't start {} on macOS.", self.program.path());
        if self.can_ask {
            line.push_str(" Ask to run this command outside the sandbox.");
        }
        line
    }
}

fn denied_macos_program(line: &str) -> Option<MacosProgram> {
    let bourne_error = |error: &str| {
        error
            .strip_suffix(": Operation not permitted")
            .and_then(MacosProgram::from_path)
    };
    if let Some(program) = bourne_error(line) {
        return Some(program);
    }

    let (shell, rest) = line.split_once(':')?;
    let shell = if shell.starts_with('/') {
        shell.rsplit('/').next()?
    } else {
        shell
    };
    let (line_number, error) = match shell {
        "bash" | "sh" => match rest.strip_prefix(" line ") {
            Some(numbered) => numbered.split_once(": ")?,
            None => return bourne_error(rest.strip_prefix(' ')?),
        },
        "zsh" => rest.split_once(": ")?,
        _ => return None,
    };
    if line_number.is_empty() || !line_number.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    if shell == "zsh" {
        MacosProgram::from_path(error.strip_prefix("operation not permitted: ")?)
    } else {
        bourne_error(error)
    }
}

/// What the sandbox kept from a command that has just ended.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Found {
    pub(super) app_launch: bool,
    pub(super) login: Option<MissedLogin>,
    pub(super) saved_key_write: bool,
    pub(super) macos_exec_refusal: Option<MacosExecRefusal>,
    pub(super) windows_change_refusal: Option<WindowsChangeRefusal>,
    pub(super) windows_msys_refusal: Option<WindowsMsysRefusal>,
    pub(super) linux_namespace_refusal: Option<LinuxNamespaceRefusal>,
}

impl Found {
    /// Search the output of a command that exited with `exit_code`.
    pub(super) fn search(
        metadata: &PersistedTask,
        exit_code: Option<i64>,
        buffer: &BgBuffer,
        enforced: &Enforced,
    ) -> Self {
        Self::search_on_host(metadata, exit_code, buffer, enforced, cfg!(windows))
    }

    pub(super) fn search_on_host(
        metadata: &PersistedTask,
        exit_code: Option<i64>,
        buffer: &BgBuffer,
        enforced: &Enforced,
        windows: bool,
    ) -> Self {
        let app_launch = app_launch_block::applies(metadata, enforced.mounts);
        let login = metadata.closed_logins.is_some();
        let paths = metadata
            .closed_logins
            .as_ref()
            .is_some_and(|closed| closed.places.is_some());
        let saved_key_write = metadata.sandbox_saved_key_raised;
        let failed = exit_code.is_some_and(|code| code != 0);
        let confined = metadata.sandbox_native && metadata.app_launch_denied;
        let macos_exec = cfg!(target_os = "macos") && confined;
        let windows_msys = windows && confined;
        let windows_changes = (windows && confined)
            .then_some(metadata.windows_change_scope.as_ref())
            .flatten();
        let linux_namespace = cfg!(target_os = "linux")
            && !windows
            && metadata.sandbox_native
            && enforced.mounts == Some(true);
        if exit_code.is_none()
            || metadata.remote.is_some()
            || !(paths
                || windows_msys
                || windows_changes.is_some()
                || saved_key_write
                || failed && (app_launch || login || macos_exec || linux_namespace))
        {
            return Self::default();
        }
        #[cfg(unix)]
        if exit_code == Some(i64::from(super::process::BOOTSTRAP_ABORTED_MARKER)) {
            return Self::default();
        }
        if failed
            && metadata.sandbox_native
            && buffer
                .task_paths()
                .is_some_and(super::persistence::sandbox_marker_present)
        {
            return Self::default();
        }
        let can_ask = EscapeAdvice::for_task(metadata).has_argument();
        // The exact crash line is proof enough. A chain such as
        // `git commit; git log` ends well although the commit crashed.
        if windows_msys {
            if let Some(refusal) = WindowsMsysRefusal::find(buffer, can_ask, SEARCHED_BYTES) {
                // Git can report another error after its shell crashes. Explain
                // the observed crash rather than infer a second cause.
                return Self {
                    windows_msys_refusal: Some(refusal),
                    ..Self::default()
                };
            }
        }
        if !failed && !paths && !saved_key_write && windows_changes.is_none() {
            return Self::default();
        }
        let output = buffer
            .read_combined_head_tail(SEARCHED_BYTES, SEARCHED_BYTES / 2, SEARCHED_BYTES / 2)
            .text;
        let lines = lines(&output);
        Self {
            app_launch: failed && app_launch && app_launch_block::shown(&lines),
            login: (failed && login)
                .then(|| {
                    closed_login::find_program_floor(metadata, &lines, enforced)
                        .or_else(|| closed_login::find(metadata, &lines, enforced))
                })
                .flatten()
                .or_else(|| closed_login::find_place(metadata, &lines, enforced, failed)),
            // A script can go on after a refused write and still end well. Why
            // the write was refused is the same then.
            saved_key_write: saved_key_write && saved_key_write::shown(&lines),
            macos_exec_refusal: (failed && macos_exec)
                .then(|| MacosExecRefusal::find(buffer, can_ask))
                .flatten(),
            windows_change_refusal: windows_changes
                .and_then(|scope| scope.find(&lines, can_ask))
                .map(|refusal| {
                    refusal.mask_path(
                        !metadata.output_withheld
                            && metadata.completion_has_secret_placeholders == Some(false)
                            && metadata.completion_has_env_secrets == Some(false),
                    )
                }),
            windows_msys_refusal: None,
            // These diagnostics can also describe a host limit. Don't infer
            // why a command stopped from a line in a chain that succeeded.
            linux_namespace_refusal: (failed && linux_namespace)
                .then(|| LinuxNamespaceRefusal::find(buffer, metadata, can_ask, SEARCHED_BYTES))
                .flatten(),
        }
    }

    pub(super) fn save(&self, metadata: &mut PersistedTask) {
        metadata.app_launch_blocked = self.app_launch;
        metadata.missed_login.clone_from(&self.login);
        metadata.saved_key_write_refused = self.saved_key_write;
        metadata.macos_exec_refusal = self.macos_exec_refusal;
        metadata
            .windows_change_refusal
            .clone_from(&self.windows_change_refusal);
        metadata.windows_msys_refusal = self.windows_msys_refusal;
        metadata
            .linux_namespace_refusal
            .clone_from(&self.linux_namespace_refusal);
    }
}

/// Search the output of a task that has just ended and keep the outcome in its
/// record.
pub(super) fn record(metadata: &mut PersistedTask, buffer: &BgBuffer, enforced: &Enforced) {
    Found::search(metadata, metadata.exit_code, buffer, enforced).save(metadata);
}

/// Add the lines for what was found below a command's output and above its
/// list trailer.
#[allow(clippy::too_many_arguments)]
pub fn append_notices(
    output: &mut String,
    app_launch_blocked: bool,
    escape_advice: EscapeAdvice,
    missed_login: Option<&MissedLogin>,
    saved_key_write_refused: bool,
    macos_exec_refusal: Option<MacosExecRefusal>,
    windows_change_refusal: Option<&WindowsChangeRefusal>,
    windows_msys_refusal: Option<WindowsMsysRefusal>,
    linux_namespace_refusal: Option<&LinuxNamespaceRefusal>,
    secret_restart_notice_at: Option<u64>,
    trailer: Option<&str>,
) {
    use crate::local_secret::refusal::append_ending_line;
    if app_launch_blocked {
        append_ending_line(output, &app_launch_block::notice(escape_advice), trailer);
    }
    if let Some(missed) = missed_login {
        append_ending_line(output, &missed.notice(), trailer);
    }
    if saved_key_write_refused {
        append_ending_line(output, saved_key_write::NOTICE, trailer);
    }
    if let Some(refusal) = macos_exec_refusal {
        append_ending_line(output, &refusal.notice(), trailer);
    }
    if let Some(refusal) = windows_change_refusal {
        let line = refusal.notice();
        if !output.lines().any(|existing| existing == line) {
            append_ending_line(output, &line, trailer);
        }
    }
    if let Some(refusal) = windows_msys_refusal {
        append_ending_line(output, &refusal.notice(), trailer);
    }
    if let Some(refusal) = linux_namespace_refusal {
        append_ending_line(output, &refusal.notice(), trailer);
    }
    if let Some(at) = secret_restart_notice_at {
        append_ending_line(output, &super::notice_text::secret_restart(at), trailer);
    }
}

/// The output's lines as a terminal shows them.
pub(super) fn lines(output: &str) -> Vec<String> {
    crate::compress::generic::strip_ansi(output)
        .lines()
        .map(|line| line.trim_end().to_owned())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn macos_exec_refusal_matches_only_the_system_executable_diagnostics() {
        for (error, expected) in [
            ("/bin/ps: Operation not permitted", Some(MacosProgram::Ps)),
            (
                "sh: /bin/ps: Operation not permitted",
                Some(MacosProgram::Ps),
            ),
            (
                "/bin/bash: line 12: /usr/bin/top: Operation not permitted",
                Some(MacosProgram::Top),
            ),
            (
                "zsh:1: operation not permitted: /bin/ps",
                Some(MacosProgram::Ps),
            ),
            ("touch: /bin/ps: Operation not permitted", None),
            ("/bin/ls: Operation not permitted", None),
            ("/tmp/bin/ps: Operation not permitted", None),
            ("/bin/ps: Permission denied", None),
            ("bash: line x: /bin/ps: Operation not permitted", None),
            ("/bin/ps: Operation not permitted (while reading)", None),
        ] {
            assert_eq!(denied_macos_program(error), expected, "{error}");
        }
    }
}
