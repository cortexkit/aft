//! Resolve a path the user named (a tool's `path` argument, which may start
//! with `~`) to the root a scan of it uses: the Git checkout containing it,
//! or a narrow plain folder when it is in no checkout.

use std::path::{Path, PathBuf};

#[derive(Debug)]
pub enum GitRootResolutionError {
    PathNotFound(PathBuf),
    NotAGitRoot,
    ProtectedScanRoot,
    Other(String),
}

pub enum SearchPath {
    Root(PathBuf),
    ProjectFolder(PathBuf),
    ExternalFolder { path: PathBuf, root: PathBuf },
    File { path: PathBuf, root: PathBuf },
}

impl SearchPath {
    fn into_root(self) -> PathBuf {
        match self {
            Self::Root(root)
            | Self::ProjectFolder(root)
            | Self::ExternalFolder { root, .. }
            | Self::File { root, .. } => root,
        }
    }
}

pub fn resolve_git_root_from_user_path(
    project_root: &Path,
    raw_path: &str,
    scan_root_is_protected: impl Fn(&Path) -> bool,
) -> Result<PathBuf, GitRootResolutionError> {
    resolve_search_path(project_root, raw_path, scan_root_is_protected, false)
        .map(SearchPath::into_root)
}

pub fn resolve_search_path(
    project_root: &Path,
    raw_path: &str,
    scan_root_is_protected: impl Fn(&Path) -> bool,
    narrow_scope: bool,
) -> Result<SearchPath, GitRootResolutionError> {
    let account_home = crate::production_storage::resolve_account_home_dir();
    let environment_home = home_dir();
    resolve_search_path_with_homes(
        project_root,
        raw_path,
        account_home.as_deref(),
        environment_home.as_deref(),
        scan_root_is_protected,
        narrow_scope,
    )
}

#[cfg(test)]
fn resolve_git_root_from_user_path_with_homes(
    project_root: &Path,
    raw_path: &str,
    account_home: Option<&Path>,
    environment_home: Option<&Path>,
    scan_root_is_protected: impl Fn(&Path) -> bool,
) -> Result<PathBuf, GitRootResolutionError> {
    resolve_search_path_with_homes(
        project_root,
        raw_path,
        account_home,
        environment_home,
        scan_root_is_protected,
        false,
    )
    .map(SearchPath::into_root)
}

