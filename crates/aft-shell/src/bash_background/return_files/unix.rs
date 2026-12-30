//! Places a returned file on Unix, through directory descriptors.

use super::receiver::{
    before_publish_for_test, copy_staged, stopped_for_test, Publication, Recorder,
};
use super::StagingRecord;
use crate::bash_background::persistence::PinnedDir;
use std::ffi::{CString, OsStr};
use std::fs;
use std::io::{self, Seek, SeekFrom};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

pub(super) type Directory = OwnedFd;

/// What is at a name, or an open file, without following a symlink.
pub(super) struct Entry(libc::stat);

impl Entry {
    pub(super) fn len(&self) -> u64 {
        self.0.st_size as u64
    }

    pub(super) fn is_regular(&self) -> bool {
        self.0.st_mode & libc::S_IFMT == libc::S_IFREG
    }

    pub(super) fn mode(&self) -> u32 {
        u32::from(self.0.st_mode) & 0o7777
    }

    pub(super) fn same_file(&self, other: &Self) -> bool {
        self.0.st_dev == other.0.st_dev && self.0.st_ino == other.0.st_ino
    }
}

/// Whether opening a folder failed because a symlink or something else than a
/// folder now has its name.
pub(super) fn not_a_folder(error: &io::Error) -> bool {
    matches!(error.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR))
}

pub(super) fn stat_at(directory: &Directory, name: &OsStr) -> io::Result<Option<Entry>> {
    stat_name(directory.as_raw_fd(), name)
}

