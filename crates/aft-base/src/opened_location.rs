//! Where an open file really is, asked of the operating system through its
//! handle. The checks compare that with the path they judged.

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

/// The location of an open file, with every link and junction resolved.
pub fn opened_location(file: &File) -> io::Result<PathBuf> {
    #[cfg(any(test, feature = "test-support"))]
    unnamed_for_test::check(file, unnamed_for_test::Question::Usual)?;
    system_answer(file)
}

/// [`opened_location`] of a file that was opened as `named`. Some Windows
/// drives don't answer the usual question. Then the answer is put together
/// from less exact ones, as far as they prove the location.
pub fn opened_location_as(file: &File, named: &Path) -> io::Result<PathBuf> {
    let usual = opened_location(file);
    #[cfg(windows)]
    if usual.is_err() {
        return windows::other_answer(file, named);
    }
    let _ = named;
    usual
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn system_answer(file: &File) -> io::Result<PathBuf> {
    use std::os::fd::AsRawFd;
    std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

#[cfg(target_os = "macos")]
fn system_answer(file: &File) -> io::Result<PathBuf> {
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    let mut buffer = vec![0u8; libc::PATH_MAX as usize];
    // SAFETY: F_GETPATH writes at most PATH_MAX bytes, NUL-terminated, into
    // the buffer, and the descriptor stays open for the whole call.
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETPATH, buffer.as_mut_ptr()) } == -1 {
        return Err(io::Error::last_os_error());
    }
    let len = buffer
        .iter()
        .position(|byte| *byte == 0)
        .ok_or_else(|| io::Error::other("unterminated F_GETPATH result"))?;
    Ok(PathBuf::from(std::ffi::OsStr::from_bytes(&buffer[..len])))
}

/// Other Unix systems have no handle-to-path query wired up here, so the
/// read fails closed rather than trusting the path walk alone.
#[cfg(all(
    unix,
    not(any(target_os = "linux", target_os = "android", target_os = "macos"))
))]
fn system_answer(_file: &File) -> io::Result<PathBuf> {
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(windows)]
fn system_answer(file: &File) -> io::Result<PathBuf> {
    use windows_sys::Win32::Storage::FileSystem::{FILE_NAME_NORMALIZED, VOLUME_NAME_DOS};
    windows::name(file, FILE_NAME_NORMALIZED | VOLUME_NAME_DOS)
}

#[cfg(windows)]
#[path = "opened_location_windows.rs"]
mod windows;

/// Stands in for a drive or a system that can't tell where an open file is.
#[cfg(any(test, feature = "test-support"))]
pub mod unnamed_for_test {
    use super::*;
    use std::sync::Mutex;

    /// The questions in the order in which Windows is asked them. Other
    /// systems have only the first.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
    pub enum Question {
        /// The long name with a drive letter or a share.
        Usual,
        /// The long name below the device.
        Device,
        /// The name that was used, with a drive letter or a share.
        AsOpened,
        /// The name that was used, below the device.
        DeviceAsOpened,
    }

    static UNNAMED: Mutex<Vec<(PathBuf, Question)>> = Mutex::new(Vec::new());

    /// Ends what [`below`] started.
    pub struct Unnamed(PathBuf);

    impl Drop for Unnamed {
        fn drop(&mut self) {
            UNNAMED
                .lock()
                .unwrap()
                .retain(|(folder, _)| *folder != self.0);
        }
    }

    /// Leave the questions up to `last` without an answer for every file below
    /// the existing folder `folder`, on all threads.
    #[must_use]
    pub fn below(folder: &Path, last: Question) -> Unnamed {
        let folder = std::fs::canonicalize(folder).unwrap();
        UNNAMED.lock().unwrap().push((folder.clone(), last));
        Unnamed(folder)
    }

    pub(super) fn check(file: &File, question: Question) -> io::Result<()> {
        let unnamed = UNNAMED.lock().unwrap();
        if unnamed.is_empty() {
            return Ok(());
        }
        let real = system_answer(file)?;
        if unnamed
            .iter()
            .any(|(folder, last)| question <= *last && real.starts_with(folder))
        {
            return Err(io::ErrorKind::Unsupported.into());
        }
        Ok(())
    }
}
