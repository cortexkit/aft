//! Channel-zero control handling and route bind admission, completion, and expiry.

use super::*;
use subc_protocol::scope::{ScopeKind, ScopeStamp};

/// Classify the daemon's verified stamp, not the consumer harness name.
pub(super) fn is_managed_chat_scope(scope: Option<&ScopeStamp>) -> bool {
    scope.is_some_and(|stamp| {
        !aft_base::scope_policy::is_personal_chat(stamp)
            && match stamp.kind {
                ScopeKind::Head | ScopeKind::Worker => true,
                ScopeKind::Ephemeral => {
                    stamp.attributes.run_id.is_some() || stamp.attributes.flow_id.is_some()
                }
                _ => false,
            }
    })
}

pub(super) const DISPATCH_PATH_BIND_WARN_AFTER: Duration = Duration::from_secs(6);
/// How long the subc daemon's bind relay waits for this module's RouteBind
/// answer before it fails the route.open itself with its own timeout.
pub(super) const DAEMON_BIND_RELAY_TIMEOUT: Duration = Duration::from_secs(12);
/// How long AFT lets a RouteBind's configure run before refusing the bind
/// with its own named error. It must expire early enough that the refusal
/// reaches the daemon before the daemon's relay gives up, or the caller sees
/// the daemon's generic timeout instead of AFT's reason. The 1.5 s margin
/// covers how the refusal travels: the overdue check runs on the
/// `DRAIN_TICK_PERIOD` (250 ms) tick, the frame then waits in the writer
/// queue behind frames already queued, crosses the socket, and the daemon's
/// relay clock started when it forwarded the bind, slightly before AFT
/// received it.
pub(super) const ROUTE_BIND_DEADLINE: Duration = Duration::from_millis(10_500);
const _: () = assert!(
    ROUTE_BIND_DEADLINE.as_millis() + DRAIN_TICK_PERIOD.as_millis() + 1_000
        <= DAEMON_BIND_RELAY_TIMEOUT.as_millis(),
    "a bind refusal must reach the daemon before its bind relay times out"
);

#[derive(Debug)]
pub struct PendingBind {
    pub(super) ack_publication: Option<a0_egress::AckPublication>,
    pub(super) bind_root_id: ProjectRootId,
    pub(super) inserted_new_actor: bool,
    pub(super) cancelled: bool,
    pub(super) configure_request_id: String,
    pub(super) started_at: Instant,
    pub(super) warned_half_deadline: bool,
    pub(super) deadline_reported: bool,
    pub(super) corr: u64,
    pub(super) ver: u8,
    pub(super) flags: Flags,
    /// Exact-job cancellation for the submitted configure: Goodbye and
    /// deadline expiry cancel the executor job operationally (queued jobs are
    /// removed, running configures return at their next checkpoint) instead of
    /// only marking bookkeeping.
    pub(super) cancellation: crate::executor::JobCancellation,
    /// Session that requested this bind. Periodic warnings about the bind run
    /// on the frame loop, which serves every session, so they log inside this
    /// session's scope to carry the right session tag.
    pub(super) session: Option<log_ctx::SessionContext>,
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn drain_pending_route_bind_completions(
    control_completion_rx: &mut mpsc::Receiver<ControlCompletion>,
    configure_completion_rx: &mut mpsc::Receiver<ControlCompletion>,
    a0: &A0Egress,
    remote_calls: &mut remote_calls::Service,
    management_routes: &mut HashMap<RouteChannel, ManagementIdentity>,
    writer_tx: &WriterSender,
    routes: &mut HashMap<RouteChannel, RouteIdentity>,
    root_channels: &mut RootChannels,
    session_identity: &mut SessionIdentities,
    push_buffer: &mut PushBuffer,
    live_roots: &mut HashMap<ProjectRootId, RootMeta>,
    pending_binds: &mut HashMap<RouteChannel, PendingBind>,
    installed_route_epochs: &mut HashMap<u16, u32>,
    executor: &Arc<Executor>,
    shutdown: &Arc<Notify>,
    metrics: &Arc<DispatchPathMetrics>,
    lifecycle_probe: Option<&SubcTestLifecycleProbe>,
    delivery: &Arc<RouteDeliverySessions>,
) -> Result<usize, SubcError> {
    let mut drained = 0;
    while let Ok(completion) = control_completion_rx
        .try_recv()
        .or_else(|_| configure_completion_rx.try_recv())
    {
        process_route_bind_completion(
            writer_tx,
            completion,
            a0,
            |identity| remote_calls.enroll(identity),
            management_routes,
            routes,
            root_channels,
            session_identity,
            push_buffer,
            live_roots,
            pending_binds,
            installed_route_epochs,
            executor,
            shutdown,
            metrics,
            lifecycle_probe,
            delivery,
        )
        .await?;
        drained += 1;
    }
    Ok(drained)
}

fn rollback_pending_bind_actor(
    executor: &Arc<Executor>,
    live_roots: &HashMap<ProjectRootId, RootMeta>,
    pending_binds: &mut HashMap<RouteChannel, PendingBind>,
    root_id: &ProjectRootId,
    inserted_new_actor: bool,
) {
    if !inserted_new_actor || live_roots.contains_key(root_id) {
        return;
    }

    if let Some((route, pending)) = pending_binds
        .iter_mut()
        .find(|(_, pending)| &pending.bind_root_id == root_id)
    {
        pending.inserted_new_actor = true;
        log::debug!(
            "subc attach: transferred rollback ownership for root {} to pending route {}",
            root_id.as_path().display(),
            route
        );
        return;
    }

    executor.remove_actor(root_id);
}

pub(super) fn route_bind_error_code_for_configure_response(response: &Response) -> &'static str {
    match response.data.get("code").and_then(|code| code.as_str()) {
        // Preserve typed configure rejections across the bind boundary: a
        // malformed fed fingerprint means a federation-module bug or
        // fingerprint-format drift, and the fed side matches on the code rather
        // than parsing prose.
        Some("bad_harness_fingerprint") => "bad_harness_fingerprint",
        // Cache-key probe failures are transient (fd pressure, git spawn
        // contention); the client retries the bind rather than treating the
        // root as permanently divergent.
        Some("cache_key_probe_failed") => "cache_key_probe_failed",
        Some("config_unknown") => "config_unknown",
        // Actor lifecycle gaps are transient from the daemon/client viewpoint:
        // a fresh bind can create or join a healthy actor, so do not classify
        // them as permanent config divergence.
        Some("actor_not_registered" | "actor_fatal" | "actor_not_ready") => "actor_not_ready",
        // The retention binding record sits behind a storage-wide file lock
        // that background sweeps also take. A bind that times out waiting for
        // it is contention, not divergent configuration, so the client retries
        // instead of treating the root as permanently refused.
        Some("retention_binding_unavailable") => "actor_not_ready",
        _ => "config_divergence",
    }
}

