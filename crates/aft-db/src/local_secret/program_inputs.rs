//! Durable cancellation addresses for vault-owned program-input starts.

use super::cards::{encode, has_pending_rows, on_db, CardDb};
use aft_base::fs_lock::{process_alive, speech_process_identity};
use rusqlite::{params, Connection};
use subc_protocol::scope::ScopeStamp;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Owner {
    pub pid: u32,
    pub birth: Option<String>,
}

impl Owner {
    pub fn current() -> Self {
        let pid = std::process::id();
        Self {
            pid,
            birth: speech_process_identity(pid),
        }
    }

    fn state(&self) -> OwnerState {
        if let (Some(expected), Some(actual)) = (&self.birth, speech_process_identity(self.pid)) {
            if expected == &actual {
                OwnerState::Live
            } else {
                OwnerState::Gone
            }
        } else if process_alive(self.pid) {
            OwnerState::Unknown
        } else {
            OwnerState::Gone
        }
    }
}

enum OwnerState {
    Live,
    Gone,
    Unknown,
}

#[derive(Clone, Debug)]
pub struct PendingStart {
    pub start_id: String,
    pub stamp: ScopeStamp,
    pub expires_at_ms: i64,
    pub owner: Option<Owner>,
}

pub(super) fn has_pending(conn: &Connection) -> rusqlite::Result<bool> {
    has_pending_rows(
        conn,
        "SELECT EXISTS(SELECT 1 FROM local_secret_pending_program_inputs)",
        "no such table: local_secret_pending_program_inputs",
    )
}

pub fn record(conn: &Connection, start: &PendingStart) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO local_secret_pending_program_inputs
            (start_id, scope_stamp, expires_at_ms, owner_pid, owner_birth)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            start.start_id,
            encode(&start.stamp)?,
            start.expires_at_ms,
            start.owner.as_ref().map(|o| o.pid),
            birth(&start.owner)
        ],
    )?;
    Ok(())
}

pub fn pending(conn: &Connection) -> rusqlite::Result<Vec<PendingStart>> {
    let mut query = conn.prepare(
        "SELECT start_id, scope_stamp, expires_at_ms, owner_pid, owner_birth
         FROM local_secret_pending_program_inputs ORDER BY start_id",
    )?;
    let rows = query.query_map([], |row| {
        let stamp: String = row.get(1)?;
        let stamp = serde_json::from_str(&stamp).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                1,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })?;
        let pid: Option<u32> = row.get(3)?;
        let birth = row.get(4)?;
        Ok(PendingStart {
            start_id: row.get(0)?,
            stamp,
            expires_at_ms: row.get(2)?,
            owner: pid.map(|pid| Owner { pid, birth }),
        })
    })?;
    rows.collect()
}

fn birth(owner: &Option<Owner>) -> Option<&str> {
    owner.as_ref().and_then(|owner| owner.birth.as_deref())
}

pub fn update_end(conn: &Connection, start: &PendingStart, end: i64) -> rusqlite::Result<()> {
    let changed = conn.execute(
        "UPDATE local_secret_pending_program_inputs SET expires_at_ms = ?2
         WHERE start_id = ?1 AND owner_pid IS ?3 AND owner_birth IS ?4",
        params![
            start.start_id,
            end,
            start.owner.as_ref().map(|o| o.pid),
            birth(&start.owner)
        ],
    )?;
    if changed == 1 {
        Ok(())
    } else {
        Err(rusqlite::Error::QueryReturnedNoRows)
    }
}

pub fn settle(conn: &Connection, start: &PendingStart) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM local_secret_pending_program_inputs
         WHERE start_id = ?1 AND owner_pid IS ?2 AND owner_birth IS ?3",
        params![
            start.start_id,
            start.owner.as_ref().map(|o| o.pid),
            birth(&start.owner)
        ],
    )?;
    Ok(())
}

fn change_owner(
    conn: &Connection,
    start: &PendingStart,
    owner: Option<&Owner>,
) -> rusqlite::Result<bool> {
    let changed = conn.execute(
        "UPDATE local_secret_pending_program_inputs SET owner_pid = ?2, owner_birth = ?3
         WHERE start_id = ?1 AND owner_pid IS ?4 AND owner_birth IS ?5",
        params![
            start.start_id,
            owner.map(|o| o.pid),
            owner.and_then(|o| o.birth.as_deref()),
            start.owner.as_ref().map(|o| o.pid),
            birth(&start.owner)
        ],
    )?;
    Ok(changed == 1)
}

/// A stopped or recovered start got no answer to its cancel. Make the row
/// available to another broker even if the process that sent it is still alive.
pub fn release(conn: &Connection, start: &PendingStart) -> rusqlite::Result<()> {
    change_owner(conn, start, None)?;
    Ok(())
}

pub fn expire_unowned(conn: &Connection, start_id: &str, now_ms: i64) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM local_secret_pending_program_inputs
         WHERE start_id = ?1 AND owner_pid IS NULL AND expires_at_ms <= ?2",
        params![start_id, now_ms],
    )?;
    Ok(())
}

pub enum Claim {
    Cancel(PendingStart),
    Retry,
    Ended,
}

pub async fn rows(db: &CardDb) -> rusqlite::Result<Vec<PendingStart>> {
    on_db(db, pending).await
}

pub fn claim(conn: &Connection, mut start: PendingStart, now_ms: i64) -> rusqlite::Result<Claim> {
    if let Some(owner) = &start.owner {
        match owner.state() {
            OwnerState::Live => return Ok(Claim::Retry),
            OwnerState::Unknown if now_ms < start.expires_at_ms => return Ok(Claim::Retry),
            OwnerState::Unknown => {
                // Without proof that the original broker is gone, never send
                // a cancel on its behalf. Discard only if the question expired.
                let changed = conn.execute(
                    "DELETE FROM local_secret_pending_program_inputs
                     WHERE start_id = ?1 AND owner_pid = ?2 AND owner_birth IS ?3 AND expires_at_ms <= ?4",
                    params![start.start_id, owner.pid, owner.birth, now_ms],
                )?;
                return Ok(if changed == 1 {
                    Claim::Ended
                } else {
                    Claim::Retry
                });
            }
            OwnerState::Gone => {}
        }
    }
    let owner = Owner::current();
    if !change_owner(conn, &start, Some(&owner))? {
        // Another broker took the row, or it ended after the scan.
        return Ok(Claim::Retry);
    }
    start.owner = Some(owner);
    Ok(Claim::Cancel(start))
}
