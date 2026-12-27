use super::super::{
    route_key, send_provider_error, send_reliable_writer_frame, App, DispatchPathMetrics, Executor,
    Frame, FrameType, ManagementIdentity, RouteChannel, SubcError, WriterSender,
};
use super::{admission, state, wire::*};
use crate::bash_background::persistence::BgMode;
use crate::bash_background::registry::{
    ShellReader, ShellSnapshotCache, ShellStop, ShellViewer, ShellViewers, STOPPED_BY_PERSON_REASON,
};
use crate::bash_background::BgTaskStatus;
use crate::db::access_grant_rows::GrantHolder;
use crate::db::access_grants::ScopeKey;
use aft_base::text_boundary::floor_char_boundary;
use futures_util::FutureExt;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{watch, Mutex, RwLock};
use tokio_util::sync::CancellationToken;

const LIVE_OUTPUT_PROBE_INTERVAL: Duration = Duration::from_secs(3);

#[derive(Clone, Copy)]
enum SampleRows {
    OnFactsChange,
    ProbeLiveOutput,
    /// Collect the rows only if a file or a registry shows a change to some
    /// row, live or saved.
    ProbeSources,
    Requested,
}

impl SampleRows {
    fn requested(include_rows: bool) -> Self {
        if include_rows {
            Self::Requested
        } else {
            Self::OnFactsChange
        }
    }
}

struct Subscription {
    cancel: CancellationToken,
    done: watch::Receiver<bool>,
    /// Keeps the watchdogs sampling output while this app is subscribed.
    _viewer: ShellViewer,
}

struct OperationLog {
    op: &'static str,
    caller: &'static str,
    channel: u16,
    started: Instant,
    startup: StartupTiming,
    first_frame_sent: bool,
}

#[derive(Default)]
struct StartupTiming {
    active: Option<(&'static str, Instant)>,
    stages: Vec<(&'static str, Duration)>,
}

impl StartupTiming {
    fn mark(&mut self, stage: &'static str) {
        self.finish();
        self.active = Some((stage, Instant::now()));
    }

    fn finish(&mut self) {
        if let Some((stage, started)) = self.active.take() {
            self.record(stage, started.elapsed());
        }
    }

    fn record(&mut self, stage: &'static str, elapsed: Duration) {
        if let Some((_, total)) = self.stages.iter_mut().find(|(name, _)| *name == stage) {
            *total += elapsed;
        } else {
            self.stages.push((stage, elapsed));
        }
    }

    fn detail(&self, elapsed: Duration) -> String {
        use std::fmt::Write as _;
        let mut detail = String::new();
        if elapsed > Duration::from_millis(250) && !self.stages.is_empty() {
            detail.push_str(" startup_ms=");
            for (index, (stage, elapsed)) in self.stages.iter().enumerate() {
                if index != 0 {
                    detail.push(',');
                }
                let _ = write!(detail, "{stage}:{:.3}", elapsed.as_secs_f64() * 1_000.0);
            }
        }
        detail
    }
}

impl OperationLog {
    fn mark_startup(&mut self, stage: &'static str) {
        if !self.first_frame_sent {
            self.startup.mark(stage);
        }
    }

    fn open(&mut self, task_id: Option<&str>) {
        if self.first_frame_sent {
            return;
        }
        self.first_frame_sent = true;
        self.startup.finish();
        let elapsed = self.started.elapsed();
        let detail = self.startup.detail(elapsed);
        if let Some(task_id) = task_id {
            crate::slog_info!(
                "shells/v1 open: op={} caller={} channel={} elapsed_ms={} task_id={:?}{}",
                self.op,
                self.caller,
                self.channel,
                elapsed.as_millis(),
                task_id,
                detail
            );
        } else {
            crate::slog_info!(
                "shells/v1 open: op={} caller={} channel={} elapsed_ms={}{}",
                self.op,
                self.caller,
                self.channel,
                elapsed.as_millis(),
                detail
            );
        }
    }

    fn end(&self, reason: EndReason) {
        let elapsed = self.started.elapsed();
        let detail = if self.first_frame_sent {
            String::new()
        } else {
            self.startup.detail(elapsed)
        };
        crate::slog_info!(
            "shells/v1 end: op={} caller={} channel={} reason={} elapsed_ms={} first_frame_sent={}{}",
            self.op,
            self.caller,
            self.channel,
            reason.as_str(),
            elapsed.as_millis(),
            self.first_frame_sent,
            detail
        );
    }
}

#[derive(Clone, Copy)]
enum EndReason {
    ClientCancel,
    RouteClosed,
    TaskFinished,
    Error,
}

impl EndReason {
    fn as_str(self) -> &'static str {
        match self {
            Self::ClientCancel => "client_cancel",
            Self::RouteClosed => "route_closed",
            Self::TaskFinished => "task_finished",
            Self::Error => "error",
        }
    }
}

pub(in crate::subc) struct Service {
    app: Arc<App>,
    executor: Arc<Executor>,
    state: RwLock<state::State>,
    sources: RwLock<HashMap<String, ShellReader>>,
    /// What the last collection read, for the next one to reuse. Only the
    /// blocking job of the refresh that holds `refresh_gate` takes it out, and
    /// it puts it back before the gate opens, so this large cache moves from
    /// job to job and is never copied.
    db_facts: Arc<std::sync::Mutex<DbFacts>>,
    changed: watch::Sender<u64>,
    refresh_gate: Arc<Mutex<()>>,
    subscriptions: Mutex<HashMap<(RouteChannel, u64), Subscription>>,
    /// Counts the subscriptions above for every project's watchdog pass. The
    /// service's own metadata subscription is not a viewer.
    viewers: Arc<ShellViewers>,
    draining: AtomicBool,
    stop: CancellationToken,
    #[cfg(test)]
    collect_calls: std::sync::atomic::AtomicU64,
    /// Rows built by this service's refreshes.
    #[cfg(test)]
    rows_built: std::sync::atomic::AtomicU64,
    #[cfg(test)]
    driver_done: CancellationToken,
    #[cfg(test)]
    fixed_revisions: Option<(u64, u64)>,
    /// Runs in the next refresh's blocking job, between collecting and storing.
    #[cfg(test)]
    after_collect: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

fn lock_facts(facts: &std::sync::Mutex<DbFacts>) -> std::sync::MutexGuard<'_, DbFacts> {
    facts
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

impl Service {
    pub(in crate::subc) fn new(app: Arc<App>, executor: Arc<Executor>) -> Arc<Self> {
        Self::with_changes(
            app,
            executor,
            crate::bash_background::shell_metadata::subscribe(),
            #[cfg(test)]
            None,
        )
    }

