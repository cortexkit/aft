//! Hard-link checks at the remote mutation boundary, not for local edits.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;

#[cfg(unix)]
use aft_base::held_entry::EntryKind;
use aft_base::held_entry::HeldEntry;

#[doc(hidden)]
pub fn refused(path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!(
            "path '{}' is denied by the access policy floor",
            path.display()
        ),
    )
}

#[doc(hidden)]
pub fn check_open(file: &File, path: &Path) -> io::Result<()> {
    if aft_db::read_fence::remote_mutation() {
        check_count(crate::file_identity::link_count(file)?, path)?;
    }
    Ok(())
}

pub(crate) fn check_count(links: u64, path: &Path) -> io::Result<()> {
    if links != 1 {
        return Err(refused(path));
    }
    Ok(())
}

#[doc(hidden)]
pub fn check_path(path: &Path) -> io::Result<()> {
    if !aft_db::read_fence::remote_mutation() {
        return Ok(());
    }
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if metadata.is_dir() {
        return Ok(());
    }
    #[cfg(unix)]
    if !metadata.is_file() {
        use std::os::unix::fs::MetadataExt;
        return check_count(metadata.nlink(), path);
    }
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        #[cfg(target_os = "linux")]
        const FLAGS: libc::c_int = libc::O_PATH | libc::O_NOFOLLOW;
        #[cfg(not(target_os = "linux"))]
        const FLAGS: libc::c_int = libc::O_NOFOLLOW | libc::O_NONBLOCK;
        options.read(true).custom_flags(FLAGS);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        };
        options
            .access_mode(0)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT);
    }
    check_open(&options.open(path)?, path)
}

/// For a name-only operation, read the current entry relative to the same
/// directory handle used by the syscall. POSIX has no unlink-by-inode API.
#[cfg(unix)]
#[doc(hidden)]
pub fn check_at(dir: std::os::fd::RawFd, name: &std::ffi::CStr, path: &Path) -> io::Result<()> {
    if !aft_db::read_fence::remote_mutation() {
        return Ok(());
    }
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: the caller holds the parent open and provides one name.
    let status = unsafe {
        libc::fstatat(
            dir,
            name.as_ptr(),
            stat.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if status != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a successful fstatat initialized the structure.
    check_count(unsafe { stat.assume_init() }.st_nlink as u64, path)
}

/// [`check_path`] for a name in a folder that is held open.
#[doc(hidden)]
pub fn check_entry(entry: &HeldEntry) -> io::Result<()> {
    if !aft_db::read_fence::remote_mutation() {
        return Ok(());
    }
    #[cfg(unix)]
    {
        if matches!(entry.kind()?, None | Some(EntryKind::Folder)) {
            return Ok(());
        }
        let (folder, name) = entry.at()?;
        check_at(folder, &name, entry.shown())
    }
    #[cfg(not(unix))]
    check_path(&entry.location())
}

/// Remove the file or link at `path` from the folder that was checked for it.
#[doc(hidden)]
pub fn unlink(path: &Path) -> io::Result<()> {
    unlink_if(path, || Ok(()))
}

/// Like [`unlink`], but only if `still_expected` passes. It runs as the last
/// thing before the removal.
#[doc(hidden)]
pub fn unlink_if(path: &Path, still_expected: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
    aft_base::settings_approval::before_remove(path)?;
    let entry = HeldEntry::of(path)?;
    #[cfg(windows)]
    if aft_db::read_fence::remote_mutation() {
        use super::delete_tree_win::{dispose, location, open_entry};
        let file = open_entry(&entry.location())?;
        if location(&file, &entry.location())? != entry.compared_location() {
            return Err(refused(path));
        }
        check_open(&file, path)?;
        still_expected()?;
        return dispose(&file);
    }
    check_entry(&entry)?;
    still_expected()?;
    entry.remove_file()
}

/// Put back the content that `path` had. A rollback is a source write like any
/// other, with the same checks of the place it lands in.
#[doc(hidden)]
pub fn restore(path: &Path, bytes: &[u8]) -> io::Result<()> {
    super::atomic_write_source(path, bytes).map(|_| ())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn remote_unlink_refuses_a_multiply_linked_entry() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        let alias = dir.path().join("alias");
        fs::write(&target, b"original").unwrap();
        fs::hard_link(&target, &alias).unwrap();
        let result = aft_db::read_fence::with_remote_mutation(true, || unlink(&alias));
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(fs::read(&target).unwrap(), b"original");
        assert_eq!(fs::read(&alias).unwrap(), b"original");
    }

    #[test]
    fn remote_edit_checks_the_in_place_writer_and_local_edit_keeps_links() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        let alias = dir.path().join("alias");
        fs::write(&target, b"original").unwrap();
        fs::hard_link(&target, &alias).unwrap();
        let error = aft_db::read_fence::with_remote_mutation(true, || {
            super::super::write_source_in_place(
                &HeldEntry::of(&target).unwrap(),
                &fs::metadata(&target).unwrap(),
                b"blocked",
                &mut |_, _| panic!("multi-link descriptor reached the source writer"),
                Vec::new(),
                None,
                &super::super::expects_nothing,
            )
        })
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(error.to_string(), refused(&target).to_string());
        assert_eq!(fs::read(&target).unwrap(), b"original");
        assert_eq!(fs::read(&alias).unwrap(), b"original");

        let opened = File::open(&target).unwrap();
        fs::remove_file(&target).unwrap();
        fs::hard_link(&alias, dir.path().join("second-alias")).unwrap();
        fs::write(&target, b"new name").unwrap();
        // The displayed path is now single-link, but the opened inode is not.
        assert!(
            aft_db::read_fence::with_remote_mutation(true, || check_open(&opened, &target))
                .is_err()
        );
        assert_eq!(
            super::super::atomic_write_source(&alias, b"local contents")
                .unwrap()
                .mode,
            super::super::SourceWriteMode::InPlace
        );
        assert_eq!(
            fs::read(dir.path().join("second-alias")).unwrap(),
            b"local contents"
        );
        assert_eq!(fs::read(target).unwrap(), b"new name");
    }
}
