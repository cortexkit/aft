use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{DateTime, SecondsFormat, Utc};

use crate::cache_paths::CachePaths;

pub(crate) const STALE_MS: u64 = 30 * 60 * 1_000;

struct Guard(File);

impl Guard {
    fn open(path: &Path, create: bool) -> io::Result<Option<File>> {
        match OpenOptions::new()
            .read(true)
            .write(true)
            .create(create)
            .truncate(false)
            .open(path)
        {
            Ok(file) => Ok(Some(file)),
            Err(error) if !create && error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn try_lock(file: File) -> io::Result<Option<Self>> {
        // File::try_lock uses a per-handle lock (flock on Unix, LockFileEx on Windows).
        match file.try_lock() {
            Ok(()) => Ok(Some(Self(file))),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(error)) => Err(error),
        }
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// Exclusive ownership of a package or repo. Drop releases the owner record
/// before unlocking its persistent sibling guard.
pub struct InstallLock(Arc<Owner>);

struct Owner {
    path: PathBuf,
    token: String,
    _guard: Guard,
}

impl InstallLock {
    pub fn try_acquire(
        paths: &CachePaths,
        key: &str,
        now: DateTime<Utc>,
    ) -> io::Result<Option<Self>> {
        fs::create_dir_all(paths.package(key))?;
        Self::try_acquire_existing(paths, key, now)
    }

    /// Like `try_acquire`, but does not create the package directory.
    pub fn try_acquire_existing(
        paths: &CachePaths,
        key: &str,
        now: DateTime<Utc>,
    ) -> io::Result<Option<Self>> {
        let file = match Guard::open(&paths.install_guard(key), true) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            result => result?.expect("create mode returns a file"),
        };
        let Some(guard) = Guard::try_lock(file)? else {
            return Ok(None);
        };
        let path = paths.install_lock(key);
        let token = new_token()?;
        let record = format!("{}\n{}\n{token}\n", std::process::id(), iso_time(now));
        if !claim_record(&path, record.as_bytes())? {
            if record_is_fresh(&path, now)? {
                return Ok(None);
            }
            remove_if_present(&path)?;
            if !claim_record(&path, record.as_bytes())? {
                return Ok(None);
            }
        }
        Ok(Some(Self(Arc::new(Owner {
            path,
            token,
            _guard: guard,
        }))))
    }

    /// Non-mutating probe used before a GitHub install has a payload directory.
    pub fn is_busy(paths: &CachePaths, key: &str, now: DateTime<Utc>) -> io::Result<bool> {
        let _guard = match Guard::open(&paths.install_guard(key), false)? {
            Some(file) => match Guard::try_lock(file)? {
                Some(guard) => Some(guard),
                None => return Ok(true),
            },
            None => None,
        };
        record_is_fresh(&paths.install_lock(key), now)
    }

    /// A process that cannot confirm a writer has stopped keeps the OS lock
    /// and owner record until process exit, including across module reloads.
    pub fn retain(self) {
        std::mem::forget(self);
    }

    pub(crate) fn protects(&self, paths: &CachePaths, key: &str) -> bool {
        self.0.path == paths.install_lock(key)
    }

    // A dropped validation future must not release the guard while its blocking
    // hash task can still write a digest sidecar.
    pub(crate) fn pin_for_blocking_task(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

impl Owner {
    fn release(&self, before_unlink: impl FnOnce()) -> io::Result<()> {
        let raw = match fs::read_to_string(&self.path) {
            Ok(raw) => raw,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        if record_pid(&raw) == Some(std::process::id())
            && raw.lines().nth(2).map(str::trim) == Some(self.token.as_str())
        {
            before_unlink();
            remove_if_present(&self.path)?;
        }
        Ok(())
    }
}

impl Drop for Owner {
    fn drop(&mut self) {
        if let Err(error) = self.release(|| {}) {
            log::warn!(
                "LSP installer: could not release {}: {error}",
                self.path.display()
            );
        }
    }
}

pub(crate) fn claim_record(path: &Path, record: &[u8]) -> io::Result<bool> {
    let mut file = match OpenOptions::new().write(true).create_new(true).open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => return Ok(false),
        Err(error) => return Err(error),
    };
    file.write_all(record)?;
    Ok(true)
}

fn record_is_fresh(path: &Path, now: DateTime<Utc>) -> io::Result<bool> {
    let Some(age) = record_age_ms(path, now)? else {
        return Ok(false);
    };
    if age >= STALE_MS {
        return Ok(false);
    }
    #[cfg(unix)]
    {
        match fs::read_to_string(path) {
            Ok(raw) => Ok(record_pid(&raw).is_some_and(pid_alive)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) if error.kind() == io::ErrorKind::InvalidData => Ok(false),
            Err(error) => Err(error),
        }
    }
    #[cfg(windows)]
    {
        match fs::read_to_string(path) {
            Ok(raw) => Ok(record_pid(&raw).is_none_or(pid_alive)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) if error.kind() == io::ErrorKind::InvalidData => Ok(true),
            Err(error) => Err(error),
        }
    }
    #[cfg(not(any(unix, windows)))]
    Ok(true)
}

pub(crate) fn record_age_ms(path: &Path, now: DateTime<Utc>) -> io::Result<Option<u64>> {
    match fs::metadata(path) {
        Ok(meta) => {
            let modified: DateTime<Utc> = meta.modified()?.into();
            Ok(Some(
                now.timestamp_millis().abs_diff(modified.timestamp_millis()),
            ))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn record_pid(raw: &str) -> Option<u32> {
    raw.lines()
        .next()?
        .trim()
        .parse::<u32>()
        .ok()
        .filter(|pid| *pid != 0)
}

#[cfg(unix)]
pub(crate) fn pid_alive(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // Signal 0 only queries existence; never address a process group.
    pid > 0
        && (unsafe { libc::kill(pid, 0) } == 0
            || io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH))
}

#[cfg(windows)]
pub(crate) fn pid_alive(pid: u32) -> bool {
    use aft_base::process_identity::{probe_process, ProcessLiveness};
    // Permission failures are not evidence that the owner stopped.
    probe_process(pid).0 != ProcessLiveness::Gone
}

pub(crate) fn new_token() -> io::Result<String> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).map_err(io::Error::other)?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex = format!("{:032x}", u128::from_be_bytes(bytes));
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    ))
}

pub(crate) fn iso_time(now: DateTime<Utc>) -> String {
    now.to_rfc3339_opts(SecondsFormat::Millis, true)
}

pub(crate) fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeDelta;
    use std::{
        sync::mpsc,
        thread,
        time::{Duration, SystemTime},
    };

    #[test]
    fn release_holds_guard_between_read_and_unlink() {
        let temp = tempfile::tempdir().unwrap();
        let paths = CachePaths::new(temp.path());
        let key = "clangd/clangd";
        let now: DateTime<Utc> = SystemTime::now().into();
        let owner = InstallLock::try_acquire(&paths, key, now).unwrap().unwrap();
        let path = paths.install_lock(key);
        let before = fs::read(&path).unwrap();
        let modified: DateTime<Utc> = fs::metadata(&path).unwrap().modified().unwrap().into();
        let stale_now = modified + TimeDelta::minutes(31);
        let (paused, pause_seen) = mpsc::channel();
        let (resume, resumed) = mpsc::channel();

        thread::scope(|scope| {
            let release = scope.spawn(move || {
                owner
                    .0
                    .release(|| {
                        paused.send(()).unwrap();
                        resumed.recv_timeout(Duration::from_secs(30)).unwrap();
                    })
                    .unwrap();
            });
            pause_seen.recv_timeout(Duration::from_secs(30)).unwrap();
            assert!(InstallLock::try_acquire(&paths, key, now)
                .unwrap()
                .is_none());
            assert!(InstallLock::try_acquire(&paths, key, stale_now)
                .unwrap()
                .is_none());
            assert_eq!(fs::read(&path).unwrap(), before);
            resume.send(()).unwrap();
            release.join().unwrap();
        });

        assert!(!path.exists());
        let successor = InstallLock::try_acquire(&paths, key, stale_now)
            .unwrap()
            .unwrap();
        assert_ne!(fs::read(&path).unwrap(), before);
        assert!(paths.install_guard(key).is_file());
        drop(successor);
        assert!(!path.exists());
    }
}
