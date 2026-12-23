//! Finding the person's own `gh` behind AFT's entry on the `PATH`.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use crate::file_identity::{self, FileIdentity};

pub(super) fn executing_image() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|path| path.canonicalize().ok().or(Some(path)))
        .unwrap_or_else(|| PathBuf::from("unavailable"))
}

/// Where on the `PATH` the running program is found as `gh`.
pub(super) fn executing_image_path_positions(image: &Path) -> Vec<usize> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .enumerate()
        .filter_map(|(index, directory)| {
            gh_candidate_names()
                .iter()
                .any(|name| same_image(&directory.join(name), image))
                .then_some(index)
        })
        .collect()
}

pub(super) fn resolve_real_gh(executing_image: &Path) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    let shims_dir = crate::environment::non_empty_os_var("AFT_GH_SHIMS_DIR").map(PathBuf::from);
    resolve_real_gh_in_path(executing_image, &path, shims_dir.as_deref())
}

pub(super) fn resolve_real_gh_in_path(
    executing_image: &Path,
    path: &OsStr,
    shims_dir: Option<&Path>,
) -> Option<PathBuf> {
    std::env::split_paths(path).find_map(|directory| {
        if shims_dir.is_some_and(|shims_dir| same_directory(&directory, shims_dir)) {
            return None;
        }
        // A shell can inherit the entries of other AFT versions. Two of them
        // would start each other without end, because each skips only itself
        // and the entry of this shell.
        if cfg!(windows) && crate::pinned_executable::is_image_shims_dir(&directory) {
            return None;
        }
        gh_candidate_names().iter().find_map(|name| {
            let candidate = directory.join(name);
            (is_executable_file(&candidate) && !same_image(&candidate, executing_image))
                .then_some(candidate)
        })
    })
}

#[cfg(windows)]
fn gh_candidate_names() -> &'static [&'static str] {
    &["gh.exe", "gh.cmd", "gh.bat", "gh"]
}

#[cfg(not(windows))]
fn gh_candidate_names() -> &'static [&'static str] {
    &["gh"]
}

fn same_directory(left: &Path, right: &Path) -> bool {
    left == right
        || left
            .canonicalize()
            .ok()
            .zip(right.canonicalize().ok())
            .is_some_and(|(left, right)| left == right)
}

fn is_executable_file(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        return std::fs::metadata(path)
            .is_ok_and(|metadata| metadata.permissions().mode() & 0o111 != 0);
    }
    #[cfg(not(unix))]
    true
}

/// Whether two paths lead to one program. On Windows AFT's `gh.exe` is a hard
/// link to `aft.exe`: two paths, one file.
pub(super) fn same_image(left: &Path, right: &Path) -> bool {
    let left_canonical = left.canonicalize().ok();
    let right_canonical = right.canonicalize().ok();
    if left_canonical.is_some() && left_canonical == right_canonical {
        return true;
    }
    let identity = |path: &Path| match file_identity::metadata(path) {
        Ok((_, identity @ FileIdentity::Known { .. })) => Some(identity),
        _ => None,
    };
    identity(left).is_some_and(|left| identity(right) == Some(left))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn a_hard_link_to_the_running_program_is_not_the_persons_gh() {
        let directory = tempfile::tempdir().unwrap();
        let at = |path: &str| directory.path().join(path);
        for dir in ["stale", "upstream"] {
            fs::create_dir(at(dir)).unwrap();
        }
        let name = gh_candidate_names()[0];
        let image = at("aft-image");
        fs::write(&image, "image").unwrap();
        let mark = |path: &Path| {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
            }
            #[cfg(not(unix))]
            let _ = path;
        };
        mark(&image);
        fs::hard_link(&image, at("stale").join(name)).unwrap();
        let real = at("upstream").join(name);
        fs::write(&real, "image").unwrap();
        mark(&real);
        let path = std::env::join_paths([at("stale"), at("upstream")]).unwrap();
        assert_eq!(resolve_real_gh_in_path(&image, &path, None), Some(real));
    }

    #[cfg(windows)]
    #[test]
    fn the_entry_of_another_aft_version_is_not_the_persons_gh() {
        let directory = tempfile::tempdir().unwrap();
        let other = directory.path().join("task/io/startup-image/shims");
        let pinned = directory.path().join("run/aft-pinned-7-9/shims");
        let upstream = directory.path().join("upstream");
        for dir in [&other, &pinned, &upstream] {
            fs::create_dir_all(dir).unwrap();
            fs::write(dir.join("gh.exe"), dir.to_string_lossy().as_bytes()).unwrap();
        }
        let path = std::env::join_paths([&other, &pinned, &upstream]).unwrap();
        assert_eq!(
            resolve_real_gh_in_path(Path::new("aft.exe"), &path, None),
            Some(upstream.join("gh.exe"))
        );
    }
}
