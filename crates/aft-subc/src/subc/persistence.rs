//! Persistence readiness waits must not occupy the frame loop or an executor worker.

use super::*;

pub(super) mod history;
pub(super) mod timing;

/// How long a call may wait for its root's persistence before it is admitted
/// anyway and answered by its ordinary refusal path.
pub(super) const WAIT_BUDGET: Duration = Duration::from_secs(10);
const MAX_WAITERS: usize = 256;
const MAX_CONFINEMENT_READS: usize = 8;

pub(super) fn register_bound_scope(
    executor: &Arc<Executor>,
    route: RouteChannel,
    identity: &RouteIdentity,
) {
    // A delegated read borrows the scope key; it cannot register its own policy there.
    if identity.scope.is_none() || flow_read::is_head_read_route(identity) {
        return;
    }
    let identity = identity.clone();
    let runtime = tokio::runtime::Handle::current();
    let consent_executor = Arc::clone(executor);
    let _ = executor.submit_async(
        identity.root.clone(),
        Lane::Mutating,
        format!("{}{}", crate::executor::SCOPE_BIND_REQUEST, route.channel),
        Box::new(move |ctx| {
            crate::database_open::run_staged_open(
                ctx,
                crate::database_open::DatabaseOpenRunner::ConfigureTail,
                true,
            );
            match access_grants::register_with_reason(&identity, ctx) {
                Ok(()) => {
                    codemode_owners::save(ctx, &identity);
                    consent::answers::remember_open(&consent_executor, ctx, &identity);
                    // After a restart, asks this worker left open are sent
                    // again under their original call keys, never withdrawn.
                    if let Some(ctx) = consent_executor.actor_context(&identity.root) {
                        consent::reattach(&ctx, &identity, &runtime);
                    }
                    Response::success("scope-bind", json!({}))
                }
                Err(error) => {
                    let owner = identity
                        .scope
                        .as_ref()
                        .map(|stamp| crate::db::access_grants::owner_key(&stamp.owner));
                    scope_registration_refusal(error, owner)
                }
            }
        }),
    );
}

fn scope_registration_refusal(
    error: access_grants::RegistrationError,
    owner: Option<String>,
) -> Response {
    use access_grants::RegistrationError;
    use std::{
        collections::HashSet,
        sync::{LazyLock, Mutex},
    };

    let expected = matches!(&error, RegistrationError::OwnerUnauthorized);
    let error = subc_protocol::ErrorBody::from(error);
    // The job's reply is not read. Owners that cannot hold saved grants do
    // not lose persistence, so say it once rather than warning on every bind.
    if expected {
        static SAID: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Mutex::default);
        if let Some(owner) = owner {
            let first = SAID
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(owner.clone());
            if first {
                tracing::info!(%owner, reason = %error.message, "scope registration skipped");
            }
        }
    } else {
        tracing::warn!(reason = %error.message, "scope registration failed");
    }
    Response::error("scope-bind", "grants_unavailable", error.message)
}

#[cfg(test)]
#[test]
fn scope_registration_reports_expected_refusal_once_per_owner() {
    use access_grants::RegistrationError;
    let ((), lines) = crate::logging::capture_log_lines(|| {
        for owner in ["mc-dream:test-a", "mc-dream:test-a", "mc-dream:test-b"] {
            scope_registration_refusal(RegistrationError::OwnerUnauthorized, Some(owner.into()));
        }
        // The text alone does not make an unexpected failure harmless.
        scope_registration_refusal(
            RegistrationError::Unavailable(subc_protocol::ErrorBody::new(
                "grants_unavailable",
                "scope owner is not authorized",
            )),
            Some("mc-dream:test-a".into()),
        );
    });
    for (level, word, count) in [
        ("INFO", "mc-dream:test-a", 1),
        ("INFO", "mc-dream:test-b", 1),
        ("WARN", "scope registration failed", 1),
    ] {
        assert_eq!(
            lines
                .iter()
                .filter(|line| line.starts_with(level) && line.contains(word))
                .count(),
            count,
            "{lines:?}"
        );
    }
    assert_eq!(lines.len(), 3, "{lines:?}");
}

fn carrier_precheck_failed(identity: &RouteIdentity, body: &Value) -> bool {
    identity.role == tool_provider::RouteRole::ToolProviderV1
        && super::occipital_route(identity)
        && super::route_request_is_tool_call(body)
        && (super::occipital_session_refusal(identity, body).is_some()
            || super::carrier_read_only::admit(identity, body)
                .and_then(|()| {
                    super::carrier_read_only::admit_operation(
                        identity,
                        body["name"].as_str().unwrap_or(""),
                        body.get("arguments").unwrap_or(&Value::Null),
                    )
                })
                .is_err())
}

pub(super) struct Ready {
    pub(super) frame: DecodedFrame,
    pub(super) step_resume: Option<step_order::Resume>,
    pub(super) ledger_waited: bool,
}

impl Ready {
    fn before_ledger(frame: DecodedFrame, step_resume: Option<step_order::Resume>) -> Self {
        Self {
            frame,
            step_resume,
            ledger_waited: false,
        }
    }

    /// A codemode read can also run again for a call the ledger already
    /// recorded. That call must not enter the ledger a second time.
    fn after_codemode_read(frame: DecodedFrame) -> Self {
        Self {
            ledger_waited: frame.recorded(),
            frame,
            step_resume: None,
        }
    }
}

// After durable admission the ledger owns cancellation and the terminal reply,
// even while a database task refreshes the carried policy.
type Pending = (tokio::task::AbortHandle, Option<AdmissionWait>);

pub struct DatabaseWaits {
    tasks: tokio::task::JoinSet<Ready>,
    pending: HashMap<(RouteChannel, u64), Pending>,
    confinement_reads: Arc<tokio::sync::Semaphore>,
    launch_restores: Arc<tokio::sync::Semaphore>,
    stop_fences:
        std::collections::BTreeMap<cortexkit_role_tool_provider::stop_session::SessionKey, u64>,
}

impl Default for DatabaseWaits {
    fn default() -> Self {
        Self {
            tasks: Default::default(),
            pending: Default::default(),
            confinement_reads: Arc::new(tokio::sync::Semaphore::new(MAX_CONFINEMENT_READS)),
            launch_restores: Arc::new(tokio::sync::Semaphore::new(MAX_CONFINEMENT_READS)),
            stop_fences: Default::default(),
        }
    }
}

impl DatabaseWaits {
    fn oldest_unresolved_owner(&self) -> Option<u64> {
        self.pending
            .values()
            .filter_map(|(_, wait)| wait.as_ref()?.unresolved_owner_at)
            .min()
    }

    /// Drops the fences that no call sent before their stop can still reach.
    /// `step_waiting` is the arrival of the oldest call that waits for its
    /// step's order with its owner unresolved; such a call also needs them.
    pub(super) fn prune_stop_fences(&mut self, step_waiting: impl FnOnce() -> Option<u64>) {
        if self.stop_fences.is_empty() {
            return;
        }
        let oldest = self
            .oldest_unresolved_owner()
            .into_iter()
            .chain(step_waiting())
            .min();
        self.stop_fences
            .retain(|_, stop| oldest.is_some_and(|arrival| arrival < *stop));
    }

    pub(super) fn can_fence_owner(
        &self,
        owner: &cortexkit_role_tool_provider::stop_session::SessionKey,
    ) -> bool {
        self.stop_fences.len() < super::stop_session::MAX_PROVIDER_RECEIPTS
            || self.stop_fences.contains_key(owner)
    }

    pub(super) fn fence_owner(
        &mut self,
        owner: &cortexkit_role_tool_provider::stop_session::SessionKey,
        order: u64,
        step_waiting: Option<u64>,
    ) {
        if self
            .oldest_unresolved_owner()
            .into_iter()
            .chain(step_waiting)
            .any(|arrival| arrival < order)
        {
            self.stop_fences.insert(owner.clone(), order);
        }
    }

    pub(super) fn owner_was_stopped(
        &self,
        owner: &cortexkit_role_tool_provider::stop_session::SessionKey,
        arrival: u64,
    ) -> bool {
        self.stop_fences
            .get(owner)
            .is_some_and(|order| arrival < *order)
    }

    pub(super) fn is_empty(&self) -> bool {
        self.tasks.is_empty()
    }

    pub(super) fn read_codemode_owner(
        &mut self,
        mut decoded: DecodedFrame,
        identity: &RouteIdentity,
        parent: subc_protocol::scope::ScopeParent,
        executor: &Executor,
    ) -> Result<(), DecodedFrame> {
        let (Some(ctx), Some(run)) = (
            executor.actor_context(&identity.root),
            identity.run_scope.get(),
        ) else {
            return Err(decoded);
        };
        let deadline = wait_deadline(
            &decoded,
            decoded
                .body()
                .ok()
                .and_then(|body| body["deadline_ms"].as_u64()),
        );
        if deadline <= Instant::now() || self.pending.len() >= MAX_WAITERS {
            return Err(decoded);
        }
        let Ok(permit) = self.confinement_reads.clone().try_acquire_owned() else {
            return Err(decoded);
        };
        let route = route_key(decoded.frame.header.channel, decoded.frame.header.epoch);
        let key = (route, decoded.frame.header.corr);
        let admission = (!decoded.recorded()).then(|| {
            AdmissionWait::from_decoded(&decoded, "tool.call")
                .with_unresolved_owner(decoded.phase_trace.arrival_order())
        });
        let run = run.clone();
        decoded
            .phase_trace
            .begin_pre_dispatch_wait("codemode_owner");
        let handle = self.tasks.spawn(async move {
            let read = async move {
                if ctx.database_runtime_initializing() {
                    crate::database_open::dispatch(&ctx);
                    ctx.wait_for_database_open(deadline).await;
                }
                codemode_owners::read(ctx, run, parent, permit).await
            };
            let owners = tokio::time::timeout_at(deadline.into(), read)
                .await
                .unwrap_or_default();
            decoded
                .codemode_policies
                .get_or_insert_with(Default::default)
                .owners = Some(owners);
            Ready::after_codemode_read(decoded)
        });
        if let Some((old, _)) = self.pending.insert(key, (handle, admission)) {
            old.abort();
        }
        Ok(())
    }

