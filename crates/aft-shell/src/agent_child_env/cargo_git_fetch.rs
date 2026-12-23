//! Lets sandboxed Cargo fetch Git dependencies over HTTPS on macOS.
//!
//! Cargo's built-in Git uses Apple's Secure Transport, which asks `securityd`
//! for part of every TLS handshake. AFT's macOS sandbox refuses that service at
//! every level because it also hands out keychain items, so the built-in Git
//! fails each HTTPS fetch with "unexpected return value from ssl handshake
//! -9808". The `git` command does its own TLS and works in the sandbox, so
//! Cargo is told to use it. Cargo 1.101 and later already do that by themselves
//! when `git` is installed.
//!
//! Any `http.*` setting would also avoid Apple's TLS, by moving the built-in Git
//! to Cargo's own curl. That transport can't log in to a private repository.

use crate::sandbox_spawn::{ChildEnvironment, SpawnPlan};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

const GIT_FETCH_WITH_CLI: &str = "CARGO_NET_GIT_FETCH_WITH_CLI";
/// A Cargo configuration file larger than this is not read.
const MAX_CONFIG_BYTES: u64 = 1024 * 1024;
/// Configuration files can include each other; stop following them here.
const MAX_INCLUDE_DEPTH: usize = 8;

/// Make Cargo use the `git` command in a sandboxed macOS launch, unless the
/// user chose a Git client themselves. Other launches are left alone.
pub(crate) fn use_git_command(
    plan: &SpawnPlan,
    workdir: &Path,
    environment: &mut ChildEnvironment,
) {
    if cfg!(target_os = "macos") && plan.is_native_launcher() {
        apply(environment, std::env::var_os(GIT_FETCH_WITH_CLI), workdir);
    }
}

/// Take the setting back out of a remote job's environment, which is built from
/// the environment prepared for running the same command on this Mac. A value
/// the request itself named stays.
pub(crate) fn without_added_value(
    mut environment: ChildEnvironment,
    request: &std::collections::HashMap<String, String>,
) -> ChildEnvironment {
    if !request.contains_key(GIT_FETCH_WITH_CLI) {
        environment.remove(OsStr::new(GIT_FETCH_WITH_CLI));
    }
    environment
}

/// `daemon_value` is the variable in AFT's own environment. A sandboxed child
/// doesn't inherit that environment, so the user's choice is passed on here.
fn apply(environment: &mut ChildEnvironment, daemon_value: Option<OsString>, workdir: &Path) {
    let name = OsStr::new(GIT_FETCH_WITH_CLI);
    if environment.contains_key(name) {
        return;
    }
    if let Some(value) = daemon_value {
        environment.insert(name.into(), value);
        return;
    }
    // Cargo prefers this variable to its configuration files, so setting it
    // would silently replace a choice made in one of them.
    if !configured_in_files(environment, workdir) {
        environment.insert(name.into(), "true".into());
    }
}

/// Whether a configuration file that Cargo reads in `workdir` chooses the Git
/// client: `.cargo/config.toml` in it or a parent folder, or Cargo's home.
fn configured_in_files(environment: &ChildEnvironment, workdir: &Path) -> bool {
    let workdir = workdir
        .canonicalize()
        .unwrap_or_else(|_| workdir.to_path_buf());
    let value = |name: &str| {
        environment
            .get(OsStr::new(name))
            .filter(|value| !value.is_empty())
    };
    let cargo_home = value("CARGO_HOME")
        .map(|home| workdir.join(home))
        .or_else(|| value("HOME").map(|home| Path::new(home).join(".cargo")));
    workdir
        .ancestors()
        .map(|folder| folder.join(".cargo"))
        .chain(cargo_home)
        // `config` without an extension is Cargo's older name for the file.
        .flat_map(|folder| [folder.join("config.toml"), folder.join("config")])
        .any(|file| may_choose_git_client(&file, 0))
}

