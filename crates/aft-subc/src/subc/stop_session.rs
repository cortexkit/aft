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
use std::collections::{BTreeMap, HashSet, VecDeque};
use tokio::sync::watch;

const STOP_BUDGET: Duration = Duration::from_secs(3);
const RECEIPT_RETENTION: Duration = Duration::from_secs(10 * 60);
const MAX_SESSION_RECEIPTS: usize = 4096;
pub(super) const MAX_PROVIDER_RECEIPTS: usize = 16_384;
const MAX_PROVIDER_RECEIPT_BYTES: usize = 16 * 1024 * 1024;
const EMPTY_RECEIPT: &[u8] = br#"{"items":[]}"#;

pub(super) fn key(principal: Option<String>, harness: &str, session: &str) -> Option<SessionKey> {
    let principal = principal.filter(|principal| principal != "unverified")?;
    (!harness.is_empty() && !session.is_empty())
        .then(|| SessionKey::new(principal, harness, session))
}

pub fn key_for_route(identity: &RouteIdentity) -> Option<SessionKey> {
    key_for_principal(&identity.spawn_principal)
}

pub fn key_for_principal(principal: &AuthenticatedPrincipal) -> Option<SessionKey> {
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

type ReceiptId = (SessionKey, String);
type ReceiptBody = Arc<[u8]>;

enum Receipt {
    Pending(watch::Sender<Option<ReceiptBody>>),
    Ready(ReceiptBody),
    Uncached,
}

#[derive(Clone, Default)]
pub(super) struct Requests(Arc<StdMutex<ReceiptCache>>);

#[derive(Default)]
struct ReceiptCache {
    seen: BTreeMap<ReceiptId, Receipt>,
    counts: BTreeMap<SessionKey, usize>,
    expiry: VecDeque<(Instant, ReceiptId)>,
    bytes: usize,
}

pub(super) enum Start {
    First(FirstReceipt),
    Replay(Replay),
}

impl Start {
    pub(super) fn session_key(&self) -> Option<&SessionKey> {
        match self {
            Self::First(first) => Some(&first.id.0),
            Self::Replay(_) => None,
        }
    }
}

pub(super) struct FirstReceipt {
    requests: Requests,
    id: ReceiptId,
}

pub(super) enum Replay {
    Pending(watch::Receiver<Option<ReceiptBody>>),
    Ready(ReceiptBody),
    Uncached,
}

impl Replay {
    async fn body(self) -> ReceiptBody {
        match self {
            Self::Pending(mut reply) => reply
                .wait_for(Option::is_some)
                .await
                .ok()
                .and_then(|body| body.clone())
                .unwrap_or_else(|| EMPTY_RECEIPT.into()),
            Self::Ready(body) => body,
            Self::Uncached => EMPTY_RECEIPT.into(),
        }
    }
}

impl Requests {
    pub(super) fn new() -> Self {
        let requests = Self::default();
        let weak = Arc::downgrade(&requests.0);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(30)).await;
                let Some(cache) = weak.upgrade() else {
                    break;
                };
                cache.lock().unwrap().expire(Instant::now());
            }
        });
        requests
    }

    /// Tool-provider §5.1 requires remembering a stop ID for at least 10 minutes
    /// from its first request within one AFT process. Repeats never select work
    /// during that window, even while the first request is still in progress.
    pub(super) fn begin(
        &self,
        body: &Value,
        key: Option<SessionKey>,
        can_start: impl FnOnce(&SessionKey) -> bool,
    ) -> Result<Start, subc_protocol::ErrorBody> {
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
        let allowed = can_start(&key);
        self.record_at(key, arguments.request_id, Instant::now(), allowed)
    }

    #[cfg(test)]
    fn record(
        &self,
        key: SessionKey,
        request_id: String,
        now: Instant,
    ) -> Result<Start, subc_protocol::ErrorBody> {
        self.record_at(key, request_id, now, true)
    }

    fn record_at(
        &self,
        key: SessionKey,
        request_id: String,
        now: Instant,
        allowed: bool,
    ) -> Result<Start, subc_protocol::ErrorBody> {
        let mut cache = self.0.lock().unwrap();
        cache.expire(now);
        let id = (key.clone(), request_id);
        if let Some(receipt) = cache.seen.get(&id) {
            return Ok(Start::Replay(match receipt {
                Receipt::Pending(sender) => Replay::Pending(sender.subscribe()),
                Receipt::Ready(body) => Replay::Ready(body.clone()),
                Receipt::Uncached => Replay::Uncached,
            }));
        }
        if !allowed
            || cache.seen.len() >= MAX_PROVIDER_RECEIPTS
            || cache.counts.get(&key).copied().unwrap_or_default() >= MAX_SESSION_RECEIPTS
        {
            return Err(subc_protocol::ErrorBody::new(
                "busy",
                "AFT has received too many stop requests for this session. Try again later.",
            ));
        }
        *cache.counts.entry(key).or_default() += 1;
        cache
            .seen
            .insert(id.clone(), Receipt::Pending(watch::channel(None).0));
        cache
            .expiry
            .push_back((now + RECEIPT_RETENTION, id.clone()));
        Ok(Start::First(FirstReceipt {
            requests: self.clone(),
            id,
        }))
    }
}

