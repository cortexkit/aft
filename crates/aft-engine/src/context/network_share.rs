//! Network folders, asked for by the text of the path before anything looks
//! at them (see `aft_base::network_share`).

use std::path::{Path, PathBuf};

use aft_base::network_share::{
    as_written, network_share_of, outside_share, rule_applies, Allowance,
};

use super::confinement::{allow_network_shares, read_deny::home_folder, NetworkShareGuard};
use super::{path_access, path_error_response, AppContext, ReadPathPurpose};
use crate::access_policy::{
    self, AccessDecision, AccessGrant, AccessOperation, ApprovalMode, AskRoute, GrantKind,
};
use crate::bash_permissions::PermissionAsk;
use crate::protocol::Response;

/// Let AFT's own work use the shares on which the folders of `config` lie, also
/// on threads that work for no call.
pub(super) fn use_folders_of(config: &crate::config::Config) {
    aft_base::network_share::use_own_folders(
        [&config.project_root, &config.storage_dir, &config.cache_dir]
            .into_iter()
            .flatten()
            .map(PathBuf::as_path),
    );
}

impl AppContext {
    /// The network shares that a tool call may touch, installed while the
    /// call runs. Every call gets this, whatever its arguments look like: a
    /// path can be encoded, and then only its later form names a share.
    #[doc(hidden)]
    #[must_use]
    pub fn network_share_guard(&self, req_id: &str) -> Option<NetworkShareGuard> {
        rule_applies().then(|| {
            // A call whose permissions can't be read reports that when it
            // checks its path. Until then it gets no share.
            self.network_share_scope(req_id)
                .ok()
                .flatten()
                .unwrap_or_else(|| allow_network_shares(Allowance::with_current([])))
        })
    }

    /// Let the call on this thread touch the network shares it is allowed to
    /// use until the guard is dropped. Every other share is left alone.
    /// `None` on a system without such paths.
    fn network_share_scope(&self, req_id: &str) -> Result<Option<NetworkShareGuard>, Response> {
        self.shares_with(req_id, [], false)
    }

    /// [`Self::network_share_scope`] for a shell command, with the folders
    /// the host has approved for it.
    #[doc(hidden)]
    pub fn shell_network_share_scope(
        &self,
        req_id: &str,
        approved: impl IntoIterator<Item = PathBuf>,
    ) -> Result<Option<NetworkShareGuard>, Response> {
        self.shares_with(req_id, approved, true)
    }

    fn shares_with(
        &self,
        req_id: &str,
        approved: impl IntoIterator<Item = PathBuf>,
        shell: bool,
    ) -> Result<Option<NetworkShareGuard>, Response> {
        if !rule_applies() {
            return Ok(None);
        }
        let policy = self.shared_access_policy(req_id)?;
        let route = self.ask_route();
        let outside = if shell {
            policy.outside.clone()
        } else {
            policy.outside_for_file_call()
        };
        // Where a file tool needs no question, it needs none for a share.
        let everywhere = !self.request_force_restrict(req_id)
            && match route {
                AskRoute::Missing => false,
                AskRoute::Lowered => !self.missing_plugin_route(),
                AskRoute::Deny | AskRoute::Unavailable | AskRoute::Fork { .. } => {
                    policy.mode == ApprovalMode::FullAccess
                }
                // A plugin host applies its own rules to a command's paths.
                AskRoute::Plugin { .. } if shell => false,
                _ => {
                    policy.mode == ApprovalMode::FullAccess
                        || (outside == AccessDecision::Allow
                            && policy.scope_grants_denial.is_none())
                }
            };
        let mut folders = self.folders_on_allowed_shares(&policy, route);
        folders.extend(approved);
        Ok(Some(allow_network_shares(
            Allowance::with_current(folders).everywhere(everywhere),
        )))
    }

    /// The folders whose shares a call may touch: those the person set up
    /// for the project and for AFT, the saved permissions, and what an
    /// answer allowed for this call only.
    fn folders_on_allowed_shares(
        &self,
        policy: &access_policy::AccessPolicy,
        route: AskRoute,
    ) -> Vec<PathBuf> {
        let config = self.config();
        let home = home_folder();
        let mut folders = Vec::from_iter(
            [
                config.project_root.clone(),
                config.storage_dir.clone(),
                config.cache_dir.clone(),
                self.linked_main_root.lock().clone(),
            ]
            .into_iter()
            .flatten(),
        );
        folders.extend(
            config
                .sandbox
                .read_deny
                .iter()
                .chain(&config.sandbox.write_allow)
                .map(|path| access_policy::expand_home(path, &home)),
        );
        folders.push(home);
        folders.extend(policy.grants.iter().map(|grant| grant.path.clone()));
        if let AskRoute::Plugin { once, .. }
        | AskRoute::Elicitation { once }
        | AskRoute::Consent { once, .. } = route
        {
            folders.extend(once.into_iter().map(|grant| grant.path));
        }
        folders
    }