fn resolve_search_path_with_homes(
    project_root: &Path,
    raw_path: &str,
    account_home: Option<&Path>,
    environment_home: Option<&Path>,
    scan_root_is_protected: impl Fn(&Path) -> bool,
    narrow_scope: bool,
) -> Result<SearchPath, GitRootResolutionError> {
    let expanded = expand_tilde_with_home(raw_path, environment_home);
    let requested = if expanded.is_absolute() {
        expanded
    } else {
        project_root.join(expanded)
    };
    if !requested.exists() {
        return Err(GitRootResolutionError::PathNotFound(requested));
    }

    let existing = nearest_existing_parent(&requested)
        .ok_or_else(|| GitRootResolutionError::PathNotFound(requested.clone()))?;

    // `nearest_existing_parent` returns an `fs::canonicalize` result, which on
    // Windows is a verbatim (`\\?\C:\...`) path. Normalize before comparing the
    // requested directory with the configured root so aliases such as `.` and
    // symlinks remain local without requiring the workspace itself to be Git.
    let existing = crate::path_identity::canonicalize_normalized(&existing);
    let normalized_root = crate::path_identity::canonicalize_normalized(project_root);
    if existing == normalized_root {
        return Ok(SearchPath::Root(project_root.to_path_buf()));
    }

    let local = existing.starts_with(&normalized_root);
    let is_file = existing.is_file();
    let project_folder = narrow_scope && local && existing.is_dir();
    let git_base = if is_file {
        existing.parent().unwrap_or(&existing).to_path_buf()
    } else {
        existing.clone()
    };
    match git_toplevel_impl(&git_base, true) {
        Ok(Some(root)) => {
            let root = std::fs::canonicalize(&root).unwrap_or(root);
            let normalized_git_root = crate::path_identity::normalize_path(&root);
            // A nested Git checkout is still a different project. A workspace
            // configured within a larger checkout still owns its subfolders.
            let local_checkout = local && normalized_root.starts_with(&normalized_git_root);
            if narrow_scope && is_file {
                Ok(SearchPath::File {
                    path: existing,
                    root: if local_checkout {
                        project_root.to_path_buf()
                    } else {
                        root
                    },
                })
            } else if project_folder && local_checkout {
                Ok(SearchPath::ProjectFolder(git_base))
            } else if narrow_scope && existing.is_dir() && existing != normalized_git_root {
                Ok(SearchPath::ExternalFolder {
                    path: existing,
                    root,
                })
            } else {
                Ok(SearchPath::Root(root))
            }
        }
        Ok(None) => {
            let account_home = account_home.or(environment_home);
            // A scan must use the same narrow-root policy as a watcher, even
            // though it never starts a watcher or builds an index. Exact-file
            // authorization must not widen into a protected containing folder.
            if scan_root_is_protected(&git_base) {
                return Err(GitRootResolutionError::ProtectedScanRoot);
            }
            if (!crate::developer_tools::git_usable()
                && crate::git_probe::repository_marker_or_uncertainty_in_directory(&git_base))
                || plain_scan_root_is_too_broad(&git_base, account_home, environment_home)
            {
                return Err(GitRootResolutionError::NotAGitRoot);
            }
            if narrow_scope && is_file {
                Ok(SearchPath::File {
                    path: existing,
                    root: if local {
                        project_root.to_path_buf()
                    } else {
                        git_base
                    },
                })
            } else if project_folder {
                Ok(SearchPath::ProjectFolder(git_base))
            } else {
                Ok(SearchPath::Root(git_base))
            }
        }
        Err(error) => Err(GitRootResolutionError::Other(error)),
    }
}

fn plain_scan_root_is_too_broad(
    root: &Path,
    account_home: Option<&Path>,
    environment_home: Option<&Path>,
) -> bool {
    // HOME can differ from the OS account home, so a scan root must be narrow
    // relative to both homes when both are available.
    match (account_home, environment_home) {
        (None, None) => project_root_is_too_broad(root, false, None),
        (account_home, environment_home) => [account_home, environment_home]
            .into_iter()
            .flatten()
            .any(|home| project_root_is_too_broad(root, false, Some(home))),
    }
}

pub fn expand_tilde(raw: &str) -> PathBuf {
    let home = home_dir();
    expand_tilde_with_home(raw, home.as_deref())
}

fn expand_tilde_with_home(raw: &str, home: Option<&Path>) -> PathBuf {
    if raw == "~" {
        return home
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from(raw));
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        if let Some(home) = home {
            return home.join(rest);
        }
    }
    PathBuf::from(raw)
}

fn home_dir() -> Option<PathBuf> {
    crate::environment::non_empty_os_var("HOME")
        .or_else(|| crate::environment::non_empty_os_var("USERPROFILE"))
        .map(PathBuf::from)
}

fn nearest_existing_parent(path: &Path) -> Option<PathBuf> {
    let mut current = path.to_path_buf();
    loop {
        if current.exists() {
            return std::fs::canonicalize(&current).ok().or(Some(current));
        }
        if !current.pop() {
            return None;
        }
    }
}

/// Return Git's reported top-level path. `None` means no checkout was found;
/// a failed probe is an error, not evidence that the checkout is absent.
pub fn git_toplevel(base_dir: &Path) -> Result<Option<PathBuf>, String> {
    git_toplevel_impl(base_dir, false)
}

