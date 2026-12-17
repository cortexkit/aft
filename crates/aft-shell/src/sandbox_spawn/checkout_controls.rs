#![doc(hidden)]

use crate::access_policy::project_controls::{
    aft_controls, EXECUTION_CONTROLS, GIT_ENTRY, MAX_CONTROL_DEPTH, MAX_CONTROL_ENTRIES,
};
#[cfg(unix)]
use crate::access_policy::project_controls::{git_controls, GIT_INFO};
use std::path::{Path, PathBuf};

use std::{
    collections::{BTreeSet, HashSet},
    fs, io,
    path::Component,
};

#[cfg(unix)]
pub(super) fn shell_denies(
    root: &Path,
    git: &super::GitPolicy,
    worker: bool,
) -> Result<Vec<PathBuf>, String> {
    let mut denies = checkout_control_denies(root, git)?;
    if worker {
        denies.extend(EXECUTION_CONTROLS.iter().map(|name| root.join(name)));
    }
    Ok(denies)
}

#[cfg(any(windows, test))]
pub(super) fn add_mxc_worker_controls(
    profile: &mut crate::sandbox_profile::SandboxProfile,
    roots: &[PathBuf],
) -> Result<(), String> {
    if profile.worker_jail && crate::access_policy::project_controls::enabled(profile.mode) {
        let targets = project_link_denies(profile, roots)?;
        // MXC can restrict the first absent name below an existing directory.
        // Keep paths that don't exist yet so a worker can't create a control.
        profile.write_deny.extend(
            roots
                .iter()
                .flat_map(|root| EXECUTION_CONTROLS.iter().map(|name| root.join(name))),
        );
        profile.write_deny.extend(targets);
    }
    Ok(())
}

#[cfg(test)]
#[path = "windows_mxc/profile/project_controls_test.rs"]
mod mxc_project_controls_test;

#[cfg(all(test, not(windows)))]
#[path = "windows_mxc/profile/controls.rs"]
mod mxc_controls_test;

#[cfg(all(test, not(windows)))]
#[path = "windows_mxc/profile/tool_homes.rs"]
mod mxc_tool_homes_test;

#[cfg(unix)]
pub(super) fn strict_control_roots(
    projects: &[PathBuf],
    mut write_grants: Vec<PathBuf>,
    worker: bool,
) -> Vec<PathBuf> {
    if worker {
        write_grants.extend_from_slice(projects);
    }
    write_grants.sort_unstable();
    write_grants.dedup();
    write_grants
}

#[cfg(unix)]
pub(super) fn protect_project_link_targets(
    profile: &mut crate::sandbox_profile::SandboxProfile,
    control_roots: &[PathBuf],
) -> Result<(), String> {
    let denies = project_link_denies(profile, control_roots)?;
    if profile.mode == crate::config::SandboxMode::Standard {
        // Standard's mounts are built from the write denies after this scan.
        profile.write_deny.extend(denies);
    } else {
        if let Some(mounts) = &mut profile.linux_mounts {
            mounts.read_only.extend(denies.iter().cloned());
        }
        profile.write_deny_nested.extend(denies);
    }
    Ok(())
}

