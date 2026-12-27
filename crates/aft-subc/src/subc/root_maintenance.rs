//! Per-root state, maintenance job scheduling, and identity replay binds.

use super::*;

/// Limit maintenance submissions per tick so background drains cannot delay
/// control-plane work such as completed RouteBind acknowledgements.
///
/// The decomposed maintenance pass charges this budget by Mutating job, not by
/// root. Size the default burst for one maintenance pass over eight live roots,
/// while follow-up batches still re-enter the capped queue instead of bypassing
/// the budget.
pub(super) const MAINTENANCE_SUBMIT_BUDGET: usize = INITIAL_MAINTENANCE_DRAIN_KINDS.len() * 8;
const INITIAL_MAINTENANCE_DRAIN_KINDS: [MaintenanceDrainKind; 5] = [
    MaintenanceDrainKind::Watcher,
    MaintenanceDrainKind::Lsp,
    MaintenanceDrainKind::ConfigureTail,
    MaintenanceDrainKind::CompletionDrains,
    MaintenanceDrainKind::ConfigReload,
];
/// Most configure tails (the post-bind catch-up: artifact load starts, symbol
/// prewarm, storage sweeps, watcher start) running at once across every root.
/// After a daemon restart every session rebinds within a few minutes; without
/// a cap each root's tail started as soon as its bind acked and they all
/// competed for CPU and disk together. The executor already runs at most
/// `maintenance_cap` maintenance jobs (6 on the default 8-worker pool); 4 keeps
/// two of those slots for other roots' watcher, LSP and completion drains
/// while a burst of tails drains.
pub(super) const CONFIGURE_TAIL_CONCURRENCY: usize = 4;
/// Most configure tails a single maintenance tick (every 250 ms) may start, so
/// a burst of binds is admitted a few roots at a time even while tails finish
/// quickly.
///
/// Measured on a 40-root restart-shaped burst of real tails on small git roots
/// (8-worker pool, `configure_tail_burst_measurement_*`, three runs each), the
/// median time to the last root's watcher start was 3.4 s uncapped, 5.2 s at
/// (4 concurrent, 4 per tick), 6.4 s at (6, 6) and 6.5 s at (4, 2). With small
/// tails the per-tick limit sets a floor of `roots / per_tick` ticks, so 4 per
/// tick halves the floor of 2 per tick at the same concurrency.
pub(super) const CONFIGURE_TAIL_ADMISSIONS_PER_TICK: usize = 4;

/// Admission limits for configure tails; production always uses
/// [`ConfigureTailLimits::PRODUCTION`].
#[derive(Clone, Copy, Debug)]
pub(super) struct ConfigureTailLimits {
    pub(super) concurrency: usize,
    pub(super) admissions_per_tick: usize,
}

impl ConfigureTailLimits {
    pub(super) const PRODUCTION: Self = Self {
        concurrency: CONFIGURE_TAIL_CONCURRENCY,
        admissions_per_tick: CONFIGURE_TAIL_ADMISSIONS_PER_TICK,
    };
}
#[cfg(test)]
pub(super) const INITIAL_MAINTENANCE_JOB_COUNT: usize = INITIAL_MAINTENANCE_DRAIN_KINDS.len();

#[cfg(test)]
#[path = "root_maintenance_order_tests.rs"]
mod order_tests;

