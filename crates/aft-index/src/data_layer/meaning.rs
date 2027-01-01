//! Meaning search inside a running AFT: a checkout's vector plane
//! ([`super::vectors`]), filled in the background with the configured
//! embedding model.
//!
//! It runs only with the data layer on (`AFT_DATA_LAYER=1`) and semantic
//! search switched on and admitted for the root. A fill embeds what the
//! checkout's current files need and no checkout of the repository has
//! embedded, one round of files at a time; the runtime runs each round as
//! one job of the root's maintenance, so other work on the root runs between
//! rounds. A fill starts when the checkout is built, when it goes quiet
//! after changes, and when a search finds files still waiting for vectors.
//!
//! Meaning search is ready only once every file it applies to within
//! `semantic.max_files` has its vectors or a recorded reason it has none.
//! Before that it serves the files filled so far, and the search says its
//! answer is partial; while nothing is filled it reports itself building.
//!
//! A round that fails is told apart as today's semantic build tells its
//! failures apart ([`FillFailure`]), so aft_search words each as it does
//! today: an embedding backend that cannot be reached for now, ONNX Runtime
//! still being downloaded, a computer without a usable model
//! ([`MeaningOff`]), or a failure waiting will not fix.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use super::checkout::{Checkout, CheckoutView, DataError};
use super::old_index::OldIndex;
use super::status::MeaningOff;
use super::vectors::{
    Coverage, FillBudget, FillPriority, FillProgress, MeaningSnapshot, Producer, VectorPlane,
};
use crate::config::{SemanticBackend, SemanticBackendConfig};
use crate::ort_install::managed::{late_onnx_runtime_for_backend, WAITING_FOR_RUNTIME};
use crate::semantic_index::{model::EmbeddingSelection, SemanticEmbeddingModel};

/// Files whose vectors one fill job publishes together: a round of the
/// fill, and the step in which searches see its progress.
const FILES_PER_ROUND: usize = 256;

/// The stage a meaning plane reports before its first fill round has
/// learned the model's identity, which needs the model loaded (and, for a
/// remote backend, asked for its vector length).
#[doc(hidden)]
pub const STARTING_STAGE: &str = "loading_embedding_model";

/// The stage a meaning plane reports while it fills and has nothing to
/// serve yet.
pub(crate) const FILLING_STAGE: &str = "filling";

/// The stage a meaning plane reports while its fill waits for another fill
/// of the same repository, in this process or another, to publish what it
/// is embedding; it then embeds only what that one did not.
pub(crate) const WAITING_STAGE: &str = "waiting_for_another_fill";

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Why the last fill round stopped, told apart as today's semantic build
/// tells its failures apart. Each is retried; only the wording differs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FillFailure {
    /// The embedding backend could not be reached, or refused for a while
    /// (a paused model lane, a transient error); its health records why.
    Unreachable(String),
    /// ONNX Runtime is missing while the plugin is still downloading it.
    WaitingForRuntime,
    /// A write exhausted the shared index family's available space.
    DiskFull,
    /// This computer cannot search by meaning, and nothing is broken. Retried
    /// like a failure, so a model that arrives is found.
    Off(MeaningOff),
    /// Anything else, with the message today's index status would carry.
    Failed(String),
}

impl FillFailure {
    /// The message status and replies carry.
    pub(crate) fn message(&self) -> &str {
        match self {
            Self::Unreachable(reason) | Self::Failed(reason) => reason,
            Self::WaitingForRuntime => WAITING_FOR_RUNTIME,
            Self::DiskFull => crate::view_disk_full::MESSAGE,
            Self::Off(off) => off.reason(),
        }
    }
}

impl aft_store::heap::HeapBytes for FillFailure {
    fn heap_bytes(&self, seen: &mut aft_store::heap::Seen) -> usize {
        match self {
            Self::Unreachable(reason) | Self::Failed(reason) => reason.heap_bytes(seen),
            Self::WaitingForRuntime | Self::DiskFull | Self::Off(_) => 0,
        }
    }
}

/// How a checkout's meaning search stands.
#[derive(Debug, Clone)]
pub enum MeaningState {
    /// Semantic search is off or not admitted for the root.
    Off,
    /// The checkout has published nothing yet, so there is nothing to fill.
    Unpublished,
    /// No fill has learned the model's identity yet, so nothing can be
    /// searched: the first round is queued or loading the model.
    Starting,
    /// The last fill failed before any plane could be read, with why.
    Blocked(FillFailure),
    /// The plane at the generation it read last, paired with the view.
    Serving {
        snapshot: MeaningSnapshot,
        /// The last fill's failure, kept until a fill succeeds: the files it
        /// did not reach stay pending.
        failure: Option<FillFailure>,
    },
}

impl MeaningState {
    pub(super) fn with_disk_pause(self, paused: bool) -> Self {
        match self {
            Self::Serving { snapshot, failure } => Self::Serving {
                snapshot,
                failure: if paused {
                    Some(FillFailure::DiskFull)
                } else {
                    failure.filter(|failure| !matches!(failure, FillFailure::DiskFull))
                },
            },
            Self::Starting | Self::Blocked(_) if paused => Self::Blocked(FillFailure::DiskFull),
            Self::Blocked(FillFailure::DiskFull) => Self::Starting,
            state => state,
        }
    }
}

/// What one fill round left to do.
#[derive(Debug)]
pub(crate) enum Round {
    /// Files remain for the next round.
    More,
    /// Every file the round set out to fill is filled.
    Done,
    /// Semantic search is off, or the checkout has nothing published yet.
    Idle,
    /// Another fill of the repository holds its fill lock, so the round
    /// stopped before reading any file; the fill starts again once that
    /// lock is free.
    Waiting,
    /// The family is already paused; no new write was attempted.
    DiskFullWaiting,
    /// The engine declined a deferrable batch until power returns.
    OnBattery(crate::synapse_embed::LanePause),
    /// Only deferrable files remain, and the engine's battery wait is active.
    BatteryWaiting,
    /// The round failed; the fill is tried again later.
    Failed(FillFailure),
}

impl Round {
    fn from_write_error(error: DataError) -> Self {
        match error {
            DataError::Cancelled => Self::Idle,
            DataError::DiskFull => Self::Failed(FillFailure::DiskFull),
            DataError::DiskFullWaiting => Self::DiskFullWaiting,
            error => Self::Failed(FillFailure::Failed(error.to_string())),
        }
    }
}

/// The configuration revision a plane was made for, and the plane.
struct Configured {
    revision: u64,
    plane: Arc<VectorPlane>,
}

