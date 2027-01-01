//! Catalog-time policy freezing. A tool call only looks up daemon-bound identity.
use super::*;
use crate::exec_remote::persistence::{self as store, PolicyKey};

mod warnings;
#[cfg(test)]
pub(super) use warnings::policy_unavailable_error;
pub(super) use warnings::{policy_unavailable, warn_policy_unavailable};

pub fn key(identity: &RouteIdentity, preset: Option<&str>) -> Option<PolicyKey> {
    // A requested worker preset cannot turn a head scope into a worker or
    // make an old head-scoped row an enforceable routing policy. A codemode
    // call is judged by its owner route: an agent run's head never has one, a
    // worker run's worker does.
    if head_scope(identity) {
        return None;
    }
    policy_key(identity, preset).ok()
}

fn head_scope(identity: &RouteIdentity) -> bool {
    let identity = identity
        .run_owner
        .as_ref()
        .map_or(identity, |owner| &owner.owner_route);
    identity.tool_scope_kind() == Some(subc_protocol::scope::ScopeKind::Head)
}

fn policy_key(identity: &RouteIdentity, preset: Option<&str>) -> Result<PolicyKey, &'static str> {
    // A codemode call is confined exactly as its owner route is: the head
    // agent's for an agent run, the worker's own for a worker run.
    let identity = identity
        .run_owner
        .as_ref()
        .map_or(identity, |owner| &owner.owner_route);
    if preset != Some("worker") {
        return Err("missing:preset");
    }
    let principal = match &identity.spawn_principal {
        AuthenticatedPrincipal::RouteBind {
            principal_id: Some(principal),
            ..
        } => Some(principal),
        _ => None,
    };
    let (scope, principal) = match (identity.scope.as_ref(), principal) {
        (Some(scope), Some(principal)) => (scope, principal),
        (None, Some(_)) => return Err("missing:scope"),
        (Some(_), None) => return Err("missing:principal"),
        (None, None) => return Err("missing:scope,principal"),
    };
    Ok(PolicyKey {
        project_root: identity.project_root.display().to_string(),
        harness: identity.harness.clone(),
        session: identity.session.clone(),
        principal: principal.clone(),
        owner: serde_json::to_string(&scope.owner).expect("scope owner serializes"),
        scope_ref: scope.scope_ref.clone(),
        epoch: scope.scope_epoch,
        preset: "worker".into(),
    })
}

/// Catalog parameters can persist access settings even when the route has no
/// saved worker policy. An unscoped head's plan preview needs no database.
pub(super) fn catalog_needs_database(body: &Value, identity: &RouteIdentity) -> bool {
    let preset = catalog_policy_preset(body, identity);
    catalog_preset_key(identity, preset).is_some() || catalog_needs_policy_database(body, identity)
}

fn catalog_needs_policy_database(body: &Value, identity: &RouteIdentity) -> bool {
    let preset = catalog_policy_preset(body, identity);
    key(identity, Some("worker")).is_some()
        || body
            .get("params")
            .and_then(Value::as_object)
            .is_some_and(|params| {
                (params.contains_key("mode")
                    && (preset != "worker" || access_grants::alfonso_worker(identity)))
                    || (preset == "worker" && params.contains_key("allow_paths"))
            })
}

/// A runner head's catalog (a `head` request naming its model) records its
/// edit mode in aft.db, so while that database opens its fetch waits rather
/// than be served before the mode can be recorded. A database that failed to
/// open does not refuse it: nothing is recorded or read then, and the catalog
/// and the head's calls both use the standard edit grammar.
pub(super) fn catalog_records_edit_mode(body: &Value, identity: &RouteIdentity) -> bool {
    catalog_policy_preset(body, identity) == "head"
        && body
            .get("params")
            .and_then(|params| params.get("model"))
            .is_some()
        && tool_provider::head_catalog_key(identity).is_some()
}

#[cfg(any(test, feature = "test-hooks"))]
pub fn catalog(
    body: Value,
    identity: &RouteIdentity,
    ctx: &AppContext,
) -> Result<Value, subc_protocol::ErrorBody> {
    catalog_with_overrides(body, identity, ctx, &Default::default())
}

pub(super) fn catalog_with_overrides(
    body: Value,
    identity: &RouteIdentity,
    ctx: &AppContext,
    overrides: &tool_provider::text_overrides::Registry,
) -> Result<Value, subc_protocol::ErrorBody> {
    // The transport already gave this open a bounded asynchronous wait. Do not
    // re-enter the open or silently skip a required preset/policy persistence.
    let needs_database = catalog_needs_database(&body, identity);
    if (needs_database || catalog_records_edit_mode(&body, identity))
        && ctx.database_runtime_initializing()
    {
        return Err(if awaits_policy_store(ctx, identity) {
            policy_unavailable(
                &identity.session,
                "catalog_with_overrides.open",
                "persistence is still opening after catalog admission",
            )
        } else {
            subc_protocol::ErrorBody::new(
                "database_initializing",
                "catalog persistence is still opening",
            )
            .with_detail(json!({"retryable": true}))
        });
    }
    if needs_database {
        if let Some(refusal) = ctx.database_runtime_refusal("tool.catalog", "tool.catalog") {
            return Err(subc_protocol::ErrorBody::new(
                refusal.data["code"]
                    .as_str()
                    .unwrap_or("database_unavailable"),
                refusal.data["message"]
                    .as_str()
                    .unwrap_or("catalog persistence unavailable"),
            )
            .with_detail(json!({"retryable": refusal.data["retryable"]})));
        }
    }
    let preset = catalog_policy_preset(&body, identity);
    let key = catalog_preset_key(identity, preset);
    let answer = catalog_inner(body, identity, ctx, overrides)?;
    if let Some(key) = key {
        // An absent pool allows discovery without an attestation. Once a pool
        // exists, do not acknowledge a fetch whose attestation could not commit.
        if let Some(db) = ctx.db() {
            let unavailable = || {
                subc_protocol::ErrorBody::new(
                    "database_unavailable",
                    "catalog preset persistence unavailable",
                )
            };
            let conn = db.lock().map_err(|_| unavailable())?;
            crate::db::rich_ui::record_preset(
                &conn,
                &key,
                crate::bash_background::persistence::unix_millis() as i64,
            )
            .map_err(|_| unavailable())?;
        }
    }
    Ok(answer)
}

fn default_catalog_preset(identity: &RouteIdentity) -> tool_provider::CatalogPreset {
    let worker_program = identity.scope.as_ref().is_some_and(|scope| {
        identity.call_mode == subc_protocol::call_mode::CallMode::Codemode
            && matches!(
                codemode::run_kind(scope),
                Ok((codemode::RunKind::Worker { .. }, _))
            )
    });
    tool_provider::resolve_discovery_role(identity.tool_scope_kind(), worker_program).preset()
}

