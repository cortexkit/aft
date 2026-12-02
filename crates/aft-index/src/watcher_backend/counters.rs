use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct WatcherOverflowPrefix {
    pub(crate) prefix: String,
    pub(crate) count: u64,
}

#[derive(Debug, Clone)]
pub struct WatcherBackendExclusions {
    #[doc(hidden)]
    pub matcher_generation: u64,
    #[doc(hidden)]
    pub paths: Vec<PathBuf>,
    /// The next candidates that lost a slot to the exclusion cap, best first.
    /// Carried beside the installed set so the overflow log can say what the
    /// cap left watched.
    pub(crate) candidates_dropped: Vec<PathBuf>,
    pub(crate) queue_depth: Option<usize>,
}

impl Default for WatcherBackendExclusions {
    fn default() -> Self {
        Self {
            matcher_generation: 0,
            paths: Vec::new(),
            candidates_dropped: Vec::new(),
            queue_depth: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct WatcherExclusionPlanningSnapshot {
    pub(crate) matcher_generation: u64,
    #[doc(hidden)]
    pub attempts: u32,
    pub(crate) attempt_limit: u32,
    pub(crate) status: &'static str,
    pub(crate) last_failure: Option<&'static str>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct WatcherIntakeCounts {
    pub(crate) raw_high_churn_skips: u64,
    pub(crate) canonicalize_full_hits: u64,
    pub(crate) canonicalize_parent_fallbacks: u64,
    pub(crate) canonicalize_unresolved: u64,
    pub(crate) raw_skip_miss_candidates: u64,
}

impl WatcherIntakeCounts {
    pub(crate) fn canonicalize_paths(self) -> u64 {
        self.canonicalize_full_hits
            + self.canonicalize_parent_fallbacks
            + self.canonicalize_unresolved
    }
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[doc(hidden)]
pub struct WatcherIntakeTotals {
    pub intake_raw_high_churn_skips_total: u64,
    pub intake_canonicalize_paths_total: u64,
    pub intake_canonicalize_full_hits_total: u64,
    pub intake_canonicalize_parent_fallbacks_total: u64,
    pub intake_canonicalize_unresolved_total: u64,
    pub intake_raw_skip_miss_candidates_total: u64,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[doc(hidden)]
pub struct WatcherCountersSnapshot {
    /// None on backends that do not plan exclusions. The exhausted retry budget
    /// and last planning failure remain visible without further filesystem events.
    #[doc(hidden)]
    pub exclusion_planning: Option<WatcherExclusionPlanningSnapshot>,
    /// Successful native stream allocations over this root's process lifetime,
    /// including its auxiliary paths and config-file fallback watch.
    #[doc(hidden)]
    pub fsevents_stream_creations_total: u64,
    #[doc(hidden)]
    pub raw_events_total: u64,
    #[doc(hidden)]
    pub raw_events_since_last_rescan: u64,
    pub(crate) invalidating_events_total: u64,
    pub(crate) invalidating_events_since_last_rescan: u64,
    /// Path occurrences at filter intake, before deduplication. Includes work
    /// that produced no dispatch or was discarded by an overflow.
    #[serde(flatten)]
    pub(crate) intake: WatcherIntakeTotals,
    pub(crate) paths_after_gitignore_total: u64,
    pub(crate) paths_after_gitignore_since_last_rescan: u64,
    pub(crate) paths_dispatched_total: u64,
    pub(crate) paths_dispatched_since_last_rescan: u64,
    /// Shared arrival recovery on every platform. Linux also registers new
    /// watches and reports files found there before acknowledging watcher cookies.
    pub(crate) directory_arrivals_total: u64,
    pub(crate) directory_subtree_walks_total: u64,
    pub(crate) directory_empty_total: u64,
    pub(crate) directory_walk_fallbacks_total: u64,
    #[doc(hidden)]
    pub overflows_total: u64,
    /// Event loss remains actionable until a complete rescan covers it.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    #[doc(hidden)]
    pub loss_unrecovered: bool,
    pub(crate) watch_lost_races_total: u64,
    #[doc(hidden)]
    pub overflows_during_rescan: u64,
    pub(crate) last_overflow_prefixes: Vec<WatcherOverflowPrefix>,
    pub(crate) rescans_buffer_overflow_total: u64,
    #[doc(hidden)]
    pub rescans_kernel_dropped_total: u64,
    #[doc(hidden)]
    pub rescans_user_dropped_total: u64,
    #[doc(hidden)]
    pub rescans_unknown_total: u64,
    #[doc(hidden)]
    pub last_rescan_at_ms: Option<u64>,
    #[doc(hidden)]
    pub last_rescan_cost_ms: Option<u64>,
    pub(crate) last_rescan_rss_delta_bytes: Option<i64>,
}

// Only the short lifecycle transitions hold the recovery lock, never the tree
// walk itself, so another drop can request a rerun while that walk runs.
const WATCHER_RESCAN_IDLE: u8 = 0;
const WATCHER_RESCAN_RUNNING: u8 = 1;
const WATCHER_RESCAN_RERUN: u8 = 2;

#[derive(Debug, Default)]
struct WatcherLossRecovery {
    // Sequence coverage distinguishes a loss during a rescan from one the
    // rescan covered, even when their millisecond timestamps would tie.
    loss_seq: u64,
    covers_seq: u64,
    recovered_through_seq: u64,
    rescan_state: u8,
    rescan_again_reason: Option<crate::watcher_filter::RescanReason>,
}

#[derive(Debug, Default)]
#[doc(hidden)]
pub struct WatcherCounters {
    pub bash_flush: Arc<crate::watcher_backend::flush::FlushControl>,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    matcher_wakes: Mutex<Vec<MatcherWake>>,
    #[cfg(all(
        any(test, feature = "test-support"),
        any(target_os = "linux", target_os = "macos")
    ))]
    pub(super) backend_activity: Mutex<(u64, u64)>,
    #[cfg(all(
        any(test, feature = "test-support"),
        any(target_os = "linux", target_os = "macos")
    ))]
    pub(super) matcher_registration_gate: Mutex<Option<super::activity_tests::RegistrationGate>>,
    pub(super) bash_changes: super::change_sink::WatcherChanges,
    overflow_ignore_evidence: AtomicU8,
    /// Legacy rescan work coalesces repeated drops, but a newly installed views
    /// snapshot must still learn that delivery was lost during that work.
    pub(crate) checkout_watcher_gap_pending: AtomicBool,
    #[cfg(target_os = "linux")]
    native_watch_loss: AtomicU64,
    #[cfg(target_os = "linux")]
    native_watch_repaired: AtomicU64,
    fsevents_stream_creations_total: AtomicU64,
    raw_events_total: AtomicU64,
    raw_events_since_last_rescan: AtomicU64,
    invalidating_events_total: AtomicU64,
    invalidating_events_since_last_rescan: AtomicU64,
    intake_raw_high_churn_skips: AtomicU64,
    intake_canonicalize_full_hits: AtomicU64,
    intake_canonicalize_parent_fallbacks: AtomicU64,
    intake_canonicalize_unresolved: AtomicU64,
    intake_raw_skip_miss_candidates: AtomicU64,
    paths_after_gitignore_total: AtomicU64,
    paths_after_gitignore_since_last_rescan: AtomicU64,
    paths_dispatched_total: AtomicU64,
    paths_dispatched_since_last_rescan: AtomicU64,
    directory_arrivals_total: AtomicU64,
    directory_subtree_walks_total: AtomicU64,
    directory_empty_total: AtomicU64,
    directory_walk_fallbacks_total: AtomicU64,
    directory_arrivals_in_flight: AtomicUsize,
    directory_files_unflushed: AtomicBool,
    overflows_total: AtomicU64,
    watch_lost_races_total: AtomicU64,
    overflows_during_rescan: AtomicU64,
    last_overflow_prefixes: RwLock<Vec<WatcherOverflowPrefix>>,
    observed_exclusion_prefixes: RwLock<Vec<WatcherOverflowPrefix>>,
    backend_exclusions: RwLock<WatcherBackendExclusions>,
    exclusion_planning: RwLock<Option<WatcherExclusionPlanningSnapshot>>,
    loss_recovery: Mutex<WatcherLossRecovery>,
    rescans_buffer_overflow_total: AtomicU64,
    rescans_kernel_dropped_total: AtomicU64,
    rescans_user_dropped_total: AtomicU64,
    rescans_unknown_total: AtomicU64,
    last_rescan_at_ms: AtomicU64,
    last_rescan_cost_ms: AtomicU64,
    last_rescan_rss_delta_bytes: AtomicI64,
    last_rescan_rss_delta_known: AtomicBool,
    /// Call-graph source files the watcher thread has received but is still
    /// holding in its flush window, before they reach the dispatch channel.
    unflushed_source_paths: Mutex<BTreeSet<PathBuf>>,
    /// How many changed paths of any kind the watcher thread has taken into
    /// its flush window since the window last emptied. Unlike
    /// `unflushed_source_paths` it counts every file, so a reader that needs
    /// every pending change to reach the index store can tell that some are
    /// still held. Reset only once the window has handed its paths on.
    unflushed_path_count: AtomicUsize,
    /// Events the watcher thread is holding because the dispatch channel was
    /// full when it tried to hand them on.
    dispatch_backlog_events: AtomicUsize,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[derive(Debug)]
