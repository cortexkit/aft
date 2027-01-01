//! Installed-route bookkeeping, including per-runner status key-value lifetimes.
use super::*;
use crate::subc_config::BindConfigCache;

pub(super) struct ToolIdentity {
    _secrets: secret_consent::SecretIdentityGuard,
    _usage: aft_base::spend_usage::OwnerGuard,
}

impl ToolIdentity {
    pub(super) fn enter(identity: &RouteIdentity) -> Self {
        Self {
            _secrets: secret_consent::SecretIdentityGuard::install(identity.clone()),
            _usage: aft_base::spend_usage::enter_owner(aft_base::spend_usage::Owner::from_stamp(
                identity.scope.as_ref(),
            )),
        }
    }
}

/// A new actor starts from the storage root covered by the daemon's lease.
/// An empty storage path could fall back to the default data home and split
/// the module's data when it was started with an explicit storage path.
pub(super) fn register_actor_for_bind(
    shared_app: &Arc<App>,
    executor: &Arc<Executor>,
    push_senders: &PushSenders,
    bind_root_id: &ProjectRootId,
    route_channel: u16,
    root_was_live: bool,
    storage_dir: &Path,
) -> bool {
    if executor.actor_registered(bind_root_id) {
        log::debug!(
            "subc attach: reusing actor for route {} root {}",
            route_channel,
            bind_root_id.as_path().display()
        );
        return false;
    }

    if root_was_live {
        tracing::warn!(
            path = %bind_root_id.as_path().display(),
            route_channel,
            "subc is recreating a missing actor for an active route root"
        );
    }

    let actor_ctx = Arc::new(AppContext::from_app(
        Arc::clone(shared_app),
        Config {
            storage_dir: Some(storage_dir.to_path_buf()),
            ..Config::default()
        },
    ));
    install_bash_compressor(&actor_ctx);
    actor_ctx.set_progress_sender(Some(push::progress_sender_for_root(
        push_senders.clone(),
        bind_root_id.clone(),
    )));
    let inserted = executor.register_actor(bind_root_id.clone(), actor_ctx);
    if inserted {
        log::debug!(
            "subc attach: registered actor for route {} root {}",
            route_channel,
            bind_root_id.as_path().display()
        );
    } else {
        log::debug!(
            "subc attach: actor appeared while binding route {} root {}; reusing it",
            route_channel,
            bind_root_id.as_path().display()
        );
    }
    inserted
}

pub(super) struct RouteBindCompletion {
    pub(super) expected_snapshot_id: Option<u64>,
    pub(super) applied_snapshot_id: Option<u64>,
    pub(super) route: RouteChannel,
    pub(super) identity: RouteIdentity,
    pub(super) bind_root_id: ProjectRootId,
    pub(super) bind_log: Option<bind_log::OpenedRoute>,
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
    Option<aft_base::spend_usage::ProjectStamp>,
    Option<Arc<AtomicBool>>,
    Option<crate::lsp::BoundApplicabilityRoute>,
    Option<PersistentCancelSignal>,
    Option<aft_tools::harness_display::Harness>,
    // Resolved at bind, so calls on a shared root keep their own harness settings.
    bool,
    Option<Arc<crate::config::Config>>,
);

impl RouteIdentityData {
    /// Code-mode results go to the program. Leave completion notices for the
    /// owning session's top-level reply or runner notice.
    pub(super) fn allows_inline_bg_completions(&self) -> bool {
        self.call_mode != subc_protocol::call_mode::CallMode::Codemode
    }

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
    pub fn task_identity(&self) -> crate::bash_background::TaskIdentity {
        self.0.task_identity()
    }

    /// The route for which `read`, `grep` and shell commands open saved tool
    /// outputs. The runner names a session's folder after the two values that
    /// its route was opened with, so they come from the bind and not from
    /// `harness`, which holds the label that AFT files tasks under: `runner`
    /// for `broca`, `antigravity` and others. A program that calls tools for an
    /// agent or worker runs with that one's identity and opens its outputs.
    ///
    /// `None` for callers that aren't trusted, which include other computers,
    /// and for the module that only looks at a session to show it.
    pub(super) fn saved_output_route(&self) -> Option<crate::saved_outputs::Route> {
        if !matches!(self.trust, BindTrust::FirstParty) || carrier_read_only::restricted(self) {
            return None;
        }
        let AuthenticatedPrincipal::RouteBind {
            harness,
            session_id,
            ..
        } = &self.spawn_principal
        else {
            return None;
        };
        Some(crate::saved_outputs::Route {
            harness: harness.clone(),
            session: session_id.clone(),
        })
    }

