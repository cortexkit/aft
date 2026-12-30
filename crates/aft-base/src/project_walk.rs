//! Shared project-walk ignore policy.

use std::path::Path;

mod bounded_ignores;
pub use bounded_ignores::BoundedIgnoreRules;
mod guarded;
pub use guarded::{GuardedWalkBuilder, WalkGuard};

pub trait ProjectWalkBuilder {
    fn ignore_builder(&mut self) -> &mut ignore::WalkBuilder;
}

impl ProjectWalkBuilder for ignore::WalkBuilder {
    fn ignore_builder(&mut self) -> &mut ignore::WalkBuilder {
        self
    }
}

impl ProjectWalkBuilder for GuardedWalkBuilder {
    fn ignore_builder(&mut self) -> &mut ignore::WalkBuilder {
        self.as_mut()
    }
}

/// Whether a traversal may open ignore files for the current request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IgnoreFileAccess {
    Allowed,
    Fenced,
}

/// True when `entry` is a directory below the walk root that is itself a
/// nested linked worktree of this repository, which the walk must prune.
/// Shared by every walker built on the project walk; the depth check keeps
/// an explicitly named root (depth 0) admitted.
pub fn is_nested_worktree_entry(
    entry: &ignore::DirEntry,
    worktrees: &crate::project_content::NestedWorktreeBoundary,
) -> bool {
    entry.depth() > 0
        && entry
            .file_type()
            .as_ref()
            .is_some_and(std::fs::FileType::is_dir)
        && worktrees.is_nested_worktree_root(entry.path())
}

/// The ignore files that walks read in each folder.
const IGNORE_FILE_NAMES: [&str; 3] = [".gitignore", ".ignore", ".aftignore"];

/// Whether an ignore file in `folder` is a link to a network share that nobody
/// chose. A walker opens these files by itself and would sign in there.
fn links_ignore_rules(folder: &Path) -> bool {
    crate::network_share::rule_applies()
        && IGNORE_FILE_NAMES.iter().any(|name| {
            let file = folder.join(name);
            // The folder is known already, so only the file can be a link.
            file.symlink_metadata()
                .is_ok_and(|metadata| metadata.file_type().is_symlink())
                && !crate::network_share::project_may_name(&file)
        })
}

/// Whether a folder directly in `folder` [links its ignore rules](links_ignore_rules).
fn holds_linked_ignore_rules(folder: &Path) -> bool {
    crate::network_share::rule_applies()
        && std::fs::read_dir(folder).is_ok_and(|entries| {
            let guard = WalkGuard::for_root(folder);
            entries.flatten().any(|entry| {
                !guard.prunes(&entry.path())
                    && entry.file_type().is_ok_and(|kind| kind.is_dir())
                    && links_ignore_rules(&entry.path())
            })
        })
}

/// Whether a walk that starts at `walk_root` may let the walker read ignore
/// files: none that it opens at once is a link to a network share.
pub fn may_read_ignore_files(walk_root: &Path) -> bool {
    !crate::network_share::rule_applies()
        || !walk_root.ancestors().any(links_ignore_rules) && !holds_linked_ignore_rules(walk_root)
}

/// For the scan of the shared store, which has no entries of this walker:
/// whether it must leave the ignore files in `folder` alone. At the root of the
/// walk that is the opposite of [`may_read_ignore_files`], and below it the
/// same as [`has_linked_ignore_file`].
pub fn leaves_ignore_files(folder: &Path, is_root: bool) -> bool {
    if is_root {
        !may_read_ignore_files(folder)
    } else {
        holds_linked_ignore_rules(folder)
    }
}

/// Whether a walk must stay out of the folder `entry`, because reading the
/// ignore files of a folder in it would reach a network share. The walker opens
/// the ignore files of every folder it finds, also of one that a filter turns
/// down, so the folder around such a folder has to be left out. Every walker
/// that reads ignore files asks this before it goes into a folder, most of them
/// through [`walk_leaves_out`].
pub fn has_linked_ignore_file(entry: &ignore::DirEntry) -> bool {
    entry.depth() > 0
        && entry
            .file_type()
            .as_ref()
            .is_some_and(std::fs::FileType::is_dir)
        && holds_linked_ignore_rules(entry.path())
}

/// Whether a project walk must stay out of the folder `entry`: a
/// [nested worktree](is_nested_worktree_entry), or a folder that
/// [has a linked ignore file](has_linked_ignore_file).
pub fn walk_leaves_out(
    entry: &ignore::DirEntry,
    worktrees: &crate::project_content::NestedWorktreeBoundary,
) -> bool {
    is_nested_worktree_entry(entry, worktrees) || has_linked_ignore_file(entry)
}

