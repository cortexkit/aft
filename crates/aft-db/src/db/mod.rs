use rusqlite::{Connection, OpenFlags, TransactionBehavior};

pub use aft_base::live_db_files as file_identity;
pub mod connection_mutex;
pub mod lifecycle;
pub(crate) mod sealed_database;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod shm_diagnostics;
pub mod write_ledger;
pub use connection_mutex::{DbGuard, DbMutex};
pub use lifecycle::{
    connection_snapshot, SqliteConnectionSnapshot, SqliteStore, SqliteStoreCount, TrackedConnection,
};
use std::fmt;
use std::path::Path;
use std::time::Duration;

pub mod access_asks;
pub mod access_grant_rows;
pub mod access_grants;
pub mod access_scope_ends;
pub mod backup_rows;
pub mod backups;
pub mod bash_tasks;
pub mod bash_watches;
pub mod call_ledger;
pub mod catalog_edit_modes;
pub mod codemode_owners;
pub mod compression_events;
#[cfg(any(
    debug_assertions,
    feature = "test-timing-hooks",
    feature = "test-hooks"
))]
pub mod contention_probe;
pub mod damage;
pub mod deferred_checkpoint;
pub mod display_records;
pub mod door_grants;
pub mod gh_speech;
pub mod github_read_cache;
mod grant_ids;
pub mod personal_task_claims;
pub mod program_grants;
pub mod remote_audit_rows;
pub mod remote_exec;
pub mod remote_grant_rows;
pub mod removal;
#[cfg(test)]
mod retention_page_tests;
pub mod rich_ui;
pub mod runner_harness_keys;
pub mod sandbox_escape_records;
pub mod saved_authority;
pub mod standing_roots;
pub mod state;
pub mod store_journal;

#[cfg(test)]
mod local_secret_tables_tests;
/// Offline reconciliation of the write ledger against the bytes SQLite pushes
/// into a real callgraph store. Test-only: the probe wraps the platform VFS to
/// count writes per file, which production has no reason to do.
#[cfg(test)]
pub(crate) mod wal_credit_probe;

pub const CURRENT_SCHEMA_VERSION: u32 = 29;
/// First AFT plugin release with the current database schema (major, minor, patch).
pub const FIRST_PLUGIN_VERSION_WITH_CURRENT_SCHEMA: [u64; 3] = [0, 65, 0];

const MIGRATION_VERSIONS: &[u32] = &[
    1,
    2,
    3,
    4,
    5,
    6,
    7,
    8,
    9,
    10,
    11,
    12,
    13,
    14,
    15,
    16,
    17,
    18,
    19,
    rich_ui::SCHEMA_VERSION,
    21,
    22,
    23,
    24,
    25,
    26,
    access_grant_rows::SCHEMA_VERSION,
    access_grant_rows::SOURCE_SCHEMA_VERSION,
    call_ledger::CARRIER_CUSTODY_SCHEMA_VERSION,
];

// Performance-only indexes do not change the table format or reader floor.
// Install them on writable opens, including databases already at schema 18.
const ADDITIVE_INDEXES: &str = r#"
CREATE INDEX IF NOT EXISTS idx_bash_tasks_task_owner ON bash_tasks(task_id, harness, session_id);
-- The operator Shells inventory selects unfinished and recently finished
-- tasks by completion time; without this index that is a whole-table scan.
CREATE INDEX IF NOT EXISTS idx_bash_tasks_completed_at ON bash_tasks(completed_at);
CREATE INDEX IF NOT EXISTS idx_bash_tasks_project_replay
  ON bash_tasks(harness, project_key, started_at, task_id)
  WHERE status NOT IN ('completed', 'failed', 'killed', 'timed_out', 'fate_unknown')
     OR completion_delivered = 0
     OR CASE WHEN json_valid(metadata)
             THEN json_type(metadata, '$.completion_delivered') = 'false'
             ELSE 0 END;
"#;

const MIGRATION_V14: &str = r#"
CREATE TABLE IF NOT EXISTS remote_exec_policies (
  project_root TEXT NOT NULL, harness TEXT NOT NULL, session TEXT NOT NULL,
  principal TEXT NOT NULL, owner TEXT NOT NULL, scope_ref TEXT NOT NULL,
  epoch TEXT NOT NULL, preset TEXT NOT NULL, params TEXT NOT NULL,
  last_used INTEGER NOT NULL,
  UNIQUE(project_root,harness,session,principal,owner,scope_ref,epoch,preset)
);
CREATE INDEX IF NOT EXISTS idx_remote_exec_policies_used ON remote_exec_policies(last_used);
"#;

const MIGRATION_V13: &str = r#"
CREATE INDEX IF NOT EXISTS idx_bash_tasks_terminal_retention
  ON bash_tasks (completed_at)
  WHERE completion_delivered = 1
    AND completed_at IS NOT NULL
    AND status IN ('completed', 'failed', 'killed', 'timed_out');
"#;

const MIGRATION_V12: &str = r#"
CREATE TABLE IF NOT EXISTS write_ledger_unmeasurable_minutes (
  minute_ts INTEGER NOT NULL,
  root_id TEXT NOT NULL,
  seam TEXT NOT NULL,
  reason TEXT NOT NULL,
  estimate_basis TEXT,
  observations INTEGER NOT NULL,
  estimated_physical_bytes INTEGER NOT NULL,
  estimate_available INTEGER NOT NULL,
  PRIMARY KEY (minute_ts, root_id, seam)
);
CREATE INDEX IF NOT EXISTS idx_write_ledger_unmeasurable_window
  ON write_ledger_unmeasurable_minutes (minute_ts);
"#;

const MIGRATION_V11: &str = r#"
CREATE TABLE IF NOT EXISTS write_ledger_minutes (
  minute_ts INTEGER NOT NULL,
  domain TEXT NOT NULL,
  root_id TEXT NOT NULL,
  logical_bytes INTEGER NOT NULL,
  physical_bytes INTEGER NOT NULL,
  PRIMARY KEY (minute_ts, domain, root_id)
);
CREATE INDEX IF NOT EXISTS idx_write_ledger_minutes_window
  ON write_ledger_minutes (minute_ts);
