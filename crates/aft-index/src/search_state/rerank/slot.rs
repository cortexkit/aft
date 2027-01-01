//! The reranker backend of one context, built off the search path.
//!
//! Building a backend can need I/O: loading a model, reading a score pack,
//! asking a server which model it serves. None of that may happen while a
//! search waits. So each context owns a [`BackendSlot`]. Whenever the inputs
//! that decide the backend change, the slot starts a build off the search
//! path. Faults go to a shared timed retry queue. A generation prevents an
//! obsolete build from publishing after an input change or an unbind. A search
//! only reads the slot: while nothing
//! is installed (a build is running, failed, or reranking is off) it is not
//! reranked, and nothing is committed for its list.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use super::{RerankSettings, SelectedBackend, FIXTURE_PACK_ENV, RECORD_PACK_ENV};
use crate::config::{Config, RerankBackendKind, SearchConfig, SemanticBackendConfig};
use crate::ort_install::managed::{late_onnx_runtime_for_backend, WAITING_FOR_RUNTIME};
use crate::semantic_index::LateOnnxRuntime;

mod retry;

/// Quick attempts for one set of inputs before switching to search-driven probes.
#[doc(hidden)]
pub const MAX_BUILD_ATTEMPTS: u32 = 6;
/// Wait before the second attempt; each later wait doubles, up to
/// `MAX_BUILD_BACKOFF`.
pub(crate) const BUILD_BACKOFF: Duration = Duration::from_secs(2);
pub(crate) const MAX_BUILD_BACKOFF: Duration = Duration::from_secs(60);
const RECHECK_INTERVAL: Duration = Duration::from_secs(5 * 60);
static NEXT_SLOT_ID: AtomicU64 = AtomicU64::new(0);

/// Everything that decides which backend a context uses.
#[derive(Debug, Clone, PartialEq, Eq)]
#[doc(hidden)]
pub struct BuildInputs {
    #[doc(hidden)]
    pub search: SearchConfig,
    /// The embedding connection settings; the Synapse reranker reuses them.
    #[doc(hidden)]
    pub semantic: SemanticBackendConfig,
    /// True when the process serves requests for the SubC daemon (the shared
    /// multi-project host); the Synapse reranker is reachable only then.
    pub(crate) under_subc: bool,
    #[doc(hidden)]
    pub cache_unavailable: bool,
    pub(crate) cache_lease: Option<Arc<aft_db::root_cache::CacheLease>>,
    pub(crate) cache_epoch: u64,
    pub(crate) ort_install_storage: Option<OrtInstallStorage>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OrtInstallStorage(Option<PathBuf>);

impl BuildInputs {
    #[doc(hidden)]
    pub fn from_config(config: &Config, under_subc: bool) -> Self {
        // Only ONNX reads the local model cache; remote builds need no lease.
        let backend = config
            .search
            .rerank
            .as_ref()
            .and_then(|rerank| rerank.backend);
        let cache_lease = if backend == Some(RerankBackendKind::Onnx) {
            config.cache_lease.clone()
        } else {
            None
        };
        Self {
            search: config.search.clone(),
            semantic: config.semantic.clone(),
            under_subc,
            cache_unavailable: aft_db::root_cache::cache_unavailable(config).is_some(),
            cache_lease,
            cache_epoch: config.cache_epoch,
            ort_install_storage: (under_subc
                && config.indexes.semantic
                && backend == Some(RerankBackendKind::Onnx))
            .then(|| OrtInstallStorage(config.storage_dir.clone())),
        }
    }