fn git_toplevel_impl(base_dir: &Path, allow_missing_git: bool) -> Result<Option<PathBuf>, String> {
    let stdout = match crate::git_probe::toplevel_in_directory(base_dir) {
        Ok(stdout) => stdout,
        Err(crate::git_probe::ProbeError::Spawn(error))
            if allow_missing_git
                && error.kind() == std::io::ErrorKind::NotFound
                && !crate::git_probe::repository_marker_or_uncertainty_in_directory(base_dir) =>
        {
            return Ok(None);
        }
        Err(crate::git_probe::ProbeError::Spawn(error)) => {
            return Err(format!("failed to run git: {error}"));
        }
        Err(crate::git_probe::ProbeError::Failed { kind, output }) => {
            if kind == crate::git_probe::FailureKind::NotRepository {
                return Ok(None);
            }
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(format!("git rev-parse failed: {}", stderr.trim()));
        }
    };

    let toplevel = String::from_utf8_lossy(&stdout).trim().to_string();
    if toplevel.is_empty() {
        return Err("git rev-parse returned an empty toplevel".to_string());
    }
    Ok(Some(PathBuf::from(toplevel)))
}

/// Whether AFT never indexes the canonical folder `root`: a home folder, a
/// folder that contains the account's home, or a whole volume. The home of the
/// environment can be inside a project, so only that folder itself is refused.
pub fn root_is_never_indexed(root: &Path) -> bool {
    let environment_home =
        home_dir().map(|home| crate::path_identity::canonicalize_normalized(&home));
    let account_home = crate::production_storage::resolve_account_home_dir();
    environment_home.as_deref() == Some(root)
        || project_root_is_too_broad(root, false, account_home.as_deref())
}

