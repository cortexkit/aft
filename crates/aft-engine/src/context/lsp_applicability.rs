use super::*;

/// How long file changes must pause before the walk that answers them. A branch
/// switch or an install reports its files over seconds, and each walk started
/// in between is thrown away by the next change.
const CHANGES_SETTLE: Duration = Duration::from_secs(1);

/// Changes that never pause are still walked this long after the first.
const CHANGES_SETTLE_AT_MOST: Duration = Duration::from_secs(5);

/// A new root's first walk waits this long for its file watcher at most. The
/// watcher discards every walk made before it could report changes, so an
/// earlier walk is normally wasted. The work after a configure that starts the
/// watcher can be cancelled, and then nothing says that none starts, but the
/// root still needs a walk.
const WATCHER_START_AT_MOST: Duration = Duration::from_secs(5);

/// Progress of the background walks that record which language servers apply
/// to the project (see [`AppContext::set_config`]), so a
/// caller that reports diagnostics state can wait for the current walk instead
/// of reporting "pending" while it runs.
#[derive(Default)]
pub(super) struct ProjectApplicabilityProgress {
    /// Identifies the newest request so the worker can skip superseded walks.
    requested: AtomicU64,
    /// The highest walk epoch that has finished, however it ended.
    settled: AtomicU64,
    gate: parking_lot::Mutex<ApplicabilityWalkGate>,
    /// Signalled when a walk settles or a test hold is released.
    changed: parking_lot::Condvar,
    pub(super) refresh: parking_lot::Mutex<ApplicabilityRefreshState>,
    /// Signalled when the pending request changes or may start earlier.
    refresh_changed: parking_lot::Condvar,
    #[cfg(test)]
    pub(super) refresh_spawns: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    pub(super) scans: parking_lot::Mutex<ApplicabilityScanGate>,
    #[cfg(test)]
    pub(super) scan_changed: parking_lot::Condvar,
}

pub(super) struct ApplicabilityRefreshState {
    running: bool,
    pending: Option<ApplicabilityRefresh>,
    /// Callers waiting for the result, which must not wait for changes to
    /// settle or for the watcher to start.
    waiting: usize,
    /// Until when a first walk waits for the file watcher, while it is unknown
    /// whether one starts.
    watcher_expected_until: Option<Instant>,
    /// The attachment flag of the file watcher installed last.
    watcher_attached: Option<Arc<AtomicBool>>,
    /// The configuration of the newest request, once its walk has started.
    last_walk: Option<Arc<Config>>,
    /// A change made the stored result outdated while nobody had a use for a
    /// new one. The next caller that needs the result starts the walk.
    outdated: bool,
    /// The context is gone, so a walk that has not started has no reader.
    stopped: bool,
    pub(super) waits: ApplicabilityWaits,
}

/// How long a walk that nobody waits for is held back.
#[derive(Clone, Copy)]
pub(super) struct ApplicabilityWaits {
    pub(super) settle: Duration,
    pub(super) settle_at_most: Duration,
    pub(super) watcher_at_most: Duration,
}

impl Default for ApplicabilityRefreshState {
    fn default() -> Self {
        Self {
            running: false,
            pending: None,
            waiting: 0,
            watcher_expected_until: None,
            watcher_attached: None,
            last_walk: None,
            outdated: false,
            stopped: false,
            waits: ApplicabilityWaits {
                settle: CHANGES_SETTLE,
                settle_at_most: CHANGES_SETTLE_AT_MOST,
                watcher_at_most: WATCHER_START_AT_MOST,
            },
        }
    }
}

impl ApplicabilityRefreshState {
    /// When the pending walk may start; `None` for at once.
    fn start_at(&self, pending: &ApplicabilityRefresh) -> Option<Instant> {
        if self.waiting > 0 {
            return None;
        }
        match pending.start {
            WalkStart::Now => None,
            WalkStart::AfterChangesSettle => Some(
                (pending.newest + self.waits.settle)
                    .min(pending.oldest + self.waits.settle_at_most),
            ),
            WalkStart::WithWatcher => self.watcher_expected_until,
        }
    }
}

/// What a walk nobody waits for is held back for. When requests merge, the
/// later variant wins.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum WalkStart {
    Now,
    /// Files changed, and more changes usually follow.
    AfterChangesSettle,
    /// The root's file watcher is about to start or not to.
    WithWatcher,
}

