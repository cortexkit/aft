//! `permissions/v1`: AFT's saved access and program grants, listed and revoked
//! from the desktop and phone permissions pages.
//!
//! Cingulate fans `permissions.list {agent_id?}` out to every provider and
//! forwards `permissions.revoke {id}` from the page. Alfonso Desktop can also
//! call both on a direct route if the daemon identified it as
//! `operator_app: alfonso-desktop` at bind time and the route carries no scope.
//! Requests arrive on a management route as `{"method", "params"}` and are
//! answered `{"result"}`.
//!
//! A saved folder (or file) grant has one holder: the head agent
//! whose scope saved it, or a worker scope, which is listed under the head
//! that owns it. Grants last until revoked or until the holder's scope ends,
//! so no row carries `expires_at_ms`. A worker's rows carry
//! `ends_with_holder: true`, so the page can say the grant ends with that
//! worker instead of "until revoked"; a head's scope outlives its revivals,
//! so its rows leave the member out. `scope` takes one of AFT's four tokens:
//! `read` and `read_write` for a folder, `file_read` and `file_read_write`
//! for a single file. A `programs` row records one sandbox escape approval and
//! lasts until revoked, even when its holder ends. `scope_label` is the
//! sentence the page shows as given.
use super::{
    remote_calls, send_provider_error, send_reliable_writer_frame, App, DispatchPathMetrics,
    ManagementIdentity, ResponseTaskGuard, SubcError, WriterSender,
};
use crate::access_policy::{AccessOperation, GrantKind};
use crate::db::access_grant_rows::{self, GrantHolder, GrantRow, Revoke};
use crate::db::access_grants::ScopeKey;
use crate::db::{program_grants, remote_grant_rows};
use crate::executor::Executor;
use crate::late_result_bus::grant_revokes::{self, Outcome};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use subc_protocol::{ErrorBody, Frame, FrameType, Principal};

/// Answer a `permissions/v1` request off the frame loop: listing reads
/// aft.db, and a revoke may stop running commands.
#[allow(clippy::too_many_arguments)]
pub(super) fn spawn_request(
    tx: &WriterSender,
    metrics: &Arc<DispatchPathMetrics>,
    frame: &Frame,
    identity: &ManagementIdentity,
    body: &Value,
    shared_app: &Arc<App>,
    executor: &Arc<Executor>,
    bash: &remote_calls::RunningBash,
) {
    let admitted = admit(identity, body);
    let tx = tx.clone();
    let frame = frame.clone();
    let metrics = Arc::clone(metrics);
    let db = shared_app.db();
    let executor = Arc::clone(executor);
    let bash = bash.clone();
    tokio::spawn(async move {
        let _response_task = ResponseTaskGuard::new(&metrics);
        let result = match admitted {
            Err(error) => Err(error),
            Ok(request) => tokio::task::spawn_blocking(move || {
                answer(db.as_deref(), &request, |grant| {
                    stop_revoked(&executor, &bash, grant)
                })
            })
            .await
            .unwrap_or_else(|error| Err(ErrorBody::new("internal_error", error.to_string()))),
        };
        let sent = match result {
            Err(error) => send_provider_error(&tx, &metrics, &frame, error).await,
            Ok(answer) => match serde_json::to_vec(&json!({ "result": answer }))
                .map_err(SubcError::Json)
                .and_then(|body| {
                    Frame::build_with_version(
                        frame.header.ver,
                        FrameType::Response,
                        frame.header.flags,
                        frame.header.channel,
                        frame.header.epoch,
                        frame.header.corr,
                        body,
                    )
                    .map_err(SubcError::FrameBuild)
                }) {
                Ok(response) => {
                    send_reliable_writer_frame(&tx, &metrics, response, "permissions reply").await
                }
                Err(error) => Err(error),
            },
        };
        if let Err(error) = sent {
            log::warn!("permissions/v1: could not queue the reply: {error}");
        }
    });
}

