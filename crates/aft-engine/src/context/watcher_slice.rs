use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

use crate::watcher_backend::watch_repair::{WatchRepair, WatchRepairSlot};
use crate::watcher_filter::{RescanReason, WatcherDispatchEvent, WatcherThreadHandle};

#[cfg(any(test, feature = "test-support"))]
use super::{pending_capture_boundary_for_test, PendingCaptureBoundary};
use super::{
    watcher_metadata_probe, AppContext, DeletedRootCleanup, PreparedGitignoreRebuild,
    WatcherDrainPhase, WatcherRuntimeIdentity,
};

#[path = "watcher_coverage.rs"]
mod watcher_coverage;
pub use watcher_coverage::WatcherStartup;

#[derive(Default)]
pub(super) struct WatcherRuntimeState {
    startup: Option<Arc<WatcherStartup>>,
    /// Whether this project was ever meant to have a watcher. One that nobody
    /// has asked for yet isn't missing.
    wanted: bool,
}

pub(crate) struct WatcherDrainSource {
    pub(crate) receiver: Option<crossbeam_channel::Receiver<WatcherDispatchEvent>>,
    pub(crate) repair: WatchRepairSlot,
    pub(crate) shutdown: Option<Arc<AtomicBool>>,
}

impl WatcherDrainSource {
    fn matches(
        &self,
        receiver: &Option<crossbeam_channel::Receiver<WatcherDispatchEvent>>,
    ) -> bool {
        match (&self.receiver, receiver) {
            (Some(before), Some(now)) => before.same_channel(now),
            (None, None) => true,
            _ => false,
        }
    }
}

impl AppContext {
    pub fn watcher_runtime_active(&self) -> bool {
        #[cfg(not(test))]
        let _runtime_guard = self.watcher_runtime_lock.lock();
        #[cfg(test)]
        let _runtime_guard = self.watcher_runtime_lock.try_lock().unwrap_or_else(|| {
            WATCHER_RUNTIME_WAIT_PROBE.with(|slot| {
                if let Some(waiting) = slot.take() {
                    let _ = waiting.send(());
                }
            });
            self.watcher_runtime_lock.lock()
        });
        // A finished thread is a dead runtime even while its handle is still
        // installed (the backend can fail while drains are suppressed for an
        // unbound root, leaving the queued error undrained). Treating it as
        // active would block watcher restoration on rebind.
        let thread_live = self
            .watcher_thread
            .lock()
            .as_ref()
            .is_some_and(|runtime| !runtime.is_finished());
        thread_live && self.watcher_rx.lock().is_some()
    }

    #[cfg(test)]
    pub(crate) fn hold_watcher_runtime_lock_for_test(&self, run: impl FnOnce()) {
        let _runtime_guard = self.watcher_runtime_lock.lock();
        run();
    }

    #[cfg(test)]
    pub(crate) fn notify_on_watcher_runtime_wait_for_test(sender: crossbeam_channel::Sender<()>) {
        WATCHER_RUNTIME_WAIT_PROBE.with(|slot| slot.set(Some(sender)));
    }

    pub(super) fn watcher_drain_has_work_inner(&self, wait_for_metadata: bool) -> bool {
        let cleanup_pending = watcher_metadata_probe(&self.deleted_root_cleanup, wait_for_metadata, || {
            #[cfg(any(test, feature = "test-support"))]
            pending_capture_boundary_for_test(PendingCaptureBoundary::AfterCleanupProbe);
        }).is_none_or(|cleanup| {
            matches!(
                *cleanup,
                Some(DeletedRootCleanup::Pending(generation) | DeletedRootCleanup::Inconclusive(generation))
                    if generation == self.configure_generation()
            )
        });
        let receiver_pending = watcher_metadata_probe(&self.watcher_rx, wait_for_metadata, || {
            #[cfg(any(test, feature = "test-support"))]
            pending_capture_boundary_for_test(PendingCaptureBoundary::AfterReceiverProbe);
        })
        .is_none_or(|slot| slot.as_ref().is_some_and(|rx| !rx.is_empty()));
        cleanup_pending
            || receiver_pending
            || self.installed_native_loss_pending(wait_for_metadata)
            || {
                let slot =
                    watcher_metadata_probe(&self.watcher_drain_slice, wait_for_metadata, || {
                        #[cfg(any(test, feature = "test-support"))]
                        pending_capture_boundary_for_test(
                            PendingCaptureBoundary::AfterContinuationProbe,
                        );
                    });
                slot.is_none_or(|slot| {
                    slot.as_ref().is_some_and(|state| {
                        state.has_pending_work()
                            || state.ignore_refresh_due.is_some_and(|due| {
                                crate::runtime_drain::ignore_rule_refresh_now() >= due
                            })
                    })
                })
            }
    }

