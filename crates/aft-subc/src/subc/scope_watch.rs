//! Scope lifecycle subscriptions on AFT's existing registered connection.
use super::*;
use futures_util::future::{BoxFuture, FutureExt, Shared};
use subc_client_rs::{ScopeWatchEvent, ScopeWatchSelector};
use subc_protocol::scope::ScopeStamp;

pub type Key = (String, String, u64);
const SELECTORS_PER_WATCH: usize = 256;
const WATCHES_PER_CONNECTION: usize = 16;
pub(super) const BACKSTOP: Duration = Duration::from_secs(5 * 60);
pub(super) const VERIFY_INTERVAL: Duration = Duration::from_secs(15 * 60);
pub(super) const DEBOUNCE: Duration = Duration::from_millis(50);

/// A fixed window coalesces mutation hints without postponing reads forever
/// when calls keep arriving. Explicit end cleanup can request an immediate read.
pub(super) struct Refresh {
    pub(super) at: Option<tokio::time::Instant>,
    full: bool,
}
impl Refresh {
    pub(super) fn new() -> Self {
        Self {
            at: Some(tokio::time::Instant::now()),
            full: true,
        }
    }
    pub(super) fn changed(&mut self) {
        self.at
            .get_or_insert(tokio::time::Instant::now() + DEBOUNCE);
    }
    pub(super) fn immediate(&mut self) {
        self.at = Some(tokio::time::Instant::now());
        self.full = true;
    }
    pub(super) fn done(&mut self) {
        self.at = None;
        self.full = false;
    }
    /// What a due read must cover. Every way a task joins the shell inventory
    /// publishes a shell revision after the task is findable, so an unchanged
    /// revision means the last successful read still holds. An explicit read,
    /// or a shell read that failed last time, always reads everything.
    pub(super) fn census(&self, previous: &Inventory, read: [u64; 4], now: [u64; 4]) -> Census {
        let shell = Source::Shell.index();
        if self.full || previous.failed.contains(&shell) || read[shell] != now[shell] {
            Census::Full
        } else {
            Census::KeepShell
        }
    }
    pub(super) fn due(&self) -> bool {
        self.at.is_some_and(|at| at <= tokio::time::Instant::now())
    }
}

/// Spread verification across a quarter-hour instead of probing all healthy
/// selectors on one timer tick. A delayed worker never catches up in a burst.
#[derive(Default)]
pub(super) struct Verifications {
    due: std::collections::BTreeMap<Key, tokio::time::Instant>,
    active: HashSet<Key>,
    slot: Option<tokio::time::Instant>,
}
impl Verifications {
    pub(super) fn reconcile(&mut self, keys: &HashSet<Key>, held: &HashMap<Key, ScopeStamp>) {
        self.due.retain(|key, _| held.contains_key(key));
        self.active = keys.clone();
        if keys.is_empty() {
            self.slot = None;
            return;
        }
        let mut keys: Vec<_> = keys.iter().cloned().collect();
        keys.sort();
        let spacing = VERIFY_INTERVAL / keys.len() as u32;
        let now = tokio::time::Instant::now();
        // When another epoch of an already-watched scope gains local state,
        // it inherits that scope's next verification time.
        let mut not_before: HashMap<(String, String), tokio::time::Instant> = HashMap::new();
        for (key, due) in &self.due {
            not_before
                .entry((key.0.clone(), key.1.clone()))
                .and_modify(|latest| *latest = (*latest).max(*due))
                .or_insert(*due);
        }
        for (index, key) in keys.into_iter().enumerate() {
            let phase = now + spacing * (index as u32 + 1);
            let next = not_before
                .get(&(key.0.clone(), key.1.clone()))
                .map_or(phase, |due| phase.max(*due));
            self.due.entry(key).or_insert(next);
        }
    }
    pub(super) fn deadline(&self) -> Option<tokio::time::Instant> {
        self.due
            .iter()
            .filter(|(key, _)| self.active.contains(*key))
            .map(|(_, due)| *due)
            .min()
            .map(|due| self.slot.map_or(due, |slot| due.max(slot)))
    }
    pub(super) fn take_due(&mut self) -> Option<Key> {
        let now = tokio::time::Instant::now();
        if self.deadline()? > now {
            return None;
        }
        let key = self
            .due
            .iter()
            .filter(|(key, _)| self.active.contains(*key))
            .min_by_key(|(_, due)| *due)?
            .0
            .clone();
        self.due.insert(key.clone(), now + VERIFY_INTERVAL);
        self.slot = Some(now + VERIFY_INTERVAL / self.active.len() as u32);
        Some(key)
    }
    pub(super) fn verified(&mut self, keys: impl Iterator<Item = Key>) {
        let next = tokio::time::Instant::now() + VERIFY_INTERVAL;
        for key in keys {
            self.due.insert(key, next);
        }
    }
}

