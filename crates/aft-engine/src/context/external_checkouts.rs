use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::data_layer::surfaces;
use crate::memory::MemoryEstimate;
use crate::parent_search::external::ExternalSearch;

use super::AppContext;

const EXTERNAL_CHECKOUT_CAP: usize = 8;

/// Recently used published external checkouts, from least to most recent.
/// The cached handles also go away when the owning context releases idle artifacts.
#[derive(Default)]
pub(super) struct ExternalCheckouts(VecDeque<(PathBuf, Arc<ExternalSearch>)>);

impl ExternalCheckouts {
    fn touch(&mut self, root: &Path) -> Option<Arc<ExternalSearch>> {
        let index = self.0.iter().position(|(key, _)| key == root)?;
        let entry = self.0.remove(index).expect("located external checkout");
        let search = Arc::clone(&entry.1);
        self.0.push_back(entry);
        Some(search)
    }

    fn insert(
        &mut self,
        root: PathBuf,
        search: Arc<ExternalSearch>,
    ) -> Option<(PathBuf, Arc<ExternalSearch>)> {
        let evicted = if self.0.len() == EXTERNAL_CHECKOUT_CAP {
            self.0.pop_front()
        } else {
            None
        };
        self.0.push_back((root, search));
        evicted
    }
}

impl AppContext {
    /// Reuse or bind the published checkout for an external search. A failed
    /// bind does not displace a live entry, and each caller owns its checkout
    /// for the whole search even if the cache evicts it in the meantime.
    pub(crate) fn external_data_search(
        &self,
        root: &Path,
        bind: impl FnOnce() -> Option<ExternalSearch>,
    ) -> Option<Arc<ExternalSearch>> {
        let mut external = self.data_external.lock();
        if let Some(search) = external.touch(root) {
            return Some(search);
        }
        let search = Arc::new(bind()?);
        let evicted = external.insert(root.to_path_buf(), Arc::clone(&search));
        drop(external);
        drop(evicted);
        Some(search)
    }

