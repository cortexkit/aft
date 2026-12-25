//! `sandbox.write_deny`: folders that commands may not change at the
//! Credentials and Standard levels.
//!
//! The most specific folder decides. A writable folder inside a protected one
//! stays writable, and a protected folder inside a writable one is protected.
//! When both name the same folder, the project and folders that the person
//! approved stay writable, but `sandbox.write_allow` gives way.

use std::path::{Path, PathBuf};

use super::SandboxHost;
use crate::sandbox_profile::{resolve_env_deny_paths, SandboxProfile};
#[cfg(unix)]
use aft_base::policy_path::canonicalize_lenient;

#[derive(Debug, Default)]
pub(super) struct ProtectedFolders {
    /// Each folder's real path, and its configured spelling when that is a link,
    /// so that a command can't replace the link either.
    pub denies: Vec<PathBuf>,
    /// The existing `sandbox.write_allow` folders strictly inside a protected one.
    #[cfg_attr(windows, allow(dead_code))]
    write_allow: Vec<PathBuf>,
}

impl ProtectedFolders {
    pub fn resolve(ctx: &dyn SandboxHost, home: &Path) -> Result<Self, String> {
        let config = ctx.config();
        let mut folders = Self::default();
        for path in &config.sandbox.write_deny {
            folders.denies.extend(
                resolve_env_deny_paths(
                    crate::access_policy::expand_home(path, home),
                    "sandbox.write_deny",
                )
                .map_err(|error| error.to_string())?,
            );
        }
        folders.denies.sort_unstable();
        folders.denies.dedup();
        if folders.denies.is_empty() {
            return Ok(folders);
        }
        folders.write_allow = config
            .sandbox
            .write_allow
            .iter()
            // A missing folder needs no exception until it exists.
            .filter_map(|path| {
                crate::access_policy::expand_home(path, home)
                    .canonicalize()
                    .ok()
            })
            .filter(|path| path.is_dir() && folders.cover(path) && !folders.denies.contains(path))
            .collect();
        folders.write_allow.sort_unstable();
        folders.write_allow.dedup();
        Ok(folders)
    }

    /// Whether `path` is a protected folder or lies inside one.
    pub fn cover(&self, path: &Path) -> bool {
        self.denies.iter().any(|deny| path.starts_with(deny))
    }

    /// The `sandbox.write_allow` folders to keep writable, without those that
    /// belong to a protection of AFT's own.
    #[cfg(unix)]
    pub fn write_allow_outside(&self, protected: &[&[PathBuf]]) -> Vec<PathBuf> {
        let protected = protected
            .iter()
            .copied()
            .flatten()
            .map(|path| canonicalize_lenient(path).unwrap_or_else(|| path.clone()))
            .collect::<Vec<_>>();
        self.write_allow
            .iter()
            .filter(|path| !protected.iter().any(|deny| path.starts_with(deny)))
            .cloned()
            .collect()
    }
}

/// Split nested write denies for bubblewrap: a read-only bind also covers a
/// writable folder below it, so a deny that contains one must be mounted first.
#[cfg(target_os = "linux")]
pub(super) fn split_mounts(profile: &SandboxProfile) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let writable = profile
        .write_allow_roots()
        .into_iter()
        .chain(profile.data_policy.write_allow.iter().map(PathBuf::as_path))
        .collect::<Vec<_>>();
    profile.write_deny_nested.iter().cloned().partition(|deny| {
        // A link and its target must land on the same side.
        let target = canonicalize_lenient(deny).unwrap_or_else(|| deny.clone());
        !writable
            .iter()
            .any(|root| root.starts_with(deny) || root.starts_with(&target))
    })
}

/// The level that otherwise leaves every folder writable needs the exceptions
/// that Standard already lists: without a protected folder it stays as it was.
#[cfg(unix)]
pub(super) fn build_credentials_profile(
    ctx: &dyn SandboxHost,
    home: &Path,
    roots: &[PathBuf],
    task_io: &Path,
    temp: &Path,
) -> Result<SandboxProfile, String> {
    let jailed = super::worker_jail_active();
    let mut profile = SandboxProfile::build(
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        temp.to_path_buf(),
    )
    .map_err(|error| error.to_string())?;
    profile.mode = crate::config::SandboxMode::Credentials;
    profile.worker_jail = jailed;
    if jailed {
        profile.worker_gh_fence = Some(crate::sandbox_profile::WorkerGhFence::Unenforced);
    }
    let denies = super::configured_shell_read_denies(ctx, home)?;
    profile.read_deny.extend(denies.iter().cloned());
    profile.write_deny.extend(denies);

    let folders = ProtectedFolders::resolve(ctx, home)?;
    if folders.denies.is_empty() {
        return Ok(profile);
    }
    let policy = ctx
        .access_policy("")
        .map_err(|error| error.data.to_string())?;
    let git = roots
        .iter()
        .map(|root| super::resolve_git_policy(root))
        .collect::<Result<Vec<_>, _>>()?;
    let mut writable = roots.to_vec();
    writable.extend([task_io.to_path_buf(), temp.to_path_buf()]);
    writable.extend(super::linked_git_grants(&git));
    writable.extend(policy.shell_grants(crate::access_policy::AccessOperation::Write));
    writable.extend(folders.write_allow_outside(&[&profile.read_deny]));
    let mut files = super::linked_git_file_grants(&git);
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    if jailed {
        writable.extend(super::worker_reads::worker_target_roots(
            home,
            roots,
            &policy,
            &super::worker_reads::worker_cargo_configs(home, roots),
        ));
        files.extend(super::build_slots::worker_build_slot_grants(home, roots, &policy).files);
    }
    writable.retain(|path| folders.cover(path));
    writable.sort_unstable();
    writable.dedup();
    files.retain(|path| folders.cover(path));
    // bubblewrap takes its exceptions from the data policy, Seatbelt from the roots.
    profile.data_policy.write_allow = writable.iter().chain(&files).cloned().collect();
    profile.writable_roots = writable;
    profile.writable_files = files;
    profile.write_deny_nested = folders.denies;
    profile.saved_grants = policy.grants;
    Ok(profile)
}

/// The Windows sandbox lets commands write only to listed folders. A protected
/// folder outside them needs nothing; one inside becomes read-only.
#[cfg(any(windows, test))]
pub(super) fn protect_inside_writable(profile: &mut SandboxProfile, folders: &ProtectedFolders) {
    let writable = profile.write_allow_roots();
    let inside = |deny: &Path| {
        writable.iter().any(|root| deny.starts_with(root)) && !writable.contains(&deny)
    };
    let (existing, missing): (Vec<_>, Vec<_>) = folders
        .denies
        .iter()
        .filter(|deny| inside(deny))
        .cloned()
        .partition(|deny| deny.exists());
    // A read grant, unlike a write deny, leaves writable folders inside it alone.
    profile.read_allow.extend(existing);
    profile.write_deny.extend(missing);
}

#[cfg(test)]
mod tests;
