//! Inactivity cleanup only: of session folders here, and in `stale_rows` of
//! database rows whose session folder is already gone. Layout repair, migration and permission tightening
//! must run on the caller before it reads or writes history.

use super::*;
use std::fs;
use std::io;
use std::sync::atomic::AtomicBool;
use std::thread::JoinHandle;

pub mod stale_rows;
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
            rows: self.db_pool_and_harness(),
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
            rows: self.db_pool_and_harness(),
            cancelled: Arc::default(),
        }
        .run();
    }

    pub(super) fn read_session_last_accessed(session_dir: &Path) -> Option<u64> {
        read_marker(session_dir)?.get("last_accessed")?.as_u64()
    }
}

fn read_marker(session_dir: &Path) -> Option<serde_json::Value> {
    let marker = session_dir.join("session.json");
    if !fs::symlink_metadata(&marker).ok()?.is_file() {
        return None;
    }
    refuse_live_history_file(&marker).ok()?;
    let file = aft_base::no_follow_file::open_no_follow(session_dir, &marker).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    serde_json::from_reader(io::BufReader::new(&*file)).ok()
}

/// The session a folder belongs to, if its marker names one that fits.
fn marker_session(session_dir: &Path) -> Option<String> {
    let session = read_marker(session_dir)?
        .get("session_id")?
        .as_str()?
        .to_owned();
    (session_dir.file_name()? == hash_session(&session).as_str()).then_some(session)
}

struct Sweep {
    storage: PathBuf,
    backups: PathBuf,
    ttl_hours: u32,
    protected: Option<String>,
    /// The database that mirrors these sessions, and their harness in it.
    rows: Option<(Arc<DbMutex>, String)>,
    cancelled: Arc<AtomicBool>,
}

// Root repair leaves .session-gc-*.lock coordination entries in place. A
// retired sibling cannot be a session hash, a flat stack or a numbered gate.
const RETIRED_PREFIX: &str = ".session-gc-retired-";

/// How long the sweep spends on the rows of one removed session.
const ROWS_BUDGET: Duration = Duration::from_secs(5);

fn retired_name() -> io::Result<String> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).map_err(|e| io::Error::other(e.to_string()))?;
    Ok(format!(
        "{RETIRED_PREFIX}{:032x}.lock",
        u128::from_le_bytes(bytes)
    ))
}

fn is_retired(name: &str) -> bool {
    name.strip_prefix(RETIRED_PREFIX)
        .and_then(|name| name.strip_suffix(".lock"))
        .is_some_and(|id| {
            id.len() == 32
                && id
                    .bytes()
                    .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
        })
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
            let name = entry.file_name();
            if name.as_encoded_bytes().starts_with(b".session-gc-") {
                // A previous process may have stopped after detaching, even
                // halfway through removal when no marker remains to read.
                if name.to_str().is_some_and(is_retired) {
                    if let Err(error) = self.remove_retired(&dir) {
                        errors += 1;
                        crate::slog_warn!(
                            "failed to remove retired backup {}: {error}",
                            dir.display()
                        );
                    }
                }
                continue;
            }
            if self
                .protected
                .as_deref()
                .is_some_and(|protected| name == protected)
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
        let retired = self.backups.join(retired_name()?);
        check_gate(&self.storage.join(".backup-repair.lock"))?;
        let Some(namespace) = lock_backup_namespace_inner(&self.storage, None, true, false)? else {
            return Ok(Outcome::Deferred);
        };
        self.check_namespace()?;
        check_gate(&session_gc_lock_path(dir))?;
        let Some(gate) = session_gc_gate(dir, false)? else {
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
        self.check_namespace()?;
        let Some(last_accessed) = stale_marker(dir, cutoff) else {
            return Ok(Outcome::Kept);
        };
        if self.cancelled.load(Ordering::Relaxed) {
            return Ok(Outcome::Deferred);
        }
        let session = marker_session(dir);
        // Only the same-filesystem rename is on the shared stripe. Never
        // fall back to copying or deleting the live path, even on EXDEV.
        if let Some(error) = crate::cross_volume::publish_no_replace(dir, &retired)? {
            return Err(error);
        }
        drop(gate);
        drop(namespace);
        #[cfg(test)]
        tests::after_detach(dir, &retired);
        if self.cancelled.load(Ordering::Relaxed) {
            return Ok(Outcome::Deferred);
        }
        self.remove_retired(&retired)?;
        self.remove_rows(session.as_deref());
        crate::slog_debug!(
            "removed stale backup session {} (last_accessed={})",
            dir.display(),
            last_accessed
        );
        Ok(Outcome::Removed)
    }

    /// Delete the database rows of a session whose folder was just removed.
    /// What is left after a busy database or a cancellation goes with
    /// [`stale_rows`].
    fn remove_rows(&self, session: Option<&str>) {
        let (Some(session), Some((db, harness))) = (session, &self.rows) else {
            return;
        };
        let removed =
            crate::db::backup_rows::remove_session(db, harness, session, ROWS_BUDGET, || {
                !self.cancelled.load(Ordering::Relaxed)
                    && stale_rows::session_folder_is_gone(&self.storage, harness, session)
            });
        if let Err(error) = removed {
            crate::slog_warn!("could not remove the rows of a stale backup session: {error}");
        }
    }

    fn remove_retired(&self, retired: &Path) -> io::Result<()> {
        self.check_namespace()?;
        match real_dir(retired).and_then(|()| fs::remove_dir_all(retired)) {
            // Another process may already have finished the detached tree.
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
    }
}

/// The caller holds the stable stripe until detachment, so no writer can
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
