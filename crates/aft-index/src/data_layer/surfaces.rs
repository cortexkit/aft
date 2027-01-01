//! The data layer on AFT's status surfaces.
//!
//! With the data layer on, the status tool and its pushes, daemon health,
//! the memory census, zoom's call-graph status, and the `aft warmup` and
//! `aft index` commands describe the root's checkout in the data layer for
//! the planes it serves: text (grep and glob) and the call graph. The status
//! tool's `semantic_index` describes the checkout's meaning plane once a
//! search or a configure has given it the root's semantic configuration:
//! ready only when every file it applies to is filled. With the data layer
//! off, nothing here runs and every surface reports today's stores.
//!
//! Reading status never binds a checkout, since binding starts a build: a
//! root that nothing has queried yet reports its planes off, with the
//! reason `not_bound`, and counts as settled.
//!
//! The runtime resolves recorded edits into the call graph lazily, so a
//! published call graph with edits waiting is the normal state: it reports
//! ready, with the waiting edits counted, never building.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::{json, Value};

use super::checkout::{
    refusal_message, CheckoutMemory, CheckoutStatus, CheckoutView, DataError, EngineMemory,
    PlaneStatus, COMPARE_STAGE, INDEX_STORE,
};
use super::runtime::{DataCheckout, DataFailure};
use crate::data_layer::host::IndexHost;
use crate::data_layer::status::{MeaningOff, SemanticFillHealth, SemanticHealthComponentSnapshot};
use crate::feature_status::cause::GIT_IDENTITY_UNAVAILABLE;
use crate::memory::MemoryEstimate;
use aft_store::family::NewerFormat;

/// A plane's state on the status surfaces, in the words the consumers of
/// `feature_status` already use.
#[doc(hidden)]
pub const OFF: &str = "off";
#[doc(hidden)]
pub const BUILDING: &str = "building";
#[doc(hidden)]
pub const READY: &str = "ready";
#[doc(hidden)]
pub const UNAVAILABLE: &str = "unavailable";

/// Why a plane is off or unavailable.
#[doc(hidden)]
pub mod reason {
    /// Nothing has queried the root yet, so its checkout is not bound and
    /// nothing is built.
    #[doc(hidden)]
    pub const NOT_BOUND: &str = "not_bound";
    /// The family store could not be opened for the checkout.
    #[doc(hidden)]
    pub const BIND_FAILED: &str = "bind_failed";
    /// The checkout's build failed.
    #[doc(hidden)]
    pub const BUILD_FAILED: &str = "build_failed";
    /// Resolving the edits recorded since the publication failed.
    #[doc(hidden)]
    pub const REFRESH_FAILED: &str = "refresh_failed";
    /// Comparing the checkout's files with the index failed, so changes may
    /// be missing.
    pub const COMPARE_FAILED: &str = "compare_failed";
    /// Another process held the family store's writer past the wait.
    #[doc(hidden)]
    pub const STORE_BUSY: &str = "store_busy";
    /// The store's disk has less free space than AFT's floor, so nothing
    /// new is written; the error is the approved pause sentence.
    #[doc(hidden)]
    pub const DISK_FULL: &str = "disk_full";
    /// A newer build wrote a file of the family store in a format version
    /// above what this build reads, so the store is refused; the error is
    /// the refusal message. The same code today's stores use for theirs.
    #[doc(hidden)]
    pub const REQUIRES_NEWER_READER: &str = crate::persisted_format::CODE;
    /// Configure leaves the root unindexed: it is too broad to index (a
    /// filesystem or volume root), or it is the home folder.
    #[doc(hidden)]
    pub const ROOT_TOO_BROAD: &str = crate::feature_status::cause::ROOT_TOO_BROAD;
    #[doc(hidden)]
    pub const HOME_ROOT: &str = crate::feature_status::cause::HOME_ROOT;
}

/// This root's checkout in the data layer, as a status read finds it.
pub enum DataCheckoutProbe {
    /// Nothing has bound it.
    NotBound,
    /// A bind is in progress (it scans the checkout), or the handle's slot
    /// is briefly held.
    Binding,
    /// The last bind failed, with the error.
    BindFailed(DataError),
    /// The root is never bound; see [`Withheld`].
    Withheld(Withheld),
    Bound(Arc<DataCheckout>),
}

/// Why a root's checkout is never bound in the data layer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Withheld {
    /// The root is a filesystem, volume or drive root.
    TooBroad,
    /// The root is the home folder.
    Home,
    /// Git could not identify the repository that owns the index store.
    GitIdentity(String),
    /// The text and call-graph indexes are both switched off.
    IndexesOff,
}

/// One plane as status, health and zoom report it.
#[derive(Clone, Debug, PartialEq, Eq)]
#[doc(hidden)]
pub struct PlaneReport {
    /// [`OFF`], [`BUILDING`], [`READY`] or [`UNAVAILABLE`].
    pub status: &'static str,
    /// Why the plane is off or unavailable; see [`reason`].
    pub(crate) reason: Option<&'static str>,
    /// The failure's error text, when a failure made it unavailable.
    pub(crate) error: Option<String>,
}

impl PlaneReport {
    const fn of(status: &'static str) -> Self {
        Self {
            status,
            reason: None,
            error: None,
        }
    }

    fn because(status: &'static str, reason: &'static str, error: Option<String>) -> Self {
        Self {
            status,
            reason: Some(reason),
            error,
        }
    }

    fn failed(failure: &DataFailure) -> Self {
        let reason = if failure.refusal.is_some() {
            reason::REQUIRES_NEWER_READER
        } else if crate::view_disk_full::is_message(&failure.error) {
            reason::DISK_FULL
        } else if failure.busy {
            reason::STORE_BUSY
        } else if failure.stage == "refresh" {
            reason::REFRESH_FAILED
        } else if failure.stage == COMPARE_STAGE {
            reason::COMPARE_FAILED
        } else {
            reason::BUILD_FAILED
        };
        Self::because(UNAVAILABLE, reason, Some(failure.error.clone()))
    }

    /// `{status, reason?, error?}`.
    fn to_json(&self) -> Value {
        let mut value = json!({ "status": self.status });
        if let Some(reason) = self.reason {
            value["reason"] = json!(reason);
        }
        if let Some(error) = &self.error {
            value["error"] = json!(error);
        }
        value
    }
}

/// How a root's checkout stands in the data layer, for every status
/// surface.
#[derive(Clone, Debug)]
#[doc(hidden)]
pub struct DataStoreReport {
    pub(crate) skipped_folders: usize,
    pub(crate) skipped_folder_note: Option<String>,
    pub text: PlaneReport,
    #[doc(hidden)]
    pub callgraph: PlaneReport,
    /// Paths of the checkout as last published; `None` before anything is.
    #[doc(hidden)]
    pub files: Option<usize>,
    /// While the text plane is building over a publication: paths whose
    /// text it has indexed.
    pub(crate) indexed_files: Option<usize>,
    /// Edits recorded since the publication that the call graph has not
    /// resolved yet. The graph answers meanwhile; an exact reader waits for
    /// them.
    #[doc(hidden)]
    pub pending_edits: usize,
    /// Files in a parsed language that the call graph does not cover,
    /// because extracting them failed.
    pub(crate) unparsed_files: usize,
    /// The last build or refresh that failed, until one succeeds; kept even
    /// while an older publication still serves.
    pub(crate) failure: Option<DataFailure>,
    /// The family-store file a newer build wrote, when the last bind, build
    /// or refresh refused it; status lists it among its storage refusals.
    #[doc(hidden)]
    pub refusal: Option<NewerFormat>,
    /// The family store's folder, for its disk use.
    pub(crate) family_dir: Option<PathBuf>,
    disk_measurement: Option<Arc<DiskMeasurement>>,
    /// Meaning search's plane: the status tool's and each root's health
    /// `semantic_index`. `None` while semantic search is off for the
    /// checkout, or before anything gave it the root's semantic
    /// configuration; today's index then reports.
    #[doc(hidden)]
    pub meaning: Option<MeaningReport>,
    pub document_meaning: Option<super::runtime::DocumentProgress>,
}

impl DataStoreReport {
    fn both(plane: PlaneReport) -> Self {
        Self {
            skipped_folders: 0,
            skipped_folder_note: None,
            text: plane.clone(),
            callgraph: plane,
            files: None,
            indexed_files: None,
            pending_edits: 0,
            unparsed_files: 0,
            failure: None,
            refusal: None,
            family_dir: None,
            disk_measurement: None,
            meaning: None,
            document_meaning: None,
        }
    }

    #[doc(hidden)]
    pub fn meaning_health(
        &self,
        backend_available: bool,
    ) -> Option<SemanticHealthComponentSnapshot> {
        let meaning = self.meaning.as_ref()?;
        // A Git identity failure prevents meaning search before it can reach the backend.
        (backend_available || matches!(meaning.plane, MeaningPlane::GitIdentityUnavailable(_)))
            .then(|| meaning.health())
    }

    /// The status tool's `search_index` object.
    pub(crate) fn search_index_json(&self) -> Value {
        let mut value = self.text.to_json();
        if let Some(files) = self.files {
            value["files"] = json!(files);
        }
        if let Some(indexed) = self.indexed_files {
            value["indexed_files"] = json!(indexed);
        }
        value
    }

    /// The status tool's `callgraph_store` object.
    pub(crate) fn callgraph_store_json(&self) -> Value {
        let mut value = self.callgraph.to_json();
        value["pending_edits"] = json!(self.pending_edits);
        value["unparsed_files"] = json!(self.unparsed_files);
        value
    }

    /// The `data_store` object of status and of each root's health.
    #[doc(hidden)]
    pub fn health(&self) -> DataStoreHealth {
        let plane_reason = [&self.text, &self.callgraph]
            .into_iter()
            .find(|plane| plane.reason.is_some());
        DataStoreHealth {
            skipped_folders: self.skipped_folders,
            skipped_folder_note: self.skipped_folder_note.clone(),
            reason: plane_reason.and_then(|plane| plane.reason),
            error: plane_reason.and_then(|plane| plane.error.clone()),
            pending_edits: self.pending_edits,
            unparsed_files: self.unparsed_files,
            document_meaning: self.document_meaning,
            failure: self.failure.as_ref().map(|failure| DataStoreFailure {
                stage: failure.stage,
                error: failure.error.clone(),
                busy: failure.busy,
                at_ms: failure.at_ms,
            }),
        }
    }
}

/// The `data_store` object of status and of each root's health.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DataStoreHealth {
    #[serde(skip_serializing_if = "no_skipped_folders")]
    pub skipped_folders: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skipped_folder_note: Option<String>,
    /// Why a plane is off or unavailable; see [`reason`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub pending_edits: usize,
    pub unparsed_files: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub document_meaning: Option<super::runtime::DocumentProgress>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure: Option<DataStoreFailure>,
}

fn no_skipped_folders(count: &usize) -> bool {
    *count == 0
}

/// The last failed build or refresh of a checkout.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DataStoreFailure {
    /// `build`, `refresh` or `compare`.
    pub stage: &'static str,
    pub error: String,
    /// Another process held the store's writer past the wait.
    pub busy: bool,
    /// Milliseconds since the Unix epoch.
    pub at_ms: u64,
}

/// Whether this root's text index serves: `Some(true)` ready, `Some(false)`
/// still building, `None` when no checkout is bound or its text plane is off.
/// For callers outside the crate, such as `aft warmup`.
pub fn text_plane_ready(ctx: &dyn IndexHost) -> Option<bool> {
    match report(ctx)?.text.status {
        READY => Some(true),
        BUILDING => Some(false),
        _ => None,
    }
}

const INDEX_GAP_NOTE: &str =
    "(Index skipped {folders}; results may miss files in them:\n{paths}\n)";
#[doc(hidden)]
pub const INDEX_GAP_PREVIEW: usize = 3;

#[doc(hidden)]
pub fn parse_gap_preview(shown: usize, total: usize) -> crate::list_envelope::ListEnvelope {
    use crate::list_envelope::{ListEnvelope, Reason, Total, Unit};
    ListEnvelope::new(
        shown,
        Total::Exact(total),
        Unit::Files,
        if shown < total {
            vec![Reason::Cap]
        } else {
            Vec::new()
        },
        &["path"],
    )
}

fn folder_count(count: usize) -> String {
    format!(
        "{count} unreadable folder{}",
        if count == 1 { "" } else { "s" }
    )
}

#[doc(hidden)]
pub fn skipped_folder_health_note(root: &Path, count: usize) -> String {
    format!("{}: index skipped {}", root.display(), folder_count(count))
}

