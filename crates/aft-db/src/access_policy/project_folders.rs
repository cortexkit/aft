//! Read authority for the folders that the person approved for a main agent's
//! project. The caller asks for it only for that agent's own calls, with the
//! folders published for its session.
//!
//! The project registry is read once a minute. A folder that was taken out of
//! the project, or whose approval ended, is therefore closed again within
//! about a minute, also in an open session. A folder that was replaced is
//! closed for the next call: every policy checks the directory again.

use std::path::{Path, PathBuf};

use aft_base::dir_identity::{dir_identity, DirIdentity};

/// The `approved` folders that a policy built now may open for reading: each
/// is still the directory that was approved, reached without a link. A folder
/// that holds the home folder, and a filesystem root, never count: they would
/// open far more than a project. Nothing counts if the home folder is unknown.
pub fn readable(approved: &[(PathBuf, DirIdentity)], home: &Path) -> Vec<PathBuf> {
    if !home.is_absolute() {
        return Vec::new();
    }
    let home = super::policy_path(home);
    approved
        .iter()
        .filter_map(|(folder, expected)| {
            let resolved = super::policy_path(folder);
            (folder.is_absolute()
                && resolved == crate::path_identity::normalize_path(folder)
                && resolved.parent().is_some()
                && !home.starts_with(&resolved)
                && dir_identity(folder) == Some(*expected))
            .then_some(resolved)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_approved_directory_itself_below_the_home_folder_counts() {
        let temp = tempfile::tempdir().unwrap();
        let base = crate::access_policy::policy_path(temp.path());
        let home = base.join("home");
        let folder = home.join("work/library");
        std::fs::create_dir_all(&folder).unwrap();
        let entry = |path: &Path| (path.to_path_buf(), dir_identity(path).unwrap());
        let root = base.ancestors().last().unwrap().to_path_buf();
        let approved = [
            entry(&folder),
            entry(&home),
            entry(&base),
            (root.clone(), dir_identity(&root).unwrap_or_default()),
        ];
        assert_eq!(readable(&approved, &home), [folder.clone()]);
        assert_eq!(readable(&approved, Path::new("")), Vec::<PathBuf>::new());

        std::fs::rename(&folder, home.join("work/moved")).unwrap();
        assert!(readable(&approved, &home).is_empty(), "the folder is gone");
        std::fs::create_dir(&folder).unwrap();
        assert!(
            readable(&approved, &home).is_empty(),
            "another directory took its name"
        );
        #[cfg(unix)]
        {
            std::fs::remove_dir(&folder).unwrap();
            std::os::unix::fs::symlink(home.join("work/moved"), &folder).unwrap();
            assert!(
                readable(&approved, &home).is_empty(),
                "a link leads to the approved directory"
            );
        }
    }
}
