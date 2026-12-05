//! Owner-only, bounded observation of unfinished commands. Reads do not queue
//! behind tool execution, so core can promptly check whether a worker is done.

use super::*;
use crate::bash_background::scoped_tasks::{Running, Selector};
#[cfg(test)]
use aft_engine::test_bridge::bash_remote::{remote_running, running, COMMAND_BYTES};
use serde::{Deserialize, Serialize};

pub(super) const CAPABILITY: &str = "scope-background-tasks/v1";
pub const OPERATION: &str = "scope.background_tasks";
pub const WALK_LIMIT: usize = 4096;
pub const INCOMPLETE_REASONS: [&str; 7] = [
    "registry_busy",
    "task_busy",
    "registry_not_loaded",
    "walk_limit_reached",
    "time_budget_exceeded",
    "store_read_failed",
    "other",
];

#[derive(Default)]
pub struct Metrics {
    answered: std::sync::atomic::AtomicU64,
    with_running: std::sync::atomic::AtomicU64,
    invalid_params: std::sync::atomic::AtomicU64,
    owner_mismatch: std::sync::atomic::AtomicU64,
    errors: std::sync::atomic::AtomicU64,
    incomplete: [std::sync::atomic::AtomicU64; INCOMPLETE_REASONS.len()],
}

impl Metrics {
    pub fn snapshot(&self) -> Value {
        use std::sync::atomic::Ordering::Relaxed;
        json!({
            "answered": self.answered.load(Relaxed),
            "with_running": self.with_running.load(Relaxed),
            "refused": {
                "invalid_params": self.invalid_params.load(Relaxed),
                "scope_owner_mismatch": self.owner_mismatch.load(Relaxed),
            },
            "errors": self.errors.load(Relaxed),
            "incomplete": INCOMPLETE_REASONS.iter().zip(&self.incomplete)
                .map(|(reason, count)| ((*reason).to_owned(), json!(count.load(Relaxed))))
                .collect::<serde_json::Map<_, _>>(),
            "store_writes": crate::bash_background::store_writes::snapshot(),
        })
    }
}

pub struct Observation {
    success: bool,
    complete: bool,
    count: usize,
    code: Option<String>,
    reason: Option<String>,
}

impl Observation {
    pub fn from_response(response: &Response) -> Self {
        Self {
            success: response.success,
            complete: response.data["complete"].as_bool().unwrap_or(false),
            count: response.data["running"].as_array().map_or(0, Vec::len),
            code: response.data["code"].as_str().map(str::to_owned),
            reason: response.data["reason"].as_str().map(str::to_owned),
        }
    }

