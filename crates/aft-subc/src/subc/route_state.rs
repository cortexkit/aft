//! Installed route identity and epoch checks, and teardown of route-owned state.

use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RouteChannel {
    pub channel: u16,
    pub epoch: u32,
}

impl fmt::Display for RouteChannel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}@{}", self.channel, self.epoch)
    }
}

#[derive(Debug)]
pub struct RouteIdentityData {
    pub output_scope: OnceLock<Arc<crate::output_store::OutputScope>>,
    pub root: ProjectRootId,
    /// Resolved scope workdir, or the daemon-filled root when no workdir is stamped.
    /// The daemon's project id is retained alongside it in `scope.project_id`;
    /// persisted state continues to use the root path, not that id.
    pub project_root: PathBuf,
    pub harness: String,
    pub session: String,
    pub role: tool_provider::RouteRole,
    pub trust: BindTrust,
    pub spawn_principal: AuthenticatedPrincipal,
    pub consumer_elicitation_capable: bool,
    pub held_reply: bool,
    pub held_update: bool,
    pub call_keepalive: bool,
    /// The consumer opted in to `tool.yield` when it opened the route (see
    /// `call_yield::consumer_reads_call_yield`).
    pub call_yield: bool,
    pub held_release: bool,
    pub tool_result_body: bool,
    /// `disabled_tools` resolved from the config files when this route bound.
    /// Every tool call on the route is checked against this snapshot, so a
    /// config edit applies to the next bind, not mid-session.
    pub disabled_tools: Arc<Vec<String>>,
    /// Work identity authenticated by the daemon when it binds this route.
    /// `owner` publishes work under a stable `ref`; `scope_epoch` distinguishes
    /// a new generation of that work from obsolete routes. Optional
    /// `attributes.agent_id` and `attributes.run_id` identify the agent and its
    /// codemode run; a worker run carries `attributes.on_behalf_of_agent`
    /// instead of `agent_id`, as attribution only. The GitHub CLI relay uses
    /// this identity for delegated bot writes; lifetime controls confirm the
    /// run ended before terminating processes.
    /// Absent on routes opened without a scope or by a daemon predating scopes.
    pub scope: Option<subc_protocol::scope::ScopeStamp>,
    pub call_mode: subc_protocol::call_mode::CallMode,
    /// Shared lifetime state for all routes carrying the same run scope.
    pub run_scope: OnceLock<Arc<run_scope::RunScope>>,
    /// Set by the route's first tool call, so the health counter of scoped
    /// routes that make tool calls counts each route once.
    pub made_tool_call: AtomicBool,
    /// Present only on the identity a codemode tool call runs under: the owner
    /// route the call takes its access from, the head agent's for an agent run
    /// or the worker's own for a worker run (see `codemode`). Routes in the
    /// route table never carry it.
    pub run_owner: Option<Arc<codemode::RunOwner>>,
}

impl RouteIdentityData {
    pub(super) fn log_session(&self) -> log_ctx::SessionContext {
        log_ctx::SessionContext::new(self.session.clone(), Some(&self.harness))
    }
}