pub(super) const CAPABILITY: &str = "permissions/v1";
pub(super) const LIST_OPERATION: &str = "permissions.list";
pub(super) const REVOKE_OPERATION: &str = "permissions.revoke";
pub(super) const OPERATIONS: [&str; 2] = [LIST_OPERATION, REVOKE_OPERATION];

/// The id rows carry in `module`, so the page can address a revoke.
const MODULE_ID: &str = "aft";
const CINGULATE: &str = "cingulate";

fn operation(body: &Value) -> Option<&str> {
    body.get("method")
        .or_else(|| body.get("op"))
        .and_then(Value::as_str)
        .filter(|operation| OPERATIONS.contains(operation))
}

/// Whether a management-route request names a `permissions/v1` operation.
pub(super) fn is_request(body: &Value) -> bool {
    operation(body).is_some()
}

/// Cingulate may bind a management route to AFT only to call these
/// operations; see `ManagementAdmission::PermissionsOnly`.
pub(super) fn is_cingulate(principal: Option<&Principal>) -> bool {
    matches!(principal, Some(Principal::Reserved { module_id }) if module_id == CINGULATE)
}

fn refusal(code: &str, message: &str) -> ErrorBody {
    ErrorBody::new(code, message.to_owned())
}

fn operator_required() -> ErrorBody {
    refusal(
        "permissions_operator_required",
        "permissions operations need reserved:cingulate or the local operator's direct route",
    )
}

fn invalid(message: &str) -> ErrorBody {
    refusal("invalid_params", message)
}

/// A request that may run: its operation and its parameters object.
pub(super) struct Request {
    operation: &'static str,
    params: Map<String, Value>,
}

/// Check the caller and the parameters before any database work.
pub(super) fn admit(identity: &ManagementIdentity, body: &Value) -> Result<Request, ErrorBody> {
    let operation = match operation(body) {
        Some(LIST_OPERATION) => LIST_OPERATION,
        Some(_) => REVOKE_OPERATION,
        None => return Err(refusal("unknown_method", "not a permissions/v1 operation")),
    };
    if matches!(identity.principal, Some(Principal::Direct)) {
        identity.require_desktop_operator(operation)?;
    } else if !is_cingulate(identity.principal.as_ref()) {
        return Err(operator_required());
    }
    let params = match body.get("params") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(params)) => params.clone(),
        Some(_) => return Err(invalid("permissions params must be an object")),
    };
    match operation {
        LIST_OPERATION => {
            if params.get("agent_id").is_some_and(|id| !id.is_string()) {
                return Err(invalid("agent_id must be a string"));
            }
        }
        _ => {
            if !params.get("id").is_some_and(Value::is_string) {
                return Err(invalid("permissions.revoke needs a string id"));
            }
        }
    }
    Ok(Request { operation, params })
}

impl Request {
    pub(super) fn operation(&self) -> &'static str {
        self.operation
    }

    /// The `agent_id` filter of a list request.
    pub(super) fn agent_id(&self) -> Option<&str> {
        self.params.get("agent_id").and_then(Value::as_str)
    }

    /// The grant id of a revoke request.
    pub(super) fn grant_id(&self) -> &str {
        self.params
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
    }
}

/// The folder as the person reads it: their home folder shown as `~`.
pub(super) fn display_path(path: &Path, homes: &[PathBuf]) -> String {
    for home in homes.iter().filter(|home| !home.as_os_str().is_empty()) {
        if path == home {
            return "~".to_owned();
        }
        if let Ok(rest) = path.strip_prefix(home) {
            return Path::new("~").join(rest).display().to_string();
        }
    }
    path.display().to_string()
}

/// The person's home folder as written and as grants store it (grants keep
/// the canonical path, so on macOS a home under /var or a symlinked home
/// appears in its resolved form).
pub(super) fn home_folders() -> Vec<PathBuf> {
    let Some(home) = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .filter(|home| home.is_absolute())
    else {
        return Vec::new();
    };
    let canonical = crate::policy_path::policy_path(&home);
    if canonical == home {
        vec![home]
    } else {
        vec![canonical, home]
    }
}

