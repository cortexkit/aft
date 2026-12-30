//! The detached output reader receives passwords only over an inherited socket.

use secret_rules::material::MAX_LOCAL_VALUE_LEN;
use secret_rules::scrub::{MatcherSet, Scrubber};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::fs::FileExt;
use std::os::unix::net::UnixDatagram;
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) mod handover;
mod spawn;

pub(crate) use spawn::spawn;
#[cfg(any(feature = "test-hooks", feature = "test-support"))]
pub use spawn::use_program_for_test;
pub use spawn::{run_entry, ENTRY_ARG};

#[cfg(all(
    any(test, feature = "test-hooks", feature = "test-support"),
    any(target_os = "linux", target_os = "macos")
))]
pub fn peer_birth_for_test(pid: u32) -> Option<crate::local_secret::caller::ProcessIdentity> {
    let birth = crate::local_secret::caller::ProcessIdentity::from_peer_pid(pid);
    if birth.is_none() {
        assert_ne!(
            std::env::var_os("AFT_TEST_REQUIRE_PEER_BIRTH").as_deref(),
            Some(std::ffi::OsStr::new("1")),
            "the test host does not expose a hardened peer's process birth"
        );
        eprintln!("skipped: the test host does not expose a hardened peer's process birth");
    }
    birth
}

const ID_LEN: usize = 32;
const READY: &[u8] = b"R";
const INSTALLED: &[u8] = b"+";
const REFUSED: &[u8] = b"-";
/// The reader is this program started anew. On a busy computer, or when the
/// system checks a new program first, that can take many seconds, and without
/// the reader the command doesn't run at all.
const START_LIMIT: Duration = Duration::from_secs(30);
const RESPONSE_LIMIT: Duration = Duration::from_secs(5);

pub(super) fn valid_mask_id(id: &[u8]) -> bool {
    id.len() == ID_LEN
        && id
            .iter()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b))
}

/// Each socket has one sender. A timeout invalidates the channel: a later
/// call must not mistake the late answer for acknowledgment of a new mask.
pub(crate) struct Control {
    socket: Option<UnixDatagram>,
}

impl Control {
    /// Waits for the reader's first word. `ended` tells whether the reader's
    /// process is gone: Linux doesn't report that on the socket.
    fn ready(
        socket: UnixDatagram,
        mut ended: impl FnMut() -> io::Result<bool>,
    ) -> io::Result<Self> {
        let deadline = Instant::now() + START_LIMIT;
        loop {
            // Asked before the socket is read, so that the last word of a
            // reader that has just ended isn't missed.
            let gone = ended()?;
            let wait = Instant::now() + Duration::from_millis(50);
            match receive(&socket, READY, wait.min(deadline)) {
                Ok(()) => {
                    return Ok(Self {
                        socket: Some(socket),
                    })
                }
                Err(_) if gone => {
                    return Err(io::Error::other("output reader ended at its start"));
                }
                Err(error)
                    if error.kind() == io::ErrorKind::TimedOut && Instant::now() < deadline => {}
                Err(error) => return Err(error),
            }
        }
    }

    pub(crate) fn install(&mut self, id: &str, value: &[u8]) -> io::Result<()> {
        if !valid_mask_id(id.as_bytes()) || value.is_empty() || value.len() > MAX_LOCAL_VALUE_LEN {
            return Err(io::Error::other("invalid output mask"));
        }
        let socket = self
            .socket
            .take()
            .ok_or_else(|| io::Error::other("output reader did not acknowledge a mask"))?;
        let deadline = Instant::now() + RESPONSE_LIMIT;
        let mut frame = Zeroizing::new([0; ID_LEN + MAX_LOCAL_VALUE_LEN]);
        frame[..ID_LEN].copy_from_slice(id.as_bytes());
        frame[ID_LEN..ID_LEN + value.len()].copy_from_slice(value);
        socket.set_write_timeout(Some(RESPONSE_LIMIT))?;
        socket.send(&frame[..ID_LEN + value.len()])?;
        receive(&socket, INSTALLED, deadline)?;
        self.socket = Some(socket);
        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn install_handover(
        &self,
        bootstrap: handover::Bootstrap<'_>,
    ) -> io::Result<handover::Lease> {
        let control = self.socket.as_ref().ok_or(io::ErrorKind::NotConnected)?;
        handover::install(control, bootstrap)
    }
}

fn receive(socket: &UnixDatagram, expected: &[u8], deadline: Instant) -> io::Result<()> {
    let mut reply = [0; 2];
    loop {
        let wait = deadline
            .checked_duration_since(Instant::now())
            .filter(|wait| !wait.is_zero())
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::TimedOut, "output reader did not answer")
            })?;
        socket.set_read_timeout(Some(wait))?;
        match socket.recv(&mut reply) {
            Ok(n) if &reply[..n] == expected => return Ok(()),
            Ok(_) => return Err(io::Error::other("output reader refused the request")),
            // The time limit of a socket ends with `WouldBlock` too. The next
            // round finds the deadline passed and says so.
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                ) =>
            {
                continue
            }
            Err(error) => return Err(error),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReaderStatus {
    Active { withheld: bool },
    Complete { withheld: bool },
    Expired { withheld: bool },
    Failed { withheld: bool },
}

