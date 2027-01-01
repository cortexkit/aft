//! Use the regular deferred handlers for work the host has already authorized.

use super::*;

pub(super) struct Run {
    ctx: Arc<AppContext>,
    wake: crate::pending_response::DeferredResponseWake,
    rust_analyzer_session: Option<crate::lsp::manager::RustAnalyzerSession>,
}

pub(super) struct Setup {
    outcome: DispatchOutcome,
    format_context: crate::subc_format::FormatContext,
    surface_downgraded: bool,
    phase: PhaseTrace,
    rules_only: bool,
}

impl Run {
    pub(super) fn for_call(call: &Call, run: &PlainToolRun) -> Option<Self> {
        let ctx = call.executor.actor_context(&run.identity.root)?;
        let eligible = match run.bare_name.as_str() {
            "inspect" | "delete" => true,
            "search" => tool_dispatch::needs_first_index_wait(&ctx, &run.arguments),
            _ => false,
        };
        eligible.then(|| Self {
            ctx,
            wake: Default::default(),
            rust_analyzer_session: call.rust_analyzer_session,
        })
    }

    pub(super) fn job(
        &self,
        run: &PlainToolRun,
        ask_route: AskRoute,
        mut phase: PhaseTrace,
    ) -> (crate::context::ExecutorJob, oneshot::Receiver<Setup>) {
        let run = run.clone();
        let actor = Arc::clone(&self.ctx);
        let wake = self.wake.clone();
        let rust_analyzer_session = self.rust_analyzer_session;
        let (sender, receiver) = oneshot::channel();
        let job = Box::new(move |ctx: &AppContext| {
            if let (Some(progress), Some(token)) =
                (run.progress, crate::executor::current_job_cancellation())
            {
                token.set_progress(progress);
            }
            phase.mark_job_admitted();
            let _wake = wake.install();
            let _config = run
                .identity
                .pin_personal_config(ctx)
                .unwrap_or_else(|| ctx.pin_config());
            let budget = run
                .io_budget
                .clone()
                .capped(run.reply_deadline)
                .without_waits_until(run.reply_deadline);
            let _io = crate::bounded_io::enter(Some(budget));
            let _identity = installed_routes::ToolIdentity::enter(&run.identity);
            let _display = rich_ui::display::enter(run.ledger_key.as_ref());
            let _task =
                crate::bash_background::task_identity_scope(Some(run.identity.task_identity()));
            let _names = run.format_context.reply_tool_names.enter();
            let _shares = ctx.network_share_guard(&run.request_id);
            let rules_only = outside_rules_only(
                ctx,
                &run.identity,
                &run.request_id,
                &run.bare_name,
                &run.arguments,
            );
            let mut format_context = run.format_context;
            let mut surface_downgraded = false;
            // The deferred handler captures the same call-local read rules as
            // a synchronous render, including its omission counter.
            let _read_rules = run.read_rules.as_ref().and_then(|rules| rules.install(ctx));
            let outcome = call_policy::with_tool_call_policy(
                ctx,
                &run.identity,
                &run.request_id,
                ask_route,
                run.bind_trust,
                &run.bare_name,
                run.arguments,
                |arguments| {
                    let prepared = match prepare_tool_call(
                        &run.bare_name,
                        arguments,
                        &format_context,
                        &run.tool_call_context,
                        ctx,
                        Some(&mut phase),
                    ) {
                        Ok(prepared) => prepared,
                        Err(result) => return DispatchOutcome::Immediate(result.response),
                    };
                    let (request, downgraded, reply) = prepared.into_parts();
                    if let Some(refusal) = run
                        .read_rules
                        .as_ref()
                        .and_then(|rules| rules.check_dispatched_paths(&request))
                    {
                        return DispatchOutcome::Immediate(refusal);
                    }
                    surface_downgraded = downgraded;
                    format_context = reply.format_context;
                    let force_restrict = matches!(run.bind_trust, BindTrust::Untrusted);
                    log_ctx::with_context(Some(run.identity.log_session()), || {
                        match run.bare_name.as_str() {
                        "inspect" => crate::commands::inspect::handle_inspect_deferred_with_reply_deadline(
                            &request, actor, force_restrict, Some(run.reply_deadline), rust_analyzer_session,
                        ),
                        "search" => {
                            phase.note_arg_shape(crate::run_tool_call::tool_call_arg_shape(&request));
                            crate::commands::semantic_search::handle_first_index_search_deferred(
                                &request, actor, force_restrict, run.reply_deadline,
                                Some(phase.deferred_search_wait_fields()),
                            )
                        }
                        "delete" => tool_dispatch::dispatch_delete_with_history(
                            &run.identity, ctx, &actor, request, force_restrict,
                        ),
                        _ => unreachable!("only deferred file tools enter this job"),
                    }
                    })
                },
                |outcome| match outcome.unwrap_or_else(DispatchOutcome::Immediate) {
                    DispatchOutcome::Immediate(response) => {
                        DispatchOutcome::Immediate(crate::bounded_io::finish_response(response))
                    }
                    deferred => deferred,
                },
            );
            let _ = sender.send(Setup {
                outcome,
                format_context,
                surface_downgraded,
                phase,
                rules_only,
            });
            Response::success(run.request_id, json!({}))
        });
        (job, receiver)
    }

