//! Idle-root retention, deleted-root reclamation, and idle LSP cleanup.

use super::*;

/// Fallback unbound-root artifact TTL when a root has no actor config yet.
pub(super) const IDLE_ROOT_TTL: Duration = Duration::from_secs(30 * 60);

fn eviction_estimate_label(estimate: &crate::memory::MemoryEstimate) -> String {
    match estimate.estimated_bytes {
        Some(bytes) => format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0)),
        None if estimate.status == "busy" => "busy".to_string(),
        None => "not estimated".to_string(),
    }
}

fn optional_memory_label(bytes: Option<u64>) -> String {
    bytes.map_or_else(
        || "not estimated".to_string(),
        |bytes| format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0)),
    )
}

pub(super) fn pressure_relief_label(relief: &crate::memory::AllocatorPressureRelief) -> String {
    format!(
        "; allocator pressure relief: RSS {} -> {} (dropped {}), phys footprint dropped {}, in-use {} -> {}, allocated {} -> {}, address-space slack {} -> {}, allocator accounting {:.1} MB ({})",
        optional_memory_label(relief.rss_before_bytes),
        optional_memory_label(relief.rss_after_bytes),
        optional_memory_label(relief.rss_drop_bytes),
        optional_memory_label(relief.phys_footprint_drop_bytes),
        optional_memory_label(relief.allocator_before.bytes_in_use),
        optional_memory_label(relief.allocator_after.bytes_in_use),
        optional_memory_label(relief.allocator_before.size_allocated),
        optional_memory_label(relief.allocator_after.size_allocated),
        optional_memory_label(relief.allocator_before.retained_slack_bytes),
        optional_memory_label(relief.allocator_after.retained_slack_bytes),
        relief.allocator_accounting_bytes as f64 / (1024.0 * 1024.0),
        relief.allocator_accounting_source,
    )
}

fn idle_root_eviction_message(
    root_id: &ProjectRootId,
    memory: &crate::memory::RootMemorySnapshot,
    pressure_relief: Option<&crate::memory::AllocatorPressureRelief>,
) -> String {
    // Bash, LSP, and parser state remain resident. The freed total is deliberately
    // only the known-byte portion of handles eviction actually drops.
    let freed_bytes = [
        &memory.semantic,
        &memory.trigram,
        &memory.symbols,
        &memory.callgraph,
        &memory.inspect,
    ]
    .iter()
    .filter_map(|estimate| estimate.estimated_bytes)
    .fold(0u64, u64::saturating_add);
    let mut message = format!(
        "evicted idle root {}: freed ~{:.1} MB (semantic {}, trigram {}, symbols {}, callgraph {}, inspect {}; retained: bash {}, lsp {}, parser_pool {})",
        root_id.as_path().display(),
        freed_bytes as f64 / (1024.0 * 1024.0),
        eviction_estimate_label(&memory.semantic),
        eviction_estimate_label(&memory.trigram),
        eviction_estimate_label(&memory.symbols),
        eviction_estimate_label(&memory.callgraph),
        eviction_estimate_label(&memory.inspect),
        eviction_estimate_label(&memory.bash),
        eviction_estimate_label(&memory.lsp),
        eviction_estimate_label(&memory.parser_pool),
    );
    if let Some(pressure_relief) = pressure_relief {
        message.push_str(&pressure_relief_label(pressure_relief));
    }
    message
}

/// The root's idle TTL, or `None` when the scheduler is too busy to answer
/// right now (callers treat the root as not yet idle).
pub(super) fn root_idle_ttl(executor: &Executor, root_id: &ProjectRootId) -> Option<Duration> {
    Some(
        executor
            .try_actor_context(root_id)?
            .map(|ctx| ctx.config().idle.root_ttl())
            .unwrap_or(IDLE_ROOT_TTL),
    )
}

pub(super) fn process_has_been_idle(
    now: Instant,
    live_roots: &HashMap<ProjectRootId, RootMeta>,
    executor: &Executor,
) -> bool {
    !live_roots.is_empty()
        && live_roots.iter().all(|(root_id, meta)| {
            root_idle_ttl(executor, root_id)
                .is_some_and(|ttl| now.saturating_duration_since(meta.last_touched) >= ttl)
                && meta.active_bash_waits == 0
                && !meta.maintenance_pending
                && meta.maintenance_queued_kinds.is_empty()
        })
}

