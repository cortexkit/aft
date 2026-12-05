//! Dispatch-path metrics and health-report helpers for the subc transport loop.
//!
//! Root rows omit optional zero counters, false activity flags, nulls and empty
//! collections; an absent optional counter means zero. Identity, readiness,
//! actor_count and bash running/pending_completions remain explicit for health
//! consumers, as do non-default values, failures and false readiness flags.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use super::{
    json, Arc, AtomicBool, AtomicU64, AtomicUsize, BgSubsBySession, Duration, Executor, Frame,
    HashMap, HealthReport, HealthStatus, Instant, Ordering, PendingBind, ProjectRootId,
    RootHealthSnapshot, RouteChannel, StdMutex, Value, DISPATCH_PATH_BIND_WARN_AFTER,
    WRITER_QUEUE_CAPACITY,
};
use crate::context::{App, AppContext, ArtifactEvictionBlocker};
use crate::executor::BindBlockerSnapshot;

#[path = "health/allocator.rs"]
mod allocator;
use allocator::CachedAllocatorObservation;
#[path = "health/contention.rs"]
pub(super) mod contention;
#[cfg(any(test, feature = "test-hooks"))]
pub use contention::EXECUTOR_SCHEDULER_CONTENTION_DETAIL;
use contention::{root_health_rollup_state, scheduler_contention_degraded, RootContention};
#[path = "health/demand.rs"]
pub(super) mod demand;
pub(super) mod dependencies;
pub(super) mod index_planes;
use index_planes::data_store_failure_reason;
mod indexing_progress;
use indexing_progress::indexing_detail;
#[path = "health/legacy_root.rs"]
mod legacy_root;
#[path = "health/reply_tracking.rs"]
mod reply_tracking;
#[path = "health/rollup_timing.rs"]
mod rollup_timing;
mod root_evidence;
mod storage_disk;
pub use reply_tracking::bash_watch_warning_wait_ms;
use reply_tracking::UnansweredTool;
use rollup_timing::RollupStepTimer;
use root_evidence::{
    health_failure_evidence, health_failure_field, health_nondefault, root_findings_evidence,
};

/// Why the idle reaper kept an existing, unbound root that is past its idle
/// TTL. Deleted roots are counted separately in the census's `blockers`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnboundRetention {
    BashWaits,
    MaintenancePending,
    MaintenanceQueued,
    PendingBind,
    ActorBusy,
    Artifact(ArtifactEvictionBlocker),
    ArtifactEvictionFailed,
}

const UNBOUND_RETENTION_KINDS: usize = 13;

const UNBOUND_RETENTION_LABELS: [&str; UNBOUND_RETENTION_KINDS] = [
    "bash_waits",
    "maintenance_pending",
    "maintenance_queued",
    "pending_binds",
    "actor_busy",
    "standing_root",
    "build_in_flight",
    "semantic_refresh",
    "inspect_tier2",
    "bash_running",
    "pending_reconciliation",
    "artifact_eviction_failed",
    "lock_contended",
];

impl UnboundRetention {
    fn index(self) -> usize {
        match self {
            Self::BashWaits => 0,
            Self::MaintenancePending => 1,
            Self::MaintenanceQueued => 2,
            Self::PendingBind => 3,
            Self::ActorBusy => 4,
            Self::Artifact(ArtifactEvictionBlocker::StandingRoot) => 5,
            Self::Artifact(ArtifactEvictionBlocker::BuildInFlight) => 6,
            Self::Artifact(ArtifactEvictionBlocker::SemanticRefresh) => 7,
            Self::Artifact(ArtifactEvictionBlocker::InspectTier2) => 8,
            Self::Artifact(ArtifactEvictionBlocker::BashRunning) => 9,
            Self::Artifact(ArtifactEvictionBlocker::PendingReconciliation) => 10,
            Self::ArtifactEvictionFailed => 11,
            Self::Artifact(ArtifactEvictionBlocker::LockContended) => 12,
        }
    }

    pub(super) fn label(self) -> &'static str {
        UNBOUND_RETENTION_LABELS[self.index()]
    }
}

#[derive(Clone, Copy, Debug)]
pub enum DeletedTaskRetention {
    KillInFlight,
    KillBackoff,
    RegistryBusy,
}

const DELETED_TASK_RETENTION_LABELS: [&str; 3] = [
    "task_kill_in_flight",
    "task_kill_backoff",
    "task_registry_busy",
];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReapBlockerCensus {
    pub(super) deleted_retained: usize,
    pub(super) absence_unconfirmed: usize,
    pub(super) bound_routes: usize,
    pub(super) unbound_quiesced: usize,
    pub(super) bash_waits: usize,
    pub(super) maintenance_pending: usize,
    pub(super) maintenance_queued: usize,
    pub(super) pending_binds: usize,
    pub(super) actor_busy: usize,
    pub(super) actor_state_busy: usize,
    pub(super) artifact_eviction_blocked: usize,
    pub(super) artifact_eviction_failed: usize,
    deleted_task_blockers: [usize; 3],
    /// Existing roots with no bound route that are past their idle TTL but
    /// were not evicted, counted once each under the reason in
    /// `unbound_blockers`.
    pub(super) unbound_retained: usize,
    pub(super) unbound_blockers: [usize; UNBOUND_RETENTION_KINDS],
}

impl ReapBlockerCensus {
    pub fn note_deleted_task_retained(&mut self, reason: DeletedTaskRetention) {
        self.deleted_retained += 1;
        self.artifact_eviction_blocked += 1;
        self.deleted_task_blockers[reason as usize] += 1;
    }

    pub fn note_unbound_retained(&mut self, reason: UnboundRetention) {
        self.unbound_retained += 1;
        self.unbound_blockers[reason.index()] += 1;
    }

    pub fn unbound_histogram(&self) -> String {
        UNBOUND_RETENTION_LABELS
            .iter()
            .zip(self.unbound_blockers.iter())
            .map(|(label, count)| format!("{label}={count}"))
            .collect::<Vec<_>>()
            .join(",")
    }
    pub(super) fn blocker_histogram(&self) -> String {
        format!(
            "absence_unconfirmed={},bound_routes={},unbound_quiesced={},bash_waits={},maintenance_pending={},maintenance_queued={},pending_binds={},actor_busy={},actor_state_busy={},artifact_eviction_blocked={},artifact_eviction_failed={},task_kill_in_flight={},task_kill_backoff={},task_registry_busy={}",
            self.absence_unconfirmed,
            self.bound_routes,
            self.unbound_quiesced,
            self.bash_waits,
            self.maintenance_pending,
            self.maintenance_queued,
            self.pending_binds,
            self.actor_busy,
            self.actor_state_busy,
            self.artifact_eviction_blocked,
            self.artifact_eviction_failed,
            self.deleted_task_blockers[0],
            self.deleted_task_blockers[1],
            self.deleted_task_blockers[2],
        )
    }
}

struct ReapMetrics {
    last_sweep_ms: AtomicU64,
    /// Rendered `<retained>;<blockers>` of the last sweep, so the retained-roots
    /// log line is emitted on change only. Sweeps run several times a second
    /// during route churn and an unchanged census wrote ~2,000 identical lines
    /// per hour before this.
    last_retained_summary: StdMutex<String>,
    deleted_retained: AtomicUsize,
    absence_unconfirmed: AtomicUsize,
    bound_routes: AtomicUsize,
    unbound_quiesced: AtomicUsize,
    bash_waits: AtomicUsize,
    maintenance_pending: AtomicUsize,
    maintenance_queued: AtomicUsize,
    pending_binds: AtomicUsize,
    actor_busy: AtomicUsize,
    actor_state_busy: AtomicUsize,
    artifact_eviction_blocked: AtomicUsize,
    artifact_eviction_failed: AtomicUsize,
    deleted_task_blockers: [AtomicUsize; 3],
    unbound_retained: AtomicUsize,
    unbound_blockers: [AtomicUsize; UNBOUND_RETENTION_KINDS],
}

impl ReapMetrics {
    fn new() -> Self {
        Self {
            last_sweep_ms: AtomicU64::new(0),
            last_retained_summary: StdMutex::new(String::new()),
            deleted_retained: AtomicUsize::new(0),
            absence_unconfirmed: AtomicUsize::new(0),
            bound_routes: AtomicUsize::new(0),
            unbound_quiesced: AtomicUsize::new(0),
            bash_waits: AtomicUsize::new(0),
            maintenance_pending: AtomicUsize::new(0),
            maintenance_queued: AtomicUsize::new(0),
            pending_binds: AtomicUsize::new(0),
            actor_busy: AtomicUsize::new(0),
            actor_state_busy: AtomicUsize::new(0),
            artifact_eviction_blocked: AtomicUsize::new(0),
            artifact_eviction_failed: AtomicUsize::new(0),
            deleted_task_blockers: std::array::from_fn(|_| AtomicUsize::new(0)),
            unbound_retained: AtomicUsize::new(0),
            unbound_blockers: std::array::from_fn(|_| AtomicUsize::new(0)),
        }
    }

    /// Stores the census; returns whether its retained-roots summary differs
    /// from the previous sweep's.
    fn record(&self, now_ms: u64, census: ReapBlockerCensus) -> bool {
        self.last_sweep_ms.store(now_ms, Ordering::Relaxed);
        let summary = format!(
            "{};{};{};{}",
            census.deleted_retained,
            census.blocker_histogram(),
            census.unbound_retained,
            census.unbound_histogram()
        );
        let changed = {
            let mut last = self
                .last_retained_summary
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let changed = *last != summary;
            *last = summary;
            changed
        };
        self.deleted_retained
            .store(census.deleted_retained, Ordering::Relaxed);
        self.absence_unconfirmed
            .store(census.absence_unconfirmed, Ordering::Relaxed);
        self.bound_routes
            .store(census.bound_routes, Ordering::Relaxed);
        self.unbound_quiesced
            .store(census.unbound_quiesced, Ordering::Relaxed);
        self.bash_waits.store(census.bash_waits, Ordering::Relaxed);
        self.maintenance_pending
            .store(census.maintenance_pending, Ordering::Relaxed);
        self.maintenance_queued
            .store(census.maintenance_queued, Ordering::Relaxed);
        self.pending_binds
            .store(census.pending_binds, Ordering::Relaxed);
        self.actor_busy.store(census.actor_busy, Ordering::Relaxed);
        self.actor_state_busy
            .store(census.actor_state_busy, Ordering::Relaxed);
        self.artifact_eviction_blocked
            .store(census.artifact_eviction_blocked, Ordering::Relaxed);
        self.artifact_eviction_failed
            .store(census.artifact_eviction_failed, Ordering::Relaxed);
        for (slot, count) in self
            .deleted_task_blockers
            .iter()
            .zip(census.deleted_task_blockers)
        {
            slot.store(count, Ordering::Relaxed);
        }
        self.unbound_retained
            .store(census.unbound_retained, Ordering::Relaxed);
        for (slot, count) in self
            .unbound_blockers
            .iter()
            .zip(census.unbound_blockers.iter())
        {
            slot.store(*count, Ordering::Relaxed);
        }
        changed
    }

    fn snapshot(&self) -> Value {
        let deleted_task_blockers = DELETED_TASK_RETENTION_LABELS
            .iter()
            .zip(self.deleted_task_blockers.iter())
            .map(|(label, count)| ((*label).to_string(), json!(count.load(Ordering::Relaxed))))
            .collect::<serde_json::Map<_, _>>();
        let unbound_blockers = UNBOUND_RETENTION_LABELS
            .iter()
            .zip(self.unbound_blockers.iter())
            .map(|(label, count)| ((*label).to_string(), json!(count.load(Ordering::Relaxed))))
            .collect::<serde_json::Map<_, _>>();
        json!({
            "deleted_retained": self.deleted_retained.load(Ordering::Relaxed),
            "deleted_task_blockers": deleted_task_blockers,
            "blockers": {
                "absence_unconfirmed": self.absence_unconfirmed.load(Ordering::Relaxed),
                "bound_routes": self.bound_routes.load(Ordering::Relaxed),
                "unbound_quiesced": self.unbound_quiesced.load(Ordering::Relaxed),
                "bash_waits": self.bash_waits.load(Ordering::Relaxed),
                "maintenance_pending": self.maintenance_pending.load(Ordering::Relaxed),
                "maintenance_queued": self.maintenance_queued.load(Ordering::Relaxed),
                "pending_binds": self.pending_binds.load(Ordering::Relaxed),
                "actor_busy": self.actor_busy.load(Ordering::Relaxed),
                "actor_state_busy": self.actor_state_busy.load(Ordering::Relaxed),
                "artifact_eviction_blocked": self.artifact_eviction_blocked.load(Ordering::Relaxed),
                "artifact_eviction_failed": self.artifact_eviction_failed.load(Ordering::Relaxed),
            },
            "unbound_retained": self.unbound_retained.load(Ordering::Relaxed),
            "unbound_blockers": unbound_blockers,
            "last_sweep_ms": self.last_sweep_ms.load(Ordering::Relaxed),
        })
    }
}

pub const BG_OBSERVABILITY_INTERVAL: Duration = Duration::from_secs(60);
const STUCK_PENDING_WATCH_AGE: Duration = Duration::from_secs(10 * 60);
const STUCK_PENDING_WATCH_SCAN_INTERVAL: Duration = Duration::from_secs(60);
const STUCK_PENDING_WATCH_LOG_INTERVAL: Duration = Duration::from_secs(10 * 60);
const INTERACTIVE_OCCUPANCY_WARN_AFTER: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BgEventKind {
    ArmHit,
    ArmMiss,
    NudgeEnqueued,
    SubscriptionInstalled,
    SubscriptionEnded,
}

impl BgEventKind {
    fn index(self) -> usize {
        match self {
            Self::ArmHit => 0,
            Self::ArmMiss => 1,
            Self::NudgeEnqueued => 2,
            Self::SubscriptionInstalled => 3,
            Self::SubscriptionEnded => 4,
        }
    }
}

const BG_EVENT_RATE_BUCKETS: usize = 60;

#[derive(Clone, Copy, Default)]
struct BgEventRateBucket {
    second: u64,
    counts: [u64; 5],
}

/// Fixed-size rolling counters keep 60-second wake metrics live without
/// traversing the per-root observability map on every probe.
struct BgEventRates {
    origin: Instant,
    buckets: StdMutex<[BgEventRateBucket; BG_EVENT_RATE_BUCKETS]>,
}

impl BgEventRates {
    fn new() -> Self {
        Self {
            origin: Instant::now(),
            buckets: StdMutex::new([BgEventRateBucket::default(); BG_EVENT_RATE_BUCKETS]),
        }
    }

    fn second_at(&self, now: Instant) -> u64 {
        now.saturating_duration_since(self.origin).as_secs()
    }

    fn record(&self, kind: BgEventKind, now: Instant) {
        let second = self.second_at(now);
        let Ok(mut buckets) = self.buckets.lock() else {
            return;
        };
        let bucket = &mut buckets[(second as usize) % BG_EVENT_RATE_BUCKETS];
        if bucket.second != second {
            *bucket = BgEventRateBucket {
                second,
                counts: [0; 5],
            };
        }
        bucket.counts[kind.index()] = bucket.counts[kind.index()].saturating_add(1);
    }

    fn count_60s(&self, kind: BgEventKind) -> u64 {
        let second = self.second_at(Instant::now());
        let Ok(buckets) = self.buckets.try_lock() else {
            return 0;
        };
        buckets
            .iter()
            .filter(|bucket| second.saturating_sub(bucket.second) < 60)
            .map(|bucket| bucket.counts[kind.index()])
            .fold(0u64, u64::saturating_add)
    }
}

#[derive(Debug, PartialEq, Eq, Hash)]
pub struct BgEventKey {
    root: ProjectRootId,
    pub session: String,
    kind: BgEventKind,
}

pub struct BgEventRecord {
    window_start: Instant,
    event_count: u64,
    suppressed: u64,
}

