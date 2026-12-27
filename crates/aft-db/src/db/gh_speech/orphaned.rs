use std::{ffi::OsStr, fs, io, path::Path};

use aft_base::harness::Harness;
use aft_base::pinned_dir::PinnedDir;
use aft_base::process_identity::{probe_process, ProcessLiveness};
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::db::{bash_tasks::BashTaskRow, DbMutex, MaintenanceWriteError};

// Page through rowids before filtering so a long run of ineligible rows does
// not turn a single batch into a scan of all retained authorities.
const PAGE: &str = "WITH page AS MATERIALIZED (
    SELECT rowid, incarnation, harness, session_id, task_id, phase, generation, minting_run
    FROM gh_speech_authorities WHERE rowid > ?1 ORDER BY rowid LIMIT ?2
)
SELECT p.rowid, p.incarnation, p.harness, p.session_id, p.task_id, p.phase, p.generation,
       b.task_id IS NULL, b.status, b.completed_at,
       CASE WHEN b.status IN ('completed', 'failed', 'killed', 'timed_out')
                 AND b.completed_at < ?3 THEN b.metadata END,
       CASE WHEN p.phase IN ('active', 'candidate') AND (
           b.task_id IS NULL OR (b.status IN ('completed', 'failed', 'killed', 'timed_out')
                                AND b.completed_at < ?3)) THEN a.record_json END,
       CASE WHEN p.phase IN ('active', 'candidate') AND (
           b.task_id IS NULL OR (b.status IN ('completed', 'failed', 'killed', 'timed_out')
                                 AND b.completed_at < ?3)) THEN a.record_digest END, p.minting_run
FROM page AS p
JOIN gh_speech_authorities AS a ON a.rowid = p.rowid
LEFT JOIN bash_tasks AS b ON b.harness = p.harness AND b.session_id = p.session_id AND b.task_id = p.task_id
ORDER BY p.rowid";

#[derive(Debug)]
struct Identity {
    incarnation: String,
    harness: String,
    session: String,
    task: String,
    phase: String,
    generation: i64,
    minting_run: String,
}

#[derive(Deserialize)]
struct AuthorityEvidence {
    incarnation: String,
    minting_run: String,
    harness: String,
    session_id: String,
    task_id: String,
    launch: LaunchEvidence,
    seal: Option<SealEvidence>,
}

#[derive(Deserialize)]
struct LaunchEvidence {
    authority: subc_protocol::scope::ScopeStamp,
    run: Option<subc_protocol::scope::ScopeStamp>,
}

#[derive(Deserialize)]
struct SealEvidence {
    child_pid: u32,
    child_start_time_ms: u64,
    birth_identity: String,
}

#[derive(Deserialize)]
struct TaskEvidence {
    schema_version: u32,
    harness: Option<String>,
    session_id: String,
    task_id: String,
    status: String,
    started_at: i64,
    finished_at: i64,
    remote: Option<RemoteEvidence>,
}

#[derive(Deserialize)]
struct RemoteEvidence {
    #[serde(default)]
    cancel_pending: bool,
}

enum Command {
    Ended {
        status: String,
        completed_at: i64,
        metadata: String,
    },
    Missing,
}

struct Candidate {
    id: Identity,
    record: String,
    digest: Vec<u8>,
    command: Command,
}

fn candidate(row: &rusqlite::Row<'_>) -> rusqlite::Result<Candidate> {
    let command = if row.get(7)? {
        Command::Missing
    } else {
        Command::Ended {
            status: row.get(8)?,
            completed_at: row.get(9)?,
            metadata: row.get(10)?,
        }
    };
    Ok(Candidate {
        id: Identity {
            incarnation: row.get(1)?,
            harness: row.get(2)?,
            session: row.get(3)?,
            task: row.get(4)?,
            phase: row.get(5)?,
            generation: row.get(6)?,
            minting_run: row.get(13)?,
        },
        record: row.get(11)?,
        digest: row.get(12)?,
        command,
    })
}

fn eligible(candidate: &Candidate, storage: &Path, cutoff: i64) -> bool {
    let id = &candidate.id;
    if candidate.digest.as_slice() != blake3::hash(candidate.record.as_bytes()).as_bytes() {
        return false;
    }
    let Ok(authority) = serde_json::from_str::<AuthorityEvidence>(&candidate.record) else {
        return false;
    };
    if authority.incarnation != id.incarnation
        || authority.minting_run != id.minting_run
        || authority.harness != id.harness
        || authority.session_id != id.session
        || authority.task_id != id.task
    {
        return false;
    }
    match &candidate.command {
        Command::Ended {
            status,
            completed_at,
            metadata,
        } => {
            let Ok(command) = serde_json::from_str::<TaskEvidence>(metadata) else {
                return false;
            };
            command.schema_version <= crate::persisted_format::BASH_TASK_SCHEMA_VERSION
                && command.harness.as_ref().is_none_or(|h| h == &id.harness)
                && command.session_id == id.session
                && command.task_id == id.task
                && command.status == *status
                && command.started_at > 0
                && command.started_at <= command.finished_at
                && command.finished_at == *completed_at
                && command.finished_at < cutoff
                && command.remote.is_none_or(|remote| !remote.cancel_pending)
        }
        Command::Missing => missing_command_is_gone(id, &authority, storage, cutoff),
    }
}