    fn with_changes(
        app: Arc<App>,
        executor: Arc<Executor>,
        mut changes: watch::Receiver<u64>,
        #[cfg(test)] fixed_revisions: Option<(u64, u64)>,
    ) -> Arc<Self> {
        let mut epoch = [0u8; 16];
        getrandom::fill(&mut epoch).expect("OS entropy is required for shell watch cursor epochs");
        let service = Arc::new(Self {
            app,
            executor,
            state: RwLock::new(state::State::new(blake3::hash(&epoch).to_hex().to_string())),
            sources: RwLock::new(HashMap::new()),
            db_facts: Arc::default(),
            changed: watch::channel(0).0,
            refresh_gate: Arc::default(),
            subscriptions: Mutex::new(HashMap::new()),
            viewers: Arc::default(),
            draining: AtomicBool::new(false),
            stop: CancellationToken::new(),
            #[cfg(test)]
            collect_calls: std::sync::atomic::AtomicU64::new(0),
            #[cfg(test)]
            rows_built: std::sync::atomic::AtomicU64::new(0),
            #[cfg(test)]
            driver_done: CancellationToken::new(),
            #[cfg(test)]
            fixed_revisions,
            #[cfg(test)]
            after_collect: std::sync::Mutex::new(None),
        });
        let weak = Arc::downgrade(&service);
        let stop = service.stop.clone();
        #[cfg(test)]
        let driver_done = service.driver_done.clone();
        tokio::spawn(async move {
            #[cfg(test)]
            let _driver_done = driver_done.drop_guard();
            let mut tick = tokio::time::interval(Duration::from_secs(1));
            let mut next_live_probe = tokio::time::Instant::now();
            loop {
                let rows = tokio::select! {
                    _ = stop.cancelled() => break,
                    result = changes.changed() => { if result.is_err() { break; } true },
                    _ = tick.tick() => false,
                };
                let Some(service) = weak.upgrade() else {
                    break;
                };
                if service.subscriptions.lock().await.is_empty() {
                    continue;
                }
                // No watchdog reports what happens to a task without a registry
                // here, so each tick looks for changes to those itself.
                let unwatched = !rows
                    && service
                        .sources
                        .read()
                        .await
                        .values()
                        .any(ShellReader::is_persisted);
                let at = tokio::time::Instant::now();
                let sampling = if rows || unwatched {
                    next_live_probe = at + LIVE_OUTPUT_PROBE_INTERVAL;
                    if rows {
                        SampleRows::Requested
                    } else {
                        SampleRows::ProbeSources
                    }
                } else if at >= next_live_probe {
                    // A descendant can keep writing after its task leaves the
                    // watchdog. Check for late output without rebuilding rows
                    // on every timer tick.
                    next_live_probe = at + LIVE_OUTPUT_PROBE_INTERVAL;
                    SampleRows::ProbeLiveOutput
                } else {
                    SampleRows::OnFactsChange
                };
                service.refresh_if_subscribed(sampling).await;
                if rows || unwatched {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
            }
        });
        service
    }

    async fn refresh(&self, include_rows: bool) {
        if include_rows {
            // A direct request reports output written up to now, not up to the
            // last watchdog pass.
            self.viewers.expire_samples();
        }
        self.refresh_inner(SampleRows::requested(include_rows), false, None)
            .await;
    }

    async fn refresh_if_subscribed(&self, sampling: SampleRows) {
        self.refresh_inner(sampling, true, None).await;
    }

    async fn refresh_inner(
        &self,
        sampling: SampleRows,
        require_subscription: bool,
        mut startup: Option<&mut StartupTiming>,
    ) {
        let mut mark = |stage| {
            if let Some(timing) = &mut startup {
                timing.mark(stage);
            }
        };
        mark("refresh_gate");
        let gate = Arc::clone(&self.refresh_gate).lock_owned().await;
        // A viewer may leave while a background refresh waits for a direct
        // request's refresh. Recheck after acquiring the collection gate so
        // queued background work cannot restart collection without a viewer.
        if require_subscription && self.subscriptions.lock().await.is_empty() {
            return;
        }
        let executor = self.executor.clone();
        mark("refresh_db_slot");
        let db = self.app.db();
        let cache = Arc::clone(&self.db_facts);
        #[cfg(test)]
        self.collect_calls.fetch_add(1, Ordering::Relaxed);
        #[cfg(test)]
        let fixed_revisions = self.fixed_revisions;
        #[cfg(test)]
        let after_collect = self.after_collect.lock().unwrap().take();
        mark("refresh_collect");
        let viewers = Arc::clone(&self.viewers);
        let collected = tokio::task::spawn_blocking(move || {
            // A project opened since the last refresh gets its first rows from
            // this one, so its watchdog need not know the viewers any earlier.
            for ctx in executor.actor_contexts() {
                ctx.bash_background().share_shell_viewers(&viewers);
            }
            // If this job panics, the empty cache it leaves makes the next
            // refresh read everything again.
            let previous = std::mem::take(&mut *lock_facts(&cache));
            #[cfg(not(test))]
            let mut collected = collect(&executor, db.as_deref(), sampling, previous);
            #[cfg(test)]
            let mut collected = match fixed_revisions {
                Some((revision, generation)) => collect_with_revisions(
                    &executor,
                    db.as_deref(),
                    sampling,
                    previous,
                    revision,
                    generation,
                ),
                None => collect(&executor, db.as_deref(), sampling, previous),
            };
            #[cfg(test)]
            if let Some(hook) = after_collect {
                hook();
            }
            let mut facts = std::mem::take(&mut collected.db);
            facts.unpublished |= collected.rows_refreshed;
            *lock_facts(&cache) = facts;
            // A caller that stops waiting drops its refresh but not this job.
            // Handing the gate back with the result keeps the next refresh
            // from starting before this job has returned the cache.
            (gate, collected)
        })
        .await;
        let Ok((_refresh, mut collected)) = collected else {
            return;
        };
        #[cfg(test)]
        self.rows_built
            .fetch_add(collected.rows.len() as u64, Ordering::Relaxed);
        mark("refresh_state_write");
        let mut state = self.state.write().await;
        mark("refresh_sources_write");
        let mut sources = self.sources.write().await;
        // Nothing below waits, so a dropped refresh has published either all
        // of this or none of it.
        mark("refresh_publish");
        for root in &mut collected.status.roots {
            if root.lsp.is_none() {
                root.lsp = state
                    .status
                    .roots
                    .iter()
                    .find(|old| old.root == root.root)
                    .and_then(|old| old.lsp.clone());
            }
        }
        let before = state.sequence;
        if collected.rows_refreshed && collected.db_available {
            state.replace(collected.rows, collected.status);
            *sources = collected.sources;
            lock_facts(&self.db_facts).unpublished = false;
        } else {
            state.update_status(collected.status);
        }
        let listed = state.rows.len();
        state.expire(now());
        if state.rows.len() != listed {
            // Without its row a source can't be asked for any more, but a
            // saved one would keep the driver looking for changes to it.
            sources.retain(|id, _| state.rows.contains_key(id));
        }
        if before != state.sequence {
            self.changed.send_replace(state.sequence);
        }
    }

    pub(in crate::subc) async fn dispatch(
        self: &Arc<Self>,
        tx: &WriterSender,
        metrics: &Arc<DispatchPathMetrics>,
        frame: &Frame,
        identity: &ManagementIdentity,
        body: &Value,
    ) -> Result<(), SubcError> {
        let started = Instant::now();
        let op = admission::operation(body);
        let request = match admission::admit(identity, body) {
            Ok(request) => request,
            Err(error) => {
                admission::log_refusal(op, &error);
                return send_provider_error(tx, metrics, frame, error).await;
            }
        };
        let mut operation = OperationLog {
            op,
            caller: admission::caller_kind(identity),
            channel: frame.header.channel,
            started,
            startup: StartupTiming::default(),
            first_frame_sent: false,
        };
        match request {
            admission::Request::List(params) => {
                let service = self.clone();
                let tx = tx.clone();
                let metrics = metrics.clone();
                let frame = frame.clone();
                let response_guard = super::super::ResponseTaskGuard::new(&metrics);
                tokio::spawn(async move {
                    let _response = response_guard;
                    service.refresh(true).await;
                    let result = match service.list(params).await {
                        Ok(reply) => {
                            let rows = reply.rows.len();
                            let result = send(
                                &tx,
                                &metrics,
                                &frame,
                                FrameType::Response,
                                &json!({"result":reply}),
                            )
                            .await;
                            crate::slog_info!(
                                "shells/v1 list: caller={} channel={} rows={} elapsed_ms={}",
                                operation.caller,
                                operation.channel,
                                rows,
                                operation.started.elapsed().as_millis()
                            );
                            result
                        }
                        Err(error) => {
                            admission::log_refusal(operation.op, &error);
                            send_provider_error(&tx, &metrics, &frame, error).await
                        }
                    };
                    if result.is_err() {
                        crate::slog_warn!(
                            "shells/v1 send failed: op=shells.list channel={}",
                            operation.channel
                        );
                    }
                });
                Ok(())
            }
            admission::Request::Stop(params) => {
                let service = self.clone();
                let tx = tx.clone();
                let metrics = metrics.clone();
                let frame = frame.clone();
                let response_guard = super::super::ResponseTaskGuard::new(&metrics);
                tokio::spawn(async move {
                    let _response = response_guard;
                    let (reply, cause) = service.stop_task(params.task_id).await;
                    let mut reply = json!(reply);
                    if let Some(cause) = cause {
                        reply = cortexkit_causes::Causes::from(cause).add_to_object(Some(reply));
                    }
                    if let Err(error) = send(
                        &tx,
                        &metrics,
                        &frame,
                        FrameType::Response,
                        &json!({"result":reply}),
                    )
                    .await
                    {
                        log::warn!("shells/v1 stop: {error}");
                    }
                });
                Ok(())
            }
            admission::Request::Status { agent_ids } => {
                let service = self.clone();
                let tx = tx.clone();
                let metrics = metrics.clone();
                let frame = frame.clone();
                let response_guard = super::super::ResponseTaskGuard::new(&metrics);
                tokio::spawn(async move {
                    let _response = response_guard;
                    service.refresh(true).await;
                    let status = state::filtered_status(
                        &service.state.read().await.status,
                        agent_ids.as_deref(),
                    );
                    let mut status = json!(status);
                    if let Some(overrides) = metrics.text_overrides.status() {
                        status["text_overrides"] = overrides;
                    }
                    if let Err(error) = send(
                        &tx,
                        &metrics,
                        &frame,
                        FrameType::Response,
                        &json!({"result":status}),
                    )
                    .await
                    {
                        log::warn!("shells/v1 status: {error}");
                    }
                });
                Ok(())
            }
            request => {
                if self.draining.load(Ordering::Acquire) {
                    let result = stream_end(tx, metrics, frame).await;
                    operation.end(if result.is_ok() {
                        EndReason::RouteClosed
                    } else {
                        EndReason::Error
                    });
                    return result;
                }
                let key = (
                    route_key(frame.header.channel, frame.header.epoch),
                    frame.header.corr,
                );
                let cancel = CancellationToken::new();
                let (done, completion) = watch::channel(false);
                operation.mark_startup("subscription_lock");
                let mut subscriptions = self.subscriptions.lock().await;
                if subscriptions.contains_key(&key) {
                    drop(subscriptions);
                    let error = admission::invalid("request correlation is already active");
                    admission::log_refusal(operation.op, &error);
                    return send_provider_error(tx, metrics, frame, error).await;
                }
                subscriptions.insert(
                    key,
                    Subscription {
                        cancel: cancel.clone(),
                        done: completion,
                        _viewer: self.viewers.watch(),
                    },
                );
                drop(subscriptions);
                operation.mark_startup("task_start");
                let service = self.clone();
                let tx = tx.clone();
                let metrics = metrics.clone();
                let frame = frame.clone();
                let route_cancel = identity.lifetime.0.clone();
                let response_guard = super::super::ResponseTaskGuard::new(&metrics);
                tokio::spawn(async move {
                    let _response = response_guard;
                    let result = std::panic::AssertUnwindSafe(async {
                        tokio::select! {
                            _ = cancel.cancelled() => return Ok(Some(EndReason::ClientCancel)),
                            _ = route_cancel.cancelled() => return Ok(Some(EndReason::RouteClosed)),
                            _ = service.refresh_inner(SampleRows::Requested, false, Some(&mut operation.startup)) => {},
                        }
                        match request {
                            admission::Request::Watch(params) => service
                                .watch(
                                    &tx,
                                    &metrics,
                                    &frame,
                                    params,
                                    &cancel,
                                    &route_cancel,
                                    &mut operation,
                                )
                                .await
                                .map(Some),
                            admission::Request::Output(params) => {
                                service
                                    .output(
                                        &tx,
                                        &metrics,
                                        &frame,
                                        params,
                                        &cancel,
                                        &route_cancel,
                                        &mut operation,
                                    )
                                    .await
                            }
                            _ => unreachable!(),
                        }
                    })
                    .catch_unwind()
                    .await
                    .unwrap_or_else(|_| Ok(Some(EndReason::Error)));
                    operation.startup.finish();
                    let reason = match result {
                        Ok(Some(EndReason::ClientCancel))
                            if service.draining.load(Ordering::Acquire) =>
                        {
                            Some(EndReason::RouteClosed)
                        }
                        Ok(reason) => reason,
                        Err(_) if route_cancel.is_cancelled() => Some(EndReason::RouteClosed),
                        Err(_) => Some(EndReason::Error),
                    };
                    if let Some(mut reason) = reason {
                        if stream_end(&tx, &metrics, &frame).await.is_err() {
                            reason = EndReason::Error;
                        }
                        operation.end(reason);
                    }
                    done.send_replace(true);
                    service.subscriptions.lock().await.remove(&key);
                });
                Ok(())
            }
        }
    }

    async fn list(&self, params: ListParams) -> Result<ListReply, subc_protocol::ErrorBody> {
        let filter = Filter {
            agent_ids: params.agent_ids.clone(),
            include_workers: params.include_workers,
            cursor: None,
        };
        let state = self.state.read().await;
        let all = state::matching_rows(state.rows.values(), &filter, params.states.as_deref());
        let key = blake3::hash(&serde_json::to_vec(&(&filter, &params.states)).unwrap())
            .to_hex()
            .to_string();
        let prefix = format!("list:{key}:");
        let start = match params.cursor {
            Some(cursor) => cursor
                .strip_prefix(&prefix)
                .and_then(|value| value.parse::<usize>().ok())
                .filter(|start| *start <= all.len())
                .ok_or_else(|| admission::invalid("invalid list cursor"))?,
            None => 0,
        };
        let end = (start + PAGE_SIZE).min(all.len());
        let rows = all[start..end].to_vec();
        let next_cursor = (end < all.len()).then(|| format!("{prefix}{end}"));
        drop(state);
        let unknown_agent_ids = if let Some(agents) = params.agent_ids {
            let db = self.app.db();
            let known = tokio::task::spawn_blocking(move || {
                db.and_then(|db| {
                    db.lock()
                        .ok()
                        .and_then(|conn| crate::db::access_grant_rows::known_agent_ids(&conn).ok())
                })
                .unwrap_or_default()
            })
            .await
            .unwrap_or_default();
            let unknown: Vec<_> = agents
                .into_iter()
                .filter(|id| !known.contains(id))
                .collect();
            (!unknown.is_empty()).then_some(unknown)
        } else {
            None
        };
        Ok(ListReply {
            rows,
            next_cursor,
            unknown_agent_ids,
        })
    }

    async fn watch(
        &self,
        tx: &WriterSender,
        metrics: &DispatchPathMetrics,
        frame: &Frame,
        params: WatchParams,
        cancel: &CancellationToken,
        route: &CancellationToken,
        operation: &mut OperationLog,
    ) -> Result<EndReason, SubcError> {
        let mut changed = self.changed.subscribe();
        let filter = Filter {
            agent_ids: params.agent_ids,
            include_workers: params.include_workers,
            cursor: None,
        };
        let status = params.status.unwrap_or(false);
        let mut position;
        let initial = {
            operation.mark_startup("watch_state_read");
            let state = self.state.read().await;
            operation.mark_startup("watch_snapshot");
            position = params
                .cursor
                .as_deref()
                .and_then(|cursor| state.position(&filter, status, cursor));
            let frames = match position {
                Some(sequence) => state.replay(&filter, status, sequence).unwrap_or_default(),
                None => state.resync(
                    &filter,
                    status,
                    if params.cursor.is_some() {
                        "gap"
                    } else {
                        "initial"
                    },
                ),
            };
            position = Some(state.sequence);
            frames
        };
        for data in initial {
            operation.mark_startup("first_send");
            send(tx, metrics, frame, FrameType::StreamData, &data).await?;
            operation.open(None);
        }
        loop {
            operation.mark_startup("watch_update");
            tokio::select! {
                _ = cancel.cancelled() => return Ok(EndReason::ClientCancel),
                _ = route.cancelled() => return Ok(EndReason::RouteClosed),
                result = changed.changed() => if result.is_err() { return Ok(EndReason::Error); },
            }
            let frames = {
                operation.mark_startup("watch_state_read");
                let state = self.state.read().await;
                operation.mark_startup("watch_snapshot");
                let frames = state
                    .replay(&filter, status, position.unwrap())
                    .unwrap_or_else(|| {
                        crate::slog_info!(
                            "shells/v1 resync: op=shells.watch caller={} channel={} reason=lag_resync elapsed_ms={}",
                            operation.caller, operation.channel, operation.started.elapsed().as_millis()
                        );
                        state.resync(&filter, status, "lagged")
                    });
                position = Some(state.sequence);
                frames
            };
            for data in frames {
                operation.mark_startup("first_send");
                send(tx, metrics, frame, FrameType::StreamData, &data).await?;
                operation.open(None);
            }
        }
    }

    pub(in crate::subc) async fn cancel(&self, route: RouteChannel, corr: u64) -> bool {
        let subscription = self.subscriptions.lock().await.remove(&(route, corr));
        let Some(mut subscription) = subscription else {
            return false;
        };
        subscription.cancel.cancel();
        while !*subscription.done.borrow_and_update() {
            if subscription.done.changed().await.is_err() {
                break;
            }
        }
        true
    }

    pub(in crate::subc) async fn drain(&self) {
        self.draining.store(true, Ordering::Release);
        let subscriptions = std::mem::take(&mut *self.subscriptions.lock().await);
        for subscription in subscriptions.values() {
            subscription.cancel.cancel();
        }
        for (_, mut subscription) in subscriptions {
            while !*subscription.done.borrow_and_update() {
                if subscription.done.changed().await.is_err() {
                    break;
                }
            }
        }
    }

    pub(in crate::subc) fn stop(&self) {
        self.stop.cancel();
    }
}

impl Service {
    async fn stop_task(&self, task_id: String) -> (StopReply, Option<cortexkit_causes::Cause>) {
        use crate::subc::app_causes::{
            self, COMMAND_LOOKUP_UNCONFIRMED, COMMAND_RECORD_GONE, COMMAND_STOP_UNCONFIRMED,
        };
        use cortexkit_causes::Started;
        let not_found = |definition, started| {
            (
                StopReply::NotFound {
                    task_id: task_id.clone(),
                },
                Some(app_causes::make(definition).with_started(started)),
            )
        };
        self.refresh(true).await;
        let (initial, reader) = {
            let state = self.state.read().await;
            let row = state.rows.get(&task_id).cloned();
            let reader = self.sources.read().await.get(&task_id).cloned();
            (row, reader)
        };
        let Some(initial) = initial else {
            return not_found(COMMAND_RECORD_GONE, Started::NO);
        };
        if initial.state == "ended" {
            return (StopReply::AlreadyFinished { row: initial }, None);
        }
        let Some(reader) = reader.filter(|reader| !reader.is_persisted()) else {
            return not_found(COMMAND_LOOKUP_UNCONFIRMED, Started::NO);
        };
        let kill_reader = reader.clone();
        let Ok(Some(outcome)) =
            tokio::task::spawn_blocking(move || kill_reader.stop_by_person()).await
        else {
            return not_found(COMMAND_STOP_UNCONFIRMED, Started::UNKNOWN);
        };

        // Publish the reply row through the same journal as watch. Sampling
        // just this task also works while an unrelated DB reader is busy.
        let _refresh = self.refresh_gate.lock().await;
        let holder = self
            .state
            .read()
            .await
            .rows
            .get(&task_id)
            .map(|row| row.holder.clone())
            .unwrap_or(initial.holder);
        let Ok(Some(row)) = tokio::task::spawn_blocking(move || {
            let snapshot = reader.live_snapshot()?;
            let mut row = project_row(&snapshot, None);
            row.holder = holder;
            set_row_revision(&mut row, &reader, snapshot.metadata.shell_revision);
            Some(row)
        })
        .await
        else {
            return not_found(COMMAND_STOP_UNCONFIRMED, Started::UNKNOWN);
        };
        let mut state = self.state.write().await;
        let before = state.sequence;
        state.upsert(row.clone());
        if state.sequence != before {
            self.changed.send_replace(state.sequence);
        }
        let reply = match outcome {
            ShellStop::AlreadyFinished => StopReply::AlreadyFinished { row },
            _ => match row.end_reason.as_deref() {
                Some("killed" | "cancelled" | "folder_access_revoked") => {
                    StopReply::Stopped { row }
                }
                Some("lost") => StopReply::StopUnconfirmed { row },
                Some(_) => StopReply::AlreadyFinished { row },
                None => StopReply::StopPending { row },
            },
        };
        let cause = matches!(reply, StopReply::StopUnconfirmed { .. })
            .then(|| app_causes::make(COMMAND_STOP_UNCONFIRMED).with_started(Started::UNKNOWN));
        (reply, cause)
    }

