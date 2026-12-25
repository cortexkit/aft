#![doc(hidden)]

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};

use aft_base::dir_identity::DirIdentity;

use crate::data_layer::surfaces;
use crate::memory::MemoryEstimate;
use crate::parent_search::external::ExternalSearch;

use super::{App, AppContext};

mod member_verdicts;
pub use member_verdicts::MemberVerdicts;

/// A snapshot of route-held index readers and their status associations.
/// The loop owns the holds; merely looking one up cannot keep it bound.
#[derive(Default)]
pub struct ProjectFolderReaders {
    readers: HashMap<(PathBuf, String), Vec<(PathBuf, Weak<AppContext>)>>,
    agents: HashMap<PathBuf, BTreeSet<String>>,
    approved: HashMap<(PathBuf, String), Vec<(PathBuf, DirIdentity)>>,
}

impl ProjectFolderReaders {
    #[doc(hidden)]
    pub fn record_approved(
        &mut self,
        origin: &Path,
        session: &str,
        root: &Path,
        identity: DirIdentity,
    ) {
        // Configure can supply a verbatim Windows cache root. Key the
        // publication the same way the session looks up its approved folders.
        self.approved
            .entry((
                crate::path_identity::normalize_path(origin),
                session.to_owned(),
            ))
            .or_default()
            .push((root.to_path_buf(), identity));
    }

    #[doc(hidden)]
    pub fn record(
        &mut self,
        origin: &Path,
        session: &str,
        root: &Path,
        reader: &Arc<AppContext>,
        agent: Option<&str>,
    ) {
        self.readers
            .entry((origin.to_path_buf(), session.to_owned()))
            .or_default()
            .push((root.to_path_buf(), Arc::downgrade(reader)));
        if let Some(agent) = agent.filter(|agent| !agent.is_empty()) {
            self.agents
                .entry(root.to_path_buf())
                .or_default()
                .insert(agent.to_owned());
        }
    }
}

impl App {
    #[doc(hidden)]
    pub fn publish_project_folder_readers(&self, readers: ProjectFolderReaders) {
        *self.project_folder_readers.write() = readers;
    }
}

impl AppContext {
    /// Project folders published for this origin and session, even when no
    /// separate index is held. The list alone grants nothing: the access policy
    /// opens these folders to the file tools of the session's main agent only,
    /// for reading, after it has checked each directory again.
    #[doc(hidden)]
    pub fn approved_project_folders(&self, session: &str) -> Vec<PathBuf> {
        self.approved_project_folder_identities(session)
            .into_iter()
            .map(|(path, _)| path)
            .collect()
    }

    /// The published folders and the directory identities verified for them
    /// by the project folder registry, not a fresh filesystem lookup.
    #[doc(hidden)]
    pub fn approved_project_folder_identities(&self, session: &str) -> Vec<(PathBuf, DirIdentity)> {
        let Some(origin) = self.canonical_cache_root_opt() else {
            return Vec::new();
        };
        let key = (
            crate::path_identity::normalize_path(&origin),
            session.to_owned(),
        );
        self.app
            .project_folder_readers
            .read()
            .approved
            .get(&key)
            .cloned()
            .unwrap_or_default()
    }

    /// Check a discovered index member without asking for access to a path
    /// the request did not name.
    #[doc(hidden)]
    pub fn validate_index_member(
        &self,
        request: &str,
        session: &str,
        path: &Path,
        tool: super::WorkerSearchTool,
    ) -> Result<PathBuf, crate::protocol::Response> {
        // A plugin can allocate an approval ticket during validation. Other
        // routes only return a refusal to their dispatcher, so the caller
        // can honor an existing allow-once grant without issuing a new ask.
        let allow_approval = !matches!(
            crate::access_policy::current_ask_route(),
            crate::access_policy::AskRoute::Plugin { .. }
        );
        self.validate_read_path_with_approval(
            request,
            session,
            path,
            super::ReadPathPurpose::IndexMember(tool),
            allow_approval,
        )
    }

