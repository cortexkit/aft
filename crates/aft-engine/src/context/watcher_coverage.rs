//! When the root's watcher reports every change of the index store's files.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

use crate::context::AppContext;
use crate::data_layer::host::WatcherCoverage;
use crate::watcher_filter::WATCHER_STARTUP_GRACE;

#[derive(Clone, Copy, PartialEq, Eq)]
enum StartupPhase {
    Expected,
    Preparing,
    Installed,
    Running,
    Failed,
}

/// A start attempt belongs to one configuration and one watcher gap. The
/// worker keeps this handle, not the context, so late results cannot change a
/// newer attempt's state.
#[doc(hidden)]
pub struct WatcherStartup {
    generation: u64,
    epoch: u64,
    started: Instant,
    phase: parking_lot::Mutex<StartupPhase>,
}

impl WatcherStartup {
    fn new(generation: u64, epoch: u64) -> Self {
        Self {
            generation,
            epoch,
            started: Instant::now(),
            phase: parking_lot::Mutex::new(StartupPhase::Expected),
        }
    }

    /// Only one preparation may use a start that was announced before bind
    /// acknowledgement. The notice grace period still runs from the original
    /// announcement, not from when preparation gets its turn.
    #[doc(hidden)]
    pub fn claim(&self) -> bool {
        let mut phase = self.phase.lock();
        if *phase != StartupPhase::Expected {
            return false;
        }
        *phase = StartupPhase::Preparing;
        true
    }

    pub(in crate::context) fn installed(&self, attached: &AtomicBool) {
        let mut phase = self.phase.lock();
        if *phase == StartupPhase::Preparing {
            *phase = if attached.load(Ordering::Acquire) {
                StartupPhase::Running
            } else {
                StartupPhase::Installed
            };
        }
    }

    pub(in crate::context) fn attached(&self) {
        let mut phase = self.phase.lock();
        if *phase == StartupPhase::Installed {
            *phase = StartupPhase::Running;
        }
    }

    #[doc(hidden)]
    pub fn failed(&self) {
        *self.phase.lock() = StartupPhase::Failed;
    }

    /// The prepared watcher wasn't installed, for example because the project's
    /// folder was gone at that moment. Without this the claim would stay taken,
    /// and no later start for the same configuration could go ahead.
    #[doc(hidden)]
    pub fn not_installed(&self, another_is_running: bool) {
        let mut phase = self.phase.lock();
        if *phase == StartupPhase::Preparing {
            *phase = if another_is_running {
                StartupPhase::Running
            } else {
                StartupPhase::Failed
            };
        }
    }

    fn is_current(&self, generation: u64, epoch: u64) -> bool {
        self.generation == generation && self.epoch == epoch
    }
}

impl AppContext {
    /// Configure can decide that the existing runtime already matches, even
    /// if it anticipated needing a new one when it queued maintenance.
    #[doc(hidden)]
    pub fn keep_existing_project_watcher(&self, generation: u64) {
        if let Some(startup) = self
            .watcher_runtime_lock
            .lock()
            .startup
            .as_ref()
            .filter(|startup| startup.is_current(generation, self.watcher_gap_epoch()))
        {
            let mut phase = startup.phase.lock();
            if *phase == StartupPhase::Expected {
                *phase = StartupPhase::Running;
            }
        }
    }

    /// Call before acknowledging a bind or preparing a replacement, even if
    /// the thread that will attach the watcher has not been started yet.
    #[doc(hidden)]
    pub fn expect_project_watcher(
        &self,
        generation: u64,
        epoch: u64,
    ) -> Option<Arc<WatcherStartup>> {
        let mut runtime = self.watcher_runtime_lock.lock();
        runtime.wanted = true;
        if generation != self.configure_generation() || epoch != self.watcher_gap_epoch() {
            return None;
        }
        if let Some(startup) = runtime
            .startup
            .as_ref()
            .filter(|startup| startup.is_current(generation, epoch))
        {
            if matches!(
                *startup.phase.lock(),
                StartupPhase::Expected | StartupPhase::Preparing
            ) {
                return Some(Arc::clone(startup));
            }
        }
        let startup = Arc::new(WatcherStartup::new(generation, epoch));
        runtime.startup = Some(Arc::clone(&startup));
        Some(startup)
    }

