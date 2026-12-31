//! Project-scoped settings slots shared by the routes bound to a root.
use super::*;
use aft_base::subc_config::ProjectBashSettings;

mod bash_settings;
use std::sync::Weak;
use tokio::task::JoinSet;

const PROJECT_GET_RETRY_BASE_MS: [u32; 4] = [100, 200, 400, 800];

#[derive(Default)]
pub(super) struct Projects(parking_lot::Mutex<HashMap<String, Weak<Project>>>);

pub(in crate::subc) struct Project {
    pub(in crate::subc) id: String,
    pub(in crate::subc) settings: ApprovedUser,
    schema: Arc<Schema>,
    registered: AtomicBool,
    view: tokio::sync::Mutex<ViewState>,
}

#[derive(Default)]
enum ViewState {
    #[default]
    Unloaded,
    UnknownProject,
    // When the daemon refuses the project settings request, use only the user
    // settings and let the next bind retry.
    // Remember the last refusal code so repeated binds do not flood the log.
    User(Option<String>),
    Project {
        view: Box<ConfigView>,
        refused_codes: HashSet<String>,
    },
}

/// Whether the daemon answered a project settings fetch. Without an answer
/// the loaded view stays, but an announced change is still to be fetched.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Fetched {
    Answered,
    Unanswered,
}

impl ViewState {
    fn loaded(view: ConfigView) -> Self {
        Self::Project {
            view: Box::new(view),
            refused_codes: HashSet::new(),
        }
    }

    fn keep_or_use_user(&mut self) {
        if matches!(self, Self::Unloaded) {
            *self = Self::User(None);
        }
    }
}

impl Projects {
    pub(super) fn ids(&self) -> Vec<String> {
        self.0.lock().keys().cloned().collect()
    }

    pub(super) fn slot(&self, id: &str, user: &ApprovedUser, schema: &Arc<Schema>) -> Arc<Project> {
        let mut slots = self.0.lock();
        if let Some(project) = slots.get(id).and_then(Weak::upgrade) {
            return project;
        }
        slots.retain(|_, slot| slot.strong_count() != 0);
        let project = Arc::new(Project {
            id: id.into(),
            settings: ApprovedUser::project(user),
            schema: schema.clone(),
            registered: AtomicBool::new(false),
            view: tokio::sync::Mutex::new(ViewState::default()),
        });
        slots.insert(id.into(), Arc::downgrade(&project));
        project
    }

    pub(super) fn existing(&self, id: &str) -> Option<Arc<Project>> {
        self.0.lock().get(id).and_then(Weak::upgrade)
    }
}

impl Project {
    pub(in crate::subc) fn registered(&self) -> bool {
        self.registered.load(Ordering::Acquire)
    }

