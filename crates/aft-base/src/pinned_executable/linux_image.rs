//! Private Linux launcher images, shared by daemons started from the same inode.

use super::{create_task_lease, TASK_LEASE};
use std::fs::{self, File, Metadata, Permissions};
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

mod cleanup;
pub use cleanup::ImageCleanup;

const IMAGES: &str = "aft-images";
const PROGRAM: &str = "aft";
const IMAGE_LOCK: &str = "image.lock";

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct PinIdentity(u64, u64);

impl PinIdentity {
    fn from_metadata(metadata: &Metadata) -> Self {
        Self(metadata.dev(), metadata.ino())
    }

    pub(super) fn matches(self, metadata: &Metadata) -> bool {
        metadata.is_file() && self == Self::from_metadata(metadata)
    }
}

pub(super) struct ImageKey {
    device: u64,
    inode: u64,
    size: u64,
    modified_secs: i64,
    modified_nanos: i64,
}

impl ImageKey {
    pub(super) fn new(source: &File) -> io::Result<Self> {
        let metadata = source.metadata()?;
        Ok(Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            size: metadata.size(),
            modified_secs: metadata.mtime(),
            modified_nanos: metadata.mtime_nsec(),
        })
    }

    fn directory_name(&self) -> String {
        format!(
            "{:x}-{:x}-{:x}-{:x}-{:x}",
            self.device, self.inode, self.size, self.modified_secs, self.modified_nanos
        )
    }

    fn matches_pin(&self, metadata: &Metadata) -> bool {
        metadata.is_file()
            && metadata.mode() & 0o7777 == 0o500
            && metadata.size() == self.size
            && (metadata.dev(), metadata.ino()) != (self.device, self.inode)
    }

    pub(super) fn pin(
        &self,
        run: &Path,
        source: &File,
        owner: &Path,
    ) -> io::Result<(PathBuf, PinIdentity)> {
        self.pin_with(run, source, Some(owner), reflink)
    }

    fn pin_with(
        &self,
        run: &Path,
        source: &File,
        owner: Option<&Path>,
        clone_image: impl FnOnce(&File, &File) -> io::Result<()>,
    ) -> io::Result<(PathBuf, PinIdentity)> {
        let directory = image_directory(run, &self.directory_name())?;
        let _lock = lock_for_publish(&directory)?;
        let destination = directory.join(PROGRAM);
        match fs::symlink_metadata(&destination) {
            Ok(metadata) if self.matches_pin(&metadata) => {
                retain_for_owner(&directory, owner)?;
                return Ok((destination, PinIdentity::from_metadata(&metadata)));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }

        let temporary = directory.join("aft.part");
        // A daemon killed while copying may have left this file behind. Only
        // the lock holder may remove it or publish the completed executable.
        match fs::remove_file(&temporary) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let result = publish(source, &temporary, &destination, clone_image);
        if result.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        result?;
        retain_for_owner(&directory, owner)?;
        let identity = PinIdentity::from_metadata(&destination.symlink_metadata()?);
        Ok((destination, identity))
    }
}

fn image_directory(run: &Path, name: &str) -> io::Result<PathBuf> {
    let images = run.join(IMAGES);
    open_private_dir(&images)?;
    let directory = images.join(name);
    match directory.symlink_metadata() {
        Ok(meta) if meta.is_dir() => return Ok(directory),
        Ok(_) => return Err(io::Error::other("Linux image path is not a directory")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    // Publish the lease and its directory together. An existing directory
    // without a lease can still be the target of an older task's symlink,
    // even if its executable is missing and a daemon is about to repair it.
    let staging = tempfile::Builder::new()
        .prefix(".image-")
        .permissions(Permissions::from_mode(0o700))
        .tempdir_in(&images)?;
    create_task_lease(staging.path())?;
    let parent = crate::pinned_dir::PinnedDir::open(&images)?;
    let from = staging.path().file_name().expect("image staging folder");
    let entry = parent.repair_entry_for_rename(from)?;
    match parent.repair_rename_entry_to(from, &entry, &parent, name.as_ref()) {
        Ok(()) => Ok(directory),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            if directory.symlink_metadata()?.is_dir() {
                Ok(directory)
            } else {
                Err(error)
            }
        }
        Err(error) => Err(error),
    }
}

fn open_image_lock(directory: &Path, create: bool) -> io::Result<File> {
    let file = crate::private_storage::options()
        .read(true)
        .write(true)
        .create(create)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(directory.join(IMAGE_LOCK))?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("Linux image lock is not a regular file"));
    }
    Ok(file)
}

