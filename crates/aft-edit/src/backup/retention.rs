//! Inactivity cleanup only. Layout repair, migration and permission tightening
//! must run on the caller before it reads or writes history.

use super::*;
use std::fs;
use std::io;
use std::sync::atomic::AtomicBool;
use std::thread::JoinHandle;

#[cfg(test)]
mod tests;

type Key = (PathBuf, Option<String>);
static SCHEDULED: LazyLock<Mutex<HashSet<Key>>> = LazyLock::new(|| Mutex::new(HashSet::new()));

/// One running sweep per store, with no queue. Another namespace can try
/// again on its next operation. No worker borrows the store or its lock.
#[derive(Debug, Default)]
pub(super) struct Worker {
    handle: Option<JoinHandle<()>>,
    cancelled: Arc<AtomicBool>,
    #[cfg(test)]
    on_cancel: Option<std::sync::mpsc::Sender<()>>,
}

impl Worker {
    pub(super) fn finish(&mut self) {
        if let Some(handle) = self.handle.take() {
            if handle.join().is_err() {
                crate::slog_warn!("backup session retention worker panicked");
            }
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
        #[cfg(test)]
        if let Some(signal) = self.on_cancel.take() {
            let _ = signal.send(());
        }
        self.finish();
    }
}

/// Reserve before spawning. A rejected spawn, cancellation or failed
/// namespace admission drops the reservation rather than losing the sweep.
struct Reservation(Option<Key>);

impl Drop for Reservation {
    fn drop(&mut self) {
        if let Some(key) = &self.0 {
            SCHEDULED.lock().unwrap().remove(key);
        }
    }
}

impl BackupStore {
    pub(super) fn schedule_retention(&mut self, session: Option<&str>) {
        let Some(storage) = &self.storage_dir else {
            return;
        };
        if let Some(handle) = &self.retention.handle {
            if !handle.is_finished() {
                return;
            }
            self.retention.finish();
        }
        // Resolve both the request-local harness and the selected session here,
        // never from the worker's empty TLS. Don't race a deferred migration.
        let key = (storage.clone(), self.effective_storage_harness());
        if !BACKUP_MIGRATION_KEYS.lock().unwrap().contains(&key)
            || !SCHEDULED.lock().unwrap().insert(key.clone())
        {
            return;
        }
        let mut reservation = Reservation(Some(key));
        let work = Sweep {
            storage: storage.clone(),
            backups: self.backups_dir().unwrap(),
            ttl_hours: self.maintenance_ttl_hours,
            protected: session.map(hash_session),
            cancelled: self.retention.cancelled.clone(),
        };
        match std::thread::Builder::new()
            .name("aft-backup-retention".into())
            .spawn(move || {
                if work.run() {
                    reservation.0.take();
                }
            }) {
            Ok(handle) => self.retention.handle = Some(handle),
            Err(error) => crate::slog_warn!("could not start backup session retention: {error}"),
        }
    }

    #[cfg(test)]
    pub(super) fn gc_stale_sessions(&self, ttl_hours: u32) {
        Sweep {
            storage: self.storage_dir.clone().unwrap(),
            backups: self.backups_dir().unwrap(),
            ttl_hours,
            protected: None,
            cancelled: Arc::default(),
        }
        .run();
    }

    pub(super) fn read_session_last_accessed(session_dir: &Path) -> Option<u64> {
        let marker = session_dir.join("session.json");
        if !fs::symlink_metadata(&marker).ok()?.is_file() {
            return None;
        }
        refuse_live_history_file(&marker).ok()?;
        let file = aft_base::no_follow_file::open_no_follow(session_dir, &marker).ok()?;
        if !file.metadata().ok()?.is_file() {
            return None;
        }
        let parsed: serde_json::Value = serde_json::from_reader(io::BufReader::new(&*file)).ok()?;
        parsed.get("last_accessed")?.as_u64()
    }
}

struct Sweep {
    storage: PathBuf,
    backups: PathBuf,
    ttl_hours: u32,
    protected: Option<String>,
    cancelled: Arc<AtomicBool>,
}

fn real_dir(path: &Path) -> io::Result<()> {
    if fs::symlink_metadata(path)?.is_dir() {
        Ok(())
    } else {
        Err(io::Error::other(
            "expected a backup directory, not a link or file",
        ))
    }
}

impl Sweep {
    fn check_namespace(&self) -> io::Result<()> {
        real_dir(&self.storage)?;
        if let Some(harness) = self.backups.parent().filter(|dir| *dir != self.storage) {
            real_dir(harness)?;
        }
        real_dir(&self.backups)
    }