fn catalog_policy_preset<'a>(body: &'a Value, identity: &RouteIdentity) -> &'a str {
    identity
        .tool_preset(body.get("preset").and_then(Value::as_str))
        .unwrap_or_else(|| {
            // A program may discover its owner's tools without a preset. That
            // does not let it save policy as if it had named a worker preset.
            tool_provider::resolve_discovery_role(identity.tool_scope_kind(), false)
                .preset()
                .name()
        })
}

/// Whether a `preset` catalog fetched on this route may ask for root
/// confinement. A worker plan may, also when a head previews it. A reader may
/// on any scope but a head's: a module that reads for itself binds under its
/// own project scope, not a worker's.
fn confinable(identity: &RouteIdentity, preset: &str) -> bool {
    match preset {
        "reader" => key(identity, Some("worker")).is_some(),
        preset => policy_key(identity, Some(preset)).is_ok(),
    }
}

pub(super) fn take_catalog_routing_params(
    body: &mut Value,
    preset: &str,
    identity: Option<&RouteIdentity>,
) -> Result<serde_json::Map<String, Value>, subc_protocol::ErrorBody> {
    let Some(args) = body.get_mut("params").and_then(Value::as_object_mut) else {
        return Ok(serde_json::Map::new());
    };
    let original = args.clone();
    if let Some(value) = original.get("confine") {
        if value != "root" {
            return Err(subc_protocol::ErrorBody::new(
                "invalid_confine",
                "params.confine accepts only \"root\"",
            ));
        }
        if !identity.is_some_and(|identity| confinable(identity, preset)) {
            return Err(subc_protocol::ErrorBody::new(
                "confine_requires_scoped_worker",
                "params.confine requires a scoped worker with an authenticated principal",
            ));
        }
    }
    // Rendering does not consume routing hints; the route still needs the
    // original params to validate and save any session policy.
    for (name, value) in &original {
        let valid = match name.as_str() {
            "behavior" => matches!(value.as_str(), Some("autonomous" | "interactive")),
            "tool_descs" => matches!(value.as_str(), Some("concise" | "full")),
            "scope" => match preset {
                "reader" => value == "read",
                "head" | "worker" => value == "readwrite" || value == "all",
                _ => false,
            },
            "host" => value.as_str().is_some_and(|s| !s.is_empty()),
            "mode" => {
                serde_json::from_value::<crate::access_policy::ApprovalMode>(value.clone()).is_ok()
            }
            "remote_exec" | "siblings" | "allow_paths" if preset == "worker" => true,
            "confine" => true,
            _ => continue,
        };
        if !valid {
            return Err(cortexkit_role_tool_provider::errors::invalid_request(
                &format!("params.{name}"),
                format!("unsupported {name} value {value}"),
            ));
        }
        args.remove(name);
    }
    Ok(original)
}

pub(super) fn decode_catalog_worker_routing(
    params: &serde_json::Map<String, Value>,
) -> Result<Option<crate::exec_remote::FrozenParams>, subc_protocol::ErrorBody> {
    if !["remote_exec", "siblings", "confine"]
        .iter()
        .any(|name| params.contains_key(*name))
    {
        return Ok(None);
    }
    crate::exec_remote::FrozenParams::decode(params)
        .map(Some)
        .map_err(|error| {
            let field = if error.starts_with("remote_exec:") {
                "params.remote_exec"
            } else if error.starts_with("confine:") {
                "params.confine"
            } else {
                "params.siblings"
            };
            cortexkit_role_tool_provider::errors::invalid_request(field, error)
        })
}

