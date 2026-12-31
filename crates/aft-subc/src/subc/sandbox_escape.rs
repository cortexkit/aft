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
#[cfg(unix)]
use aft_engine::sandbox_spawn::sandbox_escape::{AlwaysPrograms, ProgramOfferRefusal};
use aft_engine::sandbox_spawn::sandbox_escape::{EscapePlan, REFUSED_CODE};
use std::collections::HashMap;
use subc_protocol::scope::{ScopeKind, ScopeStamp};

const RUN_ONCE: &str = "run_once";
const ALLOWED_BY_SETTING: &str = "allowed_by_setting";
const DECLINE: &str = "decline";
#[cfg(unix)]
const ALWAYS_PROGRAMS: &str = "always_programs";
#[cfg(unix)]
const LIVE_ESCAPE_ONLY: &str = "_live_escape_only";
#[cfg(unix)]
pub(super) const ALWAYS_CAPABILITY: &str = "sandbox-escape-always/v1";
pub(super) const PARTLY_READ_CAPABILITY: &str = "sandbox-escape-partly-read/v1";
pub(super) const COMMAND_NOTE_CAPABILITY: &str = "sandbox-escape-command-note/v1";
const PARTLY_READ: &str = "partly_read";
const COMMAND_NOTE: &str = "command_note";

#[cfg(unix)]
#[path = "sandbox_escape/program_offer.rs"]
mod program_offer;
#[cfg(unix)]
pub(in crate::subc) use program_offer::save_recovered;
#[cfg(unix)]
type OfferDrafts = Vec<aft_engine::sandbox_spawn::sandbox_escape::ProgramOfferDraft>;
#[cfg(not(unix))]
type OfferDrafts = ();

#[path = "sandbox_escape/head_route.rs"]
pub(in crate::subc) mod head_route;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CardKind {
    SandboxEscape,
}

/// The closed sandbox-escape request object accepted by Cingulate.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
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
    /// Approvals' partly-read mark. Only `Some(true)` is ever sent; the reader
    /// also accepts `Some(false)` back and refuses `null`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present_partly_read"
    )]
    pub partly_read: Option<bool>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present_command_note"
    )]
    pub command_note: Option<CommandNote>,
    #[cfg(unix)]
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present_offer"
    )]
    pub always_programs: Option<AlwaysPrograms>,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandNote {
    pub text: String,
    pub words: cortexkit_causes::Text,
}

fn present_command_note<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<CommandNote>, D::Error> {
    CommandNote::deserialize(d).map(Some)
}

#[cfg(unix)]
fn present_offer<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<AlwaysPrograms>, D::Error> {
    AlwaysPrograms::deserialize(d).map(Some)
}