    async fn output(
        &self,
        tx: &WriterSender,
        metrics: &DispatchPathMetrics,
        frame: &Frame,
        params: OutputParams,
        cancel: &CancellationToken,
        route: &CancellationToken,
        operation: &mut OperationLog,
    ) -> Result<Option<EndReason>, SubcError> {
        operation.mark_startup("output_state_read");
        let initial = self.state.read().await.rows.get(&params.task_id).cloned();
        operation.mark_startup("output_sources_read");
        let reader = self.sources.read().await.get(&params.task_id).cloned();
        let (Some(row), Some(reader)) = (initial, reader) else {
            use crate::subc::app_causes;
            let error = subc_protocol::ErrorBody::new("shell_not_found", "shell is not listed");
            let error =
                app_causes::with_error(error, app_causes::make(app_causes::COMMAND_RECORD_GONE));
            admission::log_refusal(operation.op, &error);
            send_provider_error(tx, metrics, frame, error).await?;
            return Ok(None);
        };
        let stop = CancellationToken::new();
        let _stop = stop.clone().drop_guard();
        let task_id = params.task_id.clone();
        operation.mark_startup("output_capture");
        let open = tokio::task::spawn_blocking(move || {
            super::capture::Capture::open(reader.with_stop(stop), &row, params)
        });
        let opened = tokio::select! {
            _ = cancel.cancelled() => return Ok(Some(EndReason::ClientCancel)),
            _ = route.cancelled() => return Ok(Some(EndReason::RouteClosed)),
            result = open => result.expect("shell capture reader panicked"),
        };
        let (mut capture, start) = match opened {
            Ok(capture) => capture,
            Err(error) => {
                admission::log_refusal(operation.op, &error);
                send_provider_error(tx, metrics, frame, error).await?;
                return Ok(None);
            }
        };
        operation.mark_startup("first_send");
        send(tx, metrics, frame, FrameType::StreamData, &start).await?;
        operation.open(Some(&task_id));
        loop {
            tokio::select! {
                _ = cancel.cancelled() => return Ok(Some(EndReason::ClientCancel)),
                _ = route.cancelled() => return Ok(Some(EndReason::RouteClosed)),
                _ = tokio::time::sleep(Duration::from_millis(250)) => {},
            }
            let Some(row) = self.state.read().await.rows.get(&task_id).cloned() else {
                return Ok(Some(EndReason::TaskFinished));
            };
            let read = tokio::task::spawn_blocking(move || capture.read(row));
            let (next, frames, finished) = tokio::select! {
                _ = cancel.cancelled() => return Ok(Some(EndReason::ClientCancel)),
                _ = route.cancelled() => return Ok(Some(EndReason::RouteClosed)),
                result = read => result.expect("shell capture reader panicked"),
            };
            capture = next;
            for data in frames {
                send(tx, metrics, frame, FrameType::StreamData, &data).await?;
            }
            if finished {
                return Ok(Some(EndReason::TaskFinished));
            }
        }
    }
}

async fn send(
    tx: &WriterSender,
    metrics: &DispatchPathMetrics,
    request: &Frame,
    ty: FrameType,
    payload: &impl serde::Serialize,
) -> Result<(), SubcError> {
    let body = serde_json::to_vec(payload).map_err(SubcError::Json)?;
    let frame = Frame::build_with_version(
        request.header.ver,
        ty,
        request.header.flags,
        request.header.channel,
        request.header.epoch,
        request.header.corr,
        body,
    )
    .map_err(SubcError::FrameBuild)?;
    send_reliable_writer_frame(tx, metrics, frame, "shells/v1 frame").await
}

async fn stream_end(
    tx: &WriterSender,
    metrics: &DispatchPathMetrics,
    request: &Frame,
) -> Result<(), SubcError> {
    let frame = Frame::build_with_version(
        request.header.ver,
        FrameType::StreamEnd,
        request.header.flags,
        request.header.channel,
        request.header.epoch,
        request.header.corr,
        Vec::new(),
    )
    .map_err(SubcError::FrameBuild)?;
    send_reliable_writer_frame(tx, metrics, frame, "shells/v1 StreamEnd").await
}

fn holder(
    conn: Option<&rusqlite::Connection>,
    metadata: &crate::bash_background::persistence::PersistedTask,
) -> Holder {
    let resolved = metadata.scope.as_ref().and_then(|scope| {
        conn.and_then(|conn| {
            crate::db::access_grant_rows::holder_for_scope(conn, &ScopeKey::for_grants(scope))
                .ok()
                .flatten()
        })
    });
    resolved_holder(resolved, metadata)
}

fn resolved_holder(
    resolved: Option<GrantHolder>,
    metadata: &crate::bash_background::persistence::PersistedTask,
) -> Holder {
    match resolved {
        Some(GrantHolder::Agent {
            agent_id: Some(agent_id),
        }) => Holder {
            kind: "agent".into(),
            agent_id: Some(agent_id),
            scope_ref: None,
            execution_id: None,
            harness: None,
        },
        Some(GrantHolder::Worker {
            agent_id: Some(agent_id),
            scope_ref,
        }) => Holder {
            kind: "worker".into(),
            agent_id: Some(agent_id),
            scope_ref: Some(scope_ref),
            execution_id: (!metadata.session_id.is_empty()).then(|| metadata.session_id.clone()),
            harness: None,
        },
        _ => Holder {
            kind: "unattributed".into(),
            agent_id: None,
            scope_ref: None,
            execution_id: None,
            harness: metadata.harness.clone(),
        },
    }
}

fn project_row(
    snapshot: &crate::bash_background::registry::ShellSnapshot,
    conn: Option<&rusqlite::Connection>,
) -> Row {
    let metadata = &snapshot.metadata;
    let terminal = metadata.status.is_terminal();
    let remote = metadata.remote.as_ref();
    let phase = remote
        .map(|remote| crate::bash_background::registry::remote::RemotePhase::of(remote).tag());
    let state = if terminal {
        "ended"
    } else if phase.is_some_and(|phase| phase != "running")
        || metadata.status == BgTaskStatus::Starting
    {
        "queued"
    } else {
        "running"
    };
    let command_end = floor_char_boundary(&metadata.command, metadata.command.len().min(2048));
    let end_reason = terminal.then(|| match metadata.status {
        BgTaskStatus::FateUnknown => "lost",
        BgTaskStatus::TimedOut => "timed_out",
        BgTaskStatus::Killed if metadata.status_reason.as_deref().is_some_and(|reason| reason == crate::bash_background::registry::folder_grants::FOLDER_ACCESS_REVOKED_REASON) => "folder_access_revoked",
        BgTaskStatus::Killed if crate::bash_background::registry::scope_end_label(metadata.status_reason.as_deref()).is_some() => "cancelled",
        BgTaskStatus::Killed => "killed",
        _ => "exited",
    }.to_owned());
    Row {
        task_id: metadata.task_id.clone(),
        revision: 0,
        holder: holder(conn, metadata),
        session: metadata
            .shell_call
            .as_ref()
            .map(|call| call.session.clone()),
        call_id: metadata
            .shell_call
            .as_ref()
            .and_then(|call| call.call_id.clone()),
        title: metadata
            .shell_call
            .as_ref()
            .and_then(|call| call.description.clone()),
        command: metadata.command[..command_end].to_owned(),
        command_truncated: (command_end < metadata.command.len()).then_some(true),
        cwd: metadata.workdir.display().to_string(),
        kind: if remote.is_some() && !metadata.local_fallback_started {
            "remote".into()
        } else if metadata.mode == BgMode::Pty {
            "pty".into()
        } else {
            metadata
                .shell_call
                .as_ref()
                .map(|call| call.kind.clone())
                .unwrap_or_else(|| "background".into())
        },
        remote: remote.and_then(|remote| {
            remote
                .job_id
                .map(|job_id| job_id.to_string())
                .or_else(|| metadata.shell_remote_job_id.clone())
                .map(|job_id| Remote {
                    job_id,
                    host: metadata.shell_remote_host.clone(),
                    phase: phase.unwrap_or("queued").into(),
                })
        }),
        state: state.into(),
        started_at_ms: metadata.started_at,
        last_output_at_ms: snapshot.last_output_at_ms,
        ended_at_ms: metadata.finished_at,
        output_bytes: Offsets {
            stdout: snapshot.stdout,
            stderr: snapshot.stderr,
        },
        exit: metadata.exit_code.map(|code| Exit {
            code: Some(code),
            signal: None,
        }),
        end_reason,
        stopped_by: (terminal
            && metadata.status_reason.as_deref() == Some(STOPPED_BY_PERSON_REASON))
        .then(|| "person".into()),
    }
}

/// Whether the row's revision is recorded with its task. If that failed, the
/// row keeps the `previous` one.
fn set_row_revision(row: &mut Row, reader: &ShellReader, previous: u64) -> bool {
    row.revision = 0;
    let fingerprint = blake3::hash(&serde_json::to_vec(row).unwrap())
        .to_hex()
        .to_string();
    let recorded = reader.shell_revision_if_changed(&row.task_id, &fingerprint);
    let saved = recorded.is_ok();
    row.revision = recorded.unwrap_or(previous);
    saved
}

fn readiness(value: &Value) -> Readiness {
    let code = value
        .get("status")
        .or_else(|| value.get("state"))
        .and_then(Value::as_str)
        .unwrap_or("loading");
    let state = match code {
        "ready" | "available" | "running" => "ready",
        "off" | "disabled" | "not_applicable" => "disabled",
        "building" | "loading" | "pending" | "busy" | "starting" => "building",
        _ => "degraded",
    };
    let reason = value
        .get("reason")
        .and_then(Value::as_str)
        .filter(|reason| {
            reason
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_')
        })
        .map(str::to_owned)
        .or_else(|| (state != "ready").then(|| code.to_owned()));
    Readiness {
        state: state.into(),
        reason,
    }
}

#[derive(Default)]
struct DbFacts {
    key: Option<FactsKey>,
    /// The last rows collected with these facts were not published: their
    /// refresh was dropped, or the database became busy halfway. The keys in
    /// here then describe rows nobody has seen, so the next collection must
    /// not take equal keys to mean that nothing changed.
    unpublished: bool,
    /// The revision of a row without a registry could not be recorded. No
    /// change will announce that it can be now, so every tick tries again.
    unsaved_revision: bool,
    root_agents: BTreeMap<String, Vec<String>>,
    truncated_roots: std::collections::BTreeSet<String>,
    holders: HashMap<ScopeKey, GrantHolder>,
    /// By row id, which is the order the list reads them in.
    saved: SavedRows,
    saved_key: Option<SavedKey>,
    samples: ShellSnapshotCache,
}

type SavedRows = BTreeMap<i64, crate::db::bash_tasks::BashTaskRow>;

/// The state of the task store that saved rows were read at: the connection,
/// this process's write generation, and SQLite's count of the commits that
/// other connections made.
#[derive(Clone, Copy, PartialEq, Eq)]
struct SavedKey {
    connection: u64,
    generation: u64,
    data_version: i64,
}

/// How cached [`SavedRows`] have to change to match the store.
struct SavedChanges {
    /// Row ids that are still shown and not written since, ascending.
    kept: Vec<i64>,
    /// The other shown rows, as they are now.
    read: Vec<(i64, crate::db::bash_tasks::BashTaskRow)>,
}

impl SavedChanges {
    fn apply(self, saved: &mut SavedRows) {
        saved.retain(|id, _| self.kept.binary_search(id).is_ok());
        saved.extend(self.read);
    }
}

#[derive(Clone, PartialEq, Eq)]
struct FactsKey {
    revision: u64,
    roots: std::collections::BTreeSet<String>,
    db_identity: Option<u64>,
}

// Root-agent associations are sidebar hints, not an exhaustive agent inventory.
// One lookahead row identifies the first root whose list may be incomplete.
const ROOT_ASSOCIATION_LIMIT: usize = 256;

struct Collected {
    rows: Vec<Row>,
    status: Status,
    sources: HashMap<String, ShellReader>,
    db: DbFacts,
    db_available: bool,
    rows_refreshed: bool,
}

#[cfg(test)]
thread_local! {
    static AFTER_DB_FACTS: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
thread_local! {
    static DB_LOCK_DURATIONS: std::cell::RefCell<Vec<std::time::Duration>> = const {std::cell::RefCell::new(Vec::new())};
}

#[cfg(test)]
static COLLECT_CALLS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn with_db_read<T>(
    db: &crate::db::DbMutex,
    read: impl FnOnce(&rusqlite::Connection) -> rusqlite::Result<T>,
) -> Option<T> {
    let conn = db.try_lock().ok()?;
    run_db_read(conn, read)
}

/// How long a later batch of one collection waits for the connection before
/// the collection gives up, as a first read that finds it held does at once.
const BATCH_LOCK_WAIT: std::time::Duration = std::time::Duration::from_millis(250);

/// [`with_db_read`] for a batch after a collection's first read: the batches
/// before it are already read, so a caller briefly holding the connection is
/// waited out for up to [`BATCH_LOCK_WAIT`] instead of discarding them.
fn with_db_read_batch<T>(
    db: &crate::db::DbMutex,
    read: impl FnOnce(&rusqlite::Connection) -> rusqlite::Result<T>,
) -> Option<T> {
    let deadline = std::time::Instant::now() + BATCH_LOCK_WAIT;
    loop {
        match db.try_lock() {
            Ok(conn) => return run_db_read(conn, read),
            Err(std::sync::TryLockError::WouldBlock) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            Err(_) => return None,
        }
    }
}

fn run_db_read<T>(
    conn: crate::db::DbGuard<'_>,
    read: impl FnOnce(&rusqlite::Connection) -> rusqlite::Result<T>,
) -> Option<T> {
    #[cfg(test)]
    let started = std::time::Instant::now();
    let result = match read(&conn) {
        Ok(value) => Some(value),
        Err(error) => {
            #[cfg(test)]
            eprintln!("shell facts SQL failed: {error}");
            #[cfg(not(test))]
            let _ = error;
            None
        }
    };
    drop(conn);
    #[cfg(test)]
    DB_LOCK_DURATIONS.with(|samples| samples.borrow_mut().push(started.elapsed()));
    result
}

fn read_root_agents(
    conn: &rusqlite::Connection,
    roots: &std::collections::BTreeSet<String>,
    facts: &mut DbFacts,
) -> rusqlite::Result<()> {
    if roots.is_empty() {
        return Ok(());
    }
    let roots_json = serde_json::to_string(roots).expect("root strings serialize");
    // The launch primary key starts with project_root for indexed root seeks.
    // SQLite applies the unique-association limit before returning rows; Rust
    // never materializes the entire association list just to truncate it.
    let mut query=conn.prepare("SELECT DISTINCT l.project_root,
        CASE a.kind WHEN 'head' THEN NULLIF(a.agent_id,'') WHEN 'worker' THEN COALESCE(
          (SELECT h.agent_id FROM access_scope_agents h
           WHERE h.owner=s.parent_owner AND h.scope_ref=s.parent AND h.epoch=s.parent_epoch AND h.kind='head' AND h.agent_id<>''),
          (SELECT h.agent_id FROM access_scope_agents h
           WHERE h.owner=s.parent_owner AND h.scope_ref=s.parent AND h.kind='head' AND h.agent_id<>''
           ORDER BY length(h.epoch) DESC,h.epoch DESC LIMIT 1)
        ) END AS head_id
        FROM access_launch_params l
        JOIN access_scopes s USING(owner,scope_ref,epoch)
        JOIN access_scope_agents a USING(owner,scope_ref,epoch)
        WHERE l.project_root IN (SELECT value FROM json_each(?1)) AND s.ended=0
          AND a.kind IN ('head','worker') AND head_id IS NOT NULL
        ORDER BY l.project_root LIMIT ?2")?;
    let entries = query.query_map(
        rusqlite::params![roots_json, (ROOT_ASSOCIATION_LIMIT + 1) as i64],
        |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
    )?;
    for (index, entry) in entries.enumerate() {
        let (root, agent) = entry?;
        if index == ROOT_ASSOCIATION_LIMIT {
            // Earlier roots were fully visited. This root and all later roots
            // share the exhausted budget and must not claim complete lists.
            facts.truncated_roots.extend(roots.range(root..).cloned());
        } else {
            facts.root_agents.entry(root).or_default().push(agent);
        }
    }
    Ok(())
}

fn read_db_facts(
    db: Option<&crate::db::DbMutex>,
    scopes: &std::collections::HashSet<ScopeKey>,
    roots: &std::collections::BTreeSet<String>,
    mut previous: DbFacts,
) -> (DbFacts, bool) {
    let Some(db) = db else {
        return (previous, true);
    };
    // Only scopes observed on live or retained shell rows need a holder. No
    // context, registry, file or language-server lock is held in this closure.
    let loaded = with_db_read(db, |conn| {
        let mut facts = DbFacts {
            holders: crate::db::access_grant_rows::holders_for_scopes(conn, scopes)?,
            ..Default::default()
        };
        read_root_agents(conn, roots, &mut facts)?;
        Ok(facts)
    });
    if let Some(mut facts) = loaded {
        facts.saved = std::mem::take(&mut previous.saved);
        facts.saved_key = previous.saved_key;
        facts.samples = previous.samples;
        facts.unpublished = previous.unpublished;
        (facts, true)
    } else {
        (previous, false)
    }
}

fn collect(
    executor: &Executor,
    db: Option<&crate::db::DbMutex>,
    sampling: SampleRows,
    previous: DbFacts,
) -> Collected {
    collect_with_revisions(
        executor,
        db,
        sampling,
        previous,
        crate::bash_background::shell_metadata::facts_revision(),
        crate::db::bash_tasks::store_revision(),
    )
}

#[cfg(test)]
fn collect_at_revision(
    executor: &Executor,
    db: Option<&crate::db::DbMutex>,
    include_rows: bool,
    previous: DbFacts,
    revision: u64,
) -> Collected {
    collect_at_store_revision(
        executor,
        db,
        include_rows,
        previous,
        revision,
        crate::db::bash_tasks::store_revision(),
    )
}

#[cfg(test)]
fn collect_at_store_revision(
    executor: &Executor,
    db: Option<&crate::db::DbMutex>,
    include_rows: bool,
    previous: DbFacts,
    revision: u64,
    generation: u64,
) -> Collected {
    collect_with_revisions(
        executor,
        db,
        SampleRows::requested(include_rows),
        previous,
        revision,
        generation,
    )
}

/// What changed in the saved task rows the pane can show since `saved` was read
/// at `previous_key`, with the state they are at now; no changes when that
/// state is the same.
///
/// Rows that nobody wrote since are kept, not read again. That needs the name
/// of every task written: if another connection committed, the connection was
/// replaced or this process no longer knows its own writes, all are read.
///
/// `bash_tasks` keeps every task until retention deletes it, so the table can
/// be large while the pane shows few rows. The row ids come from one indexed
/// read; the rows themselves, each carrying its metadata JSON, are read in
/// batches with the shared connection released in between, so other callers
/// never queue behind the whole read. A write landing between batches shows
/// on the next collection: it changes the key read with the ids.
fn read_saved_rows(
    db: &crate::db::DbMutex,
    previous_key: Option<SavedKey>,
    saved: &SavedRows,
    generation: u64,
) -> Option<(SavedKey, Option<SavedChanges>)> {
    let (saved_key, changed) = with_db_read(db, |conn| {
        // data_version catches committed writes from other connections
        // and processes; the process generation covers this connection's
        // own writes, which SQLite excludes from data_version.
        let saved_key = SavedKey {
            connection: db.identity(),
            generation,
            data_version: conn.query_row("PRAGMA data_version", [], |row| row.get(0))?,
        };
        if previous_key == Some(saved_key) {
            return Ok((saved_key, None));
        }
        let ids = crate::db::bash_tasks::operator_shell_row_ids(
            conn,
            now().saturating_sub(RETENTION_MS),
        )?;
        // Asked under the lock and not only up to `generation`, so a write that
        // got in just before the lock is read now, together with its row id.
        let written = previous_key
            .filter(|previous| {
                previous.connection == saved_key.connection
                    && previous.data_version == saved_key.data_version
            })
            .and_then(|previous| crate::db::bash_tasks::tasks_written_since(previous.generation));
        Ok((saved_key, Some((ids, written))))
    })?;
    let Some((ids, written)) = changed else {
        return Some((saved_key, None));
    };
    // SQLite gives the row id of a deleted task to a new one. The cached row
    // names the deleted task, whose deletion is a write like any other.
    let (kept, changed): (Vec<i64>, Vec<i64>) = ids.into_iter().partition(|id| {
        written.as_ref().is_some_and(|written| {
            saved
                .get(id)
                .is_some_and(|row| !written.contains(&row.task_id))
        })
    });
    let mut read = Vec::with_capacity(changed.len());
    for batch in changed.chunks(crate::db::bash_tasks::OPERATOR_SHELL_ROW_BATCH) {
        read.extend(with_db_read_batch(db, |conn| {
            crate::db::bash_tasks::bash_task_rows_by_rowid(conn, batch)
        })?);
    }
    Some((saved_key, Some(SavedChanges { kept, read })))
}

/// Whether the database still offers this row to the list. Rows are read again
/// only when the store changes, so one that was in the window when it was read
/// can have left it since.
fn saved_in_window(row: &crate::db::bash_tasks::BashTaskRow, observed_at: u64) -> bool {
    let completed_at = row.completed_at.map(|ms| u64::try_from(ms).unwrap_or(0));
    state::ended_retained(completed_at, observed_at)
}

/// Whether collecting the rows now could give others than the last time, given
/// that the store and the facts did not change since. Rows that only left the
/// window are not a change: they expire from the published list by themselves.
fn sources_changed(
    contexts: &[Arc<crate::context::AppContext>],
    facts: &DbFacts,
    observed_at: u64,
) -> bool {
    let in_window = |metadata: &crate::bash_background::persistence::PersistedTask| {
        state::ended_retained(metadata.finished_at, observed_at)
    };
    let mut live = std::collections::HashSet::new();
    facts.unsaved_revision
        || contexts.iter().any(|ctx| {
            ctx.bash_background()
                .shell_tasks_changed(&facts.samples, in_window, &mut live)
        })
        || facts.samples.live_task_gone(&live, in_window)
        || facts
            .saved
            .values()
            .filter(|row| saved_in_window(row, observed_at) && !live.contains(&row.task_id))
            .any(|row| facts.samples.saved_row_changed(row))
}

fn collect_with_revisions(
    executor: &Executor,
    db: Option<&crate::db::DbMutex>,
    sampling: SampleRows,
    previous: DbFacts,
    revision: u64,
    generation: u64,
) -> Collected {
    #[cfg(test)]
    COLLECT_CALLS.fetch_add(1, Ordering::Relaxed);
    let contexts = executor.actor_contexts();
    let bound_roots: std::collections::BTreeSet<_> = contexts
        .iter()
        .filter_map(|ctx| {
            ctx.config()
                .project_root
                .as_ref()
                .map(|root| root.display().to_string())
        })
        .collect();
    let key = FactsKey {
        revision,
        roots: bound_roots.clone(),
        db_identity: db.map(crate::db::DbMutex::identity),
    };
    let mut dirty = previous.unpublished || previous.key.as_ref() != Some(&key);
    let mut facts = previous;
    let mut db_available = true;
    if let Some(db) = db {
        if let Some((saved_key, changes)) =
            read_saved_rows(db, facts.saved_key, &facts.saved, generation)
        {
            if let Some(changes) = changes {
                changes.apply(&mut facts.saved);
                dirty = true;
            }
            facts.saved_key = Some(saved_key);
        } else {
            db_available = false;
        }
    }
    let observed_at = now();
    // Registries keep finished tasks much longer than the feed shows
    // them; skip expired ones before they are redacted or sampled.
    let in_window = |metadata: &crate::bash_background::persistence::PersistedTask| {
        state::ended_retained(metadata.finished_at, observed_at)
    };
    let observe = db_available
        && (dirty
            || match sampling {
                SampleRows::OnFactsChange => false,
                SampleRows::ProbeLiveOutput => contexts.iter().any(|ctx| {
                    ctx.bash_background()
                        .shell_outputs_changed(&facts.samples, in_window)
                }),
                SampleRows::ProbeSources => sources_changed(&contexts, &facts, observed_at),
                SampleRows::Requested => true,
            });
    let mut observations = Vec::new();
    let mut sources = HashMap::new();
    for ctx in &contexts {
        if observe {
            let registry = ctx.bash_background();
            for snapshot in registry.shell_snapshots_cached(&mut facts.samples, in_window) {
                if !state::ended_retained(snapshot.metadata.finished_at, now()) {
                    continue;
                }
                if let Some(reader) = registry.shell_reader(&snapshot.metadata.task_id) {
                    sources.insert(snapshot.metadata.task_id.clone(), reader);
                }
                observations.push(snapshot);
            }
        }
    }
    if observe {
        let observed_at = now();
        let mut offered = std::collections::HashSet::new();
        for saved in facts.saved.values() {
            if sources.contains_key(&saved.task_id) {
                continue;
            }
            // Skip an expired row before sampling, or each collection would
            // reopen its files and then drop the sample again.
            if !saved_in_window(saved, observed_at) {
                continue;
            }
            offered.insert(saved.task_id.as_str());
            if let Some((snapshot, reader)) =
                ShellReader::persisted_cached(saved, &mut facts.samples)
            {
                if !state::ended_retained(snapshot.metadata.finished_at, now()) {
                    continue;
                }
                sources.insert(snapshot.metadata.task_id.clone(), reader);
                observations.push(snapshot);
            }
        }
        facts.samples.retain(&sources, &offered);
    }
    if dirty && db_available {
        let scopes = observations
            .iter()
            .filter_map(|snapshot| snapshot.metadata.scope.as_ref().map(ScopeKey::for_grants))
            .collect();
        (facts, db_available) = read_db_facts(db, &scopes, &bound_roots, facts);
        if db_available {
            facts.key = Some(key);
        }
    }
    #[cfg(test)]
    AFTER_DB_FACTS.with(|hook| {
        if let Some(hook) = hook.borrow_mut().take() {
            hook();
        }
    });
    let mut rows = Vec::new();
    if observe && db_available {
        for snapshot in observations {
            let mut row = project_row(&snapshot, None);
            row.revision = snapshot.metadata.shell_revision;
            row.holder = resolved_holder(
                snapshot
                    .metadata
                    .scope
                    .as_ref()
                    .and_then(|scope| facts.holders.get(&ScopeKey::for_grants(scope)))
                    .cloned(),
                &snapshot.metadata,
            );
            rows.push(row);
        }
        facts.unsaved_revision = false;
    }
    let mut root_agents = facts.root_agents.clone();
    root_agents.retain(|root, _| bound_roots.contains(root));
    for row in &mut rows {
        if let Some(reader) = sources.get(&row.task_id) {
            let previous = row.revision;
            let saved = set_row_revision(row, reader, previous);
            facts.unsaved_revision |= !saved && reader.is_persisted();
        }
    }
    let mut roots = Vec::new();
    let mut degraded = false;
    let mut building = false;
    for ctx in contexts {
        let snapshot = ctx.build_operator_status_snapshot();
        let Some(root) = snapshot["project_root"].as_str() else {
            continue;
        };
        let mut agents = root_agents.remove(root).unwrap_or_default();
        agents.extend(ctx.project_folder_agent_ids());
        agents.sort();
        agents.dedup();
        let text_index = readiness(&snapshot["search_index"]);
        let call_graph = if snapshot["callgraph_store"].is_null()
            && snapshot["features"]["callgraph_store"] == false
        {
            Readiness {
                state: "disabled".into(),
                reason: Some("configured_disabled".into()),
            }
        } else {
            readiness(&snapshot["callgraph_store"])
        };
        let meaning = readiness(&snapshot["semantic_index"]);
        degraded |= snapshot["degraded"].as_bool().unwrap_or(false)
            || [&text_index, &call_graph, &meaning]
                .iter()
                .any(|plane| plane.state == "degraded");
        building |= [&text_index, &call_graph, &meaning]
            .iter()
            .any(|plane| plane.state == "building");
        let lsp = ctx
            .try_lsp()
            .map(|manager| manager.operator_server_states());
        let lsp = lsp.map(|servers| {
            let mut lsp: Vec<_> = servers
                .into_iter()
                .map(|(server, state, reason)| Lsp {
                    server,
                    state,
                    reason,
                })
                .collect();
            let config = ctx.config();
            for server in config.disabled_lsp.iter().chain(
                config
                    .lsp_servers
                    .iter()
                    .filter(|server| server.disabled)
                    .map(|server| &server.id),
            ) {
                lsp.retain(|entry| &entry.server != server);
                lsp.push(Lsp {
                    server: server.clone(),
                    state: "disabled".into(),
                    reason: Some("configured_disabled".into()),
                });
            }
            lsp.sort_by(|a, b| a.server.cmp(&b.server));
            lsp
        });
        roots.push(RootStatus {
            root: root.into(),
            agent_ids: agents,
            agent_ids_truncated: facts.truncated_roots.contains(root).then_some(true),
            text_index,
            call_graph,
            meaning,
            lsp,
            errors: snapshot["status_bar_values"]["errors"].as_u64(),
            warnings: snapshot["status_bar_values"]["warnings"].as_u64(),
            todos: snapshot["status_bar_values"]["todos"].as_u64(),
        });
    }
    for (root, mut agents) in root_agents {
        agents.sort();
        agents.dedup();
        let readiness = Readiness {
            state: if bound_roots.contains(&root) {
                "building"
            } else {
                "disabled"
            }
            .into(),
            reason: Some(
                if bound_roots.contains(&root) {
                    "status_busy"
                } else {
                    "root_not_bound"
                }
                .into(),
            ),
        };
        roots.push(RootStatus {
            agent_ids_truncated: facts.truncated_roots.contains(&root).then_some(true),
            root,
            agent_ids: agents,
            text_index: readiness.clone(),
            call_graph: readiness.clone(),
            meaning: readiness,
            lsp: None,
            errors: None,
            warnings: None,
            todos: None,
        });
    }
    roots.sort_by(|a, b| a.root.cmp(&b.root));
    Collected {
        rows,
        status: Status {
            aft: Aft {
                version: env!("CARGO_PKG_VERSION").into(),
                card: if degraded {
                    "degraded"
                } else if building {
                    "building"
                } else {
                    "ready"
                }
                .into(),
            },
            roots,
        },
        sources,
        db: facts,
        db_available,
        rows_refreshed: observe,
    }
}

#[cfg(test)]
#[path = "runtime_tests.rs"]
mod tests;
