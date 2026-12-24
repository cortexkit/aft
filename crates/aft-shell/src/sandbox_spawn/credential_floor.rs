use std::collections::BTreeSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use crate::sandbox_profile::SandboxProfile;
use aft_base::bash_env::{CredentialLocation, CREDENTIAL_LOCATION_ENV_VARS};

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
    #[cfg(target_os = "linux")]
    for home in [home, &account] {
        create_missing_ssh_folder(home);
    }
    add_credential_floor_with_account_home(profile, home, &account, roots)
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

pub(super) fn credential_floor_paths(
    home: &Path,
    account: Option<&Path>,
    roots: &[PathBuf],
    getenv: impl Fn(&str) -> Option<OsString>,
) -> Result<(Vec<PathBuf>, Vec<PathBuf>), String> {
    let mut denies = Vec::new();
    let mut cargo_homes = Vec::new();
    let mut homes = BTreeSet::new();
    for (home, source) in [(Some(home), "HOME"), (account, "account home")] {
        if let Some(home) = home {
            homes.extend(
                crate::sandbox_profile::resolve_env_deny_paths(home.to_path_buf(), source)
                    .map_err(|error| error.to_string())?,
            );
        }
    }
    for home in homes {
        denies.extend(
            [
                ".ssh",
                ".gnupg",
                "Library/Keychains",
                ".aws",
                ".config/gcloud",
                ".azure",
                ".config/gh",
                ".netrc",
                ".docker/config.json",
                ".npmrc",
                ".pypirc",
                ".git-credentials",
                ".config/git/credentials",
            ]
            .map(|path| home.join(path)),
        );
        // curl and Git's HTTP transport read this name on Windows.
        #[cfg(windows)]
        denies.push(home.join("_netrc"));
        #[cfg(windows)]
        if let Some(appdata) = getenv("APPDATA")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
        {
            denies.extend(["GitHub CLI", "gnupg", "gcloud"].map(|path| appdata.join(path)));
        }
        let (overrides, cargo) = relaxed_credential_paths(&home, roots, &getenv)?;
        denies.extend(overrides);
        cargo_homes.extend(cargo);
    }
    denies.sort_unstable();
    denies.dedup();
    cargo_homes.sort_unstable();
    cargo_homes.dedup();
    Ok((denies, cargo_homes))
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

/// The path prefixes of the credential files in each Cargo home, and the
/// credential files there now with the files they link to.
fn cargo_credential_denies(
    cargo_homes: Vec<PathBuf>,
) -> Result<(Vec<PathBuf>, Vec<PathBuf>), String> {
    let mut prefixes = Vec::new();
    let mut denies = Vec::new();
    for cargo_home in cargo_homes {
        prefixes.extend(
            crate::sandbox_profile::resolve_env_deny_paths(
                cargo_home.join("credentials"),
                "CARGO_HOME",
            )
            .map_err(|error| error.to_string())?,
        );
        // Resolve existing prefix matches too: a credentials file can itself be a
        // symlink to a secret outside CARGO_HOME.
        match std::fs::read_dir(&cargo_home) {
            Ok(entries) => {
                for entry in entries {
                    let entry = match entry {
                        Ok(entry) => entry,
                        Err(error) => {
                            return Err(format!(
                                "cannot inspect CARGO_HOME credential entry: {error}"
                            ))
                        }
                    };
                    if !entry
                        .file_name()
                        .to_string_lossy()
                        .to_lowercase()
                        .starts_with("credentials")
                    {
                        continue;
                    }
                    denies.extend(
                        crate::sandbox_profile::resolve_env_deny_paths(entry.path(), "CARGO_HOME")
                            .map_err(|error| error.to_string())?,
                    );
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(format!(
                    "cannot inspect CARGO_HOME credentials in {}: {error}",
                    cargo_home.display()
                ))
            }
        }
    }
    Ok((prefixes, denies))
}

/// The credential files and folders that every sandbox level protects, for
/// callers that compare a command's targets with them. This list is longer
/// than the one the file tools refuse.
pub struct CredentialList {
    paths: Vec<PathBuf>,
    prefixes: Vec<String>,
}

impl CredentialList {
    /// Read the list for `home`, the account's own home and the credential
    /// settings in the environment. `roots` are the folders that relative
    /// settings start from. Fails when any location can't be resolved.
    pub fn load(home: &Path, roots: &[PathBuf]) -> Result<Self, String> {
        let account = credential_account_home().map_err(|error| error.to_string())?;
        Self::with_environment(home, Some(&account), roots, |key| std::env::var_os(key))
    }

    fn with_environment(
        home: &Path,
        account: Option<&Path>,
        roots: &[PathBuf],
        getenv: impl Fn(&str) -> Option<OsString>,
    ) -> Result<Self, String> {
        let (denies, cargo_homes) = credential_floor_paths(home, account, roots, getenv)?;
        let (prefixes, cargo) = cargo_credential_denies(cargo_homes)?;
        let mut paths = Vec::new();
        for path in denies.into_iter().chain(cargo) {
            // A link and the file it leads to are both protected.
            paths.extend(
                crate::sandbox_profile::resolve_env_deny_paths(path, "credential location")
                    .map_err(|error| error.to_string())?,
            );
        }
        Ok(Self {
            paths: paths.iter().map(|path| folded(path)).collect(),
            prefixes: prefixes
                .iter()
                .map(|path| folded(path).to_string_lossy().into_owned())
                .collect(),
        })
    }

    /// Whether `target`, with its links resolved, is on the list, lies in a
    /// listed folder, or is a folder that holds a listed location.
    pub fn touches(&self, target: &Path) -> bool {
        let target = folded(target);
        self.paths
            .iter()
            .any(|path| target.starts_with(path) || path.starts_with(&target))
            || self.prefixes.iter().any(|prefix| {
                target.to_string_lossy().starts_with(prefix.as_str())
                    || Path::new(prefix).starts_with(&target)
            })
    }
}

/// `path` as both sides of a comparison spell it: with its usual name where
/// macOS has two for it, and without the `\\?\` prefix that Windows gives a
/// resolved path. Letter case is ignored on every system: macOS and Windows
/// find the same file under any case, and elsewhere an extra match only keeps
/// a question.
fn folded(path: &Path) -> PathBuf {
    let path = aft_base::path_aliases::fold(path.to_path_buf());
    #[cfg(windows)]
    let path = crate::windows_path::normalize_windows_path(&path);
    PathBuf::from(path.to_string_lossy().to_lowercase())
}

#[cfg(all(test, any(unix, windows)))]
mod credential_list_tests {
    use super::*;

    /// Fails, rather than skipping the case unseen, on a Windows host that
    /// can't create links (they need Developer Mode or an administrator).
    fn link(target: PathBuf, link: PathBuf) {
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, link).unwrap();
        #[cfg(windows)]
        std::os::windows::fs::symlink_file(target, link).unwrap();
    }

    #[test]
    fn a_target_matches_the_sandbox_credential_list_through_links_and_folders() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().canonicalize().unwrap().join("home");
        std::fs::create_dir_all(home.join("dotfiles")).unwrap();
        std::fs::create_dir_all(home.join(".cargo")).unwrap();
        for name in ["netrc", "cargo-token"] {
            std::fs::write(home.join("dotfiles").join(name), "fixture").unwrap();
        }
        link(home.join("dotfiles/netrc"), home.join(".netrc"));
        link(
            home.join("dotfiles/cargo-token"),
            home.join(".cargo/credentials.toml"),
        );
        let custom = home.join("custom-gh");
        let list = CredentialList::with_environment(&home, None, &[], |key| {
            (key == "GH_CONFIG_DIR").then(|| custom.clone().into_os_string())
        })
        .unwrap();
        for name in [
            ".config/gh/hosts.yml",
            ".Config/GH/hosts.yml",
            ".config",
            ".netrc",
            "dotfiles/netrc",
            "dotfiles",
            ".npmrc",
            ".docker/config.json",
            ".docker",
            ".kube/config",
            ".git-credentials",
            ".cargo/credentials",
            ".cargo/credentials.toml",
            ".cargo/credentials.toml.new",
            ".cargo",
            "dotfiles/cargo-token",
            "custom-gh/hosts.yml",
            "",
        ] {
            assert!(list.touches(&home.join(name)), "{name}");
            // Callers on Windows may leave out the prefix of a resolved path.
            #[cfg(windows)]
            assert!(
                list.touches(&crate::windows_path::normalize_windows_path(
                    &home.join(name)
                )),
                "{name}"
            );
        }
        assert_eq!(list.touches(&home.join("_netrc")), cfg!(windows));
        #[cfg(target_os = "macos")]
        for name in [".npmrc", ".config/gh/new", "dotfiles/netrc"] {
            let below = home.strip_prefix("/").unwrap().join(name);
            let through = Path::new("/System/Volumes/Data").join(below);
            assert!(list.touches(&through), "{}", through.display());
        }
        for name in [
            "notes",
            "notes/copy",
            "dotfiles/vimrc",
            ".config/nvim",
            ".cargo/config.toml",
            ".docker/config.json.d",
            ".netrc-notes",
        ] {
            assert!(!list.touches(&home.join(name)), "{name}");
        }
    }
}

