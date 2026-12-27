//! Durable speech rows. Authority validation belongs to the caller.

use std::path::Path;
use std::time::Duration;

use rusqlite::{params, OptionalExtension};

use super::{SqliteStore, TrackedConnection};

mod orphaned;
pub(crate) mod retention;

pub use orphaned::revoke_finished_task;

pub const BUSY_TIMEOUT: Duration = Duration::from_millis(50);

pub(crate) const LEGACY_DISPATCH_MIGRATION: &str = r#"
CREATE TABLE IF NOT EXISTS gh_speech_legacy_dispatch (
    request_nonce TEXT PRIMARY KEY NOT NULL,
    incarnation TEXT NOT NULL,
    forwarding_run TEXT NOT NULL,
    state TEXT NOT NULL CHECK(state IN ('queued','settled')),
    enqueued_at_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS gh_speech_legacy_pending ON gh_speech_legacy_dispatch(incarnation,state);
"#;

pub(crate) const MIGRATION: &str = r#"
CREATE TABLE IF NOT EXISTS gh_speech_authorities (
    incarnation TEXT PRIMARY KEY NOT NULL,
    minting_run TEXT NOT NULL,
    harness TEXT NOT NULL,
    session_id TEXT NOT NULL,
    task_id TEXT NOT NULL,
    record_json TEXT NOT NULL,
    record_digest BLOB NOT NULL CHECK(length(record_digest)=32),
    ticket_digest BLOB UNIQUE CHECK(ticket_digest IS NULL OR length(ticket_digest)=32),
    phase TEXT NOT NULL CHECK(phase IN ('candidate','active','revoked')),
    generation INTEGER NOT NULL DEFAULT 0 CHECK(generation>=0),
    UNIQUE(harness,session_id,task_id)
);
CREATE INDEX IF NOT EXISTS gh_speech_task_identity ON gh_speech_authorities(session_id,task_id);
CREATE TABLE IF NOT EXISTS gh_speech_task_revocations (
    incarnation TEXT PRIMARY KEY NOT NULL,
    reason TEXT NOT NULL,
    recorded_at_ms INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS gh_speech_scope_ends (
    owner TEXT NOT NULL,
    scope_ref TEXT NOT NULL,
    epoch TEXT NOT NULL,
    evidence_json TEXT NOT NULL,
    recorded_at_ms INTEGER NOT NULL,
    PRIMARY KEY(owner,scope_ref,epoch)
);
CREATE TABLE IF NOT EXISTS gh_speech_policy_versions (
    artifact_id TEXT NOT NULL,
    version TEXT NOT NULL,
    digest BLOB NOT NULL CHECK(length(digest)=32),
    envelope BLOB NOT NULL,
    PRIMARY KEY(artifact_id,version)
);
CREATE TABLE IF NOT EXISTS gh_speech_policy_watermarks (
    artifact_id TEXT PRIMARY KEY NOT NULL,
    version TEXT NOT NULL,
    digest BLOB NOT NULL CHECK(length(digest)=32),
    generation INTEGER NOT NULL CHECK(generation>=0)
);
CREATE TABLE IF NOT EXISTS gh_speech_requests (
    request_nonce TEXT PRIMARY KEY NOT NULL,
    incarnation TEXT NOT NULL,
    payload_digest BLOB NOT NULL CHECK(length(payload_digest)=32),
    expect_json TEXT NOT NULL,
    prepared_at_ms INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS gh_speech_initialization (
    singleton INTEGER PRIMARY KEY CHECK(singleton=1),
    initialized INTEGER NOT NULL CHECK(initialized IN (0,1))
);
INSERT OR IGNORE INTO gh_speech_initialization(singleton,initialized) VALUES(1,0);
"#;

/// The command lists that came with AFT and that saved authorities name by
/// their digest. `gh_speech_policy_versions` can't hold them: older AFT
/// versions keep their ledger of signed lists there and refuse every bot
/// command if they find a row in it before they have set it up.
const COMMAND_LISTS_DDL: &str = r#"
CREATE TABLE IF NOT EXISTS gh_speech_command_lists (
    digest BLOB PRIMARY KEY NOT NULL CHECK(length(digest)=32),
    list BLOB NOT NULL,
    stored_at_ms INTEGER NOT NULL
);
"#;

/// Older AFT versions still open schema 29 and leave this table alone.
pub(super) fn install(conn: &rusqlite::Connection) -> rusqlite::Result<()> {
    conn.execute_batch(COMMAND_LISTS_DDL)
}

/// Make sure that `digest` names exactly `list`. False means that another
/// content is stored under it; the caller must not refer to it then.
pub fn store_command_list(
    conn: &rusqlite::Connection,
    digest: &[u8],
    list: &[u8],
    now_ms: i64,
) -> rusqlite::Result<bool> {
    conn.execute(
        "INSERT OR IGNORE INTO gh_speech_command_lists(digest,list,stored_at_ms) VALUES(?1,?2,?3)",
        params![digest, list, now_ms],
    )?;
    let same = conn
        .query_row(
            "SELECT list=?2 FROM gh_speech_command_lists WHERE digest=?1",
            params![digest, list],
            |row| row.get(0),
        )
        .optional()?;
    Ok(same.unwrap_or(false))
}

/// The bytes stored under `digest`. The caller must check that they match it.
pub fn command_list(
    conn: &rusqlite::Connection,
    digest: &[u8],
) -> rusqlite::Result<Option<Vec<u8>>> {
    conn.query_row(
        "SELECT list FROM gh_speech_command_lists WHERE digest=?1",
        [digest],
        |row| row.get(0),
    )
    .optional()
}

pub fn connect(path: &Path) -> rusqlite::Result<TrackedConnection> {
    connect_with_busy_timeout(path, BUSY_TIMEOUT)
}

pub fn connect_with_busy_timeout(
    path: &Path,
    timeout: Duration,
) -> rusqlite::Result<TrackedConnection> {
    let conn = TrackedConnection::open_path_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE,
        SqliteStore::AftDb,
    )?;
    conn.close_in_background();
    conn.busy_timeout(timeout)?;
    make_durable(&conn)?;
    Ok(conn)
}

/// Make every commit on `conn` reach the drive before it returns.
pub fn make_durable(conn: &rusqlite::Connection) -> rusqlite::Result<()> {
    conn.pragma_update(None, "synchronous", "FULL")?;
    // macOS fsync can leave data in the drive cache. Use F_FULLFSYNC so
    // commits granting or revoking permission to speak survive power loss.
    #[cfg(target_os = "macos")]
    conn.pragma_update(None, "fullfsync", true)?;
    Ok(())
}

pub fn schema_version(conn: &rusqlite::Connection) -> rusqlite::Result<u32> {
    super::current_schema_version(conn)
}

pub struct AuthorityRow {
    pub record_json: String,
    pub record_digest: Vec<u8>,
    pub ticket_digest: Option<Vec<u8>>,
    pub phase: String,
    pub generation: i64,
    pub minting_run: String,
    pub harness: String,
    pub session_id: String,
    pub task_id: String,
}

pub fn load(
    conn: &rusqlite::Connection,
    incarnation: &str,
) -> rusqlite::Result<Option<AuthorityRow>> {
    conn.query_row(
        "SELECT record_json,record_digest,ticket_digest,phase,generation,minting_run,harness,session_id,task_id
             FROM gh_speech_authorities WHERE incarnation=?1",
        [incarnation],
        |row| Ok(AuthorityRow {
            record_json: row.get(0)?, record_digest: row.get(1)?, ticket_digest: row.get(2)?,
            phase: row.get(3)?, generation: row.get(4)?, minting_run: row.get(5)?,
            harness: row.get(6)?, session_id: row.get(7)?, task_id: row.get(8)?,
        }),
    ).optional()
}

pub fn capture(
    conn: &rusqlite::Connection,
    incarnation: &str,
    row: &AuthorityRow,
) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO gh_speech_authorities(incarnation,minting_run,harness,session_id,task_id,record_json,record_digest,phase)
             VALUES(?1,?2,?3,?4,?5,?6,?7,'candidate')",
        params![incarnation,row.minting_run,row.harness,row.session_id,row.task_id,row.record_json,row.record_digest],
    )?;
    Ok(())
}

pub struct ScopeEndRow {
    pub owner: String,
    pub scope_ref: String,
    pub epoch: String,
    pub evidence_json: String,
    pub recorded_at_ms: i64,
}

pub fn record_end(conn: &rusqlite::Connection, row: &ScopeEndRow) -> rusqlite::Result<()> {
    conn.execute("INSERT OR IGNORE INTO gh_speech_scope_ends(owner,scope_ref,epoch,evidence_json,recorded_at_ms) VALUES(?1,?2,?3,?4,?5)",
        params![row.owner,row.scope_ref,row.epoch,row.evidence_json,row.recorded_at_ms])?;
    Ok(())
}
