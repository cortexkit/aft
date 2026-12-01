//! Push-frame classification, fan-out, buffering, replay, and background wake plumbing.

use super::wire::{
    send_reliable_writer_frame, try_enqueue_shared_push_frame, try_enqueue_writer_frame,
    WriterEnqueueOutcome,
};
use super::*;

#[derive(Clone, Copy, Debug)]
pub(super) struct BgWakeState {
    pub(super) next_nudge_at: Instant,
    pub(super) nudges_sent: u32,
}

impl BgWakeState {
    pub(super) fn armed(now: Instant) -> Self {
        Self {
            next_nudge_at: now,
            nudges_sent: 0,
        }
    }
}

pub(super) type BgWakePending = HashMap<RouteChannel, BgWakeState>;

// Retain all observing routes so each wake uses its own subscription correlation.
pub(super) type BgSubsBySession =
    HashMap<(ProjectRootId, crate::bash_background::TaskIdentity), HashSet<RouteChannel>>;

#[derive(Default)]
pub(super) struct ReliableIngressState {
    pub(super) overflowed: AtomicU64,
    pub(super) unrecoverable: AtomicU64,
    completions_missed: AtomicBool,
    watches_missed: AtomicBool,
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
            PushFrame::BashPatternMatch(frame) if frame.durable_pending => {
                self.state.watches_missed.store(true, Ordering::Release);
            }
            _ => {
                self.state.unrecoverable.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct ReplayKey {
    pub(super) root: ProjectRootId,
    pub(super) principal: Option<String>,
    pub(super) harness: String,
    pub(super) session: String,
}

impl ReplayKey {
    pub(super) fn from_identity(identity: &RouteIdentity) -> Self {
        Self {
            root: identity.root.clone(),
            principal: identity.task_identity().principal,
            harness: identity.harness.clone(),
            session: identity.session.clone(),
        }
    }
}

mod completion_dedupe;
#[path = "completion_settlement.rs"]
mod completion_settlement;

type UnackedCompletions =
    Arc<std::sync::Mutex<HashMap<ProjectRootId, HashMap<String, HashSet<String>>>>>;

/// Plugin offers remain eligible until acknowledged. Runner sessions use
/// session.send instead; durable plugin delivery writes run off-thread.
#[derive(Default)]
pub(super) struct CompletionDelivery {
    pub(super) ingress: Arc<ReliableIngressState>,
    state: Arc<std::sync::Mutex<CompletionOffers>>,
    pub(super) registries:
        std::sync::Mutex<HashMap<ProjectRootId, crate::bash_background::BgTaskRegistry>>,
    unacked: UnackedCompletions,
    #[cfg(test)]
    settlement_gate: std::sync::Mutex<Option<completion_settlement::TestGate>>,
    buffered: AtomicU64,
    dropped: AtomicU64,
}

#[derive(Debug, Default)]
struct CompletionOffers {
    admitted: HashSet<(ProjectRootId, String)>,
    settling: HashSet<completion_dedupe::TaskKey>,
    settled: completion_dedupe::Tombstones,
    recipients: HashMap<(ProjectRootId, String), HashSet<RouteChannel>>,
    retry_copies: HashMap<(ProjectRootId, String), usize>,
}

impl std::fmt::Debug for CompletionDelivery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CompletionDelivery")
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}

fn caller_acknowledges_completions(principal: Option<&str>) -> bool {
    !principal.is_some_and(|principal| principal.starts_with("reserved:"))
}

enum CompletionSend {
    Send,
    Hold,
    Settled,
}

impl CompletionDelivery {
    pub(super) fn push_health(&self, watches: &super::watch_delivery::WatchDelivery) -> Value {
        let mut health = watches.health();
        health["completions"] = self.health();
        health["ingress_overflowed_total"] = json!(self.ingress.overflowed.load(Ordering::Relaxed));
        health["ingress_unrecoverable_total"] =
            json!(self.ingress.unrecoverable.load(Ordering::Relaxed));
        health
    }

    fn admit(&self, root: &ProjectRootId, task: &str) -> bool {
        if self.durably_delivered(root, task) {
            return false;
        }
        let key = (root.clone(), task.into());
        let mut state = self.state.lock().unwrap();
        !state.settling.contains(&key)
            && !state.settled.contains(&key)
            && state.admitted.insert(key)
    }

    fn forget(&self, root: &ProjectRootId, task: &str) {
        let mut state = self.state.lock().unwrap();
        let key = (root.clone(), task.into());
        // A failed copy must not re-offer to another route while a successful
        // recipient is still open. Its durable record still awaits an ack.
        if !state.recipients.contains_key(&key) && !state.retry_copies.contains_key(&key) {
            state.admitted.remove(&key);
        }
    }

    fn retry_queued(&self, key: &ReplayKey, frame: &PushFrame) {
        if let Some(task) = completed_task_id(frame) {
            *self
                .state
                .lock()
                .unwrap()
                .retry_copies
                .entry((key.root.clone(), task.into()))
                .or_default() += 1;
        }
    }

    fn retry_finished(&self, key: &ReplayKey, frame: &PushFrame) {
        if let Some(task) = completed_task_id(frame) {
            let mut state = self.state.lock().unwrap();
            let task_key = (key.root.clone(), task.into());
            if let Some(copies) = state.retry_copies.get_mut(&task_key) {
                *copies -= 1;
                if *copies == 0 {
                    state.retry_copies.remove(&task_key);
                }
            }
        }
    }

    fn offered(&self, key: &ReplayKey, task: &str, channel: RouteChannel) {
        if !caller_acknowledges_completions(key.principal.as_deref()) {
            self.settle(key, task);
            return;
        }
        {
            let mut state = self.state.lock().unwrap();
            let task_key = (key.root.clone(), task.into());
            if state.settled.contains(&task_key) {
                return;
            }
            state.admitted.insert(task_key.clone());
            if !state
                .recipients
                .entry(task_key)
                .or_default()
                .insert(channel)
            {
                return;
            }
        }
    }

    fn registry(&self, root: &ProjectRootId) -> Option<crate::bash_background::BgTaskRegistry> {
        self.registries.lock().unwrap().get(root).cloned()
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
            .and_then(|registry| registry.runner_completion_state(task))
            .is_some_and(|status| status.completion_delivered)
    }

    fn settle(&self, key: &ReplayKey, task: &str) -> bool {
        {
            let mut state = self.state.lock().unwrap();
            let task_key = (key.root.clone(), task.into());
            if state.settled.contains(&task_key) || !state.settling.insert(task_key) {
                return false;
            }
        }
        self.queue_write(key, task, None)
    }

    fn queue_write(&self, key: &ReplayKey, task: &str, offers: Option<usize>) -> bool {
        // Synced task-file and SQLite writes must not block binds or live pushes.
        // A crash before the queued mark lands may repeat the completion once
        // after restart; that is preferable to blocking every route's bind.
        let queued = self
            .registry(&key.root)
            .ok_or_else(|| "registry is not attached".to_string())
            .and_then(|registry| {
                completion_settlement::enqueue(completion_settlement::Settlement {
                    registry,
                    key: key.clone(),
                    task: task.into(),
                    unacked: Arc::clone(&self.unacked),
                    state: Arc::clone(&self.state),
                    offers,
                    #[cfg(test)]
                    gate: self.settlement_gate.lock().unwrap().take(),
                })
            });
        match queued {
            Ok(()) => true,
            Err(error) => {
                log::warn!("subc completion push: task={task} could not queue durable runner completion delivery key={key:?}: {error}; suppressing near-term replay");
                completion_dedupe::finished(&self.state, (key.root.clone(), task.into()));
                false
            }
        }
    }

    fn prepare(&self, key: &ReplayKey, frame: &PushFrame) -> CompletionSend {
        let Some(task) = completed_task_id(frame) else {
            return CompletionSend::Send;
        };
        if self.is_settled(&key.root, task) {
            return CompletionSend::Settled;
        }
        let Some(registry) = self.registry(&key.root) else {
            return CompletionSend::Send;
        };
        if caller_acknowledges_completions(key.principal.as_deref()) {
            return CompletionSend::Send;
        }
        let cutoff = match registry.runner_completion_delivery_cutover() {
            Ok(cutoff) => cutoff,
            Err(error) => {
                log::warn!("subc completion push: task={task} waiting for runner completion cutover: {error}");
                return CompletionSend::Hold;
            }
        };
        if registry
            .completion_finished_at(task)
            .is_some_and(|finished| finished < cutoff)
        {
            self.settle(key, task);
            CompletionSend::Settled
        } else {
            CompletionSend::Send
        }
    }

    pub(super) fn route_closed(&self, channel: RouteChannel) {
        let mut state = self.state.lock().unwrap();
        let mut released = Vec::new();
        state.recipients.retain(|key, recipients| {
            if recipients.remove(&channel) && recipients.is_empty() {
                released.push(key.clone());
                false
            } else {
                true
            }
        });
        for (root, task) in released {
            let key = (root.clone(), task.clone());
            if state.settling.contains(&key) || state.retry_copies.contains_key(&key) {
                continue;
            }
            state.admitted.remove(&key);
            log::info!("subc completion push: task={task} outcome=eligible_for_replay root={} closed_route={channel} reason=all_previously_offered_routes_closed; registry ack decides whether replay is needed", root.as_path().display());
        }
    }

    pub(super) fn health(&self) -> serde_json::Value {
        let unacked = self.unacked.lock().unwrap();
        let sessions: Vec<_> = unacked
            .iter()
            .flat_map(|(root, sessions)| {
                sessions.iter().map(move |(session, tasks)| {
                    json!({
                        "root": root.as_path(), "session": session, "unacked": tasks.len(),
                    })
                })
            })
            .collect();
        json!({
            "buffered_total": self.buffered.load(Ordering::Relaxed),
            "dropped_total": self.dropped.load(Ordering::Relaxed),
            "unacked_by_session": sessions,
            "unacked_total": unacked.values().flat_map(|sessions| sessions.values()).map(HashSet::len).sum::<usize>(),
        })
    }
}

fn completion_buffered(
    metrics: &DispatchPathMetrics,
    key: &ReplayKey,
    frame: &PushFrame,
    reason: &str,
) {
    if let Some(task) = completed_task_id(frame) {
        metrics
            .completion_delivery
            .buffered
            .fetch_add(1, Ordering::Relaxed);
        log::info!("subc completion push: task={task} outcome=buffered key={key:?} reason={reason} durable=unacked_registry");
    }
}

fn completion_dropped(
    metrics: &DispatchPathMetrics,
    key: &ReplayKey,
    frame: &PushFrame,
    reason: &str,
) {
    if let Some(task) = completed_task_id(frame) {
        metrics
            .completion_delivery
            .dropped
            .fetch_add(1, Ordering::Relaxed);
        metrics.completion_delivery.forget(&key.root, task);
        log::info!("subc completion push: task={task} outcome=dropped key={key:?} reason={reason}");
        log::warn!("subc completion push dropped: task={task} key={key:?} reason={reason}; check unacked registry state for recovery");
    }
}

pub(super) fn discard_replay_frame(
    metrics: &DispatchPathMetrics,
    key: &ReplayKey,
    frame: PushFrame,
    reason: &str,
) {
    completion_dropped(metrics, key, &frame, reason);
    metrics.watch_delivery.evicted(key.clone(), frame);
}

pub(super) fn purge_completion_root(
    metrics: &DispatchPathMetrics,
    root: &ProjectRootId,
    push_buffer: &PushBuffer,
    retry_buffer: &RetryBuffer,
) {
    for (key, queue) in push_buffer.iter().filter(|(key, _)| &key.root == root) {
        for frame in queue {
            completion_dropped(metrics, key, frame, "root_reclaimed");
        }
    }
    for queue in retry_buffer.values() {
        for (key, frame) in queue.iter().filter(|(key, _)| &key.root == root) {
            completion_dropped(metrics, key, frame, "root_reclaimed");
        }
    }
    let mut state = metrics.completion_delivery.state.lock().unwrap();
    state.admitted.retain(|key| &key.0 != root);
    state.recipients.retain(|(key, _), _| key != root);
    state.retry_copies.retain(|(key, _), _| key != root);
    metrics
        .completion_delivery
        .registries
        .lock()
        .unwrap()
        .remove(root);
    metrics
        .completion_delivery
        .unacked
        .lock()
        .unwrap()
        .remove(root);
}

pub(super) fn recover_registry_completions_after_maintenance(
    kind: MaintenanceDrainKind,
    writer_tx: &WriterSender,
    metrics: &DispatchPathMetrics,
    registry: &crate::bash_background::BgTaskRegistry,
    routes: &HashMap<RouteChannel, RouteIdentity>,
    root_channels: &HashMap<ProjectRootId, HashSet<RouteChannel>>,
    push_buffer: &mut PushBuffer,
    root: &ProjectRootId,
    lifecycle_probe: Option<&SubcTestLifecycleProbe>,
) {
    // Only the configure tail loads durable tasks after bind. Watcher, LSP,
    // config reload and ordinary completion drains cannot discover more tasks.
    if kind == MaintenanceDrainKind::ConfigureTail {
        recover_registry_completions(
            writer_tx,
            metrics,
            registry,
            routes,
            root_channels,
            push_buffer,
            root,
            lifecycle_probe,
        );
    }
}

/// Replay durable completions on bind and after a configure tail, which can
/// recover tasks after the bind ack has already installed their route.
pub(super) fn recover_registry_completions(
    writer_tx: &WriterSender,
    metrics: &DispatchPathMetrics,
    registry: &crate::bash_background::BgTaskRegistry,
    routes: &HashMap<RouteChannel, RouteIdentity>,
    root_channels: &HashMap<ProjectRootId, HashSet<RouteChannel>>,
    push_buffer: &mut PushBuffer,
    root: &ProjectRootId,
    lifecycle_probe: Option<&SubcTestLifecycleProbe>,
) {
    metrics
        .completion_delivery
        .registries
        .lock()
        .unwrap()
        .insert(root.clone(), registry.clone());
    let state = Arc::downgrade(&metrics.completion_delivery.state);
    let ack_root = root.clone();
    registry.set_completion_delivery_listener(Arc::new(move |task| {
        if let Some(state) = state.upgrade() {
            completion_dedupe::finished(&state, (ack_root.clone(), task.into()));
        }
    }));
    metrics
        .completion_delivery
        .unacked
        .lock()
        .unwrap()
        .insert(root.clone(), registry.pending_completion_ids());
    let identities: HashSet<_> = routes
        .values()
        .filter(|route| &route.root == root && route.trust.allows_bash_observation())
        .map(RouteIdentity::task_identity)
        .collect();
    push_buffer.expire(metrics);
    let mut already_queued: HashSet<_> = push_buffer
        .iter()
        .filter(|(key, _)| &key.root == root)
        .flat_map(|(_, queue)| {
            queue
                .iter()
                .filter_map(completed_task_id)
                .map(str::to_owned)
        })
        .collect();
    let mut retired_backlog = 0usize;
    let mut retired_runner = 0usize;
    let mut queued_replays = 0usize;
    for identity in identities {
        let _scope = crate::bash_background::task_identity_scope(Some(identity.clone()));
        let key = ReplayKey {
            root: root.clone(),
            principal: identity.principal.clone(),
            harness: identity.harness.clone(),
            session: identity.session.clone(),
        };
        for completion in registry.pending_completions_for_session(&identity.session) {
            // Legacy records have no recorded launching identity. Keep their
            // existing memory replay behavior, but do not guess which caller
            // should receive a recovered task after restart.
            if completion.launching_identity.as_ref() != Some(&identity) {
                continue;
            }
            if super::runner_notices::is_runner(&identity) {
                let task_id = completion.task_id.clone();
                if super::runner_notices::retired(&identity) {
                    if metrics.completion_delivery.settle(&key, &task_id) {
                        retired_runner += 1;
                        log::info!("runner notice task={task_id} delivered-as-unsendable: thalamus-pi was retired");
                    }
                    continue;
                }
                // Runner notices never enter the route replay buffer. The
                // scheduler deduplicates them until delivery is durable.
                if super::runner_notices::enqueue(registry.clone(), completion.into_push_frame()) {
                    queued_replays += 1;
                }
                continue;
            }
            // A queued mark may hold the task state lock while syncing storage.
            // Do not inspect that task's metadata again from the route runtime.
            if metrics
                .completion_delivery
                .is_settled(root, &completion.task_id)
            {
                continue;
            }
            // Earlier versions pushed runner completions without recording
            // delivery. Their pre-cutover backlog has unknown delivery state;
            // retire it rather than announce potentially days-old commands again.
            if !caller_acknowledges_completions(identity.principal.as_deref()) {
                let Ok(cutoff) = registry.runner_completion_delivery_cutover() else {
                    continue;
                };
                if registry
                    .completion_finished_at(&completion.task_id)
                    .is_some_and(|finished| finished < cutoff)
                {
                    if metrics
                        .completion_delivery
                        .settle(&key, &completion.task_id)
                    {
                        retired_backlog += 1;
                    }
                    continue;
                }
            }
            if !metrics.completion_delivery.admit(root, &completion.task_id) {
                continue;
            }
            let task = completion.task_id.clone();
            if !already_queued.insert(task) {
                continue;
            }
            let key = ReplayKey {
                root: root.clone(),
                principal: identity.principal.clone(),
                harness: identity.harness.clone(),
                session: identity.session.clone(),
            };
            buffer_push_frame(metrics, push_buffer, key, completion.into_push_frame());
            queued_replays += 1;
        }
        if let Some(channel) = root_channels
            .get(root)
            .into_iter()
            .flatten()
            .find(|channel| {
                routes.get(channel).is_some_and(|route| {
                    route.trust.allows_bash_observation() && route.task_identity() == identity
                })
            })
        {
            let key = ReplayKey {
                root: root.clone(),
                principal: identity.principal.clone(),
                harness: identity.harness.clone(),
                session: identity.session.clone(),
            };
            replay_buffered_push_frames(
                writer_tx,
                metrics,
                *channel,
                push_buffer,
                &key,
                BindTrust::FirstParty,
                lifecycle_probe,
            );
        }
    }
    if retired_backlog > 0 || retired_runner > 0 || queued_replays > 0 {
        log::info!(
            "subc completion recovery: root={} queued_runner_backlog_retirements={retired_backlog} retired_runner_completions={retired_runner} queued_completion_replays={queued_replays}",
            root.as_path().display()
        );
    }
}

#[derive(Debug, Default)]
pub(super) struct CompletedTaskIds {
    order: VecDeque<String>,
    set: HashSet<String>,
}

impl CompletedTaskIds {
    fn remember(&mut self, task_id: &str) {
        if self.set.contains(task_id) {
            return;
        }
        if self.order.len() >= COMPLETED_TASK_SUPPRESSION_MAX {
            if let Some(evicted) = self.order.pop_front() {
                self.set.remove(&evicted);
            }
        }
        let task_id = task_id.to_string();
        self.order.push_back(task_id.clone());
        self.set.insert(task_id);
    }

