//! Frozen display.read replies committed before their bus wakes.
use aft_base::private_storage::sqlite_integer::{bind_usize, read_usize};
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use std::time::{Duration, Instant};

/// A normal ten-minute window held 2,914 acknowledged records (~290/min),
/// and peaks filled all 4,096 slots. Allow four times that many small records;
/// at the observed average of about 1.1 KiB, the byte cap is reached first.
pub(crate) const MAX_RECORDS: usize = 16_384;
pub(crate) const MAX_BYTES: usize = 16 * 1024 * 1024;
const SWEEP_LIMIT: usize = 64;
/// New records between two sweeps for expired ones. Each removal rewrites its
/// own page of the table and of both indexes, so one sweep for many records
/// writes far fewer pages than one or two removals beside every record.
const SWEEP_EVERY: i64 = 64;
/// Pages of expired records that one such sweep may remove. More than arrive
/// between two sweeps, so that a backlog shrinks.
const SWEEP_PAGES: usize = 2;

/// Wakes deferred since the cache last admitted a record. Only the first
/// deferral of a full stretch is logged, and the total when admission resumes.
static DEFERRED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

static EVICTIONS: parking_lot::Mutex<Evictions> = parking_lot::Mutex::new(Evictions {
    count: 0,
    bytes: 0,
    last_log: None,
});

#[derive(Default)]
struct Evictions {
    count: u64,
    bytes: u64,
    last_log: Option<Instant>,
}

impl Evictions {
    fn record(&mut self, now: Instant, count: usize, bytes: usize) -> Option<(u64, u64)> {
        self.count += count as u64;
        self.bytes += bytes as u64;
        if self
            .last_log
            .is_some_and(|last| now.duration_since(last) < Duration::from_secs(60))
        {
            return None;
        }
        self.last_log = Some(now);
        Some((self.count, self.bytes))
    }
}

const CACHE_DDL: &str = r#"
-- Writers must use UPSERT, not REPLACE: its implicit DELETE does not fire
-- triggers when recursive_triggers is off.
CREATE TABLE IF NOT EXISTS display_records (
  record_id TEXT NOT NULL PRIMARY KEY,
  pull_bytes BLOB NOT NULL,
  announced_at_ms INTEGER NOT NULL,
  wake_acked_at_ms INTEGER
);
CREATE INDEX IF NOT EXISTS idx_display_records_expiry ON display_records (
  CASE WHEN wake_acked_at_ms IS NULL THEN announced_at_ms + 86400000
       ELSE wake_acked_at_ms + 600000 END
);
CREATE TABLE IF NOT EXISTS display_record_totals (
  singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
  record_count INTEGER NOT NULL,
  pull_bytes INTEGER NOT NULL
);
CREATE TRIGGER IF NOT EXISTS display_records_count_insert AFTER INSERT ON display_records
BEGIN
  UPDATE display_record_totals
  SET record_count = record_count + 1, pull_bytes = pull_bytes + length(NEW.pull_bytes)
  WHERE singleton = 1;
END;
CREATE TRIGGER IF NOT EXISTS display_records_count_delete AFTER DELETE ON display_records
BEGIN
  UPDATE display_record_totals
  SET record_count = record_count - 1, pull_bytes = pull_bytes - length(OLD.pull_bytes)
  WHERE singleton = 1;
END;
CREATE TRIGGER IF NOT EXISTS display_records_count_update AFTER UPDATE OF pull_bytes ON display_records
BEGIN
  UPDATE display_record_totals
  SET pull_bytes = pull_bytes + length(NEW.pull_bytes) - length(OLD.pull_bytes)
  WHERE singleton = 1;
END;
"#;

const EXPIRY: &str = "CASE WHEN wake_acked_at_ms IS NULL THEN announced_at_ms + 86400000 ELSE wake_acked_at_ms + 600000 END";
pub const AWAITED_NOTICE_PREFIX: &str = "notice:awaited:";