#[derive(Debug)]
/// Per-root route metadata owned by the subc loop. The `active_bash_waits` field
/// counts detached bash processes that are still being observed for this root.
/// Any future logic that evicts roots based on idle time must not evict a root
/// while this count is greater than zero, because a foreground bash response may
/// still arrive later.
pub struct RootMeta {
    pub(super) maintenance_pending: bool,
    pub(super) maintenance_jobs_in_flight: usize,
    pub(super) maintenance_queued_kinds: VecDeque<MaintenanceDrainKind>,
    maintenance_last_submitted: Option<Instant>,
    pub(super) maintenance_poisoned: bool,
    pub(super) last_touched: Instant,
    /// The request stamp whose idle views have already been released.
    pub(super) views_released_for_request_at: Option<Instant>,
    /// Tool demand clocks; unlike last_touched, polling and teardown do not reset them.
    pub(super) last_tool_call: Option<Instant>,
    pub(super) route_activity: HashMap<RouteChannel, route_census::RouteActivity>,
    pub(super) diagnostics_on_edit: bool,
    pub(super) active_bash_waits: usize,
    pub(super) idle_artifacts_evicted: bool,
    pub(super) idle_release_context: std::sync::Weak<AppContext>,
    pub(super) unbound_quiesced: bool,
    pub(super) goodbye_quiesce_at: Option<tokio::time::Instant>,
    pub(super) consecutive_missing_sweeps: u8,
    /// The newest [`RootPresence`] generation already counted in
    /// `consecutive_missing_sweeps`, so a probe result is counted once even
    /// when several sweeps run before the next probe finishes.
    pub(super) presence_generation_seen: u64,
    /// Set while a background thread terminates this deleted root's bash
    /// tasks. The kill waits out signal grace periods, so it never runs on
    /// the frame loop; the reaper retains the root until it finishes.
    pub(super) reclaim_kill_in_flight: Option<Arc<AtomicBool>>,
    /// Minimum spacing between kill submissions, including failed spawns and
    /// kills that leave surviving processes. Sweeps must not create a thread
    /// on every tick while a process cannot be terminated.
    pub(super) reclaim_kill_submitted_at: Option<Instant>,
    /// When the idle reaper last submitted the unbound-teardown persist for
    /// this root. Sweeps run every few hundred milliseconds, so a persist that
    /// could not clear its blocker (cache lock contention, a failed write) is
    /// retried at most once per [`UNBOUND_TEARDOWN_PERSIST_RETRY`].
    pub(super) teardown_persist_submitted_at: Option<Instant>,
    /// Label of the blocker last logged for a root retained past its idle
    /// TTL, so each distinct retention reason is logged once.
    pub(super) ttl_retention_logged: Option<&'static str>,
    /// A ConfigureTail drain for this root is submitted and has not completed.
    /// Counted across roots against `CONFIGURE_TAIL_CONCURRENCY`.
    pub(super) configure_tail_in_flight: bool,
    /// Cancellation for the background identity retry's replayed bind while
    /// it is queued or running. Maintenance treats the root as having a bind
    /// in flight, and quiescing the root cancels it, as route teardown
    /// cancels a route's own pending bind.
    pub(super) identity_replay: Option<JobCancellation>,
    pub(super) project_holds: HashMap<RouteChannel, project_folders::RouteHold>,
    pub(super) project_owner: Option<RouteChannel>,
    pub(super) project_bind: Option<project_folders::Bind>,
    pub(super) project_meaning: Option<project_folders::MeaningHold>,
    pub(super) project_retry_at: Option<Instant>,
}

pub(super) struct MaintenanceCompletion {
    pub(super) root_id: ProjectRootId,
    pub(super) kind: MaintenanceDrainKind,
    pub(super) response: Response,
    pub(super) empty_bg_sessions: Vec<(crate::bash_background::TaskIdentity, u64)>,
    pub(super) unacked_bg_keys: Option<HashSet<String>>,
    pub(super) requeue_kind: Option<MaintenanceDrainKind>,
    pub(super) diagnostics_on_edit: Option<bool>,
    /// A bind the identity retry found ready to replay; the loop submits it
    /// as a route bind of this root.
    pub(super) identity_replay: Option<crate::provisional_identity_retry::PreparedReplay>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MaintenanceDrainKind {
    Watcher,
    Lsp,
    ConfigureTail,
    CompletionDrains,
    /// Re-read the root's config files after an edit and apply the keys that
    /// may change while the root stays bound (`crate::config_live`).
    ConfigReload,
}

impl MaintenanceDrainKind {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Watcher => "watcher",
            Self::Lsp => "lsp",
            Self::ConfigureTail => "configure-tail",
            Self::CompletionDrains => "completion-drains",
            Self::ConfigReload => "config-reload",
        }
    }
}