    fn contains(&self, task_id: &str) -> bool {
        self.set.contains(task_id)
    }
}

fn frame_session(frame: &PushFrame) -> Option<&str> {
    match frame {
        PushFrame::BashCompleted(completed) => Some(completed.session_id.as_str()),
        PushFrame::BashLongRunning(long_running) => Some(long_running.session_id.as_str()),
        PushFrame::BashPatternMatch(pattern_match) => Some(pattern_match.session_id.as_str()),
        PushFrame::ConfigureWarnings(warnings) => warnings.session_id.as_deref(),
        PushFrame::StatusChanged(status) => status.session_id.as_deref(),
        PushFrame::Progress(_) => None,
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

fn root_broadcast_kind(frame: &PushFrame) -> Option<&'static str> {
    match frame {
        PushFrame::StatusChanged(status) if status.session_id.is_none() => Some("status_changed"),
        PushFrame::ConfigureWarnings(warnings) if warnings.session_id.is_none() => {
            Some("configure_warnings")
        }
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

fn frame_is_bash_observation(frame: &PushFrame) -> bool {
    matches!(
        frame,
        PushFrame::BashCompleted(_)
            | PushFrame::BashLongRunning(_)
            | PushFrame::BashPatternMatch(_)
    )
}

fn completed_task_id(frame: &PushFrame) -> Option<&str> {
    match frame {
        PushFrame::BashCompleted(completed) => Some(completed.task_id.as_str()),
        _ => None,
    }
}

fn durable_bg_session_key(
    root: &ProjectRootId,
    frame: &PushFrame,
) -> Option<(
    ProjectRootId,
    String,
    Option<crate::bash_background::TaskIdentity>,
)> {
    match frame {
        PushFrame::BashCompleted(completed) => Some((
            root.clone(),
            completed.session_id.clone(),
            completed.launching_identity.clone(),
        )),
        PushFrame::BashPatternMatch(pattern_match) => Some((
            root.clone(),
            pattern_match.session_id.clone(),
            pattern_match.launching_identity.clone(),
        )),
        _ => None,
    }
}

fn long_running_task_id(frame: &PushFrame) -> Option<&str> {
    match frame {
        PushFrame::BashLongRunning(long_running) => Some(long_running.task_id.as_str()),
        _ => None,
    }
}

fn should_drop_lossy_push(completed_tasks: &CompletedTaskIds, frame: &PushFrame) -> bool {
    long_running_task_id(frame).is_some_and(|task_id| completed_tasks.contains(task_id))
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
    StatusChanged,
    BashLongRunning {
        task_id: String,
    },
}

#[derive(Debug, Default)]
pub(super) struct LossyOverflow {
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
        PushFrame::StatusChanged(_) => Some(LossyPushKey::StatusChanged),
        PushFrame::BashLongRunning(long_running) => Some(LossyPushKey::BashLongRunning {
            task_id: long_running.task_id.clone(),
        }),
        PushFrame::BashCompleted(_)
        | PushFrame::BashPatternMatch(_)
        | PushFrame::ConfigureWarnings(_) => None,
    }
}

pub(super) fn enqueue_lossy_push_frame(
    tx: &mpsc::Sender<LossyPushEnvelope>,
    overflow: &LossyOverflow,
    sequence: &AtomicU64,
    root: ProjectRootId,
    frame: PushFrame,
) {
    enqueue_lossy_push_frame_with_hook(tx, overflow, sequence, root, frame, || {});
}

fn enqueue_lossy_push_frame_with_hook(
    tx: &mpsc::Sender<LossyPushEnvelope>,
    overflow: &LossyOverflow,
    sequence: &AtomicU64,
    root: ProjectRootId,
    frame: PushFrame,
    before_send: impl FnOnce(),
) {
    let order = sequence.fetch_add(1, Ordering::Relaxed);
    before_send();
    match tx.try_send((order, root, frame)) {
        Ok(()) => {}
        Err(mpsc::error::TrySendError::Full((order, root, frame))) => {
            // The bounded lossy channel protects emitters from blocking. When the
            // channel is saturated, keep the newest coalescable frame out-of-band
            // so a full channel drops stale status/progress, not the latest update.
            overflow.push_latest(order, root, frame);
        }
        Err(mpsc::error::TrySendError::Closed(_)) => {}
    }
}

pub(super) fn drain_lossy_push_batch(
    rx: &mut mpsc::Receiver<LossyPushEnvelope>,
    overflow: &LossyOverflow,
) -> Vec<LossyPushEnvelope> {
    drain_lossy_push_batch_with_hook(rx, overflow, || {})
}

fn drain_lossy_push_batch_with_hook(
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

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct FanOutResult {
    /// Channels matching the frame's project/session scope. Reliable Push frames
    /// that match a channel but hit writer backpressure are held in retry_buffer
    /// instead of being mistaken for detach replay.
    matched_channels: usize,
    /// Frames accepted by the writer queue immediately. Lossy frames that are not
    /// accepted are dropped; reliable frames are retried on transient backpressure.
    sent_frames: usize,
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

fn try_send_shared_push_body(
    writer_tx: &WriterSender,
    metrics: &DispatchPathMetrics,
    channel: RouteChannel,
    body: Arc<Vec<u8>>,
) -> PushSendOutcome {
    let body_len = match u32::try_from(body.len()) {
        Ok(body_len) => body_len,
        Err(_) => {
            log::warn!("subc attach: Push body exceeds the wire length limit");
            return PushSendOutcome::PermanentFailure;
        }
    };
    let mut push_frame = match Frame::build_with_version(
        PROTOCOL_VERSION,
        FrameType::Push,
        control_flags(),
        channel.channel,
        channel.epoch,
        0,
        Vec::new(),
    ) {
        Ok(frame) => frame,
        Err(error) => {
            log::warn!("subc attach: failed to build shared Push frame: {error}");
            return PushSendOutcome::PermanentFailure;
        }
    };
    push_frame.header.len = body_len;
    match try_enqueue_shared_push_frame(writer_tx, metrics, push_frame, body) {
        WriterEnqueueOutcome::Enqueued => PushSendOutcome::Sent,
        WriterEnqueueOutcome::Full(_) => PushSendOutcome::Backpressure,
        WriterEnqueueOutcome::Closed => {
            log::warn!("subc attach: writer closed while sending Push frame");
            PushSendOutcome::PermanentFailure
        }
    }
}

fn try_send_push_frame(
    writer_tx: &WriterSender,
    metrics: &DispatchPathMetrics,
    channel: RouteChannel,
    frame: &PushFrame,
) -> PushSendOutcome {
    let body = match serde_json::to_vec(frame) {
        Ok(body) => body,
        Err(error) => {
            log::warn!("subc attach: failed to serialize PushFrame: {error}");
            return PushSendOutcome::PermanentFailure;
        }
    };
    try_send_push_body(writer_tx, metrics, channel, 0, &body)
}

fn try_send_bg_stream_frame(
    writer_tx: &WriterSender,
    metrics: &DispatchPathMetrics,
    channel: RouteChannel,
    sub: &BgSub,
    ty: FrameType,
    body: Vec<u8>,
) -> PushSendOutcome {
    let frame = match Frame::build_with_version(
        sub.ver,
        ty,
        sub.flags,
        channel.channel,
        channel.epoch,
        sub.corr,
        body,
    ) {
        Ok(frame) => frame,
        Err(error) => {
            log::warn!("subc attach: failed to build bg_events stream frame: {error}");
            return PushSendOutcome::PermanentFailure;
        }
    };
    match try_enqueue_writer_frame(writer_tx, metrics, frame) {
        WriterEnqueueOutcome::Enqueued => PushSendOutcome::Sent,
        WriterEnqueueOutcome::Full(_) => PushSendOutcome::Backpressure,
        WriterEnqueueOutcome::Closed => {
            log::warn!("subc attach: writer closed while sending bg_events stream frame");
            PushSendOutcome::PermanentFailure
        }
    }
}

fn try_send_bg_stream_data(
    writer_tx: &WriterSender,
    metrics: &DispatchPathMetrics,
    channel: RouteChannel,
    sub: &BgSub,
) -> PushSendOutcome {
    let body = match serde_json::to_vec(&json!({ "op": "bg_events" })) {
        Ok(body) => body,
        Err(error) => {
            log::warn!("subc attach: failed to serialize bg_events stream payload: {error}");
            return PushSendOutcome::PermanentFailure;
        }
    };
    try_send_bg_stream_frame(
        writer_tx,
        metrics,
        channel,
        sub,
        FrameType::StreamData,
        body,
    )
}

/// The StreamEnd that closes a held bg_events stream on the corr it was opened with.
pub(super) fn build_bg_stream_end(channel: RouteChannel, sub: &BgSub) -> Result<Frame, SubcError> {
    Frame::build_with_version(
        sub.ver,
        FrameType::StreamEnd,
        sub.flags,
        channel.channel,
        channel.epoch,
        sub.corr,
        Vec::new(),
    )
    .map_err(SubcError::FrameBuild)
}

pub(super) async fn send_reliable_bg_stream_end(
    writer_tx: &WriterSender,
    metrics: &DispatchPathMetrics,
    channel: RouteChannel,
    sub: &BgSub,
) -> Result<(), SubcError> {
    let frame = build_bg_stream_end(channel, sub)?;
    send_reliable_writer_frame(writer_tx, metrics, frame, "bg_events StreamEnd").await
}

const BG_WAKE_REARM_INITIAL_BACKOFF: Duration = Duration::from_secs(1);
const BG_WAKE_REARM_MAX_BACKOFF: Duration = Duration::from_secs(30);

fn bg_wake_backoff(nudges_sent: u32) -> Duration {
    let exponent = nudges_sent.saturating_sub(1).min(5);
    BG_WAKE_REARM_INITIAL_BACKOFF
        .saturating_mul(1_u32 << exponent)
        .min(BG_WAKE_REARM_MAX_BACKOFF)
}

pub(super) fn emit_bg_event_wakes(
    writer_tx: &WriterSender,
    metrics: &DispatchPathMetrics,
    bg_subs: &HashMap<RouteChannel, BgSub>,
    bg_wake_pending: &mut BgWakePending,
) {
    emit_bg_event_wakes_at(writer_tx, metrics, bg_subs, bg_wake_pending, Instant::now());
}

fn emit_bg_event_wakes_at(
    writer_tx: &WriterSender,
    metrics: &DispatchPathMetrics,
    bg_subs: &HashMap<RouteChannel, BgSub>,
    bg_wake_pending: &mut BgWakePending,
    now: Instant,
) {
    // A stream nudge is only a prompt to drain durable state. Keep retry state
    // until maintenance observes that ack removed every item; plugin-side task-id
    // dedupe makes a duplicate nudge harmless while closing the lost-frame gap.
    let pending_channels: Vec<RouteChannel> = bg_wake_pending.keys().copied().collect();
    for channel in pending_channels {
        let Some(sub) = bg_subs.get(&channel) else {
            bg_wake_pending.remove(&channel);
            continue;
        };
        let Some(state) = bg_wake_pending.get_mut(&channel) else {
            continue;
        };
        if now < state.next_nudge_at {
            continue;
        }
        if try_send_bg_stream_data(writer_tx, metrics, channel, sub) != PushSendOutcome::Sent {
            continue;
        }
        metrics.record_bg_nudge_enqueued(&sub.root, &sub.session, channel);
        if state.nudges_sent > 0 {
            metrics.record_bg_wake_rearm();
        }
        state.nudges_sent = state.nudges_sent.saturating_add(1);
        state.next_nudge_at = now + bg_wake_backoff(state.nudges_sent);
    }
}

/// Always bump the epoch for (root, session) when arming a wake on `channel`,
/// even if the channel was already present in the pending set. This ensures
/// that later maintenance logic holding an older epoch value cannot suppress a
/// wake that was armed after the maintenance snapshot was taken.
pub(super) fn arm_bg_wake(
    root: ProjectRootId,
    session: crate::bash_background::TaskIdentity,
    channel: RouteChannel,
    bg_wake_pending: &mut BgWakePending,
    bg_wake_epoch: &mut HashMap<(ProjectRootId, crate::bash_background::TaskIdentity), u64>,
    metrics: &DispatchPathMetrics,
) {
    metrics.record_bg_arm_hit(&root, &session.session, channel);
    *bg_wake_epoch.entry((root, session)).or_default() += 1;
    bg_wake_pending.insert(channel, BgWakeState::armed(Instant::now()));
}

pub(super) fn clear_stale_bg_wakes_for_empty_sessions(
    root_id: &ProjectRootId,
    empty_bg_sessions: &[(crate::bash_background::TaskIdentity, u64)],
    bg_sub_by_session: &BgSubsBySession,
    bg_wake_pending: &mut BgWakePending,
    bg_wake_epoch: &HashMap<(ProjectRootId, crate::bash_background::TaskIdentity), u64>,
) {
    for (session, epoch_at_submit) in empty_bg_sessions {
        let key = (root_id.clone(), session.clone());
        if bg_wake_epoch.get(&key).copied() == Some(*epoch_at_submit) {
            if let Some(channels) = bg_sub_by_session.get(&key) {
                for channel in channels {
                    bg_wake_pending.remove(channel);
                }
            }
        }
    }
}

static RELIABLE_PUSH_EVICTIONS: AtomicU64 = AtomicU64::new(0);

pub(super) fn reliable_push_evictions() -> u64 {
    RELIABLE_PUSH_EVICTIONS.load(Ordering::Relaxed)
}

fn bounded_push_back<T>(queue: &mut VecDeque<T>, item: T) -> Option<T> {
    let evicted = if queue.len() >= PUSH_BUFFER_MAX_PER_KEY {
        let evicted = queue.pop_front();
        let total = RELIABLE_PUSH_EVICTIONS
            .fetch_add(1, Ordering::Relaxed)
            .saturating_add(1);
        // Keep overload observable without logging once per lost notification.
        if total.is_power_of_two() {
            log::warn!("subc reliable Push buffer overflow: evicted_total={total}");
        }
        evicted
    } else {
        None
    };
    queue.push_back(item);
    evicted
}

fn buffer_push_frame(
    metrics: &DispatchPathMetrics,
    push_buffer: &mut PushBuffer,
    key: ReplayKey,
    frame: PushFrame,
) {
    push_buffer.expire(metrics);
    completion_buffered(metrics, &key, &frame, "awaiting_matching_route_or_replay");
    if let Some(evicted) = bounded_push_back(push_buffer.queue(&key), frame) {
        discard_replay_frame(metrics, &key, evicted, "replay_buffer_eviction");
    }
    push_buffer.expire(metrics);
}

pub(super) fn buffer_retry_frame(
    metrics: &DispatchPathMetrics,
    retry_buffer: &mut RetryBuffer,
    channel: RouteChannel,
    key: ReplayKey,
    frame: PushFrame,
) {
    completion_buffered(metrics, &key, &frame, "writer_backpressure_or_retry_fifo");
    metrics.completion_delivery.retry_queued(&key, &frame);
    if let Some((key, frame)) =
        bounded_push_back(retry_buffer.entry(channel).or_default(), (key, frame))
    {
        metrics.completion_delivery.retry_finished(&key, &frame);
        completion_dropped(metrics, &key, &frame, "retry_buffer_eviction");
        metrics.watch_delivery.evicted(key, frame);
    }
}

pub(super) fn migrate_retry_buffer_to_push_buffer(
    metrics: &DispatchPathMetrics,
    retry_buffer: &mut RetryBuffer,
    channel: RouteChannel,
    push_buffer: &mut PushBuffer,
) -> usize {
    push_buffer.expire(metrics);
    let Some(frames) = retry_buffer.remove(&channel) else {
        return 0;
    };
    let migrated = frames.len();
    for (key, frame) in frames {
        metrics.completion_delivery.retry_finished(&key, &frame);
        buffer_push_frame(metrics, push_buffer, key, frame);
    }
    migrated
}

pub(super) fn replay_buffered_push_frames(
    writer_tx: &WriterSender,
    metrics: &DispatchPathMetrics,
    channel: RouteChannel,
    push_buffer: &mut PushBuffer,
    key: &ReplayKey,
    trust: BindTrust,
    lifecycle_probe: Option<&SubcTestLifecycleProbe>,
) -> usize {
    push_buffer.expire(metrics);
    let runner = super::runner_notices::is_runner(&crate::bash_background::TaskIdentity {
        principal: key.principal.clone(),
        harness: key.harness.clone(),
        session: key.session.clone(),
    });
    if runner {
        if let Some(queue) = push_buffer.get_mut(key) {
            queue.retain(|frame| matches!(frame, PushFrame::Progress(_)));
        }
    }
    // Tasks saved without launching_identity can still replay within the same
    // root, harness and session without matching the caller's principal.
    if trust.allows_bash_observation() && !runner {
        let legacy_keys: Vec<_> = push_buffer
            .keys()
            .filter(|candidate| {
                candidate.root == key.root
                    && candidate.harness == key.harness
                    && candidate.session == key.session
                    && *candidate != key
            })
            .cloned()
            .collect();
        for legacy_key in legacy_keys {
            let Some(queue) = push_buffer.get_mut(&legacy_key) else {
                continue;
            };
            let (legacy, owned): (VecDeque<_>, VecDeque<_>) =
                std::mem::take(queue).into_iter().partition(|frame| {
                    frame_is_bash_observation(frame) && frame_task_identity(frame).is_none()
                });
            *queue = owned;
            if queue.is_empty() {
                push_buffer.remove(&legacy_key);
            }
            for frame in legacy {
                buffer_push_frame(metrics, push_buffer, key.clone(), frame);
            }
        }
    }
    let mut sent = 0;
    let remove_empty;

    {
        let Some(queue) = push_buffer.get_mut(key) else {
            return 0;
        };

        while let Some(frame) = queue.pop_front() {
            if frame_is_bash_observation(&frame) && !trust.allows_bash_observation() {
                completion_dropped(metrics, key, &frame, "untrusted_replay_route");
                continue;
            }
            match metrics.completion_delivery.prepare(key, &frame) {
                CompletionSend::Settled => continue,
                CompletionSend::Hold => {
                    queue.push_front(frame);
                    break;
                }
                CompletionSend::Send => {}
            }
            match try_send_push_frame(writer_tx, metrics, channel, &frame) {
                PushSendOutcome::Sent => {
                    sent += 1;
                    if let Some(task) = completed_task_id(&frame) {
                        metrics.completion_delivery.offered(key, task, channel);
                        log::info!("subc completion push: task={task} outcome=replayed key={key:?} route={channel}");
                    }
                    if let (Some(probe), Some(task_id), Some(session_id)) = (
                        lifecycle_probe,
                        completed_task_id(&frame),
                        frame_session(&frame),
                    ) {
                        probe.reliable_completion_replayed(channel, task_id, session_id);
                    }
                }
                PushSendOutcome::Backpressure => {
                    queue.push_front(frame);
                    break;
                }
                PushSendOutcome::PermanentFailure => {
                    completion_dropped(metrics, key, &frame, "permanent_replay_send_failure");
                    log::warn!(
                        "subc attach: dropping buffered reliable Push for root {} harness {} session {} after permanent send failure",
                        key.root.as_path().display(),
                        key.harness,
                        key.session
                    );
                }
            }
        }

        remove_empty = queue.is_empty();
    }

    if remove_empty {
        push_buffer.remove(key);
    }

    sent
}

fn drain_retry_buffer_for_channel(
    writer_tx: &WriterSender,
    metrics: &DispatchPathMetrics,
    channel: RouteChannel,
    retry_buffer: &mut RetryBuffer,
) -> usize {
    let mut sent = 0;
    let remove_empty;

    {
        let Some(queue) = retry_buffer.get_mut(&channel) else {
            return 0;
        };

        while let Some((key, frame)) = queue.pop_front() {
            match metrics.completion_delivery.prepare(&key, &frame) {
                CompletionSend::Settled => {
                    metrics.completion_delivery.retry_finished(&key, &frame);
                    continue;
                }
                CompletionSend::Hold => {
                    queue.push_front((key, frame));
                    break;
                }
                CompletionSend::Send => {}
            }
            match try_send_push_frame(writer_tx, metrics, channel, &frame) {
                PushSendOutcome::Sent => {
                    sent += 1;
                    metrics.completion_delivery.retry_finished(&key, &frame);
                    if let Some(task) = completed_task_id(&frame) {
                        metrics.completion_delivery.offered(&key, task, channel);
                        log::info!("subc completion push: task={task} outcome=replayed key={key:?} route={channel} source=retry");
                    }
                }
                PushSendOutcome::Backpressure => {
                    queue.push_front((key, frame));
                    break;
                }
                PushSendOutcome::PermanentFailure => {
                    metrics.completion_delivery.retry_finished(&key, &frame);
                    completion_dropped(metrics, &key, &frame, "permanent_retry_send_failure");
                    log::warn!(
                        "subc attach: dropping retry-buffered reliable Push for route {channel} root {} harness {} session {} after permanent send failure",
                        key.root.as_path().display(),
                        key.harness,
                        key.session
                    );
                }
            }
        }

        remove_empty = queue.is_empty();
    }

    if remove_empty {
        retry_buffer.remove(&channel);
    }

    sent
}

pub(super) fn drain_retry_buffers_for_bound_routes(
    writer_tx: &WriterSender,
    metrics: &DispatchPathMetrics,
    routes: &HashMap<RouteChannel, RouteIdentity>,
    retry_buffer: &mut RetryBuffer,
) -> usize {
    let channels: Vec<RouteChannel> = routes.keys().copied().collect();
    channels
        .into_iter()
        .map(|channel| drain_retry_buffer_for_channel(writer_tx, metrics, channel, retry_buffer))
        .sum()
}

fn matching_route_channels(
    routes: &HashMap<RouteChannel, RouteIdentity>,
    root_channels: &HashMap<ProjectRootId, HashSet<RouteChannel>>,
    root: &ProjectRootId,
    frame: &PushFrame,
) -> Vec<RouteChannel> {
    if let PushFrame::Progress(progress) = frame {
        let Some(channels) = root_channels.get(root) else {
            return Vec::new();
        };
        let Some(origin) = progress.origin else {
            return Vec::new();
        };
        let route = route_key(origin.channel, origin.epoch);
        return if channels.contains(&route)
            && routes
                .get(&route)
                .is_some_and(|identity| &identity.root == root)
        {
            vec![route]
        } else {
            Vec::new()
        };
    }

    matching_session_route_channels(
        routes,
        root_channels,
        root,
        frame_session(frame),
        frame_is_bash_observation(frame),
    )
    .into_iter()
    .filter(|channel| {
        if routes
            .get(channel)
            .is_some_and(super::runner_notices::runner_route)
            && (frame_is_bash_observation(frame)
                || matches!(
                    frame,
                    PushFrame::StatusChanged(_) | PushFrame::ConfigureWarnings(_)
                ))
        {
            return false;
        }
        frame_task_identity(frame).is_none_or(|owner| {
            routes
                .get(channel)
                .is_some_and(|route| route.task_identity() == *owner)
        })
    })
    .collect()
}

fn matching_session_route_channels(
    routes: &HashMap<RouteChannel, RouteIdentity>,
    root_channels: &HashMap<ProjectRootId, HashSet<RouteChannel>>,
    root: &ProjectRootId,
    session: Option<&str>,
    bash_observation: bool,
) -> Vec<RouteChannel> {
    let Some(channels) = root_channels.get(root) else {
        return Vec::new();
    };
    channels
        .iter()
        .copied()
        .filter(|channel| {
            let Some(identity) = routes.get(channel) else {
                return !bash_observation && session.is_none();
            };
            if bash_observation && !identity.trust.allows_bash_observation() {
                return false;
            }
            match session {
                Some(session) => identity.session == session,
                None => true,
            }
        })
        .collect()
}

fn buffer_detached_reliable_push_frame(
    metrics: &DispatchPathMetrics,
    push_buffer: &mut PushBuffer,
    session_identity: &SessionIdentities,
    root: &ProjectRootId,
    frame: &PushFrame,
    lifecycle_probe: Option<&SubcTestLifecycleProbe>,
) {
    let Some(session) = frame_session(frame) else {
        log::warn!(
            "subc attach: dropping reliable project-scoped Push for root {} because no route is bound",
            root.as_path().display()
        );
        return;
    };

    if let Some(owner) = frame_task_identity(frame) {
        buffer_push_frame(
            metrics,
            push_buffer,
            ReplayKey {
                root: root.clone(),
                principal: owner.principal.clone(),
                harness: owner.harness.clone(),
                session: owner.session.clone(),
            },
            frame.clone(),
        );
        if let (Some(probe), Some(task_id)) = (lifecycle_probe, completed_task_id(frame)) {
            probe.reliable_completion_retained(task_id, session);
        }
        return;
    }

    if let Some((key, trust)) = session_identity.replay_key(root, session) {
        if frame_is_bash_observation(frame) && !trust.allows_bash_observation() {
            completion_dropped(metrics, &key, frame, "untrusted_retained_identity");
            return;
        }
        buffer_push_frame(metrics, push_buffer, key, frame.clone());
        if let (Some(probe), Some(task_id)) = (lifecycle_probe, completed_task_id(frame)) {
            probe.reliable_completion_retained(task_id, session);
        }
    } else {
        if let Some(task) = completed_task_id(frame) {
            metrics
                .completion_delivery
                .dropped
                .fetch_add(1, Ordering::Relaxed);
            metrics.completion_delivery.forget(root, task);
            log::info!("subc completion push: task={task} outcome=dropped root={} session={session} reason=no_retained_identity", root.as_path().display());
            log::warn!("subc completion push dropped: task={task} reason=no_retained_identity");
        }
        log::warn!(
            "subc attach: dropping reliable Push for root {} session {} because no retained harness identity is known",
            root.as_path().display(),
            session
        );
    }
}

fn fan_out_lossy_push_frame(
    writer_tx: &WriterSender,
    metrics: &DispatchPathMetrics,
    routes: &HashMap<RouteChannel, RouteIdentity>,
    root_channels: &HashMap<ProjectRootId, HashSet<RouteChannel>>,
    root: &ProjectRootId,
    frame: &PushFrame,
) -> FanOutResult {
    if let PushFrame::BashLongRunning(_) = frame {
        if frame_task_identity(frame).is_some_and(super::runner_notices::is_runner) {
            if let Some(registry) = metrics.completion_delivery.registry(root) {
                super::runner_notices::enqueue(registry, frame.clone());
            }
            return FanOutResult::default();
        }
    }
    let matching_channels = matching_route_channels(routes, root_channels, root, frame);
    let matched_channels = matching_channels.len();
    if matched_channels == 0 {
        return FanOutResult::default();
    }

    if let PushFrame::Progress(progress) = frame {
        return FanOutResult {
            matched_channels,
            sent_frames: send_progress_chunks(writer_tx, metrics, matching_channels[0], progress),
        };
    }

    let body = if let PushFrame::StatusChanged(status) = frame {
        let body = crate::status_push::bounded_body(status);
        metrics.record_status_push(root, &body, matched_channels);
        body.bytes
    } else {
        match serde_json::to_vec(frame) {
            Ok(body) => body,
            Err(error) => {
                log::warn!("subc attach: failed to serialize PushFrame for fan-out: {error}");
                return FanOutResult {
                    matched_channels,
                    sent_frames: 0,
                };
            }
        }
    };

    // Route headers differ, but every recipient can retain the one serialized body.
    let body = Arc::new(body);
    let sent_frames = matching_channels
        .into_iter()
        .filter(|&channel| {
            matches!(
                try_send_shared_push_body(writer_tx, metrics, channel, Arc::clone(&body)),
                PushSendOutcome::Sent
            )
        })
        .count();

    if let Some(kind) =
        root_broadcast_kind(frame).filter(|_| !matches!(frame, PushFrame::StatusChanged(_)))
    {
        metrics.record_root_broadcast(root, kind, body.len(), sent_frames);
    }

    FanOutResult {
        matched_channels,
        sent_frames,
    }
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

fn fan_out_reliable_push_frame(
    writer_tx: &WriterSender,
    metrics: &DispatchPathMetrics,
    routes: &HashMap<RouteChannel, RouteIdentity>,
    root_channels: &HashMap<ProjectRootId, HashSet<RouteChannel>>,
    session_identity: &SessionIdentities,
    retry_buffer: &mut RetryBuffer,
    push_buffer: &mut PushBuffer,
    root: &ProjectRootId,
    frame: &PushFrame,
    lifecycle_probe: Option<&SubcTestLifecycleProbe>,
) -> FanOutResult {
    if let PushFrame::ConfigureWarnings(warning) = frame {
        for route in routes.values().filter(|route| {
            &route.root == root
                && super::runner_notices::runner_route(route)
                && warning
                    .session_id
                    .as_ref()
                    .is_none_or(|session| &route.session == session)
        }) {
            super::runner_notices::warning(route, root, warning);
        }
    }
    let matching_channels = matching_route_channels(routes, root_channels, root, frame);
    let matched_channels = matching_channels.len();
    if matched_channels == 0 {
        buffer_detached_reliable_push_frame(
            metrics,
            push_buffer,
            session_identity,
            root,
            frame,
            lifecycle_probe,
        );
        return FanOutResult::default();
    }

    let mut sent_frames = 0;
    for channel in matching_channels {
        let Some(identity) = routes.get(&channel) else {
            log::warn!(
                "subc attach: dropping reliable Push for stale route channel {channel} with no route identity"
            );
            continue;
        };
        let key = ReplayKey::from_identity(identity);

        match metrics.completion_delivery.prepare(&key, frame) {
            CompletionSend::Settled => continue,
            CompletionSend::Hold => {
                buffer_push_frame(metrics, push_buffer, key, frame.clone());
                break;
            }
            CompletionSend::Send => {}
        }

        if retry_buffer
            .get(&channel)
            .is_some_and(|queue| !queue.is_empty())
        {
            buffer_retry_frame(metrics, retry_buffer, channel, key, frame.clone());
            continue;
        }

        match try_send_push_frame(writer_tx, metrics, channel, frame) {
            PushSendOutcome::Sent => {
                sent_frames += 1;
                if let Some(task) = completed_task_id(frame) {
                    metrics.completion_delivery.offered(&key, task, channel);
                }
            }
            PushSendOutcome::Backpressure => {
                buffer_retry_frame(metrics, retry_buffer, channel, key, frame.clone());
            }
            PushSendOutcome::PermanentFailure => {
                completion_dropped(metrics, &key, frame, "permanent_live_send_failure");
                log::warn!(
                    "subc attach: dropping reliable Push for route {channel} root {} harness {} session {} after permanent send failure",
                    key.root.as_path().display(),
                    key.harness,
                    key.session
                );
            }
        }
    }

    if sent_frames > 0 {
        if let Some(task) = completed_task_id(frame) {
            log::info!("subc completion push: task={task} outcome=sent routes={sent_frames} matched={matched_channels} root={} owner={:?}", root.as_path().display(), frame_task_identity(frame));
        }
        if let Some(kind) = root_broadcast_kind(frame) {
            if let Ok(body) = serde_json::to_vec(frame) {
                metrics.record_root_broadcast(root, kind, body.len(), sent_frames);
            }
        }
    }

    FanOutResult {
        matched_channels,
        sent_frames,
    }
}

fn process_reliable_push_frame(
    writer_tx: &WriterSender,
    metrics: &DispatchPathMetrics,
    routes: &HashMap<RouteChannel, RouteIdentity>,
    root_channels: &HashMap<ProjectRootId, HashSet<RouteChannel>>,
    session_identity: &SessionIdentities,
    retry_buffer: &mut RetryBuffer,
    push_buffer: &mut PushBuffer,
    completed_tasks: &mut CompletedTaskIds,
    root: ProjectRootId,
    frame: PushFrame,
    lifecycle_probe: Option<&SubcTestLifecycleProbe>,
) -> Option<(
    ProjectRootId,
    String,
    Option<crate::bash_background::TaskIdentity>,
)> {
    let durable_bg_session = durable_bg_session_key(&root, &frame);
    if frame_task_identity(&frame).is_some_and(super::runner_notices::is_runner) {
        let task = completed_task_id(&frame).map(str::to_string);
        if let Some(owner) =
            frame_task_identity(&frame).filter(|owner| super::runner_notices::retired(owner))
        {
            if let Some(task) = &task {
                let key = ReplayKey {
                    root: root.clone(),
                    principal: owner.principal.clone(),
                    harness: owner.harness.clone(),
                    session: owner.session.clone(),
                };
                if metrics.completion_delivery.settle(&key, task) {
                    log::info!("runner notice task={task} delivered-as-unsendable: thalamus-pi was retired");
                }
            }
            return None;
        }
        if let Some(registry) = metrics.completion_delivery.registry(&root) {
            if !task
                .as_ref()
                .is_some_and(|task| metrics.completion_delivery.is_settled(&root, task))
            {
                super::runner_notices::enqueue(registry, frame);
            }
        }
        return None;
    }
    if let Some(task_id) = completed_task_id(&frame) {
        completed_tasks.remember(task_id);
        if !metrics.completion_delivery.admit(&root, task_id) {
            log::info!("subc completion push: task={task_id} outcome=deduplicated root={} reason=already_queued_or_live_recipient", root.as_path().display());
            return durable_bg_session;
        }
        // A root with no open routes need not run maintenance until a caller
        // reconnects. Count its pending task as soon as the completion arrives.
        if let Some(session) = frame_session(&frame) {
            metrics
                .completion_delivery
                .unacked
                .lock()
                .unwrap()
                .entry(root.clone())
                .or_default()
                .entry(session.into())
                .or_default()
                .insert(task_id.into());
        }
    }
    let _ = fan_out_reliable_push_frame(
        writer_tx,
        metrics,
        routes,
        root_channels,
        session_identity,
        retry_buffer,
        push_buffer,
        &root,
        &frame,
        lifecycle_probe,
    );
    durable_bg_session
}

fn arm_durable_bg_wake(
    metrics: &DispatchPathMetrics,
    bg_sub_by_session: &BgSubsBySession,
    bg_wake_pending: &mut BgWakePending,
    bg_wake_epoch: &mut HashMap<(ProjectRootId, crate::bash_background::TaskIdentity), u64>,
    root: ProjectRootId,
    session: String,
    owner: Option<crate::bash_background::TaskIdentity>,
) {
    let mut matched = false;
    for ((sub_root, identity), channels) in bg_sub_by_session {
        if sub_root != &root
            || identity.session != session
            || owner.as_ref().is_some_and(|owner| owner != identity)
        {
            continue;
        }
        matched = true;
        *bg_wake_epoch
            .entry((root.clone(), identity.clone()))
            .or_default() += 1;
        for channel in channels {
            metrics.record_bg_arm_hit(&root, &session, *channel);
            bg_wake_pending.insert(*channel, BgWakeState::armed(Instant::now()));
        }
    }
    if !matched {
        let live_root_subscriptions = bg_sub_by_session
            .keys()
            .filter(|(sub_root, _)| sub_root == &root)
            .count();
        metrics.record_bg_arm_miss(&root, &session, live_root_subscriptions);
    }
}

#[allow(clippy::too_many_arguments)]
fn process_reliable_push_and_arm_bg_wake(
    writer_tx: &WriterSender,
    metrics: &DispatchPathMetrics,
    routes: &HashMap<RouteChannel, RouteIdentity>,
    root_channels: &HashMap<ProjectRootId, HashSet<RouteChannel>>,
    session_identity: &SessionIdentities,
    retry_buffer: &mut RetryBuffer,
    push_buffer: &mut PushBuffer,
    completed_tasks: &mut CompletedTaskIds,
    bg_sub_by_session: &BgSubsBySession,
    bg_wake_pending: &mut BgWakePending,
    bg_wake_epoch: &mut HashMap<(ProjectRootId, crate::bash_background::TaskIdentity), u64>,
    root: ProjectRootId,
    frame: PushFrame,
    lifecycle_probe: Option<&SubcTestLifecycleProbe>,
) {
    if let Some((root, session, owner)) = process_reliable_push_frame(
        writer_tx,
        metrics,
        routes,
        root_channels,
        session_identity,
        retry_buffer,
        push_buffer,
        completed_tasks,
        root,
        frame,
        lifecycle_probe,
    ) {
        arm_durable_bg_wake(
            metrics,
            bg_sub_by_session,
            bg_wake_pending,
            bg_wake_epoch,
            root,
            session,
            owner,
        );
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn drain_reliable_push_turn(
    writer_tx: &WriterSender,
    metrics: &DispatchPathMetrics,
    routes: &HashMap<RouteChannel, RouteIdentity>,
    root_channels: &HashMap<ProjectRootId, HashSet<RouteChannel>>,
    session_identity: &SessionIdentities,
    retry_buffer: &mut RetryBuffer,
    push_buffer: &mut PushBuffer,
    completed_tasks: &mut CompletedTaskIds,
    bg_sub_by_session: &BgSubsBySession,
    bg_wake_pending: &mut BgWakePending,
    bg_wake_epoch: &mut HashMap<(ProjectRootId, crate::bash_background::TaskIdentity), u64>,
    reliable_rx: &mut mpsc::Receiver<PushEnvelope>,
    first: Option<PushEnvelope>,
    lifecycle_probe: Option<&SubcTestLifecycleProbe>,
) -> (usize, bool) {
    let mut processed = 0;

    if let Some((root, frame)) = first {
        process_reliable_push_and_arm_bg_wake(
            writer_tx,
            metrics,
            routes,
            root_channels,
            session_identity,
            retry_buffer,
            push_buffer,
            completed_tasks,
            bg_sub_by_session,
            bg_wake_pending,
            bg_wake_epoch,
            root,
            frame,
            lifecycle_probe,
        );
        processed += 1;
    }

    while processed < RELIABLE_PUSH_DRAIN_BUDGET {
        let Ok((root, frame)) = reliable_rx.try_recv() else {
            return (processed, false);
        };
        process_reliable_push_and_arm_bg_wake(
            writer_tx,
            metrics,
            routes,
            root_channels,
            session_identity,
            retry_buffer,
            push_buffer,
            completed_tasks,
            bg_sub_by_session,
            bg_wake_pending,
            bg_wake_epoch,
            root,
            frame,
            lifecycle_probe,
        );
        processed += 1;
    }

    let deferred = !reliable_rx.is_empty();
    if deferred {
        metrics
            .reliable_push_budget_deferrals
            .fetch_add(1, Ordering::Relaxed);
    }

    (processed, deferred)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn recover_reliable_ingress(
    writer: &WriterSender,
    metrics: &DispatchPathMetrics,
    executor: &Executor,
    routes: &HashMap<RouteChannel, RouteIdentity>,
    root_channels: &HashMap<ProjectRootId, HashSet<RouteChannel>>,
    identities: &SessionIdentities,
    retry: &mut RetryBuffer,
    buffered: &mut PushBuffer,
    completed: &mut CompletedTaskIds,
    subscriptions: &BgSubsBySession,
    wakes: &mut BgWakePending,
    wake_epochs: &mut HashMap<(ProjectRootId, crate::bash_background::TaskIdentity), u64>,
    probe: Option<&SubcTestLifecycleProbe>,
) {
    let ingress = &metrics.completion_delivery.ingress;
    if ingress.watches_missed.swap(false, Ordering::AcqRel) {
        // Watch subscribers pull their own authenticated pending state. A
        // broadcast wake needs no overflow map of sessions or match payloads.
        for (key, channels) in subscriptions {
            *wake_epochs.entry(key.clone()).or_default() += 1;
            for channel in channels {
                wakes.insert(*channel, BgWakeState::armed(Instant::now()));
            }
        }
    }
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
    recover_ingress_completions(registries, metrics, |root, frame| {
        process_reliable_push_and_arm_bg_wake(
            writer,
            metrics,
            routes,
            root_channels,
            identities,
            retry,
            buffered,
            completed,
            subscriptions,
            wakes,
            wake_epochs,
            root,
            frame,
            probe,
        );
    });
}

fn recover_ingress_completions<'a>(
    registries: impl IntoIterator<
        Item = (
            &'a ProjectRootId,
            &'a crate::bash_background::BgTaskRegistry,
        ),
    >,
    metrics: &DispatchPathMetrics,
    mut push: impl FnMut(ProjectRootId, PushFrame),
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
                        .registries
                        .lock()
                        .unwrap()
                        .insert(root.clone(), registry.clone());
                    let key = ReplayKey {
                        root: root.clone(),
                        principal: owner.principal.clone(),
                        harness: owner.harness.clone(),
                        session: owner.session.clone(),
                    };
                    metrics
                        .completion_delivery
                        .is_settled(root, &completion.task_id)
                        || metrics
                            .completion_delivery
                            .settle(&key, &completion.task_id)
                } else {
                    // Runner delivery can address the recorded owner without a
                    // live route. Keep the marker if its scheduler is full.
                    super::runner_notices::enqueue(registry.clone(), completion.into_push_frame())
                }
            } else {
                push(root.clone(), completion.into_push_frame());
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

#[derive(Default)]
pub(super) struct StatusPushes {
    pending: HashMap<ProjectRootId, PendingStatus>,
    published: HashMap<RouteChannel, u64>,
    awaiting_binds: HashSet<ProjectRootId>,
}

struct PendingStatus {
    order: Option<u64>,
    frame: Option<crate::protocol::StatusChangedFrame>,
    body: Option<Arc<Vec<u8>>>,
    recipients: VecDeque<RouteChannel>,
    cursor: Option<RouteChannel>,
    session: Option<String>,
    queued_recipients: HashSet<RouteChannel>,
}

const STATUS_FANOUT_TURN_BYTES: usize = 1024 * 1024;

impl StatusPushes {
    pub(super) fn awaiting_binds(&mut self, roots: impl Iterator<Item = ProjectRootId>) {
        self.awaiting_binds.clear();
        self.awaiting_binds.extend(roots);
    }

    fn queue(
        &mut self,
        root: ProjectRootId,
        order: Option<u64>,
        frame: crate::protocol::StatusChangedFrame,
    ) {
        // A producer can pause between assigning an envelope order and sending
        // it. Such a late envelope must not replace newer, still-pending state.
        if let (Some(order), Some(pending)) = (order, self.pending.get(&root)) {
            if pending.order.is_some_and(|latest| order <= latest) {
                return;
            }
        }
        // Keep the newest state and resume at the first recipient still waiting,
        // rather than restarting every update at routes already served.
        let cursor = self
            .pending
            .get(&root)
            .and_then(|pending| pending.recipients.front().copied().or(pending.cursor));
        let session = frame.session_id.clone();
        self.pending.insert(
            root,
            PendingStatus {
                order,
                frame: Some(frame),
                body: None,
                recipients: VecDeque::new(),
                cursor,
                session,
                queued_recipients: HashSet::new(),
            },
        );
    }

    pub(super) fn drain_turn(
        &mut self,
        writer: &WriterSender,
        metrics: &DispatchPathMetrics,
        routes: &HashMap<RouteChannel, RouteIdentity>,
        roots: &HashMap<ProjectRootId, HashSet<RouteChannel>>,
    ) {
        // RouteChannel includes the epoch. Forget released routes before another
        // publication turn so neither closed nor reused channels retain state.
        self.published
            .retain(|channel, _| routes.contains_key(channel));
        for (root, pending) in &mut self.pending {
            pending
                .queued_recipients
                .retain(|channel| routes.contains_key(channel));
            if let Some(frame) = pending.frame.take() {
                let envelope = PushFrame::StatusChanged(frame);
                let mut recipients = matching_route_channels(routes, roots, root, &envelope);
                recipients.sort_by_key(|route| (route.channel, route.epoch));
                if let Some(cursor) = pending.cursor {
                    let start = recipients.partition_point(|route| {
                        (route.channel, route.epoch) < (cursor.channel, cursor.epoch)
                    });
                    let len = recipients.len();
                    if len > 0 {
                        recipients.rotate_left(start % len);
                    }
                }
                if !recipients.is_empty() || self.awaiting_binds.contains(root) {
                    let PushFrame::StatusChanged(frame) = envelope else {
                        unreachable!()
                    };
                    let body = crate::status_push::bounded_body(&frame);
                    metrics.record_status_push(root, &body, recipients.len());
                    pending.body = Some(Arc::new(body.bytes));
                    pending.recipients = recipients.into();
                }
            }
            // The ACK may finish after a snapshot was sent to existing routes.
            // Retain only its bounded bytes and session, then select any newly
            // published siblings without sending the snapshot twice to old ones.
            if pending.body.is_some() && pending.recipients.is_empty() {
                let mut recipients = matching_session_route_channels(
                    routes,
                    roots,
                    root,
                    pending.session.as_deref(),
                    false,
                );
                recipients.retain(|channel| !pending.queued_recipients.contains(channel));
                recipients.retain(|channel| {
                    !routes
                        .get(channel)
                        .is_some_and(super::runner_notices::runner_route)
                });
                recipients.sort_by_key(|route| (route.channel, route.epoch));
                pending.recipients = recipients.into();
            }
            let Some(body) = pending.body.as_ref() else {
                continue;
            };
            let wire_bytes = body.len() + subc_protocol::HEADER_LEN;
            let mut spent = 0;
            while let Some(channel) = pending.recipients.front().copied() {
                let live = roots
                    .get(root)
                    .is_some_and(|channels| channels.contains(&channel))
                    && routes.get(&channel).is_some_and(|identity| {
                        &identity.root == root
                            && pending
                                .session
                                .as_ref()
                                .is_none_or(|session| &identity.session == session)
                    });
                if !live {
                    pending.recipients.pop_front();
                    continue;
                }
                if pending.order.is_some_and(|order| {
                    self.published
                        .get(&channel)
                        .is_some_and(|latest| order <= *latest)
                }) {
                    pending.queued_recipients.insert(channel);
                    pending.recipients.pop_front();
                    continue;
                }
                if spent + wire_bytes > STATUS_FANOUT_TURN_BYTES {
                    metrics
                        .status_push_aggregate_limited_total
                        .fetch_add(1, Ordering::Relaxed);
                    break;
                }
                match try_send_shared_push_body(writer, metrics, channel, Arc::clone(body)) {
                    PushSendOutcome::Sent => {
                        pending.queued_recipients.insert(channel);
                        if let Some(order) = pending.order {
                            // The writer's FIFO now owns this snapshot, even if
                            // the socket has not written it yet.
                            self.published.insert(channel, order);
                        }
                        spent += wire_bytes;
                        pending.recipients.pop_front();
                    }
                    PushSendOutcome::Backpressure => break,
                    PushSendOutcome::PermanentFailure => {
                        pending.recipients.pop_front();
                    }
                }
            }
        }
        self.pending.retain(|root, pending| {
            self.awaiting_binds.contains(root)
                || pending.frame.is_some()
                || !pending.recipients.is_empty()
        });
    }
}

pub(super) fn process_lossy_push_frame(
    writer_tx: &WriterSender,
    metrics: &DispatchPathMetrics,
    routes: &HashMap<RouteChannel, RouteIdentity>,
    root_channels: &HashMap<ProjectRootId, HashSet<RouteChannel>>,
    completed_tasks: &CompletedTaskIds,
    root: ProjectRootId,
    frame: PushFrame,
) {
    // An inline result can finish a task without a completion Push reaching
    // this connection. Check the registry before sending a queued reminder.
    if should_drop_lossy_push(completed_tasks, &frame)
        || long_running_task_id(&frame).is_some_and(|task_id| {
            metrics
                .completion_delivery
                .registry(&root)
                .is_some_and(|registry| registry.task_has_published_terminal(task_id))
        })
    {
        if let Some(task_id) = long_running_task_id(&frame) {
            log::debug!(
                "subc attach: dropping stale BashLongRunning Push for completed task {task_id}"
            );
        }
        return;
    }

    let _ = fan_out_lossy_push_frame(writer_tx, metrics, routes, root_channels, &root, &frame);
}

#[cfg(test)]
pub(super) fn process_lossy_push_batch(
    writer_tx: &WriterSender,
    metrics: &DispatchPathMetrics,
    routes: &HashMap<RouteChannel, RouteIdentity>,
    root_channels: &HashMap<ProjectRootId, HashSet<RouteChannel>>,
    completed_tasks: &CompletedTaskIds,
    batch: Vec<PushEnvelope>,
) {
    for (root, frame) in coalesce_push_batch(batch) {
        process_lossy_push_frame(
            writer_tx,
            metrics,
            routes,
            root_channels,
            completed_tasks,
            root,
            frame,
        );
    }
}

pub(super) fn process_lossy_push_envelope_batch(
    writer_tx: &WriterSender,
    metrics: &DispatchPathMetrics,
    routes: &HashMap<RouteChannel, RouteIdentity>,
    root_channels: &HashMap<ProjectRootId, HashSet<RouteChannel>>,
    completed_tasks: &CompletedTaskIds,
    mut batch: Vec<LossyPushEnvelope>,
    statuses: &mut StatusPushes,
) {
    batch.sort_by_key(|(order, _, _)| *order);
    let mut other_frames = Vec::new();
    for (order, root, frame) in batch {
        match frame {
            PushFrame::StatusChanged(status) => statuses.queue(root, Some(order), status),
            frame => other_frames.push((root, frame)),
        }
    }
    for (root, frame) in coalesce_push_batch(other_frames) {
        process_lossy_push_frame(
            writer_tx,
            metrics,
            routes,
            root_channels,
            completed_tasks,
            root,
            frame,
        );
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
    use crate::protocol::{BashLongRunningFrame, BashPatternMatchFrame};

    /// Delay command exit until its background-launch reply has been received.
    /// A terminal launch reply includes command output and acknowledges the task,
    /// leaving no pending completion notice for these tests to send.
    pub(super) struct BackgroundCompletionGate(PathBuf);

    impl BackgroundCompletionGate {
        pub(super) fn new(root: &Path) -> Self {
            Self(root.join("background-completion-release"))
        }

        pub(super) fn command(&self, output: &str) -> String {
            if cfg!(windows) {
                let release = self
                    .0
                    .to_string_lossy()
                    .replace('\\', "/")
                    .replace('\'', "''");
                let output = output.replace('\'', "''");
                format!("while (-not (Test-Path -LiteralPath '{release}')) {{ Start-Sleep -Milliseconds 50 }}; Write-Output '{output}'")
            } else {
                let release = self.0.to_string_lossy().replace('\'', "'\\''");
                let output = output.replace('\'', "'\\''");
                format!(
                    "while [ ! -f '{release}' ]; do sleep 0.05; done; printf '%s\\n' '{output}'"
                )
            }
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

    #[test]
    fn runner_routes_receive_neither_completion_frames_nor_root_broadcasts() {
        let (_dir, root) = test_root("runner-frame-cutover");
        let runner = caller_route(&root, "reserved:broca", "broca");
        let plugin = caller_route(&root, "direct", "opencode");
        let pi = caller_route(&root, "direct", "pi");
        let routes = HashMap::from([
            (route_key(1, 1), runner.clone()),
            (route_key(2, 1), plugin.clone()),
            (route_key(3, 1), pi),
        ]);
        let roots = HashMap::from([(
            root.clone(),
            HashSet::from([route_key(1, 1), route_key(2, 1), route_key(3, 1)]),
        )]);
        for frame in [
            PushFrame::StatusChanged(crate::protocol::StatusChangedFrame::new(None, json!({}))),
            PushFrame::ConfigureWarnings(crate::protocol::ConfigureWarningsFrame::new(
                root.as_path().display().to_string(),
                vec![],
            )),
        ] {
            assert_eq!(
                matching_route_channels(&routes, &roots, &root, &frame)
                    .into_iter()
                    .collect::<HashSet<_>>(),
                HashSet::from([route_key(2, 1), route_key(3, 1)])
            );
        }
        let mut frame = completion_frame_with_session("owned-task", "moved-session");
        if let PushFrame::BashCompleted(frame) = &mut frame {
            frame.launching_identity = Some(runner.task_identity());
        }
        assert!(matching_route_channels(&routes, &roots, &root, &frame).is_empty());
        if let PushFrame::BashCompleted(frame) = &mut frame {
            frame.launching_identity = Some(plugin.task_identity());
        }
        assert_eq!(
            matching_route_channels(&routes, &roots, &root, &frame),
            vec![route_key(2, 1)]
        );
    }

    fn assert_task_notice_isolation(other_principal: &str, other_harness: &str) {
        let (_dir, root) = test_root("task-notice-caller-root");
        let owner = caller_route(&root, "direct", "opencode");
        let other = caller_route(&root, other_principal, other_harness);
        let owner_channel = route_key(1, 1);
        let other_channel = route_key(2, 1);
        let routes = HashMap::from([
            (owner_channel, owner.clone()),
            (other_channel, other.clone()),
        ]);
        let root_channels =
            HashMap::from([(root.clone(), HashSet::from([owner_channel, other_channel]))]);
        let subscriptions = HashMap::from([
            (
                (root.clone(), owner.task_identity()),
                HashSet::from([owner_channel]),
            ),
            (
                (root.clone(), other.task_identity()),
                HashSet::from([other_channel]),
            ),
        ]);
        let metrics = DispatchPathMetrics::new();
        let (writer_tx, mut writer_rx) = mpsc::channel::<WriterFrame>(16);
        let mut retry = RetryBuffer::new();
        let mut buffered = PushBuffer::default();
        let mut completed = CompletedTaskIds::default();
        let mut pending = BgWakePending::new();
        let mut epochs = HashMap::new();
        let mut completion = completion_frame_with_session("owned-task", "moved-session");
        if let PushFrame::BashCompleted(frame) = &mut completion {
            frame.launching_identity = Some(owner.task_identity());
        }
        let mut pattern = BashPatternMatchFrame::new(
            "owned-task",
            "moved-session",
            "watch",
            "ready",
            1,
            "ready",
            true,
        );
        pattern.launching_identity = Some(owner.task_identity());
        for frame in [completion.clone(), PushFrame::BashPatternMatch(pattern)] {
            process_reliable_push_and_arm_bg_wake(
                &writer_tx,
                &metrics,
                &routes,
                &root_channels,
                &SessionIdentities::default(),
                &mut retry,
                &mut buffered,
                &mut completed,
                &subscriptions,
                &mut pending,
                &mut epochs,
                root.clone(),
                frame,
                None,
            );
            assert_eq!(writer_rx.try_recv().unwrap().header.channel, 1);
            assert!(writer_rx.try_recv().is_err());
            assert_eq!(
                pending.keys().copied().collect::<HashSet<_>>(),
                HashSet::from([owner_channel])
            );
        }
        let bg_subs = HashMap::from([
            (
                owner_channel,
                BgSub {
                    corr: 11,
                    ver: PROTOCOL_VERSION,
                    flags: control_flags(),
                    root: root.clone(),
                    session: "moved-session".into(),
                },
            ),
            (
                other_channel,
                BgSub {
                    corr: 22,
                    ver: PROTOCOL_VERSION,
                    flags: control_flags(),
                    root: root.clone(),
                    session: "moved-session".into(),
                },
            ),
        ]);
        emit_bg_event_wakes(&writer_tx, &metrics, &bg_subs, &mut pending);
        let nudge = writer_rx.try_recv().unwrap();
        assert_eq!((nudge.header.channel, nudge.header.corr), (1, 11));
        assert!(writer_rx.try_recv().is_err());

        let mut long = BashLongRunningFrame::new("owned-task", "moved-session", "sleep", 100);
        long.launching_identity = Some(owner.task_identity());
        let result = fan_out_lossy_push_frame(
            &writer_tx,
            &metrics,
            &routes,
            &root_channels,
            &root,
            &PushFrame::BashLongRunning(long),
        );
        assert_eq!(result.sent_frames, 1);
        assert_eq!(writer_rx.try_recv().unwrap().header.channel, 1);
        assert!(writer_rx.try_recv().is_err());

        // The owner disconnects while the other consumer stays bound. Retain the
        // next command's notice by its launch identity, not the last route using
        // the session id. The earlier completion was already delivered.
        let mut completion = completion_frame_with_session("detached-task", "moved-session");
        if let PushFrame::BashCompleted(frame) = &mut completion {
            frame.launching_identity = Some(owner.task_identity());
        }
        let detached_routes = HashMap::from([(other_channel, other.clone())]);
        let detached_channels = HashMap::from([(root.clone(), HashSet::from([other_channel]))]);
        fan_out_reliable_push_frame(
            &writer_tx,
            &metrics,
            &detached_routes,
            &detached_channels,
            &SessionIdentities::default(),
            &mut retry,
            &mut buffered,
            &root,
            &completion,
            None,
        );
        assert!(writer_rx.try_recv().is_err());
        assert_eq!(
            replay_buffered_push_frames(
                &writer_tx,
                &metrics,
                other_channel,
                &mut buffered,
                &ReplayKey::from_identity(&other),
                BindTrust::FirstParty,
                None
            ),
            0
        );
        let reconnect = caller_route(&root, "direct", "opencode");
        assert_eq!(
            replay_buffered_push_frames(
                &writer_tx,
                &metrics,
                route_key(3, 9),
                &mut buffered,
                &ReplayKey::from_identity(&reconnect),
                BindTrust::FirstParty,
                None
            ),
            1
        );
        let replay = writer_rx.try_recv().unwrap();
        assert_eq!((replay.header.channel, replay.header.epoch), (3, 9));
        assert_eq!(
            push_frame_task_id(&replay).as_deref(),
            Some("detached-task")
        );
        assert!(writer_rx.try_recv().is_err());
        assert!(buffered.queues_for_test().is_empty());

        if other_harness == "opencode" {
            buffer_push_frame(
                &metrics,
                &mut buffered,
                ReplayKey::from_identity(&other),
                completion_frame_with_session("legacy-task", "moved-session"),
            );
            assert_eq!(
                replay_buffered_push_frames(
                    &writer_tx,
                    &metrics,
                    route_key(3, 9),
                    &mut buffered,
                    &ReplayKey::from_identity(&reconnect),
                    BindTrust::FirstParty,
                    None
                ),
                1
            );
            assert_eq!(
                push_frame_task_id(&writer_rx.try_recv().unwrap()).as_deref(),
                Some("legacy-task")
            );
        }
    }

    #[test]
    fn plugin_task_notices_isolate_principals_and_reconnect() {
        assert_task_notice_isolation("reserved:prefrontal-core", "opencode");
    }

    #[test]
    fn plugin_task_notices_isolate_harnesses_and_reconnect() {
        assert_task_notice_isolation("reserved:thalamus-harness", "opencode2");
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
                Instant::now() + Duration::from_secs(10),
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

        let root_channels = HashMap::from([(
            root.clone(),
            HashSet::from([route_key(1, 1), route_key(9, 1)]),
        )]);
        let (writer_tx, mut writer_rx) = mpsc::channel::<WriterFrame>(4);
        let result = fan_out_reliable_push_frame(
            &writer_tx,
            &DispatchPathMetrics::new(),
            &routes,
            &root_channels,
            &SessionIdentities::default(),
            &mut RetryBuffer::new(),
            &mut PushBuffer::default(),
            &root,
            &completion,
            None,
        );
        assert_eq!(result.matched_channels, 0);
        assert_eq!(result.sent_frames, 0);
        let notice_metadata = ctx
            .bash_background()
            .notice_metadata(&task_id)
            .expect("notice task must remain registered");
        assert!(
            !notice_metadata.completion_delivered,
            "fan-out consumed completion before notice offer"
        );
        assert!(super::super::runner_notices::enqueue(
            ctx.bash_background().clone(),
            completion
        ));
        let notice = capture
            .receiver
            .recv_timeout(Duration::from_secs(30))
            .unwrap();
        assert_eq!(notice.session, "head-session");
        assert_eq!(
            notice.request["params"]["send_id"],
            format!("aft:bash:{task_id}")
        );
        assert!(
            writer_rx.try_recv().is_err(),
            "neither the head nor run tool route receives a completion frame"
        );
        ctx.bash_background().shutdown();
    }
    use crate::protocol::{ConfigureWarningsFrame, StatusChangedFrame};

    #[cfg(unix)]
    fn busy_status(error_bytes: usize, done: usize) -> StatusChangedFrame {
        use aft_engine::test_bridge::bash_remote::{
            bash_background::push_projection_fixture::busy_root, BusyRootTestExt as _,
        };
        let fixture = busy_root();
        let mut snapshot = aft_engine::test_bridge::display_data::project_status(
            fixture.ctx(),
            fixture.ctx().build_status_snapshot(),
        );
        snapshot["semantic_index"]["error"] = json!("e".repeat(error_bytes));
        snapshot["semantic_index"]["entries_done"] = json!(done);
        StatusChangedFrame::new(None, snapshot)
    }

    #[cfg(unix)]
    #[test]
    fn status_push_serialized_backstop_preserves_fresh_counts() {
        let (_dir, root) = test_root("status-byte-backstop");
        let (routes, roots) = progress_routes(&root, 1);
        let (tx, mut rx) = mpsc::channel(8);
        let mut frame = busy_status(100_000, 41_234);
        frame.snapshot["storage_refusals"]=json!((0..8).map(|i|json!({"code":"unsupported_persisted_format","store":"search_index","path":format!("/root/cache-{i}"),"found":99,"supported":1,"message":"unreadable artifact"})).collect::<Vec<_>>());
        frame.snapshot["storage_refusals_total"] = json!(19);
        frame.snapshot["storage_refusals_omitted"] = json!(11);
        frame.snapshot["storage_refusals_unattributed"] = json!(7);
        frame.snapshot["degraded"] = json!(true);
        let metrics = DispatchPathMetrics::new();
        let first = crate::status_push::bounded_body(&frame);
        assert_eq!(
            first.bytes,
            crate::status_push::bounded_body(&frame).bytes,
            "compaction must be deterministic"
        );
        fan_out_lossy_push_frame(
            &tx,
            &metrics,
            &routes,
            &roots,
            &root,
            &PushFrame::StatusChanged(frame),
        );
        let body = rx.try_recv().expect("an oversized status must still emit");
        assert!(
            body.body().len() <= 16 * 1024,
            "complete status body exceeds 16 KiB: {}",
            body.body().len()
        );
        let value: Value = serde_json::from_slice(body.body()).unwrap();
        assert_eq!(value["snapshot"]["semantic_index"]["entries_done"], 41_234);
        assert_eq!(value["snapshot"]["storage_refusals_total"], 19);
        assert_eq!(value["snapshot"]["storage_refusals_omitted"], 19);
        assert_eq!(value["snapshot"]["storage_refusals_unattributed"], 7);
        assert_eq!(value["snapshot"]["degraded"], true);
        assert_eq!(value["snapshot"]["push_details"]["omitted"], true);
        assert_eq!(value["snapshot"]["push_details"]["read"], "status");
        assert_eq!(
            metrics.snapshot(&HashMap::new())["writer"]["status_push_compacted_total"],
            1
        );
    }

    #[cfg(unix)]
    #[test]
    fn status_push_forty_five_and_ninety_recipients_obey_turn_budget() {
        for count in [45, 90] {
            let (_dir, root) = test_root("status-turn-budget");
            let (routes, roots) = progress_routes(&root, count);
            let (tx, mut rx) = mpsc::channel(256);
            let mut pending = StatusPushes::default();
            let frame = busy_status(12 * 1024, 42_000);
            assert!(
                serde_json::to_vec(&frame).unwrap().len() <= 16 * 1024,
                "fixture must exercise the aggregate bound without invoking the body cap"
            );
            pending.queue(root.clone(), None, frame);
            let metrics = DispatchPathMetrics::new();
            let mut seen = HashSet::new();
            for _ in 0..4 {
                pending.drain_turn(&tx, &metrics, &routes, &roots);
                let mut wire_bytes = 0;
                while let Ok(frame) = rx.try_recv() {
                    wire_bytes += frame.body().len() + subc_protocol::HEADER_LEN;
                    assert!(
                        seen.insert(frame.header.channel),
                        "no route deduplication or duplicate delivery"
                    );
                }
                assert!(
                    wire_bytes <= 1024 * 1024,
                    "{count} recipients exceeded 1 MiB in one turn: {wire_bytes}"
                );
                if pending.pending.is_empty() {
                    break;
                }
            }
            assert_eq!(
                seen.len(),
                usize::from(count),
                "every route must receive the fresh state, including deferred recipients"
            );
            assert!(pending.pending.is_empty());
            let limited = metrics.snapshot(&HashMap::new())["writer"]
                ["status_push_aggregate_limited_total"]
                .as_u64()
                .unwrap();
            assert_eq!(
                limited > 0,
                count == 90,
                "aggregate backstop must be visible in health"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn status_push_full_writer_retains_only_latest_pending_state() {
        let (_dir, root) = test_root("status-pending-latest");
        let (routes, roots) = progress_routes(&root, 1);
        let (tx, mut rx) = mpsc::channel(1);
        let metrics = DispatchPathMetrics::new();
        let blocker = Frame::build(FrameType::Ping, control_flags(), 0, 0, 1, Vec::new()).unwrap();
        assert!(try_enqueue_writer_frame(&tx, &metrics, blocker).is_enqueued());
        let mut pending = StatusPushes::default();
        pending.queue(root.clone(), None, busy_status(0, 1));
        pending.queue(root.clone(), None, busy_status(0, 2));
        pending.drain_turn(&tx, &metrics, &routes, &roots);
        assert_eq!(
            pending.pending.len(),
            1,
            "full writer must retain latest status rather than dropping it"
        );
        assert_eq!(rx.try_recv().unwrap().header.ty, FrameType::Ping);
        pending.queue(root, None, busy_status(0, 3));
        pending.drain_turn(&tx, &metrics, &routes, &roots);
        let frame = rx.try_recv().unwrap();
        let value: Value = serde_json::from_slice(frame.body()).unwrap();
        assert_eq!(value["snapshot"]["semantic_index"]["entries_done"], 3);
        assert!(pending.pending.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn status_push_backstop_counts_json_escaping_not_raw_text() {
        let mut frame = busy_status(0, 43_210);
        frame.snapshot["semantic_index"]["error"] = json!("\u{0000}".repeat(12_000));
        let body = crate::status_push::bounded_body(&frame);
        assert!(
            body.compacted,
            "a raw string below 16 KiB can exceed the serialized budget"
        );
        assert!(body.bytes.len() <= 16 * 1024);
        let decoded: Value = serde_json::from_slice(&body.bytes).unwrap();
        assert_eq!(
            decoded["snapshot"]["semantic_index"]["entries_done"],
            43_210
        );
        assert_eq!(decoded["snapshot"]["push_details"]["read"], "status");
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

    fn progress_routes(
        root: &ProjectRootId,
        count: u16,
    ) -> (
        HashMap<RouteChannel, RouteIdentity>,
        HashMap<ProjectRootId, HashSet<RouteChannel>>,
    ) {
        // Even routes sharing a session must not receive each other's output.
        let routes: HashMap<_, _> = (1..=count)
            .map(|channel| (route_key(channel, 7), route_identity(root, "same-session")))
            .collect();
        let roots = HashMap::from([(root.clone(), routes.keys().copied().collect())]);
        (routes, roots)
    }

    #[test]
    fn progress_routing_only_origin_receives_output() {
        let (_dir, root) = test_root("subc-progress-origin");
        let (routes, roots) = progress_routes(&root, 2);
        let (tx, mut rx) = mpsc::channel(8);
        let result = fan_out_lossy_push_frame(
            &tx,
            &DispatchPathMetrics::new(),
            &routes,
            &roots,
            &root,
            &originated_progress("private output"),
        );
        assert_eq!(
            result.sent_frames, 1,
            "progress must not broadcast to sibling routes"
        );
        assert_eq!(
            result.matched_channels, 1,
            "only the originating route may match"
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
            &CompletedTaskIds::default(),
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
            &CompletedTaskIds::default(),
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
        assert_eq!(
            fan_out_lossy_push_frame(&tx, &metrics, &routes, &roots, &root, &unscoped).sent_frames,
            0
        );
        routes.remove(&route_key(1, 7));
        assert_eq!(
            fan_out_lossy_push_frame(
                &tx,
                &metrics,
                &routes,
                &roots,
                &root,
                &originated_progress("gone")
            )
            .sent_frames,
            0
        );
        routes.insert(route_key(1, 8), route_identity(&root, "same-session"));
        roots.get_mut(&root).unwrap().insert(route_key(1, 8));
        assert_eq!(
            fan_out_lossy_push_frame(
                &tx,
                &metrics,
                &routes,
                &roots,
                &root,
                &originated_progress("old epoch")
            )
            .sent_frames,
            0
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
    fn root_broadcast_pressure_counts_large_status_and_warnings() {
        let (_dir, root) = test_root("subc-broadcast-pressure");
        let (routes, roots) = progress_routes(&root, 50);
        let (tx, _rx) = mpsc::channel(128);
        let metrics = DispatchPathMetrics::new();
        let status = PushFrame::StatusChanged(StatusChangedFrame::new(
            None,
            json!({"detail": "x".repeat(30_000)}),
        ));
        let warnings = PushFrame::ConfigureWarnings(ConfigureWarningsFrame::new(
            "/repo",
            vec![json!({"hint": "x".repeat(30_000)})],
        ));
        let result = fan_out_lossy_push_frame(&tx, &metrics, &routes, &roots, &root, &status);
        assert_eq!(result.sent_frames, 50);
        let result = fan_out_reliable_push_frame(
            &tx,
            &metrics,
            &routes,
            &roots,
            &SessionIdentities::default(),
            &mut HashMap::new(),
            &mut PushBuffer::default(),
            &root,
            &warnings,
            None,
        );
        assert_eq!(result.sent_frames, 50);
        assert_eq!(
            metrics.snapshot(&HashMap::new())["writer"]["root_broadcast_over_1mib_total"],
            2
        );
    }

    #[test]
    #[ignore = "manual serialized-size audit allocates two 64 MiB payloads"]
    fn root_broadcast_body_size_audit() {
        let ctx = test_ctx();
        let status = StatusChangedFrame::new(None, ctx.build_status_snapshot());
        let warnings = ConfigureWarningsFrame::new(
            "/repo",
            vec![json!({
                "kind": "formatter_not_installed", "tool": "biome", "hint": "Install biome."
            })],
        );
        println!(
            "fresh_context_status_bytes={} single_warning_bytes={}",
            serde_json::to_vec(&status).unwrap().len(),
            serde_json::to_vec(&warnings).unwrap().len()
        );
        let mut large_status = StatusChangedFrame::new(None, json!({"detail": ""}));
        let mut large_warnings = ConfigureWarningsFrame::new("/repo", vec![json!({"hint": ""})]);
        let status_overhead = serde_json::to_vec(&large_status).unwrap().len();
        let warning_overhead = serde_json::to_vec(&large_warnings).unwrap().len();
        large_status.snapshot["detail"] = json!("x".repeat(64 * 1024 * 1024 - status_overhead));
        large_warnings.warnings[0]["hint"] = json!("x".repeat(64 * 1024 * 1024 - warning_overhead));
        for (kind, body) in [
            ("status_changed", serde_json::to_vec(&large_status).unwrap()),
            (
                "configure_warnings",
                serde_json::to_vec(&large_warnings).unwrap(),
            ),
        ] {
            assert_eq!(body.len(), 64 * 1024 * 1024);
            println!(
                "{kind}_constructed_body_bytes={} fifty_route_body_bytes={}",
                body.len(),
                body.len() * 50
            );
        }
    }

    #[tokio::test]
    async fn bg_stream_end_waits_for_writer_capacity_instead_of_dropping() {
        let metrics = Arc::new(DispatchPathMetrics::new());
        let (writer_tx, mut writer_rx) = mpsc::channel::<WriterFrame>(1);
        let blocker = Frame::build(FrameType::Ping, control_flags(), 0, 0, 1, Vec::new())
            .expect("build blocker frame");
        assert!(try_enqueue_writer_frame(&writer_tx, &metrics, blocker).is_enqueued());

        let send_tx = writer_tx.clone();
        let send_metrics = Arc::clone(&metrics);
        let send = tokio::spawn(async move {
            send_reliable_bg_stream_end(
                &send_tx,
                &send_metrics,
                route_key(7, 3),
                &BgSub {
                    corr: 41,
                    ver: PROTOCOL_VERSION,
                    flags: control_flags(),
                    root: test_root("bg-stream-end-root").1,
                    session: "stream-end-session".to_string(),
                },
            )
            .await
        });
        tokio::task::yield_now().await;
        assert!(!send.is_finished(), "StreamEnd was dropped on backpressure");

        let first = writer_rx.recv().await.expect("blocker frame");
        assert_eq!(first.header.ty, FrameType::Ping);
        tokio::time::timeout(Duration::from_secs(30), send)
            .await
            .expect("StreamEnd enqueue timed out")
            .expect("StreamEnd task panicked")
            .expect("StreamEnd enqueue failed");
        let terminal = writer_rx.recv().await.expect("StreamEnd frame");
        assert_eq!(terminal.header.ty, FrameType::StreamEnd);
        assert_eq!(terminal.header.channel, 7);
        assert_eq!(terminal.header.epoch, 3);
        assert_eq!(terminal.header.corr, 41);
    }

    #[tokio::test]
    async fn reliable_push_drain_budget_defers_without_reordering() {
        let (_dir, root) = test_root("reliable-budget-root");
        let session = "session-budget".to_string();
        let mut routes = HashMap::new();
        routes.insert(
            route_key(1, 1),
            RouteIdentity::new(Arc::new(RouteIdentityData {
                output_scope: Default::default(),
                root: root.clone(),
                project_root: root.as_path().to_path_buf(),
                harness: "opencode".to_string(),
                session: session.clone(),
                role: super::super::tool_provider::RouteRole::Legacy,
                trust: BindTrust::FirstParty,
                spawn_principal: AuthenticatedPrincipal::FirstParty,
                consumer_elicitation_capable: false,
                held_reply: false,
                held_update: false,
                call_keepalive: false,
                call_yield: false,
                held_release: false,
                tool_result_body: false,
                disabled_tools: Arc::default(),
                run_scope: OnceLock::new(),
                call_mode: subc_protocol::call_mode::CallMode::Classic,
                scope: None,
                made_tool_call: AtomicBool::new(false),
                run_owner: None,
            })),
        );
        let mut root_channels = HashMap::new();
        root_channels.insert(root.clone(), HashSet::from([route_key(1, 1)]));
        let session_identity = SessionIdentities::default();
        let mut retry_buffer = RetryBuffer::new();
        let mut push_buffer = PushBuffer::default();
        let mut completed_tasks = CompletedTaskIds::default();
        let bg_sub_by_session = HashMap::new();
        let mut bg_wake_pending = BgWakePending::new();
        let mut bg_wake_epoch = HashMap::new();
        let metrics = DispatchPathMetrics::new();
        let (writer_tx, mut writer_rx) =
            mpsc::channel::<WriterFrame>(RELIABLE_PUSH_DRAIN_BUDGET + 8);
        let (reliable_tx, mut reliable_rx) =
            mpsc::channel::<PushEnvelope>(RELIABLE_PUSH_DRAIN_BUDGET + 8);
        let total = RELIABLE_PUSH_DRAIN_BUDGET + 3;
        let first = (
            root.clone(),
            completion_frame_with_session("budget-0", &session),
        );
        for index in 1..total {
            reliable_tx
                .try_send((
                    root.clone(),
                    completion_frame_with_session(&format!("budget-{index}"), &session),
                ))
                .expect("queue reliable frame");
        }

        let (processed, deferred_by_budget) = drain_reliable_push_turn(
            &writer_tx,
            &metrics,
            &routes,
            &root_channels,
            &session_identity,
            &mut retry_buffer,
            &mut push_buffer,
            &mut completed_tasks,
            &bg_sub_by_session,
            &mut bg_wake_pending,
            &mut bg_wake_epoch,
            &mut reliable_rx,
            Some(first),
            None,
        );

        assert_eq!(processed, RELIABLE_PUSH_DRAIN_BUDGET);
        assert!(deferred_by_budget);
        assert_eq!(
            metrics
                .reliable_push_budget_deferrals
                .load(Ordering::Relaxed),
            1
        );

        let mut delivered = Vec::new();
        for _ in 0..RELIABLE_PUSH_DRAIN_BUDGET {
            let frame = writer_rx.try_recv().expect("budgeted push frame");
            delivered.push(push_frame_task_id(&frame).expect("push task id"));
        }
        assert_eq!(
            delivered,
            (0..RELIABLE_PUSH_DRAIN_BUDGET)
                .map(|index| format!("budget-{index}"))
                .collect::<Vec<_>>()
        );

        let next_first = reliable_rx.recv().await.expect("deferred reliable frame");
        drain_reliable_push_turn(
            &writer_tx,
            &metrics,
            &routes,
            &root_channels,
            &session_identity,
            &mut retry_buffer,
            &mut push_buffer,
            &mut completed_tasks,
            &bg_sub_by_session,
            &mut bg_wake_pending,
            &mut bg_wake_epoch,
            &mut reliable_rx,
            Some(next_first),
            None,
        );
        let mut deferred = Vec::new();
        while let Ok(frame) = writer_rx.try_recv() {
            deferred.push(push_frame_task_id(&frame).expect("deferred push task id"));
        }
        assert_eq!(deferred, vec!["budget-32", "budget-33", "budget-34"]);
    }

    #[test]
    fn frame_classification_matches_push_delivery_contract() {
        let completion = completion_frame_with_session("done", "session-a");
        assert_eq!(frame_session(&completion), Some("session-a"));
        assert!(frame_is_reliable(&completion));

        let long_running = long_running_frame_with_session("long", "session-b", 42);
        assert_eq!(frame_session(&long_running), Some("session-b"));
        assert!(!frame_is_reliable(&long_running));

        let pattern_match = pattern_match_frame("session-c");
        assert_eq!(frame_session(&pattern_match), Some("session-c"));
        assert!(frame_is_reliable(&pattern_match));
        let (_root_dir, root) = test_root("pattern-match-bg-wake-root");
        assert_eq!(
            durable_bg_session_key(&root, &pattern_match),
            Some((root, "session-c".to_string(), None)),
            "a durable pattern match needs the same repeating bg_events wake as a completion"
        );

        let tagged_warnings = configure_warnings_frame(Some("session-d"));
        assert_eq!(frame_session(&tagged_warnings), Some("session-d"));
        assert!(frame_is_reliable(&tagged_warnings));

        let untagged_warnings = configure_warnings_frame(None);
        assert_eq!(frame_session(&untagged_warnings), None);
        assert!(frame_is_reliable(&untagged_warnings));

        let tagged_status = status_frame_with_session(1, Some("session-e"));
        assert_eq!(frame_session(&tagged_status), Some("session-e"));
        assert!(!frame_is_reliable(&tagged_status));

        let project_status = status_frame(2);
        assert_eq!(frame_session(&project_status), None);
        assert!(!frame_is_reliable(&project_status));

        let progress = progress_frame("request-1", ProgressKind::Stdout, "chunk");
        assert_eq!(frame_session(&progress), None);
        assert!(!frame_is_reliable(&progress));
    }

    #[test]
    fn fan_out_push_frame_routes_session_scoped_and_project_scoped_frames() {
        let (_root_dir, root) = test_root("subc-session-routing-root");
        let (writer_tx, mut writer_rx) = mpsc::channel::<WriterFrame>(8);
        let metrics = DispatchPathMetrics::new();
        let identity1 = route_identity(&root, "session-1");
        let identity2 = route_identity(&root, "session-2");
        let mut routes = HashMap::new();
        routes.insert(route_key(1, 1), identity1.clone());
        routes.insert(route_key(2, 1), identity2.clone());
        let mut root_channels = HashMap::new();
        root_channels.insert(
            root.clone(),
            HashSet::from([route_key(1, 1), route_key(2, 1)]),
        );
        let mut session_identity = SessionIdentities::default();
        session_identity.remember(&identity1);
        session_identity.remember(&identity2);
        let mut retry_buffer = HashMap::new();
        let mut push_buffer = PushBuffer::default();

        let session_result = fan_out_reliable_push_frame(
            &writer_tx,
            &metrics,
            &routes,
            &root_channels,
            &session_identity,
            &mut retry_buffer,
            &mut push_buffer,
            &root,
            &completion_frame_with_session("session-only", "session-1"),
            None,
        );
        assert_eq!(
            session_result,
            FanOutResult {
                matched_channels: 1,
                sent_frames: 1,
            }
        );
        assert!(retry_buffer.is_empty());
        assert!(push_buffer.queues_for_test().is_empty());
        let session_push = writer_rx.try_recv().expect("session push queued");
        assert_eq!(session_push.header.ty, FrameType::Push);
        assert_eq!(session_push.header.channel, 1);
        assert!(
            writer_rx.try_recv().is_err(),
            "session-scoped frame must not broadcast to sibling sessions"
        );

        let project_result = fan_out_lossy_push_frame(
            &writer_tx,
            &metrics,
            &routes,
            &root_channels,
            &root,
            &status_frame(9),
        );
        assert_eq!(
            project_result,
            FanOutResult {
                matched_channels: 2,
                sent_frames: 2,
            }
        );
        let project_channels: HashSet<_> = [
            writer_rx
                .try_recv()
                .expect("first project push")
                .header
                .channel,
            writer_rx
                .try_recv()
                .expect("second project push")
                .header
                .channel,
        ]
        .into_iter()
        .collect();
        assert_eq!(project_channels, HashSet::from([1, 2]));
        assert!(writer_rx.try_recv().is_err());
    }

    #[test]
    fn detached_replay_bounds_the_number_of_session_keys() {
        const KEYS: usize = 256;
        let (_root_dir, root) = test_root("replay-key-count");
        let metrics = DispatchPathMetrics::new();
        let mut push_buffer = PushBuffer::default();
        for index in 0..=KEYS {
            buffer_push_frame(
                &metrics,
                &mut push_buffer,
                ReplayKey {
                    root: root.clone(),
                    principal: Some("direct".into()),
                    harness: "opencode".into(),
                    session: format!("closed-{index}"),
                },
                completion_frame(&format!("task-{index}")),
            );
        }
        assert_eq!(push_buffer.queues_for_test().len(), KEYS);
        assert!(!push_buffer.keys().any(|key| key.session == "closed-0"));
        assert!(push_buffer
            .keys()
            .any(|key| key.session == format!("closed-{KEYS}")));
    }

    #[test]
    fn push_buffer_drops_oldest_per_replay_key() {
        let (_root_dir, root) = test_root("subc-buffer-bound-root");
        let key = ReplayKey {
            root,
            principal: Some("direct".to_string()),
            harness: "opencode".to_string(),
            session: "session-1".to_string(),
        };
        let mut push_buffer = PushBuffer::default();
        let total = PUSH_BUFFER_MAX_PER_KEY + 3;

        for index in 0..total {
            buffer_push_frame(
                &DispatchPathMetrics::new(),
                &mut push_buffer,
                key.clone(),
                completion_frame(&format!("task-{index}")),
            );
        }

        let buffered = push_buffer
            .queues_for_test()
            .get(&key)
            .expect("buffer entry");
        assert_eq!(buffered.len(), PUSH_BUFFER_MAX_PER_KEY);
        let tasks: Vec<String> = buffered
            .iter()
            .filter_map(completion_task)
            .map(str::to_string)
            .collect();
        assert_eq!(tasks.first().map(String::as_str), Some("task-3"));
        assert_eq!(
            tasks.last().map(String::as_str),
            Some(format!("task-{}", total - 1).as_str())
        );
    }

    #[test]
    fn replay_buffered_push_frames_drains_to_bound_channel() {
        let (_root_dir, root) = test_root("subc-buffer-replay-root");
        let key = ReplayKey {
            root,
            principal: Some("direct".to_string()),
            harness: "opencode".to_string(),
            session: "session-1".to_string(),
        };
        let (writer_tx, mut writer_rx) = mpsc::channel::<WriterFrame>(4);
        let metrics = DispatchPathMetrics::new();
        let mut push_buffer = PushBuffer::default();
        buffer_push_frame(
            &DispatchPathMetrics::new(),
            &mut push_buffer,
            key.clone(),
            completion_frame("task-a"),
        );
        buffer_push_frame(
            &DispatchPathMetrics::new(),
            &mut push_buffer,
            key.clone(),
            completion_frame("task-b"),
        );

        let replayed = replay_buffered_push_frames(
            &writer_tx,
            &metrics,
            route_key(3, 1),
            &mut push_buffer,
            &key,
            BindTrust::FirstParty,
            None,
        );

        assert_eq!(replayed, 2);
        assert!(!push_buffer.queues_for_test().contains_key(&key));
        for expected_task in ["task-a", "task-b"] {
            let frame = writer_rx.try_recv().expect("replayed push");
            assert_eq!(frame.header.ty, FrameType::Push);
            assert_eq!(frame.header.channel, 3);
            let body: serde_json::Value = serde_json::from_slice(&frame.body).expect("push body");
            assert_eq!(body["task_id"].as_str(), Some(expected_task));
        }
        assert!(writer_rx.try_recv().is_err());
    }

    #[test]
    fn replay_buffered_push_frames_skips_bash_for_untrusted_route() {
        let (_root_dir, root) = test_root("subc-buffer-replay-untrusted-root");
        let key = ReplayKey {
            root,
            principal: Some("direct".to_string()),
            harness: "mcp".to_string(),
            session: "session-1".to_string(),
        };
        let (writer_tx, mut writer_rx) = mpsc::channel::<WriterFrame>(4);
        let metrics = DispatchPathMetrics::new();
        let mut push_buffer = PushBuffer::default();
        buffer_push_frame(
            &DispatchPathMetrics::new(),
            &mut push_buffer,
            key.clone(),
            completion_frame("task-a"),
        );

        let replayed = replay_buffered_push_frames(
            &writer_tx,
            &metrics,
            route_key(3, 1),
            &mut push_buffer,
            &key,
            BindTrust::Untrusted,
            None,
        );

        assert_eq!(replayed, 0);
        assert!(!push_buffer.queues_for_test().contains_key(&key));
        assert!(writer_rx.try_recv().is_err());
    }

    #[test]
    fn coalesce_push_batch_collapses_lossy_and_preserves_reliable_fifo() {
        let (_root_dir, root) = test_root("subc-coalesce-root");
        let (_other_dir, other_root) = test_root("subc-coalesce-other");

        let output = coalesce_push_batch(vec![
            (root.clone(), status_frame(1)),
            (root.clone(), completion_frame("task-1")),
            (root.clone(), status_frame(2)),
            (root.clone(), completion_frame("task-2")),
            (root.clone(), long_running_frame("long-task", 100)),
            (root.clone(), long_running_frame("long-task", 200)),
            (other_root.clone(), status_frame(9)),
        ]);

        let completion_tasks: Vec<_> = output
            .iter()
            .filter_map(|(_, frame)| completion_task(frame))
            .collect();
        assert_eq!(completion_tasks, vec!["task-1", "task-2"]);

        let root_statuses: Vec<_> = output
            .iter()
            .filter(|(output_root, _)| output_root == &root)
            .filter_map(|(_, frame)| status_seq(frame))
            .collect();
        assert_eq!(root_statuses, vec![2]);

        let other_statuses: Vec<_> = output
            .iter()
            .filter(|(output_root, _)| output_root == &other_root)
            .filter_map(|(_, frame)| status_seq(frame))
            .collect();
        assert_eq!(other_statuses, vec![9]);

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
            status_frame(1),
        );
        enqueue_lossy_push_frame(
            &lossy_tx,
            &lossy_overflow,
            &lossy_seq,
            root.clone(),
            status_frame(2),
        );
        enqueue_lossy_push_frame(
            &lossy_tx,
            &lossy_overflow,
            &lossy_seq,
            root.clone(),
            status_frame(3),
        );

        let mut batch = vec![lossy_rx.try_recv().expect("first lossy frame queued")];
        batch.extend(lossy_overflow.drain());
        batch.sort_by_key(|(order, _, _)| *order);
        let statuses: Vec<_> = coalesce_push_batch(
            batch
                .into_iter()
                .map(|(_, root, frame)| (root, frame))
                .collect(),
        )
        .iter()
        .filter_map(|(_, frame)| status_seq(frame))
        .collect();

        assert_eq!(statuses, vec![3]);
    }

    #[test]
    fn status_push_merges_overflow_created_during_channel_drain() {
        let (_dir, root) = test_root("status-overflow-race");
        let (routes, roots) = progress_routes(&root, 1);
        let (tx, mut rx) = mpsc::channel(8);
        let metrics = DispatchPathMetrics::new();
        let mut statuses = StatusPushes::default();
        let (lossy_tx, mut lossy_rx) = mpsc::channel(1);
        let overflow = LossyOverflow::default();
        let sequence = AtomicU64::new(0);
        let emit = |seq| {
            enqueue_lossy_push_frame(
                &lossy_tx,
                &overflow,
                &sequence,
                root.clone(),
                status_frame(seq),
            );
        };
        emit(0);
        let mut receives = 0;
        let batch = drain_lossy_push_batch_with_hook(&mut lossy_rx, &overflow, || {
            match receives {
                // The channel is full when the producer publishes 2029. Once
                // the consumer frees capacity, the same producer sends 2047.
                0 => emit(2029),
                1 => emit(2047),
                _ => {}
            }
            receives += 1;
        });
        let first_batch_len = batch.len();
        process_lossy_push_envelope_batch(
            &tx,
            &metrics,
            &routes,
            &roots,
            &CompletedTaskIds::default(),
            batch,
            &mut statuses,
        );
        statuses.drain_turn(&tx, &metrics, &routes, &roots);
        let batch = drain_lossy_push_batch(&mut lossy_rx, &overflow);
        process_lossy_push_envelope_batch(
            &tx,
            &metrics,
            &routes,
            &roots,
            &CompletedTaskIds::default(),
            batch,
            &mut statuses,
        );
        statuses.drain_turn(&tx, &metrics, &routes, &roots);
        let mut delivered = Vec::new();
        while let Ok(frame) = rx.try_recv() {
            let value: Value = serde_json::from_slice(frame.body()).unwrap();
            delivered.push(value["snapshot"]["seq"].as_u64().unwrap());
        }
        assert_eq!(
            delivered,
            vec![2047],
            "status publication must not regress across turns"
        );
        assert_eq!(
            first_batch_len, 3,
            "the channel and concurrent overflow belong to one batch"
        );
    }

    #[test]
    fn status_push_rejects_delayed_producer_without_dropping_reliable_frames() {
        let (_dir, root) = test_root("status-delayed-producer");
        let (routes, roots) = progress_routes(&root, 1);
        let (tx, mut rx) = mpsc::channel(8);
        let metrics = DispatchPathMetrics::new();
        let mut statuses = StatusPushes::default();
        let mut completed = CompletedTaskIds::default();
        let (lossy_tx, mut lossy_rx) = mpsc::channel(8);
        let overflow = LossyOverflow::default();
        let sequence = AtomicU64::new(0);

        enqueue_lossy_push_frame_with_hook(
            &lossy_tx,
            &overflow,
            &sequence,
            root.clone(),
            status_frame(2029),
            || {
                // The older producer has an order but has not sent yet. Publish
                // the newer snapshot all the way into the writer before resuming.
                enqueue_lossy_push_frame(
                    &lossy_tx,
                    &overflow,
                    &sequence,
                    root.clone(),
                    status_frame(2047),
                );
                let batch = drain_lossy_push_batch(&mut lossy_rx, &overflow);
                process_lossy_push_envelope_batch(
                    &tx,
                    &metrics,
                    &routes,
                    &roots,
                    &completed,
                    batch,
                    &mut statuses,
                );
                statuses.drain_turn(&tx, &metrics, &routes, &roots);
                assert!(statuses.pending.is_empty());
            },
        );
        let reliable = |task: &str, completed: &mut CompletedTaskIds| {
            process_reliable_push_frame(
                &tx,
                &metrics,
                &routes,
                &roots,
                &SessionIdentities::default(),
                &mut HashMap::new(),
                &mut PushBuffer::default(),
                completed,
                root.clone(),
                completion_frame_with_session(task, "same-session"),
                None,
            );
        };
        reliable("completion-before", &mut completed);
        let batch = drain_lossy_push_batch(&mut lossy_rx, &overflow);
        process_lossy_push_envelope_batch(
            &tx,
            &metrics,
            &routes,
            &roots,
            &completed,
            batch,
            &mut statuses,
        );
        statuses.drain_turn(&tx, &metrics, &routes, &roots);
        reliable("completion-after", &mut completed);
        let delivered: Vec<Value> = std::iter::from_fn(|| rx.try_recv().ok())
            .map(|frame| serde_json::from_slice(frame.body()).unwrap())
            .collect();
        assert_eq!(
            delivered.len(),
            3,
            "only the stale status may be dropped: {delivered:?}"
        );
        assert_eq!(delivered[0]["snapshot"]["seq"], 2047);
        assert_eq!(delivered[1]["task_id"], "completion-before");
        assert_eq!(delivered[2]["task_id"], "completion-after");
    }

    #[test]
    fn status_push_watermarks_follow_channels_and_preserve_pending_latest() {
        let (_dir, root) = test_root("status-watermark-lifetime");
        let (mut routes, mut roots) = progress_routes(&root, 2);
        let channel = route_key(1, 7);
        let other = route_key(2, 7);
        let (tx, mut rx) = mpsc::channel(1);
        let metrics = DispatchPathMetrics::new();
        let mut statuses = StatusPushes::default();
        let queue = |statuses: &mut StatusPushes, order, seq| {
            let PushFrame::StatusChanged(frame) = status_frame(seq) else {
                unreachable!()
            };
            statuses.queue(root.clone(), order, frame);
        };
        queue(&mut statuses, Some(2), 2047);
        statuses.drain_turn(&tx, &metrics, &routes, &roots);
        queue(&mut statuses, Some(1), 2029);
        statuses.drain_turn(&tx, &metrics, &routes, &roots);
        let first = rx.try_recv().unwrap();
        statuses.drain_turn(&tx, &metrics, &routes, &roots);
        let second = rx.try_recv().unwrap();
        assert_ne!(first.header.channel, second.header.channel);
        for frame in [first, second] {
            let value: Value = serde_json::from_slice(frame.body()).unwrap();
            assert_eq!(
                value["snapshot"]["seq"], 2047,
                "stale state replaced pending latest"
            );
        }
        assert_eq!(statuses.published.len(), 2);

        routes.remove(&channel);
        roots.get_mut(&root).unwrap().remove(&channel);
        statuses.drain_turn(&tx, &metrics, &routes, &roots);
        assert!(!statuses.published.contains_key(&channel));
        assert!(statuses.published.contains_key(&other));

        // Reusing a released channel starts a new publication history. A new
        // subscriber may receive an old envelope it has never observed before.
        routes.insert(channel, route_identity(&root, "same-session"));
        roots.get_mut(&root).unwrap().insert(channel);
        queue(&mut statuses, Some(1), 2029);
        statuses.drain_turn(&tx, &metrics, &routes, &roots);
        let frame = rx.try_recv().unwrap();
        assert_eq!(frame.header.channel, channel.channel);
        statuses.drain_turn(&tx, &metrics, &routes, &roots);
        assert!(
            rx.try_recv().is_err(),
            "the still-live channel must reject the stale envelope"
        );

        // Unsequenced callers do not participate in the ordering fence.
        let published = statuses.published.clone();
        queue(&mut statuses, None, 0);
        for _ in 0..2 {
            statuses.drain_turn(&tx, &metrics, &routes, &roots);
            let frame = rx.try_recv().unwrap();
            let value: Value = serde_json::from_slice(frame.body()).unwrap();
            assert_eq!(value["snapshot"]["seq"], 0);
        }
        assert_eq!(statuses.published, published);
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
                fleet_status_client: FleetStatusClient::channel(1).0,
            },
            root.clone(),
        );

        let (returned_tx, returned_rx) = std::sync::mpsc::channel();
        let producer = std::thread::spawn(move || {
            sender(status_frame(1));
            sender(status_frame(2));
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
        assert_eq!(status_seq(&received_frame), Some(1));
        assert!(
            lossy_rx.try_recv().is_err(),
            "full lossy channel should keep later frames in overflow"
        );
        let overflow_batch = lossy_overflow.drain();
        assert_eq!(overflow_batch.len(), 1);
        assert_eq!(overflow_batch[0].1, root);
        assert_eq!(status_seq(&overflow_batch[0].2), Some(2));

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

    #[test]
    fn fan_out_lossy_push_frame_drops_when_writer_is_full_without_blocking() {
        let (_root_dir, root) = test_root("subc-writer-full-root");
        let (writer_tx, mut writer_rx) = mpsc::channel::<WriterFrame>(1);
        let metrics = DispatchPathMetrics::new();
        writer_tx
            .try_send(WriterFrame::plain(
                Frame::build(FrameType::Ping, control_flags(), 0, 0, 1, Vec::new()).unwrap(),
            ))
            .expect("prefill writer queue");

        let mut root_channels = HashMap::new();
        root_channels.insert(root.clone(), HashSet::from([route_key(7, 1)]));

        let routes = HashMap::new();
        let (returned_tx, returned_rx) = std::sync::mpsc::channel();
        let producer = std::thread::spawn(move || {
            let result = fan_out_lossy_push_frame(
                &writer_tx,
                &metrics,
                &routes,
                &root_channels,
                &root,
                &status_frame(1),
            );
            returned_tx.send(result).expect("announce fan-out returned");
        });
        // Hold the queued frame until fan-out returns; this observes dropped
        // backpressure directly rather than using 50 ms as a proxy.
        let result = returned_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("fan-out returned with full writer queue still undrained");
        producer.join().expect("fan-out producer");
        assert_eq!(
            result,
            FanOutResult {
                matched_channels: 1,
                sent_frames: 0,
            }
        );

        let queued = writer_rx
            .try_recv()
            .expect("prefilled frame remains queued");
        assert_eq!(queued.header.ty, FrameType::Ping);
        assert!(
            writer_rx.try_recv().is_err(),
            "push should be dropped on full writer"
        );
    }

    #[test]
    fn lossy_fanout_shares_one_body_and_stamps_each_route_header() {
        const MATCHING_ROUTES: usize = 8;

        let (_root_dir, root) = test_root("subc-shared-lossy-body-root");
        let frame = PushFrame::StatusChanged(StatusChangedFrame::new(
            None,
            json!({"detail": "x".repeat(4 * 1024)}),
        ));
        let expected_body = serde_json::to_vec(&frame).expect("serialize status Push frame");
        let routes = HashMap::new();
        let expected_headers: HashSet<_> = (1..=MATCHING_ROUTES)
            .map(|channel| route_key(channel as u16, (channel * 10) as u32))
            .collect();
        let mut root_channels = HashMap::new();
        root_channels.insert(root.clone(), expected_headers.clone());
        let (writer_tx, mut writer_rx) = mpsc::channel::<WriterFrame>(MATCHING_ROUTES);
        let metrics = DispatchPathMetrics::new();

        assert_eq!(
            fan_out_lossy_push_frame(&writer_tx, &metrics, &routes, &root_channels, &root, &frame,),
            FanOutResult {
                matched_channels: MATCHING_ROUTES,
                sent_frames: MATCHING_ROUTES,
            }
        );

        let mut seen_headers = HashSet::new();
        for index in 0..MATCHING_ROUTES {
            let queued = writer_rx.try_recv().expect("queued Push frame");
            if index == 0 {
                assert_eq!(
                    queued.shared_push_body_strong_count(),
                    Some(MATCHING_ROUTES),
                    "all route frames must retain the same payload allocation"
                );
            }
            assert_eq!(queued.frame().header.ty, FrameType::Push);
            assert_eq!(queued.body(), expected_body.as_slice());
            seen_headers.insert(RouteChannel {
                channel: queued.frame().header.channel,
                epoch: queued.frame().header.epoch,
            });
        }
        assert_eq!(seen_headers, expected_headers);
    }

    #[test]
    fn reliable_push_backpressure_buffers_and_retries_on_tick() {
        let (_root_dir, root) = test_root("subc-retry-buffer-root");
        let identity = route_identity(&root, "session-1");
        let key = ReplayKey::from_identity(&identity);
        let mut routes = HashMap::new();
        routes.insert(route_key(9, 1), identity.clone());
        let mut root_channels = HashMap::new();
        root_channels.insert(root.clone(), HashSet::from([route_key(9, 1)]));
        let mut session_identity = SessionIdentities::default();
        session_identity.remember(&identity);
        let mut retry_buffer = HashMap::new();
        let mut push_buffer = PushBuffer::default();
        let (writer_tx, mut writer_rx) = mpsc::channel::<WriterFrame>(1);
        let metrics = DispatchPathMetrics::new();
        writer_tx
            .try_send(WriterFrame::plain(
                Frame::build(FrameType::Ping, control_flags(), 0, 0, 1, Vec::new()).unwrap(),
            ))
            .expect("prefill writer queue");

        let result = fan_out_reliable_push_frame(
            &writer_tx,
            &metrics,
            &routes,
            &root_channels,
            &session_identity,
            &mut retry_buffer,
            &mut push_buffer,
            &root,
            &completion_frame("retry-task"),
            None,
        );

        assert_eq!(
            result,
            FanOutResult {
                matched_channels: 1,
                sent_frames: 0,
            }
        );
        assert!(push_buffer.queues_for_test().is_empty());
        assert_eq!(
            retry_buffer.get(&route_key(9, 1)).map(VecDeque::len),
            Some(1)
        );
        assert_eq!(&retry_buffer[&route_key(9, 1)][0].0, &key);

        let queued = writer_rx.try_recv().expect("prefilled frame");
        assert_eq!(queued.header.ty, FrameType::Ping);
        assert_eq!(
            drain_retry_buffer_for_channel(
                &writer_tx,
                &metrics,
                route_key(9, 1),
                &mut retry_buffer
            ),
            1
        );
        let retried = writer_rx.try_recv().expect("retried reliable push");
        assert_eq!(retried.header.ty, FrameType::Push);
        assert_eq!(retried.header.channel, 9);
        assert_eq!(push_frame_task_id(&retried).as_deref(), Some("retry-task"));
        assert!(!retry_buffer.contains_key(&route_key(9, 1)));
    }

    #[test]
    fn reliable_push_fifo_gates_new_frames_behind_retry_buffer() {
        let (_root_dir, root) = test_root("subc-retry-fifo-root");
        let identity = route_identity(&root, "session-1");
        let mut routes = HashMap::new();
        routes.insert(route_key(9, 1), identity.clone());
        let mut root_channels = HashMap::new();
        root_channels.insert(root.clone(), HashSet::from([route_key(9, 1)]));
        let mut session_identity = SessionIdentities::default();
        session_identity.remember(&identity);
        let mut retry_buffer = HashMap::new();
        let mut push_buffer = PushBuffer::default();
        let (writer_tx, mut writer_rx) = mpsc::channel::<WriterFrame>(1);
        let metrics = DispatchPathMetrics::new();
        writer_tx
            .try_send(WriterFrame::plain(
                Frame::build(FrameType::Ping, control_flags(), 0, 0, 1, Vec::new()).unwrap(),
            ))
            .expect("prefill writer queue");

        let first = completion_frame("fifo-1");
        let second = completion_frame("fifo-2");
        let _ = fan_out_reliable_push_frame(
            &writer_tx,
            &metrics,
            &routes,
            &root_channels,
            &session_identity,
            &mut retry_buffer,
            &mut push_buffer,
            &root,
            &first,
            None,
        );
        let queued = writer_rx.try_recv().expect("free writer capacity");
        assert_eq!(queued.header.ty, FrameType::Ping);

        let _ = fan_out_reliable_push_frame(
            &writer_tx,
            &metrics,
            &routes,
            &root_channels,
            &session_identity,
            &mut retry_buffer,
            &mut push_buffer,
            &root,
            &second,
            None,
        );
        assert!(
            writer_rx.try_recv().is_err(),
            "second reliable frame must not bypass pending retry frame"
        );
        let queued_tasks: Vec<_> = retry_buffer[&route_key(9, 1)]
            .iter()
            .filter_map(|(_, frame)| completion_task(frame))
            .collect();
        assert_eq!(queued_tasks, vec!["fifo-1", "fifo-2"]);

        assert_eq!(
            drain_retry_buffer_for_channel(
                &writer_tx,
                &metrics,
                route_key(9, 1),
                &mut retry_buffer
            ),
            1
        );
        let first_sent = writer_rx.try_recv().expect("first reliable push");
        assert_eq!(push_frame_task_id(&first_sent).as_deref(), Some("fifo-1"));
        assert_eq!(
            drain_retry_buffer_for_channel(
                &writer_tx,
                &metrics,
                route_key(9, 1),
                &mut retry_buffer
            ),
            1
        );
        let second_sent = writer_rx.try_recv().expect("second reliable push");
        assert_eq!(push_frame_task_id(&second_sent).as_deref(), Some("fifo-2"));
        assert!(!retry_buffer.contains_key(&route_key(9, 1)));
    }

    #[test]
    fn replay_buffered_push_frames_drains_incrementally_on_backpressure() {
        let (_root_dir, root) = test_root("subc-incremental-replay-root");
        let key = ReplayKey {
            root,
            principal: Some("direct".to_string()),
            harness: "opencode".to_string(),
            session: "session-1".to_string(),
        };
        let (writer_tx, mut writer_rx) = mpsc::channel::<WriterFrame>(2);
        let metrics = DispatchPathMetrics::new();
        writer_tx
            .try_send(WriterFrame::plain(
                Frame::build(FrameType::Ping, control_flags(), 0, 0, 1, Vec::new()).unwrap(),
            ))
            .expect("prefill writer queue");
        let mut push_buffer = PushBuffer::default();
        for task in ["replay-1", "replay-2", "replay-3"] {
            buffer_push_frame(
                &DispatchPathMetrics::new(),
                &mut push_buffer,
                key.clone(),
                completion_frame(task),
            );
        }

        assert_eq!(
            replay_buffered_push_frames(
                &writer_tx,
                &metrics,
                route_key(4, 1),
                &mut push_buffer,
                &key,
                BindTrust::FirstParty,
                None
            ),
            1
        );
        assert_eq!(
            push_buffer.queues_for_test().get(&key).map(VecDeque::len),
            Some(2)
        );
        let remaining: Vec<_> = push_buffer.queues_for_test()[&key]
            .iter()
            .filter_map(completion_task)
            .collect();
        assert_eq!(remaining, vec!["replay-2", "replay-3"]);

        let queued = writer_rx.try_recv().expect("prefilled frame");
        assert_eq!(queued.header.ty, FrameType::Ping);
        let first = writer_rx.try_recv().expect("first replayed push");
        assert_eq!(push_frame_task_id(&first).as_deref(), Some("replay-1"));

        assert_eq!(
            replay_buffered_push_frames(
                &writer_tx,
                &metrics,
                route_key(4, 1),
                &mut push_buffer,
                &key,
                BindTrust::FirstParty,
                None
            ),
            2
        );
        let second = writer_rx.try_recv().expect("second replayed push");
        let third = writer_rx.try_recv().expect("third replayed push");
        assert_eq!(push_frame_task_id(&second).as_deref(), Some("replay-2"));
        assert_eq!(push_frame_task_id(&third).as_deref(), Some("replay-3"));
        assert!(!push_buffer.queues_for_test().contains_key(&key));
    }

    #[test]
    fn goodbye_migrates_retry_buffer_into_detach_replay() {
        let (_root_dir, root) = test_root("subc-goodbye-migration-root");
        let key = ReplayKey {
            root,
            principal: Some("direct".to_string()),
            harness: "opencode".to_string(),
            session: "session-1".to_string(),
        };
        let mut retry_buffer = HashMap::new();
        buffer_retry_frame(
            &DispatchPathMetrics::new(),
            &mut retry_buffer,
            route_key(5, 1),
            key.clone(),
            completion_frame("migrated-task"),
        );
        let mut push_buffer = PushBuffer::default();

        assert_eq!(
            migrate_retry_buffer_to_push_buffer(
                &DispatchPathMetrics::new(),
                &mut retry_buffer,
                route_key(5, 1),
                &mut push_buffer
            ),
            1
        );

        assert!(!retry_buffer.contains_key(&route_key(5, 1)));
        assert_eq!(
            push_buffer.queues_for_test().get(&key).map(VecDeque::len),
            Some(1)
        );
        assert_eq!(
            completion_task(&push_buffer.queues_for_test()[&key][0]),
            Some("migrated-task")
        );
    }

    #[test]
    fn permanent_push_send_failure_is_dropped_not_retried_forever() {
        let (_root_dir, root) = test_root("subc-permanent-failure-root");
        let key = ReplayKey {
            root,
            principal: Some("direct".to_string()),
            harness: "opencode".to_string(),
            session: "session-1".to_string(),
        };
        let (writer_tx, writer_rx) = mpsc::channel::<WriterFrame>(1);
        let metrics = DispatchPathMetrics::new();
        drop(writer_rx);

        let mut push_buffer = PushBuffer::default();
        buffer_push_frame(
            &DispatchPathMetrics::new(),
            &mut push_buffer,
            key.clone(),
            completion_frame("closed-replay"),
        );
        assert_eq!(
            replay_buffered_push_frames(
                &writer_tx,
                &metrics,
                route_key(4, 1),
                &mut push_buffer,
                &key,
                BindTrust::FirstParty,
                None
            ),
            0
        );
        assert!(!push_buffer.queues_for_test().contains_key(&key));

        let mut retry_buffer = HashMap::new();
        buffer_retry_frame(
            &DispatchPathMetrics::new(),
            &mut retry_buffer,
            route_key(4, 1),
            key,
            completion_frame("closed-retry"),
        );
        assert_eq!(
            drain_retry_buffer_for_channel(
                &writer_tx,
                &metrics,
                route_key(4, 1),
                &mut retry_buffer
            ),
            0
        );
        assert!(!retry_buffer.contains_key(&route_key(4, 1)));
    }

    #[test]
    fn completed_task_suppresses_stale_long_running_lossy_push() {
        let mut completed_tasks = CompletedTaskIds::default();
        assert!(!should_drop_lossy_push(
            &completed_tasks,
            &long_running_frame("stale-task", 100)
        ));

        completed_tasks.remember("stale-task");

        assert!(should_drop_lossy_push(
            &completed_tasks,
            &long_running_frame("stale-task", 200)
        ));
        assert!(!should_drop_lossy_push(
            &completed_tasks,
            &long_running_frame("other-task", 200)
        ));
    }

    #[cfg(unix)]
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
        let id = start_with_launch(
            &registry,
            dir.path(),
            launch,
            crate::bash_background::HardKill::After(Duration::from_secs(30)),
        );
        server.wait_for_requests("exec.run", 1).await;
        let (tx, mut rx) = mpsc::channel(8);
        let metrics = DispatchPathMetrics::new();
        metrics
            .completion_delivery
            .registries
            .lock()
            .unwrap()
            .insert(root.clone(), registry.clone());
        let route = route_identity(&root, "session");
        let routes = HashMap::from([(route_key(1, 1), route.clone())]);
        let roots = HashMap::from([(root.clone(), HashSet::from([route_key(1, 1)]))]);
        let mut completed = CompletedTaskIds::default();
        let deliver = |frame| {
            let _no_task_state = forbid_task_state_locks_for_test();
            process_lossy_push_frame(
                &tx,
                &metrics,
                &routes,
                &roots,
                &completed,
                root.clone(),
                frame,
            );
        };
        deliver(long_running_frame_with_session(&id, "session", 600_000));
        assert!(
            rx.try_recv().is_ok(),
            "a reminder for a live runon task must reach its route"
        );
        let queued = long_running_frame_with_session(&id, "session", 1_200_000);

        server.output_gate().notify_one();
        server.completion_gate().notify_one();
        remote_worker_exited(&id).await;
        let result = registry.status(&id, "session", None, None, 8192).unwrap();
        assert!(result.info.status.is_terminal());
        assert_eq!(result.exit_code, Some(0));
        assert!(result.output_preview.contains("started"));
        // No completion Push has reached dispatch, so its completed-id cache is empty.
        deliver(queued);
        assert!(
            rx.try_recv().is_err(),
            "dispatch sent a queued reminder after the inline result"
        );

        let mut session_identities = SessionIdentities::default();
        session_identities.remember(&route);
        let mut pattern = pattern_match_frame("session");
        if let PushFrame::BashPatternMatch(frame) = &mut pattern {
            frame.task_id.clone_from(&id);
        }
        for frame in [completion_frame_with_session(&id, "session"), pattern] {
            let expected = serde_json::to_value(&frame).unwrap();
            let _no_task_state = forbid_task_state_locks_for_test();
            let _ = process_reliable_push_frame(
                &tx,
                &metrics,
                &routes,
                &roots,
                &session_identities,
                &mut HashMap::new(),
                &mut PushBuffer::default(),
                &mut completed,
                root.clone(),
                frame,
                None,
            );
            let delivered: Value = serde_json::from_slice(
                rx.try_recv()
                    .expect("terminal observations still dispatch")
                    .body(),
            )
            .unwrap();
            assert_eq!(delivered, expected);
        }
    }

    #[test]
    fn arm_bg_wake_bumps_epoch_even_when_channel_is_already_pending() {
        let (_root_dir, root) = test_root("subc-bg-wake-epoch-root");
        let session = route_identity(&root, "session-1").task_identity();
        let key = (root.clone(), session.clone());
        let channel = route_key(7, 1);
        let metrics = DispatchPathMetrics::new();
        let mut bg_wake_pending =
            BgWakePending::from([(channel, BgWakeState::armed(Instant::now()))]);
        let mut bg_wake_epoch = HashMap::from([(key.clone(), 41_u64)]);

        arm_bg_wake(
            root,
            session,
            channel,
            &mut bg_wake_pending,
            &mut bg_wake_epoch,
            &metrics,
        );

        assert_eq!(bg_wake_pending.len(), 1);
        assert!(bg_wake_pending.contains_key(&channel));
        assert_eq!(bg_wake_epoch.get(&key).copied(), Some(42));
    }

    #[test]
    fn dropped_nudge_is_rearmed_with_backoff_until_pending_is_cleared() {
        let (_root_dir, root) = test_root("subc-bg-dropped-nudge-root");
        let session = "session-1".to_string();
        let channel = route_key(7, 1);
        let metrics = DispatchPathMetrics::new();
        let bg_subs = HashMap::from([(
            channel,
            BgSub {
                corr: 701,
                ver: PROTOCOL_VERSION,
                flags: control_flags(),
                root,
                session,
            },
        )]);
        let now = Instant::now();
        let mut bg_wake_pending = BgWakePending::from([(channel, BgWakeState::armed(now))]);
        let (writer_tx, mut writer_rx) = mpsc::channel::<WriterFrame>(4);

        emit_bg_event_wakes_at(&writer_tx, &metrics, &bg_subs, &mut bg_wake_pending, now);
        let _dropped = writer_rx.try_recv().expect("first nudge to discard");

        emit_bg_event_wakes_at(
            &writer_tx,
            &metrics,
            &bg_subs,
            &mut bg_wake_pending,
            now + Duration::from_millis(999),
        );
        assert!(writer_rx.try_recv().is_err(), "retry ran before backoff");

        emit_bg_event_wakes_at(
            &writer_tx,
            &metrics,
            &bg_subs,
            &mut bg_wake_pending,
            now + Duration::from_secs(1),
        );
        let rearmed = writer_rx.try_recv().expect("rearmed nudge");
        assert_eq!(rearmed.header.corr, 701);
        assert_eq!(metrics.bg_wake_rearm_total(), 1);

        emit_bg_event_wakes_at(
            &writer_tx,
            &metrics,
            &bg_subs,
            &mut bg_wake_pending,
            now + Duration::from_millis(2_999),
        );
        assert!(
            writer_rx.try_recv().is_err(),
            "second retry ignored backoff"
        );
        emit_bg_event_wakes_at(
            &writer_tx,
            &metrics,
            &bg_subs,
            &mut bg_wake_pending,
            now + Duration::from_secs(3),
        );
        writer_rx.try_recv().expect("second rearmed nudge");
        assert_eq!(metrics.bg_wake_rearm_total(), 2);
    }

    #[test]
    fn duplicate_session_subscriptions_emit_each_route_correlation() {
        let (_root_dir, root) = test_root("subc-bg-duplicate-session-root");
        let session = "shared-session".to_string();
        let key = (
            root.clone(),
            route_identity(&root, &session).task_identity(),
        );
        let route_a = route_key(17, 1);
        let route_b = route_key(23, 4);
        let metrics = DispatchPathMetrics::new();
        let mut bg_sub_by_session =
            HashMap::from([(key.clone(), HashSet::from([route_a, route_b]))]);
        let mut bg_wake_pending = BgWakePending::new();
        let mut bg_wake_epoch = HashMap::new();

        arm_durable_bg_wake(
            &metrics,
            &bg_sub_by_session,
            &mut bg_wake_pending,
            &mut bg_wake_epoch,
            root.clone(),
            session.clone(),
            None,
        );
        assert_eq!(bg_wake_pending.len(), 2);
        assert!(bg_wake_pending.contains_key(&route_a));
        assert!(bg_wake_pending.contains_key(&route_b));
        assert_eq!(bg_wake_epoch.get(&key).copied(), Some(1));

        let bg_subs = HashMap::from([
            (
                route_a,
                BgSub {
                    corr: 1701,
                    ver: PROTOCOL_VERSION,
                    flags: control_flags(),
                    root: root.clone(),
                    session: session.clone(),
                },
            ),
            (
                route_b,
                BgSub {
                    corr: 2304,
                    ver: PROTOCOL_VERSION,
                    flags: control_flags(),
                    root: root.clone(),
                    session: session.clone(),
                },
            ),
        ]);
        let (writer_tx, mut writer_rx) = mpsc::channel::<WriterFrame>(4);
        emit_bg_event_wakes(&writer_tx, &metrics, &bg_subs, &mut bg_wake_pending);
        let emitted: HashSet<_> = [
            writer_rx.try_recv().expect("first duplicate-session wake"),
            writer_rx.try_recv().expect("second duplicate-session wake"),
        ]
        .into_iter()
        .map(|frame| {
            (
                route_key(frame.header.channel, frame.header.epoch),
                frame.header.corr,
            )
        })
        .collect();
        assert_eq!(emitted, HashSet::from([(route_a, 1701), (route_b, 2304)]));

        remove_bg_subscription_index(&mut bg_sub_by_session, route_b, None);
        assert_eq!(bg_sub_by_session.get(&key), Some(&HashSet::from([route_a])));
    }

    #[test]
    fn stale_maintenance_epoch_does_not_clear_newer_bg_wake() {
        let (_root_dir, root) = test_root("subc-bg-wake-stale-root");
        let session = route_identity(&root, "session-1").task_identity();
        let key = (root.clone(), session.clone());
        let channel = route_key(8, 1);
        let metrics = DispatchPathMetrics::new();
        let mut bg_sub_by_session = HashMap::new();
        bg_sub_by_session.insert(key.clone(), HashSet::from([channel]));
        let mut bg_wake_pending = BgWakePending::new();
        let mut bg_wake_epoch = HashMap::new();

        arm_bg_wake(
            root.clone(),
            session.clone(),
            channel,
            &mut bg_wake_pending,
            &mut bg_wake_epoch,
            &metrics,
        );
        let epoch_at_submit = bg_wake_epoch[&key];
        arm_bg_wake(
            root.clone(),
            session.clone(),
            channel,
            &mut bg_wake_pending,
            &mut bg_wake_epoch,
            &metrics,
        );

        clear_stale_bg_wakes_for_empty_sessions(
            &root,
            &[(session, epoch_at_submit)],
            &bg_sub_by_session,
            &mut bg_wake_pending,
            &bg_wake_epoch,
        );

        assert!(bg_wake_pending.contains_key(&channel));
        assert_eq!(bg_wake_epoch.get(&key).copied(), Some(epoch_at_submit + 1));
    }

    #[test]
    fn matching_maintenance_epoch_clears_genuinely_stale_bg_wake() {
        let (_root_dir, root) = test_root("subc-bg-wake-clear-root");
        let session = route_identity(&root, "session-1").task_identity();
        let key = (root.clone(), session.clone());
        let channel = route_key(9, 1);
        let metrics = DispatchPathMetrics::new();
        let mut bg_sub_by_session = HashMap::new();
        bg_sub_by_session.insert(key.clone(), HashSet::from([channel]));
        let mut bg_wake_pending = BgWakePending::new();
        let mut bg_wake_epoch = HashMap::new();

        arm_bg_wake(
            root.clone(),
            session.clone(),
            channel,
            &mut bg_wake_pending,
            &mut bg_wake_epoch,
            &metrics,
        );
        let epoch_at_submit = bg_wake_epoch[&key];

        clear_stale_bg_wakes_for_empty_sessions(
            &root,
            &[(session, epoch_at_submit)],
            &bg_sub_by_session,
            &mut bg_wake_pending,
            &bg_wake_epoch,
        );

        assert!(!bg_wake_pending.contains_key(&channel));
    }

    #[test]
    fn completed_bg_wake_without_subscription_records_rate_and_miss_log() {
        let (_root_dir, root) = test_root("subc-bg-wake-miss-root");
        let metrics = DispatchPathMetrics::new();
        let mut bg_wake_pending = BgWakePending::new();
        let mut bg_wake_epoch = HashMap::new();
        super::super::health::take_bg_observability_logs_for_test();

        arm_durable_bg_wake(
            &metrics,
            &HashMap::new(),
            &mut bg_wake_pending,
            &mut bg_wake_epoch,
            root.clone(),
            "session-without-subscription".to_string(),
            None,
        );

        assert_eq!(metrics.bg_arm_misses_60s_total(), 1);
        assert!(bg_wake_pending.is_empty());
        assert!(bg_wake_epoch.is_empty());
        assert_eq!(
            super::super::health::take_bg_observability_logs_for_test(),
            vec![format!(
                "subc bg wake: arm MISS root={} session=session-without-subscription live_root_subscriptions=0 suppressed=0",
                root.as_path().display()
            )]
        );
    }
}

#[cfg(test)]
mod reliable_eviction_tests {
    use super::*;

    #[test]
    fn reliable_buffer_eviction_is_counted_and_preserves_fifo_of_survivors() {
        let before = RELIABLE_PUSH_EVICTIONS.load(Ordering::Relaxed);
        let mut queue = VecDeque::new();
        for number in 0..=PUSH_BUFFER_MAX_PER_KEY {
            bounded_push_back(&mut queue, number);
        }
        assert_eq!(queue.len(), PUSH_BUFFER_MAX_PER_KEY);
        assert_eq!(queue.front(), Some(&1));
        assert!(RELIABLE_PUSH_EVICTIONS.load(Ordering::Relaxed) > before);
    }
}