    /// Whether these inputs select no backend at all.
    fn reranking_off(&self) -> bool {
        self.cache_unavailable
            || (RerankSettings::resolve(&self.search).backend == RerankBackendKind::Off
                && crate::environment::non_empty_os_var(FIXTURE_PACK_ENV).is_none())
    }
}

/// Builds a backend. `Ok(None)` means reranking is off for these inputs.
/// Runs off the search path and may block and do I/O.
pub(crate) type Constructor =
    Arc<dyn Fn(&BuildInputs) -> Result<Option<SelectedBackend>, String> + Send + Sync>;
type Builder =
    Arc<dyn Fn(&BuildInputs) -> Result<Option<SelectedBackend>, BuildFailure> + Send + Sync>;

enum BuildFailure {
    Absent(String),
    Fault(String),
    RuntimePending,
}

impl BuildFailure {
    fn reason(self) -> String {
        match self {
            Self::Absent(reason) | Self::Fault(reason) => reason,
            Self::RuntimePending => WAITING_FOR_RUNTIME.to_owned(),
        }
    }
}

/// What a search finds in the slot.
#[derive(Clone)]
#[doc(hidden)]
pub enum Installed {
    /// Reranking is off: no rerank and no note.
    Off,
    /// No backend yet (a build is running, or the last build failed): the
    /// search keeps fused order, shows this reason, and commits no order or
    /// skip for its list.
    NotReady(String),
    Ready(SelectedBackend),
}

struct SlotState {
    generation: u64,
    suspended: bool,
    inputs: Option<BuildInputs>,
    installed: Installed,
    retry_at: Option<Instant>,
    absence_reported: bool,
}

/// A context's reranker backend, rebuilt in the background when its inputs
/// change.
#[doc(hidden)]
pub struct BackendSlot {
    id: u64,
    state: Arc<Mutex<SlotState>>,
    constructor: Mutex<Builder>,
    backoff: Mutex<Duration>,
    recheck_interval: Duration,
}

impl Default for BackendSlot {
    fn default() -> Self {
        Self::new(Arc::new(build), RECHECK_INTERVAL)
    }
}

impl BackendSlot {
    #[doc(hidden)]
    pub fn with_constructor(constructor: Constructor) -> Self {
        Self::new(
            Arc::new(move |inputs| constructor(inputs).map_err(BuildFailure::Fault)),
            RECHECK_INTERVAL,
        )
    }

