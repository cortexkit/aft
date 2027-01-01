//! Process-wide accounting for SQLite connections opened by AFT-owned seams.
//!
//! The counter deliberately follows connection lifetime rather than query traffic:
//! leaked SQLite handles keep file descriptors, WAL state, and page caches alive even
//! while idle. Callers must use [`TrackedConnection`] at one of the documented seams.

use aft_base::private_storage::sqlite_integer::read_u64;
use std::collections::BTreeMap;
use std::ops::{Deref, DerefMut};
use std::os::raw::{c_char, c_int, c_void};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use crate::write_ledger::{Counter as WriteCounter, Domain as WriteDomain};

use rusqlite::{Connection, OpenFlags};
use serde::Serialize;

pub const DEFAULT_WAL_AUTOCHECKPOINT_PAGES: i64 = 1_000;
/// A warning watermark, not permission to run a checkpoint on a writer.
pub const WAL_LAG_THRESHOLD_PAGES: i32 = 8_000;
// About 32 MiB of outstanding page data with SQLite's usual 4 KiB pages.
const WAL_LAG_WARN_BYTES: u64 = 32 * 1024 * 1024;
static WAL_CHECKPOINT_LAG_EVENTS: AtomicU64 = AtomicU64::new(0);
static WAL_HIGH_WATER_FRAMES: AtomicU64 = AtomicU64::new(0);

const CLOSE_CHECKPOINT_SEAM: &str = "db::TrackedConnection::drop";
const CLOSE_CHECKPOINT_REASON: &str =
    "the close-time checkpoint result is unavailable without reopening the live SQLite file set, which would release this process's POSIX locks";
const CLOSE_CHECKPOINT_ESTIMATE_BASIS: &str =
    "upper-bound estimate from outstanding WAL frames observed by the existing hook times the database page size; repeated database pages can make the actual backfill smaller";
const AMBIGUOUS_WAL_RESTART_SEAM: &str = "db::tracked_wal_hook";
const AMBIGUOUS_WAL_RESTART_REASON: &str =
    "commit frame counts cannot distinguish append growth from a restarted WAL that grew past the prior generation";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WalCheckpointMode {
    Passive,
    Restart,
    Truncate,
}

