use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};

use crossbeam_channel::{tick, Receiver};

use super::registry::{release_terminal_io_handles, BgTask, BgTaskRegistry, WatchdogPassCause};
const WATCHDOG_INTERVAL: Duration = Duration::from_millis(500);

fn watchdog_interval() -> Duration {
    #[cfg(feature = "test-hooks")]
    if let Some(millis) = std::env::var("AFT_TEST_BASH_WATCHDOG_INTERVAL_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
    {
        return Duration::from_millis(millis.max(1));
    }
    WATCHDOG_INTERVAL
}
const CLEANUP_INTERVAL: Duration = Duration::from_secs(60);
pub(super) const FINISHED_RETENTION: Duration = Duration::from_secs(24 * 60 * 60);
#[cfg(test)]
static CLEANUP_STARTED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
#[cfg(test)]
static CLEANUP_COMPLETED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[cfg(all(test, unix))]
pub(super) fn cleanup_pass_counts_for_test() -> (usize, usize) {
    (
        CLEANUP_STARTED.load(Ordering::SeqCst),
        CLEANUP_COMPLETED.load(Ordering::SeqCst),
    )
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct CleanupWork {
    pub registries: usize,
    pub queue_entries: usize,
    pub image_probes: usize,
    /// Entries for task scratch directories kept after exit, counting both
    /// the deletion-deadline scan and the scan for unmeasured directory sizes.
    pub scratch_entries: usize,
    /// Storage-root requests, whether spawned or covered by an existing sweep.
    pub gc_requests: usize,
    pub tool_output_walks: usize,
    /// Calls to read_dir and remove_dir in the retained tool-result walk.
    pub tool_output_read_dirs: usize,
    pub tool_output_remove_dirs: usize,
}

thread_local! {
    // Only the short-lived periodic cleanup worker installs these counters.
    // Watchdog/replay calls and the separate persisted-GC thread do not count.
    static CLEANUP_WORK: std::cell::Cell<Option<CleanupWork>> = const { std::cell::Cell::new(None) };
}

pub(super) fn record_cleanup_work(update: impl FnOnce(&mut CleanupWork)) {
    CLEANUP_WORK.with(|cell| {
        if let Some(mut work) = cell.get() {
            update(&mut work);
            cell.set(Some(work));
        }
    });
}

#[derive(Default)]
struct CleanupPass {
    started: Option<Instant>,
    previous: Option<CleanupWork>,
    speech: Duration,
    scratch: Duration,
    finished: Duration,
    gc_request: Duration,
}

impl CleanupPass {
    fn start() -> Self {
        Self {
            started: Some(Instant::now()),
            previous: CLEANUP_WORK.with(|cell| cell.replace(Some(CleanupWork::default()))),
            ..Self::default()
        }
    }

    fn summary(&self, elapsed: Duration, work: CleanupWork) -> Option<String> {
        if elapsed <= Duration::from_millis(250) {
            return None;
        }
        let other =
            elapsed.saturating_sub(self.speech + self.scratch + self.finished + self.gc_request);
        let ms = |duration: Duration| duration.as_secs_f64() * 1000.0;
        Some(format!(
            "bash periodic cleanup elapsed_ms={:.3} speech_ms={:.3} scratch_ms={:.3} finished_ms={:.3} gc_request_ms={:.3} other_ms={:.3} registries={} queue_entries={} image_probes={} scratch_entries={} gc_requests={} tool_output_walks={} tool_output_read_dirs={} tool_output_remove_dirs={}",
            ms(elapsed), ms(self.speech), ms(self.scratch), ms(self.finished), ms(self.gc_request), ms(other),
            work.registries, work.queue_entries, work.image_probes, work.scratch_entries, work.gc_requests,
            work.tool_output_walks, work.tool_output_read_dirs, work.tool_output_remove_dirs,
        ))
    }
}

impl Drop for CleanupPass {
    fn drop(&mut self) {
        let Some(started) = self.started else {
            return;
        };
        let work = CLEANUP_WORK
            .with(|cell| cell.replace(self.previous))
            .unwrap_or_default();
        if let Some(summary) = self.summary(started.elapsed(), work) {
            log::info!("{summary}");
        }
    }
}

/// How long periodic passes leave an exited PTY task to its reader's wake.
/// The reader normally reaches end-of-file right after the child exits, but a
/// background grandchild can keep the terminal open, so after this the
/// periodic pass finalizes the task itself. Windows tasks and killed tasks are
/// never left to the wake (see `BgTaskRegistry::pty_exit_awaiting_reader`).
const PTY_READER_WAKE_GRACE: Duration = Duration::from_secs(1);

thread_local! {
    /// The cause of the watchdog pass running on this thread, if any.
    static CURRENT_PASS: std::cell::Cell<Option<WatchdogPassCause>> =
        const { std::cell::Cell::new(None) };
    static MARKER_READS: std::cell::Cell<Option<MarkerReadCounts>> = const { std::cell::Cell::new(None) };
    static MARKER_SUMMARY: std::cell::RefCell<MarkerReadSummary> =
        std::cell::RefCell::new(MarkerReadSummary::default());
}

#[derive(Clone, Copy)]
pub(super) enum MarkerReadReason {
    FirstPoll,
    NonemptyMarker,
    ChangedProbe,
    PoisonedProbe,
    Unprobed,
}

/// Counts attempts to read and validate the marker, including failures before it opens.
/// Terminal candidates are counted separately: they need cleanup, not a read.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct MarkerReadCounts {
    pub first_poll: u64,
    pub nonempty_marker: u64,
    pub changed_probe: u64,
    pub poisoned_probe: u64,
    pub unprobed: u64,
    pub terminal_retained_skipped: u64,
}

impl MarkerReadCounts {
    fn add(&mut self, other: Self) {
        self.first_poll += other.first_poll;
        self.nonempty_marker += other.nonempty_marker;
        self.changed_probe += other.changed_probe;
        self.poisoned_probe += other.poisoned_probe;
        self.unprobed += other.unprobed;
        self.terminal_retained_skipped += other.terminal_retained_skipped;
    }
}

pub(super) fn record_marker_read(reason: MarkerReadReason) {
    update_marker_counts(|counts| match reason {
        MarkerReadReason::FirstPoll => counts.first_poll += 1,
        MarkerReadReason::NonemptyMarker => counts.nonempty_marker += 1,
        MarkerReadReason::ChangedProbe => counts.changed_probe += 1,
        MarkerReadReason::PoisonedProbe => counts.poisoned_probe += 1,
        MarkerReadReason::Unprobed => counts.unprobed += 1,
    });
}

pub(super) fn record_terminal_marker_skip() {
    update_marker_counts(|counts| counts.terminal_retained_skipped += 1);
}

fn update_marker_counts(update: impl FnOnce(&mut MarkerReadCounts)) {
    MARKER_READS.with(|cell| {
        if let Some(mut counts) = cell.get() {
            update(&mut counts);
            cell.set(Some(counts));
        }
    });
}

#[derive(Default)]
struct MarkerReadSummary {
    since: Option<Instant>,
    passes: u64,
    counts: MarkerReadCounts,
}

impl MarkerReadSummary {
    fn add_pass(
        &mut self,
        counts: MarkerReadCounts,
        now: Instant,
    ) -> Option<(u64, MarkerReadCounts)> {
        self.passes += 1;
        self.counts.add(counts);
        let since = self.since.get_or_insert(now);
        if now.duration_since(*since) < CLEANUP_INTERVAL {
            return None;
        }
        let summary = (self.passes, self.counts);
        self.since = Some(now);
        self.passes = 0;
        self.counts = MarkerReadCounts::default();
        Some(summary)
    }
}

struct MarkerReadPass {
    previous_cause: Option<WatchdogPassCause>,
    previous_counts: Option<MarkerReadCounts>,
}

impl MarkerReadPass {
    fn begin(cause: WatchdogPassCause) -> Self {
        Self {
            previous_cause: CURRENT_PASS.with(|cell| cell.replace(Some(cause))),
            previous_counts: MARKER_READS
                .with(|cell| cell.replace(Some(MarkerReadCounts::default()))),
        }
    }
}

impl Drop for MarkerReadPass {
    fn drop(&mut self) {
        let counts = MARKER_READS
            .with(|cell| cell.replace(self.previous_counts))
            .unwrap_or_default();
        let cause = CURRENT_PASS.with(|cell| cell.replace(self.previous_cause));
        log::debug!("bash watchdog marker reads cause={cause:?} full_marker_reads={counts:?}");
        // All projects share the scheduler thread, so this is one process-wide
        // summary per minute, not one log line per project per minute.
        MARKER_SUMMARY.with(|summary| {
            if let Some((passes, counts)) = summary.borrow_mut().add_pass(counts, Instant::now()) {
                log::info!(
                    "bash watchdog marker reads passes={passes} full_marker_reads={counts:?}"
                );
            }
        });
    }
}

/// The watchdog pass running on the calling thread, so a terminal transition
/// published inside a pass can record that pass before its completion is
/// visible. `None` off the watchdog thread.
pub(crate) fn current_pass() -> Option<WatchdogPassCause> {
    CURRENT_PASS.with(std::cell::Cell::get)
}

/// Registries subscribe to one process timer and wake multiplexer. Weak entries
/// cannot keep an unloaded project (and all its finished history) alive forever.
pub(crate) fn start(registry: BgTaskRegistry) {
    if scheduler()
        .send(std::sync::Arc::downgrade(&registry.inner))
        .is_err()
    {
        tracing::warn!("bash watchdog scheduler stopped");
    }
}

fn start_cleanup_with(
    cleaning: &std::sync::Arc<std::sync::atomic::AtomicBool>,
    work: impl FnOnce() + Send + 'static,
    spawn: impl FnOnce(Box<dyn FnOnce() + Send>) -> std::io::Result<()>,
) {
    struct Reset(std::sync::Arc<std::sync::atomic::AtomicBool>);
    impl Drop for Reset {
        fn drop(&mut self) {
            self.0.store(false, Ordering::SeqCst);
        }
    }
    let reset = Reset(cleaning.clone());
    if let Err(error) = spawn(Box::new(move || {
        let _reset = reset;
        work();
    })) {
        crate::slog_warn!("failed to start bash cleanup: {error}");
    }
}

struct Subscription {
    registry: std::sync::Weak<super::registry::RegistryInner>,
    wake_rx: Receiver<()>,
    awaiting_reader: HashMap<String, Instant>,
}

enum LimitKill {
    Timeout,
    Memory(String),
    Output,
}

type TimeoutKill = (BgTaskRegistry, std::sync::Arc<BgTask>, LimitKill);

fn timeout_kills() -> Option<crossbeam_channel::Sender<TimeoutKill>> {
    static KILLS: std::sync::OnceLock<
        std::sync::Mutex<Option<crossbeam_channel::Sender<TimeoutKill>>>,
    > = std::sync::OnceLock::new();
    let mut queue = KILLS
        .get_or_init(|| std::sync::Mutex::new(None))
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    if let Some(queue) = queue.as_ref() {
        return Some(queue.clone());
    }
    let started = {
        let (tx, rx) = crossbeam_channel::bounded::<TimeoutKill>(64);
        let mut workers = 0;
        for index in 0..4 {
            let rx = rx.clone();
            match thread::Builder::new()
                .name(format!("aft-bash-timeout-{index}"))
                .spawn(move || {
                    for (registry, task, limit) in rx {
                        struct Reset(std::sync::Arc<BgTask>);
                        impl Drop for Reset {
                            fn drop(&mut self) {
                                self.0.timeout_kill_queued.store(false, Ordering::SeqCst);
                            }
                        }
                        let _reset = Reset(task.clone());
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            if !task.is_terminal() {
                                match limit {
                                    LimitKill::Memory(reason) => {
                                        registry.kill_for_memory(&task, reason)
                                    }
                                    LimitKill::Output => registry.kill_for_output(&task),
                                    LimitKill::Timeout => {
                                        let _ = registry
                                            .kill_for_timeout(&task.task_id, &task.session_id);
                                    }
                                }
                            }
                        }));
                    }
                }) {
                Ok(_) => workers += 1,
                Err(error) => {
                    tracing::warn!(code = ?error.kind(), error = %error, "failed to start the bash timeout worker")
                }
            }
        }
        (workers > 0).then_some(tx)
    };
    *queue = started.clone();
    started
}

