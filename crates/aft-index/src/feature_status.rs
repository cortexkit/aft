//! Observed status of the three background indexes (trigram, semantic,
//! callgraph).
//!
//! Every surface that reports index state (the setup plan, doctor and the tool
//! consumers such as grep, aft_search, aft_callgraph, inspect and zoom) reads it
//! through [`observed_index_status`], so they agree on the effective state and
//! on the named cause when an enabled index cannot be used.
//!
//! Observation is passive: it only reads what the runtime already holds and
//! never starts, reloads or retries a build.

use serde_json::{json, Value};

use crate::data_layer::host::IndexHost;
use crate::data_layer::status::{MeaningOff, SemanticIndexStatus};
use crate::read_policy::ReadPolicy;
use crate::root_identity::key::GIT_IDENTITY_UNAVAILABLE_REASON;

/// One background index.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IndexPlane {
    Trigram,
    Semantic,
    Callgraph,
}

impl IndexPlane {
    pub const ALL: [IndexPlane; 3] = [
        IndexPlane::Trigram,
        IndexPlane::Semantic,
        IndexPlane::Callgraph,
    ];

    /// The canonical config path of the plane's switch.
    pub const fn config_path(self) -> &'static str {
        match self {
            IndexPlane::Trigram => "indexes.trigram",
            IndexPlane::Semantic => "indexes.semantic",
            IndexPlane::Callgraph => "indexes.callgraph",
        }
    }

    /// Short plane name used as the key in consumer payloads.
    pub const fn as_str(self) -> &'static str {
        match self {
            IndexPlane::Trigram => "trigram",
            IndexPlane::Semantic => "semantic",
            IndexPlane::Callgraph => "callgraph",
        }
    }

    /// Whether the resolved configuration turns this index on.
    pub fn enabled_in(self, config: &crate::config::Config) -> bool {
        match self {
            IndexPlane::Trigram => config.indexes.trigram,
            IndexPlane::Semantic => config.indexes.semantic,
            IndexPlane::Callgraph => config.indexes.callgraph,
        }
    }
}

/// Effective feature state shared by setup, doctor and consumers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IndexEffective {
    /// Resolved configuration turns the index off, the root is not indexed,
    /// or this computer has no usable model for search by meaning.
    Off,
    /// Enabled and a build is in progress; not yet usable.
    Building,
    /// Enabled and usable.
    Ready,
    /// Enabled but not usable; the observation names the cause.
    Unavailable,
}

impl IndexEffective {
    pub const fn as_str(self) -> &'static str {
        match self {
            IndexEffective::Off => "off",
            IndexEffective::Building => "building",
            IndexEffective::Ready => "ready",
            IndexEffective::Unavailable => "unavailable",
        }
    }
}

/// Named causes carried in `unavailable_reason`.
pub mod cause {
    /// The index is enabled but this runtime has not observed it yet (no build
    /// has started, or the caller has no engine runtime at all).
    pub const RUNTIME_NOT_OBSERVED: &str = "runtime_not_observed";
    /// The project root is the user's home directory; heavy indexes never run
    /// there.
    pub const HOME_ROOT: &str = "home_root";
    /// The root is too broad for watching or project-wide indexing.
    pub const ROOT_TOO_BROAD: &str = "root_too_broad";
    /// The root's artifact identity is not settled yet: aft.db was busy when
    /// it was bound (retried in the background until the database is free).
    pub const IDENTITY_PROVISIONAL: &str = "identity_provisional";
    /// Git could not determine the root's artifact identity.
    pub const GIT_IDENTITY_UNAVAILABLE: &str = "git_identity_unavailable";
    /// The configured embedding backend is currently unreachable.
    pub const SEMANTIC_BACKEND_UNAVAILABLE: &str = "semantic_backend_unavailable";
    /// The local embedding backend needs an ONNX Runtime that AFT cannot
    /// provide on this platform, and no other backend is configured.
    pub const SEMANTIC_PLATFORM_UNSUPPORTED: &str = "semantic_platform_unsupported";
    /// The local embedding backend could not load an ONNX Runtime on a
    /// platform where one can be installed.
    pub const ONNX_RUNTIME_UNAVAILABLE: &str = "onnx_runtime_unavailable";
    /// The semantic build failed for another reason.
    pub const SEMANTIC_BUILD_FAILED: &str = "semantic_build_failed";
    /// No session has the project open and it has no saved semantic index, so
    /// AFT does not build one (see `semantic_admission`).
    pub const SEMANTIC_NOT_OPENED: &str = "not_opened";
    /// The callgraph builder was suspended after repeated build deaths.
    /// The callgraph build was refused for this configure generation.
    pub const CALLGRAPH_BUILD_DENIED: &str = "callgraph_build_denied";
    /// A read-only checkout (a linked worktree) shares a callgraph store that
    /// the main checkout has not built yet.
    pub const READ_ONLY_STORE_NOT_BUILT: &str = "read_only_store_not_built";
    /// The index's on-disk artifact (or the storage root's reader floor)
    /// needs a newer AFT build. The reported reason is the full refusal text,
    /// which starts with this code and names the artifact and versions.
    pub const STORAGE_REQUIRES_NEWER_READER: &str = crate::persisted_format::CODE;
}