#[cfg(all(test, unix))]
pub(crate) use aft_base::scope_watch_events::revision;
pub(crate) use aft_base::scope_watch_events::{changed, Source};
pub(super) use aft_base::scope_watch_events::{notifier, revisions};

/// How much of the inventory one census reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Census {
    Full,
    /// Leave every shell registry alone and keep the shell scopes last read.
    KeepShell,
}

#[derive(Default)]
pub(super) struct Inventory {
    pub(super) sources: [HashMap<Key, ScopeStamp>; 4],
    pub(super) failed: HashSet<usize>,
    pub(super) skipped: [u64; 2],
    /// The census left out the shell source on purpose.
    pub(super) keep_shell: bool,
}
impl Inventory {
    /// A census that read nothing, so every source keeps its last known scopes.
    pub(super) fn unread() -> Self {
        Self {
            failed: Source::ALL.into_iter().map(Source::index).collect(),
            ..Self::default()
        }
    }
    pub(super) fn add(&mut self, source: Source, stamps: impl IntoIterator<Item = ScopeStamp>) {
        self.sources[source.index()].extend(
            stamps
                .into_iter()
                .map(|stamp| (scope_describe::stamp_key(&stamp), stamp)),
        );
    }
    pub(super) fn scopes(&self) -> HashMap<Key, ScopeStamp> {
        self.sources
            .iter()
            .rev()
            .flat_map(|source| {
                source
                    .iter()
                    .map(|(key, stamp)| (key.clone(), stamp.clone()))
            })
            .collect()
    }
    pub(super) fn retain_unread(&mut self, previous: &Self) {
        if self.keep_shell {
            let shell = Source::Shell.index();
            self.sources[shell] = previous.sources[shell].clone();
        }
        for &source in &self.failed {
            self.sources[source].extend(previous.sources[source].clone());
        }
    }
    pub(super) fn warn_drift(&self, previous: &Self, before: [u64; 4], now: [u64; 4]) -> u64 {
        let mut repaired = 0;
        for source in Source::ALL {
            let i = source.index();
            if before[i] == now[i]
                && (self.sources[i].len() != previous.sources[i].len()
                    || self.sources[i]
                        .keys()
                        .any(|key| !previous.sources[i].contains_key(key)))
            {
                log::warn!(
                    "scope.watch selector census repaired drift source={}",
                    source.name()
                );
                repaired += 1;
            }
        }
        repaired
    }
}

