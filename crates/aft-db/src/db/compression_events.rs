use std::collections::HashMap;
use std::sync::atomic::AtomicU64;
#[cfg(any(test, feature = "test-support"))]
use std::sync::atomic::{AtomicUsize, Ordering};

use parking_lot::Mutex;
use rusqlite::{params, Connection};

use super::TrackedConnection;

pub(crate) mod totals_index;
#[cfg(test)]
mod totals_tests;

pub struct CompressionEventRow<'a> {
    pub harness: &'a str,
    pub session_id: Option<&'a str>,
    pub project_key: &'a str,
    pub tool: &'a str,
    pub task_id: Option<&'a str>,
    pub compressor: &'a str,
    pub original_bytes: i64,
    pub compressed_bytes: i64,
    pub original_tokens: u32,
    pub compressed_tokens: u32,
    pub created_at: i64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
pub struct CompressionAggregate {
    pub events: u64,
    pub original_tokens: u64,
    pub compressed_tokens: u64,
}

impl CompressionAggregate {
    pub fn savings_tokens(&self) -> u64 {
        self.original_tokens.saturating_sub(self.compressed_tokens)
    }

    fn add_event(&mut self, row: &CompressionEventRow<'_>) {
        self.add_totals(Self {
            events: 1,
            original_tokens: u64::from(row.original_tokens),
            compressed_tokens: u64::from(row.compressed_tokens),
        });
    }

