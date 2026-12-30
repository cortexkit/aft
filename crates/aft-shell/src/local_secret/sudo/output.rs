//! Forward password-card output without holding a mask lock across client I/O.

use crate::local_secret::scrub::Sink;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

const POLL: Duration = Duration::from_millis(10);

#[derive(Default)]
pub(super) struct Forwarding {
    ready: AtomicBool,
    stdout_done: AtomicBool,
    stderr_done: AtomicBool,
    stop: std::sync::OnceLock<Instant>,
}

impl Forwarding {
    pub(super) fn ready(&self) {
        self.ready.store(true, Ordering::Release);
    }

    pub(super) fn done(&self) -> bool {
        self.stdout_done.load(Ordering::Acquire) && self.stderr_done.load(Ordering::Acquire)
    }

    pub(super) fn stop_at(&self, deadline: Instant) {
        let _ = self.stop.set(deadline);
    }

    pub(super) fn stopped(&self) -> bool {
        self.stop.get().is_some_and(|stop| Instant::now() >= *stop)
    }
}

pub(super) struct Prepared {
    pub(super) stdout: File,
    pub(super) stderr: File,
    pub(super) error: File,
    pub(super) relay: Stderr,
    pub(super) forwarding: Arc<Forwarding>,
}

impl Prepared {
    pub(super) fn new(
        output: File,
        error: File,
        out_sink: Sink,
        err_sink: Sink,
    ) -> io::Result<Self> {
        let ((out_read, out_write), (err_read, err_write)) =
            crate::process_spawn::with_spawn_lock(|_| {
                Ok::<_, io::Error>((io::pipe()?, io::pipe()?))
            })?;
        // This is a private read end, not the descriptor shared with the script.
        let fd = err_read.as_raw_fd();
        if unsafe { libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK) } < 0 {
            return Err(io::Error::last_os_error());
        }
        let forwarding = Arc::new(Forwarding::default());
        let state = forwarding.clone();
        start_writer(move || {
            let _done = Done(&state.stdout_done);
            let _ = stdout(out_read, output, out_sink, &state);
        })?;
        // At most one chunk queued and one waiting in the monitor. The monitor
        // keeps servicing stdin and cancellation if the stderr writer stalls.
        let (sender, receiver) = mpsc::sync_channel(1);
        let state = forwarding.clone();
        start_writer(move || {
            let _done = Done(&state.stderr_done);
            let _ = stderr(receiver, error, err_sink, &state);
        })?;
        Ok(Self {
            stdout: File::from(OwnedFd::from(out_write)),
            stderr: File::from(OwnedFd::from(err_write)),
            error: File::from(OwnedFd::from(err_read)),
            relay: Stderr {
                sender,
                pending: None,
                forwarding: forwarding.clone(),
            },
            forwarding,
        })
    }
}

pub(super) struct Stderr {
    sender: mpsc::SyncSender<Vec<u8>>,
    pending: Option<Vec<u8>>,
    forwarding: Arc<Forwarding>,
}

impl Stderr {
    pub(super) fn closed(&self) -> bool {
        self.forwarding.stderr_done.load(Ordering::Acquire)
    }

    pub(super) fn ready(&mut self) -> bool {
        if let Some(bytes) = self.pending.take() {
            self.push(bytes);
        }
        self.pending.is_none()
    }

    pub(super) fn push(&mut self, bytes: Vec<u8>) {
        if !bytes.is_empty() {
            if let Err(mpsc::TrySendError::Full(bytes)) = self.sender.try_send(bytes) {
                self.pending = Some(bytes);
            }
        }
    }
}

impl Drop for Stderr {
    fn drop(&mut self) {
        // The monitor no longer owns a password that could be delivered.
        self.forwarding.ready();
    }
}

struct Done<'a>(&'a AtomicBool);

impl Drop for Done<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

