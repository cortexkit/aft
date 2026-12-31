//! The ignore rules a checkout's scan reads from outside the checkout.
//!
//! No watcher reports a change to them as a change of the checkout's files,
//! and most of them are not watched at all, so their stats are compared
//! instead.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Enough of a file's stat to tell that it was replaced or written.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Stamp {
    len: u64,
    modified: Option<SystemTime>,
    /// Inode and change time, where the system has them.
    identity: (u64, i64, i64),
}

impl Stamp {
    fn read(path: &Path) -> Option<Self> {
        let metadata = std::fs::metadata(path).ok()?;
        #[cfg(unix)]
        let identity = {
            use std::os::unix::fs::MetadataExt;
            (metadata.ino(), metadata.ctime(), metadata.ctime_nsec())
        };
        #[cfg(not(unix))]
        let identity = (0, 0, 0);
        Some(Self {
            len: metadata.len(),
            modified: metadata.modified().ok(),
            identity,
        })
    }
}

/// Which rule files apply to a root from outside it, and their stats.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct OutsideRules {
    files: Vec<(PathBuf, Option<Stamp>)>,
    /// Folders at or above the root that make it part of a repository, which
    /// decides whether `.gitignore` files above the root count.
    repositories: Vec<PathBuf>,
}

impl OutsideRules {
    pub(super) fn read(root: &Path) -> Self {
        let mut paths = Vec::new();
        paths.extend(ignore::gitignore::gitconfig_excludes_path());
        let repositories = root
            .ancestors()
            .filter(|folder| {
                folder.join(".git").symlink_metadata().is_ok() || folder.join(".jj").is_dir()
            })
            .map(Path::to_path_buf)
            .collect::<Vec<_>>();
        paths.extend(repositories.first().and_then(|root| exclude_file(root)));
        for folder in root.ancestors().skip(1) {
            paths.extend([".gitignore", ".ignore", ".aftignore"].map(|name| folder.join(name)));
        }
        Self {
            files: paths
                .into_iter()
                .map(|path| {
                    let stamp = Stamp::read(&path);
                    (path, stamp)
                })
                .collect(),
            repositories,
        }
    }
}

/// The `info/exclude` file of the repository checked out at `root`: for a
/// linked worktree, the one in the folder it shares with the main checkout.
fn exclude_file(root: &Path) -> Option<PathBuf> {
    let marker = root.join(".git");
    let git_dir = if marker.is_dir() {
        marker
    } else {
        let text = crate::bounded_io::read_content_to_string(&marker).ok()?;
        root.join(text.strip_prefix("gitdir:")?.trim())
    };
    let common = match crate::bounded_io::read_content_to_string(git_dir.join("commondir")) {
        Ok(common) => git_dir.join(common.trim()),
        Err(_) => git_dir,
    };
    Some(common.join("info/exclude"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_changed_rule_file_outside_the_root_is_noticed() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let root = base.join("project");
        std::fs::create_dir(&root).unwrap();
        let mut last = OutsideRules::read(&root);
        assert_eq!(OutsideRules::read(&root), last, "nothing changed");
        let mut expect_change = |what: &str| {
            let now = OutsideRules::read(&root);
            assert_ne!(now, last, "{what}");
            last = now;
        };
        std::fs::write(base.join(".gitignore"), "a\n").unwrap();
        expect_change("a parent folder's rules appear");
        std::fs::write(base.join(".gitignore"), "bb\n").unwrap();
        expect_change("a parent folder's rules change");
        std::fs::create_dir_all(root.join(".git/info")).unwrap();
        expect_change("the root becomes a repository");
        std::fs::write(root.join(".git/info/exclude"), "c\n").unwrap();
        expect_change("the repository's own exclude file appears");
    }

    #[test]
    fn a_linked_worktree_uses_the_shared_exclude_file() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let admin = base.join("main/.git/worktrees/linked");
        std::fs::create_dir_all(&admin).unwrap();
        std::fs::write(admin.join("commondir"), "../..\n").unwrap();
        let linked = base.join("linked");
        std::fs::create_dir(&linked).unwrap();
        std::fs::write(
            linked.join(".git"),
            format!("gitdir: {}\n", admin.display()),
        )
        .unwrap();
        let shared = base.join("main/.git/info");
        std::fs::create_dir(&shared).unwrap();
        std::fs::write(shared.join("exclude"), "a\n").unwrap();
        assert_eq!(
            std::fs::canonicalize(exclude_file(&linked).unwrap()).unwrap(),
            shared.join("exclude")
        );
    }
}