/// Observed state of one index plane and its named cause, if any. A disk
/// pause can coexist with a ready older publication.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexObservation {
    pub effective: IndexEffective,
    pub unavailable_reason: Option<String>,
}

impl IndexObservation {
    pub fn off() -> Self {
        Self {
            effective: IndexEffective::Off,
            unavailable_reason: None,
        }
    }

    pub fn ready() -> Self {
        Self {
            effective: IndexEffective::Ready,
            unavailable_reason: None,
        }
    }

    /// Search by meaning on a computer that has no usable model for it.
    pub fn meaning_off(off: MeaningOff) -> Self {
        Self {
            effective: IndexEffective::Off,
            unavailable_reason: Some(off.code().into()),
        }
    }

    /// Why this computer cannot search by meaning, when that is what was
    /// observed.
    pub fn meaning_off_reason(&self) -> Option<MeaningOff> {
        if self.effective != IndexEffective::Off {
            return None;
        }
        let code = self.unavailable_reason.as_deref()?;
        MeaningOff::ALL.into_iter().find(|off| off.code() == code)
    }

    pub fn building() -> Self {
        Self {
            effective: IndexEffective::Building,
            unavailable_reason: None,
        }
    }

    pub fn unavailable(cause: impl Into<String>) -> Self {
        Self {
            effective: IndexEffective::Unavailable,
            unavailable_reason: Some(cause.into()),
        }
    }

    pub fn is_ready(&self) -> bool {
        self.effective == IndexEffective::Ready
    }

    #[doc(hidden)]
    pub fn disk_paused(&self) -> bool {
        self.unavailable_reason.as_deref() == Some(crate::data_layer::surfaces::reason::DISK_FULL)
    }

    #[doc(hidden)]
    pub fn git_identity_unavailable(&self) -> bool {
        self.unavailable_reason
            .as_deref()
            .is_some_and(is_git_identity_unavailable)
    }

    #[doc(hidden)]
    pub fn readiness_label(&self) -> String {
        match self.effective {
            _ if self.disk_paused() => "paused (disk full)".into(),
            IndexEffective::Unavailable
                if self.unavailable_reason.as_deref() == Some(cause::SEMANTIC_NOT_OPENED) =>
            {
                crate::semantic_admission::NOT_OPENED_LABEL.into()
            }
            IndexEffective::Unavailable => format!(
                "unavailable: {}",
                self.unavailable_reason.as_deref().unwrap_or("unknown")
            ),
            IndexEffective::Off => self.unavailable_reason.as_deref().map_or_else(
                || "unavailable: disabled".into(),
                |reason| format!("off: {reason}"),
            ),
            _ => self.effective.as_str().into(),
        }
    }

    /// The `{status, reason}` object consumers embed in their responses. In
    /// Consumer payloads report the observed cause, including a write pause
    /// while an older index serves. They do not explain how the index was configured.
    pub fn consumer_json(&self) -> Value {
        let mut json = json!({
            "status": self.effective.as_str(),
            "reason": self.unavailable_reason,
        });
        if self.disk_paused() {
            json["error"] = json!(crate::view_disk_full::MESSAGE);
        }
        json
    }
}

/// Observation for a caller without an engine runtime (standalone CLI): a
/// resolved-off index is off, an enabled one is `runtime_not_observed`.
pub fn unobserved_index_status(enabled: bool) -> IndexObservation {
    if enabled {
        IndexObservation::unavailable(cause::RUNTIME_NOT_OBSERVED)
    } else {
        IndexObservation::off()
    }
}