    pub(super) fn with_external_checkout_memory(
        &self,
        data_layer: Option<MemoryEstimate>,
        reuse_dirty: bool,
    ) -> Option<MemoryEstimate> {
        let Some(cache) = self.data_external.try_lock() else {
            let mut estimate = data_layer
                .unwrap_or_else(MemoryEstimate::busy)
                .gap("external_checkout_cache_busy");
            if estimate.estimated_bytes.is_some() {
                estimate.bytes_status = "partial";
            }
            return Some(estimate);
        };
        if cache.0.is_empty() {
            return data_layer;
        }
        let handles: Vec<_> = cache
            .0
            .iter()
            .map(|(root, search)| (root.as_os_str().len(), Arc::clone(search)))
            .collect();
        drop(cache);

        // Attribute these bytes to the origin's data layer instead of inserting
        // project rows for external roots. The process counts shared caches once.
        let mut estimate = data_layer.unwrap_or_else(|| MemoryEstimate::estimated(0));
        let mut external_bytes = 0u64;
        let mut incomplete = false;
        for (root_bytes, search) in &handles {
            let size = std::mem::size_of::<ExternalSearch>().saturating_add(*root_bytes);
            external_bytes = external_bytes.saturating_add(size as u64);
            let figure = if reuse_dirty {
                surfaces::memory_estimate_for_rollup(&search.engine)
            } else {
                surfaces::memory_estimate(&search.engine)
            };
            let Some(figure) = figure else {
                incomplete = true;
                continue;
            };
            external_bytes = external_bytes.saturating_add(figure.retained_bytes());
            incomplete |= figure.shared.bytes_status != "estimated";
            if let Some(&age) = figure.shared.counts.get("memory_measured_age_ms") {
                let oldest = estimate
                    .counts
                    .entry("memory_measured_age_ms".into())
                    .or_default();
                *oldest = (*oldest).max(age);
            }
        }
        if incomplete {
            estimate = estimate.gap("external_checkout_memory_partial");
        }
        if incomplete || estimate.estimated_bytes.is_none() {
            estimate.bytes_status = "partial";
        }
        estimate.estimated_bytes = Some(
            estimate
                .estimated_bytes
                .unwrap_or(0)
                .saturating_add(external_bytes),
        );
        Some(
            estimate
                .count("external_checkouts", handles.len())
                .count_u64("external_checkout_bytes", external_bytes),
        )

#![doc(hidden)]

use aft_store::ids::FamilyId;
use parking_lot::{Mutex, MutexGuard};
use crate::data_layer::checkout::DataError;
use crate::data_layer::runtime::{DataCheckout, SideCopyFamily};

type SideCheckoutSlot<T> = Arc<Mutex<Option<(FamilyId, Arc<T>)>>>;
type SideCheckouts<T> = HashMap<PathBuf, SideCheckoutSlot<T>>;
pub(super) type SideCallgraphs = SideCheckouts<SideCallgraph>;

pub struct SideReadCounts {
    /// Remember these members only to tell whether a later refusal is new.
    denied_members: HashSet<Vec<u8>>,
    pub admitted_graph_members: usize,
}

impl SideReadCounts {
    pub fn new(denied_members: HashSet<Vec<u8>>, admitted_graph_members: usize) -> Self {
        Self {
            denied_members,
            admitted_graph_members,
        }
    }

    pub fn denied_members(&self) -> usize {
        self.denied_members.len()
    }

    /// Used only to detect stale totals after a live read check.
    pub fn counted_as_denied(&self, relative: &[u8]) -> bool {
        self.denied_members.contains(relative)
    }
}

pub struct SideCallgraph {
    pub checkout: Arc<DataCheckout>,
    read_counts: Mutex<Option<(ReadCountKey, Arc<SideReadCounts>)>>,
}

#[derive(PartialEq, Eq)]
struct ReadCountKey {
    view: String,
    policy: crate::access_policy::AccessPolicy,
    route: crate::access_policy::AskRoute,
    scope: Option<crate::db::access_grants::ScopeKey>,
    unrestored: Vec<super::launch_grants::UnrestoredGrant>,
    session: String,
    force_restrict: bool,
    missing_plugin_route: bool,
}

impl SideCallgraph {
    /// Cache counts for the checkout view and the request's read policy. Each
    /// request still checks whether it may show the individual files it finds.
    pub fn read_counts(
        &self,
        ctx: &AppContext,
        req_id: &str,
        session: &str,
        view: String,
        compute: impl FnOnce() -> (SideReadCounts, bool),
    ) -> Arc<SideReadCounts> {
        let (Ok(policy), Ok(unrestored)) = (
            ctx.access_policy(req_id),
            ctx.unrestored_launch_grants(req_id),
        ) else {
            return Arc::new(compute().0);
        };
        let key = ReadCountKey {
            view,
            policy,
            route: crate::access_policy::current_ask_route(),
            scope: crate::access_policy::current_scope(),
            unrestored,
            session: session.to_owned(),
            force_restrict: ctx.request_force_restrict(req_id),
            missing_plugin_route: ctx.missing_plugin_route(),
        };
        let mut cached = self.read_counts.lock();
        if let Some((cached_key, counts)) = &*cached {
            if *cached_key == key {
                return Arc::clone(counts);
            }
        }
        let (counts, stable) = compute();
        let counts = Arc::new(counts);
        *cached = stable.then(|| (key, Arc::clone(&counts)));
        counts
    }

    /// Refresh the reply from its live observations, without replacing an
    /// entry another request already installed for a different snapshot.
    pub fn recount(
        &self,
        previous: &Arc<SideReadCounts>,
        compute: impl FnOnce() -> (SideReadCounts, bool),
    ) -> Arc<SideReadCounts> {
        let mut cached = self.read_counts.lock();
        let key = if cached
            .as_ref()
            .is_some_and(|(_, counts)| Arc::ptr_eq(counts, previous))
        {
            cached.take().map(|(key, _)| key)
        } else {
            None
        };
        let (counts, stable) = compute();
        let counts = Arc::new(counts);
        if let Some(key) = key.filter(|_| stable) {
            *cached = Some((key, Arc::clone(&counts)));
        }
        counts
    }
}

fn open_in_slot<T>(
    checkouts: &Mutex<SideCheckouts<T>>,
    root: &Path,
    family: FamilyId,
    open: impl FnOnce() -> Result<Arc<T>, DataError>,
) -> Result<(Arc<T>, bool), DataError> {
    let slot = Arc::clone(checkouts.lock().entry(root.to_path_buf()).or_default());
    // Keep opens of one checkout serialized without making other roots wait on disk I/O.
    let mut opened = slot.lock();
    if let Some((id, checkout)) = &*opened {
        if *id == family {
            return Ok((Arc::clone(checkout), true));
        }
    }
    let checkout = open()?;
    *opened = Some((family, Arc::clone(&checkout)));
    Ok((checkout, false))
}

fn try_idle_slots<T>(
    checkouts: &Mutex<SideCheckouts<T>>,
) -> Option<MutexGuard<'_, SideCheckouts<T>>> {
    let slots = checkouts.try_lock()?;
    // A caller may have obtained a slot without opening it yet. Taking the
    // map then would let a second caller create a competing slot for its root.
    slots
        .values()
        .all(|slot| Arc::strong_count(slot) == 1)
        .then_some(slots)
}

impl AppContext {
    /// Gets the proven side copy's graph and whether it was already open.
    /// Opening compares disk with its saved state; later calls rescan separately.
    #[doc(hidden)]
    pub fn side_copy_callgraph(
        &self,
        family: &SideCopyFamily,
    ) -> Result<(Arc<SideCallgraph>, bool), DataError> {
        open_in_slot(&self.side_callgraphs, family.root(), family.id(), || {
            let executor = self.callgraph_executor.lock().clone();
            let checkout =
                DataCheckout::open_callgraph_side_copy(&self.storage_dir(), executor, family)?;
            Ok(Arc::new(SideCallgraph {
                checkout,
                read_counts: Mutex::default(),
            }))
        })
    }

