use super::{types::*, *};
use aft_base::protocol::catalog_presence::{advertises, is_present, CatalogPresence};
use aft_base::protocol::module_list::{listed_module, Listing, ModuleList};
use serde::Serialize;
use serde_json::json;
use std::{
    path::Path,
    sync::{Arc, OnceLock, RwLock},
    time::{Duration, Instant},
};
use subc_client_rs::{
    CallError, CallOptions, ConsumerOptions, RouteCloseDisposition, RouteEndReason, RouteHandle,
    SubcConsumer, SubscribeOptions, Subscription,
};
use subc_protocol::{BindIdentity, RouteTarget};
use tokio::{sync::Mutex, time::Instant as Deadline};

/// Capability ck-motor advertises when it accepts Windows jobs. Capability
/// names must have the `<name>/v<N>` shape the subc daemon validates.
pub(crate) const WINDOWS_CAPABILITY: &str = "exec-remote-windows/v1";

pub const CAPABILITY: &str = "exec-remote/v1";

/// How many records of a job wait for AFT before the client drops the stream
/// and AFT has to follow the job again. A save on a slow disk can take longer
/// than a busy job needs for a hundred records.
pub(super) const EVENT_BUFFER: usize = 1_024;

// Agent-visible text, approved by Ufuk; change it only with his approval.
const MEMORY_UNSUPPORTED_REFUSAL: &str =
    "This build server can't take a memory size yet; run the job without one.";
const OFFLINE_UNSUPPORTED_REFUSAL: &str = "runon \"linux,offline\" is unavailable: this computer's Remote Builds is too old for it. Use plain linux, or update CortexKit.";

/// Local, monotonic launch timings. Phase labels are static so diagnostics
/// cannot accidentally include command text, paths, or environment values.
pub(crate) struct LaunchTimings {
    started: Instant,
    entered: Instant,
    phase: &'static str,
    phases: Vec<(&'static str, std::time::Duration)>,
    admission_deadline: Option<Deadline>,
}

impl LaunchTimings {
    pub(crate) fn new(started: Instant, phase: &'static str) -> Self {
        Self {
            started,
            entered: started,
            phase,
            phases: Vec::new(),
            admission_deadline: None,
        }
    }

    pub(crate) fn limit_admission(&mut self, remaining: Duration) {
        self.admission_deadline = Deadline::now().checked_add(remaining);
    }

    pub(crate) fn enter(&mut self, phase: &'static str) {
        let now = Instant::now();
        self.phases
            .push((self.phase, now.duration_since(self.entered)));
        self.entered = now;
        self.phase = phase;
    }

    fn sent(mut self, task_id: &str, session: &str, sent_at: Instant) {
        use std::fmt::Write as _;

        self.phases
            .push((self.phase, sent_at.duration_since(self.entered)));
        let mut phases = String::new();
        for (name, elapsed) in self.phases {
            if !phases.is_empty() {
                phases.push(',');
            }
            let _ = write!(phases, "{name}:{}", elapsed.as_millis());
        }
        crate::slog_info!(
            "runon: exec.run sent task_id={} session={} pre_send_ms={} phases={}",
            task_id,
            session,
            sent_at.duration_since(self.started).as_millis(),
            phases,
        );
    }
}

pub(crate) struct RunDiagnostics<'a> {
    pub(crate) capture: Option<crate::bash_background::registry::runon_capture::Submission>,
    pub task_id: &'a str,
    pub session: &'a str,
    pub timings: LaunchTimings,
}

/// An authenticated daemon route to the catalog's sole capability provider.
/// No module ID fallback, SSH transport, or snapshotting.
#[derive(Clone)]
pub struct ExecRemoteClient {
    consumer: Arc<SubcConsumer>,
    modules: Arc<ModuleList>,
    identity: BindIdentity,
    route: Arc<SharedRoute>,
    /// This job's place, if the connection serves other jobs too.
    _place: Option<Arc<connections::Place>>,
}

struct SharedRoute {
    current: RwLock<Arc<OpenedRoute>>,
    reopening: Mutex<()>,
}

struct OpenedRoute {
    handle: RouteHandle,
    module_id: String,
    catalog_epoch: u64,
    presence: Mutex<CatalogPresence>,
    /// Capability checks on the same route share one successful catalog read.
    /// A replacement route checks again before sending a job.
    provided: OnceLock<Arc<[String]>>,
}

