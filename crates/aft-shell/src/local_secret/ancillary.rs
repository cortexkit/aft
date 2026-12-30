//! Nonblocking Unix descriptor receipt for the two local helper protocols.

use std::io;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};

// Linux closes rights that do not fit. Keep room to detect surplus without
// truncation in the common malformed case.
#[cfg(target_os = "linux")]
const CONTROL_WORDS: usize = 8;

// Darwin can install rights that it then truncates on copyout. Give recvmsg
// room for XNU's full UIPC_MAX_CMSG_FD batch (512 ints plus the header), so we
// can close every installed descriptor even when the count is wrong.
#[cfg(target_os = "macos")]
const CONTROL_WORDS: usize = 260;

pub(super) struct Received {
    pub bytes: usize,
    pub descriptors: Vec<OwnedFd>,
    pub truncated: bool,
}

pub(super) fn send(
    socket: RawFd,
    bytes: &[u8],
    descriptors: &[BorrowedFd<'_>],
) -> io::Result<usize> {
    let rights: Vec<RawFd> = descriptors.iter().map(AsRawFd::as_raw_fd).collect();
    let rights_size = size_of_val(rights.as_slice()) as u32;
    let mut part = libc::iovec {
        iov_base: bytes.as_ptr().cast_mut().cast(),
        iov_len: bytes.len(),
    };
    // SAFETY: the aligned control buffer holds one SCM_RIGHTS header and its
    // payload. The iovec and all backing storage are live during sendmsg.
    unsafe {
        let space = libc::CMSG_SPACE(rights_size);
        let mut control = vec![0_u64; (space as usize).div_ceil(size_of::<u64>())];
        let mut message: libc::msghdr = std::mem::zeroed();
        message.msg_iov = &mut part;
        message.msg_iovlen = 1;
        if !rights.is_empty() {
            message.msg_control = control.as_mut_ptr().cast();
            message.msg_controllen = space as _;
            let header = libc::CMSG_FIRSTHDR(&message);
            (*header).cmsg_len = libc::CMSG_LEN(rights_size) as _;
            (*header).cmsg_level = libc::SOL_SOCKET;
            (*header).cmsg_type = libc::SCM_RIGHTS;
            std::ptr::copy_nonoverlapping(
                rights.as_ptr().cast::<u8>(),
                libc::CMSG_DATA(header),
                rights_size as usize,
            );
        }
        loop {
            let sent = libc::sendmsg(socket, &message, libc::MSG_NOSIGNAL);
            if sent >= 0 {
                return Ok(sent as usize);
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }
}

pub(super) fn receive(socket: RawFd, bytes: &mut [u8]) -> io::Result<Received> {
    // u64 supplies the alignment of the headers on both platforms.
    let mut control = [0_u64; CONTROL_WORDS];
    let mut part = libc::iovec {
        iov_base: bytes.as_mut_ptr().cast(),
        iov_len: bytes.len(),
    };
    // SAFETY: zero initializes unused fields. All pointers and sizes passed to
    // recvmsg describe writable storage that stays live through the last cmsg.
    unsafe {
        let mut message: libc::msghdr = std::mem::zeroed();
        message.msg_iov = &mut part;
        message.msg_iovlen = 1;
        message.msg_control = control.as_mut_ptr().cast();
        message.msg_controllen = size_of_val(&control) as _;
        #[cfg(target_os = "linux")]
        let flags = libc::MSG_DONTWAIT | libc::MSG_CMSG_CLOEXEC;
        #[cfg(target_os = "macos")]
        let flags = libc::MSG_DONTWAIT;
        let count = libc::recvmsg(socket, &mut message, flags);
        if count < 0 {
            return Err(io::Error::last_os_error());
        }

        let mut descriptors = Vec::new();
        #[cfg(target_os = "macos")]
        let mut cloexec_error = None;
        let mut header = libc::CMSG_FIRSTHDR(&message);
        let end = message
            .msg_control
            .cast::<u8>()
            .add(message.msg_controllen as usize);
        while !header.is_null() {
            if (*header).cmsg_level == libc::SOL_SOCKET && (*header).cmsg_type == libc::SCM_RIGHTS {
                let data = libc::CMSG_DATA(header);
                let size = ((*header).cmsg_len as usize)
                    .saturating_sub(libc::CMSG_LEN(0) as usize)
                    .min((end as usize).saturating_sub(data as usize));
                for index in 0..size / size_of::<RawFd>() {
                    let fd = data.cast::<RawFd>().add(index).read_unaligned();
                    // Darwin has no MSG_CMSG_CLOEXEC. As with accept and pipe,
                    // a concurrent spawn can inherit a copy just before fcntl;
                    // a child holding a pipe end can delay EOF, so EOF cannot
                    // be used to settle the program's result.
                    #[cfg(target_os = "macos")]
                    if libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) < 0 {
                        cloexec_error = Some(io::Error::last_os_error());
                    }
                    descriptors.push(OwnedFd::from_raw_fd(fd));
                }
            }
            header = libc::CMSG_NXTHDR(&message, header);
        }
        #[cfg(target_os = "macos")]
        if let Some(error) = cloexec_error {
            return Err(error);
        }

        Ok(Received {
            bytes: count as usize,
            descriptors,
            truncated: message.msg_flags & (libc::MSG_TRUNC | libc::MSG_CTRUNC) != 0,
        })
    }
}
