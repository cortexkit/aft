//! Request-local root fencing for the synchronous, read-only worker surface.

use crate::{path_filters::PathFilters, protocol::Response, read_policy::ReadPolicy};
#[doc(hidden)]
pub use aft_base::confined_read::refuses;
use aft_base::cortexkit_data::AgentWorkspace;
use aft_base::live_db_files::WalkSidecarRefresh;
use aft_base::project_content::{own_agent_workspace, replace_own_agent_workspace};
#[doc(hidden)]
pub use aft_base::read_deny;
use aft_base::{network_share::Allowance, read_deny::ReadDeny};
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use serde_json::Value;
use std::{
    cell::RefCell,
    collections::{BTreeSet, HashMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
};

thread_local! {
    static FENCE: RefCell<Fence> = const {
        RefCell::new(Fence {
            requests: Vec::new(),
            remote_mutation: false,
            gate: None,
            floor_omissions: None,
            floor_filter_root: None,
            close_cortexkit_data: false,
            own_workspace: None,
            read_deny: None,
            judged: None,
            places: None,
            network_shares: None,
        })
    };
    #[cfg(any(test, feature = "test-support"))]
    static ASK_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The confined requests running on this thread, and the read policy their
/// directory walks check each entry against. Helper threads that do a
/// request's filesystem work carry a copy (see [`capture`] and [`inherit`]).
#[derive(Clone, Default)]
#[doc(hidden)]
pub struct Fence {
    requests: Vec<String>,
    remote_mutation: bool,
    gate: Option<Arc<ReadGate>>,
    floor_omissions: Option<Arc<parking_lot::Mutex<FloorOmissions>>>,
    floor_filter_root: Option<Arc<(PathBuf, PathFilters)>>,
    close_cortexkit_data: bool,
    /// The agent's working folder that belongs to this call's session. The
    /// thread's own value decides; a fence only carries it to other threads.
    own_workspace: Option<AgentWorkspace>,
    /// The paths `sandbox.read_deny` keeps out of this call's results.
    read_deny: Option<ReadDeny>,
    /// What this call's path checks decided, for the files it opens.
    judged: Option<Arc<crate::judged_call::JudgedCall>>,
    /// Who judges the files that are opened: `judged`, or the project alone for
    /// work whose results every session gets. The thread's own value decides; a
    /// fence only carries it to other threads.
    places: Option<Arc<dyn aft_base::call_places::CallPlaces>>,
    /// The network shares this call may touch.
    network_shares: Option<Allowance>,
}

#[derive(Default)]
struct FloorOmissions {
    paths: BTreeSet<PathBuf>,
    search: Option<SearchFloorOmissions>,
}

struct SearchFloorOmissions {
    root: PathBuf,
    filter: PathFilters,
    explicitly_named: Vec<PathBuf>,
    named_omissions: BTreeSet<PathBuf>,
    walk_incomplete: bool,
}

impl PartialEq for Fence {
    fn eq(&self, other: &Self) -> bool {
        self.requests == other.requests
            && self.remote_mutation == other.remote_mutation
            && self.close_cortexkit_data == other.close_cortexkit_data
            && self.own_workspace == other.own_workspace
            && self.read_deny == other.read_deny
            && self.network_shares == other.network_shares
            && match (&self.floor_filter_root, &other.floor_filter_root) {
                (Some(left), Some(right)) => Arc::ptr_eq(left, right),
                (None, None) => true,
                _ => false,
            }
            && match (&self.floor_omissions, &other.floor_omissions) {
                (Some(left), Some(right)) => Arc::ptr_eq(left, right),
                (None, None) => true,
                _ => false,
            }
            && match (&self.judged, &other.judged) {
                (Some(left), Some(right)) => Arc::ptr_eq(left, right),
                (None, None) => true,
                _ => false,
            }
            && match (&self.places, &other.places) {
                (Some(left), Some(right)) => Arc::ptr_eq(left, right),
                (None, None) => true,
                _ => false,
            }
            && match (&self.gate, &other.gate) {
                (Some(left), Some(right)) => Arc::ptr_eq(left, right),
                (None, None) => true,
                _ => false,
            }
    }
}

impl std::fmt::Debug for Fence {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Fence")
            .field("requests", &self.requests)
            .field("read_gate", &self.gate.is_some())
            .finish()
    }
}

impl Fence {
    /// Optional background work may outlive its reply. Keep its read authority,
    /// but do not let it append omissions to a response that is already sent.
    #[doc(hidden)]
    pub fn without_floor_disclosure(mut self) -> Self {
        self.floor_omissions = None;
        self.read_deny = self.read_deny.map(|deny| deny.uncounted());
        self
    }

    /// Where a reply collects the closed paths it left out. The runners' saved
    /// tool outputs are never named: they are no part of any search, and no
    /// other request would open them.
    fn omissions_for(&self, path: &Path) -> Option<&parking_lot::Mutex<FloorOmissions>> {
        self.floor_omissions
            .as_deref()
            .filter(|_| !crate::project_content::in_saved_outputs(path))
    }

    #[doc(hidden)]
    pub fn for_floor_filter_root(mut self, root: &Path, filters: &PathFilters) -> Self {
        if self.floor_omissions.is_some() {
            self.floor_filter_root = Some(Arc::new((root.to_path_buf(), filters.clone())));
        }
        self
    }

    /// An indexed read already matched the candidate. Keep the existing name
    /// check for unscoped calls, but use both forms for a scoped read failure.
    #[doc(hidden)]
    pub fn for_indexed_floor_filter_root(self, root: &Path, filters: &PathFilters) -> Self {
        if filters.has_secondary_filter_root() {
            self.for_floor_filter_root(root, filters)
        } else {
            self
        }
    }

    /// The caller already matched this candidate with its discovery filters.
    #[doc(hidden)]
    pub fn record_matched_floor(&self, path: &Path) {
        self.record_floor(path);
    }

    #[doc(hidden)]
    pub fn record_floor(&self, path: &Path) {
        if let Some(omissions) = self.omissions_for(path) {
            let mut omissions = omissions.lock();
            omissions.paths.insert(path.to_path_buf());
            if let Some(search) = &mut omissions.search {
                let (root, filters) = self
                    .floor_filter_root
                    .as_deref()
                    .map_or((&search.root, &search.filter), |(root, filters)| {
                        (root, filters)
                    });
                if filters.matches_include_name(root, path)
                    || search.explicitly_named.iter().any(|named| named == path)
                {
                    search.named_omissions.insert(path.to_path_buf());
                }
            }
        }
    }

    #[doc(hidden)]
    pub fn record_source_exclusion(&self, path: &Path) {
        if self.floor_omissions.is_some()
            && (crate::project_content::is_cortexkit_data_read_denied(path)
                || crate::project_content::storage_root_for_path(
                    path,
                    &crate::access_policy::StoragePaths,
                )
                .is_some()
                || crate::db::file_identity::is_live_sqlite_file(path))
        {
            self.record_floor(path);
        }
    }

    #[doc(hidden)]
    pub fn record_matched_source_exclusion(&self, path: &Path) {
        if self.floor_omissions.is_some()
            && (crate::project_content::is_cortexkit_data_read_denied(path)
                || crate::project_content::storage_root_for_path(
                    path,
                    &crate::access_policy::StoragePaths,
                )
                .is_some()
                || crate::db::file_identity::is_live_sqlite_file(path))
        {
            self.record_matched_floor(path);
        }
    }

    fn active(&self) -> bool {
        !self.requests.is_empty()
    }

    /// Whether a walk may yield `path` (a file, or a directory to descend
    /// into). For a confined walk the read policy is the one `read` applies
    /// to a single path: inside the confined root and not blocked by a setting
    /// such as `sandbox.read_deny`. Any other walk leaves out only what
    /// `sandbox.read_deny` and `sandbox.close_cortexkit_data` name. A denied
    /// path is remembered so the reply can say how many paths were left out.
    #[doc(hidden)]
    pub fn admits_walk_entry(&self, path: &Path) -> bool {
        self.admits_walk_entry_kind(path, false)
    }

    pub fn admits_walk_entry_kind(&self, path: &Path, is_dir: bool) -> bool {
        self.admits_entry(path, is_dir, None)
    }

    pub fn admits_dirent(&self, entry: &ignore::DirEntry) -> bool {
        self.admits_walk_entry_kind(
            entry.path(),
            entry.file_type().is_some_and(|kind| kind.is_dir()),
        )
    }

    fn admits_entry(
        &self,
        path: &Path,
        is_dir: bool,
        sidecars: Option<&WalkSidecarRefresh>,
    ) -> bool {
        if crate::project_content::in_saved_outputs(path) {
            return false;
        }
        if self.close_cortexkit_data
            && crate::project_content::is_cortexkit_data_outside_carveouts(path)
            && !self
                .own_workspace
                .as_ref()
                .is_some_and(|own| own.holds(path))
        {
            self.record_floor(path);
            return false;
        }
        if !self.active() {
            return !self
                .read_deny
                .as_ref()
                .is_some_and(|deny| deny.leaves_out_walk_entry(path, is_dir));
        }
        // A confined thread without its read policy fails closed.
        let Some(gate) = &self.gate else {
            return false;
        };
        if sidecars.map_or_else(
            || gate.admits(path),
            |sidecars| gate.decide(path, Some(sidecars)),
        ) {
            return is_dir
                || !self
                    .read_deny
                    .as_ref()
                    .is_some_and(|deny| deny.rule_filter().is_some() && deny.leaves_out(path));
        }
        gate.denied.lock().insert(path.to_path_buf());
        false
    }
}

#[cfg(test)]
mod ignore_probe_tests {
    use super::*;

    #[test]
    fn grep_ignore_disclosure_detached_fence_keeps_authority_not_output_collector() {
        let dir = tempfile::tempdir().unwrap();
        let gate = Arc::new(ReadGate::new(
            dir.path().to_path_buf(),
            Arc::new(|_, _| true),
        ));
        let omissions = Arc::new(parking_lot::Mutex::new(FloorOmissions::default()));
        let original = Fence {
            requests: vec!["probe-fence".to_string()],
            remote_mutation: false,
            gate: Some(Arc::clone(&gate)),
            floor_omissions: Some(Arc::clone(&omissions)),
            floor_filter_root: None,
            close_cortexkit_data: false,
            own_workspace: None,
            read_deny: None,
            judged: None,
            places: None,
            network_shares: None,
        };
        let detached = original.clone().without_floor_disclosure();
        assert_eq!(detached.requests, original.requests);
        assert!(Arc::ptr_eq(detached.gate.as_ref().unwrap(), &gate));
        detached.record_matched_floor(&dir.path().join("not-reported"));
        assert!(omissions.lock().paths.is_empty());
        original.record_matched_floor(&dir.path().join("still-reported"));
        assert_eq!(omissions.lock().paths.len(), 1);
    }

    #[test]
    fn closed_names_match_relative_path_patterns_in_walk_and_index_scopes() {
        let root = Path::new("project");
        let filters = crate::path_filters::build_path_filters(
            &["notes/project-relative".into(), "folder-relative".into()],
            &[],
        )
        .unwrap();
        for indexed in [false, true] {
            with_floor_disclosure(|| {
                set_floor_name_filter(root, &filters, vec![]);
                let notes = root.join("notes");
                let project_relative = notes.join("project-relative");
                let folder_relative = notes.join("folder-relative");
                let fence = if indexed {
                    capture().for_indexed_floor_filter_root(
                        root,
                        &filters.clone().with_secondary_filter_root(&notes),
                    )
                } else {
                    capture().for_floor_filter_root(
                        &notes,
                        &filters.clone().with_secondary_filter_root(root),
                    )
                };
                fence.record_floor(&project_relative);
                fence.record_floor(&folder_relative);
                fence.record_floor(&notes.join("unnamed"));
                assert_eq!(
                    fence
                        .floor_omissions
                        .as_ref()
                        .unwrap()
                        .lock()
                        .search
                        .as_ref()
                        .unwrap()
                        .named_omissions,
                    BTreeSet::from([project_relative, folder_relative])
                );
                Response::error("test", "test", "test")
            });
        }
    }
}

/// Carry omission reporting through the same helper-thread scope as read policy.
#[doc(hidden)]
pub fn with_floor_disclosure(run: impl FnOnce() -> Response) -> Response {
    let omissions = Arc::new(parking_lot::Mutex::new(FloorOmissions::default()));
    let mut fence = capture();
    fence.floor_omissions = Some(omissions.clone());
    let mut response = inherit(fence, run);
    let omissions = omissions.lock();
    if !omissions.paths.is_empty() {
        if crate::bounded_io::skip_disclosure_active() {
            let names = if let Some(search) = &omissions.search {
                response.data["closed_paths_left_out"] = serde_json::json!({
                    "count": omissions.paths.len(),
                    "at_least": search.walk_incomplete,
                });
                &search.named_omissions
            } else {
                &omissions.paths
            };
            for path in names {
                crate::bounded_io::note_skipped_file(path, "denied_floor");
            }
        } else {
            // Other commands own their skip order, completeness and rendering.
            // Preserve their uncapped floor report: search/grep's 20-name cap
            // and result-list trailer do not belong on these response surfaces.
            let skipped = omissions.paths.iter().map(|path| serde_json::json!({"file":path.display().to_string(),"reason":"denied_floor"}));
            if let Some(existing) = response.data["skipped_files"].as_array_mut() {
                existing.extend(skipped);
            } else {
                response.data["skipped_files"] = Value::Array(skipped.collect());
            }
            response.data["complete"] = serde_json::json!(false);
        }
    }
    response
}

#[doc(hidden)]
pub fn set_floor_name_filter(root: &Path, filter: &PathFilters, explicitly_named: Vec<PathBuf>) {
    FENCE.with(|fence| {
        if let Some(omissions) = &fence.borrow().floor_omissions {
            omissions.lock().search = Some(SearchFloorOmissions {
                root: root.to_path_buf(),
                filter: filter.clone(),
                explicitly_named,
                named_omissions: BTreeSet::new(),
                walk_incomplete: false,
            });
        }
    });
}

#[doc(hidden)]
pub fn note_incomplete_floor_walk() {
    FENCE.with(|fence| {
        if let Some(omissions) = &fence.borrow().floor_omissions {
            if let Some(search) = &mut omissions.lock().search {
                search.walk_incomplete = true;
            }
        }
    });
}

/// The read policy one confined call checks walked paths against, snapshotted
/// once per call so a walk does not rebuild it for every entry.
#[doc(hidden)]
pub struct ReadGate {
    root: PathBuf,
    decision: GateDecision,
    /// What `decision` said about each path this call asked for. Index lanes
    /// ask about the same file several times, and each answer resolves links.
    decided: parking_lot::Mutex<HashMap<PathBuf, bool>>,
    /// Paths the walks of this call left out because the policy denies them.
    /// A set, so a path met by two walks of one call is counted once.
    denied: parking_lot::Mutex<HashSet<PathBuf>>,
}

type GateDecision = Arc<dyn Fn(&Path, Option<&WalkSidecarRefresh>) -> bool + Send + Sync>;

impl ReadGate {
    #[doc(hidden)]
    pub fn new(root: PathBuf, decision: GateDecision) -> Self {
        Self {
            root,
            decision,
            decided: parking_lot::Mutex::new(HashMap::new()),
            denied: parking_lot::Mutex::new(HashSet::new()),
        }
    }

    fn admits(&self, path: &Path) -> bool {
        // A saved output of the calling session lies outside every root. The
        // call was allowed to open this one file.
        if aft_base::task_temp_reads::is_admitted_saved_output(path) {
            return true;
        }
        if let Some(known) = self.decided.lock().get(path) {
            return *known;
        }
        let admitted = self.decide(path, None);
        self.decided.lock().insert(path.to_path_buf(), admitted);
        admitted
    }

    fn decide(&self, path: &Path, sidecars: Option<&WalkSidecarRefresh>) -> bool {
        if aft_base::task_temp_reads::is_admitted_saved_output(path) {
            return true;
        }
        // Resolving a path on another computer already signs in there.
        !self.on_other_network_share(path) && (self.decision)(path, sidecars)
    }

    fn on_other_network_share(&self, path: &Path) -> bool {
        aft_base::confined_read::names_other_network_share(&path.to_string_lossy(), &self.root)
    }
}

/// A call's root confinement check, taken on the call's own thread for work
/// that may run on another one. It refuses nothing for an unconfined call.
#[derive(Clone)]
#[doc(hidden)]
pub struct ReadCheck {
    active: bool,
    gate: Option<Arc<ReadGate>>,
}

impl ReadCheck {
    #[doc(hidden)]
    pub fn current() -> Self {
        FENCE.with(|fence| Self::of(&fence.borrow()))
    }

    fn of(fence: &Fence) -> Self {
        Self {
            active: fence.active(),
            gate: fence.gate.clone(),
        }
    }

    /// Whether the call may not read `path`: it is outside the confined root,
    /// or the read policy denies it. A confined call without its read policy
    /// may read nothing.
    #[doc(hidden)]
    pub fn refuses(&self, path: &Path) -> bool {
        self.active && !self.gate.as_ref().is_some_and(|gate| gate.admits(path))
    }
}

#[doc(hidden)]
pub fn with_gate<R>(gate: ReadGate, run: impl FnOnce() -> R) -> R {
    // Gate assignment deliberately outlives this call, until the enclosing fence is restored.
    let mut fence = capture();
    fence.gate = Some(Arc::new(gate));
    replace_fence(fence);
    run()
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn note_ask() {
    ASK_CALLS.with(|calls| calls.set(calls.get() + 1));
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn ask_calls() -> usize {
    ASK_CALLS.with(|calls| calls.get())
}

pub fn active() -> bool {
    FENCE.with(|fence| fence.borrow().active())
}

#[doc(hidden)]
pub fn remote_mutation() -> bool {
    FENCE.with(|fence| fence.borrow().remote_mutation)
}

#[doc(hidden)]
pub fn admits_path_metadata(identity: &Path) -> bool {
    match crate::bounded_io::metadata(identity) {
        Ok(_) => true,
        // Remote edit tools can create files after the root and access checks.
        // For those calls, only a missing location is not an I/O refusal.
        Err(error) => remote_mutation() && error.kind() == std::io::ErrorKind::NotFound,
    }
}

#[doc(hidden)]
pub fn with_remote_mutation<T>(mutation: bool, run: impl FnOnce() -> T) -> T {
    if mutation {
        let mut fence = capture();
        fence.remote_mutation = true;
        inherit(fence, run)
    } else {
        run()
    }
}

#[doc(hidden)]
pub fn for_request(id: &str) -> bool {
    FENCE.with(|fence| fence.borrow().requests.iter().any(|request| request == id))
}

#[doc(hidden)]
pub fn capture() -> Fence {
    let mut fence = FENCE.with(|fence| fence.borrow().clone());
    fence.own_workspace = own_agent_workspace();
    fence.places = aft_base::call_places::current();
    fence
}

struct FenceScope {
    previous: Option<Fence>,
}

/// Keep the opaque helper carrier identical to the typed thread-local fence.
/// A standalone gate remains installed even without an active request.
fn replace_fence(fence: Fence) -> Fence {
    let factory: Option<crate::bounded_io::CarryFactory> = if fence == Fence::default() {
        None
    } else {
        let carried = fence.clone();
        Some(Arc::new(move || {
            let fence = carried.clone();
            Ok(Box::new(move || Ok(Box::new(FenceScope::enter(fence)))))
        }))
    };
    crate::project_content::set_close_cortexkit_data(fence.close_cortexkit_data);
    read_deny::set_current(fence.read_deny.clone());
    aft_base::network_share::set_current(fence.network_shares.clone());
    aft_base::confined_read::set_current(fence.active().then(|| {
        let check = ReadCheck::of(&fence);
        Arc::new(move |path: &Path| !check.refuses(path)) as aft_base::confined_read::Admits
    }));
    let places = aft_base::call_places::replace_current(fence.places.clone());
    let own_workspace = replace_own_agent_workspace(fence.own_workspace.clone());
    let mut previous = FENCE.with(|current| current.replace(fence));
    previous.own_workspace = own_workspace;
    previous.places = places;
    let restore = previous.clone();
    crate::bounded_io::replace_carry_factory(
        factory,
        Box::new(move || {
            replace_fence(restore);
        }),
    );
    previous
}

impl FenceScope {
    fn enter(fence: Fence) -> Self {
        Self {
            previous: Some(replace_fence(fence)),
        }
    }
}

impl Drop for FenceScope {
    fn drop(&mut self) {
        if let Some(previous) = self.previous.take() {
            replace_fence(previous);
        }
    }
}

#[doc(hidden)]
pub fn inherit<R>(fence: Fence, run: impl FnOnce() -> R) -> R {
    let _scope = FenceScope::enter(fence);
    run()
}

#[doc(hidden)]
pub fn with_closed_cortexkit_data<R>(close: bool, run: impl FnOnce() -> R) -> R {
    if close {
        let mut fence = capture();
        fence.close_cortexkit_data = true;
        inherit(fence, run)
    } else {
        run()
    }
}

/// Restores the thread's earlier agent workspace when dropped.
#[doc(hidden)]
pub struct OwnWorkspaceGuard {
    _fence: FenceScope,
}

/// Let the call on this thread, and the threads that work for it, treat
/// `own` as its project until the guard is dropped. Only the call's own
/// project may name it: a call that reads another project's index keeps its
/// own value.
#[doc(hidden)]
#[must_use]
pub fn own_workspace_guard(own: Option<AgentWorkspace>) -> Option<OwnWorkspaceGuard> {
    let mut fence = capture();
    if fence.own_workspace == own {
        return None;
    }
    fence.own_workspace = own;
    Some(OwnWorkspaceGuard {
        _fence: FenceScope::enter(fence),
    })
}

/// Ends the record of a call's path checks when dropped.
#[doc(hidden)]
pub struct JudgedCallGuard {
    _fence: FenceScope,
}

/// Remember what the path checks of the call on this thread decide, until the
/// guard is dropped. The files that the call opens afterwards, here and on the
/// threads that work for it, are compared with that. `project` builds the
/// policy for names that no check saw. Only the entry points of a call use this.
#[doc(hidden)]
#[must_use]
pub fn judged_call_guard(
    project: impl FnOnce() -> crate::access_policy::AccessPolicy + Send + 'static,
) -> JudgedCallGuard {
    enter_judged_call(crate::judged_call::JudgedCall::new(project))
}

/// The same for a call that is confined to the roots of `policy`, which judges
/// its paths. What an earlier record of the call allowed ends here.
#[doc(hidden)]
#[must_use]
pub fn confined_judged_call_guard(policy: crate::access_policy::AccessPolicy) -> JudgedCallGuard {
    enter_judged_call(crate::judged_call::JudgedCall::confined(policy))
}

fn enter_judged_call(judged: crate::judged_call::JudgedCall) -> JudgedCallGuard {
    enter_judged(Arc::new(judged))
}

/// Let `judged` judge the files that this thread and its helpers open.
fn enter_judged(judged: Arc<crate::judged_call::JudgedCall>) -> JudgedCallGuard {
    let mut fence = capture();
    fence.places = Some(Arc::clone(&judged) as Arc<dyn aft_base::call_places::CallPlaces>);
    fence.judged = Some(judged);
    JudgedCallGuard {
        _fence: FenceScope::enter(fence),
    }
}

/// Keep the record of a call, which [`judged_call`] gave on the call's own
/// thread, on a thread that works for it.
#[doc(hidden)]
#[must_use]
pub fn carry_judged_call(
    judged: Option<Arc<crate::judged_call::JudgedCall>>,
) -> Option<JudgedCallGuard> {
    let judged = judged?;
    if judged_call().is_some_and(|current| Arc::ptr_eq(&current, &judged)) {
        return None;
    }
    Some(enter_judged(judged))
}

/// The record that [`judged_call_guard`] started for the call on this thread.
#[doc(hidden)]
pub fn judged_call() -> Option<Arc<crate::judged_call::JudgedCall>> {
    FENCE.with(|fence| fence.borrow().judged.clone())
}

/// Restores the thread's earlier denied paths when dropped.
#[doc(hidden)]
pub struct ReadDenyGuard {
    _fence: FenceScope,
}

/// Keep the paths `sandbox.read_deny` lists out of the results of the call on
/// this thread until the guard is dropped. A call made inside another keeps
/// the outer call's count.
#[doc(hidden)]
#[must_use]
pub fn read_deny_guard(configured: &[PathBuf], home: &Path) -> Option<ReadDenyGuard> {
    let current = read_deny::current();
    match &current {
        None if configured.is_empty() => None,
        Some(deny) if deny.is_for(configured) => None,
        _ => carry_read_deny(
            current
                .and_then(|deny| {
                    deny.rule_filter()
                        .map(|rules| ReadDeny::with_rule_filter(configured, home, rules.clone()))
                })
                .or_else(|| ReadDeny::new(configured, home)),
        ),
    }
}

/// Keep a call's denied paths, which [`read_deny::current`] gave on the call's
/// own thread, on a thread that works for it.
#[doc(hidden)]
#[must_use]
pub fn carry_read_deny(deny: Option<ReadDeny>) -> Option<ReadDenyGuard> {
    let mut fence = capture();
    if fence.read_deny == deny {
        return None;
    }
    fence.read_deny = deny;
    Some(ReadDenyGuard {
        _fence: FenceScope::enter(fence),
    })
}

/// Restores the thread's earlier allowance for network shares when dropped.
#[doc(hidden)]
pub struct NetworkShareGuard {
    _fence: FenceScope,
}

/// Let the call on this thread, and the helper threads that work for it,
/// touch only the network shares in `allowance` until the guard is dropped.
#[doc(hidden)]
#[must_use]
pub fn allow_network_shares(allowance: Allowance) -> NetworkShareGuard {
    let mut fence = capture();
    fence.network_shares = Some(allowance);
    NetworkShareGuard {
        _fence: FenceScope::enter(fence),
    }
}

/// How many paths this thread's call has left out because the read policy
/// denies them.
#[doc(hidden)]
pub fn denied_count() -> usize {
    FENCE.with(|fence| {
        let fence = fence.borrow();
        let walked = fence
            .gate
            .as_ref()
            .map_or(0, |gate| gate.denied.lock().len());
        // A confined walk counts what its gate refused; the same paths can
        // also have been left out of an index's answer.
        walked.max(fence.read_deny.as_ref().map_or(0, ReadDeny::count))
    })
}

/// The line that says how many paths the read policy kept out of a reply. It
/// never names one.
#[doc(hidden)]
pub fn denied_note(count: usize) -> String {
    format!(
        "({count} path(s) under the walked directory are denied by the read policy and were skipped.)"
    )
}

/// Record in a finished reply how many paths `sandbox.read_deny` kept out of
/// it, unless the command said so itself. The tool's text gets the line from
/// this count.
#[doc(hidden)]
pub fn count_denied(response: &mut Response) {
    let count = read_deny::current().map_or(0, |deny| deny.count());
    if count > 0 && response.data.is_object() {
        let known = &mut response.data["skipped_denied"];
        if known.is_null() {
            *known = serde_json::json!(count);
        }
    }
}

/// Say in a walk's reply how many paths the read policy kept out of it, so a
/// skipped file is never silent: `skipped_denied` carries the count and the
/// text gains a note. Only the count is reported; a denied path's name is not.
#[doc(hidden)]
pub fn disclose_denied(body: &mut Value) {
    let count = denied_count();
    if count == 0 {
        return;
    }
    body["skipped_denied"] = serde_json::json!(count);
    let note = denied_note(count);
    let text = body["text"].as_str().unwrap_or_default();
    // A directory outline ends its text with a structure footer that the
    // formatter peels off by suffix, so the note goes before that footer.
    let footer = body
        .get("structure_footer")
        .and_then(Value::as_str)
        .filter(|footer| !footer.is_empty());
    let split = footer.and_then(|footer| {
        text.strip_suffix(&format!("\n{footer}"))
            .map(|head| (head, footer))
    });
    let text = match split {
        Some((head, footer)) => format!("{}\n\n{note}\n{footer}", head.trim_end_matches('\n')),
        None if text.is_empty() => note,
        None => format!("{}\n\n{note}", text.trim_end_matches('\n')),
    };
    body["text"] = Value::String(text);
}

/// Whether a walk on this thread may start at `root`. A confined walk checks
/// its starting path against the same gate as every entry under it: inside
/// the confined root and admitted by the read policy. The request's earlier
/// path check normally refuses such a root first; this keeps the walk itself
/// from starting outside the fence when a caller skipped that check.
/// A refused root is not counted among the call's skipped entries, because
/// the call is refused rather than trimmed.
#[doc(hidden)]
pub fn admits_walk_root(root: &Path) -> bool {
    if crate::project_content::is_in_closed_cortexkit_data(root) {
        return false;
    }
    FENCE.with(|fence| {
        let fence = fence.borrow();
        // Resolving the root here lets the walk compare every entry below it
        // by name alone.
        if fence
            .read_deny
            .as_ref()
            .is_some_and(|deny| deny.holds_walk_root(root))
        {
            return false;
        }
        // A confined thread without its read policy fails closed.
        !fence.active() || fence.gate.as_ref().is_some_and(|gate| gate.admits(root))
    })
}

/// [`admits_walk_root`] as a request result: a refused root gets the same
/// refusal the confined path check gives.
#[doc(hidden)]
pub fn check_walk_root(id: &str, root: &Path) -> Result<(), Response> {
    if crate::project_content::closes_cortexkit_data() {
        if let Some(data_root) = crate::project_content::cortexkit_data_floor_root(root) {
            return Err(Response::error(
                id,
                "denied_floor",
                aft_base::cortexkit_data::closed_denial_message(data_root, root, root),
            ));
        }
    }
    if admits_walk_root(root) {
        Ok(())
    } else if !active() {
        Err(Response::error(
            id,
            "denied_floor",
            format!(
                "path '{}' is denied by the access policy floor",
                root.display()
            ),
        ))
    } else {
        Err(refusal(id, root))
    }
}

#[doc(hidden)]
pub fn refusal(id: &str, input: &Path) -> Response {
    Response::error(
        id,
        "path_outside_confined_root",
        format!(
            "path '{}' is not available in this confined root",
            input.display()
        ),
    )
}

/// Run `run` as confined request `id`: path checks for `id` refuse anything
/// outside the root, and directory walks on this thread (and on helper
/// threads that inherit the fence) check each entry against the call's read
/// policy, built here once.
#[doc(hidden)]
pub fn with_root<R>(id: &str, run: impl FnOnce() -> Result<R, Response>) -> Result<R, Response> {
    let mut fence = capture();
    fence.requests.push(id.to_owned());
    let _scope = FenceScope::enter(fence);
    run()
}

/// Refuse `input`, a location as the caller spelled it, unless a confined call
/// may read it. An address with a scheme and a path on another computer are
/// refused by their text, before anything resolves them.
#[doc(hidden)]
pub fn check_input(
    ctx: &dyn ReadPolicy,
    id: &str,
    session: &str,
    input: &str,
) -> Result<(), Response> {
    let on_other_network_share = FENCE.with(|fence| {
        let fence = fence.borrow();
        fence
            .gate
            .as_ref()
            .is_none_or(|gate| gate.on_other_network_share(Path::new(input)))
    });
    if input.contains("://") || on_other_network_share {
        return Err(refusal(id, Path::new(input)));
    }
    ctx.validate_read_path(id, session, Path::new(input))
        .map(|_| ())
}

/// The argument keys that name a location, at the top level of a call or in
/// one entry of a zoom batch.
const LOCATION_KEYS: [&str; 6] = ["path", "filePath", "target", "directory", "files", "url"];

/// The value of each location key `value` holds. Tools trim argument keys, so
/// a padded key names a location too.
#[doc(hidden)]
pub fn locations(value: &Value) -> impl Iterator<Item = &Value> {
    value
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(key, _)| LOCATION_KEYS.contains(&key.trim()))
        .map(|(_, value)| value)
}

/// Validate original spellings before translation can join them onto a root or
/// reinterpret an absent file as a repository selector or remote resource.
///
/// Zoom answers each entry of a batch on its own, so a batch is refused here
/// only when no entry may be read; zoom itself refuses the others.
#[doc(hidden)]
pub fn preflight(
    ctx: &dyn ReadPolicy,
    id: &str,
    session: &str,
    args: &Value,
) -> Result<(), Response> {
    fn validate(
        ctx: &dyn ReadPolicy,
        id: &str,
        session: &str,
        value: &Value,
    ) -> Result<(), Response> {
        if let Some(input) = value.as_str() {
            check_input(ctx, id, session, input)?;
        } else if let Some(items) = value.as_array() {
            for item in items {
                validate(ctx, id, session, item)?;
            }
        }
        Ok(())
    }
    for value in locations(args) {
        validate(ctx, id, session, value)?;
    }
    let mut entries = Vec::new();
    for (key, value) in args.as_object().into_iter().flatten() {
        if matches!(key.trim(), "batch" | "targets") {
            // Hosts also send the list as a string holding its JSON.
            let parsed = value
                .as_str()
                .and_then(|text| serde_json::from_str(text).ok());
            match parsed.unwrap_or_else(|| value.clone()) {
                Value::Array(items) => entries.extend(items),
                item => entries.push(item),
            }
        }
    }
    let mut first_refusal = None;
    let mut readable = entries.is_empty();
    for entry in &entries {
        match locations(entry).try_for_each(|value| validate(ctx, id, session, value)) {
            Ok(()) => readable = true,
            Err(refusal) => first_refusal = first_refusal.or(Some(refusal)),
        }
    }
    if let Some(refusal) = first_refusal.filter(|_| !readable) {
        return Err(refusal);
    }
    ctx.validate_read_path(id, session, Path::new("."))?;
    Ok(())
}

/// Ignore rules for a confined walk, read only from ignore files the confined
/// root itself holds.
///
/// An unconfined walk lets the `ignore` crate load rules from global excludes,
/// `.git/info/exclude`, parent directories above the root, and ignore files
/// that are symlinks to anywhere. A confined walk turns all of that off (see
/// `apply_project_ignore_rules`) and filters entries through this instead: in
/// each directory from the root down, an ignore file counts only when it is a
/// regular file (never a symlink) that the call's read policy admits, and it
/// is opened without following links.
///
/// `names` lists the ignore file names the unconfined walk honors, highest
/// precedence first. As in the `ignore` crate, the first family with a
/// matching rule decides, and within a family the deepest directory's rule
/// wins; `.gitignore` rules stop at the nearest directory holding `.git`.
#[doc(hidden)]
pub struct ConfinedIgnoreRules {
    fence: Fence,
    names: &'static [&'static str],
    sidecars: WalkSidecarRefresh,
    directories: parking_lot::Mutex<HashMap<PathBuf, Arc<DirectoryRules>>>,
}

struct DirectoryRules {
    /// One matcher per entry of [`ConfinedIgnoreRules::names`].
    matchers: Vec<Option<Gitignore>>,
    has_git: bool,
}

/// The ignore families a confined grep or glob walk honors.
#[doc(hidden)]
pub const SEARCH_IGNORE_FILES: &[&str] = &[".aftignore", ".ignore", ".gitignore"];
/// The ignore families a confined outline directory walk honors.
#[doc(hidden)]
pub const OUTLINE_IGNORE_FILES: &[&str] = &[".ignore", ".gitignore"];
/// The ignore family a confined outline files-mode walk honors.
#[doc(hidden)]
pub const OUTLINE_FILES_IGNORE_FILES: &[&str] = &[".gitignore"];

/// Largest ignore file a confined walk reads; a larger one is not applied.
const MAX_IGNORE_FILE_BYTES: u64 = 1024 * 1024;

impl ConfinedIgnoreRules {
    /// Rules for a walk on this thread, or `None` when no confined call runs.
    #[doc(hidden)]
    pub fn current(names: &'static [&'static str]) -> Option<Arc<Self>> {
        let fence = capture();
        fence.active().then(|| {
            Arc::new(Self {
                fence,
                names,
                sidecars: WalkSidecarRefresh::default(),
                directories: parking_lot::Mutex::new(HashMap::new()),
            })
        })
    }

    /// The read policy check for a walked entry, recording a denial; see
    /// [`Fence::admits_walk_entry`].
    #[doc(hidden)]
    pub fn admits(&self, path: &Path) -> bool {
        self.admits_kind(path, false)
    }

    pub fn admits_kind(&self, path: &Path, is_dir: bool) -> bool {
        self.fence.admits_entry(path, is_dir, Some(&self.sidecars))
    }

    #[doc(hidden)]
    pub fn sidecar_refresh(&self) -> &WalkSidecarRefresh {
        &self.sidecars
    }

    /// Whether the confined root's own ignore files exclude `path`.
    #[doc(hidden)]
    pub fn is_ignored(&self, path: &Path, is_dir: bool) -> bool {
        self.is_ignored_with_root(path, is_dir, None)
    }

    /// Ignore files above a folder explicitly named in a glob do not apply,
    /// but all file reads still use the original confinement gate.
    #[doc(hidden)]
    pub fn is_ignored_below(&self, path: &Path, is_dir: bool, root: &Path) -> bool {
        self.is_ignored_with_root(path, is_dir, Some(root))
    }

    fn is_ignored_with_root(&self, path: &Path, is_dir: bool, ignore_root: Option<&Path>) -> bool {
        let Some(root) = self.fence.gate.as_ref().map(|gate| gate.root.as_path()) else {
            return false;
        };
        let ignore_root = ignore_root.map(crate::path_identity::normalize_path);
        let root = ignore_root
            .as_deref()
            .filter(|ignore_root| ignore_root.starts_with(root))
            .unwrap_or(root);
        // The gate's root has the Windows verbatim prefix (`\\?\C:\...`)
        // stripped, but a walk started from a canonicalized path yields entries
        // that keep it. Compare, load and match in the root's spelling, or no
        // directory would count as inside the root and no rule would apply.
        // Only this local copy changes; the walk's paths stay as they are.
        let path = crate::path_identity::normalize_path(path);
        let path = path.as_path();
        let Some(parent) = path.parent() else {
            return false;
        };
        let chain = parent
            .ancestors()
            .take_while(|directory| directory.starts_with(root))
            .map(|directory| self.directory(directory))
            .collect::<Vec<_>>();
        for (index, name) in self.names.iter().enumerate() {
            for rules in &chain {
                if let Some(matcher) = &rules.matchers[index] {
                    let matched = matcher.matched(path, is_dir);
                    if matched.is_ignore() {
                        return true;
                    }
                    if matched.is_whitelist() {
                        return false;
                    }
                }
                if *name == ".gitignore" && rules.has_git {
                    break;
                }
            }
        }
        false
    }

    fn directory(&self, directory: &Path) -> Arc<DirectoryRules> {
        if let Some(rules) = self.directories.lock().get(directory) {
            return Arc::clone(rules);
        }
        let rules = Arc::new(DirectoryRules {
            matchers: self
                .names
                .iter()
                .map(|name| self.load(directory, name))
                .collect(),
            has_git: std::fs::symlink_metadata(directory.join(".git")).is_ok(),
        });
        self.directories
            .lock()
            .insert(directory.to_path_buf(), Arc::clone(&rules));
        rules
    }

    fn load(&self, directory: &Path, name: &str) -> Option<Gitignore> {
        let file = directory.join(name);
        let metadata = std::fs::symlink_metadata(&file).ok()?;
        let admitted = self
            .fence
            .gate
            .as_ref()
            .is_some_and(|gate| gate.decide(&file, None));
        if !metadata.file_type().is_file()
            || !admitted
            || !aft_base::cloud_files::content_is_local(&file, &metadata)
        {
            return None;
        }
        let text = String::from_utf8(read_without_following(&file).ok()?).ok()?;
        let mut builder = GitignoreBuilder::new(directory);
        for line in text.lines() {
            // A malformed line is skipped, as the `ignore` crate does.
            let _ = builder.add_line(Some(file.clone()), line);
        }
        builder.build().ok().filter(|matcher| !matcher.is_empty())
    }
}

