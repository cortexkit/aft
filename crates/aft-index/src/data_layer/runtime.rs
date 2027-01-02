//! The data layer inside a running AFT.
//!
//! The first query of a root binds the root's checkout and, if the checkout
//! has no publication yet, builds it on a thread of its own. AFT's own edits reach
//! it through the edit-intent listener, and outside changes through the
//! watcher's path batches.
//!
//! Text queries see a change at once. The call graph is refreshed lazily,
//! since agents edit far more often than they read it (about 14 edits per
//! call-graph read in mason sessions): once when a checkout is bound or
//! built, once [`QUIET`] after the last recorded change unless only worker
//! routes bind the root, and whenever a
//! reader that needs exact answers waits for it ([`DataCheckout::fresh_view`]).
//! On a root that only worker routes bind, a bind refreshes a published call
//! graph only after the first such reader, and the first build of a folder that
//! starts from another checkout leaves the files that differ pending too: many
//! of those folders are opened and never asked for their call graph. For the
//! same reason such a folder's graph isn't built again before that reader when
//! only its version changed, as after an update of AFT.
//! A refresh resolves every change recorded since the last one in one pass,
//! so a burst of edits costs one update.
//!
//! Builds and refreshes run as the root's maintenance on its executor (see
//! [`Runner`]), so an unbound root does none and an unbind cancels them at
//! their checkpoints; a configure asks for them as it binds the root
//! ([`root_bound`]).

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, Instant};

use aft_store::ids::{Digest128, FamilyId, Generation};

use super::checkout::{
    Checkout, CheckoutView, DataError, DataLayer, DeltaReport, Folded, PlaneStatus, Planes,
    WriteClass,
};
use super::meaning::{Meaning, MeaningState, Round};
use super::status::MeaningOff;
use super::vectors::VectorPlane;
use crate::executor::{JobCancellation, Lane, RootMaintenanceExecutor};
#[cfg(any(test, feature = "test-support"))]
use crate::write_intent::WriteIntent;
use crate::write_intent::{resolve_paths, WriteIntentListener, WriteNotification, WritePhase};

/// The process's data layer, once the first checkout binds.
static LAYER: OnceLock<Arc<DataLayer>> = OnceLock::new();

/// The process's data layer: one block cache for every checkout's reads.
pub(super) fn layer() -> Arc<DataLayer> {
    Arc::clone(LAYER.get_or_init(|| {
        let threads = std::thread::available_parallelism().map_or(4, usize::from);
        let layer = DataLayer::with_memory_profile(threads);
        Arc::new(layer)
    }))
}

/// How many generations a reader that publications do not otherwise move may
/// fall behind. Reclaiming keeps every segment named since the oldest
/// generation in use, so an idle reader keeps everything retired after it on
/// disk. Reading a newer generation costs tens of milliseconds, so a reader
/// moves once in this many publications instead of after each.
const FAR_BEHIND: u64 = 16;

/// Moves the readers of `publisher`'s family that this process holds forward
/// to `generation`, just published, so the files of older ones can be
/// deleted. An idle checkout that a route other than a worker's binds moves
/// each time. Checkouts only workers bind, checkouts that are filling, the
/// publisher's own index (a fill leaves it where it was) and every checkout's
/// meaning search move once they are [`FAR_BEHIND`].
pub(super) fn family_published(publisher: &Checkout, generation: Generation) {
    // The daemon owns the storage directory. A checkout in another process
    // keeps serving and protecting its old generation until it refreshes.
    for bound in super::bound_checkouts::newest_bound_checkouts() {
        let (work, checkout) = (&bound.work, bound.checkout());
        if publisher.family_dir() != checkout.family_dir() {
            continue;
        }
        // All of this is opportunistic. A busy reader or failed read keeps
        // its original lease and can advance on the next publication.
        let filling = work.filling.load(Ordering::Acquire);
        if !filling {
            work.meaning.catch_up(generation, FAR_BEHIND);
        }
        let follows = !std::ptr::eq(publisher, checkout) && work.maintains_folds() && !filling;
        if !work.running() && (follows || checkout.generations_behind(generation) >= FAR_BEHIND) {
            let _ = checkout.advance_idle_publication(generation);
        }
    }
}

/// Moves every idle reader this process has in the family in `family_dir` to
/// `newest`, its newest generation, however few generations behind it is.
/// Publications let idle readers stay behind, and reclaim before the readers
/// they do move have moved, so once publishing stops the last generations
/// would keep their files for as long as those readers live.
pub(super) fn release_older_generations(family_dir: &Path, newest: Generation) {
    for bound in super::bound_checkouts::newest_bound_checkouts() {
        let (work, checkout) = (&bound.work, bound.checkout());
        if checkout.family_dir() != family_dir || work.filling.load(Ordering::Acquire) {
            continue;
        }
        work.meaning.catch_up(newest, 1);
        if !work.running() && checkout.generations_behind(newest) > 0 {
            let _ = checkout.advance_idle_publication(newest);
        }
    }
}

#[doc(hidden)]
pub fn memory_profile_changed() {
    if let Some(layer) = LAYER.get() {
        layer.apply_memory_profile(crate::memory::profile::current_effective().value.profile());
    }
}

/// The family a checkout at `root` belongs to: its repository's root
/// commits, so every worktree and clone of one repository shares a store.
/// A folder Git confirms is not a repository is a family of its own.
///
/// # Errors
///
/// When Git could not tell. Keying such a folder by its path would give it
/// a store of its own that the repository's checkouts never share, so the
/// bind waits and tries again instead.
fn family_of(root: &Path) -> Result<FamilyId, DataError> {
    let identity = crate::root_identity::key::root_commit_identity_or_folder(root)
        .map_err(DataError::Identity)?
        .unwrap_or_else(|| format!("folder:{}", root.display()));
    Ok(FamilyId::from_digest(Digest128::of(identity.as_bytes())))
}

/// How long a checkout goes without a recorded change before its call
/// graph is refreshed unasked. Edits a few seconds apart, as an agent makes
/// them, never refresh in between.
pub(crate) const QUIET: Duration = Duration::from_secs(120);

/// [`QUIET`], or in a debug build the period `AFT_TEST_DATA_QUIET_MS` names,
/// so an end-to-end test that runs the binary and edits a file need not wait
/// two minutes for the edit to be refreshed. Release builds ignore it.
fn quiet_period() -> Duration {
    #[cfg(debug_assertions)]
    if let Some(ms) = std::env::var("AFT_TEST_DATA_QUIET_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
    {
        return Duration::from_millis(ms);
    }
    QUIET
}

/// How long a root whose checkout could not be bound waits before the next
/// bind is tried, at first; each failure in a row doubles it, up to
/// [`BIND_RETRY_MAX`].
const BIND_RETRY: Duration = Duration::from_secs(5);
const BIND_RETRY_MAX: Duration = Duration::from_secs(300);

/// How long a failed build waits before it is tried again, at first; each
/// failure in a row doubles it, up to [`BUILD_RETRY_MAX`].
const BUILD_RETRY: Duration = Duration::from_secs(5);
const BUILD_RETRY_MAX: Duration = Duration::from_secs(300);

/// Roots whose last bind failed: when to try again, how many failed in a
/// row, and the error, so tool calls in between don't each reopen the store.
fn bind_failures() -> &'static std::sync::Mutex<std::collections::HashMap<PathBuf, BindFailure>> {
    static FAILURES: OnceLock<std::sync::Mutex<std::collections::HashMap<PathBuf, BindFailure>>> =
        OnceLock::new();
    FAILURES.get_or_init(Default::default)
}

/// Whether the last bind of `root` failed and is not due to be tried again.
#[doc(hidden)]
pub fn bind_failed(root: &Path) -> bool {
    bind_failures()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(root)
        .is_some_and(|failure| Instant::now() < failure.retry_at)
}

/// A committed Git recovery makes a failed family lookup retryable immediately.
/// Keep the backoff for unrelated failures, in particular a refused store.
#[doc(hidden)]
pub fn retry_identity_bind(root: &Path) {
    let mut failures = bind_failures()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if failures
        .get(root)
        .is_some_and(|failure| matches!(failure.error, DataError::Identity(_)))
    {
        failures.remove(root);
    }
}

struct BindFailure {
    retry_at: Instant,
    in_a_row: u32,
    /// Kept whole, so a bind tried again before `retry_at` fails as the
    /// last one did, a refused store file included.
    error: DataError,
}

fn backoff(first: Duration, max: Duration, in_a_row: u32) -> Duration {
    first
        .saturating_mul(1u32 << in_a_row.saturating_sub(1).min(16))
        .min(max)
}

/// Clears a flag when dropped, so work that stops, by returning, by a
/// panic, or by being dropped unrun, never leaves itself marked as running.
struct ClearOnDrop(Arc<AtomicBool>);

impl Drop for ClearOnDrop {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// [`ClearOnDrop`] for work a fresh-view reader waits on (a build, refresh
/// or fold): clearing the flag also wakes readers waiting on the checkout's
/// readiness, since a reader that saw a failure reports it only once
/// nothing runs any more.
struct EndOnDrop {
    flag: Arc<AtomicBool>,
    checkout: Arc<Checkout>,
}

impl EndOnDrop {
    fn new(flag: &Arc<AtomicBool>, checkout: &Arc<Checkout>) -> Self {
        Self {
            flag: Arc::clone(flag),
            checkout: Arc::clone(checkout),
        }
    }
}

impl Drop for EndOnDrop {
    fn drop(&mut self) {
        self.flag.store(false, Ordering::Release);
        self.checkout.notify_readiness_change();
    }
}

/// Keeps test waits aware of a build until its follow-up work has been queued,
/// including the handoff after the production `building` flag is cleared.
#[cfg(any(test, feature = "test-support"))]
struct BuildTaskGuard(Arc<std::sync::atomic::AtomicUsize>);

#[cfg(any(test, feature = "test-support"))]
impl BuildTaskGuard {
    fn new(tasks: &Arc<std::sync::atomic::AtomicUsize>) -> Self {
        tasks.fetch_add(1, Ordering::AcqRel);
        Self(Arc::clone(tasks))
    }
}

#[cfg(any(test, feature = "test-support"))]
impl Drop for BuildTaskGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Release);
    }
}

/// What a reader that needs exact call-graph answers gets.
#[doc(hidden)]
pub enum Fresh {
    /// A view whose call graph covers every recorded change.
    Ready(CheckoutView),
    /// The call graph is being built or refreshed and did not finish in
    /// time.
    Building,
    /// No call graph can be served: the last build or refresh failed, and
    /// nothing is running now. A build is retried later.
    Failed(super::checkout::Failure),
}

/// How many changed paths warrant a publication after edits settle,
/// rather than waiting for the longer quiet period.
const PUBLISH_AT: usize = 64;

/// How long a fresh-view reader sleeps on the checkout's readiness before it
/// checks again even without a notification.
const FRESH_VIEW_RECHECK: Duration = Duration::from_secs(1);

// A first call-graph build scans the whole checkout, not just recorded edits.
// Daemon runners allow 90 seconds of silence; Model Runner caps ordinary calls at 120 seconds.
const FIRST_CALLGRAPH_READ_WAIT: Duration = Duration::from_secs(60);

/// Also schedule a publication once the call graph has resolved this many
/// files again since the publication. An edit to a widely used type re-resolves
/// hundreds of files whose callers' method calls it reaches, and the engine
/// holds each resolution, about half a megabyte in a large repository, until
/// the changes are published.
const PUBLISH_AT_REFRESHED: usize = 256;

/// Let the next edit's fresh-view request finish before starting a potentially
/// expensive publication. Each recorded change restarts this window.
const PUBLISH_SETTLE: Duration = Duration::from_secs(3);

/// Bound unpublished memory even when an agent keeps editing without a
/// settle window, measured from when a publication threshold was first met.
const PUBLISH_MAX_WAIT: Duration = Duration::from_secs(30);

/// Bound resolution memory immediately when it grows too quickly to wait
/// for either the settle window or the time cap.
const PUBLISH_MAX_REFRESHED: usize = 4 * PUBLISH_AT_REFRESHED;

fn settle_period() -> Duration {
    #[cfg(debug_assertions)]
    if let Some(ms) = std::env::var("AFT_TEST_DATA_SETTLE_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
    {
        return Duration::from_millis(ms);
    }
    PUBLISH_SETTLE
}

/// Whether a refresh publishes the changes it resolved.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Publish {
    /// Defer past either publication threshold, unless a memory cap is met.
    WhenMany,
    /// Publish past either threshold once the recorded changes have settled.
    Settled,
    /// Whenever any path changed: the checkout went quiet.
    Always,
}

/// Executor request ids of a checkout's background work.
const BUILD_REQUEST: &str = "data-layer-build";
const FOLD_REQUEST: &str = "data-layer-fold";
const REFRESH_REQUEST: &str = "data-layer-refresh";
const RESCAN_REQUEST: &str = "data-layer-rescan";
const FILL_REQUEST: &str = "data-layer-meaning-fill";

/// Where a checkout's background work runs. Under the daemon the root's
/// executor admits it first, so a root that is unbound starts none, and the
/// work then runs in a [`Pool`], never on an executor worker. A build, a fill
/// round or a refresh can take seconds to minutes; run as executor work it
/// held the root's lanes and the executor's heavy-build places for that long,
/// and every tool call on the root, and every other root's build, waited
/// behind it. The pool job carries the root's cancellation, so a root that
/// unbinds still stops it at its next checkpoint. A standalone AFT has no
/// executor and serves one root that is always bound, so there the work goes
/// straight to its pool.
struct Runner {
    root: PathBuf,
    /// Counts the calls that wait for the checkout's call graph, which puts
    /// its work before that of checkouts nobody waits for.
    waiters: Arc<super::callgraph::resolver_pool::Waiters>,
    executor: parking_lot::Mutex<Option<RootMaintenanceExecutor>>,
}

impl Runner {
    /// Runs `work` in `pool`. Work the executor refuses (the root is
    /// unbound, or the executor shut down) is dropped unrun, so anything it
    /// captured to mark itself running is released with it. Never falls back
    /// to running unadmitted under the daemon: that would put a retired root
    /// to work.
    fn run(&self, request_id: &'static str, pool: Pool, work: impl FnOnce() + Send + 'static) {
        self.submit(request_id, pool, work, false);
    }

    fn run_deferred(
        &self,
        request_id: &'static str,
        pool: Pool,
        work: impl FnOnce() + Send + 'static,
    ) {
        self.submit(request_id, pool, work, true);
    }

    fn turn(&self, request_id: &'static str, pool: Pool) -> Turn {
        match pool {
            Pool::Refresh
                if matches!(
                    request_id,
                    rebind::AFTER_WATCHER_START | rebind::WITHOUT_WATCHER
                ) =>
            {
                Turn::AfterWatcherStart
            }
            Pool::Refresh => Turn::Checkout {
                waiters: Arc::clone(&self.waiters),
                refresh: request_id == REFRESH_REQUEST,
            },
            // No call waits for a fold.
            Pool::Build if request_id == BUILD_REQUEST => Turn::Build {
                waiters: Arc::clone(&self.waiters),
            },
            Pool::Build | Pool::Fill | Pool::Symbols | Pool::Documents => Turn::InOrder,
        }
    }

    fn submit(
        &self,
        request_id: &'static str,
        pool: Pool,
        work: impl FnOnce() + Send + 'static,
        defer_admission: bool,
    ) {
        let turn = self.turn(request_id, pool);
        let executor = self.executor.lock().clone();
        let Some(executor) = executor else {
            pool.submit(turn, Box::new(work));
            return;
        };
        let cancellation = JobCancellation::new().with_root(&self.root);
        let admission_turn = turn.clone();
        let admit = move || {
            // The admission job only hands the work to its pool, so it holds
            // the root's maintenance lane for no longer than that.
            executor.submit_maintenance(
                request_id,
                Lane::MaintenanceCommit,
                cancellation,
                Box::new(move || {
                    // The executor gave the admitted job the root's lifecycle;
                    // carry it to the pool so the job can see an unbind.
                    let token =
                        crate::executor::current_job_cancellation().map(|token| token.fresh());
                    let job = move || {
                        let _cancel = token.map(crate::executor::install_job_cancellation);
                        work();
                    };
                    pool.submit(turn, Box::new(job));
                    crate::protocol::Response::success(request_id, serde_json::Value::Null)
                }),
            );
        };
        if defer_admission {
            // The executor checks that the root directory exists. Do that
            // in the pool so status can reply without waiting for disk I/O.
            pool.submit(admission_turn, Box::new(admit));
        } else {
            admit();
        }
    }
}

/// When a failed build is tried again.
#[derive(Default)]
struct FoldRetry {
    next: Option<Instant>,
    own: bool,
    other: bool,
    timer: Option<crate::shared_timer::Timer>,
}

const FOLD_RETRY: Duration = Duration::from_secs(120);

impl FoldRetry {
    fn set(&mut self, other: bool, pending: bool) {
        if other {
            self.other = pending;
        } else {
            self.own = pending;
        }
    }

    fn job(&self) -> Option<bool> {
        if self.own {
            Some(false)
        } else {
            self.other.then_some(true)
        }
    }
}

#[derive(Default)]
struct BuildRetry {
    /// No build starts before this; a shared deadline starts one then.
    at: Option<Instant>,
    in_a_row: u32,
    timer: Option<crate::shared_timer::Timer>,
    only_bound: bool,
}

/// A scheduled lane pause has one clock and one wakeup, regardless of how
/// many checkouts are waiting for that embedding model.
#[derive(Default)]
struct FillPauses(std::collections::HashMap<String, FillPause>);

struct FillPause {
    pause: crate::synapse_embed::LanePause,
    at: Instant,
    waiters: std::collections::HashMap<PathBuf, Weak<Work>>,
}

impl FillPauses {
    /// Returns true when the lane needs its first wakeup thread.
    fn record(
        &mut self,
        mut pause: crate::synapse_embed::LanePause,
        now_ms: u64,
        now: Instant,
    ) -> bool {
        if pause.paused_until_ms == 0 {
            if self.0.get(&pause.lane_id).is_some_and(|entry| {
                now < entry.at
                    && entry.pause.reason == pause.reason
                    && entry.pause.retry_after_ms == pause.retry_after_ms
            }) {
                return false;
            }
            pause.paused_until_ms = now_ms.saturating_add(pause.retry_after_ms.unwrap_or(0));
        }
        let at = now + Duration::from_millis(pause.paused_until_ms.saturating_sub(now_ms));
        let first = !self.0.contains_key(&pause.lane_id);
        let entry = self
            .0
            .entry(pause.lane_id.clone())
            .or_insert_with(|| FillPause {
                pause: pause.clone(),
                at,
                waiters: Default::default(),
            });
        if first
            || entry.pause.paused_until_ms != pause.paused_until_ms
            || entry.pause.reason != pause.reason
        {
            crate::slog_info!(
                "data layer meaning fill paused: lane={} until_ms={} reason={}",
                pause.lane_id,
                pause.paused_until_ms,
                pause.reason
            );
            entry.at = at;
            entry.pause = pause;
        }
        first
    }

    fn park(&mut self, lane: &str, root: &Path, work: Weak<Work>, now: Instant) -> bool {
        let Some(entry) = self.0.get_mut(lane).filter(|entry| now < entry.at) else {
            return false;
        };
        crate::synapse_embed::share_lane_pause(root, &entry.pause);
        entry.waiters.insert(root.to_path_buf(), work);
        true
    }
}

fn fill_pauses() -> &'static parking_lot::Mutex<FillPauses> {
    static PAUSES: OnceLock<parking_lot::Mutex<FillPauses>> = OnceLock::new();
    PAUSES.get_or_init(Default::default)
}

static FILL_PAUSE_CHANGED: parking_lot::Condvar = parking_lot::Condvar::new();

fn wake_paused_fills(lane: String) {
    loop {
        let waiters = {
            let mut pauses = fill_pauses().lock();
            let Some(entry) = pauses.0.get(&lane) else {
                return;
            };
            let wait = entry.at.saturating_duration_since(Instant::now());
            if !wait.is_zero() {
                FILL_PAUSE_CHANGED.wait_for(&mut pauses, wait);
                continue;
            }
            pauses.0.remove(&lane).unwrap().waiters
        };
        for work in waiters.into_values().filter_map(|work| work.upgrade()) {
            work.start_fill();
        }
        return;
    }
}

/// A checkout and the state of its background work, shared by the work
/// itself and the handle that starts it.
struct Work {
    checkout: Arc<Checkout>,
    documents: documents::Fill,
    document_vectors: document_vectors::Fill,
    runner: Runner,
    missing_sources: parking_lot::Mutex<MissingSources>,
    stopped: AtomicBool,
    /// Worker-only routes leave changes pending until an exact read, or a
    /// bind after the first one.
    background_refresh: AtomicBool,
    /// A bind left its refresh out, since only workers bind the root and
    /// nobody has used its call graph.
    bind_left_out: AtomicBool,
    /// An exact reader can join a refresh already queued by maintenance.
    refresh_requested: AtomicBool,
    /// A build is queued or running.
    building: Arc<AtomicBool>,
    /// Somebody asked for a build, and none has started for it yet.
    build_requested: AtomicBool,
    /// Counts build tasks through their final follow-up scheduling, including
    /// tasks that overlap after clearing their `building` flags.
    #[cfg(any(test, feature = "test-support"))]
    build_tasks: Arc<std::sync::atomic::AtomicUsize>,
    /// A fold of the checkout's segments is queued or running.
    folding: Arc<AtomicBool>,
    fold_retry: parking_lot::Mutex<FoldRetry>,
    /// A call-graph refresh is queued or running.
    refreshing: Arc<AtomicBool>,
    #[cfg(any(test, feature = "test-support"))]
    refreshes_started: std::sync::atomic::AtomicUsize,
    /// How many times fresh-view readers checked for a ready view.
    #[cfg(test)]
    fresh_view_checks: std::sync::atomic::AtomicUsize,
    #[cfg(any(test, feature = "test-support"))]
    refresh_hold: Arc<AtomicBool>,
    /// Timer requests survive a refresh already running when they arrive.
    publish_requested: parking_lot::Mutex<Publish>,
    publish_waiting_for_space: AtomicBool,
    settle: Option<Arc<QuietTimer>>,
    /// The quiet period this checkout was opened with; `None` for a side copy.
    quiet_period: Option<Duration>,
    /// When a checkout only workers use publishes what its queries resolved
    /// (see [`resolved_publication`]).
    resolved_publication: parking_lot::Mutex<BuildRetry>,
    /// When the checkout publishes over another version's publication (see
    /// [`own_turn`]).
    own_turn: parking_lot::Mutex<Option<crate::shared_timer::Timer>>,
    many_since: parking_lot::Mutex<Option<Instant>>,
    #[cfg(test)]
    publication_delay: parking_lot::Mutex<Duration>,
    #[cfg(any(test, feature = "test-support"))]
    publications_started: std::sync::atomic::AtomicUsize,
    /// A comparison with the files is queued, running or waiting to be tried
    /// again (see [`gap_retry`]).
    rescanning: AtomicBool,
    /// The watcher lost events and no comparison made since has recorded what
    /// changed, so an answer may lack changes that nothing else reports.
    lost_changes: AtomicBool,
    retry: std::sync::Mutex<BuildRetry>,
    /// When a refresh that was refused as busy is tried again.
    busy_retry: parking_lot::Mutex<busy_retry::BusyRetry>,
    gap_retry: parking_lot::Mutex<gap_retry::GapRetry>,
    rebind: parking_lot::Mutex<rebind::Rebind>,
    /// A comparison that bounds what the watcher may miss is running.
    comparing_in_background: Arc<AtomicBool>,
    /// Told when a build, refresh or fill round ends (see
    /// [`DataCheckout::on_status_change`]).
    status_listener: std::sync::Mutex<Option<StatusListener>>,
    #[cfg(any(test, feature = "test-support"))]
    status_summary_paused: std::sync::Mutex<bool>,
    /// Meaning search: its vector plane and the fill that embeds for it.
    meaning: Meaning,
    /// A fill round is queued or running.
    filling: Arc<AtomicBool>,
    /// Every publication requests a newer fill. A counter avoids losing a
    /// wakeup between claiming the running flag and surveying the publication.
    fill_requested: std::sync::atomic::AtomicU64,
    battery_fill: parking_lot::Mutex<battery_fill::CodeFill>,
    #[cfg(feature = "wasm-grammars")]
    grammar_driving: Arc<AtomicBool>,
    /// When a failed fill is tried again.
    fill_retry: std::sync::Mutex<BuildRetry>,
}