struct ApplicabilityRefresh {
    config: Arc<Config>,
    epoch: u64,
    root_changed: bool,
    start: WalkStart,
    /// When the first and the last request merged into this one arrived.
    oldest: Instant,
    newest: Instant,
}

#[cfg(test)]
#[derive(Default)]
pub(super) struct ApplicabilityScanGate {
    pub(super) held: bool,
    pub(super) started: usize,
}

#[derive(Default)]
struct ApplicabilityWalkGate {
    /// Set by a test hold: walks pause before walking until it is released.
    held: bool,
    /// Callers currently inside `wait_for_project_applicability`.
    waiters: usize,
}

impl ProjectApplicabilityProgress {
    fn settle(&self, epoch: u64) {
        self.settled.fetch_max(epoch, Ordering::SeqCst);
        // Taking the lock after the store means a waiter that read the old
        // value under the lock is already parked on the condvar.
        let _gate = self.gate.lock();
        self.changed.notify_all();
    }

    fn pause_while_held(&self) {
        let mut gate = self.gate.lock();
        while gate.held {
            self.changed.wait(&mut gate);
        }
    }

    fn update_refresh<T>(&self, update: impl FnOnce(&mut ApplicabilityRefreshState) -> T) -> T {
        let result = update(&mut self.refresh.lock());
        self.refresh_changed.notify_all();
        result
    }

    /// The pending request, once it may start; `None` ends the worker. A
    /// request that changes the root clears the previous root's result first,
    /// before any waiting.
    fn next_walk(&self, clear_previous_root: impl Fn()) -> Option<ApplicabilityRefresh> {
        let mut refresh = self.refresh.lock();
        loop {
            if refresh.stopped || refresh.pending.is_none() {
                refresh.running = false;
                let abandoned = refresh.pending.take();
                drop(refresh);
                if let Some(request) = abandoned {
                    self.settle(request.epoch);
                }
                return None;
            }
            let pending = refresh.pending.as_mut()?;
            if std::mem::take(&mut pending.root_changed) {
                parking_lot::MutexGuard::unlocked(&mut refresh, &clear_previous_root);
                continue;
            }
            let start_at = refresh
                .pending
                .as_ref()
                .and_then(|pending| refresh.start_at(pending));
            match start_at {
                Some(at) if at > Instant::now() => {
                    self.refresh_changed.wait_until(&mut refresh, at);
                }
                _ => {
                    let request = refresh.pending.take()?;
                    refresh.last_walk = Some(Arc::clone(&request.config));
                    return Some(request);
                }
            }
        }
    }

    #[cfg(test)]
    fn note_scan_for_test(&self) {
        let mut scans = self.scans.lock();
        scans.started += 1;
        self.scan_changed.notify_all();
        while scans.held {
            self.scan_changed.wait(&mut scans);
        }
    }
}

/// Test hook: while this guard lives, every language-server applicability walk
/// of its context pauses before walking. Dropping it releases them.
#[doc(hidden)]
pub struct ProjectApplicabilityHold(Arc<ProjectApplicabilityProgress>);

impl Drop for ProjectApplicabilityHold {
    fn drop(&mut self) {
        self.0.gate.lock().held = false;
        self.0.changed.notify_all();
    }
}

pub use super::watcher_slice::WatcherStartup;

/// Reports one watcher's startup to readers and applicability walks. A root's
/// first walk waits for it, because only a walk that starts once the watcher
/// reports changes stays valid.
#[doc(hidden)]
#[derive(Clone)]
pub struct ProjectWatcherStart {
    /// Weak, so a watch that is slow to attach keeps no language server alive
    /// once the context is gone.
    applicability: Weak<ProjectApplicability>,
    root: PathBuf,
    attached: Arc<AtomicBool>,
    startup: Arc<WatcherStartup>,
}

impl ProjectWatcherStart {
    /// The watcher's thread is about to be installed in the context.
    pub fn installing(&self) {
        let attached = Arc::clone(&self.attached);
        if let Some(applicability) = self.applicability.upgrade() {
            applicability
                .progress
                .update_refresh(|refresh| refresh.watcher_attached = Some(attached));
        }
    }

