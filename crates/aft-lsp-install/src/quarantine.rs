use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};

use crate::cache_paths::{encode_cache_key, CachePaths, INSTALL_GUARD_FILE, INSTALL_LOCK_FILE};
use crate::lock::InstallLock;

pub(crate) fn require_lock(lock: &InstallLock, paths: &CachePaths, key: &str) -> io::Result<()> {
    if lock.protects(paths, key) {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "wrong install lock for cache entry",
        ))
    }
}

pub(crate) fn github(
    lock: &InstallLock,
    paths: &CachePaths,
    repo: &str,
    id: &str,
    now: DateTime<Utc>,
    reason: impl std::fmt::Display,
) -> io::Result<()> {
    require_lock(lock, paths, repo)?;
    let dest = destination(&paths.binaries(), id, now)?;
    let source = paths.github(id);
    log::warn!(
        "LSP installer tofu_mismatch {id}: {reason}; quarantining {} -> {}",
        source.display(),
        dest.display()
    );
    fs::rename(source, dest)
}

pub(crate) fn npm(
    lock: &InstallLock,
    paths: &CachePaths,
    package: &str,
    now: DateTime<Utc>,
    reason: impl std::fmt::Display,
) -> io::Result<()> {
    require_lock(lock, paths, package)?;
    let dest = destination(&paths.packages(), package, now)?;
    let source = paths.package(package);
    log::warn!(
        "LSP installer tofu_mismatch {package}: {reason}; quarantining {} -> {}",
        source.display(),
        dest.display()
    );
    fs::create_dir(&dest)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let name = entry.file_name();
        if name != INSTALL_LOCK_FILE && name != INSTALL_GUARD_FILE {
            fs::rename(entry.path(), dest.join(name))?;
        }
    }
    Ok(())
}

fn destination(base: &Path, key: &str, now: DateTime<Utc>) -> io::Result<PathBuf> {
    let parent = base.join(".quarantine").join(encode_cache_key(key));
    fs::create_dir_all(&parent)?;
    let dest = parent.join(now.timestamp_millis().to_string());
    if dest.try_exists()? {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "quarantine destination already exists",
        ));
    }
    Ok(dest)
}