    /// Whether this route's catalog marks the tools that open saved outputs.
    ///
    /// One module can plan a run's tools and another run it. The runner
    /// compares the plan with its own catalog, so both must get the same marks:
    /// a module of this computer gets them although it couldn't open such a
    /// file itself. Without them stay callers whose own runner would save
    /// files that AFT then refuses to open.
    pub(super) fn catalog_marks_saved_outputs(&self) -> bool {
        self.saved_output_route().is_some()
            || (!carrier_read_only::restricted(self)
                && super::flow_read::bind_principal_id(&self.spawn_principal)
                    .is_some_and(|id| id.starts_with("reserved:") && id != "reserved:callosum")
                && self.scope.as_ref().is_none_or(|stamp| {
                    stamp.kind != subc_protocol::scope::ScopeKind::Federated
                        && stamp.attributes.federated.is_none()
                })
                && super::shell_scan::local_harness(&self.harness.to_string()))
    }

    pub(super) fn reply_policy(&self) -> wire::ToolResponsePolicy {
        self.into()
    }

    pub fn new(data: Arc<RouteIdentityData>) -> Self {
        Self(data, None, None, None, None, None, None, true, None)
    }

    pub(super) fn personal_config(&self, ctx: &AppContext) -> Option<Arc<crate::config::Config>> {
        self.8.clone().or_else(|| {
            let harness = self
                .personal_permissions()
                .then(|| self.harness.parse().ok())
                .flatten()?;
            Some(crate::config_live::personal_route_config(ctx, &harness))
        })
    }

    pub(super) fn for_request(mut self, executor: &Executor) -> Self {
        if self.personal_permissions() {
            self.8 = executor
                .actor_context(&self.root)
                .and_then(|ctx| self.personal_config(&ctx));
        }
        self
    }

    pub(super) fn pin_personal_config(
        &self,
        ctx: &AppContext,
    ) -> Option<aft_engine::context::ConfigPinGuard> {
        self.personal_config(ctx)
            .map(|config| ctx.pin_route_config(config))
    }

    pub(super) fn disabled_for_request(&self) -> &[String] {
        self.8
            .as_ref()
            .map_or(&self.disabled_tools, |config| &config.disabled_tools)
    }

    pub(super) fn disabled_for_reply(&self) -> Arc<Vec<String>> {
        self.8.as_ref().map_or_else(
            || self.disabled_tools.clone(),
            |config| Arc::new(config.disabled_tools.clone()),
        )
    }

    pub(super) fn with_detach_on_user_message(mut self, enabled: bool) -> Self {
        self.7 = enabled;
        self
    }

    pub(super) fn detach_on_user_message(&self) -> bool {
        self.8
            .as_ref()
            .map_or(self.7, |config| config.bash.detach_on_user_message)
    }

    pub(super) fn with_personal_permissions(mut self, enabled: bool) -> Self {
        self.5 = enabled.then(PersistentCancelSignal::new);
        self
    }

    pub(super) fn personal_permissions(&self) -> bool {
        self.5.is_some()
    }

    /// The catalog role is not the scope's lifecycle kind. A personal
    /// subagent gets the same tool rules as the chat that started it.
    pub(super) fn tool_scope_kind(&self) -> Option<subc_protocol::scope::ScopeKind> {
        self.scope.as_ref().map(|stamp| {
            if self.personal_permissions() {
                subc_protocol::scope::ScopeKind::Head
            } else {
                stamp.kind
            }
        })
    }