    /// The watcher is installed, which discarded every earlier walk.
    pub fn installed(&self) {
        self.startup.installed(&self.attached);
        if self.attached.load(Ordering::SeqCst) {
            if let Some(applicability) = self.applicability.upgrade() {
                applicability.watcher_reports_changes();
            }
        }
    }

    /// The operating system reports changes from now on.
    pub fn attached(&self) {
        self.attached.store(true, Ordering::SeqCst);
        self.startup.attached();
        let Some(applicability) = self.applicability.upgrade() else {
            return;
        };
        let installed = applicability
            .progress
            .refresh
            .lock()
            .watcher_attached
            .as_ref()
            .is_some_and(|installed| Arc::ptr_eq(installed, &self.attached));
        // A watcher that is not installed yet discards earlier walks when it
        // is. An installed one did so before it could report changes, so a walk
        // made since may have missed one.
        if installed {
            crate::lsp::manager::invalidate_applicability_walk(
                &self.root,
                crate::lsp::manager::InvalidationCause::WatcherInstalled,
            );
            applicability.watcher_reports_changes();
        }
    }

    /// The watcher could not attach, so nothing will report changes.
    pub fn failed(&self) {
        self.startup.failed();
        if let Some(applicability) = self.applicability.upgrade() {
            applicability
                .progress
                .update_refresh(|refresh| refresh.watcher_expected_until = None);
        }
    }
}

impl AppContext {
    /// Start reporting a file watcher for `root` to the applicability walks.
    #[doc(hidden)]
    pub fn project_watcher_start(
        &self,
        root: &Path,
        startup: Arc<WatcherStartup>,
    ) -> ProjectWatcherStart {
        ProjectWatcherStart {
            applicability: Arc::downgrade(&self.project_applicability),
            root: root.to_path_buf(),
            attached: Arc::new(AtomicBool::new(false)),
            startup,
        }
    }

    /// The configure that could start a file watcher is past that point: a
    /// first walk goes ahead unless a watcher is installed and still attaching.
    #[doc(hidden)]
    pub fn project_watcher_start_decided(&self) {
        let active = self.watcher_runtime_active();
        self.project_applicability
            .progress
            .update_refresh(|refresh| {
                let attaching = refresh
                    .watcher_attached
                    .as_ref()
                    .is_some_and(|attached| !attached.load(Ordering::SeqCst));
                if !(active && attaching) {
                    refresh.watcher_expected_until = None;
                }
            });
    }

    /// Walk for a newly published configuration. Only that says an evicted
    /// folder is in use again: a file change or an installed server can still
    /// be reported for a folder nobody uses.
    pub(super) fn refresh_applicability_for_config(&self, config: Arc<Config>, root_changed: bool) {
        let watcher_expected =
            config.project_root.is_some() && (root_changed || !self.watcher_runtime_active());
        self.project_applicability
            .evicted
            .store(false, Ordering::SeqCst);
        self.project_applicability.refresh(
            config,
            root_changed,
            if watcher_expected {
                WalkStart::WithWatcher
            } else {
                WalkStart::Now
            },
        );
    }

    /// Files changed or watcher events were lost. The project is walked again
    /// soon if a language server runs or has reported; otherwise the stored
    /// result is only marked as outdated.
    pub(super) fn refresh_applicability_after_change(&self, config: Arc<Config>) {
        if !self.project_applicability.leave_outdated() {
            self.project_applicability
                .refresh(config, false, WalkStart::AfterChangesSettle);
        }
    }

    pub(super) fn invalidate_project_applicability(
        &self,
        cause: crate::lsp::manager::InvalidationCause,
    ) {
        let config = self.config();
        if let Some(root) = &config.project_root {
            crate::lsp::manager::invalidate_applicability_walk(root, cause);
            self.refresh_applicability_after_change(config);
        }
    }

    /// Start the walk that an earlier change left out. A no-op while the
    /// stored result is current or a walk is already on its way.
    pub(super) fn refresh_outdated_applicability(&self) {
        let applicability = &self.project_applicability;
        if applicability.progress.refresh.lock().outdated {
            applicability.refresh(self.config_unpinned(), false, WalkStart::Now);
        }
    }

