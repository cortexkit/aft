//! For piped commands, the reader holds listening descriptors but never accepts
//! on them. After mutual authentication it sends only the proxy and agent setup,
//! never the output masks.
//! Old connections and approval waiters end with AFT. AFT asks the vault again;
//! the vault still owns its cards and may report a card that's already open.
//! An unsandboxed command gets no hand-over: it could delete the record that
//! a server received a credential, then ask that server to echo the credential
//! through the replacement proxy before the proxy knows to scrub it.

mod auth;
#[cfg(test)]
mod proxy_tests;
#[cfg(test)]
mod tests;
mod wire;

use super::{io, UnixDatagram};
use crate::local_secret::ancillary;
use crate::local_secret::caller::ProcessIdentity;
use auth::{Cookie, Exchange, VERSION};
use std::io::Read;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

pub(crate) use wire::Material;

pub(super) const SETUP: u8 = b'H';
const READY: &[u8] = b"+";
const STOP: u8 = b'X';
pub(crate) const RETRACT: &str = "retract";
pub(crate) const RETIRE: &str = "retire";
const LIMIT: Duration = Duration::from_secs(2);
const TAKE_LIMIT: Duration = Duration::from_secs(10);
const ATTEMPT_INTERVAL: Duration = Duration::from_millis(250);
const LEADER_INTERVAL: Duration = Duration::from_secs(1);
const UNCLAIMED_LIMIT: Duration = Duration::from_secs(5 * 60);

pub(crate) struct Bootstrap<'a> {
    /// Short address for the socket in the task's private control directory.
    pub(crate) socket: &'a Path,
    pub(crate) cookie: &'a Cookie,
    pub(crate) leader: ProcessIdentity,
    pub(crate) agent_directory: Option<&'a Path>,
    pub(crate) material: Material,
}

pub(super) fn install(control: &UnixDatagram, bootstrap: Bootstrap<'_>) -> io::Result<Lease> {
    let path = bootstrap.socket.as_os_str().as_bytes();
    let agent = bootstrap
        .agent_directory
        .map_or(&[][..], |path| path.as_os_str().as_bytes());
    let length = u8::try_from(path.len()).map_err(|_| io::ErrorKind::InvalidInput)?;
    let agent_length = u8::try_from(agent.len()).map_err(|_| io::ErrorKind::InvalidInput)?;
    let (own, reader) = UnixStream::pair()?;
    control.set_write_timeout(Some(LIMIT))?;
    if ancillary::send(control.as_raw_fd(), &[SETUP], &[reader.as_fd()])? != 1 {
        return Err(io::ErrorKind::WriteZero.into());
    }
    let exchange = Exchange::new(&own, LIMIT);
    exchange.write(&[VERSION, length, agent_length])?;
    exchange.write(path)?;
    exchange.write(agent)?;
    exchange.write(&bootstrap.leader.pid.to_be_bytes())?;
    exchange.write(&bootstrap.leader.start_time.to_be_bytes())?;
    exchange.write(bootstrap.cookie)?;
    bootstrap.material.write(&exchange)?;
    receive_ready(&exchange)?;
    drop(reader);
    Ok(Lease(own))
}

#[cfg(test)]
pub(crate) fn take(
    socket: &Path,
    cookie: &Cookie,
    reader: ProcessIdentity,
) -> io::Result<(Material, Lease)> {
    take_until_cancelled(socket, cookie, reader, &|| false)
}

pub(crate) fn take_until_cancelled(
    socket: &Path,
    cookie: &Cookie,
    reader: ProcessIdentity,
    shutting_down: &dyn Fn() -> bool,
) -> io::Result<(Material, Lease)> {
    let deadline = Instant::now() + TAKE_LIMIT;
    loop {
        if shutting_down() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        match take_once(socket, cookie, reader) {
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::ConnectionReset
                        | io::ErrorKind::Interrupted
                ) && Instant::now() + LIMIT < deadline =>
            {
                std::thread::sleep(Duration::from_millis(50));
            }
            result => return result,
        }
    }
}

fn take_once(
    socket: &Path,
    cookie: &Cookie,
    reader: ProcessIdentity,
) -> io::Result<(Material, Lease)> {
    let own = connect(socket)?;
    let exchange = Exchange::new(&own, LIMIT);
    exchange.authenticate_reader(cookie, reader)?;
    let material = Material::read(&exchange)?;
    Ok((material, Lease(own)))
}