enum StreamRequest<'a> {
    Run(&'a RunRequest),
    ReturnRetry(&'a RunRequest),
    Attach { point: ResumePoint, reopen: bool },
}

impl StreamRequest<'_> {
    fn queue_limit(&self) -> Option<Duration> {
        match self {
            Self::Run(run) | Self::ReturnRetry(run) => {
                run.queue_wait_limit_s.map(Duration::from_secs)
            }
            Self::Attach { .. } => None,
        }
    }
}

impl OpenedRoute {
    async fn open(
        consumer: &Arc<SubcConsumer>,
        modules: &ModuleList,
        identity: BindIdentity,
        deadline: Option<Deadline>,
    ) -> Result<Self, CallError> {
        // The list that the process's catalog watch keeps costs no request. It
        // can be a moment behind, so a failure counts only once the daemon
        // confirmed that list.
        if let Some(watched) = modules.watched() {
            let opened = Self::open_listed(consumer, &watched, identity.clone(), deadline).await;
            if opened.is_ok() {
                return opened;
            }
            let Ok(listing) = modules.current(consumer).await else {
                return opened;
            };
            if listing.generation == watched.generation {
                return opened;
            }
            return Self::open_listed(consumer, &listing, identity, deadline).await;
        }
        let listing = modules.current(consumer).await?;
        Self::open_listed(consumer, &listing, identity, deadline).await
    }

    async fn open_listed(
        consumer: &SubcConsumer,
        listing: &Listing,
        identity: BindIdentity,
        deadline: Option<Deadline>,
    ) -> Result<Self, CallError> {
        let catalog_epoch = consumer.current_epoch();
        let mut claimants: Vec<_> = listing
            .modules
            .iter()
            .filter(|entry| advertises(entry, CAPABILITY))
            .cloned()
            .collect();
        let module_id = match claimants.as_slice() {
            [] => {
                return Err(CallError::CapabilityUnprovided {
                    capability: CAPABILITY.into(),
                });
            }
            [entry] => entry.module_id.clone(),
            _ => {
                let mut claimants: Vec<_> =
                    claimants.into_iter().map(|entry| entry.module_id).collect();
                claimants.sort();
                return Err(CallError::CapabilityAmbiguous {
                    capability: CAPABILITY.into(),
                    claimants,
                });
            }
        };
        let mut presence = CatalogPresence::default();
        presence.update(&mut claimants);
        let mut options = CallOptions::default();
        if let Some(deadline) = deadline {
            options.timeout = deadline.saturating_duration_since(Deadline::now());
        }
        let handle = consumer
            .open_route(
                RouteTarget::ManagementSurface {
                    module_id: module_id.clone(),
                },
                identity,
                options,
            )
            .await?;
        Ok(Self {
            handle,
            module_id,
            catalog_epoch,
            presence: Mutex::new(presence),
            provided: OnceLock::new(),
        })
    }
}

impl ExecRemoteClient {
    pub(crate) async fn return_max_bytes(&self) -> Result<u64, Error> {
        self.return_max_bytes_on(&self.opened_route()).await
    }

    async fn return_max_bytes_on(&self, route: &OpenedRoute) -> Result<u64, Error> {
        Ok(
            if self
                .advertises(route, RETURN_LARGE_CAPABILITY)
                .await
                .map_err(Error::Transport)?
            {
                RETURN_LARGE_MAX_BYTES_CAP
            } else {
                super::return_max_bytes()
            },
        )
    }

    pub async fn connect(connection_file: &Path, identity: BindIdentity) -> Result<Self, Error> {
        let consumer = aft_base::registration::connect_consumer(
            "exec_remote",
            connection_file,
            ConsumerOptions::default(),
        )
        .await
        .map_err(Error::Connection)?;
        let modules = ModuleList::of(connection_file);
        Self::from_consumer(Arc::new(consumer), modules, identity).await
    }

    /// Like [`Self::connect`], on a connection that serves other jobs too. Only
    /// for the workers that run on [`connections::runtime`].
    pub(crate) async fn connect_shared(
        connection_file: &Path,
        identity: BindIdentity,
    ) -> Result<Self, Error> {
        let (place, consumer) = connections::place(connection_file)
            .await
            .map_err(Error::Connection)?;
        let modules = ModuleList::of(connection_file);
        match Self::from_consumer(consumer, modules, identity).await {
            Ok(client) => Ok(Self {
                _place: Some(Arc::new(place)),
                ..client
            }),
            Err(error) => {
                // The caller tries again and must not meet a dead connection.
                place.retire();
                Err(error)
            }
        }
    }