fn catalog_inner(
    mut body: Value,
    identity: &RouteIdentity,
    ctx: &AppContext,
    overrides: &tool_provider::text_overrides::Registry,
) -> Result<Value, subc_protocol::ErrorBody> {
    let _personal_config = identity.pin_personal_config(ctx);
    let config = ctx.config();
    let disabled = if identity.personal_permissions() {
        &config.disabled_tools
    } else {
        &identity.disabled_tools
    };
    let normalize_preset = |preset: &mut Value| {
        let effective = identity.tool_preset(preset.as_str());
        if effective != preset.as_str() {
            *preset = json!(effective);
        }
    };
    if let Some(preset) = body.get_mut("preset") {
        normalize_preset(preset);
    }
    if let Some(preset) = body.pointer_mut("/system_text/preset") {
        normalize_preset(preset);
    }
    let needs_database = catalog_needs_policy_database(&body, identity);
    let preset = catalog_policy_preset(&body, identity).to_owned();
    let original = take_catalog_routing_params(&mut body, &preset, Some(identity))?;
    let powershell = crate::bash_background::powershell_available();
    let worker_wait_max_ms = ctx.config().bash.worker_wait_max_ms;
    // Keep an omitted preset absent on the request so discovery can advertise
    // the available presets and select any host-specific tool subset.
    let (request, catalog_preset) = tool_provider::validate_catalog_request_with_default(
        body,
        default_catalog_preset(identity),
    )?;
    let selected = overrides.resolve(&request)?;
    if super::carrier_read_only::restricted(identity) {
        // Catalog discovery must not let a read-only route persist policy or
        // grants on behalf of the session it is observing.
        for name in ["allow_paths", "mode", "remote_exec", "siblings", "confine"] {
            if original.contains_key(name) {
                return Err(cortexkit_role_tool_provider::errors::invalid_request(
                    &format!("params.{name}"),
                    "read-only routes cannot change session policy",
                ));
            }
        }
        return tool_provider::catalog_for_rich_ui_request(
            request,
            catalog_preset,
            disabled,
            ctx.config().revision_reads,
            worker_wait_max_ms,
            (confined(ctx, identity)?, &identity.harness),
            tool_provider::HeadSettings::from_config(&ctx.config()),
            selected.as_ref(),
        );
    }
    let mut routing_policy = if matches!(preset.as_str(), "worker" | "reader") {
        decode_catalog_worker_routing(&original)?
    } else {
        None
    };
    if needs_database {
        if let Some(refusal) = ctx.database_runtime_refusal("tool.catalog", "tool.catalog") {
            return Err(subc_protocol::ErrorBody::new(
                refusal.data["code"]
                    .as_str()
                    .unwrap_or("database_unavailable"),
                refusal.data["message"]
                    .as_str()
                    .unwrap_or("catalog persistence unavailable"),
            )
            .with_detail(json!({"retryable": refusal.data["retryable"]})));
        }
    }
    // Only the session's own scope saves its routing policy; a head previewing
    // a worker plan saves nothing. A reader's only setting, its confinement,
    // is saved under the worker's key: calls look that one key up whatever
    // preset they claim.
    let freeze_key = matches!(preset.as_str(), "worker" | "reader")
        .then(|| key(identity, Some("worker")))
        .flatten();
    let is_head_preview = head_scope(identity) && policy_key(identity, Some(&preset)).is_ok();
    let render = |request, runon, confined| {
        let mut head = tool_provider::HeadSettings::from_config(&ctx.config());
        head.local_secrets = local_secrets_for_catalog(ctx, identity, &preset)?;
        head.saved_outputs = identity.catalog_marks_saved_outputs();
        head.program = identity.call_mode == subc_protocol::call_mode::CallMode::Codemode;
        head.escape_sandbox = catalog_preset == default_catalog_preset(identity)
            && super::consent::sandbox_escape::offered(identity);
        // A runner head's hashline catalog needs a record to decode later edits.
        if tool_provider::head_catalog_key(identity).is_none() || ctx.db().is_none() {
            head.hashline = false;
        }
        tool_provider::catalog_for_route_with_override(
            request,
            catalog_preset,
            disabled,
            powershell,
            (runon, ctx.config().revision_reads),
            worker_wait_max_ms,
            (
                confined,
                identity.role == tool_provider::RouteRole::ToolProviderV1
                    && tool_provider::supports_reply_custody(
                        flow_read::bind_principal_id(&identity.spawn_principal),
                        identity.scope.as_ref(),
                    ),
                identity.personal_permissions(),
                &identity.harness,
            ),
            head,
            selected.as_ref(),
        )
    };
    if request.params.contains_key("tools")
        && (original.contains_key("allow_paths")
            || original.contains_key("mode")
            || (freeze_key.is_some() && routing_policy.is_some()))
    {
        // Refusing a tool list must not save grants, mode, or routing policy.
        // A worker can add root confinement but cannot remove saved confinement.
        // A head preview uses only the plan it is previewing.
        let asks_confine = routing_policy.as_ref().is_some_and(|p| p.confine.is_some());
        let prospective_confined = if is_head_preview && routing_policy.is_some() {
            asks_confine
        } else {
            (freeze_key.is_some() && asks_confine) || confined(ctx, identity)?
        };
        // Runon changes bash's schema, not the set of names being checked.
        render(request.clone(), false, prospective_confined)?;
    }
    let unsaved_grants =
        access_grants::catalog(original.get("allow_paths"), identity, ctx, &preset)?;
    if let Some(policy) = routing_policy.as_mut().filter(|p| !p.siblings.is_empty()) {
        // A fetch that saves nothing may also count the grants its own
        // allow_paths validated: the worker the plan launches will hold them.
        // A fetch that saves its routing policy counts only saved grants, so a
        // saved sibling is always one the session's file tools may read.
        let preflight_grants: &[_] = if freeze_key.is_none() {
            &unsaved_grants
        } else {
            &[]
        };
        let _scope = crate::access_policy::scope_guard(Some(access_grants::call_scope(identity)));
        // A worker's own fetch counts its scope's saved grants as the worker's
        // file tools will, even when core carries it over its own connection.
        let _grants = crate::access_policy::scope_grants_guard(
            access_grants::worker_catalog_sibling_grants_denial(identity, &preset),
        );
        // Catalog discovery has no permission UI. Use the same scope and saved
        // grants as file calls, but never turn an outside-access ask into approval.
        let _ask =
            crate::access_policy::ask_route_guard(Some(crate::access_policy::AskRoute::Consent {
                once: vec![],
                launch: access_grants::launch_key(identity, &preset),
            }));
        let first = policy.siblings[0].clone();
        with_call_policy(ctx, identity, "tool.catalog", "read", json!({}), |_| {
            policy.validate_siblings(ctx, "tool.catalog", &identity.session, preflight_grants)
        })
        // The session's call policy refused before any sibling could be
        // resolved, so the first one is named as the plan gave it.
        .unwrap_or_else(|_| {
            Err(crate::exec_remote::sibling_refusal(
                crate::exec_remote::SiblingRefusal::NotReadable,
                std::path::Path::new(&first),
            ).into())
        })
        .map_err(|error| match error {
            crate::exec_remote::SiblingValidationError::Refused(message) => {
                cortexkit_role_tool_provider::errors::invalid_request("params.siblings", message)
            }
            crate::exec_remote::SiblingValidationError::Unavailable(response) => {
                let mut error = subc_protocol::ErrorBody::new(
                    response.data["code"].as_str().unwrap_or("grants_unavailable"),
                    response.data["message"].as_str().unwrap_or_default(),
                );
                if let Some(detail) = response.data.get("detail") {
                    error = error.with_detail(detail.clone());
                }
                error
            }
        })?;
    }
    // A head preflighting a worker plan validates its override without changing
    // its own session. The actual worker fetch persists the override on its scope.
    if let Some(mode) = original
        .get("mode")
        .filter(|_| preset != "worker" || access_grants::alfonso_worker(identity))
    {
        access_grants::register(identity, ctx)?;
        let db = ctx.db().ok_or_else(|| {
            cortexkit_role_tool_provider::errors::invalid_request(
                "params.mode",
                "mode persistence unavailable",
            )
        })?;
        let conn = db.lock().map_err(|_| {
            cortexkit_role_tool_provider::errors::invalid_request(
                "params.mode",
                "mode database lock poisoned",
            )
        })?;
        crate::db::access_grants::set_mode(
            &conn,
            &access_grants::policy_scope_key(identity),
            serde_json::from_value(mode.clone()).expect("mode validated"),
        )
        .map_err(|e| {
            cortexkit_role_tool_provider::errors::invalid_request("params.mode", e.to_string())
        })?;
    }
    // Head routes may preview a worker plan, but only the worker's own scope
    // can save its routing and confinement policy.
    // Record the local-secret choice only when a plan already freezes a row.
    // A paramless fetch must leave room for a later plan; it follows the process
    // config, whose local-secret opt-in changes only at restart.
    if let Some(policy) = routing_policy.as_mut() {
        policy.local_secrets = crate::local_secret::setting::enabled(&ctx.config()).then_some(true);
    }
    if let Some(key) = freeze_key {
        if let Some(policy) = routing_policy.as_ref() {
            let Some(db) = ctx.db() else {
                return Err(cortexkit_role_tool_provider::errors::invalid_request(
                    "params",
                    "cannot freeze routing params: project persistence unavailable",
                ));
            };
            let conn = db.lock().map_err(|_| {
                cortexkit_role_tool_provider::errors::invalid_request(
                    "params",
                    "routing policy database lock poisoned",
                )
            })?;
            // A worker unconfined until now may be remembered as such: mark it
            // confined before the fence commits, so no call can still be
            // admitted on the older answer once the fence is saved.
            ctx.invalidate_saved_policy_reads();
            store::freeze(
                &conn,
                &key,
                policy,
                crate::bash_background::persistence::unix_millis(),
                || ctx.remember_confined_policy_key(key.clone()),
            )
            .map_err(|e| {
                cortexkit_role_tool_provider::errors::invalid_request(
                    "params",
                    format!("cannot freeze routing params: {e}"),
                )
            })?;
            drop(conn);
        }
    }
    // A head previews the requested plan without a saved worker policy. Actual
    // workers render their frozen plan, including on a paramless refetch.
    // Head-preset catalogs use the user setting; workers cannot borrow it.
    let remote_enabled = ctx.config().remote_exec.enabled;
    let project_off = ctx.config().remote_exec.project_off;
    let preview = routing_policy.as_ref().filter(|_| is_head_preview);
    let runon = catalog_runon_policy(
        ctx,
        identity,
        catalog_preset.name(),
        remote_enabled,
        project_off,
        preview,
    );
    let is_confined = if let Some(policy) = preview {
        policy.confine.is_some()
    } else {
        confined(ctx, identity)?
    };
    let tool_provider::RenderedCatalog {
        answer,
        registration,
        bash_in_catalog,
    } = render(request, runon.is_ok(), is_confined)?;
    if let Some(registration) = registration {
        tool_provider::record_runner_head_edit_mode(ctx, identity, registration)?;
    }
    let served_runon = runon.and_then(|()| {
        if catalog_preset == tool_provider::CatalogPreset::Reader {
            Err("preset")
        } else if !bash_in_catalog {
            Err("bash_in_catalog")
        } else {
            Ok(())
        }
    });
    let remote_exec_param = match original.get("remote_exec") {
        None => "absent",
        Some(value) if value.get("enabled") == Some(&Value::Bool(true)) => "enabled",
        Some(_) => "disabled",
    };
    crate::log_ctx::with_issuer(identity.session.clone(), &identity.harness, || {
        crate::slog_info!(
            "catalog runon: session={:?} preset={} remote_exec_param={} key={} bind={} remote_exec={} project_off={} bash_in_catalog={} offered={} first_failed={}",
            identity.session,
            catalog_preset.name(),
            remote_exec_param,
            policy_key(identity, Some(&preset)).err().unwrap_or("complete"),
            if matches!(identity.trust, BindTrust::FirstParty) { "first_party" } else { "other" },
            remote_enabled,
            project_off,
            bash_in_catalog,
            served_runon.is_ok(),
            served_runon.err().unwrap_or("none"),
        );
    });
    note_use(ctx, source(identity, Some(catalog_preset.name())));
    Ok(answer)
}