    /// Compare codemode candidates only after their own saved policies have
    /// been read. Share the confinement read budget so a locked database cannot
    /// block the frame loop or create an unbounded number of blocking readers.
    pub(super) fn read_codemode_policies(
        &mut self,
        mut decoded: DecodedFrame,
        heads: Vec<RouteIdentity>,
        executor: &Executor,
    ) -> Result<(), (DecodedFrame, subc_protocol::ErrorBody)> {
        let session = heads
            .first()
            .map_or_else(String::new, |head| head.session.clone());
        let mut candidates = Vec::with_capacity(heads.len());
        for identity in heads {
            let Some(ctx) = executor.actor_context(&identity.root) else {
                return Err((
                    decoded,
                    remote_policy::policy_unavailable(
                        &identity.session,
                        "codemode_owners.admit_frame.policy_context",
                        "candidate root has no executor context",
                    ),
                ));
            };
            candidates.push((identity, ctx));
        }
        let deadline = wait_deadline(
            &decoded,
            decoded
                .body()
                .ok()
                .and_then(|body| body.get("deadline_ms"))
                .and_then(Value::as_u64),
        );
        if deadline <= Instant::now() {
            return Err((
                decoded,
                remote_policy::policy_unavailable(
                    &session,
                    "codemode_owners.admit_frame.deadline",
                    "policy read deadline already expired",
                ),
            ));
        }
        if self.pending.len() >= MAX_WAITERS {
            return Err((
                decoded,
                remote_policy::policy_unavailable(
                    &session,
                    "codemode_owners.admit_frame.waiters",
                    "database waiter limit reached",
                ),
            ));
        }
        let reads = self.confinement_reads.clone();
        let route = route_key(decoded.frame.header.channel, decoded.frame.header.epoch);
        let key = (route, decoded.frame.header.corr);
        let admission = (!decoded.recorded()).then(|| {
            AdmissionWait::from_decoded(&decoded, "tool.call")
                .with_unresolved_owner(decoded.phase_trace.arrival_order())
        });
        let launches_shell_task = codemode::launches_shell_task(decoded.body().ok());
        decoded.confinement = None;
        decoded
            .phase_trace
            .begin_pre_dispatch_wait("codemode_policy");
        let handle = self.tasks.spawn(async move {
            for (identity, ctx) in &candidates {
                if remote_policy::awaits_policy_store(ctx, identity) {
                    crate::database_open::dispatch(ctx);
                    ctx.wait_for_database_open(deadline).await;
                }
            }
            let read = async {
                if deadline <= Instant::now() {
                    return Err(remote_policy::policy_unavailable(
                        &session,
                        "read_codemode_policies.open",
                        "deadline expired waiting for aft.db to open",
                    ));
                }
                let permit = wait_for_policy_permit(reads, deadline)
                    .await
                    .map_err(|cause| {
                        remote_policy::policy_unavailable(
                            &session,
                            "read_codemode_policies.permit",
                            cause,
                        )
                    })?;
                let result = tokio::time::timeout_at(
                    tokio::time::Instant::from_std(deadline),
                    tokio::task::spawn_blocking(move || {
                        let _permit = permit;
                        timing::measure(|| {
                            codemode::SavedPolicies::read_for_call(candidates, launches_shell_task)
                        })
                    }),
                )
                .await;
                match result {
                    Ok(Ok((result, timing))) => {
                        timing.record(
                            &mut decoded.phase_trace,
                            "codemode_policy_worker",
                            "codemode_policy_db_slot",
                            "codemode_policy_db_lock",
                        );
                        Ok(result)
                    }
                    Ok(Err(error)) => Err(remote_policy::policy_unavailable(
                        &session,
                        "read_codemode_policies.worker",
                        error,
                    )),
                    Err(error) => Err(remote_policy::policy_unavailable(
                        &session,
                        "read_codemode_policies.deadline",
                        error,
                    )),
                }
            }
            .await;
            decoded
                .codemode_policies
                .get_or_insert_with(Default::default)
                .policies = Some(read);
            Ready::after_codemode_read(decoded)
        });
        if let Some((old, _)) = self.pending.insert(key, (handle, admission)) {
            old.abort();
        }
        Ok(())
    }

    /// Restore a revived worker's launch authority before any tool preflight,
    /// without blocking the shared reader while saved paths are checked on disk.
    pub fn restore_launch(
        &mut self,
        mut decoded: DecodedFrame,
        routes: &HashMap<RouteChannel, RouteIdentity>,
        executor: &Executor,
    ) -> Result<(), DecodedFrame> {
        if decoded.launch_restore.is_some() {
            return Err(decoded);
        }
        let route = route_key(decoded.frame.header.channel, decoded.frame.header.epoch);
        let Some(identity) = routes.get(&route) else {
            return Err(decoded);
        };
        let Ok(body) = decoded.body() else {
            return Err(decoded);
        };
        // A carrier-supplied preset must never restore worker launch authority.
        if identity.role == tool_provider::RouteRole::ToolProviderV1
            && super::occipital_route(identity)
            && super::route_request_is_tool_call(body)
        {
            return Err(decoded);
        }
        let name = body.get("name").and_then(Value::as_str).unwrap_or("");
        if body
            .get("op")
            .and_then(Value::as_str)
            .is_some_and(|op| op != "tool.call")
            || tool_provider::recognized_operation(name)
            || matches!(name, "" | "bg_events" | "bash_ack_completions")
        {
            return Err(decoded);
        }
        let preset = match body.get("preset") {
            None | Some(Value::Null) => None,
            Some(Value::String(preset)) => Some(preset.as_str()),
            Some(_) => return Err(decoded),
        };
        if !matches!(
            tool_provider::resolve_caller_role(
                preset,
                identity.scope.as_ref().map(|stamp| stamp.kind),
                false
            ),
            Ok(tool_provider::CallerRole::Worker)
        ) || tool_provider::admit_host_catalog(&identity.harness, preset, name).is_err()
        {
            return Err(decoded);
        }
        // A worker run's call runs with its worker route's grants, so it
        // restores that route's launch grants, exactly as the worker's own
        // call would.
        let identity = codemode::worker_authority_route(identity);
        let Some(key) = access_grants::launch_key(identity, "worker") else {
            return Err(decoded);
        };
        let Some(ctx) = executor.actor_context(&identity.root) else {
            return Err(decoded);
        };
        let scope = crate::db::access_grants::ScopeKey::from_policy(&key);
        if ctx.launch_grants_materialized(&scope) {
            return Err(decoded);
        }
        // A keyed call may already have spent more than the default budget
        // waiting for persistence. Restore grants within the same caller deadline.
        let deadline = if tool_provider::keyed_route_frame(&decoded, routes) {
            keyed_wait_deadline(&decoded)
        } else {
            wait_deadline(&decoded, body.get("deadline_ms").and_then(Value::as_u64))
        };
        let admission = AdmissionWait::from_decoded(&decoded, name);
        let permit = self.launch_restores.clone().try_acquire_owned();
        if deadline <= Instant::now() || self.pending.len() >= MAX_WAITERS || permit.is_err() {
            decoded.launch_restore = Some(Err(access_grants::restore_refusal(
                &identity.project_root,
                "admission_unavailable",
                "deadline or restoration waiter limit reached",
            )));
            return Err(decoded);
        }
        let permit = permit.unwrap();
        let restore_started = Instant::now();
        let identity = identity.clone();
        let progress = Arc::new(StdMutex::new(identity.project_root.clone()));
        let worker_progress = progress.clone();
        let key = (route, decoded.frame.header.corr);
        decoded
            .phase_trace
            .begin_pre_dispatch_wait("launch_restore");
        let handle = self.tasks.spawn(async move {
            let worker_ctx = ctx.clone();
            let result = tokio::time::timeout_at(
                tokio::time::Instant::from_std(deadline),
                tokio::task::spawn_blocking(move || {
                    // Retain the permit until even a timed-out database read
                    // exits, so stalled requests cannot grow the blocking pool.
                    let _permit = permit;
                    timing::measure(|| access_grants::restore_launch_before(&identity, &worker_ctx, "worker", deadline, worker_progress))
                }),
            ).await;
            let restored = match result {
                Ok(Ok((result, timing))) => {
                    timing.record(&mut decoded.phase_trace, "launch_restore_worker", "launch_restore_db_slot", "launch_restore_db_lock");
                    result
                }
                Ok(Err(error)) => Err(access_grants::restore_refusal(
                    &progress.lock().unwrap_or_else(|e| e.into_inner()), "worker_failed", error)),
                Err(_) => Err(access_grants::restore_refusal(
                    &progress.lock().unwrap_or_else(|e| e.into_inner()), "deadline_exceeded", "admission deadline exceeded")),
            };
            decoded.launch_restore = Some(match restored {
                Ok(crate::db::access_grants::LaunchRestore::Materialized | crate::db::access_grants::LaunchRestore::AlreadyMaterialized) => {
                    ctx.memoize_launch_grants(scope);
                    Ok(())
                }
                Ok(crate::db::access_grants::LaunchRestore::NoParams) => Ok(()),
                Err(mut error) => {
                    crate::slog_warn!("launch_grant_restore_failed: owner={} scope_ref={} epoch={} code={} error={}",
                        scope.owner, scope.scope_ref, scope.epoch, error.code, error.message);
                    if error.detail.is_none() { error.detail = Some(json!({"retryable":true,"phase":"launch_grant_restore"})); }
                    Err(error)
                }
            });
            decoded.phase_trace.note_launch_restore_wait(restore_started.elapsed());
            Ready::before_ledger(decoded, None)
        });
        if let Some((old, _)) = self.pending.insert(key, (handle, Some(admission))) {
            old.abort();
        }
        Ok(())
    }