#[cfg(any(test, feature = "test-support"))]
fn build_holds_for_test() -> &'static std::sync::Mutex<std::collections::HashSet<PathBuf>> {
    static HOLDS: OnceLock<std::sync::Mutex<std::collections::HashSet<PathBuf>>> = OnceLock::new();
    HOLDS.get_or_init(Default::default)
}

/// Holds every build of the checkout at `root` before it starts, until the
/// returned guard drops, so a test can look at a checkout that is building.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn hold_builds_for_test(root: &Path) -> BuildHold {
    build_holds_for_test()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(crate::path_identity::normalize_path(root));
    BuildHold(crate::path_identity::normalize_path(root))
}

/// See [`hold_builds_for_test`].
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub struct BuildHold(PathBuf);

#[cfg(any(test, feature = "test-support"))]
impl Drop for BuildHold {
    fn drop(&mut self) {
        build_holds_for_test()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.0);
    }
}

#[cfg(any(test, feature = "test-support"))]
fn callgraph_waits_for_test(
) -> &'static std::sync::Mutex<std::collections::HashMap<PathBuf, Duration>> {
    static WAITS: OnceLock<std::sync::Mutex<std::collections::HashMap<PathBuf, Duration>>> =
        OnceLock::new();
    WAITS.get_or_init(Default::default)
}

/// Makes call-graph reads of the checkout at `root` wait `wait` instead of
/// their usual limit until the returned guard drops, so a test that holds the
/// build back gets its "still building" answer without waiting the full minute.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn set_callgraph_wait_for_test(root: &Path, wait: Duration) -> CallgraphWait {
    callgraph_waits_for_test()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(root.to_path_buf(), wait);
    CallgraphWait(root.to_path_buf())
}

/// See [`set_callgraph_wait_for_test`].
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub struct CallgraphWait(PathBuf);

#[cfg(any(test, feature = "test-support"))]
impl Drop for CallgraphWait {
    fn drop(&mut self) {
        callgraph_waits_for_test()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.0);
    }
}

impl Work {
    #[cfg(any(test, feature = "test-support"))]
    fn settle_for_test(&self) -> &Arc<QuietTimer> {
        self.settle.as_ref().expect("fixture has a settle timer")
    }

    /// Starts a build unless one is queued or running, or a failed one is
    /// waiting to be tried again. A build that fails is tried again after a
    /// wait that doubles each time, until one succeeds or the checkout is
    /// dropped; the wait uses the shared timer, never an executor worker.
    /// Returns whether this call queued a build, so its cause is logged once.
    fn start_build(self: &Arc<Self>, requested: bool) -> bool {
        if self.stopped.load(Ordering::Acquire)
            || (!requested && !self.background_refresh.load(Ordering::Acquire))
        {
            return false;
        }
        if requested {
            self.build_requested.store(true, Ordering::Release);
        }
        {
            let retry = self
                .retry
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if retry.at.is_some_and(|at| Instant::now() < at) {
                return false;
            }
        }
        if !self.checkout.disk_retry_ready(WriteClass::Large) {
            self.retry_build_later(&DataError::DiskFullWaiting);
            return false;
        }
        if self.building.swap(true, Ordering::AcqRel) {
            return false;
        }
        #[cfg(any(test, feature = "test-support"))]
        let build_task = BuildTaskGuard::new(&self.build_tasks);
        let flag = EndOnDrop::new(&self.building, &self.checkout);
        let Some(reservation) = self.checkout.reserve_build() else {
            return false;
        };
        let work = Arc::clone(self);
        self.runner.run(BUILD_REQUEST, Pool::Build, move || {
            #[cfg(any(test, feature = "test-support"))]
            let _build_task = build_task;
            #[cfg(any(test, feature = "test-support"))]
            while build_holds_for_test()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains(&crate::path_identity::normalize_path(work.checkout.root()))
            {
                std::thread::sleep(Duration::from_millis(5));
            }
            if work.stopped.load(Ordering::Acquire) {
                return;
            }
            // Somebody may have asked while this build, which nobody asked for,
            // was still queued. That request found a build and queued no other.
            let requested = work.build_requested.swap(false, Ordering::AcqRel);
            if !requested && !work.background_refresh.load(Ordering::Acquire) {
                drop(reservation);
                drop(flag);
                if work.build_requested.load(Ordering::Acquire) {
                    work.start_build(true);
                }
                return;
            }
            let result = work.checkout.build_reserved(false, reservation);
            drop(flag);
            work.checkout.notify_readiness_change();
            if !matches!(
                result,
                Err(DataError::Cancelled | DataError::DiskFullWaiting)
            ) {
                work.notify_status_change();
            }
            match result {
                Ok(report) => {
                    let retried_grammar = work.checkout.retry_grammar_gaps().unwrap_or(false);
                    work.ensure_grammar_driver();
                    *work
                        .retry
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = BuildRetry::default();
                    crate::slog_info!(
                        "data layer built {}: {} files, {} parsed, {} bytes; shared with other \
                         checkouts: {} text units, {} records, {} fragments",
                        work.checkout.root().display(),
                        report.files,
                        report.parsed_files,
                        report.segment_bytes,
                        report.shared.text_units,
                        report.shared.records,
                        report.shared.fragments
                    );
                    // Finish the build's follow-up refresh: a call-graph query
                    // may already be waiting for changes recorded while it ran.
                    work.start_refresh(
                        if retried_grammar {
                            Publish::Always
                        } else {
                            Publish::WhenMany
                        },
                        work.checkout.graph_was_read() || work.bind_refreshes(),
                    );
                    // Meaning search fills what the published files need.
                    work.start_fill();
                    work.resume_comparison();
                }
                // Runs again when the root is bound and asks for it.
                Err(DataError::Cancelled) => {}
                Err(error) => work.retry_build_later(&error),
            }
        });
        true
    }

    fn retry_build_later(self: &Arc<Self>, error: &DataError) {
        let waiting = matches!(error, DataError::DiskFullWaiting);
        let wait = {
            let mut retry = self
                .retry
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !waiting {
                retry.in_a_row += 1;
            }
            let wait = backoff(BUILD_RETRY, BUILD_RETRY_MAX, retry.in_a_row);
            retry.at = Some(Instant::now() + wait);
            retry.timer.take();
            wait
        };
        if !waiting {
            tracing::warn!(
                path = %self.checkout.root().display(), retry_ms = wait.as_millis(),
                code = error.code(), error = %error,
                "data layer build failed and will be retried"
            );
        }
        self.arm_build_retry();
    }

    fn arm_build_retry(self: &Arc<Self>) {
        let mut retry = self
            .retry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(at) = retry.at else { return };
        if !self.maintains_folds() || retry.timer.is_some() {
            return;
        }
        retry.timer = self.checkout_retry_timer(at, |work| {
            work.retry
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .timer
                .take();
            work.start_build(false);
        });
    }

    fn checkout_retry_timer(
        self: &Arc<Self>,
        at: Instant,
        fire: impl Fn(&Arc<Self>) + Send + 'static,
    ) -> Option<crate::shared_timer::Timer> {
        let weak = Arc::downgrade(self);
        crate::shared_timer::Timer::at(at, move || {
            if let Some(work) = weak
                .upgrade()
                .filter(|work| !work.stopped.load(Ordering::Acquire))
            {
                fire(&work);
            }
            None
        })
        .ok()
    }