#[cfg(any(test, feature = "test-hooks"))]
thread_local! {
    static BG_OBSERVABILITY_TEST_LOGS: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

fn emit_bg_observability_info(line: String) {
    log::info!("{line}");
    #[cfg(any(test, feature = "test-hooks"))]
    BG_OBSERVABILITY_TEST_LOGS.with(|logs| logs.borrow_mut().push(line));
}

#[cfg(any(test, feature = "test-hooks"))]
pub fn take_bg_observability_logs_for_test() -> Vec<String> {
    BG_OBSERVABILITY_TEST_LOGS.with(|logs| std::mem::take(&mut *logs.borrow_mut()))
}

/// How far back the health report looks at route-bind answer latency.
pub const BIND_ACK_WINDOW: Duration = Duration::from_secs(5 * 60);
/// A bind answered slower than this counts as slow. The daemon refuses a
/// module's binds once relays pass 12 s, so a rising slow count is the early
/// warning before that happens.
const BIND_ACK_SLOW_THRESHOLD: Duration = Duration::from_secs(5);
/// Upper bound on retained samples; a restart storm is a few hundred binds.
const BIND_ACK_MAX_SAMPLES: usize = 4096;

/// Upper bounds, in milliseconds, of the bind-ack latency histogram buckets.
/// One more bucket holds everything slower than the last bound. The bounds are
/// dense around the daemon's 12 s relay limit and the 5 s slow threshold.
const BIND_ACK_BUCKET_BOUNDS_MS: [u64; 16] = [
    10, 25, 50, 100, 250, 500, 1_000, 2_000, 3_000, 5_000, 8_000, 10_000, 12_000, 20_000, 30_000,
    60_000,
];

/// Fixed-bucket latency histogram. Percentiles are reported as the upper bound
/// of the bucket the percentile falls in (the observed worst for the overflow
/// bucket), so recording costs one array increment and reporting never sorts.
#[derive(Debug, Default, Clone)]
struct LatencyHistogram {
    counts: [u64; BIND_ACK_BUCKET_BOUNDS_MS.len() + 1],
    total: u64,
}

impl LatencyHistogram {
    fn record(&mut self, latency: Duration) {
        let latency_ms = duration_millis_u64(latency);
        let bucket = BIND_ACK_BUCKET_BOUNDS_MS
            .iter()
            .position(|bound| latency_ms <= *bound)
            .unwrap_or(BIND_ACK_BUCKET_BOUNDS_MS.len());
        self.counts[bucket] = self.counts[bucket].saturating_add(1);
        self.total = self.total.saturating_add(1);
    }

    /// The bucket bound at or below which `percent` of the recorded latencies
    /// fall; `None` when nothing was recorded.
    fn percentile_ms(&self, percent: u64, worst: Duration) -> Option<u64> {
        if self.total == 0 {
            return None;
        }
        // Nearest-rank: the smallest bucket holding at least this many samples.
        let rank = (self.total.saturating_mul(percent)).div_ceil(100).max(1);
        let mut seen = 0u64;
        for (bucket, count) in self.counts.iter().enumerate() {
            seen = seen.saturating_add(*count);
            if seen >= rank {
                return Some(
                    BIND_ACK_BUCKET_BOUNDS_MS
                        .get(bucket)
                        .copied()
                        .unwrap_or_else(|| duration_millis_u64(worst)),
                );
            }
        }
        Some(duration_millis_u64(worst))
    }

    fn percentiles(&self, worst: Duration) -> Value {
        json!({
            "p50_ms": self.percentile_ms(50, worst),
            "p90_ms": self.percentile_ms(90, worst),
            "p99_ms": self.percentile_ms(99, worst),
        })
    }
}

/// Route-bind answer latencies over the last `BIND_ACK_WINDOW`, plus the
/// worst latency and a latency histogram since the process started.
#[derive(Debug, Default)]
pub struct BindAckLatencies {
    samples: std::collections::VecDeque<(Instant, Duration)>,
    worst_since_start: Duration,
    pub total: u64,
    slow_total: u64,
    since_start: LatencyHistogram,
}

impl BindAckLatencies {
    pub fn record(&mut self, now: Instant, latency: Duration) {
        self.prune(now);
        if self.samples.len() >= BIND_ACK_MAX_SAMPLES {
            self.samples.pop_front();
        }
        self.samples.push_back((now, latency));
        self.worst_since_start = self.worst_since_start.max(latency);
        self.since_start.record(latency);
        self.total = self.total.saturating_add(1);
        if latency > BIND_ACK_SLOW_THRESHOLD {
            self.slow_total = self.slow_total.saturating_add(1);
        }
    }

    fn prune(&mut self, now: Instant) {
        while self
            .samples
            .front()
            .is_some_and(|(at, _)| now.saturating_duration_since(*at) > BIND_ACK_WINDOW)
        {
            self.samples.pop_front();
        }
    }

    pub fn snapshot(&mut self, now: Instant) -> Value {
        self.prune(now);
        let slow_in_window = self
            .samples
            .iter()
            .filter(|(_, latency)| *latency > BIND_ACK_SLOW_THRESHOLD)
            .count();
        let worst_in_window_ms = self
            .samples
            .iter()
            .map(|(_, latency)| duration_millis_u64(*latency))
            .max();
        // The window's samples are already retained for the counts above, so
        // its histogram is rebuilt here from them into the same buckets.
        let mut window = LatencyHistogram::default();
        let mut worst_in_window = Duration::ZERO;
        for (_, latency) in &self.samples {
            window.record(*latency);
            worst_in_window = worst_in_window.max(*latency);
        }
        json!({
            "window_s": BIND_ACK_WINDOW.as_secs(),
            "slow_threshold_ms": duration_millis_u64(BIND_ACK_SLOW_THRESHOLD),
            "count": self.samples.len(),
            "slow_count": slow_in_window,
            "worst_ms": worst_in_window_ms,
            "worst_since_start_ms": (self.total > 0)
                .then(|| duration_millis_u64(self.worst_since_start)),
            "total": self.total,
            "slow_total": self.slow_total,
            "percentiles": window.percentiles(worst_in_window),
            "percentiles_since_start": self.since_start.percentiles(self.worst_since_start),
            "percentile_bucket_bounds_ms": BIND_ACK_BUCKET_BOUNDS_MS,
        })
    }
}

#[derive(Default)]
pub struct FrameOperation {
    corr: u64,
    op: &'static str,
    pub root: String,
    session: String,
    awaited: &'static str,
    awaited_root: String,
    holder: Option<Arc<crate::lock_diagnostics::LockDiagnostics>>,
}

pub struct DispatchPathMetrics {
    pub(super) watch_delivery: Arc<super::watch_delivery::WatchDelivery>,
    pub(super) completion_delivery: super::push::CompletionDelivery,
    pub unanswered_tools: StdMutex<HashMap<(super::RouteChannel, u64), UnansweredTool>>,
    pub origin: Instant,
    pub(super) frame_loop_last_tick_ms: AtomicU64,
    /// Zero while running; otherwise milliseconds since `origin` plus one.
    frame_loop_runtime_parked_ms_plus_one: AtomicU64,
    /// When the frame loop next promised to wake (its drain-tick timer), as
    /// milliseconds since `origin` plus one; `0` means no loop is running.
    frame_loop_wake_deadline_ms_plus_one: AtomicU64,
    /// Diagnostic context only, not another progress signal. Zero means turn
    /// work, one means select wait, and two means handling a received frame.
    frame_loop_phase: AtomicUsize,
    /// Best-effort header context; no locks are taken by the watchdog reader.
    frame_loop_frame_header: AtomicU64,
    frame_loop_frame_corr: AtomicU64,
    frame_loop_step: super::work_step::WorkStep,
    /// Kept separate from scheduler and bash-registry locks. Publishers and the
    /// watchdog use try_lock so evidence collection cannot block either thread.
    pub frame_operation: StdMutex<FrameOperation>,
    /// Stall counts published by the stall watchdog thread.
    pub(super) stall_stats: Arc<super::stall_watchdog::StallStats>,
    pub writer_queued: AtomicUsize,
    pub writer_active: AtomicBool,
    pub(super) writer_saturation_count: AtomicU64,
    root_broadcast_over_1mib_total: AtomicU64,
    pub status_push_compacted_total: AtomicU64,
    pub status_push_aggregate_limited_total: AtomicU64,
    root_broadcast_warned: StdMutex<HashMap<(ProjectRootId, &'static str), Instant>>,
    pub(super) control_completion_queued: AtomicUsize,
    pub(super) maintenance_queued: AtomicUsize,
    pub(super) bash_deferred_queued: AtomicUsize,
    pub(super) bash_poll_touch_queued: AtomicUsize,
    pub(super) deferred_bash_waits_in_flight: AtomicUsize,
    /// Bash calls whose route request is still waiting for a terminal frame.
    pub held_bash_calls: super::drain::HeldBashCalls,
    pub(super) step_order: Arc<super::step_order::StepOrder>,
    /// `bash_watch` calls a `tool.yield` can end early.
    pub(super) watch_yields: super::call_yield::WatchYields,
    /// Test-only probe that learns when a bash call reaches its foreground
    /// wait. Production never installs one; integration tests wait on its
    /// `BashForegroundWait` event instead of sleeping past the spawn job.
    pub(super) lifecycle_probe: StdMutex<Option<super::SubcTestLifecycleProbe>>,
    pub(super) reliable_push_budget_deferrals: AtomicU64,
    pub(super) maintenance_budget_deferrals: AtomicU64,
    pub(super) response_tasks_live: AtomicUsize,
    bg_subscriptions: AtomicUsize,
    bg_wake_pending: AtomicUsize,
    pub(super) bg_wake_unacked_total: AtomicUsize,
    bg_wake_rearm_total: AtomicU64,
    stuck_pending_watch_next_scan_ms: AtomicU64,
    stuck_pending_watch_scan_running: AtomicBool,
    stuck_pending_watch_logs: StdMutex<HashMap<String, Instant>>,
    pub bg_events: StdMutex<HashMap<BgEventKey, BgEventRecord>>,
    bg_event_rates: BgEventRates,
    reap: ReapMetrics,
    bind_acks: StdMutex<BindAckLatencies>,
    /// Tool calls that named no catalog preset on a route without a scope
    /// stamp (so they ran under the unscoped default), by the route's
    /// harness. Shows when the last caller starts naming one.
    presetless_tool_calls: StdMutex<BTreeMap<String, u64>>,
    /// Routes bound with a daemon scope stamp that made at least one tool
    /// call, each counted once.
    scoped_routes_with_tool_calls: AtomicU64,
    pub scope_descriptions: StdMutex<super::route_census::ScopeDescriptions>,
    pub(super) scope_background_tasks: super::scope_background_tasks::Metrics,
}

impl DispatchPathMetrics {
    pub fn new() -> Self {
        Self {
            watch_delivery: Arc::default(),
            completion_delivery: Default::default(),
            unanswered_tools: StdMutex::new(HashMap::new()),
            origin: Instant::now(),
            frame_loop_last_tick_ms: AtomicU64::new(0),
            frame_loop_runtime_parked_ms_plus_one: AtomicU64::new(0),
            frame_loop_wake_deadline_ms_plus_one: AtomicU64::new(0),
            frame_loop_phase: AtomicUsize::new(0),
            frame_loop_frame_header: AtomicU64::new(0),
            frame_loop_frame_corr: AtomicU64::new(0),
            frame_loop_step: super::work_step::WorkStep::default(),
            frame_operation: StdMutex::new(FrameOperation::default()),
            stall_stats: Arc::default(),
            writer_queued: AtomicUsize::new(0),
            writer_active: AtomicBool::new(false),
            writer_saturation_count: AtomicU64::new(0),
            root_broadcast_over_1mib_total: AtomicU64::new(0),
            status_push_compacted_total: AtomicU64::new(0),
            status_push_aggregate_limited_total: AtomicU64::new(0),
            root_broadcast_warned: StdMutex::new(HashMap::new()),
            control_completion_queued: AtomicUsize::new(0),
            maintenance_queued: AtomicUsize::new(0),
            bash_deferred_queued: AtomicUsize::new(0),
            bash_poll_touch_queued: AtomicUsize::new(0),
            deferred_bash_waits_in_flight: AtomicUsize::new(0),
            held_bash_calls: super::drain::HeldBashCalls::default(),
            step_order: Default::default(),
            watch_yields: Default::default(),
            lifecycle_probe: StdMutex::new(None),
            reliable_push_budget_deferrals: AtomicU64::new(0),
            maintenance_budget_deferrals: AtomicU64::new(0),
            response_tasks_live: AtomicUsize::new(0),
            bg_subscriptions: AtomicUsize::new(0),
            bg_wake_pending: AtomicUsize::new(0),
            bg_wake_unacked_total: AtomicUsize::new(0),
            bg_wake_rearm_total: AtomicU64::new(0),
            stuck_pending_watch_next_scan_ms: AtomicU64::new(0),
            stuck_pending_watch_scan_running: AtomicBool::new(false),
            stuck_pending_watch_logs: StdMutex::new(HashMap::new()),
            bg_events: StdMutex::new(HashMap::new()),
            bg_event_rates: BgEventRates::new(),
            reap: ReapMetrics::new(),
            bind_acks: StdMutex::new(BindAckLatencies::default()),
            presetless_tool_calls: StdMutex::new(BTreeMap::new()),
            scoped_routes_with_tool_calls: AtomicU64::new(0),
            scope_descriptions: StdMutex::new(super::route_census::ScopeDescriptions::default()),
            scope_background_tasks: Default::default(),
        }
    }

    /// A tool call on an unscoped route named no catalog preset.
    pub(super) fn record_presetless_tool_call(&self, harness: &str) {
        if let Ok(mut counts) = self.presetless_tool_calls.lock() {
            *counts.entry(harness.to_string()).or_default() += 1;
        }
    }

    /// A route bound with a scope stamp made its first tool call.
    pub(super) fn record_scoped_route_with_tool_calls(&self) {
        self.scoped_routes_with_tool_calls
            .fetch_add(1, Ordering::Relaxed);
    }

    fn tool_call_preset_snapshot(&self) -> Value {
        let by_harness = self
            .presetless_tool_calls
            .lock()
            .map(|counts| counts.clone())
            .unwrap_or_default();
        json!({
            "tool_calls_without_preset": {
                "total": by_harness.values().sum::<u64>(),
                "by_harness": by_harness,
            },
            "scoped_routes_with_tool_calls": self.scoped_routes_with_tool_calls.load(Ordering::Relaxed),
        })
    }

    /// Record how long a RouteBind took from arrival to its answer: a
    /// configure ack or error, or the deadline refusal.
    pub fn record_bind_ack(&self, latency: Duration) {
        if let Ok(mut acks) = self.bind_acks.lock() {
            acks.record(Instant::now(), latency);
        }
    }

    fn bind_ack_snapshot(&self) -> Value {
        self.bind_acks
            .lock()
            .map(|mut acks| acks.snapshot(Instant::now()))
            .unwrap_or(Value::Null)
    }

    fn now_ms(&self) -> u64 {
        duration_millis_u64(self.origin.elapsed())
    }

    /// Install on the current-thread runtime that owns the frame loop. The
    /// hooks publish only atomics, including while the OS holds the event wait.
    pub(super) fn frame_loop_runtime(self: &Arc<Self>) -> std::io::Result<tokio::runtime::Runtime> {
        let parked = Arc::clone(self);
        let unparked = Arc::clone(self);
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .on_thread_park(move || {
                parked
                    .frame_loop_runtime_parked_ms_plus_one
                    .store(parked.now_ms().saturating_add(1), Ordering::Release);
            })
            .on_thread_unpark(move || {
                unparked
                    .frame_loop_runtime_parked_ms_plus_one
                    .store(0, Ordering::Release);
            })
            .build()
    }

    pub(super) fn frame_loop_runtime_parked_for(&self) -> Option<Duration> {
        let since = self
            .frame_loop_runtime_parked_ms_plus_one
            .load(Ordering::Acquire);
        (since != 0).then(|| Duration::from_millis(self.now_ms().saturating_sub(since - 1)))
    }

    pub fn mark_frame_loop_tick(&self) {
        self.frame_loop_phase.store(0, Ordering::Relaxed);
        self.frame_loop_last_tick_ms
            .store(self.now_ms(), Ordering::Relaxed);
    }

    pub(super) fn mark_frame_loop_step(&self, entry: &'static str, command: &str, request_id: u64) {
        self.frame_loop_step
            .enter(entry, command, request_id, self.now_ms());
        self.frame_loop_phase.store(0, Ordering::Relaxed);
    }

    /// Records that the frame loop is about to park and will wake again within
    /// `within` because its drain-tick timer fires then.
    pub fn publish_frame_loop_wake_deadline(&self, within: Duration) {
        self.frame_loop_step.clear();
        self.frame_loop_phase.store(1, Ordering::Relaxed);
        let deadline = self
            .now_ms()
            .saturating_add(duration_millis_u64(within))
            .saturating_add(1);
        self.frame_loop_wake_deadline_ms_plus_one
            .store(deadline, Ordering::Relaxed);
    }

    /// Called when the frame loop exits, so a finished loop never reads as a
    /// stalled one.
    pub fn clear_frame_loop_wake_deadline(&self) {
        self.frame_loop_step.clear();
        self.frame_loop_wake_deadline_ms_plus_one
            .store(0, Ordering::Relaxed);
    }

    /// Progress means starting a new loop turn, before taking any loop-owned
    /// locks. Both received frames and idle drain-timer wakes start turns. A
    /// burst's total duration is irrelevant as long as turns keep advancing;
    /// publishing a future wake deadline alone is not progress.
    pub fn frame_loop_progress_age(&self) -> Duration {
        let last = self.frame_loop_last_tick_ms.load(Ordering::Relaxed);
        Duration::from_millis(self.now_ms().saturating_sub(last))
    }

    /// The frame loop always parks on a drain-tick timer at most one tick
    /// away, so once that promised wake time has passed the loop owes a turn.
    /// Before the loop starts and after it exits there is no deadline, and
    /// nothing is owed.
    pub fn frame_loop_has_pending_work(&self) -> bool {
        let deadline = self
            .frame_loop_wake_deadline_ms_plus_one
            .load(Ordering::Relaxed);
        deadline != 0 && self.now_ms() >= deadline
    }

    pub(super) fn mark_frame_loop_entry(&self, entry: &'static str, frame: &Frame) {
        let command = match frame.header.ty {
            super::FrameType::Ping => "ping",
            super::FrameType::Pong => "pong",
            _ => "",
        };
        self.frame_loop_step
            .enter(entry, command, frame.header.corr, self.now_ms());
    }

    pub(super) fn mark_frame_loop_command(&self, entry: &'static str, name: &str, request_id: u64) {
        self.frame_loop_step
            .enter(entry, name, request_id, self.now_ms());
    }

    pub(super) fn mark_frame_loop_tool(&self, name: &str, request_id: u64) {
        self.mark_frame_loop_command("handle_tool_call", name, request_id);
    }

    pub fn mark_frame_loop_control(&self, request: &super::ModuleControlRequest, frame: &Frame) {
        let (name, awaited) = match request {
            super::ModuleControlRequest::RouteBind { .. } => ("route_bind", "control_validation"),
            super::ModuleControlRequest::HealthCheck {} => ("health_check", "cached_health"),
        };
        self.mark_frame_loop_command("handle_control_request", name, frame.header.corr);
        if let Ok(mut operation) = self.frame_operation.try_lock() {
            operation.op = name;
            operation.awaited = awaited;
            if let super::ModuleControlRequest::RouteBind {
                identity, scope, ..
            } = request
            {
                operation.root = legacy_root::project_root(scope.as_ref(), frame);
                operation.session.clone_from(&identity.session);
            }
        }
    }

    pub(super) fn mark_frame_loop_frame(&self, frame: &Frame) {
        self.mark_frame_loop_entry("run_module_loop/handle_frame", frame);
        self.frame_loop_frame_header.store(
            (frame.header.ty as u64)
                | (u64::from(frame.header.channel) << 8)
                | (u64::from(frame.header.epoch) << 24),
            Ordering::Relaxed,
        );
        self.frame_loop_frame_corr
            .store(frame.header.corr, Ordering::Relaxed);
        if let Ok(mut operation) = self.frame_operation.try_lock() {
            *operation = FrameOperation {
                corr: frame.header.corr,
                op: match frame.header.ty {
                    super::FrameType::Request => "request",
                    super::FrameType::Response => "response",
                    super::FrameType::Ping => "ping",
                    super::FrameType::Pong => "pong",
                    super::FrameType::Error => "error",
                    super::FrameType::Cancel => "cancel",
                    super::FrameType::Goodbye => "goodbye",
                    super::FrameType::Push => "push",
                    _ => "frame",
                },
                awaited: "none",
                ..FrameOperation::default()
            };
        }
        self.frame_loop_phase.store(2, Ordering::Release);
    }

    pub(super) fn mark_frame_loop_wait(
        &self,
        awaited: &'static str,
        holder: Option<Arc<crate::lock_diagnostics::LockDiagnostics>>,
    ) {
        if let Ok(mut operation) = self.frame_operation.try_lock() {
            operation.awaited = awaited;
            operation.awaited_root.clear();
            operation.holder = holder;
        }
    }

    pub(super) fn mark_frame_loop_wait_for_root(
        &self,
        awaited: &'static str,
        root: &ProjectRootId,
        holder: Arc<crate::lock_diagnostics::LockDiagnostics>,
    ) {
        if let Ok(mut operation) = self.frame_operation.try_lock() {
            operation.awaited = awaited;
            operation.awaited_root = root.as_path().to_string_lossy().into_owned();
            operation.holder = Some(holder);
        }
    }

    pub(super) fn frame_loop_context(&self) -> String {
        let context = match self.frame_loop_phase.load(Ordering::Acquire) {
            0 => "phase=turn_work frame=none".to_string(),
            1 => "phase=select_wait frame=none".to_string(),
            _ => {
                let header = self.frame_loop_frame_header.load(Ordering::Relaxed);
                let corr = self.frame_loop_frame_corr.load(Ordering::Relaxed);
                let operation = self
                    .frame_operation
                    .try_lock()
                    .ok()
                    .filter(|op| op.corr == corr);
                let detail = operation.map_or_else(
                    || "op=unavailable awaited=diagnostic_snapshot_busy".to_string(),
                    |op| {
                        format!(
                            "op={} root={:?} session={:?} awaited={} {} awaited_root={:?}",
                            op.op,
                            op.root,
                            op.session,
                            op.awaited,
                            op.holder.as_ref().map_or_else(
                                || "holder=unknown".to_string(),
                                |holder| holder.snapshot()
                            ),
                            op.awaited_root,
                        )
                    },
                );
                format!(
                    "phase=handle_frame frame_type={} channel={} epoch={} corr={} {detail}",
                    header & 0xff,
                    (header >> 8) & 0xffff,
                    header >> 24,
                    corr,
                )
            }
        };
        format!("{context} {}", self.frame_loop_step.snapshot(self.now_ms()))
    }

    /// Returns whether the retained-roots summary changed since the last sweep.
    pub(super) fn record_reap(&self, census: ReapBlockerCensus) -> bool {
        let last_sweep_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(duration_millis_u64)
            .unwrap_or(0);
        self.reap.record(last_sweep_ms, census)
    }

    /// The last sweep's census as the health surface reports it, without the
    /// wall-clock sweep time.
    #[cfg(any(test, feature = "test-hooks"))]
    pub fn reap_census_for_test(&self) -> Value {
        let mut census = self.reap.snapshot();
        if let Some(fields) = census.as_object_mut() {
            fields.remove("last_sweep_ms");
        }
        census
    }

    pub fn record_bg_runtime(
        &self,
        subscriptions: usize,
        wake_pending: usize,
        unacked_total: usize,
    ) {
        self.bg_subscriptions
            .store(subscriptions, Ordering::Relaxed);
        self.bg_wake_pending.store(wake_pending, Ordering::Relaxed);
        self.bg_wake_unacked_total
            .store(unacked_total, Ordering::Relaxed);
    }

    #[cfg(any(test, feature = "test-hooks"))]
    pub fn bg_runtime_for_test(&self) -> (usize, usize, usize) {
        (
            self.bg_subscriptions.load(Ordering::Relaxed),
            self.bg_wake_pending.load(Ordering::Relaxed),
            self.bg_wake_unacked_total.load(Ordering::Relaxed),
        )
    }

    pub fn record_bg_wake_rearm(&self) {
        self.bg_wake_rearm_total.fetch_add(1, Ordering::Relaxed);
    }

    #[cfg(any(test, feature = "test-hooks"))]
    pub fn bg_wake_rearm_total(&self) -> u64 {
        self.bg_wake_rearm_total.load(Ordering::Relaxed)
    }

    pub(super) fn warn_stuck_pending_watches(
        self: &Arc<Self>,
        executor: &Arc<Executor>,
        subscriptions: &BgSubsBySession,
    ) {
        let now_ms = self.now_ms();
        let next_scan_ms = self
            .stuck_pending_watch_next_scan_ms
            .load(Ordering::Relaxed);
        if now_ms < next_scan_ms {
            return;
        }
        let next = now_ms.saturating_add(duration_millis_u64(STUCK_PENDING_WATCH_SCAN_INTERVAL));
        if self
            .stuck_pending_watch_next_scan_ms
            .compare_exchange(next_scan_ms, next, Ordering::Relaxed, Ordering::Relaxed)
            .is_err()
        {
            return;
        }

        self.prune_bg_event_records(subscriptions, Instant::now());
        if subscriptions.is_empty()
            || self
                .stuck_pending_watch_scan_running
                .swap(true, Ordering::Relaxed)
        {
            return;
        }
        let metrics = Arc::clone(self);
        let executor = Arc::clone(executor);
        let subscriptions = subscriptions.clone();
        // Watch rows live in the shared SQLite database. Even acquiring its
        // mutex can wait behind a disk-bound retention worker. One outstanding
        // scan suffices; never queue more scans behind a stalled database.
        tokio::task::spawn_blocking(move || {
            struct ScanFinished(Arc<DispatchPathMetrics>);
            impl Drop for ScanFinished {
                fn drop(&mut self) {
                    self.0
                        .stuck_pending_watch_scan_running
                        .store(false, Ordering::Relaxed);
                }
            }
            let _finished = ScanFinished(Arc::clone(&metrics));
            metrics.scan_stuck_pending_watches(&executor, &subscriptions);
        });
    }

    fn scan_stuck_pending_watches(&self, executor: &Executor, subscriptions: &BgSubsBySession) {
        let now = Instant::now();
        let Ok(mut logged) = self.stuck_pending_watch_logs.lock() else {
            return;
        };
        for ((root, identity), channels) in subscriptions {
            let session = &identity.session;
            if channels.is_empty() {
                continue;
            }
            let Some(ctx) = executor.actor_context(root) else {
                continue;
            };
            for (task_id, watch_id, age_ms) in ctx
                .bash_background()
                .stuck_pending_watches_for_session(session, STUCK_PENDING_WATCH_AGE)
            {
                let key = format!(
                    "{}\0{session}\0{task_id}\0{watch_id}",
                    root.as_path().display()
                );
                if logged.get(&key).is_some_and(|last| {
                    now.saturating_duration_since(*last) < STUCK_PENDING_WATCH_LOG_INTERVAL
                }) {
                    continue;
                }
                logged.insert(key, now);
                // One scan covers every session's watches, so log each inside
                // its own session's scope to tag it with that session.
                crate::log_ctx::with_session(Some(session.clone()), || {
                    crate::slog_warn!(
                        "subc bg wake: pending watch remains unacked root={} session={} task={} watch={} age_ms={}",
                        root.as_path().display(),
                        session,
                        task_id,
                        watch_id,
                        age_ms
                    );
                });
            }
        }
        logged.retain(|_, last| {
            now.saturating_duration_since(*last) < STUCK_PENDING_WATCH_LOG_INTERVAL
        });
    }

    pub fn prune_bg_event_records(&self, subscriptions: &BgSubsBySession, now: Instant) {
        if let Ok(mut events) = self.bg_events.lock() {
            events.retain(|key, record| {
                now.saturating_duration_since(record.window_start) < BG_OBSERVABILITY_INTERVAL
                    || subscriptions.iter().any(|((root, identity), channels)| {
                        root == &key.root && identity.session == key.session && !channels.is_empty()
                    })
            });
        }
    }

    pub fn record_bg_event_at(
        &self,
        root: &ProjectRootId,
        session: &str,
        kind: BgEventKind,
        now: Instant,
    ) -> Option<u64> {
        self.bg_event_rates.record(kind, now);
        let Ok(mut events) = self.bg_events.lock() else {
            return None;
        };
        let key = BgEventKey {
            root: root.clone(),
            session: session.to_string(),
            kind,
        };
        if let Some(record) = events.get_mut(&key) {
            if now.saturating_duration_since(record.window_start) < BG_OBSERVABILITY_INTERVAL {
                record.event_count = record.event_count.saturating_add(1);
                record.suppressed = record.suppressed.saturating_add(1);
                return None;
            }
            let suppressed = record.suppressed;
            *record = BgEventRecord {
                window_start: now,
                event_count: 1,
                suppressed: 0,
            };
            return Some(suppressed);
        }
        events.insert(
            key,
            BgEventRecord {
                window_start: now,
                event_count: 1,
                suppressed: 0,
            },
        );
        Some(0)
    }

    fn bg_event_count_60s(&self, kind: BgEventKind) -> u64 {
        self.bg_event_rates.count_60s(kind)
    }

    pub(super) fn bg_arm_misses_60s_total(&self) -> u64 {
        self.bg_event_count_60s(BgEventKind::ArmMiss)
    }

    fn bg_nudges_enqueued_60s_total(&self) -> u64 {
        self.bg_event_count_60s(BgEventKind::NudgeEnqueued)
    }

    pub(super) fn record_bg_arm_hit(
        &self,
        root: &ProjectRootId,
        session: &str,
        channel: RouteChannel,
    ) {
        if let Some(suppressed) =
            self.record_bg_event_at(root, session, BgEventKind::ArmHit, Instant::now())
        {
            emit_bg_observability_info(format!(
                "subc bg wake: arm HIT root={} session={} channel={} suppressed={suppressed}",
                root.as_path().display(),
                session,
                channel
            ));
        }
    }

    pub fn record_bg_arm_miss(
        &self,
        root: &ProjectRootId,
        session: &str,
        live_root_subscriptions: usize,
    ) {
        if let Some(suppressed) =
            self.record_bg_event_at(root, session, BgEventKind::ArmMiss, Instant::now())
        {
            emit_bg_observability_info(format!(
                "subc bg wake: arm MISS root={} session={} live_root_subscriptions={} suppressed={suppressed}",
                root.as_path().display(),
                session,
                live_root_subscriptions
            ));
        }
    }

    pub fn record_bg_nudge_enqueued(
        &self,
        root: &ProjectRootId,
        session: &str,
        channel: RouteChannel,
    ) {
        if let Some(suppressed) =
            self.record_bg_event_at(root, session, BgEventKind::NudgeEnqueued, Instant::now())
        {
            emit_bg_observability_info(format!(
                "subc bg wake: nudge enqueued root={} session={} channel={} suppressed={suppressed}",
                root.as_path().display(),
                session,
                channel
            ));
        }
    }

    pub fn record_bg_subscription_installed(
        &self,
        root: &ProjectRootId,
        session: &str,
        channel: RouteChannel,
    ) {
        if let Some(suppressed) = self.record_bg_event_at(
            root,
            session,
            BgEventKind::SubscriptionInstalled,
            Instant::now(),
        ) {
            emit_bg_observability_info(format!(
                "subc bg subscription: installed root={} session={} channel={} cause=subscribe suppressed={suppressed}",
                root.as_path().display(),
                session,
                channel
            ));
        }
    }

    pub fn record_bg_subscription_ended(
        &self,
        root: &ProjectRootId,
        session: &str,
        channel: RouteChannel,
        cause: &str,
    ) {
        if let Some(suppressed) = self.record_bg_event_at(
            root,
            session,
            BgEventKind::SubscriptionEnded,
            Instant::now(),
        ) {
            emit_bg_observability_info(format!(
                "subc bg subscription: ended root={} session={} channel={} cause={cause} suppressed={suppressed}",
                root.as_path().display(),
                session,
                channel
            ));
        }
    }

    fn reap_snapshot(&self) -> Value {
        self.reap.snapshot()
    }

    pub fn snapshot(&self, pending_binds: &HashMap<RouteChannel, PendingBind>) -> Value {
        let now = Instant::now();
        let oldest_pending_age_ms = pending_binds
            .values()
            .map(|bind| duration_millis_u64(now.saturating_duration_since(bind.started_at)))
            .max();
        let last_tick_age_ms = duration_millis_u64(self.frame_loop_progress_age());
        json!({
            "frame_loop": {
                "last_tick_age_ms": last_tick_age_ms,
                "wake_overdue": self.frame_loop_has_pending_work(),
            },
            "stall_watchdog": {
                "stall_count": self.stall_stats.stall_count(),
                "last_stall_duration_ms": self.stall_stats.last_stall_duration_ms(),
                "active_stalls": self.stall_stats.active_stalls(),
                "captures": self.stall_stats.captures(),
            },
            "pending_binds": {
                "count": pending_binds.len(),
                "oldest_age_ms": oldest_pending_age_ms,
            },
            "bind_acks": self.bind_ack_snapshot(),
            "reliable_push": self.completion_delivery.push_health(&self.watch_delivery),
            "tool_call_presets": self.tool_call_preset_snapshot(),
            "scope_background_tasks": self.scope_background_tasks.snapshot(),
            "completion_channels": {
                "control": self.control_completion_queued.load(Ordering::Relaxed),
                "maintenance": self.maintenance_queued.load(Ordering::Relaxed),
                "bash_deferred": self.bash_deferred_queued.load(Ordering::Relaxed),
                "bash_poll_touch": self.bash_poll_touch_queued.load(Ordering::Relaxed),
            },
            "deferred_bash_waits_in_flight": self.deferred_bash_waits_in_flight.load(Ordering::Relaxed),
            "budget_deferrals": {
                "reliable_push": self.reliable_push_budget_deferrals.load(Ordering::Relaxed),
                "maintenance": self.maintenance_budget_deferrals.load(Ordering::Relaxed),
            },
            "writer": {
                "queued": self.writer_queued.load(Ordering::Relaxed),
                "active": self.writer_active.load(Ordering::Relaxed),
                "capacity": WRITER_QUEUE_CAPACITY,
                "saturation_count": self.writer_saturation_count.load(Ordering::Relaxed),
                "root_broadcast_over_1mib_total": self.root_broadcast_over_1mib_total.load(Ordering::Relaxed),
                "status_push_compacted_total": self.status_push_compacted_total.load(Ordering::Relaxed),
                "status_push_aggregate_limited_total": self.status_push_aggregate_limited_total.load(Ordering::Relaxed),
            },
            "response_tasks": {
                "live": self.response_tasks_live.load(Ordering::Relaxed),
            },
        })
    }

    pub(super) fn record_root_broadcast(
        &self,
        root: &ProjectRootId,
        kind: &'static str,
        body_bytes: usize,
        routes: usize,
    ) {
        self.record_root_broadcast_with(root, kind, body_bytes, routes, Instant::now(), &|line| {
            log::warn!("{line}");
        });
    }

    pub fn record_root_broadcast_with(
        &self,
        root: &ProjectRootId,
        kind: &'static str,
        body_bytes: usize,
        routes: usize,
        now: Instant,
        log: &dyn Fn(&str),
    ) {
        self.record_broadcast_detail(root, kind, body_bytes, routes, now, log, None);
    }

    pub(super) fn record_status_push(
        &self,
        root: &ProjectRootId,
        body: &crate::status_push::StatusBody,
        recipients: usize,
    ) {
        self.record_status_push_with(root, body, recipients, Instant::now(), &|line| {
            log::warn!("{line}")
        });
    }

    pub fn record_status_push_with(
        &self,
        root: &ProjectRootId,
        body: &crate::status_push::StatusBody,
        recipients: usize,
        now: Instant,
        log: &dyn Fn(&str),
    ) {
        if body.compacted {
            self.status_push_compacted_total
                .fetch_add(1, Ordering::Relaxed);
        }
        self.record_broadcast_detail(
            root,
            "status_changed",
            body.original_bytes,
            recipients,
            now,
            log,
            Some(body),
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn record_broadcast_detail(
        &self,
        root: &ProjectRootId,
        kind: &'static str,
        body_bytes: usize,
        routes: usize,
        now: Instant,
        log: &dyn Fn(&str),
        status: Option<&crate::status_push::StatusBody>,
    ) {
        let oversized = body_bytes.saturating_mul(routes) > 1024 * 1024;
        let compacted = status.is_some_and(|body| body.compacted);
        if !oversized && !compacted {
            return;
        }
        if oversized {
            self.root_broadcast_over_1mib_total
                .fetch_add(1, Ordering::Relaxed);
        }
        // Count every oversized fan-out, but warn at most once per root/kind
        // per minute. Warning entries at least one minute old are removed.
        let mut warned = self
            .root_broadcast_warned
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        warned.retain(|_, last| now.saturating_duration_since(*last) < Duration::from_secs(60));
        if let std::collections::hash_map::Entry::Vacant(entry) = warned.entry((root.clone(), kind))
        {
            entry.insert(now);
            let fields = status
                .map(|body| serde_json::to_string(&body.field_bytes).expect("status field sizes"))
                .unwrap_or_else(|| "{}".into());
            let bounded_bytes = status.map_or(body_bytes, |body| body.bytes.len());
            log(&format!("subc root broadcast pressure: root={} kind={kind} body_bytes={body_bytes} route_count={routes} recipients={routes} bounded_body_bytes={bounded_bytes} details_omitted={compacted} top_level_field_bytes={fields}", root.as_path().display()));
        }
    }
}

pub struct DeferredBashWaitGuard {
    metrics: Arc<DispatchPathMetrics>,
}

impl DeferredBashWaitGuard {
    pub fn new(metrics: &Arc<DispatchPathMetrics>) -> Self {
        metrics
            .deferred_bash_waits_in_flight
            .fetch_add(1, Ordering::Relaxed);
        Self {
            metrics: Arc::clone(metrics),
        }
    }
}

impl Drop for DeferredBashWaitGuard {
    fn drop(&mut self) {
        self.metrics
            .deferred_bash_waits_in_flight
            .fetch_sub(1, Ordering::Relaxed);
    }
}

pub(super) struct ResponseTaskGuard {
    metrics: Arc<DispatchPathMetrics>,
}

impl ResponseTaskGuard {
    pub(super) fn new(metrics: &Arc<DispatchPathMetrics>) -> Self {
        metrics.response_tasks_live.fetch_add(1, Ordering::Relaxed);
        Self {
            metrics: Arc::clone(metrics),
        }
    }
}

impl Drop for ResponseTaskGuard {
    fn drop(&mut self) {
        self.metrics
            .response_tasks_live
            .fetch_sub(1, Ordering::Relaxed);
    }
}

pub fn duration_millis_u64(duration: Duration) -> u64 {
    duration.as_millis().min(u128::from(u64::MAX)) as u64
}

pub(super) fn warn_slow_running_interactive_jobs(executor: &Executor) {
    warn_slow_running_interactive_jobs_after(executor, INTERACTIVE_OCCUPANCY_WARN_AFTER);
}

pub fn warn_slow_running_interactive_jobs_after(executor: &Executor, minimum_age: Duration) {
    let Some(jobs) = executor.try_take_long_running_interactive_jobs(minimum_age) else {
        return;
    };
    for job in jobs {
        let state = if job.execution_started {
            "executing"
        } else {
            "zombie_reader"
        };
        let line = format!(
            "executor occupancy census: class=Interactive job={} command={} lane={:?} state={} age_ms={} root={}",
            job.request_id,
            job.command,
            job.lane,
            state,
            job.age.as_millis(),
            job.root_id,
        );
        log::warn!("{line}");
        #[cfg(any(test, feature = "test-hooks"))]
        INTERACTIVE_OCCUPANCY_TEST_LOGS.with(|logs| logs.borrow_mut().push(line));
    }
}

#[cfg(any(test, feature = "test-hooks"))]
thread_local! {
    static INTERACTIVE_OCCUPANCY_TEST_LOGS: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

#[cfg(any(test, feature = "test-hooks"))]
pub fn take_interactive_occupancy_logs_for_test() -> Vec<String> {
    INTERACTIVE_OCCUPANCY_TEST_LOGS.with(|logs| std::mem::take(&mut *logs.borrow_mut()))
}

pub(super) fn warn_slow_pending_binds(
    pending_binds: &mut HashMap<RouteChannel, PendingBind>,
    executor: &Executor,
) {
    let now = Instant::now();
    for (route, pending) in pending_binds.iter_mut() {
        if pending.warned_half_deadline {
            continue;
        }
        let age = now.saturating_duration_since(pending.started_at);
        if age < DISPATCH_PATH_BIND_WARN_AFTER {
            continue;
        }
        pending.warned_half_deadline = true;
        let snapshot = executor
            .try_bind_blocker_snapshot(&pending.bind_root_id, &pending.configure_request_id)
            .unwrap_or_else(|| BindBlockerSnapshot {
                configure_state: "scheduler_busy",
                configure_phase_timings: None,
                blockers: vec!["scheduler_busy".to_string()],
                oldest_queued_writer_age_ms: None,
                in_flight_readers: Vec::new(),
                in_flight_writer: None,
                reader_admissions_while_promoted_writer_waited: 0,
            });
        let breadcrumb = pending_bind_breadcrumb(
            *route,
            &pending.bind_root_id,
            age,
            &pending.configure_request_id,
            &snapshot,
        );
        // The frame loop serves every session, so tag the line with the
        // session that requested this bind rather than whatever scope (if
        // any) the thread happens to be in.
        crate::log_ctx::with_session(pending.session.clone(), || {
            crate::slog_warn!("{breadcrumb}");
        });
    }
}

pub fn pending_bind_breadcrumb(
    route: RouteChannel,
    root_id: &crate::path_identity::ProjectRootId,
    age: Duration,
    configure_request_id: &str,
    snapshot: &BindBlockerSnapshot,
) -> String {
    let blockers = if snapshot.blockers.is_empty() {
        "none (scheduler admission only; executing configure may wait on I/O or locks)".to_string()
    } else {
        snapshot.blockers.join(", ")
    };
    let phase_timings = snapshot
        .configure_phase_timings
        .as_deref()
        .unwrap_or("unavailable");
    let readers = snapshot
        .in_flight_readers
        .iter()
        .map(|reader| {
            format!(
                "job={} command={} lane={:?} age_ms={} execution_started={} started_before_oldest_writer={}",
                reader.request_id,
                reader.command,
                reader.lane,
                reader.started_age_ms,
                reader.execution_started,
                reader.started_before_oldest_writer
            )
        })
        .collect::<Vec<_>>()
        .join("; ");
    let writer = snapshot
        .in_flight_writer
        .as_ref()
        .map(|writer| {
            format!(
                "job={} command={} age_ms={}",
                writer.request_id, writer.command, writer.started_age_ms,
            )
        })
        .unwrap_or_default();
    format!(
        "subc attach: pending RouteBind route {route} for root {} crossed {}ms (configure_request_id={}, configure_state={}, configure_phase_timings=[{}], admission_blockers=[{}], oldest_queued_writer_age_ms={:?}, in_flight_readers=[{}], in_flight_writer=[{}], reader_admissions_while_promoted_writer_waited={})",
        root_id.as_path().display(),
        duration_millis_u64(age),
        configure_request_id,
        snapshot.configure_state,
        phase_timings,
        blockers,
        snapshot.oldest_queued_writer_age_ms,
        readers,
        writer,
        snapshot.reader_admissions_while_promoted_writer_waited,
    )
}

/// The wire refusal for an overdue route bind. A bind still
/// queued while readers run on its root waited for them (a bind that needs
/// exclusive use of the root cannot start beside readers), so the refusal
/// names the oldest of them: its job, its tool and how long it has run.
/// A running writer can hold the same slot even when there are no readers;
/// name it rather than suggesting that configure itself is necessarily stuck.
/// These waits have no known completion time, so no retry delay is advertised.
pub fn route_bind_deadline_refusal(
    age: Duration,
    deadline: Duration,
    relay: Duration,
    snapshot: &BindBlockerSnapshot,
) -> subc_protocol::ErrorBody {
    let busy = |reason: &str, message: String| {
        subc_protocol::ErrorBody::new(subc_protocol::error_codes::BIND_BUSY, message)
            .with_detail(json!({ "reason": reason }))
    };
    let age_ms = duration_millis_u64(age);
    let deadline_ms = duration_millis_u64(deadline);
    if let Some(writer) = snapshot.in_flight_writer.as_ref().filter(|_| {
        matches!(
            snapshot.configure_state,
            "queued" | "running" | "blocked_by_other_mutating"
        )
    }) {
        return busy("writer", format!(
            "route bind deadline exceeded after {age_ms}ms (deadline {deadline_ms}ms): a mutating job held this root (job={} tool={} age_ms={}); retry once it finishes or is cancelled",
            writer.request_id, writer.command, writer.started_age_ms,
        ));
    }
    let blocking_reader = (snapshot.configure_state == "queued")
        .then(|| {
            snapshot
                .in_flight_readers
                .iter()
                .max_by_key(|reader| reader.started_age_ms)
        })
        .flatten();
    match blocking_reader {
        Some(reader) => {
            let others = snapshot.in_flight_readers.len() - 1;
            let others = if others == 0 {
                String::new()
            } else {
                format!(" and {others} other reader(s)")
            };
            busy(
                "reader",
                format!(
                    "route bind deadline exceeded after {age_ms}ms (deadline {deadline_ms}ms): the bind waited behind a reader on this root that has not finished (job={} tool={} age_ms={}){others}; retry once it finishes or is cancelled",
                    reader.request_id, reader.command, reader.started_age_ms,
                ),
            )
        }
        None => busy(
            "configure",
            format!(
                "route bind deadline exceeded after {age_ms}ms (deadline {deadline_ms}ms): the root's configure did not finish, so AFT refuses the bind before the daemon's {}ms bind relay times out",
                relay.as_millis()
            ),
        ),
    }
}

pub const HEALTH_ROOT_DETAIL_CAP: usize = crate::memory::MEMORY_SNAPSHOT_ROOT_DETAIL_CAP;
// SUBC caches at most 16 KiB; reserve 4 KiB for its envelope and future counters.
pub const HEALTH_METRICS_BUDGET_BYTES: usize = 12 * 1024;
// Before grouping, the 95-root fixture retained 5,197 bytes for its five
// actionable rows alone. A 6 KiB (one-half) ceiling leaves room for those facts
// and a small status summary, unlike a one-third ceiling.
// Repeated rebuilds used 11,129 bytes for 52 roots and 21,401 for 100 roots,
// displacing even memory and runtime. Group them within this share; process
// telemetry is allocated first; this is a ceiling, not reserved project space.
pub const HEALTH_PROJECT_BUDGET_BYTES: usize = HEALTH_METRICS_BUDGET_BYTES / 2;
const HEALTH_ROOT_GROUP_EXAMPLES: usize = 3;
pub const HEALTH_BUILD_STALL_MS: u64 = 10 * 60 * 1000;
pub const HEALTH_PROJECT_FIELDS: [&str; 7] = [
    "roots",
    "root_groups",
    "root_details_omitted",
    "root_details_reduced",
    "root_detail_gap",
    "root_groups_omitted",
    "root_group_roots_omitted",
];
// Bound the whole compact reply, not just metrics, to leave headroom even if
// the daemon applies its 16 KiB cache ceiling to a larger envelope.
pub const HEALTH_REPLY_HARD_LIMIT_BYTES: usize = 16 * 1024;
pub(super) const HEALTH_ROLLUP_TTL: Duration = Duration::from_secs(3);
// Idle refreshes start one interval after the last publication. Allow another
// five seconds for assembly and short scheduler-contention retries.
pub(super) const FINDINGS_SNAPSHOT_MAX_AGE_MS: u64 =
    demand::BACKGROUND_INTERVAL.as_millis() as u64 + 5_000;
const HEALTH_RETENTION_COUNT_MAX_AGE_MS: u64 = 30_000;
/// How long the health rollup carries the full memory census forward while
/// no `memory.census` read asked for a new one. Measuring it renders an
/// uncapped row for every actor root, and only `memory.census` reads it; the
/// compact memory figures in the health reply are measured on every rollup.
/// A read can ask the next rollup for a fresh census, and a read that finds the
/// census older than one rollup interval (`HEALTH_ROLLUP_TTL`) wakes the
/// rollup and waits for a census measured after it (see
/// [`fresh_memory_census`]). Only if none is published before the request's
/// deadline does the read get the older census, with its age.
const HEALTH_MEMORY_CENSUS_INTERVAL_MS: u64 = 30_000;
/// How long a `memory.census` request may take when its body names no
/// `deadline_ms`: the default call timeout of the subc client the census
/// clients use.
const MEMORY_CENSUS_DEFAULT_BUDGET: Duration = Duration::from_secs(30);
/// Time kept back from a `memory.census` request's budget for adding the
/// route fields, encoding and writing the reply after waiting for a census.
pub const MEMORY_CENSUS_REPLY_MARGIN: Duration = Duration::from_secs(1);

pub fn encoded_health_metrics_len(metrics: &serde_json::Map<String, Value>) -> usize {
    #[cfg(any(test, feature = "test-hooks"))]
    HEALTH_SIZE_WORK.with(|work| work.borrow_mut().0 += 1);
    struct ByteCounter(usize);
    impl std::io::Write for ByteCounter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 = self
                .0
                .checked_add(bytes.len())
                .ok_or_else(|| std::io::Error::other("encoded health metrics size overflow"))?;
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut counter = ByteCounter(0);
    match serde_json::to_writer(&mut counter, metrics) {
        Ok(()) => counter.0,
        Err(_) => usize::MAX,
    }
}

#[cfg(any(test, feature = "test-hooks"))]
thread_local! {
    pub static HEALTH_SIZE_WORK: std::cell::RefCell<(usize, usize)> = const { std::cell::RefCell::new((0, 0)) };
}

pub fn refresh_metrics_bytes(metrics: &mut serde_json::Map<String, Value>) -> usize {
    metrics.insert("metrics_bytes".to_string(), json!(0));
    let encoded_zero = encoded_health_metrics_len(metrics);
    if encoded_zero == usize::MAX {
        return usize::MAX;
    }
    // Only the decimal width of metrics_bytes changes after measuring zero.
    // Solve the same fixed point without walking and copying the map again.
    let mut encoded_bytes = encoded_zero;
    for _ in 0..4 {
        let next = encoded_zero - 1 + encoded_bytes.ilog10() as usize + 1;
        if next == encoded_bytes {
            break;
        }
        encoded_bytes = next;
    }
    metrics.insert("metrics_bytes".to_string(), json!(encoded_bytes));
    encoded_bytes
}

pub fn compact_write_ledger_root_ids(metrics: &mut serde_json::Map<String, Value>) {
    let Some(rows) = metrics
        .get_mut("write_ledger_top_10m")
        .and_then(Value::as_array_mut)
    else {
        return;
    };
    for row in rows {
        let Some(root_id) = row.get_mut("root_id") else {
            continue;
        };
        let Some(raw) = root_id.as_str() else {
            continue;
        };
        if raw.starts_with('<') && raw.ends_with('>') {
            continue;
        }
        let basename = raw
            .rsplit(['/', '\\'])
            .find(|segment| !segment.is_empty())
            .unwrap_or(raw);
        *root_id = json!(if basename == raw { "<key>" } else { basename });
    }
}

pub fn ordinary_ready_health_root(root: &Value) -> bool {
    root["abbreviated"] != true && settled_health_root(root)
}

fn settled_health_root(root: &Value) -> bool {
    root["standing"] != true
        && !root["standing_refusal"].is_string()
        && root["cache_unavailable_reason"].is_null()
        && root["view_disk_full"]
            .as_object()
            .is_none_or(serde_json::Map::is_empty)
        && root["state"] == "ready"
        && !health_failure_evidence(root)
        // `off` is the data layer's plane on a root nothing has queried yet:
        // settled, with nothing built or pending.
        && ["search_index", "semantic_index", "callgraph_store", "tier2"]
            .iter()
            .all(|component| {
                matches!(
                    root[component]["status"].as_str(),
                    Some("ready" | "disabled" | "off")
                )
            })
        && root["data_store"]["failure"].is_null()
        && matches!(root["data_store"]["reason"].as_str(), None | Some("not_bound"))
        && root["data_store"]["skipped_folders"].as_u64().unwrap_or(0) == 0
        && root["suspended_domains"]
            .as_array()
            .is_none_or(Vec::is_empty)
        && root["bash"]["project_replay_failures"]
            .as_array()
            .is_none_or(Vec::is_empty)
        && root["views"].as_object().is_none_or(|views| {
            views.get("pinned").and_then(Value::as_bool) == Some(true)
                && views.get("pending_paths").and_then(Value::as_u64).unwrap_or(0) == 0
                && views.get("failed_paths").and_then(Value::as_u64).unwrap_or(0) == 0
                && views.get("publication_failure").is_none_or(Value::is_null)
                && views
                    .get("callgraph_readiness_deferred")
                    .is_none_or(Value::is_null)
        })
}

// Health consumers read these fields even on reduced rows, where zero is still a valid observation.
const HEALTH_ROOT_CONTRACT_FIELDS: &[&str] = &[
    "/project_root",
    "/state",
    "/actor_count",
    "/search_index/status",
    "/semantic_index/status",
    "/callgraph_store/status",
    "/callgraph_refresh",
    "/tier2/status",
    "/bash/running",
    "/bash/pending_completions",
];

pub fn reduce_health_root_details(root: &mut Value) -> bool {
    fn retain_abnormal_fields(value: &mut Value, path: &str) {
        let Value::Object(fields) = value else { return };
        let current_loss = fields.get("loss_unrecovered") == Some(&Value::Bool(true));
        fields.retain(|key, value| {
            let field_path = format!("{path}/{key}");
            if HEALTH_ROOT_CONTRACT_FIELDS.contains(&field_path.as_str())
                || (key == "status" && path.rfind('/') == Some(0))
                || matches!(
                    field_path.as_str(),
                    "/root_id"
                        | "/abbreviated"
                        | "/standing"
                        | "/standing_entry"
                        | "/cache_unavailable_reason"
                        | "/view_disk_full"
                        | "/suspended_domains"
                        | "/data_store/reason"
                        | "/data_store/skipped_folders"
                        | "/data_store/skipped_folder_note"
                        | "/views/pinned"
                        | "/views/callgraph_readiness_deferred"
                        | "/semantic_index/reason"
                        | "/semantic_index/since_ms"
                        | "/semantic_index/next_retry_ms"
                        | "/callgraph_store/reason"
                        | "/callgraph_store/since_ms"
                        | "/callgraph_store/last_progress_at_ms"
                        | "/callgraph_store/stalled"
                        | "/watcher/directory_arrivals_total"
                        | "/watcher/overflows_total"
                )
                || (health_failure_field(key) && health_nondefault(value))
            {
                return true;
            }
            if path == "/watcher" && current_loss {
                if key == "overflows_total" {
                    return true;
                }
                if key == "last_overflow_prefixes" {
                    if let Some(prefixes) = value.as_array_mut() {
                        let largest = prefixes
                            .iter()
                            .max_by_key(|row| row["count"].as_u64().unwrap_or(0))
                            .cloned();
                        *prefixes = largest.into_iter().collect();
                    }
                    return health_nondefault(value);
                }
            }
            retain_abnormal_fields(value, &field_path);
            value.as_object().is_some_and(|fields| !fields.is_empty())
        });
    }
    let before = root.clone();
    retain_abnormal_fields(root, "");
    *root != before
}

pub fn compact_health_root(value: &mut Value) {
    compact_health_root_fields(value, "");
}

fn compact_health_root_fields(value: &mut Value, path: &str) {
    let Value::Object(fields) = value else { return };
    fields.retain(|key, value| {
        let field_path = format!("{path}/{key}");
        if HEALTH_ROOT_CONTRACT_FIELDS.contains(&field_path.as_str()) {
            return true;
        }
        // A failure record can contain meaningful zero/false values (for
        // example retry_after_ms or retryable). Keep the complete record.
        if (key.contains("fail") || key.contains("error") || key.contains("refusal"))
            && health_nondefault(value)
        {
            return true;
        }
        compact_health_root_fields(value, &field_path);
        match value {
            Value::Bool(false) => matches!(
                key.as_str(),
                "pinned"
                    | "available"
                    | "enabled"
                    | "disclaim_privacy"
                    | "privacy_disclaim_effective"
            ),
            Value::Object(fields) => !fields.is_empty(),
            Value::Array(rows) => !rows.is_empty(),
            _ => health_nondefault(value),
        }
    });
}

pub fn abbreviated_health_path(path: &str) -> String {
    if path.len() <= 160 {
        return path.to_owned();
    }
    let basename = path
        .rsplit(['/', '\\'])
        .find(|segment| !segment.is_empty())
        .unwrap_or(path);
    let label = basename.chars().take(64).collect::<String>();
    // Keep a digest of the entire identity: roots with the same basename must
    // remain distinguishable after their parent directories are hidden.
    format!(
        "<blake3:{}>/{label}",
        blake3::hash(path.as_bytes()).to_hex()
    )
}

fn abbreviated_health_refusal(refusal: &str) -> String {
    if refusal.len() <= 256 {
        return refusal.to_owned();
    }
    if refusal.starts_with("resolved-path-drift refusal") {
        let field = [
            "resolved_target",
            "resolved_git_toplevel",
            "scoped_relative_path",
        ]
        .into_iter()
        .find(|field| refusal.contains(&format!(": {field} changed from ")))
        .unwrap_or("resolved path");
        return format!(
            "resolved-path-drift refusal: {field} changed <details cut from {} bytes; blake3:{}>",
            refusal.len(),
            blake3::hash(refusal.as_bytes()).to_hex()
        );
    }
    // Preserve the category prefix, and say how much free text was cut. Leave
    // room for UTF-8 characters without ever cutting a code point in half.
    let mut end = 128.min(refusal.len());
    while !refusal.is_char_boundary(end) {
        end -= 1;
    }
    let prefix = &refusal[..end];
    format!(
        "{prefix}… <{} bytes cut; blake3:{}>",
        refusal.len() - end,
        blake3::hash(refusal.as_bytes()).to_hex()
    )
}

pub fn abbreviate_health_root(root: &mut Value) -> bool {
    let Some(row) = root.as_object_mut() else {
        return false;
    };
    let before = row.clone();
    // Keep all state, reason codes and non-default counters. Only identities
    // and long free text yield when actionable evidence alone is too large.
    for field in ["project_root", "root_id", "standing_entry"] {
        if let Some(Value::String(path)) = row.get_mut(field) {
            *path = abbreviated_health_path(path);
        }
    }
    if let (Some(root_path), Some(count)) = (
        row.get("project_root").and_then(Value::as_str),
        row.get("data_store")
            .and_then(|store| store["skipped_folders"].as_u64()),
    ) {
        if count > 0 {
            let note = crate::data_layer::surfaces::skipped_folder_health_note(
                Path::new(root_path),
                count as usize,
            );
            row["data_store"]["skipped_folder_note"] = Value::String(note);
        }
    }
    for (key, value) in row.iter_mut() {
        bound_health_text(key, value);
    }
    if *row == before {
        return false;
    }
    row.insert("abbreviated".into(), Value::Bool(true));
    true
}

fn bound_health_text(key: &str, value: &mut Value) {
    match value {
        Value::Object(fields) => {
            for (key, value) in fields {
                bound_health_text(key, value);
            }
        }
        Value::Array(rows) => {
            for row in rows {
                bound_health_text(key, row);
            }
        }
        Value::String(text) if !matches!(key, "state" | "status" | "code" | "reason_code") => {
            *text = abbreviated_health_refusal(text);
        }
        _ => {}
    }
}

#[cfg(any(test, feature = "test-hooks"))]
pub fn budget_health_metrics(metrics: &mut serde_json::Map<String, Value>) {
    budget_health_metrics_with_limits(
        metrics,
        HEALTH_METRICS_BUDGET_BYTES,
        HEALTH_REPLY_HARD_LIMIT_BYTES,
    );
}

pub fn budget_health_metrics_with_limits(
    metrics: &mut serde_json::Map<String, Value>,
    budget: usize,
    hard_limit: usize,
) {
    if let Some(roots) = metrics.get_mut("roots").and_then(Value::as_array_mut) {
        for root in roots {
            compact_health_root(root);
        }
    }
    let project_size = metrics
        .iter()
        .filter(|(key, _)| HEALTH_PROJECT_FIELDS.contains(&key.as_str()))
        .map(|(key, value)| {
            serde_json::to_vec(&(key, value)).map_or(usize::MAX, |bytes| bytes.len())
        })
        .fold(0usize, usize::saturating_add);
    if metrics
        .get("roots")
        .and_then(Value::as_array)
        .is_none_or(|roots| roots.len() <= 1)
        && project_size <= HEALTH_PROJECT_BUDGET_BYTES
        && refresh_metrics_bytes(metrics) <= budget
    {
        return;
    }
    let mut projects = serde_json::Map::new();
    for key in HEALTH_PROJECT_FIELDS {
        if let Some(value) = metrics.remove(key) {
            projects.insert(key.into(), value);
        }
    }
    group_health_roots(&mut projects);
    fit_health_metrics(
        &mut projects,
        HEALTH_PROJECT_BUDGET_BYTES,
        HEALTH_PROJECT_BUDGET_BYTES,
    );
    let mut mandatory = projects.clone();
    if let Some(groups) = mandatory
        .get_mut("root_groups")
        .and_then(Value::as_array_mut)
    {
        for group in groups {
            group.as_object_mut().unwrap().remove("examples");
            group["examples_omitted"] = group["count"].clone();
        }
    }
    let last_identity = projects
        .get("root_groups")
        .and_then(Value::as_array)
        .is_none_or(Vec::is_empty)
        && projects
            .get("roots")
            .and_then(Value::as_array)
            .is_some_and(|roots| roots.len() == 1);
    let mut mandatory_reduced = 0;
    if let Some(roots) = mandatory.get_mut("roots").and_then(Value::as_array_mut) {
        roots.retain(|root| last_identity || !progressing_health_root(root, health_now_ms()));
        if !last_identity
            || roots
                .iter()
                .any(|root| !progressing_health_root(root, health_now_ms()))
        {
            for root in roots.iter_mut() {
                mandatory_reduced += usize::from(reduce_health_root_details(root));
            }
        }
    }
    if mandatory_reduced > 0 {
        let previous = mandatory
            .get("root_details_reduced")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        mandatory.insert(
            "root_details_reduced".into(),
            json!(previous.saturating_add(mandatory_reduced as u64)),
        );
    }
    // Empty root lists still carry omission counts and group status. Reserve
    // that bookkeeping before fitting process sections, not after merging it.
    let mandatory_bytes = refresh_metrics_bytes(&mut mandatory);
    // Process sections come first, with project detail limited to the remainder
    // and at most 6 KiB. Failed/refused/degraded identities outrank only optional
    // process detail: use each process section's own summaries before cutting
    // those identities (or the last distinct root identity). Repeated ready/building
    // roots can yield an LSP cost preview, but never displace a process section.
    if projects
        .get("root_groups")
        .and_then(Value::as_array)
        .is_some_and(|groups| !groups.is_empty())
        && encoded_health_metrics_len(metrics).saturating_add(encoded_health_metrics_len(&projects))
            > budget
    {
        compact_health_lsp_preview(metrics);
    }
    fit_health_metrics(metrics, budget.saturating_sub(mandatory_bytes), hard_limit);
    if !projects.is_empty() {
        let process_bytes = refresh_metrics_bytes(metrics);
        let project_budget =
            HEALTH_PROJECT_BUDGET_BYTES.min(budget.saturating_sub(process_bytes).saturating_sub(1));
        // Preserve identities that fit within the 6 KiB project ceiling. When
        // process sections leave less space, shed previews and optional root
        // fields first so process pressure alone cannot shorten those paths.
        while refresh_metrics_bytes(&mut projects) > project_budget
            && trim_health_root_groups(&mut projects)
        {}
        if refresh_metrics_bytes(&mut projects) > project_budget {
            let reduced = projects
                .get_mut("roots")
                .and_then(Value::as_array_mut)
                .map_or(0, |roots| {
                    roots
                        .iter_mut()
                        .map(|root| usize::from(reduce_health_root_details(root)))
                        .sum::<usize>()
                });
            if reduced > 0 {
                let previous = projects
                    .get("root_details_reduced")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                projects.insert(
                    "root_details_reduced".into(),
                    json!(previous.saturating_add(reduced as u64)),
                );
            }
        }
        // The temporary map includes its own size field and braces, a small
        // conservative allowance for merging it back into the process map.
        fit_health_metrics(&mut projects, project_budget, project_budget);
        projects.remove("metrics_bytes");
        projects.remove("metrics_over_budget");
        for key in HEALTH_PROJECT_FIELDS {
            if let Some(value) = projects.remove(key) {
                metrics.insert(key.into(), value);
            }
        }
    }
    if refresh_metrics_bytes(metrics) > budget {
        fit_health_metrics(metrics, budget, hard_limit.min(budget));
    }
    if refresh_metrics_bytes(metrics) <= budget {
        metrics.remove("metrics_over_budget");
    }
    enforce_health_hard_limit(metrics, hard_limit);
    refresh_metrics_bytes(metrics);
}

pub fn progressing_health_root(root: &Value, now_ms: u64) -> bool {
    if settled_health_root(root) {
        return true;
    }
    if root["callgraph_store"]["status"] != "building" {
        return false;
    }
    let plane = &root["callgraph_store"];
    let motion = plane["last_progress_at_ms"]
        .as_u64()
        .or(plane["since_ms"].as_u64());
    if plane["stalled"] == true
        || motion.is_some_and(|motion| now_ms.saturating_sub(motion) > HEALTH_BUILD_STALL_MS)
    {
        return false;
    }
    let mut ready = root.clone();
    ready["callgraph_store"]["status"] = json!("ready");
    if matches!(ready["state"].as_str(), Some("warming" | "building")) {
        ready["state"] = json!("ready");
    }
    settled_health_root(&ready)
}

fn health_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u128::from(u64::MAX)) as u64
}

fn health_root_status(root: &Value) -> Value {
    let mut status = json!({"state": root["state"]});
    for component in ["search_index", "semantic_index", "callgraph_store", "tier2"] {
        status[component] = json!({"status": root[component]["status"]});
    }
    status
}

fn group_health_roots(metrics: &mut serde_json::Map<String, Value>) {
    let Some(roots) = metrics.get_mut("roots").and_then(Value::as_array_mut) else {
        return;
    };
    let now_ms = health_now_ms();
    let mut repeated = std::collections::BTreeMap::<String, Vec<Value>>::new();
    let mut individuals = Vec::new();
    for root in std::mem::take(roots) {
        if progressing_health_root(&root, now_ms) {
            repeated
                .entry(health_root_status(&root).to_string())
                .or_default()
                .push(root);
        } else {
            individuals.push(root);
        }
    }
    let mut groups = Vec::new();
    let mut summarized = 0;
    for rows in repeated.into_values() {
        if rows.len() == 1 {
            individuals.extend(rows);
            continue;
        }
        let mut group = health_root_status(&rows[0]);
        let mut paths = rows
            .iter()
            .filter_map(|root| root["project_root"].as_str())
            .map(abbreviated_health_path)
            .collect::<Vec<_>>();
        paths.sort();
        paths.truncate(HEALTH_ROOT_GROUP_EXAMPLES);
        summarized += rows.len();
        group["count"] = json!(rows.len());
        group["examples_omitted"] = json!(rows.len().saturating_sub(paths.len()));
        group["examples"] = json!(paths);
        groups.push(group);
    }
    // Failures, then stalled/unknown/gap states, then normal progress. Stable
    // ordering preserves the producer's memory/path order within each severity.
    individuals.sort_by_key(|root| {
        if matches!(root["state"].as_str(), Some("degraded" | "failed"))
            || root["standing_refusal"].is_string()
        {
            0
        } else if health_failure_evidence(root) {
            1
        } else if !progressing_health_root(root, now_ms) {
            2
        } else {
            3
        }
    });
    *roots = individuals;
    if summarized > 0 {
        metrics
            .entry("root_groups")
            .or_insert_with(|| json!([]))
            .as_array_mut()
            .unwrap()
            .extend(groups);
        let omitted = metrics
            .get("root_details_omitted")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        metrics.insert(
            "root_details_omitted".into(),
            json!(omitted.saturating_add(summarized as u64)),
        );
        let gap = metrics
            .entry("root_detail_gap")
            .or_insert_with(|| json!({"omitted": true, "count": omitted}));
        let previous = gap["summarized"].as_u64().unwrap_or(0);
        gap["count"] = json!(omitted.saturating_add(summarized as u64));
        gap["summarized"] = json!(previous.saturating_add(summarized as u64));
    }
}

fn trim_health_root_groups(metrics: &mut serde_json::Map<String, Value>) -> bool {
    let Some(groups) = metrics.get_mut("root_groups").and_then(Value::as_array_mut) else {
        return false;
    };
    for group in groups.iter_mut().rev() {
        if group
            .get_mut("examples")
            .and_then(Value::as_array_mut)
            .is_some_and(|examples| examples.pop().is_some())
        {
            group["examples_omitted"] = json!(group["examples_omitted"]
                .as_u64()
                .unwrap_or(0)
                .saturating_add(1));
            return true;
        }
    }
    for group in groups {
        if group.as_object_mut().unwrap().remove("examples").is_some() {
            return true;
        }
    }
    false
}

fn fit_health_metrics(
    metrics: &mut serde_json::Map<String, Value>,
    budget: usize,
    hard_limit: usize,
) {
    if let Some(roots) = metrics.get_mut("roots").and_then(Value::as_array_mut) {
        for root in roots {
            compact_health_root(root);
        }
    }
    let mut ledger_compacted = false;
    loop {
        if refresh_metrics_bytes(metrics) <= budget {
            return;
        }
        if metrics
            .get_mut("roots")
            .and_then(Value::as_array_mut)
            .is_some_and(|roots| {
                roots.iter_mut().fold(false, |changed, root| {
                    abbreviate_health_root(root) || changed
                })
            })
        {
            continue;
        }
        if trim_health_root_groups(metrics) {
            continue;
        }
        // Historical sweep detail must yield before current root diagnostics,
        // including standing health. The snapshot is newest first.
        if metrics
            .get_mut("v2_family_sweeps")
            .and_then(Value::as_array_mut)
            .is_some_and(|sweeps| sweeps.pop().is_some())
        {
            let omitted = metrics
                .get("v2_family_sweeps_omitted")
                .and_then(Value::as_u64)
                .unwrap_or(0)
                .saturating_add(1);
            metrics.insert("v2_family_sweeps_omitted".into(), json!(omitted));
            continue;
        }
        if !ledger_compacted {
            compact_write_ledger_root_ids(metrics);
            ledger_compacted = true;
            continue;
        }
        // Cache-root paths are user-chosen and may be long. Their detail yields
        // before root health, unavailable entries first because their paths
        // repeat ones listed in cache_roots, counting each one dropped. Keep
        // the last cache identity, abbreviating its path instead of omitting it.
        let mut trimmed_cache_path = false;
        for (field, omitted_field) in [
            ("cache_unavailable", "cache_unavailable_omitted"),
            ("cache_roots", "cache_roots_omitted"),
        ] {
            if field == "cache_roots" {
                if let Some(entries) = metrics.get_mut(field).and_then(Value::as_array_mut) {
                    if entries.len() == 1 {
                        if let Some(Value::String(path)) = entries.first_mut() {
                            let abbreviated = abbreviated_health_path(path);
                            if *path != abbreviated {
                                *path = abbreviated;
                                trimmed_cache_path = true;
                            }
                        }
                        continue;
                    }
                }
            }
            let removed = match metrics.get_mut(field) {
                Some(Value::Object(entries)) => {
                    let last = entries.keys().next_back().cloned();
                    last.is_some_and(|key| entries.remove(&key).is_some())
                }
                Some(Value::Array(entries)) => entries.pop().is_some(),
                _ => false,
            };
            if removed {
                let omitted = metrics
                    .get(omitted_field)
                    .and_then(Value::as_u64)
                    .unwrap_or(0)
                    .saturating_add(1);
                metrics.insert(omitted_field.into(), json!(omitted));
                trimmed_cache_path = true;
                break;
            }
        }
        if trimmed_cache_path {
            continue;
        }
        // LSP already has fleet totals. Yield its per-root cost preview without
        // turning the entire process summary into a gap.
        if compact_health_lsp_preview(metrics) {
            continue;
        }
        // Within the process allocation, unbounded ancillary detail yields
        // before the bounded summaries used for self-diagnosis.
        if gap_largest_ancillary_health_field(metrics, false) {
            continue;
        }
        // Within the separate project allocation, ordinary individual roots
        // yield before refusals and unhealthy roots.
        if let Some(roots) = metrics.get_mut("roots").and_then(Value::as_array_mut) {
            if !roots.is_empty() {
                let index = (roots.len() > 1)
                    .then(|| roots.iter().rposition(ordinary_ready_health_root))
                    .flatten();
                if let Some(index) = index {
                    roots.remove(index);
                    let omitted = metrics
                        .get("root_details_omitted")
                        .and_then(Value::as_u64)
                        .unwrap_or(0)
                        .saturating_add(1);
                    metrics.insert("root_details_omitted".into(), json!(omitted));
                    let gap = metrics
                        .entry("root_detail_gap")
                        .or_insert_with(|| json!({}));
                    gap["omitted"] = json!(true);
                    gap["count"] = json!(omitted);
                    continue;
                }
                // Bound long paths and free text before removing any abnormal
                // identity from the project allocation.
                let changed = roots.iter_mut().fold(false, |changed, root| {
                    abbreviate_health_root(root) || changed
                });
                if changed {
                    continue;
                }
                // Keep each abnormal identity and its failure facts before
                // dropping rows to meet the project ceiling.
                let reduced = roots
                    .iter_mut()
                    .filter(|root| !settled_health_root(root))
                    .map(|root| usize::from(reduce_health_root_details(root)))
                    .sum::<usize>();
                if reduced > 0 {
                    let previous = metrics
                        .get("root_details_reduced")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    metrics.insert(
                        "root_details_reduced".into(),
                        json!(previous.saturating_add(reduced as u64)),
                    );
                    continue;
                }
            }
        }
        if gap_largest_ancillary_health_field(metrics, true) {
            continue;
        }
        // The failure count and last actionable root survive even when these
        // additional names do not fit. Keep the longest prefix that fits, and
        // account for every removed name in the existing omitted count.
        if metrics
            .get_mut("data_store_failed")
            .and_then(Value::as_array_mut)
            .is_some_and(|failed| failed.pop().is_some())
        {
            let omitted = metrics
                .get("data_store_failed_omitted")
                .and_then(Value::as_u64)
                .unwrap_or(0)
                .saturating_add(1);
            metrics.insert("data_store_failed_omitted".into(), json!(omitted));
            continue;
        }
        // Irreducible evidence is disclosed as over budget. The caller supplies
        // either the project ceiling or the daemon's hard cache ceiling.
        metrics.insert("metrics_over_budget".into(), json!(true));
        enforce_health_hard_limit(metrics, hard_limit);
        let bytes = refresh_metrics_bytes(metrics);
        static WARNED: AtomicBool = AtomicBool::new(false);
        if !WARNED.swap(true, Ordering::Relaxed) {
            let largest = metrics
                .iter()
                .filter(|(key, _)| protected_health_field(key))
                .max_by_key(|(_, value)| serde_json::to_vec(value).map_or(0, |v| v.len()))
                .map(|(key, _)| key.as_str())
                .unwrap_or("unknown");
            log::warn!("health protected metrics exceed budget: bytes={bytes} largest_protected_field={largest}");
        }
        return;
    }
}

fn compact_health_lsp_preview(metrics: &mut serde_json::Map<String, Value>) -> bool {
    let Some(lsp) = metrics.get_mut("lsp").and_then(Value::as_object_mut) else {
        return false;
    };
    if !lsp.contains_key("applicability_totals") {
        return false;
    }
    let Some(roots) = lsp
        .get_mut("applicability_by_root")
        .and_then(Value::as_object_mut)
    else {
        return false;
    };
    let removed = roots.len();
    if removed == 0 {
        return false;
    }
    roots.clear();
    let omitted = lsp
        .get("applicability_roots_omitted")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    lsp.insert(
        "applicability_roots_omitted".into(),
        json!(omitted.saturating_add(removed as u64)),
    );
    true
}

fn priority_health_field(field: &str, value: &Value) -> bool {
    matches!(
        field,
        "headline"
            | "runtime"
            | "threads"
            | "memory"
            | "sqlite"
            | "runner_notices"
            | "manifest_sync"
            | "bus"
            | "display"
            | "indexing"
            | "gh_speech"
            | "embedding_backend"
            | "durable_log"
            | "dispatch_liveness"
            // Per-site large-read counts are the production evidence for
            // sizing search's memory budget; they are already a bounded
            // summary, so they outrank individual root rows.
            | "large_reads"
    ) || (field == "lsp" && value.get("applicability_totals").is_some())
}

fn gap_largest_ancillary_health_field(
    metrics: &mut serde_json::Map<String, Value>,
    include_priority: bool,
) -> bool {
    let largest = metrics
        .iter()
        .filter(|(key, _)| !protected_health_field(key))
        .filter(|(key, value)| include_priority || !priority_health_field(key, value))
        .filter(|(key, _)| {
            !metrics
                .get("metrics_fields_omitted")
                .and_then(Value::as_array)
                .is_some_and(|omitted| omitted.iter().any(|field| field.as_str() == Some(key)))
        })
        .filter_map(|(key, value)| {
            let bytes = serde_json::to_vec(value).ok()?.len();
            let gap = json!({"omitted": true, "bytes": bytes});
            // Include the new name in the accounting: replacing a small
            // scalar with a gap would grow the report instead of shrinking it.
            let overhead =
                serde_json::to_vec(&gap).ok()?.len() + serde_json::to_vec(key).ok()?.len() + 1;
            (bytes > overhead).then(|| (key.clone(), bytes, gap))
        })
        .max_by(|left, right| {
            let large_detail = |field: &str| matches!(field, "dispatch_path" | "lsp");
            let core_process = |field: &str| {
                matches!(
                    field,
                    "memory" | "lsp" | "sqlite" | "runtime" | "bus" | "runner_notices"
                )
            };
            (!core_process(&left.0))
                .cmp(&!core_process(&right.0))
                .then_with(|| large_detail(&left.0).cmp(&large_detail(&right.0)))
                .then_with(|| left.1.cmp(&right.1))
                .then_with(|| right.0.cmp(&left.0))
        });
    let Some((field, _, gap)) = largest else {
        return false;
    };
    metrics.insert(field.clone(), gap);
    metrics
        .entry("metrics_fields_omitted")
        .or_insert_with(|| json!([]))
        .as_array_mut()
        .expect("health omitted fields is an array")
        .push(json!(field));
    true
}

fn enforce_health_hard_limit(metrics: &mut serde_json::Map<String, Value>, hard_limit: usize) {
    let previous_omitted = metrics
        .get("root_details_omitted")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let mut omitted_ids = Vec::new();
    while refresh_metrics_bytes(metrics) > hard_limit {
        let removed = metrics
            .get_mut("roots")
            .and_then(Value::as_array_mut)
            .and_then(Vec::pop);
        let Some(root) = removed else { break };
        omitted_ids.push(
            root.get("root_id")
                .or_else(|| root.get("project_root"))
                .cloned()
                .unwrap_or(Value::Null),
        );
        let omitted = metrics
            .get("root_details_omitted")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        metrics.insert(
            "root_details_omitted".into(),
            json!(omitted.saturating_add(1)),
        );
        let gap = metrics
            .entry("root_detail_gap")
            .or_insert_with(|| json!({}));
        gap["omitted"] = json!(true);
        gap["count"] = json!(previous_omitted.saturating_add(omitted_ids.len() as u64));
    }
    if !omitted_ids.is_empty() {
        metrics["root_detail_gap"]["root_ids"] = json!(omitted_ids);
        while refresh_metrics_bytes(metrics) > hard_limit {
            let ids = metrics["root_detail_gap"]["root_ids"]
                .as_array_mut()
                .unwrap();
            if ids.pop().is_none() {
                break;
            }
        }
    }
}

fn protected_health_field(field: &str) -> bool {
    // Status and detail live outside metrics; their envelope is budgeted
    // separately. These fields keep root identity, failures and freshness;
    // existing row/path trims may compact them, but a gap must never replace them.
    field.ends_with("_omitted")
        || matches!(
            field,
            "roots"
                | "root_groups"
                | "root_details_reduced"
                | "cache_roots"
                | "cache_unavailable"
                | "root_count"
                | "index_plane_counts"
                | "actor_count"
                | "warming_roots"
                | "healthy_roots"
                | "root_detail_gap"
                | "data_store_failed"
                | "data_store_failed_roots"
                | "stale"
                | "stale_reason"
                | "age_ms"
                | "snapshot_age_ms"
                | "generated_at_ms"
                | "metrics_bytes"
                | "metrics_fields_omitted"
                | "metrics_over_budget"
        )
}

#[derive(Clone)]
pub struct HealthDiagnosticRollup {
    pub status: HealthStatus,
    pub detail: Option<String>,
    pub busy_roots: usize,
    pub generated_at_ms: Option<u64>,
    /// Publication number of this census; 0 for the placeholder served before
    /// the first one.
    pub generation: u64,
    pub stale_reason: Option<&'static str>,
    pub metrics: Value,
    /// Compact evidence for every root, independent of the public report's
    /// root-count and byte budgets. Freshness metadata travels with the evidence.
    pub findings_metrics: Value,
    index_plane_outages: Vec<index_planes::IndexPlaneOutage>,
    storage_disk: Arc<[storage_disk::Observation]>,
    /// The full memory census `memory.census` serves. It is measured at its
    /// own cadence (see [`HEALTH_MEMORY_CENSUS_INTERVAL_MS`]), so a rollup may
    /// carry forward the census an earlier rollup measured; sharing it by
    /// `Arc` keeps that carry free.
    pub memory_census: Arc<Value>,
    /// When `memory_census` was measured, on the cache clock. `None` until
    /// the rollup that measured it is published, which stamps it with the
    /// publication time.
    pub memory_census_at_ms: Option<u64>,
    /// The census requests (see `HealthRollupCache::census_requests`) that
    /// `memory_census` answers: every request numbered up to this one was
    /// made before the rollup that measured it started.
    pub memory_census_answers: u64,
}

impl HealthDiagnosticRollup {
    pub fn unavailable() -> Self {
        let metrics = json!({
            "actor_count": Value::Null,
            "root_count": Value::Null,
            "index_plane_counts": Value::Null,
            "warming_roots": Value::Null,
            "root_details_omitted": Value::Null,
            "callgraph_repair_entries_60s_total": Value::Null,
            "callgraph_repair_roots_annotated": Value::Null,
            "callgraph_repair_roots_total": Value::Null,
            "callgraph_commits_60s_total": Value::Null,
            "callgraph_pages_or_bytes_written_60s_total": Value::Null,
            "lsp_children": { "spawned": Value::Null, "cwd_gone": Value::Null },
            "lsp": Value::Null,
            "threads": Value::Null,
            "sqlite": Value::Null,
            "children": Value::Null,
            "fds": Value::Null,
            "embedding_backend": {
                "available": Value::Null,
                "last_error": Value::Null,
                "since_ms": Value::Null,
            },
            "memory": memory_rollup_metrics(None),
            "bash_task_retention": {
                "eligible_but_unpruned_rows": Value::Null,
                "eligible_but_unpruned_rows_measured_age_ms": Value::Null,
                "last_sweep_skip_reason": Value::Null,
                "sweeps_skipped_total": crate::db::compression_events::retention_sweep_skip_counts().0,
                "consecutive_skips": crate::db::compression_events::retention_sweep_skip_counts().1,
                "steady_state_ceiling": crate::db::compression_events::BASH_TASK_STEADY_STATE_ROWS,
                "disk_sweeps": serde_json::to_value(crate::bash_background::persisted_gc_health())
                    .unwrap_or(Value::Null),
            },
            "bash_db_schema_hints": Value::Null,
            "bash_task_refusals": Value::Null,
            "mutating_lanes": { "scheduler_busy": true },
            "process_io": crate::process_io::ProcessIoSnapshot::capture().to_value(),
            "roots": Value::Null,
        });
        Self {
            status: HealthStatus::Degraded,
            detail: Some("health diagnostic snapshot is being refreshed".to_string()),
            busy_roots: 0,
            generated_at_ms: None,
            generation: 0,
            stale_reason: Some("not_yet_sampled"),
            findings_metrics: metrics.clone(),
            index_plane_outages: Vec::new(),
            storage_disk: Arc::default(),
            metrics,
            memory_census: Arc::new(placeholder_memory_census()),
            memory_census_at_ms: None,
            memory_census_answers: 0,
        }
    }
}

/// The census served before a full snapshot exists, or when the executor could
/// not be read without contention. Its unmeasured roots are null, but it
/// still carries `process_io` at both census positions: that sample reads only
/// process-wide kernel counters, so it never depends on the actor snapshot.
/// Consumers can rely on the field; `available: false` marks a host or moment
/// where the counters could not be read.
fn placeholder_memory_census() -> Value {
    let process_io = crate::process_io::ProcessIoSnapshot::capture().to_value();
    json!({
        "roots": Value::Null,
        "process": { "process_io": process_io.clone() },
        "process_io": process_io,
    })
}

#[derive(Clone)]
struct PlaneTiming {
    status: String,
    since_ms: u64,
    last_progress_at_ms: u64,
    progress_signature: String,
}

struct RetentionCountSample {
    database: std::sync::Weak<std::sync::Mutex<crate::db::TrackedConnection>>,
    measured_at_ms: u64,
    rows: usize,
}

pub struct HealthRollupCache {
    dependencies: dependencies::Dependencies,
    origin: Instant,
    #[cfg(any(test, feature = "test-hooks"))]
    pub clock_ms: AtomicU64,
    /// Count of completed refresh attempts, including scheduler contention.
    pub refreshes: AtomicU64,
    step_log_at_ms: AtomicU64,
    /// Generation of the newest published census.
    published_generation: AtomicU64,
    /// One more than the highest census generation that a contended refresh
    /// found still being served, or 0 if no refresh has been contended. The
    /// offset lets a contention before the first census mark the placeholder
    /// (generation 0). It only grows, so a reader holding an older census
    /// cannot see it reported fresh after a later recovery.
    stale_through_generation: AtomicU64,
    #[cfg(any(test, feature = "test-hooks"))]
    root_details_assembled: AtomicUsize,
    // Hold this lock only to clone or swap the Arc. Building, reading and
    // dropping its payload outside the lock makes blocking readers cheap.
    snapshot: std::sync::RwLock<Arc<HealthDiagnosticRollup>>,
    plane_timings: std::sync::Mutex<HashMap<(String, &'static str), PlaneTiming>>,
    root_contention: std::sync::Mutex<RootContention>,
    index_plane_outages: index_planes::IndexPlaneOutageTracker,
    storage_disk: storage_disk::StorageDisk,
    allocator: std::sync::Mutex<Option<CachedAllocatorObservation>>,
    allocator_requested: AtomicBool,
    pub health_requested: AtomicBool,
    /// Replaces the measured duration of the rollup's allocator walk when not
    /// `u64::MAX`, so tests can model an expensive walk.
    #[cfg(any(test, feature = "test-hooks"))]
    pub allocator_walk_ms_for_test: AtomicU64,
    retention_count: std::sync::Mutex<Option<RetentionCountSample>>,
    #[cfg(any(test, feature = "test-hooks"))]
    pub retention_count_reads: AtomicU64,
    census_rows: std::sync::Mutex<crate::commands::memory_census::CensusRootRows>,
    /// How many `memory.census` reads have asked for a fresh census. A
    /// rollup that measures the census answers every request counted when it
    /// started (`HealthDiagnosticRollup::memory_census_answers`); while a
    /// request is unanswered, the next rollup measures instead of carrying.
    census_requests: AtomicU64,
    /// `memory.census` reads waiting for a rollup to answer them. While any
    /// wait, a bind-completion wake ends the rollup thread's quiet period too.
    census_waiters: AtomicUsize,
    /// The running rollup thread's wake channel, so a census read can start a
    /// rollup at once. Cleared when the worker shuts down.
    pub census_wake: std::sync::Mutex<Option<std::sync::mpsc::SyncSender<RollupWake>>>,
    /// The generation of each publication, for census reads waiting on one.
    publications: tokio::sync::watch::Sender<u64>,
    /// Full memory censuses measured by rollups.
    #[cfg(any(test, feature = "test-hooks"))]
    census_builds: AtomicU64,
}

impl HealthRollupCache {
    pub fn findings(&self, now_ms: u64) -> Vec<super::diagnostics_findings::Finding> {
        let snapshot = self.published_snapshot();
        let age_ms = snapshot
            .generated_at_ms
            .map(|generated| self.now_ms().saturating_sub(generated));
        // A failed attempt does not invalidate complete evidence from a recent
        // publication. If nothing has been measured yet, report why if known.
        let reason = if age_ms.is_none() && self.census_contended(&snapshot) {
            Some("executor_contended")
        } else {
            snapshot.stale_reason
        };
        super::diagnostics_findings::from_health(
            &snapshot.findings_metrics,
            age_ms,
            reason,
            now_ms,
            &snapshot.index_plane_outages,
        )
    }

    pub fn new() -> Self {
        Self {
            dependencies: dependencies::Dependencies::default(),
            origin: Instant::now(),
            #[cfg(any(test, feature = "test-hooks"))]
            clock_ms: AtomicU64::new(u64::MAX),
            refreshes: AtomicU64::new(0),
            step_log_at_ms: AtomicU64::new(u64::MAX),
            published_generation: AtomicU64::new(0),
            stale_through_generation: AtomicU64::new(0),
            #[cfg(any(test, feature = "test-hooks"))]
            root_details_assembled: AtomicUsize::new(0),
            snapshot: std::sync::RwLock::new(Arc::new(HealthDiagnosticRollup::unavailable())),
            plane_timings: std::sync::Mutex::new(HashMap::new()),
            root_contention: std::sync::Mutex::new(RootContention::default()),
            index_plane_outages: Default::default(),
            storage_disk: Default::default(),
            allocator: std::sync::Mutex::new(None),
            allocator_requested: AtomicBool::new(false),
            health_requested: AtomicBool::new(false),
            #[cfg(any(test, feature = "test-hooks"))]
            allocator_walk_ms_for_test: AtomicU64::new(u64::MAX),
            retention_count: std::sync::Mutex::new(None),
            #[cfg(any(test, feature = "test-hooks"))]
            retention_count_reads: AtomicU64::new(0),
            census_rows: std::sync::Mutex::new(Default::default()),
            census_requests: AtomicU64::new(0),
            census_waiters: AtomicUsize::new(0),
            census_wake: std::sync::Mutex::new(None),
            publications: tokio::sync::watch::Sender::new(0),
            #[cfg(any(test, feature = "test-hooks"))]
            census_builds: AtomicU64::new(0),
        }
    }

    pub fn step_log_due(&self) -> bool {
        let now = self.now_ms();
        let last = self.step_log_at_ms.load(Ordering::Relaxed);
        (last == u64::MAX || now.saturating_sub(last) >= 60_000)
            && self
                .step_log_at_ms
                .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
    }

    pub fn retention_count(
        &self,
        database: Option<&Arc<std::sync::Mutex<crate::db::TrackedConnection>>>,
        now_ms: i64,
    ) -> (Option<usize>, Option<u64>) {
        let mut cached = self
            .retention_count
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let Some(database) = database else {
            *cached = None;
            return (None, None);
        };
        if let Some(sample) = cached.as_ref() {
            let age_ms = self.now_ms().saturating_sub(sample.measured_at_ms);
            if age_ms < HEALTH_RETENTION_COUNT_MAX_AGE_MS
                && sample
                    .database
                    .upgrade()
                    .is_some_and(|old| Arc::ptr_eq(&old, database))
            {
                return (Some(sample.rows), Some(age_ms));
            }
        }
        // COUNT visits every eligible row even with the retention index. A large
        // history must not be recounted every three seconds. Time-based expiry
        // also picks up rows that become eligible without a database write.
        let measured_at_ms = self.now_ms();
        #[cfg(any(test, feature = "test-hooks"))]
        self.retention_count_reads.fetch_add(1, Ordering::Relaxed);
        let rows = crate::db::compression_events::terminal_rows_eligible_count_nonblocking(
            database, now_ms,
        )
        .ok()
        .flatten();
        *cached = rows.map(|rows| RetentionCountSample {
            database: Arc::downgrade(database),
            measured_at_ms,
            rows,
        });
        // Failed or contended reads remain unknown and are retried next tick;
        // never give an old count a fresh timestamp after an unsuccessful read.
        (
            rows,
            rows.map(|_| self.now_ms().saturating_sub(measured_at_ms)),
        )
    }

    /// Assemble outside the cache lock. Returns whether the refresh published.
    pub fn refresh(&self, executor: &Executor, shared_app: &App) -> bool {
        #[cfg(any(test, feature = "test-hooks"))]
        self.root_details_assembled.store(0, Ordering::Relaxed);
        let rollup = build_health_diagnostic_rollup(self, executor, shared_app);
        let published = rollup.is_some();
        self.publish(rollup);
        published
    }

    pub fn refresh_for_test(&self, executor: &Executor, shared_app: &App) {
        // The owned test worker may wait for the scheduler snapshot. Production
        // probes and periodic rollups retain their non-blocking census policy.
        self.publish(Some(build_health_diagnostic_rollup_from_actors(
            self,
            executor,
            shared_app,
            executor.actor_entries(),
        )));
    }

    pub fn publish(&self, rollup: Option<HealthDiagnosticRollup>) {
        if let Some(mut rollup) = rollup {
            // Keep the timestamp with its payload so a reader cannot pair two
            // different publications when a refresh races with a probe.
            rollup.generated_at_ms = Some(self.now_ms());
            rollup.generation = self.published_generation.load(Ordering::Acquire) + 1;
            // A census this rollup measured is as old as the rollup; one it
            // carried forward keeps the time it was measured.
            rollup.memory_census_at_ms = rollup.memory_census_at_ms.or(rollup.generated_at_ms);
            let generation = rollup.generation;
            let rollup = Arc::new(rollup);
            let old = std::mem::replace(
                &mut *self.snapshot.write().unwrap_or_else(|e| e.into_inner()),
                rollup,
            );
            self.published_generation
                .store(generation, Ordering::Release);
            self.publications.send_replace(generation);
            drop(old);
        } else {
            // Mark the census being served now as stale, without touching it.
            self.stale_through_generation.fetch_max(
                self.published_generation.load(Ordering::Acquire) + 1,
                Ordering::AcqRel,
            );
        }
        self.refreshes.fetch_add(1, Ordering::AcqRel);
    }

    #[cfg(any(test, feature = "test-hooks"))]
    pub fn root_details_assembled_for_test(&self) -> usize {
        self.root_details_assembled.load(Ordering::Relaxed)
    }

    fn now_ms(&self) -> u64 {
        #[cfg(any(test, feature = "test-hooks"))]
        {
            let clock_ms = self.clock_ms.load(Ordering::Relaxed);
            if clock_ms != u64::MAX {
                return clock_ms;
            }
        }
        duration_millis_u64(self.origin.elapsed())
    }

    pub fn published_snapshot(&self) -> Arc<HealthDiagnosticRollup> {
        Arc::clone(&self.snapshot.read().unwrap_or_else(|e| e.into_inner()))
    }

    pub fn snapshot(&self) -> (Arc<HealthDiagnosticRollup>, Option<u64>) {
        let snapshot = match self.snapshot.try_read() {
            Ok(snapshot) => Arc::clone(&snapshot),
            Err(std::sync::TryLockError::Poisoned(error)) => Arc::clone(&error.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) => Arc::new(HealthDiagnosticRollup {
                stale_reason: Some("cache_contended"),
                ..HealthDiagnosticRollup::unavailable()
            }),
        };
        let age_ms = snapshot
            .generated_at_ms
            .map(|generated| self.now_ms().saturating_sub(generated));
        (snapshot, age_ms)
    }

    /// Whether a contended refresh has found this census still being served.
    /// Judged by the census's own generation, so a reader holding an older
    /// census never pairs it with a later recovery.
    pub fn census_contended(&self, rollup: &HealthDiagnosticRollup) -> bool {
        rollup.generation < self.stale_through_generation.load(Ordering::Acquire)
    }

    pub fn annotate_plane_timings(&self, root: &str, value: &mut Value) {
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
            .min(u128::from(u64::MAX)) as u64;
        let Some(object) = value.as_object_mut() else {
            return;
        };
        let mut timings = self
            .plane_timings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for plane in ["search_index", "semantic_index", "callgraph_store", "tier2"] {
            let Some(component) = object.get_mut(plane).and_then(Value::as_object_mut) else {
                timings.remove(&(root.to_string(), plane));
                continue;
            };
            let status = component
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_string();
            if plane == "callgraph_store" && status != "building" {
                timings.remove(&(root.to_string(), plane));
                continue;
            }
            let key = (root.to_string(), plane);
            let reported_since_ms = component.get("since_ms").and_then(Value::as_u64);
            let reported_progress_ms = component.get("last_progress_at_ms").and_then(Value::as_u64);
            let progress_signature = serde_json::to_string(component).unwrap_or_default();
            let timing = timings.entry(key).or_insert_with(|| PlaneTiming {
                status: status.clone(),
                since_ms: reported_since_ms.unwrap_or(now_ms),
                last_progress_at_ms: now_ms,
                progress_signature: progress_signature.clone(),
            });
            if timing.status != status {
                timing.status = status;
                timing.since_ms = reported_since_ms.unwrap_or(now_ms);
                timing.last_progress_at_ms = now_ms;
                timing.progress_signature = progress_signature;
            } else if timing.progress_signature != progress_signature {
                timing.last_progress_at_ms = now_ms;
                timing.progress_signature = progress_signature;
            }
            // A plane that dates itself (the data layer's meaning fill
            // records when it started and when it last stored) is reported
            // as it says. The times kept here stand in for a plane that does
            // not: when health first saw its status, and when its object
            // last changed.
            component.insert(
                "since_ms".to_string(),
                json!(reported_since_ms.unwrap_or(timing.since_ms)),
            );
            component.insert(
                "last_progress_at_ms".to_string(),
                json!(reported_progress_ms.unwrap_or(timing.last_progress_at_ms)),
            );
        }
    }

    #[cfg(any(test, feature = "test-hooks"))]
    pub fn refresh_count_for_test(&self) -> u64 {
        self.refreshes.load(Ordering::Acquire)
    }

    /// Count a `memory.census` read that wants current figures, so the next
    /// rollup measures the census. Returns the request's number; a census
    /// whose `memory_census_answers` reaches it was measured after the read.
    pub fn request_census(&self) -> u64 {
        self.allocator_requested.store(true, Ordering::Release);
        self.census_requests.fetch_add(1, Ordering::AcqRel) + 1
    }

    /// Ask the next rollup for a fresh census and return the census served
    /// now, without waiting for one. [`fresh_memory_census`] waits.
    #[cfg(any(test, feature = "test-hooks"))]
    pub fn memory_census(&self) -> Value {
        self.request_census();
        let (snapshot, _) = self.snapshot();
        self.render_memory_census(&snapshot)
    }

    /// How old the census in `snapshot` is, on the cache clock; `None` before
    /// the first census.
    fn census_age_ms(&self, snapshot: &HealthDiagnosticRollup) -> Option<u64> {
        snapshot
            .memory_census_at_ms
            .map(|measured| self.now_ms().saturating_sub(measured))
    }

    fn render_memory_census(&self, snapshot: &HealthDiagnosticRollup) -> Value {
        let mut census = Value::clone(&snapshot.memory_census);
        // The census can be older than the rollup serving it. Its age, and
        // the ages of the measurements inside it, count from when it was
        // measured.
        let census_age_ms = self.census_age_ms(snapshot);
        if let Some(tick) = census
            .get_mut("health_rollup_tick")
            .and_then(Value::as_object_mut)
        {
            tick.insert("age_ms".into(), json!(census_age_ms));
        }
        if let Some(census_age_ms) = census_age_ms.filter(|age| *age > 0) {
            let add_age = |age: Option<&mut Value>| {
                if let Some(age) = age {
                    if let Some(measured) = age.as_u64() {
                        *age = json!(measured.saturating_add(census_age_ms));
                    }
                }
            };
            add_age(
                census
                    .get_mut("process")
                    .and_then(|process| process.get_mut("allocator_observation_age_ms")),
            );
            if let Some(rows) = census.get_mut("roots").and_then(Value::as_object_mut) {
                for row in rows.values_mut() {
                    add_age(row.get_mut("memory_measured_age_ms"));
                }
            }
        }
        census
    }

    /// Whether the next rollup may carry the published census forward instead
    /// of measuring a new one: it covers exactly the roots in `actor_entries`,
    /// every census request made so far was made before the rollup that
    /// measured it, and it is younger than
    /// [`HEALTH_MEMORY_CENSUS_INTERVAL_MS`]. Returns the request count read
    /// now, which a census measured by this rollup answers, and the census to
    /// carry with its measurement time and answered count.
    fn reusable_memory_census(
        &self,
        actor_entries: &[(ProjectRootId, Arc<AppContext>)],
    ) -> (u64, Option<CarriedCensus>) {
        let requests = self.census_requests.load(Ordering::Acquire);
        let published = self.published_snapshot();
        let Some(measured_at_ms) = published.memory_census_at_ms else {
            return (requests, None);
        };
        if requests > published.memory_census_answers
            || published.generation == 0
            || self.now_ms().saturating_sub(measured_at_ms) >= HEALTH_MEMORY_CENSUS_INTERVAL_MS
        {
            return (requests, None);
        }
        // A root that was bound or dropped since must show in the census at
        // once, not after the interval.
        let Some(rows) = published
            .memory_census
            .get("roots")
            .and_then(Value::as_object)
        else {
            return (requests, None);
        };
        let same_roots = rows.len() == actor_entries.len()
            && actor_entries
                .iter()
                .all(|(root_id, _)| rows.contains_key(&root_id.as_path().display().to_string()));
        let carried = same_roots.then(|| CarriedCensus {
            census: Arc::clone(&published.memory_census),
            measured_at_ms,
            answers: published.memory_census_answers,
        });
        (requests, carried)
    }

    /// Start a rollup now for a census read that is waiting, if the rollup
    /// thread runs. A full wake channel already holds a wake, and the thread
    /// ends its quiet period on any wake while a census read waits.
    fn wake_for_census(&self) {
        if let Some(wake) = self
            .census_wake
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
        {
            let _ = wake.try_send(RollupWake::Census);
        }
    }

    fn census_read_waiting(&self) -> bool {
        self.census_waiters.load(Ordering::Acquire) > 0
    }

    #[cfg(any(test, feature = "test-hooks"))]
    pub fn census_builds_for_test(&self) -> u64 {
        self.census_builds.load(Ordering::Relaxed)
    }
}

/// A published census a rollup carries forward instead of measuring.
struct CarriedCensus {
    census: Arc<Value>,
    measured_at_ms: u64,
    answers: u64,
}

/// Counts a census read as waiting for as long as it is alive.
struct CensusWaiter<'a>(&'a HealthRollupCache);

impl<'a> CensusWaiter<'a> {
    fn new(cache: &'a HealthRollupCache) -> Self {
        cache.census_waiters.fetch_add(1, Ordering::AcqRel);
        Self(cache)
    }
}

impl Drop for CensusWaiter<'_> {
    fn drop(&mut self) {
        self.0.census_waiters.fetch_sub(1, Ordering::AcqRel);
    }
}

/// The memory census for a `memory.census` read, at most one rollup old when
/// the rollup thread can provide one in time.
///
/// A census measured within the last rollup interval is returned at once.
/// An older one (or none yet) wakes the rollup thread for an immediate
/// rollup and waits until a census measured after this read started is
/// published, but no later than `deadline` less
/// [`MEMORY_CENSUS_REPLY_MARGIN`]. If none arrives in time, the census served
/// then is returned with its age, as any census is.
pub async fn fresh_memory_census(cache: &HealthRollupCache, deadline: Instant) -> Value {
    let snapshot = cache.published_snapshot();
    let current = cache
        .census_age_ms(&snapshot)
        .is_some_and(|age| age <= duration_millis_u64(HEALTH_ROLLUP_TTL));
    if current && !cache.allocator_breakdown_due() {
        return cache.render_memory_census(&snapshot);
    }
    let ticket = cache.request_census();
    let Some(wait_until) = deadline.checked_sub(MEMORY_CENSUS_REPLY_MARGIN) else {
        return cache.render_memory_census(&snapshot);
    };
    let _waiter = CensusWaiter::new(cache);
    // Subscribe before waking, so a publication between the wake and the
    // first wait is still seen.
    let mut publications = cache.publications.subscribe();
    cache.wake_for_census();
    loop {
        let snapshot = cache.published_snapshot();
        if snapshot.memory_census_answers >= ticket {
            return cache.render_memory_census(&snapshot);
        }
        match tokio::time::timeout_at(
            tokio::time::Instant::from_std(wait_until),
            publications.changed(),
        )
        .await
        {
            Ok(Ok(())) => {}
            // Out of time, or the cache is going away: serve what is there.
            Ok(Err(_)) | Err(_) => return cache.render_memory_census(&cache.published_snapshot()),
        }
    }
}

/// When a `memory.census` request must be answered by: its `deadline_ms`, or
/// [`MEMORY_CENSUS_DEFAULT_BUDGET`] after `received_at` when it names none.
pub fn memory_census_deadline(body: Option<&Value>, received_at: Instant) -> Instant {
    body.and_then(reply_tracking::client_deadline)
        .unwrap_or_else(|| received_at + MEMORY_CENSUS_DEFAULT_BUDGET)
}

/// Owned test rendezvous for publishing a rollup after configure has committed.
/// A probe-backed worker refreshes only on explicit requests, so a later periodic
/// census cannot replace the acknowledged snapshot before the wire assertion.
#[doc(hidden)]
#[derive(Clone, Default)]
pub struct SubcTestHealthRollupProbe {
    wake: Arc<std::sync::Mutex<Option<std::sync::mpsc::SyncSender<RollupWake>>>>,
    requests: Arc<std::sync::Mutex<Vec<tokio::sync::oneshot::Sender<()>>>>,
}

impl SubcTestHealthRollupProbe {
    #[doc(hidden)]
    pub fn new() -> Self {
        Self::default()
    }

    #[doc(hidden)]
    pub fn request_refresh(&self) -> tokio::sync::oneshot::Receiver<()> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.requests.lock().unwrap().push(tx);
        self.wake
            .lock()
            .unwrap()
            .as_ref()
            .expect("health worker started")
            .send(RollupWake::Refresh)
            .expect("health worker running");
        rx
    }
}

/// A message to the rollup thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RollupWake {
    /// Something changed (a bind completed); refresh after the quiet period.
    Refresh,
    /// A health read found the cached rollup older than its TTL.
    Health,
    /// A `memory.census` read waits for a census; refresh now.
    Census,
    Stop,
}

