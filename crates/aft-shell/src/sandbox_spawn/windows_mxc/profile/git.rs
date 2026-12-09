use super::*;

pub(super) fn add(
    profile: &mut SandboxProfile,
    root: &Path,
    roots: &[PathBuf],
) -> Result<(), String> {
    profile.write_deny.extend([
        root.join(".cortexkit/aft.jsonc"),
        root.join(".cortexkit/aft/filters"),
    ]);
    if !root.ancestors().any(|parent| parent.join(".git").exists()) {
        return Ok(());
    }
    let git_dirs = query(
        root,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--absolute-git-dir",
            "--git-common-dir",
        ],
    )?;
    let (own, common) = git_dirs
        .trim_end()
        .split_once('\n')
        .ok_or_else(|| "missing Git administrative directories".to_owned())?;
    let own = PathBuf::from(own.trim_end_matches('\r'))
        .canonicalize()
        .map_err(|error| error.to_string())?;
    let common = PathBuf::from(common)
        .canonicalize()
        .map_err(|error| error.to_string())?;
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
        immutable.push(root.join(hooks));
    } else if hooks.status.code() != Some(1) {
        return Err("Git could not resolve the checkout's hooks path".into());
    }
    for path in &immutable {
        if path.exists() {
            profile.data_policy.read_allow.push(path.clone());
        }
    }
    profile.write_deny.extend(immutable);
    if own != common {
        profile
            .write_deny
            .extend([root.join(".git"), own.join("gitdir"), own.join("commondir")]);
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
        if !roots.iter().any(|own| {
            aft_base::policy_path::contains_resolved(&path, own)
                && aft_base::policy_path::contains_resolved(own, &path)
        }) {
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

fn command(root: &Path, args: &[&str]) -> Result<std::process::Output, String> {
    let git = which::which("git.exe").map_err(|error| error.to_string())?;
    Command::new(git)
        .arg("-C")
        .arg(root)
        .args(args)
        .creation_flags(NO_WINDOW)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| error.to_string())
}