/// The process opt-in is always a ceiling, including for old frozen catalogs.
pub(super) fn local_secrets_for_catalog(
    ctx: &AppContext,
    identity: &RouteIdentity,
    preset: &str,
) -> Result<bool, subc_protocol::ErrorBody> {
    if !crate::local_secret::setting::enabled(&ctx.config()) {
        return Ok(false);
    }
    if !head_scope(identity) {
        if let Ok(key) = policy_key(identity, Some(preset)) {
            if let Some(policy) = saved_policy(ctx, &key)? {
                return Ok(policy.local_secrets.unwrap_or(false));
            }
        }
    }
    Ok(true)
}

/// Preserve the bind's harness label to identify the route that fetched the
/// catalog. Do not apply `HarnessId::storage_segment`, which identifies bash
/// task storage rather than catalog attestations. Carrier policy-route lookup
/// must construct the same key as catalog recording.
pub(super) fn session_preset_key(
    identity: &RouteIdentity,
    preset: &str,
) -> Option<crate::db::rich_ui::PresetKey> {
    let scope = identity.scope.as_ref()?;
    let AuthenticatedPrincipal::RouteBind {
        principal_id: Some(principal),
        ..
    } = &identity.spawn_principal
    else {
        return None;
    };
    Some(crate::db::rich_ui::PresetKey {
        project_root: identity.project_root.display().to_string(),
        harness: identity.harness.clone(),
        session: identity.session.clone(),
        principal: principal.clone(),
        owner: serde_json::to_string(&scope.owner).expect("scope owner serializes"),
        scope_ref: scope.scope_ref.clone(),
        epoch: scope.scope_epoch,
        preset: preset.into(),
    })
}

fn catalog_preset_key(
    identity: &RouteIdentity,
    preset: &str,
) -> Option<crate::db::rich_ui::PresetKey> {
    if !matches!(preset, "worker" | "reader") {
        return None;
    }
    let scope = identity.scope.as_ref()?;
    let key = session_preset_key(identity, preset)?;
    if !scope.owner_authorized
        || key.principal == "reserved:occipital"
        || principal_id(&Some(scope.owner.clone())).as_deref() == Some(key.principal.as_str())
    {
        return None;
    }
    Some(key)
}

// Keep the policy gates in their original short-circuit order. Both schema
// selection and the diagnostic consume this result; request params alone do
// not describe a saved worker policy or a head's user-config policy.
fn catalog_runon_policy(
    ctx: &AppContext,
    identity: &RouteIdentity,
    preset: &str,
    remote_enabled: bool,
    project_off: bool,
    preview: Option<&crate::exec_remote::FrozenParams>,
) -> Result<(), &'static str> {
    if identity.personal_permissions() {
        return Err("personal_scope");
    }
    if project_off {
        return Err("project_off");
    }
    if !remote_enabled {
        return Err("remote_exec");
    }
    if !matches!(identity.trust, BindTrust::FirstParty) {
        return Err("bind");
    }
    let enabled = if let Some(policy) = preview {
        policy
            .remote_exec
            .as_ref()
            .is_some_and(|policy| policy.enabled)
    } else {
        let source = source(identity, Some(preset));
        if matches!(source, RemoteSource::Worker(None)) {
            return Err("key");
        }
        lookup(ctx, &source).is_some_and(|launch| {
            launch
                .params
                .remote_exec
                .as_ref()
                .is_some_and(|policy| policy.enabled)
        })
    };
    if !enabled {
        return Err("remote_exec");
    }
    if super::remote_builds_presence::known_absent() {
        return Err("remote_builds_absent");
    }
    Ok(())
}

/// The current name of a tool a root-confined session may call, or `None`
/// for any other tool. The `aft_` spellings come from older catalogs.
///
/// This decides calls only: a confined `worker` catalog offers fewer tools
/// than a confined `reader` catalog (see `tool_provider::confined_tools`).
pub(super) fn confined_tool(name: &str) -> Option<&'static str> {
    Some(match name {
        "read" => "read",
        "grep" => "grep",
        "glob" => "glob",
        "outline" | "aft_outline" => "outline",
        "zoom" | "aft_zoom" => "zoom",
        "search" | "aft_search" => "search",
        _ => return None,
    })
}