fn start_writer(run: impl FnOnce() + Send + 'static) -> io::Result<()> {
    let (ready, setup) = mpsc::sync_channel(0);
    std::thread::Builder::new()
        .name("aft-sudo-output".into())
        .spawn(move || {
            // SIGPIPE from a client write belongs to this thread. Sudo still
            // gets normal SIGPIPE when the corresponding source pipe closes.
            let rc = unsafe {
                let mut set = std::mem::zeroed();
                libc::sigemptyset(&mut set);
                libc::sigaddset(&mut set, libc::SIGPIPE);
                libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut())
            };
            if ready.send(rc).is_ok() && rc == 0 {
                run();
            }
        })?;
    match setup.recv() {
        Ok(0) => Ok(()),
        Ok(rc) => Err(io::Error::from_raw_os_error(rc)),
        Err(_) => Err(io::Error::other("output writer did not start")),
    }
}

fn cancelled(state: &Forwarding, sink: &Sink) -> bool {
    state.stopped() || sink.ended()
}

fn stdout(
    mut input: io::PipeReader,
    mut output: File,
    sink: Sink,
    state: &Forwarding,
) -> io::Result<()> {
    let mut raw = zeroize::Zeroizing::new([0u8; 8192]);
    let mut masked = Vec::new();
    while !cancelled(state, &sink) {
        if !poll(input.as_raw_fd(), libc::POLLIN)? {
            continue;
        }
        match input.read(&mut raw[..]) {
            Ok(0) => break,
            Ok(n) => {
                // Don't release even the first chunk until the monitor has
                // installed the mask or can no longer hand over a password.
                while !state.ready.load(Ordering::Acquire) {
                    if cancelled(state, &sink) {
                        return Ok(());
                    }
                    std::thread::sleep(POLL);
                }
                copy_masked(&sink, &mut output, &mut masked, &raw[..n], state)?;
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
    finish(&sink, &mut output, &mut masked, state)
}

fn stderr(
    receiver: mpsc::Receiver<Vec<u8>>,
    mut output: File,
    sink: Sink,
    state: &Forwarding,
) -> io::Result<()> {
    let mut masked = Vec::new();
    while !cancelled(state, &sink) {
        match receiver.recv_timeout(POLL) {
            Ok(raw) => copy_masked(
                &sink,
                &mut output,
                &mut masked,
                &zeroize::Zeroizing::new(raw),
                state,
            )?,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    finish(&sink, &mut output, &mut masked, state)
}

fn copy_masked(
    sink: &Sink,
    output: &mut File,
    masked: &mut Vec<u8>,
    bytes: &[u8],
    state: &Forwarding,
) -> io::Result<()> {
    masked.clear();
    // Sink's registration barrier encloses the scrubbing, but not the
    // potentially blocking write to a descriptor shared with the script.
    sink.write(masked, bytes)?;
    write(output, masked, state, sink)
}

fn finish(
    sink: &Sink,
    output: &mut File,
    masked: &mut Vec<u8>,
    state: &Forwarding,
) -> io::Result<()> {
    if cancelled(state, sink) {
        return Ok(());
    }
    masked.clear();
    sink.finish(masked)?;
    write(output, masked, state, sink)
}

fn write(output: &mut File, mut bytes: &[u8], state: &Forwarding, sink: &Sink) -> io::Result<()> {
    while !bytes.is_empty() && !cancelled(state, sink) {
        match output.write(bytes) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => bytes = &bytes[n..],
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                // Do not change O_NONBLOCK on the script's open file description.
                while !cancelled(state, sink) && !poll(output.as_raw_fd(), libc::POLLOUT)? {}
            }
            // In particular, drop our read end on EPIPE so sudo sees it too.
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn poll(fd: std::os::fd::RawFd, events: libc::c_short) -> io::Result<bool> {
    let mut status = libc::pollfd {
        fd,
        events,
        revents: 0,
    };
    match unsafe { libc::poll(&mut status, 1, POLL.as_millis() as libc::c_int) } {
        -1 => {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                Ok(false)
            } else {
                Err(error)
            }
        }
        n => Ok(n != 0),
    }
}
