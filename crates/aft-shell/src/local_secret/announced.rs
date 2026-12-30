//! Connections to a call's helpers that the sandbox launcher passes on.
//!
//! On Linux without bubblewrap a service of the launcher makes every connection
//! of the command, so the kernel names that service and never the program. For a
//! registered helper socket the service gives the program one end of a new pair,
//! and sends AFT the other end with the socket index, the number of the process
//! that asked, and a descriptor for that process (a pidfd). Only the launcher
//! holds the other end of the channel, so the command can't send such a message.
//!
//! The number means that process only as long as the pidfd says that it lives. So
//! whoever uses it reads `/proc/<number>` first and asks the pidfd afterwards. It says
//! who connected, as the kernel does for a direct connection, and not which program
//! uses the connection later. See the agent's own rules for a signature.

use super::{
    ancillary,
    refusal::{Program, Refusal},
};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use tokio::io::unix::AsyncFd;
use tokio::sync::{mpsc, watch};

/// Longer than any valid message, so that a longer one is cut and refused.
const LONGEST_MESSAGE: usize = 64;

/// One connection to a call's helper.
#[derive(Debug)]
pub(crate) struct Announced {
    pub(super) index: usize,
    pub stream: UnixStream,
    /// The process that asked, while `process` says that it lives.
    pub pid: u32,
    pub process: OwnedFd,
}

/// Start the receiver for a prepared launch. Its destinations are fixed in the
/// same order as the profile's sockets. The task holds the launcher end until
/// spawn, and after that the receiver runs until the launcher closes its end.
#[cfg(any(test, feature = "test-support"))]
pub(crate) fn route(destinations: Vec<mpsc::Sender<Announced>>) -> io::Result<OwnedFd> {
    start_router(destinations, None).map(|(launcher, _)| launcher)
}

pub(crate) fn route_with_copy(
    destinations: Vec<mpsc::Sender<Announced>>,
) -> io::Result<(OwnedFd, Option<OwnedFd>, watch::Sender<bool>)> {
    let (stop, ending) = watch::channel(false);
    let (launcher, copy) = start_router(destinations, Some(ending))?;
    Ok((launcher, copy, stop))
}

fn start_router(
    destinations: Vec<mpsc::Sender<Announced>>,
    ending: Option<watch::Receiver<bool>>,
) -> io::Result<(OwnedFd, Option<OwnedFd>)> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .build()?;
    let (mut channel, launchers_end) = {
        let _entered = runtime.enter();
        channel()?
    };
    let copy = ending.as_ref().and_then(|_| channel.duplicate());
    std::thread::Builder::new()
        .name("aft-helper-router".into())
        .spawn(move || {
            runtime.block_on(async move {
                let stop = async {
                    if let Some(mut ending) = ending {
                        if ending.wait_for(|ended| *ended).await.is_ok() {
                            return;
                        }
                    }
                    std::future::pending::<()>().await;
                };
                tokio::pin!(stop);
                loop {
                    let Some(message) = (tokio::select! {
                        biased;
                        _ = &mut stop => None,
                        message = channel.read() => message,
                    }) else {
                        break;
                    };
                    if let Message::Connection(connection) = message {
                        if let Some(destination) = destinations.get(connection.index) {
                            // A busy or closed listener must not block other sockets.
                            // Dropping the connection closes the program's peer.
                            let _ = destination.try_send(connection);
                        }
                    }
                }
            });
        })?;
    Ok((launchers_end, copy))
}

/// What arrived on the channel.
#[derive(Debug)]
pub(super) enum Message {
    Connection(Announced),
    /// Not a message that the launcher sends. Its descriptors are closed.
    Malformed,
    /// Nobody can send any more: the command has ended, or bubblewrap ran it.
    End,
}

/// AFT's end of the channel and the launcher's. Neither survives an exec.
pub(super) fn channel() -> io::Result<(Channel, OwnedFd)> {
    let mut ends = [-1; 2];
    let kind = libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC;
    // SAFETY: `ends` has room for the two descriptors, which are new and owned here.
    let (own, launchers) = unsafe {
        if libc::socketpair(libc::AF_UNIX, kind, 0, ends.as_mut_ptr()) != 0 {
            return Err(io::Error::last_os_error());
        }
        (OwnedFd::from_raw_fd(ends[0]), OwnedFd::from_raw_fd(ends[1]))
    };
    Ok((Channel(Some(AsyncFd::new(own)?)), launchers))
}

/// AFT's end. Empty once nobody can send any more.
pub(super) struct Channel(Option<AsyncFd<OwnedFd>>);

