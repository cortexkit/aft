//! Request-correlated progress and internal events for runner notices.

use super::wire::{try_enqueue_writer_frame, WriterEnqueueOutcome};
use super::*;

pub(super) type PushEnvelope = (ProjectRootId, PushFrame);
pub type LossyPushEnvelope = (u64, ProjectRootId, PushFrame);

#[derive(Clone)]
pub(super) struct PushSenders {
    pub(super) lossy_tx: mpsc::Sender<LossyPushEnvelope>,
    pub(super) reliable_tx: ReliableIngress,
    pub(super) lossy_overflow: Arc<LossyOverflow>,
    pub(super) lossy_seq: Arc<AtomicU64>,
}

#[derive(Default)]
pub(super) struct ReliableIngressState {
    pub(super) overflowed: AtomicU64,
    pub(super) unrecoverable: AtomicU64,
    completions_missed: AtomicBool,
}

#[derive(Clone)]
pub(super) struct ReliableIngress {
    tx: mpsc::Sender<PushEnvelope>,
    state: Arc<ReliableIngressState>,
}

impl ReliableIngress {
    pub(super) fn channel(
        state: Arc<ReliableIngressState>,
    ) -> (Self, mpsc::Receiver<PushEnvelope>) {
        // Hold two full session batches (128 registry completion notices each),
        // shared with watch matches and warnings. Larger bursts rely on replay,
        // not a daemon-wide reservation for every root's pending notices.
        let (tx, rx) =
            mpsc::channel(2 * crate::bash_background::registry::MAX_COMPLETION_NOTICES_PER_SESSION);
        (Self { tx, state }, rx)
    }