/// Report only gaps intersecting the request's scope, under its read policy.
/// The preview is bounded independently of the number of skipped folders.
#[doc(hidden)]
pub fn disclose_index_gaps(
    ctx: &impl IndexHost,
    roots: &[PathBuf],
    response: &mut crate::protocol::Response,
) {
    if !response.success {
        return;
    }
    let session = ctx
        .canonical_cache_root_opt()
        .and_then(|root| super::parent_session::session_for_root(&root));
    let views = if let Some(session) = session {
        let children = session.children();
        let children = children
            .iter()
            .filter(|child| {
                roots
                    .iter()
                    .any(|scope| child.root.starts_with(scope) || scope.starts_with(&child.root))
            })
            .map(|child| child.root.as_path())
            .collect::<Vec<_>>();
        super::parent::text_planes(ctx, session.root(), &children)
            .into_iter()
            .filter_map(|plane| match plane {
                super::parent_session::Plane::Ready(source) => Some(source.view.clone()),
                _ => None,
            })
            .collect::<Vec<_>>()
    } else if let Some(DataCheckoutProbe::Bound(checkout)) = ctx.probe_data_checkout() {
        checkout.view().into_iter().collect::<Vec<_>>()
    } else {
        return;
    };
    let fence = crate::data_layer::read_fence::capture();
    let mut count = 0;
    let mut gaps = Vec::new();
    let mut lines = Vec::new();
    for view in &views {
        for (path, reason) in view.current_state().skipped_directories() {
            let path = if path.is_empty() {
                view.root().to_path_buf()
            } else {
                view.root().join(String::from_utf8_lossy(path).as_ref())
            };
            if !roots
                .iter()
                .any(|scope| path.starts_with(scope) || scope.starts_with(&path))
                || !fence.admits_walk_entry(&path)
            {
                continue;
            }
            count += 1;
            if gaps.len() < INDEX_GAP_PREVIEW {
                lines.push(format!("{}: {reason}", path.display()));
                gaps.push(
                serde_json::json!({"kind": "unreadable_folder", "path": path, "reason": reason}),
            );
            }
        }
    }
    if count == 0 {
        return;
    }
    let omitted = count - gaps.len();
    if omitted > 0 {
        lines.push(format!("and {omitted} more"));
    }
    let note = INDEX_GAP_NOTE
        .replace("{folders}", &folder_count(count))
        .replace("{paths}", &lines.join("\n"));
    let body = &mut response.data;
    body["complete"] = Value::Bool(false);
    body["skipped_folders"] = serde_json::json!(count);
    body["skipped_folders_omitted"] = serde_json::json!(omitted);
    let existing = body
        .as_object_mut()
        .expect("response body")
        .entry("gaps")
        .or_insert_with(|| Value::Array(Vec::new()));
    if let Some(existing) = existing.as_array_mut() {
        existing.extend(gaps);
    }
    let text = body["text"].as_str().unwrap_or_default();
    body["text"] = Value::String(if text.is_empty() {
        note
    } else {
        format!("{note}\n\n{text}")
    });
}

/// Adds named parse gaps without changing gap-free responses.
#[doc(hidden)]
pub fn disclose_parse_gaps(
    view: &super::checkout::CheckoutView,
    roots: &[PathBuf],
    response: &mut crate::protocol::Response,
    include: impl Fn(&Path) -> bool,
) {
    if view.current_state().skipped_parses().is_empty() {
        return;
    }
    let fence = aft_db::read_fence::capture();
    let mut gaps = Vec::new();
    let mut lines = Vec::new();
    let mut count = 0;
    let reply = super::grammar::GapReply::capture();
    for (relative, reason) in view.current_state().skipped_parses() {
        let path = view.root().join(String::from_utf8_lossy(relative).as_ref());
        if !include(&path)
            || !roots
                .iter()
                .any(|scope| path.starts_with(scope) || scope.starts_with(&path))
            || !fence.admits_walk_entry(&path)
        {
            continue;
        }
        count += 1;
        if gaps.len() < INDEX_GAP_PREVIEW {
            if let Some(mut gap) = reply.value(reason, &path) {
                gap["kind"] = gap["code"].clone();
                lines.push(path.display().to_string());
                lines.push(gap["message"].as_str().unwrap_or_default().to_string());
                gaps.push(gap);
            }
        }
    }
    if gaps.is_empty() {
        return;
    }
    response.data["complete"] = false.into();
    let omitted = count - gaps.len();
    response.data["skipped_parses"] = count.into();
    response.data["skipped_parses_omitted"] = omitted.into();
    let preview = parse_gap_preview(gaps.len(), count);
    if let Some(trailer) = crate::list_surfaces::render_envelope_trailer(&preview) {
        lines.push(trailer);
    }
    response.data["parse_gaps_list"] = serde_json::json!(preview);
    let existing = response
        .data
        .as_object_mut()
        .expect("response body")
        .entry("gaps")
        .or_insert_with(|| Value::Array(Vec::new()));
    if let Some(existing) = existing.as_array_mut() {
        existing.extend(gaps);
    }
    let text = response.data["text"].as_str().unwrap_or_default();
    let note = lines.join("\n");
    response.data["text"] = if text.is_empty() {
        note
    } else {
        format!("{note}\n\n{text}")
    }
    .into();
}

#[doc(hidden)]
pub fn report(ctx: &dyn IndexHost) -> Option<DataStoreReport> {
    report_inner(ctx, false)
}

#[doc(hidden)]
pub fn report_for_push(ctx: &dyn IndexHost) -> Option<DataStoreReport> {
    report_inner(ctx, true)
}

fn report_inner(ctx: &dyn IndexHost, cached_only: bool) -> Option<DataStoreReport> {
    Some(match ctx.probe_data_checkout()? {
        DataCheckoutProbe::NotBound => {
            DataStoreReport::both(PlaneReport::because(OFF, reason::NOT_BOUND, None))
        }
        DataCheckoutProbe::Binding => DataStoreReport::both(PlaneReport::of(BUILDING)),
        DataCheckoutProbe::BindFailed(error) => {
            let reason = match error.refusal() {
                Some(_) => reason::REQUIRES_NEWER_READER,
                None => reason::BIND_FAILED,
            };
            DataStoreReport {
                refusal: error.refusal().cloned(),
                ..DataStoreReport::both(PlaneReport::because(
                    UNAVAILABLE,
                    reason,
                    Some(error.to_string()),
                ))
            }
        }
        // As today's indexes report these roots.
        DataCheckoutProbe::Withheld(Withheld::TooBroad) => {
            DataStoreReport::both(PlaneReport::because(OFF, reason::ROOT_TOO_BROAD, None))
        }
        DataCheckoutProbe::Withheld(Withheld::Home) => {
            DataStoreReport::both(PlaneReport::because(UNAVAILABLE, reason::HOME_ROOT, None))
        }
        DataCheckoutProbe::Withheld(Withheld::GitIdentity(detail)) => {
            let config = ctx.config();
            let plane = |enabled| {
                if enabled {
                    PlaneReport::because(
                        UNAVAILABLE,
                        GIT_IDENTITY_UNAVAILABLE,
                        Some(detail.clone()),
                    )
                } else {
                    PlaneReport::of(OFF)
                }
            };
            DataStoreReport {
                callgraph: plane(config.indexes.callgraph),
                meaning: config.indexes.semantic.then(|| MeaningReport {
                    plane: MeaningPlane::GitIdentityUnavailable(detail.clone()),
                    filling: false,
                    waiting: false,
                    times: Default::default(),
                    builtin_code_model: false,
                    battery_until_ms: None,
                }),
                ..DataStoreReport::both(plane(config.indexes.trigram))
            }
        }
        DataCheckoutProbe::Withheld(Withheld::IndexesOff) => {
            DataStoreReport::both(PlaneReport::of(OFF))
        }
        DataCheckoutProbe::Bound(checkout) => {
            let mut report = report_of_inner(&checkout, cached_only);
            if ctx.watcher_gap_pending() {
                for plane in [&mut report.text, &mut report.callgraph] {
                    if plane.status == READY {
                        plane.status = BUILDING;
                    }
                }
            }
            report
        }
    })
}

/// The family-store file a newer build wrote that `ctx`'s checkout refused
/// at its last bind, build or refresh, without binding it; `None` when the
/// data layer is off or nothing was refused.
#[doc(hidden)]
pub fn storage_refusal(ctx: &dyn IndexHost) -> Option<NewerFormat> {
    match ctx.probe_data_checkout()? {
        DataCheckoutProbe::BindFailed(error) => error.refusal().cloned(),
        DataCheckoutProbe::Bound(checkout) => checkout.checkout().try_last_failure()?.refusal,
        _ => None,
    }
}

/// The degraded reason status gives a refused family store, in the form
/// today's stores give theirs: `storage_requires_newer_reader:index_store`.
#[doc(hidden)]
pub fn refusal_reason() -> String {
    format!("{}:{INDEX_STORE}", crate::persisted_format::CODE)
}

/// The `storage_refusals` entry status gives a refused family-store file,
/// shaped as today's stores' entries.
#[doc(hidden)]
pub fn refusal_json(refusal: &NewerFormat) -> Value {
    json!({
        "code": crate::persisted_format::CODE,
        "store": INDEX_STORE,
        "path": refusal.path.display().to_string(),
        "found": refusal.found,
        "supported": refusal.supported,
        "message": refusal_message(refusal),
    })
}

/// How a bound checkout stands.
pub(crate) fn report_of(checkout: &DataCheckout) -> DataStoreReport {
    report_of_inner(checkout, false)
}

fn report_of_inner(checkout: &DataCheckout, cached_only: bool) -> DataStoreReport {
    let (status, view, failure) = if cached_only {
        checkout.checkout().try_status_view()
    } else {
        (
            checkout.checkout().status(),
            checkout.view(),
            checkout.last_failure(),
        )
    };
    let files = view.as_ref().map(|view| view.state().paths().len());
    let mut report = report_from(
        &status,
        files,
        failure,
        Some(checkout.checkout().family_dir().to_path_buf()),
    );
    report.meaning = meaning_report(
        checkout,
        cached_only,
        view.as_ref(),
        report.failure.as_ref(),
    );
    report.disk_measurement = Some(Arc::clone(checkout.disk_measurement()));
    report.document_meaning = checkout.document_progress();
    report.skipped_folders =
        view.map_or(0, |view| view.current_state().skipped_directories().len());
    if report.skipped_folders > 0 {
        report.skipped_folder_note = Some(skipped_folder_health_note(
            checkout.checkout().root(),
            report.skipped_folders,
        ));
    }
    report
}

/// Meaning search's plane as the status tool and each root's health report
/// it: ready once every file meaning search applies to is filled; building
/// while the fill is under way (with how many files it has accounted for)
/// or before it has learned the model; off when this computer has no model it
/// can use; failed when no fill could start.
#[derive(Clone, Debug, PartialEq, Eq)]
#[doc(hidden)]
pub struct MeaningReport {
    pub(crate) plane: MeaningPlane,
    /// A fill round is queued or running.
    pub(crate) filling: bool,
    /// The running fill round waits for another fill of the repository, in
    /// this process or another, and embeds nothing until that one publishes.
    pub(crate) waiting: bool,
    /// When the fill and its last store happened, as the fill recorded
    /// them (see [`super::meaning::FillTimes`]).
    pub(crate) times: super::meaning::FillTimes,
    pub(crate) builtin_code_model: bool,
    battery_until_ms: Option<u64>,
}

/// How the meaning plane stands; see [`MeaningReport`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum MeaningPlane {
    /// The plane serves the files filled so far: complete, or partial while
    /// files wait for vectors. `error` is the last fill's failure, kept until
    /// a fill succeeds.
    Serving {
        complete: bool,
        /// A fill under this configuration has finished before, so the files
        /// still waiting are refreshes after edits (see `Meaning::filled`).
        refreshing: bool,
        coverage: MeaningCoverage,
        error: Option<String>,
    },
    /// Nothing can be served yet; `stage` says what the fill is doing, and
    /// the counts are files once the fill has surveyed them.
    Building {
        stage: String,
        files: Option<usize>,
        entries_done: Option<usize>,
        entries_total: Option<usize>,
    },
    /// No fill could start, with why.
    Failed(String),
    /// This computer cannot search by meaning, and nothing is broken.
    Off(MeaningOff),
    /// Git could not identify the repository that owns the index store.
    GitIdentityUnavailable(String),
    Disabled,
    Ready,
}

/// The meaning plane's coverage counts (see [`super::vectors::Coverage`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct MeaningCoverage {
    pub(crate) files_skipped: usize,
    pub(crate) files: usize,
    pub(crate) files_embedded: usize,
    pub(crate) files_too_large: usize,
    pub(crate) files_failed: usize,
    pub(crate) files_grammar_outline_failed: usize,
    pub(crate) files_pending: usize,
    pub(crate) files_past_cap: usize,
    pub(crate) chunks: usize,
    pub(crate) chunks_embedded: usize,
    pub(crate) chunks_failed: usize,
}

impl MeaningCoverage {
    fn of(coverage: &super::vectors::Coverage) -> Self {
        Self {
            files: coverage.files,
            files_skipped: coverage.skipped_parses.len(),
            files_embedded: coverage.files_embedded,
            files_too_large: coverage.files_too_large,
            files_failed: coverage.files_failed.len(),
            files_grammar_outline_failed: coverage.grammar_outline_failures().count(),
            files_pending: coverage.pending.len(),
            files_past_cap: coverage.past_cap,
            chunks: coverage.chunks,
            chunks_embedded: coverage.chunks_embedded,
            chunks_failed: coverage.chunks_failed.len(),
        }
    }
}

