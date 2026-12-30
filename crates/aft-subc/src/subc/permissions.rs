//! `permissions/v1`: AFT's saved access and program grants, listed and revoked
//! from the desktop and phone permissions pages.
//!
//! Cingulate fans `permissions.list {agent_id?}` out to every provider and
//! forwards `permissions.revoke {id}` from the page. Alfonso Desktop can also
//! call both on a direct route if the daemon identified it as
//! `operator_app: alfonso-desktop` at bind time and the route carries no scope.
//! Desktop revokes require a daemon confirmation; Cingulate confirms before
//! forwarding the revoke, so AFT does not ask a second time.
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
//! for a single file. A `programs` row approves a whole command or an individual
//! program to run outside the sandbox and lasts until revoked. `scope_label` is the
//! sentence the page shows as given.
use super::{
    app_causes,
    card_words::{self, CardText},
    management_wait,
    readiness::{ConfirmError, DaemonControl},
    remote_calls, send_provider_error, send_reliable_writer_frame, App, DispatchPathMetrics,
    ManagementIdentity, ResponseTaskGuard, SubcError, WriterSender,
};
use crate::access_policy::{AccessOperation, GrantKind};
use crate::db::access_grant_rows::{self, GrantHolder, GrantRow, Revoke};
use crate::db::access_grants::ScopeKey;
use crate::db::{door_grants, program_grants, remote_grant_rows};
use crate::executor::Executor;
use crate::late_result_bus::grant_revokes::{self, Outcome};
use aft_base::project_permission::{registered_id, ProjectIndex};
use cortexkit_causes::{Causes, Started, Text, Value as PhraseValue};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use subc_protocol::{error_codes, ErrorBody, Frame, FrameType, Principal};
use tokio_util::sync::CancellationToken;

type GrantDb = crate::db::DbMutex;

struct DesktopConfirmation {
    control: Arc<DaemonControl>,
    wait: management_wait::Wait,
    route_lifetime: CancellationToken,
}

