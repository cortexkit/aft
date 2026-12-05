//! Read-only route ownership diagnostics for management, never lifecycle policy.

use super::*;
use std::collections::BTreeMap;
use subc_protocol::{scope::ScopeStamp, session::ModuleControlResponseToModule};

pub const ROOT_LIMIT: usize = 256;
pub const ROUTE_LIMIT: usize = 32;
pub const DESCRIPTION_LIMIT: usize = 1024;
pub const PRINCIPAL_LIMIT: usize = 16;
const IDLE_THRESHOLD: Duration = Duration::from_secs(30 * 60);
type ScopeKey = (String, String, u64);

#[derive(Debug)]
pub struct RouteActivity {
    bound_at: Instant,
    pub(super) last_tool_call: Option<Instant>,
}

impl RouteActivity {
    pub fn new(now: Instant) -> Self {
        Self {
            bound_at: now,
            last_tool_call: None,
        }
    }
}

pub fn note_tool_call(meta: &mut RootMeta, route: RouteChannel, now: Instant) {
    meta.last_tool_call = Some(now);
    if let Some(activity) = meta.route_activity.get_mut(&route) {
        activity.last_tool_call = Some(now);
    }
}

#[derive(Default)]
pub struct ScopeDescriptions {
    pub entries: HashMap<ScopeKey, (Instant, Value)>,
    order: VecDeque<ScopeKey>,
    pub evicted: u64,
    cleanup_pending: HashSet<ScopeKey>,
    cleanup_failed_attempts: u64,
    saved_grant_sweep: access_grants::sweep::Stats,
    watch: Value,
}

impl ScopeDescriptions {
    pub(super) fn watch_health(&mut self, health: &scope_watch::Health) {
        self.watch = serde_json::to_value(health).expect("scope watch counters are JSON");
    }
    #[cfg(any(test, feature = "test-hooks"))]
    pub fn scope_watch_health(&self) -> Value {
        self.watch.clone()
    }
    pub(super) fn grant_sweep(&mut self, stats: access_grants::sweep::Stats) {
        self.saved_grant_sweep.add(stats);
    }
    pub(super) fn cleanup_started(&mut self, stamp: &ScopeStamp) {
        self.cleanup_pending
            .insert(scope_describe::stamp_key(stamp));
    }

    pub(super) fn cleanup_result(&mut self, stamp: &ScopeStamp, complete: bool) {
        let key = scope_describe::stamp_key(stamp);
        if complete {
            self.cleanup_pending.remove(&key);
        } else {
            self.cleanup_pending.insert(key);
            self.cleanup_failed_attempts = self.cleanup_failed_attempts.saturating_add(1);
        }
    }

    pub fn cleanup_health(&self) -> Value {
        json!({"pending_scopes": self.cleanup_pending.len(), "failed_attempts": self.cleanup_failed_attempts})
    }

    pub fn grant_sweep_health(&self) -> Value {
        let sweep = &self.saved_grant_sweep;
        json!({"scopes_checked": sweep.described, "grants_deleted": sweep.deleted_grants,
            "cant_tell": sweep.indeterminate, "errors": sweep.errors + sweep.timeouts + sweep.database_errors,
            "ended": sweep.ended, "deferred": sweep.deferred, "live": sweep.live,
            "last_pass_at_ms": sweep.last_pass_at_ms})
    }

    pub fn record(
        &mut self,
        stamp: &ScopeStamp,
        reply: Option<&ModuleControlResponseToModule>,
        now: Instant,
    ) {
        let key = scope_describe::stamp_key(stamp);
        // Keep only protocol status and identity metadata, never the returned scope payload or error text.
        let value = match reply {
            Some(ModuleControlResponseToModule::ScopeDescribe {
                status,
                scope_epoch,
                owner_synced,
                owner_configured,
                ..
            }) => json!({
                "status": status, "scope_epoch": scope_epoch,
                "owner_synced": owner_synced, "owner_configured": owner_configured,
            }),
            _ => json!({"status": "error"}),
        };
        self.order.retain(|existing| existing != &key);
        if self.entries.len() == DESCRIPTION_LIMIT && !self.entries.contains_key(&key) {
            if let Some(oldest) = self.order.pop_front() {
                self.entries.remove(&oldest);
                self.evicted += 1;
            }
        }
        self.order.push_back(key.clone());
        self.entries.insert(key, (now, value));
    }