/// Whether this route's scoped worker saved `confine: "root"` (the root
/// confinement fence) at a catalog fetch. The worker policy key is read even
/// when the current call claims another preset, so claiming one cannot escape.
/// An unreadable database or malformed saved params refuse the call rather
/// than answer "unconfined", with one exception: a context whose persistence
/// was never configured. Every route bind configures persistence, and
/// `catalog` refuses `confine` without a database, so such a context (a
/// library or test harness) has no store the fence could have been saved in.
///
/// This never writes aft.db, and a key once read is answered from memory
/// afterwards (see `PolicyConfinementMemo` in `context`). A read takes the
/// aft.db lock, so the subc frame loop never calls this: it answers from
/// [`confinement_from_memory`] or
/// has `persistence::DatabaseWaits::read_confinement` run this on a blocking
/// thread first (see [`admit_confined_on_frame_loop`]).
pub(super) fn confined(ctx: &AppContext, identity: &RouteIdentity) -> ConfinementRead {
    if let Some(known) = confinement_from_memory(ctx, identity) {
        return known;
    }
    #[cfg(test)]
    ctx.run_after_policy_memory_miss_hook_for_test();
    use super::persistence::timing;
    let Some(key) = key(identity, Some("worker")) else {
        return Ok(false);
    };
    let Some(db) = timing::slot(|| ctx.db()) else {
        // A busy handle slot can hide an empty, never-configured store from
        // the memory probe. Recheck after waiting for the slot off the loop.
        return if ctx.database_runtime_unconfigured() {
            Ok(false)
        } else {
            Err(policy_unavailable(
                &identity.session,
                "confined.db_slot",
                database_unavailable_reason(ctx),
            ))
        };
    };
    // A confining save can invalidate another epoch's fallback read. Retry
    // when it races this read so even this call cannot use a stale answer;
    // bounding retries refuses admission if saves keep invalidating reads.
    for _ in 0..3 {
        let generation = ctx.policy_confinement_generation();
        ctx.note_policy_confinement_read();
        let conn = timing::connection(|| db.lock())
            .map_err(|error| policy_unavailable(&identity.session, "confined.db_lock", error))?;
        let confined = store::confined(&conn, &key)
            .map_err(|error| policy_unavailable(&identity.session, "confined.lookup", error))?;
        drop(conn);
        #[cfg(test)]
        ctx.run_after_policy_read_hook_for_test();
        if ctx.policy_confinement_generation() != generation {
            continue;
        }
        if confined {
            ctx.remember_confined_policy_key(key);
        } else {
            ctx.remember_unconfined_policy_key(key, generation, &db);
        }
        return Ok(confined);
    }
    Err(policy_unavailable(
        &identity.session,
        "confined.generation",
        "a catalog save invalidated each confinement read",
    ))
}

/// A route's saved confinement: whether its scoped worker saved
/// `confine: "root"`, or why that could not be read.
pub(super) type ConfinementRead = Result<bool, subc_protocol::ErrorBody>;

/// A policy answer carried across admission waits. An unconfined answer is
/// valid only until a confining save advances the context's policy generation;
/// a worker epoch without its own saved row inherits an older epoch's policy.
/// Saving confinement for the older epoch therefore invalidates carried
/// unconfined answers for the later epoch too.
#[derive(Debug, Clone, PartialEq)]
pub struct CarriedConfinement {
    pub(super) read: ConfinementRead,
    generation: u64,
}

impl CarriedConfinement {
    pub(super) fn from_memory(ctx: &AppContext, identity: &RouteIdentity) -> Option<Self> {
        let generation = ctx.policy_confinement_generation();
        confinement_from_memory(ctx, identity).map(|read| Self { read, generation })
    }

    pub fn read(ctx: &AppContext, identity: &RouteIdentity) -> Self {
        let generation = ctx.policy_confinement_generation();
        Self {
            read: confined(ctx, identity),
            generation,
        }
    }

    pub(super) fn unavailable(
        session: &str,
        path: &'static str,
        cause: impl std::fmt::Display,
    ) -> Self {
        Self {
            read: Err(policy_unavailable(session, path, cause)),
            generation: 0,
        }
    }

    fn current(&self, ctx: &AppContext) -> Option<ConfinementRead> {
        (!self.is_stale(ctx)).then(|| self.read.clone())
    }

    pub(super) fn is_stale(&self, ctx: &AppContext) -> bool {
        self.read == Ok(false) && self.generation != ctx.policy_confinement_generation()
    }
}

fn database_unavailable_reason(ctx: &AppContext) -> String {
    ctx.database_runtime_unavailable_reason()
        .unwrap_or_else(|| "configured aft.db handle is missing".into())
}

/// The answer [`confined`] gives when it needs no aft.db read: a route that
/// cannot hold a saved fence, a key whose confinement this context already
/// read or saved, or a context with no database handle. `None` means the
/// saved policy must be read from aft.db off the frame loop, including when
/// the database handle slot is busy opening a database.
pub(super) fn confinement_from_memory(
    ctx: &AppContext,
    identity: &RouteIdentity,
) -> Option<ConfinementRead> {
    let Some(key) = key(identity, Some("worker")) else {
        return Some(Ok(false));
    };
    if let Some(confined) = ctx.policy_key_confinement(&key) {
        return Some(Ok(confined));
    }
    if ctx.app().try_db()?.is_some() {
        return None;
    }
    if ctx.database_runtime_unconfigured() {
        return Some(Ok(false));
    }
    // The database can publish its handle after try_db saw an empty slot.
    // Only an open failure is a refusal; otherwise let the caller wait/read.
    ctx.database_runtime_failed().then(|| {
        Err(policy_unavailable(
            &identity.session,
            "confinement_from_memory.open",
            database_unavailable_reason(ctx),
        ))
    })
}

/// Whether a call on this route must wait for an opening aft.db before its
/// saved confinement policy can be read. False for routes that cannot have
/// one, and once the policy is known from memory.
pub(super) fn awaits_policy_store(ctx: &AppContext, identity: &RouteIdentity) -> bool {
    ctx.database_runtime_initializing()
        && key(identity, Some("worker"))
            .is_some_and(|key| ctx.policy_key_confinement(&key).is_none())
}

pub(super) fn admit_confined(
    ctx: &AppContext,
    identity: &RouteIdentity,
    name: &str,
) -> Result<bool, subc_protocol::ErrorBody> {
    admit_confined_tool(confined(ctx, identity)?, name)
}

