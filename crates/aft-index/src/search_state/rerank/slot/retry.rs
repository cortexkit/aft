use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Instant;

use super::{lock, Attempt};

const MAX_PENDING: usize = 1024;
const WORKERS: usize = 4;
static POOL: OnceLock<Option<Arc<Pool>>> = OnceLock::new();

#[derive(Default)]
struct Jobs {
    by_deadline: BTreeMap<(Instant, u64), Attempt>,
    deadline_by_slot: HashMap<u64, Instant>,
}

#[derive(Default)]
struct Pool {
    jobs: Mutex<Jobs>,
    changed: Condvar,
}

impl Pool {
    fn start() -> Option<Arc<Self>> {
        let pool = Arc::new(Self::default());
        let mut started = false;
        for _ in 0..WORKERS {
            let worker = Arc::clone(&pool);
            started |= std::thread::Builder::new()
                .name("aft-rerank-retry".into())
                .spawn(move || loop {
                    worker.next().run()
                })
                .is_ok();
        }
        started.then_some(pool)
    }

    fn next(&self) -> Attempt {
        let mut jobs = lock(&self.jobs);
        loop {
            if let Some((&(at, id), _)) = jobs.by_deadline.first_key_value() {
                let wait = at.saturating_duration_since(Instant::now());
                if wait.is_zero() {
                    jobs.deadline_by_slot.remove(&id);
                    return jobs.by_deadline.pop_first().expect("due job").1;
                }
                jobs = self
                    .changed
                    .wait_timeout(jobs, wait)
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .0;
            } else {
                jobs = self
                    .changed
                    .wait(jobs)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
        }
    }
}

pub(super) fn schedule(at: Instant, attempt: Attempt) -> bool {
    let Some(pool) = POOL.get_or_init(Pool::start) else {
        return false;
    };
    let mut jobs = lock(&pool.jobs);
    if jobs.by_deadline.len() == MAX_PENDING {
        return false;
    }
    let id = attempt.id;
    jobs.deadline_by_slot.insert(id, at);
    jobs.by_deadline.insert((at, id), attempt);
    pool.changed.notify_one();
    true
}

pub(super) fn remove(id: u64) {
    if let Some(Some(pool)) = POOL.get() {
        let mut jobs = lock(&pool.jobs);
        if let Some(at) = jobs.deadline_by_slot.remove(&id) {
            let attempt = jobs.by_deadline.remove(&(at, id));
            pool.changed.notify_all();
            drop(jobs);
            drop(attempt);
        }
    }
}

#[cfg(test)]
pub(super) fn contains(id: u64) -> bool {
    POOL.get()
        .and_then(Option::as_ref)
        .is_some_and(|pool| lock(&pool.jobs).deadline_by_slot.contains_key(&id))
}
