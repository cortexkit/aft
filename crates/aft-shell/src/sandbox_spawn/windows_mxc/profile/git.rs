use crate::access_policy::project_controls::{git_controls, GIT_ENTRY, GIT_INFO};
use crate::process_spawn::CommandExt as _;
use crate::sandbox_profile::SandboxProfile;
use aft_base::policy_path::contains_resolved;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

pub(super) fn add(
    profile: &mut SandboxProfile,
    root: &Path,
    roots: &[PathBuf],
    grant_linked_git: bool,
) -> Result<(), String> {
    profile.write_deny.extend([
        root.join(".cortexkit/aft.jsonc"),
        root.join(".cortexkit/aft/filters"),
    ]);
    let local_git = root.join(GIT_ENTRY);
    if !local_git.exists() {
        // Protect the default controls even when Git has not been initialized
        // here or the writable folder sits inside another checkout.
        profile.write_deny.extend(git_controls(&local_git));
        profile.write_deny.push(local_git.join(GIT_INFO));
        if !root
            .ancestors()
            .skip(1)
            .any(|parent| parent.join(GIT_ENTRY).exists())
        {
            return Ok(());
        }
    }
    let git_dirs = query(
        root,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--absolute-git-dir",
            "--git-common-dir",
            "--show-toplevel",
        ],
    )?;
    let mut dirs = git_dirs.lines();
    let mut next_dir = || {
        dirs.next()
            .ok_or_else(|| "missing Git checkout or administrative directory".to_owned())
            .and_then(|path| {
                Path::new(path)
                    .canonicalize()
                    .map_err(|error| error.to_string())
            })
    };
    let own = next_dir()?;
    let common = next_dir()?;
    let worktree = next_dir()?;
    let mut immutable = vec![
        own.join("config.worktree"),
        common.join("config"),
        common.join("hooks"),
        common.join("info"),
    ];
    let hooks = command(root, &["config", "--path", "--get", "core.hooksPath"])?;
    if hooks.status.success() {
        let configured = String::from_utf8(hooks.stdout).map_err(|error| error.to_string())?;
        let hooks = PathBuf::from(configured.trim_end_matches(['\r', '\n']));
        immutable.push(worktree.join(hooks));
    } else if hooks.status.code() != Some(1) {
        return Err("Git could not resolve the checkout's hooks path".into());
    }
    for path in &immutable {
        if path.exists() {
            profile.data_policy.read_allow.push(path.clone());
        }
    }
    profile.write_deny.extend(immutable);
    let linked = own != common;
    if linked {
        profile.write_deny.extend([
            worktree.join(".git"),
            own.join("gitdir"),
            own.join("commondir"),
        ]);
    }
    if linked && grant_linked_git {
        let writes = [
            own,
            common.join("objects"),
            common.join("refs"),
            common.join("logs"),
        ]
        .into_iter()
        .filter(|path| path.is_dir())
        .collect::<Vec<_>>();
        profile
            .data_policy
            .read_allow
            .extend(writes.iter().cloned());
        profile
            .data_policy
            .write_allow
            .extend(writes.iter().cloned());
        profile.writable_roots.extend(writes);
        // Git may replace packed refs through sibling lock and staging files.
        let files =
            ["packed-refs", "packed-refs.lock", "packed-refs.new"].map(|name| common.join(name));
        profile.data_policy.read_allow.extend(files.iter().cloned());
        profile
            .data_policy
            .write_allow
            .extend(files.iter().cloned());
        profile.writable_files.extend(files);
    }
    let worktrees = query(root, &["worktree", "list", "--porcelain", "-z"])?;
    for path in worktrees
        .split('\0')
        .filter_map(|record| record.strip_prefix("worktree "))
    {
        let path = PathBuf::from(path);
        if !path.is_absolute() {
            return Err("Git returned a relative worktree path".into());
        }
        if std::iter::once(&worktree)
            .chain(roots)
            .any(|own| contains_resolved(&path, own) && contains_resolved(own, &path))
        {
            continue;
        }
        if linked && contains_resolved(&common, &path) {
            // This checkout contains the shared Git store. Deny its working
            // files while keeping the explicit Git read and write exceptions.
            profile.data_policy.deny.push(path);
        } else {
            profile.read_deny.push(path.clone());
            profile.write_deny.push(path);
        }
    }
    Ok(())
}

fn query(root: &Path, args: &[&str]) -> Result<String, String> {
    let output = command(root, args)?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_owned());
    }
    String::from_utf8(output.stdout).map_err(|error| error.to_string())
}

fn command(root: &Path, args: &[&str]) -> Result<Output, String> {
    let name = if cfg!(windows) { "git.exe" } else { "git" };
    let git = crate::effective_path::which(name).map_err(|error| error.to_string())?;
    let mut git = Command::new(git);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        git.creation_flags(crate::sandbox_spawn::windows_mxc::NO_WINDOW);
    }
    git.arg("-C")
        .arg(root)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output_locked()
        .map_err(|error| error.to_string())
}