pub(super) struct Subscription {
    receiver: mpsc::Receiver<Frame>,
    pending: Arc<StdMutex<HashMap<u64, mpsc::Sender<Frame>>>>,
    corr: u64,
    writer: WriterSender,
    metrics: Arc<DispatchPathMetrics>,
    version: u8,
    cancelled: Option<oneshot::Sender<()>>,
    initial: Vec<subc_client_rs::ScopeWatchState>,
}
impl Subscription {
    pub(super) fn new(
        receiver: mpsc::Receiver<Frame>,
        pending: Arc<StdMutex<HashMap<u64, mpsc::Sender<Frame>>>>,
        corr: u64,
        writer: WriterSender,
        metrics: Arc<DispatchPathMetrics>,
        version: u8,
        cancelled: oneshot::Sender<()>,
    ) -> Self {
        Self {
            receiver,
            pending,
            corr,
            writer,
            metrics,
            version,
            cancelled: Some(cancelled),
            initial: vec![],
        }
    }
    async fn frame(&mut self) -> Result<Frame, readiness::ControlError> {
        let frame = self
            .receiver
            .recv()
            .await
            .ok_or(readiness::ControlError::ConnectionClosed)?;
        if frame.header.ty == FrameType::Error {
            let error: ErrorBody = serde_json::from_slice(&frame.body)
                .map_err(|error| readiness::ControlError::Decode(error.to_string()))?;
            return Err(readiness::ControlError::Refused {
                code: error.code,
                message: error.message,
                detail: error.detail,
            });
        }
        Ok(frame)
    }
    pub(super) async fn open(
        &mut self,
        selectors: &[ScopeWatchSelector],
    ) -> Result<(), readiness::ControlError> {
        let frame = tokio::time::timeout(scope_describe::describe_timeout(), self.frame())
            .await
            .map_err(|_| readiness::ControlError::Timeout)??;
        if frame.header.ty != FrameType::Response {
            return Err(readiness::ControlError::Decode(
                "scope.watch missing snapshot".into(),
            ));
        }
        // Non-live entries need describe confirmation, including terminal and
        // unknown initial states. A snapshot is not itself an end proof.
        let snapshot = serde_json::from_slice::<subc_client_rs::ScopeWatchResponse>(&frame.body)
            .map_err(|error| readiness::ControlError::Decode(error.to_string()))?;
        if snapshot.scopes.len() != selectors.len()
            || !selectors.iter().all(|selector| {
                snapshot.scopes.iter().any(|state| {
                    state.scope_ref == selector.scope_ref && state.epoch == selector.epoch
                })
            })
        {
            return Err(readiness::ControlError::Decode(
                "scope.watch snapshot does not cover its selectors".into(),
            ));
        }
        self.initial = snapshot.scopes;
        Ok(())
    }
    async fn next(&mut self) -> Result<subc_client_rs::ScopeWatchPush, readiness::ControlError> {
        let frame = self.frame().await?;
        if frame.header.ty != FrameType::StreamData {
            return Err(readiness::ControlError::ConnectionClosed);
        }
        serde_json::from_slice(&frame.body)
            .map_err(|error| readiness::ControlError::Decode(error.to_string()))
    }
}
impl Drop for Subscription {
    fn drop(&mut self) {
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.corr);
        if let Ok(frame) = Frame::build_with_version(
            self.version,
            FrameType::Cancel,
            control_flags(),
            0,
            0,
            self.corr,
            vec![],
        ) {
            let writer = self.writer.clone();
            let metrics = self.metrics.clone();
            let cancelled = self.cancelled.take();
            tokio::spawn(async move {
                let _ = send_reliable_writer_frame(&writer, &metrics, frame, "scope.watch cancel")
                    .await;
                if let Some(cancelled) = cancelled {
                    let _ = cancelled.send(());
                }
            });
        }
    }
}

pub(super) enum Event {
    Opened(usize, u64),
    Observe(usize, u64, Key),
    Failed(usize, u64, String),
}
struct Shard {
    keys: Vec<Key>,
    generation: u64,
    healthy: bool,
    handoff_until: Option<tokio::time::Instant>,
    retry_at: tokio::time::Instant,
    task: Option<JoinHandle<()>>,
    cancelled: Option<oneshot::Receiver<()>>,
}
impl Shard {
    fn reopen(&mut self, retiring: &mut Vec<oneshot::Receiver<()>>) {
        // A replacement snapshot catches ends during an intentional handoff.
        // Repeated membership changes must not extend the fallback deadline.
        if self.healthy {
            self.handoff_until
                .get_or_insert(tokio::time::Instant::now() + scope_describe::describe_timeout());
        }
        if let Some(task) = self.task.take() {
            task.abort();
        }
        if let Some(cancelled) = self.cancelled.take() {
            retiring.push(cancelled);
        }
        self.healthy = false;
        self.retry_at = tokio::time::Instant::now();
    }
    fn protects(&self) -> bool {
        self.task.is_some()
            && (self.healthy
                || self
                    .handoff_until
                    .is_some_and(|due| due > tokio::time::Instant::now()))
    }
}
impl Drop for Shard {
    fn drop(&mut self) {
        if let Some(task) = &self.task {
            task.abort();
        }
    }
}

#[derive(Default, serde::Serialize)]
pub(super) struct Health {
    pub(super) watches: usize,
    pub(super) watched: usize,
    pub(super) polled: usize,
    pub(super) opens: u64,
    pub(super) fallbacks: u64,
    pub(super) descriptions: u64,
    pub(super) drift_repairs: u64,
    pub(super) verifications: u64,
    pub(super) skipped_grant_rows: u64,
    pub(super) skipped_held_rows: u64,
    pub(super) poll_keys: usize,
    pub(super) confirmed_cleanup: usize,
    pub(super) prefrontal_continuity_holds: usize,
}