/// Probe with a separately opened file description, never a clone of the
/// reader's inherited handle. A crash releases the lock but cannot write EOF.
pub(crate) fn status(file: &File) -> io::Result<ReaderStatus> {
    let acquired = match flock(file, libc::LOCK_EX | libc::LOCK_NB) {
        Ok(()) => true,
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => false,
        Err(error) => return Err(error),
    };
    let mut state = [0];
    let loaded = file.read_at(&mut state, 0);
    if acquired {
        flock(file, libc::LOCK_UN)?;
    }
    loaded?;
    let withheld = matches!(state[0], b'W' | b'w' | b'f' | b't');
    Ok(if !acquired {
        ReaderStatus::Active { withheld }
    } else if matches!(state[0], b'D' | b'w') {
        ReaderStatus::Complete { withheld }
    } else if matches!(state[0], b'T' | b't') {
        ReaderStatus::Expired { withheld }
    } else {
        ReaderStatus::Failed { withheld }
    })
}

pub(crate) fn request_drain_stop(file: &File) -> io::Result<()> {
    file.write_all_at(b"X", 1)
}

fn drain_stop_requested(file: &File) -> io::Result<bool> {
    let mut request = [0];
    file.read_at(&mut request, 1)?;
    Ok(request == [b'X'])
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn request_handover_stop(file: &File) -> io::Result<()> {
    file.write_all_at(b"X", 2)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn handover_stop_requested(file: &File) -> io::Result<bool> {
    let mut request = [0];
    file.read_at(&mut request, 2)?;
    Ok(request == [b'X'])
}

fn flock(file: &File, operation: libc::c_int) -> io::Result<()> {
    loop {
        if unsafe { libc::flock(file.as_raw_fd(), operation) } == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

struct Stream {
    input: File,
    output: File,
    scrubber: Scrubber,
}

impl Stream {
    fn new(input: File, output: File) -> Self {
        Self {
            input,
            output,
            scrubber: Scrubber::new(vec![]).expect("empty masks"),
        }
    }

    fn copy_chunk(&mut self, chunk: &mut [u8]) -> io::Result<bool> {
        match self.input.read(chunk) {
            Ok(0) => Ok(false),
            Ok(n) => {
                super::scrub::write_masked(&mut self.scrubber, &mut self.output, &chunk[..n])?;
                Ok(true)
            }
            Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(false),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                ) =>
            {
                Ok(true)
            }
            Err(error) => Err(error),
        }
    }

    fn finish(mut self) -> io::Result<()> {
        self.output.write_all(&self.scrubber.finish())?;
        self.output.flush()
    }
}

fn run(inputs: [File; 2], outputs: [File; 2], lock: File, socket: UnixDatagram) -> io::Result<()> {
    flock(&lock, libc::LOCK_EX | libc::LOCK_NB)?;
    socket.set_nonblocking(true)?;
    socket.send(READY)?;
    let [out, err] = inputs;
    let [out_file, err_file] = outputs;
    let mut streams = [
        Some(Stream::new(out, out_file)),
        Some(Stream::new(err, err_file)),
    ];
    let mut socket = Some(socket);
    let mut chunk = Zeroizing::new([0u8; 8192]);
    let mut withheld = false;
    let mut failed = false;
    let mut expired = false;
    const FILE_POLL: Duration = Duration::from_millis(100);
    let mut next_file_poll = Instant::now() + FILE_POLL;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let mut offer: Option<handover::Offer> = None;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let mut offer_retracted = false;

    // One event loop serializes mask updates with both output writes. An
    // acknowledgment means no stream can still write with the older masks.
    while streams.iter().any(Option::is_some) {
        let now = Instant::now();
        if now >= next_file_poll {
            // The marker is usable without the control socket, even by a
            // replacement AFT. No new writer can clear a drain request.
            if drain_stop_requested(&lock)? {
                expired = true;
                for stream in streams.iter_mut().filter_map(Option::take) {
                    failed |= stream.finish().is_err();
                }
                break;
            }
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            if let Some(active) = &offer {
                if !offer_retracted && handover_stop_requested(&lock)? {
                    offer_retracted = true;
                    active.stop_unclaimed();
                }
            }
            next_file_poll = now + FILE_POLL;
        }
        let mut fds = [
            poll_input(socket.as_ref()),
            poll_input(streams[0].as_ref().map(|stream| &stream.input)),
            poll_input(streams[1].as_ref().map(|stream| &stream.input)),
        ];
        if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, 100) } < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        if let Some(channel) = socket.as_ref() {
            if fds[0].revents & libc::POLLIN != 0 {
                update_masks(
                    channel,
                    &mut streams,
                    &lock,
                    &mut withheld,
                    #[cfg(any(target_os = "linux", target_os = "macos"))]
                    &mut offer,
                )?;
            }
            if fds[0].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
                // AFT can go away while the pipes are still live. The masks
                // already installed remain in effect until both streams end.
                socket = None;
            }
        }
        for (stream, fd) in streams.iter_mut().zip(&fds[1..]) {
            if fd.revents == 0 {
                continue;
            }
            if let Some(output) = stream {
                match output.copy_chunk(&mut chunk[..]) {
                    Ok(true) => continue,
                    Ok(false) => (),
                    Err(_) => failed = true,
                }
                if let Some(output) = stream.take() {
                    failed |= output.finish().is_err();
                }
            }
        }
    }
    let state = match (failed, expired, withheld) {
        (false, false, false) => b'D',
        (false, false, true) => b'w',
        (false, true, false) => b'T',
        (false, true, true) => b't',
        (true, _, false) => b'F',
        (true, _, true) => b'f',
    };
    lock.write_all_at(&[state], 0)
}