    /// Whether this call's `read` would open a file that the call found by
    /// itself in a folder it named. Permission for a folder doesn't cover all
    /// of it: the temporary folder also holds databases, other sessions'
    /// scratch and files of other accounts. The answer never asks anyone and
    /// is for files outside the project. It can be used on any thread, for as
    /// long as the call runs.
    #[doc(hidden)]
    pub fn found_file_check(
        &self,
        request: &str,
        session: &str,
    ) -> Result<Arc<dyn Fn(&Path) -> bool + Send + Sync>, crate::protocol::Response> {
        use crate::access_policy::{AccessDecision, AccessDenial, AccessOperation, AskRoute};

        let policy = self.access_policy(request)?;
        let mut scratch_policy = policy.clone();
        scratch_policy.standalone_owned_scratch = true;
        let route = crate::access_policy::current_ask_route();
        let asks_nobody = matches!(route, AskRoute::Lowered);
        let once = match route {
            AskRoute::Plugin { once, .. }
            | AskRoute::Consent { once, .. }
            | AskRoute::Elicitation { once } => once,
            _ => Vec::new(),
        };
        let registry = self.bash_background.clone();
        let session = session.to_owned();
        Ok(Arc::new(move |path| {
            let read = AccessOperation::Read;
            let identity = crate::policy_path::policy_path(path);
            let owned = registry.is_session_owned_artifact_path(&session, &identity)
                || registry.is_session_owned_scratch_path(&session, &identity)
                || registry.is_readable_task_path(&session, &identity);
            match policy.decide_resolved(read, &identity, owned) {
                AccessDecision::Allow => true,
                AccessDecision::Ask => {
                    asks_nobody || once.iter().any(|grant| grant.covers(read, &identity))
                }
                // For a plugin session, the rules of the temporary folder close
                // every scratch folder. Its own is open to it.
                AccessDecision::Deny(AccessDenial::UnsafeTemp(_)) => {
                    owned
                        && scratch_policy.decide_resolved(read, &identity, owned)
                            == AccessDecision::Allow
                }
                AccessDecision::Deny(_) => false,
            }
        }))
    }

    /// Find a held checkout for an explicit, already admitted path. Callers
    /// keep enforcing the origin context's path policy, never the reader's.
    #[doc(hidden)]
    pub fn held_project_folder(&self, session: &str, path: &Path) -> Option<(PathBuf, Arc<Self>)> {
        let origin = crate::path_identity::normalize_path(&self.canonical_cache_root_opt()?);
        let key = (origin, session.to_owned());
        if !self
            .app
            .project_folder_readers
            .read()
            .readers
            .contains_key(&key)
        {
            return None;
        }
        let path =
            crate::path_identity::normalize_path(&crate::bounded_io::canonicalize(path).ok()?);
        if path.starts_with(&key.0) {
            return None;
        }
        self.app
            .project_folder_readers
            .read()
            .readers
            .get(&key)?
            .iter()
            .filter(|(root, _)| {
                path.starts_with(root) && !root.starts_with(&key.0) && !key.0.starts_with(root)
            })
            .min_by_key(|(root, _)| root.components().count())
            .and_then(|(root, reader)| Some((root.clone(), reader.upgrade()?)))
            .filter(|(_, reader)| reader.holds_project_folder_index())
    }

    /// The actor's existing checkout. Unlike `data_checkout`, this cannot
    /// open a checkout if the last hold went away while the caller resolved
    /// its path, or if the actor has not published an index yet.
    #[doc(hidden)]
    pub fn project_folder_checkout(&self) -> Option<Arc<DataCheckout>> {
        if !self.holds_project_folder_index() || self.watcher_gap_pending() {
            return None;
        }
        self.data_checkout.lock().clone()
    }

    /// Whether this context only searches a checkout another context opened
    /// (see [`Self::pin_data_checkout`]). Such a context has no call graph
    /// whatever the `indexes.callgraph` setting says.
    #[doc(hidden)]
    pub fn searches_pinned_checkout(&self) -> bool {
        self.data_checkout_pinned.load(Ordering::Acquire)
    }

    fn holds_project_folder_index(&self) -> bool {
        self.project_folder_index_held
            .load(std::sync::atomic::Ordering::Acquire)
    }