    /// Reuse AFT's existing authenticated connection and daemon route machinery.
    async fn from_consumer(
        consumer: Arc<SubcConsumer>,
        modules: Arc<ModuleList>,
        identity: BindIdentity,
    ) -> Result<Self, Error> {
        let route = OpenedRoute::open(&consumer, &modules, identity.clone(), None)
            .await
            .map_err(Error::Transport)?;
        Ok(Self {
            consumer,
            modules,
            identity,
            route: Arc::new(SharedRoute {
                current: RwLock::new(Arc::new(route)),
                reopening: Mutex::new(()),
            }),
            _place: None,
        })
    }

    fn opened_route(&self) -> Arc<OpenedRoute> {
        Arc::clone(&self.route.current.read().unwrap())
    }

    async fn refresh_route(
        &self,
        failed: &Arc<OpenedRoute>,
        deadline: Option<Deadline>,
    ) -> Result<Arc<OpenedRoute>, CallError> {
        let _reopening = self.route.reopening.lock().await;
        let current = self.opened_route();
        if !Arc::ptr_eq(&current, failed) {
            return Ok(current);
        }
        let mut delay = Duration::from_millis(25);
        let opened = loop {
            let opening = OpenedRoute::open(
                &self.consumer,
                &self.modules,
                self.identity.clone(),
                deadline,
            );
            match opening.await {
                Ok(opened) => break Arc::new(opened),
                // The catalog may briefly have no provider while ck-motor
                // registers again. Once listed, the SDK's route.open handles
                // the daemon's module_reloading/warming/target_unavailable refusals.
                Err(error @ CallError::CapabilityUnprovided { .. }) => {
                    if deadline
                        .is_none_or(|end| end.saturating_duration_since(Deadline::now()) <= delay)
                    {
                        return Err(error);
                    }
                    tokio::time::sleep(delay).await;
                    delay = next_route_delay(delay);
                }
                Err(error) => return Err(error),
            }
        };
        *self.route.current.write().unwrap() = Arc::clone(&opened);
        Ok(opened)
    }

    pub async fn run(&self, request: &RunRequest) -> Result<RemoteStream, Error> {
        self.run_with_diagnostics(request, None).await
    }

    pub(crate) async fn run_with_diagnostics(
        &self,
        request: &RunRequest,
        diagnostics: Option<RunDiagnostics<'_>>,
    ) -> Result<RemoteStream, Error> {
        // Submitting is when the job's inputs are captured, so the
        // allocation tracer names that step for whatever it allocates.
        crate::alloc_trace::future(
            crate::alloc_trace::Label::REMOTE_INPUT_CAPTURE,
            None,
            self.submit_run(request, diagnostics),
        )
        .await
    }

    async fn submit_run(
        &self,
        request: &RunRequest,
        diagnostics: Option<RunDiagnostics<'_>>,
    ) -> Result<RemoteStream, Error> {
        let capture = diagnostics.as_ref().and_then(|d| d.capture.clone());
        self.stream(StreamRequest::Run(request), diagnostics, capture)
            .await
    }

