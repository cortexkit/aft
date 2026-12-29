//! Local ONNX embedding backend (all-MiniLM-L6-v2) driven directly through
//! `ort`.
//!
//! Replaces the `fastembed` crate. We own the ORT session so we can cap
//! intra-op threads — `fastembed` hardcoded `with_intra_threads(all cores)`,
//! which pegged every core during indexing. Builds cap to half of the process's
//! available parallelism, the container CPU quota when present, and eight
//! threads overall. The half-core policy measured 1.7x faster with 3.5x less
//! CPU than oversubscribing all cores; the quota cap prevents ORT from creating
//! host-sized pools inside CPU-constrained containers.
//! Queries use one native thread and inline single-text tokenization, avoiding
//! indexing-sized thread-pool wakeups and queues for sporadic searches.
//!
//! The pipeline reproduces fastembed's MiniLM path byte-for-byte (verified:
//! cosine 1.000000 vs fastembed across code + prose), so existing semantic
//! indexes remain valid with no re-embed:
//!   - tokenizer.json, truncation forced to max_length=512 (the Qdrant
//!     tokenizer ships an embedded max_length=128 that fastembed overrides),
//!     add_special_tokens=true
//!   - ONNX inputs input_ids / attention_mask / token_type_ids (i64)
//!     → output last_hidden_state [batch, seq, dim]
//!   - mean pool: sum(mask · tok, over seq) / max(sum(mask), 1)
//!   - L2 normalize: v / (||v|| + 1e-12)

use std::mem::ManuallyDrop;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use aft_base::give_way::{indexing_requested, lower_indexing_thread};
use ort::environment::ThreadManager;
use ort::session::builder::GraphOptimizationLevel;
use ort::session::RunOptions;
use ort::session::Session;
use ort::value::Tensor;
use tokenizers::Tokenizer;

use crate::search_state::rerank::onnx::{
    pinned_snapshot_dir, verify_pinned_files, AllowedModel, PinnedFile,
};
use crate::semantic_index::{format_embedding_init_error, pre_validate_onnx_runtime};
use crate::slog_info;

/// The all-MiniLM-L6-v2 files, from the Hugging Face repo fastembed used, kept
/// in the same on-disk cache layout so already-downloaded models are picked up
/// offline. Pinned to one commit with each file's sha256, as the rerankers are,
/// so a moved `main` branch can never change the model behind persisted
/// vectors. Only a snapshot whose files all match is loaded.
///
/// The commit is the one fastembed caches hold, not the repo's current `main`.
/// Later commits on `main` changed `tokenizer.json` (truncation 256 and
/// batch-longest padding instead of truncation 128 and fixed 128-token
/// padding; `model.onnx` is unchanged). AFT keeps the tokenizer's padding, so
/// moving to them would change the vectors existing indexes were built with;
/// that needs a reindex decision first.
///
/// The model hash is the Hugging Face API's LFS sha256 at the commit
/// (`/api/models/<repo>/revision/<commit>?blobs=true`); both hashes were
/// cross-checked against downloads at the commit and against a fastembed
/// cache.
pub(crate) const MINILM: AllowedModel = AllowedModel {
    name: "all-MiniLM-L6-v2",
    repo: "Qdrant/all-MiniLM-L6-v2-onnx",
    commit: "5f1b8cd78bc4fb444dd171e59b18f3a3af89a079",
    model_file: PinnedFile {
        path: "model.onnx",
        sha256: "bbd7b466f6d58e646fdc2bd5fd67b2f5e93c0b687011bd4548c420f7bd46f0c5",
    },
    extra_files: &[],
    tokenizer_file: PinnedFile {
        path: "tokenizer.json",
        sha256: "da0e79933b9ed51798a3ae27893d3c5fa4a201126cef75586296df9b4d2c62a0",
    },
};
/// fastembed forces truncation to min(512, model_max_length=512). Existing
/// indexes were built at 512, so we MUST match it — the tokenizer.json itself
/// ships max_length=128, which would silently shorten long inputs and break
/// parity with persisted vectors.
const MINILM_MAX_LENGTH: usize = 512;
/// Per-inference memory budget, expressed in attention units (`batch × max_len²`).
///
/// The transient ONNX attention tensor scales with `batch × heads × seq_len²`,
/// so peak RSS is governed by the *largest single inference*, not total chunk
/// count. Arena shrinkage releases temporary buffers after each run, but cannot
/// reduce that transient peak. Measured:
/// `64 × 512² = 16.78M units → ~4.92 GB peak` — too high for 8–16 GB machines.
///
/// 4.0M units caps the worst case at roughly half that (~2–2.5 GB, re-measured):
/// at 512-token chunks it allows ~15 per inference; at ≤250 tokens (the common
/// case for code symbols) it allows the full 64-chunk batch, so short-chunk
/// throughput is unaffected and only long-chunk batches are split.
const MAX_BATCH_ATTENTION_UNITS: usize = 4_000_000;