    pub fn get(&self, stamp: &ScopeStamp, now: Instant) -> Value {
        self.entries
            .get(&scope_describe::stamp_key(stamp))
            .map_or(Value::Null, |(at, value)| {
                let mut value = value.clone();
                value["age_ms"] = json!(age(now, *at));
                value["cleanup_pending"] = json!(self
                    .cleanup_pending
                    .contains(&scope_describe::stamp_key(stamp)));
                value
            })
    }
}

fn age(now: Instant, at: Instant) -> u64 {
    now.saturating_duration_since(at)
        .as_millis()
        .min(u128::from(u64::MAX)) as u64
}

pub struct Snapshot {
    roots: Vec<RootRow>,
    summary: Value,
    roots_omitted: usize,
    #[cfg(any(test, feature = "test-hooks"))]
    pub routes_examined: usize,
}

struct RootRow {
    root: ProjectRootId,
    route_count: usize,
    last_tool_call_age_ms: Option<u64>,
    all_routes_idle_over_30m: bool,
    has_ended_scope: bool,
    routes: Vec<RouteRow>,
}

struct RouteRow {
    value: Value,
    harness: String,
    session: String,
    scope: Option<ScopeKey>,
}

#[derive(Default)]
struct TaskPins {
    running: usize,
    watches: usize,
    age_ms: Option<u64>,
}

#[derive(Default)]
struct Counts {
    routes: usize,
    roots: HashSet<ProjectRootId>,
}

impl Counts {
    fn note(&mut self, root: &ProjectRootId) {
        self.routes += 1;
        self.roots.insert(root.clone());
    }

    fn value(&self) -> Value {
        json!({"routes": self.routes, "roots": self.roots.len()})
    }
}

#[derive(Default)]
struct PrincipalCounts {
    all: Counts,
    scoped: Counts,
    unscoped: Counts,
}

