//! Recognize writes that failed because storage space or quota ran out.

use std::{error::Error, io};

mod free_space;
pub use free_space::available_bytes;
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub use free_space::support::{free_bytes_for_test, FreeBytesForTest};

/// Whether the error or one of its causes reports full storage.
pub fn is_disk_full(mut error: &(dyn Error + 'static)) -> bool {
    loop {
        if let Some(io_error) = error.downcast_ref::<io::Error>() {
            if matches!(
                io_error.kind(),
                io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded
            ) {
                return true;
            }
            #[cfg(unix)]
            if matches!(io_error.raw_os_error(), Some(libc::ENOSPC | libc::EDQUOT)) {
                return true;
            }
            #[cfg(windows)]
            if matches!(io_error.raw_os_error(), Some(112 | 39)) {
                // ERROR_DISK_FULL or ERROR_HANDLE_DISK_FULL.
                return true;
            }
            if let Some(inner) = io_error.get_ref() {
                error = inner;
                continue;
            }
        }
        if let Some(rusqlite::Error::SqliteFailure(code, _)) =
            error.downcast_ref::<rusqlite::Error>()
        {
            if code.code == rusqlite::ErrorCode::DiskFull {
                return true;
            }
        }
        let Some(source) = error.source() else {
            return false;
        };
        error = source;
    }
}

#[cfg(any(test, feature = "test-support"))]
mod injection {
    use std::{
        io,
        path::{Path, PathBuf},
        sync::Mutex,
    };

    static FAILURES: Mutex<Vec<(PathBuf, &'static str)>> = Mutex::new(Vec::new());

    #[derive(Debug)]
    pub struct DiskFullGuard(PathBuf, &'static str);

    impl Drop for DiskFullGuard {
        fn drop(&mut self) {
            FAILURES
                .lock()
                .unwrap()
                .retain(|entry| entry != &(self.0.clone(), self.1));
        }
    }

    pub fn fail_write_for_test(path: &Path, step: &'static str) -> DiskFullGuard {
        let path = path.canonicalize().unwrap();
        FAILURES.lock().unwrap().push((path.clone(), step));
        DiskFullGuard(path, step)
    }

    pub fn inject_for_test(path: &Path, step: &str) -> io::Result<()> {
        let failures = FAILURES.lock().unwrap();
        if !failures.is_empty()
            && path.canonicalize().is_ok_and(|path| {
                failures
                    .iter()
                    .any(|(root, name)| *name == step && path.starts_with(root))
            })
        {
            return Err(io::Error::from(io::ErrorKind::StorageFull));
        }
        Ok(())
    }
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub use injection::{fail_write_for_test, inject_for_test, DiskFullGuard};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disk_full_classifies_quota_and_full_without_matching_strings() {
        for kind in [io::ErrorKind::StorageFull, io::ErrorKind::QuotaExceeded] {
            assert!(is_disk_full(&io::Error::from(kind)));
            assert!(is_disk_full(&io::Error::other(io::Error::from(kind))));
        }
        #[cfg(unix)]
        for code in [libc::ENOSPC, libc::EDQUOT] {
            assert!(is_disk_full(&io::Error::from_raw_os_error(code)));
        }
        #[cfg(windows)]
        for code in [39, 112] {
            assert!(is_disk_full(&io::Error::from_raw_os_error(code)));
        }
        assert!(!is_disk_full(&io::Error::other("disk full")));
        assert!(is_disk_full(&rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_FULL),
            None,
        )));
    }
}