pub fn project_root_is_too_broad(
    canonical_root: &Path,
    canonicalization_failed: bool,
    account_home: Option<&Path>,
) -> bool {
    let root_identity = crate::policy_path::policy_path(canonical_root);
    let account_home = account_home.filter(|home| home.is_dir());
    canonicalization_failed
        || crate::path_identity::project_root_volume(canonical_root, account_home)
            .map(|volume| crate::policy_path::policy_path(&volume))
            .is_none_or(|volume| {
                let home_identity = account_home
                    .map(crate::policy_path::policy_path)
                    .unwrap_or_else(|| volume.clone());
                crate::path_identity::project_root_is_narrow(
                    &root_identity,
                    &home_identity,
                    &volume,
                ) != Some(true)
            })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::process::Command;

    /// With a relative PATH entry, `git` must still be found relative to the
    /// project folder, where this probe has always started its child.
    #[cfg(unix)]
    #[test]
    fn relative_path_entry_finds_git_from_the_project_folder() {
        let dir = tempfile::tempdir().unwrap();
        crate::git_probe::write_stub_git_for_test(&dir.path().join("bin"), "/stub-toplevel");
        let path = crate::git_probe::relative_bin_path_for_test();
        let toplevel = crate::git_probe::with_child_env_for_test(&[("PATH", &path)], || {
            git_toplevel(dir.path())
        })
        .unwrap();
        assert_eq!(toplevel, Some(PathBuf::from("/stub-toplevel")));
    }

    /// A repository with a corrupt HEAD makes Git print its ordinary "not a git
    /// repository" message. That is damaged metadata, not proof of absence.
    #[test]
    fn corrupt_repository_metadata_is_a_git_failure_not_absence() {
        assert!(crate::developer_tools::git_usable());
        let dir = tempfile::tempdir().unwrap();
        crate::git_probe::init_repository_with_corrupt_head_for_test(dir.path());
        let error = git_toplevel(dir.path()).unwrap_err();
        assert!(error.starts_with("git rev-parse failed:"), "{error}");
    }

    #[test]
    fn plain_folder_resolves_to_its_own_scan_root() {
        let project = tempfile::tempdir().unwrap();
        let folder = tempfile::tempdir().unwrap();
        let root = resolve_git_root_from_user_path(
            project.path(),
            folder.path().to_str().unwrap(),
            |_| false,
        )
        .unwrap();
        assert_eq!(
            root,
            crate::path_identity::canonicalize_normalized(folder.path())
        );
    }

    #[cfg(unix)]
    #[test]
    fn plain_folder_resolves_without_a_git_executable() {
        let project = tempfile::tempdir().unwrap();
        let folder = tempfile::tempdir().unwrap();
        let bin = tempfile::tempdir().unwrap();
        let root =
            crate::git_probe::with_child_env_for_test(&[("PATH", bin.path().as_os_str())], || {
                resolve_git_root_from_user_path(
                    project.path(),
                    folder.path().to_str().unwrap(),
                    |_| false,
                )
            })
            .unwrap();
        assert_eq!(
            root,
            crate::path_identity::canonicalize_normalized(folder.path())
        );
        // The plain-folder fallback may look for a `.git` entry in parent
        // folders instead, but a checkout probe must not treat a failed Git
        // spawn as proof that the folder is not a checkout.
        let error =
            crate::git_probe::with_child_env_for_test(&[("PATH", bin.path().as_os_str())], || {
                git_toplevel(folder.path())
            })
            .unwrap_err();
        assert!(error.starts_with("failed to run git:"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn repository_without_a_git_executable_keeps_resolution_failure() {
        let _git_env = crate::test_env::hermetic_git_env_guard();
        let project = tempfile::tempdir().unwrap();
        let folder = tempfile::tempdir().unwrap();
        init_git(folder.path());
        let bin = tempfile::tempdir().unwrap();
        let error =
            crate::git_probe::with_child_env_for_test(&[("PATH", bin.path().as_os_str())], || {
                resolve_git_root_from_user_path(
                    project.path(),
                    folder.path().to_str().unwrap(),
                    |_| false,
                )
            })
            .unwrap_err();
        assert!(
            matches!(error, GitRootResolutionError::Other(ref message) if message.starts_with("failed to run git:")),
            "{error:?}"
        );
    }

    #[test]
    fn plain_folder_scan_roots_refuse_environment_and_account_homes() {
        let project = tempfile::tempdir().unwrap();
        let environment_home = tempfile::tempdir().unwrap();
        let account_home = tempfile::tempdir().unwrap();

        for (label, home) in [
            ("environment home", environment_home.path()),
            ("account home", account_home.path()),
        ] {
            for root in home.ancestors() {
                assert!(
                    matches!(
                        resolve_git_root_from_user_path_with_homes(
                            project.path(),
                            &root.to_string_lossy(),
                            Some(account_home.path()),
                            Some(environment_home.path()),
                            |_| false,
                        ),
                        Err(GitRootResolutionError::NotAGitRoot)
                    ),
                    "unsafe {label} scan root: {}",
                    root.display()
                );
            }
        }
    }

    #[test]
    fn homes_and_volumes_are_never_indexed_but_projects_are() {
        let project = tempfile::tempdir().unwrap();
        let project = crate::path_identity::canonicalize_normalized(project.path());
        assert!(!root_is_never_indexed(&project));
        assert!(root_is_never_indexed(project.ancestors().last().unwrap()));
        let homes = [
            home_dir(),
            crate::production_storage::resolve_account_home_dir(),
        ];
        for home in homes.into_iter().flatten() {
            let home = crate::path_identity::canonicalize_normalized(&home);
            assert!(root_is_never_indexed(&home), "{}", home.display());
        }
    }

    #[test]
    fn real_account_home_is_refused_when_available() {
        // A host's account home may also be a Git checkout. Check the broad-root
        // policy directly so Git-root resolution cannot bypass this assertion.
        match crate::production_storage::resolve_account_home_dir() {
            Some(home) => assert!(
                project_root_is_too_broad(&home, false, Some(&home),),
                "account home must be treated as too broad: {}",
                home.display()
            ),
            None => eprintln!(
                "skipping real account-home assertion: the host could not provide an account home"
            ),
        }
    }

    #[cfg(unix)]
    fn git_command(root: &Path) -> Command {
        let mut command = Command::new("git");
        crate::test_env::apply_hermetic_git_env(command.current_dir(root));
        command
    }

    #[cfg(unix)]
    fn init_git(root: &Path) {
        let status = git_command(root)
            .args(["init"])
            .status()
            .expect("run git init");
        assert!(status.success(), "git init failed");
        let status = git_command(root)
            .args(["config", "user.email", "test@example.com"])
            .status()
            .expect("configure git email");
        assert!(status.success(), "git config email failed");
        let status = git_command(root)
            .args(["config", "user.name", "AFT Test"])
            .status()
            .expect("configure git name");
        assert!(status.success(), "git config name failed");
    }
}
