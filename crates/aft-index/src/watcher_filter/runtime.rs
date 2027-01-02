use super::*;
use crate::watcher_backend::workers::{self, Turn};
use std::sync::OnceLock;
use std::thread::JoinHandle;

#[cfg(test)]
pub(super) mod tests;

pub struct WatcherThreadHandle {
    shutdown: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
    shared: Option<Arc<SharedFilterWorker>>,
    repair: crate::watcher_backend::watch_repair::WatchRepairSlot,
    attachment_reconcile: Option<Arc<AtomicBool>>,
    /// Set by the thread once its backend reports the root's events.
    attached: Option<Arc<AtomicBool>>,
    started_at: Instant,
    /// Set with `attached`, when the index still has to be compared with the
    /// files for what changed before.
    attached_at: Option<Arc<OnceLock<Instant>>>,
}

/// Result of a bounded watcher-thread join.
pub enum WatcherJoinOutcome {
    Joined,
    TimedOut(WatcherThreadHandle),
}

#[doc(hidden)]
#[derive(Default)]
pub struct SharedFilterWorker(OnceLock<crate::watcher_backend::workers::Signal>);

impl WatcherThreadHandle {
    pub fn new(shutdown: Arc<AtomicBool>, join: JoinHandle<()>) -> Self {
        Self {
            shutdown,
            join: Some(join),
            shared: None,
            repair: Default::default(),
            attachment_reconcile: None,
            attached: None,
            started_at: Instant::now(),
            attached_at: None,
        }
    }

    #[doc(hidden)]
    pub fn set_shared_worker(&mut self, shared: Arc<SharedFilterWorker>) {
        self.shared = Some(shared);
    }

    #[doc(hidden)]
    pub fn set_attached_flag(&mut self, attached: Arc<AtomicBool>) {
        self.attached = Some(attached);
    }

    /// The flag this thread sets once its backend reports the root's events,
    /// when it has. No other watcher has the same one, so holding on to it
    /// tells this watcher from any that replaces it.
    #[doc(hidden)]
    pub fn attached_flag(&self) -> Option<&Arc<AtomicBool>> {
        self.attached
            .as_ref()
            .filter(|attached| attached.load(Ordering::Acquire))
    }

    #[doc(hidden)]
    pub fn attachment_timed_out(&self, now: Instant) -> bool {
        self.attached.is_some()
            && self.attached_flag().is_none()
            && now.duration_since(self.started_at) >= WATCHER_STARTUP_GRACE
    }

    #[doc(hidden)]
    pub fn reconcile_on_attachment(&mut self, attached: Arc<AtomicBool>) {
        self.attachment_reconcile = Some(attached);
    }

    #[doc(hidden)]
    pub fn take_attachment_reconcile(&mut self) -> bool {
        if !self
            .attachment_reconcile
            .as_ref()
            .is_some_and(|attached| attached.load(Ordering::Acquire))
        {
            return false;
        }
        self.attachment_reconcile = None;
        true
    }

    /// Has [`Self::take_attachment_to_compare`] give the time the thread
    /// writes to `attached_at` once its backend reports the root's events.
    #[doc(hidden)]
    pub fn compare_after_attachment(&mut self, attached_at: Arc<OnceLock<Instant>>) {
        self.attached_at = Some(attached_at);
    }

    #[doc(hidden)]
    pub fn attachment_to_compare(&self) -> Option<Instant> {
        self.attached_at.as_ref()?.get().copied()
    }

    #[doc(hidden)]
    pub fn take_attachment_to_compare(&mut self) -> Option<Instant> {
        let attached_at = self.attachment_to_compare()?;
        self.attached_at = None;
        Some(attached_at)
    }

    #[doc(hidden)]
    pub fn set_watch_repair_slot(
        &mut self,
        repair: crate::watcher_backend::watch_repair::WatchRepairSlot,
    ) {
        self.repair = repair;
    }

    #[doc(hidden)]
    pub fn watch_repair_slot(&self) -> crate::watcher_backend::watch_repair::WatchRepairSlot {
        self.repair.clone()
    }

    #[doc(hidden)]
    pub fn shutdown_flag(&self) -> Arc<AtomicBool> {
        self.shutdown.clone()
    }

    pub fn request_shutdown(&self) {
        self.shutdown.store(true, Ordering::SeqCst);
        wake_for_shutdown(&self.shutdown, self.shared.is_some());
    }

    pub fn is_finished(&self) -> bool {
        if self.join.as_ref().is_some_and(|join| !join.is_finished()) {
            return false;
        }
        if let Some(worker) = self.shared.as_ref().and_then(|shared| shared.0.get()) {
            return worker.is_finished();
        }
        true
    }

    /// Bytes reserved for raw event slots, not the events' heap or kernel watches.
    /// `None` if checking the byte count would have to wait for the runtime.
    pub fn try_raw_inbox_slot_bytes(&self) -> Option<u64> {
        let waker = shutdown_wakers()
            .try_lock()
            .ok()?
            .get(&(Arc::as_ptr(&self.shutdown) as usize))
            .cloned();
        waker.map_or(Some(0), |waker| waker.try_slot_bytes())
    }

