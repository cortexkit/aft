use super::*;
use crate::bash_background::persistence::{TaskArtifact, TaskIoHandles};
use crate::process_spawn::CommandExt as _;
use serde::{Deserialize, Serialize};
use std::io::{self, Write};
use std::os::windows::process::CommandExt;
use std::process::{Child, ChildStdin, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

const NO_WINDOW: u32 = 0x0800_0000;
const NEW_PROCESS_GROUP: u32 = 0x0000_0200;
const BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
pub(super) enum ShellKind {
    Posix,
    Cmd,
    PowerShell,
}

struct Invocation {
    command: String,
    cwd: PathBuf,
    shell_path: PathBuf,
    kind: ShellKind,
    environment: ChildEnvironment,
    sent: AtomicBool,
}

#[derive(Clone)]
pub struct VerifiedInvocation(Arc<Invocation>);

impl std::fmt::Debug for VerifiedInvocation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VerifiedInvocation").finish_non_exhaustive()
    }
}

impl PartialEq for VerifiedInvocation {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for VerifiedInvocation {}

impl VerifiedInvocation {
    pub(super) fn new(attempt: &HostEscalationAttempt, kind: ShellKind, command: &str) -> Self {
        Self(Arc::new(Invocation {
            command: command.to_owned(),
            cwd: attempt.cwd.clone(),
            shell_path: attempt.shell_path.clone(),
            kind,
            environment: attempt.environment.clone(),
            sent: AtomicBool::new(false),
        }))
    }

    pub(crate) fn environment(&self) -> &ChildEnvironment {
        &self.0.environment
    }

    pub(crate) fn send(
        &self,
        pipe: ChildStdin,
        exit: &Path,
        env: &HashMap<String, String>,
    ) -> io::Result<()> {
        let invocation = &self.0;
        if invocation.sent.swap(true, Ordering::AcqRel) {
            return Err(io::Error::other(EscalationRefusal::Consumed.class()));
        }
        let mut environment = invocation.environment.clone();
        if let Some(ticket) = memory_only_ticket(env) {
            environment.insert(
                crate::gh_shim_paths::GH_SHIM_TICKET_ENV.into(),
                ticket.into(),
            );
        }
        serde_json::to_writer(
            pipe,
            &Payload {
                command: invocation.command.clone(),
                cwd: invocation.cwd.clone(),
                shell_path: invocation.shell_path.clone(),
                kind: invocation.kind,
                environment: environment.into_iter().collect(),
                exit: exit.to_path_buf(),
            },
        )
        .map_err(io::Error::other)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Payload {
    command: String,
    cwd: PathBuf,
    shell_path: PathBuf,
    kind: ShellKind,
    environment: Vec<(OsString, OsString)>,
    exit: PathBuf,
}

pub(crate) fn spawn_supervisor(handles: &TaskIoHandles, extra_flags: u32) -> io::Result<Child> {
    let executable = std::env::current_exe()?;
    // The verified invocation goes over the supervisor's private inherited
    // pipe, never through a path the shell could reopen after verification.
    // EOF seals the one payload and, with a memory cap, also releases startup
    // only after the registry has attached the supervisor to its Job Object.
    let start = |flags| {
        Command::new(&executable)
            .args(["sandbox-launch", "--host-stdin"])
            .creation_flags(flags)
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::from(handles.clone_file(TaskArtifact::Stdout)?))
            .stderr(Stdio::from(handles.clone_file(TaskArtifact::Stderr)?))
            .spawn_locked()
    };
    let flags = NO_WINDOW | NEW_PROCESS_GROUP | extra_flags;
    start(flags | BREAKAWAY_FROM_JOB).or_else(|error| {
        if error.raw_os_error() == Some(5) {
            start(flags)
        } else {
            Err(error)
        }
    })
}

/// Internal entry point for the pipe-fed host supervisor. The shell inherits
/// the supervisor's process restrictions (if any); it never requests breakaway.
pub fn run_from_stdin() -> io::Result<i32> {
    let payload: Payload = serde_json::from_reader(io::stdin().lock()).map_err(io::Error::other)?;
    if !payload.shell_path.is_absolute() || !payload.cwd.is_absolute() {
        return Err(io::Error::from(io::ErrorKind::InvalidInput));
    }
    let mut command = Command::new(&payload.shell_path);
    command
        .current_dir(&payload.cwd)
        .env_clear()
        .envs(payload.environment)
        .stdin(Stdio::null())
        .creation_flags(NO_WINDOW);
    match payload.kind {
        ShellKind::Posix => {
            let script = crate::bash_permissions::guard_empty_paths(&payload.command);
            command.arg("-c").arg(script.as_ref());
        }
        ShellKind::Cmd => {
            // cmd does not use C-runtime argument quoting. /S removes just
            // the enclosing quotes and leaves its command parser the raw text.
            command
                .args(["/D", "/S", "/C"])
                .raw_arg(format!("\"{}\"", payload.command));
        }
        ShellKind::PowerShell => {
            use base64::Engine as _;
            let script = crate::windows_shell::powershell_payload(&payload.command, None);
            let encoded = base64::engine::general_purpose::STANDARD.encode(
                script
                    .encode_utf16()
                    .flat_map(u16::to_le_bytes)
                    .collect::<Vec<_>>(),
            );
            command
                .args([
                    "-NoLogo",
                    "-NoProfile",
                    "-NonInteractive",
                    "-ExecutionPolicy",
                    "Bypass",
                    "-EncodedCommand",
                ])
                .arg(encoded);
        }
    }
    let mut child = command.spawn_locked()?;
    let code = match child.wait() {
        Ok(status) => status.code().unwrap_or(1),
        Err(error) => {
            tracing::warn!(error = %error, "could not wait for the approved host shell");
            return Ok(1);
        }
    };
    let marker = payload.exit.with_extension("host.tmp");
    let publish = || -> io::Result<()> {
        std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&marker)?
            .write_all(code.to_string().as_bytes())?;
        std::fs::rename(marker, payload.exit)
    };
    if let Err(error) = publish() {
        tracing::warn!(error = %error, "could not record the approved host shell exit");
    }
    Ok(code)
}
