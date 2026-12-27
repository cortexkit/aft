//! Deletion of revoked speech authorities.
//!
//! Every shell launch in a bot-enabled session stores one authority row, and
//! revocation only marks that row `revoked`, so without this sweep the table
//! grows with every launch. Once revoked, a row grants nothing: every lookup that
//! could authorize a write checks `gh_speech_task_revocations` first, and that
//! table is kept, so the incarnation stays refused after its authority row is
//! gone. A ticket whose row was deleted is refused as unknown instead of as
//! revoked. Rows still named by a dispatch from a build that queued writes in the
//! database (`gh_speech_legacy_dispatch`) are kept: the relay reads them to
//! answer a retried request as "already queued, outcome unknown", and task kill
//! reports count them.
//!
//! A tick runs in one of two modes. A full pass walks every authority row still
//! stored, so its cost grows with the rows kept for their day of margin, not
//! with the rows it deletes. It runs once when the process starts. After it,
//! each tick walks only the revocations recorded since the previous tick, in
//! insertion (rowid) order, and stops at the first one younger than the day of
//! margin. Revocations are never deleted and are always inserted with the
//! current time, so rowid order is revocation-time order, and a tick reads
//! about as many revocations as there are authorities that just became old
//! enough to delete.

use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use rusqlite::{params, Connection, TransactionBehavior};

use crate::db::{DbMutex, MaintenanceWriteError};

/// How long a revoked authority is kept after its revocation was recorded.
/// A revoked row authorizes nothing; the day is a margin that keeps recent rows
/// available for diagnosis after the launch that owned them ended.
pub(crate) const REVOKED_MIN_AGE: Duration = Duration::from_secs(24 * 60 * 60);

/// Rows examined and deleted per transaction. Each transaction holds the
/// process's shared connection mutex; at most this many rows are read or
/// deleted while it is held.
pub(crate) const BATCH_ROWS: i64 = 64;

/// Each tick checks at most this many authority records for a missed revocation.
const ORPHAN_BATCH_ROWS: i64 = 16;

/// Wall-clock budget for all batches of one retention tick. A batch starts only
/// while the budget lasts, so one tick can overrun it by at most one batch.
pub(crate) const TICK_BUDGET: Duration = Duration::from_millis(100);

/// Pages released per tick when the database file uses incremental auto-vacuum.
pub(crate) const INCREMENTAL_VACUUM_PAGES: i64 = 4096;

/// How long one batch waits for another process's write lock before the tick
/// stops and leaves the rest to the next tick.
const BUSY_WAIT: Duration = Duration::from_millis(50);

/// When the first full pass ends, ticks resume walking revocations from the
/// last one recorded this long before that pass's cutoff. The overlap covers
/// revocations whose `recorded_at_ms` is out of rowid order because the wall
/// clock was set back; re-examining a revocation whose authority is already
/// gone costs one index lookup.
pub(crate) const RECENT_MARGIN: Duration = Duration::from_secs(60 * 60);

/// Revocations recorded after rowid `?1`, oldest first, at most `?2`. The
/// revocation table is read by rowid, so this touches only the rows it returns.
pub(crate) const RECENT_REVOCATIONS: &str =
    "SELECT rowid, incarnation, recorded_at_ms FROM gh_speech_task_revocations
     WHERE rowid > ?1 ORDER BY rowid LIMIT ?2";

/// Delete one revoked authority unless a legacy dispatch still names it.
pub(crate) const DELETE_REVOKED_AUTHORITY: &str = "DELETE FROM gh_speech_authorities
     WHERE incarnation = ?1 AND phase = 'revoked'
       AND NOT EXISTS (
           SELECT 1 FROM gh_speech_legacy_dispatch AS d WHERE d.incarnation = ?1
       )";

