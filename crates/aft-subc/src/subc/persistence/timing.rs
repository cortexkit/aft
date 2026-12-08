use std::cell::Cell;
use std::time::{Duration, Instant};

use super::PhaseTrace;

/// A blocking persistence worker can wait for the App's handle slot and then
/// for the shared connection. Neither wait is time spent executing SQL.
#[derive(Default, Debug, Clone, Copy)]
pub(in crate::subc) struct DbTiming {
    slot: Duration,
    connection: Duration,
    worker: Duration,
}

thread_local! {
    static TIMING: Cell<Option<DbTiming>> = const { Cell::new(None) };
}

impl DbTiming {
    pub(in crate::subc) fn record(
        self,
        trace: &mut PhaseTrace,
        worker: &'static str,
        slot: &'static str,
        connection: &'static str,
    ) {
        trace.note_pre_dispatch_stage(worker, self.worker);
        trace.note_pre_dispatch_stage(slot, self.slot);
        trace.note_pre_dispatch_stage(connection, self.connection);
    }
}

/// Collect only synchronous work on this worker thread, never across an await.
pub(in crate::subc) fn measure<T>(run: impl FnOnce() -> T) -> (T, DbTiming) {
    struct Restore(Option<DbTiming>);
    impl Drop for Restore {
        fn drop(&mut self) {
            TIMING.set(self.0);
        }
    }
    let _restore = Restore(TIMING.replace(Some(DbTiming::default())));
    let started = Instant::now();
    let result = run();
    let mut timing = TIMING.get().unwrap_or_default();
    timing.worker = started.elapsed();
    (result, timing)
}

pub(in crate::subc) fn slot<T>(get: impl FnOnce() -> T) -> T {
    acquisition(get, |timing| &mut timing.slot)
}

pub(in crate::subc) fn connection<T>(lock: impl FnOnce() -> T) -> T {
    acquisition(lock, |timing| &mut timing.connection)
}

fn acquisition<T>(lock: impl FnOnce() -> T, field: fn(&mut DbTiming) -> &mut Duration) -> T {
    let Some(mut timing) = TIMING.get() else {
        return lock();
    };
    let started = Instant::now();
    let result = lock();
    *field(&mut timing) += started.elapsed();
    TIMING.set(Some(timing));
    result
}