fn connect(path: &Path) -> io::Result<UnixStream> {
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    let bytes = path.as_os_str().as_bytes();
    if bytes.len() >= address.sun_path.len() || !path.is_absolute() || bytes.contains(&0) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    address.sun_family = libc::AF_UNIX as _;
    for (out, byte) in address.sun_path.iter_mut().zip(bytes) {
        *out = *byte as libc::c_char;
    }
    let length = std::mem::offset_of!(libc::sockaddr_un, sun_path) + bytes.len() + 1;
    #[cfg(target_os = "macos")]
    {
        address.sun_len = length as u8;
    }
    let socket = crate::process_spawn::with_spawn_lock(|_| {
        // SAFETY: socket returns a new file descriptor and does not take
        // pointers. Set close-on-exec before allowing another spawn.
        let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        if unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(UnixStream::from(fd))
    })?;
    // A busy or abandoned listener must not block task replay in connect.
    socket.set_nonblocking(true)?;
    let result = unsafe {
        libc::connect(
            socket.as_raw_fd(),
            (&raw const address).cast(),
            length as libc::socklen_t,
        )
    };
    if result < 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EINPROGRESS) {
            return Err(error);
        }
        let mut polled = libc::pollfd {
            fd: socket.as_raw_fd(),
            events: libc::POLLOUT,
            revents: 0,
        };
        // SAFETY: polled describes one live socket.
        match unsafe { libc::poll(&mut polled, 1, LIMIT.as_millis() as i32) } {
            0 => return Err(io::ErrorKind::TimedOut.into()),
            -1 => return Err(io::Error::last_os_error()),
            _ => {
                if let Some(error) = socket.take_error()? {
                    return Err(error);
                }
            }
        }
    }
    socket.set_nonblocking(false)?;
    Ok(socket)
}

pub(crate) struct Lease(UnixStream);

impl Lease {
    /// A closed connection alone is not revocation: AFT may have crashed.
    pub(crate) fn stop(self) {
        self.revoke();
    }

    pub(crate) fn revoke(&self) {
        let _ = Exchange::new(&self.0, LIMIT).write(&[STOP]);
    }
}