impl WalCheckpointMode {
    const fn pragma_sql(self) -> &'static str {
        match self {
            Self::Passive => "PRAGMA wal_checkpoint(PASSIVE)",
            Self::Restart => "PRAGMA wal_checkpoint(RESTART)",
            Self::Truncate => "PRAGMA wal_checkpoint(TRUNCATE)",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WalCheckpointResult {
    pub busy: i64,
    pub log_frames: i64,
    pub checkpointed_frames: i64,
}

/// Names each production connection-opening seam so health can attribute a live
/// connection without exposing cache-key paths in the process-wide report.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum SqliteStore {
    AftDb,
    BlobStore,
    CallgraphGeneration,
    CallgraphColdGeneration,
    InspectScopeCache,
    BreakerFile,
    /// A deliberately unmapped seam remains attributable instead of silently
    /// disappearing from the ledger.
    Unmapped(&'static str),
}

impl SqliteStore {
    pub const ALL: [Self; 6] = [
        Self::AftDb,
        Self::BlobStore,
        Self::CallgraphGeneration,
        Self::CallgraphColdGeneration,
        Self::InspectScopeCache,
        Self::BreakerFile,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::AftDb => "aft.db",
            Self::BlobStore => "blob_stores",
            Self::CallgraphGeneration => "callgraph_generations",
            Self::CallgraphColdGeneration => "callgraph_cold_generations",
            Self::InspectScopeCache => "inspect_scope_caches",
            Self::BreakerFile => "breaker_files",
            Self::Unmapped(label) => label,
        }
    }

    pub const fn write_domain(self) -> Option<WriteDomain> {
        match self {
            Self::AftDb | Self::BreakerFile => Some(WriteDomain::AftDb),
            Self::BlobStore => Some(WriteDomain::ViewsBlob),
            Self::CallgraphGeneration => Some(WriteDomain::CallgraphRefresh),
            // The cold-build staging connection writes `<key>.staging.sqlite.tmp.resume`
            // and its WAL for minutes before the finished build is published under a
            // generation name. Its measured pages get their own domain so a census
            // window mid-build attributes them instead of leaving them unexplained.
            Self::CallgraphColdGeneration => Some(WriteDomain::CallgraphColdStaging),
            Self::InspectScopeCache => Some(WriteDomain::InspectCache),
            Self::Unmapped(_) => None,
        }
    }

    const fn checkpoint_domain(self) -> Option<WriteDomain> {
        match self {
            Self::CallgraphGeneration | Self::CallgraphColdGeneration => {
                Some(WriteDomain::CallgraphCheckpoint)
            }
            _ => self.write_domain(),
        }
    }
}

/// A store/count row is used instead of a map so status consumers can retain a
/// stable schema even when every tracked count is zero.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct SqliteStoreCount {
    pub store: String,
    pub count: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct SqliteConnectionSnapshot {
    pub open_connections: u64,
    pub open_by_store: Vec<SqliteStoreCount>,
    /// Production openers are all routed through the tracked seams below. Keep
    /// this documented list explicit so a future exception cannot silently make
    /// the process-wide count incomplete.
    pub uninstrumented_openers: Vec<String>,
    /// Checkpoint backlog episodes, including pinned readers and worker lag.
    pub wal_checkpoint_lag_events: u64,
    pub wal_high_water_frames: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UninstrumentedOpenerClass {
    Unmeasurable,
    AttributedElsewhere,
    NoWrites,
}

impl UninstrumentedOpenerClass {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Unmeasurable => "unmeasurable",
            Self::AttributedElsewhere => "attributed_elsewhere",
            Self::NoWrites => "no_writes",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SqliteUninstrumentedOpener {
    pub seam: &'static str,
    pub class: UninstrumentedOpenerClass,
    pub reason: &'static str,
}

/// Production raw SQLite openers, classified from the operations at each site.
/// They still register connection identity so replacement protection sees their
/// lock lifetimes, but they do not install WAL byte-attribution hooks. The class
/// says whether each opener can produce unmeasurable write bytes.
pub const SQLITE_UNINSTRUMENTED_OPENERS: &[SqliteUninstrumentedOpener] = &[
    SqliteUninstrumentedOpener {
        seam: "alias::AliasStore::open",
        class: UninstrumentedOpenerClass::Unmeasurable,
        reason: "the raw WAL writer uses SQLite's built-in autocheckpoint and installs no attribution hook",
    },
    SqliteUninstrumentedOpener {
        seam: "alias::ManifestSqliteStore::open",
        class: UninstrumentedOpenerClass::Unmeasurable,
        reason: "the raw rollback-journal connection exposes no pager byte counter",
    },
    SqliteUninstrumentedOpener {
        seam: "gc::sweep_plane",
        class: UninstrumentedOpenerClass::Unmeasurable,
        reason: "the raw blob-store WAL writer uses SQLite's built-in autocheckpoint and installs no attribution hook",
    },
    SqliteUninstrumentedOpener {
        seam: "views::assembly::assemble",
        class: UninstrumentedOpenerClass::NoWrites,
        reason: "the connection only keeps the derived WAL alive and reads sqlite_schema; checkpointing is classified at checkpoint_derived",
    },
    SqliteUninstrumentedOpener {
        seam: "views::generation::clone_derived source",
        class: UninstrumentedOpenerClass::NoWrites,
        reason: "the SQLite backup source is read-only at this seam",
    },
    SqliteUninstrumentedOpener {
        seam: "views::generation::clone_derived destination",
        class: UninstrumentedOpenerClass::AttributedElsewhere,
        reason: "the enclosing publication clone phase credits its process-I/O delta to views_derived",
    },
    SqliteUninstrumentedOpener {
        seam: "views::generation::clone_quiescent source",
        class: UninstrumentedOpenerClass::AttributedElsewhere,
        reason: "its only write is a TRUNCATE checkpoint of the donor's WAL; the enclosing publication clone phase credits its process-I/O delta to views_derived",
    },
    SqliteUninstrumentedOpener {
        seam: "views::assembly::derived_index",
        class: UninstrumentedOpenerClass::AttributedElsewhere,
        reason: "index lookups run inside the publication's clone phase; the row write runs after commit and is measured as the publication's derived_index interval; both are credited to views_derived",
    },
    SqliteUninstrumentedOpener {
        seam: "views::generation::checkpoint_derived",
        class: UninstrumentedOpenerClass::Unmeasurable,
        reason: "a successful TRUNCATE checkpoint returns zero frame counts and the raw connection has no earlier WAL-hook baseline",
    },
    SqliteUninstrumentedOpener {
        seam: "views::materialization::materialize",
        class: UninstrumentedOpenerClass::AttributedElsewhere,
        reason: "the enclosing publication materialize phase credits its process-I/O delta to views_derived",
    },
    SqliteUninstrumentedOpener {
        seam: "views::materialization::blob_reader",
        class: UninstrumentedOpenerClass::NoWrites,
        reason: "the materializer uses this connection only to read immutable blob payloads",
    },
    SqliteUninstrumentedOpener {
        seam: "views::ViewStore::open_pointer_connection",
        class: UninstrumentedOpenerClass::AttributedElsewhere,
        reason: "the enclosing publication closure phase credits the pointer transaction's process-I/O delta to views_closure",
    },
    SqliteUninstrumentedOpener {
        seam: "views::sync_database_with_passive_checkpoint",
        class: UninstrumentedOpenerClass::AttributedElsewhere,
        reason: "the enclosing publication closure phase credits the durability checkpoint's process-I/O delta to views_closure",
    },
    SqliteUninstrumentedOpener {
        seam: "views::checkpoint_and_sync_database",
        class: UninstrumentedOpenerClass::AttributedElsewhere,
        reason: "the enclosing publication closure phase credits the durability checkpoint's process-I/O delta to views_closure",
    },
    SqliteUninstrumentedOpener {
        seam: "views::checkpoint_pointer_after_cas",
        class: UninstrumentedOpenerClass::AttributedElsewhere,
        reason: "the publication profile remains in its closure phase until the pointer checkpoint completes",
    },
    SqliteUninstrumentedOpener {
        seam: "path_status::PathStatusStore::open_at",
        class: UninstrumentedOpenerClass::Unmeasurable,
        reason: "the raw rollback-journal connection exposes no pager byte counter",
    },
];

fn live_counts() -> &'static Mutex<BTreeMap<SqliteStore, u64>> {
    static COUNTS: OnceLock<Mutex<BTreeMap<SqliteStore, u64>>> = OnceLock::new();
    COUNTS.get_or_init(|| Mutex::new(BTreeMap::new()))
}

fn register_open(store: SqliteStore) {
    let mut counts = live_counts()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *counts.entry(store).or_default() += 1;
    #[cfg(any(test, feature = "test-support"))]
    thread_counts::record(store, 1);
}

fn register_close(store: SqliteStore) {
    let mut counts = live_counts()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let count = counts.entry(store).or_default();
    *count = count.saturating_sub(1);
    #[cfg(any(test, feature = "test-support"))]
    thread_counts::record(store, -1);
}

/// Per-thread mirror of the open/close seam. The process-wide counter above is
/// shared with every other test in the binary, which open and close their own
/// connections concurrently, so a test cannot assert a delta against it. This
/// mirror only ever sees the calling thread's own opens and closes.
#[cfg(any(test, feature = "test-support"))]
#[cfg_attr(not(test), allow(dead_code, unused_imports))]
pub mod thread_counts {
    use super::SqliteStore;
    use std::cell::RefCell;
    use std::collections::BTreeMap;

    thread_local! {
        static COUNTS: RefCell<BTreeMap<SqliteStore, i64>> = RefCell::new(BTreeMap::new());
        static OPENS: RefCell<BTreeMap<SqliteStore, u64>> = RefCell::new(BTreeMap::new());
    }

    pub(super) fn record(store: SqliteStore, delta: i64) {
        COUNTS.with(|counts| *counts.borrow_mut().entry(store).or_default() += delta);
        if delta > 0 {
            OPENS.with(|counts| *counts.borrow_mut().entry(store).or_default() += 1);
        }
    }

    pub fn total_opens_on_this_thread(store: SqliteStore) -> u64 {
        OPENS.with(|counts| counts.borrow().get(&store).copied().unwrap_or(0))
    }

    pub fn open_on_this_thread(store: SqliteStore) -> i64 {
        COUNTS.with(|counts| counts.borrow().get(&store).copied().unwrap_or(0))
    }
}

/// Snapshot the current number of open connections. This takes a short counter
/// lock only; OS/process enumeration remains outside this module.
pub fn connection_snapshot() -> SqliteConnectionSnapshot {
    let counts = live_counts()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let open_by_store = SqliteStore::ALL
        .into_iter()
        .map(|store| SqliteStoreCount {
            store: store.label().to_string(),
            count: counts.get(&store).copied().unwrap_or(0),
        })
        .collect::<Vec<_>>();
    let open_connections = open_by_store.iter().map(|row| row.count).sum();
    SqliteConnectionSnapshot {
        open_connections,
        open_by_store,
        uninstrumented_openers: SQLITE_UNINSTRUMENTED_OPENERS
            .iter()
            .map(|opener| {
                format!(
                    "{}: {} ({})",
                    opener.seam,
                    opener.reason,
                    opener.class.as_str()
                )
            })
            .collect(),
        wal_checkpoint_lag_events: WAL_CHECKPOINT_LAG_EVENTS.load(Ordering::Relaxed),
        wal_high_water_frames: WAL_HIGH_WATER_FRAMES.load(Ordering::Relaxed),
    }
}

#[rustfmt::skip]
test_support_visibility! {
#[derive(Debug)]
pub(crate) struct CheckpointStats {
    attempts: AtomicU64,
    mutex_hold_ns: AtomicU64,
}
}

impl CheckpointStats {
    pub(crate) fn record(&self, mutex_hold: std::time::Duration) {
        self.attempts.fetch_add(1, Ordering::Relaxed);
        self.mutex_hold_ns.fetch_add(
            u64::try_from(mutex_hold.as_nanos()).unwrap_or(u64::MAX),
            Ordering::Relaxed,
        );
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn snapshot(&self) -> (u64, std::time::Duration) {
        (
            self.attempts.load(Ordering::Relaxed),
            std::time::Duration::from_nanos(self.mutex_hold_ns.load(Ordering::Relaxed)),
        )
    }
}

/// What a connection had observed of its WAL when another connection started
/// a checkpoint of it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct CheckpointTicket {
    wal_generation: u64,
    observed_commits: u64,
}

/// Reports checkpoints run on another connection back to a connection's WAL
/// hook state. Holds the state weakly so queued checkpoint work never keeps a
/// closed connection's state alive.
pub(crate) struct CheckpointFeedback {
    state: std::sync::Weak<WalHookState>,
}

impl CheckpointFeedback {
    /// Take before the checkpoint's I/O starts.
    pub(crate) fn begin(&self) -> Option<CheckpointTicket> {
        self.state.upgrade().map(|state| state.checkpoint_ticket())
    }

    /// Report whether the checkpoint finished and the result SQLite returned,
    /// if it ran. Takes no connection mutex and does no I/O.
    pub(crate) fn finish(
        &self,
        ticket: Option<CheckpointTicket>,
        finished: bool,
        result: Option<WalCheckpointResult>,
    ) {
        let Some(state) = self.state.upgrade() else {
            return;
        };
        if let (Some(ticket), Some(result)) = (ticket, result) {
            state.record_shared_checkpoint(
                ticket,
                i32::try_from(result.log_frames).unwrap_or(-1),
                i32::try_from(result.checkpointed_frames).unwrap_or(-1),
            );
        }
        if finished {
            state.lag_reported.store(false, Ordering::Relaxed);
            state.lag_warned.store(false, Ordering::Relaxed);
        } else {
            state.note_checkpoint_lag();
        }
    }
}

#[derive(Debug)]
struct WalHookState {
    threshold_pages: AtomicI32,
    /// Length of the log when this connection last asked for a checkpoint, or
    /// 0 if it hasn't asked since the log started anew.
    requested_at_frames: AtomicI32,
    last_log_frames: AtomicI32,
    last_checkpointed_frames: AtomicI32,
    restart_possible: AtomicBool,
    generation_credit_ambiguous: AtomicBool,
    /// Serializes every update of the frame counts above, so a checkpoint
    /// result reported by another connection is checked and applied as one
    /// step against this connection's commits. Held only for a few loads and
    /// stores, never across SQLite I/O.
    frames_lock: Mutex<()>,
    /// Bumped whenever the WAL was, or may have been, restarted or truncated
    /// since the last observation.
    wal_generation: AtomicU64,
    /// Bumped on every commit this connection observes.
    observed_commits: AtomicU64,
    page_size: u64,
    checkpoint_counter: WriteCounter,
    residual_counter: WriteCounter,
    owner: OnceLock<Arc<super::deferred_checkpoint::Request>>,
    lag_reported: AtomicBool,
    lag_warned: AtomicBool,
    checkpoint_stats: Arc<CheckpointStats>,
    #[cfg(any(test, feature = "test-support"))]
    inline_for_attribution_test: AtomicBool,
}

impl WalHookState {
    fn note_checkpoint_lag(&self) {
        let first = !self.lag_reported.swap(true, Ordering::Relaxed);
        if first {
            WAL_CHECKPOINT_LAG_EVENTS.fetch_add(1, Ordering::Relaxed);
        }
        let large = self.bytes_for_frames(self.outstanding_frames()) >= WAL_LAG_WARN_BYTES;
        if large && !self.lag_warned.swap(true, Ordering::Relaxed) {
            tracing::warn!(
                root_id = %self.checkpoint_counter.root_id(),
                log_frame_count = self.last_log_frames.load(Ordering::Relaxed),
                checkpointed_frame_count = self.last_checkpointed_frames.load(Ordering::Relaxed),
                "background WAL checkpoint is behind; no inline fallback will run"
            );
        } else if first && !large {
            crate::slog_debug!(
                "background WAL checkpoint lag: root={} log_frames={} checkpointed_frames={}; no inline fallback",
                self.checkpoint_counter.root_id(),
                self.last_log_frames.load(Ordering::Relaxed),
                self.last_checkpointed_frames.load(Ordering::Relaxed),
            );
        }
    }

    /// Record the frame count SQLite supplies to the WAL hook after a commit.
    ///
    /// A lower or equal count after a fully backfilled WAL proves that SQLite
    /// restarted the log, so the checkpoint baseline can be reset. Growth past
    /// the previous count is ambiguous: it can be either an append or a restart
    /// that already outgrew the old generation. Keep the old baseline in that
    /// case so attribution is conservative, and expose the omitted bytes as a
    /// named residual instead of opening the WAL-index to inspect its salt.
    fn observe_commit(&self, log_frames: i32) {
        let _frames = self.lock_frames();
        self.observed_commits.fetch_add(1, Ordering::Relaxed);
        let log_frames = log_frames.max(0);
        // Each commit lengthens the log, so one that leaves it no longer than
        // at the last request wrote to a log that started anew.
        if log_frames <= self.requested_at_frames.load(Ordering::Relaxed) {
            self.requested_at_frames.store(0, Ordering::Relaxed);
        }
        let previous = self.last_log_frames.swap(log_frames, Ordering::Relaxed);
        let restart_possible = self.restart_possible.swap(false, Ordering::Relaxed);
        if log_frames < previous || (restart_possible && log_frames <= previous) {
            self.last_checkpointed_frames.store(0, Ordering::Relaxed);
            self.wal_generation.fetch_add(1, Ordering::Relaxed);
        } else if restart_possible && log_frames > previous {
            self.generation_credit_ambiguous
                .store(true, Ordering::Relaxed);
            self.wal_generation.fetch_add(1, Ordering::Relaxed);
        } else if log_frames == previous {
            // A commit appends at least one frame, so an unchanged count means
            // the WAL restarted. The baseline is kept as before; the new
            // generation only stops older checkpoint results from applying.
            self.wal_generation.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn lock_frames(&self) -> std::sync::MutexGuard<'_, ()> {
        self.frames_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Note what this connection has observed of the WAL before another
    /// connection starts a checkpoint, so its result can later be matched to
    /// the WAL it measured.
    fn checkpoint_ticket(&self) -> CheckpointTicket {
        let _frames = self.lock_frames();
        CheckpointTicket {
            wal_generation: self.wal_generation.load(Ordering::Relaxed),
            observed_commits: self.observed_commits.load(Ordering::Relaxed),
        }
    }

    /// Record a checkpoint result measured on another connection. The result
    /// arrives after SQLite produced it, and this connection may have committed
    /// in between, so apply it only where it cannot make lag look smaller than
    /// it is. Returns whether the result was applied.
    ///
    /// - The WAL restarted, or may have, since the checkpoint started: the
    ///   result describes an older WAL, so drop it. Every commit observed
    ///   since then therefore grew the WAL.
    /// - Fewer frames than observed here: the frames observed beyond the
    ///   result were committed after it. If the result was fully backfilled,
    ///   one of those commits may have restarted the WAL (SQLite restarts a
    ///   fully backfilled WAL at the next commit when no reader pins it), so
    ///   drop it. If it was partly backfilled, SQLite cannot have restarted
    ///   the WAL, so those frames were appended and stay outstanding while the
    ///   checkpointed prefix is taken.
    /// - More frames than observed here, fully backfilled, and a commit
    ///   observed since: another connection wrote frames, so a commit here may
    ///   have followed the result and restarted the WAL; drop it.
    /// - Otherwise the result covers every frame observed here, so take it.
    fn record_shared_checkpoint(
        &self,
        ticket: CheckpointTicket,
        log_frames: i32,
        checkpointed_frames: i32,
    ) -> bool {
        if log_frames < 0 || checkpointed_frames < 0 {
            return false;
        }
        let _frames = self.lock_frames();
        if self.wal_generation.load(Ordering::Relaxed) != ticket.wal_generation {
            return false;
        }
        let fully_backfilled = checkpointed_frames >= log_frames;
        let observed_frames = self.last_log_frames.load(Ordering::Relaxed);
        if log_frames < observed_frames {
            if fully_backfilled {
                return false;
            }
            self.last_checkpointed_frames
                .fetch_max(checkpointed_frames, Ordering::Relaxed);
            return true;
        }
        let committed_since =
            self.observed_commits.load(Ordering::Relaxed) != ticket.observed_commits;
        if log_frames > observed_frames && fully_backfilled && committed_since {
            return false;
        }
        self.record_checkpoint_locked(log_frames, checkpointed_frames);
        true
    }

    /// Credit the movement reported by SQLite's checkpoint result triple.
    fn record_checkpoint(&self, log_frames: i32, checkpointed_frames: i32) -> u64 {
        let _frames = self.lock_frames();
        self.record_checkpoint_locked(log_frames, checkpointed_frames)
    }

    fn record_checkpoint_locked(&self, log_frames: i32, checkpointed_frames: i32) -> u64 {
        if log_frames < 0 || checkpointed_frames < 0 {
            return 0;
        }
        let previous = self.last_checkpointed_frames.load(Ordering::Relaxed).max(0);
        let baseline = if checkpointed_frames < previous {
            // nBackfill cannot decrease within one WAL generation, so this is
            // direct evidence that SQLite restarted the WAL.
            self.wal_generation.fetch_add(1, Ordering::Relaxed);
            0
        } else {
            previous
        };
        self.last_log_frames.store(log_frames, Ordering::Relaxed);
        self.last_checkpointed_frames
            .store(checkpointed_frames, Ordering::Relaxed);
        self.restart_possible.store(
            log_frames > 0 && checkpointed_frames >= log_frames,
            Ordering::Relaxed,
        );
        u64::try_from(checkpointed_frames.saturating_sub(baseline)).unwrap_or(0)
    }

    fn outstanding_frames(&self) -> u64 {
        let log_frames = self.last_log_frames.load(Ordering::Relaxed).max(0);
        let checkpointed_frames = self
            .last_checkpointed_frames
            .load(Ordering::Relaxed)
            .clamp(0, log_frames);
        u64::try_from(log_frames.saturating_sub(checkpointed_frames)).unwrap_or(0)
    }

    fn reset_after_truncate(&self) {
        let _frames = self.lock_frames();
        self.wal_generation.fetch_add(1, Ordering::Relaxed);
        self.last_log_frames.store(0, Ordering::Relaxed);
        self.last_checkpointed_frames.store(0, Ordering::Relaxed);
        self.restart_possible.store(false, Ordering::Relaxed);
    }

    fn note_residuals_before_close(&self, is_last_file_handle: bool) {
        let outstanding_frames = self.outstanding_frames();
        if is_last_file_handle && outstanding_frames > 0 {
            self.residual_counter.note_unmeasurable(
                CLOSE_CHECKPOINT_SEAM,
                CLOSE_CHECKPOINT_REASON,
                Some(self.bytes_for_frames(outstanding_frames)),
                Some(CLOSE_CHECKPOINT_ESTIMATE_BASIS),
            );
        }
        if self.generation_credit_ambiguous.load(Ordering::Relaxed) {
            self.residual_counter.note_unmeasurable(
                AMBIGUOUS_WAL_RESTART_SEAM,
                AMBIGUOUS_WAL_RESTART_REASON,
                None,
                None,
            );
        }
    }

    fn bytes_for_frames(&self, frames: u64) -> u64 {
        frames.saturating_mul(self.page_size)
    }

    /// Whether the log has grown enough to ask for a checkpoint now. Notes the
    /// request if so.
    ///
    /// SQLite starts the log anew only if everything in it is copied when the
    /// next commit comes. After a commit that falls into a running checkpoint
    /// the log stays past the threshold although nearly all of it is copied.
    /// So count the pages added since the last request, not the whole log:
    /// otherwise every further commit would ask for a checkpoint that flushes
    /// the drive twice to copy a few pages.
    fn take_checkpoint_request(&self) -> bool {
        let log_frames = self.last_log_frames.load(Ordering::Relaxed);
        let added = log_frames.saturating_sub(self.requested_at_frames.load(Ordering::Relaxed));
        let due = log_frames >= WAL_LAG_THRESHOLD_PAGES
            || added >= self.threshold_pages.load(Ordering::Relaxed);
        if due {
            self.requested_at_frames
                .store(log_frames, Ordering::Relaxed);
        }
        due
    }

    /// Whether this connection's last commit left the WAL at or past the
    /// threshold, with pages that it hasn't seen copied since.
    fn checkpoint_due_at_close(&self) -> bool {
        self.last_log_frames.load(Ordering::Relaxed) >= self.threshold_pages.load(Ordering::Relaxed)
            && self.outstanding_frames() > 0
    }
}

unsafe extern "C" fn tracked_wal_hook(
    context: *mut c_void,
    _db: *mut rusqlite::ffi::sqlite3,
    _database_name: *const c_char,
    frame_count: c_int,
) -> c_int {
    let state = unsafe { &*(context.cast::<WalHookState>()) };
    state.observe_commit(frame_count);
    WAL_HIGH_WATER_FRAMES.fetch_max(frame_count.max(0) as u64, Ordering::Relaxed);
    let threshold = state.threshold_pages.load(Ordering::Relaxed);
    if threshold <= 0 || frame_count < threshold {
        return rusqlite::ffi::SQLITE_OK;
    }
    #[cfg(any(test, feature = "test-support"))]
    if state.inline_for_attribution_test.load(Ordering::Relaxed) {
        return unsafe { inline_checkpoint_for_attribution_test(state, _db, _database_name) };
    }
    if frame_count >= WAL_LAG_THRESHOLD_PAGES {
        state.note_checkpoint_lag();
    }
    if let Some(owner) = state.owner.get() {
        if state.take_checkpoint_request() {
            owner.schedule();
        }
    }
    rusqlite::ffi::SQLITE_OK
}

// Retain the old SQLite-default behavior only for byte-attribution parity
// fixtures. Production hooks never call sqlite3_wal_checkpoint_v2.
#[cfg(any(test, feature = "test-support"))]
unsafe fn inline_checkpoint_for_attribution_test(
    state: &WalHookState,
    db: *mut rusqlite::ffi::sqlite3,
    database_name: *const c_char,
) -> c_int {
    let started = std::time::Instant::now();
    let mut log_frames = 0;
    let mut checkpointed_frames = 0;
    // This is the same threshold check and PASSIVE checkpoint used by SQLite's
    // sqlite3WalDefaultHook. The custom hook only adds byte attribution.
    let result = unsafe {
        rusqlite::ffi::sqlite3_wal_checkpoint_v2(
            db,
            database_name,
            rusqlite::ffi::SQLITE_CHECKPOINT_PASSIVE,
            &mut log_frames,
            &mut checkpointed_frames,
        )
    };
    if result == rusqlite::ffi::SQLITE_OK {
        let frames = state.record_checkpoint(log_frames, checkpointed_frames);
        state
            .checkpoint_counter
            .credit(0, state.bytes_for_frames(frames));
    }
    INLINE_CHECKPOINT_TIME.with(|total| total.set(total.get() + started.elapsed()));
    INLINE_CHECKPOINTS.with(|count| count.set(count.get() + 1));
    // SQLite's built-in autocheckpoint hook deliberately does not fail the
    // already-committed transaction when a PASSIVE checkpoint is busy.
    rusqlite::ffi::SQLITE_OK
}

thread_local! {
    /// Time this thread spent in WAL checkpoints run inside its own commits.
    static INLINE_CHECKPOINT_TIME: std::cell::Cell<std::time::Duration> =
        const { std::cell::Cell::new(std::time::Duration::ZERO) };
    /// WAL checkpoints run inside this thread's own commits.
    static INLINE_CHECKPOINTS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// WAL checkpoints that ran inside this thread's own commits so far.
#[cfg(any(test, feature = "test-support"))]
pub fn inline_checkpoints_on_this_thread() -> u64 {
    INLINE_CHECKPOINTS.with(std::cell::Cell::get)
}

/// Total time this thread has spent in WAL checkpoints that ran inside its
/// own commits. Callers difference two readings to split a commit's time.
pub fn inline_checkpoint_time_on_this_thread() -> std::time::Duration {
    INLINE_CHECKPOINT_TIME.with(std::cell::Cell::get)
}

/// A `rusqlite::Connection` whose lifetime contributes to the process-wide
/// health census. It dereferences to `Connection`, keeping existing query APIs
/// and transaction helpers unchanged while making close accounting automatic.
#[derive(Debug)]
pub struct TrackedConnection {
    connection: Option<Connection>,
    store: SqliteStore,
    write_counter: WriteCounter,
    page_size: u64,
    wal_hook: Arc<WalHookState>,
    background_close: AtomicBool,
    compression_fold_revision: u64,
    pub(super) bash_task_retention_cursor: Option<super::bash_tasks::TerminalPruneCursor>,
    /// Key this connection is filed under in [`crate::db::file_identity`],
    /// resolved at open time because the database file may be gone by close.
    /// `None` for connections with no file of their own, such as in-memory ones.
    file_identity_key: Option<PathBuf>,
}

pub(super) fn production_write_gate(path: &Path) -> rusqlite::Result<()> {
    crate::production_storage::refuse_write(path).map_err(|error| {
        rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_READONLY),
            Some(error.to_string()),
        )
    })
}

/// Windows refuses an ordinary path of `MAX_PATH` (260 UTF-16 units, the
/// terminating NUL included) or more. SQLite opens every sidecar file by
/// appending to the database path: `-journal`, `-wal`, `-shm`, and up to the
/// 12-character super-journal suffix `-mjXXXXXXXXX`. A database whose own path
/// still fits can therefore open and then fail its first write with
/// `SQLITE_CANTOPEN` ("unable to open database file") once the journal name
/// passes the limit. Callgraph stores of standing subtrees hit this: both the
/// directory and the file name carry the 64-character standing key.
///
/// Paths too long to keep that 12-character headroom, and that can be made
/// into an absolute drive or UNC path, are spelled in the
/// `\\?\` form instead, which Windows accepts up to 32,767 units and SQLite
/// passes through unchanged, so its sidecar names inherit the prefix. The
/// threshold equals the one Rust's `std::fs` uses before it switches to the
/// same form. Shorter paths, non-Windows paths, and paths already in a
/// device or `\\?\` form are returned as they are, so how every other
/// database is named does not change.
pub(crate) fn sqlite_open_path(path: &Path) -> std::borrow::Cow<'_, Path> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        const MAX_PATH: usize = 260;
        const LONGEST_SQLITE_SUFFIX: usize = 12;
        let units = path.as_os_str().encode_wide().count();
        if units + LONGEST_SQLITE_SUFFIX < MAX_PATH {
            return std::borrow::Cow::Borrowed(path);
        }
        let Some(text) = path.to_str() else {
            return std::borrow::Cow::Borrowed(path);
        };
        if text.starts_with(r"\\?\") || text.starts_with(r"\\.\") {
            return std::borrow::Cow::Borrowed(path);
        }
        // `absolute` turns `/` into `\` and resolves `.` and `..`, which a
        // `\\?\` path must not contain because Windows reads it literally.
        let Some(absolute) = std::path::absolute(path)
            .ok()
            .and_then(|absolute| absolute.to_str().map(str::to_owned))
        else {
            return std::borrow::Cow::Borrowed(path);
        };
        if let Some(share) = absolute.strip_prefix(r"\\") {
            return std::borrow::Cow::Owned(PathBuf::from(format!(r"\\?\UNC\{share}")));
        }
        let bytes = absolute.as_bytes();
        if bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && &bytes[1..3] == br":\" {
            return std::borrow::Cow::Owned(PathBuf::from(format!(r"\\?\{absolute}")));
        }
        std::borrow::Cow::Borrowed(path)
    }
    #[cfg(not(windows))]
    std::borrow::Cow::Borrowed(path)
}