    fn send(&self, envelope: PushEnvelope) {
        let frame = match self.tx.try_send(envelope) {
            Ok(()) => return,
            Err(mpsc::error::TrySendError::Full((_, frame))) => {
                self.state.overflowed.fetch_add(1, Ordering::Relaxed);
                frame
            }
            Err(mpsc::error::TrySendError::Closed((_, frame))) => frame,
        };
        match frame {
            PushFrame::BashCompleted(frame) if frame.ingress_missed.is_some() => {
                frame.ingress_missed.unwrap().store(true, Ordering::Release);
                self.state.completions_missed.store(true, Ordering::Release);
            }
            // The match is still recorded in the watch store.
            PushFrame::BashPatternMatch(frame) if frame.durable_pending => {}
            _ => {
                self.state.unrecoverable.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

mod completion_dedupe;
#[path = "completion_settlement.rs"]
mod completion_settlement;

#[derive(Default)]
pub(super) struct CompletionDelivery {
    pub(super) ingress: Arc<ReliableIngressState>,
    state: Arc<StdMutex<CompletionSettlements>>,
    pub(super) registries: StdMutex<HashMap<ProjectRootId, crate::bash_background::BgTaskRegistry>>,
}

#[derive(Default)]
struct CompletionSettlements {
    settling: HashSet<completion_dedupe::TaskKey>,
    settled: completion_dedupe::Tombstones,
}

impl CompletionDelivery {
    pub(super) fn push_health(&self, watches: &super::watch_delivery::WatchDelivery) -> Value {
        let mut health = watches.health();
        health["ingress_overflowed_total"] = json!(self.ingress.overflowed.load(Ordering::Relaxed));
        health["ingress_unrecoverable_total"] =
            json!(self.ingress.unrecoverable.load(Ordering::Relaxed));
        health
    }

    fn registry(&self, root: &ProjectRootId) -> Option<crate::bash_background::BgTaskRegistry> {
        self.registries.lock().unwrap().get(root).cloned()
    }

    pub(super) fn remove_registry(&self, root: &ProjectRootId) {
        self.registries.lock().unwrap().remove(root);
    }

    pub(super) fn keep_registry(
        &self,
        root: ProjectRootId,
        registry: &crate::bash_background::BgTaskRegistry,
    ) {
        self.registries
            .lock()
            .unwrap()
            .insert(root, registry.clone());
    }

    fn is_settled(&self, root: &ProjectRootId, task: &str) -> bool {
        let key = (root.clone(), task.into());
        let already = {
            let mut state = self.state.lock().unwrap();
            state.settling.contains(&key) || state.settled.contains(&key)
        };
        already || self.durably_delivered(root, task)
    }

    fn durably_delivered(&self, root: &ProjectRootId, task: &str) -> bool {
        self.registry(root)
            .and_then(|registry| registry.completion_is_delivered(task))
            .unwrap_or(false)
    }

    fn settle(
        &self,
        root: &ProjectRootId,
        owner: &crate::bash_background::TaskIdentity,
        task: &str,
    ) -> bool {
        let task_key = (root.clone(), task.to_owned());
        {
            let mut state = self.state.lock().unwrap();
            if state.settled.contains(&task_key) || !state.settling.insert(task_key.clone()) {
                return false;
            }
        }
        // Synced task-file and SQLite writes must not block route dispatch.
        let queued = self
            .registry(root)
            .ok_or_else(|| "registry is not attached".to_string())
            .and_then(|registry| {
                completion_settlement::enqueue(completion_settlement::Settlement {
                    registry,
                    task_key: task_key.clone(),
                    owner: owner.clone(),
                    state: Arc::clone(&self.state),
                })
            });
        if let Err(error) = queued {
            log::warn!("runner notice task={task}: could not queue durable settlement for {owner:?}: {error}; suppressing near-term replay");
            completion_dedupe::finished(&self.state, task_key);
            return false;
        }
        true
    }
}

pub(super) fn recover_registry_completions_after_maintenance(
    kind: MaintenanceDrainKind,
    metrics: &DispatchPathMetrics,
    registry: &crate::bash_background::BgTaskRegistry,
    routes: &HashMap<RouteChannel, RouteIdentity>,
    root: &ProjectRootId,
) {
    // Only the configure tail loads durable tasks after bind.
    if kind == MaintenanceDrainKind::ConfigureTail {
        for route in routes.values().filter(|route| &route.root == root) {
            adopt_personal_commands(registry, route);
        }
        recover_registry_completions(metrics, registry, routes, root);
    }
}

pub(super) fn adopt_personal_commands(
    registry: &crate::bash_background::BgTaskRegistry,
    route: &RouteIdentity,
) {
    if route.personal_permissions() {
        // The trusted app supplies its own unique chat ID. Another window or
        // reconnect with the same principal, harness and ID is the same chat.
        let owner = route.task_identity();
        if matches!(owner.harness.as_str(), "opencode" | "pi")
            && owner.principal.as_deref() == Some("reserved:thalamus-harness")
        {
            if let Err(error) = registry.adopt_legacy_personal_tasks(&owner) {
                tracing::warn!(%error, "Could not adopt commands from the previous AFT plugin.");
            }
        }
    }
}

/// Offer durable completions on bind and after the configure tail loads tasks.
pub(super) fn recover_registry_completions(
    metrics: &DispatchPathMetrics,
    registry: &crate::bash_background::BgTaskRegistry,
    routes: &HashMap<RouteChannel, RouteIdentity>,
    root: &ProjectRootId,
) {
    let delivery = &metrics.completion_delivery;
    delivery.keep_registry(root.clone(), registry);
    let state = Arc::downgrade(&delivery.state);
    let ack_root = root.clone();
    registry.set_completion_delivery_listener(Arc::new(move |task| {
        if let Some(state) = state.upgrade() {
            completion_dedupe::finished(&state, (ack_root.clone(), task.into()));
        }
    }));
    let identities: HashSet<_> = routes
        .values()
        .filter(|route| &route.root == root && route.trust.allows_bash_observation())
        .map(RouteIdentity::task_identity)
        .filter(super::runner_notices::is_runner)
        .collect();
    let mut retired_runner = 0;
    let mut queued_replays = 0;
    for identity in identities {
        let _scope = crate::bash_background::task_identity_scope(Some(identity.clone()));
        for completion in registry.pending_completions_for_session(&identity.session) {
            // Records without a launching identity cannot be attributed safely.
            if completion.launching_identity.as_ref() != Some(&identity) {
                continue;
            }
            if super::runner_notices::retired(&identity) {
                let task = &completion.task_id;
                if delivery.settle(root, &identity, task) {
                    retired_runner += 1;
                    log::info!("runner notice task={task} delivered-as-unsendable: thalamus-pi was retired");
                }
            } else if super::runner_notices::enqueue(registry.clone(), completion.into_push_frame())
            {
                queued_replays += 1;
            }
        }
    }
    if retired_runner > 0 || queued_replays > 0 {
        log::info!(
            "subc completion recovery: root={} retired_runner_completions={retired_runner} queued_completion_replays={queued_replays}",
            root.as_path().display()
        );
    }
}

fn frame_task_identity(frame: &PushFrame) -> Option<&crate::bash_background::TaskIdentity> {
    match frame {
        PushFrame::BashCompleted(frame) => frame.launching_identity.as_ref(),
        PushFrame::BashLongRunning(frame) => frame.launching_identity.as_ref(),
        PushFrame::BashPatternMatch(frame) => frame.launching_identity.as_ref(),
        _ => None,
    }
}

fn frame_is_reliable(frame: &PushFrame) -> bool {
    matches!(
        frame,
        PushFrame::BashCompleted(_)
            | PushFrame::BashPatternMatch(_)
            | PushFrame::ConfigureWarnings(_)
    )
}

fn completed_task_id(frame: &PushFrame) -> Option<&str> {
    match frame {
        PushFrame::BashCompleted(completed) => Some(completed.task_id.as_str()),
        _ => None,
    }
}

pub(super) fn routed_progress_job(
    route: RouteChannel,
    corr: u64,
    request_id: &str,
    job: crate::context::ExecutorJob,
) -> crate::context::ExecutorJob {
    let request_id = request_id.to_owned();
    Box::new(move |ctx| {
        let _progress =
            crate::context::progress_origin_guard(&request_id, route.channel, route.epoch, corr);
        job(ctx)
    })
}

pub(super) fn progress_sender_for_root(
    push_senders: PushSenders,
    root_id: ProjectRootId,
) -> ProgressSender {
    Arc::new(Box::new(move |frame: PushFrame| {
        if matches!(frame, PushFrame::StatusChanged(_)) {
            return;
        }
        // Producers on watchdogs and executor workers must never wait for routing.
        if frame_is_reliable(&frame) {
            push_senders.reliable_tx.send((root_id.clone(), frame));
        } else {
            enqueue_lossy_push_frame(
                &push_senders.lossy_tx,
                &push_senders.lossy_overflow,
                &push_senders.lossy_seq,
                root_id.clone(),
                frame,
            );
        }
    }))
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum LossyProgressKind {
    Stdout,
    Stderr,
}

impl From<&ProgressKind> for LossyProgressKind {
    fn from(kind: &ProgressKind) -> Self {
        match kind {
            ProgressKind::Stdout => Self::Stdout,
            ProgressKind::Stderr => Self::Stderr,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum LossyPushKey {
    Progress {
        origin: Option<crate::protocol::ProgressOrigin>,
        request_id: String,
        kind: LossyProgressKind,
    },
    BashLongRunning {
        task_id: String,
    },
}

#[derive(Debug, Default)]
pub struct LossyOverflow {
    inner: std::sync::Mutex<LossyOverflowInner>,
}

#[derive(Debug, Default)]
struct LossyOverflowInner {
    slots: Vec<LossyPushEnvelope>,
    latest: HashMap<(ProjectRootId, LossyPushKey), usize>,
}

impl LossyOverflow {
    fn push_latest(&self, order: u64, root: ProjectRootId, frame: PushFrame) {
        let Some(lossy_key) = lossy_push_key(&frame) else {
            return;
        };
        let map_key = (root.clone(), lossy_key);
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(slot) = inner.latest.get(&map_key).copied() {
            inner.slots[slot] = (order, root, frame);
        } else {
            let slot = inner.slots.len();
            inner.latest.insert(map_key, slot);
            inner.slots.push((order, root, frame));
        }
    }

    pub(super) fn drain(&self) -> Vec<LossyPushEnvelope> {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inner.latest.clear();
        std::mem::take(&mut inner.slots)
    }
}

fn lossy_push_key(frame: &PushFrame) -> Option<LossyPushKey> {
    match frame {
        PushFrame::Progress(progress) => Some(LossyPushKey::Progress {
            origin: progress.origin,
            request_id: progress.request_id.clone(),
            kind: LossyProgressKind::from(&progress.kind),
        }),
        PushFrame::BashLongRunning(long_running) => Some(LossyPushKey::BashLongRunning {
            task_id: long_running.task_id.clone(),
        }),
        PushFrame::BashCompleted(_)
        | PushFrame::BashPatternMatch(_)
        | PushFrame::ConfigureWarnings(_)
        | PushFrame::StatusChanged(_) => None,
    }
}

pub fn enqueue_lossy_push_frame(
    tx: &mpsc::Sender<LossyPushEnvelope>,
    overflow: &LossyOverflow,
    sequence: &AtomicU64,
    root: ProjectRootId,
    frame: PushFrame,
) {
    let order = sequence.fetch_add(1, Ordering::Relaxed);
    match tx.try_send((order, root, frame)) {
        Ok(()) => {}
        Err(mpsc::error::TrySendError::Full((order, root, frame))) => {
            // The bounded lossy channel protects emitters from blocking. When the
            // channel is saturated, keep the newest coalescable frame out-of-band
            // so a full channel drops stale progress, not the latest update.
            overflow.push_latest(order, root, frame);
        }
        Err(mpsc::error::TrySendError::Closed(_)) => {}
    }
}

pub fn drain_lossy_push_batch(
    rx: &mut mpsc::Receiver<LossyPushEnvelope>,
    overflow: &LossyOverflow,
) -> Vec<LossyPushEnvelope> {
    drain_lossy_push_batch_with_hook(rx, overflow, || {})
}

pub fn drain_lossy_push_batch_with_hook(
    rx: &mut mpsc::Receiver<LossyPushEnvelope>,
    overflow: &LossyOverflow,
    mut between_receives: impl FnMut(),
) -> Vec<LossyPushEnvelope> {
    let mut batch = Vec::new();
    between_receives();
    while let Ok(item) = rx.try_recv() {
        batch.push(item);
        between_receives();
    }
    // Receiving frees channel capacity while producers are still running. Read
    // overflow last so updates displaced during the drain join the same batch.
    batch.extend(overflow.drain());
    batch
}

pub(super) fn coalesce_push_batch(
    batch: Vec<(ProjectRootId, PushFrame)>,
) -> Vec<(ProjectRootId, PushFrame)> {
    let mut slots: Vec<Option<(ProjectRootId, PushFrame)>> = Vec::with_capacity(batch.len());
    let mut latest_lossy: HashMap<(ProjectRootId, LossyPushKey), usize> = HashMap::new();

    for (root, frame) in batch {
        if let Some(lossy_key) = lossy_push_key(&frame) {
            let map_key = (root.clone(), lossy_key);
            if let Some(previous_index) = latest_lossy.insert(map_key, slots.len()) {
                slots[previous_index] = None;
            }
        }
        slots.push(Some((root, frame)));
    }

    slots.into_iter().flatten().collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PushSendOutcome {
    Sent,
    Backpressure,
    PermanentFailure,
}

fn try_send_push_body(
    writer_tx: &WriterSender,
    metrics: &DispatchPathMetrics,
    channel: RouteChannel,
    corr: u64,
    body: &[u8],
) -> PushSendOutcome {
    let push_frame = match Frame::build_with_version(
        PROTOCOL_VERSION,
        FrameType::Push,
        control_flags(),
        channel.channel,
        channel.epoch,
        corr,
        body.to_vec(),
    ) {
        Ok(frame) => frame,
        Err(error) => {
            log::warn!("subc attach: failed to build Push frame: {error}");
            return PushSendOutcome::PermanentFailure;
        }
    };
    match try_enqueue_writer_frame(writer_tx, metrics, push_frame) {
        WriterEnqueueOutcome::Enqueued => PushSendOutcome::Sent,
        WriterEnqueueOutcome::Full(_) => PushSendOutcome::Backpressure,
        WriterEnqueueOutcome::Closed => {
            log::warn!("subc attach: writer closed while sending Push frame");
            PushSendOutcome::PermanentFailure
        }
    }
}

fn progress_route(
    routes: &HashMap<RouteChannel, RouteIdentity>,
    root_channels: &HashMap<ProjectRootId, HashSet<RouteChannel>>,
    root: &ProjectRootId,
    progress: &crate::protocol::ProgressFrame,
) -> Option<RouteChannel> {
    let origin = progress.origin?;
    let route = route_key(origin.channel, origin.epoch);
    (root_channels.get(root)?.contains(&route) && &routes.get(&route)?.root == root)
        .then_some(route)
}

/// Bound the complete JSON body, not just raw text: some control characters
/// require six bytes in JSON. 16 KiB leaves ample room below a client's 4 MiB egress
/// budget. Split only after latest-wins coalescing so parts of one update are
/// not coalesced away. Writer backpressure still drops parts without waiting.
const PROGRESS_BODY_MAX_BYTES: usize = 16 * 1024;

fn send_progress_chunks(
    writer_tx: &WriterSender,
    metrics: &DispatchPathMetrics,
    route: RouteChannel,
    progress: &crate::protocol::ProgressFrame,
) -> usize {
    let mut part =
        crate::protocol::ProgressFrame::new(&progress.request_id, progress.kind.clone(), "");
    let Ok(empty_body) = serde_json::to_vec(&part) else {
        return 0;
    };
    let overhead = empty_body.len();
    if overhead + 6 > PROGRESS_BODY_MAX_BYTES {
        // The request ID leaves too little room for a worst-case JSON escape.
        return 0;
    }
    let mut sent = 0;
    let mut send = |chunk: &str| {
        part.chunk.clear();
        part.chunk.push_str(chunk);
        if let Ok(body) = serde_json::to_vec(&part) {
            if try_send_push_body(
                writer_tx,
                metrics,
                route,
                progress.origin.unwrap().corr,
                &body,
            ) == PushSendOutcome::Sent
            {
                sent += 1;
            }
        }
    };
    let mut start = 0;
    let mut encoded_len = overhead;
    for (offset, ch) in progress.chunk.char_indices() {
        let len = match ch {
            '"' | '\\' | '\u{0008}' | '\u{000c}' | '\n' | '\r' | '\t' => 2,
            '\u{0000}'..='\u{001f}' => 6,
            _ => ch.len_utf8(),
        };
        if encoded_len + len > PROGRESS_BODY_MAX_BYTES {
            send(&progress.chunk[start..offset]);
            start = offset;
            encoded_len = overhead;
        }
        encoded_len += len;
    }
    send(&progress.chunk[start..]);
    sent
}

pub(super) fn process_reliable_push_frame(
    metrics: &DispatchPathMetrics,
    routes: &HashMap<RouteChannel, RouteIdentity>,
    root: ProjectRootId,
    frame: PushFrame,
) {
    if let PushFrame::ConfigureWarnings(warning) = &frame {
        let registry = metrics.completion_delivery.registry(&root);
        // Send a root-wide warning to each bound runner when no session is named.
        for route in routes.values().filter(|route| {
            route.root == root
                && super::runner_notices::runner_route(route)
                && warning
                    .session_id
                    .as_ref()
                    .is_none_or(|session| &route.session == session)
        }) {
            super::runner_notices::warning(route, &root, warning, registry.as_ref());
        }
        return;
    }
    if frame_task_identity(&frame).is_some_and(super::runner_notices::is_runner) {
        let task = completed_task_id(&frame).map(str::to_string);
        if let Some(owner) =
            frame_task_identity(&frame).filter(|owner| super::runner_notices::retired(owner))
        {
            if let Some(task) = &task {
                if metrics.completion_delivery.settle(&root, owner, task) {
                    log::info!("runner notice task={task} delivered-as-unsendable: thalamus-pi was retired");
                }
            }
            return;
        }
        if let Some(registry) = metrics.completion_delivery.registry(&root) {
            if !task
                .as_ref()
                .is_some_and(|task| metrics.completion_delivery.is_settled(&root, task))
            {
                super::runner_notices::enqueue(registry, frame);
            }
        } else {
            tracing::warn!(
                task = task.as_deref().unwrap_or("-"),
                root = %root.as_path().display(),
                "a runner notice wasn't sent because its project isn't known"
            );
        }
    }
}

pub(super) fn drain_reliable_push_turn(
    metrics: &DispatchPathMetrics,
    routes: &HashMap<RouteChannel, RouteIdentity>,
    reliable_rx: &mut mpsc::Receiver<PushEnvelope>,
    first: Option<PushEnvelope>,
) -> (usize, bool) {
    drain_reliable_batch(metrics, reliable_rx, first, |root, frame| {
        process_reliable_push_frame(metrics, routes, root, frame);
    })
}

fn drain_reliable_batch(
    metrics: &DispatchPathMetrics,
    reliable_rx: &mut mpsc::Receiver<PushEnvelope>,
    first: Option<PushEnvelope>,
    mut process: impl FnMut(ProjectRootId, PushFrame),
) -> (usize, bool) {
    let mut processed = 0;
    for (root, frame) in first
        .into_iter()
        .chain(std::iter::from_fn(|| reliable_rx.try_recv().ok()))
    {
        process(root, frame);
        processed += 1;
        if processed == RELIABLE_PUSH_DRAIN_BUDGET {
            break;
        }
    }

    let deferred = !reliable_rx.is_empty();
    if deferred {
        metrics
            .reliable_push_budget_deferrals
            .fetch_add(1, Ordering::Relaxed);
    }

    (processed, deferred)
}

pub(super) fn recover_reliable_ingress(metrics: &DispatchPathMetrics, executor: &Executor) {
    let ingress = &metrics.completion_delivery.ingress;
    if !ingress.completions_missed.swap(false, Ordering::AcqRel) {
        return;
    }
    let Some(actors) = executor.try_actor_entries() else {
        ingress.completions_missed.store(true, Ordering::Release);
        return;
    };
    let registries = actors
        .iter()
        .map(|(root, ctx)| (root, ctx.bash_background()));
    recover_ingress_completions(registries, metrics);
}

fn recover_ingress_completions<'a>(
    registries: impl IntoIterator<
        Item = (
            &'a ProjectRootId,
            &'a crate::bash_background::BgTaskRegistry,
        ),
    >,
    metrics: &DispatchPathMetrics,
) {
    let ingress = &metrics.completion_delivery.ingress;
    let mut budget = RELIABLE_PUSH_DRAIN_BUDGET;
    for (root, registry) in registries {
        let Some(pending) = registry.pending_ingress_completions(budget) else {
            ingress.completions_missed.store(true, Ordering::Release);
            continue;
        };
        budget -= pending.len();
        for completion in pending {
            let missed = Arc::clone(&completion.ingress_missed);
            let offered = if let Some(owner) = completion
                .launching_identity
                .as_ref()
                .filter(|owner| super::runner_notices::is_runner(owner))
            {
                if super::runner_notices::retired(owner) {
                    metrics
                        .completion_delivery
                        .keep_registry(root.clone(), registry);
                    metrics
                        .completion_delivery
                        .is_settled(root, &completion.task_id)
                        || metrics
                            .completion_delivery
                            .settle(root, owner, &completion.task_id)
                } else {
                    // Runner delivery can address the recorded owner without a
                    // live route. Keep the marker if its scheduler is full.
                    super::runner_notices::enqueue(registry.clone(), completion.into_push_frame())
                }
            } else {
                true
            };
            if offered {
                missed.store(false, Ordering::Release);
            } else {
                ingress.completions_missed.store(true, Ordering::Release);
            }
        }
        if budget == 0 {
            ingress.completions_missed.store(true, Ordering::Release);
            break;
        }
    }
}

pub(super) fn process_lossy_push_frame(
    writer_tx: &WriterSender,
    metrics: &DispatchPathMetrics,
    routes: &HashMap<RouteChannel, RouteIdentity>,
    root_channels: &HashMap<ProjectRootId, HashSet<RouteChannel>>,
    root: ProjectRootId,
    frame: PushFrame,
) {
    match &frame {
        PushFrame::Progress(progress) => {
            if let Some(route) = progress_route(routes, root_channels, &root, progress) {
                send_progress_chunks(writer_tx, metrics, route, progress);
            }
        }
        PushFrame::BashLongRunning(reminder) => {
            if reminder
                .launching_identity
                .as_ref()
                .is_some_and(super::runner_notices::is_runner)
            {
                if let Some(registry) = metrics.completion_delivery.registry(&root) {
                    // An inline result can publish a terminal before a queued reminder is handled.
                    if !registry.task_has_published_terminal(&reminder.task_id) {
                        super::runner_notices::enqueue(registry, frame);
                    }
                }
            }
        }
        _ => {}
    }
}

#[cfg(test)]
pub(super) fn process_lossy_push_batch(
    writer_tx: &WriterSender,
    metrics: &DispatchPathMetrics,
    routes: &HashMap<RouteChannel, RouteIdentity>,
    root_channels: &HashMap<ProjectRootId, HashSet<RouteChannel>>,
    batch: Vec<PushEnvelope>,
) {
    for (root, frame) in coalesce_push_batch(batch) {
        process_lossy_push_frame(writer_tx, metrics, routes, root_channels, root, frame);
    }
}

pub fn process_lossy_push_envelope_batch(
    writer_tx: &WriterSender,
    metrics: &DispatchPathMetrics,
    routes: &HashMap<RouteChannel, RouteIdentity>,
    root_channels: &HashMap<ProjectRootId, HashSet<RouteChannel>>,
    mut batch: Vec<LossyPushEnvelope>,
) {
    batch.sort_by_key(|(order, _, _)| *order);
    for (root, frame) in coalesce_push_batch(
        batch
            .into_iter()
            .map(|(_, root, frame)| (root, frame))
            .collect(),
    ) {
        process_lossy_push_frame(writer_tx, metrics, routes, root_channels, root, frame);
    }
}

#[cfg(all(test, unix))]
#[path = "runner_head_background_tests.rs"]
mod runner_head_background_tests;

#[cfg(all(test, unix))]
#[path = "codemode_worker_task_tests.rs"]
mod codemode_worker_task_tests;

#[cfg(test)]
#[path = "completion_recovery_tests.rs"]
mod completion_recovery_tests;

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use super::*;

    /// Delay command exit until its background-launch reply has been received.
    /// A terminal launch reply includes command output and acknowledges the task,
    /// leaving no pending completion notice for these tests to send.
    pub(super) struct BackgroundCompletionGate(PathBuf);

    impl BackgroundCompletionGate {
        pub(super) fn new(root: &Path) -> Self {
            Self(root.join("background-completion-release"))
        }

        pub(super) fn command(&self, output: &str) -> String {
            let release = self.0.to_string_lossy();
            #[cfg(windows)]
            let release = release.replace('\\', "/");
            let release = release.replace('\'', "'\\''");
            let output = output.replace('\'', "'\\''");
            format!("while [ ! -f '{release}' ]; do sleep 0.05; done; printf '%s\\n' '{output}'")
        }

        pub(super) fn release(&self) {
            std::fs::write(&self.0, b"release").unwrap();
        }
    }

    impl Drop for BackgroundCompletionGate {
        fn drop(&mut self) {
            let _ = std::fs::write(&self.0, b"release");
        }
    }

    pub(super) fn caller_route(
        root: &ProjectRootId,
        principal: &str,
        harness: &str,
    ) -> RouteIdentity {
        let mut route =
            route_identity_with_harness(root, "moved-session", BindTrust::FirstParty, harness);
        let data = Arc::get_mut(&mut route.0).unwrap();
        if let AuthenticatedPrincipal::RouteBind {
            principal_id,
            harness: bound_harness,
            ..
        } = &mut data.spawn_principal
        {
            *principal_id = Some(principal.to_string());
            *bound_harness = harness.to_string();
        }
        route
    }

    #[tokio::test]
    async fn codemode_background_task_records_head_identity_and_completes_to_head() {
        use crate::bash_background::{persistence, TaskIdentity};
        use subc_protocol::call_mode::CallMode;

        let (_root_dir, root) = test_root("codemode-background-owner");
        let completion_gate = BackgroundCompletionGate::new(root.as_path());
        let storage = tempfile::tempdir().unwrap();
        let storage_root = storage.path().join("opencode");
        let mut head = caller_route(&root, "reserved:thalamus-harness", "opencode");
        let mut run = caller_route(&root, "reserved:prefrontal-core", "runner");
        for (route, session) in [(&mut head, "head-session"), (&mut run, "run-session")] {
            let data = Arc::get_mut(&mut route.0).unwrap();
            data.session = session.into();
            if let AuthenticatedPrincipal::RouteBind { session_id, .. } = &mut data.spawn_principal
            {
                *session_id = session.into();
            }
        }
        Arc::get_mut(&mut head.0).unwrap().scope = Some(
            serde_json::from_value(json!({
                "owner":{"kind":"reserved","module_id":"prefrontal-core"},
                "ref":"head-a", "scope_epoch":3, "kind":"head", "owner_authorized":true,
                "attributes":{"agent_id":"agent-a"},
            }))
            .unwrap(),
        );
        let run_data = Arc::get_mut(&mut run.0).unwrap();
        run_data.call_mode = CallMode::Codemode;
        run_data.held_reply = true;
        run_data.tool_result_body = true;
        run_data.scope = Some(serde_json::from_value(json!({
            "owner":{"kind":"reserved","module_id":"prefrontal-core"},
            "ref":"run-scope", "scope_epoch":1, "kind":"ephemeral", "owner_authorized":true,
            "attributes":{"agent_id":"agent-a","run_id":"run-1"},
            "parent":{"owner":{"kind":"reserved","module_id":"prefrontal-core"},"ref":"head-a","scope_epoch":3},
            "parent_state":"linked",
        })).unwrap());
        let routes = HashMap::from([
            (route_key(1, 1), head.clone()),
            (route_key(9, 1), run.clone()),
        ]);
        let body = json!({"name":"bash","preset":"head","arguments":{
            "command":"echo codemode-head-complete", "background":true,
        }});
        let effective = match codemode::admit(&routes, route_key(9, 1), Some(&body), |_| {
            Some(Ok(codemode::EffectiveSavedPolicy::default()))
        }) {
            codemode::Admission::Owner(identity) => identity,
            codemode::Admission::Refused(error) => {
                panic!("code-mode call refused: {} {:?}", error.code, error.detail)
            }
            _ => panic!("code-mode call must resolve its owner"),
        };
        let expected = TaskIdentity {
            principal: Some("reserved:thalamus-harness".into()),
            harness: "opencode".into(),
            session: "head-session".into(),
        };
        assert_eq!(head.task_identity(), expected);
        assert_ne!(run.task_identity(), expected);
        assert_eq!(effective.spawn_principal, head.spawn_principal);

        let (notice_tx, mut notice_rx) = mpsc::unbounded_channel();
        let sender: ProgressSender = Arc::new(Box::new(move |frame| {
            let _ = notice_tx.send(frame);
        }) as Box<dyn Fn(PushFrame) + Send + Sync>);
        let ctx = test_ctx();
        ctx.update_config(|config| {
            config.project_root = Some(root.as_path().into());
            config.storage_dir = Some(storage.path().into());
            config.experimental_bash_background = true;
            // The launch answers when this window ends, because the command runs on.
            config.foreground_wait_window_ms = 1_000;
        });
        ctx.set_progress_sender(Some(sender));
        let executor = Arc::new(Executor::new());
        assert!(executor.register_actor(root.clone(), ctx.clone()));
        let (done_tx, mut done_rx) = mpsc::channel(4);
        let (touch_tx, _touch_rx) = mpsc::channel(4);
        {
            let _identity =
                secret_consent::SecretIdentityGuard::install_optional(Some(effective.clone()));
            bash::submit_deferred_bash(
                false,
                &executor,
                &done_tx,
                &touch_tx,
                &Arc::new(DispatchPathMetrics::new()),
                |request, ctx| crate::commands::bash::handle(&request, ctx),
                root.clone(),
                root.as_path().into(),
                effective.session.clone(),
                "codemode-background".into(),
                route_key(9, 1),
                1,
                control_flags(),
                PROTOCOL_VERSION,
                json!({"command":completion_gate.command("codemode-head-complete"),"background":true,"compressed":false,"timeout":60_000}),
                crate::subc_format::FormatContext::default(),
                bash::BashWaitCancel {
                    keepalive: None,
                    speech_seed: None,
                    run_scope: None,
                    scope: effective.scope.clone(),
                    late_results: true,
                    ledger_carrier: Some("reserved:prefrontal-core".into()),
                    connection: PersistentCancelSignal::new(),
                    route: PersistentCancelSignal::new(),
                    drain: drain::ModuleDrainWindow::default(),
                },
                BindTrust::FirstParty,
                effective.spawn_principal.clone(),
                None,
                Some("codemode-background".into()),
                None,
                None,
                None,
                false,
                false,
                false,
                true,
                remote_policy::RemoteSource::None,
                Instant::now(),
            );
        }
        // Both waits below return as soon as their frame arrives. The 30 s
        // bounds are for loaded Windows CI runners, where spawning the shell
        // and its completion frame has taken over 10 s.
        let done = tokio::time::timeout(Duration::from_secs(30), done_rx.recv())
            .await
            .unwrap()
            .unwrap();
        let response = done.response_for_test();
        assert!(response.success, "{response:?}");
        assert_eq!(response.data["status"], "running", "{response:?}");
        assert!(
            response.data.get("output_preview").is_none(),
            "launch guidance must not consume terminal output: {response:?}"
        );
        let task_id = response.data["task_id"]
            .as_str()
            .expect("background task id")
            .to_string();
        let capture = super::super::runner_notices::test_endpoint::capture(&task_id, false);
        completion_gate.release();
        let completion = loop {
            let frame = tokio::time::timeout(Duration::from_secs(30), notice_rx.recv())
                .await
                .unwrap()
                .expect("background completion");
            if matches!(&frame, PushFrame::BashCompleted(frame) if frame.task_id == task_id) {
                break frame;
            }
        };
        let task = persistence::resolve_task_layout(
            &persistence::session_tasks_dir(&storage_root, "head-session"),
            &task_id,
        )
        .unwrap();
        let metadata = persistence::read_task_at(&task).unwrap();
        assert!(
            !metadata.completion_delivered,
            "background launch must leave completion pending: {response:?}"
        );
        assert_eq!(metadata.launching_identity, Some(expected));
        assert_eq!(metadata.session_id, "head-session");
        // The task belongs to the head the program ran for, under the head's
        // own scope, so the end of the program's short-lived run scope does
        // not end it.
        assert_eq!(metadata.scope, head.scope);
        assert_ne!(metadata.scope, run.scope);
        assert_eq!(
            metadata.call_key.unwrap().requester,
            "reserved:prefrontal-core"
        );

        let notice_metadata = ctx
            .bash_background()
            .notice_metadata(&task_id)
            .expect("notice task must remain registered");
        assert!(
            !notice_metadata.completion_delivered,
            "completion must remain pending until runner notice delivery"
        );
        let metrics = DispatchPathMetrics::new();
        metrics
            .completion_delivery
            .keep_registry(root.clone(), ctx.bash_background());
        process_reliable_push_frame(&metrics, &routes, root, completion);
        let notice = capture
            .receiver
            .recv_timeout(Duration::from_secs(30))
            .unwrap();
        assert_eq!(notice.session, "head-session");
        assert_eq!(
            notice.request["params"]["send_id"],
            format!("aft:bash:{task_id}")
        );
        ctx.bash_background().shutdown();
    }

    const TEST_PROGRESS_BODY_LIMIT: usize = 16 * 1024;

    fn originated_progress(chunk: &str) -> PushFrame {
        let ctx = AppContext::from_app(crate::test_app(), Config::default());
        let (tx, rx) = std::sync::mpsc::channel();
        ctx.set_progress_sender(Some(Arc::new(Box::new(move |frame| {
            tx.send(frame).unwrap();
        }))));
        let (handle_tx, handle_rx) = std::sync::mpsc::channel();
        let job = routed_progress_job(
            route_key(1, 7),
            44,
            "request-a",
            Box::new(move |ctx| {
                handle_tx
                    .send(ctx.progress_sender_handle().unwrap())
                    .unwrap();
                Response::success("request-a", json!({}))
            }),
        );
        job(&ctx);
        let handle = handle_rx.recv().unwrap();
        let frame = progress_frame("request-a", ProgressKind::Stdout, chunk);
        std::thread::spawn(move || handle(frame)).join().unwrap();
        rx.recv().unwrap()
    }

    fn progress_chunk(frame: &PushFrame) -> Option<&str> {
        match frame {
            PushFrame::Progress(progress) => Some(&progress.chunk),
            _ => None,
        }
    }

    use super::super::route_test_fixtures::progress_routes;

    #[test]
    fn progress_routing_only_origin_receives_output() {
        let (_dir, root) = test_root("subc-progress-origin");
        let (routes, roots) = progress_routes(&root, 2);
        let (tx, mut rx) = mpsc::channel(8);
        process_lossy_push_frame(
            &tx,
            &DispatchPathMetrics::new(),
            &routes,
            &roots,
            root,
            originated_progress("private output"),
        );
        let frame = rx.try_recv().unwrap();
        assert_eq!(frame.header.channel, 1);
        assert_eq!(frame.header.epoch, 7);
        assert_eq!(
            frame.header.corr, 44,
            "subc-client correlates progress with the pending request"
        );
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn progress_routing_caps_frames_without_losing_bytes() {
        let (_dir, root) = test_root("subc-progress-cap");
        let (routes, roots) = progress_routes(&root, 1);
        let (tx, mut rx) = mpsc::channel(128);
        // Include six-byte JSON escapes and multibyte UTF-8 boundary crossings.
        let chunk = "abc\u{0000}\n\"\\🦀".repeat(10_000);
        process_lossy_push_batch(
            &tx,
            &DispatchPathMetrics::new(),
            &routes,
            &roots,
            vec![(root, originated_progress(&chunk))],
        );
        let mut received = String::new();
        let mut frames = 0;
        while let Ok(frame) = rx.try_recv() {
            assert!(
                frame.body().len() <= TEST_PROGRESS_BODY_LIMIT,
                "progress body {} exceeds 16 KiB",
                frame.body().len()
            );
            let body: Value = serde_json::from_slice(frame.body()).unwrap();
            assert_eq!(body["request_id"], "request-a");
            assert_eq!(body["kind"], "stdout");
            assert!(body.get("origin").is_none());
            received.push_str(body["chunk"].as_str().unwrap());
            frames += 1;
        }
        assert!(frames > 1);
        assert_eq!(received, chunk);
    }

    #[test]
    fn progress_routing_fifty_routes_write_one_copy() {
        let (_dir, root) = test_root("subc-progress-fifty");
        let (routes, roots) = progress_routes(&root, 50);
        let (tx, mut rx) = mpsc::channel(256);
        let chunk = "x".repeat(98_068);
        process_lossy_push_batch(
            &tx,
            &DispatchPathMetrics::new(),
            &routes,
            &roots,
            vec![(root, originated_progress(&chunk))],
        );
        let mut output_bytes = 0;
        let mut wire_body_bytes = 0;
        let mut frames = 0;
        while let Ok(frame) = rx.try_recv() {
            let body: Value = serde_json::from_slice(frame.body()).unwrap();
            assert_eq!(frame.header.channel, 1);
            output_bytes += body["chunk"].as_str().unwrap().len();
            wire_body_bytes += frame.body().len();
            frames += 1;
        }
        assert_eq!(
            output_bytes,
            chunk.len(),
            "one command must write only its own bytes"
        );
        assert!(wire_body_bytes <= chunk.len() + frames * 128);
    }

    #[test]
    fn progress_routing_drops_unscoped_detached_and_reused_channel() {
        let (_dir, root) = test_root("subc-progress-gone");
        let (mut routes, mut roots) = progress_routes(&root, 2);
        let (tx, mut rx) = mpsc::channel(8);
        let metrics = DispatchPathMetrics::new();
        let unscoped = progress_frame("request-a", ProgressKind::Stdout, "unscoped");
        process_lossy_push_frame(&tx, &metrics, &routes, &roots, root.clone(), unscoped);
        assert!(
            rx.try_recv().is_err(),
            "unscoped progress stays off the wire"
        );
        routes.remove(&route_key(1, 7));
        process_lossy_push_frame(
            &tx,
            &metrics,
            &routes,
            &roots,
            root.clone(),
            originated_progress("gone"),
        );
        assert!(
            rx.try_recv().is_err(),
            "detached progress stays off the wire"
        );
        routes.insert(route_key(1, 8), route_identity(&root, "same-session"));
        roots.get_mut(&root).unwrap().insert(route_key(1, 8));
        process_lossy_push_frame(
            &tx,
            &metrics,
            &routes,
            &roots,
            root,
            originated_progress("old epoch"),
        );
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn progress_routing_coalesces_latest_per_route_and_request() {
        let (_dir, root) = test_root("subc-progress-route-keys");
        let a = originated_progress("old a");
        let mut b = originated_progress("b");
        if let PushFrame::Progress(progress) = &mut b {
            progress.origin.as_mut().unwrap().channel = 2;
        }
        let batch = coalesce_push_batch(vec![
            (root.clone(), a),
            (root.clone(), b),
            (root, originated_progress("new a")),
        ]);
        let chunks: Vec<_> = batch
            .iter()
            .map(|(_, frame)| match frame {
                PushFrame::Progress(progress) => progress.chunk.as_str(),
                _ => panic!("expected progress"),
            })
            .collect();
        assert_eq!(chunks, ["b", "new a"]);
    }

    #[test]
    fn internal_events_use_their_expected_ingress_lanes() {
        for frame in [
            completion_frame("done"),
            PushFrame::BashPatternMatch(crate::protocol::BashPatternMatchFrame::task_exit(
                "done", "session", "exited", "exited",
            )),
            PushFrame::ConfigureWarnings(crate::protocol::ConfigureWarningsFrame::new(
                "root",
                vec![],
            )),
        ] {
            assert!(frame_is_reliable(&frame), "{frame:?}");
        }
        for frame in [
            long_running_frame("running", 42),
            progress_frame("request-1", ProgressKind::Stdout, "chunk"),
        ] {
            assert!(!frame_is_reliable(&frame), "{frame:?}");
        }
    }

    #[test]
    fn reliable_push_drain_budget_defers_without_reordering() {
        let (_dir, root) = test_root("reliable-budget-root");
        let owner = caller_route(&root, "reserved:thalamus-harness", "opencode2").task_identity();
        let metrics = DispatchPathMetrics::new();
        let (ingress, mut receiver) =
            ReliableIngress::channel(metrics.completion_delivery.ingress.clone());
        let total = RELIABLE_PUSH_DRAIN_BUDGET + 3;
        for index in 0..total {
            let PushFrame::BashCompleted(mut completion) =
                completion_frame(&format!("budget-{index}"))
            else {
                unreachable!()
            };
            completion.launching_identity = Some(owner.clone());
            ingress.send((root.clone(), PushFrame::BashCompleted(completion)));
        }
        let mut delivered = Vec::new();
        let first = receiver.try_recv().unwrap();
        let (processed, deferred) =
            drain_reliable_batch(&metrics, &mut receiver, Some(first), |seen_root, frame| {
                assert_eq!(seen_root, root);
                assert_eq!(frame_task_identity(&frame), Some(&owner));
                delivered.push(completed_task_id(&frame).unwrap().to_string());
            });
        assert_eq!(processed, RELIABLE_PUSH_DRAIN_BUDGET);
        assert!(deferred);
        assert_eq!(
            metrics
                .reliable_push_budget_deferrals
                .load(Ordering::Relaxed),
            1
        );
        assert_eq!(
            delivered,
            (0..RELIABLE_PUSH_DRAIN_BUDGET)
                .map(|index| format!("budget-{index}"))
                .collect::<Vec<_>>()
        );

        let next = receiver.try_recv().unwrap();
        let mut tail = Vec::new();
        assert_eq!(
            drain_reliable_batch(&metrics, &mut receiver, Some(next), |_, frame| {
                tail.push(completed_task_id(&frame).unwrap().to_string());
            }),
            (3, false)
        );
        assert_eq!(
            tail,
            (RELIABLE_PUSH_DRAIN_BUDGET..total)
                .map(|index| format!("budget-{index}"))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn coalesce_push_batch_collapses_lossy_and_preserves_reliable_fifo() {
        let (_root_dir, root) = test_root("subc-coalesce-root");
        let (_other_dir, other_root) = test_root("subc-coalesce-other");

        let output = coalesce_push_batch(vec![
            (root.clone(), originated_progress("old")),
            (root.clone(), completion_frame("task-1")),
            (root.clone(), originated_progress("latest")),
            (root.clone(), completion_frame("task-2")),
            (root.clone(), long_running_frame("long-task", 100)),
            (root.clone(), long_running_frame("long-task", 200)),
            (other_root.clone(), originated_progress("other")),
        ]);

        let completion_tasks: Vec<_> = output
            .iter()
            .filter_map(|(_, frame)| completion_task(frame))
            .collect();
        assert_eq!(completion_tasks, vec!["task-1", "task-2"]);

        let root_progress: Vec<_> = output
            .iter()
            .filter(|(output_root, _)| output_root == &root)
            .filter_map(|(_, frame)| progress_chunk(frame))
            .collect();
        assert_eq!(root_progress, vec!["latest"]);

        let other_progress: Vec<_> = output
            .iter()
            .filter(|(output_root, _)| output_root == &other_root)
            .filter_map(|(_, frame)| progress_chunk(frame))
            .collect();
        assert_eq!(other_progress, vec!["other"]);

        let long_running_elapsed: Vec<_> = output
            .iter()
            .filter_map(|(_, frame)| match frame {
                PushFrame::BashLongRunning(long_running) => Some(long_running.elapsed_ms),
                _ => None,
            })
            .collect();
        assert_eq!(long_running_elapsed, vec![200]);
    }

    #[test]
    fn coalesce_push_batch_keeps_progress_stream_keys_separate() {
        let (_root_dir, root) = test_root("subc-progress-coalesce-root");

        let output = coalesce_push_batch(vec![
            (
                root.clone(),
                progress_frame("request-1", ProgressKind::Stdout, "old stdout"),
            ),
            (
                root.clone(),
                progress_frame("request-1", ProgressKind::Stderr, "stderr"),
            ),
            (
                root.clone(),
                progress_frame("request-2", ProgressKind::Stdout, "other stdout"),
            ),
            (
                root.clone(),
                progress_frame("request-1", ProgressKind::Stdout, "new stdout"),
            ),
        ]);

        let progress: Vec<_> = output
            .iter()
            .filter_map(|(_, frame)| match frame {
                PushFrame::Progress(progress) => Some((
                    progress.request_id.as_str(),
                    match progress.kind {
                        ProgressKind::Stdout => "stdout",
                        ProgressKind::Stderr => "stderr",
                    },
                    progress.chunk.as_str(),
                )),
                _ => None,
            })
            .collect();

        assert_eq!(
            progress,
            vec![
                ("request-1", "stderr", "stderr"),
                ("request-2", "stdout", "other stdout"),
                ("request-1", "stdout", "new stdout"),
            ]
        );
    }

    #[test]
    fn lossy_overflow_coalesces_after_saturated_channel_backlog() {
        let (_root_dir, root) = test_root("subc-lossy-overflow-root");
        let (lossy_tx, mut lossy_rx) = mpsc::channel::<LossyPushEnvelope>(1);
        let lossy_overflow = LossyOverflow::default();
        let lossy_seq = AtomicU64::new(0);

        enqueue_lossy_push_frame(
            &lossy_tx,
            &lossy_overflow,
            &lossy_seq,
            root.clone(),
            originated_progress("first"),
        );
        enqueue_lossy_push_frame(
            &lossy_tx,
            &lossy_overflow,
            &lossy_seq,
            root.clone(),
            originated_progress("overflow"),
        );
        enqueue_lossy_push_frame(
            &lossy_tx,
            &lossy_overflow,
            &lossy_seq,
            root.clone(),
            originated_progress("latest"),
        );

        let mut batch = vec![lossy_rx.try_recv().expect("first lossy frame queued")];
        batch.extend(lossy_overflow.drain());
        batch.sort_by_key(|(order, _, _)| *order);
        let coalesced = coalesce_push_batch(
            batch
                .into_iter()
                .map(|(_, root, frame)| (root, frame))
                .collect(),
        );
        let progress: Vec<_> = coalesced
            .iter()
            .filter_map(|(_, frame)| progress_chunk(frame))
            .collect();

        assert_eq!(progress, vec!["latest"]);
    }

    #[test]
    fn progress_sender_keeps_reliable_off_saturated_lossy_funnel_without_blocking() {
        let (_root_dir, root) = test_root("subc-push-full-root");
        let (lossy_tx, mut lossy_rx) = mpsc::channel::<LossyPushEnvelope>(1);
        let lossy_overflow = Arc::new(LossyOverflow::default());
        let (reliable_tx, mut reliable_rx) = ReliableIngress::channel(Arc::default());
        let sender = progress_sender_for_root(
            PushSenders {
                lossy_tx,
                reliable_tx,
                lossy_overflow: Arc::clone(&lossy_overflow),
                lossy_seq: Arc::new(AtomicU64::new(0)),
            },
            root.clone(),
        );

        let (returned_tx, returned_rx) = std::sync::mpsc::channel();
        let producer = std::thread::spawn(move || {
            sender(originated_progress("queued"));
            sender(originated_progress("overflow"));
            sender(completion_frame("reliable-after-lossy-full"));
            returned_tx.send(()).expect("announce sender returned");
        });
        // Neither receiver is drained until the producer returns. A blocking
        // send cannot satisfy this ordering, regardless of scheduler latency.
        returned_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("sender returned with saturated lossy queue still undrained");
        producer.join().expect("push producer");

        let (_, received_root, received_frame) =
            lossy_rx.try_recv().expect("first lossy frame queued");
        assert_eq!(received_root, root);
        assert_eq!(progress_chunk(&received_frame), Some("queued"));
        assert!(
            lossy_rx.try_recv().is_err(),
            "full lossy channel should keep later frames in overflow"
        );
        let overflow_batch = lossy_overflow.drain();
        assert_eq!(overflow_batch.len(), 1);
        assert_eq!(overflow_batch[0].1, root);
        assert_eq!(progress_chunk(&overflow_batch[0].2), Some("overflow"));

        let (reliable_root, reliable_frame) = reliable_rx
            .try_recv()
            .expect("reliable frame bypasses lossy backpressure");
        assert_eq!(reliable_root, root);
        assert_eq!(
            completion_task(&reliable_frame),
            Some("reliable-after-lossy-full")
        );
        assert!(reliable_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn progress_pressure_preserves_reliable_tool_replies() {
        let (_dir, root) = test_root("progress-full-writer");
        let (routes, roots) = progress_routes(&root, 2);
        let (writer, mut rx) = mpsc::channel::<WriterFrame>(2);
        let metrics = Arc::new(DispatchPathMetrics::new());
        let terminal = |corr| {
            Frame::build(
                FrameType::Response,
                control_flags(),
                1,
                7,
                corr,
                b"{}".to_vec(),
            )
            .unwrap()
        };
        send_reliable_writer_frame(&writer, &metrics, terminal(20), "tool response")
            .await
            .unwrap();
        let large = originated_progress(&"x".repeat(64 * 1024));
        process_lossy_push_frame(&writer, &metrics, &routes, &roots, root, large);
        assert_eq!(writer.capacity(), 0);

        let send = {
            let metrics = Arc::clone(&metrics);
            let reply = terminal(21);
            tokio::spawn(async move {
                send_reliable_writer_frame(&writer, &metrics, reply, "tool response").await
            })
        };
        tokio::task::yield_now().await;
        assert!(
            !send.is_finished(),
            "the terminal must wait for writer capacity"
        );
        let first = rx.try_recv().unwrap();
        assert_eq!(
            (first.header.ty, first.header.corr),
            (FrameType::Response, 20)
        );
        assert_eq!(rx.try_recv().unwrap().header.ty, FrameType::Push);
        tokio::time::timeout(Duration::from_secs(30), send)
            .await
            .expect("terminal did not resume after writer capacity opened")
            .expect("terminal sender panicked")
            .expect("terminal writer closed");
        let last = rx.try_recv().expect("second tool response");
        assert_eq!(
            (
                last.header.ty,
                last.header.channel,
                last.header.epoch,
                last.header.corr
            ),
            (FrameType::Response, 1, 7, 21)
        );
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn stale_runon_reminder_is_not_dispatched_after_inline_result() {
        use aft_engine::test_bridge::bash_remote::{
            bash_background::registry::forbid_task_state_locks_for_test,
            remote_support::{launch, registry, remote_worker_exited, start_with_launch},
            remote_wire::{daemon, Script},
        };

        let server = daemon(Script::GatedStages { position: 1 }, "exec-remote/v1").await;
        let (dir, root) = test_root("inline-runon-result");
        let registry = registry();
        let mut launch = launch(server.connection().clone());
        launch.explicit_runon = true;
        let owner = crate::bash_background::TaskIdentity {
            principal: Some("reserved:thalamus-harness".into()),
            harness: "opencode2".into(),
            session: "session".into(),
        };
        let id = {
            let _scope = crate::bash_background::task_identity_scope(Some(owner.clone()));
            start_with_launch(
                &registry,
                dir.path(),
                launch,
                crate::bash_background::HardKill::After(Duration::from_secs(30)),
            )
        };
        server.wait_for_requests("exec.run", 1).await;
        let capture = super::super::runner_notices::test_endpoint::capture(&id, false);
        let (tx, mut rx) = mpsc::channel(8);
        let metrics = DispatchPathMetrics::new();
        metrics
            .completion_delivery
            .keep_registry(root.clone(), &registry);
        let deliver = |elapsed| {
            let PushFrame::BashLongRunning(mut frame) =
                long_running_frame_with_session(&id, "session", elapsed)
            else {
                unreachable!()
            };
            frame.launching_identity = Some(owner.clone());
            let _no_task_state = forbid_task_state_locks_for_test();
            process_lossy_push_frame(
                &tx,
                &metrics,
                &HashMap::new(),
                &HashMap::new(),
                root.clone(),
                PushFrame::BashLongRunning(frame),
            );
        };
        deliver(600_000);
        let reminder = capture
            .receiver
            .recv_timeout(Duration::from_secs(30))
            .expect("running task reminder");
        assert_eq!(
            reminder.request["params"]["send_id"],
            format!("aft:bash-reminder:{id}:600000")
        );

        server.output_gate().notify_one();
        server.completion_gate().notify_one();
        remote_worker_exited(&id).await;
        let result = registry.status(&id, "session", None, None, 8192).unwrap();
        assert!(result.info.status.is_terminal());
        assert_eq!(result.exit_code, Some(0));
        assert!(result.output_preview.contains("started"));
        // The registry has a terminal even if no completion event reached the frame loop.
        deliver(1_200_000);
        assert!(
            capture
                .receiver
                .recv_timeout(Duration::from_millis(250))
                .is_err(),
            "dispatch sent a queued reminder after the inline result"
        );
        assert!(rx.try_recv().is_err());
    }
}