pub struct HealthRollupWorker {
    wake_tx: std::sync::mpsc::SyncSender<RollupWake>,
    cache: Arc<HealthRollupCache>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl HealthRollupWorker {
    pub(super) fn start_for_session(
        cache: Arc<HealthRollupCache>,
        executor: Arc<Executor>,
        shared_app: Arc<App>,
        lifecycle_probe: Option<&super::SubcTestLifecycleProbe>,
    ) -> Self {
        match lifecycle_probe.and_then(|probe| probe.health_rollup.clone()) {
            Some(probe) => Self::start_with_test_probe(cache, executor, shared_app, probe),
            None => Self::start(cache, executor, shared_app),
        }
    }

    fn start_with_test_probe(
        cache: Arc<HealthRollupCache>,
        executor: Arc<Executor>,
        shared_app: Arc<App>,
        probe: SubcTestHealthRollupProbe,
    ) -> Self {
        let (wake_tx, wake_rx) = std::sync::mpsc::sync_channel(1);
        *probe.wake.lock().unwrap() = Some(wake_tx.clone());
        let worker_cache = Arc::clone(&cache);
        let join = std::thread::Builder::new()
            .name("aft-health-rollup".to_string())
            .spawn(move || {
                // Census wakes are not registered for this worker: it refreshes
                // only for probe requests, and a census read waits out its bound.
                while let Ok(wake) = wake_rx.recv() {
                    if wake == RollupWake::Stop {
                        break;
                    }
                    let requests = std::mem::take(&mut *probe.requests.lock().unwrap());
                    if requests.is_empty() {
                        continue;
                    }
                    worker_cache.refresh_for_test(&executor, &shared_app);
                    // Tickets are taken before assembly, not after publication:
                    // a request arriving mid-census needs a subsequent rollup.
                    for request in requests {
                        let _ = request.send(());
                    }
                }
            })
            .expect("spawn test health rollup worker");
        Self {
            wake_tx,
            cache,
            join: Some(join),
        }
    }

    pub fn start(
        cache: Arc<HealthRollupCache>,
        executor: Arc<Executor>,
        shared_app: Arc<App>,
    ) -> Self {
        Self::start_with_interval(cache, executor, shared_app, demand::BACKGROUND_INTERVAL)
    }

    pub fn start_with_interval(
        cache: Arc<HealthRollupCache>,
        executor: Arc<Executor>,
        shared_app: Arc<App>,
        interval: Duration,
    ) -> Self {
        let (wake_tx, wake_rx) = std::sync::mpsc::sync_channel(1);
        *cache
            .census_wake
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(wake_tx.clone());
        let worker_cache = Arc::clone(&cache);
        let mut retries = 0;
        let join = std::thread::Builder::new()
            .name("aft-health-rollup".to_string())
            .spawn(move || 'worker: loop {
                worker_cache
                    .health_requested
                    .store(false, Ordering::Release);
                let published = worker_cache.refresh(&executor, &shared_app);
                // Bind completions can arrive during a rollup. A queued request
                // must not start another full census immediately; the interval
                // is a quiet period after a successful refresh. A
                // census read that waits is answered now; a health liveness
                // read can shorten the slow cadence to HEALTH_ROLLUP_TTL. A
                // failed scheduler snapshot gets a few short retries first.
                let completed = Instant::now();
                let next_refresh =
                    completed + demand::next_background_delay(interval, published, &mut retries);
                loop {
                    let next = if worker_cache.health_requested.load(Ordering::Acquire) {
                        next_refresh.min(completed + HEALTH_ROLLUP_TTL)
                    } else {
                        next_refresh
                    };
                    let remaining = next.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        break;
                    }
                    match wake_rx.recv_timeout(remaining) {
                        Ok(RollupWake::Census) => break,
                        // The one-slot channel may have held a bind wake when
                        // the census read tried to send its own.
                        Ok(RollupWake::Refresh | RollupWake::Health)
                            if worker_cache.census_read_waiting() =>
                        {
                            break
                        }
                        Ok(RollupWake::Refresh | RollupWake::Health) => continue,
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => break,
                        Ok(RollupWake::Stop)
                        | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break 'worker,
                    }
                }
            })
            .expect("spawn health rollup worker");
        Self {
            wake_tx,
            cache,
            join: Some(join),
        }
    }

    pub fn request_refresh(&self) {
        let _ = self.wake_tx.try_send(RollupWake::Refresh);
    }

    /// Stop the worker. The wait is capped: the worker may be in the middle of
    /// a rollup, which probes every root and language server, and this runs
    /// on the exit path, where each unbounded wait eats into the time the
    /// daemon allows a draining module to exit. Dropping the sender ends the
    /// worker at its next wait even if the stop message does not fit in the
    /// one-slot channel, so a worker that outlives the cap still stops.
    pub fn shutdown(self) {
        let Self {
            wake_tx,
            cache,
            join,
        } = self;
        // The cache's copy of the sender would keep the channel open; take it
        // first so dropping ours disconnects the worker.
        cache
            .census_wake
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        let _ = wake_tx.try_send(RollupWake::Stop);
        drop(wake_tx);
        let Some(join) = join else {
            return;
        };
        let deadline = Instant::now() + HEALTH_ROLLUP_SHUTDOWN_WAIT;
        while !join.is_finished() {
            if Instant::now() >= deadline {
                log::info!(
                    "subc attach: health rollup still running after {} ms; not waiting for it",
                    HEALTH_ROLLUP_SHUTDOWN_WAIT.as_millis()
                );
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let _ = join.join();
    }
}

/// Cap on waiting for the health rollup worker to stop at connection end.
const HEALTH_ROLLUP_SHUTDOWN_WAIT: Duration = Duration::from_millis(200);

/// Tag for `allocator_slack_bytes` in the health rollup: the figure is
/// allocator address space (mapped minus in-use), not resident memory. It kept
/// its name for existing readers; the full meaning is
/// `crate::memory::ALLOCATOR_SLACK_LABEL`, carried by status and the census.
pub const ALLOCATOR_SLACK_KIND: &str = "address_space_not_resident";

/// Build the compact memory rollup from pre-aggregated root counters. Rich
/// subsystem detail is never constructed for roots omitted by the top-N cap.
pub fn memory_rollup_metrics(snapshot: Option<crate::memory::MemoryRollupSnapshot>) -> Value {
    let Some(snapshot) = snapshot else {
        return json!({
            "status": "busy",
            "roots": Value::Null,
            "roots_total": Value::Null,
            "roots_omitted": Value::Null,
            "roots_omitted_bytes": Value::Null,
            "rss_bytes": Value::Null,
            "phys_footprint_bytes": Value::Null,
            "total_attributed_bytes": Value::Null,
            "sqlite_bytes": Value::Null,
            "allocator_slack_bytes": Value::Null,
            "allocator_slack_kind": ALLOCATOR_SLACK_KIND,
            "allocator_slack_measured": false,
            "allocator_observation_age_ms": Value::Null,
            "last_relief_allocator_accounting_bytes": Value::Null,
            "last_relief_rss_drop_bytes": Value::Null,
        });
    };
    let per_root: Value = snapshot
        .roots
        .iter()
        .map(|(root, detail)| {
            let mut row = json!({
                "attributed_bytes": detail.attributed_bytes,
                "status": detail.status,
            });
            if detail.standing == Some(true) {
                row["standing"] = Value::Bool(true);
            }
            if let Some(age_ms) = detail.measured_age_ms {
                // The rollup may reuse an earlier index walk; name its age so
                // a reused figure is never read as a fresh one.
                row["memory_measured_age_ms"] = json!(age_ms);
            }
            (root.clone(), row)
        })
        .collect::<serde_json::Map<String, Value>>()
        .into();
    let relief = crate::memory::last_allocator_relief();
    let result = json!({
        "status": snapshot.roots_status,
        "roots": per_root,
        "roots_total": snapshot.roots_total,
        "roots_omitted": snapshot.roots_omitted,
        "roots_omitted_bytes": snapshot.roots_omitted_bytes,
        "rss_bytes": snapshot.process.rss_bytes,
        // Zero means either measured zero slack or unavailable allocator counters;
        // the sibling boolean disambiguates "no slack" from "unmeasurable".
        "allocator_slack_bytes": snapshot.process.allocator.retained_slack_bytes.unwrap_or(0),
        "allocator_slack_kind": ALLOCATOR_SLACK_KIND,
        "allocator_slack_measured": snapshot.process.allocator_slack_measured,
        "allocator_observation_age_ms": snapshot.process.allocator_observation_age_ms,
        // Allocator accounting is separate from the observed RSS drop.
        "last_relief_allocator_accounting_bytes": relief.accounting_bytes,
        "last_relief_rss_drop_bytes": relief.rss_drop_bytes,
        // Headline number: excludes reclaimable pages RSS still counts.
        "phys_footprint_bytes": snapshot.process.phys_footprint_bytes,
        "total_attributed_bytes": snapshot.process.total_attributed_bytes,
        "sqlite_bytes": snapshot.process.sqlite.memory_used_bytes,
    });
    #[cfg(target_os = "linux")]
    let result = {
        let mut result = result;
        if let Some(stats) = &snapshot.process.allocator.jemalloc {
            result["jemalloc"] = json!(stats);
        }
        result
    };
    result
}

fn mutating_lanes_metrics(executor: &Executor) -> Value {
    match executor.try_mutating_lane_snapshots() {
        Some(snapshots) => render_mutating_lanes(snapshots),
        None => json!({ "scheduler_busy": true }),
    }
}

fn render_mutating_lanes(snapshots: Vec<crate::executor::MutatingLaneSnapshot>) -> Value {
    Value::Array(
        snapshots
            .into_iter()
            .map(|snapshot| {
                json!({
                    "root": snapshot.root_id.as_path().to_string_lossy(),
                    "request_id": snapshot.request_id,
                    "job": snapshot.command,
                    "started_age_ms": snapshot.started_age_ms,
                })
            })
            .collect(),
    )
}

pub fn insert_lifecycle_metrics(
    metrics: &mut Value,
    snapshot: crate::lifecycle_census::LifecycleCensusSnapshot,
) {
    // Explicit status reads need all roots, and status notifications look up
    // their own root in the cached census. Bound only health's rendering,
    // before constructing any per-root JSON values.
    let census = json!({
        "lsp": health_lsp_metrics(snapshot.lsp),
        "threads": snapshot.threads,
        "sqlite": health_sqlite_metrics(snapshot.sqlite),
        "children": snapshot.children,
        "fds": snapshot.fds,
    });
    let Some(target) = metrics.as_object_mut() else {
        return;
    };
    let Some(census) = census.as_object() else {
        return;
    };
    for (key, value) in census {
        target.insert(key.clone(), value.clone());
    }
}

/// Health names the unattributed SQLite openers by seam only. Their reasons are
/// a fixed, documented list (`db::lifecycle::SQLITE_UNINSTRUMENTED_OPENERS`,
/// shown in full by status reads), and repeating that prose in every report
/// pushed even a one-root report over the health budget, which then replaced
/// the whole section, connection counts included, with a gap.
fn health_sqlite_metrics(sqlite: crate::db::SqliteConnectionSnapshot) -> Value {
    let seams = crate::db::lifecycle::SQLITE_UNINSTRUMENTED_OPENERS
        .iter()
        .map(|opener| opener.seam)
        .collect::<Vec<_>>();
    json!({
        "open_connections": sqlite.open_connections,
        "open_by_store": sqlite.open_by_store,
        "uninstrumented_openers": seams,
        "wal_checkpoint_lag_events": sqlite.wal_checkpoint_lag_events,
        "wal_high_water_frames": sqlite.wal_high_water_frames,
    })
}

const HEALTH_LSP_APPLICABILITY_ROOT_CAP: usize = 6;

pub fn health_lsp_metrics(mut lsp: crate::lifecycle_census::LspCensus) -> Value {
    let mut roots = std::mem::take(&mut lsp.applicability_by_root)
        .into_iter()
        .collect::<Vec<_>>();
    let mut totals = crate::lsp::manager::ApplicabilityMetrics::default();
    for (_, root) in &roots {
        macro_rules! sum {
            ($($field:ident),+ $(,)?) => {$(
                totals.$field = totals.$field.saturating_add(root.$field);
            )+};
        }
        sum!(
            hits,
            misses,
            coalesced_hits,
            retained_content_batches,
            retained_topology_batches,
            warm_validations,
            warm_validation_micros,
            warm_validation_dependency_count,
            dependency_count,
            full_walks,
            full_walk_micros,
            absorbed_triggers,
        );
        for (reason, count) in &root.invalidations {
            let total = totals.invalidations.entry(reason).or_default();
            *total = total.saturating_add(*count);
        }
    }
    roots.sort_unstable_by(|(left_path, left), (right_path, right)| {
        right
            .full_walk_micros
            .cmp(&left.full_walk_micros)
            .then_with(|| right.misses.cmp(&left.misses))
            .then_with(|| left_path.cmp(right_path))
    });
    let roots_total = roots.len();
    let roots_omitted = roots_total.saturating_sub(HEALTH_LSP_APPLICABILITY_ROOT_CAP);
    let by_root = roots
        .into_iter()
        .take(HEALTH_LSP_APPLICABILITY_ROOT_CAP)
        .map(|(path, counters)| (abbreviated_health_path(&path), json!(counters)))
        .collect::<serde_json::Map<_, _>>();
    let mut summary = serde_json::to_value(lsp).expect("LSP census serializes");
    summary["applicability_by_root"] = Value::Object(by_root);
    summary["applicability_totals"] = json!(totals);
    summary["applicability_roots_total"] = json!(roots_total);
    summary["applicability_roots_omitted"] = json!(roots_omitted);
    summary
}

pub fn dispatch_liveness_metrics(executor: &Executor) -> Value {
    match executor.try_dispatch_liveness_snapshot() {
        Some(snapshot) => json!({
            "interactive": {
                "queued": snapshot.interactive.queued,
                "oldest_age_ms": snapshot.interactive.oldest_age_ms,
            },
            "maintenance": {
                "queued": snapshot.maintenance.queued,
                "oldest_age_ms": snapshot.maintenance.oldest_age_ms,
            },
            "running": {
                "interactive": snapshot.running.interactive,
                "maintenance": snapshot.running.maintenance,
                "oldest_worker_owned_maintenance_age_ms": snapshot
                    .running
                    .oldest_worker_owned_maintenance_age_ms,
                "completion_owned": {
                    "interactive": snapshot.running.completion_owned_interactive,
                    "maintenance": snapshot.running.completion_owned_maintenance,
                },
                "phantom": {
                    "interactive": snapshot.running.phantom_interactive,
                    "maintenance": snapshot.running.phantom_maintenance,
                },
            },
            "phantom_running_maintenance": snapshot.phantom_running_maintenance,
            "interactive_reserve": snapshot.interactive_reserve,
            "maintenance_cap": snapshot.maintenance_cap,
        }),
        None => json!({ "scheduler_busy": true }),
    }
}

fn bash_db_hint_metrics() -> Value {
    #[cfg(unix)]
    {
        crate::bash_db_hints::metrics()
    }
    #[cfg(not(unix))]
    {
        Value::Null
    }
}

pub fn bash_task_retention_metrics(cache: &HealthRollupCache, shared_app: &App) -> Value {
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let now_ms = i64::try_from(now_ms).unwrap_or(i64::MAX);
    let database = shared_app.db();
    let (eligible_but_unpruned_rows, measured_age_ms) =
        cache.retention_count(database.as_ref(), now_ms);
    let last_sweep_skip_reason = database.as_ref().and_then(|db| {
        crate::db::compression_events::last_retention_sweep_skip_reason(db)
            .map(|reason| reason.as_str())
    });
    let (sweeps_skipped_total, consecutive_skips) =
        crate::db::compression_events::retention_sweep_skip_counts();
    json!({
        "eligible_but_unpruned_rows": eligible_but_unpruned_rows,
        "eligible_but_unpruned_rows_measured_age_ms": measured_age_ms,
        "last_sweep_skip_reason": last_sweep_skip_reason,
        "sweeps_skipped_total": sweeps_skipped_total,
        "consecutive_skips": consecutive_skips,
        "steady_state_ceiling": crate::db::compression_events::BASH_TASK_STEADY_STATE_ROWS,
        // Progress of the sweep over persisted task folders, per storage root.
        "disk_sweeps": serde_json::to_value(crate::bash_background::persisted_gc_health())
            .unwrap_or(Value::Null),
    })
}

pub fn build_health_diagnostic_rollup(
    cache: &HealthRollupCache,
    executor: &Executor,
    shared_app: &App,
) -> Option<HealthDiagnosticRollup> {
    Some(build_health_diagnostic_rollup_from_actors(
        cache,
        executor,
        shared_app,
        // The scheduler lock protects the actor list. A missed census skips
        // root observations until the next refresh that can snapshot the list.
        executor.try_actor_entries()?,
    ))
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
#[path = "health_rollup_bench.rs"]
mod rollup_bench;

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
#[path = "health/rollup_stage_profile.rs"]
mod rollup_stage_profile;

#[cfg(all(test, target_os = "linux"))]
#[path = "health/memory_engine_profile.rs"]
mod memory_engine_profile;

macro_rules! rollup_mark {
    ($timer:ident, $step:literal) => {
        $timer.mark($step);
    };
}

/// Storage roots resolved once per rollup tick. Every context in one tick
/// that names the same configured storage and cache roots resolves to the
/// same directories, so resolving once per distinct configuration keeps a
/// many-root tick off realpath/getcwd instead of re-resolving once per
/// context. The resolved values are identical to calling
/// [`crate::storage_path::storage_dir`] and [`crate::root_cache::cache_root`]
/// directly: the memo is keyed by the exact configured spellings and dropped
/// with the tick, so a reconfiguration on the next tick resolves afresh.
#[derive(Default)]
struct TickStoragePaths {
    storage: HashMap<Option<std::path::PathBuf>, std::path::PathBuf>,
    cache: HashMap<(Option<std::path::PathBuf>, Option<std::path::PathBuf>), std::path::PathBuf>,
}

impl TickStoragePaths {
    fn storage_dir(&mut self, configured: Option<&std::path::Path>) -> std::path::PathBuf {
        let key = configured.map(std::path::Path::to_path_buf);
        if let Some(hit) = self.storage.get(&key) {
            return hit.clone();
        }
        let resolved = crate::storage_path::storage_dir(configured);
        self.storage.insert(key, resolved.clone());
        resolved
    }

    fn cache_dir(&mut self, config: &crate::config::Config) -> std::path::PathBuf {
        let key = (config.storage_dir.clone(), config.cache_dir.clone());
        if let Some(hit) = self.cache.get(&key) {
            return hit.clone();
        }
        let resolved = crate::root_cache::cache_root(config);
        self.cache.insert(key, resolved.clone());
        resolved
    }
}

/// The unavailable code of each context whose cache location is unavailable,
/// keyed by its cache root. The reason is read once per context: a recovery
/// can clear it at any moment, so a second read may find nothing. The
/// description computes the cache root too, so a tick that already resolved
/// it passes both together instead of resolving the same root twice.
pub fn cache_unavailable_codes<'a>(
    contexts: impl Iterator<Item = &'a AppContext>,
    mut describe: impl FnMut(&AppContext) -> Option<(std::path::PathBuf, String)>,
) -> std::collections::BTreeMap<std::path::PathBuf, &'static str> {
    contexts
        .filter_map(|ctx| {
            let (cache_dir, reason) = describe(ctx)?;
            Some((cache_dir, crate::root_cache::unavailable_code(&reason)))
        })
        .collect()
}