pub(super) fn check_and_schedule_timeout_kill(
    registry: &BgTaskRegistry,
    task: &std::sync::Arc<BgTask>,
    elapsed: impl FnOnce(&BgTask, &super::persistence::PersistedTask) -> Duration,
) -> bool {
    let Ok(state) = task.lock_state() else {
        return false;
    };
    let due = state.metadata.remote.is_none()
        && state.metadata.program_door_paused_ms.is_none()
        && state.metadata.timeout_ms.is_some_and(|timeout_ms| {
            elapsed(task, &state.metadata) >= Duration::from_millis(timeout_ms)
        });
    if due {
        schedule_timeout_kill(registry, task, &state);
    }
    due
}

/// A timeout must be queued under the same state lock used to check the
/// deadline, so an extension cannot land between the check and the kill.
pub(super) fn schedule_timeout_kill(
    registry: &BgTaskRegistry,
    task: &std::sync::Arc<BgTask>,
    _state: &std::sync::MutexGuard<'_, super::registry::BgTaskState>,
) -> bool {
    schedule_limit_kill(registry, task, LimitKill::Timeout)
}

/// A one-shot full-queue result for one task, without occupying the real
/// process-wide workers or affecting kills for other tasks running in tests.
#[cfg(all(test, unix))]
pub(super) struct FullTimeoutKillQueueForTest {
    task_id: String,
    used: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

#[cfg(all(test, unix))]
impl FullTimeoutKillQueueForTest {
    pub(super) fn was_used(&self) -> bool {
        self.used.load(Ordering::SeqCst)
    }
}

#[cfg(all(test, unix))]
impl Drop for FullTimeoutKillQueueForTest {
    fn drop(&mut self) {
        FULL_TIMEOUT_KILL_QUEUES_FOR_TEST
            .lock()
            .unwrap()
            .remove(&self.task_id);
    }
}

#[cfg(test)]
static FULL_TIMEOUT_KILL_QUEUES_FOR_TEST: std::sync::LazyLock<
    std::sync::Mutex<HashMap<String, std::sync::Arc<std::sync::atomic::AtomicBool>>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

#[cfg(all(test, unix))]
pub(super) fn fill_timeout_kill_queue_once_for_test(task_id: &str) -> FullTimeoutKillQueueForTest {
    let used = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    FULL_TIMEOUT_KILL_QUEUES_FOR_TEST
        .lock()
        .unwrap()
        .insert(task_id.into(), std::sync::Arc::clone(&used));
    FullTimeoutKillQueueForTest {
        task_id: task_id.into(),
        used,
    }
}

#[cfg(test)]
fn timeout_kill_queue_full_for_test(task_id: &str) -> bool {
    let used = FULL_TIMEOUT_KILL_QUEUES_FOR_TEST
        .lock()
        .unwrap()
        .remove(task_id);
    if let Some(used) = used {
        used.store(true, Ordering::SeqCst);
        true
    } else {
        false
    }
}

#[cfg(not(test))]
fn timeout_kill_queue_full_for_test(_task_id: &str) -> bool {
    false
}

pub(super) fn schedule_memory_kill(
    registry: &BgTaskRegistry,
    task: &std::sync::Arc<BgTask>,
    reason: String,
) {
    schedule_limit_kill(registry, task, LimitKill::Memory(reason));
}

fn schedule_limit_kill(
    registry: &BgTaskRegistry,
    task: &std::sync::Arc<BgTask>,
    limit: LimitKill,
) -> bool {
    if task.timeout_kill_queued.swap(true, Ordering::SeqCst) {
        return true;
    }
    let queued = !timeout_kill_queue_full_for_test(&task.task_id)
        && timeout_kills().is_some_and(|queue| {
            queue
                .try_send((registry.clone(), task.clone(), limit))
                .is_ok()
        });
    if !queued {
        task.timeout_kill_queued.store(false, Ordering::SeqCst);
    }
    queued
}

fn scheduler() -> &'static crossbeam_channel::Sender<std::sync::Weak<super::registry::RegistryInner>>
{
    static SCHEDULER: std::sync::OnceLock<
        crossbeam_channel::Sender<std::sync::Weak<super::registry::RegistryInner>>,
    > = std::sync::OnceLock::new();
    SCHEDULER.get_or_init(|| {
        let (tx, rx) =
            crossbeam_channel::unbounded::<std::sync::Weak<super::registry::RegistryInner>>();
        thread::Builder::new()
            .name("aft-bash-watchdog".into())
            .spawn(move || {
                let ticker = tick(watchdog_interval());
                let cleanup_ticker = tick(CLEANUP_INTERVAL);
                let mut subscriptions: Vec<Subscription> = Vec::new();
                let cleaning = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                loop {
                    subscriptions.retain(|entry| {
                        entry
                            .registry
                            .upgrade()
                            .is_some_and(|inner| !inner.shutdown.load(Ordering::SeqCst))
                    });
                    let (selected, registration) = {
                        let mut select = crossbeam_channel::Select::new();
                        select.recv(&rx);
                        select.recv(&ticker);
                        select.recv(&cleanup_ticker);
                        for entry in &subscriptions {
                            select.recv(&entry.wake_rx);
                        }
                        let operation = select.select();
                        let index = operation.index();
                        let mut registration = None;
                        match index {
                            0 => {
                                registration = operation.recv(&rx).ok();
                            }
                            1 => {
                                let _ = operation.recv(&ticker);
                            }
                            2 => {
                                let _ = operation.recv(&cleanup_ticker);
                            }
                            _ => {
                                let _ = operation.recv(&subscriptions[index - 3].wake_rx);
                            }
                        }
                        (index, registration)
                    };
                    if let Some(registry) = registration {
                        if let Some(inner) = registry.upgrade() {
                            subscriptions.push(Subscription {
                                registry,
                                wake_rx: inner.wake_rx.clone(),
                                awaiting_reader: HashMap::new(),
                            });
                        }
                    }
                    if selected == 0 {
                        continue;
                    }
                    if selected == 2 {
                        // Filesystem deletion and persisted GC must not delay every
                        // project's exit observation. At most one cleanup runs.
                        if !cleaning.swap(true, Ordering::SeqCst) {
                            let registries: Vec<_> = subscriptions
                                .iter()
                                .map(|entry| entry.registry.clone())
                                .collect();
                            start_cleanup_with(
                                &cleaning,
                                move || {
                                    #[cfg(test)]
                                    CLEANUP_STARTED.fetch_add(1, Ordering::SeqCst);
                                    run_cleanup(registries.into_iter().filter_map(|registry| {
                                        registry.upgrade().map(|inner| BgTaskRegistry { inner })
                                    }));
                                    #[cfg(test)]
                                    CLEANUP_COMPLETED.fetch_add(1, Ordering::SeqCst);
                                },
                                |work| {
                                    thread::Builder::new()
                                        .name("aft-bash-cleanup".into())
                                        .spawn(work)
                                        .map(|_| ())
                                },
                            );
                        }
                        continue;
                    }
                    for (index, entry) in subscriptions.iter_mut().enumerate() {
                        if selected >= 3 && index != selected - 3 {
                            continue;
                        }
                        let Some(inner) = entry.registry.upgrade() else {
                            continue;
                        };
                        let registry = BgTaskRegistry { inner };
                        if registry.inner.shutdown.load(Ordering::SeqCst) {
                            continue;
                        }
                        let cause = prefer_pending_wake(
                            if selected == 1 {
                                WatchdogPassCause::Tick
                            } else {
                                WatchdogPassCause::Wake
                            },
                            &entry.wake_rx,
                        );
                        // A broken project must not disable exits for every other root.
                        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            run_pass(&registry, cause, &mut entry.awaiting_reader)
                        }))
                        .is_err()
                        {
                            tracing::error!("background watchdog pass panicked");
                        }
                        CURRENT_PASS.with(|pass| pass.set(None));
                    }
                }
            })
            .expect("failed to start bash watchdog");
        tx
    })
}

