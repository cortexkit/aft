use std::cell::Cell;
use std::time::{Duration, Instant};

use super::PhaseTrace;

/// A blocking persistence worker can wait for the App's handle slot and then
/// for the shared connection. Neither wait is time spent executing SQL.
#[derive(Default, Debug, Clone, Copy)]
pub(in crate::subc) struct DbTiming {
    /// Time from submission to the executor until a worker started the job.
    /// Zero unless the caller used [`measure_queued`].
    queue: Duration,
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

    pub(in crate::subc) fn queue(&self) -> Duration {
        self.queue
    }

    /// Queue wait plus the time the job ran on its worker.
    pub(in crate::subc) fn total(&self) -> Duration {
        self.queue + self.worker
    }

    /// One log fragment that splits a slow job into executor queue, handle
    /// slot, connection mutex and the remainder spent running SQL.
    pub(in crate::subc) fn summary(&self) -> String {
        let sql = self
            .worker
            .saturating_sub(self.slot)
            .saturating_sub(self.connection);
        format!(
            "queue_ms={:.3} worker_ms={:.3} db_slot_ms={:.3} db_lock_ms={:.3} sql_ms={:.3}",
            ms(self.queue),
            ms(self.worker),
            ms(self.slot),
            ms(self.connection),
            ms(sql)
        )
    }
}

fn ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

/// [`measure`] for a job submitted to the executor at `submitted`: also
/// records how long the job waited before a worker started it.
pub(in crate::subc) fn measure_queued<T>(
    submitted: Instant,
    run: impl FnOnce() -> T,
) -> (T, DbTiming) {
    let queue = submitted.elapsed();
    let (result, mut timing) = measure(run);
    timing.queue = queue;
    (result, timing)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn measure_queued_reports_the_wait_before_a_worker_started_the_job() {
        let submitted = Instant::now();
        std::thread::sleep(Duration::from_millis(30));
        let ((), timing) = measure_queued(submitted, || {
            connection(|| std::thread::sleep(Duration::from_millis(20)));
        });
        assert!(timing.queue() >= Duration::from_millis(30), "{timing:?}");
        assert!(timing.connection >= Duration::from_millis(20), "{timing:?}");
        assert!(timing.worker >= timing.connection, "{timing:?}");
        let summary = timing.summary();
        assert!(summary.starts_with("queue_ms="), "{summary}");
        assert!(summary.contains(" db_lock_ms="), "{summary}");

        // A job measured without a submission time reports no queue wait.
        let ((), plain) = measure(|| ());
        assert_eq!(plain.queue(), Duration::ZERO);
    }
}