#[derive(Debug, Default)]
pub(super) struct MaintenanceJobOutcome {
    empty_bg_sessions: Vec<(crate::bash_background::TaskIdentity, u64)>,
    unacked_bg_keys: Option<HashSet<String>>,
    requeue_kind: Option<MaintenanceDrainKind>,
    /// The root's `lsp.diagnostics_on_edit` after a config reload, which the
    /// route loop keeps its own copy of for tool calls.
    diagnostics_on_edit: Option<bool>,
    /// See [`MaintenanceCompletion::identity_replay`].
    pub(super) identity_replay: Option<crate::provisional_identity_retry::PreparedReplay>,
}

impl RootMeta {
    pub(super) fn new(now: Instant) -> Self {
        Self {
            maintenance_pending: false,
            maintenance_jobs_in_flight: 0,
            maintenance_queued_kinds: VecDeque::new(),
            maintenance_last_submitted: None,
            maintenance_poisoned: false,
            last_touched: now,
            views_released_for_request_at: None,
            last_tool_call: None,
            route_activity: HashMap::new(),
            diagnostics_on_edit: false,
            active_bash_waits: 0,
            idle_artifacts_evicted: false,
            idle_release_context: std::sync::Weak::new(),
            unbound_quiesced: false,
            goodbye_quiesce_at: None,
            consecutive_missing_sweeps: 0,
            presence_generation_seen: 0,
            reclaim_kill_in_flight: None,
            reclaim_kill_submitted_at: None,
            teardown_persist_submitted_at: None,
            ttl_retention_logged: None,
            configure_tail_in_flight: false,
            identity_replay: None,
            project_holds: HashMap::new(),
            project_owner: None,
            project_bind: None,
            project_meaning: None,
            project_retry_at: None,
        }
    }

    pub(super) fn note_activity(&mut self) {
        self.last_touched = Instant::now();
    }

    pub(super) fn reactivate_bound(&mut self) {
        self.note_activity();
        self.idle_artifacts_evicted = false;
        self.idle_release_context = std::sync::Weak::new();
        self.unbound_quiesced = false;
        self.goodbye_quiesce_at = None;
        self.teardown_persist_submitted_at = None;
        self.ttl_retention_logged = None;
    }
}

pub(super) fn due_maintenance_jobs(
    live_roots: &mut HashMap<ProjectRootId, RootMeta>,
    executor: Option<&Executor>,
    bg_sub_by_session: &BgSubsBySession,
    bg_wake_pending: &BgWakePending,
    budget: usize,
    pending_bind_roots: &HashSet<ProjectRootId>,
) -> (Vec<(ProjectRootId, MaintenanceDrainKind)>, bool) {
    due_maintenance_jobs_with_tail_limits(
        live_roots,
        executor,
        bg_sub_by_session,
        bg_wake_pending,
        budget,
        pending_bind_roots,
        ConfigureTailLimits::PRODUCTION,
    )
}

pub(super) fn due_maintenance_jobs_with_tail_limits(
    live_roots: &mut HashMap<ProjectRootId, RootMeta>,
    executor: Option<&Executor>,
    bg_sub_by_session: &BgSubsBySession,
    bg_wake_pending: &BgWakePending,
    budget: usize,
    pending_bind_roots: &HashSet<ProjectRootId>,
    tail_limits: ConfigureTailLimits,
) -> (Vec<(ProjectRootId, MaintenanceDrainKind)>, bool) {
    // Probe in admission order: reaching the budget stops probing later roots.
    // A probe that cannot acquire a subsystem lock can itself cause a drain,
    // so probing earlier would change which jobs use the budget.
    let mut roots = Vec::with_capacity(live_roots.len());
    let mut tails_in_flight = 0;
    for (root_id, meta) in live_roots.iter() {
        tails_in_flight += usize::from(meta.configure_tail_in_flight);
        roots.push((meta.maintenance_last_submitted, root_id.clone()));
    }
    roots.sort_unstable_by(|(left_last, left), (right_last, right)| {
        left_last
            .cmp(right_last)
            .then_with(|| left.as_path().cmp(right.as_path()))
    });
    admit_maintenance_jobs(
        roots.into_iter().map(|(_, root)| root),
        live_roots,
        executor,
        bg_sub_by_session,
        bg_wake_pending,
        budget,
        pending_bind_roots,
        tail_limits,
        tails_in_flight,
    )
}