pub fn snapshot(
    live_roots: &HashMap<ProjectRootId, RootMeta>,
    root_channels: &HashMap<ProjectRootId, HashSet<RouteChannel>>,
    routes: &HashMap<RouteChannel, RouteIdentity>,
    active: &ActiveToolCalls,
    executor: &Executor,
    metrics: &DispatchPathMetrics,
    now: Instant,
) -> Snapshot {
    let descriptions = metrics
        .scope_descriptions
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut inflight = HashMap::<RouteChannel, usize>::new();
    let read_requests = executor.try_running_read_requests();
    let mut read_leases = HashMap::<RouteChannel, usize>::new();
    let mut requests: HashSet<_> = metrics.in_flight_route_requests().into_iter().collect();
    requests.extend(
        active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .keys()
            .copied(),
    );
    for (route, corr) in requests {
        *inflight.entry(route).or_default() += 1;
        if read_requests
            .as_ref()
            .is_some_and(|requests| requests.contains(&format!("subc-{}-{corr}", route.channel)))
        {
            *read_leases.entry(route).or_default() += 1;
        }
    }
    let mut bound: Vec<_> = root_channels
        .iter()
        .filter(|(_, channels)| !channels.is_empty())
        .collect();
    bound.sort_unstable_by(|a, b| a.0.as_path().cmp(b.0.as_path()));
    let root_count = bound.len();
    let mut rows = Vec::new();
    let mut idle_roots = 0;
    let mut ended_roots = 0;
    let mut route_count = 0;
    #[cfg(any(test, feature = "test-hooks"))]
    let mut routes_examined = 0;
    let mut scoped = Counts::default();
    let mut unscoped = Counts::default();
    let mut principals = BTreeMap::<String, PrincipalCounts>::new();
    for (root, channels) in bound {
        let meta = live_roots.get(root);
        let mut all_idle = true;
        let mut seen_ended = false;
        let mut route_rows = Vec::new();
        let mut channels: Vec<_> = channels.iter().collect();
        channels.sort_unstable_by_key(|route| (route.channel, route.epoch));
        route_count += channels.len();
        for channel in &channels {
            #[cfg(any(test, feature = "test-hooks"))]
            {
                routes_examined += 1;
            }
            let Some(identity) = routes.get(channel) else {
                all_idle = false;
                continue;
            };
            let principal = match &identity.spawn_principal {
                AuthenticatedPrincipal::RouteBind { principal_id, .. } => {
                    principal_id.as_deref().unwrap_or("absent")
                }
                AuthenticatedPrincipal::FirstParty => "first_party",
            };
            let counts = principals.entry(principal.to_string()).or_default();
            counts.all.note(root);
            if identity.scope.is_some() {
                scoped.note(root);
                counts.scoped.note(root);
            } else {
                unscoped.note(root);
                counts.unscoped.note(root);
            }
            let activity = meta.and_then(|meta| meta.route_activity.get(channel));
            let idle_since =
                activity.map(|activity| activity.last_tool_call.unwrap_or(activity.bound_at));
            all_idle &=
                idle_since.is_some_and(|at| now.saturating_duration_since(at) > IDLE_THRESHOLD);
            let described = identity
                .scope
                .as_ref()
                .map_or(Value::Null, |scope| descriptions.get(scope, now));
            seen_ended |= described["status"] == "ended";
            if rows.len() < ROOT_LIMIT && route_rows.len() < ROUTE_LIMIT {
                route_rows.push(RouteRow { value: json!({
                    "channel": channel.channel, "epoch": channel.epoch,
                    "harness": identity.harness, "session_id": identity.session,
                    "principal": principal,
                    "scope": identity.scope.as_ref().map_or(json!("none"), |stamp| json!({
                        "owner": principal_id(&Some(stamp.owner.clone())), "ref": stamp.scope_ref, "epoch": stamp.scope_epoch
                    })),
                    "bind_age_ms": activity.map(|activity| age(now, activity.bound_at)),
                    "last_tool_call_age_ms": activity.and_then(|activity| activity.last_tool_call).map(|at| age(now, at)),
                    "idle_age_ms": idle_since.map(|at| age(now, at)),
                    "scope_describe": described,
                    "pins": { "in_flight_call": inflight.get(channel).copied().unwrap_or(0),
                        "read_lease": read_requests.as_ref().map(|_| read_leases.get(channel).copied().unwrap_or(0)) },
                }), harness: identity.harness.clone(), session: identity.session.clone(),
                    scope: identity.scope.as_ref().map(scope_describe::stamp_key) });
            }
        }
        idle_roots += usize::from(all_idle);
        ended_roots += usize::from(seen_ended);
        if rows.len() < ROOT_LIMIT {
            rows.push(RootRow {
                root: root.clone(),
                route_count: channels.len(),
                routes: route_rows,
                all_routes_idle_over_30m: all_idle,
                has_ended_scope: seen_ended,
                last_tool_call_age_ms: meta
                    .and_then(|meta| meta.last_tool_call)
                    .map(|at| age(now, at)),
            });
        }
    }
    let mut by_principal = Vec::new();
    let mut omitted_principals = 0;
    let mut omitted_routes = 0;
    let mut omitted_roots = HashSet::new();
    for (principal, counts) in principals {
        if by_principal.len() < PRINCIPAL_LIMIT {
            by_principal.push(json!({"principal": principal, "bound": counts.all.value(),
                "scoped": counts.scoped.value(), "unscoped": counts.unscoped.value()}));
        } else {
            omitted_principals += 1;
            omitted_routes += counts.all.routes;
            omitted_roots.extend(counts.all.roots);
        }
    }
    Snapshot {
        #[cfg(any(test, feature = "test-hooks"))]
        routes_examined,
        roots_omitted: root_count.saturating_sub(rows.len()),
        roots: rows,
        summary: json!({"bound_roots": root_count, "bound_routes": route_count,
            "all_routes_idle_over_30m_roots": idle_roots, "roots_with_ended_scopes": ended_roots,
            "scope_describe_cache_evicted": descriptions.evicted,
            "scope_cleanup": descriptions.cleanup_health(),
            "saved_grant_sweep": descriptions.grant_sweep_health(),
            "scope_watch": descriptions.watch,
            "scoped": scoped.value(), "unscoped": unscoped.value(), "by_principal": by_principal,
            "principal_limit": PRINCIPAL_LIMIT, "principals_omitted": omitted_principals,
            "omitted_principal_routes": omitted_routes, "omitted_principal_roots": omitted_roots.len()}),
    }
}