pub(super) fn queue_post_bind_configure_and_completion_maintenance(
    root_id: &ProjectRootId,
    live_roots: &mut HashMap<ProjectRootId, RootMeta>,
) {
    let Some(meta) = live_roots.get_mut(root_id) else {
        return;
    };
    if meta.maintenance_poisoned || meta.maintenance_pending {
        return;
    }

    meta.maintenance_pending = true;
    meta.maintenance_queued_kinds
        .push_back(MaintenanceDrainKind::ConfigureTail);
    meta.maintenance_queued_kinds
        .push_back(MaintenanceDrainKind::CompletionDrains);
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_route_bind_completion(
    tx: &WriterSender,
    mut completion: RouteBindCompletion,
    ack_written: bool,
    a0: &A0Egress,
    routes: &mut HashMap<RouteChannel, RouteIdentity>,
    root_channels: &mut RootChannels,
    session_identity: &mut SessionIdentities,
    push_buffer: &mut PushBuffer,
    live_roots: &mut HashMap<ProjectRootId, RootMeta>,
    pending_binds: &mut HashMap<RouteChannel, PendingBind>,
    installed_route_epochs: &mut HashMap<u16, u32>,
    executor: &Arc<Executor>,
    shutdown: &Arc<Notify>,
    metrics: &Arc<DispatchPathMetrics>,
    lifecycle_probe: Option<&SubcTestLifecycleProbe>,
    delivery: &Arc<RouteDeliverySessions>,
) -> Result<(), SubcError> {
    let route_id = completion.route;
    if completion.configure_response.success
        && completion.expected_snapshot_id.is_some()
        && completion.expected_snapshot_id != completion.applied_snapshot_id
    {
        completion.configure_response = Response::error(
            "bind-config-witness",
            "config_unknown",
            "configure did not apply this bind's prepared configuration snapshot",
        );
    }
    if !ack_written
        && completion.configure_response.success
        && pending_binds
            .get(&route_id)
            .is_some_and(|pending| !pending.cancelled && !pending.deadline_reported)
    {
        if pending_binds[&route_id]
            .ack_publication
            .as_ref()
            .is_some_and(|ack| ack.is_queued() || ack.is_committed() || ack.is_retracted())
        {
            return Ok(());
        }
        let restore_watcher = live_roots
            .get(&completion.bind_root_id)
            .is_some_and(|meta| meta.idle_artifacts_evicted || meta.unbound_quiesced);
        if let Some(ctx) = executor.actor_context(&completion.bind_root_id) {
            ctx.mark_subc_bound();
            if restore_watcher {
                crate::commands::configure::fence_subc_watcher_gap(&ctx);
            }
        }
        let ack = route_bind_ack_frame(completion.ver, completion.corr, completion.flags)?;
        match a0.enqueue_ack(
            route_id,
            ack,
            ControlCompletion::AckWritten(completion),
            metrics,
        ) {
            Ok(publication) => {
                pending_binds.get_mut(&route_id).unwrap().ack_publication = Some(publication);
                return Ok(());
            }
            Err(ControlCompletion::AckWritten(mut rejected)) => {
                rejected.configure_response = Response::error(
                    "bind-ack",
                    "actor_not_ready",
                    "route bind ACK publication is busy; retry shortly",
                );
                completion = rejected;
            }
            Err(_) => return Err(SubcError::WriterClosed),
        }
    }
    a0.retire(route_id);
    let Some(pending) = pending_binds.remove(&route_id) else {
        tracing::warn!(
            route = %completion.route,
            reason = "not_pending",
            "subc dropped a route bind completion"
        );
        rollback_pending_bind_actor(
            executor,
            live_roots,
            pending_binds,
            &completion.bind_root_id,
            completion.inserted_new_actor,
        );
        root_quiesce::quiesce_after_bind_failure(
            &completion.bind_root_id,
            live_roots,
            pending_binds,
            root_channels,
            executor,
        );
        remove_installed_route(installed_route_epochs, route_id);
        return Ok(());
    };

    if pending.bind_root_id != completion.bind_root_id {
        tracing::warn!(
            route = %completion.route,
            pending_path = %pending.bind_root_id.as_path().display(),
            completion_path = %completion.bind_root_id.as_path().display(),
            "subc route bind completed for a different root than expected"
        );
    }

    let inserted_new_actor = pending.inserted_new_actor || completion.inserted_new_actor;
    // Cancelled or overdue binds already own their control error through A0.
    // A late configure completion only cleans up; it must not reply again.
    if !pending.cancelled && !pending.deadline_reported {
        metrics.record_bind_ack(pending.started_at.elapsed());
    }
    if pending.cancelled {
        rollback_pending_bind_actor(
            executor,
            live_roots,
            pending_binds,
            &completion.bind_root_id,
            inserted_new_actor,
        );
        root_quiesce::quiesce_after_bind_failure(
            &completion.bind_root_id,
            live_roots,
            pending_binds,
            root_channels,
            executor,
        );
        log::debug!(
            "subc attach: discarded completed RouteBind for cancelled route {} root {}",
            completion.route,
            completion.bind_root_id.as_path().display()
        );
        remove_installed_route(installed_route_epochs, route_id);
        return Ok(());
    }

    let failure = if !completion.configure_response.success {
        Some((
            &completion.configure_response,
            "configure failed during route bind",
        ))
    } else {
        None
    };

    if let Some((response, fallback)) = failure {
        rollback_pending_bind_actor(
            executor,
            live_roots,
            pending_binds,
            &completion.bind_root_id,
            inserted_new_actor,
        );
        root_quiesce::quiesce_after_bind_failure(
            &completion.bind_root_id,
            live_roots,
            pending_binds,
            root_channels,
            executor,
        );
        let message = response_message(response, fallback);
        let fatal = response_is_fatal_panic(response);
        let error_code = route_bind_error_code_for_configure_response(response);
        if a0.publication(route_id).is_some() {
            a0.reject(route_id, ErrorBody::new(error_code, &message));
        } else {
            send_route_bind_error_parts(
                &a0.writer,
                completion.ver,
                completion.corr,
                completion.flags,
                error_code,
                &message,
                metrics,
            )
            .await?;
        }
        remove_installed_route(installed_route_epochs, route_id);
        if fatal {
            signal_fatal_teardown(
                tx,
                Some(completion.route),
                completion.ver,
                completion.corr,
                shutdown,
                metrics,
            )
            .await;
        }
        return Ok(());
    }

    session_identity.remember(&completion.identity);
    let replay_key = push::ReplayKey::from_identity(&completion.identity);
    let bind_trust = completion.identity.trust;
    route_delivery::install_route(
        executor,
        delivery,
        routes,
        &mut root_channels.channels,
        route_id,
        completion.identity,
        &completion.bind_root_id,
        metrics,
    );
    if completion.gh_shim_enabled {
        a0.note_gh_shim_use();
    }
    live_roots
        .entry(completion.bind_root_id.clone())
        .and_modify(|meta| {
            meta.reactivate_bound();
            meta.diagnostics_on_edit = completion.diagnostics_on_edit;
            meta.maintenance_poisoned = false;
        })
        .or_insert_with(|| RootMeta::new(Instant::now()));
    if let Some(meta) = live_roots.get_mut(&completion.bind_root_id) {
        meta.route_activity
            .insert(route_id, route_census::RouteActivity::new(Instant::now()));
        meta.diagnostics_on_edit = completion.diagnostics_on_edit;
        meta.maintenance_poisoned = false;
    }
    debug_assert!(ack_written);
    start_post_ack_configure_services(executor, &completion.bind_root_id);
    if let Some(ctx) = executor.actor_context(&completion.bind_root_id) {
        if ctx.watcher_gap_pending() {
            crate::commands::configure::restore_subc_watcher(ctx.clone());
        }
        if crate::commands::configure::ignore_rules_load_pending(&ctx) {
            submit_ignore_rule_load(executor, &completion.bind_root_id);
        }
    }

    if let Some(identity) = routes.get(&route_id) {
        persistence::register_bound_scope(executor, route_id, identity);
        if let Some(ctx) = executor.actor_context(&completion.bind_root_id) {
            notify_ignored_project_settings(
                &ctx,
                &completion.bind_root_id,
                &identity.session,
                &completion.configure_response,
            );
        }
    }
    queue_post_bind_configure_and_completion_maintenance(&completion.bind_root_id, live_roots);
    if let Some(ctx) = executor.actor_context(&completion.bind_root_id) {
        push::recover_registry_completions(
            tx,
            metrics,
            ctx.bash_background(),
            routes,
            root_channels,
            push_buffer,
            &completion.bind_root_id,
            lifecycle_probe,
        );
        if let Some(route) = routes.get(&route_id) {
            runner_notices::route_bound(ctx.bash_background().clone(), route);
        }
    }
    let replayed = push::replay_buffered_push_frames(
        tx,
        metrics,
        route_id,
        push_buffer,
        &replay_key,
        bind_trust,
        lifecycle_probe,
    );
    if replayed > 0 {
        log::debug!(
            "subc attach: replayed {} buffered Push frame(s) to route {} root {} harness {} session {}",
            replayed,
            completion.route,
            replay_key.root.as_path().display(),
            replay_key.harness,
            replay_key.session
        );
    }
    log::info!(
        "subc attach: route {} bound to root {}",
        completion.route,
        completion.bind_root_id.as_path().display()
    );
    Ok(())
}

fn notify_ignored_project_settings(
    ctx: &AppContext,
    root: &ProjectRootId,
    session: &str,
    response: &Response,
) {
    let Some(warning) = response.data["warnings"].as_array().and_then(|warnings| {
        warnings
            .iter()
            .find(|warning| warning["kind"] == "legacy_project_config_ignored")
    }) else {
        return;
    };
    let Some(sender) = ctx.progress_sender_handle() else {
        return;
    };
    if ctx
        .app()
        .claim_ignored_project_settings_notice(root.as_path())
    {
        let mut frame = crate::protocol::ConfigureWarningsFrame::new(
            root.as_path().display().to_string(),
            vec![warning.clone()],
        );
        frame.session_id = Some(session.to_owned());
        sender(PushFrame::ConfigureWarnings(frame));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn personal_subagent_is_not_a_managed_chat() {
        use super::super::route_test_fixtures::chat_route;
        let (_dir, root) = test_support::test_root("managed-chat-policy");
        for kind in [ScopeKind::Head, ScopeKind::Worker] {
            let personal = chat_route(&root, "personal", kind, true);
            assert!(!is_managed_chat_scope(personal.scope.as_ref()));
            let managed = chat_route(&root, "managed", kind, false);
            assert!(is_managed_chat_scope(managed.scope.as_ref()));
            let mut unproven = managed.scope.clone().unwrap();
            unproven.attributes.personal = Some(true);
            assert!(is_managed_chat_scope(Some(&unproven)));
        }
    }

    #[test]
    fn route_bind_warns_once_per_project_about_unread_legacy_settings() {
        use crate::subc::test_support::test_root;
        use crate::subc_config::{with_prepared_bind_config, ApprovedUser, PreparedBindConfig};

        let app = crate::test_app();
        let approved = ApprovedUser::new(crate::config_resolve::ConfigTier {
            tier: "user".into(),
            source: "approved settings".into(),
            doc: "{}".into(),
        });
        for harness in ["opencode", "pi"] {
            let (_dir, root) = test_root(harness);
            let legacy = root.as_path().join(format!(".{harness}")).join("aft.jsonc");
            let canonical = root.as_path().join(".cortexkit").join("aft.jsonc");
            std::fs::create_dir(legacy.parent().unwrap()).unwrap();
            std::fs::write(&legacy, "this is not valid JSON").unwrap();
            let prepare = || {
                PreparedBindConfig::read_with_approved(
                    None,
                    Some(&approved),
                    root.as_path(),
                    &harness.parse().unwrap(),
                )
                .unwrap()
            };
            let snapshot = prepare();
            assert!(snapshot.tiers().iter().all(|tier| tier.tier != "project"));
            let req: RawRequest = serde_json::from_value(json!({
                "id": "bind", "command": "configure", "project_root": root.as_path(),
                "harness": harness, "session_id": "bound-session",
            }))
            .unwrap();
            let ctx = AppContext::from_app(Arc::clone(&app), Default::default());
            let response = with_prepared_bind_config(snapshot, || {
                crate::commands::configure::handle_configure(&req, &ctx)
            });
            assert!(response.success, "{:?}", response.data);

            let (tx, rx) = std::sync::mpsc::channel();
            let sender: crate::context::ProgressSender = Arc::new(Box::new(move |frame| {
                tx.send(frame).unwrap();
            }));
            ctx.set_progress_sender(Some(sender.clone()));
            notify_ignored_project_settings(&ctx, &root, "bound-session", &response);
            let PushFrame::ConfigureWarnings(frame) =
                rx.try_recv().expect("legacy settings notice")
            else {
                panic!("expected a configure warning");
            };
            assert_eq!(frame.session_id.as_deref(), Some("bound-session"));
            assert_eq!(frame.warnings[0]["message"], format!(
                "CortexKit doesn't read the project settings in {}. Move the file to {} to use them.",
                legacy.display(), canonical.display(),
            ));
            let rebound = AppContext::from_app(Arc::clone(&app), Default::default());
            rebound.set_progress_sender(Some(sender));
            notify_ignored_project_settings(&rebound, &root, "next-session", &response);
            assert!(rx.try_recv().is_err());

            std::fs::create_dir(canonical.parent().unwrap()).unwrap();
            std::fs::write(&canonical, "{}").unwrap();
            assert!(prepare().ignored_legacy_notice().is_none());
        }
    }
}

pub(super) async fn expire_overdue_route_binds(
    tx: &WriterSender,
    a0: &A0Egress,
    executor: &Arc<Executor>,
    pending_binds: &mut HashMap<RouteChannel, PendingBind>,
    installed_route_epochs: &mut HashMap<u16, u32>,
    metrics: &DispatchPathMetrics,
) -> Result<(), SubcError> {
    let now = Instant::now();
    let expired: Vec<_> = pending_binds
        .iter()
        .filter_map(|(route, pending)| {
            let age = now.saturating_duration_since(pending.started_at);
            (!pending.deadline_reported
                && age >= ROUTE_BIND_DEADLINE
                && pending
                    .ack_publication
                    .as_ref()
                    // Write-start wins the bind: completing that frame and
                    // publishing it after the deadline is intentional. Only an
                    // ACK still waiting in the queue can become a refusal.
                    .is_none_or(|ack| !ack.is_committed() && !ack.is_retracted()))
            .then(|| {
                (
                    *route,
                    pending.corr,
                    pending.ver,
                    pending.flags,
                    pending.bind_root_id.clone(),
                    pending.configure_request_id.clone(),
                    age,
                    pending
                        .ack_publication
                        .as_ref()
                        .is_some_and(|ack| ack.is_queued()),
                )
            })
        })
        .collect();

    for (route, corr, ver, flags, root_id, configure_request_id, age, ack_queued) in expired {
        // Read the blockers before cancelling: once cancelled, the bind is no
        // longer queued and the snapshot can no longer say what held it.
        let blockers = executor.bind_blocker_snapshot(&root_id, &configure_request_id);
        let refusal = if ack_queued {
            ErrorBody::new("actor_not_ready", format!("route bind deadline exceeded after {}ms (deadline {}ms): the bind waited in the ACK writer queue", age.as_millis(), ROUTE_BIND_DEADLINE.as_millis()))
        } else {
            route_bind_deadline_refusal(
                age,
                ROUTE_BIND_DEADLINE,
                DAEMON_BIND_RELAY_TIMEOUT,
                &blockers,
            )
        };
        let reserved = a0.publication(route).is_some();
        if reserved && !a0.reject(route, refusal.clone()) {
            continue;
        }
        if let Some(pending) = pending_binds.get_mut(&route) {
            pending.cancelled = true;
            pending.deadline_reported = true;
            let outcome = executor.cancel_job(&pending.bind_root_id, &pending.cancellation);
            log::debug!(
                "subc attach: cancelled overdue RouteBind configure for route {route} ({outcome:?})"
            );
        }
        remove_installed_route(installed_route_epochs, route);
        metrics.record_bind_ack(age);
        let deadline_ms = ROUTE_BIND_DEADLINE.as_millis();
        if !reserved {
            send_route_bind_error_body_parts(tx, ver, corr, flags, &refusal, metrics).await?;
        }
        tracing::warn!(
            route = %route,
            path = %root_id.as_path().display(),
            deadline_ms,
            configure_request_id = %configure_request_id,
            code = %refusal.code,
            "subc route bind exceeded its deadline"
        );
    }

    Ok(())
}

/// Channel-0 control requests: RouteBind plus the cached health probe.
/// Tool-provider binds reconcile RootConfig through the executor's Mutating lane;
/// management binds install immediately without creating project state.
#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_control_request(
    tx: &WriterSender,
    legacy_tx: &WriterSender,
    a0: &A0Egress,
    ledger: Option<&tool_provider::LedgerEdge>,
    frame: &Frame,
    shared_app: &Arc<App>,
    executor: &Arc<Executor>,
    standing_actor: &Arc<standing::StandingActor>,
    live_roots: &mut HashMap<ProjectRootId, RootMeta>,
    pending_binds: &mut HashMap<RouteChannel, PendingBind>,
    installed_route_epochs: &mut HashMap<u16, u32>,
    routes: &mut HashMap<RouteChannel, RouteIdentity>,
    management_routes: &mut HashMap<RouteChannel, ManagementIdentity>,
    root_channels: &mut RootChannels,
    bg_subs: &mut HashMap<RouteChannel, BgSub>,
    bg_sub_by_session: &mut BgSubsBySession,
    bg_wake_pending: &mut BgWakePending,
    pending_bash_asks: &mut HashMap<ReverseCorrKey, PendingBashAsk>,
    route_bash_cancels: &mut HashMap<RouteChannel, bash::RouteBashCancel>,
    active_tool_calls: &ActiveToolCalls,
    pending_responses: &mut PendingSubcResponses,
    retry_buffer: &mut RetryBuffer,
    push_buffer: &mut PushBuffer,
    session_identity: &mut SessionIdentities,
    shutdown: &Arc<Notify>,
    control_completion_tx: &mpsc::Sender<ControlCompletion>,
    metrics: &Arc<DispatchPathMetrics>,
    lifecycle_probe: Option<&SubcTestLifecycleProbe>,
    health_rollup_cache: &HealthRollupCache,
    push_senders: &PushSenders,
    dispatch: DispatchFn,
    user_config_path: Option<&Path>,
    bind_settings: Option<settings::BindSettings<'_>>,
    tool_response_body_limit: usize,
    run_scopes: Option<&run_scope::RunScopes>,
    storage_dir: &Path,
) -> Result<(), SubcError> {
    metrics.mark_frame_loop_entry("handle_control_request", frame);
    let (request, undecodable_remote_scope) = match remote_calls::decode_control(&frame.body) {
        Ok(request) => request,
        Err(error) => return refuse_undecodable_control_request(tx, frame, &error, metrics).await,
    };
    metrics.mark_frame_loop_control(&request, frame);
    match request {
        ModuleControlRequest::RouteBind {
            route_channel,
            epoch,
            target,
            identity,
            principal,
            consumer_capabilities,
            admission_facts: _,
            mut scope,
            role_versions,
            call_mode,
        } => {
            let route_id = route_key(route_channel, epoch);
            let tool_provider = matches!(target, RouteTarget::ToolProvider { .. });
            let remote = if tool_provider {
                match remote_calls::classify_tool_bind(
                    &identity.harness,
                    principal.as_ref(),
                    scope.as_ref(),
                    undecodable_remote_scope,
                    route_id,
                    frame.header.corr,
                ) {
                    Ok(remote) => remote,
                    Err(error) => {
                        return send_route_bind_error_body(tx, frame, &error, metrics).await
                    }
                }
            } else {
                harness_forces_untrusted(&identity.harness)
            };
            bind_log::consumer_capabilities(
                &principal,
                &identity.harness,
                consumer_capabilities.as_deref().unwrap_or_default(),
            );
            // Whether the daemon stamped this bind with a scope decides what a
            // tool call without a preset gets (refused when scoped, the
            // unscoped default otherwise), so every bind says which it was.
            log::info!(
                "subc route bind: channel={route_channel} epoch={epoch} harness={} session={} scope={} role_versions={}",
                identity.harness,
                identity.session,
                scope.as_ref().map_or_else(
                    || "none".to_string(),
                    |stamp| format!("{:?}", stamp.kind).to_lowercase()
                ),
                if role_versions.is_some() { "declared" } else { "none" }
            );
            if epoch == 0 {
                return send_route_bind_error(
                    tx,
                    frame,
                    "config_divergence",
                    "route bind uses an invalid channel generation",
                    metrics,
                )
                .await;
            }
            // The consumer's route-open declaration, forwarded unchanged by the
            // daemon, is the only thing that selects the tool-provider v1 mode.
            // A tool-provider version AFT does not serve refuses the bind
            // rather than silently falling back to the legacy grammar.
            let route_role = match tool_provider::route_role(role_versions.as_ref()) {
                Ok(role) => role,
                Err(refusal) => {
                    return send_route_bind_error_body(tx, frame, &refusal, metrics).await;
                }
            };

            let personal_permissions = tool_provider
                && personal_permissions::for_bind(scope.as_ref(), consumer_capabilities.as_deref());
            if personal_permissions::marked(scope.as_ref()) && !personal_permissions {
                let refusal = cortexkit_role_tool_provider::errors::invalid_request(
                    "consumer_capabilities",
                    "a person's own chat needs a head or worker scope and a caller that can ask the person",
                );
                return send_route_bind_error_body(tx, frame, &refusal, metrics).await;
            }
            if personal_permissions {
                if let Some(stamp) = &mut scope {
                    // The service lets only the harness module mark a scope as
                    // personal, and lists it apart from the owners that this
                    // flag speaks of. The mark proves the owner just as well.
                    stamp.owner_authorized = true;
                    stamp.project_id = None;
                }
            }

            // Both labels name the same personal OpenCode 2 host. Use the
            // plugin's established storage namespace for its history and tasks.
            let mut identity = identity;
            if personal_permissions && identity.harness == "opencode2" {
                identity.harness = "opencode".into();
            }

            let reply_custody = cortexkit_role_tool_provider::reply_custody::route_opts_in(
                consumer_capabilities.as_deref(),
            );
            if reply_custody
                && (!tool_provider
                    || remote
                    || route_role != tool_provider::RouteRole::ToolProviderV1
                    || !tool_provider::supports_reply_custody(
                        principal_id(&principal).as_deref(),
                        scope.as_ref(),
                    ))
            {
                let refusal = cortexkit_role_tool_provider::errors::invalid_request(
                    "consumer_capabilities",
                    "reply_custody requires a scoped tool-provider/v1 route",
                );
                return send_route_bind_error_body(tx, frame, &refusal, metrics).await;
            }

            let bind_trust = trust_for_bind(&identity.harness, &principal);
            if installed_route_epochs
                .get(&route_channel)
                .is_some_and(|installed| *installed >= epoch)
            {
                return send_route_bind_error(
                    tx,
                    frame,
                    "config_divergence",
                    "route bind generation is not newer than the installed generation",
                    metrics,
                )
                .await;
            }
            let reservation = match a0.reserve(
                route_id,
                frame.header.ver,
                frame.header.corr,
                frame.header.flags,
                metrics,
            ) {
                Ok(reservation) => reservation,
                Err(refusal) => {
                    return send_route_bind_error_body(tx, frame, &refusal, metrics).await
                }
            };
            // Refuse an exhausted bind budget before probing project folders.
            let (legacy_root, bind_project_root) = if remote {
                (None, None)
            } else {
                match bind_folders(&identity, scope.as_ref(), frame, route_id, tool_provider) {
                    Ok(folders) => folders,
                    Err(error) => {
                        return send_route_bind_error_body(tx, frame, &error, metrics).await
                    }
                }
            };
            let project_free = tool_provider && bind_project_root.is_none();
            if project_free && reply_custody {
                let refusal = cortexkit_role_tool_provider::errors::invalid_request(
                    "consumer_capabilities",
                    "reply_custody requires a project-bound route",
                );
                return send_route_bind_error_body(tx, frame, &refusal, metrics).await;
            }
            if matches!(target, RouteTarget::ManagementSurface { .. }) || project_free {
                let operator_app =
                    match serde_json::from_slice::<subc_protocol::peer::RouteBindPeer>(&frame.body)
                    {
                        Ok(peer) => peer.operator_app,
                        Err(error) => {
                            return refuse_undecodable_control_request(tx, frame, &error, metrics)
                                .await
                        }
                    };
                let federated_operator = shells::federated_operator(
                    principal.as_ref(),
                    Some(&identity.harness),
                    scope.is_some(),
                );
                let display_reader = crate::late_result_bus::display_reader().ok().flatten();
                let display_admitted =
                    rich_ui::display::check_reader(principal.as_ref(), display_reader.as_deref())
                        .is_ok();
                if !project_free
                    && matches!(principal.as_ref(), Some(Principal::Reserved { module_id }) if module_id == "callosum")
                    && !federated_operator
                {
                    return send_route_bind_error_body(
                        tx,
                        frame,
                        &shells::operator_required(),
                        metrics,
                    )
                    .await;
                }
                if let Err(refusal) = flow_read::admit_bind_surface(
                    scope.as_ref(),
                    principal_id(&principal).as_deref(),
                    project_free,
                ) {
                    return send_route_bind_error_body(tx, frame, &refusal, metrics).await;
                }
                if !matches!(&target, RouteTarget::ManagementSurface { module_id } | RouteTarget::ToolProvider { module_id } if module_id == "aft")
                {
                    return send_route_bind_error(
                        tx,
                        frame,
                        "route_refused",
                        "management route target is not AFT",
                        metrics,
                    )
                    .await;
                }
                if !project_free
                    && !matches!(bind_trust, BindTrust::FirstParty)
                    && diagnostics_findings::admit_flow(scope.as_ref()).is_err()
                    && !permissions::is_cingulate(principal.as_ref())
                    && !metadata_route::is_occipital(principal.as_ref())
                    && !display_admitted
                    && !federated_operator
                    && !shell_scan::admits_bind(
                        &identity.harness,
                        principal.as_ref(),
                        scope.as_ref(),
                    )
                {
                    return send_route_bind_error(
                        tx,
                        frame,
                        "route_refused",
                        "AFT management routes require a first-party principal",
                        metrics,
                    )
                    .await;
                }
                let admission = if project_free && remote {
                    ManagementAdmission::RemoteTools(Arc::new(remote_calls::Binding::new(
                        identity.session.clone(),
                        consumer_capabilities.as_deref(),
                    )))
                } else if project_free {
                    ManagementAdmission::ProjectFree {
                        workdir: scope.as_ref().and_then(|stamp| stamp.workdir.clone()),
                        legacy_root: legacy_root.clone(),
                        model_only: wire::ToolResponsePolicy::model_only_for_bind(
                            principal_id(&principal).as_deref(),
                            call_mode
                                .as_ref()
                                .unwrap_or(&subc_protocol::call_mode::CallMode::Classic),
                        ),
                        held_updates: cortexkit_role_tool_provider::consumer_reads_held_update_v1(
                            consumer_capabilities.as_deref(),
                        ),
                        harness_display: (bind_trust == BindTrust::FirstParty)
                            .then(|| {
                                aft_tools::harness_display::Harness::from_bind(
                                    &identity.harness,
                                    consumer_capabilities.as_deref(),
                                )
                            })
                            .flatten(),
                    }
                } else if metadata_route::is_occipital(principal.as_ref()) {
                    ManagementAdmission::Occipital
                } else if scope
                    .as_ref()
                    .is_some_and(diagnostics_findings::is_flow_scope)
                {
                    ManagementAdmission::FlowOnly
                } else if federated_operator {
                    ManagementAdmission::ShellsOnly
                } else if !matches!(bind_trust, BindTrust::FirstParty)
                    && permissions::is_cingulate(principal.as_ref())
                {
                    // Cingulate is not a first-party AFT principal: it binds
                    // only to list and revoke the person's saved grants.
                    ManagementAdmission::PermissionsOnly
                } else if !matches!(bind_trust, BindTrust::FirstParty) && display_admitted {
                    ManagementAdmission::DisplayOnly
                } else if !matches!(bind_trust, BindTrust::FirstParty) {
                    ManagementAdmission::ShellScanOnly
                } else {
                    ManagementAdmission::FirstParty
                };
                if let Some(installed_epoch) = installed_route_epochs.get(&route_channel).copied() {
                    if installed_epoch >= epoch {
                        return send_route_bind_error(
                            tx,
                            frame,
                            "config_divergence",
                            "route bind generation is not newer than the installed generation",
                            metrics,
                        )
                        .await;
                    }
                    a0.supersede(route_key(route_channel, installed_epoch));
                    teardown_installed_route(
                        legacy_tx,
                        ledger,
                        run_scopes,
                        metrics,
                        executor,
                        route_key(route_channel, installed_epoch),
                        "higher-epoch RouteBind",
                        false,
                        None,
                        installed_route_epochs,
                        routes,
                        management_routes,
                        root_channels,
                        bg_subs,
                        bg_sub_by_session,
                        bg_wake_pending,
                        pending_bash_asks,
                        live_roots,
                        route_bash_cancels,
                        active_tool_calls,
                        pending_responses,
                        pending_binds,
                        retry_buffer,
                        push_buffer,
                        session_identity,
                        shutdown,
                        tool_response_body_limit,
                        lifecycle_probe,
                        &shared_app.route_delivery_sessions,
                    )
                    .await?;
                }
                if pending_binds.contains_key(&route_id) {
                    return send_route_bind_error(
                        tx,
                        frame,
                        "config_divergence",
                        "route bind is already pending for channel",
                        metrics,
                    )
                    .await;
                }

                installed_route_epochs.insert(route_channel, epoch);
                let _publication = reservation.commit();
                let ack =
                    route_bind_ack_frame(frame.header.ver, frame.header.corr, frame.header.flags)?;
                if a0
                    .enqueue_ack(
                        route_id,
                        ack,
                        ControlCompletion::ManagementAckWritten {
                            route: route_id,
                            identity: ManagementIdentity {
                                stop_session: (project_free
                                    && route_role == tool_provider::RouteRole::ToolProviderV1)
                                    .then(|| {
                                        stop_session::key(
                                            principal_id(&principal),
                                            &identity.harness,
                                            &identity.session,
                                        )
                                    })
                                    .flatten(),
                                principal,
                                harness: Some(identity.harness.clone()),
                                operator_app,
                                folder: shell_scan::route_folder(scope.as_ref(), legacy_root),
                                scope,
                                admission,
                                lifetime: ManagementRouteLifetime::default(),
                            },
                            corr: frame.header.corr,
                        },
                        metrics,
                    )
                    .is_err()
                {
                    remove_installed_route(installed_route_epochs, route_id);
                    return send_route_bind_error(
                        tx,
                        frame,
                        "actor_not_ready",
                        "route bind ACK publication is busy; retry shortly",
                        metrics,
                    )
                    .await;
                }
                return Ok(());
            }
            if matches!(&target, RouteTarget::InternalService { .. }) {
                return send_route_bind_error(
                    tx,
                    frame,
                    "route_refused",
                    "AFT does not provide an internal-service route",
                    metrics,
                )
                .await;
            }
            // Occipital reaches AFT only through tool-provider v1 routes: their
            // provider reads and read-only calls checked against the stamped
            // session's policy route. The legacy grammar cannot enforce those
            // checks, so refuse it.
            if route_role == tool_provider::RouteRole::Legacy
                && principal_id(&principal).as_deref()
                    == Some(rich_ui::authorization::OCCIPITAL_PRINCIPAL)
            {
                return send_route_bind_error(
                    tx,
                    frame,
                    "route_refused",
                    "reserved:occipital binds only tool-provider v1 routes",
                    metrics,
                )
                .await;
            }

            let bind_project_root =
                bind_project_root.expect("rootless tool routes install without an actor");
            let mut bind_root_id = None;
            if let Some(installed_epoch) = installed_route_epochs.get(&route_channel).copied() {
                if installed_epoch >= epoch {
                    return send_route_bind_error(
                        tx,
                        frame,
                        "config_divergence",
                        "route bind generation is not newer than the installed generation",
                        metrics,
                    )
                    .await;
                }

                let replacement_root = match ProjectRootId::from_path(&bind_project_root) {
                    Ok(root_id) => root_id,
                    Err(error) => {
                        return send_route_bind_error(
                            tx,
                            frame,
                            "config_divergence",
                            &format!("invalid route project root: {error}"),
                            metrics,
                        )
                        .await;
                    }
                };
                if let Some((_, Some(Ok(project)))) = &bind_settings {
                    if let Err(reason) =
                        root_channels.select_project(&replacement_root, Some(project.clone()))
                    {
                        return send_route_bind_error(
                            tx,
                            frame,
                            "config_divergence",
                            reason,
                            metrics,
                        )
                        .await;
                    }
                }
                a0.supersede(route_key(route_channel, installed_epoch));
                teardown_installed_route(
                    legacy_tx,
                    ledger,
                    run_scopes,
                    metrics,
                    executor,
                    route_key(route_channel, installed_epoch),
                    "higher-epoch RouteBind",
                    false,
                    Some(&replacement_root),
                    installed_route_epochs,
                    routes,
                    management_routes,
                    root_channels,
                    bg_subs,
                    bg_sub_by_session,
                    bg_wake_pending,
                    pending_bash_asks,
                    live_roots,
                    route_bash_cancels,
                    active_tool_calls,
                    pending_responses,
                    pending_binds,
                    retry_buffer,
                    push_buffer,
                    session_identity,
                    shutdown,
                    tool_response_body_limit,
                    lifecycle_probe,
                    &shared_app.route_delivery_sessions,
                )
                .await?;
                bind_root_id = Some(replacement_root);
            }
            if pending_binds.contains_key(&route_id) {
                return send_route_bind_error(
                    tx,
                    frame,
                    "config_divergence",
                    "route bind is already pending for channel",
                    metrics,
                )
                .await;
            }
            let bind_root_id = match bind_root_id {
                Some(root_id) => root_id,
                None => match {
                    metrics.mark_frame_loop_wait("disk/canonicalize_root", None);
                    ProjectRootId::from_path(&bind_project_root)
                } {
                    Ok(root_id) => root_id,
                    Err(error) => {
                        return send_route_bind_error(
                            tx,
                            frame,
                            "config_divergence",
                            &format!("invalid route project root: {error}"),
                            metrics,
                        )
                        .await;
                    }
                },
            };
            log_route_project_key_change(
                &identity,
                legacy_root.as_deref(),
                &bind_project_root,
                route_id,
            );

            // Reconcile RootConfig using the resolved project and the local
            // config tiers, then run it through the executor.
            let request_id = format!("subc-bind-{route_channel}");
            let bind_harness = identity.harness.clone();
            let bind_session = identity.session.clone();
            let bind_principal_id = principal_id(&principal);
            // Typed capability declaration from the consumer: the facade stamps it
            // from the MCP host's initialize-advertised capabilities. Absent
            // means no reverse-request capability — flat deny, fail-closed. A
            // consumer over-declaring only earns asks that TTL-deny.
            let consumer_elicitation_capable = consumer_capabilities
                .as_ref()
                .is_some_and(|capabilities| capabilities.iter().any(|c| c == "elicitation"));
            let tool_result_body = result_body::accepts(consumer_capabilities.as_deref());
            let held_update = cortexkit_role_tool_provider::consumer_reads_held_update_v1(
                consumer_capabilities.as_deref(),
            );
            let call_keepalive = consumer_capabilities.as_ref().is_some_and(|caps| {
                caps.iter()
                    .any(|cap| cap == cortexkit_role_tool_provider::CALL_KEEPALIVE_CAPABILITY)
            });
            let held_reply = consumer_capabilities
                .as_ref()
                .is_some_and(|caps| caps.iter().any(|cap| cap == "held-reply/v1"));
            let call_yield =
                call_yield::consumer_reads_call_yield(consumer_capabilities.as_deref());
            let held_release = cortexkit_role_tool_provider::consumer_reads_held_release_v1(
                consumer_capabilities.as_deref(),
            );
            log::info!(
                "subc attach: route {} harness={} principal={} trust={} elicitation={}",
                route_channel,
                bind_harness,
                principal_label(&principal),
                bind_trust.label(),
                consumer_elicitation_capable
            );

            // Gated binds use only the daemon's effective view. Older daemons
            // keep observing local files; neither accepts config text from the caller.
            let (user_settings, project) =
                match settings::select_for_bind(root_channels, &bind_root_id, bind_settings) {
                    Ok(selected) => selected,
                    Err((code, reason)) => {
                        root_channels.release_if_unbound(&bind_root_id, pending_binds, None);
                        return send_route_bind_error(tx, frame, code, reason, metrics).await;
                    }
                };
            let approved = project
                .as_ref()
                .map(|project| &project.settings)
                .or(user_settings);
            if approved.is_none() {
                metrics.mark_frame_loop_wait("disk/local_config", None);
            }
            // Invalid harnesses still reach configure's existing typed refusal.
            let active_harness = bind_harness.parse::<crate::harness::Harness>().ok();
            let prepared_config = match active_harness.as_ref() {
                Some(harness) => match crate::subc_config::PreparedBindConfig::read_cached(
                    &mut root_channels.config,
                    user_config_path,
                    approved,
                    Path::new(&bind_project_root),
                    bind_root_id.as_path(),
                    harness,
                ) {
                    Ok(snapshot) => Some(snapshot),
                    Err(error) => {
                        crate::config_live::observe_rejected_history_bind(
                            shared_app,
                            storage_dir,
                            &error,
                        );
                        root_channels.release_if_unbound(&bind_root_id, pending_binds, None);
                        let code = if error.code == "config_rejected" {
                            "config_divergence"
                        } else {
                            error.code
                        };
                        return send_route_bind_error(tx, frame, code, &error.to_string(), metrics)
                            .await;
                    }
                },
                None => None,
            };
            let local_tiers = prepared_config
                .as_ref()
                .map_or(&[][..], |snapshot| snapshot.tiers());
            let config_tiers: Vec<Value> = local_tiers
                .iter()
                .map(|t| json!({ "tier": t.tier, "source": t.source, "doc": t.doc }))
                .collect();
            // Let configure return its structured invalid-harness error rather
            // than panicking while computing this optional registration setting.
            let bind_config = prepared_config
                .as_ref()
                .map(|snapshot| snapshot.resolved().clone())
                .unwrap_or_default();
            let diagnostics_on_edit = bind_config.diagnostics_on_edit;
            let bind_disabled_tools = Arc::new(bind_config.disabled_tools);
            let configure_json = json!({
                "id": request_id,
                "command": "configure",
                "project_root": bind_project_root,
                "harness": bind_harness,
                "session_id": bind_session.clone(),
                "config": config_tiers,
            });
            let configure_req = match serde_json::from_value::<RawRequest>(configure_json) {
                Ok(req) => req,
                Err(error) => {
                    root_channels.release_if_unbound(&bind_root_id, pending_binds, None);
                    return send_route_bind_error(
                        tx,
                        frame,
                        "config_divergence",
                        &format!("failed to build configure request: {error}"),
                        metrics,
                    )
                    .await;
                }
            };

            let route_identity = RouteIdentity::new(Arc::new(RouteIdentityData {
                output_scope: Default::default(),
                root: bind_root_id.clone(),
                project_root: PathBuf::from(&bind_project_root),
                harness: active_harness
                    .as_ref()
                    .map(|harness| harness.wire_label())
                    .unwrap_or_else(|| bind_harness.clone()),
                session: bind_session.clone(),
                role: route_role,
                trust: bind_trust,
                spawn_principal: AuthenticatedPrincipal::RouteBind {
                    trust: bind_trust.sandbox_trust(),
                    route_channel,
                    route_epoch: epoch,
                    project_root: PathBuf::from(&bind_project_root),
                    harness: bind_harness.clone(),
                    session_id: bind_session.clone(),
                    principal_id: bind_principal_id,
                },
                consumer_elicitation_capable,
                tool_result_body,
                held_reply,
                held_update,
                call_keepalive,
                call_yield,
                held_release,
                disabled_tools: bind_disabled_tools,
                run_scope: OnceLock::new(),
                call_mode: call_mode.unwrap_or(subc_protocol::call_mode::CallMode::Classic),
                scope,
                made_tool_call: AtomicBool::new(false),
                run_owner: None,
            }))
            .with_personal_permissions(personal_permissions)
            .with_reply_custody(reply_custody)
            .with_detach_on_user_message(bind_config.bash.detach_on_user_message)
            .with_harness_display(
                if tool_provider && !remote && bind_trust == BindTrust::FirstParty {
                    aft_tools::harness_display::Harness::from_bind(
                        &bind_harness,
                        consumer_capabilities.as_deref(),
                    )
                } else {
                    None
                },
            );
            if let Some(scopes) = run_scopes {
                scopes.bind(&route_identity);
            }
            let configure_session = route_identity.session.clone();
            if let Some(project) = project {
                root_channels.remember_project(&bind_root_id, project);
            }
            let bind_session = log_ctx::SessionContext::new(
                configure_session.clone(),
                Some(&route_identity.harness),
            );
            let root_was_live = live_roots.contains_key(&bind_root_id);
            metrics.mark_frame_loop_wait(
                "executor.scheduler/register_actor",
                Some(executor.scheduler_lock_diagnostics()),
            );
            let inserted_new_actor = register_actor_for_bind(
                shared_app,
                executor,
                push_senders,
                &bind_root_id,
                route_channel,
                root_was_live,
                storage_dir,
            );

            route_delivery::prepare_bind(
                executor,
                &shared_app.route_delivery_sessions,
                routes,
                root_channels,
                &route_identity,
                metrics,
            );
            let configure_request_id = configure_req.id.clone();
            let expected_snapshot_id = prepared_config.as_ref().map(|snapshot| snapshot.id());
            let applied_snapshot = Arc::new(AtomicU64::new(0));
            let job_snapshot = Arc::clone(&applied_snapshot);
            let applied_gh_shim = Arc::new(AtomicBool::new(false));
            let job_gh_shim = Arc::clone(&applied_gh_shim);
            installed_route_epochs.insert(route_channel, epoch);
            if let Some(meta) = live_roots.get_mut(&bind_root_id) {
                meta.maintenance_queued_kinds.clear();
                meta.maintenance_pending = meta.maintenance_jobs_in_flight > 0;
            }
            // Repeatable: the executor may start the bind beside a running
            // maintenance job and run it again as an exclusive writer when the
            // configure must change the root, so the job re-reads the request.
            metrics.mark_frame_loop_wait(
                "executor.scheduler/submit_bind",
                Some(executor.scheduler_lock_diagnostics()),
            );
            let publication = reservation.commit();
            let (configure_rx, configure_cancellation) = executor.submit_bind_cancellable_async(
                bind_root_id.clone(),
                configure_request_id.clone(),
                {
                    let standing_actor = Arc::clone(standing_actor);
                    let output_identity = route_identity.clone();
                    Arc::new(move |ctx| {
                        let configure = || {
                            let bind_started = Instant::now();
                            job_snapshot.store(0, Ordering::Release);
                            let response = installed_routes::configure_for_bind(
                                dispatch,
                                &configure_req,
                                ctx,
                                &output_identity,
                                prepared_config.as_ref(),
                            );
                            if response.success {
                                job_gh_shim.store(ctx.config().github.shim, Ordering::Release);
                                crate::gh_shim::automatic::ask_again(
                                    &ctx.config().github,
                                    &ctx.storage_dir(),
                                );
                                output_identity.output_scope.get_or_init(|| {
                                    Arc::new(crate::output_store::OutputScope::new(
                                        ctx,
                                        &output_identity.session,
                                        Some(&output_identity.harness),
                                    ))
                                });
                                job_snapshot.store(
                                    ctx.config_live().applied_bind_snapshot().unwrap_or(0),
                                    Ordering::Release,
                                );
                            }
                            if response.success {
                                // Revoke matching standing publication before the
                                // session is installed, but never on the frame loop.
                                // Contention is covered by the normal bind deadline;
                                // health and other routes remain serviceable.
                                standing_actor.begin_session_bind(ctx);
                            }
                            ctx.begin_configure_ack_phase("bind_response_ready");
                            let timings = ctx.configure_ack_phase_snapshot();
                            if bind_started.elapsed() >= Duration::from_secs(1) {
                                log::info!("subc attach: bind configure finished: {timings}");
                            } else {
                                log::debug!("subc attach: bind configure finished: {timings}");
                            }
                            response
                        };
                        log_ctx::with_issuer(
                            configure_session.clone(),
                            &output_identity.harness,
                            || crate::root_identity::key::bind_git::foreground(configure),
                        )
                    })
                },
            );
            pending_binds.insert(
                route_id,
                PendingBind {
                    ack_publication: Some(publication),
                    bind_root_id: bind_root_id.clone(),
                    inserted_new_actor,
                    cancelled: false,
                    configure_request_id: configure_request_id.clone(),
                    started_at: Instant::now(),
                    warned_half_deadline: false,
                    deadline_reported: false,
                    corr: frame.header.corr,
                    ver: frame.header.ver,
                    flags: frame.header.flags,
                    cancellation: configure_cancellation,
                    session: Some(bind_session),
                },
            );

            let completion_tx = control_completion_tx.clone();
            let completion_identity = route_identity;
            let completion_root = bind_root_id.clone();
            let completion_route_channel = route_channel;
            let completion_ver = frame.header.ver;
            let completion_corr = frame.header.corr;
            let completion_flags = frame.header.flags;
            let completion_metrics = Arc::clone(metrics);
            let completion_probe = lifecycle_probe.cloned();
            tokio::spawn(async move {
                let _response_task = ResponseTaskGuard::new(&completion_metrics);
                let configure_response =
                    await_executor_response(configure_rx, configure_request_id.clone()).await;
                // Send the route-bind acknowledgment as soon as configure succeeds.
                // Installing completed search or callgraph builds only refreshes cached
                // read data, so a later maintenance pass can do it without delaying the
                // daemon's confirmation that the route is usable.
                let completion = RouteBindCompletion {
                    expected_snapshot_id,
                    applied_snapshot_id: match applied_snapshot.load(Ordering::Acquire) {
                        0 => None,
                        id => Some(id),
                    },
                    route: route_key(completion_route_channel, epoch),
                    identity: completion_identity,
                    bind_root_id: completion_root,
                    inserted_new_actor,
                    configure_response,
                    gh_shim_enabled: applied_gh_shim.load(Ordering::Acquire),
                    diagnostics_on_edit,
                    ver: completion_ver,
                    corr: completion_corr,
                    flags: completion_flags,
                };
                if send_counted_channel(
                    &completion_tx,
                    &completion_metrics.control_completion_queued,
                    ControlCompletion::ConfigureReady(completion),
                )
                .await
                .is_err()
                {
                    log::debug!(
                        "subc attach: dropped RouteBind completion for route {} after loop exit",
                        completion_route_channel
                    );
                } else if let Some(probe) = completion_probe {
                    probe.route_bind_completion_queued(completion_corr);
                }
            });

            // Bind completion wakes the health worker. A synchronous census here
            // scans every hosted root before the transport can accept another frame.
            Ok(())
        }
        ModuleControlRequest::HealthCheck {} => {
            metrics.mark_frame_loop_wait("cached_health/writer_queue", None);
            send_cached_health_response(
                tx,
                frame,
                shared_app,
                executor,
                pending_binds,
                metrics,
                health_rollup_cache,
                route_census::snapshot(
                    live_roots,
                    root_channels,
                    routes,
                    active_tool_calls,
                    executor,
                    metrics,
                    Instant::now(),
                )
                .summary(),
                bind_settings.map(|(session, _)| session),
            )
            .await
        }
    }
}

pub(super) fn install_bash_compressor(ctx: &AppContext) {
    // Mirrors main.rs per-actor compressor installation for subc-created actors.
    let filter_registry_handle = ctx.shared_filter_registry();
    let compress_flag = ctx.bash_compress_flag();
    ctx.bash_background().set_compressor_with_exit_code(
        move |command: &str, output: String, exit_code: Option<i64>| {
            if !compress_flag.load(std::sync::atomic::Ordering::Relaxed) {
                return crate::compress::CompressionResult::new(output);
            }
            let registry_guard = match filter_registry_handle.read() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            crate::compress::compress_with_registry_exit_code(
                command,
                &output,
                exit_code,
                &registry_guard,
            )
        },
    );
}
