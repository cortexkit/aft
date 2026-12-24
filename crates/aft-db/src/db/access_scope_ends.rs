//! When each scope ended, so old scope-end tombstones can be pruned.
//!
//! A tombstone (`access_scopes.ended=1`) keeps a late bind or catalog from
//! reviving an ended epoch, and keeps `head_policy_scope` from falling back
//! to an older live epoch. Both risks last only a short time after the end,
//! but `access_scopes` records no end time, and adding a column would change
//! its table format. This optional side table holds the time instead. Older
//! AFT database readers ignore it, so installing it changes neither the
//! schema version nor the minimum supported reader version; a build without
//! it leaves its new tombstones without an end time, and they get the time
//! this build first sees them.

use super::access_grants::ScopeKey;
use super::{DbMutex, MaintenanceWriteError};
use rusqlite::{params, Connection, Transaction, TransactionBehavior};
use std::time::Duration;

/// How long a tombstone outlives its end before it may be pruned.
pub const RETENTION_MS: i64 = 7 * 24 * 60 * 60 * 1_000;
/// Tombstones stamped or pruned per maintenance pass, so one pass stays short
/// however large the backlog is.
const BATCH: i64 = 256;
/// Tombstones written per transaction. Tool calls wait while one runs, so it
/// must stay short even when each tombstone's pages come from the disk.
const STEP: usize = 4;
/// End-time rows one maintenance pass examines for pruning. Some expired
/// tombstones must stay (see [`PRUNABLE`]), so a search that ran until it
/// found a prunable one could read all of them on every pass. Instead each
/// pass examines the next rows after a saved cursor and the next pass
/// continues from there.
const SCAN: i64 = 2_000;
/// `host_state` key holding the prune scan's position in
/// `idx_access_scope_ends_at`, as `ended_at_ms:rowid` of the last row
/// examined, followed by `:examined:removed`, the rows handled since the scan
/// last started from the oldest end. Absent means the next pass starts there.
const PRUNE_CURSOR_KEY: &str = "aft.access_scope_ends.prune_cursor";
/// Tombstones one maintenance pass examines for a missing end time. Every
/// confirmed end records its time, so in steady state no tombstone lacks
/// one, and a search for one would read every tombstone on every pass to
/// prove that. Only tombstones written by a build without this table lack a
/// time, so a slow cycle over them in bounded windows is enough.
const STAMP_SCAN: i64 = 2_000;
/// `host_state` key holding the stamping scan's position in
/// `idx_access_scopes_tombstones`, as the JSON array `[owner, scope_ref,
/// epoch]` of the last tombstone examined. Absent means the next pass starts
/// from the first tombstone. After the last tombstone it holds the number of
/// milliseconds since 1970 at which the next cycle may start.
const STAMP_CURSOR_KEY: &str = "aft.access_scope_ends.stamp_cursor";
/// Pause between two cycles of the stamping scan. It finds something only
/// while a build without the end-time table is in use, so without the pause
/// every maintenance pass would read thousands of index entries for nothing.
const STAMP_REST_MS: i64 = 60 * 60 * 1_000;

pub(super) fn install(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS access_scope_ends (
             owner TEXT NOT NULL, scope_ref TEXT NOT NULL, epoch TEXT NOT NULL,
             ended_at_ms INTEGER NOT NULL,
             PRIMARY KEY (owner, scope_ref, epoch)
         );
         CREATE INDEX IF NOT EXISTS idx_access_scope_ends_at ON access_scope_ends (ended_at_ms);
         CREATE TABLE IF NOT EXISTS access_scope_pruned_through (
             owner TEXT NOT NULL, scope_ref TEXT NOT NULL, epoch TEXT NOT NULL,
             PRIMARY KEY (owner, scope_ref)
         ) WITHOUT ROWID;
         -- Finding tombstones without an end time must not read every live
         -- scope's stored configuration. `ended` is a key column only so
         -- the index covers these lookups.
         CREATE INDEX IF NOT EXISTS idx_access_scopes_tombstones
             ON access_scopes (owner, scope_ref, epoch, ended) WHERE ended!=0;",
    )
}

/// Record when a confirmed scope end happened. A repeated end of the same
/// epoch keeps the first time.
pub(crate) fn record(conn: &Connection, key: &ScopeKey, now_ms: i64) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT OR IGNORE INTO access_scope_ends(owner,scope_ref,epoch,ended_at_ms) VALUES (?1,?2,?3,?4)",
        params![key.owner, key.scope_ref, key.epoch.to_string(), now_ms],
    )?;
    Ok(())
}

/// A tombstone may go once its end is older than the retention window. It
/// stays while an older epoch of the same scope reference is still live:
/// without it, `head_policy_scope` could resolve a request between the two
/// epochs to that older live epoch. `s` is the tombstone row.
///
/// The newest epoch's tombstone goes like any other. Most scopes only ever
/// have one epoch, so keeping the newest would keep almost every tombstone
/// forever. The epoch stays refused without its row: the transaction that
/// deletes the row records the epoch in `access_scope_pruned_through`, and
/// `register_scope`, `scope_ended` and the owner move treat every epoch at or
/// below that mark as ended. Every other reader needs a row with `ended=0`.
///
/// Releases v0.65.0 to v0.68.1 open this schema version without knowing the
/// mark. After a rollback to one of them, such an epoch could register again,
/// but only if the daemon still attested a scope that ended longer ago than
/// the retention window.
const PRUNABLE: &str = "s.ended!=0
    AND NOT EXISTS (SELECT 1 FROM access_scopes AS o INDEXED BY idx_access_scopes_live WHERE o.owner=s.owner AND o.scope_ref=s.scope_ref
        AND o.ended=0
        AND (length(o.epoch)<length(s.epoch) OR (length(o.epoch)=length(s.epoch) AND o.epoch<s.epoch)))";

/// One tombstone's key, as stored: owner, scope reference, epoch text.
type TombstoneKey = (String, String, String);

/// Position of an end-time row in `idx_access_scope_ends_at`: end time, rowid.
type EndPosition = (i64, i64);

