use std::path::{Path, PathBuf};

use crate::sandbox_profile::SandboxProfile;
use aft_db::login_files::{cargo_credential_denies, credential_floor_paths};

/// Credential clients may use HOME, the password database, or explicit config
/// overrides. Include read/write denies for every location at every non-Off level,
/// without private-store exceptions. Backends enforce them or report their limits.
pub(super) fn add_credential_floor(
    profile: &mut SandboxProfile,
    home: &Path,
    roots: &[PathBuf],
) -> Result<(), String> {
    let account = credential_account_home().map_err(|error| {
        format!("cannot resolve account home for the credential floor: {error}")
    })?;
    add_credential_floor_with_account_home(profile, home, &account, roots)
}

fn credential_account_home() -> std::io::Result<PathBuf> {
    #[cfg(all(test, unix))]
    if let Some(home) = super::level_policy_tests::account_home_override() {
        return home;
    }
    crate::production_storage::account_home()
}

pub(super) fn add_credential_floor_with_account_home(
    profile: &mut SandboxProfile,
    home: &Path,
    account: &Path,
    roots: &[PathBuf],
) -> Result<(), String> {
    let (denies, cargo_homes) =
        credential_floor_paths(home, Some(account), roots, |key| std::env::var_os(key))?;
    #[cfg(unix)]
    let before_floor = profile.write_deny.len();
    profile.read_deny.extend(denies.iter().cloned());
    profile.write_deny.extend(denies);
    add_relaxed_cargo_credential_denies(profile, cargo_homes.clone())?;
    #[cfg(unix)]
    if let Some(mounts) = &mut profile.linux_mounts {
        mounts.cargo_homes = cargo_homes;
        mounts
            .credential_masks
            .extend_from_slice(&profile.write_deny[before_floor..]);
        if profile.mode == crate::config::SandboxMode::Strict {
            // Retain earlier mandatory denies even if the mount layer also
            // masks them. Only the appended floor can move to fallback.
            mounts.fallback_write_deny = profile.write_deny.split_off(before_floor);
        }
        if let Some(socket) = super::operator_ssh_agent() {
            let paths = if socket.is_absolute() {
                vec![socket]
            } else {
                roots.iter().map(|root| root.join(&socket)).collect()
            };
            for path in paths {
                mounts.credential_masks.extend(
                    crate::sandbox_profile::resolve_env_deny_paths(path, "SSH_AUTH_SOCK")
                        .map_err(|error| error.to_string())?,
                );
            }
        }
    }
    Ok(())
}

pub(super) fn add_relaxed_cargo_credential_denies(
    profile: &mut SandboxProfile,
    cargo_homes: Vec<PathBuf>,
) -> Result<(), String> {
    let (prefixes, paths) = cargo_credential_denies(cargo_homes)?;
    profile.deny_prefixes.extend(prefixes);
    profile.read_deny.extend(paths.iter().cloned());
    profile.write_deny.extend(paths);
    Ok(())
}