fn scope_token(row: &GrantRow) -> &'static str {
    match (row.kind, row.operation) {
        (GrantKind::Subtree, AccessOperation::Read) => "read",
        (GrantKind::Subtree, AccessOperation::Write) => "read_write",
        (GrantKind::File, AccessOperation::Read) => "file_read",
        (GrantKind::File, AccessOperation::Write) => "file_read_write",
    }
}

fn scope_label(row: &GrantRow, subject: &str) -> String {
    match (row.kind, row.operation) {
        (GrantKind::Subtree, AccessOperation::Read) => format!("read files in {subject}"),
        (GrantKind::Subtree, AccessOperation::Write) => {
            format!("read and change files in {subject}")
        }
        (GrantKind::File, AccessOperation::Read) => format!("read the file {subject}"),
        (GrantKind::File, AccessOperation::Write) => {
            format!("read and change the file {subject}")
        }
    }
}

/// A holder whose agent AFT could not determine
/// (a worker whose head never registered an agent id here) carries no agent
/// fields rather than a guessed one.
fn holder_json(grant_holder: &GrantHolder) -> Map<String, Value> {
    let mut holder = Map::new();
    match grant_holder {
        GrantHolder::Agent { agent_id } => {
            holder.insert("kind".into(), json!("agent"));
            if let Some(agent_id) = agent_id {
                holder.insert("agent_id".into(), json!(agent_id));
            }
        }
        GrantHolder::Worker {
            agent_id,
            scope_ref,
        } => {
            holder.insert("kind".into(), json!("worker"));
            if let Some(agent_id) = agent_id {
                holder.insert("agent_id".into(), json!(agent_id));
            }
            holder.insert("scope_ref".into(), json!(scope_ref));
        }
    }
    holder
}

pub(super) fn row_json(row: &GrantRow, homes: &[PathBuf]) -> Value {
    let subject = display_path(&row.path, homes);
    let ends_with_holder = matches!(row.holder, GrantHolder::Worker { .. });
    let mut value = json!({
        "id": row.grant_id,
        "holder": holder_json(&row.holder),
        "module": MODULE_ID,
        "subject_label": subject,
        "scope": scope_token(row),
        "scope_label": scope_label(row, &subject),
        "granted_at_ms": row.granted_at_ms,
    });
    let object = value.as_object_mut().expect("row is an object");
    const SOURCE_FIELD: &str = "source";
    const TIME_BOUND_FIELD: &str = "granted_at_bound";
    object.insert(
        SOURCE_FIELD.into(),
        json!(row.source.map_or("unknown", |source| source.as_str())),
    );
    if row.source.is_none() {
        object.insert(TIME_BOUND_FIELD.into(), json!("at_or_before"));
    }
    if ends_with_holder {
        object.insert("ends_with_holder".into(), json!(true));
    }
    if let Some(agent_id) = row.holder.agent_id() {
        object.insert("agent_id".into(), json!(agent_id));
    }
    if let Some(card_ref) = &row.card_ref {
        object.insert("card_ref".into(), json!(card_ref));
    }
    value
}

const PROGRAM_SCOPE: &str = "programs";
const PROGRAM_SCOPE_LABEL: &str = "run these programs outside the sandbox";
const PROGRAM_WORKTREES_LABEL: &str = "also in these worktrees";

