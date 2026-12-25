//! Index holds are not route bindings. Only the frame loop applies registry
//! answers, and it joins them to routes that are still installed at that time.
use super::*;
use crate::agent_data::transport::{EntorhinalRegistry, ModuleTransport};
use aft_base::dir_identity::{dir_identity, DirIdentity};
use cortexkit_project_identity::{EnumerateReply, ResolveReply, RootIdentity};
use std::future::Future;
use subc_protocol::scope::{ScopeKind, ScopeStamp};
use tokio::task::JoinSet;

#[cfg(unix)]
pub(super) mod runon;

const CHECK_INTERVAL: Duration = Duration::from_secs(60);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// How long an approval counts for reads without an answer from the registry.
/// The person can have withdrawn it there in the meantime.
const MAX_FAILED_CHECKS: u32 = 3;
const MAX_ANSWER_AGE: Duration = Duration::from_secs(5 * 60);

#[derive(Clone, PartialEq, Eq)]
struct Version {
    incarnation: String,
    generation: i64,
}

impl Version {
    fn covers(&self, other: &Self) -> bool {
        self.incarnation == other.incarnation && self.generation >= other.generation
    }
}

#[derive(Clone)]
struct Snapshot {
    version: Version,
    roots: HashMap<ProjectRootId, DirIdentity>,
    missing_file_ids: HashSet<PathBuf>,
}

enum Change {
    /// The registry didn't answer whether anything changed.
    Unanswered,
    Unchanged,
    Replace(Option<Snapshot>),
    Prune(Vec<(ProjectRootId, DirIdentity)>),
}

pub(super) fn project_id(stamp: &ScopeStamp) -> Option<&str> {
    (stamp.kind == ScopeKind::Head)
        .then_some(stamp.project_id.as_deref())
        .flatten()
        .filter(|id| !id.is_empty())
}

fn approved_paths(
    reply: &EnumerateReply,
    project_id: &str,
    home: Option<&Path>,
    account_home: Option<&Path>,
) -> (HashMap<ProjectRootId, DirIdentity>, HashSet<PathBuf>) {
    let mut missing_file_ids = HashSet::new();
    let roots = reply
        .projects
        .iter()
        .filter(|project| project.project_id == project_id)
        .flat_map(|project| project.root_records.iter().flatten())
        .filter(|record| {
            record.approval.state == cortexkit_project_identity::ApprovalState::Approved
                && record.identity == RootIdentity::Bound
        })
        .filter_map(|record| {
            let path = Path::new(&record.root);
            let Some(file_id) = record.file_id.as_deref() else {
                missing_file_ids.insert(crate::path_identity::normalize_path(path));
                return None;
            };
            let root = ProjectRootId::from_path(path).ok()?;
            let canonical = root.as_path();
            // The approved record names a canonical directory, not a symlink
            // that can be redirected to an unapproved checkout.
            if !path.is_absolute()
                || crate::path_identity::normalize_path(path) != canonical
                || !canonical.is_dir()
                || home == Some(canonical)
                || aft_base::git_root_resolution::project_root_is_too_broad(
                    canonical,
                    false,
                    account_home,
                )
            {
                return None;
            }
            let identity @ (volume, index) = dir_identity(canonical)?;
            let platform = if cfg!(windows) { "windows" } else { "unix" };
            (file_id == format!("{platform}:{volume}:{index}")).then_some((root, identity))
        })
        .collect();
    (roots, missing_file_ids)
}

fn verify_paths(
    reply: &EnumerateReply,
    project: &str,
) -> (HashMap<ProjectRootId, DirIdentity>, HashSet<PathBuf>) {
    let home = aft_base::environment::non_empty_os_var("HOME")
        .or_else(|| aft_base::environment::non_empty_os_var("USERPROFILE"))
        .and_then(|path| ProjectRootId::from_path(Path::new(&path)).ok());
    let account_home = aft_base::production_storage::resolve_account_home_dir();
    approved_paths(
        reply,
        project,
        home.as_ref().map(ProjectRootId::as_path),
        account_home.as_deref(),
    )
}

impl Snapshot {
    fn recheck(self) -> Change {
        // A checkout can be replaced without a write to the registry.
        Change::Prune(
            self.roots
                .into_iter()
                .filter(|(root, expected)| dir_identity(root.as_path()) != Some(*expected))
                .collect(),
        )
    }
}

