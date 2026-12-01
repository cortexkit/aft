#![doc(hidden)]

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use aft_store::ids::FamilyId;
use parking_lot::{Mutex, MutexGuard};

use super::AppContext;
use crate::data_layer::checkout::DataError;
use crate::data_layer::runtime::{DataCheckout, SideCopyFamily};
use crate::parent_search::external::ExternalSearch;

type SideCheckoutSlot<T> = Arc<Mutex<Option<(FamilyId, Arc<T>)>>>;
type SideCheckouts<T> = HashMap<PathBuf, SideCheckoutSlot<T>>;
pub(super) type SideCallgraphs = SideCheckouts<SideCallgraph>;

/// The context's call-graph state beyond its own checkout: the side copies'
/// graphs it opened, and the session checkout's cached read counts.
#[derive(Default)]
pub(super) struct Callgraphs {
    sides: Mutex<SideCallgraphs>,
    session_counts: Arc<ReadCountCache>,
}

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
    pub read_counts: Arc<ReadCountCache>,
}

/// One checkout's cached denied-member counts, reused while its view and the
/// request's read policy stay the same. The session's own checkout keeps one
/// in the context; each side copy keeps its own.
#[derive(Default)]
pub struct ReadCountCache {
    cached: Mutex<Option<(ReadCountKey, Arc<SideReadCounts>)>>,
    /// The last full set of settled member decisions, for the policy they
    /// were made under. A later view under the same policy rechecks only the
    /// members that changed.
    decisions: Mutex<Option<(PolicyKey, Arc<MemberDecisions>)>>,
    /// Per view: whether some member needs its own check even when the
    /// policy refuses nothing in the checkout's tree.
    special_members: Mutex<Option<(String, bool)>>,
}

/// Settled read decisions by member path: a fingerprint of the member's
/// record when it was checked, and whether the read was allowed. Only
/// explicit policy decisions are kept; uncertain ones are checked again.
pub type MemberDecisions = HashMap<Vec<u8>, (u64, bool)>;

#[derive(PartialEq, Eq)]
struct ReadCountKey {
    view: String,
    policy: PolicyKey,
}

#[derive(Clone, PartialEq, Eq)]
struct PolicyKey {
    policy: crate::access_policy::AccessPolicy,
    route: crate::access_policy::AskRoute,
    scope: Option<crate::db::access_grants::ScopeKey>,
    unrestored: Vec<super::launch_grants::UnrestoredGrant>,
    session: String,
    force_restrict: bool,
    missing_plugin_route: bool,
}

impl ReadCountCache {
    /// Cache counts for the checkout view and the request's read policy. Each
    /// request still checks whether it may show the individual files it finds.
    /// `compute` gets the settled decisions of an earlier view under the same
    /// policy, when there are any, and returns this view's.
    pub fn read_counts(
        &self,
        ctx: &AppContext,
        req_id: &str,
        session: &str,
        view: String,
        compute: impl FnOnce(Option<&MemberDecisions>) -> (SideReadCounts, bool, MemberDecisions),
    ) -> Arc<SideReadCounts> {
        let (Ok(policy), Ok(unrestored)) = (
            ctx.access_policy(req_id),
            ctx.unrestored_launch_grants(req_id),
        ) else {
            return Arc::new(compute(None).0);
        };
        let policy = PolicyKey {
            policy,
            route: crate::access_policy::current_ask_route(),
            scope: crate::access_policy::current_scope(),
            unrestored,
            session: session.to_owned(),
            force_restrict: ctx.request_force_restrict(req_id),
            missing_plugin_route: ctx.missing_plugin_route(),
        };
        let key = ReadCountKey { view, policy };
        let mut cached = self.cached.lock();
        if let Some((cached_key, counts)) = &*cached {
            if *cached_key == key {
                return Arc::clone(counts);
            }
        }
        let prior = self
            .decisions
            .lock()
            .as_ref()
            .filter(|(policy, _)| *policy == key.policy)
            .map(|(_, decisions)| Arc::clone(decisions));
        let (counts, stable, decisions) = compute(prior.as_deref());
        *self.decisions.lock() = Some((key.policy.clone(), Arc::new(decisions)));
        let counts = Arc::new(counts);
        *cached = stable.then(|| (key, Arc::clone(&counts)));
        counts
    }