/// Current observed status of `plane` in this engine runtime.
///
/// A resolved-off index is `off` regardless of backend support or whether it
/// was ever observed. A safety-disabled root reports `off` with its cause.
/// An enabled index is `ready` or `building` when the
/// runtime holds that state, otherwise `unavailable` with a named cause
/// (`runtime_not_observed` when nothing has been observed yet).
pub fn observed_index_status(
    ctx: &dyn IndexHost,
    policy: &dyn ReadPolicy,
    plane: IndexPlane,
) -> IndexObservation {
    if policy.root_too_broad() {
        return IndexObservation {
            effective: IndexEffective::Off,
            unavailable_reason: Some(cause::ROOT_TOO_BROAD.into()),
        };
    }
    if let Some(reason) = ctx.cache_unavailable_reason() {
        return IndexObservation::unavailable(aft_db::root_cache::cache_status_code(&reason));
    }
    // Configure forces every index off for a HOME root (degraded mode). That
    // is not the user's resolved choice, so report it as unavailable with its
    // cause rather than as configured off.
    if policy.is_home_root() {
        return IndexObservation::unavailable(cause::HOME_ROOT);
    }
    if let Some(reason) = ctx.artifact_identity_provisional_reason() {
        if is_git_identity_unavailable(&reason) {
            return if plane.enabled_in(&ctx.config()) {
                IndexObservation::unavailable(reason)
            } else {
                IndexObservation::off()
            };
        }
        return IndexObservation::unavailable(cause::IDENTITY_PROVISIONAL);
    }
    if !plane.enabled_in(&ctx.config()) {
        return IndexObservation::off();
    }
    // A newer build's artifact is refused rather than rebuilt, so nothing
    // will ever make the index usable in this build: name that as the cause
    // instead of whatever state the refused load left behind.
    if let Some(refusal) = storage_refusal(ctx, plane) {
        return IndexObservation::unavailable(refusal.to_string());
    }
    match plane {
        IndexPlane::Trigram => observe_trigram(ctx),
        IndexPlane::Semantic => observe_semantic(ctx),
        IndexPlane::Callgraph => observe_callgraph(ctx),
    }
}

#[doc(hidden)]
pub fn is_git_identity_unavailable(reason: &str) -> bool {
    reason.starts_with(GIT_IDENTITY_UNAVAILABLE_REASON)
}

#[doc(hidden)]
pub fn git_identity_unavailable_reason(ctx: &dyn IndexHost) -> Option<String> {
    ctx.artifact_identity_provisional_reason()
        .filter(|reason| is_git_identity_unavailable(reason))
}

fn observe_callgraph(ctx: &dyn IndexHost) -> IndexObservation {
    observe_store_plane(crate::data_layer::surfaces::report(ctx).map(|report| report.callgraph))
}

/// The recorded refusal, if any, of this root's artifact for `plane`: its own
/// file written by a newer build, or the storage root's reader floor. Passive:
/// consults only what readers and the startup floor check already recorded.
pub fn storage_refusal(
    ctx: &dyn IndexHost,
    plane: IndexPlane,
) -> Option<crate::persisted_format::UnsupportedPersistedFormat> {
    use crate::persisted_format::{refusal_covering, PersistedStore};
    let storage = ctx.cache_dir();
    let key = ctx
        .canonical_cache_root_opt()
        .and_then(|root| ctx.cached_artifact_cache_key(&root));
    // Without a key only a floor refusal (scoped to the whole storage root)
    // can match the plane's directory.
    let under = |dir: &str| match key.as_deref() {
        Some(key) => storage.join(dir).join(key),
        None => storage.join(dir),
    };
    let candidates = match plane {
        IndexPlane::Trigram => vec![(
            PersistedStore::SearchIndex,
            under("index").join("cache.bin"),
        )],
        IndexPlane::Semantic => {
            let path = under("semantic").join("semantic.bin");
            vec![
                (PersistedStore::SemanticIndex, path.clone()),
                (PersistedStore::SemanticSegment, path),
            ]
        }
        IndexPlane::Callgraph => vec![(PersistedStore::CallgraphStore, under("callgraph"))],
    };
    candidates
        .into_iter()
        .find_map(|(store, path)| refusal_covering(store, &path))
}