async fn refresh(
    project: &str,
    cached: Option<&Snapshot>,
    resolve: impl Future<Output = Result<ResolveReply, String>>,
    enumerate: impl Future<Output = Result<EnumerateReply, String>>,
) -> Change {
    let Ok(reply) = resolve.await else {
        return Change::Unanswered;
    };
    let observed = Version {
        generation: reply.generation,
        incarnation: reply.incarnation,
    };
    if cached.is_some_and(|snapshot| {
        snapshot.missing_file_ids.is_empty() && snapshot.version.covers(&observed)
    }) {
        return Change::Unchanged;
    }
    let Ok(reply) = enumerate.await else {
        return Change::Replace(None);
    };
    let version = Version {
        generation: reply.generation,
        incarnation: reply.incarnation.clone(),
    };
    if !version.covers(&observed) {
        return Change::Replace(None);
    }
    let project = project.to_owned();
    let result = tokio::task::spawn_blocking(move || verify_paths(&reply, &project)).await;
    Change::Replace(result.ok().map(|(mut roots, mut missing_file_ids)| {
        for root in roots.keys() {
            missing_file_ids.remove(root.as_path());
        }
        if let Some(previous) = cached {
            // A failed registry stat is not a revocation. Keep the last
            // verified identity for existing holders until enumeration can retry.
            roots.extend(previous.roots.iter().filter_map(|(root, identity)| {
                missing_file_ids
                    .contains(root.as_path())
                    .then(|| (root.clone(), *identity))
            }));
        }
        Snapshot {
            version,
            roots,
            missing_file_ids,
        }
    }))
}

#[derive(Default)]
struct Project {
    snapshot: Option<Snapshot>,
    routes: HashSet<RouteChannel>,
    next_check: Option<Instant>,
    checking: bool,
    failed_checks: u32,
    last_answer: Option<Instant>,
}

impl Project {
    /// Take in the result of a check. `answered` tells whether the registry
    /// took part in it: a folder on disk is checked without the registry too.
    fn settle(&mut self, answered: bool, change: Change, now: Instant) {
        self.checking = false;
        if answered {
            self.failed_checks = 0;
            self.last_answer = Some(now);
        } else {
            self.failed_checks = self.failed_checks.saturating_add(1);
        }
        match change {
            Change::Replace(snapshot) => self.snapshot = snapshot,
            Change::Prune(stale) => {
                if let Some(snapshot) = &mut self.snapshot {
                    for (root, expected) in stale {
                        if snapshot.roots.get(&root) == Some(&expected) {
                            snapshot.roots.remove(&root);
                        }
                    }
                }
            }
            Change::Unchanged | Change::Unanswered => {}
        }
    }

    /// Whether the approvals are recent enough for reads. The indexes don't
    /// depend on it, so a short outage doesn't cost a rebuild.
    fn opens_reads(&self, now: Instant) -> bool {
        self.failed_checks < MAX_FAILED_CHECKS
            && self
                .last_answer
                .is_none_or(|at| now.saturating_duration_since(at) < MAX_ANSWER_AGE)
    }
}

#[derive(Default)]
pub(super) struct Projects {
    projects: HashMap<String, Project>,
    reads: JoinSet<(String, bool, Change)>,
    binds: JoinSet<(ProjectRootId, u64, Response)>,
    next_bind: u64,
}

pub(super) type Holds = HashMap<ProjectRootId, Hold>;

#[derive(Clone)]
pub(super) struct Hold {
    identity: DirIdentity,
    channels: HashSet<RouteChannel>,
}

#[derive(Debug)]
pub(super) struct RouteHold {
    origin: ProjectRootId,
    _spend_stamp: Option<aft_base::spend_usage::ProjectStamp>,
}

impl RouteHold {
    fn new(root: &ProjectRootId, route: &RouteIdentity) -> Self {
        Self {
            origin: route.root.clone(),
            // Count each route separately: the folder may be held by more than one project.
            _spend_stamp: route
                .scope
                .as_ref()
                .and_then(project_id)
                .map(|id| aft_base::spend_usage::track_project(root.as_path(), id)),
        }
    }
}

#[derive(Debug)]
pub(super) struct Bind {
    id: u64,
    cancellation: JobCancellation,
    revoked: bool,
}

impl Bind {
    pub(super) fn revoke(&mut self, root: &ProjectRootId, executor: &Executor) {
        if !self.revoked {
            self.revoked = true;
            executor.cancel_job(root, &self.cancellation);
        }
    }
}