    /// Return false only for cancellation or a busy admission. Ordinary I/O
    /// errors are logged, not grounds to rescan the whole tree on every edit.
    fn run(&self) -> bool {
        let started = Instant::now();
        let hours = if self.ttl_hours == 0 {
            72
        } else {
            self.ttl_hours
        };
        let cutoff = current_timestamp().saturating_sub(u64::from(hours) * 60 * 60);
        let (mut removed, mut kept, mut errors) = (0usize, 0usize, 0usize);
        let entries = match self
            .check_namespace()
            .and_then(|()| fs::read_dir(&self.backups))
        {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return true,
            Err(error) => {
                crate::slog_warn!(
                    "backup session retention sweep failed path={} removed=0 kept=0 errors=1 elapsed_ms={} error={error}",
                    self.backups.display(), started.elapsed().as_millis()
                );
                return true;
            }
        };
        let mut complete = true;
        for entry in entries {
            if self.cancelled.load(Ordering::Relaxed) {
                return false;
            }
            let entry = match entry.and_then(|e| Ok((e.file_type()?, e))) {
                Ok((kind, entry)) if kind.is_dir() => entry,
                Ok(_) => continue,
                Err(_) => {
                    errors += 1;
                    continue;
                }
            };
            let dir = entry.path();
            if self
                .protected
                .as_deref()
                .is_some_and(|name| entry.file_name() == name)
            {
                kept += 1;
                continue;
            }
            match self.collect(&dir, cutoff) {
                Ok(Outcome::Removed) => removed += 1,
                Ok(Outcome::Kept) => kept += 1,
                Ok(Outcome::Deferred) => {
                    kept += 1;
                    complete = false;
                }
                Err(error) => {
                    errors += 1;
                    kept += 1;
                    crate::slog_warn!(
                        "failed to collect backup session {}: {error}",
                        dir.display()
                    );
                }
            }
        }
        if errors == 0 {
            crate::slog_info!(
                "backup session retention sweep removed={removed} kept={kept} errors={errors} elapsed_ms={}",
                started.elapsed().as_millis()
            );
        } else {
            crate::slog_warn!(
                "backup session retention sweep removed={removed} kept={kept} errors={errors} elapsed_ms={} path={}",
                started.elapsed().as_millis(), self.backups.display()
            );
        }
        complete && !self.cancelled.load(Ordering::Relaxed)
    }

    fn collect(&self, dir: &Path, cutoff: u64) -> io::Result<Outcome> {
        // Age is only a prefilter. Fresh and markerless sessions must not even
        // open a stripe or enumerate the stack leases.
        if stale_marker(dir, cutoff).is_none() {
            return Ok(Outcome::Kept);
        }
        check_gate(&self.storage.join(".backup-repair.lock"))?;
        let Some(_namespace) = lock_backup_namespace_inner(&self.storage, None, true, false)?
        else {
            return Ok(Outcome::Deferred);
        };
        self.check_namespace()?;
        check_gate(&session_gc_lock_path(dir))?;
        let Some(_gate) = session_gc_gate(dir, false)? else {
            return Ok(Outcome::Deferred);
        };
        // Another collector may have removed the session since the prefilter.
        match real_dir(dir) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Outcome::Kept),
            Err(error) => return Err(error),
        }
        if !inactive_stacks(dir, &self.cancelled)? {
            return Ok(Outcome::Kept);
        }
        #[cfg(test)]
        tests::before_recheck(dir);
        if self.cancelled.load(Ordering::Relaxed) {
            return Ok(Outcome::Deferred);
        }
        self.check_namespace()?;
        let Some(last_accessed) = stale_marker(dir, cutoff) else {
            return Ok(Outcome::Kept);
        };
        fs::remove_dir_all(dir)?;
        crate::slog_debug!(
            "removed stale backup session {} (last_accessed={})",
            dir.display(),
            last_accessed
        );
        Ok(Outcome::Removed)
    }
}

/// The caller holds the stable stripe until removal, so no writer can
/// re-enter a stack once probed. Retain at most one guard (and heartbeat)
/// at a time, even when a crashed writer left thousands of leases.
fn inactive_stacks(dir: &Path, cancelled: &AtomicBool) -> io::Result<bool> {
    let locks = dir.join(".locks");
    match fs::symlink_metadata(&locks) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return Err(io::Error::other("invalid session lock directory")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(true),
        Err(error) => return Err(error),
    }
    if !probe_leases(fs::read_dir(&locks)?, cancelled)? {
        return Ok(false);
    }
    // Dropping probes unlinks their lease files. A directory iterator may
    // skip entries during mutation, so independently verify none remain.
    for entry in fs::read_dir(&locks)? {
        if cancelled.load(Ordering::Relaxed)
            || entry?.path().extension().is_some_and(|ext| ext == "lock")
        {
            return Ok(false);
        }
    }
    Ok(true)
}

fn probe_leases(
    entries: impl Iterator<Item = io::Result<fs::DirEntry>>,
    cancelled: &AtomicBool,
) -> io::Result<bool> {
    use crate::fs_lock::{self, AcquireError, LockAvailability};
    for entry in entries {
        let entry = entry?;
        if cancelled.load(Ordering::Relaxed) || !entry.file_type()?.is_file() {
            return Ok(false);
        }
        let path = entry.path();
        if path.extension().is_none_or(|ext| ext != "lock") {
            continue;
        }
        if matches!(
            fs_lock::lock_availability(&path)?,
            LockAvailability::Malformed | LockAvailability::LiveOwner
        ) {
            return Ok(false);
        }
        match fs_lock::try_acquire_once(&path) {
            Ok(guard) => drop(guard),
            Err(AcquireError::Timeout) => return Ok(false),
            Err(error) => return Err(io::Error::other(error)),
        }
    }
    Ok(true)
}

enum Outcome {
    Removed,
    Kept,
    Deferred,
}

fn check_gate(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => Ok(()),
        Ok(_) => Err(io::Error::other("not a regular backup gate")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn stale_marker(dir: &Path, cutoff: u64) -> Option<u64> {
    // A legacy flat stack or an inconclusive lookup is never a session.
    real_dir(dir).ok()?;
    if !fs::symlink_metadata(dir.join("meta.json"))
        .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
    {
        return None;
    }
    BackupStore::read_session_last_accessed(dir).filter(|age| *age < cutoff)
}
