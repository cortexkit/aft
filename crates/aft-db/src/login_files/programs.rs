//! The login files of single programs, to find out whether the sandbox closed
//! a login or there is none. Only the files' existence is looked at; none of
//! them is opened.

use super::*;
use serde::{Deserialize, Serialize};

/// A program that keeps the person's login in a place that the sandbox closes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LoginProgram {
    Gh,
    Git,
    Npm,
    Cargo,
    Docker,
}

impl LoginProgram {
    /// The program's command name.
    pub fn name(self) -> &'static str {
        match self {
            Self::Gh => "gh",
            Self::Git => "git",
            Self::Npm => "npm",
            Self::Cargo => "cargo",
            Self::Docker => "docker",
        }
    }

    /// Whether the person may be logged in with this program on this computer,
    /// in a place where `closed` holds.
    /// On macOS `gh`, Git and Docker keep logins in the keychain, which AFT
    /// doesn't look into, so there the answer for them is always yes.
    ///
    /// `home` is the home folder of the commands that AFT starts, and `roots`
    /// are the folders that relative settings start from.
    pub fn may_have_login(
        self,
        home: &Path,
        roots: &[PathBuf],
        getenv: impl Fn(&str) -> Option<OsString>,
        closed: impl Fn(&Path) -> bool,
    ) -> bool {
        let in_keychain =
            cfg!(target_os = "macos") && matches!(self, Self::Gh | Self::Git | Self::Docker);
        in_keychain
            || self
                .login_files(home, roots, &getenv)
                .iter()
                .any(|file| file.is_file() && closed(file))
    }

    /// Every file on the closed list that can hold this program's login.
    fn login_files(
        self,
        home: &Path,
        roots: &[PathBuf],
        getenv: &impl Fn(&str) -> Option<OsString>,
    ) -> Vec<PathBuf> {
        let configured = std::cell::RefCell::new(Vec::new());
        let (_, cargo_homes) = credential_paths_with_resolver(home, roots, getenv, |key, path| {
            configured.borrow_mut().push((key.to_owned(), path.clone()));
            vec![path]
        });
        let configured = configured.into_inner();
        let named = |setting: &str, end: &str| {
            configured
                .iter()
                .filter(|(key, path)| key == setting && path.ends_with(end))
                .map(|(_, path)| path.clone())
                .collect::<Vec<_>>()
        };
        let gh = || {
            let mut folders = vec![home.join(".config/gh")];
            folders.extend(named("GH_CONFIG_DIR", ""));
            folders.extend(named("XDG_CONFIG_HOME", "gh"));
            #[cfg(windows)]
            folders.extend(getenv("APPDATA").map(|path| PathBuf::from(path).join("GitHub CLI")));
            folders
                .into_iter()
                .map(|folder| folder.join("hosts.yml"))
                .collect::<Vec<_>>()
        };
        match self {
            Self::Gh => gh(),
            Self::Git => {
                let mut files = [".git-credentials", ".config/git/credentials", ".netrc"]
                    .map(|name| home.join(name))
                    .to_vec();
                #[cfg(windows)]
                files.push(home.join("_netrc"));
                files.extend(named("XDG_CONFIG_HOME", "git/credentials"));
                // `gh auth login` makes `gh` the helper that Git asks.
                files.extend(gh());
                files
            }
            Self::Npm => vec![home.join(".npmrc")],
            Self::Cargo => cargo_homes
                .iter()
                .flat_map(|folder| {
                    ["credentials.toml", "credentials"].map(|name| folder.join(name))
                })
                .collect(),
            Self::Docker => {
                let mut files = vec![home.join(".docker/config.json")];
                files.extend(named("DOCKER_CONFIG", ""));
                files
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [LoginProgram; 5] = [
        LoginProgram::Gh,
        LoginProgram::Git,
        LoginProgram::Npm,
        LoginProgram::Cargo,
        LoginProgram::Docker,
    ];

    /// AFT may blame its sandbox only for a file that the sandbox closes.
    #[test]
    fn every_login_file_is_on_the_closed_list() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let roots = [dir.path().join("project")];
        let getenv = |key: &str| match key {
            "GH_CONFIG_DIR" => Some(dir.path().join("gh-here").into_os_string()),
            "XDG_CONFIG_HOME" => Some(dir.path().join("xdg").into_os_string()),
            "CARGO_HOME" => Some(dir.path().join("cargo").into_os_string()),
            "APPDATA" => Some(dir.path().join("appdata").into_os_string()),
            "DOCKER_CONFIG" => Some("docker".into()),
            _ => None,
        };
        let mut resolved = PolicyPaths::default();
        let floor = LoginFloor::with_environment(&home, None, &roots, None, &mut resolved, getenv);
        for (program, count) in ALL.into_iter().zip([3, 7, 1, 4, 2]) {
            let files = program.login_files(&home, &roots, &getenv);
            let on_windows = usize::from(cfg!(windows));
            let extra = match program {
                LoginProgram::Gh => on_windows,
                LoginProgram::Git => 2 * on_windows,
                _ => 0,
            };
            assert_eq!(files.len(), count + extra, "{program:?}: {files:?}");
            for file in files {
                assert!(
                    floor.holding(&resolved.resolve(&file)).is_some(),
                    "{program:?}: {} is open",
                    file.display()
                );
            }
        }
    }

    #[test]
    fn a_login_can_exist_only_where_its_file_is_except_in_the_macos_keychain() {
        for (program, file) in [
            (LoginProgram::Gh, ".config/gh/hosts.yml"),
            (LoginProgram::Git, ".git-credentials"),
            (LoginProgram::Git, ".config/gh/hosts.yml"),
            (LoginProgram::Npm, ".npmrc"),
            (LoginProgram::Cargo, ".cargo/credentials.toml"),
            (LoginProgram::Cargo, ".cargo/credentials"),
            (LoginProgram::Docker, ".docker/config.json"),
        ] {
            let home = tempfile::tempdir().unwrap();
            let path = home.path().join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let keychain = cfg!(target_os = "macos")
                && !matches!(program, LoginProgram::Npm | LoginProgram::Cargo);
            let may = || program.may_have_login(home.path(), &[], |_| None, |_| true);
            assert_eq!(may(), keychain, "{file}: not there yet");
            std::fs::write(&path, "").unwrap();
            assert!(may(), "{file}");
            assert_eq!(
                program.may_have_login(home.path(), &[], |_| None, |closed| closed != path),
                keychain,
                "{file}: open to the command"
            );
        }
    }
}