pub(super) fn open_existing(directory: &Directory, name: &OsStr) -> io::Result<fs::File> {
    let name = c_name(name)?;
    // SAFETY: `directory` is open and `name` outlives the call. A symlink
    // swapped in before the open is not followed; a FIFO cannot block it.
    let fd = unsafe {
        libc::openat(
            directory.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` was just opened and is owned by nothing else.
    Ok(unsafe { fs::File::from_raw_fd(fd) })
}

pub(super) fn stat_private(private: &PinnedDir, name: &OsStr) -> io::Result<Option<Entry>> {
    stat_name(private.as_raw_fd(), name)
}

/// Put the staged file at its destination. On the same filesystem it is
/// renamed there from the private folder; the rename replaces the
/// destination's directory entry, never anything it points to. On another
/// filesystem its bytes are copied first. Returns the file now at the
/// destination.
pub(super) fn publish(file: &Publication<'_>, record: &mut Recorder<'_>) -> io::Result<Entry> {
    let staged = stat_file(file.staged)?;
    if stat_file_dev(file.directory.as_raw_fd())? == staged.0.st_dev {
        file.staged
            .set_permissions(fs::Permissions::from_mode(file.mode))?;
        file.check_local_file()?;
        match put_at(
            file.only_new,
            file.private.as_raw_fd(),
            file.staged_name,
            file.directory.as_raw_fd(),
            file.name,
        ) {
            Ok(()) => return Ok(staged),
            // Separate mounts can share a device number but still reject a rename.
            Err(error) if error.raw_os_error() == Some(libc::EXDEV) => {}
            Err(error) => return Err(error),
        }
    }
    copy_and_publish(file, record)
}

/// Copy the staged bytes to the destination on another filesystem and
/// publish them in one step: write a recorded temp file, created
/// exclusively through the destination directory's handle without
/// following a symlink, set its mode and sync it through its own
/// handle, then rename it over the destination within that directory.
///
/// The temp name sits in a directory sandboxed commands can write, so
/// one could swap it before the rename. That can at worst put a link
/// or another file at the destination, a path the same command could
/// already write directly; nothing outside the project is opened or
/// changed, and the identity check after the rename then reports the
/// path as not returned.
fn copy_and_publish(file: &Publication<'_>, record: &mut Recorder<'_>) -> io::Result<Entry> {
    let temp = file.staged_name;
    let temp_path = file.directory_path.join(temp);
    let directory = file.directory.as_raw_fd();
    // Saved before the temp file exists, so a restart can remove it.
    record(&StagingRecord {
        files: vec![temp_path.clone()],
        dirs: Vec::new(),
    })?;
    let mut out = create_exclusive_at(directory, temp, 0o600)?;
    let written = stat_file(&out)?;
    let published = (|| {
        let mut source = file.staged.try_clone()?;
        source.seek(SeekFrom::Start(0))?;
        copy_staged(&mut source, &mut out)?;
        out.set_permissions(fs::Permissions::from_mode(file.mode))?;
        aft_store::sync::sync_all(&out, &temp_path)?;
        before_publish_for_test(&temp_path)?;
        file.check_local_file()?;
        put_at(file.only_new, directory, temp, directory, file.name)
    })();
    if let Err(error) = published {
        if !stopped_for_test(&error) {
            // Remove only the temp file created here, never an entry
            // put in its place.
            if stat_name(directory, temp)
                .ok()
                .flatten()
                .is_some_and(|entry| entry.same_file(&written))
            {
                let _ = unlink_at(directory, temp);
            }
        }
        return Err(error);
    }
    Ok(written)
}

fn c_name(name: &OsStr) -> io::Result<CString> {
    CString::new(name.as_bytes()).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))
}

pub(super) fn open_directory(path: &Path) -> io::Result<OwnedFd> {
    let path = c_name(path.as_os_str())?;
    // SAFETY: `path` is a NUL-terminated string that outlives the call.
    let fd = unsafe {
        libc::open(
            path.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` was just opened and is owned by nothing else.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

pub(super) fn open_directory_at(parent: &OwnedFd, name: &OsStr) -> io::Result<OwnedFd> {
    let name = c_name(name)?;
    // SAFETY: `parent` is an open directory and `name` outlives the call.
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` was just opened and is owned by nothing else.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

pub(super) fn make_directory_at(parent: &OwnedFd, name: &OsStr) -> io::Result<()> {
    let name = c_name(name)?;
    // SAFETY: `parent` is an open directory and `name` outlives the call.
    if unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), 0o755) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub(super) fn create_exclusive_at(
    directory: RawFd,
    name: &OsStr,
    mode: libc::c_uint,
) -> io::Result<fs::File> {
    let name = c_name(name)?;
    // SAFETY: `directory` is an open directory and `name` outlives the call.
    let fd = unsafe {
        libc::openat(
            directory,
            name.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            mode,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` was just opened and is owned by nothing else.
    Ok(unsafe { fs::File::from_raw_fd(fd) })
}

/// The entry `name` in `directory`, not following a symlink; `None` when
/// there is no such entry.
fn stat_name(directory: RawFd, name: &OsStr) -> io::Result<Option<Entry>> {
    let name = c_name(name)?;
    let mut entry = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: the pointers are valid for the call; `entry` is written by it.
    let result = unsafe {
        libc::fstatat(
            directory,
            name.as_ptr(),
            entry.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if result != 0 {
        let error = io::Error::last_os_error();
        return if error.kind() == io::ErrorKind::NotFound {
            Ok(None)
        } else {
            Err(error)
        };
    }
    // SAFETY: `fstatat` succeeded, so it initialised `entry`.
    Ok(Some(Entry(unsafe { entry.assume_init() })))
}

/// The open file itself, whatever its name now leads to.
pub(super) fn stat_file(file: &fs::File) -> io::Result<Entry> {
    let mut entry = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: `file` is open and `entry` is written by the call.
    if unsafe { libc::fstat(file.as_raw_fd(), entry.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fstat` succeeded, so it initialised `entry`.
    Ok(Entry(unsafe { entry.assume_init() }))
}

/// Give the file its name at the destination. A link, unlike a rename, fails
/// when a file has that name already.
fn put_at(
    only_new: bool,
    from_dir: RawFd,
    from: &OsStr,
    to_dir: RawFd,
    to: &OsStr,
) -> io::Result<()> {
    if !only_new {
        return rename_at(from_dir, from, to_dir, to);
    }
    #[cfg(test)]
    if from_dir != to_dir && super::receiver::copies_for_test() {
        return Err(io::Error::from_raw_os_error(libc::EXDEV));
    }
    let (from_name, to_name) = (c_name(from)?, c_name(to)?);
    // SAFETY: both directories are open and both names outlive the call.
    if unsafe { libc::linkat(from_dir, from_name.as_ptr(), to_dir, to_name.as_ptr(), 0) } != 0 {
        return Err(io::Error::last_os_error());
    }
    unlink_at(from_dir, from)
}

fn rename_at(from_dir: RawFd, from: &OsStr, to_dir: RawFd, to: &OsStr) -> io::Result<()> {
    #[cfg(test)]
    if from_dir != to_dir && super::receiver::copies_for_test() {
        return Err(io::Error::from_raw_os_error(libc::EXDEV));
    }
    let from = c_name(from)?;
    let to = c_name(to)?;
    // SAFETY: both directories are open and both names outlive the call.
    if unsafe { libc::renameat(from_dir, from.as_ptr(), to_dir, to.as_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub(super) fn unlink_at(directory: RawFd, name: &OsStr) -> io::Result<()> {
    let name = c_name(name)?;
    // SAFETY: `directory` is open and `name` outlives the call.
    if unsafe { libc::unlinkat(directory, name.as_ptr(), 0) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn stat_file_dev(fd: RawFd) -> io::Result<libc::dev_t> {
    let mut entry = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: `fd` is open and `entry` is written by the call.
    if unsafe { libc::fstat(fd, entry.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fstat` succeeded, so it initialised `entry`.
    Ok(unsafe { entry.assume_init() }.st_dev)
}
