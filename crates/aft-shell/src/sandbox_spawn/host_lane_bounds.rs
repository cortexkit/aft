//! Read-only upper bounds on native sandbox writes. The launch profile may
//! subtract paths from these bounds or provision paths that do not yet exist.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use aft_base::config::{SandboxConfig, SandboxMode, SandboxRoles};
use aft_base::config_resolve::resolve_sandbox_for_all_harnesses;
use aft_db::access_policy::{expand_home, GrantKind};

use crate::bash_permissions::host_lane_analyzer::{ManagedPathBackend, ProjectInputs};

mod worktrees;
pub(crate) use worktrees::registered_worktrees;
#[cfg(any(test, feature = "test-support"))]
pub use worktrees::registration_reads;

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct WriteBounds {
    pub broad: bool,
    pub managed_paths_protected: bool,
    pub trees: Vec<PathBuf>,
    pub files: Vec<PathBuf>,
    pub task_roots: Vec<PathBuf>,
}

/// The levels of main agents and workers under the service, the only place that
/// can save a program. A main agent has a level there also when nobody wrote one
/// down, and that one leaves most of the home folder writable.
fn levels(sandbox: &SandboxConfig) -> [SandboxMode; 2] {
    let head = if sandbox.profile_explicit.head {
        sandbox.profile.head
    } else {
        SandboxRoles::SERVICE_HEAD_DEFAULT
    };
    [head, sandbox.profile.worker]
}

pub(crate) fn derive(project: ProjectInputs<'_>) -> io::Result<WriteBounds> {
    let home = super::absolute_env_path("HOME")
        .ok_or_else(|| io::Error::other("sandbox home is not known"))?;
    derive_with_home(project, &home, super::absolute_env_path)
}

fn derive_with_home(
    project: ProjectInputs<'_>,
    home: &Path,
    env_path: impl Fn(&str) -> Option<PathBuf>,
) -> io::Result<WriteBounds> {
    let home = existing_dir(home)?;
    let project_root = existing_dir(project.project_root)?;
    let user_tiers = project
        .tiers
        .iter()
        .filter(|tier| tier.tier == "user")
        .cloned()
        .collect::<Vec<_>>();
    let user_resolutions = resolve_sandbox_for_all_harnesses(&user_tiers, project.config_mode)
        .map_err(io::Error::other)?;
    // A project may choose Strict even when the user's profile lets agents
    // in other projects write outside their checkout. Bound that authority
    // before applying this project's restrictions.
    let broad = user_resolutions.iter().any(|(_, sandbox)| {
        levels(sandbox)
            .into_iter()
            .any(|mode| matches!(mode, SandboxMode::Standard | SandboxMode::Credentials))
    });
    let managed_paths_protected = project.managed_path.is_some_and(|(_, _, backend)| {
        backend.is_some_and(|backend| {
            user_resolutions.iter().all(|(_, sandbox)| {
                levels(sandbox).into_iter().all(|mode| match mode {
                    SandboxMode::Off | SandboxMode::Strict => true,
                    SandboxMode::Standard => matches!(backend, ManagedPathBackend::Seatbelt),
                    SandboxMode::Credentials => false,
                })
            })
        })
    });
    // Still validate the full configuration and account for project harnesses.
    let resolutions = if user_tiers.len() == project.tiers.len() {
        user_resolutions
    } else {
        resolve_sandbox_for_all_harnesses(project.tiers, project.config_mode)
            .map_err(io::Error::other)?
    };
    let mut bounds = WriteBounds {
        broad,
        managed_paths_protected,
        task_roots: task_artifact_candidates(project.storage_root)?,
        ..WriteBounds::default()
    };
    bounds
        .task_roots
        .extend(crate::task_temp_reads::scratch_parents().all());
    bounds.task_roots.extend_from_slice(project.task_roots);
    for (harness, sandbox) in resolutions {
        if let Some(harness) = harness {
            bounds.task_roots.push(
                project
                    .storage_root
                    .join(harness.storage_segment())
                    .join("bash-tasks"),
            );
        }
        // Off contributes no authority, but an untrusted route using this
        // resolution can still be forced Strict with its shell write allows.
        bounds.trees.extend(
            sandbox
                .write_allow
                .iter()
                .map(|path| expand_home(path, &home)),
        );
    }
    bounds
        .trees
        .extend(super::worker_reads::default_cache_roots(&home));
    // Both bubblewrap and direct Landlock allow the settings directories in
    // Strict mode. Include those grants without probing either backend.
    bounds.trees.extend(super::settings_grants::candidate_paths(
        &home,
        env_path("XDG_CONFIG_HOME").as_deref(),
    ));

    let mut registries = HashSet::new();
    let roots = worktrees::checkout_roots(&project_root, &mut bounds, &mut registries)?;
    bounds.trees.extend(roots.iter().cloned());
    worker_jail_candidates(&home, &roots, env_path, &mut bounds)?;
    other_project_roots(&project, &project_root, &mut bounds, &mut registries)?;
    for (path, kind) in &project.saved.live_writes {
        match kind {
            GrantKind::Subtree => bounds.trees.push(path.clone()),
            GrantKind::File => bounds.files.push(path.clone()),
        }
    }
    bounds
        .trees
        .extend(project.saved.remote_writes.iter().cloned());
    // Harnesses and projects often name the same paths, and the caller
    // resolves each one on disk.
    for paths in [&mut bounds.trees, &mut bounds.files] {
        paths.sort_unstable();
        paths.dedup();
    }
    Ok(bounds)
}

