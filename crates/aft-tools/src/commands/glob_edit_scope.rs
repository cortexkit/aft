//! Which of the files a glob matched a glob edit may change.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::data_layer::read_fence::{self, ConfinedIgnoreRules, SEARCH_IGNORE_FILES};
use crate::project_walk::IgnoreFileAccess;

/// Remove from `matched` every file in `.git` or covered by the ignore rules
/// project walks follow, and return how many were removed.
///
/// The glob walk itself ignores nothing, so `**/*` would otherwise rewrite
/// Git's own files, build output, and installed packages, whose hard links
/// reach a store shared with other projects.
///
/// A second walk decides, because only a walk from the project root applies
/// the rules as the other tools do: it enters no ignored folder, and it does
/// not apply a rule that ignores the project root itself. It opens only the
/// folders that lead to a matched file.
pub(super) fn drop_ignored_files(project_root: &Path, matched: &mut Vec<PathBuf>) -> usize {
    // Compare resolved folders: the pattern can spell a folder through a link
    // or `..`. The file name stays as it is, so a link is judged by where the
    // link is.
    let mut folders: HashMap<PathBuf, PathBuf> = HashMap::new();
    let resolved: Vec<PathBuf> = matched
        .iter()
        .map(|path| {
            let folder = path.parent().unwrap_or_else(|| Path::new(""));
            let folder = folders.entry(folder.to_path_buf()).or_insert_with(|| {
                std::fs::canonicalize(folder).unwrap_or_else(|_| folder.to_path_buf())
            });
            folder.join(path.file_name().unwrap_or_default())
        })
        .collect();

    let project_root =
        std::fs::canonicalize(project_root).unwrap_or_else(|_| project_root.to_path_buf());
    let mut roots: HashMap<PathBuf, HashSet<PathBuf>> = HashMap::new();
    for folder in folders.values() {
        let root = walk_root(&project_root, folder);
        let needed = roots.entry(root.clone()).or_default();
        for ancestor in folder.ancestors() {
            if ancestor == root || !needed.insert(ancestor.to_path_buf()) {
                break;
            }
        }
    }
    let mut editable = HashSet::new();
    for (root, folders) in roots {
        walk(&root, folders, &mut editable);
    }

    let before = matched.len();
    let mut resolved = resolved.iter();
    matched.retain(|_| {
        resolved
            .next()
            .is_some_and(|resolved| editable.contains(resolved))
    });
    before - matched.len()
}

/// Where the walk that reaches `folder` starts: the project root, or for a
/// folder outside the project the top of the repository holding it.
fn walk_root(project_root: &Path, folder: &Path) -> PathBuf {
    if folder.starts_with(project_root) {
        return project_root.to_path_buf();
    }
    let outside_git = folder
        .ancestors()
        .filter(|ancestor| ancestor.file_name().is_some_and(is_git_entry))
        .last()
        .and_then(Path::parent)
        .unwrap_or(folder);
    outside_git
        .ancestors()
        .find(|ancestor| ancestor.join(".git").exists())
        .unwrap_or(outside_git)
        .to_path_buf()
}

fn is_git_entry(name: &std::ffi::OsStr) -> bool {
    name.eq_ignore_ascii_case(".git")
}

/// Add every file directly in `root` or in one of `folders` that the ignore
/// rules admit.
fn walk(root: &Path, folders: HashSet<PathBuf>, editable: &mut HashSet<PathBuf>) {
    let mut builder = crate::project_walk::GuardedWalkBuilder::new(root);
    // Hidden files stay editable: `.github/**` is ordinary project content.
    builder.as_mut().same_file_system(true).hidden(false);
    let access = if read_fence::active() {
        IgnoreFileAccess::Fenced
    } else {
        IgnoreFileAccess::Allowed
    };
    let confined = ConfinedIgnoreRules::current(SEARCH_IGNORE_FILES);
    crate::context::apply_project_ignore_rules(&mut builder, root, access).filter_entry(
        move |entry| {
            if entry.depth() == 0 {
                return true;
            }
            let is_dir = entry.file_type().is_some_and(|kind| kind.is_dir());
            !is_git_entry(entry.file_name())
                && (!is_dir || folders.contains(entry.path()))
                && !crate::project_walk::has_linked_ignore_file(entry)
                && !confined
                    .as_ref()
                    .is_some_and(|rules| rules.is_ignored(entry.path(), is_dir))
        },
    );
    for entry in builder.build().filter_map(Result::ok) {
        crate::tool_progress::report();
        if !entry.file_type().is_some_and(|kind| kind.is_dir()) {
            editable.insert(entry.into_path());
        }
    }
}
