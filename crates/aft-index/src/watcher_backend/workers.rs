//! A root runs one bounded turn, then returns to the end of the ready queue.
//! Idle roots own no thread and no worker waits for a root's next event.

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::io;
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use parking_lot::{Condvar, Mutex};

const WORKERS: usize = 2;
pub(crate) const EVENTS_PER_TURN: usize = 32;

pub(crate) enum Turn {
    Ready,
    Park(Option<Instant>),
    Done,
}

type Job = Box<dyn FnMut() -> Turn + Send>;

#[derive(Default)]
pub(crate) struct Pool {
    state: Mutex<State>,
    changed: Condvar,
    finished: Condvar,
}

#[derive(Default)]
struct State {
    next_id: u64,
    entries: HashMap<u64, Entry>,
    ready: VecDeque<u64>,
    deadlines: BTreeSet<(Instant, u64)>,
}

struct Entry {
    job: Option<Job>,
    phase: Phase,
}

enum Phase {
    Ready,
    Running { woken: bool },
    Parked(Option<Instant>),
}

#[derive(Clone, Debug)]
pub(crate) struct Signal {
    pool: Arc<Pool>,
    id: u64,
}

impl std::fmt::Debug for Pool {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("watcher worker pool")
            .finish_non_exhaustive()
    }
}

impl Signal {
    pub(crate) fn wake(&self) {
        let mut state = self.pool.state.lock();
        let Some(entry) = state.entries.get_mut(&self.id) else {
            return;
        };
        match entry.phase {
            Phase::Ready => {}
            Phase::Running { ref mut woken } => *woken = true,
            Phase::Parked(deadline) => {
                entry.phase = Phase::Ready;
                if let Some(at) = deadline {
                    state.deadlines.remove(&(at, self.id));
                }
                state.ready.push_back(self.id);
                self.pool.changed.notify_one();
            }
        }
    }

    pub(crate) fn is_finished(&self) -> bool {
        !self.pool.state.lock().entries.contains_key(&self.id)
    }

    pub(crate) fn wait(&self) {
        let mut state = self.pool.state.lock();
        self.pool
            .finished
            .wait_while(&mut state, |state| state.entries.contains_key(&self.id));
    }

    pub(crate) fn wait_until(&self, deadline: Instant) -> bool {
        let mut state = self.pool.state.lock();
        self.pool.finished.wait_while_until(
            &mut state,
            |state| state.entries.contains_key(&self.id),
            deadline,
        );
        !state.entries.contains_key(&self.id)
    }
}

pub(crate) fn backend() -> io::Result<&'static Arc<Pool>> {
    static POOL: OnceLock<Option<Arc<Pool>>> = OnceLock::new();
    pool(&POOL, "aft-inotify-work")
}

pub(crate) fn filter() -> io::Result<&'static Arc<Pool>> {
    static POOL: OnceLock<Option<Arc<Pool>>> = OnceLock::new();
    pool(&POOL, "aft-watcher-work")
}

fn pool(slot: &'static OnceLock<Option<Arc<Pool>>>, name: &str) -> io::Result<&'static Arc<Pool>> {
    slot.get_or_init(|| {
        let pool = Arc::new(Pool::default());
        let (start, wait) = crossbeam_channel::bounded(WORKERS);
        for _ in 0..WORKERS {
            let worker = pool.clone();
            let wait = wait.clone();
            std::thread::Builder::new()
                .name(name.to_owned())
                .spawn(move || {
                    if wait.recv().is_ok() {
                        worker.run();
                    }
                })
                .ok()?;
        }
        for _ in 0..WORKERS {
            let _ = start.send(());
        }
        // Keep a successfully started pool for the lifetime of the process.
        Some(pool)
    })
    .as_ref()
    .ok_or_else(|| io::Error::other("could not start watcher workers"))
}

impl Pool {
    pub(crate) fn submit(
        self: &Arc<Self>,
        job: impl FnMut() -> Turn + Send + 'static,
        connect: impl FnOnce(Signal),
    ) -> Signal {
        let mut state = self.state.lock();
        let id = state.next_id;
        state.next_id += 1;
        let signal = Signal {
            pool: self.clone(),
            id,
        };
        // The first turn checks queues that filled during attachment. Later
        // sends wake this entry, including ones concurrent with that turn.
        state.entries.insert(
            id,
            Entry {
                job: Some(Box::new(job)),
                phase: Phase::Ready,
            },
        );
        state.ready.push_back(id);
        drop(state);
        connect(signal.clone());
        signal.wake();
        self.changed.notify_one();
        signal
    }

    fn next(&self) -> (u64, Job) {
        let mut state = self.state.lock();
        loop {
            let now = Instant::now();
            while state.deadlines.first().is_some_and(|(at, _)| *at <= now) {
                let (_, id) = state.deadlines.pop_first().expect("due deadline");
                state.entries.get_mut(&id).expect("parked job").phase = Phase::Ready;
                state.ready.push_back(id);
            }
            if let Some(id) = state.ready.pop_front() {
                if !state.ready.is_empty() {
                    self.changed.notify_one();
                }
                let entry = state.entries.get_mut(&id).expect("ready job");
                entry.phase = Phase::Running { woken: false };
                return (id, entry.job.take().expect("ready job body"));
            }
            if let Some(&(at, _)) = state.deadlines.first() {
                self.changed
                    .wait_for(&mut state, at.saturating_duration_since(now));
            } else {
                self.changed.wait(&mut state);
            }
        }
    }

    fn run(&self) {
        loop {
            let (id, mut job) = self.next();
            let turn = std::panic::catch_unwind(std::panic::AssertUnwindSafe(&mut job))
                .unwrap_or(Turn::Done);
            if matches!(turn, Turn::Done) {
                // A job may drop a watcher with its own shutdown protocol.
                // Other roots must still be able to schedule while it cleans up.
                drop(job);
                self.state.lock().entries.remove(&id);
                self.finished.notify_all();
                continue;
            }
            let mut state = self.state.lock();
            let entry = state.entries.get_mut(&id).expect("running job");
            let woken = matches!(entry.phase, Phase::Running { woken: true });
            entry.job = Some(job);
            match turn {
                Turn::Park(at) if !woken => {
                    entry.phase = Phase::Parked(at);
                    if let Some(at) = at {
                        state.deadlines.insert((at, id));
                    }
                }
                _ => {
                    entry.phase = Phase::Ready;
                    state.ready.push_back(id);
                }
            }
            self.changed.notify_one();
        }
    }
}