pub fn build_health_diagnostic_rollup_from_actors(
    cache: &HealthRollupCache,
    executor: &Executor,
    shared_app: &App,
    actor_entries: Vec<(ProjectRootId, Arc<AppContext>)>,
) -> HealthDiagnosticRollup {
    // The rollup measures the memory census; the allocation tracer names it
    // for what measuring allocates.
    let _alloc_label = crate::alloc_trace::scope(crate::alloc_trace::Label::CENSUS, None);
    let mut timer = RollupStepTimer::new();
    struct RootCandidate {
        root_label: String,
        health: RootHealthSnapshot,
        backend_failure: Option<crate::semantic_index::EmbeddingBackendBuildHealth>,
        busy: bool,
        fully_ready: bool,
        attributed_bytes: u64,
        repair_entries_60s: Option<u64>,
        watcher: Option<crate::context::WatcherCountersSnapshot>,
        disclaim_privacy: Option<bool>,
        standing: Option<StandingHealthEntry>,
        diagnostics_evidence: Value,
        refresh_counts: Option<crate::data_layer::checkout::RefreshCounts>,
    }

    let lifecycle_contexts = actor_entries
        .iter()
        .map(|(_, context)| Arc::clone(context))
        .collect::<Vec<_>>();
    // Decided before the roots are visited: a carried census needs no
    // per-root census rows.
    let (census_requests, reused_census) = cache.reusable_memory_census(&actor_entries);
    let measure_census = reused_census.is_none();
    let standing_entries = standing_health_entries(&actor_entries);
    rollup_mark!(timer, "standing roots / database open");
    let mut standing_matched = vec![false; standing_entries.len()];
    let actor_count = actor_entries.len();
    let mut memory_roots = std::collections::BTreeMap::new();
    let mut census_roots = std::collections::BTreeMap::new();
    let mut census_ages = std::collections::BTreeMap::new();
    let mut candidates = Vec::with_capacity(actor_count.saturating_add(standing_entries.len()));
    let mut index_plane_counts = index_planes::IndexPlaneCounts::default();
    let mut repair_roots_annotated = 0usize;
    let mut embedding_backend_available = true;
    let mut embedding_backend_paused_until_ms: Option<u64> = None;
    let mut embedding_backend_down = false;
    let mut embedding_backend_only_planned_pauses = true;
    let mut embedding_backend_last_error = None;
    let mut embedding_backend_since_ms = None;
    let mut task_storage_roots = std::collections::HashSet::new();
    let mut bash_task_refusals = Vec::new();
    // Process-wide storage paths cannot change mid-tick: every context that
    // names the same configured roots shares the resolution below instead of
    // repeating its realpath and current-directory probes once per context.
    let mut tick_paths = TickStoragePaths::default();
    for (root_id, ctx) in actor_entries {
        let config = ctx.config();
        let storage = tick_paths.storage_dir(config.storage_dir.as_deref());
        if task_storage_roots.insert(storage.clone()) {
            // Refused tasks are named health diagnostics, not a reason to
            // disable shell execution for every route sharing this daemon.
            bash_task_refusals.extend(
                crate::persisted_format::refusals_under(&storage)
                    .into_iter()
                    .filter(|refusal| {
                        refusal.store == crate::persisted_format::PersistedStore::BashTask
                    })
                    .map(|refusal| {
                        json!({
                            "code": crate::persisted_format::CODE,
                            "path": refusal.path.display().to_string(),
                            "found": refusal.found,
                            "supported": refusal.supported,
                            "message": refusal.to_string(),
                        })
                    }),
            );
        }
        let root_label = root_id.as_path().display().to_string();
        let standing_index = standing_entries.iter().position(|entry| {
            entry
                .root_id
                .as_ref()
                .is_some_and(|entry_root| entry_root == &root_id)
        });
        if let Some(index) = standing_index {
            standing_matched[index] = true;
        }
        let standing = standing_index.map(|index| standing_entries[index].clone());
        let memory_key = standing
            .as_ref()
            .and_then(|entry| entry.artifact_key.clone())
            .unwrap_or_else(|| root_label.clone());
        rollup_mark!(timer, "root setup / retention scheduling");
        let (census_memory, memory) = ctx.memory_root_snapshot_and_rollup();
        rollup_mark!(timer, "per-root memory census");
        if measure_census {
            census_ages.insert(root_label.clone(), memory.measured_age_ms);
            census_roots.insert(root_label.clone(), census_memory);
        }
        let memory = if standing.is_some() {
            memory.with_standing()
        } else {
            memory
        };
        let attributed_bytes = memory.attributed_bytes;
        memory_roots.insert(memory_key, memory);

        let project_key =
            crate::root_identity::key::artifact_cache_key_memoized_only(root_id.as_path());
        let artifact_key = standing
            .as_ref()
            .and_then(|entry| entry.artifact_key.as_deref())
            .or(project_key.as_deref());
        let repair_entries_60s = artifact_key.and_then(|_| {
            repair_roots_annotated = repair_roots_annotated.saturating_add(1);
            None::<u64>
        });
        let backend = ctx.semantic_backend_health_snapshot();
        if !backend.available {
            embedding_backend_available = false;
            embedding_backend_only_planned_pauses &=
                backend.pause_cause == Some(crate::synapse_embed::PauseCause::LanePaused);
            if let Some(until) = backend.paused_until_ms {
                embedding_backend_paused_until_ms =
                    Some(embedding_backend_paused_until_ms.map_or(until, |old| old.max(until)));
            } else {
                embedding_backend_down = true;
            }
            let replace_error = embedding_backend_since_ms
                .is_none_or(|since| backend.since_ms.is_some_and(|candidate| candidate <= since));
            if replace_error {
                embedding_backend_last_error = backend.last_error;
            }
            embedding_backend_since_ms = match (embedding_backend_since_ms, backend.since_ms) {
                (Some(current), Some(candidate)) => Some(current.min(candidate)),
                (current, candidate) => current.or(candidate),
            };
        }
        let backend_failure =
            crate::semantic_index::embedding_backend_build_health(root_id.as_path())
                .filter(|_| crate::synapse_embed::lane_pause_for_root(root_id.as_path()).is_none());
        if let Some(backend) = &backend_failure {
            embedding_backend_available = false;
            embedding_backend_down = true;
            if embedding_backend_since_ms.is_none_or(|since| backend.since_ms <= since) {
                embedding_backend_last_error = Some(backend.last_error.clone());
            }
            embedding_backend_since_ms = Some(
                embedding_backend_since_ms
                    .map_or(backend.since_ms, |since| since.min(backend.since_ms)),
            );
        }
        rollup_mark!(timer, "root disk probes / callgraph");
        // The cache root is resolved once per tick and shared by every
        // context on the same root.
        let cache_dir = tick_paths.cache_dir(&config);
        let health_summary = ctx.try_health_summary_for_root(Some(&cache_dir));
        rollup_mark!(timer, "index readiness / view status");
        let busy = health_summary.is_busy();
        let fully_ready = health_summary.is_fully_ready();
        let health = health_summary.into_snapshot(root_id.as_path());
        index_plane_counts.add_root(
            &health,
            Some(config.indexes),
            ctx.artifact_identity_provisional_reason().as_deref(),
            backend_failure.is_some(),
            ctx.has_meaning_opener(),
        );
        candidates.push(RootCandidate {
            refresh_counts: root_evidence::refresh_counts(&ctx),
            root_label,
            health,
            backend_failure,
            busy,
            fully_ready,
            attributed_bytes,
            repair_entries_60s,
            watcher: Some(ctx.watcher_counters().snapshot()),
            disclaim_privacy: Some(ctx.config().bash.disclaim_privacy),
            standing,
            diagnostics_evidence: json!({
                "database_open_failed": ctx.database_runtime_failed(),
                "lsp_start_failures": ctx.try_lsp().map(|lsp| lsp.cached_start_failure_counts()),
            }),
        });
        rollup_mark!(timer, "root summary assembly");
    }

    // A refusal can prevent an entry from owning an actor. Keep it visible in
    // the same health table, but do not invent a second memory aggregation row.
    for (index, standing) in standing_entries.into_iter().enumerate() {
        if standing_matched[index] {
            continue;
        }
        let health = unhosted_standing_health_snapshot(&standing);
        index_plane_counts.add_root(&health, None, None, false, false);
        candidates.push(RootCandidate {
            refresh_counts: None,
            root_label: health.project_root.clone(),
            disclaim_privacy: None,
            health,
            backend_failure: None,
            busy: false,
            fully_ready: false,
            attributed_bytes: 0,
            repair_entries_60s: None,
            watcher: None,
            standing: Some(standing),
            diagnostics_evidence: Value::Null,
        });
    }

    let root_snapshots = candidates
        .iter()
        .map(|candidate| (candidate.root_label.as_str(), candidate.busy))
        .collect::<Vec<_>>();
    let busy_roots = root_snapshots.iter().filter(|(_, busy)| *busy).count();
    let degraded_busy_roots = cache
        .root_contention
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .observe(&root_snapshots, cache.now_ms());
    let disk_full_detail = candidates
        .iter()
        .map(|candidate| &candidate.health)
        .find_map(index_planes::disk_full_detail)
        .map(str::to_owned);
    let warming_roots = candidates
        .iter()
        .filter(|candidate| !candidate.busy && !candidate.fully_ready)
        .count();
    // Roots whose data-layer checkout could not bind, build or refresh, or
    // whose store a newer build wrote. Present only while the data layer
    // runs.
    let data_store_failures =
        DataStoreFailedRoots::collect(candidates.iter().filter_map(|candidate| {
            let store = candidate.health.data_store.as_ref()?;
            Some((candidate.health.project_root.as_str(), store))
        }));
    let standing_refusals = candidates
        .iter()
        .filter(|candidate| {
            candidate
                .standing
                .as_ref()
                .and_then(|entry| entry.refusal.as_ref())
                .is_some()
        })
        .count();
    let healthy_candidate = |candidate: &RootCandidate| {
        candidate.fully_ready
            && candidate
                .standing
                .as_ref()
                .is_none_or(|standing| standing.refusal.is_none())
            && candidate.health.cache_unavailable_reason.is_none()
            && candidate.health.view_load_failures.is_empty()
            && candidate.health.view_load_failure_last.is_none()
            && candidate.health.suspended_domains.is_empty()
            && candidate.health.data_store.as_ref().is_none_or(|store| {
                store.failure.is_none()
                    && store.error.is_none()
                    && store.reason.is_none_or(|reason| reason == "not_bound")
                    && store.skipped_folders == 0
            })
            && candidate
                .health
                .bash
                .as_ref()
                .is_none_or(|bash| bash.project_replay_failures.is_empty())
            && !health_failure_evidence(&candidate.diagnostics_evidence)
            && candidate
                .watcher
                .as_ref()
                .is_none_or(|watcher| !health_failure_evidence(&json!(watcher)))
    };
    let ordinary_candidate =
        |candidate: &RootCandidate| healthy_candidate(candidate) && candidate.standing.is_none();
    let healthy_roots = candidates
        .iter()
        .filter(|candidate| healthy_candidate(candidate))
        .count();
    let root_count = candidates.len();
    let index_plane_outages = cache
        .index_plane_outages
        .observe(&index_plane_counts, cache.now_ms());
    candidates.sort_by(|left, right| {
        ordinary_candidate(left)
            .cmp(&ordinary_candidate(right))
            .then_with(|| {
                right
                    .attributed_bytes
                    .cmp(&left.attributed_bytes)
                    .then_with(|| left.root_label.cmp(&right.root_label))
            })
    });
    // Only fields used by diagnosis are copied for all roots. Rich health and
    // memory rendering stays capped, without discarding evidence for diagnosis.
    let diagnostics_roots = candidates
        .iter()
        .map(|candidate| root_findings_evidence(&candidate.health, &candidate.diagnostics_evidence))
        .collect::<Vec<_>>();
    let mut selected = 0;
    let roots: Vec<(String, Value)> = candidates
        .into_iter()
        .filter(|candidate| {
            // The normal detail cap bounds healthy rendering only. A small
            // actor's failure must not disappear behind larger healthy actors.
            let keep = !ordinary_candidate(candidate) || selected < HEALTH_ROOT_DETAIL_CAP;
            selected += usize::from(keep);
            keep
        })
        .map(|candidate| {
            #[cfg(any(test, feature = "test-hooks"))]
            cache.root_details_assembled.fetch_add(1, Ordering::Relaxed);
            let mut snapshot = candidate.health;
            snapshot.callgraph_repair_entries_60s = candidate.repair_entries_60s;
            let root_label = snapshot.project_root.clone();
            let mut value = standing_root_health_value(snapshot, candidate.standing.as_ref());
            if let Some(backend) = &candidate.backend_failure {
                index_planes::annotate_backend_failure(&mut value, backend);
            }
            cache.annotate_plane_timings(&root_label, &mut value);
            let query_embed =
                crate::semantic_index::query_embed_health_snapshot(Path::new(&root_label));
            if let Some(semantic) = value
                .get_mut("semantic_index")
                .and_then(Value::as_object_mut)
            {
                semantic.insert(
                    "query_embed_timeouts".to_string(),
                    json!(query_embed.query_embed_timeouts),
                );
                semantic.insert(
                    "query_embed_p50_ms".to_string(),
                    json!(query_embed.query_embed_p50_ms),
                );
            }
            if let Some(object) = value.as_object_mut() {
                if let Some(counts) = candidate.refresh_counts {
                    object.insert("callgraph_refresh".to_owned(), json!(counts));
                }
                object.insert(
                    "diagnostics_evidence".to_owned(),
                    candidate.diagnostics_evidence,
                );
                if let Some(configured) = candidate.disclaim_privacy {
                    // The root snapshot may already carry a `bash` block with
                    // background task counts; add the privacy fields to it
                    // rather than replacing those counts.
                    let bash = object.entry("bash".to_owned()).or_insert_with(|| json!({}));
                    if !bash.is_object() {
                        *bash = json!({});
                    }
                    if let Some(bash) = bash.as_object_mut() {
                        bash.insert("disclaim_privacy".to_owned(), json!(configured));
                        bash.insert(
                            "privacy_disclaim_effective".to_owned(),
                            json!(configured && cfg!(target_os = "macos")),
                        );
                    }
                }
                if let Some(watcher) = candidate.watcher {
                    object.insert("watcher".to_string(), json!(watcher));
                }
            }
            (root_label, value)
        })
        .collect();
    let roots = roots
        .into_iter()
        .map(|(_, snapshot)| snapshot)
        .collect::<Vec<_>>();

    let root_details_omitted = root_count.saturating_sub(roots.len());
    rollup_mark!(timer, "root JSON assembly");
    let allocator = cache.allocator_observation();
    rollup_mark!(timer, "allocator observation");
    // Shared bases and semantic arenas are measured once for the compact
    // rollup; a rollup that also measures the census reuses that measurement.
    let shared_memory = crate::memory_census::shared_process_memory();
    let memory = memory_rollup_metrics(Some(crate::memory_census::rollup_snapshot_with_shared(
        "ready",
        memory_roots,
        allocator.clone(),
        &shared_memory,
    )));
    let census_snapshot = measure_census.then(|| {
        crate::memory_census::snapshot_uncapped_with_shared(
            "ready",
            census_roots,
            allocator,
            shared_memory,
        )
    });
    rollup_mark!(timer, "process memory snapshots");
    // The tick's resolved roots are reused here: the same directories the
    // per-context loop above resolved are not resolved again per context.
    let mut cache_roots = std::collections::BTreeSet::new();
    for ctx in &lifecycle_contexts {
        cache_roots.insert(tick_paths.cache_dir(&ctx.config()));
    }
    let storage_disk = cache.storage_disk.refresh(
        cache.now_ms(),
        task_storage_roots.iter().chain(&cache_roots),
    );
    let cache_unavailable = cache_unavailable_codes(
        lifecycle_contexts.iter().map(Arc::as_ref),
        |ctx: &AppContext| {
            let config = ctx.config();
            let cache_dir = tick_paths.cache_dir(&config);
            let reason = ctx.cache_unavailable_reason_for_root(&cache_dir)?;
            Some((cache_dir, reason))
        },
    );
    let measured_census = census_snapshot.map(|census_snapshot| {
        #[cfg(any(test, feature = "test-hooks"))]
        cache.census_builds.fetch_add(1, Ordering::Relaxed);
        let census_rows = cache
            .census_rows
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .render(&census_snapshot);
        let mut memory_census = crate::commands::memory_census::render_memory_census_with_roots(
            &census_snapshot,
            census_rows,
        );
        memory_census["cache_roots"] = json!(cache_roots);
        memory_census["cache_unavailable"] = json!(cache_unavailable);
        if let Some(rows) = memory_census
            .get_mut("roots")
            .and_then(Value::as_object_mut)
        {
            for (root, age_ms) in census_ages {
                if let Some(row) = rows.get_mut(&root).and_then(Value::as_object_mut) {
                    row.insert("memory_measured_age_ms".into(), json!(age_ms));
                }
            }
        }
        memory_census
    });
    rollup_mark!(timer, "census JSON rendering");
    let lifecycle = crate::lifecycle_census::collect(shared_app, &lifecycle_contexts);
    rollup_mark!(timer, "lifecycle OS probes");
    shared_app.publish_lifecycle_census(lifecycle.clone());
    let (status, detail) = with_data_store_failures(
        root_health_rollup_state(
            busy_roots,
            degraded_busy_roots,
            standing_refusals,
            warming_roots,
            disk_full_detail,
        ),
        &data_store_failures,
    );
    let (status, detail) = index_planes::with_outages((status, detail), &index_plane_outages);

    let bash_retention = bash_task_retention_metrics(cache, shared_app);
    rollup_mark!(timer, "bash retention database count");
    // Every context normally shares one cache root, but each context may name
    // its own, so these lists grow with the root count. The size-budgeted
    // reply carries at most HEALTH_ROOT_DETAIL_CAP entries of each plus an
    // omitted count; the uncapped memory census above keeps the full lists.
    let cache_roots_omitted = cache_roots.len().saturating_sub(HEALTH_ROOT_DETAIL_CAP);
    let cache_roots = cache_roots
        .into_iter()
        .take(HEALTH_ROOT_DETAIL_CAP)
        .collect::<Vec<_>>();
    let cache_unavailable_omitted = cache_unavailable
        .len()
        .saturating_sub(HEALTH_ROOT_DETAIL_CAP);
    let cache_unavailable = cache_unavailable
        .into_iter()
        .take(HEALTH_ROOT_DETAIL_CAP)
        .collect::<std::collections::BTreeMap<_, _>>();
    let mut metrics = json!({
        "cache_roots": cache_roots,
        "cache_roots_omitted": cache_roots_omitted,
        "cache_unavailable": cache_unavailable,
        "cache_unavailable_omitted": cache_unavailable_omitted,
        "actor_count": actor_count,
        "root_count": root_count,
        "index_plane_counts": index_plane_counts,
        "healthy_roots": healthy_roots,
        "warming_roots": warming_roots,
        "root_details_omitted": root_details_omitted,
        "callgraph_repair_entries_60s_total": 0,
        "callgraph_repair_roots_annotated": repair_roots_annotated,
        "callgraph_repair_roots_total": actor_count,
        "callgraph_commits_60s_total": 0,
        "callgraph_pages_or_bytes_written_60s_total": 0,
        "lsp_children": {
            "spawned": lifecycle.lsp.children_total,
            "cwd_gone": lifecycle.lsp.children_with_deleted_cwd,
        },
        "embedding_backend": {
            "available": embedding_backend_available,
            "state": if embedding_backend_available { "available" } else if !embedding_backend_down && embedding_backend_paused_until_ms.is_some() { "paused" } else { "backend_unavailable" },
            "paused_until_ms": embedding_backend_paused_until_ms,
            "pause_cause": if !embedding_backend_available && !embedding_backend_down && embedding_backend_only_planned_pauses { Some("lane_paused") } else { None },
            "last_error": embedding_backend_last_error,
            "since_ms": embedding_backend_since_ms,
        },
        "memory": memory,
        "bash_task_retention": bash_retention,
        "bash_db_schema_hints": bash_db_hint_metrics(),
        "bash_task_refusals": bash_task_refusals,
        "mutating_lanes": mutating_lanes_metrics(executor),
        "process_io": crate::process_io::ProcessIoSnapshot::capture().to_value(),
        "roots": roots,
    });
    insert_lifecycle_metrics(&mut metrics, lifecycle);
    data_store_failures.insert_into(&mut metrics);
    let findings_metrics = json!({
        "roots": diagnostics_roots,
        "embedding_backend": metrics["embedding_backend"],
    });
    rollup_mark!(timer, "metrics JSON assembly");
    let tick = timer.metrics();
    rollup_timing::log_tick(root_count, &tick, || cache.step_log_due());
    // Keep detailed timing outside the size-budgeted health reply: adding it
    // there would displace root diagnostics. The uncapped census retains the
    // timing of the rollup that measured it.
    let (memory_census, memory_census_at_ms, memory_census_answers) =
        match (measured_census, reused_census) {
            (Some(mut memory_census), _) => {
                memory_census["health_rollup_tick"] = tick.clone();
                (Arc::new(memory_census), None, census_requests)
            }
            (None, Some(carried)) => (
                carried.census,
                Some(carried.measured_at_ms),
                carried.answers,
            ),
            (None, None) => unreachable!("a census is measured whenever none is reused"),
        };
    HealthDiagnosticRollup {
        status,
        detail,
        busy_roots,
        generated_at_ms: None,
        generation: 0,
        stale_reason: None,
        metrics,
        findings_metrics,
        index_plane_outages,
        storage_disk,
        memory_census,
        memory_census_at_ms,
        memory_census_answers,
    }
}