    pub fn record(
        &self,
        metrics: &Metrics,
        principal: Option<&Principal>,
        params: &Value,
        queued: bool,
        log: &dyn Fn(&str),
    ) {
        use std::sync::atomic::Ordering::Relaxed;
        // Only fixed reason codes enter telemetry; store error details and
        // task commands are never included in this per-call log.
        let reason = self
            .reason
            .as_deref()
            .unwrap_or("other")
            .split(':')
            .next()
            .unwrap();
        let reason_index = INCOMPLETE_REASONS
            .iter()
            .position(|code| *code == reason)
            .unwrap_or(INCOMPLETE_REASONS.len() - 1);
        if self.success && !self.complete {
            metrics.incomplete[reason_index].fetch_add(1, Relaxed);
        }
        let outcome = if !queued {
            metrics.errors.fetch_add(1, Relaxed);
            "errored".to_owned()
        } else if self.success {
            metrics.answered.fetch_add(1, Relaxed);
            if self.count > 0 {
                metrics.with_running.fetch_add(1, Relaxed);
            }
            if self.complete {
                "answered".to_owned()
            } else {
                metrics.errors.fetch_add(1, Relaxed);
                "errored".to_owned()
            }
        } else {
            match self.code.as_deref() {
                Some("invalid_params") => &metrics.invalid_params,
                Some("scope_owner_mismatch") => &metrics.owner_mismatch,
                _ => &metrics.errors,
            }
            .fetch_add(1, Relaxed);
            format!("refused code={:?}", self.code)
        };
        let scope = serde_json::from_value::<Params>(params.clone())
            .ok()
            .map(|p| p.scope);
        let reason_field = if self.success && !self.complete {
            format!(" reason={}", INCOMPLETE_REASONS[reason_index])
        } else {
            String::new()
        };
        log(&format!(
            "scope.background_tasks: caller={principal:?} owner={:?} ref={:?} epoch={:?} running={} complete={} outcome={outcome}{reason_field}",
            scope.as_ref().map(|s| &s.owner),
            scope.as_ref().map(|s| &s.scope_ref),
            scope.as_ref().map(|s| s.epoch),
            self.count,
            self.complete,
        ));
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Params {
    scope: Selector,
}

#[derive(Debug, Serialize)]
pub struct Reply {
    pub running: Vec<Running>,
    pub complete: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl Reply {
    pub fn incomplete(reason: impl Into<String>) -> Self {
        Self {
            running: Vec::new(),
            complete: false,
            reason: Some(reason.into()),
        }
    }
}

pub fn answer(
    params: Value,
    principal: Option<&Principal>,
    registries: &[crate::bash_background::BgTaskRegistry],
    storage: &Path,
    sessions: &[PathBuf],
) -> Response {
    const ID: &str = "management-scope-background-tasks";
    let params = match serde_json::from_value::<Params>(params) {
        Ok(params) => params,
        Err(error) => return Response::error(ID, "invalid_params", error.to_string()),
    };
    if principal != Some(&params.scope.owner) {
        return Response::error(
            ID,
            "scope_owner_mismatch",
            "scope.background_tasks requires the scope's owner",
        );
    }
    let deadline = Instant::now() + Duration::from_secs(1);
    let mut reply = Reply {
        running: Vec::new(),
        complete: true,
        reason: None,
    };
    let mut known = HashSet::new();
    let mut remaining = WALK_LIMIT;
    for registry in registries {
        match registry.try_scope_background_tasks(&params.scope, &mut remaining) {
            Ok((ids, running)) => {
                known.extend(ids);
                reply.running.extend(running);
            }
            Err(reason) => {
                reply.complete = false;
                reply.reason.get_or_insert(reason);
            }
        }
    }
    // A project not opened since AFT restarted may have tasks only in storage.
    // Report that uncertainty without restoring them: a read must not start a
    // remote job worker or probe a process.
    let scan = scan_saved(
        storage,
        &params.scope,
        &known,
        &mut remaining,
        deadline,
        sessions,
    );
    if let Err(reason) = scan {
        reply.complete = false;
        reply.reason.get_or_insert(reason);
    }
    if !crate::bash_background::store_writes::authoritative(storage, &params.scope) {
        reply.complete = false;
        reply.reason = Some("store_read_failed".into());
    }
    reply.running.sort_by(|a, b| a.task_id.cmp(&b.task_id));
    reply.running.dedup_by(|a, b| a.task_id == b.task_id);
    Response::success(
        ID,
        serde_json::to_value(reply).expect("scope task reply is JSON"),
    )
}

pub fn authorize(params: &Value, principal: Option<&Principal>) -> Result<(), Response> {
    let params = serde_json::from_value::<Params>(params.clone()).map_err(|error| {
        Response::error(
            "management-scope-background-tasks",
            "invalid_params",
            error.to_string(),
        )
    })?;
    if principal != Some(&params.scope.owner) {
        return Err(Response::error(
            "management-scope-background-tasks",
            "scope_owner_mismatch",
            "scope.background_tasks requires the scope's owner",
        ));
    }
    Ok(())
}

#[derive(Default)]
pub struct Expected {
    pub roots: Vec<ProjectRootId>,
    sessions: Vec<PathBuf>,
}

pub fn expected_roots(
    params: &Value,
    routes: &HashMap<RouteChannel, RouteIdentity>,
    storage: &Path,
) -> Result<Expected, String> {
    let params: Params =
        serde_json::from_value(params.clone()).map_err(|error| error.to_string())?;
    let mut roots = HashSet::new();
    let mut sessions = HashSet::new();
    for (index, route) in routes.values().take(WALK_LIMIT + 1).enumerate() {
        if index == WALK_LIMIT {
            return Err("walk_limit_reached".into());
        }
        if route
            .scope
            .as_ref()
            .is_some_and(|stamp| params.scope.matches(stamp))
        {
            roots.insert(route.root.clone());
            let hash = crate::backup::hash_session(&route.session);
            sessions.insert(storage.join("bash-tasks").join(&hash));
            let harness = route
                .harness
                .parse::<crate::harness::Harness>()
                .map_err(|_| "store_read_failed".to_string())?;
            sessions.insert(
                storage
                    .join(harness.storage_segment())
                    .join("bash-tasks")
                    .join(hash),
            );
        }
    }
    Ok(Expected {
        roots: roots.into_iter().collect(),
        sessions: sessions.into_iter().collect(),
    })
}

pub fn registry_snapshot(
    expected: Result<Expected, String>,
    registries: &HashMap<ProjectRootId, crate::bash_background::BgTaskRegistry>,
) -> Result<(Vec<crate::bash_background::BgTaskRegistry>, Vec<PathBuf>), String> {
    let expected = expected?;
    if expected
        .roots
        .iter()
        .any(|root| !registries.contains_key(root))
    {
        return Err("registry_not_loaded".into());
    }
    if registries.len() > WALK_LIMIT {
        return Err("walk_limit_reached".into());
    }
    Ok((registries.values().cloned().collect(), expected.sessions))
}

// Use the existing status index before inspecting scope JSON.
// Only matching rows consume the management observation's iterator budget.
pub const SCOPED_TASKS_SQL: &str = "SELECT task_id, metadata FROM bash_tasks
    WHERE status IN ('starting', 'running', 'killing')
      AND completed_at IS NULL
      AND CASE WHEN json_valid(metadata) THEN
          json_extract(coalesce(json_extract(metadata, '$.lifecycle_scope'), json_extract(metadata, '$.scope')), '$.owner') = json(?1)
          AND json_extract(coalesce(json_extract(metadata, '$.lifecycle_scope'), json_extract(metadata, '$.scope')), '$.ref') = ?2
          AND json_extract(coalesce(json_extract(metadata, '$.lifecycle_scope'), json_extract(metadata, '$.scope')), '$.scope_epoch') = json_extract(?3, '$')
          ELSE 0 END
    LIMIT ?4";

pub fn scan_saved(
    storage: &Path,
    scope: &Selector,
    known: &HashSet<String>,
    remaining: &mut usize,
    deadline: Instant,
    sessions: &[PathBuf],
) -> Result<(), String> {
    if !crate::bash_background::store_writes::authoritative(storage, scope) {
        return Err("store_read_failed".into());
    }
    let database = storage.join("aft.db");
    if database
        .try_exists()
        .map_err(|error| format!("store_read_failed: {error}"))?
    {
        let conn = rusqlite::Connection::open_with_flags(
            &database,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .map_err(|error| format!("store_read_failed: {error}"))?;
        conn.busy_timeout(Duration::ZERO)
            .map_err(|error| error.to_string())?;
        let mut statement = conn
            .prepare(SCOPED_TASKS_SQL)
            .map_err(|error| format!("store_read_failed: {error}"))?;
        let mut rows = statement
            .query(rusqlite::params![
                serde_json::to_string(&scope.owner).expect("principal is JSON"),
                scope.scope_ref,
                scope.epoch.to_string(),
                (*remaining + 1) as i64,
            ])
            .map_err(|error| format!("store_read_failed: {error}"))?;
        while let Some(row) = rows
            .next()
            .map_err(|error| format!("store_read_failed: {error}"))?
        {
            if *remaining == 0 {
                return Err("walk_limit_reached".into());
            }
            if Instant::now() >= deadline {
                return Err("time_budget_exceeded".into());
            }
            *remaining -= 1;
            let task_id: String = row.get(0).map_err(|error| error.to_string())?;
            if known.contains(&task_id) {
                continue;
            }
            let json: String = row.get(1).map_err(|error| error.to_string())?;
            let metadata: crate::bash_background::persistence::PersistedTask =
                serde_json::from_str(&json)
                    .map_err(|error| format!("store_read_failed: {error}"))?;
            if metadata
                .lifecycle_scope()
                .is_some_and(|stamp| scope.matches(stamp))
                && !metadata.is_terminal()
            {
                return Err("registry_not_loaded".into());
            }
        }
        // JSON can precede its DB mirror. Live routes identify exactly the
        // sessions needing disk fallback; outstanding dual writes above make
        // the DB non-authoritative. An old task folder never imported into
        // bash_tasks, with no matching live route, remains undiscoverable here
        // until opening its project scans and backfills the missing DB row.
        // Worker scopes retain their live routes during completion checks.
        return scan_sessions(sessions, scope, known, remaining, deadline);
    }
    // With no database, retain the bounded legacy discovery path.
    let mut dirs = vec![storage.join("bash-tasks")];
    if let Some(mut roots) = entries(storage)? {
        while let Some(root) = next_entry(&mut roots, remaining, deadline)? {
            if root
                .file_type()
                .map_err(|error| error.to_string())?
                .is_dir()
            {
                dirs.push(root.path().join("bash-tasks"));
            }
        }
    }
    for dir in dirs {
        let Some(mut sessions) = entries(&dir)? else {
            continue;
        };
        while let Some(session) = next_entry(&mut sessions, remaining, deadline)? {
            if session
                .file_type()
                .map_err(|error| error.to_string())?
                .is_dir()
            {
                scan_sessions(&[session.path()], scope, known, remaining, deadline)?;
            }
        }
    }
    Ok(())
}

pub fn entries(path: &Path) -> Result<Option<std::fs::ReadDir>, String> {
    match std::fs::read_dir(path) {
        Ok(entries) => Ok(Some(entries)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("store_read_failed: {error}")),
    }
}

pub fn next_entry<T, E: std::fmt::Display>(
    entries: &mut impl Iterator<Item = Result<T, E>>,
    remaining: &mut usize,
    deadline: Instant,
) -> Result<Option<T>, String> {
    if Instant::now() >= deadline {
        return Err("time_budget_exceeded".into());
    }
    if *remaining == 0 {
        return Err("walk_limit_reached".into());
    }
    *remaining -= 1;
    entries
        .next()
        .transpose()
        .map_err(|error| format!("store_read_failed: {error}"))
}

pub fn scan_sessions(
    sessions: &[PathBuf],
    scope: &Selector,
    known: &HashSet<String>,
    remaining: &mut usize,
    deadline: Instant,
) -> Result<(), String> {
    use crate::bash_background::persistence::{read_task_at, resolve_task_layout};
    for session in sessions {
        if Instant::now() >= deadline {
            return Err("time_budget_exceeded".into());
        }
        let Some(mut tasks) = entries(session)? else {
            continue;
        };
        let mut seen = HashSet::new();
        while let Some(task) = next_entry(&mut tasks, remaining, deadline)? {
            let name = task.file_name();
            let Some(name) = name.to_str() else {
                return Err("store_read_failed: non-UTF8 task".into());
            };
            let id = name.split('.').next().unwrap_or(name);
            if !id.starts_with("bash-") || !seen.insert(id.to_string()) || known.contains(id) {
                continue;
            }
            let metadata = resolve_task_layout(session, id)
                .and_then(|task| read_task_at(&task))
                .map_err(|error| format!("store_read_failed: {error}"))?;
            if metadata
                .lifecycle_scope()
                .is_some_and(|stamp| scope.matches(stamp))
                && !metadata.is_terminal()
            {
                return Err("registry_not_loaded".into());
            }
        }
    }
    Ok(())
}

pub fn spawn(
    tx: &WriterSender,
    frame: &Frame,
    metrics: &Arc<DispatchPathMetrics>,
    principal: Option<Principal>,
    params: Value,
    storage: PathBuf,
    expected: Result<Expected, String>,
) {
    let tx = tx.clone();
    let frame = frame.clone();
    let metrics = metrics.clone();
    tokio::spawn(async move {
        let _response_task = ResponseTaskGuard::new(&metrics);
        let result = if let Err(response) = authorize(&params, principal.as_ref()) {
            response
        } else {
            let registries = metrics
                .completion_delivery
                .registries
                .try_lock()
                .map_err(|_| "registry_busy".into())
                .and_then(|registries| registry_snapshot(expected, &registries));
            if let Ok((registries, sessions)) = registries {
                let answer_params = params.clone();
                let answer_principal = principal.clone();
                tokio::time::timeout(
                    Duration::from_millis(1500),
                    tokio::task::spawn_blocking(move || {
                        answer(
                            answer_params,
                            answer_principal.as_ref(),
                            &registries,
                            &storage,
                            &sessions,
                        )
                    }),
                )
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or_else(|| {
                    Response::success(
                        "management-scope-background-tasks",
                        serde_json::to_value(Reply::incomplete("time_budget_exceeded")).unwrap(),
                    )
                })
            } else {
                Response::success(
                    "management-scope-background-tasks",
                    serde_json::to_value(Reply::incomplete(registries.err().unwrap())).unwrap(),
                )
            }
        };
        let observation = Observation::from_response(&result);
        let sent = send_management_response(&tx, &frame, OPERATION, result, &metrics).await;
        observation.record(
            &metrics.scope_background_tasks,
            principal.as_ref(),
            &params,
            sent.is_ok(),
            &|line| log::info!("{line}"),
        );
        if let Err(error) = sent {
            log::warn!("scope.background_tasks: could not queue reply: {error}");
        }
    });
}