    pub(super) fn tool_preset<'a>(&self, preset: Option<&'a str>) -> Option<&'a str> {
        if self.personal_permissions() && preset == Some("worker") {
            Some("head")
        } else {
            preset
        }
    }

    pub(super) fn normalize_tool_preset(&self, preset: &mut Option<String>) {
        let effective = self.tool_preset(preset.as_deref());
        if effective != preset.as_deref() {
            *preset = effective.map(str::to_owned);
        }
    }

    pub(super) fn personal_route_closed(&self) -> Option<&PersistentCancelSignal> {
        self.5.as_ref()
    }

    pub(super) fn with_harness_display(
        mut self,
        display: Option<aft_tools::harness_display::Harness>,
    ) -> Self {
        self.6 = display;
        self
    }

    pub(super) fn harness_display(&self) -> Option<aft_tools::harness_display::Harness> {
        self.6
    }

    pub(super) fn with_reply_custody(mut self, enabled: bool) -> Self {
        self.3 = enabled.then(|| Arc::new(AtomicBool::new(false)));
        self
    }

    pub(super) fn inherit_reply_custody(mut self, route: &Self) -> Self {
        self.3 = route.3.clone();
        self
    }

    pub(super) fn reply_custody(&self) -> bool {
        self.3.is_some()
    }

    pub(super) fn mark_custody_route_closed(&self) {
        if let Some(closed) = &self.3 {
            closed.store(true, Ordering::Release);
        }
    }

    pub(super) fn custody_route_closed(&self) -> bool {
        self.3
            .as_ref()
            .is_some_and(|closed| closed.load(Ordering::Acquire))
            || self
                .5
                .as_ref()
                .is_some_and(PersistentCancelSignal::is_cancelled)
    }

    fn into_snapshot(self) -> Self {
        drop(self.1);
        drop(self.2);
        drop(self.4);
        Self(
            self.0, None, None, self.3, None, self.5, self.6, self.7, self.8,
        )
    }
}

impl Clone for RouteIdentity {
    fn clone(&self) -> Self {
        // Only the installed entry owns the guard. Work queued on a route
        // can keep its identity without keeping the route open.
        let mut identity = Self::new(Arc::clone(&self.0))
            .inherit_reply_custody(self)
            .with_harness_display(self.6)
            .with_detach_on_user_message(self.7);
        identity.5 = self.5.clone();
        identity.8 = self.8.clone();
        identity
    }
}

