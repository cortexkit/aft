//! Filesystem gates shared by backup repair, garbage collection and ordinary stacks.

use super::*;

pub(super) fn session_gc_lock_path(session_dir: &Path) -> PathBuf {
    // Stable gates cannot be unlinked safely while a waiter holds their inode.
    // Use bounded stripes rather than leaking one gate per expired session.
    const STRIPES: u8 = 64;
    let name = session_dir.file_name().unwrap_or_default();
    let stripe = blake3::hash(name.as_encoded_bytes()).as_bytes()[0] % STRIPES;
    session_dir
        .parent()
        .unwrap()
        .join(format!(".session-gc-{stripe:02}.lock"))
}

pub(super) fn backup_namespace_file(storage: &Path) -> std::io::Result<std::fs::File> {
    let path = storage.join(".backup-repair.lock");
    crate::production_storage::refuse_write(&path)?;
    let mut options = crate::private_storage::options();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    options.open(path)
}

// Admissions share the stable gate even while a file lock is busy. Repair
// alone needs exclusivity, so unrelated sessions can keep admitting backups.
fn bounded_backup_namespace_admission(storage: &Path) -> std::io::Result<AdvisoryLockGuard> {
    backup_namespace_shared(storage, namespace_wait_deadline())?.ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::TimedOut, "backup namespace stayed busy")
    })
}

/// Longest a bounded caller waits for a busy backup namespace. The wait holds the
/// backup store (and, for an edit, the surrounding mutation), so other backups
/// and edits on the store queue behind it; a long request budget must not
/// stretch that.
pub(super) const NAMESPACE_WAIT_CAP: Duration = Duration::from_secs(5);
/// Part of a request's remaining budget kept for answering after a namespace
/// wait, so a wait that times out still leaves time to report why.
pub(super) const NAMESPACE_WAIT_REPLY_MARGIN: Duration = Duration::from_millis(500);

/// Deadline for a waiting namespace acquisition: [`NAMESPACE_WAIT_CAP`] from
/// now, or the current request's deadline less the reply margin if that comes
/// first.
pub(super) fn namespace_wait_deadline() -> Instant {
    let now = Instant::now();
    #[cfg(test)]
    let now = tests::namespace_wait_now(now);
    let capped = now + NAMESPACE_WAIT_CAP;
    match crate::bounded_io::current() {
        Some(budget) => budget
            .deadline
            .checked_sub(NAMESPACE_WAIT_REPLY_MARGIN)
            .map_or(now, |deadline| deadline.max(now))
            .min(capped),
        None => capped,
    }
}

/// Take the backup namespace exclusively. A busy namespace returns `None` at
/// once without `wait_until`; with it, acquisition is retried until that
/// deadline. `flock` has no timed wait, hence the polling.
pub(super) fn backup_namespace_gate(
    storage: &Path,
    wait_until: Option<Instant>,
) -> std::io::Result<Option<AdvisoryLockGuard>> {
    lock_backup_namespace(storage, wait_until, false)
}

/// Take the backup namespace shared, waiting for an exclusive holder until
/// `deadline`. Root repair and the flat migration move legacy entries only
/// while holding the namespace exclusively, so a shared holder sees every
/// legacy entry at rest, never one in flight between directories.
pub(super) fn backup_namespace_shared(
    storage: &Path,
    deadline: Instant,
) -> std::io::Result<Option<AdvisoryLockGuard>> {
    lock_backup_namespace(storage, Some(deadline), true)
}

fn lock_backup_namespace(
    storage: &Path,
    wait_until: Option<Instant>,
    shared: bool,
) -> std::io::Result<Option<AdvisoryLockGuard>> {
    lock_backup_namespace_inner(storage, wait_until, shared, true)
}

pub(super) fn lock_backup_namespace_inner(
    storage: &Path,
    wait_until: Option<Instant>,
    shared: bool,
    announce_wait: bool,
) -> std::io::Result<Option<AdvisoryLockGuard>> {
    let file = backup_namespace_file(storage)?;
    let mut pause = Duration::from_millis(2);
    let mut announced = false;
    loop {
        let attempt = if shared {
            file.try_lock_shared()
        } else {
            file.try_lock()
        };
        match attempt {
            Ok(()) => return Ok(Some(AdvisoryLockGuard::from_locked_file(file))),
            Err(std::fs::TryLockError::WouldBlock) => {}
            Err(std::fs::TryLockError::Error(error)) => return Err(error),
        }
        let Some(deadline) = wait_until else {
            return Ok(None);
        };
        let now = Instant::now();
        #[cfg(test)]
        let now = tests::namespace_wait_now(now);
        if now >= deadline {
            if announce_wait {
                crate::slog_warn!(
                    "backup namespace {} stayed busy past the wait deadline",
                    storage.display()
                );
            }
            return Ok(None);
        }
        if !announced {
            announced = true;
            if announce_wait {
                crate::slog_warn!(
                    "backup namespace {} is busy; waiting for it to look for or move legacy backup history",
                    storage.display()
                );
            }
            #[cfg(test)]
            tests::run_before_namespace_wait_hook_for_tests(storage);
        }
        #[cfg(test)]
        tests::namespace_wait_sleep(pause.min(deadline - now));
        #[cfg(not(test))]
        std::thread::sleep(pause.min(deadline - now));
        pause = (pause * 2).min(Duration::from_millis(50));
    }
}