CREATE TABLE IF NOT EXISTS write_ledger_process_minutes (
  minute_ts INTEGER NOT NULL PRIMARY KEY,
  logical_bytes INTEGER NOT NULL,
  physical_bytes INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS write_ledger_meta (
  singleton INTEGER NOT NULL PRIMARY KEY CHECK (singleton = 1),
  started_ms INTEGER NOT NULL
);
"#;

const MIGRATION_V10: &str = r#"
CREATE TABLE IF NOT EXISTS compression_event_rollups (
  harness TEXT NOT NULL,
  project_key TEXT NOT NULL,
  session_is_null INTEGER NOT NULL,
  session_id TEXT NOT NULL,
  events INTEGER NOT NULL,
  original_tokens INTEGER NOT NULL,
  compressed_tokens INTEGER NOT NULL,
  PRIMARY KEY (harness, project_key, session_is_null, session_id)
);
CREATE INDEX IF NOT EXISTS idx_compression_created ON compression_events(created_at, id);
CREATE TABLE IF NOT EXISTS compression_retention_cursor (
  singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
  created_at INTEGER NOT NULL,
  event_id INTEGER NOT NULL
);
"#;

const MIGRATION_V1: &str = r#"
CREATE TABLE IF NOT EXISTS schema_version (
  version INTEGER NOT NULL PRIMARY KEY
);

CREATE TABLE IF NOT EXISTS bash_tasks (
  harness      TEXT NOT NULL,
  session_id   TEXT NOT NULL,
  task_id      TEXT NOT NULL,
  project_key  TEXT NOT NULL,
  command      TEXT NOT NULL,
  cwd          TEXT NOT NULL,
  status       TEXT NOT NULL,
  exit_code    INTEGER,
  pid          INTEGER,
  pgid         INTEGER,
  started_at   INTEGER NOT NULL,
  completed_at INTEGER,
  stdout_path  TEXT,
  stderr_path  TEXT,
  compressed   INTEGER NOT NULL DEFAULT 1,
  timeout_ms   INTEGER,
  completion_delivered INTEGER NOT NULL DEFAULT 0,
  output_bytes INTEGER,
  metadata     TEXT,
  PRIMARY KEY (harness, session_id, task_id)
);
CREATE INDEX IF NOT EXISTS idx_bash_tasks_project_key ON bash_tasks(project_key);
CREATE INDEX IF NOT EXISTS idx_bash_tasks_status      ON bash_tasks(status);
CREATE INDEX IF NOT EXISTS idx_bash_tasks_session_status ON bash_tasks(harness, session_id, status);

CREATE TABLE IF NOT EXISTS compression_events (
  id                INTEGER PRIMARY KEY AUTOINCREMENT,
  harness           TEXT NOT NULL,
  session_id        TEXT,
  project_key       TEXT NOT NULL,
  tool              TEXT NOT NULL,
  task_id           TEXT,
  command           TEXT,
  compressor        TEXT NOT NULL,
  original_bytes    INTEGER NOT NULL,
  compressed_bytes  INTEGER NOT NULL,
  original_tokens   INTEGER NOT NULL,
  compressed_tokens INTEGER NOT NULL,
  created_at        INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_compression_session         ON compression_events(harness, session_id);
CREATE INDEX IF NOT EXISTS idx_compression_session_created ON compression_events(harness, session_id, created_at);
CREATE INDEX IF NOT EXISTS idx_compression_project_key     ON compression_events(project_key);

CREATE TABLE IF NOT EXISTS backups (
  id            INTEGER PRIMARY KEY AUTOINCREMENT,
  backup_id     TEXT,
  harness       TEXT NOT NULL,
  session_id    TEXT NOT NULL,
  project_key   TEXT NOT NULL,
  op_id         TEXT,
  order_blob    BLOB NOT NULL,
  file_path     TEXT NOT NULL,
  path_hash     TEXT NOT NULL,
  backup_path   TEXT,
  kind          TEXT NOT NULL,
  description   TEXT,
  created_at    INTEGER NOT NULL,
  is_tombstone  INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_backups_session_path  ON backups(harness, session_id, path_hash);
CREATE INDEX IF NOT EXISTS idx_backups_session_op    ON backups(harness, session_id, op_id) WHERE op_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_backups_session_order ON backups(harness, session_id, order_blob DESC);
CREATE INDEX IF NOT EXISTS idx_backups_session_path_order ON backups(harness, session_id, path_hash, order_blob DESC);

CREATE TABLE IF NOT EXISTS harness_state (
  harness    TEXT NOT NULL,
  key        TEXT NOT NULL,
  value      TEXT NOT NULL,
  updated_at INTEGER NOT NULL,
  PRIMARY KEY (harness, key)
);

CREATE TABLE IF NOT EXISTS host_state (
  key        TEXT NOT NULL PRIMARY KEY,
  value      TEXT NOT NULL,
  updated_at INTEGER NOT NULL
);
"#;

const MIGRATION_V2: &str = r#"
DELETE FROM compression_events
WHERE id NOT IN (
  SELECT MIN(id)
  FROM compression_events
  GROUP BY
    harness,
    COALESCE(session_id, char(0)),
    project_key,
    tool,
    COALESCE(task_id, char(0))
);

CREATE UNIQUE INDEX IF NOT EXISTS idx_compression_event_identity
ON compression_events (
  harness,
  COALESCE(session_id, char(0)),
  project_key,
  tool,
  COALESCE(task_id, char(0))
);
"#;

const MIGRATION_V3: &str = r#"
CREATE INDEX IF NOT EXISTS idx_bash_tasks_project_lookup
ON bash_tasks (harness, project_key, task_id, started_at DESC);
"#;

// V4 adds the restore_meta column to backups (Unix mode / created_dirs /
// link_target for DB-fallback restores when the meta.json sidecar is gone).
const MIGRATION_V4: &str = r#"
ALTER TABLE backups ADD COLUMN restore_meta TEXT;
"#;

// V5 persists async bash_notify / bash_watch pattern registrations so a
// bridge/daemon restart can re-arm watches and deliver gap matches.
const MIGRATION_V5: &str = r#"
CREATE TABLE IF NOT EXISTS bash_pattern_watches (
  harness        TEXT NOT NULL,
  session_id     TEXT NOT NULL,
  task_id        TEXT NOT NULL,
  watch_id       TEXT NOT NULL,
  pattern_kind   TEXT NOT NULL,
  pattern        TEXT NOT NULL,
  once           INTEGER NOT NULL DEFAULT 1,
  created_at     INTEGER NOT NULL,
  stdout_offset  INTEGER NOT NULL DEFAULT 0,
  stderr_offset  INTEGER NOT NULL DEFAULT 0,
  pty_offset     INTEGER NOT NULL DEFAULT 0,
  scanning       INTEGER NOT NULL DEFAULT 1,
  pending_match  INTEGER NOT NULL DEFAULT 0,
  match_text     TEXT,
  match_offset   INTEGER,
  match_context  TEXT,
  PRIMARY KEY (harness, session_id, task_id, watch_id)
);
CREATE INDEX IF NOT EXISTS idx_bash_pattern_watches_session
  ON bash_pattern_watches (harness, session_id);
CREATE INDEX IF NOT EXISTS idx_bash_pattern_watches_task
  ON bash_pattern_watches (harness, session_id, task_id);
"#;

// Removal-time health reads the existing task and backup tables. These indexes
// keep its seven-day aggregation and non-terminal task lookup off full history.
const MIGRATION_V6: &str = r#"
CREATE INDEX IF NOT EXISTS idx_bash_tasks_started_activity
  ON bash_tasks (started_at, project_key, harness, session_id);
CREATE INDEX IF NOT EXISTS idx_bash_tasks_non_terminal_pid
  ON bash_tasks (pid)
  WHERE status NOT IN ('completed', 'failed', 'killed', 'timed_out');
CREATE INDEX IF NOT EXISTS idx_backups_created_activity
  ON backups (created_at, project_key, harness, session_id);
"#;

// Standing roots are deliberately machine-scoped. Do not add harness, session,
// or daemon columns: daemon and daemonless CLI share one durable path pin.
const MIGRATION_V7: &str = r#"
CREATE TABLE IF NOT EXISTS standing_roots (
  literal_path           TEXT NOT NULL PRIMARY KEY,
  resolved_target        TEXT NOT NULL,
  resolved_git_toplevel  TEXT,
  scoped_relative_path   TEXT
);

CREATE TABLE IF NOT EXISTS standing_root_freshness (
  literal_path          TEXT NOT NULL,
  index_kind            TEXT NOT NULL CHECK (index_kind IN ('search', 'semantic', 'callgraph')),
  needs_strict_verify   INTEGER NOT NULL CHECK (needs_strict_verify IN (0, 1)),
  strict_verified_at    INTEGER,
  PRIMARY KEY (literal_path, index_kind),
  FOREIGN KEY (literal_path) REFERENCES standing_roots(literal_path) ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS idx_standing_root_freshness_needs_verify
  ON standing_root_freshness (needs_strict_verify, literal_path);
"#;

// Fate-unknown tasks are terminal but deliberately distinct from command failure:
// the daemon cannot reconstruct an exit result after finding the recorded process dead.
const MIGRATION_V8: &str = r#"
DROP INDEX IF EXISTS idx_bash_tasks_non_terminal_pid;
CREATE INDEX idx_bash_tasks_non_terminal_pid
  ON bash_tasks (pid)
  WHERE status NOT IN ('completed', 'failed', 'killed', 'timed_out', 'fate_unknown');
"#;

// Watches cannot outlive their task. Rebuilding also drops legacy orphan rows,
// which cannot satisfy the new composite foreign key. This rebuild is safely
// re-runnable: its rename frees the table name, and its index drops free the
// index names before each unguarded CREATE.
const MIGRATION_V9: &str = r#"
DROP INDEX IF EXISTS idx_bash_pattern_watches_session;
DROP INDEX IF EXISTS idx_bash_pattern_watches_task;
ALTER TABLE bash_pattern_watches RENAME TO bash_pattern_watches_without_task_fk;
CREATE TABLE bash_pattern_watches (
  harness        TEXT NOT NULL,
  session_id     TEXT NOT NULL,
  task_id        TEXT NOT NULL,
  watch_id       TEXT NOT NULL,
  pattern_kind   TEXT NOT NULL,
  pattern        TEXT NOT NULL,
  once           INTEGER NOT NULL DEFAULT 1,
  created_at     INTEGER NOT NULL,
  stdout_offset  INTEGER NOT NULL DEFAULT 0,
  stderr_offset  INTEGER NOT NULL DEFAULT 0,
  pty_offset     INTEGER NOT NULL DEFAULT 0,
  scanning       INTEGER NOT NULL DEFAULT 1,
  pending_match  INTEGER NOT NULL DEFAULT 0,
  match_text     TEXT,
  match_offset   INTEGER,
  match_context  TEXT,
  PRIMARY KEY (harness, session_id, task_id, watch_id),
  FOREIGN KEY (harness, session_id, task_id)
    REFERENCES bash_tasks (harness, session_id, task_id) ON DELETE CASCADE
);
INSERT INTO bash_pattern_watches (
  harness, session_id, task_id, watch_id, pattern_kind, pattern, once,
  created_at, stdout_offset, stderr_offset, pty_offset, scanning,
  pending_match, match_text, match_offset, match_context
)
SELECT
  watch.harness, watch.session_id, watch.task_id, watch.watch_id,
  watch.pattern_kind, watch.pattern, watch.once, watch.created_at,
  watch.stdout_offset, watch.stderr_offset, watch.pty_offset, watch.scanning,
  watch.pending_match, watch.match_text, watch.match_offset, watch.match_context
FROM bash_pattern_watches_without_task_fk AS watch
WHERE EXISTS (
  SELECT 1
  FROM bash_tasks AS task
  WHERE task.harness = watch.harness
    AND task.session_id = watch.session_id
    AND task.task_id = watch.task_id
);
DROP TABLE bash_pattern_watches_without_task_fk;
CREATE INDEX idx_bash_pattern_watches_session
  ON bash_pattern_watches (harness, session_id);
CREATE INDEX idx_bash_pattern_watches_task
  ON bash_pattern_watches (harness, session_id, task_id);
"#;

#[derive(Debug)]
pub enum OpenError {
    Io(std::io::Error),
    Sqlite(rusqlite::Error),
    InitializationFailed {
        step: &'static str,
        error: rusqlite::Error,
    },
    DowngradeRefused {
        db_version: u32,
        supported: u32,
    },
    MigrationFailed {
        from: u32,
        to: u32,
        error: rusqlite::Error,
    },
    /// The file is damaged. This process doesn't open it again.
    Damaged(std::sync::Arc<damage::Damage>),
}

impl fmt::Display for OpenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            OpenError::Io(error) => write!(f, "database I/O error: {error}"),
            OpenError::Sqlite(error) => write!(f, "sqlite error: {error}"),
            OpenError::InitializationFailed { step, error } => write!(f, "sqlite {step}: {error}"),
            OpenError::DowngradeRefused {
                db_version,
                supported,
            } => write!(
                f,
                "database schema version {db_version} is newer than supported version {supported}"
            ),
            OpenError::MigrationFailed { from, to, error } => {
                write!(f, "database migration {from}->{to} failed: {error}")
            }
            OpenError::Damaged(damage) => write!(f, "database is damaged: {}", damage.error),
        }
    }
}

impl OpenError {
    fn sqlite(&self) -> Option<&rusqlite::Error> {
        match self {
            Self::Sqlite(error)
            | Self::InitializationFailed { error, .. }
            | Self::MigrationFailed { error, .. } => Some(error),
            _ => None,
        }
    }

    pub fn is_busy(&self) -> bool {
        self.sqlite().is_some_and(is_busy_error)
    }

    pub fn is_damage(&self) -> bool {
        matches!(self, Self::Damaged(_)) || self.sqlite().is_some_and(damage::is_damage)
    }

    /// Remember a damaged file at `path`; every other error stays as it is.
    pub fn recorded_at(self, path: &Path) -> Self {
        match self.sqlite() {
            Some(error) if damage::is_damage(error) => {
                Self::Damaged(damage::record(path, &error.to_string()))
            }
            _ => self,
        }
    }

    /// The error of a step that ran on `conn` right after it was opened at
    /// `path`. If the file is damaged, closing `conn` must not write to it.
    pub fn after_open(conn: &TrackedConnection, path: &Path, error: rusqlite::Error) -> Self {
        if damage::is_damage(&error) {
            conn.stop_writes();
        }
        Self::Sqlite(error).recorded_at(path)
    }

    /// The error of a start-up step that ran on `pool` before it was published.
    /// The step's own guard may have noted the damage as one part of an open
    /// database, but this database never becomes usable.
    pub fn before_publishing(pool: &DbMutex, path: &Path, error: rusqlite::Error) -> Self {
        if !damage::is_damage(&error) {
            return Self::Sqlite(error);
        }
        if let Ok(conn) = pool.lock() {
            conn.stop_writes();
        }
        Self::Damaged(damage::record_unpublished(path, &error.to_string()))
    }
}

impl std::error::Error for OpenError {}

impl From<std::io::Error> for OpenError {
    fn from(error: std::io::Error) -> Self {
        OpenError::Io(error)
    }
}

impl From<(&'static str, rusqlite::Error)> for OpenError {
    fn from((step, error): (&'static str, rusqlite::Error)) -> Self {
        Self::InitializationFailed { step, error }
    }
}

impl From<rusqlite::Error> for OpenError {
    fn from(error: rusqlite::Error) -> Self {
        OpenError::Sqlite(error)
    }
}

/// Open or create the AFT SQLite database at the given path.
///
/// Applies per-connection PRAGMAs, runs schema migrations from the DB's
/// current schema version up to [`CURRENT_SCHEMA_VERSION`], and returns the
/// configured connection.
pub fn open(path: &Path) -> Result<TrackedConnection, OpenError> {
    open_with_mode(path, OpenMode::Deferred)
}

pub const TOOL_RETRY_BUSY_WAIT: Duration = Duration::from_millis(250);

/// How long a statement on an open AFT connection waits for another process's
/// lock before SQLite reports `database is locked`.
pub const STEADY_BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// True for SQLite's lock-contention results (`SQLITE_BUSY`, `SQLITE_LOCKED`).
pub fn is_busy_error(error: &rusqlite::Error) -> bool {
    matches!(
        error.sqlite_error_code(),
        Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)
    )
}

/// Why a [`maintenance_write`] did not run its work to completion.
#[derive(Debug)]
pub(crate) enum MaintenanceWriteError {
    /// Another thread in this process held the connection mutex at the first
    /// attempt. Losing the mutex is routine for maintenance, which runs later.
    MutexHeld,
    /// Another process kept the SQLite write lock for the whole wait budget.
    Busy(rusqlite::Error),
    /// The connection mutex was poisoned by a panic in another thread.
    Poisoned,
    /// The work failed for a reason other than lock contention.
    Failed(rusqlite::Error),
}

/// Run maintenance writes on the shared connection without ever holding the
/// process-wide connection mutex while SQLite waits for another process's
/// write lock.
///
/// Each attempt takes the mutex with `try_lock` and runs `work` with SQLite's
/// busy handler switched off, so a foreign write lock fails the attempt at
/// once instead of sleeping inside it. Between attempts the mutex is released
/// and this thread sleeps, so requests reading the database run meanwhile.
/// Attempts repeat until `budget` has passed on the wall clock.
///
/// A busy timeout alone cannot give that bound. SQLite's default busy handler
/// counts its nominal sleeps (1, 2, 5, 10 ... ms) instead of reading the clock,
/// so when each sleep overshoots, as on a loaded or throttled machine, a
/// 250 ms timeout can hold the mutex for one to several seconds.
///
/// `work` must be safe to repeat: a busy attempt has rolled back its
/// transaction, and the steady busy wait is restored before every release.
pub(crate) fn maintenance_write<T>(
    db: &DbMutex,
    budget: Duration,
    mut work: impl FnMut(&mut TrackedConnection) -> rusqlite::Result<T>,
) -> Result<T, MaintenanceWriteError> {
    const FIRST_RETRY_SLEEP: Duration = Duration::from_millis(2);
    const LONGEST_RETRY_SLEEP: Duration = Duration::from_millis(25);

    let deadline = std::time::Instant::now() + budget;
    let mut sleep = FIRST_RETRY_SLEEP;
    let mut last_busy = None;
    loop {
        match db.try_lock() {
            Ok(mut conn) => {
                #[cfg(any(debug_assertions, feature = "test-timing-hooks"))]
                let attempt_started = std::time::Instant::now();
                let result = with_busy_wait(&mut *conn, Duration::ZERO, &mut work);
                #[cfg(any(debug_assertions, feature = "test-timing-hooks"))]
                let connection_id = &*conn as *const TrackedConnection as usize;
                drop(conn);
                match result {
                    Ok(value) => return Ok(value),
                    Err(error) if is_busy_error(&error) => {
                        if last_busy.is_none() {
                            // A test can hold this retry phase open to prove reads
                            // finish before maintenance resumes, not just eventually.
                            #[cfg(any(debug_assertions, feature = "test-timing-hooks"))]
                            contention_probe::maintenance_retry_checkpoint(
                                db,
                                connection_id,
                                attempt_started.elapsed(),
                            );
                        }
                        last_busy = Some(error);
                    }
                    Err(error) => return Err(MaintenanceWriteError::Failed(error)),
                }
            }
            // Only the first attempt treats a held mutex as a reason to stop.
            // Once SQLite has reported the database busy, a request that took
            // the mutex in the pause is expected and the next attempt follows.
            Err(std::sync::TryLockError::WouldBlock) if last_busy.is_none() => {
                return Err(MaintenanceWriteError::MutexHeld)
            }
            Err(std::sync::TryLockError::WouldBlock) => {}
            Err(std::sync::TryLockError::Poisoned(_)) => {
                return Err(MaintenanceWriteError::Poisoned)
            }
        }
        let now = std::time::Instant::now();
        if now >= deadline {
            return Err(MaintenanceWriteError::Busy(
                last_busy.expect("a retried attempt found the database busy"),
            ));
        }
        std::thread::sleep(sleep.min(deadline - now));
        sleep = (sleep * 2).min(LONGEST_RETRY_SLEEP);
    }
}

/// How long maintenance leaves the connection free between two short writes of
/// one job, so that a waiting request gets it first.
pub(crate) const MAINTENANCE_STEP_PAUSE: Duration = Duration::from_millis(1);

/// [`maintenance_write`] for a job that has more steps to run. It also waits,
/// for up to `budget`, while another thread holds the connection mutex, since
/// a job that gave up each time a request used the connection might never
/// finish.
pub(crate) fn patient_maintenance_write<T>(
    db: &DbMutex,
    budget: Duration,
    mut work: impl FnMut(&mut TrackedConnection) -> rusqlite::Result<T>,
) -> Result<T, MaintenanceWriteError> {
    let deadline = std::time::Instant::now() + budget;
    loop {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        match maintenance_write(db, left, &mut work) {
            Err(MaintenanceWriteError::MutexHeld) if !left.is_zero() => {
                std::thread::sleep(Duration::from_millis(2).min(left));
            }
            outcome => return outcome,
        }
    }
}

/// Run `work` on a connection with a different busy wait, restoring the steady
/// wait afterwards whether or not `work` succeeded.
fn with_busy_wait<C, T>(
    conn: &mut C,
    wait: Duration,
    work: impl FnOnce(&mut C) -> rusqlite::Result<T>,
) -> rusqlite::Result<T>
where
    C: std::ops::DerefMut<Target = Connection>,
{
    conn.busy_timeout(wait)?;
    let result = work(conn);
    let restored = conn.busy_timeout(STEADY_BUSY_TIMEOUT);
    let value = result?;
    restored?;
    Ok(value)
}

/// How long a maintenance write keeps retrying while another process holds
/// the write lock on `aft.db`, before it defers to its next run.
///
/// `AFT_TEST_MAINTENANCE_BUSY_BUDGET_MS` replaces `default` so integration
/// tests can make the budget much longer than any request's latency budget: a
/// maintenance path that waits while holding the connection mutex then delays
/// reads by that whole budget, which no scheduling noise can explain away.
pub(crate) fn maintenance_busy_budget(default: Duration) -> Duration {
    static OVERRIDE: std::sync::OnceLock<Option<Duration>> = std::sync::OnceLock::new();
    OVERRIDE
        .get_or_init(|| {
            std::env::var("AFT_TEST_MAINTENANCE_BUSY_BUDGET_MS")
                .ok()
                .and_then(|value| value.parse::<u64>().ok())
                .map(Duration::from_millis)
        })
        .unwrap_or(default)
}

/// Minimum spacing between runs of the once-a-minute storage maintenance
/// (write-ledger fold, bash task retention, stale storage cleanup).
///
/// `AFT_TEST_MAINTENANCE_INTERVAL_MS` shortens it so integration tests can
/// observe several runs; production always uses one minute.
pub fn maintenance_interval() -> Duration {
    static INTERVAL: std::sync::OnceLock<Duration> = std::sync::OnceLock::new();
    *INTERVAL.get_or_init(|| {
        std::env::var("AFT_TEST_MAINTENANCE_INTERVAL_MS")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .filter(|millis| *millis > 0)
            .map_or(Duration::from_secs(60), Duration::from_millis)
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum OpenMode {
    Deferred,
    SingleAttempt,
}

#[cfg(feature = "test-support")]
static BINARY_UNIT_TEST_FENCE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// The binary unit-test harness links this crate without `cfg(test)`.
#[cfg(feature = "test-support")]
#[doc(hidden)]
pub fn enable_binary_unit_test_fence() {
    BINARY_UNIT_TEST_FENCE.store(true, std::sync::atomic::Ordering::Relaxed);
}

#[cfg(feature = "test-support")]
#[doc(hidden)]
pub fn binary_unit_test_fence_enabled() -> bool {
    BINARY_UNIT_TEST_FENCE.load(std::sync::atomic::Ordering::Relaxed)
}

pub fn open_with_mode(path: &Path, mode: OpenMode) -> Result<TrackedConnection, OpenError> {
    if let Some(damage) = damage::unusable(path) {
        return Err(OpenError::Damaged(damage));
    }
    open_unrecorded(path, mode).map_err(|error| error.recorded_at(path))
}

fn open_unrecorded(path: &Path, mode: OpenMode) -> Result<TrackedConnection, OpenError> {
    #[cfg(test)]
    crate::test_storage::assert_database(path);
    #[cfg(all(not(test), feature = "test-support"))]
    if binary_unit_test_fence_enabled() {
        crate::test_storage::assert_database(path);
    }
    // Decide before mkdir, journal PRAGMAs, or a writable SQLite open. A dev
    // reader can inspect a matching schema, but cannot create even one record.
    if crate::production_storage::protected(path) {
        if peek_schema_version(path) == Some(CURRENT_SCHEMA_VERSION) {
            return open_readonly(path);
        }
        crate::production_storage::refuse_write(path)?;
    }
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            crate::private_storage::open_root(parent)?;
        }
    }
    // Refuse a newer schema before the PRAGMAs below, which would otherwise
    // switch journal modes and create tables on a database this build cannot
    // read. `run_migrations` repeats the check for databases this peek cannot
    // open read-only. A damaged file ends here too: only a writable connection
    // could change it.
    match try_peek_schema_version(path) {
        Ok(Some(db_version)) if db_version > CURRENT_SCHEMA_VERSION => {
            return Err(OpenError::DowngradeRefused {
                db_version,
                supported: CURRENT_SCHEMA_VERSION,
            });
        }
        Err(error) if error.is_damage() => return Err(error),
        _ => {}
    }

    if mode == OpenMode::SingleAttempt {
        // Request-path retries must not repeat the deferred ten-second wait.
        #[cfg(feature = "test-hooks")]
        contention_probe::wait_for_single_attempt_release();
        let mut conn = TrackedConnection::open(path, SqliteStore::AftDb)?;
        prepare_opened(&mut conn, TOOL_RETRY_BUSY_WAIT)?;
        return Ok(conn);
    }

    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let mut backoff = Duration::from_millis(10);
    let mut conn = loop {
        match TrackedConnection::open(path, SqliteStore::AftDb).map_err(OpenError::from) {
            Ok(conn) => break conn,
            Err(error) if error.is_busy() && std::time::Instant::now() < deadline => {
                std::thread::sleep(
                    backoff.min(deadline.saturating_duration_since(std::time::Instant::now())),
                );
                backoff = (backoff * 2).min(Duration::from_millis(200));
            }
            Err(error) => return Err(error),
        }
    };
    loop {
        // WAL journal transitions can return BUSY without calling SQLite's busy
        // handler. Retry initialization on the owning connection, not a second
        // descriptor; failed migration transactions have rolled back by here.
        let wait = deadline
            .saturating_duration_since(std::time::Instant::now())
            .min(Duration::from_millis(100));
        match prepare_opened(&mut conn, wait) {
            Ok(()) => return Ok(conn),
            Err(error) if error.is_busy() && std::time::Instant::now() < deadline => {
                std::thread::sleep(
                    backoff.min(deadline.saturating_duration_since(std::time::Instant::now())),
                );
                backoff = (backoff * 2).min(Duration::from_millis(200));
            }
            Err(error) => return Err(error),
        }
    }
}

/// Bring a connection that was just opened to the state AFT works with.
fn prepare_opened(conn: &mut TrackedConnection, busy_wait: Duration) -> Result<(), OpenError> {
    let prepared = (|| {
        apply_pragmas_with_timeout(conn, busy_wait)?;
        run_migrations(conn)?;
        ensure_additive_indexes(conn)?;
        call_ledger::ensure_first_reply_held(conn)?;
        display_records::install(conn)?;
        gh_speech::install(conn)?;
        sandbox_escape_records::install(conn)?;
        program_grants::install(conn)?;
        door_grants::install(conn)?;
        crate::local_secret::install(conn)?;
        codemode_owners::install(conn)?;
        access_scope_ends::install(conn)?;
        personal_task_claims::install(conn)?;
        clear_stored_compression_commands(conn)?;
        access_grants::migrate_prefrontal_owner(conn)?;
        conn.busy_timeout(Duration::from_secs(5))?;
        Ok(())
    })();
    if prepared.as_ref().is_err_and(OpenError::is_damage) {
        // Closing a writable connection copies the write-ahead log into the file.
        conn.stop_writes();
    }
    prepared
}

/// Open an existing AFT database without creating, migrating, or mutating it.
///
/// Doctor uses this path for removal-time reporting, so checking state cannot
/// itself create an AFT database or race a running bridge's write transaction.
pub fn open_readonly(path: &Path) -> Result<TrackedConnection, OpenError> {
    if let Some(damage) = damage::unusable(path) {
        return Err(OpenError::Damaged(damage));
    }
    let conn = TrackedConnection::open_path_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY,
        SqliteStore::AftDb,
    )
    .map_err(|error| OpenError::from(error).recorded_at(path))?;
    conn.busy_timeout(Duration::from_secs(5))?;
    Ok(conn)
}

/// Schema version of an existing AFT database, read through a read-only
/// connection so nothing about the file changes. `None` when the file is
/// absent, cannot be opened read-only, has no schema table yet, or is locked
/// right now: the peek never waits, because the full open that follows has
/// its own bounded busy handling and repeats the version check.
pub fn peek_schema_version(path: &Path) -> Option<u32> {
    try_peek_schema_version(path).ok().flatten()
}

fn try_peek_schema_version(path: &Path) -> Result<Option<u32>, OpenError> {
    if !path.is_file() {
        return Ok(None);
    }
    #[cfg(any(test, feature = "test-support"))]
    SCHEMA_PEEKS.with(|count| count.set(count.get() + 1));
    let conn = open_readonly(path)?;
    conn.busy_timeout(Duration::ZERO)?;
    let has_table: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'schema_version')",
        [],
        |row| row.get(0),
    )?;
    if !has_table {
        return Ok(None);
    }
    Ok(Some(current_schema_version(&conn)?))
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static SCHEMA_PEEKS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(any(test, feature = "test-support"))]
pub fn schema_peek_count_for_test() -> u64 {
    SCHEMA_PEEKS.with(std::cell::Cell::get)
}