/// One checkout's meaning search: its configuration, its plane once a fill
/// has made it, and the fill's last outcome.
#[derive(Default)]
pub(crate) struct Meaning {
    /// Plane replacement and fill failures change memory independently of edits.
    memory_epoch: std::sync::atomic::AtomicU64,
    /// AFT's storage folder, which contains managed ONNX Runtime versions.
    storage: PathBuf,
    /// The last bind or query's semantic configuration. A missing backend
    /// means meaning search is off; a missing configuration means the
    /// checkout has not checked admission yet. Take this before `plane` if
    /// both are needed.
    config: Mutex<Option<ConfiguredMeaning>>,
    /// Discovery holds no local model and never runs on the query path.
    model_probe: Mutex<ModelProbe>,
    /// The paths whose files a fill must not embed.
    read_deny: Arc<aft_base::read_deny::Live>,
    pub(super) hold_notes: Arc<std::sync::atomic::AtomicBool>,
    /// The plane for `config`, made by the first fill round under it.
    plane: Mutex<Option<Configured>>,
    /// Whether a text view needs a plane at all, cached by text generation.
    empty_view: Mutex<Option<(String, bool)>>,
    /// The embedding model a fill uses, with the configuration it was made
    /// for, kept between the fill's rounds and dropped once the fill
    /// finishes, so an idle checkout holds no model. Only background fills
    /// take this mutex, so a Synapse embedding request cannot block readers.
    model: Mutex<Option<(SemanticBackendConfig, SemanticEmbeddingModel)>>,
    /// The last fill failure, until a fill round succeeds.
    failure: Mutex<Option<FillFailure>>,
    /// The last round's progress through its fill.
    progress: Mutex<Option<FillProgress>>,
    /// When the fill under way started and when a fill last stored what
    /// it filled, for health (see [`FillTimes`]).
    times: Mutex<FillTimes>,
    /// What the fill under way, or the last one, did over its rounds.
    totals: Mutex<FillTotals>,
    /// Set for a checkout a parent folder's session holds for one of its
    /// child repositories ([`Self::read_only`]): its plane only reads the
    /// vectors the repository's store already holds, and no fill runs for
    /// it, since semantic search is not admitted for a repository no session
    /// has opened.
    reads_only: std::sync::atomic::AtomicBool,
    /// When a read-only plane last looked for a newer generation.
    refreshed_at: Mutex<Option<std::time::Instant>>,
    /// A fill under the current configuration has finished, so files still
    /// waiting for vectors are being refreshed after edits, not embedded for
    /// the first time: status reports the plane ready with a refreshing
    /// count, as today's index does. Cleared when a new configuration makes
    /// a new plane, whose first fill is a build again. Kept in memory only:
    /// after a restart the plane counts as built once a fill finishes.
    filled: std::sync::atomic::AtomicBool,
}

struct ConfiguredMeaning {
    admission_generation: u64,
    /// An admission recheck for the same backend configuration keeps this revision.
    revision: u64,
    backend: Option<SemanticBackendConfig>,
}

const MODEL_RECHECK: std::time::Duration = std::time::Duration::from_secs(60);
/// How long the engine must name the same other model before AFT changes to it.
/// The list is short for a while when the engine starts or exchanges a model,
/// and a change indexes the project anew.
const MODEL_SETTLED: std::time::Duration = std::time::Duration::from_secs(5 * 60);

#[derive(Debug, PartialEq, Eq)]
enum DiscoveredModel {
    Synapse(String, crate::synapse_embed::SynapseIdentity),
    Builtin,
}

#[derive(Default)]
struct ModelProbe {
    checked_at: Option<std::time::Instant>,
    current: Option<(DiscoveredModel, EmbeddingSelection)>,
    candidate: Option<(DiscoveredModel, std::time::Instant)>,
}

impl ModelProbe {
    fn due(&self, now: std::time::Instant) -> bool {
        self.current.is_none()
            || self
                .checked_at
                .is_none_or(|at| now.saturating_duration_since(at) >= MODEL_RECHECK)
    }

    fn observe(
        &mut self,
        now: std::time::Instant,
        result: Result<EmbeddingSelection, String>,
    ) -> Result<bool, String> {
        self.checked_at = Some(now);
        let selection = match result {
            Ok(selection) => selection,
            Err(error) => {
                self.candidate = None;
                return if self.current.is_some() {
                    Ok(false)
                } else {
                    Err(error)
                };
            }
        };
        let found = match selection.discovered_model() {
            Some((model, pin)) => DiscoveredModel::Synapse(model, pin),
            None => DiscoveredModel::Builtin,
        };
        let changed = self
            .current
            .as_ref()
            .is_some_and(|(current, _)| *current != found);
        if changed {
            let since = match self.candidate.take() {
                Some((candidate, since)) if candidate == found => since,
                _ => now,
            };
            if now.saturating_duration_since(since) < MODEL_SETTLED {
                self.candidate = Some((found, since));
                return Ok(false);
            }
        }
        self.candidate = None;
        self.current = Some((found, selection));
        Ok(changed)
    }
}

#[cfg(test)]
mod model_probe_tests {
    use super::*;
    use crate::semantic_index::{
        local_embedding_provider::LocalEmbeddingProvider, SemanticIndexFingerprint,
    };
    use crate::synapse_embed::pause_test_support::{
        models_list_code_sample, with_changing_synapse_catalog, START,
    };
    use serde_json::json;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::time::Instant;

    struct TwoDimensions;

    impl LocalEmbeddingProvider for TwoDimensions {
        fn embed(&mut self, texts: &[String]) -> Result<Vec<Vec<f32>>, String> {
            Ok(vec![vec![1.0, 0.0]; texts.len()])
        }
    }

