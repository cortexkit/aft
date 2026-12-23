//! Keep a worker's command out of every other command's private temp folder.

use std::path::{Path, PathBuf};

use crate::sandbox_profile::SandboxProfile;

/// Deny every scratch parent of this account except the command's own folder.
/// A command that an earlier version started may still run in the previous
/// parent, so that one is covered for as long as it exists.
pub(super) fn protect(profile: &mut SandboxProfile) -> Result<(), String> {
    protect_in(profile, &crate::task_temp_reads::scratch_parents().all())
}

fn protect_in(profile: &mut SandboxProfile, roots: &[PathBuf]) -> Result<(), String> {
    let own = &profile.temp_dir;
    let in_scratch = |path: &Path| roots.iter().any(|root| path.starts_with(root));
    let keep = |paths: &mut Vec<PathBuf>| -> Result<(), String> {
        let mut retained = Vec::with_capacity(paths.len());
        for path in paths.drain(..) {
            let resolved = crate::sandbox_profile::resolve_env_deny_paths(
                path.clone(),
                "worker scratch exception",
            )
            .map_err(|error| error.to_string())?;
            if !resolved
                .iter()
                .any(|path| in_scratch(path) && !path.starts_with(own))
            {
                retained.push(path);
            }
        }
        *paths = retained;
        Ok(())
    };
    keep(&mut profile.data_policy.read_allow)?;
    keep(&mut profile.data_policy.read_files)?;
    keep(&mut profile.data_policy.write_allow)?;
    keep(&mut profile.data_policy.read_metadata_allow)?;
    profile.data_policy.deny.extend(roots.iter().cloned());
    profile.data_policy.read_allow.push(own.clone());
    profile.data_policy.write_allow.push(own.clone());
    #[cfg(target_os = "macos")]
    {
        let name = own
            .file_name()
            .ok_or("worker temp has no name")?
            .to_string_lossy();
        let own_socket = own.with_file_name(format!("{name}{BROKER_SUFFIX}"));
        // The profile's one socket rule covers the parent that new endpoints
        // are made in. Endpoints left in another parent are denied by name;
        // none can be added there, because nothing new is made in it.
        for root in roots
            .iter()
            .filter(|root| *root != super::managed_task_temp_root())
        {
            let Ok(entries) = std::fs::read_dir(root) else {
                continue;
            };
            profile.socket_deny.extend(
                entries
                    .flatten()
                    .filter(|entry| entry.file_name().to_string_lossy().ends_with(BROKER_SUFFIX))
                    .map(|entry| entry.path())
                    .filter(|path| *path != own_socket),
            );
        }
        profile.data_policy.read_metadata_allow.push(own_socket);
    }
    Ok(())
}

#[cfg(target_os = "macos")]
const BROKER_SUFFIX: &str = ".gh-read.sock";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_is_denied_other_scratch_in_the_current_and_previous_parent() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let roots = [base.join("aft-w-1000"), base.join("aft-w")];
        for name in ["000000000001", "000000000002"] {
            for root in &roots {
                std::fs::create_dir_all(root.join(name)).unwrap();
            }
        }
        let old_socket = roots[1].join("000000000002.gh-read.sock");
        std::fs::write(&old_socket, "").unwrap();
        let own = roots[0].join("000000000001");
        let mut profile = SandboxProfile::build(
            vec![base.join("aft-w")],
            vec![],
            vec![],
            vec![],
            vec![],
            vec![],
            vec![],
            own.clone(),
        )
        .unwrap();
        let siblings = roots.each_ref().map(|root| root.join("000000000002"));
        profile.data_policy.read_allow.extend(siblings.clone());
        profile.data_policy.write_allow.extend(siblings.clone());
        protect_in(&mut profile, &roots).unwrap();
        for sibling in &siblings {
            assert!(!profile.data_policy.read_allow.contains(sibling));
            assert!(!profile.data_policy.write_allow.contains(sibling));
            assert!(
                profile
                    .data_policy
                    .deny
                    .iter()
                    .any(|deny| sibling.starts_with(deny)),
                "{} is not denied",
                sibling.display()
            );
        }
        assert!(profile.data_policy.read_allow.contains(&own));
        assert!(profile.data_policy.write_allow.contains(&own));
        #[cfg(target_os = "macos")]
        assert!(profile.socket_deny.contains(&old_socket));
    }
}
