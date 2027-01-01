#[cfg(target_os = "macos")]
use std::ffi::OsStr;
#[cfg(unix)]
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Write};
#[cfg(unix)]
use std::net::{SocketAddr, TcpStream};
#[cfg(unix)]
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
#[cfg(any(target_os = "macos", test))]
use std::process::ExitCode;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[cfg(target_os = "macos")]
use super::super::child;
use super::super::platform;
use super::pixels::Raster;
use crate::scans::{quality, ScanDiagnostic, ScanMetrics, ScanPage};

#[cfg(any(target_os = "linux", windows))]
use super::{PortablePaths, ScanUnavailable};

pub const ENTRY_ARG: &str = "--aft-scan-recogniser";
const READY: [u8; 4] = *b"AFTR";
const MAX_REPLY: usize = 2 << 20;

#[derive(Clone, Copy)]
pub(in crate::process) enum Ended {
    #[cfg(unix)]
    Signal(i32),
    Exit(i32),
    TimedOut,
    NoReply,
    Disabled,
    #[cfg(any(target_os = "linux", windows))]
    Unavailable(ScanUnavailable),
}

impl std::fmt::Display for Ended {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match *self {
            #[cfg(unix)]
            Self::Signal(signal) => write!(out, "ended by signal {signal}"),
            Self::Exit(code) => write!(out, "exited with status {code}"),
            Self::TimedOut => out.write_str("did not answer before the deadline"),
            Self::NoReply => out.write_str("did not return a valid reply"),
            Self::Disabled => out.write_str("stopped after two unsuccessful runs"),
            #[cfg(any(target_os = "linux", windows))]
            Self::Unavailable(reason) => out.write_str(reason.message()),
        }
    }
}

#[derive(Default)]
pub(in crate::process) struct Supervisor {
    reader: Option<Recogniser>,
    deaths: u8,
}

impl Supervisor {
    pub fn disabled(&self) -> bool {
        self.deaths >= 2
    }

    pub fn retire(&mut self) {
        self.reader = None;
    }

    pub fn read(
        &mut self,
        root: &Path,
        background: bool,
        #[cfg(any(target_os = "linux", windows))] paths: impl FnOnce() -> Result<
            Option<PortablePaths>,
            ScanUnavailable,
        >,
        pixels: Raster,
        keep_running: impl Fn() -> bool,
    ) -> Result<Option<ScanPage>, Ended> {
        if self.disabled() {
            return Err(Ended::Disabled);
        }
        if self
            .reader
            .as_mut()
            .is_some_and(|reader| !reader.serves(root, background))
        {
            self.retire();
        }
        let deadline;
        if self.reader.is_none() {
            #[cfg(any(target_os = "linux", windows))]
            let Some(paths) = paths().map_err(Ended::Unavailable)?
            else {
                return Ok(None);
            };
            deadline = Instant::now() + Duration::from_secs(90);
            #[cfg(any(target_os = "linux", windows))]
            let started = Recogniser::start(root, background, &paths, deadline, &keep_running);
            #[cfg(target_os = "macos")]
            let started = Recogniser::start(root, background, deadline, &keep_running);
            match started {
                Ok(reader) => self.reader = Some(reader),
                Err(_) if !keep_running() => return Ok(None),
                Err(_) => {
                    self.deaths += 1;
                    return Err(Ended::NoReply);
                }
            }
        } else {
            deadline = Instant::now() + Duration::from_secs(15);
        }
        match self
            .reader
            .as_mut()
            .unwrap()
            .read(pixels, deadline, &keep_running)
        {
            Ok(Some(page)) => {
                self.deaths = 0;
                if matches!(page, ScanPage::Failed(ScanDiagnostic::Paddle(_))) {
                    // This page can stay unreadable, but don't leave the next
                    // one in a runtime whose previous inference ran out of room.
                    self.retire();
                }
                Ok(Some(page))
            }
            Ok(None) => {
                self.retire();
                Ok(None)
            }
            Err(error) => {
                self.retire();
                if !keep_running() {
                    return Ok(None);
                }
                self.deaths += 1;
                Err(error)
            }
        }
    }
}

pub(in crate::process) struct Recogniser {
    root: PathBuf,
    background: bool,
    child: Child,
    #[cfg(all(feature = "test-support", target_os = "linux"))]
    reaped_for_measurement: bool,
    #[cfg(windows)]
    job: Option<std::os::windows::io::OwnedHandle>,
    sender: Option<mpsc::Sender<Transfer>>,
    pipe: Option<JoinHandle<()>>,
}