    pub(super) async fn finish(
        self,
        call: &Call,
        run: &PlainToolRun,
        setup_response: Response,
        setup: oneshot::Receiver<Setup>,
    ) -> (Response, Option<ToolCallCompletion>) {
        let Ok(Setup {
            outcome,
            format_context,
            surface_downgraded,
            mut phase,
            rules_only,
        }) = setup.await
        else {
            return (setup_response, None);
        };
        let mut response = match outcome {
            DispatchOutcome::Immediate(response) => response,
            DispatchOutcome::Deferred(pending) => self.wait(call, pending).await,
        };
        if consent::requested_ask(&response).is_some() {
            if rules_only {
                response.data[ASK_RULES_ONLY] = json!(true);
            }
            return (response, None);
        }
        phase.mark_execute_done_after_await();
        let run = run.clone();
        let request_id = run.request_id.clone();
        let ctx = self.ctx;
        tokio::task::spawn_blocking(move || {
            let repeat_text = std::cell::RefCell::new(None);
            let finalizer = |response: &mut Response, text: &mut String| {
                repeat_text.replace(Some(text.clone()));
                crate::response_finalize::finalize_tool_response(
                    response,
                    text,
                    &ctx,
                    &run.identity.session,
                    &run.bare_name,
                    run.bind_trust.allows_bash_observation()
                        && run.identity.allows_inline_bg_completions(),
                );
            };
            let mut result = finish_tool_call_response(
                &run.bare_name,
                &format_context,
                response,
                surface_downgraded,
                Some(&finalizer),
                Some(&mut phase),
            );
            if let Some(rules) = &run.read_rules {
                rules.disclose(&mut result);
            }
            tool_dispatch::harness_display::attach(
                tool_dispatch::harness_display::enabled(&ctx, &run.identity),
                &run.bare_name,
                &Value::Null,
                &mut result,
                &run.identity.project_root,
                None,
            );
            tool_provider::note_native_outcome(
                &ctx,
                run.ledger_key.as_ref(),
                &result.response,
                false,
            );
            rich_ui::display::handler_ready(run.ledger_key.as_ref(), &result.response);
            (
                result.response,
                Some(ToolCallCompletion {
                    text: result.text,
                    repeat_text: repeat_text.into_inner(),
                    phase_trace: phase,
                }),
            )
        })
        .await
        .unwrap_or_else(|_| {
            (
                Response::error(&request_id, "internal_error", "deferred tool reply failed"),
                None,
            )
        })
    }

    /// Keep the pending handler here so the running tool can ask the host for
    /// another outside-project grant.
    async fn wait(&self, call: &Call, mut pending: PendingResponse) -> Response {
        loop {
            if let Some(response) = (pending.poll)(&self.ctx) {
                return response;
            }
            if !active_tool_call_is_registered(&call.active, call.route, call.corr) {
                if let Some(token) = pending.cancellation.take() {
                    token.request_cancel();
                }
                return pending.on_shutdown.as_mut().map_or_else(
                    || {
                        Response::error(
                            &pending.request_id,
                            "request_cancelled",
                            "tool call cancelled",
                        )
                    },
                    |shutdown| shutdown(&self.ctx),
                );
            }
            let interval = pending.poll_interval().unwrap_or(PENDING_POLL_INTERVAL);
            tokio::select! {
                _ = self.wake.notified() => {},
                _ = tokio::time::sleep(interval) => {},
            }
        }
    }
}