impl ReceiptCache {
    fn expire(&mut self, now: Instant) {
        while self
            .expiry
            .front()
            .is_some_and(|(expires, _)| *expires <= now)
        {
            let (_, id) = self.expiry.pop_front().expect("expired receipt");
            if let Some(Receipt::Ready(body)) = self.seen.remove(&id) {
                self.bytes -= body.len();
            }
            let count = self.counts.get_mut(&id.0).expect("session has a receipt");
            *count -= 1;
            if *count == 0 {
                self.counts.remove(&id.0);
            }
        }
    }
}

impl FirstReceipt {
    fn complete(self, body: ReceiptBody) {
        let mut cache = self.requests.0.lock().unwrap();
        let Some(Receipt::Pending(sender)) = cache.seen.remove(&self.id) else {
            return;
        };
        sender.send_replace(Some(body.clone()));
        // The byte limit protects provider memory. When it cannot store a
        // receipt, keep the ID and replay an empty reply: tool-provider §5.1
        // requires a repeat to stop nothing new, not to replay the same body.
        let receipt = if cache.bytes + body.len() <= MAX_PROVIDER_RECEIPT_BYTES {
            cache.bytes += body.len();
            Receipt::Ready(body)
        } else {
            Receipt::Uncached
        };
        cache.seen.insert(self.id, receipt);
    }
}

pub(super) struct StopBatch {
    pub(super) items: Vec<StopItem>,
    terminals: Vec<Frame>,
    cutoff: u64,
    deadline: tokio::time::Instant,
    witnesses: StopWitnesses,
}

#[derive(Default)]
struct StopWitnesses {
    watches: Vec<call_yield::WatchStop>,
    ledger: Vec<tool_provider::LedgerStop>,
    registered_watches: HashSet<crate::db::call_ledger::Key>,
    owns_watch_fence: bool,
}

impl StopBatch {
    pub(super) fn new() -> Self {
        Self {
            items: Vec::new(),
            terminals: Vec::new(),
            cutoff: u64::try_from(crate::db::call_ledger::now_ms()).unwrap_or_default(),
            deadline: tokio::time::Instant::now() + STOP_BUDGET,
            witnesses: StopWitnesses::default(),
        }
    }
}

pub(super) fn spawn_refusal(
    writer: &WriterSender,
    metrics: &Arc<DispatchPathMetrics>,
    frame: &Frame,
    refusal: ErrorBody,
) {
    let (writer, metrics, frame) = (writer.clone(), metrics.clone(), frame.clone());
    tokio::spawn(async move {
        let _response = ResponseTaskGuard::new(&metrics);
        let _ = send_provider_error(&writer, &metrics, &frame, refusal).await;
    });
}

