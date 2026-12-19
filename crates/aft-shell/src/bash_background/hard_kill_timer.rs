//! One process-wide timer that fires each local task's hard kill (its
//! `timeout`) at the moment it comes due.
//!
//! The watchdog also checks hard kills, but only on its periodic pass: every
//! 500 ms, on one thread shared by every project, after it has polled each
//! task's output and exit marker. A pass that runs late or slow, for example
//! on a loaded machine, delays every kill behind it. A command that exits on
//! its own before its kill is signalled is reported as finished normally, so
//! a late kill can let a command with `timeout: 200` run for seconds and
//! report success. This timer schedules the same timeout kill at the task's
//! deadline without waiting for a pass. The watchdog's check stays as the
//! backstop for anything this timer misses.
//!
//! The timer only decides when to look. At the deadline it reads the task's
//! current limit again, so a limit extended since it was armed re-arms the
//! timer instead of killing early. It never blocks on a task's state lock,
//! so one busy task cannot delay another task's kill.
//!
//! A deadline belongs to the task, not to the registry that armed it. More
//! than one registry can hold the same task (a project's replay can adopt a
//! saved remote task another registry restored), and the registry that armed
//! the deadline can detach while another still watches the command. So every
//! registry that watches a task is recorded, even while the task runs
//! remotely and has no local deadline yet, and the deadline fires through any
//! of them that is still running. A registry stops counting once it stops
//! watching the task or shuts down.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use super::registry::{BgTask, BgTaskRegistry, RegistryInner};
use super::BgTaskStatus;

/// How soon to look again after a busy state lock or a full kill queue.
const RETRY: Duration = Duration::from_millis(10);

/// A task identity that stays unique while an entry holds a weak reference
/// to the task, because the allocation cannot be reused until that is dropped.
type TaskKey = usize;

fn task_key(task: &Arc<BgTask>) -> TaskKey {
    Arc::as_ptr(task) as TaskKey
}

type Slot = (Instant, u64);

/// One task the timer knows about.
struct Watched {
    task: Weak<BgTask>,
    /// Every registry that watches the task. The deadline fires through the
    /// first one that has not shut down.
    watchers: Vec<Weak<RegistryInner>>,
    /// The armed deadline, if any. A remote task has none until it starts a
    /// local fallback.
    slot: Option<Slot>,
}

impl Watched {
    /// The first watcher that can still kill the task.
    fn live_watcher(&self) -> Option<Arc<RegistryInner>> {
        self.watchers
            .iter()
            .filter_map(Weak::upgrade)
            .find(|inner| !inner.shutdown.load(Ordering::SeqCst))
    }
}

#[derive(Default)]
struct Deadlines {
    /// Armed deadlines in firing order. The sequence number keeps two tasks
    /// with the same deadline apart.
    by_time: BTreeMap<Slot, TaskKey>,
    /// Each known task, so arming again or cancelling replaces its deadline.
    by_task: HashMap<TaskKey, Watched>,
    next_seq: u64,
}

impl Deadlines {
    /// Records `registry` as watching `task`. Also forgets tasks that no
    /// longer exist, whose records nothing else would remove.
    fn watch(&mut self, registry: &BgTaskRegistry, task: &Arc<BgTask>) -> TaskKey {
        let by_time = &mut self.by_time;
        self.by_task.retain(|_, watched| {
            let alive = watched.task.strong_count() > 0;
            if !alive {
                if let Some(slot) = watched.slot {
                    by_time.remove(&slot);
                }
            }
            alive
        });
        let key = task_key(task);
        let watched = self.by_task.entry(key).or_insert_with(|| Watched {
            task: Arc::downgrade(task),
            watchers: Vec::new(),
            slot: None,
        });
        watched.watchers.retain(|inner| inner.strong_count() > 0);
        if !watched
            .watchers
            .iter()
            .any(|inner| inner.as_ptr() == Arc::as_ptr(&registry.inner))
        {
            watched.watchers.push(Arc::downgrade(&registry.inner));
        }
        key
    }

