#![doc(hidden)]

use std::collections::HashMap;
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

pub struct SideCallgraph {
    pub checkout: Arc<DataCheckout>,
    pub read_counts: Arc<ReadCountCache>,
}

/// What one checkout view's members mean for one read policy. Static members
/// are regular files inside the checkout with a single name and no linked
/// folder above them: their verdict follows from their path alone, so it is
/// computed once and reused. Every other member is dynamic and is checked
/// live on every request.
pub struct ViewAdmission {
    /// Each static member's verdict, by path: whether the request may read
    /// it. Kept as the policy's known verdicts for the next view.
    pub statics: Arc<StaticDecisions>,
    /// Members to check live on every request.
    pub dynamic: Vec<Vec<u8>>,
    /// How many static members the policy refuses.
    pub static_denied: usize,
    /// How many of those are call-graph members.
    pub static_denied_graph: usize,
    /// Members whose path cannot be checked at all (not UTF-8).
    pub uncheckable: usize,
}

/// Per member path: a fingerprint of its record, and whether it was a
/// regular file with one name when that record was seen.
pub type MemberIdentities = HashMap<Vec<u8>, (u64, bool)>;

/// Static members' verdicts by path, valid for one read policy.
pub type StaticDecisions = HashMap<Vec<u8>, bool>;

/// One checkout's admission state, kept across requests: member identities
/// (independent of policy), static verdicts for the last policy, and the
/// last view's summary. A new view re-examines only the members whose record
/// changed, and a member's static verdict is reused while its path and the
/// policy are the same. The session's own checkout keeps one in the context;
/// each side copy keeps its own.
#[derive(Default)]
pub struct ReadCountCache {
    identities: Mutex<MemberIdentities>,
    decisions: Mutex<Option<(PolicyKey, Arc<StaticDecisions>)>>,
    views: Mutex<Option<(ReadCountKey, Arc<ViewAdmission>)>>,
}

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
    confined: bool,
    missing_plugin_route: bool,
    /// Saved tool results are refused by their location under this folder.
    results: PathBuf,
}

impl ReadCountCache {
    /// The admission summary of the view named `view` under the request's
    /// read policy, cached until either changes. `compute` updates, in
    /// place, the member identities and the policy's static verdicts (fresh
    /// when the policy changed) for this view, and returns the summary; its
    /// `statics` is filled in here from the verdicts.
    pub fn view_admission(
        &self,
        ctx: &AppContext,
        req_id: &str,
        session: &str,
        view: String,
        compute: impl FnOnce(&mut MemberIdentities, &mut StaticDecisions) -> ViewAdmission,
    ) -> Arc<ViewAdmission> {
        let (Ok(policy), Ok(unrestored)) = (
            ctx.access_policy(req_id),
            ctx.unrestored_launch_grants(req_id),
        ) else {
            let mut statics = StaticDecisions::new();
            let mut admission = compute(&mut MemberIdentities::new(), &mut statics);
            admission.statics = Arc::new(statics);
            return Arc::new(admission);
        };
        let policy = PolicyKey {
            policy,
            route: crate::access_policy::current_ask_route(),
            scope: crate::access_policy::current_scope(),
            unrestored,
            session: session.to_owned(),
            force_restrict: ctx.request_force_restrict(req_id),
            confined: super::confinement::for_request(req_id),
            missing_plugin_route: ctx.missing_plugin_route(),
            results: crate::bash_background::task_storage_dir(ctx),
        };
        let key = ReadCountKey { view, policy };
        let mut views = self.views.lock();
        if let Some((cached, admission)) = &*views {
            if *cached == key {
                return Arc::clone(admission);
            }
        }
        // Release the previous summary's hold on the verdicts, so they are
        // updated in place rather than copied.
        views.take();
        let mut identities = self.identities.lock();
        let mut decisions = self.decisions.lock();
        if decisions
            .as_ref()
            .is_none_or(|(policy, _)| *policy != key.policy)
        {
            *decisions = Some((key.policy.clone(), Arc::default()));
        }
        let (_, statics) = decisions.as_mut().expect("set above");
        let mut admission = compute(&mut identities, Arc::make_mut(statics));
        admission.statics = Arc::clone(statics);
        let admission = Arc::new(admission);
        *views = Some((key, Arc::clone(&admission)));
        admission
    }
}

impl AppContext {
    /// Whether any rule of the request's read policy could refuse a read of
    /// some file in the checkout at `root`, its resolved root. Errs on the side
    /// of `true`: confined requests, a lost plugin route, and a policy that
    /// cannot be loaded count as such a rule.
    #[doc(hidden)]
    pub fn read_policy_may_deny_under(&self, req_id: &str, root: &Path) -> bool {
        if super::confinement::for_request(req_id) || self.missing_plugin_route() {
            return true;
        }
        let Ok(policy) = self.shared_access_policy(req_id) else {
            return true;
        };
        let root = aft_base::policy_path::policy_path(root);
        // Saved tool results are refused by their place under this folder.
        let results =
            aft_base::policy_path::policy_path(&crate::bash_background::task_storage_dir(self));
        policy.may_deny_read_under(&root)
            || results.starts_with(&root)
            || root.starts_with(&results)
            || !aft_base::live_db_files::registered_files_under(&root).is_empty()
            || aft_base::task_temp_reads::is_scratch(&root)
            || aft_base::task_temp_reads::task_directory(&root).is_some()
    }

    /// The read verdict for a static member at `identity`, its resolved
    /// location, judged by name alone with no disk access: `Some(true)` when
    /// the request may read it, `Some(false)` when the policy refuses it, and
    /// `None` when only a live check can tell. It follows the read check's
    /// steps for a regular in-root file with one name. A saved tool result is
    /// refused even when this session owns it, which can only hide a file.
    /// The existence probe that follows an allowed check is not repeated: a
    /// file that went away has nothing to show.
    #[doc(hidden)]
    pub fn static_read_decision(
        &self,
        req_id: &str,
        policy: &crate::access_policy::AccessPolicy,
        identity: &Path,
    ) -> Option<bool> {
        use crate::access_policy::AccessDecision;
        if self.output_files.result_path_for_policy(self, identity) {
            return Some(false);
        }
        let in_roots = policy.roots.iter().any(|root| identity.starts_with(root));
        if !in_roots && (self.missing_plugin_route() || super::confinement::for_request(req_id)) {
            return None;
        }
        match policy.decide_read_by_path(identity)? {
            AccessDecision::Allow => Some(true),
            AccessDecision::Deny(_) => Some(false),
            AccessDecision::Ask => None,
        }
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