struct Transfer {
    pixels: Raster,
    answer: mpsc::Sender<io::Result<Reply>>,
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(super) enum Reply {
    Unreadable,
    Failed(ScanDiagnostic),
    Rejected(ScanMetrics),
    Observation(quality::Observation),
    Oriented {
        observation: quality::Observation,
        turns: u8,
        partial: bool,
    },
}

pub(super) fn selection_reply(selection: Option<(u8, quality::Selected)>) -> Reply {
    match selection {
        Some((turns, quality::Selected::Accepted(observation))) => Reply::Oriented {
            observation,
            turns,
            partial: false,
        },
        #[cfg(any(target_os = "linux", windows))]
        Some((turns, quality::Selected::Partial(observation))) => Reply::Oriented {
            observation,
            turns,
            partial: true,
        },
        Some((turns, quality::Selected::Rejected(mut metrics))) => {
            metrics.turns = Some(turns);
            Reply::Rejected(metrics)
        }
        None => Reply::Unreadable,
    }
}

impl Recogniser {
    pub fn start(
        root: &Path,
        background: bool,
        #[cfg(any(target_os = "linux", windows))] paths: &PortablePaths,
        deadline: Instant,
        keep_running: impl Fn() -> bool,
    ) -> io::Result<Self> {
        #[cfg(target_os = "macos")]
        let (mut command, _listener) = super::macos::recogniser_command(root)?;
        #[cfg(any(target_os = "linux", windows))]
        let (mut command, _listener) =
            super::portable::recogniser_command(&aft_base::pinned_executable::path()?, paths)?;
        command.stderr(Stdio::null());
        Self::start_command(root, background, command, deadline, keep_running)
    }

    pub(super) fn start_command(
        root: &Path,
        background: bool,
        mut command: Command,
        deadline: Instant,
        keep_running: impl Fn() -> bool,
    ) -> io::Result<Self> {
        command.stdin(Stdio::piped()).stdout(Stdio::piped());
        let parent = std::process::id().to_string();
        let priority = if background { "idle" } else { "open" };
        #[cfg(not(test))]
        command.arg(ENTRY_ARG).arg(parent).arg(priority);
        #[cfg(test)]
        command
            .args([
                "--exact",
                "process::scan::recogniser::tests::fixture",
                "--nocapture",
            ])
            .env("AFT_TEST_SCAN_PARENT", parent)
            .env("AFT_TEST_SCAN_PRIORITY", priority)
            .stderr(Stdio::inherit());
        platform::configure(&mut command);
        let child = aft_base::process_spawn::with_spawn_lock(|held| held.spawn(&mut command))?;
        let mut reader = Self {
            root: root.into(),
            background,
            child,
            #[cfg(all(feature = "test-support", target_os = "linux"))]
            reaped_for_measurement: false,
            #[cfg(windows)]
            job: None,
            sender: None,
            pipe: None,
        };
        #[cfg(windows)]
        {
            reader.job = Some(platform::attach_job(&reader.child)?);
        }
        let input = reader.child.stdin.take().ok_or_else(failed)?;
        let output = reader.child.stdout.take().ok_or_else(failed)?;
        let (sender, queue) = mpsc::channel();
        let (ready, proof_reply) = mpsc::channel();
        reader.sender = Some(sender);
        reader.pipe = Some(
            thread::Builder::new()
                .name("scan-pipes".into())
                .spawn(move || transfer(input, output, queue, ready))?,
        );
        match reader.wait(proof_reply, deadline, keep_running) {
            Ok(Some(())) => {}
            Ok(None) => return Err(failed()),
            Err(error) if error.kind() == io::ErrorKind::TimedOut => return Err(error),
            Err(_) => return Err(io::Error::other(reader.exit_reason().to_string())),
        }
        Ok(reader)
    }

    #[cfg(all(feature = "test-support", target_os = "linux"))]
    pub(super) fn peak_bytes(mut self) -> Option<u64> {
        // A runner's /proc can show a different set of process IDs. Reap only
        // this child to get its own peak resident-set size from the kernel.
        self.sender = None;
        let _ = self.child.kill();
        let pid = self.child.id() as libc::pid_t;
        let mut usage = std::mem::MaybeUninit::<libc::rusage>::uninit();
        loop {
            let result = unsafe { libc::wait4(pid, std::ptr::null_mut(), 0, usage.as_mut_ptr()) };
            if result == pid {
                self.reaped_for_measurement = true;
                let peak_kib = unsafe { usage.assume_init() }.ru_maxrss;
                return u64::try_from(peak_kib).ok()?.checked_mul(1024);
            }
            if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                return None;
            }
        }
    }

