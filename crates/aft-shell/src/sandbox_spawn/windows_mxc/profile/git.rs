use crate::access_policy::project_controls::{git_controls, GIT_ENTRY, GIT_INFO};
use crate::process_spawn::CommandExt as _;
use crate::sandbox_profile::SandboxProfile;
use aft_base::policy_path::contains_resolved;
use std::collections::BTreeSet;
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
    let settings = Settings::read(&|args| command(root, args).ok());
    profile
        .data_policy
        .read_allow
        .extend(settings.files.into_iter().filter(|path| path.is_file()));
    let own_config = own.join("config.worktree");
    if settings.per_worktree {
        // Git now reads this file. Closing an absent name makes Windows answer
        // "access denied" instead of "not found", which ends every Git command.
        // An empty file means the same to Git and can be made read-only.
        let _ = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&own_config);
    }
    let mut immutable = vec![
        own_config,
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
        // Git looks these up in the shared store for a linked checkout, too.
        profile.data_policy.read_allow.extend(
            ["HEAD", "shallow"]
                .map(|name| common.join(name))
                .into_iter()
                .filter(|path| path.is_file()),
        );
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

/// What Git's settings say about files that a command has to be able to read.
#[derive(Default)]
struct Settings {
    /// Settings, ignore and attributes files outside the checkout, such as
    /// `~/.gitconfig` and what it includes. Nothing in the home folder can be
    /// read without a grant, and Git ends with an error when a settings file is
    /// there but closed. Single files, because the folder of `~/.config/git`
    /// can also hold saved passwords.
    files: BTreeSet<PathBuf>,
    /// `extensions.worktreeConfig`: Git also reads `config.worktree`.
    per_worktree: bool,
}

impl Settings {
    fn read(git: &dyn Fn(&[&str]) -> Option<Output>) -> Self {
        let text = |args: &[&str]| {
            git(args)
                .filter(|output| output.status.success())
                .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
                .unwrap_or_default()
        };
        let mut settings = Self::default();
        let mut add = |path: &str| {
            let path = PathBuf::from(path);
            // A relative name lies in the checkout, which has rules of its own.
            if path.is_absolute() {
                settings.files.insert(path);
            }
        };
        // The usual places. The listing below leaves out a file without settings.
        for path in text(&["var", "GIT_CONFIG_GLOBAL"]).lines() {
            add(path);
            if let Some(folder) = path.strip_suffix("/git/config") {
                add(&format!("{folder}/git/ignore"));
                add(&format!("{folder}/git/attributes"));
            }
        }
        let listing = text(&["config", "--includes", "--show-origin", "--null", "--list"]);
        let mut fields = listing.split('\0');
        let mut other_files = Vec::new();
        while let (Some(origin), Some(setting)) = (fields.next(), fields.next()) {
            if let Some(path) = origin.strip_prefix("file:") {
                add(path);
            }
            // A setting without a value, which means "true", has no line break.
            let (key, value) = setting.split_once('\n').unwrap_or((setting, "true"));
            match key {
                "extensions.worktreeconfig" => {
                    settings.per_worktree =
                        ["true", "yes", "on", "1"].contains(&value.to_ascii_lowercase().as_str());
                }
                "core.excludesfile" | "core.attributesfile" => other_files.push(key.to_owned()),
                _ => {}
            }
        }
        for key in other_files {
            // Git resolves `~` itself.
            add(text(&["config", "--path", "--get", &key]).trim_end_matches(['\r', '\n']));
        }
        // Every sandboxed program may read here, and only an administrator could
        // change that.
        for folder in ["ProgramFiles", "ProgramFiles(x86)", "ProgramW6432"]
            .into_iter()
            .filter_map(std::env::var_os)
        {
            settings
                .files
                .retain(|path| !contains_resolved(path, Path::new(&folder)));
        }
        settings
    }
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

#[cfg(test)]
#[path = "git_settings_tests.rs"]
mod tests;
