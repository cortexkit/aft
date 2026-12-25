//! Within this process, concurrent requests share one whole-project applicability
//! walk, with complete snapshots and backoff for walks that exceed the entry limit.
//! Physical roots, not Git identities, are the cache boundary: linked worktrees
//! can have different untracked sources and installed TypeScript versions even
//! when their HEAD commits match.

use aft_base::network_share::look;
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use parking_lot::{Condvar, Mutex};

use super::applicability_snapshot::{CompactSnapshot, WatchInputs};
use super::manager::{ApplicabilityResolutionError, ApplicabilityWalk};
use crate::config::Config;

#[path = "applicability_budget.rs"]
mod budget;
#[cfg(all(test, target_os = "linux"))]
#[path = "applicability_heap_probe.rs"]
mod heap_probe;
#[cfg(test)]
#[path = "applicability_snapshot_tests.rs"]
mod snapshot_tests;
pub use budget::{
    release_applicability_walks, retained_applicability_bytes, take_applicability_walks,
    track_bound_applicability_route, BoundApplicabilityRoute, ReleasedWalks,
};
use budget::{CacheBudget, FlightLease};

type Key = (PathBuf, Arc<DiscoveryKey>);

/// The configuration used to select servers and their workspace roots. Key the
/// grammar's effective storage root, not each field used to resolve it.
#[derive(PartialEq, Eq, Hash)]
struct DiscoveryKey {
    project_root: Option<PathBuf>,
    lsp_servers: Vec<u8>,
    disabled_lsp: Vec<String>,
    experimental_lsp_ty: bool,
    #[cfg(feature = "wasm-grammars")]
    grammar_storage_root: PathBuf,
}

impl DiscoveryKey {
    fn new(config: &Config) -> Self {
        let mut servers = serde_json::to_value(&config.lsp_servers).expect("servers serialize");
        // Environment and option object order is immaterial. Server lists,
        // argument lists and marker priority must retain their given order.
        servers.sort_all_objects();
        let mut disabled_lsp: Vec<_> = config.disabled_lsp.iter().cloned().collect();
        disabled_lsp.sort_unstable();
        Self {
            project_root: config.project_root.clone(),
            lsp_servers: serde_json::to_vec(&servers).expect("servers serialize"),
            disabled_lsp,
            experimental_lsp_ty: config.experimental_lsp_ty,
            #[cfg(feature = "wasm-grammars")]
            grammar_storage_root: aft_base::cache_location::cache_root(config),
        }
    }

    fn fingerprint(&self) -> KeyFingerprint {
        KeyFingerprint {
            project_root: self
                .project_root
                .as_ref()
                .map(|path| blake3::hash(path.as_os_str().as_encoded_bytes())),
            lsp_servers: blake3::hash(&self.lsp_servers),
            disabled_lsp: blake3::hash(
                &serde_json::to_vec(&self.disabled_lsp).expect("server names serialize"),
            ),
            experimental_lsp_ty: self.experimental_lsp_ty,
            #[cfg(feature = "wasm-grammars")]
            grammar_storage_root: blake3::hash(
                self.grammar_storage_root.as_os_str().as_encoded_bytes(),
            ),
        }
    }
}

/// Only used for miss attribution, never to decide whether to reuse a walk.
/// Keeps values such as server arguments and environment out of the logs.
#[derive(Clone, Copy, PartialEq, Eq)]
struct KeyFingerprint {
    project_root: Option<blake3::Hash>,
    lsp_servers: blake3::Hash,
    disabled_lsp: blake3::Hash,
    experimental_lsp_ty: bool,
    #[cfg(feature = "wasm-grammars")]
    grammar_storage_root: blake3::Hash,
}

impl KeyFingerprint {
    fn changed_fields(self, previous: Self) -> Vec<&'static str> {
        [
            ("project_root", self.project_root != previous.project_root),
            ("lsp_servers", self.lsp_servers != previous.lsp_servers),
            ("disabled_lsp", self.disabled_lsp != previous.disabled_lsp),
            (
                "experimental_lsp_ty",
                self.experimental_lsp_ty != previous.experimental_lsp_ty,
            ),
            #[cfg(feature = "wasm-grammars")]
            (
                "grammar_storage_root",
                self.grammar_storage_root != previous.grammar_storage_root,
            ),
        ]
        .into_iter()
        .filter_map(|(name, changed)| changed.then_some(name))
        .collect()
    }
}

const INITIAL_INCOMPLETE_BACKOFF: Duration = Duration::from_secs(30);
const MAX_INCOMPLETE_BACKOFF: Duration = Duration::from_secs(10 * 60);
const WALK_SETTLE: Duration = Duration::from_millis(100);

#[cfg(test)]
thread_local! {
    /// Set by a test that walks hundreds of times and never invalidates during
    /// a walk, so there is nothing to settle.
    pub(super) static SKIP_WALK_SETTLE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn walk_settle() -> Duration {
    #[cfg(test)]
    if SKIP_WALK_SETTLE.get() {
        return Duration::ZERO;
    }
    WALK_SETTLE
}

struct IncompleteWalk {
    error: ApplicabilityResolutionError,
    retry_at: Instant,
    backoff: Duration,
}

#[derive(Clone, Copy, Debug)]
#[doc(hidden)]
pub enum InvalidationCause {
    ContentOnlyBatch,
    CreateRemoveRename,
    SelectionInput,
    OverflowLostEvents,
    WatcherInstalled,
    WatcherRemoved,
    DependencyValidation,
}

impl InvalidationCause {
    fn label(self) -> &'static str {
        match self {
            Self::ContentOnlyBatch => "content_only_batch",
            Self::CreateRemoveRename => "create_remove_rename_or_directory",
            Self::SelectionInput => "marker_ignore_config_or_ts_install",
            Self::OverflowLostEvents => "overflow_or_lost_events",
            Self::WatcherInstalled => "watcher_installed",
            Self::WatcherRemoved => "watcher_removed",
            Self::DependencyValidation => "dependency_validation",
        }
    }
}