const INDEX_SESSION: &str = "aft-project-folder-index";

pub(super) struct Runtime<'a> {
    pub(super) app: &'a Arc<App>,
    pub(super) executor: &'a Arc<Executor>,
    pub(super) dispatch: DispatchFn,
    pub(super) push: &'a PushSenders,
    pub(super) standing: &'a Arc<standing::StandingActor>,
    pub(super) storage: &'a Path,
    pub(super) user_config: Option<&'a Path>,
    pub(super) settings: Option<&'a settings::Session>,
}

#[derive(Debug)]
pub(super) struct MeaningHold {
    root: ProjectRootId,
    _guard: aft_engine::context::MeaningOpenerGuard,
    ctx: std::sync::Weak<AppContext>,
}

impl MeaningHold {
    fn new(root: &ProjectRootId, ctx: &Arc<AppContext>) -> Self {
        crate::semantic_admission::note_opened(INDEX_SESSION, root.as_path());
        ctx.set_project_folder_index_held(true);
        Self {
            root: root.clone(),
            _guard: ctx.track_meaning_opener(),
            ctx: Arc::downgrade(ctx),
        }
    }
}

impl Drop for MeaningHold {
    fn drop(&mut self) {
        crate::semantic_admission::note_closed(INDEX_SESSION, self.root.as_path());
        if let Some(ctx) = self.ctx.upgrade() {
            ctx.set_project_folder_index_held(false);
        }
    }
}

pub(super) fn remove_route_hold(
    channel: RouteChannel,
    live_roots: &mut HashMap<ProjectRootId, RootMeta>,
    root_channels: &mut RootChannels,
    pending: &HashMap<RouteChannel, PendingBind>,
    executor: &Arc<Executor>,
) {
    for (root, meta) in live_roots {
        if let Some(origin) = meta.project_holds.remove(&channel).map(|hold| hold.origin) {
            evict_origin_search(executor, &origin);
            if meta.project_holds.is_empty() {
                release(root, meta, root_channels, pending, executor);
            } else if meta.project_owner == Some(channel) {
                replace_owner(root, meta, executor);
            }
        }
    }
}

fn evict_origin_search(executor: &Executor, origin: &ProjectRootId) {
    if let Some(ctx) = executor.actor_context(origin) {
        ctx.mark_external_searches_for_eviction();
    }
}

fn replace_owner(root: &ProjectRootId, meta: &mut RootMeta, executor: &Executor) {
    meta.project_owner = None;
    meta.project_retry_at = Some(Instant::now());
    if let Some(bind) = &mut meta.project_bind {
        bind.revoke(root, executor);
    }
}

pub(super) fn reclaim_deleted_root(
    root: &ProjectRootId,
    meta: &mut RootMeta,
    pending: &HashMap<RouteChannel, PendingBind>,
    executor: &Arc<Executor>,
) {
    if (meta.goodbye_quiesce_at.is_some() || !meta.project_holds.is_empty())
        && !root_quiesce::has_live_route_bind(root, pending)
    {
        for hold in meta.project_holds.values() {
            evict_origin_search(executor, &hold.origin);
        }
        meta.project_holds.clear();
        meta.project_owner = None;
        meta.project_retry_at = None;
        root_quiesce::quiesce_root(
            root,
            meta,
            executor,
            QuiescedLsp::ReapInBackground,
            "root_reclaim",
        );
    }
}

fn release(
    root: &ProjectRootId,
    meta: &mut RootMeta,
    root_channels: &mut RootChannels,
    pending: &HashMap<RouteChannel, PendingBind>,
    executor: &Arc<Executor>,
) {
    meta.project_owner = None;
    meta.project_retry_at = None;
    if !root_channels.contains_key(root) && !root_quiesce::has_live_route_bind(root, pending) {
        root_channels.remove(root);
        meta.note_activity();
        root_quiesce::quiesce_root(
            root,
            meta,
            executor,
            QuiescedLsp::ReapInBackground,
            "project_folder_unheld",
        );
    } else {
        meta.project_meaning = None;
        if let Some(bind) = &mut meta.project_bind {
            bind.revoke(root, executor);
        }
    }
}