/// Apply the per-connection PRAGMAs required for every AFT SQLite connection.
pub fn apply_pragmas(conn: &Connection) -> Result<(), rusqlite::Error> {
    apply_pragmas_with_timeout(conn, Duration::from_secs(5)).map_err(|(_, error)| error)
}

fn apply_pragmas_with_timeout(
    conn: &Connection,
    timeout: Duration,
) -> Result<(), (&'static str, rusqlite::Error)> {
    conn.pragma_update(None, "foreign_keys", "ON")
        .map_err(|e| ("PRAGMA foreign_keys", e))?;
    // WAL transitions may bypass this handler; open also retries explicitly.
    conn.busy_timeout(timeout)
        .map_err(|e| ("busy_timeout", e))?;
    conn.pragma_update(None, "journal_mode", "WAL")
        .map_err(|e| ("PRAGMA journal_mode=WAL", e))?;
    conn.pragma_update(None, "synchronous", "NORMAL")
        .map_err(|e| ("PRAGMA synchronous", e))?;
    Ok(())
}

/// Run forward-only migrations up to [`CURRENT_SCHEMA_VERSION`].
///
/// Returns the post-migration schema version. Refuses to open databases created
/// by newer AFT versions.
pub fn run_migrations(conn: &mut Connection) -> Result<u32, OpenError> {
    run_migrations_supported(conn, CURRENT_SCHEMA_VERSION)
}