    /// Return the frame unchanged unless this is a persistence-dependent call
    /// on a bound root whose database is opening, a catalog that needs to
    /// persist access settings, or a scoped worker's request whose saved
    /// confinement is not yet known. Failure and overflow are answered by the
    /// request's readiness refusal path without waiting.
    pub(super) fn defer(
        &mut self,
        decoded: DecodedFrame,
        routes: &HashMap<RouteChannel, RouteIdentity>,
        executor: &Executor,
    ) -> Result<(), DecodedFrame> {
        let route = route_key(decoded.frame.header.channel, decoded.frame.header.epoch);
        let Some(identity) = routes.get(&route) else {
            return Err(decoded);
        };
        let Some(ctx) = executor.actor_context(&identity.root) else {
            return Err(decoded);
        };
        let Ok(body) = decoded.body() else {
            return Err(decoded);
        };
        // Structural carrier refusals precede all policy/database waits, for
        // both the bare request and explicit tool.call forms.
        if carrier_precheck_failed(identity, body) {
            return Err(decoded);
        }
        if identity.role == tool_provider::RouteRole::ToolProviderV1
            && super::occipital_carrier_route(identity)
            && super::route_request_is_tool_call(body)
        {
            // Worker role and confinement both depend on the policy route's
            // preset row. Do not let the carrier's disables or preset reject
            // the call before that row can be read.
            if identity
                .scope
                .as_ref()
                .is_some_and(|scope| scope.kind == subc_protocol::scope::ScopeKind::Worker)
                && ctx.database_runtime_initializing()
            {
                let deadline_ms = body.get("deadline_ms").and_then(Value::as_u64);
                return self.wait(decoded, route, &ctx, "tool.call".into(), deadline_ms, true);
            }
            return Err(decoded);
        }
        // A scoped worker's saved confinement lives in aft.db, and the bind
        // reply goes out while that database may still be opening. Its
        // catalog fetch and tool calls wait for the open rather than be
        // refused for an unreadable fence (read-only tools included).
        let confine_wait = remote_policy::awaits_policy_store(&ctx, identity);
        let operation = body.get("op").and_then(Value::as_str).or_else(|| {
            body.get("name")
                .and_then(Value::as_str)
                .filter(|name| tool_provider::recognized_operation(name))
        });
        if let Some(operation) =
            operation.filter(|operation| tool_provider::recognized_operation(operation))
        {
            // Access settings and scoped catalog preset attestations also use
            // aft.db, even when no saved worker policy needs to be read.
            let catalog_body = if body.get("op").is_some() {
                body
            } else {
                body.get("arguments").unwrap_or(body)
            };
            let catalog_wait = operation == "tool.catalog"
                && ctx.database_runtime_initializing()
                && (remote_policy::catalog_needs_database(catalog_body, identity)
                    || remote_policy::catalog_records_edit_mode(catalog_body, identity));
            let grants_wait =
                operation.starts_with("grants.") && ctx.database_runtime_initializing();
            if catalog_wait
                || grants_wait
                || (confine_wait && matches!(operation, "tool.catalog" | "tool.call"))
            {
                let name = operation.to_string();
                let deadline_ms = body.get("deadline_ms").and_then(Value::as_u64);
                return self.wait(decoded, route, &ctx, name, deadline_ms, true);
            }
            return Err(decoded);
        }
        if identity.role == tool_provider::RouteRole::ToolProviderV1 {
            let Ok(mut call) = serde_json::from_value::<
                cortexkit_role_tool_provider::call::ToolCallRequest,
            >(body.clone()) else {
                return Err(decoded);
            };
            if tool_provider::admit_host_catalog(
                &identity.harness,
                call.preset.as_deref(),
                &call.name,
            )
            .is_err()
            {
                return Err(decoded);
            }
            let route_scope = identity.scope.as_ref().map(|stamp| stamp.kind);
            tool_provider::route_head_call_name(&mut call, route_scope);
            if tool_provider::admit_for_session(
                &call,
                route_scope,
                &identity.disabled_tools,
                crate::bash_background::powershell_available(),
                &identity.session,
                !matches!(identity.trust, BindTrust::Untrusted),
                tool_provider::head_catalog_key(identity).is_some(),
            )
            .is_err()
            {
                return Err(decoded);
            }
        }
        let Some(name) = body
            .get("name")
            .or_else(|| body.get("op"))
            .and_then(Value::as_str)
        else {
            return Err(decoded);
        };
        if crate::tool_gate::refusal(
            "database-admission",
            name,
            body.get("arguments").unwrap_or(&Value::Null),
            &identity.disabled_tools,
        )
        .is_some()
        {
            return Err(decoded);
        }
        // A runner head's `read` mints hashline tags only once the edit mode
        // its catalog recorded in aft.db has been read, so while that database
        // opens it waits like the edits that need the database anyway.
        let edit_mode_wait = name == "read"
            && identity.role == tool_provider::RouteRole::ToolProviderV1
            && ctx.database_runtime_initializing()
            && tool_provider::head_catalog_key(identity).is_some()
            && matches!(
                tool_provider::resolve_caller_role(
                    body.get("preset").and_then(Value::as_str),
                    identity.scope.as_ref().map(|stamp| stamp.kind),
                    false,
                ),
                Ok(tool_provider::CallerRole::Head)
            );
        if ctx.claim_database_runtime_retry(name) {
            let generation = ctx.configure_generation();
            let response = executor.submit_maintenance_async(
                identity.root.clone(),
                crate::executor::Lane::MaintenanceCommit,
                format!("database-retry-{generation}"),
                Box::new(move |ctx| {
                    // Serialize pool installation with config-changing binds, just
                    // like the initial deferred open. A newer bind owns its retry.
                    if ctx.configure_generation() == generation {
                        ctx.retry_database_runtime();
                    }
                    crate::protocol::Response::success("database-retry", serde_json::json!({}))
                }),
            );
            let retry_ctx = ctx.clone();
            tokio::spawn(async move {
                if !response.await.is_ok_and(|response| response.success)
                    && retry_ctx.configure_generation() == generation
                {
                    retry_ctx.finish_database_runtime_error(
                        "Database retry admission failed".into(),
                        true,
                    );
                }
            });
        }
        if !ctx.database_runtime_pending(name) && !confine_wait && !edit_mode_wait {
            return Err(decoded);
        }
        let name = name.to_string();
        let deadline_ms = body.get("deadline_ms").and_then(Value::as_u64);
        self.wait(
            decoded,
            route,
            &ctx,
            name,
            deadline_ms,
            confine_wait || edit_mode_wait,
        )
    }

    /// Validated calls carrying a `call_key` need durable admission even when
    /// the tool is read-only. Wait without occupying the frame loop or the
    /// executor lane that records admissions in the ledger.
    pub(super) fn defer_keyed_call(
        &mut self,
        decoded: DecodedFrame,
        step_resume: Option<step_order::Resume>,
        route: RouteChannel,
        ctx: &Arc<AppContext>,
        name: &str,
    ) -> Result<(), DecodedFrame> {
        let deadline = keyed_wait_deadline(&decoded);
        // A resumed request can still see an opening store. Do not park it
        // again once its original budget has elapsed.
        if tokio::time::Instant::from_std(deadline) <= tokio::time::Instant::now() {
            return Err(decoded);
        }
        self.wait_with_deadline(
            (decoded, step_resume),
            route,
            ctx,
            name.to_owned(),
            deadline,
            true,
        )
    }

    /// Read a scoped worker route's saved confinement on a blocking thread
    /// before one of its tool calls reaches admission, when memory cannot
    /// answer it. The read takes the aft.db lock, which a catalog job can
    /// hold for seconds while SQLite waits for its write lock; taking it on
    /// the frame loop would stop health checks, cancellations and other roots
    /// from being served meanwhile. The frame comes back from [`Self::next`]
    /// carrying the result in `DecodedFrame::confinement`, and the call is
    /// not admitted before then. Opening the database and reading its policy
    /// share the bounded persistence wait budget. Memory answers are carried
    /// forward too, since a later nonblocking probe may find a busy slot.
    /// A full reader pool queues the call without starting blocking work.
    /// The caller's deadline and the waiter limit bound the queue.
    pub fn read_confinement(
        &mut self,
        mut decoded: DecodedFrame,
        routes: &HashMap<RouteChannel, RouteIdentity>,
        executor: &Executor,
    ) -> Result<(), DecodedFrame> {
        if decoded.confinement.is_some() {
            return Err(decoded);
        }
        let route = route_key(decoded.frame.header.channel, decoded.frame.header.epoch);
        let Some(identity) = routes.get(&route) else {
            return Err(decoded);
        };
        let Some(ctx) = executor.actor_context(&identity.root) else {
            return Err(decoded);
        };
        let Ok(body) = decoded.body() else {
            return Err(decoded);
        };
        if carrier_precheck_failed(identity, body) {
            return Err(decoded);
        }
        // V1 carrier policy is resolved on its executor job, including saved
        // confinement. Legacy calls still need the ordinary pre-admission read.
        if identity.role == tool_provider::RouteRole::ToolProviderV1
            && super::occipital_carrier_route(identity)
        {
            return Err(decoded);
        }
        // Catalog fetches and the other provider operations run on the
        // executor and read the policy there; only tool calls are checked
        // against it on the frame loop.
        let operation = body.get("op").and_then(Value::as_str).or_else(|| {
            body.get("name")
                .and_then(Value::as_str)
                .filter(|name| tool_provider::recognized_operation(name))
        });
        if operation.is_some_and(|operation| {
            tool_provider::recognized_operation(operation) && operation != "tool.call"
        }) {
            return Err(decoded);
        }
        if identity.role == tool_provider::RouteRole::ToolProviderV1 {
            if let Ok(call) = serde_json::from_value::<
                cortexkit_role_tool_provider::call::ToolCallRequest,
            >(body.clone())
            {
                if tool_provider::shell_capability_refusal(
                    &call.name,
                    tool_provider::admission_trusted(identity, &call),
                )
                .is_some()
                {
                    return Err(decoded);
                }
            }
        }
        let opening = remote_policy::awaits_policy_store(&ctx, identity);
        if !opening {
            if let Some(read) = remote_policy::CarriedConfinement::from_memory(&ctx, identity) {
                // Keep the answer for admission: another route may hold the
                // handle slot by then, making the same memory probe inconclusive.
                decoded.confinement = Some(read);
                return Err(decoded);
            }
        }
        let deadline_ms = body.get("deadline_ms").and_then(Value::as_u64);
        let deadline = if opening && tool_provider::keyed_route_frame(&decoded, routes) {
            keyed_wait_deadline(&decoded)
        } else {
            wait_deadline(&decoded, deadline_ms)
        };
        self.queue_confinement(decoded, identity, ctx, deadline, None)
    }

    /// The ledger wait can outlive a catalog save that invalidates a negative
    /// read, and a recorded program call that reread its policies carries no
    /// read at all. Refresh only when the current memo cannot replace it. The
    /// resumed frame still belongs to the ledger and must not enter it again.
    pub(super) fn refresh_ledger_confinement(
        &mut self,
        decoded: DecodedFrame,
        identity: &RouteIdentity,
        executor: &Executor,
        cancel: PersistentCancelSignal,
    ) -> Result<(), DecodedFrame> {
        let Some(ctx) = executor.actor_context(&identity.root) else {
            return Err(decoded);
        };
        let read = decoded.confinement.as_ref();
        if cancel.is_cancelled()
            || !read.map_or(decoded.recorded(), |read| read.is_stale(&ctx))
            || remote_policy::current_confinement(&ctx, identity, read).is_some()
        {
            return Err(decoded);
        }
        let deadline = keyed_wait_deadline(&decoded)
            .min(decoded.phase_trace.wait_budget_start() + WAIT_BUDGET);
        self.queue_confinement(decoded, identity, ctx, deadline, Some(cancel))
    }