fn present_partly_read<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<bool>, D::Error> {
    bool::deserialize(d).map(Some)
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CardRequest {
    pub kind: CardKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub require_presence: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub everyday: Option<bool>,
    pub sandbox_escape: CardFields,
}

impl CardFields {
    pub fn validate(&self) -> Result<(), &'static str> {
        self.validate_for(false)
    }

    pub(in crate::subc) fn validate_for(&self, door: bool) -> Result<(), &'static str> {
        if self.call_key.trim().is_empty() {
            return Err("call_key must be nonblank");
        }
        use aft_engine::sandbox_spawn::sandbox_escape::{validate_door_fields, validate_fields};
        let invalid = if door {
            validate_door_fields(&self.command, &self.reason)
        } else {
            validate_fields(&self.command, &self.reason)
        };
        if let Some(refusal) = invalid {
            return Err(refusal.message);
        }
        // The folder and the shell are in the spelling Approvals accepts, not
        // merely in one that this system would open.
        let agreed = |path: &str| consent_path_text(Path::new(path)).as_deref() == Some(path);
        if !agreed(&self.cwd) {
            return Err("cwd must be an absolute path without NUL");
        }
        if !agreed(&self.shell) {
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
        #[cfg(unix)]
        if self
            .always_programs
            .as_ref()
            .is_some_and(|offer| !offer.is_valid())
        {
            return Err("always_programs is not a valid program offer");
        }
        #[cfg(unix)]
        if self.partly_read == Some(true) && self.always_programs.is_some() {
            return Err("partly_read cannot be combined with always_programs");
        }
        if let Some(note) = &self.command_note {
            if self.partly_read == Some(true) {
                return Err("command_note cannot be combined with partly_read");
            }
            if note.text.trim().is_empty()
                || note.text.chars().count() > 500
                || note.text.chars().any(|ch| {
                    ch.is_control()
                        || matches!(ch, '\u{061c}' | '\u{200e}' | '\u{200f}')
                        || matches!(ch, '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
                })
                || note.words.check().is_err()
            {
                return Err("command_note must carry one short readable line and valid words");
            }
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
#[cfg(feature = "test-hooks")]
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct PhoneRecord {
    pub kind: CardKind,
    #[serde(rename = "sandboxEscape")]
    pub sandbox_escape: CardFields,
    #[serde(flatten)]
    pub metadata: serde_json::Map<String, Value>,
}

#[cfg(feature = "test-hooks")]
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
    if owner.personal_permissions() {
        return None;
    }
    owner.scope.as_ref().filter(|stamp| match stamp.kind {
        ScopeKind::Head => true,
        _ if aft_base::scope_policy::is_coding_worker(stamp) => {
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

/// The agent a card's records name. A session without an agent has none; an
/// empty id counts as none, or all such sessions would appear as one agent.
fn agent_of(stamp: &ScopeStamp) -> Option<String> {
    let attributes = &stamp.attributes;
    [&attributes.agent_id, &attributes.on_behalf_of_agent]
        .into_iter()
        .flatten()
        .find(|agent| !agent.is_empty())
        .cloned()
}

pub(in crate::subc) fn head_default_scope(
    ctx: &AppContext,
    identity: Option<&RouteIdentity>,
) -> crate::sandbox_spawn::HeadEscapeScope {
    // A connected plugin can name a harness without a scope that can ask the
    // person to approve a host command. Use the same check as escape preflight.
    crate::sandbox_spawn::head_escape_scope(
        ctx.is_daemon_mode()
            && identity.is_some_and(|identity| {
                !crate::sandbox_spawn::principal_requires_strict(&identity.spawn_principal)
                    // A personal subagent inherits the main chat's sandbox
                    // default, not the ability to ask for a managed escape.
                    && (identity.personal_permissions()
                        || consent_stamp(identity).is_some_and(|stamp| stamp.kind == ScopeKind::Head))
            }),
    )
}

pub(in crate::subc) fn head_launch_scope(
    ctx: &AppContext,
    identity: Option<&RouteIdentity>,
    worker: bool,
) -> crate::sandbox_spawn::HeadEscapeScope {
    let scope = head_default_scope(ctx, identity);
    if !worker && ctx.config().sandbox.profile_explicit.head_off_from_project {
        if let Some(identity) = identity {
            if crate::sandbox_spawn::effective_sandbox_mode(ctx, &identity.spawn_principal)
                == SandboxMode::Credentials
            {
                tracing::warn!(
                    setting = "sandbox.profile.head",
                    tier = "project",
                    value = "off",
                    "Projects may only select a stricter sandbox profile; ignoring the project setting"
                );
            }
        }
    }
    scope
}

fn level(ctx: &AppContext, identity: &RouteIdentity, worker: bool) -> SandboxMode {
    let _head_default = head_default_scope(ctx, Some(identity));
    crate::sandbox_spawn::with_worker_jail(worker, || {
        crate::sandbox_spawn::effective_sandbox_mode(ctx, &identity.spawn_principal)
    })
}

pub(in crate::subc) fn offered(identity: &RouteIdentity) -> bool {
    cfg!(any(target_os = "macos", target_os = "linux", windows))
        && !crate::sandbox_spawn::principal_requires_strict(&identity.spawn_principal)
        && consent_stamp(identity).is_some()
}

pub(in crate::subc) fn active(ctx: &AppContext, identity: &RouteIdentity) -> bool {
    level(ctx, identity, access_grants::alfonso_worker(identity)) != SandboxMode::Off
}

/// Guide the caller using the schema it carried, not the one a fresh catalog
/// would serve at the current level.
pub(in crate::subc) fn offered_scope(
    ctx: &AppContext,
    identity: Option<&RouteIdentity>,
    schema_pin: Option<&str>,
) -> crate::bash_background::closed_login::CanAskScope {
    let eligible = identity.is_some_and(|identity| offered(identity) && active(ctx, identity));
    let has_argument =
        schema_pin.and_then(crate::subc::tool_provider::versions::shell_pin_has_escape);
    crate::bash_background::closed_login::escape_advice_scope(eligible, has_argument)
}

fn remote_requested(arguments: &Value) -> bool {
    args(arguments)
        .get("runon")
        .and_then(Value::as_str)
        .is_some_and(|runon| !runon.trim().is_empty())
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux", windows)))]
mod head_default_tests {
    use super::*;
    use crate::config_resolve::{resolve_config_for_mode, ConfigMode, ConfigTier};
    use crate::sandbox_spawn::with_implicit_profile_availability_for_test;

    #[test]
    fn personal_subagent_uses_the_main_sandbox_profile_without_a_managed_escape() {
        use super::super::super::route_test_fixtures::chat_route;
        let (dir, ctx, head, _) = setup();
        ctx.app()
            .set_subc_connection_file(dir.path().join("connection.json"));
        ctx.update_config(|cfg| {
            cfg.sandbox.profile.worker = SandboxMode::Strict;
            cfg.sandbox.profile_explicit.worker = true;
        });
        with_implicit_profile_availability_for_test(true, || {
            for (kind, personal, expected) in [
                (ScopeKind::Head, true, SandboxMode::Credentials),
                (ScopeKind::Worker, true, SandboxMode::Credentials),
                (ScopeKind::Worker, false, SandboxMode::Strict),
            ] {
                let route = chat_route(&head.root, "sandbox-chat", kind, personal);
                let jailed = access_grants::alfonso_worker(&route);
                assert_eq!(jailed, !personal);
                assert_eq!(level(&ctx, &route, jailed), expected);
                if personal {
                    assert!(!offered(&route));
                }
            }
        });
    }

    fn setup() -> (
        tempfile::TempDir,
        Arc<AppContext>,
        RouteIdentity,
        RouteIdentity,
    ) {
        use super::super::super::test_support::*;
        let (dir, root) = test_root("implicit-head");
        let plugin =
            route_identity_with_harness(&root, "plugin", BindTrust::FirstParty, "opencode");
        let mut head = route_identity_with_harness(&root, "head", BindTrust::FirstParty, "runner");
        Arc::get_mut(&mut head.0).unwrap().scope = Some(
            serde_json::from_value(json!({
                "owner": {"kind":"reserved", "module_id":"prefrontal-core"},
                "ref": "head-scope", "scope_epoch": 1, "kind": "head", "owner_authorized": true,
            }))
            .unwrap(),
        );
        (dir, test_ctx(), head, plugin)
    }

    #[test]
    fn implicit_head_uses_credentials_only_when_the_route_can_file_a_card() {
        let (dir, ctx, head, plugin) = setup();
        with_implicit_profile_availability_for_test(true, || {
            assert_eq!(level(&ctx, &head, false), SandboxMode::Off);
            ctx.app()
                .set_subc_connection_file(dir.path().join("connection.json"));
            assert_eq!(level(&ctx, &plugin, false), SandboxMode::Off);
            assert!(!offered(&plugin));
            assert_eq!(level(&ctx, &head, false), SandboxMode::Credentials);
            assert!(offered(&head));
            let args = json!({"command":"git status", "escape_sandbox":"Check the host checkout"});
            let active = || level(&ctx, &head, false) != SandboxMode::Off;
            assert!(preflight(&head, "escape", &args, active).unwrap());
            let refused = preflight(&plugin, "escape", &args, || true).unwrap_err();
            assert_eq!(
                refused.data["message"],
                aft_engine::sandbox_spawn::sandbox_escape::NO_CARD
            );
            {
                let _scope = head_launch_scope(&ctx, Some(&head), false);
                assert!(crate::sandbox_spawn::native_sandbox_enforced(
                    &ctx,
                    &head.spawn_principal
                ));
            }
            assert!(!crate::sandbox_spawn::native_sandbox_enforced(
                &ctx,
                &head.spawn_principal
            ));
        });
    }

    #[test]
    fn implicit_head_falls_back_but_an_explicit_credentials_level_stays_active() {
        let (dir, ctx, head, _) = setup();
        ctx.app()
            .set_subc_connection_file(dir.path().join("connection.json"));
        with_implicit_profile_availability_for_test(true, || {
            assert_eq!(level(&ctx, &head, false), SandboxMode::Credentials);
        });
        with_implicit_profile_availability_for_test(false, || {
            assert_eq!(level(&ctx, &head, false), SandboxMode::Off);
            let args = json!({"command":"git status", "escape_sandbox":"Check the host checkout"});
            assert!(!preflight(&head, "escape", &args, || {
                level(&ctx, &head, false) != SandboxMode::Off
            })
            .unwrap());
            ctx.update_config(|cfg| {
                cfg.sandbox.profile.head = SandboxMode::Credentials;
                cfg.sandbox.profile_explicit.head = true;
            });
            assert_eq!(level(&ctx, &head, false), SandboxMode::Credentials);
        });
    }

    #[test]
    fn implicit_head_is_a_project_floor_but_personal_off_wins() {
        let (dir, ctx, head, plugin) = setup();
        ctx.app()
            .set_subc_connection_file(dir.path().join("connection.json"));
        let profile = |head| json!({"sandbox": {"profile": {"head": head}}});
        let tier = |tier: &str, doc: Value| ConfigTier {
            tier: tier.into(),
            source: tier.into(),
            doc: doc.to_string(),
        };
        with_implicit_profile_availability_for_test(true, || {
            for (user, project, expected) in [
                (json!({}), profile("off"), SandboxMode::Credentials),
                (
                    json!({}),
                    json!({"harnesses":{"runner":profile("off")}}),
                    SandboxMode::Credentials,
                ),
                (profile("off"), json!({}), SandboxMode::Off),
                (
                    json!({"harnesses":{"runner":profile("off")}}),
                    json!({}),
                    SandboxMode::Off,
                ),
                (json!({}), profile("standard"), SandboxMode::Standard),
                (profile("strict"), profile("off"), SandboxMode::Strict),
            ] {
                let config = resolve_config_for_mode(
                    &[tier("user", user.clone()), tier("project", project.clone())],
                    Some(&crate::harness::Harness::Runner),
                    ConfigMode::Subc(None),
                );
                assert!(config.errors.is_empty(), "{:?}", config.errors);
                let configured = config.config.sandbox.profile.head;
                ctx.update_config(|cfg| cfg.sandbox = config.config.sandbox);
                assert_eq!(level(&ctx, &head, false), expected, "{user}, {project}");
                assert_eq!(level(&ctx, &plugin, false), configured, "{user}, {project}");
            }
        });
    }
}

/// Refuse inapplicable calls before dispatch, grant creation or card filing.
pub fn preflight_response(
    executor: &Executor,
    identity: &RouteIdentity,
    request_id: &str,
    arguments: &Value,
) -> Option<Response> {
    preflight_for_call(executor, identity, request_id, arguments).err()
}

/// A valid escape argument needs no approval flow when the command is already
/// going to run without an OS sandbox.
pub(in crate::subc) fn preflight_for_call(
    executor: &Executor,
    identity: &RouteIdentity,
    request_id: &str,
    arguments: &Value,
) -> Result<bool, Response> {
    preflight(identity, request_id, arguments, || {
        executor
            .actor_context(&identity.root)
            .is_none_or(|ctx| active(&ctx, identity))
    })
}

fn preflight(
    identity: &RouteIdentity,
    request_id: &str,
    arguments: &Value,
    sandbox_active: impl FnOnce() -> bool,
) -> Result<bool, Response> {
    let Some(reason) = argument(arguments) else {
        return Ok(false);
    };
    let refuse = |message| Err(Response::error(request_id, REFUSED_CODE, message));
    if crate::sandbox_spawn::principal_requires_strict(&identity.spawn_principal) {
        return Err(Response::error(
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
    if !sandbox_active() {
        return Ok(false);
    }
    if !cfg!(any(target_os = "macos", target_os = "linux", windows)) {
        return Err(unavailable(request_id));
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
        return Err(Response::error(request_id, refusal.code, refusal.message));
    }
    Ok(true)
}

pub fn dispatch_with_setting(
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
    // The setting answers whether a command may leave the sandbox, not whether
    // it may touch a folder outside the project. Only the card answers both.
    if first.data[aft_engine::sandbox_spawn::sandbox_escape::CARD_COVERS_OUTSIDE] == true {
        return first;
    }
    // The plan above exists only for a command that a sandbox would hold, so
    // the level needs no second look.
    if let Err(refusal) = preflight(&identity, &request.id, &request.params, || true) {
        return refusal;
    }
    let Ok(plan) = serde_json::from_value::<EscapePlan>(first.data["sandbox_escape"].clone())
    else {
        return first;
    };
    if !plan.grant_id.starts_with("esc_")
        || consent_path_text(&plan.cwd).is_none()
        || consent_path_text(&plan.shell).is_none()
    {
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
        partly_read: plan.partly_read,
    })
}

pub fn is_escape(permission: &Permission) -> bool {
    matches!(permission, Permission::SandboxEscape { .. })
}

#[cfg(any(unix, windows))]
pub(super) fn approve_worker_grant(
    call: &HeldCall,
    permission: &Permission,
    #[cfg_attr(not(target_os = "linux"), allow(unused_variables))] run_once: bool,
) {
    #[cfg(windows)]
    if !access_grants::alfonso_worker(&call.identity) {
        return;
    }
    if let Permission::SandboxEscape { permissions, .. } = permission {
        if let Some(ctx) = call.executor.actor_context(&call.identity.root) {
            for grant in permissions {
                #[cfg(target_os = "linux")]
                if run_once {
                    aft_engine::sandbox_spawn::sandbox_escape::approve_run_once_grant(
                        ctx.as_ref(),
                        grant,
                    );
                    continue;
                }
                aft_engine::sandbox_spawn::sandbox_escape::approve_worker_grant(
                    ctx.as_ref(),
                    grant,
                );
            }
        }
    }
}

pub(super) fn answered_run_once(permission: &Permission, record: &Value, by_user: bool) -> bool {
    cfg!(target_os = "linux")
        && by_user
        && is_escape(permission)
        && record["state"].as_str() == Some("answered")
        && record["answered_choice_id"].as_str() == Some(RUN_ONCE)
}

#[cfg(all(test, target_os = "linux"))]
mod run_once_session_tests {
    use super::*;

    #[test]
    fn linux_run_once_session_requires_explicit_person_choice() {
        let permission = Permission::SandboxEscape {
            command: "/bin/pwd".into(),
            cwd: "/fixture".into(),
            permissions: vec!["esc_fixture".into()],
            shell: "/bin/sh".into(),
            escapes_level: "strict".into(),
            background: false,
            reason: "Fixture".into(),
            partly_read: false,
        };
        for (choice, by_user, state, expected) in [
            (Some(RUN_ONCE), true, "answered", true),
            (Some(ALWAYS_PROGRAMS), true, "answered", false),
            (None, true, "answered", false),
            (Some(RUN_ONCE), false, "answered", false),
            (Some(RUN_ONCE), true, "pending", false),
        ] {
            let record = json!({"state": state, "answered_choice_id": choice});
            assert_eq!(answered_run_once(&permission, &record, by_user), expected);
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
        cwd: path_field(cwd),
        shell: path_field(shell),
        escapes_level: serde_json::from_value(json!(escapes_level)).expect("valid sandbox level"),
        background: *background,
        reason: reason.clone(),
        expires_in_ms: aft_engine::sandbox_spawn::sandbox_escape::EXPIRES_IN_MS,
        partly_read: None,
        command_note: None,
        #[cfg(unix)]
        always_programs: None,
    }
}

pub fn request_params(call_key: &str, permission: &Permission) -> Value {
    let request = CardRequest {
        kind: CardKind::SandboxEscape,
        require_presence: None,
        everyday: None,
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
    decode_answer(record, None).map(|(settled, _)| settled)
}

#[cfg(unix)]
pub(super) fn decode_for_prep(
    prep: &Prepared,
    record: &Value,
    elicitation: &str,
) -> Result<(Settlement, Option<bool>), ConsentError> {
    if !is_escape(&prep.grant) {
        return super::decode_record(record).map(|settled| (settled, None));
    }
    let offer = prep.request["sandbox_escape"].get(ALWAYS_PROGRAMS);
    // The local offer, not the echoed card body, determines which flag is legal.
    let decoded = decode_answer(record, offer.map(|offer| offer.get("worktrees").is_some()))?;
    if decoded.1.is_some()
        && (record["elicitation_id"].as_str() != Some(elicitation)
            || record["sandbox_escape"]["call_key"].as_str() != Some(prep.call_key.as_str()))
    {
        return Ok((
            Settlement::Refused(aft_engine::sandbox_spawn::sandbox_escape::DECLINED_CODE.into()),
            None,
        ));
    }
    Ok(decoded)
}

#[cfg(not(unix))]
pub(super) fn decode_for_prep(
    _prep: &Prepared,
    record: &Value,
    _elicitation: &str,
) -> Result<(Settlement, Option<bool>), ConsentError> {
    super::decode_record(record).map(|settled| (settled, None))
}

pub fn decode_answer(
    record: &Value,
    #[cfg_attr(not(unix), allow(unused_variables))] offered_worktrees: Option<bool>,
) -> Result<(Settlement, Option<bool>), ConsentError> {
    let record: RequesterRecord = serde_json::from_value(record.clone())
        .map_err(|_| super::malformed("the sandbox escape record is not understood"))?;
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut save_worktrees = None;
    #[cfg(unix)]
    let flag = record.metadata.get("include_worktrees");
    let run_once_valid = || {
        #[cfg(unix)]
        if flag.is_some() {
            return false;
        }
        answered_by_person(&record.metadata)
    };
    let declined =
        || Settlement::Refused(aft_engine::sandbox_spawn::sandbox_escape::DECLINED_CODE.into());
    let allow = || Settlement::Allow {
        scope: false,
        by_user: true,
    };
    let result = match record.state.as_str() {
        "pending" => Ok(Settlement::Pending),
        "answered" => match record.answered_choice_id.as_deref() {
            Some(RUN_ONCE) if run_once_valid() => Ok(allow()),
            #[cfg(unix)]
            Some(ALWAYS_PROGRAMS) if answered_by_person(&record.metadata) => {
                save_worktrees = match (offered_worktrees, flag) {
                    (Some(true), Some(flag)) => flag.as_bool(),
                    (Some(false), None) => Some(false),
                    _ => None,
                };
                Ok(if save_worktrees.is_some() {
                    allow()
                } else {
                    declined()
                })
            }
            #[cfg(unix)]
            Some(ALWAYS_PROGRAMS) => Ok(declined()),
            Some(RUN_ONCE | DECLINE) => Ok(declined()),
            _ => Err(super::malformed("the sandbox escape answer is unknown")),
        },
        "expired" => Ok(Settlement::Refused(
            aft_engine::sandbox_spawn::sandbox_escape::EXPIRED_CODE.into(),
        )),
        "withdrawn" => Ok(Settlement::Refused(
            aft_engine::sandbox_spawn::sandbox_escape::WITHDRAWN_CODE.into(),
        )),
        _ => Err(super::malformed("the sandbox escape state is unknown")),
    }?;
    Ok((result, save_worktrees))
}

/// A resend of a live-only card starts at the saved ask, not at command
/// preparation. In particular it must not run a provider or mint a new token.
#[cfg(unix)]
pub(in crate::subc) async fn resume_live_escape(call: &HeldCall) -> Option<(Response, String)> {
    argument(&call.arguments)?;
    if args(&call.arguments)
        .get("permissions_granted")
        .and_then(Value::as_array)
        .is_some_and(|grants| {
            grants
                .iter()
                .any(|grant| grant.as_str().is_some_and(|id| id.starts_with("esc_")))
        })
    {
        return None;
    }
    let key = AskKey {
        scope: access_grants::scope_key(&call.identity),
        args_hash: args_hash(&call.identity, &call.tool, &call.arguments),
    };
    let _waiting = expiry::watch(key.clone()).await;
    let ledger_key = call.ledger_key.clone();
    let grant = with_db(call, move |conn, _| {
        use crate::db::call_ledger::approval_cards;
        let tx =
            rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
        if approval_cards::ended_call(&tx, &key)?.is_some() {
            // The old escape token belongs to a card that can no longer run
            // its call. Prepare a fresh plan instead of using the saved token.
            return Ok(None);
        }
        let grant = asks::get(&tx, &key)?.and_then(|row| {
            row.request
                .as_ref()
                .is_some_and(recovery_is_live_only)
                .then_some(row.pending)
                .flatten()
        });
        if grant.is_some() {
            approval_cards::attach(&tx, &key, ledger_key.as_ref())?;
        }
        tx.commit()?;
        Ok(grant)
    })
    .await
    .ok()??;
    let Permission::SandboxEscape {
        command,
        cwd,
        permissions,
        shell,
        escapes_level,
        background,
        reason,
        partly_read,
    } = grant
    else {
        return None;
    };
    let plan = EscapePlan {
        grant_id: permissions.into_iter().next()?,
        command,
        cwd,
        shell,
        escapes_level: serde_json::from_value(json!(escapes_level)).ok()?,
        background,
        reason,
        partly_read,
    };
    use aft_engine::sandbox_spawn::sandbox_escape::{APPROVAL_REQUIRED, REQUIRED_CODE};
    Some((
        Response::error_with_data(
            &call.request_id,
            REQUIRED_CODE,
            APPROVAL_REQUIRED,
            json!({"sandbox_escape": plan}),
        ),
        String::new(),
    ))
}

pub(in crate::subc) fn answered_by_person(metadata: &serde_json::Map<String, Value>) -> bool {
    match metadata.get("answered_by") {
        Some(answerer) => answerer.as_str() == Some("user"),
        // Ordinary cards can omit `answered_by`. For a local Desktop approval,
        // the daemon checks the operator app and device confirmation before
        // recording `operator_app`; there may be no paired device ID.
        None => {
            metadata.get("answered_surface").and_then(Value::as_str) == Some("operator_app")
                || metadata
                    .get("answered_device")
                    .and_then(Value::as_str)
                    .is_some_and(|device| !device.trim().is_empty())
        }
    }
}

/// Prepare a sandbox card in the same access_asks row machinery as a shell
/// permission. The row's added variant remains readable as Shell by old builds.
///
/// `offer_context` carries whether the card service accepts save offers.
/// Working an offer out reads the project's files, so this takes the database
/// unlocked and locks it only to read and write the ask's records.
#[allow(clippy::too_many_arguments)]
pub fn prepare(
    db: &crate::db::DbMutex,
    identity: &RouteIdentity,
    tool: &str,
    arguments: &Value,
    permission: &Permission,
    own_holder: Option<&str>,
    everyday: bool,
    offer_context: Option<(&AppContext, bool)>,
    partly_read_capability: bool,
    command_note_capability: bool,
) -> Result<Prep, String> {
    // Key the ask to the caller so a codemode retry keeps approvals for paths
    // flagged by the shell scanner, even though its session owns the card.
    let key = AskKey {
        scope: access_grants::scope_key(identity),
        args_hash: args_hash(identity, tool, arguments),
    };
    #[cfg(unix)]
    let drafts = match offer_context {
        Some((ctx, true)) => program_offer::draft(db, ctx, &key, permission)?,
        _ => OfferDrafts::default(),
    };
    #[cfg(not(unix))]
    let drafts = ();
    let conn = db.lock().map_err(|error| error.to_string())?;
    prepare_locked(
        &conn,
        identity,
        key,
        permission,
        own_holder,
        everyday,
        offer_context.map(|(ctx, _)| ctx),
        drafts,
        partly_read_capability,
        command_note_capability,
    )
    .map_err(|error| error.to_string())
}

#[allow(clippy::too_many_arguments)]
fn prepare_locked(
    conn: &rusqlite::Connection,
    identity: &RouteIdentity,
    key: AskKey,
    permission: &Permission,
    own_holder: Option<&str>,
    everyday: bool,
    ctx: Option<&AppContext>,
    drafts: OfferDrafts,
    partly_read_capability: bool,
    command_note_capability: bool,
) -> rusqlite::Result<Prep> {
    let stamp =
        consent_stamp(identity).expect("sandbox escape preflight requires an approval scope");
    let selector = selector(stamp);
    let mut existing_person_ask = false;
    let mut replaces = None;
    if let Some(record) = asks::get(conn, &key)? {
        existing_person_ask = record.call_key.is_some();
        // A pending head request takes precedence over current routing. No
        // card has been displayed for it yet.
        if let (Some(call_key), Some(grant)) = (&record.call_key, &record.pending) {
            if let Some(origin) = record.request.as_ref().and_then(head_route::retry_origin) {
                let stored_partly = record.request.as_ref().is_some_and(request_has_partly_read);
                let mut request = request_params(call_key, grant);
                presence::mark_everyday(&mut request, everyday);
                let grant =
                    refreshed_grant(conn, &key, call_key, &request, grant.clone(), permission)?;
                let request = offered_request(
                    conn,
                    request,
                    &grant,
                    ctx,
                    drafts,
                    partly_read_capability && stored_partly,
                    command_note_capability,
                );
                return Ok(Prep::Ask(Prepared {
                    key,
                    call_key: call_key.clone(),
                    reused_file_card: false,
                    request,
                    selector,
                    grant,
                    head_request: Some(origin),
                    replaces: None,
                }));
            }
        }
        // The person approves a command together with the folders outside the
        // project it reached when its card was filed. If the call now reaches
        // others, or nothing tells what the card stood for, the old card must
        // not approve it.
        let same_targets = record
            .pending
            .as_ref()
            .is_none_or(|saved| ctx.is_none_or(|ctx| same_outside(ctx, saved, permission)));
        if !same_targets {
            if let (Some(call_key), Some(request)) = (&record.call_key, &record.request) {
                records::note_decision(conn, call_key, "withdrawn")?;
                #[cfg(unix)]
                if let Some((ctx, saved)) = ctx.zip(record.pending.as_ref()) {
                    program_offer::refuse(ctx, saved);
                }
                replaces = Some(ReplacedCard {
                    request: request.clone(),
                    elicitation: record.elicitation_id.clone(),
                });
            }
        }
        #[cfg_attr(not(unix), allow(unused_mut))]
        if let (true, Some(call_key), Some(mut request), Some(grant)) = (
            same_targets,
            record.call_key.clone(),
            record
                .request
                .clone()
                .filter(|request| everyday || !presence::is_everyday(request)),
            record.pending.clone(),
        ) {
            #[cfg(unix)]
            let grant = if recovery_is_live_only(&request) {
                if let Some(ctx) = ctx {
                    if let Some(offer) = program_offer::existing(ctx, &grant) {
                        request
                            .as_object_mut()
                            .expect("escape request is an object")
                            .remove(LIVE_ESCAPE_ONLY);
                        request["sandbox_escape"][ALWAYS_PROGRAMS] = json!(&offer.member);
                    }
                    if grant != *permission {
                        program_offer::refuse(ctx, permission);
                    }
                }
                // This card cannot accept a replacement token, including on
                // a retry after the process that filed it has gone away.
                if recovery_is_live_only(&request) {
                    if record.elicitation_id.is_none() {
                        asks::discard(conn, &key)?;
                    }
                    return Ok(Prep::LostEscape);
                }
                grant
            } else {
                refreshed_grant(conn, &key, &call_key, &request, grant, permission)?
            };
            #[cfg(not(unix))]
            let grant = refreshed_grant(conn, &key, &call_key, &request, grant, permission)?;
            if !partly_read_capability {
                write_partly_read(&mut request, false);
            }
            return Ok(Prep::Ask(Prepared {
                key,
                call_key,
                reused_file_card: false,
                request,
                selector,
                grant,
                head_request: None,
                replaces: None,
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
    let partly_read = partly_read_capability && permission_partly_read(permission);
    let mut request = offered_request(
        conn,
        request_params(&call_key, permission),
        permission,
        ctx,
        drafts,
        partly_read,
        command_note_capability,
    );
    presence::mark_everyday(&mut request, everyday);
    let mut stored = stored_request(&request, Some(identity));
    #[cfg(unix)]
    program_offer::retain_project_id(&mut stored, ctx, permission);
    let head_request = (!existing_person_ask
        && ctx.is_some_and(|ctx| head_route::eligible(identity, ctx, permission)))
    .then(|| {
        head_route::mark_owned(&mut stored);
        head_route::RequestOrigin::New
    });
    asks::open_permission(
        conn,
        &key,
        &call_key,
        &serde_json::to_value(&selector).expect("scope selector is JSON"),
        &stored,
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
        head_request,
        replaces,
    }))
}

fn offered_request(
    conn: &rusqlite::Connection,
    mut request: Value,
    permission: &Permission,
    ctx: Option<&AppContext>,
    drafts: OfferDrafts,
    partly_read: bool,
    command_note_capability: bool,
) -> Value {
    #[cfg(unix)]
    match ctx.and_then(|ctx| program_offer::freeze(conn, ctx, permission, drafts)) {
        Some(Ok(offer)) => request["sandbox_escape"][ALWAYS_PROGRAMS] = json!(&offer.member),
        Some(Err(ProgramOfferRefusal::AgentWritable))
            if command_note_capability && !partly_read =>
        {
            let wording = super::card_words::SANDBOX_ESCAPE_AGENT_WRITABLE.fixed();
            if let Some(words) = wording.words {
                request["sandbox_escape"][COMMAND_NOTE] = json!(CommandNote {
                    text: wording.english,
                    words
                });
            }
        }
        _ => {}
    }
    #[cfg(not(unix))]
    let _ = (conn, permission, ctx, drafts, command_note_capability);
    // A card that carries a program offer never carries the mark as well.
    if partly_read && request["sandbox_escape"].get("always_programs").is_none() {
        write_partly_read(&mut request, true);
    }
    request
}

fn request_has_partly_read(request: &Value) -> bool {
    request["sandbox_escape"]
        .get(PARTLY_READ)
        .and_then(Value::as_bool)
        == Some(true)
}

/// Set `partly_read` to `true`, or remove it so `false` is never sent.
fn write_partly_read(request: &mut Value, partly_read: bool) {
    let Some(fields) = request
        .get_mut("sandbox_escape")
        .and_then(Value::as_object_mut)
    else {
        return;
    };
    if partly_read {
        fields.insert(PARTLY_READ.to_owned(), json!(true));
    } else {
        fields.remove(PARTLY_READ);
    }
}

/// Whether the grant `permission` was carded for a command whose parts the
/// scanner didn't all read.
fn permission_partly_read(permission: &Permission) -> bool {
    matches!(
        permission,
        Permission::SandboxEscape { partly_read, .. } if *partly_read
    )
}

pub(super) async fn supports_optional_member(capability: presence::CapabilityFuture) -> bool {
    tokio::time::timeout(UNARY_TIMEOUT, capability)
        .await
        .unwrap_or(false)
}

/// An older Approvals rejects unknown members, including on a replay of a
/// saved request that was first filed to a newer Approvals.
pub(super) async fn wire_request(mut request: Value, transport: &dyn ConsentTransport) -> Value {
    if let Some(fields) = request
        .get_mut("sandbox_escape")
        .and_then(Value::as_object_mut)
    {
        let partly_read = fields.get(PARTLY_READ).and_then(Value::as_bool) == Some(true);
        if fields.contains_key(COMMAND_NOTE)
            && (partly_read
                || fields.contains_key("always_programs")
                || !supports_command_note(transport).await)
        {
            fields.remove(COMMAND_NOTE);
        }
        if partly_read && !supports_optional_member(transport.sandbox_escape_partly_read()).await {
            fields.remove(PARTLY_READ);
        }
    }
    request
}

pub(super) async fn supports_command_note(transport: &dyn ConsentTransport) -> bool {
    #[cfg(unix)]
    {
        let (note, always) = tokio::join!(
            supports_optional_member(transport.sandbox_escape_command_note()),
            supports_optional_member(transport.sandbox_escape_always()),
        );
        note && always
    }
    #[cfg(not(unix))]
    {
        let _ = transport;
        false
    }
}

pub(super) fn stored_request(request: &Value, _identity: Option<&RouteIdentity>) -> Value {
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut stored = request.clone();
    #[cfg(unix)]
    if let Some(fields) = stored
        .get_mut("sandbox_escape")
        .and_then(Value::as_object_mut)
    {
        if let Some(member) = fields.remove(ALWAYS_PROGRAMS) {
            // Older AFTs check only for the marker's presence. The paths in
            // it can save a grant after withdrawal, never rebuild a token.
            stored[LIVE_ESCAPE_ONLY] = _identity.and_then(consent_stamp).map_or_else(
                || json!(true),
                |stamp| {
                    json!({
                        "member": member,
                        "worker": aft_base::scope_policy::is_coding_worker(stamp),
                        "agent_id": agent_of(stamp),
                    })
                },
            );
        }
    }
    stored
}

#[cfg(unix)]
pub(super) fn recovery_is_live_only(request: &Value) -> bool {
    !head_route::owns(request) && request.get(LIVE_ESCAPE_ONLY).is_some()
}

pub(super) fn refuse_token(call: &HeldCall, grant: &Permission) {
    #[cfg(unix)]
    if is_escape(grant) {
        if let Some(ctx) = call.executor.actor_context(&call.identity.root) {
            program_offer::refuse(&ctx, grant);
        }
    }
    #[cfg(not(unix))]
    let _ = (call, grant);
}

/// What a card offered to save when AFT withdrew it.
#[cfg(unix)]
pub(super) type WithdrawnOffer =
    Option<Arc<aft_engine::sandbox_spawn::sandbox_escape::ProgramOffer>>;
#[cfg(not(unix))]
pub(super) type WithdrawnOffer = ();

/// Refuse the card's token before its withdrawal, so nothing can start with it
/// any more. The save offer goes with the token, so hand it out first.
pub(super) fn refuse_for_withdrawal(call: &HeldCall, grant: &Permission) -> WithdrawnOffer {
    #[cfg(unix)]
    let offer = is_escape(grant)
        .then(|| call.executor.actor_context(&call.identity.root))
        .flatten()
        .and_then(|ctx| program_offer::existing(&ctx, grant));
    refuse_token(call, grant);
    #[cfg(unix)]
    offer
}

/// Save the programs if the person chose "always" just before the withdrawal.
/// "Run once" is not kept: its token is refused, so a repeat asks again.
pub(super) async fn save_withdrawn(
    call: &HeldCall,
    prep: &Prepared,
    elicitation: &str,
    offer: WithdrawnOffer,
    record: &Value,
) {
    #[cfg(unix)]
    if let (Some(offer), Ok((Settlement::Allow { .. }, Some(include)))) =
        (offer, decode_for_prep(prep, record, elicitation))
    {
        if presence::accepts(&prep.request, record) {
            program_offer::save_offer(call, prep, elicitation, include, offer, true).await;
        }
    }
    #[cfg(not(unix))]
    let _ = (call, prep, elicitation, offer, record);
}

pub(super) fn watch_offer(
    call: &HeldCall,
    prep: &Prepared,
    elicitation: &str,
    transport: Arc<dyn ConsentTransport>,
) {
    #[cfg(unix)]
    program_offer::watch(call, prep, elicitation, transport);
    #[cfg(not(unix))]
    let _ = (call, prep, elicitation, transport);
}

pub(super) async fn save_observed(
    call: &HeldCall,
    prep: &Prepared,
    elicitation: &str,
    settled: Settlement,
    save_worktrees: Option<bool>,
) -> Settlement {
    if let Some(include) = save_worktrees {
        #[cfg(unix)]
        if program_offer::save(call, prep, elicitation, include).await {
            return settled;
        }
        #[cfg(not(unix))]
        let _ = (call, prep, elicitation, include);
        return Settlement::Refused(
            aft_engine::sandbox_spawn::sandbox_escape::DECLINED_CODE.into(),
        );
    }
    settled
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
        agent_id: consent_stamp(identity).and_then(agent_of),
        command: command.into(),
        cwd: path_field(cwd),
        shell: path_field(shell),
        escapes_level: escapes_level.into(),
        background,
    }
}

/// An open card that a new one takes the place of.
#[derive(Clone)]
pub struct ReplacedCard {
    /// The request as stored, under its call key.
    request: Value,
    elicitation: Option<String>,
}

/// Whether two escape grants of one call stand for the same targets outside
/// the project. Any other permission has none.
fn same_outside(ctx: &AppContext, saved: &Permission, fresh: &Permission) -> bool {
    let token = |grant: &Permission| match grant {
        Permission::SandboxEscape { permissions, .. } => permissions.first().cloned(),
        _ => None,
    };
    match (token(saved), token(fresh)) {
        (Some(saved), Some(fresh)) => {
            aft_engine::sandbox_spawn::sandbox_escape::same_outside_targets(ctx, &saved, &fresh)
        }
        _ => true,
    }
}

/// Take the replaced card off the person's screen. Its ask is stored no
/// longer, so an answer to it starts nothing, even when this fails.
pub(super) async fn withdraw_replaced(call: &HeldCall, prep: &Prepared, card: &ReplacedCard) {
    let Some(transport) = card_transport() else {
        return;
    };
    let mut elicitation = card.elicitation.clone();
    #[cfg(unix)]
    let resendable = !recovery_is_live_only(&card.request);
    #[cfg(not(unix))]
    let resendable = true;
    if elicitation.is_none() && resendable {
        // The connection may have ended before the card's id arrived. The
        // same request again returns that card's id.
        let request = wire_request(card.request.clone(), transport.as_ref()).await;
        let request = consent_call(call, prep, "consent.request", request, UNARY_TIMEOUT);
        elicitation = presence::file(&*transport, request).await.ok();
    }
    let Some(elicitation) = elicitation else {
        return;
    };
    let withdraw = consent_call(
        call,
        prep,
        "consent.withdraw",
        json!({"elicitation_id": elicitation}),
        UNARY_TIMEOUT,
    );
    if let Err(error) = transport.call(withdraw).await {
        log::warn!("replaced sandbox escape card was not withdrawn: {error:?}");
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
    if !is_escape(&saved) || !is_escape(fresh) || saved == *fresh {
        return Ok(saved);
    }
    let mut shown = request_params(call_key, fresh);
    if presence::required(request) {
        shown["require_presence"] = json!(true);
    }
    presence::mark_everyday(&mut shown, presence::is_everyday(request));
    // These descriptions belong to the saved card, not to the replacement
    // token. The command fields still have to match before we refresh it.
    for member in [PARTLY_READ, COMMAND_NOTE] {
        if let Some(value) = request
            .get("sandbox_escape")
            .and_then(|fields| fields.get(member))
        {
            shown["sandbox_escape"][member] = value.clone();
        }
    }
    if shown != *request {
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
struct ActiveEscape {
    call_key: String,
    report: Option<PendingReport>,
    report_owned_by_spawn: bool,
}

static ACTIVE: std::sync::LazyLock<StdMutex<HashMap<(RouteChannel, u64), ActiveEscape>>> =
    std::sync::LazyLock::new(|| StdMutex::new(HashMap::new()));

pub(super) fn track(call: &HeldCall, prep: &Prepared) {
    if !is_escape(&prep.grant) {
        return;
    }
    ACTIVE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(
            (call.route, call.corr),
            ActiveEscape {
                call_key: prep.call_key.clone(),
                report: None,
                report_owned_by_spawn: false,
            },
        );
}

fn take_active(call: &HeldCall) -> Option<ActiveEscape> {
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
    elicitation: &str,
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
    } else if decision == RUN_ONCE {
        let Permission::SandboxEscape { cwd, .. } = &prep.grant else {
            return;
        };
        let report = ExecutionReport::new(call, elicitation.to_owned()).map(|report| {
            let identity = call.identity.clone();
            let cwd = cwd.clone();
            PendingReport {
                report: Arc::new(report),
                refused_reason: Box::new(move || {
                    refused_reason(
                        identity
                            .run_scope
                            .get()
                            .is_some_and(|scope| scope.revoked()),
                        Path::new(&cwd),
                    )
                }),
            }
        });
        if let Some(active) = ACTIVE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_mut(&(call.route, call.corr))
            .filter(|active| active.call_key == prep.call_key)
        {
            active.report = report;
        }
    }
}

pub(in crate::subc) fn take_spawn_report(
    route: RouteChannel,
    corr: u64,
) -> Option<SpawnExecutionReport> {
    let mut active = ACTIVE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let active = active.get_mut(&(route, corr))?;
    let report = active.report.take()?;
    active.report_owned_by_spawn = true;
    Some(SpawnExecutionReport(report))
}

pub(super) fn warn_declined_approval(prep: &Prepared, record: &Value, id: &str) {
    if !is_escape(&prep.grant) {
        return;
    }
    let Some(metadata) = record.as_object() else {
        return;
    };
    let choice = match metadata.get("answered_choice_id").and_then(Value::as_str) {
        Some(RUN_ONCE) => RUN_ONCE,
        #[cfg(unix)]
        Some(ALWAYS_PROGRAMS) => ALWAYS_PROGRAMS,
        _ => return,
    };
    let reason = if answered_by_person(metadata) {
        "answer validation or program grant setup failed despite a valid person marker"
    } else if metadata.contains_key("answered_by") {
        "explicit answered_by was not user"
    } else {
        "no answered_by, nonblank answered_device, or operator_app answered_surface"
    };
    log::warn!("sandbox escape declined: card={id} choice={choice}: {reason}");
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

/// Settle the command's own record and report the launch if it wasn't already observed.
pub async fn complete(call: &HeldCall, result: Option<&(Response, Option<String>)>) {
    let Some(ActiveEscape {
        call_key,
        report,
        report_owned_by_spawn,
    }) = take_active(call)
    else {
        return;
    };
    if result.is_some_and(|result| result.0.data["code"] == head_route::HEAD_PENDING) {
        return;
    }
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
        if head_route::is_head_decision(&row.decision) {
            // The head answered without the command running here; its
            // decision is final and there is no card to report to.
            return Ok(None);
        }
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
            response
                .status
                .as_deref()
                .filter(|status| terminal_launch_status(status))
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
        let reason = (execution == Some("approved_not_executed"))
            .then(|| refused_reason(scope_ended, Path::new(&row.cwd)));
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
    if !report_owned_by_spawn {
        if let Some(report) = report {
            report.report.send(execution, completed.reason);
        } else if let Some(report) = ExecutionReport::new(call, elicitation_id) {
            report.send(execution, completed.reason);
        }
    }
}

fn terminal_launch_status(status: &str) -> bool {
    matches!(
        status,
        "completed" | "failed" | "killed" | "timed_out" | "fate_unknown"
    )
}

fn refused_reason(scope_ended: bool, cwd: &Path) -> &'static str {
    if scope_ended {
        "session_ended"
    } else if !cwd.is_dir() {
        "target_gone"
    } else {
        "refused_at_dispatch"
    }
}

struct PendingReport {
    report: Arc<ExecutionReport>,
    refused_reason: Box<dyn Fn() -> &'static str + Send + Sync>,
}

/// A deadline reply can contain a committed task ID before process creation.
/// If start wasn't observed, the actual spawn result settles the pending report.
pub(in crate::subc) struct SpawnExecutionReport(PendingReport);

impl SpawnExecutionReport {
    pub(in crate::subc) fn observer(&self) -> Box<dyn Fn() + Send + Sync> {
        let report = self.0.report.clone();
        Box::new(move || report.send("executed", None))
    }

    pub(in crate::subc) fn settle(self, response: &Response) {
        let report = &self.0.report;
        if report.sent.load(Ordering::Acquire) {
            return;
        }
        if response.success
            || response.data["status"]
                .as_str()
                .is_some_and(terminal_launch_status)
            || response.data["task_id"].is_string()
        {
            report.send("executed", None);
        } else {
            report.send("approved_not_executed", Some((self.0.refused_reason)()));
        }
    }
}

impl Drop for SpawnExecutionReport {
    fn drop(&mut self) {
        self.0.report.send("outcome_unknown", None);
    }
}

struct ExecutionReport {
    sent: AtomicBool,
    elicitation_id: String,
    scope: ScopeSelector,
    project_root: PathBuf,
    session: String,
    transport: Arc<dyn ConsentTransport>,
    runtime: tokio::runtime::Handle,
}

impl ExecutionReport {
    fn new(call: &HeldCall, elicitation_id: String) -> Option<Self> {
        let Some(transport) = card_transport() else {
            log::warn!("sandbox escape execution report has no consent transport");
            return None;
        };
        Some(Self {
            sent: AtomicBool::new(false),
            elicitation_id,
            scope: selector(consent_stamp(&call.identity)?),
            project_root: call.identity.project_root.clone(),
            session: call.identity.session.clone(),
            transport,
            runtime: tokio::runtime::Handle::current(),
        })
    }

    fn send(&self, execution: &'static str, reason: Option<&'static str>) {
        if self.sent.swap(true, Ordering::AcqRel) {
            return;
        }
        let transport = self.transport.clone();
        let mut params = json!({"elicitation_id": self.elicitation_id, "execution": execution});
        if let Some(reason) = reason {
            params["reason"] = json!(reason);
        }
        let report = ConsentCall {
            scope: self.scope.clone(),
            project_root: self.project_root.clone(),
            session: self.session.clone(),
            method: "consent.report_execution",
            params,
            timeout: UNARY_TIMEOUT,
        };
        // The card may already be pruned. Neither that nor another transport
        // failure is a reason to retry a report or to affect the command.
        self.runtime.spawn(async move {
            if let Err(error) = transport.call(report).await {
                log::warn!("sandbox escape execution report failed: {error:?}");
            }
        });
    }
}
