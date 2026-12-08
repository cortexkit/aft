use super::{access, CanaryAccess, CANARY_FILE};
use std::ffi::CString;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::{
    ffi::OsStrExt,
    fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
};
use std::path::{Path, PathBuf};

fn uid() -> u32 {
    // SAFETY: geteuid has no arguments or failure side effects.
    unsafe { libc::geteuid() }
}

fn anchor(uid: u32) -> PathBuf {
    // The passwd home can be read-only or absent for service accounts. Use a
    // fixed location the launcher and an env-cleared shim can both derive.
    Path::new("/tmp").join(format!("aft-gh-worker-jail-{uid}"))
}

pub(super) fn marker_path() -> PathBuf {
    anchor(uid()).join(CANARY_FILE)
}

pub(super) fn prepare() -> Result<PathBuf, String> {
    let uid = uid();
    let path = anchor(uid);
    prepare_at(&path, uid).map_err(|error| {
        format!(
            "cannot prepare worker-jail canary {}: {error}",
            path.display()
        )
    })
}

fn prepare_at(path: &Path, uid: u32) -> io::Result<PathBuf> {
    match DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    let dir = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
        .open(path)?;
    let metadata = dir.metadata()?;
    if !metadata.is_dir() || metadata.uid() != uid || metadata.mode() & 0o7777 != 0o700 {
        return Err(io::Error::other("anchor must be an owned 0700 directory"));
    }
    let open = |flags| {
        // SAFETY: name is a static C string and the directory descriptor stays open.
        let fd = unsafe {
            libc::openat(
                dir.as_raw_fd(),
                c"canary".as_ptr(),
                flags | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
                0o600 as libc::mode_t,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a successful openat returned a new descriptor owned by us.
        Ok(unsafe { File::from_raw_fd(fd) })
    };
    let file = match open(libc::O_CREAT | libc::O_EXCL | libc::O_WRONLY) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => open(libc::O_PATH)?,
        Err(error) => return Err(error),
    };
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.uid() != uid
        || metadata.mode() & 0o7777 != 0o600
        || metadata.nlink() != 1
    {
        return Err(io::Error::other("marker must be an owned 0600 file"));
    }
    Ok(path.join(CANARY_FILE))
}

pub(super) fn denied(path: &Path) -> bool {
    denied_at(path, uid())
}

pub(super) fn mounted_read_only(path: &Path) -> bool {
    let Some(dir) = path.parent() else {
        return false;
    };
    let Ok(dir) = CString::new(dir.as_os_str().as_bytes()) else {
        return false;
    };
    let mut stats = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: the C string is valid and statvfs initializes stats on success.
    unsafe {
        libc::statvfs(dir.as_ptr(), stats.as_mut_ptr()) == 0
            && stats.assume_init().f_flag & libc::ST_RDONLY != 0
    }
}

fn denied_at(path: &Path, uid: u32) -> bool {
    // Bubblewrap replaces the host's 0700 directory with a read-only 0000
    // tmpfs. A regular 0700 anchor denied by another jail is not this marker.
    path.parent()
        .and_then(|dir| fs::symlink_metadata(dir).ok())
        .is_some_and(|m| m.is_dir() && m.uid() == uid && m.mode() & 0o7777 == 0)
        && access(path) == CanaryAccess::Denied
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};

    #[test]
    fn standard_canary_uses_a_fixed_uid_path() {
        assert_eq!(anchor(42), Path::new("/tmp/aft-gh-worker-jail-42"));
        let temp = tempfile::tempdir().unwrap();
        let anchored = temp.path().join("anchor");
        let marker = prepare_at(&anchored, uid()).unwrap();
        assert_eq!(marker, anchored.join(CANARY_FILE));
        assert_eq!(prepare_at(&anchored, uid()).unwrap(), marker);
        assert_eq!(access(&marker), CanaryAccess::Readable);
        assert!(!denied_at(&marker, uid()));
    }

    #[test]
    fn standard_canary_refuses_an_anchor_with_the_wrong_owner() {
        let temp = tempfile::tempdir().unwrap();
        let anchored = temp.path().join("anchor");
        DirBuilder::new().mode(0o700).create(&anchored).unwrap();
        assert!(prepare_at(&anchored, uid() ^ 1).is_err());
        assert!(!anchored.join(CANARY_FILE).exists());
    }

    #[test]
    fn standard_canary_refuses_a_symlink_anchor() {
        let temp = tempfile::tempdir().unwrap();
        let anchored = temp.path().join("anchor");
        symlink(temp.path(), &anchored).unwrap();
        assert!(prepare_at(&anchored, uid()).is_err());
        assert_eq!(fs::read_link(anchored).unwrap(), temp.path());
        assert!(!temp.path().join(CANARY_FILE).exists());
    }

    #[test]
    fn standard_canary_refuses_a_group_writable_anchor_without_repairing_it() {
        let temp = tempfile::tempdir().unwrap();
        let anchored = temp.path().join("anchor");
        fs::create_dir(&anchored).unwrap();
        fs::set_permissions(&anchored, fs::Permissions::from_mode(0o720)).unwrap();
        assert!(prepare_at(&anchored, uid()).is_err());
        assert_eq!(fs::metadata(&anchored).unwrap().mode() & 0o7777, 0o720);
        assert!(!anchored.join(CANARY_FILE).exists());
    }
}