    fn add_totals(&mut self, other: Self) {
        self.events = self.events.saturating_add(other.events);
        self.original_tokens = self.original_tokens.saturating_add(other.original_tokens);
        self.compressed_tokens = self
            .compressed_tokens
            .saturating_add(other.compressed_tokens);
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ProjectAggregateKey {
    harness: String,
    project_key: String,
}

impl ProjectAggregateKey {
    fn new(harness: &str, project_key: &str) -> Self {
        Self {
            harness: harness.to_string(),
            project_key: project_key.to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct SessionAggregateKey {
    project: ProjectAggregateKey,
    session_id: String,
}

impl SessionAggregateKey {
    fn new(harness: &str, project_key: &str, session_id: &str) -> Self {
        Self {
            project: ProjectAggregateKey::new(harness, project_key),
            session_id: session_id.to_string(),
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct CachedAggregate {
    aggregate: CompressionAggregate,
    rolled_up_events: i64,
    snapshot: AggregateSnapshot,
}

#[derive(Debug, Default, Clone, Copy)]
struct AggregateSnapshot {
    watermark: i64,
    rollup_revision: Option<(i64, u64)>,
}

impl AggregateSnapshot {
    fn for_cache(
        conn: &TrackedConnection,
        watermark: i64,
        owned_read: bool,
        entries: [Option<CachedAggregate>; 2],
    ) -> rusqlite::Result<Self> {
        // data_version detects other connections' commits, not our own. Read it
        // after the watermark pins the snapshot so the two cannot see different
        // commits. Don't stamp data read in a caller-owned transaction that may
        // include uncommitted changes. Idle reads need only the watermark.
        let rollup_revision = if owned_read
            && entries
                .iter()
                .any(|entry| entry.is_none_or(|entry| entry.snapshot.watermark != watermark))
        {
            Some(rollup_revision(conn)?)
        } else {
            None
        };
        Ok(Self {
            watermark,
            rollup_revision,
        })
    }
}

/// Changes whenever another connection commits or this one folds events.
fn rollup_revision(conn: &TrackedConnection) -> rusqlite::Result<(i64, u64)> {
    let external = conn
        .prepare_cached("PRAGMA main.data_version")?
        .query_row([], |row| row.get(0))?;
    Ok((external, conn.compression_fold_revision()))
}

/// Whether a caller may queue to get the shared connection back.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SharedWait {
    Queue,
    Never,
}

impl SharedWait {
    #[track_caller]
    fn lock(self, db: &crate::db::DbMutex) -> Option<crate::db::DbGuard<'_>> {
        match self {
            Self::Queue => db.lock().ok(),
            Self::Never => db.try_lock().ok(),
        }
    }
}

#[derive(Debug, Default)]
struct CompressionAggregateCacheInner {
    connection_identity: Option<usize>,
    projects: HashMap<ProjectAggregateKey, CachedAggregate>,
    sessions: HashMap<SessionAggregateKey, CachedAggregate>,
}

/// Process-local compression totals backed by the durable event table.
///
/// Status reads validate entries with the table's maximum row id, an indexed
/// lookup that detects writes from other AFT processes. Refreshes can add just
/// the new raw rows to a warm total when retention has not changed its rollups.
/// Successful local inserts can advance warm entries directly while the caller
/// still owns the database connection mutex.
#[derive(Debug, Default)]
pub struct CompressionAggregateCache {
    inner: Mutex<CompressionAggregateCacheInner>,
    refreshing: Mutex<std::collections::HashSet<(usize, SessionAggregateKey)>>,
    /// Background refreshes run one at a time: each session asks for its own,
    /// and the first one's project total then serves the others.
    one_refresh: Mutex<()>,
    epoch: AtomicU64,
    #[cfg(any(test, feature = "test-support"))]
    aggregate_scan_count: AtomicUsize,
}

impl CompressionAggregateCache {
    pub fn aggregates_for_session(
        &self,
        conn: &TrackedConnection,
        harness: &str,
        project_key: &str,
        session_id: &str,
    ) -> rusqlite::Result<(CompressionAggregate, CompressionAggregate)> {
        let epoch = self.epoch.load(std::sync::atomic::Ordering::Acquire);
        self.aggregates_for_session_at_epoch(conn, harness, project_key, session_id, epoch)
    }

    fn aggregates_for_session_at_epoch(
        &self,
        conn: &TrackedConnection,
        harness: &str,
        project_key: &str,
        session_id: &str,
        epoch: u64,
    ) -> rusqlite::Result<(CompressionAggregate, CompressionAggregate)> {
        // Keep the watermark and both aggregates in one SQLite read snapshot:
        // another process may insert or roll up events between statements.
        let read = conn
            .is_autocommit()
            .then(|| conn.unchecked_transaction())
            .transpose()?;
        let watermark = compression_event_watermark(conn)?;
        let session_key = SessionAggregateKey::new(harness, project_key, session_id);
        let project_key = session_key.project.clone();
        let [cached_project, cached_session] = self.entries_at_epoch(conn, &session_key, epoch)?;
        let snapshot = AggregateSnapshot::for_cache(
            conn,
            watermark,
            read.is_some(),
            [cached_project, cached_session],
        )?;
        // Do not hold the cache mutex during SQL: a busy-connection status
        // reader must be able to serve the last exact values immediately.
        let project = match current_aggregate(
            conn,
            cached_project,
            &project_key,
            None,
            snapshot,
            AggregateRead::IncludeNewRows,
        )? {
            Some(project) => project,
            None => {
                self.note_aggregate_scan();
                read_aggregate(conn, &project_key, None, snapshot)?
            }
        };
        let session = match current_aggregate(
            conn,
            cached_session,
            &project_key,
            Some(session_id),
            snapshot,
            AggregateRead::IncludeNewRows,
        )? {
            Some(session) => session,
            None => {
                self.note_aggregate_scan();
                read_aggregate(conn, &project_key, Some(session_id), snapshot)?
            }
        };
        if let Some(read) = read {
            read.commit()?;
        }
        self.store_entries(conn, session_key, epoch, [project, session]);
        Ok((project.aggregate, session.aggregate))
    }

    fn entries_at_epoch(
        &self,
        conn: &Connection,
        key: &SessionAggregateKey,
        epoch: u64,
    ) -> rusqlite::Result<[Option<CachedAggregate>; 2]> {
        let mut inner = self.inner.lock();
        if self.epoch.load(std::sync::atomic::Ordering::Acquire) != epoch {
            return Err(rusqlite::Error::InvalidQuery);
        }
        reset_for_connection_change(&mut inner, conn);
        Ok([
            inner.projects.get(&key.project).copied(),
            inner.sessions.get(key).copied(),
        ])
    }

    fn store_entries(
        &self,
        conn: &Connection,
        key: SessionAggregateKey,
        epoch: u64,
        [project, session]: [CachedAggregate; 2],
    ) {
        let mut inner = self.inner.lock();
        if inner.connection_identity == Some(std::ptr::from_ref::<Connection>(conn) as usize)
            && self.epoch.load(std::sync::atomic::Ordering::Acquire) == epoch
        {
            inner.projects.insert(key.project.clone(), project);
            inner.sessions.insert(key, session);
        }
    }

    /// Exact totals for a status request that already holds the connection.
    /// Totals that are cold or out of date are summed after releasing it.
    /// `None` means they could only be summed on the shared connection, and
    /// another caller has it.
    pub fn aggregates_for_status(
        &self,
        db: &crate::db::DbMutex,
        conn: crate::db::DbGuard<'_>,
        harness: &str,
        project_key: &str,
        session_id: &str,
    ) -> rusqlite::Result<Option<(CompressionAggregate, CompressionAggregate)>> {
        let epoch = self.epoch.load(std::sync::atomic::Ordering::Acquire);
        if let Some(totals) = self.validated_for_status(&conn, harness, project_key, session_id)? {
            return Ok(Some(totals));
        }
        let key = SessionAggregateKey::new(harness, project_key, session_id);
        self.sum_beside_shared_connection(db, conn, &key, epoch, SharedWait::Never, || {})
    }

    /// Bring one key's totals up to date without holding the shared connection
    /// while SQLite reads event history.
    ///
    /// The sums run on a separate read-only connection, inside one read
    /// transaction, so both describe the same instant however long they take.
    /// `conn` is held only to copy the cached totals. The shared connection is
    /// then taken once more, briefly, to add the few events committed while the
    /// sums ran and to store the result, so that the next insert on it can
    /// extend the totals. If `wait` forbids queueing for that, the sums are
    /// returned without being stored. `during_sum` runs once the read
    /// transaction has fixed its snapshot.
    fn sum_beside_shared_connection(
        &self,
        db: &crate::db::DbMutex,
        conn: crate::db::DbGuard<'_>,
        key: &SessionAggregateKey,
        epoch: u64,
        wait: SharedWait,
        during_sum: impl FnOnce(),
    ) -> rusqlite::Result<Option<(CompressionAggregate, CompressionAggregate)>> {
        let sum_on_shared = |conn: &TrackedConnection| {
            self.aggregates_for_session_at_epoch(
                conn,
                &key.project.harness,
                &key.project.project_key,
                &key.session_id,
                epoch,
            )
            .map(Some)
        };
        let Some(path) = conn
            .path()
            .filter(|path| !path.is_empty())
            .map(std::path::PathBuf::from)
        else {
            // An in-memory database has no second connection.
            return sum_on_shared(&conn);
        };
        let [cached_project, cached_session] = self.entries_at_epoch(&conn, key, epoch)?;
        // Read before the separate snapshot begins. An event folded while the
        // sums run then has a later revision, so the next reader checks it.
        let revision = rollup_revision(&conn)?;
        drop(conn);

        let Ok(history) = crate::db::open_readonly(&path) else {
            return match wait.lock(db) {
                Some(conn) => sum_on_shared(&conn),
                None => Ok(None),
            };
        };
        let read = history.unchecked_transaction()?;
        // No revision: the cached one belongs to the shared connection, so the
        // folded counts must be compared here.
        let snapshot = AggregateSnapshot {
            watermark: compression_event_watermark(&history)?,
            rollup_revision: None,
        };
        during_sum();
        let sum = |cached, session| -> rusqlite::Result<CachedAggregate> {
            let mut summed = match current_aggregate(
                &history,
                cached,
                &key.project,
                session,
                snapshot,
                AggregateRead::IncludeNewRows,
            )? {
                Some(current) => current,
                None => {
                    self.note_aggregate_scan();
                    read_aggregate(&history, &key.project, session, snapshot)?
                }
            };
            summed.snapshot.rollup_revision.get_or_insert(revision);
            Ok(summed)
        };
        let summed = [
            sum(cached_project, None)?,
            sum(cached_session, Some(&key.session_id))?,
        ];
        read.commit()?;
        drop(history);

        let Some(conn) = wait.lock(db) else {
            return Ok(Some((summed[0].aggregate, summed[1].aggregate)));
        };
        let (latest, caught_up) = self.catch_up(&conn, key, epoch, summed)?;
        self.store_entries(&conn, key.clone(), epoch, latest);
        // Report two totals from the same instant, even if only one caught up.
        let [project, session] = if caught_up { latest } else { summed };
        Ok(Some((project.aggregate, session.aggregate)))
    }

    /// Add the events committed since `summed` was read. Totals that would
    /// need another full sum, because one of those events was folded already,
    /// stay as they were at their own snapshot; the next status read sees that
    /// they are out of date and asks for a new refresh. The flag says whether
    /// both totals now include every committed event.
    fn catch_up(
        &self,
        conn: &TrackedConnection,
        key: &SessionAggregateKey,
        epoch: u64,
        summed: [CachedAggregate; 2],
    ) -> rusqlite::Result<([CachedAggregate; 2], bool)> {
        let read = conn
            .is_autocommit()
            .then(|| conn.unchecked_transaction())
            .transpose()?;
        let watermark = compression_event_watermark(conn)?;
        // Sessions share their project's entry, so another refresh may have
        // stored a newer project total meanwhile. Never go back from it.
        let cached = self.entries_at_epoch(conn, key, epoch)?;
        let newest = |summed: CachedAggregate, cached: Option<CachedAggregate>| {
            cached
                .filter(|cached| {
                    (summed.snapshot.watermark + 1..=watermark).contains(&cached.snapshot.watermark)
                })
                .unwrap_or(summed)
        };
        let project = newest(summed[0], cached[0]);
        let session = newest(summed[1], cached[1]);
        let snapshot = AggregateSnapshot::for_cache(
            conn,
            watermark,
            read.is_some(),
            [Some(project), Some(session)],
        )?;
        let advance = |entry, session| {
            current_aggregate(
                conn,
                Some(entry),
                &key.project,
                session,
                snapshot,
                AggregateRead::IncludeNewRows,
            )
        };
        let current_project = advance(project, None)?;
        let current_session = advance(session, Some(&key.session_id))?;
        let caught_up = current_project.is_some() && current_session.is_some();
        if let Some(read) = read {
            read.commit()?;
        }
        let latest = [
            current_project.unwrap_or(project),
            current_session.unwrap_or(session),
        ];
        Ok((latest, caught_up))
    }

    /// Validate warm totals without reading historical event payloads. A
    /// cold or changed key is recomputed by `refresh_for_status`.
    pub fn validated_for_status(
        &self,
        conn: &TrackedConnection,
        harness: &str,
        project_key: &str,
        session_id: &str,
    ) -> rusqlite::Result<Option<(CompressionAggregate, CompressionAggregate)>> {
        let read = conn
            .is_autocommit()
            .then(|| conn.unchecked_transaction())
            .transpose()?;
        let watermark = compression_event_watermark(conn)?;
        let project_key = ProjectAggregateKey::new(harness, project_key);
        let session_key = SessionAggregateKey::new(harness, &project_key.project_key, session_id);
        let epoch = self.epoch.load(std::sync::atomic::Ordering::Acquire);
        let (project, session) = {
            let mut inner = self.inner.lock();
            reset_for_connection_change(&mut inner, conn);
            (
                inner.projects.get(&project_key).copied(),
                inner.sessions.get(&session_key).copied(),
            )
        };
        let snapshot =
            AggregateSnapshot::for_cache(conn, watermark, read.is_some(), [project, session])?;
        let project = current_aggregate(
            conn,
            project,
            &project_key,
            None,
            snapshot,
            AggregateRead::ValidateOnly,
        )?;
        let session = current_aggregate(
            conn,
            session,
            &project_key,
            Some(session_id),
            snapshot,
            AggregateRead::ValidateOnly,
        )?;
        if let Some(read) = read {
            read.commit()?;
        }
        let mut inner = self.inner.lock();
        if inner.connection_identity == Some(std::ptr::from_ref::<Connection>(conn) as usize)
            && self.epoch.load(std::sync::atomic::Ordering::Acquire) == epoch
        {
            if let Some(project) = project {
                inner.projects.insert(project_key, project);
            }
            if let Some(session) = session {
                inner.sessions.insert(session_key, session);
            }
        }
        Ok(project
            .zip(session)
            .map(|(project, session)| (project.aggregate, session.aggregate)))
    }

    pub fn refresh_for_status(
        self: &std::sync::Arc<Self>,
        db: std::sync::Arc<crate::db::DbMutex>,
        harness: String,
        project_key: String,
        session_id: String,
        notify: std::sync::Arc<dyn Fn() + Send + Sync>,
    ) {
        let key = (
            std::sync::Arc::as_ptr(&db) as usize,
            SessionAggregateKey::new(&harness, &project_key, &session_id),
        );
        if !self.refreshing.lock().insert(key.clone()) {
            return;
        }
        let own = std::sync::Arc::clone(self);
        let epoch = self.epoch.load(std::sync::atomic::Ordering::Acquire);
        let failure_key = key.clone();
        if std::thread::Builder::new()
            .name("aft-status-compression".into())
            .spawn(move || {
                let one_refresh = own.one_refresh.lock();
                let completed = db.lock().ok().is_some_and(|conn| {
                    own.sum_beside_shared_connection(
                        &db,
                        conn,
                        &key.1,
                        epoch,
                        SharedWait::Queue,
                        || {},
                    )
                    .is_ok_and(|totals| totals.is_some())
                });
                drop(one_refresh);
                own.refreshing.lock().remove(&key);
                if completed {
                    notify();
                }
            })
            .is_err()
        {
            self.refreshing.lock().remove(&failure_key);
        }
    }

    /// The aggregates last computed for this key, without revalidating them
    /// against the table. `status` uses this when the shared connection is busy,
    /// because it answers from memory rather than waiting for the database.
    pub fn cached_for_session(
        &self,
        harness: &str,
        project_key: &str,
        session_id: &str,
    ) -> Option<(CompressionAggregate, CompressionAggregate)> {
        let project_key = ProjectAggregateKey::new(harness, project_key);
        let session_key = SessionAggregateKey::new(harness, &project_key.project_key, session_id);
        let inner = self.inner.lock();
        Some((
            inner.projects.get(&project_key)?.aggregate,
            inner.sessions.get(&session_key)?.aggregate,
        ))
    }

    /// Apply a row that was inserted successfully on `conn`.
    ///
    /// Only advance an adjacent row id: a gap can be an ignored duplicate, or
    /// an external event that retention folded before this call. Let refresh
    /// reconcile gaps from a SQLite snapshot instead of trusting the raw table
    /// to still contain every intervening event.
    pub fn record_successful_insert(
        &self,
        conn: &Connection,
        row: &CompressionEventRow<'_>,
        inserted_row_id: i64,
    ) {
        let previous_watermark = inserted_row_id - 1;
        let project_key = ProjectAggregateKey::new(row.harness, row.project_key);
        let session_key = row
            .session_id
            .map(|session_id| SessionAggregateKey::new(row.harness, row.project_key, session_id));
        let mut inner = self.inner.lock();
        reset_for_connection_change(&mut inner, conn);

        for (key, cached) in &mut inner.projects {
            if cached.snapshot.watermark != previous_watermark {
                continue;
            }
            if key == &project_key {
                cached.aggregate.add_event(row);
            }
            cached.snapshot.watermark = inserted_row_id;
        }
        for (key, cached) in &mut inner.sessions {
            if cached.snapshot.watermark != previous_watermark {
                continue;
            }
            if session_key.as_ref() == Some(key) {
                cached.aggregate.add_event(row);
            }
            cached.snapshot.watermark = inserted_row_id;
        }
    }

    pub fn clear(&self) {
        self.epoch.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        *self.inner.lock() = CompressionAggregateCacheInner::default();
    }

    #[cfg(test)]
    fn aggregate_scan_count_for_test(&self) -> usize {
        self.aggregate_scan_count.load(Ordering::Relaxed)
    }

    #[cfg(any(test, feature = "test-support"))]
    fn note_aggregate_scan(&self) {
        self.aggregate_scan_count.fetch_add(1, Ordering::Relaxed);
    }

    #[cfg(not(any(test, feature = "test-support")))]
    fn note_aggregate_scan(&self) {}
}

/// Insert one event and return its row id. Duplicate identities are ignored and
/// return `None`, allowing in-process aggregates to advance only for durable rows.
pub fn insert_compression_event(
    conn: &Connection,
    row: &CompressionEventRow<'_>,
) -> rusqlite::Result<Option<i64>> {
    let inserted = conn.execute(
        r#"
        INSERT OR IGNORE INTO compression_events (
            harness, session_id, project_key, tool, task_id, compressor,
            original_bytes, compressed_bytes, original_tokens, compressed_tokens, created_at
        )
        VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
        "#,
        params![
            row.harness,
            row.session_id,
            row.project_key,
            row.tool,
            row.task_id,
            row.compressor,
            row.original_bytes,
            row.compressed_bytes,
            row.original_tokens,
            row.compressed_tokens,
            row.created_at,
        ],
    )?;
    Ok((inserted > 0).then(|| conn.last_insert_rowid()))
}

pub fn aggregate_for_project(
    conn: &Connection,
    harness: &str,
    project_key: &str,
) -> rusqlite::Result<CompressionAggregate> {
    Ok(read_aggregate(
        conn,
        &ProjectAggregateKey::new(harness, project_key),
        None,
        AggregateSnapshot::default(),
    )?
    .aggregate)
}

pub fn aggregate_for_session(
    conn: &Connection,
    harness: &str,
    project_key: &str,
    session_id: &str,
) -> rusqlite::Result<CompressionAggregate> {
    Ok(read_aggregate(
        conn,
        &ProjectAggregateKey::new(harness, project_key),
        Some(session_id),
        AggregateSnapshot::default(),
    )?
    .aggregate)
}

macro_rules! project_aggregate_sql {
    ($index:literal) => {
        concat!(
            "
    SELECT SUM(events), SUM(original), SUM(compressed), SUM(folded) FROM (
        SELECT COUNT(*) AS events, COALESCE(SUM(original_tokens), 0) AS original,
               COALESCE(SUM(compressed_tokens), 0) AS compressed, 0 AS folded
        FROM compression_events INDEXED BY ",
            $index,
            "
        WHERE harness = ?1 AND project_key = ?2
        UNION ALL
        SELECT events, original_tokens, compressed_tokens, events
        FROM compression_event_rollups WHERE harness = ?1 AND project_key = ?2
    )"
        )
    };
}

macro_rules! session_aggregate_sql {
    ($index:literal) => {
        concat!(
            "
    SELECT SUM(events), SUM(original), SUM(compressed), SUM(folded) FROM (
        SELECT COUNT(*) AS events, COALESCE(SUM(original_tokens), 0) AS original,
               COALESCE(SUM(compressed_tokens), 0) AS compressed, 0 AS folded
        FROM compression_events INDEXED BY ",
            $index,
            "
        WHERE harness = ?1 AND project_key = ?2 AND session_id = ?3
        UNION ALL
        SELECT events, original_tokens, compressed_tokens, events
        FROM compression_event_rollups
        WHERE harness = ?1 AND project_key = ?2 AND session_is_null = 0 AND session_id = ?3
    )"
        )
    };
}

const PROJECT_AGGREGATE_SQL: &str = project_aggregate_sql!("idx_compression_totals");
const SESSION_AGGREGATE_SQL: &str = session_aggregate_sql!("idx_compression_totals");
// For a store whose covering index is not built yet; see `totals_index`.
const PROJECT_AGGREGATE_UNCOVERED_SQL: &str = project_aggregate_sql!("idx_compression_project_key");
const SESSION_AGGREGATE_UNCOVERED_SQL: &str = session_aggregate_sql!("idx_compression_session");

fn read_aggregate(
    conn: &Connection,
    key: &ProjectAggregateKey,
    session: Option<&str>,
    snapshot: AggregateSnapshot,
) -> rusqlite::Result<CachedAggregate> {
    let read = |row: &rusqlite::Row<'_>| {
        Ok(CachedAggregate {
            aggregate: read_aggregate_row(row)?,
            rolled_up_events: row.get(3)?,
            snapshot,
        })
    };
    let covered = totals_index::exists(conn)?;
    // Without statistics the planner can prefer the project index, visiting
    // every session in the project instead of just the requested session.
    if let Some(session) = session {
        let sql = if covered {
            SESSION_AGGREGATE_SQL
        } else {
            SESSION_AGGREGATE_UNCOVERED_SQL
        };
        conn.prepare_cached(sql)?
            .query_row(params![key.harness, key.project_key, session], read)
    } else {
        let sql = if covered {
            PROJECT_AGGREGATE_SQL
        } else {
            PROJECT_AGGREGATE_UNCOVERED_SQL
        };
        conn.prepare_cached(sql)?
            .query_row(params![key.harness, key.project_key], read)
    }
}

fn read_aggregate_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<CompressionAggregate> {
    Ok(CompressionAggregate {
        events: row.get::<_, i64>(0)? as u64,
        original_tokens: row.get::<_, i64>(1)? as u64,
        compressed_tokens: row.get::<_, i64>(2)? as u64,
    })
}

const PROJECT_RAW_ADVANCED_SQL: &str = "SELECT EXISTS (
    SELECT 1 FROM compression_events INDEXED BY idx_compression_project_key
    WHERE harness = ?1 AND project_key = ?2 AND id > ?3
)";
const SESSION_RAW_ADVANCED_SQL: &str = "SELECT EXISTS (
    SELECT 1 FROM compression_events INDEXED BY idx_compression_session
    WHERE harness = ?1 AND project_key = ?2 AND id > ?3 AND session_id = ?4
)";

const PROJECT_RAW_DELTA_SQL: &str = "
    SELECT COUNT(*), COALESCE(SUM(original_tokens), 0), COALESCE(SUM(compressed_tokens), 0)
    FROM compression_events INDEXED BY idx_compression_project_key
    WHERE harness = ?1 AND project_key = ?2 AND id > ?3";
const SESSION_RAW_DELTA_SQL: &str = "
    SELECT COUNT(*), COALESCE(SUM(original_tokens), 0), COALESCE(SUM(compressed_tokens), 0)
    FROM compression_events INDEXED BY idx_compression_session
    WHERE harness = ?1 AND project_key = ?2 AND id > ?3 AND session_id = ?4";

const PROJECT_FOLDED_COUNT_SQL: &str = "SELECT COALESCE(SUM(events), 0)
    FROM compression_event_rollups WHERE harness = ?1 AND project_key = ?2";
const SESSION_FOLDED_COUNT_SQL: &str =
    "SELECT COALESCE((SELECT events FROM compression_event_rollups
    WHERE harness = ?1 AND project_key = ?2 AND session_is_null = 0 AND session_id = ?3), 0)";

#[derive(PartialEq, Eq)]
enum AggregateRead {
    ValidateOnly,
    IncludeNewRows,
}

fn current_aggregate(
    conn: &Connection,
    cached: Option<CachedAggregate>,
    key: &ProjectAggregateKey,
    session: Option<&str>,
    snapshot: AggregateSnapshot,
    mode: AggregateRead,
) -> rusqlite::Result<Option<CachedAggregate>> {
    let Some(cached) = cached else {
        return Ok(None);
    };
    let previous_watermark = cached.snapshot.watermark;
    if previous_watermark == snapshot.watermark {
        return Ok(Some(cached));
    }
    if previous_watermark > snapshot.watermark {
        return Ok(None);
    }
    let tail_params = params![key.harness, key.project_key, previous_watermark];
    if mode == AggregateRead::ValidateOnly {
        let read_bool = |row: &rusqlite::Row<'_>| row.get::<_, bool>(0);
        let raw_advanced = if let Some(session) = session {
            conn.prepare_cached(SESSION_RAW_ADVANCED_SQL)?.query_row(
                params![key.harness, key.project_key, previous_watermark, session],
                read_bool,
            )?
        } else {
            conn.prepare_cached(PROJECT_RAW_ADVANCED_SQL)?
                .query_row(tail_params, read_bool)?
        };
        if raw_advanced {
            return Ok(None);
        }
    }
    // Retention can fold a backdated event before the reader sees it. If any
    // connection could have folded rows, check the exact folded count before
    // trusting the raw tail. The project query visits every rolled-up session.
    if snapshot.rollup_revision.is_none()
        || snapshot.rollup_revision != cached.snapshot.rollup_revision
    {
        let folded = if let Some(session) = session {
            conn.prepare_cached(SESSION_FOLDED_COUNT_SQL)?
                .query_row(params![key.harness, key.project_key, session], |row| {
                    row.get::<_, i64>(0)
                })?
        } else {
            conn.prepare_cached(PROJECT_FOLDED_COUNT_SQL)?
                .query_row(params![key.harness, key.project_key], |row| {
                    row.get::<_, i64>(0)
                })?
        };
        if folded != cached.rolled_up_events {
            return Ok(None);
        }
    }
    let mut next = CachedAggregate { snapshot, ..cached };
    if mode == AggregateRead::IncludeNewRows {
        let delta = if let Some(session) = session {
            conn.prepare_cached(SESSION_RAW_DELTA_SQL)?.query_row(
                params![key.harness, key.project_key, previous_watermark, session],
                read_aggregate_row,
            )?
        } else {
            conn.prepare_cached(PROJECT_RAW_DELTA_SQL)?
                .query_row(tail_params, read_aggregate_row)?
        };
        next.aggregate.add_totals(delta);
    }
    Ok(Some(next))
}

fn reset_for_connection_change(inner: &mut CompressionAggregateCacheInner, conn: &Connection) {
    let identity = conn as *const Connection as usize;
    if inner.connection_identity != Some(identity) {
        *inner = CompressionAggregateCacheInner {
            connection_identity: Some(identity),
            ..CompressionAggregateCacheInner::default()
        };
    }
}

fn compression_event_watermark(conn: &Connection) -> rusqlite::Result<i64> {
    conn.query_row(
        "SELECT COALESCE(MAX(id), 0) FROM compression_events",
        [],
        |row| row.get(0),
    )
}

/// Raw history is kept for thirty days; lifetime counters survive in rollups.
pub const RETENTION_AGE_MS: i64 = 30 * 24 * 60 * 60 * 1000;
const RETENTION_BATCH: i64 = 500;
// Production selects, stats, and mutates at most 250 rows per transaction;
// filesystem checks still run after releasing the shared database mutex.
pub const BASH_TASK_STEADY_STATE_ROWS: usize = 250;
#[rustfmt::skip]
test_support_visibility! {
const RETENTION_LOCK_BUDGET_MICROS: u128 = 100_000;
}
#[rustfmt::skip]
test_support_visibility! {
// A representative one-row retention sweep measured 7 ms in the mutation lock
// (and under 1 ms in each count/selection lock). Allow 10 ms for that contention,
// still well below the 100 ms maximum hold for a retention transaction.
const RETENTION_COUNT_LOCK_RETRY_BUDGET_MICROS: u128 = 10_000;
}
// A retention transaction keeps retrying for this long while another process
// holds the write lock, releasing the shared connection mutex between attempts.
const RETENTION_MUTATION_BUSY_WAIT: std::time::Duration = std::time::Duration::from_millis(50);
// The count budget above is deliberately short, so losing the mutex to a
// request or to the write-ledger fold (started on the same tick) is routine.
// Retry a skipped sweep or a full compression batch sooner than a minute.
const RETENTION_RETRY: std::time::Duration = std::time::Duration::from_secs(5);
// Consecutive skipped sweeps (about five minutes of retries) after which
// retention reports itself starved at WARN, once per streak.
const RETENTION_STARVATION_WARN_SKIPS: u64 = 60;

static RETENTION_SKIPS_TOTAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static RETENTION_CONSECUTIVE_SKIPS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Sweeps skipped because their opening count could not get the connection
/// mutex: `(total since process start, current consecutive streak)`.
pub fn retention_sweep_skip_counts() -> (u64, u64) {
    use std::sync::atomic::Ordering;
    (
        RETENTION_SKIPS_TOTAL.load(Ordering::Relaxed),
        RETENTION_CONSECUTIVE_SKIPS.load(Ordering::Relaxed),
    )
}

/// Earliest time the next retention sweep may start.
fn retention_next_due() -> &'static Mutex<Option<std::time::Instant>> {
    static NEXT_DUE: std::sync::OnceLock<Mutex<Option<std::time::Instant>>> =
        std::sync::OnceLock::new();
    NEXT_DUE.get_or_init(|| Mutex::new(None))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetentionSweepSkipReason {
    OpeningCountLockBudgetExhausted,
    ClosingCountLockBudgetExhausted,
}

impl RetentionSweepSkipReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OpeningCountLockBudgetExhausted => "opening_count_lock_budget_exhausted",
            Self::ClosingCountLockBudgetExhausted => "closing_count_lock_budget_exhausted",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetentionSweepSkip {
    pub reason: RetentionSweepSkipReason,
    pub attempts: usize,
    pub waited_micros: u128,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetentionSweepOutcome {
    Completed(RetentionSweep),
    Skipped(RetentionSweepSkip),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetentionTick {
    pub bash_tasks: crate::db::bash_tasks::TerminalRowsPrune,
    pub compression_events_removed: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetentionPhaseTimings {
    pub selection_lock_micros: u128,
    pub stat_micros: u128,
    pub task_delete_micros: u128,
    pub event_prune_micros: u128,
    pub commit_micros: u128,
    pub mutation_lock_micros: u128,
}

impl RetentionPhaseTimings {
    pub fn total_lock_micros(self) -> u128 {
        self.selection_lock_micros
            .saturating_add(self.mutation_lock_micros)
    }

    pub fn worst_lock_micros(self) -> u128 {
        self.selection_lock_micros.max(self.mutation_lock_micros)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetentionPass {
    pub tick: RetentionTick,
    pub timings: RetentionPhaseTimings,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetentionSweep {
    pub initial_eligible_rows: usize,
    pub remaining_eligible_rows: Option<usize>,
    pub count_skip: Option<RetentionSweepSkip>,
    pub row_ceiling: usize,
    pub passes: usize,
    pub bash_tasks_removed: usize,
    pub compression_events_removed: usize,
    pub last_compression_batch_full: bool,
    pub worst_count_lock_micros: u128,
    pub worst_selection_lock_micros: u128,
    pub worst_mutation_lock_micros: u128,
    pub worst_lock_micros: u128,
    pub elapsed_micros: u128,
}

const RETENTION_CANDIDATES: &str = "
    SELECT id, created_at, harness, project_key, session_id, original_tokens, compressed_tokens,
           task_id IS NOT NULL AND EXISTS (
               SELECT 1 FROM bash_tasks b
               WHERE b.harness = e.harness AND b.session_id IS e.session_id AND b.task_id = e.task_id
                 AND b.status NOT IN ('completed', 'failed', 'killed', 'timed_out', 'fate_unknown')
           )
    FROM compression_events e
    WHERE (created_at, id) > (?1, ?2) AND created_at < ?3
    ORDER BY created_at, id LIMIT ?4";

const OLD_COMPRESSION_EVENT_EXISTS: &str = "SELECT EXISTS (
    SELECT 1 FROM compression_events INDEXED BY idx_compression_created
    WHERE created_at < ?1 AND id <> ?2
)";

fn compression_retention_due(conn: &Connection, now_ms: i64) -> rusqlite::Result<bool> {
    let watermark = compression_event_watermark(conn)?;
    conn.prepare_cached(OLD_COMPRESSION_EVENT_EXISTS)?
        .query_row(
            params![now_ms.saturating_sub(RETENTION_AGE_MS), watermark],
            |row| row.get(0),
        )
}

/// Fold and remove at most 500 old events in one atomic transaction.
///
/// The cursor bounds rows examined as well as rows deleted, so long-running
/// tasks cannot make every sweep rescan the same protected history. It wraps
/// after the last old row. The highest event ID stays raw to preserve the warm
/// aggregate cache's insertion watermark. Live tasks retain their identities
/// because they can still emit compression events; completed history outside
/// the retention window no longer participates in duplicate suppression.
pub fn prune_compression_events(
    conn: &mut TrackedConnection,
    now_ms: i64,
) -> rusqlite::Result<usize> {
    use rusqlite::TransactionBehavior;
    if !compression_retention_due(conn, now_ms)? {
        return Ok(0);
    }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let deleted = prune_compression_events_in_transaction(&tx, now_ms)?;
    let commit = tx.commit();
    conn.note_compression_folds(deleted);
    commit?;
    Ok(deleted)
}

fn prune_compression_events_in_transaction(
    conn: &Connection,
    now_ms: i64,
) -> rusqlite::Result<usize> {
    use rusqlite::OptionalExtension;
    if !compression_retention_due(conn, now_ms)? {
        return Ok(0);
    }
    let (created_at, event_id) = conn
        .query_row(
            "SELECT created_at, event_id FROM compression_retention_cursor WHERE singleton = 1",
            [],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
        )
        .optional()?
        .unwrap_or((i64::MIN, 0));
    let max_id = compression_event_watermark(conn)?;
    let candidates = conn
        .prepare(RETENTION_CANDIDATES)?
        .query_map(
            params![
                created_at,
                event_id,
                now_ms.saturating_sub(RETENTION_AGE_MS),
                RETENTION_BATCH
            ],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, i64>(5)?,
                    row.get::<_, i64>(6)?,
                    row.get::<_, bool>(7)?,
                ))
            },
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut folded: HashMap<(String, String, Option<String>), (i64, i64, i64)> = HashMap::new();
    let mut deleted = 0;
    // One compiled statement for the batch instead of one per pruned row.
    let mut delete = conn.prepare_cached("DELETE FROM compression_events WHERE id = ?1")?;
    for (id, _, harness, project, session, original, compressed, live) in &candidates {
        if *live || *id == max_id {
            continue;
        }
        let totals = folded
            .entry((harness.clone(), project.clone(), session.clone()))
            .or_default();
        totals.0 += 1;
        totals.1 += original;
        totals.2 += compressed;
        deleted += delete.execute([id])?;
    }
    for ((harness, project, session), (events, original, compressed)) in folded {
        conn.execute(
            "INSERT INTO compression_event_rollups
             (harness, project_key, session_is_null, session_id, events, original_tokens, compressed_tokens)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(harness, project_key, session_is_null, session_id) DO UPDATE SET
               events = events + excluded.events,
               original_tokens = original_tokens + excluded.original_tokens,
               compressed_tokens = compressed_tokens + excluded.compressed_tokens",
            params![harness, project, session.is_none(), session.unwrap_or_default(), events, original, compressed],
        )?;
    }
    let (next_created, next_id) = candidates
        .last()
        .map(|row| (row.1, row.0))
        .unwrap_or((i64::MIN, 0));
    if (next_created, next_id) == (created_at, event_id) {
        return Ok(deleted);
    }
    conn.execute(
        "INSERT INTO compression_retention_cursor VALUES (1, ?1, ?2)
         ON CONFLICT(singleton) DO UPDATE SET created_at = excluded.created_at, event_id = excluded.event_id",
        params![next_created, next_id],
    )?;
    Ok(deleted)
}

pub fn prune_retention_tick(
    conn: &mut TrackedConnection,
    now_ms: i64,
    hooks: crate::db::bash_tasks::RetentionHooks,
) -> rusqlite::Result<RetentionTick> {
    let plan = crate::db::bash_tasks::select_terminal_prune_candidates(conn, now_ms, 500)?;
    let prepared = crate::db::bash_tasks::prepare_terminal_prune(plan, hooks, |_| false);
    apply_prepared_retention_tick(conn, now_ms, prepared)
}

struct RetentionMutation {
    tick: RetentionTick,
    task_delete_micros: u128,
    event_prune_micros: u128,
    commit_micros: u128,
}

fn apply_prepared_retention_tick(
    conn: &mut TrackedConnection,
    now_ms: i64,
    prepared: crate::db::bash_tasks::PreparedTerminalPrune,
) -> rusqlite::Result<RetentionTick> {
    apply_prepared_retention_tick_timed(conn, now_ms, prepared).map(|mutation| mutation.tick)
}

fn apply_prepared_retention_tick_timed(
    conn: &mut TrackedConnection,
    now_ms: i64,
    prepared: crate::db::bash_tasks::PreparedTerminalPrune,
) -> rusqlite::Result<RetentionMutation> {
    use rusqlite::TransactionBehavior;
    use std::time::Instant;

    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    // Task rows go first so the event pass in this transaction observes their
    // final liveness, while the commit publishes both retention decisions at once.
    let task_delete_started = Instant::now();
    let bash_tasks = crate::db::bash_tasks::delete_prepared_terminal_rows(&tx, prepared)?;
    let task_delete_micros = task_delete_started.elapsed().as_micros();
    let event_prune_started = Instant::now();
    let compression_events_removed = prune_compression_events_in_transaction(&tx, now_ms)?;
    crate::db::rich_ui::prune_presets(&tx, now_ms)?;
    let event_prune_micros = event_prune_started.elapsed().as_micros();
    let commit_started = Instant::now();
    let commit = tx.commit();
    conn.note_compression_folds(compression_events_removed);
    commit?;
    let commit_micros = commit_started.elapsed().as_micros();
    Ok(RetentionMutation {
        tick: RetentionTick {
            bash_tasks,
            compression_events_removed,
        },
        task_delete_micros,
        event_prune_micros,
        commit_micros,
    })
}

#[derive(Clone)]
pub struct RetentionGuard {
    pub hooks: crate::db::bash_tasks::RetentionHooks,
    pub has_active_watch: Option<std::sync::Arc<dyn Fn(&str) -> bool + Send + Sync>>,
}

pub fn prune_retention_once_observed(
    db: &std::sync::Arc<crate::db::DbMutex>,
    now_ms: i64,
    guard: &RetentionGuard,
    observe_stat_phase: impl FnOnce(),
) -> Result<Option<RetentionPass>, String> {
    prune_retention_batch(
        db,
        now_ms,
        guard,
        BASH_TASK_STEADY_STATE_ROWS,
        observe_stat_phase,
    )
    .map(|pass| pass.map(|(pass, _, _)| pass))
}

fn prune_retention_batch(
    db: &std::sync::Arc<crate::db::DbMutex>,
    now_ms: i64,
    guard: &RetentionGuard,
    limit: usize,
    observe_stat_phase: impl FnOnce(),
) -> Result<Option<(RetentionPass, usize, bool)>, String> {
    use std::sync::TryLockError;
    use std::time::Instant;

    let selection_started = Instant::now();
    let (path, cursor, in_memory_plan, selection_lock_micros) = {
        let conn = match db.try_lock() {
            Ok(conn) => conn,
            Err(TryLockError::WouldBlock) => return Ok(None),
            Err(TryLockError::Poisoned(_)) => {
                return Err("retention database mutex poisoned".to_string())
            }
        };
        let path = conn.path().map(std::path::PathBuf::from);
        let cursor = conn.bash_task_retention_cursor;
        let plan = if path.is_none() {
            Some(
                crate::db::bash_tasks::select_terminal_prune_candidates_after(
                    &conn, now_ms, limit, cursor,
                )
                .map_err(|error| error.to_string())?,
            )
        } else {
            None
        };
        (path, cursor, plan, selection_started.elapsed().as_micros())
    };
    let plan = if let Some(plan) = in_memory_plan {
        plan
    } else {
        let conn = crate::db::open_readonly(path.as_deref().expect("checked database path"))
            .map_err(|error| error.to_string())?;
        crate::db::bash_tasks::select_terminal_prune_candidates_after(&conn, now_ms, limit, cursor)
            .map_err(|error| error.to_string())?
    };
    let next = plan.next;
    let examined = plan.examined;

    let stat_started = Instant::now();
    let mut prepared = crate::db::bash_tasks::prepare_terminal_prune_observed(
        plan,
        guard.hooks,
        |task_id| {
            guard
                .has_active_watch
                .as_ref()
                .is_none_or(|check| check(task_id))
        },
        observe_stat_phase,
    );
    crate::db::bash_tasks::cap_prepared_terminal_rows(&mut prepared, limit);
    let stat_micros = stat_started.elapsed().as_micros();

    let budget = crate::db::maintenance_busy_budget(RETENTION_MUTATION_BUSY_WAIT);
    // Time only the attempt that committed: pauses between busy attempts are
    // spent without the mutex and do not count against its hold budget.
    let mut mutation_lock_micros = 0;
    let mutation = match crate::db::maintenance_write(db, budget, |conn| {
        let attempt_started = Instant::now();
        let mutation = apply_prepared_retention_tick_timed(conn, now_ms, prepared.clone())?;
        // Even a kept batch advances the scan. A failed transaction leaves
        // the cursor alone; a concurrent sweep may already have advanced it.
        if conn.bash_task_retention_cursor == cursor {
            conn.bash_task_retention_cursor = next;
        }
        mutation_lock_micros = attempt_started.elapsed().as_micros();
        Ok(mutation)
    }) {
        Ok(mutation) => mutation,
        // Another thread holds the mutex, or another process held the write
        // lock for the whole budget: stop this sweep and let a later one retry.
        Err(
            crate::db::MaintenanceWriteError::MutexHeld | crate::db::MaintenanceWriteError::Busy(_),
        ) => return Ok(None),
        Err(crate::db::MaintenanceWriteError::Poisoned) => {
            return Err("retention database mutex poisoned".to_string())
        }
        Err(crate::db::MaintenanceWriteError::Failed(error)) => return Err(error.to_string()),
    };

    Ok(Some((
        RetentionPass {
            tick: mutation.tick,
            timings: RetentionPhaseTimings {
                selection_lock_micros,
                stat_micros,
                task_delete_micros: mutation.task_delete_micros,
                event_prune_micros: mutation.event_prune_micros,
                commit_micros: mutation.commit_micros,
                mutation_lock_micros,
            },
        },
        examined,
        next.is_some(),
    )))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetentionCountPhase {
    Opening,
    Closing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EligibleTerminalRows {
    Count {
        rows: usize,
        lock_micros: u128,
    },
    LockBudgetExhausted {
        attempts: usize,
        waited_micros: u128,
    },
}

enum RetentionCountLock<'a> {
    Acquired(crate::db::DbGuard<'a>),
    BudgetExhausted {
        attempts: usize,
        waited_micros: u128,
    },
}

fn try_retention_count_lock_observed<'a>(
    db: &'a std::sync::Arc<crate::db::DbMutex>,
    phase: RetentionCountPhase,
    observe_attempt: &mut impl FnMut(RetentionCountPhase, usize),
) -> Result<RetentionCountLock<'a>, String> {
    use std::sync::TryLockError;
    use std::time::Instant;

    let started = Instant::now();
    let budget = retention_count_lock_retry_budget();
    let mut attempts = 0usize;
    loop {
        attempts = attempts.saturating_add(1);
        observe_attempt(phase, attempts);
        match db.try_lock() {
            Ok(conn) => return Ok(RetentionCountLock::Acquired(conn)),
            Err(TryLockError::WouldBlock) => {}
            Err(TryLockError::Poisoned(_)) => {
                return Err("retention database mutex poisoned".to_string())
            }
        }
        // The budget is checked after a failed attempt, so a backoff sleep
        // that overshoots the budget on a busy machine still gets one more try
        // before the sweep reports exhaustion.
        let elapsed = started.elapsed();
        if elapsed >= budget {
            return Ok(RetentionCountLock::BudgetExhausted {
                attempts,
                waited_micros: elapsed.as_micros(),
            });
        }
        let backoff = std::time::Duration::from_micros((50 * attempts.min(4)) as u64);
        std::thread::sleep(backoff.min(budget - elapsed));
    }
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    pub static RETENTION_COUNT_LOCK_RETRY_BUDGET_OVERRIDE: std::cell::Cell<Option<std::time::Duration>> =
        const { std::cell::Cell::new(None) };
}

fn retention_count_lock_retry_budget() -> std::time::Duration {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(budget) = RETENTION_COUNT_LOCK_RETRY_BUDGET_OVERRIDE.with(std::cell::Cell::get) {
        return budget;
    }
    std::time::Duration::from_micros(RETENTION_COUNT_LOCK_RETRY_BUDGET_MICROS as u64)
}

fn eligible_terminal_rows(
    db: &std::sync::Arc<crate::db::DbMutex>,
    now_ms: i64,
) -> Result<EligibleTerminalRows, String> {
    eligible_terminal_rows_observed(db, now_ms, RetentionCountPhase::Opening, &mut |_, _| {})
}

fn eligible_terminal_rows_observed(
    db: &std::sync::Arc<crate::db::DbMutex>,
    now_ms: i64,
    phase: RetentionCountPhase,
    observe_attempt: &mut impl FnMut(RetentionCountPhase, usize),
) -> Result<EligibleTerminalRows, String> {
    use std::time::Instant;

    let conn = match try_retention_count_lock_observed(db, phase, observe_attempt)? {
        RetentionCountLock::Acquired(conn) => conn,
        RetentionCountLock::BudgetExhausted {
            attempts,
            waited_micros,
        } => {
            return Ok(EligibleTerminalRows::LockBudgetExhausted {
                attempts,
                waited_micros,
            })
        }
    };
    let lock_started = Instant::now();
    let path = conn.path().map(std::path::PathBuf::from);
    let rows_without_path = if path.is_none() {
        Some(
            crate::db::bash_tasks::terminal_rows_eligible_count(&conn, now_ms)
                .map_err(|error| error.to_string())?,
        )
    } else {
        None
    };
    drop(conn);
    let lock_micros = lock_started.elapsed().as_micros();
    let rows = if let Some(rows) = rows_without_path {
        rows
    } else {
        let conn = crate::db::open_readonly(path.as_deref().expect("checked database path"))
            .map_err(|error| error.to_string())?;
        crate::db::bash_tasks::terminal_rows_eligible_count(&conn, now_ms)
            .map_err(|error| error.to_string())?
    };
    Ok(EligibleTerminalRows::Count { rows, lock_micros })
}

type SharedDb = std::sync::Arc<crate::db::DbMutex>;

fn retention_db_key(db: &SharedDb) -> usize {
    std::sync::Arc::as_ptr(db) as usize
}

/// Last sweep skip reason per shared connection, keyed by the connection's
/// allocation address. Each entry holds a `Weak` to that allocation: while the
/// weak count is non-zero the allocator cannot hand the address to a new
/// connection, so a reopened database never inherits the previous
/// connection's skip reason. Entries whose connection was dropped are pruned
/// on every write so the map stays bounded by the live connections.
struct RetentionSkip {
    owner: std::sync::Weak<crate::db::DbMutex>,
    reason: RetentionSweepSkipReason,
}

fn retention_skip_reasons() -> &'static Mutex<HashMap<usize, RetentionSkip>> {
    static SKIPS: std::sync::OnceLock<Mutex<HashMap<usize, RetentionSkip>>> =
        std::sync::OnceLock::new();
    SKIPS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn record_retention_sweep_skip(db: &SharedDb, reason: Option<RetentionSweepSkipReason>) {
    let mut skips = retention_skips_pruned(retention_skip_reasons().lock());
    match reason {
        Some(reason) => {
            skips.insert(
                retention_db_key(db),
                RetentionSkip {
                    owner: std::sync::Arc::downgrade(db),
                    reason,
                },
            );
        }
        None => {
            skips.remove(&retention_db_key(db));
        }
    }
}

fn retention_skips_pruned(
    mut skips: parking_lot::MutexGuard<'static, HashMap<usize, RetentionSkip>>,
) -> parking_lot::MutexGuard<'static, HashMap<usize, RetentionSkip>> {
    skips.retain(|_, skip| skip.owner.strong_count() > 0);
    skips
}

pub fn last_retention_sweep_skip_reason(db: &SharedDb) -> Option<RetentionSweepSkipReason> {
    retention_skip_reasons()
        .lock()
        .get(&retention_db_key(db))
        .map(|skip| skip.reason)
}

/// Use a separate read-only connection when the shared connection has a database file path;
/// retry only up to the configured time budget for counting retention-eligible rows, and hold the
/// shared mutex only long enough to copy that path.
pub fn terminal_rows_eligible_count_nonblocking(
    db: &std::sync::Arc<crate::db::DbMutex>,
    now_ms: i64,
) -> Result<Option<usize>, String> {
    eligible_terminal_rows(db, now_ms).map(|count| match count {
        EligibleTerminalRows::Count { rows, .. } => Some(rows),
        EligibleTerminalRows::LockBudgetExhausted { .. } => None,
    })
}

fn retention_row_ceiling(eligible_rows: usize) -> usize {
    if eligible_rows > BASH_TASK_STEADY_STATE_ROWS {
        eligible_rows
    } else {
        BASH_TASK_STEADY_STATE_ROWS
    }
}

/// Drain a retention backlog through independently committed, bounded transactions.
/// Contention between batches stops the sweep so interactive work always wins the mutex.
pub fn prune_retention_sweep(
    db: &std::sync::Arc<crate::db::DbMutex>,
    now_ms: i64,
    guard: &RetentionGuard,
) -> Result<RetentionSweepOutcome, String> {
    prune_retention_sweep_observed(db, now_ms, guard, |_, _| {})
}

pub fn prune_retention_sweep_observed(
    db: &std::sync::Arc<crate::db::DbMutex>,
    now_ms: i64,
    guard: &RetentionGuard,
    mut observe_count_attempt: impl FnMut(RetentionCountPhase, usize),
) -> Result<RetentionSweepOutcome, String> {
    use std::time::Instant;

    let sweep_started = Instant::now();
    let (initial_eligible_rows, initial_count_lock_micros) = match eligible_terminal_rows_observed(
        db,
        now_ms,
        RetentionCountPhase::Opening,
        &mut observe_count_attempt,
    )? {
        EligibleTerminalRows::Count { rows, lock_micros } => (rows, lock_micros),
        EligibleTerminalRows::LockBudgetExhausted {
            attempts,
            waited_micros,
        } => {
            let skip = RetentionSweepSkip {
                reason: RetentionSweepSkipReason::OpeningCountLockBudgetExhausted,
                attempts,
                waited_micros,
            };
            record_retention_sweep_skip(db, Some(skip.reason));
            return Ok(RetentionSweepOutcome::Skipped(skip));
        }
    };
    let row_ceiling = retention_row_ceiling(initial_eligible_rows);
    let catch_up = initial_eligible_rows > BASH_TASK_STEADY_STATE_ROWS;
    let mut passes = 0usize;
    let mut bash_tasks_examined = 0usize;
    let mut bash_tasks_removed = 0usize;
    let mut compression_events_removed = 0usize;
    let mut last_compression_batch_full = false;
    let mut worst_count_lock_micros = initial_count_lock_micros;
    let mut worst_selection_lock_micros = 0u128;
    let mut worst_mutation_lock_micros = 0u128;
    let mut worst_lock_micros = initial_count_lock_micros;

    loop {
        let limit = (row_ceiling - bash_tasks_examined).min(BASH_TASK_STEADY_STATE_ROWS);
        let Some((pass, examined, more_candidates)) =
            prune_retention_batch(db, now_ms, guard, limit, || {})?
        else {
            break;
        };
        passes = passes.saturating_add(1);
        bash_tasks_examined += examined;
        bash_tasks_removed = bash_tasks_removed.saturating_add(pass.tick.bash_tasks.removed);
        compression_events_removed =
            compression_events_removed.saturating_add(pass.tick.compression_events_removed);
        last_compression_batch_full =
            pass.tick.compression_events_removed == RETENTION_BATCH as usize;
        worst_selection_lock_micros =
            worst_selection_lock_micros.max(pass.timings.selection_lock_micros);
        worst_mutation_lock_micros =
            worst_mutation_lock_micros.max(pass.timings.mutation_lock_micros);
        worst_lock_micros = worst_lock_micros.max(pass.timings.worst_lock_micros());

        if !catch_up || bash_tasks_examined >= row_ceiling || !more_candidates {
            break;
        }
        // A waiter that arrived during filesystem checks gets an acquisition
        // opportunity before retention starts the next bounded transaction.
        std::thread::yield_now();
    }

    let (remaining_eligible_rows, count_skip) = match eligible_terminal_rows_observed(
        db,
        now_ms,
        RetentionCountPhase::Closing,
        &mut observe_count_attempt,
    )? {
        EligibleTerminalRows::Count { rows, lock_micros } => {
            worst_count_lock_micros = worst_count_lock_micros.max(lock_micros);
            worst_lock_micros = worst_lock_micros.max(lock_micros);
            (Some(rows), None)
        }
        EligibleTerminalRows::LockBudgetExhausted {
            attempts,
            waited_micros,
        } => (
            None,
            Some(RetentionSweepSkip {
                reason: RetentionSweepSkipReason::ClosingCountLockBudgetExhausted,
                attempts,
                waited_micros,
            }),
        ),
    };
    record_retention_sweep_skip(db, count_skip.map(|skip| skip.reason));

    Ok(RetentionSweepOutcome::Completed(RetentionSweep {
        initial_eligible_rows,
        remaining_eligible_rows,
        count_skip,
        row_ceiling,
        passes,
        bash_tasks_removed,
        compression_events_removed,
        last_compression_batch_full,
        worst_count_lock_micros,
        worst_selection_lock_micros,
        worst_mutation_lock_micros,
        worst_lock_micros,
        elapsed_micros: sweep_started.elapsed().as_micros(),
    }))
}

/// Schedule bounded retention away from the daemon and standalone request loops.
/// A process can have only one sweep in flight and attempts at most once a
/// minute unless the last sweep was skipped or filled a compression batch.
pub fn maybe_spawn_retention(
    db: Option<std::sync::Arc<crate::db::DbMutex>>,
    guard: impl FnOnce() -> RetentionGuard,
) {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Instant, SystemTime, UNIX_EPOCH};
    static IN_FLIGHT: AtomicBool = AtomicBool::new(false);
    let Some(db) = db else {
        return;
    };
    let mut next_due = retention_next_due().lock();
    if next_due.is_some_and(|due| Instant::now() < due) || IN_FLIGHT.swap(true, Ordering::AcqRel) {
        return;
    }
    // Dropped with the worker, even if it panics: a flag left set would stop all
    // later runs, and the call ledger would grow without a limit.
    struct InFlight;
    impl Drop for InFlight {
        fn drop(&mut self) {
            IN_FLIGHT.store(false, Ordering::Release);
        }
    }
    let in_flight = InFlight;
    *next_due = Some(Instant::now() + crate::db::maintenance_interval());
    drop(next_due);
    let guard = guard();
    if let Err(error) = std::thread::Builder::new()
        .name("aft-retention".into())
        .spawn(move || {
            let _in_flight = in_flight;
            let wall = SystemTime::now();
            let now = wall
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis();
            let now_ms = i64::try_from(now).unwrap_or(i64::MAX);
            let pass = aft_base::clock_pass::Pass::CommandRows;
            let clock = db.storage_dir().map(|storage| aft_base::clock_pass::begin_age_pass(storage, pass, wall));
            let can_prune = clock.as_ref().is_none_or(|clock| clock.may_delete);
            let speech_age_allowed = clock.as_ref().is_some_and(|clock| clock.may_delete && clock.error.is_none());
            let mut first_error = clock.and_then(|clock| clock.error).map(|error| error.to_string());
            if can_prune && heavy_retention_due(&db, now_ms) {
                match prune_retention_sweep(&db, now_ms, &guard) {
                Ok(RetentionSweepOutcome::Completed(sweep)) => {
                    if first_error.is_none() && sweep.count_skip.is_none() && sweep.passes > 0 {
                        pass.succeeded(wall);
                    }
                    note_completed_sweep(&sweep, retention_next_due());
                }
                Ok(RetentionSweepOutcome::Skipped(skip)) => {
                    if note_skipped_sweep() {
                        crate::slog_warn!(
                            "bash task retention starved: {} consecutive sweeps could not get the database connection within retry_budget_us={}; last reason={} attempts={} waited_us={}",
                            RETENTION_STARVATION_WARN_SKIPS,
                            RETENTION_COUNT_LOCK_RETRY_BUDGET_MICROS,
                            skip.reason.as_str(),
                            skip.attempts,
                            skip.waited_micros
                        );
                    } else {
                        crate::slog_debug!(
                            "bash task retention skipped: reason={} attempts={} waited_us={} retry_budget_us={}",
                            skip.reason.as_str(),
                            skip.attempts,
                            skip.waited_micros,
                            RETENTION_COUNT_LOCK_RETRY_BUDGET_MICROS
                        );
                    }
                }
                    Err(error) => { first_error.get_or_insert(error); }
                }
            } else {
                record_retention_sweep_skip(&db, None);
                RETENTION_CONSECUTIVE_SKIPS.store(0, Ordering::Relaxed);
                if can_prune && first_error.is_none() { pass.succeeded(wall); }
            }
            if let Some(error) = first_error { pass.failed(error); }
            crate::db::gh_speech::retention::run_tick(&db, now_ms, speech_age_allowed);
            // These sweeps write, so they take the same short busy budget as the
            // other maintenance writes: under another process's write lock they
            // defer to the next run instead of holding the connection mutex for
            // the steady busy timeout, which would stall every request's reads.
            if run_write_chores(&db, i64::try_from(now).unwrap_or(i64::MAX))
                == LedgerBacklog::Remains
            {
                schedule_retention_retry(retention_next_due());
            }
            build_totals_index(&db);
        })
    {
        crate::slog_warn!("compression retention worker failed: {}", error);
    }
}

fn build_totals_index(db: &SharedDb) {
    let started = std::time::Instant::now();
    match totals_index::SCHEDULE.build_if_missing(db, started) {
        Ok(totals_index::Build::NotNeeded | totals_index::Build::Postponed) => {}
        Ok(outcome) => crate::slog_debug!(
            "compression totals index: outcome={outcome:?} elapsed_ms={}",
            started.elapsed().as_millis()
        ),
        Err(error) => crate::slog_warn!("compression totals index build failed: {error}"),
    }
}

/// How long one storage maintenance run may spend on expired call ledger rows
/// before the rest waits for the next run, a few seconds later.
const LEDGER_SWEEP_BUDGET: std::time::Duration = std::time::Duration::from_secs(10);

/// How long one step of a longer maintenance job waits for the database.
const MAINTENANCE_STEP_WAIT: std::time::Duration = std::time::Duration::from_secs(1);

/// Whether expired call ledger rows are left after a maintenance run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LedgerBacklog {
    Remains,
    None,
}

/// One bounded pass of the maintenance writes: the retention sweeps that
/// delete expired or excess rows, and the noted uses of saved policies.
pub(crate) fn run_write_chores(db: &crate::db::DbMutex, now_ms: i64) -> LedgerBacklog {
    let budget = crate::db::maintenance_busy_budget(RETENTION_MUTATION_BUSY_WAIT);
    use aft_base::clock_pass::Pass;
    let wall = std::time::UNIX_EPOCH
        .checked_add(std::time::Duration::from_millis(
            u64::try_from(now_ms).unwrap_or_default(),
        ))
        .unwrap_or(std::time::UNIX_EPOCH);
    let report = |pass: Pass, outcome: Result<bool, crate::db::MaintenanceWriteError>| {
        use crate::db::MaintenanceWriteError::*;
        match outcome {
            Ok(true) => pass.succeeded(wall),
            Ok(false) => {} // A budgeted sweep can resume without failing.
            // The next pass, a minute later, tries again. The time of the last
            // success in the health report shows it if that never works.
            Err(MutexHeld) => {
                crate::slog_debug!("{} maintenance deferred: connection busy", pass.name());
            }
            Err(Busy(error)) => {
                crate::slog_debug!("{} maintenance deferred: {error}", pass.name());
            }
            Err(Poisoned) => pass.failed("the database mutex was poisoned"),
            Err(Failed(error)) => pass.failed(error),
        }
    };
    let step_wait = crate::db::maintenance_busy_budget(MAINTENANCE_STEP_WAIT);
    let ledger = crate::db::call_ledger::sweep_backlog(db, now_ms, LEDGER_SWEEP_BUDGET, step_wait);
    let backlog = match &ledger {
        Ok(false)
        | Err(
            crate::db::MaintenanceWriteError::MutexHeld | crate::db::MaintenanceWriteError::Busy(_),
        ) => LedgerBacklog::Remains,
        _ => LedgerBacklog::None,
    };
    report(Pass::CallLedger, ledger);
    report(
        Pass::SavedPolicyUses,
        crate::db::remote_exec::write_policy_uses(db, crate::db::maintenance_interval(), step_wait)
            .map(|()| true),
    );
    report(
        Pass::DisplayRecords,
        crate::db::maintenance_write(db, budget, |conn| {
            crate::db::display_records::sweep(conn, now_ms).map(|_| true)
        }),
    );
    report(
        Pass::SandboxEscapeRecords,
        crate::db::maintenance_write(db, budget, |conn| {
            crate::db::sandbox_escape_records::sweep(conn, now_ms).map(|_| true)
        }),
    );
    report(
        Pass::CodemodeOwners,
        crate::db::maintenance_write(db, budget, |conn| {
            crate::db::codemode_owners::sweep(conn, now_ms).map(|()| true)
        }),
    );
    report(
        Pass::ScopeTombstones,
        crate::db::access_scope_ends::sweep(db, now_ms, step_wait).map(|_| true),
    );
    report(
        Pass::GithubReadCache,
        crate::db::maintenance_write(db, budget, |conn| {
            crate::db::github_read_cache::sweep(conn, now_ms).map(|_| true)
        }),
    );
    backlog
}

#[cfg(test)]
#[test]
fn clock_pass_busy_database_leaves_the_last_success_without_a_warning() {
    use aft_base::clock_pass::{last_success_unix_ms, Pass};
    let storage = tempfile::tempdir().unwrap();
    let db = crate::db::DbMutex::new(crate::db::open(&storage.path().join("aft.db")).unwrap());
    let first = 12_345_678;
    run_write_chores(&db, first);
    assert_eq!(
        last_success_unix_ms().get(Pass::DisplayRecords.name()),
        Some(&(first as u64))
    );
    let hold = db.lock().unwrap();
    let (_, lines) =
        aft_base::logging::capture_log_lines(|| run_write_chores(&db, first + 86_400_000));
    drop(hold);
    assert_eq!(
        lines.iter().filter(|line| line.starts_with("WARN")).count(),
        0
    );
    assert_eq!(
        last_success_unix_ms().get(Pass::DisplayRecords.name()),
        Some(&(first as u64))
    );
}

pub(super) fn heavy_retention_due(db: &SharedDb, now_ms: i64) -> bool {
    #[cfg(feature = "test-hooks")]
    wait_at_retention_due_probe_for_test();
    let Ok(conn) = db.try_lock() else {
        // Let the normal sweep report contention and schedule a retry.
        return true;
    };
    let due = || -> rusqlite::Result<bool> {
        Ok(
            crate::db::bash_tasks::terminal_retention_due(&conn, now_ms)?
                || compression_retention_due(&conn, now_ms)?
                || crate::db::rich_ui::preset_retention_due(&conn, now_ms)?,
        )
    };
    due().unwrap_or(true)
}

/// Pause before trying the connection mutex so a concurrent ledger fold cannot
/// bypass the gate. The test commits a candidate and takes the foreign write
/// lock before retention can read the candidate or fall back to a sweep.
#[cfg(feature = "test-hooks")]
fn wait_at_retention_due_probe_for_test() {
    let Some(directory) = std::env::var_os("AFT_TEST_RETENTION_DUE_PROBE_GATE") else {
        return;
    };
    let directory = std::path::PathBuf::from(directory);
    let release = directory.join("release");
    if release.exists() {
        return;
    }
    std::fs::write(directory.join("paused"), b"").expect("signal retention due probe");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while !release.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "retention due probe was not released"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

fn log_completed_retention_sweep(sweep: &RetentionSweep) {
    let message = format!(
        "bash task retention: initial_eligible={} removed={} compression_events_removed={} remaining_eligible={:?} passes={} row_ceiling={} worst_count_lock_us={} worst_selection_lock_us={} worst_mutation_lock_us={} worst_lock_us={} elapsed_us={}",
        sweep.initial_eligible_rows,
        sweep.bash_tasks_removed,
        sweep.compression_events_removed,
        sweep.remaining_eligible_rows,
        sweep.passes,
        sweep.row_ceiling,
        sweep.worst_count_lock_micros,
        sweep.worst_selection_lock_micros,
        sweep.worst_mutation_lock_micros,
        sweep.worst_lock_micros,
        sweep.elapsed_micros
    );
    if sweep.bash_tasks_removed > 0 || sweep.compression_events_removed > 0 {
        crate::slog_info!("{message}");
    } else {
        crate::slog_debug!("{message}");
    }
    // The final eligible-row count only updates the reported remaining-row total;
    // the sweep has completed, so a missed count is debug-level detail.
    if let Some(skip) = sweep.count_skip {
        crate::slog_debug!(
            "bash task retention count skipped: reason={} attempts={} waited_us={} retry_budget_us={}",
            skip.reason.as_str(),
            skip.attempts,
            skip.waited_micros,
            RETENTION_COUNT_LOCK_RETRY_BUDGET_MICROS
        );
    }
    if sweep.worst_lock_micros > RETENTION_LOCK_BUDGET_MICROS {
        crate::slog_warn!(
            "bash task retention lock budget exceeded: worst_lock_us={} budget_us={}",
            sweep.worst_lock_micros,
            RETENTION_LOCK_BUDGET_MICROS
        );
    }
}

fn note_completed_sweep(sweep: &RetentionSweep, next_due: &Mutex<Option<std::time::Instant>>) {
    use std::sync::atomic::Ordering;

    RETENTION_CONSECUTIVE_SKIPS.store(0, Ordering::Relaxed);
    // Let compression catch up without changing the Bash task budget or
    // holding the write lock for multiple compression batches at once.
    if sweep.last_compression_batch_full {
        schedule_retention_retry(next_due);
    }
    log_completed_retention_sweep(sweep);
}

/// Count a sweep skipped at its opening count and bring the next attempt
/// forward to the skip retry delay. Returns true only for the skip that makes
/// the streak reach the starvation threshold, so a starved process warns once
/// per streak rather than once per attempt.
fn note_skipped_sweep() -> bool {
    use std::sync::atomic::Ordering;
    RETENTION_SKIPS_TOTAL.fetch_add(1, Ordering::Relaxed);
    let streak = RETENTION_CONSECUTIVE_SKIPS
        .fetch_add(1, Ordering::Relaxed)
        .saturating_add(1);
    schedule_retention_retry(retention_next_due());
    streak == RETENTION_STARVATION_WARN_SKIPS
}

fn schedule_retention_retry(next_due: &Mutex<Option<std::time::Instant>>) {
    let retry_at =
        std::time::Instant::now() + RETENTION_RETRY.min(crate::db::maintenance_interval());
    let mut next_due = next_due.lock();
    if next_due.is_none_or(|due| retry_at < due) {
        *next_due = Some(retry_at);
    }
}

#[cfg(any(test, feature = "test-support"))]
#[cfg_attr(not(test), allow(dead_code, unused_imports))]
pub mod tests {
    use super::*;
    use tempfile::tempdir;

    fn retention_sweep_for_logging(
        bash_tasks_removed: usize,
        compression_events_removed: usize,
    ) -> RetentionSweep {
        RetentionSweep {
            initial_eligible_rows: bash_tasks_removed,
            remaining_eligible_rows: Some(0),
            count_skip: None,
            row_ceiling: 1,
            passes: 1,
            bash_tasks_removed,
            compression_events_removed,
            last_compression_batch_full: false,
            worst_count_lock_micros: 1,
            worst_selection_lock_micros: 1,
            worst_mutation_lock_micros: 1,
            worst_lock_micros: 1,
            elapsed_micros: 1,
        }
    }
    #[cfg(test)]
    #[test]
    fn retention_summary_is_debug_when_idle_and_one_info_when_changed() {
        let (_, idle) = crate::logging::capture_log_lines(|| {
            log_completed_retention_sweep(&retention_sweep_for_logging(0, 0));
        });
        assert!(
            idle.iter().any(|line| {
                line.starts_with("DEBUG ") && line.contains("bash task retention:")
            }),
            "idle retention sweep was not debug-logged: {idle:?}"
        );
        assert!(
            !idle.iter().any(|line| line.starts_with("INFO ")),
            "idle retention sweep produced an info log: {idle:?}"
        );

        let (_, changed) = crate::logging::capture_log_lines(|| {
            log_completed_retention_sweep(&retention_sweep_for_logging(1, 1));
        });
        assert_eq!(
            changed
                .iter()
                .filter(|line| line.starts_with("INFO "))
                .count(),
            1,
            "a changed retention sweep should emit one info summary: {changed:?}"
        );
        assert!(changed[0].contains("removed=1"));
        assert!(changed[0].contains("compression_events_removed=1"));
    }

    pub fn insert_eligible_retention_task(conn: &crate::db::TrackedConnection, task_id: &str) {
        conn.execute(
            "INSERT INTO bash_tasks (
                harness, session_id, task_id, project_key, command, cwd, status,
                started_at, completed_at, completion_delivered
             ) VALUES ('opencode', 'session', ?1, 'project', 'true', '.',
                       'completed', 1, 1, 1)",
            [task_id],
        )
        .unwrap();
    }
    #[cfg(test)]
    #[test]
    fn retention_skip_reason_belongs_to_the_connection_that_recorded_it() {
        let dir = tempdir().unwrap();
        let first = std::sync::Arc::new(crate::db::DbMutex::new(
            crate::db::open(&dir.path().join("first.db")).unwrap(),
        ));
        record_retention_sweep_skip(
            &first,
            Some(RetentionSweepSkipReason::OpeningCountLockBudgetExhausted),
        );
        let first_key = retention_db_key(&first);
        assert_eq!(
            last_retention_sweep_skip_reason(&first),
            Some(RetentionSweepSkipReason::OpeningCountLockBudgetExhausted)
        );
        drop(first);

        // While the entry exists it keeps the dropped connection's allocation
        // reserved; once a later write prunes it, the address may be reused,
        // but then there is no entry to inherit. Either way a new connection
        // must read no reason.
        let replacements: Vec<SharedDb> = (0..64)
            .map(|index| {
                std::sync::Arc::new(crate::db::DbMutex::new(
                    crate::db::open(&dir.path().join(format!("next-{index}.db"))).unwrap(),
                ))
            })
            .collect();
        for db in &replacements {
            assert_eq!(last_retention_sweep_skip_reason(db), None);
        }

        // The next write prunes the dropped connection's entry. Tests running
        // in parallel share this map, so an entry now at that address may
        // belong to another live connection, never to the dropped one.
        record_retention_sweep_skip(&replacements[0], None);
        assert!(retention_skip_reasons()
            .lock()
            .get(&first_key)
            .is_none_or(|skip| skip.owner.strong_count() > 0));
    }
    #[cfg(test)]
    #[test]
    fn retention_preserves_lifetime_totals_and_live_task_identity() {
        let dir = tempdir().unwrap();
        let mut conn = crate::db::open(&dir.path().join("aft.db")).unwrap();
        let now = RETENTION_AGE_MS + 100;
        for index in 0..510 {
            let task = format!("task-{index}");
            let mut event = row(
                if index % 2 == 0 {
                    "project-a"
                } else {
                    "project-b"
                },
                &task,
                100,
                40,
                1,
            );
            event.session_id = match index % 3 {
                0 => None,
                1 => Some(""),
                _ => Some("session-1"),
            };
            insert_compression_event(&conn, &event).unwrap();
        }
        conn.execute("INSERT INTO bash_tasks (harness, session_id, task_id, project_key, command, cwd, status, started_at)
            VALUES ('opencode', 'session-1', 'task-2', 'project-a', 'sleep', '.', 'running', 1)", []).unwrap();
        let recent = row("project-a", "recent", 17, 9, 100);
        insert_compression_event(&conn, &recent).unwrap();
        let cache = CompressionAggregateCache::default();
        let before = ["project-a", "project-b"].map(|project| {
            (
                aggregate_for_project(&conn, "opencode", project).unwrap(),
                aggregate_for_session(&conn, "opencode", project, "session-1").unwrap(),
                aggregate_for_session(&conn, "opencode", project, "").unwrap(),
            )
        });
        let warm = cache
            .aggregates_for_session(&conn, "opencode", "project-a", "session-1")
            .unwrap();
        assert_eq!(prune_compression_events(&mut conn, now).unwrap(), 499);
        assert_eq!(prune_compression_events(&mut conn, now).unwrap(), 10);
        assert_eq!(prune_compression_events(&mut conn, now).unwrap(), 0);
        for (index, project) in ["project-a", "project-b"].iter().enumerate() {
            assert_eq!(
                aggregate_for_project(&conn, "opencode", project).unwrap(),
                before[index].0
            );
            assert_eq!(
                aggregate_for_session(&conn, "opencode", project, "session-1").unwrap(),
                before[index].1
            );
            assert_eq!(
                aggregate_for_session(&conn, "opencode", project, "").unwrap(),
                before[index].2
            );
        }
        assert_eq!(
            cache
                .aggregates_for_session(&conn, "opencode", "project-a", "session-1")
                .unwrap(),
            warm
        );
        assert!(insert_compression_event(&conn, &recent).unwrap().is_none());
        assert!(
            insert_compression_event(&conn, &row("project-a", "task-2", 100, 40, 1))
                .unwrap()
                .is_none()
        );
        conn.execute("UPDATE bash_tasks SET status = 'completed'", [])
            .unwrap();
        assert_eq!(prune_compression_events(&mut conn, now).unwrap(), 1);
        assert_eq!(
            aggregate_for_project(&conn, "opencode", "project-a").unwrap(),
            before[0].0
        );
        let next = row("project-a", "next", 20, 10, now);
        let id = insert_compression_event(&conn, &next).unwrap().unwrap();
        cache.record_successful_insert(&conn, &next, id);
        let totals = cache
            .aggregates_for_session(&conn, "opencode", "project-a", "session-1")
            .unwrap();
        assert_eq!(
            totals.0,
            aggregate_for_project(&conn, "opencode", "project-a").unwrap()
        );
        assert_eq!(
            totals.1,
            aggregate_for_session(&conn, "opencode", "project-a", "session-1").unwrap()
        );
    }
    #[cfg(test)]
    #[test]
    fn retention_rollup_failure_rolls_back_raw_deletes_and_cursor() {
        let dir = tempdir().unwrap();
        let mut conn = crate::db::open(&dir.path().join("aft.db")).unwrap();
        insert_compression_event(&conn, &row("project-a", "old", 100, 40, 1)).unwrap();
        insert_compression_event(&conn, &row("project-a", "watermark", 100, 40, 1)).unwrap();
        conn.execute_batch("CREATE TRIGGER reject_fold BEFORE INSERT ON compression_event_rollups BEGIN SELECT RAISE(ABORT, 'fold failure'); END;").unwrap();
        assert!(prune_compression_events(&mut conn, RETENTION_AGE_MS + 100).is_err());
        assert_eq!(
            conn.query_row("SELECT count(*) FROM compression_events", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            2
        );
        assert_eq!(
            conn.query_row(
                "SELECT count(*) FROM compression_retention_cursor",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            0
        );
    }
    #[cfg(test)]
    #[test]
    fn retention_selection_is_indexed_and_keeps_the_watermark() {
        let dir = tempdir().unwrap();
        let mut conn = crate::db::open(&dir.path().join("aft.db")).unwrap();
        insert_compression_event(&conn, &row("project-a", "watermark", 100, 40, 1)).unwrap();
        let plan = conn
            .prepare(&format!("EXPLAIN QUERY PLAN {RETENTION_CANDIDATES}"))
            .unwrap()
            .query_map(
                params![i64::MIN, 0, RETENTION_AGE_MS, RETENTION_BATCH],
                |r| r.get::<_, String>(3),
            )
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
            .join("\n");
        assert!(plan.contains("idx_compression_created"), "{plan}");
        assert!(!plan.contains("TEMP B-TREE"), "{plan}");
        assert_eq!(
            prune_compression_events(&mut conn, RETENTION_AGE_MS + 100).unwrap(),
            0
        );
        assert_eq!(compression_event_watermark(&conn).unwrap(), 1);
    }
    #[cfg(test)]
    #[test]
    fn duplicate_identity_is_ignored_without_cross_project_suppression() {
        let dir = tempdir().expect("tempdir");
        let conn = crate::db::open(&dir.path().join("aft.db")).expect("open db");

        assert!(
            insert_compression_event(&conn, &row("project-a", "task-1", 100, 40, 1))
                .expect("insert first")
                .is_some()
        );
        assert!(
            insert_compression_event(&conn, &row("project-a", "task-1", 900, 10, 2))
                .expect("ignore duplicate")
                .is_none()
        );
        assert!(
            insert_compression_event(&conn, &row("project-b", "task-1", 200, 80, 3))
                .expect("insert same task id for other project")
                .is_some()
        );

        let project_a = aggregate_for_project(&conn, "opencode", "project-a").unwrap();
        assert_eq!(project_a.events, 1);
        assert_eq!(project_a.original_tokens, 100);
        assert_eq!(project_a.compressed_tokens, 40);

        let project_b = aggregate_for_project(&conn, "opencode", "project-b").unwrap();
        assert_eq!(project_b.events, 1);
        assert_eq!(project_b.original_tokens, 200);
        assert_eq!(project_b.compressed_tokens, 80);
    }
    #[cfg(test)]
    #[test]
    fn cached_aggregates_match_sql_after_generated_inserts_and_duplicates() {
        let dir = tempdir().expect("tempdir");
        let conn = crate::db::open(&dir.path().join("aft.db")).expect("open db");
        let cache = CompressionAggregateCache::default();
        let (project, session) = cache
            .aggregates_for_session(&conn, "opencode", "project-a", "session-1")
            .expect("warm cache");
        assert_eq!(project, CompressionAggregate::default());
        assert_eq!(session, CompressionAggregate::default());
        cache
            .aggregates_for_session(&conn, "opencode", "project-a", "session-2")
            .expect("warm sibling session");
        cache
            .aggregates_for_session(&conn, "opencode", "project-b", "session-1")
            .expect("warm sibling project");
        assert_eq!(cache.aggregate_scan_count_for_test(), 5);

        let mut previous_task = String::new();
        for index in 0..64u32 {
            let task_id = if index % 5 == 4 {
                previous_task.clone()
            } else {
                let task_id = format!("task-{index}");
                previous_task = task_id.clone();
                task_id
            };
            let row = row(
                "project-a",
                &task_id,
                100 + index,
                40 + (index % 17),
                i64::from(index),
            );
            if let Some(row_id) = insert_compression_event(&conn, &row).expect("insert event") {
                cache.record_successful_insert(&conn, &row, row_id);
            }

            for (project_key, session_id) in [
                ("project-a", "session-1"),
                ("project-a", "session-2"),
                ("project-b", "session-1"),
            ] {
                let cached = cache
                    .aggregates_for_session(&conn, "opencode", project_key, session_id)
                    .expect("read cache");
                let scanned = (
                    aggregate_for_project(&conn, "opencode", project_key).expect("scan project"),
                    aggregate_for_session(&conn, "opencode", project_key, session_id)
                        .expect("scan session"),
                );
                assert_eq!(cached, scanned, "aggregate mismatch after step {index}");
            }
            assert_eq!(
                cache.aggregate_scan_count_for_test(),
                5,
                "local inserts must advance warm entries without rescanning"
            );
        }
    }
    #[cfg(test)]
    #[test]
    fn status_compression_refresh_coalesces_and_matches_full_totals_after_insert_and_retention() {
        let dir = tempdir().unwrap();
        let db = std::sync::Arc::new(crate::db::DbMutex::new(
            crate::db::open(&dir.path().join("aft.db")).unwrap(),
        ));
        let cache = std::sync::Arc::new(CompressionAggregateCache::default());
        {
            let conn = db.lock().unwrap();
            cache
                .aggregates_for_session(&conn, "opencode", "project-a", "session-1")
                .unwrap();
        }
        let mut external = crate::db::open(&dir.path().join("aft.db")).unwrap();
        insert_compression_event(&external, &row("project-a", "old", 100, 40, 1)).unwrap();
        insert_compression_event(&external, &row("project-a", "new", 200, 80, 2)).unwrap();
        insert_compression_event(&external, &row("project-b", "watermark", 5, 2, 3)).unwrap();
        // Rows newer than the cached watermark can be rolled up before status
        // sees them. A raw id-range delta alone would miss these events.
        assert_eq!(
            prune_compression_events(&mut external, RETENTION_AGE_MS + 100).unwrap(),
            2
        );
        let (tx, rx) = std::sync::mpsc::channel();
        let notify: std::sync::Arc<dyn Fn() + Send + Sync> = std::sync::Arc::new(move || {
            let _ = tx.send(());
        });
        let held = db.lock().unwrap();
        assert_eq!(
            cache
                .validated_for_status(&held, "opencode", "project-a", "session-1")
                .unwrap(),
            None
        );
        let scans = cache.aggregate_scan_count_for_test();
        for _ in 0..50 {
            cache.refresh_for_status(
                std::sync::Arc::clone(&db),
                "opencode".into(),
                "project-a".into(),
                "session-1".into(),
                std::sync::Arc::clone(&notify),
            );
        }
        assert_eq!(cache.refreshing.lock().len(), 1);
        assert_eq!(cache.aggregate_scan_count_for_test(), scans);
        assert_eq!(
            cache
                .cached_for_session("opencode", "project-a", "session-1")
                .unwrap()
                .0
                .events,
            0
        );
        drop(held);
        rx.recv_timeout(std::time::Duration::from_secs(60)).unwrap();
        assert!(rx.try_recv().is_err());
        let conn = db.lock().unwrap();
        let exact = (
            aggregate_for_project(&conn, "opencode", "project-a").unwrap(),
            aggregate_for_session(&conn, "opencode", "project-a", "session-1").unwrap(),
        );
        assert_eq!(exact.0.events, 2);
        assert_eq!(
            cache
                .validated_for_status(&conn, "opencode", "project-a", "session-1")
                .unwrap(),
            Some(exact)
        );
        drop(conn);
        let warm = cache
            .cached_for_session("opencode", "project-a", "session-1")
            .unwrap();
        assert_eq!(
            prune_compression_events(&mut external, RETENTION_AGE_MS + 100).unwrap(),
            0
        );
        assert_eq!(
            cache
                .validated_for_status(&db.lock().unwrap(), "opencode", "project-a", "session-1")
                .unwrap(),
            Some(warm)
        );
    }

    #[test]
    fn status_compression_refresh_reuses_warm_totals_across_worker_writes() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("aft.db");
        let db = std::sync::Arc::new(crate::db::DbMutex::new(crate::db::open(&path).unwrap()));
        let cache = std::sync::Arc::new(CompressionAggregateCache::default());
        let workers: Vec<_> = (0..10)
            .map(|index| (format!("worker-{index}"), crate::db::open(&path).unwrap()))
            .collect();
        for (session, writer) in &workers {
            let mut initial = row("project-a", "initial", 100, 40, 1);
            initial.session_id = Some(session);
            insert_compression_event(writer, &initial).unwrap();
        }
        let warm_scans = {
            let conn = db.lock().unwrap();
            for (session, _) in &workers {
                cache
                    .aggregates_for_session(&conn, "opencode", "project-a", session)
                    .unwrap();
            }
            cache.aggregate_scan_count_for_test()
        };
        // All workers share one project total; each reads its own session total.
        assert_eq!(warm_scans, 11);
        let (tx, rx) = std::sync::mpsc::channel();
        let notify: std::sync::Arc<dyn Fn() + Send + Sync> =
            std::sync::Arc::new(move || tx.send(()).unwrap());
        for round in 0..3 {
            for (index, (session, writer)) in workers.iter().enumerate() {
                let task = format!("append-{round}");
                let mut event = row("project-a", &task, 230, 71, 2 + round as i64);
                event.session_id = Some(session);
                insert_compression_event(writer, &event).unwrap();
                assert_eq!(
                    cache
                        .validated_for_status(&db.lock().unwrap(), "opencode", "project-a", session)
                        .unwrap(),
                    None
                );
                cache.refresh_for_status(
                    std::sync::Arc::clone(&db),
                    "opencode".into(),
                    "project-a".into(),
                    session.clone(),
                    std::sync::Arc::clone(&notify),
                );
                rx.recv_timeout(std::time::Duration::from_secs(60)).unwrap();
                let (project, session) = cache
                    .cached_for_session("opencode", "project-a", session)
                    .unwrap();
                let appended = (round * workers.len() + index + 1) as u64;
                assert_eq!(project.events, workers.len() as u64 + appended);
                assert_eq!(project.original_tokens, 1_000 + 230 * appended);
                assert_eq!(project.compressed_tokens, 400 + 71 * appended);
                assert_eq!(session.events, round as u64 + 2);
                assert_eq!(session.original_tokens, 100 + 230 * (round as u64 + 1));
                assert_eq!(session.compressed_tokens, 40 + 71 * (round as u64 + 1));
            }
        }
        assert_eq!(cache.aggregate_scan_count_for_test() - warm_scans, 0);

        let mut first = row("project-a", "first", 90, 30, 10);
        first.session_id = Some("new-worker");
        insert_compression_event(&workers[0].1, &first).unwrap();
        let conn = db.lock().unwrap();
        let totals = cache
            .aggregates_for_session(&conn, "opencode", "project-a", "new-worker")
            .unwrap();
        assert_eq!(totals.0.events, 41);
        assert_eq!(totals.1.events, 1);
        assert_eq!(cache.aggregate_scan_count_for_test() - warm_scans, 1);

        cache.clear();
        assert_eq!(
            cache
                .aggregates_for_session(&conn, "opencode", "project-a", "new-worker")
                .unwrap(),
            totals
        );
        assert_eq!(cache.aggregate_scan_count_for_test() - warm_scans, 3);
    }

    #[test]
    fn status_compression_local_insert_does_not_skip_an_external_fold() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("aft.db");
        let status = crate::db::open(&path).unwrap();
        let mut external = crate::db::open(&path).unwrap();
        let cache = CompressionAggregateCache::default();
        let now = RETENTION_AGE_MS + 100;
        insert_compression_event(&status, &row("project-a", "initial", 100, 40, now)).unwrap();
        cache
            .aggregates_for_session(&status, "opencode", "project-a", "session-1")
            .unwrap();
        insert_compression_event(&external, &row("project-a", "backdated", 200, 80, 1)).unwrap();
        let local = row("project-a", "local", 300, 120, now);
        let id = insert_compression_event(&status, &local).unwrap().unwrap();
        assert_eq!(prune_compression_events(&mut external, now).unwrap(), 1);
        cache.record_successful_insert(&status, &local, id);
        let (project, session) = cache
            .aggregates_for_session(&status, "opencode", "project-a", "session-1")
            .unwrap();
        assert_eq!(project.events, 3);
        assert_eq!(project.original_tokens, 600);
        assert_eq!(session, project);
    }

    #[test]
    fn status_compression_does_not_rescan_for_unrelated_watermark_advances() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("aft.db");
        let status = crate::db::open(&path).unwrap();
        let external = crate::db::open(&path).unwrap();
        let cache = CompressionAggregateCache::default();
        insert_compression_event(&external, &row("project-a", "ours", 100, 40, 1)).unwrap();
        let warm = cache
            .aggregates_for_session(&status, "opencode", "project-a", "session-1")
            .unwrap();
        let before = cache.aggregate_scan_count_for_test();
        // Insert one event per second for a different project over a minute.
        for second in 1..=60 {
            insert_compression_event(
                &external,
                &row("project-b", &format!("other-{second}"), 90, 30, second),
            )
            .unwrap();
            assert_eq!(
                cache
                    .aggregates_for_session(&status, "opencode", "project-a", "session-1")
                    .unwrap(),
                warm
            );
        }
        assert_eq!(cache.aggregate_scan_count_for_test() - before, 0);
    }

    #[test]
    fn status_compression_only_reads_folded_counts_when_local_retention_folds() {
        use crate::db::bash_tasks::{query_plan_tests::record, RetentionHooks};

        let dir = tempdir().unwrap();
        let mut conn = crate::db::open(&dir.path().join("aft.db")).unwrap();
        let cache = CompressionAggregateCache::default();
        let now = RETENTION_AGE_MS + 100;
        let refresh = |conn: &TrackedConnection| {
            cache
                .aggregates_for_session(conn, "opencode", "project-a", "session-1")
                .unwrap()
        };
        let validate = |conn: &TrackedConnection| {
            cache
                .validated_for_status(conn, "opencode", "project-a", "session-1")
                .unwrap()
        };
        let reads_folded_count = |sql: &crate::db::bash_tasks::query_plan_tests::Executed| {
            sql.template.contains("SELECT COALESCE(SUM(events), 0)")
        };

        insert_compression_event(&conn, &row("project-a", "initial", 100, 40, now)).unwrap();
        let warm = refresh(&conn);

        // Registries for other roots write through the same connection without
        // notifying this root's cache. The watermark still has to be checked.
        insert_compression_event(&conn, &row("project-b", "other", 100, 40, now)).unwrap();
        let (validated, statements) = record(&mut conn, |conn| validate(conn));
        assert_eq!(validated, Some(warm));
        assert!(!statements.iter().any(reads_folded_count), "{statements:?}");

        insert_compression_event(&conn, &row("project-a", "append", 200, 80, now)).unwrap();
        assert_eq!(validate(&conn), None);
        let ((project, session), statements) = record(&mut conn, |conn| refresh(conn));
        assert_eq!(project.events, 2);
        assert_eq!(project.original_tokens, 300);
        assert_eq!(project.compressed_tokens, 120);
        assert_eq!(project, session);
        assert!(!statements.iter().any(reads_folded_count), "{statements:?}");

        // An event can be folded before refresh sees it; no raw delta contains it.
        insert_compression_event(&conn, &row("project-a", "backdated", 300, 120, 1)).unwrap();
        insert_compression_event(&conn, &row("project-b", "watermark", 100, 40, now)).unwrap();
        let hooks = RetentionHooks {
            write_order_is_live: |_, _| false,
            process_alive: |_, _| false,
            layout_is_gone: |_, _| true,
        };
        assert_eq!(
            prune_retention_tick(&mut conn, now, hooks)
                .unwrap()
                .compression_events_removed,
            1
        );
        assert_eq!(validate(&conn), None);
        let ((project, session), statements) = record(&mut conn, |conn| refresh(conn));
        assert_eq!(project.events, 3);
        assert_eq!(project.original_tokens, 600);
        assert_eq!(project.compressed_tokens, 240);
        assert_eq!(project, session);
        assert!(statements.iter().any(reads_folded_count), "{statements:?}");
    }

    #[test]
    fn status_compression_reads_use_keyed_indexes() {
        let dir = tempdir().unwrap();
        let conn = crate::db::open(&dir.path().join("aft.db")).unwrap();
        for (sql, parameters, index, tail) in [
            (
                PROJECT_AGGREGATE_SQL,
                params!["opencode", "project-a"],
                "USING COVERING INDEX idx_compression_totals (harness=? AND project_key=?)",
                false,
            ),
            (
                SESSION_AGGREGATE_SQL,
                params!["opencode", "project-a", "session-1"],
                "USING COVERING INDEX idx_compression_totals (harness=? AND project_key=? AND session_id=?)",
                false,
            ),
            (
                PROJECT_AGGREGATE_UNCOVERED_SQL,
                params!["opencode", "project-a"],
                "idx_compression_project_key",
                false,
            ),
            (
                SESSION_AGGREGATE_UNCOVERED_SQL,
                params!["opencode", "project-a", "session-1"],
                "idx_compression_session",
                false,
            ),
            (
                PROJECT_RAW_ADVANCED_SQL,
                params!["opencode", "project-a", 100],
                "idx_compression_project_key",
                true,
            ),
            (
                SESSION_RAW_ADVANCED_SQL,
                params!["opencode", "project-a", 100, "session-1"],
                "idx_compression_session",
                true,
            ),
            (
                PROJECT_RAW_DELTA_SQL,
                params!["opencode", "project-a", 100],
                "idx_compression_project_key",
                true,
            ),
            (
                SESSION_RAW_DELTA_SQL,
                params!["opencode", "project-a", 100, "session-1"],
                "idx_compression_session",
                true,
            ),
        ] {
            let plan = conn
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .unwrap()
                .query_map(parameters, |row| row.get::<_, String>(3))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap();
            assert!(
                plan.iter()
                    .any(|detail| detail.starts_with("SEARCH compression_events ")
                        && detail.contains(index)
                        && (!tail || detail.contains("rowid>?"))),
                "{plan:?}"
            );
        }
    }

    #[test]
    fn compression_retention_full_batches_retry_early_until_partial() {
        use std::time::{Duration, Instant};

        let dir = tempdir().unwrap();
        let conn = crate::db::open(&dir.path().join("aft.db")).unwrap();
        let now = RETENTION_AGE_MS + 100;
        for i in 0..(2 * RETENTION_BATCH + 1) {
            let task = format!("old-{i}");
            let event = row("project-a", &task, 100, 40, 1);
            insert_compression_event(&conn, &event).unwrap();
        }
        insert_compression_event(&conn, &row("project-a", "watermark", 100, 40, now)).unwrap();
        let db = std::sync::Arc::new(crate::db::DbMutex::new(conn));
        let guard = RetentionGuard {
            hooks: crate::db::bash_tasks::RetentionHooks {
                write_order_is_live: |_, _| false,
                process_alive: |_, _| false,
                layout_is_gone: |_, _| true,
            },
            has_active_watch: None,
        };

        for expected_removed in [RETENTION_BATCH as usize, RETENTION_BATCH as usize, 1] {
            let normal_due = Instant::now() + Duration::from_secs(60);
            let next_due = Mutex::new(Some(normal_due));
            let RetentionSweepOutcome::Completed(sweep) =
                prune_retention_sweep(&db, now, &guard).unwrap()
            else {
                panic!("uncontended sweep was skipped");
            };
            assert_eq!(sweep.passes, 1);
            assert_eq!(sweep.bash_tasks_removed, 0);
            assert_eq!(sweep.compression_events_removed, expected_removed);
            note_completed_sweep(&sweep, &next_due);
            let due = next_due.into_inner().unwrap();
            if expected_removed == 1 {
                assert_eq!(due, normal_due, "partial batches must use normal cadence");
            } else {
                assert!(
                    due <= Instant::now() + Duration::from_secs(5),
                    "a full compression batch must schedule an early retry even with no Bash backlog"
                );
            }
        }
        let conn = db.lock().unwrap();
        assert_eq!(
            aggregate_for_project(&conn, "opencode", "project-a")
                .unwrap()
                .events,
            2 * RETENTION_BATCH as u64 + 2
        );
    }

    #[test]
    fn compression_retention_advances_a_batch_with_no_deletions() {
        let dir = tempdir().unwrap();
        let mut conn = crate::db::open(&dir.path().join("aft.db")).unwrap();
        let now = RETENTION_AGE_MS + 100;
        for i in 0..RETENTION_BATCH {
            let task = format!("live-{i}");
            insert_eligible_retention_task(&conn, &task);
            conn.execute(
                "UPDATE bash_tasks SET status = 'running', session_id = 'session-1' WHERE task_id = ?1",
                [&task],
            )
            .unwrap();
            insert_compression_event(&conn, &row("project-a", &task, 100, 40, 1)).unwrap();
        }
        insert_compression_event(&conn, &row("project-a", "old", 100, 40, 1)).unwrap();
        insert_compression_event(&conn, &row("project-a", "watermark", 100, 40, now)).unwrap();
        assert_eq!(prune_compression_events(&mut conn, now).unwrap(), 0);
        assert_eq!(prune_compression_events(&mut conn, now).unwrap(), 1);
    }

    #[test]
    fn compression_retention_does_not_write_when_no_old_events_are_due() {
        let dir = tempdir().unwrap();
        let mut conn = crate::db::open(&dir.path().join("aft.db")).unwrap();
        insert_compression_event(&conn, &row("project-a", "recent", 100, 40, 100)).unwrap();
        let before = conn.total_changes();
        for now in 1..=60 {
            assert_eq!(prune_compression_events(&mut conn, now).unwrap(), 0);
        }
        assert_eq!(conn.total_changes() - before, 0);
    }

    #[test]
    fn idle_retention_ignores_the_watermark_without_loading_its_candidate_row() {
        let dir = tempdir().unwrap();
        let mut conn = crate::db::open(&dir.path().join("aft.db")).unwrap();
        let watermark = insert_compression_event(&conn, &row("project-a", "only", 100, 40, 1))
            .unwrap()
            .unwrap();
        let now = RETENTION_AGE_MS + 100;
        let age_cutoff = now - RETENTION_AGE_MS;

        // Before the due check, the full candidate projection read this row
        // only to discard it as the watermark.
        let candidates = conn
            .prepare(RETENTION_CANDIDATES)
            .unwrap()
            .query_map(params![i64::MIN, 0, age_cutoff, RETENTION_BATCH], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(candidates, [watermark]);
        let due_plan = conn
            .prepare(&format!(
                "EXPLAIN QUERY PLAN {OLD_COMPRESSION_EVENT_EXISTS}"
            ))
            .unwrap()
            .query_map(params![age_cutoff, watermark], |row| {
                row.get::<_, String>(3)
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
            .join("\n");
        assert!(
            due_plan.contains("COVERING INDEX idx_compression_created (created_at<?)"),
            "{due_plan}"
        );
        assert!(!compression_retention_due(&conn, now).unwrap());
        let before = conn.total_changes();
        assert_eq!(prune_compression_events(&mut conn, now).unwrap(), 0);
        assert_eq!(conn.total_changes(), before);

        let db = std::sync::Arc::new(crate::db::DbMutex::new(conn));
        assert!(!heavy_retention_due(&db, now));
        insert_compression_event(&db.lock().unwrap(), &row("project-b", "new", 10, 5, now))
            .unwrap();
        assert!(heavy_retention_due(&db, now));
    }

    fn row<'a>(
        project_key: &'a str,
        task_id: &'a str,
        original_tokens: u32,
        compressed_tokens: u32,
        created_at: i64,
    ) -> CompressionEventRow<'a> {
        CompressionEventRow {
            harness: "opencode",
            session_id: Some("session-1"),
            project_key,
            tool: "bash",
            task_id: Some(task_id),
            compressor: "zstd",
            original_bytes: i64::from(original_tokens) * 4,
            compressed_bytes: i64::from(compressed_tokens) * 4,
            original_tokens,
            compressed_tokens,
            created_at,
        }
    }
}