impl MeaningReport {
    /// The status tool's `semantic_index` object.
    pub(crate) fn status_json(&self) -> Value {
        let mut value = match &self.plane {
            MeaningPlane::Serving {
                complete,
                refreshing,
                coverage,
                error,
            } => {
                // After its first fill a plane refreshing edited files stays
                // ready; its pending files are the refreshing count.
                let disk_full = error
                    .as_deref()
                    .is_some_and(crate::view_disk_full::is_message);
                let ready = *complete || *refreshing || disk_full;
                let mut value = json!({
                    "status": if ready { READY } else { BUILDING },
                    "files": coverage.files,
                    "files_embedded": coverage.files_embedded,
                    "files_too_large": coverage.files_too_large,
                    "files_failed": coverage.files_failed,
                    "files_pending": coverage.files_pending,
                    "files_past_cap": coverage.files_past_cap,
                    "chunks": coverage.chunks,
                    "chunks_embedded": coverage.chunks_embedded,
                    "chunks_failed": coverage.chunks_failed,
                });
                if !ready {
                    value["stage"] = json!(super::meaning::FILLING_STAGE);
                }
                if coverage.files_skipped > 0 {
                    value["files_skipped"] = json!(coverage.files_skipped);
                    value["complete"] = false.into();
                }
                if coverage.files_grammar_outline_failed > 0 {
                    value["complete"] = false.into();
                }
                if let Some(error) = error {
                    value["error"] = json!(error);
                }
                if disk_full {
                    value["reason"] = json!(reason::DISK_FULL);
                }
                value
            }
            MeaningPlane::Building {
                stage,
                files,
                entries_done,
                entries_total,
            } => json!({
                "status": BUILDING,
                "stage": stage,
                "files": files,
                "entries_done": entries_done,
                "entries_total": entries_total,
            }),
            MeaningPlane::Failed(error) if crate::view_disk_full::is_message(error) => {
                PlaneReport::because(UNAVAILABLE, reason::DISK_FULL, Some(error.clone())).to_json()
            }
            MeaningPlane::Failed(error) => json!({ "status": "failed", "error": error }),
            MeaningPlane::Off(off) => json!({
                "status": OFF,
                "reason": off.reason(),
                "code": off.code(),
            }),
            MeaningPlane::GitIdentityUnavailable(error) => {
                PlaneReport::because(UNAVAILABLE, GIT_IDENTITY_UNAVAILABLE, Some(error.clone()))
                    .to_json()
            }
            MeaningPlane::Disabled => json!({ "status": "disabled" }),
            MeaningPlane::Ready => json!({ "status": READY }),
        };
        if self.waiting {
            value["stage"] = json!(super::meaning::WAITING_STAGE);
        }
        if value["status"] == BUILDING && self.battery_until_ms.is_some() {
            value["status"] = json!(aft_base::semantic_status::BATTERY_PAUSE_STATE);
        }
        value["state"] = value["status"].clone();
        value["refreshing_count"] = json!(match &self.plane {
            MeaningPlane::Serving {
                complete: false,
                refreshing: true,
                coverage,
                ..
            } => coverage.files_pending,
            _ => 0,
        });
        value["filling"] = json!(self.filling);
        value["waiting_for_another_fill"] = json!(self.waiting);
        if self.builtin_code_model {
            value["backend"] = json!(crate::config::SemanticBackend::Fastembed.as_str());
            value["model"] = json!(crate::config::DEFAULT_SEMANTIC_MODEL);
            value["model_selection_note"] =
                json!(aft_base::semantic_status::BUILTIN_CODE_MODEL_NOTE);
        }
        value
    }

    /// Each root's health `semantic_index`, in the shape health gives
    /// today's index: `status`, `stage` (which also says when the fill waits
    /// for another fill), `reason` (the fill's failure) and
    /// `embedded_chunks`/`total_chunks`, with the fill's file counts beside
    /// them (see [`SemanticFillHealth`] for which are present when). A
    /// failed plane reports `degraded`, as health reports a failed index.
    #[doc(hidden)]
    pub fn health(&self) -> SemanticHealthComponentSnapshot {
        let nonzero = |count: usize| (count > 0).then_some(count);
        let mut fill = SemanticFillHealth {
            filling: self.filling.then_some(true),
            model_selection_note: self
                .builtin_code_model
                .then_some(aft_base::semantic_status::BUILTIN_CODE_MODEL_NOTE),
            ..SemanticFillHealth::default()
        };
        let mut health = SemanticHealthComponentSnapshot {
            status: READY,
            reason: None,
            since_ms: None,
            next_retry_ms: None,
            paused_until_ms: None,
            stage: None,
            embedded_chunks: None,
            total_chunks: None,
            current_batch: None,
            total_batches: None,
            fill: None,
        };
        match &self.plane {
            MeaningPlane::Serving {
                complete,
                refreshing,
                coverage,
                error,
            } => {
                health.reason.clone_from(error);
                if !complete && *refreshing {
                    // Refreshing edited files after a finished fill: ready,
                    // as status reports it, with the files still waiting.
                    fill.files_pending = nonzero(coverage.files_pending);
                } else if !complete {
                    health.status = BUILDING;
                    health.stage = Some(super::meaning::FILLING_STAGE.to_string());
                    health.embedded_chunks = Some(coverage.chunks_embedded);
                    health.total_chunks = Some(coverage.chunks);
                    fill.files = Some(coverage.files);
                    fill.files_embedded = nonzero(coverage.files_embedded);
                    fill.files_pending = nonzero(coverage.files_pending);
                    fill.files_too_large = nonzero(coverage.files_too_large);
                    fill.files_past_cap = nonzero(coverage.files_past_cap);
                }
                fill.files_failed = nonzero(coverage.files_failed);
                fill.chunks_failed = nonzero(coverage.chunks_failed);
            }
            MeaningPlane::Building { stage, files, .. } => {
                health.status = BUILDING;
                health.stage = Some(stage.clone());
                fill.files = *files;
            }
            MeaningPlane::Failed(error)
                if crate::semantic_admission::is_not_opened_status(error) =>
            {
                health.status = crate::semantic_admission::NOT_OPENED_LABEL;
            }
            MeaningPlane::Failed(error) => {
                health.status = "degraded";
                health.reason = Some(error.clone());
            }
            MeaningPlane::Off(off) => {
                return SemanticHealthComponentSnapshot::meaning_off(*off);
            }
            MeaningPlane::GitIdentityUnavailable(error) => {
                health.status = UNAVAILABLE;
                health.reason = Some(error.clone());
            }
            MeaningPlane::Disabled => health.status = "disabled",
            MeaningPlane::Ready => {}
        }
        if self.waiting {
            health.stage = Some(super::meaning::WAITING_STAGE.to_string());
        }
        if health.status == BUILDING {
            // Health's stuck-plane check: building since the fill under way
            // started, and moving whenever a fill stores. Before any fill
            // starts, health dates the building plane from when it first
            // saw it.
            health.since_ms = self.times.started_at_ms;
            fill.last_progress_at_ms = self.times.stored_at_ms;
            if let Some(until) = self.battery_until_ms {
                health.status = aft_base::semantic_status::BATTERY_PAUSE_STATE;
                health.paused_until_ms = Some(until);
                health.next_retry_ms = Some(until);
            }
        }
        health.fill = (fill != SemanticFillHealth::default()).then_some(fill);
        health
    }
}

/// How `checkout`'s meaning plane stands; `None` while semantic search is
/// off for the checkout.
fn meaning_report(
    checkout: &DataCheckout,
    cached_only: bool,
    view: Option<&super::checkout::CheckoutView>,
    failure: Option<&DataFailure>,
) -> Option<MeaningReport> {
    use super::meaning_query::DataSemantic;
    use crate::data_layer::status::SemanticIndexStatus;
    let battery_until_ms = checkout.meaning_battery_pause_until_ms();
    let semantic = if cached_only {
        DataSemantic::from_state(
            checkout.cached_meaning_status(view),
            battery_until_ms,
            || failure.cloned(),
        )?
    } else {
        DataSemantic::of_checkout(checkout)?
    };
    let filling = checkout.filling();
    let plane = match semantic {
        // Vectors an earlier model left behind answer nothing without a model
        // to embed the query.
        DataSemantic::Serving(meaning) if meaning.off().is_some() => {
            MeaningPlane::Off(meaning.off().expect("checked by the guard"))
        }
        DataSemantic::Serving(meaning) => MeaningPlane::Serving {
            complete: meaning.complete(),
            refreshing: checkout.meaning_filled(),
            coverage: MeaningCoverage::of(meaning.coverage()),
            error: meaning.failure().map(str::to_string),
        },
        DataSemantic::NotServing(SemanticIndexStatus::Building {
            stage,
            files,
            entries_done,
            entries_total,
        }) => MeaningPlane::Building {
            stage,
            files,
            entries_done,
            entries_total,
        },
        DataSemantic::NotServing(SemanticIndexStatus::Failed(error)) => MeaningPlane::Failed(error),
        DataSemantic::NotServing(SemanticIndexStatus::Off(off)) => MeaningPlane::Off(off),
        DataSemantic::NotServing(SemanticIndexStatus::Disabled) => MeaningPlane::Disabled,
        DataSemantic::NotServing(SemanticIndexStatus::Ready { .. }) => MeaningPlane::Ready,
    };
    // A fill round waiting for another fill of the repository, in this
    // process or another, embeds nothing until that one publishes.
    let waiting = filling && checkout.meaning_progress().is_some_and(|step| step.waiting);
    Some(MeaningReport {
        plane,
        filling,
        waiting,
        times: checkout.meaning_fill_times(),
        builtin_code_model: checkout.builtin_code_model(),
        battery_until_ms,
    })
}

/// How a bound checkout with `status` stands, given the paths of its view
/// (`None` before anything is published) and its last failure.
fn report_from(
    status: &CheckoutStatus,
    files: Option<usize>,
    failure: Option<DataFailure>,
    family_dir: Option<PathBuf>,
) -> DataStoreReport {
    let build_failure = failure.as_ref().filter(|failure| failure.stage == "build");
    let refresh_failure = failure
        .as_ref()
        .filter(|failure| failure.stage == "refresh");
    let compare_failure = failure
        .as_ref()
        .filter(|failure| failure.stage == COMPARE_STAGE);
    // Keep the pause visible while the next build attempt is queued or running.
    let disk_paused = failure
        .as_ref()
        .filter(|failure| crate::view_disk_full::is_message(&failure.error));
    let ready = || {
        disk_paused.map_or_else(
            || PlaneReport::of(READY),
            |failure| PlaneReport::because(READY, reason::DISK_FULL, Some(failure.error.clone())),
        )
    };
    let unpublished = || match build_failure {
        Some(failure) if !status.building || disk_paused.is_some() => PlaneReport::failed(failure),
        _ => PlaneReport::of(BUILDING),
    };
    let (text, indexed_files) = match (files, status.text, compare_failure) {
        // Switched off in the configuration: not built, and grep walks.
        _ if !status.planes.text => (PlaneReport::of(OFF), None),
        (Some(_), _, Some(failure)) => (PlaneReport::failed(failure), None),
        (Some(_), PlaneStatus::Ready, _) => (ready(), None),
        (Some(_), PlaneStatus::Building { done, .. }, _) if disk_paused.is_none() => {
            (PlaneReport::of(BUILDING), Some(done))
        }
        _ => (unpublished(), None),
    };
    // The call graph is refreshed lazily: a published graph with edits
    // waiting answers, so it is ready, with the edits counted.
    let callgraph = if !status.planes.callgraph {
        PlaneReport::of(OFF)
    } else if status.callgraph_waits {
        // As above: nothing is being built, and whoever asks for it gets it.
        ready()
    } else if !status.callgraph_published {
        unpublished()
    } else if let Some(failure) = compare_failure {
        PlaneReport::failed(failure)
    } else if status.uncompared {
        PlaneReport::of(BUILDING)
    } else if let Some(failure) =
        refresh_failure.filter(|failure| !crate::view_disk_full::is_message(&failure.error))
    {
        PlaneReport::failed(failure)
    } else {
        ready()
    };
    DataStoreReport {
        skipped_folders: 0,
        skipped_folder_note: None,
        text,
        callgraph,
        files,
        indexed_files,
        pending_edits: status.callgraph_pending,
        unparsed_files: status.unparsed,
        refusal: failure.as_ref().and_then(|failure| failure.refusal.clone()),
        failure,
        family_dir,
        disk_measurement: None,
        meaning: None,
        document_meaning: None,
    }
}

const DISK_REFRESH_INTERVAL: Duration = Duration::from_secs(60);
const DISK_MAX_SAMPLE_AGE: Duration = Duration::from_secs(10 * 60);
const DISK_ENTRY_CAP: usize = 4096;
const DISK_WALK_BUDGET: Duration = Duration::from_millis(50);
const DISK_PARTIAL_WARN_INTERVAL: Duration = Duration::from_secs(60 * 60);

fn complete_disk_bytes(usage: aft_store::family::DiskUsage) -> Option<u64> {
    usage.stop.is_none().then_some(usage.bytes)
}

#[derive(Debug, Default)]
struct DiskSample {
    last_walk: Option<DiskWalk>,
    continuation: aft_store::family::DiskUsageContinuation,
    completed: Option<Instant>,
    started: Option<Instant>,
    running: bool,
    #[cfg(test)]
    walks: usize,
}

#[derive(Debug, Clone, Copy)]
struct DiskWalk {
    usage: aft_store::family::DiskUsage,
    reuse_until: Instant,
}

#[derive(Default)]
struct DiskPartialWarnings {
    last: Option<Instant>,
    pending: u64,
}

impl DiskPartialWarnings {
    fn record(&mut self, now: Instant) -> Option<u64> {
        self.pending = self.pending.saturating_add(1);
        if self
            .last
            .is_some_and(|last| now.duration_since(last) < DISK_PARTIAL_WARN_INTERVAL)
        {
            return None;
        }
        self.last = Some(now);
        Some(std::mem::take(&mut self.pending))
    }
}

fn disk_partial_warning_count(family: aft_store::ids::FamilyId) -> Option<u64> {
    // Keep the rate limit when a family closes and reopens within the process.
    static WARNINGS: std::sync::LazyLock<
        std::sync::Mutex<std::collections::HashMap<aft_store::ids::FamilyId, DiskPartialWarnings>>,
    > = std::sync::LazyLock::new(Default::default);
    WARNINGS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .entry(family)
        .or_default()
        .record(Instant::now())
}

/// Physical bytes are a timestamped measurement, not a generation invariant:
/// temporary files can grow without publishing a generation. All checkouts of
/// a family share one coalesced sampler; push and operator reads never walk the
/// family directory on the caller's thread.
#[doc(hidden)]
pub struct DiskMeasurement {
    family: aft_store::ids::FamilyId,
    sample: std::sync::Mutex<DiskSample>,
    listeners: std::sync::Mutex<Vec<std::sync::Weak<dyn Fn() + Send + Sync>>>,
    #[cfg(any(test, feature = "test-support"))]
    walk_budget_for_test: std::sync::OnceLock<Duration>,
    #[cfg(test)]
    gate: std::sync::Mutex<Option<Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>>>,
}

impl std::fmt::Debug for DiskMeasurement {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DiskMeasurement").finish_non_exhaustive()
    }
}

