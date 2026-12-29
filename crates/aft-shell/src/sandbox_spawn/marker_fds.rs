//! Fork-path descriptor allowlist for detached children: the parent-side
//! descriptor inventory and the pre-exec hook that remaps the exit and failure
//! markers onto fixed descriptors and marks every other descriptor close-on-exec.
//! Also owns the process-wide reservation of those fixed descriptors, which
//! every fixed-low-descriptor `pre_exec` remap must take before spawning.

use std::fs::File;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::process::Command;
use std::sync::{Mutex, PoisonError};

#[cfg(unix)]
pub(crate) const CHILD_EXIT_FD: RawFd = 3;

#[cfg(unix)]
pub(crate) const CHILD_FAILURE_FD: RawFd = 4;

#[cfg(unix)]
pub(crate) fn apply_marker_fd_allowlist(
    command: &mut Command,
    exit_fd: RawFd,
    failure_fd: RawFd,
) -> Result<(RawFd, RawFd), String> {
    use std::os::unix::process::CommandExt;

    reserve_fixed_child_fd_targets()
        .map_err(|error| format!("reserve marker target descriptors: {error}"))?;
    let open_fds = open_descriptor_snapshot().map_err(|error| error.to_string())?;
    unsafe {
        command.pre_exec(move || {
            let exit_copy = libc::fcntl(exit_fd, libc::F_DUPFD_CLOEXEC, 6);
            if exit_copy < 0 {
                return Err(std::io::Error::last_os_error());
            }
            let failure_copy = libc::fcntl(failure_fd, libc::F_DUPFD_CLOEXEC, 6);
            if failure_copy < 0 {
                let error = std::io::Error::last_os_error();
                libc::close(exit_copy);
                return Err(error);
            }
            if libc::dup2(exit_copy, CHILD_EXIT_FD) < 0
                || libc::dup2(failure_copy, CHILD_FAILURE_FD) < 0
            {
                let error = std::io::Error::last_os_error();
                libc::close(exit_copy);
                libc::close(failure_copy);
                return Err(error);
            }
            libc::close(exit_copy);
            libc::close(failure_copy);
            mark_extra_fds_cloexec(&open_fds)
        });
    }
    Ok((CHILD_EXIT_FD, CHILD_FAILURE_FD))
}

/// The number of a sandbox launcher's channel to the call's SSH agent.
pub(crate) const CHILD_CHANNEL_FD: RawFd = 5;