    pub(super) async fn fetch(
        &self,
        control: &readiness::DaemonControl,
        executor: &Arc<Executor>,
        binding: bool,
    ) -> Result<Fetched, &'static str> {
        use readiness::ControlError;
        let mut current = self.view.lock().await;
        if binding
            && matches!(
                *current,
                ViewState::UnknownProject | ViewState::Project { .. }
            )
        {
            return Ok(Fetched::Answered);
        }
        let mut input = ConfigGetRequest::new();
        input.project_id = Some(self.id.clone());
        let reply = match request_project_view(control, &input).await {
            Ok(reply) => reply,
            Err(ControlError::Refused { code, .. }) if code == "unknown_project" => {
                self.registered.store(false, Ordering::Release);
                self.settings.use_user_view();
                *current = ViewState::UnknownProject;
                reload_roots(executor, &self.settings).await;
                return Ok(Fetched::Answered);
            }
            Err(ControlError::Refused { code, .. }) if code == "config_gated" => {
                current.keep_or_use_user();
                return Ok(Fetched::Answered);
            }
            Err(ControlError::Refused { code, .. }) => {
                self.handle_refusal(&mut current, executor, code).await;
                return Ok(Fetched::Answered);
            }
            Err(ControlError::NotAdvertised(_)) => {
                self.handle_refusal(&mut current, executor, "not_advertised".into())
                    .await;
                return Ok(Fetched::Answered);
            }
            Err(ControlError::Timeout | ControlError::ConnectionClosed) => {
                return if matches!(*current, ViewState::Unloaded) {
                    Err("settings_request_failed")
                } else {
                    Ok(Fetched::Unanswered)
                };
            }
            Err(ControlError::Decode(_)) => {
                self.keep_after_invalid_reply(&mut current, "invalid_settings_view");
                return Ok(Fetched::Answered);
            }
        };
        let recovery = reply.pending.as_ref().and(reply.active.as_ref()).cloned();
        let next = match project_view(reply, Some(&self.id)) {
            Ok(view) => view,
            Err(reason) => {
                self.keep_after_invalid_reply(&mut current, reason.as_str());
                return Ok(Fetched::Answered);
            }
        };
        self.registered.store(true, Ordering::Release);
        if matches!(&*current, ViewState::Project { view, .. } if superseded(&next, view)) {
            return Ok(Fetched::Answered);
        }
        match project_tier(&self.schema, &next) {
            Ok((tier, bash)) => {
                self.settings.replace_project(tier, bash);
                reload_roots(executor, &self.settings).await;
                self.report(control, &next, Ok(())).await;
                *current = ViewState::loaded(next);
            }
            Err(error) => {
                self.report(control, &next, Err(error)).await;
                self.keep_after_invalid_reply(&mut current, error);
                if !matches!(*current, ViewState::Project { .. }) {
                    if let Some((previous, (tier, bash))) = recovery.and_then(|view| {
                        let view =
                            project_view(ConfigGetReply::new(Some(view), None), Some(&self.id))
                                .ok()?;
                        let tier = project_tier(&self.schema, &view).ok()?;
                        Some((view, tier))
                    }) {
                        self.settings.replace_project(tier, bash);
                        reload_roots(executor, &self.settings).await;
                        *current = ViewState::loaded(previous);
                    }
                }
            }
        }
        Ok(Fetched::Answered)
    }

    async fn handle_refusal(
        &self,
        current: &mut ViewState,
        executor: &Arc<Executor>,
        code: String,
    ) {
        match current {
            ViewState::Project { refused_codes, .. } => {
                // Falling back could undo a stricter sandbox or a project-specific limit.
                if refused_codes.insert(code.clone()) {
                    tracing::warn!(
                        project_id = %self.id, refusal_code = %code,
                        "project settings were refused; keeping the current project view"
                    );
                }
            }
            ViewState::UnknownProject => {}
            ViewState::User(Some(last)) if last == &code => {}
            ViewState::Unloaded | ViewState::User(_) => {
                tracing::warn!(
                    project_id = %self.id, refusal_code = %code,
                    "project settings were refused; using the user view"
                );
                self.settings.use_user_view();
                *current = ViewState::User(Some(code));
                reload_roots(executor, &self.settings).await;
            }
        }
    }

    fn keep_after_invalid_reply(&self, current: &mut ViewState, reason: &'static str) {
        tracing::warn!(
            project_id = %self.id, reason,
            "project settings reply was not applied"
        );
        current.keep_or_use_user();
    }

    async fn report(
        &self,
        control: &readiness::DaemonControl,
        view: &ConfigView,
        outcome: Result<(), &'static str>,
    ) {
        if let Err(reason) = report(control, view, outcome).await {
            let reason = reason.as_str();
            tracing::warn!(
                project_id = %self.id, reason,
                "sending the project settings apply report failed"
            );
        }
    }
}

#[cfg(test)]
mod tests;

impl Drop for Project {
    fn drop(&mut self) {
        // A project can retain its settings source after its last route closes.
        // That handle must not keep the old project's effective text alive.
        self.settings.use_user_view();
    }
}