/// Revoked authorities old enough to delete, in incarnation order after `?1`.
///
/// The scan must not read `phase` or `record_json`: those columns sit in each
/// row's overflow pages (a record is tens of kilobytes), so reading them for every
/// row would read the whole table. The authority side is therefore read only
/// through its primary-key index, which covers `incarnation`, and a row counts as
/// revoked when its revocation is recorded. The outer statements still require
/// `phase = 'revoked'` before deleting, for the few rows they touch.
///
/// The CROSS JOIN fixes the authority index as the outer loop, so one batch
/// examines at most the authority rows that still exist, not every revocation
/// ever recorded (those are kept forever and keep growing).
macro_rules! candidates {
    () => {
        "SELECT a.incarnation AS incarnation
         FROM gh_speech_authorities AS a
         CROSS JOIN gh_speech_task_revocations AS r ON r.incarnation = a.incarnation
         WHERE a.incarnation > ?1
           AND r.recorded_at_ms <= ?2
           AND NOT EXISTS (
               SELECT 1 FROM gh_speech_legacy_dispatch AS d WHERE d.incarnation = a.incarnation
           )
         ORDER BY a.incarnation
         LIMIT ?3"
    };
}

pub(crate) const COUNT_CANDIDATES: &str = concat!(
    "SELECT COUNT(*), MAX(incarnation) FROM (",
    candidates!(),
    ")"
);

pub(crate) const DELETE_CANDIDATES: &str = concat!(
    "DELETE FROM gh_speech_authorities WHERE phase = 'revoked' AND incarnation IN (",
    candidates!(),
    ")"
);

/// Command lists kept whether or not an authority names them, the last stored
/// ones first. An AFT version brings a new list only now and then, and one is
/// about 20 KB, so there is nothing to look for until more have gathered.
const KEPT_COMMAND_LISTS: i64 = 16;

/// Where the retention ticks of this process resume (see [`tick`]), for the
/// shared connection they last ran on.
static PROGRESS: Mutex<Option<ConnectionProgress>> = Mutex::new(None);

/// Progress that belongs to one shared connection. A configure that selects
/// another storage directory opens a new shared connection (a new `Arc`)
/// instead of reusing the old one, and the new database's rowids say nothing
/// about the old one's. Holding a `Weak` keeps the old allocation reserved, so
/// no later connection can be allocated at the same address and be mistaken
/// for it.
pub(crate) struct ConnectionProgress {
    owner: Weak<DbMutex>,
    progress: Progress,
}

/// The progress saved in `slot` for `db`, or a fresh one (which starts with a
/// full pass) when `slot` belongs to another connection or is empty.
pub(crate) fn progress_for<'a>(
    slot: &'a mut Option<ConnectionProgress>,
    db: &Arc<DbMutex>,
) -> &'a mut Progress {
    let same = slot
        .as_ref()
        .is_some_and(|saved| std::ptr::eq(saved.owner.as_ptr(), Arc::as_ptr(db)));
    if !same {
        *slot = Some(ConnectionProgress {
            owner: Arc::downgrade(db),
            progress: Progress::new(),
        });
    }
    &mut slot.as_mut().expect("progress was just stored").progress
}

/// Where the next retention tick resumes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Progress {
    /// Incarnation the next full-pass batch resumes after (see [`sweep`]).
    cursor: String,
    /// While the full pass runs: the revocation rowid the ticks after it
    /// resume walking after.
    resume_after_full: Option<i64>,
    /// Set once the full pass has ended: every revocation up to this rowid has
    /// been examined, and ticks walk only the revocations after it.
    revocations_through: Option<i64>,
    orphan_rowid: i64,
}

