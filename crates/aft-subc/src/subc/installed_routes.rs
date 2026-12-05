//! Installed-route bookkeeping, including per-runner status key-value lifetimes.
use super::*;
use crate::subc_config::BindConfigCache;

pub(super) struct RouteBindCompletion {
    pub(super) expected_snapshot_id: Option<u64>,
    pub(super) applied_snapshot_id: Option<u64>,
    pub(super) route: RouteChannel,
    pub(super) identity: RouteIdentity,
    pub(super) bind_root_id: ProjectRootId,
    pub(super) inserted_new_actor: bool,
    pub(super) configure_response: Response,
    pub(super) diagnostics_on_edit: bool,
    pub(super) gh_shim_enabled: bool,
    pub(super) ver: u8,
    pub(super) corr: u64,
    pub(super) flags: Flags,
}

#[derive(Debug)]
pub struct RouteIdentity(
    pub Arc<RouteIdentityData>,
    Option<aft_engine::context::MeaningOpenerGuard>,
);

impl RouteIdentityData {
    pub(super) fn task_identity(&self) -> crate::bash_background::TaskIdentity {
        if let Some(identity) = self
            .run_owner
            .as_ref()
            .and_then(|owner| owner.task_identity.as_ref())
        {
            return identity.clone();
        }
        let principal = match &self.spawn_principal {
            AuthenticatedPrincipal::RouteBind { principal_id, .. } => principal_id.clone(),
            AuthenticatedPrincipal::FirstParty => None,
        };
        crate::bash_background::TaskIdentity {
            principal,
            harness: self
                .harness
                .parse::<crate::harness::Harness>()
                .map(|harness| harness.wire_label())
                .unwrap_or_else(|_| self.harness.clone()),
            session: self.session.clone(),
        }
    }
}

impl RouteIdentity {
    pub(super) fn task_identity(&self) -> crate::bash_background::TaskIdentity {
        self.0.task_identity()
    }

    pub(super) fn reply_policy(&self) -> wire::ToolResponsePolicy {
        self.into()
    }

    pub fn new(data: Arc<RouteIdentityData>) -> Self {
        Self(data, None)
    }

    fn into_snapshot(self) -> Self {
        drop(self.1);
        Self::new(self.0)
    }
}

impl Clone for RouteIdentity {
    fn clone(&self) -> Self {
        // Only the installed entry owns the guard. Work queued on a route
        // can keep its identity without keeping the route open.
        Self::new(Arc::clone(&self.0))
    }
}

#[derive(Default)]
pub struct RootChannels {
    pub(super) channels: HashMap<ProjectRootId, HashSet<RouteChannel>>,
    pub(super) config: BindConfigCache,
    projects: HashMap<ProjectRootId, Arc<settings::Project>>,
}

impl std::ops::Deref for RootChannels {
    type Target = HashMap<ProjectRootId, HashSet<RouteChannel>>;

    fn deref(&self) -> &Self::Target {
        &self.channels
    }
}

