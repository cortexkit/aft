//! Folders outside the project that a `strict` launch may read.

use super::*;

/// A version manager may expose toolchain directories, not arbitrary home reads.
/// Canonicalization prevents a home-relative symlink from granting an outside tree.
pub(crate) fn allow_provider_path(plan: &mut SpawnPlan, path: Option<&str>) {
    let SpawnPlan::Launcher { profile, .. } = plan else {
        return;
    };
    if profile.mode != SandboxMode::Strict {
        return;
    }
    let Some(home) = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .and_then(|home| std::fs::canonicalize(home).ok())
    else {
        return;
    };
    let Some(path) = path else {
        return;
    };
    for entry in std::env::split_paths(path) {
        if !entry.is_absolute() || !entry.starts_with(&home) {
            continue;
        }
        let Ok(entry) = entry.canonicalize() else {
            continue;
        };
        if !entry.starts_with(&home) {
            continue;
        }
        push_strict_read(profile, entry);
    }
    profile.read_allow.sort_unstable();
    profile.read_allow.dedup();
}

fn push_strict_read(profile: &mut SandboxProfile, entry: PathBuf) {
    #[cfg(target_os = "linux")]
    {
        let intended = [IntendedReadGrant {
            path: entry,
            force_children: false,
            mandatory: false,
        }];
        let denies: Vec<_> = profile
            .read_deny
            .iter()
            .chain(&profile.data_policy.deny)
            .cloned()
            .collect();
        if let Ok(grants) = split_read_grants(&intended, &denies, &mut SecureReadDirectoryLister) {
            profile.read_allow.extend(grants);
        }
    }
    #[cfg(not(target_os = "linux"))]
    profile.read_allow.push(entry);
}

/// Open one installed folder for reading at `strict`. The other levels leave
/// such folders open. A folder that holds the whole home is never opened.
#[cfg(unix)]
pub(super) fn allow_strict_read(plan: &mut SpawnPlan, folder: &Path) {
    let SpawnPlan::Launcher { profile, .. } = plan else {
        return;
    };
    let home = std::env::var_os("HOME").and_then(|home| std::fs::canonicalize(home).ok());
    let Ok(folder) = folder.canonicalize() else {
        return;
    };
    if profile.mode == SandboxMode::Strict && !home.is_none_or(|home| home.starts_with(&folder)) {
        push_strict_read(profile, folder);
        profile.read_allow.sort_unstable();
        profile.read_allow.dedup();
    }
}