    #[test]
    fn synapse_code_model_switches_both_ways_without_rekeying_on_a_list_failure() {
        let reply = AtomicUsize::new(0);
        with_changing_synapse_catalog(
            move || match reply.fetch_add(1, Ordering::SeqCst) {
                0 | 1 | 7 | 8 => models_list_code_sample(false),
                3 => json!({"result":{"models":"unreadable"}}),
                _ => models_list_code_sample(true),
            },
            Arc::new(AtomicU64::new(START)),
            START,
            |_| unreachable!("embedding should not be refused"),
            |mut config, _requests| {
                // The fixture only accepts one connection. Keep its route open
                // even while the selected model does not use Synapse.
                config.model = "bekko-embedding-a25m".into();
                let _route = EmbeddingSelection::resolve(&config, None).unwrap();
                config.model.clear();
                config.synapse_builtin_fallback = true;
                let local = SemanticIndexFingerprint::for_config_dimension(
                    &SemanticBackendConfig::default(),
                    2,
                );
                let fingerprint = |selection: &EmbeddingSelection| {
                    let mut model = if matches!(selection, EmbeddingSelection::BuiltinForCode) {
                        assert_eq!(
                            selection.effective_config(&config).model,
                            "all-MiniLM-L6-v2"
                        );
                        SemanticEmbeddingModel::from_local_provider_for_test(
                            Box::new(TwoDimensions),
                            config.route_project_root.clone().unwrap(),
                        )
                    } else {
                        SemanticEmbeddingModel::from_selection(&config, selection.clone(), false)
                            .unwrap()
                    };
                    model.fingerprint(&config).unwrap()
                };
                let mut probe = ModelProbe::default();
                let mut now = Instant::now();
                let mut engine = None;
                for (round, changed) in [false, false, false, false, true, false, false, true]
                    .into_iter()
                    .enumerate()
                {
                    assert!(probe.due(now));
                    let answer = EmbeddingSelection::resolve(&config, None);
                    assert_eq!(
                        answer.is_err(),
                        round == 2,
                        "round {round}: {:?}",
                        answer.as_ref().err()
                    );
                    assert_eq!(
                        probe.observe(now, answer).unwrap(),
                        changed,
                        "round {round}"
                    );
                    assert!(!probe.due(now));
                    now += MODEL_SETTLED;
                    let (_, current) = probe.current.as_ref().unwrap();
                    let actual = fingerprint(current);
                    match round {
                        4 => {
                            assert_eq!(actual.backend, "synapse");
                            assert_eq!(
                                actual.synapse_default_pin().unwrap().fingerprint,
                                "62b20d3a03d6e17a6022925dc3c5da4766bc89b1e11233d8c5c10d146871b37c"
                            );
                            assert_ne!(
                                Producer::from_fingerprint(&actual).model(),
                                Producer::from_fingerprint(&local).model()
                            );
                            engine = Some(actual);
                        }
                        5 | 6 => assert_eq!(&actual, engine.as_ref().unwrap()),
                        _ => {
                            assert_eq!(actual, local);
                            assert_eq!(
                                Producer::from_fingerprint(&actual).model(),
                                Producer::from_fingerprint(&local).model()
                            );
                        }
                    }
                }
            },
        );
    }
}

/// How long a read-only plane serves the generation it read before it looks
/// for a newer one: looking costs a directory listing and a file read.
const READ_ONLY_REFRESH: std::time::Duration = std::time::Duration::from_secs(1);

/// When meaning search's fill moved, for health's stuck-plane check. Both
/// in milliseconds since the Unix epoch.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct FillTimes {
    /// When the first round of the fill under way started; `None` when no
    /// fill is under way. A fill lasts from its first round until a round
    /// finishes it or finds nothing to do; a failed round keeps it open, so
    /// a fill that keeps failing keeps its start.
    pub(crate) started_at_ms: Option<u64>,
    /// When a round last stored vectors and chunk maps
    /// ([`FillProgress::stored_at_ms`]), in this fill or an earlier one.
    pub(crate) stored_at_ms: Option<u64>,
}

/// What one fill did over all its rounds, for the line the log gets when
/// it finishes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct FillTotals {
    /// Files whose chunk maps it stored.
    pub(crate) files: usize,
    /// Chunks whose vectors it took from the old meaning index.
    pub(crate) chunks_imported: usize,
    /// Chunks it sent to the embedding model.
    pub(crate) chunks_embedded: usize,
}

impl Meaning {
    /// Meaning search for a checkout of a store under `storage`, AFT's
    /// storage folder.
    pub(crate) fn new(storage: &Path) -> Self {
        Self {
            storage: storage.to_path_buf(),
            ..Self::default()
        }
    }

    /// `sandbox.read_deny` as the root's fills follow it.
    pub(super) fn read_deny(&self) -> &aft_base::read_deny::Live {
        &self.read_deny
    }

    /// Takes `config` as the root's semantic configuration (`None` when
    /// semantic search is off for it). A different configuration drops the
    /// plane, so the next fill round loads the new model and embeds with it.
    /// Returns whether it changed.
    pub(crate) fn configure(&self, config: Option<&SemanticBackendConfig>) -> bool {
        self.apply_config(crate::semantic_admission::generation(), config)
    }

    fn apply_config(&self, generation: u64, config: Option<&SemanticBackendConfig>) -> bool {
        let mut current = lock(&self.config);
        if let Some(current) = current.as_mut() {
            if current.admission_generation > generation {
                return false;
            }
            if current.backend.as_ref() == config {
                current.admission_generation = generation;
                return false;
            }
        }
        let revision = current
            .as_ref()
            .map_or(0, |current| current.revision.wrapping_add(1));
        *current = Some(ConfiguredMeaning {
            admission_generation: generation,
            revision,
            backend: config.cloned(),
        });
        // Clear the old state while still holding config so a new round
        // cannot install a plane only to have it cleared here.
        *lock(&self.model_probe) = ModelProbe::default();
        *lock(&self.plane) = None;
        *lock(&self.failure) = None;
        *lock(&self.progress) = None;
        *lock(&self.times) = FillTimes::default();
        *lock(&self.totals) = FillTotals::default();
        *lock(&self.refreshed_at) = None;
        self.memory_epoch
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        true
    }

    /// Makes this checkout's meaning search read only the vectors its
    /// repository's store holds for `config`'s model, whose identity is
    /// `fingerprint`, whichever checkout embedded them: no fill ever runs
    /// for it, and files without vectors stay unfilled. Reads the newest
    /// generation now if the last read is over [`READ_ONLY_REFRESH`] old.
    ///
    /// # Errors
    ///
    /// When the plane cannot be made.
    pub(crate) fn read_only(
        &self,
        checkout: &Arc<Checkout>,
        config: &SemanticBackendConfig,
        fingerprint: &crate::semantic_index::SemanticIndexFingerprint,
    ) -> Result<(), String> {
        self.reads_only
            .store(true, std::sync::atomic::Ordering::Release);
        self.configure(Some(config));
        if let Some((revision, _)) = self.config().filter(|(_, current)| current == config) {
            self.plane_for(checkout, config, revision, || Ok(fingerprint.clone()))?;
        }
        self.refresh_read_only();
        Ok(())
    }

    /// Whether this checkout's meaning search only reads (see
    /// [`Self::read_only`]).
    pub(crate) fn reads_only(&self) -> bool {
        self.reads_only.load(std::sync::atomic::Ordering::Acquire)
    }

    /// For a read-only plane, reads the store's newest generation if the
    /// last read is over [`READ_ONLY_REFRESH`] old; does nothing otherwise.
    pub(crate) fn refresh_read_only(&self) {
        if !self.reads_only() {
            return;
        }
        let Some(plane) = lock(&self.plane)
            .as_ref()
            .map(|configured| Arc::clone(&configured.plane))
        else {
            return;
        };
        {
            let mut refreshed_at = lock(&self.refreshed_at);
            if refreshed_at.is_some_and(|at| at.elapsed() < READ_ONLY_REFRESH) {
                return;
            }
            *refreshed_at = Some(std::time::Instant::now());
        }
        let failure = plane
            .refresh()
            .err()
            .map(|error| FillFailure::Failed(error.to_string()));
        self.set_read_only_failure(failure);
    }

