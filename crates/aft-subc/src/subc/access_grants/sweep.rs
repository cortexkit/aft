//! Reconcile saved grants and registered scopes with daemon lifecycle state,
//! away from tool calls.
use super::super::scope_watch::{Coverage, Key};
use super::super::{readiness, scope_describe, DispatchPathMetrics, Executor};
use crate::db::{access_grants as store, TrackedConnection};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use subc_protocol::{scope::ScopeStamp, session::ModuleControlResponseToModule};

pub const PER_TICK: usize = 4;
const INTERVAL: Duration = Duration::from_secs(5);
pub type Db = Arc<Mutex<TrackedConnection>>;

#[derive(Default)]
pub struct Stats {
    pub ticks: u64,
    pub described: u64,
    pub ended: u64,
    pub deleted_grants: u64,
    pub live: u64,
    pub indeterminate: u64,
    pub errors: u64,
    pub timeouts: u64,
    pub database_errors: u64,
    /// Confirmed ends left for a later pass because the database was busy.
    pub deferred: u64,
    pub last_pass_at_ms: i64,
}

impl Stats {
    pub(in crate::subc) fn add(&mut self, other: Self) {
        self.ticks += other.ticks;
        self.described += other.described;
        self.ended += other.ended;
        self.deleted_grants += other.deleted_grants;
        self.live += other.live;
        self.indeterminate += other.indeterminate;
        self.errors += other.errors;
        self.timeouts += other.timeouts;
        self.database_errors += other.database_errors;
        self.deferred += other.deferred;
        self.last_pass_at_ms = other.last_pass_at_ms;
    }
}

pub fn stamp(key: &store::ScopeKey) -> Result<ScopeStamp, serde_json::Error> {
    serde_json::from_value(serde_json::json!({
        "owner": serde_json::from_str::<serde_json::Value>(&key.owner)?,
        "ref": key.scope_ref, "scope_epoch": key.epoch,
        "kind": "worker", "owner_authorized": true,
    }))
}

#[cfg(feature = "test-hooks")]
pub async fn tick<F, Fut>(db: Db, cursor: &mut Option<store::ScopeKey>, describe: F) -> Stats
where
    F: Fn(ScopeStamp) -> Fut,
    Fut: std::future::Future<
        Output = Result<ModuleControlResponseToModule, readiness::ControlError>,
    >,
{
    tick_unwatched(db, cursor, describe, |_| false).await
}

#[cfg(all(any(test, feature = "test-hooks"), unix))]
pub async fn tick_covered<F, Fut>(
    db: Db,
    covered: &super::super::scope_watch::Coverage,
    describe: F,
) -> Stats
where
    F: Fn(ScopeStamp) -> Fut,
    Fut: std::future::Future<
        Output = Result<ModuleControlResponseToModule, readiness::ControlError>,
    >,
{
    tick_unwatched(db, &mut None, describe, |stamp| {
        covered.covers_grant_reference(stamp)
    })
    .await
}

/// One page of the saved-grant paging, as its own pass. The only `cfg(test)`
/// caller is `tick_covered`, which needs a POSIX shell, so plain unit-test
/// builds on other platforms leave this unused and `-D warnings` fails.
#[cfg(any(feature = "test-hooks", all(test, unix)))]
pub async fn tick_unwatched<F, Fut, C>(
    db: Db,
    cursor: &mut Option<store::ScopeKey>,
    describe: F,
    covered: C,
) -> Stats
where
    F: Fn(ScopeStamp) -> Fut,
    C: Fn(&ScopeStamp) -> bool,
    Fut: std::future::Future<
        Output = Result<ModuleControlResponseToModule, readiness::ControlError>,
    >,
{
    let mut stats = tick_page(
        db,
        Paging::Grants,
        cursor,
        PER_TICK,
        &mut None,
        describe,
        covered,
    )
    .await;
    stats.ticks = 1;
    stats
}