/// Process-lifetime counters for one physical checkout, across configuration keys.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize)]
#[doc(hidden)]
pub struct ApplicabilityMetrics {
    pub hits: u64,
    pub misses: u64,
    pub coalesced_hits: u64,
    pub invalidations: BTreeMap<&'static str, u64>,
    pub retained_content_batches: u64,
    /// Create, remove and rename batches shown not to change the cached
    /// result, which therefore kept it without a walk.
    pub retained_topology_batches: u64,
    pub warm_validations: u64,
    pub warm_validation_micros: u64,
    pub warm_validation_dependency_count: usize,
    pub dependency_count: usize,
    pub full_walks: u64,
    pub full_walk_micros: u64,
    pub absorbed_triggers: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PathState {
    Missing,
    Present {
        identity: Option<(u64, u64)>,
        modified: Option<SystemTime>,
        created: Option<SystemTime>,
        len: u64,
        is_dir: bool,
        is_file: bool,
    },
    Unreadable,
}

impl PathState {
    /// The state of `path`. A directory's times and length are left out: they
    /// change whenever any entry in it does, also one the walk never asked
    /// about. A walk records every entry it asks for under its own path.
    fn read(path: &Path) -> Self {
        Self::read_with_contents(path).without_contents()
    }

    fn without_contents(self) -> Self {
        match self {
            Self::Present {
                identity,
                is_dir: true,
                is_file,
                ..
            } => Self::Present {
                identity,
                modified: None,
                created: None,
                len: 0,
                is_dir: true,
                is_file,
            },
            state => state,
        }
    }

    /// Whether this also tells when a directory gained or lost an entry.
    pub(super) fn has_directory_contents(&self) -> bool {
        matches!(
            self,
            Self::Present {
                is_dir: true,
                modified: Some(_),
                ..
            }
        )
    }

    fn is_current(&self, path: &Path) -> bool {
        *self
            == if self.has_directory_contents() {
                Self::read_with_contents(path)
            } else {
                Self::read(path)
            }
    }

    fn read_with_contents(path: &Path) -> Self {
        match look::metadata(path) {
            Ok(metadata) => Self::Present {
                identity: file_identity(path, &metadata),
                modified: metadata.modified().ok(),
                created: metadata.created().ok(),
                len: metadata.len(),
                is_dir: metadata.is_dir(),
                is_file: metadata.is_file(),
            },
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                Self::Missing
            }
            Err(_) => Self::Unreadable,
        }
    }
}

#[cfg(unix)]
fn file_identity(_path: &Path, metadata: &std::fs::Metadata) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    Some((metadata.dev(), metadata.ino()))
}

#[cfg(windows)]
fn file_identity(path: &Path, _metadata: &std::fs::Metadata) -> Option<(u64, u64)> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, FILE_FLAG_BACKUP_SEMANTICS,
    };
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
        .ok()?;
    let mut info = std::mem::MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
    // SAFETY: the open file owns a valid handle and `info` is writable. A
    // successful call initializes the structure before it is read below.
    let info = unsafe {
        if GetFileInformationByHandle(file.as_raw_handle(), info.as_mut_ptr()) == 0 {
            return None;
        }
        info.assume_init()
    };
    Some((
        u64::from(info.dwVolumeSerialNumber),
        (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
    ))
}

#[cfg(not(any(unix, windows)))]
fn file_identity(_path: &Path, _metadata: &std::fs::Metadata) -> Option<(u64, u64)> {
    None
}

struct Dependencies {
    id: u64,
    root: PathBuf,
    paths: HashMap<PathBuf, PathState>,
    inputs: HashSet<PathBuf>,
    input_identities: HashSet<(u64, u64)>,
    unloaded_systemverilog_grammar: bool,
}

thread_local! {
    // Root discovery is synchronous, including registry filters. Capture its
    // probes on this thread without changing the public root-lookup APIs.
    static DEPENDENCIES: RefCell<Option<Dependencies>> = const { RefCell::new(None) };
}

/// Keeps the state recorded first, so a change between two reads still shows up
/// at the next validation. A directory's contents are added once they matter.
fn record_state(states: &mut HashMap<PathBuf, PathState>, path: PathBuf, state: PathState) {
    use std::collections::hash_map::Entry;
    match states.entry(path) {
        Entry::Vacant(entry) => {
            entry.insert(state);
        }
        Entry::Occupied(mut entry) => {
            if state.has_directory_contents() && *entry.get() == state.without_contents() {
                entry.insert(state);
            }
        }
    }
}

/// Record a directory before listing it, when the walk's result depends on
/// which entries it has.
pub(super) fn observe_listing(dir: &Path) {
    observe_path(dir);
    DEPENDENCIES.with_borrow_mut(|capture| {
        if let Some(capture) = capture {
            let dir = crate::path_identity::normalize_path(dir);
            if !dir.starts_with(&capture.root) {
                let state = PathState::read_with_contents(&dir);
                record_state(&mut capture.paths, dir, state);
            }
        }
    });
}

/// Record a selection input before probing it. Watcher batches check in-root
/// input membership; inputs outside the watcher still need stat rechecks. For a
/// directory only its presence and identity count, not its entries: use
/// [`observe_listing`] when those matter.
pub(super) fn observe_path(path: &Path) {
    DEPENDENCIES.with_borrow_mut(|capture| {
        if let Some(capture) = capture {
            let path = crate::path_identity::normalize_path(path);
            if capture.inputs.insert(path.clone()) && path.starts_with(&capture.root) {
                // Watcher paths are canonicalized. File identity also recognizes
                // a changed target reached through a marker symlink or hard link,
                // without adding a realpath call for every marker probe.
                if let PathState::Present {
                    identity: Some(identity),
                    is_file: true,
                    ..
                } = PathState::read(&path)
                {
                    capture.input_identities.insert(identity);
                    // A watcher reports a symlinked input's target, not the
                    // link. Replacing that target (rename over it) creates a
                    // new file with a new identity, so record its path too.
                    if std::fs::symlink_metadata(&path)
                        .is_ok_and(|metadata| metadata.file_type().is_symlink())
                    {
                        if let Ok(target) = look::canonicalize(&path) {
                            capture
                                .inputs
                                .insert(crate::path_identity::normalize_path(&target));
                        }
                    }
                }
            }
            if !path.starts_with(&capture.root) {
                capture
                    .paths
                    .entry(path.clone())
                    .or_insert_with(|| PathState::read(&path));
            }
        }
    });
}

