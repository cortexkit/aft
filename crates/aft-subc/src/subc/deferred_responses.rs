//! Registration, wakeups, cancellation, and drain of deferred tool responses.

use super::*;

/// The separate subc foreground-bash orchestrator checks task state and wait
/// deadlines off executor slots at this interval.
pub(super) const PENDING_POLL_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Default)]
pub struct PendingDeferredSetups {
    pub(super) count: AtomicUsize,
    pub(super) changed: Notify,
}

pub(super) struct PendingDeferredSetupGuard(Arc<PendingDeferredSetups>);

impl PendingDeferredSetupGuard {
    pub(super) fn new(count: Arc<PendingDeferredSetups>) -> Self {
        count.count.fetch_add(1, Ordering::SeqCst);
        Self(count)
    }
}

impl Drop for PendingDeferredSetupGuard {
    fn drop(&mut self) {
        self.0.count.fetch_sub(1, Ordering::SeqCst);
        self.0.changed.notify_one();
    }
}

pub(super) enum DeferredSetupOutcome {
    Immediate {
        text: String,
        phase_trace: PhaseTrace,
    },
    Deferred {
        pending: PendingResponse,
        io_budget: crate::bounded_io::Budget,
        surface_downgraded: bool,
        format_context: crate::subc_format::FormatContext,
        phase_trace: PhaseTrace,
    },
}

/// What the end of its route needs from a deferred `bash_watch` call.
pub(super) struct DeferredWatch {
    pub(super) signal: Arc<crate::commands::bash_watch::YieldSignal>,
    /// The route's identity, to finish the watch's reply after the route is gone.
    pub(super) identity: RouteIdentity,
}

pub struct PendingSubcResponse {
    pub(super) io_budget: Option<crate::bounded_io::Budget>,
    pub(super) route: RouteChannel,
    pub(super) corr: u64,
    pub(super) flags: Flags,
    pub(super) ver: u8,
    pub(super) root: ProjectRootId,
    pub(super) session_id: String,
    pub(super) bare_name: String,
    pub(super) format_context: crate::subc_format::FormatContext,
    pub(super) bind_trust: BindTrust,
    pub(super) pending: PendingResponse,
    pub(super) ledger_key: Option<crate::db::call_ledger::Key>,
    /// Set when the reply is still owed after the route has ended.
    pub(super) custody_identity: Option<RouteIdentity>,
    /// Set for a keyed watch that `tool.yield` can hand back.
    pub(super) watch: Option<DeferredWatch>,
    pub(super) surface_downgraded: bool,
    pub(super) phase_trace: PhaseTrace,
    /// When the deferred response was handed to the module loop.
    pub(super) held_since: Instant,
}

pub(super) struct ResolvedSubcResponse {
    pub(super) entry: PendingSubcResponse,
    pub(super) response: Response,
}

#[cfg_attr(test, derive(Default))]
pub(super) struct PendingSubcResponses {
    pub(super) entries: Vec<PendingSubcResponse>,
    pub(super) dirty: bool,
    wake_generation: u64,
    pub(super) next_deadline_poll: Option<Instant>,
    pub(super) minimum_poll_interval: Option<Duration>,
    pub(super) replies: deferred_reply::Delivery,
}

#[derive(Clone)]
pub struct DeferredResponseSender {
    pub entries: mpsc::UnboundedSender<PendingSubcResponse>,
    pub wake: crate::pending_response::DeferredResponseWake,
}

impl DeferredResponseSender {
    pub(super) fn send(
        &self,
        pending: PendingSubcResponse,
    ) -> Result<(), mpsc::error::SendError<PendingSubcResponse>> {
        self.entries.send(pending)
    }
}

impl PendingSubcResponses {
    pub(super) fn new(replies: deferred_reply::Delivery) -> Self {
        Self {
            entries: Vec::new(),
            dirty: false,
            wake_generation: 0,
            next_deadline_poll: None,
            minimum_poll_interval: None,
            replies,
        }
    }