    #[doc(hidden)]
    pub fn project_folder_agent_ids(&self) -> Vec<String> {
        if !self.holds_project_folder_index() {
            return Vec::new();
        }
        self.canonical_cache_root_opt()
            .and_then(|root| {
                let root = crate::path_identity::normalize_path(&root);
                self.app
                    .project_folder_readers
                    .read()
                    .agents
                    .get(&root)
                    .map(|ids| ids.iter().cloned().collect())
            })
            .unwrap_or_default()
    }
}

const EXTERNAL_CHECKOUT_CAP: usize = 8;

#[derive(Default)]
pub(super) struct ExternalSearchCache {
    pub(super) checkouts: Mutex<ExternalCheckouts>,
    generation: AtomicU64,
}

/// Recently used published and held external checkouts, least recent first.
/// The cached handles also go away when the owning context releases idle artifacts.
#[derive(Default)]
pub(super) struct ExternalCheckouts {
    entries: VecDeque<ExternalEntry>,
    generation: u64,
}

type ExternalEntry = (PathBuf, bool, Arc<ExternalSearch>);

impl ExternalCheckouts {
    pub(super) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn advance(&mut self, generation: u64) -> VecDeque<ExternalEntry> {
        if self.generation == generation {
            return VecDeque::new();
        }
        self.generation = generation;
        std::mem::take(&mut self.entries)
    }

    fn touch(&mut self, root: &Path, held: bool) -> Option<Arc<ExternalSearch>> {
        let index = self
            .entries
            .iter()
            .position(|(key, watched, _)| key == root && *watched == held)?;
        let entry = self
            .entries
            .remove(index)
            .expect("located external checkout");
        let search = Arc::clone(&entry.2);
        self.entries.push_back(entry);
        Some(search)
    }

    fn insert(&mut self, entry: ExternalEntry) -> Option<ExternalEntry> {
        let evicted = if self.entries.len() == EXTERNAL_CHECKOUT_CAP {
            self.entries.pop_front()
        } else {
            None
        };
        self.entries.push_back(entry);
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
        self.cached_external_search(root, false, |_| true, bind)
    }

    pub(crate) fn cached_external_search(
        &self,
        root: &Path,
        held: bool,
        matches: impl Fn(&ExternalSearch) -> bool,
        bind: impl FnOnce() -> Option<ExternalSearch>,
    ) -> Option<Arc<ExternalSearch>> {
        let mut external = self.data_external.checkouts.lock();
        let generation = self.data_external.generation.load(Ordering::Acquire);
        let obsolete = external.advance(generation);
        let cached = external.touch(root, held);
        let stale = if cached.as_ref().is_some_and(|search| !matches(search)) {
            external.entries.pop_back()
        } else {
            None
        };
        drop(external);
        drop(obsolete);
        if stale.is_none() && cached.is_some() {
            return cached;
        }
        drop((stale, cached));

        let search = Arc::new(bind()?);
        let mut external = self.data_external.checkouts.lock();
        let current = self.data_external.generation.load(Ordering::Acquire);
        let obsolete = external.advance(current);
        let mut winner = None;
        let mut evicted = None;
        if current == generation {
            if let Some(cached) = external.touch(root, held) {
                winner = Some(cached);
            } else {
                evicted = external.insert((root.to_path_buf(), held, Arc::clone(&search)));
            }
        }
        drop(external);
        drop((obsolete, evicted));
        // A raced bind may have used a different checkout or configuration.
        Some(winner.filter(|cached| matches(cached)).unwrap_or(search))
    }

    #[doc(hidden)]
    pub fn mark_external_searches_for_eviction(&self) {
        // Hold release runs on the frame loop; let a query drop obsolete checkouts.
        self.data_external
            .generation
            .fetch_add(1, Ordering::Release);
    }

    pub(super) fn with_external_checkout_memory(
        &self,
        data_layer: Option<MemoryEstimate>,
        reuse_dirty: bool,
    ) -> Option<MemoryEstimate> {
        let Some(cache) = self.data_external.checkouts.try_lock() else {
            let mut estimate = data_layer
                .unwrap_or_else(MemoryEstimate::busy)
                .gap("external_checkout_cache_busy");
            if estimate.estimated_bytes.is_some() {
                estimate.bytes_status = "partial";
            }
            return Some(estimate);
        };
        if cache.entries.is_empty() {
            return data_layer;
        }
        let handles: Vec<_> = cache
            .entries
            .iter()
            .map(|(root, _, search)| (root.as_os_str().len(), Arc::clone(search)))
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
    }
}