/// Whether `file`, or a file it includes, sets `net.git-fetch-with-cli`. A file
/// that exists but can't be examined counts as setting it, so that an unknown
/// choice is never replaced.
fn may_choose_git_client(file: &Path, depth: usize) -> bool {
    // Look before opening: a project can put a pipe here, and opening one
    // would block AFT.
    let metadata = match std::fs::metadata(file) {
        Ok(metadata) => metadata,
        Err(error) => {
            return !matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            )
        }
    };
    if metadata.is_dir() {
        return false;
    }
    if !metadata.is_file() || metadata.len() > MAX_CONFIG_BYTES || depth > MAX_INCLUDE_DEPTH {
        return true;
    }
    let Some(config) = std::fs::read_to_string(file)
        .ok()
        .and_then(|text| text.parse::<toml::Table>().ok())
    else {
        return true;
    };
    config
        .get("net")
        .and_then(|net| net.get("git-fetch-with-cli"))
        .is_some()
        || included_files(&config, file)
            .iter()
            .any(|included| may_choose_git_client(included, depth + 1))
}

/// The files named by Cargo's `include` key: one path, or a list of paths and
/// `{ path = "..." }` tables, each relative to the including file.
fn included_files(config: &toml::Table, file: &Path) -> Vec<PathBuf> {
    let entries = match config.get("include") {
        Some(toml::Value::Array(entries)) => entries.as_slice(),
        Some(entry) => std::slice::from_ref(entry),
        None => &[],
    };
    let folder = file.parent().unwrap_or(Path::new(""));
    entries
        .iter()
        .filter_map(|entry| entry.as_str().or_else(|| entry.get("path")?.as_str()))
        .map(|path| folder.join(path))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::SandboxMode;
    use crate::sandbox_profile::SandboxProfile;

    struct Project {
        _temp: tempfile::TempDir,
        root: PathBuf,
        workdir: PathBuf,
    }

    impl Project {
        fn new() -> Self {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().canonicalize().unwrap();
            let workdir = root.join("project/crate");
            std::fs::create_dir_all(&workdir).unwrap();
            Self {
                _temp: temp,
                root,
                workdir,
            }
        }

        fn write(&self, file: &str, text: &str) {
            let file = self.root.join(file);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, text).unwrap();
        }

        fn environment(&self, extra: &[(&str, &str)]) -> ChildEnvironment {
            let mut environment =
                ChildEnvironment::from([("HOME".into(), self.root.join("home").into_os_string())]);
            environment.extend(
                extra
                    .iter()
                    .map(|(name, value)| (name.into(), value.into())),
            );
            environment
        }

        /// The value a launch gets for the given environment.
        fn chosen(&self, extra: &[(&str, &str)], daemon: Option<&str>) -> Option<OsString> {
            let mut environment = self.environment(extra);
            apply(&mut environment, daemon.map(Into::into), &self.workdir);
            environment.remove(OsStr::new(GIT_FETCH_WITH_CLI))
        }
    }

    #[test]
    fn cargo_uses_the_git_command_when_nobody_chose_a_client() {
        let project = Project::new();
        assert_eq!(project.chosen(&[], None), Some("true".into()));
        // Unrelated configuration is no choice.
        project.write("project/.cargo/config.toml", "[net]\nretry = 5\n");
        project.write("home/.cargo/config.toml", "[build]\njobs = 2\n");
        assert_eq!(project.chosen(&[], None), Some("true".into()));
    }

    #[test]
    fn a_value_in_the_environment_is_kept() {
        let project = Project::new();
        assert_eq!(
            project.chosen(&[(GIT_FETCH_WITH_CLI, "false")], Some("true")),
            Some("false".into())
        );
        assert_eq!(project.chosen(&[], Some("false")), Some("false".into()));
    }

    #[test]
    fn a_choice_in_any_cargo_configuration_file_is_kept() {
        for (file, text) in [
            (
                "project/crate/.cargo/config.toml",
                "net.git-fetch-with-cli = false",
            ),
            (
                "project/.cargo/config.toml",
                "[net]\ngit-fetch-with-cli = false",
            ),
            ("project/.cargo/config", "[net]\ngit-fetch-with-cli = true"),
            (
                "home/.cargo/config.toml",
                "[net]\ngit-fetch-with-cli = false",
            ),
        ] {
            let project = Project::new();
            project.write(file, text);
            assert_eq!(project.chosen(&[], None), None, "{file}");
        }
    }

    #[test]
    fn a_choice_in_a_custom_cargo_home_is_kept() {
        let project = Project::new();
        project.write("toolchain/config.toml", "net.git-fetch-with-cli = false");
        let home = project.root.join("toolchain");
        assert_eq!(
            project.chosen(&[("CARGO_HOME", home.to_str().unwrap())], None),
            None
        );
        // Cargo doesn't read the default home when another one is set.
        project.write("home/.cargo/config.toml", "net.git-fetch-with-cli = false");
        let empty = project.root.join("empty");
        assert_eq!(
            project.chosen(&[("CARGO_HOME", empty.to_str().unwrap())], None),
            Some("true".into())
        );
    }

    #[test]
    fn a_choice_in_an_included_file_is_kept() {
        for include in [
            "include = \"net.toml\"",
            "include = [\"net.toml\"]",
            "include = [{ path = \"net.toml\", optional = true }]",
        ] {
            let project = Project::new();
            project.write("home/.cargo/config.toml", include);
            assert_eq!(
                project.chosen(&[], None),
                Some("true".into()),
                "a missing include is no choice: {include}"
            );
            project.write("home/.cargo/net.toml", "net.git-fetch-with-cli = false");
            assert_eq!(project.chosen(&[], None), None, "{include}");
        }
    }

    #[test]
    fn a_configuration_that_cannot_be_examined_is_not_overridden() {
        let project = Project::new();
        project.write("project/.cargo/config.toml", "[net\n");
        assert_eq!(project.chosen(&[], None), None);

        // Reading a pipe would block until something writes to it.
        let project = Project::new();
        let pipe = project.workdir.join(".cargo/config.toml");
        std::fs::create_dir_all(pipe.parent().unwrap()).unwrap();
        let name = std::ffi::CString::new(pipe.to_str().unwrap()).unwrap();
        // SAFETY: `name` is a live, NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        assert_eq!(project.chosen(&[], None), None);

        // Files that include each other end the search instead of looping.
        let project = Project::new();
        project.write("home/.cargo/config.toml", "include = \"config.toml\"");
        assert_eq!(project.chosen(&[], None), None);
    }

    #[test]
    fn a_remote_job_gets_only_a_requested_value() {
        let project = Project::new();
        let request = std::collections::HashMap::from([(
            GIT_FETCH_WITH_CLI.to_string(),
            "false".to_string(),
        )]);
        let environment = project.environment(&[(GIT_FETCH_WITH_CLI, "false")]);
        let environment = without_added_value(environment, &request);
        assert!(environment.contains_key(OsStr::new(GIT_FETCH_WITH_CLI)));
        let environment = without_added_value(environment, &std::collections::HashMap::new());
        assert!(!environment.contains_key(OsStr::new(GIT_FETCH_WITH_CLI)));
    }

    #[test]
    fn only_a_sandboxed_macos_launch_gets_the_setting() {
        let project = Project::new();
        let launch = |plan: &SpawnPlan| {
            let mut environment = project.environment(&[]);
            use_git_command(plan, &project.workdir, &mut environment);
            environment.contains_key(OsStr::new(GIT_FETCH_WITH_CLI))
        };
        assert!(!launch(&SpawnPlan::Unsandboxed));
        for (mode, worker) in [
            (SandboxMode::Credentials, false),
            (SandboxMode::Standard, false),
            (SandboxMode::Standard, true),
            (SandboxMode::Strict, false),
            (SandboxMode::Strict, true),
        ] {
            let mut profile = SandboxProfile::build(
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                project.root.clone(),
            )
            .unwrap();
            profile.mode = mode;
            profile.worker_jail = worker;
            let plan = SpawnPlan::Launcher {
                profile,
                launcher_path: std::env::current_exe().unwrap(),
                task_launcher: None,
                test_trust_anchor: None,
            };
            assert_eq!(
                launch(&plan),
                cfg!(target_os = "macos"),
                "{mode:?} worker={worker}"
            );
        }
    }
}
