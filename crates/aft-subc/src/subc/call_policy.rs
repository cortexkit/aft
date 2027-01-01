//! The access-policy environment of one tool call on a route.
//!
//! Every path check a tool makes (`AppContext::validate_read_path` and the
//! rest) reads per-call state that only the caller can install: the route's
//! ask route, the scope whose saved grants apply, forced root restriction
//! for an untrusted bind, and the root confinement fence of a confined
//! scoped worker. [`with_tool_call_policy`] installs all of it. The tool-call
//! path and `page.collect` both go through it, so a page can never be read
//! under looser rules than the session's own `read` tool.

use super::*;

mod document_author;
#[cfg(feature = "test-hooks")]
pub use document_author::with_document_author_for_test;

/// Run `work` as tool `tool` with `arguments` on `identity`, under that
/// route's access policy, then pass its result to `finish` while the policy
/// is still installed. `work` does not run when the confinement admission
/// refuses the call; `finish` then receives that refusal.
///
/// `ask_route` is where a question the policy raises would go
/// (`access_grants::ask_route_for_call`); `trust` is the bind's trust.
#[allow(clippy::too_many_arguments)]
pub fn with_tool_call_policy<T, R>(
    ctx: &AppContext,
    identity: &RouteIdentity,
    request_id: &str,
    ask_route: crate::access_policy::AskRoute,
    trust: BindTrust,
    tool: &str,
    arguments: Value,
    work: impl FnOnce(Value) -> T,
    finish: impl FnOnce(Result<T, Response>) -> R,
) -> R {
    let _identity = super::secret_consent::SecretIdentityGuard::install(identity.clone());
    let _scopes = super::secret_consent::SecretScopeGuard::install(Some(
        super::secret_consent::call_scopes(identity),
    ));
    if matches!(ask_route, crate::access_policy::AskRoute::Plugin { .. }) {
        ctx.mark_standalone_plugin_host();
    }
    let _settings_notes = settings::record_settings_edits(ctx, identity, trust);
    let _settings = settings_without_card(ctx, &ask_route, trust, tool, &arguments);
    let _ask_route = match ask_route {
        crate::access_policy::AskRoute::Elicitation { once }
            if identity.personal_permissions()
                && matches!(identity.harness.as_str(), "opencode" | "opencode2") =>
        {
            crate::access_policy::personal_opencode_ask_route(once)
        }
        crate::access_policy::AskRoute::Elicitation { once }
            if identity.personal_permissions() && identity.harness == "pi" =>
        {
            crate::access_policy::personal_pi_ask_route(
                once,
                personal_permissions::is_read_only_file_call(tool, &arguments),
            )
        }
        route => crate::access_policy::ask_route_guard(Some(route)),
    };
    let _read_deny = ctx.read_deny_guard();
    let _own_workspace = ctx.own_workspace_guard();
    let _grants =
        crate::access_policy::scope_grants_guard(access_grants::scope_grants_denial(identity));
    let _head = head_scope_guard(identity, trust);
    crate::access_policy::with_scope(Some(access_grants::call_scope(identity)), || {
        let _judged = ctx.judged_call_guard(matches!(trust, BindTrust::Untrusted));
        let _server_caller = server_caller_guard(ctx, identity, trust);
        let run = || {
            finish(remote_policy::with_call_policy(
                ctx,
                identity,
                request_id,
                tool,
                arguments,
                |arguments| document_author::with_author(ctx, identity, || work(arguments)),
            ))
        };
        if matches!(trust, BindTrust::Untrusted)
            || (identity.personal_permissions()
                && matches!(
                    crate::access_policy::current_ask_route(),
                    crate::access_policy::AskRoute::Deny
                ))
        {
            ctx.with_force_restrict(request_id, run)
        } else {
            run()
        }
    })
}

/// Name the caller for every language server that the call could start. Take
/// it after the scope of the call's saved grants, which a worker's server
/// starts under as well.
pub(super) fn server_caller_guard(
    ctx: &AppContext,
    identity: &RouteIdentity,
    trust: BindTrust,
) -> crate::lsp::server_start::ServerStartScope {
    use crate::lsp::server_start::{enter, ServerStart};
    enter(Some(if matches!(trust, BindTrust::Untrusted) {
        ServerStart::Refused
    } else {
        ctx.server_start_for(
            &identity.spawn_principal,
            access_grants::alfonso_worker(identity),
        )
    }))
}