struct MatcherWake {
    generation: std::sync::Weak<AtomicU64>,
    sender: std::sync::Weak<super::mailbox::Wake>,
    #[cfg(target_os = "linux")]
    repair: std::sync::Weak<super::watch_repair::BackendWatchRepair>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WatcherRescanInterval {
    #[doc(hidden)]
    pub raw_events: u64,
}

#[doc(hidden)]
pub struct DirectoryArrivalGuard<'a>(&'a WatcherCounters);

impl Drop for DirectoryArrivalGuard<'_> {
    fn drop(&mut self) {
        self.0
            .directory_arrivals_in_flight
            .fetch_sub(1, Ordering::AcqRel);
    }
}

impl WatcherCounters {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn register_matcher_wake(
        &self,
        generation: &Arc<AtomicU64>,
        sender: &Arc<super::mailbox::Wake>,
        #[cfg(target_os = "linux")] repair: &Arc<super::watch_repair::BackendWatchRepair>,
    ) -> u64 {
        let mut wakes = self.matcher_wakes.lock().unwrap();
        wakes.retain(|wake| wake.sender.strong_count() != 0);
        wakes.push(MatcherWake {
            generation: Arc::downgrade(generation),
            sender: Arc::downgrade(sender),
            #[cfg(target_os = "linux")]
            repair: Arc::downgrade(repair),
        });
        drop(wakes);
        #[cfg(any(test, feature = "test-support"))]
        super::activity_tests::pause_after_matcher_registration(self);
        // A publication either precedes this read or can now wake the backend.
        generation.load(Ordering::Acquire)
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[doc(hidden)]
    pub fn wake_for_matcher(&self, generation: &Arc<AtomicU64>) {
        self.matcher_wakes.lock().unwrap().retain(|wake| {
            let Some(sender) = wake.sender.upgrade() else {
                return false;
            };
            wake.generation.as_ptr() != Arc::as_ptr(generation) || sender.signal()
        });
    }

    #[doc(hidden)]
    pub fn request_watch_repair(
        &self,
        generation: &Arc<AtomicU64>,
    ) -> super::watch_repair::WatchRepair {
        #[cfg(target_os = "linux")]
        for wake in self.matcher_wakes.lock().unwrap().iter().rev() {
            if wake.generation.as_ptr() == Arc::as_ptr(generation) {
                if let (Some(repair), Some(sender)) = (wake.repair.upgrade(), wake.sender.upgrade())
                {
                    let request = super::watch_repair::WatchRepair::request(&repair);
                    sender.signal();
                    return request;
                }
            }
        }
        #[cfg(target_os = "linux")]
        if self.pending_native_watch_loss().is_some() {
            return super::watch_repair::WatchRepair::unavailable();
        }
        // Recursive native watches need no per-directory repair.
        let _ = generation;
        super::watch_repair::WatchRepair::default()
    }

    #[doc(hidden)]
    pub fn native_watch_loss_covered_by_attachment(
        &self,
        generation: &Arc<AtomicU64>,
    ) -> Option<u64> {
        #[cfg(target_os = "linux")]
        return self
            .matcher_wakes
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find_map(|wake| {
                (wake.generation.as_ptr() == Arc::as_ptr(generation))
                    .then(|| wake.repair.upgrade())
                    .flatten()
            })
            .and_then(|repair| repair.attached_after_loss);
        #[cfg(not(target_os = "linux"))]
        {
            let _ = generation;
            None
        }
    }

    pub(crate) fn note_directory_arrival(&self) {
        self.directory_arrivals_total
            .fetch_add(1, Ordering::Relaxed);
    }

    #[doc(hidden)]
    pub fn directory_arrival_guard(&self) -> DirectoryArrivalGuard<'_> {
        self.directory_arrivals_in_flight
            .fetch_add(1, Ordering::AcqRel);
        DirectoryArrivalGuard(self)
    }

