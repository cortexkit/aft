//! The process-wide pools that run the checkouts' background work, and the
//! order in which their jobs start.
//!
//! In the refresh pool a checkout that a call waits for goes before all
//! others. Of the refreshes that no call waits for, one runs at a time, and
//! other work no call waits for (comparing a checkout with its files,
//! publishing what queries resolved) leaves one place free. So a call finds a
//! place at once even while every bound checkout has work queued. Of the
//! comparisons that follow a watcher's start, one runs at a time, since a
//! restart of AFT starts the watchers of many folders together.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use crate::data_layer::callgraph::resolver_pool::Waiters;

/// The process-wide pool a kind of background work runs in. Each pool runs
/// at most `cap` jobs at once, across every checkout, and queues the rest.
#[derive(Clone, Copy, Debug)]
pub(in crate::data_layer) enum Pool {
    /// Builds: CPU- and memory-heavy, so few at once.
    Build,
    /// Meaning-search fill rounds, which mostly wait on an embedding backend.
    Fill,
    /// Call-graph refreshes and rescans after edits: short, and wanted soon.
    Refresh,
    /// Filling a root's symbol cache from the store's records.
    Symbols,
}

/// What decides when a queued job starts.
#[derive(Clone)]
pub(in crate::data_layer) enum Turn {
    /// In submission order.
    InOrder,
    /// Work of the refresh pool, for the checkout that `waiters` counts the
    /// calls of.
    Checkout {
        waiters: Arc<Waiters>,
        /// It resolves the call graph again, rather than comparing files or
        /// publishing.
        refresh: bool,
    },
    /// The refresh pool's comparison after a watcher's start, which no call
    /// ever waits for.
    AfterWatcherStart,
    /// Before the others once a tool call has reached the root.
    Symbols { called: Arc<AtomicBool> },
}

impl Turn {
    /// Whether a call wants this job's result.
    fn asked_for(&self) -> bool {
        match self {
            Turn::InOrder | Turn::AfterWatcherStart => false,
            Turn::Checkout { waiters, .. } => waiters.any(),
            Turn::Symbols { called } => called.load(Ordering::SeqCst),
        }
    }
}

impl Pool {
    pub(super) fn cap(self) -> usize {
        match self {
            Pool::Build => crate::data_layer::checkout::COLD_BUILD_CAP,
            Pool::Fill | Pool::Symbols => 2,
            Pool::Refresh => 4,
        }
    }

