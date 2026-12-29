use crate::access_policy::{AccessOperation, AccessPolicy};
use crate::sandbox_profile::SandboxProfile;
use crate::sandbox_spawn::checkout_controls::add_mxc_worker_controls;
use aft_base::policy_path::contains_resolved;

#[path = "git.rs"]
mod git;

pub(super) fn add(profile: &mut SandboxProfile, access: &AccessPolicy) -> Result<(), String> {
    // The compiled writable roots include the checkout, configured folders and
    // saved directory grants, but not caches or the launcher temp directory.
    let roots = profile.writable_roots.clone();
    let write_grants = access.shell_grants(AccessOperation::Write);
    if let Some(checkout) = access.roots.first() {
        git::add_settings(profile, checkout);
    }
    for root in &roots {
        // Scanning a configured folder must not grant writes outside it to a
        // linked repository's shared Git store.
        let grant_linked_git = access
            .roots
            .iter()
            .chain(&write_grants)
            .any(|path| contains_resolved(path, root) && contains_resolved(root, path));
        git::add(profile, root, &roots, grant_linked_git)?;
    }
    add_mxc_worker_controls(profile, &roots)
}

#[cfg(test)]
#[path = "controls_tests.rs"]
mod tests;