fn allocator_pressure_relief_after_idle_sweep(
    now: Instant,
    live_roots: &HashMap<ProjectRootId, RootMeta>,
    executor: &Executor,
) -> Option<crate::memory::AllocatorPressureRelief> {
    if !process_has_been_idle(now, live_roots, executor)
        || live_roots
            .keys()
            .any(|root_id| match executor.try_actor_context(root_id) {
                Some(Some(ctx)) => ctx.try_artifact_eviction_blocker(true).is_some(),
                Some(None) => false,
                // A busy scheduler cannot vouch that nothing is in use.
                None => true,
            })
    {
        return None;
    }

    #[cfg(any(target_os = "macos", all(target_os = "linux", target_env = "gnu")))]
    {
        Some(crate::memory::relieve_allocator_pressure_after_idle_sweep())
    }
    #[cfg(not(any(target_os = "macos", all(target_os = "linux", target_env = "gnu"))))]
    {
        None
    }
}

/// Per-channel epoch watermarks for roots reclaimed without a client Goodbye.
/// The 16-bit channel space bounds this map, and no root identity or resource
/// handle is retained. It exists only so late requests receive a typed error.
#[derive(Debug, Default)]
pub struct ReclaimedRoutes {
    highest_epoch_by_channel: HashMap<u16, u32>,
}

pub(super) const ROUTE_RECLAIMED_MESSAGE: &str =
    "project root was removed; the route must be reopened with a fresh bind before retrying";

impl ReclaimedRoutes {
    pub(super) fn insert(&mut self, route: RouteChannel) {
        self.highest_epoch_by_channel
            .entry(route.channel)
            .and_modify(|epoch| *epoch = (*epoch).max(route.epoch))
            .or_insert(route.epoch);
    }

    pub(super) fn contains(&self, route: RouteChannel) -> bool {
        self.highest_epoch_by_channel
            .get(&route.channel)
            .is_some_and(|epoch| route.epoch <= *epoch)
    }
}

#[derive(Debug, Default)]
pub(super) struct IdleReapOutcome {
    pub(super) evicted: usize,
    pub(super) forgotten_deleted_roots: Vec<ProjectRootId>,
}

/// Minimum gap between unbound-teardown persist attempts for one root.
pub(super) const UNBOUND_TEARDOWN_PERSIST_RETRY: Duration = Duration::from_secs(60);

pub(super) const RECLAIM_KILL_RETRY: Duration = Duration::from_secs(30);

/// Count an unbound root retained past its idle TTL and log the reason once
/// per distinct blocker.
fn note_unbound_ttl_retention(
    root_id: &ProjectRootId,
    meta: &mut RootMeta,
    retention: UnboundRetention,
    census: &mut ReapBlockerCensus,
) {
    census.note_unbound_retained(retention);
    let label = retention.label();
    if meta.ttl_retention_logged != Some(label) {
        meta.ttl_retention_logged = Some(label);
        log::info!(
            "subc attach: unbound root {} is past its idle TTL but retained; blocker={}",
            root_id.as_path().display(),
            label
        );
    }
}

/// Queue the final artifact work for an unbound root past its idle TTL:
/// persist the search delta the way graceful shutdown does and drop inspect
/// completions nobody will drain. It runs as a maintenance job on the root's
/// actor, never on the transport loop, and bails out if the root was rebound
/// before it started. The reaper decides eviction on a later sweep, on the
/// transport loop that also owns route binds, so a rebind that lands while
/// this job runs always wins: the root then has a bound route and is skipped.
fn submit_unbound_teardown_persist(executor: &Executor, root_id: &ProjectRootId) {
    let request_id = format!(
        "subc-unbound-teardown-persist-{}",
        root_id.as_path().to_string_lossy()
    );
    let response_id = request_id.clone();
    let job: crate::context::ExecutorJob = Box::new(move |ctx: &AppContext| {
        let persisted = ctx.persist_unbound_artifacts_for_teardown();
        Response::success(response_id, json!({ "persisted": persisted }))
    });
    // The response only reports whether a delta was written; the next sweep
    // re-reads the blocker itself, so the receiver is not awaited.
    drop(executor.submit_unbound_teardown_async(root_id.clone(), request_id, job));
}

