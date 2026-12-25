#[cfg(feature = "test-support")]
use super::policy_load_probe;
use super::{read_policy_cache, App, AppContext};
use crate::access_policy::{
    self, AccessGrant, AccessOperation, AccessPolicy, ApprovalMode, GrantKind,
};
use crate::db::access_grants as store;
use crate::protocol::Response;
use aft_shell::late_result_bus::grant_revokes::Gate;
use std::{path::Path, sync::Arc};

impl App {
    #[doc(hidden)]
    pub fn grant_revoke_gate(&self) -> &Arc<Gate> {
        &self.grant_revokes
    }
}

#[derive(Default)]
pub(super) struct StoredPolicy {
    pub(super) grants: Vec<AccessGrant>,
    pub(super) handed_over: store::handed_over::HandedOver,
    pub(super) mode: ApprovalMode,
    pub(super) role: store::ScopeRole,
    pub(super) person_could_cover: bool,
}

impl AppContext {
    #[doc(hidden)]
    pub fn grant_revoke_gate(&self) -> &Gate {
        self.app.grant_revoke_gate()
    }

    pub(super) fn stored_policy_for_revoke_gate(
        &self,
        req_id: &str,
        requested: Option<&AccessGrant>,
    ) -> Result<StoredPolicy, Response> {
        let Some(scope) = access_policy::current_scope() else {
            return Ok(StoredPolicy::default());
        };
        #[cfg(feature = "test-support")]
        policy_load_probe::grants(req_id);
        let Some(db) = self.db() else {
            return Ok(StoredPolicy::default());
        };
        let unavailable = |message| Response::error(req_id, "grants_unavailable", message);
        // The rest of this request's policy is built from the same snapshot.
        let outside = self.config().file_access.outside_project;
        let conn = db
            .lock()
            .map_err(|_| unavailable("grant database lock poisoned".to_owned()))?;
        let result = (|| {
            let hold_person = self.grant_revoke_gate().hold_person();
            let could_cover = |grant: &AccessGrant| {
                requested.is_some_and(|request| {
                    grant.covers_kind(request.operation, &request.path, request.kind)
                })
            };
            let rows = store::list_for_policy(&conn, &scope, hold_person, could_cover)?;
            let handed_over = store::handed_over::still_allowed(
                &conn,
                &scope,
                rows.handed_over,
                hold_person,
                could_cover,
                |head| self.current_outside_project(head.harness.as_ref()),
            )?;
            Ok(StoredPolicy {
                grants: rows.grants,
                mode: store::mode(&conn, &scope, outside)?,
                role: store::scope_role(&conn, &scope)?,
                person_could_cover: (rows.person_could_cover || handed_over.person_could_cover)
                    && access_policy::scope_grants_denial().is_none(),
                handed_over,
            })
        })();
        result.map_err(|error: rusqlite::Error| unavailable(error.to_string()))
    }

    pub(super) fn policy_for_saved_path(
        &self,
        req_id: &str,
        operation: AccessOperation,
        path: &Path,
        tree: bool,
        asks: impl FnOnce(&AccessPolicy) -> bool,
    ) -> Result<Arc<AccessPolicy>, Response> {
        let gate = self.grant_revoke_gate();
        if !gate.hold_person() || access_policy::current_scope().is_none() {
            return self.shared_access_policy(req_id);
        }
        let request = AccessGrant {
            path: path.to_owned(),
            operation,
            kind: if tree {
                GrantKind::Subtree
            } else {
                GrantKind::File
            },
        };
        let (policy, could_cover) = self.build_access_policy_snapshot(req_id, Some(&request))?;
        let entry = read_policy_cache::current(self as *const Self as usize, req_id);
        if could_cover
            && asks(&policy)
            && entry.as_ref().is_none_or(|entry| entry.first_drain_wait())
            && gate.wait_for_drain(crate::bounded_io::current().map(|budget| budget.deadline))
        {
            // The rows read before waiting can't authorize this call. Copy the
            // current rows in case the reader revoked its only covering grant.
            let policy = Arc::new(self.build_access_policy(req_id)?);
            if let Some(entry) = entry {
                entry.set(policy.clone());
            }
            return Ok(policy);
        }
        Ok(Arc::new(policy))
    }
}

#[cfg(test)]
mod tests;