// Observation takes locks with `try_*` only: a caller may already hold an
// index lock (or a writer may be swapping the index), and reporting must never
// wait on or deadlock against index work. A lock held for writing means the
// index is being replaced or updated, which reports as building.

fn observe_trigram(ctx: &dyn IndexHost) -> IndexObservation {
    observe_store_plane(crate::data_layer::surfaces::report(ctx).map(|report| report.text))
}

fn observe_store_plane(
    plane: Option<crate::data_layer::surfaces::PlaneReport>,
) -> IndexObservation {
    use crate::data_layer::surfaces::reason::{COMPARE_FAILED, DISK_FULL};
    use crate::data_layer::surfaces::{PlaneReport, BUILDING, READY};
    match plane {
        Some(PlaneReport {
            status: READY,
            reason: Some(DISK_FULL),
            ..
        }) => IndexObservation {
            effective: IndexEffective::Ready,
            unavailable_reason: Some(DISK_FULL.into()),
        },
        Some(PlaneReport { status: READY, .. }) => IndexObservation::ready(),
        Some(PlaneReport {
            status: BUILDING, ..
        }) => IndexObservation::building(),
        Some(PlaneReport {
            reason: Some(reason @ (DISK_FULL | COMPARE_FAILED)),
            ..
        }) => IndexObservation::unavailable(reason),
        _ => IndexObservation::unavailable(cause::RUNTIME_NOT_OBSERVED),
    }
}

fn observe_semantic(ctx: &dyn IndexHost) -> IndexObservation {
    // With the data layer on, its meaning plane serves the lane: ready while
    // it serves (a partial answer says so itself), and otherwise as its fill
    // stands, whatever today's index status reads.
    if let Some(data) = crate::data_layer::meaning_query::DataSemantic::probe(ctx) {
        if let crate::data_layer::meaning_query::DataSemantic::Serving(meaning) = &data {
            if meaning
                .failure()
                .is_some_and(crate::view_disk_full::is_message)
            {
                return IndexObservation {
                    effective: IndexEffective::Ready,
                    unavailable_reason: Some(crate::data_layer::surfaces::reason::DISK_FULL.into()),
                };
            }
            if let Some(off) = meaning.off() {
                return IndexObservation::meaning_off(off);
            }
        }
        return match data.status() {
            SemanticIndexStatus::Off(off) => IndexObservation::meaning_off(off),
            SemanticIndexStatus::Failed(message) if crate::view_disk_full::is_message(&message) => {
                IndexObservation::unavailable(crate::data_layer::surfaces::reason::DISK_FULL)
            }
            SemanticIndexStatus::Failed(message) => {
                IndexObservation::unavailable(semantic_failure_cause(ctx, &message))
            }
            _ if ctx
                .try_semantic_backend_health_snapshot()
                .is_some_and(|health| !health.available) =>
            {
                IndexObservation::unavailable(cause::SEMANTIC_BACKEND_UNAVAILABLE)
            }
            SemanticIndexStatus::Ready { .. } => IndexObservation::ready(),
            SemanticIndexStatus::Disabled => IndexObservation::off(),
            SemanticIndexStatus::Building { .. } => IndexObservation::building(),
        };
    }
    let Some(status) = ctx.try_semantic_index_status() else {
        return IndexObservation::building();
    };
    if let SemanticIndexStatus::Failed(message) = &status {
        return IndexObservation::unavailable(semantic_failure_cause(ctx, message));
    }
    if let SemanticIndexStatus::Off(off) = &status {
        return IndexObservation::meaning_off(*off);
    }
    if ctx
        .try_semantic_backend_health_snapshot()
        .is_some_and(|health| !health.available)
    {
        return IndexObservation::unavailable(cause::SEMANTIC_BACKEND_UNAVAILABLE);
    }
    let Some(resident) = ctx.try_semantic_index_resident() else {
        return IndexObservation::building();
    };
    match status {
        SemanticIndexStatus::Ready { .. } if resident => IndexObservation::ready(),
        SemanticIndexStatus::Building { .. } => IndexObservation::building(),
        _ if ctx.semantic_build_in_progress() => IndexObservation::building(),
        _ => IndexObservation::unavailable(cause::RUNTIME_NOT_OBSERVED),
    }
}

