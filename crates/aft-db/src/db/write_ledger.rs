//! Durable per-minute storage for the process write ledger.

use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::db::DbMutex;
use aft_base::clock_pass::{ClearRunning, Pass};

/// How long a fold keeps retrying while another process holds the write lock
/// on `aft.db`, before it is deferred to the next run.
///
/// The fold releases the process's shared connection mutex between attempts
/// (see [`crate::db::maintenance_write`]), so requests needing the database do
/// not wait out this budget. A quarter second matches the request-path retry
/// wait.
const FOLD_BUSY_WAIT: Duration = Duration::from_millis(250);

/// Folds that did not run because the database was busy, either in this
/// process (connection mutex held) or in another (SQLite write lock held).
/// Deferred counters stay pending in memory and are written by the next fold.
static FOLDS_DEFERRED: AtomicU64 = AtomicU64::new(0);

/// Number of minute folds deferred by database contention since process start.
pub fn folds_deferred_total() -> u64 {
    FOLDS_DEFERRED.load(std::sync::atomic::Ordering::Relaxed)
}

/// Fold at most once per minute without delaying a request loop on the shared DB.
///
/// A fold that finds the database busy is deferred, not failed: the in-memory
/// counters only advance their folded marks after a commit, so the next run
/// writes everything this one could not.
pub fn maybe_spawn_fold(db: Option<Arc<DbMutex>>) {
    static IN_FLIGHT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    static LAST: std::sync::OnceLock<Mutex<Option<Instant>>> = std::sync::OnceLock::new();
    use std::sync::atomic::Ordering;

    let Some(db) = db else {
        return;
    };
    let mut last = LAST
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if last.is_some_and(|value| value.elapsed() < crate::db::maintenance_interval()) {
        return;
    }
    let Some(running) = ClearRunning::acquire(&IN_FLIGHT) else {
        return;
    };
    *last = Some(Instant::now());
    drop(last);

    let spawn = std::thread::Builder::new()
        .name("aft-write-ledger-fold".to_owned())
        .spawn(move || {
            let _running = running;
            let pass = Pass::WriteLedger;
            let now = SystemTime::now();
            let now_ms = now
                .duration_since(UNIX_EPOCH)
                .map(|duration| duration.as_millis().min(u128::from(u64::MAX)) as u64)
                .unwrap_or(0);
            let budget = crate::db::maintenance_busy_budget(FOLD_BUSY_WAIT);
            match crate::db::maintenance_write(&db, budget, |conn| {
                crate::write_ledger::fold_minute(conn, now_ms)
            }) {
                Ok(()) => {
                    pass.succeeded(now);
                    crate::slog_debug!("write ledger minute fold committed");
                }
                Err(crate::db::MaintenanceWriteError::Busy(error)) => {
                    FOLDS_DEFERRED.fetch_add(1, Ordering::Relaxed);
                    crate::slog_debug!(
                        "write ledger minute fold deferred: {error}; pending counters stay in memory for the next fold"
                    );
                }
                Err(crate::db::MaintenanceWriteError::MutexHeld) => {
                    FOLDS_DEFERRED.fetch_add(1, Ordering::Relaxed);
                }
                Err(crate::db::MaintenanceWriteError::Poisoned) => {
                    tracing::warn!(reason = "mutex_poisoned", "write ledger minute fold skipped because the database mutex was poisoned");
                }
                Err(crate::db::MaintenanceWriteError::Failed(error)) => {
                    tracing::warn!(error = %error, "write ledger minute fold failed")
                }
            }
        });
    if let Err(error) = spawn {
        Pass::WriteLedger.failed(format_args!("could not start the fold: {error}"));
    }
}
