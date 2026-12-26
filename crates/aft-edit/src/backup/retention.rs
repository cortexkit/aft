//! Removes the undo history of sessions that nobody used for 72 hours: the
//! session's folder here, and in `stale_rows` the database rows of sessions
//! whose folder is already gone.
//!
//! Storage maintenance runs this every minute until a pass over all session
//! folders is finished, and starts a new pass once an hour. An edit or undo
//! moves old layouts and tightens permissions itself, because it needs both
//! before it reads or writes history, but it never runs this sweep.

use super::*;
use aft_base::clock_pass::{begin_age_pass, Pass};
use aft_base::folder_pass::{FolderPass, PassTotals, Visit};
use std::fs;
use std::io;
use std::time::{SystemTime, UNIX_EPOCH};

pub mod stale_rows;
#[cfg(test)]
mod tests;

/// How long a session keeps its undo history after its last use.
const IDLE_SECS: u64 = 72 * 60 * 60;
/// Folders one run looks at, and how long it may take. The history of one file
/// is always deleted whole, so a run can take a little longer. An undo waits up
/// to [`NAMESPACE_WAIT_CAP`] for the namespace, which a run holds while it
/// checks a session's leases, so the time has to stay well below that.
const RUN_LIMIT: usize = 4_000;
const RUN_BUDGET: Duration = Duration::from_secs(2);

/// The position in the pass over the session folders of every harness.
#[derive(Debug, Default)]
pub struct SessionSweep {
    storage: PathBuf,
    /// The harness folders this pass isn't done with; `pass` is in the last
    /// one. `None` between passes.
    harnesses: Option<Vec<String>>,
    pass: FolderPass,
    /// A detached session of the last harness that a run had no time to delete
    /// completely.
    leftover: Option<PathBuf>,
    totals: PassTotals,
    failures: Failures,
}

impl SessionSweep {
    /// Look at the next session folders below `storage`, whose database is
    /// `db`. Returns the totals once all of them have been looked at.
    pub fn run(&mut self, db: &DbMutex, storage: &Path) -> io::Result<Option<PassTotals>> {
        self.run_at(db, storage, SystemTime::now())
    }

    pub fn run_at(
        &mut self,
        db: &DbMutex,
        storage: &Path,
        now: SystemTime,
    ) -> io::Result<Option<PassTotals>> {
        let pass = Pass::UndoHistory;
        let age = begin_age_pass(storage, pass, now);
        let ran = if age.may_delete {
            self.run_limited_at(db, storage, RUN_LIMIT, RUN_BUDGET, now)
        } else {
            Ok(None)
        };
        if let Some(error) = &age.error {
            pass.failed(format_args!(
                "could not check or save the sweep clock: {error}"
            ));
        } else {
            match &ran {
                Ok(Some((_, failures))) => {
                    if let Some(first) = &failures.first {
                        pass.failed(format_args!(
                            "unused undo history that could not be removed: {} (first: {first})",
                            failures.count
                        ));
                    } else {
                        pass.succeeded(now);
                    }
                }
                Err(error) => pass.failed(error),
                Ok(None) => {}
            }
        }
        if let (false, Some(error)) = (age.may_delete, age.error) {
            return Err(error);
        }
        ran.map(|done| done.map(|(totals, _)| totals))
    }

    #[cfg(test)]
    fn run_limited(
        &mut self,
        db: &DbMutex,
        storage: &Path,
        limit: usize,
        budget: Duration,
    ) -> io::Result<Option<PassTotals>> {
        self.run_limited_at(db, storage, limit, budget, SystemTime::now())
            .map(|done| done.map(|(totals, _)| totals))
    }