/// Which rows a page of the sweep reads.
#[derive(Clone, Copy)]
pub enum Paging {
    /// Scopes holding saved grants.
    Grants,
    /// Registered scopes that are not ended and hold no saved grant. Nothing
    /// else learns that such a scope ended, so without this paging its rows
    /// would stay in aft.db forever.
    Unended,
}

/// Whether to act on a describe answer, judged by the daemon incarnation it
/// carries. `seen` is the incarnation of the previous answer. An answer from
/// another incarnation than the previous one means the daemon restarted in
/// between, so an answer from the old daemon may still be in flight or the
/// new daemon may not have its owners' scope sets yet: it is not acted on,
/// and the scope is described again on a later pass.
fn same_incarnation(seen: &mut Option<String>, reply: &ModuleControlResponseToModule) -> bool {
    let ModuleControlResponseToModule::ScopeDescribe {
        daemon_incarnation, ..
    } = reply
    else {
        return false;
    };
    match seen {
        Some(previous) if previous == daemon_incarnation => true,
        Some(previous) => {
            *previous = daemon_incarnation.clone();
            false
        }
        None => {
            *seen = Some(daemon_incarnation.clone());
            true
        }
    }
}

/// Describe up to `limit` scopes from one page and end those the daemon
/// confirms ended. `skip` names scopes another mechanism owns: they are
/// neither described nor ended, and it is checked again after the describe.
pub async fn tick_page<F, Fut, C>(
    db: Db,
    paging: Paging,
    cursor: &mut Option<store::ScopeKey>,
    limit: usize,
    incarnation: &mut Option<String>,
    describe: F,
    skip: C,
) -> Stats
where
    F: Fn(ScopeStamp) -> Fut,
    C: Fn(&ScopeStamp) -> bool,
    Fut: std::future::Future<
        Output = Result<ModuleControlResponseToModule, readiness::ControlError>,
    >,
{
    let mut stats = Stats::default();
    let after = cursor.clone();
    let read_db = db.clone();
    let batch = tokio::task::spawn_blocking(move || {
        let conn = read_db
            .lock()
            .map_err(|_| "grant database lock poisoned".to_string())?;
        match paging {
            Paging::Grants => store::saved_scope_batch(&conn, after.as_ref(), limit).map(|keys| {
                let next = keys.last().cloned();
                (keys, next)
            }),
            Paging::Unended => store::unended_scope_batch(&conn, after.as_ref(), limit),
        }
        .map_err(|error| error.to_string())
    })
    .await;
    let (keys, next) = match batch {
        Ok(Ok(page)) => page,
        _ => {
            stats.database_errors += 1;
            return stats;
        }
    };
    // Wrap only when the query examined no rows, not when it found no candidates.
    *cursor = next;
    let mut replies = HashMap::new();
    for key in keys {
        let request = match stamp(&key) {
            Ok(stamp) => stamp,
            Err(_) => {
                stats.errors += 1;
                continue;
            }
        };
        let reference = (key.owner.clone(), key.scope_ref.clone());
        if skip(&request) {
            continue;
        }
        if !replies.contains_key(&reference) {
            stats.described += 1;
            let reply = tokio::time::timeout(
                scope_describe::describe_timeout(),
                describe(request.clone()),
            )
            .await
            .unwrap_or(Err(readiness::ControlError::Timeout));
            let current = reply
                .as_ref()
                .is_ok_and(|reply| same_incarnation(incarnation, reply));
            // The never-ended paging describes scopes this process may not
            // hold: the census and routes are this process's own, and several
            // AFT processes can share one storage directory (the storage
            // lease, `acquire_daemon_storage_lease`, is a shared lock keyed
            // only by the directory). Acting on the daemon's answer for such a
            // scope is right only because the daemon is the authority for
            // every scope of its owners, whichever process registered it. That
            // holds while every AFT process using a storage directory talks to
            // the same daemon, which is the supported setup of one daemon per
            // user, but nothing enforces it: the storage directory is resolved
            // locally (`AFT_STORAGE_DIR`, the `storage_dir` setting,
            // `AFT_CACHE_DIR`, then the data home; see
            // `aft_base::storage_path`), and the daemon is the one named by
            // the `--subc` connection file, chosen separately. A second
            // daemon would answer synced `NotLive` for scopes it never saw,
            // and this sweep would end them in aft.db. That fails closed
            // (access only narrows), but the scope cannot be revived at that
            // epoch.
            let ends = current
                && reply
                    .as_ref()
                    .is_ok_and(scope_describe::describe_answer_ends_scope);
            match &reply {
                // Counted as ended only once the end commits, below.
                Ok(_) if ends => {}
                Ok(ModuleControlResponseToModule::ScopeDescribe {
                    status: subc_protocol::scope::ScopeStatus::Live,
                    ..
                }) => stats.live += 1,
                Ok(_) => stats.indeterminate += 1,
                Err(readiness::ControlError::Timeout) => stats.timeouts += 1,
                Err(_) => stats.errors += 1,
            }
            replies.insert(reference.clone(), ends);
        }
        // A watch may have taken over while the describe was in flight. Its
        // cleanup must settle earlier admissions on the CallLedger lane;
        // the saved-grant transaction does not run on that lane.
        if replies[&reference] && !skip(&request) {
            let db = db.clone();
            let ended = tokio::task::spawn_blocking(move || match paging {
                Paging::Grants => {
                    let conn = db
                        .lock()
                        .map_err(|_| "grant database lock poisoned".to_string())?;
                    store::end_saved_scope(&conn, &key)
                        .map(Some)
                        .map_err(|error| error.to_string())
                }
                // This paging ends scopes steadily, several times a minute
                // while it works through a backlog. Requests must not wait
                // behind its write: if the connection or the write lock is
                // busy, leave the scope unended and reach it on a later pass.
                Paging::Unended => store::try_end_saved_scope(&db, &key),
            })
            .await;
            match ended {
                Ok(Ok(Some(deleted))) => {
                    stats.ended += 1;
                    stats.deleted_grants += deleted as u64;
                }
                Ok(Ok(None)) => stats.deferred += 1,
                _ => stats.database_errors += 1,
            }
        }
    }
    stats
}

