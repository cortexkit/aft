//! Lookups of paths that AFT gets from a project: written in a file, or found
//! beside one. When such a path leads to a network share that nobody chose, it
//! counts as missing and nothing touches it. Elsewhere these are the lookups of
//! the standard library.

use std::fs::{Metadata, ReadDir};
use std::io;
use std::path::{Path, PathBuf};

use super::project_may_name;

/// An error as for a missing file when `path` must be left alone.
pub fn check(path: &Path) -> io::Result<()> {
    if project_may_name(path) {
        Ok(())
    } else {
        Err(io::ErrorKind::NotFound.into())
    }
}

pub fn metadata(path: impl AsRef<Path>) -> io::Result<Metadata> {
    check(path.as_ref())?;
    std::fs::metadata(path)
}

/// The metadata of a link itself.
pub fn symlink_metadata(path: impl AsRef<Path>) -> io::Result<Metadata> {
    check(path.as_ref())?;
    std::fs::symlink_metadata(path)
}

pub fn canonicalize(path: impl AsRef<Path>) -> io::Result<PathBuf> {
    check(path.as_ref())?;
    std::fs::canonicalize(path)
}

pub fn read(path: impl AsRef<Path>) -> io::Result<Vec<u8>> {
    check(path.as_ref())?;
    crate::cloud_files::require_local(path.as_ref())?;
    std::fs::read(path)
}

pub fn read_to_string(path: impl AsRef<Path>) -> io::Result<String> {
    check(path.as_ref())?;
    crate::cloud_files::require_local(path.as_ref())?;
    std::fs::read_to_string(path)
}

pub fn read_dir(path: impl AsRef<Path>) -> io::Result<ReadDir> {
    check(path.as_ref())?;
    std::fs::read_dir(path)
}

pub fn is_file(path: impl AsRef<Path>) -> bool {
    metadata(path).is_ok_and(|metadata| metadata.is_file())
}

pub fn is_dir(path: impl AsRef<Path>) -> bool {
    metadata(path).is_ok_and(|metadata| metadata.is_dir())
}

pub fn exists(path: impl AsRef<Path>) -> bool {
    metadata(path).is_ok()
}