const MAX_ORT_INTRA_THREADS: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CgroupCpuQuota {
    Limited(usize),
    Unlimited,
    Invalid,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct IntraThreadDerivation {
    pub(crate) threads: usize,
    pub(crate) source: &'static str,
    pub(crate) available_parallelism: usize,
    pub(crate) quota_threads: Option<usize>,
}

fn quota_threads(quota: u64, period: u64) -> Option<usize> {
    if quota == 0 || period == 0 {
        return None;
    }
    usize::try_from(quota.div_ceil(period))
        .ok()
        .map(|value| value.max(1))
}

fn parse_cgroup_v2_cpu_max(contents: &str) -> CgroupCpuQuota {
    let mut fields = contents.split_whitespace();
    let Some(quota) = fields.next() else {
        return CgroupCpuQuota::Invalid;
    };
    let Some(period) = fields.next() else {
        return CgroupCpuQuota::Invalid;
    };
    if fields.next().is_some() {
        return CgroupCpuQuota::Invalid;
    }
    if quota == "max" {
        return period
            .parse::<u64>()
            .ok()
            .filter(|period| *period > 0)
            .map_or(CgroupCpuQuota::Invalid, |_| CgroupCpuQuota::Unlimited);
    }
    match (quota.parse::<u64>().ok(), period.parse::<u64>().ok()) {
        (Some(quota), Some(period)) => quota_threads(quota, period)
            .map(CgroupCpuQuota::Limited)
            .unwrap_or(CgroupCpuQuota::Invalid),
        _ => CgroupCpuQuota::Invalid,
    }
}

fn parse_cgroup_v1_cpu_quota(quota: &str, period: &str) -> CgroupCpuQuota {
    let Ok(quota) = quota.trim().parse::<i64>() else {
        return CgroupCpuQuota::Invalid;
    };
    let Ok(period) = period.trim().parse::<u64>() else {
        return CgroupCpuQuota::Invalid;
    };
    if quota < 0 {
        return if period > 0 {
            CgroupCpuQuota::Unlimited
        } else {
            CgroupCpuQuota::Invalid
        };
    }
    quota_threads(quota as u64, period)
        .map(CgroupCpuQuota::Limited)
        .unwrap_or(CgroupCpuQuota::Invalid)
}

fn derive_intra_threads(
    available_parallelism: usize,
    v2_cpu_max: Option<&str>,
    v1_cpu_quota_us: Option<&str>,
    v1_cpu_period_us: Option<&str>,
) -> IntraThreadDerivation {
    let available_parallelism = available_parallelism.max(1);
    let parallelism_threads = available_parallelism.div_ceil(2).max(1);
    let quota = match v2_cpu_max.map(parse_cgroup_v2_cpu_max) {
        Some(CgroupCpuQuota::Invalid) | None => match (v1_cpu_quota_us, v1_cpu_period_us) {
            (Some(quota), Some(period)) => parse_cgroup_v1_cpu_quota(quota, period),
            _ => CgroupCpuQuota::Invalid,
        },
        Some(quota) => quota,
    };
    let quota_threads = match quota {
        CgroupCpuQuota::Limited(threads) => Some(threads),
        CgroupCpuQuota::Unlimited | CgroupCpuQuota::Invalid => None,
    };
    let threads = parallelism_threads
        .min(quota_threads.unwrap_or(usize::MAX))
        .min(MAX_ORT_INTRA_THREADS)
        .max(1);
    let source = if quota_threads.is_some_and(|quota| quota <= threads) {
        "quota"
    } else if parallelism_threads > MAX_ORT_INTRA_THREADS {
        "cap"
    } else {
        "parallelism"
    };
    IntraThreadDerivation {
        threads,
        source,
        available_parallelism,
        quota_threads,
    }
}

#[cfg(target_os = "linux")]
fn read_first(paths: &[&str]) -> Option<String> {
    paths
        .iter()
        .find_map(|path| std::fs::read_to_string(path).ok())
}

pub(crate) fn intra_thread_derivation() -> IntraThreadDerivation {
    let available_parallelism = std::thread::available_parallelism()
        .map(|parallelism| parallelism.get())
        .unwrap_or(1);
    #[cfg(target_os = "linux")]
    {
        let v2 = read_first(&["/sys/fs/cgroup/cpu.max"]);
        let v1_quota = read_first(&[
            "/sys/fs/cgroup/cpu/cpu.cfs_quota_us",
            "/sys/fs/cgroup/cpu.cfs_quota_us",
        ]);
        let v1_period = read_first(&[
            "/sys/fs/cgroup/cpu/cpu.cfs_period_us",
            "/sys/fs/cgroup/cpu.cfs_period_us",
        ]);
        return derive_intra_threads(
            available_parallelism,
            v2.as_deref(),
            v1_quota.as_deref(),
            v1_period.as_deref(),
        );
    }
    #[cfg(not(target_os = "linux"))]
    derive_intra_threads(available_parallelism, None, None, None)
}

/// Roots share a query session and a separate build/refresh session. Only the
/// build session can unload while its handles survive: sporadic queries must
/// not pay a model reload or wait behind a large indexing inference.
pub struct LocalEmbedder {
    shared: Arc<Mutex<ResidentModel>>,
    // Reload through the requesting root's connected cache, never an unrelated
    // default directory after its shared build session has expired.
    cache_dir: Option<PathBuf>,
    // A root's build/refresh handle keeps queries warm even after its idle
    // native build state unloads. Both sessions drop with their last lease.
    _query_keepalive: Option<Arc<Mutex<ResidentModel>>>,
}

struct ResidentModel {
    model: Option<NativeEmbedder>,
    last_used: Instant,
    role: InferenceRole,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum InferenceRole {
    Build,
    Query,
}

impl InferenceRole {
    fn gives_way(self) -> bool {
        // Search calls use their own query session and never wait for indexing to embed files.
        self == Self::Build && indexing_requested()
    }
}

struct LoweredOrtThreads;

impl ThreadManager for LoweredOrtThreads {
    type Thread = std::thread::JoinHandle<()>;

    fn create(&self, work: impl FnOnce() + Send + 'static) -> ort::Result<Self::Thread> {
        std::thread::Builder::new()
            .name("aft-embedding-ort".into())
            .spawn(move || {
                lower_indexing_thread();
                work();
            })
            .map_err(|error| ort::Error::new(error.to_string()))
    }

    fn join(thread: Self::Thread) -> ort::Result<()> {
        thread
            .join()
            .map_err(|_| ort::Error::new("embedding worker panicked"))
    }
}

fn inference_caller(lowered: bool) -> Option<Arc<rayon::ThreadPool>> {
    if !lowered {
        return None;
    }
    rayon::ThreadPoolBuilder::new()
        .num_threads(1)
        .thread_name(|_| "aft-embedding-caller".into())
        .start_handler(|_| lower_indexing_thread())
        .build()
        .ok()
        .map(Arc::new)
}

const MODEL_IDLE_TTL: Duration = Duration::from_secs(60);
// MiniLM and its lowercase alias are the only accepted model ids. Each role
// shares one session across every root, rather than allocating per-root copies.
static BUILD_MODEL: Mutex<Option<Weak<Mutex<ResidentModel>>>> = Mutex::new(None);
static QUERY_MODEL: Mutex<Option<Weak<Mutex<ResidentModel>>>> = Mutex::new(None);
static MODEL_REAPER: OnceLock<Result<crossbeam_channel::Sender<()>, String>> = OnceLock::new();

fn build_reaper_interval(possibly_resident: bool) -> Option<Duration> {
    possibly_resident.then_some(Duration::from_secs(15))
}

fn reap_build_model() -> bool {
    let shared = BUILD_MODEL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .and_then(Weak::upgrade);
    let Some(shared) = shared else { return false };
    // A running inference renews the idle clock; do not queue behind it.
    let mut resident = match shared.try_lock() {
        Ok(resident) => resident,
        Err(std::sync::TryLockError::Poisoned(error)) => error.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => return true,
    };
    resident.release_if_idle(Instant::now());
    resident.model.is_some()
}

fn start_build_reaper() -> Result<crossbeam_channel::Sender<()>, String> {
    let (loaded, wake) = crossbeam_channel::bounded(1);
    std::thread::Builder::new()
        .name("embedding-idle".into())
        .spawn(move || {
            let mut interval = None;
            loop {
                let connected = match interval {
                    Some(delay) => !matches!(
                        wake.recv_timeout(delay),
                        Err(crossbeam_channel::RecvTimeoutError::Disconnected)
                    ),
                    None => wake.recv().is_ok(),
                };
                if !connected {
                    break;
                }
                interval = build_reaper_interval(reap_build_model());
            }
        })
        .map_err(|error| format!("failed to start embedding idle reaper: {error}"))?;
    Ok(loaded)
}

fn notify_build_model_loaded() {
    if let Some(Ok(loaded)) = MODEL_REAPER.get() {
        // Keep one wake pending so a concurrent load cannot miss the park.
        let _ = loaded.try_send(());
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct EmbeddingSessionMemory {
    pub sessions: u64,
    /// Serialized model size, an estimate of weights, not a native heap reading.
    pub model_bytes: u64,
}

static SESSION_MEMORY: Mutex<EmbeddingSessionMemory> = Mutex::new(EmbeddingSessionMemory {
    sessions: 0,
    model_bytes: 0,
});

pub(crate) fn session_memory() -> EmbeddingSessionMemory {
    *SESSION_MEMORY
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl ResidentModel {
    fn needs_session(&self, lowered: bool) -> bool {
        self.model
            .as_ref()
            .is_none_or(|model| model.lowered != lowered)
    }

    fn release_if_idle(&mut self, now: Instant) {
        if self.role == InferenceRole::Build
            && now.saturating_duration_since(self.last_used) >= MODEL_IDLE_TTL
        {
            self.model.take();
        }
    }
}

impl LocalEmbedder {
    pub fn new(model: &str) -> Result<Self, String> {
        Self::with_cache_dir(model, None)
    }

    pub(crate) fn with_cache_dir(model: &str, cache_dir: Option<&Path>) -> Result<Self, String> {
        validate_model(model)?;
        // Initialize the query model before background work becomes available.
        // Its registry and inference lock never depend on the build session.
        let query_keepalive = shared_model(model, InferenceRole::Query, cache_dir)?;
        MODEL_REAPER
            .get_or_init(start_build_reaper)
            .as_ref()
            .map_err(Clone::clone)?;
        let shared = shared_model(model, InferenceRole::Build, cache_dir)?;
        Ok(Self {
            shared,
            cache_dir: cache_dir.map(Path::to_path_buf),
            _query_keepalive: Some(query_keepalive),
        })
    }

    #[cfg(test)]
    pub(crate) fn new_for_query(model: &str) -> Result<Self, String> {
        Self::with_query_cache_dir(model, None)
    }

    pub(crate) fn with_query_cache_dir(
        model: &str,
        cache_dir: Option<&Path>,
    ) -> Result<Self, String> {
        validate_model(model)?;
        Ok(Self {
            shared: shared_model(model, InferenceRole::Query, cache_dir)?,
            cache_dir: cache_dir.map(Path::to_path_buf),
            _query_keepalive: None,
        })
    }

    pub fn embed(&mut self, texts: &[String]) -> Result<Vec<Vec<f32>>, String> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        // ort::Session::run requires exclusive access. Builds serialize with
        // builds, queries with queries; neither role holds the other's lock.
        let mut resident = self
            .shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let lowered = resident.role.gives_way();
        if resident.needs_session(lowered) {
            // Native threads keep their original priority. Retire the old
            // session before loading its replacement so their arenas do not overlap.
            resident.model.take();
            resident.model = Some(NativeEmbedder::with_cache_dir(
                "all-MiniLM-L6-v2",
                resident.role,
                self.cache_dir.as_deref(),
                lowered,
            )?);
            if resident.role == InferenceRole::Build {
                notify_build_model_loaded();
            }
        }
        let result = resident.model.as_mut().unwrap().embed(texts);
        resident.last_used = Instant::now();
        result
    }
}

fn shared_model(
    model: &str,
    role: InferenceRole,
    cache_dir: Option<&Path>,
) -> Result<Arc<Mutex<ResidentModel>>, String> {
    let registry = match role {
        InferenceRole::Build => &BUILD_MODEL,
        InferenceRole::Query => &QUERY_MODEL,
    };
    let mut registry = registry
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(shared) = registry.as_ref().and_then(Weak::upgrade) {
        return Ok(shared);
    }
    let shared = Arc::new(Mutex::new(ResidentModel {
        model: Some(NativeEmbedder::with_cache_dir(
            model,
            role,
            cache_dir,
            role.gives_way(),
        )?),
        last_used: Instant::now(),
        role,
    }));
    *registry = Some(Arc::downgrade(&shared));
    if role == InferenceRole::Build {
        notify_build_model_loaded();
    }
    Ok(shared)
}

fn validate_model(model: &str) -> Result<(), String> {
    match model {
        "all-MiniLM-L6-v2" | "all-minilm-l6-v2" => Ok(()),
        other => Err(format!(
            "unsupported local embedding model '{other}'. Supported: all-MiniLM-L6-v2"
        )),
    }
}

struct NativeEmbedder {
    /// Released explicitly in `Drop` so the native release can be skipped
    /// once the process has started exiting (see `crate::ort_lifecycle`).
    session: ManuallyDrop<Session>,
    tokenizer: Tokenizer,
    wants_token_type_ids: bool,
    run_options: ManuallyDrop<RunOptions>,
    model_bytes: u64,
    role: InferenceRole,
    lowered: bool,
    // ORT counts its calling thread among the inference threads. Keep that
    // work off the normal fill coordinator without increasing ORT's cap.
    caller: Option<Arc<rayon::ThreadPool>>,
    #[cfg(test)]
    model_path: PathBuf,
}

impl NativeEmbedder {
    /// Build the embedder for the named model. Only `all-MiniLM-L6-v2` is
    /// supported as the local backend (matches the prior fastembed surface).
    #[cfg(test)]
    fn new(model: &str, role: InferenceRole) -> Result<Self, String> {
        Self::with_cache_dir(model, role, None, role.gives_way())
    }

    fn with_cache_dir(
        model: &str,
        role: InferenceRole,
        cache_dir: Option<&Path>,
        lowered: bool,
    ) -> Result<Self, String> {
        validate_model(model)?;

        // Fail with an actionable message instead of letting ort panic deep
        // inside dlopen on an incompatible/absent ONNX Runtime.
        pre_validate_onnx_runtime()?;

        let (model_path, tokenizer_path) = resolve_model_files(cache_dir)?;

        let thread_derivation = intra_thread_derivation();
        // Short queries run on their caller instead of waking an indexing-sized
        // native thread pool after each idle interval. Builds retain their cap.
        let threads = if role == InferenceRole::Query {
            1
        } else {
            thread_derivation.threads
        };
        // Environment creation and model loading are native ORT work; hold the
        // exit gate so process exit cannot destroy ORT's statics underneath it.
        let _ort_section = crate::ort_lifecycle::enter().ok_or_else(|| {
            "semantic embedder not started: the process is shutting down".to_string()
        })?;
        let caller = inference_caller(lowered);
        let load = || {
            let builder = Session::builder()
                .map_err(|e| format!("failed to create ONNX session builder: {e}"))?
                .with_optimization_level(GraphOptimizationLevel::Level3)
                .map_err(|e| format!("failed to set ONNX optimization level: {e}"))?
                .with_intra_threads(threads)
                .map_err(|e| format!("failed to set ONNX intra-op threads: {e}"))?;
            // Linux pthreads inherit nice, but macOS pthreads don't promise
            // to copy the creator's requested QoS. Set it explicitly for this
            // session's native workers, not for the ORT environment.
            let builder = if lowered {
                builder
                    .with_thread_manager(LoweredOrtThreads)
                    .map_err(|e| format!("failed to set ONNX thread manager: {e}"))?
            } else {
                builder
            };
            builder
                .commit_from_file(&model_path)
                .map_err(format_embedding_init_error)
        };
        let session = match &caller {
            Some(pool) => crate::alloc_trace::install(pool, load),
            None => load(),
        }?;

        let mut run_options =
            RunOptions::new().map_err(|e| format!("failed to create ONNX run options: {e}"))?;
        // Builds return their large temporary tensors after each run. Queries
        // embed one truncated text and keep their much smaller arena warm, so
        // sporadic searches reuse buffers instead of reallocating them.
        if role == InferenceRole::Build {
            run_options
                .add_config_entry("memory.enable_memory_arena_shrinkage", "cpu:0")
                .map_err(|e| format!("failed to enable ONNX CPU arena shrinkage: {e}"))?;
        }

        let mut tokenizer = Tokenizer::from_file(&tokenizer_path)
            .map_err(|e| format!("failed to load tokenizer {}: {e}", tokenizer_path.display()))?;
        // Override the tokenizer's embedded truncation (Qdrant ships 128) to 512
        // for parity with fastembed and existing indexes.
        tokenizer
            .with_truncation(Some(tokenizers::TruncationParams {
                max_length: MINILM_MAX_LENGTH,
                ..Default::default()
            }))
            .map_err(|e| format!("failed to set tokenizer truncation: {e}"))?;

        let wants_token_type_ids = session
            .inputs()
            .iter()
            .any(|input| input.name() == "token_type_ids");

        slog_info!(
            "local embedder ready: model=all-MiniLM-L6-v2 intra_threads={} intra_threads_source={} available_parallelism={} cgroup_quota_threads={} token_type_ids={}",
            threads,
            if role == InferenceRole::Query { "query_latency" } else { thread_derivation.source },
            thread_derivation.available_parallelism,
            thread_derivation
                .quota_threads
                .map(|value| value.to_string())
                .unwrap_or_else(|| "none".to_string()),
            wants_token_type_ids
        );

        let model_bytes = std::fs::metadata(&model_path)
            .map_err(|e| format!("failed to measure embedding model: {e}"))?
            .len();
        {
            let mut memory = SESSION_MEMORY
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            memory.sessions += 1;
            memory.model_bytes += model_bytes;
        }
        Ok(Self {
            session: ManuallyDrop::new(session),
            tokenizer,
            wants_token_type_ids,
            run_options: ManuallyDrop::new(run_options),
            model_bytes,
            role,
            lowered,
            caller,
            #[cfg(test)]
            model_path,
        })
    }

    /// Embed a batch of texts → one L2-normalized 384-dim vector each.
    ///
    /// Internally sub-batches by a token budget so a single ONNX inference can
    /// never balloon peak RSS: the transient attention tensor scales with
    /// `batch × heads × seq_len²`, so a batch that happens to contain many
    /// long (512-token) chunks would otherwise spike memory (~5 GB worst case
    /// at batch=64 × 512 tokens). We cap `batch × max_len²` per inference,
    /// which keeps short-chunk batches at full size (no throughput loss) while
    /// splitting long-chunk batches into smaller inferences. Output order and
    /// vectors are identical to embedding the whole input in one call.
    pub fn embed(&mut self, texts: &[String]) -> Result<Vec<Vec<f32>>, String> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }

        // A single query must not queue on the process-wide Rayon pool that
        // background chunk collection and batch tokenization also use.
        let encodings = if self.role == InferenceRole::Query && texts.len() == 1 {
            vec![self
                .tokenizer
                .encode(texts[0].as_str(), true)
                .map_err(|e| format!("tokenize query: {e}"))?]
        } else {
            let text_refs: Vec<&str> = texts.iter().map(String::as_str).collect();
            self.tokenizer
                .encode_batch(text_refs, true)
                .map_err(|e| format!("tokenize batch: {e}"))?
        };

        match self.caller.clone() {
            Some(pool) => crate::alloc_trace::install(&pool, || self.embed_encodings(&encodings)),
            None => self.embed_encodings(&encodings),
        }
    }

    fn embed_encodings(
        &mut self,
        encodings: &[tokenizers::Encoding],
    ) -> Result<Vec<Vec<f32>>, String> {
        // Greedily partition (order-preserving) into sub-batches bounded by the
        // attention-unit budget. `cost = (count) × max_len²`; flush before
        // adding a row that would exceed the budget.
        let mut result = Vec::with_capacity(encodings.len());
        let mut batch_start = 0usize;
        let mut batch_max = 0usize;
        for (i, enc) in encodings.iter().enumerate() {
            let len = enc.get_ids().len().max(1);
            let count = i - batch_start; // size BEFORE adding row i
            let candidate_max = batch_max.max(len);
            let cost = (count + 1)
                .saturating_mul(candidate_max)
                .saturating_mul(candidate_max);
            if count > 0 && cost > MAX_BATCH_ATTENTION_UNITS {
                let vecs = self.run_inference(&encodings[batch_start..i])?;
                result.extend(vecs);
                batch_start = i;
                batch_max = len;
            } else {
                batch_max = candidate_max;
            }
        }
        // Flush the final sub-batch (encodings is non-empty here).
        let vecs = self.run_inference(&encodings[batch_start..])?;
        result.extend(vecs);
        Ok(result)
    }

    /// Run one ONNX inference over a single sub-batch of pre-tokenized
    /// encodings: pad to the sub-batch longest, run the model, mean-pool over
    /// the attention mask, L2-normalize. Memory here is bounded by the caller
    /// (`embed`) via the attention-unit budget.
    fn run_inference(
        &mut self,
        encodings: &[tokenizers::Encoding],
    ) -> Result<Vec<Vec<f32>>, String> {
        if encodings.is_empty() {
            return Ok(Vec::new());
        }
        // Tensor creation, inference and output extraction all call into ORT.
        let _ort_section = crate::ort_lifecycle::enter().ok_or_else(|| {
            "semantic embedding stopped: the process is shutting down".to_string()
        })?;

        let batch = encodings.len();
        let max_len = encodings
            .iter()
            .map(|e| e.get_ids().len())
            .max()
            .unwrap_or(1)
            .max(1);

        // Pad to the batch-longest. The attention mask zeroes padding inside the
        // model's attention and the mean-pool below ignores it, so a padded
        // batch yields identical vectors to embedding each text alone.
        let mut ids = vec![0i64; batch * max_len];
        let mut mask = vec![0i64; batch * max_len];
        for (row, enc) in encodings.iter().enumerate() {
            let row_ids = enc.get_ids();
            let row_mask = enc.get_attention_mask();
            let base = row * max_len;
            for col in 0..row_ids.len() {
                ids[base + col] = row_ids[col] as i64;
                mask[base + col] = row_mask[col] as i64;
            }
        }

        let input_ids = ndarray::Array2::<i64>::from_shape_vec((batch, max_len), ids)
            .map_err(|e| format!("build input_ids tensor: {e}"))?;
        let attention_mask = ndarray::Array2::<i64>::from_shape_vec((batch, max_len), mask)
            .map_err(|e| format!("build attention_mask tensor: {e}"))?;

        let mut inputs = ort::inputs![
            "input_ids" => Tensor::from_array(input_ids).map_err(|e| format!("input_ids: {e}"))?,
            "attention_mask" => Tensor::from_array(attention_mask.clone())
                .map_err(|e| format!("attention_mask: {e}"))?,
        ];
        if self.wants_token_type_ids {
            let token_type_ids = ndarray::Array2::<i64>::zeros((batch, max_len));
            inputs.push((
                "token_type_ids".into(),
                Tensor::from_array(token_type_ids)
                    .map_err(|e| format!("token_type_ids: {e}"))?
                    .into(),
            ));
        }

        let outputs = self
            .session
            .run_with_options(inputs, &self.run_options)
            .map_err(|e| format!("ONNX inference failed: {e}"))?;
        let output = outputs
            .values()
            .next()
            .ok_or_else(|| "ONNX model produced no output".to_string())?;

        // last_hidden_state may be f32 (standard) or f16 (uniform-fp16 exports).
        let (shape, data): (Vec<i64>, Vec<f32>) = match output.try_extract_tensor::<f32>() {
            Ok((s, d)) => (s.to_vec(), d.to_vec()),
            Err(_) => {
                let (s, d) = output
                    .try_extract_tensor::<half::f16>()
                    .map_err(|e| format!("extract output tensor: {e}"))?;
                (s.to_vec(), d.iter().map(|h| h.to_f32()).collect())
            }
        };
        if shape.len() != 3 {
            return Err(format!(
                "unexpected ONNX output rank {} (expected 3: [batch, seq, dim])",
                shape.len()
            ));
        }
        let seq = shape[1] as usize;
        let dim = shape[2] as usize;

        let mut result = Vec::with_capacity(batch);
        for row in 0..batch {
            let mut emb = vec![0.0f32; dim];
            let mut valid = 0.0f32;
            for col in 0..seq {
                if mask_at(&attention_mask, row, col) == 1 {
                    valid += 1.0;
                    let base = (row * seq + col) * dim;
                    for (d, slot) in emb.iter_mut().enumerate() {
                        *slot += data[base + d];
                    }
                }
            }
            let denom = if valid == 0.0 { 1.0 } else { valid };
            for slot in &mut emb {
                *slot /= denom;
            }
            let norm = emb.iter().map(|x| x * x).sum::<f32>().sqrt();
            for slot in &mut emb {
                *slot /= norm + 1e-12;
            }
            result.push(emb);
        }
        Ok(result)
    }
}

impl Drop for NativeEmbedder {
    fn drop(&mut self) {
        match crate::ort_lifecycle::enter() {
            Some(_ort_section) => {
                // SAFETY: native values are never used again; these are their
                // only drops, protected against ORT static teardown.
                unsafe {
                    ManuallyDrop::drop(&mut self.run_options);
                    ManuallyDrop::drop(&mut self.session);
                }
            }
            // The process is exiting. Releasing the session now could race
            // ORT's own static teardown, and the OS reclaims the memory anyway.
            None => {}
        }
        let mut memory = SESSION_MEMORY
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        memory.sessions -= 1;
        memory.model_bytes -= self.model_bytes;
    }
}

#[inline]
fn mask_at(mask: &ndarray::Array2<i64>, row: usize, col: usize) -> i64 {
    mask[[row, col]]
}

/// Resolve the MiniLM model.onnx + tokenizer.json: the pinned snapshot already
/// in the cache when both files match their pinned hashes (offline-safe),
/// otherwise a download of the pinned commit.
fn resolve_model_files(cache_dir: Option<&Path>) -> Result<(PathBuf, PathBuf), String> {
    let cache_dir = match cache_dir {
        Some(path) => path.to_path_buf(),
        None => embedding_cache_dir()?,
    };
    provision_pinned_files(&MINILM, &cache_dir, None)
}

/// Use the cached snapshot of `pin` when every file verifies; otherwise
/// download the pinned commit and verify it. A cached file that fails its hash
/// is deleted before the download, and a downloaded one that fails it is
/// deleted and refused. `endpoint` replaces the Hugging Face address; only
/// tests set it, to serve the files from a local server.
fn provision_pinned_files(
    pin: &AllowedModel,
    cache_dir: &Path,
    endpoint: Option<String>,
) -> Result<(PathBuf, PathBuf), String> {
    let snapshot = pinned_snapshot_dir(cache_dir, pin);
    let local = (
        snapshot.join(pin.model_file.path),
        snapshot.join(pin.tokenizer_file.path),
    );
    // Every cached file that fails its hash is deleted by the check, even when
    // another file is missing, so one download pass refetches them all.
    if verify_pinned_files(&snapshot, pin).is_ok() {
        return Ok(local);
    }
    crate::model_download::download_pinned_files(pin, cache_dir, endpoint.as_deref())?;
    verify_pinned_files(&snapshot, pin)?;
    Ok(local)
}

/// fastembed read `FASTEMBED_CACHE_DIR`; the bridge/warmup set it to
/// `<storage>/semantic/models`. Keep the same env + default so existing
/// downloads are reused; an absolute `XDG_CACHE_HOME` outranks the `~/.cache`
/// default.
#[doc(hidden)]
pub fn embedding_cache_dir() -> Result<PathBuf, String> {
    embedding_cache_dir_from(
        |name| crate::environment::non_empty_os_var(name),
        std::env::home_dir().as_deref(),
    )
    .ok_or_else(|| "could not determine a home directory for the fastembed cache".to_string())
}

fn embedding_cache_dir_from(
    lookup: impl Fn(&str) -> Option<std::ffi::OsString>,
    fallback_home: Option<&Path>,
) -> Option<PathBuf> {
    let non_empty = |name| lookup(name).filter(|value| !value.is_empty());
    if let Some(dir) = non_empty("FASTEMBED_CACHE_DIR") {
        return Some(PathBuf::from(dir));
    }
    // An absolute XDG_CACHE_HOME is the user's declared cache home, so a
    // redirected environment (a test gate, a sandbox) never reaches into the
    // real `~/.cache`. A relative value is ignored, per the XDG spec.
    if let Some(dir) = non_empty("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
    {
        return Some(dir.join("fastembed"));
    }
    non_empty("HOME")
        .or_else(|| non_empty("USERPROFILE"))
        .map(PathBuf::from)
        .or_else(|| fallback_home.map(PathBuf::from))
        .map(|home| home.join(".cache").join("fastembed"))
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_helpers;

#[cfg(test)]
mod tests {
    #[test]
    fn local_embedding_model_names_are_mini_lm_and_its_lowercase_alias() {
        for accepted in ["all-MiniLM-L6-v2", "all-minilm-l6-v2"] {
            super::validate_model(accepted).unwrap();
        }
        for rejected in [
            "ALL-MINILM-L6-V2",
            "qwen3-embedding-0.6b-metal",
            "organization/custom",
        ] {
            assert_eq!(
                super::validate_model(rejected).unwrap_err(),
                format!(
                    "unsupported local embedding model '{rejected}'. Supported: all-MiniLM-L6-v2"
                )
            );
        }
    }

    use super::test_helpers::{native_test, wait_for_sessions};
    use super::{
        derive_intra_threads, embedding_cache_dir_from, parse_cgroup_v1_cpu_quota,
        parse_cgroup_v2_cpu_max, CgroupCpuQuota, MINILM_MAX_LENGTH,
    };
    use std::io::Write;
    use tokenizers::Tokenizer;

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn indexing_priority_reaches_the_onnx_caller_and_native_worker() {
        use super::{inference_caller, LoweredOrtThreads, ThreadManager};
        use crate::data_layer::priority_test::{priority, LOWERED};

        assert!(inference_caller(false).is_none());
        let caller = inference_caller(true).unwrap();
        assert_eq!(caller.install(priority), LOWERED);
        let (report, observed) = std::sync::mpsc::channel();
        let worker = LoweredOrtThreads
            .create(move || report.send(priority()).unwrap())
            .unwrap();
        LoweredOrtThreads::join(worker).unwrap();
        assert_eq!(observed.recv().unwrap(), LOWERED);
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    #[ignore = "requires cached MiniLM and ONNX Runtime; run explicitly with ORT_DYLIB_PATH"]
    fn indexing_priority_rebuilds_only_the_native_build_session() {
        use aft_base::give_way::{indexing_requested, set_indexing_requested};
        struct Restore(bool);
        impl Drop for Restore {
            fn drop(&mut self) {
                set_indexing_requested(self.0);
            }
        }

        let _serial = native_test();
        let _restore = Restore(indexing_requested());
        set_indexing_requested(false);
        let mut build = super::LocalEmbedder::new("all-minilm-l6-v2").unwrap();
        let mut query = super::LocalEmbedder::new_for_query("all-MiniLM-L6-v2").unwrap();
        let corpus = fixture_corpus();
        let expected = bits(build.embed(&corpus).unwrap());
        let query_before = bits(query.embed(&corpus).unwrap());
        let query_caller = || {
            query
                .shared
                .lock()
                .unwrap()
                .model
                .as_ref()
                .unwrap()
                .caller
                .is_none()
        };
        assert!(query_caller());
        for lowered in [true, false] {
            set_indexing_requested(lowered);
            assert_eq!(bits(build.embed(&corpus).unwrap()), expected);
            let resident = build.shared.lock().unwrap();
            let native = resident.model.as_ref().unwrap();
            assert_eq!(native.lowered, lowered);
            assert_eq!(native.caller.is_some(), lowered);
            drop(resident);
            assert!(query
                .shared
                .lock()
                .unwrap()
                .model
                .as_ref()
                .unwrap()
                .caller
                .is_none());
            assert_eq!(bits(query.embed(&corpus).unwrap()), query_before);
        }
    }

    #[test]
    fn idle_embedding_reaper_schedules_no_timed_wakes_without_a_model() {
        // A sleep here would become a wake even if no embedder ever reloads.
        let timed_wakes = (0..4)
            .filter(|_| super::build_reaper_interval(false).is_some())
            .count();
        assert_eq!(timed_wakes, 0);
        assert_eq!(
            super::build_reaper_interval(true),
            Some(std::time::Duration::from_secs(15))
        );
    }

    #[test]
    fn model_download_uses_socks_proxy_from_environment() {
        const CHILD: &str = "AFT_TEST_MODEL_SOCKS_PROXY_CHILD";
        if std::env::var_os(CHILD).is_none() {
            // Give reqwest a clean proxy environment without changing the environment
            // of other tests in this process.
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "local_embed::tests::model_download_uses_socks_proxy_from_environment",
                ])
                .env(CHILD, "1")
                .env_remove("http_proxy")
                .env_remove("HTTP_PROXY")
                .env_remove("https_proxy")
                .env_remove("HTTPS_PROXY")
                .env_remove("no_proxy")
                .env_remove("NO_PROXY")
                .env_remove("all_proxy")
                .env("ALL_PROXY", "socks5://127.0.0.1:1")
                .output()
                .unwrap();
            assert!(
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        let cache = tempfile::tempdir().unwrap();
        // Nothing listens on the proxy's port. A name that isn't this computer's is
        // needed, because connections to this computer never go through a proxy.
        // The error distinguishes the chosen route from a direct connect.
        let error = super::provision_pinned_files(
            &super::MINILM,
            cache.path(),
            Some("https://models.test".into()),
        )
        .expect_err("the proxy can't be reached");
        assert!(
            error.contains("error connecting to socks proxy"),
            "expected a SOCKS proxy connection error, got {error:?}"
        );
    }

    /// A cache volume that disappears after configure and leaves a writable
    /// empty folder at its path must not receive the model download:
    /// recreating the missing folders would put the model on the main disk.
    #[tokio::test]
    async fn cache_root_model_download_refuses_a_replaced_cache_root() {
        let temp = tempfile::tempdir().unwrap();
        let storage = temp.path().join("storage");
        let volume = temp.path().join("cache-volume");
        std::fs::create_dir(&volume).unwrap();
        let mut config = crate::config::Config {
            storage_dir: Some(storage.clone()),
            cache_dir: Some(volume.clone()),
            ..Default::default()
        };
        let warning = aft_db::root_cache::prepare_cache_root_for_test(&mut config);
        assert!(warning.is_none(), "cache root not enrolled: {warning:?}");
        let models = config.semantic.local_cache_dir.clone().unwrap();
        // Windows cannot remove a folder its open cache lease still holds.
        drop(config);
        std::fs::remove_dir_all(&volume).unwrap();
        std::fs::create_dir(&volume).unwrap();

        let error = super::resolve_model_files(Some(&models)).unwrap_err();

        assert!(
            error.starts_with(aft_db::root_cache::CACHE_DIR_UNAVAILABLE),
            "{error}"
        );
        assert_eq!(
            std::fs::read_dir(&volume).unwrap().count(),
            0,
            "the download recreated folders on the replacement volume"
        );
        assert!(!storage.join("semantic").exists());
    }

    /// Cached files are used only from the pinned commit and only when their
    /// hashes match, so arbitrary bytes never stand in for the model. Each
    /// refusal falls through to the download, which goes to an address that
    /// refuses connections, so the test never reaches the network.
    #[test]
    fn cached_files_are_used_only_from_the_pinned_commit_with_matching_hashes() {
        let cache = tempfile::tempdir().unwrap();
        let repo_dir = cache
            .path()
            .join("models--Qdrant--all-MiniLM-L6-v2-onnx/snapshots");
        for revision in ["old-revision", super::MINILM.commit] {
            let snapshot = repo_dir.join(revision);
            std::fs::create_dir_all(&snapshot).unwrap();
            std::fs::write(snapshot.join("model.onnx"), b"cached model").unwrap();
            std::fs::write(snapshot.join("tokenizer.json"), b"cached tokenizer").unwrap();

            let result = super::provision_pinned_files(
                &super::MINILM,
                cache.path(),
                Some("http://127.0.0.1:1".into()),
            );

            assert!(result.is_err(), "{revision}: {result:?}");
        }
        let pinned = repo_dir.join(super::MINILM.commit);
        assert!(
            !pinned.join("model.onnx").exists(),
            "the mismatching pinned model was not deleted"
        );
        assert!(repo_dir.join("old-revision/model.onnx").exists());
    }

    fn sha256_hex(bytes: &[u8]) -> &'static str {
        use sha2::{Digest, Sha256};
        let hex: String = Sha256::digest(bytes)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        Box::leak(hex.into_boxed_str())
    }

    /// Serve `files` the way the Hugging Face resolve endpoint does. Returns the
    /// endpoint and the name of every file requested.
    fn serve_pinned_files(
        commit: &'static str,
        files: Vec<(&'static str, Vec<u8>)>,
    ) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        use std::io::Read;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = std::sync::Arc::clone(&requests);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap_or(0) == 1 {
                    head.push(byte[0]);
                }
                let head = String::from_utf8_lossy(&head).to_string();
                let path = head.split_whitespace().nth(1).unwrap_or_default();
                let found = files
                    .iter()
                    .find(|(name, _)| path.ends_with(&format!("/resolve/{commit}/{name}")));
                let Some((name, content)) = found else {
                    let _ = stream.write_all(
                        b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                    );
                    continue;
                };
                seen.lock().unwrap().push(name.to_string());
                let range = head
                    .lines()
                    .find_map(|line| {
                        line.to_ascii_lowercase()
                            .strip_prefix("range: bytes=")
                            .map(str::to_owned)
                    })
                    .unwrap_or_else(|| format!("0-{}", content.len() - 1));
                let (start, stop) = range.trim().split_once('-').unwrap();
                let start: usize = start.parse().unwrap();
                let stop = stop.parse::<usize>().unwrap().min(content.len() - 1);
                let body = &content[start..=stop];
                let response = format!(
                    "HTTP/1.1 206 Partial Content\r\nx-repo-commit: {commit}\r\netag: \"{}\"\r\ncontent-range: bytes {start}-{stop}/{}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    sha256_hex(content),
                    content.len(),
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.write_all(body);
            }
        });
        (endpoint, requests)
    }

    /// A fixture pin served by a local endpoint, with `cached` written into its
    /// snapshot folder before the first provision.
    struct PinnedFixture {
        pin: super::AllowedModel,
        model: Vec<u8>,
        tokenizer: Vec<u8>,
        endpoint: String,
        requests: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        cache: tempfile::TempDir,
        snapshot: std::path::PathBuf,
    }

    fn pinned_fixture(cached: &[(&str, &[u8])]) -> PinnedFixture {
        let model = b"pinned model bytes".to_vec();
        let tokenizer = b"{\"pinned\": \"tokenizer\"}".to_vec();
        let pin = super::AllowedModel {
            name: "fixture-embedder",
            repo: "fixture/embedder-onnx",
            commit: "0123456789abcdef0123456789abcdef01234567",
            model_file: super::PinnedFile {
                path: "model.onnx",
                sha256: sha256_hex(&model),
            },
            extra_files: &[],
            tokenizer_file: super::PinnedFile {
                path: "tokenizer.json",
                sha256: sha256_hex(&tokenizer),
            },
        };
        let (endpoint, requests) = serve_pinned_files(
            pin.commit,
            vec![
                ("model.onnx", model.clone()),
                ("tokenizer.json", tokenizer.clone()),
            ],
        );
        let cache = tempfile::tempdir().unwrap();
        let snapshot = super::pinned_snapshot_dir(cache.path(), &pin);
        std::fs::create_dir_all(&snapshot).unwrap();
        for (name, bytes) in cached {
            std::fs::write(snapshot.join(name), bytes).unwrap();
        }
        PinnedFixture {
            pin,
            model,
            tokenizer,
            endpoint,
            requests,
            cache,
            snapshot,
        }
    }

    impl PinnedFixture {
        fn provision(&self) -> Result<(std::path::PathBuf, std::path::PathBuf), String> {
            super::provision_pinned_files(&self.pin, self.cache.path(), Some(self.endpoint.clone()))
        }

        /// One provision call must leave both files verified, refetching
        /// `refetched`; a second call then serves the cache without a request.
        fn assert_repaired_in_one_call(&self, refetched: &[&str]) {
            let (model_path, tokenizer_path) = self.provision().unwrap();

            assert_eq!(model_path, self.snapshot.join("model.onnx"));
            assert_eq!(tokenizer_path, self.snapshot.join("tokenizer.json"));
            assert_eq!(std::fs::read(&model_path).unwrap(), self.model);
            assert_eq!(std::fs::read(&tokenizer_path).unwrap(), self.tokenizer);
            for name in refetched {
                assert!(
                    self.requests
                        .lock()
                        .unwrap()
                        .iter()
                        .any(|seen| seen == name),
                    "{name} was not fetched again"
                );
            }

            let fetched = self.requests.lock().unwrap().len();
            assert_eq!(self.provision(), Ok((model_path, tokenizer_path)));
            assert_eq!(
                self.requests.lock().unwrap().len(),
                fetched,
                "a verified cache must not be downloaded again"
            );
        }
    }

    /// A cached file that fails its pinned hash is deleted and downloaded again
    /// from the pinned commit; the verified snapshot then serves offline.
    #[test]
    fn tampered_cached_model_file_is_deleted_and_fetched_again() {
        let tokenizer = b"{\"pinned\": \"tokenizer\"}";
        pinned_fixture(&[
            ("model.onnx", b"tampered model"),
            ("tokenizer.json", tokenizer),
        ])
        .assert_repaired_in_one_call(&["model.onnx"]);
    }

    /// The download reuses any file still in the snapshot, so every corrupt file
    /// must be deleted before the download, not only the first one found.
    #[test]
    fn both_corrupt_cached_files_are_repaired_in_one_provision() {
        pinned_fixture(&[
            ("model.onnx", b"tampered model"),
            ("tokenizer.json", b"tampered tokenizer"),
        ])
        .assert_repaired_in_one_call(&["model.onnx", "tokenizer.json"]);
    }

    /// A missing file must not stop the check from deleting a corrupt
    /// companion that the download would otherwise reuse.
    #[test]
    fn missing_model_with_corrupt_tokenizer_is_repaired_in_one_provision() {
        pinned_fixture(&[("tokenizer.json", b"tampered tokenizer")])
            .assert_repaired_in_one_call(&["model.onnx", "tokenizer.json"]);
    }

    /// The same refusal on a real second filesystem: the cache folder on the
    /// mounted volume is replaced by an empty folder at the same path.
    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "requires AFT_TEST_CACHE_VOLUME on a real mounted second filesystem"]
    fn macos_real_cache_volume_model_download_refuses_a_replaced_cache_root() {
        let volume = std::fs::canonicalize(
            std::env::var_os("AFT_TEST_CACHE_VOLUME").expect("set the mounted test volume"),
        )
        .unwrap();
        let on_volume = tempfile::tempdir_in(&volume).unwrap();
        let cache = on_volume.path().join("cache");
        std::fs::create_dir(&cache).unwrap();
        let primary = tempfile::tempdir().unwrap();
        let storage = primary.path().join("storage");
        let mut config = crate::config::Config {
            storage_dir: Some(storage.clone()),
            cache_dir: Some(cache.clone()),
            ..Default::default()
        };
        let warning = aft_db::root_cache::prepare_cache_root(&mut config);
        assert!(warning.is_none(), "cache root not enrolled: {warning:?}");
        let models = config.semantic.local_cache_dir.clone().unwrap();
        drop(config);
        std::fs::remove_dir_all(&cache).unwrap();
        std::fs::create_dir(&cache).unwrap();

        let error = super::resolve_model_files(Some(&models)).unwrap_err();

        assert!(
            error.starts_with(aft_db::root_cache::CACHE_DIR_UNAVAILABLE),
            "{error}"
        );
        assert_eq!(std::fs::read_dir(&cache).unwrap().count(), 0);
        assert!(!storage.join("semantic").exists());
    }

    fn fixture_corpus() -> Vec<String> {
        vec![
            String::new(),
            "A local semantic query about memory and indexing".into(),
            "pub fn checksum(input: u64) -> u64 { input.wrapping_mul(37) }".into(),
            "Café naïve 日本語 🦀".into(),
            "attention mask pooling ".repeat(600),
        ]
    }

    fn bits(vectors: Vec<Vec<f32>>) -> Vec<Vec<u32>> {
        vectors
            .into_iter()
            .map(|v| v.into_iter().map(f32::to_bits).collect())
            .collect()
    }

    #[test]
    #[ignore = "requires cached MiniLM and ONNX Runtime; run explicitly with ORT_DYLIB_PATH"]
    fn local_embedding_vectors_match_legacy_fixture() {
        let _serial = native_test();
        let mut legacy =
            super::NativeEmbedder::new("all-MiniLM-L6-v2", super::InferenceRole::Build).unwrap();
        // The old backend used default run options and kept the CPU arena.
        unsafe { std::mem::ManuallyDrop::drop(&mut legacy.run_options) };
        legacy.run_options = std::mem::ManuallyDrop::new(ort::session::RunOptions::new().unwrap());
        let corpus = fixture_corpus();
        let expected = bits(legacy.embed(&corpus).unwrap());
        let mut bounded = super::LocalEmbedder::new("all-MiniLM-L6-v2").unwrap();
        assert_eq!(bits(bounded.embed(&corpus).unwrap()), expected);
        // Force the same attention-budget split used by long indexing batches.
        let long = vec![corpus.last().unwrap().clone(); 32];
        assert_eq!(
            bits(bounded.embed(&long).unwrap()),
            bits(legacy.embed(&long).unwrap())
        );
    }

    #[test]
    #[ignore = "requires cached MiniLM and ONNX Runtime; run explicitly with ORT_DYLIB_PATH"]
    fn local_embedding_two_sessions_serve_all_roots_and_query_workers() {
        let _serial = native_test();
        let config = crate::config::SemanticBackendConfig::default();
        let mut root_one =
            crate::semantic_index::SemanticEmbeddingModel::from_config(&config).unwrap();
        let mut root_two =
            crate::semantic_index::SemanticEmbeddingModel::from_config(&config).unwrap();
        let mut query =
            crate::semantic_index::SemanticEmbeddingModel::from_config_for_query(&config).unwrap();
        assert_eq!(
            super::session_memory().sessions,
            2,
            "roots loaded more than one session per inference role"
        );
        let corpus = fixture_corpus();
        let expected = bits(root_one.embed(corpus.clone()).unwrap());
        assert_eq!(bits(root_two.embed(corpus.clone()).unwrap()), expected);
        assert_eq!(bits(query.embed(corpus).unwrap()), expected);
        let text = "semantic query worker";
        let build_vector = root_one.embed(vec![text.into()]).unwrap().remove(0);
        let query_vector = query
            .embed_query_cached(
                text,
                crate::semantic_index::QueryBudget::from_config(&config),
            )
            .unwrap();
        assert_eq!(bits(vec![query_vector]), bits(vec![build_vector]));
        assert_eq!(super::session_memory().sessions, 2);
        // Query workers own provider clones until their request channel closes.
        drop((root_one, root_two, query));
        wait_for_sessions(0);
    }

    #[test]
    #[ignore = "requires cached MiniLM and ONNX Runtime; exercises connected-cache reload and recovery"]
    fn local_embedding_connected_cache_survives_idle_reload_and_volume_recovery() {
        let _serial = native_test();
        let (model, tokenizer) = super::resolve_model_files(None).unwrap();
        let temp = tempfile::tempdir().unwrap();
        let volume = temp.path().join("cache-volume");
        std::fs::create_dir(&volume).unwrap();
        let mut config = crate::config::Config {
            storage_dir: Some(temp.path().join("storage")),
            cache_dir: Some(volume.clone()),
            ..Default::default()
        };
        assert!(aft_db::root_cache::prepare_cache_root_for_test(&mut config).is_none());
        let models = config.semantic.local_cache_dir.clone().unwrap();
        let snapshot = super::pinned_snapshot_dir(&models, &super::MINILM);
        std::fs::create_dir_all(&snapshot).unwrap();
        std::fs::copy(model, snapshot.join("model.onnx")).unwrap();
        std::fs::copy(tokenizer, snapshot.join("tokenizer.json")).unwrap();

        let mut query_model =
            crate::semantic_index::SemanticEmbeddingModel::from_config_for_query(&config.semantic)
                .unwrap();
        let mut build_model =
            crate::semantic_index::SemanticEmbeddingModel::from_config(&config.semantic).unwrap();
        let build =
            super::LocalEmbedder::with_cache_dir("all-MiniLM-L6-v2", Some(&models)).unwrap();
        let query =
            super::LocalEmbedder::with_query_cache_dir("all-MiniLM-L6-v2", Some(&models)).unwrap();
        assert!(build
            .shared
            .lock()
            .unwrap()
            .model
            .as_ref()
            .unwrap()
            .model_path
            .starts_with(&models));
        assert!(query
            .shared
            .lock()
            .unwrap()
            .model
            .as_ref()
            .unwrap()
            .model_path
            .starts_with(&models));
        let corpus = vec!["connected cache model reload".to_string()];
        let expected = bits(build_model.embed(corpus.clone()).unwrap());
        assert_eq!(bits(query_model.embed(corpus.clone()).unwrap()), expected);
        assert_eq!(super::session_memory().sessions, 2);
        {
            let mut resident = build.shared.lock().unwrap();
            let expired = resident.last_used + super::MODEL_IDLE_TTL;
            resident.release_if_idle(expired);
        }
        assert_eq!(super::session_memory().sessions, 1);
        drop(config);
        let disconnected = temp.path().join("disconnected-cache");
        std::fs::rename(&volume, &disconnected).unwrap();
        std::fs::create_dir(&volume).unwrap();

        let error = build_model.embed(corpus.clone()).unwrap_err();
        assert!(
            error.contains(aft_db::root_cache::CACHE_DIR_UNAVAILABLE),
            "{error}"
        );
        assert_eq!(
            std::fs::read_dir(&volume).unwrap().count(),
            0,
            "reload wrote into the replacement volume"
        );
        assert_eq!(bits(query_model.embed(corpus.clone()).unwrap()), expected);

        std::fs::remove_dir(&volume).unwrap();
        std::fs::rename(&disconnected, &volume).unwrap();
        assert_eq!(bits(build_model.embed(corpus).unwrap()), expected);
        assert_eq!(super::session_memory().sessions, 2);
        drop((query_model, build_model, query, build));
        wait_for_sessions(0);
    }

    #[cfg(any(target_os = "macos", all(target_os = "linux", target_env = "gnu")))]
    #[test]
    #[ignore = "process-wide native allocation measurement; requires cached MiniLM and ORT"]
    fn local_embedding_cpu_arena_releases_high_water() {
        let _serial = native_test();
        let mut handle = super::LocalEmbedder::new("all-MiniLM-L6-v2").unwrap();
        let allocated = || {
            crate::memory::AllocatorObservation::measure()
                .snapshot
                .bytes_in_use
                .expect("native allocator measurement")
        };
        let before = allocated();
        let corpus = vec!["attention mask pooling ".repeat(600); 15];
        drop(handle.embed(&corpus).unwrap());
        let retained = allocated().saturating_sub(before);
        // The attention budget permits a >1 GB transient allocation. Native
        // live allocations must not keep that high-water mark after the run.
        assert!(
            retained < 256 * 1024 * 1024,
            "CPU arena retained {retained} bytes after inference"
        );
    }

    #[test]
    #[ignore = "requires cached MiniLM and ONNX Runtime; run explicitly with ORT_DYLIB_PATH"]
    fn local_embedding_build_unloads_but_queries_stay_warm() {
        let _serial = native_test();
        let mut handle = super::LocalEmbedder::new("all-minilm-l6-v2").unwrap();
        let mut query = super::LocalEmbedder::new_for_query("all-MiniLM-L6-v2").unwrap();
        let corpus = fixture_corpus();
        let expected = bits(handle.embed(&corpus).unwrap());
        {
            let mut resident = handle.shared.lock().unwrap();
            let last_used = resident.last_used;
            resident.release_if_idle(
                last_used + super::MODEL_IDLE_TTL - std::time::Duration::from_nanos(1),
            );
            assert_eq!(
                super::session_memory().sessions,
                2,
                "released before the idle deadline"
            );
            resident.release_if_idle(last_used + super::MODEL_IDLE_TTL);
        }
        assert_eq!(
            super::session_memory().sessions,
            1,
            "idle build must unload without releasing the warm query session"
        );
        {
            let mut resident = query.shared.lock().unwrap();
            let after_idle = resident.last_used + super::MODEL_IDLE_TTL * 2;
            resident.release_if_idle(after_idle);
            assert!(resident.model.is_some(), "query lease lost its warm model");
        }
        assert_eq!(bits(query.embed(&corpus).unwrap()), expected);
        assert_eq!(bits(handle.embed(&corpus).unwrap()), expected);
        assert_eq!(super::session_memory().sessions, 2);
        drop((handle, query));
        assert_eq!(super::session_memory().sessions, 0);
        assert_eq!(super::session_memory().model_bytes, 0);
    }

    #[test]
    #[ignore = "requires cached MiniLM and ONNX Runtime; run explicitly with ORT_DYLIB_PATH"]
    fn local_embedding_query_completes_with_build_gate_held() {
        let _serial = native_test();
        let build = super::LocalEmbedder::new("all-MiniLM-L6-v2").unwrap();
        // Hold the exact mutex used for a whole indexing inference. Query
        // progress must not depend on releasing this gate or on scheduler luck.
        let build_gate = build.shared.lock().unwrap();
        let query = super::LocalEmbedder::new_for_query("all-MiniLM-L6-v2").unwrap();
        assert!(
            query.shared.try_lock().is_ok(),
            "query inference is blocked by the held build gate"
        );
        let config = crate::config::SemanticBackendConfig {
            query_timeout_ms: 30_000,
            ..Default::default()
        };
        let mut model =
            crate::semantic_index::SemanticEmbeddingModel::from_config_for_query(&config).unwrap();
        assert_eq!(
            model.embed(vec!["query provider".into()]).unwrap()[0].len(),
            384
        );
        let vector = model
            .embed_query_cached(
                "query worker",
                crate::semantic_index::QueryBudget::from_config(&config),
            )
            .unwrap();
        assert_eq!(vector.len(), 384);
        let mut refresh_model =
            crate::semantic_index::SemanticEmbeddingModel::from_config(&config).unwrap();
        let vector = refresh_model
            .embed_query_cached(
                "parent-folder query",
                crate::semantic_index::QueryBudget::from_config(&config),
            )
            .unwrap();
        assert_eq!(vector.len(), 384);
        drop(build_gate);
        drop((model, refresh_model, query, build));
        wait_for_sessions(0);
    }

    #[test]
    fn empty_fastembed_and_home_rungs_are_unset_with_an_injected_lookup() {
        let empty = std::ffi::OsString::new();
        let cache = embedding_cache_dir_from(
            |name| match name {
                "FASTEMBED_CACHE_DIR" | "HOME" => Some(empty.clone()),
                "USERPROFILE" => Some(std::ffi::OsString::from("/profile")),
                _ => None,
            },
            None,
        );
        assert_eq!(
            cache,
            Some(std::path::PathBuf::from("/profile/.cache/fastembed"))
        );
        assert_eq!(embedding_cache_dir_from(|_| None, None), None);
    }

    #[test]
    fn absolute_xdg_cache_home_outranks_home_and_a_relative_one_is_ignored() {
        let xdg = if cfg!(windows) {
            "C:\\xdg-cache"
        } else {
            "/xdg-cache"
        };
        let lookup = |xdg_value: &'static str| {
            move |name: &str| match name {
                "XDG_CACHE_HOME" => Some(std::ffi::OsString::from(xdg_value)),
                "HOME" => Some(std::ffi::OsString::from("/home/user")),
                _ => None,
            }
        };
        assert_eq!(
            embedding_cache_dir_from(lookup(xdg), None),
            Some(std::path::Path::new(xdg).join("fastembed"))
        );
        assert_eq!(
            embedding_cache_dir_from(lookup("relative-cache"), None),
            Some(std::path::PathBuf::from("/home/user/.cache/fastembed"))
        );
        assert_eq!(
            embedding_cache_dir_from(
                |name| match name {
                    "FASTEMBED_CACHE_DIR" => Some(std::ffi::OsString::from("/models")),
                    "XDG_CACHE_HOME" => Some(std::ffi::OsString::from(xdg)),
                    _ => None,
                },
                None,
            ),
            Some(std::path::PathBuf::from("/models")),
            "an explicit FASTEMBED_CACHE_DIR still wins"
        );
    }

    fn minilm_like_tokenizer_json() -> Vec<u8> {
        serde_json::json!({
            "version": "1.0",
            "truncation": {
                "direction": "Right",
                "max_length": MINILM_MAX_LENGTH,
                "strategy": "LongestFirst",
                "stride": 0
            },
            "padding": null,
            "added_tokens": [
                {"id": 0, "content": "[PAD]", "single_word": false, "lstrip": false, "rstrip": false, "normalized": false, "special": true},
                {"id": 1, "content": "[CLS]", "single_word": false, "lstrip": false, "rstrip": false, "normalized": false, "special": true},
                {"id": 2, "content": "[SEP]", "single_word": false, "lstrip": false, "rstrip": false, "normalized": false, "special": true},
                {"id": 3, "content": "[UNK]", "single_word": false, "lstrip": false, "rstrip": false, "normalized": false, "special": true}
            ],
            "normalizer": {
                "type": "BertNormalizer",
                "clean_text": true,
                "handle_chinese_chars": true,
                "strip_accents": null,
                "lowercase": true
            },
            "pre_tokenizer": {"type": "BertPreTokenizer"},
            "post_processor": {"type": "BertProcessing", "sep": ["[SEP]", 2], "cls": ["[CLS]", 1]},
            "decoder": null,
            "model": {
                "type": "WordPiece",
                "unk_token": "[UNK]",
                "continuing_subword_prefix": "##",
                "max_input_chars_per_word": 100,
                "vocab": {
                    "[PAD]": 0,
                    "[CLS]": 1,
                    "[SEP]": 2,
                    "[UNK]": 3,
                    "hello": 4,
                    "world": 5,
                    "!": 6,
                    "cafe": 7,
                    "naive": 8,
                    "##ly": 9
                }
            }
        })
        .to_string()
        .into_bytes()
    }

    fn assert_load_encode_parity(tokenizer: Tokenizer) {
        let ascii = tokenizer.encode("Hello WORLD!", true).unwrap();
        assert_eq!(ascii.get_ids(), &[1, 4, 5, 6, 2]);

        let unicode = tokenizer.encode("Café naïvely", true).unwrap();
        assert_eq!(unicode.get_ids(), &[1, 7, 8, 9, 2]);

        let long_text = std::iter::repeat("hello")
            .take(MINILM_MAX_LENGTH + 20)
            .collect::<Vec<_>>()
            .join(" ");
        let long = tokenizer.encode(long_text.as_str(), true).unwrap();
        let ids = long.get_ids();
        assert_eq!(ids.len(), MINILM_MAX_LENGTH);
        assert_eq!(ids.first(), Some(&1));
        assert_eq!(ids.last(), Some(&2));
        assert!(ids[1..MINILM_MAX_LENGTH - 1].iter().all(|id| *id == 4));
    }

    #[test]
    fn cgroup_cpu_quota_parsing_and_thread_derivation_cover_v2_v1_and_absence() {
        assert_eq!(
            parse_cgroup_v2_cpu_max("max 100000\n"),
            CgroupCpuQuota::Unlimited
        );
        assert_eq!(
            parse_cgroup_v2_cpu_max("200000 100000\n"),
            CgroupCpuQuota::Limited(2)
        );
        assert_eq!(
            parse_cgroup_v1_cpu_quota("-1\n", "100000\n"),
            CgroupCpuQuota::Unlimited
        );
        assert_eq!(
            parse_cgroup_v1_cpu_quota("200000\n", "100000\n"),
            CgroupCpuQuota::Limited(2)
        );

        let v2_limited = derive_intra_threads(64, Some("200000 100000"), None, None);
        assert_eq!(v2_limited.threads, 2);
        assert_eq!(v2_limited.source, "quota");

        let v1_limited = derive_intra_threads(64, None, Some("200000"), Some("100000"));
        assert_eq!(v1_limited.threads, 2);
        assert_eq!(v1_limited.source, "quota");

        let v2_unlimited = derive_intra_threads(64, Some("max 100000"), None, None);
        assert_eq!(v2_unlimited.threads, 8);
        assert_eq!(v2_unlimited.source, "cap");
        assert_eq!(v2_unlimited.quota_threads, None);

        let v1_unlimited = derive_intra_threads(64, None, Some("-1"), Some("100000"));
        assert_eq!(v1_unlimited.threads, 8);
        assert_eq!(v1_unlimited.source, "cap");
        assert_eq!(v1_unlimited.quota_threads, None);

        let absent = derive_intra_threads(64, None, None, None);
        assert_eq!(absent.threads, 8);
        assert_eq!(absent.source, "cap");
        assert_eq!(absent.quota_threads, None);
    }

    #[test]
    fn tokenizers_slim_features_load_and_encode_minilm_wordpiece() {
        let json = minilm_like_tokenizer_json();

        assert_load_encode_parity(Tokenizer::from_bytes(&json).unwrap());

        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(&json).unwrap();
        file.flush().unwrap();
        assert_load_encode_parity(Tokenizer::from_file(file.path()).unwrap());
    }
}