impl DiskMeasurement {
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn set_walk_budget_for_test(&self, budget: Duration) {
        self.walk_budget_for_test.set(budget).unwrap();
    }

    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn expire_for_test(&self) {
        let mut sample = self.sample.lock().unwrap();
        assert!(!sample.running);
        sample.started = None;
        sample.completed = None;
    }
    pub(crate) fn for_family(dir: &Path, family: aft_store::ids::FamilyId) -> Arc<Self> {
        let dir = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
        static FAMILIES: std::sync::LazyLock<
            std::sync::Mutex<std::collections::HashMap<PathBuf, std::sync::Weak<DiskMeasurement>>>,
        > = std::sync::LazyLock::new(Default::default);
        let mut families = FAMILIES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        families.retain(|_, sample| sample.strong_count() > 0);
        if let Some(sample) = families.get(&dir).and_then(std::sync::Weak::upgrade) {
            return sample;
        }
        let sample = Arc::new(Self {
            family,
            sample: Default::default(),
            listeners: Default::default(),
            #[cfg(any(test, feature = "test-support"))]
            walk_budget_for_test: Default::default(),
            #[cfg(test)]
            gate: Default::default(),
        });
        families.insert(dir, Arc::downgrade(&sample));
        sample
    }

    pub(crate) fn on_change(&self, listener: &super::runtime::StatusListener) {
        let mut listeners = self
            .listeners
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        listeners.retain(|old| old.strong_count() > 0);
        listeners.push(Arc::downgrade(listener));
    }

    fn observe(self: &Arc<Self>, dir: &Path) -> (Option<u64>, bool) {
        self.observe_with_clock(dir, Instant::now)
    }

    fn observe_with_clock(
        self: &Arc<Self>,
        dir: &Path,
        clock: impl Fn() -> Instant + Send + 'static,
    ) -> (Option<u64>, bool) {
        let mut sample = self
            .sample
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = clock();
        // A scratch file can grow in place without changing its directory's
        // mtime. Expire reuse based on the last walk, not the last stamp check.
        let reuse_until = sample.last_walk.map(|walk| walk.reuse_until);
        if !sample.running
            && sample.started.is_none_or(|last| {
                let next_probe = last + DISK_REFRESH_INTERVAL;
                // Don't defer the age limit behind a recent stamp check. If a
                // launch already failed at the limit, keep the normal retry cadence.
                let next = reuse_until
                    .filter(|expires| last < *expires)
                    .map_or(next_probe, |expires| next_probe.min(expires));
                now >= next
            })
        {
            sample.running = true;
            sample.started = Some(now);
            let own = Arc::clone(self);
            let dir = dir.to_path_buf();
            let previous = sample
                .last_walk
                .filter(|walk| now < walk.reuse_until)
                .map(|walk| walk.usage);
            let mut continuation = std::mem::take(&mut sample.continuation);
            // The cursor can hold bytes from files that grew without changing directory stamps.
            if continuation
                .started_at()
                .is_some_and(|start| now.duration_since(start) >= DISK_MAX_SAMPLE_AGE)
            {
                continuation = Default::default();
            }
            if std::thread::Builder::new()
                .name("aft-status-disk".into())
                .spawn(move || {
                    #[cfg(test)]
                    if let Some(gate) = own.gate.lock().unwrap().clone() {
                        let (held, changed) = &*gate;
                        let mut held = held.lock().unwrap();
                        while *held {
                            held = changed.wait(held).unwrap();
                        }
                    }
                    let usage = own.measure(&dir, previous, now, &mut continuation);
                    {
                        let mut sample = own
                            .sample
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        sample.continuation = continuation;
                        if let Some(usage) = usage {
                            sample.last_walk = Some(DiskWalk {
                                usage,
                                reuse_until: usage.started_at + DISK_MAX_SAMPLE_AGE,
                            });
                            #[cfg(test)]
                            {
                                sample.walks += 1;
                            }
                        }
                        sample.completed = Some(clock());
                        sample.running = false;
                    }
                    let listeners = own
                        .listeners
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .iter()
                        .filter_map(std::sync::Weak::upgrade)
                        .collect::<Vec<_>>();
                    for listener in listeners {
                        listener();
                    }
                })
                .is_err()
            {
                sample.running = false;
            }
        }
        let bytes = sample
            .last_walk
            .and_then(|walk| complete_disk_bytes(walk.usage));
        (
            bytes,
            sample.running
                || bytes.is_none()
                || reuse_until.is_some_and(|expires| now >= expires)
                || sample
                    .completed
                    .is_none_or(|at| now.duration_since(at) >= DISK_REFRESH_INTERVAL),
        )
    }

    fn measure(
        &self,
        dir: &Path,
        previous: Option<aft_store::family::DiskUsage>,
        started_at: Instant,
        continuation: &mut aft_store::family::DiskUsageContinuation,
    ) -> Option<aft_store::family::DiskUsage> {
        let budget = DISK_WALK_BUDGET;
        #[cfg(any(test, feature = "test-support"))]
        let budget = self.walk_budget_for_test.get().copied().unwrap_or(budget);
        let usage = aft_store::family::measure_disk_usage_slice(
            dir,
            self.family,
            previous,
            DISK_ENTRY_CAP,
            started_at,
            Instant::now() + budget,
            continuation,
        )?;
        #[cfg(any(test, feature = "test-support"))]
        STATUS_DISK_WALKS.with(|count| count.set(count.get() + 1));
        if let Some((reason, partial_samples)) = usage
            .stop
            .and_then(|reason| disk_partial_warning_count(self.family).map(|count| (reason, count)))
        {
            log::warn!(
                "index store disk sample partial: family={} path={} bytes={} examined={} reason={reason:?} partial_samples={partial_samples}",
                self.family,
                dir.display(),
                usage.bytes,
                usage.examined,
            );
        }
        Some(usage)
    }
}

/// The data layer's memory for one root's checkout, measured as the
/// [`aft_store::heap`] module describes (see
/// [`super::checkout::CheckoutMemory`] for what each part holds). The text
/// plane's bytes belong in the root's `search` plane, the call graph's in
/// `callgraph`, and meaning search's in `semantic`: [`Self::fold_into`]
/// adds them there. `shared` is what the planes share, the root's
/// `data_layer` plane, with every figure itemised in its counts. The block
/// cache every checkout shares is counted once for the process
/// ([`block_cache_estimate`]).
#[derive(Clone, Debug, PartialEq, Eq)]
#[doc(hidden)]
pub struct DataLayerMemory {
    #[doc(hidden)]
    pub shared: MemoryEstimate,
    pub(crate) text: u64,
    pub(crate) callgraph: u64,
    pub(crate) meaning: u64,
}

impl DataLayerMemory {
    /// The checkout's own bytes across all its index planes (text, call graph,
    /// meaning), excluding process-wide caches.
    #[doc(hidden)]
    pub fn retained_bytes(&self) -> u64 {
        self.shared
            .estimated_bytes
            .unwrap_or(0)
            .saturating_add(self.text)
            .saturating_add(self.callgraph)
            .saturating_add(self.meaning)
    }

    /// The age of the oldest checkout walk included in this figure.
    pub(crate) fn measured_age_ms(&self) -> u64 {
        self.shared
            .counts
            .get("memory_measured_age_ms")
            .copied()
            .unwrap_or(0)
    }

    /// Keep reuse visible without turning an old estimate into a busy root.
    pub(crate) fn with_measurement_age(mut self, age: Duration, stale: bool) -> Self {
        self.shared.counts.insert(
            "memory_measured_age_ms".into(),
            u64::try_from(age.as_millis()).unwrap_or(u64::MAX),
        );
        if stale {
            self.shared = self.shared.gap("checkout_memory_stale");
            self.shared.bytes_status = "partial";
        }
        self
    }

    /// A bound checkout another thread is measuring right now.
    pub(crate) fn busy_checkout() -> Self {
        Self {
            shared: MemoryEstimate::busy()
                .gap("checkout_memory_busy")
                .count("bound_checkouts", 1),
            ..Self::unbound()
        }
    }

    /// Nothing held: no checkout is bound.
    fn unbound() -> Self {
        Self {
            shared: MemoryEstimate::estimated(0).count("bound_checkouts", 0),
            text: 0,
            callgraph: 0,
            meaning: 0,
        }
    }

    /// Adds the text, call-graph and meaning bytes to the root's `search`,
    /// `callgraph` and `semantic` planes, each with its share named
    /// `data_layer_bytes`, and returns the root's `data_layer` plane: what
    /// the planes share.
    #[doc(hidden)]
    pub fn fold_into(
        self,
        search: &mut MemoryEstimate,
        callgraph: &mut MemoryEstimate,
        semantic: &mut MemoryEstimate,
    ) -> MemoryEstimate {
        for (plane, bytes) in [
            (search, self.text),
            (callgraph, self.callgraph),
            (semantic, self.meaning),
        ] {
            plane.counts.insert("data_layer_bytes".into(), bytes);
            plane
                .counts
                .insert("data_layer_measured_age_ms".into(), self.measured_age_ms());
            if self
                .shared
                .not_estimated
                .iter()
                .any(|gap| gap == "checkout_memory_stale")
            {
                plane.not_estimated.push("checkout_memory_stale".into());
                plane.bytes_status = "partial";
            }
            if bytes == 0 {
                continue;
            }
            plane.estimated_bytes = Some(match plane.estimated_bytes {
                Some(own) => own.saturating_add(bytes),
                // Today's store for the plane could not be read; the data
                // layer's share still counts, and the plane says it is
                // partial.
                None => {
                    plane.bytes_status = "partial";
                    bytes
                }
            });
        }
        self.shared
    }
}

/// The data layer's memory for `ctx`'s root (see [`DataLayerMemory`]);
/// `None` when the data layer is off. Never binds the checkout and never
/// waits for a lock.
#[doc(hidden)]
pub fn memory_estimate(ctx: &dyn IndexHost) -> Option<DataLayerMemory> {
    memory_estimate_with(ctx, false)
}

/// Health reuses dirty figures for up to thirty seconds. Explicit censuses use
/// [`memory_estimate`] instead, so completed edits are observable immediately.
#[doc(hidden)]
pub fn memory_estimate_for_rollup(ctx: &dyn IndexHost) -> Option<DataLayerMemory> {
    memory_estimate_with(ctx, true)
}

fn memory_estimate_with(ctx: &dyn IndexHost, reuse_dirty: bool) -> Option<DataLayerMemory> {
    Some(match ctx.probe_data_checkout()? {
        // Nothing is held for a checkout that is not bound.
        DataCheckoutProbe::NotBound
        | DataCheckoutProbe::BindFailed(_)
        | DataCheckoutProbe::Withheld(_) => DataLayerMemory::unbound(),
        DataCheckoutProbe::Binding => DataLayerMemory {
            shared: MemoryEstimate::busy().gap("checkout_binding"),
            ..DataLayerMemory::unbound()
        },
        DataCheckoutProbe::Bound(checkout) => {
            let snapshot = ctx.callgraph_projection();
            let counted_elsewhere = snapshot
                .as_ref()
                .map(|snapshot| Arc::as_ptr(snapshot) as usize);
            let walk = || {
                let started =
                    (reuse_dirty && log::log_enabled!(log::Level::Warn)).then(Instant::now);
                let mut seen = if started.is_some() {
                    aft_store::heap::Seen::counting_map_set_entries()
                } else {
                    aft_store::heap::Seen::new()
                }
                .leaving_out_process_shared();
                // aft_inspect's dead-code scan may hold the same snapshot the
                // checkout's dead-code memo holds; the root's
                // `callgraph_projection` plane counts it then.
                if let Some(snapshot) = snapshot {
                    seen.counted_elsewhere(Arc::as_ptr(&snapshot));
                }
                let memory = checkout.checkout().memory(&mut seen);
                let meaning = checkout.meaning_memory(&mut seen);
                if let Some(started) = started {
                    let elapsed = started.elapsed();
                    if elapsed > Duration::from_millis(250) {
                        log::warn!(
                            "health rollup slow checkout memory walk: root={} map_set_entries_visited={} elapsed_ms={} locked_parts={}",
                            checkout.root().display(),
                            seen.map_set_entries_visited(),
                            elapsed.as_millis(),
                            seen.contended(),
                        );
                    }
                }
                checkout_estimate(memory, meaning, seen.contended())
            };
            if reuse_dirty {
                checkout.memory_figure(counted_elsewhere, walk)
            } else {
                checkout.current_memory_figure(counted_elsewhere, walk)
            }
        }
    })
}