    fn state(self) -> &'static parking_lot::Mutex<PoolState> {
        static BUILD: parking_lot::Mutex<PoolState> = parking_lot::Mutex::new(PoolState::new());
        static FILL: parking_lot::Mutex<PoolState> = parking_lot::Mutex::new(PoolState::new());
        static REFRESH: parking_lot::Mutex<PoolState> = parking_lot::Mutex::new(PoolState::new());
        static SYMBOLS: parking_lot::Mutex<PoolState> = parking_lot::Mutex::new(PoolState::new());
        match self {
            Pool::Build => &BUILD,
            Pool::Fill => &FILL,
            Pool::Refresh => &REFRESH,
            Pool::Symbols => &SYMBOLS,
        }
    }

    /// Runs `job` when `turn` allows it and a place in the pool is free.
    pub(in crate::data_layer) fn submit(self, turn: Turn, job: PoolJob) {
        self.state().lock().queue.push_back((turn, job));
        self.start_ready();
    }

    /// Holds the one place for refreshes that no call waits for, until the
    /// returned sender drops. Returns once it is held.
    #[cfg(any(test, feature = "test-support"))]
    pub(super) fn hold_unasked_refreshes_for_test() -> std::sync::mpsc::Sender<()> {
        Self::hold_refresh_place_for_test(Turn::Checkout {
            waiters: Arc::default(),
            refresh: true,
        })
    }

    /// The same for a job of the refresh pool with any `turn`.
    #[cfg(any(test, feature = "test-support"))]
    pub(super) fn hold_refresh_place_for_test(turn: Turn) -> std::sync::mpsc::Sender<()> {
        let (holding, held) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        Pool::Refresh.submit(
            turn,
            Box::new(move || {
                holding.send(()).unwrap();
                let _ = released.recv();
            }),
        );
        held.recv_timeout(std::time::Duration::from_secs(60))
            .expect("the place stayed taken");
        release
    }

    /// Whether a comparison that follows a watcher's start is queued.
    #[cfg(any(test, feature = "test-support"))]
    pub(super) fn after_watcher_start_queued_for_test() -> bool {
        let state = Pool::Refresh.state().lock();
        state
            .queue
            .iter()
            .any(|(turn, _)| matches!(turn, Turn::AfterWatcherStart))
    }

    /// Whether a refresh of the checkout `waiters` belongs to is queued.
    #[cfg(any(test, feature = "test-support"))]
    pub(super) fn refresh_queued_for_test(asked: &Arc<Waiters>) -> bool {
        Pool::Refresh.state().lock().queue.iter().any(|(turn, _)| {
            matches!(turn, Turn::Checkout { waiters, refresh: true } if Arc::ptr_eq(waiters, asked))
        })
    }

    /// Starts every queued job that may start now. Whatever changes the turn
    /// of a job already queued, as a call that begins to wait for its
    /// checkout does, calls this.
    pub(in crate::data_layer) fn start_ready(self) {
        loop {
            let mut state = self.state().lock();
            let profile = crate::memory::profile::current_effective().value.profile();
            let Some(admitted) = state.admit(self.cap()) else {
                return;
            };
            drop(state);
            self.spawn(admitted, profile);
        }
    }

    /// A thread that runs `job`, then whatever queued behind it, until
    /// nothing queued may start.
    fn spawn(
        self,
        (place, job): (u64, PoolJob),
        mut profile: crate::memory::profile::MemoryProfile,
    ) {
        let spawned = std::thread::Builder::new()
            .name(format!("aft-data-{self:?}").to_lowercase())
            .spawn(move || {
                let mut next = Some((place, job));
                while let Some((place, job)) = next.take() {
                    // A job that panics must still give its place back:
                    // otherwise each panic holds one of the pool's few
                    // places until the daemon restarts, and every job queued
                    // behind them never runs.
                    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        crate::memory::profile::admitted(profile, job)
                    }));
                    if let Err(panic) = outcome {
                        let message = panic
                            .downcast_ref::<&str>()
                            .map(|message| (*message).to_string())
                            .or_else(|| panic.downcast_ref::<String>().cloned())
                            .unwrap_or_else(|| "non-string panic payload".to_string());
                        crate::slog_warn!("data layer {self:?} job panicked: {message}");
                    }
                    if matches!(self, Pool::Build) {
                        // A build frees most of what it allocated when it
                        // ends. Hand those pages back now, as dead code does
                        // after a run, rather than holding them until the
                        // daemon's periodic relief comes round.
                        #[cfg(any(target_os = "linux", target_os = "macos"))]
                        crate::memory::return_free_pages(
                            crate::memory::AllocatorReliefSource::BuildPoolJob,
                        );
                    }
                    let mut state = self.state().lock();
                    state.leave(place);
                    profile = crate::memory::profile::current();
                    next = state.admit(self.cap());
                }
            });
        if let Err(error) = spawned {
            self.state().lock().leave(place);
            crate::slog_warn!("data layer could not start a {self:?} worker: {error}");
        }
    }
}

pub(in crate::data_layer) type PoolJob = Box<dyn FnOnce() + Send + 'static>;

pub(super) struct PoolState {
    /// The jobs that hold a place, by the number it was given.
    running: Vec<(u64, Turn)>,
    pub(super) queue: std::collections::VecDeque<(Turn, PoolJob)>,
    next_place: u64,
}

impl PoolState {
    pub(super) const fn new() -> Self {
        Self {
            running: Vec::new(),
            queue: std::collections::VecDeque::new(),
            next_place: 0,
        }
    }

    /// The job that starts next, with its place, or `None` while none may.
    pub(super) fn admit(&mut self, cap: usize) -> Option<(u64, PoolJob)> {
        if self.running.len() >= cap {
            return None;
        }
        let (turn, job) = self.queue.remove(self.next(cap)?)?;
        let place = self.next_place;
        self.next_place += 1;
        self.running.push((place, turn));
        Some((place, job))
    }

    fn leave(&mut self, place: u64) {
        self.running.retain(|(held, _)| *held != place);
    }

