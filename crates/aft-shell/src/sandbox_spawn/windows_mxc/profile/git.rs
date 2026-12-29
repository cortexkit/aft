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
        if !in_repository(root) {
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
    let own_config = own.join("config.worktree");
    // The last line of a key is the one that counts.
    let settings = command(
        root,
        &[
            "config",
            "--path",
            "--get-regexp",
            r"^(core\.hookspath|extensions\.worktreeconfig)$",
        ],
    )?;
    if !settings.status.success() && settings.status.code() != Some(1) {
        return Err("Git could not resolve the checkout's hooks path".into());
    }
    let settings = String::from_utf8(settings.stdout).map_err(|error| error.to_string())?;
    let setting = |name: &str| {
        settings
            .lines()
            .map(|line| line.split_once(' ').unwrap_or((line, "true")))
            .filter(|(key, _)| *key == name)
            .last()
            .map(|(_, value)| value)
    };
    // Git also counts every number but 0 as true.
    if setting("extensions.worktreeconfig").is_some_and(|value| {
        !["false", "no", "off", "0", ""].contains(&&*value.to_ascii_lowercase())
    }) {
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
    if let Some(hooks) = setting("core.hookspath") {
        immutable.push(worktree.join(hooks));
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

/// Let the sandbox read the settings, ignore and attributes files that Git uses
/// from outside a checkout, such as `~/.gitconfig` and what it includes. Nothing
/// in the home folder can be read without a grant, and Git ends with an error
/// when a settings file is there but closed, also for `git init` or `git clone`.
/// Single files, because `~/.config/git` can also hold saved passwords.
pub(super) fn add_settings(profile: &mut SandboxProfile, root: &Path) {
    // Ask as the command itself will: a `GIT_CONFIG_GLOBAL` of AFT's own doesn't
    // reach it, and would name another file than the one it opens.
    let environment = std::env::vars_os()
        .filter(|(key, _)| crate::sandbox_spawn::sandbox_base_environment_key(key))
        .collect::<Vec<_>>();
    let files = settings_files(&|args| {
        let mut git = git_command(root, args).ok()?;
        git.env_clear()
            .envs(environment.iter().map(|(key, value)| (key, value)))
            .env("PATH", crate::effective_path::effective_path());
        git.output_locked().ok()
    });
    profile
        .data_policy
        .read_allow
        .extend(files.into_iter().filter(|path| path.is_file()));
}

pub(super) fn in_repository(root: &Path) -> bool {
    root.ancestors()
        .any(|folder| folder.join(GIT_ENTRY).exists())
}

fn settings_files(git: &dyn Fn(&[&str]) -> Option<Output>) -> BTreeSet<PathBuf> {
    let text = |args: &[&str]| {
        git(args)
            .filter(|output| output.status.success())
            .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
    };
    let mut files = BTreeSet::new();
    // The usual places, also without a setting in them.
    for path in text(&["var", "GIT_CONFIG_GLOBAL"])
        .unwrap_or_default()
        .lines()
    {
        files.insert(PathBuf::from(path));
        if let Some(folder) = path.strip_suffix("/git/config") {
            let folder = Path::new(folder).join("git");
            files.extend(["ignore", "attributes"].map(|name| folder.join(name)));
        }
    }
    // Every file with a setting that counts here.
    let origins = text(&[
        "config",
        "--includes",
        "--show-origin",
        "--name-only",
        "--null",
        "--list",
    ])
    .unwrap_or_default();
    files.extend(
        origins
            .split('\0')
            .step_by(2)
            .filter_map(|origin| origin.strip_prefix("file:"))
            .map(PathBuf::from),
    );
    // The files that settings name. With `--path`, Git resolves `~` itself.
    let named = |keys: &str| {
        text(&[
            "config",
            "--includes",
            "--show-origin",
            "--path",
            "--null",
            "--get-regexp",
            keys,
        ])
    };
    // Git gives up on the whole query when one path names the home folder of an
    // account that doesn't exist, also for a conditional include it never opens.
    let named = named(r"^(include\.path|includeif\..*\.path|core\.(excludesfile|attributesfile))$")
        .or_else(|| named(r"^(include\.path|core\.(excludesfile|attributesfile))$"))
        .unwrap_or_default();
    let mut fields = named.split('\0');
    while let (Some(origin), Some(setting)) = (fields.next(), fields.next()) {
        let Some((key, value)) = setting.split_once('\n') else {
            continue;
        };
        let mut path = PathBuf::from(value);
        if key.starts_with("include") {
            let folder = origin
                .strip_prefix("file:")
                .and_then(|origin| Path::new(origin).parent());
            if let Some(folder) = folder {
                path = folder.join(path);
            }
        }
        // Git names a conditional include also where its condition doesn't hold.
        // One that counts and has settings is an origin above. One without any
        // may count or not, and tells a command nothing.
        if key.starts_with("includeif.")
            && !path.to_str().is_some_and(|path| {
                text(&["config", "--file", path, "--list"]).is_some_and(|list| list.is_empty())
            })
        {
            continue;
        }
        files.insert(path);
    }
    let machine_wide = ["ProgramFiles", "ProgramFiles(x86)", "ProgramW6432"]
        .into_iter()
        .filter_map(std::env::var_os)
        .map(PathBuf::from)
        .collect::<Vec<_>>();
    // A relative name lies in the checkout, which has rules of its own. Every
    // sandboxed program may read the programs' folders already, and only an
    // administrator could change that.
    files.retain(|path| {
        path.is_absolute()
            && !machine_wide
                .iter()
                .any(|folder| contains_resolved(path, folder))
    });
    files
}

fn query(root: &Path, args: &[&str]) -> Result<String, String> {
    let output = command(root, args)?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_owned());
    }
    String::from_utf8(output.stdout).map_err(|error| error.to_string())
}

fn command(root: &Path, args: &[&str]) -> Result<Output, String> {
    git_command(root, args)?
        .output_locked()
        .map_err(|error| error.to_string())
}

fn git_command(root: &Path, args: &[&str]) -> Result<Command, String> {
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
        .stderr(Stdio::piped());
    Ok(git)
}

#[cfg(test)]
#[path = "git_settings_tests.rs"]
mod tests;
