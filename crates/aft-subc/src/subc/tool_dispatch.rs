//! Tool-call admission, permission waits, and executor dispatch.

use super::*;

pub(super) mod harness_display;
mod reply_availability;

pub(super) fn dispatch_bash_status(
    identity: &RouteIdentity,
    request: &RawRequest,
    ctx: &AppContext,
) -> Response {
    // Background tasks started by a program belong to its owning route so
    // that ending the program's run doesn't stop them.
    let owner_scope = identity
        .run_owner
        .as_ref()
        .and_then(|owner| owner.owner_route.scope.as_ref());
    let scopes = [identity.scope.as_ref(), owner_scope];
    crate::commands::bash_status::handle_with_task_scopes(
        request,
        ctx,
        carrier_read_only::restricted(identity),
        if owner_scope.is_some() {
            &scopes
        } else {
            &scopes[..1]
        },
    )
}

/// The I/O budget one plain tool-call run gets.
pub(super) fn plain_run_io_budget(corr: u64) -> Duration {
    #[cfg(any(test, feature = "test-hooks"))]
    if let Some(budget) = PLAIN_RUN_IO_BUDGET_FOR_TEST
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&corr)
    {
        return *budget;
    }
    let _ = corr;
    Duration::from_secs(25)
}

/// Per-call (by correlation id) I/O budgets for tests that need a run's
/// budget to run out quickly.
#[cfg(any(test, feature = "test-hooks"))]
pub static PLAIN_RUN_IO_BUDGET_FOR_TEST: std::sync::LazyLock<
    std::sync::Mutex<HashMap<u64, Duration>>,
> = std::sync::LazyLock::new(Default::default);

#[cfg(feature = "test-hooks")]
tokio::task_local! {
    static TOOL_ACCESS_BUDGET_FOR_TEST: Duration;
}

/// Set the OS-access cap for tool calls submitted by this fixture future.
/// Each executor job captures the cap in its budget before leaving the task.
#[cfg(feature = "test-hooks")]
pub fn with_tool_access_budget_for_test<T>(
    cap: Duration,
    call: impl std::future::Future<Output = T>,
) -> impl std::future::Future<Output = T> {
    TOOL_ACCESS_BUDGET_FOR_TEST.scope(cap, call)
}

pub(super) fn tool_call_io_budget(window: Duration) -> crate::bounded_io::Budget {
    let budget = crate::bounded_io::Budget::after(window);
    #[cfg(feature = "test-hooks")]
    if let Ok(cap) = TOOL_ACCESS_BUDGET_FOR_TEST.try_with(|cap| *cap) {
        return budget.with_access_budget(cap);
    }
    budget
}

/// Everything one plain (non-deferred) tool-call run needs, kept so a call
/// held for a consent answer can run again with the approved capabilities.
#[derive(Clone)]
pub(super) struct PlainToolRun {
    pub(super) progress: Option<crate::tool_progress::Progress>,
    pub(super) speech_seed: Option<speech_startup::Launch>,
    pub(super) bare_name: String,
    pub(super) arguments: Value,
    pub(super) read_rules: Option<personal_read_rules::CallRules>,
    pub(super) format_context: crate::subc_format::FormatContext,
    pub(super) tool_call_context: ToolCallContext,
    pub(super) dispatch: DispatchFn,
    pub(super) identity: RouteIdentity,
    pub(super) bind_trust: BindTrust,
    pub(super) request_id: String,
    pub(super) ledger_key: Option<crate::db::call_ledger::Key>,
    pub(super) io_budget: crate::bounded_io::Budget,
    /// Approved work gets this allowance at executor admission, not while it
    /// is still queued. The caller's absolute reply deadline remains the cap.
    pub(super) approved_io_window: Option<Duration>,
    /// When the caller stops waiting for this call's reply. A call held for an
    /// approval can wait past `io_budget`, so a rerun gets a fresh I/O budget
    /// that ends no later than this.
    pub(super) reply_deadline: Instant,
}

impl PlainToolRun {
    pub(super) fn repeat(&self, refused: bool) -> Option<crate::run_tool_call::RepeatObservation> {
        use crate::run_tool_call::RepeatObservation;
        if self.identity.run_owner.is_some() {
            return None;
        }
        let capture = if refused {
            RepeatObservation::for_refused_call
        } else {
            RepeatObservation::for_agent_call
        };
        let worker = self.tool_call_context.worker_session;
        capture(
            &self.identity.session,
            &self.bare_name,
            &self.arguments,
            self.tool_call_context.preview,
            worker,
            self.format_context.bash_watch_available.unwrap_or(worker),
        )
        .map(|repeat| repeat.with_inline_delivery(self.identity.personal_permissions()))
    }

    /// The executor job for one run under `ask_route`. The formatted text and
    /// phase trace go to `done`; the job returns the native response.
    pub(super) fn job(
        &self,
        ask_route: crate::access_policy::AskRoute,
        mut phase_trace: PhaseTrace,
        done: oneshot::Sender<ToolCallCompletion>,
    ) -> crate::context::ExecutorJob {
        if self.approved_io_window.is_some() {
            if let Some(key) = &self.ledger_key {
                rich_ui::display::person_answered(key);
            }
        }
        let run_spec = self.clone();
        let runtime = tokio::runtime::Handle::current();
        let secret_scopes = Some(secret_consent::call_scopes(&self.identity));
        Box::new(move |ctx| {
            let PlainToolRun {
                progress,
                speech_seed,
                bare_name,
                mut arguments,
                read_rules,
                format_context,
                tool_call_context,
                dispatch,
                identity: identity_for_run,
                bind_trust,
                request_id: request_id_for_force,
                ledger_key,
                io_budget,
                approved_io_window,
                reply_deadline,
            } = run_spec;
            let _availability = format_context.enter_reply_availability();
            if let (Some(progress), Some(token)) =
                (progress, crate::executor::current_job_cancellation())
            {
                token.set_progress(progress);
            }
            if identity_for_run.run_owner.is_some() {
                if let Err(response) = tool_provider::check_program_scope(
                    ctx,
                    &request_id_for_force,
                    &identity_for_run,
                ) {
                    return response;
                }
                if let Some(key) = ledger_key.as_ref().filter(|_| approved_io_window.is_some()) {
                    if let Err(response) = tool_provider::begin_approved_call(
                        ctx,
                        key,
                        &request_id_for_force,
                        &identity_for_run,
                    ) {
                        return response;
                    }
                }
            }
            if matches!(ask_route, crate::access_policy::AskRoute::Plugin { .. }) {
                if let Some(args) = arguments.as_object_mut() {
                    args.remove("permissions_granted");
                }
            }
            let plugin_approval = match &ask_route {
                crate::access_policy::AskRoute::Plugin { scope, once } => {
                    Some((scope.clone(), once.clone()))
                }
                _ => None,
            };
            let io_budget = if let Some(window) = approved_io_window {
                let budget = crate::bounded_io::Budget::after(window)
                    .capped(reply_deadline)
                    .without_waits_until(reply_deadline);
                #[cfg(feature = "test-hooks")]
                let budget = budget.with_access_budget(io_budget.access_budget_for_test());
                #[cfg(any(test, feature = "test-hooks"))]
                standalone::note_rerun_budget_for_test(budget.deadline);
                budget
            } else {
                io_budget
            };
            let _io = crate::bounded_io::enter(Some(io_budget.clone()));
            let _fetch_deadline = secret_consent::FetchReplyDeadline::enter(reply_deadline);
            let _secret_scope = secret_consent::SecretScopeGuard::install(secret_scopes);
            let _identity = installed_routes::ToolIdentity::enter(&identity_for_run);
            let _saved_outputs = crate::saved_outputs::enter(identity_for_run.saved_output_route());
            let personal_rules_only = identity_for_run.personal_permissions()
                && matches!(identity_for_run.harness.as_str(), "opencode" | "opencode2")
                && ctx.request_outside_roots(&request_id_for_force)
                    == crate::access_policy::OutsideRoots::Allow;
            // Translation resolves tool paths before dispatch. Keep the agent's
            // spelling for messages about folders a walk could not read, without
            // changing the translated paths.
            let walk_argument = match bare_name.as_str() {
                "glob" | "grep" | "search" => arguments.get("path"),
                "outline" => arguments.get("target"),
                _ => None,
            };
            if let Some(argument) = walk_argument {
                let names = argument.as_str().into_iter().chain(
                    argument
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str),
                );
                for name in names.filter(|name| !name.contains("://") && !name.is_empty()) {
                    let root = tool_call_context
                        .project_root
                        .join(crate::git_root_resolution::expand_tilde(name));
                    crate::bounded_io::name_walk_root(&root, Path::new(name));
                }
            }
            let _result_body = result_body::enter(identity_for_run.tool_result_body);
            let private_render = read_rules
                .as_ref()
                .is_some_and(|rules| rules.filter().is_some())
                && matches!(bare_name.as_str(), "outline" | "zoom");
            let _display = rich_ui::display::enter(ledger_key.as_ref().filter(|_| !private_render));
            let _task_identity =
                crate::bash_background::task_identity_scope(Some(identity_for_run.task_identity()));
            let observation_only = carrier_read_only::restricted(&identity_for_run);
            let run_id = identity_for_run
                .run_owner
                .as_ref()
                .map(|owner| owner.run_id.as_str());
            phase_trace.mark_job_admitted();
            log_ctx::with_context(Some(identity_for_run.log_session()), || {
                // Both the tool's run and the reply's finishing use the trace.
                let phase_trace = std::cell::RefCell::new(Some(phase_trace));
                let display = (!tool_call_context.preview && !private_render)
                    .then(|| harness_display::enabled(ctx, &identity_for_run))
                    .flatten();
                // Pi needs raw text for scripts, but the service must not keep
                // its extra copy in the native result. Preserve the legacy
                // behavior of callers that explicitly requested raw text.
                let capture_read = display == Some(aft_tools::harness_display::Harness::Pi)
                    && bare_name == "read"
                    && arguments.get("raw_text").is_none();
                let capture = display
                    .filter(|_| matches!(bare_name.as_str(), "edit" | "write"))
                    .map(|form| {
                        crate::edit::display_diff::capture(
                            form == aft_tools::harness_display::Harness::OpenCode,
                        )
                    });
                let display_args =
                    display.map(|_| harness_display::arguments(&bare_name, &arguments));
                let observe_in_host = identity_for_run.personal_permissions()
                    && personal_permissions::is_file_tool(&bare_name);
                use crate::run_tool_call::RepeatDelivery;
                let repeat_delivery = if observe_in_host {
                    RepeatDelivery::Held
                } else if identity_for_run.personal_permissions() {
                    RepeatDelivery::Inline
                } else {
                    RepeatDelivery::Routed
                };
                let repeat_text = std::cell::RefCell::new(None);
                let finalizer = |response: &mut Response, text: &mut String, agent_visible| {
                    if observe_in_host {
                        repeat_text.replace(Some(text.clone()));
                    }
                    // A UI copy must leave completions and cancellation notices
                    // available to the session that actually owns the command.
                    if observation_only {
                        crate::tool_output::cap(
                            ctx,
                            &identity_for_run.session,
                            &bare_name,
                            response,
                            text,
                        );
                        return;
                    }
                    crate::response_finalize::finalize_tool_response_with_visibility(
                        response,
                        text,
                        ctx,
                        &identity_for_run.session,
                        &bare_name,
                        bind_trust.allows_bash_observation()
                            && identity_for_run.allows_inline_bg_completions()
                            && !crate::context::confinement::active(),
                        agent_visible,
                    );
                };
                let work = |arguments: Value| {
                    let tool_policy = (!tool_call_context.preview
                        && manifest::tool_call_is_mutating(&bare_name, &arguments))
                    .then(|| {
                        crate::sandbox_spawn::ToolLaunchPolicy::for_session(
                            identity_for_run.spawn_principal.clone(),
                            access_grants::alfonso_worker(&identity_for_run),
                        )
                    });
                    speech_startup::with_launch(
                        speech_seed.clone(),
                        &ctx.storage_dir(),
                        None,
                        || {
                            crate::sandbox_spawn::ToolLaunchPolicy::with_current(
                                tool_policy,
                                || {
                                    let mut trace = phase_trace.borrow_mut();
                                    let dispatch = |mut request: RawRequest, ctx: &AppContext| {
                                        if let Some(refusal) =
                                            read_rules.as_ref().and_then(|rules| {
                                                rules.check_dispatched_paths(&request)
                                            })
                                        {
                                            return refusal;
                                        }
                                        if capture_read {
                                            request.params["raw_text"] = Value::Bool(true);
                                        }
                                        // Keep ordinary status and the native disabled-shell
                                        // refusal on the usual command dispatch path.
                                        if bare_name == "bash_status"
                                            && (observation_only
                                                || (ctx.config().bash.enabled
                                                    && manifest::tool_call_is_mutating(
                                                        &bare_name,
                                                        &request.params,
                                                    )))
                                        {
                                            dispatch_bash_status(&identity_for_run, &request, ctx)
                                        } else {
                                            persistence::history::run_dispatch(
                                                &identity_for_run,
                                                ctx,
                                                request,
                                                &dispatch,
                                            )
                                        }
                                    };
                                    crate::run_tool_call::run_tool_call_with_reply_visibility(
                                        &bare_name,
                                        arguments,
                                        &format_context,
                                        &tool_call_context,
                                        ctx,
                                        &dispatch,
                                        Some(&finalizer),
                                        trace.as_mut(),
                                        run_id.is_some(),
                                        repeat_delivery,
                                    )
                                },
                            )
                        },
                    )
                };
                let finish = |outcome: Result<ToolCallOutcome, Response>| {
                    let outcome = outcome.unwrap_or_else(|response| {
                        ToolCallOutcome::Unary(ToolCallResult {
                            text: crate::subc_format::format_response_with_context(
                                &bare_name,
                                &response,
                                &format_context,
                            ),
                            response,
                        })
                    });
                    match outcome {
                        ToolCallOutcome::Unary(mut result) => {
                            if let Some(rules) = &read_rules {
                                rules.disclose(&mut result);
                            }
                            let personal_outside_ask = identity_for_run.personal_permissions()
                                && consent::requested_ask(&result.response).is_some();
                            if personal_outside_ask
                                && personal_rules_only
                                && ctx.config().file_access.outside_project
                                    == crate::config::OutsideProject::Allow
                            {
                                result.response.data["_personal_rules_only"] = json!(true);
                            }
                            if let Some(args) = display_args.as_ref() {
                                harness_display::attach(
                                    display,
                                    &bare_name,
                                    args,
                                    &mut result,
                                    &tool_call_context.project_root,
                                    capture
                                        .as_ref()
                                        .and_then(crate::edit::display_diff::Guard::take),
                                );
                            }
                            if capture_read {
                                if let Some(data) = result.response.data.as_object_mut() {
                                    data.remove("raw_text");
                                }
                            }
                            if tool_call_context.preview
                                || result.response.data["code"] == "permission_required"
                                || matches!(
                                    bare_name.as_str(),
                                    "hashline_preflight" | "undo_preview" | "checkpoint_paths"
                                )
                            {
                                if let Some((scope, once)) = &plugin_approval {
                                    if !once.is_empty() {
                                        result.response =
                                            crate::access_policy::finish_plugin_response(
                                                scope,
                                                once,
                                                true,
                                                result.response,
                                            );
                                    }
                                }
                            }
                            if let Some(db) = ctx.db().filter(|_| {
                                !identity_for_run.personal_permissions()
                                    && result.response.data["code"] != "path_outside_confined_root"
                            }) {
                                let mut observations = io_budget.permissions();
                                if result.response.data["code"] != "macos_permission_denied" {
                                    observations.retain(|observation| observation.readable);
                                }
                                if !observations.is_empty() {
                                    let identity = identity_for_run.clone();
                                    runtime.spawn(async move {
                                        if let Err(error) = consent::macos_permissions(db, identity, observations).await {
                                            log::warn!("macOS permission card could not be updated: {error:?}");
                                        }
                                    });
                                }
                            }
                            if !personal_outside_ask
                                && result.response.data["code"]
                                    != crate::commands::edit_approval::STALE_APPROVAL
                            {
                                tool_provider::note_native_outcome(
                                    ctx,
                                    ledger_key.as_ref(),
                                    &result.response,
                                    // Only an approved run follows one that asked.
                                    approved_io_window.is_some(),
                                );
                            }
                            let response = result.response;
                            if !private_render {
                                rich_ui::display::handler_ready(ledger_key.as_ref(), &response);
                            }
                            let _ = done.send(ToolCallCompletion {
                                text: result.text,
                                repeat_text: repeat_text.take(),
                                phase_trace: phase_trace
                                    .borrow_mut()
                                    .take()
                                    .expect("the phase trace is taken once"),
                            });
                            response
                        }
                    }
                };
                // Undo history and named checkpoints belong to the issuing route,
                // not to whichever harness configured this shared root last.
                let harness = identity_for_run.harness.clone();
                let admission = persistence::history::admit(ctx, &harness);
                // A codemode program's edits are tagged with its run.
                crate::backup::with_request_harness(&harness, || {
                    crate::backup::with_request_run(run_id, || {
                        crate::backup::boundary::with_history_admission(admission, || {
                            let _read_rules =
                                read_rules.as_ref().and_then(|rules| rules.install(ctx));
                            call_policy::with_tool_call_policy(
                                ctx,
                                &identity_for_run,
                                &request_id_for_force,
                                ask_route,
                                bind_trust,
                                &bare_name,
                                arguments,
                                work,
                                finish,
                            )
                        })
                    })
                })
            })
        })
    }
}