async fn request_project_view(
    control: &readiness::DaemonControl,
    input: &ConfigGetRequest,
) -> Result<ConfigGetReply, readiness::ControlError> {
    use readiness::ControlError;
    use tokio::time::Instant;

    // All attempts and backoff share the original settings request budget.
    let deadline = Instant::now() + CONFIG_TIMEOUT;
    tokio::time::timeout_at(deadline, async {
        let mut delays = PROJECT_GET_RETRY_BASE_MS.into_iter();
        loop {
            match control.config_request(input).await {
                Err(ControlError::Refused { code, .. })
                    if matches!(
                        code.as_str(),
                        "config_busy" | "project_registry_unavailable"
                    ) => {}
                outcome => return outcome,
            }
            // These refusals mean the get wasn't served. Each retry gets a fresh correlation.
            let Some(base_ms) = delays.next() else {
                return Err(ControlError::Timeout);
            };
            let jitter_ms = getrandom::u32().unwrap_or_default() % (base_ms / 2 + 1);
            tokio::time::sleep(Duration::from_millis(u64::from(base_ms + jitter_ms))).await;
            if Instant::now() >= deadline {
                return Err(ControlError::Timeout);
            }
        }
    })
    .await
    .unwrap_or(Err(ControlError::Timeout))
}

fn project_tier(
    schema: &Schema,
    view: &ConfigView,
) -> Result<(ConfigTier, ProjectBashSettings), &'static str> {
    // Before approvals are enabled, the daemon checks the schema but does not
    // ask AFT to review files. Check AFT's additional rules before using the view.
    let mut layers = Vec::new();
    for snapshot in &view.layers {
        let Some(bytes) = snapshot.bytes.as_deref() else {
            continue;
        };
        let layer = snapshot
            .layer
            .known_layer()
            .ok_or("invalid_settings_view")?;
        let value = review::parse_snapshot(bytes).ok_or("invalid_settings_view")?;
        if layer != subc_config::Layer::User && review::forbidden_override(&value).is_some() {
            return Err("invalid_settings_view");
        }
        layers.push(LayerValue::new(layer, value));
    }
    review::validate_harness_bounds(
        schema,
        &layers,
        &ValidationContext::new("aft", view.project_id.clone()),
    )
    .map_err(|_| "invalid_settings_view")?;
    let mut effective = view.effective.clone();
    prioritize_layers_over_harnesses(&mut effective, &view.sources);
    let project_bash = bash_settings::separate(
        &mut effective,
        &layers,
        view.status != ConfigStatus::Unstamped,
    );
    let tier =
        validate_effective(&effective, &view.sources).map_err(|_| "invalid_settings_view")?;
    Ok((tier, project_bash))
}

fn prioritize_layers_over_harnesses(
    value: &mut Value,
    sources: &std::collections::BTreeMap<String, subc_config::Layer>,
) {
    fn prune(
        value: &mut Value,
        path: &str,
        harness: &str,
        sources: &std::collections::BTreeMap<String, subc_config::Layer>,
    ) -> bool {
        if let Some(fields) = value.as_object_mut() {
            fields.retain(|key, value| {
                prune(
                    value,
                    &format!("{path}/{}", review::pointer_segment(key)),
                    harness,
                    sources,
                )
            });
            !fields.is_empty()
        } else {
            review::source(sources, path) <= review::source(sources, &format!("{harness}{path}"))
        }
    }
    if let Some(harnesses) = value.get_mut("harnesses").and_then(Value::as_object_mut) {
        harnesses.retain(|name, value| {
            prune(
                value,
                "",
                &format!("/harnesses/{}", review::pointer_segment(name)),
                sources,
            )
        });
    }
}

pub(super) async fn reload_roots(executor: &Arc<Executor>, settings: &ApprovedUser) {
    let executor = executor.clone();
    let settings = settings.clone();
    let jobs = tokio::task::spawn_blocking(move || {
        let mut jobs = Vec::new();
        for (root, ctx) in executor.actor_entries() {
            crate::config_live::reload_daemon_settings(&ctx, &settings);
            if !ctx.subc_unbound_quiesced()
                && crate::config_live::managed_index_update(&ctx, &settings).is_some()
            {
                let settings = settings.clone();
                let id = "subc-settings-indexes".to_string();
                jobs.push(executor.submit_maintenance_async(
                    root,
                    Lane::MaintenanceCommit,
                    id.clone(),
                    Box::new(move |ctx| {
                        crate::commands::configure::apply_managed_indexes(ctx, &settings);
                        Response::success(id, Value::Null)
                    }),
                ));
            }
        }
        jobs
    })
    .await
    .unwrap_or_default();
    for job in jobs {
        let _ = job.await;
    }
}

