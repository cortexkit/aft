//! The list of GitHub commands for bots that comes with AFT.
//!
//! It says which `gh` commands exist for bots and who runs each one: the bot
//! (`governed`), the person (`admin`) or the real `gh` without either
//! (`mechanical`). It is in force while Service Connections decides who owns a
//! repository. Otherwise no list is, and the shim refuses every write.
//!
//! The list has no number that must rise. Another version of AFT carries
//! another list, and the person may install a newer or an older AFT at any
//! time, so a saved copy is known by the digest of its bytes.

use std::sync::{Arc, LazyLock};

use super::live_owners::{OwnerSource, OwnerView};
use super::*;
use crate::gh_shim_speech::model::PolicySnapshot;

pub(super) mod texts;

const TEXT: &str = include_str!("command_list.json");
/// Marks a saved copy of this list. Older versions of AFT also saved lists that
/// were downloaded and signed; those have another mark and count no more.
const ARTIFACT_ID: &str = "aft-command-list";
/// The classifier admits some commands only from a certain version of the list
/// on. The built-in list comes with the classifier it was written for, so it
/// always counts as the newest of those versions. Raise it with the newest one;
/// a test fails while a listed command isn't admitted.
const CLASSIFIER_VERSION: u64 = 34;

/// One list, as read and as the exact bytes its digest names.
struct CommandList {
    manifest: Manifest,
    snapshot: PolicySnapshot,
}

/// The fields of the file. Owners are not one of them, so any in it are ignored.
#[derive(Deserialize)]
struct Document {
    #[serde(default)]
    detectors: Detectors,
    tiers: BTreeMap<Tier, Vec<TupleDecl>>,
    api_rules: Vec<ApiRule>,
    canonicalization: BTreeMap<String, Canonicalization>,
    #[serde(default)]
    worker_reads: Vec<TupleDecl>,
}

impl CommandList {
    fn own(text: &str) -> Self {
        let bytes = text.as_bytes().to_vec();
        Self {
            // The file is part of the program and a test reads it, so a program
            // that starts has a valid one.
            manifest: parse(&bytes, true).expect("the built-in command list is valid"),
            snapshot: PolicySnapshot {
                artifact_id: ARTIFACT_ID.into(),
                // Older versions of AFT expect a positive number here.
                version: 1,
                digest: Sha256::digest(&bytes).to_vec(),
                signed_envelope: bytes,
            },
        }
    }
}

/// `own` is false for the list of another AFT version. The reads of workers
/// are left out then: only the list in force decides them, and a newer version
/// may name reads that this one does not know.
fn parse(bytes: &[u8], own: bool) -> Result<Manifest, String> {
    let document: Document = serde_json::from_slice(bytes).map_err(|error| error.to_string())?;
    let manifest = Manifest {
        manifest_version: CLASSIFIER_VERSION,
        detectors: document.detectors,
        tiers: document.tiers,
        api_rules: document.api_rules,
        canonicalization: document.canonicalization,
        bindings: BTreeMap::new(),
        worker_reads: if own {
            document.worker_reads
        } else {
            Vec::new()
        },
        // Nobody owns anything until the live owners are applied.
        owner_source: OwnerSource::Unreadable,
    };
    manifest.validate()?;
    Ok(manifest)
}

fn current() -> Arc<CommandList> {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(list) = replaced::get() {
        return list;
    }
    static LIST: LazyLock<Arc<CommandList>> = LazyLock::new(|| Arc::new(CommandList::own(TEXT)));
    Arc::clone(&LIST)
}

/// The list with the owners of `owners`, or `None` while Service Connections
/// doesn't decide who owns a repository.
pub(super) fn in_force(owners: &OwnerView) -> Option<Manifest> {
    owners.is_live().then(|| {
        let mut manifest = current().manifest.clone();
        owners.apply(&mut manifest);
        manifest
    })
}