#[derive(Clone, Default, PartialEq, Eq)]
pub struct Coverage {
    // Poll protection includes a bounded replacement handoff, not just health.
    pub keys: HashSet<Key>,
    // Every active census key is protected, including when there are none.
    pub all: bool,
}
impl Coverage {
    pub(super) fn contains_reference(&self, stamp: &ScopeStamp) -> bool {
        let (owner, scope_ref, _) = scope_describe::stamp_key(stamp);
        self.keys
            .iter()
            .any(|watched| watched.0 == owner && watched.1 == scope_ref)
    }

    pub fn covers_grant_reference(&self, stamp: &ScopeStamp) -> bool {
        // The census enumerates saved grants, so full coverage parks the
        // grant fallback. Registration alone does not add a census entry.
        self.all || self.contains_reference(stamp)
    }
}

pub(super) struct Watches {
    shards: Vec<Shard>,
    next_generation: u64,
    sender: mpsc::UnboundedSender<Event>,
    pub(super) receiver: mpsc::UnboundedReceiver<Event>,
    pub(super) health: Health,
    warned_capacity: bool,
    warned_fallback: bool,
    epochs: HashMap<Key, u64>,
    metrics: Arc<DispatchPathMetrics>,
    retiring: Vec<oneshot::Receiver<()>>,
    retirement_barrier: Option<Shared<BoxFuture<'static, ()>>>,
}
impl Watches {
    #[cfg(test)]
    pub(super) fn pause_retirement_for_test(&mut self) -> oneshot::Sender<()> {
        let (resume, queued) = oneshot::channel();
        self.retiring.push(queued);
        resume
    }

    pub(super) fn new(metrics: Arc<DispatchPathMetrics>) -> Self {
        let (sender, receiver) = mpsc::unbounded_channel();
        Self {
            shards: vec![],
            next_generation: 0,
            sender,
            receiver,
            health: Health::default(),
            warned_capacity: false,
            warned_fallback: false,
            epochs: HashMap::new(),
            metrics,
            retiring: vec![],
            retirement_barrier: None,
        }
    }
    pub(super) fn healthy_keys(&self) -> HashSet<Key> {
        self.shards
            .iter()
            .filter(|shard| shard.healthy)
            .flat_map(|shard| shard.keys.clone())
            .collect()
    }
    pub(super) fn coverage(&self, total: usize) -> Coverage {
        let keys: HashSet<_> = self
            .shards
            .iter()
            .filter(|shard| shard.protects())
            .flat_map(|shard| shard.keys.clone())
            .collect();
        let all = keys.len() == total;
        Coverage { keys, all }
    }

    /// Membership changes arrive separately from the inventory. Between them,
    /// only shard health or an expired handoff can change the schedule.
    pub(super) fn schedule_state(&self) -> (u16, u16) {
        self.shards
            .iter()
            .enumerate()
            .fold((0, 0), |(healthy, protected), (index, shard)| {
                let bit = 1 << index;
                (
                    healthy | if shard.healthy { bit } else { 0 },
                    protected | if shard.protects() { bit } else { 0 },
                )
            })
    }
    pub(super) fn fallback(&mut self, key: &Key, interval: Duration) {
        for shard in &mut self.shards {
            if shard.keys.contains(key) {
                if let Some(task) = shard.task.take() {
                    task.abort();
                }
                if let Some(cancelled) = shard.cancelled.take() {
                    self.retiring.push(cancelled);
                }
                shard.healthy = false;
                shard.handoff_until = None;
                shard.retry_at = tokio::time::Instant::now() + interval;
            }
        }
        if !self.warned_fallback {
            log::warn!("scope.watch confirmation indeterminate; falling back to scope polling");
            self.warned_fallback = true;
            self.health.fallbacks += 1;
        }
    }
    pub(super) fn update_membership(&mut self, scopes: &HashMap<Key, ScopeStamp>) {
        self.epochs.retain(|key, _| scopes.contains_key(key));
        let mut unassigned: std::collections::BTreeSet<_> = scopes.keys().cloned().collect();
        for shard in &mut self.shards {
            let old = shard.keys.clone();
            shard.keys.retain(|key| scopes.contains_key(key));
            for key in &shard.keys {
                unassigned.remove(key);
            }
            if old != shard.keys {
                shard.reopen(&mut self.retiring);
            }
        }
        for index in 0..WATCHES_PER_CONNECTION {
            if index == self.shards.len() {
                if unassigned.is_empty() {
                    break;
                }
                self.shards.push(Shard {
                    keys: vec![],
                    generation: 0,
                    healthy: false,
                    handoff_until: None,
                    retry_at: tokio::time::Instant::now(),
                    task: None,
                    cancelled: None,
                });
            }
            let shard = &mut self.shards[index];
            let old_len = shard.keys.len();
            while shard.keys.len() < SELECTORS_PER_WATCH {
                let Some(key) = unassigned.pop_first() else {
                    break;
                };
                shard.keys.push(key);
            }
            if old_len != shard.keys.len() {
                shard.reopen(&mut self.retiring);
            }
        }
        if !unassigned.is_empty() && !self.warned_capacity {
            log::warn!(
                "scope.watch connection capacity reached; polling {} excess scopes",
                unassigned.len()
            );
            self.warned_capacity = true;
        }
    }

