//! AFT's lines about a command that ran in its sandbox.
//!
//! The system doesn't tell AFT what the sandbox refused, so the only evidence
//! can come from the paths the command names or the diagnostics it prints.
//! Each cause needs its own evidence. A login program's explanation takes
//! precedence over a note about the login path.

use super::app_launch_block;
use super::buffer::BgBuffer;
use super::closed_login::{self, MissedLogin};
use super::persistence::PersistedTask;
use super::saved_key_write;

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

/// What the sandbox kept from a command that has just ended.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Found {
    pub(super) app_launch: bool,
    pub(super) login: Option<MissedLogin>,
    pub(super) saved_key_write: bool,
}

impl Found {
    /// Search the output of a command that exited with `exit_code`.
    pub(super) fn search(
        metadata: &PersistedTask,
        exit_code: Option<i64>,
        buffer: &BgBuffer,
        enforced: &Enforced,
    ) -> Self {
        let app_launch = app_launch_block::applies(metadata, enforced.mounts);
        let login = metadata.closed_logins.is_some();
        let paths = metadata
            .closed_logins
            .as_ref()
            .is_some_and(|closed| closed.places.is_some());
        let saved_key_write = metadata.sandbox_confines_saved_keys;
        let failed = exit_code.is_some_and(|code| code != 0);
        if exit_code.is_none()
            || metadata.remote.is_some()
            || !(paths || failed && (app_launch || login || saved_key_write))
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
        let output = buffer
            .read_combined_head_tail(SEARCHED_BYTES, SEARCHED_BYTES / 2, SEARCHED_BYTES / 2)
            .text;
        let lines = lines(&output);
        Self {
            app_launch: failed && app_launch && app_launch_block::shown(&lines),
            login: (failed && login)
                .then(|| closed_login::find(metadata, &lines, enforced))
                .flatten()
                .or_else(|| closed_login::find_place(metadata, &lines, enforced, failed)),
            saved_key_write: failed && saved_key_write && saved_key_write::shown(&lines),
        }
    }

    pub(super) fn save(&self, metadata: &mut PersistedTask) {
        metadata.app_launch_blocked = self.app_launch;
        metadata.missed_login.clone_from(&self.login);
        metadata.saved_key_write_refused = self.saved_key_write;
    }
}

/// Search the output of a task that has just ended and keep the outcome in its
/// record.
pub(super) fn record(metadata: &mut PersistedTask, buffer: &BgBuffer, enforced: &Enforced) {
    Found::search(metadata, metadata.exit_code, buffer, enforced).save(metadata);
}

/// Add the lines for what was found below a command's output and above its
/// list trailer.
pub fn append_notices(
    output: &mut String,
    app_launch_blocked: bool,
    missed_login: Option<&MissedLogin>,
    saved_key_write_refused: bool,
    trailer: Option<&str>,
) {
    use crate::local_secret::refusal::append_ending_line;
    if app_launch_blocked {
        append_ending_line(output, app_launch_block::NOTICE, trailer);
    }
    if let Some(missed) = missed_login {
        append_ending_line(output, &missed.notice(), trailer);
    }
    if saved_key_write_refused {
        append_ending_line(output, saved_key_write::NOTICE, trailer);
    }
}

/// The output's lines as a terminal shows them.
pub(super) fn lines(output: &str) -> Vec<String> {
    crate::compress::generic::strip_ansi(output)
        .lines()
        .map(|line| line.trim_end().to_owned())
        .collect()
}