    fn installed_native_loss_pending(&self, wait_for_metadata: bool) -> bool {
        #[cfg(target_os = "linux")]
        return watcher_metadata_probe(&self.watcher_thread, wait_for_metadata, || {}).is_some_and(
            |slot| {
                slot.as_ref().is_some_and(|runtime| {
                    runtime.watch_repair_slot().pending_native_loss().is_some()
                })
            },
        );
        #[cfg(not(target_os = "linux"))]
        {
            let _ = wait_for_metadata;
            false
        }
    }

    fn watcher_drain_source_locked(&self) -> WatcherDrainSource {
        let runtime = self.watcher_thread.lock();
        WatcherDrainSource {
            receiver: self.watcher_rx.lock().clone(),
            repair: runtime
                .as_ref()
                .map(WatcherThreadHandle::watch_repair_slot)
                .unwrap_or_default(),
            shutdown: runtime.as_ref().map(WatcherThreadHandle::shutdown_flag),
        }
    }

    pub(crate) fn watcher_drain_source(&self) -> WatcherDrainSource {
        let _runtime = self.watcher_runtime_lock.lock();
        self.watcher_drain_source_locked()
    }

    pub(super) fn take_initial_watcher_attachment(&self, expected_generation: u64) -> bool {
        let _runtime = self.watcher_runtime_lock.lock();
        if self.configure_generation() != expected_generation
            || self.subc_unbound_quiesced()
            || self.watcher_gap_pending()
        {
            return false;
        }
        let mut watcher = self.watcher_thread.lock();
        let Some(runtime) = watcher.as_mut() else {
            return false;
        };
        // Leave the attachment signal pending if a native-loss scan must run
        // first. Once the drain takes the signal, it submits the scan.
        if runtime.shutdown_flag().load(Ordering::Acquire)
            || runtime.watch_repair_slot().pending_native_loss().is_some()
            || !runtime.take_attachment_reconcile()
        {
            return false;
        }
        self.watcher_gap
            .standalone_reconcile
            .store(false, Ordering::Release);
        true
    }

    /// Whether a watcher has attached and the index was not compared with the
    /// files since. The daemon's frame loop asks, so this waits for no lock.
    pub(super) fn watcher_attachment_waits(&self) -> bool {
        self.watcher_thread.try_lock().is_some_and(|runtime| {
            runtime
                .as_ref()
                .is_some_and(|runtime| runtime.attachment_to_compare().is_some())
        })
    }

    /// When the watcher attached, once per watcher. An open gap in its
    /// reports ends with a comparison of its own, which finds the same.
    pub(super) fn take_watcher_attachment(&self, expected_generation: u64) -> Option<Instant> {
        let _runtime = self.watcher_runtime_lock.lock();
        if self.configure_generation() != expected_generation || self.subc_unbound_quiesced() {
            return None;
        }
        let mut watcher = self.watcher_thread.lock();
        let runtime = watcher.as_mut()?;
        let attached_at = runtime.take_attachment_to_compare()?;
        let gap = self.watcher_gap_pending()
            || runtime.watch_repair_slot().pending_native_loss().is_some();
        (!gap).then_some(attached_at)
    }

    pub(crate) fn take_watcher_drain(
        &self,
    ) -> (WatcherDrainSource, Option<WatcherDrainSliceState>) {
        let _runtime = self.watcher_runtime_lock.lock();
        (
            self.watcher_drain_source_locked(),
            self.watcher_drain_slice.lock().take(),
        )
    }

    pub(crate) fn with_watcher_drain_source<T>(
        &self,
        source: &WatcherDrainSource,
        apply: impl FnOnce() -> T,
    ) -> Option<T> {
        let _runtime = self.watcher_runtime_lock.lock();
        let current = source.matches(&self.watcher_rx.lock());
        current.then(apply)
    }

    pub(crate) fn park_watcher_drain(
        &self,
        source: &WatcherDrainSource,
        state: WatcherDrainSliceState,
    ) -> bool {
        self.with_watcher_drain_source(source, || *self.watcher_drain_slice.lock() = Some(state))
            .is_some()
    }