    pub(super) fn register(&mut self, pending: PendingSubcResponse) {
        self.dirty = true;
        if let Some(interval) = pending.pending.poll_interval() {
            let due = Instant::now() + interval;
            self.next_deadline_poll = Some(self.next_deadline_poll.map_or(due, |old| old.min(due)));
        }
        self.entries.retain(|entry| {
            let keep = entry.route != pending.route || entry.corr != pending.corr;
            if !keep {
                if let Some(cancellation) = &entry.pending.cancellation {
                    cancellation.request_cancel();
                }
            }
            keep
        });
        self.entries.push(pending);
        self.refresh_poll_interval();
    }

    pub(super) fn poll_if_woken(
        &mut self,
        executor: &Executor,
        wake: &crate::pending_response::DeferredResponseWake,
    ) -> Vec<ResolvedSubcResponse> {
        if self.needs_deadline_poll()
            && self
                .next_deadline_poll
                .is_some_and(|due| Instant::now() >= due)
        {
            // Check at the top of each turn so sustained control traffic cannot
            // starve state-based waits or independent deadlines in biased select.
            self.dirty = true;
            self.next_deadline_poll = self
                .timer_poll_interval()
                .map(|interval| Instant::now() + interval);
        }
        let generation = wake.generation();
        if !self.dirty && self.wake_generation == generation {
            return Vec::new();
        }
        // Capture before polling: a producer that completes during this pass
        // increments the generation and is therefore observed on the next turn.
        self.wake_generation = generation;
        self.dirty = false;
        self.poll_ready(executor)
    }

    pub(super) fn needs_deadline_poll(&self) -> bool {
        self.timer_poll_interval().is_some()
    }

    pub(super) fn timer_poll_interval(&self) -> Option<Duration> {
        self.minimum_poll_interval
    }

    fn refresh_poll_interval(&mut self) {
        self.minimum_poll_interval = self
            .entries
            .iter()
            .filter_map(|entry| entry.pending.poll_interval())
            .min();
    }

    pub(super) fn poll_ready(&mut self, executor: &Executor) -> Vec<ResolvedSubcResponse> {
        let mut ready = Vec::new();
        let mut waiting = Vec::with_capacity(self.entries.len());
        for mut entry in self.entries.drain(..) {
            let response = match executor.actor_context(&entry.root) {
                Some(ctx) => (entry.pending.poll)(&ctx),
                None => {
                    if let Some(cancellation) = &entry.pending.cancellation {
                        cancellation.request_cancel();
                    }
                    Some(Response::error(
                        &entry.pending.request_id,
                        "actor_not_registered",
                        "executor actor is not registered",
                    ))
                }
            };
            if let Some(response) = response {
                ready.push(ResolvedSubcResponse { entry, response });
            } else {
                waiting.push(entry);
            }
        }
        self.entries = waiting;
        self.refresh_poll_interval();
        ready
    }

    pub(super) fn cancel_request(&mut self, route: RouteChannel, corr: u64) -> bool {
        let mut cancelled = false;
        self.entries.retain(|entry| {
            let keep = entry.route != route || entry.corr != corr;
            if !keep {
                // An incremental delete owes the caller its partial progress,
                // not a generic cancellation frame that discards that progress.
                if entry.bare_name == "delete" {
                    if let Some(cancellation) = &entry.pending.cancellation {
                        cancellation.request_cancel();
                    }
                    return true;
                }
                cancelled = true;
                if let Some(cancellation) = &entry.pending.cancellation {
                    cancellation.request_cancel();
                }
            }
            keep
        });
        self.refresh_poll_interval();
        cancelled
    }

    /// Decide who answers the watches of a route that ended. A held watch keeps
    /// waiting and settles its own ledger row, as after an AFT restart, so its
    /// call is no longer tracked. A watch that isn't held is asked to end as if
    /// it had been handed back for a message. Its reply settles the row.
    pub(super) fn end_route_watches(
        &mut self,
        route: RouteChannel,
        active: &ActiveToolCalls,
        metrics: &DispatchPathMetrics,
        ledger: Option<&tool_provider::LedgerEdge>,
    ) {
        self.entries.retain_mut(|entry| {
            if entry.route != route || entry.custody_identity.is_some() {
                return true;
            }
            let Some(watch) = &entry.watch else {
                return true;
            };
            if !crate::commands::bash_watch::restart::watch_route_ended(&watch.signal) {
                entry.custody_identity = Some(watch.identity.clone());
                watch.signal.request();
                return true;
            }
            finish_active_tool_call(active, route, entry.corr);
            metrics.step_order.terminal_reply(route, entry.corr);
            if let Some(ledger) = ledger {
                ledger.forget_call(route, entry.corr);
            }
            false
        });
        self.refresh_poll_interval();
    }