impl Snapshot {
    pub fn summary(&self) -> Value {
        self.summary.clone()
    }

    pub fn render(self, executor: &Executor) -> Value {
        let contexts = executor
            .try_actor_entries()
            .map(|entries| entries.into_iter().collect::<HashMap<_, _>>());
        let roots: Vec<_> = self
            .roots
            .into_iter()
            .map(|row| {
                // One task-registry scan per root, not one scan per route. Missing or
                // contended state is unknown rather than a false zero-pin claim.
                let tasks = contexts
                    .as_ref()
                    .and_then(|contexts| contexts.get(&row.root))
                    .and_then(|ctx| ctx.bash_background().try_route_census());
                let mut pins =
                    HashMap::<(Option<String>, String, Option<ScopeKey>), TaskPins>::new();
                if let Some(tasks) = &tasks {
                    for task in tasks {
                        let entry = pins
                            .entry((
                                task.harness.clone(),
                                task.session_id.clone(),
                                task.scope.as_ref().map(scope_describe::stamp_key),
                            ))
                            .or_default();
                        entry.running += usize::from(task.running);
                        entry.watches += task.active_watches;
                        entry.age_ms =
                            Some(entry.age_ms.map_or(task.last_work_age_ms, |age| {
                                age.min(task.last_work_age_ms)
                            }));
                    }
                }
                let routes: Vec<_> = row
                    .routes
                    .into_iter()
                    .map(|mut route| {
                        let mut running = 0;
                        let mut watches = 0;
                        let mut last_work: Option<u64> = None;
                        for harness in [Some(route.harness), None] {
                            if let Some(pin) =
                                pins.get(&(harness, route.session.clone(), route.scope.clone()))
                            {
                                running += pin.running;
                                watches += pin.watches;
                                if let Some(age) = pin.age_ms {
                                    last_work =
                                        Some(last_work.map_or(age, |previous| previous.min(age)));
                                }
                            }
                        }
                        route.value["pins"]["running_bash"] =
                            json!(tasks.as_ref().map(|_| running));
                        route.value["pins"]["active_watch"] =
                            json!(tasks.as_ref().map(|_| watches));
                        route.value["last_background_work_age_ms"] = json!(last_work);
                        route.value
                    })
                    .collect();
            json!({"root_id": row.root.as_path(), "route_count": row.route_count,
                "last_tool_call_age_ms": row.last_tool_call_age_ms,
                "all_routes_idle_over_30m": row.all_routes_idle_over_30m, "has_ended_scope": row.has_ended_scope,
                "routes_omitted": row.route_count.saturating_sub(routes.len()), "routes": routes})
            })
            .collect();
        json!({"summary": self.summary, "root_limit": ROOT_LIMIT, "route_limit_per_root": ROUTE_LIMIT,
            "bash_pin_attribution": "harness_session_scope", "read_lease_basis": "executor_running_read_calls",
            "background_work_basis": "retained_bash_tasks_running_or_finished",
            "roots_omitted": self.roots_omitted, "roots": roots})
    }
}