/// A sandboxed agent in any project AFT knows of can write that project's
/// roots and registered worktrees, so a program or PATH folder there cannot be
/// trusted from this project either. Known projects are the ones bound in this
/// process and every project folder the database records. Their project files
/// are not read: a project file cannot widen writes, because
/// `sandbox.write_allow` is user-only and a project may only choose a stricter
/// sandbox profile (`config_resolve`), so the user tier counted above already
/// bounds every project's agents. `project_root` is this project's canonical
/// root, whose bounds are already collected.
fn other_project_roots(
    project: &ProjectInputs<'_>,
    project_root: &Path,
    bounds: &mut WriteBounds,
    registries: &mut HashSet<PathBuf>,
) -> io::Result<()> {
    let mut spellings = HashSet::new();
    let mut folders = HashSet::from([project_root.to_path_buf()]);
    for root in project
        .known_roots
        .iter()
        .chain(&project.saved.project_roots)
    {
        // A relative spelling names no folder on its own.
        if !root.is_absolute() || !spellings.insert(root) {
            continue;
        }
        match existing_dir(root) {
            Ok(root) if folders.contains(&root) => {}
            Ok(root) => {
                let roots = worktrees::checkout_roots(&root, bounds, registries)?;
                folders.insert(root);
                bounds.trees.extend(roots);
            }
            // A missing or replaced root is still bounded by its spelling,
            // in case it is created again.
            Err(_) => bounds.trees.push(root.clone()),
        }
    }
    Ok(())
}

fn task_artifact_candidates(storage: &Path) -> io::Result<Vec<PathBuf>> {
    if !storage.is_absolute() {
        return Err(io::Error::other("task storage is not absolute"));
    }
    let mut roots = vec![storage.join("bash-tasks")];
    let entries = match fs::read_dir(storage) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(roots),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = entry?;
        if entry
            .file_name()
            .to_str()
            .is_some_and(crate::bash_background::persistence::is_harness_store_name)
        {
            roots.push(entry.path().join("bash-tasks"));
        }
    }
    Ok(roots)
}

fn existing_dir(path: &Path) -> io::Result<PathBuf> {
    if !path.is_absolute() {
        return Err(io::Error::other("sandbox root is not absolute"));
    }
    let path = path.canonicalize()?;
    if path.metadata()?.is_dir() {
        Ok(path)
    } else {
        Err(io::Error::other("sandbox root is not a directory"))
    }
}

fn worker_jail_candidates(
    home: &Path,
    roots: &[PathBuf],
    env_path: impl Fn(&str) -> Option<PathBuf>,
    bounds: &mut WriteBounds,
) -> io::Result<()> {
    let cargo = env_path("CARGO_HOME").unwrap_or_else(|| home.join(".cargo"));
    let rustup = env_path("RUSTUP_HOME").unwrap_or_else(|| home.join(".rustup"));
    bounds.trees.extend([
        cargo.join("registry"),
        cargo.join("git"),
        rustup.join("downloads"),
        rustup.join("tmp"),
    ]);
    bounds
        .files
        .extend(super::CARGO_HOME_FILES.iter().map(|name| cargo.join(name)));

    let mut targets = ["CARGO_TARGET_DIR", "CARGO_BUILD_TARGET_DIR"]
        .into_iter()
        .filter_map(env_path)
        .collect::<Vec<_>>();
    for (path, base) in super::worker_reads::worker_cargo_config_candidates(&cargo, roots) {
        let config = match path.canonicalize() {
            Ok(config) => config,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                match path.symlink_metadata() {
                    Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                    _ => return Err(error),
                }
            }
            Err(error) => return Err(error),
        };
        if roots.iter().any(|root| config.starts_with(root)) {
            continue;
        }
        if !config.metadata()?.is_file() {
            continue;
        }
        let settings = super::parse_cargo_build_settings(&fs::read_to_string(config)?)
            .ok_or_else(|| io::Error::other("operator Cargo settings are unreadable"))?;
        let resolve = |value: String| {
            let path = PathBuf::from(value);
            if path.is_absolute() {
                Some(path)
            } else {
                base.as_ref().map(|base| base.join(path))
            }
        };
        targets.extend(settings.target_dir.and_then(resolve));
        if let Some(wrapper) = settings.rustc_wrapper.and_then(resolve) {
            add_slot_candidates(&wrapper, bounds)?;
        }
    }
    for path in targets {
        let target = aft_base::policy_path::canonicalize_lenient(&path)
            .ok_or_else(|| io::Error::other("operator Cargo target is unreadable"))?;
        // The worker target rule never allows a target containing HOME or
        // one of the project roots. Do not rely on any deny to narrow it.
        if !home.starts_with(&target) && !roots.iter().any(|root| root.starts_with(&target)) {
            bounds.trees.push(target);
        }
    }
    Ok(())
}

fn add_slot_candidates(wrapper: &Path, bounds: &mut WriteBounds) -> io::Result<()> {
    let wrapper = match wrapper.canonicalize() {
        Ok(path) => path,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if wrapper.file_name() != Some(std::ffi::OsStr::new("prefrontal-build-slot")) {
        return Ok(());
    }
    let directory = wrapper
        .parent()
        .ok_or_else(|| io::Error::other("build slots have no directory"))?;
    let limit = match fs::read_to_string(directory.join("limit")) {
        Ok(limit) => limit,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if let Some(limit) = limit
        .trim()
        .parse::<u16>()
        .ok()
        .filter(|limit| (1..=256).contains(limit))
    {
        bounds.files.push(directory.join("queue.lock"));
        bounds
            .files
            .extend((0..=limit).map(|slot| directory.join(format!("{slot}.lock"))));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
