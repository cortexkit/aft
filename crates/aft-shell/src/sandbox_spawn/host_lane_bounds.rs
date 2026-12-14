//! Read-only upper bounds on native sandbox writes. The launch profile may
//! subtract paths from these bounds or provision paths that do not yet exist.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use aft_base::config::SandboxMode;
use aft_base::config_resolve::resolve_sandbox_for_all_harnesses;
use aft_db::access_policy::{expand_home, GrantKind};
use aft_db::db::{access_grant_rows, program_grants, remote_grant_rows};

use crate::bash_permissions::host_lane_analyzer::ProjectInputs;

mod worktrees;
pub(crate) use worktrees::registered_worktrees;

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct WriteBounds {
    pub broad: bool,
    pub trees: Vec<PathBuf>,
    pub files: Vec<PathBuf>,
    pub task_roots: Vec<PathBuf>,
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
    let resolutions = resolve_sandbox_for_all_harnesses(project.tiers, project.config_mode)
        .map_err(io::Error::other)?;
    let mut bounds = WriteBounds::default();
    bounds.task_roots = task_artifact_candidates(project.storage_root)?;
    bounds
        .task_roots
        .push(super::managed_task_temp_root().to_path_buf());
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
        bounds.broad |= [sandbox.profile.head, sandbox.profile.worker]
            .into_iter()
            .any(|mode| matches!(mode, SandboxMode::Standard | SandboxMode::Credentials));
        // Off contributes no authority, but an untrusted route using this
        // resolution can still be forced Strict with its shell write allows.
        bounds.trees.extend(
            sandbox
                .write_allow
                .iter()
                .map(|path| expand_home(path, &home)),
        );
    }
    bounds.trees.extend(bounds.task_roots.iter().cloned());
    bounds
        .trees
        .extend(super::worker_reads::default_cache_roots(&home));
    // Both bubblewrap and direct Landlock allow the settings directories in
    // Strict mode. Include those grants without probing either backend.
    bounds.trees.extend(super::settings_grants::candidate_paths(
        &home,
        env_path("XDG_CONFIG_HOME").as_deref(),
    ));

    let roots = worktrees::checkout_roots(&project_root, &mut bounds)?;
    bounds.trees.extend(roots.iter().cloned());
    worker_jail_candidates(&home, &roots, env_path, &mut bounds)?;
    // The bound project's own tiers were resolved above. A linked worktree of
    // it can carry its own project file, read like another project's.
    for root in roots.iter().filter(|root| **root != project_root) {
        configured_bounds(&project, root, &home, &mut bounds)?;
    }
    other_project_roots(&project, &home, &mut bounds)?;
    for (path, kind) in access_grant_rows::live_write_paths(project.db).map_err(io::Error::other)? {
        match kind {
            GrantKind::Subtree => bounds.trees.push(path),
            GrantKind::File => bounds.files.push(path),
        }
    }
    for row in remote_grant_rows::list(project.db, None).map_err(io::Error::other)? {
        if row.mode == remote_grant_rows::Mode::ReadWrite {
            bounds.trees.push(PathBuf::from(row.folder));
        }
    }
    Ok(bounds)
}

/// A sandboxed agent in any project AFT knows of can write that project's
/// roots and registered worktrees, so a program or PATH folder there cannot be
/// trusted from this project either. Known projects are the ones bound in this
/// process and every project folder the database records. Each known root's
/// own project file adds its sandbox levels.
fn other_project_roots(
    project: &ProjectInputs<'_>,
    home: &Path,
    bounds: &mut WriteBounds,
) -> io::Result<()> {
    let recorded = program_grants::known_project_roots(project.db).map_err(io::Error::other)?;
    for root in project.known_roots.iter().chain(&recorded) {
        // A relative spelling names no folder on its own.
        if !root.is_absolute() {
            continue;
        }
        match existing_dir(root) {
            Ok(root) => {
                let roots = worktrees::checkout_roots(&root, bounds)?;
                for root in &roots {
                    configured_bounds(project, root, home, bounds)?;
                }
                bounds.trees.extend(roots);
            }
            // A missing or replaced root is still bounded by its spelling,
            // in case it is created again.
            Err(_) => bounds.trees.push(root.clone()),
        }
    }
    Ok(())
}

/// Largest project file read, the same bound AFT applies when it binds.
const PROJECT_CONFIG_LIMIT: u64 = 1024 * 1024;

/// The sandbox levels another checkout's agents get: the user tier with that
/// checkout's own `.cortexkit/aft.jsonc`. Write areas (`sandbox.write_allow`)
/// are user-only, so they come from the user tier already counted; they are
/// read here too in case a resolution ever returns one. A checkout with no
/// project file adds nothing beyond the user tier. A file that cannot be read
/// or resolved is an error, so the command gets the card rather than a bound
/// that may be too small.
fn configured_bounds(
    project: &ProjectInputs<'_>,
    root: &Path,
    home: &Path,
    bounds: &mut WriteBounds,
) -> io::Result<()> {
    use std::io::Read;
    let path = root.join(".cortexkit").join("aft.jsonc");
    let mut text = String::new();
    match fs::File::open(&path) {
        Ok(file) => {
            file.take(PROJECT_CONFIG_LIMIT + 1)
                .read_to_string(&mut text)?;
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    }
    if text.len() as u64 > PROJECT_CONFIG_LIMIT {
        return Err(io::Error::other(
            "another project's configuration is too large",
        ));
    }
    let mut tiers = project
        .tiers
        .iter()
        .filter(|tier| tier.tier == "user")
        .cloned()
        .collect::<Vec<_>>();
    tiers.push(aft_base::config_resolve::ConfigTier {
        tier: "project".into(),
        source: path.to_string_lossy().into_owned(),
        doc: text,
    });
    for (_, sandbox) in
        resolve_sandbox_for_all_harnesses(&tiers, project.config_mode).map_err(io::Error::other)?
    {
        bounds.broad |= [sandbox.profile.head, sandbox.profile.worker]
            .into_iter()
            .any(|mode| matches!(mode, SandboxMode::Standard | SandboxMode::Credentials));
        bounds.trees.extend(
            sandbox
                .write_allow
                .iter()
                .map(|path| expand_home(path, home)),
        );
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
