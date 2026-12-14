//! The sandbox-escape card adapter for the shared consent waiter.
//!
//! A successful answer supplies the existing one-shot `esc_` host grant to the
//! normal bash rerun. The waiter, cancellation handling and withdrawal path are
//! the same ones used by worker permission cards; this module supplies only the
//! closed wire shape, outcome decoding, execution report and audit record.

use super::*;
use crate::config::{SandboxEscape, SandboxMode};
use crate::db::access_asks::{self as asks, Permission};
use crate::db::sandbox_escape_records::{self as records, NewRecord};
use aft_engine::sandbox_spawn::sandbox_escape::{EscapePlan, REFUSED_CODE};
use std::collections::HashMap;
use subc_protocol::scope::{ScopeKind, ScopeStamp};

const RUN_ONCE: &str = "run_once";
const ALLOWED_BY_SETTING: &str = "allowed_by_setting";
const DECLINE: &str = "decline";

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CardKind {
    SandboxEscape,
}

/// The exact closed object accepted by Cingulate 0.28.0.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CardFields {
    pub call_key: String,
    pub command: String,
    pub cwd: String,
    pub shell: String,
    pub escapes_level: crate::config::SandboxMode,
    pub background: bool,
    pub reason: String,
    pub expires_in_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CardRequest {
    pub kind: CardKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub require_presence: Option<bool>,
    pub sandbox_escape: CardFields,
}

impl CardFields {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.call_key.trim().is_empty() {
            return Err("call_key must be nonblank");
        }
        aft_engine::sandbox_spawn::sandbox_escape::validate_fields(&self.command, &self.reason)
            .map_or(Ok(()), |refusal| Err(refusal.message))?;
        if !Path::new(&self.cwd).is_absolute() || self.cwd.contains('\0') {
            return Err("cwd must be an absolute path without NUL");
        }
        if !Path::new(&self.shell).is_absolute() || self.shell.contains('\0') {
            return Err("shell must be an absolute path without NUL");
        }
        if aft_engine::sandbox_spawn::sandbox_escape::escaped_level_name(self.escapes_level)
            .is_none()
        {
            return Err("escapes_level must name a confined level");
        }
        if !(1..=aft_engine::sandbox_spawn::sandbox_escape::EXPIRES_IN_MS)
            .contains(&self.expires_in_ms)
        {
            return Err("expires_in_ms is out of range");
        }
        Ok(())
    }
}

/// The requester record fields AFT reads. Other served card metadata is retained
/// verbatim so contract fixtures round-trip without dropping unknown metadata.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct RequesterRecord {
    pub kind: CardKind,
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answered_choice_id: Option<String>,
    pub sandbox_escape: CardFields,
    #[serde(flatten)]
    pub metadata: serde_json::Map<String, Value>,
}

/// Phone responses use camelCase around the nested request, whose fields stay
/// snake_case. The contract tests decode both shapes.
#[cfg(test)]
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct PhoneRecord {
    pub kind: CardKind,
    #[serde(rename = "sandboxEscape")]
    pub sandbox_escape: CardFields,
    #[serde(flatten)]
    pub metadata: serde_json::Map<String, Value>,
}

#[cfg(test)]
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
pub enum AnswerRecord {
    Requester(RequesterRecord),
    Phone(PhoneRecord),
}

pub fn argument(arguments: &Value) -> Option<&Value> {
    arguments
        .get("escape_sandbox")
        .or_else(|| arguments.get("params")?.get("escape_sandbox"))
}

fn args(arguments: &Value) -> &Value {
    arguments.get("params").unwrap_or(arguments)
}