/// Hold a stamped worker's call whose access check asked for permission: the
/// question goes to Cingulate, and the call runs again with what was approved
/// or ends with a named refusal. Returns `None` when nobody waits for the call
/// any more (its ask was withdrawn, or kept for the retry after a transport
/// drop); the call is then no longer tracked.
#[allow(clippy::too_many_arguments)]
async fn hold_for_consent(
    plain_run: &PlainToolRun,
    response: Response,
    text: String,
    executor: &Arc<Executor>,
    lane: Lane,
    route: RouteChannel,
    corr: u64,
    active_tool_calls: &ActiveToolCalls,
    connection_cancel: &PersistentCancelSignal,
    module_drain: &drain::ModuleDrainWindow,
    writer: &WriterSender,
    metrics: &DispatchPathMetrics,
    ver: u8,
    flags: Flags,
) -> Option<(Response, String)> {
    // A consumer answering a reverse elicitation can take longer than the
    // first run's I/O budget; its wait is bounded by the reply deadline
    // instead. A Cingulate hold keeps its existing bound.
    let elicitation = matches!(
        access_grants::ask_route(&plain_run.identity),
        crate::access_policy::AskRoute::Elicitation { .. }
    );
    let reply_deadline = if plain_run.identity.run_owner.is_some() {
        consent::program_reply_deadline()
    } else if elicitation {
        plain_run.reply_deadline
    } else {
        plain_run.io_budget.deadline
    };
    let held = consent::HeldCall {
        reply_deadline,
        identity: plain_run.identity.clone(),
        tool: plain_run.bare_name.clone(),
        arguments: plain_run.arguments.clone(),
        request_id: plain_run.request_id.clone(),
        executor: Arc::clone(executor),
        route,
        corr,
        active: Arc::clone(active_tool_calls),
        connection_cancel: connection_cancel.clone(),
        drain: module_drain.clone(),
        ledger_key: plain_run.ledger_key.clone(),
        shell_claim: None,
    };
    if plain_run.identity.run_owner.is_some() && plain_run.ledger_key.is_some() {
        if consent::persist_permission_hold(&held).await.is_err() {
            return Some((response, text));
        }
        let frame = consent::held_frame(ver, route, corr, flags).ok()?;
        // A held RESPONSE ends the original REQUEST (tool-provider CONTRACT.md
        // §4.4). If the call is approved later, its result is delivered as a
        // separate late result, so this request must send no more keepalives.
        if let Some(progress) = &plain_run.progress {
            progress.close();
        }
        if send_reliable_writer_frame(writer, metrics, frame, "permission hold")
            .await
            .is_err()
        {
            return None;
        }
    }
    let rerun = |ask_route, _shell| {
        let (done_tx, done_rx) = oneshot::channel::<ToolCallCompletion>();
        // Start the renewed allowance when the executor admits the approved
        // work. Queueing after approval must not spend its filesystem budget.
        let mut approved_run = plain_run.clone();
        approved_run.approved_io_window = Some(plain_run_io_budget(corr));
        approved_run.reply_deadline = reply_deadline;
        let job = approved_run.job(ask_route, PhaseTrace::new(Instant::now()), done_tx);
        let rx = resubmit_active_tool_call(
            executor,
            active_tool_calls,
            route,
            corr,
            plain_run.identity.root.clone(),
            lane,
            plain_run.request_id.clone(),
            &plain_run.bare_name,
            job,
        );
        let request_id = plain_run.request_id.clone();
        let bare_name = plain_run.bare_name.clone();
        let format_context = plain_run.format_context.clone();
        async move {
            let response = await_executor_response(rx, request_id).await;
            let text = match done_rx.await {
                Ok(completion) => completion.text,
                Err(_) => crate::subc_format::format_response_with_context(
                    &bare_name,
                    &response,
                    &format_context,
                ),
            };
            Some((response, text))
        }
    };
    let result = if elicitation {
        standalone::run_with_elicitation(
            held,
            (response, text),
            |route| async move {
                rerun(route, Vec::<String>::new())
                    .await
                    .expect("file reruns do not hand off tasks")
            },
            writer,
            metrics,
            ver,
            flags,
        )
        .await
    } else {
        consent::run_with_consent(held, (response, text), rerun).await
    };
    match result {
        Some((mut response, text)) => {
            let was_refused = text.is_none();
            let mut text = text.unwrap_or_else(|| {
                crate::subc_format::format_response_with_context(
                    &plain_run.bare_name,
                    &response,
                    &plain_run.format_context,
                )
            });
            if was_refused && active_tool_call_is_registered(active_tool_calls, route, corr) {
                if let (Some(repeat), Some(ctx)) = (
                    plain_run.repeat(true),
                    executor.actor_context(&plain_run.identity.root),
                ) {
                    repeat.observe(&ctx, &mut response, &mut text);
                }
            }
            Some((response, text))
        }
        None => {
            finish_active_tool_call(active_tool_calls, route, corr);
            None
        }
    }
}

