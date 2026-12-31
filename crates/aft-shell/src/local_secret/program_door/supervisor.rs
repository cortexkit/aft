use super::super::helper::Connection;
use super::client::FORWARDED;
use super::results::{ResultSlot, StartOutcome, StartResult, Visibility};
use super::{
    check_directory, shown_call, Descriptors, End, OutsideEnvironment, ProgramIdentity, Reply,
    Start, Stop,
};
use crate::process_spawn::CommandExt as _;
use aft_db::db::door_grants::Pin;
use aft_github::gh_shim::live_owners::{DoorOwners, DOOR_OWNERS_CHANGED};
use serde::{Deserialize, Serialize};
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub const SUPERVISOR_ARG: &str = "__program-door-supervisor";
/// The supervisor's answer once it holds its own copies of the descriptors.
/// The later outcome bytes on the same socket are 1 and 2.
const DESCRIPTORS_RECEIVED: u8 = 3;
const BOOTSTRAP_TIMEOUT: Duration = Duration::from_secs(5);
const DISCONNECT_GRACE: Duration = Duration::from_secs(2);

#[derive(Serialize, Deserialize)]
struct Call {
    program: String,
    arguments: Vec<OsString>,
    cwd: OsString,
    executable: ProgramIdentity,
    environment: Vec<(OsString, OsString)>,
    shown: String,
    gh_owners: Option<DoorOwners>,
    result: Option<ResultSlot>,
}

/// Keep the text shown for approval, the authorized executable's identity and
/// the working directory together. Replacing the executable while approval is
/// pending must not authorize the replacement.
pub struct PreparedStart {
    call: Call,
    descriptors: Descriptors,
    omitted: Vec<OsString>,
    result_storage: Option<std::sync::Arc<PathBuf>>,
    visibility: Visibility,
}

impl PreparedStart {
    pub fn new(
        start: Start,
        executable: ProgramIdentity,
        environment: OutsideEnvironment,
    ) -> Result<Self, Stop> {
        check_directory(
            start.request.program(),
            start.request.working_directory(),
            start.descriptors.working_directory.as_fd(),
        )?;
        let shown = shown_call(&start.request, environment.assignments())
            .map_err(|error| error.reason(&start.request))?;
        let omitted = environment.omitted().to_vec();
        Ok(Self {
            call: Call {
                program: start.request.program().to_owned(),
                arguments: start.request.arguments().map(OsString::from).collect(),
                cwd: start.request.working_directory().as_os_str().to_owned(),
                executable,
                environment: environment.values.into_iter().collect(),
                shown,
                gh_owners: start.gh_owners,
                result: None,
            },
            descriptors: start.descriptors,
            omitted,
            result_storage: start.target.map(|target| target.result_storage),
            visibility: Visibility::OutsideSandbox,
        })
    }

    pub(super) fn sudo_arguments(mut self, non_interactive: bool, open: bool) -> Self {
        // Change only the execution argv, not the text approved by the person.
        self.call.arguments.insert(0, "-k".into());
        if non_interactive {
            self.call.arguments.insert(1, "-n".into());
        }
        if open {
            self.visibility = Visibility::Open;
        }
        self
    }

    pub fn shown_call(&self) -> &str {
        &self.call.shown
    }
    pub fn program(&self) -> &str {
        &self.call.program
    }
    pub fn omitted(&self) -> &[OsString] {
        &self.omitted
    }

    pub(crate) fn prepare_result(&mut self, task: &str, start: &str) -> io::Result<StartResult> {
        let storage = self
            .result_storage
            .as_ref()
            .ok_or(io::ErrorKind::NotFound)?;
        let slot = ResultSlot::new(storage, task, start, self.visibility)?;
        self.call.result = Some(slot);
        Ok(StartResult {
            task_id: task.into(),
            start_id: start.into(),
            shown_call: self.call.shown.clone(),
            visibility: self.visibility,
            outcome: StartOutcome::OutcomeUnknown,
            input_warning: None,
        })
    }

    /// Path shown on the Always offer. Launchers may use this spelling to
    /// choose a program, so it need not be the path the pin resolves to.
    pub fn found_path(&self) -> &Path {
        Path::new(&self.call.executable.found_path)
    }

    /// Capture the approval pin from the decision, not from disk after the card.
    /// What a saved approval remembers. None when the program has no checksum,
    /// because a changed program could then not be told from the approved one.
    pub fn grant_pin(&self) -> Option<Pin> {
        Some(Pin {
            name: self.call.program.clone(),
            resolved_path: self.call.executable.resolved_path.clone(),
            sha256: self.call.executable.sha256?,
            file: self.call.executable.file.clone(),
        })
    }

