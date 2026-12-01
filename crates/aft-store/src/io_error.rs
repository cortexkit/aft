use std::io;

/// Whether the operating system reports exhausted disk space or quota.
pub fn is_disk_full_io(error: &io::Error) -> bool {
    if matches!(
        error.kind(),
        io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded
    ) {
        return true;
    }
    #[cfg(unix)]
    if matches!(error.raw_os_error(), Some(libc::ENOSPC | libc::EDQUOT)) {
        return true;
    }
    #[cfg(windows)]
    if matches!(error.raw_os_error(), Some(112 | 39)) {
        // ERROR_DISK_FULL or ERROR_HANDLE_DISK_FULL.
        return true;
    }
    false
}