pub(super) fn run_cleanup(registries: impl IntoIterator<Item = BgTaskRegistry>) -> CleanupWork {
    let mut pass = CleanupPass::start();
    let step = Instant::now();
    crate::gh_shim_speech::start_view::sweep_queued();
    pass.speech += step.elapsed();
    let registries: Vec<_> = registries.into_iter().collect();
    for registry in &registries {
        record_cleanup_work(|work| work.registries += 1);
        let step = Instant::now();
        registry.sweep_retained_scratch();
        pass.scratch += step.elapsed();
        let step = Instant::now();
        registry.cleanup_finished(FINISHED_RETENTION);
        pass.finished += step.elapsed();
        registry.prune_completion_overflow();
    }
    let step = Instant::now();
    BgTaskRegistry::request_recurring_persisted_gc(&registries);
    pass.gc_request += step.elapsed();
    CLEANUP_WORK.with(|cell| cell.get().unwrap())
}

pub(super) fn run_pass(
    registry: &BgTaskRegistry,
    pass_cause: WatchdogPassCause,
    awaiting_reader: &mut HashMap<String, Instant>,
) {
    let _marker_reads = MarkerReadPass::begin(pass_cause);
    registry.retry_watchdog_display_worker();
    registry.flush_deferred_watch_acks();
    registry.flush_released_watch_notices();
    // With no task to poll and no watch to check there is nothing to do, and
    // the published sizes say so without taking the database, watch or task
    // index locks.
    if registry.inner.watchdog_tasks.count() == 0 && registry.inner.watch_registry.count() == 0 {
        awaiting_reader.clear();
        return;
    }
    registry.evaluate_erased_watch_targets();
    let tasks = registry.running_tasks();
    awaiting_reader.retain(|task_id, _| tasks.iter().any(|task| &task.task_id == task_id));
    registry.retain_folder_waits(&tasks);
    let shells_watched = registry.shells_watched();
    for task in tasks {
        // Stamp output before any branch below can skip this task, so the
        // shell feed hears about new output from every task in the index.
        // Without an app watching the feed, nobody reads the stamps.
        if shells_watched {
            registry.note_shell_output(&task);
        }
        if let Some(reason) = registry.memory_limit_exceeded(&task) {
            schedule_memory_kill(registry, &task, reason);
            continue;
        }
        if registry.output_limit_exceeded(&task) {
            schedule_limit_kill(registry, &task, LimitKill::Output);
            continue;
        }
        if leave_to_reader_wake(registry, &task, pass_cause, awaiting_reader) {
            continue;
        }
        #[cfg(unix)]
        if defer_for_db_hint(registry, &task) {
            continue;
        }
        let _ = registry.poll_task(&task);
        registry.scan_task_watch_output(&task);
        if task.kill_in_flight() {
            continue;
        }
        if !task.is_running() {
            // A large drain continues on later passes; the task is watched
            // until its watches have seen all of its output.
            if registry.scan_task_watch_output(&task) {
                retire_terminal_task(registry, &task, pass_cause, awaiting_reader);
            }
            continue;
        }
        if !timeout_check_stalled_for_test(registry)
            && check_and_schedule_timeout_kill(registry, &task, BgTask::time_used)
        {
            continue;
        }
        registry.maybe_emit_long_running_reminder(&task);
        registry.check_guarded_folders(&task);
        if leave_to_reader_wake(registry, &task, pass_cause, awaiting_reader) {
            continue;
        }
        registry.reap_child(&task);
        if !task.kill_in_flight() && !task.is_running() && registry.scan_task_watch_output(&task) {
            retire_terminal_task(registry, &task, pass_cause, awaiting_reader);
        }
    }
}