    pub(super) fn drain_route(
        &mut self,
        route: RouteChannel,
        executor: &Executor,
    ) -> Vec<ResolvedSubcResponse> {
        self.drain_matching(executor, |entry| {
            entry.route == route && entry.custody_identity.is_none()
        })
    }

    pub(super) fn drain_on_shutdown(&mut self, executor: &Executor) -> Vec<ResolvedSubcResponse> {
        self.drain_matching(executor, |_| true)
    }

    fn drain_matching(
        &mut self,
        executor: &Executor,
        matches: impl Fn(&PendingSubcResponse) -> bool,
    ) -> Vec<ResolvedSubcResponse> {
        let mut resolved = Vec::new();
        let mut waiting = Vec::with_capacity(self.entries.len());
        for mut entry in self.entries.drain(..) {
            if !matches(&entry) {
                waiting.push(entry);
                continue;
            }
            if let Some(cancellation) = &entry.pending.cancellation {
                cancellation.request_cancel();
            }
            let shutdown_terminal = executor.actor_context(&entry.root).and_then(|ctx| {
                entry
                    .pending
                    .on_shutdown
                    .as_mut()
                    .map(|on_shutdown| on_shutdown(&ctx))
            });
            // Removing a deferred entry must settle its credit even when the
            // producer has no shutdown callback or its actor is already gone.
            let response = shutdown_terminal.unwrap_or_else(|| {
                Response::error(
                    &entry.pending.request_id,
                    "request_cancelled",
                    "request cancelled because the connection is shutting down",
                )
            });
            resolved.push(ResolvedSubcResponse { entry, response });
        }
        self.entries = waiting;
        self.refresh_poll_interval();
        resolved
    }

    /// Answers every waiting deferred response at once because the module is
    /// draining: each gets its own shutdown terminal, or a retryable
    /// `module_reloading` error when it has none, and its background work is
    /// cancelled. Read-only responses (`inspect`, LSP navigation) can be retried
    /// on the restarted module. Incremental deletes stop at a checkpoint and
    /// log their partial progress when their detailed terminal cannot be sent.
    pub(super) fn drain_for_module_drain(
        &mut self,
        executor: &Executor,
    ) -> Vec<ResolvedSubcResponse> {
        let mut resolved = Vec::with_capacity(self.entries.len());
        for mut entry in self.entries.drain(..) {
            if let Some(cancellation) = &entry.pending.cancellation {
                cancellation.request_cancel();
            }
            let shutdown_terminal = executor.actor_context(&entry.root).and_then(|ctx| {
                entry
                    .pending
                    .on_shutdown
                    .as_mut()
                    .map(|on_shutdown| on_shutdown(&ctx))
            });
            let response = shutdown_terminal.unwrap_or_else(|| {
                drain::module_draining_response(&entry.pending.request_id, &entry.bare_name)
            });
            resolved.push(ResolvedSubcResponse { entry, response });
        }
        self.refresh_poll_interval();
        resolved
    }

    #[cfg(test)]
    pub(super) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Sends a terminal for every waiting deferred response because the module is
/// draining. Returns how many were answered.
#[allow(clippy::too_many_arguments)]
pub(super) async fn answer_deferred_responses_for_module_drain(
    tx: &WriterSender,
    pending_responses: &mut PendingSubcResponses,
    routes: &HashMap<RouteChannel, RouteIdentity>,
    live_roots: &mut HashMap<ProjectRootId, RootMeta>,
    executor: &Executor,
    active_tool_calls: &ActiveToolCalls,
    shutdown: &Arc<Notify>,
    metrics: &DispatchPathMetrics,
    tool_response_body_limit: usize,
) -> Result<usize, SubcError> {
    let resolved = pending_responses.drain_for_module_drain(executor);
    let answered = resolved.len();
    for resolved in resolved {
        pending_responses
            .replies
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
            .await?;
    }
    Ok(answered)
}
