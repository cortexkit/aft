use crate::exec_remote::{self, types::RunRequest, DirectoryKind, Error, PresetParams};
use crate::windows_path::display_path_text;
use aft_base::dir_identity::{dir_identity, DirIdentity};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

const APPROVE_REPOSITORY_GUIDANCE: &str =
    "To build there, add that repository as a folder of this chat's project.";

#[cfg(test)]
pub(super) fn build_remote_request(
    session_root: &Path,
    cwd: &Path,
    approved_folders: &[(PathBuf, DirIdentity)],
    command: &str,
    environment: BTreeMap<String, String>,
    timeout_seconds: u64,
    preset: &PresetParams,
) -> Result<RunRequest, Error> {
    Workspace::resolve(session_root, cwd)?
        .require_approval(cwd, approved_folders)?
        .build_request(cwd, command, environment, timeout_seconds, preset)
}

pub(super) struct Workspace {
    session_worktree: PathBuf,
    worktree: PathBuf,
}

impl Workspace {
    pub(super) fn worktree(&self) -> &Path {
        &self.worktree
    }

    pub(super) fn resolve(session_root: &Path, cwd: &Path) -> Result<Self, Error> {
        let session_root = DirectoryKind::ProjectFolder.canonicalize(session_root)?;
        let session_worktree =
            worktree_root_containing(&session_root, DirectoryKind::ProjectFolder)?
                .unwrap_or(session_root);
        let Some(worktree) = worktree_root_containing(cwd, DirectoryKind::WorkingDirectory)? else {
            return Err(workdir_outside_session_repository(
                cwd,
                None,
                &session_worktree,
            ));
        };
        Ok(Self {
            session_worktree,
            worktree,
        })
    }

    pub(super) fn require_approval(
        self,
        cwd: &Path,
        folders: &[(PathBuf, DirIdentity)],
    ) -> Result<Self, Error> {
        if self.admits(folders) {
            Ok(self)
        } else {
            Err(self.refusal(cwd))
        }
    }

    pub(super) fn admits(&self, folders: &[(PathBuf, DirIdentity)]) -> bool {
        let repository_id = repository_identity(&self.worktree);
        let same_repository = |checkout: &Path| {
            repository_id
                .as_deref()
                .is_some_and(|identity| repository_identity(checkout).as_deref() == Some(identity))
        };
        same_repository(&self.session_worktree)
            || folders.iter().any(|(folder, identity)| {
                // Approval is for the original directory, not for something that
                // later takes its place or a path that redirects elsewhere.
                let Ok(canonical) = folder.canonicalize() else {
                    return false;
                };
                is_spelled(&canonical, folder)
                    && canonical.is_dir()
                    && dir_identity(&canonical) == Some(*identity)
                    && checkout_containing(&canonical).is_some_and(same_repository)
            })
    }

    pub(super) fn refusal(&self, cwd: &Path) -> Error {
        workdir_outside_session_repository(cwd, Some(&self.worktree), &self.session_worktree)
    }

    pub(super) fn build_request(
        self,
        cwd: &Path,
        command: &str,
        environment: BTreeMap<String, String>,
        timeout_seconds: u64,
        preset: &PresetParams,
    ) -> Result<RunRequest, Error> {
        // The runner snapshots the checkout containing cwd, not the approved
        // folder or the common repository root of a linked worktree.
        exec_remote::build_request(
            &self.worktree,
            &runner_repository_root(&self.worktree),
            cwd,
            command,
            environment,
            Some(timeout_seconds),
            preset,
        )
    }
}

/// Whether `folder` is the canonical path itself. An approved folder on Windows
/// is recorded without the `\\?\` prefix that `canonicalize` adds.
#[cfg(windows)]
fn is_spelled(canonical: &Path, folder: &Path) -> bool {
    use crate::windows_path::normalize_windows_path;
    normalize_windows_path(canonical) == normalize_windows_path(folder)
}

#[cfg(not(windows))]
fn is_spelled(canonical: &Path, folder: &Path) -> bool {
    canonical == folder
}

/// Resolve the workdir and find the same checkout the runner would copy.
#[doc(hidden)]
pub fn return_paths_workdir(workdir: &Path) -> (PathBuf, Option<PathBuf>) {
    let Ok(cwd) = workdir.canonicalize() else {
        return (workdir.to_path_buf(), None);
    };
    let checkout = checkout_containing(&cwd).map(Path::to_path_buf);
    (cwd, checkout)
}

pub(crate) fn worktree_root_containing(
    path: &Path,
    kind: DirectoryKind,
) -> Result<Option<PathBuf>, Error> {
    let path = kind.canonicalize(path)?;
    checkout_containing(&path)
        .map(|root| kind.canonicalize(root))
        .transpose()
}

fn checkout_containing(canonical_path: &Path) -> Option<&Path> {
    canonical_path.ancestors().find(|ancestor| {
        let git_marker = ancestor.join(".git");
        git_marker.is_file() || git_marker.is_dir()
    })
}

fn workdir_outside_session_repository(
    workdir: &Path,
    workdir_checkout: Option<&Path>,
    session_checkout: &Path,
) -> Error {
    // Show the resolved path: a symlinked or relative workdir is otherwise
    // hard to compare with the session checkout.
    let workdir = workdir
        .canonicalize()
        .unwrap_or_else(|_| workdir.to_path_buf());
    let reason = match workdir_checkout {
        None => format!(
            "workdir {} is not inside a git checkout; this session's checkout is {}",
            display_path_text(&workdir),
            display_path_text(session_checkout)
        ),
        Some(checkout) => format!(
            "workdir {} is in the checkout {}, which belongs to a different repository than this session's checkout {}. {APPROVE_REPOSITORY_GUIDANCE}",
            display_path_text(&workdir),
            display_path_text(checkout),
            display_path_text(session_checkout)
        ),
    };
    Error::Protocol(format!("cwd resolves outside the workspace key: {reason}"))
}

/// The repository path sent to the runner, kept separate from admission
/// identity because unrelated bare repositories can have the same parent.
fn runner_repository_root(root: &Path) -> PathBuf {
    let Some(gitdir) = fs::read_to_string(root.join(".git"))
        .ok()
        .and_then(|s| s.strip_prefix("gitdir: ").map(|s| root.join(s.trim())))
    else {
        return root.into();
    };
    fs::read_to_string(gitdir.join("commondir"))
        .ok()
        .and_then(|s| gitdir.join(s.trim()).canonicalize().ok())
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| root.into())
}

/// The canonical common Git directory is stable across a repository's main and
/// linked worktrees. An unreadable or malformed Git marker has no identity and
/// cannot authorize a remote checkout.
fn repository_identity(root: &Path) -> Option<PathBuf> {
    let marker = root.join(".git");
    let gitdir = if marker.is_dir() {
        marker
    } else {
        fs::read_to_string(marker)
            .ok()
            .and_then(|s| s.strip_prefix("gitdir: ").map(|s| root.join(s.trim())))?
    };
    let common = fs::read_to_string(gitdir.join("commondir"))
        .ok()
        .map(|s| gitdir.join(s.trim()))
        .unwrap_or(gitdir);
    common.canonicalize().ok()
}