impl TrackedConnection {
    /// The store this connection was opened for.
    pub fn store(&self) -> SqliteStore {
        self.store
    }

    /// Keep this connection from changing a file that SQLite called damaged,
    /// by a statement or by the checkpoint that closing it would run.
    pub(crate) fn stop_writes(&self) {
        self.background_close.store(false, Ordering::Relaxed);
        for result in [
            self.pragma_update(None, "query_only", true),
            self.set_db_config(
                rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
                true,
            )
            .map(|_| ()),
        ] {
            if let Err(error) = result {
                tracing::warn!(error = %error, "could not close a damaged database to writes");
            }
        }
    }

    pub(super) fn compression_fold_revision(&self) -> u64 {
        self.compression_fold_revision
    }

    // SQLite's data_version only sees commits made by other connections.
    pub(super) fn note_compression_folds(&mut self, folded: usize) {
        if folded != 0 {
            self.compression_fold_revision = self.compression_fold_revision.wrapping_add(1);
        }
    }

    pub fn open(path: &Path, store: SqliteStore) -> rusqlite::Result<Self> {
        Self::open_attributed(path, store, path.display().to_string())
    }

    pub fn open_attributed(
        path: &Path,
        store: SqliteStore,
        root_id: impl Into<String>,
    ) -> rusqlite::Result<Self> {
        Self::open_path_attributed(path, OpenFlags::default(), store, root_id)
    }

    pub fn open_with_flags(
        path: &str,
        flags: OpenFlags,
        store: SqliteStore,
    ) -> rusqlite::Result<Self> {
        if !(flags.contains(OpenFlags::SQLITE_OPEN_URI) && path.starts_with("file:")) {
            return Self::open_path_with_flags(Path::new(path), flags, store);
        }
        if !flags.contains(OpenFlags::SQLITE_OPEN_READ_ONLY) {
            production_write_gate(Path::new(path))?;
        }
        let _guard = crate::db::file_identity::filesystem_guard();
        crate::private_storage::prepare_sqlite(Path::new(path), flags)?;
        // A `file:` URI is already in SQLite's URI syntax, so it is passed
        // through rather than treated as a filesystem path. The caller that
        // builds the URI must spell long paths itself (see the callgraph
        // store's `sqlite_readonly_uri`).
        let connection = rusqlite::Connection::open_with_flags(Path::new(path), flags)?;
        Self::from_connection_attributed(connection, store, path.to_owned())
    }

    pub fn open_path_with_flags(
        path: &Path,
        flags: OpenFlags,
        store: SqliteStore,
    ) -> rusqlite::Result<Self> {
        Self::open_path_attributed(path, flags, store, path.display().to_string())
    }

    fn open_path_attributed(
        path: &Path,
        flags: OpenFlags,
        store: SqliteStore,
        root_id: impl Into<String>,
    ) -> rusqlite::Result<Self> {
        if !flags.contains(OpenFlags::SQLITE_OPEN_READ_ONLY) {
            production_write_gate(path)?;
        }
        let _guard = crate::db::file_identity::filesystem_guard();
        if store == SqliteStore::AftDb
            && !flags.contains(OpenFlags::SQLITE_OPEN_MEMORY)
            && !path.as_os_str().is_empty()
            && path != Path::new(":memory:")
        {
            super::damage::before_open(path)?;
        }
        crate::private_storage::prepare_sqlite(path, flags)?;
        let connection = rusqlite::Connection::open_with_flags(&sqlite_open_path(path), flags)?;
        Self::from_connection_attributed(connection, store, root_id)
    }

    pub fn open_in_memory(store: SqliteStore) -> rusqlite::Result<Self> {
        Self::from_connection_attributed(Connection::open_in_memory()?, store, "<memory>")
    }

    pub fn from_connection(connection: Connection, store: SqliteStore) -> rusqlite::Result<Self> {
        Self::from_connection_attributed(connection, store, "<unknown>")
    }

