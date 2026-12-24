//! Whether a path is scratch of the calling session's own commands. The temp
//! guards close every other scratch folder, so the answer decides between an
//! ordinary read or write and a refusal.
use std::path::Path;

use super::AppContext;
use crate::access_policy::{
    current_ask_route, linked_worktree::head_session, AccessDecision, AccessDenial, AskRoute,
};
use crate::bash_background::BgTaskRegistry;
use crate::policy_path::policy_path;
use crate::protocol::Response;

/// Whether `location` (absolute, with at least its parent resolved) is an
/// entry inside scratch that a task of `session` still owns.
/// A final symlink is never owned: the registry's check resolves the whole
/// path, which would judge the link's target rather than the link entry a
/// delete, move or replace acts on. A missing target is judged by its nearest
/// existing ancestor, which is already resolved because the parent is.
fn session_owned_scratch_location(
    registry: &BgTaskRegistry,
    session: &str,
    location: &Path,
) -> bool {
    let candidate = match std::fs::symlink_metadata(location) {
        Ok(metadata) if metadata.file_type().is_symlink() => return false,
        Ok(_) => Some(location),
        Err(_) => location.ancestors().skip(1).find(|parent| parent.exists()),
    };
    candidate.is_some_and(|candidate| registry.is_session_owned_scratch_path(session, candidate))
}

impl AppContext {
    /// Whether the entry that this call names is scratch of its own session,
    /// so that the temp guards let it through. Only a call that they judge can
    /// tell: a plugin's, or a main agent's that they just refused.
    pub(super) fn acts_on_own_scratch(
        &self,
        req_id: &str,
        original: &Path,
        identity: &Path,
        decision: &AccessDecision,
        artifact_session: Option<&str>,
        preserve_final: bool,
    ) -> Result<bool, Response> {
        let session = match (current_ask_route(), decision) {
            (_, AccessDecision::Allow | AccessDecision::Deny(AccessDenial::Floor)) => None,
            (AskRoute::Plugin { scope, .. }, _) => Some(scope.session().to_owned()),
            (_, AccessDecision::Deny(AccessDenial::UnsafeTemp(_))) => {
                head_session().map(|session| session.to_string())
            }
            _ => None,
        };
        let Some(session) = session else {
            return Ok(false);
        };
        let registry = self.bash_background.clone();
        // Ownership is judged on the entry the tool names. A read opens
        // the fully resolved target, so `identity` is that entry. A write
        // is judged on the requested spelling with its parent resolved
        // and its final component kept as spelled, the same identity the
        // write-location check uses. An outside entry that is a symlink
        // into the session's scratch is therefore a different entry and
        // never owned: deleting, replacing or writing through it still
        // asks, because those act on (or through) the outside link.
        let spelled = (artifact_session.is_none() && !preserve_final)
            .then(|| self.resolve_relative_path(original));
        let location_identity = identity.to_path_buf();
        crate::bounded_io::run(identity, None, move |_| {
            let location = match spelled {
                Some(spelled) => match (spelled.parent(), spelled.file_name()) {
                    (Some(parent), Some(name)) => policy_path(parent).join(name),
                    _ => policy_path(&spelled),
                },
                None => location_identity,
            };
            Ok(session_owned_scratch_location(
                &registry, &session, &location,
            ))
        })
        .map_err(|error| {
            Response::error(
                req_id,
                crate::bounded_io::timeout_code(&error),
                error.to_string(),
            )
        })
    }

    /// A read of the session's own scratch that no longer exists (cleanup
    /// removes it when the command exits) has nothing to grant. Answer
    /// not-found rather than raising a permission ask (`asks`), or telling a
    /// main agent that its own folder is another session's.
    pub(super) fn removed_scratch_response(
        &self,
        req_id: &str,
        original: &Path,
        identity: &Path,
        session: &str,
        asks: bool,
        decision: &AccessDecision,
    ) -> Option<Response> {
        let refused_head = matches!(decision, AccessDecision::Deny(AccessDenial::UnsafeTemp(_)))
            && head_session().is_some();
        if !(asks || refused_head)
            || !self
                .bash_background
                .is_session_missing_scratch_path(session, identity)
        {
            return None;
        }
        Some(Response::error(
            req_id,
            "not_found",
            format!(
                "file not found: {}; task scratch is removed when its command exits",
                original.display()
            ),
        ))
    }
}