    pub(crate) fn stage(self, connection: &Connection, command: Command) -> io::Result<Staged> {
        let client = connection
            .duplicate_door_stream()
            .map_err(|_| io::ErrorKind::PermissionDenied)?;
        self.stage_stream(client, command)
    }

    fn stage_stream(mut self, client: UnixStream, mut command: Command) -> io::Result<Staged> {
        let (owner, supervisor) = UnixStream::pair()?;
        owner.set_read_timeout(Some(BOOTSTRAP_TIMEOUT))?;
        owner.set_write_timeout(Some(BOOTSTRAP_TIMEOUT))?;
        command
            .stdin(Stdio::from(OwnedFd::from(supervisor)))
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut staged = Staged {
            child: Some(command.spawn_locked()?),
            control: owner,
            pid: 0,
        };
        let mut pid = [0; 4];
        staged.control.read_exact(&mut pid)?;
        staged.pid = u32::from_be_bytes(pid);
        if staged.pid != staged.child.as_ref().unwrap().id() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let Descriptors {
            stdin,
            stdout,
            stderr,
            working_directory,
        } = self.descriptors;
        super::wire::send_first(
            &staged.control,
            1,
            &[
                client.as_fd(),
                stdin.as_fd(),
                stdout.as_fd(),
                stderr.as_fd(),
                working_directory.as_fd(),
            ],
        )?;
        // macOS can break a socket that is closed here before the other process
        // has received it. Keep these copies until the supervisor has its own.
        let mut received = [0];
        staged.control.read_exact(&mut received)?;
        if received != [DESCRIPTORS_RECEIVED] {
            return Err(io::ErrorKind::InvalidData.into());
        }
        drop((client, stdin, stdout, stderr, working_directory));
        if let Some(owners) = &mut self.call.gh_owners {
            owners.check_daemon_view();
        }
        let payload = serde_json::to_vec(&self.call)?;
        let length = u32::try_from(payload.len()).map_err(|_| io::ErrorKind::FileTooLarge)?;
        staged.control.write_all(&length.to_be_bytes())?;
        staged.control.write_all(&payload)?;
        Ok(staged)
    }
}

#[cfg(test)]
#[path = "supervisor_tests.rs"]
mod tests;

pub(crate) struct Staged {
    child: Option<Child>,
    control: UnixStream,
    pub(crate) pid: u32,
}

impl Staged {
    pub(crate) fn receipt(&self) -> io::Result<Receipt> {
        Ok(Receipt {
            socket: self.control.try_clone()?,
            outcome: Mutex::new(None),
        })
    }

    pub(crate) fn release(&mut self, notices: Vec<String>) -> io::Result<()> {
        // A complete, nonempty reply releases the gate. EOF or any partial
        // write leaves the supervisor unable to start the program.
        let reply = super::wire::reply_frame(&Reply::Started {
            shown_call: None,
            notices,
        })
        .map_err(|_| io::ErrorKind::InvalidData)?;
        self.control.write_all(&reply)
    }

    pub(crate) fn reap(
        mut self,
        observe_start: impl FnOnce() + Send + 'static,
        ended: impl FnOnce(Option<ExitStatus>) + Send + 'static,
    ) {
        let mut child = self.child.take().unwrap();
        drop(self);
        std::thread::spawn(move || {
            observe_start();
            ended(child.wait().ok());
        });
    }
}

/// A terminal reply and the reaper can both observe the same byte. Neither
/// needs to wait for the other, and the sandbox's client never gets this socket.
pub(crate) struct Receipt {
    socket: UnixStream,
    outcome: Mutex<Option<StartOutcome>>,
}

impl Receipt {
    pub(crate) fn wait_for_outcome(&self) -> StartOutcome {
        loop {
            if let Some(outcome) = self.outcome() {
                return outcome;
            }
            // Readers only peek at the byte, so they cannot drain readiness
            // between the check and an unlocked wait.
            if wait_readable(&self.socket).is_err() {
                return StartOutcome::OutcomeUnknown;
            }
        }
    }

