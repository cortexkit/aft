use super::*;
use crate::bash_background::registry::{
    BgTaskRegistry, SessionStopEntry, SessionStopKind, SessionStopOutcome,
};
use crate::executor::JobCancelOutcome;
use cortexkit_role_tool_provider::call::ToolCallRequest;
use cortexkit_role_tool_provider::ops::TOOL_STOP_SESSION;
use cortexkit_role_tool_provider::stop_session::{
    self as stop_contract, outcomes, SessionKey, StopItem, StopSessionReply, MAX_ITEMS,
    MAX_LABEL_CHARS,
};
use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};

const STOP_BUDGET: Duration = Duration::from_secs(3);
const RECEIPT_RETENTION: Duration = Duration::from_secs(10 * 60);
const MAX_SESSION_RECEIPTS: usize = 4096;

pub(super) fn key(principal: Option<String>, harness: &str, session: &str) -> Option<SessionKey> {
    let principal = principal.filter(|principal| principal != "unverified")?;
    (!harness.is_empty() && !session.is_empty())
        .then(|| SessionKey::new(principal, harness, session))
}

pub(super) fn key_for_route(identity: &RouteIdentity) -> Option<SessionKey> {
    key_for_principal(&identity.spawn_principal)
}

pub(super) fn key_for_principal(principal: &AuthenticatedPrincipal) -> Option<SessionKey> {
    if let AuthenticatedPrincipal::RouteBind {
        principal_id,
        harness,
        session_id,
        ..
    } = principal
    {
        return key(principal_id.clone(), harness, session_id);
    }
    None
}

pub(super) fn is_request(body: &Value) -> bool {
    body.get("name").and_then(Value::as_str) == Some(TOOL_STOP_SESSION)
}

#[derive(Default)]
pub(super) struct Requests {
    seen: BTreeSet<(SessionKey, String)>,
    counts: BTreeMap<SessionKey, usize>,
    expiry: VecDeque<(Instant, (SessionKey, String))>,
}

impl Requests {
    /// Tool-provider §5.1 requires remembering a stop ID for at least 10 minutes
    /// from its first request within one AFT process. Repeats never select work
    /// during that window, even while the first request is still in progress.
    pub(super) fn begin(
        &mut self,
        body: &Value,
        key: Option<SessionKey>,
    ) -> Result<Option<SessionKey>, subc_protocol::ErrorBody> {
        if key.is_some() && body.get("call_key").is_some_and(Value::is_null) {
            return Err(cortexkit_role_tool_provider::errors::invalid_request(
                "call_key",
                "stop_session is not a held call",
            ));
        }
        let invalid = cortexkit_role_tool_provider::errors::invalid_request;
        let request: ToolCallRequest = serde_json::from_value(body.clone()).map_err(|error| {
            let field = if key.is_none() {
                "route"
            } else if body.get("call_key").is_some_and(|value| !value.is_null()) {
                "call_key"
            } else {
                "arguments"
            };
            invalid(field, error.to_string())
        })?;
        let arguments = stop_contract::check_request(&request, key.as_ref())?;
        let key = key.expect("checked bound session");
        self.record(key, arguments.request_id, Instant::now())
    }

    fn record(
        &mut self,
        key: SessionKey,
        request_id: String,
        now: Instant,
    ) -> Result<Option<SessionKey>, subc_protocol::ErrorBody> {
        while self
            .expiry
            .front()
            .is_some_and(|(expires, _)| *expires <= now)
        {
            let (_, id) = self.expiry.pop_front().expect("expired receipt");
            self.seen.remove(&id);
            let count = self.counts.get_mut(&id.0).expect("session has a receipt");
            *count -= 1;
            if *count == 0 {
                self.counts.remove(&id.0);
            }
        }
        let id = (key.clone(), request_id);
        if self.seen.contains(&id) {
            return Ok(None);
        }
        let count = self.counts.entry(key.clone()).or_default();
        if *count == MAX_SESSION_RECEIPTS {
            // Refuse a new ID at capacity rather than evicting an ID early.
            return Err(subc_protocol::ErrorBody::new(
                "busy",
                "AFT has received too many stop requests for this session. Try again later.",
            ));
        }
        *count += 1;
        self.seen.insert(id.clone());
        self.expiry.push_back((now + RECEIPT_RETENTION, id));
        Ok(Some(key))
    }
}