    fn new(constructor: Builder, recheck_interval: Duration) -> Self {
        Self {
            id: NEXT_SLOT_ID.fetch_add(1, Ordering::Relaxed),
            state: Arc::new(Mutex::new(SlotState {
                generation: 0,
                suspended: false,
                inputs: None,
                installed: Installed::Off,
                retry_at: None,
                absence_reported: false,
            })),
            constructor: Mutex::new(constructor),
            backoff: Mutex::new(BUILD_BACKOFF),
            recheck_interval,
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn set_constructor_for_test(&self, constructor: Constructor, backoff: Duration) {
        *lock(&self.constructor) =
            Arc::new(move |inputs| constructor(inputs).map_err(BuildFailure::Fault));
        *lock(&self.backoff) = backoff;
    }

    /// Start building for `inputs` unless they are the inputs already built or
    /// being built. Returns at once: the build runs on its own thread. The one
    /// exception is the benchmark fixture pack, which is loaded before this
    /// returns so the first benchmark search already has it.
    #[doc(hidden)]
    pub fn reconcile(&self, inputs: BuildInputs) {
        self.update(inputs, false);
    }

    /// Cancel due and sleeping retries without waiting for any running build.
    #[doc(hidden)]
    pub fn suspend(&self) {
        let mut state = lock(&self.state);
        state.suspended = true;
        state.generation += 1;
        retry::remove(self.id);
        if matches!(state.installed, Installed::NotReady(_)) {
            // Rebind must retry even when the configuration did not change.
            state.inputs = None;
            state.retry_at = None;
            state.absence_reported = false;
        }
    }

    /// Permit a new attempt on rebind.
    #[doc(hidden)]
    pub fn resume(&self) -> bool {
        std::mem::take(&mut lock(&self.state).suspended)
    }

    fn update(&self, inputs: BuildInputs, requested: bool) -> Installed {
        let mut state = lock(&self.state);
        if state.suspended {
            return state.installed.clone();
        }
        let changed = state.inputs.as_ref() != Some(&inputs);
        let stale_pin = matches!(&state.installed, Installed::Ready(backend) if backend.backend.needs_rebuild());
        let slow_probe = state
            .retry_at
            .is_some_and(|retry_at| Instant::now() >= retry_at);
        if !(changed || requested && (slow_probe || stale_pin)) {
            return state.installed.clone();
        }
        let slow_probe = !changed && slow_probe;
        state.generation += 1;
        let generation = state.generation;
        retry::remove(self.id);
        state.retry_at = None;
        if !slow_probe {
            state.absence_reported = false;
        }
        if inputs.reranking_off() {
            state.inputs = Some(inputs);
            state.installed = Installed::Off;
            return Installed::Off;
        }
        state.inputs = Some(inputs.clone());
        if !slow_probe {
            state.installed = Installed::NotReady("backend not ready".to_string());
        }
        let not_ready = state.installed.clone();
        drop(state);

        let constructor = lock(&self.constructor).clone();
        let backoff = *lock(&self.backoff);
        let recheck_interval = self.recheck_interval;
        let attempts = if slow_probe { 1 } else { MAX_BUILD_ATTEMPTS };
        let attempt = Attempt {
            id: self.id,
            state: Arc::downgrade(&self.state),
            generation,
            inputs,
            constructor,
            backoff,
            recheck_interval,
            attempts,
            number: 1,
        };
        if crate::environment::non_empty_os_var(FIXTURE_PACK_ENV).is_some() {
            attempt.run();
            let state = lock(&self.state);
            return if state.generation == generation {
                state.installed.clone()
            } else {
                not_ready
            };
        }
        let spawned = std::thread::Builder::new()
            .name("aft-rerank-build".to_string())
            .spawn(move || attempt.run());
        if let Err(error) = spawned {
            let mut state = lock(&self.state);
            if state.generation == generation {
                state.installed =
                    Installed::NotReady(format!("backend build not started: {error}"));
                state.retry_at = Some(Instant::now() + recheck_interval);
                return state.installed.clone();
            }
        }
        not_ready
    }

    /// The installed backend for `inputs`, without I/O and without waiting.
    /// If the slot has not built or started building for these inputs, this
    /// starts a build and returns `NotReady` until it finishes.
    #[doc(hidden)]
    pub fn read(&self, inputs: BuildInputs) -> Installed {
        self.update(inputs, true)
    }
}

impl Drop for BackendSlot {
    fn drop(&mut self) {
        self.suspend();
    }
}

struct Attempt {
    id: u64,
    state: Weak<Mutex<SlotState>>,
    generation: u64,
    inputs: BuildInputs,
    constructor: Builder,
    backoff: Duration,
    recheck_interval: Duration,
    attempts: u32,
    number: u32,
}

impl Attempt {
    fn run(mut self) {
        if self
            .state
            .upgrade()
            .is_none_or(|state| lock(&state).generation != self.generation)
        {
            return;
        }
        let built = (self.constructor)(&self.inputs);
        let Some(state) = self.state.upgrade() else {
            return;
        };
        let mut current = lock(&state);
        if current.generation != self.generation {
            // The inputs changed while this build ran; a newer build owns the
            // slot.
            return;
        }
        match built {
            Ok(None) => {
                current.installed = Installed::Off;
            }
            Ok(Some(backend)) => {
                current.installed = Installed::Ready(backend);
            }
            Err(BuildFailure::RuntimePending) => {
                current.installed = Installed::NotReady(WAITING_FOR_RUNTIME.to_owned());
                current.retry_at = Some(Instant::now() + BUILD_BACKOFF);
            }
            Err(BuildFailure::Absent(reason)) => {
                if !current.absence_reported {
                    crate::slog_info!("rerank backend unavailable: {reason}");
                    current.absence_reported = true;
                }
                current.installed = Installed::NotReady(reason);
                current.retry_at = Some(Instant::now() + self.recheck_interval);
            }
            Err(BuildFailure::Fault(reason)) => {
                let attempt = self.number;
                let attempts = self.attempts;
                crate::slog_warn!(
                    "rerank backend build failed (attempt {attempt}/{attempts}): {reason}"
                );
                current.installed = Installed::NotReady(reason);
                current.absence_reported = false;
                let recheck_interval = self.recheck_interval;
                if attempt == attempts {
                    current.retry_at = Some(Instant::now() + recheck_interval);
                    return;
                }
                let at = Instant::now() + self.backoff;
                self.number += 1;
                self.backoff = (self.backoff * 2).min(MAX_BUILD_BACKOFF);
                // Invalidation takes the same slot lock before clearing its
                // timer, so an obsolete attempt cannot requeue after unbind.
                if !retry::schedule(at, self) {
                    current.retry_at = Some(Instant::now() + recheck_interval);
                }
            }
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod ort_install_tests {
    use super::*;
    use crate::config::{RerankConfig, SemanticBackend};

    #[test]
    fn onnx_reranking_can_provision_the_runtime_with_synapse_embeddings() {
        let storage = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.storage_dir = Some(storage.path().to_owned());
        config.indexes.semantic = true;
        config.semantic.backend = SemanticBackend::Synapse;
        assert!(BuildInputs::from_config(&config, true)
            .ort_install_storage
            .is_none());
        config.search.rerank = Some(RerankConfig {
            backend: Some(RerankBackendKind::Onnx),
            ..Default::default()
        });
        assert_eq!(
            BuildInputs::from_config(&config, true)
                .ort_install_storage
                .as_ref()
                .and_then(|storage| storage.0.as_deref()),
            Some(storage.path())
        );
        assert!(BuildInputs::from_config(&config, false)
            .ort_install_storage
            .is_none());
        config.indexes.semantic = false;
        assert!(BuildInputs::from_config(&config, true)
            .ort_install_storage
            .is_none());
    }
}

/// The production constructor. Runs on the slot's build thread.
#[doc(hidden)]
pub fn build_backend(inputs: &BuildInputs) -> Result<Option<SelectedBackend>, String> {
    build(inputs).map_err(BuildFailure::reason)
}

fn build(inputs: &BuildInputs) -> Result<Option<SelectedBackend>, BuildFailure> {
    if inputs.cache_unavailable {
        return Err(BuildFailure::Fault(
            aft_db::root_cache::CACHE_DIR_UNAVAILABLE.into(),
        ));
    }
    if let Some(path) = crate::environment::non_empty_os_var(FIXTURE_PACK_ENV) {
        return super::fixture::shared_fixture_backend(std::path::Path::new(&path))
            .map(|backend| {
                Some(SelectedBackend {
                    backend,
                    fail_closed: true,
                })
            })
            .map_err(BuildFailure::Fault);
    }
    let settings = RerankSettings::resolve(&inputs.search);
    match settings.backend {
        RerankBackendKind::Off => Ok(None),
        RerankBackendKind::Onnx => {
            let backend = super::onnx::shared_onnx_reranker_in(
                settings.model.as_deref(),
                inputs.semantic.local_cache_dir.clone(),
                inputs.cache_lease.as_ref().map(Arc::downgrade),
            )
            .map_err(BuildFailure::Fault)?;
            // Download and load now, so the backend is installed only once it
            // can score.
            if let Err(error) = backend.ensure_loaded() {
                let Some(storage) = inputs
                    .ort_install_storage
                    .as_ref()
                    .filter(|_| super::onnx::missing_runtime(&error))
                else {
                    return Err(BuildFailure::Fault(error));
                };
                let storage = aft_base::storage_path::storage_dir(storage.0.as_deref());
                match late_onnx_runtime_for_backend(&storage, true) {
                    LateOnnxRuntime::Absent => return Err(BuildFailure::Fault(error)),
                    LateOnnxRuntime::Downloading => return Err(BuildFailure::RuntimePending),
                    LateOnnxRuntime::Published(_) => {
                        backend.retry_missing_runtime();
                        backend.ensure_loaded().map_err(BuildFailure::Fault)?;
                    }
                }
            }
            let backend: Arc<dyn super::RerankBackend> = backend;
            let backend = match crate::environment::non_empty_os_var(RECORD_PACK_ENV) {
                Some(path) => super::fixture::recording(backend, path.into()),
                None => backend,
            };
            Ok(Some(SelectedBackend {
                backend,
                fail_closed: false,
            }))
        }
        RerankBackendKind::Remote => build_remote(inputs).map_err(BuildFailure::Fault),
        RerankBackendKind::Synapse => build_synapse(inputs),
    }
}

/// Build the HTTP backend from resolved user configuration; no network request
/// is needed until scoring. Invalid or incomplete configuration leaves NotReady.
fn build_remote(inputs: &BuildInputs) -> Result<Option<SelectedBackend>, String> {
    let config = inputs
        .search
        .rerank
        .as_ref()
        .ok_or("remote rerank configuration is missing")?;
    let endpoint = config
        .endpoint
        .as_deref()
        .ok_or("remote rerank endpoint is required")?;
    let model = config
        .model
        .as_ref()
        .filter(|model| !model.trim().is_empty())
        .ok_or("remote rerank model is required")?;
    let backend = super::remote::RemoteReranker::new(
        endpoint,
        model.clone(),
        config
            .api_key
            .as_ref()
            .and_then(aft_base::config::ApiKeyReference::environment_variable)
            .map(str::to_owned),
        config
            .api_key
            .as_ref()
            .and_then(aft_base::config::ApiKeyReference::vault),
        None,
    )
    .map_err(|error| error.skip_reason())?;
    Ok(Some(SelectedBackend {
        backend: Arc::new(backend),
        fail_closed: false,
    }))
}

/// Discover the served model fingerprint on the build thread and keep it fixed
/// for the backend's lifetime, so paging never mixes orders from different models.
/// Failed discovery leaves NotReady rather than installing an unverified model.
fn build_synapse(inputs: &BuildInputs) -> Result<Option<SelectedBackend>, BuildFailure> {
    use super::synapse::DiscoveryError;
    let config = inputs
        .search
        .rerank
        .as_ref()
        .ok_or_else(|| BuildFailure::Fault("synapse rerank configuration is missing".into()))?;
    let model = config.model.clone().unwrap_or_default();
    let timeout = RerankSettings::resolve(&inputs.search)
        .timeout
        .min(Duration::from_secs(5));
    // Discover the model fingerprint before installation and keep interactive
    // admission waits short instead of queuing behind bulk inference.
    let required_fingerprint = None;
    let max_queue_ms = 100;
    let backend = super::synapse::SynapseReranker::discover(
        &inputs.semantic,
        model,
        required_fingerprint,
        max_queue_ms,
        inputs.under_subc,
        std::time::Instant::now() + timeout,
    )
    .map_err(|error| match error {
        DiscoveryError::Absent(reason) => BuildFailure::Absent(reason),
        DiscoveryError::Fault(error) => BuildFailure::Fault(error.skip_reason()),
    })?;
    Ok(Some(SelectedBackend {
        backend: Arc::new(backend),
        fail_closed: false,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::RerankConfig;
    use crate::synapse_embed::route_fixture::{Computer, Daemon, Reply};
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;

    fn enabled_inputs() -> BuildInputs {
        let mut config = Config::default();
        config.search.rerank = Some(RerankConfig {
            backend: Some(RerankBackendKind::Synapse),
            ..RerankConfig::default()
        });
        BuildInputs::from_config(&config, true)
    }

    fn wait_for(mut condition: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !condition() {
            assert!(
                Instant::now() < deadline,
                "backend did not reach expected state"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn suspending_or_dropping_a_slot_removes_its_timer() {
        let slot = BackendSlot::with_constructor(Arc::new(|_| Err("unavailable".into())));
        *lock(&slot.backoff) = Duration::from_secs(600);
        let id = slot.id;
        let inputs = enabled_inputs();
        slot.reconcile(inputs.clone());
        wait_for(|| retry::contains(id));
        slot.suspend();
        assert!(!retry::contains(id));
        assert!(slot.resume());
        slot.reconcile(inputs);
        wait_for(|| retry::contains(id));
        drop(slot);
        assert!(!retry::contains(id));
    }

    #[test]
    fn unbind_while_a_due_retry_is_running_does_not_strand_the_rebound_slot() {
        let (entered, due) = mpsc::channel();
        let (release, proceed) = mpsc::channel();
        let proceed = Mutex::new(proceed);
        let calls = AtomicUsize::new(0);
        let inputs = enabled_inputs();
        let slot = BackendSlot::with_constructor(Arc::new(move |_| {
            match calls.fetch_add(1, Ordering::SeqCst) {
                0 => Err("unavailable".into()),
                1 => {
                    entered.send(()).unwrap();
                    lock(&proceed).recv_timeout(Duration::from_secs(5)).unwrap();
                    Err("obsolete failure".into())
                }
                2 => Ok(None),
                n => panic!("unexpected attempt {n}"),
            }
        }));
        *lock(&slot.backoff) = Duration::ZERO;
        slot.reconcile(inputs.clone());
        due.recv_timeout(Duration::from_secs(5)).unwrap();
        slot.suspend();
        assert!(!retry::contains(slot.id));
        slot.reconcile(inputs.clone());
        assert!(lock(&slot.state).inputs.is_none());
        assert!(slot.resume());
        slot.reconcile(inputs);
        wait_for(|| matches!(lock(&slot.state).installed, Installed::Off));
        release.send(()).unwrap();
    }

    #[test]
    fn synapse_slot_finds_a_late_download_and_repins_after_refusals() {
        let revision = Arc::new(AtomicUsize::new(0));
        let model_checks = Arc::new(AtomicUsize::new(0));
        let replies = Arc::new({
            let revision = revision.clone();
            let model_checks = model_checks.clone();
            move |request: &serde_json::Value| {
                let revision = revision.load(Ordering::SeqCst);
                let pin = format!("pin-{revision}");
                match request["method"].as_str()? {
                    "models.list" => {
                        model_checks.fetch_add(1, Ordering::SeqCst);
                        let model = json!({"model_id":"ranking", "default_for_task":"rerank", "fingerprints":[pin]});
                        let models = if revision == 0 { vec![] } else { vec![model] };
                        Some(Reply::Response(json!({"result":{"models":models}})))
                    }
                    "rerank.score" if request["params"]["required_fingerprint"] == pin => Some(
                        Reply::Response(json!({"result":{"fingerprint":pin,"scores":[2.0]}})),
                    ),
                    "rerank.score" if revision == 2 => Some(Reply::Error(json!({
                        "code":"substitution_rejected", "message":"required fingerprint cannot be substituted"
                    }))),
                    "rerank.score" => Some(Reply::Response(
                        json!({"result":{"error":{"code":"model_not_installed"}}}),
                    )),
                    method => panic!("unexpected method {method}"),
                }
            }
        });
        let daemon = Daemon::with_computer(Arc::new(Mutex::new(Computer {
            replies: Some(replies),
            ..Computer::without_models(None)
        })));
        let mut config = Config::default();
        config.semantic = super::super::synapse::synapse_fixture::config(daemon.path.clone());
        config.search.rerank = Some(RerankConfig {
            backend: Some(RerankBackendKind::Synapse),
            ..RerankConfig::default()
        });
        let inputs = BuildInputs::from_config(&config, true);
        let slot = BackendSlot::new(Arc::new(build), Duration::from_millis(25));
        assert!(matches!(slot.read(inputs.clone()), Installed::NotReady(_)));
        wait_for(&mut || {
            lock(&slot.state)
                .retry_at
                .is_some_and(|at| Instant::now() >= at)
        });
        assert_eq!(model_checks.load(Ordering::SeqCst), 1);
        assert!(
            matches!(lock(&slot.state).installed, Installed::NotReady(ref reason) if reason == super::super::synapse::MODEL_REQUIRED)
        );

        for new_revision in 1..=3 {
            let previous = lock(&slot.state).installed.clone();
            revision.store(new_revision, Ordering::SeqCst);
            slot.reconcile(inputs.clone());
            assert_eq!(model_checks.load(Ordering::SeqCst), new_revision);
            if let Installed::Ready(old) = previous {
                assert!(old
                    .backend
                    .score(
                        "q",
                        &[super::super::RerankDoc { text: "doc" }],
                        Instant::now() + Duration::from_secs(2)
                    )
                    .is_err());
                assert_eq!(
                    old.backend.fingerprint().revision,
                    format!("pin-{}", new_revision - 1)
                );
                assert_eq!(
                    model_checks.load(Ordering::SeqCst),
                    new_revision,
                    "scoring must not wait on rediscovery"
                );
            }
            assert!(matches!(slot.read(inputs.clone()), Installed::NotReady(_)));
            wait_for(
                &mut || matches!(slot.read(inputs.clone()), Installed::Ready(ref backend) if backend.backend.fingerprint().revision == format!("pin-{new_revision}")),
            );
        }
        assert_eq!(model_checks.load(Ordering::SeqCst), 4);
        drop(slot);
        daemon.finish();
    }
}
