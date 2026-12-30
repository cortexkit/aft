//! The files and folders that hold a person's logins: one list for every rule
//! that closes them.
//!
//! - A sandboxed command can't open them at any level except `off`.
//! - AFT's file tools always refuse them ([`LoginFloor`]).
//! - The approval card for a command outside the sandbox doesn't stand in for a
//!   question about one of them ([`CredentialList`]).
//!
//! Only the person's own files count: those in the home folder and at the
//! places that the tools' environment settings name
//! ([`CREDENTIAL_LOCATION_ENV_VARS`]). A project's own `.npmrc` isn't one.
//! Where a tool keeps its login in one file among others, only that file is
//! listed, so the rest of `~/.docker`, `~/.kube` and `~/.cargo` stays open.
//! CortexKit's own vault is on the list with its folder and its key file.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

mod places;
mod program_places;
mod programs;
mod vault;

pub use places::CredentialPlaces;
#[cfg(unix)]
pub use program_places::program_service_groups;
pub use program_places::{program_login_paths, program_login_place_paths};
pub use programs::LoginProgram;

use crate::policy_path::{contains_resolved, PolicyPaths};
use aft_base::bash_env::{CredentialLocation, CREDENTIAL_LOCATION_ENV_VARS};

/// The logins below the home folder that even a command outside the sandbox
/// may not name.
const LOGINS_CLOSED_TO_ESCAPES: [&str; 5] = [".ssh", ".aws", ".gnupg", ".config/gcloud", ".azure"];

/// Every place that even a command outside the sandbox may not name: the
/// logins above, and the vault with its key file.
pub fn closed_to_escapes(
    home: &Path,
    getenv: impl Fn(&str) -> Option<OsString>,
) -> impl Iterator<Item = PathBuf> {
    LOGINS_CLOSED_TO_ESCAPES
        .into_iter()
        .map(|path| home.join(path))
        .chain(vault::locations(home, &getenv))
        .collect::<Vec<_>>()
        .into_iter()
}

/// The other logins below the home folder. The person can still approve one
/// command outside the sandbox that opens them.
const OTHER_LOGINS: [&str; 9] = [
    "Library/Keychains",
    ".config/gh",
    ".netrc",
    ".docker/config.json",
    ".kube/config",
    ".npmrc",
    ".pypirc",
    ".git-credentials",
    ".config/git/credentials",
];

/// Every listed login below `home`, except Cargo's, which are matched by the
/// start of their name.
fn home_logins(home: &Path, getenv: &impl Fn(&str) -> Option<OsString>) -> Vec<PathBuf> {
    let logins =
        closed_to_escapes(home, getenv).chain(OTHER_LOGINS.into_iter().map(|path| home.join(path)));
    #[cfg(not(windows))]
    {
        logins.collect()
    }
    #[cfg(windows)]
    {
        // curl and Git's HTTP transport read this name on Windows.
        let mut logins: Vec<_> = logins.chain([home.join("_netrc")]).collect();
        if let Some(appdata) = getenv("APPDATA")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
        {
            logins.extend(["GitHub CLI", "gnupg", "gcloud"].map(|path| appdata.join(path)));
        }
        logins
    }
}