    /// Resolves the call graph again until no recorded change is pending,
    /// unless a refresh is queued or running already. A change recorded
    /// while it runs is picked up by its next pass, or, if it was just
    /// ending, by the check after it lets go of the flag. A refresh that
    /// finds the stored call graph damaged starts a build, which replaces it.
    /// `requested` keeps an exact read, and what [`Self::bind_refreshes`]
    /// allows a bind, eligible on worker-only roots.
    fn start_refresh(self: &Arc<Self>, publish: Publish, requested: bool) {
        if self.stopped.load(Ordering::Acquire)
            || (!requested && !self.background_refresh.load(Ordering::Acquire))
        {
            return;
        }
        if !self.checkout.planes().callgraph {
            // Without a call graph there is nothing to resolve: the changes
            // laid over the text index are folded in by a text-only build,
            // which takes about a second, once the checkout goes quiet or
            // many have piled up.
            let changed = self.checkout.changed_paths();
            if changed > 0 && (publish == Publish::Always || changed >= PUBLISH_AT) {
                self.start_build(requested);
            }
            return;
        }
        // Luau chunk maps use published outlines, unlike built-in chunking.
        let publish = if self.checkout.has_unpublished_grammar_changes() {
            Publish::Always
        } else {
            publish
        };
        let unpublished = publish != Publish::WhenMany
            && (self.checkout.changed_paths() > 0 || self.checkout.own_turn_due());
        if !(pending(&self.checkout) || unpublished) {
            return;
        }
        if requested {
            self.refresh_requested.store(true, Ordering::Release);
        }
        {
            let mut requested = self.publish_requested.lock();
            *requested = (*requested).max(publish);
        }
        if self.checkout.is_building() {
            return;
        }
        if self.refreshing.swap(true, Ordering::AcqRel) {
            return;
        }
        let flag = EndOnDrop::new(&self.refreshing, &self.checkout);
        let work = Arc::clone(self);
        // A refresh changes only the checkout, behind its own lock, so it
        // runs beside the root's reads and edits, one at a time per root
        // (the `refreshing` flag), in the refresh pool.
        // Removing the last non-worker route prevents later refreshes from
        // starting, but this refresh must finish for queries already waiting.
        self.runner.run(REFRESH_REQUEST, Pool::Refresh, move || {
            if work.stopped.load(Ordering::Acquire) {
                return;
            }
            if crate::executor::current_job_root_unbound() {
                // Its folder was closed while it waited for a place. The next
                // bind asks again, unless it came before this let go of the
                // flag and took the refresh for queued.
                drop(flag);
                if !crate::executor::current_job_root_unbound() {
                    let requested = work.refresh_requested.load(Ordering::Acquire);
                    work.start_refresh(Publish::WhenMany, requested);
                }
                return;
            }
            let mut flag = Some(flag);
            let mut requested = false;
            #[cfg(any(test, feature = "test-support"))]
            work.refreshes_started.fetch_add(1, Ordering::SeqCst);
            #[cfg(any(test, feature = "test-support"))]
            while work.refresh_hold.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(5));
            }
            loop {
                requested |= work.refresh_requested.swap(false, Ordering::AcqRel);
                let result = work.checkout.refresh_callgraph();
                requested |= work.refresh_requested.swap(false, Ordering::AcqRel);
                if work.checkout.is_building() {
                    return;
                }
                if !matches!(result, Ok(None) | Err(DataError::Cancelled)) {
                    work.notify_status_change();
                }
                // Before the flag is free for another refresh, so that an older
                // result cannot change the retry after a newer one.
                match &result {
                    Err(DataError::Busy(_)) => work.retry_busy_refresh(),
                    Err(DataError::Cancelled) => {}
                    _ => work.busy_retry.lock().clear(),
                }
                if matches!(result, Ok(Some(_))) {
                    let retried_grammar = work.checkout.retry_grammar_gaps().unwrap_or(false);
                    if retried_grammar {
                        *work.publish_requested.lock() = Publish::Always;
                    }
                    work.ensure_grammar_driver();
                    if result
                        .as_ref()
                        .is_ok_and(|stats| stats.as_ref().is_some_and(|stats| stats.published))
                    {
                        // The refresh replaced the publication itself, as a
                        // build does, so semantic search can embed and index
                        // the newly published content.
                        work.start_fill();
                    }
                    continue;
                }
                match &result {
                    Err(DataError::Cancelled) => return,
                    Err(DataError::DiskFull | DataError::DiskFullWaiting) => {}
                    Err(error) => tracing::warn!(
                        path = %work.checkout.root().display(), code = error.code(), error = %error,
                        "data layer call-graph refresh failed"
                    ),
                    Ok(_) => {
                        let publish = std::mem::replace(
                            &mut *work.publish_requested.lock(),
                            Publish::WhenMany,
                        );
                        if pending(&work.checkout) {
                            let mut requested = work.publish_requested.lock();
                            *requested = (*requested).max(publish);
                            continue;
                        }
                        if !work.maybe_publish(publish, requested) {
                            work.retry_resolved_publication();
                            return;
                        }
                    }
                }
                drop(flag.take());
                match result {
                    Err(DataError::Damaged(_)) => {
                        work.start_build(requested);
                        return;
                    }
                    Err(error @ (DataError::DiskFull | DataError::DiskFullWaiting)) => {
                        work.retry_build_later(&error);
                        return;
                    }
                    // The changes stay pending; the next change or query
                    // that waits for the call graph tries again, or the
                    // timer of a refresh that was refused as busy.
                    Err(_) => return,
                    Ok(_) => {}
                }
                if !(pending(&work.checkout) || *work.publish_requested.lock() != Publish::WhenMany)
                    || work.refreshing.swap(true, Ordering::AcqRel)
                {
                    return;
                }
                flag = Some(EndOnDrop::new(&work.refreshing, &work.checkout));
            }
        });
    }

    /// Publishes the changes a refresh resolved, when `publish` asks for it,
    /// and folds the checkout's segments once publications of changes have
    /// piled up. Returns false when a failed publication is deferred, so the
    /// refresh worker yields rather than retrying at once. The settle timer
    /// tries again; it is off on a checkout only workers use, where the
    /// caller arms [`Work::retry_resolved_publication`] instead.
    fn maybe_publish(self: &Arc<Self>, publish: Publish, requested: bool) -> bool {
        let changed = self.checkout.changed_paths();
        let refreshed = self.checkout.refreshed_files();
        let many = changed >= PUBLISH_AT || refreshed >= PUBLISH_AT_REFRESHED;
        let capped = {
            let mut since = self.many_since.lock();
            if many {
                since.get_or_insert_with(Instant::now).elapsed() >= PUBLISH_MAX_WAIT
                    || refreshed >= PUBLISH_MAX_REFRESHED
            } else {
                *since = None;
                false
            }
        };
        self.arm_own_turn();
        if changed == 0 && !self.checkout.own_turn_due() {
            return true;
        }
        if publish != Publish::Always && !many {
            if !self.background_refresh.load(Ordering::Acquire) {
                self.arm_resolved_publication(false);
            }
            return true;
        }
        if let Some(settle) = &self.settle {
            if publish != Publish::Always
                && !capped
                && (publish == Publish::WhenMany || !settle.due())
            {
                if self.background_refresh.load(Ordering::Acquire) {
                    settle.arm();
                } else {
                    self.arm_resolved_publication(true);
                }
                return true;
            }
        }
        // A change can arrive after the worker's final refresh, including
        // while a timer request is being handled. Never start with it pending.
        if pending(&self.checkout) {
            let mut requested = self.publish_requested.lock();
            *requested = (*requested).max(publish);
            return true;
        }
        if !self.publication_retry_ready() {
            return false;
        }
        #[cfg(any(test, feature = "test-support"))]
        self.publications_started.fetch_add(1, Ordering::SeqCst);
        #[cfg(test)]
        {
            let delay = *self.publication_delay.lock();
            std::thread::sleep(delay);
        }
        #[cfg(all(
            any(test, feature = "test-support"),
            feature = "wasm-grammars",
            feature = "test-hooks",
            not(all(target_os = "windows", target_arch = "aarch64"))
        ))]
        super::test_gates::arrive(
            self.checkout.root(),
            super::test_gates::Point::DeltaPublication,
        );
        match self.checkout.publish_changes() {
            Ok(Some(report)) => {
                self.publish_waiting_for_space
                    .store(false, Ordering::Release);
                self.resolved_publication.lock().in_a_row = 0;
                *self.many_since.lock() = None;
                crate::slog_info!(
                    "data layer published changes for {}: {} paths, {} fragments, {} text units, {} segments ({} read in all, {} retired), {:.0} ms",
                    self.checkout.root().display(),
                    report.paths,
                    report.fragments,
                    report.text_units,
                    report.segments,
                    report.read_segments,
                    report.retired_segments,
                    report.ms
                );
                self.after_publish(&report);
            }
            Ok(None) => {
                self.publish_waiting_for_space
                    .store(false, Ordering::Release);
                self.resolved_publication.lock().in_a_row = 0;
                self.arm_own_turn();
                // Adoption can send edits back through graph resolution.
                // Keep this attempt's publish policy for when they are ready.
                if pending(&self.checkout) {
                    let mut requested = self.publish_requested.lock();
                    *requested = (*requested).max(publish);
                } else if self.checkout.was_retired() {
                    // Nothing in the store holds what the changes build on.
                    self.start_build(requested);
                }
            }
            Err(DataError::Cancelled) => {}
            Err(DataError::DiskFullWaiting) => {
                self.defer_full_publication();
                return false;
            }
            Err(error @ DataError::Damaged(_)) => {
                if self.start_build(requested) {
                    tracing::warn!(
                        path = %self.checkout.root().display(), code = "damaged", error = %error,
                        "data layer could not publish changes; rebuilding the stored call graph"
                    );
                }
            }
            Err(error) => {
                if matches!(error, DataError::DiskFull) {
                    self.defer_full_publication();
                    self.notify_status_change();
                } else {
                    *self.publish_requested.lock() = Publish::Always;
                    if let Some(settle) = &self.settle {
                        settle.changed();
                    }
                }
                tracing::warn!(
                    path = %self.checkout.root().display(), code = error.code(), error = %error,
                    "data layer could not publish changes"
                );
                return false;
            }
        }
        true
    }

    fn defer_full_publication(&self) {
        self.publish_waiting_for_space
            .store(true, Ordering::Release);
        *self.publish_requested.lock() = Publish::Always;
        if let Some(settle) = &self.settle {
            settle.changed();
        }
    }

    fn publication_retry_ready(&self) -> bool {
        if !self.checkout.disk_paused(WriteClass::Small) {
            self.publish_waiting_for_space
                .store(false, Ordering::Release);
        }
        if self.publish_waiting_for_space.load(Ordering::Acquire) {
            if let Some(settle) = self.settle.as_ref().filter(|settle| !settle.due()) {
                settle.arm();
                return false;
            }
        }
        if !self.checkout.disk_retry_ready(WriteClass::Small) {
            self.defer_full_publication();
            return false;
        }
        true
    }

    /// Folds the checkout's segments when a publication of its changes left
    /// it reading from too many, and otherwise looks for another checkout
    /// of the family that is due a fold and has not published to get one
    /// (see [`Checkout::fold_other`]): at most one fold per publication.
    fn after_publish(self: &Arc<Self>, report: &DeltaReport) {
        #[cfg(feature = "wasm-grammars")]
        if self.checkout.view().is_some_and(|view| {
            view.current_state().paths().iter().any(|record| {
                super::vectors::native_path(&record.path)
                    .is_some_and(|path| super::grammar::downloaded_language(&path).is_some())
            })
        }) {
            self.start_fill();
        }
        if report.wants_fold() {
            self.start_fold();
        } else if self.settle.is_some() {
            self.start_fold_other();
        }
    }

    /// Folds, on its behalf, the other checkout of the family most due a
    /// fold, unless a fold of this root is queued or running already. It
    /// runs in the build pool and takes the store's writer as a fold does.
    fn start_fold_other(self: &Arc<Self>) {
        self.start_fold_other_job(false);
    }

    fn start_fold_other_job(self: &Arc<Self>, from_retry: bool) -> bool {
        if !self.begin_fold(true, from_retry) {
            return false;
        }
        let flag = EndOnDrop::new(&self.folding, &self.checkout);
        let work = Arc::clone(self);
        self.runner.run(FOLD_REQUEST, Pool::Build, move || {
            if !work.fold_started(true, from_retry) {
                return;
            }
            let result = work.checkout.fold_other();
            drop(flag);
            work.fold_finished(true, &result);
            match result {
                Ok(report) => match (&report.fold, &report.skipped) {
                    (Some(fold), _) => crate::slog_info!(
                        "data layer folded {} on behalf of {}: examined {} checkouts in {:.0} ms; it read {} segments only it reads, {} in all; {} segments into one of {} bytes ({} text units, {} records, {} fragments; shared with other checkouts: {} text units, {} records, {} fragments; {} retired), {:.0} ms",
                        report.root.as_deref().unwrap_or(std::path::Path::new("?")).display(),
                        work.checkout.root().display(),
                        report.examined,
                        report.examine_ms,
                        report.own_segments,
                        report.read_segments,
                        fold.read_before,
                        fold.segment_bytes,
                        fold.text_units,
                        fold.records,
                        fold.fragments,
                        fold.shared.text_units,
                        fold.shared.records,
                        fold.shared.fragments,
                        fold.retired_segments,
                        report.ms
                    ),
                    (None, Some(why)) => crate::slog_info!(
                        "data layer cannot fold {} on behalf of {} ({why}); examined {} checkouts in {:.0} ms",
                        report.root.as_deref().unwrap_or(std::path::Path::new("?")).display(),
                        work.checkout.root().display(),
                        report.examined,
                        report.examine_ms
                    ),
                    (None, None) => crate::slog_debug!(
                        "data layer: no other checkout of {} is due a fold; examined {} checkouts in {:.0} ms",
                        work.checkout.root().display(),
                        report.examined,
                        report.examine_ms
                    ),
                },
                Err(DataError::Cancelled | DataError::DiskFullWaiting) => {}
                Err(error) => crate::slog_warn!(
                    "data layer could not fold another checkout on behalf of {}: {error}",
                    work.checkout.root().display()
                ),
            }
        });
        true
    }

    /// Folds the segments the checkout reads into one, unless a fold is
    /// queued or running already. It runs in the build pool and takes the
    /// store's writer as a build does, but reads no file and parses
    /// nothing (see [`Checkout::fold`]). When the store cannot give what
    /// it needs, the checkout is built again whole instead.
    fn start_fold(self: &Arc<Self>) {
        self.start_fold_job(false);
    }

    fn start_fold_job(self: &Arc<Self>, from_retry: bool) -> bool {
        if !self.begin_fold(false, from_retry) {
            return false;
        }
        let flag = EndOnDrop::new(&self.folding, &self.checkout);
        let work = Arc::clone(self);
        self.runner.run(FOLD_REQUEST, Pool::Build, move || {
            if !work.fold_started(false, from_retry) {
                // A build queued or running writes everything again anyway.
                return;
            }
            let result = work.checkout.fold();
            drop(flag);
            work.fold_finished(false, &result);
            match result {
                Ok(Folded::Done(report)) => {
                    crate::slog_info!(
                        "data layer folded {}: {} segments into one of {} bytes ({} text units, {} records, {} fragments; shared with other checkouts: {} text units, {} records, {} fragments; {} retired), {:.0} ms",
                        work.checkout.root().display(),
                        report.read_before,
                        report.segment_bytes,
                        report.text_units,
                        report.records,
                        report.fragments,
                        report.shared.text_units,
                        report.shared.records,
                        report.shared.fragments,
                        report.retired_segments,
                        report.ms
                    );
                    work.notify_status_change();
                    // Changes recorded meanwhile are resolved again over the
                    // new publication.
                    work.start_refresh(Publish::WhenMany, false);
                }
                Ok(Folded::Superseded) => {
                    work.arm_own_turn();
                    work.notify_status_change();
                    work.start_refresh(Publish::WhenMany, false);
                }
                Ok(Folded::NeedsBuild(why)) => {
                    if work.start_build(false) {
                        crate::slog_info!(
                            "data layer cannot fold the segments of {} ({why}); building it again whole",
                            work.checkout.root().display()
                        );
                    }
                }
                Err(DataError::Cancelled | DataError::DiskFullWaiting) => {}
                // The next publication that leaves too many segments tries
                // again.
                Err(error) => tracing::warn!(
                    path = %work.checkout.root().display(), code = error.code(), error = %error,
                    "data layer could not fold the index segments"
                ),
            }
        });
        true
    }

    fn maintains_folds(&self) -> bool {
        !self.stopped.load(Ordering::Acquire) && self.background_refresh.load(Ordering::Acquire)
    }

    fn begin_fold(self: &Arc<Self>, other: bool, from_retry: bool) -> bool {
        if !self.maintains_folds() {
            return false;
        }
        let mut retry = self.fold_retry.lock();
        if !from_retry && retry.next.is_some() {
            // In particular an own fold following a publication cannot be
            // lost behind a retry of another checkout's fold.
            retry.set(other, true);
            return false;
        }
        if !from_retry && !self.checkout.disk_retry_ready(WriteClass::Large) {
            drop(retry);
            self.retry_fold_later(other);
            return false;
        }
        !self.folding.swap(true, Ordering::AcqRel)
    }

    fn retry_fold_later(self: &Arc<Self>, other: bool) {
        let mut retry = self.fold_retry.lock();
        retry.set(other, true);
        retry.next = Some(Instant::now() + FOLD_RETRY);
        drop(retry);
        self.arm_fold_retry();
    }

    fn fold_started(self: &Arc<Self>, other: bool, from_retry: bool) -> bool {
        let mut retry = self.fold_retry.lock();
        if !self.maintains_folds() {
            // A retry remains pending until the job actually starts, so an
            // unbind between the timer dispatch and work cannot lose it.
            return false;
        }
        if self.building.load(Ordering::Acquire) {
            drop(retry);
            if from_retry {
                self.retry_fold_later(other);
            }
            return false;
        }
        if from_retry {
            retry.set(other, false);
            if retry.job().is_none() {
                retry.next = None;
            }
        }
        true
    }

    fn fold_finished<T>(self: &Arc<Self>, other: bool, result: &Result<T, DataError>) {
        if matches!(
            result,
            Err(DataError::DiskFull | DataError::DiskFullWaiting)
        ) {
            if matches!(result, Err(DataError::DiskFull)) {
                self.notify_status_change();
            }
            self.retry_fold_later(other);
        } else {
            self.arm_fold_retry();
        }
    }

    fn arm_fold_retry(self: &Arc<Self>) {
        let mut retry = self.fold_retry.lock();
        let Some(at) = retry.next else {
            return;
        };
        if !self.maintains_folds() || retry.timer.is_some() {
            return;
        }
        let weak = Arc::downgrade(self);
        retry.timer = crate::shared_timer::Timer::at(at, move || {
            if let Some(work) = weak.upgrade() {
                let mut retry = work.fold_retry.lock();
                retry.timer.take();
                if !work.maintains_folds() {
                    return None;
                }
                let other = retry.job();
                drop(retry);
                if let Some(other) = other {
                    if !work.checkout.disk_retry_ready(WriteClass::Large) {
                        work.retry_fold_later(other);
                    } else {
                        let started = if other {
                            work.start_fold_other_job(true)
                        } else {
                            work.start_fold_job(true)
                        };
                        if !started && work.maintains_folds() {
                            work.retry_fold_later(other);
                        }
                    }
                }
            }
            None
        })
        .ok();
    }

    /// Whether a bind may bring the call graph up to date. A root that only
    /// workers bind keeps its changes pending until somebody uses its call
    /// graph, after each use again: a use brings the graph up to date itself,
    /// and a worker's checkout is bound again for every program the worker
    /// runs. The same goes for one whose call graph only has another version, as
    /// after an update of AFT; one without a published index, or without a call
    /// graph, catches up at every bind. What is left out here runs once a
    /// session other than a worker's joins.
    fn bind_refreshes(&self) -> bool {
        let refreshes = || self.background_refresh.load(Ordering::SeqCst);
        let must_build = self.checkout.needs_build() && !self.checkout.graph_build_can_wait();
        if refreshes() || !self.checkout.planes().callgraph || must_build {
            return true;
        }
        // Looked at again after the note, so a session that joins meanwhile
        // either finds the note or is seen here.
        self.bind_left_out.store(true, Ordering::SeqCst);
        refreshes()
    }

    /// Catches up after a bind.
    fn catch_up_after_bind(self: &Arc<Self>) {
        self.ensure_grammar_driver();
        self.catch_up(Publish::WhenMany, self.bind_refreshes());
    }

    /// Builds the checkout if it needs it, and refreshes its call graph
    /// otherwise.
    fn catch_up(self: &Arc<Self>, publish: Publish, requested: bool) {
        if !requested && !self.background_refresh.load(Ordering::Acquire) {
            return;
        }
        self.ensure_grammar_driver();
        if self.checkout.needs_build() {
            // Nothing published, or only the text index: a build that
            // published it first stopped before the call graph.
            self.start_build(requested);
        } else {
            self.start_refresh(publish, requested);
        }
    }

    /// Grammar I/O belongs to maintenance, never to a call-graph reader. A
    /// checkout without unavailable grammar members needs no polling thread.
    fn ensure_grammar_driver(self: &Arc<Self>) {
        #[cfg(feature = "wasm-grammars")]
        {
            if self.settle.is_none()
                || self.stopped.load(Ordering::Acquire)
                || !self.checkout.planes().callgraph
                || self.checkout.grammar_gap_languages().is_empty()
                || self.grammar_driving.swap(true, Ordering::AcqRel)
            {
                return;
            }
            let flag = ClearOnDrop(Arc::clone(&self.grammar_driving));
            let weak = Arc::downgrade(self);
            let _ = std::thread::Builder::new()
                .name("aft-grammar-refresh".into())
                .spawn(move || {
                    let _flag = flag;
                    #[cfg(all(
                        any(test, feature = "test-support"),
                        feature = "wasm-grammars",
                        feature = "test-hooks",
                        not(all(target_os = "windows", target_arch = "aarch64"))
                    ))]
                    if let Some(work) = weak.upgrade() {
                        super::test_gates::arrive(
                            work.checkout.root(),
                            super::test_gates::Point::GrammarSubscription,
                        );
                    }
                    let (wake, ready) = std::sync::mpsc::channel();
                    let mut subscriptions = std::collections::BTreeMap::new();
                    loop {
                        let Some(work) = weak
                            .upgrade()
                            .filter(|work| !work.stopped.load(Ordering::Acquire))
                        else {
                            break;
                        };
                        let languages = work.checkout.grammar_gap_languages();
                        subscriptions.retain(|language, _| languages.contains(language));
                        for language in languages {
                            let Some(registry) = crate::grammar::registry(language) else {
                                continue;
                            };
                            if registry.status_snapshot().is_some_and(|status| {
                                !matches!(
                                    status.state,
                                    crate::grammar::GrammarState::NotDownloaded
                                        | crate::grammar::GrammarState::Downloading
                                        | crate::grammar::GrammarState::NetworkRetry
                                        | crate::grammar::GrammarState::StorageRetry
                                )
                            }) {
                                subscriptions.remove(language);
                                continue;
                            }
                            subscriptions
                                .entry(language)
                                .or_insert_with(|| registry.subscribe_to(wake.clone()));
                        }
                        if subscriptions.is_empty() {
                            break;
                        }
                        drop(work);
                        let _ = ready.recv_timeout(Duration::from_secs(1));
                        let Some(work) = weak
                            .upgrade()
                            .filter(|work| !work.stopped.load(Ordering::Acquire))
                        else {
                            break;
                        };
                        // Retry a failed reread even if no further readiness event arrives.
                        if work.checkout.retry_ready_grammar_gaps().unwrap_or(false) {
                            work.start_refresh(Publish::Always, false);
                        }
                        for language in work.checkout.grammar_gap_languages() {
                            if let Some(registry) = crate::grammar::registry(language) {
                                if registry.retry_due() {
                                    let _ = registry.request();
                                }
                            }
                        }
                    }
                });
        }
    }

    fn running(&self) -> bool {
        self.building.load(Ordering::Acquire)
            || self.folding.load(Ordering::Acquire)
            || self.refreshing.load(Ordering::Acquire)
            || self.rescanning.load(Ordering::Acquire)
    }

    /// Starts a round of meaning search's fill, unless semantic search is
    /// off, a round is queued or running, or a failed fill is waiting to be
    /// tried again. A round that leaves files starts the next one, so a fill
    /// runs as a chain of jobs and other work on the root runs between
    /// them. A failed round is tried again after a wait that doubles each
    /// time, as a failed build is.
    fn start_fill(self: &Arc<Self>) {
        let requested = self
            .fill_requested
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1);
        if self.stopped.load(Ordering::Acquire) {
            return;
        }
        if !self.meaning.enabled() || self.meaning.reads_only() {
            return;
        }
        if self.park_for_lane_pause() || self.park_for_battery() {
            return;
        }
        {
            let retry = self
                .fill_retry
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if retry.at.is_some_and(|at| Instant::now() < at) {
                return;
            }
        }
        if !self.checkout.disk_retry_ready(WriteClass::Large) {
            self.defer_fill_retry(None);
            return;
        }
        if self.filling.swap(true, Ordering::AcqRel) {
            return;
        }
        let flag = ClearOnDrop(Arc::clone(&self.filling));
        let work = Arc::clone(self);
        self.runner.run(FILL_REQUEST, Pool::Fill, move || {
            if work.stopped.load(Ordering::Acquire) || crate::executor::current_job_cancelled() {
                // Runs again when the root is bound and a search asks.
                return;
            }
            // Another root may have learned of the pause while this job
            // waited for a place in the process-wide fill pool.
            if work.park_for_lane_pause() || work.park_for_battery() {
                drop(flag);
                // If the pause ended just as this job parked, its wakeup
                // may have seen the running flag. Recheck after releasing it.
                work.start_fill();
                return;
            }
            work.probe_document_model(true);
            let round = if work.meaning.empty_before_fill(&work.checkout) {
                Round::Idle
            } else {
                work.code_fill_round()
            };
            let more = matches!(round, Round::More);
            drop(flag);
            if !matches!(round, Round::DiskFullWaiting) {
                work.notify_status_change();
            }
            match round {
                Round::More => {},
                Round::Done => {
                    *work
                        .fill_retry
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = BuildRetry::default();
                    let totals = work.meaning.totals();
                    crate::slog_info!(
                        "data layer meaning fill finished for {}: {} files, {} chunks taken from the old meaning index, {} chunks embedded",
                        work.checkout.root().display(),
                        totals.files,
                        totals.chunks_imported,
                        totals.chunks_embedded
                    );
                }
                Round::Idle | Round::OnBattery(_) | Round::BatteryWaiting => {}
                Round::Waiting => work.wake_fill_when_family_free(),
                Round::DiskFullWaiting => work.defer_fill_retry(None),
                Round::Failed(failure) => work.retry_fill_later(failure.message()),
            }
            if more || work.fill_requested.load(Ordering::Acquire) != requested {
                work.start_fill();
            } else {
                work.code_fill_yielded();
            }
        });
    }

    /// After a fill round found another fill of the repository holding its
    /// lock: starts the fill again once that lock is free, waiting on the
    /// family's one waiting thread rather than in a fill-pool place.
    /// `start_fill` admits the new round through the root's executor, so a
    /// root unbound in the meantime runs none.
    fn wake_fill_when_family_free(self: &Arc<Self>) {
        let weak = Arc::downgrade(self);
        let waiting = super::fill_waiters::wake_when_free(
            self.checkout.family_dir(),
            Box::new(move || {
                if let Some(work) = weak.upgrade() {
                    work.start_fill();
                }
            }),
        );
        if !waiting {
            self.retry_fill_later("another fill of this repository holds its fill lock");
        }
    }

    fn retry_fill_later(self: &Arc<Self>, error: &str) {
        if let Some(pause) = crate::synapse_embed::LanePause::from_error(error)
            .filter(|pause| pause.cause == crate::synapse_embed::PauseCause::LanePaused)
        {
            let lane = pause.lane_id.clone();
            let first = {
                let mut pauses = fill_pauses().lock();
                let first = pauses.record(
                    pause,
                    crate::semantic_index::unix_millis_now(),
                    Instant::now(),
                );
                // Also keep a waiter when an already-expired pause was returned:
                // the lane's wakeup will start it immediately.
                let entry = pauses.0.get_mut(&lane).unwrap();
                crate::synapse_embed::share_lane_pause(self.checkout.root(), &entry.pause);
                entry
                    .waiters
                    .insert(self.checkout.root().to_path_buf(), Arc::downgrade(self));
                first
            };
            FILL_PAUSE_CHANGED.notify_all();
            if first {
                let _ = std::thread::Builder::new()
                    .name("aft-data-lane-resume".to_string())
                    .spawn(move || wake_paused_fills(lane));
            }
            return;
        }
        self.defer_fill_retry(Some(error));
    }

    fn defer_fill_retry(self: &Arc<Self>, error: Option<&str>) {
        let wait = {
            let mut retry = self
                .fill_retry
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if error.is_some() {
                retry.in_a_row += 1;
            }
            let wait = backoff(BUILD_RETRY, BUILD_RETRY_MAX, retry.in_a_row);
            retry.at = Some(Instant::now() + wait);
            retry.only_bound = error.is_none_or(crate::view_disk_full::is_message);
            retry.timer.take();
            wait
        };
        if let Some(off) = error.and_then(MeaningOff::from_text) {
            // Nothing is broken: this computer has no model or engine for it.
            // Every project keeps looking for one, so tell it once per process.
            static TOLD: [AtomicBool; MeaningOff::ALL.len()] =
                [const { AtomicBool::new(false) }; MeaningOff::ALL.len()];
            if !TOLD[off as usize].swap(true, Ordering::Relaxed) {
                tracing::info!(
                    cause = off.code(),
                    "search by meaning is off on this computer"
                );
            }
        } else if let Some(error) = error {
            crate::slog_warn!(
                "data layer meaning fill failed for {} (checking again in {} s): {error}",
                self.checkout.root().display(),
                wait.as_secs()
            );
        }
        self.arm_fill_retry();
    }

    fn arm_fill_retry(self: &Arc<Self>) {
        let mut retry = self
            .fill_retry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(at) = retry.at else { return };
        if retry.timer.is_some()
            || self.stopped.load(Ordering::Acquire)
            || (retry.only_bound && !self.maintains_folds())
        {
            return;
        }
        let weak = Arc::downgrade(self);
        retry.timer = crate::shared_timer::Timer::at(at, move || {
            if let Some(work) = weak.upgrade() {
                let mut retry = work
                    .fill_retry
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                retry.timer.take();
                if !retry.only_bound || work.maintains_folds() {
                    drop(retry);
                    work.start_fill();
                }
            }
            None
        })
        .ok();
    }

    fn park_for_lane_pause(self: &Arc<Self>) -> bool {
        self.meaning.synapse_lane().is_some_and(|lane| {
            fill_pauses().lock().park(
                &lane,
                self.checkout.root(),
                Arc::downgrade(self),
                Instant::now(),
            )
        })
    }

    fn rebuild_meaning_coverage(self: &Arc<Self>, plane: &Arc<VectorPlane>) {
        if self.stopped.load(Ordering::Acquire) {
            return;
        }
        let Some(rebuild) = plane.request_coverage_rebuild() else {
            return;
        };
        let work = Arc::clone(self);
        self.runner
            .run_deferred("data-layer-meaning-coverage", Pool::Fill, move || {
                #[cfg(test)]
                super::vectors::status_member_builds_for_test();
                if rebuild.run(|plane| {
                    work.stopped.load(Ordering::Acquire)
                        || crate::executor::current_job_cancelled()
                        || !work.meaning.is_current_plane(plane)
                }) {
                    work.signal_status_change();
                }
            });
    }

    /// Tells the status listener, if any, that the checkout's status may
    /// have changed.
    fn notify_status_change(&self) {
        // Build coverage on its producer, before announcing the new view. A
        // push only consumes a cache entry for the exact view/generation pair.
        #[cfg(any(test, feature = "test-support"))]
        let paused = self.status_summary_paused.lock().unwrap();
        #[cfg(any(test, feature = "test-support"))]
        let prepare = !*paused;
        #[cfg(not(any(test, feature = "test-support")))]
        let prepare = true;
        if prepare {
            self.meaning.state(self.checkout.view().as_ref());
        }
        #[cfg(any(test, feature = "test-support"))]
        drop(paused);
        self.signal_status_change();
    }

    fn signal_status_change(&self) {
        self.checkout.notify_readiness_change();
        let listener = self
            .status_listener
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(listener) = listener {
            listener();
        }
    }
}

/// One root's checkout in a running AFT.
/// Minimum time between complete checkout memory walks, even during edits.
/// Reused figures report their age and whether the checkout changed since.
const MEMORY_FIGURE_MAX_AGE: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, PartialEq, Eq)]
struct MemoryFigureVersion {
    checkout: u64,
    meaning: u64,
    /// Address of the call-graph snapshot counted by the root's inspect plane.
    /// `Seen` excludes it from checkout bytes, so its identity affects attribution.
    counted_elsewhere: Option<usize>,
}

struct CachedMemoryFigure {
    measured_at: Instant,
    attempted_at: Instant,
    version: MemoryFigureVersion,
    figure: super::surfaces::DataLayerMemory,
    incomplete_attempt: bool,
}

pub struct DataCheckout {
    work: Arc<Work>,
    quiet: Option<Arc<QuietTimer>>,
    /// Set once a bind has used the scan that opening the checkout made;
    /// every later bind compares the files again (see [`root_bound`]).
    bound_once: AtomicBool,
    /// Whether the last [`Self::take_todos_readable`] found the checkout's
    /// TODO markers readable.
    todos_readable: AtomicBool,
    /// The last memory figure the census walked for this checkout, and when
    /// (see [`Self::memory_figure`]).
    memory_figure: std::sync::Mutex<Option<CachedMemoryFigure>>,
    disk_measurement: Arc<super::surfaces::DiskMeasurement>,
    /// Kept so the edit-intent listener lives as long as the checkout.
    _listener: Option<Arc<dyn WriteIntentListener>>,
    /// Kept so that unread files are read again as long as the checkout lives.
    _unread: Option<aft_base::opened_floor::Listener>,
    owner: super::owner_memory::LiveOwner,
}

enum OpenMode {
    Normal {
        background_refresh: bool,
        quiet_period: Duration,
        settle_period: Duration,
    },
    SideCopy(FamilyId),
}

impl Drop for DataCheckout {
    // An evicted checkout must not dispatch delayed work even if an in-flight
    // pool job still holds Work alive.
    fn drop(&mut self) {
        self.work.stopped.store(true, Ordering::Release);
        self.work.forget_cookie();
        self.work.complete_stopped_gap();
        self.work.fold_retry.lock().timer.take();
        self.work.busy_retry.lock().clear();
        self.work.resolved_publication.lock().timer.take();
        self.work.own_turn.lock().take();
        if let Some(quiet) = &self.quiet {
            quiet.stop();
        }
        if let Some(settle) = &self.work.settle {
            settle.stop();
        }
        self.work
            .retry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .timer
            .take();
        self.work
            .fill_retry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .timer
            .take();
    }
}

impl DataCheckout {
    #[cfg(any(test, feature = "test-support"))]
    fn quiet_for_test(&self) -> &Arc<QuietTimer> {
        self.quiet.as_ref().expect("fixture has a quiet timer")
    }