/// How many roots with a failed index store the health summary names, in
/// path order; the rest are only counted.
pub const HEALTH_DATA_STORE_FAILED_NAMED: usize = 5;
/// The most bytes the failed roots' names may add to the health `detail`.
/// The detail sits outside the metrics byte budget, in the 4 KiB SUBC keeps
/// for the reply's envelope, so it is capped on its own.
pub const HEALTH_DATA_STORE_FAILED_DETAIL_BYTES: usize = 1024;

/// The roots whose index store failed, as the health summary reports them:
/// how many, and the first few by path with a reason code, so an alert can
/// say which roots are degraded and why without reading the logs.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct DataStoreFailedRoots {
    pub count: usize,
    /// `(project_root, reason)` in path order, at most
    /// [`HEALTH_DATA_STORE_FAILED_NAMED`]. Long paths are abbreviated with
    /// [`abbreviated_health_path`], as the `roots` rows abbreviate theirs.
    pub named: Vec<(String, &'static str)>,
}

impl DataStoreFailedRoots {
    pub fn collect<'a>(
        roots: impl IntoIterator<Item = (&'a str, &'a crate::data_layer::surfaces::DataStoreHealth)>,
    ) -> Self {
        let mut failed = roots
            .into_iter()
            .filter_map(|(root, store)| Some((root, data_store_failure_reason(store)?)))
            .collect::<Vec<_>>();
        failed.sort_unstable();
        let count = failed.len();
        let named = failed
            .into_iter()
            .take(HEALTH_DATA_STORE_FAILED_NAMED)
            .map(|(root, reason)| (abbreviated_health_path(root), reason))
            .collect();
        Self { count, named }
    }

    /// Adds `data_store_failed_roots` (the count), `data_store_failed` (the
    /// named roots) and `data_store_failed_omitted` (the rest) to the
    /// rollup's metrics; nothing while no store failed.
    pub fn insert_into(&self, metrics: &mut Value) {
        if self.count == 0 {
            return;
        }
        metrics["data_store_failed_roots"] = json!(self.count);
        metrics["data_store_failed"] = Value::Array(
            self.named
                .iter()
                .map(|(root, reason)| json!({ "project_root": root, "reason": reason }))
                .collect(),
        );
        metrics["data_store_failed_omitted"] = json!(self.count - self.named.len());
    }

    /// `: /a (build_failed), /b (bind_failed) and 3 more` for the health
    /// detail, at most [`HEALTH_DATA_STORE_FAILED_DETAIL_BYTES`] long: a
    /// name that would pass the cap is counted among the rest instead.
    fn detail_names(&self) -> String {
        // Leave room for the longest possible tail, so the tail never
        // pushes the names past the cap.
        let tail_room = format!(" and {} more", self.count).len();
        let mut names = String::new();
        let mut listed = 0usize;
        for (root, reason) in &self.named {
            let separator = if listed == 0 { ": " } else { ", " };
            let entry = format!("{separator}{root} ({reason})");
            if names.len() + entry.len() + tail_room > HEALTH_DATA_STORE_FAILED_DETAIL_BYTES {
                break;
            }
            names.push_str(&entry);
            listed += 1;
        }
        let rest = self.count - listed;
        if listed > 0 && rest > 0 {
            names.push_str(&format!(" and {rest} more"));
        }
        names
    }
}

