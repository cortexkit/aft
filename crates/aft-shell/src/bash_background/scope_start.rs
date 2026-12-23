//! What a start through `systemd-run --scope` needs besides its arguments, and
//! what a failed one leaves behind.
//!
//! `systemd-run` finds the user's systemd manager through two variables of the
//! login session. A command with an isolated environment has neither, so the
//! launcher gets the daemon's values and hands the command its own environment
//! back ([`ManagerSession`]).
//!
//! `systemd-run` also shares the command's output. If it fails, its error is
//! written where the command's output belongs, although the command never ran
//! ([`CaptureMarks`]).

use super::persistence::{TaskArtifact, TaskIoHandles};
use crate::sandbox_spawn::{isolated_environment_for_plan, SpawnPlan};
use std::{
    collections::HashMap,
    ffi::{OsStr, OsString},
    fs::File,
    io::{self, Seek, SeekFrom},
    path::{Path, PathBuf},
};

/// The variables that tell a client where the user's systemd manager listens.
pub(super) const SESSION_KEYS: [&str; 2] = ["XDG_RUNTIME_DIR", "DBUS_SESSION_BUS_ADDRESS"];

/// `systemd-run` sets this variable for the command it starts, whatever its own
/// environment holds, so an isolated environment always has to be restored.
const INVOCATION_KEY: &str = "INVOCATION_ID";

/// Room for the launcher's own error in the log.
const MAX_LOGGED_OUTPUT: usize = 4096;

struct SessionVariable {
    name: &'static str,
    daemon: Option<OsString>,
    command: Option<OsString>,
}

/// The variables of the command's isolated environment that a start through
/// `systemd-run` would change: the session variables whose value differs from
/// the daemon's, and [`INVOCATION_KEY`]. Empty for a command that inherits the
/// daemon's environment.
#[derive(Default)]
pub(super) struct ManagerSession(Vec<SessionVariable>);

impl ManagerSession {
    pub(super) fn for_plan(plan: &SpawnPlan, request: &HashMap<String, String>) -> Self {
        let Some(command) = isolated_environment_for_plan(plan, request) else {
            return Self::default();
        };
        Self(
            SESSION_KEYS
                .into_iter()
                .chain([INVOCATION_KEY])
                .map(|name| SessionVariable {
                    name,
                    daemon: std::env::var_os(name),
                    command: command.get(OsStr::new(name)).cloned(),
                })
                .filter(|variable| {
                    variable.name == INVOCATION_KEY || variable.daemon != variable.command
                })
                .collect(),
        )
    }

    /// The values `systemd-run` must be started with. `None` means that the
    /// variable must be absent.
    pub(super) fn launcher_variables(
        &self,
    ) -> impl Iterator<Item = (&'static str, Option<&OsStr>)> {
        self.0
            .iter()
            .map(|variable| (variable.name, variable.daemon.as_deref()))
    }

    /// Put `env` in front of the command so that it starts with the values of
    /// its own environment. `systemd-run` and `env` both replace themselves, so
    /// no process of the command keeps the daemon's values in its environment.
    /// A shell in this place could add variables; `env` changes only what it
    /// is told to.
    pub(super) fn with_command_environment(
        &self,
        program: &Path,
        args: Vec<OsString>,
    ) -> (PathBuf, Vec<OsString>) {
        if self.0.is_empty() {
            return (program.to_owned(), args);
        }
        let mut wrapped = Vec::new();
        for variable in self.0.iter().filter(|variable| variable.command.is_none()) {
            wrapped.extend(["-u".into(), variable.name.into()]);
        }
        for variable in &self.0 {
            if let Some(value) = &variable.command {
                let mut assignment = OsString::from(variable.name);
                assignment.push("=");
                assignment.push(value);
                wrapped.push(assignment);
            }
        }
        wrapped.push(program.into());
        wrapped.extend(args);
        ("/usr/bin/env".into(), wrapped)
    }
}

/// Where a piped task's captures ended before a start through `systemd-run`.
#[derive(Default)]
pub(super) struct CaptureMarks(Vec<(File, u64)>);

impl CaptureMarks {
    pub(super) fn take(handles: &TaskIoHandles) -> io::Result<Self> {
        [TaskArtifact::Stdout, TaskArtifact::Stderr]
            .into_iter()
            .map(|artifact| {
                let file = handles.clone_file(artifact)?;
                let end = file.metadata()?.len();
                Ok((file, end))
            })
            .collect::<io::Result<_>>()
            .map(Self)
    }

    /// Cut the captures back to the marks and return the start of what was
    /// removed. The command must not have run, and nothing may still write.
    pub(super) fn rewind(&self) -> String {
        let mut removed = Vec::new();
        for (file, end) in &self.0 {
            if let Err(error) = rewind_file(file, *end, &mut removed) {
                crate::slog_warn!("could not remove a failed task scope start's output: {error}");
            }
        }
        String::from_utf8_lossy(&removed).trim().to_owned()
    }
}

fn rewind_file(mut file: &File, end: u64, removed: &mut Vec<u8>) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    let mut bytes = [0; MAX_LOGGED_OUTPUT];
    // What the launcher said is only logged. Cut the file even if it is
    // unreadable.
    let read = file.read_at(&mut bytes, end).unwrap_or(0);
    removed.extend_from_slice(&bytes[..read]);
    file.set_len(end)?;
    // The next start inherits this offset. Left past the end, it would make
    // the command's first write leave a hole of NUL bytes.
    file.seek(SeekFrom::Start(end)).map(|_| ())
}

/// What a launcher that ended wrote to its terminal. No reader has started, so
/// it is still waiting there and is lost to the capture when AFT closes it.
#[cfg(target_os = "linux")]
pub(super) fn unread_terminal_output(terminal: std::os::fd::RawFd) -> String {
    let mut output = Vec::new();
    let mut bytes = [0_u8; 1024];
    while output.len() < MAX_LOGGED_OUTPUT {
        let mut ready = libc::pollfd {
            fd: terminal,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `ready` is one valid pollfd, and `bytes` is writable for its
        // whole length. Polling first keeps the read from blocking.
        let read = unsafe {
            if libc::poll(&mut ready, 1, 0) != 1 || ready.revents & libc::POLLIN == 0 {
                break;
            }
            libc::read(terminal, bytes.as_mut_ptr().cast(), bytes.len())
        };
        match usize::try_from(read) {
            Ok(read) if read > 0 => output.extend_from_slice(&bytes[..read]),
            _ => break,
        }
    }
    String::from_utf8_lossy(&output).trim().to_owned()
}
