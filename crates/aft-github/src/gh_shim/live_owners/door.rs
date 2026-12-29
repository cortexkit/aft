use super::{files, for_root, known, OwnerList, OwnerView, StatePaths};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

pub const DOOR_OWNERS_CHANGED: &str = crate::gh_shim::manifest_guard::POLICY_CHANGED;

/// A compact copy of the owner's decision basis, suitable for handing to the
/// outside supervisor without sending the repository list or using shell env.
#[derive(Deserialize, Serialize)]
pub struct DoorOwners {
    root: PathBuf,
    basis: [u8; 32],
    published: bool,
}

impl DoorOwners {
    pub fn capture() -> Option<Self> {
        Self::from_root(StatePaths::process_root())
    }

    fn from_root(root: PathBuf) -> Option<Self> {
        let basis = read_basis(&root)?;
        in_memory_is_published(&root).then_some(Self {
            root,
            basis,
            published: true,
        })
    }

    /// Catch updates that this daemon knows but hasn't been able to publish
    /// yet. The supervisor independently checks the published files at exec.
    pub fn check_for_unpublished_update(&mut self) {
        self.published = in_memory_is_published(&self.root);
    }

    pub fn is_current(&self) -> bool {
        self.published && read_basis(&self.root) == Some(self.basis)
    }
}

fn in_memory_is_published(root: &Path) -> bool {
    let daemon = for_root(root);
    let state = daemon.state();
    let (view, known) = known::of_files(&state.disk);
    let memory = basis(&state.view, &state.known);
    memory.is_some() && memory == basis(&view, &known)
}

fn read_basis(root: &Path) -> Option<[u8; 32]> {
    let (view, known) = known::of_files(&files::Disk::load(root));
    basis(&view, &known)
}

fn basis(view: &OwnerView, known: &known::Known) -> Option<[u8; 32]> {
    let current = match view {
        OwnerView::Undecided => None,
        OwnerView::Live(Some(list)) => Some(list.as_ref()),
        OwnerView::Live(None) => return None,
    };
    let remembered = match known {
        known::Known::Never => None,
        known::Known::List(list) => Some(list.as_ref()),
        known::Known::Lost => return None,
    };
    let names: BTreeSet<_> = remembered.into_iter().flat_map(OwnerList::names).collect();
    let current = current.map(|list| {
        let unusable: Vec<_> = list
            .unusable
            .iter()
            .map(|(repo, row)| (repo, &row.agent, &row.reason))
            .collect();
        (&list.owners, unusable)
    });
    let bytes = serde_json::to_vec(&(current, names)).ok()?;
    Some(*blake3::hash(&bytes).as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gh_door_owner_snapshot_uses_both_lists_without_pinning_the_generation() {
        let root = tempfile::tempdir().unwrap();
        let live = root.path().join(super::super::FILE_NAME);
        let list = |generation, repo: &str| {
            serde_json::json!({
                "format_version": 1,
                "generation": generation,
                "repositories": {(repo): "owner"},
            })
            .to_string()
        };
        std::fs::write(&live, list(1, "example/live")).unwrap();
        let before = DoorOwners::from_root(root.path().to_owned()).unwrap();
        std::fs::write(&live, list(2, "example/live")).unwrap();
        assert!(before.is_current());
        let known = root.path().join("gh-known-bots.json");
        std::fs::write(&known, list(3, "example/remembered")).unwrap();
        assert!(!before.is_current());
        let current = DoorOwners::from_root(root.path().to_owned()).unwrap();
        assert!(current.is_current());
        std::fs::write(&known, "not readable as an owner list").unwrap();
        assert!(!current.is_current());
        assert!(DoorOwners::from_root(root.path().to_owned()).is_none());
    }
}
