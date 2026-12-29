use super::{open_image_lock, PinIdentity, IMAGES, PROGRAM, TASK_LEASE};
use crate::gh_shim_paths::GH_SHIMS_DIR_ENV;
use crate::pinned_executable::{cleanup, owner, task_lease, TaskLease, PINNED, TASK_IMAGE_DIR};
use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

/// A maintenance pass over the initialized Linux daemon's startup images.
pub struct ImageCleanup;

impl ImageCleanup {
    pub fn run(storage: &Path) -> io::Result<()> {
        let Some(pin) = PINNED.get() else {
            return Ok(());
        };
        let storage = storage.canonicalize()?;
        let run = storage.join("run");
        if pin.directory.parent() == Some(run.as_path()) {
            // Dead daemons' references must go before checking link counts.
            cleanup(&run)?;
            sweep(
                &storage,
                &pin.directory,
                &pin.executable,
                process_references,
            )?;
        }
        Ok(())
    }
}

fn sweep(
    storage: &Path,
    current_owner: &Path,
    current_image: &Path,
    references: impl FnOnce() -> io::Result<References>,
) -> io::Result<usize> {
    let run = storage.join("run");
    let images = run.join(IMAGES);
    let mut removed = 0;
    let mut legacy = Vec::new();
    if !images.symlink_metadata()?.is_dir() {
        return Err(io::Error::other("Linux image storage is not a directory"));
    }
    for entry in fs::read_dir(&images)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let dir = entry.path();
        let image = dir.join(PROGRAM);
        if image == current_image || !is_pin(&dir, &image) {
            continue;
        }
        match task_lease(&dir) {
            TaskLease::None => {
                if let Some(lock) = lock_unused(&image, true) {
                    legacy.push((image, lock));
                }
            }
            TaskLease::Free => {
                if let Some(lock) = lock_unused(&image, false) {
                    removed += remove_image(&image, lock);
                }
            }
            TaskLease::InUse => {}
        }
    }
    // Keep candidates locked from the owner check through the process scan.
    // An older daemon starting after the check must wait, then republish
    // before it can start a task using a removed image.
    if legacy.is_empty() || has_legacy_owner(&run, current_owner)? {
        return Ok(removed);
    }
    if let References::Images(referenced) = references()? {
        for (image, lock) in legacy {
            if image
                .symlink_metadata()
                .is_ok_and(|meta| !referenced.contains(&PinIdentity::from_metadata(&meta)))
            {
                removed += remove_image(&image, lock);
            }
        }
    }
    Ok(removed)
}

fn is_pin(dir: &Path, image: &Path) -> bool {
    let Some(name) = dir.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    let mut parts = name.split('-').map(|part| u64::from_str_radix(part, 16));
    let (Some(Ok(_)), Some(Ok(_)), Some(Ok(size)), Some(Ok(_)), Some(Ok(_)), None) = (
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
    ) else {
        return false;
    };
    image
        .symlink_metadata()
        .is_ok_and(|meta| meta.is_file() && meta.mode() & 0o7777 == 0o500 && meta.len() == size)
}

fn lock_unused(image: &Path, legacy: bool) -> Option<File> {
    let dir = image.parent().expect("executable in image directory");
    let lock = open_image_lock(dir, false).ok()?;
    lock.try_lock().ok()?;
    let unused = matches!(
        (task_lease(dir), legacy),
        (TaskLease::Free, false) | (TaskLease::None, true)
    );
    (unused && is_pin(dir, image)).then_some(lock)
}

fn remove_image(image: &Path, _lock: File) -> usize {
    let Ok(meta) = image.symlink_metadata() else {
        return 0;
    };
    // Keep the lock pathname for publishers already waiting on its inode.
    match fs::remove_file(image) {
        Ok(()) => {
            log::info!(
                "removed unused Linux executable pin {} ({} bytes)",
                image.display(),
                meta.len()
            );
            1
        }
        Err(_) => 0,
    }
}

fn has_legacy_owner(run: &Path, current_owner: &Path) -> io::Result<bool> {
    for entry in fs::read_dir(run)? {
        let entry = entry?;
        let path = entry.path();
        if path != current_owner
            && owner(&entry.file_name().to_string_lossy()).is_some()
            && !path
                .join(TASK_LEASE)
                .symlink_metadata()
                .is_ok_and(|meta| meta.is_file())
        {
            // The dead-owner pass already had its chance. An owner that
            // remains may be live, including in another PID namespace.
            return Ok(true);
        }
    }
    Ok(false)
}

enum References {
    Images(HashSet<PinIdentity>),
    Unknown,
}

fn process_references() -> io::Result<References> {
    // SAFETY: geteuid has no pointer arguments or preconditions.
    let uid = unsafe { libc::geteuid() };
    let mut images = HashSet::new();
    for entry in fs::read_dir("/proc")? {
        let entry = entry?;
        if !entry.file_name().as_bytes().iter().all(u8::is_ascii_digit) {
            continue;
        }
        let meta = match entry.metadata() {
            Ok(meta) => meta,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if meta.uid() != uid {
            continue;
        }
        // A process may have exited or may protect its environment from other
        // processes. Do not retain images for unreadable environments.
        if let Ok(environment) = fs::read(entry.path().join("environ")) {
            if collect_references(&environment, &mut images).is_err() {
                return Ok(References::Unknown);
            }
        }
    }
    Ok(References::Images(images))
}

fn collect_references(environment: &[u8], images: &mut HashSet<PinIdentity>) -> io::Result<()> {
    let mut retain = |shims: &Path| {
        let Some(task) = shims
            .parent()
            .filter(|task| task.file_name() == Some(OsStr::new(TASK_IMAGE_DIR)))
        else {
            return Ok(());
        };
        if shims.file_name() != Some(OsStr::new("shims")) {
            return Ok(());
        }
        if !task.is_absolute() {
            return Err(io::Error::other("relative task shims path"));
        }
        let meta = task.join(PROGRAM).metadata()?;
        if !meta.is_file() {
            return Err(io::Error::other("task launcher is not a regular file"));
        }
        images.insert(PinIdentity::from_metadata(&meta));
        Ok(())
    };
    // Without a task-specific gh shim path in its environment, a running
    // command cannot get back to the pinned image used to launch it.
    for entry in environment.split(|byte| *byte == 0) {
        if let Some(path) = entry.strip_prefix(b"PATH=") {
            for entry in std::env::split_paths(OsStr::from_bytes(path)) {
                retain(&entry)?;
            }
        } else if let Some(path) = entry
            .strip_prefix(GH_SHIMS_DIR_ENV.as_bytes())
            .and_then(|value| value.strip_prefix(b"="))
        {
            retain(Path::new(OsStr::from_bytes(path)))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