// Direct decoder fixtures use the build's default HELLO capabilities. The live
// loop passes the snapshot of the actual HELLO sent on that connection instead.
#[cfg(any(test, feature = "test-hooks"))]
#[allow(clippy::too_many_arguments)]
pub async fn handle_tool_call(
    tx: &WriterSender,
    frame: &Frame,
    parsed_body: Option<Result<Value, serde_json::Error>>,
    confinement: Option<remote_policy::CarriedConfinement>,
    phase_trace: PhaseTrace,
    routes: &HashMap<RouteChannel, RouteIdentity>,
    pending_binds: &HashMap<RouteChannel, PendingBind>,
    reclaimed_routes: &ReclaimedRoutes,
    live_roots: &mut HashMap<ProjectRootId, RootMeta>,
    executor: &Arc<Executor>,
    active_tool_calls: &ActiveToolCalls,
    pending_deferred_setups: &Arc<PendingDeferredSetups>,
    shutdown: &Arc<Notify>,
    connection_cancel: &PersistentCancelSignal,
    bash_deferred_tx: &mpsc::Sender<bash::BashDeferredCompletion>,
    bash_poll_touch_tx: &mpsc::Sender<ProjectRootId>,
    metrics: &Arc<DispatchPathMetrics>,
    route_bash_cancels: &mut HashMap<RouteChannel, bash::RouteBashCancel>,
    pending_bash_asks: &mut HashMap<ReverseCorrKey, PendingBashAsk>,
    next_bash_ask_corr: &mut u64,
    bg_subs: &mut HashMap<RouteChannel, BgSub>,
    bg_sub_by_session: &mut BgSubsBySession,
    bg_wake_pending: &mut BgWakePending,
    bg_wake_epoch: &mut HashMap<(ProjectRootId, crate::bash_background::TaskIdentity), u64>,
    dispatch: DispatchFn,
    deferred_response_tx: &DeferredResponseSender,
    allow_native_passthrough: bool,
    tool_response_body_limit: usize,
    module_drain: &drain::ModuleDrainWindow,
    daemon_control: Option<&Arc<readiness::DaemonControl>>,
) -> Result<(), SubcError> {
    handle_tool_call_with_capabilities(
        tx,
        frame,
        parsed_body,
        confinement,
        phase_trace,
        routes,
        pending_binds,
        reclaimed_routes,
        live_roots,
        executor,
        active_tool_calls,
        pending_deferred_setups,
        shutdown,
        connection_cancel,
        bash_deferred_tx,
        bash_poll_touch_tx,
        metrics,
        route_bash_cancels,
        pending_bash_asks,
        next_bash_ask_corr,
        bg_subs,
        bg_sub_by_session,
        bg_wake_pending,
        bg_wake_epoch,
        dispatch,
        deferred_response_tx,
        allow_native_passthrough,
        tool_response_body_limit,
        module_drain,
        daemon_control,
        rich_ui::session::ProofCapabilities::from_manifest(&manifest::build_manifest()),
    )
    .await
}

pub(super) fn dispatch_delete_with_history(
    identity: &RouteIdentity,
    ctx: &AppContext,
    deferred_ctx: &Arc<AppContext>,
    request: RawRequest,
    force_restrict: bool,
) -> DispatchOutcome {
    persistence::history::run(
        identity,
        ctx,
        request,
        |request| {
            let outcome = crate::commands::delete_file::handle_delete_deferred_with_restriction(
                &request,
                Arc::clone(deferred_ctx),
                force_restrict,
            );
            if matches!(&outcome, DispatchOutcome::Immediate(_)) {
                deferred_ctx.backup().lock().finish_undo_steps();
            }
            outcome
        },
        DispatchOutcome::Immediate,
    )
}

pub(super) fn needs_first_index_wait(ctx: &AppContext, arguments: &Value) -> bool {
    arguments
        .get("pattern")
        .and_then(Value::as_str)
        .is_none_or(|pattern| pattern.trim().is_empty())
        && crate::commands::semantic_search::first_text_index_wait_needed(ctx)
}

