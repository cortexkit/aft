//! The files a meaning plane neither embeds nor searches, because
//! `sandbox.read_deny` lists a path they are under.

use std::path::Path;
use std::sync::Arc;

use aft_base::read_deny::{DeniedBelow, ReadDeny};

/// What one listing of a checkout's files left out.
#[derive(Default)]
pub(super) struct LeftOut {
    denied: Option<ReadDeny>,
    /// `None` when nothing in the checkout is denied.
    below: Option<Arc<DeniedBelow>>,
    /// The configured paths, by number, that files were left out for.
    met: Vec<usize>,
}

impl aft_store::heap::HeapBytes for LeftOut {
    fn heap_bytes(&self, seen: &mut aft_store::heap::Seen) -> usize {
        // The denied paths are a handful of short strings.
        self.met.heap_bytes(seen)
    }
}

impl LeftOut {
    pub(super) fn new(denied: Option<&ReadDeny>, root: &Path) -> Self {
        Self {
            denied: denied.map(ReadDeny::uncounted),
            below: denied
                .map(|denied| denied.below(root))
                .filter(|below| !below.is_empty()),
            met: Vec::new(),
        }
    }

    /// Whether to leave out the file at `path` in the checkout.
    pub(super) fn holds(&mut self, path: &[u8]) -> bool {
        let Some(entry) = self
            .below
            .as_ref()
            .and_then(|below| below.entry_of_member(path))
        else {
            return false;
        };
        if !self.met.contains(&entry) {
            self.met.push(entry);
        }
        true
    }

    /// Whether files were left out for the configured path numbered `entry`.
    pub(super) fn met(&self, entry: usize) -> bool {
        self.met.contains(&entry)
    }

    /// Whether this was made from the setting `denied` was made from.
    pub(super) fn is_for(&self, denied: Option<&ReadDeny>) -> bool {
        let configured = |denied: Option<&ReadDeny>| {
            denied.map_or(Vec::new(), |denied| denied.configured().to_vec())
        };
        configured(self.denied.as_ref()) == configured(denied)
    }
}