/// A bound checkout's memory as the census reports it, from what its walk
/// measured: `meaning` is meaning search's bytes (`None` when its plane's
/// slot was held), and `contended` how many parts the whole walk left out
/// because another thread held them. A part left out is named, so a figure
/// that misses it reads as partial, never as complete.
pub(crate) fn checkout_estimate(
    memory: CheckoutMemory,
    meaning: Option<usize>,
    contended: usize,
) -> DataLayerMemory {
    let meaning = meaning.map(|bytes| u64::try_from(bytes).unwrap_or(u64::MAX));
    let Some(live) = memory.live else {
        return DataLayerMemory {
            shared: MemoryEstimate::busy()
                .gap("checkout_state_busy")
                .count("bound_checkouts", 1),
            ..DataLayerMemory::unbound()
        };
    };
    let (engine_state, engine_bytes) = match memory.engine {
        EngineMemory::Running {
            state_bytes, bytes, ..
        } => (state_bytes, bytes),
        EngineMemory::NotStarted | EngineMemory::Busy => (0, 0),
    };
    let shared_bytes = live.shared_bytes.saturating_add(engine_state);
    let callgraph = live.callgraph_bytes.saturating_add(engine_bytes);
    let mut shared = MemoryEstimate::estimated(shared_bytes)
        .count("bound_checkouts", 1)
        .count("state_paths", live.state_paths)
        .count("text_overlay_paths", live.text_overlay_paths)
        .count_u64("text_overlay_bytes", live.text_overlay_bytes)
        .count("changed_paths", live.changes)
        .count("pending_callgraph_paths", live.pending_callgraph_paths)
        .count("refreshed_callgraph_files", live.refreshed_files)
        // Already in the root's `search`, `callgraph` and `semantic` planes.
        .count_u64("search_bytes", live.text_bytes)
        .count_u64("callgraph_bytes", callgraph)
        .count_u64("semantic_bytes", meaning.unwrap_or(0));
    if let Some(files) = live.dead_code_files {
        shared = shared.count("dead_code_snapshot_files", files);
    }
    shared = match memory.engine {
        EngineMemory::NotStarted => shared.count("callgraph_engine_started", 0),
        EngineMemory::Busy => shared
            .count("callgraph_engine_started", 1)
            .gap("callgraph_engine_busy"),
        EngineMemory::Running {
            parses,
            resolutions,
            bytes,
            ..
        } => shared
            .count("callgraph_engine_started", 1)
            .count("callgraph_engine_parses", parses)
            .count("callgraph_engine_resolutions", resolutions)
            .count_u64("callgraph_engine_bytes", bytes),
    };
    if meaning.is_none() {
        shared = shared.gap("meaning_plane_busy");
    }
    if contended > 0 {
        shared = shared.count("locked_parts", contended).gap("locked_parts");
    }
    if !shared.not_estimated.is_empty() {
        shared.bytes_status = "partial";
    }
    DataLayerMemory {
        shared,
        text: live.text_bytes,
        callgraph,
        meaning: meaning.unwrap_or(0),
    }
}

/// The process's shared block cache as a census estimate, counted once for
/// every checkout; `None` while no checkout of this process has bound. Its bytes are measured as the
/// [`aft_store::heap`] module describes: every cached block in its shared
/// allocation and the cache's two lookup tables. `resident_bytes` is the
/// block data alone, which the cache keeps within `budget_bytes`. While
/// another thread holds the cache's lock the tables are left out and the
/// figure is partial. The other caches every checkout shares, of decoded
/// call-graph files and of symbol tables, are counted with it.
pub(crate) fn block_cache_estimate() -> Option<MemoryEstimate> {
    let (stats, measured) = super::runtime::block_cache_memory()?;
    let resident = u64::try_from(stats.resident_bytes).unwrap_or(u64::MAX);
    // The cache of decoded call-graph files is the data layer's other cache
    // shared by every checkout, so it is counted here too, once, and its own
    // counters are named `slice_*`.
    let slices = super::slice_cache::shared().stats();
    let slice_bytes = slices.map_or(0, |slices| {
        u64::try_from(slices.resident_bytes).unwrap_or(u64::MAX)
    });
    let mut estimate = match (measured, slices) {
        (Some(bytes), Some(_)) => MemoryEstimate::estimated(
            u64::try_from(bytes)
                .unwrap_or(u64::MAX)
                .saturating_add(slice_bytes),
        ),
        (Some(bytes), None) => MemoryEstimate::partial(u64::try_from(bytes).unwrap_or(u64::MAX))
            .gap("slice_cache_busy"),
        (None, _) => MemoryEstimate::partial(resident.saturating_add(slice_bytes))
            .gap("block_cache_tables_busy"),
    };
    estimate = estimate
        .count_u64("resident_bytes", resident)
        .count("budget_bytes", stats.budget_bytes)
        .count("blocks", stats.blocks)
        .count_u64("hits", stats.hits)
        .count_u64("misses", stats.misses)
        .count_u64("evictions", stats.evictions);
    if let Some(slices) = slices {
        estimate = estimate
            .count_u64("slice_resident_bytes", slice_bytes)
            .count("slice_budget_bytes", slices.budget_bytes)
            .count("slices", slices.slices)
            .count_u64("slice_hits", slices.hits)
            .count_u64("slice_misses", slices.misses)
            .count_u64("slice_evictions", slices.evictions);
    }
    // The symbol tables the checkouts' symbol caches share are counted here
    // too, once, rather than by each cache that holds one; their counters
    // are named `symbol_table_*`.
    match super::outline::tables::shared().stats() {
        Some(tables) => {
            estimate.estimated_bytes = estimate
                .estimated_bytes
                .map(|bytes| bytes.saturating_add(tables.bytes));
            estimate = estimate
                .count_u64("symbol_table_bytes", tables.bytes)
                .count_u64("symbol_tables", tables.tables)
                .count_u64("symbol_table_kept_bytes", tables.keep_set_payload_bytes)
                .count_u64("symbol_table_budget_bytes", tables.keep_set_budget_bytes)
                .count_u64(
                    "symbol_table_keep_set_budget_bytes",
                    tables.keep_set_budget_bytes,
                )
                .count_u64(
                    "symbol_table_keep_set_payload_bytes",
                    tables.keep_set_payload_bytes,
                )
                .count_u64(
                    "symbol_table_live_outside_keep_set_payload_bytes",
                    tables.live_outside_keep_set_payload_bytes,
                )
                .count_u64(
                    "symbol_table_registry_bookkeeping_bytes",
                    tables.registry_bookkeeping_bytes,
                )
                .count_u64("symbol_table_hits", tables.hits)
                .count_u64("symbol_table_misses", tables.misses);
        }
        None => {
            estimate = estimate.gap("symbol_tables_busy");
            estimate.bytes_status = "partial";
        }
    }
    Some(estimate)
}

/// Rewrites a status payload for the data layer: `search_index` and
/// `callgraph_store` describe its planes, `data_store` its pending edits
/// and failures, and `disk` its family store. The `views` object and the
/// old call-graph store's refresh queue (`callgraph_refresh`) are dropped:
/// neither describes what these planes answer from.
#[doc(hidden)]
pub fn apply_to_status(payload: &mut Value, report: &DataStoreReport) {
    apply_to_status_inner(payload, report, false)
}

#[doc(hidden)]
pub fn apply_to_status_push(payload: &mut Value, report: &DataStoreReport) {
    apply_to_status_inner(payload, report, true)
}

/// Operator reads return the last measurement while a coalesced sampler refreshes it.
#[doc(hidden)]
pub fn apply_to_status_operator(payload: &mut Value, report: &DataStoreReport) {
    apply_to_status_inner(payload, report, true)
}

fn apply_to_status_inner(payload: &mut Value, report: &DataStoreReport, push: bool) {
    payload["search_index"] = report.search_index_json();
    if let Some(meaning) = &report.meaning {
        let meaning = meaning.status_json();
        // An embedding backend that is paused or cannot be reached is
        // reported as today's status reports it, whichever store embeds:
        // its object keeps its words, and gains the plane's counts.
        let backend_down = matches!(
            payload["semantic_index"]["status"].as_str(),
            Some("paused" | "backend_unavailable")
        );
        let backend_is_primary = backend_down
            && !matches!(
                meaning["reason"].as_str(),
                Some(reason::DISK_FULL | GIT_IDENTITY_UNAVAILABLE)
            );
        let mut semantic = if backend_is_primary {
            let mut semantic = payload["semantic_index"].clone();
            if let (Some(semantic), Some(meaning)) = (semantic.as_object_mut(), meaning.as_object())
            {
                for (key, value) in meaning {
                    if !matches!(key.as_str(), "status" | "state" | "reason" | "error") {
                        semantic.entry(key.clone()).or_insert_with(|| value.clone());
                    }
                }
            }
            semantic
        } else {
            meaning
        };
        // A producer selected by discovery takes precedence over config labels.
        for label in ["backend", "model"] {
            if semantic.get(label).is_none() {
                if let Some(value) = payload["semantic_index"].get(label).cloned() {
                    semantic[label] = value;
                }
            }
        }
        payload["semantic_index"] = semantic;
    }
    payload["callgraph_store"] = report.callgraph_store_json();
    payload["data_store"] = serde_json::to_value(report.health()).unwrap_or(Value::Null);
    if let (Some(disk), Some(dir)) = (
        payload.get_mut("disk").and_then(Value::as_object_mut),
        &report.family_dir,
    ) {
        disk.insert("data_store_dir".into(), json!(dir.display().to_string()));
        if push {
            let (bytes, stale) = report
                .disk_measurement
                .as_ref()
                .map_or((None, true), |measurement| measurement.observe(dir));
            disk.insert("data_store_bytes".into(), json!(bytes));
            disk.insert("data_store_bytes_stale".into(), json!(stale));
        } else {
            let bytes = report
                .disk_measurement
                .as_ref()
                .and_then(|measurement| {
                    measurement.measure(dir, None, Instant::now(), &mut Default::default())
                })
                .and_then(complete_disk_bytes);
            disk.insert("data_store_bytes".into(), json!(bytes));
        }
    }
    if let Some(object) = payload.as_object_mut() {
        object.remove("views");
        object.remove("callgraph_refresh");
    }
}

#[cfg(test)]
#[test]
fn operator_projection_returns_without_waiting_and_coalesces_disk_measurements() {
    let wait = Duration::from_secs(30);
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("store"), b"first").unwrap();
    let measurement = DiskMeasurement::for_family(dir.path(), status_disk_tests::family_id());
    // This test checks coalescing, not whether the fixture's disk can finish
    // a walk within the production sampling budget.
    measurement.set_walk_budget_for_test(wait);
    let gate = Arc::new((std::sync::Mutex::new(true), std::sync::Condvar::new()));
    *measurement.gate.lock().unwrap() = Some(gate.clone());
    let (completed_tx, completed_rx) = std::sync::mpsc::channel();
    let listener: super::runtime::StatusListener = Arc::new(move || {
        let _ = completed_tx.send(());
    });
    measurement.on_change(&listener);
    let mut report = DataStoreReport::both(PlaneReport::of(READY));
    report.family_dir = Some(dir.path().to_path_buf());
    report.disk_measurement = Some(measurement.clone());
    let (read_tx, read_rx) = std::sync::mpsc::channel();
    let reader = {
        let report = report.clone();
        std::thread::spawn(move || {
            let mut payload = json!({"disk":{}});
            for _ in 0..2 {
                apply_to_status_operator(&mut payload, &report);
                read_tx.send(payload.clone()).unwrap();
            }
        })
    };
    // Both reads must return while the directory walk is held at its test gate.
    let read_deadline = Instant::now() + wait;
    let reads = (0..2)
        .map(|_| read_rx.recv_timeout(read_deadline.saturating_duration_since(Instant::now())))
        .collect::<Vec<_>>();
    *gate.0.lock().unwrap() = false;
    gate.1.notify_all();
    reader.join().unwrap();
    for payload in reads {
        let payload = payload.expect("operator read waited for the directory walk");
        assert!(payload["disk"]["data_store_bytes"].is_null());
        assert_eq!(payload["disk"]["data_store_bytes_stale"], true);
    }
    completed_rx
        .recv_timeout(wait)
        .expect("disk walk did not finish");
    let mut payload = json!({"disk":{}});
    apply_to_status_operator(&mut payload, &report);
    assert_eq!(payload["disk"]["data_store_bytes"], 5);
    assert_eq!(payload["disk"]["data_store_bytes_stale"], false);
    let sample = measurement.sample.lock().unwrap();
    assert!(!sample.running);
    assert!(sample.started.is_some());
    assert_eq!(sample.walks, 1, "reads within the interval share one walk");
}

/// zoom's `callgraph` field when the data layer is on: `Some(None)` while
/// the call graph answers (ready, or published with edits waiting, which
/// is normal), `Some(Some(field))` otherwise, in today's shape. `None` when
/// the data layer is off, so zoom asks today's store. Like every status
/// read, it never binds the checkout.
#[doc(hidden)]
pub fn zoom_callgraph_field(ctx: &dyn IndexHost) -> Option<Option<Value>> {
    let report = report(ctx)?;
    let plane = &report.callgraph;
    // `callgraph_off` tells the agent the call graph is switched off in
    // config. A root that is merely not bound yet is off in status, but its
    // call graph is unavailable, not switched off.
    let code = match plane.status {
        READY => return Some(None),
        OFF if plane.reason != Some(reason::NOT_BOUND) => "callgraph_off",
        BUILDING => "callgraph_building",
        _ => "callgraph_unavailable",
    };
    let reason = if plane.reason == Some(GIT_IDENTITY_UNAVAILABLE) {
        plane.error.as_deref()
    } else {
        plane.reason
    };
    Some(Some(json!({
        "status": "unavailable",
        "code": code,
        "index": { "status": plane.status, "reason": reason },
    })))
}

/// A plane as `aft warmup` waits for it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WarmState {
    /// Still building, with a word on what it waits for.
    Pending(String),
    Ready,
    /// This computer cannot search by meaning, and nothing is broken.
    Off(MeaningOff),
    /// The build failed; waiting longer would not change it.
    Failed(String),
}

/// The text and call-graph planes of `ctx`'s root, for `aft warmup`.
/// Binds the checkout on the first call, which starts its build; a call
/// graph that answers with edits still waiting counts as ready.
pub fn warm(ctx: &dyn IndexHost) -> (WarmState, WarmState) {
    let report = match ctx.data_checkout() {
        Some(checkout) => report_of(&checkout),
        None => match report(ctx) {
            Some(report) => report,
            None => {
                let off = WarmState::Failed("the data layer is off".to_string());
                return (off.clone(), off);
            }
        },
    };
    (
        warm_state(&report.text, report.files, report.indexed_files),
        warm_state(&report.callgraph, None, None),
    )
}

