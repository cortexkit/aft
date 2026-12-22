//! Everything the check of a command that asks to run outside the sandbox
//! reads from the database, as owned values.
//!
//! That check walks repositories and program folders, which can take seconds.
//! It reads this snapshot under the database mutex, releases the mutex for the
//! filesystem work, and reads the snapshot again before it uses the result: an
//! unequal second read means the result was worked out from stale rows.
use std::path::PathBuf;

use rusqlite::Connection;

use super::{access_grant_rows, program_grants, remote_grant_rows};
use crate::access_policy::GrantKind;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SavedAuthority {
    /// Whether this connection can hold saved programs at all. A failed probe
    /// counts as no.
    pub program_store_writable: bool,
    pub programs: Vec<program_grants::Row>,
    /// Every project folder the database records.
    pub project_roots: Vec<PathBuf>,
    /// Paths a sandboxed agent may write by a live saved grant.
    pub live_writes: Vec<(PathBuf, GrantKind)>,
    /// Folders a remote caller may write.
    pub remote_writes: Vec<PathBuf>,
}

impl SavedAuthority {
    /// Runs only SQL, so it is safe to call with the shared mutex held.
    pub fn read(conn: &Connection) -> rusqlite::Result<Self> {
        Ok(Self {
            program_store_writable: program_grants::writable_store(conn).unwrap_or(false),
            programs: program_grants::list(conn, None)?,
            project_roots: program_grants::known_project_roots(conn)?,
            live_writes: access_grant_rows::live_write_paths(conn)?,
            remote_writes: remote_grant_rows::list(conn, None)?
                .into_iter()
                .filter(|row| row.mode == remote_grant_rows::Mode::ReadWrite)
                .map(|row| PathBuf::from(row.folder))
                .collect(),
        })
    }
}
