#[cfg(target_os = "linux")]
use super::super::SandboxProfile;
use super::super::{ChildEnvironment, SandboxMode, SpawnPlan};
use aft_db::login_files::{program_login_paths, program_service_paths};
use aft_db::sandbox_profile::resolve_env_deny_paths;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

/// Apply the extra restrictions after preparing the environment of a local
/// shell that can request permission to run outside the sandbox. Off launches
/// and host grants have no such restrictions.
pub(crate) fn apply(
    plan: &mut SpawnPlan,
    cwd: &Path,
    user_env: &BTreeMap<String, String>,
    start_env: &ChildEnvironment,
) -> Result<(), String> {
    let SpawnPlan::Launcher { profile, .. } = plan else {
        return Ok(());
    };
    if profile.mode == SandboxMode::Off {
        return Ok(());
    }
    let account = super::credential_account_home().map_err(|error| {
        format!("cannot resolve account home for the credential floor: {error}")
    })?;
    let user = |key: &str| user_env.get(key).map(OsString::from);
    let inherited = |key: &str| std::env::var_os(key);
    let start = |key: &str| start_env.get(OsStr::new(key)).cloned();
    let homes = [
        Some(account),
        inherited("HOME").map(PathBuf::from),
        user("HOME").map(PathBuf::from),
    ]
    .into_iter()
    .flatten()
    .filter(|home| home.is_absolute())
    .collect::<BTreeSet<_>>();
    let homes = homes.iter().map(PathBuf::as_path).collect::<Vec<_>>();
    let roots = [cwd.to_path_buf()];
    // A caller can point a program at a project file without turning that file
    // into the person's saved login. Protect the operator's locations instead.
    let mut logins = program_login_paths(&homes, &roots, inherited);
    logins.extend(program_login_paths(&homes, &roots, user));
    let services = program_service_paths(&homes, &roots, |key| {
        if matches!(key, "DOCKER_HOST" | "CONTAINER_HOST") {
            return start(key).into_iter().collect();
        }
        // The shell's start environment can select another service directory,
        // but it does not open the one the operator's programs use.
        [start(key), user(key), inherited(key)]
            .into_iter()
            .flatten()
            .collect()
    });
    logins.extend(services.keys);
    let mut denies = resolve(logins, "program login or VM key")?;
    denies.retain(|path| !profile.read_deny.iter().any(|deny| path.starts_with(deny)));

    #[cfg(target_os = "macos")]
    {
        profile
            .socket_deny
            .extend(resolve(services.sockets, "service socket")?);
        profile.write_deny.extend(denies.iter().cloned());
    }
    #[cfg(target_os = "linux")]
    {
        let strict = profile.mode == SandboxMode::Strict;
        if strict {
            split_linux_reads(profile, &denies)?;
        } else {
            profile.write_deny.extend(denies.iter().cloned());
        }
        if let Some(mounts) = &mut profile.linux_mounts {
            // Bubblewrap can mask only entries that already exist. Retain the
            // full read policy for Landlock, which does not need these mounts.
            mounts
                .credential_masks
                .extend(denies.iter().filter(|path| exists(path)).cloned());
            let sockets = services.sockets.into_iter().chain(services.socket_dirs);
            mounts.read_masks.extend(
                resolve(sockets, "service socket")?
                    .into_iter()
                    .filter(|path| exists(path)),
            );
            if strict {
                mounts.fallback_write_deny.extend(denies.iter().cloned());
            }
        }
    }
    profile.read_deny.extend(denies);
    // All appended paths have already been resolved with their aliases. Sort
    // them with the existing floor without re-resolving the prepared profile.
    for paths in [
        &mut profile.read_deny,
        &mut profile.write_deny,
        &mut profile.socket_deny,
    ] {
        paths.sort_unstable();
        paths.dedup();
    }
    Ok(())
}

fn resolve(
    paths: impl IntoIterator<Item = PathBuf>,
    kind: &str,
) -> Result<BTreeSet<PathBuf>, String> {
    let mut resolved = BTreeSet::new();
    for path in paths {
        resolved.extend(resolve_env_deny_paths(path, kind).map_err(|error| error.to_string())?);
    }
    Ok(resolved)
}

#[cfg(target_os = "linux")]
fn exists(path: &Path) -> bool {
    path.symlink_metadata().is_ok()
}

#[cfg(target_os = "linux")]
fn split_linux_reads(
    profile: &mut SandboxProfile,
    new_denies: &BTreeSet<PathBuf>,
) -> Result<(), String> {
    use super::super::{
        split_read_grants_with_inventory, IntendedReadGrant, SecureReadDirectoryLister,
    };

    // Strict compiled its Landlock allowlist before the provider ran. Carve
    // the new denies out of existing grants, without restoring any previously
    // excluded reads or treating previously listed files as required inodes.
    let denies = new_denies.iter().cloned().collect::<Vec<_>>();
    let split = |grants: &mut Vec<PathBuf>, previously_listed: &[PathBuf]| {
        let intended = grants
            .iter()
            .cloned()
            .map(|path| IntendedReadGrant {
                path,
                force_children: false,
                mandatory: false,
            })
            .collect::<Vec<_>>();
        let (paths, mut listed) =
            split_read_grants_with_inventory(&intended, &denies, &mut SecureReadDirectoryLister)?;
        listed.extend(
            previously_listed
                .iter()
                .filter(|path| paths.binary_search(path).is_ok())
                .cloned(),
        );
        listed.sort_unstable();
        listed.dedup();
        *grants = paths;
        Ok::<_, String>(listed)
    };
    profile.read_allow_listed = split(&mut profile.read_allow, &profile.read_allow_listed)?;
    split(&mut profile.data_policy.read_allow, &[])?;
    profile
        .data_policy
        .read_files
        .retain(|path| !new_denies.iter().any(|deny| path.starts_with(deny)));
    profile
        .data_policy
        .read_metadata_allow
        .retain(|path| !new_denies.iter().any(|deny| path.starts_with(deny)));
    Ok(())
}