/// Whether this pass should leave `task` for a later one because its optional
/// SQLite schema probe is running on a helper thread. Publishing the exit
/// renders the hint, and the probe may take up to its own time limit (1.5 s),
/// so it must not run on the watchdog thread that every task and root shares.
/// The helper wakes the watchdog when the probe returns, and the next pass
/// publishes the task with the hint already computed. If the helper cannot be
/// started, the task publishes now, as before.
#[cfg(unix)]
fn defer_for_db_hint(registry: &BgTaskRegistry, task: &std::sync::Arc<BgTask>) -> bool {
    let Some(job) = registry.inner.db_hint_jobs.lock().ok().and_then(|jobs| {
        jobs.get(&task.task_id)
            .map(|(_, job)| std::sync::Arc::clone(job))
    }) else {
        return false;
    };
    if !job.may_probe(None) {
        return false;
    }
    // Only a command that has exited has the output the probe depends on.
    let Ok(Some(marker)) = super::persistence::read_exit_marker(&task.paths) else {
        return false;
    };
    let exit_code = match marker {
        super::persistence::ExitMarker::Code(code) => Some(i64::from(code)),
        _ => None,
    };
    if !job.may_probe(exit_code) {
        return false;
    }
    if !job.claim_background_finish() {
        return true;
    }
    let Some(buffer) = task.lock_state().ok().map(|state| state.buffer.clone()) else {
        job.release_background_finish();
        return false;
    };
    let wake = registry.inner.wake_tx.clone();
    let worker_job = std::sync::Arc::clone(&job);
    let started = thread::Builder::new()
        .name("aft-db-hint-probe".into())
        .spawn(move || {
            let finished = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                worker_job.finish_with_output(
                    || {
                        buffer
                            .read_combined_head_tail(
                                super::output::COMPRESS_INPUT_CAP_BYTES,
                                super::output::COMPRESS_INPUT_HEAD_BYTES,
                                super::output::COMPRESS_INPUT_TAIL_BYTES,
                            )
                            .text
                    },
                    exit_code,
                );
            }));
            if finished.is_err() {
                worker_job.abandon();
            }
            let _ = wake.try_send(());
        });
    if started.is_err() {
        job.release_background_finish();
        return false;
    }
    true
}