fn warm_state(plane: &PlaneReport, files: Option<usize>, indexed: Option<usize>) -> WarmState {
    match plane.status {
        READY => WarmState::Ready,
        BUILDING => WarmState::Pending(match (indexed, files) {
            (Some(indexed), Some(files)) => format!("building, files={indexed}/{files}"),
            _ => "building".to_string(),
        }),
        _ => {
            let reason = plane.reason.unwrap_or(plane.status);
            WarmState::Failed(match &plane.error {
                // Refusal and Git identity messages already include their code.
                Some(error) if reason == GIT_IDENTITY_UNAVAILABLE || error.starts_with(reason) => {
                    error.clone()
                }
                Some(error) => format!("{reason}: {error}"),
                None => reason.to_string(),
            })
        }
    }
}

/// What `aft index` left published for one checkout.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexOutcome {
    /// Paths of the checkout.
    pub files: usize,
    /// Files the call graph covers.
    pub parsed_files: usize,
    /// Files in a parsed language the call graph does not cover, because
    /// extracting them failed.
    pub unparsed_files: usize,
    /// Whether this run published; `false` when the store already held
    /// exactly what is on disk.
    pub published: bool,
}

/// Builds and publishes the data layer's `planes` for the checkout at
/// `root`, with its family store under `storage`, in the foreground;
/// nothing is published when the store already holds exactly what is on
/// disk.
///
/// # Errors
///
/// When the store cannot be opened, the build fails, or other AFT
/// processes kept publishing the checkout first.
pub fn index_root(
    root: &Path,
    storage: &Path,
    planes: super::checkout::Planes,
) -> Result<IndexOutcome, String> {
    let checkout = super::runtime::bind_foreground(root, storage, planes)
        .map_err(|error| error.to_string())?;
    let (view, published) = publish_current(&checkout, planes)?;
    let state = view.state();
    Ok(IndexOutcome {
        files: state.paths().len(),
        parsed_files: (0..state.paths().len())
            .filter(|index| state.fragment(*index).is_some())
            .count(),
        unparsed_files: view.status().unparsed,
        published,
    })
}

/// Builds and publishes `planes` of `checkout` until its view holds exactly
/// the files on disk; returns that view and whether this call published.
///
/// # Errors
///
/// When a build fails, or other AFT processes kept publishing the checkout
/// first.
fn publish_current(
    checkout: &super::checkout::Checkout,
    planes: super::checkout::Planes,
) -> Result<(CheckoutView, bool), String> {
    /// Builds that may stand down for another process's publication before
    /// this one gives up.
    const ATTEMPTS: usize = 3;
    // Binding compares the files on disk with the publication and records
    // any difference, so a current store has a view with nothing changed.
    let current = |checkout: &super::checkout::Checkout| {
        checkout.view().is_some_and(|view| {
            let status = view.status();
            let ready = if planes.callgraph {
                status.callgraph
            } else {
                status.text
            };
            view.changed_paths().is_empty() && ready == PlaneStatus::Ready
        })
    };
    let mut published = false;
    for _ in 0..ATTEMPTS {
        if current(checkout) {
            break;
        }
        let report = checkout.build().map_err(|error| error.to_string())?;
        published |= !report.superseded;
    }
    let view = checkout
        .view()
        .filter(|_| current(checkout))
        .ok_or_else(|| {
            "other AFT processes kept publishing this checkout while it was built".to_string()
        })?;
    Ok((view, published))
}

/// What `aft index` left filled in a checkout's meaning plane.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MeaningOutcome {
    /// Files meaning search applies to, past `semantic.max_files` included.
    pub files: usize,
    /// Files with vectors.
    pub files_embedded: usize,
    /// Files too large to embed, which have none by design.
    pub files_too_large: usize,
    /// Files that could not be cut into chunks, with none.
    pub files_failed: usize,
    /// Files past `semantic.max_files`, left unfilled.
    pub files_past_cap: usize,
    /// Chunks with vectors.
    pub chunks: usize,
}

/// Publishes the text plane of the checkout at `root`, with its family store
/// under `storage`, as [`index_root`] does, then fills its meaning plane with
/// `config`'s embedding model in the foreground until every file meaning
/// search applies to has vectors or a recorded reason it has none. Vectors
/// another checkout of the repository embedded are reused, not embedded
/// again; a fill of the repository running in another process is waited
/// for, as the plane's fill lock makes every fill wait. The files under the
/// paths `read_deny` gives are never embedded.
///
/// # Errors
///
/// When the store cannot be opened, the build fails, or a fill round fails
/// (the embedding model cannot load, or the backend refuses or cannot be
/// reached), with the message the status tool's `semantic_index.error`
/// would carry for that failure.
pub fn fill_root(
    root: &Path,
    storage: &Path,
    config: &crate::config::SemanticBackendConfig,
    read_deny: aft_base::read_deny::Source,
) -> Result<MeaningOutcome, String> {
    use super::meaning::{Meaning, MeaningState, Round};
    let planes = super::checkout::Planes {
        text: true,
        callgraph: false,
    };
    let checkout = Arc::new(
        super::runtime::bind_foreground(root, storage, planes)
            .map_err(|error| error.to_string())?,
    );
    publish_current(&checkout, planes)?;
    let meaning = Meaning::new(storage);
    meaning.read_deny().follow(read_deny);
    meaning.configure(Some(config));
    loop {
        match meaning.round(&checkout, None) {
            Round::More => {}
            Round::Waiting => super::vectors::wait_for_other_fill(checkout.family_dir())
                .map_err(|error| error.to_string())?,
            Round::Done => break,
            Round::Idle => return Err("the checkout has nothing published to fill".to_string()),
            Round::DiskFullWaiting => return Err(crate::view_disk_full::MESSAGE.into()),
            Round::OnBattery(_) | Round::BatteryWaiting => {
                return Err(aft_base::semantic_status::BATTERY_PAUSE_LINE.into());
            }
            Round::Failed(failure) => return Err(failure.message().to_string()),
        }
    }
    match meaning.state(checkout.view().as_ref()) {
        MeaningState::Serving { snapshot, .. } => {
            let coverage = snapshot.coverage();
            Ok(MeaningOutcome {
                files: coverage.files,
                files_embedded: coverage.files_embedded,
                files_too_large: coverage.files_too_large,
                files_failed: coverage.files_failed.len(),
                files_past_cap: coverage.past_cap,
                chunks: coverage.chunks_embedded,
            })
        }
        MeaningState::Blocked(failure) => Err(failure.message().to_string()),
        MeaningState::Off | MeaningState::Unpublished | MeaningState::Starting => {
            Err("the meaning plane could not be read after its fill".to_string())
        }
    }
}

