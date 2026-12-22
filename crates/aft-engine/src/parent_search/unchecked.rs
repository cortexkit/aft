//! Paths below a parent folder that changed since the last walk for
//! repositories began, and lie outside every repository that walk found. A
//! new repository may be at or below each one, so queries name them as gaps
//! until a walk that began after the change ends.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use super::{passes_over, Discovery, MAX_DISCOVERY_DEPTH};

/// Past this many paths the whole parent folder counts as changed.
const MAX_PATHS: usize = 64;

#[derive(Default)]
pub(super) struct Unchecked {
    /// Each path with the number of its latest note.
    paths: HashMap<PathBuf, u64>,
    notes: u64,
}

impl Unchecked {
    /// Records that something at or below `path` in `root` changed.
    pub(super) fn note(&mut self, root: &Path, path: PathBuf) {
        self.notes += 1;
        let full = self.paths.len() >= MAX_PATHS && !self.paths.contains_key(&path);
        if full || self.paths.contains_key(root) || path == root {
            self.paths.clear();
            self.paths.insert(root.to_path_buf(), self.notes);
        } else {
            self.paths.insert(path, self.notes);
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.paths.is_empty()
    }

    /// Taken before a walk begins and passed to [`Self::settle`] after it.
    pub(super) fn mark(&self) -> u64 {
        self.notes
    }

    /// Forgets what the walk that began at `mark` has looked at: every path
    /// noted before it, and every path in a repository it found. A path noted
    /// while the walk ran may have changed behind it and stays.
    pub(super) fn settle(&mut self, mark: u64, discovery: &Discovery) {
        self.paths
            .retain(|path, note| *note > mark && !in_repository(discovery, path));
    }

    pub(super) fn paths(&self) -> Vec<PathBuf> {
        let mut paths = self.paths.keys().cloned().collect::<Vec<_>>();
        paths.sort();
        paths
    }
}

fn repositories(discovery: Option<&Discovery>) -> impl Iterator<Item = &PathBuf> {
    discovery
        .into_iter()
        .flat_map(|found| found.children.iter().chain(&found.skipped))
}

fn in_repository(discovery: &Discovery, path: &Path) -> bool {
    repositories(Some(discovery)).any(|repository| path.starts_with(repository))
}

/// The highest folder or file that a change at `path` may have turned into, or
/// made part of, a repository `discovery` does not know. `None` when the
/// change cannot have done that: it is in a known repository, or where the
/// walk never looks.
pub(super) fn changed_outside(
    root: &Path,
    discovery: Option<&Discovery>,
    path: &Path,
) -> Option<PathBuf> {
    let relative = path.strip_prefix(root).ok()?;
    if repositories(discovery).any(|repository| path.starts_with(repository)) {
        return None;
    }
    let mut prefix = root.to_path_buf();
    for (depth, component) in relative.components().enumerate() {
        let name = component.as_os_str();
        if depth >= MAX_DISCOVERY_DEPTH || passes_over(name) {
            // `git init` in a folder that holds known repositories makes that
            // folder one. In the parent folder itself it does not matter
            // here: a parent folder is never a repository.
            return (name == ".git" && depth > 0).then_some(prefix);
        }
        prefix.push(name);
        // A folder that holds a known repository was looked at; what changed
        // is further down. An event for such a folder itself says nothing
        // about new repositories.
        if !repositories(discovery).any(|repository| repository.starts_with(&prefix)) {
            return Some(prefix);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn discovery(root: &Path, children: &[&str], skipped: &[&str]) -> Discovery {
        let at = |paths: &[&str]| paths.iter().map(|path| root.join(path)).collect();
        Discovery {
            root: root.to_path_buf(),
            children: at(children),
            skipped: at(skipped),
            outside: Vec::new(),
            outside_limit_reached: false,
            entry_limit_reached: false,
        }
    }

    #[test]
    fn a_change_is_reduced_to_the_highest_path_that_may_be_a_new_repository() {
        let root = Path::new("/projects");
        let found = discovery(root, &["app", "group/one"], &["over-cap"]);
        let changed = |path: &str| {
            changed_outside(root, Some(&found), &root.join(path))
                .map(|path| path.strip_prefix(root).unwrap().to_path_buf())
        };
        for (path, expected) in [
            ("new/src/lib.rs", Some("new")),
            ("new", Some("new")),
            ("new/.git/HEAD", Some("new")),
            ("notes.md", Some("notes.md")),
            ("group/two/src/lib.rs", Some("group/two")),
            ("group/.git/HEAD", Some("group")),
            // Known repositories, served or not.
            ("app/src/lib.rs", None),
            ("group/one/src/lib.rs", None),
            ("over-cap/src/lib.rs", None),
            // Where the walk never looks.
            (".cache/new/.git/HEAD", None),
            ("node_modules/pkg/index.js", None),
            ("group/.DS_Store", None),
            (".git/HEAD", None),
            // The folder itself.
            ("", None),
            ("group", None),
        ] {
            assert_eq!(changed(path), expected.map(PathBuf::from), "{path}");
        }
        let elsewhere = Path::new("/elsewhere/new");
        assert_eq!(changed_outside(root, Some(&found), elsewhere), None);
        // Before the first walk ends nothing is known yet.
        assert_eq!(
            changed_outside(root, None, &root.join("app/src/lib.rs")),
            Some(root.join("app"))
        );
    }

    #[test]
    fn a_walk_settles_only_what_changed_before_it_began() {
        let root = Path::new("/projects");
        let mut unchecked = Unchecked::default();
        for name in ["before", "again"] {
            unchecked.note(root, root.join(name));
        }
        let mark = unchecked.mark();
        for name in ["again", "behind", "found"] {
            unchecked.note(root, root.join(name));
        }
        unchecked.settle(mark, &discovery(root, &["found"], &[]));
        assert_eq!(unchecked.paths(), [root.join("again"), root.join("behind")]);
    }

    #[test]
    fn many_changed_paths_become_the_whole_folder() {
        let root = Path::new("/projects");
        let mut unchecked = Unchecked::default();
        for index in 0..=MAX_PATHS {
            unchecked.note(root, root.join(format!("entry-{index}")));
        }
        assert_eq!(unchecked.paths(), [root]);
        // A later change keeps it past a walk that began before that change.
        let mark = unchecked.mark();
        unchecked.note(root, root.join("late"));
        unchecked.settle(mark, &discovery(root, &[], &[]));
        assert_eq!(unchecked.paths(), [root]);
        unchecked.settle(unchecked.mark(), &discovery(root, &[], &[]));
        assert!(unchecked.is_empty());
    }
}
