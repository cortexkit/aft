use super::GH_SHIM_STATE_DIR_ENV;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug)]
pub(super) struct StatePaths {
    pub(super) root: PathBuf,
    pub(super) rung: PathBuf,
    pub(super) bypass_audit: PathBuf,
    pub(super) unexpected_gh_route_advertisers: PathBuf,
    pub(super) seam_state: PathBuf,
    pub(super) last_probe: PathBuf,
    /// Whether the daemon asks. It answers from its memory, because a shell can
    /// change the files.
    pub(super) daemon: bool,
}

impl StatePaths {
    pub(super) fn for_daemon(mut self) -> Self {
        self.daemon = true;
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
            rung: root.join("rung-cache.json"),
            bypass_audit: root.join("operator-bypass.jsonl"),
            unexpected_gh_route_advertisers: root.join("unexpected-gh-route-advertisers.json"),
            seam_state: root.join("seam-state.json"),
            last_probe: root.join("last-probe.json"),
            daemon: false,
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

/// The folder of the shim's own files: an absolute shim override, then XDG
/// state-home, then `$HOME/.local/state` (`%USERPROFILE%` on Windows). Every AFT
/// process of a person must find the same one: a shell that looks elsewhere does
/// not know which repositories have a bot.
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

/// Open a file of the state folder. A shell can put anything there under the
/// name of a file, and opening a named pipe waits for its other end, so only a
/// plain file is opened.
pub(super) fn open_plain(path: &Path, options: &mut fs::OpenOptions) -> io::Result<fs::File> {
    match path.symlink_metadata() {
        Ok(metadata) if metadata.is_file() => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Ok(_) => return Err(io::Error::other("it is no plain file")),
        Err(error) => return Err(error),
    }
    // Something else can take its place in between.
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
    }
    options.open(path)
}

/// Write a file of the state folder, unless something else has its name.
pub(super) fn write_plain(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut options = crate::private_storage::options();
    open_plain(path, options.write(true).create(true).truncate(true))?.write_all(bytes)
}

/// Read a file of the state folder, if it is a plain one.
pub(crate) fn read_plain(path: &Path) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    open_plain(path, fs::OpenOptions::new().read(true))?.read_to_end(&mut bytes)?;
    Ok(bytes)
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
        let _profile = Env::set("USERPROFILE", person.path().to_str());
        let expected = person.path().join(".local/state/cortexkit/aft/gh-shim");
        for home in [None, person.path().to_str()] {
            let _home = Env::set("HOME", home);
            assert_eq!(StatePaths::process_root(), expected, "{home:?}");
        }
    }
}