fn open_session_gc_gate(session_dir: &Path) -> std::io::Result<std::fs::File> {
    let path = session_gc_lock_path(session_dir);
    crate::production_storage::refuse_write(&path)?;
    let mut options = crate::private_storage::options();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    options.open(path)
}

pub(super) fn session_gc_gate_until(
    session_dir: &Path,
    deadline: Instant,
) -> std::io::Result<Option<AdvisoryLockGuard>> {
    let file = open_session_gc_gate(session_dir)?;
    let mut pause = Duration::from_millis(2);
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(Some(AdvisoryLockGuard::from_locked_file(file))),
            Err(std::fs::TryLockError::WouldBlock) => {}
            Err(std::fs::TryLockError::Error(error)) => return Err(error),
        }
        let now = Instant::now();
        if now >= deadline {
            return Ok(None);
        }
        std::thread::sleep(pause.min(deadline - now));
        pause = (pause * 2).min(Duration::from_millis(50));
    }
}

pub(super) fn session_gc_gate(
    session_dir: &Path,
    wait: bool,
) -> std::io::Result<Option<AdvisoryLockGuard>> {
    if !wait {
        return session_gc_gate_until(session_dir, Instant::now());
    }
    let file = open_session_gc_gate(session_dir)?;
    file.lock()?;
    Ok(Some(AdvisoryLockGuard::from_locked_file(file)))
}

impl BackupStore {
    #[cfg(test)]
    pub(crate) fn session_gate_path_for_tests(&self, session: &str) -> PathBuf {
        session_gc_lock_path(&self.session_dir(session).unwrap())
    }

    fn agent_stack_namespace(&self) -> bool {
        self.effective_storage_harness().as_deref() == Some(namespace::AGENT_SEGMENT)
    }

    pub(super) fn admit_stack_namespace(
        &self,
        storage: &Path,
    ) -> std::io::Result<AdvisoryLockGuard> {
        if self.agent_stack_namespace() {
            return bounded_backup_namespace_admission(storage);
        }
        // Keep the original blocking admission for workers and plugin sessions.
        let file = backup_namespace_file(storage)?;
        #[cfg(test)]
        match file.try_lock_shared() {
            Ok(()) => return Ok(AdvisoryLockGuard::from_locked_file(file)),
            Err(std::fs::TryLockError::WouldBlock) => {
                tests::run_before_namespace_wait_hook_for_tests(storage)
            }
            Err(std::fs::TryLockError::Error(error)) => return Err(error),
        }
        file.lock_shared()?;
        Ok(AdvisoryLockGuard::from_locked_file(file))
    }

    pub(super) fn admit_stack_session(
        &self,
        session_dir: &Path,
    ) -> std::io::Result<Option<AdvisoryLockGuard>> {
        if self.agent_stack_namespace() {
            session_gc_gate_until(session_dir, namespace_wait_deadline())
        } else {
            session_gc_gate(session_dir, true)
        }
    }
}

pub(super) fn acquire_inactive_session_leases(
    session_dir: &Path,
) -> std::io::Result<Option<Vec<crate::fs_lock::LockGuard>>> {
    let entries = match std::fs::read_dir(session_dir.join(".locks")) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Some(Vec::new())),
        Err(error) => return Err(error),
    };
    let mut guards = Vec::new();
    for entry in entries {
        let path = entry?.path();
        if path.extension().is_none_or(|ext| ext != "lock") {
            continue;
        }
        match crate::fs_lock::try_acquire_once(&path) {
            Ok(guard) => guards.push(guard),
            Err(crate::fs_lock::AcquireError::Timeout) => return Ok(None),
            Err(error) => return Err(std::io::Error::other(error)),
        }
    }
    Ok(Some(guards))
}