/// A grammar may finish loading after its artifact has already been published.
/// The artifact's filesystem metadata alone cannot detect that transition.
#[cfg(feature = "wasm-grammars")]
pub(super) fn observe_unloaded_systemverilog_grammar() {
    DEPENDENCIES.with_borrow_mut(|capture| {
        if let Some(capture) = capture {
            capture.unloaded_systemverilog_grammar = true;
        }
    });
}

fn grammar_unchanged(unloaded_systemverilog_grammar: bool) -> bool {
    #[cfg(feature = "wasm-grammars")]
    if unloaded_systemverilog_grammar {
        return aft_parse::grammar::registry("systemverilog")
            .is_none_or(|registry| registry.status_snapshot().is_some());
    }
    let _ = unloaded_systemverilog_grammar;
    true
}

pub(super) fn capture_id() -> Option<u64> {
    DEPENDENCIES.with_borrow(|capture| capture.as_ref().map(|capture| capture.id))
}

fn observe_ancestor_ignores(root: &Path) {
    // The ignore walker reads parent rules itself, outside the root-lookup
    // helpers instrumented below. Include absent rules so creating one counts.
    for dir in root.ancestors().skip(1) {
        observe_directory_ignores(dir);
    }
    if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
        let home = PathBuf::from(home);
        observe_path(&home.join(".gitconfig"));
        let config = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".config"));
        observe_path(&config.join("git/config"));
    }
    if let Some(path) = ignore::gitignore::gitconfig_excludes_path() {
        observe_path(&path);
    }
}

pub(super) fn observe_directory_ignores(dir: &Path) {
    for name in [
        ".ignore",
        ".gitignore",
        ".aftignore",
        ".git",
        ".jj",
        ".git/info/exclude",
        ".git/config",
    ] {
        observe_path(&dir.join(name));
    }
}

struct Capture(Option<Dependencies>);

impl Capture {
    fn start(root: &Path) -> Self {
        static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Self(DEPENDENCIES.replace(Some(Dependencies {
            id,
            // Probed paths are recorded in normalized form (no Windows `\\?\`
            // prefix), so the in-root test must compare against the same form.
            root: crate::path_identity::normalize_path(root),
            paths: HashMap::new(),
            inputs: HashSet::new(),
            input_identities: HashSet::new(),
            unloaded_systemverilog_grammar: false,
        })))
    }

    fn finish(self) -> (WatchInputs, bool) {
        DEPENDENCIES.with_borrow_mut(|capture| {
            let capture = capture.as_mut().expect("active capture");
            (
                WatchInputs {
                    dependencies: std::mem::take(&mut capture.paths),
                    inputs: std::mem::take(&mut capture.inputs),
                    identities: std::mem::take(&mut capture.input_identities),
                    directories: HashSet::new(),
                },
                capture.unloaded_systemverilog_grammar,
            )
        })
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        DEPENDENCIES.set(self.0.take());
    }
}

fn unchanged<'a>(paths: impl IntoIterator<Item = (impl AsRef<Path>, &'a PathState)>) -> bool {
    paths.into_iter().all(|(path, state)| {
        matches!(
            state,
            PathState::Missing
                | PathState::Present {
                    identity: Some(_),
                    ..
                }
        ) && state.is_current(path.as_ref())
    })
}

#[derive(Default)]
struct State {
    generation: u64,
    // Advances when the cache absorbs a create, remove, or rename batch without a walk.
    topology_revision: u64,
    pending_triggers: u64,
    running: Option<Arc<RunningScan>>,
    result: Option<ApplicabilityWalk>,
    // This is a failed walk, never a partial applicability snapshot. Checks of
    // cached inputs and changes absorbed from watcher batches cannot certify it.
    incomplete: Option<IncompleteWalk>,
    // Keep watcher membership for an invalidated flight until it is pruned
    // or replaced, even though its result can no longer be reused.
    snapshot: Option<Arc<CompactSnapshot>>,
    unloaded_systemverilog_grammar: bool,
    marker_names: HashSet<String>,
    cause: Option<InvalidationCause>,
    // Only a positively matched selection input is named. Topology batches
    // retain their size, not a guessed path that might be unrelated to the walk.
    // These describe the latest invalidation; a scan can absorb other triggers.
    trigger_path: Option<PathBuf>,
    trigger_path_candidates: usize,
    /// The configuration the cached result was walked with, for resolving
    /// created files the same way the walk would.
    config: Option<Arc<Config>>,
    config_bytes: usize,
    /// Entries that batches kept since the walk may have added: each present
    /// file they reported and each unvisited parent directory of one. Some
    /// existed already or are counted twice; counting them all against the
    /// walk's entry limit errs toward walking again.
    absorbed_entries: usize,
    has_scanned: bool,
}

/// What a create, remove or rename batch is checked against for one cached
/// (root, configuration) result, copied out so filesystem probes run without
/// the cache locks.
struct TopologyBasis<'a> {
    flight: &'a Flight,
    generation: u64,
    topology_revision: u64,
    root: PathBuf,
    walk: ApplicabilityWalk,
    config: Arc<Config>,
    snapshot: Arc<CompactSnapshot>,
    absorbed_entries: usize,
}

impl<'a> TopologyBasis<'a> {
    fn capture(flight: &'a Flight, root: &Path, state: &State) -> Option<Self> {
        Some(Self {
            flight,
            generation: state.generation,
            topology_revision: state.topology_revision,
            root: crate::path_identity::normalize_path(root),
            walk: state.result.clone()?,
            config: Arc::clone(state.config.as_ref()?),
            snapshot: Arc::clone(state.snapshot.as_ref()?),
            absorbed_entries: state.absorbed_entries,
        })
    }
}