impl Projects {
    fn record_approved_folders(
        &self,
        routes: &HashMap<RouteChannel, RouteIdentity>,
        readers: &mut aft_engine::context::external_checkouts::ProjectFolderReaders,
        now: Instant,
    ) {
        for route in routes
            .values()
            .filter(|route| route.trust == BindTrust::FirstParty)
        {
            let Some(snapshot) = route
                .scope
                .as_ref()
                .and_then(project_id)
                .and_then(|id| self.projects.get(id))
                .filter(|project| project.opens_reads(now))
                .and_then(|project| project.snapshot.as_ref())
            else {
                continue;
            };
            // Index holds coalesce overlapping folders, but workspace discovery
            // needs each verified boundary, including folders without a separate index.
            for (root, &identity) in &snapshot.roots {
                let root = root.as_path();
                if !snapshot.missing_file_ids.contains(root) {
                    readers.record_approved(route.root.as_path(), &route.session, root, identity);
                }
            }
        }
    }

    pub(super) fn forget(&mut self, root: &ProjectRootId) {
        for project in self.projects.values_mut() {
            if let Some(snapshot) = &mut project.snapshot {
                snapshot.roots.remove(root);
            }
        }
    }

    pub(super) fn reconcile(
        &mut self,
        runtime: Runtime<'_>,
        mut holds: Holds,
        routes: &HashMap<RouteChannel, RouteIdentity>,
        live_roots: &mut HashMap<ProjectRootId, RootMeta>,
        root_channels: &mut RootChannels,
        pending: &HashMap<RouteChannel, PendingBind>,
    ) {
        holds.retain(|_, hold| {
            hold.channels.retain(|channel| routes.contains_key(channel));
            !hold.channels.is_empty()
        });
        let owner_of = |hold: &Hold| {
            hold.channels
                .iter()
                .copied()
                .min_by_key(|channel| (&routes[channel].session, channel.channel, channel.epoch))
        };
        let executor = runtime.executor;
        for (root, meta) in live_roots.iter_mut() {
            let next = holds.get(root);
            let had_holds = !meta.project_holds.is_empty();
            meta.project_holds.retain(|channel, hold| {
                let keep = next.is_some_and(|next| next.channels.contains(channel));
                if !keep {
                    evict_origin_search(executor, &hold.origin);
                }
                keep
            });
            if had_holds && next.is_none() {
                release(root, meta, root_channels, pending, executor);
            } else if meta
                .project_owner
                .is_some_and(|owner| next.and_then(owner_of) != Some(owner))
            {
                replace_owner(root, meta, executor);
            }
        }

        while let Some(join) = self.binds.try_join_next() {
            let Ok((root, id, response)) = join else {
                continue;
            };
            let Some(meta) = live_roots.get_mut(&root) else {
                continue;
            };
            if !meta.project_bind.as_ref().is_some_and(|bind| bind.id == id) {
                continue;
            }
            let bind = meta
                .project_bind
                .take()
                .expect("completion matched the active job");
            // A new hold can arrive after this configure lost its own hold.
            // Only a new configure may let its actor start indexing again.
            if bind.revoked || meta.project_holds.is_empty() {
                if meta.unbound_quiesced && !root_quiesce::has_live_route_bind(&root, pending) {
                    root_quiesce::quiesce_unbound_root(&root, live_roots, executor);
                }
                continue;
            }
            if !response.success {
                meta.project_retry_at = Some(Instant::now() + CHECK_INTERVAL);
                log::debug!(
                    "project folder configure did not finish for {}: {}",
                    root.as_path().display(),
                    response.data
                );
                continue;
            }
            meta.project_retry_at = None;
            if let Some(ctx) = executor.actor_context(&root) {
                let restore = ctx.subc_unbound_quiesced() || meta.idle_artifacts_evicted;
                ctx.mark_subc_bound();
                meta.reactivate_bound();
                if restore {
                    crate::commands::configure::fence_subc_watcher_gap(&ctx);
                }
                if ctx.watcher_gap_pending() {
                    crate::commands::configure::restore_subc_watcher(ctx.clone());
                }
                if crate::commands::configure::ignore_rules_load_pending(&ctx) {
                    submit_ignore_rule_load(executor, &root);
                }
                start_post_ack_configure_services(executor, &root);
                queue_post_bind_configure_and_completion_maintenance(&root, live_roots);
            }
        }

        let mut readers = aft_engine::context::external_checkouts::ProjectFolderReaders::default();
        self.record_approved_folders(routes, &mut readers, Instant::now());
        for (root, hold) in holds.drain() {
            let meta = live_roots.entry(root.clone()).or_insert_with(|| {
                let mut meta = RootMeta::new(Instant::now());
                // Configure must finish before the root can drain maintenance.
                meta.unbound_quiesced = true;
                meta
            });
            if meta.consecutive_missing_sweeps >= 2 {
                continue;
            }
            let owner = owner_of(&hold).expect("retained hold has a route");
            meta.project_owner = Some(owner);
            let owner = &routes[&owner];
            for channel in hold.channels {
                meta.project_holds
                    .entry(channel)
                    .or_insert_with(|| RouteHold::new(&root, &routes[&channel]));
            }
            if !executor.actor_registered(&root) {
                register_actor_for_bind(
                    runtime.app,
                    executor,
                    runtime.push,
                    &root,
                    0,
                    false,
                    runtime.storage,
                );
            }
            let Some(ctx) = executor.actor_context(&root) else {
                continue;
            };
            if meta.project_meaning.is_none() {
                meta.project_meaning = Some(MeaningHold::new(&root, &ctx));
            }
            meta.goodbye_quiesce_at = None;

            if (meta.unbound_quiesced || meta.project_retry_at.is_some())
                && !root_channels.contains_key(&root)
                && meta.project_bind.is_none()
                && !root_quiesce::has_live_route_bind(&root, pending)
                && meta.project_retry_at.is_none_or(|at| Instant::now() >= at)
            {
                let approved = root_channels
                    .approved_project_settings(&owner.root)
                    .or_else(|| runtime.settings.map(settings::Session::user))
                    .cloned();
                self.configure(&runtime, &root, hold.identity, owner, meta, approved);
            }
            if !meta.unbound_quiesced
                && (meta.project_retry_at.is_none() || root_channels.contains_key(&root))
            {
                for channel in meta.project_holds.keys() {
                    if let Some(route) = routes.get(channel) {
                        readers.record(
                            route.root.as_path(),
                            &route.session,
                            root.as_path(),
                            &ctx,
                            route
                                .scope
                                .as_ref()
                                .and_then(|stamp| stamp.attributes.agent_id.as_deref()),
                        );
                    }
                }
            }
        }
        runtime.app.publish_project_folder_readers(readers);
    }

