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
//! connection. It cannot see a writer in another AFT process, which waits for
//! the write lock for up to `STEADY_BUSY_TIMEOUT`, so a build also gives up
//! after a second. Until a build finishes, the sums use the original indexes.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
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

/// How long one build may keep the write lock. 250,000 events took 0.15 s, so
/// only a very large store or a slow disk reaches this.
const LONGEST_BUILD: Duration = Duration::from_secs(1);

/// The next build after one that took too long would most likely take too long
/// as well, so it waits this long instead of the usual minute.
pub(super) const RETRY_AFTER_LONG_BUILD: Duration = Duration::from_secs(60 * 60);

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
    /// Another thread or process was using the database.
    CallerWaiting,
    /// The build reached its time limit.
    TookTooLong,
    /// Not tried, because an earlier build took too long.
    Postponed,
}

/// Remembers when a build that took too long may be tried again.
pub(super) struct Schedule {
    not_before: Mutex<Option<Instant>>,
}

/// One for the process: it has one shared `aft.db`.
pub(super) static SCHEDULE: Schedule = Schedule::new();

impl Schedule {
    pub(super) const fn new() -> Self {
        Self {
            not_before: Mutex::new(None),
        }
    }

    /// Build the index if the database is missing it, without making a user of
    /// the database wait long for the build.
    pub(super) fn build_if_missing(
        &self,
        db: &Arc<DbMutex>,
        now: Instant,
    ) -> rusqlite::Result<Build> {
        self.build_within(db, now, LONGEST_BUILD)
    }

    pub(super) fn build_within(
        &self,
        db: &Arc<DbMutex>,
        now: Instant,
        limit: Duration,
    ) -> rusqlite::Result<Build> {
        if self.not_before.lock().is_some_and(|at| now < at) {
            return Ok(Build::Postponed);
        }
        let outcome = build_observed(db, limit, || {})?;
        if outcome == Build::TookTooLong {
            *self.not_before.lock() = Some(now + RETRY_AFTER_LONG_BUILD);
        }
        Ok(outcome)
    }
}

/// `before_check` runs before each check for a waiting caller, so that a test
/// can make one appear in the middle of a build.
pub(super) fn build_observed(
    db: &Arc<DbMutex>,
    limit: Duration,
    mut before_check: impl FnMut() + Send + 'static,
) -> rusqlite::Result<Build> {
    let path = {
        let Ok(shared) = db.try_lock() else {
            return Ok(Build::CallerWaiting);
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
    let took_too_long = Arc::new(AtomicBool::new(false));
    let over_limit = Arc::clone(&took_too_long);
    let started = Instant::now();
    conn.progress_handler(
        CHECK_EVERY_INSTRUCTIONS,
        Some(move || {
            before_check();
            if started.elapsed() >= limit {
                over_limit.store(true, Ordering::Relaxed);
                return true;
            }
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
            Ok(if took_too_long.load(Ordering::Relaxed) {
                Build::TookTooLong
            } else {
                Build::CallerWaiting
            })
        }
        Err(error) => Err(error),
    }
}