    pub fn from_connection_attributed(
        mut connection: Connection,
        store: SqliteStore,
        root_id: impl Into<String>,
    ) -> rusqlite::Result<Self> {
        super::damage::watch();
        let protected = connection.path().is_some_and(|path| {
            !path.is_empty() && crate::production_storage::protected(Path::new(path))
        });
        if protected {
            connection.pragma_update(None, "query_only", true)?;
        }
        // Register before the first PRAGMA: it can enter WAL recovery and fault
        // on a truncated shared-memory mapping before later registration runs.
        let file_identity_key = connection
            .path()
            .filter(|path| !path.is_empty() && *path != ":memory:")
            .map(|path| crate::db::file_identity::note_open(Path::new(path), store.label()));
        let page_size = connection
            .pragma_query_value(None, "page_size", |row| read_u64(row, 0))
            .unwrap_or(4096);
        let root_id = root_id.into();
        let write_counter = crate::write_ledger::register(
            store.write_domain().unwrap_or(WriteDomain::Other),
            root_id.clone(),
        );
        if store.write_domain().is_none() {
            write_counter.note_seam_label(store.label());
        }
        let checkpoint_counter = crate::write_ledger::register(
            store.checkpoint_domain().unwrap_or(WriteDomain::Other),
            root_id.clone(),
        );
        let residual_counter = crate::write_ledger::register(WriteDomain::Other, root_id);
        // This PRAGMA removes SQLite's default commit-time checkpoint hook.
        // Install our observation-only hook afterward; reversing the order
        // would silently remove attribution and background scheduling.
        connection.pragma_update(None, "wal_autocheckpoint", 0)?;
        connection.pragma_update(
            None,
            "journal_size_limit",
            32 + i64::from(WAL_LAG_THRESHOLD_PAGES) * (page_size as i64 + 24),
        )?;
        let wal_hook = Arc::new(WalHookState {
            threshold_pages: AtomicI32::new(DEFAULT_WAL_AUTOCHECKPOINT_PAGES as i32),
            requested_at_frames: AtomicI32::new(0),
            last_log_frames: AtomicI32::new(0),
            last_checkpointed_frames: AtomicI32::new(0),
            restart_possible: AtomicBool::new(false),
            generation_credit_ambiguous: AtomicBool::new(false),
            frames_lock: Mutex::new(()),
            wal_generation: AtomicU64::new(0),
            observed_commits: AtomicU64::new(0),
            page_size,
            checkpoint_counter,
            residual_counter,
            owner: OnceLock::new(),
            lag_reported: AtomicBool::new(false),
            lag_warned: AtomicBool::new(false),
            checkpoint_stats: Arc::new(CheckpointStats {
                attempts: AtomicU64::new(0),
                mutex_hold_ns: AtomicU64::new(0),
            }),
            #[cfg(any(test, feature = "test-support"))]
            inline_for_attribution_test: AtomicBool::new(false),
        });
        let context = std::ptr::from_ref(wal_hook.as_ref())
            .cast_mut()
            .cast::<c_void>();
        unsafe {
            rusqlite::ffi::sqlite3_wal_hook(connection.handle(), Some(tracked_wal_hook), context);
        }
        if store == SqliteStore::AftDb {
            // A guard on the shared connection that is held too long reports
            // how much of the hold was SQL; this hook feeds it the statements.
            connection.trace_v2(
                rusqlite::trace::TraceEventCodes::SQLITE_TRACE_PROFILE,
                Some(|event: rusqlite::trace::TraceEvent<'_>| {
                    if let rusqlite::trace::TraceEvent::Profile(statement, elapsed) = event {
                        super::connection_mutex::note_statement(elapsed, || {
                            super::connection_mutex::sql_excerpt(&statement.sql())
                        });
                    }
                }),
            )?;
        }
        register_open(store);
        let tracked = Self {
            connection: Some(connection),
            store,
            write_counter,
            page_size,
            wal_hook,
            background_close: AtomicBool::new(false),
            compression_fold_revision: 0,
            bash_task_retention_cursor: None,
            file_identity_key,
        };
        #[cfg(target_os = "macos")]
        if !protected && tracked.path() != Some("") && !tracked.is_readonly(rusqlite::MAIN_DB)? {
            // macOS fsync can leave data in the drive cache. Request F_FULLFSYNC
            // at checkpoints without changing the commit sync policy.
            tracked.pragma_update(None, "checkpoint_fullfsync", true)?;
        }
        tracked.reset_write_page_sample();
        Ok(tracked)
    }

    fn cache_write_pages(&self, reset: bool) -> u64 {
        let Some(connection) = self.connection.as_ref() else {
            return 0;
        };
        let mut current = 0;
        let mut highwater = 0;
        // SQLite serializes db-status access with the connection mutex. This is
        // sampled only by the connection owner at maintenance boundaries/close.
        let result = unsafe {
            rusqlite::ffi::sqlite3_db_status(
                connection.handle(),
                rusqlite::ffi::SQLITE_DBSTATUS_CACHE_WRITE,
                &mut current,
                &mut highwater,
                i32::from(reset),
            )
        };
        if result == rusqlite::ffi::SQLITE_OK {
            u64::try_from(current).unwrap_or(0)
        } else {
            0
        }
    }

    fn reset_write_page_sample(&self) {
        let _ = self.cache_write_pages(true);
    }

    pub fn sample_write_pages(&self) -> u64 {
        self.sample_write_pages_as(self.write_counter.domain())
    }

    pub fn sample_write_pages_as(&self, domain: WriteDomain) -> u64 {
        let bytes = self.cache_write_pages(true).saturating_mul(self.page_size);
        crate::write_ledger::register(domain, self.write_counter.root_id()).credit(0, bytes);
        bytes
    }

    /// Set the threshold for requesting a background PASSIVE checkpoint.
    /// SQLite's own autocheckpoint remains disabled on this connection.
    pub fn set_wal_autocheckpoint(&self, pages: i64) -> rusqlite::Result<()> {
        let pages = i32::try_from(pages).map_err(|_| {
            rusqlite::Error::InvalidParameterName(format!(
                "wal_autocheckpoint pages out of range: {pages}"
            ))
        })?;
        if pages <= 0 {
            return Err(rusqlite::Error::InvalidParameterName(format!(
                "wal_autocheckpoint pages must be positive: {pages}"
            )));
        }
        self.wal_hook
            .threshold_pages
            .store(pages, Ordering::Relaxed);
        Ok(())
    }

    pub fn wal_autocheckpoint_pages(&self) -> i64 {
        i64::from(self.wal_hook.threshold_pages.load(Ordering::Relaxed))
    }

    /// Keep the connection alive until its final checkpoint and close happen
    /// on the maintenance thread. Used by request-local SQLite owners.
    pub fn close_in_background(&self) {
        if !self.is_readonly("main").unwrap_or(true) {
            self.background_close.store(true, Ordering::Relaxed);
        }
    }

    pub(crate) fn set_checkpoint_owner(&self, work: Box<dyn Fn() -> bool + Send + Sync>) {
        if self.is_readonly("main").unwrap_or(true) {
            return;
        }
        let Some(path) = self
            .path()
            .filter(|path| !path.is_empty() && *path != ":memory:")
        else {
            return;
        };
        let request = super::deferred_checkpoint::owner(Path::new(path), work);
        if self.wal_hook.owner.set(request).is_ok() {
            self.close_in_background();
            // Schema initialization may have crossed the threshold before the
            // owner was installed. Do not require another commit to drain it.
            if self.wal_hook.take_checkpoint_request() {
                self.wal_hook.owner.get().unwrap().schedule();
            }
        }
    }

    #[rustfmt::skip]
    test_support_visibility! {
pub(crate) fn checkpoint_stats(&self) -> Arc<CheckpointStats> {
        Arc::clone(&self.wal_hook.checkpoint_stats)
    }
}

    /// Report a checkpoint that ran on another connection to the same WAL back
    /// to this connection's hook state. Shared aft.db checkpoints run on a
    /// short-lived connection, so without this the resident connection never
    /// learns how far the WAL was backfilled: its lag warning would print
    /// `checkpointed_frames=0` and treat every frame in the WAL as outstanding,
    /// even right after a checkpoint that copied all of them. The bytes were
    /// already credited by the connection that ran the checkpoint, so this only
    /// moves the frame baseline and credits nothing.
    ///
    /// Call [`CheckpointFeedback::begin`] before the checkpoint's I/O and
    /// [`CheckpointFeedback::finish`] with its result. This connection keeps
    /// committing meanwhile, so `finish` applies the result only to the WAL it
    /// measured; see `WalHookState::record_shared_checkpoint`.
    pub(crate) fn checkpoint_feedback(&self) -> CheckpointFeedback {
        CheckpointFeedback {
            state: Arc::downgrade(&self.wal_hook),
        }
    }

    /// Return false while a reader pins the WAL or SQLite cannot checkpoint.
    /// Retrying from the worker also drains a backlog when no new calls arrive.
    pub(crate) fn checkpoint_in_background(&self) -> bool {
        let domain = self.store.checkpoint_domain().unwrap_or(WriteDomain::Other);
        match self.checkpoint_wal_as(WalCheckpointMode::Passive, domain) {
            Ok(result) if result.busy == 0 && result.checkpointed_frames >= result.log_frames => {
                self.wal_hook.lag_reported.store(false, Ordering::Relaxed);
                self.wal_hook.lag_warned.store(false, Ordering::Relaxed);
                true
            }
            _ => {
                self.wal_hook.note_checkpoint_lag();
                false
            }
        }
    }

    #[cfg(test)]
    fn enable_inline_checkpoint_for_attribution_test(&self) {
        self.wal_hook
            .inline_for_attribution_test
            .store(true, Ordering::Relaxed);
    }

    fn query_wal_checkpoint(
        &self,
        mode: WalCheckpointMode,
    ) -> rusqlite::Result<WalCheckpointResult> {
        let result = self
            .connection
            .as_ref()
            .expect("tracked SQLite connection accessed after drop")
            .query_row(mode.pragma_sql(), [], |row| {
                Ok(WalCheckpointResult {
                    busy: row.get(0)?,
                    log_frames: row.get(1)?,
                    checkpointed_frames: row.get(2)?,
                })
            })?;
        Ok(result)
    }

    fn credit_checkpoint_result_as(&self, result: WalCheckpointResult, domain: WriteDomain) -> u64 {
        let frames = self.wal_hook.record_checkpoint(
            i32::try_from(result.log_frames).unwrap_or(-1),
            i32::try_from(result.checkpointed_frames).unwrap_or(-1),
        );
        let bytes = self.wal_hook.bytes_for_frames(frames);
        crate::write_ledger::register(domain, self.write_counter.root_id()).credit(0, bytes);
        bytes
    }

    fn checkpoint_outstanding_frames(&self) -> u64 {
        self.wal_hook.outstanding_frames()
    }

    /// Run an explicit WAL checkpoint and credit only frames newly copied into
    /// the main database. SQLite zeros the returned counts after a successful
    /// TRUNCATE, so that mode snapshots the outstanding count already observed
    /// from WAL-hook commits and earlier checkpoint result triples.
    pub fn checkpoint_wal_as(
        &self,
        mode: WalCheckpointMode,
        domain: WriteDomain,
    ) -> rusqlite::Result<WalCheckpointResult> {
        #[cfg(any(test, feature = "test-support"))]
        if let Some(path) = self.path() {
            super::deferred_checkpoint::test_hooks::note_checkpoint(Path::new(path));
        }
        if mode == WalCheckpointMode::Truncate {
            let outstanding = self.checkpoint_outstanding_frames();
            let result = self.query_wal_checkpoint(WalCheckpointMode::Truncate)?;
            if result.busy == 0 {
                crate::write_ledger::register(domain, self.write_counter.root_id())
                    .credit(0, self.wal_hook.bytes_for_frames(outstanding));
                self.wal_hook.reset_after_truncate();
            } else {
                self.credit_checkpoint_result_as(result, domain);
            }
            Ok(result)
        } else {
            let result = self.query_wal_checkpoint(mode)?;
            self.credit_checkpoint_result_as(result, domain);
            Ok(result)
        }
    }
}

impl Deref for TrackedConnection {
    type Target = Connection;

    fn deref(&self) -> &Self::Target {
        self.connection
            .as_ref()
            .expect("tracked SQLite connection accessed after drop")
    }
}

impl DerefMut for TrackedConnection {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.connection
            .as_mut()
            .expect("tracked SQLite connection accessed after drop")
    }
}