    async fn prepare_run(
        &self,
        route: &OpenedRoute,
        request: &RunRequest,
        diagnostics: &mut Option<RunDiagnostics<'_>>,
        negotiated_return_cap: bool,
    ) -> Result<RunRequest, Error> {
        if request.network == Some(Network::Offline) {
            if let Some(diagnostics) = diagnostics.as_mut() {
                diagnostics.timings.enter("advertises_offline");
            }
            if !self
                .advertises(route, NETWORK_OFFLINE_CAPABILITY)
                .await
                .map_err(|error| {
                    Error::Protocol(format!(
                        "runon \"linux,offline\" capability discovery failed before launch: {error}"
                    ))
                })?
            {
                return Err(Error::Protocol(OFFLINE_UNSUPPORTED_REFUSAL.into()));
            }
        }
        if request.submission_key().is_some() || request.resume_from_seq().is_some() {
            if let Some(diagnostics) = diagnostics.as_mut() {
                diagnostics.timings.enter("run_supports_submission_key");
            }
            if !self
                .advertises(route, SUBMISSION_KEY_CAPABILITY)
                .await
                .map_err(Error::Transport)?
            {
                return Err(Error::Protocol(
                    "executor does not advertise submission keys".into(),
                ));
            }
        }
        if request.memory_mib.is_some() {
            if let Some(diagnostics) = diagnostics.as_mut() {
                diagnostics.timings.enter("advertises_memory");
            }
            if !self
                .advertises(route, MEMORY_CAPABILITY)
                .await
                .map_err(|error| {
                    Error::Protocol(format!("{MEMORY_UNSUPPORTED_REFUSAL} ({error})"))
                })?
            {
                return Err(Error::Protocol(MEMORY_UNSUPPORTED_REFUSAL.into()));
            }
        }
        if request.platform == Some(Platform::Windows) {
            if let Some(diagnostics) = diagnostics.as_mut() {
                diagnostics.timings.enter("advertises_windows");
            }
            if !self
                .advertises(route, WINDOWS_CAPABILITY)
                .await
                .map_err(|error| {
                    Error::Protocol(format!(
                        "runon \"windows\" capability discovery failed before launch: {error}"
                    ))
                })?
            {
                return Err(Error::Protocol(format!("runon \"windows\" is unavailable: the build server doesn't offer Windows jobs yet (missing {WINDOWS_CAPABILITY})")));
            }
        }
        // A runner without chunked return would run the command and drop the
        // requested files, so refuse before submitting anything.
        if !request.return_paths.is_empty() {
            if let Some(diagnostics) = diagnostics.as_mut() {
                diagnostics.timings.enter("advertises_return_chunked");
            }
            if !self
                .advertises(route, RETURN_CHUNKED_CAPABILITY)
                .await
                .map_err(|error| {
                    Error::Protocol(format!(
                        "return_paths capability discovery failed before launch: {error}"
                    ))
                })?
            {
                return Err(Error::MissingCapability {
                    feature: "return_paths",
                    capability: RETURN_CHUNKED_CAPABILITY,
                });
            }
        }
        // Recheck on the route that sends the saved request. A retry with the
        // same submission key must not change its inputs if the route changed.
        if !request.ignored_files.is_empty() && !self.supports_named_ignored_files_on(route).await {
            return Err(Error::Protocol(
                "the build server no longer accepts named ignored files".into(),
            ));
        }
        // Progress is optional display data. Older executors receive no opt-in,
        // even if a saved request was created against a newer executor.
        let mut request = request.clone().with_progress(
            self.advertises(route, PROGRESS_CAPABILITY)
                .await
                .unwrap_or(false),
        );
        if !request.return_paths.is_empty() && !negotiated_return_cap {
            let maximum = self.return_max_bytes_on(route).await?;
            request.return_max_bytes =
                Some(request.return_max_bytes.unwrap_or(maximum).min(maximum));
        }
        Ok(request)
    }

    pub(crate) async fn supports_named_ignored_files(&self) -> bool {
        self.supports_named_ignored_files_on(&self.opened_route())
            .await
    }

    async fn supports_named_ignored_files_on(&self, route: &OpenedRoute) -> bool {
        self.advertises(route, NAMED_IGNORED_FILES_CAPABILITY)
            .await
            .unwrap_or(false)
    }

    pub(crate) async fn supports_submission_key(&self) -> Result<bool, Error> {
        self.advertises(&self.opened_route(), SUBMISSION_KEY_CAPABILITY)
            .await
            .map_err(Error::Transport)
    }

    pub(crate) async fn reopen_route(&self) -> Result<(), Error> {
        self.refresh_route(&self.opened_route(), None)
            .await
            .map(|_| ())
            .map_err(Error::Transport)
    }

    /// Whether the module serving this route advertises `capability` in the
    /// daemon catalog.
    async fn advertises(&self, route: &OpenedRoute, capability: &str) -> Result<bool, CallError> {
        Ok(self
            .provided(route)
            .await?
            .iter()
            .any(|provided| provided == capability))
    }