    pub(super) fn take_watcher_runtime(&self) -> Option<WatcherThreadHandle> {
        let _runtime = self.watcher_runtime_lock.lock();
        self.take_watcher_runtime_locked()
    }

    pub(crate) fn stop_watcher_for_failed_drain(&self, source: &WatcherDrainSource) -> bool {
        let taken = self.with_watcher_drain_source(source, || {
            if self.watcher_gap_pending() || source.repair.pending_native_loss().is_some() {
                // A scan started for the retiring backend cannot prove that
                // edits after it stopped were covered.
                self.mark_watcher_gap_pending();
                let _ = self.watcher_counters().abandon_rescan_walk();
            }
            self.take_watcher_runtime_locked()
        });
        let Some(runtime) = taken else { return false };
        if let Some(runtime) = runtime {
            Self::spawn_watcher_shutdown(Arc::clone(&self.app), self.watcher_root_path(), runtime);
        }
        true
    }

    fn take_watcher_runtime_locked(&self) -> Option<WatcherThreadHandle> {
        let runtime = self.watcher_thread.lock().take();
        if let Some(runtime) = &runtime {
            runtime.request_shutdown();
        }
        *self.watcher_rx.lock() = None;
        *self.watcher_drain_slice.lock() = None;
        *self.watcher.lock() = None;
        if let Some(identity) = self.watcher_runtime_identity.lock().take() {
            crate::lsp::manager::invalidate_applicability_walk(
                &identity.root,
                crate::lsp::manager::InvalidationCause::WatcherRemoved,
            );
        }
        runtime
    }

    #[doc(hidden)]
    pub fn install_watcher_runtime_with_thread_id(
        &self,
        rx: crossbeam_channel::Receiver<WatcherDispatchEvent>,
        runtime: WatcherThreadHandle,
        thread_id: std::thread::ThreadId,
        expected_gap_epoch: Option<u64>,
        initial_attachment: Option<Arc<AtomicBool>>,
    ) -> bool {
        self.install_watcher_runtime_inner(
            rx,
            runtime,
            Some(thread_id),
            expected_gap_epoch,
            initial_attachment,
        )
    }

    pub(super) fn install_watcher_runtime_inner(
        &self,
        rx: crossbeam_channel::Receiver<WatcherDispatchEvent>,
        mut runtime: WatcherThreadHandle,
        _thread_id: Option<std::thread::ThreadId>,
        expected_gap_epoch: Option<u64>,
        initial_attachment: Option<Arc<AtomicBool>>,
    ) -> bool {
        let root = self.watcher_root_path();
        let mut state = self.watcher_runtime_lock.lock();
        state.wanted = true;
        // The retiring drain records a watcher gap under this lock.
        // Do not replace its receiver if it just opened a newer gap.
        if expected_gap_epoch.is_some_and(|epoch| self.watcher_gap_epoch() != epoch) {
            return false;
        }
        if let Some(attached) = initial_attachment {
            runtime.reconcile_on_attachment(attached);
        }
        // Changes made while no watcher was installed were not observable.
        crate::lsp::manager::invalidate_applicability_walk(
            &root,
            crate::lsp::manager::InvalidationCause::WatcherInstalled,
        );
        let gitignore_generation = self.gitignore_generation.load(Ordering::SeqCst);
        let replaced = self.watcher_thread.lock().replace(runtime);
        self.app.watcher_started();
        let continuation = if let Some(runtime) = replaced {
            runtime.request_shutdown();
            let deferred = self.watcher_counters().abandon_rescan_walk();
            Self::spawn_watcher_shutdown(Arc::clone(&self.app), root.clone(), runtime);
            deferred.map(|reason| {
                let mut state = WatcherDrainSliceState::new(
                    self.configure_generation(),
                    self.configure_content_generation(),
                );
                state.require_rescan(reason);
                state.rescan_inherited = true;
                state
            })
        } else {
            None
        };
        *self.watcher_rx.lock() = Some(rx);
        *self.watcher_drain_slice.lock() = continuation;
        *self.watcher_runtime_identity.lock() = Some(WatcherRuntimeIdentity {
            root,
            gitignore_generation,
            #[cfg(feature = "test-support")]
            thread_id: _thread_id,
        });
        true
    }
}

#[cfg(test)]
thread_local! {
    static WATCHER_RUNTIME_WAIT_PROBE: std::cell::Cell<Option<crossbeam_channel::Sender<()>>> = const { std::cell::Cell::new(None) };
}