fn poll_input(file: Option<&impl AsRawFd>) -> libc::pollfd {
    libc::pollfd {
        fd: file.map_or(-1, AsRawFd::as_raw_fd),
        events: libc::POLLIN,
        revents: 0,
    }
}

fn update_masks(
    channel: &UnixDatagram,
    streams: &mut [Option<Stream>; 2],
    lock: &File,
    withheld: &mut bool,
    #[cfg(any(target_os = "linux", target_os = "macos"))] offer: &mut Option<handover::Offer>,
) -> io::Result<()> {
    let mut frame = Zeroizing::new([0; ID_LEN + MAX_LOCAL_VALUE_LEN + 1]);
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let received = super::ancillary::receive(channel.as_raw_fd(), &mut frame[..]).map(|received| {
        if received.descriptors.is_empty() {
            return received.bytes;
        }
        if !received.truncated
            && received.bytes == 1
            && frame[0] == handover::SETUP
            && offer.is_none()
        {
            if let Ok([peer]) = <[_; 1]>::try_from(received.descriptors) {
                *offer = handover::Offer::install(peer.into()).ok();
            }
        }
        // The separate stream carries setup's acknowledgment. Never let a
        // late setup acknowledgment look like a mask acknowledgment.
        0
    });
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let received = channel.recv(&mut frame[..]);
    let n = match received {
        Ok(0) => return Ok(()),
        Ok(n) => n,
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
            ) =>
        {
            return Ok(());
        }
        // macOS reports that AFT has gone only once, as the error of this read, and
        // never as a hangup. The reader goes on masking the output without AFT.
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::ConnectionReset
                    | io::ErrorKind::ConnectionRefused
                    | io::ErrorKind::NotConnected
            ) =>
        {
            return Ok(());
        }
        Err(error) => return Err(error),
    };
    let update = (|| {
        let bytes = frame.get(..n)?;
        let (id, value) = bytes.split_at_checked(ID_LEN)?;
        if !valid_mask_id(id) {
            return None;
        }
        let label = format!("local-{}", std::str::from_utf8(id).ok()?);
        let matcher = MatcherSet::local(&label, value).ok()?;
        let mut updated = [None, None];
        for (slot, stream) in updated.iter_mut().zip(streams.iter().flatten()) {
            let mut scrubber = stream.scrubber.clone();
            scrubber.install(matcher.clone()).ok()?;
            *slot = Some(scrubber);
        }
        Some(updated)
    })();

    let reply = if let Some(updated) = update {
        if !*withheld && updated.iter().flatten().any(Scrubber::is_suppressed) {
            lock.write_all_at(b"W", 0)?;
            *withheld = true;
        }
        for (stream, scrubber) in streams
            .iter_mut()
            .flatten()
            .zip(updated.into_iter().flatten())
        {
            stream.scrubber = scrubber;
        }
        INSTALLED
    } else {
        REFUSED
    };
    // If AFT shut down just after sending a request, there is no receiver for
    // the answer. Losing the control socket must not stop the output reader.
    let _ = channel.send(reply);
    Ok(())
}

#[cfg(test)]
mod tests;
