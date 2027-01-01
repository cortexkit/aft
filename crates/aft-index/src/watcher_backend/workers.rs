//! A root runs one bounded turn, then returns to the end of the ready queue.
//! Idle roots own no thread and no worker waits for a root's next event.

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};

const WORKERS: usize = 2;
#[cfg(target_os = "linux")]
const MAX_BACKEND_WORKERS: usize = 64;
// Even if 64 filter turns are blocked in OS calls, ordinary roots can run.
const MAX_FILTER_WORKERS: usize = 66;
const STALLED_TURN: Duration = Duration::from_millis(500);
const EXTRA_WORKER_IDLE: Duration = Duration::from_secs(2);
pub(crate) const EVENTS_PER_TURN: usize = 32;

pub(crate) enum Turn {
    Ready,
    Park(Option<Instant>),
    Done,
}

type Job = Box<dyn FnMut() -> Turn + Send>;

pub(crate) struct Pool {
    name: &'static str,
    max_workers: usize,
    supervisor: &'static Arc<Supervisor>,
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
    running: BTreeSet<(Instant, u64)>,
    workers: usize,
    alarm: Option<Instant>,
    spawn_backoff: Option<Instant>,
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
    wake_queued: Arc<AtomicBool>,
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
        self.wake_locked(&mut state);
    }

    pub(crate) fn wake_without_waiting(&self) {
        if let Some(mut state) = self.pool.state.try_lock() {
            self.wake_locked(&mut state);
        } else if !self.wake_queued.swap(true, Ordering::AcqRel) {
            // A native producer must not wait for the worker queue lock.
            let _ = self
                .pool
                .supervisor
                .control
                .send(Control::Wake(self.clone()));
        }
    }

    fn wake_locked(&self, state: &mut State) {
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
                self.pool.arm_if_needed(state);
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

#[cfg(target_os = "linux")]
pub(crate) fn backend() -> io::Result<&'static Arc<Pool>> {
    static POOL: OnceLock<Option<Arc<Pool>>> = OnceLock::new();
    pool(&POOL, "aft-inotify-work", MAX_BACKEND_WORKERS)
}

pub(crate) fn filter() -> io::Result<&'static Arc<Pool>> {
    static POOL: OnceLock<Option<Arc<Pool>>> = OnceLock::new();
    pool(&POOL, "aft-watcher-work", MAX_FILTER_WORKERS)
}

