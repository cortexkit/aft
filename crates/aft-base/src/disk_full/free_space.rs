use std::path::Path;

/// Available and total bytes on the filesystem holding an index family.
#[derive(Clone, Copy, Debug)]
pub struct VolumeSpace {
    pub available: u64,
    pub capacity: u64,
}

/// The daemon's shared low-disk enter rule: below 2 GiB or below 1% free.
pub fn is_low_disk_space(space: VolumeSpace) -> bool {
    space.available < 2 * (1 << 30) || space.available < space.capacity.div_ceil(100)
}

/// A retry observation, not a reserve or a prediction of write size.
pub fn volume_space(path: &Path) -> Option<VolumeSpace> {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(available) = support::available(path) {
        return available;
    }
    probe(path)
}

#[cfg(unix)]
fn probe(path: &Path) -> Option<VolumeSpace> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: The path is NUL-terminated and stat is writable.
    if unsafe { libc::statvfs(path.as_ptr(), stat.as_mut_ptr()) } != 0 {
        return None;
    }
    // SAFETY: statvfs reported success and initialized the output.
    let stat = unsafe { stat.assume_init() };
    Some(VolumeSpace {
        available: (stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64),
        capacity: (stat.f_blocks as u64).saturating_mul(stat.f_frsize as u64),
    })
}

#[cfg(windows)]
fn probe(path: &Path) -> Option<VolumeSpace> {
    use std::os::windows::ffi::OsStrExt;
    let path = path
        .as_os_str()
        .encode_wide()
        .chain([0])
        .collect::<Vec<_>>();
    let mut available = 0;
    let mut capacity = 0;
    // SAFETY: The path is NUL-terminated, both outputs are writable, and
    // the unused output (all free bytes, ignoring the quota) may be null.
    let ok = unsafe {
        windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(
            path.as_ptr(),
            &mut available,
            &mut capacity,
            std::ptr::null_mut(),
        )
    };
    (ok != 0).then_some(VolumeSpace {
        available,
        capacity,
    })
}

#[cfg(not(any(unix, windows)))]
fn probe(_path: &Path) -> Option<VolumeSpace> {
    None
}

#[cfg(test)]
mod low_space_tests {
    use super::{is_low_disk_space, VolumeSpace};

    const GIB: u64 = 1 << 30;

    fn low(available: u64, capacity: u64) -> bool {
        is_low_disk_space(VolumeSpace {
            available,
            capacity,
        })
    }

    #[test]
    fn disk_space_enters_low_strictly_below_two_gib_or_one_percent() {
        assert!(low(2 * GIB - 1, 100 * GIB));
        assert!(!low(2 * GIB, 100 * GIB));
        assert!(low(4 * GIB - 1, 400 * GIB));
        assert!(!low(4 * GIB, 400 * GIB));
        assert!(low(4 * GIB, 400 * GIB + 1));
    }
}

#[cfg(any(test, feature = "test-support"))]
pub(super) mod support {
    use super::VolumeSpace;
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;

    static OVERRIDES: Mutex<BTreeMap<PathBuf, Option<VolumeSpace>>> = Mutex::new(BTreeMap::new());

    #[derive(Debug)]
    pub struct FreeBytesForTest(PathBuf);

    impl FreeBytesForTest {
        pub fn set(&self, available: Option<u64>) {
            OVERRIDES.lock().unwrap().insert(
                self.0.clone(),
                available.map(|available| VolumeSpace {
                    available,
                    capacity: 1 << 40,
                }),
            );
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

    pub(super) fn available(path: &Path) -> Option<Option<VolumeSpace>> {
        let overrides = OVERRIDES.lock().unwrap();
        if overrides.is_empty() {
            return None;
        }
        let path = path.canonicalize().ok()?;
        path.ancestors()
            .find_map(|path| overrides.get(path).copied())
    }
}