// Ancestor and descendant routes can see the same changes through different watchers.
fn related_roots(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

/// Ignore-rule files and repository markers the walker reads by itself. Those
/// in directories the walk visited are recorded inputs; these names also
/// catch ones created in directories it has not visited yet.
fn names_ignore_input(path: &Path) -> bool {
    path.file_name().is_some_and(|name| {
        [".ignore", ".gitignore", ".aftignore", ".git", ".jj"]
            .iter()
            .any(|ignore| name == *ignore)
    }) || path.ends_with(".git/info/exclude")
        || path.ends_with(".git/config")
}

/// Every in-root ancestor directory, below `root`, of the in-root inputs.
fn input_directories(root: &Path, inputs: &HashSet<PathBuf>) -> HashSet<PathBuf> {
    let mut dirs = HashSet::new();
    for input in inputs.iter().filter(|input| input.starts_with(root)) {
        for dir in input.ancestors().skip(1) {
            if dir == root || !dir.starts_with(root) || !dirs.insert(dir.to_path_buf()) {
                break;
            }
        }
    }
    dirs
}

#[derive(Default)]
struct Flight {
    state: Mutex<State>,
    /// Different configurations need different answers, but must not walk the
    /// same physical root concurrently.
    root_scan: Arc<Mutex<()>>,
    /// Cache-wide use counter of the latest lookup, for capacity eviction.
    last_used: AtomicU64,
    key_bytes: usize,
    retained_bytes: AtomicUsize,
    snapshot_bytes: AtomicUsize,
    /// The root was evicted while a lookup or watcher check held this entry.
    /// Read and written under the `entries` lock.
    release_requested: AtomicBool,
}

#[derive(Default)]
struct Completion {
    finished: bool,
    result: Option<Result<ApplicabilityWalk, ApplicabilityResolutionError>>,
}

#[derive(Default)]
struct RunningScan {
    completion: Mutex<Completion>,
    changed: Condvar,
}

struct ScanGuard<'a> {
    flight: &'a Flight,
    scan: Arc<RunningScan>,
}

impl Drop for ScanGuard<'_> {
    fn drop(&mut self) {
        // Unwinding must release both the root's reservation and callers parked
        // on this scan. A missing result tells those callers to try a new scan.
        let mut state = self.flight.state.lock();
        if state
            .running
            .as_ref()
            .is_some_and(|scan| Arc::ptr_eq(scan, &self.scan))
        {
            state.running = None;
        }
        self.scan.completion.lock().finished = true;
        self.scan.changed.notify_all();
    }
}

#[derive(Default)]
struct RootMetrics {
    counters: ApplicabilityMetrics,
    /// The most recent walk and why its entry disappeared, if it was removed.
    last_walk: Option<(KeyFingerprint, Option<RemovedFlight>)>,
}

#[derive(Clone, Copy)]
enum RemovedFlight {
    Evicted { retained_bytes: usize },
    Invalidated(InvalidationCause),
}

#[derive(Default)]
pub(super) struct ApplicabilityCache {
    entries: Mutex<HashMap<Key, Arc<Flight>>>,
    uses: AtomicU64,
    metrics: Mutex<HashMap<PathBuf, RootMetrics>>,
    budget: CacheBudget,
    #[cfg(test)]
    waiter_joined: (Mutex<bool>, Condvar),
    #[cfg(test)]
    queued: (Mutex<(bool, usize)>, Condvar),
}

pub(super) fn shared() -> &'static ApplicabilityCache {
    static CACHE: OnceLock<ApplicabilityCache> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

/// The counters of a root the caller already resolved to its canonical,
/// normalized form, without another file-system lookup.
#[doc(hidden)]
pub fn metrics_for_canonical_root(root: &Path) -> ApplicabilityMetrics {
    shared().metrics(root)
}

/// Separate the persistent root history from the budgeted snapshot storage.
pub fn applicability_owner_memory() -> [aft_base::memory::MemoryEstimate; 2] {
    shared().owner_memory()
}

impl ApplicabilityCache {
    pub(super) fn owner_memory(&self) -> [aft_base::memory::MemoryEstimate; 2] {
        use aft_base::memory::MemoryEstimate;
        let metrics = self
            .metrics
            .try_lock()
            .map_or_else(MemoryEstimate::busy, |metrics| {
                let bytes = metrics.capacity() * size_of::<(PathBuf, RootMetrics)>()
                    + metrics
                        .iter()
                        .map(|(root, metrics)| {
                            root.capacity()
                                + metrics.counters.invalidations.len() * size_of::<(&str, u64)>()
                        })
                        .sum::<usize>();
                MemoryEstimate::partial(bytes as u64)
                    .count("roots", metrics.len())
                    .count("capacity", metrics.capacity())
                    .gap("container_bookkeeping")
            });
        let bytes = self.budget.retained();
        let mut snapshots = MemoryEstimate::partial(bytes as u64)
            .count("budget_charge_bytes", bytes)
            .count("budget_bytes", self.budget.limit())
            .gap("in_flight_and_detached_snapshots");
        if let Some(entries) = self.entries.try_lock() {
            let (completed, bytes) =
                entries
                    .values()
                    .fold((0, 0usize), |(count, total), flight| {
                        let bytes = flight.snapshot_bytes.load(Ordering::Relaxed);
                        (count + usize::from(bytes != 0), total.saturating_add(bytes))
                    });
            snapshots = snapshots
                .count("flights", entries.len())
                .count("completed_snapshots", completed)
                .count("completed_snapshot_bytes", bytes);
        } else {
            snapshots = snapshots
                .count("instances_skipped", 1)
                .gap("busy_flight_counts");
        }
        [metrics, snapshots]
    }

    pub(super) fn metrics(&self, root: &Path) -> ApplicabilityMetrics {
        self.metrics
            .lock()
            .get(root)
            .map(|record| record.counters.clone())
            .unwrap_or_default()
    }

    fn record_invalidation(&self, root: &Path, cause: InvalidationCause) {
        let mut metrics = self.metrics.lock();
        *metrics
            .entry(root.into())
            .or_default()
            .counters
            .invalidations
            .entry(cause.label())
            .or_default() += 1;
    }

    fn record_removal(&self, root: &Path, key: &DiscoveryKey, reason: RemovedFlight) {
        if let Some((fingerprint, removed)) = self
            .metrics
            .lock()
            .get_mut(root)
            .and_then(|record| record.last_walk.as_mut())
        {
            if *fingerprint == key.fingerprint() {
                *removed = Some(reason);
            }
        }
    }