/// The meaning plane of `ctx`'s root, for `aft warmup`, when it serves the
/// root's semantic search (the data layer binds the root, and semantic
/// search is on and admitted for it); `None` otherwise, and today's semantic
/// index status applies. Asking binds
/// the checkout and starts its fill. Ready only once every file meaning
/// search applies to is filled: a partial plane is still pending.
pub fn warm_meaning(ctx: &dyn IndexHost) -> Option<WarmState> {
    use super::meaning_query::DataSemantic;
    use crate::data_layer::status::SemanticIndexStatus;
    if ctx.config().indexes.semantic {
        if let Some(reason) = crate::feature_status::git_identity_unavailable_reason(ctx) {
            return Some(WarmState::Failed(reason));
        }
    }
    if !ctx.data_layer_serves_meaning() {
        return None;
    }
    let Some(data) = DataSemantic::current(ctx) else {
        // The checkout is not bound yet, or its store cannot be opened; the
        // text plane's warm state names a failure to open it.
        return Some(WarmState::Pending("binding".to_string()));
    };
    Some(match data {
        DataSemantic::Serving(meaning) if meaning.complete() => WarmState::Ready,
        DataSemantic::Serving(meaning) => {
            let coverage = meaning.coverage();
            let accounted =
                coverage.files_embedded + coverage.files_too_large + coverage.files_failed.len();
            let total = coverage.files.saturating_sub(coverage.past_cap);
            let mut detail = format!("filling, files={accounted}/{total}");
            if let Some(failure) = meaning.failure() {
                detail.push_str(&format!(", last failure: {failure}"));
            }
            WarmState::Pending(detail)
        }
        DataSemantic::NotServing(SemanticIndexStatus::Failed(error)) => WarmState::Failed(error),
        DataSemantic::NotServing(SemanticIndexStatus::Off(off)) => WarmState::Off(off),
        DataSemantic::NotServing(SemanticIndexStatus::Building {
            stage,
            files,
            entries_done,
            entries_total,
        }) => {
            let mut detail = stage;
            if let Some(files) = files {
                detail.push_str(&format!(", files={files}"));
            }
            if let (Some(done), Some(total)) = (entries_done, entries_total) {
                detail.push_str(&format!(", entries={done}/{total}"));
            }
            WarmState::Pending(detail)
        }
        DataSemantic::NotServing(status) => WarmState::Pending(format!("{status:?}")),
    })
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod fixtures;

#[cfg(test)]
pub(crate) mod tests {
    use std::path::Path;
    use std::time::Duration;

    use serde_json::json;

    use super::*;
    use crate::data_layer::checkout::{CheckoutStatus, LiveMemory};

    #[test]
    fn unreadable_folder_notes_use_the_approved_plural_wording() {
        assert_eq!(
            skipped_folder_health_note(Path::new("/work"), 2),
            "/work: index skipped 2 unreadable folders"
        );
        assert_eq!(INDEX_GAP_NOTE.replace("{folders}", &folder_count(2)).replace("{paths}", "a: permission denied\nb: operation not permitted"), "(Index skipped 2 unreadable folders; results may miss files in them:\na: permission denied\nb: operation not permitted\n)");
    }

    fn failed_with(failure: Option<(&'static str, bool)>) -> Option<DataFailure> {
        failure.map(|(stage, busy)| DataFailure {
            stage,
            error: format!("{stage} broke"),
            refusal: None,
            busy,
            names_no_member: busy,
            at_ms: 7,
        })
    }

    fn checkout_status(
        text: PlaneStatus,
        callgraph_published: bool,
        callgraph_pending: usize,
        building: bool,
    ) -> CheckoutStatus {
        CheckoutStatus {
            text,
            callgraph: if callgraph_published && callgraph_pending == 0 {
                PlaneStatus::Ready
            } else {
                PlaneStatus::Building {
                    done: 0,
                    total: None,
                }
            },
            callgraph_published,
            records_published: callgraph_published,
            callgraph_waits: false,
            callgraph_pending,
            building,
            unparsed: 1,
            uncompared: false,
            failed: false,
            planes: crate::data_layer::checkout::Planes::ALL,
        }
    }

    #[test]
    fn each_checkout_state_maps_to_one_plane_state() {
        let unbuilt = PlaneStatus::Off;
        // Bound, nothing published, the bind's build running or about to.
        let report = report_from(&checkout_status(unbuilt, false, 0, true), None, None, None);
        assert_eq!(
            (report.text.status, report.callgraph.status),
            (BUILDING, BUILDING)
        );
        let report = report_from(&checkout_status(unbuilt, false, 0, false), None, None, None);
        assert_eq!(
            (report.text.status, report.callgraph.status),
            (BUILDING, BUILDING)
        );

        // The build failed: both planes unavailable with its reason.
        let failed = report_from(
            &checkout_status(unbuilt, false, 0, false),
            None,
            failed_with(Some(("build", false))),
            None,
        );
        assert_eq!(failed.text.status, UNAVAILABLE);
        assert_eq!(failed.callgraph.reason, Some(reason::BUILD_FAILED));
        assert_eq!(failed.text.error.as_deref(), Some("build broke"));
        let busy = report_from(
            &checkout_status(unbuilt, false, 0, false),
            None,
            failed_with(Some(("build", true))),
            None,
        );
        assert_eq!(busy.text.reason, Some(reason::STORE_BUSY));
        // A build running again after a failure is building.
        let retried = report_from(
            &checkout_status(unbuilt, false, 0, true),
            None,
            failed_with(Some(("build", false))),
            None,
        );
        assert_eq!(retried.text.status, BUILDING);

        // Text published first, call graph still building; text with some
        // files not indexed yet reports how far it got.
        let text_first = report_from(
            &checkout_status(PlaneStatus::Ready, false, 0, true),
            Some(5),
            None,
            None,
        );
        assert_eq!(
            (text_first.text.status, text_first.callgraph.status),
            (READY, BUILDING)
        );
        let partial = report_from(
            &checkout_status(
                PlaneStatus::Building {
                    done: 3,
                    total: Some(5),
                },
                true,
                0,
                false,
            ),
            Some(5),
            None,
            None,
        );
        assert_eq!(partial.text.status, BUILDING);
        assert_eq!(
            partial.search_index_json(),
            json!({"status": "building", "files": 5, "indexed_files": 3})
        );

        // A published call graph with edits waiting is ready, the edits
        // counted: the lazy state, never building.
        let pending = report_from(
            &checkout_status(PlaneStatus::Ready, true, 3, false),
            Some(5),
            None,
            None,
        );
        assert_eq!(pending.callgraph.status, READY);
        assert_eq!(
            pending.callgraph_store_json(),
            json!({"status": "ready", "pending_edits": 3, "unparsed_files": 1})
        );
        assert_eq!(pending.health().pending_edits, 3);

        // A refresh that failed makes it unavailable; a rebuild that failed
        // while the publication still serves leaves it ready but reports the
        // failure.
        let refresh = report_from(
            &checkout_status(PlaneStatus::Ready, true, 3, false),
            Some(5),
            failed_with(Some(("refresh", false))),
            None,
        );
        assert_eq!(refresh.callgraph.status, UNAVAILABLE);
        assert_eq!(refresh.callgraph.reason, Some(reason::REFRESH_FAILED));
        assert_eq!(refresh.text.status, READY);
        let rebuild = report_from(
            &checkout_status(PlaneStatus::Ready, true, 0, false),
            Some(5),
            failed_with(Some(("build", false))),
            None,
        );
        assert_eq!(
            (rebuild.text.status, rebuild.callgraph.status),
            (READY, READY)
        );
        let health = serde_json::to_value(rebuild.health()).unwrap();
        assert_eq!(
            health,
            json!({"pending_edits": 0, "unparsed_files": 1,
                "failure": {"stage": "build", "error": "build broke", "busy": false, "at_ms": 7}})
        );
    }

    /// Health carries the meaning plane's fill in the shape it gives
    /// today's index, and only the counts that say something.
    #[test]
    fn health_reports_the_meaning_fill_and_its_failures() {
        use crate::data_layer::meaning::FillTimes;
        let coverage = MeaningCoverage {
            files: 40,
            files_skipped: 0,
            files_embedded: 30,
            files_too_large: 1,
            files_failed: 2,
            files_grammar_outline_failed: 0,
            files_pending: 7,
            files_past_cap: 0,
            chunks: 300,
            chunks_embedded: 280,
            chunks_failed: 3,
        };
        let filling = MeaningReport {
            builtin_code_model: false,
            battery_until_ms: None,
            plane: MeaningPlane::Serving {
                complete: false,
                refreshing: false,
                coverage,
                error: Some("embedder timed out".into()),
            },
            filling: true,
            waiting: true,
            times: FillTimes {
                started_at_ms: Some(1_000),
                stored_at_ms: Some(2_000),
            },
        };
        let health = serde_json::to_value(filling.health()).unwrap();
        assert_eq!(
            health,
            json!({
                "status": "building",
                "reason": "embedder timed out",
                "stage": "waiting_for_another_fill",
                "embedded_chunks": 280,
                "total_chunks": 300,
                "files": 40,
                "files_embedded": 30,
                "files_pending": 7,
                "files_too_large": 1,
                "files_failed": 2,
                "chunks_failed": 3,
                "filling": true,
                "since_ms": 1_000,
                "last_progress_at_ms": 2_000,
            })
        );
        // The status tool keeps its full shape.
        let status = filling.status_json();
        assert_eq!(status["status"], "building");
        assert_eq!(status["stage"], "waiting_for_another_fill");
        assert_eq!(status["files_pending"], 7);
        assert_eq!(status["chunks_embedded"], 280);
        assert_eq!(status["error"], "embedder timed out");
        assert_eq!(status["filling"], true);
        assert_eq!(status["waiting_for_another_fill"], true);

        // Filled: ready, with only the failures it recorded.
        let ready = MeaningReport {
            builtin_code_model: false,
            battery_until_ms: None,
            plane: MeaningPlane::Serving {
                complete: true,
                refreshing: false,
                coverage: MeaningCoverage {
                    files_pending: 0,
                    files_failed: 0,
                    ..coverage
                },
                error: None,
            },
            filling: false,
            waiting: false,
            times: FillTimes {
                started_at_ms: None,
                stored_at_ms: Some(2_000),
            },
        };
        // Only a building plane is dated.
        assert_eq!(
            serde_json::to_value(ready.health()).unwrap(),
            json!({"status": "ready", "chunks_failed": 3})
        );

        let failed = MeaningReport {
            builtin_code_model: false,
            battery_until_ms: None,
            plane: MeaningPlane::Failed("embedding model: no backend".into()),
            filling: false,
            waiting: false,
            times: FillTimes::default(),
        };
        assert_eq!(
            serde_json::to_value(failed.health()).unwrap(),
            json!({"status": "degraded", "reason": "embedding model: no backend"})
        );
        for (off, reason) in [
            (
                MeaningOff::NoModel,
                "No model yet. Download it with `ck synapse models download qwen3-embedding-0.6b` (1.2 GB).",
            ),
            (
                MeaningOff::UnusableGraphics,
                "The Local AI Engine can't use this computer's graphics.",
            ),
            (
                MeaningOff::EngineNotInstalled,
                "The Local AI Engine isn't installed. Add it with `ck setup synapse`.",
            ),
        ] {
            let report = MeaningReport {
                plane: MeaningPlane::Off(off),
                builtin_code_model: false,
                battery_until_ms: None,
                filling: false,
                waiting: false,
                times: FillTimes::default(),
            };
            assert_eq!(
                serde_json::to_value(report.health()).unwrap(),
                json!({"status": "off", "reason": reason})
            );
            assert_eq!(report.health().meaning_off_reason(), Some(off));
            assert_eq!(report.status_json()["status"], "off");
            assert_eq!(report.status_json()["reason"], reason);
        }
        let starting = MeaningReport {
            builtin_code_model: false,
            battery_until_ms: None,
            plane: MeaningPlane::Building {
                stage: crate::data_layer::meaning::STARTING_STAGE.into(),
                files: None,
                entries_done: None,
                entries_total: None,
            },
            filling: true,
            waiting: false,
            times: FillTimes {
                started_at_ms: Some(3_000),
                stored_at_ms: None,
            },
        };
        assert_eq!(
            serde_json::to_value(starting.health()).unwrap(),
            json!({"status": "building", "stage": "loading_embedding_model", "filling": true,
                "since_ms": 3_000})
        );
    }

    #[test]
    fn on_battery_status_preserves_meaning_progress_fields() {
        let report = MeaningReport {
            plane: MeaningPlane::Building {
                stage: super::super::meaning::FILLING_STAGE.into(),
                files: Some(19),
                entries_done: Some(0),
                entries_total: Some(19),
            },
            battery_until_ms: Some(900_000),
            builtin_code_model: false,
            filling: false,
            waiting: false,
            times: Default::default(),
        };
        let status = report.status_json();
        assert_eq!(status["state"], "paused_on_battery");
        assert_eq!(status["status"], "paused_on_battery");
        assert_eq!(status["files"], 19);
        assert_eq!(status["entries_total"], 19);
        assert!(status.get("error").is_none());
        let health = report.health();
        assert_eq!(health.status, "paused_on_battery");
        assert_eq!(health.paused_until_ms, Some(900_000));
        assert!(health.reason.is_none());
    }

    #[test]
    fn builtin_code_model_uses_local_labels_and_the_same_note_in_status_and_health() {
        let mut report = DataStoreReport::both(PlaneReport::of(READY));
        report.meaning = Some(MeaningReport {
            plane: MeaningPlane::Ready,
            filling: false,
            waiting: false,
            times: Default::default(),
            builtin_code_model: true,
            battery_until_ms: None,
        });
        let mut status = json!({"semantic_index": {"backend": "synapse", "model": ""}});
        apply_to_status_push(&mut status, &report);
        let semantic = &status["semantic_index"];
        assert_eq!(semantic["backend"], "fastembed");
        assert_eq!(semantic["model"], "all-MiniLM-L6-v2");
        let health = serde_json::to_value(report.meaning_health(true).unwrap()).unwrap();
        assert_eq!(health["status"], "ready");
        assert_eq!(
            health["model_selection_note"],
            semantic["model_selection_note"]
        );
        assert_eq!(health["model_selection_note"], "The Local AI Engine has no model for code on this computer, so AFT uses its own small one.");
    }

    #[test]
    fn luau_s4_round5_meaning_report_marks_only_luau_outline_failures_incomplete() {
        for luau_failed in [0, 1] {
            let report = MeaningReport {
                builtin_code_model: false,
                battery_until_ms: None,
                plane: MeaningPlane::Serving {
                    complete: luau_failed == 0,
                    refreshing: true,
                    coverage: MeaningCoverage {
                        files: 2,
                        files_failed: 2,
                        files_grammar_outline_failed: luau_failed,
                        ..MeaningCoverage::default()
                    },
                    error: None,
                },
                filling: false,
                waiting: false,
                times: super::super::meaning::FillTimes::default(),
            };
            let status = report.status_json();
            assert_eq!(status["status"], "ready");
            assert_eq!(status["files_failed"], 2);
            if luau_failed == 1 {
                assert_eq!(status.get("complete"), Some(&json!(false)));
            } else {
                assert!(status.get("complete").is_none(), "{status:?}");
            }
        }
    }

    #[test]
    fn a_checkout_estimate_splits_the_planes_and_names_what_it_left_out() {
        let live = LiveMemory {
            state_paths: 4,
            shared_bytes: 100,
            text_bytes: 50,
            text_overlay_paths: 1,
            text_overlay_bytes: 20,
            callgraph_bytes: 70,
            changes: 1,
            pending_callgraph_paths: 1,
            refreshed_files: 2,
            dead_code_files: Some(3),
        };
        let memory = checkout_estimate(
            CheckoutMemory {
                live: Some(live),
                engine: EngineMemory::Running {
                    parses: 4,
                    resolutions: 2,
                    state_bytes: 10,
                    bytes: 30,
                },
            },
            Some(40),
            0,
        );
        assert_eq!(
            (memory.text, memory.callgraph, memory.meaning),
            (50, 100, 40)
        );
        let shared = &memory.shared;
        assert_eq!(shared.estimated_bytes, Some(110));
        assert_eq!(shared.bytes_status, "estimated");
        assert!(shared.not_estimated.is_empty());
        assert_eq!(shared.counts["search_bytes"], 50);
        assert_eq!(shared.counts["callgraph_bytes"], 100);
        assert_eq!(shared.counts["callgraph_engine_bytes"], 30);
        assert_eq!(shared.counts["semantic_bytes"], 40);
        assert_eq!(shared.counts["callgraph_engine_parses"], 4);
        assert_eq!(shared.counts["dead_code_snapshot_files"], 3);

        // Folding adds each share to its plane; the shared part stays.
        let mut search = MemoryEstimate::estimated(5);
        let mut callgraph = MemoryEstimate::busy();
        let mut semantic = MemoryEstimate::estimated(0);
        let folded = memory.fold_into(&mut search, &mut callgraph, &mut semantic);
        assert_eq!(folded.estimated_bytes, Some(110));
        assert_eq!(search.estimated_bytes, Some(55));
        assert_eq!(semantic.estimated_bytes, Some(40));
        // A plane today's store could not read still counts the data
        // layer's share, and says it is partial.
        assert_eq!(callgraph.estimated_bytes, Some(100));
        assert_eq!(callgraph.bytes_status, "partial");
        assert_eq!(callgraph.status, "busy");

        let partial = checkout_estimate(
            CheckoutMemory {
                live: Some(live),
                engine: EngineMemory::Busy,
            },
            None,
            2,
        );
        assert_eq!(partial.shared.bytes_status, "partial");
        assert_eq!(
            partial.shared.not_estimated,
            [
                "callgraph_engine_busy",
                "meaning_plane_busy",
                "locked_parts"
            ]
        );
        assert_eq!(partial.shared.counts["locked_parts"], 2);

        let busy = checkout_estimate(
            CheckoutMemory {
                live: None,
                engine: EngineMemory::Busy,
            },
            Some(0),
            0,
        );
        assert_eq!(busy.shared.status, "busy");
        assert_eq!(busy.shared.not_estimated, ["checkout_state_busy"]);
        assert_eq!((busy.text, busy.callgraph, busy.meaning), (0, 0, 0));
    }

    #[test]
    fn memory_figure_staleness_and_age_follow_every_folded_plane() {
        let memory = DataLayerMemory {
            shared: MemoryEstimate::estimated(10).gap("existing_gap"),
            text: 20,
            callgraph: 30,
            meaning: 0,
        }
        .with_measurement_age(Duration::from_secs(29), true);
        let mut search = MemoryEstimate::estimated(0);
        let mut callgraph = MemoryEstimate::estimated(0);
        let mut semantic = MemoryEstimate::estimated(0);
        let shared = memory.fold_into(&mut search, &mut callgraph, &mut semantic);
        assert_eq!(shared.counts["memory_measured_age_ms"], 29_000);
        assert_eq!(
            shared.not_estimated,
            ["existing_gap", "checkout_memory_stale"]
        );
        for plane in [search, callgraph, semantic] {
            assert_eq!(plane.status, "ready");
            assert_eq!(plane.bytes_status, "partial");
            assert_eq!(plane.counts["data_layer_measured_age_ms"], 29_000);
            assert_eq!(plane.not_estimated, ["checkout_memory_stale"]);
        }
    }
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static STATUS_DISK_WALKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn status_disk_walks_for_test() -> usize {
    STATUS_DISK_WALKS.with(|count| count.replace(0))
}

#[cfg(test)]
mod status_disk_tests {
    use super::*;
    use aft_store::family::{measure_disk_usage, DiskUsageStop};
    use aft_store::ids::{Digest128, FamilyId};

    pub(super) fn family_id() -> FamilyId {
        FamilyId::from_digest(Digest128::of(b"status test family"))
    }

    #[test]
    fn status_disk_partial_warning_counts_samples_between_hourly_lines() {
        let mut warnings = DiskPartialWarnings::default();
        let now = Instant::now();
        assert_eq!(warnings.record(now), Some(1));
        assert_eq!(warnings.record(now + Duration::from_secs(60)), None);
        assert_eq!(
            warnings.record(now + DISK_PARTIAL_WARN_INTERVAL - Duration::from_secs(1)),
            None
        );
        assert_eq!(warnings.record(now + DISK_PARTIAL_WARN_INTERVAL), Some(3));
        assert_eq!(
            warnings.record(now + 2 * DISK_PARTIAL_WARN_INTERVAL),
            Some(1)
        );
    }

    #[test]
    fn status_disk_measurement_resumes_a_partial_walk_on_the_next_tick() {
        let dir = tempfile::tempdir().unwrap();
        let tmp = dir.path().join("tmp");
        std::fs::create_dir(&tmp).unwrap();
        for n in 0..=DISK_ENTRY_CAP {
            std::fs::write(tmp.join(n.to_string()), b"x").unwrap();
        }
        let measurement = DiskMeasurement::for_family(dir.path(), family_id());
        measurement.set_walk_budget_for_test(Duration::from_secs(60));
        let (tx, rx) = std::sync::mpsc::channel();
        let listener: super::super::runtime::StatusListener = Arc::new(move || {
            let _ = tx.send(());
        });
        measurement.on_change(&listener);

        let start = Instant::now();
        let first = || measurement.observe_with_clock(dir.path(), move || start);
        assert_eq!(first(), (None, true));
        rx.recv_timeout(Duration::from_secs(60)).unwrap();
        assert_eq!(first(), (None, true));

        let second = start + DISK_REFRESH_INTERVAL;
        let observe = || measurement.observe_with_clock(dir.path(), move || second);
        assert_eq!(observe(), (None, true));
        rx.recv_timeout(Duration::from_secs(60)).unwrap();
        assert_eq!(observe(), (Some(DISK_ENTRY_CAP as u64 + 1), false));
        assert_eq!(
            measurement
                .sample
                .lock()
                .unwrap()
                .last_walk
                .unwrap()
                .reuse_until,
            start + DISK_MAX_SAMPLE_AGE
        );
    }

    #[test]
    fn status_disk_measurement_resume_expires_before_reusing_counted_bytes() {
        use std::fs;
        use std::io::Write as _;

        let dir = tempfile::tempdir().unwrap();
        let tmp = dir.path().join("tmp");
        fs::create_dir(&tmp).unwrap();
        for n in 0..=DISK_ENTRY_CAP {
            fs::write(tmp.join(n.to_string()), b"x").unwrap();
        }
        // The root file is counted before the walk enters the scratch directory.
        let scratch = dir.path().join("growing.tmp");
        fs::write(&scratch, b"first").unwrap();
        let stamp = fs::metadata(dir.path()).unwrap().modified().unwrap();
        let measurement = DiskMeasurement::for_family(dir.path(), family_id());
        measurement.set_walk_budget_for_test(Duration::from_secs(60));
        let (tx, rx) = std::sync::mpsc::channel();
        let listener: super::super::runtime::StatusListener = Arc::new(move || {
            let _ = tx.send(());
        });
        measurement.on_change(&listener);
        let observe = |at| measurement.observe_with_clock(dir.path(), move || at);

        let start = Instant::now();
        assert_eq!(observe(start), (None, true));
        rx.recv_timeout(Duration::from_secs(60)).unwrap();
        fs::OpenOptions::new()
            .append(true)
            .open(&scratch)
            .unwrap()
            .write_all(b" grows")
            .unwrap();
        assert_eq!(fs::metadata(dir.path()).unwrap().modified().unwrap(), stamp);

        let restart = start + DISK_MAX_SAMPLE_AGE + Duration::from_secs(1);
        assert_eq!(observe(restart), (None, true));
        rx.recv_timeout(Duration::from_secs(60)).unwrap();
        assert_eq!(observe(restart), (None, true));

        let finish = restart + DISK_REFRESH_INTERVAL;
        assert_eq!(observe(finish), (None, true));
        rx.recv_timeout(Duration::from_secs(60)).unwrap();
        assert_eq!(
            observe(finish),
            (Some(DISK_ENTRY_CAP as u64 + 1 + 11), false)
        );
    }

    #[test]
    fn status_disk_measurement_publishes_a_large_manifest_and_counts_a_stray() {
        use aft_store::family::{Family, Publication, PublishSync};
        use std::fs;

        // More segments than the walk may look at, so the published ones must
        // be counted from the manifest.
        const SEGMENT_COUNT: usize = DISK_ENTRY_CAP + 100;
        let dir = tempfile::tempdir().unwrap();
        let family = Family::open(dir.path(), family_id()).unwrap();
        let mut writer = family.try_write().unwrap().unwrap();
        let add_segments = (0..SEGMENT_COUNT)
            .map(|_| {
                let pending = writer.create_segment().unwrap();
                writer.finish_segment(pending).unwrap()
            })
            .collect();
        let publication = writer
            .publish(&Publication {
                add_segments,
                ..Publication::default()
            })
            .unwrap();
        assert_eq!(publication.sync, PublishSync::Synced);
        drop(writer);

        let segments = dir.path().join("segments");
        let stray = segments.join(format!("{}.seg", SEGMENT_COUNT + 1));
        fs::write(stray, b"unpublished segment").unwrap();
        let root_entries = fs::read_dir(dir.path()).unwrap().count();
        let expected = [dir.path(), segments.as_path()]
            .into_iter()
            .flat_map(|path| fs::read_dir(path).unwrap())
            .map(|entry| entry.unwrap())
            .filter(|entry| entry.file_type().unwrap().is_file())
            .map(|entry| entry.metadata().unwrap().len())
            .sum::<u64>();

        let start = Instant::now();
        let usage = measure_disk_usage(
            dir.path(),
            family_id(),
            None,
            DISK_ENTRY_CAP,
            start + Duration::from_secs(60),
        )
        .unwrap();
        let elapsed = start.elapsed();
        let payload = status_for_disk_usage(dir.path(), usage);
        eprintln!(
            "{SEGMENT_COUNT} published segments plus one stray: expected {expected} bytes; \
             examined {}; stop {:?}; walk {elapsed:?}; status {}",
            usage.examined, usage.stop, payload["disk"]
        );
        assert_eq!(payload["disk"]["data_store_bytes"], expected);
        assert_eq!(payload["disk"]["data_store_bytes_stale"], false);
        assert_eq!(usage.examined, root_entries + 1);
    }

    #[test]
    fn status_disk_measurement_marks_a_capped_scratch_scan_as_partial() {
        let dir = tempfile::tempdir().unwrap();
        let builds = dir.path().join("builds");
        std::fs::create_dir(&builds).unwrap();
        for n in 0..64 {
            std::fs::write(builds.join(n.to_string()), b"scratch").unwrap();
        }
        let usage = measure_disk_usage(
            dir.path(),
            family_id(),
            None,
            16,
            std::time::Instant::now() + Duration::from_secs(60),
        )
        .unwrap();
        assert_eq!(usage.stop, Some(DiskUsageStop::EntryCap));
        assert_eq!(usage.examined, 16);
        assert_eq!(usage.bytes, 15 * 7);

        let payload = status_for_disk_usage(dir.path(), usage);
        assert_eq!(payload["disk"]["data_store_bytes"], Value::Null);
        assert_eq!(payload["disk"]["data_store_bytes_stale"], true);
    }

    #[test]
    fn operator_projection_marks_an_expired_walk_as_partial() {
        let dir = tempfile::tempdir().unwrap();
        let builds = dir.path().join("builds");
        std::fs::create_dir(&builds).unwrap();
        std::fs::write(builds.join("growing.tmp"), b"first").unwrap();
        let measurement = DiskMeasurement::for_family(dir.path(), family_id());
        // The worker starts with an expired deadline, regardless of filesystem speed.
        measurement.set_walk_budget_for_test(Duration::ZERO);
        let (tx, rx) = std::sync::mpsc::channel();
        let listener: super::super::runtime::StatusListener = Arc::new(move || {
            let _ = tx.send(());
        });
        measurement.on_change(&listener);
        assert_eq!(measurement.observe(dir.path()), (None, true));
        rx.recv_timeout(Duration::from_secs(60)).unwrap();
        {
            let sample = measurement.sample.lock().unwrap();
            assert!(!sample.running);
            assert_eq!(
                sample.last_walk.unwrap().usage.stop,
                Some(DiskUsageStop::Deadline)
            );
        }
        assert_eq!(measurement.observe(dir.path()), (None, true));

        let payload = status_for_disk_measurement(dir.path(), measurement);
        assert_eq!(payload["disk"]["data_store_bytes"], Value::Null);
        assert_eq!(payload["disk"]["data_store_bytes_stale"], true);
    }

    fn status_for_disk_usage(dir: &Path, usage: aft_store::family::DiskUsage) -> Value {
        let measurement = DiskMeasurement::for_family(dir, family_id());
        let now = std::time::Instant::now();
        *measurement.sample.lock().unwrap() = DiskSample {
            last_walk: Some(DiskWalk {
                usage,
                reuse_until: now + DISK_MAX_SAMPLE_AGE,
            }),
            started: Some(now),
            completed: Some(now),
            ..DiskSample::default()
        };
        status_for_disk_measurement(dir, measurement)
    }

    fn status_for_disk_measurement(dir: &Path, measurement: Arc<DiskMeasurement>) -> Value {
        let mut report = DataStoreReport::both(PlaneReport::of(READY));
        report.family_dir = Some(dir.to_path_buf());
        report.disk_measurement = Some(measurement);
        let mut payload = json!({"disk":{}});
        apply_to_status_operator(&mut payload, &report);
        payload
    }

    #[test]
    fn status_disk_measurement_rewalks_grown_scratch_at_the_age_limit() {
        use std::io::Write as _;

        let dir = tempfile::tempdir().unwrap();
        let builds = dir.path().join("builds");
        std::fs::create_dir(&builds).unwrap();
        let scratch = builds.join("growing.tmp");
        std::fs::write(&scratch, b"first").unwrap();
        let stamp = std::fs::metadata(&builds).unwrap().modified().unwrap();
        let measurement = DiskMeasurement::for_family(dir.path(), family_id());
        // A completion notification can report a partial walk. Measure reuse
        // and expiry here without relying on the production I/O deadline.
        measurement.set_walk_budget_for_test(Duration::from_secs(30));
        let (tx, rx) = std::sync::mpsc::channel();
        let listener: super::super::runtime::StatusListener = Arc::new(move || {
            let _ = tx.send(());
        });
        measurement.on_change(&listener);
        assert_eq!(measurement.observe(dir.path()), (None, true));
        rx.recv_timeout(Duration::from_secs(60)).unwrap();
        assert_eq!(measurement.observe(dir.path()), (Some(5), false));
        let initial_expiry = {
            let sample = measurement.sample.lock().unwrap();
            let expiry = sample.last_walk.unwrap().reuse_until;
            assert_eq!(expiry - sample.started.unwrap(), Duration::from_secs(600));
            expiry
        };

        std::fs::OpenOptions::new()
            .append(true)
            .open(&scratch)
            .unwrap()
            .write_all(b" grows")
            .unwrap();
        assert_eq!(
            std::fs::metadata(&builds).unwrap().modified().unwrap(),
            stamp
        );
        measurement.expire_for_test();
        assert_eq!(measurement.observe(dir.path()), (Some(5), true));
        rx.recv_timeout(Duration::from_secs(60)).unwrap();
        assert_eq!(measurement.observe(dir.path()), (Some(5), false));
        {
            let mut sample = measurement.sample.lock().unwrap();
            assert_eq!(sample.walks, 1);
            assert_eq!(sample.last_walk.unwrap().reuse_until, initial_expiry);
            // End reuse at an instant already reached. Backdate the last probe
            // so that it started before this limit but is still inside the throttle window.
            let expires = sample.started.unwrap();
            sample.started = Some(expires - Duration::from_secs(1));
            sample.last_walk.as_mut().unwrap().reuse_until = expires;
        }
        assert_eq!(measurement.observe(dir.path()), (Some(5), true));
        rx.recv_timeout(Duration::from_secs(60)).unwrap();
        assert_eq!(measurement.observe(dir.path()), (Some(11), false));
        assert_eq!(measurement.sample.lock().unwrap().walks, 2);
    }

    #[test]
    fn status_disk_measurement_coalesces_bursts_and_marks_inflight_and_expired_samples() {
        let dir = tempfile::tempdir().unwrap();
        let temp = dir.path().join("growing.tmp");
        std::fs::write(&temp, b"first").unwrap();
        let sample = DiskMeasurement::for_family(dir.path(), family_id());
        // Even a reuse probe reads the directory before it can keep the last sample.
        // Leave the short production I/O deadline to the partial-walk tests.
        sample.set_walk_budget_for_test(Duration::from_secs(60));
        assert!(Arc::ptr_eq(
            &sample,
            &DiskMeasurement::for_family(dir.path(), family_id())
        ));
        let gate = Arc::new((std::sync::Mutex::new(true), std::sync::Condvar::new()));
        *sample.gate.lock().unwrap() = Some(Arc::clone(&gate));
        let (tx, rx) = std::sync::mpsc::channel();
        let listener: super::super::runtime::StatusListener = Arc::new(move || {
            let _ = tx.send(());
        });
        sample.on_change(&listener);

        let observe = |at| sample.observe_with_clock(dir.path(), move || at);
        let start = Instant::now();
        for _ in 0..50 {
            assert_eq!(observe(start), (None, true));
        }
        *gate.0.lock().unwrap() = false;
        gate.1.notify_all();
        rx.recv_timeout(Duration::from_secs(60)).unwrap();
        assert_eq!(observe(start), (Some(5), false));
        assert_eq!(sample.sample.lock().unwrap().walks, 1);
        std::fs::write(&temp, b"a substantially larger temporary file").unwrap();
        let refresh = start + DISK_REFRESH_INTERVAL;
        for _ in 0..50 {
            assert_eq!(observe(refresh - Duration::from_secs(1)), (Some(5), false));
        }
        assert_eq!(sample.sample.lock().unwrap().walks, 1, "60-second throttle");
        *gate.0.lock().unwrap() = true;
        for _ in 0..50 {
            assert_eq!(observe(refresh), (Some(5), true));
        }
        *gate.0.lock().unwrap() = false;
        gate.1.notify_all();
        rx.recv_timeout(Duration::from_secs(60)).unwrap();
        assert_eq!(observe(refresh), (Some(5), false));
        assert_eq!(sample.sample.lock().unwrap().walks, 1, "unchanged family");

        let builds = dir.path().join("builds");
        std::fs::create_dir(&builds).unwrap();
        std::fs::write(builds.join("new"), b"scratch").unwrap();
        let changed = refresh + DISK_REFRESH_INTERVAL;
        assert_eq!(observe(changed), (Some(5), true));
        rx.recv_timeout(Duration::from_secs(60)).unwrap();
        assert_eq!(
            observe(changed),
            (Some(std::fs::metadata(temp).unwrap().len() + 7), false)
        );
        assert_eq!(sample.sample.lock().unwrap().walks, 2);
    }
}