fn missing_command_is_gone(
    id: &Identity,
    authority: &AuthorityEvidence,
    storage: &Path,
    cutoff: i64,
) -> bool {
    // Call-scoped authorities and old task IDs don't have a known bundle path.
    if aft_base::task_temp_reads::validate_task_id(&id.task).is_err() {
        return false;
    }
    let Ok(harness) = id.harness.parse::<Harness>() else {
        return false;
    };
    let Ok(cutoff) = u64::try_from(cutoff) else {
        return false;
    };
    // A mirror write can fail at launch, and recovery can quarantine an
    // unreadable bundle. Neither absence proves the original process exited.
    let Some(seal) = authority.seal.as_ref() else {
        return false;
    };
    let Some((os, birth)) = seal.birth_identity.split_once(':') else {
        return false;
    };
    if os != std::env::consts::OS
        || !birth
            .split_once(':')
            .is_some_and(|(boot, start)| !boot.is_empty() && start.parse::<u64>().is_ok())
        || seal.child_start_time_ms == 0
        || seal.child_start_time_ms >= cutoff
        || std::iter::once(&authority.launch.authority)
            .chain(authority.launch.run.as_ref())
            .filter_map(|scope| scope.expires_at_ms)
            .any(|expires| expires >= cutoff)
    {
        return false;
    }
    let gone = match probe_process(seal.child_pid).0 {
        ProcessLiveness::Gone => true,
        ProcessLiveness::Alive => aft_base::fs_lock::speech_process_identity(seal.child_pid)
            .is_some_and(|identity| identity != seal.birth_identity),
        ProcessLiveness::Unknown => false,
    };
    gone && bundles_absent(storage, id, &harness).unwrap_or(false)
}

fn bundles_absent(storage: &Path, id: &Identity, harness: &Harness) -> io::Result<bool> {
    // Open the storage root first: a missing root is not the same as a missing
    // task. Check both the shared layout and the matching harness's old layout.
    let root = PinnedDir::open(storage)?;
    let session_hash = Sha256::digest(id.session.as_bytes())[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let flat = format!("{}.json", id.task);
    let legacy = descend(&root, [harness.storage_segment().as_str()])?;
    for parent in std::iter::once(&root).chain(legacy.as_ref()) {
        if descend(parent, ["bash-tasks-quarantine", &session_hash])?.is_some() {
            // Quarantine may have taken unreadable records out of the way.
            return Ok(false);
        }
        if let Some(session) = descend(parent, ["bash-tasks", &session_hash])? {
            for name in [&id.task, &flat] {
                match fs::symlink_metadata(session.path().join(name)) {
                    Ok(_) => return Ok(false),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error),
                }
            }
            if !still_current(&session)? {
                return Ok(false);
            }
        }
        if !still_current(parent)? {
            return Ok(false);
        }
    }
    still_current(&root)
}

fn still_current(directory: &PinnedDir) -> io::Result<bool> {
    directory.same_identity(&PinnedDir::open(directory.path())?)
}