fn project_link_denies(
    profile: &crate::sandbox_profile::SandboxProfile,
    control_roots: &[PathBuf],
) -> Result<BTreeSet<PathBuf>, String> {
    let writable_dirs = profile
        .write_allow_roots()
        .into_iter()
        .map(|path| {
            path.canonicalize()
                .map_err(|error| inspect_error(path, error))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut denies = BTreeSet::new();
    for root in control_roots {
        denies.extend(ProjectControlWalk::scan(
            root,
            &writable_dirs,
            &profile.writable_files,
        )?);
    }
    Ok(denies)
}

struct ProjectControlWalk<'a> {
    writable_dirs: &'a [PathBuf],
    writable_files: &'a [PathBuf],
    remaining: usize,
    visited_dirs: HashSet<PathBuf>,
    denies: BTreeSet<PathBuf>,
}

impl<'a> ProjectControlWalk<'a> {
    fn scan(
        root: &Path,
        writable_dirs: &'a [PathBuf],
        writable_files: &'a [PathBuf],
    ) -> Result<BTreeSet<PathBuf>, String> {
        let mut walk = Self {
            writable_dirs,
            writable_files,
            remaining: MAX_CONTROL_ENTRIES,
            visited_dirs: HashSet::new(),
            denies: BTreeSet::new(),
        };
        for name in EXECUTION_CONTROLS {
            walk.visit(root, Path::new(name), 0)?;
        }
        Ok(walk.denies)
    }

    fn visit(&mut self, parent: &Path, name: &Path, depth: usize) -> Result<(), String> {
        let mut path = parent.to_path_buf();
        let mut link = None;
        let exists = self.resolve(&mut path, name, depth, &mut link)?;
        if !exists {
            return Ok(());
        }
        if link.is_some() {
            self.denies.insert(path.clone());
        }
        let metadata = fs::symlink_metadata(&path).map_err(|error| inspect_error(&path, error))?;
        if is_control_link(&metadata) {
            return Err(link_refusal(&path));
        }
        if metadata.is_dir() && self.visited_dirs.insert(path.clone()) {
            let dir = crate::pinned_dir::PinnedDir::open(&path)
                .map_err(|error| inspect_error(&path, error))?;
            #[cfg(unix)]
            for entry in dir
                .unix_entries()
                .map_err(|error| inspect_error(&path, error))?
            {
                let (name, _) = entry.map_err(|error| inspect_error(&path, error))?;
                self.visit(&path, Path::new(&name), depth + 1)?;
            }
            #[cfg(windows)]
            {
                dir.ensure_current_identity()
                    .map_err(|error| inspect_error(&path, error))?;
                let entries = fs::read_dir(&path).map_err(|error| inspect_error(&path, error))?;
                for entry in entries {
                    let entry = entry.map_err(|error| inspect_error(&path, error))?;
                    self.visit(&path, Path::new(&entry.file_name()), depth + 1)?;
                }
                dir.ensure_current_identity()
                    .map_err(|error| inspect_error(&path, error))?;
            }
        }
        Ok(())
    }

    fn resolve(
        &mut self,
        path: &mut PathBuf,
        spelling: &Path,
        depth: usize,
        first_link: &mut Option<PathBuf>,
    ) -> Result<bool, String> {
        // Check before probing another entry, including when a link leads to
        // a different directory tree. An incomplete walk cannot grant writes.
        if depth > MAX_CONTROL_DEPTH {
            return Err(inspect_error(
                path,
                io::ErrorKind::ArgumentListTooLong.into(),
            ));
        }
        for component in spelling.components() {
            match component {
                Component::RootDir => path.push(component),
                Component::ParentDir => {
                    path.pop();
                }
                Component::CurDir => {}
                #[cfg(windows)]
                Component::Prefix(_) if spelling.is_absolute() => {
                    path.clear();
                    path.push(component);
                }
                #[cfg(windows)]
                Component::Prefix(_) => {
                    return Err(link_refusal(first_link.as_deref().unwrap_or(path)))
                }
                #[cfg(unix)]
                Component::Prefix(_) => unreachable!("Unix paths have no prefix"),
                Component::Normal(name) => {
                    path.push(name);
                    self.remaining = self.remaining.checked_sub(1).ok_or_else(|| {
                        inspect_error(path, io::ErrorKind::ArgumentListTooLong.into())
                    })?;
                    if !self.is_writable(path) {
                        // Absolute links can pass lexically through ancestors
                        // of canonical writable roots, without probing them.
                        if self
                            .writable_dirs
                            .iter()
                            .chain(self.writable_files)
                            .any(|root| control_path_under(root, path))
                        {
                            continue;
                        }
                        return Err(link_refusal(first_link.as_deref().unwrap_or(path)));
                    }
                    match fs::symlink_metadata(&path) {
                        Ok(metadata) if is_control_link(&metadata) => {
                            first_link.get_or_insert_with(|| path.clone());
                            let target =
                                fs::read_link(&path).map_err(|error| inspect_error(path, error))?;
                            self.denies.insert(path.clone());
                            path.pop();
                            // An absent or ungranted link target cannot be
                            // verified, including a chain back into the jail.
                            if !self.resolve(path, &target, depth + 1, first_link)?
                                || !self.is_writable(path)
                            {
                                return Err(link_refusal(first_link.as_deref().unwrap_or(path)));
                            }
                        }
                        Ok(_) => {}
                        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
                        Err(error) => return Err(inspect_error(path, error)),
                    }
                }
            }
        }
        Ok(true)
    }

    fn is_writable(&self, path: &Path) -> bool {
        self.writable_dirs
            .iter()
            .any(|root| control_path_under(path, root))
            || self
                .writable_files
                .iter()
                .any(|file| control_path_under(path, file) && control_path_under(file, path))
    }
}

#[cfg(unix)]
fn control_path_under(path: &Path, root: &Path) -> bool {
    path.starts_with(root)
}

#[cfg(windows)]
use aft_base::policy_path::contains_resolved as control_path_under;

#[cfg(unix)]
fn is_control_link(metadata: &fs::Metadata) -> bool {
    metadata.is_symlink()
}

#[cfg(windows)]
fn is_control_link(metadata: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
    // Directory junctions are reparse points, even when not reported as symlinks.
    metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

fn link_refusal(path: &Path) -> String {
    format!(
        "the sandbox can't protect {} because it is a symbolic link; replace it with a real file or folder",
        path.display()
    )
}

fn inspect_error(path: &Path, error: io::Error) -> String {
    format!("cannot inspect protected path {}: {error}", path.display())
}

#[cfg(all(unix, test))]
#[path = "project_control_links_test.rs"]
mod project_control_links_test;

/// Build the same control-file denies for project and granted write roots,
/// including a linked worktree's common Git directory. Backends that cannot
/// enforce nested denies report those paths as unenforced.
#[cfg(unix)]
pub(super) fn checkout_control_denies(
    root: &Path,
    git: &super::GitPolicy,
) -> Result<Vec<PathBuf>, String> {
    let mut denies = Vec::new();
    let default_git_dir = root.join(GIT_ENTRY);
    let git_dirs = if git.read_roots.is_empty() {
        std::slice::from_ref(&default_git_dir)
    } else {
        &git.read_roots
    };
    denies.extend(git_dirs.iter().flat_map(|dir| git_controls(dir)));
    denies.extend(git.hooks.iter().cloned());
    denies.extend(
        git.configured_paths
            .iter()
            .filter(|(key, _)| key != "core.excludesFile")
            .map(|(_, path)| path.clone()),
    );
    denies.extend(super::resolve_missing_repository_hooks(
        root,
        git,
        &mut Vec::new(),
    )?);
    // Protect the common info directory so a read-only mount also blocks
    // creation of a missing attributes file.
    if let Some((git_dir, common_dir)) = &git.linked {
        denies.push(common_dir.join(GIT_INFO));
        denies.push(git_dir.join(GIT_INFO).join("attributes"));
        // Binding pointers must stay immutable too: redirecting one would
        // replace the operator-owned configuration used on the next spawn.
        denies.push(root.join(GIT_ENTRY));
        denies.extend(["commondir", "gitdir"].map(|name| git_dir.join(name)));
    } else {
        denies.extend(git_dirs.iter().map(|dir| dir.join(GIT_INFO)));
    }
    denies.extend(aft_controls(root));
    Ok(denies)
}

#[doc(hidden)]
pub fn remote_control_denies(root: &Path) -> Result<Vec<PathBuf>, String> {
    #[cfg(unix)]
    let mut denies = protected_paths(&checkout_control_denies(
        root,
        &super::resolve_git_policy(root)?,
    )?)?
    .into_iter()
    .collect::<Vec<_>>();
    #[cfg(not(unix))]
    let mut denies = aft_controls(root).into_iter().collect::<Vec<_>>();
    // Remote tools do not need to update Git metadata, even when .git is a
    // worktree pointer or is absent when the request arrives.
    denies.push(root.join(GIT_ENTRY));
    Ok(denies)
}

#[cfg(unix)]
pub const REMOTE_PROTECTED_GRANT: &str = "remote shell grant overlaps a protected path";

/// Check the protected inodes rather than walking unrelated project subtrees.
/// Privileged bind mounts are outside this filesystem threat model.
#[cfg(unix)]
pub fn protected_paths(denies: &[PathBuf]) -> Result<std::collections::HashSet<PathBuf>, String> {
    use std::{fs, io, os::unix::fs::MetadataExt};
    const MAX_ENTRIES: usize = 4096;
    let mut protected = std::collections::HashSet::new();
    let mut pending = denies.to_vec();
    let mut budget = MAX_ENTRIES;
    while let Some(path) = pending.pop() {
        budget = budget.checked_sub(1).ok_or(REMOTE_PROTECTED_GRANT)?;
        if !protected.insert(path.clone()) {
            continue;
        }
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.to_string()),
        };
        if metadata.is_symlink() {
            pending.extend(
                crate::sandbox_profile::resolve_env_deny_paths(path, "write_deny_nested")
                    .map_err(|error| error.to_string())?,
            );
        } else if metadata.is_file() && metadata.nlink() != 1 {
            return Err(REMOTE_PROTECTED_GRANT.into());
        } else if metadata.is_dir() {
            let path = path.canonicalize().map_err(|error| error.to_string())?;
            let dir =
                crate::pinned_dir::PinnedDir::open(&path).map_err(|error| error.to_string())?;
            for entry in dir.unix_entries().map_err(|error| error.to_string())? {
                if pending.len() >= budget {
                    return Err(REMOTE_PROTECTED_GRANT.into());
                }
                let (name, _) = entry.map_err(|error| error.to_string())?;
                pending.push(path.join(name));
            }
        }
    }
    Ok(protected)
}