    /// Whether the latest applicability refresh is still running.
    pub fn project_applicability_walk_running(&self) -> bool {
        let progress = &self.project_applicability.progress;
        let latest = progress.requested.load(Ordering::SeqCst);
        progress.settled.load(Ordering::SeqCst) < latest
    }

    /// Waits, at most `timeout`, until the latest language-server applicability
    /// refresh has finished. Returns
    /// whether it finished. Callers that turn applicability into a reported
    /// diagnostics state (blocking inspect, tests reading the status bar right
    /// after configure) use it so a walk still running is not reported as
    /// "pending" diagnostics. While a caller waits, a walk starts at once
    /// instead of waiting for changes to settle or for the file watcher, and a
    /// walk that a change left out is made now.
    pub fn wait_for_project_applicability(&self, timeout: Duration) -> bool {
        struct Waiting<'a>(&'a ProjectApplicabilityProgress);
        impl Drop for Waiting<'_> {
            fn drop(&mut self) {
                self.0.refresh.lock().waiting -= 1;
            }
        }
        let deadline = Instant::now() + timeout;
        let progress = &self.project_applicability.progress;
        progress.update_refresh(|refresh| refresh.waiting += 1);
        let _waiting = Waiting(progress);
        self.refresh_outdated_applicability();
        let mut gate = progress.gate.lock();
        gate.waiters += 1;
        let finished = loop {
            if !self.project_applicability_walk_running() {
                break true;
            }
            if progress.changed.wait_until(&mut gate, deadline).timed_out() {
                break !self.project_applicability_walk_running();
            }
        };
        gate.waiters -= 1;
        finished
    }

    /// Test hook: pause this context's applicability walks before they walk
    /// until the returned guard is dropped. A walk that clears the previous
    /// root's result does so before pausing.
    #[doc(hidden)]
    pub fn hold_project_applicability_walks_for_test(&self) -> ProjectApplicabilityHold {
        self.project_applicability.progress.gate.lock().held = true;
        ProjectApplicabilityHold(Arc::clone(&self.project_applicability.progress))
    }

    /// Test hook: how many callers are inside `wait_for_project_applicability`.
    #[doc(hidden)]
    pub fn project_applicability_waiters_for_test(&self) -> usize {
        self.project_applicability.progress.gate.lock().waiters
    }
}

pub(super) struct ProjectApplicability {
    pub(super) progress: Arc<ProjectApplicabilityProgress>,
    manager: Arc<parking_lot::Mutex<LspManager>>,
    status_context: Arc<Mutex<Weak<AppContext>>>,
    /// The project folder was evicted and has not been configured since, so
    /// a walk that ends now leaves nothing in the shared cache.
    evicted: Arc<AtomicBool>,
}

pub(super) struct InstallerObserver {
    /// Dropping the sender also wakes an observer that is waiting for a publication.
    _stop: tokio::sync::oneshot::Sender<()>,
    #[cfg(test)]
    pub(super) stopped: crossbeam_channel::Receiver<()>,
}

impl ProjectApplicability {
    pub(super) fn new(
        manager: Arc<parking_lot::Mutex<LspManager>>,
        status_context: Arc<Mutex<Weak<AppContext>>>,
    ) -> Self {
        Self {
            progress: Arc::default(),
            manager,
            status_context,
            evicted: Arc::default(),
        }
    }

    /// Take the evicted folder's walks, for the caller to free. The manager
    /// keeps which servers applied, so a returning folder reports as before
    /// until its next walk. `root` is resolved already.
    pub(super) fn take_walks(&self, root: &Path) -> crate::lsp::ReleasedWalks {
        // Marked first: a walk that has not started yet releases its result
        // itself when it ends.
        self.evicted.store(true, Ordering::SeqCst);
        crate::lsp::take_applicability_walks(root)
    }

