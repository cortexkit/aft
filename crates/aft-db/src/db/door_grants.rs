//! Project approvals for individual door starts, never whole shell commands.
use super::access_grant_rows::{self, Revoke};
use super::program_grants::{decode_paths, encode_paths, project_covers, wire_path};
use super::{grant_ids, store_journal};
use aft_base::project_permission::{registered_id, ProjectLookup};
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use std::ffi::OsString;
use std::path::{Path, PathBuf};

const DDL: &str = "
CREATE TABLE IF NOT EXISTS door_grants (
    id TEXT NOT NULL PRIMARY KEY,
    project_root TEXT NOT NULL,
    project_id TEXT,
    worktrees TEXT NOT NULL,
    name TEXT NOT NULL,
    found_path TEXT NOT NULL,
    resolved_path TEXT NOT NULL,
    sha256 BLOB NOT NULL CHECK (length(sha256) = 32),
    file_identity TEXT NOT NULL,
    granted_at_ms INTEGER NOT NULL,
    card_ref TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS door_grants_name ON door_grants(name);";

pub(super) fn install(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(DDL)
}

pub(super) fn present(conn: &Connection) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='door_grants')",
        [],
        |r| r.get(0),
    )
}

pub fn exists(conn: &Connection, id: &str) -> rusqlite::Result<bool> {
    Ok(present(conn)?
        && conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM door_grants WHERE id=?1)",
            [id],
            |r| r.get(0),
        )?)
}

pub fn writable_store(conn: &Connection) -> rusqlite::Result<bool> {
    Ok(grant_ids::writable(conn)? && present(conn)?)
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct FileIdentity {
    pub device: u64,
    pub inode: u64,
    pub size: u64,
    pub modified: (i64, i64),
    pub changed: (i64, i64),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Pin {
    pub name: String,
    pub resolved_path: OsString,
    pub sha256: [u8; 32],
    pub file: FileIdentity,
}

impl Pin {
    pub fn matches(&self, current: &Self) -> bool {
        self.name == current.name
            && ((self.resolved_path == current.resolved_path && self.file == current.file)
                || self.sha256 == current.sha256)
    }
}

pub struct NewGrant<'a> {
    /// The project and paths from the card. Do not resolve them again after approval.
    pub project_root: &'a Path,
    pub project_id: Option<&'a str>,
    /// Only the offered worktrees the person chose to include.
    pub worktrees: &'a [PathBuf],
    pub found_path: &'a Path,
    pub pin: &'a Pin,
    pub card_ref: &'a str,
}

#[derive(Debug, Eq, PartialEq)]
pub struct Row {
    pub id: String,
    pub project_root: PathBuf,
    pub project_id: Option<String>,
    pub worktrees: Vec<PathBuf>,
    pub found_path: PathBuf,
    pub pin: Pin,
    pub granted_at_ms: i64,
    pub card_ref: String,
}

pub fn insert(conn: &Connection, grant: &NewGrant<'_>) -> rusqlite::Result<String> {
    let project_root = wire_path(grant.project_root)?;
    let worktrees = encode_paths(grant.worktrees)?;
    let found_path = wire_path(grant.found_path)?;
    let pin = grant.pin;
    if pin.name.is_empty()
        || !Path::new(&pin.resolved_path).is_absolute()
        || grant.card_ref.is_empty()
    {
        return Err(rusqlite::Error::InvalidQuery);
    }
    let resolved = encode(&pin.resolved_path)?;
    let file = encode(&pin.file)?;
    grant_ids::write(conn, |conn| {
        let id = grant_ids::local(conn)?;
        conn.execute(
            "INSERT INTO door_grants (id, project_root, project_id, worktrees, name, found_path,
                resolved_path, sha256, file_identity, granted_at_ms, card_ref)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)",
            params![
                id,
                project_root,
                registered_id(grant.project_id),
                worktrees,
                pin.name,
                found_path,
                resolved,
                pin.sha256.as_slice(),
                file,
                access_grant_rows::now_ms(),
                grant.card_ref,
            ],
        )?;
        Ok(id)
    })
}

fn encode(value: &impl Serialize) -> rusqlite::Result<String> {
    serde_json::to_string(value)
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))
}

fn decode<T: serde::de::DeserializeOwned>(
    row: &rusqlite::Row<'_>,
    index: usize,
) -> rusqlite::Result<T> {
    serde_json::from_str(&row.get::<_, String>(index)?).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            index,
            rusqlite::types::Type::Text,
            Box::new(error),
        )
    })
}