/// Record which pass observed `task` terminal (if publishing it did not
/// already) and stop watching it.
fn retire_terminal_task(
    registry: &BgTaskRegistry,
    task: &BgTask,
    pass_cause: WatchdogPassCause,
    awaiting_reader: &mut HashMap<String, Instant>,
) {
    // A kill can hand back a wrapper that had not exited yet; the task stays
    // watched until it is reaped, so it never lingers as a zombie.
    if !registry.reap_terminal_child(task) {
        return;
    }
    // Completion could not close the task's handles while its wrapper was live.
    release_terminal_io_handles(task);
    let Ok(scratch_settled) = registry.retry_terminal_persist(task) else {
        return;
    };
    #[cfg(target_os = "linux")]
    if !registry.release_memory_holder(task) {
        return;
    }
    if !scratch_settled {
        return;
    }
    registry.record_completion_pass_cause(&task.task_id, pass_cause);
    awaiting_reader.remove(&task.task_id);
    registry.retire_watchdog_task(&task.task_id);
}

/// Registries whose watchdog passes skip the hard-kill check, standing in for
/// a pass too slow to reach it before the command ends. Tests use it to show
/// that a kill does not depend on the pass. Keyed by registry address.
#[cfg(test)]
static TIMEOUT_CHECK_STALLED: std::sync::Mutex<Vec<usize>> = std::sync::Mutex::new(Vec::new());