fn program_row_json(row: program_grants::Row) -> Value {
    let subject = row
        .project_root
        .file_name()
        .unwrap_or(row.project_root.as_os_str());
    let paths = |paths: &[PathBuf]| {
        paths
            .iter()
            .map(|path| format!("{path:?}"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let mut scope_label = format!(
        "{PROGRAM_SCOPE_LABEL} in {:?}: {}",
        row.project_root,
        paths(&row.programs),
    );
    if !row.worktrees.is_empty() {
        scope_label.push_str(&format!(
            "; {PROGRAM_WORKTREES_LABEL}: {}",
            paths(&row.worktrees)
        ));
    }
    let mut value = json!({
        "id": row.id,
        "holder": holder_json(&row.holder),
        "module": MODULE_ID,
        "subject_label": subject.to_string_lossy(),
        "scope": PROGRAM_SCOPE,
        "scope_label": scope_label,
        "granted_at_ms": row.granted_at_ms,
        "source": "person",
        "card_ref": row.card_ref,
    });
    if let Some(agent_id) = row.holder.agent_id() {
        value["agent_id"] = json!(agent_id);
    }
    value
}

/// `permissions.list`: every live saved grant, or one agent's.
pub(super) fn list(
    conn: &rusqlite::Connection,
    agent_id: Option<&str>,
    homes: &[PathBuf],
) -> Result<Value, ErrorBody> {
    let rows = crate::db::access_grant_rows::live_rows(conn).map_err(unavailable)?;
    let mut grants: Vec<Value> = rows
        .iter()
        .filter(|row| agent_id.is_none_or(|agent| row.holder.agent_id() == Some(agent)))
        .map(|row| row_json(row, homes))
        .collect();
    for row in remote_grant_rows::list(conn, agent_id).map_err(unavailable)? {
        grants.push(json!({
            "id": row.id,
            "holder": { "kind": "agent", "agent_id": row.caller_id },
            "agent_id": row.caller_id,
            "module": MODULE_ID,
            "subject_label": display_path(Path::new(&row.folder), homes),
            "scope": row.mode.as_str(),
            "scope_label": row.label,
            "granted_at_ms": row.granted_at_ms,
            "source": "person",
            "card_ref": row.card_ref,
        }));
    }
    grants.extend(
        program_grants::list(conn, agent_id)
            .map_err(unavailable)?
            .into_iter()
            .map(program_row_json),
    );
    Ok(json!({ "grants": grants }))
}

pub(super) fn unavailable(error: impl std::fmt::Display) -> ErrorBody {
    ErrorBody::new(
        "grants_unavailable",
        format!("saved grants unavailable: {error}"),
    )
}

/// `permissions.revoke` once the grant row is gone: `stopped` counts the
/// running commands that lost the folder.
pub(super) fn revoked(stopped: usize) -> Value {
    if stopped > 0 {
        json!({"outcome": "revoked", "stopping": true})
    } else {
        json!({"outcome": "revoked"})
    }
}

pub(super) fn not_found() -> Value {
    json!({"outcome": "not_found"})
}

/// Stop the running commands whose sandbox was built with the revoked grant
/// and return how many there were. The kills run on their own thread: each
/// waits out a signal grace period, and the page's caller expects the reply
/// sooner. A command that finishes on its own meanwhile keeps its own
/// outcome; the page reads the final state on its next list.
pub(super) fn stop_folder_tasks(executor: &Executor, scope: &ScopeKey, path: &Path) -> usize {
    let registries = executor
        .actor_contexts()
        .iter()
        .map(|ctx| ctx.bash_background().clone())
        .collect::<Vec<_>>();
    stop_folder_tasks_in(&registries, scope, path)
}

pub(super) fn stop_folder_tasks_in(
    registries: &[crate::bash_background::registry::BgTaskRegistry],
    scope: &ScopeKey,
    path: &Path,
) -> usize {
    let held: Vec<_> = registries
        .iter()
        .flat_map(|registry| {
            registry
                .folder_grant_tasks(scope, path)
                .into_iter()
                .map(move |task| (registry.clone(), task))
        })
        .collect();
    let count = held.len();
    if count > 0 {
        let kill_all = |held: Vec<(crate::bash_background::registry::BgTaskRegistry, _)>| {
            crate::bash_background::registry::stop_tasks_in_parallel(held, |(registry, task)| {
                if let Err(error) = registry.kill_for_folder_revocation(&task) {
                    log::warn!(
                        "folder revoke: could not stop task {}: {error}",
                        task.task_id
                    );
                }
            });
        };
        let inline = held.clone();
        let spawned = std::thread::Builder::new()
            .name("aft-folder-revoke".into())
            .spawn(move || kill_all(held));
        if let Err(error) = spawned {
            log::warn!("folder revoke: stopping inline, no thread: {error}");
            kill_all(inline);
        }
    }
    count
}

pub(super) enum RevokedGrant<'a> {
    Local(&'a GrantRow),
    Remote(&'a str),
}

fn stop_revoked(
    executor: &Executor,
    bash: &remote_calls::RunningBash,
    grant: RevokedGrant<'_>,
) -> usize {
    match grant {
        RevokedGrant::Remote(id) => bash.revoke(id),
        RevokedGrant::Local(row) => stop_folder_tasks(executor, &row.scope, &row.path),
    }
}

pub(super) fn start_revoke_reader(
    connection: &Path,
    app: Arc<App>,
    executor: Arc<Executor>,
    bash: remote_calls::RunningBash,
    storage: &Path,
    using_registration: bool,
) -> Option<grant_revokes::Worker> {
    if !using_registration && !aft_base::registration::module_consumer_allowed() {
        return None;
    }
    let path = storage.join("aft.db");
    let gate = app.grant_revoke_gate().clone();
    grant_revokes::start(connection.to_owned(), &gate, move |request| {
        let db = app.open_db(&path).map_err(|error| error.to_string())?;
        apply_revoke(
            &db,
            &request.grant_id,
            Some(request.requested_at_ms),
            |grant| stop_revoked(&executor, &bash, grant),
        )
        .map(|(outcome, _)| outcome)
        .map_err(|error| error.message)
    })
}

/// Delete before stopping commands, so later calls cannot get the revoked grant.
pub(super) fn answer(
    db: Option<&std::sync::Mutex<crate::db::TrackedConnection>>,
    request: &Request,
    stop: impl FnOnce(RevokedGrant<'_>) -> usize,
) -> Result<Value, ErrorBody> {
    let db = db.ok_or_else(|| unavailable("aft.db is not open"))?;
    if request.operation() == LIST_OPERATION {
        let conn = db
            .lock()
            .map_err(|_| unavailable("grant database lock poisoned"))?;
        return list(&conn, request.agent_id(), &home_folders());
    }
    let (outcome, stopped) = apply_revoke(db, request.grant_id(), None, stop)?;
    Ok(if outcome == Outcome::Revoked {
        revoked(stopped)
    } else {
        not_found()
    })
}

pub(super) fn apply_revoke(
    db: &std::sync::Mutex<crate::db::TrackedConnection>,
    id: &str,
    requested_at_ms: Option<i64>,
    stop: impl FnOnce(RevokedGrant<'_>) -> usize,
) -> Result<(Outcome, usize), ErrorBody> {
    let conn = db
        .lock()
        .map_err(|_| unavailable("grant database lock poisoned"))?;
    match program_grants::revoke_through(&conn, id, requested_at_ms).map_err(unavailable)? {
        Revoke::Revoked(()) => return Ok((Outcome::Revoked, 0)),
        Revoke::KeptRegranted => return Ok((Outcome::KeptRegranted, 0)),
        Revoke::NotFound => {}
    }
    match remote_grant_rows::revoke_through(&conn, id, requested_at_ms).map_err(unavailable)? {
        Revoke::Revoked(()) => {
            drop(conn);
            return Ok((Outcome::Revoked, stop(RevokedGrant::Remote(id))));
        }
        Revoke::KeptRegranted => return Ok((Outcome::KeptRegranted, 0)),
        Revoke::NotFound => {}
    }
    let revoked =
        access_grant_rows::revoke_live_through(&conn, id, requested_at_ms).map_err(unavailable)?;
    drop(conn);
    Ok(match revoked {
        Revoke::NotFound => (Outcome::NotFound, 0),
        Revoke::KeptRegranted => (Outcome::KeptRegranted, 0),
        Revoke::Revoked(row) => (Outcome::Revoked, stop(RevokedGrant::Local(&row))),
    })
}

#[cfg(test)]
#[path = "permissions_tests.rs"]
mod tests;