    fn queue_confinement(
        &mut self,
        mut decoded: DecodedFrame,
        identity: &RouteIdentity,
        ctx: Arc<AppContext>,
        deadline: Instant,
        ledger_cancel: Option<PersistentCancelSignal>,
    ) -> Result<(), DecodedFrame> {
        let ledger_waited = ledger_cancel.is_some();
        let unavailable =
            |path, cause| confinement_unavailable(identity, ledger_waited, path, cause);
        if deadline <= Instant::now() {
            decoded.confinement = Some(unavailable(
                "read_confinement.deadline",
                "policy read deadline already expired",
            ));
            return Err(decoded);
        }
        if self.pending.len() >= MAX_WAITERS {
            decoded.confinement = Some(unavailable(
                "read_confinement.waiters",
                "database waiter limit reached",
            ));
            return Err(decoded);
        }
        let route = route_key(decoded.frame.header.channel, decoded.frame.header.epoch);
        let key = (route, decoded.frame.header.corr);
        let admission = (!ledger_waited).then(|| {
            let name = decoded
                .body()
                .ok()
                .and_then(|body| {
                    body.get("name")
                        .or_else(|| body.get("op"))
                        .and_then(Value::as_str)
                })
                .unwrap_or("tool.call");
            AdmissionWait::from_decoded(&decoded, name)
        });
        let identity = identity.clone();
        let reads = self.confinement_reads.clone();
        decoded
            .phase_trace
            .begin_pre_dispatch_wait(if ledger_waited {
                "confinement_refresh"
            } else {
                "confinement"
            });
        let handle = self.tasks.spawn(async move {
            let refresh = read_worker_confinement(
                ctx,
                identity,
                reads,
                deadline,
                ledger_waited,
                &mut decoded.phase_trace,
            );
            let read = if let Some(cancel) = ledger_cancel {
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => None,
                    read = refresh => Some(read),
                }
            } else {
                Some(refresh.await)
            };
            decoded.confinement = read;
            Ready {
                frame: decoded,
                step_resume: None,
                ledger_waited,
            }
        });
        if let Some((old, _)) = self.pending.insert(key, (handle, admission)) {
            old.abort();
        }
        Ok(())
    }

    /// Hold `decoded` until the root's database open finishes or the wait
    /// budget ends. With `any_command` false the wait ends as soon as `name`
    /// no longer needs to wait for persistence; with it true (calls whose
    /// saved confinement must be read first) the wait lasts until the open
    /// itself finishes, whatever tool `name` is.
    fn wait(
        &mut self,
        decoded: DecodedFrame,
        route: RouteChannel,
        ctx: &Arc<AppContext>,
        name: String,
        deadline_ms: Option<u64>,
        any_command: bool,
    ) -> Result<(), DecodedFrame> {
        // A caller may shorten the wait with an absolute Unix-millisecond
        // deadline. The bash timeout limits command execution, not the wait
        // for permission to admit the command.
        let mut deadline = wait_deadline(&decoded, deadline_ms);
        if matches!(
            name.as_str(),
            "tool.catalog" | "grants.list" | "grants.revoke"
        ) {
            // Catalog/grant callers have a short transport budget. Resume after
            // it expires so an unfinished aft.db open can be refused without
            // another synchronous open wait on an executor worker.
            deadline = deadline.min(decoded.phase_trace.received_at() + Duration::from_secs(2));
        }
        self.wait_with_deadline((decoded, None), route, ctx, name, deadline, any_command)
    }

    fn wait_with_deadline(
        &mut self,
        (mut decoded, step_resume): (DecodedFrame, Option<step_order::Resume>),
        route: RouteChannel,
        ctx: &Arc<AppContext>,
        name: String,
        deadline: Instant,
        any_command: bool,
    ) -> Result<(), DecodedFrame> {
        // A root reported as initializing always has its open staged or
        // running. Hand a staged open to the database-open thread now rather
        // than trusting that the bind's dispatch or the configure tail will
        // get to it soon: the tail can be queued behind other roots for
        // minutes, and a missed dispatch must not leave this root refusing
        // mutations indefinitely. A no-op when the open is already running.
        crate::database_open::dispatch(ctx);
        if self.pending.len() >= MAX_WAITERS {
            return Err(decoded);
        }
        let key = (route, decoded.frame.header.corr);
        let admission = AdmissionWait::from_decoded(&decoded, &name);
        let ctx = Arc::clone(ctx);
        decoded.phase_trace.begin_pre_dispatch_wait("database_open");
        let handle = self.tasks.spawn(async move {
            if any_command {
                ctx.wait_for_database_open(deadline).await;
            } else {
                ctx.wait_for_database_runtime(&name, deadline).await;
            }
            #[cfg(feature = "test-timing-hooks")]
            if name == "bg_events" {
                // Pause a resumed subscription without holding configure's
                // maintenance job, so route reclamation can finish first.
                if let Some(gate) = std::env::var_os("AFT_TEST_BG_EVENTS_DATABASE_RESUME_GATE")
                    .map(std::path::PathBuf::from)
                {
                    let deadline = Instant::now() + Duration::from_secs(30);
                    while gate.exists() {
                        assert!(
                            Instant::now() < deadline,
                            "bg_events resume gate not released"
                        );
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                }
            }
            Ready::before_ledger(decoded, step_resume)
        });
        if let Some((old, _)) = self.pending.insert(key, (handle, Some(admission))) {
            old.abort();
        }
        Ok(())
    }

    #[cfg(any(test, feature = "test-hooks"))]
    pub async fn next(&mut self) -> DecodedFrame {
        self.next_with_step().await.frame
    }

    pub(super) async fn next_with_step(&mut self) -> Ready {
        loop {
            match self.tasks.join_next_with_id().await {
                Some(Ok((id, ready))) => {
                    let header = &ready.frame.frame.header;
                    let key = (route_key(header.channel, header.epoch), header.corr);
                    // A completed task can survive abort in the JoinSet. Only
                    // the currently tracked task may resume this correlation.
                    if !self
                        .pending
                        .get(&key)
                        .is_some_and(|(handle, _)| handle.id() == id)
                    {
                        continue;
                    }
                    self.pending.remove(&key);
                    return ready;
                }
                Some(Err(_)) => continue,
                None => std::future::pending::<()>().await,
            }
        }
    }

    pub(super) fn cancel(&mut self, route: RouteChannel, corr: u64) -> Option<RequestFrameMeta> {
        let (handle, meta) = self.pending.remove(&(route, corr))?;
        handle.abort();
        meta.map(|wait| wait.meta)
    }

    pub(super) fn stop_for_owner(
        &mut self,
        owner: &cortexkit_role_tool_provider::stop_session::SessionKey,
    ) -> Vec<(RouteChannel, u64, RequestFrameMeta)> {
        let keys: Vec<_> = self
            .pending
            .iter()
            .filter_map(|(&key, (_, wait))| {
                (wait.as_ref()?.stop_owner.as_ref() == Some(owner)).then_some(key)
            })
            .collect();
        keys.into_iter()
            .filter_map(|(route, corr)| self.cancel(route, corr).map(|meta| (route, corr, meta)))
            .collect()
    }

    pub(super) fn held_since(&self) -> Vec<Instant> {
        self.pending
            .values()
            .filter_map(|(_, wait)| wait.as_ref().map(|wait| wait.held_since))
            .collect()
    }

    pub(super) fn drain_for_module_drain(&mut self) -> Result<Vec<Frame>, SubcError> {
        self.tasks.abort_all();
        self.pending
            .drain()
            .filter_map(|(_, (task, wait))| {
                task.abort();
                wait.map(|wait| wait.draining_frame())
            })
            .collect()
    }
}

async fn wait_for_policy_permit(
    reads: Arc<tokio::sync::Semaphore>,
    deadline: Instant,
) -> Result<tokio::sync::OwnedSemaphorePermit, &'static str> {
    let deadline = tokio::time::Instant::from_std(deadline);
    if deadline <= tokio::time::Instant::now() {
        return Err("policy read deadline expired before acquiring a reader permit");
    }
    match tokio::time::timeout_at(deadline, reads.acquire_owned()).await {
        Ok(Ok(permit)) if tokio::time::Instant::now() < deadline => Ok(permit),
        Ok(Err(_)) => Err("policy reader semaphore is closed"),
        Ok(Ok(_)) | Err(_) => Err("policy read deadline expired waiting for a reader permit"),
    }
}

fn confinement_unavailable(
    identity: &RouteIdentity,
    refresh_after_ledger: bool,
    path: &'static str,
    cause: impl std::fmt::Display,
) -> remote_policy::CarriedConfinement {
    let stage = if refresh_after_ledger {
        "carried unconfined answer invalidated during ledger admission"
    } else {
        "initial confinement read"
    };
    remote_policy::CarriedConfinement::unavailable(
        &identity.session,
        path,
        format_args!("{stage}: {cause}"),
    )
}

async fn read_worker_confinement(
    ctx: Arc<AppContext>,
    identity: RouteIdentity,
    reads: Arc<tokio::sync::Semaphore>,
    deadline: Instant,
    ledger_waited: bool,
    trace: &mut PhaseTrace,
) -> remote_policy::CarriedConfinement {
    if remote_policy::awaits_policy_store(&ctx, &identity) {
        crate::database_open::dispatch(&ctx);
        ctx.wait_for_database_open(deadline).await;
        if ctx.database_runtime_initializing() {
            return confinement_unavailable(
                &identity,
                ledger_waited,
                "read_confinement.open",
                "deadline expired waiting for aft.db to open",
            );
        }
    }
    let permit = match wait_for_policy_permit(reads, deadline).await {
        Ok(permit) => permit,
        Err(cause) => {
            return confinement_unavailable(
                &identity,
                ledger_waited,
                "read_confinement.permit",
                cause,
            )
        }
    };
    if let Some(read) = remote_policy::CarriedConfinement::from_memory(&ctx, &identity) {
        return read;
    }
    let read_identity = identity.clone();
    let read = tokio::time::timeout_at(
        tokio::time::Instant::from_std(deadline),
        tokio::task::spawn_blocking(move || {
            // A cancelled or timed-out waiter cannot stop this blocking read.
            // Count it until it finishes, even if it is waiting for aft.db.
            let _permit = permit;
            timing::measure(|| remote_policy::CarriedConfinement::read(&ctx, &read_identity))
        }),
    )
    .await;
    match read {
        Ok(Ok((read, timing))) => {
            timing.record(
                trace,
                "confinement_worker",
                "confinement_db_slot",
                "confinement_db_lock",
            );
            read
        }
        Ok(Err(error)) => {
            confinement_unavailable(&identity, ledger_waited, "read_confinement.worker", error)
        }
        Err(error) => confinement_unavailable(
            &identity,
            ledger_waited,
            "read_confinement.read_deadline",
            error,
        ),
    }
}

fn keyed_wait_deadline(decoded: &DecodedFrame) -> Instant {
    // Anchor the caller's deadline at receipt so a resumed call cannot move
    // the timeout by translating it with a fresh wall-clock sample.
    let received_at = decoded.phase_trace.received_at();
    let Some(unix_ms) = decoded
        .body()
        .ok()
        .and_then(|body| body.get("deadline_ms"))
        .and_then(Value::as_u64)
    else {
        return decoded.phase_trace.wait_budget_start() + WAIT_BUDGET;
    };
    let remaining = unix_ms.saturating_sub(decoded.phase_trace.received_at_unix_ms());
    received_at
        .checked_add(Duration::from_millis(remaining))
        .unwrap_or(received_at)
}

