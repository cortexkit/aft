//! Removing the folder of a family nobody needs.

use std::fs::{self, File};
use std::io;
use std::path::Path;
use std::sync::Arc;

use super::{WriteSession, lease, numbered_desc, read_dir, try_checkout_lock};
use crate::family::{AdvisoryLockGuard, FamilyError, HORIZON_PREFIX, MANIFEST_PREFIX};

/// Folders of a family whose whole content goes with it.
/// A dead-code rollup keeps a checkout view leased while it reads or writes.
const DISPOSABLE: [&str; 5] = ["builds", "kept", "inspect-facts", "dead-code", "used"];

impl WriteSession<'_> {
    /// Removes the family's folder when its newest generation names no
    /// checkout and no segment, no process reads the family or builds in it,
    /// and the folder holds nothing this build does not know. `callers` names
    /// files the caller itself keeps in the folder, which go with it. Returns
    /// the bytes that gave back, or `None` when the family stays, in which
    /// case at most files of ended processes were removed.
    ///
    /// # Errors
    ///
    /// When a file cannot be read or removed. What is left then is a family
    /// that never published, which a later call removes.
    pub fn remove_family(self, callers: &[&str]) -> Result<Option<u64>, FamilyError> {
        let layout = &self.family.layout;
        if self.poisoned
            || !self.base.checkouts().is_empty()
            || !self.base.segments().is_empty()
            || !self.staged_segments.is_empty()
            || !self.open_segments.is_empty()
            || !self.staged_states.is_empty()
        {
            return Ok(None);
        }
        {
            // This handle's own owner file, once no snapshot leases through
            // it, does not stand for a reader.
            let mut owner = self
                .family
                .owner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if owner
                .as_ref()
                .is_some_and(|owner| Arc::strong_count(owner) == 1)
            {
                *owner = None;
            }
        }
        let mut scan = lease::scan(layout, self.family.id)?;
        if scan.live_owners > 0 || scan.unreadable > 0 {
            return Ok(None);
        }
        for path in scan
            .dead_leases
            .drain(..)
            .chain(scan.abandoned_incoming.drain(..))
        {
            crate::fs::remove_file(&path).map_err(FamilyError::io(&path))?;
        }
        for owner in scan.dead_owners.drain(..) {
            crate::fs::remove_file(&owner.path).map_err(FamilyError::io(&owner.path))?;
        }
        for dir in layout.folders() {
            if !read_dir(&dir)?.is_empty() {
                return Ok(None);
            }
        }
        // Held until the check is complete. Afterwards only a holder of
        // `writer.lock` starts a build, and a reader of a kept graph has a
        // publication to restore it into, which this family has not.
        let mut held = Vec::new();
        for path in read_dir(&layout.dir)? {
            let name = path.file_name().and_then(|name| name.to_str());
            let Some(name) = name else { return Ok(None) };
            if name == "writer.lock"
                || name.starts_with(MANIFEST_PREFIX)
                || name.starts_with(HORIZON_PREFIX)
                || DISPOSABLE.contains(&name)
                || callers.contains(&name)
                || layout.folders().contains(&path)
            {
                continue;
            }
            // Another kind of work in this family that takes a lock.
            if !name.ends_with(".lock") || !path.is_file() {
                return Ok(None);
            }
            match free_file_lock(&path)? {
                Some(lock) => held.push(lock),
                None => return Ok(None),
            }
        }
        for checkout in read_dir_if_present(&layout.dir.join("builds"))? {
            if !checkout.is_dir() {
                return Ok(None);
            }
            match try_checkout_lock(&checkout)? {
                Some(lock) => held.push(lock),
                None => return Ok(None),
            }
            // Work a later build of the checkout can resume from.
            if read_dir(&checkout)?.iter().any(|path| path.is_dir()) {
                return Ok(None);
            }
        }
        for path in read_dir_if_present(&layout.dir.join("kept"))? {
            if path
                .extension()
                .is_some_and(|extension| extension == "lock")
            {
                match free_file_lock(&path)? {
                    Some(lock) => held.push(lock),
                    None => return Ok(None),
                }
            }
        }
        drop(held);

        // The horizons go before the manifests: a family that has a horizon
        // and no manifest would number its next generation below it, and no
        // reader could take that one.
        let mut freed = 0;
        for prefix in [HORIZON_PREFIX, MANIFEST_PREFIX] {
            for (_, path) in numbered_desc(&layout.dir, prefix)? {
                freed += bytes_of(&path);
                crate::fs::remove_file(&path).map_err(FamilyError::io(&path))?;
            }
            crate::fs::sync_dir(&layout.dir).map_err(FamilyError::io(&layout.dir))?;
        }
        for name in DISPOSABLE {
            let dir = layout.dir.join(name);
            freed += bytes_of(&dir);
            match fs::remove_dir_all(&dir) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => {
                    return Err(FamilyError::io(&dir)(error));
                }
                _ => {}
            }
        }
        // These hold nothing. A file that appeared meanwhile, such as a new
        // reader's lease, stops the removal here.
        for dir in layout.folders() {
            fs::remove_dir(&dir).map_err(FamilyError::io(&dir))?;
        }
        for path in read_dir(&layout.dir)? {
            crate::fs::remove_file(&path).map_err(FamilyError::io(&path))?;
        }
        fs::remove_dir(&layout.dir).map_err(FamilyError::io(&layout.dir))?;
        Ok(Some(freed))
    }
}

/// Takes the lock on `path` unless someone holds it.
fn free_file_lock(path: &Path) -> Result<Option<AdvisoryLockGuard>, FamilyError> {
    let file = File::options()
        .read(true)
        .write(true)
        .open(path)
        .map_err(FamilyError::io(path))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(AdvisoryLockGuard(file))),
        Err(fs::TryLockError::WouldBlock) => Ok(None),
        Err(fs::TryLockError::Error(error)) => Err(FamilyError::io(path)(error)),
    }
}

fn read_dir_if_present(dir: &Path) -> Result<Vec<std::path::PathBuf>, FamilyError> {
    if dir.is_dir() {
        read_dir(dir)
    } else {
        Ok(Vec::new())
    }
}

/// What removing `path`, a file or a folder with everything in it, frees.
/// A symbolic link counts as itself.
fn bytes_of(path: &Path) -> u64 {
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return 0;
    };
    if !metadata.is_dir() {
        return crate::fs::bytes_freed_by_removing(&metadata);
    }
    read_dir(path)
        .unwrap_or_default()
        .iter()
        .map(|path| bytes_of(path))
        .sum()
}
