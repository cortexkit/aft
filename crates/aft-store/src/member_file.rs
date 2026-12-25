//! Opening a file of a checkout exactly where the walk found it.
//!
//! The walk follows no links, but a folder can be replaced by one before the
//! file in it is opened. Its content would then be stored under the name of a
//! file of the checkout.

use std::fs::File;
use std::io;
use std::path::Path;

/// A stricter check of a file that was opened as the given path.
pub(crate) type CheckOpened = fn(&Path, &File) -> io::Result<()>;

/// Open `real`, a path without links, and refuse it if a link leads elsewhere
/// or `check` refuses it.
pub(crate) fn open(real: &Path, check: Option<CheckOpened>) -> io::Result<File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        // Do not wait for a writer if the name now leads to a pipe.
        options.custom_flags(libc::O_NONBLOCK | NO_LINKS);
    }
    let file = options.open(real)?;
    if let Some(check) = check {
        check(real, &file)?;
        // It also knows more ways to ask Windows for the location.
        if cfg!(windows) {
            return Ok(file);
        }
    }
    if is_at(&file, real)? {
        Ok(file)
    } else {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "the file is no longer where the scan found it",
        ))
    }
}

/// `O_NOFOLLOW_ANY`: the open itself fails if any part of the path is a link.
/// The location of an open file is no proof here, because macOS may answer with
/// another name of a file that has several.
#[cfg(target_os = "macos")]
const NO_LINKS: libc::c_int = 0x2000_0000;
#[cfg(all(unix, not(target_os = "macos")))]
const NO_LINKS: libc::c_int = libc::O_NOFOLLOW;

#[cfg(any(target_os = "linux", target_os = "android"))]
fn is_at(file: &File, real: &Path) -> io::Result<bool> {
    use std::os::fd::AsRawFd as _;
    std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd())).map(|at| at == real)
}

#[cfg(windows)]
fn is_at(file: &File, real: &Path) -> io::Result<bool> {
    use std::os::windows::ffi::OsStringExt as _;
    use std::os::windows::io::AsRawHandle as _;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_NAME_NORMALIZED, GetFinalPathNameByHandleW, VOLUME_NAME_DOS,
    };
    let mut buffer = vec![0u16; 512];
    loop {
        let capacity = u32::try_from(buffer.len()).map_err(io::Error::other)?;
        // SAFETY: the buffer holds `capacity` UTF-16 units and the handle is
        // open for the whole call.
        let length = unsafe {
            GetFinalPathNameByHandleW(
                file.as_raw_handle(),
                buffer.as_mut_ptr(),
                capacity,
                FILE_NAME_NORMALIZED | VOLUME_NAME_DOS,
            )
        } as usize;
        if length == 0 {
            return Err(io::Error::last_os_error());
        }
        if length < buffer.len() {
            return Ok(std::ffi::OsString::from_wide(&buffer[..length]) == real.as_os_str());
        }
        buffer.resize(length, 0);
    }
}

#[cfg(not(any(target_os = "linux", target_os = "android", windows)))]
fn is_at(_file: &File, _real: &Path) -> io::Result<bool> {
    Ok(true)
}

#[cfg(all(test, unix))]
mod tests {
    use super::open;

    #[test]
    fn a_file_behind_a_replaced_folder_is_not_opened() {
        let dir = tempfile::tempdir().expect("folder");
        let base = dir.path().canonicalize().expect("real folder");
        for folder in ["folder", "outside"] {
            std::fs::create_dir(base.join(folder)).expect("folder");
            std::fs::write(base.join(folder).join("file"), folder).expect("file");
        }
        let path = base.join("folder/file");
        assert!(open(&path, None).is_ok());
        std::fs::hard_link(&path, base.join("second")).expect("second name");
        assert!(open(&path, None).is_ok());

        std::fs::rename(base.join("folder"), base.join("kept")).expect("move");
        std::os::unix::fs::symlink(base.join("outside"), base.join("folder")).expect("link");
        assert!(open(&path, None).is_err());
    }
}