    pub(super) fn observe_installer(
        self: &Arc<Self>,
        app: &App,
        config: &Arc<RwLock<Arc<Config>>>,
    ) -> InstallerObserver {
        let installer = app.installer_state();
        let mut publications = installer.subscribe();
        let mut epoch = installer.snapshot().folders_epoch;
        let applicability = Arc::downgrade(self);
        let config = Arc::downgrade(config);
        let (stop, mut cancelled) = tokio::sync::oneshot::channel();
        #[cfg(test)]
        let (completion, stopped) = crossbeam_channel::bounded(0);
        app.observe_lsp_install(async move {
            #[cfg(test)]
            let _completion = completion;
            loop {
                tokio::select! {
                    biased;
                    _ = &mut cancelled => break,
                    changed = publications.changed() => if changed.is_err() { break },
                }
                let next_epoch = installer.snapshot().folders_epoch;
                if next_epoch == epoch {
                    continue;
                }
                epoch = next_epoch;
                let (Some(applicability), Some(config)) =
                    (applicability.upgrade(), config.upgrade())
                else {
                    break;
                };
                // Keep the read lock through enqueueing so an older root cannot
                // replace the pending refresh for a concurrently published root.
                let config = config
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if config.project_root.is_some() {
                    applicability.refresh(
                        Arc::clone(&config),
                        false,
                        WalkStart::AfterChangesSettle,
                    );
                }
            }
        });
        InstallerObserver {
            _stop: stop,
            #[cfg(test)]
            stopped,
        }
    }

    /// Give up a walk that still waits to start, so its thread does not outlive
    /// the context by the length of the wait.
    pub(super) fn stop_waiting(&self) {
        self.progress
            .update_refresh(|refresh| refresh.stopped = true);
    }

    /// Record that the stored result is outdated instead of walking again, if
    /// nobody has a use for a new one: only an inspect, which asks for the
    /// walk, and counts from a language server read it. Returns false when a
    /// walk is needed, also when the manager is busy, since whoever holds it
    /// may be starting a server.
    fn leave_outdated(&self) -> bool {
        let unread = self
            .manager
            .try_lock()
            .is_some_and(|lsp| lsp.has_project_applicability() && !lsp.produces_diagnostics());
        if !unread {
            return false;
        }
        let mut refresh = self.progress.refresh.lock();
        if refresh.pending.is_some() || refresh.waiting > 0 {
            return false;
        }
        refresh.outdated = true;
        true
    }

    /// Lets a walk that waits for the file watcher start. A walk that already
    /// started, for a waiting caller or because the watcher took too long, may
    /// have missed files that no event will report, so its result is outdated.
    fn watcher_reports_changes(&self) {
        let walked = {
            let mut refresh = self.progress.refresh.lock();
            refresh.watcher_expected_until = None;
            self.progress.refresh_changed.notify_all();
            refresh.last_walk.is_some()
        };
        if !walked || self.leave_outdated() {
            return;
        }
        let mut refresh = self.progress.refresh.lock();
        // Queue under the same lock: a configuration published in between must
        // not be replaced by the older one of that walk.
        if let Some(config) = refresh.last_walk.take() {
            self.queue(refresh, config, false, WalkStart::Now);
        }
    }

    /// Refreshes the project snapshot on one worker. Requests arriving during a
    /// walk, or while one waits to start, replace one pending request instead of
    /// creating waiting threads. The walk cache is invalidated by the change
    /// itself, before this call, so holding the walk back never lets a caller
    /// that walks for itself read an outdated result.
    fn refresh(&self, config: Arc<Config>, root_changed: bool, start: WalkStart) {
        // Applicability only reads project files and LSP settings. A detached
        // walk must not keep storage locks and pinned directories alive after
        // the context's last storage-using owner has gone away.
        let mut walk_config = (*config).clone();
        walk_config.cache_lease = None;
        walk_config.storage_lease = None;
        self.queue(
            self.progress.refresh.lock(),
            Arc::new(walk_config),
            root_changed,
            start,
        );
    }