#[derive(Default)]
pub(super) struct RootChannels {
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
    pub(super) fn approved_project_settings(
        &self,
        root: &ProjectRootId,
    ) -> Option<&crate::subc_config::ApprovedUser> {
        self.projects.get(root).map(|project| &project.settings)
    }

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
                tracing::warn!(
                    path = %root.as_path().display(),
                    bound_project_id = %current.id,
                    requested_project_id = %next.id,
                    "project settings conflict with an existing route bind"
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

pub(super) fn remove_root_channel(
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
        route.tool_scope_kind(),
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
    crate::semantic_admission::with_daemon_bind_scope(route.tool_scope_kind(), || match prepared {
        Some(snapshot) => {
            crate::subc_config::with_prepared_bind_config(Arc::clone(snapshot), || {
                dispatch(request.clone(), ctx)
            })
        }
        None => dispatch(request.clone(), ctx),
    })
}

/// Start independent work only after the bind reply is out. Configure follow-up
/// work is admitted a few roots at a time, so waiting for it can delay these
/// services for minutes after a restart.
pub(super) fn start_post_ack_configure_services(executor: &Executor, root_id: &ProjectRootId) {
    if let Some(ctx) = executor.actor_context(root_id) {
        crate::config_live::start_post_ack_config_watches(&ctx);
        crate::database_open::dispatch(&ctx);
    }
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

pub(super) fn insert_route_channel_with_actor(
    routes: &mut HashMap<RouteChannel, RouteIdentity>,
    root_channels: &mut HashMap<ProjectRootId, HashSet<RouteChannel>>,
    channel: RouteChannel,
    mut identity: RouteIdentity,
    ctx: Option<&AppContext>,
) {
    identity.4 = Some(crate::lsp::track_bound_applicability_route(
        identity.root.as_path(),
    ));
    identity.2 = identity.scope.as_ref().and_then(|stamp| {
        stamp
            .project_id
            .as_deref()
            .filter(|id| !id.is_empty())
            .map(|id| aft_base::spend_usage::track_project(identity.root.as_path(), id))
    });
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::subc::test_support::{
        route_identity, route_identity_with_harness, test_ctx, test_git_family, test_root,
    };
    use aft_engine::data_layer::meaning_query::DataSemantic;

    fn meaning_route(root: &ProjectRootId, harness: &str, scope: Option<&str>) -> RouteIdentity {
        let mut route = route_identity_with_harness(
            root,
            "alfonso:head/meaning",
            BindTrust::FirstParty,
            harness,
        );
        Arc::get_mut(&mut route.0).unwrap().scope = scope.map(|kind| {
            serde_json::from_value(json!({
                "owner": {"kind":"reserved", "module_id":"prefrontal-core"},
                "ref": format!("meaning-{kind}"), "scope_epoch": 1, "kind": kind,
                "owner_authorized": true,
            }))
            .unwrap()
        });
        route
    }

    fn meaning_context(root: &ProjectRootId) -> Arc<AppContext> {
        let ctx = test_ctx();
        ctx.set_canonical_cache_root(root.as_path().to_path_buf());
        ctx.update_config(|config| {
            config.project_root = Some(root.as_path().to_path_buf());
            config.indexes.semantic = true;
            config.indexes.trigram = true;
            config.indexes.callgraph = false;
        });
        ctx
    }

    fn wait_for_meaning_vectors(ctx: &AppContext) {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let status = DataSemantic::probe(ctx);
            if matches!(&status, Some(DataSemantic::Serving(meaning)) if meaning.dimension() == Some(2))
            {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "meaning did not fill: {status:?}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn spend_usage_owner_comes_from_the_stamp_and_is_scoped_to_the_tool() {
        use aft_base::spend_usage::{self, Owner};

        let (_dir, root) = test_root("spend-usage-owner");
        let mut route = meaning_route(&root, "opencode", Some("head"));
        let scope = Arc::get_mut(&mut route.0).unwrap().scope.as_mut().unwrap();
        scope.project_id = Some("project-stamp".into());
        scope.attributes.agent_id = Some("agent-stamp".into());
        let mut routes = HashMap::new();
        let mut roots = HashMap::new();
        let key = route_key(61, 1);
        insert_route_channel(&mut routes, &mut roots, key, route);
        let snapshot = routes[&key].clone();
        {
            let _identity = ToolIdentity::enter(&snapshot);
            assert_eq!(
                spend_usage::current_owner(),
                Owner {
                    agent_id: Some("agent-stamp".into()),
                    project_id: Some("project-stamp".into()),
                }
            );
        }
        assert_eq!(spend_usage::current_owner(), Owner::default());
        assert_eq!(
            spend_usage::background_owner(Some(root.as_path())),
            Owner {
                agent_id: None,
                project_id: Some("project-stamp".into()),
            }
        );
        clear_installed_routes(&mut routes);
        assert_eq!(
            spend_usage::background_owner(Some(root.as_path())),
            Owner::default()
        );
        assert!(snapshot.scope.is_some());
    }

    #[test]
    fn meaning_hosted_heads_fill_on_bind() {
        use crate::semantic_admission::{admission, SemanticAdmission};
        use aft_engine::test_bridge::display_data::meaning::fill_with_constant_vectors_for_test;

        for harness in ["opencode2", "claude-code", "antigravity", "broca"] {
            let (_dir, root) = test_root("meaning-hosted-head");
            std::fs::write(
                root.as_path().join("lib.rs"),
                "pub fn needle() -> u32 { 1 }\n",
            )
            .unwrap();
            let ctx = meaning_context(&root);
            let _model = fill_with_constant_vectors_for_test(root.as_path(), 2);
            let mut routes = HashMap::new();
            let mut roots = HashMap::new();
            let channel = route_key(61, 1);
            insert_route_channel(
                &mut routes,
                &mut roots,
                channel,
                meaning_route(&root, harness, Some("head")),
            );
            assert_eq!(
                admission(root.as_path(), &[]),
                SemanticAdmission::InteractiveSession,
                "{harness}"
            );
            aft_engine::data_layer::runtime::root_bound(ctx.as_ref());
            wait_for_meaning_vectors(&ctx);
            remove_route_channel(&mut routes, &mut roots, channel);
        }
    }

    #[test]
    fn meaning_only_qualifying_routes_hold_the_root_open() {
        use crate::semantic_admission::{admission, SemanticAdmission::*};

        let (_dir, root) = test_root("meaning-route-lifetime");
        let ctx = test_ctx();
        let mut routes = HashMap::new();
        let mut roots = HashMap::new();
        let plugin = route_key(61, 1);
        for (harness, scope, expected) in [
            ("opencode", None, InteractiveSession),
            ("pi", None, InteractiveSession),
            ("opencode2", None, NotOpened),
            ("claude-code", None, NotOpened),
            ("antigravity", None, NotOpened),
            ("broca", None, NotOpened),
            ("opencode", Some("worker"), NotOpened),
            ("pi", Some("ephemeral"), NotOpened),
        ] {
            insert_route_channel_with_actor(
                &mut routes,
                &mut roots,
                plugin,
                meaning_route(&root, harness, scope),
                Some(&ctx),
            );
            let observed = admission(root.as_path(), &[]);
            assert_eq!(ctx.has_meaning_opener(), expected == InteractiveSession);
            remove_route_channel(&mut routes, &mut roots, plugin);
            assert!(!ctx.has_meaning_opener(), "closed {harness} {scope:?}");
            assert_eq!(observed, expected, "{harness} {scope:?}");
        }

        let first = route_key(62, 1);
        let second = route_key(63, 1);
        let worker = route_key(64, 1);
        for (channel, scope) in [(first, "head"), (second, "head"), (worker, "worker")] {
            insert_route_channel_with_actor(
                &mut routes,
                &mut roots,
                channel,
                meaning_route(&root, "broca", Some(scope)),
                Some(&ctx),
            );
        }
        let detached_snapshot = routes[&first].clone();
        remove_route_channel(&mut routes, &mut roots, first);
        assert_eq!(admission(root.as_path(), &[]), InteractiveSession);
        assert!(ctx.has_meaning_opener(), "second Head is still installed");
        remove_route_channel(&mut routes, &mut roots, second);
        assert!(
            !ctx.has_meaning_opener(),
            "a detached identity is not a live route"
        );
        assert_eq!(detached_snapshot.root, root);
        assert_eq!(
            admission(root.as_path(), &[]),
            NotOpened,
            "a worker with the same session does not hold the opener"
        );
        insert_route_channel_with_actor(
            &mut routes,
            &mut roots,
            first,
            meaning_route(&root, "broca", Some("head")),
            Some(&ctx),
        );
        assert_eq!(admission(root.as_path(), &[]), InteractiveSession);
        assert!(ctx.has_meaning_opener());
        clear_installed_routes(&mut routes);
        assert!(!ctx.has_meaning_opener());
        assert_eq!(
            admission(root.as_path(), &[]),
            NotOpened,
            "connection teardown closes the opener"
        );
    }

    #[test]
    fn meaning_opener_is_released_on_same_channel_replacement() {
        let (_left_dir, left) = test_root("meaning-route-before-replacement");
        let (_right_dir, right) = test_root("meaning-route-after-replacement");
        let left_ctx = test_ctx();
        let right_ctx = test_ctx();
        let mut routes = HashMap::new();
        let mut roots = HashMap::new();
        let channel = route_key(61, 1);
        for (root, ctx) in [(&left, &left_ctx), (&right, &right_ctx)] {
            insert_route_channel_with_actor(
                &mut routes,
                &mut roots,
                channel,
                meaning_route(root, "runner", Some("head")),
                Some(ctx),
            );
            assert!(ctx.has_meaning_opener());
        }
        assert!(
            !left_ctx.has_meaning_opener(),
            "the previous root still owns a guard"
        );
        // The closed identity can outlive the installed route.
        let closed = remove_route_channel(&mut routes, &mut roots, channel).unwrap();
        assert_eq!(closed.root, right);
        assert!(!right_ctx.has_meaning_opener());
    }

    #[test]
    fn meaning_already_bound_worker_fills_on_query_after_its_git_family_opens() {
        use crate::semantic_admission::{admission, SemanticAdmission};
        use aft_engine::test_bridge::display_data::meaning::fill_with_constant_vectors_for_test;

        let (_head_dir, head, _worker_dir, worker) = test_git_family("meaning-family");

        let ctx = meaning_context(&worker);
        let _model = fill_with_constant_vectors_for_test(worker.as_path(), 2);
        let mut routes = HashMap::new();
        let mut roots = HashMap::new();
        let worker_channel = route_key(61, 1);
        let head_channel = route_key(62, 1);
        insert_route_channel(
            &mut routes,
            &mut roots,
            worker_channel,
            meaning_route(&worker, "broca", Some("worker")),
        );
        aft_engine::data_layer::runtime::root_bound(ctx.as_ref());
        assert!(
            DataSemantic::current(ctx.as_ref()).is_none(),
            "a worker alone stays off"
        );

        insert_route_channel(
            &mut routes,
            &mut roots,
            head_channel,
            meaning_route(&head, "opencode", Some("head")),
        );
        assert_eq!(
            admission(worker.as_path(), &[]),
            SemanticAdmission::OpenedRepository
        );
        let status = DataSemantic::current(ctx.as_ref());
        assert!(
            status.is_some(),
            "the next query must refresh the cached off configuration"
        );
        wait_for_meaning_vectors(&ctx);
        remove_route_channel(&mut routes, &mut roots, head_channel);
        assert_eq!(
            admission(worker.as_path(), &[]),
            SemanticAdmission::NotOpened
        );
        assert!(
            DataSemantic::current(ctx.as_ref()).is_none(),
            "the sibling closes with the last opener"
        );
        remove_route_channel(&mut routes, &mut roots, worker_channel);
    }

    #[test]
    fn parsed_project_config_leaves_with_last_route_but_survives_replacement() {
        use crate::{harness::Harness, subc_config::PreparedBindConfig};
        let (_dir, root) = test_root("route-config-lifetime");
        let path = root.as_path().join(".cortexkit/aft.jsonc");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{}").unwrap();
        filetime::set_file_mtime(&path, filetime::FileTime::from_unix_time(1_600_000_000, 0))
            .unwrap();
        let mut routes = HashMap::new();
        let mut roots = RootChannels::default();
        let first = route_key(71, 1);
        let second = route_key(72, 1);
        let bind = |roots: &mut RootChannels| {
            PreparedBindConfig::read_cached(
                &mut roots.config,
                None,
                None,
                root.as_path(),
                root.as_path(),
                &Harness::Opencode,
            )
            .unwrap();
        };
        bind(&mut roots);
        for route in [first, second] {
            insert_route_channel(
                &mut routes,
                &mut roots.channels,
                route,
                route_identity(&root, "config-lifetime"),
            );
        }
        remove_route_channel(&mut routes, &mut roots.channels, first);
        assert!(!roots.release_if_unbound(&root, &HashMap::new(), None));
        bind(&mut roots);
        remove_route_channel(&mut routes, &mut roots.channels, second);
        assert!(!roots.release_if_unbound(&root, &HashMap::new(), Some(&root)));
        bind(&mut roots);
        assert_eq!(roots.config.file_parses(), 1);
        assert!(roots.release_if_unbound(&root, &HashMap::new(), None));
        bind(&mut roots);
        assert_eq!(roots.config.file_parses(), 2);
    }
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
    live_roots: &mut HashMap<ProjectRootId, RootMeta>,
    pending_binds: &mut HashMap<RouteChannel, PendingBind>,
    installed_route_epochs: &mut HashMap<u16, u32>,
    executor: &Arc<Executor>,
    shutdown: &Arc<Notify>,
    metrics: &Arc<DispatchPathMetrics>,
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
            route,
            mut identity,
            ..
        } => {
            a0.retire(route);
            if installed_route_epochs.get(&route.channel) == Some(&route.epoch) {
                if let Some(log) = identity.bind_log.take() {
                    log.record(route, identity.folder.as_deref(), true);
                }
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
        live_roots,
        pending_binds,
        installed_route_epochs,
        executor,
        shutdown,
        metrics,
        delivery,
    )
    .await
}