fn run_migrations_supported(conn: &mut Connection, supported: u32) -> Result<u32, OpenError> {
    // Also fence callers that supply their own connection. Read the version
    // on that connection, never a second descriptor while it is live.
    if let Some(path) = conn.path().filter(|path| !path.is_empty()) {
        if crate::production_storage::protected(Path::new(path)) {
            if current_schema_version(conn).ok() == Some(supported) {
                return Ok(supported);
            }
            crate::production_storage::refuse_write(Path::new(path))?;
        }
    }
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_version (version INTEGER NOT NULL PRIMARY KEY);",
    )?;

    let db_version = current_schema_version(conn)?;
    if db_version == supported {
        return Ok(db_version);
    }
    if db_version > supported {
        return Err(OpenError::DowngradeRefused {
            db_version,
            supported,
        });
    }

    // The bare read above keeps current-schema opens read-only. A lagging opener
    // may still have observed a stale version, so every planned step re-reads it
    // after acquiring SQLite's write lock and skips work another opener committed.
    for &version in MIGRATION_VERSIONS
        .iter()
        .filter(|&&v| v > db_version && v <= supported)
    {
        apply_migration(conn, version)?;
    }

    Ok(supported)
}

#[rustfmt::skip]
test_support_visibility! {
fn ensure_additive_indexes(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(ADDITIVE_INDEXES)?;
    compression_events::totals_index::install_if_small(conn)?;
    // The watch ACK table first exists at v24, but older databases can
    // receive the bash-task indexes without changing their schema version.
    if conn
        .prepare("SELECT 1 FROM main.sqlite_master WHERE type = 'table' AND name = 'bash_watch_delivery_acks'")?
        .exists([])?
    {
        conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_bash_watch_delivery_acks_acknowledged ON bash_watch_delivery_acks(acknowledged_at)",
        )?;
    }
    // The owner-rename probe on every writable open looks up scope rows by
    // their legacy parent key; see `LEGACY_PARENT_INDEX`.
    let legacy_parent = ("access_scopes", access_grants::LEGACY_PARENT_INDEX);
    for (table, index) in SCOPE_END_INDEXES.into_iter().chain([legacy_parent]) {
        if conn
            .prepare("SELECT 1 FROM main.sqlite_master WHERE type = 'table' AND name = ?1")?
            .exists([table])?
        {
            conn.execute_batch(index)?;
        }
    }
    Ok(())
}
}

// Launch parameters, policies and edit modes are keyed first by project and
// session, so add indexes for lookups by scope owner. The partial index lets the
// sweep page through registered scopes without reading ended history. Older
// schema versions may lack these tables, so install each index conditionally.
const SCOPE_END_INDEXES: [(&str, &str); 4] = [
    (
        "access_launch_params",
        "CREATE INDEX IF NOT EXISTS idx_access_launch_params_scope ON access_launch_params(owner, scope_ref, epoch)",
    ),
    (
        "remote_exec_policies",
        "CREATE INDEX IF NOT EXISTS idx_remote_exec_policies_scope ON remote_exec_policies(owner, scope_ref, epoch)",
    ),
    (
        "catalog_edit_modes",
        "CREATE INDEX IF NOT EXISTS idx_catalog_edit_modes_scope ON catalog_edit_modes(owner, scope_ref, epoch)",
    ),
    (
        "access_scopes",
        "CREATE INDEX IF NOT EXISTS idx_access_scopes_live ON access_scopes(owner, scope_ref, epoch, ended) WHERE ended=0",
    ),
];

/// `host_state` key recording that shell command text written to
/// `compression_events.command` by earlier builds has been cleared.
const COMPRESSION_COMMANDS_CLEARED_KEY: &str = "aft.compression_event_commands_cleared";

/// Clear command text that earlier builds stored with each compression event.
/// Nothing reads that column, and a command can carry an inline credential.
/// This is a data change, not a format change: the column stays (older builds
/// still insert into it), so the schema version and reader floor are unchanged.
/// Runs once per database on a writable open; the marker in `host_state` makes
/// later opens a single indexed read.
fn clear_stored_compression_commands(conn: &mut Connection) -> rusqlite::Result<()> {
    let marker_exists = |conn: &Connection| {
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM host_state WHERE key = ?1)",
            [COMPRESSION_COMMANDS_CLEARED_KEY],
            |row| row.get::<_, bool>(0),
        )
    };
    if marker_exists(conn)? {
        return Ok(());
    }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    // Another opener may have finished the cleanup while this one waited.
    if !marker_exists(&tx)? {
        tx.execute(
            "UPDATE compression_events SET command = NULL WHERE command IS NOT NULL",
            [],
        )?;
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_millis() as i64);
        state::set_host_state(&tx, COMPRESSION_COMMANDS_CLEARED_KEY, "1", now_ms)?;
    }
    tx.commit()
}

fn current_schema_version(conn: &Connection) -> Result<u32, rusqlite::Error> {
    conn.query_row(
        "SELECT COALESCE(MAX(version), 0) FROM schema_version",
        [],
        |row| row.get::<_, u32>(0),
    )
}

/// Re-check a resident database without waiting for another process's lock or
/// opening a second descriptor. Restore its normal busy wait before release.
pub fn schema_version_without_wait(conn: &mut TrackedConnection) -> rusqlite::Result<u32> {
    with_busy_wait(conn, Duration::ZERO, |conn| current_schema_version(conn))
}

fn apply_migration(conn: &mut Connection, version: u32) -> Result<(), OpenError> {
    let planned_from = version - 1;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|error| OpenError::MigrationFailed {
            from: planned_from,
            to: version,
            error,
        })?;
    let db_version = current_schema_version(&tx).map_err(|error| OpenError::MigrationFailed {
        from: planned_from,
        to: version,
        error,
    })?;
    if db_version > CURRENT_SCHEMA_VERSION {
        return Err(OpenError::DowngradeRefused {
            db_version,
            supported: CURRENT_SCHEMA_VERSION,
        });
    }
    if db_version >= version {
        return tx.commit().map_err(|error| OpenError::MigrationFailed {
            from: planned_from,
            to: version,
            error,
        });
    }

    let from = db_version;
    let already_applied =
        migration_already_applied(&tx, version).map_err(|error| OpenError::MigrationFailed {
            from,
            to: version,
            error,
        })?;
    let result = if already_applied {
        Ok(())
    } else {
        apply_migration_statements(&tx, version)
    }
    .and_then(|()| {
        tx.execute("DELETE FROM schema_version", [])?;
        tx.execute(
            "INSERT OR REPLACE INTO schema_version (version) VALUES (?1)",
            [version],
        )?;
        tx.commit()
    });

    result.map_err(|error| OpenError::MigrationFailed {
        from,
        to: version,
        error,
    })?;
    if already_applied && from == 9 && version == 10 {
        tracing::warn!(
            old_version = 9,
            detected_version = 10,
            "aft.db had newer schema objects than its version record; corrected the record"
        );
    }
    Ok(())
}

fn migration_already_applied(conn: &Connection, version: u32) -> rusqlite::Result<bool> {
    match version {
        10 => conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE (type = 'table' AND name IN (
                   'compression_event_rollups',
                   'compression_retention_cursor'
                 )) OR (type = 'index' AND name = 'idx_compression_created')",
                [],
                |row| row.get::<_, u32>(0),
            )
            .map(|object_count| object_count == 3),
        11 => conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE (type = 'table' AND name IN (
                   'write_ledger_minutes',
                   'write_ledger_process_minutes',
                   'write_ledger_meta'
                 )) OR (type = 'index' AND name = 'idx_write_ledger_minutes_window')",
                [],
                |row| row.get::<_, u32>(0),
            )
            .map(|object_count| object_count == 4),
        12 => conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE (type = 'table' AND name = 'write_ledger_unmeasurable_minutes')
                    OR (type = 'index' AND name = 'idx_write_ledger_unmeasurable_window')",
                [],
                |row| row.get::<_, u32>(0),
            )
            .map(|object_count| object_count == 2),
        13 => conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE type = 'index' AND name = 'idx_bash_tasks_terminal_retention'",
                [],
                |row| row.get::<_, u32>(0),
            )
            .map(|object_count| object_count == 1),
        14 => conn.query_row("SELECT count(*) FROM sqlite_master WHERE name IN ('remote_exec_policies','idx_remote_exec_policies_used')", [], |r| r.get::<_,u32>(0)).map(|n| n == 2),
        24 => conn.query_row("SELECT count(*) FROM sqlite_master WHERE type='table' AND name IN ('bash_watch_delivery_acks','bash_watch_delivery_gaps')", [], |row| row.get::<_, u32>(0)).map(|count| count == 2),
        25 => conn.query_row("SELECT count(*) FROM sqlite_master WHERE name IN ('call_ledger_updates','idx_call_ledger_updates_cursor')", [], |row| row.get::<_, u32>(0)).map(|count| count == 2),
        26 => conn.query_row("SELECT count(*) FROM sqlite_master WHERE type='table' AND name='catalog_edit_modes'", [], |row| row.get::<_, u32>(0)).map(|count| count == 1),
        _ => Ok(false),
    }
}