pub(super) fn install(conn: &Connection) -> rusqlite::Result<()> {
    if !accounting_is_current(conn)? {
        // Install the triggers and seed or repair their totals together so no
        // writer can slip between them.
        let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
        tx.execute_batch(CACHE_DDL)?;
        tx.execute(
            "INSERT INTO display_record_totals (singleton, record_count, pull_bytes)
             SELECT 1, count(*), coalesce(sum(length(pull_bytes)), 0) FROM display_records WHERE true
             ON CONFLICT(singleton) DO UPDATE SET
               record_count = excluded.record_count, pull_bytes = excluded.pull_bytes
             WHERE record_count <> excluded.record_count OR pull_bytes <> excluded.pull_bytes",
            [],
        )?;
        tx.commit()?;
    }
    sweep(conn, now_ms())?;
    Ok(())
}

fn accounting_is_current(conn: &Connection) -> rusqlite::Result<bool> {
    // Keep the schema check and the totals comparison on one read snapshot.
    // A routine open must not wait for a concurrent writer to finish.
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Deferred)?;
    let installed: bool = tx.query_row(
        "SELECT count(*) = 6 FROM main.sqlite_schema WHERE
           (type = 'table' AND name IN ('display_records', 'display_record_totals')) OR
           (type = 'index' AND name = 'idx_display_records_expiry' AND tbl_name = 'display_records') OR
           (type = 'trigger' AND tbl_name = 'display_records' AND name IN (
               'display_records_count_insert', 'display_records_count_delete', 'display_records_count_update'))",
        [],
        |row| row.get(0),
    )?;
    let current = installed
        && tx.query_row(
            "SELECT EXISTS (
                 SELECT 1 FROM main.display_record_totals
                 WHERE singleton = 1 AND (record_count, pull_bytes) = (
                     SELECT count(*), coalesce(sum(length(pull_bytes)), 0)
                     FROM main.display_records
                 )
             )",
            [],
            |row| row.get(0),
        )?;
    tx.commit()?;
    Ok(current)
}

fn totals(conn: &Connection) -> rusqlite::Result<(usize, usize)> {
    conn.query_row(
        "SELECT record_count, pull_bytes FROM display_record_totals WHERE singleton = 1",
        [],
        |row| Ok((read_usize(row, 0)?, read_usize(row, 1)?)),
    )
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as i64
}

fn available(conn: &Connection) -> rusqlite::Result<bool> {
    if conn.is_readonly("main")? {
        return Ok(false);
    }
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='display_records')",
        [],
        |row| row.get(0),
    )
}