/// A codemode call files under its owning session. A worker files with its own
/// stamp; the head attribution must not be used to select the head's scope.
fn consent_stamp(identity: &RouteIdentity) -> Option<&ScopeStamp> {
    let owner = identity
        .run_owner
        .as_ref()
        .map_or(identity, |run| &run.owner_route);
    owner.scope.as_ref().filter(|stamp| match stamp.kind {
        ScopeKind::Head => true,
        ScopeKind::Worker => {
            access_grants::alfonso_worker(identity)
                && stamp
                    .attributes
                    .on_behalf_of_agent
                    .as_ref()
                    .is_some_and(|agent| !agent.is_empty())
        }
        _ => false,
    })
}

fn level(ctx: &AppContext, identity: &RouteIdentity, worker: bool) -> SandboxMode {
    crate::sandbox_spawn::with_worker_jail(worker, || {
        crate::sandbox_spawn::effective_sandbox_mode(ctx, &identity.spawn_principal)
    })
}

pub(in crate::subc) fn offered(ctx: &AppContext, identity: &RouteIdentity) -> bool {
    cfg!(any(target_os = "macos", target_os = "linux", windows))
        && !crate::sandbox_spawn::principal_requires_strict(&identity.spawn_principal)
        && consent_stamp(identity).is_some()
        && level(ctx, identity, access_grants::alfonso_worker(identity)) != SandboxMode::Off
}

fn remote_requested(arguments: &Value) -> bool {
    args(arguments)
        .get("runon")
        .and_then(Value::as_str)
        .is_some_and(|runon| !runon.trim().is_empty())
}

/// Refuse inapplicable calls before dispatch, grant creation or card filing.
pub fn preflight_response(
    executor: &Executor,
    identity: &RouteIdentity,
    request_id: &str,
    arguments: &Value,
) -> Option<Response> {
    preflight(identity, request_id, arguments, || {
        executor.actor_context(&identity.root).is_some_and(|ctx| {
            level(&ctx, identity, access_grants::alfonso_worker(identity)) != SandboxMode::Off
        })
    })
}

fn preflight(
    identity: &RouteIdentity,
    request_id: &str,
    arguments: &Value,
    sandbox_active: impl FnOnce() -> bool,
) -> Option<Response> {
    let reason = argument(arguments)?;
    let refuse = |message| Some(Response::error(request_id, REFUSED_CODE, message));
    if crate::sandbox_spawn::principal_requires_strict(&identity.spawn_principal) {
        return Some(Response::error(
            request_id,
            "sandbox_escalation_denied",
            "sandbox host escalation is unavailable to untrusted principals",
        ));
    }
    if consent_stamp(identity).is_none() {
        return refuse(aft_engine::sandbox_spawn::sandbox_escape::NO_CARD);
    }
    if remote_requested(arguments) {
        return refuse(aft_engine::sandbox_spawn::sandbox_escape::LOCAL_ONLY);
    }
    if !cfg!(any(target_os = "macos", target_os = "linux", windows)) {
        return Some(unavailable(request_id));
    }
    let Some(reason) = reason.as_str() else {
        return refuse(aft_engine::sandbox_spawn::sandbox_escape::REASON_INVALID);
    };
    let command = args(arguments)
        .get("command")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if let Some(refusal) =
        aft_engine::sandbox_spawn::sandbox_escape::validate_fields(command, reason)
    {
        return Some(Response::error(request_id, refusal.code, refusal.message));
    }
    (!sandbox_active()).then(|| unavailable(request_id))
}

