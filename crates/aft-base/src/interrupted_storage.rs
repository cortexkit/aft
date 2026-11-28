//! Conservative liveness and path checks for interrupted storage writers.

use crate::process_identity::{ProcessIdentity, ProcessLiveness};
use crate::walk_boundary::DeviceBoundary;
use serde::{Deserialize, Serialize};
use std::fs::{self, Metadata};
use std::io::{self, Read};
use std::path::Path;
use std::time::{Duration, SystemTime};

pub const ONE_HOUR: Duration = Duration::from_secs(3600);

/// Only artifacts known to predate the current boot can be reclaimed without
/// trustworthy child identity. Their paths are never reused by a new writer.
pub fn predates_boot(modified: SystemTime, boot: Option<SystemTime>) -> bool {
    boot.is_some_and(|boot| modified < boot)
}

pub fn old_enough(modified: SystemTime, now: SystemTime, age: Duration) -> bool {
    now.duration_since(modified)
        .is_ok_and(|elapsed| elapsed >= age)
}

pub fn owned_metadata(path: &Path) -> io::Result<Metadata> {
    let meta = fs::symlink_metadata(path)?;
    #[cfg(windows)]
    let redirected = {
        use std::os::windows::fs::MetadataExt;
        meta.file_attributes() & 0x400 != 0 // FILE_ATTRIBUTE_REPARSE_POINT
    };
    #[cfg(not(windows))]
    let redirected = meta.is_symlink();
    #[cfg(unix)]
    let owned = {
        use std::os::unix::fs::MetadataExt;
        meta.uid() == unsafe { libc::geteuid() }
    };
    #[cfg(not(unix))]
    let owned = true;
    if !owned || redirected {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(meta)
}

/// Validate one storage child before opening it. Never enumerate symlinked
/// domains, or cross to a mounted filesystem inside AFT's storage.
pub fn storage_child_dir(root: &Path, name: &str) -> Option<DeviceBoundary> {
    let child = root.join(name);
    let boundary = DeviceBoundary::for_root(root).ok()?;
    (owned_metadata(root).ok()?.is_dir()
        && owned_metadata(&child).ok()?.is_dir()
        && boundary.should_descend(&child).ok()?)
    .then_some(boundary)
}

pub fn hex_name(name: &str, len: usize) -> bool {
    name.len() == len
        && name
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

pub fn exact_liveness(identity: &ProcessIdentity) -> ProcessLiveness {
    if identity.pid == 0 || identity.started_at_ms == 0 {
        return ProcessLiveness::Unknown;
    }
    match ProcessIdentity::of(identity.pid) {
        Some(current) if current.same_process(identity) => ProcessLiveness::Alive,
        Some(_) => ProcessLiveness::Gone,
        None if !crate::fs_lock::process_alive(identity.pid) => ProcessLiveness::Gone,
        None => ProcessLiveness::Unknown,
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct ArtifactOwner {
    pub owner: Option<ProcessIdentity>,
    pub child: ChildState,
}

#[derive(Clone, Serialize, Deserialize)]
pub enum ChildState {
    Pending,
    Running(ProcessIdentity),
    Finished,
}

impl ArtifactOwner {
    pub fn current(child: ChildState) -> Self {
        Self {
            owner: ProcessIdentity::of(std::process::id()),
            child,
        }
    }

    pub fn write(self, marker: &Path) -> io::Result<()> {
        crate::durability::atomic_write(
            marker,
            &serde_json::to_vec(&self)?,
            crate::durability::AtomicWriteDurability::File,
        )
    }

    pub fn read(marker: &Path) -> Option<Self> {
        const MAX_BYTES: u64 = 1024;
        let meta = owned_metadata(marker).ok()?;
        if !meta.is_file() || meta.len() > MAX_BYTES {
            return None;
        }
        let mut bytes = Vec::new();
        fs::File::open(marker)
            .ok()?
            .take(MAX_BYTES + 1)
            .read_to_end(&mut bytes)
            .ok()?;
        (bytes.len() as u64 <= MAX_BYTES)
            .then(|| serde_json::from_slice(&bytes).ok())
            .flatten()
    }

    pub fn record_child(marker: &Path, pid: u32) {
        if let Some(identity) = ProcessIdentity::of(pid) {
            let _ = Self::current(ChildState::Running(identity)).write(marker);
        }
    }
}