/// [`apply_marker_fd_allowlist`] for everything that a piped command inherits.
pub(super) fn apply_pipe_io_fds(
    command: &mut Command,
    io: &crate::posix_spawn::PipeIo<'_>,
) -> Result<(), String> {
    use std::os::unix::process::CommandExt;

    apply_marker_fd_allowlist(command, io.exit, io.failure)?;
    let Some(channel) = io.channel else {
        return Ok(());
    };
    // This process holds the number for its whole life, like those below it, so that
    // no channel of `Command::spawn` can get it and be overwritten in the child.
    static RESERVED: Mutex<Option<OwnedFd>> = Mutex::new(None);
    let mut reserved = RESERVED.lock().unwrap_or_else(PoisonError::into_inner);
    if reserved.is_none() {
        // Opened close-on-exec, and so is its copy.
        let null = OwnedFd::from(File::open("/dev/null").map_err(|error| error.to_string())?);
        // SAFETY: the call takes the lowest free number from this one on, so it
        // replaces nothing, and its result is checked.
        let copy =
            unsafe { libc::fcntl(null.as_raw_fd(), libc::F_DUPFD_CLOEXEC, CHILD_CHANNEL_FD) };
        if copy < 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        // SAFETY: this descriptor is new and has no other owner.
        let copy = unsafe { OwnedFd::from_raw_fd(copy) };
        *reserved = [null, copy]
            .into_iter()
            .find(|fd| fd.as_raw_fd() == CHILD_CHANNEL_FD);
    }
    drop(reserved);
    // SAFETY: the closure uses only calls that are allowed between fork and exec.
    unsafe {
        command.pre_exec(move || {
            // The original can have the target's number itself.
            let copy = libc::fcntl(channel, libc::F_DUPFD_CLOEXEC, CHILD_CHANNEL_FD + 1);
            if copy < 0 || libc::dup2(copy, CHILD_CHANNEL_FD) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    Ok(())
}

/// Descriptors this process holds open, for its whole life, on the fixed low
/// descriptors `CHILD_EXIT_FD` (3) and `CHILD_FAILURE_FD` (4).
///
/// Every `pre_exec` hook that `dup2`s onto a fixed low descriptor shares one
/// hazard: the detached-shell marker remap above and the Linux remote strict
/// shell's failure-socket remap onto 3 in `sandbox_spawn/remote_unix.rs`.
/// `Command::spawn` creates its close-on-exec spawn-error channel (a pipe, or a
/// socket pair on Linux) after stdio setup, on the lowest free descriptors. If
/// that channel lands on a remap target, the hook's `dup2` silently closes it
/// in the child. A later pre-exec or exec failure is then reported as a
/// successful spawn that exits 1, and std's errno record is written into the
/// descriptor that replaced the channel. Owning every free target keeps the
/// channel off them.
static RESERVED_CHILD_FD_TARGETS: Mutex<Vec<OwnedFd>> = Mutex::new(Vec::new());

/// Claims each fixed child descriptor target (3 and 4) that is currently free.
/// Call it before building any `Command` whose `pre_exec` hook remaps onto one
/// of those numbers. A target another owner holds is left alone and claimed by
/// a later call once that owner closes it.
pub(crate) fn reserve_fixed_child_fd_targets() -> std::io::Result<()> {
    let mut reserved = RESERVED_CHILD_FD_TARGETS
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if reserved.len() == 2 {
        return Ok(());
    }
    let is_target = |fd: &OwnedFd| (CHILD_EXIT_FD..=CHILD_FAILURE_FD).contains(&fd.as_raw_fd());
    // std opens files close-on-exec, so no child inherits a reservation.
    let source = OwnedFd::from(File::open("/dev/null")?);
    loop {
        // F_DUPFD_CLOEXEC takes the lowest free descriptor at or above the first
        // target, so it never replaces a descriptor that another owner holds.
        let fd = unsafe { libc::fcntl(source.as_raw_fd(), libc::F_DUPFD_CLOEXEC, CHILD_EXIT_FD) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        if !is_target(&fd) {
            break;
        }
        reserved.push(fd);
    }
    if is_target(&source) {
        reserved.push(source);
    }
    Ok(())
}

/// The descriptor numbers the reservation currently owns, sorted.
#[cfg(test)]
pub(crate) fn reserved_fixed_child_fd_targets_for_test() -> Vec<RawFd> {
    let mut fds: Vec<RawFd> = RESERVED_CHILD_FD_TARGETS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .map(AsRawFd::as_raw_fd)
        .collect();
    fds.sort_unstable();
    fds
}

#[cfg(unix)]
pub(super) fn open_descriptor_snapshot() -> std::io::Result<Vec<RawFd>> {
    // Enumerate and allocate before fork: the child only visits actual descriptors,
    // not every unused number below RLIMIT_NOFILE. Descriptors opened by other
    // threads or spawn machinery after this snapshot must retain atomic CLOEXEC;
    // pre_exec hooks must not create additional inheritable descriptors. Only the
    // two explicitly remapped markers are exempt from that invariant.
    let mut fds = list_open_descriptors()?;
    fds.retain(|fd| *fd > CHILD_FAILURE_FD);
    fds.sort_unstable();
    fds.dedup();
    Ok(fds)
}

#[cfg(all(unix, not(target_os = "macos")))]
pub(crate) fn list_open_descriptors() -> std::io::Result<Vec<RawFd>> {
    let directory = if cfg!(target_os = "linux") {
        "/proc/self/fd"
    } else {
        "/dev/fd"
    };
    let mut fds = Vec::new();
    for entry in std::fs::read_dir(directory)? {
        if let Some(fd) = entry?
            .file_name()
            .to_str()
            .and_then(|name| name.parse().ok())
        {
            fds.push(fd);
        }
    }
    Ok(fds)
}

#[cfg(target_os = "macos")]
pub(crate) fn list_open_descriptors() -> std::io::Result<Vec<RawFd>> {
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct ProcFdInfo {
        fd: i32,
        fd_type: u32,
    }
    #[link(name = "proc")]
    unsafe extern "C" {
        fn proc_pidinfo(
            pid: i32,
            flavor: i32,
            arg: u64,
            buffer: *mut libc::c_void,
            size: i32,
        ) -> i32;
    }
    const PROC_PIDLISTFDS: i32 = 1;
    let pid = unsafe { libc::getpid() };
    let size = unsafe { proc_pidinfo(pid, PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0) };
    if size <= 0 {
        return Err(std::io::Error::last_os_error());
    }
    let record_size = std::mem::size_of::<ProcFdInfo>();
    let mut capacity = size as usize / record_size + 32;
    loop {
        let byte_size = capacity
            .checked_mul(record_size)
            .and_then(|bytes| i32::try_from(bytes).ok())
            .ok_or_else(|| std::io::Error::other("descriptor inventory is too large"))?;
        let mut records = vec![ProcFdInfo { fd: 0, fd_type: 0 }; capacity];
        let written = unsafe {
            proc_pidinfo(
                pid,
                PROC_PIDLISTFDS,
                0,
                records.as_mut_ptr().cast(),
                byte_size,
            )
        };
        if written <= 0 {
            return Err(std::io::Error::last_os_error());
        }
        if written >= byte_size {
            // A full buffer may omit concurrent opens. Retry with room to grow
            // rather than silently dropping the highest descriptor entries.
            capacity = capacity
                .checked_mul(2)
                .ok_or_else(|| std::io::Error::other("descriptor inventory capacity overflow"))?;
            continue;
        }
        if written as usize % record_size != 0 {
            return Err(std::io::Error::other("partial descriptor inventory record"));
        }
        return Ok(records[..written as usize / record_size]
            .iter()
            .map(|record| record.fd)
            .collect());
    }
}

#[cfg(unix)]
fn mark_extra_fds_cloexec(open_fds: &[RawFd]) -> std::io::Result<()> {
    #[cfg(target_os = "linux")]
    // CLOEXEC leaves Rust's spawn-error pipe usable until exec succeeds and
    // preserves the two marker descriptors below the range.
    if unsafe {
        libc::syscall(
            libc::SYS_close_range,
            (CHILD_FAILURE_FD + 1) as u32,
            u32::MAX,
            libc::CLOSE_RANGE_CLOEXEC,
        )
    } == 0
    {
        return Ok(());
    }
    mark_extra_fds_cloexec_fallback(open_fds)
}

#[cfg(unix)]
pub(super) fn mark_extra_fds_cloexec_fallback(open_fds: &[RawFd]) -> std::io::Result<()> {
    mark_extra_fds_cloexec_fallback_with(open_fds, |fd, operation, flags| unsafe {
        libc::fcntl(fd, operation, flags)
    })
}

#[cfg(unix)]
pub(super) fn mark_extra_fds_cloexec_fallback_with(
    fds: &[RawFd],
    mut fcntl: impl FnMut(RawFd, libc::c_int, libc::c_int) -> libc::c_int,
) -> std::io::Result<()> {
    for &fd in fds {
        let flags = fcntl(fd, libc::F_GETFD, 0);
        if flags < 0 {
            let error = std::io::Error::last_os_error();
            // The listing handle or another thread's descriptor may have closed
            // since the parent snapshot. No descriptor remains to protect then.
            if error.raw_os_error() == Some(libc::EBADF) {
                continue;
            }
            return Err(error);
        }
        if flags & libc::FD_CLOEXEC == 0 && fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) < 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;
    use std::io::{Read, Seek, SeekFrom};

    #[test]
    fn marker_allowlist_reports_exec_failure_when_marker_targets_start_free() {
        // With inherited stdio and fds 3 and 4 free, std's spawn-error channel
        // is created on the marker targets. The marker remap must not close it,
        // or an exec failure is reported as a successful spawn and std's errno
        // record is written into the failure marker.
        if !super::super::tests::isolated_descriptor_test(
            "sandbox_spawn::marker_fds::tests::marker_allowlist_reports_exec_failure_when_marker_targets_start_free",
        ) {
            return;
        }
        let move_high = |file: File| {
            let fd = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 64) };
            assert!(fd >= 64, "{}", std::io::Error::last_os_error());
            unsafe { File::from_raw_fd(fd) }
        };
        let mut exit = move_high(tempfile::tempfile().unwrap());
        let mut failure = move_high(tempfile::tempfile().unwrap());
        for target in [CHILD_EXIT_FD, CHILD_FAILURE_FD] {
            assert_eq!(
                unsafe { libc::fcntl(target, libc::F_GETFD) },
                -1,
                "fd {target} must start free so the spawn-error channel can reach it"
            );
        }
        let mut command = Command::new("/nonexistent/aft-marker-target-test");
        apply_marker_fd_allowlist(&mut command, exit.as_raw_fd(), failure.as_raw_fd()).unwrap();
        let result = command.status();
        let mut exit_bytes = Vec::new();
        let mut failure_bytes = Vec::new();
        exit.seek(SeekFrom::Start(0)).unwrap();
        failure.seek(SeekFrom::Start(0)).unwrap();
        exit.read_to_end(&mut exit_bytes).unwrap();
        failure.read_to_end(&mut failure_bytes).unwrap();
        assert!(
            matches!(&result, Err(error) if error.kind() == std::io::ErrorKind::NotFound),
            "exec failure must surface as a spawn error: {result:?}"
        );
        assert!(exit_bytes.is_empty(), "exit marker: {exit_bytes:?}");
        assert!(
            failure_bytes.is_empty(),
            "failure marker: {failure_bytes:?}"
        );
    }
}