pub(in crate::subc) fn dispatch_with_setting(
    dispatch: DispatchFn,
    mut request: RawRequest,
    ctx: &AppContext,
    trust: &BindTrust,
    can_start: impl Fn() -> bool,
) -> Response {
    // Let the normal handler check scanner permissions and prepare a one-shot
    // grant bound to the exact command, principal, directory and environment.
    // Only its pending escape plan is eligible for approval by the setting.
    let Some(identity) = super::super::secret_consent::current_identity().filter(|identity| {
        argument(&request.params).is_some()
            && matches!(trust, BindTrust::FirstParty)
            && matches!(identity.trust, BindTrust::FirstParty)
            && !crate::sandbox_spawn::worker_jail_active()
            && !crate::sandbox_spawn::principal_requires_strict(&identity.spawn_principal)
            && !crate::sandbox_spawn::principal_requires_strict(
                &crate::sandbox_spawn::current_authenticated_principal(),
            )
            && matches!(access_grants::ask_route(identity), AskRoute::Consent { .. })
            && access_grants::scope_grants_denial(identity).is_none()
    }) else {
        return dispatch(request, ctx);
    };

    let first = dispatch(request.clone(), ctx);
    if first.success
        || first.data["code"] != aft_engine::sandbox_spawn::sandbox_escape::REQUIRED_CODE
    {
        return first;
    }
    let settings = ctx.config_unpinned();
    if settings.sandbox.escape != SandboxEscape::Allow {
        return first;
    }
    if let Some(refusal) = preflight(&identity, &request.id, &request.params, || {
        settings.sandbox.head_enabled()
    }) {
        return refusal;
    }
    let Ok(plan) = serde_json::from_value::<EscapePlan>(first.data["sandbox_escape"].clone())
    else {
        return first;
    };
    if !plan.grant_id.starts_with("esc_") || !consent_path_representable(&plan.cwd) {
        return first;
    }
    if !can_start() {
        return unavailable(&request.id);
    }

    let call_key = new_call_key();
    let audit = escape_record(
        &identity,
        &call_key,
        &plan.command,
        &plan.cwd,
        &plan.shell,
        plan.escapes_level.as_str(),
        plan.background,
    );
    let Some(db) = ctx.db() else {
        return unavailable(&request.id);
    };
    let recorded = (|| -> Result<bool, String> {
        let conn = db.lock().map_err(|error| error.to_string())?;
        let Some(stamp) = identity.scope.as_ref() else {
            return Ok(false);
        };
        let record = || -> rusqlite::Result<bool> {
            if !can_start()
                || approval_origin_ended(&conn, &identity, &access_grants::scope_key(&identity))?
            {
                return Ok(false);
            }
            let tx = conn.unchecked_transaction()?;
            records::insert(&tx, &audit)?;
            records::note_decision(&tx, &call_key, ALLOWED_BY_SETTING)?;
            tx.commit()?;
            Ok(true)
        };
        let live_record = || match identity.run_scope.get() {
            Some(run) => run.with_live_authority(record),
            None => Some(record()),
        };
        ctx.bash_background()
            .with_live_scope(stamp, live_record)
            .flatten()
            .unwrap_or(Ok(false))
            .map_err(|error| error.to_string())
    })();
    match recorded {
        Ok(true) => {}
        Ok(false) => return unavailable(&request.id),
        Err(error) => {
            log::warn!("sandbox escape settings approval could not be recorded: {error}");
            return unavailable(&request.id);
        }
    }

    // Retain scanner approvals; the normal handler validates and consumes the
    // new host grant. Do not retry if the approved dispatch fails.
    let mut grants = request.params["permissions_granted"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    grants.push(json!(plan.grant_id));
    request.params["permissions_granted"] = json!(grants);
    let response = if can_start() {
        dispatch(request, ctx)
    } else {
        unavailable(&request.id)
    };
    let finished = (|| -> Result<(), String> {
        let conn = db.lock().map_err(|error| error.to_string())?;
        records::finish(
            &conn,
            &call_key,
            ALLOWED_BY_SETTING,
            response.data["status"]
                .as_str()
                .or_else(|| response.data["code"].as_str())
                .or(Some("completed")),
            response.data["exit_code"].as_i64(),
            response.data["task_id"].as_str(),
        )
        .map_err(|error| error.to_string())
    })();
    if let Err(error) = finished {
        log::warn!("sandbox escape settings approval outcome could not be recorded: {error}");
    }
    response
}

/// Convert the command handler's pending plan into the permission carried by
/// the existing consent flow. The extra fields remain deserializable as an
/// ordinary Shell row by an older binary, which ignores unknown object fields.
pub fn requested_permission(response: &Response) -> Option<Permission> {
    if response.success
        || response.data.get("code")?.as_str()?
            != aft_engine::sandbox_spawn::sandbox_escape::REQUIRED_CODE
    {
        return None;
    }
    let plan: EscapePlan =
        serde_json::from_value(response.data.get("sandbox_escape")?.clone()).ok()?;
    Some(Permission::SandboxEscape {
        command: plan.command,
        cwd: plan.cwd,
        permissions: vec![plan.grant_id],
        shell: plan.shell,
        escapes_level: plan.escapes_level.as_str().to_owned(),
        background: plan.background,
        reason: plan.reason,
    })
}

pub fn is_escape(permission: &Permission) -> bool {
    matches!(permission, Permission::SandboxEscape { .. })
}

#[cfg(any(unix, windows))]
pub(super) fn approve_worker_grant(call: &HeldCall, permission: &Permission) {
    if !access_grants::alfonso_worker(&call.identity) {
        return;
    }
    if let Permission::SandboxEscape { permissions, .. } = permission {
        if let Some(ctx) = call.executor.actor_context(&call.identity.root) {
            for grant in permissions {
                aft_engine::sandbox_spawn::sandbox_escape::approve_worker_grant(
                    ctx.as_ref(),
                    grant,
                );
            }
        }
    }
}

/// The transport that files `sandbox_escape` Run once cards with Cingulate.
/// Cingulate, not AFT, decides which of the person's devices may answer one.
/// Unit tests must install a fake and never fall back to the real transport.
pub fn card_transport() -> Option<Arc<dyn ConsentTransport>> {
    #[cfg(test)]
    {
        super::TEST_TRANSPORT
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
    #[cfg(not(test))]
    {
        super::transport()
    }
}

pub fn hold_budget(permission: &Permission) -> Option<Duration> {
    is_escape(permission).then_some(Duration::from_millis(
        aft_engine::sandbox_spawn::sandbox_escape::EXPIRES_IN_MS,
    ))
}

fn fields(call_key: &str, permission: &Permission) -> CardFields {
    let Permission::SandboxEscape {
        command,
        cwd,
        shell,
        escapes_level,
        background,
        reason,
        ..
    } = permission
    else {
        unreachable!("only sandbox escapes use these card fields")
    };
    CardFields {
        call_key: call_key.into(),
        command: command.clone(),
        cwd: cwd.to_string_lossy().into_owned(),
        shell: shell.to_string_lossy().into_owned(),
        escapes_level: serde_json::from_value(json!(escapes_level)).expect("valid sandbox level"),
        background: *background,
        reason: reason.clone(),
        expires_in_ms: aft_engine::sandbox_spawn::sandbox_escape::EXPIRES_IN_MS,
    }
}

pub(super) fn request_params(
    call_key: &str,
    permission: &Permission,
    card_check: CardCheck,
) -> Value {
    let request = CardRequest {
        kind: CardKind::SandboxEscape,
        require_presence: (card_check == CardCheck::TapAndCheck).then_some(true),
        sandbox_escape: fields(call_key, permission),
    };
    debug_assert!(request.sandbox_escape.validate().is_ok());
    serde_json::to_value(request).expect("sandbox escape request serializes")
}

pub fn decode_elicitation_id(request: &Value, result: &Value) -> Result<String, ConsentError> {
    if request.get("kind").and_then(Value::as_str) != Some("sandbox_escape") {
        return super::decode_elicitation_id(result);
    }
    result
        .as_object()
        .filter(|object| object.len() == 1)
        .and_then(|object| object.get("elicitation_id"))
        .and_then(Value::as_str)
        .filter(|id| id.starts_with("el_") && id.len() > 3)
        .map(str::to_owned)
        .ok_or_else(|| super::malformed("consent.request did not return an el_ elicitation_id"))
}

pub fn decode_record(record: &Value) -> Result<Settlement, ConsentError> {
    let record: RequesterRecord = serde_json::from_value(record.clone())
        .map_err(|_| super::malformed("the sandbox escape record is not understood"))?;
    match record.state.as_str() {
        "pending" => Ok(Settlement::Pending),
        "answered" => match record.answered_choice_id.as_deref() {
            Some(RUN_ONCE) if answered_by_person(&record) => Ok(Settlement::Allow {
                scope: false,
                by_user: true,
            }),
            Some(RUN_ONCE | DECLINE) => Ok(Settlement::Refused(
                aft_engine::sandbox_spawn::sandbox_escape::DECLINED_CODE.into(),
            )),
            _ => Err(super::malformed("the sandbox escape answer is unknown")),
        },
        "expired" => Ok(Settlement::Refused(
            aft_engine::sandbox_spawn::sandbox_escape::EXPIRED_CODE.into(),
        )),
        "withdrawn" => Ok(Settlement::Refused(
            aft_engine::sandbox_spawn::sandbox_escape::WITHDRAWN_CODE.into(),
        )),
        _ => Err(super::malformed("the sandbox escape state is unknown")),
    }
}

fn answered_by_person(record: &RequesterRecord) -> bool {
    match record.metadata.get("answered_by") {
        Some(answerer) => answerer.as_str() == Some("user"),
        // The requester record for a device answer can omit `answered_by`.
        // A device ID only proves provenance when no explicit answerer contradicts it.
        None => record
            .metadata
            .get("answered_device")
            .and_then(Value::as_str)
            .is_some_and(|device| !device.trim().is_empty()),
    }
}

/// Prepare a sandbox card in the same access_asks row machinery as a shell
/// permission. The row's added variant remains readable as Shell by old builds.
pub(super) fn prepare(
    conn: &rusqlite::Connection,
    identity: &RouteIdentity,
    tool: &str,
    arguments: &Value,
    permission: &Permission,
    own_holder: Option<&str>,
    card_check: CardCheck,
) -> rusqlite::Result<Prep> {
    let stamp =
        consent_stamp(identity).expect("sandbox escape preflight requires an approval scope");
    // Key the ask to the caller so a codemode retry keeps approvals for paths
    // flagged by the shell scanner, even though its session owns the card.
    let key = AskKey {
        scope: access_grants::scope_key(identity),
        args_hash: args_hash(identity, tool, arguments),
    };
    let selector = selector(stamp);
    if let Some(record) = asks::get(conn, &key)? {
        if let (Some(call_key), Some(request), Some(grant)) = (
            record.call_key.clone(),
            record
                .request
                .clone()
                .filter(|request| presence::matches(request, card_check)),
            record.pending.clone(),
        ) {
            let grant = refreshed_grant(conn, &key, &call_key, &request, grant, permission)?;
            return Ok(Prep::Ask(Prepared {
                key,
                call_key,
                reused_file_card: false,
                request,
                selector,
                grant,
            }));
        }
        if record.holder_is_live() && record.holder.as_deref() != own_holder {
            return Ok(Prep::Busy);
        }
        if record.call_key.is_none() && !record.holder_is_live() {
            asks::discard(conn, &key)?;
        }
    }
    let call_key = new_call_key();
    let request = request_params(&call_key, permission, card_check);
    asks::open_permission(
        conn,
        &key,
        &call_key,
        &serde_json::to_value(&selector).expect("scope selector is JSON"),
        &request,
        permission,
        crate::db::call_ledger::now_ms(),
    )?;
    let Permission::SandboxEscape {
        command,
        cwd,
        shell,
        escapes_level,
        background,
        ..
    } = permission
    else {
        unreachable!()
    };
    records::insert(
        conn,
        &escape_record(
            identity,
            &call_key,
            command,
            cwd,
            shell,
            escapes_level,
            *background,
        ),
    )?;
    Ok(Prep::Ask(Prepared {
        key,
        call_key,
        reused_file_card: false,
        request,
        selector,
        grant: permission.clone(),
    }))
}

fn escape_record(
    identity: &RouteIdentity,
    call_key: &str,
    command: &str,
    cwd: &Path,
    shell: &Path,
    escapes_level: &str,
    background: bool,
) -> NewRecord {
    NewRecord {
        call_key: call_key.into(),
        requested_at_ms: crate::db::call_ledger::now_ms(),
        caller_session: identity.session.clone(),
        caller_scope: identity
            .scope
            .as_ref()
            .map_or_else(|| "unknown".into(), |scope| scope.scope_ref.clone()),
        agent_id: consent_stamp(identity).and_then(|stamp| {
            stamp
                .attributes
                .agent_id
                .clone()
                .or_else(|| stamp.attributes.on_behalf_of_agent.clone())
        }),
        command: command.into(),
        cwd: cwd.to_string_lossy().into_owned(),
        shell: shell.to_string_lossy().into_owned(),
        escapes_level: escapes_level.into(),
        background,
    }
}

/// Choose the escape grant a retry of a still-open card carries.
///
/// The one-shot host grant lives only in the memory of the AFT process that
/// minted it, while the open card is saved in aft.db. After a restart the saved
/// grant no longer exists, so an approved card would rerun with a grant the host
/// refuses. The retry has just minted a fresh grant for the same command, so the
/// saved card takes that grant instead. The card's identity is its call key and
/// the displayed fields, never the grant id, so the person still sees one card.
/// Only a grant whose card would read exactly like the saved one replaces it:
/// if the shell, level or any other displayed field changed, the person never
/// saw the new grant's command, and the saved grant stays.
fn refreshed_grant(
    conn: &rusqlite::Connection,
    key: &AskKey,
    call_key: &str,
    request: &Value,
    saved: Permission,
    fresh: &Permission,
) -> rusqlite::Result<Permission> {
    if !is_escape(&saved)
        || !is_escape(fresh)
        || saved == *fresh
        || request_params(
            call_key,
            fresh,
            if presence::required(request) {
                CardCheck::TapAndCheck
            } else {
                CardCheck::Tap
            },
        ) != *request
    {
        return Ok(saved);
    }
    Ok(if asks::refresh_pending(conn, key, call_key, fresh)? {
        fresh.clone()
    } else {
        saved
    })
}

// The post-wait execution/report step needs the call key that preparation may
// have recovered from an earlier detached call. Route and correlation identify
// this in-flight call without putting that mutable detail into the request row.
static ACTIVE: std::sync::LazyLock<StdMutex<HashMap<(RouteChannel, u64), String>>> =
    std::sync::LazyLock::new(|| StdMutex::new(HashMap::new()));

pub(super) fn track(call: &HeldCall, prep: &Prepared) {
    if !is_escape(&prep.grant) {
        return;
    }
    ACTIVE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert((call.route, call.corr), prep.call_key.clone());
}

fn take_call_key(call: &HeldCall) -> Option<String> {
    ACTIVE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(&(call.route, call.corr))
}

pub(super) async fn note_filed(call: &HeldCall, prep: &Prepared, elicitation: &str) {
    if !is_escape(&prep.grant) {
        return;
    }
    let call_key = prep.call_key.clone();
    let id = elicitation.to_owned();
    if let Err(error) = with_db(call, move |conn, _| {
        records::note_elicitation(conn, &call_key, &id)
    })
    .await
    {
        log::warn!("sandbox escape filing record failed: {error}");
    }
}

pub(super) async fn note_settlement(
    call: &HeldCall,
    prep: &Prepared,
    settled: &Settlement,
    _elicitation: &str,
) {
    if !is_escape(&prep.grant) {
        return;
    }
    let decision = match settled {
        Settlement::Allow { .. } => RUN_ONCE,
        Settlement::Deny { .. } => DECLINE,
        Settlement::Refused(code)
            if code == aft_engine::sandbox_spawn::sandbox_escape::DECLINED_CODE =>
        {
            DECLINE
        }
        Settlement::Refused(code)
            if code == aft_engine::sandbox_spawn::sandbox_escape::EXPIRED_CODE =>
        {
            "expired"
        }
        Settlement::Refused(_) => "withdrawn",
        Settlement::Pending => return,
    };
    let call_key = prep.call_key.clone();
    if let Err(error) = with_db(call, move |conn, _| {
        records::note_decision(conn, &call_key, decision)
    })
    .await
    {
        log::warn!("sandbox escape decision record failed: {error}");
    }
}

fn refusal_for_code(code: &str) -> (&'static str, &'static str) {
    match code {
        aft_engine::sandbox_spawn::sandbox_escape::DECLINED_CODE | "access_declined" => (
            aft_engine::sandbox_spawn::sandbox_escape::DECLINED_CODE,
            aft_engine::sandbox_spawn::sandbox_escape::DECLINED,
        ),
        aft_engine::sandbox_spawn::sandbox_escape::EXPIRED_CODE | ACCESS_TIMEOUT => (
            aft_engine::sandbox_spawn::sandbox_escape::EXPIRED_CODE,
            aft_engine::sandbox_spawn::sandbox_escape::EXPIRED,
        ),
        aft_engine::sandbox_spawn::sandbox_escape::WITHDRAWN_CODE | "access_withdrawn" => (
            aft_engine::sandbox_spawn::sandbox_escape::WITHDRAWN_CODE,
            aft_engine::sandbox_spawn::sandbox_escape::WITHDRAWN,
        ),
        _ => (
            aft_engine::sandbox_spawn::sandbox_escape::UNAVAILABLE_CODE,
            aft_engine::sandbox_spawn::sandbox_escape::UNAVAILABLE,
        ),
    }
}

pub fn refused_answer(call: &HeldCall, code: &str) -> Response {
    let (code, message) = refusal_for_code(code);
    Response::error(&call.request_id, code, message)
}

pub fn unavailable_answer(call: &HeldCall) -> Response {
    unavailable(&call.request_id)
}

fn unavailable(request_id: &str) -> Response {
    Response::error(
        request_id,
        aft_engine::sandbox_spawn::sandbox_escape::UNAVAILABLE_CODE,
        aft_engine::sandbox_spawn::sandbox_escape::UNAVAILABLE,
    )
}

pub fn expired_answer(call: &HeldCall) -> Response {
    refused_answer(
        call,
        aft_engine::sandbox_spawn::sandbox_escape::EXPIRED_CODE,
    )
}

struct ObservedResponse {
    success: bool,
    code: Option<String>,
    status: Option<String>,
    exit_code: Option<i64>,
    task_id: Option<String>,
}

#[derive(Debug)]
struct Completion {
    decision: String,
    elicitation_id: Option<String>,
    execution: Option<&'static str>,
    reason: Option<&'static str>,
}

/// Settle the sandbox escape record and, only for an answered run_once card, report
/// whether the approved command launched. Refusals and expired cards have no
/// answered grant and therefore receive no execution report.
pub async fn complete(call: &HeldCall, result: Option<&(Response, Option<String>)>) {
    let Some(call_key) = take_call_key(call) else {
        return;
    };
    let response = result.map(|result| ObservedResponse {
        success: result.0.success,
        code: result
            .0
            .data
            .get("code")
            .and_then(Value::as_str)
            .map(str::to_owned),
        status: result
            .0
            .data
            .get("status")
            .and_then(Value::as_str)
            .map(str::to_owned),
        exit_code: result.0.data.get("exit_code").and_then(Value::as_i64),
        task_id: result
            .0
            .data
            .get("task_id")
            .and_then(Value::as_str)
            .map(str::to_owned),
    });
    let scope_ended = call
        .identity
        .run_scope
        .get()
        .is_some_and(|scope| scope.revoked());
    let detached = call.connection_cancel.is_cancelled() || call.drain.is_active();
    let completed = match with_db(call, move |conn, _| {
        let Some(row) = records::get(conn, &call_key)? else {
            return Ok(None);
        };
        let approved = row.decision == RUN_ONCE;
        let response_code = response.as_ref().and_then(|response| {
            (!response.success)
                .then_some(response.code.as_deref())
                .flatten()
        });
        let decision = if approved {
            RUN_ONCE
        } else {
            match response_code {
                Some(aft_engine::sandbox_spawn::sandbox_escape::DECLINED_CODE) => DECLINE,
                Some(aft_engine::sandbox_spawn::sandbox_escape::EXPIRED_CODE) => "expired",
                Some(aft_engine::sandbox_spawn::sandbox_escape::WITHDRAWN_CODE) => "withdrawn",
                Some(_) => "unavailable",
                None if detached => "requested",
                None => "withdrawn",
            }
        };
        let terminal_status = response.as_ref().and_then(|response| {
            response.status.as_deref().filter(|status| {
                matches!(
                    *status,
                    "completed" | "failed" | "killed" | "timed_out" | "fate_unknown"
                )
            })
        });
        let exit_status = approved.then(|| {
            response.as_ref().map_or("outcome_unknown", |response| {
                response
                    .status
                    .as_deref()
                    .or(response_code)
                    .unwrap_or("completed")
            })
        });
        let exit_code = response.as_ref().and_then(|response| response.exit_code);
        let task_id = response
            .as_ref()
            .and_then(|response| response.task_id.as_deref());
        records::finish(conn, &call_key, decision, exit_status, exit_code, task_id)?;
        let execution = approved.then(|| {
            if response.is_none() {
                "outcome_unknown"
            } else if response.as_ref().is_some_and(|response| {
                response.success || terminal_status.is_some() || response.task_id.is_some()
            }) {
                "executed"
            } else {
                "approved_not_executed"
            }
        });
        let reason = (execution == Some("approved_not_executed")).then(|| {
            if scope_ended {
                "session_ended"
            } else if !Path::new(&row.cwd).is_dir() {
                "target_gone"
            } else {
                "refused_at_dispatch"
            }
        });
        Ok(Some(Completion {
            decision: decision.to_owned(),
            elicitation_id: row.elicitation_id,
            execution,
            reason,
        }))
    })
    .await
    {
        Ok(completion) => completion,
        Err(error) => {
            log::warn!("sandbox escape completion record failed: {error}");
            None
        }
    };
    let Some(completed) = completed else {
        return;
    };
    debug_assert!(!completed.decision.is_empty());
    let (Some(elicitation_id), Some(execution)) = (completed.elicitation_id, completed.execution)
    else {
        return;
    };
    let Some(transport) = card_transport() else {
        log::warn!("sandbox escape execution report has no consent transport");
        return;
    };
    let Some(stamp) = consent_stamp(&call.identity) else {
        return;
    };
    let mut params = json!({"elicitation_id": elicitation_id, "execution": execution});
    if let Some(reason) = completed.reason {
        params["reason"] = json!(reason);
    }
    let report = ConsentCall {
        scope: selector(stamp),
        project_root: call.identity.project_root.clone(),
        session: call.identity.session.clone(),
        method: "consent.report_execution",
        params,
        timeout: UNARY_TIMEOUT,
    };
    if let Err(error) = transport.call(report).await {
        // Once an answered card has been acknowledged, Cingulate may delete its
        // retained record (prune it). No card is then left to attach an execution
        // report to, so reporting is too late. Other failures are also not
        // retried here: a duplicate execution report is never a reason to rerun
        // the approved command.
        log::warn!("sandbox escape execution report failed: {error:?}");
    }
}