#[allow(clippy::too_many_arguments)]
fn admit_maintenance_jobs(
    roots: impl IntoIterator<Item = ProjectRootId>,
    live_roots: &mut HashMap<ProjectRootId, RootMeta>,
    executor: Option<&Executor>,
    bg_sub_by_session: &BgSubsBySession,
    bg_wake_pending: &BgWakePending,
    budget: usize,
    pending_bind_roots: &HashSet<ProjectRootId>,
    tail_limits: ConfigureTailLimits,
    mut tails_in_flight: usize,
) -> (Vec<(ProjectRootId, MaintenanceDrainKind)>, bool) {
    let mut jobs = Vec::new();
    let mut deferred = false;
    let mut tails_admitted = 0usize;
    for root_id in roots {
        let Some(meta) = live_roots.get_mut(&root_id) else {
            continue;
        };
        if meta.maintenance_poisoned {
            continue;
        }

        if pending_bind_roots.contains(&root_id) {
            if meta.maintenance_pending || !meta.maintenance_queued_kinds.is_empty() {
                deferred = true;
            }
            continue;
        }

        if !meta.maintenance_pending {
            if jobs.len() >= budget {
                deferred = true;
                continue;
            }
            // Only enqueue kinds with pending work. Probes are cheap and
            // fail-open (contended sources count as pending), so an idle root
            // costs four probes per tick instead of four dispatched jobs.
            let executor_actor_context =
                match executor.map(|executor| executor.try_actor_context(&root_id)) {
                    Some(Some(ctx)) => ctx,
                    // The scheduler is busy: defer this root and probe it on
                    // the next maintenance tick.
                    Some(None) => {
                        deferred = true;
                        continue;
                    }
                    None => None,
                };
            let root_has_pending_bg_wake =
                bg_sub_by_session.iter().any(|((sub_root, _), channels)| {
                    sub_root == &root_id
                        && channels
                            .iter()
                            .any(|channel| bg_wake_pending.contains_key(channel))
                });
            let kinds_with_work: Vec<MaintenanceDrainKind> = match executor_actor_context {
                Some(ctx) => INITIAL_MAINTENANCE_DRAIN_KINDS
                    .into_iter()
                    .filter(|kind| {
                        // While no route is bound, finish configure work the
                        // bind already scheduled without discovering new jobs.
                        if meta.goodbye_quiesce_at.is_some()
                            && *kind != MaintenanceDrainKind::ConfigureTail
                        {
                            return false;
                        }
                        if meta.unbound_quiesced && !matches!(kind, MaintenanceDrainKind::Lsp) {
                            return false;
                        }
                        match kind {
                            // A Tier-2 refresh that comes due while this root
                            // sits quiet has no other pump: the refresh
                            // scheduler is ticked only from the watcher drain,
                            // so gating the drain on watcher paths alone would
                            // leave a due refresh waiting for the next file
                            // change.
                            MaintenanceDrainKind::Watcher => {
                                ctx.watcher_drain_has_work() || ctx.tier2_refresh_dispatch_due()
                            }
                            MaintenanceDrainKind::Lsp => ctx.lsp_drain_has_work(),
                            MaintenanceDrainKind::ConfigureTail => ctx.configure_tail_has_work(),
                            // Every CompletionDrains source is visible at this enqueue site:
                            // AppContext probes completion queues, this loop owns bg wakes,
                            // and queued continuations bypass probing via maintenance_pending.
                            // New drain sources must expose a probe here rather than making
                            // every subscribed root fail open again.
                            MaintenanceDrainKind::CompletionDrains => {
                                root_has_pending_bg_wake || ctx.completion_drains_have_work()
                            }
                            MaintenanceDrainKind::ConfigReload => ctx.config_live().reload_due(),
                        }
                    })
                    .collect(),
                None if meta.unbound_quiesced || meta.goodbye_quiesce_at.is_some() => Vec::new(),
                // No context handle (actor gone mid-tick): enqueue everything.
                None => INITIAL_MAINTENANCE_DRAIN_KINDS.to_vec(),
            };
            if kinds_with_work.is_empty() {
                continue;
            }
            meta.maintenance_pending = true;
            meta.maintenance_queued_kinds.extend(kinds_with_work);
        }

        let mut held_tail = false;
        while let Some(kind) = meta.maintenance_queued_kinds.pop_front() {
            if jobs.len() >= budget {
                meta.maintenance_queued_kinds.push_front(kind);
                deferred = true;
                break;
            }
            if kind == MaintenanceDrainKind::ConfigureTail {
                if tails_in_flight >= tail_limits.concurrency
                    || tails_admitted >= tail_limits.admissions_per_tick
                {
                    // Hold only the tail; this root's other drains still run.
                    held_tail = true;
                    deferred = true;
                    continue;
                }
                tails_in_flight += 1;
                tails_admitted += 1;
                meta.configure_tail_in_flight = true;
            }
            meta.maintenance_jobs_in_flight += 1;
            meta.maintenance_last_submitted = Some(Instant::now());
            jobs.push((root_id.clone(), kind));
        }
        if held_tail {
            meta.maintenance_queued_kinds
                .push_front(MaintenanceDrainKind::ConfigureTail);
        }

        meta.maintenance_pending =
            meta.maintenance_jobs_in_flight > 0 || !meta.maintenance_queued_kinds.is_empty();
    }

    (jobs, deferred)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn submit_due_maintenance_jobs(
    executor: &Arc<Executor>,
    live_roots: &mut HashMap<ProjectRootId, RootMeta>,
    pending_binds: &HashMap<RouteChannel, PendingBind>,
    bg_sub_by_session: &BgSubsBySession,
    bg_wake_pending: &BgWakePending,
    bg_wake_epoch: &HashMap<(ProjectRootId, crate::bash_background::TaskIdentity), u64>,
    maintenance_tx: &mpsc::Sender<MaintenanceCompletion>,
    metrics: &Arc<DispatchPathMetrics>,
) {
    let pending_bind_roots = roots_with_bind_in_flight(pending_binds, live_roots);
    let (due_jobs, deferred_jobs) = due_maintenance_jobs(
        live_roots,
        Some(executor),
        bg_sub_by_session,
        bg_wake_pending,
        MAINTENANCE_SUBMIT_BUDGET,
        &pending_bind_roots,
    );
    if deferred_jobs {
        metrics
            .maintenance_budget_deferrals
            .fetch_add(1, Ordering::Relaxed);
    }
    for (root_id, kind) in due_jobs {
        let bg_sessions_to_check = if kind == MaintenanceDrainKind::CompletionDrains {
            bg_sub_by_session
                .iter()
                .filter_map(|((root, session), _)| {
                    if root == &root_id {
                        Some((
                            session.clone(),
                            bg_wake_epoch
                                .get(&(root_id.clone(), session.clone()))
                                .copied()
                                .unwrap_or(0),
                        ))
                    } else {
                        None
                    }
                })
                .collect()
        } else {
            Vec::new()
        };
        submit_maintenance_job(
            executor,
            root_id,
            kind,
            bg_sessions_to_check,
            maintenance_tx,
            metrics,
        );
    }
}

pub(super) fn should_requiesce_after_maintenance(
    meta: &RootMeta,
    completed_kind: MaintenanceDrainKind,
    bind_pending: bool,
) -> bool {
    meta.unbound_quiesced && completed_kind != MaintenanceDrainKind::Lsp && !bind_pending
}

pub(super) fn note_maintenance_completion(
    meta: &mut RootMeta,
    requeue_kind: Option<MaintenanceDrainKind>,
    fatal: bool,
    defer_requeue: bool,
) {
    if fatal {
        meta.maintenance_poisoned = true;
    }

    if let Some(kind) = requeue_kind.filter(|_| !meta.maintenance_poisoned && !defer_requeue) {
        meta.maintenance_queued_kinds.push_back(kind);
    }

    meta.maintenance_jobs_in_flight = meta.maintenance_jobs_in_flight.saturating_sub(1);
    meta.maintenance_pending =
        meta.maintenance_jobs_in_flight > 0 || !meta.maintenance_queued_kinds.is_empty();
}

pub(super) fn record_bg_runtime_from_snapshots(
    metrics: &DispatchPathMetrics,
    subscriptions: usize,
    wake_pending: usize,
    unacked_keys_by_root: &HashMap<ProjectRootId, HashSet<String>>,
) {
    let unacked_total = unacked_keys_by_root
        .values()
        .flatten()
        .collect::<HashSet<_>>()
        .len();
    metrics.record_bg_runtime(subscriptions, wake_pending, unacked_total);
}

/// The ConfigureTail maintenance job: drain the root's configure tail, then,
/// once nothing of it is left, check the background identity retry. A retry
/// that finds aft.db free is handed back to the loop as a bind to submit, and
/// is never replayed inside this job: the job holds only the actor's read
/// gate, while a configure that changes the root must run as its exclusive
/// writer (see `crate::provisional_identity_retry`).
pub(super) fn run_configure_tail_maintenance(ctx: &AppContext) -> MaintenanceJobOutcome {
    // Stepping aside leaves the rest parked on the context; the requeue (or
    // the next tick's tail probe) resumes it once the waiting writer has run.
    let stepped_aside = runtime_drain::drain_deferred_configure_maintenance_yielding(ctx);
    runtime_drain::drain_configure_warning_events(ctx);
    if !stepped_aside {
        aft_engine::data_layer::runtime::root_bound(ctx);
        aft_engine::data_layer::outline::root_bound(ctx, ctx.subc_lifecycle_admission());
    }
    let identity_replay = (!stepped_aside && ctx.configure_tail_idle())
        .then(|| crate::provisional_identity_retry::poll(ctx))
        .flatten();
    MaintenanceJobOutcome {
        requeue_kind: stepped_aside.then_some(MaintenanceDrainKind::ConfigureTail),
        identity_replay,
        ..MaintenanceJobOutcome::default()
    }
}

/// Submit a replayed bind exactly as the loop submits a route bind, so the
/// executor gives it a route bind's admission: a shared hold first, and the
/// exclusive writer barrier once configure asks to change the root. The
/// root's meta keeps the bind's cancellation while it is in flight, so
/// maintenance defers the root as for any bind in flight and quiescing the
/// root cancels it (`root_quiesce::quiesce_root`).
///
/// Like a route bind, a replay whose configure commits then runs the
/// standing half of the bind (`StandingActor::begin_session_bind`) before
/// its admission ends. The provisional bind claimed only the standing entry
/// for its own folder; once the identity settles, that step pauses every
/// standing entry sharing the settled key, such as a sibling checkout of the
/// same repository, so the two never publish into one index family.
pub(super) fn submit_identity_replay_bind(
    executor: &Executor,
    meta: &mut RootMeta,
    root_id: ProjectRootId,
    replay: crate::provisional_identity_retry::PreparedReplay,
    standing_actor: &Arc<standing::StandingActor>,
) -> oneshot::Receiver<Response> {
    let request_id = replay.request_id();
    let standing_actor = Arc::clone(standing_actor);
    let (completion, cancellation) = executor.submit_bind_cancellable_async(
        root_id,
        request_id,
        Arc::new(move |ctx| replay.run(ctx, |ctx| standing_actor.begin_session_bind(ctx))),
    );
    meta.identity_replay = Some(cancellation);
    completion
}

/// A replayed bind finished (completed, failed, or cancelled).
pub(super) struct IdentityReplayDone {
    pub(super) root_id: ProjectRootId,
    pub(super) session: String,
    pub(super) response: Response,
}

/// Settle the loop's record of a replayed bind. If the root quiesced while
/// the replay was in flight, quiesce it again, as the loop does for a route
/// bind whose route was torn down: a replay that sealed its commit before
/// the cancel landed may have opened semantic admission for its session and
/// queued a configure tail, and an unbound root keeps neither.
pub(super) fn finish_identity_replay(
    done: &IdentityReplayDone,
    live_roots: &mut HashMap<ProjectRootId, RootMeta>,
    routes: &HashMap<RouteChannel, RouteIdentity>,
    executor: &Arc<Executor>,
) {
    let Some(meta) = live_roots.get_mut(&done.root_id) else {
        return;
    };
    meta.identity_replay = None;
    if !done.response.success {
        log::debug!(
            "subc attach: identity retry bind for root {} did not complete: {}",
            done.root_id.as_path().display(),
            done.response.data
        );
    }
    if !meta.unbound_quiesced {
        return;
    }
    let session_routed = routes
        .values()
        .any(|route| route.root == done.root_id && route.session == done.session);
    if !session_routed {
        crate::semantic_admission::note_closed(&done.session, done.root_id.as_path());
    }
    quiesce_unbound_root(&done.root_id, live_roots, executor);
}

/// Roots with a bind in flight: a route's pending bind or a replayed bind
/// from the identity retry. Maintenance defers these roots and the idle
/// reaper retains them. Route-teardown quiesce decisions deliberately count
/// only route binds: a replay must not keep an unrouted root bound; it is
/// cancelled by that quiesce instead.
pub(super) fn roots_with_bind_in_flight(
    pending_binds: &HashMap<RouteChannel, PendingBind>,
    live_roots: &HashMap<ProjectRootId, RootMeta>,
) -> HashSet<ProjectRootId> {
    pending_binds
        .values()
        .map(|pending| pending.bind_root_id.clone())
        .chain(
            live_roots
                .iter()
                .filter(|(_, meta)| meta.identity_replay.is_some() || meta.project_bind.is_some())
                .map(|(root_id, _)| root_id.clone()),
        )
        .collect()
}

pub(super) fn submit_maintenance_job(
    executor: &Arc<Executor>,
    root_id: ProjectRootId,
    kind: MaintenanceDrainKind,
    bg_sessions_to_check: Vec<(crate::bash_background::TaskIdentity, u64)>,
    completion_tx: &mpsc::Sender<MaintenanceCompletion>,
    metrics: &Arc<DispatchPathMetrics>,
) {
    let request_id = format!(
        "subc-maintenance-drain-{}-{}",
        kind.label(),
        root_id.as_path().to_string_lossy()
    );
    let response_id = request_id.clone();
    let completion_root_id = root_id.clone();
    let maintenance_generation = executor
        .actor_context(&root_id)
        .map(|ctx| ctx.configure_generation())
        .unwrap_or(0);
    let (outcome_tx, outcome_rx) = oneshot::channel::<MaintenanceJobOutcome>();
    // Deferred drains mutate subsystem state behind each subsystem's own lock.
    // Keeping every drain on MaintenanceCommit lets interactive reads and lazy
    // HeavyInit queries run while maintenance converges after the bind ack.
    let lane = Lane::MaintenanceCommit;
    let job: crate::context::ExecutorJob = Box::new(move |ctx: &AppContext| {
        let outcome = match kind {
            MaintenanceDrainKind::Watcher => {
                let drained = runtime_drain::drain_watcher_events_bounded(
                    ctx,
                    runtime_drain::WATCHER_PATH_DRAIN_BATCH_CAP,
                );
                MaintenanceJobOutcome {
                    empty_bg_sessions: Vec::new(),
                    unacked_bg_keys: None,
                    requeue_kind: drained.has_more.then_some(kind),
                    diagnostics_on_edit: None,
                    identity_replay: None,
                }
            }
            MaintenanceDrainKind::Lsp => {
                let drained = runtime_drain::drain_lsp_events_bounded(
                    ctx,
                    runtime_drain::LSP_EVENT_DRAIN_BATCH_CAP,
                );
                MaintenanceJobOutcome {
                    empty_bg_sessions: Vec::new(),
                    unacked_bg_keys: None,
                    // Contention has more possible work but no progress. The
                    // next maintenance tick probes again; only a successful
                    // partial batch needs an immediate continuation.
                    requeue_kind: (drained.has_more && drained.processed > 0).then_some(kind),
                    diagnostics_on_edit: None,
                    identity_replay: None,
                }
            }
            MaintenanceDrainKind::ConfigureTail => run_configure_tail_maintenance(ctx),
            MaintenanceDrainKind::CompletionDrains => {
                runtime_drain::drain_inspect_events_for_generation(ctx, maintenance_generation);
                let empty_bg_sessions = bg_sessions_to_check
                    .into_iter()
                    .filter(|(session, _)| {
                        !ctx.bash_background()
                            .has_unacked_wakes_for_identity(session)
                    })
                    .collect();
                MaintenanceJobOutcome {
                    empty_bg_sessions,
                    unacked_bg_keys: Some(ctx.bash_background().unacked_wake_keys()),
                    requeue_kind: None,
                    diagnostics_on_edit: None,
                    identity_replay: None,
                }
            }
            MaintenanceDrainKind::ConfigReload => {
                // Only a root still bound at the generation this job was
                // queued for reloads; an unbinding root keeps the request
                // pending and picks the edit up at its next bind anyway.
                let reloaded = ctx
                    .run_if_subc_bound_generation(maintenance_generation, || {
                        crate::config_live::drain_config_reload(ctx)
                    })
                    .flatten()
                    .is_some_and(|outcome| {
                        matches!(outcome, crate::config_live::ReloadOutcome::Reloaded { .. })
                    });
                MaintenanceJobOutcome {
                    diagnostics_on_edit: reloaded
                        .then(|| ctx.config_unpinned().diagnostics_on_edit),
                    ..MaintenanceJobOutcome::default()
                }
            }
        };
        let requeued = outcome.requeue_kind.is_some();
        let _ = outcome_tx.send(outcome);
        Response::success(
            response_id,
            json!({ "drained": true, "kind": kind.label(), "requeued": requeued }),
        )
    });
    let rx = match kind {
        MaintenanceDrainKind::Watcher => executor.submit_coalescable_maintenance_async(
            root_id,
            lane,
            request_id.clone(),
            crate::executor::MaintenanceCoalesceKey::WatcherDrain,
            job,
        ),
        MaintenanceDrainKind::Lsp => executor.submit_coalescable_maintenance_async(
            root_id,
            lane,
            request_id.clone(),
            crate::executor::MaintenanceCoalesceKey::LspDrain,
            job,
        ),
        MaintenanceDrainKind::ConfigReload => executor.submit_coalescable_maintenance_async(
            root_id,
            lane,
            request_id.clone(),
            crate::executor::MaintenanceCoalesceKey::ConfigReload,
            job,
        ),
        MaintenanceDrainKind::ConfigureTail | MaintenanceDrainKind::CompletionDrains => {
            executor.submit_maintenance_async(root_id, lane, request_id.clone(), job)
        }
    };
    let completion_tx = completion_tx.clone();
    let completion_metrics = Arc::clone(metrics);
    tokio::spawn(async move {
        let _response_task = ResponseTaskGuard::new(&completion_metrics);
        let response = await_executor_response(rx, request_id).await;
        let outcome = outcome_rx.await.unwrap_or_default();
        let _ = send_counted_channel(
            &completion_tx,
            &completion_metrics.maintenance_queued,
            MaintenanceCompletion {
                root_id: completion_root_id,
                kind,
                response,
                empty_bg_sessions: outcome.empty_bg_sessions,
                unacked_bg_keys: outcome.unacked_bg_keys,
                requeue_kind: outcome.requeue_kind,
                diagnostics_on_edit: outcome.diagnostics_on_edit,
                identity_replay: outcome.identity_replay,
            },
        )
        .await;
    });
}