    pub fn shutdown_and_join(mut self) {
        self.request_shutdown();
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
        if let Some(worker) = self.shared.as_ref().and_then(|shared| shared.0.get()) {
            worker.wait();
        }
    }

    /// Request shutdown and wait only up to `timeout` for the watcher thread.
    /// The caller owns the still-live watcher on timeout and can monitor it
    /// without blocking an executor or transport loop.
    pub fn shutdown_and_join_timeout(self, timeout: Duration) -> WatcherJoinOutcome {
        self.request_shutdown();
        let deadline = Instant::now() + timeout;
        while self.join.as_ref().is_some_and(|join| !join.is_finished())
            && Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(10));
        }
        if self.join.as_ref().is_none_or(|join| join.is_finished()) {
            if let Some(worker) = self.shared.as_ref().and_then(|shared| shared.0.get()) {
                if !worker.wait_until(deadline) {
                    return WatcherJoinOutcome::TimedOut(self);
                }
            }
        }
        if self.is_finished() {
            self.shutdown_and_join();
            WatcherJoinOutcome::Joined
        } else {
            WatcherJoinOutcome::TimedOut(self)
        }
    }
}

impl Drop for WatcherThreadHandle {
    fn drop(&mut self) {
        self.request_shutdown();
    }
}

type ShutdownWakers = std::collections::HashMap<usize, RawInboxWaker>;

/// The inbox waker of each running filter thread, keyed by the address of its
/// shutdown flag, so [`WatcherThreadHandle::request_shutdown`] can wake the
/// thread instead of the thread polling the flag.
fn shutdown_wakers() -> &'static Mutex<ShutdownWakers> {
    static WAKERS: std::sync::OnceLock<Mutex<ShutdownWakers>> = std::sync::OnceLock::new();
    WAKERS.get_or_init(Mutex::default)
}

/// Removes a filter thread's waker when the thread ends. It holds the flag so
/// the flag's address, the key, cannot be reused meanwhile.
pub(super) struct ShutdownWakerRegistration(Arc<AtomicBool>);

impl Drop for ShutdownWakerRegistration {
    fn drop(&mut self) {
        shutdown_wakers()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&(Arc::as_ptr(&self.0) as usize));
    }
}

/// Registered before the filter loop first reads the flag: a shutdown
/// requested before registration is seen by that read, and one requested
/// after it finds the waker.
pub(super) fn register_shutdown_waker(
    shutdown: &Arc<AtomicBool>,
    waker: RawInboxWaker,
) -> ShutdownWakerRegistration {
    shutdown_wakers()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(Arc::as_ptr(shutdown) as usize, waker);
    ShutdownWakerRegistration(Arc::clone(shutdown))
}

pub(super) fn wake_for_shutdown(shutdown: &Arc<AtomicBool>, shared: bool) {
    let waker = shutdown_wakers()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&(Arc::as_ptr(shutdown) as usize))
        .cloned();
    if let Some(waker) = waker {
        if shared {
            waker.request_shared_shutdown();
        } else {
            waker.wake();
        }
    }
}

pub fn run_watcher_thread<W, E, F>(
    config: WatcherFilterConfig,
    extra_watch_paths: Vec<PathBuf>,
    matcher: SharedGitignore,
    matcher_generation: Arc<AtomicU64>,
    dispatch_tx: Sender<WatcherDispatchEvent>,
    shutdown: Arc<AtomicBool>,
    attach: F,
) where
    W: Send + 'static,
    E: std::fmt::Display,
    F: FnOnce(PathBuf, Vec<PathBuf>, RawEventSender) -> Result<W, E>,
{
    run_watcher(
        config,
        extra_watch_paths,
        matcher,
        matcher_generation,
        dispatch_tx,
        shutdown,
        attach,
        None,
    );
}

#[doc(hidden)]
pub fn run_shared_watcher<W, E, F>(
    config: WatcherFilterConfig,
    extra_watch_paths: Vec<PathBuf>,
    matcher: SharedGitignore,
    matcher_generation: Arc<AtomicU64>,
    dispatch_tx: Sender<WatcherDispatchEvent>,
    shutdown: Arc<AtomicBool>,
    attach: F,
    worker: &SharedFilterWorker,
) where
    W: Send + 'static,
    E: std::fmt::Display,
    F: FnOnce(PathBuf, Vec<PathBuf>, RawEventSender) -> Result<W, E>,
{
    run_watcher(
        config,
        extra_watch_paths,
        matcher,
        matcher_generation,
        dispatch_tx,
        shutdown,
        attach,
        Some(worker),
    );
}