use crate::data_layer::checkout::DataError;
use crate::data_layer::runtime::{DataCheckout, SideCopyFamily};
use aft_store::ids::FamilyId;
use aft_store::names::PathName;
use parking_lot::{Mutex, MutexGuard};

type SideCheckoutSlot<T> = Arc<Mutex<Option<(FamilyId, Arc<T>)>>>;
type SideCheckouts<T> = HashMap<PathBuf, SideCheckout<T>>;
pub(super) type SideCallgraphs = SideCheckouts<SideCallgraph>;

/// How many other repositories a context keeps opened, each with all its
/// checkouts. The context's own repository does not count.
const OTHER_REPOSITORY_CAP: usize = 4;

pub(super) struct SideCheckout<T> {
    slot: SideCheckoutSlot<T>,
    /// For a checkout of another repository, that repository and the place of
    /// the checkout in the order of use. The largest number is the last use.
    other_repository: Option<(FamilyId, u64)>,
}

/// The context's call-graph state beyond its own checkout: the side copies'
/// graphs it opened, and the session checkout's cached read counts.
#[derive(Default)]
pub(super) struct Callgraphs {
    sides: Mutex<SideCallgraphs>,
    session_counts: Arc<ReadCountCache>,
}

impl Callgraphs {
    /// What the cached admission states hold: the session checkout's and
    /// those of the side copies it opened. A state in use by a request is
    /// left out and named, never waited for, and so is whatever a state's own
    /// estimate leaves out.
    pub(super) fn admission_memory(&self) -> MemoryEstimate {
        let mut busy = false;
        let mut states = vec![Arc::clone(&self.session_counts)];
        match self.sides.try_lock() {
            None => busy = true,
            Some(sides) => {
                for side in sides.values() {
                    match side.slot.try_lock().as_deref() {
                        None => busy = true,
                        Some(Some((_, side))) => states.push(Arc::clone(&side.read_counts)),
                        // The side copy has not been opened.
                        Some(None) => {}
                    }
                }
            }
        }
        let mut bytes = 0;
        let mut policies = 0;
        let mut partial = false;
        let mut gaps = Vec::new();
        for state in states {
            let memory = state.estimated_memory();
            let Some(held) = memory.estimated_bytes else {
                busy = true;
                continue;
            };
            bytes += held;
            policies += memory.counts["policies"];
            partial |= memory.bytes_status != "estimated";
            for gap in memory.not_estimated {
                if !gaps.contains(&gap) {
                    gaps.push(gap);
                }
            }
        }
        let mut memory = MemoryEstimate::estimated(bytes)
            .count("open_generation_handles", 0)
            .count_u64("admission_bytes", bytes)
            .count_u64("admission_policies", policies);
        memory.not_estimated = gaps;
        if busy {
            memory = memory.gap("callgraph_admission_busy");
        }
        if busy || partial {
            memory.bytes_status = "partial";
        }
        memory
    }

    /// The session checkout's cached admission state, for idle eviction to
    /// take. `None` while a request is computing it.
    pub(super) fn try_lock_session_admission(&self) -> Option<MutexGuard<'_, AdmissionSlots>> {
        self.session_counts.slots.try_lock()
    }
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
    /// Each member's verdict, and what the next view reuses of it.
    pub verdicts: Arc<MemberVerdicts>,
    /// Members to check live on every request.
    pub dynamic: Vec<PathName>,
    /// How many static members the policy refuses.
    pub static_denied: usize,
    /// How many of those are call-graph members.
    pub static_denied_graph: usize,
    /// Members whose path cannot be checked at all (not UTF-8).
    pub uncheckable: usize,
}

/// One checkout's admission state, kept across requests. Each recent policy
/// retains the members its verdicts were settled for, so changes seen under
/// one policy do not accidentally validate another policy's verdicts.
/// The session checkout, each held checkout and each side copy have their own.
#[derive(Default)]
pub struct ReadCountCache {
    slots: Mutex<AdmissionSlots>,
}

/// Recently used policies' admission state, least recent first.
#[derive(Default)]
pub(super) struct AdmissionSlots(VecDeque<PolicySlot>);