/// Route-channel tool call: `{name, arguments}` → executor lane → dispatch to
/// the sync command core → wrap the structured Response in a CallToolResult
/// `{content, isError}`. Tool-result mapping: the whole `{success, ...}` Response
/// serialized into ONE text block; `isError` carries `success == false`.
pub(super) async fn handle_tool_call_with_capabilities(
    tx: &WriterSender,
    frame: &Frame,
    parsed_body: Option<Result<Value, serde_json::Error>>,
    confinement: Option<remote_policy::CarriedConfinement>,
    mut phase_trace: PhaseTrace,
    routes: &HashMap<RouteChannel, RouteIdentity>,
    pending_binds: &HashMap<RouteChannel, PendingBind>,
    reclaimed_routes: &ReclaimedRoutes,
    live_roots: &mut HashMap<ProjectRootId, RootMeta>,
    executor: &Arc<Executor>,
    active_tool_calls: &ActiveToolCalls,
    pending_deferred_setups: &Arc<PendingDeferredSetups>,
    shutdown: &Arc<Notify>,
    connection_cancel: &PersistentCancelSignal,
    bash_deferred_tx: &mpsc::Sender<bash::BashDeferredCompletion>,
    bash_poll_touch_tx: &mpsc::Sender<ProjectRootId>,
    metrics: &Arc<DispatchPathMetrics>,
    route_bash_cancels: &mut HashMap<RouteChannel, bash::RouteBashCancel>,
    pending_bash_asks: &mut HashMap<ReverseCorrKey, PendingBashAsk>,
    next_bash_ask_corr: &mut u64,
    bg_subs: &mut HashMap<RouteChannel, BgSub>,
    bg_sub_by_session: &mut BgSubsBySession,
    bg_wake_pending: &mut BgWakePending,
    bg_wake_epoch: &mut HashMap<(ProjectRootId, crate::bash_background::TaskIdentity), u64>,
    dispatch: DispatchFn,
    deferred_response_tx: &DeferredResponseSender,
    allow_native_passthrough: bool,
    tool_response_body_limit: usize,
    module_drain: &drain::ModuleDrainWindow,
    daemon_control: Option<&Arc<readiness::DaemonControl>>,
    rich_ui_proofs: rich_ui::session::ProofCapabilities,
) -> Result<(), SubcError> {
    metrics.mark_frame_loop_entry("handle_tool_call", frame);
    let module_draining = module_drain.is_active();
    let route_id = route_key(frame.header.channel, frame.header.epoch);
    if pending_binds.contains_key(&route_id) {
        let error = build_error_frame(
            frame.header.ver,
            frame.header.channel,
            frame.header.epoch,
            frame.header.corr,
            frame.header.flags,
            "route_not_bound",
            "route is not bound before tool call",
        )?;
        return send_reliable_writer_frame(tx, metrics, error, "route_not_bound error").await;
    }

    let Some(identity) = routes.get(&route_id).cloned() else {
        // Both refusals happen before decoding or dispatching the call. Keep
        // them distinct from reclaiming an already-running call: carriers may
        // reopen and resend these requests without duplicating tool effects.
        let (code, message) = if reclaimed_routes.contains(route_id) {
            ("route_reclaimed", ROUTE_RECLAIMED_MESSAGE)
        } else {
            ("route_not_bound", "route is not bound before tool call")
        };
        let error = build_error_frame(
            frame.header.ver,
            frame.header.channel,
            frame.header.epoch,
            frame.header.corr,
            frame.header.flags,
            code,
            message,
        )?;
        return send_reliable_writer_frame(tx, metrics, error, "unbound or reclaimed route error")
            .await;
    };
    let mut envelope = match parsed_body
        .unwrap_or_else(|| serde_json::from_slice::<Value>(&frame.body))
    {
        Ok(envelope) => envelope,
        Err(error) => return refuse_undecodable_route_request(tx, frame, &error, metrics).await,
    };
    let read_rules = match personal_read_rules::CallRules::admit(frame, &envelope, &identity) {
        Ok(rules) => rules,
        Err(error) => return send_provider_error(tx, metrics, frame, error).await,
    };
    let mut reply_budget =
        crate::blocking_wait::ReplyBudget::from_envelope(phase_trace.received_at(), &envelope);
    let request_meta = RequestFrameMeta {
        ver: frame.header.ver,
        flags: frame.header.flags,
        deadline: queued_call::Deadline::from_envelope(phase_trace.received_at(), &envelope),
    };
    let progress = keepalive::channel(
        tx,
        metrics,
        active_tool_calls,
        frame,
        identity.call_keepalive && identity.run_owner.is_none(),
    );
    if let Some(error) = occipital_session_refusal(&identity, &envelope) {
        return send_provider_error(tx, metrics, frame, error).await;
    }
    let fork_tool = match carrier_read_only::admit(&identity, &envelope)
        .and_then(|()| fork_call::admit(&envelope))
    {
        Ok(tool) => tool,
        Err(error) => return send_provider_error(tx, metrics, frame, error).await,
    };
    if envelope
        .get("name")
        .and_then(Value::as_str)
        .is_some_and(|name| matches!(name, "bash" | "powershell"))
    {
        reply_budget = reply_budget
            .after_admission_wait(phase_trace.launch_restore_wait() + phase_trace.step_wait());
    }
    if flow_read::intercept(&identity, &envelope) {
        return flow_read::dispatch(
            tx,
            metrics,
            frame,
            identity,
            envelope,
            routes,
            executor,
            active_tool_calls,
            daemon_control,
        )
        .await;
    }
    let route_closed = identity.custody_route_closed();
    let restore_watcher = !route_closed
        && live_roots
            .get(&identity.root)
            .is_some_and(|meta| meta.idle_artifacts_evicted);
    if let Some(ctx) = executor.actor_context(&identity.root) {
        identity.output_scope.get_or_init(|| {
            Arc::new(crate::output_store::OutputScope::new(
                &ctx,
                &identity.session,
                Some(&identity.harness),
            ))
        });
    }
    if let Some(meta) = live_roots.get_mut(&identity.root) {
        if route_closed {
            // Dispatch after route close is not a rebind. Keep the root's
            // quiescence deadline if this was the last route.
            meta.note_activity();
        } else {
            meta.reactivate_bound();
        }
    }
    if restore_watcher {
        if let Some(ctx) = executor.actor_context(&identity.root) {
            crate::commands::configure::restore_subc_watcher(ctx.clone());
            if crate::commands::configure::ignore_rules_load_pending(&ctx) {
                submit_ignore_rule_load(executor, &identity.root);
            }
        }
    }

    let explicit_operation = envelope.get("op").and_then(Value::as_str);
    // health.digest and bg_events use legacy handlers outside the v1 operation
    // table, and flow reads were intercepted above, so neither reaches here as
    // an unknown op.
    if let Some(operation) = explicit_operation.filter(|operation| {
        !tool_provider::recognized_operation(operation)
            && *operation != crate::commands::health_digest::HEALTH_DIGEST_OPERATION
            && *operation != "bg_events"
    }) {
        let error = subc_protocol::ErrorBody::new(
            "unknown_op",
            format!("aft does not serve op {operation:?} on this route"),
        );
        return send_provider_error(tx, metrics, frame, error).await;
    }
    let operation = explicit_operation.or_else(|| {
        envelope
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| tool_provider::recognized_operation(name))
    });
    if let Some(operation) =
        operation.filter(|operation| tool_provider::recognized_operation(operation))
    {
        if matches!(
            operation,
            "role.describe" | "tool.catalog" | "tool.views" | "grants.list" | "grants.revoke"
        ) {
            let body = if envelope.get("op").is_some() {
                let mut body = envelope.clone();
                body.as_object_mut()
                    .expect("operation envelope is an object")
                    .remove("op");
                body
            } else {
                envelope
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}))
            };
            return submit_provider_read(
                tx,
                frame,
                identity,
                executor,
                active_tool_calls,
                metrics,
                operation,
                body,
                phase_trace,
                request_meta,
            )
            .await;
        }
        if operation != "tool.call" || identity.role != tool_provider::RouteRole::ToolProviderV1 {
            let error = subc_protocol::ErrorBody::new(
                "unsupported_operation",
                "operation is not admitted on this route",
            );
            return send_provider_error(tx, metrics, frame, error).await;
        }
    }
    let not_offered = reply_availability::take_not_offered(&mut envelope);
    let mut route_request = if identity.role == tool_provider::RouteRole::ToolProviderV1 {
        note_route_tool_call(&identity, metrics);
        let mut envelope = envelope;
        if let Some(body) = envelope.as_object_mut() {
            body.remove("read_rules");
        }
        let handles_progress = envelope
            .as_object_mut()
            .and_then(|body| body.remove("handles_progress"))
            .and_then(|value| value.as_bool())
            == Some(true);
        let mut call = match serde_json::from_value::<
            cortexkit_role_tool_provider::call::ToolCallRequest,
        >(envelope)
        {
            Ok(call) => call,
            Err(error) => {
                return send_provider_error(
                    tx,
                    metrics,
                    frame,
                    cortexkit_role_tool_provider::errors::invalid_request(
                        "arguments",
                        error.to_string(),
                    ),
                )
                .await
            }
        };
        if let Err(error) =
            tool_provider::admit_host_catalog(&identity.harness, call.preset.as_deref(), &call.name)
        {
            return send_provider_error(tx, metrics, frame, error).await;
        }
        if call.name == "bash_ack_completions" && runner_notices::runner_route(&identity) {
            return send_provider_error(
                tx,
                metrics,
                frame,
                subc_protocol::ErrorBody::new(
                    "completion_ack_unsupported",
                    "runner completions are acknowledged by session.send",
                ),
            )
            .await;
        }
        match carrier_read_only::admit_operation(&identity, &call.name, &call.arguments) {
            Err(error) => {
                let response = wire::build_carrier_response_frame(
                    frame,
                    None,
                    rich_ui::carrier::error_body(&error.code),
                )?;
                return send_reliable_writer_frame(
                    tx,
                    metrics,
                    response,
                    "carrier admission refusal",
                )
                .await;
            }
            Ok(Some(operation)) => {
                return rich_ui::session::submit(
                    tx,
                    frame,
                    identity,
                    routes,
                    executor,
                    active_tool_calls,
                    metrics,
                    operation,
                    dispatch,
                    rich_ui_proofs,
                    request_meta,
                    reply_budget,
                )
                .await;
            }
            Ok(None) => {}
        }
        if let Some(error) = tool_provider::shell_capability_refusal(
            &call.name,
            tool_provider::admission_trusted(&identity, &call),
        ) {
            return send_provider_error(tx, metrics, frame, error).await;
        }
        let sent_pin = match tool_provider::versions::route_call(
            &mut call,
            executor,
            &identity,
            confinement.as_ref(),
        ) {
            Ok(pin) => pin,
            Err(error) => return send_provider_error(tx, metrics, frame, error).await,
        };
        if let Err(error) = tool_provider::admit_pinned_mode(&call, &identity.call_mode) {
            return send_provider_error(tx, metrics, frame, error).await;
        }
        if let Err(error) = rich_ui::admission::reject_non_carrier(&call.arguments) {
            return send_provider_error(tx, metrics, frame, error).await;
        }
        if identity.personal_permissions() {
            if let Some(key) = call.arguments.as_object().and_then(|args| {
                args.keys()
                    .find(|key| personal_permissions::unoffered_argument(key))
            }) {
                let error = subc_protocol::ErrorBody::new(
                    "argument_not_available",
                    format!("'{key}' isn't available here."),
                );
                return send_provider_error(tx, metrics, frame, error).await;
            }
        }
        let local_secrets = executor
            .actor_context(&identity.root)
            .is_some_and(|ctx| crate::local_secret::setting::enabled(&ctx.config()));
        if let Some(error) =
            tool_provider::local_secret_argument_refusal(&call.name, &call.arguments, local_secrets)
        {
            return send_provider_error(tx, metrics, frame, error).await;
        }
        // Plugin approvals are host metadata, not model arguments. Scoped
        // runner calls and untrusted calls cannot carry plugin approval IDs.
        let plugin_grants = if matches!(
            access_grants::ask_route(&identity),
            crate::access_policy::AskRoute::Plugin { .. }
        ) {
            call.arguments
                .as_object_mut()
                .and_then(|args| args.remove("permissions_granted"))
        } else {
            None
        };
        let role = match tool_provider::versions::admit_routed_call(
            &call,
            &identity,
            frame.header.channel,
            sent_pin.as_deref(),
        ) {
            Ok(role) => role,
            Err(error) => return send_provider_error(tx, metrics, frame, error).await,
        };
        let mut arguments = call.arguments;
        let ignored_arguments = match tool_provider::settle_arguments(&call.name, &mut arguments) {
            Ok(ignored) => ignored,
            Err(error) => return send_provider_error(tx, metrics, frame, error).await,
        };
        if let Some(grants) = plugin_grants {
            arguments
                .as_object_mut()
                .unwrap()
                .insert("permissions_granted".into(), grants);
        }
        if matches!(call.name.as_str(), "bash" | "powershell") {
            let args = arguments
                .as_object_mut()
                .expect("admission validated arguments");
            args.insert("foreground_orchestrate".into(), json!(true));
            args.insert("block_to_completion".into(), json!(true));
            bash::provider_shell_selector(&call.name, args);
        }
        RouteRequest::ToolCall(ToolCallRequest {
            name: call.name,
            handles_progress,
            arguments,
            edit_slot_survives: None,
            preview: false,
            worker_session: false,
            host_tool_names: None,
            preset: call.preset,
            v1_role: Some(role),
            call_key: call.call_key,
            schema_pin: tool_provider::versions::record_pin(sent_pin, call.schema_pin),
            ignored_arguments,
        })
    } else {
        match decode_legacy_route_request(envelope) {
            Ok(request) => request,
            Err(SubcError::Json(error)) => {
                return refuse_undecodable_route_request(tx, frame, &error, metrics).await
            }
            Err(error) => return Err(error),
        }
    };
    if identity.role == tool_provider::RouteRole::Legacy {
        if let RouteRequest::ToolCall(call) = &mut route_request {
            if carrier_read_only::restricted(&identity) {
                call.name = carrier_read_only::internal_name(&call.name).to_owned();
            }
            if let Err(error) =
                admit_confined_call_name(executor, &identity, &mut call.name, confinement.as_ref())
            {
                return send_provider_error(tx, metrics, frame, error).await;
            }
            if let Err(error) = tool_provider::admit_call_mode(&call.name, &identity.call_mode) {
                return send_provider_error(tx, metrics, frame, error).await;
            }
        }
    }
    if matches!(
        route_request,
        RouteRequest::BgEvents(BgEventsRequest {
            op: BgEventsOp::BgEvents
        })
    ) {
        if let Some(old_sub) = bg_subs.get(&route_id).cloned() {
            metrics.record_bg_subscription_ended(
                &old_sub.root,
                &old_sub.session,
                route_id,
                "resubscribe",
            );
            push::send_reliable_bg_stream_end(tx, metrics, route_id, &old_sub).await?;
        }
        // A subscription that arrives while the daemon is draining this module
        // would hold the drain open exactly like the ones ended by the
        // `module.draining` notice, so it is ended at once as well. Ending it is
        // not a delivery loss: completions stay in the per-session registry until
        // acked, and the bridge drains them after it resubscribes.
        let end_cause = if !identity.trust.allows_bash_observation() {
            Some("subscribe-denied")
        } else if module_draining {
            Some("module-draining")
        } else {
            None
        };
        if let Some(end_cause) = end_cause {
            bg_subs.remove(&route_id);
            bg_wake_pending.remove(&route_id);
            remove_bg_subscription_index(bg_sub_by_session, route_id, Some(&identity));
            let denied_sub = BgSub {
                corr: frame.header.corr,
                ver: frame.header.ver,
                flags: frame.header.flags,
                root: identity.root.clone(),
                session: identity.session.clone(),
            };
            metrics.record_bg_subscription_ended(
                &identity.root,
                &identity.session,
                route_id,
                end_cause,
            );
            push::send_reliable_bg_stream_end(tx, metrics, route_id, &denied_sub).await?;
            return Ok(());
        }
        bg_subs.insert(
            route_id,
            BgSub {
                corr: frame.header.corr,
                ver: frame.header.ver,
                flags: frame.header.flags,
                root: identity.root.clone(),
                session: identity.session.clone(),
            },
        );
        insert_bg_subscription_index(
            bg_sub_by_session,
            identity.root.clone(),
            identity.task_identity(),
            route_id,
        );
        metrics.record_bg_subscription_installed(&identity.root, &identity.session, route_id);
        push::arm_bg_wake(
            identity.root.clone(),
            identity.task_identity(),
            route_id,
            bg_wake_pending,
            bg_wake_epoch,
            metrics,
        );
        return Ok(());
    }

    let RouteRequest::ToolCall(mut call) = route_request else {
        unreachable!("background event subscription returned above")
    };
    if let Err(error) = validate_opaque_call_fields(&call) {
        let refusal = opaque_field_refusal_frame(&frame, &error)?;
        return send_reliable_writer_frame(tx, metrics, refusal, "invalid_request refusal").await;
    }
    note_route_tool_call(&identity, metrics);
    let route_scope = identity.tool_scope_kind();
    identity.normalize_tool_preset(&mut call.preset);
    // The preset rule covers the model's tool calls, the names the catalog
    // serves. A legacy route's management op (`op` + `params`) and the
    // plugins' own plumbing commands are not model calls and name no preset.
    let agent_tool = is_subc_agent_core_tool(&call.name);
    // The call's preset decides its role. A v1 call was refused at admission
    // already; a legacy call is refused here, before anything runs, with the
    // same error frame a v1 refusal gets.
    let tool_scope = route_scope.filter(|_| agent_tool);
    let role = match call.caller_role(tool_scope) {
        Ok(role) => role,
        Err(error) => {
            if route_scope.is_some() && agent_tool && call.preset.is_none() {
                tool_provider::log_scoped_preset_refusal(
                    &identity.session,
                    &identity.project_root,
                    frame.header.channel,
                    &call.name,
                );
            }
            return send_provider_error(tx, metrics, frame, error).await;
        }
    };
    if identity.role != tool_provider::RouteRole::ToolProviderV1 && agent_tool {
        if let Err(error) =
            tool_provider::admit_host_catalog(&identity.harness, call.preset.as_deref(), &call.name)
        {
            return send_provider_error(tx, metrics, frame, error).await;
        }
    }
    // The unscoped plugin's worker flag keeps its legacy shell behavior; it
    // does not select a catalog or a frozen worker plan.
    let uses_catalog = call.preset.is_some() || tool_scope.is_some();
    let worker_preset = uses_catalog && role.is_worker();
    if agent_tool && call.preset.is_none() && route_scope.is_none() {
        metrics.record_presetless_tool_call(&identity.harness);
    }
    if role == tool_provider::CallerRole::Reader
        && !tool_provider::READER_TOOLS.contains(&call.name.as_str())
    {
        let error = subc_protocol::ErrorBody::new(
            "unknown_tool",
            format!(
                "tool {:?} is not served by the \"reader\" preset",
                call.name
            ),
        )
        .with_detail(json!({"tool": call.name, "preset": "reader"}));
        return send_provider_error(tx, metrics, frame, error).await;
    }
    if let Some(pin) = call.schema_pin.as_deref() {
        // The pin is only logged: refusing a call built against a catalog
        // version that no longer matches is not implemented yet.
        log::debug!("subc tool call {}: schema_pin={pin}", call.name);
    }
    let call_key = call.call_key;
    // The pin travels with the deferred bash path so the spawned task can
    // record it; every other tool drops it after this log line.
    let schema_pin = call.schema_pin.clone();
    let ledger_key = call_key
        .as_deref()
        .filter(|_| identity.role == tool_provider::RouteRole::ToolProviderV1)
        .map(|key| tool_provider::LedgerEdge::key(&identity, key));
    let reply_custody = ledger_key.is_some() && identity.reply_custody();
    let bare_name = call.name;
    metrics.mark_frame_loop_tool(&bare_name, frame.header.corr);
    codemode::audit_call(&identity, &bare_name, frame.header.corr);
    let mut arguments = strip_agent_preview_arg_owned(call.arguments);
    // Shell policy checks and reply observers must see the same key spellings
    // as shell execution. Catalog admission and request identity precede this.
    let shell_key_error = matches!(bare_name.as_str(), "bash" | "powershell")
        .then(|| crate::subc_translate::normalize_deferred_shell_argument_keys(&mut arguments))
        .and_then(Result::err);
    if bare_name == "bash_watch" {
        if let Some(ctx) = executor.actor_context(&identity.root) {
            let worker_limit_ms = crate::commands::bash_orchestrate::worker_wait_max_ms(&ctx);
            if let Some(wait_ms) = health::bash_watch_warning_wait_ms(
                &arguments,
                role.is_worker(),
                worker_limit_ms,
                ctx.config().bash.watch_sync_max_ms,
            ) {
                metrics.set_bash_watch_unanswered_wait(route_id, frame.header.corr, wait_ms);
            }
        }
    }
    // A keyed watch retains its signal through a runner restart. Only heads
    // use the separate person-message handoff.
    let watch_yield = (bare_name == "bash_watch" && ledger_key.is_some() && identity.call_yield)
        .then(|| {
            metrics.watch_yields.register(
                route_id,
                frame.header.corr,
                stop_session::key_for_route(&identity),
            )
        });
    let watch = watch_yield.clone().map(|signal| DeferredWatch {
        signal,
        identity: identity.clone(),
    });
    // Decided before the arguments move into the job: slow-call logging needs
    // to know whether a person is waiting on this call.
    let caller = if manifest::is_native_plumbing_call(&bare_name, &arguments) {
        crate::logging::ToolCallCaller::Plumbing
    } else {
        crate::logging::ToolCallCaller::Agent
    };
    let mut format_context = crate::subc_format::FormatContext::from_tool_call(
        &bare_name,
        &arguments,
        identity.project_root.as_path(),
    );
    format_context.reply_tool_names = tool_provider::reply_tool_names(identity.role, uses_catalog);
    format_context.argument_notes.ignored = call.ignored_arguments;
    format_context.worker_session = role.is_worker();
    format_context.bash_hint_names =
        crate::bash_background::BashHintNames::for_harness_label(&identity.harness);
    format_context.host_tool_names = call.host_tool_names.as_ref().and_then(|field| {
        crate::host_tool_names::HostToolNames::from_request_field(Some(field))
            .map_err(|error| log::warn!("subc tool call: {error}; using the default tool names"))
            .ok()
    });
    let reply_availability = crate::tool_gate::ReplyToolAvailability::new(
        Arc::clone(&identity.disabled_tools),
        not_offered,
    );
    format_context.bash_watch_available =
        Some(role.has_bash_watch() && reply_availability.offers("bash_watch"));
    if matches!(bare_name.as_ref(), "bash" | "bash_watch")
        && runner_notices::runner_route(&identity)
        && !carrier_read_only::restricted(&identity)
        && reply_availability.offers("conflicts")
    {
        // The native runner receives service-authored text. Legacy OpenCode
        // and Pi plugin routes instead add the hint in their own shell hooks.
        format_context.bash_conflicts_tool =
            Some(format_context.reply_tool_names.name("aft_conflicts"));
    }
    format_context.reply_availability = Some(reply_availability);

    let request_id = format!("subc-{}-{}", frame.header.channel, frame.header.corr);
    format_context.runner_notice =
        runner_notices::code_search_notice(&identity, call_key.as_deref().unwrap_or(&request_id))
            .filter(|_| fork_tool.is_none())
            .map(|notice| Arc::new(notice.with_preset(role)) as _);
    // Pin the response ID only for the fixture's exact probe inputs. Other
    // calls and frame correlation keep their ordinary identities; all native
    // handlers, formatters and wire rendering still run unchanged.
    #[cfg(feature = "test-hooks")]
    let request_id = if std::env::var("AFT_TEST_CONFORMANCE_RESPONSE_ID")
        .ok()
        .and_then(|input| serde_json::from_str::<Value>(&input).ok())
        .and_then(|probes| {
            probes.as_array().map(|items| {
                items.iter().any(|probe| {
                    probe[0].as_str() == Some(bare_name.as_ref()) && probe[1] == arguments
                })
            })
        })
        .unwrap_or(false)
    {
        "conformance-result-probe".to_owned()
    } else {
        request_id
    };
    let bind_trust = identity.trust;
    let personal = identity.personal_permissions();
    let diagnostics_on_edit = live_roots
        .get(&identity.root)
        .map(|meta| meta.diagnostics_on_edit)
        .unwrap_or(false);

    // Refuse disabled tools and persistence-dependent work before admission:
    // a database open can hold the maintenance lane, so checking only inside
    // the executor would leave a tool queued behind that unbounded open.
    // `run_tool_call` checks again when the admitted call runs.
    let disabled_refusal = {
        let _names = format_context.reply_tool_names.enter();
        crate::tool_gate::refusal(
            &request_id,
            &bare_name,
            &arguments,
            &identity.disabled_tools,
        )
    };
    let history_refusal = executor.actor_context(&identity.root).and_then(|ctx| {
        let _availability = format_context.enter_reply_availability();
        crate::commands::history_access::off_refusal(
            &ctx,
            &identity.harness,
            &bare_name,
            &arguments,
            &request_id,
        )
    });
    if let Some(response) = history_refusal
        .or(disabled_refusal)
        .or_else(|| {
            (personal
                && (fork_tool.is_some()
                    || !personal_permissions::allowed_arguments(&bare_name, &arguments)))
            .then(|| personal_permissions::unavailable(&request_id))
        })
        .or_else(|| {
            executor
                .actor_context(&identity.root)
                .and_then(|ctx| ctx.database_runtime_refusal(&request_id, &bare_name))
        })
        .or_else(|| {
            shell_key_error.map(|error| Response::error(&request_id, error.code, error.message))
        })
        .or_else(|| {
            use consent::sandbox_escape::preflight_response;
            if !matches!(bare_name.as_str(), "bash" | "powershell") {
                return None;
            }
            preflight_response(executor, &identity, &request_id, &arguments)
        })
    {
        let text = crate::subc_format::format_response_with_context(
            &bare_name,
            &response,
            &format_context,
        );
        let result = ToolCallResult { text, response };
        let response_frame = build_tool_response_frame_with_limit(
            frame.header.ver,
            route_id,
            frame.header.corr,
            frame.header.flags,
            &result,
            identity.reply_policy(),
            tool_response_body_limit,
        )?;
        return send_reliable_writer_frame(tx, metrics, response_frame, "tool response").await;
    }

    if matches!(bind_trust, BindTrust::Untrusted)
        && is_bash_family_tool(&bare_name)
        && !carrier_read_only::observes_tasks(&identity, &bare_name)
        && (!matches!(bare_name.as_str(), "bash" | "powershell")
            || !identity.consumer_elicitation_capable)
    {
        let response = bash::bash_denied_untrusted_response(request_id.clone());
        let text = crate::subc_format::format_response_with_context(
            &bare_name,
            &response,
            &format_context,
        );
        let result = ToolCallResult { text, response };
        let response_frame = build_tool_response_frame_with_limit(
            frame.header.ver,
            route_id,
            frame.header.corr,
            frame.header.flags,
            &result,
            identity.reply_policy(),
            tool_response_body_limit,
        )?;
        return send_reliable_writer_frame(tx, metrics, response_frame, "tool response").await;
    }

    // A non-core name is NOT in the tool manifest. AFT fails closed and
    // does not trust subc to enforce the manifest: rejecting here is the
    // defense-in-depth backstop that prevents a forwarded native command
    // (e.g. `configure`, which would reach handle_configure and bypass
    // the RouteBind config-trust cap) from ever reaching dispatch. Only
    // the integration-test harness (run_subc_mode_for_test) opens this to
    // drive synthetic native commands through the executor.
    if !is_subc_agent_core_tool(&bare_name)
        && !is_subc_native_plumbing_tool(&bare_name)
        && !allow_native_passthrough
    {
        log::warn!(
            "subc tool call: rejecting non-manifest tool name {:?} on route {} (fail-closed)",
            bare_name,
            frame.header.channel
        );
        let response = Response::error(
            request_id.clone(),
            "unknown_tool",
            format!("tool {:?} is not in the AFT tool manifest", bare_name),
        );
        let text = crate::subc_format::format_response_with_context(
            &bare_name,
            &response,
            &format_context,
        );
        let result = ToolCallResult { text, response };
        let response_frame = build_tool_response_frame_with_limit(
            frame.header.ver,
            route_id,
            frame.header.corr,
            frame.header.flags,
            &result,
            identity.reply_policy(),
            tool_response_body_limit,
        )?;
        return send_reliable_writer_frame(tx, metrics, response_frame, "tool response").await;
    }

    if is_subc_agent_core_tool(&bare_name) || is_subc_native_plumbing_tool(&bare_name) {
        if let Some(meta) = live_roots.get_mut(&identity.root) {
            route_census::note_tool_call(meta, route_id, Instant::now());
        }
        if let Some(ctx) = executor.actor_context(&identity.root) {
            ctx.note_tool_call();
        }
    }

    if matches!(bare_name.as_str(), "bash" | "powershell") {
        // Subc answers bash on its own deferred path, not the shared tool-call
        // runner, so capture direct calls here. A program's shell commands
        // are internal calls, just like its other tools.
        let repeat = if identity.run_owner.is_none() {
            crate::run_tool_call::RepeatObservation::for_agent_call(
                &identity.session,
                &bare_name,
                &arguments,
                call.preview,
                role.is_worker(),
                format_context
                    .bash_watch_available
                    .unwrap_or(role.is_worker()),
            )
            .map(|repeat| repeat.with_inline_delivery(personal))
        } else {
            None
        };
        if (personal || matches!(bind_trust, BindTrust::Untrusted)) && module_draining {
            // A permission ask sent now would hold this call open across the
            // drain; the command has not run, so answer with the retryable
            // restart error instead.
            let response = drain::module_draining_response(&request_id, &bare_name);
            let text = crate::subc_format::format_response_with_context(
                &bare_name,
                &response,
                &format_context,
            );
            let result = ToolCallResult { text, response };
            let response_frame = build_tool_response_frame_with_limit(
                frame.header.ver,
                route_id,
                frame.header.corr,
                frame.header.flags,
                &result,
                identity.reply_policy(),
                tool_response_body_limit,
            )?;
            return send_reliable_writer_frame(tx, metrics, response_frame, "tool response").await;
        }
        if matches!(bind_trust, BindTrust::Untrusted)
            && matches!(
                access_grants::ask_route(&identity),
                crate::access_policy::AskRoute::Unavailable
            )
        {
            // Worker programs and programs without held replies cannot carry
            // an untrusted shell approval through the consent service.
            let error = subc_protocol::ErrorBody::new(
                crate::access_policy::PERMISSION_ASK_UNAVAILABLE,
                "this shell call needs an approval, and a codemode program can't ask for it",
            )
            .with_detail(json!({"permission": "bash", "resource": bare_name}));
            return send_provider_error(tx, metrics, frame, error).await;
        }
        if (personal || matches!(bind_trust, BindTrust::Untrusted)) && identity.run_owner.is_none()
        {
            let plan = match if personal {
                bash::prepare_bash_elicitation_plan(&arguments, &identity.project_root, true)
            } else {
                bash::prepare_untrusted_bash_plan(&arguments, &identity.project_root)
            } {
                Ok(plan) => plan,
                Err(error) => {
                    let response = Response::error(request_id.clone(), error.code, error.message);
                    let text = crate::subc_format::format_response_with_context(
                        &bare_name,
                        &response,
                        &format_context,
                    );
                    let result = ToolCallResult { text, response };
                    let response_frame = build_tool_response_frame_with_limit(
                        frame.header.ver,
                        route_id,
                        frame.header.corr,
                        frame.header.flags,
                        &result,
                        identity.reply_policy(),
                        tool_response_body_limit,
                    )?;
                    return send_reliable_writer_frame(
                        tx,
                        metrics,
                        response_frame,
                        "tool response",
                    )
                    .await;
                }
            };

            let reverse_corr =
                allocate_reverse_corr(pending_bash_asks, route_id, next_bash_ask_corr);
            let (ask_frame, personal_ask) = if personal {
                let outside = executor.actor_context(&identity.root).map_or(
                    crate::access_policy::OutsideRoots::Deny,
                    |ctx| {
                        let _pi = (identity.harness == "pi")
                            .then(|| crate::access_policy::personal_pi_ask_route(Vec::new()));
                        ctx.request_outside_roots(&request_id)
                    },
                );
                let mut questions = personal_permissions::shell_questions(
                    &plan,
                    &identity.harness,
                    &bare_name,
                    outside,
                );
                let refusal = executor.actor_context(&identity.root).and_then(|ctx| {
                    personal_permissions::shell_floor_refusal(&ctx, &request_id, &plan).err()
                });
                let Some(question) = questions.pop_front().filter(|_| {
                    refusal.is_none() && (outside != crate::access_policy::OutsideRoots::Deny
                        || !plan.asks.iter().any(|ask| {
                            ask.kind == crate::bash_permissions::PermissionKind::ExternalDirectory
                        }))
                }) else {
                    let response =
                        refusal.unwrap_or_else(|| personal_permissions::unavailable(&request_id));
                    let text = crate::subc_format::format_response_with_context(
                        &bare_name,
                        &response,
                        &format_context,
                    );
                    let terminal = build_tool_response_frame_with_limit(
                        frame.header.ver,
                        route_id,
                        frame.header.corr,
                        frame.header.flags,
                        &ToolCallResult { text, response },
                        identity.reply_policy(),
                        tool_response_body_limit,
                    )?;
                    return send_reliable_writer_frame(
                        tx,
                        metrics,
                        terminal,
                        "personal shell refusal",
                    )
                    .await;
                };
                let remaining = questions
                    .into_iter()
                    .map(|question| {
                        (
                            allocate_reverse_corr(pending_bash_asks, route_id, next_bash_ask_corr),
                            question,
                        )
                    })
                    .collect();
                (
                    bash_elicitation::build_request_frame(
                        frame.header.ver,
                        route_id,
                        reverse_corr,
                        frame.header.flags,
                        &question.body(frame.header.corr, call_key.as_deref()),
                    )?,
                    Some(PersonalBashAsk {
                        command: plan.command.clone(),
                        harness: identity.harness.clone(),
                        shell: bare_name.clone(),
                        headless_outside: question.allow_without_screen(&identity.harness),
                        current: reverse_corr,
                        remaining,
                        answered: false,
                    }),
                )
            } else {
                (
                    build_bash_elicitation_request_frame(
                        frame.header.ver,
                        route_id,
                        reverse_corr,
                        frame.header.flags,
                        &plan.command,
                        &plan.asks,
                    )?,
                    None,
                )
            };

            let meta = live_roots
                .entry(identity.root.clone())
                .or_insert_with(|| RootMeta::new(Instant::now()));
            meta.active_bash_waits = meta.active_bash_waits.saturating_add(1);
            if !route_closed {
                meta.reactivate_bound();
            }

            let route_cancel =
                route_bash_cancels
                    .entry(route_id)
                    .or_insert_with(|| bash::RouteBashCancel {
                        token: PersistentCancelSignal::new(),
                        active_waits: 0,
                    });
            route_cancel.active_waits = route_cancel.active_waits.saturating_add(1);
            let cancel = bash::BashWaitCancel {
                keepalive: progress.clone(),
                speech_seed: speech_launch_seed(&identity, route_id, daemon_control, routes),
                run_scope: identity.run_scope.get().cloned(),
                scope: identity.scope.clone(),
                late_results: identity.role == tool_provider::RouteRole::ToolProviderV1
                    && identity.scope.is_some()
                    && call_key.is_some(),
                ledger_carrier: identity
                    .run_owner
                    .as_ref()
                    .map(|owner| owner.ledger_carrier()),
                connection: connection_cancel.clone(),
                route: route_cancel.wait_signal(reply_custody || personal),
                drain: module_drain.clone(),
            };
            pending_bash_asks.insert(
                ReverseCorrKey {
                    route: route_id,
                    corr: reverse_corr,
                },
                PendingBashAsk {
                    personal: personal_ask,
                    custody_identity: reply_custody.then(|| identity.clone()),
                    handles_progress: call.handles_progress,
                    route: route_id,
                    tool_corr: frame.header.corr,
                    tool_flags: frame.header.flags,
                    tool_ver: frame.header.ver,
                    root: identity.root.clone(),
                    project_root: identity.project_root.clone(),
                    session_id: identity.session.clone(),
                    spawn_principal: identity.spawn_principal.clone(),
                    edit_slot_survives: call.edit_slot_survives,
                    call_key,
                    request_id,
                    arguments,
                    format_context,
                    cancel,
                    grants: plan.grants,
                    repeat: repeat.and_then(|repeat| {
                        executor
                            .actor_context(&identity.root)
                            .map(|ctx| (Arc::downgrade(&ctx), repeat))
                    }),
                    worker_session: role.is_worker(),
                    worker_preset,
                    reply_budget,
                    asked_at: Instant::now(),
                    expires_at: if personal {
                        Instant::now() + personal_permissions::QUESTION_LIMIT
                    } else {
                        reply_budget.cap(Instant::now() + bash_elicitation_timeout())
                    },
                },
            );
            metrics.step_order.shell_phase(
                route_id,
                frame.header.corr,
                super::step_order::BashPhase::PermissionAsk,
            );
            return send_reliable_writer_frame(tx, metrics, ask_frame, "bash elicitation request")
                .await;
        }

        let meta = live_roots
            .entry(identity.root.clone())
            .or_insert_with(|| RootMeta::new(Instant::now()));
        meta.active_bash_waits = meta.active_bash_waits.saturating_add(1);
        if !route_closed {
            meta.reactivate_bound();
        }

        let route_cancel =
            route_bash_cancels
                .entry(route_id)
                .or_insert_with(|| bash::RouteBashCancel {
                    token: PersistentCancelSignal::new(),
                    active_waits: 0,
                });
        route_cancel.active_waits = route_cancel.active_waits.saturating_add(1);
        let cancel = bash::BashWaitCancel {
            keepalive: progress.clone(),
            speech_seed: speech_launch_seed(&identity, route_id, daemon_control, routes),
            run_scope: identity.run_scope.get().cloned(),
            scope: identity.scope.clone(),
            late_results: identity.role == tool_provider::RouteRole::ToolProviderV1
                && identity.scope.is_some()
                && call_key.is_some(),
            ledger_carrier: identity
                .run_owner
                .as_ref()
                .map(|owner| owner.ledger_carrier()),
            connection: connection_cancel.clone(),
            route: route_cancel.wait_signal(reply_custody),
            drain: module_drain.clone(),
        };

        let _grant_scope =
            crate::access_policy::scope_guard(Some(access_grants::call_scope(&identity)));
        let _grants =
            crate::access_policy::scope_grants_guard(access_grants::scope_grants_denial(&identity));
        let _secret_identity = secret_consent::SecretIdentityGuard::install(identity.clone());
        let _ask_route = crate::access_policy::ask_route_guard(Some(
            access_grants::ask_route_for_call(&identity, &bare_name, &arguments),
        ));
        bash::submit_deferred_bash(
            call.handles_progress,
            executor,
            bash_deferred_tx,
            bash_poll_touch_tx,
            metrics,
            dispatch,
            identity.root.clone(),
            identity.project_root.clone(),
            identity.session.clone(),
            request_id,
            route_id,
            frame.header.corr,
            frame.header.flags,
            frame.header.ver,
            arguments,
            format_context,
            cancel,
            bind_trust,
            identity.spawn_principal.clone(),
            call.edit_slot_survives,
            call_key,
            schema_pin,
            None,
            repeat,
            role.is_worker(),
            worker_preset,
            access_grants::alfonso_worker(&identity),
            identity.role == tool_provider::RouteRole::ToolProviderV1,
            remote_policy::source(&identity, uses_catalog.then(|| role.preset().name())),
            reply_budget,
        );
        return Ok(());
    }

    let rust_analyzer_session =
        access_grants::rust_analyzer_session(&identity, role, call.worker_session);
    if bare_name != "inspect" && (agent_tool || access_grants::alfonso_worker(&identity)) {
        if let Some((ctx, session)) = executor
            .actor_context(&identity.root)
            .zip(rust_analyzer_session)
        {
            ctx.note_rust_analyzer_session_on_request_loop(session);
        }
    }
    let lane = queued_call::lane(executor, &identity.root, &bare_name, &arguments);
    let tool_call_context = ToolCallContext {
        project_root: identity.project_root.clone(),
        session_id: Some(identity.session.clone()),
        request_id: request_id.clone(),
        diagnostics_on_edit,
        preview: call.preview,
        edit_slot_survives: call.edit_slot_survives,
        report_registration_downgrade: identity.role == tool_provider::RouteRole::Legacy,
        standard_edit_grammar: identity.role == tool_provider::RouteRole::ToolProviderV1,
        head_catalog_key: (role == tool_provider::CallerRole::Head)
            .then(|| tool_provider::head_catalog_key(&identity))
            .flatten(),
        disabled_tools: Some(Arc::clone(&identity.disabled_tools)),
        worker_session: role.is_worker(),
        host_tool_names: format_context.host_tool_names.clone(),
    };

    let uses_deferred_response_seam = bare_name == "inspect"
        || bare_name == "bash_watch"
        || bare_name == "delete"
        || (bare_name == "search"
            && !personal
            && executor
                .actor_context(&identity.root)
                .is_some_and(|ctx| needs_first_index_wait(&ctx, &arguments)))
        || crate::commands::lsp_navigation::is_lsp_navigation_command(&bare_name);
    // Personal file calls enter their deferred handlers only after the host's
    // authorization stage. Watches have no such stage.
    if uses_deferred_response_seam && (!personal || bare_name == "bash_watch") {
        let Some(deferred_ctx) = executor.actor_context(&identity.root) else {
            let response = Response::error(
                &request_id,
                "actor_not_registered",
                "executor actor is not registered",
            );
            let text = crate::subc_format::format_response_with_context(
                &bare_name,
                &response,
                &format_context,
            );
            let result = ToolCallResult { text, response };
            let response_frame = build_tool_response_frame_with_limit(
                frame.header.ver,
                route_id,
                frame.header.corr,
                frame.header.flags,
                &result,
                identity.reply_policy(),
                tool_response_body_limit,
            )?;
            return send_reliable_writer_frame(tx, metrics, response_frame, "tool response").await;
        };
        let identity_for_run = identity.clone();
        let request_id_for_force = request_id.clone();
        let format_context_for_run = format_context.clone();
        let bare_name_for_run = bare_name.clone();
        let ledger_key_for_setup = ledger_key.clone();
        // A stamped worker's call that asks during setup is held for consent
        // and, once approved, runs again on the plain tool-call path.
        let consent_run = matches!(
            access_grants::ask_route(&identity),
            crate::access_policy::AskRoute::Consent { .. }
                | crate::access_policy::AskRoute::Elicitation { .. }
        )
        .then(|| PlainToolRun {
            read_rules: None,
            progress: progress.clone(),
            speech_seed: speech_launch_seed(&identity, route_id, daemon_control, routes),
            bare_name: bare_name.clone(),
            arguments: arguments.clone(),
            format_context: format_context.clone(),
            tool_call_context: tool_call_context.clone(),
            dispatch,
            identity: identity.clone(),
            bind_trust,
            request_id: request_id.clone(),
            ledger_key: ledger_key.clone(),
            // Waiting for an index that is being built isn't reading.
            io_budget: tool_call_io_budget(plain_run_io_budget(frame.header.corr))
                .without_waits_until(reply_budget.deadline),
            approved_io_window: None,
            reply_deadline: reply_budget.deadline,
        });
        let (setup_tx, setup_rx) = oneshot::channel::<DeferredSetupOutcome>();
        let completion_wake = deferred_response_tx.wake.clone();
        let runtime = tokio::runtime::Handle::current();
        let io_budget = consent_run
            .as_ref()
            .map(|run| run.io_budget.clone())
            .unwrap_or_else(|| {
                tool_call_io_budget(Duration::from_secs(25))
                    .without_waits_until(reply_budget.deadline)
            });
        phase_trace.mark_executor_submitted();
        // The vault scopes are read once per submitted call, outside the job,
        // from the same identity the job runs with. A launch inside the job
        // reads them through `SecretScopeGuard`, so a background command keeps
        // them for its whole life.
        let secret_scopes = Some(secret_consent::call_scopes(&identity_for_run));
        let fetch_reply_deadline = reply_budget.deadline;
        let watch_timing = if bare_name == "bash_watch" {
            metrics.watch_reply_timing(route_id, frame.header.corr)
        } else {
            None
        };
        let job: crate::context::ExecutorJob = Box::new(move |ctx| {
            let _names = format_context_for_run.reply_tool_names.enter();
            let _availability = format_context_for_run.enter_reply_availability();
            let _io = crate::bounded_io::enter(Some(io_budget.clone()));
            let _fetch_deadline = secret_consent::FetchReplyDeadline::enter(fetch_reply_deadline);
            let _deferred_wake_scope = completion_wake.install();
            let _secret_scope = secret_consent::SecretScopeGuard::install(secret_scopes.clone());
            let _identity = installed_routes::ToolIdentity::enter(&identity_for_run);
            let _grant_scope = crate::access_policy::scope_guard(Some(access_grants::call_scope(
                &identity_for_run,
            )));
            let _grants = crate::access_policy::scope_grants_guard(
                access_grants::scope_grants_denial(&identity_for_run),
            );
            let _head = call_policy::head_scope_guard(&identity_for_run, bind_trust);
            let _server_caller =
                call_policy::server_caller_guard(ctx, &identity_for_run, bind_trust);
            let _settings_notes =
                settings::record_settings_edits(ctx, &identity_for_run, bind_trust);
            let _ask_route = crate::access_policy::ask_route_guard(Some(fork_call::ask_route(
                fork_tool.as_deref(),
                access_grants::ask_route_for_call(
                    &identity_for_run,
                    &bare_name_for_run,
                    &arguments,
                ),
            )));
            if matches!(
                crate::access_policy::current_ask_route(),
                crate::access_policy::AskRoute::Plugin { .. }
            ) {
                ctx.mark_standalone_plugin_host();
            }
            let mut arguments = arguments;
            if matches!(
                access_grants::ask_route(&identity_for_run),
                crate::access_policy::AskRoute::Plugin { .. }
            ) {
                if let Some(args) = arguments.as_object_mut() {
                    args.remove("permissions_granted");
                }
            }
            phase_trace.mark_job_admitted();
            // Admission for this deferred tool call: pin the config so the
            // preflight and the deferred worker share one snapshot.
            let _config_pin = ctx.pin_config();
            let _read_deny = ctx.read_deny_guard();
            let _shares = ctx.network_share_guard(&request_id_for_force);
            let _own_workspace = ctx.own_workspace_guard();
            let _judged = ctx.judged_call_guard(matches!(bind_trust, BindTrust::Untrusted));
            // A search is the only call of a confined session that is deferred.
            // It gets the same path checks as a call that is not.
            let admission = if bare_name_for_run == "search" {
                remote_policy::with_call_policy(
                    ctx,
                    &identity_for_run,
                    &request_id_for_force,
                    &bare_name_for_run,
                    arguments.clone(),
                    |_| (),
                )
            } else {
                Ok(())
            };
            let confined = bare_name_for_run == "search"
                && remote_policy::confined(ctx, &identity_for_run) != Ok(false);
            let response = log_ctx::with_context(Some(identity_for_run.log_session()), || {
                let run = || match admission
                    .map_err(|response| ToolCallResult {
                        text: crate::subc_format::format_response_with_context(
                            &bare_name_for_run,
                            &response,
                            &format_context_for_run,
                        ),
                        response,
                    })
                    .and_then(|()| {
                        prepare_tool_call(
                            &bare_name_for_run,
                            arguments,
                            &format_context_for_run,
                            &tool_call_context,
                            ctx,
                            Some(&mut phase_trace),
                        )
                    }) {
                    Err(mut result) => {
                        result.response = crate::bounded_io::finish_response(result.response);
                        tool_provider::note_native_outcome(
                            ctx,
                            ledger_key_for_setup.as_ref(),
                            &result.response,
                            false,
                        );
                        let response = result.response;
                        let _ = setup_tx.send(DeferredSetupOutcome::Immediate {
                            text: result.text,
                            phase_trace,
                        });
                        response
                    }
                    Ok(prepared) => {
                        let (request, surface_downgraded, reply) = prepared.into_parts();
                        let outcome = if bare_name_for_run == "inspect" {
                            crate::commands::inspect::handle_inspect_deferred_with_reply_deadline(
                                &request,
                                Arc::clone(&deferred_ctx),
                                matches!(bind_trust, BindTrust::Untrusted),
                                Some(reply_budget.deadline),
                                rust_analyzer_session,
                            )
                        } else if bare_name_for_run == "search" {
                            phase_trace.note_arg_shape(crate::run_tool_call::tool_call_arg_shape(
                                &request,
                            ));
                            let wait_fields = phase_trace.deferred_search_wait_fields();
                            let _display = rich_ui::display::enter(ledger_key_for_setup.as_ref());
                            crate::commands::semantic_search::handle_first_index_search_deferred(
                                &request,
                                Arc::clone(&deferred_ctx),
                                matches!(bind_trust, BindTrust::Untrusted),
                                reply_budget.deadline,
                                Some(wait_fields),
                            )
                        } else if bare_name_for_run == "delete" {
                            dispatch_delete_with_history(
                                &identity_for_run,
                                ctx,
                                &deferred_ctx,
                                request,
                                matches!(bind_trust, BindTrust::Untrusted),
                            )
                        } else if bare_name_for_run == "bash_watch" {
                            let _display = rich_ui::display::enter(ledger_key_for_setup.as_ref());
                            crate::commands::bash_watch::handle_deferred_yieldable(
                                &request,
                                Arc::clone(&deferred_ctx),
                                reply_budget,
                                carrier_read_only::restricted(&identity_for_run),
                                watch_yield,
                                watch_timing,
                            )
                        } else {
                            crate::commands::lsp_navigation::handle_lsp_navigation_deferred_with_reply_deadline(
                                &request,
                                Arc::clone(&deferred_ctx),
                                matches!(bind_trust, BindTrust::Untrusted),
                                Some(reply_budget.deadline),
                            )
                        };
                        match outcome {
                            DispatchOutcome::Deferred(pending) => {
                                let pending = match identity_for_run
                                    .run_scope
                                    .get()
                                    .and_then(|scope| scope.cached_budget().ok())
                                {
                                    Some(budget) => budget.guard_pending(pending),
                                    None => pending,
                                };
                                let _ = setup_tx.send(DeferredSetupOutcome::Deferred {
                                    pending,
                                    io_budget: io_budget.clone(),
                                    surface_downgraded,
                                    format_context: reply.format_context,
                                    phase_trace,
                                });
                                Response::success(
                                    request_id_for_force.clone(),
                                    json!({ "response_deferred": true }),
                                )
                            }
                            DispatchOutcome::Immediate(response) => {
                                let response = crate::bounded_io::finish_response(response);
                                phase_trace.mark_execute_done();
                                let finalizer = |response: &mut Response, text: &mut String| {
                                    if carrier_read_only::restricted(&identity_for_run) {
                                        crate::tool_output::cap(
                                            ctx,
                                            &identity_for_run.session,
                                            &bare_name_for_run,
                                            response,
                                            text,
                                        );
                                        return;
                                    }
                                    crate::response_finalize::finalize_tool_response(
                                        response,
                                        text,
                                        ctx,
                                        &identity_for_run.session,
                                        &bare_name_for_run,
                                        bind_trust.allows_bash_observation()
                                            && identity_for_run.allows_inline_bg_completions()
                                            && !crate::context::confinement::active(),
                                    );
                                };
                                let mut result = finish_tool_call_response(
                                    &bare_name_for_run,
                                    &reply.format_context,
                                    response,
                                    surface_downgraded,
                                    Some(&finalizer),
                                    Some(&mut phase_trace),
                                );
                                harness_display::attach(
                                    harness_display::enabled(ctx, &identity_for_run),
                                    &bare_name_for_run,
                                    &Value::Null,
                                    &mut result,
                                    &tool_call_context.project_root,
                                    None,
                                );
                                tool_provider::note_native_outcome(
                                    ctx,
                                    ledger_key_for_setup.as_ref(),
                                    &result.response,
                                    false,
                                );
                                let response = result.response;
                                let _ = setup_tx.send(DeferredSetupOutcome::Immediate {
                                    text: result.text,
                                    phase_trace,
                                });
                                response
                            }
                        }
                    }
                };
                let run = || {
                    if confined {
                        crate::context::confinement::with_root(ctx, &request_id_for_force, || {
                            Ok(run())
                        })
                        .unwrap_or_else(|refusal| refusal)
                    } else {
                        run()
                    }
                };
                // Deferred calls use the caller's task identity, even when routes share a root.
                let _task_identity = crate::bash_background::task_identity_scope(Some(
                    identity_for_run.task_identity(),
                ));
                crate::sandbox_spawn::with_authenticated_principal(
                    identity_for_run.spawn_principal.clone(),
                    || {
                        let run_id = identity_for_run
                            .run_owner
                            .as_ref()
                            .map(|owner| owner.run_id.clone());
                        let admission = persistence::history::admit(ctx, &identity_for_run.harness);
                        crate::backup::with_request_run(run_id.as_deref(), || {
                            crate::backup::boundary::with_history_admission(admission, || {
                                if matches!(bind_trust, BindTrust::Untrusted) {
                                    ctx.with_force_restrict(&request_id_for_force, run)
                                } else {
                                    run()
                                }
                            })
                        })
                    },
                )
            });
            if let Some(db) = ctx.db() {
                let mut observations = io_budget.permissions();
                if response.data["code"] != "macos_permission_denied" {
                    observations.retain(|observation| observation.readable);
                }
                if !observations.is_empty() {
                    runtime.spawn(async move {
                        if let Err(error) =
                            consent::macos_permissions(db, identity_for_run, observations).await
                        {
                            log::warn!("macOS permission card could not be updated: {error:?}");
                        }
                    });
                }
            }
            crate::access_policy::finish_current_plugin_response(response)
        });
        let deferred_setup_guard =
            PendingDeferredSetupGuard::new(Arc::clone(pending_deferred_setups));
        let job = keepalive::job(progress, job);
        let rx = submit_active_tool_call(
            executor.as_ref(),
            active_tool_calls,
            route_id,
            frame.header.corr,
            stop_session::key_for_route(&identity),
            identity.root.clone(),
            lane,
            request_id.clone(),
            // A watch isn't cancelled with its route: a held one keeps waiting,
            // and any other ends with an answer (see `end_route_watches`).
            if reply_custody || watch.is_some() {
                RouteDetachPolicy::ReplyCustody
            } else {
                RouteDetachPolicy::CancelOnDetach
            },
            &bare_name,
            request_meta,
            job,
        );

        let completion_tx = tx.clone();
        let completion_shutdown = Arc::clone(shutdown);
        let completion_metrics = Arc::clone(metrics);
        let active_tool_calls = Arc::clone(active_tool_calls);
        let deferred_response_tx = deferred_response_tx.clone();
        let route = route_id;
        let corr = frame.header.corr;
        let flags = frame.header.flags;
        let ver = frame.header.ver;
        let root = identity.root.clone();
        let session_id = identity.session.clone();
        let consent_executor = Arc::clone(executor);
        let consent_connection_cancel = connection_cancel.clone();
        let consent_drain = module_drain.clone();
        tokio::spawn(async move {
            let _response_task = ResponseTaskGuard::new(&completion_metrics);
            let _deferred_setup = deferred_setup_guard;
            let response = await_executor_response(rx, request_id.clone()).await;
            match setup_rx.await {
                Ok(DeferredSetupOutcome::Deferred {
                    pending,
                    io_budget,
                    surface_downgraded,
                    format_context,
                    phase_trace,
                }) => {
                    let pending = PendingSubcResponse {
                        io_budget: Some(io_budget),
                        route,
                        corr,
                        flags,
                        ver,
                        root,
                        session_id,
                        bare_name,
                        format_context,
                        bind_trust,
                        pending,
                        ledger_key,
                        custody_identity: reply_custody.then(|| identity.clone()),
                        watch,
                        surface_downgraded,
                        phase_trace,
                        held_since: Instant::now(),
                    };
                    if let Err(error) = deferred_response_tx.send(pending) {
                        if let Some(cancellation) = &error.0.pending.cancellation {
                            cancellation.request_cancel();
                        }
                        finish_active_tool_call(&active_tool_calls, route, corr);
                    }
                }
                Ok(DeferredSetupOutcome::Immediate { text, phase_trace }) => {
                    let (response, text, phase_trace) = match consent_run
                        .as_ref()
                        .filter(|_| consent::requested_ask(&response).is_some())
                    {
                        Some(plain_run) => match hold_for_consent(
                            plain_run,
                            response,
                            text,
                            &consent_executor,
                            lane,
                            route,
                            corr,
                            &active_tool_calls,
                            &consent_connection_cancel,
                            &consent_drain,
                            &completion_tx,
                            &completion_metrics,
                            ver,
                            flags,
                        )
                        .await
                        {
                            Some((response, text)) => (response, text, phase_trace),
                            None => return,
                        },
                        None => (response, text, phase_trace),
                    };
                    if !claim_active_tool_call(&active_tool_calls, route, corr) {
                        completion_metrics
                            .step_order
                            .stopped_after_handoff(route, corr);
                        return;
                    }
                    let result = ToolCallResult { text, response };
                    let fatal = note_fatal_panic_response(&result.response);
                    match build_tool_response_frame_with_limit(
                        ver,
                        route,
                        corr,
                        flags,
                        &result,
                        identity.reply_policy(),
                        tool_response_body_limit,
                    ) {
                        Ok(response_frame) => {
                            let trace = ToolResponseWriteTrace::new(
                                phase_trace,
                                bare_name.clone(),
                                caller,
                                identity.project_root.clone(),
                                identity.log_session(),
                                route.channel,
                                corr,
                            );
                            if let Err(error) = send_traced_tool_response_frame(
                                &completion_tx,
                                &completion_metrics,
                                response_frame,
                                trace,
                            )
                            .await
                            {
                                log::warn!(
                                    "subc attach: failed to queue deferred-seam setup response: {error}"
                                );
                            }
                        }
                        Err(error) => {
                            log::error!(
                                "subc attach: failed to build deferred-seam setup response: {error}"
                            );
                        }
                    }
                    finish_active_tool_call(&active_tool_calls, route, corr);
                    if fatal {
                        signal_fatal_teardown(
                            &completion_tx,
                            Some(route),
                            ver,
                            corr,
                            &completion_shutdown,
                            &completion_metrics,
                        )
                        .await;
                    }
                }
                Err(_) => {
                    if !claim_active_tool_call(&active_tool_calls, route, corr) {
                        completion_metrics
                            .step_order
                            .stopped_after_handoff(route, corr);
                        return;
                    }
                    let text = crate::subc_format::format_response_with_context(
                        &bare_name,
                        &response,
                        &format_context,
                    );
                    let result = ToolCallResult { text, response };
                    if let Ok(response_frame) = build_tool_response_frame_with_limit(
                        ver,
                        route,
                        corr,
                        flags,
                        &result,
                        identity.reply_policy(),
                        tool_response_body_limit,
                    ) {
                        let _ = send_reliable_writer_frame(
                            &completion_tx,
                            &completion_metrics,
                            response_frame,
                            "deferred setup failure",
                        )
                        .await;
                    }
                    finish_active_tool_call(&active_tool_calls, route, corr);
                }
            }
        });
        return Ok(());
    }

    let bare_name_for_frame = bare_name.clone();
    let completion_session = identity.log_session();
    let completion_root = identity.project_root.clone();
    let format_context_for_frame = format_context.clone();
    let (tool_call_tx, tool_call_rx) = oneshot::channel::<ToolCallCompletion>();
    phase_trace.mark_executor_submitted();
    let plain_run = PlainToolRun {
        read_rules,
        progress,
        speech_seed: speech_launch_seed(&identity, route_id, daemon_control, routes),
        bare_name,
        arguments,
        format_context,
        tool_call_context,
        dispatch,
        identity: identity.clone(),
        bind_trust,
        request_id: request_id.clone(),
        ledger_key,
        io_budget: tool_call_io_budget(plain_run_io_budget(frame.header.corr))
            .without_waits_until(reply_budget.deadline),
        approved_io_window: None,
        reply_deadline: reply_budget.deadline,
    };
    if personal && personal_permissions::is_file_tool(&plain_run.bare_name) {
        personal_permissions::file::dispatch(
            personal_permissions::file::Call {
                route: route_id,
                corr: frame.header.corr,
                call_key: plain_run
                    .ledger_key
                    .as_ref()
                    .map(|key| key.call_key.clone()),
                request: request_meta,
                identity,
                executor: Arc::clone(executor),
                active: Arc::clone(active_tool_calls),
                writer: tx.clone(),
                metrics: Arc::clone(metrics),
                connection: connection_cancel.clone(),
                drain: module_drain.clone(),
                reply_limit: tool_response_body_limit,
                shutdown: Arc::clone(shutdown),
                rust_analyzer_session,
            },
            plain_run,
            lane,
            phase_trace,
        );
        return Ok(());
    }
    let ask_route =
        access_grants::ask_route_for_call(&identity, &plain_run.bare_name, &plain_run.arguments);
    let job = plain_run.job(
        fork_call::ask_route(fork_tool.as_deref(), ask_route),
        phase_trace,
        tool_call_tx,
    );
    let rx = submit_active_tool_call(
        executor.as_ref(),
        active_tool_calls,
        route_id,
        frame.header.corr,
        stop_session::key_for_route(&identity),
        identity.root.clone(),
        lane,
        request_id.clone(),
        if reply_custody {
            RouteDetachPolicy::ReplyCustody
        } else {
            RouteDetachPolicy::RetainForReplay
        },
        &bare_name_for_frame,
        request_meta,
        job,
    );
    let completion_tx = tx.clone();
    let completion_shutdown = Arc::clone(shutdown);
    let route = route_id;
    let corr = frame.header.corr;
    let flags = frame.header.flags;
    let ver = frame.header.ver;
    let completion_metrics = Arc::clone(metrics);
    let active_tool_calls = Arc::clone(active_tool_calls);
    let consent_executor = Arc::clone(executor);
    let consent_connection_cancel = connection_cancel.clone();
    let consent_drain = module_drain.clone();
    tokio::spawn(async move {
        let _response_task = ResponseTaskGuard::new(&completion_metrics);
        let response = await_executor_response(rx, request_id.clone()).await;
        let (text, phase_trace) = match tool_call_rx.await {
            Ok(completion) => (completion.text, Some(completion.phase_trace)),
            Err(_) => (
                crate::subc_format::format_response_with_context(
                    &bare_name_for_frame,
                    &response,
                    &format_context_for_frame,
                ),
                None,
            ),
        };
        // Resolve the refused path before dispatching again. Attested Alfonso
        // scopes use the consent service; other callers use their own UI.
        let (response, text, phase_trace) = if consent::requested_ask(&response).is_some() {
            match hold_for_consent(
                &plain_run,
                response,
                text,
                &consent_executor,
                lane,
                route,
                corr,
                &active_tool_calls,
                &consent_connection_cancel,
                &consent_drain,
                &completion_tx,
                &completion_metrics,
                ver,
                flags,
            )
            .await
            {
                Some((response, text)) => (response, text, None),
                None => return,
            }
        } else {
            (response, text, phase_trace)
        };
        // Claim, not finish: the call stays tracked (and counted by the drain
        // census) until its response is in the writer queue.
        if !claim_active_tool_call(&active_tool_calls, route, corr) {
            completion_metrics
                .step_order
                .stopped_after_handoff(route, corr);
            return;
        }
        let result = ToolCallResult { text, response };
        let fatal = note_fatal_panic_response(&result.response);
        match build_tool_response_frame_with_limit(
            ver,
            route,
            corr,
            flags,
            &result,
            identity.reply_policy(),
            tool_response_body_limit,
        ) {
            Ok(response_frame) => {
                let send_result = if let Some(phase_trace) = phase_trace {
                    let trace = ToolResponseWriteTrace::new(
                        phase_trace,
                        bare_name_for_frame,
                        caller,
                        completion_root,
                        completion_session,
                        route.channel,
                        corr,
                    );
                    send_traced_tool_response_frame(
                        &completion_tx,
                        &completion_metrics,
                        response_frame,
                        trace,
                    )
                    .await
                } else {
                    send_reliable_writer_frame(
                        &completion_tx,
                        &completion_metrics,
                        response_frame,
                        "tool response",
                    )
                    .await
                };
                if let Err(error) = send_result {
                    log::warn!("subc attach: failed to queue tool response frame: {error}");
                }
            }
            Err(error) => {
                log::error!("subc attach: failed to build tool response frame: {error}");
            }
        }
        finish_active_tool_call(&active_tool_calls, route, corr);
        if fatal {
            signal_fatal_teardown(
                &completion_tx,
                Some(route),
                ver,
                corr,
                &completion_shutdown,
                &completion_metrics,
            )
            .await;
        }
    });
    Ok(())
}

