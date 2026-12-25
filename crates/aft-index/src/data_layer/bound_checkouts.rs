use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant};

use crate::data_layer::runtime::DataCheckout;
use crate::memory::MemoryEstimate;
use crate::path_identity::{canonicalize_normalized, normalize_path};

/// Every checkout this process has bound, for the TODO count: it runs on
/// the inspect pool with only its job's root, and reads the root's
/// checkout, or for a folder of repositories its children's. Held weakly:
/// whoever bound a checkout owns it.
static BOUND: Mutex<Vec<Weak<DataCheckout>>> = Mutex::new(Vec::new());

/// Normalized roots the data layer never binds and folders of repositories,
/// as their last configure left them.
static ROOTS: Mutex<Vec<(PathBuf, RootKind)>> = Mutex::new(Vec::new());

/// Counts every change that a thread waiting for a root's checkout looks for:
/// a checkout was bound, a bind failed, or [`ROOTS`] was told how a root is
/// served.
static CHANGES: Mutex<u64> = Mutex::new(0);
static CHANGED: Condvar = Condvar::new();

/// Wakes the threads in [`wait_for_bind_change`].
pub(crate) fn note_bind_change() {
    let mut changes = CHANGES.lock().unwrap_or_else(PoisonError::into_inner);
    *changes = changes.wrapping_add(1);
    CHANGED.notify_all();
}

/// Read this before looking for a checkout; [`wait_for_bind_change`] then
/// misses no change made after the look.
#[doc(hidden)]
pub fn bind_changes() -> u64 {
    *CHANGES.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Waits until a bind changed something since `seen`, `deadline` has passed,
/// or `wanted`, asked every quarter of a second, says no.
#[doc(hidden)]
pub fn wait_for_bind_change(seen: u64, deadline: Instant, wanted: impl Fn() -> bool) {
    let mut changes = CHANGES.lock().unwrap_or_else(PoisonError::into_inner);
    while *changes == seen && wanted() {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return;
        }
        changes = CHANGED
            .wait_timeout(changes, left.min(Duration::from_millis(250)))
            .unwrap_or_else(PoisonError::into_inner)
            .0;
    }
}

/// Sample root history independently of the weak checkout registry.
pub fn roots_memory() -> MemoryEstimate {
    ROOTS
        .try_lock()
        .map_or_else(|_| MemoryEstimate::busy(), |roots| measure_roots(&roots))
}

fn measure_roots(roots: &Vec<(PathBuf, RootKind)>) -> MemoryEstimate {
    let bytes = roots.capacity() * size_of::<(PathBuf, RootKind)>()
        + roots.iter().map(|(root, _)| root.capacity()).sum::<usize>();
    MemoryEstimate::estimated(bytes as u64)
        .count("entries", roots.len())
        .count("capacity", roots.capacity())
}

/// How the data layer serves a configured root.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[doc(hidden)]
pub enum RootKind {
    /// The root gets a checkout of its own.
    Own,
    /// A folder of repositories: each repository in it gets a checkout.
    Repositories,
    /// The data layer never binds the root.
    Withheld,
}

/// Lets the TODO count read `checkout`.
pub(crate) fn note_bound(checkout: &Arc<DataCheckout>) {
    let mut bound = BOUND.lock().unwrap_or_else(PoisonError::into_inner);
    bound.retain(|held| held.strong_count() > 0);
    bound.push(Arc::downgrade(checkout));
    drop(bound);
    note_bind_change();
}

/// Records how the data layer serves `root`, so the TODO count of a root
/// that never gets a checkout says why instead of waiting for one, and a
/// folder of repositories counts its repositories'.
#[doc(hidden)]
pub fn note_root(root: &Path, kind: RootKind) {
    let root = normalize_path(root);
    let mut roots = ROOTS.lock().unwrap_or_else(PoisonError::into_inner);
    roots.retain(|(held, _)| *held != root);
    roots.push((root, kind));
    drop(roots);
    note_bind_change();
}

#[doc(hidden)]
pub fn root_kind(root: &Path) -> RootKind {
    ROOTS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .find(|(held, _)| held == root)
        .map_or(RootKind::Own, |(_, kind)| *kind)
}

/// Pin the live checkouts newest first without holding the registry lock afterwards.
#[doc(hidden)]
pub fn newest_bound_checkouts() -> Vec<Arc<DataCheckout>> {
    BOUND
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .rev()
        .filter_map(Weak::upgrade)
        .collect()
}

/// Return the checkout and resolved root pairs used by the TODO count.
#[doc(hidden)]
pub fn bound_checkout_roots() -> Vec<(PathBuf, Arc<DataCheckout>)> {
    BOUND
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .filter_map(Weak::upgrade)
        .map(|checkout| (canonicalize_normalized(checkout.root()), checkout))
        .collect()
}

#[cfg(test)]
mod census_tests {
    use super::*;

    #[test]
    fn owner_census_bound_root_history_counts_paths_and_spare_slots() {
        let mut roots = Vec::new();
        roots.push((PathBuf::from("root-history"), RootKind::Own));
        let filled = measure_roots(&roots);
        assert_eq!(filled.counts["entries"], 1);
        roots.clear();
        let empty = measure_roots(&roots);
        assert_eq!(empty.counts["entries"], 0);
        assert_eq!(filled.counts["capacity"], empty.counts["capacity"]);
        assert!(filled.estimated_bytes > empty.estimated_bytes);
    }
}