struct PolicySlot {
    policy: PolicyKey,
    /// The view the policy last settled, by name.
    view: Option<(String, Arc<ViewAdmission>)>,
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
    /// What the cached policies hold: per-file verdicts and identities, and
    /// the members that are checked live. Busy while a request computes them.
    #[doc(hidden)]
    pub fn estimated_memory(&self) -> MemoryEstimate {
        use aft_store::heap::{HeapBytes, Seen, COUNTS};
        let Some(slots) = self.slots.try_lock() else {
            return MemoryEstimate::busy();
        };
        let mut seen = Seen::new();
        let mut bytes = slots.0.capacity() * size_of::<PolicySlot>();
        for slot in &slots.0 {
            if let Some((view, admission)) = &slot.view {
                bytes += view.capacity()
                    + COUNTS
                    + size_of::<ViewAdmission>()
                    + admission.verdicts.heap_bytes(&mut seen)
                    + admission.dynamic.heap_bytes(&mut seen);
            }
        }
        let memory = MemoryEstimate::estimated(bytes as u64).count("policies", slots.0.len());
        if slots.0.is_empty() {
            return memory;
        }
        let mut memory = memory.gap("admission_policy_rules");
        memory.bytes_status = "partial";
        memory
    }

    /// The admission summary of the view named `view` under the request's
    /// read policy, cached until either changes. `compute` settles this view
    /// from the policy's verdicts for an earlier one, which are empty when
    /// the policy is new or changed.
    pub fn view_admission(
        &self,
        ctx: &AppContext,
        req_id: &str,
        session: &str,
        view: String,
        compute: impl FnOnce(&MemberVerdicts) -> ViewAdmission,
    ) -> Arc<ViewAdmission> {
        let (Ok(policy), Ok(unrestored)) = (
            ctx.access_policy(req_id),
            ctx.unrestored_launch_grants(req_id),
        ) else {
            return Arc::new(compute(&MemberVerdicts::default()));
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
        const POLICY_SLOTS: usize = 4;
        let mut guard = self.slots.lock();
        let slots = &mut guard.0;
        let mut slot = if let Some(index) = slots.iter().position(|slot| slot.policy == policy) {
            slots.remove(index).expect("located policy slot")
        } else {
            if slots.len() == POLICY_SLOTS {
                slots.pop_front();
            }
            PolicySlot { policy, view: None }
        };
        let admission = match slot.view.take() {
            Some((cached, admission)) if cached == view => admission,
            earlier => {
                let mut admission = match &earlier {
                    Some((_, earlier)) => compute(&earlier.verdicts),
                    None => compute(&MemberVerdicts::default()),
                };
                // Policies that settled the same view keep one member list.
                if let Some(verdicts) = Arc::get_mut(&mut admission.verdicts) {
                    for (_, other) in slots.iter().filter_map(|slot| slot.view.as_ref()) {
                        verdicts.share_members(&other.verdicts);
                    }
                }
                Arc::new(admission)
            }
        };
        slot.view = Some((view, Arc::clone(&admission)));
        slots.push_back(slot);
        admission
    }
}

impl AppContext {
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
        match self.path_only_read_decision(req_id, policy, identity)? {
            crate::access_policy::AccessDecision::Allow => Some(true),
            crate::access_policy::AccessDecision::Deny(_) => Some(false),
            crate::access_policy::AccessDecision::Ask => None,
        }
    }

    pub(crate) fn path_only_read_decision(
        &self,
        req_id: &str,
        policy: &crate::access_policy::AccessPolicy,
        identity: &Path,
    ) -> Option<crate::access_policy::AccessDecision> {
        use crate::access_policy::{AccessDecision, AccessDenial};
        if self.output_files.result_path_for_policy(self, identity) {
            return Some(AccessDecision::Deny(AccessDenial::Floor));
        }
        let in_roots = policy.roots.iter().any(|root| identity.starts_with(root));
        if !in_roots && (self.missing_plugin_route() || super::confinement::for_request(req_id)) {
            return None;
        }
        policy.decide_read_by_path(identity)
    }
}