fn receive_ready(exchange: &Exchange<'_>) -> io::Result<()> {
    let mut reply = [0];
    exchange.read(&mut reply)?;
    if reply != READY {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(())
}

pub(super) struct Offer {
    wake: UnixDatagram,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl Offer {
    pub(super) fn install(peer: UnixStream) -> io::Result<Self> {
        let offer = HeldOffer::install(peer)?;
        let (wake, worker_wake) = UnixDatagram::pair()?;
        wake.set_nonblocking(true)?;
        worker_wake.set_nonblocking(true)?;
        // An unauthenticated caller can wait out the challenge, but must
        // never stall the reader's output masking or pipe draining.
        let worker = std::thread::Builder::new()
            .name("aft-sign-in-handover".into())
            .spawn(move || offer.serve(&worker_wake, UNCLAIMED_LIMIT))?;
        Ok(Self {
            wake,
            worker: Some(worker),
        })
    }

    pub(super) fn stop(&self) {
        let _ = self.wake.send(&[STOP]);
    }
}

impl Drop for Offer {
    fn drop(&mut self) {
        self.stop();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

struct HeldOffer {
    listener: UnixListener,
    path: PathBuf,
    alias: Option<PathBuf>,
    agent_directory: Option<PathBuf>,
    leader: ProcessIdentity,
    active: Option<UnixStream>,
    next_attempt: Instant,
    cookie: Zeroizing<Cookie>,
    material: Material,
}

impl HeldOffer {
    fn install(peer: UnixStream) -> io::Result<Self> {
        let exchange = Exchange::new(&peer, LIMIT);
        let mut header = [0; 3];
        exchange.read(&mut header)?;
        if header[0] != VERSION || header[1] == 0 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut path = vec![0; usize::from(header[1])];
        exchange.read(&mut path)?;
        let path = PathBuf::from(std::ffi::OsString::from_vec(path));
        let mut agent = vec![0; usize::from(header[2])];
        exchange.read(&mut agent)?;
        let agent_directory = if agent.is_empty() {
            None
        } else {
            let agent = PathBuf::from(std::ffi::OsString::from_vec(agent));
            if !super::super::helper::is_local_agent_directory(&agent) {
                return Err(io::ErrorKind::InvalidData.into());
            }
            Some(agent)
        };
        let mut pid = [0; 4];
        let mut start = [0; 8];
        exchange.read(&mut pid)?;
        exchange.read(&mut start)?;
        let leader = ProcessIdentity {
            pid: u32::from_be_bytes(pid),
            start_time: u64::from_be_bytes(start),
        };
        let mut cookie = Zeroizing::new([0; 32]);
        exchange.read(&mut cookie[..])?;
        let material = Material::read(&exchange)?;
        if !path.is_absolute() || !leader_live(leader) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let parent = path.parent().ok_or(io::ErrorKind::InvalidData)?;
        let alias = parent.is_symlink().then(|| parent.to_path_buf());
        let actual = parent
            .canonicalize()?
            .join(path.file_name().ok_or(io::ErrorKind::InvalidData)?);
        let listener = UnixListener::bind(&path)?;
        let offer = Self {
            listener,
            path: actual,
            alias,
            agent_directory,
            leader,
            active: Some(peer),
            next_attempt: Instant::now(),
            cookie,
            material,
        };
        offer.listener.set_nonblocking(true)?;
        Ok(offer)
    }

    fn serve(mut self, wake: &UnixDatagram, unclaimed_limit: Duration) {
        let Some(active) = &self.active else {
            return;
        };
        if Exchange::new(active, LIMIT).write(READY).is_err()
            || active.set_nonblocking(true).is_err()
        {
            return;
        }
        let mut next_leader_check = Instant::now() + LEADER_INTERVAL;
        let mut unclaimed_until = None;
        loop {
            let now = Instant::now();
            if now >= next_leader_check {
                if !leader_live(self.leader) {
                    return;
                }
                next_leader_check = now + LEADER_INTERVAL;
            }
            if let Some(active) = self.active.as_mut() {
                let mut action = [0];
                match active.read(&mut action) {
                    Ok(1) if action == [STOP] => return,
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                        ) =>
                    {
                        ()
                    }
                    _ => {
                        self.active = None;
                        unclaimed_until = Some(now + unclaimed_limit);
                    }
                }
            }
            if self.stop_requested(wake) || unclaimed_until.is_some_and(|until| now >= until) {
                return;
            }
            let mut until =
                unclaimed_until.map_or(next_leader_check, |until| until.min(next_leader_check));
            let target = if let Some(active) = &self.active {
                active.as_raw_fd()
            } else if now >= self.next_attempt {
                match self.listener.accept() {
                    Ok((peer, _)) => {
                        self.next_attempt = now + ATTEMPT_INTERVAL;
                        match self.send_to(&peer, wake, unclaimed_until) {
                            Ok(true) => {
                                self.active = Some(peer);
                                unclaimed_until = None;
                            }
                            Ok(false) => return,
                            Err(_) => (),
                        }
                        continue;
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        self.listener.as_raw_fd()
                    }
                    Err(_) => {
                        self.next_attempt = now + ATTEMPT_INTERVAL;
                        until = until.min(self.next_attempt);
                        -1
                    }
                }
            } else {
                until = until.min(self.next_attempt);
                -1 // A queued caller must not wake poll until the attempt limit is up.
            };
            if wait(wake, target, until).is_err() {
                return;
            }
        }
    }

    fn stop_requested(&self, wake: &UnixDatagram) -> bool {
        let mut action = [0];
        while let Ok(1) = wake.recv(&mut action) {
            if action == [STOP] {
                return true;
            }
        }
        let retire = self.path.with_file_name(RETIRE);
        if std::fs::remove_file(retire).is_ok() {
            return true;
        }
        let retract = self.path.with_file_name(RETRACT);
        std::fs::remove_file(retract).is_ok() && self.active.is_none()
    }

    fn send_to(
        &self,
        peer: &UnixStream,
        wake: &UnixDatagram,
        unclaimed_until: Option<Instant>,
    ) -> io::Result<bool> {
        // Some Unix kernels inherit O_NONBLOCK at accept; the exchange uses
        // one total deadline on a blocking stream instead.
        peer.set_nonblocking(false)?;
        let limit = unclaimed_until.map_or(LIMIT, |until| {
            LIMIT.min(until.saturating_duration_since(Instant::now()))
        });
        let exchange = Exchange::new(peer, limit);
        exchange.authenticate_client(&self.cookie)?;
        if self.stop_requested(wake)
            || unclaimed_until.is_some_and(|until| Instant::now() >= until)
            || !leader_live(self.leader)
        {
            return Ok(false);
        }
        self.material.write(&exchange)?;
        peer.set_nonblocking(true)?;
        Ok(true)
    }
}

fn wait(wake: &UnixDatagram, target: std::os::fd::RawFd, until: Instant) -> io::Result<()> {
    let mut fds = [
        libc::pollfd {
            fd: wake.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: target,
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    let timeout = until.saturating_duration_since(Instant::now());
    let timeout_ms = if timeout.is_zero() {
        0
    } else {
        (timeout.as_millis() + 1) as libc::c_int
    };
    // SAFETY: fds contains two poll entries; a negative descriptor is ignored.
    if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout_ms) } < 0 {
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
    Ok(())
}

impl Drop for HeldOffer {
    fn drop(&mut self) {
        self.material.descriptors.clear();
        let _ = std::fs::remove_file(&self.path);
        if let Some(alias) = &self.alias {
            let _ = std::fs::remove_file(alias);
        }
        if self.active.as_ref().is_some_and(lease_open) {
            return;
        }
        if let Some(agent) = &self.agent_directory {
            let _ = std::fs::remove_file(agent.join("agent.sock"));
            let _ = std::fs::remove_file(agent.join("owner.json"));
            let _ = std::fs::remove_dir(agent);
        }
    }
}

fn lease_open(active: &UnixStream) -> bool {
    let mut byte = 0u8;
    // A nonblocking peek distinguishes EOF from an idle lease, including when
    // the output pipe closes before the worker gets to poll the lease again.
    // SAFETY: active is open and byte provides one byte of writable storage.
    let count = unsafe {
        libc::recv(
            active.as_raw_fd(),
            (&raw mut byte).cast(),
            1,
            libc::MSG_PEEK | libc::MSG_DONTWAIT,
        )
    };
    count > 0
        || (count < 0
            && matches!(
                io::Error::last_os_error().kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
            ))
}

fn leader_live(leader: ProcessIdentity) -> bool {
    ProcessIdentity::from_peer_pid(leader.pid) == Some(leader)
}