impl Channel {
    pub(super) fn duplicate(&self) -> Option<OwnedFd> {
        self.0.as_ref()?.get_ref().try_clone().ok()
    }

    pub(super) fn from_descriptor(descriptor: OwnedFd) -> io::Result<Self> {
        Ok(Self(Some(AsyncFd::new(descriptor)?)))
    }

    /// The next connection, or an error for a message that isn't one. After the
    /// channel's end this stays pending: the listener goes on without it.
    pub async fn next(&mut self, program: Program) -> Result<Announced, Refusal<'static>> {
        match self.read().await {
            Some(Message::Connection(connection)) if connection.index == 0 => Ok(connection),
            Some(_) => Err(Refusal::SecretCallerUnverified { program }),
            None => std::future::pending().await,
        }
    }

    async fn read(&mut self) -> Option<Message> {
        while let Some(channel) = &self.0 {
            let received = match channel.readable().await {
                Ok(mut ready) => ready.try_io(|channel| receive(channel.get_ref())),
                Err(error) => Ok(Err(error)),
            };
            match received {
                Ok(Err(error)) if error.kind() == io::ErrorKind::Interrupted => {}
                Ok(Ok(Message::End) | Err(_)) => self.0 = None,
                Ok(Ok(message)) => return Some(message),
                // Another wakeup than for a message.
                Err(_) => {}
            }
        }
        None
    }
}

/// Take one message without waiting for it.
fn receive(channel: &impl AsRawFd) -> io::Result<Message> {
    let mut text = [0_u8; LONGEST_MESSAGE];
    let received = ancillary::receive(channel.as_raw_fd(), &mut text)?;
    if received.truncated {
        return Ok(Message::Malformed);
    }
    if received.bytes == 0 && received.descriptors.is_empty() {
        return Ok(Message::End);
    }
    let connection = connection(&text[..received.bytes], received.descriptors);
    Ok(connection.map_or(Message::Malformed, Message::Connection))
}

/// `ck-peer/1 <index> <pid>` with the connection and a pidfd of that process.
fn connection(text: &[u8], descriptors: Vec<OwnedFd>) -> Option<Announced> {
    let (index, number) = std::str::from_utf8(text)
        .ok()?
        .strip_prefix("ck-peer/1 ")?
        .split_once(' ')?;
    let parsed_index = index.parse::<usize>().ok()?;
    let pid = number.parse::<libc::pid_t>().ok().filter(|pid| *pid > 0)?;
    // `parse` also takes a sign and leading zeros.
    if pid.to_string() != number || parsed_index.to_string() != index {
        return None;
    }
    let pid = u32::try_from(pid).ok()?;
    let [stream, process]: [OwnedFd; 2] = descriptors.try_into().ok()?;
    let connected = socket_option(&stream, libc::SO_DOMAIN) == Some(libc::AF_UNIX)
        && socket_option(&stream, libc::SO_TYPE) == Some(libc::SOCK_STREAM);
    (connected && process_of(&process) == Some(pid)).then(|| Announced {
        index: parsed_index,
        stream: stream.into(),
        pid,
        process,
    })
}

fn socket_option(socket: &OwnedFd, option: libc::c_int) -> Option<libc::c_int> {
    let mut value = 0;
    let mut length = size_of_val(&value) as libc::socklen_t;
    // SAFETY: the pointers describe one number and its size.
    let result = unsafe {
        libc::getsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            option,
            (&raw mut value).cast(),
            &mut length,
        )
    };
    (result == 0).then_some(value)
}

/// The process that a pidfd is for. `None` for another kind of descriptor, and for a
/// process that is gone.
fn process_of(pidfd: &OwnedFd) -> Option<u32> {
    let info = std::fs::read_to_string(format!("/proc/self/fdinfo/{}", pidfd.as_raw_fd())).ok()?;
    info.lines()
        .find_map(|line| line.strip_prefix("Pid:"))?
        .trim()
        .parse()
        .ok()
}

/// Whether the process of this pidfd still runs. One that has ended and waits for its
/// parent doesn't count.
pub(super) fn lives(pidfd: &OwnedFd) -> bool {
    let mut state = libc::pollfd {
        fd: pidfd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    loop {
        // SAFETY: the pointer and the count describe `state`. The call doesn't wait.
        match unsafe { libc::poll(&mut state, 1, 0) } {
            0 => return true,
            -1 if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted => {}
            _ => return false,
        }
    }
}

#[cfg(test)]
#[path = "announced_tests.rs"]
mod tests;