#[cfg(test)]
fn registry_address(registry: &BgTaskRegistry) -> usize {
    std::sync::Arc::as_ptr(&registry.inner) as usize
}

#[cfg(test)]
fn timeout_check_stalled_for_test(registry: &BgTaskRegistry) -> bool {
    TIMEOUT_CHECK_STALLED
        .lock()
        .unwrap()
        .contains(&registry_address(registry))
}

#[cfg(not(test))]
fn timeout_check_stalled_for_test(_registry: &BgTaskRegistry) -> bool {
    false
}

/// Makes the watchdog's passes over `registry` skip the hard-kill check until
/// the returned guard is dropped.
#[cfg(all(test, unix))]
pub(super) fn stall_timeout_checks_for_test(registry: &BgTaskRegistry) -> impl Drop {
    struct Unstall(usize);
    impl Drop for Unstall {
        fn drop(&mut self) {
            TIMEOUT_CHECK_STALLED
                .lock()
                .unwrap()
                .retain(|address| *address != self.0);
        }
    }
    let address = registry_address(registry);
    TIMEOUT_CHECK_STALLED.lock().unwrap().push(address);
    Unstall(address)
}

/// Whether a periodic pass should skip `task` this time: its PTY child has
/// exited but the reader is still draining output, and the reader's wake
/// (which follows within moments) should complete it with all output read.
/// Wake passes never skip, and after [`PTY_READER_WAKE_GRACE`] periodic
/// passes stop skipping, so a reader that never finishes cannot hold the
/// task open.
fn leave_to_reader_wake(
    registry: &BgTaskRegistry,
    task: &BgTask,
    pass_cause: WatchdogPassCause,
    awaiting_reader: &mut HashMap<String, Instant>,
) -> bool {
    if pass_cause != WatchdogPassCause::Tick || !registry.pty_exit_awaiting_reader(task) {
        return false;
    }
    let first_left = *awaiting_reader
        .entry(task.task_id.clone())
        .or_insert_with(Instant::now);
    first_left.elapsed() < PTY_READER_WAKE_GRACE
}