/// End-time rows handled since the prune scan last started from the oldest
/// end. Saved with the cursor, because a backlog takes many maintenance passes
/// and can outlive the process.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct PruneCounts {
    examined: u64,
    removed: u64,
}

/// One bounded maintenance pass: examine up to [`STAMP_SCAN`] tombstones
/// from where the previous pass stopped and give up to [`BATCH`] of those
/// without an end time the current time as first seen, then examine up to
/// [`SCAN`] expired end times from where the previous pass stopped and
/// delete up to [`BATCH`] of their tombstones that may go, with their
/// end-time rows and any paired tombstones under the retired owner. Returns
/// how many tombstones were deleted.
///
/// Examining thousands of rows can wait seconds for the disk, and every tool
/// call in the process needs the shared connection. So the rows are examined
/// on a separate read-only connection, and `db` is locked only for write
/// transactions of at most [`STEP`] rows, each of which checks its rows
/// again. A pass that can't open the second connection does nothing; the
/// tombstones wait for a later pass.
pub(crate) fn sweep(
    db: &DbMutex,
    now_ms: i64,
    wait: Duration,
) -> Result<usize, MaintenanceWriteError> {
    sweep_observed(db, now_ms, wait, || {})
}

/// [`sweep`], calling `during_read` once the read-only connection's snapshot
/// is fixed and before the rows are examined.
fn sweep_observed(
    db: &DbMutex,
    now_ms: i64,
    wait: Duration,
    during_read: impl FnOnce(),
) -> Result<usize, MaintenanceWriteError> {
    let path = super::patient_maintenance_write(db, wait, |conn| {
        Ok(conn
            .path()
            .filter(|path| !path.is_empty())
            .map(std::path::PathBuf::from))
    })?;
    let Some(path) = path else {
        crate::slog_debug!("scope tombstone retention skipped: the database has no file");
        return Ok(0);
    };
    let reader = match super::open_readonly(&path) {
        Ok(reader) => reader,
        Err(error) => {
            crate::slog_debug!(
                "scope tombstone retention skipped: read-only connection failed: {error}"
            );
            return Ok(0);
        }
    };
    let (unstamped, prunable, counts) = (|| {
        let snapshot = reader.unchecked_transaction()?;
        let stamp_start = stamp_cursor(&snapshot)?;
        let (prune_start, counts) = prune_progress(&snapshot)?;
        during_read();
        let unstamped = if stamping_rests(&snapshot, now_ms)? {
            None
        } else {
            Some(read_unstamped(&snapshot, stamp_start)?)
        };
        let prunable = read_prunable(&snapshot, prune_start, now_ms)?;
        snapshot.commit()?;
        Ok((unstamped, prunable, counts))
    })()
    .map_err(MaintenanceWriteError::Failed)?;
    drop(reader);

    let mut on_shared = |step: Step<'_>| {
        let result = super::patient_maintenance_write(db, wait, |conn| step(conn));
        // The mutex isn't fair: without a pause this thread could take it
        // again before a waiting tool call wakes up.
        std::thread::sleep(super::MAINTENANCE_STEP_PAUSE);
        result
    };
    if let Some(unstamped) = &unstamped {
        write_stamps(unstamped, now_ms, &mut on_shared)?;
    }
    write_prune(&prunable, counts, now_ms, &mut on_shared)
}

/// A write to run in one hold of the shared connection. It may run more than
/// once, because an attempt that finds the database busy is repeated.
type Step<'a> = &'a mut dyn FnMut(&Connection) -> rusqlite::Result<usize>;

/// What one scan found: the tombstones to write, and where the next pass
/// continues.
struct Window<C> {
    due: Vec<TombstoneKey>,
    /// Rows read to find them. Only the tests read it.
    #[cfg_attr(not(test), allow(dead_code))]
    examined: usize,
    /// Rows up to `next`, or all of `examined` when the scan reached the end.
    /// The next pass does not read these again.
    passed: usize,
    start: Option<C>,
    next: Option<C>,
}

/// Examine the next [`STAMP_SCAN`] tombstones after `start`, in
/// `idx_access_scopes_tombstones` order, for up to [`BATCH`] without an end
/// time. Past the last tombstone, the next pass starts again from the first.
fn read_unstamped(
    conn: &Connection,
    start: Option<TombstoneKey>,
) -> rusqlite::Result<Window<TombstoneKey>> {
    // The partial index holds only tombstones and covers this query, so the
    // window reads neither live scopes nor any stored configuration.
    let window_sql = |range: &str, limit: &str| {
        format!(
            "SELECT s.owner, s.scope_ref, s.epoch, NOT EXISTS (
                 SELECT 1 FROM access_scope_ends AS e
                 WHERE e.owner=s.owner AND e.scope_ref=s.scope_ref AND e.epoch=s.epoch)
             FROM access_scopes AS s INDEXED BY idx_access_scopes_tombstones
             WHERE s.ended!=0 {range}
             ORDER BY s.owner, s.scope_ref, s.epoch LIMIT {limit}"
        )
    };
    let row = |row: &rusqlite::Row<'_>| {
        Ok((
            (
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ),
            row.get::<_, bool>(3)?,
        ))
    };
    let window = match &start {
        Some((owner, scope_ref, epoch)) => conn
            .prepare(&window_sql(
                "AND (s.owner, s.scope_ref, s.epoch) > (?1, ?2, ?3)",
                "?4",
            ))?
            .query_map(params![owner, scope_ref, epoch, STAMP_SCAN], row)?
            .collect::<rusqlite::Result<Vec<_>>>()?,
        None => conn
            .prepare(&window_sql("", "?1"))?
            .query_map(params![STAMP_SCAN], row)?
            .collect::<rusqlite::Result<Vec<_>>>()?,
    };
    let examined = window.len();
    let mut passed = examined;
    let mut due = Vec::new();
    let mut next = (examined as i64 == STAMP_SCAN)
        .then(|| window.last().map(|(key, _)| key.clone()))
        .flatten();
    for (index, (key, unstamped)) in window.into_iter().enumerate() {
        if unstamped {
            due.push(key.clone());
            if due.len() as i64 == BATCH {
                // Continue right after the last tombstone this pass handles.
                next = Some(key);
                passed = index + 1;
                break;
            }
        }
    }
    Ok(Window {
        due,
        examined,
        passed,
        start,
        next,
    })
}