/// Apply the ignore rules every AFT project traversal honours to `builder`.
///
/// This is the one definition the project walkers share (search index build
/// and refresh, semantic collection, grep/glob fallback, call graph, inspect
/// scans, views membership, LSP applicability and ignore-file discovery), so
/// a folder is indexed the same way whether or not it is a git repository:
///
/// - `.gitignore` files at the walk root, below it, and in its ancestors;
/// - `.aftignore` files, layered on top with higher precedence;
/// - Git's global excludes file (`core.excludesFile`);
/// - `.git/info/exclude`, which only exists inside a repository.
///
/// The `ignore` crate applies the git-family sources only inside a repository
/// unless `require_git` is off. Inside a git or jj work tree the crate default
/// is kept, so git roots walk exactly as they always have (including where a
/// nested repository starts its own rule scope). In a folder that is not a
/// repository it is switched off so `.gitignore` files and the global excludes
/// file still apply, matching the shared matcher that filters watcher events
/// (the shared ignore-input matcher), which reads both regardless of
/// git. `.git/info/exclude` has nothing to contribute there.
///
/// Call it after `standard_filters`, which would otherwise reset these flags.
///
/// When an ignore file at the walk root is a link to a network share, or one in
/// a folder around or directly in it, the walk reads no ignore files at all.
pub fn apply_project_ignore_rules<'a, B: ProjectWalkBuilder>(
    builder: &'a mut B,
    walk_root: &Path,
    access: IgnoreFileAccess,
) -> &'a mut B {
    if access == IgnoreFileAccess::Fenced
        || crate::project_content::has_closed_cortexkit_ancestor(walk_root)
        || !may_read_ignore_files(walk_root)
    {
        // Ignore files can themselves be symlinks to another checkout. A
        // confined walk or a walk below a closed data folder loads its own
        // checked ignore rules instead of the walker's automatic sources.
        builder
            .ignore_builder()
            .ignore(false)
            .git_ignore(false)
            .git_global(false)
            .git_exclude(false)
            .parents(false)
            .require_git(false);
        return builder;
    }
    builder
        .ignore_builder()
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .add_custom_ignore_filename(".aftignore")
        .require_git(is_inside_vcs_work_tree(walk_root));
    builder
}

/// Whether `path` or one of its ancestors holds `.git` (a directory, or the
/// file a linked worktree or submodule uses) or `.jj`. This is the same test
/// the `ignore` crate uses to decide that git rules apply, run on the same
/// canonical ancestors it inspects, so keeping `require_git` on exactly when
/// this is true leaves the crate's own decision unchanged for git roots.
fn is_inside_vcs_work_tree(path: &Path) -> bool {
    let absolute = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    absolute
        .ancestors()
        .any(|dir| dir.join(".git").exists() || dir.join(".jj").exists())
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::ffi::CString;
    use std::io::Read;
    use std::os::fd::FromRawFd;
    use std::os::unix::ffi::OsStrExt;

    #[test]
    fn fenced_walk_does_not_open_ignore_files() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join(".git")).unwrap();
        std::fs::write(root.path().join("visible.rs"), "fn visible() {}\n").unwrap();
        // Kernel open notifications distinguish not reading an ignore file from
        // reading it and then disregarding its rules.
        let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        assert!(fd >= 0, "{}", std::io::Error::last_os_error());
        let mut events = unsafe { std::fs::File::from_raw_fd(fd) };
        for name in [".ignore", ".gitignore", ".aftignore"] {
            let path = root.path().join(name);
            std::fs::write(&path, "visible.rs\n").unwrap();
            let path = CString::new(path.as_os_str().as_bytes()).unwrap();
            let watch = unsafe { libc::inotify_add_watch(fd, path.as_ptr(), libc::IN_OPEN) };
            assert!(watch >= 0, "{}", std::io::Error::last_os_error());
        }
        let mut builder = ignore::WalkBuilder::new(root.path());
        let paths = apply_project_ignore_rules(&mut builder, root.path(), IgnoreFileAccess::Fenced)
            .build()
            .map(|entry| entry.unwrap().into_path())
            .collect::<Vec<_>>();
        assert!(paths.contains(&root.path().join("visible.rs")));
        let mut buffer = [0_u8; 1024];
        assert_eq!(
            events.read(&mut buffer).unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        // Check the observer itself: a deliberate open must produce an event.
        drop(std::fs::File::open(root.path().join(".gitignore")).unwrap());
        assert!(events.read(&mut buffer).unwrap() > 0);
    }
}
