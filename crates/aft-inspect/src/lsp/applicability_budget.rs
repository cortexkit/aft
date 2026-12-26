use super::*;
use aft_store::heap::{HeapBytes, Seen, COUNTS};
use std::ops::Deref;

/// Bound the heap owned by completed snapshots and their flight bookkeeping,
/// rather than bounding the number of roots regardless of checkout size.
const SNAPSHOT_BUDGET_BYTES: usize = 256 * 1024 * 1024;

#[derive(Default)]
pub(super) struct CacheBudget {
    retained: AtomicUsize,
    bound_roots: Mutex<HashMap<PathBuf, usize>>,
    #[cfg(test)]
    limit_for_test: AtomicUsize,
}

impl CacheBudget {
    pub(super) fn retained(&self) -> usize {
        self.retained.load(Ordering::Relaxed)
    }

    pub(super) fn limit(&self) -> usize {
        #[cfg(test)]
        let limit = self.limit_for_test.load(Ordering::Relaxed);
        #[cfg(test)]
        if limit != 0 {
            return limit;
        }
        SNAPSHOT_BUDGET_BYTES
    }

    fn add_bound_route(&self, root: PathBuf) {
        *self.bound_roots.lock().entry(root).or_default() += 1;
    }

    fn remove_bound_route(&self, root: &Path) {
        let mut roots = self.bound_roots.lock();
        if let Some(count) = roots.get_mut(root) {
            *count -= 1;
            if *count == 0 {
                roots.remove(root);
            }
        }
    }
}

#[cfg(test)]
impl ApplicabilityCache {
    pub(in crate::lsp) fn retained_bytes_for_test(&self) -> usize {
        self.budget.retained.load(Ordering::SeqCst)
    }

    pub(in crate::lsp) fn set_budget_for_test(&self, bytes: usize) {
        self.budget.limit_for_test.store(bytes, Ordering::Relaxed);
        self.trim_to_budget();
    }

    pub(in crate::lsp) fn add_bound_route_for_test(&self, root: PathBuf) {
        self.budget.add_bound_route(root);
    }

    pub(in crate::lsp) fn remove_bound_route_for_test(&self, root: &Path) {
        self.budget.remove_bound_route(root);
    }
}

/// The installed route owns one guard; request copies do not extend its lifetime.
#[derive(Debug)]
pub struct BoundApplicabilityRoute(PathBuf);

pub fn track_bound_applicability_route(root: &Path) -> BoundApplicabilityRoute {
    let root = crate::path_identity::normalize_path(root);
    shared().budget.add_bound_route(root.clone());
    BoundApplicabilityRoute(root)
}

/// Give back the completed walks of a root whose project folder was evicted.
pub fn release_applicability_walks(root: &Path) {
    shared().release_root(&crate::path_identity::canonicalize_normalized(root));
}

/// Take those walks out of the shared cache without freeing them. `root` must
/// come from [`crate::path_identity::canonicalize_normalized`], which reads the
/// disk, so that a caller can take them under a lock.
pub fn take_applicability_walks(root: &Path) -> ReleasedWalks {
    shared().take_root(root)
}

/// Walks that left the shared cache. Dropping them frees many small
/// allocations, so drop them outside any lock.
#[must_use]
pub struct ReleasedWalks(Vec<Arc<Flight>>);

impl ReleasedWalks {
    #[doc(hidden)]
    pub fn count(&self) -> usize {
        self.0.len()
    }
}

/// The bytes the shared cache holds for walks of `root`.
#[doc(hidden)]
pub fn retained_applicability_bytes(root: &Path) -> usize {
    shared().retained_root_bytes(&crate::path_identity::canonicalize_normalized(root))
}

impl Drop for BoundApplicabilityRoute {
    fn drop(&mut self) {
        shared().budget.remove_bound_route(&self.0);
    }
}

/// An active lookup or watcher check cannot be evicted. When it lets go of
/// the entry, carry out a release that was asked for meanwhile, and retry
/// trimming, since all eligible entries may have been busy.
pub(super) struct FlightLease<'a> {
    cache: &'a ApplicabilityCache,
    flight: Option<Arc<Flight>>,
}