// Daemon forwarding (subc-daemon 0.54.21, DEFAULT_MODULE_MANAGED_WINDOW)
// admits at most 32 ordinary requests per tool route and holds each credit
// until its terminal frame. Stop senders, including replays and refusals, add
// no new kind of outstanding reply beyond the ordinary per-route window.
pub(super) fn spawn(
    writer: &WriterSender,
    metrics: &Arc<DispatchPathMetrics>,
    frame: &Frame,
    executor: &Arc<Executor>,
    storage_dir: &Path,
    start: Start,
    batch: StopBatch,
) {
    let writer = writer.clone();
    let metrics = metrics.clone();
    let frame = frame.clone();
    let executor = executor.clone();
    let storage_dir = storage_dir.to_owned();
    let StopBatch {
        items,
        terminals,
        cutoff,
        deadline,
        witnesses,
    } = batch;
    tokio::spawn(async move {
        let _response = ResponseTaskGuard::new(&metrics);
        let body = match start {
            Start::First(receipt) => {
                let reply = stop_shells_before_saved(
                    executor,
                    storage_dir,
                    receipt.id.0.clone(),
                    cutoff,
                    deadline,
                    items,
                    witnesses,
                    || {},
                )
                .await;
                let body: ReceiptBody = serde_json::to_vec(&reply)
                    .expect("session stop reply serializes")
                    .into();
                receipt.complete(body.clone());
                body
            }
            Start::Replay(replay) => replay.body().await,
        };
        if !terminals.is_empty() {
            let (writer, metrics) = (writer.clone(), metrics.clone());
            tokio::spawn(async move {
                let _response = ResponseTaskGuard::new(&metrics);
                for frame in terminals {
                    if send_reliable_writer_frame(&writer, &metrics, frame, "session-stopped call")
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            });
        }
        let result = Frame::build_with_version(
            frame.header.ver,
            FrameType::Response,
            frame.header.flags,
            frame.header.channel,
            frame.header.epoch,
            frame.header.corr,
            body.to_vec(),
        );
        if let Ok(frame) = result {
            let _ =
                send_reliable_writer_frame(&writer, &metrics, frame, "session stop reply").await;
        }
    });
}

#[cfg(test)]
pub(super) async fn stop_shells(
    executor: Arc<Executor>,
    storage_dir: PathBuf,
    key: SessionKey,
    cutoff: u64,
    deadline: tokio::time::Instant,
    items: Vec<StopItem>,
) -> StopSessionReply {
    stop_shells_before_saved(
        executor,
        storage_dir,
        key,
        cutoff,
        deadline,
        items,
        StopWitnesses::default(),
        || {},
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn stop_shells_before_saved(
    executor: Arc<Executor>,
    storage_dir: PathBuf,
    key: SessionKey,
    cutoff: u64,
    deadline: tokio::time::Instant,
    mut items: Vec<StopItem>,
    witnesses: StopWitnesses,
    before_saved: impl FnOnce() + Send + 'static,
) -> StopSessionReply {
    enum Progress {
        Task(StopItem),
        DiscoveryComplete,
        WatchEnded,
        LedgerFinished(usize, tool_provider::LedgerStopOutcome),
        RecordedWatch(crate::db::call_ledger::Key, call_yield::RecordedWatchStop),
    }
    let (progress, mut receive) = mpsc::unbounded_channel();
    let StopWitnesses {
        watches,
        ledger,
        registered_watches,
        owns_watch_fence,
    } = witnesses;
    let watch_database = storage_dir.join("aft.db");
    let watch_owner = key.clone();
    let watch_progress = progress.clone();
    let watch_executor = executor.clone();
    tokio::task::spawn_blocking(move || {
        if let Err(error) = call_yield::observe_unregistered_watch_stops(
            &watch_database,
            &watch_owner,
            &registered_watches,
            owns_watch_fence,
            deadline.into_std(),
            |keys| call_yield::cancel_stopped_watches(&watch_executor, keys),
            |key, state| {
                let _ = watch_progress.send(Progress::RecordedWatch(key.clone(), state));
            },
        ) {
            log::warn!("held watch stop lookup failed: {error}");
        }
    });
    let mut ledger_items = Vec::new();
    for stop in ledger {
        let (route, corr) = stop.request;
        let Some(confirmation) = stop.confirmation else {
            items.push(call_item(route, corr, outcomes::STOPPED, None));
            continue;
        };
        let index = ledger_items.len();
        ledger_items.push(Some(call_item(
            route,
            corr,
            outcomes::COULD_NOT_STOP,
            Some("The tool call has not confirmed that it stopped."),
        )));
        let progress = progress.clone();
        tokio::spawn(async move {
            if let Ok(Ok(outcome)) = tokio::time::timeout_at(deadline, confirmation).await {
                let _ = progress.send(Progress::LedgerFinished(index, outcome));
            }
        });
    }
    for watch in &watches {
        let signal = watch.signal.clone();
        let progress = progress.clone();
        tokio::spawn(async move {
            if tokio::time::timeout_at(deadline, signal.wait_until_finished())
                .await
                .is_ok()
            {
                let _ = progress.send(Progress::WatchEnded);
            }
        });
    }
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
        let mut schedule = |registries: &[BgTaskRegistry], claimed: &HashSet<String>| {
            for task in registries
                .iter()
                .flat_map(|registry| registry.session_stop_tasks(&owner, &key.harness, cutoff))
            {
                if !seen.insert(task.display.id.clone()) {
                    continue;
                }
                let mut item = unconfirmed_task(&task.display, None);
                let preclaimed = claimed.contains(&task.display.id);
                let _ = progress.send(Progress::Task(item.clone()));
                let progress = progress.clone();
                kills.push(runtime.spawn_blocking(move || {
                    let (outcome, warning) = task.stop_with_remote_claim(preclaimed);
                    let outcome = match outcome {
                        SessionStopOutcome::Stopped => outcomes::STOPPED,
                        SessionStopOutcome::AlreadyFinished => outcomes::ALREADY_FINISHED,
                        SessionStopOutcome::Unconfirmed => return,
                    };
                    item.outcome = outcome.into();
                    item.reason = warning.map(str::to_owned);
                    let _ = progress.send(Progress::Task(item));
                }));
            }
        };
        schedule(&live, &HashSet::new());
        before_saved();
        let (saved, failures, uncertain, claimed) = BgTaskRegistry::recover_saved_session_tasks(
            &storage_dir,
            &owner,
            &key.harness,
            cutoff,
            &live,
        );
        schedule(&saved, &claimed);
        // Held-task startup recovery adopts saved tasks into project
        // registries in the background. One it adopted after the first pass
        // looked at the live registries but before the saved pass checked them
        // was skipped by both passes as belonging to the other. Look at the
        // live registries, including any registered since, once more. A task
        // adopted after this point was not live when the saved pass checked,
        // so that pass recovered and is stopping it.
        let live_now: Vec<_> = executor
            .actor_contexts()
            .iter()
            .map(|ctx| ctx.bash_background().clone())
            .collect();
        schedule(&live_now, &HashSet::new());
        for task in uncertain {
            let _ = progress.send(Progress::Task(unconfirmed_task(&task, None)));
        }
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
    let mut recorded_watches = HashMap::new();
    let mut discovered = false;
    loop {
        match tokio::time::timeout_at(deadline, receive.recv()).await {
            Ok(Some(Progress::Task(item))) => {
                shells.insert(item.id.clone().expect("task items carry a task ID"), item);
            }
            Ok(Some(Progress::DiscoveryComplete)) => discovered = true,
            Ok(Some(Progress::WatchEnded)) => {}
            Ok(Some(Progress::RecordedWatch(key, state))) => {
                recorded_watches.insert(key, state);
            }
            Ok(Some(Progress::LedgerFinished(index, outcome))) => match outcome {
                tool_provider::LedgerStopOutcome::Stopped => {
                    if let Some(item) = &mut ledger_items[index] {
                        item.outcome = outcomes::STOPPED.into();
                        item.reason = None;
                    }
                }
                tool_provider::LedgerStopOutcome::Settled => ledger_items[index] = None,
            },
            Ok(None) => break,
            // Only the reply stops waiting. Saved discovery and kills keep
            // running independently of this reply and its replay-cache entry.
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
    items.extend(ledger_items.into_iter().flatten());
    items.extend(recorded_watches.into_values().map(|state| {
        match state {
            call_yield::RecordedWatchStop::Found => {
                StopItem::new("call", "Tool call", outcomes::COULD_NOT_STOP)
                    .with_reason("The tool call has not confirmed that it stopped.")
            }
            call_yield::RecordedWatchStop::Stopped => {
                StopItem::new("call", "Tool call", outcomes::STOPPED)
            }
            call_yield::RecordedWatchStop::AlreadyFinished => {
                StopItem::new("call", "Tool call", outcomes::ALREADY_FINISHED)
            }
        }
    }));
    items.extend(watches.into_iter().map(|watch| {
        let (outcome, reason) = if watch.signal.is_finished() {
            (outcomes::STOPPED, None)
        } else {
            (
                outcomes::COULD_NOT_STOP,
                Some("The tool call has not confirmed that it stopped."),
            )
        };
        if let Some((route, corr)) = watch.request {
            call_item(route, corr, outcome, reason)
        } else {
            let item = StopItem::new("call", "Tool call", outcome);
            if let Some(reason) = reason {
                item.with_reason(reason)
            } else {
                item
            }
        }
    }));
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
    let default_reason = if task.local_fate_unknown {
        "The shell has not confirmed that it stopped."
    } else {
        default_reason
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
pub(super) fn stop_calls(
    key: &SessionKey,
    batch: &mut StopBatch,
    writer: &WriterSender,
    metrics: &Arc<DispatchPathMetrics>,
    routes: &HashMap<RouteChannel, RouteIdentity>,
    executor: &Executor,
    active_calls: &ActiveToolCalls,
    deferred: &PendingSubcResponses,
    ledger: &Arc<tool_provider::LedgerEdge>,
    database_waits: &mut persistence::DatabaseWaits,
    run_scopes: &run_scope::RunScopes,
    asks: &mut HashMap<ReverseCorrKey, PendingBashAsk>,
    live_roots: &mut HashMap<ProjectRootId, RootMeta>,
    bash_cancels: &mut HashMap<RouteChannel, bash::RouteBashCancel>,
) -> Result<(), SubcError> {
    let items = &mut batch.items;
    let mut seen = HashSet::new();
    for call in metrics.step_order.stop_session(key) {
        let header = &call.frame.frame.header;
        let (route, corr) = (super::route_key(header.channel, header.epoch), header.corr);
        seen.insert((route, corr));
        if call.ledger.is_some() {
            let stop = ledger.stop_step_call(call, executor, writer, metrics);
            batch.witnesses.ledger.push(stop);
        } else {
            let request = RequestFrameMeta {
                ver: header.ver,
                flags: header.flags,
                deadline: None,
            };
            batch
                .terminals
                .push(queued_call::cancelled_frame(route, corr, request)?);
            items.push(call_item(route, corr, outcomes::STOPPED, None));
        }
    }
    for (route, corr, request) in metrics.held_bash_calls.stop_approvals(key) {
        seen.insert((route, corr));
        items.push(call_item(route, corr, outcomes::STOPPED, None));
        if ledger.mark_not_started(route, corr, "cancelled") {
            batch.terminals.extend(
                ledger
                    .withdrawn_frame(route, corr, request.ver, request.flags)
                    .transpose()
                    .map_err(SubcError::FrameBuild)?,
            );
        } else {
            batch
                .terminals
                .push(queued_call::cancelled_frame(route, corr, request)?);
        }
    }
    let (watches, registered, owns_fence) = metrics.watch_yields.stop_session_with_registered(key);
    batch.witnesses.registered_watches = registered;
    batch.witnesses.owns_watch_fence = owns_fence;
    for watch in watches {
        if let Some((route, corr)) = watch.request {
            seen.insert((route, corr));
            let (request, outcome) = stop_active_executor_call(active_calls, executor, route, corr);
            if outcome == JobCancelOutcome::QueuedRemoved {
                watch.signal.mark_finished();
            }
            if let Some(request) = request {
                batch
                    .terminals
                    .push(queued_call::cancelled_frame(route, corr, request)?);
            }
        }
        batch.witnesses.watches.push(watch);
    }
    for (route, corr, stopped) in metrics.held_bash_calls.stop_startups(key, executor) {
        seen.insert((route, corr));
        items.push(match stopped {
            SessionStopOutcome::Stopped => call_item(route, corr, outcomes::STOPPED, None),
            SessionStopOutcome::AlreadyFinished => {
                call_item(route, corr, outcomes::ALREADY_FINISHED, None)
            }
            SessionStopOutcome::Unconfirmed => call_item(
                route,
                corr,
                outcomes::COULD_NOT_STOP,
                Some("The tool call has not confirmed that it stopped."),
            ),
        });
    }
    for stop in ledger.stop_waiting_for_owner(key) {
        seen.insert(stop.request);
        batch.witnesses.ledger.push(stop);
    }
    for (route, corr, request) in database_waits
        .stop_for_owner(key)
        .into_iter()
        .chain(run_scopes.stop_for_owner(key))
    {
        if seen.insert((route, corr)) {
            batch
                .terminals
                .push(queued_call::cancelled_frame(route, corr, request)?);
            items.push(call_item(route, corr, outcomes::STOPPED, None));
        }
    }
    let asks_to_stop: Vec<_> = asks
        .iter()
        .filter_map(|(id, ask)| {
            (key_for_principal(&ask.spawn_principal).as_ref() == Some(key)).then_some(*id)
        })
        .collect();
    for id in asks_to_stop {
        let ask = asks.remove(&id).expect("selected pending ask");
        seen.insert((ask.route, ask.tool_corr));
        items.push(call_item(ask.route, ask.tool_corr, outcomes::STOPPED, None));
        let recorded = ledger.mark_not_started(ask.route, ask.tool_corr, "cancelled");
        retire_bash_hold(
            ask.route,
            ask.tool_corr,
            &ask.root,
            live_roots,
            bash_cancels,
            metrics,
        );
        if routes.contains_key(&ask.route) {
            let terminal = if recorded {
                ledger
                    .withdrawn_frame(ask.route, ask.tool_corr, ask.tool_ver, ask.tool_flags)
                    .transpose()
                    .map_err(SubcError::FrameBuild)?
            } else {
                Some(queued_call::cancelled_frame(
                    ask.route,
                    ask.tool_corr,
                    RequestFrameMeta {
                        ver: ask.tool_ver,
                        flags: ask.tool_flags,
                        deadline: None,
                    },
                )?)
            };
            batch.terminals.extend(terminal);
        }
    }
    for (route, corr, request) in
        bash_elicitation::reverse::stop_personal_questions(writer, active_calls, key)
    {
        seen.insert((route, corr));
        items.push(call_item(route, corr, outcomes::STOPPED, None));
        // A stopped question cannot launch its write. Let readers go on even
        // if the stop receipt is still waiting for commands to stop.
        metrics.step_order.reply(route, corr, FrameType::Error);
        if ledger.mark_not_started(route, corr, "cancelled") {
            batch.terminals.extend(
                ledger
                    .withdrawn_frame(route, corr, request.ver, request.flags)
                    .transpose()
                    .map_err(SubcError::FrameBuild)?,
            );
        } else {
            batch
                .terminals
                .push(queued_call::cancelled_frame(route, corr, request)?);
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
        let (request, cancelled) = stop_active_executor_call(active_calls, executor, route, corr);
        if let Some(request) = request {
            batch
                .terminals
                .push(queued_call::cancelled_frame(route, corr, request)?);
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
        if !(entry.phase_trace.stop_owner().map_or_else(
            || active_keys.contains(&(entry.route, entry.corr)),
            |owner| owner == key,
        )) || !seen.insert((entry.route, entry.corr))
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
    Ok(())
}

/// Ends a held bash call that `tool.withdraw` settled while its permission
/// question was pending. The question is already removed, so a later answer
/// finds nothing to act on; the request gets the `not_started` frame recorded
/// on its ledger row.
#[allow(clippy::too_many_arguments)]
pub(super) async fn end_withdrawn_bash_ask(
    tx: &WriterSender,
    ledger_edge: &tool_provider::LedgerEdge,
    pending: PendingBashAsk,
    routes: &HashMap<RouteChannel, RouteIdentity>,
    live_roots: &mut HashMap<ProjectRootId, RootMeta>,
    route_bash_cancels: &mut HashMap<RouteChannel, bash::RouteBashCancel>,
    shutdown: &Arc<Notify>,
    metrics: &DispatchPathMetrics,
) -> Result<(), SubcError> {
    withdraw_personal_bash_question(tx, metrics, &pending).await;
    let route = pending.route;
    let withdrawn = ledger_edge.withdrawn_frame(
        pending.route,
        pending.tool_corr,
        pending.tool_ver,
        pending.tool_flags,
    );
    bash::handle_bash_deferred_completion(
        tx,
        bash::bash_withdrawn_completion(
            pending.route,
            pending.tool_corr,
            pending.tool_flags,
            pending.tool_ver,
            pending.root,
            pending.request_id,
        ),
        (routes, pending.custody_identity.as_ref()),
        live_roots,
        route_bash_cancels,
        shutdown,
        metrics,
    )
    .await?;
    if let Some(frame) = withdrawn.filter(|_| routes.contains_key(&route)) {
        let frame = frame.map_err(SubcError::FrameBuild)?;
        send_reliable_writer_frame(tx, metrics, frame, "withdrawn held call").await?;
    }
    Ok(())
}

pub(super) fn retire_bash_hold(
    route: RouteChannel,
    corr: u64,
    root: &ProjectRootId,
    live_roots: &mut HashMap<ProjectRootId, RootMeta>,
    route_bash_cancels: &mut HashMap<RouteChannel, bash::RouteBashCancel>,
    metrics: &DispatchPathMetrics,
) {
    metrics.held_bash_calls.remove(route, corr);
    if let Some(meta) = live_roots.get_mut(root) {
        meta.active_bash_waits = meta.active_bash_waits.saturating_sub(1);
        meta.note_activity();
    }
    if route_bash_cancels.get_mut(&route).is_some_and(|cancel| {
        cancel.active_waits = cancel.active_waits.saturating_sub(1);
        cancel.active_waits == 0
    }) {
        route_bash_cancels.remove(&route);
    }
}

fn stop_active_executor_call(
    active: &ActiveToolCalls,
    executor: &Executor,
    route: RouteChannel,
    corr: u64,
) -> (Option<RequestFrameMeta>, JobCancelOutcome) {
    let mut calls = active
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(call) = calls.get(&(route, corr)).filter(|call| !call.answering) else {
        return (None, JobCancelOutcome::NotFound);
    };
    let outcome = executor.cancel_job(&call.root_id, &call.cancellation);
    // A running job (including an already committed mutation) still owns its
    // result. Only removing a queued job gives the stop request its reply.
    let request =
        (outcome == JobCancelOutcome::QueuedRemoved && call.tool != "delete").then(|| {
            calls
                .remove(&(route, corr))
                .expect("the active call is locked")
                .request
        });
    (request, outcome)
}

/// Stops tracking a call and cancels its executor job. A returned frame means
/// the caller now owns the terminal reply. Directory deletes that remove entries
/// in batches stay tracked so their reply can report what was already removed.
pub fn cancel_active_tool_call(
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
    let mut steps =
        crate::commands::bash_kill_scope::KillScopeSteps::since(std::time::Instant::now());
    // Signal grace periods and remote cancellation must not hold the frame loop.
    tokio::spawn(async move {
        let _response_task = ResponseTaskGuard::new(&metrics);
        let result = tokio::task::spawn_blocking(move || {
            steps.mark("queue");
            let registries = executor
                .actor_contexts()
                .iter()
                .map(|ctx| ctx.bash_background().clone())
                .collect::<Vec<_>>();
            steps.mark("registries");
            // Projects not bound since the module started hold their saved
            // tasks only on disk, under the module's storage root.
            crate::commands::bash_kill_scope::handle_bash_kill_scope_timed(
                params,
                principal.as_ref(),
                &registries,
                Some(&storage_dir),
                steps,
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

    #[tokio::test]
    async fn stop_session_watch_receipt_requires_proof_that_the_wait_ended() {
        let dir = tempfile::tempdir().unwrap();
        let key = SessionKey::new("direct", "runner", "watch-stop-proof");
        for ended in [false, true] {
            let watches = call_yield::WatchYields::default();
            let signal = watches.register(super::super::route_key(1, 1), 10, Some(key.clone()));
            let stop = watches.stop_session(&key);
            assert_eq!(stop.len(), 1);
            if ended {
                signal.mark_finished();
            }
            let reply = stop_shells_before_saved(
                Arc::new(Executor::new()),
                dir.path().to_path_buf(),
                key.clone(),
                0,
                tokio::time::Instant::now() + Duration::from_millis(100),
                Vec::new(),
                StopWitnesses {
                    watches: stop,
                    ..Default::default()
                },
                || {},
            )
            .await;
            let watch = reply.items.iter().find(|item| item.kind == "call").unwrap();
            if ended {
                assert_eq!(watch.outcome, outcomes::STOPPED);
                assert!(watch.reason.is_none());
            } else {
                assert_eq!(watch.outcome, outcomes::COULD_NOT_STOP);
                assert_eq!(
                    watch.reason.as_deref(),
                    Some("The tool call has not confirmed that it stopped.")
                );
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stop_session_still_kills_saved_shell_found_after_reply_deadline() {
        use crate::bash_background::persistence::read_task;
        use crate::protocol::BgTaskStatus;
        use aft_engine::test_bridge::bash_remote::BgTaskRegistryTestExt as _;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("project");
        std::fs::create_dir(&root).unwrap();
        let storage = dir.path().join("storage");
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                project_root: Some(root.clone()),
                storage_dir: Some(storage.clone()),
                harness: Some(crate::harness::Harness::Runner),
                experimental_bash_background: true,
                ..Default::default()
            },
        );
        ctx.update_config(|config| config.sandbox.profile.head = crate::config::SandboxMode::Off);
        let key = SessionKey::new("direct", "runner", "saved-after-deadline");
        let principal = AuthenticatedPrincipal::RouteBind {
            trust: crate::sandbox_spawn::PrincipalTrust::FirstParty,
            route_channel: 1,
            route_epoch: 1,
            project_root: root,
            harness: key.harness.clone(),
            session_id: key.session.clone(),
            principal_id: Some(key.principal.clone()),
        };
        let request = serde_json::from_value(
            json!({"id":"saved", "command":"bash", "session_id":key.session,
            "params":{"command":"sleep 20", "description":"Saved shell", "background":true}}),
        )
        .unwrap();
        let launched = crate::sandbox_spawn::with_authenticated_principal(principal, || {
            crate::commands::bash::handle(&request, &ctx)
        });
        assert!(launched.success, "{launched:?}");
        let task = launched.data["task_id"].as_str().unwrap();
        let record = ctx
            .bash_background()
            .task_json_path(task, &key.session)
            .unwrap();
        ctx.bash_background().detach();
        let (entered, waiting) = oneshot::channel();
        let (release, held) = std::sync::mpsc::channel();
        let stopping = tokio::spawn(stop_shells_before_saved(
            Arc::new(Executor::new()),
            storage,
            key,
            crate::bash_background::persistence::unix_millis(),
            tokio::time::Instant::now() + Duration::from_millis(100),
            Vec::new(),
            StopWitnesses::default(),
            move || {
                let _ = entered.send(());
                let _ = held.recv_timeout(Duration::from_secs(10));
            },
        ));
        tokio::time::timeout(Duration::from_secs(5), waiting)
            .await
            .unwrap()
            .unwrap();
        let receipt = stopping.await.unwrap();
        assert!(receipt.items.iter().any(|item| item.reason.as_deref()
            == Some("AFT could not finish checking for running tasks.")));
        assert_eq!(read_task(&record).unwrap().status, BgTaskStatus::Running);

        release.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if read_task(&record).is_ok_and(|record| record.status == BgTaskStatus::Killed) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("saved discovery and its kill continue after returning the receipt");
    }

    /// Held-task startup recovery adopts a saved shell into an already
    /// registered project registry exactly between the stop's live pass and
    /// its saved pass: the saved pass then skips the task as live. The stop
    /// must still stop it and report it.
    #[cfg(unix)]
    #[tokio::test]
    async fn stop_session_stops_saved_shell_adopted_between_its_live_and_saved_passes() {
        use crate::bash_background::persistence::read_task;
        use crate::protocol::BgTaskStatus;
        use aft_engine::test_bridge::bash_remote::BgTaskRegistryTestExt as _;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("project");
        std::fs::create_dir(&root).unwrap();
        let storage = dir.path().join("storage");
        let config = crate::config::Config {
            project_root: Some(root.clone()),
            storage_dir: Some(storage.clone()),
            harness: Some(crate::harness::Harness::Runner),
            experimental_bash_background: true,
            ..Default::default()
        };
        let previous = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            config.clone(),
        );
        previous
            .update_config(|config| config.sandbox.profile.head = crate::config::SandboxMode::Off);
        let key = SessionKey::new("direct", "runner", "adopted-mid-stop");
        let principal = AuthenticatedPrincipal::RouteBind {
            trust: crate::sandbox_spawn::PrincipalTrust::FirstParty,
            route_channel: 1,
            route_epoch: 1,
            project_root: root.clone(),
            harness: key.harness.clone(),
            session_id: key.session.clone(),
            principal_id: Some(key.principal.clone()),
        };
        let request = serde_json::from_value(
            json!({"id":"saved", "command":"bash", "session_id":key.session,
            "params":{"command":"sleep 20", "description":"Saved shell", "background":true}}),
        )
        .unwrap();
        let launched = crate::sandbox_spawn::with_authenticated_principal(principal, || {
            crate::commands::bash::handle(&request, &previous)
        });
        assert!(launched.success, "{launched:?}");
        let task = launched.data["task_id"].as_str().unwrap().to_owned();
        let record = previous
            .bash_background()
            .task_json_path(&task, &key.session)
            .unwrap();
        let task_storage = crate::bash_background::task_storage_dir(&previous);
        // The previous AFT process is gone; its command keeps running.
        previous.bash_background().detach();

        // Startup recovery has registered the project's actor but has not yet
        // adopted the saved task when the stop looks at the live registries.
        let executor = Arc::new(Executor::new());
        let project = Arc::new(crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            config,
        ));
        executor.register_actor(ProjectRootId::from_path(&root).unwrap(), project.clone());
        let adopting = project.bash_background().clone();
        let harness = read_task(&record).unwrap().harness;
        let (session, adopted_task) = (key.session.clone(), task.clone());
        let reply = stop_shells_before_saved(
            executor,
            storage,
            key.clone(),
            crate::bash_background::persistence::unix_millis(),
            tokio::time::Instant::now() + Duration::from_secs(10),
            Vec::new(),
            StopWitnesses::default(),
            move || {
                // Startup recovery adopts the task between the two passes.
                adopting
                    .recover_watch_task(
                        &task_storage,
                        &session,
                        &adopted_task,
                        Some(&root),
                        harness.as_deref(),
                    )
                    .unwrap();
                assert!(adopting.task_registration_exists(&adopted_task));
            },
        )
        .await;

        let killed = read_task(&record).unwrap().status == BgTaskStatus::Killed;
        if !killed {
            let _ = project.bash_background().kill(&task, &key.session);
        }
        let item = reply
            .items
            .iter()
            .find(|item| item.id.as_deref() == Some(task.as_str()));
        assert_eq!(
            item.map(|item| item.outcome.as_str()),
            Some(outcomes::STOPPED),
            "the stop must report the adopted task stopped: {:?}",
            reply.items
        );
        assert!(killed, "the stop left the adopted task running");
    }

    #[test]
    fn stop_session_committed_call_keeps_its_terminal_result() {
        let (_dir, root) = test_support::test_root("committed-session-stop");
        let executor = Executor::new();
        let route = super::super::route_key(8, 1);
        let cancellation = JobCancellation::new();
        assert!(cancellation.try_seal_committed());
        let active = Arc::new(StdMutex::new(HashMap::from([(
            (route, 9),
            ActiveToolCall {
                root_id: root,
                stop_key: Some(SessionKey::new("direct", "runner", "session")),
                cancellation,
                detach_policy: RouteDetachPolicy::RetainForReplay,
                tool: "write".into(),
                started_at: Instant::now(),
                request: test_support::test_request_meta(),
                answering: false,
            },
        )])));
        let (terminal, outcome) = stop_active_executor_call(&active, &executor, route, 9);
        assert_eq!(outcome, JobCancelOutcome::RunningCommitted);
        assert!(
            terminal.is_none(),
            "stop does not own the result after commit"
        );
        assert!(
            claim_active_tool_call(&active, route, 9),
            "the real result is still deliverable"
        );
    }

    #[tokio::test]
    async fn stop_session_writer_backpressure_cannot_delay_other_cancels() {
        let (_dir, root) = test_support::test_root("stop-writer-backpressure");
        let executor = Executor::with_config(crate::executor::ExecutorConfig {
            pool_size: 2,
            actor_cap: 1,
            ..Default::default()
        });
        executor.register_actor(root.clone(), test_support::test_ctx());
        let (entered, started) = oneshot::channel();
        let (release, held) = std::sync::mpsc::channel();
        let blocker = executor.submit_async(
            root.clone(),
            Lane::Mutating,
            "blocker".into(),
            Box::new(move |_| {
                let _ = entered.send(());
                let _ = held.recv();
                Response::success("blocker", json!({}))
            }),
        );
        started.await.unwrap();
        let route = super::super::route_key(8, 1);
        let key = SessionKey::new("direct", "runner", "session");
        let active = Arc::default();
        let calls: Vec<_> = (1..=2)
            .map(|corr| {
                submit_active_tool_call(
                    &executor,
                    &active,
                    route,
                    corr,
                    Some(key.clone()),
                    root.clone(),
                    Lane::Mutating,
                    format!("queued-{corr}"),
                    RouteDetachPolicy::RetainForReplay,
                    "write",
                    test_support::test_request_meta(),
                    Box::new(|_| Response::success("unexpected", json!({}))),
                )
            })
            .collect();
        let metrics = Arc::new(DispatchPathMetrics::new());
        let (writer, _replies) = mpsc::channel(1);
        assert!(writer
            .try_send(WriterFrame::plain(
                queued_call::cancelled_frame(route, 99, test_support::test_request_meta()).unwrap()
            ))
            .is_ok());
        let runs = run_scope::RunScopes::new(Arc::new(readiness::DaemonControl::new(
            writer.clone(),
            metrics.clone(),
            PROTOCOL_VERSION,
            vec![],
            Default::default(),
            200,
        )));
        let (ledger, _ledger_ready) = tool_provider::LedgerEdge::new();
        let mut batch = StopBatch::new();
        stop_calls(
            &key,
            &mut batch,
            &writer,
            &metrics,
            &HashMap::new(),
            &executor,
            &active,
            &PendingSubcResponses::default(),
            &ledger,
            &mut persistence::DatabaseWaits::default(),
            &runs,
            &mut HashMap::new(),
            &mut HashMap::new(),
            &mut HashMap::new(),
        )
        .unwrap();
        assert_eq!(writer.capacity(), 0, "nothing has drained the full writer");
        assert_eq!(
            batch.terminals.len(),
            2,
            "both cancellations won before delivery"
        );
        release.send(()).unwrap();
        blocker.await.unwrap();
        for call in calls {
            assert_eq!(call.await.unwrap().data["code"], "request_cancelled");
        }
    }

    #[test]
    fn stop_session_receipts_expire_from_first_request_without_evicting_early() {
        let requests = Requests::default();
        let key = SessionKey::new("direct", "runner", "session");
        let other = SessionKey::new("reserved:other", "runner", "session");
        let now = Instant::now();
        for id in 0..MAX_SESSION_RECEIPTS {
            assert!(matches!(
                requests.record(key.clone(), id.to_string(), now),
                Ok(Start::First(_))
            ));
        }
        let before_expiry = now + RECEIPT_RETENTION - Duration::from_secs(1);
        assert_eq!(
            requests
                .record(key.clone(), "fresh".into(), before_expiry)
                .err()
                .expect("full session cannot admit another ID")
                .code,
            "busy"
        );
        assert!(matches!(
            requests.record(key.clone(), "0".into(), before_expiry),
            Ok(Start::Replay(_))
        ));
        assert!(matches!(
            requests.record(other, "0".into(), before_expiry),
            Ok(Start::First(_))
        ));
        assert!(matches!(
            requests.record(key, "0".into(), now + RECEIPT_RETENTION),
            Ok(Start::First(_))
        ));
    }

    #[tokio::test]
    async fn stop_session_pending_duplicate_waits_for_exact_receipt() {
        let requests = Requests::default();
        let key = SessionKey::new("direct", "runner", "session");
        let now = Instant::now();
        let Start::First(first) = requests.record(key.clone(), "1".into(), now).unwrap() else {
            panic!("first request")
        };
        let Start::Replay(replay) = requests.record(key.clone(), "1".into(), now).unwrap() else {
            panic!("duplicate request")
        };
        let mut waiting = Box::pin(replay.body());
        assert!(tokio::time::timeout(Duration::from_millis(5), &mut waiting)
            .await
            .is_err());
        let bytes: ReceiptBody =
            br#"{"items":[{"kind":"shell","label":"Sleep","outcome":"stopped"}]}"#
                .as_slice()
                .into();
        first.complete(bytes.clone());
        assert_eq!(waiting.await, bytes);
        let Start::Replay(replay) = requests.record(key, "1".into(), now).unwrap() else {
            panic!("completed duplicate")
        };
        assert_eq!(replay.body().await, bytes);
    }

    #[tokio::test]
    async fn stop_session_global_bounds_keep_deduplication_when_payload_is_uncached() {
        let requests = Requests::default();
        let now = Instant::now();
        let key = SessionKey::new("direct", "runner", "original");
        let Start::First(first) = requests.record(key.clone(), "1".into(), now).unwrap() else {
            panic!("first request")
        };
        first.complete(vec![0; MAX_PROVIDER_RECEIPT_BYTES + 1].into());
        let Start::Replay(replay) = requests.record(key, "1".into(), now).unwrap() else {
            panic!("duplicate stayed reserved")
        };
        assert_eq!(replay.body().await.as_ref(), EMPTY_RECEIPT);
        for id in 1..MAX_PROVIDER_RECEIPTS {
            let other = SessionKey::new("direct", "runner", id.to_string());
            assert!(matches!(
                requests.record(other, "1".into(), now),
                Ok(Start::First(_))
            ));
        }
        let key = SessionKey::new("direct", "runner", "next");
        assert_eq!(
            requests.record(key, "1".into(), now).err().unwrap().code,
            "busy"
        );
        requests.0.lock().unwrap().expire(now + RECEIPT_RETENTION);
        assert!(requests.0.lock().unwrap().seen.is_empty());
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
