use super::*;

#[cfg_attr(any(test, feature = "test-hooks"), derive(Default))]
pub(super) enum Delivery {
    Queued(mpsc::UnboundedSender<PreparedReply>),
    #[cfg(any(test, feature = "test-hooks"))]
    #[default]
    Inline,
}

impl Delivery {
    pub(super) fn spawn(
        writer: &WriterSender,
        metrics: &Arc<DispatchPathMetrics>,
        shutdown: &Arc<Notify>,
    ) -> (Self, tokio::task::JoinHandle<()>) {
        let (sender, mut receiver) = mpsc::unbounded_channel::<PreparedReply>();
        let (writer, metrics, shutdown) = (writer.clone(), metrics.clone(), shutdown.clone());
        // A single sender preserves the order in which the frame loop resolves
        // deferred terminals, including ones produced by route or module drain.
        let task = tokio::spawn(async move {
            while let Some(reply) = receiver.recv().await {
                let _response_task = ResponseTaskGuard::new(&metrics);
                if reply.send(&writer, &metrics, &shutdown).await.is_err() {
                    // Dropping the receiver wakes the frame loop with WriterClosed.
                    break;
                }
            }
        });
        (Self::Queued(sender), task)
    }

    pub(super) async fn closed(&self) {
        match self {
            Self::Queued(sender) => sender.closed().await,
            #[cfg(any(test, feature = "test-hooks"))]
            Self::Inline => std::future::pending().await,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn deliver(
        &self,
        _tx: &WriterSender,
        resolved: ResolvedSubcResponse,
        routes: &HashMap<RouteChannel, RouteIdentity>,
        live_roots: &mut HashMap<ProjectRootId, RootMeta>,
        executor: &Executor,
        active_tool_calls: &ActiveToolCalls,
        _shutdown: &Arc<Notify>,
        _metrics: &DispatchPathMetrics,
        tool_response_body_limit: usize,
    ) -> Result<(), SubcError> {
        let Some(reply) = prepare(
            resolved,
            routes,
            live_roots,
            executor,
            active_tool_calls,
            tool_response_body_limit,
        )?
        else {
            return Ok(());
        };
        match self {
            Self::Queued(sender) => sender.send(reply).map_err(|_| SubcError::WriterClosed),
            #[cfg(any(test, feature = "test-hooks"))]
            Self::Inline => reply.send(_tx, _metrics, _shutdown).await,
        }
    }
}

struct ClaimedCall {
    active: ActiveToolCalls,
    route: RouteChannel,
    corr: u64,
}

impl Drop for ClaimedCall {
    fn drop(&mut self) {
        finish_active_tool_call(&self.active, self.route, self.corr);
    }
}

pub(super) struct PreparedReply {
    frame: WriterFrame,
    trace: ToolResponseWriteTrace,
    claim: Option<ClaimedCall>,
    fatal: Option<(RouteChannel, u8, u64)>,
}

impl PreparedReply {
    async fn send(
        self,
        tx: &WriterSender,
        metrics: &DispatchPathMetrics,
        shutdown: &Arc<Notify>,
    ) -> Result<(), SubcError> {
        send_traced_tool_response_frame(tx, metrics, self.frame, self.trace).await?;
        drop(self.claim);
        if let Some((route, ver, corr)) = self.fatal {
            signal_fatal_teardown(tx, Some(route), ver, corr, shutdown, metrics).await;
        }
        Ok(())
    }
}

fn prepare(
    resolved: ResolvedSubcResponse,
    routes: &HashMap<RouteChannel, RouteIdentity>,
    live_roots: &mut HashMap<ProjectRootId, RootMeta>,
    executor: &Executor,
    active_tool_calls: &ActiveToolCalls,
    tool_response_body_limit: usize,
) -> Result<Option<PreparedReply>, SubcError> {
    let ResolvedSubcResponse {
        mut entry,
        response,
    } = resolved;
    if let Some(meta) = live_roots.get_mut(&entry.root) {
        meta.note_activity();
    }

    let Some(identity) = routes.get(&entry.route) else {
        finish_active_tool_call(active_tool_calls, entry.route, entry.corr);
        log::debug!(
            "subc attach: dropping deferred {} response {} for unbound route {}",
            entry.bare_name,
            entry.pending.request_id,
            entry.route
        );
        return Ok(None);
    };
    // Claim before handing off to the writer, so Cancel and route close do not
    // take over a reply that is waiting for capacity. Shutdown drains can also
    // owe a terminal after the active-call entry has already been removed.
    let claim =
        claim_active_tool_call(active_tool_calls, entry.route, entry.corr).then(|| ClaimedCall {
            active: active_tool_calls.clone(),
            route: entry.route,
            corr: entry.corr,
        });
    // A missing actor only prevents context-dependent finalization. The route
    // still needs its terminal, including the actor_not_registered poll result.
    let ctx = executor.actor_context(&entry.root);
    let response = crate::bounded_io::with_budget(entry.io_budget.clone(), || {
        crate::bounded_io::finish_response(response)
    });
    if let (Some(db), Some(budget)) = (ctx.as_ref().and_then(|ctx| ctx.db()), &entry.io_budget) {
        let mut observations = budget.permissions();
        if response.data["code"] != "macos_permission_denied" {
            observations.retain(|observation| observation.readable);
        }
        if !observations.is_empty() {
            let identity = identity.clone();
            tokio::spawn(async move {
                if let Err(error) = consent::macos_permissions(db, identity, observations).await {
                    log::warn!("macOS permission card could not be updated: {error:?}");
                }
            });
        }
    }
    entry.phase_trace.mark_execute_done_after_await();
    let finalizer = |response: &mut Response, text: &mut String| {
        // A rich-UI result is a copy, not delivery to the worker: finalization
        // must not acknowledge completions or consume cancellation notices.
        if carrier_read_only::restricted(identity) {
            if let Some(ctx) = &ctx {
                crate::tool_output::cap(ctx, &entry.session_id, &entry.bare_name, response, text);
            }
            return;
        }
        if let Some(ctx) = &ctx {
            crate::response_finalize::finalize_tool_response(
                response,
                text,
                ctx,
                &entry.session_id,
                &entry.bare_name,
                entry.bind_trust.allows_bash_observation(),
            );
        }
    };
    let result = finish_tool_call_response(
        &entry.bare_name,
        &entry.format_context,
        response,
        entry.surface_downgraded,
        Some(&finalizer),
        Some(&mut entry.phase_trace),
    );
    if let (Some(_), Some(key)) = (&ctx, entry.ledger_key) {
        let outcome = if result.response.success {
            "ok".to_string()
        } else {
            result.response.data["code"]
                .as_str()
                .unwrap_or("unknown")
                .to_string()
        };
        // Queue before terminal settlement on the same actor: both run on the
        // call-ledger lane, one at a time in submission order, so the outcome
        // lands while the row is still open. The frame loop never locks or
        // writes SQLite, including for deferred responses.
        drop(executor.submit_async(
            entry.root,
            Lane::CallLedger,
            "ledger-deferred-outcome".into(),
            Box::new(move |ctx| {
                let response = if outcome == "ok" {
                    Response::success("ledger-deferred-outcome", json!({}))
                } else {
                    Response::error("ledger-deferred-outcome", &outcome, "")
                };
                tool_provider::note_native_outcome(ctx, Some(&key), &response);
                Response::success("ledger-deferred-outcome", json!({}))
            }),
        ));
    }
    let fatal =
        note_fatal_panic_response(&result.response).then_some((entry.route, entry.ver, entry.corr));
    let frame = build_tool_response_frame_with_limit(
        entry.ver,
        entry.route,
        entry.corr,
        entry.flags,
        &result,
        identity.reply_policy(),
        tool_response_body_limit,
    )?;
    let trace = ToolResponseWriteTrace::new(
        entry.phase_trace,
        entry.bare_name,
        crate::logging::ToolCallCaller::Agent,
        identity.project_root.clone(),
        entry.session_id,
        entry.route.channel,
        entry.corr,
    );
    Ok(Some(PreparedReply {
        frame,
        trace,
        claim,
        fatal,
    }))
}

#[cfg(any(test, feature = "test-hooks"))]
pub async fn deliver_resolved_subc_response(
    tx: &WriterSender,
    resolved: ResolvedSubcResponse,
    routes: &HashMap<RouteChannel, RouteIdentity>,
    live_roots: &mut HashMap<ProjectRootId, RootMeta>,
    executor: &Executor,
    active_tool_calls: &ActiveToolCalls,
    shutdown: &Arc<Notify>,
    metrics: &DispatchPathMetrics,
    tool_response_body_limit: usize,
) -> Result<(), SubcError> {
    Delivery::Inline
        .deliver(
            tx,
            resolved,
            routes,
            live_roots,
            executor,
            active_tool_calls,
            shutdown,
            metrics,
            tool_response_body_limit,
        )
        .await
}
