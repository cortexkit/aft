//! Records irreversible changes outside aft.db so restoring an old database
//! cannot re-enable a permission or cause an admitted call to run twice.

mod files;

use super::{access_asks::AskKey, call_ledger as ledger};
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

pub use files::FILE_NAMES;

const SEQ_KEY: &str = "journal_seq";

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GrantTable {
    Access,
    Remote,
    Program,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Change {
    Revoke {
        table: GrantTable,
        id: String,
    },
    Claim {
        owner: String,
        scope_ref: String,
        epoch: u64,
        args_hash: String,
    },
    Call {
        carrier: String,
        key: String,
        digest: String,
        scope: Option<ledger::ScopeIdentity>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        approved_event: Option<String>,
    },
}

#[derive(Deserialize, Serialize)]
struct Line {
    seq: i64,
    at: i64,
    #[serde(flatten)]
    change: Change,
}

/// A journal line for a change made inside a SQLite transaction. Append only
/// after committing, with the shared connection already released.
#[must_use]
pub struct CommittedLine {
    dir: PathBuf,
    line: Line,
}

impl CommittedLine {
    pub fn append(self) {
        if let Err(error) = files::append(&self.dir, self.line) {
            tracing::warn!(error = %error, "could not append to the database recovery journal");
        }
    }
}

pub fn append(line: Option<CommittedLine>) {
    if let Some(line) = line {
        line.append();
    }
}

fn record(
    conn: &Connection,
    change: impl FnOnce() -> Change,
) -> rusqlite::Result<Option<CommittedLine>> {
    if !ledger::is_provider_process() {
        return Ok(None);
    }
    let Some(dir) = conn
        .path()
        .filter(|path| !path.is_empty())
        .and_then(|path| Path::new(path).parent())
    else {
        return Ok(None);
    };
    record_at(conn, dir, change())
}

fn record_at(
    conn: &Connection,
    dir: &Path,
    change: Change,
) -> rusqlite::Result<Option<CommittedLine>> {
    debug_assert!(!conn.is_autocommit());
    let at = ledger::now_ms();
    let seq = conn.prepare_cached(
        "INSERT INTO host_state (key,value,updated_at) VALUES ('journal_seq','1',?1)
         ON CONFLICT(key) DO UPDATE SET value=CAST(value AS INTEGER)+1, updated_at=excluded.updated_at
         RETURNING CAST(value AS INTEGER)",
    )?.query_row([at], |row| row.get(0))?;
    Ok(Some(CommittedLine {
        dir: dir.to_owned(),
        line: Line { seq, at, change },
    }))
}

/// A withdrawal must reach the journal before the database commits. If the
/// transaction fails, replaying the withdrawal only removes a saved grant.
pub(super) fn revoke(
    conn: &Connection,
    table: GrantTable,
    id: &str,
) -> rusqlite::Result<Option<AuthorityCompaction>> {
    let Some(CommittedLine { dir, line }) = record(conn, || Change::Revoke {
        table,
        id: id.to_owned(),
    })?
    else {
        return Ok(None);
    };
    match files::append_revocation(&dir, &line) {
        Ok(needs_compaction) => Ok(needs_compaction.then_some(AuthorityCompaction(dir))),
        Err(error) => {
            tracing::warn!(error = %error, "could not append to the database recovery journal");
            Ok(None)
        }
    }
}

/// Compact after the withdrawal commits, without holding the shared connection.
#[must_use]
pub struct AuthorityCompaction(PathBuf);

impl AuthorityCompaction {
    pub fn finish(self) {
        if let Err(error) = files::compact_authority(&self.0) {
            tracing::warn!(error = %error, "could not compact the database recovery journal");
        }
    }
}

pub fn finish_revocation(compaction: Option<AuthorityCompaction>) {
    if let Some(compaction) = compaction {
        compaction.finish();
    }
}

pub type Revocation<T> = (
    super::access_grant_rows::Revoke<T>,
    Option<AuthorityCompaction>,
);

pub(super) fn revoke_grant<T>(
    conn: &Connection,
    table: GrantTable,
    id: &str,
    remove: impl FnOnce(&Connection) -> rusqlite::Result<super::access_grant_rows::Revoke<T>>,
) -> rusqlite::Result<Revocation<T>> {
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let result = remove(&tx)?;
    let compaction = if matches!(result, super::access_grant_rows::Revoke::Revoked(_)) {
        revoke(&tx, table, id)?
    } else {
        None
    };
    tx.commit()?;
    Ok((result, compaction))
}

pub(super) fn claim(conn: &Connection, key: &AskKey) -> rusqlite::Result<Option<CommittedLine>> {
    record(conn, || Change::Claim {
        owner: key.scope.owner.clone(),
        scope_ref: key.scope.scope_ref.clone(),
        epoch: key.scope.epoch,
        args_hash: key.args_hash.clone(),
    })
}

pub(super) fn call(
    conn: &Connection,
    key: &ledger::Key,
    digest: &str,
    scope: Option<&ledger::ScopeIdentity>,
) -> rusqlite::Result<Option<CommittedLine>> {
    record_call(conn, key, digest, scope, None)
}

pub(super) fn approved(
    conn: &Connection,
    row: &ledger::Row,
) -> rusqlite::Result<Option<CommittedLine>> {
    record_call(
        conn,
        &row.key,
        &row.digest,
        row.scope.as_ref(),
        Some(&row.event_id),
    )
}

fn record_call(
    conn: &Connection,
    key: &ledger::Key,
    digest: &str,
    scope: Option<&ledger::ScopeIdentity>,
    approved_event: Option<&str>,
) -> rusqlite::Result<Option<CommittedLine>> {
    record(conn, || Change::Call {
        carrier: key.carrier.clone(),
        key: key.call_key.clone(),
        digest: digest.to_owned(),
        scope: scope.cloned(),
        approved_event: approved_event.map(str::to_owned),
    })
}

fn sequence(conn: &Connection) -> rusqlite::Result<i64> {
    Ok(conn
        .query_row(
            "SELECT CAST(value AS INTEGER) FROM host_state WHERE key=?1",
            [SEQ_KEY],
            |row| row.get(0),
        )
        .optional()?
        .unwrap_or(0))
}

/// Used to find the task artifact for a call whose database row was lost.
pub struct LostCall {
    pub admitted_at_ms: i64,
    pub scope: Option<ledger::ScopeIdentity>,
    digest: String,
    approved_event: Option<String>,
}

/// Repair the provider connection before callers can use it. Only scan task folders when a
/// recent admission was actually lost. Normal ledger recovery runs afterwards.
pub fn repair_on_open(
    conn: &Connection,
    path: &Path,
    find_tasks: impl FnOnce(
        &Path,
        &HashMap<ledger::Key, LostCall>,
    ) -> HashMap<ledger::Key, super::bash_tasks::BashTaskRow>,
) -> rusqlite::Result<()> {
    if !ledger::is_provider_process() || !super::grant_ids::writable(conn)? {
        return Ok(());
    }
    let dir = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    repair(conn, dir, find_tasks)
}

fn repair(
    conn: &Connection,
    dir: &Path,
    find_tasks: impl FnOnce(
        &Path,
        &HashMap<ledger::Key, LostCall>,
    ) -> HashMap<ledger::Key, super::bash_tasks::BashTaskRow>,
) -> rusqlite::Result<()> {
    let lines = files::read_at_start(dir);
    let Some(highest) = lines.last().map(|line| line.seq) else {
        return Ok(());
    };
    let before = sequence(conn)?;
    if highest <= before {
        return Ok(());
    }

    let recent = ledger::now_ms().saturating_sub(ledger::RETENTION_MS);
    let lost = lines.into_iter().filter(|line| line.seq > before);
    let mut calls = HashMap::new();
    let mut authority = Vec::new();
    for line in lost {
        match line.change {
            Change::Call {
                carrier,
                key,
                digest,
                scope,
                approved_event,
            } if line.at >= recent => {
                calls.insert(
                    ledger::Key {
                        carrier,
                        call_key: key,
                    },
                    LostCall {
                        admitted_at_ms: line.at,
                        scope,
                        digest,
                        approved_event,
                    },
                );
            }
            Change::Call { .. } => {}
            change => authority.push(change),
        }
    }
    let mut tasks = if calls.is_empty() {
        HashMap::new()
    } else {
        find_tasks(dir, &calls)
    };

    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    for change in authority {
        match change {
            Change::Revoke { table, id } => {
                let delete = match table {
                    GrantTable::Access => "DELETE FROM access_grants WHERE grant_id=?1",
                    GrantTable::Remote if super::remote_grant_rows::present(&tx)? => {
                        "DELETE FROM remote_folder_grants WHERE id=?1"
                    }
                    GrantTable::Remote => continue,
                    GrantTable::Program => {
                        if super::door_grants::present(&tx)? {
                            tx.execute("DELETE FROM door_grants WHERE id=?1", [&id])?;
                        }
                        "DELETE FROM program_grants WHERE id=?1"
                    }
                };
                tx.execute(delete, [id])?;
            }
            Change::Claim {
                owner,
                scope_ref,
                epoch,
                args_hash,
            } => {
                tx.execute("DELETE FROM access_asks WHERE owner=?1 AND scope_ref=?2 AND epoch=?3 AND args_hash=?4",
                           params![owner, scope_ref, epoch.to_string(), args_hash])?;
            }
            Change::Call { .. } => unreachable!("call admissions are repaired separately"),
        }
    }
    for (key, call) in calls {
        let task = tasks.remove(&key);
        if let Some(task) = &task {
            super::bash_tasks::insert_bash_task_if_missing(&tx, task)?;
        }
        ledger::restore_admission(
            &tx,
            &key,
            &call.digest,
            call.scope.as_ref(),
            task.as_ref().map(|task| task.task_id.as_str()),
            call.approved_event.as_deref(),
        )?;
    }
    super::state::set_host_state(&tx, SEQ_KEY, &highest.to_string(), ledger::now_ms())?;
    tx.commit()
}

#[cfg(test)]
mod tests;