    /// Pin the related flights before releasing the map lock. Waiting for or
    /// updating their state must not hold up lookups for unrelated roots.
    fn lease_related_flights<'a>(
        &'a self,
        entries: &HashMap<Key, Arc<Flight>>,
        root: &Path,
    ) -> Vec<(PathBuf, FlightLease<'a>)> {
        entries
            .iter()
            .filter(|((cached_root, _), _)| related_roots(cached_root, root))
            .map(|((cached_root, _), flight)| {
                (
                    cached_root.clone(),
                    FlightLease::new(self, Arc::clone(flight)),
                )
            })
            .collect()
    }

    pub(super) fn invalidate_batch(
        &self,
        root: &Path,
        paths: &[PathBuf],
        content_only: bool,
    ) -> Option<InvalidationCause> {
        if paths.is_empty() {
            return None;
        }
        let mut changed_input = paths
            .iter()
            .find(|path| super::typescript_project::path_affects_typescript_selection(path));
        let mut ready = true;
        let mut active_configurations = 0;
        let mut roots = HashSet::from([root.to_path_buf()]);
        // Recorded inputs are normalized; watcher paths may arrive in the
        // Windows verbatim (`\\?\C:\...`) form that `fs::canonicalize` returns.
        let normalized_paths: Vec<_> = paths
            .iter()
            .map(|path| crate::path_identity::normalize_path(path))
            .collect();
        let file_states: Vec<_> = if content_only {
            paths.iter().map(|path| PathState::read(path)).collect()
        } else {
            Vec::new()
        };
        let flights = {
            let mut entries = self.entries.lock();
            // Invalidated snapshots from configurations nobody is using must
            // not keep an otherwise warm configuration from retaining edits.
            entries.retain(|(cached_root, key), flight| {
                if !related_roots(cached_root, root) {
                    return true;
                }
                let Some(idle) = Arc::get_mut(flight) else {
                    return true;
                };
                let state = idle.state.get_mut();
                let keep =
                    state.result.is_some() || state.incomplete.is_some() || state.running.is_some();
                if let Some(cause) = state.cause.filter(|_| !keep) {
                    self.record_removal(cached_root, key, RemovedFlight::Invalidated(cause));
                }
                if !keep {
                    self.forget_flight_size(idle);
                }
                keep
            });
            self.lease_related_flights(&entries, root)
        };
        let known = !flights.is_empty();
        let mut bases = Vec::new();
        for (cached_root, flight) in &flights {
            roots.insert(cached_root.clone());
            let state = flight.state.lock();
            if state.result.is_some()
                || state.incomplete.is_some()
                || state.running.is_some()
                || flight.has_other_lease()
            {
                active_configurations += 1;
                ready &= state.result.is_some() && state.running.is_none();
            }
            changed_input = changed_input.or_else(|| {
                normalized_paths.iter().find(|&path| {
                    state
                        .snapshot
                        .as_ref()
                        .is_some_and(|snapshot| snapshot.contains_input(path))
                        || state
                            .marker_names
                            .iter()
                            .any(|marker| path.ends_with(marker))
                })
            });
            changed_input = changed_input.or_else(|| normalized_paths.iter().zip(&file_states).find_map(|(path, state_of_path)| {
                matches!(state_of_path, PathState::Present { identity: Some(identity), is_file: true, .. }
                    if state.snapshot.as_ref().is_some_and(|snapshot| snapshot.contains_identity(identity)))
                    .then_some(path)
            }));
            bases.extend(TopologyBasis::capture(flight, cached_root, &state));
        }
        let input_changed = changed_input.is_some();
        // Only a positively identified data modification is safe. Missing paths,
        // directories, unreadable paths and kind-less backend events remain conservative.
        let content_only = content_only
            && file_states.iter().all(|state| {
                matches!(
                    state,
                    PathState::Present {
                        identity: Some(_),
                        is_file: true,
                        ..
                    }
                )
            });
        if content_only && known && active_configurations > 0 && ready && !input_changed {
            for root in roots {
                self.metrics
                    .lock()
                    .entry(root)
                    .or_default()
                    .counters
                    .retained_content_batches += 1;
            }
            return None;
        }
        if known
            && active_configurations > 0
            && ready
            && !input_changed
            && self.absorb_topology_batch(paths, &normalized_paths, &bases)
        {
            let mut metrics = self.metrics.lock();
            for root in roots {
                metrics
                    .entry(root)
                    .or_default()
                    .counters
                    .retained_topology_batches += 1;
            }
            return None;
        }
        let cause = if input_changed {
            InvalidationCause::SelectionInput
        } else if content_only {
            InvalidationCause::ContentOnlyBatch
        } else {
            InvalidationCause::CreateRemoveRename
        };
        self.invalidate_with_trigger(
            root,
            cause,
            changed_input.map(PathBuf::as_path),
            paths.len(),
        );
        Some(cause)
    }

    /// Whether a batch of creates, removes and renames leaves every cached
    /// result in `bases` as a fresh walk would find it (see
    /// [`super::manager::ApplicabilityTopologyCheck`]). The caller has ruled
    /// out recorded inputs and marker names. Files the walk reads to apply
    /// ignore rules, directories, unreadable paths, removed visited
    /// directories and removed recorded files still need a walk.
    fn absorb_topology_batch(
        &self,
        paths: &[PathBuf],
        normalized_paths: &[PathBuf],
        bases: &[TopologyBasis],
    ) -> bool {
        if bases.is_empty() || normalized_paths.iter().any(|path| names_ignore_input(path)) {
            return false;
        }
        let states: Vec<_> = paths.iter().map(|path| PathState::read(path)).collect();
        let mut absorbed = Vec::with_capacity(bases.len());
        for basis in bases {
            // Classifying a created file probes markers and TypeScript installs
            // the walk may never have read. Capture them like a walk does, so a
            // later change to one invalidates the kept result.
            let capture = Capture::start(&basis.root);
            let mut check = super::manager::ApplicabilityTopologyCheck::new(
                &basis.walk,
                &basis.root,
                &basis.config,
            );
            // Entries a fresh walk would add: each present file, plus each of
            // its parent directories the walk has not visited. A watcher may
            // report a new directory's files without the directory itself.
            let mut present_files = 0;
            let mut new_dirs = HashSet::new();
            for (path, state) in normalized_paths.iter().zip(&states) {
                if !path.starts_with(&basis.root) {
                    if basis.root.starts_with(path) {
                        // The walk root or one of its ancestors changed.
                        return false;
                    }
                    // Recorded inputs outside the root were ruled out by the
                    // caller; nothing else outside it is walked.
                    continue;
                }
                match state {
                    PathState::Present { is_file: true, .. } => {
                        if !check.absorbs_present_file(path) {
                            return false;
                        }
                        present_files += 1;
                        for dir in path.ancestors().skip(1) {
                            // Visited directories form a tree up to the root.
                            if dir == basis.root
                                || basis.snapshot.contains_directory(dir)
                                || !new_dirs.insert(dir.to_path_buf())
                            {
                                break;
                            }
                        }
                    }
                    // A directory may hold files missing from the batch, and an
                    // unreadable path cannot be classified: walk again. A walk
                    // skips other file types (sockets, pipes), so they change
                    // nothing.
                    PathState::Present { is_dir: true, .. } | PathState::Unreadable => {
                        return false;
                    }
                    PathState::Present { .. } => {}
                    PathState::Missing => {
                        if basis.snapshot.contains_directory(path)
                            || !check.survives_removed_path(path)
                        {
                            return false;
                        }
                    }
                }
            }
            let added = present_files + new_dirs.len();
            // A walk completes with exactly the limit and fails past it.
            if basis.walk.entries() + basis.absorbed_entries + added
                > super::manager::APPLICABILITY_WALK_ENTRY_LIMIT
            {
                return false;
            }
            absorbed.push((added, check.finish(), capture.finish()));
        }
        for (basis, (added, mut walk, (mut watch, unloaded_grammar))) in bases.iter().zip(absorbed)
        {
            // Rebuilding the compact index sorts every recorded path. Work from
            // the captured snapshot so invalidation can proceed during the rebuild.
            watch.directories = input_directories(&basis.root, &watch.inputs);
            let snapshot = &basis.snapshot;
            let replacement =
                if !walk.shares_index(snapshot) || !snapshot.covers_watch_inputs(&watch) {
                    let mut merged = snapshot.unpack_watch_inputs();
                    // Keep a state recorded earlier: if it differs from the one
                    // read now, the next lookup's validation walks again.
                    for (path, path_state) in watch.dependencies {
                        record_state(&mut merged.dependencies, path, path_state);
                    }
                    merged.inputs.extend(watch.inputs);
                    merged.directories.extend(watch.directories);
                    merged.identities.extend(watch.identities);
                    let snapshot = Arc::new(CompactSnapshot::new(
                        &basis.root,
                        &merged,
                        &walk.files_for_compaction(),
                    ));
                    walk.use_compact_index(Arc::clone(&snapshot));
                    Some(snapshot)
                } else {
                    None
                };
            let mut state = basis.flight.state.lock();
            if state.generation != basis.generation {
                // Invalidation already made a full walk responsible for this batch.
                continue;
            }
            if state.topology_revision != basis.topology_revision {
                // A competing batch may have kept different edits.
                // Invalidate rather than overwrite those edits with stale data.
                return false;
            }
            if let Some(snapshot) = replacement {
                state.snapshot = Some(snapshot);
            }
            state.result = Some(walk);
            state.absorbed_entries += added;
            state.unloaded_systemverilog_grammar |= unloaded_grammar;
            state.topology_revision = state.topology_revision.wrapping_add(1);
            self.refresh_flight_size(basis.flight, &state);
        }
        true
    }

    #[cfg(test)]
    pub(super) fn wait_for_waiter_for_test(&self, deadline: Instant) -> bool {
        let (joined, changed) = &self.waiter_joined;
        let mut joined = joined.lock();
        while !*joined {
            if changed.wait_until(&mut joined, deadline).timed_out() {
                return false;
            }
        }
        true
    }

    #[cfg(test)]
    fn note_waiter_for_test(&self) {
        *self.waiter_joined.0.lock() = true;
        self.waiter_joined.1.notify_all();
    }

    #[cfg(test)]
    pub(super) fn hold_queue_for_test(&self) {
        self.queued.0.lock().0 = true;
    }

    #[cfg(test)]
    pub(super) fn wait_for_queue_for_test(&self, deadline: Instant) -> bool {
        let mut queued = self.queued.0.lock();
        while queued.1 == 0 {
            if self.queued.1.wait_until(&mut queued, deadline).timed_out() {
                return false;
            }
        }
        true
    }

    #[cfg(test)]
    pub(super) fn release_queue_for_test(&self) {
        self.queued.0.lock().0 = false;
        self.queued.1.notify_all();
    }

    #[cfg(test)]
    fn note_queue_for_test(&self) {
        let mut queued = self.queued.0.lock();
        queued.1 += 1;
        self.queued.1.notify_all();
        while queued.0 {
            self.queued.1.wait(&mut queued);
        }
    }

    pub(super) fn walk(
        &self,
        root: &Path,
        config: &Config,
        deadline: Instant,
        scan: impl FnMut() -> Result<ApplicabilityWalk, ApplicabilityResolutionError>,
    ) -> Result<ApplicabilityWalk, ApplicabilityResolutionError> {
        self.walk_with_clock(root, config, deadline, Instant::now, scan)
    }

    pub(super) fn walk_with_clock(
        &self,
        root: &Path,
        config: &Config,
        deadline: Instant,
        retry_clock: impl Fn() -> Instant,
        mut scan: impl FnMut() -> Result<ApplicabilityWalk, ApplicabilityResolutionError>,
    ) -> Result<ApplicabilityWalk, ApplicabilityResolutionError> {
        let discovery = Arc::new(DiscoveryKey::new(config));
        let key = (root.to_path_buf(), Arc::clone(&discovery));
        let flight = {
            let mut entries = self.entries.lock();
            let flight = if let Some(flight) = entries.get(&key) {
                Arc::clone(flight)
            } else {
                let root_scan = entries
                    .iter()
                    .find(|((cached_root, _), _)| cached_root == root)
                    .map(|(_, flight)| Arc::clone(&flight.root_scan))
                    .unwrap_or_default();
                let flight = Arc::new(Flight {
                    root_scan,
                    key_bytes: Self::entry_bytes(&key),
                    ..Flight::default()
                });
                self.refresh_flight_size(&flight, &State::default());
                entries.insert(key, Arc::clone(&flight));
                flight
            };
            flight
                .last_used
                .store(self.uses.fetch_add(1, Ordering::Relaxed), Ordering::Relaxed);
            FlightLease::new(self, flight)
        };
        loop {
            let mut state = flight.state.lock();
            if Instant::now() >= deadline {
                return Err(ApplicabilityResolutionError::RequestDeadline { root: root.into() });
            }
            if let Some(incomplete) = &state.incomplete {
                if retry_clock() < incomplete.retry_at {
                    return Err(incomplete.error.clone());
                }
            }
            if let Some(result) = &state.result {
                let start = Instant::now();
                let snapshot = state
                    .snapshot
                    .as_ref()
                    .expect("completed walk has an index");
                let valid = unchanged(snapshot.dependencies())
                    && grammar_unchanged(state.unloaded_systemverilog_grammar);
                {
                    let mut by_root = self.metrics.lock();
                    let metrics = &mut by_root.entry(root.into()).or_default().counters;
                    metrics.warm_validations += 1;
                    metrics.warm_validation_micros += start.elapsed().as_micros() as u64;
                    metrics.warm_validation_dependency_count = snapshot.dependency_len();
                    metrics.dependency_count = snapshot.input_len();
                    metrics.hits += u64::from(valid);
                }
                if valid {
                    return Ok(result.clone());
                }
                self.record_invalidation(root, InvalidationCause::DependencyValidation);
                state.result = None;
                state.cause = Some(InvalidationCause::DependencyValidation);
                state.trigger_path = None;
                state.trigger_path_candidates = 0;
                state.generation = state.generation.wrapping_add(1);
                state.pending_triggers += 1;
                self.refresh_flight_size(&flight, &state);
            }
            if let Some(running) = &state.running {
                let running = Arc::clone(running);
                drop(state);
                let mut completion = running.completion.lock();
                #[cfg(test)]
                self.note_waiter_for_test();
                while !completion.finished {
                    if running
                        .changed
                        .wait_until(&mut completion, deadline)
                        .timed_out()
                    {
                        return Err(ApplicabilityResolutionError::RequestDeadline {
                            root: root.into(),
                        });
                    }
                }
                // A completion is published only after every invalidation that
                // arrived during scanning has been covered by a follow-up.
                if let Some(result) = &completion.result {
                    self.metrics
                        .lock()
                        .entry(root.into())
                        .or_default()
                        .counters
                        .coalesced_hits += 1;
                    return result.clone();
                }
                continue;
            }
            let running = Arc::new(RunningScan::default());
            state.running = Some(Arc::clone(&running));
            state.marker_names = super::registry::applicability_marker_names(config);
            self.refresh_flight_size(&flight, &state);
            if state.cause.is_none() {
                state.pending_triggers += 1;
            }
            drop(state);
            let guard = ScanGuard {
                flight: &flight,
                scan: Arc::clone(&running),
            };
            let Some(_root_scan) = flight.root_scan.try_lock_until(deadline) else {
                return Err(ApplicabilityResolutionError::RequestDeadline { root: root.into() });
            };
            loop {
                #[cfg(test)]
                self.note_queue_for_test();
                // Reserve the flight before settling. Invalidations in this fixed,
                // bounded window join the queued scan rather than invalidate it.
                std::thread::sleep(
                    walk_settle().min(deadline.saturating_duration_since(Instant::now())),
                );
                let mut state = flight.state.lock();
                if Instant::now() >= deadline {
                    return Err(ApplicabilityResolutionError::RequestDeadline {
                        root: root.into(),
                    });
                }
                let generation = state.generation;
                let absorbed_triggers = std::mem::take(&mut state.pending_triggers);
                let invalidation = state.cause.take();
                let retry_incomplete = state.incomplete.is_some();
                let first_flight_scan = !std::mem::replace(&mut state.has_scanned, true);
                let trigger_path = serde_json::to_string(
                    &state
                        .trigger_path
                        .take()
                        .map(|path| path.display().to_string()),
                )
                .expect("display paths serialize");
                let trigger_path_candidates = std::mem::take(&mut state.trigger_path_candidates);
                drop(state);
                let start = Instant::now();
                let capture = Capture::start(root);
                observe_ancestor_ignores(root);
                let fingerprint = discovery.fingerprint();
                let (root_walk_number, last_walk) = {
                    let mut by_root = self.metrics.lock();
                    let record = by_root.entry(root.into()).or_default();
                    let last_walk = record.last_walk.replace((fingerprint, None));
                    record.counters.misses += 1;
                    record.counters.full_walks += 1;
                    (record.counters.full_walks, last_walk)
                };
                let mut result = scan();
                let elapsed = start.elapsed();
                let (mut watch, unloaded_grammar) = capture.finish();
                {
                    let mut by_root = self.metrics.lock();
                    let metrics = &mut by_root.entry(root.into()).or_default().counters;
                    metrics.full_walk_micros += elapsed.as_micros() as u64;
                    metrics.dependency_count = watch.inputs.len();
                    metrics.absorbed_triggers += absorbed_triggers;
                }
                // Batch processing can prune an already invalidated entry before
                // the next request. Carry its cause across that cache miss.
                let invalidation = invalidation.or_else(|| match last_walk {
                    Some((previous, Some(RemovedFlight::Invalidated(reason))))
                        if first_flight_scan && previous == fingerprint =>
                    {
                        Some(reason)
                    }
                    _ => None,
                });
                let cause = invalidation.map_or("cold_or_config", InvalidationCause::label);
                let miss_reason = match invalidation {
                    Some(InvalidationCause::DependencyValidation) => "dependency_validation",
                    Some(_) => "watcher_invalidated",
                    None if retry_incomplete => "incomplete_retry",
                    None if root_walk_number == 1 => "first_walk",
                    None if first_flight_scan => match last_walk {
                        Some((previous, _)) if previous != fingerprint => "config_key_changed",
                        Some((_, Some(RemovedFlight::Evicted { .. }))) => "evicted",
                        _ => "cache_entry_missing",
                    },
                    None => "snapshot_not_reusable",
                };
                let eviction = if let (
                    "evicted",
                    Some((_, Some(RemovedFlight::Evicted { retained_bytes }))),
                ) = (miss_reason, last_walk)
                {
                    format!(
                        " eviction_budget_bytes={} evicted_retained_bytes={retained_bytes}",
                        self.budget.limit()
                    )
                } else {
                    String::new()
                };
                crate::slog_info!(
                    "LSP applicability full walk root={} cause={} root_walk_number={} duration_micros={} dependencies={} success={} absorbed_triggers={} miss_reason={}{} trigger_path={} trigger_path_candidates={}",
                    root.display(), cause, root_walk_number, elapsed.as_micros(), watch.inputs.len(), result.is_ok(), absorbed_triggers, miss_reason, eviction, trigger_path, trigger_path_candidates
                );
                let debug_cause = || match miss_reason {
                    "first_walk" => "new_checkout".into(),
                    "watcher_invalidated" => format!(
                        "watcher_event watcher_reason={}",
                        invalidation
                            .expect("a watcher invalidation has a reason")
                            .label()
                    )
                    .into(),
                    "config_key_changed" => format!(
                        "config_key_changed fields={}",
                        fingerprint
                            .changed_fields(last_walk.expect("a key change has a previous walk").0)
                            .join(",")
                    )
                    .into(),
                    "evicted" => format!("evicted{eviction}").into(),
                    reason => std::borrow::Cow::Borrowed(reason),
                };
                crate::slog_debug!(
                    "LSP applicability walk miss root={root:?} cause={} entries={} elapsed_ms={:.3}",
                    debug_cause(),
                    match &result {
                        Ok(walk) => walk.entries().to_string(),
                        Err(ApplicabilityResolutionError::EntryLimitReached { entries, .. }) => {
                            entries.to_string()
                        }
                        Err(_) => "unknown".to_owned(),
                    },
                    elapsed.as_secs_f64() * 1000.0,
                );
                let normalized_root = crate::path_identity::normalize_path(root);
                let prepared = result.as_ref().ok().map(|walk| {
                    // Sorting all the paths can take time on a large checkout.
                    // Keep the flight available for watcher invalidations and
                    // check its generation again before publishing the index.
                    watch.directories = input_directories(&normalized_root, &watch.inputs);
                    Arc::new(CompactSnapshot::new(
                        &normalized_root,
                        &watch,
                        &walk.files_for_compaction(),
                    ))
                });
                let mut state = flight.state.lock();
                // Entry-limit failures throttle retries even if watcher events
                // arrived during the scan. They never certify applicability.
                if let Err(
                    error @ ApplicabilityResolutionError::EntryLimitReached { entries, .. },
                ) = &result
                {
                    let backoff = state
                        .incomplete
                        .as_ref()
                        .map_or(INITIAL_INCOMPLETE_BACKOFF, |previous| {
                            (previous.backoff * 2).min(MAX_INCOMPLETE_BACKOFF)
                        });
                    // Frequent log or database writes must not shorten the delay.
                    // Only a completed walk clears the failure's retry history.
                    state.incomplete = Some(IncompleteWalk {
                        error: error.clone(),
                        retry_at: retry_clock() + backoff,
                        backoff,
                    });
                    crate::slog_warn!(
                    "language-server applicability walk incomplete: root={} entries={} retry_in_seconds={}",
                    root.display(), entries, backoff.as_secs()
                );
                } else if let Ok(walk) = &mut result {
                    state.incomplete = None;
                    // Only unchanged complete scans become applicability snapshots.
                    if state.generation == generation
                        && unchanged(&watch.dependencies)
                        && grammar_unchanged(unloaded_grammar)
                    {
                        let snapshot = prepared.expect("prepared a completed walk");
                        walk.use_compact_index(Arc::clone(&snapshot));
                        state.snapshot = Some(snapshot);
                        state.config = Some(Arc::new(config.clone()));
                        state.config_bytes = Self::config_bytes(config);
                        state.absorbed_entries = 0;
                        state.result = Some(walk.clone());
                        state.unloaded_systemverilog_grammar = unloaded_grammar;
                    }
                }
                self.refresh_flight_size(&flight, &state);
                if result.is_ok() && state.generation != generation {
                    // All triggers received during this scan share one next scan.
                    // Its generation is captured only after settling, so none of
                    // their filesystem changes can be certified by the old result.
                    drop(state);
                    continue;
                }
                running.completion.lock().result = Some(result.clone());
                // Clear the reservation while holding the invalidation lock. A
                // trigger after this point belongs to a new flight, not this result.
                state.running = None;
                drop(state);
                drop(guard);
                return result;
            }
        }
    }

    pub(super) fn invalidate(&self, root: &Path, cause: InvalidationCause) {
        self.invalidate_with_trigger(root, cause, None, 0);
    }

    pub(super) fn invalidate_with_trigger(
        &self,
        root: &Path,
        cause: InvalidationCause,
        trigger_path: Option<&Path>,
        trigger_path_candidates: usize,
    ) {
        let flights = self.lease_related_flights(&self.entries.lock(), root);
        let mut affected = HashSet::from([root.to_path_buf()]);
        for (cached_root, flight) in &flights {
            let mut state = flight.state.lock();
            state.generation = state.generation.wrapping_add(1);
            state.pending_triggers += 1;
            state.result = None;
            state.cause = Some(cause);
            state.trigger_path = trigger_path.map(crate::inspect::job::normalize_path);
            state.trigger_path_candidates = trigger_path_candidates;
            self.refresh_flight_size(flight, &state);
            affected.insert(cached_root.clone());
        }
        for root in affected {
            self.record_invalidation(&root, cause);
        }
    }
}

#[cfg(test)]
mod census_tests {
    use super::*;

    #[test]
    fn owner_census_applicability_root_history_grows_and_can_be_measured_without_waiting() {
        let cache = ApplicabilityCache::default();
        cache.record_invalidation(Path::new("root"), InvalidationCause::SelectionInput);
        let filled = &cache.owner_memory()[0];
        assert_eq!(filled.counts["roots"], 1);
        let mut locked = cache.metrics.lock();
        assert_eq!(cache.owner_memory()[0].status, "busy");
        locked.clear();
        drop(locked);
        let empty = &cache.owner_memory()[0];
        assert_eq!(empty.counts["roots"], 0);
        assert!(empty.estimated_bytes < filled.estimated_bytes);
    }
}