/// The fleet state with roots whose data-layer checkout failed: such a root
/// is not warming, so a fleet otherwise ok (or only warming) is degraded
/// and says why, naming the first roots. A degraded state for another
/// reason keeps its detail.
pub fn with_data_store_failures(
    state: (HealthStatus, Option<String>),
    failed: &DataStoreFailedRoots,
) -> (HealthStatus, Option<String>) {
    if failed.count == 0 || state.0 != HealthStatus::Ok {
        return state;
    }
    (
        HealthStatus::Degraded,
        Some(format!(
            "{} root(s) could not build or refresh their index store{}; see roots[].data_store",
            failed.count,
            failed.detail_names()
        )),
    )
}

pub fn render_cold_build_limiter_census(
    limiter: crate::cold_build_limiter::ColdBuildLimiterCensus,
) -> Value {
    let render_entry = |entry: crate::cold_build_limiter::ColdBuildCensusEntry| {
        json!({
            "domain": entry.domain,
            "root": entry.root,
            "kind": entry.kind,
            "sharers": entry.sharers,
            "acquired_at_ms": entry.acquired_at_ms,
            "age_ms": entry.age_ms,
        })
    };
    json!({
        "cap": limiter.cap,
        "holders": limiter.holders.into_iter().map(&render_entry).collect::<Vec<_>>(),
        "queued": limiter.queued.into_iter().map(render_entry).collect::<Vec<_>>(),
    })
}