fn descend<'a>(
    root: &PinnedDir,
    names: impl IntoIterator<Item = &'a str>,
) -> io::Result<Option<PinnedDir>> {
    let mut directory: Option<PinnedDir> = None;
    for name in names {
        directory = match directory
            .as_ref()
            .unwrap_or(root)
            .open_dir_at(OsStr::new(name))
        {
            Ok(child) => Some(child),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
    }
    Ok(directory)
}

fn record_revocation(tx: &Transaction<'_>, incarnation: &str, now_ms: i64) -> rusqlite::Result<()> {
    tx.execute(
        "INSERT OR IGNORE INTO gh_speech_task_revocations(incarnation, reason, recorded_at_ms)
         VALUES (?1, 'terminal', ?2)",
        params![incarnation, now_ms],
    )?;
    Ok(())
}

fn durable_revocation(
    conn: &Connection,
    write: impl FnOnce(&Transaction<'_>) -> rusqlite::Result<()>,
) -> rusqlite::Result<()> {
    // Speech revocations survive power loss. Restore the shared connection's
    // normal settings even when a write fails, before other requests can use it.
    let synchronous: i64 = conn.pragma_query_value(None, "synchronous", |row| row.get(0))?;
    #[cfg(target_os = "macos")]
    let fullfsync: i64 = conn.pragma_query_value(None, "fullfsync", |row| row.get(0))?;
    let result = super::make_durable(conn).and_then(|()| {
        let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
        write(&tx)?;
        tx.commit()
    });
    let restore = conn.pragma_update(None, "synchronous", synchronous);
    #[cfg(target_os = "macos")]
    let restore = restore.and(conn.pragma_update(None, "fullfsync", fullfsync));
    result.and(restore)
}

/// A terminal mirror write also retires a ticket minted by an earlier daemon,
/// which the process-local ticket registry cannot see.
pub fn revoke_finished_task(db: &DbMutex, row: &BashTaskRow) {
    // Let retention retry if another writer is busy instead of waiting behind
    // it on the command completion path.
    let _ = crate::db::maintenance_write(db, super::BUSY_TIMEOUT, |conn| {
        revoke_finished_task_on(conn, row, crate::db::call_ledger::now_ms())
    });
}

fn revoke_finished_task_on(
    conn: &Connection,
    row: &BashTaskRow,
    now_ms: i64,
) -> rusqlite::Result<()> {
    let incarnation: Option<String> = conn
        .prepare_cached(
            "SELECT incarnation FROM gh_speech_authorities
             WHERE harness = ?1 AND session_id = ?2 AND task_id = ?3
               AND phase IN ('active', 'candidate')",
        )?
        .query_row(params![row.harness, row.session_id, row.task_id], |row| {
            row.get(0)
        })
        .optional()?;
    let Some(incarnation) = incarnation else {
        return Ok(());
    };
    durable_revocation(conn, |tx| {
        let changed = tx.execute(
            "UPDATE gh_speech_authorities SET phase = 'revoked', generation = generation + 1
             WHERE incarnation = ?1 AND phase IN ('active', 'candidate') AND EXISTS (
               SELECT 1 FROM bash_tasks WHERE harness = ?2 AND session_id = ?3 AND task_id = ?4
                 AND status IN ('completed', 'failed', 'killed', 'timed_out')
                 AND completed_at = ?5 AND metadata = ?6
             )",
            params![
                incarnation,
                row.harness,
                row.session_id,
                row.task_id,
                row.completed_at,
                row.metadata
            ],
        )?;
        if changed != 0 {
            record_revocation(tx, &incarnation, now_ms)?;
        }
        Ok(())
    })
}

fn retire(tx: &Transaction<'_>, candidate: &Candidate, now_ms: i64) -> rusqlite::Result<()> {
    let id = &candidate.id;
    let (status, completed_at, metadata) = match &candidate.command {
        Command::Ended {
            status,
            completed_at,
            metadata,
        } => (Some(status), Some(completed_at), Some(metadata)),
        Command::Missing => (None, None, None),
    };
    let changed = tx
        .prepare_cached(
            "UPDATE gh_speech_authorities SET phase = 'revoked', generation = generation + 1
         WHERE incarnation = ?1 AND phase = ?2 AND generation = ?3 AND record_digest = ?4
           AND harness = ?5 AND session_id = ?6 AND task_id = ?7
           AND CASE WHEN ?8 IS NULL THEN NOT EXISTS (
               SELECT 1 FROM bash_tasks WHERE harness = ?5 AND session_id = ?6 AND task_id = ?7
           ) ELSE EXISTS (
               SELECT 1 FROM bash_tasks WHERE harness = ?5 AND session_id = ?6 AND task_id = ?7
                   AND status = ?8 AND completed_at = ?9 AND metadata = ?10
           ) END",
        )?
        .execute(params![
            id.incarnation,
            id.phase,
            id.generation,
            candidate.digest,
            id.harness,
            id.session,
            id.task,
            status,
            completed_at,
            metadata,
        ])?;
    if changed != 0 {
        record_revocation(tx, &id.incarnation, now_ms)?;
    }
    Ok(())
}

pub(super) fn run_batch(
    db: &DbMutex,
    storage: &Path,
    cursor: &mut i64,
    now_ms: i64,
    cutoff: i64,
    limit: i64,
) -> Result<(), MaintenanceWriteError> {
    let (last, scanned, mut candidates) =
        crate::db::maintenance_write(db, super::BUSY_TIMEOUT, |conn| {
            if conn.is_readonly("main")? {
                return Ok((0, 0, Vec::new()));
            }
            let mut query = conn.prepare_cached(PAGE)?;
            let mut rows = query.query(params![*cursor, limit, cutoff])?;
            let mut last = *cursor;
            let mut scanned = 0;
            let mut candidates = Vec::new();
            while let Some(row) = rows.next()? {
                last = row.get(0)?;
                scanned += 1;
                if matches!(row.get_ref(11)?, rusqlite::types::ValueRef::Text(_)) {
                    // A malformed row is not evidence that the command ended.
                    if let Ok(candidate) = candidate(row) {
                        candidates.push(candidate);
                    }
                }
            }
            Ok((last, scanned, candidates))
        })?;
    // Neither filesystem checks nor JSON decoding need the connection lock.
    candidates.retain(|candidate| eligible(candidate, storage, cutoff));
    if !candidates.is_empty() {
        crate::db::maintenance_write(db, super::BUSY_TIMEOUT, |conn| {
            durable_revocation(conn, |tx| {
                for candidate in &candidates {
                    retire(tx, candidate, now_ms)?;
                }
                Ok(())
            })
        })?;
    }
    *cursor = if scanned < limit { 0 } else { last };
    Ok(())
}

#[cfg(test)]
mod tests;
