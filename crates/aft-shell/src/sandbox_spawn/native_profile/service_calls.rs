//! Whether the launcher's service for local sockets can work on this computer.
//!
//! Without bubblewrap the launcher makes every connection of a command in a service of
//! its own, network connections too. For that the service copies descriptors and reads
//! memory of the command. A container can forbid these calls, as Docker does by default.
//! Every connection of every command would then fail, although the launch succeeds.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::OnceLock;

/// The name of the first call that this process may not make although the service needs
/// it. The launcher starts the service from itself, so what holds here holds there.
/// Asked once: a process can only lose the right to a call, and AFT gives none up.
pub fn refused_call() -> Option<&'static str> {
    static REFUSED: OnceLock<Option<&'static str>> = OnceLock::new();
    *REFUSED.get_or_init(|| {
        // SAFETY: getpid has no preconditions.
        let own = unsafe { libc::getpid() };
        // SAFETY: the call takes two numbers and returns a new descriptor or an error.
        let Ok(process) = descriptor(unsafe { libc::syscall(libc::SYS_pidfd_open, own, 0) }) else {
            return Some("pidfd_open");
        };
        let number = process.as_raw_fd();
        // SAFETY: the call takes three numbers and returns a new descriptor or an error.
        if descriptor(unsafe { libc::syscall(libc::SYS_pidfd_getfd, number, number, 0) }).is_err() {
            return Some("pidfd_getfd");
        }
        let (from, mut to) = (1_u8, 0_u8);
        let remote = libc::iovec {
            iov_base: (&raw const from).cast_mut().cast(),
            iov_len: 1,
        };
        let local = libc::iovec {
            iov_base: (&raw mut to).cast(),
            iov_len: 1,
        };
        // SAFETY: both parts describe one live byte. The call writes only to `to`.
        let read = unsafe { libc::process_vm_readv(own, &local, 1, &remote, 1, 0) };
        (read != 1).then_some("process_vm_readv")
    })
}

fn descriptor(answer: libc::c_long) -> io::Result<OwnedFd> {
    if answer < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the kernel returned a new descriptor that nobody else owns.
    Ok(unsafe { OwnedFd::from_raw_fd(answer as libc::c_int) })
}