    fn run_limited_at(
        &mut self,
        db: &DbMutex,
        storage: &Path,
        limit: usize,
        budget: Duration,
        now: SystemTime,
    ) -> io::Result<Option<(PassTotals, Failures)>> {
        let deadline = Instant::now() + budget;
        let cutoff = now
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
            .saturating_sub(IDLE_SECS);
        if self.storage != storage {
            *self = Self {
                storage: storage.to_path_buf(),
                ..Self::default()
            };
        }
        let Self {
            harnesses,
            pass,
            leftover,
            totals,
            failures,
            ..
        } = self;
        let pending = match harnesses {
            Some(pending) => pending,
            None => harnesses.insert(harness_folders(storage)?),
        };
        let mut visited = 0;
        while let Some(harness) = pending.last() {
            let sessions = Sessions {
                db,
                storage,
                harness,
                backups: storage.join(harness).join("backups"),
            };
            if let Some(retired) = leftover.take() {
                match sessions.remove_retired(&retired, deadline) {
                    Ok(true) => {}
                    Ok(false) => {
                        *leftover = Some(retired);
                        return Ok(None);
                    }
                    Err(error) => failures.add(&retired, &error),
                }
            }
            let time = deadline.saturating_duration_since(Instant::now());
            let ran = sessions.check_namespace().and_then(|()| {
                pass.run(
                    &sessions.backups,
                    limit - visited,
                    time,
                    |entry, deadline| {
                        visited += 1;
                        sessions
                            .visit(entry, cutoff, deadline, leftover)
                            .unwrap_or_else(|error| {
                                failures.add(&entry.path(), &error);
                                Visit::Kept
                            })
                    },
                )
            });
            match ran {
                Ok(None) => return Ok(None),
                Ok(Some(done)) => {
                    totals.examined += done.examined;
                    totals.removed += done.removed;
                }
                Err(error) => {
                    // The pass may hold the open listing of this folder.
                    *pass = FolderPass::default();
                    if error.kind() != io::ErrorKind::NotFound {
                        failures.add(&sessions.backups, &error);
                    }
                }
            }
            pending.pop();
        }
        *harnesses = None;
        Ok(Some((std::mem::take(totals), std::mem::take(failures))))
    }
}

/// The folders in `storage` that can hold undo history: one per harness, and
/// the one of agents, whose history doesn't belong to a harness.
fn harness_folders(storage: &Path) -> io::Result<Vec<String>> {
    let mut folders = Vec::new();
    for entry in fs::read_dir(storage)? {
        let Ok(name) = entry?.file_name().into_string() else {
            continue;
        };
        if name == namespace::AGENT_SEGMENT || crate::harness::harness_label(&name).is_some() {
            folders.push(name);
        }
    }
    Ok(folders)
}

/// What went wrong in one pass. A session that can't be collected fails again
/// in every pass, and a problem of the whole storage fails for every session,
/// so a pass warns once.
#[derive(Debug, Default)]
struct Failures {
    count: u64,
    first: Option<String>,
}

impl Failures {
    fn add(&mut self, path: &Path, error: &io::Error) {
        self.count += 1;
        let line = format!("{}: {error}", path.display());
        crate::slog_debug!("could not remove unused undo history {line}");
        self.first.get_or_insert(line);
    }
}

impl BackupStore {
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

/// The session folders of one harness.
struct Sessions<'a> {
    /// The database that mirrors these sessions under the harness folder's name.
    db: &'a DbMutex,
    storage: &'a Path,
    harness: &'a str,
    backups: PathBuf,
}

// Root repair leaves .session-gc-*.lock coordination entries in place. A
// retired sibling cannot be a session hash, a flat stack or a numbered gate.
const RETIRED_PREFIX: &str = ".session-gc-retired-";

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