pub(super) fn spawn(
    writer: &WriterSender,
    metrics: &Arc<DispatchPathMetrics>,
    frame: &Frame,
    executor: &Arc<Executor>,
    storage_dir: &Path,
    key: Option<SessionKey>,
    calls: Vec<StopItem>,
) {
    let writer = writer.clone();
    let metrics = metrics.clone();
    let frame = frame.clone();
    let executor = executor.clone();
    let storage_dir = storage_dir.to_owned();
    let cutoff = u64::try_from(crate::db::call_ledger::now_ms()).unwrap_or_default();
    let deadline = tokio::time::Instant::now() + STOP_BUDGET;
    tokio::spawn(async move {
        let _response = ResponseTaskGuard::new(&metrics);
        let reply = if let Some(key) = key {
            stop_shells(executor, storage_dir, key, cutoff, deadline, calls).await
        } else {
            StopSessionReply::new(Vec::new())
        };
        let body = serde_json::to_vec(&reply).expect("session stop reply serializes");
        let result = Frame::build_with_version(
            frame.header.ver,
            FrameType::Response,
            frame.header.flags,
            frame.header.channel,
            frame.header.epoch,
            frame.header.corr,
            body,
        );
        if let Ok(frame) = result {
            let _ =
                send_reliable_writer_frame(&writer, &metrics, frame, "session stop reply").await;
        }
    });
}

pub(super) async fn stop_shells(
    executor: Arc<Executor>,
    storage_dir: PathBuf,
    key: SessionKey,
    cutoff: u64,
    deadline: tokio::time::Instant,
    mut items: Vec<StopItem>,
) -> StopSessionReply {
    enum Progress {
        Task(StopItem),
        DiscoveryComplete,
    }
    let (progress, mut receive) = mpsc::unbounded_channel();
    let runtime = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || {
        let owner = crate::bash_background::TaskIdentity {
            principal: Some(key.principal),
            harness: key
                .harness
                .parse::<crate::harness::Harness>()
                .map(|harness| harness.wire_label())
                .unwrap_or_else(|_| key.harness.clone()),
            session: key.session,
        };
        let live: Vec<_> = executor
            .actor_contexts()
            .iter()
            .map(|ctx| ctx.bash_background().clone())
            .collect();
        let mut seen = HashSet::new();
        let mut kills = Vec::new();
        let mut schedule = |registries: &[BgTaskRegistry]| {
            for task in registries
                .iter()
                .flat_map(|registry| registry.session_stop_tasks(&owner, &key.harness, cutoff))
            {
                if !seen.insert(task.display.id.clone()) {
                    continue;
                }
                let mut item = unconfirmed_task(&task.display, None);
                let _ = progress.send(Progress::Task(item.clone()));
                let progress = progress.clone();
                kills.push(runtime.spawn_blocking(move || {
                    let outcome = match task.stop() {
                        SessionStopOutcome::Stopped => outcomes::STOPPED,
                        SessionStopOutcome::AlreadyFinished => outcomes::ALREADY_FINISHED,
                        SessionStopOutcome::Unconfirmed => return,
                    };
                    item.outcome = outcome.into();
                    item.reason = None;
                    let _ = progress.send(Progress::Task(item));
                }));
            }
        };
        schedule(&live);
        let (saved, failures) = BgTaskRegistry::recover_saved_session_tasks(
            &storage_dir,
            &owner,
            &key.harness,
            cutoff,
            &live,
        );
        schedule(&saved);
        for (task, error) in failures {
            log::warn!("session stop could not recover {}: {error}", task.id);
            let _ = progress.send(Progress::Task(unconfirmed_task(
                &task,
                Some("AFT could not recover the saved task."),
            )));
        }
        let _ = progress.send(Progress::DiscoveryComplete);
        // Keep private recovery registries alive until their stops have settled.
        runtime.spawn(async move {
            for kill in kills {
                let _ = kill.await;
            }
            for registry in saved {
                tokio::task::spawn_blocking(move || registry.detach());
            }
        });
    });
    let mut shells = BTreeMap::new();
    let mut discovered = false;
    loop {
        match tokio::time::timeout_at(deadline, receive.recv()).await {
            Ok(Some(Progress::Task(item))) => {
                shells.insert(item.id.clone().expect("task items carry a task ID"), item);
            }
            Ok(Some(Progress::DiscoveryComplete)) => discovered = true,
            Ok(None) => break,
            Err(_) => break,
        }
    }
    if !discovered {
        items.push(
            StopItem::new("shell", "Shell command", outcomes::COULD_NOT_STOP)
                .with_reason("AFT could not finish checking for running tasks."),
        );
    }
    items.extend(shells.into_values());
    bounded_reply(items)
}