#[doc(hidden)]
pub fn disk_pause_detail(ctx: &dyn IndexHost) -> Option<String> {
    let report = crate::data_layer::surfaces::report(ctx)?;
    if report.text.reason == Some(crate::data_layer::surfaces::reason::DISK_FULL)
        || report.callgraph.reason == Some(crate::data_layer::surfaces::reason::DISK_FULL)
    {
        return Some(crate::view_disk_full::MESSAGE.into());
    }
    let meaning = crate::data_layer::meaning_query::DataSemantic::probe(ctx)?;
    match meaning {
        crate::data_layer::meaning_query::DataSemantic::Serving(meaning) => meaning
            .failure()
            .filter(|error| crate::view_disk_full::is_message(error))
            .map(str::to_owned),
        _ => None,
    }
}

/// Classify a failed semantic build into a named cause.
pub fn semantic_failure_cause(ctx: &dyn IndexHost, message: &str) -> &'static str {
    if let Some(reason) = ctx.cache_unavailable_reason() {
        return aft_db::root_cache::cache_status_code(&reason);
    }
    if message.contains(aft_db::root_cache::CACHE_DIR_BUSY) {
        return aft_db::root_cache::CACHE_DIR_BUSY;
    }
    if message.contains(aft_db::root_cache::CACHE_DIR_UNAVAILABLE) {
        return aft_db::root_cache::CACHE_DIR_UNAVAILABLE;
    }
    if crate::semantic_admission::is_not_opened_status(message) {
        return cause::SEMANTIC_NOT_OPENED;
    }
    let local_backend = matches!(
        ctx.config().semantic.backend,
        crate::config::SemanticBackend::Fastembed
    );
    if local_backend && crate::semantic_index::is_onnx_runtime_unavailable(message) {
        if local_semantic_platform_supported() {
            cause::ONNX_RUNTIME_UNAVAILABLE
        } else {
            cause::SEMANTIC_PLATFORM_UNSUPPORTED
        }
    } else {
        cause::SEMANTIC_BUILD_FAILED
    }
}

/// Whether AFT can provide an ONNX Runtime for the local embedding backend on
/// the platform this binary was built for. Mirrors the download table in
/// packages/aft-bridge/src/onnx-runtime.ts (`ORT_PLATFORM_MAP`, with Windows
/// arm64 served by the x64 runtime); a change there must be mirrored here.
pub const fn local_semantic_platform_supported() -> bool {
    cfg!(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "linux", target_arch = "aarch64"),
        all(target_os = "windows", target_arch = "x86_64"),
        all(target_os = "windows", target_arch = "aarch64"),
    ))
}

/// Translate the result of a callgraph store request into the plane's
/// observation, so a consumer that already asked for the store reports the
/// same state it acted on.
pub fn callgraph_access_observation(
    ctx: &dyn IndexHost,
    policy: &dyn ReadPolicy,
    access: &crate::callgraph_store::access::CallgraphStoreAccess,
) -> IndexObservation {
    use crate::callgraph_store::access::CallgraphStoreAccess;
    match access {
        CallgraphStoreAccess::Off => IndexObservation::off(),
        CallgraphStoreAccess::Building => IndexObservation::building(),
        CallgraphStoreAccess::Error(error) if error.is_transient_lock_contention() => {
            IndexObservation::building()
        }
        CallgraphStoreAccess::Unavailable | CallgraphStoreAccess::Error(_) => {
            match observed_index_status(ctx, policy, IndexPlane::Callgraph) {
                observation if observation.effective == IndexEffective::Unavailable => observation,
                _ => IndexObservation::unavailable(cause::RUNTIME_NOT_OBSERVED),
            }
        }
    }
}

/// Observe the call graph for a query that needs a current answer.
///
/// Published view databases are opened without waiting. SQLite busy or locked
/// errors during that open describe temporary contention, so consumers should
/// ask again instead of reporting that the graph is unavailable.
pub fn observe_callgraph_query(ctx: &dyn IndexHost, policy: &dyn ReadPolicy) -> IndexObservation {
    observe_callgraph_query_with_contention(ctx, policy).0
}

/// Observe the current call-graph lane without opening a retired view database.
pub fn observe_callgraph_query_with_contention(
    ctx: &dyn IndexHost,
    policy: &dyn ReadPolicy,
) -> (IndexObservation, bool) {
    (
        observed_index_status(ctx, policy, IndexPlane::Callgraph),
        false,
    )
}