/// Tests reap with a presence probe taken synchronously, so each call sees
/// the filesystem as it is when the call is made.
#[cfg(test)]
pub(super) fn reap_idle_roots(
    now: Instant,
    live_roots: &mut HashMap<ProjectRootId, RootMeta>,
    pending_binds: &HashMap<RouteChannel, PendingBind>,
    root_channels: &HashMap<ProjectRootId, HashSet<RouteChannel>>,
    executor: &Arc<Executor>,
    metrics: &DispatchPathMetrics,
) -> IdleReapOutcome {
    static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);
    let presence = RootPresence::probe(
        NEXT_GENERATION.fetch_add(1, Ordering::Relaxed),
        live_roots.keys(),
    );
    reap_idle_roots_with_presence(
        now,
        live_roots,
        pending_binds,
        root_channels,
        executor,
        metrics,
        &presence,
    )
}

/// Retire deleted roots and evict idle unbound ones. This runs on the subc
/// frame loop, so nothing in it waits: directory checks come from `presence`
/// (probed off the loop), every lock it reads is try-locked with contention
/// treated as "busy, retry next sweep", and killing a deleted root's bash
/// tasks runs on a background thread.
pub(super) fn reap_idle_roots_with_presence(
    now: Instant,
    live_roots: &mut HashMap<ProjectRootId, RootMeta>,
    pending_binds: &HashMap<RouteChannel, PendingBind>,
    root_channels: &HashMap<ProjectRootId, HashSet<RouteChannel>>,
    executor: &Arc<Executor>,
    metrics: &DispatchPathMetrics,
    presence: &RootPresence,
) -> IdleReapOutcome {
    let pending_bind_roots = roots_with_bind_in_flight(pending_binds, live_roots);
    let mut census = ReapBlockerCensus::default();
    let mut candidates = Vec::new();

    for (root_id, meta) in live_roots.iter_mut() {
        let deleted = presence.update_absence(root_id, meta);
        let deletion_confirmed = meta.consecutive_missing_sweeps >= 2;
        let has_bound_route = !meta.project_holds.is_empty()
            || root_channels
                .get(root_id)
                .is_some_and(|channels| !channels.is_empty());
        let has_pending_bind = pending_bind_roots.contains(root_id);

        if deletion_confirmed {
            project_folders::reclaim_deleted_root(root_id, meta, pending_binds, executor);
        }

        // A connected route is not activity. Release only resident handles;
        // keep the actor and watcher so its next call takes the normal reload
        // path. Durable member deletion still rechecks every hold in retention.
        if !deleted
            && !has_pending_bind
            && meta.active_bash_waits == 0
            && !meta.maintenance_pending
            && meta.maintenance_queued_kinds.is_empty()
            && executor.try_actor_is_idle(root_id) == Some(true)
        {
            if let Some(Some(ctx)) = executor.try_actor_context(root_id) {
                if let Some((requested, hours)) = ctx.try_views_idle_request() {
                    let last_use = meta
                        .last_tool_call
                        .map_or(requested, |tool| tool.max(requested));
                    if meta.views_released_for_request_at != Some(last_use)
                        && now.saturating_duration_since(last_use)
                            >= Duration::from_secs(u64::from(hours) * 60 * 60)
                        && ctx.try_release_idle_checkout_views()
                    {
                        meta.views_released_for_request_at = Some(last_use);
                    }
                }
            }
        }

        if deleted {
            let mut retained = false;
            if !deletion_confirmed {
                census.absence_unconfirmed += 1;
                retained = true;
            }
            // Once absence is confirmed, the directory cannot serve this route
            // again. Neither a stale route nor the lack of normal unbind cleanup
            // justifies retaining the root; purge removes the route after retirement.
            if meta.active_bash_waits > 0 {
                census.bash_waits += 1;
                retained = true;
            }
            if meta.maintenance_pending {
                census.maintenance_pending += 1;
                retained = true;
            }
            if !meta.maintenance_queued_kinds.is_empty() {
                census.maintenance_queued += 1;
                retained = true;
            }
            if has_pending_bind {
                census.pending_binds += 1;
                retained = true;
            }
            match executor.try_actor_is_idle(root_id) {
                Some(true) => {}
                Some(false) => {
                    census.actor_busy += 1;
                    retained = true;
                }
                None => {
                    census.actor_state_busy += 1;
                    retained = true;
                }
            }
            if retained {
                census.deleted_retained += 1;
                continue;
            }
        } else {
            // Route teardown marks the lifecycle admission gate before the last
            // channel disappears. Requiring zero bound channels and a quiesced
            // lifecycle prevents a still-bound root from losing its watcher.
            // An evicted root may still owe part of its idle release: the
            // output filters stay while background task records remain, and
            // an evicted root is not reaped again, so retry here once the
            // records are gone.
            if meta.idle_artifacts_evicted && !has_bound_route && meta.unbound_quiesced {
                if let Some(ctx) = meta.idle_release_context.upgrade() {
                    ctx.retry_deferred_idle_release();
                }
            }
            if has_bound_route || !meta.unbound_quiesced || meta.idle_artifacts_evicted {
                continue;
            }
            if !has_pending_bind {
                if let Some(Some(ctx)) = executor.try_actor_context(root_id) {
                    ctx.release_superseded_overlay_in_background();
                }
            }
            // A busy scheduler leaves the TTL unknown; the next sweep decides.
            let Some(ttl) = root_idle_ttl(executor, root_id) else {
                continue;
            };
            if now.saturating_duration_since(meta.last_touched) < ttl {
                continue;
            }
            // The root is unbound and past its TTL, so anything that stops
            // eviction from here on is a retention the census must show.
            let retention = if meta.active_bash_waits > 0 {
                Some(UnboundRetention::BashWaits)
            } else if meta.maintenance_pending {
                Some(UnboundRetention::MaintenancePending)
            } else if !meta.maintenance_queued_kinds.is_empty() {
                Some(UnboundRetention::MaintenanceQueued)
            } else if has_pending_bind {
                Some(UnboundRetention::PendingBind)
            } else if executor.try_actor_is_idle(root_id) != Some(true) {
                // Includes the unbound-teardown persist while it is queued or
                // running, so that job is never submitted twice, and a
                // scheduler too busy to answer right now.
                Some(UnboundRetention::ActorBusy)
            } else {
                None
            };
            if let Some(retention) = retention {
                note_unbound_ttl_retention(root_id, meta, retention, &mut census);
                continue;
            }
        }
        candidates.push((root_id.clone(), deleted));
    }

    let mut reaped = Vec::new();
    let mut forgotten_deleted_roots = Vec::new();
    for (root_id, deleted) in candidates {
        let ctx = match executor.try_actor_context(&root_id) {
            Some(Some(ctx)) => ctx,
            Some(None) => {
                if deleted {
                    census.deleted_retained += 1;
                    census.actor_busy += 1;
                }
                continue;
            }
            None => {
                if deleted {
                    census.deleted_retained += 1;
                    census.actor_state_busy += 1;
                } else if let Some(meta) = live_roots.get_mut(&root_id) {
                    note_unbound_ttl_retention(
                        &root_id,
                        meta,
                        UnboundRetention::ActorBusy,
                        &mut census,
                    );
                }
                continue;
            }
        };
        // After two consecutive directory-absence probes confirm that the
        // root is gone, terminate its background tasks before checking the
        // artifact-eviction gate. The tasks can otherwise keep the root's
        // artifacts in use; cleanup first lets confirmed reclamation finish
        // without weakening the gate for unrelated active work. The kill
        // waits out each task's signal grace period, so it runs on its own
        // thread and the root is retained until it has finished.
        if deleted {
            if let Some(meta) = live_roots.get_mut(&root_id) {
                let kill_in_flight = Arc::clone(
                    meta.reclaim_kill_in_flight
                        .get_or_insert_with(|| Arc::new(AtomicBool::new(false))),
                );
                let retention = if kill_in_flight.load(Ordering::Acquire) {
                    Some(health::DeletedTaskRetention::KillInFlight)
                } else {
                    match ctx
                        .bash_background()
                        .try_has_reclaimable_tasks_for_root(&root_id)
                    {
                        Some(false) => None,
                        None => Some(health::DeletedTaskRetention::RegistryBusy),
                        Some(true) => {
                            let retry_due =
                                meta.reclaim_kill_submitted_at.is_none_or(|submitted| {
                                    now.saturating_duration_since(submitted) >= RECLAIM_KILL_RETRY
                                });
                            if retry_due && !kill_in_flight.swap(true, Ordering::AcqRel) {
                                meta.reclaim_kill_submitted_at = Some(now);
                                spawn_reclaimed_root_task_kill(&ctx, &root_id, kill_in_flight);
                                Some(health::DeletedTaskRetention::KillInFlight)
                            } else {
                                Some(health::DeletedTaskRetention::KillBackoff)
                            }
                        }
                    }
                };
                if let Some(retention) = retention {
                    census.note_deleted_task_retained(retention);
                    continue;
                }
            }
        }
        // A TTL-aged unbound root retained its watcher-derived pending paths
        // across the transient-unbind window. Strict gap invalidation subsumes
        // them, but every abort path must restore them because a rebind can
        // still happen until eviction commits.
        let Some(taken_pending) = ctx.try_take_pending_reconciliation_state() else {
            note_reap_lock_contended(&root_id, deleted, live_roots, &mut census);
            continue;
        };
        let taken_pending = Some(taken_pending);
        let blocker = if deleted {
            ctx.try_artifact_eviction_blocker_for_deleted_root(false, &root_id)
        } else {
            ctx.try_artifact_eviction_blocker(false)
        };
        if let Some(blocker) = blocker {
            if let Some(pending) = taken_pending {
                ctx.restore_pending_reconciliation_state_without_waiting(pending);
            }
            if deleted {
                census.deleted_retained += 1;
                census.artifact_eviction_blocked += 1;
            } else if let Some(meta) = live_roots.get_mut(&root_id) {
                note_unbound_ttl_retention(
                    &root_id,
                    meta,
                    UnboundRetention::Artifact(blocker),
                    &mut census,
                );
                // Nothing else runs artifact work for an unbound root, so a
                // blocker only a teardown job can clear (the unpersisted
                // search delta above all) would otherwise hold the root and
                // its watcher until rebind or daemon exit. The persist runs
                // on the root's maintenance lane, off this transport loop;
                // the next sweep evicts once the blocker is gone.
                let retry_due = meta.teardown_persist_submitted_at.is_none_or(|submitted| {
                    now.saturating_duration_since(submitted) >= UNBOUND_TEARDOWN_PERSIST_RETRY
                });
                if blocker.clearable_by_unbound_teardown() && retry_due {
                    meta.teardown_persist_submitted_at = Some(now);
                    submit_unbound_teardown_persist(executor, &root_id);
                }
            }
            continue;
        }
        let memory_before = ctx.memory_root_snapshot();
        let evicted = if deleted {
            ctx.try_evict_idle_artifacts_for_deleted_root(&root_id)
        } else {
            ctx.try_evict_idle_artifacts()
        };
        if !evicted {
            if let Some(pending) = taken_pending {
                ctx.restore_pending_reconciliation_state_without_waiting(pending);
            }
            if deleted {
                census.deleted_retained += 1;
                census.artifact_eviction_failed += 1;
            } else if let Some(meta) = live_roots.get_mut(&root_id) {
                note_unbound_ttl_retention(
                    &root_id,
                    meta,
                    UnboundRetention::ArtifactEvictionFailed,
                    &mut census,
                );
            }
            continue;
        }
        drop(taken_pending);
        ctx.stop_watcher_runtime_in_background();
        // Edits during watcher downtime are unobserved. Advance publication
        // epochs and force strict verification before any later warm reload.
        ctx.invalidate_artifacts_after_watcher_gap();

        if deleted {
            match executor.try_retire_idle_actor_in_background(&root_id) {
                Some(true) => {
                    // Removing a project's directory retires its local actor,
                    // not the daemon's worker session. If that session reconnects,
                    // its saved catalog settings must still be available.
                    live_roots.remove(&root_id);
                    forgotten_deleted_roots.push(root_id.clone());
                }
                Some(false) => {
                    census.deleted_retained += 1;
                    census.actor_busy += 1;
                }
                None => {
                    census.deleted_retained += 1;
                    census.actor_state_busy += 1;
                }
            }
        } else {
            if let Some(meta) = live_roots.get_mut(&root_id) {
                meta.idle_artifacts_evicted = true;
                meta.idle_release_context = Arc::downgrade(&ctx);
                meta.teardown_persist_submitted_at = None;
                meta.ttl_retention_logged = None;
            }
            ctx.release_idle_reopenable_resources_in_background();
        }
        reaped.push((root_id, memory_before));
    }

    // Emit-on-change: the census is on the health surface every sweep; the log
    // line is for transitions, including the one back to zero retained.
    let census_changed = metrics.record_reap(census);
    if census_changed {
        log::info!(
            "subc attach: retained {} deleted root(s) during idle reap; blockers={}; retained {} unbound root(s) past idle TTL; unbound_blockers={}",
            census.deleted_retained,
            census.blocker_histogram(),
            census.unbound_retained,
            census.unbound_histogram()
        );
    }

    let pressure_relief = (!reaped.is_empty())
        .then(|| allocator_pressure_relief_after_idle_sweep(now, live_roots, executor))
        .flatten();
    for (root_id, memory_before) in &reaped {
        log::info!(
            "{}",
            idle_root_eviction_message(root_id, memory_before, pressure_relief.as_ref())
        );
    }
    IdleReapOutcome {
        evicted: reaped.len(),
        forgotten_deleted_roots,
    }
}