    /// Unlike `watcher_coverage`, this only checks if an expected watcher is
    /// running. A live watcher can temporarily lose coverage during recovery.
    #[doc(hidden)]
    pub fn watcher_unavailable_for_query(&self) -> bool {
        self.watcher_unavailable_for_query_at(Instant::now())
    }

    #[doc(hidden)]
    pub fn watcher_unavailable_for_query_at(&self, now: Instant) -> bool {
        if self.config().project_root.is_none()
            || self.root_too_broad()
            || self.subc_unbound_quiesced()
            || crate::watcher_filter::file_watcher_disabled_for_test()
        {
            return false;
        }
        let state = self.watcher_runtime_lock.lock();
        if !state.wanted {
            return false;
        }
        let runtime = self.watcher_thread.lock();
        let runtime_live = runtime
            .as_ref()
            .is_some_and(|runtime| !runtime.is_finished())
            && self.watcher_rx.lock().is_some();
        let runtime_past_grace = runtime
            .as_ref()
            .is_some_and(|runtime| runtime.attachment_timed_out(now));
        drop(runtime);
        let Some(startup) = state.startup.as_ref().filter(|startup| {
            startup.is_current(self.configure_generation(), self.watcher_gap_epoch())
        }) else {
            return !runtime_live || runtime_past_grace;
        };
        let past_grace = now.duration_since(startup.started) >= WATCHER_STARTUP_GRACE;
        let phase = *startup.phase.lock();
        match phase {
            StartupPhase::Expected | StartupPhase::Preparing => past_grace,
            StartupPhase::Installed => !runtime_live || past_grace,
            StartupPhase::Running => !runtime_live || runtime_past_grace,
            StartupPhase::Failed => true,
        }
    }

    /// Ask only checkouts already bound to this project. In particular, do
    /// not open a checkout or probe the disk while finishing a query.
    #[doc(hidden)]
    pub fn compare_unwatched_after_query(&self, expected_generation: u64) {
        if self.configure_generation() != expected_generation
            || !self.watcher_unavailable_for_query()
        {
            return;
        }
        for checkout in self.watcher_gap_checkouts() {
            let generation = Arc::clone(&self.configure_generation);
            let watcher = Arc::downgrade(&self.watcher_thread);
            checkout.compare_without_watcher(
                Instant::now,
                move || {
                    // A watcher that recovered in the queue has its own
                    // comparison, covering the time before it attached.
                    watcher.upgrade().is_some_and(|thread| {
                        !thread.lock().as_ref().is_some_and(|runtime| {
                            !runtime.is_finished() && !runtime.attachment_timed_out(Instant::now())
                        })
                    })
                },
                move || generation.load(Ordering::Acquire) != expected_generation,
            );
        }
    }

    /// How the watcher covers the root now, or `None` when a change can go
    /// unreported: file watching is off or has not started yet, events were
    /// lost and the disk has not been compared since, or no route holds the
    /// root. Also `None` in a standalone AFT, whose binds are rare enough to
    /// compare every file.
    pub(crate) fn watcher_coverage(&self) -> Option<WatcherCoverage> {
        self.data_executor()?;
        let _runtime = self.watcher_runtime_lock.lock();
        if self.subc_unbound_quiesced() || self.watcher_gap_pending() {
            return None;
        }
        let watcher = {
            let thread = self.watcher_thread.lock();
            let runtime = thread.as_ref().filter(|runtime| {
                !runtime.is_finished()
                    && runtime.watch_repair_slot().pending_native_loss().is_none()
            })?;
            runtime.attached_flag()?.clone()
        };
        self.watcher_rx.lock().as_ref()?;
        let counters = self.index_watcher_counters();
        let rules = self.gitignore_generation.load(Ordering::SeqCst);
        if counters.watched_rules() != rules {
            // The backend still watches the folders the last rules left in.
            return None;
        }
        Some(WatcherCoverage {
            watcher,
            breaks: counters.reporting_breaks()?,
            rules,
            configured: self.configure_generation(),
        })
    }
}
