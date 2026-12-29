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
    published_basis: [u8; 32],
    daemon_basis: Option<[u8; 32]>,
}

impl DoorOwners {
    pub fn capture() -> Option<Self> {
        Self::from_root(StatePaths::process_root())
    }

    fn from_root(root: PathBuf) -> Option<Self> {
        let published_basis = read_basis(&root)?;
        let daemon_basis = published_daemon_basis(&root)?;
        Some(Self {
            root,
            published_basis,
            daemon_basis: Some(daemon_basis),
        })
    }

    /// Catch a change to this daemon's owners before handing the start over.
    /// The supervisor independently checks the published files at exec.
    pub fn check_daemon_view(&mut self) {
        self.daemon_basis = self
            .daemon_basis
            .filter(|&before| published_daemon_basis(&self.root) == Some(before));
    }

    pub fn is_current(&self) -> bool {
        self.daemon_basis.is_some() && read_basis(&self.root) == Some(self.published_basis)
    }
}

fn published_daemon_basis(root: &Path) -> Option<[u8; 32]> {
    let daemon = for_root(root);
    let state = daemon.state();
    let (view, known) = known::of_files(&state.disk);
    let memory = basis(&state.view, &state.known)?;
    // Compare with the last files observed by this daemon, not with the files
    // on disk now: another daemon may have published a newer list there.
    (basis(&view, &known) == Some(memory)).then_some(memory)
}

fn read_basis(root: &Path) -> Option<[u8; 32]> {
    let disk = files::Disk::load(root);
    let (view, known) = known::of_files(&disk);
    // The usual reader treats an unknown file version as undecided. A door
    // must not take that for a known absence, even with a readable older list.
    if matches!(view, OwnerView::Undecided) && disk.owners != files::Content::Absent {
        return None;
    }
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
        std::fs::write(&live, r#"{"format_version":999}"#).unwrap();
        assert!(DoorOwners::from_root(root.path().to_owned()).is_none());
        std::fs::write(&live, list(2, "example/live")).unwrap();
        std::fs::write(&known, "not readable as an owner list").unwrap();
        assert!(!current.is_current());
        assert!(DoorOwners::from_root(root.path().to_owned()).is_none());
    }

    #[test]
    fn gh_door_owner_snapshot_does_not_ignore_an_unpublished_owner() {
        let root = tempfile::tempdir().unwrap();
        let mut snapshot = DoorOwners::from_root(root.path().to_owned()).unwrap();
        let daemon = for_root(root.path());
        daemon.state().view = OwnerView::decode(
            br#"{"format_version":1,"generation":1,"repositories":{"example/project":"owner"}}"#,
        );
        assert!(DoorOwners::from_root(root.path().to_owned()).is_none());
        snapshot.check_daemon_view();
        assert!(!snapshot.is_current());
    }
}
