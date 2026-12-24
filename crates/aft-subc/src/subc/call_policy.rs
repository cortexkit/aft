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
    let _ask_route = crate::access_policy::ask_route_guard(Some(ask_route));
    let _read_deny = ctx.read_deny_guard();
    let _grants =
        crate::access_policy::scope_grants_guard(access_grants::scope_grants_denial(identity));
    let _head = head_scope_guard(identity, trust);
    crate::access_policy::with_scope(Some(access_grants::policy_scope_key(identity)), || {
        let run = || {
            finish(remote_policy::with_call_policy(
                ctx, identity, request_id, tool, arguments, work,
            ))
        };
        if matches!(trust, BindTrust::Untrusted) {
            ctx.with_force_restrict(request_id, run)
        } else {
            run()
        }
    })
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
        && session
            .scope
            .as_ref()
            .is_some_and(|stamp| stamp.kind == ScopeKind::Head)
        && access_grants::scope_grants_denial(session).is_none())
    .then_some(session.session.as_str())
}