impl<'a> FlightLease<'a> {
    pub(super) fn new(cache: &'a ApplicabilityCache, flight: Arc<Flight>) -> Self {
        Self {
            cache,
            flight: Some(flight),
        }
    }

    pub(super) fn has_other_lease(&self) -> bool {
        // The map and this lease each hold one reference.
        Arc::strong_count(self.flight.as_ref().expect("active flight lease")) > 2
    }
}

impl Deref for FlightLease<'_> {
    type Target = Flight;

    fn deref(&self) -> &Flight {
        self.flight.as_deref().expect("active flight lease")
    }
}

impl Drop for FlightLease<'_> {
    fn drop(&mut self) {
        if let Some(flight) = self.flight.take() {
            self.cache.end_lease(flight);
        }
        self.cache.trim_to_budget();
    }
}

impl ApplicabilityCache {
    pub(super) fn entry_bytes((root, discovery): &Key) -> usize {
        let mut seen = Seen::new();
        // Amortize the entry's share of the hash table (at 7/8 load, plus a
        // control byte). Also charge each key for its share of the mutex that
        // serializes full walks of the same root.
        size_of::<(Key, Arc<Flight>)>() * 8 / 7
            + 1
            + root.capacity()
            + size_of::<DiscoveryKey>()
            + COUNTS
            + discovery.project_root.heap_bytes(&mut seen)
            + discovery.lsp_servers.capacity()
            + discovery.disabled_lsp.heap_bytes(&mut seen)
            + size_of::<Flight>()
            + COUNTS
            + size_of::<Mutex<()>>()
            + COUNTS
            + {
                #[cfg(feature = "wasm-grammars")]
                {
                    discovery.grammar_storage_root.capacity()
                }
                #[cfg(not(feature = "wasm-grammars"))]
                {
                    0
                }
            }
    }

    pub(super) fn config_bytes(config: &Config) -> usize {
        // The resolver keeps a cloned Config for topology checks. Charge its
        // inline allocation and approximate its variable settings by the wire
        // payload size; the packed indexes themselves are charged by capacity.
        size_of::<Config>() + COUNTS + serde_json::to_vec(config).map_or(0, |bytes| bytes.len())
    }

    pub(super) fn refresh_flight_size(&self, flight: &Flight, state: &State) {
        let mut seen = Seen::new();
        let snapshot_bytes = state
            .snapshot
            .as_ref()
            .map_or(0, |snapshot| snapshot.retained_bytes());
        flight
            .snapshot_bytes
            .store(snapshot_bytes, Ordering::Relaxed);
        let bytes = flight.key_bytes
            + snapshot_bytes
            + state
                .result
                .as_ref()
                .map_or(0, ApplicabilityWalk::retained_answer_bytes)
            + state.markers.names.heap_bytes(&mut seen)
            + state.markers.suffixes.heap_bytes(&mut seen)
            + state.trigger_path.heap_bytes(&mut seen)
            + state.config_bytes
            + state
                .incomplete
                .as_ref()
                .map_or(0, |walk| match &walk.error {
                    ApplicabilityResolutionError::EntryLimitReached { root, .. }
                    | ApplicabilityResolutionError::RequestDeadline { root } => root.capacity(),
                    ApplicabilityResolutionError::RootUnreadable { root, reason } => {
                        root.capacity() + reason.capacity()
                    }
                });
        let before = flight.retained_bytes.swap(bytes, Ordering::SeqCst);
        if bytes >= before {
            self.budget
                .retained
                .fetch_add(bytes - before, Ordering::SeqCst);
        } else {
            self.budget
                .retained
                .fetch_sub(before - bytes, Ordering::SeqCst);
        }
    }

    pub(super) fn forget_flight_size(&self, flight: &Flight) -> usize {
        let bytes = flight.retained_bytes.load(Ordering::SeqCst);
        self.budget.retained.fetch_sub(bytes, Ordering::SeqCst);
        bytes
    }

    /// Drop every configuration's walk of an evicted root. A root without a
    /// watcher cannot reuse a walk: installing its next watcher invalidates
    /// every earlier result. A route bound to the root keeps its walks. A walk
    /// that a lookup or watcher check still holds is dropped when the last of
    /// them ends.
    pub(in crate::lsp) fn release_root(&self, root: &Path) {
        // Freed after the map lock, which every root's lookups take.
        drop(self.take_root(root));
    }