/// [`admit_confined`] for the subc frame loop, which must never wait for the
/// aft.db lock: a catalog job can hold it for seconds while SQLite waits for
/// its write lock, and the loop would stop answering health checks,
/// cancellations and other roots meanwhile. The policy comes from memory or
/// from `read`, the result of [`confined`] run off the loop before the call
/// reached admission. A carried unconfined answer invalidated during an
/// admission wait is unknown, just like a missing read. Without a fresh read,
/// refuse rather than use a stale answer.
pub(super) fn admit_confined_on_frame_loop(
    ctx: &AppContext,
    identity: &RouteIdentity,
    name: &str,
    read: Option<&CarriedConfinement>,
) -> Result<bool, subc_protocol::ErrorBody> {
    let confined = current_confinement(ctx, identity, read).unwrap_or_else(|| {
        let (path, cause) = if read.is_some_and(|read| read.is_stale(ctx)) {
            (
                "admit_confined_on_frame_loop.stale",
                "a catalog save invalidated the carried unconfined answer",
            )
        } else {
            (
                "admit_confined_on_frame_loop.missing",
                "no confinement read was carried to admission",
            )
        };
        Err(policy_unavailable(&identity.session, path, cause))
    })?;
    admit_confined_tool(confined, name)
}

pub(super) fn current_confinement(
    ctx: &AppContext,
    identity: &RouteIdentity,
    read: Option<&CarriedConfinement>,
) -> Option<ConfinementRead> {
    CarriedConfinement::from_memory(ctx, identity)
        .and_then(|read| read.current(ctx))
        .or_else(|| read.and_then(|read| read.current(ctx)))
}

fn admit_confined_tool(confined: bool, name: &str) -> Result<bool, subc_protocol::ErrorBody> {
    if confined && confined_tool(name).is_none() {
        return Err(subc_protocol::ErrorBody::new(
            "tool_not_offered_confined",
            format!("tool {name:?} is not offered in a confined session"),
        ));
    }
    Ok(confined)
}

pub(super) fn with_call_policy<R>(
    ctx: &AppContext,
    identity: &RouteIdentity,
    id: &str,
    name: &str,
    args: Value,
    run: impl FnOnce(Value) -> R,
) -> Result<R, Response> {
    // The checks before the tool look paths up as well.
    let _shares = ctx.network_share_guard(id);
    if name == "bash" && args.get("sudo").is_some() {
        let enabled = local_secrets_for_catalog(ctx, identity, "worker")
            .map_err(|error| Response::error(id, &error.code, error.message))?;
        if let Some(error) = tool_provider::local_secret_argument_refusal(name, &args, enabled) {
            let mut response = Response::error(id, &error.code, error.message);
            response.data["detail"] = error.detail.unwrap_or(Value::Null);
            return Err(response);
        }
    }
    let confined = admit_confined(ctx, identity, name)
        .map_err(|error| Response::error(id, &error.code, error.message))?;
    if confined {
        crate::context::confinement::with_root(ctx, id, || {
            let _saved_output = confined_saved_output(ctx, id, name, &args)?;
            crate::context::confinement::preflight(ctx, id, &identity.session, &args)?;
            Ok(run(args))
        })
    } else {
        Ok(run(args))
    }
}

/// Let the path checks of a confined `read` or `grep` pass the one file it
/// names, if a runner saved the whole text of this session's own tool result
/// there. That file isn't part of the project, but it holds nothing that the
/// session wasn't already given.
fn confined_saved_output(
    ctx: &AppContext,
    id: &str,
    name: &str,
    args: &Value,
) -> Result<Option<crate::context::OpenSavedOutput>, Response> {
    if !matches!(confined_tool(name), Some("read" | "grep")) {
        return Ok(None);
    }
    // A location in any other form is judged by the usual checks.
    crate::context::confinement::locations(args)
        .find_map(Value::as_str)
        .and_then(|path| ctx.open_saved_output(id, Path::new(path)))
        .transpose()
}

/// Where a bash call's remote-run policy comes from.
#[derive(Clone, Debug)]
pub enum RemoteSource {
    /// No remote runs: the call came through a path that never offers them.
    None,
    /// A head session: the user config's `remote_exec` decides.
    Head {
        harness: String,
        session: String,
        project_folder_id: Option<String>,
    },
    /// A delegated worker: only the policy frozen from its plan decides, and
    /// a worker whose route carries no frozen policy has none.
    Worker(Option<PolicyKey>),
}

/// The remote-run policy source for a call made under `preset`.
pub(super) fn source(identity: &RouteIdentity, preset: Option<&str>) -> RemoteSource {
    if preset == Some("worker") {
        RemoteSource::Worker(key(identity, preset))
    } else {
        let owner_route = identity
            .run_owner
            .as_ref()
            .map_or(identity, |owner| &owner.owner_route);
        RemoteSource::Head {
            harness: identity.harness.clone(),
            session: identity.session.clone(),
            project_folder_id: owner_route
                .scope
                .as_ref()
                .filter(|_| owner_route.trust == BindTrust::FirstParty)
                .and_then(super::project_folders::project_id)
                .map(str::to_owned),
        }
    }
}

fn connection_file(ctx: &AppContext) -> Option<std::path::PathBuf> {
    ctx.app()
        .subc_connection_file()
        .or_else(|| ctx.config().semantic.subc_connection_file.clone())
}

/// The session's remote-run policy, or `None` when it has none. A head's
/// comes from the user config (with a project's opt-out applied by the config
/// resolver); a worker's only from the policy frozen at its catalog fetch.
pub(super) fn lookup(
    ctx: &AppContext,
    source: &RemoteSource,
) -> Option<crate::bash_background::RemoteLaunch> {
    match source {
        RemoteSource::None => None,
        RemoteSource::Head {
            harness,
            session,
            project_folder_id,
        } => {
            let config = ctx.config();
            config.remote_exec.enabled.then(|| {
                let connection_file = connection_file(ctx);
                let refresh_workdir_folders = (|| {
                    Some(super::project_folders::runon::for_project(
                        connection_file.clone()?,
                        ctx.canonical_cache_root_opt()?,
                        project_folder_id.clone()?,
                    ))
                })();
                crate::bash_background::RemoteLaunch {
                    explicit_runon: false,
                    params: crate::exec_remote::FrozenParams {
                        remote_exec: Some(crate::exec_remote::policy::RemoteExecPolicy {
                            enabled: true,
                            default_demand: config.remote_exec.default_demand.clone(),
                            legacy_commands: None,
                        }),
                        ..Default::default()
                    },
                    connection_file,
                    harness: harness.clone(),
                    session: session.clone(),
                    requested_platform: None,
                    requested_vcpus: None,
                    requested_memory_mib: None,
                    requested_network: None,
                    configured_env_names: Vec::new(),
                    return_paths: Vec::new(),
                    approved_workdir_folders: if project_folder_id.is_some() {
                        ctx.approved_project_folder_identities(session)
                    } else {
                        Vec::new()
                    },
                    refresh_workdir_folders,
                }
            })
        }
        RemoteSource::Worker(key) => {
            let key = key.as_ref()?;
            let policy = saved_policy(ctx, key).ok()??;
            Some(crate::bash_background::RemoteLaunch {
                explicit_runon: false,
                params: policy,
                connection_file: connection_file(ctx),
                harness: key.harness.clone(),
                session: key.session.clone(),
                requested_platform: None,
                requested_vcpus: None,
                requested_memory_mib: None,
                requested_network: None,
                configured_env_names: Vec::new(),
                return_paths: Vec::new(),
                approved_workdir_folders: Vec::new(),
                refresh_workdir_folders: None,
            })
        }
    }
}

