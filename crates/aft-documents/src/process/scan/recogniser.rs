use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, ExitCode, Stdio};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use super::super::{child, platform};
use super::pixels::Raster;
use crate::scans::{quality, vision, ScanDiagnostic, ScanMetrics, ScanPage};

pub const ENTRY_ARG: &str = "--aft-scan-recogniser";
const READY: [u8; 4] = *b"AFTR";
const MAX_REPLY: usize = 2 << 20;

#[derive(Clone, Copy)]
pub(in crate::process) enum Ended {
    Signal(i32),
    Exit(i32),
    TimedOut,
    NoReply,
    Disabled,
}

impl std::fmt::Display for Ended {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match *self {
            Self::Signal(signal) => write!(out, "ended by signal {signal}"),
            Self::Exit(code) => write!(out, "exited with status {code}"),
            Self::TimedOut => out.write_str("did not answer before the deadline"),
            Self::NoReply => out.write_str("did not return a valid reply"),
            Self::Disabled => out.write_str("stopped after two unsuccessful runs"),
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
        let seconds = if self.reader.is_none() { 90 } else { 15 };
        let deadline = Instant::now() + Duration::from_secs(seconds);
        if self.reader.is_none() {
            match Recogniser::start(root, background, deadline, &keep_running) {
                Ok(reader) => self.reader = Some(reader),
                Err(_) if !keep_running() => return Ok(None),
                Err(_) => {
                    self.deaths += 1;
                    return Err(Ended::NoReply);
                }
            }
        }
        match self
            .reader
            .as_mut()
            .unwrap()
            .read(pixels, deadline, &keep_running)
        {
            Ok(Some(page)) => {
                self.deaths = 0;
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
    sender: Option<mpsc::Sender<Transfer>>,
    pipe: Option<JoinHandle<()>>,
}

struct Transfer {
    pixels: Raster,
    answer: mpsc::Sender<io::Result<Reply>>,
}

#[derive(serde::Serialize, serde::Deserialize)]
enum Reply {
    Unreadable,
    Failed(ScanDiagnostic),
    Rejected(ScanMetrics),
    Observation(quality::Observation),
}

fn selection_reply(selection: Option<quality::Selected>) -> Reply {
    match selection {
        Some(quality::Selected::Accepted(observation)) => Reply::Observation(observation),
        Some(quality::Selected::Rejected(metrics)) => Reply::Rejected(metrics),
        None => Reply::Unreadable,
    }
}

impl Recogniser {
    pub fn start(
        root: &Path,
        background: bool,
        deadline: Instant,
        keep_running: impl Fn() -> bool,
    ) -> io::Result<Self> {
        let home = root.join("documents/recogniser-home");
        aft_base::cache_location::refuse_durable_cache_write(&home)?;
        aft_base::private_storage::create_dir_all(&home)?;
        // Never turn a symlink at this cache entry into a write grant to its
        // target. Seatbelt needs the canonical name of the pinned directory.
        let _home_dir = aft_base::cache_location::pin_cache_child_directory(&home)?;
        let home = home.canonicalize()?;
        let parent = home.parent().ok_or_else(failed)?;
        let proof = parent.join("recogniser-proof");
        let directory = aft_base::cache_location::pin_cache_child_directory(parent)?;
        match directory.open_new_file(OsStr::new("recogniser-proof")) {
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                directory.open_file(OsStr::new("recogniser-proof"), false)?;
            }
            Err(error) => return Err(error),
        }
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let executable = aft_base::pinned_executable::path()?.canonicalize()?;
        let executable_dir = executable.parent().ok_or_else(failed)?;
        let caller_home = aft_base::read_deny::home_folder();
        if !caller_home.is_absolute() {
            return Err(failed());
        }
        // cortexkit-sandbox's launcher takes structured shell rules rather
        // than this Seatbelt profile. Pass paths as parameters so even a path
        // containing quotes cannot alter the profile source.
        let mut command = Command::new("/usr/bin/sandbox-exec");
        command.arg("-p").arg(include_str!("recogniser.sb"));
        for (name, value) in [
            ("AFT_EXECUTABLE", executable.as_path()),
            ("AFT_EXECUTABLE_DIR", executable_dir),
            ("AFT_HOME", home.as_path()),
            ("AFT_HOME_PARENT", parent),
            ("AFT_CALLER_HOME", caller_home.as_path()),
        ] {
            let mut parameter = OsString::from(format!("{name}="));
            parameter.push(value.as_os_str());
            command.arg("-D").arg(parameter);
        }
        command
            .arg(&executable)
            .current_dir("/")
            .env_clear()
            .env("HOME", &home)
            .env("CFFIXED_USER_HOME", &home)
            .env("AFT_SCAN_PROOF", &proof)
            .env("AFT_SCAN_PROOF_ADDR", listener.local_addr()?.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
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
        let child = aft_base::process_spawn::with_spawn_lock(|held| held.spawn(&mut command))?;
        let mut reader = Self {
            root: root.into(),
            background,
            child,
            sender: None,
            pipe: None,
        };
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
        reader
            .wait(proof_reply, deadline, keep_running)?
            .ok_or_else(failed)?;
        Ok(reader)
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
                    return if let Some(signal) = status.signal() {
                        Ended::Signal(signal)
                    } else {
                        Ended::Exit(status.code().unwrap_or(1))
                    }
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
        let _ = self.child.kill();
        let _ = self.child.wait();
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
    if matches!(&reply, Reply::Rejected(metrics) if metrics.lines > quality::MAX_LINES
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
        Reply::Observation(observation) => observation.page(),
    }
}

/// Verify that the recogniser reached the sandbox without sending it a picture.
#[doc(hidden)]
pub fn verify_recogniser_box(root: &Path) -> bool {
    Recogniser::start(root, false, Instant::now() + Duration::from_secs(5), || {
        true
    })
    .is_ok()
}

/// Entry before AFT loads user configuration, project data or logging.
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
    if serve().is_ok() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn prove_box() -> bool {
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

fn serve() -> io::Result<()> {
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
        let reply = match vision::recognize(&pixels) {
            Ok(selection) => selection_reply(selection),
            Err(reason) => Reply::Failed(reason),
        };
        write_reply(&mut output, reply)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
