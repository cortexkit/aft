use std::path::Path;

/// Bytes available to this process on the filesystem holding `path`. This
/// is a retry observation, not a reserve or a prediction of write size.
pub fn available_bytes(path: &Path) -> Option<u64> {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(available) = support::available(path) {
        return available;
    }
    probe(path)
}

#[cfg(unix)]
fn probe(path: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: The path is NUL-terminated and stat is writable.
    if unsafe { libc::statvfs(path.as_ptr(), stat.as_mut_ptr()) } != 0 {
        return None;
    }
    // SAFETY: statvfs reported success and initialized the output.
    let stat = unsafe { stat.assume_init() };
    Some((stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64))
}

#[cfg(windows)]
fn probe(path: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    let path = path
        .as_os_str()
        .encode_wide()
        .chain([0])
        .collect::<Vec<_>>();
    let mut available = 0;
    // SAFETY: The path is NUL-terminated; the two unused outputs may be null.
    let ok = unsafe {
        windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(
            path.as_ptr(),
            &mut available,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    (ok != 0).then_some(available)
}

#[cfg(not(any(unix, windows)))]
fn probe(_path: &Path) -> Option<u64> {
    None
}

#[cfg(any(test, feature = "test-support"))]
pub(super) mod support {
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;

    static OVERRIDES: Mutex<BTreeMap<PathBuf, Option<u64>>> = Mutex::new(BTreeMap::new());

    #[derive(Debug)]
    pub struct FreeBytesForTest(PathBuf);

    impl FreeBytesForTest {
        pub fn set(&self, available: Option<u64>) {
            OVERRIDES.lock().unwrap().insert(self.0.clone(), available);
        }
    }

    impl Drop for FreeBytesForTest {
        fn drop(&mut self) {
            OVERRIDES.lock().unwrap().remove(&self.0);
        }
    }

    pub fn free_bytes_for_test(path: &Path, available: Option<u64>) -> FreeBytesForTest {
        let guard = FreeBytesForTest(path.canonicalize().unwrap());
        guard.set(available);
        guard
    }

    pub(super) fn available(path: &Path) -> Option<Option<u64>> {
        let overrides = OVERRIDES.lock().unwrap();
        if overrides.is_empty() {
            return None;
        }
        let path = path.canonicalize().ok()?;
        path.ancestors()
            .find_map(|path| overrides.get(path).copied())
    }
}