/// Note that an admitted call or catalog fetch used the worker policy `source`
/// names. This only touches memory, so the frame loop may call it: a database
/// that is opening right now misses one note, and the next use brings another.
pub(super) fn note_use(ctx: &AppContext, source: RemoteSource) {
    if let (RemoteSource::Worker(Some(key)), Some(Some(db))) = (source, ctx.app().try_db()) {
        store::note_use(&db, key);
    }
}

/// Read the saved worker policy using the ordinary remote-launch lookup. When
/// this epoch has no row, it inherits the newest earlier epoch for the same
/// principal, scope, root, harness and session. Call only off the frame loop:
/// lookup locks aft.db.
pub(super) fn saved_policy(
    ctx: &AppContext,
    key: &PolicyKey,
) -> Result<Option<crate::exec_remote::FrozenParams>, subc_protocol::ErrorBody> {
    let Some(db) = ctx.db() else {
        return if ctx.database_runtime_unconfigured() {
            Ok(None)
        } else {
            Err(policy_unavailable(
                &key.session,
                "saved_policy.db_slot",
                database_unavailable_reason(ctx),
            ))
        };
    };
    let conn = db
        .lock()
        .map_err(|error| policy_unavailable(&key.session, "saved_policy.db_lock", error))?;
    store::lookup(
        &conn,
        key,
        crate::bash_background::persistence::unix_millis(),
    )
    .map_err(|error| policy_unavailable(&key.session, "saved_policy.lookup", error))
}

/// Resolve task ownership from the bind that fetched this worker's catalog.
/// A code-mode parent route can be a carrier with a different principal. The
/// catalog binding changes task visibility only, never the call's authority.
/// The scope owner fetches the catalog before launch to check available tools;
/// that fetch does not identify the worker's session host.
/// Resolve ownership alongside the saved policy on a blocking worker, so the
/// protocol frame loop never waits for database access.
pub(super) fn worker_task_identity(
    ctx: &AppContext,
    identity: &RouteIdentity,
) -> Result<Option<crate::bash_background::TaskIdentity>, subc_protocol::ErrorBody> {
    let Some(scope) = identity
        .scope
        .as_ref()
        .filter(|scope| aft_base::scope_policy::is_coding_worker(scope))
    else {
        return Ok(None);
    };
    if ctx.database_runtime_unconfigured() {
        return Ok(None);
    }
    let Some(db) = ctx.db() else {
        return Err(policy_unavailable(
            &identity.session,
            "worker_task_identity.db_slot",
            database_unavailable_reason(ctx),
        ));
    };
    let conn = db.lock().map_err(|error| {
        policy_unavailable(&identity.session, "worker_task_identity.db_lock", error)
    })?;
    let read = || -> rusqlite::Result<Vec<String>> {
        let mut statement = conn.prepare(
            "SELECT DISTINCT principal FROM remote_exec_policies
             WHERE project_root=?1 AND harness=?2 AND session=?3 AND owner=?4
             AND scope_ref=?5 AND epoch=?6 AND preset='worker' AND principal<>?7",
        )?;
        let rows = statement.query_map(
            rusqlite::params![
                identity.project_root.display().to_string(),
                identity.harness,
                identity.session,
                serde_json::to_string(&scope.owner).expect("scope owner serializes"),
                scope.scope_ref,
                scope.scope_epoch.to_string(),
                principal_id(&Some(scope.owner.clone())),
            ],
            |row| row.get(0),
        )?;
        rows.collect()
    };
    let bindings = read().map_err(|error| {
        policy_unavailable(&identity.session, "worker_task_identity.lookup", error)
    })?;
    let cause = match bindings.as_slice() {
        [principal] => {
            return Ok(Some(crate::bash_background::TaskIdentity {
                principal: Some(principal.clone()),
                harness: identity.harness.clone(),
                session: identity.session.clone(),
            }));
        }
        [] => "no catalog binding".into(),
        bindings => format!("{} conflicting catalog bindings", bindings.len()),
    };
    // Ownership and confinement use the same saved worker policy record. Keep
    // the existing policy-read refusal text; the log identifies the anomaly.
    Err(policy_unavailable(
        &identity.session,
        "worker_task_identity.binding",
        format_args!("scope_ref={:?}: {cause}", scope.scope_ref),
    ))
}

#[cfg(test)]
#[path = "remote_policy_tests.rs"]
mod tests;

#[cfg(test)]
mod preset_writer_tests {
    use super::*;

    fn identity(root: &Path, principal: &str) -> RouteIdentity {
        RouteIdentity::new(Arc::new(RouteIdentityData {
            output_scope: Default::default(),
            root: ProjectRootId::from_path(root).unwrap(),
            project_root: root.into(),
            harness: "Raw Harness".into(),
            session: "worker-session".into(),
            role: tool_provider::RouteRole::ToolProviderV1,
            trust: BindTrust::FirstParty,
            spawn_principal: AuthenticatedPrincipal::RouteBind {
                trust: crate::sandbox_spawn::PrincipalTrust::FirstParty,
                route_channel: 41,
                route_epoch: 1,
                project_root: root.into(),
                harness: "Raw Harness".into(),
                session_id: "worker-session".into(),
                principal_id: Some(principal.into()),
            },
            consumer_elicitation_capable: false,
            held_reply: false,
            held_update: false,
            call_keepalive: false,
            call_yield: false,
            held_release: false,
            tool_result_body: false,
            disabled_tools: Arc::new(vec![]),
            run_scope: OnceLock::new(),
            call_mode: subc_protocol::call_mode::CallMode::Classic,
            scope: Some(
                subc_protocol::scope::ScopeStamp::new(
                    subc_protocol::Principal::Reserved {
                        module_id: "prefrontal-core".into(),
                    },
                    "worker",
                    7,
                    subc_protocol::scope::ScopeKind::Worker,
                )
                .with_owner_authorized(true),
            ),
            made_tool_call: AtomicBool::new(false),
            run_owner: None,
        }))
    }

