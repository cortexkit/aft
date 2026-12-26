//! Put a file that is already written over one that another program may hold
//! open, on Windows. The edit tools write their own temporary file; a caller
//! that received a file, and recorded where it put it, brings one along.

use aft_base::held_entry::HeldEntry;
use std::fs::{File, OpenOptions};
use std::io::{self, Seek, SeekFrom};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_LOCK_VIOLATION, ERROR_SHARING_VIOLATION, ERROR_USER_MAPPED_FILE,
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ, FILE_SHARE_WRITE,
};

/// How [`put_over`] stored the new contents.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Put {
    /// The finished file now has the destination's name.
    Renamed,
    /// The destination kept its own file, with the new contents in it. The
    /// finished file is still there.
    Rewritten,
}

/// Whether Windows programs can open a file under this name. Handle-relative
/// calls also create the others, and nothing could then open or delete them:
/// `con`, `name.`, or a stream of another file (`name:stream`).
pub fn is_ordinary_name(name: &std::ffi::OsStr) -> bool {
    name.to_str()
        .is_some_and(super::windows_replace::ordinary_component_preserves_name)
}

/// Give the still empty `finished` file the access rules of `destination`, so
/// its contents are never readable by more users than the file it replaces.
pub fn copy_access(destination: &Path, finished: &Path) -> io::Result<()> {
    super::windows_dacl::copy_protected(destination, finished)
}

/// Put `finished`, a complete and synced file in the same folder, over the
/// existing file `destination`.
///
/// The rename keeps the destination's times and named streams where it can.
/// It fails while a program holds the destination open without allowing its
/// deletion, as some editors and virus scanners do. It is then tried again for
/// a moment, and after that the contents are written into the open file, with
/// a recovery copy beside it for a crash in between. That is what AFT's own
/// edits do. A link, or a file with a second name, is never written through:
/// that could change a file outside this folder.
pub fn put_over(destination: &Path, finished: &Path) -> io::Result<Put> {
    if super::windows_replace::replace(destination, finished)? {
        return Ok(Put::Renamed);
    }
    let held = match crate::fs_lock::rename_over(finished, destination) {
        Ok(()) => return Ok(Put::Renamed),
        Err(error) if is_held(&error) => error,
        Err(error) => return Err(error),
    };
    // Holding this handle, which doesn't allow deletion, keeps the name on
    // this file until the write below has opened it by that name.
    let Ok(target) = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(destination)
    else {
        return Err(held);
    };
    let original = target.metadata()?;
    if !original.is_file()
        || original.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || crate::file_identity::link_count(&target)? != 1
    {
        return Err(held);
    }
    let mut source = File::open(finished)?;
    super::write_source_in_place(
        &HeldEntry::of(destination)?,
        &original,
        &[],
        &mut |file, _| {
            source.seek(SeekFrom::Start(0))?;
            io::copy(&mut source, file).map(|_| ())
        },
        Vec::new(),
        None,
        &super::expects_nothing,
    )
    // The rename's error names the cause: another program holds the file.
    .map_err(|error| if is_held(&error) { held } else { error })?;
    Ok(Put::Rewritten)
}

fn is_held(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error().map(|code| code as u32),
        Some(
            ERROR_ACCESS_DENIED
                | ERROR_SHARING_VIOLATION
                | ERROR_LOCK_VIOLATION
                | ERROR_USER_MAPPED_FILE
        )
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_DELETE;

    fn pair(folder: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
        let (destination, finished) = (folder.join("app.bin"), folder.join("new.part"));
        fs::write(&destination, b"old").unwrap();
        fs::write(&finished, b"newer").unwrap();
        (destination, finished)
    }

    fn hold(path: &Path, share: u32) -> File {
        OpenOptions::new()
            .read(true)
            .share_mode(share)
            .open(path)
            .unwrap()
    }

    #[test]
    fn a_reader_that_allows_deletion_does_not_stop_the_rename() {
        let folder = tempfile::tempdir().unwrap();
        let (destination, finished) = pair(folder.path());
        let _reader = hold(
            &destination,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
        );
        assert_eq!(put_over(&destination, &finished).unwrap(), Put::Renamed);
        assert_eq!(fs::read(&destination).unwrap(), b"newer");
        assert!(!finished.exists());
    }

    #[test]
    fn a_reader_that_forbids_deletion_gets_the_contents_in_its_open_file() {
        let folder = tempfile::tempdir().unwrap();
        let (destination, finished) = pair(folder.path());
        let _reader = hold(&destination, FILE_SHARE_READ | FILE_SHARE_WRITE);
        assert_eq!(put_over(&destination, &finished).unwrap(), Put::Rewritten);
        assert_eq!(fs::read(&destination).unwrap(), b"newer");
        assert_eq!(fs::read(&finished).unwrap(), b"newer");
        // Only the two files are left: the recovery copy is gone.
        assert_eq!(fs::read_dir(folder.path()).unwrap().count(), 2);
    }

    #[test]
    fn a_program_that_shares_nothing_keeps_the_old_file() {
        let folder = tempfile::tempdir().unwrap();
        let (destination, finished) = pair(folder.path());
        let reader = hold(&destination, 0);
        put_over(&destination, &finished).unwrap_err();
        drop(reader);
        assert_eq!(fs::read(&destination).unwrap(), b"old");
    }

    #[test]
    fn a_second_name_of_the_file_never_gets_the_contents() {
        let folder = tempfile::tempdir().unwrap();
        let (destination, finished) = pair(folder.path());
        let other_name = folder.path().join("other-name.bin");
        fs::hard_link(&destination, &other_name).unwrap();
        assert_eq!(put_over(&destination, &finished).unwrap(), Put::Renamed);
        assert_eq!(fs::read(&destination).unwrap(), b"newer");
        assert_eq!(fs::read(&other_name).unwrap(), b"old");

        fs::write(&finished, b"newest").unwrap();
        fs::hard_link(&destination, folder.path().join("third-name.bin")).unwrap();
        let _reader = hold(&destination, FILE_SHARE_READ | FILE_SHARE_WRITE);
        put_over(&destination, &finished).unwrap_err();
        assert_eq!(fs::read(&destination).unwrap(), b"newer");
    }
}
