//! The questions about an open file that Windows still answers where it can't
//! give the usual name: network folders below one that may not be listed, and
//! drives that were made without the system's own mount service.

use std::ffi::OsString;
use std::fs::File;
use std::io;
use std::path::{Component, Path, PathBuf, Prefix};

use windows_sys::Win32::Storage::FileSystem::{
    GetFinalPathNameByHandleW, FILE_NAME_NORMALIZED, FILE_NAME_OPENED, VOLUME_NAME_DOS,
    VOLUME_NAME_NT,
};

/// One form of the open file's name.
pub(super) fn name(file: &File, form: u32) -> io::Result<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use std::os::windows::io::AsRawHandle;
    let mut buffer = vec![0u16; 512];
    loop {
        let capacity = u32::try_from(buffer.len()).map_err(io::Error::other)?;
        // SAFETY: the buffer holds `capacity` UTF-16 units and the handle is
        // open for the whole call.
        let len = unsafe {
            GetFinalPathNameByHandleW(file.as_raw_handle(), buffer.as_mut_ptr(), capacity, form)
        } as usize;
        if len == 0 {
            return Err(io::Error::last_os_error());
        }
        if len < buffer.len() {
            return Ok(PathBuf::from(OsString::from_wide(&buffer[..len])));
        }
        // Too small: `len` is the size needed, including the terminator.
        buffer.resize(len, 0);
    }
}

/// The location of `file`, which was opened as `named`, from the names that
/// are left.
///
/// Each of them is what the system says about the open file. `named` only
/// decides how the start of the location is written, because a mapped drive or
/// a device has another name in these answers. If the file is where `named`
/// says, `named` itself is the answer, since the checks judged that spelling.
pub(super) fn other_answer(file: &File, named: &Path) -> io::Result<PathBuf> {
    let named = &crate::path_identity::normalize_path(&std::path::absolute(named)?);
    device_answer(file, named, FILE_NAME_NORMALIZED)
        .or_else(|_| drive_answer(file, named))
        .or_else(|_| device_answer(file, named, FILE_NAME_OPENED))
}

/// From the name that was used to open the file, with links resolved.
fn drive_answer(file: &File, named: &Path) -> io::Result<PathBuf> {
    #[cfg(any(test, feature = "test-support"))]
    super::unnamed_for_test::check(file, super::unnamed_for_test::Question::AsOpened)?;
    let form = FILE_NAME_OPENED | VOLUME_NAME_DOS;
    let opened = name(file, form)?;
    let root = root_of(named)?;
    let rest = open_root(&root)
        .and_then(|open| name(&open, form))
        .and_then(|at| below(&opened, &at));
    if rest.is_ok_and(|rest| same_text(&root.join(rest), named)) {
        return Ok(named.to_path_buf());
    }
    without_short_names(opened)
}

/// From the name below the device that holds the file.
fn device_answer(file: &File, named: &Path, form: u32) -> io::Result<PathBuf> {
    #[cfg(any(test, feature = "test-support"))]
    {
        use super::unnamed_for_test::{check, Question};
        check(
            file,
            if form == FILE_NAME_NORMALIZED {
                Question::Device
            } else {
                Question::DeviceAsOpened
            },
        )?;
    }
    let opened = name(file, form | VOLUME_NAME_NT)?;
    let root = root_of(named)?;
    let device = name(&open_root(&root)?, form | VOLUME_NAME_NT)?;
    if !is_whole_volume(&device, &root) {
        return Err(io::ErrorKind::Unsupported.into());
    }
    let location = root.join(below(&opened, &device)?);
    if same_text(&location, named) {
        return Ok(named.to_path_buf());
    }
    if form == FILE_NAME_OPENED {
        return without_short_names(location);
    }
    Ok(location)
}

/// The start of an absolute path: `C:\` or `\\server\share\`.
fn root_of(path: &Path) -> io::Result<PathBuf> {
    match path.components().next() {
        Some(Component::Prefix(prefix))
            if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::UNC(..)) =>
        {
            let mut root = prefix.as_os_str().to_os_string();
            root.push(r"\");
            Ok(PathBuf::from(root))
        }
        _ => Err(io::ErrorKind::Unsupported.into()),
    }
}

/// The root folder of a drive or share, which can't be a link.
fn open_root(root: &Path) -> io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .access_mode(0)
        .custom_flags(crate::pinned_dir::FILE_FLAG_BACKUP_SEMANTICS)
        .open(root)
}

/// Whether `device`, the device name of `root`, is a whole volume or the share
/// that `root` names. A drive letter can also stand for a folder. Then the
/// checked path says nothing about where that folder is.
fn is_whole_volume(device: &Path, root: &Path) -> bool {
    let device = device.to_string_lossy().to_lowercase();
    let Some(name) = device
        .trim_end_matches('\\')
        .rsplit_once(r"\device\")
        .map(|(_, name)| name)
    else {
        return false;
    };
    let root = root.to_string_lossy().to_lowercase();
    match root.strip_prefix(r"\\") {
        Some(share) => name
            .split_once('\\')
            .is_some_and(|(_, at)| at == share.trim_end_matches('\\')),
        None => !name.contains('\\'),
    }
}

/// The part of `path` below `root`, ignoring case. Both are answers of the
/// same form.
fn below(path: &Path, root: &Path) -> io::Result<PathBuf> {
    let mut rest = path.components();
    for expected in root.components() {
        let found = rest.next();
        if !found.is_some_and(|found| same_text(found.as_ref(), expected.as_ref())) {
            return Err(io::ErrorKind::Unsupported.into());
        }
    }
    Ok(rest.as_path().to_path_buf())
}

fn same_text(left: &Path, right: &Path) -> bool {
    left == right
        || left
            .to_str()
            .zip(right.to_str())
            .is_some_and(|(left, right)| left.to_lowercase() == right.to_lowercase())
}

/// Refuse a location that holds a short name such as `CLOSED~1`. The rules
/// know folders by their long names, and nothing here can translate it.
fn without_short_names(location: PathBuf) -> io::Result<PathBuf> {
    let is_short = |name: &str| {
        let base = name.split('.').next().unwrap_or(name);
        name.len() <= 12
            && base.rsplit_once('~').is_some_and(|(_, number)| {
                !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())
            })
    };
    if location
        .components()
        .any(|part| is_short(&part.as_os_str().to_string_lossy()))
    {
        return Err(io::ErrorKind::Unsupported.into());
    }
    Ok(location)
}

#[cfg(test)]
#[path = "opened_location_windows_tests.rs"]
mod tests;