    /// Sets the deadline of a task already recorded. Returns whether it is
    /// now the earliest, or `None` when the task is no longer recorded.
    fn schedule(&mut self, key: TaskKey, at: Instant) -> Option<bool> {
        let watched = self.by_task.get_mut(&key)?;
        if let Some(old) = watched.slot.take() {
            self.by_time.remove(&old);
        }
        let slot = (at, self.next_seq);
        self.next_seq += 1;
        watched.slot = Some(slot);
        self.by_time.insert(slot, key);
        Some(self.by_time.keys().next() == Some(&slot))
    }

    fn remove(&mut self, key: TaskKey) {
        if let Some(slot) = self.by_task.remove(&key).and_then(|watched| watched.slot) {
            self.by_time.remove(&slot);
        }
    }
}

struct Timer {
    deadlines: Mutex<Deadlines>,
    changed: Condvar,
}

/// The process's timer, started on first use. `None` when its thread could
/// not be started; the watchdog's periodic check still kills those tasks.
fn timer() -> Option<&'static Timer> {
    static TIMER: OnceLock<Option<&'static Timer>> = OnceLock::new();
    *TIMER.get_or_init(|| {
        let timer: &'static Timer = Box::leak(Box::new(Timer {
            deadlines: Mutex::new(Deadlines::default()),
            changed: Condvar::new(),
        }));
        match std::thread::Builder::new()
            .name("aft-bash-hard-kill".into())
            .spawn(move || run(timer))
        {
            Ok(_) => Some(timer),
            Err(error) => {
                crate::slog_warn!("failed to start bash hard-kill timer: {error}");
                None
            }
        }
    })
}

/// Records that `registry` watches `task`, and arms the task's hard kill from
/// its current limit. A remote task or a task without a limit gets no
/// deadline, as the watchdog checks none for it; the record still lets this
/// registry fire a deadline armed later, for example by a local fallback
/// started under another registry.
pub(super) fn arm(registry: &BgTaskRegistry, task: &Arc<BgTask>) {
    let remaining = {
        let Ok(state) = task.lock_state() else {
            return;
        };
        match state.metadata.timeout_ms {
            Some(limit_ms) if state.metadata.remote.is_none() => Some(
                Duration::from_millis(limit_ms)
                    .saturating_sub(task.elapsed_for_metadata(&state.metadata)),
            ),
            _ => None,
        }
    };
    watch_and_schedule(registry, task, remaining.map(|left| Instant::now() + left));
}

fn watch_and_schedule(registry: &BgTaskRegistry, task: &Arc<BgTask>, at: Option<Instant>) {
    let Some(timer) = timer() else {
        return;
    };
    let mut deadlines = timer
        .deadlines
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let key = deadlines.watch(registry, task);
    let earliest = at.and_then(|at| deadlines.schedule(key, at)) == Some(true);
    drop(deadlines);
    if earliest {
        timer.changed.notify_one();
    }
}

/// Looks at `task` again at `at`, if some registry still watches it.
fn reschedule(task: &Arc<BgTask>, at: Instant) {
    let Some(timer) = timer() else {
        return;
    };
    let mut deadlines = timer
        .deadlines
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let earliest = deadlines.schedule(task_key(task), at) == Some(true);
    drop(deadlines);
    if earliest {
        timer.changed.notify_one();
    }
}

/// Records that `registry` no longer watches `task`. Called when its watchdog
/// stops watching the task, so finished tasks do not stay queued until their
/// limit. The deadline stays armed while another running registry watches
/// the task.
pub(super) fn cancel(registry: &BgTaskRegistry, task: &Arc<BgTask>) {
    let Some(timer) = timer() else {
        return;
    };
    let mut deadlines = timer
        .deadlines
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let key = task_key(task);
    let Some(watched) = deadlines.by_task.get_mut(&key) else {
        return;
    };
    watched
        .watchers
        .retain(|inner| inner.strong_count() > 0 && inner.as_ptr() != Arc::as_ptr(&registry.inner));
    if watched.live_watcher().is_none() {
        deadlines.remove(key);
    }
}