fn wait_deadline(decoded: &DecodedFrame, deadline_ms: Option<u64>) -> Instant {
    let mut deadline = decoded.phase_trace.wait_budget_start() + WAIT_BUDGET;
    if let Some(epoch_ms) = deadline_ms {
        let remaining = Duration::from_millis(
            epoch_ms.saturating_sub(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis()
                    .min(u64::MAX as u128) as u64,
            ),
        );
        deadline = deadline.min(Instant::now() + remaining.min(WAIT_BUDGET));
    }
    deadline
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn keyed_wait_deadline_stays_anchored_at_receipt() {
        let received_at = tokio::time::Instant::now().into_std();
        let receipt_unix_ms = 1_000_000;
        let budget = Duration::from_secs(2);
        let decoded = DecodedFrame {
            parsed_body: Default::default(),
            confinement: None,
            launch_restore: None,
            codemode_policies: None,
            frame: Frame::build(
                FrameType::Request,
                control_flags(),
                41,
                1,
                7,
                serde_json::to_vec(&json!({"deadline_ms": receipt_unix_ms + 2_000})).unwrap(),
            )
            .unwrap(),
            phase_trace: PhaseTrace::new_with_receipt_clock(received_at, receipt_unix_ms),
        };
        let deadline = received_at + budget;
        assert_eq!(keyed_wait_deadline(&decoded), deadline);
        tokio::time::advance(Duration::from_secs(3)).await;
        assert_eq!(keyed_wait_deadline(&decoded), deadline);
        assert!(tokio::time::Instant::from_std(deadline) < tokio::time::Instant::now());
    }

    #[tokio::test(start_paused = true)]
    async fn wait_budgets_start_after_a_build_job_was_held_for_its_step() {
        let received_at = tokio::time::Instant::now().into_std();
        let held = Duration::from_secs(60);
        let mut decoded = DecodedFrame {
            parsed_body: Default::default(),
            confinement: None,
            launch_restore: None,
            codemode_policies: None,
            frame: Frame::build(
                FrameType::Request,
                control_flags(),
                41,
                1,
                7,
                b"{}".to_vec(),
            )
            .unwrap(),
            phase_trace: PhaseTrace::new(received_at),
        };
        for start in [received_at, received_at + held] {
            assert_eq!(keyed_wait_deadline(&decoded), start + WAIT_BUDGET);
            assert_eq!(wait_deadline(&decoded, None), start + WAIT_BUDGET);
            decoded.phase_trace.note_step_wait(held);
        }
    }

    #[tokio::test]
    async fn module_drain_counts_and_answers_database_admission_waits() {
        let (_dir, root) = test_support::test_root("drain-database-waits");
        let ctx = test_support::test_ctx();
        ctx.mark_database_runtime_initializing_for_test();
        let executor = Executor::new();
        executor.register_actor(root.clone(), ctx);
        let route = route_key(42, 1);
        let routes = HashMap::from([(route, test_support::route_identity(&root, "session"))]);
        let decoded = DecodedFrame {
            parsed_body: Default::default(),
            confinement: None,
            launch_restore: None,
            codemode_policies: None,
            frame: Frame::build(
                FrameType::Request,
                control_flags(),
                42,
                1,
                7,
                serde_json::to_vec(&json!({"name":"bash","arguments":{}})).unwrap(),
            )
            .unwrap(),
            phase_trace: PhaseTrace::new(Instant::now()),
        };
        let mut waits = DatabaseWaits::default();
        assert!(waits.defer(decoded, &routes, &executor).is_ok());
        let (edge, _) = tool_provider::LedgerEdge::new();
        let census = drain::held_request_census(
            &Arc::default(),
            &PendingSubcResponses::default(),
            &DispatchPathMetrics::new(),
            &HashMap::new(),
            &HashMap::new(),
            &HashMap::new(),
            0,
            &waits,
            &edge,
        );
        assert_eq!(census.total(), 1);
        let frames = waits.drain_for_module_drain().unwrap();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].header.corr, 7);
        let body: Value = serde_json::from_slice(&frames[0].body).unwrap();
        assert_eq!(body["code"], "module_reloading");
        assert!(waits.pending.is_empty());
        assert!(waits.cancel(route, 7).is_none());
    }

    #[tokio::test]
    async fn bg_events_subscriptions_skip_database_initialization() {
        let (_dir, root) = test_support::test_root("bg-events-database-waits");
        let ctx = test_support::test_ctx();
        ctx.mark_database_runtime_initializing_for_test();
        let executor = Executor::new();
        assert!(executor.register_actor(root.clone(), Arc::clone(&ctx)));
        let routes = [121, 122]
            .into_iter()
            .map(|channel| {
                (
                    route_key(channel, 1),
                    test_support::route_identity(&root, "session"),
                )
            })
            .collect();
        let mut waits = DatabaseWaits::default();
        for channel in [121, 122] {
            let decoded = DecodedFrame {
                parsed_body: Default::default(),
                confinement: None,
                launch_restore: None,
                codemode_policies: None,
                frame: Frame::build(
                    FrameType::Request,
                    control_flags(),
                    channel,
                    1,
                    950,
                    serde_json::to_vec(&json!({"op": "bg_events"})).unwrap(),
                )
                .unwrap(),
                phase_trace: PhaseTrace::new(Instant::now()),
            };
            assert!(
                waits.defer(decoded, &routes, &executor).is_err(),
                "bg_events on channel {channel} must reach its inline subscription handler"
            );
        }
        assert!(waits.is_empty());
        assert!(ctx.database_runtime_initializing());
        assert!(ctx.database_runtime_pending("unclassified_test_operation"));
    }

    #[tokio::test]
    async fn stale_database_completion_cannot_remove_replacement_waiter() {
        let route = route_key(42, 1);
        let decoded = DecodedFrame {
            parsed_body: Default::default(),
            confinement: None,
            launch_restore: None,
            codemode_policies: None,
            frame: Frame::build(FrameType::Request, control_flags(), 42, 1, 1, Vec::new()).unwrap(),
            phase_trace: PhaseTrace::new(Instant::now()),
        };
        let mut waits = DatabaseWaits::default();
        let admission = AdmissionWait::from_decoded(&decoded, "bash");
        let old = waits
            .tasks
            .spawn(async move { Ready::before_ledger(decoded, None) });
        tokio::task::yield_now().await;
        assert!(old.is_finished());
        let replacement = waits.tasks.spawn(std::future::pending());
        waits
            .pending
            .insert((route, 1), (replacement, Some(admission)));
        old.abort();
        assert!(
            tokio::time::timeout(Duration::from_millis(10), waits.next())
                .await
                .is_err()
        );
        assert!(waits.cancel(route, 1).is_some());
    }

    #[tokio::test]
    async fn bash_status_waits_for_database_initialization_but_not_failure() {
        let (_dir, root) = test_support::test_root("bash-status-database-waits");
        let ctx = test_support::test_ctx();
        ctx.mark_database_runtime_initializing_for_test();
        let executor = Executor::new();
        assert!(executor.register_actor(root.clone(), Arc::clone(&ctx)));
        let route = route_key(42, 1);
        let routes = HashMap::from([(route, test_support::route_identity(&root, "test"))]);
        let frame = |name: &str, corr, deadline_ms| DecodedFrame {
            parsed_body: Default::default(),
            confinement: None,
            launch_restore: None,
            codemode_policies: None,
            frame: Frame::build(
                FrameType::Request,
                control_flags(),
                42,
                1,
                corr,
                serde_json::to_vec(&json!({
                    "name": name, "arguments": {}, "deadline_ms": deadline_ms,
                }))
                .unwrap(),
            )
            .unwrap(),
            phase_trace: PhaseTrace::new(Instant::now()),
        };
        let mut waits = DatabaseWaits::default();
        for name in ["bash_status", "aft_bash_status"] {
            assert!(waits
                .defer(frame(name, 1, None::<u64>), &routes, &executor)
                .is_ok());
            assert!(
                tokio::time::timeout(Duration::from_millis(30), waits.next())
                    .await
                    .is_err()
            );
            assert!(waits.cancel(route, 1).is_some());
        }

        // An expired caller deadline releases the request even if the open
        // never finishes; the handler can then try its finished-bundle fallback.
        assert!(waits
            .defer(frame("bash_status", 2, Some(0)), &routes, &executor)
            .is_ok());
        let resumed = tokio::time::timeout(Duration::from_secs(30), waits.next())
            .await
            .unwrap();
        assert_eq!(resumed.frame.header.corr, 2);
        assert!(ctx.database_runtime_pending("bash_status"));
        assert!(ctx
            .database_runtime_refusal("status", "bash_status")
            .is_none());

        assert!(waits
            .defer(frame("bash_status", 3, None), &routes, &executor)
            .is_ok());
        ctx.finish_database_runtime_error("database cannot open".into(), false);
        let resumed = tokio::time::timeout(Duration::from_secs(30), waits.next())
            .await
            .unwrap();
        assert_eq!(resumed.frame.header.corr, 3);
        assert!(ctx
            .database_runtime_refusal("status", "bash_status")
            .is_none());
        assert!(waits
            .defer(frame("bash_status", 4, None), &routes, &executor)
            .is_err());
        assert!(waits.is_empty());
    }

    /// A scoped worker route on `root` whose saved confinement lives in
    /// aft.db, and an unscoped head route on the same root.
    fn scoped_worker_and_head(root: &ProjectRootId) -> (RouteIdentity, RouteIdentity) {
        let unscoped = test_support::route_identity(root, "head");
        let scope: subc_protocol::scope::ScopeStamp = serde_json::from_value(json!({
            "owner": {"kind": "direct"}, "ref": "worker-scope", "scope_epoch": 1,
            "kind": "worker", "owner_authorized": true,
        }))
        .unwrap();
        let worker = RouteIdentity::new(Arc::new(RouteIdentityData {
            output_scope: Default::default(),
            root: root.clone(),
            project_root: unscoped.project_root.clone(),
            harness: unscoped.harness.clone(),
            session: "worker".into(),
            role: tool_provider::RouteRole::Legacy,
            trust: BindTrust::FirstParty,
            spawn_principal: unscoped.spawn_principal.clone(),
            consumer_elicitation_capable: false,
            held_reply: false,
            held_update: false,
            call_keepalive: false,
            call_yield: false,
            held_release: false,
            tool_result_body: false,
            disabled_tools: Arc::default(),
            scope: Some(scope),
            call_mode: subc_protocol::call_mode::CallMode::Classic,
            run_scope: OnceLock::new(),
            made_tool_call: AtomicBool::new(false),
            run_owner: None,
        }));
        assert!(remote_policy::key(&worker, Some("worker")).is_some());
        (worker, unscoped)
    }

    fn head_catalog(
        root: &ProjectRootId,
        deadline_ms: Option<u64>,
    ) -> (RouteIdentity, DecodedFrame) {
        let (mut head, _) = scoped_worker_and_head(root);
        let scope = Arc::get_mut(&mut head.0).unwrap().scope.as_mut().unwrap();
        scope.kind = subc_protocol::scope::ScopeKind::Head;
        scope.owner = Principal::Reserved {
            module_id: "prefrontal".into(),
        };
        if let AuthenticatedPrincipal::RouteBind { principal_id, .. } =
            &mut Arc::get_mut(&mut head.0).unwrap().spawn_principal
        {
            *principal_id = Some("reserved:prefrontal".into());
        }
        let decoded = DecodedFrame {
            parsed_body: Default::default(),
            confinement: None,
            launch_restore: None,
            codemode_policies: None,
            frame: Frame::build(
                FrameType::Request,
                control_flags(),
                43,
                1,
                7,
                serde_json::to_vec(&json!({
                    "op": "tool.catalog", "preset": "head", "params": {"mode": "ask"},
                    "deadline_ms": deadline_ms,
                }))
                .unwrap(),
            )
            .unwrap(),
            phase_trace: PhaseTrace::new(Instant::now()),
        };
        (head, decoded)
    }

    async fn head_catalog_reply(
        decoded: DecodedFrame,
        identity: RouteIdentity,
        executor: &Arc<Executor>,
    ) -> Frame {
        let (writer, mut replies) = mpsc::channel(8);
        let body = decoded.body().unwrap().clone();
        submit_provider_read(
            &writer,
            &decoded.frame,
            identity,
            executor,
            &Arc::default(),
            &Arc::new(DispatchPathMetrics::new()),
            "tool.catalog",
            body,
            decoded.phase_trace,
            test_support::test_request_meta(),
        )
        .await
        .unwrap();
        tokio::time::timeout(Duration::from_secs(30), replies.recv())
            .await
            .expect("catalog reply")
            .unwrap()
            .frame
    }

    #[tokio::test]
    async fn head_catalog_waits_for_database_and_persists_mode() {
        use std::future::Future;
        let (dir, root) = test_support::test_root("head-catalog-database-wait");
        // Open the fixture database before starting the request's admission
        // clock. Install the handle only after the request is waiting.
        let opened_db = Arc::new(crate::db::DbMutex::new(
            crate::db::open(&dir.path().join("aft.db")).unwrap(),
        ));
        let ctx = test_support::test_ctx();
        // Bind acknowledges a configured root before the deferred open installs
        // its handle. Hold that state explicitly, without racing a real open.
        ctx.mark_database_runtime_initializing_for_test();
        assert!(ctx.db().is_none());
        let executor = Arc::new(Executor::new());
        assert!(executor.register_actor(root.clone(), ctx.clone()));
        let (head, decoded) = head_catalog(&root, None);
        let routes = HashMap::from([(route_key(43, 1), head.clone())]);
        let mut waits = DatabaseWaits::default();
        let decoded = match waits.defer(decoded, &routes, &executor) {
            Ok(()) => {
                let resumed = waits.next();
                tokio::pin!(resumed);
                tokio::task::yield_now().await;
                std::future::poll_fn(|cx| {
                    assert!(
                        resumed.as_mut().poll(cx).is_pending(),
                        "catalog resumed before database open"
                    );
                    std::task::Poll::Ready(())
                })
                .await;
                ctx.set_db(opened_db);
                ctx.finish_database_runtime(Ok(()));
                resumed.await
            }
            Err(decoded) => decoded,
        };
        let reply = head_catalog_reply(decoded, head.clone(), &executor).await;
        assert_eq!(
            reply.header.ty,
            FrameType::Response,
            "{}",
            String::from_utf8_lossy(&reply.body)
        );
        let db = ctx.db().expect("successful catalog requires persistence");
        let conn = db.lock().unwrap();
        let key = access_grants::policy_scope_key(&head);
        assert!(crate::db::access_grants::is_head(&conn, &key).unwrap());
        assert_eq!(
            crate::db::access_grants::mode(&conn, &key, crate::config::OutsideProject::Allow)
                .unwrap(),
            crate::access_policy::ApprovalMode::Ask
        );
    }

    #[tokio::test]
    async fn rich_ui_preset_writer_catalog_waits_for_open_then_records_without_refetch() {
        use std::future::Future;
        for preset in ["worker", "reader"] {
            let (dir, root) = test_support::test_root("preset-catalog-database-wait");
            let ctx = test_support::test_ctx();
            ctx.mark_database_runtime_initializing_for_test();
            // Open the fixture database before the request's admission clock
            // starts (the frame below records when it was received). Install
            // the handle only after the request is waiting.
            let opened_db = Arc::new(crate::db::DbMutex::new(
                crate::db::open(&dir.path().join("aft.db")).unwrap(),
            ));
            let executor = Arc::new(Executor::new());
            assert!(executor.register_actor(root.clone(), ctx.clone()));
            let (mut identity, mut decoded) = head_catalog(&root, None);
            let data = Arc::get_mut(&mut identity.0).unwrap();
            data.role = tool_provider::RouteRole::ToolProviderV1;
            if preset == "worker" {
                data.scope.as_mut().unwrap().kind = subc_protocol::scope::ScopeKind::Worker;
            }
            if let AuthenticatedPrincipal::RouteBind { principal_id, .. } =
                &mut data.spawn_principal
            {
                *principal_id = Some("reserved:broca".into());
            }
            decoded.frame = Frame::build(
                FrameType::Request,
                control_flags(),
                43,
                1,
                7,
                serde_json::to_vec(&json!({"op":"tool.catalog","preset":preset})).unwrap(),
            )
            .unwrap();
            let routes = HashMap::from([(route_key(43, 1), identity.clone())]);
            let mut waits = DatabaseWaits::default();
            assert!(
                waits.defer(decoded, &routes, &executor).is_ok(),
                "{preset} catalog must wait"
            );
            let resumed = waits.next();
            tokio::pin!(resumed);
            tokio::task::yield_now().await;
            std::future::poll_fn(|cx| {
                assert!(
                    resumed.as_mut().poll(cx).is_pending(),
                    "catalog resumed before open"
                );
                std::task::Poll::Ready(())
            })
            .await;
            ctx.set_db(opened_db);
            ctx.finish_database_runtime(Ok(()));
            let reply = head_catalog_reply(resumed.await, identity.clone(), &executor).await;
            assert_eq!(
                reply.header.ty,
                FrameType::Response,
                "{}",
                String::from_utf8_lossy(&reply.body)
            );
            let key = remote_policy::session_preset_key(&identity, preset).unwrap();
            assert_eq!(
                crate::db::rich_ui::session_presets(&ctx.db().unwrap().lock().unwrap(), &key)
                    .unwrap(),
                [preset]
            );
        }
    }

    #[tokio::test]
    async fn head_catalog_database_deadline_and_failure_are_retryable() {
        let (_dir, root) = test_support::test_root("head-catalog-database-refusal");
        let ctx = test_support::test_ctx();
        ctx.mark_database_runtime_initializing_for_test();
        let executor = Arc::new(Executor::new());
        assert!(executor.register_actor(root.clone(), ctx.clone()));
        for code in ["database_initializing", "database_unavailable"] {
            let (head, decoded) = head_catalog(&root, Some(0));
            let routes = HashMap::from([(route_key(43, 1), head.clone())]);
            let mut waits = DatabaseWaits::default();
            let decoded = match waits.defer(decoded, &routes, &executor) {
                Ok(()) => waits.next().await,
                Err(decoded) => decoded,
            };
            let reply = head_catalog_reply(decoded, head, &executor).await;
            assert_eq!(reply.header.ty, FrameType::Error);
            let body: Value = serde_json::from_slice(&reply.body).unwrap();
            assert_eq!(body["code"], code, "{body}");
            assert_eq!(body["detail"]["retryable"], true, "{body}");
            assert!(ctx.db().is_none());
            ctx.finish_database_runtime_error("injected database busy failure".into(), true);
        }
    }

    #[tokio::test]
    async fn catalog_database_requirement_tracks_access_settings_not_head_worker_previews() {
        let (_dir, root) = test_support::test_root("head-catalog-database-parameters");
        let ctx = test_support::test_ctx();
        ctx.mark_database_runtime_initializing_for_test();
        let executor = Arc::new(Executor::new());
        assert!(executor.register_actor(root.clone(), ctx.clone()));
        for (preset, params, needs_database) in [
            ("head", json!({"mode": "ask"}), true),
            ("worker", json!({"allow_paths": []}), true),
            ("worker", json!({"mode": "ask"}), false),
            ("worker", json!({"remote_exec": {"enabled": false}}), false),
            ("head", json!({}), false),
        ] {
            let (head, mut decoded) = head_catalog(&root, None);
            let body = json!({"op": "tool.catalog", "preset": preset, "params": params});
            decoded.frame = Frame::build(
                FrameType::Request,
                control_flags(),
                43,
                1,
                7,
                serde_json::to_vec(&body).unwrap(),
            )
            .unwrap();
            let routes = HashMap::from([(route_key(43, 1), head.clone())]);
            let mut waits = DatabaseWaits::default();
            match waits.defer(decoded, &routes, &executor) {
                Ok(()) => assert!(needs_database, "preview waited for persistence: {body}"),
                Err(decoded) => {
                    assert!(
                        !needs_database,
                        "access settings bypassed persistence: {body}"
                    );
                    let reply = head_catalog_reply(decoded, head, &executor).await;
                    assert_eq!(
                        reply.header.ty,
                        FrameType::Response,
                        "{}",
                        String::from_utf8_lossy(&reply.body)
                    );
                }
            }
            assert!(ctx.db().is_none());
        }
    }

    #[tokio::test]
    async fn scoped_worker_calls_wait_for_opening_database_then_run_unconfined() {
        let (dir, root) = test_support::test_root("confine-database-waits");
        let ctx = test_support::test_ctx();
        ctx.mark_database_runtime_initializing_for_test();
        let executor = Executor::new();
        assert!(executor.register_actor(root.clone(), Arc::clone(&ctx)));
        let (worker, unscoped) = scoped_worker_and_head(&root);
        let (scoped_route, unscoped_route) = (route_key(43, 1), route_key(42, 1));
        let routes = HashMap::from([(scoped_route, worker.clone()), (unscoped_route, unscoped)]);
        let frame = |channel: u16, corr, body: Value| DecodedFrame {
            parsed_body: Default::default(),
            confinement: None,
            launch_restore: None,
            codemode_policies: None,
            frame: Frame::build(
                FrameType::Request,
                control_flags(),
                channel,
                1,
                corr,
                serde_json::to_vec(&body).unwrap(),
            )
            .unwrap(),
            phase_trace: PhaseTrace::new(Instant::now()),
        };
        let read = json!({"name": "read", "preset": "worker", "arguments": {"path": "a"}});
        let mut waits = DatabaseWaits::default();
        // Read-only tools never waited for the database, and still do not on
        // a route that can hold no saved confinement.
        assert!(waits
            .defer(frame(42, 1, read.clone()), &routes, &executor)
            .is_err());
        assert!(waits
            .defer(
                frame(43, 2, json!({"op": "tool.withdraw"})),
                &routes,
                &executor
            )
            .is_err());
        assert!(waits.defer(frame(43, 3, read), &routes, &executor).is_ok());
        assert!(waits
            .defer(
                frame(43, 4, json!({"op": "tool.catalog", "preset": "worker"})),
                &routes,
                &executor
            )
            .is_ok());
        assert!(
            tokio::time::timeout(Duration::from_millis(30), waits.next())
                .await
                .is_err(),
            "a scoped call resumed before the database opened"
        );
        ctx.set_db(Arc::new(crate::db::DbMutex::new(
            crate::db::open(&dir.path().join("aft.db")).unwrap(),
        )));
        ctx.finish_database_runtime(Ok(()));
        let mut resumed = Vec::new();
        for _ in 0..2 {
            let decoded = tokio::time::timeout(Duration::from_secs(30), waits.next())
                .await
                .unwrap();
            resumed.push(decoded.frame.header.corr);
        }
        resumed.sort_unstable();
        assert_eq!(resumed, [3, 4]);
        // Once open, the saved policy answers: this worker never asked for
        // confinement, so its read is admitted as before.
        assert!(!remote_policy::admit_confined(&ctx, &worker, "read").unwrap());
        assert!(waits.is_empty());
    }

    #[tokio::test]
    async fn codemode_saved_policies_wait_off_the_frame_loop() {
        let (dir, root) = test_support::test_root("codemode-policy-held-lock");
        let ctx = test_support::test_ctx();
        ctx.set_db(Arc::new(crate::db::DbMutex::new(
            crate::db::open(&dir.path().join("aft.db")).unwrap(),
        )));
        let executor = Executor::new();
        assert!(executor.register_actor(root.clone(), Arc::clone(&ctx)));
        let (worker, head) = scoped_worker_and_head(&root);
        let candidates = vec![worker, head];
        let db = ctx.db().unwrap();
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let holder = std::thread::spawn(move || {
            let _conn = db.lock().unwrap();
            held_tx.send(()).unwrap();
            let _ = release_rx.recv_timeout(Duration::from_secs(5));
        });
        held_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let mut waits = DatabaseWaits::default();
        let started = Instant::now();
        assert!(waits
            .read_codemode_policies(
                policy_read_frame(1, crate::bash_background::persistence::unix_millis() + 5000),
                candidates.clone(),
                &executor,
            )
            .is_ok());
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(
            tokio::time::timeout(Duration::from_millis(100), waits.next())
                .await
                .is_err()
        );
        release_tx.send(()).unwrap();
        holder.join().unwrap();
        let resumed = tokio::time::timeout(Duration::from_secs(5), waits.next())
            .await
            .unwrap();
        let Some(Ok(policies)) = resumed.codemode_policies.and_then(|read| read.policies) else {
            panic!("saved policies were not read");
        };
        for candidate in &candidates {
            assert_eq!(
                policies.get(&ctx, candidate),
                Some(Ok(codemode::EffectiveSavedPolicy::default()))
            );
        }
        assert!(waits.is_empty());
    }

    #[tokio::test]
    async fn confinement_read_runs_off_the_frame_loop_and_holds_admission_until_it_finishes() {
        use crate::run_tool_call::ToolCallEgressTiming;

        let (dir, root) = test_support::test_root("confine-read-held-lock");
        let ctx = test_support::test_ctx();
        ctx.set_db(Arc::new(crate::db::DbMutex::new(
            crate::db::open(&dir.path().join("aft.db")).unwrap(),
        )));
        let executor = Executor::new();
        assert!(executor.register_actor(root.clone(), Arc::clone(&ctx)));
        let (worker, _) = scoped_worker_and_head(&root);
        let db = ctx.db().unwrap();
        // Saved straight into aft.db, as a catalog fetch in an earlier process
        // would have left it, so memory does not know this worker is confined.
        crate::exec_remote::persistence::freeze(
            &db.lock().unwrap(),
            &remote_policy::key(&worker, Some("worker")).unwrap(),
            &crate::exec_remote::FrozenParams {
                confine: Some(crate::exec_remote::RootConfinement::Root),
                ..Default::default()
            },
            crate::bash_background::persistence::unix_millis(),
            || {},
        )
        .unwrap();
        assert!(remote_policy::confinement_from_memory(&ctx, &worker).is_none());
        let routes = HashMap::from([(route_key(43, 1), worker.clone())]);
        let frame = |corr, body: Value| DecodedFrame {
            parsed_body: Default::default(),
            confinement: None,
            launch_restore: None,
            codemode_policies: None,
            frame: Frame::build(
                FrameType::Request,
                control_flags(),
                43,
                1,
                corr,
                serde_json::to_vec(&body).unwrap(),
            )
            .unwrap(),
            phase_trace: PhaseTrace::new(Instant::now()),
        };

        // Hold the aft.db lock on another thread, as a catalog job's policy
        // freeze does while SQLite waits for its write lock. The holder lets
        // go on its own after a bound, so code that blocks on the lock fails
        // the timing checks below instead of hanging the test.
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let holder_db = Arc::clone(&db);
        let holder = std::thread::spawn(move || {
            let _conn = holder_db.lock().unwrap();
            held_tx.send(()).unwrap();
            let _ = release_rx.recv_timeout(Duration::from_secs(5));
        });
        held_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let started = Instant::now();
        // Frame-loop admission never reads aft.db itself: with no read result
        // it refuses at once instead of waiting, or running the call unconfined.
        assert_eq!(
            remote_policy::admit_confined_on_frame_loop(&ctx, &worker, "read", None)
                .unwrap_err()
                .code,
            "confine_policy_unavailable"
        );
        let mut waits = DatabaseWaits::default();
        // A catalog fetch reads the policy on the executor, not here.
        assert!(waits
            .read_confinement(
                frame(1, json!({"op": "tool.catalog", "preset": "worker"})),
                &routes,
                &executor
            )
            .is_err());
        let bash = json!({"name": "bash", "preset": "worker", "arguments": {"command": "true"}});
        let mut bash = frame(2, bash);
        bash.phase_trace.mark_dispatch_poll();
        assert!(waits.read_confinement(bash, &routes, &executor).is_ok());
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "frame-loop admission waited {:?} for the held aft.db lock",
            started.elapsed()
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(100), waits.next())
                .await
                .is_err(),
            "a call resumed before its confinement could be read"
        );
        release_tx.send(()).unwrap();
        holder.join().unwrap();
        let resumed = tokio::time::timeout(Duration::from_secs(5), waits.next())
            .await
            .unwrap();
        assert_eq!(resumed.frame.header.corr, 2);
        assert_eq!(
            resumed.confinement.as_ref().map(|read| &read.read),
            Some(&Ok(true))
        );
        let mut trace = resumed.phase_trace;
        trace.mark_dispatch_poll();
        trace.mark_executor_submitted();
        trace.mark_job_admitted();
        trace.mark_provider_read_done();
        let now = Instant::now();
        let phases = trace
            .finish(ToolCallEgressTiming {
                enqueued: now,
                dequeued: now,
                write_started: now,
                write_finished: now,
                frame_bytes: 0,
                queue_depth: 0,
                writer_active_at_enqueue: false,
                writer_queue_was_full: false,
                reserve_timeouts: 0,
                prepare_cpu: None,
            })
            .unwrap();
        let _ = crate::logging::take_slow_tool_call_logs_for_test();
        crate::logging::note_tool_call_trace(
            "read",
            "held-confinement",
            root.as_path(),
            (43, 1),
            2,
            phases,
            crate::logging::ToolCallCaller::Agent,
        );
        let lines = crate::logging::take_slow_tool_call_logs_for_test();
        let [line] = lines.as_slice() else {
            panic!("expected one slow tool log, got {lines:?}");
        };
        let stages = line
            .split_whitespace()
            .find_map(|field| field.strip_prefix("pre_dispatch_stages_ms="))
            .expect("slow call did not log its admission stages");
        let confinement = stages
            .split(',')
            .find_map(|stage| stage.strip_prefix("confinement:"))
            .expect("slow call did not name the held confinement read");
        assert!(confinement.parse::<f64>().unwrap() >= 100.0, "{line}");
        assert_eq!(
            remote_policy::admit_confined_on_frame_loop(
                &ctx,
                &worker,
                "bash",
                resumed.confinement.as_ref()
            )
            .unwrap_err()
            .code,
            "tool_not_offered_confined"
        );
        // The confined answer is now remembered, so later calls need no read.
        let read = json!({"name": "read", "preset": "worker", "arguments": {"path": "a"}});
        assert!(waits
            .read_confinement(frame(3, read), &routes, &executor)
            .is_err());
        assert!(remote_policy::admit_confined_on_frame_loop(&ctx, &worker, "read", None).unwrap());
        assert!(waits.is_empty());
    }

    #[tokio::test]
    async fn unconfined_worker_is_read_from_aft_db_once_then_answered_from_memory() {
        let (dir, root) = test_support::test_root("unconfined-memo");
        let ctx = test_support::test_ctx();
        ctx.set_db(Arc::new(crate::db::DbMutex::new(
            crate::db::open(&dir.path().join("aft.db")).unwrap(),
        )));
        let executor = Executor::new();
        assert!(executor.register_actor(root.clone(), Arc::clone(&ctx)));
        let (worker, _) = scoped_worker_and_head(&root);
        let routes = HashMap::from([(route_key(43, 1), worker.clone())]);
        let frame = |corr| DecodedFrame {
            parsed_body: Default::default(),
            confinement: None,
            launch_restore: None,
            codemode_policies: None,
            frame: Frame::build(
                FrameType::Request,
                control_flags(),
                43,
                1,
                corr,
                serde_json::to_vec(&json!({
                    "name": "read", "preset": "worker", "arguments": {"path": "a"},
                }))
                .unwrap(),
            )
            .unwrap(),
            phase_trace: PhaseTrace::new(Instant::now()),
        };
        let mut waits = DatabaseWaits::default();
        // The first call reads this worker's policy from aft.db: none saved.
        assert!(waits.read_confinement(frame(1), &routes, &executor).is_ok());
        let resumed = tokio::time::timeout(Duration::from_secs(5), waits.next())
            .await
            .unwrap();
        assert_eq!(
            resumed.confinement.as_ref().map(|read| &read.read),
            Some(&Ok(false))
        );
        assert_eq!(ctx.policy_confinement_reads_for_test(), 1);

        // Hold the aft.db lock, as a catalog fetch saving a worker's policy
        // does while SQLite waits for its write lock. The holder lets go after
        // at most five seconds, so code that blocks on the lock fails the
        // timing check instead of hanging.
        let db = ctx.db().unwrap();
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let holder = std::thread::spawn(move || {
            let _conn = db.lock().unwrap();
            held_tx.send(()).unwrap();
            let _ = release_rx.recv_timeout(Duration::from_secs(5));
        });
        held_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let started = Instant::now();
        // The second call is answered from memory, on the frame loop and on
        // the executor alike, without reading aft.db or waiting for its lock.
        let second = match waits.read_confinement(frame(2), &routes, &executor) {
            Ok(()) => panic!("a remembered unconfined worker was read from aft.db again"),
            Err(decoded) => decoded,
        };
        assert_eq!(
            second.confinement.as_ref().map(|read| &read.read),
            Some(&Ok(false))
        );
        assert!(!remote_policy::admit_confined_on_frame_loop(&ctx, &worker, "bash", None).unwrap());
        assert!(!remote_policy::admit_confined(&ctx, &worker, "bash").unwrap());
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "a remembered unconfined worker waited {:?} for the aft.db lock",
            started.elapsed()
        );
        assert_eq!(ctx.policy_confinement_reads_for_test(), 1);
        release_tx.send(()).unwrap();
        holder.join().unwrap();
        assert!(waits.is_empty());
    }

    fn policy_read_frame(corr: u64, deadline_ms: u64) -> DecodedFrame {
        DecodedFrame {
            parsed_body: Default::default(),
            confinement: None,
            launch_restore: None,
            codemode_policies: None,
            frame: Frame::build(
                FrameType::Request,
                control_flags(),
                43,
                1,
                corr,
                serde_json::to_vec(&json!({"name":"bash", "arguments":{"command":"true"},
                    "preset":"worker", "deadline_ms":deadline_ms}))
                .unwrap(),
            )
            .unwrap(),
            phase_trace: PhaseTrace::new(Instant::now()),
        }
    }

    #[tokio::test]
    async fn confinement_reads_wait_for_a_reader_permit_instead_of_refusing() {
        check_confinement_read_limit(false).await;
    }

    #[tokio::test]
    async fn timed_out_confinement_reads_keep_permits_until_blocking_reads_finish() {
        check_confinement_read_limit(true).await;
    }

    async fn check_confinement_read_limit(after_timeout: bool) {
        let (dir, root) = test_support::test_root("confinement-read-limit");
        let ctx = test_support::test_ctx();
        ctx.set_db(Arc::new(crate::db::DbMutex::new(
            crate::db::open(&dir.path().join("aft.db")).unwrap(),
        )));
        let executor = Executor::new();
        assert!(executor.register_actor(root.clone(), ctx.clone()));
        let (worker, _) = scoped_worker_and_head(&root);
        let routes = HashMap::from([(route_key(43, 1), worker.clone())]);
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let app = ctx.app();
        let holder = std::thread::spawn(move || {
            app.with_database_slot_locked_for_test(|| {
                held_tx.send(()).unwrap();
                let _ = release_rx.recv_timeout(Duration::from_secs(5));
            });
        });
        held_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let mut waits = DatabaseWaits::default();
        let deadline = crate::bash_background::persistence::unix_millis() + 1_000;
        for corr in 0..MAX_CONFINEMENT_READS as u64 {
            let (started_tx, started_rx) = tokio::sync::oneshot::channel();
            ctx.after_next_policy_memory_miss_for_test(move || {
                let _ = started_tx.send(());
            });
            assert!(waits
                .read_confinement(policy_read_frame(corr, deadline), &routes, &executor)
                .is_ok());
            tokio::time::timeout(Duration::from_secs(30), started_rx)
                .await
                .unwrap()
                .unwrap();
        }
        if after_timeout {
            for _ in 0..MAX_CONFINEMENT_READS {
                let decoded = tokio::time::timeout(Duration::from_secs(30), waits.next())
                    .await
                    .unwrap();
                assert_eq!(
                    remote_policy::admit_confined_on_frame_loop(
                        &ctx,
                        &worker,
                        "bash",
                        decoded.confinement.as_ref()
                    )
                    .unwrap_err()
                    .code,
                    "confine_policy_unavailable"
                );
            }
            assert!(waits.pending.is_empty());
        }
        // All reads reached the busy slot. Even after their callers time out,
        // the next call must wait asynchronously rather than add blocking work.
        let (spawned_tx, mut spawned_rx) = tokio::sync::oneshot::channel();
        ctx.after_next_policy_memory_miss_for_test(move || {
            let _ = spawned_tx.send(());
        });
        let started = Instant::now();
        assert!(
            waits
                .read_confinement(
                    policy_read_frame(MAX_CONFINEMENT_READS as u64, deadline + 5_000),
                    &routes,
                    &executor,
                )
                .is_ok(),
            "a full reader pool must not refuse an otherwise valid call"
        );
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(
            tokio::time::timeout(Duration::from_millis(30), &mut spawned_rx)
                .await
                .is_err()
        );
        assert_eq!(waits.confinement_reads.available_permits(), 0);
        release_tx.send(()).unwrap();
        holder.join().unwrap();
        loop {
            let resumed = tokio::time::timeout(Duration::from_secs(5), waits.next())
                .await
                .expect("queued read did not resume after permits were released");
            if resumed.frame.header.corr == MAX_CONFINEMENT_READS as u64 {
                assert!(!remote_policy::admit_confined_on_frame_loop(
                    &ctx,
                    &worker,
                    "bash",
                    resumed.confinement.as_ref(),
                )
                .unwrap());
                break;
            }
        }
        let permits = tokio::time::timeout(
            Duration::from_secs(30),
            waits
                .confinement_reads
                .clone()
                .acquire_many_owned(MAX_CONFINEMENT_READS as u32),
        )
        .await
        .expect("finished reads leaked their permits")
        .unwrap();
        drop(permits);
        assert_eq!(
            waits.confinement_reads.available_permits(),
            MAX_CONFINEMENT_READS
        );
    }

    #[tokio::test(start_paused = true)]
    async fn confinement_read_refuses_only_after_the_reader_permit_wait_expires() {
        let (dir, root) = test_support::test_root("confinement-permit-deadline");
        let ctx = test_support::test_ctx();
        ctx.set_db(Arc::new(crate::db::DbMutex::new(
            crate::db::open(&dir.path().join("aft.db")).unwrap(),
        )));
        let executor = Executor::new();
        assert!(executor.register_actor(root.clone(), ctx.clone()));
        let (worker, _) = scoped_worker_and_head(&root);
        let routes = HashMap::from([(route_key(43, 1), worker.clone())]);
        let mut waits = DatabaseWaits::default();
        let _held = waits
            .confinement_reads
            .clone()
            .try_acquire_many_owned(MAX_CONFINEMENT_READS as u32)
            .unwrap();
        let now = tokio::time::Instant::now();
        let deadline = crate::bash_background::persistence::unix_millis() + 1_000;
        assert!(waits
            .read_confinement(policy_read_frame(1, deadline), &routes, &executor)
            .is_ok());
        let refused = waits.next().await;
        assert!(now.elapsed() >= Duration::from_millis(900));
        assert_eq!(ctx.policy_confinement_reads_for_test(), 0);
        assert_eq!(
            remote_policy::admit_confined_on_frame_loop(
                &ctx,
                &worker,
                "bash",
                refused.confinement.as_ref(),
            )
            .unwrap_err()
            .code,
            "confine_policy_unavailable"
        );
    }

    #[tokio::test]
    async fn expired_confinement_read_deadline_does_not_spawn() {
        let (dir, root) = test_support::test_root("expired-confinement-read");
        let ctx = test_support::test_ctx();
        ctx.set_db(Arc::new(crate::db::DbMutex::new(
            crate::db::open(&dir.path().join("aft.db")).unwrap(),
        )));
        let executor = Executor::new();
        assert!(executor.register_actor(root.clone(), ctx.clone()));
        let (worker, _) = scoped_worker_and_head(&root);
        let routes = HashMap::from([(route_key(43, 1), worker.clone())]);
        let (spawned_tx, mut spawned_rx) = tokio::sync::oneshot::channel();
        ctx.after_next_policy_memory_miss_for_test(move || {
            let _ = spawned_tx.send(());
        });
        let mut waits = DatabaseWaits::default();
        let decoded = waits
            .read_confinement(policy_read_frame(1, 1), &routes, &executor)
            .err()
            .expect("an expired frame queued a policy read");
        assert!(waits.is_empty());
        assert_eq!(
            waits.confinement_reads.available_permits(),
            MAX_CONFINEMENT_READS
        );
        assert!(spawned_rx.try_recv().is_err());
        assert_eq!(ctx.policy_confinement_reads_for_test(), 0);
        assert_eq!(
            remote_policy::admit_confined_on_frame_loop(
                &ctx,
                &worker,
                "bash",
                decoded.confinement.as_ref()
            )
            .unwrap_err()
            .code,
            "confine_policy_unavailable"
        );
    }

    #[tokio::test]
    async fn database_wait_notification_releases_only_persistence_calls_and_cancel_aborts_wait() {
        let (_dir, root) = test_support::test_root("database-waits");
        let ctx = test_support::test_ctx();
        // Initializing with no staged open, so nothing finishes the open
        // behind this test's back and only `finish_database_runtime` below
        // releases the waits.
        ctx.mark_database_runtime_initializing_for_test();
        let executor = Executor::new();
        assert!(executor.register_actor(root.clone(), Arc::clone(&ctx)));
        let route = route_key(42, 1);
        let routes = HashMap::from([(route, test_support::route_identity(&root, "test"))]);
        let frame = |name: &str, corr| DecodedFrame {
            parsed_body: Default::default(),
            confinement: None,
            launch_restore: None,
            codemode_policies: None,
            frame: Frame::build(
                FrameType::Request,
                control_flags(),
                42,
                1,
                corr,
                serde_json::to_vec(&json!({"name": name, "arguments": {}})).unwrap(),
            )
            .unwrap(),
            phase_trace: PhaseTrace::new(Instant::now()),
        };
        let mut waits = DatabaseWaits::default();
        assert!(waits.defer(frame("bash", 1), &routes, &executor).is_ok());
        for name in [
            "read",
            "grep",
            "glob",
            "outline",
            "zoom",
            "aft_search",
            "aft_inspect",
        ] {
            assert!(
                waits.defer(frame(name, 2), &routes, &executor).is_err(),
                "{name} waited for DB"
            );
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(30), waits.next())
                .await
                .is_err()
        );
        assert!(waits.cancel(route, 1).is_some());
        assert!(waits.pending.is_empty());
        assert!(waits.defer(frame("bash", 3), &routes, &executor).is_ok());
        ctx.finish_database_runtime(Ok(()));
        let resumed = tokio::time::timeout(Duration::from_secs(30), waits.next())
            .await
            .unwrap();
        assert_eq!(
            resumed.frame.header.corr, 3,
            "cancelled call must never resume"
        );
        assert!(waits.pending.is_empty());
    }

    #[cfg(test)]
    use aft_engine::test_bridge::display_data::AppContextTestExt as _;
    #[cfg(test)]
    use aft_engine::test_bridge::display_data::AppTestExt as _;
}
