//! Local versions of `return_paths` files that changed while the job ran.
//!
//! The build server works on a copy of the project, so a file it returns
//! contains nothing of what was written here since that copy was taken. Such a
//! local file stays as it is, and the returned one is written beside it.

use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{self, Read};
use std::path::Path;
use std::time::{Duration, UNIX_EPOCH};

/// What tells one version of a file from another without reading it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct FileStamp {
    size: u64,
    modified_s: i64,
    modified_ns: i64,
    inode: u64,
}

/// What a returned file did to a newer local version. Only read: AFT 0.75.0 and
/// earlier replaced that version, and their saved reports still say so.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[doc(hidden)]
pub enum ReplacedVersion {
    /// It is in the chat's undo history.
    Saved,
    /// Undo history was off, or the file is one it doesn't keep.
    NotSaved,
}

/// Each requested file as it is now; `None` for one that doesn't exist.
pub(crate) fn stamp_paths(workdir: &Path, paths: &[String]) -> Vec<Option<FileStamp>> {
    paths
        .iter()
        .map(|path| stamp(&workdir.join(path)))
        .collect()
}

#[cfg(unix)]
fn stamp(path: &Path) -> Option<FileStamp> {
    use std::os::unix::fs::MetadataExt;
    let metadata = fs::symlink_metadata(path).ok()?;
    Some(FileStamp {
        size: metadata.size(),
        modified_s: metadata.mtime(),
        modified_ns: metadata.mtime_nsec(),
        inode: metadata.ino(),
    })
}

#[cfg(windows)]
fn stamp(path: &Path) -> Option<FileStamp> {
    use crate::file_identity::{symlink_metadata, FileIdentity};
    use std::os::windows::fs::MetadataExt;
    /// Windows counts file times in steps of 100 ns.
    const STEPS_PER_SECOND: u64 = 10_000_000;
    let (metadata, identity) = symlink_metadata(path).ok()?;
    let written = metadata.last_write_time();
    Some(FileStamp {
        size: metadata.file_size(),
        modified_s: (written / STEPS_PER_SECOND) as i64,
        modified_ns: (written % STEPS_PER_SECOND * 100) as i64,
        inode: match identity {
            FileIdentity::Known { index, .. } => index,
            FileIdentity::Unavailable => 0,
        },
    })
}

/// Tells which local files are newer than those in the job's copy.
pub(crate) struct LocalEdits {
    /// The requested files at submission, in request order. Empty for a
    /// task submitted before AFT recorded them.
    pub(crate) submitted: Vec<Option<FileStamp>>,
    /// When the task started, in Unix milliseconds.
    pub(crate) started_at_ms: u64,
}

impl LocalEdits {
    /// Whether the file at `path`, the requested one at `index`, exists and was
    /// written after the job's copy was taken. When that can't be found out,
    /// it counts as newer: the returned file can be made again, this one can't.
    pub(crate) fn is_newer(&self, index: usize, path: &Path) -> bool {
        let metadata = match fs::symlink_metadata(path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return false,
            Err(_) => return true,
            Ok(metadata) => metadata,
        };
        match self.submitted.get(index) {
            Some(submitted) => stamp(path) != *submitted,
            None => metadata.modified().map_or(true, |modified| {
                modified > UNIX_EPOCH + Duration::from_millis(self.started_at_ms)
            }),
        }
    }
}

#[cfg(unix)]
fn read_exact_at(file: &fs::File, bytes: &mut [u8], offset: u64) -> io::Result<()> {
    std::os::unix::fs::FileExt::read_exact_at(file, bytes, offset)
}

#[cfg(windows)]
fn read_exact_at(mut file: &fs::File, bytes: &mut [u8], offset: u64) -> io::Result<()> {
    use std::io::{Seek, SeekFrom};
    file.seek(SeekFrom::Start(offset))?;
    file.read_exact(bytes)
}

/// Whether the file at `path` has the same bytes as the returned one.
pub(crate) fn same_bytes(path: &Path, returned: &fs::File) -> io::Result<bool> {
    let mut local = fs::File::open(path)?;
    if local.metadata()?.len() != returned.metadata()?.len() {
        return Ok(false);
    }
    let mut offset = 0;
    let mut local_bytes = vec![0; 64 * 1024];
    let mut returned_bytes = vec![0; 64 * 1024];
    loop {
        let count = local.read(&mut local_bytes)?;
        if count == 0 {
            return Ok(true);
        }
        read_exact_at(returned, &mut returned_bytes[..count], offset)?;
        if local_bytes[..count] != returned_bytes[..count] {
            return Ok(false);
        }
        offset += count as u64;
    }
}
