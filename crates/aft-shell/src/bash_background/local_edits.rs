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

/// Bound the amount read before submitting a job, for each file and in total.
const CHECKSUM_MAX_BYTES: u64 = 64 * 1024 * 1024;
const JOB_CHECKSUM_MAX_BYTES: u64 = 256 * 1024 * 1024;

/// What tells one version of a file from another without reading it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Version {
    size: u64,
    modified_s: i64,
    modified_ns: i64,
    inode: u64,
}

/// A file as it was when its job was submitted.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct FileStamp {
    #[serde(flatten)]
    version: Version,
    /// Of its content. A branch switch and back, or a build, can write the same
    /// text again, which gives the file a new time and number. Absent for a file
    /// over the per-file or job budget, one that can't be read, and in records
    /// of an older AFT.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    checksum: Option<String>,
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
    let mut budget = JOB_CHECKSUM_MAX_BYTES;
    paths
        .iter()
        .map(|path| {
            let path = workdir.join(path);
            version(&path).map(|version| FileStamp {
                version,
                checksum: checksum(&path, version, &mut budget),
            })
        })
        .collect()
}

/// Read no more than the stamped size, even if the file grows during the read.
fn checksum(path: &Path, expected: Version, budget: &mut u64) -> Option<String> {
    if expected.size > CHECKSUM_MAX_BYTES.min(*budget) {
        return None;
    }
    let expected_file = |metadata: fs::Metadata| {
        (metadata.is_file() && metadata.len() == expected.size).then_some(())
    };
    expected_file(fs::symlink_metadata(path).ok()?)?;
    let mut options = fs::OpenOptions::new();
    options.read(true);
    // Another program can put a link or a pipe at this path after the check
    // above. Don't follow the one, and don't wait for a writer of the other.
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(
        &mut options,
        libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
    );
    #[cfg(windows)]
    std::os::windows::fs::OpenOptionsExt::custom_flags(
        &mut options,
        windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT,
    );
    let file = options.open(path).ok()?;
    expected_file(file.metadata().ok()?)?;
    let mut input = file.take(expected.size);
    let mut hasher = blake3::Hasher::new();
    let result = hasher.update_reader(&mut input);
    *budget -= expected.size - input.limit();
    result.ok()?;
    (input.limit() == 0 && version(path) == Some(expected))
        .then(|| hasher.finalize().to_hex().to_string())
}

#[cfg(unix)]
fn version(path: &Path) -> Option<Version> {
    use std::os::unix::fs::MetadataExt;
    let metadata = fs::symlink_metadata(path).ok()?;
    Some(Version {
        size: metadata.size(),
        modified_s: metadata.mtime(),
        modified_ns: metadata.mtime_nsec(),
        inode: metadata.ino(),
    })
}

#[cfg(windows)]
fn version(path: &Path) -> Option<Version> {
    use crate::file_identity::{symlink_metadata, FileIdentity};
    use std::os::windows::fs::MetadataExt;
    /// Windows counts file times in steps of 100 ns.
    const STEPS_PER_SECOND: u64 = 10_000_000;
    let (metadata, identity) = symlink_metadata(path).ok()?;
    let written = metadata.last_write_time();
    Some(Version {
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
            Some(submitted) => !submitted
                .as_ref()
                .is_some_and(|submitted| submitted.is_still_at(path)),
            None => metadata.modified().map_or(true, |modified| {
                modified > UNIX_EPOCH + Duration::from_millis(self.started_at_ms)
            }),
        }
    }
}

impl FileStamp {
    /// Whether the file at `path` still has the submitted content.
    fn is_still_at(&self, path: &Path) -> bool {
        let Some(now) = version(path) else {
            return false;
        };
        now == self.version
            || (now.size == self.version.size
                && (now.modified_s, now.modified_ns)
                    != (self.version.modified_s, self.version.modified_ns)
                && self.checksum.as_ref().is_some_and(|submitted| {
                    let mut budget = CHECKSUM_MAX_BYTES;
                    checksum(path, now, &mut budget).as_ref() == Some(submitted)
                }))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stamps_skip_files_that_would_exceed_either_checksum_budget() {
        const MIB: u64 = 1024 * 1024;
        let dir = tempfile::tempdir().unwrap();
        let paths: Vec<_> = (0..6).map(|i| format!("file-{i}")).collect();
        for (path, size) in
            paths
                .iter()
                .zip([64 * MIB + 1, 64 * MIB, 64 * MIB, 64 * MIB, 64 * MIB, 1])
        {
            fs::File::create(dir.path().join(path))
                .unwrap()
                .set_len(size)
                .unwrap();
        }
        let checksummed: Vec<_> = stamp_paths(dir.path(), &paths)
            .into_iter()
            .map(|stamp| stamp.unwrap().checksum.is_some())
            .collect();
        assert_eq!(checksummed, [false, true, true, true, true, false]);
    }
}