/// Terminate a deleted root's background tasks on their own thread: each kill
/// waits out a signal grace period. `in_flight` is cleared when it finishes.
fn spawn_reclaimed_root_task_kill(
    ctx: &Arc<AppContext>,
    root_id: &ProjectRootId,
    in_flight: Arc<AtomicBool>,
) {
    let registry = ctx.bash_background().clone();
    let root_path = root_id.as_path().to_path_buf();
    let thread_flag = Arc::clone(&in_flight);
    let spawned = std::thread::Builder::new()
        .name("aft-reclaim-kill".to_owned())
        .spawn(move || {
            registry.kill_running_tasks_for_root(&root_path);
            thread_flag.store(false, Ordering::Release);
        });
    if spawned.is_err() {
        in_flight.store(false, Ordering::Release);
    }
}

/// Count a root the reaper could not decide because a lock it reads was
/// held: deleted roots in the census's artifact-blocked bucket, unbound roots
/// under the `lock_contended` retention reason.
fn note_reap_lock_contended(
    root_id: &ProjectRootId,
    deleted: bool,
    live_roots: &mut HashMap<ProjectRootId, RootMeta>,
    census: &mut ReapBlockerCensus,
) {
    if deleted {
        census.deleted_retained += 1;
        census.artifact_eviction_blocked += 1;
    } else if let Some(meta) = live_roots.get_mut(root_id) {
        note_unbound_ttl_retention(
            root_id,
            meta,
            UnboundRetention::Artifact(crate::context::ArtifactEvictionBlocker::LockContended),
            census,
        );
    }
}

