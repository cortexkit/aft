//! The change stamp of a project's `.git` entry.

use std::io;
use std::path::Path;
use std::time::SystemTime;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GitEntryKind {
    Missing,
    File,
    Directory,
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct GitEntrySignature {
    kind: GitEntryKind,
    /// When the entry last changed. For a `.git` folder this is the time of
    /// its `config` file: every commit creates and removes files directly in
    /// the folder, which changes the folder's own time but not the layout.
    modified: Option<SystemTime>,
    /// A `.git` entry replaced within one tick of the filesystem clock keeps
    /// its kind and modification time; only its identity shows that it is a
    /// different entry.
    identity: crate::file_identity::FileIdentity,
}

/// What tells whether the remembered layout of `project_root` still holds.
pub(super) fn git_entry_signature(project_root: &Path) -> GitEntrySignature {
    match crate::file_identity::symlink_metadata(&project_root.join(".git")) {
        Ok((metadata, identity)) if metadata.file_type().is_dir() => GitEntrySignature {
            kind: GitEntryKind::Directory,
            // A repository deleted and made again can get the same folder
            // identity, but not the same `config` time.
            modified: std::fs::symlink_metadata(project_root.join(".git").join("config"))
                .and_then(|config| config.modified())
                .or_else(|_| metadata.modified())
                .ok(),
            identity,
        },
        Ok((metadata, identity)) => GitEntrySignature {
            kind: if metadata.file_type().is_file() {
                GitEntryKind::File
            } else {
                GitEntryKind::Other
            },
            modified: metadata.modified().ok(),
            identity,
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => GitEntrySignature {
            kind: GitEntryKind::Missing,
            modified: None,
            identity: crate::file_identity::FileIdentity::Unavailable,
        },
        Err(_) => GitEntrySignature {
            kind: GitEntryKind::Other,
            modified: None,
            identity: crate::file_identity::FileIdentity::Unavailable,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set_modified(path: &Path, seconds: i64) {
        filetime::set_file_mtime(path, filetime::FileTime::from_unix_time(seconds, 0)).unwrap();
    }

    #[test]
    fn only_a_change_of_the_repository_itself_changes_the_signature() {
        let root = tempfile::tempdir().unwrap();
        let git = root.path().join(".git");
        let config = git.join("config");
        std::fs::create_dir(&git).unwrap();
        std::fs::write(&config, "[core]\n\tbare = false\n").unwrap();
        set_modified(&config, 1_000);
        set_modified(&git, 1_000);
        let before = git_entry_signature(root.path());

        // What a commit does: `index.lock` and others come and go.
        std::fs::write(git.join("index"), "").unwrap();
        set_modified(&git, 2_000);
        assert_eq!(git_entry_signature(root.path()), before);

        set_modified(&config, 2_000);
        let configured = git_entry_signature(root.path());
        assert_ne!(configured, before);

        std::fs::remove_dir_all(&git).unwrap();
        assert_ne!(git_entry_signature(root.path()), configured);
        std::fs::write(&git, "gitdir: elsewhere\n").unwrap();
        assert_ne!(git_entry_signature(root.path()), configured);
    }

    #[test]
    fn a_folder_without_config_is_judged_by_its_own_time() {
        let root = tempfile::tempdir().unwrap();
        let git = root.path().join(".git");
        std::fs::create_dir(&git).unwrap();
        set_modified(&git, 1_000);
        let before = git_entry_signature(root.path());
        set_modified(&git, 2_000);
        assert_ne!(git_entry_signature(root.path()), before);
    }
}