/// Read a regular file without following a symlink at its final component:
/// a file swapped for a link after it was checked is refused, not followed.
fn read_without_following(path: &Path) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    #[cfg(all(test, unix))]
    crate::bounded_io::tests::note_open(path);
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_FLAG_OPEN_REPARSE_POINT: open a link itself, never its target.
        options.custom_flags(0x0020_0000);
    }
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    if !metadata.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    let mut bytes = Vec::new();
    file.take(MAX_IGNORE_FILE_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_IGNORE_FILE_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "ignore file too large",
        ));
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn assert_helper_fence() {
        let expected = capture();
        let expected_denied = denied_count();
        let expected_carrier = expected != Fence::default();
        assert_eq!(crate::bounded_io::has_carry_factory(), expected_carrier);
        let pool = Arc::new(crate::bounded_io::IsolatedPool::new(2));
        let nested_pool = pool.clone();
        let caller_thread = std::thread::current().id();
        let (helper, nested, denied, carried, helper_thread, nested_thread) = pool
            .run(Path::new("."), None, move |_| {
                let helper = capture();
                let helper_thread = std::thread::current().id();
                let nested = nested_pool.run(
                    Path::new("."),
                    Some(Instant::now() + Duration::from_secs(1)),
                    |_| Ok((capture(), std::thread::current().id())),
                )?;
                Ok((
                    helper,
                    nested.0,
                    denied_count(),
                    crate::bounded_io::has_carry_factory(),
                    helper_thread,
                    nested.1,
                ))
            })
            .unwrap();
        assert_ne!(caller_thread, helper_thread);
        assert_ne!(
            helper_thread, nested_thread,
            "nested work must dispatch another helper"
        );
        assert_eq!(helper, expected);
        assert_eq!(nested, expected);
        assert_eq!(denied, expected_denied);
        assert_eq!(carried, expected_carrier);
    }

    fn gate() -> ReadGate {
        let gate = ReadGate::new(PathBuf::from("root"), Arc::new(|_, _| false));
        gate.denied.lock().insert(PathBuf::from("denied"));
        gate
    }

    /// Resolving `\\\\server\\share` would already sign in at that server, so a
    /// gate refuses it without asking its decision, which resolves paths.
    #[test]
    fn a_gate_refuses_another_network_share_without_resolving_it() {
        let asked = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let seen = Arc::clone(&asked);
        let gate = ReadGate::new(
            PathBuf::from(r"\\server\project"),
            Arc::new(move |path, _| {
                seen.lock().push(path.to_path_buf());
                true
            }),
        );
        for path in [
            r"\\elsewhere\share\file.rs",
            "//elsewhere/share/file.rs",
            r"\\?\UNC\elsewhere\share\file.rs",
        ] {
            assert!(!gate.admits(Path::new(path)), "{path}");
        }
        assert!(asked.lock().is_empty(), "{:?}", asked.lock());
        let inside = Path::new(r"\\server\project\src\main.rs");
        assert!(gate.admits(inside));
        assert!(gate.admits(inside));
        assert_eq!(*asked.lock(), [inside], "one path is resolved once");
    }

    #[cfg(unix)]
    #[test]
    fn confined_walk_cannot_authorize_reading_a_database_as_an_ignore_file() {
        use aft_base::live_db_files::{is_live_sqlite_file, note_close, note_open};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let database = root.join("database.sqlite");
        let alias = root.join(".ignore");
        drop(rusqlite::Connection::open(&database).unwrap());
        std::fs::hard_link(&database, &alias).unwrap();

        let gate = ReadGate::new(
            root.clone(),
            Arc::new(|path, sidecars| {
                !sidecars.map_or_else(
                    || is_live_sqlite_file(path),
                    |sidecars| sidecars.is_live_file(path),
                )
            }),
        );
        with_root("read-ignore", || {
            with_gate(gate, || {
                let walk = ConfinedIgnoreRules::current(&[".ignore"]).unwrap();
                assert!(walk.admits(&alias));
                assert!(!ReadCheck::current().refuses(&alias));
                let database = rusqlite::Connection::open(&database).unwrap();
                let key = note_open(Path::new(database.path().unwrap()), "walk test");
                let watch = crate::bounded_io::tests::watch_opens(&alias);

                let rule = walk.load(&root, ".ignore");
                drop(database);
                note_close(&key, "walk test");

                assert!(rule.is_none());
                assert_eq!(watch.opens.load(std::sync::atomic::Ordering::Relaxed), 0);
                Ok(())
            })
        })
        .unwrap();
    }

    /// Results that every session gets are read under the project's own rule,
    /// whatever the call that started the work may read.
    #[cfg(unix)]
    #[test]
    fn shared_work_keeps_the_rule_of_the_project() {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let (root, outside) = (base.join("root"), base.join("outside"));
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("file"), "outside").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("folder")).unwrap();
        let path = root.join("folder/file");
        let read = || {
            let helper =
                crate::bounded_io::run(&path, None, |path| aft_base::project_content::read(&path));
            [
                aft_base::project_content::read(&path).is_ok(),
                helper.is_ok(),
            ]
        };
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let mut policy = crate::access_policy::AccessPolicy::from_config(
                    &aft_base::config::Config {
                        project_root: Some(root.clone()),
                        ..Default::default()
                    },
                    Path::new("/storage-of-this-test"),
                    vec![root.clone()],
                    Path::new("/home-of-this-test"),
                );
                policy.outside = crate::access_policy::AccessDecision::Allow;
                let _call = judged_call_guard(move || policy);
                assert_eq!(read(), [true; 2], "the call may read outside");
                {
                    let _work = aft_base::call_places::project_work(&root).enter();
                    assert_eq!(read(), [false; 2]);
                    with_closed_cortexkit_data(true, || assert_eq!(read(), [false; 2]));
                    assert_eq!(read(), [false; 2], "after a nested fence");
                    let budget = crate::bounded_io::Budget::after(Duration::from_secs(20));
                    let _io = crate::bounded_io::enter(Some(budget));
                    assert_eq!(read(), [false; 2]);
                    // The same on a thread that takes the fence over.
                    let fence = capture();
                    std::thread::scope(|scope| {
                        scope.spawn(|| inherit(fence, || assert_eq!(read(), [false; 2])));
                    });
                }
                assert_eq!(read(), [true; 2], "after the shared work");
            });
        });
    }

    #[test]
    fn default_fence_has_no_carrier_on_fresh_caller_or_helpers() {
        std::thread::spawn(|| {
            assert_eq!(capture(), Fence::default());
            assert_helper_fence();
        })
        .join()
        .unwrap();
    }

    #[test]
    fn every_fence_entry_carries_exact_state_to_nested_helpers() {
        std::thread::spawn(|| {
            with_root("outer", || {
                assert_helper_fence();
                with_gate(gate(), assert_helper_fence);
                assert!(
                    capture().gate.is_some(),
                    "gate assignment must outlive with_gate"
                );
                assert_helper_fence();
                with_floor_disclosure(|| {
                    let fence = capture()
                        .for_floor_filter_root(Path::new("filter-root"), &PathFilters::default());
                    inherit(fence, assert_helper_fence);
                    assert_helper_fence();
                    Response::error("test", "test", "test")
                });
                assert_helper_fence();
                Ok(())
            })
            .unwrap();
            assert_eq!(capture(), Fence::default());
            assert_helper_fence();
        })
        .join()
        .unwrap();
    }

    #[test]
    fn standalone_gate_and_denied_count_are_carried_after_with_gate() {
        std::thread::spawn(|| {
            with_gate(gate(), assert_helper_fence);
            assert!(!active());
            assert!(capture().gate.is_some());
            assert_eq!(denied_count(), 1);
            assert_helper_fence();
            inherit(Fence::default(), assert_helper_fence);
            assert_eq!(denied_count(), 1);
            assert_helper_fence();
        })
        .join()
        .unwrap();
    }

    #[test]
    fn helper_local_standalone_gate_cannot_leak_to_the_next_unconfined_job() {
        std::thread::spawn(|| {
            let pool = crate::bounded_io::IsolatedPool::new(1);
            let first = pool
                .run(Path::new("."), None, |_| {
                    with_gate(gate(), || {});
                    assert!(capture().gate.is_some());
                    Ok(std::thread::current().id())
                })
                .unwrap();
            let second = pool
                .run(Path::new("."), None, |_| {
                    assert_eq!(capture(), Fence::default());
                    assert!(!crate::bounded_io::has_carry_factory());
                    Ok(std::thread::current().id())
                })
                .unwrap();
            assert_eq!(first, second, "the jobs must reuse the same helper");
        })
        .join()
        .unwrap();
    }

    #[test]
    fn fence_and_carrier_restore_together_after_unwind() {
        std::thread::spawn(|| {
            let unwound = std::panic::catch_unwind(|| {
                with_root::<()>("outer", || {
                    with_gate(gate(), || {
                        inherit(capture(), || panic!("leave inherited fence"))
                    })
                })
                .unwrap();
            });
            assert!(unwound.is_err());
            assert_eq!(capture(), Fence::default());
            assert_helper_fence();
        })
        .join()
        .unwrap();
    }
}