    /// The capabilities the catalog lists for this route's module, read once
    /// per route (see the `provided` field).
    async fn provided(&self, route: &OpenedRoute) -> Result<Arc<[String]>, CallError> {
        if let Some(provided) = route.provided.get() {
            return Ok(Arc::clone(provided));
        }
        let mut presence = route.presence.lock().await;
        if let Some(provided) = route.provided.get() {
            return Ok(Arc::clone(provided));
        }
        let listed_entry = match listed_module(&self.consumer, &route.module_id).await {
            Ok(entry) => entry,
            Err(error) => {
                *presence = CatalogPresence::default();
                return Err(error);
            }
        };
        if self.consumer.current_epoch() != route.catalog_epoch {
            *presence = CatalogPresence::default();
        }
        let mut entries = Vec::from_iter(listed_entry);
        presence.update(&mut entries);
        let mut listed = false;
        let provided: Arc<[String]> = entries
            .iter()
            .filter(|module| is_present(module))
            .inspect(|_| listed = true)
            .filter_map(|module| module.capabilities.as_ref())
            .flat_map(|capabilities| capabilities.provides.iter().cloned())
            .collect();
        if !listed {
            // The module is missing from this listing (it may be registering
            // again): it advertises nothing now, and the next check looks again.
            return Ok(provided);
        }
        *presence = CatalogPresence::default();
        Ok(Arc::clone(route.provided.get_or_init(|| provided)))
    }

    /// Resume from the last durably delivered seq, not from the last received
    /// packet. `from_seq` on the wire is inclusive, so this sends last_seq + 1.
    pub async fn attach(&self, point: ResumePoint) -> Result<RemoteStream, Error> {
        self.attach_on_route(point, true).await
    }

    /// Background recovery owns route reopening so it can honor a
    /// `bash.kill_scope` request before issuing another attach.
    pub(crate) async fn attach_once(&self, point: ResumePoint) -> Result<RemoteStream, Error> {
        self.attach_on_route(point, false).await
    }

    async fn attach_on_route(
        &self,
        point: ResumePoint,
        reopen: bool,
    ) -> Result<RemoteStream, Error> {
        self.stream(StreamRequest::Attach { point, reopen }, None, None)
            .await
    }

    async fn stream(
        &self,
        request: StreamRequest<'_>,
        mut diagnostics: Option<RunDiagnostics<'_>>,
        capture: Option<crate::bash_background::registry::runon_capture::Submission>,
    ) -> Result<RemoteStream, Error> {
        let mut route = self.opened_route();
        let mut retry = None;
        let mut delay = Duration::from_millis(25);
        let (subscription, consumer, attached, return_request) = loop {
            let prepare = async {
                #[allow(unused_mut)]
                let (body, mut consumer, attached, return_request) = match &request {
                    StreamRequest::Run(run) | StreamRequest::ReturnRetry(run) => {
                        let cap_retry = matches!(request, StreamRequest::ReturnRetry(_));
                        let run = self
                            .prepare_run(&route, run, &mut diagnostics, cap_retry)
                            .await?;
                        let body = envelope("exec.run", &run)?;
                        let consumer = StreamConsumer::keyed_run(run.resume_from_seq());
                        let record_return = !run.return_paths.is_empty() && !cap_retry;
                        (body, consumer, false, record_return.then_some(run))
                    }
                    StreamRequest::Attach { point, .. } => (
                        envelope("exec.attach", &point.attach_request()?)?,
                        StreamConsumer::resume(point.clone()),
                        true,
                        None,
                    ),
                };
                if let Some(capture) = &capture {
                    if let Some(diagnostics) = diagnostics.as_mut() {
                        diagnostics.timings.enter("foreground_capture_wait");
                    }
                    consumer.capture = Some(capture.before_send().await?);
                }
                Ok::<_, Error>((body, consumer, attached, return_request))
            };
            #[allow(unused_mut)]
            let (body, mut consumer, attached, return_request) = match retry.as_ref() {
                Some((deadline, _)) => match tokio::time::timeout_at(*deadline, prepare).await {
                    Ok(result) => result?,
                    Err(_) => return Err(Error::Transport(retry.unwrap().1)),
                },
                None => prepare.await?,
            };
            if let Some(diagnostics) = diagnostics.as_mut() {
                diagnostics.timings.enter("send");
            }
            let mut options = SubscribeOptions {
                event_buffer: EVENT_BUFFER,
                ..SubscribeOptions::default()
            };
            let now = Deadline::now();
            let deadline = if let Some((deadline, _)) = &retry {
                options.route_open_timeout = deadline.saturating_duration_since(now);
                if options.route_open_timeout.is_zero() {
                    if let Some(copy) = consumer.capture.take() {
                        copy.discard();
                    }
                    return Err(Error::Transport(retry.unwrap().1));
                }
                *deadline
            } else {
                let budget = request
                    .queue_limit()
                    .map_or(options.route_open_timeout, |limit| {
                        options.route_open_timeout.min(limit)
                    });
                let end = now + budget;
                diagnostics
                    .as_ref()
                    .and_then(|d| d.timings.admission_deadline)
                    .map_or(end, |limit| end.min(limit))
            };
            // Give the SDK the remaining send time rather than cancelling a
            // subscription future that might already have queued the request.
            match self
                .consumer
                .subscribe_route(&route.handle, body, options)
                .await
            {
                Ok(subscription) => break (subscription, consumer, attached, return_request),
                Err(error)
                    if !matches!(request, StreamRequest::Attach { reopen: false, .. })
                        && route_failed_before_send(&error) =>
                {
                    if let Some(copy) = consumer.capture.take() {
                        copy.discard();
                    }
                    retry.get_or_insert((deadline, error));
                }
                Err(error) => {
                    return Err(Error::Transport(match retry {
                        Some((end, original))
                            if Deadline::now() >= end && error.never_forwarded() == Some(true) =>
                        {
                            original
                        }
                        _ => error,
                    }));
                }
            }
            // Reopening and waiting for another caller's reopen are both
            // pre-dispatch, so the existing refusal is still true on timeout.
            let reopen = async {
                tokio::time::sleep(delay).await;
                self.refresh_route(&route, Some(deadline)).await
            };
            route = match tokio::time::timeout_at(deadline, reopen).await {
                Ok(Ok(route)) => route,
                _ => return Err(Error::Transport(retry.unwrap().1)),
            };
            delay = next_route_delay(delay);
        };
        let sent_at = Instant::now();
        if let Some(diagnostics) = diagnostics {
            diagnostics
                .timings
                .sent(diagnostics.task_id, diagnostics.session, sent_at);
        }
        let return_retry = return_request.clone().map(|run| (self.clone(), run));
        Ok(RemoteStream {
            subscription,
            client: self.clone(),
            consumer,
            lookahead: None,
            finished: false,
            end_error: None,
            received_frame: false,
            attached,
            sent_at: (!attached).then_some(sent_at),
            return_request,
            return_retry,
            pending_return_retry: None,
            capture,
        })
    }