fn pool(
    slot: &'static OnceLock<Option<Arc<Pool>>>,
    name: &'static str,
    max_workers: usize,
) -> io::Result<&'static Arc<Pool>> {
    slot.get_or_init(|| {
        let pool = Arc::new(Pool {
            name,
            max_workers,
            supervisor: Supervisor::shared()?,
            state: Mutex::new(State {
                workers: WORKERS,
                ..State::default()
            }),
            changed: Condvar::new(),
            finished: Condvar::new(),
        });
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
    fn stall_alarm(&self, state: &State, now: Instant) -> Option<Instant> {
        if state.running.len() != state.workers || state.workers >= self.max_workers {
            return None;
        }
        let due = if state.ready.is_empty() {
            state.deadlines.first()?.0
        } else {
            now
        };
        let last_started = state.running.last()?.0;
        Some(
            (last_started + STALLED_TURN)
                .max(due)
                .max(state.spawn_backoff.unwrap_or(now)),
        )
    }

    fn arm_if_needed(self: &Arc<Self>, state: &mut State) {
        let Some(at) = self.stall_alarm(state, Instant::now()) else {
            return;
        };
        // An early alarm can simply recheck the pool. Replacing it on every
        // short turn would wake the supervisor throughout an ordinary burst.
        if state.alarm.is_none_or(|armed| at < armed) {
            state.alarm = Some(at);
            self.supervisor.arm(self, at);
        }
    }

    fn on_alarm(self: &Arc<Self>, armed: Instant) {
        let mut state = self.state.lock();
        if state.alarm != Some(armed) {
            return;
        }
        state.alarm = None;
        let now = Instant::now();
        match self.stall_alarm(&state, now) {
            None => return,
            Some(at) if at > now => {
                self.arm_if_needed(&mut state);
                return;
            }
            Some(_) => {}
        }
        // Reserve the slot before spawning so saturation is checked against
        // the additional worker even before its first turn starts.
        state.workers += 1;
        drop(state);
        let worker = self.clone();
        if std::thread::Builder::new()
            .name(self.name.to_owned())
            .spawn(move || worker.run())
            .is_err()
        {
            let mut state = self.state.lock();
            state.workers -= 1;
            state.spawn_backoff = Some(Instant::now() + STALLED_TURN);
            self.arm_if_needed(&mut state);
        }
    }

    #[cfg(test)]
    pub(super) fn worker_count(&self) -> usize {
        self.state.lock().workers
    }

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
            wake_queued: Arc::new(AtomicBool::new(false)),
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
        self.arm_if_needed(&mut state);
        drop(state);
        connect(signal.clone());
        signal.wake();
        self.changed.notify_one();
        signal
    }

    fn next(self: &Arc<Self>, idle_since: Instant) -> Option<(Instant, u64, Job)> {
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
                let job = entry.job.take().expect("ready job body");
                state.running.insert((now, id));
                self.arm_if_needed(&mut state);
                return Some((now, id, job));
            }
            let retire_at = (state.workers > WORKERS).then(|| idle_since + EXTRA_WORKER_IDLE);
            if retire_at.is_some_and(|at| at <= now) {
                state.workers -= 1;
                // If this was the only idle worker, the supervisor must now
                // watch any pending deadline on behalf of the busy workers.
                self.arm_if_needed(&mut state);
                return None;
            }
            if let Some(at) = state
                .deadlines
                .first()
                .map(|(at, _)| *at)
                .into_iter()
                .chain(retire_at)
                .min()
            {
                self.changed
                    .wait_for(&mut state, at.saturating_duration_since(now));
            } else {
                self.changed.wait(&mut state);
            }
        }
    }

    fn run(self: &Arc<Self>) {
        while let Some((began, id, mut job)) = self.next(Instant::now()) {
            let turn = std::panic::catch_unwind(std::panic::AssertUnwindSafe(&mut job))
                .unwrap_or(Turn::Done);
            if matches!(turn, Turn::Done) {
                // A job may drop a watcher with its own shutdown protocol.
                // Other roots must still be able to schedule while it cleans up.
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(job)));
                let mut state = self.state.lock();
                state.running.remove(&(began, id));
                state.entries.remove(&id);
                self.finished.notify_all();
                continue;
            }
            let mut state = self.state.lock();
            state.running.remove(&(began, id));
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

struct Supervisor {
    control: crossbeam_channel::Sender<Control>,
}

enum Control {
    Arm(Instant, Weak<Pool>),
    Wake(Signal),
}