    pub(super) fn open_due(
        &mut self,
        scopes: &HashMap<Key, ScopeStamp>,
        control: &Arc<readiness::DaemonControl>,
        interval: Duration,
    ) {
        // Collect every retirement before opening replacements. Keep the
        // barrier here so aborting a replacement cannot discard its waits.
        if !self.retiring.is_empty() {
            let retiring = std::mem::take(&mut self.retiring);
            let previous = self.retirement_barrier.take();
            self.retirement_barrier = Some(
                async move {
                    if let Some(previous) = previous {
                        previous.await;
                    }
                    for closed in retiring {
                        let _ = closed.await;
                    }
                }
                .boxed()
                .shared(),
            );
        }
        let now = tokio::time::Instant::now();
        for (index, shard) in self.shards.iter_mut().enumerate() {
            if shard.keys.is_empty() || shard.task.is_some() || shard.retry_at > now {
                continue;
            }
            if !control.advertises(subc_control::ops::SCOPE_WATCH) {
                shard.handoff_until = None;
                if !self.warned_fallback {
                    log::warn!("scope.watch unavailable; falling back to scope polling");
                    self.warned_fallback = true;
                    self.health.fallbacks += 1;
                }
                shard.retry_at = tokio::time::Instant::now() + interval;
                continue;
            }
            self.next_generation += 1;
            shard.generation = self.next_generation;
            let generation = shard.generation;
            let mut selectors = Vec::new();
            let mut keys: HashMap<Key, Vec<Key>> = HashMap::new();
            for key in &shard.keys {
                let stamp = &scopes[key];
                let epoch = *self.epochs.get(key).unwrap_or(&stamp.scope_epoch);
                let selector = ScopeWatchSelector {
                    scope_ref: subc_client_rs::ScopeRef {
                        owner: stamp.owner.clone(),
                        scope_ref: stamp.scope_ref.clone(),
                    },
                    epoch,
                };
                if !selectors.contains(&selector) {
                    selectors.push(selector);
                }
                keys.entry((key.0.clone(), key.1.clone(), epoch))
                    .or_default()
                    .push(key.clone());
            }
            let control = control.clone();
            let sender = self.sender.clone();
            let retirement_barrier = self.retirement_barrier.clone();
            let (cancelled, closed) = oneshot::channel();
            shard.cancelled = Some(closed);
            shard.task = Some(tokio::spawn(async move {
                // Queue cancellation before replacement requests, including at
                // the 16-watch ceiling. Opening first can transiently exceed
                // the daemon's connection limit even when the final set fits.
                if let Some(barrier) = retirement_barrier {
                    barrier.await;
                }
                let result: Result<(), readiness::ControlError> = async {
                    let mut subscription = control.scope_watch(selectors, cancelled).await?;
                    let _ = sender.send(Event::Opened(index, generation));
                    for state in &subscription.initial {
                        if state.status != subc_client_rs::ScopeWatchStatus::Live {
                            let identity = (
                                principal_id(&Some(state.scope_ref.owner.clone()))
                                    .unwrap_or_default(),
                                state.scope_ref.scope_ref.clone(),
                                state.epoch,
                            );
                            if let Some(keys) = keys.get(&identity) {
                                for key in keys {
                                    let _ =
                                        sender.send(Event::Observe(index, generation, key.clone()));
                                }
                            }
                        }
                    }
                    loop {
                        let event = subscription.next().await?;
                        if !matches!(
                            event.event,
                            ScopeWatchEvent::Ended | ScopeWatchEvent::Superseded
                        ) {
                            return Err(readiness::ControlError::Decode(
                                "unknown scope.watch event".into(),
                            ));
                        }
                        let identity = (
                            principal_id(&Some(event.scope_ref.owner)).unwrap_or_default(),
                            event.scope_ref.scope_ref,
                            event.epoch,
                        );
                        if let Some(keys) = keys.get(&identity) {
                            for key in keys {
                                let _ = sender.send(Event::Observe(index, generation, key.clone()));
                            }
                        }
                    }
                }
                .await;
                if let Err(error) = result {
                    let _ = sender.send(Event::Failed(index, generation, error.to_string()));
                }
            }));
            shard.retry_at = tokio::time::Instant::now() + interval;
        }
        self.refresh(scopes.len());
    }