/// Shut down individually idle language servers, independently of artifact
/// eviction and even while their root is bound and serving other packages.
///
/// `meta.last_touched` moves on every inbound tool call for a bound root
/// (`reactivate_bound` in the route-request handler) and on response delivery,
/// so whole-root idle shutdown does not mistake an active harness for idle.
pub(super) fn reap_idle_lsp_servers(
    now: Instant,
    live_roots: &HashMap<ProjectRootId, RootMeta>,
    executor: &Executor,
) {
    for (root_id, meta) in live_roots {
        // A busy scheduler skips the root until the next sweep.
        let Some(Some(ctx)) = executor.try_actor_context(root_id) else {
            continue;
        };
        crate::runtime_drain::shutdown_idle_lsp_at(&ctx, now, meta.last_touched);
    }
}

/// Forgets a project root whose directory is gone, together with every route
/// bound to it. The daemon counts each request open until it sees a terminal
/// frame for that request's corr. Return those terminals before any route
/// Goodbye so drain accounting settles before the daemon closes the routes and
/// tells carriers to reopen them. Held tool calls may already have run, so their
/// errors must not invite automatic retries; pending permission asks have not
/// dispatched a command and can safely be retried after a fresh bind.
/// The caller must queue every frame in order; dropping terminals can pin the
/// daemon's drain, and dropping Goodbyes leaves carriers holding dead routes.
#[allow(clippy::too_many_arguments)]
#[must_use = "queue the returned terminals and route Goodbyes in order to settle and close the routes"]
pub(super) fn purge_deleted_root_residents(
    root_id: &ProjectRootId,
    routes: &mut HashMap<RouteChannel, RouteIdentity>,
    root_channels: &mut RootChannels,
    installed_route_epochs: &mut HashMap<u16, u32>,
    route_bash_cancels: &mut HashMap<RouteChannel, bash::RouteBashCancel>,
    active_tool_calls: &ActiveToolCalls,
    executor: &Executor,
    retry_buffer: &mut RetryBuffer,
    reclaimed_routes: &mut ReclaimedRoutes,
    session_identity: &mut SessionIdentities,
    push_buffer: &mut PushBuffer,
    bg_subs: &mut HashMap<RouteChannel, BgSub>,
    bg_sub_by_session: &mut BgSubsBySession,
    bg_wake_pending: &mut BgWakePending,
    bg_wake_epoch: &mut HashMap<(ProjectRootId, crate::bash_background::TaskIdentity), u64>,
    pending_bash_asks: &mut HashMap<ReverseCorrKey, PendingBashAsk>,
    metrics: &DispatchPathMetrics,
    delivery: &RouteDeliverySessions,
) -> Vec<Frame> {
    push::purge_completion_root(metrics, root_id, push_buffer, retry_buffer);
    let mut terminals = Vec::new();
    let mut push_terminal = |built: Result<Frame, SubcError>| match built {
        Ok(frame) => terminals.push(frame),
        Err(error) => log::warn!("subc attach: failed to build root-reclaim terminal: {error}"),
    };
    let mut stale_routes = root_channels.get(root_id).cloned().unwrap_or_default();
    stale_routes.extend(
        routes
            .iter()
            .filter_map(|(route, identity)| (&identity.root == root_id).then_some(*route)),
    );
    stale_routes.extend(
        bg_sub_by_session
            .iter()
            .filter(|((root, _), _)| root == root_id)
            .flat_map(|(_, routes)| routes.iter().copied()),
    );
    stale_routes.extend(
        pending_bash_asks
            .values()
            .filter_map(|ask| (&ask.root == root_id).then_some(ask.route)),
    );

    for route in stale_routes.iter().copied() {
        metrics.held_bash_calls.clear_progress_for_route(route);
        reclaimed_routes.insert(route);
        remove_installed_route(installed_route_epochs, route);
        remove_route_channel(routes, &mut root_channels.channels, route);
        if let Some(cancel) = route_bash_cancels.remove(&route) {
            cancel.token.cancel();
        }
        for (corr, request) in
            abandon_route_tool_calls_for_reclaim(active_tool_calls, executor, route)
        {
            push_terminal(build_error_frame(
                request.ver,
                route.channel,
                route.epoch,
                corr,
                request.flags,
                "outcome_unknown_root_reclaimed",
                "project root was removed while the tool call was in flight; it may have run partly and must not be re-sent automatically",
            ));
        }
        retry_buffer.remove(&route);
        if let Some(sub) = bg_subs.remove(&route) {
            metrics.record_bg_subscription_ended(&sub.root, &sub.session, route, "root-reclaim");
            push_terminal(push::build_bg_stream_end(route, &sub));
        }
        bg_wake_pending.remove(&route);
    }
    root_channels.remove(root_id);
    session_identity.remove_root(root_id);
    push_buffer.retain(|key, _| &key.root != root_id);
    bg_wake_epoch.retain(|(root, _), _| root != root_id);
    pending_bash_asks.retain(|_, ask| {
        if &ask.root != root_id {
            return true;
        }
        push_terminal(build_error_frame(
            ask.tool_ver,
            ask.route.channel,
            ask.route.epoch,
            ask.tool_corr,
            ask.tool_flags,
            // The ask is stored before submit_deferred_bash, which runs only
            // after an allow reply. No command has started on this path.
            "route_reclaimed",
            ROUTE_RECLAIMED_MESSAGE,
        ));
        false
    });
    bg_sub_by_session.retain(|(root, _), _| root != root_id);
    route_delivery::publish_sessions(delivery, routes);
    route_delivery::sync_all_callgraph_refresh_policies(executor, routes, Some(root_id), None);

    log::info!(
        "subc attach: fully forgot deleted root {}; cause=absence_reclaim; ended {} held request(s)",
        root_id.as_path().display(),
        terminals.len()
    );
    // Close only after every held corr has its terminal, including permission
    // asks above. The daemon releases each binding and relays Goodbye to its
    // carrier, whose next call opens a fresh route instead of reusing this one.
    for route in stale_routes {
        match build_goodbye_frame(PROTOCOL_VERSION, route.channel, route.epoch, 0) {
            Ok(frame) => terminals.push(frame),
            Err(error) => {
                log::warn!("subc attach: failed to build root-reclaim route Goodbye: {error}")
            }
        }
    }
    terminals
}