#[derive(Debug)]
pub(crate) struct WatcherDrainSliceState {
    pub(crate) configure_generation: u64,
    /// Content identity of the configuration this continuation was built
    /// under. A lifecycle-only generation change (route unbind/rebind with an
    /// equivalent config) preserves the continuation by rebasing it onto the
    /// new generation; a content change discards it (the new configuration
    /// rebuilds artifacts wholesale).
    pub(crate) configure_content_generation: u64,
    pub(crate) phase: WatcherDrainPhase,
    /// Distinguishes a failed LSP lock attempt from entering that phase after
    /// an earlier phase used up the slice budget.
    pub(crate) lsp_diagnostics_lock_contended: bool,
    pub(crate) pending_paths: VecDeque<PathBuf>,
    pub(crate) observed_removals: std::collections::HashSet<PathBuf>,
    pub(crate) ignore_changed: bool,
    pub(crate) ignore_refresh_due: Option<Instant>,
    pub(crate) ignore_changed_paths: Vec<PathBuf>,
    pub(crate) ignore_changed_path_count: usize,
    pub(crate) rescan_required: bool,
    pub(crate) rescan_inherited: bool,
    pub(crate) rescan_ignore_checked: bool,
    pub(crate) ignore_scan: Option<crossbeam_channel::Receiver<PreparedGitignoreRebuild>>,
    pub(crate) rescan_reason: RescanReason,
    pub(crate) watch_repair: Option<(u64, WatchRepair)>,
    pub(crate) native_watch_loss: Option<(u64, u64)>,
    pub(crate) status_changed: bool,
    pub(crate) scheduler_changed_path_count: usize,
    pub(crate) semantic_refresh_paths: Vec<PathBuf>,
    pub(crate) path_slice_count: usize,
}

impl WatcherDrainSliceState {
    pub(crate) fn require_rescan(&mut self, reason: RescanReason) {
        self.rescan_required = true;
        self.rescan_ignore_checked = false;
        self.rescan_reason = reason;
        self.pending_paths.clear();
        self.observed_removals.clear();
        self.phase = WatcherDrainPhase::Collect;
        self.semantic_refresh_paths.clear();
        self.scheduler_changed_path_count = 0;
    }

    pub(crate) fn new(configure_generation: u64, configure_content_generation: u64) -> Self {
        Self {
            configure_generation,
            configure_content_generation,
            phase: WatcherDrainPhase::Collect,
            lsp_diagnostics_lock_contended: false,
            pending_paths: VecDeque::new(),
            observed_removals: Default::default(),
            ignore_changed: false,
            ignore_refresh_due: None,
            ignore_changed_paths: Vec::new(),
            ignore_changed_path_count: 0,
            rescan_required: false,
            rescan_inherited: false,
            rescan_ignore_checked: false,
            ignore_scan: None,
            rescan_reason: RescanReason::Unknown,
            watch_repair: None,
            native_watch_loss: None,
            status_changed: false,
            scheduler_changed_path_count: 0,
            semantic_refresh_paths: Vec::new(),
            path_slice_count: 0,
        }
    }

    pub(crate) fn retire_ignored_paths(&mut self, keep: &impl Fn(&PathBuf) -> bool) -> usize {
        let mut dropped = 0;
        let before = self.pending_paths.len();
        self.pending_paths.retain(keep);
        self.observed_removals.retain(keep);
        dropped += before - self.pending_paths.len();
        if let WatcherDrainPhase::Apply {
            paths, remaining, ..
        } = &mut self.phase
        {
            // The deque rotates processed paths behind the unprocessed prefix.
            // Preserve that boundary when retiring a continuation between slices.
            let mut position = 0;
            let mut remaining_kept = 0;
            let before = paths.len();
            paths.retain(|path| {
                let retain = keep(path);
                if position < *remaining && retain {
                    remaining_kept += 1;
                }
                position += 1;
                retain
            });
            *remaining = remaining_kept;
            dropped += before - paths.len();
        }
        let before = self.semantic_refresh_paths.len();
        self.semantic_refresh_paths.retain(keep);
        dropped + before - self.semantic_refresh_paths.len()
    }

    pub(crate) fn has_pending_work(&self) -> bool {
        !matches!(self.phase, WatcherDrainPhase::Collect)
            || !self.pending_paths.is_empty()
            || self.ignore_changed
            || self.rescan_required
    }
}
