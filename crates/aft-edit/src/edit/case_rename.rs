use std::fs;
use std::io;
use std::path::Path;

/// Distinguish a case alias from a separate file, including hard links and symlinks.
pub fn is_case_only_alias(source: &Path, destination: &Path) -> bool {
    source.file_name() != destination.file_name()
        && source
            .to_string_lossy()
            .eq_ignore_ascii_case(&destination.to_string_lossy())
        && fs::symlink_metadata(source).is_ok_and(|metadata| !metadata.file_type().is_symlink())
        && fs::symlink_metadata(destination)
            .is_ok_and(|metadata| !metadata.file_type().is_symlink())
        && fs::canonicalize(source)
            .ok()
            .zip(fs::canonicalize(destination).ok())
            .is_some_and(|(source, destination)| source == destination)
}

/// Force the directory to record the requested spelling, even if a direct
/// case-only rename would be a no-op on this filesystem.
pub fn rename(source: &Path, destination: &Path) -> io::Result<()> {
    aft_base::settings_approval::before_write(destination)?;
    let temporary =
        source.with_file_name(format!(".aft-case-rename-{}", crate::backup::new_op_id()));
    fs::create_dir(&temporary)?;
    let intermediate = temporary.join("file");
    if let Err(error) = rename_noreplace(source, &intermediate) {
        let _ = fs::remove_dir(&temporary);
        return Err(error);
    }
    if let Err(error) = rename_noreplace(&intermediate, destination) {
        if let Err(restore_error) = rename_noreplace(&intermediate, source) {
            return Err(io::Error::other(format!(
                "{error}; restore failed: {restore_error}; source retained at {}",
                intermediate.display()
            )));
        }
        let _ = fs::remove_dir(&temporary);
        return Err(error);
    }
    let _ = fs::remove_dir(&temporary);
    Ok(())
}

pub(crate) fn restore_source(
    path: &Path,
    bytes: &[u8],
    mode: Option<u32>,
) -> io::Result<super::SourceWriteOutcome> {
    // A case-only move records one backup under the original spelling. Undo
    // must restore that spelling too, including on an in-place content write.
    let renamed_from = fs::canonicalize(path)
        .ok()
        .and_then(|actual| Some(path.with_file_name(actual.file_name()?)))
        .filter(|actual| is_case_only_alias(actual, path));
    if let Some(actual) = &renamed_from {
        rename(actual, path)?;
    }
    let result = super::atomic_write_source_with_mode(path, bytes, mode);
    if let (Err(error), Some(actual)) = (&result, &renamed_from) {
        rename(path, actual).map_err(|rename| {
            io::Error::other(format!("{error}; could not restore filename: {rename}"))
        })?;
    }
    result
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn rename_noreplace(source: &Path, destination: &Path) -> io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let path = |path: &Path| {
        std::ffi::CString::new(path.as_os_str().as_bytes())
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))
    };
    let (from_dir, source, to_dir, destination) = if aft_db::read_fence::remote_mutation() {
        let (from, source_name) = super::remote_links::pin_parent(source)?;
        let (to, destination_name) = super::remote_links::pin_parent(destination)?;
        super::remote_links::check_at(from.as_raw_fd(), &source_name, source)?;
        (Some(from), source_name, Some(to), destination_name)
    } else {
        (None, path(source)?, None, path(destination)?)
    };
    let fd = |dir: &Option<crate::pinned_dir::PinnedDir>| {
        dir.as_ref().map_or(libc::AT_FDCWD, |dir| dir.as_raw_fd())
    };
    // Both names remain live through the native call. The raw Linux syscall
    // also works when the release binary links against glibc older than 2.28.
    #[cfg(target_os = "linux")]
    let result = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            fd(&from_dir),
            source.as_ptr(),
            fd(&to_dir),
            destination.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    #[cfg(target_os = "macos")]
    let result = if from_dir.is_some() {
        unsafe {
            libc::renameatx_np(
                fd(&from_dir),
                source.as_ptr(),
                fd(&to_dir),
                destination.as_ptr(),
                libc::RENAME_EXCL,
            )
        }
    } else {
        unsafe { libc::renamex_np(source.as_ptr(), destination.as_ptr(), libc::RENAME_EXCL) }
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(windows)]
pub fn rename_noreplace(source: &Path, destination: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    super::remote_links::check_path(source)?;
    let path = |path: &Path| -> io::Result<Vec<u16>> {
        let mut units: Vec<_> = path.as_os_str().encode_wide().collect();
        if units.contains(&0) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "path contains NUL",
            ));
        }
        units.push(0);
        Ok(units)
    };
    let source = path(source)?;
    let destination = path(destination)?;
    // Zero flags forbid replacement and cross-volume copying.
    let result = unsafe {
        windows_sys::Win32::Storage::FileSystem::MoveFileExW(
            source.as_ptr(),
            destination.as_ptr(),
            0,
        )
    };
    if result != 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn rename_noreplace(_source: &Path, _destination: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "exclusive rename is unavailable",
    ))
}