pub fn build_health_report(
    cache: &HealthRollupCache,
    executor: &Executor,
    pending_binds: &HashMap<RouteChannel, PendingBind>,
    dispatch_path_metrics: &DispatchPathMetrics,
    shared_app: &App,
) -> HealthReport {
    build_health_report_with_snapshots(
        cache,
        executor,
        pending_binds,
        dispatch_path_metrics,
        shared_app,
        crate::cold_build_limiter::progress::snapshot,
    )
}

pub(super) fn with_route_ownership_summary(report: &mut HealthReport, summary: Value) {
    if let Some(Value::Object(metrics)) = report.metrics.as_mut() {
        metrics.insert("route_ownership_summary".into(), summary);
    }
    budget_health_report(report);
}

pub fn budget_health_report(report: &mut HealthReport) {
    let Some(Value::Object(mut metrics)) = report.metrics.take() else {
        return;
    };
    report.metrics = Some(json!({}));
    // The public detail can repeat a refused path. Bound it too if the
    // envelope alone would leave no useful room for the metrics.
    if serde_json::to_vec(report).map_or(usize::MAX, |bytes| bytes.len())
        > HEALTH_METRICS_BUDGET_BYTES
    {
        if let Some(detail) = report.detail.as_mut() {
            *detail = abbreviated_health_refusal(detail);
        }
    }
    let envelope_bytes = serde_json::to_vec(report)
        .expect("health reply serializes")
        .len()
        - 2;
    budget_health_metrics_with_limits(
        &mut metrics,
        HEALTH_METRICS_BUDGET_BYTES.saturating_sub(envelope_bytes),
        HEALTH_REPLY_HARD_LIMIT_BYTES.saturating_sub(envelope_bytes),
    );
    report.metrics = Some(Value::Object(metrics));
}