fn run_watcher<W, E, F>(
    config: WatcherFilterConfig,
    extra_watch_paths: Vec<PathBuf>,
    matcher: SharedGitignore,
    matcher_generation: Arc<AtomicU64>,
    dispatch_tx: Sender<WatcherDispatchEvent>,
    shutdown: Arc<AtomicBool>,
    attach: F,
    worker: Option<&SharedFilterWorker>,
) where
    W: Send + 'static,
    E: std::fmt::Display,
    F: FnOnce(PathBuf, Vec<PathBuf>, RawEventSender) -> Result<W, E>,
{
    let (raw_tx, raw_rx) = raw_event_channel();
    let _waker = register_shutdown_waker(&shutdown, raw_rx.waker());
    let root_path = config.project_root.clone();
    #[cfg(feature = "test-timing-hooks")]
    if hold_watcher_attach_for_test(&shutdown) {
        return;
    }
    match attach(root_path.clone(), extra_watch_paths, raw_tx) {
        Ok(_watcher) => {
            if shutdown.load(Ordering::SeqCst) {
                return;
            }
            crate::slog_info!("watcher started: {}", root_path.display());
            let mut filter = WatcherFilterThread::new(
                config,
                matcher,
                matcher_generation,
                dispatch_tx,
                shutdown,
            );
            let _root_checks = filter.config.root_checked_by_daemon.then(|| {
                root_checks::register(
                    root_path,
                    Arc::clone(&filter.root_check_requested),
                    raw_rx.waker(),
                )
            });
            if let Some(worker) = worker {
                let resources = (_watcher, _waker, _root_checks);
                let pool = match workers::filter() {
                    Ok(pool) => pool,
                    Err(error) => {
                        filter.queue_final_dispatch(WatcherDispatchEvent::Error(error.to_string()));
                        while matches!(
                            filter.finish_dispatch(&FilterDrive::Thread),
                            FilterTurn::Ready
                        ) {}
                        return;
                    }
                };
                let session = aft_base::log_ctx::current_context();
                let waker = raw_rx.waker();
                let mut drive = FilterDrive::Shared(None);
                let mut stopped = false;
                let mut panicked = false;
                filter.begin(&raw_rx);
                let signal = pool.submit(
                    move || {
                        let _keep_resources_live = &resources;
                        aft_base::log_ctx::with_context(session.clone(), || {
                            if !stopped {
                                let turn = match std::panic::catch_unwind(
                                    std::panic::AssertUnwindSafe(|| {
                                        filter.run_turn(&raw_rx, &mut drive, panicked)
                                    }),
                                ) {
                                    Ok(turn) => turn,
                                    Err(_) => {
                                        panicked = true;
                                        // The panic hook already writes the private details. In exported
                                        // diagnostics, identify the stopped watcher without its path.
                                        let root = raw_rx
                                            .attachment_root()
                                            .unwrap_or(&filter.config.project_root);
                                        let root_id = blake3::hash(root.as_os_str().as_encoded_bytes());
                                        tracing::warn!(root_id = %root_id, "watcher filter panicked");
                                        filter.config.counters.note_reporting_break();
                                        raw_rx.close();
                                        #[cfg(any(test, target_os = "macos", windows))]
                                        raw_rx.waker().request_native_stop();
                                        filter.queue_final_dispatch(WatcherDispatchEvent::Error(
                                            "watcher filter panicked".to_owned(),
                                        ));
                                        Turn::Ready
                                    }
                                };
                                if !matches!(turn, Turn::Done) {
                                    return turn;
                                }
                                stopped = true;
                                raw_rx.close();
                            }
                            finish_native(&raw_rx)
                        })
                    },
                    |signal| waker.connect(signal),
                );
                let _ = worker.0.set(signal);
                return;
            }
            filter.run(raw_rx);
        }
        Err(error) => {
            if !shutdown.load(Ordering::SeqCst) {
                log::debug!(
                    "watcher init failed: {} — callers will work with stale data",
                    error
                );
                let _ = dispatch_tx.send(WatcherDispatchEvent::Error(format!(
                    "watcher init failed: {error}"
                )));
            }
        }
    }
}

impl WatcherFilterThread {
    fn run_turn(
        &mut self,
        raw_rx: &RawEventReceiver,
        drive: &mut FilterDrive,
        panicked: bool,
    ) -> Turn {
        for _ in 0..workers::EVENTS_PER_TURN {
            match self.step(raw_rx, drive) {
                FilterTurn::Ready => {}
                FilterTurn::Idle(at) => {
                    *drive = FilterDrive::Shared(Some(at));
                    return Turn::Park(Some(at));
                }
                FilterTurn::Stopped => {
                    if !panicked {
                        self.finish();
                    }
                    return Turn::Done;
                }
            }
        }
        Turn::Ready
    }
}

fn finish_native(_raw_rx: &RawEventReceiver) -> Turn {
    #[cfg(any(test, target_os = "macos", windows))]
    {
        let waker = _raw_rx.waker();
        waker.request_native_stop();
        if waker.native_is_running() {
            // The native exit wakes this entry after releasing its resources.
            // Keep a deadline only as a guard against a missing wake.
            return Turn::Park(Some(Instant::now() + Duration::from_secs(2)));
        }
    }
    Turn::Done
}