    pub(crate) fn note_directory_walk(&self) {
        self.directory_subtree_walks_total
            .fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn note_empty_directory(&self) {
        self.directory_empty_total.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn note_directory_walk_fallback(&self) {
        self.directory_walk_fallbacks_total
            .fetch_add(1, Ordering::Relaxed);
    }

    #[doc(hidden)]
    pub fn note_directory_files_queued(&self) {
        self.directory_files_unflushed
            .store(true, Ordering::Release);
    }

    pub(crate) fn clear_directory_files_queued(&self) {
        self.directory_files_unflushed
            .store(false, Ordering::Release);
    }

    #[doc(hidden)]
    pub fn query_delivery_pending(&self) -> bool {
        self.directory_arrivals_in_flight.load(Ordering::Acquire) > 0
            || self.directory_files_unflushed.load(Ordering::Acquire)
            || self.dispatch_backlog() > 0
    }

    #[doc(hidden)]
    pub fn note_overflow_ignore_relevance(&self, relevant: bool) {
        self.overflow_ignore_evidence
            .fetch_or(if relevant { 3 } else { 1 }, Ordering::AcqRel);
    }

    #[doc(hidden)]
    pub fn take_overflow_ignore_relevance(&self) -> bool {
        // No path evidence (including synthetic rescans) is conservative: lost
        // events could include a changed ignore file.
        self.overflow_ignore_evidence.swap(0, Ordering::AcqRel) != 1
    }
    #[cfg(any(target_os = "macos", test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn note_fsevents_stream_creation(&self) {
        self.fsevents_stream_creations_total
            .fetch_add(1, Ordering::Relaxed);
    }

    #[doc(hidden)]
    pub fn note_raw_event(&self) {
        self.raw_events_total.fetch_add(1, Ordering::Relaxed);
        self.raw_events_since_last_rescan
            .fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn note_intake_batch(&self, counts: WatcherIntakeCounts) {
        for (total, count) in [
            (
                &self.intake_raw_high_churn_skips,
                counts.raw_high_churn_skips,
            ),
            (
                &self.intake_canonicalize_full_hits,
                counts.canonicalize_full_hits,
            ),
            (
                &self.intake_canonicalize_parent_fallbacks,
                counts.canonicalize_parent_fallbacks,
            ),
            (
                &self.intake_canonicalize_unresolved,
                counts.canonicalize_unresolved,
            ),
            (
                &self.intake_raw_skip_miss_candidates,
                counts.raw_skip_miss_candidates,
            ),
        ] {
            if count != 0 {
                total.fetch_add(count, Ordering::Relaxed);
            }
        }
    }

    #[doc(hidden)]
    pub fn intake_totals(&self) -> WatcherIntakeTotals {
        let counts = WatcherIntakeCounts {
            raw_high_churn_skips: self.intake_raw_high_churn_skips.load(Ordering::Relaxed),
            canonicalize_full_hits: self.intake_canonicalize_full_hits.load(Ordering::Relaxed),
            canonicalize_parent_fallbacks: self
                .intake_canonicalize_parent_fallbacks
                .load(Ordering::Relaxed),
            canonicalize_unresolved: self.intake_canonicalize_unresolved.load(Ordering::Relaxed),
            raw_skip_miss_candidates: self.intake_raw_skip_miss_candidates.load(Ordering::Relaxed),
        };
        WatcherIntakeTotals {
            intake_raw_high_churn_skips_total: counts.raw_high_churn_skips,
            intake_canonicalize_paths_total: counts.canonicalize_paths(),
            intake_canonicalize_full_hits_total: counts.canonicalize_full_hits,
            intake_canonicalize_parent_fallbacks_total: counts.canonicalize_parent_fallbacks,
            intake_canonicalize_unresolved_total: counts.canonicalize_unresolved,
            intake_raw_skip_miss_candidates_total: counts.raw_skip_miss_candidates,
        }
    }

    #[doc(hidden)]
    pub fn note_invalidating_event(&self) {
        self.invalidating_events_total
            .fetch_add(1, Ordering::Relaxed);
        self.invalidating_events_since_last_rescan
            .fetch_add(1, Ordering::Relaxed);
    }

    #[doc(hidden)]
    pub fn note_paths_after_gitignore(&self, count: usize) {
        let count = count as u64;
        self.paths_after_gitignore_total
            .fetch_add(count, Ordering::Relaxed);
        self.paths_after_gitignore_since_last_rescan
            .fetch_add(count, Ordering::Relaxed);
    }

    #[doc(hidden)]
    pub fn note_paths_dispatched(&self, count: usize) {
        let count = count as u64;
        self.paths_dispatched_total
            .fetch_add(count, Ordering::Relaxed);
        self.paths_dispatched_since_last_rescan
            .fetch_add(count, Ordering::Relaxed);
    }

    /// Record changed files the watcher thread holds in its flush window.
    /// Only files the call graph indexes are kept: a call-graph answer is the
    /// only reader, and other files cannot change one.
    #[doc(hidden)]
    pub fn note_unflushed_paths<'a>(&self, paths: impl IntoIterator<Item = &'a PathBuf>) {
        let mut unflushed = self
            .unflushed_source_paths
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        unflushed.extend(
            paths
                .into_iter()
                .inspect(|_| {
                    self.unflushed_path_count.fetch_add(1, Ordering::AcqRel);
                })
                .filter(|path| crate::parser::detect_language(path).is_some())
                .cloned(),
        );
    }

    /// Whether the watcher thread holds changed paths of any kind in its
    /// flush window, not yet handed to the dispatch channel. Read it before
    /// the dispatch channel: the window is emptied only after its paths are
    /// in the channel.
    #[doc(hidden)]
    pub fn flush_window_holds_paths(&self) -> bool {
        self.unflushed_path_count.load(Ordering::Acquire) > 0
    }

    /// The flush window ended: its files are in the dispatch channel (or were
    /// filtered out), where the watcher drain accounts for them.
    #[doc(hidden)]
    pub fn clear_unflushed_paths(&self) {
        self.unflushed_source_paths
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        self.unflushed_path_count.store(0, Ordering::Release);
        self.clear_directory_files_queued();
    }

    #[doc(hidden)]
    pub fn unflushed_paths(&self) -> BTreeSet<PathBuf> {
        self.unflushed_source_paths
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Record how many events the watcher thread holds for a full dispatch
    /// channel.
    #[doc(hidden)]
    pub fn set_dispatch_backlog(&self, events: usize) {
        self.dispatch_backlog_events
            .store(events, Ordering::Release);
    }

    /// Events the watcher thread holds because the dispatch channel was full.
    pub(crate) fn dispatch_backlog(&self) -> usize {
        self.dispatch_backlog_events.load(Ordering::Acquire)
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn note_watch_lost_race(&self) {
        self.watch_lost_races_total.fetch_add(1, Ordering::Relaxed);
    }

    #[cfg(target_os = "linux")]
    #[doc(hidden)]
    pub fn note_native_watch_loss(&self) {
        // The raw inbox can itself be full. Preserve the need for watch
        // repair independently of the notification it forwards to the drain.
        self.native_watch_loss.fetch_add(1, Ordering::Release);
    }

    #[doc(hidden)]
    pub fn pending_native_watch_loss(&self) -> Option<u64> {
        #[cfg(target_os = "linux")]
        {
            let loss = self.native_watch_loss.load(Ordering::Acquire);
            return (loss > self.native_watch_repaired.load(Ordering::Acquire)).then_some(loss);
        }
        #[cfg(not(target_os = "linux"))]
        None
    }

    #[doc(hidden)]
    pub fn finish_native_watch_repair(&self, sequence: u64) {
        #[cfg(target_os = "linux")]
        self.native_watch_repaired
            .fetch_max(sequence, Ordering::AcqRel);
        #[cfg(not(target_os = "linux"))]
        let _ = sequence;
    }

    #[doc(hidden)]
    pub fn note_overflow(
        &self,
        reason: crate::watcher_filter::RescanReason,
        prefixes: Vec<WatcherOverflowPrefix>,
    ) -> bool {
        let mut recovery = self
            .loss_recovery
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        recovery.loss_seq = recovery.loss_seq.saturating_add(1);
        self.overflows_total.fetch_add(1, Ordering::Relaxed);
        if let Some(journal) = self.bash_changes.get() {
            journal.gap();
        }
        *self
            .last_overflow_prefixes
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = prefixes;

        if recovery.rescan_state == WATCHER_RESCAN_IDLE {
            return false;
        }
        recovery.rescan_again_reason = Some(reason);
        recovery.rescan_state = WATCHER_RESCAN_RERUN;
        self.overflows_during_rescan.fetch_add(1, Ordering::Relaxed);
        self.checkout_watcher_gap_pending
            .store(true, Ordering::Release);
        true
    }

    #[doc(hidden)]
    pub fn start_rescan(&self) {
        let mut recovery = self
            .loss_recovery
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if recovery.rescan_state == WATCHER_RESCAN_IDLE {
            recovery.rescan_state = WATCHER_RESCAN_RUNNING;
        }
    }

    #[doc(hidden)]
    pub fn finish_rescan_walk(&self) -> Option<crate::watcher_filter::RescanReason> {
        let mut recovery = self
            .loss_recovery
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if recovery.rescan_state == WATCHER_RESCAN_RERUN {
            recovery.rescan_state = WATCHER_RESCAN_RUNNING;
            return Some(
                recovery
                    .rescan_again_reason
                    .unwrap_or(crate::watcher_filter::RescanReason::Unknown),
            );
        }
        if recovery.rescan_state == WATCHER_RESCAN_RUNNING {
            recovery.recovered_through_seq = recovery.covers_seq;
            recovery.rescan_state = WATCHER_RESCAN_IDLE;
        }
        None
    }

    #[doc(hidden)]
    pub fn abandon_rescan_walk(&self) {
        let mut recovery = self
            .loss_recovery
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Leave the loss sequence uncovered. The next overflow can admit a new
        // scan instead of deferring behind this abandoned attempt forever.
        recovery.rescan_state = WATCHER_RESCAN_IDLE;
        recovery.rescan_again_reason = None;
    }

    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn rescan_in_progress(&self) -> bool {
        self.loss_recovery
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .rescan_state
            != WATCHER_RESCAN_IDLE
    }

    pub(crate) fn set_observed_exclusion_prefixes(&self, prefixes: Vec<WatcherOverflowPrefix>) {
        *self
            .observed_exclusion_prefixes
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = prefixes;
    }

    pub(crate) fn observed_exclusion_prefixes(&self) -> Vec<WatcherOverflowPrefix> {
        self.observed_exclusion_prefixes
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    // Windows cannot install these paths in ReadDirectoryChangesW, so its
    // backend records an empty list while still publishing the matcher
    // generation that its root handle setup observed.
    pub(crate) fn set_backend_exclusions(
        &self,
        matcher_generation: u64,
        paths: Vec<PathBuf>,
        candidates_dropped: Vec<PathBuf>,
    ) {
        *self
            .backend_exclusions
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = WatcherBackendExclusions {
            matcher_generation,
            paths,
            candidates_dropped,
            queue_depth: None,
        };
    }

    #[cfg(any(
        target_os = "macos",
        target_os = "linux",
        test,
        feature = "test-support"
    ))]
    #[doc(hidden)]
    pub fn set_exclusion_planning(&self, snapshot: WatcherExclusionPlanningSnapshot) {
        *self
            .exclusion_planning
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(snapshot);
    }

    #[doc(hidden)]
    pub fn backend_exclusions(&self) -> WatcherBackendExclusions {
        self.backend_exclusions
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    #[doc(hidden)]
    pub fn begin_rescan(
        &self,
        reason: crate::watcher_filter::RescanReason,
    ) -> WatcherRescanInterval {
        let mut recovery = self
            .loss_recovery
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        recovery.loss_seq = recovery.loss_seq.saturating_add(1);
        recovery.covers_seq = recovery.loss_seq;
        // Metric bookkeeping does not own a drain walk. Only start_rescan
        // enters the lifecycle that can retain overflows for a follow-up pass.
        match reason {
            crate::watcher_filter::RescanReason::BufferOverflow => {
                &self.rescans_buffer_overflow_total
            }
            crate::watcher_filter::RescanReason::KernelDropped => {
                &self.rescans_kernel_dropped_total
            }
            crate::watcher_filter::RescanReason::UserDropped => &self.rescans_user_dropped_total,
            crate::watcher_filter::RescanReason::Unknown => &self.rescans_unknown_total,
        }
        .fetch_add(1, Ordering::Relaxed);

        let raw_events = self.raw_events_since_last_rescan.swap(0, Ordering::Relaxed);
        self.invalidating_events_since_last_rescan
            .swap(0, Ordering::Relaxed);
        self.paths_after_gitignore_since_last_rescan
            .swap(0, Ordering::Relaxed);
        self.paths_dispatched_since_last_rescan
            .swap(0, Ordering::Relaxed);
        WatcherRescanInterval { raw_events }
    }

    #[doc(hidden)]
    pub fn finish_rescan(&self, cost_ms: u64, rss_delta_bytes: Option<i64>) {
        self.last_rescan_cost_ms.store(cost_ms, Ordering::Relaxed);
        if let Some(delta) = rss_delta_bytes {
            self.last_rescan_rss_delta_bytes
                .store(delta, Ordering::Relaxed);
            self.last_rescan_rss_delta_known
                .store(true, Ordering::Relaxed);
        } else {
            self.last_rescan_rss_delta_known
                .store(false, Ordering::Relaxed);
        }
        let at_ms = SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
            .min(u64::MAX as u128) as u64;
        self.last_rescan_at_ms.store(at_ms, Ordering::Release);
    }

    #[doc(hidden)]
    pub fn snapshot(&self) -> WatcherCountersSnapshot {
        let recovery = self
            .loss_recovery
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let last_rescan_at_ms = self.last_rescan_at_ms.load(Ordering::Acquire);
        WatcherCountersSnapshot {
            exclusion_planning: self
                .exclusion_planning
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
            fsevents_stream_creations_total: self
                .fsevents_stream_creations_total
                .load(Ordering::Relaxed),
            raw_events_total: self.raw_events_total.load(Ordering::Relaxed),
            raw_events_since_last_rescan: self.raw_events_since_last_rescan.load(Ordering::Relaxed),
            invalidating_events_total: self.invalidating_events_total.load(Ordering::Relaxed),
            invalidating_events_since_last_rescan: self
                .invalidating_events_since_last_rescan
                .load(Ordering::Relaxed),
            intake: self.intake_totals(),
            paths_after_gitignore_total: self.paths_after_gitignore_total.load(Ordering::Relaxed),
            paths_after_gitignore_since_last_rescan: self
                .paths_after_gitignore_since_last_rescan
                .load(Ordering::Relaxed),
            paths_dispatched_total: self.paths_dispatched_total.load(Ordering::Relaxed),
            directory_arrivals_total: self.directory_arrivals_total.load(Ordering::Relaxed),
            directory_subtree_walks_total: self
                .directory_subtree_walks_total
                .load(Ordering::Relaxed),
            directory_empty_total: self.directory_empty_total.load(Ordering::Relaxed),
            directory_walk_fallbacks_total: self
                .directory_walk_fallbacks_total
                .load(Ordering::Relaxed),
            paths_dispatched_since_last_rescan: self
                .paths_dispatched_since_last_rescan
                .load(Ordering::Relaxed),
            overflows_total: self.overflows_total.load(Ordering::Relaxed),
            loss_unrecovered: recovery.loss_seq > recovery.recovered_through_seq
                || recovery.rescan_state != WATCHER_RESCAN_IDLE,
            watch_lost_races_total: self.watch_lost_races_total.load(Ordering::Relaxed),
            overflows_during_rescan: self.overflows_during_rescan.load(Ordering::Relaxed),
            last_overflow_prefixes: self
                .last_overflow_prefixes
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
            rescans_buffer_overflow_total: self
                .rescans_buffer_overflow_total
                .load(Ordering::Relaxed),
            rescans_kernel_dropped_total: self.rescans_kernel_dropped_total.load(Ordering::Relaxed),
            rescans_user_dropped_total: self.rescans_user_dropped_total.load(Ordering::Relaxed),
            rescans_unknown_total: self.rescans_unknown_total.load(Ordering::Relaxed),
            last_rescan_at_ms: (last_rescan_at_ms != 0).then_some(last_rescan_at_ms),
            last_rescan_cost_ms: (last_rescan_at_ms != 0)
                .then(|| self.last_rescan_cost_ms.load(Ordering::Relaxed)),
            last_rescan_rss_delta_bytes: (last_rescan_at_ms != 0
                && self.last_rescan_rss_delta_known.load(Ordering::Relaxed))
            .then(|| self.last_rescan_rss_delta_bytes.load(Ordering::Relaxed)),
        }
    }
}

#[cfg(test)]
mod watcher_loss_recovery_tests {
    use super::*;
    use crate::watcher_filter::RescanReason;

    #[test]
    fn watcher_loss_recovery_completed_rescan_covers_each_loss_reason() {
        for reason in [
            RescanReason::BufferOverflow,
            RescanReason::KernelDropped,
            RescanReason::UserDropped,
            RescanReason::Unknown,
        ] {
            let counters = WatcherCounters::default();
            assert!(!counters.snapshot().loss_unrecovered);
            assert!(serde_json::to_value(counters.snapshot())
                .unwrap()
                .get("loss_unrecovered")
                .is_none());
            assert!(!counters.note_overflow(reason, Vec::new()));
            assert!(counters.snapshot().loss_unrecovered);
            assert_eq!(
                serde_json::to_value(counters.snapshot()).unwrap()["loss_unrecovered"],
                true
            );
            counters.start_rescan();
            counters.begin_rescan(reason);
            counters.finish_rescan(0, None);
            assert!(
                counters.snapshot().loss_unrecovered,
                "metrics alone do not acknowledge recovery"
            );
            assert_eq!(counters.finish_rescan_walk(), None);
            assert!(!counters.snapshot().loss_unrecovered);
            assert_eq!(counters.snapshot().overflows_total, 1);
        }
    }

    #[test]
    fn watcher_loss_recovery_overflow_during_rescan_needs_completed_followup() {
        let counters = WatcherCounters::default();
        counters.note_overflow(RescanReason::UserDropped, Vec::new());
        counters.start_rescan();
        counters.begin_rescan(RescanReason::UserDropped);
        assert!(counters.note_overflow(RescanReason::KernelDropped, Vec::new()));
        counters.finish_rescan(0, None);
        assert_eq!(
            counters.finish_rescan_walk(),
            Some(RescanReason::KernelDropped)
        );
        assert!(
            counters.snapshot().loss_unrecovered,
            "a rerun must not acknowledge the first pass"
        );
        counters.begin_rescan(RescanReason::KernelDropped);
        assert!(counters.snapshot().loss_unrecovered);
        counters.finish_rescan(0, None);
        assert_eq!(counters.finish_rescan_walk(), None);
        assert!(!counters.snapshot().loss_unrecovered);
        // A later loss must not inherit the previous pass's recovery, even
        // when both happen within the same millisecond.
        assert!(!counters.note_overflow(RescanReason::BufferOverflow, Vec::new()));
        assert!(counters.snapshot().loss_unrecovered);
    }

    #[test]
    fn watcher_loss_recovery_pending_rescan_without_overflow_stays_actionable() {
        let counters = WatcherCounters::default();
        counters.start_rescan();
        assert!(counters.snapshot().loss_unrecovered);
        counters.begin_rescan(RescanReason::UserDropped);
        counters.finish_rescan(1, None);
        assert!(counters.snapshot().loss_unrecovered);
        assert_eq!(counters.finish_rescan_walk(), None);
        assert!(!counters.snapshot().loss_unrecovered);
        assert_eq!(counters.snapshot().rescans_user_dropped_total, 1);
        assert_eq!(counters.snapshot().overflows_total, 0);
    }

    #[test]
    fn watcher_loss_recovery_metric_rescan_does_not_coalesce_next_overflow() {
        let counters = WatcherCounters::default();
        for _ in 0..2 {
            assert!(!counters.note_overflow(RescanReason::UserDropped, Vec::new()));
            counters.begin_rescan(RescanReason::UserDropped);
            counters.finish_rescan(0, None);
            assert!(!counters.rescan_in_progress());
        }
        assert_eq!(counters.snapshot().overflows_total, 2);
        assert_eq!(counters.snapshot().overflows_during_rescan, 0);
    }
}

static WATCHER_COUNTERS_BY_ROOT: std::sync::OnceLock<
    Mutex<BTreeMap<PathBuf, Arc<WatcherCounters>>>,
> = std::sync::OnceLock::new();

#[doc(hidden)]
pub fn watcher_counters_for_root(root: &Path) -> Arc<WatcherCounters> {
    let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let registry = WATCHER_COUNTERS_BY_ROOT.get_or_init(|| Mutex::new(BTreeMap::new()));
    let mut registry = registry
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(counters) = registry.get(&root) {
        return Arc::clone(counters);
    }
    let counters = Arc::new(WatcherCounters::default());
    registry.insert(root, Arc::clone(&counters));
    counters
}