/// Scopes the never-ended paging leaves alone, by scope reference: those
/// under a live route, and those in the lifecycle census (live shells, parked
/// runs, pending consent, saved grants and held calls), which have their own
/// scope watch and cleanup. `census` is `None` until the scope worker has
/// read the census once. The paging treats an unread, empty or warming census
/// as protecting every scope, so it cannot end a scope whose watch would have
/// settled its calls.
#[derive(Clone)]
pub struct Protected {
    pub census: Arc<Mutex<Option<Arc<HashSet<Key>>>>>,
    /// The scope keys of the connection's live routes.
    pub routed: Arc<dyn Fn() -> Arc<HashSet<Key>> + Send + Sync>,
    /// How long the paging waits after it first sees a nonempty census before
    /// it describes anything. Production uses [`UNENDED_WARM_UP`]; the sweep's
    /// own tests use zero.
    pub warm_up: Duration,
    /// When this sweep first saw a nonempty census. Measured with
    /// `std::time::Instant` (the monotonic clock) rather than tokio's clock,
    /// so a test runtime with paused time does not skip the warm-up.
    pub census_seen: Arc<Mutex<Option<std::time::Instant>>>,
}

/// How long the never-ended paging waits after the census is first read.
/// Startup already describes every census scope to arm its watch; the paging
/// adds a steady describe load of its own, which can wait until that settles.
/// Test fixtures that run the scope worker for less than this never reach the
/// paging, so its describes cannot interleave with the control frames they
/// expect.
pub const UNENDED_WARM_UP: Duration = Duration::from_secs(5 * 60);

impl Protected {
    /// The production guard: the census is unread and the warm-up has not
    /// started.
    pub fn new(
        census: Arc<Mutex<Option<Arc<HashSet<Key>>>>>,
        routed: Arc<dyn Fn() -> Arc<HashSet<Key>> + Send + Sync>,
    ) -> Self {
        Self {
            census,
            routed,
            warm_up: UNENDED_WARM_UP,
            census_seen: Arc::default(),
        }
    }