    #[cfg(all(feature = "test-support", windows))]
    pub(super) fn peak_bytes(self) -> Option<u64> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::JobObjects::*;
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        let result = unsafe {
            QueryInformationJobObject(
                self.job.as_ref()?.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                (&raw mut limits).cast(),
                std::mem::size_of_val(&limits) as u32,
                std::ptr::null_mut(),
            )
        };
        (result != 0).then_some(limits.PeakProcessMemoryUsed as u64)
    }

    pub fn serves(&mut self, root: &Path, background: bool) -> bool {
        self.root == root
            && self.background == background
            && matches!(self.child.try_wait(), Ok(None))
    }

    pub fn read(
        &mut self,
        pixels: Raster,
        deadline: Instant,
        keep_running: impl Fn() -> bool,
    ) -> Result<Option<ScanPage>, Ended> {
        let (answer, response) = mpsc::channel();
        if self
            .sender
            .as_ref()
            .is_none_or(|sender| sender.send(Transfer { pixels, answer }).is_err())
        {
            return Err(self.exit_reason());
        }
        match self.wait(response, deadline, keep_running) {
            Ok(reply) => Ok(reply.map(page)),
            Err(error) if error.kind() == io::ErrorKind::TimedOut => Err(Ended::TimedOut),
            Err(_) => Err(self.exit_reason()),
        }
    }

    fn exit_reason(&mut self) -> Ended {
        // A reader can see the pipe close just before the kernel publishes
        // the exit status. Check briefly without waiting on a live process.
        let limit = Instant::now() + Duration::from_millis(50);
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => {
                    #[cfg(unix)]
                    if let Some(signal) = status.signal() {
                        return Ended::Signal(signal);
                    }
                    return Ended::Exit(status.code().unwrap_or(1));
                }
                Ok(None) if Instant::now() < limit => thread::sleep(Duration::from_millis(2)),
                _ => return Ended::NoReply,
            }
        }
    }

    fn wait<T>(
        &self,
        rx: mpsc::Receiver<io::Result<T>>,
        deadline: Instant,
        keep_running: impl Fn() -> bool,
    ) -> io::Result<Option<T>> {
        loop {
            if !keep_running() {
                return Ok(None);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(io::ErrorKind::TimedOut.into());
            }
            let result = rx.recv_timeout(left.min(Duration::from_millis(20)));
            #[cfg(target_os = "macos")]
            if !platform::memory_within_limit(&self.child) {
                return Err(failed());
            }
            match result {
                Ok(answer) => return answer.map(Some),
                Err(mpsc::RecvTimeoutError::Disconnected) => return Err(failed()),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
    }
}

impl Drop for Recogniser {
    fn drop(&mut self) {
        self.sender = None;
        #[cfg(not(all(feature = "test-support", target_os = "linux")))]
        let reaped = false;
        #[cfg(all(feature = "test-support", target_os = "linux"))]
        let reaped = self.reaped_for_measurement;
        if !reaped {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        if let Some(pipe) = self.pipe.take() {
            let _ = pipe.join();
        }
    }
}

fn failed() -> io::Error {
    io::Error::other("scan recogniser did not answer")
}

fn transfer(
    mut input: ChildStdin,
    output: ChildStdout,
    jobs: mpsc::Receiver<Transfer>,
    ready: mpsc::Sender<io::Result<()>>,
) {
    let mut output = BufReader::new(output);
    #[cfg(test)]
    if super::super::tests::skip_test_harness(&mut output).is_err() {
        let _ = ready.send(Err(failed()));
        return;
    }
    #[cfg(windows)]
    if input.write_all(&[1]).and_then(|()| input.flush()).is_err() {
        let _ = ready.send(Err(failed()));
        return;
    }
    let mut hello = [0; 4];
    let verified = output.read_exact(&mut hello).is_ok() && hello == READY;
    let _ = ready.send(if verified { Ok(()) } else { Err(failed()) });
    if !verified {
        return;
    }
    while let Ok(Transfer { pixels, answer }) = jobs.recv() {
        let result = pixels
            .write(&mut input)
            .and_then(|()| input.flush())
            .and_then(|()| read_reply(&mut output));
        let keep = result.is_ok();
        let _ = answer.send(result);
        if !keep {
            break;
        }
    }
}

fn write_reply(out: &mut impl Write, reply: Reply) -> io::Result<()> {
    let body = serde_json::to_vec(&reply).map_err(|_| failed())?;
    if body.len() > MAX_REPLY {
        return Err(failed());
    }
    out.write_all(&(body.len() as u32).to_le_bytes())?;
    out.write_all(&body)?;
    out.flush()
}

fn read_reply(input: &mut impl Read) -> io::Result<Reply> {
    let mut length = [0; 4];
    input.read_exact(&mut length)?;
    let length = u32::from_le_bytes(length) as usize;
    if length > MAX_REPLY {
        return Err(failed());
    }
    let mut payload = vec![0; length];
    input.read_exact(&mut payload)?;
    let reply: Reply = serde_json::from_slice(&payload).map_err(|_| failed())?;
    if matches!(&reply, Reply::Observation(observation) if !observation.valid()) {
        return Err(failed());
    }
    if matches!(&reply, Reply::Oriented { observation, turns, .. } if *turns > 3 || !observation.valid())
    {
        return Err(failed());
    }
    if matches!(&reply, Reply::Rejected(metrics) if metrics.lines > quality::MAX_LINES
        || metrics.turns.is_some_and(|turns| turns > 3)
        || metrics.lowest.is_some_and(|score| !(0.0..=1.0).contains(&score))
        || metrics.covered.is_some_and(|share| !(0.0..=1.0).contains(&share)))
    {
        return Err(failed());
    }
    Ok(reply)
}

fn page(reply: Reply) -> ScanPage {
    match reply {
        Reply::Unreadable => ScanPage::Unreadable,
        Reply::Failed(reason) => ScanPage::Failed(reason),
        Reply::Rejected(metrics) => ScanPage::Rejected(metrics),
        Reply::Observation(observation) => observation.page(0),
        Reply::Oriented {
            observation,
            turns,
            partial,
        } => {
            let mut page = observation.page(turns);
            if let ScanPage::Text {
                partial: incomplete,
                ..
            } = &mut page
            {
                *incomplete |= partial;
            }
            page
        }
    }
}

/// Verify that the recogniser reached the sandbox without sending it a picture.
#[cfg(target_os = "macos")]
#[doc(hidden)]
pub fn verify_recogniser_box(root: &Path) -> bool {
    Recogniser::start(root, false, Instant::now() + Duration::from_secs(5), || {
        true
    })
    .is_ok()
}

/// Entry before AFT loads user configuration, project data or logging.
#[cfg(target_os = "macos")]
#[doc(hidden)]
pub fn run_entry(args: &[impl AsRef<OsStr>]) -> ExitCode {
    let [parent, priority] = args else {
        return ExitCode::FAILURE;
    };
    let Some(parent) = parent.as_ref().to_str().and_then(|v| v.parse::<u32>().ok()) else {
        return ExitCode::FAILURE;
    };
    let idle = match priority.as_ref().to_str() {
        Some("idle") => true,
        Some("open") => false,
        _ => return ExitCode::FAILURE,
    };
    std::panic::set_hook(Box::new(|_| unsafe { libc::_exit(1) }));
    if platform::protect_child().is_err() || child::close_inherited().is_err() {
        #[cfg(test)]
        eprintln!("scan recogniser could not close inherited access");
        return ExitCode::from(3);
    }
    if platform::watch_parent(parent).is_err() {
        #[cfg(test)]
        eprintln!("scan recogniser could not watch its parent");
        return ExitCode::from(3);
    }
    if !prove_box() {
        #[cfg(test)]
        eprintln!("scan recogniser could not prove file and network denial");
        return ExitCode::from(3);
    }
    if idle
        && unsafe {
            libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_BACKGROUND, 0)
        } != 0
    {
        return ExitCode::FAILURE;
    }
    if serve(|pixels| match crate::scans::vision::recognize(pixels) {
        Ok(selection) => selection_reply(selection),
        Err(reason) => Reply::Failed(reason),
    })
    .is_ok()
    {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

#[cfg(unix)]
pub(super) fn prove_box() -> bool {
    let Some(proof) = std::env::var_os("AFT_SCAN_PROOF") else {
        return false;
    };
    let Some(address) = std::env::var("AFT_SCAN_PROOF_ADDR")
        .ok()
        .and_then(|v| v.parse::<SocketAddr>().ok())
    else {
        return false;
    };
    let denied = |error: io::Error| error.kind() == io::ErrorKind::PermissionDenied;
    let file_denied = File::open(proof).is_err_and(denied);
    let network_denied = address.ip().is_loopback()
        && TcpStream::connect_timeout(&address, Duration::from_millis(250)).is_err_and(denied);
    #[cfg(test)]
    eprintln!("scan box: file_denied={file_denied}; network_denied={network_denied}");
    file_denied && network_denied
}

pub(super) fn serve(mut read: impl FnMut(&Raster) -> Reply) -> io::Result<()> {
    let mut input = BufReader::new(io::stdin().lock());
    let mut output = io::stdout().lock();
    output.write_all(&READY)?;
    output.flush()?;
    while !input.fill_buf()?.is_empty() {
        let pixels = Raster::read(&mut input)?;
        #[cfg(test)]
        if std::env::var_os("AFT_TEST_SCAN_PARENT").is_some() {
            tests::respond(&mut output, pixels)?;
            continue;
        }
        write_reply(&mut output, read(&pixels))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