impl RootChannels {
    pub(super) fn select_project(
        &self,
        root: &ProjectRootId,
        incoming: Option<Arc<settings::Project>>,
    ) -> Result<Option<Arc<settings::Project>>, &'static str> {
        let current = self.projects.get(root);
        match (current, incoming.as_ref()) {
            (Some(current), Some(next))
                if current.registered() && next.registered() && current.id != next.id =>
            {
                log::warn!(
                    "project settings conflict for {}: bound to {}, requested {}",
                    root.as_path().display(),
                    current.id,
                    next.id
                );
                Err("configure failed during route bind")
            }
            (_, Some(next)) if next.registered() => Ok(incoming),
            (Some(current), _) => Ok(Some(current.clone())),
            _ => Ok(incoming),
        }
    }

    pub(super) fn remember_project(
        &mut self,
        root: &ProjectRootId,
        project: Arc<settings::Project>,
    ) {
        if self.contains_key(root)
            && project.registered()
            && !self
                .projects
                .get(root)
                .is_some_and(|current| current.registered())
        {
            log::info!(
                "project settings upgraded for {}: project {}",
                root.as_path().display(),
                project.id
            );
        }
        self.projects.insert(root.clone(), project);
    }

    pub(super) fn clear(&mut self) {
        *self = Self::default();
    }

    pub(super) fn remove(&mut self, root: &ProjectRootId) {
        self.channels.remove(root);
        self.config.release_project(root.as_path());
        self.projects.remove(root);
    }

    pub(super) fn release_if_unbound(
        &mut self,
        root: &ProjectRootId,
        pending_binds: &HashMap<RouteChannel, PendingBind>,
        replacement_root: Option<&ProjectRootId>,
    ) -> bool {
        let has_pending_bind = pending_binds
            .values()
            .any(|bind| &bind.bind_root_id == root);
        if should_quiesce_removed_root(root, self, has_pending_bind, replacement_root) {
            self.remove(root);
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
impl From<HashMap<ProjectRootId, HashSet<RouteChannel>>> for RootChannels {
    fn from(channels: HashMap<ProjectRootId, HashSet<RouteChannel>>) -> Self {
        Self {
            channels,
            ..Self::default()
        }
    }
}

pub fn remove_root_channel(
    root_channels: &mut HashMap<ProjectRootId, HashSet<RouteChannel>>,
    root: &ProjectRootId,
    channel: RouteChannel,
) {
    if let Some(channels) = root_channels.get_mut(root) {
        channels.remove(&channel);
        if channels.is_empty() {
            root_channels.remove(root);
        }
    }
}

pub(super) fn status_unbound(route: &RouteIdentity) {
    crate::late_result_bus::status::route_unbound(Arc::as_ptr(&route.0) as usize, &route.session);
}

fn opens_meaning_root(route: &RouteIdentity) -> bool {
    crate::semantic_admission::opens_root(
        route.harness.parse().ok().as_ref(),
        route.scope.as_ref().map(|stamp| stamp.kind),
    )
}

fn release_semantic_opener_if_unrouted(
    routes: &HashMap<RouteChannel, RouteIdentity>,
    identity: &RouteIdentity,
) {
    if opens_meaning_root(identity)
        && !routes.values().any(|route| {
            route.root == identity.root
                && route.session == identity.session
                && opens_meaning_root(route)
        })
    {
        crate::semantic_admission::note_closed(&identity.session, identity.root.as_path());
    }
}

pub fn clear_installed_routes(routes: &mut HashMap<RouteChannel, RouteIdentity>) {
    for (_, route) in routes.drain() {
        status_unbound(&route);
        runner_notices::route_unbound(&route);
        if opens_meaning_root(&route) {
            crate::semantic_admission::note_closed(&route.session, route.root.as_path());
        }
    }
}

pub(super) fn configure_for_bind(
    dispatch: DispatchFn,
    request: &RawRequest,
    ctx: &AppContext,
    route: &RouteIdentity,
    prepared: Option<&Arc<crate::subc_config::PreparedBindConfig>>,
) -> Response {
    crate::semantic_admission::with_daemon_bind_scope(
        route.scope.as_ref().map(|stamp| stamp.kind),
        || match prepared {
            Some(snapshot) => {
                crate::subc_config::with_prepared_bind_config(Arc::clone(snapshot), || {
                    dispatch(request.clone(), ctx)
                })
            }
            None => dispatch(request.clone(), ctx),
        },
    )
}

pub fn remove_route_channel(
    routes: &mut HashMap<RouteChannel, RouteIdentity>,
    root_channels: &mut HashMap<ProjectRootId, HashSet<RouteChannel>>,
    channel: RouteChannel,
) -> Option<RouteIdentity> {
    let removed = routes.remove(&channel).map(RouteIdentity::into_snapshot);
    if let Some(identity) = &removed {
        status_unbound(identity);
        runner_notices::route_unbound(identity);
        remove_root_channel(root_channels, &identity.root, channel);
        release_semantic_opener_if_unrouted(routes, identity);
    }
    removed
}

pub fn insert_route_channel_with_actor(
    routes: &mut HashMap<RouteChannel, RouteIdentity>,
    root_channels: &mut HashMap<ProjectRootId, HashSet<RouteChannel>>,
    channel: RouteChannel,
    mut identity: RouteIdentity,
    ctx: Option<&AppContext>,
) {
    if opens_meaning_root(&identity) {
        crate::semantic_admission::note_opened(&identity.session, identity.root.as_path());
        identity.1 = ctx.map(AppContext::track_meaning_opener);
    }
    crate::late_result_bus::status::route_bound(
        Arc::as_ptr(&identity.0) as usize,
        &identity.session,
    );
    let root = identity.root.clone();
    if let Some(previous) = routes
        .insert(channel, identity)
        .map(RouteIdentity::into_snapshot)
    {
        status_unbound(&previous);
        runner_notices::route_unbound(&previous);
        remove_root_channel(root_channels, &previous.root, channel);
        release_semantic_opener_if_unrouted(routes, &previous);
    }
    root_channels.entry(root).or_default().insert(channel);
}

#[cfg(any(test, feature = "test-hooks"))]
pub fn insert_route_channel(
    routes: &mut HashMap<RouteChannel, RouteIdentity>,
    root_channels: &mut HashMap<ProjectRootId, HashSet<RouteChannel>>,
    channel: RouteChannel,
    identity: RouteIdentity,
) {
    insert_route_channel_with_actor(routes, root_channels, channel, identity, None);
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn process_route_bind_completion(
    writer_tx: &WriterSender,
    completion: ControlCompletion,
    a0: &A0Egress,
    on_management_install: impl FnOnce(&ManagementIdentity),
    management_routes: &mut HashMap<RouteChannel, ManagementIdentity>,
    routes: &mut HashMap<RouteChannel, RouteIdentity>,
    root_channels: &mut RootChannels,
    session_identity: &mut SessionIdentities,
    push_buffer: &mut PushBuffer,
    live_roots: &mut HashMap<ProjectRootId, RootMeta>,
    pending_binds: &mut HashMap<RouteChannel, PendingBind>,
    installed_route_epochs: &mut HashMap<u16, u32>,
    executor: &Arc<Executor>,
    shutdown: &Arc<Notify>,
    metrics: &Arc<DispatchPathMetrics>,
    lifecycle_probe: Option<&SubcTestLifecycleProbe>,
    delivery: &Arc<RouteDeliverySessions>,
) -> Result<(), SubcError> {
    decrement_counted_channel(&metrics.control_completion_queued);
    let (completion, ack_written) = match completion {
        ControlCompletion::ConfigureReady(completion) => (completion, false),
        ControlCompletion::AckWritten(completion) => (completion, true),
        ControlCompletion::AckCancelled(completion) => match *completion {
            ControlCompletion::AckWritten(completion) => (completion, false),
            ControlCompletion::ManagementAckWritten { route, .. } => {
                a0.retire(route);
                remove_installed_route(installed_route_epochs, route);
                return Ok(());
            }
            ControlCompletion::BindRetracted { route, .. } => {
                a0.retire(route);
                remove_installed_route(installed_route_epochs, route);
                return Ok(());
            }
            _ => return Err(SubcError::WriterClosed),
        },
        ControlCompletion::ManagementAckWritten {
            route, identity, ..
        } => {
            a0.retire(route);
            if installed_route_epochs.get(&route.channel) == Some(&route.epoch) {
                on_management_install(&identity);
                management_routes.insert(route, identity);
            }
            return Ok(());
        }
        ControlCompletion::WriteFailed => return Err(SubcError::WriterClosed),
        ControlCompletion::BindRetracted { route, .. } => {
            a0.retire(route);
            remove_installed_route(installed_route_epochs, route);
            return Ok(());
        }
    };
    handle_route_bind_completion(
        writer_tx,
        completion,
        ack_written,
        a0,
        routes,
        root_channels,
        session_identity,
        push_buffer,
        live_roots,
        pending_binds,
        installed_route_epochs,
        executor,
        shutdown,
        metrics,
        lifecycle_probe,
        delivery,
    )
    .await
}