    /// [`Self::open_planes`] with every plane.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn open(
        root: &Path,
        storage: &Path,
        executor: Option<RootMaintenanceExecutor>,
    ) -> Result<Arc<Self>, DataError> {
        Self::open_planes(root, storage, executor, Planes::ALL)
    }

    /// Binds the checkout at `root`, with its family store under
    /// `storage`, and builds or refreshes `planes` in the background as it
    /// needs. Under the daemon, `executor` is the root's: the background work
    /// runs as its maintenance. `None` runs it on threads, for a standalone
    /// AFT.
    ///
    /// # Errors
    ///
    /// When Git could not tell the repository's identity, or the family
    /// store cannot be opened.
    #[doc(hidden)]
    pub fn open_planes(
        root: &Path,
        storage: &Path,
        executor: Option<RootMaintenanceExecutor>,
        planes: Planes,
    ) -> Result<Arc<Self>, DataError> {
        Self::open_bound(root, storage, executor, planes, true)
    }

    /// [`Self::open_planes`] for a root whose routes are known:
    /// `background_refresh` as [`Self::set_background_refresh`] takes it. It
    /// decides whether opening the checkout refreshes its call graph, which
    /// setting it afterwards would come too late for.
    #[doc(hidden)]
    pub fn open_bound(
        root: &Path,
        storage: &Path,
        executor: Option<RootMaintenanceExecutor>,
        planes: Planes,
        background_refresh: bool,
    ) -> Result<Arc<Self>, DataError> {
        Self::open_on_layer(
            root,
            storage,
            executor,
            planes,
            OpenMode::Normal {
                background_refresh,
                quiet_period: quiet_period(),
                settle_period: settle_period(),
            },
            layer(),
        )
    }

    /// Only for call-graph side copies: bind under the family already verified
    /// by the caller, without a second Git probe or unasked indexing.
    #[doc(hidden)]
    pub fn open_callgraph_side_copy(
        storage: &Path,
        executor: Option<RootMaintenanceExecutor>,
        family: &SideCopyFamily,
    ) -> Result<Arc<Self>, DataError> {
        Self::open_on_layer(
            family.root(),
            storage,
            executor,
            Planes {
                text: true,
                callgraph: true,
            },
            OpenMode::SideCopy(family.id()),
            layer(),
        )
    }

    #[cfg(any(test, feature = "test-support"))]
    fn open_with_periods(
        root: &Path,
        storage: &Path,
        executor: Option<RootMaintenanceExecutor>,
        planes: Planes,
        quiet_period: Duration,
        settle_period: Duration,
    ) -> Result<Arc<Self>, DataError> {
        Self::open_on_layer(
            root,
            storage,
            executor,
            planes,
            OpenMode::Normal {
                background_refresh: true,
                quiet_period,
                settle_period,
            },
            layer(),
        )
    }

    fn open_on_layer(
        root: &Path,
        storage: &Path,
        executor: Option<RootMaintenanceExecutor>,
        planes: Planes,
        mode: OpenMode,
        shared: Arc<DataLayer>,
    ) -> Result<Arc<Self>, DataError> {
        {
            let failures = bind_failures()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(failure) = failures.get(root) {
                if Instant::now() < failure.retry_at {
                    return Err(failure.error.clone());
                }
            }
        }
        let (family, timers, background_refresh) = match mode {
            OpenMode::Normal {
                background_refresh,
                quiet_period,
                settle_period,
            } => (
                family_of(root),
                Some((quiet_period, settle_period)),
                background_refresh,
            ),
            OpenMode::SideCopy(family) => (Ok(family), None, false),
        };
        let only_workers = timers.is_some() && !background_refresh;
        let scanned = Instant::now();
        let bound = family.and_then(|family| {
            let family_dir = storage.join("data").join(family.digest().to_string());
            Checkout::bind_in_mode(shared, &family_dir, family, root, planes, only_workers)
                .map(|checkout| (checkout, family))
        });
        let (checkout, family) = match bound {
            Ok((checkout, family)) => {
                bind_failures()
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(root);
                (Arc::new(checkout), family)
            }
            Err(error) => {
                let mut failures = bind_failures()
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let in_a_row = failures.get(root).map_or(0, |failure| failure.in_a_row) + 1;
                failures.insert(
                    root.to_path_buf(),
                    BindFailure {
                        retry_at: Instant::now() + backoff(BIND_RETRY, BIND_RETRY_MAX, in_a_row),
                        in_a_row,
                        error: error.clone(),
                    },
                );
                drop(failures);
                super::bound_checkouts::note_bind_change();
                return Err(error);
            }
        };
        let work = Arc::new_cyclic(|weak: &Weak<Work>| Work {
            stopped: AtomicBool::new(false),
            background_refresh: AtomicBool::new(background_refresh),
            bind_left_out: AtomicBool::new(false),
            refresh_requested: AtomicBool::new(false),
            runner: Runner {
                root: checkout.root().to_path_buf(),
                waiters: Arc::clone(&checkout.resolver_waiters),
                executor: parking_lot::Mutex::new(executor),
            },
            checkout,
            documents: documents::Fill::default(),
            document_vectors: document_vectors::Fill::default(),
            building: Arc::new(AtomicBool::new(false)),
            build_requested: AtomicBool::new(false),
            #[cfg(any(test, feature = "test-support"))]
            build_tasks: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            folding: Arc::new(AtomicBool::new(false)),
            fold_retry: parking_lot::Mutex::new(FoldRetry::default()),
            refreshing: Arc::new(AtomicBool::new(false)),
            #[cfg(any(test, feature = "test-support"))]
            refreshes_started: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            fresh_view_checks: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(any(test, feature = "test-support"))]
            refresh_hold: Arc::new(AtomicBool::new(false)),
            publish_requested: parking_lot::Mutex::new(Publish::WhenMany),
            publish_waiting_for_space: AtomicBool::new(false),
            settle: timers.map(|(_, settle_period)| {
                Arc::new(QuietTimer::new(settle_period, {
                    let work = weak.clone();
                    move || {
                        if let Some(work) = work.upgrade() {
                            if work.maintains_folds() && work.publication_retry_ready() {
                                work.start_refresh(Publish::Settled, false);
                            }
                        }
                    }
                }))
            }),
            quiet_period: timers.map(|(quiet_period, _)| quiet_period),
            resolved_publication: parking_lot::Mutex::default(),
            own_turn: parking_lot::Mutex::default(),
            many_since: parking_lot::Mutex::new(None),
            #[cfg(test)]
            publication_delay: parking_lot::Mutex::new(Duration::ZERO),
            #[cfg(any(test, feature = "test-support"))]
            publications_started: std::sync::atomic::AtomicUsize::new(0),
            rescanning: AtomicBool::new(false),
            lost_changes: AtomicBool::new(false),
            retry: std::sync::Mutex::default(),
            busy_retry: parking_lot::Mutex::default(),
            gap_retry: parking_lot::Mutex::default(),
            rebind: parking_lot::Mutex::new(rebind::Rebind::scanned_at(scanned)),
            comparing_in_background: Arc::new(AtomicBool::new(false)),
            missing_sources: parking_lot::Mutex::default(),
            status_listener: std::sync::Mutex::new(None),
            #[cfg(any(test, feature = "test-support"))]
            status_summary_paused: std::sync::Mutex::new(false),
            meaning: Meaning::new(storage),
            filling: Arc::new(AtomicBool::new(false)),
            fill_requested: std::sync::atomic::AtomicU64::new(0),
            battery_fill: parking_lot::Mutex::default(),
            #[cfg(feature = "wasm-grammars")]
            grammar_driving: Arc::new(AtomicBool::new(false)),
            fill_retry: std::sync::Mutex::default(),
        });
        work.checkout.set_build_comparison(Arc::new({
            let work = Arc::downgrade(&work);
            move || {
                if let Some(work) = work.upgrade() {
                    work.start_rescan_after_loss();
                }
            }
        }));
        let quiet = timers.map(|(quiet_period, _)| {
            let work = Arc::downgrade(&work);
            let timer = QuietTimer::new(quiet_period, move || {
                if let Some(work) = work.upgrade() {
                    work.start_refresh(Publish::Always, false);
                    // Edited files wait for vectors of their new content.
                    work.start_fill();
                }
            });
            #[cfg(feature = "test-timing-hooks")]
            let timer = timer.with_test_gate();
            Arc::new(timer)
        });
        let listener = quiet
            .as_ref()
            .zip(work.settle.as_ref())
            .map(|(quiet, settle)| {
                let listener: Arc<dyn WriteIntentListener> = Arc::new(EditListener {
                    work: Arc::downgrade(&work),
                    root: std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf()),
                    quiet: Arc::clone(quiet),
                    settle: Arc::clone(settle),
                });
                crate::write_intent::register_listener(&listener);
                quiet.set_enabled(background_refresh);
                settle.set_enabled(background_refresh);
                // A bind may have recorded what changed while nothing watched.
                work.catch_up_after_bind();
                listener
            });
        let unread = timers.map(|_| work.read_again_when_answered());
        let checkout = Arc::new(Self {
            disk_measurement: super::surfaces::DiskMeasurement::for_family(
                work.checkout.family_dir(),
                family,
            ),
            work,
            quiet,
            bound_once: AtomicBool::new(false),
            todos_readable: AtomicBool::new(false),
            memory_figure: std::sync::Mutex::new(None),
            owner: super::owner_memory::CHECKOUTS.track(size_of::<Self>() as u64),
            _listener: listener,
            _unread: unread,
        });
        super::bound_checkouts::note_bound(&checkout);
        Ok(checkout)
    }

    #[must_use]
    #[doc(hidden)]
    pub fn root(&self) -> &Path {
        self.work.checkout.root()
    }

    #[must_use]
    #[doc(hidden)]
    pub fn view(&self) -> Option<CheckoutView> {
        self.work.checkout.view()
    }

    #[must_use]
    #[doc(hidden)]
    pub fn checkout(&self) -> &Checkout {
        &self.work.checkout
    }

    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn checkout_arc_for_test(&self) -> Arc<Checkout> {
        Arc::clone(&self.work.checkout)
    }

    #[cfg(all(
        any(test, feature = "test-support"),
        feature = "wasm-grammars",
        feature = "test-hooks",
        not(all(target_os = "windows", target_arch = "aarch64"))
    ))]
    #[doc(hidden)]
    pub fn grammar_driver_running_for_test(&self) -> bool {
        self.work.grammar_driving.load(Ordering::Acquire)
    }

    /// A checkout reusing another checkout's published call graph can serve a
    /// ready view before its background build ends.
    /// Profiles must wait before applying the edits that populate an engine.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn wait_for_memory_profile_idle_for_test(&self) {
        let deadline = Instant::now() + Duration::from_secs(300);
        // Read the task count first: observing its release publishes the flags
        // set by the build's follow-up work before `running` is checked.
        while self.work.build_tasks.load(Ordering::Acquire) != 0 || self.work.running() {
            assert!(
                Instant::now() < deadline,
                "background build/refresh did not finish"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Only a queued or running first text build warrants waiting. An old
    /// publication, a failure, or a checkout with no build scheduled does not.
    #[doc(hidden)]
    pub fn first_text_building(&self) -> bool {
        self.work.building.load(Ordering::Acquire)
            && self.work.checkout.planes().text
            && self.work.checkout.view().is_none()
            && self.work.checkout.last_failure().is_none()
    }

    /// A queued or running first build with a candidate sibling publication.
    #[doc(hidden)]
    pub fn may_publish_seeded_view(&self) -> bool {
        self.first_text_building() && self.work.checkout.has_sibling_seed_candidate()
    }

    /// Runs the checkout's background work on `executor` from now on: the
    /// root's executor installed after the checkout was bound.
    #[doc(hidden)]
    pub fn set_executor(&self, executor: RootMaintenanceExecutor) {
        *self.work.runner.executor.lock() = Some(executor);
    }

    /// Compares the checkout's files with its state and records what
    /// changed, for a watcher that lost events (see [`Work::start_rescan`]).
    /// Losses reported while a comparison runs share the one that follows.
    #[doc(hidden)]
    pub fn rescan(&self) {
        self.work.start_rescan(false);
    }

    /// [`Self::rescan`] after the watcher lost events. Until the comparison
    /// has recorded what it found, [`Self::may_lack_lost_changes`] says so.
    #[doc(hidden)]
    pub fn rescan_after_loss(&self) {
        self.work.start_rescan_after_loss();
    }

    /// Whether the watcher lost events whose changes no comparison has
    /// recorded yet.
    #[doc(hidden)]
    pub fn may_lack_lost_changes(&self) -> bool {
        self.work.lost_changes.load(Ordering::Acquire)
    }

    /// A new watcher is already live. Compare disk on the owning maintenance
    /// lane before telling its caller the unobserved interval is covered.
    #[doc(hidden)]
    pub fn rescan_watcher_gap(&self, done: impl FnOnce(bool) + Send + 'static) {
        self.work.request_gap_scan(Box::new(done));
    }

    /// Finds the changes made before the root's watcher began to report, at
    /// `watching`, that the checkout's last scan came too early for. Returns
    /// at once, and queries go on answering from the index as it is.
    #[doc(hidden)]
    pub fn compare_after_watcher_start(&self, watching: Instant) {
        self.work.compare_after_watcher_start(watching);
    }

    /// Updates automatic maintenance when bound routes change. A non-worker
    /// route starts a quiet window for edits left pending by worker-only routes.
    #[doc(hidden)]
    pub fn set_background_refresh(&self, allowed: bool) {
        let Some((quiet, settle)) = self.quiet.as_ref().zip(self.work.settle.as_ref()) else {
            return;
        };
        if self.work.background_refresh.swap(allowed, Ordering::SeqCst) == allowed {
            return;
        }
        self.checkout().set_only_workers(!allowed);
        quiet.set_enabled(allowed);
        settle.set_enabled(allowed);
        if !allowed {
            self.work.fold_retry.lock().timer.take();
            // The quiet window of the next non-worker route starts it again.
            self.work.busy_retry.lock().clear();
            self.work
                .retry
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .timer
                .take();
            let mut fill = self
                .work
                .fill_retry
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if fill.only_bound {
                fill.timer.take();
            }
        }
        if allowed {
            self.work.arm_build_retry();
            self.work.arm_fill_retry();
            if self.work.publish_waiting_for_space.load(Ordering::Acquire) {
                settle.arm();
            }
            self.work.arm_fold_retry();
            self.work.ensure_grammar_driver();
            if self.checkout().changed_paths() > 0 || pending(self.checkout()) {
                quiet.changed();
            }
            // The session that joins is served as its own bind would have.
            if self.work.bind_left_out.swap(false, Ordering::SeqCst) {
                self.work.catch_up(Publish::WhenMany, true);
            }
        }
    }

    /// Whether only workers' routes bind the root (see
    /// [`Self::set_background_refresh`]).
    pub(in crate::data_layer) fn only_workers(&self) -> bool {
        !self.work.background_refresh.load(Ordering::SeqCst)
    }

    /// Records the watcher's changed `paths` (absolute).
    #[doc(hidden)]
    pub fn note_paths(&self, paths: &[PathBuf]) {
        let root = std::fs::canonicalize(self.root()).unwrap_or_else(|_| self.root().to_path_buf());
        record(&self.work, &root, &resolve_paths(paths));
        self.work.resume_comparison();
        if let Some(settle) = &self.work.settle {
            settle.note_change();
        }
        if let Some(quiet) = &self.quiet {
            quiet.changed();
        }
    }

    pub(crate) fn missing_source_repair(&self) -> MissingSourceRepair {
        MissingSourceRepair(Arc::downgrade(&self.work))
    }

    /// Builds the checkout if it needs it, and otherwise makes sure a
    /// call-graph refresh runs if any change is pending, for a query about to
    /// wait for the call graph.
    #[doc(hidden)]
    pub fn request_refresh(&self) {
        self.work.catch_up(Publish::WhenMany, true);
        self.work.resume_refused_comparison();
    }

    /// Whether comparing the checkout with its files failed too often (see
    /// [`gap_retry`]), so its view may lack changes and must not answer.
    /// Asking has it tried once more when the last wait is over.
    #[doc(hidden)]
    pub fn comparison_failure(&self) -> Option<DataFailure> {
        let failure = self
            .work
            .checkout
            .last_failure()
            .filter(|failure| failure.stage == super::checkout::COMPARE_STAGE)?;
        self.work.resume_comparison();
        Some(failure)
    }

    /// The view for a direct call-graph query, with extra time for the first build.
    #[doc(hidden)]
    pub fn fresh_callgraph_view(&self) -> Fresh {
        self.fresh_view(self.callgraph_read_wait())
    }

    fn callgraph_read_wait(&self) -> Duration {
        #[cfg(any(test, feature = "test-support"))]
        if let Some(wait) = callgraph_waits_for_test()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(self.work.checkout.root())
        {
            return *wait;
        }
        if self
            .view()
            .is_some_and(|view| view.status().callgraph_published)
        {
            super::query::READ_WAIT
        } else {
            FIRST_CALLGRAPH_READ_WAIT
        }
    }

    /// A view whose call graph covers every recorded change, for a reader
    /// that needs exact answers: refreshes now and waits for it, up to
    /// `wait`. Reports a failure at once when the last build or refresh
    /// failed and nothing is running to replace it.
    #[doc(hidden)]
    pub fn fresh_view(&self, wait: Duration) -> Fresh {
        self.fresh_view_with(wait, Instant::now, |generation, wait| {
            self.work
                .checkout
                .wait_for_readiness_change(generation, wait);
        })
    }

    /// As [`Self::fresh_view`], for a scan that can come back later: the
    /// refresh keeps its place in the queue behind the checkouts that calls
    /// wait for, and resolves with a background refresh's threads.
    #[doc(hidden)]
    pub fn fresh_view_in_turn(&self, wait: Duration) -> Fresh {
        self.await_fresh_view(wait, Instant::now, |generation, wait| {
            self.work
                .checkout
                .wait_for_readiness_change(generation, wait);
        })
    }

    fn fresh_view_with(
        &self,
        wait: Duration,
        now: impl Fn() -> Instant,
        wait_for_change: impl FnMut(&mut u64, Duration),
    ) -> Fresh {
        // A bind can request the same work without waiting for it. Keep the
        // resolver demand tied to this read, including while work is queued.
        let _waiting = self.work.checkout.resolver_waiters.enter();
        self.await_fresh_view(wait, now, wait_for_change)
    }

    fn await_fresh_view(
        &self,
        wait: Duration,
        now: impl Fn() -> Instant,
        mut wait_for_change: impl FnMut(&mut u64, Duration),
    ) -> Fresh {
        self.work.checkout.note_graph_read();
        self.request_refresh();
        // Work already queued for the checkout moves up once a call waits.
        Pool::Refresh.start_ready();
        let deadline = now() + wait;
        let checkout = &self.work.checkout;
        loop {
            // Take the generation before checking, so a change between the
            // check and the wait below still ends the wait.
            let mut generation = checkout.readiness_generation();
            #[cfg(test)]
            self.work.fresh_view_checks.fetch_add(1, Ordering::Relaxed);
            if let Some(view) = checkout
                .view()
                .filter(|view| view.status().callgraph == super::checkout::PlaneStatus::Ready)
            {
                return Fresh::Ready(view);
            }
            if !self.work.running() {
                if let Some(failure) = checkout.last_failure() {
                    return Fresh::Failed(failure);
                }
                // A comparison that ended meanwhile may have found changes
                // that nothing was pending for when this read began. On a
                // root that only workers use, only a reader has them resolved.
                self.work.start_refresh(Publish::WhenMany, true);
            }
            let current = now();
            if current >= deadline {
                return Fresh::Building;
            }
            // Builds, refreshes, folds, rescans and failures each notify the
            // checkout's readiness when they end or change what it serves.
            // The bounded slice only limits what a missed notification
            // could cost.
            wait_for_change(
                &mut generation,
                (deadline - current).min(FRESH_VIEW_RECHECK),
            );
        }
    }
}

/// Calls `fire` once a checkout has gone `quiet` without a recorded change
/// (for the call graph, [`QUIET`], to refresh it). Pending checkouts share the
/// process timer; each change moves the deadline checked at its next wake.
struct QuietTimer {
    quiet: Duration,
    /// When the last change was recorded, in milliseconds since `epoch`.
    last_change_ms: AtomicU64,
    armed: AtomicBool,
    enabled: AtomicBool,
    epoch: Instant,
    fire: Box<dyn Fn() + Send + Sync>,
    /// Also fences dispatch against checkout shutdown.
    stopped: std::sync::Mutex<bool>,
    timer: std::sync::Mutex<Option<crate::shared_timer::Timer>>,
    #[cfg(any(test, feature = "test-support"))]
    manual_clock: parking_lot::Mutex<Option<ManualQuietClock>>,
    #[cfg(feature = "test-timing-hooks")]
    test_gate: bool,
}

#[cfg(any(test, feature = "test-support"))]
struct ManualQuietClock {
    now: Instant,
    pending: Option<ManualQuietDeadline>,
}

#[cfg(any(test, feature = "test-support"))]
struct ManualQuietDeadline {
    at: Instant,
    fire: Box<dyn FnMut() -> Option<Instant> + Send>,
}

impl QuietTimer {
    fn new(quiet: Duration, fire: impl Fn() + Send + Sync + 'static) -> Self {
        Self {
            quiet,
            last_change_ms: AtomicU64::new(0),
            armed: AtomicBool::new(false),
            enabled: AtomicBool::new(true),
            epoch: Instant::now(),
            fire: Box::new(fire),
            stopped: std::sync::Mutex::new(false),
            timer: std::sync::Mutex::new(None),
            #[cfg(any(test, feature = "test-support"))]
            manual_clock: parking_lot::Mutex::new(None),
            #[cfg(feature = "test-timing-hooks")]
            test_gate: false,
        }
    }

    /// Removes the pending callback without firing; later changes arm none.
    fn stop(&self) {
        *self
            .stopped
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
        self.timer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
    }

    /// Pause route-driven deadlines without permanently stopping the timer.
    fn set_enabled(&self, enabled: bool) {
        let _stopped = self
            .stopped
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.enabled.store(enabled, Ordering::Release);
        if !enabled {
            self.timer
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            self.armed.store(false, Ordering::Release);
        }
    }

    fn now(&self) -> Instant {
        #[cfg(any(test, feature = "test-support"))]
        if let Some(clock) = self.manual_clock.lock().as_ref() {
            return clock.now;
        }
        Instant::now()
    }

    fn now_ms(&self) -> u64 {
        u64::try_from(self.now().duration_since(self.epoch).as_millis()).unwrap_or(u64::MAX)
    }

    #[cfg(feature = "test-timing-hooks")]
    fn with_test_gate(mut self) -> Self {
        self.test_gate = true;
        self
    }

    /// Hold only the semantic quiet timer, not publication's settle timer.
    /// Changes continue moving its deadline while the integration test writes
    /// and removes a burst; the deadline is checked again after release.
    #[cfg(feature = "test-timing-hooks")]
    fn gate_for_test(&self) -> Option<PathBuf> {
        if !self.test_gate {
            return None;
        }
        let gate = PathBuf::from(std::env::var_os("AFT_TEST_DATA_QUIET_GATE")?);
        if !gate.exists() {
            return None;
        }
        std::fs::write(gate.with_extension("waiting"), b"waiting").expect("signal quiet gate");
        Some(gate)
    }

    /// Notes a recorded change, and arms a deadline unless one is pending.
    fn changed(self: &Arc<Self>) {
        self.note_change();
        self.arm();
    }

    /// Move an existing deadline without arming an idle timer. Publications
    /// only need a settle timer once enough unpublished work has accumulated.
    fn note_change(&self) {
        self.last_change_ms.store(self.now_ms(), Ordering::Release);
    }

    /// When the last change was recorded, or the timer was made.
    fn last_change(&self) -> Instant {
        self.epoch + Duration::from_millis(self.last_change_ms.load(Ordering::Acquire))
    }

    fn due(&self) -> bool {
        self.now_ms()
            .saturating_sub(self.last_change_ms.load(Ordering::Acquire))
            >= u64::try_from(self.quiet.as_millis()).unwrap_or(u64::MAX)
    }

    /// Wait from the last recorded change, not from the end of its refresh.
    fn arm(self: &Arc<Self>) {
        let stopped = self
            .stopped
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *stopped
            || !self.enabled.load(Ordering::Acquire)
            || self.armed.swap(true, Ordering::AcqRel)
        {
            return;
        }
        let timer = Arc::downgrade(self);
        let quiet_ms = u64::try_from(self.quiet.as_millis()).unwrap_or(u64::MAX);
        #[cfg(feature = "test-timing-hooks")]
        let mut gate = None;
        #[cfg(feature = "test-timing-hooks")]
        let mut gate_checked = false;
        let at = self.now();
        let fire = move || {
            let timer = timer.upgrade()?;
            let stopped = timer
                .stopped
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if *stopped || !timer.enabled.load(Ordering::Acquire) {
                return None;
            }
            #[cfg(feature = "test-timing-hooks")]
            {
                if !gate_checked {
                    gate = timer.gate_for_test();
                    gate_checked = true;
                }
                if gate
                    .as_ref()
                    .is_some_and(|gate| gate.exists() && !gate.with_extension("release").exists())
                {
                    return Some(timer.now() + Duration::from_millis(10));
                }
            }
            let due = timer
                .last_change_ms
                .load(Ordering::Acquire)
                .saturating_add(quiet_ms);
            let now = timer.now_ms();
            if now < due {
                return Some(timer.now() + Duration::from_millis(due - now));
            }
            timer.armed.store(false, Ordering::Release);
            // A change recorded between the deadline check and letting
            // go of the flag found the timer armed and started none; if
            // there was one, keep the deadline armed for it.
            if timer
                .last_change_ms
                .load(Ordering::Acquire)
                .saturating_add(quiet_ms)
                > timer.now_ms()
                && !timer.armed.swap(true, Ordering::AcqRel)
            {
                return Some(timer.now());
            }
            // The callback only admits/enqueues work; refreshes, builds and
            // fills still execute in their existing data pools.
            drop(stopped);
            (timer.fire)();
            #[cfg(feature = "test-timing-hooks")]
            if let Some(gate) = &gate {
                std::fs::write(gate.with_extension("settled"), b"settled")
                    .expect("signal quiet fire");
            }
            None
        };
        #[cfg(any(test, feature = "test-support"))]
        if let Some(clock) = self.manual_clock.lock().as_mut() {
            clock.pending = Some(ManualQuietDeadline {
                at,
                fire: Box::new(fire),
            });
            return;
        }
        let scheduled = crate::shared_timer::Timer::at(at, fire);
        if let Ok(timer) = scheduled {
            *self
                .timer
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(timer);
        } else {
            self.armed.store(false, Ordering::Release);
        }
    }
}

/// Whether recorded changes wait for a published call graph. Before one is
/// published there is nothing to refresh: the build that makes it covers
/// every change recorded before its scan.
fn pending(checkout: &Checkout) -> bool {
    // Pending changes, not the plane's word: a rescan in progress also
    // reports the call graph building, with nothing yet for a refresh.
    let status = checkout.status();
    status.callgraph_published && status.callgraph_pending > 0
}

/// Records changed `paths` with resolved parents under `root`. The checkout scans each
/// one again, a folder with everything under it, under the same rules as a
/// build, so this only turns the paths into checkout-relative form. Returns
/// how many paths lie under `root`.
/// When they can't be recorded, a comparison with the disk finds them.
fn record(work: &Arc<Work>, root: &Path, paths: &[PathBuf]) -> usize {
    let mut relative_paths = Vec::new();
    for path in paths {
        let Ok(relative) = path.strip_prefix(root) else {
            continue;
        };
        let Ok(relative) = aft_store::scan::path_bytes(relative) else {
            continue;
        };
        if relative.is_empty() {
            continue;
        }
        relative_paths.push(relative);
    }
    if relative_paths.is_empty() {
        return 0;
    }
    if work.meaning.enabled() {
        work.battery_fill.lock().note_paths(&relative_paths);
    }
    work.document_vectors.note_paths(&relative_paths);
    if let Err(error) = record_paths(&work.checkout, &relative_paths) {
        crate::slog_warn!(
            "data layer could not record changes under {}: {error}",
            work.checkout.root().display()
        );
        work.compare_after_failed_recording();
    } else {
        work.documents_changed();
    }
    relative_paths.len()
}

fn record_paths(checkout: &Checkout, paths: &[Vec<u8>]) -> Result<(), DataError> {
    #[cfg(test)]
    gap_retry::before_recording(checkout.root())?;
    checkout.record_paths(paths)
}

/// Indexed grep may discover a delete the watcher never reported. Only enqueue
/// candidates here; probing disk and changing the view belong to maintenance.
#[derive(Clone, Debug)]
pub(crate) struct MissingSourceRepair(Weak<Work>);

#[derive(Default)]
struct MissingSources {
    paths: BTreeSet<PathBuf>,
    running: bool,
}

impl MissingSourceRepair {
    pub(crate) fn enqueue(&self, paths: Vec<PathBuf>) {
        if paths.is_empty() {
            return;
        }
        let Some(work) = self.0.upgrade() else { return };
        {
            let mut queue = work.missing_sources.lock();
            queue.paths.extend(paths);
            if queue.running {
                return;
            }
            queue.running = true;
        }
        let job = MissingSourceJob {
            work: Arc::clone(&work),
            completed: false,
        };
        work.runner
            .run_deferred("data-missing-text-sources", Pool::Refresh, move || {
                job.run()
            });
    }
}

struct MissingSourceJob {
    work: Arc<Work>,
    completed: bool,
}

impl MissingSourceJob {
    fn run(mut self) {
        while !self.work.stopped.load(Ordering::Acquire)
            && !crate::executor::current_job_cancelled()
        {
            let paths = {
                let mut queue = self.work.missing_sources.lock();
                if queue.paths.is_empty() {
                    // Release the slot under the same lock as enqueue.
                    queue.running = false;
                    self.completed = true;
                    return;
                }
                std::mem::take(&mut queue.paths)
            };
            let checkout = &self.work.checkout;
            let missing = paths
                .into_iter()
                .filter_map(|path| {
                    let relative = path.strip_prefix(checkout.root()).ok()?;
                    // A delete and recreation can race the grep read. An error
                    // other than missing is not proof of a delete either.
                    crate::search_index::path_missing_on_disk(&path)
                        .then(|| aft_store::scan::path_bytes(relative).ok())
                        .flatten()
                })
                .collect::<Vec<_>>();
            if missing.is_empty() {
                continue;
            }
            if let Err(error) = record_paths(checkout, &missing) {
                crate::slog_warn!(
                    "could not reconcile missing text sources under {}: {error}",
                    checkout.root().display()
                );
                self.work.compare_after_failed_recording();
                continue;
            }
            if let Some(settle) = &self.work.settle {
                settle.note_change();
            }
            self.work.catch_up(Publish::WhenMany, false);
        }
    }
}

impl Drop for MissingSourceJob {
    fn drop(&mut self) {
        if !self.completed {
            // A refused or cancelled job must relinquish the slot too.
            *self.work.missing_sources.lock() = MissingSources::default();
        }
    }
}

/// Hears AFT's own edits.
struct EditListener {
    work: Weak<Work>,
    root: PathBuf,
    quiet: Arc<QuietTimer>,
    settle: Arc<QuietTimer>,
}

impl WriteIntentListener for EditListener {
    fn record_change(&self, change: &WriteNotification<'_>, phase: WritePhase) {
        // After the write, the bytes are final (formatting and rollback
        // included).
        if phase != WritePhase::After {
            return;
        }
        let Some(work) = self.work.upgrade() else {
            return;
        };
        // One scan covers every file and folder the mutation changed.
        let recorded = record(&work, &self.root, change.resolved_paths());
        // Every bound checkout hears every AFT edit. Only the checkout that
        // holds an edited path moves its deadlines; the others stay idle.
        if recorded == 0 {
            return;
        }
        self.settle.note_change();
        self.quiet.changed();
    }
}

/// The shared block cache's counters and its measured bytes in memory
/// (`None` while another thread holds its lock), or `None` while no checkout
/// of this process has bound (asking never creates the data layer).
#[must_use]
pub(crate) fn block_cache_memory() -> Option<(aft_store::cache::CacheStats, Option<usize>)> {
    LAYER
        .get()
        .map(|layer| (layer.cache_stats(), layer.cache_memory_bytes()))
}

/// Binds the checkout at `root`, with its family store under `storage`,
/// without the background builds, refreshes and edit listener a running AFT
/// adds: for a command-line build that publishes in the foreground and
/// exits.
///
/// # Errors
///
/// When Git could not tell the repository's identity, or the family store
/// cannot be opened.
#[doc(hidden)]
pub fn bind_foreground(root: &Path, storage: &Path, planes: Planes) -> Result<Checkout, DataError> {
    let family = family_of(root)?;
    let family_dir = storage.join("data").join(family.digest().to_string());
    Checkout::bind_planes(layer(), &family_dir, family, root, planes)
}

/// Whether `storage` already holds the family store (the data layer's store
/// shared by every checkout of one repository) of the repository at `root`:
/// binding a checkout of a repository with none would make one. `false` when
/// Git could not tell the repository's identity.
#[doc(hidden)]
pub fn has_family_store(root: &Path, storage: &Path) -> bool {
    family_of(root).is_ok_and(|family| {
        storage
            .join("data")
            .join(family.digest().to_string())
            .is_dir()
    })
}

/// The last failed build or call-graph refresh of a checkout.
pub(crate) type DataFailure = super::checkout::Failure;

impl DataCheckout {
    /// Last retained-byte estimate, without a new index walk or lock acquisition.
    pub fn cached_owner_bytes(&self) -> u64 {
        self.owner.bytes()
    }

    /// This checkout's last failed build or refresh, until one succeeds.
    #[must_use]
    #[doc(hidden)]
    pub fn last_failure(&self) -> Option<DataFailure> {
        self.work.checkout.last_failure()
    }

    /// Records an outcome as a build or refresh of this checkout would, for
    /// a test of what status reports for it.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn note_outcome_for_test<T>(&self, stage: &'static str, result: &Result<T, DataError>) {
        self.work.checkout.note_outcome(stage, result);
    }

    /// Calls `notify` when this checkout publishes work or updates its cached
    /// measurements, so status pushes follow the data layer.
    /// Replaces any earlier listener.
    #[doc(hidden)]
    pub fn on_status_change(&self, notify: StatusListener) {
        self.disk_measurement.on_change(&notify);
        *self
            .work
            .status_listener
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(notify);
    }

    #[doc(hidden)]
    pub fn disk_measurement(&self) -> &Arc<super::surfaces::DiskMeasurement> {
        &self.disk_measurement
    }

    /// Whether the checkout's TODO markers became readable since the last
    /// call: its content records are published now and no build or rescan is
    /// running, where at the last call that was not so. The status listener
    /// asks this on every status change, so a TODO count that came back
    /// pending while the store built is taken again once the store has
    /// published, and only once per such change.
    #[doc(hidden)]
    pub fn take_todos_readable(&self) -> bool {
        let readable = !self.work.checkout.status().building
            && self
                .view()
                .is_some_and(|view| view.status().records_published && !view.rescanning());
        let was_readable = self.todos_readable.swap(readable, Ordering::AcqRel);
        readable && !was_readable
    }
}