fn lock_for_publish(directory: &Path) -> io::Result<File> {
    // The lock file is never renamed or deleted, so publishers and sweepers
    // always lock the same inode, even across a removal and republication.
    let lock = open_image_lock(directory, true)?;
    lock.lock()?;
    Ok(lock)
}

fn retain_for_owner(directory: &Path, owner: Option<&Path>) -> io::Result<()> {
    let Some(owner) = owner else { return Ok(()) };
    let source = directory.join(TASK_LEASE);
    let lease = match source.symlink_metadata() {
        Ok(meta) if meta.is_file() => meta,
        Ok(_) => return Err(io::Error::other("Linux image lease is not a regular file")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let target = owner.join(TASK_LEASE);
    match fs::hard_link(source, &target) {
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            let existing = target.symlink_metadata()?;
            if PinIdentity::from_metadata(&lease).matches(&existing) {
                Ok(())
            } else {
                Err(error)
            }
        }
        result => result,
    }
}

fn open_private_dir(path: &Path) -> io::Result<()> {
    match crate::private_storage::create_dir(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            if fs::symlink_metadata(path)?.is_dir() {
                Ok(())
            } else {
                Err(error)
            }
        }
        Err(error) => Err(error),
    }
}

fn publish(
    source: &File,
    temporary: &Path,
    destination: &Path,
    clone_image: impl FnOnce(&File, &File) -> io::Result<()>,
) -> io::Result<()> {
    let mut output = crate::private_storage::options()
        .write(true)
        .create_new(true)
        .open(temporary)?;
    match clone_image(source, &output) {
        Ok(()) => {}
        Err(error)
            if matches!(
                error.raw_os_error(),
                Some(libc::EXDEV | libc::EOPNOTSUPP | libc::ENOTTY | libc::EINVAL | libc::ENOSYS)
            ) =>
        {
            output.set_len(0)?;
            copy_held_image(source, &mut output)?;
        }
        Err(error) => return Err(error),
    }
    output.set_permissions(Permissions::from_mode(0o500))?;
    aft_store::sync::sync_all(&output, temporary)?;
    // Close the writable descriptor before publication, or a concurrent
    // launch can fail with a text-file-busy error.
    drop(output);
    fs::rename(temporary, destination)
}

fn reflink(source: &File, output: &File) -> io::Result<()> {
    // SAFETY: both descriptors are held open for the duration of the ioctl.
    if unsafe { libc::ioctl(output.as_raw_fd(), libc::FICLONE, source.as_raw_fd()) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn copy_held_image(source: &File, output: &mut File) -> io::Result<()> {
    // Read positionally: a repair must not depend on the held file's cursor.
    let mut offset = 0;
    let mut buffer = [0; 64 * 1024];
    loop {
        let count = match source.read_at(&mut buffer, offset) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        if count == 0 {
            return Ok(());
        }
        output.write_all(&buffer[..count])?;
        offset += count as u64;
    }
}

/// Seed an isolated test storage root with an already-published Linux pin.
#[cfg(feature = "test-hooks")]
pub fn prepare_fixture_pin(source: &Path, seed: &Path, storage: &Path) -> io::Result<()> {
    let source = File::open(source)?;
    let key = ImageKey::new(&source)?;
    open_private_dir(seed)?;
    let (seed_image, _) = key.pin_with(seed, &source, None, reflink)?;

    crate::private_storage::open_root(storage)?;
    let run = storage.canonicalize()?.join("run");
    open_private_dir(&run)?;
    let directory = image_directory(&run, &key.directory_name())?;
    let _lock = lock_for_publish(&directory)?;

    // Link only the closed, immutable copy, not the executable the fixture
    // starts. Publication by hard link is atomic; the daemon still verifies
    // the image at its usual protected pathname before using it.
    match fs::hard_link(seed_image, directory.join(PROGRAM)) {
        Ok(()) => Ok(()),
        // Restarts must not overwrite an existing pin. When roots are on
        // different mounts the daemon can still publish its own copy.
        Err(error)
            if error.kind() == io::ErrorKind::AlreadyExists
                || error.raw_os_error() == Some(libc::EXDEV) =>
        {
            Ok(())
        }
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests;