    /// A nonempty census after the warm-up has passed.
    fn census(&self) -> Option<Arc<HashSet<Key>>> {
        let census = self
            .census
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .filter(|keys| !keys.is_empty())?;
        let now = std::time::Instant::now();
        let seen = *self
            .census_seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_or_insert(now);
        (now.saturating_duration_since(seen) >= self.warm_up).then_some(census)
    }

    pub fn ready(&self) -> bool {
        self.census().is_some()
    }

    fn covers_reference(&self, stamp: &ScopeStamp) -> bool {
        let (owner, scope_ref, _) = scope_describe::stamp_key(stamp);
        let same = |key: &Key| key.0 == owner && key.1 == scope_ref;
        // Recheck before describing or queuing an end: the census can become
        // empty after the pass checked readiness.
        let Some(census) = self.census() else {
            return true;
        };
        census.iter().any(same) || (self.routed)().iter().any(same)
    }

    pub fn skips_unended(&self, covered: &Coverage, stamp: &ScopeStamp) -> bool {
        covered.contains_reference(stamp) || self.covers_reference(stamp)
    }
}

/// Owned by the connection's scope worker: cancellation stops the sweep too.
pub(in crate::subc) async fn run(
    control: Arc<readiness::DaemonControl>,
    executor: Arc<Executor>,
    covered: tokio::sync::watch::Receiver<Coverage>,
    protected: Protected,
) {
    let mut databases: HashMap<String, Database> = HashMap::new();
    let mut incarnation = None;
    let mut database = 0usize;
    loop {
        // Saved grants of watched scopes are the watch's to clean up; the
        // never-ended paging runs whether or not every watch is healthy.
        let grants_covered = covered.borrow().all;
        let unended = protected.ready();
        if grants_covered && !unended {
            tokio::time::sleep(INTERVAL).await;
            continue;
        }
        let executor = executor.clone();
        let dbs = tokio::task::spawn_blocking(move || {
            let mut dbs = BTreeMap::new();
            for ctx in executor.actor_contexts() {
                if let Some(db) = ctx.db() {
                    let path = db
                        .lock()
                        .ok()
                        .map(|conn| conn.path().unwrap_or("").to_string());
                    if let Some(path) = path {
                        dbs.entry(path).or_insert(db);
                    }
                }
            }
            dbs.into_iter().collect::<Vec<_>>()
        })
        .await;
        match dbs {
            Ok(dbs) if !dbs.is_empty() => {
                let (path, db) = &dbs[database % dbs.len()];
                database = database.wrapping_add(1);
                let Database {
                    grant_cursor,
                    unended_cursor,
                    pace,
                } = databases.entry(path.clone()).or_default();
                let describe = |stamp: ScopeStamp| {
                    let control = control.clone();
                    async move { control.describe(&stamp).await }
                };
                let mut stats = Stats {
                    ticks: 1,
                    ..Stats::default()
                };
                if !grants_covered {
                    stats.add(
                        tick_page(
                            db.clone(),
                            Paging::Grants,
                            grant_cursor,
                            PER_TICK,
                            &mut incarnation,
                            describe,
                            |stamp| {
                                // A snapshot may arrive while the database batch is
                                // being read. Check coverage at the actual RPC boundary.
                                let latest = covered.borrow();
                                latest.covers_grant_reference(stamp)
                            },
                        )
                        .await,
                    );
                }
                // Both pagings share one describe budget per pass.
                let remaining = PER_TICK.saturating_sub(stats.described as usize);
                let mark = if unended && remaining > 0 && pace.is_slow() {
                    registration_mark(db).await
                } else {
                    None
                };
                if unended && remaining > 0 && pace.due(mark, std::time::Instant::now()) {
                    let page = tick_page(
                        db.clone(),
                        Paging::Unended,
                        unended_cursor,
                        remaining,
                        &mut incarnation,
                        describe,
                        |stamp| protected.skips_unended(&covered.borrow(), stamp),
                    )
                    .await;
                    // The cursor is unset once the paging has been through
                    // every row and will start over next time.
                    let wrapped = unended_cursor.is_none() && page.database_errors == 0;
                    let mark = match (wrapped, mark) {
                        (true, None) => registration_mark(db).await,
                        _ => mark,
                    };
                    pace.after_page(
                        page.ended + page.deferred,
                        wrapped,
                        mark,
                        std::time::Instant::now(),
                    );
                    stats.add(page);
                }
                report(&control.metrics, stats);
            }
            Err(_) => report(
                &control.metrics,
                Stats {
                    database_errors: 1,
                    ..Stats::default()
                },
            ),
            _ => {}
        }
        tokio::time::sleep(INTERVAL).await;
    }
}

