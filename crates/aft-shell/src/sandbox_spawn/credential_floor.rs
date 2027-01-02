use std::path::{Path, PathBuf};

use crate::sandbox_profile::SandboxProfile;
use aft_db::login_files::{cargo_credential_denies, credential_floor_paths};

#[cfg(any(target_os = "macos", target_os = "linux"))]
mod program_floor;
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(crate) use program_floor::apply as apply_program_floor;

/// Credential clients may use HOME, the password database, or explicit config
/// overrides. Include read/write denies for every location at every non-Off level,
/// without private-store exceptions. Backends enforce them or report their limits.
#[cfg(windows)]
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

#[cfg(unix)]
pub(super) fn add_local_credential_floor(
    profile: &mut SandboxProfile,
    home: &Path,
    roots: &[PathBuf],
    storage: PathBuf,
) -> Result<(), String> {
    let account = credential_account_home().map_err(|error| {
        format!("cannot resolve account home for the credential floor: {error}")
    })?;
    #[cfg(target_os = "linux")]
    for home in [home, &account] {
        create_missing_ssh_folder(home);
    }
    let results = crate::local_secret::program_door::results::prepare_root(&storage)
        .map_err(|error| format!("cannot protect the program door results directory: {error}"))?;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let sign_in = crate::bash_background::secret_handover::prepare_root(&storage)
        .map_err(|error| format!("cannot protect the sign-in directory: {error}"))?;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let protected = [results, sign_in];
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let protected = [results];
    apply_floor(profile, home, &account, roots, protected)?;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    crate::rm_guard::allow_in_profile(profile, &storage);
    #[cfg(target_os = "linux")]
    if let Some(mounts) = &mut profile.linux_mounts {
        mounts.require_bubblewrap = super::sign_in_floor::require_bubblewrap();
    }
    #[cfg(target_os = "macos")]
    // Take only the daemon's inherited socket, not sockets set up for a call.
    // The final canonicalization retains both spellings.
    profile.socket_deny.extend(super::operator_ssh_agent());
    Ok(())
}

/// Bubblewrap can close only a folder that exists. Where `~/.ssh` is missing, a command
/// could make one with its own list of known servers, and the next command would log in
/// to them. So AFT makes the folder first, empty and private, as ssh itself would.
#[cfg(target_os = "linux")]
fn create_missing_ssh_folder(home: &Path) {
    use std::os::unix::fs::DirBuilderExt;
    let folder = home.join(".ssh");
    if !folder.is_absolute() {
        return;
    }
    match std::fs::DirBuilder::new().mode(0o700).create(&folder) {
        Err(error) if error.kind() != std::io::ErrorKind::AlreadyExists => {
            crate::slog_debug!("cannot make the missing {}: {error}", folder.display());
        }
        _ => {}
    }
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn a_missing_ssh_folder_is_made_private_and_an_existing_name_stays() {
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::tempdir().unwrap();
    let folder = home.path().join(".ssh");
    create_missing_ssh_folder(home.path());
    assert_eq!(
        folder.metadata().unwrap().permissions().mode() & 0o777,
        0o700
    );
    std::fs::write(folder.join("known_hosts"), "kept").unwrap();
    create_missing_ssh_folder(home.path());
    assert_eq!(std::fs::read(folder.join("known_hosts")).unwrap(), b"kept");
    std::fs::remove_dir_all(&folder).unwrap();
    std::os::unix::fs::symlink("elsewhere", &folder).unwrap();
    create_missing_ssh_folder(home.path());
    assert!(!home.path().join("elsewhere").exists());
}

fn credential_account_home() -> std::io::Result<PathBuf> {
    #[cfg(all(test, unix))]
    if let Some(home) = super::level_policy_tests::account_home_override() {
        return home;
    }
    crate::production_storage::account_home()
}

#[cfg(any(target_os = "linux", windows))]
pub(super) fn add_credential_floor_with_account_home(
    profile: &mut SandboxProfile,
    home: &Path,
    account: &Path,
    roots: &[PathBuf],
) -> Result<(), String> {
    apply_floor(profile, home, account, roots, None)
}

fn apply_floor(
    profile: &mut SandboxProfile,
    home: &Path,
    account: &Path,
    roots: &[PathBuf],
    results: impl IntoIterator<Item = PathBuf>,
) -> Result<(), String> {
    let (mut denies, cargo_homes) =
        credential_floor_paths(home, Some(account), roots, |key| std::env::var_os(key))?;
    // Treat results like a login directory on every backend. In particular,
    // bubblewrap needs the mask and Landlock needs the read and write fence.
    denies.extend(results);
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
