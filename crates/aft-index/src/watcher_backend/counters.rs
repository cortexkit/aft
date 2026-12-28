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
    /// Counts all user-space losses, including AFT's own full queues, not just macOS drops.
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
    /// Events were lost, and the filter asks for the recovery once their burst
    /// has ended. Kept when its thread stops before it could ask.
    burst_reason: Option<crate::watcher_filter::RescanReason>,
}

#[derive(Debug, Default)]
#[doc(hidden)]
pub struct WatcherCounters {
    /// OS watches on this root that are attached now.
    live_watches: AtomicUsize,
    registry_root: Option<PathBuf>,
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
    pub(super) reporting: super::reporting::Reporting,
    overflow_ignore_evidence: AtomicU8,
    /// Legacy rescan work coalesces repeated drops, but a newly installed views
    /// snapshot must still learn that delivery was lost during that work.
    pub(crate) checkout_watcher_gap_pending: AtomicBool,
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
    /// Filter threads of this root in the middle of a burst that lost events.
    loss_bursts: AtomicUsize,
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
    ) -> u64 {
        let mut wakes = self.matcher_wakes.lock().unwrap();
        wakes.retain(|wake| wake.sender.strong_count() != 0);
        wakes.push(MatcherWake {
            generation: Arc::downgrade(generation),
            sender: Arc::downgrade(sender),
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
            || self.loss_burst_open()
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
    pub fn watched(&self) -> bool {
        self.live_watches.load(Ordering::SeqCst) > 0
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

    /// A cheap stamp for work derived from the files and markers under a root.
    #[doc(hidden)]
    pub fn file_observation_stamp(&self) -> (u64, u64) {
        (
            self.invalidating_events_total.load(Ordering::Relaxed),
            self.overflows_total.load(Ordering::Relaxed),
        )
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

    /// Events were lost and more are arriving. Until [`Self::end_loss_burst`],
    /// queries must not take their answers for complete.
    #[doc(hidden)]
    pub fn begin_loss_burst(&self) {
        self.loss_bursts.fetch_add(1, Ordering::AcqRel);
    }

    /// The burst ended. `asked` says whether its recovery was asked for.
    #[doc(hidden)]
    pub fn end_loss_burst(&self, asked: bool) {
        if asked {
            self.loss_recovery
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .burst_reason = None;
        }
        self.loss_bursts.fetch_sub(1, Ordering::AcqRel);
    }

    #[doc(hidden)]
    pub fn loss_burst_open(&self) -> bool {
        self.loss_bursts.load(Ordering::Acquire) > 0
    }

    /// [`Self::note_overflow`] for a loss whose recovery the filter asks for
    /// when the burst has ended. A recovery that runs now does not cover it
    /// and need not run again either.
    pub(crate) fn note_loss_in_burst(
        &self,
        reason: crate::watcher_filter::RescanReason,
        prefixes: Vec<WatcherOverflowPrefix>,
    ) -> bool {
        let mut recovery = self.count_loss(prefixes);
        recovery.burst_reason = Some(reason);
        let during_rescan = recovery.rescan_state != WATCHER_RESCAN_IDLE;
        if during_rescan {
            self.overflows_during_rescan.fetch_add(1, Ordering::Relaxed);
        }
        during_rescan
    }

    #[doc(hidden)]
    pub fn note_overflow(
        &self,
        reason: crate::watcher_filter::RescanReason,
        prefixes: Vec<WatcherOverflowPrefix>,
    ) -> bool {
        let mut recovery = self.count_loss(prefixes);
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

    fn count_loss(
        &self,
        prefixes: Vec<WatcherOverflowPrefix>,
    ) -> std::sync::MutexGuard<'_, WatcherLossRecovery> {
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
        recovery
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
    pub fn abandon_rescan_walk(&self) -> Option<crate::watcher_filter::RescanReason> {
        let mut recovery = self
            .loss_recovery
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Leave the loss sequence uncovered. The next overflow can admit a new
        // scan instead of deferring behind this abandoned attempt forever.
        let burst = recovery.burst_reason.take();
        let deferred = recovery.rescan_again_reason.take().or(burst);
        let rerun = recovery.rescan_state == WATCHER_RESCAN_RERUN || burst.is_some();
        recovery.rescan_state = WATCHER_RESCAN_IDLE;
        rerun.then_some(deferred.unwrap_or(crate::watcher_filter::RescanReason::Unknown))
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
        let before = std::mem::replace(
            &mut *self
                .backend_exclusions
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            WatcherBackendExclusions {
                matcher_generation,
                paths,
                candidates_dropped,
                queue_depth: None,
            },
        );
        if before.matcher_generation != matcher_generation {
            // A folder that is watched only now may have changed since the
            // rules stopped leaving it out.
            self.note_reporting_break();
        }
    }

    /// Free the folder lists of a watcher that has stopped. The generation of
    /// the rules it last read stays, so the next watcher's first plan still
    /// tells whether the rules changed in between.
    #[doc(hidden)]
    pub fn release_exclusion_paths(&self) {
        let mut exclusions = self
            .backend_exclusions
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        exclusions.paths = Vec::new();
        exclusions.candidates_dropped = Vec::new();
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
            crate::watcher_filter::RescanReason::UserDropped
            | crate::watcher_filter::RescanReason::NativeMailboxFull
            | crate::watcher_filter::RescanReason::RawInboxFull => &self.rescans_user_dropped_total,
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
            RescanReason::NativeMailboxFull,
            RescanReason::RawInboxFull,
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
    fn watcher_loss_recovery_user_drop_counter_includes_local_queues() {
        let counters = WatcherCounters::default();
        for reason in [
            RescanReason::UserDropped,
            RescanReason::NativeMailboxFull,
            RescanReason::RawInboxFull,
        ] {
            counters.begin_rescan(reason);
        }
        assert_eq!(counters.snapshot().rescans_user_dropped_total, 3);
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

#[cfg(test)]
mod root_counter_registry_tests {
    use super::*;

    #[test]
    fn memory_retention_watcher_registry_removes_the_last_owners_entry() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let watcher = watcher_counters_for_root(&root);
        let observer = watcher_counters_for_root(&root);
        assert!(Arc::ptr_eq(&watcher, &observer));
        let weak = Arc::downgrade(&observer);

        drop(watcher);
        assert!(Arc::ptr_eq(&watcher_counters_for_root(&root), &observer));

        drop(observer);
        assert!(
            weak.upgrade().is_none(),
            "the registry still owns the counters"
        );
        assert!(!WATCHER_COUNTERS_BY_ROOT
            .get()
            .unwrap()
            .lock()
            .unwrap()
            .contains_key(&root));
        assert!(!std::ptr::eq(
            watcher_counters_for_root(&root).as_ref(),
            weak.as_ptr()
        ));
    }
}

static WATCHER_COUNTERS_BY_ROOT: std::sync::OnceLock<
    Mutex<BTreeMap<PathBuf, std::sync::Weak<WatcherCounters>>>,
> = std::sync::OnceLock::new();

impl Drop for WatcherCounters {
    fn drop(&mut self) {
        let Some(root) = &self.registry_root else {
            return;
        };
        let mut registry = WATCHER_COUNTERS_BY_ROOT
            .get()
            .expect("registered counters have a registry")
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // A new watcher may have registered after our last Arc was dropped.
        if registry
            .get(root)
            .is_some_and(|entry| std::ptr::eq(entry.as_ptr(), self))
        {
            registry.remove(root);
        }
    }
}

/// Counts one attached OS watch on a root for as long as it is held. The
/// watcher thread keeps it beside the watch itself, so both end together,
/// also when the backend fails.
#[doc(hidden)]
pub struct LiveWatch(Arc<WatcherCounters>);

impl LiveWatch {
    #[doc(hidden)]
    pub fn new(counters: Arc<WatcherCounters>) -> Self {
        counters.live_watches.fetch_add(1, Ordering::SeqCst);
        Self(counters)
    }
}

impl Drop for LiveWatch {
    fn drop(&mut self) {
        self.0.live_watches.fetch_sub(1, Ordering::SeqCst);
    }
}

#[doc(hidden)]
pub fn watcher_counters_for_root(root: &Path) -> Arc<WatcherCounters> {
    let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let registry = WATCHER_COUNTERS_BY_ROOT.get_or_init(|| Mutex::new(BTreeMap::new()));
    let mut registry = registry
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(counters) = registry.get(&root).and_then(std::sync::Weak::upgrade) {
        return counters;
    }
    let mut counters = WatcherCounters::default();
    counters.registry_root = Some(root.clone());
    let counters = Arc::new(counters);
    registry.insert(root, Arc::downgrade(&counters));
    counters
}
