//! Answers deferred tool calls and finished shell calls.
//!
//! The frame loop only accepts a reply: it claims the call and copies what it
//! needs from its own maps. Finishing and sending the reply happens in a
//! [`lane`], because both can wait for the disk or for the daemon to read.

use super::*;

mod lane;

#[cfg_attr(test, derive(Default))]
pub(super) enum Delivery {
    Queued {
        lane: lane::ReplyLane,
        shell_replies: ShellReplies,
    },
    #[cfg(test)]
    #[default]
    Inline,
}

impl Delivery {
    pub(super) fn spawn(
        executor: &Arc<Executor>,
        writer: &WriterSender,
        metrics: &Arc<DispatchPathMetrics>,
        shutdown: &Arc<Notify>,
    ) -> (Self, tokio::task::JoinHandle<()>) {
        let (lane, task) = lane::ReplyLane::spawn(executor, writer, metrics, shutdown);
        let delivery = Self::Queued {
            lane,
            shell_replies: ShellReplies::default(),
        };
        (delivery, task)
    }

    /// Resolves when a reply could not be finished or sent.
    pub(super) async fn failed(&self) -> SubcError {
        match self {
            Self::Queued { lane, .. } => lane.failed().await,
            #[cfg(test)]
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
        let Some(reply) = accept(resolved, routes, live_roots, executor, active_tool_calls) else {
            return Ok(());
        };
        match self {
            Self::Queued { lane, .. } => lane.push(lane::AcceptedReply {
                route: reply.entry.route,
                root: reply.entry.root.clone(),
                session: reply.entry.session_id.clone(),
                may_block: true,
                finish: Box::new(move |executor| finish(reply, executor, tool_response_body_limit)),
            }),
            #[cfg(test)]
            Self::Inline => {
                finish(reply, executor, tool_response_body_limit)?
                    .send(_tx, _metrics, _shutdown)
                    .await
            }
        }
    }

    /// Builds and sends a finished shell call's reply. `build` runs off the
    /// frame loop: it saves output that is too long for the reply to a file.
    pub(super) async fn deliver_shell(
        &self,
        reply: ShellReply,
        _tx: &WriterSender,
        _shutdown: &Arc<Notify>,
        _metrics: &DispatchPathMetrics,
    ) -> Result<(), SubcError> {
        let ShellReply {
            identity,
            route,
            may_block,
            build,
            fatal,
        } = reply;
        let prepare = move |held| -> Result<PreparedReply, SubcError> {
            Ok(PreparedReply {
                frame: build()?,
                trace: None,
                claim: None,
                fatal,
                _held: held,
            })
        };
        match self {
            Self::Queued {
                lane,
                shell_replies,
            } => {
                let held = shell_replies.hold();
                lane.push(lane::AcceptedReply {
                    route,
                    root: identity.root.clone(),
                    session: identity.session.clone(),
                    may_block,
                    finish: Box::new(move |_| prepare(Some(held))),
                })
            }
            #[cfg(test)]
            Self::Inline => prepare(None)?.send(_tx, _metrics, _shutdown).await,
        }
    }

    /// When each shell reply that is not sent yet was accepted. A shell call
    /// leaves the table of held calls when its reply is accepted, so a drain
    /// would otherwise not see that the call is still unanswered.
    pub(super) fn shell_replies_since(&self) -> Vec<Instant> {
        match self {
            Self::Queued { shell_replies, .. } => shell_replies.lock().values().copied().collect(),
            #[cfg(test)]
            Self::Inline => Vec::new(),
        }
    }
}

pub(super) struct ShellReply {
    /// The route's identity, copied when the frame loop accepted the reply.
    pub(super) identity: RouteIdentity,
    pub(super) route: RouteChannel,
    pub(super) may_block: bool,
    pub(super) build: Box<dyn FnOnce() -> Result<WriterFrame, SubcError> + Send>,
    /// The request to answer with a connection teardown after this reply.
    pub(super) fatal: Option<(RouteChannel, u8, u64)>,
}

#[derive(Clone, Default)]
pub(super) struct ShellReplies(Arc<StdMutex<HashMap<u64, Instant>>>);

impl ShellReplies {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<u64, Instant>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn hold(&self) -> HeldShellReply {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        self.lock().insert(id, Instant::now());
        HeldShellReply {
            replies: self.clone(),
            id,
        }
    }
}

struct HeldShellReply {
    replies: ShellReplies,
    id: u64,
}

impl Drop for HeldShellReply {
    fn drop(&mut self) {
        self.replies.lock().remove(&self.id);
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
    /// `None` for a shell reply, whose timing is recorded elsewhere.
    trace: Option<ToolResponseWriteTrace>,
    claim: Option<ClaimedCall>,
    fatal: Option<(RouteChannel, u8, u64)>,
    _held: Option<HeldShellReply>,
}

impl PreparedReply {
    async fn send(
        self,
        tx: &WriterSender,
        metrics: &DispatchPathMetrics,
        shutdown: &Arc<Notify>,
    ) -> Result<(), SubcError> {
        match self.trace {
            Some(trace) => send_traced_tool_response_frame(tx, metrics, self.frame, trace).await?,
            None => {
                send_reliable_writer_frame(tx, metrics, self.frame, "deferred bash response")
                    .await?
            }
        }
        drop(self.claim);
        if let Some((route, ver, corr)) = self.fatal {
            signal_fatal_teardown(tx, Some(route), ver, corr, shutdown, metrics).await;
        }
        Ok(())
    }
}

/// A deferred reply that belongs to this module alone: Cancel, Stop and route
/// close see its call as claimed and leave the answer to it.
struct DeferredReply {
    entry: PendingSubcResponse,
    response: Response,
    identity: RouteIdentity,
    /// A missing actor only prevents context-dependent finalization. The route
    /// still needs its terminal, including the actor_not_registered poll result.
    ctx: Option<Arc<AppContext>>,
    claim: Option<ClaimedCall>,
}

/// Runs on the frame loop, so it must not touch the disk or wait for a lock
/// that a thread can hold while it does.
fn accept(
    resolved: ResolvedSubcResponse,
    routes: &HashMap<RouteChannel, RouteIdentity>,
    live_roots: &mut HashMap<ProjectRootId, RootMeta>,
    executor: &Executor,
    active_tool_calls: &ActiveToolCalls,
) -> Option<DeferredReply> {
    let ResolvedSubcResponse {
        mut entry,
        response,
    } = resolved;
    if let Some(meta) = live_roots.get_mut(&entry.root) {
        meta.note_activity();
    }

    let Some(identity) = routes
        .get(&entry.route)
        .or(entry.custody_identity.as_ref())
        .cloned()
    else {
        finish_active_tool_call(active_tool_calls, entry.route, entry.corr);
        log::debug!(
            "subc attach: dropping deferred {} response {} for unbound route {}",
            entry.bare_name,
            entry.pending.request_id,
            entry.route
        );
        return None;
    };
    // Claim before leaving the frame loop, so Cancel and route close do not
    // take over a reply that is still being finished or is waiting for writer
    // capacity. Shutdown drains can also owe a terminal after the active-call
    // entry has already been removed.
    let claim =
        claim_active_tool_call(active_tool_calls, entry.route, entry.corr).then(|| ClaimedCall {
            active: active_tool_calls.clone(),
            route: entry.route,
            corr: entry.corr,
        });
    let ctx = executor.actor_context(&entry.root);
    entry.phase_trace.mark_execute_done_after_await();
    Some(DeferredReply {
        entry,
        response,
        identity,
        ctx,
        claim,
    })
}

/// Turns an accepted reply into the frame to send. Runs on a blocking thread:
/// it can save text to a file, write to SQLite and wait for task-state locks.
fn finish(
    reply: DeferredReply,
    executor: &Executor,
    tool_response_body_limit: usize,
) -> Result<PreparedReply, SubcError> {
    let DeferredReply {
        mut entry,
        response,
        identity,
        ctx,
        claim,
    } = reply;
    let identity = &identity;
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
                entry.bind_trust.allows_bash_observation()
                    && identity.allows_inline_bg_completions()
                    && remote_policy::confinement_from_memory(ctx, identity) != Some(Ok(true)),
            );
        }
    };
    let mut result = finish_tool_call_response(
        &entry.bare_name,
        &entry.format_context,
        response,
        entry.surface_downgraded,
        Some(&finalizer),
        Some(&mut entry.phase_trace),
    );
    if let Some(ctx) = &ctx {
        if entry.format_context.bash_conflicts_tool.is_some() {
            let _task_identity =
                crate::bash_background::task_identity_scope(Some(identity.task_identity()));
            crate::response_finalize::append_bash_conflict_hint(
                &mut result.text,
                &result.response,
                ctx.bash_background(),
                &entry.session_id,
                &entry.bare_name,
                entry.format_context.bash_conflicts_tool,
            );
        }
        tool_dispatch::harness_display::attach(
            tool_dispatch::harness_display::enabled(ctx, identity),
            &entry.bare_name,
            &Value::Null,
            &mut result,
            &identity.project_root,
            None,
        );
    }
    // A call is deferred only on its first run, so there is no earlier error
    // for a success to replace, and settlement ignores a saved success.
    if let (Some(_), Some(key), false) = (&ctx, entry.ledger_key, result.response.success) {
        let outcome = result.response.data["code"]
            .as_str()
            .unwrap_or("unknown")
            .to_string();
        // Queue before terminal settlement on the same actor: both run on the
        // call-ledger lane, one at a time in submission order, so the outcome
        // lands while the row is still open.
        drop(executor.submit_async(
            entry.root,
            Lane::CallLedger,
            "ledger-deferred-outcome".into(),
            Box::new(move |ctx| {
                let response = Response::error("ledger-deferred-outcome", &outcome, "");
                tool_provider::note_native_outcome(ctx, Some(&key), &response, false);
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
        crate::log_ctx::SessionContext::new(entry.session_id, Some(&identity.harness)),
        entry.route.channel,
        entry.corr,
    );
    Ok(PreparedReply {
        frame,
        trace: Some(trace),
        claim,
        fatal,
        _held: None,
    })
}

#[cfg(test)]
pub(super) async fn deliver_resolved_subc_response(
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