    pub(super) fn try_idle_side_callgraphs(&self) -> Option<MutexGuard<'_, SideCallgraphs>> {
        try_idle_slots(&self.side_callgraphs)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use aft_store::ids::Digest128;

    use super::*;

    #[test]
    fn side_copy_open_blocks_only_its_own_root() {
        let checkouts = Mutex::new(SideCheckouts::<u8>::new());
        let family = FamilyId::from_digest(Digest128::of(b"family"));
        let first = Path::new("first");
        let second = Path::new("second");
        let timeout = Duration::from_secs(10);
        std::thread::scope(|scope| {
            let (opening, started) = mpsc::channel();
            let (release, paused) = mpsc::channel();
            let cache = &checkouts;
            let first_open = scope.spawn(move || {
                open_in_slot(cache, first, family, || {
                    opening.send(()).unwrap();
                    paused.recv().unwrap();
                    Ok(Arc::new(1))
                })
                .unwrap()
            });
            started.recv_timeout(timeout).expect("first open started");
            assert!(try_idle_slots(cache).is_none());

            let (opened, ready) = mpsc::channel();
            let second_open = scope.spawn(move || {
                let result = open_in_slot(cache, second, family, || Ok(Arc::new(2))).unwrap();
                let _ = opened.send(result);
            });
            let result = ready.recv_timeout(timeout);
            release.send(()).unwrap();
            let (second_value, cached) =
                result.expect("second open finished while first was paused");
            assert_eq!((*second_value, cached), (2, false));
            second_open.join().unwrap();

            let (first_value, cached) = first_open.join().unwrap();
            assert!(!cached);
            let (again, cached) = open_in_slot(cache, first, family, || {
                panic!("second open for first root")
            })
            .unwrap();
            assert!(cached && Arc::ptr_eq(&first_value, &again));
            assert!(try_idle_slots(cache).is_some());
        });
    }
}