    /// Reads `newest` when the plane's generation is at least `far` older,
    /// so an idle checkout's meaning search does not keep every vector
    /// segment merged away since on disk. A plane being made, or a read that
    /// fails, is left as it is.
    pub(super) fn catch_up(&self, newest: aft_store::ids::Generation, far: u64) {
        let Some(plane) = self
            .plane
            .try_lock()
            .ok()
            .and_then(|slot| slot.as_ref().map(|current| Arc::clone(&current.plane)))
        else {
            return;
        };
        if plane.generations_behind(newest) >= far {
            let _ = plane.refresh();
        }
    }

    fn set_read_only_failure(&self, failure: Option<FillFailure>) {
        let mut current = lock(&self.failure);
        if *current != failure {
            *current = failure;
            self.memory_epoch
                .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        }
    }

    /// Recheck with each bind, or on a query if no configuration was given
    /// or the set of sessions opening a root for meaning search changed
    /// (see `semantic_admission`). Probing Git on every query would read the
    /// filesystem even for a checkout whose admission is unchanged.
    pub(crate) fn configure_for_root(
        &self,
        binding: bool,
        config: impl FnOnce() -> Option<SemanticBackendConfig>,
    ) {
        let generation = crate::semantic_admission::generation();
        if binding
            || (!self.reads_only()
                && lock(&self.config)
                    .as_ref()
                    .is_none_or(|current| current.admission_generation != generation))
        {
            // Capture the generation before resolving admission so a racing
            // change leaves this answer eligible for another check.
            self.apply_config(generation, config().as_ref());
        }
    }

    /// Whether semantic search is on for the root.
    pub(crate) fn enabled(&self) -> bool {
        lock(&self.config)
            .as_ref()
            .is_some_and(|config| config.backend.is_some())
    }

    pub(super) fn revision(&self) -> Option<u64> {
        let current = lock(&self.config);
        let current = current.as_ref()?;
        current.backend.as_ref().map(|_| current.revision)
    }

    fn config(&self) -> Option<(u64, SemanticBackendConfig)> {
        let current = lock(&self.config);
        let current = current.as_ref()?;
        Some((current.revision, current.backend.clone()?))
    }

    pub(super) fn synapse_lane(&self) -> Option<String> {
        self.config()
            .filter(|(_, config)| {
                config.backend == SemanticBackend::Synapse && !self.builtin_code_model()
            })
            .map(|(_, config)| config.model)
    }

    pub(super) fn builtin_code_model(&self) -> bool {
        matches!(
            &lock(&self.model_probe).current,
            Some((DiscoveredModel::Builtin, _))
        )
    }

    fn auto_synapse(config: &SemanticBackendConfig) -> bool {
        config.backend == SemanticBackend::Synapse && config.model.is_empty()
    }

    pub(super) fn model_probe_due(&self) -> bool {
        lock(&self.config)
            .as_ref()
            .and_then(|current| current.backend.as_ref())
            .is_some_and(Self::auto_synapse)
            && lock(&self.model_probe).due(std::time::Instant::now())
    }

    fn embedding_selection(
        &self,
        config: &SemanticBackendConfig,
        revision: u64,
    ) -> Result<Option<EmbeddingSelection>, String> {
        if !Self::auto_synapse(config) {
            return EmbeddingSelection::resolve(config, None).map(Some);
        }
        if lock(&self.model_probe).due(std::time::Instant::now()) {
            let result = EmbeddingSelection::resolve(config, None);
            let current = lock(&self.config);
            if !current
                .as_ref()
                .is_some_and(|config| config.revision == revision)
            {
                return Ok(None);
            }
            let mut probe = lock(&self.model_probe);
            if probe.observe(std::time::Instant::now(), result)? {
                // Vectors remain stored under the model that produced them.
                // Only the active plane is replaced, as on a config change.
                *lock(&self.plane) = None;
                self.filled
                    .store(false, std::sync::atomic::Ordering::Release);
            }
        }
        Ok(lock(&self.model_probe)
            .current
            .as_ref()
            .map(|(_, selection)| selection.clone()))
    }

    /// How meaning search stands for `view`, the checkout's current view
    /// (`None` before anything is published).
    pub(crate) fn state(&self, view: Option<&CheckoutView>) -> MeaningState {
        self.state_inner(view, None)
    }

    pub(super) fn cached_state(
        &self,
        view: Option<&CheckoutView>,
        on_cache_miss: impl Fn(&Arc<VectorPlane>),
    ) -> MeaningState {
        self.state_inner(view, Some(&on_cache_miss))
    }

    /// Admission only trusts resident members of this exact view. Never
    /// wait for a fill or request a coverage rebuild to answer this probe.
    pub(super) fn search_view_is_warm(&self, view: &CheckoutView) -> bool {
        if !self.config.try_lock().is_ok_and(|config| {
            config
                .as_ref()
                .is_some_and(|config| config.backend.is_some())
        }) || !self
            .failure
            .try_lock()
            .is_ok_and(|failure| failure.is_none())
        {
            return false;
        }
        self.plane
            .try_lock()
            .ok()
            .and_then(|slot| slot.as_ref().map(|current| Arc::clone(&current.plane)))
            .and_then(|plane| plane.cached_snapshot(view))
            .is_some_and(|snapshot| snapshot.coverage().pending.is_empty())
            || (!self.reads_only() && self.view_is_empty(view, false))
    }

    fn view_is_empty(&self, view: &CheckoutView, survey: bool) -> bool {
        let generation = view.text_generation();
        if let Ok(cached) = self.empty_view.try_lock() {
            if let Some((_, empty)) = cached.as_ref().filter(|(key, _)| key == &generation) {
                return *empty;
            }
        }
        if !survey {
            return false;
        }
        let empty = !super::vectors::has_semantic_paths(view);
        *lock(&self.empty_view) = Some((generation, empty));
        self.memory_epoch
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        empty
    }

    /// An automatic fill need not initialize a model or open a vector store
    /// when the checkout has no file that could be a member of its plane.
    pub(super) fn empty_before_fill(&self, checkout: &Checkout) -> bool {
        let cold = lock(&self.plane).is_none();
        cold && checkout
            .view()
            .is_some_and(|view| self.view_is_empty(&view, true))
    }

    pub(super) fn is_current_plane(&self, plane: &Arc<VectorPlane>) -> bool {
        lock(&self.plane)
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(&current.plane, plane))
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(super) fn plane_for_test(&self) -> Arc<VectorPlane> {
        Arc::clone(&lock(&self.plane).as_ref().unwrap().plane)
    }

