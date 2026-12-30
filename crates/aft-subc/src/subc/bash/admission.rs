//! Resolve the Bash actor without making the frame loop wait on scheduler contention.

use super::*;

#[cfg(test)]
pub(super) struct SchedulerRetryHooks {
    pub(super) before_lookup: Box<dyn FnOnce() + Send>,
    pub(super) after_lookup: Option<Box<dyn FnOnce(bool) + Send>>,
}

#[cfg(test)]
thread_local! {
    pub(super) static SCHEDULER_RETRY_HOOKS: std::cell::RefCell<Option<SchedulerRetryHooks>> =
        const { std::cell::RefCell::new(None) };
}

#[allow(clippy::too_many_arguments)]
pub fn submit_deferred_bash(
    handles_progress: bool,
    executor: &Arc<Executor>,
    completion_tx: &mpsc::Sender<BashDeferredCompletion>,
    poll_touch_tx: &mpsc::Sender<ProjectRootId>,
    metrics: &Arc<DispatchPathMetrics>,
    dispatch: DispatchFn,
    root: ProjectRootId,
    project_root: PathBuf,
    session_id: String,
    request_id: String,
    route: RouteChannel,
    corr: u64,
    flags: Flags,
    ver: u8,
    arguments: Value,
    format_context: crate::subc_format::FormatContext,
    cancel: BashWaitCancel,
    bind_trust: BindTrust,
    spawn_principal: crate::sandbox_spawn::AuthenticatedPrincipal,
    edit_slot_survives: Option<bool>,
    call_key: Option<String>,
    // The v1 `bash` schema pin the call carried, if any. It is installed
    // around the dispatch (see `with_schema_pin`) so the spawned task
    // records it; a pinless call leaves no view record.
    schema_pin: Option<String>,
    permissions_granted: Option<Vec<String>>,
    repeat: Option<crate::run_tool_call::RepeatObservation>,
    worker_session: bool,
    worker_preset: bool,
    worker_jail: bool,
    server_completion: bool,
    remote_source: remote_policy::RemoteSource,
    reply_budget: impl Into<crate::blocking_wait::ReplyBudget>,
) {
    let reply_budget = reply_budget.into();
    metrics.set_bash_unanswered_deadline(route, corr, reply_budget.deadline);
    let identity = secret_consent::current_identity();
    let escape = if consent::sandbox_escape::argument(&arguments).is_some() {
        use aft_engine::sandbox_spawn::sandbox_escape::{NO_CARD, REFUSED_CODE};
        let check = identity.as_ref().map_or_else(
            || Err(Response::error(&request_id, REFUSED_CODE, NO_CARD)),
            |identity| {
                consent::sandbox_escape::preflight_for_call(
                    executor,
                    identity,
                    &request_id,
                    &arguments,
                )
            },
        );
        match check {
            Ok(escape) => escape,
            Err(response) => {
                let result = bash_result_from_response(response, &format_context);
                let completion_tx = completion_tx.clone();
                let metrics = metrics.clone();
                tokio::spawn(async move {
                    send_bash_deferred_completion(
                        &completion_tx,
                        &metrics,
                        route,
                        corr,
                        flags,
                        ver,
                        root,
                        request_id,
                        Some(result),
                        false,
                    )
                    .await;
                });
                return;
            }
        }
    } else {
        false
    };
    // A sudo command waits for the person before it starts. Submit it as a call
    // that can be held, so the wait takes no startup time and no executor lane.
    #[cfg(unix)]
    let sudo = consent::sudo::requested(&arguments);
    #[cfg(not(unix))]
    let sudo = false;
    let program = identity.filter(|identity| {
        escape
            || sudo
            || program_approval::may_ask_about_returned_files(executor, identity, &root, &arguments)
            || (identity
                .run_owner
                .as_ref()
                .is_some_and(|owner| matches!(owner.kind, codemode::RunKind::Agent { .. }))
                && matches!(
                    access_grants::ask_route(identity),
                    crate::access_policy::AskRoute::Consent { .. }
                ))
    });
    if let Some(identity) = program.filter(|_| permissions_granted.is_none()) {
        program_approval::submit(
            identity,
            handles_progress,
            executor,
            completion_tx,
            poll_touch_tx,
            metrics,
            dispatch,
            root,
            project_root,
            session_id,
            request_id,
            route,
            corr,
            flags,
            ver,
            arguments,
            format_context,
            cancel,
            bind_trust,
            spawn_principal,
            edit_slot_survives,
            call_key,
            schema_pin,
            repeat,
            worker_session,
            worker_preset,
            worker_jail,
            server_completion,
            remote_source,
            reply_budget,
        );
        return;
    }
    // Granted permissions resume a call after a prompt, which may outlast the
    // startup allowance. Start admission now, but keep the caller's reply clock.
    if permissions_granted.is_some() {
        metrics
            .step_order
            .shell_phase(route, corr, super::super::step_order::BashPhase::Starting);
    }
    let startup_started_at = if permissions_granted.is_some() {
        reply_budget.now()
    } else {
        reply_budget.received_at
    };
    #[cfg(any(test, all(unix, feature = "test-hooks")))]
    let timing_for_test = BASH_TIMING_FOR_TEST.with(|slot| slot.borrow().clone());
    let state = executor.try_actor_context(&root);
    // Keep the frame loop's 5 ms probe, but a preempted scheduler lock holder
    // should not refuse a shell that still has time to start.
    let lookup_root = state.is_none().then(|| root.clone());
    let retry = lookup_root.as_ref().map(|root| {
        let claim = metrics.held_bash_calls.insert(route, corr);
        let spawn_cancel = JobCancellation::new();
        if let Some(session) = stop_session::key_for_principal(&spawn_principal) {
            metrics.held_bash_calls.record_startup(
                route,
                corr,
                drain::BashStartup {
                    session,
                    root: root.clone(),
                    receipt: None,
                    cancel: spawn_cancel.clone(),
                },
            );
        }
        (claim, spawn_cancel)
    });
    let submit = move |state: Option<Option<Arc<AppContext>>>,
                       retry: Option<(Arc<drain::BashCallClaim>, JobCancellation)>,
                       cancel: BashWaitCancel,
                       executor: &Arc<Executor>,
                       completion_tx: &mpsc::Sender<BashDeferredCompletion>,
                       poll_touch_tx: &mpsc::Sender<ProjectRootId>,
                       metrics: &Arc<DispatchPathMetrics>| {
        let cancelled = retry.as_ref().is_some_and(|(claim, token)| {
            claim.cancel_requested()
                || token.cancel_requested_before_commit()
                || cancel.connection.is_cancelled()
                || cancel.route.is_cancelled()
        });
        let draining = retry.is_some() && cancel.drain.is_active();
        let spawn_ctx = match state {
            Some(Some(ctx)) if !cancelled && !draining => ctx,
            state => {
                let (code, message) = if cancelled {
                    ("request_cancelled", "request cancelled before execution")
                } else {
                    let code = if state.is_some() && !draining {
                        "actor_not_registered"
                    } else {
                        "executor_busy"
                    };
                    (
                        code,
                        "bash refused before startup: executor admission state is unavailable",
                    )
                };
                let response = Response::error(&request_id, code, message);
                let result = bash_result_from_response(response, &format_context);
                let completion_tx = completion_tx.clone();
                let metrics = metrics.clone();
                tokio::spawn(async move {
                    send_bash_deferred_completion(
                        &completion_tx,
                        &metrics,
                        route,
                        corr,
                        flags,
                        ver,
                        root,
                        request_id,
                        Some(result),
                        false,
                    )
                    .await;
                });
                return;
            }
        };
        submit_admitted_bash(
            handles_progress,
            executor,
            completion_tx,
            poll_touch_tx,
            metrics,
            dispatch,
            root,
            project_root,
            session_id,
            request_id,
            route,
            corr,
            flags,
            ver,
            arguments,
            format_context,
            cancel,
            bind_trust,
            spawn_principal,
            edit_slot_survives,
            call_key,
            schema_pin,
            permissions_granted,
            repeat,
            worker_session,
            worker_preset,
            worker_jail,
            server_completion,
            remote_source,
            reply_budget,
            startup_started_at,
            spawn_ctx,
            retry,
            #[cfg(any(test, all(unix, feature = "test-hooks")))]
            timing_for_test,
        );
    };
    let Some(lookup_root) = lookup_root else {
        submit(
            state,
            retry,
            cancel,
            executor,
            completion_tx,
            poll_touch_tx,
            metrics,
        );
        return;
    };

    // The actor supplies the configured startup window after lookup. Until then,
    // use the startup ceiling and the caller's reply budget: scheduler contention
    // consumes time from those same budgets, not a separate allowance.
    let retry_deadline =
        reply_budget.cap(startup_started_at + Duration::from_millis(BASH_STARTUP_MAX_MS));
    let lookup_executor = executor.clone();
    let executor = executor.clone();
    let completion_tx = completion_tx.clone();
    let poll_touch_tx = poll_touch_tx.clone();
    let metrics = metrics.clone();
    let identity = secret_consent::current_identity();
    let grant_scope = crate::access_policy::current_scope();
    let grant_denial = crate::access_policy::scope_grants_denial();
    let ask_route = crate::access_policy::current_ask_route();
    #[cfg(test)]
    let hooks = SCHEDULER_RETRY_HOOKS.with(|slot| slot.take());
    tokio::spawn(async move {
        let mut lookup = tokio::task::spawn_blocking(move || {
            #[cfg(test)]
            let after_lookup = hooks.and_then(|hooks| {
                (hooks.before_lookup)();
                hooks.after_lookup
            });
            let remaining = retry_deadline.saturating_duration_since(reply_budget.now());
            let state = if remaining.is_zero() {
                None
            } else {
                lookup_executor.actor_context_for(&lookup_root, remaining)
            };
            #[cfg(test)]
            if let Some(after_lookup) = after_lookup {
                after_lookup(matches!(&state, Some(Some(_))));
            }
            state
        });
        let (claim, _) = retry.as_ref().expect("a deferred lookup holds its call");
        let state = tokio::select! {
            biased;
            _ = claim.cancelled() => None,
            _ = cancel.cancelled() => None,
            result = reply_budget.timeout_at(retry_deadline, &mut lookup) => match result {
                Ok(Ok(state)) if reply_budget.now() < retry_deadline => state,
                _ => None,
            },
        };
        if state.is_none() {
            // Abort queued work. If the lock lookup is already running, its
            // result belongs only to this handle and cannot dispatch the call.
            lookup.abort();
        }
        // Capture the route's authority on the caller's thread, and restore it
        // only for synchronous dispatch preparation on this task's thread.
        let _identity = secret_consent::SecretIdentityGuard::install_optional(identity);
        let _scope = crate::access_policy::scope_guard(grant_scope);
        let _denial = crate::access_policy::scope_grants_guard(grant_denial);
        let _ask = crate::access_policy::ask_route_guard(Some(ask_route));
        submit(
            state,
            retry,
            cancel,
            &executor,
            &completion_tx,
            &poll_touch_tx,
            &metrics,
        );
    });
}