    pub(crate) fn outcome(&self) -> Option<StartOutcome> {
        let mut outcome = self.outcome.lock().unwrap_or_else(|e| e.into_inner());
        if outcome.is_some() {
            return *outcome;
        }
        let mut byte = 0u8;
        loop {
            // SAFETY: the live socket is owned by this receipt, and byte holds
            // one writable byte. Don't change the shared descriptor's flags.
            let n = unsafe {
                libc::recv(
                    self.socket.as_raw_fd(),
                    (&mut byte as *mut u8).cast(),
                    1,
                    libc::MSG_DONTWAIT | libc::MSG_PEEK,
                )
            };
            *outcome = match (n, byte) {
                (1, 1) => Some(StartOutcome::Executed),
                (1, 2) => Some(StartOutcome::ApprovedNotExecuted),
                (-1, _) => match io::Error::last_os_error().kind() {
                    io::ErrorKind::Interrupted => continue,
                    io::ErrorKind::WouldBlock => None,
                    _ => Some(StartOutcome::OutcomeUnknown),
                },
                _ => Some(StartOutcome::OutcomeUnknown),
            };
            return *outcome;
        }
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        if let Some(child) = &mut self.child {
            let _ = self.control.shutdown(std::net::Shutdown::Both);
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Invoked before application startup. The anonymous bootstrap socket is the
/// only input; neither a file path for the payload nor an env override selects it.
pub fn run_supervisor() -> i32 {
    match supervise_from_stdin() {
        Ok(()) => 0,
        Err(_) => 126,
    }
}

fn supervise_from_stdin() -> io::Result<()> {
    // SAFETY: this entry point runs in the supervisor process before launching
    // any child. A fresh session detaches it from the caller's terminal/PGID.
    if unsafe { libc::setsid() } == -1 {
        return Err(io::Error::last_os_error());
    }
    let mut control = UnixStream::from(io::stdin().as_fd().try_clone_to_owned()?);
    control.write_all(&std::process::id().to_be_bytes())?;
    let mut marker = [0];
    let received = loop {
        match super::super::ancillary::receive(control.as_raw_fd(), &mut marker) {
            Ok(received) => break received,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => wait_readable(&control)?,
            Err(error) => return Err(error),
        }
    };
    if received.truncated || received.bytes != 1 || marker != [1] {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let [client, stdin, stdout, stderr, cwd]: [OwnedFd; 5] = received
        .descriptors
        .try_into()
        .map_err(|_| io::ErrorKind::InvalidData)?;
    control.write_all(&[DESCRIPTORS_RECEIVED])?;
    let mut size = [0; 4];
    control.read_exact(&mut size)?;
    let length = u32::from_be_bytes(size);
    let mut data = Vec::new();
    (&mut control)
        .take(u64::from(length))
        .read_to_end(&mut data)?;
    if data.len() != length as usize {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    let call: Call = serde_json::from_slice(&data)?;
    let Reply::Started { notices, .. } = super::read_reply(&control)? else {
        return Err(io::ErrorKind::InvalidData.into());
    };
    supervise(
        UnixStream::from(client),
        control,
        call,
        notices,
        Descriptors {
            stdin,
            stdout,
            stderr,
            working_directory: cwd,
        },
    )
}

fn wait_readable(control: &UnixStream) -> io::Result<()> {
    let mut event = libc::pollfd {
        fd: control.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: event is one writable pollfd. Either data or peer closure wakes the wait.
    if unsafe { libc::poll(&mut event, 1, -1) } < 0 {
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
    Ok(())
}

fn supervise(
    mut client: UnixStream,
    mut control: UnixStream,
    call: Call,
    notices: Vec<String>,
    descriptors: Descriptors,
) -> io::Result<()> {
    let mut checkpoint = |outcome| {
        if let Some(slot) = &call.result {
            let _ = slot.write(&call.shown, outcome);
        }
        // File evidence is for recovery only. The daemon that handed us this
        // start learns the outcome on its private socket, before the client.
        let byte = if outcome == StartOutcome::Executed {
            1
        } else {
            2
        };
        let _ = control.write_all(&[byte]);
    };
    client.set_nonblocking(true)?;
    if !client_alive(&client) {
        checkpoint(StartOutcome::ApprovedNotExecuted);
        return Ok(());
    }
    let cwd = match check_directory(
        &call.program,
        Path::new(&call.cwd),
        descriptors.working_directory.as_fd(),
    ) {
        Ok(cwd) => cwd,
        Err(reason) => {
            checkpoint(StartOutcome::ApprovedNotExecuted);
            return reply(&mut client, Reply::Refused { reason });
        }
    };
    for signal in FORWARDED {
        // SAFETY: the supervisor stays alive to wait when it signals its group.
        unsafe {
            libc::signal(signal, libc::SIG_IGN);
        }
    }
    let mut program = Command::new(&call.executable.found_path);
    program
        .args(&call.arguments)
        .env_clear()
        .envs(call.environment)
        .stdin(Stdio::from(descriptors.stdin))
        .stdout(Stdio::from(descriptors.stdout))
        .stderr(Stdio::from(descriptors.stderr));
    use_directory_and_signals(&mut program, cwd);
    if !call.executable.matches_current() {
        checkpoint(StartOutcome::ApprovedNotExecuted);
        return reply(&mut client, Reply::Refused { reason: Stop::Line {
            line: format!("`{}` changed after the person was asked, so it didn't start. Start it again to ask again.", call.program),
        }});
    }
    if !client_alive(&client) {
        checkpoint(StartOutcome::ApprovedNotExecuted);
        return Ok(());
    }
    if call.gh_owners.is_some_and(|owners| !owners.is_current()) {
        checkpoint(StartOutcome::ApprovedNotExecuted);
        return reply(
            &mut client,
            Reply::Refused {
                reason: Stop::Line {
                    line: DOOR_OWNERS_CHANGED.into(),
                },
            },
        );
    }
    let mut child = match program.spawn_locked() {
        Ok(child) => child,
        Err(_) => {
            checkpoint(StartOutcome::ApprovedNotExecuted);
            return reply(
                &mut client,
                Reply::Refused {
                    reason: Stop::Protocol,
                },
            );
        }
    };
    // Send launch evidence before the shim can exit and the shell can finish.
    checkpoint(StartOutcome::Executed);
    if reply(
        &mut client,
        Reply::Started {
            shown_call: Some(call.shown),
            notices,
        },
    )
    .is_err()
    {
        terminate_disconnected(&mut child);
        return Ok(());
    }
    loop {
        if let Some(status) = child.try_wait()? {
            let result = if let Some(signal) = status.signal() {
                End::Signal { signal }
            } else {
                End::Exit {
                    code: status.code().unwrap_or(126),
                }
            };
            return reply(&mut client, Reply::Ended { result });
        }
        let mut event = libc::pollfd {
            fd: client.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: event is one writable pollfd; the wait also bounds exit latency.
        if unsafe { libc::poll(&mut event, 1, 25) } <= 0 {
            continue;
        }
        let mut signals = [0_u8; 64];
        match client.read(&mut signals) {
            Ok(0) => break,
            Ok(length) => {
                for &signal in &signals[..length] {
                    if FORWARDED.contains(&i32::from(signal)) {
                        signal_group(i32::from(signal));
                    }
                }
                if event.revents & libc::POLLHUP != 0 {
                    break;
                }
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) =>
            {
                continue
            }
            Err(_) => break,
        }
    }
    terminate_disconnected(&mut child);
    Ok(())
}

fn use_directory_and_signals(program: &mut Command, cwd: File) {
    #[cfg(target_os = "linux")]
    let supervisor = std::process::id() as libc::pid_t;
    // SAFETY: the child performs only async-signal-safe operations before exec.
    unsafe {
        program.pre_exec(move || {
            #[cfg(target_os = "linux")]
            {
                if libc::prctl(
                    libc::PR_SET_PDEATHSIG,
                    libc::SIGKILL as libc::c_ulong,
                    0 as libc::c_ulong,
                    0 as libc::c_ulong,
                    0 as libc::c_ulong,
                ) < 0
                {
                    return Err(io::Error::last_os_error());
                }
                // The supervisor may have exited after fork but before prctl installed the signal.
                if libc::getppid() != supervisor {
                    return Err(io::Error::from_raw_os_error(libc::ECHILD));
                }
            }
            for signal in FORWARDED {
                libc::signal(signal, libc::SIG_DFL);
            }
            if libc::fchdir(cwd.as_raw_fd()) == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

fn client_alive(client: &UnixStream) -> bool {
    let mut status = libc::pollfd {
        fd: client.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // Ignore any signals already queued by the client, but not a hangup/error.
    // SAFETY: status describes exactly one pollfd.
    (unsafe { libc::poll(&mut status, 1, 0) }) >= 0
        && status.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) == 0
}

pub(super) fn reply(client: &mut UnixStream, reply: Reply) -> io::Result<()> {
    let frame = super::wire::reply_frame(&reply).map_err(|_| io::ErrorKind::InvalidData)?;
    client.write_all(&frame)
}

fn signal_group(signal: i32) {
    // SAFETY: the supervisor created and still leads this process group.
    unsafe {
        libc::killpg(std::process::id() as i32, signal);
    }
}

fn terminate_disconnected(child: &mut Child) {
    signal_group(libc::SIGTERM);
    let own = std::process::id();
    let deadline = Instant::now() + DISCONNECT_GRACE;
    while Instant::now() < deadline {
        if child.try_wait().is_ok_and(|status| status.is_some())
            && aft_base::process::process_group_identities(own as i32)
                .is_ok_and(|members| members.iter().all(|member| member.pid == own))
        {
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    signal_group(libc::SIGKILL);
}