/// Check a tool call against the route's saved root confinement, before any
/// catalog or call-mode admission, on every route kind. Policy-independent
/// capability refusals run first and never need a database lookup.
///
/// A call cannot escape a saved worker fence by claiming another preset or by
/// sending a tool that was absent from its catalog. A confined call using an
/// older catalog's spelling, such as `aft_outline`, is still accepted under
/// the current name, which call-mode admission and dispatch use.
/// `confinement` is the saved policy read off the frame loop for this call,
/// if memory could not answer (see `DecodedFrame::confinement`).
pub(super) fn admit_confined_call_name(
    executor: &Executor,
    identity: &RouteIdentity,
    name: &mut String,
    confinement: Option<&remote_policy::CarriedConfinement>,
) -> Result<(), subc_protocol::ErrorBody> {
    let ctx = executor.actor_context(&identity.root).ok_or_else(|| {
        remote_policy::warn_policy_unavailable(
            &identity.session,
            "admit_confined_call_name.context",
            "session context unavailable",
        );
        subc_protocol::ErrorBody::new("confine_policy_unavailable", "session context unavailable")
    })?;
    if remote_policy::admit_confined_on_frame_loop(&ctx, identity, name, confinement)? {
        if let Some(current) = remote_policy::confined_tool(name) {
            *name = current.into();
        }
    }
    Ok(())
}