fn build_health_report_with_snapshots(
    cache: &HealthRollupCache,
    executor: &Executor,
    pending_binds: &HashMap<RouteChannel, PendingBind>,
    dispatch_path_metrics: &DispatchPathMetrics,
    shared_app: &App,
    indexing_snapshot: impl FnOnce(u64) -> crate::cold_build_limiter::progress::Snapshot,
) -> HealthReport {
    let mut report = assemble_health_report(
        cache,
        executor,
        pending_binds,
        dispatch_path_metrics,
        shared_app,
        indexing_snapshot,
    );
    budget_health_report(&mut report);
    report
}

/// The health reply before its metrics are fitted to the byte budget. The
/// status and detail never read the metrics, so budgeting afterwards gives
/// the same reply as budgeting first.
pub fn assemble_health_report(
    cache: &HealthRollupCache,
    executor: &Executor,
    pending_binds: &HashMap<RouteChannel, PendingBind>,
    dispatch_path_metrics: &DispatchPathMetrics,
    shared_app: &App,
    indexing_snapshot: impl FnOnce(u64) -> crate::cold_build_limiter::progress::Snapshot,
) -> HealthReport {
    // The diagnostic payload is fixed-size and cached. Only probe-purpose
    // liveness signals are read fresh, using atomics or non-blocking snapshots.
    let (rollup, snapshot_age_ms) = cache.snapshot();
    cache.request_health_refresh(snapshot_age_ms);
    // A contended refresh, now or at the last rollup, leaves the retained
    // census in place and reports it as stale.
    let scheduler_busy = executor.try_actor_count().is_none() || cache.census_contended(&rollup);
    let scheduler_degraded = scheduler_busy && scheduler_contention_degraded(snapshot_age_ms);
    let stale_reason = if scheduler_busy {
        Some("executor_contended")
    } else {
        rollup.stale_reason
    };
    let mut metrics = rollup
        .metrics
        .as_object()
        .cloned()
        .unwrap_or_else(serde_json::Map::new);
    demand::advance_memory_ages(&mut metrics, snapshot_age_ms.unwrap_or(0));
    // Findings read their evidence from the cached rollup, not the public
    // health reply. Do not let that internal evidence displace root diagnostics
    // under the public reply's byte budget.
    if let Some(roots) = metrics.get_mut("roots").and_then(Value::as_array_mut) {
        for root in roots {
            if let Some(root) = root.as_object_mut() {
                root.remove("diagnostics_evidence");
            }
        }
    }
    // The count's age is recorded at assembly; include time spent serving this
    // rollup too, including when scheduler contention delays the next census.
    if let Some(age) = metrics
        .get_mut("bash_task_retention")
        .and_then(|retention| retention.get_mut("eligible_but_unpruned_rows_measured_age_ms"))
    {
        if let Some(measured_age_ms) = age.as_u64() {
            *age = json!(measured_age_ms.saturating_add(snapshot_age_ms.unwrap_or(0)));
        }
    }
    let lsp_children = metrics.remove("lsp_children").unwrap_or(Value::Null);
    // Read the Mutating lanes fresh, without waiting on the scheduler, so an
    // operator sees what holds a root and for how long right now, not as of
    // the last background rollup. A busy scheduler falls back to that rollup.
    let cached_mutating_lanes = metrics.remove("mutating_lanes");
    let mutating_lanes = match executor.try_mutating_lane_snapshots() {
        Some(snapshots) => render_mutating_lanes(snapshots),
        None => cached_mutating_lanes.unwrap_or_else(|| json!({ "scheduler_busy": true })),
    };
    metrics.insert("snapshot_age_ms".to_string(), json!(snapshot_age_ms));
    metrics.insert(
        "manifest_sync".into(),
        crate::gh_shim::manifest_sync::health(),
    );
    metrics.insert("bus".into(), crate::late_result_bus::health());
    metrics.insert("display".into(), super::rich_ui::display::health());
    metrics.insert("age_ms".to_string(), json!(snapshot_age_ms));
    metrics.insert("generated_at_ms".to_string(), json!(rollup.generated_at_ms));
    metrics.insert("stale".to_string(), json!(stale_reason.is_some()));
    metrics.insert("stale_reason".to_string(), json!(stale_reason));
    metrics.insert(
        "durable_log".to_string(),
        crate::logging::durable_log_health(),
    );
    metrics.insert(
        "gh_speech".to_string(),
        json!({"unconfigured_binding_refusals_total": crate::gh_shim_speech::service::unconfigured_binding_refusals_total()}),
    );
    metrics.insert(
        "full_sync_fallbacks".to_string(),
        json!(aft_store::sync::full_sync_fallbacks()),
    );
    metrics.insert("sync_mode".to_string(), json!(aft_store::sync::mode()));
    metrics.insert(
        "memory_profile".to_string(),
        json!(crate::memory::profile::current_effective()),
    );
    metrics.insert(
        "runtime".to_string(),
        json!({
            "live_watchers": shared_app.watcher_count(),
            "live_actor_roots": shared_app.actor_root_count(),
            "open_routes": shared_app.open_route_count(),
            "bg_subscriptions": dispatch_path_metrics.bg_subscriptions.load(Ordering::Relaxed),
            "bg_wake_pending": dispatch_path_metrics.bg_wake_pending.load(Ordering::Relaxed),
            "bg_wake_unacked_total": dispatch_path_metrics.bg_wake_unacked_total.load(Ordering::Relaxed),
            "bg_wake_rearm_total": dispatch_path_metrics.bg_wake_rearm_total.load(Ordering::Relaxed),
            "bg_nudges_enqueued_60s_total": dispatch_path_metrics.bg_nudges_enqueued_60s_total(),
            "bg_arm_misses_60s_total": dispatch_path_metrics.bg_arm_misses_60s_total(),
            "spawned_lsp_children": lsp_children.get("spawned").cloned().unwrap_or(Value::Null),
            "lsp_children_with_deleted_cwd": lsp_children.get("cwd_gone").cloned().unwrap_or(Value::Null),
        }),
    );
    let (backup_skipped_too_large_total, backup_skipped_temp_path_total) =
        crate::backup::backup_skipped_totals();
    metrics.insert(
        "backup_skipped_too_large_total".to_string(),
        json!(backup_skipped_too_large_total),
    );
    metrics.insert(
        "backup_skipped_temp_path_total".to_string(),
        json!(backup_skipped_temp_path_total),
    );
    metrics.insert("reap".to_string(), dispatch_path_metrics.reap_snapshot());
    #[cfg(unix)]
    {
        let spawn = crate::posix_spawn::health();
        metrics.insert("bash_spawn".to_string(), spawn["backend"].clone());
        metrics.insert(
            "bash_spawn_missing_capability".to_string(),
            spawn["missing_capability"].clone(),
        );
        metrics.insert(
            "bash_spawn_fallback_spawns".to_string(),
            spawn["fallback_spawns"].clone(),
        );
        metrics.insert("bash_pty_spawn".to_string(), spawn["pty_backend"].clone());
    }
    #[cfg(target_os = "linux")]
    metrics.insert(
        "bash_oom_priority_failures".to_string(),
        crate::bash_background::process::oom_priority_failures().into(),
    );
    metrics.insert(
        "cold_build_limiter".to_string(),
        render_cold_build_limiter_census(crate::cold_build_limiter::global_limiter().census()),
    );
    let indexing = indexing_snapshot(
        metrics
            .get("warming_roots")
            .and_then(Value::as_u64)
            .unwrap_or(0),
    );
    let indexing_detail = indexing_detail(&indexing);
    metrics.insert("indexing".to_string(), json!(indexing));
    metrics.insert(
        "dispatch_liveness".to_string(),
        dispatch_liveness_metrics(executor),
    );
    let mut dispatch_path = dispatch_path_metrics.snapshot(pending_binds);
    if let Some(dispatch_path) = dispatch_path.as_object_mut() {
        dispatch_path.insert("mutating_lanes".to_string(), mutating_lanes);
    }
    metrics.insert("dispatch_path".to_string(), dispatch_path);
    let (awaiting_retry, expired, idle_start_fallback, not_delivered, pending_unresolved) =
        super::runner_notices::health();
    metrics.insert(
        "runner_notices".to_string(),
        json!({
            "completions_awaiting_retry": awaiting_retry,
            "completions_expired": expired,
            "completions_idle_start_fallback": idle_start_fallback,
            "not_delivered": not_delivered,
            "pending_unresolved": pending_unresolved,
        }),
    );
    metrics.insert(
        "process_io".to_string(),
        crate::process_io::ProcessIoSnapshot::capture().to_value(),
    );
    metrics.insert(
        "views_work".to_string(),
        crate::io_accounting::work_snapshot(),
    );
    metrics.insert(
        "filesystem_helpers".to_string(),
        crate::bounded_io::helper_health(),
    );
    // Reads over 4 MiB: totals over every site, with only the four busiest
    // sites detailed so telemetry leaves room for root health diagnostics.
    metrics.insert("large_reads".to_string(), crate::large_read::health());
    // Routes the fleet status dial stopped reopening after a terminal refusal,
    // each naming its target, session and refusal code. An empty list means
    // no route is stopped.
    metrics.insert(
        "stopped_routes".to_string(),
        crate::fleet_status::stopped_routes_snapshot(),
    );
    metrics.insert(
        "write_ledger_top_10m".to_string(),
        json!(crate::write_ledger::recent_top_writers()),
    );
    metrics.insert(
        "write_ledger_folds_deferred_total".to_string(),
        json!(crate::db::write_ledger::folds_deferred_total()),
    );
    // Keep the default health headline focused on root health and freshness.
    // Include a metric only when this snapshot contains a numeric value.
    let headline = ["actor_count", "warming_roots", "snapshot_age_ms"]
        .into_iter()
        .filter(|key| metrics.get(*key).is_some_and(Value::is_number))
        .map(|key| json!(key))
        .collect::<Vec<_>>();
    metrics.insert("headline".to_string(), json!(headline));

    let gap_health = dispatch_path_metrics.watch_delivery.health();
    let (detail, watch_gap_unresolved) =
        contention::report_detail(indexing_detail, &rollup, &gap_health, scheduler_busy);
    let mut report = HealthReport::ok();
    report.status = if scheduler_degraded || watch_gap_unresolved {
        HealthStatus::Degraded
    } else {
        rollup.status.clone()
    };
    report.detail = detail;
    report.metrics = Some(Value::Object(metrics));
    cache.dependencies.apply(&mut report);
    storage_disk::apply(&rollup.storage_disk, &mut report);
    report
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::super::test_support::{test_ctx, test_root};
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "60-second offline rollup thread CPU measurement with 50 actor roots"]
    fn bench_health_rollup_cpu_per_minute() {
        use std::os::unix::thread::JoinHandleExt;
        let executor = Arc::new(Executor::with_config(crate::executor::ExecutorConfig {
            pool_size: 1,
            read_cap: 1,
            actor_cap: 64,
            heavy_permits: 1,
            drr_quantum: 1,
        }));
        let mut dirs = Vec::new();
        for i in 0..50 {
            let (dir, root) = test_root(&format!("rollup-cpu-{i}"));
            assert!(executor.register_actor(root, test_ctx()));
            dirs.push(dir);
        }
        let cache = Arc::new(HealthRollupCache::new());
        let worker = HealthRollupWorker::start(Arc::clone(&cache), executor, crate::test_app());
        let mut clock = 0;
        assert_eq!(
            unsafe {
                libc::pthread_getcpuclockid(
                    worker.join.as_ref().unwrap().as_pthread_t(),
                    &mut clock,
                )
            },
            0
        );
        let cpu_ns = || {
            let mut time = libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            assert_eq!(unsafe { libc::clock_gettime(clock, &mut time) }, 0);
            time.tv_sec as u64 * 1_000_000_000 + time.tv_nsec as u64
        };
        let before = cpu_ns();
        let started = Instant::now();
        // Model route-bind completions; sleeping generates no synthetic CPU load.
        while started.elapsed() < Duration::from_secs(60) {
            worker.request_refresh();
            std::thread::sleep(Duration::from_millis(20));
        }
        let cpu = cpu_ns() - before;
        println!(
            "roots=50 wall_ms={} rollup_cpu_ms_per_minute={} refreshes={}",
            started.elapsed().as_millis(),
            cpu / 1_000_000,
            cache.refreshes.load(Ordering::Acquire)
        );
        worker.shutdown();
    }
}

#[derive(Clone)]
struct StandingHealthEntry {
    literal_path: String,
    root_id: Option<ProjectRootId>,
    artifact_key: Option<String>,
    refusal: Option<String>,
}

/// Read the configuration snapshot already held by an actor and inspect the
/// standing database without creating or reconciling any durable state. Health
/// must report a pinned-path refusal without turning the report itself into a
/// lifecycle owner.
fn standing_health_entries(
    actor_entries: &[(ProjectRootId, Arc<crate::context::AppContext>)],
) -> Vec<StandingHealthEntry> {
    let mut snapshots = actor_entries
        .iter()
        .map(|(root_id, ctx)| (root_id.clone(), ctx.config()))
        .collect::<Vec<_>>();
    snapshots.sort_by(|(left, _), (right, _)| left.as_path().cmp(right.as_path()));
    let Some((_, config)) = snapshots
        .iter()
        .find(|(_, config)| config.harness.is_some())
        .or_else(|| snapshots.first())
    else {
        return Vec::new();
    };

    let database_path =
        crate::storage_path::storage_dir(config.storage_dir.as_deref()).join("aft.db");
    let database = crate::db::open_readonly(&database_path).ok();
    let mut entries = std::collections::BTreeMap::new();
    for root in &config.index.roots {
        entries.entry(root.path.clone()).or_insert_with(|| {
            standing_health_entry(root, database.as_ref(), database_path.parent().unwrap())
        });
    }
    entries.into_values().collect()
}

fn standing_health_entry(
    root: &crate::config::IndexRootConfig,
    database: Option<&crate::db::TrackedConnection>,
    storage: &Path,
) -> StandingHealthEntry {
    let recorded = database
        .and_then(|database| {
            crate::db::standing_roots::get_standing_root(database, &root.path).ok()
        })
        .flatten();
    match crate::scoped_key::resolve_standing_root_in_storage(&root.path, storage, false) {
        Ok(resolved) => {
            let refusal = recorded
                .as_ref()
                .and_then(|record| resolved_path_drift_refusal(record, &resolved));
            let use_recorded_identity = refusal.is_some();
            let root_path = if use_recorded_identity {
                recorded
                    .as_ref()
                    .map(|record| record.resolved_target.as_str())
                    .unwrap_or(&resolved.resolved_target)
            } else {
                &resolved.resolved_target
            };
            let artifact_key = if use_recorded_identity {
                recorded
                    .as_ref()
                    .and_then(standing_artifact_key_from_record)
                    .or_else(|| Some(resolved.artifact_key.clone()))
            } else {
                Some(resolved.artifact_key)
            };
            StandingHealthEntry {
                literal_path: root.path.clone(),
                root_id: ProjectRootId::from_path(Path::new(root_path)).ok(),
                artifact_key,
                refusal,
            }
        }
        Err(error) => StandingHealthEntry {
            literal_path: root.path.clone(),
            root_id: recorded.as_ref().and_then(|record| {
                ProjectRootId::from_path(Path::new(&record.resolved_target)).ok()
            }),
            artifact_key: recorded
                .as_ref()
                .and_then(standing_artifact_key_from_record),
            refusal: Some(format!("standing root resolution failed: {error}")),
        },
    }
}

fn resolved_path_drift_refusal(
    recorded: &crate::db::standing_roots::StandingRootRecord,
    resolved: &crate::scoped_key::ResolvedStandingRoot,
) -> Option<String> {
    for (field, recorded_value, resolved_value) in [
        (
            "resolved_target",
            Some(recorded.resolved_target.clone()),
            Some(resolved.resolved_target.clone()),
        ),
        (
            "resolved_git_toplevel",
            recorded.resolved_git_toplevel.clone(),
            resolved.resolved_git_toplevel.clone(),
        ),
        (
            "scoped_relative_path",
            recorded.scoped_relative_path.clone(),
            resolved.scoped_relative_path.clone(),
        ),
    ] {
        if recorded_value != resolved_value {
            return Some(format!(
                "resolved-path-drift refusal for {:?}: {field} changed from {recorded_value:?} to {resolved_value:?}",
                resolved.literal_path
            ));
        }
    }
    None
}

fn standing_artifact_key_from_record(
    record: &crate::db::standing_roots::StandingRootRecord,
) -> Option<String> {
    crate::scoped_key::classify_resolved_standing_root(
        Path::new(&record.resolved_target),
        record.resolved_git_toplevel.as_deref().map(Path::new),
    )
    .ok()
    .map(|identity| identity.artifact_key().to_string())
}

fn standing_root_health_value(
    snapshot: RootHealthSnapshot,
    standing: Option<&StandingHealthEntry>,
) -> Value {
    let mut value = serde_json::to_value(snapshot).expect("root health snapshots serialize");
    let Some(standing) = standing else {
        return value;
    };
    let object = value
        .as_object_mut()
        .expect("root health snapshots serialize as objects");
    object.insert("standing".to_string(), Value::Bool(true));
    object.insert(
        "standing_entry".to_string(),
        Value::String(standing.literal_path.clone()),
    );
    if let Some(refusal) = &standing.refusal {
        object.insert(
            "standing_refusal".to_string(),
            Value::String(refusal.clone()),
        );
    }
    value
}

fn unhosted_standing_health_snapshot(entry: &StandingHealthEntry) -> RootHealthSnapshot {
    RootHealthSnapshot {
        cache_unavailable_reason: None,
        project_root: entry.root_id.as_ref().map_or_else(
            || entry.literal_path.clone(),
            |root_id| root_id.as_path().display().to_string(),
        ),
        actor_count: 0,
        state: crate::context::RootHealthState::Ready,
        search_index: None,
        semantic_index: None,
        callgraph_store: None,
        callgraph_repair_entries_60s: None,
        callgraph_commits_60s: None,
        callgraph_pages_or_bytes_written_60s: None,
        view_load_failures: Default::default(),
        view_load_failure_last: None,
        view_disk_full: Default::default(),
        tier2: None,
        bash: None,
        suspended_domains: Vec::new(),
        data_store: None,
    }
}

#[cfg(test)]
mod watch_gap_tests {

    #[test]
    fn retry_overflow_health_keeps_evictions_separate_and_clears_after_ack() {
        use crate::db::bash_watches::*;
        use crate::task_watch_lines::{LineBatch, RetryGap};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("aft.db");
        let conn = crate::db::open(&path).unwrap();
        let batch = LineBatch {
            retry_gap: Some(RetryGap {
                reason: "retry_overflow".into(),
                dropped_notifications: 3,
                known_missing_occurrences: 1,
                ..Default::default()
            }),
            version: Some(5),
            ..Default::default()
        };
        let row = BashPatternWatchRow {
            harness: "opencode".into(),
            session_id: "session".into(),
            task_id: "task".into(),
            watch_id: "watch".into(),
            pattern_kind: "substring".into(),
            pattern: "READY".into(),
            once: false,
            each_line: false,
            match_batch: Some(serde_json::to_string(&batch).unwrap()),
            created_at: 0,
            stdout_offset: 0,
            stderr_offset: 0,
            pty_offset: 0,
            scanning: true,
            pending_match: true,
            match_text: Some("watch delivery gap".into()),
            match_offset: Some(5),
            match_context: None,
        };
        upsert_delivery_gap(&conn, &row).unwrap();
        let (gaps, missing, uncertain) = watch_gap_health_for(&conn);
        assert_eq!((gaps, missing, uncertain), (1, 1, false));
        let health = super::super::watch_delivery::health_from_census(gaps, missing, uncertain, 0);
        assert_eq!(health["status"], "degraded");
        assert_eq!(health["reason"], "retry_overflow");
        assert_eq!(health["outstanding_watch_gaps"], 1);
        assert_eq!(health["known_missing_occurrences"], 1);
        assert!(health["evicted_transport_copies_total"].is_u64());
        acknowledge_delivery(
            &conn,
            "opencode",
            "session",
            "task",
            "watch",
            5,
            batch.retry_gap.as_ref(),
        )
        .unwrap();
        delete_delivery_gap(&conn, "opencode", "session", "task", "watch").unwrap();
        let (gaps, missing, uncertain) = watch_gap_health_for(&conn);
        let cleared = super::super::watch_delivery::health_from_census(gaps, missing, uncertain, 0);
        assert_eq!(cleared["status"], "ok");
        assert!(cleared["reason"].is_null());
        assert_eq!(cleared["outstanding_watch_gaps"], 0);
        assert_eq!(cleared["known_missing_occurrences"], 0);
        let unconfirmed = super::super::watch_delivery::health_from_census(0, 0, true, 1);
        assert_eq!(unconfirmed["status"], "degraded");
        assert_eq!(unconfirmed["reason"], "watch_gap_persistence_unconfirmed");
    }
}