    /// Decide by the text of `path` alone whether a file tool may look at it.
    /// A path on a share that the call may not touch goes to the same
    /// question, or gets the same refusal, as any path outside the project.
    /// A path that runs through a link to such a share is judged like the place
    /// the link names. The path checks run while the returned guard is held.
    pub(super) fn admit_network_share(
        &self,
        req_id: &str,
        path: &Path,
        operation: AccessOperation,
        purpose: ReadPathPurpose,
        allow_approval: bool,
    ) -> Result<Option<NetworkShareGuard>, Response> {
        let rooted = self.resolve_relative_path(path);
        if network_share_of(&rooted).is_none() && outside_share(&rooted).is_none() {
            return Ok(None);
        }
        let scope = self.network_share_scope(req_id)?;
        let Some(named) = outside_share(&rooted) else {
            return Ok(scope);
        };
        let identity = as_written(&named);
        if self.request_force_restrict(req_id) {
            return Err(self.outside_project_refusal(req_id, path));
        }
        let decide =
            |policy: &access_policy::AccessPolicy| policy.decide_by_text(operation, &identity);
        let policy = self.policy_for_saved_path(req_id, operation, &identity, false, |policy| {
            decide(policy) == AccessDecision::Ask
        })?;
        let decision = decide(&policy);
        if let AccessDecision::Deny(denial) = decision {
            return Err(path_access::denial_response(
                self, req_id, path, &identity, operation, false, &policy, denial,
            ));
        }
        if self.missing_ask_route() {
            return Err(path_access::route_missing_response(self, req_id));
        }
        if !allow_approval && policy.outside_for_file_call() == AccessDecision::Allow
            || decision == AccessDecision::Ask && !allow_approval
        {
            return Err(self.outside_project_refusal(req_id, path));
        }
        if decision == AccessDecision::Ask {
            // Only a search is known to need a folder. Whether another path
            // names a file or a folder would take a look at it.
            let kind = match purpose {
                ReadPathPurpose::Search(_) | ReadPathPurpose::IndexMember(_) => GrantKind::Subtree,
                _ => GrantKind::File,
            };
            self.ask_by_text(req_id, path, &identity, operation, kind)?;
        }
        // Nothing asks on this route, or the settings allow the path.
        let allowance = Allowance::with_current([identity]);
        drop(scope);
        Ok(Some(allow_network_shares(allowance)))
    }

    /// [`Self::admit_network_share`] for a file that a tool wants to write.
    pub(super) fn admit_write_on_network_share(
        &self,
        req_id: &str,
        path: &Path,
    ) -> Result<Option<NetworkShareGuard>, Response> {
        let purpose = ReadPathPurpose::File;
        self.admit_network_share(req_id, path, AccessOperation::Write, purpose, true)
    }

    /// Put the question for `identity` to the host, or go on where the route
    /// needs no answer.
    fn ask_by_text(
        &self,
        req_id: &str,
        original: &Path,
        identity: &Path,
        operation: AccessOperation,
        kind: GrantKind,
    ) -> Result<(), Response> {
        if let Some(answer) = self.answer_without_question(req_id, original, identity, operation) {
            return answer;
        }
        self.question_response(
            req_id,
            original,
            AccessGrant {
                path: identity.to_path_buf(),
                kind,
                operation,
            },
        )
    }

    /// Apply the setting for paths outside the project to the network folders
    /// that a shell command names. What stays in `asks` needs an answer. A
    /// client that is confined to the project gets none of them.
    #[doc(hidden)]
    pub fn filter_network_share_asks(
        &self,
        req_id: &str,
        asks: &mut Vec<PermissionAsk>,
        local_shell: bool,
    ) -> Result<(), Response> {
        if self.request_force_restrict(req_id) {
            if let Some(target) = asks.iter().flat_map(|ask| &ask.targets).next() {
                return Err(self.outside_project_refusal(req_id, &target.path));
            }
        }
        // No answer can allow a path whose server the text doesn't tell.
        let unclear = asks
            .iter()
            .flat_map(|ask| &ask.targets)
            .find(|target| network_share_of(&target.path).is_some_and(|it| it.is_unclear()));
        if let Some(target) = unclear {
            return Err(path_access::denied_path(req_id, &target.path));
        }
        self.filter_bash_outside_asks(req_id, asks, local_shell)
    }

    /// Hold a shell command for the question about a network folder.
    #[doc(hidden)]
    pub fn ask_for_network_share(
        &self,
        req_id: &str,
        folder: &AccessGrant,
    ) -> Result<(), Response> {
        self.question_response(req_id, &folder.path, folder.clone())
    }

    fn outside_project_refusal(&self, req_id: &str, path: &Path) -> Response {
        let root = self.config().project_root.clone().unwrap_or_default();
        path_error_response(req_id, path, &self.resolved_path_restriction_root(&root))
    }

    /// Whether `path` is on a network share that the call may not touch.
    pub(super) fn on_unapproved_share(&self, req_id: &str, path: &Path) -> bool {
        outside_share(path).is_some()
            && self
                .network_share_scope(req_id)
                .map_or(true, |_scope| outside_share(path).is_some())
    }
}