    /// Whether the view named `view` holds a member that needs its own read
    /// check, computed once per view.
    pub fn special_members(&self, view: &str, compute: impl FnOnce() -> bool) -> bool {
        let mut cached = self.special_members.lock();
        if let Some((cached_view, special)) = &*cached {
            if cached_view == view {
                return *special;
            }
        }
        let special = compute();
        *cached = Some((view.to_owned(), special));
        special
    }

    /// Refresh the reply from its live observations, without replacing an
    /// entry another request already installed for a different snapshot.
    pub fn recount(
        &self,
        previous: &Arc<SideReadCounts>,
        compute: impl FnOnce(Option<&MemberDecisions>) -> (SideReadCounts, bool, MemberDecisions),
    ) -> Arc<SideReadCounts> {
        let mut cached = self.cached.lock();
        let key = if cached
            .as_ref()
            .is_some_and(|(_, counts)| Arc::ptr_eq(counts, previous))
        {
            cached.take().map(|(key, _)| key)
        } else {
            None
        };
        // A live check disagreed with the cached totals; count every member
        // again rather than trust earlier decisions.
        let (counts, stable, decisions) = compute(None);
        let counts = Arc::new(counts);
        if let Some(key) = key.filter(|_| stable) {
            *self.decisions.lock() = Some((key.policy.clone(), Arc::new(decisions)));
            *cached = Some((key, Arc::clone(&counts)));
        }
        counts
    }
}

impl AppContext {
    /// Whether the request's read policy can refuse a read of some path below
    /// `root`, a checkout's resolved root. When it cannot, a call-graph reply
    /// from that checkout needs no per-file checks. Errs on the side of
    /// `true`: confined requests, a lost plugin route, and a policy that
    /// cannot be loaded all keep the checks.
    #[doc(hidden)]
    pub fn read_policy_may_refuse_under(&self, req_id: &str, root: &Path) -> bool {
        if super::confinement::for_request(req_id) || self.missing_plugin_route() {
            return true;
        }
        let Ok(policy) = self.shared_access_policy(req_id) else {
            return true;
        };
        let root = crate::policy_path::policy_path(root);
        // Saved tool results are refused by location; they live under the
        // task storage folder, which need not be the policy's storage floor.
        let results =
            crate::policy_path::policy_path(&crate::bash_background::task_storage_dir(self));
        policy.may_refuse_read_under(&root)
            || results.starts_with(&root)
            || root.starts_with(&results)
            || aft_base::live_db_files::any_registered_file_under(&root)
            || aft_base::task_temp_reads::is_scratch(&root)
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
    /// The search of the repository at `root`, outside this context's root,
    /// on the data layer: the one this context holds, or `bind()`'s, kept
    /// until the context's idle handles are released. A `None` from `bind`
    /// is not kept, so the next query looks again.
    pub(crate) fn external_data_search(
        &self,
        root: &Path,
        bind: impl FnOnce() -> Option<ExternalSearch>,
    ) -> Option<Arc<ExternalSearch>> {
        let mut external = self.data_external.lock();
        if let Some(search) = external.get(root) {
            return Some(Arc::clone(search));
        }
        let search = Arc::new(bind()?);
        external.insert(root.to_path_buf(), Arc::clone(&search));
        Some(search)
    }

    /// Gets the proven side copy's graph and whether it was already open.
    /// Opening compares disk with its saved state; later calls rescan separately.
    #[doc(hidden)]
    pub fn side_copy_callgraph(
        &self,
        family: &SideCopyFamily,
    ) -> Result<(Arc<SideCallgraph>, bool), DataError> {
        open_in_slot(
            &self.side_callgraphs.sides,
            family.root(),
            family.id(),
            || {
                let executor = self.callgraph_executor.lock().clone();
                let checkout =
                    DataCheckout::open_callgraph_side_copy(&self.storage_dir(), executor, family)?;
                Ok(Arc::new(SideCallgraph {
                    checkout,
                    read_counts: Arc::default(),
                }))
            },
        )
    }

    /// The read counts cached for this context's own checkout. A cached entry
    /// names the checkout's root in its view key, so a rebound root never
    /// reuses another checkout's counts.
    #[doc(hidden)]
    pub fn session_callgraph_read_counts(&self) -> Arc<ReadCountCache> {
        Arc::clone(&self.side_callgraphs.session_counts)
    }

    pub(super) fn try_idle_side_callgraphs(&self) -> Option<MutexGuard<'_, SideCallgraphs>> {
        try_idle_slots(&self.side_callgraphs.sides)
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