    /// Cancel on the active call's key, then attach to observe the terminal.
    /// The SDK's unsubscribe sends Cancel but closes its local receiver, so the
    /// cancellation is never graded from that closure or from an acknowledgement.
    pub async fn cancel(&self, stream: &RemoteStream) -> Result<RemoteStream, Error> {
        stream
            .subscription
            .unsubscribe()
            .map_err(Error::Transport)?;
        let point = stream.resume_point().ok_or_else(|| {
            stream.consumer.recovery(
                "cancel sent before the job ID was received; the job cannot be re-attached",
            )
        })?;
        self.attach(point).await
    }

    /// Idempotent cancellation by job ID after a caller restart or detach.
    /// The acknowledgement is not a terminal; follow it with `attach`.
    pub async fn cancel_job(&self, job_id: Uuid) -> Result<CancelReply, Error> {
        match self
            .unary("exec.cancel", &CancelRequest::new(job_id))
            .await?
        {
            Reply::Cancel(reply) => Ok(reply),
            _ => unreachable!(),
        }
    }
    pub async fn status(&self) -> Result<StatusReply, Error> {
        match self.unary("exec.status", &StatusRequest::new()).await? {
            Reply::Status(reply) => Ok(reply),
            _ => unreachable!(),
        }
    }
    pub async fn prepare(&self, request: &PrepareRequest) -> Result<PrepareReply, Error> {
        match self.unary("workspace.prepare", request).await? {
            Reply::Prepare(reply) => Ok(reply),
            _ => unreachable!(),
        }
    }
    pub async fn drop_workspace(&self, request: &DropRequest) -> Result<DropReply, Error> {
        match self.unary("workspace.drop", request).await? {
            Reply::Drop(reply) => Ok(reply),
            _ => unreachable!(),
        }
    }
    async fn unary<T: Serialize>(&self, method: &str, params: &T) -> Result<Reply, Error> {
        let bytes = self
            .consumer
            .request(
                &self.opened_route().handle,
                envelope(method, params)?,
                CallOptions::default(),
            )
            .await
            .map_err(Error::Transport)?;
        decode_reply(method, &bytes)
    }
}

fn next_route_delay(delay: Duration) -> Duration {
    (delay * 2).min(Duration::from_secs(1))
}