/// Give the window's tombstones the current time and save where to continue.
/// Returns how many got a time.
fn write_stamps<E>(
    window: &Window<TombstoneKey>,
    now_ms: i64,
    on_shared: &mut impl FnMut(Step<'_>) -> Result<usize, E>,
) -> Result<usize, E> {
    let mut stamped = 0;
    for keys in window.due.chunks(STEP) {
        stamped += on_shared(&mut |conn| {
            let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
            let mut stamped = 0;
            for (owner, scope_ref, epoch) in keys {
                stamped += tx.execute(
                    "INSERT OR IGNORE INTO access_scope_ends(owner,scope_ref,epoch,ended_at_ms)
                     SELECT owner,scope_ref,epoch,?4 FROM access_scopes
                     WHERE owner=?1 AND scope_ref=?2 AND epoch=?3 AND ended!=0",
                    params![owner, scope_ref, epoch, now_ms],
                )?;
            }
            tx.commit()?;
            Ok(stamped)
        })?;
    }
    on_shared(&mut |conn| {
        let next = match &window.next {
            Some(key) => serde_json::to_string(key)
                .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?,
            None => now_ms.saturating_add(STAMP_REST_MS).to_string(),
        };
        save_cursor(conn, STAMP_CURSOR_KEY, Some(&next), now_ms)
    })?;
    Ok(stamped)
}

/// The saved stamping scan position, or `None` to start from the first
/// tombstone. An unreadable value also starts over, which is always safe.
fn stamp_cursor(conn: &Connection) -> rusqlite::Result<Option<TombstoneKey>> {
    Ok(super::state::get_host_state(conn, STAMP_CURSOR_KEY)?
        .and_then(|value| serde_json::from_str(&value).ok()))
}

/// Whether the stamping scan finished a cycle less than [`STAMP_REST_MS`] ago.
/// A time further ahead than that means the clock was set back: don't wait.
fn stamping_rests(conn: &Connection, now_ms: i64) -> rusqlite::Result<bool> {
    Ok(super::state::get_host_state(conn, STAMP_CURSOR_KEY)?
        .and_then(|value| value.parse::<i64>().ok())
        .is_some_and(|until| (1..=STAMP_REST_MS).contains(&until.saturating_sub(now_ms))))
}

/// Examine the next [`SCAN`] expired end-time rows after `start` for up to
/// [`BATCH`] tombstones that may go. Past the newest expired end, the next
/// pass starts again from the oldest.
fn read_prunable(
    conn: &Connection,
    start: Option<EndPosition>,
    now_ms: i64,
) -> rusqlite::Result<Window<EndPosition>> {
    let cutoff = now_ms.saturating_sub(RETENTION_MS);
    // Continue after the cursor in index order: first the rest of the
    // cursor's own end time, then later end times. Each query's conditions
    // on `e` are an index range, so SQLite reads no end-time row it does not
    // return, and `PRUNABLE` is only selected, never filtered on. A single
    // row-value comparison would be shorter, but SQLite does not always
    // turn one that includes the rowid into an index range. Both lookups per
    // row stay inside their index: a scope's table row can sit alone on a page
    // that once held its configuration, so thousands of them are thousands of
    // reads from the disk.
    let window_sql = |range: &str| {
        format!(
            "SELECT e.ended_at_ms, e.rowid, e.owner, e.scope_ref, e.epoch, EXISTS (
                 SELECT 1 FROM access_scopes AS s INDEXED BY idx_access_scopes_tombstones
                 WHERE s.owner=e.owner AND s.scope_ref=e.scope_ref AND s.epoch=e.epoch
                 AND {PRUNABLE})
             FROM access_scope_ends AS e INDEXED BY idx_access_scope_ends_at
             WHERE {range} ORDER BY e.ended_at_ms, e.rowid LIMIT ?3"
        )
    };
    let read = |range: &str, from: i64, to: i64, limit: i64| {
        conn.prepare(&window_sql(range))?
            .query_map(params![from, to, limit], |row| {
                Ok((
                    (row.get::<_, i64>(0)?, row.get::<_, i64>(1)?),
                    (
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                    ),
                    row.get::<_, bool>(5)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()
    };
    let mut window = match start {
        Some((at, rowid)) if at <= cutoff => {
            read("e.ended_at_ms=?1 AND e.rowid>?2", at, rowid, SCAN)?
        }
        _ => Vec::new(),
    };
    let after_at = start.map_or(i64::MIN, |(at, _)| at);
    let rest = SCAN - window.len() as i64;
    if rest > 0 {
        window.extend(read(
            "e.ended_at_ms>?1 AND e.ended_at_ms<=?2",
            after_at,
            cutoff,
            rest,
        )?);
    }
    let examined = window.len();
    let mut passed = examined;
    let mut due = Vec::new();
    let mut next = (examined as i64 == SCAN)
        .then(|| window.last().map(|(at, ..)| *at))
        .flatten();
    for (index, (at, key, prunable)) in window.into_iter().enumerate() {
        if prunable {
            due.push(key);
            if due.len() as i64 == BATCH {
                // Continue right after the last tombstone this pass handles.
                next = Some(at);
                passed = index + 1;
                break;
            }
        }
    }
    Ok(Window {
        due,
        examined,
        passed,
        start,
        next,
    })
}

/// Delete the window's tombstones that may still go and save where to
/// continue. Returns how many were deleted. `counts` is what earlier passes
/// handled since the scan started over. When this pass reaches the newest
/// expired end, one line reports the totals.
fn write_prune<E>(
    window: &Window<EndPosition>,
    mut counts: PruneCounts,
    now_ms: i64,
    on_shared: &mut impl FnMut(Step<'_>) -> Result<usize, E>,
) -> Result<usize, E> {
    let cutoff = now_ms.saturating_sub(RETENTION_MS);
    let mut pruned = 0;
    for keys in window.due.chunks(STEP) {
        pruned += on_shared(&mut |conn| prune_step(conn, keys, cutoff))?;
    }
    counts.examined += window.passed as u64;
    counts.removed += pruned as u64;
    if window.next != window.start {
        on_shared(&mut |conn| {
            let next = window
                .next
                .map(|(at, rowid)| format!("{at}:{rowid}:{}:{}", counts.examined, counts.removed));
            save_cursor(conn, PRUNE_CURSOR_KEY, next.as_deref(), now_ms)
        })?;
    }
    if window.next.is_none() && counts.examined > 0 {
        let line = format!(
            "ended scope retention pass: examined={} removed={} remaining={}",
            counts.examined,
            counts.removed,
            counts.examined.saturating_sub(counts.removed)
        );
        if counts.removed > 0 {
            crate::slog_info!("{line}");
        } else {
            crate::slog_debug!("{line}");
        }
    }
    Ok(pruned)
}

/// Delete those of `keys` that may go now, in one transaction.
fn prune_step(conn: &Connection, keys: &[TombstoneKey], cutoff: i64) -> rusqlite::Result<usize> {
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let mut pruned = 0;
    let (retired_owner, current_owner) = super::access_grants::prefrontal_owner_keys();
    for (owner, scope_ref, epoch) in keys {
        // The keys were chosen from an older snapshot. Check everything again
        // under the write lock: since then the scope can have come back or
        // ended anew, or an older epoch can have become live, which requests
        // must not reach while this tombstone stands above it.
        let deleted = tx.execute(
            &format!(
                "DELETE FROM access_scopes WHERE rowid IN (
                     SELECT s.rowid FROM access_scopes AS s
                     WHERE s.owner=?1 AND s.scope_ref=?2 AND s.epoch=?3 AND {PRUNABLE}
                     AND EXISTS (SELECT 1 FROM access_scope_ends AS e
                         WHERE e.owner=s.owner AND e.scope_ref=s.scope_ref AND e.epoch=s.epoch
                         AND e.ended_at_ms<=?4))"
            ),
            params![owner, scope_ref, epoch, cutoff],
        )?;
        if deleted == 0 {
            continue;
        }
        finish_prune(&tx, owner, scope_ref, epoch)?;
        pruned += deleted;

        // The owner move kept a retired copy for rollback. Remove that copy
        // too, so the next writable open does not see another tombstone to move.
        if *owner == current_owner {
            let deleted = tx.execute(
                "DELETE FROM access_scopes WHERE owner=?1 AND scope_ref=?2 AND epoch=?3 AND ended!=0",
                params![retired_owner, scope_ref, epoch],
            )?;
            if deleted > 0 {
                finish_prune(&tx, retired_owner, scope_ref, epoch)?;
                pruned += deleted;
            }
        }
    }
    tx.commit()?;
    Ok(pruned)
}

/// Save where a scan continues, or that it starts over.
fn save_cursor(
    conn: &Connection,
    key: &str,
    next: Option<&str>,
    now_ms: i64,
) -> rusqlite::Result<usize> {
    match next {
        Some(next) => super::state::set_host_state(conn, key, next, now_ms).map(|_| 0),
        None => conn.execute("DELETE FROM host_state WHERE key=?1", [key]),
    }
}

fn finish_prune(
    tx: &Transaction<'_>,
    owner: &str,
    scope_ref: &str,
    epoch: &str,
) -> rusqlite::Result<()> {
    // Epochs are canonical decimal u64 strings. Compare length first
    // so ordering is numeric without SQLite's signed integer limit.
    tx.execute(
        "INSERT INTO access_scope_pruned_through(owner,scope_ref,epoch) VALUES (?1,?2,?3)
         ON CONFLICT(owner,scope_ref) DO UPDATE SET epoch=excluded.epoch
         WHERE (length(excluded.epoch),excluded.epoch) >
               (length(access_scope_pruned_through.epoch),access_scope_pruned_through.epoch)",
        params![owner, scope_ref, epoch],
    )?;
    tx.execute(
        "DELETE FROM access_scope_ends WHERE owner=?1 AND scope_ref=?2 AND epoch=?3",
        params![owner, scope_ref, epoch],
    )?;
    Ok(())
}

/// The saved prune scan position, or `None` to start from the oldest end, and
/// the rows handled to get there. An unreadable value also starts over, which
/// is always safe. A build that saved no counts leaves them at zero.
fn prune_progress(conn: &Connection) -> rusqlite::Result<(Option<EndPosition>, PruneCounts)> {
    Ok(super::state::get_host_state(conn, PRUNE_CURSOR_KEY)?
        .and_then(|value| {
            let mut parts = value.split(':');
            let position = (parts.next()?.parse().ok()?, parts.next()?.parse().ok()?);
            let mut count = || parts.next().and_then(|n| n.parse().ok()).unwrap_or(0);
            let counts = PruneCounts {
                examined: count(),
                removed: count(),
            };
            Some((Some(position), counts))
        })
        .unwrap_or_default())
}

/// Both scans on one connection, for tests that need no shared one.
#[cfg(test)]
pub(crate) fn sweep_on(conn: &Connection, now_ms: i64) -> rusqlite::Result<usize> {
    let mut run = |step: Step<'_>| step(conn);
    let unstamped = read_unstamped(conn, stamp_cursor(conn)?)?;
    write_stamps(&unstamped, now_ms, &mut run)?;
    let (start, counts) = prune_progress(conn)?;
    let prunable = read_prunable(conn, start, now_ms)?;
    write_prune(&prunable, counts, now_ms, &mut run)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::db::access_grants::{end_scope_grants, register_scope};

    /// What one scan and its writes did, run on one connection.
    #[derive(Debug, PartialEq, Eq)]
    struct Stamped {
        stamped: usize,
        examined: usize,
    }

    #[derive(Debug, PartialEq, Eq)]
    struct Pruned {
        pruned: usize,
        examined: usize,
    }

    fn stamp(conn: &Connection, now_ms: i64) -> rusqlite::Result<Stamped> {
        let window = read_unstamped(conn, stamp_cursor(conn)?)?;
        Ok(Stamped {
            stamped: write_stamps(&window, now_ms, &mut |step: Step<'_>| step(conn))?,
            examined: window.examined,
        })
    }

    fn prune(conn: &Connection, now_ms: i64) -> rusqlite::Result<Pruned> {
        let (start, counts) = prune_progress(conn)?;
        let window = read_prunable(conn, start, now_ms)?;
        Ok(Pruned {
            pruned: write_prune(&window, counts, now_ms, &mut |step: Step<'_>| step(conn))?,
            examined: window.examined,
        })
    }

    const WAIT: Duration = Duration::from_secs(10);

    fn shared(dir: &std::path::Path) -> DbMutex {
        DbMutex::new(crate::db::open(&dir.join("aft.db")).unwrap())
    }

    /// Insert scopes given as `(scope_ref, epoch, ended_at)`; `None` is live.
    fn insert_scopes(conn: &Connection, rows: &[(&str, &str, Option<i64>)]) {
        for (scope_ref, epoch, ended_at) in rows {
            conn.execute(
                "INSERT INTO access_scopes(owner,scope_ref,epoch,config,ended)
                 VALUES ('owner',?1,?2,'{}',?3)",
                params![scope_ref, epoch, ended_at.is_some()],
            )
            .unwrap();
            if let Some(at) = ended_at {
                conn.execute(
                    "INSERT INTO access_scope_ends(owner,scope_ref,epoch,ended_at_ms)
                     VALUES ('owner',?1,?2,?3)",
                    params![scope_ref, epoch, at],
                )
                .unwrap();
            }
        }
    }

    #[test]
    fn scans_leave_the_shared_connection_free_and_writes_hold_it_briefly() {
        use crate::db::connection_mutex::test_support::record_holds;
        let dir = tempfile::tempdir().unwrap();
        let db = shared(dir.path());
        let prunable = 3 * STEP + 1;
        {
            let conn = db.lock().unwrap();
            for index in 0..prunable {
                let scope_ref = format!("w{index:03}");
                insert_scopes(
                    &conn,
                    &[(&scope_ref, "1", Some(0)), (&scope_ref, "2", None)],
                );
            }
        }
        let mut free_during_read = false;
        let (pruned, holds) = record_holds(|| {
            sweep_observed(&db, RETENTION_MS + 1, WAIT, || {
                free_during_read = !db.is_held();
            })
            .unwrap()
        });
        assert!(free_during_read, "the scan ran with the shared lock held");
        assert_eq!(pruned, prunable);
        // One hold for the path, one for the end of the stamping cycle, one
        // per step, and no scan in any of them. A step runs its transaction, a
        // delete per key and the two statements that follow each delete,
        // besides the two busy-wait settings.
        assert_eq!(holds.len(), 2 + prunable.div_ceil(STEP), "{holds:?}");
        for hold in &holds {
            assert!(
                hold.sql.statements <= 4 + 3 * STEP as u64
                    && !hold
                        .sql
                        .slowest_sql
                        .contains("access_scope_ends AS e INDEXED BY"),
                "{hold:?}"
            );
        }
    }

    #[test]
    fn a_scope_that_changed_after_the_scan_keeps_its_tombstone() {
        let dir = tempfile::tempdir().unwrap();
        let db = shared(dir.path());
        let now = 2 * RETENTION_MS;
        insert_scopes(
            &db.lock().unwrap(),
            &[
                ("back", "1", Some(0)),
                ("back", "2", None),
                ("ended-anew", "1", Some(0)),
                ("ended-anew", "2", None),
                ("fence", "2", Some(0)),
                ("fence", "3", None),
                ("only", "1", Some(0)),
                ("only-ended-anew", "1", Some(0)),
                ("unused", "1", Some(0)),
                ("unused", "2", None),
            ],
        );
        let pruned = sweep_observed(&db, now, WAIT, || {
            let conn = db.lock().unwrap();
            conn.execute(
                "UPDATE access_scopes SET ended=0 WHERE scope_ref='back' AND epoch='1'",
                [],
            )
            .unwrap();
            conn.execute(
                "UPDATE access_scope_ends SET ended_at_ms=?1 WHERE scope_ref LIKE '%ended-anew'",
                [now],
            )
            .unwrap();
            // Epoch 1 is live again, so epoch 2's tombstone must keep a request
            // between the two from reaching it.
            register_scope(&conn, &key("fence", 1), None, &Config::default()).unwrap();
        })
        .unwrap();
        assert_eq!(pruned, 2);
        let left: Vec<_> = scopes(&db.lock().unwrap())
            .into_iter()
            .map(|(scope_ref, epoch, ended, _)| format!("{scope_ref}:{epoch}:{ended}"))
            .collect();
        assert_eq!(
            left,
            [
                "back:1:false",
                "back:2:false",
                "ended-anew:1:true",
                "ended-anew:2:false",
                "fence:1:false",
                "fence:2:true",
                "fence:3:false",
                "only-ended-anew:1:true",
                "unused:2:false",
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_pass_without_a_read_only_connection_is_skipped_quietly() {
        let dir = tempfile::tempdir().unwrap();
        let db = shared(dir.path());
        insert_scopes(
            &db.lock().unwrap(),
            &[("w", "1", Some(0)), ("w", "2", None)],
        );
        let path = dir.path().join("aft.db");
        std::fs::rename(&path, dir.path().join("moved.db")).unwrap();
        let (pruned, lines) = crate::logging::capture_log_lines(|| {
            sweep_observed(&db, RETENTION_MS + 1, WAIT, || {
                panic!("nothing may be read")
            })
            .unwrap()
        });
        assert_eq!(pruned, 0);
        assert!(
            lines.iter().any(|line| line.starts_with("DEBUG ")
                && line.contains("scope tombstone retention skipped")),
            "{lines:?}"
        );
        assert_eq!(scopes(&db.lock().unwrap()).len(), 2);
    }

    fn key(scope_ref: &str, epoch: u64) -> ScopeKey {
        ScopeKey {
            owner: "owner".into(),
            scope_ref: scope_ref.into(),
            epoch,
        }
    }

    fn scopes(conn: &Connection) -> Vec<(String, String, bool, Option<i64>)> {
        conn.prepare(
            "SELECT s.scope_ref,s.epoch,s.ended!=0,e.ended_at_ms FROM access_scopes AS s
             LEFT JOIN access_scope_ends AS e USING (owner,scope_ref,epoch)
             ORDER BY s.scope_ref,s.epoch",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
    }

    fn row(
        scope_ref: &str,
        epoch: &str,
        ended: bool,
        at: Option<i64>,
    ) -> (String, String, bool, Option<i64>) {
        (scope_ref.into(), epoch.into(), ended, at)
    }

    #[test]
    fn scope_end_records_its_time_once() {
        let dir = tempfile::tempdir().unwrap();
        let conn = crate::db::open(&dir.path().join("aft.db")).unwrap();
        register_scope(&conn, &key("w", 1), None, &Config::default()).unwrap();
        end_scope_grants(&conn, &key("w", 1)).unwrap();
        let first: i64 = conn
            .query_row("SELECT ended_at_ms FROM access_scope_ends", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert!(first > 0);
        // A repeated end of the same epoch (one per actor root) keeps the time.
        conn.execute("UPDATE access_scope_ends SET ended_at_ms=5", [])
            .unwrap();
        end_scope_grants(&conn, &key("w", 1)).unwrap();
        assert_eq!(scopes(&conn), [row("w", "1", true, Some(5))]);
    }

    #[test]
    fn pruned_scope_epochs_cannot_be_registered_again() {
        use crate::db::access_grants::{resolve_scope, scope_config, scope_ended};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("aft.db");
        let conn = crate::db::open(&path).unwrap();
        let config = Config::default();
        for epoch in [9, 10, 11] {
            register_scope(&conn, &key("w", epoch), None, &config).unwrap();
            end_scope_grants(&conn, &key("w", epoch)).unwrap();
        }
        // Prune 10 before 9: processing the lower epoch must not lower the fence.
        conn.execute(
            "UPDATE access_scope_ends SET ended_at_ms=CASE epoch WHEN '10' THEN 0 ELSE 1 END",
            [],
        )
        .unwrap();
        assert_eq!(sweep_on(&conn, RETENTION_MS + 2).unwrap(), 3);
        assert_eq!(scopes(&conn), []);
        drop(conn);

        let conn = crate::db::open(&path).unwrap();
        for epoch in [11, 10, 9, 8] {
            let stale = key("w", epoch);
            register_scope(&conn, &stale, None, &config).unwrap();
            assert!(
                scope_config(&conn, &stale).unwrap().is_none(),
                "epoch {epoch}"
            );
            assert!(scope_ended(&conn, &stale).unwrap(), "epoch {epoch}");
        }
        assert_eq!(resolve_scope(&conn, "owner", "w").unwrap(), None);

        for fresh in [key("w", 12), key("other", 8)] {
            register_scope(&conn, &fresh, None, &config).unwrap();
            assert!(scope_config(&conn, &fresh).unwrap().is_some());
        }
    }

    #[test]
    fn tombstone_pruning_keeps_recent_ends_and_fences_above_a_live_epoch() {
        let dir = tempfile::tempdir().unwrap();
        let conn = crate::db::open(&dir.path().join("aft.db")).unwrap();
        let config = Config::default();
        let end_at = |key: &ScopeKey, at: i64| {
            register_scope(&conn, key, None, &config).unwrap();
            end_scope_grants(&conn, key).unwrap();
            conn.execute(
                "UPDATE access_scope_ends SET ended_at_ms=?4 WHERE owner=?1 AND scope_ref=?2 AND epoch=?3",
                params![key.owner, key.scope_ref, key.epoch.to_string(), at],
            )
            .unwrap();
        };
        // Two old ends of one reference: both may go.
        end_at(&key("old", 9), 0);
        end_at(&key("old", 10), 0);
        // A recent end below a newer epoch stays for the retention window.
        end_at(&key("recent", 1), RETENTION_MS);
        register_scope(&conn, &key("recent", 2), None, &config).unwrap();
        // An old end above a still-live older epoch stays as that epoch's fence.
        register_scope(&conn, &key("fence", 1), None, &config).unwrap();
        end_at(&key("fence", 2), 0);
        register_scope(&conn, &key("fence", 3), None, &config).unwrap();
        // A tombstone another build wrote without an end time.
        conn.execute(
            "INSERT INTO access_scopes(owner,scope_ref,epoch,config,ended) VALUES ('owner','unstamped','1','{}',1),('owner','unstamped','2','{}',0)",
            [],
        )
        .unwrap();

        let now = RETENTION_MS + 1;
        assert_eq!(sweep_on(&conn, now).unwrap(), 2);
        assert_eq!(
            scopes(&conn),
            [
                row("fence", "1", false, None),
                row("fence", "2", true, Some(0)),
                row("fence", "3", false, None),
                row("recent", "1", true, Some(RETENTION_MS)),
                row("recent", "2", false, None),
                row("unstamped", "1", true, Some(now)),
                row("unstamped", "2", false, None),
            ]
        );
        // The pruned epochs' end-time rows went with them.
        let ends: i64 = conn
            .query_row("SELECT COUNT(*) FROM access_scope_ends", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ends, 3);
        // Nothing else is due until the retention window passes again.
        assert_eq!(sweep_on(&conn, now).unwrap(), 0);
        assert_eq!(sweep_on(&conn, now + RETENTION_MS).unwrap(), 2);
        let left: Vec<_> = scopes(&conn)
            .into_iter()
            .filter(|(_, _, ended, _)| *ended)
            .map(|(scope_ref, epoch, ..)| format!("{scope_ref}:{epoch}"))
            .collect();
        assert_eq!(left, ["fence:2"]);
    }

    /// Everything a scope's rows let it do, or `None` for a refused scope.
    fn rights(conn: &Connection, scope: &ScopeKey) -> Option<String> {
        use crate::db::access_grants::{is_worker, list, mode, parent, scope_config};
        scope_config(conn, scope).unwrap()?;
        Some(format!(
            "{:?} {:?} {:?} {}",
            parent(conn, scope).unwrap(),
            list(conn, scope).unwrap(),
            mode(conn, scope, Default::default()).unwrap(),
            is_worker(conn, scope).unwrap()
        ))
    }

    #[test]
    fn a_scope_with_one_epoch_is_pruned_and_stays_refused() {
        use crate::access_policy::{AccessGrant, AccessOperation, ApprovalMode, GrantKind};
        use crate::db::access_grants::{
            authorized, head_policy_scope, insert, register_worker, resolve_scope, scope_ended,
            set_mode,
        };
        let dir = tempfile::tempdir().unwrap();
        let conn = crate::db::open(&dir.path().join("aft.db")).unwrap();
        let config = Config::default();
        let ended = key("parent", 9);
        let child = key("child", 1);
        let grant = AccessGrant {
            path: dir.path().join("granted"),
            kind: GrantKind::File,
            operation: AccessOperation::Read,
        };
        register_scope(&conn, &ended, None, &config).unwrap();
        register_scope(&conn, &child, Some(&ended), &config).unwrap();
        register_worker(&conn, &child).unwrap();
        insert(&conn, &child, &grant).unwrap();
        end_scope_grants(&conn, &ended).unwrap();
        conn.execute("UPDATE access_scope_ends SET ended_at_ms=0", [])
            .unwrap();
        let child_rights = rights(&conn, &child);
        assert!(child_rights.is_some());

        assert_eq!(sweep_on(&conn, RETENTION_MS - 1).unwrap(), 0);
        assert_eq!(sweep_on(&conn, RETENTION_MS + 1).unwrap(), 1);
        assert_eq!(scopes(&conn), [row("child", "1", false, None)]);

        // Late work for the deleted epoch, and for one below it, gets nothing.
        for late in [ended.clone(), key("parent", 8)] {
            register_scope(&conn, &late, None, &config).unwrap();
            insert(&conn, &late, &grant).unwrap();
            set_mode(&conn, &late, ApprovalMode::FullAccess).unwrap();
            assert!(scope_ended(&conn, &late).unwrap());
            assert_eq!(rights(&conn, &late), None);
            assert_eq!(head_policy_scope(&conn, &late).unwrap(), None);
            assert!(!authorized(&conn, &late, &child).unwrap());
        }
        for table in ["access_grants", "access_modes"] {
            let rows: i64 = conn
                .query_row(
                    &format!("SELECT COUNT(*) FROM {table} WHERE scope_ref='parent'"),
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(rows, 0, "{table}");
        }
        assert_eq!(resolve_scope(&conn, "owner", "parent").unwrap(), None);
        // The live child of the deleted parent keeps exactly what it had.
        assert_eq!(rights(&conn, &child), child_rights);
        // Epochs compare as numbers: 10 is above 9, although its text is not.
        register_scope(&conn, &key("parent", 10), None, &config).unwrap();
        assert!(rights(&conn, &key("parent", 10)).is_some());
        assert!(!scope_ended(&conn, &key("parent", 10)).unwrap());
    }

    #[test]
    fn a_reader_beside_the_prune_always_finds_the_row_or_its_mark() {
        use crate::db::access_grants::scope_ended;
        use std::sync::{Arc, Mutex};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("aft.db");
        let conn = crate::db::open(&path).unwrap();
        insert_scopes(&conn, &[("w", "1", Some(0))]);
        // Another connection looks right after the row's delete and right
        // after the mark's insert, while the pruning transaction is open.
        let seen = Arc::new(Mutex::new(Vec::new()));
        let looks = seen.clone();
        conn.create_scalar_function(
            "look",
            0,
            rusqlite::functions::FunctionFlags::SQLITE_UTF8,
            move |_| {
                let reader = crate::db::open_readonly(&path).unwrap();
                let ended = scope_ended(&reader, &key("w", 1)).unwrap();
                looks.lock().unwrap().push(ended);
                Ok(0)
            },
        )
        .unwrap();
        conn.execute_batch(
            "CREATE TEMP TRIGGER after_delete AFTER DELETE ON main.access_scopes
                 BEGIN SELECT look(); END;
             CREATE TEMP TRIGGER after_mark AFTER INSERT ON main.access_scope_pruned_through
                 BEGIN SELECT look(); END;",
        )
        .unwrap();
        assert_eq!(sweep_on(&conn, RETENTION_MS + 1).unwrap(), 1);
        assert_eq!(*seen.lock().unwrap(), [true, true]);
        assert_eq!(scopes(&conn), []);
        assert!(scope_ended(&conn, &key("w", 1)).unwrap());
    }

    #[test]
    fn tombstone_pruning_examines_a_bounded_window_and_wraps_around() {
        use crate::db::bash_tasks::query_plan_tests::{explain, record};
        let dir = tempfile::tempdir().unwrap();
        let mut conn = crate::db::open(&dir.path().join("aft.db")).unwrap();
        // Expired tombstones above a live older epoch, which may not go,
        // ending in groups of seven that share an end time.
        let rows = 2 * SCAN + 500;
        conn.execute_batch(&format!(
            "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<{rows})
             INSERT INTO access_scopes(owner,scope_ref,epoch,config,ended)
             SELECT 'owner','fence'||i,e.epoch,'{{}}',e.ended
             FROM n, (SELECT '1' AS epoch, 0 AS ended UNION ALL SELECT '2', 1) AS e;
             WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<{rows})
             INSERT INTO access_scope_ends(owner,scope_ref,epoch,ended_at_ms)
             SELECT 'owner','fence'||i,'2',i/7 FROM n;
             INSERT INTO access_scopes(owner,scope_ref,epoch,config,ended)
             VALUES ('owner','pair','1','{{}}',1), ('owner','pair','2','{{}}',0);
             INSERT INTO access_scope_ends(owner,scope_ref,epoch,ended_at_ms)
             VALUES ('owner','pair','1',{}) ;",
            rows + 1
        ))
        .unwrap();
        // The one tombstone that may go ended after all the others, so only
        // the last window reaches it.
        let now = RETENTION_MS + rows + 2;
        let full = Pruned {
            pruned: 0,
            examined: SCAN as usize,
        };

        let first = prune(&conn, now).unwrap();
        assert_eq!(first, full);
        // The window stopped inside a group of rows sharing one end time.
        let (position, counts) = prune_progress(&conn).unwrap();
        assert_eq!(position.map(|(at, _)| at), Some(SCAN / 7));
        assert_eq!(counts.examined, SCAN as u64);

        // Continuing reads the rest of that end time, then later ones, each
        // as a pure index range: no other filter on the end-time rows and no
        // sort.
        let (second, statements) = record(&mut conn, |conn| prune(conn, now).unwrap());
        assert_eq!(second, full);
        let plans: Vec<String> = statements
            .iter()
            .filter(|s| s.template.contains("INDEXED BY idx_access_scope_ends_at"))
            .map(|s| explain(&conn, &s.sql))
            .collect();
        assert_eq!(plans.len(), 2, "{plans:?}");
        for (plan, range) in plans.iter().zip([
            "(ended_at_ms=? AND rowid>?)",
            "(ended_at_ms>? AND ended_at_ms<?)",
        ]) {
            assert!(
                plan.contains(&format!(
                    "SEARCH e USING INDEX idx_access_scope_ends_at {range}"
                )) && !plan.contains("TEMP B-TREE"),
                "{plan}"
            );
        }

        // Every row was examined exactly once across the three passes, and
        // the last one reports the totals of all three.
        let (last, lines) = crate::logging::capture_log_lines(|| prune(&conn, now).unwrap());
        assert_eq!(
            last,
            Pruned {
                pruned: 1,
                examined: 501
            }
        );
        let total = 2 * SCAN + 501;
        let report = format!(
            "ended scope retention pass: examined={total} removed=1 remaining={}",
            total - 1
        );
        assert_eq!(
            lines.iter().filter(|line| line.contains(&report)).count(),
            1,
            "{lines:?}"
        );
        assert_eq!(
            prune_progress(&conn).unwrap(),
            (None, PruneCounts::default()),
            "past the newest expired end the scan starts over"
        );
        assert_eq!(prune(&conn, now).unwrap(), full);
        let left: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM access_scopes WHERE scope_ref='pair'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(left, 1);
    }

    #[test]
    fn tombstone_stamping_examines_a_bounded_window_and_wraps_around() {
        use crate::db::bash_tasks::query_plan_tests::{explain, record};
        let dir = tempfile::tempdir().unwrap();
        let mut conn = crate::db::open(&dir.path().join("aft.db")).unwrap();
        // Tombstones that already have an end time, each beside a live
        // scope of the same reference, and one tombstone without a time
        // after all of them, as a build without the end-time table leaves it.
        let rows = 2 * STAMP_SCAN + 500;
        conn.execute_batch(&format!(
            "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<{rows})
             INSERT INTO access_scopes(owner,scope_ref,epoch,config,ended)
             SELECT 'owner',printf('t%05d',i),e.epoch,'{{}}',e.ended
             FROM n, (SELECT '1' AS epoch, 1 AS ended UNION ALL SELECT '2', 0) AS e;
             WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<{rows})
             INSERT INTO access_scope_ends(owner,scope_ref,epoch,ended_at_ms)
             SELECT 'owner',printf('t%05d',i),'1',5 FROM n WHERE i<{rows};"
        ))
        .unwrap();
        let full = Stamped {
            stamped: 0,
            examined: STAMP_SCAN as usize,
        };
        let now = 1_000;

        assert_eq!(stamp(&conn, now).unwrap(), full);
        assert_eq!(
            stamp_cursor(&conn)
                .unwrap()
                .map(|(_, scope_ref, _)| scope_ref),
            Some(format!("t{STAMP_SCAN:05}"))
        );
        // Continuing is a range on the covering tombstone index: no live
        // scope, no stored configuration and no sort.
        let (second, statements) = record(&mut conn, |conn| stamp(conn, now).unwrap());
        assert_eq!(second, full);
        let window = statements
            .iter()
            .find(|s| {
                s.template
                    .contains("INDEXED BY idx_access_scopes_tombstones")
            })
            .expect("the stamping window ran");
        let plan = explain(&conn, &window.sql);
        assert!(
            plan.contains(
                "SEARCH s USING COVERING INDEX idx_access_scopes_tombstones ((owner,scope_ref,epoch)>(?,?,?))"
            ) && !plan.contains("TEMP B-TREE"),
            "{plan}"
        );

        // The third pass reaches the last tombstone and stamps it.
        assert_eq!(
            stamp(&conn, now).unwrap(),
            Stamped {
                stamped: 1,
                examined: 500
            }
        );
        let at: i64 = conn
            .query_row(
                "SELECT ended_at_ms FROM access_scope_ends WHERE scope_ref=?1",
                [format!("t{rows:05}")],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(at, now);
        assert_eq!(
            stamp_cursor(&conn).unwrap(),
            None,
            "past the last tombstone the scan starts over"
        );
        assert_eq!(stamp(&conn, now).unwrap(), full);
    }

    #[test]
    fn a_finished_stamping_cycle_rests_but_a_new_tombstone_is_stamped_after_it() {
        let dir = tempfile::tempdir().unwrap();
        let db = shared(dir.path());
        let stamped_at = |now| {
            sweep(&db, now, WAIT).unwrap();
            scopes(&db.lock().unwrap())
                .into_iter()
                .map(|(.., at)| at)
                .collect::<Vec<_>>()
        };
        let start = 10 * STAMP_REST_MS;
        assert!(stamped_at(start).is_empty());
        // A build without the end-time table ends a scope.
        db.lock()
            .unwrap()
            .execute(
                "INSERT INTO access_scopes(owner,scope_ref,epoch,config,ended)
                 VALUES ('owner','w','1','{}',1)",
                [],
            )
            .unwrap();
        assert_eq!(stamped_at(start + STAMP_REST_MS - 1), [None]);
        let after = start + STAMP_REST_MS;
        assert_eq!(stamped_at(after), [Some(after)]);
        // A clock set far back must not hold the scan until it catches up.
        db.lock()
            .unwrap()
            .execute("DELETE FROM access_scope_ends", [])
            .unwrap();
        assert_eq!(stamped_at(1), [Some(1)]);
    }
}