    /// Where in the queue the next job stands. Asked anew each time, since a
    /// call can begin or stop waiting for a job in the queue or running.
    fn next(&self, cap: usize) -> Option<usize> {
        if let Some(asked_for) = self.queue.iter().position(|(turn, _)| turn.asked_for()) {
            return Some(asked_for);
        }
        let (mut unasked, mut refreshes, mut after_start) = (0, 0, 0);
        for (_, turn) in &self.running {
            match turn {
                Turn::Checkout { refresh, .. } if !turn.asked_for() => {
                    unasked += 1;
                    refreshes += usize::from(*refresh);
                }
                Turn::AfterWatcherStart => {
                    unasked += 1;
                    after_start += 1;
                }
                _ => {}
            }
        }
        self.queue.iter().position(|(turn, _)| match turn {
            Turn::AfterWatcherStart => unasked + 1 < cap && after_start == 0,
            Turn::Checkout { refresh, .. } => unasked + 1 < cap && (!refresh || refreshes == 0),
            Turn::InOrder | Turn::Symbols { .. } => true,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CAP: usize = 4;

    fn work(waiters: &Arc<Waiters>, refresh: bool) -> (Turn, PoolJob) {
        let turn = Turn::Checkout {
            waiters: Arc::clone(waiters),
            refresh,
        };
        (turn, Box::new(|| {}))
    }

    /// The checkouts whose jobs run, as positions in `folders`.
    fn running(state: &PoolState, folders: &[Arc<Waiters>]) -> Vec<usize> {
        state
            .running
            .iter()
            .map(|(_, turn)| {
                let Turn::Checkout { waiters, .. } = turn else {
                    panic!("only checkouts' work is queued here");
                };
                folders
                    .iter()
                    .position(|folder| Arc::ptr_eq(folder, waiters))
                    .unwrap()
            })
            .collect()
    }

    fn admit_all(state: &mut PoolState) {
        while state.admit(CAP).is_some() {}
    }

    #[test]
    fn one_unasked_refresh_runs_and_a_waited_for_folder_overtakes_the_rest() {
        let folders = (0..6)
            .map(|_| Arc::default())
            .collect::<Vec<Arc<Waiters>>>();
        let mut state = PoolState::new();
        for folder in &folders {
            state.queue.push_back(work(folder, true));
        }
        admit_all(&mut state);
        assert_eq!(running(&state, &folders), [0]);

        let _fourth = folders[4].enter();
        let _sixth = folders[5].enter();
        admit_all(&mut state);
        assert_eq!(running(&state, &folders), [0, 4, 5]);

        // The running refresh is now waited for, so another may start.
        let _first = folders[0].enter();
        admit_all(&mut state);
        assert_eq!(running(&state, &folders), [0, 4, 5, 1]);

        state.leave(0);
        assert!(state.admit(CAP).is_none(), "a second unasked refresh began");
        state.leave(3);
        admit_all(&mut state);
        assert_eq!(running(&state, &folders), [4, 5, 2]);
    }

    #[test]
    fn folder_checks_pass_queued_refreshes_and_leave_one_place_for_a_call() {
        let folders = (0..8)
            .map(|_| Arc::default())
            .collect::<Vec<Arc<Waiters>>>();
        let mut state = PoolState::new();
        for (index, folder) in folders.iter().enumerate() {
            state.queue.push_back(work(folder, index < 3));
        }
        admit_all(&mut state);
        assert_eq!(running(&state, &folders), [0, 3, 4]);
        let _waiting = folders[2].enter();
        admit_all(&mut state);
        assert_eq!(running(&state, &folders), [0, 3, 4, 2]);
    }

    #[test]
    fn one_comparison_after_a_watcher_start_runs_and_a_waited_for_folder_goes_first() {
        let mut state = PoolState::new();
        let folder: Arc<Waiters> = Arc::default();
        for _ in 0..3 {
            state
                .queue
                .push_back((Turn::AfterWatcherStart, Box::new(|| {})));
        }
        state.queue.push_back(work(&folder, true));
        let running = |state: &PoolState| {
            state
                .running
                .iter()
                .map(|(_, turn)| matches!(turn, Turn::AfterWatcherStart))
                .collect::<Vec<_>>()
        };
        let waiting = folder.enter();
        admit_all(&mut state);
        assert_eq!(running(&state), [false, true]);
        drop(waiting);
        state.leave(1);
        admit_all(&mut state);
        assert_eq!(running(&state), [false, true], "the next one, alone again");
    }

    #[test]
    fn symbols_of_a_called_root_go_before_the_ones_nobody_called() {
        let called = (0..4)
            .map(|_| Arc::default())
            .collect::<Vec<Arc<AtomicBool>>>();
        let (started, order) = std::sync::mpsc::channel();
        let mut state = PoolState::new();
        for (index, called) in called.iter().enumerate() {
            let started = started.clone();
            state.queue.push_back((
                Turn::Symbols {
                    called: Arc::clone(called),
                },
                Box::new(move || started.send(index).unwrap()),
            ));
        }
        called[2].store(true, Ordering::Release);
        for _ in 0..4 {
            let (place, job) = state.admit(1).unwrap();
            assert!(state.admit(1).is_none());
            job();
            state.leave(place);
        }
        assert_eq!(order.try_iter().collect::<Vec<_>>(), [2, 0, 1, 3]);
    }
}