fn route_failed_before_send(error: &CallError) -> bool {
    // For subscribe_route, the SDK rejects stale or retired handles before
    // emitting a frame. A typed close can be retried only if the SDK says the
    // request was never forwarded. A module error or a closed subscription
    // alone cannot prove ck-motor did not accept the job.
    matches!(error, CallError::StaleRouteHandle(_))
        || (error.never_forwarded() == Some(true)
            && error.terminal() != Some(true)
            && match error.close_reason() {
                Some(RouteEndReason::Daemon(reason)) => {
                    reason.disposition() == RouteCloseDisposition::MayReopen
                }
                Some(RouteEndReason::ClosedByCaller | RouteEndReason::ConnectionLost) => true,
                _ => false,
            })
}

fn envelope<T: Serialize>(method: &str, params: &T) -> Result<Vec<u8>, Error> {
    serde_json::to_vec(&json!({ "method": method, "params": params }))
        .map_err(|e| Error::Protocol(e.to_string()))
}

#[derive(Debug, PartialEq, Eq)]
pub enum StreamProgress {
    Record,
    AdmissionProgress,
    Complete(Verdict),
}

type PendingReturnRetry =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<RemoteStream, Error>> + Send>>;

/// One held-open run/attach observation. Dropping it sends request-level Cancel
/// (SDK semantics), which detaches at the executor, unlike `exec.cancel` by job
/// ID. Persist its resume point before dropping when recovery is needed.
pub struct RemoteStream {
    subscription: Subscription,
    /// Dropping the last client closes the connection that carries this
    /// stream, so the stream keeps one for callers that connect only to attach.
    client: ExecRemoteClient,
    consumer: StreamConsumer,
    lookahead: Option<Vec<u8>>,
    finished: bool,
    /// Why the subscription ended, when it ended with an error. The SDK gives
    /// that result once and panics if it is awaited again, but a worker that
    /// takes over an interrupted read can read a stream that already failed.
    end_error: Option<String>,
    received_frame: bool,
    attached: bool,
    sent_at: Option<Instant>,
    return_request: Option<RunRequest>,
    return_retry: Option<(ExecRemoteClient, RunRequest)>,
    pending_return_retry: Option<PendingReturnRetry>,
    capture: Option<crate::bash_background::registry::runon_capture::Submission>,
}

impl RemoteStream {
    pub(crate) fn is_attach(&self) -> bool {
        self.attached
    }

    pub(crate) fn sent_at(&self) -> Option<Instant> {
        self.sent_at
    }

    pub fn resume_point(&self) -> Option<ResumePoint> {
        self.consumer.resume_point()
    }

    /// StreamEnd and transport errors alone do not prove the job still exists.
    pub(crate) fn received_frame(&self) -> bool {
        self.received_frame
    }

    /// Read one record into a sink; admission progress is display-only. Outside
    /// output-gap recovery, a known terminal followed by clean StreamEnd is
    /// required to complete a run; loss/decode errors require status/attach.
    /// During output-gap recovery, the
    /// saved executor terminal still supplies the outcome even if a later attach
    /// closes with an error or does not repeat that terminal.
    /// There is no response deadline here: request timeout bounds remote run
    /// time only, and the executor owns queue waiting and reconnects to runner.
    pub async fn next<S: OutputSink>(&mut self, sink: &mut S) -> Result<StreamProgress, Error> {
        self.next_inner(sink, false).await
    }

    pub(crate) async fn next_output_pass<S: OutputSink>(
        &mut self,
        sink: &mut S,
    ) -> Result<StreamProgress, Error> {
        self.next_inner(sink, true).await
    }