impl Sessions<'_> {
    fn check_namespace(&self) -> io::Result<()> {
        real_dir(self.storage)?;
        if let Some(harness) = self.backups.parent().filter(|dir| *dir != self.storage) {
            real_dir(harness)?;
        }
        real_dir(&self.backups)
    }

    fn visit(
        &self,
        entry: &fs::DirEntry,
        cutoff: u64,
        deadline: Instant,
        leftover: &mut Option<PathBuf>,
    ) -> io::Result<Visit> {
        if !entry.file_type()?.is_dir() {
            return Ok(Visit::Skipped);
        }
        let dir = entry.path();
        let name = entry.file_name();
        if name.as_encoded_bytes().starts_with(b".session-gc-") {
            // A previous process may have stopped after detaching, even
            // halfway through removal when no marker remains to read.
            if name.to_str().is_some_and(is_retired) && !self.remove_retired(&dir, deadline)? {
                *leftover = Some(dir);
            }
            return Ok(Visit::Skipped);
        }
        self.collect(&dir, cutoff, deadline, leftover)
    }

    fn collect(
        &self,
        dir: &Path,
        cutoff: u64,
        deadline: Instant,
        leftover: &mut Option<PathBuf>,
    ) -> io::Result<Visit> {
        // Age is only a prefilter. Fresh and markerless sessions must not even
        // open a stripe or enumerate the stack leases.
        if stale_marker(dir, cutoff).is_none() {
            return Ok(Visit::Kept);
        }
        let retired = self.backups.join(retired_name()?);
        check_gate(&self.storage.join(".backup-repair.lock"))?;
        let Some(namespace) = lock_backup_namespace_inner(self.storage, None, true, false)? else {
            return Ok(Visit::Kept);
        };
        self.check_namespace()?;
        check_gate(&session_gc_lock_path(dir))?;
        let Some(gate) = session_gc_gate(dir, false)? else {
            return Ok(Visit::Kept);
        };
        // Another collector may have removed the session since the prefilter.
        match real_dir(dir) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Visit::Kept),
            Err(error) => return Err(error),
        }
        if !inactive_stacks(dir, deadline)? {
            return Ok(Visit::Kept);
        }
        #[cfg(test)]
        tests::before_recheck(dir);
        self.check_namespace()?;
        let Some(last_accessed) = stale_marker(dir, cutoff) else {
            return Ok(Visit::Kept);
        };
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
        if self.remove_retired(&retired, deadline)? {
            self.remove_rows(session.as_deref(), deadline);
        } else {
            *leftover = Some(retired);
        }
        crate::slog_debug!(
            "removed stale backup session {} (last_accessed={})",
            dir.display(),
            last_accessed
        );
        Ok(Visit::Removed)
    }

    /// Delete the database rows of a session whose folder was just removed.
    /// What is left after a busy database or at the deadline goes with
    /// [`stale_rows`].
    fn remove_rows(&self, session: Option<&str>, deadline: Instant) {
        let Some(session) = session else {
            return;
        };
        let time = deadline.saturating_duration_since(Instant::now());
        let removed =
            crate::db::backup_rows::remove_session(self.db, self.harness, session, time, || {
                stale_rows::session_folder_is_gone(self.storage, self.harness, session)
            });
        if let Err(error) = removed {
            crate::slog_warn!("could not remove the rows of a stale backup session: {error}");
        }
    }

    /// Delete a detached session, one file's history at a time. Returns whether
    /// it is gone; at the deadline the rest stays for the next run.
    fn remove_retired(&self, retired: &Path, deadline: Instant) -> io::Result<bool> {
        self.check_namespace()?;
        let remove = || {
            real_dir(retired)?;
            for entry in fs::read_dir(retired)? {
                if Instant::now() >= deadline {
                    return Ok(false);
                }
                let entry = entry?;
                if entry.file_type()?.is_dir() {
                    fs::remove_dir_all(entry.path())?;
                }
            }
            fs::remove_dir_all(retired).map(|()| true)
        };
        match remove() {
            // Another process may already have finished the detached tree.
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
            result => result,
        }
    }
}

/// The caller holds the stable stripe until detachment, so no writer can
/// re-enter a stack once probed. Retain at most one guard (and heartbeat)
/// at a time, even when a crashed writer left thousands of leases. Each probe
/// removes its lease, so a probe stopped by the deadline has less to do later.
fn inactive_stacks(dir: &Path, deadline: Instant) -> io::Result<bool> {
    let locks = dir.join(".locks");
    match fs::symlink_metadata(&locks) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return Err(io::Error::other("invalid session lock directory")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(true),
        Err(error) => return Err(error),
    }
    if !probe_leases(fs::read_dir(&locks)?, deadline)? {
        return Ok(false);
    }
    // Dropping probes unlinks their lease files. A directory iterator may
    // skip entries during mutation, so independently verify none remain.
    for entry in fs::read_dir(&locks)? {
        if Instant::now() >= deadline || entry?.path().extension().is_some_and(|ext| ext == "lock")
        {
            return Ok(false);
        }
    }
    Ok(true)
}

fn probe_leases(
    entries: impl Iterator<Item = io::Result<fs::DirEntry>>,
    deadline: Instant,
) -> io::Result<bool> {
    use crate::fs_lock::{self, AcquireError, LockAvailability};
    for entry in entries {
        let entry = entry?;
        if Instant::now() >= deadline || !entry.file_type()?.is_file() {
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

fn check_gate(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => Ok(()),
        Ok(_) => Err(io::Error::other("not a regular backup gate")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// When the session was last used, if that was before `cutoff`.
fn stale_marker(dir: &Path, cutoff: u64) -> Option<u64> {
    // The marker is written at every use, so a young file can't record an old
    // use. Only the markers of sessions that look unused are opened.
    let written = fs::symlink_metadata(dir.join("session.json")).ok()?;
    if written
        .modified()
        .is_ok_and(|at| at >= UNIX_EPOCH + Duration::from_secs(cutoff))
    {
        return None;
    }
    // A legacy flat stack or an inconclusive lookup is never a session.
    real_dir(dir).ok()?;
    if !fs::symlink_metadata(dir.join("meta.json"))
        .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
    {
        return None;
    }
    BackupStore::read_session_last_accessed(dir).filter(|age| *age < cutoff)
}