/// Reclaim one bounded page without loading any tool output into memory.
pub(crate) fn sweep(conn: &Connection, now_ms: i64) -> rusqlite::Result<usize> {
    if !available(conn)? {
        return Ok(0);
    }
    let rows = conn
        .prepare(&format!(
            "SELECT record_id, length(pull_bytes) FROM display_records
             WHERE {EXPIRY} < ?1 ORDER BY {EXPIRY}, record_id LIMIT ?2"
        ))?
        .query_map(params![now_ms, bind_usize(SWEEP_LIMIT)?], |row| {
            Ok((row.get::<_, String>(0)?, read_usize(row, 1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let (mut count, mut bytes) = (0, 0);
    for (id, size) in &rows {
        let deleted = conn.execute(
            &format!("DELETE FROM display_records WHERE record_id=?1 AND {EXPIRY} < ?2"),
            params![id, now_ms],
        )?;
        count += deleted;
        bytes += deleted * size;
    }
    if count > 0 {
        let mut evictions = EVICTIONS.lock();
        if let Some((total_count, total_bytes)) = evictions.record(Instant::now(), count, bytes) {
            log::info!("display store eviction: reason=expired total_count={total_count} total_bytes={total_bytes}");
        }
    }
    Ok(count)
}

/// False means protected capacity is full: the caller must defer the wake,
/// without interfering with the independent display.write push.
pub fn persist(conn: &Connection, id: &str, bytes: &[u8], now_ms: i64) -> rusqlite::Result<bool> {
    if !available(conn)? {
        tracing::warn!(
            reason = "unavailable",
            record_count = 1,
            incoming_bytes = bytes.len(),
            "display store deferred a record"
        );
        return Ok(false);
    }
    // IMMEDIATE takes the write lock now, so the busy timeout applies. A
    // deferred transaction that reads first fails at once with
    // SQLITE_BUSY_SNAPSHOT if another connection commits before the INSERT.
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    // An expired record that no sweep has reached yet must not stop a new one
    // with the same id.
    remove_if_expired(&tx, id, now_ms)?;
    let existing: Option<Vec<u8>> = tx
        .query_row(
            "SELECT pull_bytes FROM display_records WHERE record_id=?1",
            [id],
            |row| row.get(0),
        )
        .optional()?;
    let is_new = existing.is_none();
    if let Some(existing) = existing {
        if existing != bytes {
            tracing::warn!(
                reason = "conflicting_bytes",
                record_count = 1,
                incoming_bytes = bytes.len(),
                "display store deferred a record"
            );
            tx.commit()?;
            return Ok(false);
        }
    } else {
        let (mut count, mut used) = totals(&tx)?;
        // Expired records may still take up room. Reclaim only as many pages
        // as admission needs; protected rows are never victims.
        while (count >= MAX_RECORDS || used.saturating_add(bytes.len()) > MAX_BYTES)
            && sweep(&tx, now_ms)? > 0
        {
            (count, used) = totals(&tx)?;
        }
        if count >= MAX_RECORDS || used.saturating_add(bytes.len()) > MAX_BYTES {
            if DEFERRED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) == 0 {
                tracing::warn!(reason = "protected_capacity", record_count = count, stored_bytes = used,
                    incoming_bytes = bytes.len(), "display store is full; further deferrals are counted until a record is admitted");
            }
            tx.commit()?;
            return Ok(false);
        }
    }
    #[cfg(test)]
    run_before_insert();
    // Each publish attempt gets a fresh unacknowledged window. An uncertain
    // publish result must not shorten protection for a wake the bus accepted.
    tx.execute(
        "INSERT INTO display_records(record_id,pull_bytes,announced_at_ms,wake_acked_at_ms)
         VALUES (?1,?2,?3,NULL)
         ON CONFLICT(record_id) DO UPDATE SET announced_at_ms=excluded.announced_at_ms,
           wake_acked_at_ms=NULL",
        params![id, bytes, now_ms],
    )?;
    // Row ids count up with each new record, so they tell every 64th one
    // without a counter that each process or connection would have to keep.
    if is_new && tx.last_insert_rowid() % SWEEP_EVERY == 0 {
        for _ in 0..SWEEP_PAGES {
            if sweep(&tx, now_ms)? < SWEEP_LIMIT {
                break;
            }
        }
    }
    tx.commit()?;
    let deferred = DEFERRED.swap(0, std::sync::atomic::Ordering::Relaxed);
    if deferred > 0 {
        log::info!("display store admitting again after {deferred} deferred wake(s)");
    }
    Ok(true)
}

/// Stage an ordinary display record without waiting on the shared connection
/// or SQLite's write lock. In either case the caller retains it for retry.
pub fn try_stage(
    db: &super::DbMutex,
    id: &str,
    bytes: &[u8],
    now_ms: i64,
    on_stored: impl Fn(),
) -> bool {
    matches!(
        super::maintenance_write(db, Duration::ZERO, |conn| {
            let stored = persist(conn, id, bytes, now_ms)?;
            if stored {
                on_stored();
            }
            Ok(stored)
        }),
        Ok(true)
    )
}

fn remove_if_expired(conn: &Connection, id: &str, now_ms: i64) -> rusqlite::Result<()> {
    conn.execute(
        &format!("DELETE FROM display_records WHERE record_id=?1 AND {EXPIRY} < ?2"),
        params![id, now_ms],
    )?;
    Ok(())
}

/// Record when the bus accepted each wake, in one commit. Records that are
/// gone are skipped.
pub fn acknowledged_together<'a>(
    conn: &Connection,
    wakes: impl IntoIterator<Item = (&'a str, i64)>,
) -> rusqlite::Result<()> {
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    {
        let mut update =
            tx.prepare("UPDATE display_records SET wake_acked_at_ms=?2 WHERE record_id=?1")?;
        for (id, acked_at_ms) in wakes {
            update.execute(params![id, acked_at_ms])?;
        }
    }
    tx.commit()
}

/// [`acknowledged_together`] for a stopping process: it waits at most about
/// `budget` for the connection and for other writers.
pub fn acknowledged_at_stop(
    db: &super::DbMutex,
    wakes: &std::collections::HashMap<String, i64>,
    budget: Duration,
) -> Result<(), String> {
    let deadline = Instant::now() + budget;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let written = super::maintenance_write(db, remaining, |conn| {
            acknowledged_together(conn, wakes.iter().map(|(id, at)| (id.as_str(), *at)))
        });
        match written {
            Ok(()) => return Ok(()),
            Err(super::MaintenanceWriteError::MutexHeld) if !remaining.is_zero() => {
                std::thread::sleep(remaining.min(Duration::from_millis(5)));
            }
            Err(super::MaintenanceWriteError::MutexHeld) => {
                return Err("the connection stayed in use".to_string())
            }
            Err(super::MaintenanceWriteError::Poisoned) => {
                return Err("database mutex poisoned".to_string())
            }
            Err(
                super::MaintenanceWriteError::Busy(error)
                | super::MaintenanceWriteError::Failed(error),
            ) => return Err(error.to_string()),
        }
    }
}

pub fn acknowledged(conn: &Connection, id: &str, now_ms: i64) -> rusqlite::Result<()> {
    let updated = conn.execute(
        "UPDATE display_records SET wake_acked_at_ms=?2 WHERE record_id=?1",
        params![id, now_ms],
    )?;
    if updated != 1 {
        return Err(rusqlite::Error::QueryReturnedNoRows);
    }
    Ok(())
}

pub fn read(conn: &Connection, id: &str, now_ms: i64) -> rusqlite::Result<Option<Vec<u8>>> {
    if !available(conn)? {
        return Ok(None);
    }
    conn.query_row(
        &format!("SELECT pull_bytes FROM display_records WHERE record_id=?1 AND {EXPIRY} >= ?2"),
        params![id, now_ms],
        |row| row.get(0),
    )
    .optional()
}

/// Keep the original record and its publication receipt on a replay of the
/// same shell result. The record key is already fixed for that event.
pub fn persist_awaited_notice(
    conn: &Connection,
    id: &str,
    bytes: &[u8],
    now_ms: i64,
) -> rusqlite::Result<bool> {
    if read(conn, id, now_ms)?.is_some() {
        return Ok(true);
    }
    persist(conn, id, bytes, now_ms)
}

pub fn prepare_awaited_notice(
    conn: &Connection,
    id: &str,
    bytes: &[u8],
    now_ms: i64,
) -> rusqlite::Result<bool> {
    if read(conn, id, now_ms)?.is_some() {
        return Ok(true);
    }
    // A late database job may commit after the caller's card deadline. Store
    // it under a draft ID so the publisher cannot announce it unless the
    // orchestrator request links to the card.
    persist_awaited_notice(conn, &format!("draft:{id}"), bytes, now_ms)
}

pub fn commit_awaited_notice(conn: &Connection, id: &str, now_ms: i64) -> rusqlite::Result<bool> {
    if !available(conn)? {
        return Ok(false);
    }
    if read(conn, id, now_ms)?.is_some() {
        return Ok(true);
    }
    remove_if_expired(conn, id, now_ms)?;
    // A zero announcement timestamp marks a readable card that does not yet
    // have a pointer in an orchestrator request. It is not a pending wake.
    Ok(conn.execute(
        &format!(
            "UPDATE display_records SET record_id=?1, announced_at_ms=0, wake_acked_at_ms=?3
            WHERE record_id=?2 AND {EXPIRY} >= ?3
              AND NOT EXISTS (SELECT 1 FROM display_records WHERE record_id=?1)"
        ),
        params![id, format!("draft:{id}"), now_ms],
    )? == 1)
}

pub fn activate_awaited_notice(conn: &Connection, id: &str, now_ms: i64) -> rusqlite::Result<()> {
    if available(conn)? {
        conn.execute(
            "UPDATE display_records SET announced_at_ms=?2, wake_acked_at_ms=NULL
            WHERE record_id=?1 AND announced_at_ms=0",
            params![id, now_ms],
        )?;
    }
    Ok(())
}

pub fn discard_unlinked_notice(conn: &Connection, id: &str) -> rusqlite::Result<()> {
    if available(conn)? {
        conn.execute("DELETE FROM display_records WHERE record_id=?1 OR (record_id=?2 AND announced_at_ms=0)",
            params![format!("draft:{id}"), id])?;
    }
    Ok(())
}

// Linked awaited notices always use the durable queue. Other notices use it
// only after a restart; the running writer already queues its own wakes.
// A zero timestamp marks an unlinked notice, not an announcement to replay.
const PENDING_NOTICE_FILTER: &str = "record_id >= 'notice:' AND record_id < 'notice;'
    AND wake_acked_at_ms IS NULL AND announced_at_ms > 0 AND announced_at_ms + 86400000 >= ?1
    AND (announced_at_ms < ?2 OR (record_id >= ?3 AND record_id < 'notice:awaited;'))";

/// Select by key order so the prefix scan can stop without sorting by time.
pub fn pending_notice(
    conn: &Connection,
    now_ms: i64,
    writer_started_at_ms: i64,
    deferred: &[String],
) -> rusqlite::Result<Option<String>> {
    if !available(conn)? {
        return Ok(None);
    }
    conn.query_row(
        &format!(
            "SELECT record_id FROM display_records WHERE {PENDING_NOTICE_FILTER}
               AND record_id NOT IN (SELECT value FROM json_each(?4))
             ORDER BY record_id LIMIT 1"
        ),
        params![
            now_ms,
            writer_started_at_ms,
            AWAITED_NOTICE_PREFIX,
            serde_json::to_string(deferred).expect("record ids are serializable")
        ],
        |row| row.get(0),
    )
    .optional()
}

pub fn count_pending_notices(
    conn: &Connection,
    now_ms: i64,
    writer_started_at_ms: i64,
) -> rusqlite::Result<usize> {
    if !available(conn)? {
        return Ok(0);
    }
    conn.query_row(
        &format!("SELECT count(*) FROM display_records WHERE {PENDING_NOTICE_FILTER}"),
        params![now_ms, writer_started_at_ms, AWAITED_NOTICE_PREFIX],
        |row| read_usize(row, 0),
    )
}

/// Runs between `persist`'s capacity reads and its INSERT, so a test can
/// commit a write from a second connection inside that window.
#[cfg(test)]
type BeforeInsertHook = Box<dyn FnOnce()>;
#[cfg(test)]
thread_local! {
    static BEFORE_INSERT: std::cell::RefCell<Option<BeforeInsertHook>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn run_before_insert() {
    let hook = BEFORE_INSERT.with(|slot| slot.borrow_mut().take());
    if let Some(hook) = hook {
        hook();
    }
}

#[cfg(test)]
mod tests;

#[cfg(feature = "test-support")]
pub mod test_support {
    pub const MAX_RECORDS: usize = super::MAX_RECORDS;

    pub fn current_schema_version(conn: &rusqlite::Connection) -> rusqlite::Result<u32> {
        super::super::current_schema_version(conn)
    }

    pub fn available(conn: &rusqlite::Connection) -> rusqlite::Result<bool> {
        super::available(conn)
    }

    pub fn run_migrations_supported(
        conn: &mut rusqlite::Connection,
        supported: u32,
    ) -> Result<u32, super::super::OpenError> {
        super::super::run_migrations_supported(conn, supported)
    }
}
