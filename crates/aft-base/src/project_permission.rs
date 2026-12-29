//! Project identity facts shared by saved program grants and filter trust.
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub fn registered_id(id: Option<&str>) -> Option<&str> {
    id.filter(|id| !id.is_empty() && !id.starts_with("pj-implicit1-"))
}

#[derive(Debug, Default)]
pub struct ProjectIndex {
    roots: BTreeMap<String, BTreeMap<PathBuf, Vec<PathBuf>>>,
}

impl ProjectIndex {
    pub fn add_root(&mut self, id: &str, root: PathBuf, replaced_roots: Vec<PathBuf>) {
        if let Some(id) = registered_id(Some(id)) {
            self.roots
                .entry(id.to_owned())
                .or_default()
                .entry(root)
                .or_default()
                .extend(replaced_roots);
        }
    }

    fn owners<'a, 'p>(&'a self, path: &'p Path) -> impl Iterator<Item = &'a str> + 'p
    where
        'a: 'p,
    {
        self.roots.iter().filter_map(move |(id, roots)| {
            (roots.contains_key(path)
                || roots
                    .values()
                    .any(|older| older.iter().any(|old| old == path)))
            .then_some(id.as_str())
        })
    }

    pub fn legacy_owner(&self, path: &Path) -> Option<&str> {
        let mut owners = self.owners(path);
        owners.next().filter(|_| owners.next().is_none())
    }

    pub fn names_root(&self, id: &str, path: &Path) -> bool {
        self.owners(path).any(|owner| owner == id)
    }

    pub fn current_root(&self, id: &str, saved: &Path) -> Option<&Path> {
        let roots = self.roots.get(id)?;
        if let Some((root, _)) = roots.get_key_value(saved) {
            return Some(root);
        }
        let mut successors = roots
            .iter()
            .filter(|(_, older)| older.iter().any(|old| old == saved));
        if let Some((root, _)) = successors.next() {
            return successors.next().is_none().then_some(root.as_path());
        }
        (roots.len() == 1).then(|| roots.keys().next().unwrap().as_path())
    }
}

#[derive(Debug)]
pub enum ProjectLookup {
    Standalone,
    Unavailable,
    Resolved {
        id: Option<String>,
        worktree_of: Option<PathBuf>,
        index: ProjectIndex,
    },
}

impl ProjectLookup {
    pub fn id(&self) -> Option<&str> {
        match self {
            Self::Resolved { id, .. } => registered_id(id.as_deref()),
            _ => None,
        }
    }

    pub fn worktree_of(&self) -> Option<&Path> {
        match self {
            Self::Resolved { worktree_of, .. } if self.id().is_some() => worktree_of.as_deref(),
            _ => None,
        }
    }

    pub fn names_root(&self, path: &Path) -> bool {
        matches!(self, Self::Resolved { index, .. }
            if self.id().is_some_and(|id| index.names_root(id, path)))
    }

    pub fn legacy_binding(&self, saved: &Path, id: Option<&str>) -> Option<&str> {
        let Self::Resolved { index, .. } = self else {
            return None;
        };
        let current = self.id()?;
        (registered_id(id).is_none() && index.legacy_owner(saved) == Some(current))
            .then_some(current)
    }

    /// Identity check only. Callers still enforce their root and worktree rules.
    pub fn permits(&self, saved: &Path, id: Option<&str>) -> bool {
        match self {
            Self::Unavailable => false,
            Self::Standalone => true,
            Self::Resolved { index, .. } => match (self.id(), registered_id(id)) {
                (Some(current), Some(saved)) => current == saved,
                (Some(_), None) => self.legacy_binding(saved, id).is_some(),
                (None, Some(_)) => false,
                (None, None) => index.owners(saved).next().is_none(),
            },
        }
    }
}
