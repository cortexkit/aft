//! The packages of each JavaScript workspace in a checkout, found once for
//! every thread that resolves it.
//!
//! Finding a workspace's packages lists every folder its patterns can name
//! and reads every member's manifest. The recorders that resolution reads
//! through are single-threaded, and rayon starts a new one for each piece it
//! splits a run into, so a walk kept in the recorder ran again for each piece.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use crate::callgraph_store::facts::JsPackages;

/// One checkout's packages by workspace root. Holds for one state of the
/// checkout's paths, links and configuration.
#[derive(Debug, Default)]
pub(crate) struct JsWorkspaces {
    roots: Arc<Mutex<HashMap<PathBuf, Arc<OnceLock<Arc<JsPackages>>>>>>,
    /// How often each folder was listed, for tests that count listings.
    #[cfg(test)]
    pub(crate) listings: Arc<Mutex<std::collections::BTreeMap<String, usize>>>,
}

/// A copy starts empty: its owner may change the paths or configuration that
/// the packages were found in.
impl Clone for JsWorkspaces {
    fn clone(&self) -> Self {
        Self::default()
    }
}

impl JsWorkspaces {
    /// The packages of the workspace at `root`, found by `find` for the first
    /// thread that asks. Others that ask meanwhile wait for its answer.
    pub(super) fn packages(
        &self,
        root: &Path,
        find: impl FnOnce() -> JsPackages,
    ) -> Arc<JsPackages> {
        let slot = {
            let mut roots = self.roots.lock().unwrap_or_else(PoisonError::into_inner);
            match roots.get(root) {
                Some(slot) => Arc::clone(slot),
                None => Arc::clone(roots.entry(root.to_path_buf()).or_default()),
            }
        };
        Arc::clone(slot.get_or_init(|| Arc::new(find())))
    }

    /// Uses the packages found for `previous`, an earlier state of the same
    /// checkout. The caller must know that no symlink and no package or
    /// workspace manifest differs between the two states: those decide which
    /// folders are members and what they are called.
    pub(in crate::data_layer) fn reuse(&mut self, previous: &Self) {
        self.roots = Arc::clone(&previous.roots);
    }
}

impl aft_store::heap::HeapBytes for JsWorkspaces {
    fn heap_bytes(&self, seen: &mut aft_store::heap::Seen) -> usize {
        self.roots.heap_bytes(seen)
    }
}