    #[cfg(test)]
    pub(super) fn probe_plane_for_test(
        &self,
        checkout: &Arc<Checkout>,
        probe: impl FnOnce(),
    ) -> bool {
        let (revision, config) = self.config().unwrap();
        self.plane_for(checkout, &config, revision, || {
            probe();
            Ok(crate::semantic_index::SemanticIndexFingerprint::for_config_dimension(&config, 2))
        })
        .unwrap()
        .is_some()
    }

    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn refresh_for_test(&self, view: Option<&CheckoutView>) {
        *lock(&self.refreshed_at) = None;
        self.refresh_read_only();
        self.state(view);
    }

    fn state_inner(
        &self,
        view: Option<&CheckoutView>,
        on_cache_miss: Option<&dyn Fn(&Arc<VectorPlane>)>,
    ) -> MeaningState {
        if !self.enabled() {
            return MeaningState::Off;
        }
        let Some(view) = view else {
            return MeaningState::Unpublished;
        };
        let plane = {
            let slot = if on_cache_miss.is_some() {
                // Push status only consumes cached data, even during plane replacement.
                let Ok(slot) = self.plane.try_lock() else {
                    return MeaningState::Starting;
                };
                slot
            } else {
                lock(&self.plane)
            };
            slot.as_ref()
                .map(|configured| Arc::clone(&configured.plane))
        };
        let failure = lock(&self.failure).clone();
        let Some(plane) = plane else {
            if !self.reads_only() && self.view_is_empty(view, on_cache_miss.is_none()) {
                return MeaningState::Serving {
                    snapshot: MeaningSnapshot::empty(view),
                    failure: None,
                };
            }
            return match failure {
                Some(failure) => MeaningState::Blocked(failure),
                None => MeaningState::Starting,
            };
        };
        let snapshot = if let Some(on_cache_miss) = on_cache_miss {
            match plane.cached_snapshot(view) {
                Some(snapshot) => Ok(snapshot),
                // No counts are certified for this view yet; never label an
                // older view's coverage as current during refresh.
                None => {
                    on_cache_miss(&plane);
                    return MeaningState::Starting;
                }
            }
        } else {
            plane.snapshot(view)
        };
        match snapshot {
            Ok(snapshot) => MeaningState::Serving { snapshot, failure },
            Err(error) => MeaningState::Blocked(FillFailure::Failed(error.to_string())),
        }
    }

    /// The last fill round's progress, if a fill ran.
    pub(crate) fn progress(&self) -> Option<FillProgress> {
        *lock(&self.progress)
    }

    /// When the fill under way started and when a fill last stored.
    pub(crate) fn times(&self) -> FillTimes {
        *lock(&self.times)
    }

    /// What the fill under way, or the last one, did over its rounds.
    pub(crate) fn totals(&self) -> FillTotals {
        *lock(&self.totals)
    }

    /// Records that a round starts: the fill's start, unless a fill is
    /// already under way.
    pub(crate) fn note_round_started(&self) {
        let mut times = lock(&self.times);
        if times.started_at_ms.is_none() {
            times.started_at_ms = Some(super::vectors::unix_ms());
            *lock(&self.totals) = FillTotals::default();
        }
    }

    /// Records how a round ended: one that finished the fill, or found
    /// nothing to do, ends it.
    pub(crate) fn note_round_ended(&self, outcome: &Round) {
        if matches!(outcome, Round::Done | Round::Idle) {
            lock(&self.times).started_at_ms = None;
        }
        if matches!(outcome, Round::Done) {
            self.filled
                .store(true, std::sync::atomic::Ordering::Release);
        }
    }