/// The list and the owners in force now, for whoever asks under `paths`.
pub(super) fn list_in_force(paths: &StatePaths) -> Option<Manifest> {
    in_force(&super::live_owners::view(paths))
}

/// What a shell's start saves.
pub(crate) fn snapshot() -> PolicySnapshot {
    current().snapshot.clone()
}

/// Read a saved copy of the built-in list of this or another AFT version.
pub(super) fn from_snapshot(snapshot: &PolicySnapshot) -> Result<Manifest, String> {
    let current = current();
    if *snapshot == current.snapshot {
        return Ok(current.manifest.clone());
    }
    parse(&snapshot.signed_envelope, false)
}

impl PolicySnapshot {
    /// Whether this is a list that came with AFT.
    pub(crate) fn is_built_in(&self) -> bool {
        self.artifact_id == ARTIFACT_ID
    }

    /// Whether this is exactly the list that comes with the running AFT.
    pub(crate) fn is_built_in_now(&self) -> bool {
        *self == current().snapshot
    }
}

/// The list of [`OtherVersionForTest`]. The tests of this crate run side by side,
/// so each has its own. Those of other crates check the daemon's threads too, and
/// hold a lock while they replace the list.
#[cfg(any(test, feature = "test-support"))]
mod replaced {
    use super::{Arc, CommandList};

    type Replaced = Option<Arc<CommandList>>;

    #[cfg(test)]
    std::thread_local! {
        static LIST: std::cell::RefCell<Replaced> = const { std::cell::RefCell::new(None) };
    }
    #[cfg(not(test))]
    static LIST: std::sync::RwLock<Replaced> = std::sync::RwLock::new(None);

    #[cfg(test)]
    pub(super) fn get() -> Replaced {
        LIST.with_borrow(Clone::clone)
    }
    #[cfg(test)]
    pub(super) fn set(list: Replaced) {
        LIST.set(list);
    }
    #[cfg(not(test))]
    pub(super) fn get() -> Replaced {
        let list = LIST.read();
        list.unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
    #[cfg(not(test))]
    pub(super) fn set(list: Replaced) {
        let mut current = LIST
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *current = list;
    }
}

/// While this lives, the process runs as an AFT version whose list has one
/// command moved to another class, or without it or one endpoint of `gh api`.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub struct OtherVersionForTest(());

#[cfg(any(test, feature = "test-support"))]
impl OtherVersionForTest {
    /// `class` is `governed`, `admin`, `mechanical`, or `None` to drop the
    /// command.
    pub fn with(command: &str, class: Option<&str>) -> Self {
        let mut list: Value = serde_json::from_str(TEXT).unwrap();
        if command.starts_with('/') {
            let rules = list["api_rules"].as_array_mut().unwrap();
            let count = rules.len();
            rules.retain(|rule| rule["path_glob"] != command);
            assert!(rules.len() < count && class.is_none());
            return Self::run_as(&list);
        }
        let tiers = list["tiers"].as_object_mut().unwrap();
        let mut moved = None;
        for rows in tiers.values_mut() {
            let rows = rows.as_array_mut().unwrap();
            if let Some(index) = rows.iter().position(|row| row["tuple"] == command) {
                moved = Some(rows.remove(index));
            }
        }
        let moved = moved.expect("the built-in list has this command");
        if let Some(class) = class {
            tiers[class].as_array_mut().unwrap().push(moved);
        }
        if class != Some("governed") {
            let forms = list["canonicalization"].as_object_mut().unwrap();
            forms.remove(command);
        }
        Self::run_as(&list)
    }

    fn run_as(list: &Value) -> Self {
        replaced::set(Some(Arc::new(CommandList::own(&list.to_string()))));
        Self(())
    }
}

#[cfg(any(test, feature = "test-support"))]
impl Drop for OtherVersionForTest {
    fn drop(&mut self) {
        replaced::set(None);
    }
}

#[cfg(test)]
#[path = "command_list_tests.rs"]
mod tests;
