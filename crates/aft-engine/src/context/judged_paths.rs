use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::access_policy::{self, AccessDecision, AccessOperation, AccessPolicy, AskRoute};
use crate::protocol::Response;
use aft_db::judged_call::JudgedUse;

use super::ReadPathPurpose;

impl super::AppContext {
    /// Remember what the path checks of the call on this thread decide, until
    /// the guard is dropped (see [`crate::context::confinement`]). `restricted`
    /// says that the call may not leave the project, whatever the setting is.
    #[must_use]
    pub fn judged_call_guard(
        &self,
        restricted: bool,
    ) -> crate::context::confinement::JudgedCallGuard {
        let config = Arc::clone(&self.config());
        let storage = self.storage_dir();
        let root = config
            .project_root
            .as_ref()
            .map(|root| self.resolved_path_restriction_root(root));
        crate::context::confinement::judged_call_guard(move || {
            let home = aft_base::read_deny::home_folder();
            let anywhere = root.is_none();
            let mut policy =
                AccessPolicy::from_config(&config, &storage, root.into_iter().collect(), &home);
            if anywhere {
                // Without a project there is no outside, as for checked paths.
                policy.outside = AccessDecision::Allow;
            }
            if restricted {
                policy.outside = AccessDecision::Deny(access_policy::AccessDenial::OutsideRoots);
            }
            policy
        })
    }

    /// Validate a write location without following its final path component.
    ///
    /// Checkpoint creation and restore use this mode because the final component
    /// is the object being preserved or replaced. Following a symlink there would
    /// authorize its target and change the stored snapshot key. Every ancestor is
    /// still resolved so a symlinked parent cannot escape the project root.
    pub fn validate_write_location(&self, req_id: &str, path: &Path) -> Result<PathBuf, Response> {
        self.authorize_write_location(req_id, path)
            .map(|(location, _)| location)
    }

    /// Finish the check of a path that `policy` or the person allowed: probe
    /// that it can be reached, and remember `identity` as the place that this
    /// call may open for `path`.
    pub(super) fn admit_checked_path(
        &self,
        req_id: &str,
        (path, identity): (&Path, PathBuf),
        policy: &Arc<AccessPolicy>,
        (operation, preserve_final): (AccessOperation, bool),
        purpose: ReadPathPurpose,
    ) -> Result<PathBuf, Response> {
        crate::bounded_io::probe_access(req_id, &identity)?;
        let Some(call) = crate::context::confinement::judged_call() else {
            return Ok(identity);
        };
        let judged_use = match (operation, preserve_final) {
            (_, true) => JudgedUse::WriteEntry,
            (AccessOperation::Write, false) => JudgedUse::WriteContent,
            (AccessOperation::Read, false) => JudgedUse::Read,
        };
        let member = matches!(
            purpose,
            ReadPathPurpose::IndexMember(_) | ReadPathPurpose::OutlineFile
        );
        // Files are also opened on threads without this call's route, where
        // the policy can't see that nobody could be asked. The exemption for
        // the session's own scratch was for this path alone.
        let cannot_ask = policy.outside == AccessDecision::Allow
            && matches!(
                access_policy::current_ask_route(),
                AskRoute::Unavailable | AskRoute::Fork { .. } | AskRoute::Deny
            );
        let policy = if cannot_ask || policy.standalone_owned_scratch {
            let mut plain = AccessPolicy::clone(policy);
            plain.standalone_owned_scratch = false;
            if cannot_ask {
                plain.outside = AccessDecision::Ask;
            }
            &Arc::new(plain)
        } else {
            policy
        };
        let context = std::ptr::from_ref(self) as usize;
        call.record(context, policy, path, &identity, judged_use, member);
        Ok(identity)
    }
}