#[cfg(all(test, unix))]
pub(super) fn arm_now_for_test(registry: &BgTaskRegistry, task: &Arc<BgTask>) {
    watch_and_schedule(registry, task, Some(Instant::now()));
}

#[cfg(all(test, unix))]
pub(super) fn armed_remaining_for_test(task: &Arc<BgTask>) -> Option<Duration> {
    let timer = timer()?;
    let deadlines = timer.deadlines.lock().unwrap();
    let (at, _) = deadlines.by_task.get(&task_key(task))?.slot?;
    Some(at.saturating_duration_since(Instant::now()))
}

#[cfg(all(test, unix))]
pub(super) fn is_armed_for_test(task: &Arc<BgTask>) -> bool {
    armed_remaining_for_test(task).is_some()
}

fn run(timer: &'static Timer) {
    let mut deadlines = timer
        .deadlines
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    loop {
        let Some(&(at, seq)) = deadlines.by_time.keys().next() else {
            deadlines = timer
                .changed
                .wait(deadlines)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            continue;
        };
        let now = Instant::now();
        if at > now {
            deadlines = timer
                .changed
                .wait_timeout(deadlines, at - now)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
            continue;
        }
        let key = deadlines
            .by_time
            .remove(&(at, seq))
            .expect("first deadline exists");
        let target = deadlines.by_task.get_mut(&key).and_then(|watched| {
            watched.slot = None;
            Some((watched.live_watcher(), watched.task.upgrade()?))
        });
        let target = match target {
            Some((Some(inner), task)) => Some((BgTaskRegistry { inner }, task)),
            // Nothing that can kill the task watches it any more.
            _ => {
                deadlines.remove(key);
                None
            }
        };
        drop(deadlines);
        if let Some((registry, task)) = target {
            // A panic here must not stop the timer for every other task.
            let _ =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| fire(&registry, &task)));
        }
        deadlines = timer
            .deadlines
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
    }
}

/// What a task's hard kill needs when its armed deadline arrives.
enum Due {
    /// The limit has passed on a running task: kill it now.
    Now,
    /// The limit was extended; look again after this long.
    After(Duration),
    /// The state lock was busy; look again shortly.
    Busy,
    /// The task finished, is being killed, or has no local limit.
    Never,
}

fn due(task: &BgTask) -> Due {
    let state = match task.state.try_lock() {
        Ok(state) => state,
        Err(std::sync::TryLockError::WouldBlock) => return Due::Busy,
        Err(std::sync::TryLockError::Poisoned(poison)) => poison.into_inner(),
    };
    // The same conditions as the watchdog's check: a running local task
    // whose limit has passed and that no kill is already stopping.
    if state.metadata.status != BgTaskStatus::Running
        || state.kill_in_flight
        || state.metadata.remote.is_some()
    {
        return Due::Never;
    }
    let Some(limit_ms) = state.metadata.timeout_ms else {
        return Due::Never;
    };
    let remaining =
        Duration::from_millis(limit_ms).saturating_sub(task.elapsed_for_metadata(&state.metadata));
    if remaining.is_zero() {
        Due::Now
    } else {
        Due::After(remaining)
    }
}

fn fire(registry: &BgTaskRegistry, task: &Arc<BgTask>) {
    match due(task) {
        Due::Now => {
            if !super::watchdog::schedule_timeout_kill(registry, task) {
                reschedule(task, Instant::now() + RETRY);
            }
        }
        Due::After(remaining) => reschedule(task, Instant::now() + remaining),
        Due::Busy => reschedule(task, Instant::now() + RETRY),
        Due::Never => {}
    }
}