/// A pass the ticker selected also serves a wake that is already pending.
/// Crossbeam's `select!` picks at random among ready channels, so when the
/// watchdog thread runs late (a loaded machine) and both the ticker and a
/// wake are pending, about half of those passes would otherwise be recorded
/// as periodic, and the wake would only be consumed by a second, empty pass.
fn prefer_pending_wake(selected: WatchdogPassCause, wake_rx: &Receiver<()>) -> WatchdogPassCause {
    if selected == WatchdogPassCause::Tick && wake_rx.try_recv().is_ok() {
        WatchdogPassCause::Wake
    } else {
        selected
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A periodic pass over a registry with no watchdog tasks and no watches
    /// has nothing to do, so it must not take the database, watch or task
    /// index locks. The test holds all three; a pass that tried to take one
    /// would never finish.
    #[test]
    fn idle_registry_tick_takes_no_watchdog_locks() {
        let registry = BgTaskRegistry::default();
        let _pool = registry.inner.db_pool.write().unwrap();
        let _watches = registry.inner.watch_registry.lock().unwrap();
        let _tasks = registry.inner.watchdog_tasks.lock().unwrap();
        let (done_tx, done_rx) = crossbeam_channel::bounded(1);
        let worker = registry.clone();
        thread::spawn(move || {
            run_pass(&worker, WatchdogPassCause::Tick, &mut HashMap::new());
            let _ = done_tx.send(());
        });
        assert!(
            done_rx.recv_timeout(Duration::from_secs(30)).is_ok(),
            "an idle pass waited on a watchdog lock"
        );
    }

    #[test]
    fn cleanup_pass_reports_only_slow_passes_with_phase_durations_and_work() {
        let pass = CleanupPass {
            speech: Duration::from_millis(10),
            scratch: Duration::from_millis(20),
            finished: Duration::from_millis(30),
            gc_request: Duration::from_millis(40),
            ..CleanupPass::default()
        };
        let work = CleanupWork {
            registries: 2,
            queue_entries: 128,
            image_probes: 3,
            scratch_entries: 4,
            gc_requests: 5,
            tool_output_walks: 6,
            tool_output_read_dirs: 7,
            tool_output_remove_dirs: 8,
        };
        assert!(pass.summary(Duration::from_millis(250), work).is_none());
        let report = pass.summary(Duration::from_millis(300), work).unwrap();
        for field in [
            "elapsed_ms=300.000",
            "speech_ms=10.000",
            "scratch_ms=20.000",
            "finished_ms=30.000",
            "gc_request_ms=40.000",
            "other_ms=200.000",
            "registries=2",
            "queue_entries=128",
            "image_probes=3",
            "scratch_entries=4",
            "gc_requests=5",
            "tool_output_walks=6",
            "tool_output_read_dirs=7",
            "tool_output_remove_dirs=8",
        ] {
            assert!(report.contains(field), "missing {field}: {report}");
        }
    }

    #[test]
    fn cleanup_pass_counts_only_work_on_its_own_thread_and_restores_scope() {
        assert!(CLEANUP_WORK.with(|cell| cell.get().is_none()));
        record_cleanup_work(|work| work.image_probes += 100);
        {
            let _pass = CleanupPass::start();
            record_cleanup_work(|work| work.queue_entries += 7);
            std::thread::spawn(|| record_cleanup_work(|work| work.image_probes += 100))
                .join()
                .unwrap();
            {
                let _nested = CleanupPass::start();
                record_cleanup_work(|work| work.image_probes += 2);
                assert_eq!(
                    CLEANUP_WORK.with(|cell| cell.get().unwrap().image_probes),
                    2
                );
            }
            let work = CLEANUP_WORK.with(|cell| cell.get().unwrap());
            assert_eq!(work.queue_entries, 7);
            assert_eq!(work.image_probes, 0);
        }
        assert!(CLEANUP_WORK.with(|cell| cell.get().is_none()));
    }

    #[test]
    fn a_tick_pass_with_a_pending_wake_counts_as_a_wake_pass() {
        let (wake_tx, wake_rx) = crossbeam_channel::bounded(1);
        wake_tx.send(()).unwrap();
        assert_eq!(
            prefer_pending_wake(WatchdogPassCause::Tick, &wake_rx),
            WatchdogPassCause::Wake
        );
        assert!(wake_rx.is_empty(), "the pass consumes the pending wake");
        assert_eq!(
            prefer_pending_wake(WatchdogPassCause::Tick, &wake_rx),
            WatchdogPassCause::Tick,
            "without a pending wake a tick pass stays a tick pass"
        );
    }

    #[test]
    fn marker_read_counters_attribute_real_probe_branches() {
        use super::super::persistence::{self, ExitMarker, ExitMarkerProbe, PersistedTask};
        let storage = tempfile::tempdir().unwrap();
        let task = persistence::allocate_task_layout(storage.path(), "session").unwrap();
        let metadata = PersistedTask::starting(
            task.paths.task_id.clone(),
            "session".into(),
            "probe".into(),
            storage.path().into(),
            None,
            None,
            true,
            false,
        );
        persistence::write_task_at(&task, &metadata).unwrap();
        std::fs::write(&task.paths.exit, b"").unwrap();
        let mut probe = ExitMarkerProbe::default();
        let pass = MarkerReadPass::begin(WatchdogPassCause::Tick);
        let mut poll = || persistence::poll_exit_marker(&task.paths, &mut probe).unwrap();
        assert_eq!(poll(), None);
        assert_eq!(poll(), None);
        let replacement = task.paths.io_dir.join("replacement");
        std::fs::write(&replacement, b"").unwrap();
        std::fs::rename(replacement, &task.paths.exit).unwrap();
        assert_eq!(poll(), None);
        std::fs::write(&task.paths.exit, b"kil").unwrap();
        assert_eq!(poll(), None);
        assert_eq!(poll(), None);
        std::fs::write(&task.paths.exit, b"killed\n").unwrap();
        assert_eq!(poll(), Some(ExitMarker::Killed));
        std::fs::remove_file(&task.paths.exit).unwrap();
        std::fs::create_dir(&task.paths.exit).unwrap();
        assert!(persistence::read_exit_marker(&task.paths).is_err());
        let counts = MARKER_READS.with(|cell| cell.get().unwrap());
        assert_eq!(counts.first_poll, 1);
        assert_eq!(counts.nonempty_marker, 3);
        // Unix distinguishes a new empty inode. Windows may preserve the old
        // creation time on replacement, so the probe can legitimately skip it.
        #[cfg(unix)]
        assert_eq!(counts.changed_probe, 1);
        assert_eq!(counts.poisoned_probe, 0);
        assert_eq!(
            counts.unprobed, 1,
            "failed direct reads must be attributed too"
        );
        assert_eq!(counts.terminal_retained_skipped, 0);
        drop(pass);
        assert_eq!(current_pass(), None);
        assert_eq!(MARKER_READS.with(std::cell::Cell::get), None);
    }

    #[test]
    fn marker_read_summary_is_shared_across_passes_and_limited_to_one_per_minute() {
        let now = Instant::now();
        let counts = MarkerReadCounts {
            first_poll: 2,
            nonempty_marker: 3,
            ..Default::default()
        };
        let mut summary = MarkerReadSummary::default();
        assert_eq!(summary.add_pass(counts, now), None);
        assert_eq!(
            summary.add_pass(counts, now + Duration::from_secs(59)),
            None
        );
        let (passes, total) = summary
            .add_pass(counts, now + Duration::from_secs(60))
            .unwrap();
        assert_eq!(passes, 3);
        assert_eq!(total.first_poll, 6);
        assert_eq!(total.nonempty_marker, 9);
        assert_eq!(
            summary.add_pass(counts, now + Duration::from_secs(119)),
            None
        );
        assert_eq!(
            summary
                .add_pass(counts, now + Duration::from_secs(120))
                .unwrap()
                .0,
            2
        );
    }
}
#[test]
fn lifecycle_cleanup_spawn_failure_does_not_panic_or_disable_retry() {
    let cleaning = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let result = std::panic::catch_unwind(|| {
        start_cleanup_with(
            &cleaning,
            || panic!("worker must not execute"),
            |_| Err(std::io::Error::other("injected thread admission failure")),
        )
    });
    assert!(result.is_ok(), "cleanup admission killed the scheduler");
    assert!(!cleaning.load(Ordering::SeqCst));
}
