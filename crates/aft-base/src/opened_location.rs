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
    let location = std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()));
    #[cfg(target_os = "linux")]
    return location.map_err(|error| proc_error(error, c"/proc"));
    #[cfg(target_os = "android")]
    location
}

#[cfg(target_os = "linux")]
#[derive(Debug)]
pub(crate) struct ProcUnavailable;

#[cfg(target_os = "linux")]
pub(crate) fn proc_unavailable(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|error| error.is::<ProcUnavailable>())
}

#[cfg(target_os = "linux")]
impl std::fmt::Display for ProcUnavailable {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("/proc isn't available here")
    }
}

#[cfg(target_os = "linux")]
impl std::error::Error for ProcUnavailable {}

#[cfg(target_os = "linux")]
fn proc_error(error: io::Error, mountpoint: &std::ffi::CStr) -> io::Error {
    // A failed descriptor lookup alone doesn't prove procfs is missing.
    let mut stat = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: the path is NUL-terminated and statfs initializes stat on success.
    let missing = unsafe {
        if libc::statfs(mountpoint.as_ptr(), stat.as_mut_ptr()) == 0 {
            stat.assume_init().f_type as u64 != libc::PROC_SUPER_MAGIC as u64
        } else {
            io::Error::last_os_error().kind() == io::ErrorKind::NotFound
        }
    };
    if missing {
        io::Error::new(error.kind(), ProcUnavailable)
    } else {
        error
    }
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn missing_proc_keeps_the_path_refusal_with_mount_advice() {
    let raw = || io::Error::from_raw_os_error(libc::ENOENT);
    let temp = tempfile::tempdir().unwrap();
    use std::os::unix::ffi::OsStrExt;
    let no_proc = std::ffi::CString::new(temp.path().as_os_str().as_bytes()).unwrap();
    let path = Path::new("/project/src");
    let error = crate::opened_floor::location_unknown(path, &proc_error(raw(), &no_proc));
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    assert!(crate::opened_floor::protected_alias(&error)
        .unwrap()
        .is_location_unknown());
    assert_eq!(error.to_string(), "path '/project/src' can't be checked, because /proc isn't available here. Mount /proc in this container and try again.");
    let error = crate::opened_floor::location_unknown(path, &proc_error(raw(), c"/proc"));
    assert_eq!(error.to_string(), crate::opened_floor::LOCATION_UNKNOWN);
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

    #[derive(Clone, Copy)]
    enum Answer {
        Unsupported,
        #[cfg(target_os = "linux")]
        ProcUnavailable,
    }

    static UNNAMED: Mutex<Vec<(PathBuf, Question, Answer)>> = Mutex::new(Vec::new());

    /// Ends what [`below`] started.
    pub struct Unnamed(PathBuf);

    impl Drop for Unnamed {
        fn drop(&mut self) {
            UNNAMED
                .lock()
                .unwrap()
                .retain(|(folder, _, _)| *folder != self.0);
        }
    }

    /// Leave the questions up to `last` without an answer for every file below
    /// the existing folder `folder`, on all threads.
    #[must_use]
    pub fn below(folder: &Path, last: Question) -> Unnamed {
        answer_below(folder, last, Answer::Unsupported)
    }

    /// Simulate an unmounted `/proc` for files below `folder`.
    #[cfg(target_os = "linux")]
    #[must_use]
    pub fn without_proc_below(folder: &Path) -> Unnamed {
        answer_below(folder, Question::Usual, Answer::ProcUnavailable)
    }

    fn answer_below(folder: &Path, last: Question, answer: Answer) -> Unnamed {
        let folder = std::fs::canonicalize(folder).unwrap();
        UNNAMED.lock().unwrap().push((folder.clone(), last, answer));
        Unnamed(folder)
    }

    pub(super) fn check(file: &File, question: Question) -> io::Result<()> {
        let unnamed = UNNAMED.lock().unwrap();
        if unnamed.is_empty() {
            return Ok(());
        }
        let real = system_answer(file)?;
        if let Some((_, _, answer)) = unnamed
            .iter()
            .find(|(folder, last, _)| question <= *last && real.starts_with(folder))
        {
            return Err(match answer {
                Answer::Unsupported => io::ErrorKind::Unsupported.into(),
                #[cfg(target_os = "linux")]
                Answer::ProcUnavailable => io::Error::new(io::ErrorKind::NotFound, ProcUnavailable),
            });
        }
        Ok(())
    }
}