/// Let a call that could show a permission card write settings files without
/// one while settings approval is on. Calls from other computers and from
/// sessions that aren't trusted don't get here or have no such card.
pub(super) fn settings_without_card(
    ctx: &AppContext,
    ask_route: &crate::access_policy::AskRoute,
    trust: BindTrust,
    tool: &str,
    arguments: &Value,
) -> Option<aft_base::settings_approval::ToolCall> {
    use aft_base::settings_approval::{settings_folder, Tool, ToolCall};
    if !matches!(trust, BindTrust::FirstParty)
        || !matches!(ask_route, crate::access_policy::AskRoute::Consent { .. })
        || crate::context::confinement::remote_mutation()
    {
        return None;
    }
    let tool = match tool.strip_prefix("aft_").unwrap_or(tool) {
        "edit" | "write" | "apply_patch" | "ast_replace" => Tool::Write,
        "undo" => Tool::Undo,
        "safety" if arguments["op"] == "undo" => Tool::Undo,
        _ => return None,
    };
    let approval = ctx.app().settings_approval()?;
    Some(ToolCall::enter(approval, settings_folder(), tool))
}

/// Let the call use what a head may use without a question. Install it after
/// the call's grant denial, which also ends this right.
pub(super) fn head_scope_guard(
    identity: &RouteIdentity,
    trust: BindTrust,
) -> crate::access_policy::linked_worktree::HeadScopeGuard {
    let session = head_session(identity).filter(|_| {
        matches!(trust, BindTrust::FirstParty)
            && crate::access_policy::scope_grants_denial().is_none()
    });
    crate::access_policy::linked_worktree::head_scope_guard(session)
}

/// The session of the head that `identity`'s calls run for: its own, or that
/// of the agent whose program makes the calls.
fn head_session(identity: &RouteIdentity) -> Option<&str> {
    use subc_protocol::scope::ScopeKind;
    let session = match &identity.run_owner {
        Some(owner) if owner.is_worker_run() => return None,
        Some(owner) => &owner.owner_route,
        None => identity,
    };
    (matches!(session.trust, BindTrust::FirstParty)
        && !carrier_read_only::restricted(session)
        && session.tool_scope_kind() == Some(ScopeKind::Head)
        && access_grants::scope_grants_denial(session).is_none())
    .then_some(session.session.as_str())
}

#[cfg(test)]
mod server_caller_tests {
    use super::*;
    use crate::config::SandboxMode;
    use crate::lsp::server_start::{current, ServerStart};

    fn caller(identity: &RouteIdentity, trust: BindTrust, level: SandboxMode) -> ServerStart {
        let ctx = AppContext::from_app(crate::test_app(), crate::config::Config::default());
        ctx.update_config(|config| {
            config.sandbox.profile.worker = level;
            config.sandbox.profile_explicit.worker = true;
        });
        let _caller = server_caller_guard(&ctx, identity, trust);
        current().expect("the call names a caller")
    }

    #[test]
    fn each_route_starts_language_servers_with_its_own_rights() {
        use super::super::route_test_fixtures::route_identity_with_trust;
        let dir = tempfile::tempdir().unwrap();
        let root = ProjectRootId::from_path(dir.path()).unwrap();
        let route = |trust| route_identity_with_trust(&root, "session", trust);

        let app = route(BindTrust::Untrusted);
        assert!(matches!(
            caller(&app, BindTrust::Untrusted, SandboxMode::Standard),
            ServerStart::Refused
        ));
        let head = route(BindTrust::FirstParty);
        assert!(matches!(
            caller(&head, BindTrust::FirstParty, SandboxMode::Standard),
            ServerStart::Person
        ));
        let mut worker = route(BindTrust::FirstParty);
        Arc::get_mut(&mut worker.0).unwrap().scope = Some(
            serde_json::from_value(json!({
                "owner": {"kind": "reserved", "module_id": "prefrontal"},
                "ref": "worker", "scope_epoch": 1, "kind": "worker",
                "owner_authorized": true,
            }))
            .unwrap(),
        );
        assert!(access_grants::alfonso_worker(&worker));
        assert!(matches!(
            caller(&worker, BindTrust::FirstParty, SandboxMode::Off),
            ServerStart::Person
        ));
        #[cfg(unix)]
        assert!(matches!(
            caller(&worker, BindTrust::FirstParty, SandboxMode::Standard),
            ServerStart::Confined(_)
        ));
        // Edits from another computer are refused under any name.
        aft_db::read_fence::with_remote_mutation(true, || {
            assert!(matches!(
                caller(&head, BindTrust::FirstParty, SandboxMode::Standard),
                ServerStart::Refused
            ));
        });
    }
}