// The frame loop must remain available to resolve the daemon's response while
// bind admission is waiting on its project's first view.
pub(in crate::subc) type ProjectBind = Result<Arc<Project>, &'static str>;

#[derive(Default)]
pub(in crate::subc) struct BindWaits {
    jobs: JoinSet<(DecodedFrame, ProjectBind)>,
    routes: HashMap<RouteChannel, tokio::task::AbortHandle>,
}

impl BindWaits {
    pub(in crate::subc) fn waiting(&self) -> bool {
        !self.jobs.is_empty()
    }

    pub(in crate::subc) fn cancel(&mut self, route: RouteChannel) {
        if let Some(job) = self.routes.remove(&route) {
            job.abort();
        }
    }

    pub(in crate::subc) async fn next(&mut self) -> (DecodedFrame, ProjectBind) {
        loop {
            if let Some(outcome) = self.jobs.join_next_with_id().await {
                let id = match &outcome {
                    Ok((id, _)) => *id,
                    Err(error) => error.id(),
                };
                if let Some(route) = self
                    .routes
                    .iter()
                    .find_map(|(route, job)| (job.id() == id).then_some(*route))
                {
                    self.routes.remove(&route);
                    if let Ok((_, result)) = outcome {
                        return result;
                    }
                }
            }
            if self.jobs.is_empty() {
                std::future::pending::<()>().await;
            }
        }
    }

    pub(in crate::subc) async fn defer(
        &mut self,
        frame: DecodedFrame,
        session: &Session,
        control: &Arc<readiness::DaemonControl>,
        executor: &Arc<Executor>,
        writer: &WriterSender,
        metrics: &DispatchPathMetrics,
    ) -> Result<Option<DecodedFrame>, SubcError> {
        let incoming = &frame.frame;
        if !session.project_views
            || incoming.header.ty != FrameType::Request
            || incoming.header.channel != 0
        {
            return Ok(Some(frame));
        }
        let Ok((
            ModuleControlRequest::RouteBind {
                route_channel,
                epoch,
                scope: Some(scope),
                target: RouteTarget::ToolProvider { .. },
                ..
            },
            _,
        )) = remote_calls::decode_control(&incoming.body)
        else {
            return Ok(Some(frame));
        };
        let Some(id) = scope.project_id.as_deref() else {
            return Ok(Some(frame));
        };
        let route = route_key(route_channel, epoch);
        if self.routes.contains_key(&route) || self.jobs.len() >= WRITER_QUEUE_CAPACITY {
            send_route_bind_error(
                writer,
                incoming,
                "actor_not_ready",
                a0_egress::BIND_BUSY_MESSAGE,
                metrics,
            )
            .await?;
            return Ok(None);
        }
        let project = session.projects.slot(id, &session.user, &session.schema);
        let control = control.clone();
        let executor = executor.clone();
        let job = self.jobs.spawn(async move {
            let result = project
                .fetch(&control, &executor, true)
                .await
                .map(|_| project);
            (frame, result)
        });
        self.routes.insert(route, job);
        Ok(None)
    }
}

/// Fetches an announced project change. False means no answer arrived and the
/// change still has to be fetched.
pub(super) async fn refresh_changed(
    project: Arc<Project>,
    control: &readiness::DaemonControl,
    executor: &Arc<Executor>,
) -> bool {
    let answered = project.fetch(control, executor, false).await == Ok(Fetched::Answered);
    if !answered {
        tracing::warn!(
            project_id = %project.id,
            "project settings refresh got no answer and will be tried again"
        );
    }
    answered
}