    /// Whether a fill under the current configuration has finished; see
    /// the `filled` field.
    pub(crate) fn filled(&self) -> bool {
        self.filled.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Records a round's progress report, and when it stored, if it did.
    pub(crate) fn note_progress(&self, step: FillProgress) {
        *lock(&self.progress) = Some(step);
        if let Some(stored) = step.stored_at_ms {
            lock(&self.times).stored_at_ms = Some(stored);
        }
    }

    /// What meaning search holds in memory for the checkout, measured as the
    /// [`aft_store::heap`] module describes: its plane (see
    /// [`VectorPlane::memory`]) and the last fill failure's text. `None`
    /// while another thread holds the plane's slot; nothing here waits. The
    /// embedding model a fill keeps between its rounds is not counted: a
    /// local model is shared by the process and counted once with its
    /// embedding sessions, and a remote one holds no model in this process.
    pub(crate) fn memory(&self, seen: &mut aft_store::heap::Seen) -> Option<usize> {
        use aft_store::heap::HeapBytes as _;
        let plane = match self.plane.try_lock() {
            Ok(slot) => slot
                .as_ref()
                .map(|configured| Arc::clone(&configured.plane)),
            Err(std::sync::TryLockError::Poisoned(slot)) => slot
                .into_inner()
                .as_ref()
                .map(|configured| Arc::clone(&configured.plane)),
            Err(std::sync::TryLockError::WouldBlock) => return None,
        };
        let plane = plane.map_or(0, |plane| {
            if seen.first(Arc::as_ptr(&plane)) {
                std::mem::size_of::<VectorPlane>() + plane.memory(seen)
            } else {
                0
            }
        });
        Some(plane + self.failure.heap_bytes(seen) + self.empty_view.heap_bytes(seen))
    }

    pub(crate) fn memory_epoch(&self) -> u64 {
        self.memory_epoch.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Runs one round of the fill for `checkout`: loads the model if no
    /// round of this fill has, makes the plane if no round under this
    /// configuration has, and fills one round of files.
    pub(super) fn round(
        &self,
        checkout: &Arc<Checkout>,
        priority: Option<FillPriority<'_>>,
    ) -> Round {
        let _alloc_label = crate::alloc_trace::scope(
            crate::alloc_trace::Label::MEANING_FILL,
            Some(checkout.root()),
        );
        let Some((revision, config)) = self.config() else {
            return Round::Idle;
        };
        if self.reads_only() {
            return Round::Idle;
        }
        if checkout.view().is_none() {
            // The build that publishes the checkout starts the next fill.
            return Round::Idle;
        }
        self.note_round_started();
        let mut model = lock(&self.model);
        let outcome = self.fill_round(checkout, &config, revision, &mut model, priority);
        // A superseded round must not update the new configuration's fill status.
        let current = lock(&self.config);
        if !current
            .as_ref()
            .is_some_and(|config| config.revision == revision)
        {
            *model = None;
            return Round::More;
        }
        match &outcome {
            // A waiting round keeps its model for the round that follows
            // once the other fill lets go of the lock.
            Round::More | Round::Waiting => {
                *lock(&self.failure) = None;
                crate::semantic_index::clear_embedding_backend_retry_status(checkout.root());
            }
            Round::Done | Round::Idle | Round::OnBattery(_) | Round::BatteryWaiting => {
                *model = None;
                *lock(&self.failure) = None;
                crate::semantic_index::clear_embedding_backend_retry_status(checkout.root());
            }
            Round::Failed(failure) => {
                // A failed embedder may recover; load it again next time.
                *model = None;
                *lock(&self.failure) = Some(failure.clone());
            }
            Round::DiskFullWaiting => {}
        }
        self.note_round_ended(&outcome);
        self.memory_epoch
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        drop(current);
        #[cfg(any(test, feature = "test-support"))]
        if matches!(outcome, Round::Done) {
            if let Some(gate) = model_load_gate_for_test(checkout.root()) {
                lock(&gate.state).done_rounds += 1;
                gate.changed.notify_all();
            }
        }
        outcome
    }

    /// Tells `error` apart as today's semantic build does, and records an
    /// unreachable backend in its health, which aft_search and status read
    /// for the root at `root`. Only a failure loading the configured model
    /// can report missing ONNX Runtime and start a download.
    fn failure(
        &self,
        root: &Path,
        error: String,
        loading: Option<&SemanticBackendConfig>,
    ) -> FillFailure {
        if error.starts_with(crate::semantic_index::ONNX_RUNTIME_MISSING_PREFIX)
            && loading.is_some_and(|config| {
                matches!(
                    late_onnx_runtime_for_backend(
                        &self.storage,
                        config.backend == SemanticBackend::Fastembed
                    ),
                    crate::semantic_index::LateOnnxRuntime::Downloading
                )
            })
        {
            return FillFailure::WaitingForRuntime;
        }
        if let Some(off) = MeaningOff::from_text(&error) {
            // An outage recorded by an earlier round is over: the daemon answered.
            crate::semantic_index::clear_embedding_backend_retry_status(root);
            return FillFailure::Off(off);
        }
        let clean = crate::semantic_index::strip_transient_embedding_marker(&error);
        // A paused model lane is recorded by the client that met it.
        if crate::synapse_embed::LanePause::from_error(&error).is_some() {
            return FillFailure::Unreachable(clean);
        }
        if crate::semantic_index::embedding_failure_is_transient(&error) {
            crate::semantic_index::note_embedding_backend_build_failure(root, &error);
            return FillFailure::Unreachable(clean);
        }
        FillFailure::Failed(clean)
    }

    fn fill_round(
        &self,
        checkout: &Arc<Checkout>,
        config: &SemanticBackendConfig,
        revision: u64,
        model: &mut Option<(SemanticBackendConfig, SemanticEmbeddingModel)>,
        priority: Option<FillPriority<'_>>,
    ) -> Round {
        #[cfg(all(any(test, feature = "test-support"), target_os = "linux"))]
        if main_parity_vectors::uses_constant_vectors(checkout.root()) {
            return self.fill_main_parity_vectors(checkout, config, revision);
        }
        if model
            .as_ref()
            .is_none_or(|(made_for, _)| made_for != config)
        {
            // A plane already made for this configuration knows which files
            // still need vectors. Without one, the model must load first: the
            // plane's stored vectors are keyed by the model that produced them.
            let existing = lock(&self.plane)
                .as_ref()
                .filter(|configured| configured.revision == revision)
                .map(|configured| Arc::clone(&configured.plane));
            let up_to_date = match existing.as_ref().map(|plane| plane.fill_waiting()) {
                Some(Ok(false)) => true,
                Some(Err(error)) => return Round::from_write_error(error),
                _ => false,
            };
            if up_to_date && !self.model_probe_due() {
                return Round::Done;
            }
            *model = None;
            #[cfg(any(test, feature = "test-support"))]
            if let Some(gate) = model_load_gate_for_test(checkout.root()) {
                let mut state = lock(&gate.state);
                state.loads += 1;
                gate.changed.notify_all();
                drop(
                    gate.changed
                        .wait_while(state, |state| !state.released)
                        .unwrap(),
                );
            }
            #[cfg(any(test, feature = "test-support"))]
            if let Some(error) = model_failure_for_test(checkout.root()) {
                return Round::Failed(self.failure(checkout.root(), error, Some(config)));
            }
            #[cfg(any(test, feature = "test-support"))]
            if let Some(dimensions) = model_free_dimensions_for_test(checkout.root()) {
                return self.fill_without_model_for_test(checkout, config, revision, dimensions);
            }
            #[cfg(any(test, feature = "test-support"))]
            let constant_dimensions = lock(constant_vectors_for_test())
                .get(checkout.root())
                .copied();
            #[cfg(any(test, feature = "test-support"))]
            if let Some(dimensions) = constant_dimensions {
                return self.fill_constant_vectors_for_test(checkout, config, revision, dimensions);
            }
            #[cfg(feature = "test-hooks")]
            hold_model_creation_for_exit_test();
            let selection = match self.embedding_selection(config, revision) {
                Ok(Some(selection)) => selection,
                Ok(None) => return Round::More,
                Err(error) => {
                    return Round::Failed(self.failure(checkout.root(), error, Some(config)))
                }
            };
            if up_to_date && existing.is_some_and(|plane| self.is_current_plane(&plane)) {
                return Round::Done;
            }
            let effective = selection.effective_config(config).into_owned();
            match SemanticEmbeddingModel::from_selection(config, selection, false) {
                Ok(loaded) => *model = Some((config.clone(), loaded)),
                Err(error) => {
                    return Round::Failed(self.failure(checkout.root(), error, Some(&effective)))
                }
            }
        }
        let (_, model) = model.as_mut().expect("loaded above");
        let plane = match self.plane_for(checkout, config, revision, || model.fingerprint(config)) {
            Ok(Some(plane)) => plane,
            Ok(None) => return Round::More,
            Err(error) => return Round::Failed(self.failure(checkout.root(), error, None)),
        };
        let budget = FillBudget {
            max_batch: model.max_batch_size(),
            files_per_round: FILES_PER_ROUND,
        };
        let priority = priority.filter(|_| !self.filled() && model.uses_synapse());
        let filled = plane.fill_round_unless_blocked(
            &mut |texts, can_wait| model.embed_fill(texts, can_wait),
            budget,
            priority,
            &mut |step| {
                self.note_progress(step);
            },
        );
        if let Ok(report) = &filled {
            let mut totals = lock(&self.totals);
            totals.files += report.files_filled;
            totals.chunks_imported += report.chunks_imported;
            totals.chunks_embedded += report.chunks_embedded;
        }
        match filled {
            Err(error) => Round::from_write_error(error),
            Ok(report) => match report.error {
                Some(error) => match crate::synapse_embed::LanePause::from_error(&error) {
                    Some(pause) if pause.cause == crate::synapse_embed::PauseCause::OnBattery => {
                        Round::OnBattery(pause)
                    }
                    _ => Round::Failed(self.failure(checkout.root(), error, None)),
                },
                None if report.blocked_by_other_fill => Round::Waiting,
                None if report.waiting_for_power => Round::BatteryWaiting,
                None if report.files_left > 0 => Round::More,
                None => Round::Done,
            },
        }
    }

    /// The plane for `config`, made now if no round under it has: its
    /// producer is the model's `fingerprint`. Returns `None` if the config
    /// changed while obtaining the fingerprint.
    fn plane_for(
        &self,
        checkout: &Arc<Checkout>,
        config: &SemanticBackendConfig,
        revision: u64,
        fingerprint: impl FnOnce() -> Result<crate::semantic_index::SemanticIndexFingerprint, String>,
    ) -> Result<Option<Arc<VectorPlane>>, String> {
        let existing = lock(&self.plane)
            .as_ref()
            .filter(|configured| configured.revision == revision)
            .map(|configured| Arc::clone(&configured.plane));
        if existing.is_some() {
            return Ok(existing);
        }

        // Learning the dimension can call the embedding backend. Checkout
        // status readers must still be able to see that meaning is starting.
        let fingerprint = fingerprint();
        let current = lock(&self.config);
        if !current
            .as_ref()
            .is_some_and(|config| config.revision == revision)
        {
            return Ok(None);
        }
        let mut slot = lock(&self.plane);
        if let Some(configured) = slot.as_ref() {
            return Ok(Some(Arc::clone(&configured.plane)));
        }
        let fingerprint = fingerprint?;
        // A read-only plane never fills, so it never opens the old index.
        let old = OldIndex::of_checkout(&self.storage, checkout.root(), fingerprint.clone());
        let plane = Arc::new(
            VectorPlane::new(
                Arc::clone(checkout),
                Producer::from_fingerprint(&fingerprint),
                config.max_files,
            )
            .reusing_old_index(old)
            .holding_notes(Arc::clone(&self.hold_notes))
            .leaving_out(Arc::clone(&self.read_deny)),
        );
        *slot = Some(Configured {
            revision,
            plane: Arc::clone(&plane),
        });
        self.memory_epoch
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        self.filled
            .store(false, std::sync::atomic::Ordering::Release);
        Ok(Some(plane))
    }
}

/// Fill implementations that exercise stored coverage without loading a model.
#[cfg(any(test, feature = "test-support"))]
impl Meaning {
    fn fill_constant_vectors_for_test(
        &self,
        checkout: &Arc<Checkout>,
        config: &SemanticBackendConfig,
        revision: u64,
        dimensions: usize,
    ) -> Round {
        let plane = match self.plane_for(checkout, config, revision, || {
            Ok(
                crate::semantic_index::SemanticIndexFingerprint::for_config_dimension(
                    config, dimensions,
                ),
            )
        }) {
            Ok(Some(plane)) => plane,
            Ok(None) => return Round::More,
            Err(error) => return Round::Failed(FillFailure::Failed(error)),
        };
        match plane.fill_rounds(
            &mut |texts| {
                Ok(texts
                    .iter()
                    .map(|_| {
                        let mut row = vec![0.0; dimensions];
                        row[0] = 1.0;
                        row
                    })
                    .collect())
            },
            FillBudget {
                max_batch: 64,
                files_per_round: FILES_PER_ROUND,
            },
            1,
            &mut |_| {},
        ) {
            Ok(report) if report.error.is_none() && report.files_left == 0 => Round::Done,
            Ok(report) if report.error.is_none() => Round::More,
            Ok(report) => Round::Failed(FillFailure::Failed(format!("{report:?}"))),
            Err(error) => Round::from_write_error(error),
        }
    }

    /// A fill for a checkout with no files meaning search applies to: the
    /// plane is made for `dimensions` and nothing is embedded.
    #[cfg(any(test, feature = "test-support"))]
    fn fill_without_model_for_test(
        &self,
        checkout: &Arc<Checkout>,
        config: &SemanticBackendConfig,
        revision: u64,
        dimensions: usize,
    ) -> Round {
        let plane = match self.plane_for(checkout, config, revision, || {
            Ok(
                crate::semantic_index::SemanticIndexFingerprint::for_config_dimension(
                    config, dimensions,
                ),
            )
        }) {
            Ok(Some(plane)) => plane,
            Ok(None) => return Round::More,
            Err(error) => return Round::Failed(FillFailure::Failed(error)),
        };
        let budget = FillBudget {
            max_batch: 64,
            files_per_round: FILES_PER_ROUND,
        };
        match plane.fill_rounds(
            &mut |_| Err("this test fills with no model".to_string()),
            budget,
            1,
            &mut |_| {},
        ) {
            Ok(report) if report.error.is_none() && report.files_left == 0 => Round::Done,
            Ok(report) => Round::Failed(FillFailure::Failed(format!("{report:?}"))),
            Err(error) => Round::from_write_error(error),
        }
    }
}

#[cfg(any(test, feature = "test-support"))]
fn model_free_planes_for_test() -> &'static Mutex<std::collections::HashMap<PathBuf, usize>> {
    static PLANES: std::sync::OnceLock<Mutex<std::collections::HashMap<PathBuf, usize>>> =
        std::sync::OnceLock::new();
    PLANES.get_or_init(Default::default)
}

#[cfg(any(test, feature = "test-support"))]
fn constant_vectors_for_test() -> &'static Mutex<std::collections::HashMap<PathBuf, usize>> {
    static PLANES: std::sync::OnceLock<Mutex<std::collections::HashMap<PathBuf, usize>>> =
        std::sync::OnceLock::new();
    PLANES.get_or_init(Default::default)
}