pub fn list(conn: &Connection) -> rusqlite::Result<Vec<Row>> {
    if !present(conn)? {
        return Ok(Vec::new());
    }
    rows(conn, None)
}

fn rows(conn: &Connection, name: Option<&str>) -> rusqlite::Result<Vec<Row>> {
    let columns = "SELECT id, project_root, project_id, worktrees, name, found_path,
                          resolved_path, sha256, file_identity, granted_at_ms, card_ref FROM door_grants";
    let filter = if name.is_some() { " WHERE name=?1" } else { "" };
    conn.prepare(&format!("{columns}{filter} ORDER BY rowid"))?
        .query_map(rusqlite::params_from_iter(name), |row| {
            Ok(Row {
                id: row.get(0)?,
                project_root: PathBuf::from(row.get::<_, String>(1)?),
                project_id: row.get(2)?,
                worktrees: decode_paths(row, 3)?,
                found_path: PathBuf::from(row.get::<_, String>(5)?),
                pin: Pin {
                    name: row.get(4)?,
                    resolved_path: decode(row, 6)?,
                    sha256: row
                        .get_ref(7)?
                        .as_blob()
                        .map_err(|error| {
                            rusqlite::Error::FromSqlConversionFailure(
                                7,
                                rusqlite::types::Type::Blob,
                                Box::new(error),
                            )
                        })?
                        .try_into()
                        .map_err(|error| {
                            rusqlite::Error::FromSqlConversionFailure(
                                7,
                                rusqlite::types::Type::Blob,
                                Box::new(error),
                            )
                        })?,
                    file: decode(row, 8)?,
                },
                granted_at_ms: row.get(9)?,
                card_ref: row.get(10)?,
            })
        })?
        .collect()
}

pub fn bind_legacy(conn: &Connection, row: &Row, id: &str) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE door_grants SET project_id=?1 WHERE id=?2 AND project_id IS ?3",
        params![id, row.id, row.project_id],
    )?;
    Ok(())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Coverage {
    None,
    Changed,
    Covered,
}

/// A coverage result is valid only under the caller's database lock and revoke
/// gate. `Changed` means the project has an approval for this name, but no pin
/// matches the executable selected for the start.
pub fn coverage(
    conn: &Connection,
    session_root: &Path,
    project: &ProjectLookup,
    pin: &Pin,
    mut is_registered_worktree_of: impl FnMut(&Path) -> bool,
) -> rusqlite::Result<Coverage> {
    let mut coverage = Coverage::None;
    if writable_store(conn)? {
        for row in rows(conn, Some(&pin.name))? {
            if let Some(id) = project.legacy_binding(&row.project_root, row.project_id.as_deref()) {
                bind_legacy(conn, &row, id)?;
            }
            if project_covers(
                &row.project_root,
                row.project_id.as_deref(),
                &row.worktrees,
                session_root,
                project,
                &mut is_registered_worktree_of,
            ) {
                if row.pin.matches(pin) {
                    return Ok(Coverage::Covered);
                }
                coverage = Coverage::Changed;
            }
        }
    }
    Ok(coverage)
}

pub(super) fn append_project_roots(
    conn: &Connection,
    roots: &mut Vec<PathBuf>,
) -> rusqlite::Result<()> {
    if present(conn)? {
        let mut stmt = conn.prepare("SELECT project_root, worktrees FROM door_grants")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            roots.push(PathBuf::from(row.get::<_, String>(0)?));
            roots.extend(decode_paths(row, 1)?);
        }
    }
    Ok(())
}

pub fn revoke_committed(
    conn: &Connection,
    id: &str,
) -> rusqlite::Result<store_journal::Revocation<()>> {
    if !id.starts_with("aftg_") || !present(conn)? {
        return Ok((Revoke::NotFound, None));
    }
    // Both project program stores use the same unique ID namespace. Recording
    // either under Program keeps the journal readable by older versions.
    store_journal::revoke_grant(conn, store_journal::GrantTable::Program, id, |conn| {
        let removed = conn.execute("DELETE FROM door_grants WHERE id=?1", [id])?;
        Ok(if removed != 0 {
            Revoke::Revoked(())
        } else {
            Revoke::NotFound
        })
    })
}

#[cfg(test)]
#[path = "door_grants_tests.rs"]
mod tests;
