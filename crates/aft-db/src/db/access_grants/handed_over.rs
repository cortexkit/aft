//! Folders that a head gave its worker because the head's own policy opened
//! them, not because a person approved them. The person can close the head's
//! access while the worker runs, so such a folder counts only while the
//! head's present policy still opens it.
use super::{list_for_policy, mode, parent, resolve_scope, scope_config, Connection, ScopeKey};
use crate::access_policy::{AccessGrant, AccessOperation, ApprovalMode};
use crate::config::{Config, OutsideProject};
use crate::policy_path::{permission_reaches, policy_path};
use std::path::PathBuf;

/// What a worker keeps of these folders. Every call of a worker asks for it,
/// so it takes a few indexed queries, and none for a worker without such a
/// folder.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct HandedOver {
    allowed: Vec<AccessGrant>,
    /// The head's project and the folders that it opens only if they lie in
    /// it. To compare them, the project's path must be resolved on disk.
    in_project: Option<(PathBuf, Vec<AccessGrant>)>,
    /// A person's grant that is on hold could open one of the folders.
    pub person_could_cover: bool,
}

impl HandedOver {
    /// The folders that count. Reads the disk: call it without the database
    /// lock.
    pub fn resolve(self) -> Vec<AccessGrant> {
        let mut grants = self.allowed;
        if let Some((project, folders)) = self.in_project {
            let project = policy_path(&project);
            grants.extend(
                folders
                    .into_iter()
                    .filter(|grant| permission_reaches(&grant.path, &project)),
            );
        }
        grants
    }
}

/// Judge `folders` of the scope `worker` by the policy that its head has now.
/// `outside` gives the person's present setting for a session with the head's
/// configuration. A head that has ended opens nothing. If the head's session
/// was revived since it launched the worker, its newest scope decides.
///
/// Protected paths aren't checked here: the worker's own policy closes them.
pub fn still_allowed(
    conn: &Connection,
    worker: &ScopeKey,
    folders: Vec<AccessGrant>,
    hold_person: bool,
    mut could_cover: impl FnMut(&AccessGrant) -> bool,
    outside: impl FnOnce(&Config) -> OutsideProject,
) -> rusqlite::Result<HandedOver> {
    let mut result = HandedOver::default();
    if folders.is_empty() {
        return Ok(result);
    }
    let Some(head) = parent(conn, worker)? else {
        return Ok(result);
    };
    let Some(head) = resolve_scope(conn, &head.owner, &head.scope_ref)? else {
        return Ok(result);
    };
    let Some(config) = scope_config(conn, &head)? else {
        return Ok(result);
    };
    let outside = outside(&config);
    let mode = mode(conn, &head, outside)?;
    if mode == ApprovalMode::FullAccess && outside != OutsideProject::Refuse {
        result.allowed = folders;
        return Ok(result);
    }
    let mut held = Vec::new();
    let saved = list_for_policy(conn, &head, hold_person, |grant| {
        held.push(grant.clone());
        false
    })?
    .grants;
    let mut in_project = Vec::new();
    for folder in folders {
        let covered_by = |grants: &[AccessGrant]| {
            (mode != ApprovalMode::ReadOnly || folder.operation == AccessOperation::Read)
                && grants.iter().any(|grant| {
                    !crate::access_policy::temp::is_shared_subtree(grant)
                        && grant.covers_kind(folder.operation, &folder.path, folder.kind)
                })
        };
        if covered_by(&saved) {
            result.allowed.push(folder);
            continue;
        }
        result.person_could_cover |= covered_by(&held) && could_cover(&folder);
        in_project.push(folder);
    }
    result.in_project = config.project_root.map(|project| (project, in_project));
    Ok(result)
}