    #[cfg(test)]
    pub(super) fn reconcile(
        &mut self,
        scopes: &HashMap<Key, ScopeStamp>,
        control: &Arc<readiness::DaemonControl>,
        interval: Duration,
    ) {
        self.update_membership(scopes);
        self.open_due(scopes, control, interval);
    }
    pub(super) fn rebind(&mut self, key: &Key, epoch: u64) -> bool {
        if self.epochs.get(key).copied().unwrap_or(key.2) == epoch {
            return false;
        }
        self.epochs.insert(key.clone(), epoch);
        for shard in &mut self.shards {
            if shard.keys.contains(key) {
                shard.reopen(&mut self.retiring);
            }
        }
        true
    }
    pub(super) fn event(&mut self, event: Event, total: usize) -> Vec<Key> {
        let (index, generation) = match &event {
            Event::Opened(i, g) | Event::Observe(i, g, _) | Event::Failed(i, g, _) => (*i, *g),
        };
        let Some(shard) = self
            .shards
            .get_mut(index)
            .filter(|shard| shard.generation == generation && shard.task.is_some())
        else {
            return vec![];
        };
        let keys = match event {
            Event::Opened(..) => {
                shard.healthy = true;
                shard.handoff_until = None;
                self.health.opens += 1;
                self.warned_fallback = false;
                log::info!("scope.watch opened scope_epochs={}", shard.keys.len());
                // The snapshot already reports live selectors. Non-live
                // snapshot entries emit Observe separately and still require
                // describe confirmation before any end cleanup.
                vec![]
            }
            Event::Observe(_, _, key) => vec![key],
            Event::Failed(_, _, error) => {
                shard.healthy = false;
                shard.handoff_until = None;
                shard.task.take();
                if let Some(cancelled) = shard.cancelled.take() {
                    self.retiring.push(cancelled);
                }
                self.health.fallbacks += 1;
                if !self.warned_fallback {
                    log::warn!("scope.watch failed; falling back to scope polling: {error}");
                    self.warned_fallback = true;
                }
                vec![]
            }
        };
        self.refresh(total);
        keys
    }
    fn refresh(&mut self, total: usize) {
        self.health.watches = self.shards.iter().filter(|shard| shard.healthy).count();
        self.health.watched = self
            .shards
            .iter()
            .filter(|shard| shard.healthy)
            .map(|shard| shard.keys.len())
            .sum();
        self.health.polled = total.saturating_sub(self.health.watched);
    }
    pub(super) fn next_retry(&self) -> Option<tokio::time::Instant> {
        self.shards
            .iter()
            .filter(|shard| !shard.keys.is_empty())
            .filter_map(|shard| {
                if shard.task.is_none() {
                    Some(shard.retry_at)
                } else {
                    shard
                        .handoff_until
                        .filter(|due| *due > tokio::time::Instant::now())
                }
            })
            .min()
    }
}

impl Drop for Watches {
    fn drop(&mut self) {
        if self.shards.iter().any(|shard| shard.task.is_some()) && !self.warned_fallback {
            log::warn!("scope.watch connection stopped; falling back to lifecycle reconciliation on re-registration");
            self.health.fallbacks += 1;
        }
        self.health.polled += self.health.watched;
        self.health.watches = 0;
        self.health.watched = 0;
        self.metrics
            .scope_descriptions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .watch_health(&self.health);
    }
}