fn open_in_slot<T>(
    checkouts: &Mutex<SideCheckouts<T>>,
    root: &Path,
    family: FamilyId,
    other_repository: bool,
    open: impl FnOnce() -> Result<Arc<T>, DataError>,
) -> Result<(Arc<T>, bool), DataError> {
    let slot = {
        let mut checkouts = checkouts.lock();
        let last = checkouts
            .values()
            .filter_map(|side| Some(side.other_repository?.1))
            .max();
        let side = checkouts
            .entry(root.to_path_buf())
            .or_insert_with(|| SideCheckout {
                slot: Arc::default(),
                other_repository: None,
            });
        side.other_repository = other_repository.then(|| (family, last.map_or(0, |last| last + 1)));
        Arc::clone(&side.slot)
    };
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

/// Takes the checkouts of the other repositories above the limit out of the
/// map: all but the repositories used last. The caller drops them without the
/// lock.
///
/// A checkout in use stays, and the limit is met at a later call. A request
/// holds its checkout, or its slot. A build or refresh goes on without a
/// request, so `has_running_work` tells about it. If such a checkout left the
/// map, the next call would open a second one on the same store beside it.
fn take_replaced<T>(
    checkouts: &Mutex<SideCheckouts<T>>,
    has_running_work: impl Fn(&T) -> bool,
) -> Vec<SideCheckout<T>> {
    let mut checkouts = checkouts.lock();
    let mut repositories = HashMap::<FamilyId, u64>::new();
    let mut unused = Vec::new();
    for (root, side) in checkouts.iter() {
        let Some((family, last_use)) = side.other_repository else {
            continue;
        };
        let in_use = match side.slot.try_lock().as_deref() {
            // A request opens it now, and that can fail. It counts when it is
            // open, and then its own request calls this. Or it did not open.
            None | Some(None) => continue,
            // Only the map's lock gives out a slot, and only a slot or another
            // holder gives out a checkout. So no request can start to use one
            // that has no other holder.
            Some(Some((_, checkout))) => {
                Arc::strong_count(&side.slot) > 1
                    || Arc::strong_count(checkout) > 1
                    || has_running_work(checkout)
            }
        };
        let repository = repositories.entry(family).or_default();
        *repository = (*repository).max(last_use);
        if !in_use {
            unused.push((family, root.clone()));
        }
    }
    let mut last_uses: Vec<_> = repositories.values().copied().collect();
    last_uses.sort_unstable_by(|left, right| right.cmp(left));
    let Some(&oldest_kept) = last_uses.get(OTHER_REPOSITORY_CAP - 1) else {
        return Vec::new();
    };
    unused
        .iter()
        .filter(|(family, _)| repositories[family] < oldest_kept)
        .filter_map(|(_, root)| checkouts.remove(root))
        .collect()
}

fn try_idle_slots<T>(
    checkouts: &Mutex<SideCheckouts<T>>,
) -> Option<MutexGuard<'_, SideCheckouts<T>>> {
    let slots = checkouts.try_lock()?;
    // A caller may have obtained a slot without opening it yet. Taking the
    // map then would let a second caller create a competing slot for its root.
    slots
        .values()
        .all(|side| Arc::strong_count(&side.slot) == 1)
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
        let opened = open_in_slot(
            &self.side_callgraphs.sides,
            family.root(),
            family.id(),
            family.other_repository,
            || {
                let executor = self.callgraph_executor.lock().clone();
                let checkout =
                    DataCheckout::open_callgraph_side_copy(&self.storage_dir(), executor, family)?;
                Ok(Arc::new(SideCallgraph {
                    checkout,
                    read_counts: Arc::default(),
                }))
            },
        )?;
        // A checkout that cannot be opened replaces none.
        if family.other_repository {
            drop(take_replaced(&self.side_callgraphs.sides, |side| {
                side.checkout.has_running_work()
            }));
        }
        Ok(opened)
    }

    /// The read counts cached for this context's own checkout. A cached entry
    /// names the checkout's root in its view key, so a rebound root never
    /// reuses another checkout's counts.
    #[doc(hidden)]
    pub fn session_callgraph_read_counts(&self) -> Arc<ReadCountCache> {
        Arc::clone(&self.side_callgraphs.session_counts)
    }

    /// Forget which files each recent policy may read through the call graph.
    /// The next query settles them again from the checkout and its policy.
    pub(super) fn clear_callgraph_admission(&self) {
        *self.side_callgraphs.session_counts.slots.lock() = AdmissionSlots::default();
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
                open_in_slot(cache, first, family, false, || {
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
                let result =
                    open_in_slot(cache, second, family, false, || Ok(Arc::new(2))).unwrap();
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
            let (again, cached) = open_in_slot(cache, first, family, false, || {
                panic!("second open for first root")
            })
            .unwrap();
            assert!(cached && Arc::ptr_eq(&first_value, &again));
            assert!(try_idle_slots(cache).is_some());
        });
    }

    fn other_family(name: &str) -> FamilyId {
        FamilyId::from_digest(Digest128::of(name.as_bytes()))
    }

    #[test]
    fn a_used_checkout_of_another_repository_is_not_replaced() {
        let checkouts = Mutex::new(SideCheckouts::<()>::new());
        // The first letter of a checkout names its repository.
        let open = |name: &str, other_repository| {
            let (checkout, _) = open_in_slot(
                &checkouts,
                Path::new(name),
                other_family(&name[..1]),
                other_repository,
                || Ok(Arc::new(())),
            )
            .unwrap();
            take_replaced(&checkouts, |()| false);
            checkout
        };
        let kept = || {
            let mut names: Vec<_> = checkouts
                .lock()
                .keys()
                .map(|root| root.display().to_string())
                .collect();
            names.sort();
            names.join(" ")
        };

        // The context's own repository is never counted and never replaced.
        for name in ["s1", "s2", "s3", "s4", "s5"] {
            open(name, false);
        }
        let used = open("a1", true);
        for name in ["a2", "b", "c", "d", "e"] {
            open(name, true);
        }
        assert_eq!(kept(), "a1 b c d e s1 s2 s3 s4 s5", "a1 is in use");
        drop(used);
        // A request that opens a checkout holds the slot, not the checkout.
        let slot = Arc::clone(&checkouts.lock()[Path::new("b")].slot);
        open("f", true);
        assert_eq!(kept(), "b c d e f s1 s2 s3 s4 s5", "b is in use");
        drop(slot);
        open("f", true);
        assert_eq!(kept(), "c d e f s1 s2 s3 s4 s5");
    }

    #[test]
    fn a_checkout_that_cannot_open_replaces_none() {
        let checkouts = Mutex::new(SideCheckouts::<()>::new());
        for name in ["a", "b", "c", "d"] {
            open_in_slot(
                &checkouts,
                Path::new(name),
                other_family(name),
                true,
                || Ok(Arc::new(())),
            )
            .unwrap();
        }
        let failed = open_in_slot(&checkouts, Path::new("e"), other_family("e"), true, || {
            Err(DataError::Identity("no identity".into()))
        });
        assert!(failed.is_err());
        assert!(take_replaced(&checkouts, |()| false).is_empty());
    }

    /// A request opens the fifth repository while another one repeats a call.
    #[test]
    fn a_checkout_that_is_being_opened_replaces_none() {
        let checkouts = Mutex::new(SideCheckouts::<()>::new());
        for name in ["a", "b", "c", "d"] {
            open_in_slot(
                &checkouts,
                Path::new(name),
                other_family(name),
                true,
                || Ok(Arc::new(())),
            )
            .unwrap();
        }
        let (opening, started) = mpsc::channel();
        let (release, paused) = mpsc::channel::<()>();
        let cache = &checkouts;
        let (early, failed) = std::thread::scope(move |scope| {
            let fifth = scope.spawn(move || {
                open_in_slot(cache, Path::new("e"), other_family("e"), true, || {
                    opening.send(()).unwrap();
                    paused.recv().unwrap();
                    Err(DataError::Identity("no identity".into()))
                })
                .is_err()
            });
            started
                .recv_timeout(Duration::from_secs(10))
                .expect("fifth open started");
            open_in_slot(cache, Path::new("d"), other_family("d"), true, || {
                panic!("d is open")
            })
            .unwrap();
            let early = take_replaced(cache, |()| false).len();
            release.send(()).unwrap();
            (early, fifth.join().unwrap())
        });
        assert!(failed);
        assert_eq!(early, 0, "replaced for a checkout that did not open");
        assert!(take_replaced(&checkouts, |()| false).is_empty());
    }
}