    /// [`Self::release_root`], leaving the caller to free what was dropped.
    fn take_root(&self, root: &Path) -> ReleasedWalks {
        let mut released = Vec::new();
        let mut entries = self.entries.lock();
        if self.budget.bound_roots.lock().contains_key(root) {
            return ReleasedWalks(released);
        }
        entries.retain(|(cached_root, key), flight| {
            if cached_root != root {
                return true;
            }
            let Some(idle) = Arc::get_mut(flight) else {
                flight.release_requested.store(true, Ordering::Relaxed);
                return true;
            };
            self.forget_released(root, key, idle);
            released.push(Arc::clone(flight));
            false
        });
        ReleasedWalks(released)
    }

    /// Let go of a leased entry. The reference is given up under the map lock:
    /// a concurrent `release_root` then either finds the entry idle, or has
    /// left its request before this looks for one.
    fn end_lease(&self, lease: Arc<Flight>) {
        let mut entries = self.entries.lock();
        let requested = lease.release_requested.load(Ordering::Relaxed);
        let entry = Arc::as_ptr(&lease);
        // The map holds a reference too, so this frees nothing under the lock.
        drop(lease);
        if !requested {
            return;
        }
        let released = self.take_requested(&mut entries, entry);
        drop(entries);
        drop(released);
    }

    /// Remove `entry`, whose release was requested, once nothing holds it. A
    /// root that is bound again by then keeps it, and the request lapses.
    fn take_requested(
        &self,
        entries: &mut HashMap<Key, Arc<Flight>>,
        entry: *const Flight,
    ) -> Option<Arc<Flight>> {
        let key = entries
            .iter()
            .find(|(_, flight)| Arc::as_ptr(flight) == entry)
            .map(|(key, _)| key.clone())?;
        let idle = Arc::get_mut(entries.get_mut(&key)?)?;
        if self.budget.bound_roots.lock().contains_key(&key.0) {
            *idle.release_requested.get_mut() = false;
            return None;
        }
        self.forget_released(&key.0, &key.1, idle);
        entries.remove(&key)
    }

    fn forget_released(&self, root: &Path, key: &DiscoveryKey, idle: &mut Flight) {
        self.forget_flight_size(idle);
        let state = idle.state.get_mut();
        // The root's next walk logs why this one could not be reused.
        if let Some(cause) = state.cause.filter(|_| state.result.is_none()) {
            self.record_removal(root, key, RemovedFlight::Invalidated(cause));
        }
    }

    pub(in crate::lsp) fn retained_root_bytes(&self, root: &Path) -> usize {
        self.entries
            .lock()
            .iter()
            .filter(|((cached_root, _), _)| cached_root == root)
            .map(|(_, flight)| flight.retained_bytes.load(Ordering::SeqCst))
            .sum()
    }

    fn trim_to_budget(&self) {
        let limit = self.budget.limit();
        if self.budget.retained.load(Ordering::SeqCst) <= limit {
            return;
        }
        let mut entries = self.entries.lock();
        let bound = self.budget.bound_roots.lock();
        while self.budget.retained.load(Ordering::SeqCst) > limit {
            // Removing a busy flight would admit a second concurrent scan for
            // its key. Prefer unbound roots, then the least recently used key.
            let Some(victim) = entries
                .iter()
                .filter(|(_, flight)| Arc::strong_count(flight) == 1)
                .min_by_key(|((root, _), flight)| {
                    (
                        bound.contains_key(root),
                        flight.last_used.load(Ordering::Relaxed),
                    )
                })
                .map(|(key, _)| key.clone())
            else {
                return;
            };
            let mut flight = entries.remove(&victim).expect("victim was in the cache");
            let retained_bytes = self.forget_flight_size(&flight);
            let (root, key) = victim;
            let state = Arc::get_mut(&mut flight)
                .expect("only idle flights are evicted")
                .state
                .get_mut();
            let removed = match (state.result.is_none(), state.cause) {
                (true, Some(cause)) => RemovedFlight::Invalidated(cause),
                _ => RemovedFlight::Evicted { retained_bytes },
            };
            self.record_removal(&root, &key, removed);
        }
    }
}
