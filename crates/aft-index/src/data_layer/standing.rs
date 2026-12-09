//! Standing index roots and `aft index` on the data layer.
//!
//! With the data layer on, the text (`search`) and call-graph (`callgraph`)
//! kinds of a configured standing root are the root's checkout in the data
//! layer: one build publishes both, through the family store's own writer,
//! and nothing is written to today's search cache or call-graph store. For
//! the meaning (`semantic`) kind, `aft index` fills the checkout's meaning
//! plane (`surfaces::fill_root`). A running AFT's standing passes build
//! nothing for that kind: they maintain only text and the call graph, and
//! leave the meaning kind's strict-verification flag set.
//!
//! A standing root has no watcher, so each standing pass binds its checkout
//! again: the bind's scan compares every file with the publication, and the
//! build that follows, if any file differs, scans and publishes the whole
//! checkout. Either one is the strict current-state proof that clears the
//! root's durable strict-verification flag for those kinds.

use std::path::Path;

use crate::config::IndexKind;

use super::checkout::Planes;

/// Whether the data layer builds a standing root's `kind`: its text
/// (`search`) and its call graph (`callgraph`), which one build publishes.
#[must_use]
pub const fn builds(kind: IndexKind) -> bool {
    matches!(kind, IndexKind::Search | IndexKind::Callgraph)
}

/// The planes the data layer builds for a standing root that asks for
/// `kinds`: a root that asks only for text search builds no call graph.
#[must_use]
pub fn planes(kinds: &[IndexKind]) -> Planes {
    Planes {
        text: kinds.contains(&IndexKind::Search),
        callgraph: kinds.contains(&IndexKind::Callgraph),
    }
}

/// Brings the data layer's `planes` of the checkout at `root`, with its
/// family store under `storage`, up to date in the foreground and returns the
/// outcome of that verification. The bind can find the store
/// already current, or a build can publish a replacement. A cancelled pass
/// returns `Ok(None)`, even if it published, so it cannot clear the root's
/// strict-verification flag.
#[doc(hidden)]
pub fn verify_current(
    root: &Path,
    storage: &Path,
    planes: Planes,
    still_wanted: impl Fn() -> bool,
) -> Result<Option<super::surfaces::IndexOutcome>, String> {
    if !still_wanted() {
        return Ok(None);
    }
    let outcome = super::surfaces::index_root(root, storage, planes);
    if still_wanted() {
        outcome.map(Some)
    } else {
        Ok(None)
    }
}