/// What to call when a checkout's status may have changed.
pub(crate) type StatusListener = Arc<dyn Fn() + Send + Sync>;

impl DataCheckout {
    /// Keeps the files under the paths `read_deny` gives out of the text a
    /// fill sends to be embedded. Set before the first fill can start.
    #[doc(hidden)]
    pub fn follow_read_deny(&self, read_deny: aft_base::read_deny::Source) {
        self.work.meaning.read_deny().follow(read_deny);
    }

    /// Applies a live meaning configuration and requests a fill if needed.
    #[doc(hidden)]
    pub fn configure_meaning(&self, config: Option<&crate::config::SemanticBackendConfig>) {
        self.work.meaning.configure(config);
        self.meaning_and_request_fill();
    }

    /// How meaning search stands for the current view. `config` works out
    /// the root's semantic configuration if none was given or admission changed.
    /// Starts a fill when files wait for vectors and none is running, or
    /// none has learned the model yet.
    pub(crate) fn meaning(
        &self,
        config: impl FnOnce() -> Option<crate::config::SemanticBackendConfig>,
    ) -> MeaningState {
        self.work.meaning.configure_for_root(false, config);
        self.meaning_and_request_fill()
    }

    fn meaning_and_request_fill(&self) -> MeaningState {
        self.work.meaning.refresh_read_only();
        let state = self.meaning_status();
        let wanted = match &state {
            MeaningState::Off | MeaningState::Unpublished => false,
            MeaningState::Starting | MeaningState::Blocked(_) => true,
            MeaningState::Serving { snapshot, .. } => {
                super::meaning::waiting(snapshot.coverage()) || self.work.meaning.model_probe_due()
            }
        };
        if wanted {
            self.work.start_fill();
        }
        state
    }

    /// How meaning search stands for the current view, for status reads:
    /// starts nothing.
    #[doc(hidden)]
    pub fn meaning_status(&self) -> MeaningState {
        self.work
            .meaning
            .state(self.view().as_ref())
            .with_disk_pause(self.work.checkout.disk_paused(WriteClass::Large))
    }

    pub(super) fn meaning_battery_pause_until_ms(&self) -> Option<u64> {
        self.work.battery_pause_until_ms()
    }

    /// Scheduling hint only. The handler samples readiness again when it runs.
    #[doc(hidden)]
    pub fn search_views_are_warm(&self, semantic_enabled: bool) -> bool {
        let (status, view, failure) = self.work.checkout.try_status_view();
        view.is_some_and(|view| {
            status.text == PlaneStatus::Ready
                && failure.is_none()
                && (!semantic_enabled
                    || (!self.work.checkout.disk_paused(WriteClass::Large)
                        && self.work.meaning.search_view_is_warm(&view)))
        })
    }

    pub(crate) fn cached_meaning_status(&self, view: Option<&CheckoutView>) -> MeaningState {
        self.work
            .meaning
            .cached_state(view, |plane| self.work.rebuild_meaning_coverage(plane))
            .with_disk_pause(self.work.checkout.disk_paused(WriteClass::Large))
    }

    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn meaning_plane_for_test(&self) -> Arc<VectorPlane> {
        self.work.meaning.plane_for_test()
    }

    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn refresh_meaning_for_test(&self) {
        self.work.meaning.refresh_for_test(self.view().as_ref());
    }

    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn pause_meaning_summary_for_test(&self) {
        *self.work.status_summary_paused.lock().unwrap() = true;
    }

    /// Makes this checkout's meaning search read only the vectors its
    /// repository's store already holds for `config`'s model (identified by
    /// `fingerprint`), and never fill: for a child repository of a parent
    /// folder's session. See [`super::meaning::Meaning::read_only`].
    ///
    /// # Errors
    ///
    /// When the plane cannot be made.
    #[doc(hidden)]
    pub fn read_meaning_only(
        &self,
        config: &crate::config::SemanticBackendConfig,
        fingerprint: &crate::semantic_index::SemanticIndexFingerprint,
    ) -> Result<(), String> {
        self.work
            .meaning
            .read_only(&self.work.checkout, config, fingerprint)?;
        self.meaning_status();
        Ok(())
    }

    /// Whether a fill round is queued or running.
    #[doc(hidden)]
    pub fn filling(&self) -> bool {
        self.work.filling.load(Ordering::Acquire)
    }

    /// Whether meaning search has finished a fill under its current
    /// configuration, so pending files are refreshes, not a first build.
    pub(crate) fn meaning_filled(&self) -> bool {
        self.work.meaning.filled()
    }

    pub(crate) fn builtin_code_model(&self) -> bool {
        self.work.meaning.builtin_code_model()
    }

    /// What the last fill round reported, if a fill ran.
    pub(crate) fn meaning_progress(&self) -> Option<super::vectors::FillProgress> {
        self.work.meaning.progress()
    }

    /// When meaning search's fill under way started and when a fill last
    /// stored what it filled.
    pub(crate) fn meaning_fill_times(&self) -> super::meaning::FillTimes {
        self.work.meaning.times()
    }

    /// Sets a test checkout's meaning configuration without starting a fill,
    /// so a test can read the meaning-search state before any model loads.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn configure_meaning_without_fill_for_test(
        &self,
        config: Option<&crate::config::SemanticBackendConfig>,
    ) {
        self.work.meaning.configure(config);
    }

    /// This checkout's memory as the census reports it. Reuse a complete walk
    /// indefinitely while its version is unchanged. After a change, walk at
    /// most once per [`MEMORY_FIGURE_MAX_AGE`]: scanning each engine's maps on
    /// every health tick is too expensive, even for idle bound checkouts.
    /// An older figure names its age; one invalidated by a change is partial.
    /// Contended walks do not replace a complete figure or prolong `busy`.
    pub(crate) fn memory_figure(
        &self,
        counted_elsewhere: Option<usize>,
        walk: impl FnOnce() -> super::surfaces::DataLayerMemory,
    ) -> super::surfaces::DataLayerMemory {
        self.memory_figure_with(counted_elsewhere, true, walk)
    }

    /// Explicit censuses refresh invalidated figures immediately. Only the
    /// background health rollup may defer a dirty walk or substitute an older
    /// figure when the current walk is incomplete.
    pub(crate) fn current_memory_figure(
        &self,
        counted_elsewhere: Option<usize>,
        walk: impl FnOnce() -> super::surfaces::DataLayerMemory,
    ) -> super::surfaces::DataLayerMemory {
        self.memory_figure_with(counted_elsewhere, false, walk)
    }

    fn memory_figure_with(
        &self,
        counted_elsewhere: Option<usize>,
        reuse_dirty: bool,
        walk: impl FnOnce() -> super::surfaces::DataLayerMemory,
    ) -> super::surfaces::DataLayerMemory {
        // Another thread walking it now holds the slot: report it busy
        // rather than wait.
        let Ok(mut slot) = self.memory_figure.try_lock() else {
            return super::surfaces::DataLayerMemory::busy_checkout();
        };
        // Read before the walk so a change during it is reported as stale too.
        let version = || MemoryFigureVersion {
            checkout: self.checkout().memory_epoch(),
            meaning: self.work.meaning.memory_epoch(),
            counted_elsewhere,
        };
        let epoch = version();
        #[cfg(not(any(test, feature = "test-support")))]
        let now = Instant::now();
        #[cfg(any(test, feature = "test-support"))]
        let now = aft_base::test_support::memory_walk::memory_walk_now_for_test();
        if let Some(previous) = slot.as_ref() {
            let age = now.saturating_duration_since(previous.measured_at);
            let complete =
                !previous.incomplete_attempt && previous.figure.shared.not_estimated.is_empty();
            let reuse = (previous.version == epoch && complete)
                || (reuse_dirty
                    && now.saturating_duration_since(previous.attempted_at)
                        < MEMORY_FIGURE_MAX_AGE);
            #[cfg(all(any(test, feature = "test-support"), target_os = "linux"))]
            let reuse = if reuse_dirty && MEMORY_FIGURE_BASELINE.with(std::cell::Cell::get) {
                previous.version == epoch && age < MEMORY_FIGURE_MAX_AGE
            } else {
                reuse
            };
            if reuse {
                return previous.figure.clone().with_measurement_age(
                    age,
                    previous.version != epoch || previous.incomplete_attempt,
                );
            }
        }
        #[cfg(any(test, feature = "test-support"))]
        MEMORY_FIGURE_WALKS.with(|walks| walks.set(walks.get() + 1));
        let figure = walk();
        if figure.shared.status != "busy" {
            self.owner
                .set_bytes((size_of::<Self>() as u64).saturating_add(figure.retained_bytes()));
        }
        if figure.shared.status == "busy" || !figure.shared.not_estimated.is_empty() {
            // Preserve the last good figure for health and rate-limit its next
            // attempt. An explicit census reports what this walk could read,
            // including current edits even if it could not measure the engine.
            if let Some(previous) = slot.as_mut() {
                previous.attempted_at = now;
                previous.incomplete_attempt = true;
                if reuse_dirty {
                    return previous.figure.clone().with_measurement_age(
                        now.saturating_duration_since(previous.measured_at),
                        true,
                    );
                }
                return figure.with_measurement_age(Duration::ZERO, version() != epoch);
            }
            if figure.shared.status == "busy" {
                return figure;
            }
        }
        *slot = Some(CachedMemoryFigure {
            measured_at: now,
            attempted_at: now,
            version: epoch,
            figure: figure.clone(),
            incomplete_attempt: false,
        });
        figure.with_measurement_age(Duration::ZERO, version() != epoch)
    }

    /// What meaning search holds in memory for this checkout; see
    /// [`super::meaning::Meaning::memory`].
    pub(crate) fn meaning_memory(&self, seen: &mut aft_store::heap::Seen) -> Option<usize> {
        self.work.meaning.memory(seen)
    }
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static MEMORY_FIGURE_WALKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    #[cfg(target_os = "linux")]
    static MEMORY_FIGURE_BASELINE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Compare the former epoch-or-age refresh policy on the same retained engines.
#[cfg(all(any(test, feature = "test-support"), target_os = "linux"))]
#[doc(hidden)]
pub fn with_memory_figure_baseline_for_test<T>(baseline: bool, measure: impl FnOnce() -> T) -> T {
    struct Reset(bool);
    impl Drop for Reset {
        fn drop(&mut self) {
            MEMORY_FIGURE_BASELINE.with(|flag| flag.set(self.0));
        }
    }
    let _reset = Reset(MEMORY_FIGURE_BASELINE.with(|flag| flag.replace(baseline)));
    measure()
}

#[cfg(all(any(test, feature = "test-support"), target_os = "linux"))]
#[doc(hidden)]
pub fn with_uncached_callgraph_heap_for_test<T>(measure: impl FnOnce() -> T) -> T {
    super::callgraph::with_uncached_owned_heap(measure)
}