impl Supervisor {
    fn shared() -> Option<&'static Arc<Self>> {
        static SUPERVISOR: OnceLock<Option<Arc<Supervisor>>> = OnceLock::new();
        SUPERVISOR
            .get_or_init(|| {
                let (control, inbox) = crossbeam_channel::unbounded();
                std::thread::Builder::new()
                    .name("aft-watch-alarm".into())
                    .spawn(move || Self::run(inbox))
                    .ok()?;
                Some(Arc::new(Self { control }))
            })
            .as_ref()
    }

    fn arm(&self, pool: &Arc<Pool>, at: Instant) {
        let _ = self.control.send(Control::Arm(at, Arc::downgrade(pool)));
    }

    fn run(inbox: crossbeam_channel::Receiver<Control>) {
        let mut alarms = HashMap::<usize, (Instant, Weak<Pool>)>::new();
        loop {
            let control =
                if let Some((&key, &(at, _))) = alarms.iter().min_by_key(|(_, (at, _))| *at) {
                    if at <= Instant::now() {
                        let (_, pool) = alarms.remove(&key).expect("due watcher alarm");
                        if let Some(pool) = pool.upgrade() {
                            pool.on_alarm(at);
                        }
                        continue;
                    }
                    match inbox.recv_deadline(at) {
                        Ok(control) => control,
                        Err(crossbeam_channel::RecvTimeoutError::Timeout) => continue,
                        Err(crossbeam_channel::RecvTimeoutError::Disconnected) => return,
                    }
                } else if let Ok(control) = inbox.recv() {
                    control
                } else {
                    return;
                };
            match control {
                Control::Arm(at, pool) => {
                    alarms.insert(pool.as_ptr() as usize, (at, pool));
                }
                Control::Wake(signal) => {
                    signal.wake_queued.store(false, Ordering::Release);
                    signal.wake();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn a_native_inbox_wake_survives_repeated_pool_lock_contention() {
        use crate::watcher_filter::raw_inbox::raw_event_channel_with_capacity;

        const ROUNDS: u32 = 2048;
        const TIMEOUT: Duration = Duration::from_secs(3);
        static POOL: OnceLock<Option<Arc<Pool>>> = OnceLock::new();
        let pool = pool(&POOL, "aft-test-watch-wake", MAX_FILTER_WORKERS).unwrap();
        let (raw, inbox) = raw_event_channel_with_capacity(1);
        let waker = inbox.waker();
        let (report, ran) = mpsc::channel();
        let signal = pool.submit(
            move || match inbox.try_recv() {
                Ok(Ok(event)) => {
                    let id = event.info().unwrap().parse::<u32>().unwrap();
                    report.send(id).unwrap();
                    Turn::Park(None)
                }
                Err(mpsc::TryRecvError::Disconnected) => Turn::Done,
                Err(mpsc::TryRecvError::Empty) => Turn::Park(None),
                Ok(Err(error)) => panic!("unexpected raw error: {error}"),
            },
            |signal| waker.connect(signal),
        );
        let (send_event, requested) = mpsc::channel::<u32>();
        let (sent, enqueued) = mpsc::channel();
        let sender = std::thread::spawn(move || {
            for id in requested {
                raw.send(Ok(
                    notify::Event::new(notify::EventKind::Other).set_info(&id.to_string())
                ))
                .unwrap();
                sent.send(()).unwrap();
            }
        });
        for id in 0..ROUNDS {
            let deadline = Instant::now() + TIMEOUT;
            let mut state = pool.state.lock();
            while !matches!(state.entries[&signal.id].phase, Phase::Parked(None)) {
                assert!(Instant::now() < deadline, "turn {id} did not park");
                pool.changed
                    .wait_for(&mut state, Duration::from_micros(250));
            }
            send_event.send(id).unwrap();
            let result = enqueued.recv_timeout(TIMEOUT);
            drop(state);
            result.expect("the producer waited for the pool lock");
            assert_eq!(ran.recv_timeout(TIMEOUT), Ok(id), "turn {id} lost its wake");
        }
        drop(send_event);
        sender.join().unwrap();
        signal.wait();
    }

    #[test]
    fn deadlines_get_workers_without_another_wake_even_after_a_spare_retires() {
        static POOL: OnceLock<Option<Arc<Pool>>> = OnceLock::new();
        let pool = pool(&POOL, "aft-test-watch", MAX_FILTER_WORKERS).unwrap();
        let due = Instant::now() + Duration::from_secs(2);
        let timer = |at| {
            let (report, ran) = mpsc::channel();
            let job = pool.submit(
                move || {
                    if Instant::now() < at {
                        Turn::Park(Some(at))
                    } else {
                        report.send(()).unwrap();
                        Turn::Done
                    }
                },
                |_| {},
            );
            (job, ran)
        };
        let (deadline, ran) = timer(due);
        let mut held = Vec::new();
        for _ in 0..WORKERS {
            let (entered, running) = mpsc::channel();
            let (release, proceed) = mpsc::channel::<()>();
            let job = pool.submit(
                move || {
                    let _ = entered.send(());
                    let _ = proceed.recv();
                    Turn::Done
                },
                |_| {},
            );
            held.push((job, release));
            running.recv_timeout(Duration::from_secs(1)).unwrap();
        }
        assert!(
            Instant::now() < due,
            "the worker turns must be held before the deadline"
        );
        ran.recv_timeout(Duration::from_secs(5)).unwrap();
        deadline.wait();
        assert!(pool.worker_count() > WORKERS);
        // Install the later deadline while the spare is idle. No alarm is
        // needed until that spare leaves the two blocked workers on their own.
        let next_due = Instant::now() + EXTRA_WORKER_IDLE + Duration::from_secs(2);
        let (later, ran_later) = timer(next_due);
        while pool.worker_count() > WORKERS {
            assert!(
                Instant::now() < next_due,
                "the spare should retire before the later deadline"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        ran_later.recv_timeout(Duration::from_secs(5)).unwrap();
        later.wait();
        assert!(pool.worker_count() > WORKERS);
        for (job, release) in held {
            drop(release);
            job.wait();
        }
    }
}