impl DesktopConfirmation {
    async fn confirm_grant(
        mut self,
        db: Option<Arc<GrantDb>>,
        id: String,
        frame: &Frame,
    ) -> Result<bool, ErrorBody> {
        let confirm = async {
            let summary =
                on_database_worker(move || confirmation_summary(db.as_deref(), &id)).await?;
            let Some(summary) = summary else {
                return Ok(false);
            };
            self.control
                .confirm_operation(
                    &summary,
                    frame.header.channel,
                    frame.header.epoch,
                    REVOKE_OPERATION,
                )
                .await
                .map_err(confirm_refusal)?;
            Ok(true)
        };
        tokio::select! {
            biased;
            stop = self.wait.stopped() => Err(refusal(stop.code(), stop.message())),
            _ = self.route_lifetime.cancelled() => Err(refusal("cancelled", "The desktop route closed. No access was removed.")),
            result = confirm => result,
        }
    }
}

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
    control: &Arc<DaemonControl>,
    waits: &management_wait::Requests,
    draining: bool,
) {
    let admitted = admit(identity, body);
    let confirmation = admitted
        .as_ref()
        .is_ok_and(|request| request.needs_confirmation)
        .then(|| DesktopConfirmation {
            control: Arc::clone(control),
            wait: waits.register(frame, draining),
            route_lifetime: identity.lifetime.0.clone(),
        });
    let tx = tx.clone();
    let frame = frame.clone();
    let metrics = Arc::clone(metrics);
    let db = shared_app.db();
    let project_connection = shared_app.subc_connection_file();
    let executor = Arc::clone(executor);
    let bash = bash.clone();
    tokio::spawn(async move {
        let _response_task = ResponseTaskGuard::new(&metrics);
        let result = async {
            let request = admitted?;
            if let Some(confirmation) = confirmation {
                if !confirmation
                    .confirm_grant(db.clone(), request.grant_id().to_owned(), &frame)
                    .await?
                {
                    return Ok(not_found());
                }
            }
            on_database_worker(move || {
                let projects = (request.operation() == LIST_OPERATION
                    && request.agent_id().is_none())
                .then(|| project_connection.and_then(crate::agent_data::permission_projects::index))
                .flatten();
                answer_with_projects(db.as_deref(), &request, projects.as_ref(), |grant| {
                    stop_revoked(&executor, &bash, grant)
                })
            })
            .await
        }
        .await;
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

async fn on_database_worker<T: Send + 'static>(
    action: impl FnOnce() -> Result<T, ErrorBody> + Send + 'static,
) -> Result<T, ErrorBody> {
    tokio::task::spawn_blocking(action)
        .await
        .unwrap_or_else(|error| Err(ErrorBody::new("internal_error", error.to_string())))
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
pub struct Request {
    operation: &'static str,
    params: Map<String, Value>,
    needs_confirmation: bool,
}

/// Check the caller and the parameters before any database work.
pub(super) fn admit(identity: &ManagementIdentity, body: &Value) -> Result<Request, ErrorBody> {
    let operation = match operation(body) {
        Some(LIST_OPERATION) => LIST_OPERATION,
        Some(_) => REVOKE_OPERATION,
        None => return Err(refusal("unknown_method", "not a permissions/v1 operation")),
    };
    let direct = matches!(identity.principal, Some(Principal::Direct));
    if direct {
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
    Ok(Request {
        operation,
        params,
        needs_confirmation: direct && operation == REVOKE_OPERATION,
    })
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
    // Grants keep plain Windows paths, but a remote folder can carry the
    // `\\?\` prefix.
    #[cfg(windows)]
    let path = &aft_base::windows_path::normalize_windows_path(path);
    for home in homes.iter().filter(|home| !home.as_os_str().is_empty()) {
        if crate::policy_path::permission_reaches(path, home) {
            let rest = path.components().skip(home.components().count());
            return std::iter::once(std::ffi::OsStr::new("~"))
                .chain(rest.map(|part| part.as_os_str()))
                .collect::<PathBuf>()
                .display()
                .to_string();
        }
    }
    path.display().to_string()
}

/// The person's home folder as written and as grants store it (grants keep
/// the canonical path, so on macOS a home under /var or a symlinked home
/// appears in its resolved form).
pub fn home_folders() -> Vec<PathBuf> {
    // On Windows, `HOME` can hold a Git Bash path such as `/c/Users/me`, which
    // names no folder there.
    let Some(home) = ["HOME", "USERPROFILE"]
        .iter()
        .filter_map(std::env::var_os)
        .map(PathBuf::from)
        .find(|home| home.is_absolute())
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

fn scope_label(row: &GrantRow, subject: &str) -> CardText {
    let wording = match (row.kind, row.operation) {
        (GrantKind::Subtree, AccessOperation::Read) => card_words::ROW_READ_TREE,
        (GrantKind::Subtree, AccessOperation::Write) => card_words::ROW_WRITE_TREE,
        (GrantKind::File, AccessOperation::Read) => card_words::ROW_READ_FILE,
        (GrantKind::File, AccessOperation::Write) => card_words::ROW_WRITE_FILE,
    };
    wording.names(&[subject])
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
    let scope_label = scope_label(row, &subject);
    let ends_with_holder = matches!(row.holder, GrantHolder::Worker { .. });
    let mut value = json!({
        "id": row.grant_id,
        "holder": holder_json(&row.holder),
        "module": MODULE_ID,
        "subject_label": subject,
        "scope": scope_token(row),
        "scope_label": scope_label.english,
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
    add_row_words(&mut value, scope_label.words);
    value
}

const PROGRAM_SCOPE: &str = "programs";

fn program_row_json(row: program_grants::Row) -> Value {
    project_program_row_json(
        &row.id,
        &row.project_root,
        &row.programs,
        &row.worktrees,
        row.granted_at_ms,
        &row.card_ref,
    )
}

fn project_program_row_json(
    id: &str,
    project_root: &Path,
    programs: &[PathBuf],
    worktrees: &[PathBuf],
    granted_at_ms: i64,
    card_ref: &str,
) -> Value {
    let subject = project_root.file_name().unwrap_or(project_root.as_os_str());
    let names = paths_value(programs);
    let scope_label = if worktrees.is_empty() {
        card_words::ROW_PROGRAMS.text([names])
    } else {
        card_words::ROW_PROGRAMS_WITH_CHECKOUTS.text([names, paths_value(worktrees)])
    };
    let mut value = json!({
        "id": id,
        "holder": {"kind": "project", "project_root": project_root},
        "module": MODULE_ID,
        "subject_label": subject.to_string_lossy(),
        "scope": PROGRAM_SCOPE,
        "scope_label": scope_label.english,
        "granted_at_ms": granted_at_ms,
        "source": "person",
        "card_ref": card_ref,
    });
    add_row_words(
        &mut value,
        scope_label.words.filter(|_| !programs.is_empty()),
    );
    value
}

fn current_grant_root<'a>(
    root: &'a Path,
    id: Option<&str>,
    projects: Option<&'a ProjectIndex>,
    bind_legacy: impl FnOnce(&str) -> rusqlite::Result<()>,
) -> Result<&'a Path, ErrorBody> {
    let Some(projects) = projects else {
        return Ok(root);
    };
    let id = registered_id(id);
    let Some(owner) = id.or_else(|| projects.legacy_owner(root)) else {
        return Ok(root);
    };
    if id.is_none() {
        bind_legacy(owner).map_err(read_failure)?;
    }
    Ok(projects.current_root(owner, root).unwrap_or(root))
}

fn paths_value(paths: &[PathBuf]) -> (String, PhraseValue) {
    let names: Vec<_> = paths
        .iter()
        .map(|path| path.display().to_string())
        .collect();
    let english = match names.as_slice() {
        [] => String::new(),
        [only] => only.clone(),
        [first @ .., last] => format!("{} and {last}", first.join(", ")),
    };
    (english, PhraseValue::names(names, paths.len() as u64))
}

fn remote_scope_label(row: &remote_grant_rows::Row) -> CardText {
    let wording = match row.mode {
        remote_grant_rows::Mode::Read => card_words::ROW_REMOTE_READ,
        remote_grant_rows::Mode::ReadWrite => card_words::ROW_REMOTE_WRITE,
    };
    // Saved rows have a display label, not separate names. If the names can't
    // be split unambiguously, show the full label and mode without a phrase.
    let Some((agent, computer)) = row.label.split_once(" on ").filter(|(agent, computer)| {
        !agent.trim().is_empty()
            && !computer.trim().is_empty()
            && row.label.rfind(" on ") == Some(agent.len())
    }) else {
        return CardText {
            english: format!("{}{}", row.label, wording.suffix()),
            words: None,
        };
    };
    wording.text([
        (
            agent.into(),
            PhraseValue::thing_named(&row.caller_id, agent),
        ),
        (computer.into(), PhraseValue::name(computer)),
    ])
}

fn remote_row_json(row: remote_grant_rows::Row, homes: &[PathBuf]) -> Value {
    let scope_label = remote_scope_label(&row);
    let mut value = json!({
        "id": row.id,
        "holder": { "kind": "agent", "agent_id": row.caller_id },
        "agent_id": row.caller_id,
        "module": MODULE_ID,
        "subject_label": display_path(Path::new(&row.folder), homes),
        "scope": row.mode.as_str(),
        "scope_label": scope_label.english,
        "granted_at_ms": row.granted_at_ms,
        "source": "person",
        "card_ref": row.card_ref,
    });
    add_row_words(&mut value, scope_label.words);
    value
}

const MAX_ROW_WORDS_BYTES: usize = 1024;
const MAX_WORDED_LIST_BYTES: usize = 1024 * 1024;

fn add_row_words(row: &mut Value, scope_words: Option<Text>) {
    if let Some(scope_words) = scope_words {
        let words = json!({"subject_label": Text::AsWritten, "scope_label": scope_words});
        if fits_json_budget(&words, MAX_ROW_WORDS_BYTES) {
            row["words"] = words;
        }
    }
}

fn fits_json_budget(value: &Value, bytes: usize) -> bool {
    // Measure the wire bytes, including JSON escaping, without keeping a
    // second copy of the permission list or serializing beyond the limit.
    struct Budget(usize);
    impl std::io::Write for Budget {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            self.0 = self
                .0
                .checked_sub(data.len())
                .ok_or(std::io::ErrorKind::FileTooLarge)?;
            Ok(data.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    serde_json::to_writer(Budget(bytes), value).is_ok()
}

/// `permissions.list`: every live saved grant, or one agent's.
#[cfg(any(test, feature = "test-hooks"))]
pub fn list(
    conn: &rusqlite::Connection,
    agent_id: Option<&str>,
    homes: &[PathBuf],
) -> Result<Value, ErrorBody> {
    list_with_projects(conn, agent_id, homes, None)
}

fn list_with_projects(
    conn: &rusqlite::Connection,
    agent_id: Option<&str>,
    homes: &[PathBuf],
    projects: Option<&ProjectIndex>,
) -> Result<Value, ErrorBody> {
    let rows = crate::db::access_grant_rows::live_rows(conn).map_err(read_failure)?;
    let mut grants: Vec<Value> = rows
        .iter()
        .filter(|row| agent_id.is_none_or(|agent| row.holder.agent_id() == Some(agent)))
        .map(|row| row_json(row, homes))
        .collect();
    grants.extend(
        remote_grant_rows::list(conn, agent_id)
            .map_err(read_failure)?
            .into_iter()
            .map(|row| remote_row_json(row, homes)),
    );
    if agent_id.is_none() {
        for mut row in program_grants::list(conn, None).map_err(read_failure)? {
            row.project_root = current_grant_root(
                &row.project_root,
                row.project_id.as_deref(),
                projects,
                |owner| program_grants::bind_legacy(conn, &row, owner),
            )?
            .to_path_buf();
            grants.push(program_row_json(row));
        }
        for row in door_grants::list(conn).map_err(read_failure)? {
            let project_root = current_grant_root(
                &row.project_root,
                row.project_id.as_deref(),
                projects,
                |owner| door_grants::bind_legacy(conn, &row, owner),
            )?;
            grants.push(project_program_row_json(
                &row.id,
                project_root,
                &[row.found_path],
                &row.worktrees,
                row.granted_at_ms,
                &row.card_ref,
            ));
        }
    }
    let mut result = json!({ "grants": grants });
    if !fits_json_budget(&result, MAX_WORDED_LIST_BYTES) {
        for row in result["grants"].as_array_mut().expect("grants is an array") {
            row.as_object_mut()
                .expect("row is an object")
                .remove("words");
        }
    }
    Ok(result)
}

pub(super) fn unavailable(error: impl std::fmt::Display) -> ErrorBody {
    ErrorBody::new(
        "grants_unavailable",
        format!("saved grants unavailable: {error}"),
    )
}

fn database_unavailable(detail: &str, started: Option<&str>) -> ErrorBody {
    let mut cause = cortexkit_store::StoreError::Backend(detail.into()).cause(MODULE_ID);
    if let Some(started) = started {
        cause = cause.with_started(started);
    }
    app_causes::with_error(unavailable(detail), cause)
}

fn read_failure(error: rusqlite::Error) -> ErrorBody {
    let cause = cortexkit_store::sqlite_error_cause(&error, MODULE_ID);
    app_causes::with_error(unavailable(error), cause)
}

fn before_revoke_failure(error: rusqlite::Error) -> ErrorBody {
    let cause = cortexkit_store::sqlite_error_cause(&error, MODULE_ID).with_started(Started::NO);
    app_causes::with_error(unavailable(error), cause)
}

fn revoke_failure(error: rusqlite::Error) -> ErrorBody {
    // The failed database call may have reached DELETE or COMMIT. It does not
    // tell us whether the grant is still there.
    let cause =
        cortexkit_store::sqlite_error_cause(&error, MODULE_ID).with_started(Started::UNKNOWN);
    app_causes::with_error(unavailable(error), cause)
}

fn confirmation_unavailable() -> ErrorBody {
    refusal(
        "permissions_confirm_unavailable",
        "Couldn't confirm the removal. No access was removed.",
    )
}

fn confirm_refusal(error: ConfirmError) -> ErrorBody {
    let mut refused = match &error {
        ConfirmError::Daemon(reply) if reply.code == error_codes::OPERATOR_DECLINED => refusal(
            "permissions_confirm_declined",
            "Confirmation was declined. No access was removed.",
        ),
        _ => confirmation_unavailable(),
    };
    match error {
        ConfirmError::Daemon(reply) => refused.detail = reply.detail,
        ConfirmError::Control(error) => log::warn!("permissions/v1: confirmation failed: {error}"),
    }
    refused
}

fn confirmation_summary(db: Option<&GrantDb>, id: &str) -> Result<Option<String>, ErrorBody> {
    // Take only the path out of the database; a prompt can wait minutes for a person.
    let path = {
        let db = db.ok_or_else(|| database_unavailable("aft.db is not open", Some(Started::NO)))?;
        let conn = db
            .lock()
            .map_err(|_| database_unavailable("grant database lock poisoned", Some(Started::NO)))?;
        // The desktop confirmation names an agent's folder. Project program
        // grants are revoked through Cingulate, which confirms on its own route.
        if program_grants::exists(&conn, id).map_err(before_revoke_failure)?
            || door_grants::exists(&conn, id).map_err(before_revoke_failure)?
        {
            return Err(confirmation_unavailable());
        }
        match remote_grant_rows::folder(&conn, id).map_err(before_revoke_failure)? {
            Some(folder) => Some(PathBuf::from(folder)),
            None => {
                crate::db::access_grant_rows::live_path(&conn, id).map_err(before_revoke_failure)?
            }
        }
    };
    Ok(path.map(|path| {
        format!(
            "Remove the agent's access to {}",
            display_path(&path, &home_folders())
        )
    }))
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
    let cause = app_causes::make(app_causes::PERMISSION_GONE).with_started(Started::NO);
    Causes::from(cause).add_to_object(Some(json!({"outcome": "not_found"})))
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

pub fn stop_folder_tasks_in(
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

pub enum RevokedGrant<'a> {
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
        apply_revoke(&db, &request.grant_id, request.requested_at_ms, |grant| {
            stop_revoked(&executor, &bash, grant)
        })
        .map(|(outcome, _)| outcome)
        .map_err(|error| error.message)
    })
}

/// Delete before stopping commands, so later calls cannot get the revoked grant.
#[cfg(any(test, all(unix, feature = "test-hooks")))]
pub fn answer(
    db: Option<&GrantDb>,
    request: &Request,
    stop: impl FnOnce(RevokedGrant<'_>) -> usize,
) -> Result<Value, ErrorBody> {
    answer_with_projects(db, request, None, stop)
}

fn answer_with_projects(
    db: Option<&GrantDb>,
    request: &Request,
    projects: Option<&ProjectIndex>,
    stop: impl FnOnce(RevokedGrant<'_>) -> usize,
) -> Result<Value, ErrorBody> {
    let started = (request.operation() == REVOKE_OPERATION).then_some(Started::NO);
    let db = db.ok_or_else(|| database_unavailable("aft.db is not open", started))?;
    if request.operation() == LIST_OPERATION {
        let conn = db
            .lock()
            .map_err(|_| database_unavailable("grant database lock poisoned", started))?;
        return list_with_projects(&conn, request.agent_id(), &home_folders(), projects);
    }
    let (outcome, stopped) = apply_revoke(db, request.grant_id(), None, stop)?;
    Ok(if outcome == Outcome::Revoked {
        revoked(stopped)
    } else {
        not_found()
    })
}

pub fn apply_revoke(
    db: &crate::db::DbMutex,
    id: &str,
    requested_at_ms: Option<i64>,
    stop: impl FnOnce(RevokedGrant<'_>) -> usize,
) -> Result<(Outcome, usize), ErrorBody> {
    let conn = db
        .lock()
        .map_err(|_| database_unavailable("grant database lock poisoned", Some(Started::NO)))?;
    for revoke_program in [
        program_grants::revoke_committed,
        door_grants::revoke_committed,
    ] {
        let (program, compaction) = revoke_program(&conn, id).map_err(revoke_failure)?;
        match program {
            Revoke::Revoked(()) => {
                drop(conn);
                crate::db::store_journal::finish_revocation(compaction);
                return Ok((Outcome::Revoked, 0));
            }
            Revoke::KeptRegranted => return Ok((Outcome::KeptRegranted, 0)),
            Revoke::NotFound => {}
        }
    }
    let (remote, compaction) =
        remote_grant_rows::revoke_committed(&conn, id, requested_at_ms).map_err(revoke_failure)?;
    match remote {
        Revoke::Revoked(()) => {
            drop(conn);
            crate::db::store_journal::finish_revocation(compaction);
            return Ok((Outcome::Revoked, stop(RevokedGrant::Remote(id))));
        }
        Revoke::KeptRegranted => return Ok((Outcome::KeptRegranted, 0)),
        Revoke::NotFound => {}
    }
    let (revoked, compaction) =
        access_grant_rows::revoke_live_committed(&conn, id, requested_at_ms)
            .map_err(revoke_failure)?;
    drop(conn);
    crate::db::store_journal::finish_revocation(compaction);
    Ok(match revoked {
        Revoke::NotFound => (Outcome::NotFound, 0),
        Revoke::KeptRegranted => (Outcome::KeptRegranted, 0),
        Revoke::Revoked(row) => (Outcome::Revoked, stop(RevokedGrant::Local(&row))),
    })
}

#[cfg(test)]
#[path = "permissions_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "permission_words_tests.rs"]
mod permission_words_tests;