    fn configure(
        &mut self,
        runtime: &Runtime<'_>,
        root: &ProjectRootId,
        identity: DirIdentity,
        owner: &RouteIdentity,
        meta: &mut RootMeta,
        approved: Option<crate::subc_config::ApprovedUser>,
    ) {
        self.next_bind += 1;
        let id = self.next_bind;
        let request_id = format!("subc-bind-project-folder-{id}");
        let response_id = request_id.clone();
        let user_path = runtime.user_config.map(Path::to_path_buf);
        let dispatch = runtime.dispatch;
        let standing = Arc::clone(runtime.standing);
        let harness = owner.harness.clone();
        let target = root.clone();
        let (rx, cancel) = runtime.executor.submit_bind_cancellable_async(
            root.clone(), request_id.clone(), Arc::new(move |ctx| {
                let error = |message: String| Response::error(&response_id, "config_divergence", message);
                if ProjectRootId::from_path(target.as_path()).as_ref().ok() != Some(&target)
                    || dir_identity(target.as_path()) != Some(identity)
                {
                    return error("project folder no longer names the approved directory".into());
                }
                let Ok(parsed) = harness.parse::<crate::harness::Harness>() else {
                    return error("invalid project folder harness".to_owned());
                };
                let prepared = match crate::subc_config::PreparedBindConfig::read_with_approved(
                    user_path.as_deref(), approved.as_ref(), target.as_path(), &parsed,
                ) {
                    Ok(prepared) => prepared,
                    Err(cause) => return error(cause.to_string()),
                };
                let request = match serde_json::from_value::<RawRequest>(json!({
                    "id": response_id, "command": "configure", "project_root": target.as_path(),
                    "harness": harness, "session_id": INDEX_SESSION,
                    "config": prepared.tiers().iter().map(|t| json!({"tier": t.tier, "source": t.source, "doc": t.doc})).collect::<Vec<_>>(),
                })) {
                    Ok(request) => request,
                    Err(cause) => return error(cause.to_string()),
                };
                crate::root_identity::key::bind_git::foreground(|| {
                    let response = crate::semantic_admission::with_daemon_bind_scope(Some(ScopeKind::Head), || {
                        crate::subc_config::with_prepared_bind_config(prepared, || dispatch(request, ctx))
                    });
                    if response.success {
                        standing.begin_session_bind(ctx);
                    }
                    response
                })
            }),
        );
        meta.project_bind = Some(Bind {
            id,
            cancellation: cancel,
            revoked: false,
        });
        let root = root.clone();
        self.binds
            .spawn(async move { (root, id, await_executor_response(rx, request_id).await) });
    }