#[rustfmt::skip]
test_support_visibility! {
fn apply_migration_statements(conn: &Connection, version: u32) -> rusqlite::Result<()> {
    match version {
        1 => conn.execute_batch(MIGRATION_V1),
        2 => conn.execute_batch(MIGRATION_V2),
        3 => conn.execute_batch(MIGRATION_V3),
        4 => apply_migration_v4(conn),
        5 => conn.execute_batch(MIGRATION_V5),
        6 => conn.execute_batch(MIGRATION_V6),
        7 => conn.execute_batch(MIGRATION_V7),
        8 => conn.execute_batch(MIGRATION_V8),
        9 => conn.execute_batch(MIGRATION_V9),
        10 => conn.execute_batch(MIGRATION_V10),
        11 => conn.execute_batch(MIGRATION_V11),
        12 => conn.execute_batch(MIGRATION_V12),
        13 => conn.execute_batch(MIGRATION_V13),
        14 => conn.execute_batch(MIGRATION_V14),
        15 => conn.execute_batch(call_ledger::MIGRATION),
        16 => conn.execute_batch(access_grants::MIGRATION),
        17 => conn.execute_batch(access_asks::MIGRATION),
        18 => conn.execute_batch(access_grants::MODES_MIGRATION),
        19 => call_ledger::migrate_result_source(conn),
        rich_ui::SCHEMA_VERSION => conn.execute_batch(rich_ui::MIGRATION),
        21 => apply_migration_v21(conn),
        22 => conn.execute_batch(gh_speech::MIGRATION),
        23 => conn.execute_batch(gh_speech::LEGACY_DISPATCH_MIGRATION),
        24 => conn.execute_batch("CREATE TABLE IF NOT EXISTS bash_watch_delivery_acks (
            harness TEXT NOT NULL, session_id TEXT NOT NULL, task_id TEXT NOT NULL, watch_id TEXT NOT NULL,
            version INTEGER NOT NULL, acknowledged_at INTEGER NOT NULL,
            eviction_epoch TEXT NOT NULL, evicted_through INTEGER NOT NULL,
            PRIMARY KEY (harness, session_id, task_id, watch_id)
        );
        CREATE TABLE IF NOT EXISTS bash_watch_delivery_gaps (
            harness TEXT NOT NULL, session_id TEXT NOT NULL, task_id TEXT NOT NULL, watch_id TEXT NOT NULL,
            batch TEXT NOT NULL, PRIMARY KEY (harness, session_id, task_id, watch_id)
        )"),
        25 => conn.execute_batch(call_ledger::HELD_UPDATES_MIGRATION),
        26 => conn.execute_batch(catalog_edit_modes::MIGRATION),
        access_grant_rows::SCHEMA_VERSION => access_grant_rows::migrate(conn),
        access_grant_rows::SOURCE_SCHEMA_VERSION => access_grant_rows::migrate_source(conn),
        call_ledger::CARRIER_CUSTODY_SCHEMA_VERSION => call_ledger::migrate_carrier_custody(conn),
        _ => Ok(()),
    }
}
}

fn apply_migration_v4(conn: &Connection) -> rusqlite::Result<()> {
    let mut stmt = conn.prepare("PRAGMA table_info(backups)")?;
    let columns = stmt
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(stmt);

    if !columns.iter().any(|column| column == "restore_meta") {
        conn.execute_batch(MIGRATION_V4)?;
    }
    Ok(())
}

fn apply_migration_v21(conn: &Connection) -> rusqlite::Result<()> {
    let columns = conn
        .prepare("PRAGMA table_info(bash_pattern_watches)")?
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if !columns.iter().any(|column| column == "each_line") {
        conn.execute_batch(
            "ALTER TABLE bash_pattern_watches ADD COLUMN each_line INTEGER NOT NULL DEFAULT 0",
        )?;
    }
    if !columns.iter().any(|column| column == "match_batch") {
        conn.execute_batch("ALTER TABLE bash_pattern_watches ADD COLUMN match_batch TEXT")?;
    }
    Ok(())
}

#[cfg(any(test, feature = "test-support"))]
#[cfg_attr(not(test), allow(dead_code, unused_imports))]
pub mod tests {
    use super::*;