fn unconfirmed_task(task: &SessionStopEntry, reason: Option<&str>) -> StopItem {
    let (kind, fallback, default_reason) = match task.kind {
        SessionStopKind::Shell => (
            "shell",
            "Shell command",
            "The shell has not confirmed that it stopped.",
        ),
        SessionStopKind::Pty => (
            "pty",
            "Terminal session",
            "The terminal has not confirmed that it stopped.",
        ),
        SessionStopKind::RemoteBuild => (
            "remote_build",
            "Remote build",
            "The build server has not confirmed that the job stopped.",
        ),
    };
    StopItem::new(
        kind,
        display_label(task.description.as_deref(), fallback),
        outcomes::COULD_NOT_STOP,
    )
    .with_id(&task.id)
    .with_reason(reason.unwrap_or(default_reason))
}

pub(super) fn display_label(description: Option<&str>, fallback: &str) -> String {
    let label: String = description
        .unwrap_or(fallback)
        .chars()
        .filter(|ch| !ch.is_control())
        .take(MAX_LABEL_CHARS)
        .collect();
    let label = label.trim();
    if label.is_empty() {
        fallback.to_owned()
    } else {
        label.to_owned()
    }
}

fn bounded_reply(mut items: Vec<StopItem>) -> StopSessionReply {
    let more = items.len().saturating_sub(MAX_ITEMS);
    items.sort_by_key(|item| match item.outcome.as_str() {
        outcomes::COULD_NOT_STOP => 0,
        outcomes::ALREADY_FINISHED => 2,
        _ => 1,
    });
    items.truncate(MAX_ITEMS);
    let reply = StopSessionReply::new(items);
    if more == 0 {
        reply
    } else {
        reply.with_more(more as u64)
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn stop_calls(
    key: &SessionKey,
    writer: &WriterSender,
    metrics: &DispatchPathMetrics,
    routes: &HashMap<RouteChannel, RouteIdentity>,
    executor: &Executor,
    active_calls: &ActiveToolCalls,
    deferred: &PendingSubcResponses,
    ledger: &tool_provider::LedgerEdge,
    database_waits: &mut persistence::DatabaseWaits,
    run_scopes: &run_scope::RunScopes,
    asks: &mut HashMap<ReverseCorrKey, PendingBashAsk>,
    live_roots: &mut HashMap<ProjectRootId, RootMeta>,
    bash_cancels: &mut HashMap<RouteChannel, bash::RouteBashCancel>,
    shutdown: &Arc<Notify>,
) -> Result<Vec<StopItem>, SubcError> {
    let owned: HashSet<_> = routes
        .iter()
        .filter_map(|(route, identity)| {
            (key_for_route(identity).as_ref() == Some(key)).then_some(*route)
        })
        .collect();
    let mut items = Vec::new();
    let mut seen = HashSet::new();
    for (route, corr, stopped) in metrics.held_bash_calls.stop_startups(key, executor) {
        seen.insert((route, corr));
        items.push(if stopped {
            call_item(route, corr, outcomes::STOPPED, None)
        } else {
            call_item(
                route,
                corr,
                outcomes::COULD_NOT_STOP,
                Some("The tool call has not confirmed that it stopped."),
            )
        });
    }
    for (route, corr) in ledger.stop_waiting_for_routes(&owned) {
        seen.insert((route, corr));
        items.push(call_item(route, corr, outcomes::STOPPED, None));
    }
    for (route, corr, request) in database_waits
        .stop_for_routes(&owned)
        .into_iter()
        .chain(run_scopes.stop_for_routes(&owned))
    {
        if seen.insert((route, corr)) {
            send_reliable_writer_frame(
                writer,
                metrics,
                queued_call::cancelled_frame(route, corr, request)?,
                "session-stopped admission",
            )
            .await?;
            items.push(call_item(route, corr, outcomes::STOPPED, None));
        }
    }
    let asks_to_stop: Vec<_> = asks
        .iter()
        .filter_map(|(id, ask)| owned.contains(&ask.route).then_some(*id))
        .collect();
    for id in asks_to_stop {
        let ask = asks.remove(&id).expect("selected pending ask");
        seen.insert((ask.route, ask.tool_corr));
        items.push(call_item(ask.route, ask.tool_corr, outcomes::STOPPED, None));
        if ledger.mark_not_started(ask.route, ask.tool_corr, "cancelled") {
            end_withdrawn_bash_ask(
                writer,
                ledger,
                ask,
                routes,
                live_roots,
                bash_cancels,
                shutdown,
                metrics,
            )
            .await?;
        } else {
            settle_pending_bash_ask_denied(
                writer,
                ask,
                routes,
                live_roots,
                bash_cancels,
                shutdown,
                metrics,
            )
            .await?;
        }
    }
    let active: Vec<_> = active_calls
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .filter_map(|(&(route, corr), call)| {
            (call.stop_key.as_ref() == Some(key) && !call.answering).then_some((route, corr))
        })
        .collect();
    let active_keys: HashSet<_> = active.iter().copied().collect();
    for (route, corr) in active {
        if !seen.insert((route, corr)) {
            continue;
        }
        if deferred
            .entries
            .iter()
            .any(|entry| entry.route == route && entry.corr == corr)
        {
            seen.remove(&(route, corr));
            continue;
        }
        let (request, cancelled) =
            cancel_active_executor_call(active_calls, executor, route, corr, "session stop");
        if let Some(request) = request {
            send_reliable_writer_frame(
                writer,
                metrics,
                queued_call::cancelled_frame(route, corr, request)?,
                "session-stopped tool call",
            )
            .await?;
        }
        let (outcome, reason) = match cancelled {
            JobCancelOutcome::QueuedRemoved => (outcomes::STOPPED, None),
            JobCancelOutcome::RunningCommitted => (
                outcomes::COULD_NOT_STOP,
                Some("The call has already committed and cannot be cancelled."),
            ),
            JobCancelOutcome::RunningSignalled => (
                outcomes::COULD_NOT_STOP,
                Some("The tool call has not confirmed that it stopped."),
            ),
            JobCancelOutcome::NotFound => (outcomes::ALREADY_FINISHED, None),
        };
        items.push(call_item(route, corr, outcome, reason));
    }
    for entry in &deferred.entries {
        if !(owned.contains(&entry.route) || active_keys.contains(&(entry.route, entry.corr)))
            || !seen.insert((entry.route, entry.corr))
        {
            continue;
        }
        let reason = if let Some(cancellation) = &entry.pending.cancellation {
            cancellation.request_cancel();
            "The tool call has not confirmed that it stopped."
        } else {
            "This tool call cannot be cancelled."
        };
        items.push(call_item(
            entry.route,
            entry.corr,
            outcomes::COULD_NOT_STOP,
            Some(reason),
        ));
    }
    Ok(items)
}

/// Stops tracking a call and cancels its executor job. A returned frame means
/// the caller now owns the terminal reply. Directory deletes that remove entries
/// in batches stay tracked so their reply can report what was already removed.
pub(super) fn cancel_active_tool_call(
    active: &ActiveToolCalls,
    executor: &Executor,
    route: RouteChannel,
    corr: u64,
    reason: &str,
) -> Option<RequestFrameMeta> {
    cancel_active_executor_call(active, executor, route, corr, reason).0
}

fn cancel_active_executor_call(
    active: &ActiveToolCalls,
    executor: &Executor,
    route: RouteChannel,
    corr: u64,
    reason: &str,
) -> (Option<RequestFrameMeta>, JobCancelOutcome) {
    let call = {
        let mut calls = active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(call) = calls.get(&(route, corr)).filter(|call| !call.answering) else {
            return (None, JobCancelOutcome::NotFound);
        };
        if call.tool == "delete" {
            return (None, executor.cancel_job(&call.root_id, &call.cancellation));
        }
        calls
            .remove(&(route, corr))
            .expect("the active call is locked")
    };
    let outcome = executor.cancel_job(&call.root_id, &call.cancellation);
    log::debug!("subc attach: cancelled active tool call route={route} corr={corr} reason={reason} outcome={outcome:?}");
    (Some(call.request), outcome)
}

fn call_item(route: RouteChannel, corr: u64, outcome: &str, reason: Option<&str>) -> StopItem {
    let item = StopItem::new("call", "Tool call", outcome).with_id(format!("{route}/{corr}"));
    if let Some(reason) = reason {
        item.with_reason(reason)
    } else {
        item
    }
}

pub(super) fn spawn_bash_kill_scope(
    tx: &WriterSender,
    frame: &Frame,
    executor: &Arc<Executor>,
    metrics: &Arc<DispatchPathMetrics>,
    principal: Option<Principal>,
    params: Value,
    storage_dir: PathBuf,
) {
    let tx = tx.clone();
    let frame = frame.clone();
    let executor = Arc::clone(executor);
    let metrics = Arc::clone(metrics);
    // Signal grace periods and remote cancellation must not hold the frame loop.
    tokio::spawn(async move {
        let _response_task = ResponseTaskGuard::new(&metrics);
        let result = tokio::task::spawn_blocking(move || {
            let registries = executor
                .actor_contexts()
                .iter()
                .map(|ctx| ctx.bash_background().clone())
                .collect::<Vec<_>>();
            // Projects not bound since the module started hold their saved
            // tasks only on disk, under the module's storage root.
            crate::commands::bash_kill_scope::handle_bash_kill_scope_with_saved_tasks(
                params,
                principal.as_ref(),
                &registries,
                Some(&storage_dir),
            )
        })
        .await
        .unwrap_or_else(|error| {
            Response::error(
                "management-bash-kill-scope",
                "internal_error",
                error.to_string(),
            )
        });
        if let Err(error) = send_management_response(
            &tx,
            &frame,
            crate::commands::bash_kill_scope::BASH_KILL_SCOPE_OPERATION,
            result,
            &metrics,
        )
        .await
        {
            log::warn!("bash.kill_scope: could not queue the reply: {error}");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_session_receipts_expire_from_first_request_without_evicting_early() {
        let mut requests = Requests::default();
        let key = SessionKey::new("direct", "runner", "session");
        let other = SessionKey::new("reserved:other", "runner", "session");
        let now = Instant::now();
        for id in 0..MAX_SESSION_RECEIPTS {
            assert!(requests
                .record(key.clone(), id.to_string(), now)
                .unwrap()
                .is_some());
        }
        let before_expiry = now + RECEIPT_RETENTION - Duration::from_secs(1);
        assert_eq!(
            requests
                .record(key.clone(), "fresh".into(), before_expiry)
                .unwrap_err()
                .code,
            "busy"
        );
        assert!(requests
            .record(key.clone(), "0".into(), before_expiry)
            .unwrap()
            .is_none());
        assert!(requests
            .record(other, "0".into(), before_expiry)
            .unwrap()
            .is_some());
        assert!(requests
            .record(key, "0".into(), now + RECEIPT_RETENTION)
            .unwrap()
            .is_some());
    }

    #[test]
    fn stop_session_reply_counts_all_omitted_items_and_preserves_failures() {
        let mut items: Vec<_> = (0..70)
            .map(|id| {
                StopItem::new("shell", "Shell command", outcomes::STOPPED).with_id(id.to_string())
            })
            .collect();
        items.push(
            StopItem::new("remote_build", "Remote build", outcomes::COULD_NOT_STOP)
                .with_id("unconfirmed")
                .with_reason("The build server has not confirmed that the job stopped."),
        );
        let reply = bounded_reply(items);
        reply.validate().unwrap();
        assert_eq!(reply.items.len(), 64);
        assert_eq!(reply.more, Some(7));
        assert_eq!(reply.items[0].id.as_deref(), Some("unconfirmed"));
    }
}