pub(super) fn relaxed_credential_paths(
    home: &Path,
    roots: &[PathBuf],
    getenv: impl Fn(&str) -> Option<OsString>,
) -> Result<(Vec<PathBuf>, Vec<PathBuf>), String> {
    let errors = std::cell::RefCell::new(Vec::new());
    let paths = credential_paths_with_resolver(home, roots, getenv, |key, path| {
        match crate::sandbox_profile::resolve_env_deny_paths(path, key) {
            Ok(paths) => paths,
            Err(error) => {
                errors.borrow_mut().push(error.to_string());
                Vec::new()
            }
        }
    });
    let errors = errors.into_inner();
    if errors.is_empty() {
        Ok(paths)
    } else {
        Err(format!(
            "cannot resolve mandatory credential floor: {}",
            errors.join("; ")
        ))
    }
}

fn credential_paths_with_resolver(
    home: &Path,
    roots: &[PathBuf],
    getenv: impl Fn(&str) -> Option<OsString>,
    resolve_path: impl Fn(&str, PathBuf) -> Vec<PathBuf>,
) -> (Vec<PathBuf>, Vec<PathBuf>) {
    // Relative tool settings are resolved from the shell's checkout, not the
    // daemon's working directory. Keep the default denies as well as overrides.
    let resolve = |key: &str, value: OsString, suffix: &str| {
        let path = PathBuf::from(value);
        let paths = if path.is_absolute() {
            vec![path]
        } else {
            roots.iter().map(|root| root.join(&path)).collect()
        };
        paths
            .into_iter()
            .flat_map(|path| {
                let path = if suffix.is_empty() {
                    path
                } else {
                    path.join(suffix)
                };
                resolve_path(key, path)
            })
            .collect::<Vec<_>>()
    };
    let paths = |key: &str, suffix: &str| {
        getenv(key)
            .filter(|value| !value.is_empty())
            .map(|value| resolve(key, value, suffix))
            .unwrap_or_default()
    };
    let mut cargo_homes = vec![home.join(".cargo")];
    cargo_homes.extend(paths("CARGO_HOME", ""));
    let mut denies = vec![home.join(".kube/config")];
    for &(key, location) in CREDENTIAL_LOCATION_ENV_VARS {
        match location {
            CredentialLocation::Path => denies.extend(paths(key, "")),
            CredentialLocation::Inside(entries) => {
                for suffix in entries {
                    denies.extend(paths(key, suffix));
                }
            }
            CredentialLocation::PathList => {
                if let Some(value) = getenv(key) {
                    for path in
                        std::env::split_paths(&value).filter(|path| !path.as_os_str().is_empty())
                    {
                        denies.extend(resolve(key, path.into_os_string(), ""));
                    }
                }
            }
        }
    }
    // RUSTUP_HOME holds toolchains and settings, not a credential store. Denying
    // it would disable the compiler without protecting authentication material.
    (denies, cargo_homes)
}