/// The socket of the person's SSH agent, as AFT's own environment names it.
#[cfg(unix)]
pub fn operator_ssh_agent() -> Option<PathBuf> {
    std::env::var_os("SSH_AUTH_SOCK")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

pub fn credential_floor_paths(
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
        for login in home_logins(&home, &getenv) {
            // The settings can name the vault's key file through a link.
            denies.extend(
                crate::sandbox_profile::resolve_env_deny_paths(login, "login")
                    .map_err(|error| error.to_string())?,
            );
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

/// The path prefixes of the credential files in each Cargo home, and the
/// credential files there now with the files they link to.
pub fn cargo_credential_denies(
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

/// The listed logins as the file tools compare them with a resolved path.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LoginFloor {
    paths: Vec<PathBuf>,
    vault: Vec<PathBuf>,
    /// Each Cargo home's `credentials`: a name that only starts like this is
    /// closed too, such as `credentials.toml.new`.
    cargo: Vec<PathBuf>,
    /// The SSH agent's socket. It isn't a file with contents, so it's kept out
    /// of the search for hard links.
    agent: Vec<PathBuf>,
}

impl LoginFloor {
    /// Read the list for `home`, the account's own home and the operator's
    /// environment settings. `roots` are the folders that relative settings
    /// start from.
    pub fn load(
        home: &Path,
        roots: &[PathBuf],
        resolved: &mut PolicyPaths,
        user_env: &std::collections::BTreeMap<String, String>,
    ) -> Self {
        #[cfg(any(unix, windows))]
        let account = crate::production_storage::account_home().ok();
        #[cfg(not(any(unix, windows)))]
        let account = None;
        #[cfg(unix)]
        let agent = operator_ssh_agent();
        #[cfg(not(unix))]
        let agent = None;
        let mut floor =
            Self::with_environment(home, account.as_deref(), roots, agent, resolved, |key| {
                std::env::var_os(key)
            });
        let user_home = user_env
            .get("HOME")
            .map(Path::new)
            .filter(|path| path.is_absolute());
        let homes = [Some(home), account.as_deref(), user_home]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>();
        for path in program_login_paths(&homes, roots, |key| user_env.get(key).map(OsString::from))
        {
            floor.paths.push(resolved.resolve(&path));
            floor.paths.extend(resolved.entry(&path));
        }
        floor.paths.sort_unstable();
        floor.paths.dedup();
        floor
    }

    fn with_environment(
        home: &Path,
        account: Option<&Path>,
        roots: &[PathBuf],
        agent: Option<PathBuf>,
        resolved: &mut PolicyPaths,
        getenv: impl Fn(&str) -> Option<OsString>,
    ) -> Self {
        let mut logins = BTreeSet::new();
        let mut vaults = BTreeSet::new();
        let mut cargo_homes = BTreeSet::new();
        let homes = [Some(home), account]
            .into_iter()
            .flatten()
            .collect::<BTreeSet<_>>();
        for home in homes {
            if !home.is_absolute() {
                continue;
            }
            logins.extend(home_logins(home, &getenv));
            logins.extend(program_login_paths(&[home], roots, &getenv));
            vaults.extend(vault::locations(home, &getenv));
            // `resolved` below resolves the links, and falls back to the
            // written path where the sandbox would refuse to start.
            let (overrides, cargo) =
                credential_paths_with_resolver(home, roots, &getenv, |_, path| vec![path]);
            logins.extend(overrides);
            cargo_homes.extend(cargo);
        }
        for cargo in &cargo_homes {
            logins.extend(["credentials", "credentials.toml"].map(|name| cargo.join(name)));
        }
        let agent = agent.into_iter().flat_map(|socket| {
            if socket.is_absolute() {
                vec![socket]
            } else {
                roots.iter().map(|root| root.join(&socket)).collect()
            }
        });
        // A login that is a link is closed under its own name and at the file
        // it leads to.
        let mut names = |path: PathBuf| {
            let mut names = vec![resolved.resolve(&path)];
            names.extend(resolved.entry(&path));
            names
        };
        let sorted = |paths: BTreeSet<PathBuf>| paths.into_iter().collect();
        let paths = sorted(logins.into_iter().flat_map(&mut names).collect());
        let agent = sorted(agent.flat_map(&mut names).collect());
        let vault = sorted(vaults.into_iter().flat_map(&mut names).collect());
        Self {
            paths,
            vault,
            agent,
            cargo: sorted(
                cargo_homes
                    .iter()
                    .map(|cargo| resolved.resolve(cargo).join("credentials"))
                    .collect(),
            ),
        }
    }

    /// The listed logins whose files can have a second name elsewhere.
    pub(crate) fn files(&self) -> impl Iterator<Item = PathBuf> + '_ {
        self.paths.iter().cloned()
    }

    /// The login that `path`, with its links resolved, is or lies in.
    pub(crate) fn holding(&self, path: &Path) -> Option<&Path> {
        self.paths
            .iter()
            .chain(&self.agent)
            .find(|login| contains_resolved(path, login))
            .or_else(|| self.cargo.iter().find(|prefix| starts_like(path, prefix)))
            .map(PathBuf::as_path)
    }

    /// The login wording does not describe the vault, even when its key file
    /// is outside CortexKit's directories.
    pub(crate) fn is_personal_login(&self, path: &Path) -> bool {
        self.holding(path).is_some()
            && !self
                .vault
                .iter()
                .any(|vault| contains_resolved(path, vault))
    }

    /// A login at or below `folder`, with its links resolved.
    pub(crate) fn below(&self, folder: &Path) -> Option<&Path> {
        self.paths
            .iter()
            .chain(&self.agent)
            .chain(&self.cargo)
            .find(|login| contains_resolved(login, folder))
            .map(PathBuf::as_path)
    }
}

/// Whether `path` is, or lies in, an entry whose name starts with the last
/// component of `prefix`, in the same folder.
fn starts_like(path: &Path, prefix: &Path) -> bool {
    let (Some(folder), Some(start)) = (prefix.parent(), prefix.file_name()) else {
        return false;
    };
    contains_resolved(path, folder)
        && matches!(
            path.components().nth(folder.components().count()),
            Some(Component::Normal(name)) if name
                .to_string_lossy()
                .to_lowercase()
                .starts_with(&*start.to_string_lossy())
        )
}

/// The credential files and folders that every sandbox level protects, for
/// callers that compare a command's targets with them.
pub struct CredentialList {
    paths: Vec<PathBuf>,
    prefixes: Vec<String>,
}

impl CredentialList {
    /// Read the list for `home`, the account's own home and the credential
    /// settings in the environment. `roots` are the folders that relative
    /// settings start from. Fails when any location can't be resolved.
    pub fn load(home: &Path, roots: &[PathBuf]) -> Result<Self, String> {
        let account =
            crate::production_storage::account_home().map_err(|error| error.to_string())?;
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

    /// Whether `target`, with its links resolved, is on the list or lies in a
    /// listed folder.
    pub fn holds(&self, target: &Path) -> bool {
        let target = folded(target);
        self.paths.iter().any(|path| target.starts_with(path))
            || self
                .prefixes
                .iter()
                .any(|prefix| target.to_string_lossy().starts_with(prefix.as_str()))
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

pub fn relaxed_credential_paths(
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
    let mut denies = Vec::new();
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

#[cfg(test)]
mod login_floor_tests {
    use super::*;
    use crate::access_policy::{
        AccessDecision, AccessDenial, AccessGrant, AccessOperation, AccessPolicy, ApprovalMode,
        GrantKind,
    };
    use crate::config::Config;
    use crate::policy_path::policy_path;

    /// The file tools and the sandbox read the same list, so a login that one
    /// closes can't be missing from the other.
    #[test]
    fn the_file_tools_close_every_path_that_the_sandbox_closes() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let (home, account, root) = (
            base.join("home"),
            base.join("account"),
            base.join("project"),
        );
        let getenv = |key: &str| match key {
            "GH_CONFIG_DIR" => Some(base.join("gh").into_os_string()),
            "XDG_CONFIG_HOME" => Some(base.join("xdg").into_os_string()),
            "DOCKER_CONFIG" => Some("docker".into()),
            "KUBECONFIG" => {
                Some(std::env::join_paths([base.join("kube-a"), PathBuf::from("kube-b")]).unwrap())
            }
            "CARGO_HOME" => Some(base.join("cargo").into_os_string()),
            "GNUPGHOME" => Some(base.join("gnupg").into_os_string()),
            _ => None,
        };
        let roots = [root.clone()];
        let floor = LoginFloor::with_environment(
            &home,
            Some(&account),
            &roots,
            Some(base.join("agent.sock")),
            &mut PolicyPaths::default(),
            getenv,
        );
        let (denies, cargo_homes) =
            credential_floor_paths(&home, Some(&account), &roots, getenv).unwrap();
        assert!(denies.len() > 30, "{denies:?}");
        for login in denies {
            assert!(floor.holding(&policy_path(&login)).is_some(), "{login:?}");
        }
        assert_eq!(cargo_homes.len(), 3);
        for cargo in cargo_homes {
            let cargo = policy_path(&cargo);
            for name in ["credentials", "credentials.toml", "Credentials.toml.new"] {
                assert!(floor.holding(&cargo.join(name)).is_some(), "{name}");
            }
            assert!(floor.holding(&cargo.join("config.toml")).is_none());
            assert!(floor.below(&cargo).is_some());
        }
        let base = policy_path(&base);
        let root = policy_path(&root);
        assert!(floor.holding(&base.join("agent.sock")).is_some());
        assert!(floor.files().all(|path| !path.ends_with("agent.sock")));
        for closed in ["docker/config.json", "kube-b"] {
            assert!(floor.holding(&root.join(closed)).is_some(), "{closed}");
        }
        for open in [".npmrc", ".netrc", ".docker/config.json", "docker/other"] {
            assert!(floor.holding(&root.join(open)).is_none(), "{open}");
        }
    }

    /// With the vault's store and its key, every saved key is open. So nothing
    /// opens them: no file tool, no sandboxed command, and no card for a
    /// command outside the sandbox.
    #[test]
    fn the_vault_and_its_key_file_are_closed_everywhere() {
        let dir = tempfile::tempdir().unwrap();
        let base = policy_path(dir.path());
        let home = base.join("home");
        let settings = home.join(".config/cortexkit/subc.jsonc");
        std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
        let key = home.join("keys/vault.key");
        std::fs::create_dir_all(key.parent().unwrap()).unwrap();
        std::fs::write(&key, "key").unwrap();
        std::fs::write(
            &settings,
            serde_json::json!({"modules":{"claustrum":{"env":{"CK_MASTER_KEY_PATH":key}}}})
                .to_string(),
        )
        .unwrap();
        let store = home.join(".local/share/cortexkit/claustrum/store.db");
        std::fs::create_dir_all(store.parent().unwrap()).unwrap();
        std::fs::write(&store, "store").unwrap();

        let (denies, _) = credential_floor_paths(&home, None, &[], |_| None).unwrap();
        let mut policy = AccessPolicy::from_config(
            &Config {
                project_root: Some(home.join("keys")),
                ..Config::default()
            },
            &home.join(".local/share/cortexkit/aft"),
            vec![home.join("keys")],
            &home,
        );
        policy.outside = AccessDecision::Allow;
        for closed in [&key, &store] {
            assert!(
                denies.iter().any(|deny| closed.starts_with(deny)),
                "{closed:?}"
            );
            assert!(matches!(
                policy.decide(AccessOperation::Read, closed, false),
                AccessDecision::Deny(_)
            ));
            assert!(matches!(
                policy.decide_command_target(AccessOperation::Read, closed),
                AccessDecision::Deny(_)
            ));
            assert_eq!(
                policy.floor_denial_message(AccessOperation::Read, closed, closed, false),
                format!(
                    "path '{}' is denied by the access policy floor",
                    closed.display()
                )
            );
        }
        let beside = home.join("keys/notes.txt");
        std::fs::write(&beside, "open").unwrap();
        assert_eq!(
            policy.decide(AccessOperation::Read, &beside, false),
            AccessDecision::Allow
        );
    }

    #[test]
    fn grants_do_not_open_logins_for_file_tools_and_commands_keep_their_rules() {
        let dir = tempfile::tempdir().unwrap();
        let base = policy_path(dir.path());
        let home = base.join("home");
        let mut policy = AccessPolicy::from_config(
            &Config {
                project_root: Some(base.join("project")),
                ..Config::default()
            },
            &base.join("store"),
            vec![base.join("project")],
            &home,
        );
        let npmrc = home.join(".npmrc");
        let docker = home.join(".docker");
        for (path, kind) in [(&npmrc, GrantKind::File), (&docker, GrantKind::Subtree)] {
            policy.grants.push(AccessGrant {
                path: path.clone(),
                kind,
                operation: AccessOperation::Write,
            });
        }
        let floor = AccessDecision::Deny(AccessDenial::Floor);
        for mode in [ApprovalMode::Ask, ApprovalMode::FullAccess] {
            policy.mode = mode;
            for operation in [AccessOperation::Read, AccessOperation::Write] {
                for login in [npmrc.clone(), docker.join("config.json")] {
                    assert_eq!(policy.decide(operation, &login, false), floor);
                    assert_eq!(policy.decide_resolved(operation, &login, false), floor);
                    // Commands reach it under the sandbox's rules or the
                    // person's approval card.
                    assert_eq!(
                        policy.decide_command_target(operation, &login),
                        AccessDecision::Allow
                    );
                    assert_eq!(
                        policy.decide_capability(operation, GrantKind::File, &login),
                        AccessDecision::Allow
                    );
                }
                assert_eq!(
                    policy.decide(operation, &docker.join("daemon.json"), false),
                    AccessDecision::Allow
                );
                assert_eq!(
                    policy.decide_capability(operation, GrantKind::Subtree, &docker),
                    AccessDecision::Allow
                );
                assert_eq!(
                    policy.decide_command_target(operation, &home.join(".ssh/key")),
                    floor
                );
            }
            assert_eq!(policy.decide_read_by_path(&npmrc), Some(floor.clone()));
            assert_eq!(policy.decide_tree_write(&docker), floor);
            assert_eq!(
                policy.decide_command_tree_write(&docker, &docker),
                AccessDecision::Allow
            );
        }
    }
}