/// Embed constant, correctly sized rows without model or network work, while
/// still exercising meaning search's fill, publication and follow-up jobs.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn fill_with_constant_vectors_for_test(root: &Path, dimensions: usize) -> impl Drop {
    struct Release(PathBuf);
    impl Drop for Release {
        fn drop(&mut self) {
            lock(constant_vectors_for_test()).remove(&self.0);
        }
    }
    lock(constant_vectors_for_test()).insert(root.to_path_buf(), dimensions);
    Release(root.to_path_buf())
}

#[cfg(any(test, feature = "test-support"))]
fn model_free_dimensions_for_test(root: &Path) -> Option<usize> {
    lock(model_free_planes_for_test()).get(root).copied()
}

/// Makes fills under `root` make their plane for `dimensions` without
/// loading the model, until the returned guard drops: for a test whose
/// embedding backend serves one session only, which its query must have.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn fill_without_model_for_test(root: &Path, dimensions: usize) -> impl Drop {
    struct Release(PathBuf);
    impl Drop for Release {
        fn drop(&mut self) {
            lock(model_free_planes_for_test()).remove(&self.0);
        }
    }
    lock(model_free_planes_for_test()).insert(root.to_path_buf(), dimensions);
    Release(root.to_path_buf())
}

#[cfg(any(test, feature = "test-support"))]
#[derive(Default)]
struct ModelLoadState {
    loads: usize,
    done_rounds: usize,
    released: bool,
}

