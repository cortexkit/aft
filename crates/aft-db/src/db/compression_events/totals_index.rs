//! The covering index behind the full compression totals.
//!
//! Both full sums, one per project and one per session, read every matching
//! event. The original `idx_compression_project_key` and
//! `idx_compression_session` hold neither the token counts nor every filter
//! column, so each event also costs a table lookup. This index holds all of
//! them, and because the session id follows the project it serves both sums:
//! a second index would add its own write to every insert and delete.
//!
//! An AFT without this index still opens the store and names the original
//! indexes in its queries, so those stay.
//!
//! `CREATE INDEX` keeps SQLite's write lock until it has read the whole table.
//! Opening a database therefore builds the index only while the table is
//! small. A larger table gets it from the maintenance thread, on a separate
//! connection, and the build gives up when another thread needs the shared
//! connection. Until a build finishes, the sums use the original indexes.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rusqlite::{Connection, OpenFlags};

use crate::db::{DbMutex, SqliteStore, TrackedConnection};

const CREATE: &str = "CREATE INDEX IF NOT EXISTS idx_compression_totals
    ON compression_events(harness, project_key, session_id, id, original_tokens, compressed_tokens)";

/// Tables up to this size get the index while the database opens.
pub(super) const BUILD_AT_OPEN_ROWS: i64 = 1_000;

/// SQLite instructions between two checks for a waiting caller. A thousand of
/// them take well under a millisecond.
const CHECK_EVERY_INSTRUCTIONS: i32 = 1_000;

/// How long the shared connection may stay held before a build gives up.
/// Ordinary statements finish sooner. A write cannot: it holds the connection
/// while it waits for the write lock that the build has.
const GIVE_UP_AFTER: Duration = Duration::from_millis(2);

pub(super) fn exists(conn: &Connection) -> rusqlite::Result<bool> {
    conn.prepare_cached(
        "SELECT EXISTS (SELECT 1 FROM main.sqlite_master
         WHERE type = 'index' AND name = 'idx_compression_totals')",
    )?
    .query_row([], |row| row.get(0))
}

/// Create the index during open unless that would read a large table.
pub(crate) fn install_if_small(conn: &Connection) -> rusqlite::Result<()> {
    if exists(conn)? {
        return Ok(());
    }
    let large: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM compression_events LIMIT 1 OFFSET ?1)",
        [BUILD_AT_OPEN_ROWS],
        |row| row.get(0),
    )?;
    if !large {
        conn.execute_batch(CREATE)?;
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Build {
    NotNeeded,
    Built,
    /// Another thread or process needed the database; try again later.
    GaveUp,
}

/// Build the index if the database is missing it, without making a user of
/// the shared connection wait for the build.
pub(super) fn build_if_missing(db: &Arc<DbMutex>) -> rusqlite::Result<Build> {
    build_if_missing_observed(db, || {})
}

/// `before_check` runs before each check for a waiting caller, so that a test
/// can make one appear in the middle of a build.
pub(super) fn build_if_missing_observed(
    db: &Arc<DbMutex>,
    mut before_check: impl FnMut() + Send + 'static,
) -> rusqlite::Result<Build> {
    let path = {
        let Ok(shared) = db.try_lock() else {
            return Ok(Build::GaveUp);
        };
        let Some(path) = shared.path().filter(|path| !path.is_empty()) else {
            return Ok(Build::NotNeeded);
        };
        let path = PathBuf::from(path);
        if crate::production_storage::protected(&path) || exists(&shared)? {
            return Ok(Build::NotNeeded);
        }
        path
    };
    // Without SQLITE_OPEN_CREATE a database removed meanwhile stays removed.
    let mut conn = TrackedConnection::open_path_with_flags(
        &path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        SqliteStore::AftDb,
    )?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    conn.busy_timeout(Duration::ZERO)?;
    let shared = Arc::clone(db);
    let mut held_since = None;
    conn.progress_handler(
        CHECK_EVERY_INSTRUCTIONS,
        Some(move || {
            before_check();
            if !shared.is_held() {
                held_since = None;
                return false;
            }
            held_since.get_or_insert_with(Instant::now).elapsed() >= GIVE_UP_AFTER
        }),
    )?;
    match conn.execute_batch(CREATE) {
        Ok(()) => Ok(Build::Built),
        // The failed statement rolled back, so nothing of the index remains.
        Err(error)
            if crate::db::is_busy_error(&error)
                || error.sqlite_error_code() == Some(rusqlite::ErrorCode::OperationInterrupted) =>
        {
            Ok(Build::GaveUp)
        }
        Err(error) => Err(error),
    }
}
