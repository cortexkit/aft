use std::fs::{self, File, FileTimes, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use aft_base::file_identity::{self, FileIdentity};

use super::{invalid, private_file};

pub(crate) const NAME: &str = ".aft-onnx-installing";
pub(super) const STALE_AGE: Duration = Duration::from_secs(5 * 60);

pub(super) struct InstallLock {
    path: PathBuf,
    file: File,
    identity: FileIdentity,
}

impl InstallLock {
    pub fn try_claim(path: &Path) -> io::Result<Option<Self>> {
        match Self::create(path) {
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            result => return result.map(Some),
        }

        let Some((mut file, identity, modified)) = open_existing(path)? else {
            return Ok(None);
        };
        let mut contents = Vec::new();
        (&mut file).take(256).read_to_end(&mut contents)?;
        let owner = owner_pid(&contents);
        if owner
            .and_then(|pid| u32::try_from(pid).ok())
            .is_some_and(crate::fs_lock::process_alive)
            || (owner.is_none() && age(modified) < STALE_AGE)
        {
            return Ok(None);
        }

        // Serialize two Rust reclaimers of the same inode. Also recheck the
        // name and time, since the bridge uses only exclusive creation and
        // may have replaced or just finished writing the record we read.
        match file.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => return Ok(None),
            Err(std::fs::TryLockError::Error(error)) => return Err(error),
        }
        if !is_same_at(path, identity, Some(modified)) {
            return Ok(None);
        }
        match fs::remove_file(path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        }
        match Self::create(path) {
            Ok(lock) => Ok(Some(lock)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn create(path: &Path) -> io::Result<Self> {
        let file = private_file(path, true)?;
        let lock = Self {
            path: path.to_owned(),
            identity: FileIdentity::of_file(&file),
            file,
        };
        writeln!(
            &lock.file,
            "{}\n{}",
            std::process::id(),
            aft_base::logging::format_utc_timestamp()
        )?;
        Ok(lock)
    }

    pub fn refresh(&self) -> io::Result<()> {
        self.ensure_owned()?;
        self.file
            .set_times(FileTimes::new().set_modified(SystemTime::now()))
    }

    pub fn ensure_owned(&self) -> io::Result<()> {
        if is_same_at(&self.path, self.identity, None) {
            Ok(())
        } else {
            Err(io::Error::other("ONNX Runtime install lock changed owners"))
        }
    }
}

impl Drop for InstallLock {
    fn drop(&mut self) {
        if self.ensure_owned().is_ok() {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn open_existing(path: &Path) -> io::Result<Option<(File, FileIdentity, SystemTime)>> {
    let (meta, identity) = match file_identity::symlink_metadata(path) {
        Ok(info) => info,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if !meta.is_file() || identity == FileIdentity::Unavailable {
        return Err(invalid(
            "ONNX Runtime install lock is not an identifiable regular file",
        ));
    }
    let mut options = OpenOptions::new();
    options.read(true).write(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(
        &mut options,
        libc::O_NOFOLLOW | libc::O_NONBLOCK,
    );
    match options.open(path) {
        Ok(file) if FileIdentity::of_file(&file) == identity => {
            Ok(Some((file, identity, meta.modified()?)))
        }
        Ok(_) => Ok(None),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn is_same_at(path: &Path, identity: FileIdentity, modified: Option<SystemTime>) -> bool {
    identity != FileIdentity::Unavailable
        && file_identity::symlink_metadata(path).is_ok_and(|(meta, named)| {
            named == identity && modified.is_none_or(|stamp| meta.modified().ok() == Some(stamp))
        })
}

fn owner_pid(raw: &[u8]) -> Option<u64> {
    let mut lines = std::str::from_utf8(raw)
        .ok()?
        .strip_suffix('\n')?
        .split('\n');
    let first = lines.next()?.trim_end_matches('\r');
    let timestamp = lines.next()?;
    let timestamp = timestamp.strip_suffix('\r').unwrap_or(timestamp);
    if first.is_empty()
        || !first.bytes().all(|byte| byte.is_ascii_digit())
        || timestamp.is_empty()
        || timestamp.contains('\r')
        || lines.next().is_some()
    {
        return None;
    }
    // Match the TypeScript installer's positive JavaScript safe integer check.
    // A number beyond the OS PID range is still a dead owner, not a partial write.
    first
        .parse::<u64>()
        .ok()
        .filter(|pid| (1..=(1 << 53) - 1).contains(pid))
}

pub(super) fn age(modified: SystemTime) -> Duration {
    SystemTime::now()
        .duration_since(modified)
        .unwrap_or_default()
}