#[cfg(all(any(test, feature = "test-support"), target_os = "linux"))]
#[doc(hidden)]
pub fn memory_profile_layer_for_test() -> Arc<DataLayer> {
    layer()
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn memory_figure_walks_for_test() -> usize {
    MEMORY_FIGURE_WALKS.with(std::cell::Cell::get)
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod publication_fixture;

mod battery_fill;
mod busy_retry;
#[path = "runtime/document_vectors.rs"]
mod document_vectors;
mod documents;
pub use document_vectors::{DocumentProgress, DocumentSearch};
mod gap_retry;
mod own_turn;
pub(in crate::data_layer) mod pool;
mod rebind;
mod resolved_publication;
mod side_copy;
pub(in crate::data_layer) use pool::{Pool, Turn};
pub use rebind::{rebind_configured, root_bound};
#[doc(hidden)]
pub use side_copy::SideCopyFamily;

#[cfg(test)]
mod idle_readers;
#[cfg(test)]
mod unused_graph_tests;

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod composed_checks;

#[cfg(test)]
pub(crate) mod tests {
    use super::super::callgraph::resolver_pool::Priority;
    use super::publication_fixture::{wait_until, PublicationFixture};
    use std::sync::atomic::AtomicUsize;

    use super::*;

    #[test]
    fn readme_only_checkouts_skip_automatic_meaning_fills_on_reopen() {
        let project = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(project.path()).unwrap();
        std::fs::write(root.join("README.md"), "# Canary\n").unwrap();
        let config = crate::config::SemanticBackendConfig::default();
        let fail_model = super::super::meaning::fail_model_loads_for_test(
            &root,
            "README-only checkout must not load a model",
        );
        let open = || {
            let checkout = DataCheckout::open(&root, storage.path(), None).unwrap();
            assert!(matches!(
                checkout.fresh_view(Duration::from_secs(60)),
                Fresh::Ready(_)
            ));
            wait_until(|| !checkout.work.running());
            checkout
        };

        // A build can request a fill directly before a status read checks membership.
        let checkout = open();
        checkout.configure_meaning_without_fill_for_test(Some(&config));
        checkout.work.start_fill();
        wait_until(|| !checkout.work.filling.load(Ordering::Acquire));
        assert_eq!(checkout.work.meaning.times().started_at_ms, None);
        drop(checkout);

        for _ in 0..3 {
            let checkout = open();
            checkout.configure_meaning(Some(&config));
            assert_eq!(checkout.work.fill_requested.load(Ordering::Acquire), 0);
            let MeaningState::Serving { snapshot, failure } = checkout.meaning_status() else {
                panic!("a README-only checkout must be ready without a model");
            };
            assert!(failure.is_none());
            assert_eq!(snapshot.coverage().files, 0);
            assert_eq!(snapshot.chunks(), 0);
            assert!(checkout.search_views_are_warm(true));
        }

        let checkout = open();
        checkout.configure_meaning(Some(&config));
        drop(fail_model);
        let _model = super::super::meaning::fill_with_constant_vectors_for_test(&root, 2);
        let source = root.join("canary.rs");
        std::fs::write(&source, "pub fn answer() -> u32 { 42 }\n").unwrap();
        checkout.note_paths(&[source]);
        checkout.meaning_and_request_fill();
        wait_until(|| {
            matches!(checkout.meaning_status(), MeaningState::Serving { snapshot, .. }
                if snapshot.coverage().files_embedded == 1 && snapshot.chunks() > 0)
        });
    }

    fn while_meaning_probe_is_blocked<T: Send>(
        checkout: &DataCheckout,
        concurrent: impl FnOnce() -> T + Send,
    ) -> (Result<T, std::sync::mpsc::RecvTimeoutError>, bool) {
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();

        std::thread::scope(move |scope| {
            let release = release_tx;
            let probe = scope.spawn(move || {
                checkout
                    .work
                    .meaning
                    .probe_plane_for_test(&checkout.work.checkout, || {
                        entered_tx.send(()).unwrap();
                        release_rx.recv().unwrap();
                    })
            });
            entered_rx.recv_timeout(Duration::from_secs(30)).unwrap();
            scope.spawn(move || done_tx.send(concurrent()).unwrap());
            let result = done_rx.recv_timeout(Duration::from_secs(30));
            release.send(()).unwrap();
            (result, probe.join().unwrap())
        })
    }

    #[test]
    fn grep_status_does_not_wait_for_a_meaning_fingerprint_probe() {
        let fixture = PublicationFixture::new(Duration::from_secs(60), Duration::from_secs(60));
        let checkout = &fixture.handle;
        let config = crate::config::SemanticBackendConfig::default();
        checkout.configure_meaning_without_fill_for_test(Some(&config));
        let (status, installed) = while_meaning_probe_is_blocked(checkout, || {
            checkout.configure_meaning_without_fill_for_test(Some(&config));
            // Grep reads the text field of the checkout status report.
            super::super::surfaces::report_of(checkout).text.status
        });
        assert_eq!(
            status.expect("grep status waited for the embedding probe"),
            super::super::surfaces::READY,
        );
        assert!(installed);
        assert!(checkout
            .work
            .meaning
            .probe_plane_for_test(&checkout.work.checkout, || {
                panic!("a plane with a known dimension must not probe again");
            }));
    }

    #[test]
    fn a_meaning_fingerprint_probe_cannot_install_after_reconfigure() {
        let fixture = PublicationFixture::new(Duration::from_secs(60), Duration::from_secs(60));
        let checkout = &fixture.handle;
        let config = crate::config::SemanticBackendConfig::default();
        checkout.configure_meaning_without_fill_for_test(Some(&config));
        let (changed, installed) = while_meaning_probe_is_blocked(checkout, || {
            // Restore the same config so comparing backend values alone cannot detect the change.
            checkout.configure_meaning_without_fill_for_test(None);
            checkout.configure_meaning_without_fill_for_test(Some(&config));
        });
        changed.expect("meaning configuration waited for the embedding probe");
        assert!(
            !installed,
            "the old probe installed a plane after reconfigure"
        );
        assert!(matches!(checkout.meaning_status(), MeaningState::Starting));
    }

    #[test]
    fn missing_source_repair_leaves_a_file_recreated_before_the_stat_alone() {
        let fixture = PublicationFixture::new(Duration::from_secs(60), Duration::from_secs(60));
        fixture.add("removed", 1);
        let checkout = &fixture.handle;
        checkout.set_background_refresh(false);
        let recreated = fixture.root().join("src/lib.rs");
        let removed = fixture.root().join("src/removed0.rs");
        let view = checkout.view().unwrap();
        let original = view.current_state().get(b"src/lib.rs").unwrap().content;
        assert!(view.current_state().get(b"src/removed0.rs").is_some());

        std::fs::remove_file(&recreated).unwrap();
        std::fs::remove_file(&removed).unwrap();
        {
            let mut queue = checkout.work.missing_sources.lock();
            queue.running = true;
            queue.paths.extend([recreated.clone(), removed]);
        }
        std::fs::write(&recreated, "fn replacement() {}\n").unwrap();
        MissingSourceJob {
            work: Arc::clone(&checkout.work),
            completed: false,
        }
        .run();

        let view = checkout.view().unwrap();
        assert!(view.current_state().get(b"src/removed0.rs").is_none());
        assert_eq!(
            view.current_state().get(b"src/lib.rs").unwrap().content,
            original
        );
        assert!(!checkout.work.missing_sources.lock().running);
    }

    #[test]
    fn disk_full_fold_backs_off_and_retries_only_with_a_bound_route() {
        let fixture = PublicationFixture::new(Duration::from_secs(60), Duration::from_secs(60));
        let work = &fixture.handle.work;
        let space = crate::disk_full::free_bytes_for_test(fixture.storage(), Some(100));
        let full = crate::disk_full::fail_write_for_test(fixture.storage(), "fold");
        work.start_fold();
        wait_until(|| {
            work.fold_retry.lock().timer.is_some() && !work.folding.load(Ordering::Acquire)
        });
        let deadline = work.fold_retry.lock().next.unwrap();
        assert!(deadline.saturating_duration_since(Instant::now()) > Duration::from_secs(110));
        {
            let mut retry = work.fold_retry.lock();
            assert_eq!(retry.job(), Some(false));
            // An own fold requested while an other-fold retry is pending
            // must be remembered as well, and take priority at dispatch.
            retry.own = false;
            retry.other = true;
        }
        assert!(
            !work.begin_fold(false, false),
            "another publication cannot bypass the backoff"
        );
        assert_eq!(work.fold_retry.lock().job(), Some(false));
        assert!(work.fold_retry.lock().other);
        assert!(work.checkout.last_failure().is_some());
        fixture.handle.set_background_refresh(false);
        assert!(work.fold_retry.lock().timer.is_none());
        assert!(work.fold_retry.lock().next.is_some());
        assert!(
            !work.begin_fold(false, false),
            "unbound routes do not schedule maintenance"
        );
        drop(full);
        assert!(
            !work.fold_started(false, true),
            "a dispatched job cannot consume its retry while unbound"
        );
        work.fold_retry.lock().next = Some(Instant::now());
        fixture.handle.set_background_refresh(true);
        wait_until(|| {
            work.fold_retry
                .lock()
                .next
                .is_some_and(|next| next > deadline)
        });
        assert!(
            work.checkout.last_failure().is_some(),
            "no fold at the same free space"
        );
        fixture.handle.set_background_refresh(false);
        space.set(Some(100 + (1 << 30)));
        work.fold_retry.lock().next = Some(Instant::now());
        fixture.handle.set_background_refresh(true);
        wait_until(|| work.checkout.last_failure().is_none());
        wait_until(|| work.fold_retry.lock().next.is_none());
    }

    #[test]
    fn disk_full_cold_refresh_arms_the_bound_build_retry() {
        for already_paused in [false, true] {
            let fixture = PublicationFixture::new(Duration::from_secs(60), Duration::from_secs(60));
            fixture.handle.quiet_for_test().use_manual_clock_for_test();
            fixture
                .handle
                .work
                .settle_for_test()
                .use_manual_clock_for_test();
            let work = &fixture.handle.work;
            let family = work.checkout.vector_parts().family;
            let before = family.newest_generation().unwrap();
            let space = crate::disk_full::free_bytes_for_test(fixture.storage(), Some(100));
            let full = crate::disk_full::fail_write_for_test(fixture.storage(), "scratch");
            if already_paused {
                assert!(matches!(work.checkout.build(), Err(DataError::DiskFull)));
            }
            // More paths than the refresh budget admits for this two-file checkout.
            fixture.add("cold", 1025);
            assert!(fixture.pending());
            work.start_refresh(Publish::Always, false);
            wait_until(|| work.retry.lock().unwrap().timer.is_some());
            assert_eq!(work.checkout.refresh_counts().precheck_fallbacks, 1);
            assert_eq!(
                work.retry.lock().unwrap().in_a_row,
                u32::from(!already_paused)
            );
            assert_eq!(family.newest_generation().unwrap(), before);
            assert!(!work.start_build(true), "a request cannot bypass the retry");

            drop(full);
            space.set(Some(100 + (1 << 30)));
            // No edit, explicit build, or fresh query is needed to recover.
            wait_until(|| !fixture.pending());
            assert!(family.newest_generation().unwrap() > before);
        }
    }

    #[test]
    fn disk_full_delta_timer_polls_without_writing_until_free_space_grows() {
        let settle = Duration::from_secs(3);
        let fixture = PublicationFixture::new(settle, Duration::from_secs(60));
        let work = &fixture.handle.work;
        work.settle_for_test().use_manual_clock_for_test();
        fixture.handle.quiet_for_test().use_manual_clock_for_test();
        fixture.add("delta", 1);
        fixture.refresh();
        let space = crate::disk_full::free_bytes_for_test(fixture.storage(), Some(100));
        let full = crate::disk_full::fail_write_for_test(fixture.storage(), "publish");
        assert!(!work.maybe_publish(Publish::Always, true));
        assert_eq!(fixture.publications(), 1);
        let failure = work.checkout.last_failure().unwrap();
        drop(full);
        for _ in 0..3 {
            work.settle_for_test().advance_for_test(settle);
            assert!(!work.refreshing.load(Ordering::Acquire));
            assert_eq!(fixture.publications(), 1);
            assert_eq!(work.checkout.last_failure().unwrap().at_ms, failure.at_ms);
        }
        space.set(Some(100 + (1 << 30)));
        assert!(
            !work.maybe_publish(Publish::Always, true),
            "growth cannot bypass the settle minimum"
        );
        work.settle_for_test().advance_for_test(settle);
        wait_until(|| work.checkout.changed_paths() == 0);
        assert_eq!(fixture.publications(), 2);
        assert!(!work.checkout.disk_paused(WriteClass::Small));
        assert!(work.checkout.disk_paused(WriteClass::Large));
    }

    #[test]
    fn disk_full_delta_retry_publishes_pending_edit_after_vector_generation() {
        use aft_store::family::{Publication, PublishSync};
        use aft_store::vector::{ModelIdentity, TextDigest, VectorSectionsBuilder};

        let settle = Duration::from_secs(3);
        let fixture = PublicationFixture::new(settle, Duration::from_secs(60));
        let work = &fixture.handle.work;
        work.settle_for_test().use_manual_clock_for_test();
        fixture.handle.quiet_for_test().use_manual_clock_for_test();
        fixture.add("pending", 1);
        fixture.refresh();
        let space = crate::disk_full::free_bytes_for_test(fixture.storage(), Some(100));
        let full = crate::disk_full::fail_write_for_test(fixture.storage(), "publish");
        assert!(!work.maybe_publish(Publish::Always, true));
        drop(full);
        assert!(work.checkout.disk_paused(WriteClass::Small));
        assert_eq!(work.checkout.changed_paths(), 1);

        // Publishing semantic vectors adds a segment without changing any checkout state.
        let family = work.checkout.vector_parts().family;
        let vector_generation = {
            let mut writer = family.try_write().unwrap().unwrap();
            let mut vectors = VectorSectionsBuilder::new(ModelIdentity {
                name: "retry-fixture".into(),
                revision: "1".into(),
                dimensions: 2,
                normalized: false,
                text_template: 1,
                chunk_template: 1,
            })
            .unwrap();
            vectors
                .add_vector(TextDigest::of(b"fixture"), &[1.0, 0.0])
                .unwrap();
            let mut pending = writer.create_segment().unwrap();
            vectors.write(pending.writer()).unwrap();
            let segment = writer.finish_segment(pending).unwrap();
            let outcome = writer
                .publish(&Publication {
                    add_segments: vec![segment],
                    ..Publication::default()
                })
                .unwrap();
            assert_eq!(outcome.sync, PublishSync::Synced);
            outcome.generation
        };

        space.set(Some(100 + (1 << 30)));
        work.settle_for_test().advance_for_test(settle);
        wait_until(|| work.checkout.changed_paths() == 0);
        assert_eq!(
            family.newest_generation().unwrap(),
            vector_generation.next()
        );
        let view = fixture.handle.view().unwrap();
        assert!(view.state().get(b"src/pending0.rs").is_some());
    }

    #[test]
    fn sibling_publications_release_idle_leases_but_keep_in_flight_views() {
        use super::super::checkout::Folded;
        use std::process::Command;

        let sandbox = tempfile::tempdir().unwrap();
        let busy = sandbox.path().join("busy");
        let idle = sandbox.path().join("idle");
        let storage = sandbox.path().join("store");
        std::fs::create_dir(&busy).unwrap();
        let git = |args: &[&str]| {
            let result = Command::new("git")
                .args(args)
                .current_dir(&busy)
                .output()
                .unwrap();
            assert!(result.status.success(), "{result:?}");
        };
        git(&["init"]);
        git(&[
            "-c",
            "user.name=AFT Test",
            "-c",
            "user.email=aft@example.test",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--allow-empty",
            "-m",
            "Initial commit",
        ]);
        git(&["worktree", "add", "--detach", idle.to_str().unwrap()]);

        let open = |root: &Path, content: &str| {
            let root = root.canonicalize().unwrap();
            std::fs::write(root.join("lib.rs"), content).unwrap();
            let handle = DataCheckout::open_with_periods(
                &root,
                &storage,
                None,
                Planes::ALL,
                Duration::from_secs(60),
                Duration::from_secs(60),
            )
            .unwrap();
            assert!(matches!(
                handle.fresh_view(Duration::from_secs(60)),
                Fresh::Ready(_)
            ));
            wait_until(|| !handle.work.running());
            handle.quiet_for_test().use_manual_clock_for_test();
            handle.work.settle_for_test().use_manual_clock_for_test();
            handle
        };
        let busy = open(&busy, "pub fn publisher() {}\n");
        let idle = open(&idle, "pub fn original() {}\n");
        assert_eq!(busy.checkout().family_dir(), idle.checkout().family_dir());

        std::fs::write(idle.root().join("overlay.rs"), "pub fn idle_edit() {}\n").unwrap();
        idle.checkout()
            .record_paths(&[b"overlay.rs".to_vec()])
            .unwrap();
        idle.checkout().refresh_callgraph().unwrap();
        let held = idle.view().unwrap();
        assert!(held.callgraph_has_file("overlay.rs"));

        for revision in 0..5 {
            std::fs::write(
                busy.root().join("lib.rs"),
                format!("pub fn publisher_{revision}() {{}}\n"),
            )
            .unwrap();
            busy.checkout().record_paths(&[b"lib.rs".to_vec()]).unwrap();
            busy.checkout().refresh_callgraph().unwrap();
            assert!(busy.checkout().publish_changes().unwrap().is_some());
            assert!(matches!(busy.checkout().fold().unwrap(), Folded::Done(_)));
        }

        let family = busy.checkout().vector_parts().family;
        let latest = family.snapshot().unwrap().manifest().segments().len();
        let count = || {
            std::fs::read_dir(family.dir().join("segments"))
                .unwrap()
                .count()
        };
        let reclaim = || family.try_write().unwrap().unwrap().reclaim().unwrap();
        reclaim();
        let with_view = count();
        assert!(
            with_view > latest,
            "the in-flight view still fences reclaim"
        );
        assert!(held.callgraph_has_file("lib.rs"));
        assert!(held.callgraph_has_file("overlay.rs"));
        drop(held);
        reclaim();
        let without_view = count();
        eprintln!("retained segments with in-flight view: {with_view}; after dropping it: {without_view}; latest manifest: {latest}");
        assert_eq!(
            without_view, latest,
            "the idle sibling must not pin old generations"
        );

        assert!(!pending(idle.checkout()));
        let new_view = idle.view().unwrap();
        assert!(new_view.callgraph_has_file("overlay.rs"));
        let query = aft_store::text::plan_pattern("idle_edit", false).unwrap();
        assert_eq!(
            new_view
                .text_candidates(&query, aft_store::text::Scope::All)
                .unwrap(),
            [b"overlay.rs".to_vec()]
        );
    }

    #[test]
    fn disk_full_delta_commit_reopens_sibling_writes_before_serving() {
        use super::super::checkout::publication_tests::{hold_delta_commit, watch_writer_wait};
        use std::{process::Command, sync::mpsc};

        let sandbox = tempfile::tempdir().unwrap();
        let root = sandbox.path().join("first");
        let sibling_root = sandbox.path().join("sibling");
        let direct_root = sandbox.path().join("direct");
        let storage = sandbox.path().join("store");
        std::fs::create_dir(&root).unwrap();
        let git = |args: &[&str]| {
            let result = Command::new("git")
                .args(args)
                .current_dir(&root)
                .output()
                .unwrap();
            assert!(result.status.success(), "{result:?}");
        };
        git(&["init"]);
        git(&[
            "-c",
            "user.name=AFT Test",
            "-c",
            "user.email=aft@example.test",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--allow-empty",
            "-m",
            "Initial commit",
        ]);
        for path in [&sibling_root, &direct_root] {
            git(&["worktree", "add", "--detach", path.to_str().unwrap()]);
        }

        let open = |path: &Path| {
            let path = std::fs::canonicalize(path).unwrap();
            std::fs::create_dir(path.join("src")).unwrap();
            std::fs::write(path.join("src/lib.rs"), "pub fn original() {}\n").unwrap();
            let handle = DataCheckout::open_with_periods(
                &path,
                &storage,
                None,
                Planes::ALL,
                Duration::from_secs(60),
                Duration::from_secs(3),
            )
            .unwrap();
            assert!(matches!(
                handle.fresh_view(Duration::from_secs(60)),
                Fresh::Ready(_)
            ));
            wait_until(|| !handle.work.running());
            handle
                .work
                .background_refresh
                .store(false, Ordering::Release);
            handle.quiet_for_test().use_manual_clock_for_test();
            handle.work.settle_for_test().use_manual_clock_for_test();
            handle
        };
        let first = open(&root);
        let sibling = open(&sibling_root);
        let direct_checkout = open(&direct_root);
        for peer in [&sibling, &direct_checkout] {
            assert_eq!(first.checkout().family_dir(), peer.checkout().family_dir());
        }
        let edit = |handle: &DataCheckout, name: &str| {
            let file = handle.root().join(format!("src/{name}.rs"));
            std::fs::write(&file, format!("pub fn {name}() {{}}\n")).unwrap();
            handle.note_paths(&[file]);
        };

        edit(&first, "first_edit");
        first.checkout().refresh_callgraph().unwrap();
        let space = crate::disk_full::free_bytes_for_test(&storage, Some(100));
        let full = crate::disk_full::fail_write_for_test(&storage, "publish");
        assert!(matches!(
            first.checkout().publish_changes(),
            Err(DataError::DiskFull)
        ));
        drop(full);
        assert!(sibling.checkout().disk_paused(WriteClass::Small));
        space.set(Some(100 + (1 << 30)));

        // The first checkout has committed but still holds the writer. Both
        // sibling paths must pass admission and wait for that writer.
        let (reached, committed) = mpsc::channel();
        let (resume, held) = mpsc::channel();
        let publisher = std::thread::spawn({
            let checkout = Arc::clone(&first.work.checkout);
            move || {
                hold_delta_commit(reached, held);
                checkout.publish_changes()
            }
        });
        committed.recv_timeout(Duration::from_secs(60)).unwrap();
        assert_eq!(first.checkout().changed_paths(), 1);

        edit(&sibling, "refreshed_edit");
        let refresh_wait = watch_writer_wait(sibling.root());
        sibling.work.start_refresh(Publish::Always, true);

        edit(&direct_checkout, "direct_edit");
        direct_checkout.checkout().refresh_callgraph().unwrap();
        let direct_wait = watch_writer_wait(direct_checkout.root());
        let direct = std::thread::spawn({
            let checkout = Arc::clone(&direct_checkout.work.checkout);
            move || checkout.publish_changes()
        });
        refresh_wait.wait();
        direct_wait.wait();
        assert_eq!(first.checkout().changed_paths(), 1);
        assert!(sibling.checkout().disk_paused(WriteClass::Large));
        resume.send(()).unwrap();
        assert!(publisher.join().unwrap().unwrap().is_some());
        assert!(direct.join().unwrap().unwrap().is_some());
        wait_until(|| !sibling.work.refreshing.load(Ordering::Acquire));
        assert_eq!(sibling.checkout().changed_paths(), 0);
    }

    /// A pool job that panics gives its place back. Before, the worker thread
    /// unwound past the place's release, so as many panics as the pool has
    /// places stopped every later job of that kind for the life of the
    /// process.
    #[test]
    fn a_panicking_pool_job_frees_its_place_for_the_next_job() {
        for _ in 0..Pool::Fill.cap() {
            Pool::Fill.submit(
                Turn::InOrder,
                Box::new(|| panic!("pool job panics on purpose")),
            );
        }
        let (ran_tx, ran_rx) = std::sync::mpsc::channel();
        Pool::Fill.submit(Turn::InOrder, Box::new(move || ran_tx.send(()).unwrap()));
        ran_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("a job queued behind panicking jobs never ran");
    }

    fn planned_pause(until: u64) -> crate::synapse_embed::LanePause {
        crate::synapse_embed::LanePause {
            lane_id: "scheduled-embedding-lane".into(),
            fingerprint: None,
            retry_after_ms: Some(1_399_000),
            paused_until_ms: until,
            reason: "Neural Engine maintenance".into(),
            cause: crate::synapse_embed::PauseCause::LanePaused,
            safe_to_retry_same_request: true,
            record_id: 0,
        }
    }

    #[test]
    fn planned_pause_deadline_and_log_are_shared_across_fill_roots() {
        let mut pauses = FillPauses::default();
        let now = Instant::now();
        let now_ms = crate::semantic_index::unix_millis_now();
        let pause = planned_pause(now_ms + 1_399_000);
        let lane = pause.lane_id.clone();
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let (_, lines) = crate::logging::capture_log_lines(|| {
            assert!(pauses.record(pause.clone(), now_ms, now));
            assert!(pauses.park(&lane, first.path(), Weak::new(), now));
            let mut duplicate = pause.clone();
            duplicate.record_id = 17;
            duplicate.retry_after_ms = Some(1_390_000);
            assert!(!pauses.record(duplicate, now_ms + 9_000, now + Duration::from_secs(9)));
            assert!(pauses.park(&lane, second.path(), Weak::new(), now));
        });
        assert_eq!(pauses.0.len(), 1, "one lane timer, not one per root");
        let entry = &pauses.0[&lane];
        assert_eq!(entry.at, now + Duration::from_millis(1_399_000));
        assert_eq!(entry.waiters.len(), 2);
        assert!(pauses.park(
            &lane,
            first.path(),
            Weak::new(),
            now + Duration::from_millis(1_398_999)
        ));
        assert!(!pauses.park(
            &lane,
            first.path(),
            Weak::new(),
            now + Duration::from_millis(1_399_000)
        ));
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].starts_with("INFO "), "{lines:?}");
        for value in [&lane, &pause.paused_until_ms.to_string(), &pause.reason] {
            assert!(lines[0].contains(value), "{lines:?}");
        }
        for root in [first.path(), second.path()] {
            assert_eq!(
                crate::synapse_embed::lane_pause_for_root(root),
                Some(pause.clone())
            );
        }
        let (_, lines) = crate::logging::capture_log_lines(|| {
            assert!(!pauses.record(planned_pause(now_ms + 2_000_000), now_ms, now));
        });
        assert_eq!(lines.len(), 1, "a changed pause is reported once");
        assert_eq!(pauses.0[&lane].at, now + Duration::from_millis(2_000_000));
    }

    #[test]
    fn planned_pause_without_absolute_end_uses_retry_hint() {
        let mut pauses = FillPauses::default();
        let now = Instant::now();
        assert!(pauses.record(planned_pause(0), 1_000, now));
        let entry = &pauses.0["scheduled-embedding-lane"];
        assert_eq!(entry.pause.paused_until_ms, 1_400_000);
        assert_eq!(entry.at, now + Duration::from_millis(1_399_000));
        assert!(!pauses.record(planned_pause(0), 10_000, now + Duration::from_secs(9)));
        assert_eq!(
            pauses.0["scheduled-embedding-lane"].at,
            now + Duration::from_millis(1_399_000)
        );
    }

    #[test]
    fn planned_pause_fill_errors_bypass_per_root_failure_backoff() {
        let first = PublicationFixture::new(Duration::from_secs(60), QUIET);
        let second = PublicationFixture::new(Duration::from_secs(60), QUIET);
        let mut pause = planned_pause(crate::semantic_index::unix_millis_now() + 1_399_000);
        pause.lane_id = format!("fill-error-{}", first.handle.root().display());
        let error = format!("[lane_paused] {}", serde_json::to_string(&pause).unwrap());
        let (_, lines) = crate::logging::capture_log_lines(|| {
            first.handle.work.retry_fill_later(&error);
            second.handle.work.retry_fill_later(&error);
        });
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].starts_with("INFO "), "{lines:?}");
        for fixture in [&first, &second] {
            let retry = fixture.handle.work.fill_retry.lock().unwrap();
            assert_eq!(retry.in_a_row, 0);
            assert!(retry.at.is_none());
            assert_eq!(
                crate::synapse_embed::lane_pause_for_root(fixture.handle.root()),
                Some(pause.clone())
            );
        }
        let pauses = fill_pauses().lock();
        assert_eq!(pauses.0[&pause.lane_id].waiters.len(), 2);
        assert!(
            pauses.0[&pause.lane_id].at.duration_since(Instant::now()) > Duration::from_secs(1_390)
        );
    }

    impl QuietTimer {}

    #[test]
    fn the_next_edit_gets_a_fresh_view_before_a_slow_publication() {
        let fixture = PublicationFixture::new(Duration::from_secs(60), QUIET);
        // The publication takes 10 s and the fresh view gets 5 s: a view that
        // waited behind the publication can't arrive in time, while the
        // deferred path answers well inside the budget even on a slow runner.
        *fixture.handle.work.publication_delay.lock() = Duration::from_secs(10);
        fixture.add("threshold", PUBLISH_AT);
        fixture.handle.request_refresh();
        // On the old inline path the publication starts and keeps the flag;
        // the deferred path lets go of it without starting a publication.
        wait_until(|| {
            fixture.publications() > 0 || !fixture.handle.work.refreshing.load(Ordering::Acquire)
        });
        fixture.add("next_edit", 1);
        assert!(
            matches!(
                fixture.handle.fresh_view(Duration::from_secs(5)),
                Fresh::Ready(_)
            ),
            "the next edit waited behind the previous edit's publication"
        );
        fixture.refresh();
        assert_eq!(fixture.publications(), 0);
        assert_eq!(fixture.handle.checkout().changed_paths(), PUBLISH_AT + 1);
    }

    #[test]
    fn a_threshold_publication_waits_for_the_last_change_to_settle() {
        let settle = Duration::from_millis(400);
        let fixture = PublicationFixture::new(settle, QUIET);
        let work = &fixture.handle.work;
        work.settle_for_test().use_manual_clock_for_test();
        // Only the settle timer should publish in this test, not the quiet timer.
        fixture.handle.quiet_for_test().use_manual_clock_for_test();
        fixture.add("threshold", PUBLISH_AT);
        fixture.refresh();
        assert_eq!(fixture.publications(), 0);
        // Keep moving the deadline past its original due time, without
        // asking for another refresh. The timer must refresh this edit too.
        for i in 0..3 {
            work.settle_for_test()
                .advance_for_test(Duration::from_millis(150));
            wait_until(|| !work.running());
            fixture.add(&format!("later{i}"), 1);
            assert_eq!(fixture.publications(), 0);
        }
        let tick = Duration::from_millis(1);
        work.settle_for_test().advance_for_test(settle - tick);
        wait_until(|| !work.running());
        assert_eq!(
            fixture.publications(),
            0,
            "published before the last change settled"
        );
        work.settle_for_test().advance_for_test(tick);
        wait_until(|| fixture.handle.checkout().changed_paths() == 0);
        assert_eq!(fixture.publications(), 1);
        assert!(!pending(fixture.handle.checkout()));
        let view = fixture.handle.view().unwrap();
        assert_eq!(
            view.probe_query("callers", "src/later20.rs", "later20"),
            Ok(0)
        );
    }

    #[test]
    fn continuous_edits_publish_at_the_time_cap() {
        let fixture = PublicationFixture::new(Duration::from_secs(60), QUIET);
        fixture.add("threshold", PUBLISH_AT);
        fixture.refresh();
        let since = fixture.handle.work.many_since.lock().unwrap();
        for i in 0..3 {
            fixture.add(&format!("continued{i}"), 1);
            fixture.refresh();
            assert_eq!(*fixture.handle.work.many_since.lock(), Some(since));
            assert_eq!(fixture.publications(), 0);
        }
        // Advance only the accumulated-memory age, not the settle deadline.
        *fixture.handle.work.many_since.lock() = Some(Instant::now() - PUBLISH_MAX_WAIT);
        fixture.add("after_cap", 1);
        fixture.refresh();
        assert_eq!(fixture.publications(), 1);
        assert_eq!(fixture.handle.checkout().changed_paths(), 0);
        assert!(fixture.handle.work.many_since.lock().is_none());
    }

    #[test]
    fn resolution_memory_publishes_at_the_file_cap() {
        let fixture = PublicationFixture::new(Duration::from_secs(60), QUIET);
        fixture.add("resolved", PUBLISH_MAX_REFRESHED);
        fixture.refresh();
        assert_eq!(fixture.publications(), 1);
        assert_eq!(fixture.handle.checkout().changed_paths(), 0);
        assert_eq!(fixture.handle.checkout().refreshed_files(), 0);
    }

    #[test]
    fn quiet_changes_still_refresh_and_publish_below_the_threshold() {
        let quiet = Duration::from_millis(200);
        let fixture = PublicationFixture::new(Duration::from_secs(60), quiet);
        fixture.handle.quiet_for_test().use_manual_clock_for_test();
        fixture.add("quiet_edit", 1);
        assert_eq!(fixture.publications(), 0);
        fixture.handle.quiet_for_test().advance_for_test(quiet);
        wait_until(|| fixture.handle.checkout().changed_paths() == 0);
        assert_eq!(fixture.publications(), 1);
        assert!(matches!(
            fixture.handle.fresh_view(Duration::ZERO),
            Fresh::Ready(_)
        ));
    }

    #[test]
    fn glob_listing_observes_ignore_edits_before_the_quiet_publication() {
        use crate::data_layer::text_scope::ViewScope;
        use crate::pattern_compile::{compile, CompileOpts, CompileResult};

        let fixture = PublicationFixture::new(QUIET, QUIET);
        let root = fixture.handle.root();
        let ignore = root.join(".aftignore");
        let keep = root.join("keep/a.txt");
        let denied = root.join("denied/b.txt");
        for path in [&keep, &denied] {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "zzneedle\n").unwrap();
        }
        std::fs::write(&ignore, "keep/\n").unwrap();
        fixture.handle.checkout().build().unwrap();
        fixture.handle.quiet_for_test().use_manual_clock_for_test();
        let CompileResult::Ok(pattern) = compile("zzneedle", CompileOpts::default()) else {
            panic!("needle did not compile");
        };
        let assert_listing = |view, expected: &Path| {
            let scope = ViewScope::of(view, root).unwrap();
            let (files, _, _) = scope
                .candidates(&pattern)
                .unwrap()
                .glob_profiled("**/*.txt", root, None, false);
            assert_eq!(files, [expected], "grep candidates");
            let rows: Vec<_> = scope
                .listing_rows()
                .map(|(path, _)| path)
                .filter(|path| path.extension().is_some_and(|ext| ext == "txt"))
                .collect();
            assert_eq!(rows, [expected], "bounded glob input");
            let (files, _, _) = scope.listing().glob_profiled("**/*.txt", root, None, false);
            assert_eq!(files, [expected], "unbounded glob listing");
        };
        assert_listing(fixture.handle.view().unwrap(), &denied);

        std::fs::write(&ignore, "denied/\n").unwrap();
        fixture.note_paths(&[ignore]);
        fixture
            .handle
            .quiet_for_test()
            .advance_for_test(QUIET - Duration::from_secs(1));
        assert_eq!(fixture.publications(), 0);
        let view = fixture.handle.view().unwrap();
        assert!(view.state().get(b"denied/b.txt").is_some());
        assert!(view.state().get(b"keep/a.txt").is_none());
        assert_listing(view, &keep);
    }

    /// Every bound checkout hears every AFT edit. An edit outside a checkout's
    /// root must leave its quiet and settle deadlines alone.
    #[test]
    fn an_edit_in_another_root_leaves_this_checkouts_timers_idle() {
        let quiet = Duration::from_secs(120);
        let fixture = PublicationFixture::new(quiet, quiet);
        let elsewhere = tempfile::tempdir().unwrap();
        let outside = std::fs::canonicalize(elsewhere.path())
            .unwrap()
            .join("edited.rs");
        std::fs::write(&outside, "pub fn elsewhere() {}\n").unwrap();
        assert!(!fixture
            .handle
            .quiet_for_test()
            .armed
            .load(Ordering::Acquire));
        // A sentinel no clock reading produces.
        let sentinel = u64::MAX;
        fixture
            .handle
            .work
            .settle_for_test()
            .last_change_ms
            .store(sentinel, Ordering::Release);

        fixture.record_change(&WriteIntent::Paths(vec![outside]), WritePhase::After);
        assert!(!fixture
            .handle
            .quiet_for_test()
            .armed
            .load(Ordering::Acquire));
        assert_eq!(
            fixture
                .handle
                .work
                .settle_for_test()
                .last_change_ms
                .load(Ordering::Acquire),
            sentinel
        );

        // The same listener still arms both for an edit under its own root.
        let inside = fixture.handle.root().join("src/lib.rs");
        std::fs::write(&inside, "pub fn edited() {}\n").unwrap();
        fixture.record_change(&WriteIntent::Paths(vec![inside]), WritePhase::After);
        assert!(fixture
            .handle
            .quiet_for_test()
            .armed
            .load(Ordering::Acquire));
        assert_ne!(
            fixture
                .handle
                .work
                .settle_for_test()
                .last_change_ms
                .load(Ordering::Acquire),
            sentinel
        );
    }

    #[cfg(unix)]
    #[test]
    fn edit_listener_follows_symlinked_parents_for_root_membership() {
        use std::os::unix::fs::symlink;

        let quiet = Duration::from_secs(120);
        let fixture = PublicationFixture::new(quiet, quiet);
        let elsewhere = tempfile::tempdir().unwrap();
        let escape = fixture.root().join("escape");
        symlink(elsewhere.path(), &escape).unwrap();
        let outside = escape.join("outside.rs");
        let guard = crate::write_intent::record_paths([outside.as_path()]);
        std::fs::write(&outside, "pub fn outside() {}\n").unwrap();
        drop(guard);
        assert!(!fixture.quiet_armed());

        let alias = elsewhere.path().join("alias");
        symlink(fixture.root().join("src"), &alias).unwrap();
        let inside = alias.join("lib.rs");
        let guard = crate::write_intent::record_paths([inside.as_path()]);
        std::fs::write(&inside, "pub fn through_alias() {}\n").unwrap();
        drop(guard);
        assert!(fixture.quiet_armed());
        assert!(fixture.pending());
    }

    fn held_cold_checkout() -> (
        tempfile::TempDir,
        tempfile::TempDir,
        Arc<DataCheckout>,
        BuildHold,
    ) {
        let project = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(project.path()).unwrap();
        std::fs::create_dir(root.join("src")).unwrap();
        std::fs::write(root.join("Cargo.toml"), "[package]\nname = 'fixture'\n").unwrap();
        std::fs::write(root.join("src/lib.rs"), "pub fn original() {}\n").unwrap();
        let hold = hold_builds_for_test(&root);
        let checkout = DataCheckout::open(&root, storage.path(), None).unwrap();
        (project, storage, checkout, hold)
    }

    /// A checkout that only builds when it's asked, with a build still queued from
    /// when it built by itself, for example after its watcher started.
    fn held_build_that_nobody_asked_for() -> (
        tempfile::TempDir,
        tempfile::TempDir,
        Arc<DataCheckout>,
        BuildHold,
    ) {
        let held = held_cold_checkout();
        let work = &held.2.work;
        assert!(held.2.first_text_building());
        // The bind asked for the held build. Nobody did, from here on.
        work.build_requested.store(false, Ordering::Release);
        work.background_refresh.store(false, Ordering::Release);
        held
    }

    #[test]
    fn a_request_is_not_lost_behind_a_queued_build_that_nobody_wants_any_more() {
        let (_project, _storage, checkout, hold) = held_build_that_nobody_asked_for();
        checkout.request_refresh();
        drop(hold);
        wait_until(|| checkout.view().is_some());
    }

    #[test]
    fn a_queued_build_that_nobody_wants_any_more_does_not_run() {
        let (_project, _storage, checkout, hold) = held_build_that_nobody_asked_for();
        drop(hold);
        wait_until(|| !checkout.first_text_building());
        assert!(checkout.view().is_none());
    }

    #[test]
    fn background_cold_build_uses_background_resolver_pool() {
        let (_project, _storage, checkout, hold) = held_cold_checkout();
        assert!(
            checkout
                .work
                .checkout
                .resolver_waiters
                .take_pool_priorities()
                .is_empty(),
            "the build passed its hold before the test released it"
        );
        drop(hold);
        wait_until(|| {
            checkout.view().is_some_and(|view| {
                view.status().callgraph == super::super::checkout::PlaneStatus::Ready
            })
        });
        assert_eq!(
            checkout
                .work
                .checkout
                .resolver_waiters
                .take_pool_priorities(),
            [Priority::Background]
        );
    }

    #[test]
    fn fresh_view_cold_build_uses_awaited_resolver_pool() {
        let (_project, _storage, checkout, hold) = held_cold_checkout();
        let mut hold = Some(hold);
        let result =
            checkout.fresh_view_with(Duration::from_secs(60), Instant::now, |generation, wait| {
                // The first wait proves fresh_view_with has registered its demand.
                // Only then may the held build choose its resolver pool.
                drop(hold.take());
                checkout
                    .work
                    .checkout
                    .wait_for_readiness_change(generation, wait);
            });
        assert!(matches!(result, Fresh::Ready(_)));
        assert_eq!(
            checkout
                .work
                .checkout
                .resolver_waiters
                .take_pool_priorities(),
            [Priority::Awaited]
        );
    }

    /// A reader waiting for a fresh view sleeps on the checkout's readiness
    /// rather than checking the view every 20 ms, and the refresh it waits
    /// for still wakes it when it ends.
    #[test]
    fn fresh_view_waits_on_readiness_instead_of_polling() {
        let fixture = PublicationFixture::new(QUIET, QUIET);
        let work = &fixture.handle.work;
        work.refresh_hold.store(true, Ordering::Release);
        let release = ClearOnDrop(Arc::clone(&work.refresh_hold));
        let before = fixture.refreshes();
        fixture.add("held_edit", 1);
        fixture.handle.request_refresh();
        wait_until(|| fixture.refreshes() > before);

        work.fresh_view_checks.store(0, Ordering::Relaxed);
        assert!(matches!(
            fixture.handle.fresh_view(Duration::from_secs(2)),
            Fresh::Building
        ));
        let checks = work.fresh_view_checks.load(Ordering::Relaxed);
        assert!(
            checks <= 6,
            "a 2 s wait on a held refresh checked the view {checks} times"
        );

        std::thread::scope(|scope| {
            let reader = scope.spawn(|| fixture.handle.fresh_view(Duration::from_secs(60)));
            drop(release);
            assert!(matches!(reader.join().unwrap(), Fresh::Ready(_)));
        });
    }

    /// A call's folder leaves the queue at once, though its refresh was
    /// queued before anybody waited; a dead-code scan of it does not.
    #[test]
    fn a_waiting_call_moves_its_queued_refresh_to_the_front() {
        let fixture = PublicationFixture::new(QUIET, QUIET);
        let held = Pool::hold_unasked_refreshes_for_test();
        fixture.add("queued", 1);
        fixture.handle.request_refresh();
        assert!(Pool::refresh_queued_for_test(
            &fixture.handle.work.checkout.resolver_waiters
        ));
        assert!(matches!(
            fixture
                .handle
                .fresh_view_in_turn(Duration::from_millis(300)),
            Fresh::Building
        ));
        assert!(matches!(
            fixture.handle.fresh_view(Duration::from_secs(60)),
            Fresh::Ready(_)
        ));
        drop(held);
    }

    fn callgraph_read_on_paused_clock(
        checkout: &DataCheckout,
        mut on_wait: impl FnMut(Duration),
    ) -> (Fresh, Duration) {
        let start = Instant::now();
        let elapsed = std::cell::Cell::new(Duration::ZERO);
        let result = checkout.fresh_view_with(
            checkout.callgraph_read_wait(),
            || start + elapsed.get(),
            |_, wait| {
                elapsed.set(elapsed.get() + wait);
                on_wait(elapsed.get());
            },
        );
        (result, elapsed.get())
    }

    #[test]
    fn callgraph_read_answers_when_the_first_build_finishes_at_45_seconds() {
        let dir = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let mut hold = Some(hold_builds_for_test(&root));
        std::fs::create_dir(root.join("src")).unwrap();
        std::fs::write(root.join("Cargo.toml"), "[package]\nname = 'fixture'\n").unwrap();
        std::fs::write(
            root.join("src/lib.rs"),
            "fn caller() { callee(); }\nfn callee() {}\n",
        )
        .unwrap();
        let checkout = DataCheckout::open(&root, storage.path(), None).unwrap();
        assert_eq!(checkout.callgraph_read_wait(), Duration::from_secs(60));

        let (result, elapsed) = callgraph_read_on_paused_clock(&checkout, |elapsed| {
            if elapsed >= Duration::from_secs(45) && hold.is_some() {
                drop(hold.take());
                // Keep the clock paused until the real publication wakes the reader.
                assert!(matches!(
                    checkout.fresh_view(Duration::from_secs(10)),
                    Fresh::Ready(_)
                ));
            }
        });
        let Fresh::Ready(view) = result else {
            panic!("initial call graph did not answer at {elapsed:?}");
        };
        assert_eq!(elapsed, Duration::from_secs(45));
        assert_eq!(view.probe_query("callers", "src/lib.rs", "callee"), Ok(1));
    }

    #[test]
    fn callgraph_read_refuses_a_held_refresh_at_30_seconds() {
        let fixture = PublicationFixture::new(QUIET, QUIET);
        let work = &fixture.handle.work;
        work.refresh_hold.store(true, Ordering::Release);
        let _release = ClearOnDrop(Arc::clone(&work.refresh_hold));
        fixture.add("held_edit", 1);
        assert!(fixture.pending());

        let (result, elapsed) = callgraph_read_on_paused_clock(&fixture.handle, |_| {});
        assert!(matches!(result, Fresh::Building));
        assert_eq!(elapsed, Duration::from_secs(30));
    }

    #[test]
    fn a_damaged_automatic_publication_rebuilds_and_becomes_current() {
        let root = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let path = std::fs::canonicalize(root.path()).unwrap();
        std::fs::create_dir_all(path.join("src")).unwrap();
        std::fs::write(
            path.join("Cargo.toml"),
            "[package]\nname='recovery'\nversion='0.1.0'\n",
        )
        .unwrap();
        let mut source = "mod util;\npub fn caller() { util::callee(); }\n".to_string();
        for n in 0..2000 {
            source.push_str(&format!("pub fn padding_function_{n}() {{}}\n"));
        }
        std::fs::write(path.join("src/lib.rs"), source).unwrap();
        std::fs::write(path.join("src/util.rs"), "pub fn callee() {}\n").unwrap();
        let handle = DataCheckout::open_on_layer(
            &path,
            storage.path(),
            None,
            Planes::ALL,
            OpenMode::Normal {
                background_refresh: true,
                quiet_period: Duration::from_millis(100),
                settle_period: Duration::from_secs(60),
            },
            Arc::new(DataLayer::new(64 << 10, 2)),
        )
        .unwrap();
        assert!(matches!(
            handle.fresh_view(Duration::from_secs(60)),
            Fresh::Ready(_)
        ));
        wait_until(|| !handle.work.running());

        // Hold the publication immediately after its refresh, before it reads
        // stored parses, so only publication can discover the injected damage.
        let publication = handle.work.publication_delay.lock();
        let rebuild = hold_builds_for_test(&path);
        let edit = path.join("src/util.rs");
        std::fs::write(&edit, "pub fn replacement() {}\n").unwrap();
        handle.note_paths(&[edit]);
        wait_until(|| handle.work.publications_started.load(Ordering::SeqCst) == 1);
        handle.checkout().damage_stored_parse_for_test("src/lib.rs");
        drop(publication);
        wait_until(|| handle.work.building.load(Ordering::Acquire));
        wait_until(|| !handle.work.refreshing.load(Ordering::Acquire));
        assert_eq!(handle.checkout().changed_paths(), 1);
        assert!(!handle.view().unwrap().callgraph_failures().is_empty());

        // The queued runtime build, not a build called by the test, repairs it.
        drop(rebuild);
        wait_until(|| !handle.work.running() && handle.checkout().changed_paths() == 0);
        let Fresh::Ready(view) = handle.fresh_view(Duration::ZERO) else {
            panic!("rebuild did not make the graph current")
        };
        assert!(view.callgraph_failures().is_empty());
        assert_eq!(
            view.probe_query("callers", "src/util.rs", "replacement"),
            Ok(0)
        );
        assert!(
            view.probe_query("callers", "src/util.rs", "callee")
                .is_err(),
            "the old declaration survived the rebuild"
        );
    }

    #[test]
    fn a_settled_request_during_a_refresh_is_not_lost() {
        let fixture = PublicationFixture::new(Duration::from_millis(100), QUIET);
        fixture.add("threshold", PUBLISH_AT);
        // Own the refresh flag as a worker would while resolving changes.
        fixture
            .handle
            .work
            .refreshing
            .store(true, Ordering::Release);
        fixture.handle.work.settle_for_test().arm();
        wait_until(|| *fixture.handle.work.publish_requested.lock() == Publish::Settled);
        fixture
            .handle
            .work
            .refreshing
            .store(false, Ordering::Release);
        fixture.refresh();
        assert_eq!(fixture.publications(), 1);
        assert_eq!(fixture.handle.checkout().changed_paths(), 0);
    }

    #[test]
    fn a_new_edit_postpones_a_settled_request_already_waiting_for_refresh() {
        let settle = Duration::from_millis(400);
        let fixture = PublicationFixture::new(settle, QUIET);
        let work = &fixture.handle.work;
        work.settle_for_test().use_manual_clock_for_test();
        fixture.handle.quiet_for_test().use_manual_clock_for_test();
        fixture.add("threshold", PUBLISH_AT);
        work.refreshing.store(true, Ordering::Release);
        work.settle_for_test().arm();
        work.settle_for_test().advance_for_test(settle);
        assert!(*work.publish_requested.lock() == Publish::Settled);
        fixture.add("after_timer", 1);
        work.refreshing.store(false, Ordering::Release);
        fixture.refresh();
        assert_eq!(
            fixture.publications(),
            0,
            "a stale settle request published a new edit"
        );
        work.settle_for_test().advance_for_test(settle);
        wait_until(|| fixture.handle.checkout().changed_paths() == 0);
        assert_eq!(fixture.publications(), 1);
    }

    #[test]
    fn publication_refreshes_pending_changes_before_it_starts() {
        let fixture = PublicationFixture::new(Duration::from_secs(60), QUIET);
        fixture.add("threshold", PUBLISH_AT);
        fixture.refresh();
        fixture.add("pending_edit", 1);
        fixture.handle.work.maybe_publish(Publish::Always, false);
        assert_eq!(fixture.publications(), 0);
        assert!(pending(fixture.handle.checkout()));
        fixture.refresh();
        assert_eq!(fixture.publications(), 1);
        assert_eq!(fixture.handle.checkout().changed_paths(), 0);
    }

    #[test]
    fn memory_figure_explicit_census_refreshes_edits_inside_the_health_window() {
        let fixture = PublicationFixture::new(Duration::from_secs(3600), Duration::from_secs(3600));
        let handle = &fixture.handle;
        let walk = || {
            let mut seen = aft_store::heap::Seen::new();
            let memory = handle.checkout().memory(&mut seen);
            super::super::surfaces::checkout_estimate(memory, Some(0), seen.contended())
        };
        let now = Instant::now();
        aft_base::test_support::memory_walk::with_memory_walk_clock_for_test(now, || {
            let original = handle.memory_figure(None, walk);
            assert_eq!(original.shared.counts["changed_paths"], 0);
            assert_eq!(original.shared.counts["callgraph_engine_started"], 0);
            let epoch = handle.checkout().memory_epoch();
            fixture.add("edited", 1);
            let noted_epoch = handle.checkout().memory_epoch();
            assert!(
                noted_epoch > epoch,
                "noted paths and their text overlay invalidate memory"
            );
            fixture.refresh();
            assert!(
                handle.checkout().memory_epoch() > noted_epoch,
                "the refreshed engine invalidates memory"
            );
            let aged = handle.memory_figure(None, walk);
            assert_eq!(aged.shared.counts["changed_paths"], 0);
            assert_eq!(aged.shared.bytes_status, "partial");
            let walks = memory_figure_walks_for_test();
            let current = handle.current_memory_figure(None, walk);
            assert_eq!(memory_figure_walks_for_test(), walks + 1);
            assert_eq!(current.shared.counts["changed_paths"], 1);
            assert!(current.shared.counts["text_overlay_bytes"] > 0);
            assert_eq!(current.shared.counts["callgraph_engine_started"], 1);
            assert!(current.shared.counts["callgraph_engine_bytes"] > 0);
            assert_eq!(current.shared.bytes_status, "estimated");
            let reused = handle.memory_figure(None, walk);
            assert_eq!(reused, current);
            assert_eq!(
                memory_figure_walks_for_test(),
                walks + 1,
                "health reuses the current census"
            );
        });
    }

    #[test]
    fn memory_figure_explicit_census_counts_edits_while_the_engine_slot_is_held() {
        let fixture = PublicationFixture::new(Duration::from_secs(3600), Duration::from_secs(3600));
        let handle = &fixture.handle;
        handle.set_background_refresh(false);
        let checkout = handle.checkout();
        let _keeper = checkout.hold_engine_keeper_for_test();
        let walk = || {
            let mut seen = aft_store::heap::Seen::new();
            let memory = checkout.memory(&mut seen);
            super::super::surfaces::checkout_estimate(memory, Some(0), seen.contended())
        };

        let before = handle.current_memory_figure(None, walk);
        assert_eq!(before.shared.bytes_status, "estimated");
        assert_eq!(before.shared.counts["changed_paths"], 0);
        fixture.add("edited", 1);
        let refresh = checkout.refresh_callgraph().unwrap().unwrap();
        assert!(!refresh.cold_build);
        assert_eq!(checkout.changed_paths(), 1);

        // A keeper probe can hold the engine mutex without touching the live
        // text overlay. Hold the same mutex across the entire census walk.
        let current =
            checkout.with_engine_lock_for_test(|| handle.current_memory_figure(None, walk));
        assert_eq!(current.shared.counts["changed_paths"], 1, "{current:?}");
        assert!(current.shared.counts["text_overlay_bytes"] > 0);
        assert_eq!(current.shared.bytes_status, "partial");
        assert_eq!(current.shared.not_estimated, ["callgraph_engine_busy"]);

        checkout.with_live_write_lock_for_test(|| {
            let busy = handle.current_memory_figure(None, walk);
            assert_eq!(busy.shared.status, "busy");
            assert_eq!(busy.shared.not_estimated, ["checkout_state_busy"]);
            assert!(!busy.shared.counts.contains_key("changed_paths"));
        });
        let health =
            handle.memory_figure(None, || panic!("health should reuse its last good walk"));
        assert_eq!(health.shared.counts["changed_paths"], 0);
        assert_eq!(health.shared.not_estimated, ["checkout_memory_stale"]);

        let settled = handle.current_memory_figure(None, walk);
        assert_eq!(settled.shared.counts["changed_paths"], 1);
        assert!(settled.shared.counts["callgraph_engine_bytes"] > 0);
        assert_eq!(settled.shared.bytes_status, "estimated");
    }

    #[test]
    fn memory_figure_tracks_real_engine_growth_within_thirty_seconds() {
        let fixture = PublicationFixture::new(Duration::from_secs(3600), Duration::from_secs(3600));
        fixture.add("seed", 1);
        fixture.refresh();
        let handle = &fixture.handle;
        let walk = || {
            let mut seen = aft_store::heap::Seen::new();
            let memory = handle.checkout().memory(&mut seen);
            super::super::surfaces::checkout_estimate(memory, Some(0), seen.contended())
        };
        let epoch = Instant::now();
        let read_at = |seconds| {
            aft_base::test_support::memory_walk::with_memory_walk_clock_for_test(
                epoch + Duration::from_secs(seconds),
                || handle.memory_figure(None, walk),
            )
        };
        let before = read_at(0);
        assert_eq!(before.shared.counts["callgraph_engine_started"], 1);
        assert_eq!(before.shared.bytes_status, "estimated");
        let walks = memory_figure_walks_for_test();
        // An idle engine stays unchanged for minutes, not just one health tick.
        for seconds in [3, 30, 60, 120] {
            let reused = read_at(seconds);
            assert_eq!(reused.callgraph, before.callgraph);
            assert_eq!(reused.measured_age_ms(), seconds * 1000);
        }
        assert_eq!(memory_figure_walks_for_test(), walks);

        let big = handle.root().join("src/growth.rs");
        let source = (0..2000)
            .map(|n| format!("pub fn grown_{n}() {{}}\n"))
            .collect::<String>();
        std::fs::write(big, source).unwrap();
        handle
            .checkout()
            .record_paths(&[b"src/growth.rs".to_vec()])
            .unwrap();
        handle.checkout().refresh_callgraph().unwrap();
        // The last idle read did not reset the measurement time. This change
        // is already past the thirty-second budget and must show immediately.
        let grown = read_at(123);
        assert!(
            grown.callgraph > before.callgraph + 64_000,
            "the real engine grew: {before:?} -> {grown:?}"
        );
        assert_eq!(grown.measured_age_ms(), 0);
        assert_eq!(memory_figure_walks_for_test(), walks + 1);

        let extra = handle.root().join("src/another.rs");
        std::fs::write(extra, "pub fn another() {}\n").unwrap();
        handle
            .checkout()
            .record_paths(&[b"src/another.rs".to_vec()])
            .unwrap();
        handle.checkout().refresh_callgraph().unwrap();
        let aged = read_at(152);
        assert_eq!(aged.callgraph, grown.callgraph);
        assert_eq!(aged.measured_age_ms(), 29_000);
        assert_eq!(aged.shared.bytes_status, "partial");
        assert!(aged
            .shared
            .not_estimated
            .iter()
            .any(|gap| gap == "checkout_memory_stale"));
        assert_eq!(memory_figure_walks_for_test(), walks + 1);
        let current = read_at(153);
        assert!(current.callgraph > grown.callgraph);
        assert_eq!(current.measured_age_ms(), 0);
        assert_eq!(current.shared.bytes_status, "estimated");
        assert_eq!(memory_figure_walks_for_test(), walks + 2);
    }

    #[test]
    fn memory_figure_memo_matches_uncached_callgraph_bytes_across_edits() {
        use super::super::{callgraph::with_uncached_owned_heap, surfaces::checkout_estimate};
        let fixture = PublicationFixture::new(Duration::from_secs(3600), Duration::from_secs(3600));
        let path = fixture.handle.root().join("src/lib.rs");
        let write_methods = |count| {
            let mut source = String::from("pub struct Runner;\nimpl Runner {\n");
            for n in 0..count {
                source.push_str(&format!("pub fn run_{n}(&self) {{}}\n"));
            }
            source.push_str("}\npub fn invoke(r: &Runner) { r.run_0(); }\n");
            std::fs::write(&path, source).unwrap();
            fixture.note_paths(std::slice::from_ref(&path));
            fixture.refresh();
        };
        let estimate = || {
            let mut seen = aft_store::heap::Seen::counting_map_set_entries();
            let handle = &fixture.handle;
            let memory = handle.checkout().memory(&mut seen);
            let meaning = handle.meaning_memory(&mut seen);
            let figure = checkout_estimate(memory, meaning, seen.contended());
            assert_eq!(figure.shared.counts["callgraph_engine_started"], 1);
            assert_eq!(figure.shared.bytes_status, "estimated");
            let bytes = serde_json::to_vec(&serde_json::json!({
                "shared": figure.shared, "callgraph": figure.callgraph,
                "text": figure.text, "meaning": figure.meaning,
            }))
            .unwrap();
            (bytes, seen.map_set_entries_visited())
        };

        for count in [1, 25, 2] {
            write_methods(count);
            let (expected, uncached_visits) = with_uncached_owned_heap(estimate);
            assert_eq!(estimate().0, expected, "the first read after a graph edit");
            let (cached, cached_visits) = estimate();
            assert_eq!(
                cached, expected,
                "an unchanged graph reports the same bytes"
            );
            assert!(
                cached_visits < uncached_visits,
                "unchanged name maps were rewalked"
            );
        }
    }

    #[test]
    fn memory_figure_version_includes_meaning_and_seen_exclusions() {
        let fixture = PublicationFixture::new(Duration::from_secs(3600), Duration::from_secs(3600));
        let handle = &fixture.handle;
        let complete = || super::super::surfaces::DataLayerMemory {
            shared: crate::memory::MemoryEstimate::estimated(100),
            text: 0,
            callgraph: 0,
            meaning: 0,
        };
        let epoch = Instant::now();
        aft_base::test_support::memory_walk::with_memory_walk_clock_for_test(epoch, || {
            handle.memory_figure(None, complete)
        });
        let walks = memory_figure_walks_for_test();
        let checkout_epoch = handle.checkout().memory_epoch();
        handle
            .work
            .meaning
            .configure(Some(&crate::config::SemanticBackendConfig::default()));
        assert_eq!(handle.checkout().memory_epoch(), checkout_epoch);
        let aged = aft_base::test_support::memory_walk::with_memory_walk_clock_for_test(
            epoch + Duration::from_secs(3),
            || handle.memory_figure(None, complete),
        );
        assert_eq!(aged.shared.bytes_status, "partial");
        aft_base::test_support::memory_walk::with_memory_walk_clock_for_test(
            epoch + Duration::from_secs(30),
            || handle.memory_figure(None, complete),
        );
        assert_eq!(memory_figure_walks_for_test(), walks + 1);
        let aged = aft_base::test_support::memory_walk::with_memory_walk_clock_for_test(
            epoch + Duration::from_secs(33),
            || handle.memory_figure(Some(1), complete),
        );
        assert_eq!(aged.shared.bytes_status, "partial");
        aft_base::test_support::memory_walk::with_memory_walk_clock_for_test(
            epoch + Duration::from_secs(60),
            || handle.memory_figure(Some(1), complete),
        );
        assert_eq!(memory_figure_walks_for_test(), walks + 2);
    }

    #[test]
    fn memory_figure_partial_walk_is_retried_even_without_an_epoch_change() {
        let fixture = PublicationFixture::new(Duration::from_secs(3600), Duration::from_secs(3600));
        let handle = &fixture.handle;
        let estimate = || super::super::surfaces::DataLayerMemory {
            shared: crate::memory::MemoryEstimate::estimated(100),
            text: 0,
            callgraph: 0,
            meaning: 0,
        };
        let epoch = Instant::now();
        aft_base::test_support::memory_walk::with_memory_walk_clock_for_test(epoch, || {
            handle.memory_figure(None, || {
                let mut partial = estimate();
                partial.shared = partial.shared.gap("locked_parts");
                partial.shared.bytes_status = "partial";
                partial
            })
        });
        let walks = memory_figure_walks_for_test();
        aft_base::test_support::memory_walk::with_memory_walk_clock_for_test(
            epoch + Duration::from_secs(3),
            || {
                handle.memory_figure(None, || {
                    panic!("a partial map walk must also be rate-limited")
                })
            },
        );
        let complete = aft_base::test_support::memory_walk::with_memory_walk_clock_for_test(
            epoch + Duration::from_secs(30),
            || handle.memory_figure(None, estimate),
        );
        assert_eq!(memory_figure_walks_for_test(), walks + 1);
        assert_eq!(complete.shared.bytes_status, "estimated");
        assert!(complete.shared.not_estimated.is_empty());
    }

    #[test]
    fn memory_figure_throttles_contention_without_extending_busy() {
        let fixture = PublicationFixture::new(Duration::from_secs(3600), Duration::from_secs(3600));
        let handle = &fixture.handle;
        let complete = || super::super::surfaces::DataLayerMemory {
            shared: crate::memory::MemoryEstimate::estimated(100),
            text: 0,
            callgraph: 1000,
            meaning: 0,
        };
        let epoch = Instant::now();
        aft_base::test_support::memory_walk::with_memory_walk_clock_for_test(epoch, || {
            handle.memory_figure(None, complete)
        });
        fixture.add("invalidate", 1);
        let busy = aft_base::test_support::memory_walk::with_memory_walk_clock_for_test(
            epoch + Duration::from_secs(30),
            || handle.memory_figure(None, super::super::surfaces::DataLayerMemory::busy_checkout),
        );
        assert_eq!(busy.shared.status, "ready");
        assert_eq!(busy.shared.bytes_status, "partial");
        assert_eq!(busy.callgraph, 1000);
        assert_eq!(busy.measured_age_ms(), 30_000);
        let walks = memory_figure_walks_for_test();
        let held = aft_base::test_support::memory_walk::with_memory_walk_clock_for_test(
            epoch + Duration::from_secs(33),
            || handle.memory_figure(None, complete),
        );
        assert_eq!(memory_figure_walks_for_test(), walks);
        assert_eq!(held.measured_age_ms(), 33_000);
        assert_eq!(held.shared.bytes_status, "partial");
        let retried = aft_base::test_support::memory_walk::with_memory_walk_clock_for_test(
            epoch + Duration::from_secs(60),
            || handle.memory_figure(None, complete),
        );
        assert_eq!(memory_figure_walks_for_test(), walks + 1);
        assert_eq!(retried.shared.bytes_status, "estimated");
        assert_eq!(retried.measured_age_ms(), 0);
    }

    #[test]
    fn a_text_only_publication_is_built_on_the_next_bind() {
        let dir = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
        std::fs::write(
            root.join("src/lib.rs"),
            "mod util;\npub fn caller() { util::callee(); }\n",
        )
        .unwrap();
        std::fs::write(root.join("src/util.rs"), "pub fn callee() {}\n").unwrap();
        let family = family_of(&root).unwrap();
        let family_dir = storage
            .path()
            .join("data")
            .join(family.digest().to_string());
        {
            let first = Checkout::bind(layer(), &family_dir, family, &root).unwrap();
            assert!(first.publish_text_first().unwrap());
            assert!(first.needs_build());
            // Nothing to refresh before a call graph is published.
            assert!(!pending(&first));
        }
        let handle = DataCheckout::open(&root, storage.path(), None).unwrap();
        let view = match handle.fresh_view(Duration::from_secs(60)) {
            Fresh::Ready(view) => view,
            Fresh::Building => panic!("the call graph was never built"),
            Fresh::Failed(failure) => panic!("the build failed: {}", failure.error),
        };
        assert!(view.status().callgraph_published);
        assert!(!handle.checkout().needs_build());
    }

    /// Background work the executor admits runs in its pool, not on an
    /// executor worker, so it holds neither the root's lanes nor another
    /// pool's places. Two fill rounds stuck on an embedding backend used to
    /// hold both heavy-build places and the root's maintenance for minutes:
    /// builds of other roots waited behind them, and the root's tool calls
    /// queued for up to a minute.
    /// Under the daemon a checkout's build is its root's maintenance: while
    /// the root is unbound the executor runs none of it, and once the root
    /// is bound again, the request its configure tail makes builds it.
    /// Once publications of a checkout's changes leave it reading from too
    /// many segments, the runtime folds them into one from what the store
    /// holds. It used to build the checkout again whole, which read every
    /// file and resolved the whole call graph again to write units the
    /// store already held.
    #[test]
    fn too_many_segments_are_folded_without_reading_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
        std::fs::write(root.join("src/lib.rs"), "pub fn caller() {}\n").unwrap();
        let handle = DataCheckout::open(&root, storage.path(), None).unwrap();
        // A ready view can precede release of the build reservation. Wait
        // for the opening build and its follow-up work without requesting
        // more work through fresh_view.
        wait_until(|| {
            handle.work.build_tasks.load(Ordering::Acquire) == 0 && !handle.work.running()
        });
        let checkout = handle.checkout();
        assert!(!checkout.needs_build(), "the opening build did not finish");
        assert_eq!(checkout.store_segments().unwrap(), 1);
        handle.set_background_refresh(false);
        let mut report = None;
        // Each round adds a file nothing changes again, so each round's
        // segment stays read.
        for round in 0..=super::super::checkout::COMPACT_AT {
            let path = format!("src/added{round}.rs");
            std::fs::write(root.join(&path), format!("pub fn added{round}() {{}}\n")).unwrap();
            checkout.record_paths(&[path.into_bytes()]).unwrap();
            checkout.refresh_callgraph().unwrap();
            let published = checkout
                .publish_changes()
                .unwrap()
                .unwrap_or_else(|| panic!("round {round} did not publish"));
            assert_eq!(
                published.segments,
                round + 2,
                "round {round}: {published:?}"
            );
            report = Some(published);
        }
        let report = report.expect("published");
        assert!(report.wants_fold(), "{report:?}");
        let segments = checkout.store_segments().unwrap();
        let work = super::super::checkout::source_work_for_test(&root);

        handle.set_background_refresh(true);
        handle.work.after_publish(&report);
        let deadline = Instant::now() + Duration::from_secs(60);
        while checkout.store_segments().unwrap() == segments && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        while handle.work.running() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(checkout.store_segments().unwrap(), 1, "{segments} segments");
        assert_eq!(
            super::super::checkout::source_work_for_test(&root),
            work,
            "the segments were folded by reading or resolving files"
        );
        let view = checkout.view().unwrap();
        assert_eq!(view.probe_query("callers", "src/lib.rs", "caller"), Ok(0));
        let query = aft_store::text::plan_pattern("added3", false).unwrap();
        assert_eq!(
            view.text_candidates(&query, aft_store::text::Scope::All)
                .unwrap(),
            vec![b"src/added3.rs".to_vec()]
        );
    }

    #[test]
    fn the_quiet_timer_fires_once_after_a_burst_of_changes() {
        let window = Duration::from_millis(500);
        let gap = Duration::from_millis(120);
        let fired = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&fired);
        let timer = Arc::new(QuietTimer::new(window, move || {
            count.fetch_add(1, Ordering::SeqCst);
        }));
        timer.use_manual_clock_for_test();
        for _ in 0..5 {
            timer.changed();
            timer.advance_for_test(gap);
            assert_eq!(fired.load(Ordering::SeqCst), 0);
        }
        timer.advance_for_test(window - gap);
        assert_eq!(fired.load(Ordering::SeqCst), 1);
        // The next change arms it again.
        timer.changed();
        timer.advance_for_test(window);
        assert_eq!(fired.load(Ordering::SeqCst), 2);
        timer.advance_for_test(window * 2);
        assert_eq!(fired.load(Ordering::SeqCst), 2, "fired without a change");
    }

    #[test]
    fn a_stopped_quiet_timer_cancels_its_deadline_without_firing() {
        let fired = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&fired);
        let timer = Arc::new(QuietTimer::new(Duration::from_secs(120), move || {
            count.fetch_add(1, Ordering::SeqCst);
        }));
        timer.changed();
        let registration = timer
            .timer
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .registration_for_test();
        timer.stop();
        assert!(!crate::shared_timer::Timer::registered_for_test(
            registration
        ));
        timer.changed();
        assert!(timer.timer.lock().unwrap().is_none());

        // The original callback may already be dispatched and upgrade its
        // weak reference before checking whether the timer has stopped.
        let deadline = Instant::now() + Duration::from_secs(30);
        while Arc::strong_count(&timer) != 1 {
            assert!(Instant::now() < deadline, "the callback retained its owner");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(fired.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn identity_recovery_keeps_the_backoff_of_store_failures_and_other_folders() {
        let base = tempfile::tempdir().unwrap();
        let fail = |name: &str, error: DataError| {
            let root = base.path().join(name);
            bind_failures().lock().unwrap().insert(
                root.clone(),
                BindFailure {
                    retry_at: Instant::now() + BIND_RETRY_MAX,
                    in_a_row: 4,
                    error,
                },
            );
            root
        };
        let git = fail("git", DataError::Identity("timed out".into()));
        let store = fail("store", DataError::Store("refused".into()));
        let busy = fail("busy", DataError::Busy("held".into()));
        let full = fail("full", DataError::DiskFull);
        let other = fail("other", DataError::Identity("timed out".into()));
        for root in [&git, &store, &busy, &full] {
            retry_identity_bind(root);
        }
        let mut failures = bind_failures().lock().unwrap();
        assert!(!failures.contains_key(&git));
        for root in [&store, &busy, &full, &other] {
            assert!(failures.remove(root).is_some(), "{}", root.display());
        }
    }
}