impl Deref for RouteIdentity {
    type Target = RouteIdentityData;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

pub fn route_key(channel: u16, epoch: u32) -> RouteChannel {
    RouteChannel { channel, epoch }
}

pub(super) fn remove_installed_route(
    installed_epochs: &mut HashMap<u16, u32>,
    route: RouteChannel,
) {
    if installed_epochs.get(&route.channel).copied() == Some(route.epoch) {
        installed_epochs.remove(&route.channel);
    }
}

pub(super) fn ingress_route_should_be_processed(
    installed_epochs: &HashMap<u16, u32>,
    reclaimed_routes: &ReclaimedRoutes,
    frame: &Frame,
) -> bool {
    if frame.header.channel == 0
        || installed_epochs.get(&frame.header.channel).copied() == Some(frame.header.epoch)
    {
        return true;
    }

    // A late request for a reclaimed root reaches the normal unknown-route
    // handler, which returns the typed `route_reclaimed` error. Other stale or
    // never-installed generations remain silent so they cannot affect a newer
    // route or change the protocol's rejected-bind behavior.
    frame.header.ty == FrameType::Request
        && reclaimed_routes.contains(route_key(frame.header.channel, frame.header.epoch))
}

pub(super) fn route_removal_will_quiesce_root(
    root: &ProjectRootId,
    route: RouteChannel,
    root_channels: &HashMap<ProjectRootId, HashSet<RouteChannel>>,
    has_pending_bind: bool,
    replacement_root: Option<&ProjectRootId>,
) -> bool {
    let removes_last_route = root_channels
        .get(root)
        .is_some_and(|channels| channels.len() == 1 && channels.contains(&route));
    removes_last_route && !has_pending_bind && replacement_root != Some(root)
}

pub(super) fn should_quiesce_removed_root(
    root: &ProjectRootId,
    root_channels: &HashMap<ProjectRootId, HashSet<RouteChannel>>,
    has_pending_bind: bool,
    replacement_root: Option<&ProjectRootId>,
) -> bool {
    !root_channels.contains_key(root) && !has_pending_bind && replacement_root != Some(root)
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn teardown_installed_route(
    tx: &WriterSender,
    ledger: Option<&tool_provider::LedgerEdge>,
    run_scopes: Option<&run_scope::RunScopes>,
    metrics: &DispatchPathMetrics,
    executor: &Arc<Executor>,
    channel: RouteChannel,
    cancellation_reason: &str,
    goodbye_grace: bool,
    replacement_root: Option<&ProjectRootId>,
    installed_route_epochs: &mut HashMap<u16, u32>,
    routes: &mut HashMap<RouteChannel, RouteIdentity>,
    management_routes: &mut HashMap<RouteChannel, ManagementIdentity>,
    root_channels: &mut RootChannels,
    bg_subs: &mut HashMap<RouteChannel, BgSub>,
    bg_sub_by_session: &mut BgSubsBySession,
    bg_wake_pending: &mut BgWakePending,
    pending_bash_asks: &mut HashMap<ReverseCorrKey, PendingBashAsk>,
    live_roots: &mut HashMap<ProjectRootId, RootMeta>,
    route_bash_cancels: &mut HashMap<RouteChannel, bash::RouteBashCancel>,
    active_tool_calls: &ActiveToolCalls,
    pending_responses: &mut PendingSubcResponses,
    pending_binds: &mut HashMap<RouteChannel, PendingBind>,
    retry_buffer: &mut RetryBuffer,
    push_buffer: &mut PushBuffer,
    session_identity: &mut SessionIdentities,
    shutdown: &Arc<Notify>,
    tool_response_body_limit: usize,
    lifecycle_probe: Option<&SubcTestLifecycleProbe>,
    delivery: &RouteDeliverySessions,
) -> Result<(), SubcError> {
    if let Some(identity) = routes.get(&channel) {
        identity.mark_custody_route_closed();
        if let Some(closed) = identity.personal_route_closed() {
            closed.cancel();
        }
    }
    queued_call::close_admissions(channel, tx, metrics, ledger, run_scopes).await?;
    // A replacement project route keeps replayable calls, even those still
    // waiting in the executor. Release queued calls only when no project route
    // replaces the old handle. Custodied calls remain owned by the provider
    // regardless of replacement.
    if replacement_root.is_none() {
        let queued =
            queued_call::release_route(active_tool_calls, executor, channel, pending_responses);
        for (corr, request) in queued {
            let terminal = queued_call::released_frame(channel, corr, request)?;
            send_reliable_writer_frame(tx, metrics, terminal, "released queued call").await?;
        }
    }
    // Only the consumer's own close withdraws route-bound permission asks;
    // custody holds do not register for that signal. A higher-epoch allocation
    // is a new route handle. A transport drop never reaches here.
    if cancellation_reason == "Goodbye" {
        consent::note_route_closed(channel);
    }
    remove_installed_route(installed_route_epochs, channel);
    management_routes.remove(&channel);
    let bg_end_cause = match cancellation_reason {
        "Goodbye" => "goodbye",
        "higher-epoch RouteBind" => "higher-epoch",
        other => other,
    };
    end_bg_subscription(
        tx,
        metrics,
        bg_subs,
        bg_sub_by_session,
        bg_wake_pending,
        channel,
        routes.get(&channel),
        bg_end_cause,
    )
    .await?;
    // Losing a carrier route does not deny a held scoped shell call.
    // Keep its permission ask until the daemon confirms scope end, the
    // caller withdraws, or the ask expires.
    if routes
        .get(&channel)
        .is_none_or(|identity| identity.scope.is_none() || identity.personal_permissions())
    {
        settle_pending_bash_asks_for_route(
            tx,
            pending_bash_asks,
            channel,
            routes,
            live_roots,
            route_bash_cancels,
            shutdown,
            metrics,
        )
        .await?;
    }
    if let Some(cancel) = route_bash_cancels.remove(&channel) {
        cancel.token.cancel();
    }
    metrics.held_bash_calls.clear_progress_for_route(channel);
    pending_responses.end_route_watches(channel, active_tool_calls, metrics, ledger);
    for resolved in pending_responses.drain_route(channel, executor) {
        pending_responses
            .replies
            .deliver(
                tx,
                resolved,
                routes,
                live_roots,
                executor.as_ref(),
                active_tool_calls,
                shutdown,
                metrics,
                tool_response_body_limit,
            )
            .await?;
    }
    // AFT keeps registered native work across higher-epoch replacement using
    // its retained call/job records; the daemon does not preserve the old handle.
    // An explicit close keeps custodied calls and any replayable calls that
    // already started. Other pre-execution work must not retain scheduler
    // capacity or an epoch-reader admission.
    let work_disposition = if replacement_root.is_some() {
        RouteWorkDisposition::RetainForReplay
    } else {
        RouteWorkDisposition::RetainStartedForReplay
    };
    apply_route_work_disposition(
        active_tool_calls,
        executor,
        channel,
        work_disposition,
        cancellation_reason,
    );
    if let Some(pending) = pending_binds.get_mut(&channel) {
        pending.cancelled = true;
        let outcome = executor.cancel_job(&pending.bind_root_id, &pending.cancellation);
        log::debug!(
            "subc attach: cancelled pending RouteBind for route {} on {cancellation_reason} (configure job: {outcome:?})",
            channel.channel
        );
    }
    let migrated =
        push::migrate_retry_buffer_to_push_buffer(metrics, retry_buffer, channel, push_buffer);
    if let Some(identity) = routes.get(&channel).filter(|_| !goodbye_grace) {
        let has_pending_bind = pending_binds
            .values()
            .any(|pending| pending.bind_root_id == identity.root);
        if !live_roots
            .get(&identity.root)
            .is_some_and(|meta| !meta.project_holds.is_empty())
            && route_removal_will_quiesce_root(
                &identity.root,
                channel,
                root_channels,
                has_pending_bind,
                replacement_root,
            )
        {
            if let Some(ctx) = executor.actor_context(&identity.root) {
                // Fence deferred admissions before the final route disappears
                // from the loop-owned routing tables.
                ctx.mark_subc_unbound();
            }
        }
    }
    // This test-only delay lets the lifecycle probe verify that a queued rebind
    // cannot run before the route is removed and a completion is recorded for replay.
    delay_route_detach_for_test(lifecycle_probe).await;
    if let Some(identity) = remove_route_channel(routes, &mut root_channels.channels, channel) {
        project_folders::remove_route_hold(
            channel,
            live_roots,
            root_channels,
            pending_binds,
            executor,
        );
        metrics.completion_delivery.route_closed(channel);
        metrics.close_shell_reply_route(channel);
        let has_project_hold = live_roots
            .get(&identity.root)
            .is_some_and(|meta| !meta.project_holds.is_empty());
        let defer_quiesce =
            goodbye_grace && !has_project_hold && !root_channels.contains_key(&identity.root);
        if defer_quiesce {
            // Publish the route removal without enabling extra background
            // refresh for a root whose only routes were workers.
            route_delivery::publish_sessions(delivery, routes);
            // What its queries already resolved is written to the store while
            // the root can still run maintenance, not held until it is evicted.
            if let Some(ctx) = executor.actor_context(&identity.root) {
                ctx.publish_resolved_callgraph();
            }
        } else {
            route_delivery::sync_route_change(
                executor,
                delivery,
                routes,
                root_channels,
                &identity.root,
                metrics,
            );
        }
        if let Some(probe) = lifecycle_probe {
            probe.route_detached(channel, &identity.session);
        }
        let session_still_routed = routes
            .values()
            .any(|route| route.root == identity.root && route.session == identity.session);
        if !session_still_routed {
            session_identity.detach(&identity);
            if let Some(ctx) = executor.actor_context(&identity.root) {
                // The binding goes with the session's last route, but the edit
                // mode its runner head's catalog recorded stays in aft.db: the
                // head keeps that catalog when the route is reopened, and its
                // next call installs the binding again.
                ctx.hashline_bindings()
                    .teardown(identity.root.as_path(), &identity.session);
                let _ = ctx.release_backup_session_in_background(identity.session.clone());
            }
        }
        if migrated > 0 {
            log::debug!(
                "subc attach: migrated {migrated} retry-buffered reliable Push frame(s) from route {} into detach replay",
                channel.channel
            );
        }
        if let Some(meta) = live_roots.get_mut(&identity.root) {
            if defer_quiesce {
                meta.goodbye_quiesce_at.get_or_insert_with(|| {
                    tokio::time::Instant::now() + root_quiesce::GOODBYE_QUIESCE_GRACE
                });
            }
            meta.route_activity.remove(&channel);
            let idle_for = meta.last_touched.elapsed();
            meta.note_activity();
            log::debug!(
                "subc attach: route {} torn down for root {} harness {} session {} (last touched {:?} ago)",
                channel.channel,
                identity.root.as_path().display(),
                identity.harness,
                identity.session,
                idle_for
            );
        } else {
            log::debug!(
                "subc attach: route {} torn down for root {} harness {} session {}",
                channel.channel,
                identity.root.as_path().display(),
                identity.harness,
                identity.session
            );
        }
        if !defer_quiesce
            && !has_project_hold
            && root_channels.release_if_unbound(&identity.root, pending_binds, replacement_root)
        {
            quiesce_unbound_root(&identity.root, live_roots, executor);
        }
    } else {
        if migrated > 0 {
            log::debug!(
                "subc attach: migrated {migrated} retry-buffered reliable Push frame(s) from unbound route {} into detach replay",
                channel.channel
            );
        }
        log::debug!("subc attach: unbound route {} torn down", channel.channel);
    }
    Ok(())
}

async fn delay_route_detach_for_test(lifecycle_probe: Option<&SubcTestLifecycleProbe>) {
    if lifecycle_probe.is_none() {
        return;
    }
    let Some(delay) = std::env::var("AFT_TEST_SUBC_ROUTE_DETACH_DELAY_MS")
        .ok()
        .and_then(|raw| raw.parse::<u64>().ok())
    else {
        return;
    };
    tokio::time::sleep(Duration::from_millis(delay)).await;
}
