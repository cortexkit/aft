use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use aft_base::file_identity::FileIdentity;
use aft_base::held_entry::{EntryKind, HeldEntry};

use super::{refuse_storage_path, AftError};

use crate::edit::mutation::RestoreVersion;
pub type ApprovedLiveVersions = Arc<std::collections::BTreeMap<PathBuf, RestoreVersion>>;

thread_local! {
    static LIVE_APPROVAL: std::cell::RefCell<Option<ApprovedLiveVersions>> = const { std::cell::RefCell::new(None) };
}

pub(super) fn with_approved_live<T>(versions: ApprovedLiveVersions, run: impl FnOnce() -> T) -> T {
    struct Reset(Option<ApprovedLiveVersions>);
    impl Drop for Reset {
        fn drop(&mut self) {
            LIVE_APPROVAL.replace(self.0.take());
        }
    }
    let _reset = Reset(LIVE_APPROVAL.replace(Some(versions)));
    run()
}

fn check_approved_live(path: &Path) -> Result<(), AftError> {
    LIVE_APPROVAL.with_borrow(|versions| {
        if let Some(version) = versions.as_ref().and_then(|versions| versions.get(path)) {
            version.check(path)?;
        }
        Ok(())
    })
}

pub(super) fn changed(path: &Path) -> AftError {
    AftError::FileChangedSinceRead {
        path: path.display().to_string(),
    }
}

pub(super) fn io_error(path: &Path, error: impl std::fmt::Display) -> AftError {
    AftError::IoError {
        path: path.display().to_string(),
        message: error.to_string(),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Version {
    pub(super) identity: FileIdentity,
    pub(super) kind: EntryKind,
    size: u64,
    mode: u32,
    modified: (i64, i64),
    changed: (i64, i64),
    links: u64,
}

impl Version {
    pub(super) fn read(entry: &HeldEntry) -> io::Result<Option<Self>> {
        match Self::stat(entry) {
            Ok(version) => Ok(Some(version)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub(super) fn at_path(path: &Path) -> io::Result<Option<Self>> {
        match HeldEntry::of(path) {
            Ok(entry) => Self::read(&entry),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    #[cfg(unix)]
    #[allow(clippy::unnecessary_cast)]
    fn stat(entry: &HeldEntry) -> io::Result<Self> {
        let (parent, name) = entry.at()?;
        let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: the folder descriptor and name are valid while `entry` lives;
        // fstatat initializes the result on success.
        let stat = unsafe {
            if libc::fstatat(
                parent,
                name.as_ptr(),
                stat.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            ) != 0
            {
                return Err(io::Error::last_os_error());
            }
            stat.assume_init()
        };
        Ok(Self {
            identity: FileIdentity::Known {
                volume: stat.st_dev as u64,
                index: stat.st_ino as u64,
            },
            kind: match stat.st_mode & libc::S_IFMT {
                libc::S_IFREG => EntryKind::File,
                libc::S_IFLNK => EntryKind::Link,
                libc::S_IFDIR => EntryKind::Folder,
                _ => EntryKind::Other,
            },
            size: stat.st_size as u64,
            mode: stat.st_mode as u32,
            modified: (stat.st_mtime as i64, stat.st_mtime_nsec as i64),
            changed: (stat.st_ctime as i64, stat.st_ctime_nsec as i64),
            links: stat.st_nlink as u64,
        })
    }

    #[cfg(not(unix))]
    fn stat(entry: &HeldEntry) -> io::Result<Self> {
        let (metadata, identity) = aft_base::file_identity::symlink_metadata(&entry.location())?;
        let modified = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or((0, 0), |time| {
                (time.as_secs() as i64, i64::from(time.subsec_nanos()))
            });
        Ok(Self {
            identity,
            kind: if metadata.is_symlink() {
                EntryKind::Link
            } else if metadata.is_file() {
                EntryKind::File
            } else if metadata.is_dir() {
                EntryKind::Folder
            } else {
                EntryKind::Other
            },
            size: metadata.len(),
            mode: u32::from(metadata.permissions().readonly()),
            modified,
            changed: (0, 0),
            links: 0,
        })
    }

    pub(super) fn same_directory(&self, now: &Self) -> bool {
        self.kind == EntryKind::Folder
            && now.kind == EntryKind::Folder
            && self.identity == now.identity
            && self.mode == now.mode
    }

    // Unlinking another name updates ctime, but not the surviving file's bytes.
    pub(super) fn same_after_link_change(&self, now: &Self, delta: i64) -> bool {
        self.identity == now.identity
            && self.kind == now.kind
            && self.size == now.size
            && self.mode == now.mode
            && self.modified == now.modified
            && (self.links == 0 || self.links.checked_add_signed(delta) == Some(now.links))
    }

    pub(super) fn saved_mode(&self) -> Option<u32> {
        cfg!(unix).then_some(self.mode)
    }
}

pub(super) struct Capture {
    pub(super) version: Option<Version>,
    pub(super) state: State,
}

pub(super) enum State {
    Missing,
    Regular { bytes: Arc<[u8]>, mode: Option<u32> },
    Symlink { target: PathBuf },
    Directory,
    Other,
}

impl Capture {
    pub(super) fn read(path: &Path) -> Result<Self, AftError> {
        refuse_storage_path(path)?;
        check_approved_live(path)?;
        let captured = match HeldEntry::of(path) {
            Ok(entry) => Self::read_held(&entry),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Self {
                version: None,
                state: State::Missing,
            }),
            Err(error) => Err(io_error(path, error)),
        }?;
        check_approved_live(path)?;
        Ok(captured)
    }

    fn read_held(entry: &HeldEntry) -> Result<Self, AftError> {
        let failed = |error| io_error(entry.shown(), error);
        let version = Version::read(entry).map_err(failed)?;
        let state = match version.as_ref() {
            None => State::Missing,
            Some(version) => match version.kind {
                EntryKind::File => State::Regular {
                    bytes: read_file(entry).map_err(failed)?.into(),
                    mode: version.saved_mode(),
                },
                EntryKind::Link => State::Symlink {
                    target: entry.read_link().map_err(failed)?,
                },
                EntryKind::Folder => State::Directory,
                EntryKind::Other => State::Other,
            },
        };
        if version != Version::read(entry).map_err(failed)? {
            return Err(changed(entry.shown()));
        }
        Ok(Self { version, state })
    }
}

pub(super) fn read_file(entry: &HeldEntry) -> io::Result<Vec<u8>> {
    let mut file = entry.open(true, false)?;
    if !file.metadata()?.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}