impl Progress {
    pub(crate) const fn new() -> Self {
        Self {
            cursor: String::new(),
            resume_after_full: None,
            revocations_through: None,
            orphan_rowid: 0,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Batch {
    /// Candidates the batch selected (at most its limit).
    pub(crate) examined: usize,
    /// Candidates it deleted; the rest were not in phase `revoked`.
    pub(crate) deleted: usize,
    /// The last selected incarnation, where the next batch resumes.
    pub(crate) last: Option<String>,
}

/// Delete at most `limit` revoked authorities whose revocation was recorded at
/// or before `cutoff_ms`, starting after `after` in incarnation order, in one
/// immediate transaction.
#[cfg(test)]
pub(crate) fn delete_revoked_batch(
    conn: &mut Connection,
    after: &str,
    cutoff_ms: i64,
    limit: i64,
) -> rusqlite::Result<Batch> {
    delete_revoked_batch_counted(conn, after, cutoff_ms, limit, &mut 0)
}

/// Delete one full-pass batch (see `delete_revoked_batch`), adding the SQLite
/// virtual-machine steps its statements ran to `vm_steps`.
fn delete_revoked_batch_counted(
    conn: &mut Connection,
    after: &str,
    cutoff_ms: i64,
    limit: i64,
    vm_steps: &mut u64,
) -> rusqlite::Result<Batch> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let (examined, last): (i64, Option<String>) = {
        let mut count = tx.prepare_cached(COUNT_CANDIDATES)?;
        let counted = count.query_row(params![after, cutoff_ms, limit], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?;
        *vm_steps += take_vm_steps(&count);
        counted
    };
    let deleted = if examined == 0 {
        0
    } else {
        let mut delete = tx.prepare_cached(DELETE_CANDIDATES)?;
        let deleted = delete.execute(params![after, cutoff_ms, limit])?;
        *vm_steps += take_vm_steps(&delete);
        deleted
    };
    tx.commit()?;
    Ok(Batch {
        examined: usize::try_from(examined).unwrap_or(0),
        deleted,
        last,
    })
}

/// The virtual-machine steps `statement` ran since this was last called for
/// it. Cached statements keep their counters between uses, so reading resets.
fn take_vm_steps(statement: &rusqlite::Statement<'_>) -> u64 {
    u64::try_from(statement.reset_status(rusqlite::StatementStatus::VmStep)).unwrap_or(0)
}

/// One batch of either mode, as the sweep loop needs it.
struct Batched<C> {
    examined: usize,
    deleted: usize,
    vm_steps: u64,
    /// Where the next batch resumes.
    next: C,
    /// True when no candidate is left after this batch.
    reached_end: bool,
}

/// Examine the revocations recorded after rowid `through`, oldest first, and
/// delete the revoked authority of each one recorded at or before `cutoff_ms`,
/// in one immediate transaction. Stops at the first younger revocation: every
/// later one is younger too, apart from clock adjustments (see
/// [`RECENT_MARGIN`]), and the next tick starts from it.
fn delete_recent_batch(
    conn: &mut Connection,
    through: i64,
    cutoff_ms: i64,
    limit: i64,
) -> rusqlite::Result<Batched<i64>> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut batched = Batched {
        examined: 0,
        deleted: 0,
        vm_steps: 0,
        next: through,
        reached_end: false,
    };
    {
        let mut select = tx.prepare_cached(RECENT_REVOCATIONS)?;
        let mut delete = tx.prepare_cached(DELETE_REVOKED_AUTHORITY)?;
        // Read lazily so the walk stops reading at the first young revocation.
        let mut revocations = select.query(params![through, limit])?;
        let mut read = 0;
        loop {
            let Some(row) = revocations.next()? else {
                batched.reached_end = read < limit;
                break;
            };
            read += 1;
            let (rowid, recorded_at_ms): (i64, i64) = (row.get(0)?, row.get(2)?);
            if recorded_at_ms > cutoff_ms {
                batched.reached_end = true;
                break;
            }
            let incarnation: String = row.get(1)?;
            batched.deleted += delete.execute([&incarnation])?;
            batched.examined += 1;
            batched.next = rowid;
        }
        drop(revocations);
        batched.vm_steps = take_vm_steps(&select) + take_vm_steps(&delete);
    }
    tx.commit()?;
    Ok(batched)
}

/// The highest revocation rowid whose revocation was recorded at or before
/// `cutoff_ms`, or one less than the lowest rowid when there is none. Found by
/// binary search over rowid, which costs a few index lookups: revocations are
/// inserted with the current time and never deleted, so `recorded_at_ms` rises
/// with rowid.
pub(crate) fn revocations_recorded_through(
    conn: &Connection,
    cutoff_ms: i64,
) -> rusqlite::Result<i64> {
    // Two scalar subqueries, because SQLite answers each of MIN(rowid) and
    // MAX(rowid) from one end of the table only when it is alone; together in
    // one SELECT they scan every revocation.
    let (lowest, highest): (Option<i64>, Option<i64>) = conn.query_row(
        "SELECT (SELECT MIN(rowid) FROM gh_speech_task_revocations),
                (SELECT MAX(rowid) FROM gh_speech_task_revocations)",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let (Some(mut low), Some(mut high)) = (lowest, highest) else {
        return Ok(0);
    };
    let mut through = low - 1;
    let mut first_from = conn.prepare(
        "SELECT rowid, recorded_at_ms FROM gh_speech_task_revocations
         WHERE rowid >= ?1 ORDER BY rowid LIMIT 1",
    )?;
    while low <= high {
        let middle = low + (high - low) / 2;
        // A row exists at or after `middle`: `middle` is at most the highest rowid.
        let (rowid, recorded_at_ms): (i64, i64) =
            first_from.query_row([middle], |row| Ok((row.get(0)?, row.get(1)?)))?;
        if recorded_at_ms <= cutoff_ms {
            through = rowid;
            low = rowid + 1;
        } else {
            high = middle - 1;
        }
    }
    Ok(through)
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Sweep {
    /// True when the tick walked recent revocations instead of a full pass.
    pub(crate) recent: bool,
    pub(crate) batches: usize,
    pub(crate) examined: usize,
    pub(crate) deleted: usize,
    /// SQLite virtual-machine steps the batches' statements ran: the work the
    /// tick did, which a full pass spends on every stored authority.
    pub(crate) vm_steps: u64,
    /// True when the last batch reached the end of the candidates.
    pub(crate) exhausted: bool,
    /// Why the tick stopped before reaching the end, if it did.
    pub(crate) stopped: Option<&'static str>,
    /// Pages `PRAGMA incremental_vacuum` was asked to release, when the database
    /// uses incremental auto-vacuum and had free pages.
    pub(crate) vacuum_pages: Option<i64>,
    pub(crate) elapsed: Duration,
}

fn cutoff(now_ms: i64) -> i64 {
    now_ms.saturating_sub(REVOKED_MIN_AGE.as_millis() as i64)
}

/// The stop reason for a batch that could not run, or the error to report.
fn contention(error: MaintenanceWriteError) -> Result<&'static str, String> {
    match error {
        MaintenanceWriteError::MutexHeld => Ok("connection_busy"),
        MaintenanceWriteError::Busy(_) => Ok("database_busy"),
        MaintenanceWriteError::Poisoned => {
            Err("speech authority retention: database mutex poisoned".to_string())
        }
        MaintenanceWriteError::Failed(error) => Err(format!("speech authority retention: {error}")),
    }
}

/// Run `batch` until the candidates run out, `budget` has passed, or another
/// thread or process holds the database. Each batch is its own transaction on
/// the shared connection, taken with `maintenance_write`, so requests waiting
/// for the connection get it between batches. `cursor` moves only when a
/// batch commits.
fn run_batches<C>(
    db: &DbMutex,
    cursor: &mut C,
    budget: Duration,
    mut batch: impl FnMut(&mut Connection, &C) -> rusqlite::Result<Batched<C>>,
) -> Result<Sweep, String> {
    let started = Instant::now();
    let deadline = started + budget;
    let mut sweep = Sweep::default();
    loop {
        if Instant::now() >= deadline {
            sweep.stopped = Some("time_budget");
            break;
        }
        let outcome = crate::db::maintenance_write(db, BUSY_WAIT, |conn| {
            if conn.is_readonly("main")? {
                return Ok(None);
            }
            batch(conn, cursor).map(Some)
        });
        match outcome {
            Ok(None) => {
                sweep.stopped = Some("read_only");
                break;
            }
            Ok(Some(batched)) => {
                sweep.batches += 1;
                sweep.examined += batched.examined;
                sweep.deleted += batched.deleted;
                sweep.vm_steps += batched.vm_steps;
                *cursor = batched.next;
                if batched.reached_end {
                    sweep.exhausted = true;
                    break;
                }
            }
            Err(error) => {
                sweep.stopped = Some(contention(error)?);
                break;
            }
        }
        std::thread::yield_now();
    }
    if sweep.stopped != Some("read_only") {
        sweep.vacuum_pages = incremental_vacuum(db, INCREMENTAL_VACUUM_PAGES)?;
    }
    sweep.elapsed = started.elapsed();
    Ok(sweep)
}

/// A full pass: run batches over every stored authority (see [`run_batches`]).
///
/// `cursor` is the incarnation the next batch resumes after. Carrying it across
/// batches and ticks means rows that qualify by revocation time but are not
/// deleted (not in phase `revoked`) cannot fill every batch. It returns to the
/// start once a batch finds fewer candidates than its limit.
pub(crate) fn sweep(
    db: &DbMutex,
    cursor: &mut String,
    now_ms: i64,
    budget: Duration,
    batch_rows: i64,
) -> Result<Sweep, String> {
    let cutoff_ms = cutoff(now_ms);
    run_batches(db, cursor, budget, |conn, after: &String| {
        let mut vm_steps = 0;
        let batch =
            delete_revoked_batch_counted(conn, after, cutoff_ms, batch_rows, &mut vm_steps)?;
        let more = (batch.examined as i64) >= batch_rows;
        Ok(Batched {
            examined: batch.examined,
            deleted: batch.deleted,
            vm_steps,
            reached_end: !more || batch.last.is_none(),
            next: batch.last.filter(|_| more).unwrap_or_default(),
        })
    })
}

/// Walk the revocations recorded after rowid `through` (see
/// [`delete_recent_batch`]), moving `through` past each one examined.
pub(crate) fn sweep_recent(
    db: &DbMutex,
    through: &mut i64,
    now_ms: i64,
    budget: Duration,
    batch_rows: i64,
) -> Result<Sweep, String> {
    let cutoff_ms = cutoff(now_ms);
    let mut sweep = run_batches(db, through, budget, |conn, through: &i64| {
        delete_recent_batch(conn, *through, cutoff_ms, batch_rows)
    })?;
    sweep.recent = true;
    Ok(sweep)
}

/// One tick: a full pass until one has ended in this process, then walks of
/// the revocations recorded since.
pub(crate) fn tick(
    db: &DbMutex,
    progress: &mut Progress,
    now_ms: i64,
    budget: Duration,
    batch_rows: i64,
) -> Result<Sweep, String> {
    if let Some(through) = progress.revocations_through.as_mut() {
        return sweep_recent(db, through, now_ms, budget, batch_rows);
    }
    if progress.resume_after_full.is_none() {
        // A full pass starts here. It examines every authority whose revocation
        // is at least as old as this tick's cutoff, so the walks after it can
        // start at that cutoff, less the margin for clock adjustments.
        let boundary = cutoff(now_ms).saturating_sub(RECENT_MARGIN.as_millis() as i64);
        match crate::db::maintenance_write(db, BUSY_WAIT, |conn| {
            revocations_recorded_through(conn, boundary)
        }) {
            Ok(through) => progress.resume_after_full = Some(through),
            Err(error) => {
                return Ok(Sweep {
                    stopped: Some(contention(error)?),
                    ..Sweep::default()
                })
            }
        }
    }
    let sweep = sweep(db, &mut progress.cursor, now_ms, budget, batch_rows)?;
    if sweep.exhausted {
        progress.revocations_through = progress.resume_after_full.take();
    }
    Ok(sweep)
}

/// Delete command lists past the kept ones that no authority names.
///
/// Saving an authority stores its list in the same transaction, so under this
/// one's write lock either both are visible or neither. An authority whose
/// revocation is recorded is refused without its list and doesn't count; the
/// walk to the others reads only the key index, as `candidates!` does.
pub(crate) fn prune_command_lists(conn: &mut Connection) -> rusqlite::Result<usize> {
    if conn.is_readonly("main")? {
        return Ok(0);
    }
    let stored: i64 =
        conn.query_row("SELECT COUNT(*) FROM gh_speech_command_lists", [], |row| {
            row.get(0)
        })?;
    if stored <= KEPT_COMMAND_LISTS {
        return Ok(0);
    }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut unnamed = tx
        .prepare(
            "SELECT digest FROM gh_speech_command_lists
             ORDER BY stored_at_ms DESC, digest DESC LIMIT -1 OFFSET ?1",
        )?
        .query_map([KEPT_COMMAND_LISTS], |row| {
            let digest: Vec<u8> = row.get(0)?;
            // An authority's JSON holds the digest as an array of numbers.
            // Finding that text anywhere in it is enough to keep the list.
            let numbers: Vec<String> = digest.iter().map(u8::to_string).collect();
            Ok((digest, format!("[{}]", numbers.join(","))))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let live = tx
        .prepare(
            "SELECT a.incarnation FROM gh_speech_authorities AS a
             WHERE NOT EXISTS (
                 SELECT 1 FROM gh_speech_task_revocations AS r WHERE r.incarnation = a.incarnation
             )",
        )?
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    {
        let mut record =
            tx.prepare("SELECT record_json FROM gh_speech_authorities WHERE incarnation = ?1")?;
        for incarnation in live {
            let record: String = record.query_row([incarnation], |row| row.get(0))?;
            unnamed.retain(|(_, text)| !record.contains(text));
        }
    }
    for (digest, _) in &unnamed {
        tx.execute(
            "DELETE FROM gh_speech_command_lists WHERE digest = ?1",
            [digest],
        )?;
    }
    tx.commit()?;
    Ok(unnamed.len())
}

/// Deleting rows frees pages but does not shrink the file. A database created
/// with incremental auto-vacuum can return free pages to the file system a
/// bounded number at a time; any other mode keeps them for reuse by later
/// writes, and this does nothing.
fn incremental_vacuum(db: &DbMutex, pages: i64) -> Result<Option<i64>, String> {
    let outcome = crate::db::maintenance_write(db, BUSY_WAIT, |conn| {
        // 2 is INCREMENTAL; 0 (NONE) and 1 (FULL) need nothing here.
        let mode: i64 = conn.pragma_query_value(None, "auto_vacuum", |row| row.get(0))?;
        let free: i64 = conn.pragma_query_value(None, "freelist_count", |row| row.get(0))?;
        if mode != 2 || free == 0 {
            return Ok(None);
        }
        let pages = pages.min(free);
        // Each step of this pragma releases one page, so it runs until done.
        let mut vacuum = conn.prepare(&format!("PRAGMA incremental_vacuum({pages})"))?;
        let mut steps = vacuum.query([])?;
        while steps.next()?.is_some() {}
        Ok(Some(pages))
    });
    match outcome {
        Ok(pages) => Ok(pages),
        Err(MaintenanceWriteError::MutexHeld | MaintenanceWriteError::Busy(_)) => Ok(None),
        Err(MaintenanceWriteError::Poisoned) => {
            Err("speech authority vacuum: database mutex poisoned".to_string())
        }
        Err(MaintenanceWriteError::Failed(error)) => {
            Err(format!("speech authority vacuum: {error}"))
        }
    }
}

/// The retention tick's entry point: one bounded tick, logged.
pub(crate) fn run_tick(db: &Arc<DbMutex>, now_ms: i64, age_allowed: bool) {
    let mut slot = PROGRESS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let progress = progress_for(&mut slot, db);
    if age_allowed {
        run_authority_tick(db, progress, now_ms);
    }
    match crate::db::maintenance_write(db, BUSY_WAIT, |conn| prune_command_lists(conn)) {
        Ok(0) => {}
        Ok(deleted) => tracing::info!(deleted, "deleted old speech command lists"),
        Err(error) => {
            if let Err(error) = contention(error) {
                tracing::warn!(error = %error, "could not delete old speech command lists");
            }
        }
    }
}

fn run_authority_tick(db: &DbMutex, progress: &mut Progress, now_ms: i64) {
    if let Some(storage) = db.storage_dir() {
        if let Err(error) = super::orphaned::run_batch(
            db,
            storage,
            &mut progress.orphan_rowid,
            now_ms,
            cutoff(now_ms),
            ORPHAN_BATCH_ROWS,
        ) {
            if let Err(error) = contention(error) {
                tracing::warn!(error = %error, "could not clean up GitHub tickets of ended commands");
            }
        }
    }
    match tick(db, progress, now_ms, TICK_BUDGET, BATCH_ROWS) {
        Ok(sweep) => {
            let message = format!(
                "speech authority retention: mode={} examined={} deleted={} batches={} exhausted={} stopped={} vacuum_pages={:?} vm_steps={} elapsed_us={}",
                if sweep.recent { "recent" } else { "full" },
                sweep.examined,
                sweep.deleted,
                sweep.batches,
                sweep.exhausted,
                sweep.stopped.unwrap_or("none"),
                sweep.vacuum_pages,
                sweep.vm_steps,
                sweep.elapsed.as_micros()
            );
            if sweep.deleted > 0 || sweep.vacuum_pages.is_some() {
                crate::slog_info!("{message}");
            } else {
                crate::slog_debug!("{message}");
            }
        }
        Err(error) => crate::slog_warn!("{error}"),
    }
}

#[cfg(test)]
mod tests;