impl Drop for TrackedConnection {
    fn drop(&mut self) {
        #[cfg(test)]
        super::retention_page_tests::note_closing(self.connection.as_ref());
        if self.background_close.load(Ordering::Relaxed) && self.connection.is_some() {
            // Move the original SQLite handle and its hook state together. No
            // path is reopened, and the hook allocation outlives the handle.
            let closing = Self {
                connection: self.connection.take(),
                store: self.store,
                write_counter: self.write_counter.clone(),
                page_size: self.page_size,
                wal_hook: Arc::clone(&self.wal_hook),
                background_close: AtomicBool::new(false),
                compression_fold_revision: self.compression_fold_revision,
                bash_task_retention_cursor: self.bash_task_retention_cursor,
                file_identity_key: self.file_identity_key.take(),
            };
            super::deferred_checkpoint::close(move || {
                #[cfg(any(test, feature = "test-support"))]
                let path = closing.path().map(PathBuf::from);
                // Below the threshold, the next checkpoint or the last
                // connection's close copies these pages together with others.
                // A checkpoint for each short connection would flush the drive
                // twice for a few pages.
                if closing.wal_hook.checkpoint_due_at_close() {
                    closing.checkpoint_in_background();
                }
                drop(closing);
                #[cfg(any(test, feature = "test-support"))]
                if let Some(path) = path {
                    super::deferred_checkpoint::test_hooks::note_finished(&path);
                }
            });
            return;
        }
        self.sample_write_pages();
        // SQLite may run a checkpoint as the last handle closes, but there is no
        // connection API that reports its result afterward. Reopening any member
        // of the file set to infer it would release this process's advisory locks,
        // so those bytes intentionally remain in the ledger's residual.
        let is_last_file_handle = self
            .file_identity_key
            .as_deref()
            .is_some_and(|key| crate::db::file_identity::registered_connections_for_key(key) == 1);
        self.wal_hook
            .note_residuals_before_close(is_last_file_handle);
        // Drop the SQLite handle before decrementing so the counter never says
        // closed while rusqlite still owns the descriptor and page cache.
        drop(self.connection.take());
        if let Some(key) = self.file_identity_key.take() {
            crate::db::file_identity::note_close(&key, self.store.label());
        }
        register_close(self.store);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn observability_checkpoint_lag_logs_small_as_debug_and_large_as_warn() {
        let conn = TrackedConnection::open_in_memory(SqliteStore::CallgraphGeneration).unwrap();
        let state = &conn.wal_hook;
        state.last_log_frames.store(85, Ordering::Relaxed);
        let (_, small) = crate::logging::capture_log_lines(|| state.note_checkpoint_lag());
        assert_eq!(small.len(), 1, "{small:?}");
        assert!(small[0].starts_with("DEBUG "), "{small:?}");
        assert!(small[0].contains("log_frames=85 checkpointed_frames=0"));

        assert_eq!(state.page_size, 4096);
        state.last_log_frames.store(8192 + 100, Ordering::Relaxed);
        state.last_checkpointed_frames.store(100, Ordering::Relaxed);
        let (_, large) = crate::logging::capture_log_lines(|| state.note_checkpoint_lag());
        assert_eq!(large.len(), 1, "{large:?}");
        assert!(large[0].starts_with("WARN "), "{large:?}");
    }

    /// Windows refuses ordinary paths of 260 characters or more, and SQLite
    /// opens each sidecar by appending to the database path. Through a
    /// tracked connection, a database whose own path fits but whose
    /// `-journal` does not, and one whose own path is already too long, must
    /// both take writes in rollback and WAL mode and reopen read-only.
    #[cfg(windows)]
    #[test]
    fn tracked_connections_open_databases_past_the_windows_path_limit() {
        let dir = tempfile::tempdir().unwrap();
        let mut nested = std::path::absolute(dir.path()).unwrap();
        while nested.as_os_str().len() < 200 {
            nested = nested.join("0123456789abcdef0123456789");
        }
        std::fs::create_dir_all(&nested).unwrap();
        for (length, mode) in [(255, "DELETE"), (255, "WAL"), (300, "DELETE"), (300, "WAL")] {
            let stem = length - nested.as_os_str().len() - 1 - ".sqlite".len() - mode.len();
            let database = nested.join(format!("{mode}{}.sqlite", "x".repeat(stem)));
            assert_eq!(database.as_os_str().len(), length);
            let writer = TrackedConnection::open(&database, SqliteStore::CallgraphGeneration)
                .unwrap_or_else(|error| panic!("{mode} open at {length}: {error}"));
            writer.pragma_update(None, "journal_mode", mode).unwrap();
            writer
                .execute_batch("CREATE TABLE t(x); INSERT INTO t VALUES (1);")
                .unwrap_or_else(|error| panic!("{mode} write at {length}: {error}"));
            let reader = TrackedConnection::open_path_with_flags(
                &database,
                OpenFlags::SQLITE_OPEN_READ_ONLY,
                SqliteStore::CallgraphGeneration,
            )
            .unwrap_or_else(|error| panic!("{mode} read-only open at {length}: {error}"));
            let rows: i64 = reader
                .query_row("SELECT count(*) FROM t", [], |row| row.get(0))
                .unwrap_or_else(|error| panic!("{mode} read at {length}: {error}"));
            assert_eq!(rows, 1);
            drop((reader, writer));
        }
    }

    /// Paths with room for SQLite's longest sidecar suffix reach SQLite as
    /// they were given, so ordinary databases keep their names everywhere.
    #[test]
    fn sqlite_open_path_leaves_ordinary_paths_unchanged() {
        let path = Path::new("storage/callgraph/0123456789abcdef/graph.sqlite");
        assert_eq!(sqlite_open_path(path), path);
        let long = PathBuf::from("x".repeat(400));
        #[cfg(not(windows))]
        assert_eq!(sqlite_open_path(&long), long.as_path());
        #[cfg(windows)]
        assert!(sqlite_open_path(&long)
            .to_string_lossy()
            .starts_with(r"\\?\"));
    }

    fn store_count(snapshot: &SqliteConnectionSnapshot, store: SqliteStore) -> u64 {
        snapshot
            .open_by_store
            .iter()
            .find(|row| row.store == store.label())
            .expect("every store has a snapshot row")
            .count
    }

    #[test]
    fn tracked_connection_counts_open_and_close_at_each_seam() {
        use super::thread_counts::open_on_this_thread;
        let baseline_aft = open_on_this_thread(SqliteStore::AftDb);
        let baseline_callgraph = open_on_this_thread(SqliteStore::CallgraphGeneration);
        let dir = tempfile::tempdir().expect("tempdir");
        let aft = TrackedConnection::open(&dir.path().join("aft.db"), SqliteStore::AftDb)
            .expect("open aft db");
        let callgraph = TrackedConnection::open(
            &dir.path().join("graph.sqlite"),
            SqliteStore::CallgraphGeneration,
        )
        .expect("open callgraph");
        assert_eq!(open_on_this_thread(SqliteStore::AftDb), baseline_aft + 1);
        assert_eq!(
            open_on_this_thread(SqliteStore::CallgraphGeneration),
            baseline_callgraph + 1
        );
        // The process-wide snapshot must at least contain this thread's opens;
        // it may also contain other tests' connections, so only a lower bound
        // is a stable assertion here.
        let snapshot = connection_snapshot();
        assert!(store_count(&snapshot, SqliteStore::AftDb) >= 1);
        assert!(store_count(&snapshot, SqliteStore::CallgraphGeneration) >= 1);
        assert!(snapshot.open_connections >= 2);

        drop(aft);
        assert_eq!(open_on_this_thread(SqliteStore::AftDb), baseline_aft);
        assert_eq!(
            open_on_this_thread(SqliteStore::CallgraphGeneration),
            baseline_callgraph + 1
        );

        drop(callgraph);
        assert_eq!(open_on_this_thread(SqliteStore::AftDb), baseline_aft);
        assert_eq!(
            open_on_this_thread(SqliteStore::CallgraphGeneration),
            baseline_callgraph
        );
    }

    #[test]
    fn callgraph_refresh_credits_physical_pages_in_wal_frame_order_of_magnitude() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("callgraph.sqlite");
        let root = format!("/callgraph-ledger/{}", std::process::id());
        let conn = TrackedConnection::open_attributed(
            &path,
            SqliteStore::CallgraphGeneration,
            root.clone(),
        )
        .unwrap();
        conn.pragma_update(None, "journal_mode", "WAL").unwrap();
        conn.execute_batch("CREATE TABLE nodes(id INTEGER PRIMARY KEY, payload BLOB);")
            .unwrap();
        conn.sample_write_pages();
        let tx = conn.unchecked_transaction().unwrap();
        for id in 0..128_i64 {
            tx.execute(
                "INSERT INTO nodes(id, payload) VALUES (?1, zeroblob(1024))",
                [id],
            )
            .unwrap();
        }
        tx.commit().unwrap();
        let physical = conn.sample_write_pages();
        assert_eq!(
            conn.sample_write_pages(),
            0,
            "an idle follow-up sample must not recount prior page writes"
        );
        let page_size: u64 = conn
            .pragma_query_value(None, "page_size", |row| read_u64(row, 0))
            .unwrap();
        let mut wal = path.as_os_str().to_owned();
        wal.push("-wal");
        let wal_bytes = std::fs::metadata(std::path::PathBuf::from(wal))
            .unwrap()
            .len();
        let frames = wal_bytes.saturating_sub(32) / (page_size + 24);
        assert!(physical > 0, "callgraph refresh must credit physical bytes");
        assert!(frames > 0, "fixture must retain WAL frames");
        let credited_pages = physical / page_size;
        assert!(
            credited_pages.saturating_mul(4) >= frames
                && credited_pages <= frames.saturating_mul(4),
            "credited pages={credited_pages}, WAL frames={frames}"
        );
        let credited = crate::write_ledger::pending_for_test(
            crate::write_ledger::Domain::CallgraphRefresh,
            &root,
        )
        .1;
        let other =
            crate::write_ledger::pending_for_test(crate::write_ledger::Domain::Other, &root).1;
        let labels =
            crate::write_ledger::seam_labels_for_test(crate::write_ledger::Domain::Other, &root);
        assert!(
            credited >= physical,
            "CallgraphRefresh credited={credited}, expected at least {physical}; Other credited={other}, labels={labels:?}"
        );
    }

    fn wal_path(path: &Path) -> std::path::PathBuf {
        let mut wal = path.as_os_str().to_owned();
        wal.push("-wal");
        wal.into()
    }

    #[derive(Debug, PartialEq, Eq)]
    struct WalWorkloadMetrics {
        checkpoints: u64,
        wal_high_water: u64,
        cache_write_bytes: u64,
        backfill_bytes: u64,
    }

    fn shm_checkpoint_state(path: &Path) -> (u32, u32) {
        // Reading mxFrame/nBackfill from the WAL-index is observational. Using
        // PRAGMA wal_checkpoint(PASSIVE) here would itself move the quantity the
        // parity test is intended to measure.
        let mut shm = path.as_os_str().to_owned();
        shm.push("-shm");
        let bytes = std::fs::read(std::path::PathBuf::from(shm)).unwrap();
        let mx_frame = u32::from_ne_bytes(bytes[16..20].try_into().unwrap());
        let duplicate_mx_frame = u32::from_ne_bytes(bytes[64..68].try_into().unwrap());
        assert_eq!(mx_frame, duplicate_mx_frame, "unstable WAL-index header");
        let backfilled = u32::from_ne_bytes(bytes[96..100].try_into().unwrap());
        (mx_frame, backfilled)
    }

    fn raw_cache_write_bytes(connection: &Connection, page_size: u64, reset: bool) -> u64 {
        let mut current = 0;
        let mut highwater = 0;
        let result = unsafe {
            rusqlite::ffi::sqlite3_db_status(
                connection.handle(),
                rusqlite::ffi::SQLITE_DBSTATUS_CACHE_WRITE,
                &mut current,
                &mut highwater,
                i32::from(reset),
            )
        };
        assert_eq!(result, rusqlite::ffi::SQLITE_OK);
        u64::try_from(current).unwrap().saturating_mul(page_size)
    }

    fn run_fixed_wal_workload(connection: &Connection, path: &Path) -> (u64, u64, u64) {
        let mut checkpoints = 0_u64;
        let mut wal_high_water = 0_u64;
        let mut backfilled_frames = 0_u64;
        for batch in 0..12_i64 {
            let tx = connection.unchecked_transaction().unwrap();
            for offset in 0..3_i64 {
                tx.execute(
                    "INSERT INTO payloads(id, payload) VALUES (?1, zeroblob(3500))",
                    [batch * 3 + offset],
                )
                .unwrap();
            }
            tx.commit().unwrap();
            wal_high_water = wal_high_water.max(std::fs::metadata(wal_path(path)).unwrap().len());
            let (log_frames, checkpointed_frames) = shm_checkpoint_state(path);
            if log_frames > 0 && checkpointed_frames == log_frames {
                checkpoints += 1;
                backfilled_frames = backfilled_frames.saturating_add(u64::from(log_frames));
            }
        }
        (checkpoints, wal_high_water, backfilled_frames)
    }

    #[test]
    fn tool_commits_never_checkpoint_even_when_background_is_behind() {
        use super::super::deferred_checkpoint::{self, test_hooks};
        use std::time::Duration;

        for store in [SqliteStore::InspectScopeCache, SqliteStore::BreakerFile] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("tool.sqlite");
            let conn = TrackedConnection::open(&path, store).unwrap();
            conn.execute_batch(
                "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;
                CREATE TABLE payloads(payload BLOB)",
            )
            .unwrap();
            conn.checkpoint_wal_as(WalCheckpointMode::Truncate, WriteDomain::AftDb)
                .unwrap();
            let main_size = std::fs::metadata(&path).unwrap().len();
            let pool = Arc::new(crate::db::DbMutex::new(conn));
            deferred_checkpoint::register(&pool);
            let finished = test_hooks::finished(&path);
            let inline = inline_checkpoints_on_this_thread();
            // Holding the owner simulates a stalled worker. This crosses both
            // SQLite's default threshold and the former 8000-page inline fallback.
            {
                let conn = pool.lock().unwrap();
                assert_eq!(
                    conn.pragma_query_value(None, "wal_autocheckpoint", |r| r.get::<_, i64>(0))
                        .unwrap(),
                    0
                );
                for _ in 0..72 {
                    conn.execute("INSERT INTO payloads VALUES(zeroblob(524288))", [])
                        .unwrap();
                }
                assert!(
                    conn.wal_hook.last_log_frames.load(Ordering::Relaxed) > WAL_LAG_THRESHOLD_PAGES
                );
                assert!(conn.wal_hook.lag_reported.load(Ordering::Relaxed));
                assert_eq!(inline_checkpoints_on_this_thread(), inline);
                assert_eq!(std::fs::metadata(&path).unwrap().len(), main_size,
                    "a commit backfilled the main database while maintenance could not own the connection");
                assert_eq!(crate::db::file_identity::open_connections(&path), 1);
            }
            assert!(test_hooks::wait_finished_after(
                &path,
                finished,
                Duration::from_secs(30)
            ));
            {
                let conn = pool.lock().unwrap();
                assert_eq!(conn.wal_hook.outstanding_frames(), 0);
                assert!(!conn.wal_hook.lag_reported.load(Ordering::Relaxed));
                // Restarting a drained WAL honors journal_size_limit without
                // another checkpoint. Inspect only metadata, never open its fd.
                conn.execute("INSERT INTO payloads VALUES(zeroblob(4096))", [])
                    .unwrap();
                let bound = 32 + WAL_LAG_THRESHOLD_PAGES as u64 * (conn.page_size + 24);
                assert!(
                    std::fs::metadata(path.with_extension("sqlite-wal"))
                        .unwrap()
                        .len()
                        <= bound
                );
                assert_eq!(crate::db::file_identity::open_connections(&path), 1);
                assert_eq!(inline_checkpoints_on_this_thread(), inline);
            }
            drop(pool);
            assert!(test_hooks::wait_closed(&path, Duration::from_secs(30)));
        }
    }

    /// Wait until every checkpoint and close queued so far has run.
    fn drain_checkpoint_worker() {
        let (done, finished) = std::sync::mpsc::channel();
        super::super::deferred_checkpoint::close(move || done.send(()).unwrap());
        finished
            .recv_timeout(std::time::Duration::from_secs(30))
            .unwrap();
    }

    #[test]
    fn short_connections_checkpoint_only_past_the_threshold() {
        use super::super::deferred_checkpoint::test_hooks;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("aft.db");
        let resident = TrackedConnection::open(&path, SqliteStore::AftDb).unwrap();
        resident
            .execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE payloads(payload BLOB)")
            .unwrap();
        let commit = |bytes: i64| {
            let conn = TrackedConnection::open(&path, SqliteStore::AftDb).unwrap();
            conn.close_in_background();
            conn.execute("INSERT INTO payloads VALUES(zeroblob(?1))", [bytes])
                .unwrap();
        };
        for _ in 0..40 {
            commit(16);
        }
        drain_checkpoint_worker();
        assert_eq!(test_hooks::checkpoints(&path), 0);

        commit(8 * 1024 * 1024);
        drain_checkpoint_worker();
        assert_eq!(test_hooks::checkpoints(&path), 1);

        // Whatever is still in the log reaches the database when the last
        // connection closes, although no threshold was reached.
        commit(16);
        drain_checkpoint_worker();
        assert_eq!(test_hooks::checkpoints(&path), 1);
        assert!(std::fs::metadata(wal_path(&path)).unwrap().len() > 0);
        resident.close_in_background();
        drop(resident);
        assert!(test_hooks::wait_closed(
            &path,
            std::time::Duration::from_secs(30)
        ));
        assert_eq!(test_hooks::checkpoints(&path), 1);
        assert!(std::fs::metadata(wal_path(&path)).map_or(true, |wal| wal.len() == 0));
        let reopened = TrackedConnection::open(&path, SqliteStore::AftDb).unwrap();
        let rows: i64 = reopened
            .query_row("SELECT count(*) FROM payloads", [], |row| row.get(0))
            .unwrap();
        assert_eq!(rows, 42);
    }

    /// A commit that falls into a running checkpoint keeps the log past the
    /// threshold. The commits after it must not each ask for a checkpoint.
    #[test]
    fn a_log_kept_past_the_threshold_is_checkpointed_again_only_after_new_pages() {
        use super::super::deferred_checkpoint::{self, test_hooks};
        use std::time::Duration;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("aft.db");
        let conn = crate::db::open(&path).unwrap();
        conn.execute_batch("CREATE TABLE checkpoint_payloads(payload BLOB)")
            .unwrap();
        conn.checkpoint_wal_as(WalCheckpointMode::Truncate, WriteDomain::AftDb)
            .unwrap();
        let reader = TrackedConnection::open(&path, SqliteStore::AftDb).unwrap();
        let pool = Arc::new(crate::db::DbMutex::new(conn));
        deferred_checkpoint::register_shared(&pool);
        let before = test_hooks::checkpoints(&path);
        let commit = |bytes: i64| {
            let conn = pool.lock().unwrap();
            conn.execute(
                "INSERT INTO checkpoint_payloads VALUES(zeroblob(?1))",
                [bytes],
            )
            .unwrap();
            conn.wal_hook.last_log_frames.load(Ordering::Relaxed)
        };

        let finished = test_hooks::finished(&path);
        let gate = test_hooks::close_gate(&path);
        let requested_at = commit(5 * 1024 * 1024);
        assert!(requested_at > DEFAULT_WAL_AUTOCHECKPOINT_PAGES as i32);
        assert!(test_hooks::wait_until_held(Duration::from_secs(30)));
        // A reader of the current log stops SQLite from starting it anew, as a
        // commit between the checkpoint's last page and its end would.
        reader.execute_batch("BEGIN").unwrap();
        reader
            .query_row("SELECT count(*) FROM checkpoint_payloads", [], |_| Ok(()))
            .unwrap();
        drop(gate);
        assert!(test_hooks::wait_finished_after(
            &path,
            finished,
            Duration::from_secs(30)
        ));
        assert!(commit(16) > requested_at, "the log started anew");
        reader.execute_batch("COMMIT").unwrap();

        for _ in 0..20 {
            assert!(commit(16) > requested_at);
            drain_checkpoint_worker();
        }
        assert_eq!(test_hooks::checkpoints(&path) - before, 1);

        // A threshold of new pages asks again. That checkpoint copies the
        // whole log, so the next commit starts it anew.
        commit(5 * 1024 * 1024);
        drain_checkpoint_worker();
        assert_eq!(test_hooks::checkpoints(&path) - before, 2);
        assert!(commit(16) < DEFAULT_WAL_AUTOCHECKPOINT_PAGES as i32);

        // The new log is due at the threshold, not at the old length.
        let mut frames = 0;
        while frames < DEFAULT_WAL_AUTOCHECKPOINT_PAGES as i32 {
            drain_checkpoint_worker();
            assert_eq!(test_hooks::checkpoints(&path) - before, 2);
            frames = commit(256 * 1024);
        }
        assert!(frames < requested_at);
        drain_checkpoint_worker();
        assert_eq!(test_hooks::checkpoints(&path) - before, 3);

        drop((pool, reader));
        assert!(test_hooks::wait_closed(&path, Duration::from_secs(30)));
    }

    /// From the lag limit on, every commit asks at once.
    #[test]
    fn a_log_past_the_lag_limit_asks_at_every_commit() {
        let conn = TrackedConnection::open_in_memory(SqliteStore::CallgraphGeneration).unwrap();
        let state = &conn.wal_hook;
        let asks = |frames| {
            state.observe_commit(frames);
            state.take_checkpoint_request()
        };
        assert!(!asks(999));
        assert!(asks(1_000));
        assert!(!asks(1_999));
        assert!(asks(2_000));
        assert!(asks(WAL_LAG_THRESHOLD_PAGES));
        assert!(asks(WAL_LAG_THRESHOLD_PAGES + 1));
        assert!(asks(WAL_LAG_THRESHOLD_PAGES + 2));
        // A log that started anew counts from its start.
        assert!(!asks(5));
        assert!(asks(1_000));
    }

    #[test]
    fn shared_checkpoint_never_holds_the_request_connection_mutex() {
        use super::super::deferred_checkpoint::{self, test_hooks};
        use std::time::Duration;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("aft.db");
        let conn = crate::db::open(&path).unwrap();
        conn.execute_batch("CREATE TABLE checkpoint_payloads(payload BLOB)")
            .unwrap();
        conn.checkpoint_wal_as(WalCheckpointMode::Truncate, WriteDomain::AftDb)
            .unwrap();
        let main_size = std::fs::metadata(&path).unwrap().len();
        let stats = conn.checkpoint_stats();
        let pool = Arc::new(crate::db::DbMutex::new(conn));
        deferred_checkpoint::register_shared(&pool);
        let finished = test_hooks::finished(&path);
        let gate = test_hooks::close_gate(&path);
        let inline = inline_checkpoints_on_this_thread();
        {
            let conn = pool.lock().unwrap();
            for _ in 0..72 {
                conn.execute(
                    "INSERT INTO checkpoint_payloads VALUES(zeroblob(524288))",
                    [],
                )
                .unwrap();
            }
            assert!(
                test_hooks::wait_until_held(Duration::from_secs(30)),
                "the worker could not open its SQLite handle while the request owned the mutex"
            );
            assert_eq!(crate::db::file_identity::open_connections(&path), 2);
            assert!(
                conn.wal_hook.last_log_frames.load(Ordering::Relaxed) > WAL_LAG_THRESHOLD_PAGES
            );
            assert_eq!(std::fs::metadata(&path).unwrap().len(), main_size);
            assert_eq!(inline_checkpoints_on_this_thread(), inline);
        }
        assert!(
            pool.try_lock().is_ok(),
            "checkpoint work held the shared mutex"
        );
        drop(gate);
        assert!(test_hooks::wait_finished_after(
            &path,
            finished,
            Duration::from_secs(30)
        ));
        let (attempts, held) = stats.snapshot();
        assert!(attempts > 0);
        assert_eq!(held, Duration::ZERO);
        {
            let conn = pool.lock().unwrap();
            assert!(std::fs::metadata(&path).unwrap().len() > main_size);
            conn.execute("INSERT INTO checkpoint_payloads VALUES(zeroblob(4096))", [])
                .unwrap();
            let bound = 32 + WAL_LAG_THRESHOLD_PAGES as u64 * (conn.page_size + 24);
            assert!(
                std::fs::metadata(path.with_extension("db-wal"))
                    .unwrap()
                    .len()
                    <= bound
            );
            assert_eq!(inline_checkpoints_on_this_thread(), inline);
        }
        drop(pool);
        assert!(test_hooks::wait_closed(&path, Duration::from_secs(30)));
    }

    /// The shared aft.db checkpoint runs on a short-lived connection. Its result
    /// must still reach the resident connection's hook state; otherwise the
    /// resident keeps `checkpointed_frames` at zero forever, and its lag warning
    /// reports a fully backfilled WAL as entirely outstanding.
    #[test]
    fn shared_checkpoint_result_reaches_the_resident_lag_state() {
        use super::super::deferred_checkpoint::{self, test_hooks};
        use std::time::Duration;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("aft.db");
        let conn = crate::db::open(&path).unwrap();
        conn.execute_batch("CREATE TABLE checkpoint_payloads(payload BLOB)")
            .unwrap();
        conn.checkpoint_wal_as(WalCheckpointMode::Truncate, WriteDomain::AftDb)
            .unwrap();
        let pool = Arc::new(crate::db::DbMutex::new(conn));
        deferred_checkpoint::register_shared(&pool);
        let finished = test_hooks::finished(&path);
        let gate = test_hooks::close_gate(&path);
        {
            let conn = pool.lock().unwrap();
            // Hold the worker so the WAL passes the 32 MiB warning watermark
            // before any checkpoint runs.
            for _ in 0..72 {
                conn.execute(
                    "INSERT INTO checkpoint_payloads VALUES(zeroblob(524288))",
                    [],
                )
                .unwrap();
            }
            assert!(
                conn.wal_hook.last_log_frames.load(Ordering::Relaxed) > WAL_LAG_THRESHOLD_PAGES
            );
            assert!(conn.wal_hook.lag_warned.load(Ordering::Relaxed));
        }
        drop(gate);
        assert!(test_hooks::wait_finished_after(
            &path,
            finished,
            Duration::from_secs(30)
        ));
        {
            let conn = pool.lock().unwrap();
            let log_frames = conn.wal_hook.last_log_frames.load(Ordering::Relaxed);
            assert!(log_frames > WAL_LAG_THRESHOLD_PAGES);
            assert_eq!(
                conn.wal_hook
                    .last_checkpointed_frames
                    .load(Ordering::Relaxed),
                log_frames,
                "the resident connection never learned that the shared checkpoint backfilled the WAL"
            );
            assert_eq!(conn.wal_hook.outstanding_frames(), 0);
            assert!(!conn.wal_hook.lag_warned.load(Ordering::Relaxed));
        }
        drop(pool);
        assert!(test_hooks::wait_closed(&path, Duration::from_secs(30)));
    }

    /// A shared checkpoint result is measured on another connection and only
    /// reported to the resident connection afterwards. A resident commit in
    /// between can restart the WAL; the late result then describes the
    /// previous WAL and must not erase the frames written after the restart.
    #[test]
    fn shared_checkpoint_result_cannot_hide_frames_committed_before_its_feedback() {
        use super::super::deferred_checkpoint::{self, test_hooks};
        use std::time::Duration;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("aft.db");
        let conn = crate::db::open(&path).unwrap();
        conn.execute_batch("CREATE TABLE checkpoint_payloads(payload BLOB)")
            .unwrap();
        conn.checkpoint_wal_as(WalCheckpointMode::Truncate, WriteDomain::AftDb)
            .unwrap();
        let pool = Arc::new(crate::db::DbMutex::new(conn));
        deferred_checkpoint::register_shared(&pool);
        let finished = test_hooks::finished(&path);
        let gate = test_hooks::close_feedback_gate(&path);
        let checkpointed_log_frames = {
            let conn = pool.lock().unwrap();
            // One commit past the threshold schedules exactly one checkpoint.
            conn.execute(
                "INSERT INTO checkpoint_payloads VALUES(zeroblob(8388608))",
                [],
            )
            .unwrap();
            conn.wal_hook.last_log_frames.load(Ordering::Relaxed)
        };
        assert!(checkpointed_log_frames > DEFAULT_WAL_AUTOCHECKPOINT_PAGES as i32);
        assert!(
            test_hooks::wait_until_held(Duration::from_secs(30)),
            "the shared checkpoint never returned its result"
        );
        let restarted_frames = {
            let conn = pool.lock().unwrap();
            conn.execute("INSERT INTO checkpoint_payloads VALUES(zeroblob(4096))", [])
                .unwrap();
            let frames = conn.wal_hook.last_log_frames.load(Ordering::Relaxed);
            assert!(
                frames > 0 && frames < checkpointed_log_frames,
                "the commit after a full checkpoint did not restart the WAL: {frames} frames"
            );
            assert_eq!(conn.wal_hook.outstanding_frames(), frames as u64);
            frames
        };
        drop(gate);
        assert!(test_hooks::wait_finished_after(
            &path,
            finished,
            Duration::from_secs(30)
        ));
        {
            let conn = pool.lock().unwrap();
            assert_eq!(
                conn.wal_hook.last_log_frames.load(Ordering::Relaxed),
                restarted_frames
            );
            assert_eq!(
                conn.wal_hook.outstanding_frames(),
                restarted_frames as u64,
                "a stale checkpoint result hid frames written after the WAL restarted"
            );
        }
        drop(pool);
        assert!(test_hooks::wait_closed(&path, Duration::from_secs(30)));
    }

    /// Each way this connection can commit between a shared checkpoint's
    /// result and its report. The result is applied only where it cannot make
    /// outstanding frames look fewer than they are.
    #[test]
    fn shared_checkpoint_feedback_applies_only_to_the_wal_it_measured() {
        let conn = TrackedConnection::open_in_memory(SqliteStore::CallgraphGeneration).unwrap();
        let state = &conn.wal_hook;
        let frames = |state: &WalHookState| {
            (
                state.last_log_frames.load(Ordering::Relaxed),
                state.last_checkpointed_frames.load(Ordering::Relaxed),
            )
        };

        // Nothing committed since the checkpoint started: taken as is.
        state.observe_commit(100);
        let ticket = state.checkpoint_ticket();
        assert!(state.record_shared_checkpoint(ticket, 100, 100));
        assert_eq!(frames(state), (100, 100));

        // A commit restarted the WAL before the report: dropped.
        let ticket = state.checkpoint_ticket();
        state.observe_commit(3);
        assert!(!state.record_shared_checkpoint(ticket, 100, 100));
        assert_eq!(frames(state), (3, 0));

        // A fully backfilled result, then a commit with the same frame count,
        // which only a restart can produce: dropped.
        state.observe_commit(50);
        let ticket = state.checkpoint_ticket();
        state.observe_commit(50);
        assert!(!state.record_shared_checkpoint(ticket, 50, 50));
        assert_eq!(frames(state), (50, 0));

        // A partly backfilled result, then appended frames: the checkpointed
        // prefix is taken and the appended frames stay outstanding.
        let ticket = state.checkpoint_ticket();
        state.observe_commit(80);
        assert!(state.record_shared_checkpoint(ticket, 50, 40));
        assert_eq!(frames(state), (80, 40));
        assert_eq!(state.outstanding_frames(), 40);

        // A partly backfilled result that already includes the commit
        // observed since the checkpoint started: taken as is.
        let ticket = state.checkpoint_ticket();
        state.observe_commit(90);
        assert!(state.record_shared_checkpoint(ticket, 95, 60));
        assert_eq!(frames(state), (95, 60));

        // This connection truncated the WAL before the report: dropped.
        let ticket = state.checkpoint_ticket();
        state.reset_after_truncate();
        assert!(!state.record_shared_checkpoint(ticket, 95, 95));
        assert_eq!(frames(state), (0, 0));

        // A fully backfilled result with fewer frames than observed here: a
        // later commit may have restarted the WAL, so dropped.
        let ticket = state.checkpoint_ticket();
        state.observe_commit(10);
        state.observe_commit(30);
        assert!(!state.record_shared_checkpoint(ticket, 10, 10));
        assert_eq!(frames(state), (30, 0));

        // A fully backfilled result with frames another connection wrote, and
        // a commit here that may have followed it: dropped.
        state.reset_after_truncate();
        let ticket = state.checkpoint_ticket();
        state.observe_commit(5);
        assert!(!state.record_shared_checkpoint(ticket, 9, 9));
        assert_eq!(frames(state), (5, 0));

        // A fully backfilled result that includes every commit observed since
        // the checkpoint started: taken.
        let ticket = state.checkpoint_ticket();
        state.observe_commit(20);
        state.observe_commit(40);
        assert!(state.record_shared_checkpoint(ticket, 40, 40));
        assert_eq!(frames(state), (40, 40));
        assert_eq!(state.outstanding_frames(), 0);
    }

    #[test]
    fn request_local_connection_hands_its_checkpoint_and_close_to_background() {
        use super::super::deferred_checkpoint::test_hooks;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("local.sqlite");
        let conn = TrackedConnection::open(&path, SqliteStore::AftDb).unwrap();
        conn.close_in_background();
        conn.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE payloads(payload BLOB)")
            .unwrap();
        conn.checkpoint_wal_as(WalCheckpointMode::Truncate, WriteDomain::AftDb)
            .unwrap();
        let main_size = std::fs::metadata(&path).unwrap().len();
        let inline = inline_checkpoints_on_this_thread();
        conn.execute("INSERT INTO payloads VALUES(zeroblob(8388608))", [])
            .unwrap();
        assert!(conn.wal_hook.last_log_frames.load(Ordering::Relaxed) > 1000);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), main_size);
        assert_eq!(inline_checkpoints_on_this_thread(), inline);
        drop(conn);
        assert!(test_hooks::wait_closed(
            &path,
            std::time::Duration::from_secs(30)
        ));
        assert!(std::fs::metadata(&path).unwrap().len() > main_size);
    }

    // Explicit inline fixtures retain SQLite's default checkpoint policy solely
    // to test byte attribution independently of production background scheduling.
    #[test]
    fn tracked_wal_hook_matches_builtin_checkpoint_frequency_size_and_bytes() {
        const THRESHOLD: i64 = 8;
        let dir = tempfile::tempdir().unwrap();
        let builtin_path = dir.path().join("builtin.sqlite");
        let builtin = Connection::open(&builtin_path).unwrap();
        builtin.pragma_update(None, "journal_mode", "WAL").unwrap();
        builtin
            .pragma_update(None, "wal_autocheckpoint", 0)
            .unwrap();
        builtin
            .execute_batch("CREATE TABLE payloads(id INTEGER PRIMARY KEY, payload BLOB);")
            .unwrap();
        builtin
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
            .unwrap();
        let page_size: u64 = builtin
            .pragma_query_value(None, "page_size", |row| read_u64(row, 0))
            .unwrap();
        raw_cache_write_bytes(&builtin, page_size, true);
        builtin
            .pragma_update(None, "wal_autocheckpoint", THRESHOLD)
            .unwrap();
        let (checkpoints, wal_high_water, backfilled_frames) =
            run_fixed_wal_workload(&builtin, &builtin_path);
        let builtin_metrics = WalWorkloadMetrics {
            checkpoints,
            wal_high_water,
            cache_write_bytes: raw_cache_write_bytes(&builtin, page_size, true),
            backfill_bytes: backfilled_frames.saturating_mul(page_size),
        };

        let tracked_path = dir.path().join("tracked.sqlite");
        let root = format!("/wal-parity/{}", std::process::id());
        let tracked =
            TrackedConnection::open_attributed(&tracked_path, SqliteStore::AftDb, root.clone())
                .unwrap();
        tracked.pragma_update(None, "journal_mode", "WAL").unwrap();
        tracked.set_wal_autocheckpoint(1_000).unwrap();
        tracked
            .execute_batch("CREATE TABLE payloads(id INTEGER PRIMARY KEY, payload BLOB);")
            .unwrap();
        tracked
            .checkpoint_wal_as(WalCheckpointMode::Truncate, WriteDomain::AftDb)
            .unwrap();
        tracked.cache_write_pages(true);
        let credited_before = crate::write_ledger::pending_for_test(WriteDomain::AftDb, &root).1;
        tracked.set_wal_autocheckpoint(THRESHOLD).unwrap();
        tracked.enable_inline_checkpoint_for_attribution_test();
        let (checkpoints, wal_high_water, observed_backfilled_frames) =
            run_fixed_wal_workload(&tracked, &tracked_path);
        let credited_after = crate::write_ledger::pending_for_test(WriteDomain::AftDb, &root).1;
        let tracked_metrics = WalWorkloadMetrics {
            checkpoints,
            wal_high_water,
            cache_write_bytes: tracked.cache_write_pages(true).saturating_mul(page_size),
            backfill_bytes: credited_after.saturating_sub(credited_before),
        };

        assert!(
            builtin_metrics.checkpoints > 0 && builtin_metrics.backfill_bytes > 0,
            "fixed workload did not cross the autocheckpoint threshold"
        );
        assert_eq!(
            tracked_metrics.backfill_bytes,
            observed_backfilled_frames.saturating_mul(page_size),
            "the hook credit must equal the WAL-index backfill movement"
        );
        assert_eq!(tracked_metrics, builtin_metrics);
    }

    #[test]
    fn forced_wal_checkpoint_credits_cache_writes_and_main_file_backfill() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("checkpoint-credit.sqlite");
        let root = format!("/checkpoint-credit/{}", std::process::id());
        let conn =
            TrackedConnection::open_attributed(&path, SqliteStore::AftDb, root.clone()).unwrap();
        conn.pragma_update(None, "journal_mode", "WAL").unwrap();
        conn.sample_write_pages();

        let page_size: u64 = conn
            .pragma_query_value(None, "page_size", |row| read_u64(row, 0))
            .unwrap();
        let main_before = std::fs::metadata(&path).unwrap().len();
        let credited_before = crate::write_ledger::pending_for_test(WriteDomain::AftDb, &root).1;
        let tx = conn.unchecked_transaction().unwrap();
        tx.execute_batch("CREATE TABLE payloads(id INTEGER PRIMARY KEY, payload BLOB);")
            .unwrap();
        for id in 0..64_i64 {
            tx.execute(
                "INSERT INTO payloads(id, payload) VALUES (?1, zeroblob(3500))",
                [id],
            )
            .unwrap();
        }
        tx.commit().unwrap();

        let wal_bytes = std::fs::metadata(wal_path(&path)).unwrap().len();
        let wal_frames = wal_bytes.saturating_sub(32) / (page_size + 24);
        let cache_write_bytes = conn.sample_write_pages();
        let checkpoint = conn
            .checkpoint_wal_as(WalCheckpointMode::Passive, WriteDomain::AftDb)
            .unwrap();
        let main_after = std::fs::metadata(&path).unwrap().len();
        let credited_after = crate::write_ledger::pending_for_test(WriteDomain::AftDb, &root).1;
        let credited = credited_after.saturating_sub(credited_before);
        let expected = main_after
            .saturating_sub(main_before)
            .saturating_add(wal_frames.saturating_mul(page_size));

        assert!(wal_frames > 0, "fixture did not write WAL frames");
        assert!(checkpoint.checkpointed_frames > 0);
        assert!(cache_write_bytes > 0);
        assert!(
            credited.abs_diff(expected) <= page_size,
            "credited={credited}, expected={expected}, main_growth={}, WAL frames={wal_frames}",
            main_after.saturating_sub(main_before)
        );
    }

    /// Closing may copy outstanding WAL frames into the main file, but SQLite
    /// exposes no result triple after the handle is gone. The ledger must leave
    /// those bytes in its named residual rather than reopen the live file set.
    #[test]
    fn closing_the_last_wal_connection_leaves_checkpoint_bytes_in_residual() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("close-checkpoint.sqlite");
        let root = format!("/close-checkpoint/{}", std::process::id());
        let credited_before =
            crate::write_ledger::pending_for_test(WriteDomain::CallgraphCheckpoint, &root).1;

        let (page_size, main_before) = {
            let conn = TrackedConnection::open_attributed(
                &path,
                SqliteStore::CallgraphGeneration,
                root.clone(),
            )
            .unwrap();
            conn.pragma_update(None, "journal_mode", "WAL").unwrap();
            conn.set_wal_autocheckpoint(1_000_000).unwrap();
            let page_size: u64 = conn
                .pragma_query_value(None, "page_size", |row| read_u64(row, 0))
                .unwrap();

            let tx = conn.unchecked_transaction().unwrap();
            tx.execute_batch("CREATE TABLE payloads(id INTEGER PRIMARY KEY, payload BLOB);")
                .unwrap();
            for id in 0..256_i64 {
                tx.execute(
                    "INSERT INTO payloads(id, payload) VALUES (?1, zeroblob(3500))",
                    [id],
                )
                .unwrap();
            }
            tx.commit().unwrap();

            assert!(
                conn.wal_hook.outstanding_frames() > 0,
                "the WAL hook did not observe the fixture's committed frames"
            );
            assert_eq!(
                crate::write_ledger::pending_for_test(WriteDomain::CallgraphCheckpoint, &root).1,
                credited_before,
                "no checkpoint should have been credited before the close"
            );
            (page_size, std::fs::metadata(&path).unwrap().len())
        };

        let credited =
            crate::write_ledger::pending_for_test(WriteDomain::CallgraphCheckpoint, &root)
                .1
                .saturating_sub(credited_before);
        let main_growth = std::fs::metadata(&path).unwrap().len() - main_before;

        assert!(
            !wal_path(&path).exists(),
            "ordinary last-close cleanup should remove the WAL without PERSIST_WAL"
        );
        assert_eq!(
            credited, 0,
            "an unobservable close checkpoint must not receive guessed credit"
        );
        assert!(
            main_growth > 0 && main_growth % page_size == 0,
            "fixture did not make the close checkpoint write the main file: {main_growth}"
        );
        let unmeasurable = crate::write_ledger::unmeasurable_for_test(&root);
        let close = unmeasurable
            .iter()
            .find(|entry| entry.seam == CLOSE_CHECKPOINT_SEAM)
            .expect("close-time checkpoint must be classified as unmeasurable");
        let estimate = close
            .estimated_physical_bytes
            .expect("close-time WAL frames provide an estimate");
        assert!(
            estimate >= main_growth && estimate - main_growth <= page_size,
            "frame estimate {estimate} should bound main-file growth {main_growth} within one page"
        );
        assert_eq!(
            close.estimate_basis.as_deref(),
            Some(CLOSE_CHECKPOINT_ESTIMATE_BASIS)
        );

        let standalone = dir.path().join("standalone.sqlite");
        std::fs::copy(&path, &standalone).unwrap();
        let reopened = Connection::open(&standalone).unwrap();
        let rows: i64 = reopened
            .query_row("SELECT COUNT(*) FROM payloads", [], |row| row.get(0))
            .unwrap();
        assert_eq!(rows, 256);
    }

    /// Residual accounting issues no SQL and must not move SQLite's checkpoint
    /// policy. Running the same workload through a plain connection and a
    /// tracked one pins that: both have to reach the close having checkpointed
    /// the same number of times and leave the same main file behind.
    #[test]
    fn classifying_close_checkpoint_bytes_as_unmeasurable_does_not_add_a_checkpoint() {
        const THRESHOLD: i64 = 8;
        let dir = tempfile::tempdir().unwrap();

        let builtin_path = dir.path().join("builtin-close.sqlite");
        let builtin_checkpoints = {
            let builtin = Connection::open(&builtin_path).unwrap();
            builtin.pragma_update(None, "journal_mode", "WAL").unwrap();
            builtin
                .execute_batch("CREATE TABLE payloads(id INTEGER PRIMARY KEY, payload BLOB);")
                .unwrap();
            builtin
                .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
                .unwrap();
            builtin
                .pragma_update(None, "wal_autocheckpoint", THRESHOLD)
                .unwrap();
            run_fixed_wal_workload(&builtin, &builtin_path).0
        };

        let tracked_path = dir.path().join("tracked-close.sqlite");
        let root = format!("/close-parity/{}", std::process::id());
        let tracked_checkpoints = {
            let tracked = TrackedConnection::open_attributed(
                &tracked_path,
                SqliteStore::CallgraphGeneration,
                root.clone(),
            )
            .unwrap();
            tracked.pragma_update(None, "journal_mode", "WAL").unwrap();
            tracked
                .execute_batch("CREATE TABLE payloads(id INTEGER PRIMARY KEY, payload BLOB);")
                .unwrap();
            tracked
                .checkpoint_wal_as(
                    WalCheckpointMode::Truncate,
                    WriteDomain::CallgraphCheckpoint,
                )
                .unwrap();
            tracked.set_wal_autocheckpoint(THRESHOLD).unwrap();
            tracked.enable_inline_checkpoint_for_attribution_test();
            run_fixed_wal_workload(&tracked, &tracked_path).0
        };

        assert!(
            builtin_checkpoints > 0,
            "fixed workload did not cross the autocheckpoint threshold"
        );
        assert_eq!(
            tracked_checkpoints, builtin_checkpoints,
            "residual accounting changed how often SQLite checkpoints"
        );
        assert!(!wal_path(&builtin_path).exists());
        assert!(!wal_path(&tracked_path).exists());
        assert_eq!(
            std::fs::metadata(&builtin_path).unwrap().len(),
            std::fs::metadata(&tracked_path).unwrap().len(),
            "the tracked close wrote a different amount into the main file"
        );
    }

    /// A restarted WAL that outgrows the previous generation is indistinguishable
    /// from an append when only frame counts are available. The safe result is a
    /// conservative credit plus a named residual, not a WAL-index header read.
    #[test]
    fn longer_wal_restart_drops_ambiguous_credit_into_residual() {
        const THRESHOLD: i64 = 8;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wal-restart.sqlite");
        let root = format!("/wal-restart/{}", std::process::id());
        let conn = TrackedConnection::open_attributed(
            &path,
            SqliteStore::CallgraphGeneration,
            root.clone(),
        )
        .unwrap();
        conn.pragma_update(None, "journal_mode", "WAL").unwrap();
        conn.execute_batch("CREATE TABLE payloads(id INTEGER PRIMARY KEY, payload BLOB);")
            .unwrap();
        conn.checkpoint_wal_as(
            WalCheckpointMode::Truncate,
            WriteDomain::CallgraphCheckpoint,
        )
        .unwrap();
        let page_size: u64 = conn
            .pragma_query_value(None, "page_size", |row| read_u64(row, 0))
            .unwrap();
        conn.set_wal_autocheckpoint(THRESHOLD).unwrap();
        conn.enable_inline_checkpoint_for_attribution_test();

        let credited_before =
            crate::write_ledger::pending_for_test(WriteDomain::CallgraphCheckpoint, &root).1;
        let mut backfilled_frames = 0_u64;
        let mut log_lengths = Vec::new();
        let mut next_id = 0_i64;
        for rows in [16_i64, 48] {
            let tx = conn.unchecked_transaction().unwrap();
            for _ in 0..rows {
                tx.execute(
                    "INSERT INTO payloads(id, payload) VALUES (?1, zeroblob(3500))",
                    [next_id],
                )
                .unwrap();
                next_id += 1;
            }
            tx.commit().unwrap();
            let (log_frames, backfilled) = shm_checkpoint_state(&path);
            assert_eq!(
                log_frames, backfilled,
                "commit of {rows} rows left an undrained WAL"
            );
            backfilled_frames += u64::from(backfilled);
            log_lengths.push(log_frames);
        }
        let credited =
            crate::write_ledger::pending_for_test(WriteDomain::CallgraphCheckpoint, &root)
                .1
                .saturating_sub(credited_before);
        drop(conn);

        assert!(
            log_lengths[1] > log_lengths[0],
            "the second log must outgrow the first for this to test anything: {log_lengths:?}"
        );
        assert_eq!(
            credited,
            u64::from(log_lengths[1]) * page_size,
            "the conservative baseline should credit only count movement"
        );
        assert!(
            credited < backfilled_frames * page_size,
            "the ambiguous restarted frames must remain uncredited"
        );
        assert!(crate::write_ledger::unmeasurable_for_test(&root)
            .iter()
            .any(|entry| entry.seam == AMBIGUOUS_WAL_RESTART_SEAM
                && entry.reason == AMBIGUOUS_WAL_RESTART_REASON));
    }

    #[test]
    fn unmapped_sqlite_seam_lands_in_other_and_reports_its_label() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = format!("/unmapped-ledger/{}", std::process::id());
        let label = "fixture_unmapped_callgraph";
        let conn = TrackedConnection::open_attributed(
            &dir.path().join("unknown.sqlite"),
            SqliteStore::Unmapped(label),
            root.clone(),
        )
        .unwrap();
        conn.execute_batch("CREATE TABLE writes(value TEXT); INSERT INTO writes VALUES ('x');")
            .unwrap();
        conn.sample_write_pages();
        assert!(
            crate::write_ledger::pending_for_test(crate::write_ledger::Domain::Other, &root).1 > 0
        );
        assert_eq!(
            crate::write_ledger::seam_labels_for_test(crate::write_ledger::Domain::Other, &root,),
            vec![label.to_owned()]
        );
    }

    #[test]
    fn every_uninstrumented_production_opener_is_classified() {
        let classified = SQLITE_UNINSTRUMENTED_OPENERS
            .iter()
            .map(|opener| (opener.seam, opener.class))
            .collect::<Vec<_>>();
        assert_eq!(
            classified,
            vec![
                (
                    "alias::AliasStore::open",
                    UninstrumentedOpenerClass::Unmeasurable
                ),
                (
                    "alias::ManifestSqliteStore::open",
                    UninstrumentedOpenerClass::Unmeasurable
                ),
                ("gc::sweep_plane", UninstrumentedOpenerClass::Unmeasurable),
                (
                    "views::assembly::assemble",
                    UninstrumentedOpenerClass::NoWrites
                ),
                (
                    "views::generation::clone_derived source",
                    UninstrumentedOpenerClass::NoWrites
                ),
                (
                    "views::generation::clone_derived destination",
                    UninstrumentedOpenerClass::AttributedElsewhere
                ),
                (
                    "views::generation::clone_quiescent source",
                    UninstrumentedOpenerClass::AttributedElsewhere
                ),
                (
                    "views::assembly::derived_index",
                    UninstrumentedOpenerClass::AttributedElsewhere
                ),
                (
                    "views::generation::checkpoint_derived",
                    UninstrumentedOpenerClass::Unmeasurable
                ),
                (
                    "views::materialization::materialize",
                    UninstrumentedOpenerClass::AttributedElsewhere
                ),
                (
                    "views::materialization::blob_reader",
                    UninstrumentedOpenerClass::NoWrites
                ),
                (
                    "views::ViewStore::open_pointer_connection",
                    UninstrumentedOpenerClass::AttributedElsewhere
                ),
                (
                    "views::sync_database_with_passive_checkpoint",
                    UninstrumentedOpenerClass::AttributedElsewhere
                ),
                (
                    "views::checkpoint_and_sync_database",
                    UninstrumentedOpenerClass::AttributedElsewhere
                ),
                (
                    "views::checkpoint_pointer_after_cas",
                    UninstrumentedOpenerClass::AttributedElsewhere
                ),
                (
                    "path_status::PathStatusStore::open_at",
                    UninstrumentedOpenerClass::Unmeasurable
                ),
            ]
        );
        assert!(SQLITE_UNINSTRUMENTED_OPENERS
            .iter()
            .all(|opener| !opener.reason.is_empty()));
    }
}
