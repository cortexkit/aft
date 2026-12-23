use super::{trust_root, GH_SHIM_STATE_DIR_ENV};
use std::ffi::{OsStr, OsString};
use std::path::PathBuf;

#[derive(Clone, Debug)]
pub(super) struct StatePaths {
    pub(super) root: PathBuf,
    pub(super) manifest: PathBuf,
    pub(super) trust_root: PathBuf,
    pub(super) rung: PathBuf,
    pub(super) bypass_audit: PathBuf,
    pub(super) unexpected_gh_route_advertisers: PathBuf,
    pub(super) seam_state: PathBuf,
    pub(super) last_valid_manifest: PathBuf,
    pub(super) version_high_water: PathBuf,
    pub(super) manifests_dir: PathBuf,
    pub(super) last_probe: PathBuf,
    pub(super) daemon_trust: bool,
}

impl StatePaths {
    pub(super) fn for_daemon(mut self) -> Self {
        self.daemon_trust = true;
        self
    }

    pub(super) fn from_process() -> Self {
        Self::from_root(Self::process_root())
    }

    pub(super) fn process_root() -> PathBuf {
        gh_shim_state_dir_from(
            crate::environment::non_empty_os_var(GH_SHIM_STATE_DIR_ENV)
                .or_else(|| super::automatic::state_dir().map(Into::into))
                .as_deref(),
            crate::environment::non_empty_os_var("XDG_STATE_HOME").as_deref(),
            home().as_deref(),
        )
    }

    pub(super) fn from_root(root: PathBuf) -> Self {
        crate::private_storage::tighten_root(&root);
        Self {
            manifest: root.join("gh-routing-manifest.json"),
            trust_root: root.join(trust_root::FILE_NAME),
            rung: root.join("rung-cache.json"),
            bypass_audit: root.join("operator-bypass.jsonl"),
            unexpected_gh_route_advertisers: root.join("unexpected-gh-route-advertisers.json"),
            seam_state: root.join("seam-state.json"),
            last_valid_manifest: root.join("last-valid-manifest.json"),
            version_high_water: root.join("manifest-version-high-water.json"),
            manifests_dir: root.join("manifests"),
            last_probe: root.join("last-probe.json"),
            daemon_trust: false,
            root,
        }
    }
}

/// On Windows only some shells, such as Git Bash, set `HOME`. Without the other
/// name the record of known bots would lie in the temporary folder, and the shim
/// in Git Bash would look for it somewhere else.
fn home() -> Option<OsString> {
    let home = crate::environment::non_empty_os_var("HOME");
    if cfg!(windows) {
        home.or_else(|| crate::environment::non_empty_os_var("USERPROFILE"))
    } else {
        home
    }
}

pub(super) fn default_root() -> PathBuf {
    gh_shim_state_dir_from(
        None,
        crate::environment::non_empty_os_var("XDG_STATE_HOME").as_deref(),
        home().as_deref(),
    )
}

/// Keep the signed manifest and its history in their original state directory:
/// an absolute shim override, then XDG state-home, then `$HOME/.local/state` (`%USERPROFILE%` on Windows).
/// If the shim loses that history, it can mistake a previously governed computer
/// for a new one and pass a bot write through to the operator's login.
pub(super) fn gh_shim_state_dir_from(
    dedicated_override: Option<&OsStr>,
    xdg_state_home: Option<&OsStr>,
    home: Option<&OsStr>,
) -> PathBuf {
    if let Some(path) = dedicated_override
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
    {
        return path;
    }
    xdg_state_home
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| {
            home.filter(|value| !value.is_empty())
                .map(|home| PathBuf::from(home).join(".local/state"))
        })
        .unwrap_or_else(std::env::temp_dir)
        .join("cortexkit")
        .join("aft")
        .join("gh-shim")
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use crate::gh_shim::tests::ScopedTestEnvVar as Env;

    #[test]
    fn every_windows_shell_leads_to_one_state_folder() {
        let _lock = crate::test_env::process_env_lock();
        let person = tempfile::tempdir().unwrap();
        let _unset = [GH_SHIM_STATE_DIR_ENV, "XDG_STATE_HOME"].map(|name| Env::set(name, None));
        let _profile = Env::set("USERPROFILE", Some(person.path().as_os_str()));
        let expected = person.path().join(".local/state/cortexkit/aft/gh-shim");
        for home in [None, Some(person.path().as_os_str())] {
            let _home = Env::set("HOME", home);
            assert_eq!(StatePaths::process_root(), expected, "{home:?}");
            assert_eq!(default_root(), expected, "{home:?}");
        }
    }
}