    fn queue(
        &self,
        mut refresh: parking_lot::MutexGuard<'_, ApplicabilityRefreshState>,
        config: Arc<Config>,
        root_changed: bool,
        start: WalkStart,
    ) {
        let progress = Arc::clone(&self.progress);
        refresh.last_walk = None;
        refresh.outdated = false;
        let epoch = progress
            .requested
            .fetch_add(1, Ordering::SeqCst)
            .wrapping_add(1);
        let now = Instant::now();
        if start == WalkStart::WithWatcher {
            refresh.watcher_expected_until = Some(now + refresh.waits.watcher_at_most);
        }
        let merged = refresh.pending.as_ref();
        let root_changed = root_changed || merged.is_some_and(|request| request.root_changed);
        let start = merged.map_or(start, |request| request.start.max(start));
        let oldest = merged.map_or(now, |request| request.oldest);
        refresh.pending = Some(ApplicabilityRefresh {
            config,
            epoch,
            root_changed,
            start,
            oldest,
            newest: now,
        });
        if refresh.running {
            progress.refresh_changed.notify_all();
            return;
        }
        if refresh
            .pending
            .as_ref()
            .is_some_and(|request| request.config.project_root.is_none())
        {
            refresh.pending = None;
            drop(refresh);
            progress.settle(epoch);
            return;
        }
        refresh.running = true;
        drop(refresh);
        let manager = Arc::clone(&self.manager);
        let status_context = Arc::clone(&self.status_context);
        let evicted = Arc::clone(&self.evicted);
        #[cfg(test)]
        progress.refresh_spawns.fetch_add(1, Ordering::SeqCst);
        let worker_progress = Arc::clone(&progress);
        let spawned = std::thread::Builder::new()
            .name("aft-lsp-applicability".to_string())
            .spawn(move || {
                // A panic must release the worker reservation as well as waiters.
                struct WorkerGuard(Arc<ProjectApplicabilityProgress>, bool);
                impl Drop for WorkerGuard {
                    fn drop(&mut self) {
                        if self.1 {
                            let pending = {
                                let mut refresh = self.0.refresh.lock();
                                refresh.running = false;
                                refresh.pending.take()
                            };
                            if let Some(request) = pending {
                                self.0.settle(request.epoch);
                            }
                        }
                    }
                }
                struct Settled(Arc<ProjectApplicabilityProgress>, u64);
                impl Drop for Settled {
                    fn drop(&mut self) {
                        self.0.settle(self.1);
                    }
                }
                let progress = worker_progress;
                let mut worker = WorkerGuard(Arc::clone(&progress), true);
                loop {
                    let Some(ApplicabilityRefresh { config, epoch, .. }) = progress
                        .next_walk(|| manager.lock().clear_project_applicability())
                    else {
                        worker.1 = false;
                        break;
                    };
                    let settled = Settled(Arc::clone(&progress), epoch);
                    let Some(root) = config.project_root.as_deref() else {
                        continue;
                    };
                    let current = || progress.requested.load(Ordering::SeqCst) == epoch;
                    progress.pause_while_held();
                    if !current() {
                        continue;
                    }
                    #[cfg(test)]
                    progress.note_scan_for_test();
                    let walk =
                        crate::lsp::manager::walk_applicable_area(root, None, &config, None);
                    if evicted.load(Ordering::SeqCst) {
                        crate::lsp::release_applicability_walks(root);
                    }
                    let walk = match walk {
                        Ok(walk) => walk,
                        Err(error) => {
                            // Entry-limit failures are logged by the cache once
                            // per retry, not on every lookup during backoff.
                            if !matches!(
                                error,
                                crate::lsp::manager::ApplicabilityResolutionError::EntryLimitReached { .. }
                            ) {
                                crate::slog_warn!(
                                    "language-server applicability walk stopped early: {error:?}"
                                );
                            }
                            if current() {
                                let mut lsp = manager.lock();
                                if current() {
                                    lsp.clear_project_applicability();
                                }
                            }
                            continue;
                        }
                    };
                    {
                        let mut lsp = manager.lock();
                        if !current() {
                            continue;
                        }
                        let snapshot = lsp.classify_applicable_servers(walk, &config);
                        lsp.store_project_applicability(snapshot);
                    }
                    // Waiters need the stored result, not status publication.
                    drop(settled);
                    let ctx = status_context
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .upgrade();
                    if let Some(ctx) = ctx {
                        ctx.signal_status_changed();
                    }
                }
            });
        if let Err(error) = spawned {
            let pending = {
                let mut refresh = progress.refresh.lock();
                refresh.running = false;
                refresh.pending.take()
            };
            if let Some(request) = pending {
                progress.settle(request.epoch);
            }
            crate::slog_warn!("could not start the language-server applicability walk: {error}");
        }
    }
}

#[cfg(test)]
mod eviction_tests;
#[cfg(test)]
mod tests;