    async fn next_inner<S: OutputSink>(
        &mut self,
        sink: &mut S,
        batch_output: bool,
    ) -> Result<StreamProgress, Error> {
        loop {
            if let Some(retry) = self.pending_return_retry.as_mut() {
                // `next` can be dropped while waiting. Keep the one permitted
                // retry, including its pre-send wait and deadline, in the stream.
                let result = retry.await;
                self.pending_return_retry = None;
                let next = result?;
                self.subscription = next.subscription;
                self.client = next.client;
                self.consumer = next.consumer;
                self.sent_at = next.sent_at;
                self.end_error = None;
            }
            if let Some(request) = self.return_request.take() {
                sink.return_request(&request, false)?;
            }
            if self.finished {
                return self.consumer.finish().map(StreamProgress::Complete);
            }
            if let Some(reason) = &self.end_error {
                // Recovering an output gap can complete a stream that ended
                // with an error; its outcome stays the answer.
                return match self.consumer.finish() {
                    Ok(verdict) => Ok(StreamProgress::Complete(verdict)),
                    Err(_) => Err(self.consumer.recovery(reason.clone())),
                };
            }
            let bytes = match self.lookahead.take() {
                Some(bytes) => Some(bytes),
                None => self.subscription.events().recv().await,
            };
            if let Some(bytes) = bytes {
                let result = if batch_output {
                    // Never wait to fill an output pass. A lone record must be
                    // visible even if the runner has nothing else to send.
                    let events = self.subscription.events();
                    self.consumer.consume_frame_pass(
                        bytes,
                        || events.try_recv().ok(),
                        &mut self.lookahead,
                        sink,
                    )
                } else {
                    self.consumer.consume_frame(&bytes, sink)
                };
                match result {
                    Ok(false) => return Ok(StreamProgress::AdmissionProgress),
                    Ok(true) => self.received_frame = true,
                    Err(error) => {
                        self.received_frame = true;
                        return Err(self.consumer.recovery(error.to_string()));
                    }
                }
                return Ok(StreamProgress::Record);
            }
            if let Err(error) = self.subscription.closed().await {
                self.end_error = Some(error.to_string());
                // Only this typed submit refusal proves no job was created. A
                // record (including acceptance) rules out resubmitting the call.
                if !self.received_frame && self.consumer.known_job_id().is_none() {
                    if let Some((client, request)) = self.return_retry.take() {
                        if let Some(maximum) = refused_return_cap(&error, &request) {
                            let request = request.with_return_max_bytes(maximum);
                            if sink.return_request(&request, true)? {
                                let capture = self.capture.take();
                                // The typed cap refusal proves there was no copy.
                                if let Some(copy) = self.consumer.capture.take() {
                                    copy.discard();
                                }
                                self.pending_return_retry = Some(Box::pin(async move {
                                    client
                                        .stream(StreamRequest::ReturnRetry(&request), None, capture)
                                        .await
                                }));
                                continue;
                            }
                        }
                    }
                    if matches!(&error, subc_client_rs::CallError::Module(body) if body.code == "invalid_params")
                    {
                        return Err(Error::Transport(error));
                    }
                }
                if self
                    .consumer
                    .resume_point()
                    .is_some_and(|p| p.gap_recovery.is_some())
                {
                    return self
                        .consumer
                        .finish_recovery(sink)
                        .map(StreamProgress::Complete);
                }
                return Err(self.consumer.recovery(error.to_string()));
            }
            self.finished = true;
            return self
                .consumer
                .finish_recovery(sink)
                .map(StreamProgress::Complete);
        }
    }
}

fn refused_return_cap(error: &subc_client_rs::CallError, request: &RunRequest) -> Option<u64> {
    let subc_client_rs::CallError::Module(body) = error else {
        return None;
    };
    if body.code != "invalid_params" || request.return_paths.is_empty() {
        return None;
    }
    let detail: ReturnCapRefusal = serde_json::from_value(body.detail.clone()?).ok()?;
    let maximum = detail.max_bytes()?;
    (detail.field() == "return_max_bytes" && maximum < request.return_max_bytes?).then_some(maximum)
}

#[cfg(test)]
mod capability_tests {
    use super::{
        CAPABILITY, MEMORY_CAPABILITY, PROGRESS_CAPABILITY, RETURN_CHUNKED_CAPABILITY,
        RETURN_LARGE_CAPABILITY, WINDOWS_CAPABILITY,
    };

    /// The daemon refuses a HELLO whose manifest names a capability outside the
    /// `<name>/v<N>` grammar, so AFT must check for names that can exist on the wire.
    #[test]
    fn checked_capabilities_pass_the_daemon_grammar() {
        for capability in [
            CAPABILITY,
            MEMORY_CAPABILITY,
            WINDOWS_CAPABILITY,
            RETURN_CHUNKED_CAPABILITY,
            RETURN_LARGE_CAPABILITY,
            PROGRESS_CAPABILITY,
        ] {
            assert!(
                subc_protocol::manifest::is_valid_capability_identifier(capability),
                "{capability} is not a capability name the daemon admits"
            );
        }
    }
}