#[cfg(any(test, feature = "test-support"))]
#[derive(Default)]
struct ModelLoadGate {
    state: Mutex<ModelLoadState>,
    changed: std::sync::Condvar,
}

#[cfg(any(test, feature = "test-support"))]
fn model_load_gates_for_test(
) -> &'static Mutex<std::collections::HashMap<PathBuf, Arc<ModelLoadGate>>> {
    static GATES: std::sync::LazyLock<
        Mutex<std::collections::HashMap<PathBuf, Arc<ModelLoadGate>>>,
    > = std::sync::LazyLock::new(Mutex::default);
    &GATES
}

#[cfg(any(test, feature = "test-support"))]
fn model_load_gate_for_test(root: &Path) -> Option<Arc<ModelLoadGate>> {
    lock(model_load_gates_for_test()).get(root).cloned()
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub struct ModelLoadHold {
    root: PathBuf,
    gate: Arc<ModelLoadGate>,
}

#[cfg(any(test, feature = "test-support"))]
impl ModelLoadHold {
    fn wait_for(&self, what: &str, ready: impl Fn(&ModelLoadState) -> bool) -> usize {
        let (state, _) = self
            .gate
            .changed
            .wait_timeout_while(
                lock(&self.gate.state),
                std::time::Duration::from_secs(30),
                |state| !ready(state),
            )
            .unwrap();
        assert!(ready(&state), "timed out waiting for {what}");
        state.loads
    }

    #[doc(hidden)]
    pub fn wait_for_load(&self) {
        self.wait_for("the model load", |state| state.loads > 0);
    }

    #[doc(hidden)]
    pub fn loads_after_done_rounds(&self, count: usize) -> usize {
        self.wait_for("the fill rounds to finish", |state| {
            state.done_rounds >= count
        })
    }

    #[doc(hidden)]
    pub fn release(&self) {
        lock(&self.gate.state).released = true;
        self.gate.changed.notify_all();
    }
}

#[cfg(any(test, feature = "test-support"))]
impl Drop for ModelLoadHold {
    fn drop(&mut self) {
        lock(model_load_gates_for_test()).remove(&self.root);
        self.release();
    }
}

/// Holds model loads under `root` until released or dropped. Explicitly
/// releasing the guard leaves counting enabled until the guard drops.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn hold_model_loads_for_test(root: &Path) -> ModelLoadHold {
    let gate = Arc::new(ModelLoadGate::default());
    assert!(lock(model_load_gates_for_test())
        .insert(root.to_path_buf(), Arc::clone(&gate))
        .is_none());
    ModelLoadHold {
        root: root.to_path_buf(),
        gate,
    }
}

/// Holds a fill inside an ONNX Runtime section where it would create its
/// embedding session, so an exit test can see whether a CLI command that is
/// ending waits for that session creation. Set
/// `AFT_TEST_HOLD_FILL_MODEL_CREATION` to a folder: the fill writes `entered`
/// there once it is inside the section, waits until `release` exists, and
/// writes `left` just before it leaves the section. A process that ends
/// without waiting for the section never writes `left`. The hold does not
/// load ONNX Runtime, so the test needs no runtime installed; the model load
/// that follows it then runs as usual.
#[cfg(feature = "test-hooks")]
fn hold_model_creation_for_exit_test() {
    let Some(dir) = std::env::var_os("AFT_TEST_HOLD_FILL_MODEL_CREATION").map(PathBuf::from) else {
        return;
    };
    // The timeout test can park the fill before it opens any ORT section.
    let block_entry = dir.join("block-entry");
    if block_entry.exists() {
        std::fs::write(dir.join("before-entry"), b"").expect("signal model creation is blocked");
        while block_entry.exists() {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
    // Once the process is exiting no new section opens, as for a real load.
    let Some(_section) = crate::ort_lifecycle::enter() else {
        return;
    };
    let _ = std::fs::write(dir.join("entered"), b"");
    while !dir.join("release").exists() {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let _ = std::fs::write(dir.join("left"), b"");
}

#[cfg(test)]
#[test]
fn memory_figure_read_only_failure_changes_invalidate_the_meaning_version() {
    let meaning = Meaning::default();
    let initial = meaning.memory(&mut aft_store::heap::Seen::new()).unwrap();
    let epoch = meaning.memory_epoch();
    let failure = Some(FillFailure::Failed(
        "the vector generation could not be read".into(),
    ));
    meaning.set_read_only_failure(failure.clone());
    assert!(meaning.memory_epoch() > epoch);
    assert!(meaning.memory(&mut aft_store::heap::Seen::new()).unwrap() > initial);
    let epoch = meaning.memory_epoch();
    meaning.set_read_only_failure(failure);
    assert_eq!(
        meaning.memory_epoch(),
        epoch,
        "identical failures retain their allocation"
    );
    meaning.set_read_only_failure(None);
    assert!(meaning.memory_epoch() > epoch);
    assert_eq!(
        meaning.memory(&mut aft_store::heap::Seen::new()).unwrap(),
        initial
    );
}

/// Errors the next model load under a root fails with, for tests of how a
/// failed fill is reported (a missing ONNX Runtime cannot be staged on
/// every machine).
#[cfg(any(test, feature = "test-support"))]
fn model_failures_for_test() -> &'static Mutex<std::collections::HashMap<PathBuf, String>> {
    static FAILURES: std::sync::OnceLock<Mutex<std::collections::HashMap<PathBuf, String>>> =
        std::sync::OnceLock::new();
    FAILURES.get_or_init(Default::default)
}

#[cfg(any(test, feature = "test-support"))]
fn model_failure_for_test(root: &Path) -> Option<String> {
    lock(model_failures_for_test()).get(root).cloned()
}

/// Makes every model load of a fill under `root` fail with `error`, until
/// the returned guard drops.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn fail_model_loads_for_test(root: &Path, error: &str) -> impl Drop {
    struct Release(PathBuf);
    impl Drop for Release {
        fn drop(&mut self) {
            lock(model_failures_for_test()).remove(&self.0);
        }
    }
    lock(model_failures_for_test()).insert(root.to_path_buf(), error.to_string());
    Release(root.to_path_buf())
}

/// Whether `coverage` leaves files waiting for vectors that a fill would
/// embed.
#[must_use]
#[doc(hidden)]
pub fn waiting(coverage: &Coverage) -> bool {
    !coverage.pending.is_empty()
}

#[cfg(all(any(test, feature = "test-support"), target_os = "linux"))]
#[doc(hidden)]
pub use main_parity_vectors::use_constant_vectors;

#[cfg(all(any(test, feature = "test-support"), target_os = "linux"))]
#[path = "main_parity_vectors.rs"]
mod main_parity_vectors;