    #[cfg(test)]
    #[test]
    fn disk_full_aft_db_keeps_reading_and_accepts_writes_after_space_returns() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("aft.db");
        let conn = open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE full_probe (payload BLOB NOT NULL);\
             INSERT INTO full_probe VALUES (x'61');",
        )
        .unwrap();
        let pages: u32 = conn
            .query_row("PRAGMA page_count", [], |row| row.get(0))
            .unwrap();
        conn.pragma_update(None, "max_page_count", pages).unwrap();
        let insert = "INSERT INTO full_probe VALUES (zeroblob(1048576))";
        let error = conn.execute(insert, []).unwrap_err();
        assert!(aft_base::disk_full::is_disk_full(&error), "{error:?}");
        let old: Vec<u8> = conn
            .query_row("SELECT payload FROM full_probe", [], |row| row.get(0))
            .unwrap();
        assert_eq!(old, b"a");
        let integrity: String = conn
            .query_row("PRAGMA integrity_check", [], |row| row.get(0))
            .unwrap();
        assert_eq!(integrity, "ok");
        conn.pragma_update(None, "max_page_count", pages + 1024)
            .unwrap();
        conn.execute(insert, []).unwrap();
        drop(conn);
        let reopened = open(&path).unwrap();
        let count: u32 = reopened
            .query_row("SELECT count(*) FROM full_probe", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 2);
    }

    #[cfg(test)]
    #[test]
    fn schema_twenty_one_upgrade_adds_speech_authority_without_a_gap() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE schema_version (version INTEGER NOT NULL PRIMARY KEY)")
            .unwrap();
        for version in 1..=21 {
            apply_migration(&mut conn, version).unwrap();
        }
        assert_eq!(current_schema_version(&conn).unwrap(), 21);
        assert_eq!(run_migrations(&mut conn).unwrap(), CURRENT_SCHEMA_VERSION);
        for table in [
            "gh_speech_authorities",
            "gh_speech_task_revocations",
            "gh_speech_scope_ends",
            "gh_speech_policy_versions",
            "gh_speech_policy_watermarks",
            "gh_speech_requests",
            "gh_speech_legacy_dispatch",
        ] {
            let present: bool = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
                    [table],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(present, "missing {table}");
        }
        assert_eq!(
            MIGRATION_VERSIONS,
            (1..=CURRENT_SCHEMA_VERSION).collect::<Vec<_>>()
        );
    }
    #[cfg(test)]
    #[test]
    fn schema_twenty_two_upgrade_preserves_revocations_and_adds_dispatch_outcomes() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE schema_version (version INTEGER NOT NULL PRIMARY KEY)")
            .unwrap();
        for version in 1..=22 {
            apply_migration(&mut conn, version).unwrap();
        }
        conn.execute("INSERT INTO gh_speech_task_revocations(incarnation,reason,recorded_at_ms) VALUES('old-task','cancelled',1)", []).unwrap();
        let absent: bool = conn.query_row("SELECT NOT EXISTS(SELECT 1 FROM sqlite_master WHERE name='gh_speech_legacy_dispatch')", [], |row| row.get(0)).unwrap();
        assert!(
            absent,
            "schema 22 must not silently acquire schema 23 tables"
        );
        assert_eq!(run_migrations(&mut conn).unwrap(), CURRENT_SCHEMA_VERSION);
        let reason: String = conn
            .query_row(
                "SELECT reason FROM gh_speech_task_revocations WHERE incarnation='old-task'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(reason, "cancelled");
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM gh_speech_legacy_dispatch",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 0);
    }
    #[cfg(test)]
    #[test]
    fn schema_twenty_three_upgrade_adds_watch_gap_state_after_speech_authority() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE schema_version (version INTEGER NOT NULL PRIMARY KEY)")
            .unwrap();
        for version in 1..=23 {
            apply_migration(&mut conn, version).unwrap();
        }
        conn.execute("INSERT INTO gh_speech_task_revocations(incarnation,reason,recorded_at_ms) VALUES('old-task','cancelled',1)", []).unwrap();
        assert!(!migration_already_applied(&conn, 24).unwrap());
        let count: u32 = conn.query_row("SELECT COUNT(*) FROM sqlite_master WHERE name IN ('bash_watch_delivery_acks','bash_watch_delivery_gaps')", [], |row| row.get(0)).unwrap();
        assert_eq!(count, 0);
        assert_eq!(run_migrations(&mut conn).unwrap(), CURRENT_SCHEMA_VERSION);
        assert!(migration_already_applied(&conn, 24).unwrap());
        bash_watches::acknowledge_delivery(&conn, "opencode", "session", "task", "watch", 7, None)
            .unwrap();
        assert_eq!(
            bash_watches::delivery_ack_version(&conn, "opencode", "session", "task", "watch")
                .unwrap()
                .unwrap()
                .0,
            7
        );
        assert!(
            bash_watches::list_delivery_gaps(&conn, "opencode", Some("session"))
                .unwrap()
                .is_empty()
        );
        let reason: String = conn
            .query_row(
                "SELECT reason FROM gh_speech_task_revocations WHERE incarnation='old-task'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(reason, "cancelled");
        let dispatch_count: u32 = conn
            .query_row(
                "SELECT COUNT(*) FROM gh_speech_legacy_dispatch",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(dispatch_count, 0);
    }

    use rusqlite::params;
    use tempfile::tempdir;

    const EXPECTED_TABLES: &[&str] = &[
        "schema_version",
        "bash_tasks",
        "bash_pattern_watches",
        "bash_watch_delivery_acks",
        "bash_watch_delivery_gaps",
        "compression_events",
        "backups",
        "harness_state",
        "host_state",
        "standing_roots",
        "standing_root_freshness",
        "write_ledger_minutes",
        "write_ledger_process_minutes",
        "write_ledger_meta",
        "write_ledger_unmeasurable_minutes",
        "bash_view_records",
        "rich_ui_templates",
        "rich_ui_cursor_key",
        "rich_ui_session_presets",
        "display_records",
        "sandbox_escape_records",
        "codemode_owners",
        "local_secret_pending_cards",
        "local_secret_source_a_rules",
    ];

    const EXPECTED_INDEXES: &[&str] = &[
        "idx_bash_tasks_project_key",
        "idx_bash_tasks_status",
        "idx_bash_tasks_session_status",
        "idx_bash_tasks_project_lookup",
        "idx_bash_tasks_task_owner",
        "idx_bash_tasks_completed_at",
        "idx_bash_tasks_project_replay",
        "idx_bash_pattern_watches_session",
        "idx_bash_pattern_watches_task",
        "idx_bash_tasks_started_activity",
        "idx_bash_tasks_non_terminal_pid",
        "idx_bash_tasks_terminal_retention",
        "idx_backups_created_activity",
        "idx_compression_session",
        "idx_compression_session_created",
        "idx_compression_project_key",
        "idx_compression_totals",
        "idx_compression_event_identity",
        "idx_backups_session_path",
        "idx_backups_session_op",
        "idx_backups_session_order",
        "idx_backups_session_path_order",
        "idx_standing_root_freshness_needs_verify",
        "idx_write_ledger_minutes_window",
        "idx_write_ledger_unmeasurable_window",
        "idx_rich_ui_session_presets_recorded",
        "idx_sandbox_escape_records_retention",
        "idx_sandbox_escape_records_task",
    ];

    /// Opens `aft.db` twice: the first connection plays this process's shared
    /// one, the second plays another process that takes the write lock.
    fn shared_and_foreign(dir: &Path) -> (std::sync::Arc<DbMutex>, TrackedConnection) {
        let path = dir.join("aft.db");
        let shared = open(&path).expect("open shared connection");
        let foreign = open(&path).expect("open foreign connection");
        (
            std::sync::Arc::new(crate::db::DbMutex::new(shared)),
            foreign,
        )
    }

    fn write_state(conn: &mut TrackedConnection, value: &str) -> rusqlite::Result<()> {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO harness_state(harness, key, value, updated_at) VALUES ('h', 'k', ?1, 0)
             ON CONFLICT(harness, key) DO UPDATE SET value = excluded.value",
            [value],
        )?;
        tx.commit()
    }
    #[cfg(test)]
    #[test]
    fn maintenance_write_leaves_the_mutex_free_while_another_process_holds_the_write_lock() {
        let dir = tempdir().unwrap();
        let (shared, foreign) = shared_and_foreign(dir.path());
        foreign.execute_batch("BEGIN IMMEDIATE").unwrap();

        let budget = Duration::from_millis(600);
        let started = std::time::Instant::now();
        let attempted = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let writer = {
            let shared = std::sync::Arc::clone(&shared);
            let attempted = std::sync::Arc::clone(&attempted);
            std::thread::spawn(move || {
                maintenance_write(&shared, budget, |conn| {
                    attempted.store(true, std::sync::atomic::Ordering::Release);
                    write_state(conn, "maintenance")
                })
            })
        };
        // Read only once the writer has made its first attempt: a reader
        // holding the mutex before that would make it stop as `MutexHeld`.
        while !attempted.load(std::sync::atomic::Ordering::Acquire) {
            std::thread::sleep(Duration::from_millis(1));
        }
        let mut slowest_lock = Duration::ZERO;
        while !writer.is_finished() {
            let asked = std::time::Instant::now();
            let conn = shared.lock().unwrap();
            slowest_lock = slowest_lock.max(asked.elapsed());
            conn.query_row("SELECT COUNT(*) FROM harness_state", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap();
            drop(conn);
            std::thread::sleep(Duration::from_millis(5));
        }
        let outcome = writer.join().unwrap();

        assert!(
            matches!(outcome, Err(MaintenanceWriteError::Busy(_))),
            "expected the write to give up busy, got {outcome:?}"
        );
        assert!(
            started.elapsed() >= budget,
            "gave up after {:?}, before its {budget:?} budget",
            started.elapsed()
        );
        // The writer's single attempts return at once, so a reader only ever
        // waits for one of them, never for the budget.
        assert!(
            slowest_lock < budget / 4,
            "a reader waited {slowest_lock:?} for the connection mutex"
        );
        foreign.execute_batch("COMMIT").unwrap();
    }
    #[cfg(test)]
    #[test]
    fn maintenance_write_commits_once_the_foreign_write_lock_is_released() {
        let dir = tempdir().unwrap();
        let (shared, foreign) = shared_and_foreign(dir.path());
        foreign.execute_batch("BEGIN IMMEDIATE").unwrap();
        let writer = {
            let shared = std::sync::Arc::clone(&shared);
            std::thread::spawn(move || {
                maintenance_write(&shared, Duration::from_secs(30), |conn| {
                    write_state(conn, "maintenance")
                })
            })
        };
        std::thread::sleep(Duration::from_millis(200));
        foreign.execute_batch("COMMIT").unwrap();

        writer
            .join()
            .unwrap()
            .expect("write after the lock was released");
        let value: String = foreign
            .query_row(
                "SELECT value FROM harness_state WHERE key = 'k'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(value, "maintenance");
    }
    #[cfg(test)]
    #[test]
    fn maintenance_write_stops_at_once_when_the_mutex_is_held() {
        let dir = tempdir().unwrap();
        let (shared, _foreign) = shared_and_foreign(dir.path());
        let _held = shared.lock().unwrap();
        let mut ran = false;
        let outcome = maintenance_write(&shared, Duration::from_secs(30), |_| {
            ran = true;
            Ok(())
        });
        assert!(matches!(outcome, Err(MaintenanceWriteError::MutexHeld)));
        assert!(!ran);
    }
    #[cfg(test)]
    #[test]
    fn only_sqlite_contention_is_retryable() {
        for code in [
            rusqlite::ffi::SQLITE_BUSY,
            rusqlite::ffi::SQLITE_BUSY_SNAPSHOT,
            rusqlite::ffi::SQLITE_LOCKED,
            rusqlite::ffi::SQLITE_LOCKED_SHAREDCACHE,
        ] {
            let error = || rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(code), None);
            assert!(OpenError::Sqlite(error()).is_busy());
            assert!(OpenError::InitializationFailed {
                step: "PRAGMA journal_mode=WAL",
                error: error()
            }
            .is_busy());
            assert!(OpenError::MigrationFailed {
                from: 0,
                to: 1,
                error: error()
            }
            .is_busy());
        }
        for code in [
            rusqlite::ffi::SQLITE_CORRUPT,
            rusqlite::ffi::SQLITE_CANTOPEN,
            rusqlite::ffi::SQLITE_FULL,
            rusqlite::ffi::SQLITE_READONLY,
        ] {
            assert!(!OpenError::Sqlite(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(code),
                None
            ))
            .is_busy());
        }
        assert!(!OpenError::DowngradeRefused {
            db_version: 99,
            supported: 1
        }
        .is_busy());
        assert!(
            !OpenError::Io(std::io::Error::from(std::io::ErrorKind::PermissionDenied)).is_busy()
        );
    }
    #[cfg(test)]
    #[test]
    fn open_fresh_db_creates_all_tables() {
        let dir = tempdir().unwrap();
        let conn = open(&dir.path().join("aft.db")).unwrap();

        let tables = sqlite_names(&conn, "table");
        for table in EXPECTED_TABLES {
            assert!(tables.contains(&table.to_string()), "missing table {table}");
        }
    }
    #[cfg(test)]
    #[test]
    fn open_fresh_db_creates_all_indexes() {
        let dir = tempdir().unwrap();
        let conn = open(&dir.path().join("aft.db")).unwrap();

        let indexes = sqlite_names(&conn, "index");
        for index in EXPECTED_INDEXES {
            assert!(
                indexes.contains(&index.to_string()),
                "missing index {index}"
            );
        }
    }
    #[cfg(test)]
    #[test]
    fn open_existing_db_is_idempotent() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("aft.db");

        let conn = open(&path).unwrap();
        let first_version = schema_version(&conn);
        drop(conn);

        let conn = open(&path).unwrap();
        assert_eq!(schema_version(&conn), first_version);
    }
    #[cfg(test)]
    #[test]
    fn pragmas_applied_correctly() {
        let dir = tempdir().unwrap();
        let conn = open(&dir.path().join("aft.db")).unwrap();

        let foreign_keys: i64 = conn
            .query_row("PRAGMA foreign_keys", [], |row| row.get(0))
            .unwrap();
        let journal_mode: String = conn
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .unwrap();
        let busy_timeout: i64 = conn
            .query_row("PRAGMA busy_timeout", [], |row| row.get(0))
            .unwrap();
        let synchronous: i64 = conn
            .query_row("PRAGMA synchronous", [], |row| row.get(0))
            .unwrap();

        assert_eq!(foreign_keys, 1);
        assert_eq!(journal_mode, "wal");
        assert_eq!(busy_timeout, 5000);
        assert_eq!(synchronous, 1);
    }
    #[cfg(test)]
    #[test]
    fn migration_v15_installs_call_ledger_from_v13() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE schema_version (version INTEGER NOT NULL PRIMARY KEY);")
            .unwrap();
        for version in 1..=13 {
            apply_migration(&mut conn, version).unwrap();
        }
        assert_eq!(schema_version(&conn), 13);
        assert_eq!(run_migrations(&mut conn).unwrap(), CURRENT_SCHEMA_VERSION);
        assert!(sqlite_names(&conn, "table").contains(&"call_ledger".to_string()));
    }
    #[cfg(test)]
    #[test]
    fn migration_v15_preserves_v14_remote_exec_policies() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE schema_version (version INTEGER NOT NULL PRIMARY KEY);")
            .unwrap();
        for version in 1..=14 {
            apply_migration(&mut conn, version).unwrap();
        }
        assert_eq!(schema_version(&conn), 14);
        assert!(!sqlite_names(&conn, "table").contains(&"call_ledger".to_string()));
        conn.execute_batch(
            "INSERT INTO remote_exec_policies VALUES (
              'project', 'harness', 'session', 'principal', 'owner', 'scope',
              'epoch', 'preset', '{\"mode\":\"remote\"}', 123
            );",
        )
        .unwrap();

        assert_eq!(run_migrations(&mut conn).unwrap(), CURRENT_SCHEMA_VERSION);
        assert_eq!(schema_version(&conn), CURRENT_SCHEMA_VERSION);
        assert!(sqlite_names(&conn, "table").contains(&"call_ledger".to_string()));
        assert!(sqlite_names(&conn, "index").contains(&"idx_remote_exec_policies_used".to_string()));
        let policy: (String, i64) = conn
            .query_row(
                "SELECT params, last_used FROM remote_exec_policies",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(policy, ("{\"mode\":\"remote\"}".to_string(), 123));
        let count: u32 = conn
            .query_row("SELECT COUNT(*) FROM remote_exec_policies", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, 1);
    }
    #[cfg(test)]
    #[test]
    fn downgrade_refused() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("aft.db");
        let conn = open(&path).unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO schema_version VALUES (?1)",
            [CURRENT_SCHEMA_VERSION + 1],
        )
        .unwrap();
        drop(conn);

        match open(&path).unwrap_err() {
            OpenError::DowngradeRefused {
                db_version,
                supported,
            } => {
                assert_eq!(db_version, CURRENT_SCHEMA_VERSION + 1);
                assert_eq!(supported, CURRENT_SCHEMA_VERSION);
            }
            error => panic!("expected downgrade refusal, got {error:?}"),
        }
        let mut conn = Connection::open(&path).unwrap();
        assert!(matches!(
            run_migrations(&mut conn),
            Err(OpenError::DowngradeRefused {
                supported: CURRENT_SCHEMA_VERSION,
                ..
            })
        ));
    }
    #[cfg(test)]
    #[test]
    fn audit_schema25_is_refused_by_schema24_reader_without_row_loss() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("aft.db");
        // Build schema 25 rather than the current schema, so this checks that
        // a schema-24 reader refuses a schema-25 database without changing it.
        let mut conn = Connection::open(&path).unwrap();
        assert_eq!(run_migrations_supported(&mut conn, 25).unwrap(), 25);
        conn.execute("INSERT INTO call_ledger(carrier,call_key,digest,state,event_id) VALUES ('audit','preserved','digest','Prepared','event')", []).unwrap();
        drop(conn);
        let mut old_reader = Connection::open(&path).unwrap();
        let before = std::fs::read(&path).unwrap();
        assert!(matches!(
            run_migrations_supported(&mut old_reader, 24),
            Err(OpenError::DowngradeRefused {
                db_version: 25,
                supported: 24
            })
        ));
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert_eq!(
            old_reader
                .query_row("SELECT version FROM schema_version", [], |r| r
                    .get::<_, u32>(0))
                .unwrap(),
            25
        );
        assert_eq!(
            old_reader
                .query_row(
                    "SELECT count(*) FROM call_ledger WHERE call_key='preserved'",
                    [],
                    |r| r.get::<_, i64>(0)
                )
                .unwrap(),
            1
        );
    }
    #[cfg(test)]
    #[test]
    fn migration_runner_advances_version() {
        let dir = tempdir().unwrap();
        let conn = open(&dir.path().join("aft.db")).unwrap();

        assert_eq!(schema_version(&conn), CURRENT_SCHEMA_VERSION);
    }
    #[cfg(test)]
    #[test]
    fn migration_v10_probe_recognizes_the_reported_version_nine_wedge() {
        let mut conn = Connection::open_in_memory().unwrap();
        run_migrations(&mut conn).unwrap();
        conn.execute_batch(MIGRATION_V9).unwrap();
        conn.execute_batch(
            "DELETE FROM schema_version;
             INSERT INTO schema_version (version) VALUES (9);",
        )
        .unwrap();

        assert_eq!(schema_version(&conn), 9);
        assert!(migration_already_applied(&conn, 10).unwrap());
    }
    #[cfg(test)]
    #[test]
    fn every_migration_is_safe_to_apply_twice() {
        let conn = Connection::open_in_memory().unwrap();

        for &version in MIGRATION_VERSIONS {
            apply_migration_statements(&conn, version).unwrap_or_else(|error| {
                panic!("migration V{version} failed on its first application: {error}")
            });
            apply_migration_statements(&conn, version).unwrap_or_else(|error| {
                panic!("migration V{version} failed when applied a second time: {error}")
            });
        }
    }
    #[cfg(test)]
    #[test]
    fn migration_v2_deduplicates_compression_events_and_adds_unique_index() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("aft.db");

        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(MIGRATION_V1).unwrap();
        conn.execute("DELETE FROM schema_version", []).unwrap();
        conn.execute("INSERT INTO schema_version (version) VALUES (1)", [])
            .unwrap();
        insert_compression_event(
            &conn,
            1,
            "opencode",
            Some("session-1"),
            "project-key",
            "bash",
            Some("task-1"),
        )
        .unwrap();
        insert_compression_event(
            &conn,
            2,
            "opencode",
            Some("session-1"),
            "project-key",
            "bash",
            Some("task-1"),
        )
        .unwrap();
        insert_compression_event(&conn, 3, "opencode", None, "project-key", "bash", None).unwrap();
        drop(conn);

        let conn = open(&path).unwrap();

        assert_eq!(schema_version(&conn), CURRENT_SCHEMA_VERSION);
        let ids = compression_event_ids(&conn);
        assert_eq!(ids, vec![1, 3]);
        let indexes = sqlite_names(&conn, "index");
        assert!(
            indexes.contains(&"idx_compression_event_identity".to_string()),
            "missing v2 unique compression event identity index"
        );
        assert_unique_constraint(insert_compression_event(
            &conn,
            4,
            "opencode",
            Some("session-1"),
            "project-key",
            "bash",
            Some("task-1"),
        ));
    }
    #[cfg(test)]
    #[test]
    fn migration_v3_upgrades_existing_v2_database() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("aft.db");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(MIGRATION_V1).unwrap();
        conn.execute_batch(MIGRATION_V2).unwrap();
        conn.execute("DELETE FROM schema_version", []).unwrap();
        conn.execute("INSERT INTO schema_version (version) VALUES (2)", [])
            .unwrap();
        drop(conn);

        let conn = open(&path).unwrap();

        // A v2 database migrates all the way to the current version; V3 creates
        // the bash-task lookup index on the way.
        assert_eq!(schema_version(&conn), CURRENT_SCHEMA_VERSION);
        assert!(sqlite_names(&conn, "index").contains(&"idx_bash_tasks_project_lookup".to_string()));
    }
    #[cfg(test)]
    #[test]
    fn additive_task_owner_index_is_repaired_in_both_open_modes() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("aft.db");
        let conn = open(&path).unwrap();
        conn.execute("DROP INDEX idx_bash_tasks_task_owner", [])
            .unwrap();
        drop(conn);
        for mode in [OpenMode::Deferred, OpenMode::SingleAttempt] {
            let conn = open_with_mode(&path, mode).unwrap();
            assert!(sqlite_names(&conn, "index").contains(&"idx_bash_tasks_task_owner".to_string()));
            conn.execute("DROP INDEX idx_bash_tasks_task_owner", [])
                .unwrap();
        }
        let readonly = open_readonly(&path).unwrap();
        assert!(
            !sqlite_names(&readonly, "index").contains(&"idx_bash_tasks_task_owner".to_string())
        );
    }
    #[cfg(test)]
    #[test]
    fn bash_task_project_lookup_uses_composite_filter_and_order_index() {
        let dir = tempdir().unwrap();
        let conn = open(&dir.path().join("aft.db")).unwrap();
        let mut statement = conn
            .prepare(
                "EXPLAIN QUERY PLAN
                 SELECT harness, session_id, task_id, project_key, command, cwd, status,
                        exit_code, pid, pgid, started_at, completed_at, stdout_path, stderr_path,
                        compressed, timeout_ms, completion_delivered, output_bytes, metadata
                 FROM bash_tasks
                 WHERE harness = ?1 AND project_key = ?2 AND task_id = ?3
                 ORDER BY started_at DESC
                 LIMIT 1",
            )
            .unwrap();
        let plan = statement
            .query_map(params!["opencode", "project-key", "bash-task"], |row| {
                row.get::<_, String>(3)
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();

        assert!(
            plan.iter()
                .any(|detail| detail.contains("idx_bash_tasks_project_lookup")),
            "lookup plan did not use the composite index: {plan:?}"
        );
        assert!(
            plan.iter()
                .all(|detail| !detail.contains("USE TEMP B-TREE FOR ORDER BY")),
            "lookup plan still sorts into a temporary B-tree: {plan:?}"
        );
    }
    #[cfg(test)]
    #[test]
    fn migration_v4_adds_restore_metadata_to_v2_and_v3_databases() {
        for initial_version in [2, 3] {
            let dir = tempdir().unwrap();
            let path = dir.path().join(format!("aft-v{initial_version}.db"));
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(MIGRATION_V1).unwrap();
            conn.execute_batch(MIGRATION_V2).unwrap();
            conn.execute("DELETE FROM schema_version", []).unwrap();
            conn.execute(
                "INSERT INTO schema_version (version) VALUES (?1)",
                [initial_version],
            )
            .unwrap();
            insert_backup(&conn, "legacy", &order_blob(1)).unwrap();
            drop(conn);

            let conn = open(&path).unwrap();

            assert_eq!(schema_version(&conn), CURRENT_SCHEMA_VERSION);
            assert!(table_columns(&conn, "backups").contains(&"restore_meta".to_string()));
            let restore_meta: Option<String> = conn
                .query_row(
                    "SELECT restore_meta FROM backups WHERE backup_id = 'legacy'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(restore_meta, None, "legacy rows stay nullable");
        }
    }
    #[cfg(test)]
    #[test]
    fn migration_v4_is_idempotent_when_column_already_exists() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("aft.db");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(MIGRATION_V1).unwrap();
        conn.execute_batch(MIGRATION_V2).unwrap();
        conn.execute_batch(MIGRATION_V4).unwrap();
        conn.execute("DELETE FROM schema_version", []).unwrap();
        conn.execute("INSERT INTO schema_version (version) VALUES (3)", [])
            .unwrap();
        drop(conn);

        let conn = open(&path).unwrap();

        assert_eq!(schema_version(&conn), CURRENT_SCHEMA_VERSION);
        assert_eq!(
            table_columns(&conn, "backups")
                .iter()
                .filter(|column| column.as_str() == "restore_meta")
                .count(),
            1
        );
    }
    #[cfg(test)]
    #[test]
    fn migration_v5_adds_bash_pattern_watches_table() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("aft.db");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(MIGRATION_V1).unwrap();
        conn.execute_batch(MIGRATION_V2).unwrap();
        conn.execute_batch(MIGRATION_V3).unwrap();
        conn.execute_batch(MIGRATION_V4).unwrap();
        conn.execute("DELETE FROM schema_version", []).unwrap();
        conn.execute("INSERT INTO schema_version (version) VALUES (4)", [])
            .unwrap();
        drop(conn);

        let conn = open(&path).unwrap();

        assert_eq!(schema_version(&conn), CURRENT_SCHEMA_VERSION);
        assert!(sqlite_names(&conn, "table").contains(&"bash_pattern_watches".to_string()));
        assert!(sqlite_names(&conn, "index").contains(&"idx_bash_pattern_watches_task".to_string()));
    }
    #[cfg(test)]
    #[test]
    fn migration_v9_adds_task_cascade_and_drops_existing_orphan_watches() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("aft.db");
        let conn = Connection::open(&path).unwrap();
        for migration in [
            MIGRATION_V1,
            MIGRATION_V2,
            MIGRATION_V3,
            MIGRATION_V4,
            MIGRATION_V5,
            MIGRATION_V6,
            MIGRATION_V7,
            MIGRATION_V8,
        ] {
            conn.execute_batch(migration).unwrap();
        }
        insert_bash_task(&conn, "pi", "session", "bash-attached").unwrap();
        insert_bash_pattern_watch(&conn, "pi", "session", "bash-attached", "watch-attached")
            .unwrap();
        insert_bash_pattern_watch(&conn, "pi", "session", "bash-orphan", "watch-orphan").unwrap();
        conn.execute("DELETE FROM schema_version", []).unwrap();
        conn.execute("INSERT INTO schema_version (version) VALUES (8)", [])
            .unwrap();
        drop(conn);

        let conn = open(&path).unwrap();
        assert_eq!(schema_version(&conn), CURRENT_SCHEMA_VERSION);
        let attached: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM bash_pattern_watches WHERE task_id = 'bash-attached'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let orphaned: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM bash_pattern_watches WHERE task_id = 'bash-orphan'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(attached, 1, "migration lost a watch with a live task row");
        assert_eq!(
            orphaned, 0,
            "migration retained a pre-existing orphan watch"
        );

        conn.execute(
            "DELETE FROM bash_tasks WHERE harness = 'pi' AND session_id = 'session' AND task_id = 'bash-attached'",
            [],
        )
        .unwrap();
        let watches: i64 = conn
            .query_row("SELECT COUNT(*) FROM bash_pattern_watches", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(watches, 0, "task deletion did not cascade to its watch");
    }
    #[cfg(test)]
    #[test]
    fn migration_v7_adds_machine_scoped_standing_root_tables() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("aft.db");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(MIGRATION_V1).unwrap();
        conn.execute_batch(MIGRATION_V2).unwrap();
        conn.execute_batch(MIGRATION_V3).unwrap();
        conn.execute_batch(MIGRATION_V4).unwrap();
        conn.execute_batch(MIGRATION_V5).unwrap();
        conn.execute_batch(MIGRATION_V6).unwrap();
        conn.execute("DELETE FROM schema_version", []).unwrap();
        conn.execute("INSERT INTO schema_version (version) VALUES (6)", [])
            .unwrap();
        drop(conn);

        let conn = open(&path).unwrap();
        assert_eq!(schema_version(&conn), CURRENT_SCHEMA_VERSION);
        assert!(sqlite_names(&conn, "table").contains(&"standing_roots".to_string()));
        assert!(sqlite_names(&conn, "table").contains(&"standing_root_freshness".to_string()));
        assert!(sqlite_names(&conn, "index")
            .contains(&"idx_standing_root_freshness_needs_verify".to_string()));
    }
    #[cfg(test)]
    #[test]
    fn migration_v6_adds_removal_health_indexes() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("aft.db");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(MIGRATION_V1).unwrap();
        conn.execute_batch(MIGRATION_V2).unwrap();
        conn.execute_batch(MIGRATION_V3).unwrap();
        conn.execute_batch(MIGRATION_V4).unwrap();
        conn.execute_batch(MIGRATION_V5).unwrap();
        conn.execute("DELETE FROM schema_version", []).unwrap();
        conn.execute("INSERT INTO schema_version (version) VALUES (5)", [])
            .unwrap();
        drop(conn);

        let conn = open(&path).unwrap();

        let indexes = sqlite_names(&conn, "index");
        for index in [
            "idx_bash_tasks_started_activity",
            "idx_bash_tasks_non_terminal_pid",
            "idx_backups_created_activity",
        ] {
            assert!(
                indexes.contains(&index.to_string()),
                "missing v6 index {index}"
            );
        }
    }
    #[cfg(test)]
    #[test]
    fn writer_sqlite_sync_pragmas() {
        let dir = tempdir().unwrap();
        let conn = open(&dir.path().join("aft.db")).unwrap();
        for (pragma, expected) in [
            ("checkpoint_fullfsync", i64::from(cfg!(target_os = "macos"))),
            ("fullfsync", 0),
            ("synchronous", 1), // NORMAL
        ] {
            let actual: i64 = conn
                .pragma_query_value(None, pragma, |row| row.get(0))
                .unwrap();
            assert_eq!(actual, expected, "{pragma}");
        }
    }
    #[cfg(test)]
    #[test]
    fn open_readonly_does_not_create_a_missing_database() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("missing-aft.db");

        assert!(open_readonly(&path).is_err());
        assert!(!path.exists());
    }
    #[cfg(test)]
    #[test]
    fn migration_runner_no_op_when_current() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("aft.db");

        let conn = open(&path).unwrap();
        assert_eq!(schema_version_row_count(&conn), 1);
        drop(conn);

        let conn = open(&path).unwrap();
        assert_eq!(schema_version(&conn), CURRENT_SCHEMA_VERSION);
        assert_eq!(schema_version_row_count(&conn), 1);
    }
    #[cfg(test)]
    #[test]
    fn writable_open_clears_stored_compression_commands_once() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("aft.db");
        let commands = |conn: &Connection| -> Vec<Option<String>> {
            let mut stmt = conn
                .prepare("SELECT command FROM compression_events ORDER BY id")
                .unwrap();
            stmt.query_map([], |row| row.get(0))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap()
        };
        // A database last written by a build that still stored command text.
        let conn = open(&path).unwrap();
        insert_compression_event(&conn, 1, "opencode", Some("s"), "p", "bash", Some("t1")).unwrap();
        conn.execute(
            "DELETE FROM host_state WHERE key = ?1",
            [COMPRESSION_COMMANDS_CLEARED_KEY],
        )
        .unwrap();
        drop(conn);

        let reader = open_readonly(&path).unwrap();
        assert_eq!(commands(&reader), [Some("echo ok".to_string())]);
        drop(reader);

        let conn = open(&path).unwrap();
        assert_eq!(commands(&conn), [None]);
        let row = compression_events::CompressionEventRow {
            harness: "opencode",
            session_id: Some("s"),
            project_key: "p",
            tool: "bash",
            task_id: Some("t2"),
            compressor: "generic",
            original_bytes: 10,
            compressed_bytes: 5,
            original_tokens: 3,
            compressed_tokens: 2,
            created_at: 2,
        };
        compression_events::insert_compression_event(&conn, &row).unwrap();
        assert_eq!(commands(&conn), [None, None]);

        // Later opens only read the marker.
        conn.execute(
            "UPDATE compression_events SET command = 'kept' WHERE id = 1",
            [],
        )
        .unwrap();
        drop(conn);
        let conn = open(&path).unwrap();
        assert_eq!(commands(&conn), [Some("kept".to_string()), None]);
    }
    #[cfg(test)]
    #[test]
    fn harness_state_compound_pk_works() {
        let dir = tempdir().unwrap();
        let conn = open(&dir.path().join("aft.db")).unwrap();

        conn.execute(
            "INSERT INTO harness_state (harness, key, value, updated_at) VALUES (?1, ?2, ?3, ?4)",
            params!["opencode", "warned_tools", "{}", 1_i64],
        )
        .unwrap();
        let duplicate = conn.execute(
            "INSERT INTO harness_state (harness, key, value, updated_at) VALUES (?1, ?2, ?3, ?4)",
            params!["opencode", "warned_tools", "{}", 2_i64],
        );
        assert_unique_constraint(duplicate);

        conn.execute(
            "INSERT INTO harness_state (harness, key, value, updated_at) VALUES (?1, ?2, ?3, ?4)",
            params!["pi", "warned_tools", "{}", 3_i64],
        )
        .unwrap();
    }
    #[cfg(test)]
    #[test]
    fn host_state_simple_pk_works() {
        let dir = tempdir().unwrap();
        let conn = open(&dir.path().join("aft.db")).unwrap();

        conn.execute(
            "INSERT INTO host_state (key, value, updated_at) VALUES (?1, ?2, ?3)",
            params!["trusted_filter_projects", "[]", 1_i64],
        )
        .unwrap();
        let duplicate = conn.execute(
            "INSERT INTO host_state (key, value, updated_at) VALUES (?1, ?2, ?3)",
            params!["trusted_filter_projects", "[]", 2_i64],
        );
        assert_unique_constraint(duplicate);
    }
    #[cfg(test)]
    #[test]
    fn bash_tasks_compound_pk_works() {
        let dir = tempdir().unwrap();
        let conn = open(&dir.path().join("aft.db")).unwrap();

        insert_bash_task(&conn, "opencode", "session-1", "bash-12345678").unwrap();
        let duplicate = insert_bash_task(&conn, "opencode", "session-1", "bash-12345678");
        assert_unique_constraint(duplicate);

        insert_bash_task(&conn, "pi", "session-1", "bash-12345678").unwrap();
    }
    #[cfg(test)]
    #[test]
    fn backups_order_blob_sort() {
        let dir = tempdir().unwrap();
        let conn = open(&dir.path().join("aft.db")).unwrap();

        let one = order_blob(1);
        let two = order_blob(2);
        let max = [0xFF; 16];

        insert_backup(&conn, "one", &one).unwrap();
        insert_backup(&conn, "two", &two).unwrap();
        insert_backup(&conn, "max", &max).unwrap();

        assert_eq!(backup_ids_ordered(&conn, "ASC"), vec!["one", "two", "max"]);
        assert_eq!(backup_ids_ordered(&conn, "DESC"), vec!["max", "two", "one"]);
    }

    pub fn sqlite_names(conn: &Connection, kind: &str) -> Vec<String> {
        let sql = match kind {
            "table" => "SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
            "index" => "SELECT name FROM sqlite_master WHERE type='index' AND name NOT LIKE 'sqlite_%' ORDER BY name",
            _ => panic!("unsupported sqlite_master kind: {kind}"),
        };
        let mut stmt = conn.prepare(sql).unwrap();
        stmt.query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    }

    fn table_columns(conn: &Connection, table: &str) -> Vec<String> {
        let mut stmt = conn
            .prepare(&format!("PRAGMA table_info({table})"))
            .unwrap();
        stmt.query_map([], |row| row.get::<_, String>(1))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    }

    pub fn schema_version(conn: &Connection) -> u32 {
        conn.query_row("SELECT version FROM schema_version", [], |row| row.get(0))
            .unwrap()
    }

    fn schema_version_row_count(conn: &Connection) -> i64 {
        conn.query_row("SELECT COUNT(*) FROM schema_version", [], |row| row.get(0))
            .unwrap()
    }

    fn assert_unique_constraint(result: rusqlite::Result<usize>) {
        let error = result.expect_err("expected a unique constraint violation");
        assert!(
            error.to_string().contains("UNIQUE constraint failed"),
            "expected UNIQUE constraint failure, got {error}"
        );
    }

    fn insert_bash_task(
        conn: &Connection,
        harness: &str,
        session_id: &str,
        task_id: &str,
    ) -> rusqlite::Result<usize> {
        conn.execute(
            "INSERT INTO bash_tasks (
                harness, session_id, task_id, project_key, command, cwd, status, started_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                harness,
                session_id,
                task_id,
                "project-key",
                "echo ok",
                "/tmp",
                "running",
                1_i64
            ],
        )
    }

    fn insert_bash_pattern_watch(
        conn: &Connection,
        harness: &str,
        session_id: &str,
        task_id: &str,
        watch_id: &str,
    ) -> rusqlite::Result<usize> {
        conn.execute(
            "INSERT INTO bash_pattern_watches (
                harness, session_id, task_id, watch_id, pattern_kind, pattern, created_at
             ) VALUES (?1, ?2, ?3, ?4, 'substring', 'needle', 1)",
            params![harness, session_id, task_id, watch_id],
        )
    }

    fn insert_compression_event(
        conn: &Connection,
        id: i64,
        harness: &str,
        session_id: Option<&str>,
        project_key: &str,
        tool: &str,
        task_id: Option<&str>,
    ) -> rusqlite::Result<usize> {
        conn.execute(
            "INSERT INTO compression_events (
                id, harness, session_id, project_key, tool, task_id, command, compressor,
                original_bytes, compressed_bytes, original_tokens, compressed_tokens, created_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
            params![
                id,
                harness,
                session_id,
                project_key,
                tool,
                task_id,
                "echo ok",
                "test-compressor",
                100_i64,
                50_i64,
                20_i64,
                10_i64,
                id
            ],
        )
    }

    fn compression_event_ids(conn: &Connection) -> Vec<i64> {
        let mut stmt = conn
            .prepare("SELECT id FROM compression_events ORDER BY id")
            .unwrap();
        stmt.query_map([], |row| row.get::<_, i64>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    }

    fn insert_backup(
        conn: &Connection,
        backup_id: &str,
        order_blob: &[u8],
    ) -> rusqlite::Result<usize> {
        conn.execute(
            "INSERT INTO backups (
                backup_id, harness, session_id, project_key, order_blob, file_path,
                path_hash, kind, created_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                backup_id,
                "opencode",
                "session-1",
                "project-key",
                order_blob,
                "/tmp/file.txt",
                "path-hash",
                "content",
                1_i64
            ],
        )
    }

    fn order_blob(value: u128) -> [u8; 16] {
        value.to_be_bytes()
    }

    fn backup_ids_ordered(conn: &Connection, direction: &str) -> Vec<String> {
        let sql = match direction {
            "ASC" => "SELECT backup_id FROM backups ORDER BY order_blob ASC",
            "DESC" => "SELECT backup_id FROM backups ORDER BY order_blob DESC",
            _ => panic!("unsupported order direction: {direction}"),
        };
        let mut stmt = conn.prepare(sql).unwrap();
        stmt.query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    }
}
