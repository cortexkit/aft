//! The compiled ignore rules of a project, with a nested repository's own
//! rules kept apart.

use std::path::{Path, PathBuf};

use ignore::gitignore::{Gitignore, Glob};
use ignore::Match;

/// A project's ignore rules, judged as the index scan judges them. Git's rules
/// stop at a nested repository: inside one, only its own `.gitignore` files
/// and the global excludes file apply, beside the `.ignore` and `.aftignore`
/// files of every folder above.
#[derive(Clone, Debug)]
#[doc(hidden)]
pub struct IgnoreMatcher {
    /// The rules outside every nested repository.
    project: Gitignore,
    /// The rules inside each nested repository, the deepest first.
    nested: Vec<(PathBuf, Gitignore)>,
}

impl From<Gitignore> for IgnoreMatcher {
    fn from(project: Gitignore) -> Self {
        Self {
            project,
            nested: Vec::new(),
        }
    }
}

impl IgnoreMatcher {
    pub(super) fn new(project: Gitignore, nested: Vec<(PathBuf, Gitignore)>) -> Self {
        Self { project, nested }
    }

    /// The folder the rules were built for.
    pub fn path(&self) -> &Path {
        self.project.path()
    }

    #[doc(hidden)]
    pub fn num_ignores(&self) -> u64 {
        self.rules().map(Gitignore::num_ignores).sum()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.rules().all(|rules| rules.num_ignores() == 0)
    }

    fn rules(&self) -> impl Iterator<Item = &Gitignore> {
        std::iter::once(&self.project).chain(self.nested.iter().map(|(_, rules)| rules))
    }

    /// As [`Gitignore::matched_path_or_any_parents`].
    pub fn matched_path_or_any_parents(&self, path: &Path, is_dir: bool) -> Match<&Glob> {
        let (mut path, mut is_dir) = (path, is_dir);
        // The repository's own folder is judged by the rules around it.
        while let Some((repository, rules)) = self
            .nested
            .iter()
            .find(|(repository, _)| path != repository && path.starts_with(repository))
        {
            while path != repository {
                match rules.matched(path, is_dir) {
                    Match::None => {}
                    matched => return matched,
                }
                is_dir = true;
                let Some(parent) = path.parent() else {
                    return Match::None;
                };
                path = parent;
            }
        }
        self.project.matched_path_or_any_parents(path, is_dir)
    }
}
