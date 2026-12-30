use super::Stop;
pub use aft_db::db::door_grants::FileIdentity;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::ffi::{OsStr, OsString};
use std::fs::{File, Metadata, OpenOptions};
use std::io;
use std::os::fd::BorrowedFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

pub(super) fn open_directory(path: &OsStr) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC)
        .open(path)
}

/// Keep the opened outside folder. After a successful comparison the child
/// enters this descriptor, not a pathname that could be replaced in the meantime.
pub fn check_directory(program: &str, path: &Path, received: BorrowedFd<'_>) -> Result<File, Stop> {
    let refused = |_| Stop::Line {
        line: directory_line(program),
    };
    let outside = open_directory(path.as_os_str()).map_err(refused)?;
    let remote = File::from(received.try_clone_to_owned().map_err(refused)?)
        .metadata()
        .map_err(refused)?;
    let local = outside.metadata().map_err(refused)?;
    if path.is_absolute() && remote.is_dir() && same_file(&remote, &local) {
        Ok(outside)
    } else {
        Err(Stop::Line {
            line: directory_line(program),
        })
    }
}

pub(super) fn directory_line(program: &str) -> String {
    format!("`{program}` can't run outside the sandbox from this folder, because the folder exists only inside. Change to a folder of the project.")
}

fn same_file(first: &Metadata, second: &Metadata) -> bool {
    first.dev() == second.dev() && first.ino() == second.ino()
}

pub(crate) fn file_identity(file: &Metadata) -> FileIdentity {
    FileIdentity {
        device: file.dev(),
        inode: file.ino(),
        size: file.size(),
        modified: (file.mtime(), file.mtime_nsec()),
        changed: (file.ctime(), file.ctime_nsec()),
    }
}

/// The found path controls how path-sensitive launchers see their name. The
/// resolved path and identity describe the executable the decision authorized.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProgramIdentity {
    pub found_path: OsString,
    pub resolved_path: OsString,
    pub file: FileIdentity,
    /// None for a system program that only root may read, such as macOS's sudo.
    pub sha256: Option<[u8; 32]>,
}

impl ProgramIdentity {
    pub fn inspect(found: &Path) -> io::Result<Self> {
        let (file, identity, resolved_path) = open_executable(found)?;
        let sha256 = file.hash_unchanged(&identity)?;
        if same_aft_image(&identity, sha256.as_ref())?
            || file_identity(&found.metadata()?) != identity
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(Self {
            found_path: found.as_os_str().to_owned(),
            resolved_path,
            file: identity,
            sha256,
        })
    }

    pub fn matches_current(&self) -> bool {
        self.matches_executable().unwrap_or(false)
    }

    fn matches_executable(&self) -> io::Result<bool> {
        let found = Path::new(&self.found_path);
        let (file, identity, resolved_path) = open_executable(found)?;
        let hash = if self.resolved_path == resolved_path && self.file == identity {
            self.sha256
        } else {
            // A program without a checksum is only known by its file.
            let hash = file.hash_unchanged(&identity)?;
            if hash.is_none() {
                return Ok(false);
            }
            hash
        };
        Ok(hash == self.sha256
            && !same_aft_image(&identity, hash.as_ref())?
            && file_identity(&found.metadata()?) == identity)
    }
}

/// An executable held open while its identity is taken.
enum Opened {
    Readable(File),
    /// Belongs to root, and nobody else may change it. Its owner is why its
    /// content doesn't need to be compared: no agent can put another one there.
    RootOnly(File),
}

impl Opened {
    fn hash_unchanged(self, identity: &FileIdentity) -> io::Result<Option<[u8; 32]>> {
        match self {
            Self::Readable(mut file) => hash_unchanged(&mut file, identity).map(Some),
            Self::RootOnly(file) if &file_identity(&file.metadata()?) == identity => Ok(None),
            Self::RootOnly(_) => Err(io::ErrorKind::InvalidData.into()),
        }
    }
}

fn open_executable(found: &Path) -> io::Result<(Opened, FileIdentity, OsString)> {
    if !found.is_absolute() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let resolved = found.canonicalize()?;
    let open = |flags| {
        OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | flags)
            .open(&resolved)
    };
    #[cfg(target_os = "macos")]
    const WITHOUT_READING: i32 = libc::O_EXEC;
    #[cfg(not(target_os = "macos"))]
    const WITHOUT_READING: i32 = libc::O_PATH;
    let (file, readable) = match open(libc::O_NONBLOCK) {
        Ok(file) => (file, true),
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            (open(WITHOUT_READING)?, false)
        }
        Err(error) => return Err(error),
    };
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.mode() & 0o111 == 0
        || !same_file(&metadata, &found.metadata()?)
        || (!readable && !only_root_changes(&metadata))
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let identity = file_identity(&metadata);
    let file = if readable {
        Opened::Readable(file)
    } else {
        Opened::RootOnly(file)
    };
    Ok((file, identity, resolved.into_os_string()))
}

fn only_root_changes(file: &Metadata) -> bool {
    file.uid() == 0 && file.mode() & 0o022 == 0
}

fn hash_unchanged(file: &mut File, identity: &FileIdentity) -> io::Result<[u8; 32]> {
    let mut sha = Sha256::new();
    io::copy(file, &mut sha)?;
    if &file_identity(&file.metadata()?) != identity {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(sha.finalize().into())
}

fn same_aft_image(file: &FileIdentity, digest: Option<&[u8; 32]>) -> io::Result<bool> {
    // On Linux current_exe's pathname can be replaced while AFT is running;
    // open the image through procfs rather than checking the new binary.
    #[cfg(target_os = "linux")]
    let own = Path::new("/proc/self/exe").to_owned();
    #[cfg(not(target_os = "linux"))]
    let own = std::env::current_exe()?;
    let mut own = File::open(own)?;
    let image = file_identity(&own.metadata()?);
    if (image.device, image.inode) == (file.device, file.inode) {
        return Ok(true);
    }
    let Some(digest) = digest else {
        return Ok(false);
    };
    Ok(image.size == file.size && &hash_unchanged(&mut own, &image)? == digest)
}