    pub(super) fn observe(
        &mut self,
        routes: &HashMap<RouteChannel, RouteIdentity>,
        live_roots: &HashMap<ProjectRootId, RootMeta>,
        connection: &Path,
    ) -> Holds {
        let mut current = HashMap::<&str, Vec<_>>::new();
        for (channel, identity) in routes {
            if let Some(id) = identity.scope.as_ref().and_then(project_id) {
                current.entry(id).or_default().push((*channel, identity));
            }
        }
        self.projects
            .retain(|id, project| current.contains_key(id.as_str()) || project.checking);
        while let Some(join) = self.reads.try_join_next() {
            if let Ok((id, answered, change)) = join {
                if let Some(project) = self.projects.get_mut(&id) {
                    project.settle(answered, change, Instant::now());
                }
            }
        }

        let now = Instant::now();
        let mut holds = Holds::new();
        for (id, routes) in current {
            let project = self.projects.entry(id.to_owned()).or_default();
            let has_new_bind = routes
                .iter()
                .any(|(channel, _)| !project.routes.contains(channel));
            project.routes = routes.iter().map(|(channel, _)| *channel).collect();
            if !project.checking && (has_new_bind || project.next_check.is_none_or(|at| now >= at))
            {
                project.next_check = Some(now + CHECK_INTERVAL);
                project.checking = true;
                let id = id.to_owned();
                let root = routes[0].1.root.as_path().to_path_buf();
                let snapshot = project.snapshot.clone();
                let transport = ModuleTransport::entorhinal(
                    connection.to_path_buf(),
                    subc_protocol::BindIdentity::new("aft", "aft-project-folder-lookup"),
                );
                self.reads.spawn(async move {
                    let resolve = async {
                        tokio::time::timeout(
                            REQUEST_TIMEOUT,
                            EntorhinalRegistry(transport.clone()).resolve_async(&root),
                        )
                        .await
                        .map_err(|error| error.to_string())?
                    };
                    let enumerate = async {
                        tokio::time::timeout(
                            REQUEST_TIMEOUT,
                            EntorhinalRegistry(transport.clone()).enumerate_async(),
                        )
                        .await
                        .map_err(|error| error.to_string())?
                    };
                    let mut change = refresh(&id, snapshot.as_ref(), resolve, enumerate).await;
                    let answered = !matches!(change, Change::Unanswered);
                    if let (Change::Unchanged | Change::Unanswered, Some(snapshot)) =
                        (&change, snapshot)
                    {
                        if let Ok(checked) =
                            tokio::task::spawn_blocking(move || snapshot.recheck()).await
                        {
                            change = checked;
                        }
                    }
                    (id, answered, change)
                });
            }
            if let Some(snapshot) = &project.snapshot {
                let mut approved: Vec<_> = snapshot.roots.iter().collect();
                approved.sort_unstable_by_key(|(root, _)| root.as_path().components().count());
                for (channel, identity) in &routes {
                    let mut held = HashSet::new();
                    for &(root, expected) in &approved {
                        if snapshot.missing_file_ids.contains(root.as_path())
                            && !live_roots
                                .get(root)
                                .is_some_and(|meta| meta.project_holds.contains_key(channel))
                        {
                            continue;
                        }
                        if root.as_path().starts_with(identity.root.as_path())
                            || identity.root.as_path().starts_with(root.as_path())
                            || root
                                .as_path()
                                .ancestors()
                                .skip(1)
                                .any(|path| held.contains(path))
                        {
                            continue;
                        }
                        let hold = holds.entry(root.clone()).or_insert_with(|| Hold {
                            identity: *expected,
                            channels: HashSet::new(),
                        });
                        if hold.identity == *expected {
                            hold.channels.insert(*channel);
                            held.insert(root.as_path());
                        }
                    }
                }
            }
        }
        holds
    }
}

#[cfg(test)]
mod tests;
