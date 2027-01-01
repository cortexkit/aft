use std::fs::Metadata;
use std::path::Path;

#[cfg(not(any(unix, windows)))]
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct EntryVersion;

#[cfg(not(any(unix, windows)))]
impl EntryVersion {
    pub(crate) fn observed(_path: &Path, _metadata: &Metadata) -> Self {
        Self
    }
}

impl EntryVersion {
    pub(crate) fn still_at(&self, path: &Path) -> bool {
        std::fs::symlink_metadata(path)
            .is_ok_and(|metadata| *self == Self::observed(path, &metadata))
    }
}

#[cfg(unix)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EntryVersion {
    identity: (u64, u64),
    len: u64,
    mode: u32,
    modified: (i64, i64),
    changed: (i64, i64),
    links: u64,
}

#[cfg(unix)]
impl EntryVersion {
    pub(crate) fn observed(_path: &Path, metadata: &Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        Self {
            identity: (metadata.dev(), metadata.ino()),
            len: metadata.len(),
            mode: metadata.mode(),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
            changed: (metadata.ctime(), metadata.ctime_nsec()),
            links: metadata.nlink(),
        }
    }

    #[allow(clippy::unnecessary_cast)]
    pub(crate) fn matches(
        &self,
        current: &libc::stat,
        unlinked: Option<(u64, (i64, i64))>,
    ) -> bool {
        let (unlinked, changed) = unlinked.unwrap_or((0, self.changed));
        self.identity == (current.st_dev as u64, current.st_ino as u64)
            && self.len == current.st_size as u64
            && self.mode == current.st_mode as u32
            && self.modified == (current.st_mtime as i64, current.st_mtime_nsec as i64)
            && self.links.checked_sub(unlinked) == Some(current.st_nlink as u64)
            && changed == Self::change_time(current)
    }

    #[allow(clippy::unnecessary_cast)]
    pub(crate) fn change_time(stat: &libc::stat) -> (i64, i64) {
        (stat.st_ctime as i64, stat.st_ctime_nsec as i64)
    }

    pub(super) fn has_other_links(&self) -> bool {
        self.links > 1
    }
}

#[cfg(windows)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EntryVersion {
    identity: aft_base::file_identity::FileIdentity,
    len: u64,
    attributes: u32,
    modified: u64,
}

#[cfg(windows)]
impl EntryVersion {
    pub(crate) fn observed(path: &Path, metadata: &Metadata) -> Self {
        use aft_base::file_identity::{self, FileIdentity};
        match file_identity::symlink_metadata(path) {
            Ok((metadata, identity)) => Self::of_metadata(&metadata, identity),
            Err(_) => Self::of_metadata(metadata, FileIdentity::Unavailable),
        }
    }

    fn of_metadata(metadata: &Metadata, identity: aft_base::file_identity::FileIdentity) -> Self {
        use std::os::windows::fs::MetadataExt;
        Self {
            identity,
            len: metadata.len(),
            attributes: metadata.file_attributes(),
            modified: metadata.last_write_time(),
        }
    }

    pub(crate) fn matches(&self, current: &std::fs::File) -> bool {
        use aft_base::file_identity::FileIdentity;
        current.metadata().is_ok_and(|metadata| {
            *self == Self::of_metadata(&metadata, FileIdentity::of_file(current))
        })
    }
}