/// The sweep's state for one `aft.db`.
#[derive(Default)]
struct Database {
    grant_cursor: Option<store::ScopeKey>,
    unended_cursor: Option<store::ScopeKey>,
    pace: UnendedPace,
}

/// How long the never-ended paging waits between pages once a full cycle
/// has ended nothing.
const IDLE_PAGE_INTERVAL: Duration = Duration::from_secs(60);

/// Pace of the never-ended paging. Once the backlog is gone, a full cycle
/// over the unended scopes finds only scopes that are still live elsewhere
/// (unrouted here), and describing them at the full budget forever, in
/// every AFT process sharing the storage, would load the daemon for nothing.
/// After a cycle that ends nothing, the paging runs one page per
/// [`IDLE_PAGE_INTERVAL`] instead, until a scope is registered (the
/// registration mark changes) or a cycle ends something again.
#[derive(Default)]
pub struct UnendedPace {
    /// Whether a page of the current cycle ended a scope, or found one ended
    /// and deferred its end.
    ended_in_cycle: bool,
    /// Set while the paging is slowed.
    slow: Option<SlowPace>,
}

struct SlowPace {
    /// The registration mark when the paging slowed down.
    mark: Option<i64>,
    last_page: std::time::Instant,
}

impl UnendedPace {
    pub fn is_slow(&self) -> bool {
        self.slow.is_some()
    }

    /// Whether to run a page now. `mark` is the current registration mark,
    /// or `None` if it could not be read.
    pub fn due(&mut self, mark: Option<i64>, now: std::time::Instant) -> bool {
        let Some(slow) = &self.slow else {
            return true;
        };
        if mark.is_some() && slow.mark.is_some() && mark != slow.mark {
            self.slow = None;
            return true;
        }
        now.saturating_duration_since(slow.last_page) >= IDLE_PAGE_INTERVAL
    }

    /// Record a page that ended (or deferred) `ended` scopes. `wrapped` means
    /// the page found no more rows, so the cycle is complete.
    pub fn after_page(
        &mut self,
        ended: u64,
        wrapped: bool,
        mark: Option<i64>,
        now: std::time::Instant,
    ) {
        self.ended_in_cycle |= ended > 0;
        if let Some(slow) = &mut self.slow {
            slow.last_page = now;
        }
        if wrapped {
            if self.ended_in_cycle {
                self.slow = None;
            } else if self.slow.is_none() {
                self.slow = Some(SlowPace {
                    mark,
                    last_page: now,
                });
            }
            self.ended_in_cycle = false;
        }
    }
}

/// The current registration mark of `db`, or `None` if it can't be read.
async fn registration_mark(db: &Db) -> Option<i64> {
    let db = db.clone();
    tokio::task::spawn_blocking(move || {
        let conn = db.lock().ok()?;
        store::scope_registration_mark(&conn).ok()
    })
    .await
    .ok()
    .flatten()
}

pub fn report(metrics: &DispatchPathMetrics, mut stats: Stats) {
    stats.last_pass_at_ms = crate::db::access_grant_rows::now_ms();
    metrics
        .scope_descriptions
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .grant_sweep(stats);
}