    fn context(root: &Path, storage: &Path, with_db: bool) -> AppContext {
        let mut config = crate::config::Config::default();
        config.project_root = Some(root.into());
        config.storage_dir = Some(storage.into());
        let ctx = crate::test_context(Box::new(crate::parser::TreeSitterProvider::new()), config);
        if with_db {
            ctx.set_db(Arc::new(crate::db::DbMutex::new(
                crate::db::open(&storage.join("aft.db")).unwrap(),
            )));
        }
        ctx
    }

    fn rows(ctx: &AppContext) -> i64 {
        ctx.db()
            .unwrap()
            .lock()
            .unwrap()
            .query_row("SELECT count(*) FROM rich_ui_session_presets", [], |row| {
                row.get(0)
            })
            .unwrap()
    }

    #[test]
    fn rich_ui_preset_writer_records_worker_and_reader_once_and_refreshes() {
        let root = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let ctx = context(root.path(), storage.path(), true);
        let route = identity(root.path(), "reserved:broca");
        for preset in ["worker", "reader"] {
            let request = json!({"preset":preset});
            catalog(request.clone(), &route, &ctx).unwrap();
            let key = session_preset_key(&route, preset).unwrap();
            assert_eq!(key.harness, "Raw Harness");
            assert_eq!(key.project_root, root.path().display().to_string());
            assert_eq!(key.session, "worker-session");
            assert_eq!(key.scope_ref, "worker");
            assert_eq!(key.epoch, 7);
            ctx.db()
                .unwrap()
                .lock()
                .unwrap()
                .execute(
                    "UPDATE rich_ui_session_presets SET recorded_at=1 WHERE preset=?1",
                    [preset],
                )
                .unwrap();
            catalog(request, &route, &ctx).unwrap();
            let db = ctx.db().unwrap();
            let conn = db.lock().unwrap();
            let recorded: i64 = conn
                .query_row(
                    "SELECT recorded_at FROM rich_ui_session_presets WHERE preset=?1",
                    [preset],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(recorded > 1);
            let stored: (String, String, String) = conn
                .query_row(
                    "SELECT harness,principal,owner FROM rich_ui_session_presets WHERE preset=?1",
                    [preset],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .unwrap();
            assert_eq!(stored, (key.harness, key.principal, key.owner));
        }
        assert_eq!(rows(&ctx), 2);
    }

    #[test]
    fn rich_ui_preset_writer_occipital_fetch_writes_nothing() {
        let root = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let ctx = context(root.path(), storage.path(), true);
        let route = identity(root.path(), "reserved:occipital");
        for preset in ["worker", "reader"] {
            catalog(json!({"preset":preset}), &route, &ctx).unwrap();
        }
        assert_eq!(rows(&ctx), 0);
        let ordinary = identity(root.path(), "reserved:broca");
        catalog(json!({"preset":"worker"}), &ordinary, &ctx).unwrap();
        assert_eq!(rows(&ctx), 1);
    }

    #[test]
    fn rich_ui_preset_writer_skips_heads_unauthorized_unscoped_and_owner_principal() {
        let root = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let ctx = context(root.path(), storage.path(), true);
        let route = identity(root.path(), "reserved:broca");
        // A fetch that names no preset gets the one of its scope's kind.
        let mut head = identity(root.path(), "reserved:broca");
        Arc::get_mut(&mut head.0)
            .unwrap()
            .scope
            .as_mut()
            .unwrap()
            .kind = subc_protocol::scope::ScopeKind::Head;
        catalog(json!({}), &head, &ctx).unwrap();
        catalog(json!({"preset":"head"}), &route, &ctx).unwrap();
        for preset in ["worker", "reader"] {
            let mut unauthorized = identity(root.path(), "reserved:broca");
            Arc::get_mut(&mut unauthorized.0)
                .unwrap()
                .scope
                .as_mut()
                .unwrap()
                .owner_authorized = false;
            catalog(json!({"preset":preset}), &unauthorized, &ctx).unwrap();
            let mut unscoped = identity(root.path(), "reserved:broca");
            Arc::get_mut(&mut unscoped.0).unwrap().scope = None;
            catalog(json!({"preset":preset}), &unscoped, &ctx).unwrap();
            let owner = identity(root.path(), "reserved:prefrontal-core");
            catalog(json!({"preset":preset}), &owner, &ctx).unwrap();
        }
        assert_eq!(rows(&ctx), 0);
        catalog(json!({"preset":"reader"}), &route, &ctx).unwrap();
        assert_eq!(rows(&ctx), 1);
        catalog(json!({}), &route, &ctx).unwrap();
        assert_eq!(rows(&ctx), 2);
    }

    #[test]
    fn rich_ui_preset_writer_failed_fetch_is_not_recorded() {
        let root = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let ctx = context(root.path(), storage.path(), true);
        let route = identity(root.path(), "reserved:broca");
        assert!(catalog(
            json!({"preset":"worker","params":{"invalid":true}}),
            &route,
            &ctx
        )
        .is_err());
        assert_eq!(rows(&ctx), 0);
    }

    #[test]
    fn rich_ui_preset_writer_existing_row_write_failure_fails_fetch() {
        let root = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let ctx = context(root.path(), storage.path(), true);
        let route = identity(root.path(), "reserved:broca");
        let request = json!({"preset":"worker"});
        catalog(request.clone(), &route, &ctx).unwrap();
        ctx.db()
            .unwrap()
            .lock()
            .unwrap()
            .execute_batch(
                "UPDATE rich_ui_session_presets SET recorded_at=1;
             CREATE TRIGGER fail_preset BEFORE UPDATE ON rich_ui_session_presets
             BEGIN SELECT RAISE(FAIL, 'forced preset write failure'); END;",
            )
            .unwrap();
        let error = catalog(request.clone(), &route, &ctx).unwrap_err();
        assert_eq!(error.code, "database_unavailable");
        assert_eq!(rows(&ctx), 1);
        ctx.db()
            .unwrap()
            .lock()
            .unwrap()
            .execute_batch("DROP TRIGGER fail_preset")
            .unwrap();
        catalog(request, &route, &ctx).unwrap();
        assert_eq!(rows(&ctx), 1);
    }

    #[test]
    fn rich_ui_preset_writer_missing_database_allows_unrecorded_fetch() {
        let root = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let ctx = context(root.path(), storage.path(), false);
        let route = identity(root.path(), "reserved:broca");
        for preset in ["worker", "reader"] {
            catalog(json!({"preset":preset}), &route, &ctx).unwrap();
        }
        assert!(ctx.db().is_none());
    }
}

#[cfg(test)]
use aft_engine::test_bridge::display_data::AppContextTestExt as _;
